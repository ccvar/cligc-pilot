//! 用 TypeSafe 的判断模型（Jev，见 typesafe.rs）做的两件事：
//! 1. 托管运营自动上线前，给新页面 / 大改的页面做内容质检：没过就不自动上线，留给你确认；
//! 2. 运营机会按「这组搜索词和站点定位的相关度」重新排序，和站点无关的搜索词排到后面。
//!
//! 判断只给数字，阈值和怎么用都在这里的代码里。阈值是初始值，按实际数据再调（质检结果会记在条目上，方便对照）。
//! 没配 Jev、功能关着、调用失败：都按原来的规则走，Jev 只能加严、不会放宽。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

use crate::sites::Site;
use crate::typesafe::{noul, score, Jev};

/// 单个问题的正文上限（字符）：Jev 单个问题 32k token，中文一个字大约一个多 token，留出余量
const PAGE_CHARS: usize = 12_000;

// ---------- 1. 内容质检 ----------

/// 一个页面的质检结果（记在待处理条目上，界面上显示）。分数都是 0–3。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PageQuality {
    pub page: String,
    /// 有没有把目标问题讲清楚（没有目标查询词时为 None）
    #[serde(default)]
    pub answers: Option<f64>,
    /// 信息量：具体内容多还是空话多
    pub substance: f64,
    /// 和站点定位的相关度
    pub on_topic: f64,
    /// 把具体数字 / 测试结果 / 亲身经历当事实写、却没有来源的概率
    pub unsourced: f64,
    /// 混进写给编辑或 AI 的说明、占位文字的概率
    pub leftover: f64,
    /// 没过的原因（空＝通过）
    #[serde(default)]
    pub reasons: Vec<String>,
    /// 已有页面：改动前就有、这次没变差的问题（不拦，只记下来）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inherited: Vec<String>,
    /// 数据页：判的正文大半是生成页面时才填的数据位（〔…〕），判断模型看不到具体数值，
    /// 「回答问题」「信息量」两项只记分不拦（见 DATA_SLOT_SHARE）
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub templated: bool,
    /// 目标问题的直接答案（价格、数量、名称这类具体值）写在数据位〔…〕里：判断模型看不到填进去的值，
    /// 「回答问题」只记分不拦。按答案在不在数据位里判，不看数据位占全页的比例：otcby 人民币换算页
    /// 「1U 等于多少人民币」答案是实时 U 价，补了 850 字说明后数据位只占 9%，没够上 DATA_SLOT_SHARE，
    /// 「买 1U 约〔Buy〕元」被判 1.3 拦下，重写一次还是一样
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub answer_slotted: bool,
}

impl PageQuality {
    /// 判断模型认为这一页没混进写给编辑或 AI 的话
    pub fn reads_clean(&self) -> bool {
        self.leftover < MAX_LEFTOVER
    }
}

/// 正文里数据位（〔…〕）占到这个比例算数据页。excxf 的币对比较页（Go 模板 + 代码里的多语种句子）判出来
/// 「回答问题」1.5、「信息量」1.1 被拦，答案、例子、费率差全在〔数据〕里；同一页在本地跑起来、数值填好后
/// 再判是 3.0 / 2.8。手写的页面偶尔插个站名、日期，占比在几个百分点以内
const DATA_SLOT_SHARE: f64 = 0.1;

/// 数据位占正文的比例：〔…〕的个数 /（〔…〕的个数 + 其余文字量）
fn slot_share(text: &str) -> f64 {
    let mut slots = 0usize;
    let mut rest = String::with_capacity(text.len());
    let mut it = text.split('〔');
    rest.push_str(it.next().unwrap_or(""));
    for part in it {
        match part.split_once('〕') {
            Some((_, after)) => {
                slots += 1;
                rest.push(' ');
                rest.push_str(after);
            }
            None => rest.push_str(part),
        }
    }
    let total = slots + crate::managed::text_units(&rest);
    if total == 0 { 0.0 } else { slots as f64 / total as f64 }
}

// 初始阈值：按你的数据再调
const MIN_ANSWERS: f64 = 1.5;
const MIN_SUBSTANCE: f64 = 1.5;
const MIN_ON_TOPIC: f64 = 1.0;
// 「数据来源存疑」只记分、卡片上显示，不拦也不交回重写：它问的是「至少有一处像编的」，事实越密的页面分越高，
// 跟有没有写来源关系不大。610 个页面中位数 0.54，事实密集的扩写普遍 0.7–0.8；按 0.75 拦下的 5 条
// （Amazon 各国规则表、USDT 转账网络费率、火币注册、资金费结算时间、vibcg 新加坡监管页）全是如实写了来源的，
// 前 4 条你都原样上线了。vibcg 那页逐节判 0.6–0.8，补上截图说明和链接也只从 0.82 降到 0.77
const MAX_LEFTOVER: f64 = 0.75;

fn quality_questions(has_target: bool, has_slots: bool) -> Value {
    let mut q = json!({
        "substance": {
            "type": "score",
            "instructions": "这个页面的正文（`page.text`）里，具体、读者用得上的信息有多少？只看正文本身，不管写得漂不漂亮。",
            "criteria": [
                "大部分是空话、套话或重复的话，几乎找不到具体信息",
                "有少量具体信息，但被大段铺垫和泛泛而谈淹没",
                "大部分段落都有具体内容（步骤、名称、条件、例子、数字），只有少量铺垫",
                "信息密集：几乎每一段都有读者用得上的具体内容，没有凑字数的段落"
            ]
        },
        "on_topic": {
            "type": "score",
            "instructions": "这个页面的主题和站点的定位（`site.positioning`，以及站点名称和域名）有多相关？",
            "criteria": [
                "和站点定位无关，站点的读者不会来看",
                "勉强沾边，但站点的读者一般不会关心这个话题",
                "和站点定位相关，是站点读者会关心的话题",
                "正是站点定位要覆盖的核心话题"
            ]
        },
        "unsourced": {
            "type": "noul",
            "instructions": "页面正文（`page.text`）里有没有像是编出来的具体数字、价格、费率、测试结果、统计数据或亲身经历：当作事实来写，但在整个页面里都找不到依据。依据不一定紧挨着数字：写在所在表格、段落或章节开头的来源说明（如「来源：某某官网费率页，某年某月核对」）、页首的统一说明、指向出处或本站详细说明页的链接都算；用页面里已经给出的数字算出来的结果（算例、换算、差额、百分比、每月合计）也算有依据。公开、容易核实的常识（公司成立年份、产品和功能名称、官方公告里的大事）不算。要找的是像编出来的数据，不是要求每个数字都配引用。",
            "criteria": {
                "true": "至少有一处像是编出来的具体数字、测试结果或亲身经历被当成事实陈述：不是常识，整个页面里也找不到它的出处或推算依据",
                "false": "没有这类陈述；或者每一处都能在页面里找到出处（就近、表格或章节开头、页首统一说明、链接都算）或推算依据，或者明确说是举例 / 估算"
            }
        },
        "leftover": {
            "type": "noul",
            "instructions": "页面正文里混进了写给编辑、写给 AI 或者给自己看的话，读者不该看到，比如「此处插入图片」「TODO」「待补充」「作为 AI」「以下是改写后的内容」「根据你的要求」。建站模板的数据位〔…〕（见 `page.data_slots`）生成页面时会填成具体值，不算占位。教读者用 AI 的页面里给读者复制去用的示例提示词（比如「把下面这段贴进 ChatGPT」后面那段）、示例输出和前后对比，是写给读者看的内容，也不算。",
            "criteria": {
                "true": "正文里至少有一处这样的说明、占位或对话口吻（不是作为示例展示给读者的）",
                "false": "正文全部是写给读者看的内容"
            }
        }
    });
    if has_target {
        q["answers"] = json!({
            "type": "score",
            "instructions": "搜索 `target_query` 的读者看完这个页面（`page.text`），能不能得到他要的答案？",
            "criteria": [
                "页面基本没有回答这个搜索问题，或者答非所问",
                "提到了这个问题，但只有泛泛的介绍，读者看完还是不知道答案或者不知道该怎么做",
                "回答了主要部分，但缺少关键的步骤、条件、例子或对比",
                "完整回答了这个问题：给出明确答案，并有读者需要的步骤、条件、例子或对比"
            ]
        });
        if has_slots {
            q["answer_slotted"] = json!({
                "type": "noul",
                "instructions": "搜索 `target_query` 的读者要的直接答案（具体的价格、数值、数量、名称或清单），在页面正文（`page.text`）里是不是写成了〔…〕数据位？〔…〕是生成页面时按本站数据填进去的值（见 `page.data_slots`），比如「现在 1U 约〔Buy〕元」。回答这个问题的关键值落在〔…〕里算是；答案用普通文字直接写出来了，或者页面根本没有回答这个问题，都算否。"
            });
        }
    }
    q
}

/// 按阈值判一页：返回没过的原因（给人看的话）。
fn quality_reasons(q: &PageQuality) -> Vec<String> {
    let mut r = Vec::new();
    // 数据页：回答问题、信息量靠的是生成时填进去的数值，判断模型看不到，这两项不拦；
    // 答案本身在数据位里的页面，「回答问题」也不拦
    if let Some(a) = q.answers.filter(|_| !q.templated && !q.answer_slotted) {
        if a < MIN_ANSWERS {
            r.push(format!("没把目标搜索问题讲清楚（{a:.1}/3）"));
        }
    }
    if q.substance < MIN_SUBSTANCE && !q.templated {
        r.push(format!("空话多、具体信息少（{:.1}/3）", q.substance));
    }
    if q.on_topic < MIN_ON_TOPIC {
        r.push(format!("和站点定位关系不大（{:.1}/3）", q.on_topic));
    }
    if q.leftover >= MAX_LEFTOVER {
        r.push(format!("正文里像是混进了写给编辑或 AI 的话（{:.0}%）", q.leftover * 100.0));
    }
    r
}

/// 站点信息（定位没写时退回站名和域名）。
fn site_state(site: &Site, positioning: &str) -> Value {
    json!({ "name": site.name, "domain": site.domain, "positioning": positioning })
}

/// 质检要看的一「页」。正文写在代码文件里的站点（Go 模板 + 内容 .go、语言包 JSON）：
/// - 改动里有模板页：代码文件里新写的正文并进模板页一起判（模板本身只有导航和免责声明这类骨架，单看必然「空话多」）；
/// - 改动里没有页面文件：每个代码文件里新写的正文单独算一页来判（文件名就是页名）。
#[derive(Clone, Debug, PartialEq)]
pub struct Planned {
    pub file: String,
    pub new_file: bool,
    /// 并进来的正文（代码文件里新写的）；`synthetic` 时就是全部正文
    pub extra: String,
    /// 不是页面文件，正文全在 `extra` 里，不读文件
    pub synthetic: bool,
}

/// 把页面文件（managed::content_page_files）和代码文件里的新正文（managed::content_code_prose）排成要判的页。
/// `shells`：新建的壳页面（managed::shell_pages），和模板页一样把代码文件里的新正文并进来判。
pub fn plan_pages(files: &[(String, bool)], code: &[(String, String)], shells: &[String]) -> Vec<Planned> {
    let takes = |f: &str| crate::managed::template_page_file(f) || shells.iter().any(|s| s == f);
    let has_template = files.iter().any(|(f, _)| takes(f));
    let joined = code.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("\n");
    let mut out: Vec<Planned> = files
        .iter()
        .map(|(f, new_file)| Planned {
            file: f.clone(),
            new_file: *new_file,
            extra: if has_template && takes(f) { joined.clone() } else { String::new() },
            synthetic: false,
        })
        .collect();
    if !has_template {
        out.extend(code.iter().map(|(f, t)| Planned { file: f.clone(), new_file: true, extra: t.clone(), synthetic: true }));
    }
    out
}

/// 给这次改动里的页面做质检。`repo` 是工作树的仓库根目录，`pages` 来自 plan_pages。
/// `page_url` 是任务针对的页面网址，`target` 是它的目标搜索词：「有没有回答目标搜索问题」只问目标页
/// （一次改好几页的任务里，别的页面答不上目标页的问题是正常的），其它四项每页都查。
/// 每页一次请求（几个问题一起问）；任何一页调用失败就整体返回 Err，调用方按原规则走。
pub async fn check_pages(jev: &Jev, site: &Site, positioning: &str, page_url: &str, target: &str, repo: &Path, pages: &[Planned], changed: &[String], before: &HashMap<String, String>) -> Result<Vec<PageQuality>, String> {
    let target_file = target_page(page_url, &target_candidates(pages, changed));
    let mut out = Vec::new();
    for p in pages {
        let file = &p.file;
        let target = if target_file.as_deref() == Some(file.as_str()) { target } else { "" };
        let (title, text) = if p.synthetic {
            (String::new(), p.extra.clone())
        } else {
            let Ok(src) = std::fs::read_to_string(repo.join(file)) else { continue };
            let (title, mut text) = crate::managed::page_prose(&src, PAGE_CHARS);
            if !p.extra.is_empty() {
                text.push('\n');
                text.extend(p.extra.chars().take(PAGE_CHARS.saturating_sub(text.chars().count())));
            }
            (title, text)
        };
        let Some(mut q) = score_text(jev, site, positioning, target, file, &title, &text).await? else { continue };
        // 已有页面没过：再给改动前的版本打一次分，只拦这次改出来的、或者变差了的问题。
        // 并进了代码文件正文的模板页不比：比的是骨架，没意义，并进来的正文本来就是这次新写的
        if !q.reasons.is_empty() && p.extra.is_empty() {
            if let Some(old) = before.get(file) {
                if let Some(o) = score_page(jev, site, positioning, target, file, old).await? {
                    let (worse, kept) = compare(&q, &o);
                    q.reasons = worse;
                    q.inherited = kept;
                }
            }
        }
        out.push(q);
    }
    Ok(out)
}

/// 能当「任务针对的那一页」去问目标搜索词的：页面文件，和新写的代码文件（整页正文写在 Go / JSON 里）。
/// 已有的代码文件（seo.go 里给所有 ETF 页加一段描述写法这类）是很多页面共用的模板片段，不是哪一页的正文：
/// 拿它问「有没有回答目标搜索问题」答不上是必然的，任务带的搜索词还常常是另一只股票页的。其它四项照查
///
/// `changed`：这次改到的全部页面文件，包括新写正文太少、没进质检的。认「任务针对的那一页」要拿全部改到的页面来对：
/// clidm 一次改币安、欧易两篇注册教程，欧易那篇只改了标题、描述和开头（新写不到 200 字，不判），
/// 只剩币安一篇按「只改了一页」当成了任务页，拿「欧易注册」去问币安注册教程，判 0.1 拦下
pub fn target_candidates(pages: &[Planned], changed: &[String]) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = pages.iter().filter(|p| !p.synthetic || p.new_file).map(|p| (p.file.clone(), p.new_file)).collect();
    for f in changed {
        if !pages.iter().any(|p| &p.file == f) {
            out.push((f.clone(), false));
        }
    }
    out
}

/// 改动里哪个文件是任务针对的页面：只改了一页就是它；改了几页时，拿网址路径的各段和文件路径的尾部对
/// （/okx/language/ ↔ src/content/guides-src/okx/language.md 或 …/okx/language/index.md）。
/// 整条路径对不上就少对几段，但只认唯一能对上的；都对不上返回 None（没有页面问「有没有回答目标搜索问题」）。
pub fn target_page(page_url: &str, files: &[(String, bool)]) -> Option<String> {
    if files.len() == 1 {
        return Some(files[0].0.clone());
    }
    let path = page_url.split_once("://").map(|(_, rest)| rest.find('/').map(|i| &rest[i..]).unwrap_or("/")).unwrap_or(page_url);
    let path = path.split(['?', '#']).next().unwrap_or("");
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return None;
    }
    let file_segs = |f: &str| -> Vec<String> {
        let f = f.rsplit_once('.').map(|(a, _)| a).unwrap_or(f);
        let mut v: Vec<String> = f.split('/').filter(|s| !s.is_empty()).map(|s| s.to_ascii_lowercase()).collect();
        if v.last().is_some_and(|s| s == "index") {
            v.pop();
        }
        v
    };
    let lower: Vec<String> = segs.iter().map(|s| s.to_ascii_lowercase()).collect();
    for k in (1..=lower.len()).rev() {
        let tail = &lower[lower.len() - k..];
        let hits: Vec<&String> = files.iter().map(|(f, _)| f).filter(|f| file_segs(f).ends_with(tail)).collect();
        if hits.len() == 1 {
            return Some(hits[0].clone());
        }
        if hits.len() > 1 {
            return None;
        }
    }
    None
}

/// 给一份页面源文件打分；几乎没有正文（模板 / 跳转页）返回 None。
async fn score_page(jev: &Jev, site: &Site, positioning: &str, target: &str, file: &str, src: &str) -> Result<Option<PageQuality>, String> {
    let (title, text) = crate::managed::page_prose(src, PAGE_CHARS);
    score_text(jev, site, positioning, target, file, &title, &text).await
}

/// 正文里有模板数据位（managed::template_slots 换出来的〔…〕）时告诉判断模型那是建站时填进去的具体值，
/// 不然它会把〔Name〕当成没写完
fn page_state(file: &str, title: &str, text: &str) -> Value {
    let mut page = json!({ "path": file, "title": title, "text": text });
    if text.contains('〔') {
        page["data_slots"] = json!("这是建站模板：正文里〔…〕的地方在生成页面时按本站数据填入具体值（名称、数量、费率、网络、日期、列表等，〔〕里是取值的函数和参数），读者看到的是这些具体值，不是没写完的占位。判断信息量、判断有没有混进写给编辑或 AI 的话时，都把〔…〕当作已经填好的具体信息。");
    }
    page
}

/// 给一页的标题和正文打分；几乎没有正文返回 None。
async fn score_text(jev: &Jev, site: &Site, positioning: &str, target: &str, file: &str, title: &str, text: &str) -> Result<Option<PageQuality>, String> {
    if crate::managed::text_units(text) < 100 {
        return Ok(None);
    }
    let state = json!({
        "site": site_state(site, positioning),
        "target_query": target,
        "page": page_state(file, title, text),
    });
    let has_target = !target.trim().is_empty();
    let a = jev.ask(state, quality_questions(has_target, text.contains('〔'))).await?;
    let mut q = PageQuality {
        page: file.to_string(),
        answers: if target.trim().is_empty() { None } else { score(&a, "answers") },
        substance: score(&a, "substance").unwrap_or(3.0),
        on_topic: score(&a, "on_topic").unwrap_or(3.0),
        unsourced: noul(&a, "unsourced").unwrap_or(0.0),
        leftover: noul(&a, "leftover").unwrap_or(0.0),
        templated: slot_share(text) >= DATA_SLOT_SHARE,
        answer_slotted: has_target && noul(&a, "answer_slotted").is_some_and(|p| p >= 0.5),
        ..Default::default()
    };
    q.reasons = quality_reasons(&q);
    Ok(Some(q))
}

/// 分数允许的波动：同一个页面再问一次，分数也会有一点上下
const SCORE_SLACK: f64 = 0.3;
const RATE_SLACK: f64 = 0.1;

/// 「原来就有」也有底线：已经不及格的维度每轮再差一点都算「没变差」，几轮下来会一路滑下去（棘轮）。
/// 低于及格线再减这么多（分数）/ 再加这么多（比例）的，不管改动前是多少都算变差。
const SCORE_FLOOR: f64 = 0.5;
const RATE_FLOOR: f64 = 0.15;

/// 改动后和改动前比：(这次改出来或变差了的问题, 原来就有、没变差的问题)。
fn compare(new: &PageQuality, old: &PageQuality) -> (Vec<String>, Vec<String>) {
    let old_reasons = quality_reasons(old);
    let was = |prefix: &str| old_reasons.iter().any(|r| r.starts_with(prefix));
    let mut worse = Vec::new();
    let mut kept = Vec::new();
    for r in &new.reasons {
        let prefix = r.split('（').next().unwrap_or(r);
        let held = was(prefix)
            && match prefix {
                p if p.starts_with("没把目标") => new.answers.unwrap_or(3.0) >= (old.answers.unwrap_or(3.0) - SCORE_SLACK).max(MIN_ANSWERS - SCORE_FLOOR),
                p if p.starts_with("空话多") => new.substance >= (old.substance - SCORE_SLACK).max(MIN_SUBSTANCE - SCORE_FLOOR),
                p if p.starts_with("和站点定位") => new.on_topic >= (old.on_topic - SCORE_SLACK).max(MIN_ON_TOPIC - SCORE_FLOOR),
                p if p.starts_with("正文里像是") => new.leftover <= (old.leftover + RATE_SLACK).min(MAX_LEFTOVER + RATE_FLOOR),
                _ => false,
            };
        if held { kept.push(r.clone()) } else { worse.push(r.clone()) }
    }
    (worse, kept)
}

/// 质检没过的页面合成一句判定（空＝全部通过）。
pub fn gate_verdict(results: &[PageQuality]) -> String {
    results
        .iter()
        .filter(|q| !q.reasons.is_empty())
        .map(|q| format!("{}：{}", q.page, q.reasons.join("、")))
        .collect::<Vec<_>>()
        .join("；")
}

// ---------- 2. 运营机会按相关度排序 ----------

/// 每次最多问多少条（一次请求里每条一个问题，共享同一份站点信息）
const RANK_BATCH: usize = 20;
/// 和搜索词无关的机会（抓取问题、站点地图、页面速度、图片、结构化数据、收益）不打相关度——没有词可判，打出来只会是「无关」
fn rankable(kind: &str) -> bool {
    !matches!(kind, "crawl_issue" | "sitemap_error" | "slow" | "img_audit" | "schema" | "low_rpm" | "stale" | "stale_year")
}

#[derive(Serialize, Deserialize, Default)]
struct CachedRel {
    sig: String,
    rel: f64,
}

/// 这条机会拿去判断的内容：页面 + 搜索词（同样的内容不重复问）
fn opp_sig(o: &crate::site_ops::Opportunity, positioning: &str) -> String {
    use sha2::{Digest, Sha256};
    let qs: Vec<&str> = o.queries.iter().map(|q| q.key.as_str()).collect();
    format!("{:x}", Sha256::digest(format!("{}\n{}\n{}\n{}", positioning, o.page, o.target, qs.join("|")).as_bytes()))[..16].to_string()
}

fn opp_state(o: &crate::site_ops::Opportunity) -> Value {
    let mut queries: Vec<&str> = o.queries.iter().take(8).map(|q| q.key.as_str()).collect();
    if queries.is_empty() && !o.target.is_empty() {
        queries.push(o.target.as_str());
    }
    json!({ "page": o.page, "title": o.title, "queries": queries })
}

/// 按相关度调整分数：完全无关的只剩 1/4，非常相关的保持原样，然后整体重新排序。
fn apply_relevance(opps: &mut [crate::site_ops::Opportunity]) {
    for o in opps.iter_mut() {
        if let Some(rel) = o.relevance {
            o.score *= 0.25 + 0.75 * (rel / 3.0).clamp(0.0, 1.0);
        }
    }
    opps.sort_by(|a, b| b.score.total_cmp(&a.score));
}

/// 给运营机会打相关度并重新排序。结果缓存在站点数据目录（同样的搜索词不重复问）；
/// 站点没写定位、没配 Jev 或调用失败时原样返回（失败的那一批不打分）。
pub async fn rank_opportunities(jev: &Jev, site: &Site, site_dir: &Path, opps: &mut Vec<crate::site_ops::Opportunity>) {
    let positioning = crate::site_stage::load_positioning(site_dir).text;
    if positioning.trim().is_empty() {
        return; // 没有定位就没有「相关」的参照
    }
    let path = crate::site_data::cache_dir(site_dir).join("jev_relevance.json");
    let mut cache: HashMap<String, CachedRel> = crate::store_file::read_or_quarantine(&path);
    let mut todo: Vec<usize> = Vec::new();
    for (i, o) in opps.iter_mut().enumerate() {
        if !rankable(&o.kind) {
            continue;
        }
        let sig = opp_sig(o, &positioning);
        match cache.get(&o.key) {
            Some(c) if c.sig == sig => o.relevance = Some(c.rel),
            _ => todo.push(i),
        }
    }
    for chunk in todo.chunks(RANK_BATCH) {
        let items: Vec<Value> = chunk.iter().map(|&i| opp_state(&opps[i])).collect();
        let mut questions = serde_json::Map::new();
        for n in 0..chunk.len() {
            questions.insert(
                format!("o{n}"),
                json!({
                    "type": "score",
                    "instructions": format!("搜索 `opportunities[{n}].queries` 这些词的人（他们会落到页面 `opportunities[{n}].page`），和这个站点的定位（`site.positioning`）有多相关？"),
                    "criteria": [
                        "无关：这些搜索的人想要的东西和站点没关系（同名词误撞、完全不同的领域、只是想找别的品牌或网站）",
                        "沾点边，但这些搜索的人大多不是这个站点的读者",
                        "相关：这些搜索的人是站点的目标读者，站点能回答他们的问题",
                        "非常相关：这正是站点定位要覆盖的核心需求"
                    ]
                }),
            );
        }
        let state = json!({ "site": site_state(site, &positioning), "opportunities": items });
        let Ok(a) = jev.ask(state, Value::Object(questions)).await else { continue };
        for (n, &i) in chunk.iter().enumerate() {
            if let Some(rel) = score(&a, &format!("o{n}")) {
                opps[i].relevance = Some(rel);
                cache.insert(opps[i].key.clone(), CachedRel { sig: opp_sig(&opps[i], &positioning), rel });
            }
        }
    }
    // 只留现在还在的机会，缓存不无限长大
    let live: std::collections::HashSet<&str> = opps.iter().map(|o| o.key.as_str()).collect();
    cache.retain(|k, _| live.contains(k.as_str()));
    let _ = crate::sites::write_json(&path, &cache, false);
    apply_relevance(opps);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prose_in_code_files_is_merged_into_template_pages_or_judged_on_its_own() {
        let files = |v: &[&str]| v.iter().map(|f| (f.to_string(), false)).collect::<Vec<_>>();
        let code = vec![("internal/webapp/region_content.go".to_string(), "香港证监会持牌的虚拟资产交易平台共 13 家".to_string())];
        // vibcg：模板页 + 内容 .go：正文并进模板页，.go 不单独算一页
        let p = plan_pages(&files(&["internal/webapp/templates/region-regulation.gohtml"]), &code, &[]);
        assert_eq!(p.len(), 1);
        assert!(!p[0].synthetic && p[0].extra.contains("13 家"));
        // vibgg：没有页面文件，正文全在语言包里：每个文件单独算一页
        let locales = vec![("internal/i18n/locales/en.json".to_string(), "Fees are charged on position value".to_string()), ("internal/i18n/locales/zh-Hant.json".to_string(), "按倉位價值收費".to_string())];
        let p = plan_pages(&[], &locales, &[]);
        assert_eq!(p.iter().map(|x| (x.file.as_str(), x.synthetic, x.extra.as_str())).collect::<Vec<_>>(), vec![("internal/i18n/locales/en.json", true, "Fees are charged on position value"), ("internal/i18n/locales/zh-Hant.json", true, "按倉位價值收費")]);
        // 普通 Markdown 站顺手改了个 .ts：页面照常，代码正文单独一页，不往 Markdown 里并
        let p = plan_pages(&files(&["src/content/a.md"]), &[("src/data/topics.ts".to_string(), "x".to_string())], &[]);
        assert_eq!((p.len(), p[0].extra.as_str(), p[1].synthetic), (2, "", true));
        // 没有代码正文：和以前一样
        assert_eq!(plan_pages(&files(&["a.md"]), &[], &[]), vec![Planned { file: "a.md".into(), new_file: false, extra: String::new(), synthetic: false }]);
    }

    #[test]
    fn shared_code_files_are_not_asked_the_target_query() {
        // stocknas：只改了已有的 internal/web/seo.go（所有 ETF 页共用的描述写法），任务网址 /en/stock/SGOV、搜索词是 SOXL 的
        let mut p = plan_pages(&[], &[("internal/web/seo.go".to_string(), "x".to_string())], &[]);
        p[0].new_file = false;
        assert!(target_candidates(&p, &[]).is_empty());
        assert_eq!(target_page("https://stocknas.com/en/stock/SGOV", &target_candidates(&p, &[])), None);
        // 新写的代码文件（整页正文在 austrac_en.go 里）照问
        p[0].new_file = true;
        assert_eq!(target_page("https://vibcg.com/en/austrac", &target_candidates(&p, &[])).as_deref(), Some("internal/web/seo.go"));
        // 页面文件照问
        let p = plan_pages(&[("src/content/a.md".to_string(), false)], &[], &[]);
        assert_eq!(target_candidates(&p, &[]).len(), 1);
    }

    #[test]
    fn target_query_is_only_asked_of_the_tasks_own_page() {
        let files = |v: &[&str]| v.iter().map(|f| (f.to_string(), false)).collect::<Vec<_>>();
        // 一次改两页：网址 /okx/language/ 对上 okx/language.md，币安那页不问「有没有回答目标搜索问题」
        let two = files(&["src/content/guides-src/binance/language.md", "src/content/guides-src/okx/language.md"]);
        assert_eq!(target_page("https://bnvar.com/okx/language/", &two).as_deref(), Some("src/content/guides-src/okx/language.md"));
        // 目录式页面 index.md、大小写、网址带参数都能对上
        let idx = files(&["content/OKX/Language/index.md", "content/okx/fees.md"]);
        assert_eq!(target_page("https://x.com/okx/language/?utm=1", &idx).as_deref(), Some("content/OKX/Language/index.md"));
        // 网址比文件路径多一级（/guides/okx/language/ ↔ okx/language.md）：少对一段也行
        assert_eq!(target_page("/guides/okx/language/", &two).as_deref(), Some("src/content/guides-src/okx/language.md"));
        // 只剩一段还对上好几个（两家都有 language.md）：认不出来就都不问
        assert_eq!(target_page("/language/", &two), None);
        assert_eq!(target_page("https://x.com/", &two), None);
        // 只改了一页：就是它，网址对不对得上都无所谓（和以前一样）
        let one = files(&["src/content/a.md"]);
        assert_eq!(target_page("https://x.com/nothing-like-it/", &one).as_deref(), Some("src/content/a.md"));
    }

    #[test]
    fn existing_problems_that_did_not_get_worse_do_not_block() {
        let mk = |leftover: f64, substance: f64| {
            let mut q = PageQuality { page: "a.md".into(), answers: None, substance, on_topic: 3.0, unsourced: 0.0, leftover, ..Default::default() };
            q.reasons = quality_reasons(&q);
            q
        };
        // 改动前 89% 像有遗留说明，改完 75%：原来就有的问题，没变差，不拦
        let (worse, kept) = compare(&mk(0.75, 2.5), &mk(0.89, 2.5));
        assert!(worse.is_empty() && kept.len() == 1, "{worse:?} {kept:?}");
        // 改动前没问题、改完才有：拦
        let (worse, _) = compare(&mk(0.8, 2.5), &mk(0.3, 2.5));
        assert_eq!(worse.len(), 1);
        // 原来就空话多，改完更空了：拦
        let (worse, _) = compare(&mk(0.1, 0.8), &mk(0.1, 1.4));
        assert_eq!(worse.len(), 1);
        // 棘轮：原来 1.2（已不及格），改完 1.0 在 0.3 的波动内，但低于地板 1.0 以下就算变差；1.1 还算没变差
        assert!(compare(&mk(0.1, 1.1), &mk(0.1, 1.2)).0.is_empty());
        assert_eq!(compare(&mk(0.1, 0.95), &mk(0.1, 1.2)).0.len(), 1);
        assert_eq!(compare(&mk(0.95, 2.5), &mk(0.89, 2.5)).0.len(), 1, "遗留说明的比例超过地板 0.9 算变差");
    }

    use crate::site_ops::Opportunity;

    fn page(answers: Option<f64>, substance: f64, on_topic: f64, unsourced: f64, leftover: f64) -> PageQuality {
        let mut q = PageQuality { page: "src/content/a.md".into(), answers, substance, on_topic, unsourced, leftover, reasons: vec![], inherited: vec![], templated: false, answer_slotted: false };
        q.reasons = quality_reasons(&q);
        q
    }

    #[test]
    fn a_solid_page_passes_and_each_weakness_has_its_own_reason() {
        assert!(page(Some(2.6), 2.4, 2.8, 0.1, 0.02).reasons.is_empty());
        assert!(page(Some(1.0), 2.4, 2.8, 0.1, 0.02).reasons[0].contains("目标搜索问题"));
        assert!(page(None, 1.2, 2.8, 0.1, 0.02).reasons[0].contains("空话多"));
        assert!(page(None, 2.4, 0.4, 0.1, 0.02).reasons[0].contains("站点定位"));
        assert!(page(None, 2.4, 2.8, 0.95, 0.02).reasons.is_empty(), "数据来源存疑只记分、不拦");
        assert!(page(None, 2.4, 2.8, 0.1, 0.8).reasons[0].contains("写给编辑或 AI"));
        let bad = page(Some(0.8), 1.0, 2.8, 0.1, 0.02);
        assert_eq!(gate_verdict(&[bad.clone(), page(None, 2.5, 2.5, 0.0, 0.0)]), format!("src/content/a.md：{}", bad.reasons.join("、")));
    }

    #[test]
    fn data_pages_are_not_blocked_on_what_their_data_slots_hide() {
        // excxf 币对比较页：答案、例子、费率差全是生成时填的数据，判断模型看到的是〔数据〕
        let data = "On 〔数据〕, 〔数据〕 coins can be withdrawn from both 〔数据〕 and 〔数据〕. 〔数据〕 charges less for 〔数据〕 of them, 〔数据〕 for 〔数据〕, and 〔数据〕 cost the same.\n\
            Taking 〔数据〕 as an example: withdrawing once a week, 〔数据〕 saves 〔数据〕 〔数据〕 each time, about 〔数据〕 〔数据〕 a year at current fees.";
        assert!(slot_share(data) >= DATA_SLOT_SHARE, "{}", slot_share(data));
        // 手写页面偶尔插个站名、日期：不算
        let prose = "〔SiteName〕 compares withdrawal fees. Each exchange prices every coin and network on its own and changes those prices on its own schedule, \
            so the two fee lists rarely match. Fees are charged in the coin you withdraw, so the two figures in a row compare directly. Updated 〔Date〕.";
        assert!(slot_share(prose) < DATA_SLOT_SHARE, "{}", slot_share(prose));
        assert_eq!(slot_share("没有数据位的正文"), 0.0);
        let mut q = page(Some(1.4), 1.1, 3.0, 0.1, 0.4);
        assert_eq!(q.reasons.len(), 2);
        q.templated = true;
        assert!(quality_reasons(&q).is_empty());
        // 另外三项照拦
        q.on_topic = 0.4;
        q.leftover = 0.9;
        assert_eq!(quality_reasons(&q).len(), 2);
    }

    #[test]
    fn shell_pages_take_the_prose_written_into_data_files() {
        let code = vec![("src/data/filters.ts".to_string(), "Most 3 oz cans have between 50 and 120 kcal.".to_string())];
        let p = plan_pages(&[("src/pages/cat-food/calories.astro".to_string(), true)], &code, &["src/pages/cat-food/calories.astro".to_string()]);
        assert_eq!(p.len(), 1);
        assert!(!p[0].synthetic && p[0].extra.contains("Most 3 oz"));
    }

    #[test]
    fn the_task_page_is_picked_among_all_changed_pages_not_only_judged_ones() {
        // clidm：币安那篇大改进了质检，欧易那篇（任务页）只改了标题、描述，没进质检
        let p = vec![Planned { file: "src/content/guides/binance-register.mdx".into(), new_file: false, extra: String::new(), synthetic: false }];
        let changed = vec!["src/content/guides/binance-register.mdx".to_string(), "src/content/guides/okx-register.mdx".to_string()];
        let names = target_candidates(&p, &changed);
        assert_eq!(names.len(), 2);
        assert_eq!(target_page("https://clidm.com/guides/okx-register/", &names).as_deref(), Some("src/content/guides/okx-register.mdx"));
        // 真的只改了一页：还是它
        assert_eq!(target_page("https://clidm.com/guides/okx-register/", &target_candidates(&p, &changed[..1])).as_deref(), Some("src/content/guides/binance-register.mdx"));
    }

    #[test]
    fn answer_written_as_a_data_slot_is_not_blocked_on_answers() {
        // otcby 人民币换算页：「1U 等于多少人民币」答案是〔Buy〕，数据位只占全页 9%，不算数据页
        let mut q = page(Some(1.3), 1.7, 3.0, 0.1, 0.5);
        assert_eq!(q.reasons, vec!["没把目标搜索问题讲清楚（1.3/3）".to_string()]);
        q.answer_slotted = true;
        assert!(quality_reasons(&q).is_empty());
        // 信息量照拦（答案在数据位里不代表全页都是数据）
        q.substance = 1.0;
        assert_eq!(quality_reasons(&q).len(), 1);
    }

    #[test]
    fn page_prose_keeps_reader_text_and_the_title_only() {
        let src = "---\ntitle: \"如何开户\"\ndescription: x\n---\nimport Hero from '../Hero.astro';\n\n## 第一步\n\n打开<a href=\"/x\">官网</a>，点注册。\n\n```bash\nnpm i\n```\n最后完成验证。\n";
        let (title, body) = crate::managed::page_prose(src, 1000);
        assert_eq!(title, "如何开户");
        assert_eq!(body, "## 第一步\n打开官网，点注册。\n最后完成验证。\n");
        assert_eq!(crate::managed::page_prose(&"字".repeat(50), 10).1.chars().count(), 10);
        // 数据驱动的模板页：数据位留着，并告诉判断模型这些地方会填具体值
        let (_, body) = crate::managed::page_prose("<p>{{$c.Symbol}} 在 {{len .Exchanges}} 家交易所上线{{if .X}}：{{end}}</p>", 1000);
        assert_eq!(body, "〔Symbol〕 在 〔Exchanges 数〕 家交易所上线 ：\n");
        assert!(page_state("t.html", "", &body)["data_slots"].is_string());
        assert!(page_state("a.md", "", "普通正文").get("data_slots").is_none());
    }

    #[test]
    fn only_new_pages_and_big_rewrites_get_checked() {
        let long: String = (0..30).map(|i| format!("+这是第{i}段新加的正文内容，讲清楚一个具体的步骤。\n")).collect();
        let diff = format!(
            "diff --git a/src/content/new.md b/src/content/new.md\nnew file mode 100644\n+---\n+title: 新页\n+---\n+短\n\
             diff --git a/src/content/old.md b/src/content/old.md\n{long}\
             diff --git a/src/content/meta.md b/src/content/meta.md\n-description: 旧\n+description: 新\n\
             diff --git a/src/styles/a.css b/src/styles/a.css\nnew file mode 100644\n+body{{}}\n"
        );
        let files = crate::managed::content_page_files(&diff);
        assert_eq!(files, vec![("src/content/new.md".to_string(), true), ("src/content/old.md".to_string(), false)]);
    }

    #[test]
    fn existing_plans_get_both_jev_rules_on_by_default() {
        // 老方案文件里没有这两个字段：读出来都是开（接上 TypeSafe 才真正生效），用户不用逐个去改
        let g: crate::managed::ManagedGroup = serde_json::from_str(r#"{"id":"g1","name":"方案"}"#).unwrap();
        assert!(g.jev_gate && g.skip_offtopic);
        let off: crate::managed::ManagedGroup = serde_json::from_str(r#"{"id":"g1","name":"方案","jev_gate":false,"skip_offtopic":false}"#).unwrap();
        assert!(!off.jev_gate && !off.skip_offtopic);
    }

    #[test]
    fn page_without_a_target_query_skips_the_answer_question() {
        assert!(quality_questions(false, true).get("answers").is_none());
        assert!(quality_questions(true, false).get("answers").is_some());
        // 只有正文里有数据位时才问答案在不在数据位里
        assert!(quality_questions(true, false).get("answer_slotted").is_none());
        assert!(quality_questions(true, true).get("answer_slotted").is_some());
        assert!(quality_questions(false, true).get("answer_slotted").is_none());
    }

    fn opp(key: &str, kind: &str, score: f64, rel: Option<f64>) -> Opportunity {
        Opportunity { key: key.into(), kind: kind.into(), score, relevance: rel, ..Default::default() }
    }

    #[test]
    fn irrelevant_queries_sink_below_smaller_relevant_ones() {
        let mut v = vec![opp("big-but-offtopic", "low_ctr", 100.0, Some(0.0)), opp("small-core", "striking", 60.0, Some(3.0)), opp("crawl", "crawl_issue", 40.0, None)];
        apply_relevance(&mut v);
        assert_eq!(v.iter().map(|o| o.key.as_str()).collect::<Vec<_>>(), vec!["small-core", "crawl", "big-but-offtopic"]);
        assert_eq!(v[2].score, 25.0, "完全无关只剩四分之一");
        assert!(!rankable("sitemap_error") && rankable("content_gap"));
    }

    #[test]
    fn the_same_queries_are_not_asked_twice_but_new_ones_are() {
        let mut a = opp("k", "low_ctr", 1.0, None);
        a.queries = vec![crate::site_data::Row { key: "如何开户".into(), ..Default::default() }];
        let s1 = opp_sig(&a, "数字货币交易所评测");
        assert_eq!(s1, opp_sig(&a, "数字货币交易所评测"));
        a.queries.push(crate::site_data::Row { key: "手续费".into(), ..Default::default() });
        assert_ne!(s1, opp_sig(&a, "数字货币交易所评测"));
        assert_ne!(s1, opp_sig(&opp("k", "low_ctr", 1.0, None), "别的定位"));
    }
}
