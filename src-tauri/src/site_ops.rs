//! 站点运营：机会规则（Pilot 按固定规则从缓存数据里算，可解释、可复现）、
//! 待处理队列、改动分类（第 4 档白名单由 Pilot 按文件差异判定，不信任模型自报的类型）。
//! 运行器（扫描 / 体检 / 周报 / 复盘、调度）见 site_runner。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::site_data::{cache_dir, read_json, Row};
use crate::sites::Site;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Opportunity {
    /// 稳定键：类型 + 页面（+ 查询词），用于去重与「驳回后不再提」。
    pub key: String,
    /// low_ctr | striking | declining | content_gap | crawl_issue | sitemap_error | cannibal | stale_year | stale
    pub kind: String,
    pub title: String,
    pub page: String,
    #[serde(default)]
    pub queries: Vec<Row>,
    pub clicks: f64,
    pub impressions: f64,
    pub ctr: f64,
    pub position: f64,
    #[serde(default)]
    pub prev_clicks: f64,
    /// 粗略的「每月可多拿到的点击」，用于排序。
    pub score: f64,
    /// 预计的改动类型：meta | content | internal_links | new_content | technical
    pub change: String,
    /// 给人和模型看的依据（不含凭据；数字只用于判断，不写进仓库）。
    pub evidence: String,
    /// 这条是从哪来的：data（数据规则 / 数据）| gap（内容缺口）| topic（选题清单）| positioning（按站点定位推导）
    /// | health（体检）| manual（手动加入）。空＝老数据，按 kind 推断。
    #[serde(default)]
    pub source: String,
    /// 目标查询词（新内容、计划项里 AI 给的）。
    #[serde(default)]
    pub target: String,
    /// AI 计划时写下的预期效果（见 managed::Expect）：复盘按它对比。
    #[serde(default)]
    pub expect_metric: String,
    #[serde(default)]
    pub expect_query: String,
    #[serde(default)]
    pub expect_note: String,
    /// 分批任务：这一批要改的页面路径（空＝第一批，由 AI 自己挑）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub batch: Vec<String>,
    /// 分批任务：这一批之后还要改的页面路径
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub batch_rest: Vec<String>,
    /// 分批任务：这是第几批（0 / 1＝第一批）
    #[serde(default, skip_serializing_if = "first_batch")]
    pub batch_no: u32,
    /// 判断模型（Jev）给的「这组搜索词和站点定位的相关度」0–3；None＝没打（没配 Jev / 站点没写定位 / 技术类机会）。
    /// score 已经按它调整过。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relevance: Option<f64>,
}

/// 各排名位置的大致点击率（用于判断「点击率是否明显偏低」，只求量级正确）。
pub fn expected_ctr(position: f64) -> f64 {
    const CURVE: [f64; 10] = [0.28, 0.15, 0.10, 0.07, 0.05, 0.04, 0.03, 0.025, 0.02, 0.018];
    if position < 1.0 {
        return CURVE[0];
    }
    let i = position.floor() as usize;
    if i >= 10 {
        return (0.018 * 10.0 / position).max(0.002);
    }
    let lo = CURVE[i - 1];
    let hi = CURVE.get(i).copied().unwrap_or(0.016);
    lo + (hi - lo) * (position - position.floor())
}

fn pct(v: f64) -> String {
    format!("{:.1}%", v * 100.0)
}

pub fn path_of(url: &str) -> String {
    url.split_once("://")
        .map(|(_, rest)| rest.find('/').map(|i| rest[i..].to_string()).unwrap_or_else(|| "/".into()))
        .unwrap_or_else(|| url.to_string())
}

/// 从缓存算出机会列表（按 score 降序，每类最多 10 条）。没有数据就是空列表。
/// 页面体检记的是构建产物里的路径（/es-ar/xxx/）：补上站点域名，界面上才能在浏览器打开
pub fn with_full_pages(mut opps: Vec<Opportunity>, domain: &str) -> Vec<Opportunity> {
    let d = domain.trim().trim_end_matches('/');
    if !d.is_empty() {
        for o in opps.iter_mut().filter(|o| o.page.starts_with('/')) {
            o.page = format!("https://{d}{}", o.page);
        }
    }
    opps
}

/// 网址是不是本站域名下的（含 www；站点没填域名就都算）
fn own_host(url: &str, domain: &str) -> bool {
    let d = domain.trim().trim_end_matches('/').to_ascii_lowercase();
    if d.is_empty() {
        return true;
    }
    let host = url.split("://").nth(1).unwrap_or(url).split(['/', '?', '#']).next().unwrap_or_default().split(':').next().unwrap_or_default().to_ascii_lowercase();
    let bare = |h: &str| h.strip_prefix("www.").unwrap_or(h).to_string();
    bare(&host) == bare(&d)
}

pub fn opportunities(site: &Site, site_dir: &Path) -> Vec<Opportunity> {
    let dir = cache_dir(site_dir);
    let min_impr = site.ops.min_impressions.max(10) as f64;
    let qp: Vec<Row> = read_json(&dir, "gsc_query_page.json");
    let pages: Vec<Row> = read_json(&dir, "gsc_pages.json");
    let pages_prev: Vec<Row> = read_json(&dir, "gsc_pages_prev.json");
    let queries: Vec<Row> = read_json(&dir, "gsc_queries.json");
    let mut out: Vec<Opportunity> = Vec::new();

    // 页面 → 它的查询词
    let mut by_page: HashMap<&str, Vec<&Row>> = HashMap::new();
    for r in &qp {
        by_page.entry(r.key2.as_str()).or_default().push(r);
    }
    let top_queries = |page: &str, pred: &dyn Fn(&Row) -> bool| -> Vec<Row> {
        let mut v: Vec<Row> = by_page.get(page).map(|rs| rs.iter().filter(|r| pred(r)).map(|r| (*r).clone()).collect()).unwrap_or_default();
        v.sort_by(|a, b| b.impressions.total_cmp(&a.impressions));
        v.truncate(8);
        v
    };

    // 1) 排名靠前但点击率明显偏低 → 改标题 / 描述
    let mut low = Vec::new();
    for p in &pages {
        if p.impressions < min_impr || p.position > 10.0 || p.position <= 0.0 {
            continue;
        }
        let exp = expected_ctr(p.position);
        if p.ctr >= exp * 0.5 {
            continue;
        }
        let qs = top_queries(&p.key, &|r: &Row| r.position <= 12.0);
        low.push(Opportunity {
            key: format!("low_ctr:{}", p.key),
            kind: "low_ctr".into(),
            title: format!("{} 排名靠前但点击率偏低", path_of(&p.key)),
            page: p.key.clone(),
            source: "data".into(),
            target: String::new(),
            evidence: format!(
                "近 28 天平均排名 {:.1}、展现 {:.0}、点击率 {}，同排名的常见点击率约 {}。标题和描述可能没有回应搜索意图。",
                p.position, p.impressions, pct(p.ctr), pct(exp)
            ),
            queries: qs,
            clicks: p.clicks,
            impressions: p.impressions,
            ctr: p.ctr,
            position: p.position,
            prev_clicks: 0.0,
            score: p.impressions * (exp - p.ctr),
            change: "meta".into(),
            expect_metric: String::new(),
            expect_query: String::new(),
            expect_note: String::new(),
            relevance: None,
            batch: Vec::new(),
            batch_rest: Vec::new(),
            batch_no: 0,
        });
    }
    // 2) 排名 8–20（第一页边缘 / 第二页）→ 补内容、加内链
    let mut striking = Vec::new();
    for p in &pages {
        let qs = top_queries(&p.key, &|r: &Row| (8.0..=20.0).contains(&r.position) && r.impressions >= min_impr / 2.0);
        if qs.is_empty() {
            continue;
        }
        let impr: f64 = qs.iter().map(|q| q.impressions).sum();
        let pos: f64 = qs.iter().map(|q| q.position * q.impressions).sum::<f64>() / impr.max(1.0);
        let clicks: f64 = qs.iter().map(|q| q.clicks).sum();
        striking.push(Opportunity {
            key: format!("striking:{}", p.key),
            kind: "striking".into(),
            title: format!("{} 有 {} 个查询词排在 8–20 位", path_of(&p.key), qs.len()),
            page: p.key.clone(),
            source: "data".into(),
            target: String::new(),
            evidence: format!(
                "这些查询词近 28 天合计展现 {impr:.0}、平均排名 {pos:.1}。补充对应内容、加站内链接，有机会进到前几位。"
            ),
            queries: qs,
            clicks,
            impressions: impr,
            ctr: if impr > 0.0 { clicks / impr } else { 0.0 },
            position: pos,
            prev_clicks: 0.0,
            score: impr * (expected_ctr(5.0) - expected_ctr(pos)).max(0.0),
            change: "content".into(),
            expect_metric: String::new(),
            expect_query: String::new(),
            expect_note: String::new(),
            relevance: None,
            batch: Vec::new(),
            batch_rest: Vec::new(),
            batch_no: 0,
        });
    }
    // 3) 点击明显下滑（与前 28 天比）
    let prev: HashMap<&str, &Row> = pages_prev.iter().map(|r| (r.key.as_str(), r)).collect();
    let mut declining = Vec::new();
    for p in &pages {
        let Some(old) = prev.get(p.key.as_str()) else { continue };
        if old.clicks < 10.0 || p.clicks > old.clicks * 0.7 {
            continue;
        }
        declining.push(Opportunity {
            key: format!("declining:{}", p.key),
            kind: "declining".into(),
            title: format!("{} 点击下滑 {:.0}%", path_of(&p.key), (1.0 - p.clicks / old.clicks) * 100.0),
            page: p.key.clone(),
            source: "data".into(),
            target: String::new(),
            evidence: format!(
                "近 28 天点击 {:.0}（前 28 天 {:.0}），平均排名 {:.1} → {:.1}。先查是内容过时、排名被挤还是季节性。",
                p.clicks, old.clicks, old.position, p.position
            ),
            queries: top_queries(&p.key, &|_| true),
            clicks: p.clicks,
            impressions: p.impressions,
            ctr: p.ctr,
            position: p.position,
            prev_clicks: old.clicks,
            score: old.clicks - p.clicks,
            change: "content".into(),
            expect_metric: String::new(),
            expect_query: String::new(),
            expect_note: String::new(),
            relevance: None,
            batch: Vec::new(),
            batch_rest: Vec::new(),
            batch_no: 0,
        });
    }
    // 4) 有需求但没有像样的页面（所有页面都排在 20 名以后）
    let mut best: HashMap<&str, f64> = HashMap::new();
    for r in &qp {
        let b = best.entry(r.key.as_str()).or_insert(f64::MAX);
        if r.position < *b {
            *b = r.position;
        }
    }
    let mut gap = Vec::new();
    for q in &queries {
        if q.impressions < min_impr || best.get(q.key.as_str()).is_some_and(|b| *b <= 20.0) || q.position <= 20.0 {
            continue;
        }
        gap.push(Opportunity {
            key: format!("content_gap:{}", q.key),
            kind: "content_gap".into(),
            title: format!("「{}」有搜索需求，但没有页面排进前 20", q.key),
            page: String::new(),
            source: "gap".into(),
            target: q.key.clone(),
            evidence: format!("近 28 天展现 {:.0}，最好的页面排在 {:.0} 位左右。可以考虑写一篇专门回应它的内容。", q.impressions, q.position),
            queries: vec![q.clone()],
            clicks: q.clicks,
            impressions: q.impressions,
            ctr: q.ctr,
            position: q.position,
            prev_clicks: 0.0,
            score: q.impressions * expected_ctr(8.0),
            change: "new_content".into(),
            expect_metric: String::new(),
            expect_query: String::new(),
            expect_note: String::new(),
            relevance: None,
            batch: Vec::new(),
            batch_rest: Vec::new(),
            batch_no: 0,
        });
    }
    // 5) 技术问题：Bing 抓取错误、Search Console sitemap 报错
    let mut tech = Vec::new();
    let crawl: Vec<crate::bing::CrawlIssue> = read_json(&dir, "bing_crawl.json");
    for c in crawl.iter().filter(|c| c.http_code >= 400).take(20) {
        tech.push(Opportunity {
            key: format!("crawl_issue:{}", c.url),
            kind: "crawl_issue".into(),
            title: format!("Bing 抓取 {} 返回 {}", path_of(&c.url), c.http_code),
            page: c.url.clone(),
            evidence: "Bing 报告这个网址抓取失败。检查是否为死链、是否该加跳转，或从站内链接 / sitemap 里移除。".into(),
            score: 5.0,
            change: "technical".into(),
            ..Default::default()
        });
    }
    let sitemaps: serde_json::Value = read_json(&dir, "gsc_sitemaps.json");
    // 已经改交了能用的地址、不再提醒的旧 sitemap
    let replaced = crate::sitemap_fix::ignored(site_dir);
    for s in sitemaps.as_array().cloned().unwrap_or_default() {
        let errors = s["errors"].as_str().and_then(|v| v.parse::<i64>().ok()).or(s["errors"].as_i64()).unwrap_or(0);
        let path = s["path"].as_str().unwrap_or_default().to_string();
        // 网域资源（sc-domain:）里有所有子域名的 sitemap：只算本站域名（含 www）的，别的子域名不是这个站的问题
        if errors > 0 && !replaced.contains(&path) && own_host(&path, &site.domain) {
            tech.push(Opportunity {
                key: format!("sitemap_error:{path}"),
                kind: "sitemap_error".into(),
                title: format!("sitemap 有 {errors} 个错误"),
                page: path,
                evidence: "Search Console 报告 sitemap 解析出错，相关页面可能不会被收录。".into(),
                score: 20.0,
                change: "technical".into(),
                ..Default::default()
            });
        }
    }

    let cannibal = cannibal_opportunities(&qp, min_impr);
    // 收益、速度、页面体检、竞品（各自的模块按自己的缓存算）
    let money = crate::revenue::opportunities(site_dir);
    let speed = crate::speed::opportunities(site_dir);
    let audit = with_full_pages(crate::page_audit::opportunities(site_dir), &site.domain);
    let serp = crate::serp::opportunities(site, site_dir);

    for mut group in [low, striking, declining, gap, tech, cannibal, money, speed, audit, serp] {
        group.sort_by(|a, b| b.score.total_cmp(&a.score));
        group.truncate(10);
        out.extend(group);
    }
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    out
}

/// 6) 同一个站点的两个页面被同一批搜索词带出来、都排不上去（Google 不确定该排哪个）→ 合并或拉开角度。
/// 每对页面一条，列出它们共同的搜索词。最好的页面已经在前 3 名的词不算（已经有赢家了）。
fn cannibal_opportunities(qp: &[Row], min_impr: f64) -> Vec<Opportunity> {
    let mut by_query: HashMap<&str, Vec<&Row>> = HashMap::new();
    for r in qp {
        by_query.entry(r.key.as_str()).or_default().push(r);
    }
    // (强页, 弱页) → 共同的搜索词（强页那一行、弱页那一行）
    let mut pairs: HashMap<(String, String), Vec<(&Row, &Row)>> = HashMap::new();
    for rows in by_query.values() {
        let total: f64 = rows.iter().map(|r| r.impressions).sum();
        if total < min_impr * 2.0 || rows.iter().any(|r| r.position > 0.0 && r.position <= 3.0) {
            continue;
        }
        let mut cand: Vec<&Row> = rows.iter().copied().filter(|r| r.impressions >= (total * 0.15).max(10.0) && (4.0..=40.0).contains(&r.position)).collect();
        if cand.len() < 2 {
            continue;
        }
        cand.sort_by(|a, b| b.clicks.total_cmp(&a.clicks).then(b.impressions.total_cmp(&a.impressions)));
        let (a, b) = (cand[0], cand[1]);
        // 同一对页面在不同查询词上强弱可能互换：配对的键按网址排序，别生成两条
        let pair = if a.key2 <= b.key2 { (a.key2.clone(), b.key2.clone()) } else { (b.key2.clone(), a.key2.clone()) };
        pairs.entry(pair).or_default().push((a, b));
    }
    let mut out = Vec::new();
    for ((strong, weak), mut shared) in pairs {
        shared.sort_by(|x, y| (y.0.impressions + y.1.impressions).total_cmp(&(x.0.impressions + x.1.impressions)));
        let impr: f64 = shared.iter().map(|(a, b)| a.impressions + b.impressions).sum();
        let clicks: f64 = shared.iter().map(|(a, b)| a.clicks + b.clicks).sum();
        // 按展现加权的平均排名：second＝false 取强页那一行、true 取弱页那一行
        let avg = |second: bool| {
            let pick = |x: &(&Row, &Row)| if second { (x.1.position, x.1.impressions) } else { (x.0.position, x.0.impressions) };
            let w: f64 = shared.iter().map(|x| pick(x).1).sum();
            shared.iter().map(|x| pick(x).0 * pick(x).1).sum::<f64>() / w.max(1.0)
        };
        let (pa, pb) = (avg(false), avg(true));
        let pos = pa.min(pb);
        let queries: Vec<Row> = shared
            .iter()
            .take(8)
            .map(|(a, b)| {
                let i = a.impressions + b.impressions;
                Row { key: a.key.clone(), key2: String::new(), clicks: a.clicks + b.clicks, impressions: i, ctr: if i > 0.0 { (a.clicks + b.clicks) / i } else { 0.0 }, position: a.position.min(b.position) }
            })
            .collect();
        let mut pair = [strong.clone(), weak.clone()];
        pair.sort();
        out.push(Opportunity {
            key: format!("cannibal:{}|{}", pair[0], pair[1]),
            kind: "cannibal".into(),
            title: format!("{} 和 {} 在抢同样的搜索词", path_of(&strong), path_of(&weak)),
            page: strong.clone(),
            source: "data".into(),
            evidence: format!(
                "{n} 个搜索词同时把这两个页面带出来：{strong}（平均排名 {pa:.1}）和 {weak}（平均排名 {pb:.1}），近 28 天合计展现 {impr:.0}。\
Google 不确定该排哪个，两个都上不去。先读两个页面，判断是不是在讲同一件事：\
是，就把 {weak} 里有用、{strong} 没有的内容并进 {strong}，{weak} 改成 301 跳转到 {strong}（按站点现有的跳转方式，比如 _redirects），站内指向 {weak} 的链接改指 {strong}，sitemap 里去掉 {weak}；\
不是，就让 {weak} 的标题、H1 和开头换一个明确不同的角度（比如一个讲教程、一个讲对比），两页之间互相加一条链接。在说明里写清你选了哪种、为什么。",
                n = shared.len(),
            ),
            queries,
            clicks,
            impressions: impr,
            ctr: if impr > 0.0 { clicks / impr } else { 0.0 },
            position: pos,
            score: impr * (expected_ctr(3.0) - expected_ctr(pos)).max(0.0),
            change: "content".into(),
            ..Default::default()
        });
    }
    out
}

/// 字符串里的 4 位年份（前后不是数字）。
fn years_in(s: &str) -> Vec<i32> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    for i in 0..b.len().saturating_sub(3) {
        if b[i..i + 4].iter().all(u8::is_ascii_digit) && (i == 0 || !b[i - 1].is_ascii_digit()) && b.get(i + 4).is_none_or(|c| !c.is_ascii_digit()) {
            if let Ok(y) = s[i..i + 4].parse::<i32>() {
                if (2000..=2100).contains(&y) {
                    out.push(y);
                }
            }
        }
    }
    out
}

/// 标题里表示「今年 / 最新」的年份：去掉「Since 2021」「从 2021 年起」「2021 年以来」这种讲起点的年份
fn recent_years_in(s: &str) -> Vec<i32> {
    let lower = s.to_lowercase();
    let mut out = Vec::new();
    let mut from = 0;
    for y in years_in(s) {
        let ys = y.to_string();
        let Some(at) = lower[from..].find(&ys).map(|i| i + from) else { continue };
        from = at + 4;
        let before = lower[..at].trim_end();
        let after = lower[at + 4..].trim_start();
        let start = ["since", "from", "自", "从", "始于"].iter().any(|w| before.ends_with(w));
        let since = ["年以来", "以来", "年起", "至今", "年至今"].iter().any(|w| after.starts_with(w));
        if !start && !since {
            out.push(y);
        }
    }
    out
}

/// 只认失败原因的开头：模型层（余额、限流、网络）、Pilot 中断、拉代码 / 推送；别处提到「连接」「超时」的不算
const TRANSIENT: [&str; 7] = ["上次 Pilot 退出或重启时", "作业超时被停止时", "Pilot 内部出错时", "模型这一轮没有完成：", "git push ", "git fetch ", "git clone "];

/// 失败的原因和任务本身无关、Pilot 会自己重做一次：这时候还不用提醒你。
pub fn retries_by_itself(i: &QueueItem) -> bool {
    ai_limited(i) || (!i.auto_retried && TRANSIENT.iter().any(|k| i.note.starts_with(k)))
}

/// 模型额度用完（订阅 5 小时窗口触顶、限流）时的说明开头；这样停下的条目到点自动接着做，不算失败
pub const AI_LIMIT: &str = "模型额度用完了：";
/// 托管这 5 小时开的 AI 轮数到了托管设置里的上限：剩下的等窗口滚过去再做
pub const AI_WINDOW_FULL: &str = "这 5 小时托管的 AI 轮数用满了：";

/// AI 已经提交到分支、后面因为额度用完停下的：不进「需要你」，额度恢复后自动重新检查
pub fn ai_limited(i: &QueueItem) -> bool {
    i.status == "failed" && i.note.starts_with(AI_LIMIT)
}

/// 托管方案里失败的、原因和这条任务本身无关的放回排队，按方案节奏自动重做，不用你手动点：
/// - 站点的 git 仓库没建好（不是仓库、一次没提交）：等仓库好了（repo_ok，有这类失败时才去查）就放回去，不限次数；
/// - Pilot 中途退出、模型临时用不了：放回去一次，再失败才留给你。
/// 改出问题、检查没过这类不重试，照样留给你。
pub fn requeue_retryable(site_dir: &Path, now: u64, repo_ok: impl Fn() -> bool) -> Result<Vec<String>, String> {
    const REPO: [&str; 3] = ["不是 git 仓库", "还没有任何提交", "unknown revision"];
    let has = |note: &str, ks: &[&str]| ks.iter().any(|k| note.contains(k));
    let ids: Vec<String> = load_queue(site_dir)
        .into_iter()
        .filter(|i| i.status == "failed" && i.head_sha.is_empty() && if has(&i.note, &REPO) { repo_ok() } else { retries_by_itself(i) })
        .map(|i| i.id)
        .collect();
    for id in &ids {
        update_item(site_dir, id, now, |i| {
            i.status = "open".into();
            i.auto_retried = true;
            i.retry_note = std::mem::take(&mut i.note);
            i.note = "上次失败的原因和这条任务本身无关，已自动放回排队重做一次".into();
        })?;
    }
    Ok(ids)
}

/// AI 已经提交到分支上、后面才失败的（推送 / 中断 / 模型层）：挑一条让调度自动「重新检查」。
/// 作业真的起来了调用方再标 auto_retried（每条只自动查一次；站点正忙起不了就下个 tick 再来）
/// `env_ok`：站点自己的构建现在没有已知问题（见 site_runner::site_build_broken）。这时因为环境问题卡住的条目也接着查；
/// 环境还是坏的，重新检查会再把站点标回去，不会反复跑。
/// `ai_ok`：这个站点现在能开 AI 回合（额度没用完）。这时因为额度停下的条目也接着查，不限次数
pub fn peek_recheckable(site_dir: &Path, env_ok: bool, ai_ok: bool) -> Option<String> {
    const RECHECK: [&str; 6] = ["上次 Pilot 退出或重启时", "作业超时被停止时", "Pilot 内部出错时", "模型这一轮没有完成：", "git push ", "git fetch "];
    load_queue(site_dir)
        .into_iter()
        .find(|i| {
            i.status == "failed"
                && !i.head_sha.is_empty()
                && !i.branch.is_empty()
                && i.merge_sha.is_empty()
                && ((!i.auto_retried && RECHECK.iter().any(|k| i.note.starts_with(k))) || (env_ok && env_blocked(i)) || (ai_ok && ai_limited(i)))
        })
        .map(|i| i.id)
}

/// 撤掉还没开始处理（open）、满足条件的条目（不是驳回：以后还可以再提）。返回撤掉几条。
pub fn drop_open_where(site_dir: &Path, pred: impl Fn(&QueueItem) -> bool) -> Result<usize, String> {
    with_queue(site_dir, |q| {
        let before = q.len();
        q.retain(|i| !(i.status == "open" && pred(i)));
        before - q.len()
    })
}

/// 稳定的短键（FNV-1a 64 位，十六进制 16 位）：给中文标题这类没法做 slug 的东西当 key
pub fn stable_key(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// 页面多久没更新算「久未更新」
pub const STALE_DAYS: i64 = 180;

/// 标题里要写年份的话该写哪一年：12 月 15 日起写明年，不然刚上线过几天又要改
pub fn title_year(today: chrono::NaiveDate) -> i32 {
    use chrono::Datelike;
    today.year() + (today.month() == 12 && today.day() >= 15) as i32
}

/// 写给 AI 的年份规矩（做计划、动手改都用）
pub fn title_year_rule(today: chrono::NaiveDate) -> String {
    let y = title_year(today);
    format!("标题、描述和 H1 里要写表示「今年 / 最新」的年份，只写 {y}，不写 {}；用不着年份的就不写。讲历史事件、数据日期、核对日期的照实写。", y - 1)
}

/// 7) 内容过时：要从构建产物读页面的标题和更新日期，所以单独算（扫描时调用）。只看近 28 天有流量的页面。
/// - 标题里的年份比今年早（12 月 15 日起，今年也算：该换成明年了）→ 改标题和描述里的年份（stale_year，改标题 / 描述）；
/// - 页面上写的更新日期在半年以前、还有点击 → 逐段核对有时效的信息（stale，改正文，一律留给你确认）。
pub fn stale_opportunities(site: &Site, site_dir: &Path, facts: &[crate::site_make::PageFacts], today: chrono::NaiveDate) -> Vec<Opportunity> {
    use chrono::Datelike;
    let dir = cache_dir(site_dir);
    let pages: Vec<Row> = read_json(&dir, "gsc_pages.json");
    let pages_prev: Vec<Row> = read_json(&dir, "gsc_pages_prev.json");
    let by_path: HashMap<String, &Row> = pages.iter().map(|r| (path_of(&r.key), r)).collect();
    let prev: HashMap<String, &Row> = pages_prev.iter().map(|r| (path_of(&r.key), r)).collect();
    let min_impr = site.ops.min_impressions.max(10) as f64;
    let year = today.year();
    let target = title_year(today);
    let late_dec = target > year;
    let (mut years, mut old) = (Vec::new(), Vec::new());
    for f in facts {
        let Some(r) = by_path.get(&f.path).or_else(|| by_path.get(f.path.trim_end_matches('/'))) else { continue };
        if r.clicks < 3.0 && r.impressions < min_impr {
            continue;
        }
        // 标题里已经有今年（或更新）的年份就是新的，剩下的旧年份是讲范围 / 历史（「Since 2021」「2021–2026」）
        let current = years_in(&f.title).into_iter().any(|y| y >= target);
        let stale_y: Vec<i32> = recent_years_in(&f.title).into_iter().filter(|y| *y < target && *y >= year - 10).collect();
        if let Some(y) = stale_y.iter().max().filter(|_| !current) {
            years.push(Opportunity {
                key: format!("stale_year:{}:{target}", r.key),
                kind: "stale_year".into(),
                title: format!("{} 标题里还写着 {y} 年", f.path),
                page: r.key.clone(),
                source: "data".into(),
                evidence: format!(
                    "标题「{}」里的年份是 {y}，{}。搜索的人看到旧年份会以为内容过时，点击率会掉（近 28 天展现 {:.0}、点击 {:.0}）。\
把标题和描述里表示「今年 / 最新」的年份改成 {target}；讲历史事件的年份不要改；正文里的数字这一轮不动。",
                    f.title,
                    if late_dec { format!("马上就是 {target} 年了") } else { format!("现在是 {year} 年") },
                    r.impressions,
                    r.clicks
                ),
                queries: vec![],
                clicks: r.clicks,
                impressions: r.impressions,
                ctr: r.ctr,
                position: r.position,
                score: 10.0 + r.clicks * 2.0 + r.impressions * 0.02,
                change: "meta".into(),
                ..Default::default()
            });
            continue;
        }
        let Ok(updated) = chrono::NaiveDate::parse_from_str(&f.updated, "%Y-%m-%d") else { continue };
        let days = (today - updated).num_days();
        if days < STALE_DAYS || r.clicks < 5.0 {
            continue;
        }
        let months = days / 30;
        let trend = prev
            .get(&f.path)
            .filter(|p| p.clicks >= 10.0 && r.clicks < p.clicks * 0.8)
            .map(|p| format!("，比前 28 天的 {:.0} 次少了 {:.0}%", p.clicks, (1.0 - r.clicks / p.clicks) * 100.0))
            .unwrap_or_default();
        old.push(Opportunity {
            key: format!("stale:{}", r.key),
            kind: "stale".into(),
            title: format!("{} 已经 {months} 个月没更新", f.path),
            page: r.key.clone(),
            source: "data".into(),
            evidence: format!(
                "页面上写的更新日期是 {}（{months} 个月前），近 28 天还有 {:.0} 次点击{trend}。\
逐段核对有时效的信息：费率、活动和奖励、支持的币种和地区、操作步骤和界面说明、监管规定；过时的改掉，\
查不到可靠来源的不要编，在说明里列出来留给我核对。改完把页面上的更新日期（dateModified 等）改成今天。",
                f.updated, r.clicks
            ),
            queries: vec![],
            clicks: r.clicks,
            impressions: r.impressions,
            ctr: r.ctr,
            position: r.position,
            prev_clicks: prev.get(&f.path).map(|p| p.clicks).unwrap_or(0.0),
            score: r.clicks * (1.0 + months as f64 / 12.0),
            change: "content".into(),
            ..Default::default()
        });
    }
    let mut out = Vec::new();
    for mut group in [years, old] {
        group.sort_by(|a, b| b.score.total_cmp(&a.score));
        group.truncate(10);
        out.extend(group);
    }
    out
}

// ---------------------------------------------------------------------------
// 待处理队列
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct QueueItem {
    pub id: String,
    pub opp: Opportunity,
    /// open（待处理）| working（AI 处理中）| proposed（有方案 / PR / 本地分支待你确认）|
    /// merged（已合并待上线）| deployed（已上线）| dismissed（已驳回）| rolled_back（已回滚）| failed
    pub status: String,
    pub created_at: u64,
    pub updated_at: u64,
    /// 待处理期间，连续几次拉数据都不再满足条件（点击率偏低、排名 8–20 这类数据会上下波动，连续两次才收起）
    #[serde(default, skip_serializing_if = "is_zero")]
    pub missing: u8,
    /// 同一个页面上的其它机会（比如「点击率偏低」和「排名 8–20」都指向同一页）：并进这一条，交给 AI 时一起改，
    /// 免得分开改两遍、后改的和先改的冲突。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<Opportunity>,
    /// 上一版合不进主分支、交给 AI 在最新代码上重做时，上一版的改动（diff）：AI 照着它的意图重做，不用从头想。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub replay: String,
    /// 处理它的会话。
    #[serde(default)]
    pub conv_id: String,
    /// 第 3、4 档：改动所在分支 / PR。
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub base_sha: String,
    #[serde(default)]
    pub head_sha: String,
    #[serde(default)]
    pub pr_number: u64,
    #[serde(default)]
    pub pr_url: String,
    /// Pilot 按差异判定的改动类型（meta_description / title / internal_links / mixed …）。
    #[serde(default)]
    pub change_kind: String,
    /// 白名单判定结论：auto（可自动上线）或不可自动上线的原因。
    #[serde(default)]
    pub verdict: String,
    /// 托管自动上线前判断模型（Jev）的内容质检结果（没做就是空）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quality: Vec<crate::jev_checks::PageQuality>,
    #[serde(default)]
    pub merge_sha: String,
    #[serde(default)]
    pub deployed_at: u64,
    /// 效果复盘：上线后 ~28 天对比前 28 天（positive / neutral / negative + 说明）。
    #[serde(default)]
    pub review: String,
    #[serde(default)]
    pub review_note: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub auto: bool,
    /// 交给 AI 处理的时间（算每周改动预算）。
    #[serde(default)]
    pub worked_at: u64,
    /// AI 自己对这次改动的说明（改了哪些文件、为什么这样改），截断保存。
    #[serde(default)]
    pub ai_summary: String,
    /// ai_summary 不是中文时，点「翻成中文」得到的译文（翻一次存下来）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ai_summary_zh: String,
    /// 这次改动涉及的文件。
    #[serde(default)]
    pub files: Vec<String>,
    /// 上线时这个页面近 28 天的表现（效果复盘的「之前」）。
    #[serde(default)]
    pub before: Option<Row>,
    #[serde(default)]
    pub after: Option<Row>,
    /// 全托管：上线后检查的时间点（0＝不需要）与结果（ok / 失败原因）。
    #[serde(default)]
    pub watch_due: u64,
    #[serde(default)]
    pub watched: String,
    /// 处理这条用的模型（备用模型顶上时会写明）。
    #[serde(default)]
    pub model_used: String,
    /// AI 报告的这次改到的已有页面、新增的页面（完整网址），上线后逐个验收。
    #[serde(default)]
    pub pages: Vec<String>,
    #[serde(default)]
    pub new_pages: Vec<String>,
    /// 这次构建出来的页面上新出现的几段文字，用来确认线上已经是新内容。
    #[serde(default)]
    pub snippets: Vec<String>,
    /// `snippets` 是从构建出来的页面里取的（`site_runner::built_snippets`）。早先从源码差异里猜的不可靠，不再拿来验收
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub snippets_built: bool,
    /// 最近一次线上验收的结果。
    #[serde(default)]
    pub checks: Vec<crate::site_verify::Check>,
    /// 上线了，但验收有一般问题（不回滚），等你核对；空＝没有。
    #[serde(default)]
    pub attention: String,
    /// 验收严重失败、回滚后 AI 自动重做过几次（最多 1 次）。
    #[serde(default)]
    pub retries: u32,
    /// 内容质检没过后，AI 已经按原因重写过一次（只重写一次）。
    #[serde(default)]
    pub jev_rewritten: bool,
    /// 正文在线上数据库里的改动（content_skill）：试运行和写入的记录（最近一次）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content_runs: Vec<crate::content_skill::Run>,
    /// 正文写入线上的时间（0＝还没写）
    #[serde(default)]
    pub content_applied_at: u64,
    /// 不能自动上线的原因里，可以在卡片上点「这类以后不拦」的类型（见 managed::BLOCK_KINDS）。
    #[serde(default)]
    pub block_kinds: Vec<String>,
    /// 全托管时构建或检查没过，已经把报错交回 AI 修过一次（只修一次）。
    #[serde(default)]
    pub build_fixed: bool,
    /// 全托管时新页面没有站内链接指向它，已经交回 AI 补过一次链接（只补一次）。
    #[serde(default)]
    pub links_fixed: bool,
    /// 全托管时这次新加的站内链接在构建产物里打不开，已经交回 AI 改过一次（只改一次）。
    #[serde(default)]
    pub dead_links_fixed: bool,
    /// 全托管时这次改动让页面排版出了问题（layout_check），已经交回 AI 改过一次（只改一次）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub layout_fixed: bool,
    /// AI 说写进了页面、但没核实的内容（回复里「未核实：…」那一行，见 site_runner::unverified_from）；空＝没有
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unverified: String,
    /// 全托管时没核实的内容、没核对却写成当天核对，已经交回 AI 改过一次（只改一次）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub facts_fixed: bool,
    /// 交回去改了几次（最多两次：第二次要求每条都有着落，见 site_runner::facts_message）
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub facts_rounds: u32,
    /// 新页面有没有被 Google 编入索引（上线 3 天后开始用 URL 检查查，见 index_check）：
    /// 空＝还没查 | indexed | not_indexed（查过、还没编入）| error（查不了，比如没接 Search Console）
    #[serde(default)]
    pub index_state: String,
    /// Search Console 给的覆盖状态原文（没编入时说明卡在哪一步）
    #[serde(default)]
    pub index_note: String,
    #[serde(default)]
    pub index_checked: u64,
    /// 没编入的提醒挂过没有（index_check）：page＝按这一篇提醒过 | site＝挂过「全站都没编入」那张 | 空＝没提醒过。
    /// 你点「没问题」清掉提醒后，靠它不再挂回来
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub index_warned: String,
    /// 这次上线让哪些页面的标题、描述、H1 或主题变了（路径，见 page_guard）：这些页面 28 天内不再改这些
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub core_pages: Vec<String>,
    /// 其中标题变了的，原来的标题（路径 → 标题）：下滑了要改回去时用
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub core_was: std::collections::BTreeMap<String, String>,
    /// 上线前线上页面的 [标题, 描述, H1]（路径 → 三项）：上线后复查时再读一次，变了的补进 `core_pages`，对完就清掉
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub core_live: std::collections::BTreeMap<String, [String; 3]>,
    /// 换过时年份的任务被「标题先别动」的名单误拦、关掉过，已经重新排过一次（只排一次）
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub year_retried: bool,
    /// 回滚的时间
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub rolled_back_at: u64,
    /// `core_pages` 比过了（早先上线的没有，按任务类型推断）
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub core_checked: bool,
    /// 动到了不该动的标题，已经交回 AI 改回去过几次（最多两次）
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub core_fixes: u32,
    /// 你自己点「让 AI 改」的：还在休整的页面也照你说的改
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_you: bool,
    /// 还要等一阵才做的原因，只在给界面时现算（ops_cmds::site_queue），不存
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub waiting: String,
    /// 上次失败的原因，重做时交给 AI。
    #[serde(default)]
    pub retry_note: String,
    /// 合并了、因为网络问题没上线，托管会自己再试：这个时间之前不叫你处理（从第一次连不上算起，见 SHIP_QUIET）
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub ship_quiet_until: u64,
    /// 合并了、上线接连失败几次（网络问题不算）：越多隔得越久再试
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub ship_fails: u32,
    /// 上线卡在这台电脑的文件上时，那些文件当时的样子：变了就马上再试（见 machine_env）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ship_env: crate::machine_env::Stamps,
    /// 托管方案自动重试过一次（中断、环境问题这类失败放回排队过）：再失败就留给你
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_retried: bool,
    /// 上线判定时发现、但没为它停下来的问题（见 gate 的 note）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_notes: Vec<String>,
    /// 上线判定用的是哪一版规则（managed::RULES_V）：规则升级后，等你确认的条目按新规则自动重判一次
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub rules_v: u32,
    /// 上线后复查没通过、但没回滚（整站故障 / 非全自动方案）的次数：两次就不再查，交给你
    #[serde(default, skip_serializing_if = "is_zero")]
    pub watch_failures: u8,
    /// 上线后复查到第几次：0＝1 小时后，1＝24 小时后，2＝查完了。
    #[serde(default)]
    pub watch_stage: u8,
    /// 因为线上验收严重失败被回滚的次数（同类改动累计 2 次就不再自动上线）。
    #[serde(default)]
    pub verify_rollbacks: u32,
    /// 上线时目标查询词在这个页面上的表现、全站近 28 天的点击和展现（复盘时扣掉全站的整体变化）。
    #[serde(default)]
    pub before_query: Option<Row>,
    #[serde(default)]
    pub before_site: Option<Row>,
    /// 上线时 Google 和 Bing 各自的点击：(这一页, 站里其它页面)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_clicks: Option<crate::page_guard::Clicks>,
    /// 复盘看的是哪个指标（ctr / position / impressions / clicks / health）。
    #[serde(default)]
    pub review_metric: String,
}

/// 这一条要不要人来处理：待确认、失败，或者上线了但线上验收有待核对的问题。
pub fn needs_you(i: &QueueItem) -> bool {
    (matches!(i.status.as_str(), "proposed" | "failed") && !env_blocked(i) && !ai_limited(i)) || (i.status == "deployed" && !i.attention.is_empty()) || deploy_stuck(i)
}

/// 构建 / 检查没过、改动前的代码在同样环境里也不过：站点自己的环境问题，不是 AI 改坏的。
pub const ENV_BLOCKED: &str = "站点自己的构建 / 检查没通过，和这次改动无关：";

/// 因为站点环境问题卡住的条目：不算失败、不进「需要你」（站点级提示一次），环境修好后自动重新检查。
pub fn env_blocked(i: &QueueItem) -> bool {
    i.status == "failed" && i.note.starts_with(ENV_BLOCKED)
}

/// 已经合并进主分支、上线那一步失败的（发布命令不对、上传失败…）：不显示的话改动就悄悄躺在主分支里没上线。
/// 网络问题 Pilot 会自己再试，几个小时还没好才叫你（见 ship_quiet_until）
pub fn deploy_stuck(i: &QueueItem) -> bool {
    i.status == "merged" && i.deployed_at == 0 && i.note.starts_with("已合并进主分支，上线没完成") && i.ship_quiet_until <= crate::now_secs()
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

pub fn queue_path(site_dir: &Path) -> PathBuf {
    site_dir.join("queue.json")
}

static QUEUE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn load_queue(site_dir: &Path) -> Vec<QueueItem> {
    crate::store_file::read_or_quarantine(&queue_path(site_dir))
}

fn save_queue(site_dir: &Path, q: &[QueueItem]) -> Result<(), String> {
    let raw = serde_json::to_vec_pretty(q).map_err(|e| e.to_string())?;
    let p = queue_path(site_dir);
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, raw).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

/// 在锁内读改写队列。
pub fn with_queue<R>(site_dir: &Path, f: impl FnOnce(&mut Vec<QueueItem>) -> R) -> Result<R, String> {
    let _g = QUEUE_LOCK.lock().unwrap();
    let mut q = load_queue(site_dir);
    let r = f(&mut q);
    save_queue(site_dir, &q)?;
    Ok(r)
}

/// 把这几条还没开始处理（open）的条目从队列里拿掉（不是驳回：以后还可以再提）。返回拿掉了几条。
pub fn drop_open_items(site_dir: &Path, ids: &[String]) -> Result<usize, String> {
    with_queue(site_dir, |q| {
        let before = q.len();
        q.retain(|i| !(i.status == "open" && ids.contains(&i.id)));
        before - q.len()
    })
}

pub fn update_item(site_dir: &Path, id: &str, now: u64, f: impl FnOnce(&mut QueueItem)) -> Result<Option<QueueItem>, String> {
    with_queue(site_dir, |q| {
        q.iter_mut().find(|i| i.id == id).map(|i| {
            f(i);
            i.updated_at = now;
            i.clone()
        })
    })
}

/// 同一个机会一个周期内只处理一次：键已在队列里（未结束）或在冷却期内结束过，就不再入队。
/// 被驳回的永远不再提（除非你在队列里把它恢复）。
pub fn should_enqueue(q: &[QueueItem], key: &str, now: u64, cooldown: u64) -> bool {
    !q.iter().any(|i| {
        (i.opp.key == key || i.also.iter().any(|o| o.key == key))
            && (matches!(i.status.as_str(), "open" | "working" | "proposed" | "merged" | "dismissed")
                // 效果复盘负面被回滚的：这件事做过、证明没用，不再提
                || (i.status == "rolled_back" && i.review == "negative")
                // 按数据算的机会（点击率低、排名、下滑…）上线后要等 4 周复盘：复盘出来之前同一个页面不再改，
                // 不然冷却 21 天一过又改一次，复盘分不清是哪次改动的效果，也可能把刚见效的改回去
                || (i.status == "deployed" && i.review.is_empty() && DATA_DRIVEN.contains(&i.opp.kind.as_str()) && now < i.deployed_at + 35 * 86_400)
                || now.saturating_sub(i.updated_at) < cooldown)
    })
}

/// 把新机会并入队列，返回新增的条目。
fn is_zero(n: &u8) -> bool {
    *n == 0
}

/// 能自己确认「问题还在不在」的机会：sitemap 报错、抓取失败、页面太慢、页面体检——不再出现就是好了，一次就关。
pub const SELF_CHECKING: [&str; 5] = ["sitemap_error", "crawl_issue", "slow", "img_audit", "schema"];
/// 按搜索 / 访问数据算出来的机会：数据会上下波动，连续两次拉数据都不再满足条件才收起。
pub const DATA_DRIVEN: [&str; 7] = ["low_ctr", "striking", "declining", "content_gap", "cannibal", "low_rpm", "serp_gap"];

/// 拉完数据后清理待处理：还没交给 AI 的条目，问题已经没有了（不在最新的机会里）就自动关掉，不留着让你去处理一个已经好了的问题。
/// `live`：现在还成立的机会；`source_ok`：这一类的数据这次拉成功了没有（没拉成功的不凭旧数据关）。返回关掉了几条。
/// 内容过时（要读构建产物）、AI 计划这两类这里不判断，交给动手前的确认（site_runner::gone_already）。
pub fn close_resolved(site_dir: &Path, live: &[Opportunity], now: u64, source_ok: impl Fn(&str) -> bool) -> Result<usize, String> {
    let live: std::collections::HashSet<&str> = live.iter().map(|o| o.key.as_str()).collect();
    with_queue(site_dir, |q| {
        merge_same_page(q);
        let mut n = 0;
        for i in q.iter_mut().filter(|i| i.status == "open" && source_ok(&i.opp.kind)) {
            let kind = i.opp.kind.as_str();
            let (self_check, data) = (SELF_CHECKING.contains(&kind), DATA_DRIVEN.contains(&kind));
            if !self_check && !data {
                continue;
            }
            // 并进来的同页面机会里还有成立的，这条就还要做
            if live.contains(i.opp.key.as_str()) || i.also.iter().any(|o| live.contains(o.key.as_str())) {
                i.missing = 0;
                continue;
            }
            i.missing = i.missing.saturating_add(1);
            if self_check || i.missing >= 2 {
                i.status = "done".into();
                i.note = if self_check { "最新一次检查里已经没有这个问题了，自动关掉".into() } else { "最新数据已经不满足条件（连续两次），自动收起".into() };
                i.updated_at = now;
                n += 1;
            }
        }
        n
    })
}

/// 能并到同一条里一起改的机会：都落在某一个已有页面上的（两个页面抢词、新写页面这类不并）。
const SAME_PAGE: [&str; 8] = ["low_ctr", "striking", "declining", "stale", "stale_year", "slow", "serp_gap", "low_rpm"];

fn page_key(o: &Opportunity) -> Option<String> {
    if !SAME_PAGE.contains(&o.kind.as_str()) || o.page.trim().is_empty() {
        return None;
    }
    let p = o.page.trim().trim_end_matches('/').to_ascii_lowercase();
    Some(p.split_once("://").map(|(_, r)| r.to_string()).unwrap_or(p))
}

/// 待处理里同一个页面有好几条：并到分数最高的那条（其余的作为 also 一起改），返回并掉了几条
pub fn merge_same_page(q: &mut Vec<QueueItem>) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < q.len() {
        let Some(pk) = (q[i].status == "open").then(|| page_key(&q[i].opp)).flatten() else { i += 1; continue };
        if let Some(j) = (0..i).find(|&j| q[j].status == "open" && page_key(&q[j].opp).as_deref() == Some(&pk)) {
            let (keep, gone) = if q[j].opp.score >= q[i].opp.score { (j, i) } else { (i, j) };
            let mut moved = std::mem::take(&mut q[gone].also);
            moved.insert(0, q[gone].opp.clone());
            for o in moved {
                if o.key != q[keep].opp.key && !q[keep].also.iter().any(|x| x.key == o.key) {
                    q[keep].also.push(o);
                }
            }
            q.remove(gone);
            n += 1;
            i = 0;
            continue;
        }
        i += 1;
    }
    n
}

/// 同一种页面的路由：`/exchange/mexc/` 和 `/exchange/kucoin/` 都是 `站点/exchange/*`。只看改标题 / 描述这类改动——
/// 这种页面多半是同一个模板或同一段代码生成的，分开交给 AI 会各开一个分支改同一处，先合的那条会让后面的合不进去。
fn route_key(o: &Opportunity) -> Option<String> {
    if o.change != "meta" {
        return None;
    }
    let p = o.page.trim().split(['?', '#']).next().unwrap_or("").trim_end_matches('/').to_ascii_lowercase();
    let (host, path) = p.split_once("://")?.1.split_once('/').map(|(h, r)| (h.to_string(), r.to_string()))?;
    let segs: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
    if segs.len() < 2 {
        return None;
    }
    Some(format!("{host}/{}/*", segs[..segs.len() - 1].join("/")))
}

/// 一起交给 AI 的同一种页面最多合几条：再多改动就太大，容易超过「小改动」的上限
pub const ROUTE_GROUP_MAX: usize = 5;

/// 批量交给 AI 前：选中的待处理条目里，同一种页面（同一路由、都是改标题 / 描述）的合成一条（其余的作为 also 一起改），
/// 一个分支、一次检查、一次确认。返回合并后要处理的条目 id（保持原来的顺序）和并掉了几条。
/// `own_file(页面)`：这个页面在站点代码里有自己的内容文件（一篇一个 md / mdx）——各改各的文件、不会冲突，不合。
pub fn group_same_route(site_dir: &Path, ids: &[String], own_file: impl Fn(&str) -> bool) -> Result<(Vec<String>, usize), String> {
    let mut merged = 0;
    let out = with_queue(site_dir, |q| {
        let mut keep: Vec<String> = Vec::new();
        // 路由 → 这一组留下的那条
        let mut groups: Vec<(String, String, usize)> = Vec::new();
        for id in ids {
            let Some(i) = q.iter().position(|x| &x.id == id) else { continue };
            let key = (q[i].status == "open" && !own_file(&q[i].opp.page)).then(|| route_key(&q[i].opp)).flatten();
            let slot = key.as_ref().and_then(|k| groups.iter_mut().find(|(gk, _, n)| gk == k && *n < ROUTE_GROUP_MAX));
            match slot {
                Some((_, head, n)) => {
                    let head = head.clone();
                    *n += 1 + q[i].also.len();
                    let gone = q.remove(i);
                    if let Some(h) = q.iter_mut().find(|x| x.id == head) {
                        for o in std::iter::once(gone.opp).chain(gone.also) {
                            if o.key != h.opp.key && !h.also.iter().any(|x| x.key == o.key) {
                                h.also.push(o);
                            }
                        }
                    }
                    merged += 1;
                }
                None => {
                    if let Some(k) = key {
                        groups.push((k, id.clone(), 1 + q[i].also.len()));
                    }
                    keep.push(id.clone());
                }
            }
        }
        keep
    })?;
    Ok((out, merged))
}

fn first_batch(n: &u32) -> bool {
    *n == 0
}

/// 一条任务一次最多改几个页面：页面很多的任务分批改、分批上线，出问题时影响的页面也少。
pub const BATCH_PAGES: usize = 8;

/// AI 回复里「还要改：/a/ /b/」那一行列出的页面路径（去重，只认本站）。
pub fn batch_rest_from(reply: &str, domain: &str) -> Vec<String> {
    let bare = domain.trim_start_matches("www.").to_ascii_lowercase();
    let Some(list) = reply.lines().rev().find_map(|l| {
        let t = l.trim().trim_start_matches(['-', '*', ' ']).trim_start_matches("**");
        t.strip_prefix("还要改：").or_else(|| t.strip_prefix("还要改:")).map(str::to_string)
    }) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for w in list.split(|c: char| c.is_whitespace() || "，,、；;（）()<>`[]*".contains(c)) {
        let w = w.trim_end_matches(['。', '.']);
        let path = match w.split_once("://") {
            Some((_, rest)) => {
                let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
                if host.trim_start_matches("www.").to_ascii_lowercase() != bare {
                    continue;
                }
                format!("/{path}")
            }
            None if w.starts_with('/') && w.len() > 1 && !w.contains("//") => w.to_string(),
            None => continue,
        };
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// 分批任务的下一批。这一批上线后才排，出了问题就停在这，不会接着改。
pub fn next_batch(opp: &Opportunity, domain: &str) -> Option<Opportunity> {
    if opp.batch_rest.is_empty() {
        return None;
    }
    let n = opp.batch_rest.len().min(BATCH_PAGES);
    let (batch, rest) = opp.batch_rest.split_at(n);
    let no = opp.batch_no.max(1) + 1;
    let base = opp.title.split("（第 ").next().unwrap_or(&opp.title);
    let left = if rest.is_empty() { "最后一批".to_string() } else { format!("之后还有 {} 页", rest.len()) };
    Some(Opportunity {
        key: format!("{}:b{no}", opp.key.split(":b").next().unwrap_or(&opp.key)),
        title: format!("{base}（第 {no} 批：{n} 页，{left}）"),
        page: format!("https://{domain}{}", batch[0]),
        batch: batch.to_vec(),
        batch_rest: rest.to_vec(),
        batch_no: no,
        // 预期效果只跟第一批复盘，每批都复盘一遍是重复的
        expect_metric: String::new(),
        expect_query: String::new(),
        expect_note: String::new(),
        ..opp.clone()
    })
}

pub fn enqueue(site_dir: &Path, opps: &[Opportunity], now: u64, cooldown: u64) -> Result<Vec<QueueItem>, String> {
    with_queue(site_dir, |q| {
        merge_same_page(q);
        let mut added = Vec::new();
        for o in opps {
            if !should_enqueue(q, &o.key, now, cooldown) {
                continue;
            }
            // 同一个页面已经有一条待处理：并进去一起改，不另开一条（分批任务不并，并进去就丢了后面的清单）
            if let Some(pk) = page_key(o).filter(|_| o.batch.is_empty()) {
                if let Some(it) = q.iter_mut().find(|i| i.status == "open" && page_key(&i.opp).as_deref() == Some(&pk)) {
                    it.also.push(o.clone());
                    it.updated_at = now;
                    continue;
                }
            }
            let item = QueueItem {
                id: uuid::Uuid::new_v4().to_string(),
                opp: o.clone(),
                status: "open".into(),
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            q.insert(0, item.clone());
            added.push(item);
        }
        // 队列太长：从最老的开始去掉已经完结、过了冷却期的（已驳回的要留着——「不再提」靠它；上线了等复盘的也留着）
        if q.len() > 500 {
            let mut idx = q.len();
            while q.len() > 500 && idx > 0 {
                idx -= 1;
                if matches!(q[idx].status.as_str(), "done" | "failed" | "rolled_back") && q[idx].updated_at + cooldown < now {
                    q.remove(idx);
                }
            }
        }
        added
    })
}

// ---------------------------------------------------------------------------
// 改动分类（第 4 档白名单）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Classified {
    /// 命中的白名单类型（可能多个）；空＝不是任何白名单改动。
    pub kinds: Vec<String>,
    /// 不能自动上线的原因（空＝整份差异都在白名单内）。
    pub reasons: Vec<String>,
}

#[derive(Debug, Default)]
struct FileDiff {
    path: String,
    removed: Vec<String>,
    added: Vec<String>,
    new_file: bool,
    deleted: bool,
    binary: bool,
}

fn parse_diff(diff: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let path = rest.split(" b/").nth(1).unwrap_or(rest).to_string();
            files.push(FileDiff { path, ..Default::default() });
            continue;
        }
        let Some(f) = files.last_mut() else { continue };
        if line.starts_with("new file mode") {
            f.new_file = true;
        } else if line.starts_with("deleted file mode") {
            f.deleted = true;
        } else if line.starts_with("Binary files") {
            f.binary = true;
        } else if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") || line.starts_with("index ") {
        } else if let Some(a) = line.strip_prefix('+') {
            f.added.push(a.to_string());
        } else if let Some(r) = line.strip_prefix('-') {
            f.removed.push(r.to_string());
        }
    }
    files
}

const CONTENT_EXT: &[&str] = &["md", "mdx", "markdown", "html", "htm", "astro", "njk", "liquid", "hbs", "vue", "svelte"];

fn ext(path: &str) -> &str {
    path.rsplit_once('.').map(|(_, e)| e).unwrap_or("")
}

/// 一行是不是「描述」字段：frontmatter 的 description: 或 <meta name="description" content="…">。
fn description_value(line: &str) -> Option<String> {
    let t = line.trim();
    if let Some(v) = t.strip_prefix("description:") {
        return Some(v.trim().trim_matches(['"', '\'']).to_string());
    }
    let low = t.to_ascii_lowercase();
    if low.contains("<meta") && (low.contains("name=\"description\"") || low.contains("name='description'") || low.contains("property=\"og:description\"")) {
        let i = low.find("content=")?;
        let rest = &t[i + 8..];
        let q = rest.chars().next()?;
        let body = &rest[q.len_utf8()..];
        return body.find(q).map(|end| body[..end].to_string());
    }
    None
}

/// 一行是不是「标题」字段：frontmatter 的 title: 或 <title>…</title>。不包括正文里的 # 标题。
fn title_value(line: &str) -> Option<String> {
    let t = line.trim();
    if let Some(v) = t.strip_prefix("title:") {
        return Some(v.trim().trim_matches(['"', '\'']).to_string());
    }
    let low = t.to_ascii_lowercase();
    if let (Some(a), Some(b)) = (low.find("<title>"), low.find("</title>")) {
        return (a + 7 <= b).then(|| t[a + 7..b].to_string());
    }
    None
}

/// 去掉一行里的站内链接标记（只认指向站内 / 开头的链接），用于判断「只是加了链接」。
fn strip_internal_links(line: &str) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut links = Vec::new();
    let mut rest = line;
    loop {
        // Markdown: [文字](/path)
        let md = rest.find("](/");
        let html = rest.find("<a href=\"/");
        let next = match (md, html) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(pos) = next else {
            out.push_str(rest);
            break;
        };
        if Some(pos) == md {
            let Some(open) = rest[..pos].rfind('[') else {
                out.push_str(&rest[..pos + 2]);
                rest = &rest[pos + 2..];
                continue;
            };
            let Some(close) = rest[pos + 2..].find(')') else {
                out.push_str(rest);
                break;
            };
            out.push_str(&rest[..open]);
            out.push_str(&rest[open + 1..pos]);
            links.push(rest[pos + 2..pos + 2 + close].to_string());
            rest = &rest[pos + 2 + close + 1..];
        } else {
            let Some(gt) = rest[pos..].find('>') else {
                out.push_str(rest);
                break;
            };
            let Some(end) = rest[pos..].find("</a>").filter(|end| *end > gt) else {
                out.push_str(rest);
                break;
            };
            let href = rest[pos + 9..pos + gt].trim_end_matches('"').to_string();
            out.push_str(&rest[..pos]);
            out.push_str(&rest[pos + gt + 1..pos + end]);
            links.push(href);
            rest = &rest[pos + end + 4..];
        }
    }
    (out, links)
}

/// 按差异判定改动类型。`page_exists` 判断站内链接指向的页面是否存在（用构建产物校验）。
/// 只有每一处改动都落在某个已勾选的白名单类型里，才可以自动上线。
pub fn classify(diff: &str, whitelist: &[String], page_exists: &dyn Fn(&str) -> bool) -> Classified {
    let mut kinds: Vec<String> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let add_kind = |k: &str, kinds: &mut Vec<String>| {
        if !kinds.iter().any(|x| x == k) {
            kinds.push(k.to_string());
        }
    };
    let files = parse_diff(diff);
    if files.is_empty() {
        reasons.push("没有任何改动".into());
    }
    for f in &files {
        if f.binary || f.new_file || f.deleted {
            reasons.push(format!("{}：新增 / 删除文件或二进制改动", f.path));
            continue;
        }
        if !CONTENT_EXT.contains(&ext(&f.path)) {
            reasons.push(format!("{}：不是页面内容文件", f.path));
            continue;
        }
        // 逐行配对：改动前后行数一致时按顺序配对；否则只允许纯新增（内链）
        if f.removed.len() == f.added.len() {
            for (old, new) in f.removed.iter().zip(f.added.iter()) {
                if let (Some(_), Some(nv)) = (description_value(old), description_value(new)) {
                    let n = nv.chars().count();
                    if !(30..=170).contains(&n) {
                        reasons.push(format!("{}：描述长度 {n} 不在 30–170 字之间", f.path));
                    }
                    add_kind("meta_description", &mut kinds);
                    continue;
                }
                if let (Some(_), Some(nv)) = (title_value(old), title_value(new)) {
                    let n = nv.chars().count();
                    if n == 0 || n > 70 {
                        reasons.push(format!("{}：标题长度 {n} 不合适", f.path));
                    }
                    add_kind("title", &mut kinds);
                    continue;
                }
                let (old_text, old_links) = strip_internal_links(old);
                let (new_text, new_links) = strip_internal_links(new);
                if old_text == new_text && new_links.len() > old_links.len() && old_links.iter().all(|l| new_links.contains(l)) {
                    for l in new_links.iter().filter(|l| !old_links.contains(l)) {
                        if !page_exists(l) {
                            reasons.push(format!("{}：新链接 {l} 指向的页面不存在", f.path));
                        }
                    }
                    add_kind("internal_links", &mut kinds);
                    continue;
                }
                reasons.push(format!("{}：改动了正文或代码", f.path));
            }
        } else {
            reasons.push(format!("{}：增删了整行内容", f.path));
        }
    }
    for k in &kinds {
        if !whitelist.iter().any(|w| w == k) {
            reasons.push(format!("「{}」没有勾选为可自动上线", kind_label(k)));
        }
    }
    reasons.dedup();
    Classified { kinds, reasons }
}

pub fn kind_label(k: &str) -> &'static str {
    match k {
        "meta_description" => "meta 描述",
        "title" => "标题",
        "internal_links" => "内链",
        "sitemap" => "sitemap 与 IndexNow",
        "meta" => "标题 / 描述",
        "content" => "内容",
        "new_content" => "新内容",
        "technical" => "技术问题",
        "plan" => "AI 计划",
        _ => "其它",
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    #[test]
    fn the_rest_of_a_big_task_is_read_from_the_reply() {
        let r = "改了 8 篇。\n\n还要改：/guide/a/ https://www.x.com/guide/b/、`/guide/c/` /guide/a/ https://other.com/d/ 无\n新页面：无\n改动的页面：/guide/z/";
        assert_eq!(batch_rest_from(r, "x.com"), vec!["/guide/a/", "/guide/b/", "/guide/c/"]);
        assert!(batch_rest_from("**还要改：**无", "x.com").is_empty());
        assert!(batch_rest_from("改完了", "x.com").is_empty());
    }

    #[test]
    fn batches_run_until_the_list_is_used_up() {
        let mut o = Opportunity { key: "plan:abc".into(), title: "把 19 篇教程的标题改短".into(), expect_note: "点击率上升".into(), score: 900.0, ..Default::default() };
        o.batch_rest = (0..11).map(|i| format!("/guide/{i}/")).collect();
        let b2 = next_batch(&o, "x.com").unwrap();
        assert_eq!((b2.batch.len(), b2.batch_rest.len(), b2.batch_no), (8, 3, 2));
        assert_eq!(b2.key, "plan:abc:b2");
        assert_eq!(b2.page, "https://x.com/guide/0/");
        assert_eq!(b2.title, "把 19 篇教程的标题改短（第 2 批：8 页，之后还有 3 页）");
        assert_eq!(b2.score, 900.0);
        assert!(b2.expect_note.is_empty());
        let b3 = next_batch(&b2, "x.com").unwrap();
        assert_eq!((b3.batch.len(), b3.batch_rest.len(), b3.batch_no), (3, 0, 3));
        assert_eq!(b3.key, "plan:abc:b3");
        assert_eq!(b3.title, "把 19 篇教程的标题改短（第 3 批：3 页，最后一批）");
        assert!(next_batch(&b3, "x.com").is_none());
    }

    #[test]
    fn a_batch_is_not_merged_into_another_task_on_the_same_page() {
        let dir = std::env::temp_dir().join(format!("pilot-batch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let open = Opportunity { key: "low_ctr:a".into(), kind: "low_ctr".into(), page: "https://x.com/guide/0/".into(), ..Default::default() };
        let batch = Opportunity { key: "plan:abc:b2".into(), kind: "plan".into(), page: "https://x.com/guide/0/".into(), batch: vec!["/guide/0/".into()], ..Default::default() };
        enqueue(&dir, &[open], 1, 0).unwrap();
        assert_eq!(enqueue(&dir, &[batch], 2, 0).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_december_titles_carry_next_year() {
        let d = |m, day| chrono::NaiveDate::from_ymd_opt(2026, m, day).unwrap();
        assert_eq!((title_year(d(12, 14)), title_year(d(12, 15)), title_year(d(1, 1))), (2026, 2027, 2026));
        assert!(title_year_rule(d(12, 28)).contains("只写 2027，不写 2026"));
    }

    #[test]
    fn data_driven_pages_wait_for_the_review_before_another_change() {
        const D: u64 = 86_400;
        let now = 100 * D;
        let mk = |kind: &str, deployed: u64, review: &str| QueueItem { status: "deployed".into(), deployed_at: deployed, updated_at: deployed, review: review.into(), opp: Opportunity { key: "k".into(), kind: kind.into(), ..Default::default() }, ..Default::default() };
        assert!(!should_enqueue(&[mk("low_ctr", now - 25 * D, "")], "k", now, 21 * D), "冷却过了但复盘还没出来");
        assert!(should_enqueue(&[mk("low_ctr", now - 25 * D, "neutral")], "k", now, 21 * D), "复盘出来了可以再改");
        assert!(should_enqueue(&[mk("low_ctr", now - 40 * D, "")], "k", now, 21 * D), "复盘迟迟没出（没数据）也不一直挡着");
        assert!(should_enqueue(&[mk("schema", now - 25 * D, "")], "k", now, 21 * D), "体检类不等复盘");
    }

    #[test]
    fn same_route_meta_changes_go_to_ai_together() {
        let dir = std::env::temp_dir().join(format!("same-route-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let o = |k: &str, change: &str, page: &str| Opportunity { key: k.into(), kind: "low_ctr".into(), change: change.into(), page: page.into(), score: 1.0, ..Default::default() };
        enqueue(&dir, &[
            o("a", "meta", "https://cexqa.com/exchange/mexc/"),
            o("b", "meta", "https://cexqa.com/exchange/kucoin/"),
            o("c", "meta", "https://cexqa.com/coin/btc/"),
            o("d", "content", "https://cexqa.com/exchange/gate/"),
            o("e", "meta", "https://cexqa.com/about/"),
            o("f", "meta", "https://cexqa.com/exchange/okx/"),
        ], 1, 0).unwrap();
        let q = load_queue(&dir);
        let id = |k: &str| q.iter().find(|i| i.opp.key == k).unwrap().id.clone();
        let ids: Vec<String> = ["a", "b", "c", "d", "e", "f"].iter().map(|k| id(k)).collect();
        // okx 这页有自己的内容文件（一篇一个 md）：各改各的，不合
        let (keep, n) = group_same_route(&dir, &ids, |p| p.ends_with("/exchange/okx/")).unwrap();
        // /exchange/* 的另外两条改标题合成一条；别的路由、补内容、一级页面、有自己文件的都不动
        assert_eq!(n, 1);
        assert_eq!(keep, vec![id("a"), id("c"), id("d"), id("e"), id("f")]);
        let q = load_queue(&dir);
        let head = q.iter().find(|i| i.opp.key == "a").unwrap();
        assert_eq!(head.also.iter().map(|o| o.key.as_str()).collect::<Vec<_>>(), vec!["b"]);
        assert_eq!(q.len(), 5);
        // 并进去的不会再单独入队
        enqueue(&dir, &[o("b", "meta", "https://cexqa.com/exchange/kucoin/")], 2, 0).unwrap();
        assert_eq!(load_queue(&dir).len(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_page_opportunities_merge_into_one() {
        let dir = std::env::temp_dir().join(format!("same-page-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let o = |k: &str, kind: &str, page: &str, score: f64| Opportunity { key: k.into(), kind: kind.into(), page: page.into(), score, ..Default::default() };
        // 同一页（结尾斜杠不同也算）：点击率偏低 + 排名 8–20 并成一条，分数高的当主条
        enqueue(&dir, &[o("low_ctr:p", "low_ctr", "https://a.com/x/", 30.0), o("striking:p", "striking", "https://a.com/x", 10.0), o("gap:q", "content_gap", "", 5.0)], 1, 0).unwrap();
        let q = load_queue(&dir);
        assert_eq!(q.len(), 2);
        let main = q.iter().find(|i| i.opp.key == "low_ctr:p").unwrap();
        assert_eq!(main.also.iter().map(|o| o.key.as_str()).collect::<Vec<_>>(), vec!["striking:p"]);
        // 再扫描一次，并进去的那条不会再单独入队
        enqueue(&dir, &[o("striking:p", "striking", "https://a.com/x", 10.0)], 2, 0).unwrap();
        assert_eq!(load_queue(&dir).len(), 2);
        // 主条的问题没了、并进来的还在：这条留着
        close_resolved(&dir, &[o("striking:p", "striking", "https://a.com/x", 10.0)], 3, |_| true).unwrap();
        close_resolved(&dir, &[o("striking:p", "striking", "https://a.com/x", 10.0)], 4, |_| true).unwrap();
        assert_eq!(load_queue(&dir).iter().find(|i| i.opp.key == "low_ctr:p").unwrap().status, "open");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolved_problems_close_only_when_safe() {
        let dir = std::env::temp_dir().join(format!("close-resolved-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let o = |k: &str, kind: &str| Opportunity { key: k.into(), kind: kind.into(), ..Default::default() };
        enqueue(&dir, &[o("sitemap_error:a", "sitemap_error"), o("slow:x", "slow"), o("low_ctr:p", "low_ctr"), o("plan:w:1", "plan")], 1, 0).unwrap();
        let st = |k: &str| load_queue(&dir).into_iter().find(|i| i.opp.key == k).unwrap().status;
        // Search Console 这次没拉成功：sitemap 那条不关；页面太慢不再报：一次就关；点击率偏低第一次不满足只记一次
        assert_eq!(close_resolved(&dir, &[], 2, |k| k != "sitemap_error").unwrap(), 1);
        assert_eq!((st("sitemap_error:a"), st("slow:x"), st("low_ctr:p")), ("open".into(), "done".into(), "open".into()));
        // 点击率偏低又满足了：计数清零；再连续两次不满足才收起
        close_resolved(&dir, &[o("low_ctr:p", "low_ctr")], 3, |_| true).unwrap();
        close_resolved(&dir, &[], 4, |k| k == "low_ctr").unwrap();
        assert_eq!(st("low_ctr:p"), "open");
        close_resolved(&dir, &[], 5, |_| true).unwrap();
        assert_eq!((st("sitemap_error:a"), st("low_ctr:p")), ("done".into(), "done".into()));
        // AI 计划这类不在这里判断
        assert_eq!(st("plan:w:1"), "open");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sitemap_errors_only_count_the_sites_own_host() {
        assert!(own_host("https://cligx.com/sitemap.xml", "cligx.com"));
        assert!(own_host("https://www.cligx.com/sitemap.xml", "cligx.com"));
        assert!(own_host("https://cligx.com/sitemap.xml", "www.cligx.com"));
        assert!(!own_host("https://tt.cligx.com/sitemap-index.xml", "cligx.com"));
        assert!(own_host("https://anything.com/s.xml", ""));
    }

    #[test]
    fn ctr_curve_is_monotonic() {
        let mut last = 1.0;
        for p in [1.0, 1.5, 2.0, 3.0, 5.5, 9.0, 10.0, 12.0, 20.0, 50.0] {
            let c = expected_ctr(p);
            assert!(c <= last, "{p}: {c} > {last}");
            last = c;
        }
    }

    fn write(dir: &Path, name: &str, v: serde_json::Value) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), v.to_string()).unwrap();
    }

    fn site() -> Site {
        serde_json::from_value(serde_json::json!({
            "id": "s", "name": "s", "source": "local", "created_at": 0, "updated_at": 0
        }))
        .unwrap()
    }

    #[test]
    fn two_pages_sharing_the_same_queries_are_flagged_once() {
        let t = tempfile::tempdir().unwrap();
        let c = cache_dir(t.path());
        let r = |k: &str, k2: &str, clicks: f64, impr: f64, pos: f64| serde_json::json!({"key":k,"key2":k2,"clicks":clicks,"impressions":impr,"ctr":clicks/impr,"position":pos});
        write(&c, "gsc_query_page.json", serde_json::json!([
            r("gate 邀请码", "https://x.com/a", 5.0, 400.0, 9.0),
            r("gate 邀请码", "https://x.com/b", 1.0, 300.0, 14.0),
            r("gate 返佣", "https://x.com/a", 3.0, 200.0, 11.0),
            r("gate 返佣", "https://x.com/b", 1.0, 150.0, 16.0),
            // 已经有页面排在第 2：不算抢
            r("gate 注册", "https://x.com/a", 50.0, 500.0, 2.0),
            r("gate 注册", "https://x.com/b", 1.0, 200.0, 18.0),
        ]));
        let opps: Vec<Opportunity> = opportunities(&site(), t.path()).into_iter().filter(|o| o.kind == "cannibal").collect();
        assert_eq!(opps.len(), 1, "{opps:?}");
        assert_eq!(opps[0].page, "https://x.com/a");
        assert_eq!(opps[0].queries.len(), 2);
        assert_eq!(opps[0].key, "cannibal:https://x.com/a|https://x.com/b");
    }

    #[test]
    fn env_blocked_items_wait_for_the_site_instead_of_asking_you() {
        let t = tempfile::tempdir().unwrap();
        let env = QueueItem { id: "e".into(), status: "failed".into(), note: format!("{ENV_BLOCKED}构建失败"), head_sha: "abc".into(), branch: "pilot/x".into(), auto_retried: true, ..Default::default() };
        let ai = QueueItem { id: "a".into(), status: "failed".into(), note: "构建或检查没通过，改动留在分支上".into(), head_sha: "def".into(), branch: "pilot/y".into(), ..Default::default() };
        assert!(!needs_you(&env), "站点自己构建不过：不算失败、不进「需要你」");
        assert!(needs_you(&ai));
        save_queue(t.path(), &[env, ai]).unwrap();
        // 站点还坏着：不查；修好了：接着查（自动重试过也照样查，环境还坏会再标回去）
        assert_eq!(peek_recheckable(t.path(), false, true), None);
        assert_eq!(peek_recheckable(t.path(), true, true).as_deref(), Some("e"));
    }

    #[test]
    fn transient_failures_are_requeued_once() {
        let t = tempfile::tempdir().unwrap();
        let item = |id: &str, note: &str, head: &str| QueueItem { id: id.into(), status: "failed".into(), note: note.into(), head_sha: head.into(), ..Default::default() };
        save_queue(t.path(), &[item("a", "上次 Pilot 退出或重启时这条还在执行，被中断了。", ""), item("b", "站点文件夹不是 git 仓库：请先 git init", ""), item("c", "构建没通过：连接数据库超时", ""), item("d", "上次 Pilot 退出或重启时…", "abc"), item("e", "站点的 GitHub 连接不存在", "")].iter().cloned().map(|mut i| { if i.id == "d" { i.branch = "pilot/ops-x".into(); } i }).collect::<Vec<_>>()).unwrap();
        // 仓库还没好：git 那条不动
        assert_eq!(requeue_retryable(t.path(), 1, || false).unwrap(), vec!["a"]);
        assert_eq!(requeue_retryable(t.path(), 1, || true).unwrap(), vec!["b"]);
        let q = load_queue(t.path());
        assert_eq!(q.iter().map(|i| i.status.as_str()).collect::<Vec<_>>(), vec!["open", "open", "failed", "failed", "failed"], "正文里提到「连接」「超时」的不算瞬时失败");
        // 已经提交到分支的中断条目：不放回排队，交给自动「重新检查」（作业起来后调用方标 auto_retried）
        assert_eq!(peek_recheckable(t.path(), true, true).as_deref(), Some("d"));
        update_item(t.path(), "d", 2, |i| i.auto_retried = true).unwrap();
        assert_eq!(peek_recheckable(t.path(), true, true), None);
        assert!(q[0].retry_note.contains("中断"));
        // 再失败就不重试了
        update_item(t.path(), "a", 2, |i| { i.status = "failed".into(); i.note = "上次 Pilot 退出或重启时…".into(); }).unwrap();
        assert!(requeue_retryable(t.path(), 3, || true).unwrap().is_empty());
        // 仓库问题不限次数：仓库好了就放回去
        update_item(t.path(), "b", 4, |i| { i.status = "failed".into(); i.note = "站点文件夹是 git 仓库但还没有任何提交".into(); }).unwrap();
        assert_eq!(requeue_retryable(t.path(), 5, || true).unwrap(), vec!["b"]);
    }

    #[test]
    fn stale_titles_and_old_pages_become_refresh_tasks() {
        use crate::site_make::PageFacts;
        assert_eq!(years_in("2025 年最好用的交易所 (2024 版) 12025"), vec![2025, 2024]);
        let t = tempfile::tempdir().unwrap();
        let c = cache_dir(t.path());
        let r = |k: &str, clicks: f64, impr: f64| serde_json::json!({"key":k,"clicks":clicks,"impressions":impr,"ctr":clicks/impr,"position":8.0});
        write(&c, "gsc_pages.json", serde_json::json!([r("https://x.com/best/", 20.0, 900.0), r("https://x.com/guide/", 30.0, 800.0), r("https://x.com/new/", 30.0, 800.0), r("https://x.com/quiet/", 0.0, 2.0)]));
        let f = |path: &str, title: &str, updated: &str| PageFacts { path: path.into(), title: title.into(), h1: String::new(), updated: updated.into() };
        let facts = [f("/best/", "2025 最好用的交易所", "2026-09-01"), f("/guide/", "怎么买 USDT", "2025-12-01"), f("/new/", "怎么提币", "2026-09-01"), f("/quiet/", "2020 老文章", "2020-01-01")];
        let day = |s: &str| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        let kinds = |v: &[Opportunity]| v.iter().map(|o| (o.kind.clone(), o.page.clone())).collect::<Vec<_>>();
        let opps = stale_opportunities(&site(), t.path(), &facts, day("2026-10-27"));
        assert_eq!(kinds(&opps), vec![("stale_year".to_string(), "https://x.com/best/".to_string()), ("stale".to_string(), "https://x.com/guide/".to_string())]);
        assert_eq!(opps[0].change, "meta");
        assert_eq!(opps[1].change, "content");
        // 12 月 15 日以后，标题里写着今年也该换了
        let opps = stale_opportunities(&site(), t.path(), &[f("/best/", "2026 最好用的交易所", "2026-12-01")], day("2026-12-20"));
        assert_eq!(opps[0].key, "stale_year:https://x.com/best/:2027");
        assert!(stale_opportunities(&site(), t.path(), &[f("/best/", "2026 最好用的交易所", "2026-12-01")], day("2026-12-01")).is_empty());
        // 已经写着今年，旧年份是讲范围的；讲起点的年份不算过时（tailcan /recalls/）
        assert!(stale_opportunities(&site(), t.path(), &[f("/best/", "Cat Food Recalls 2026: Every US Cat Food Recall Since 2021 | Tailcan", "2026-09-01")], day("2026-10-27")).is_empty());
        assert!(stale_opportunities(&site(), t.path(), &[f("/best/", "Every Cat Food Recall Since 2021", "2026-09-01")], day("2026-10-27")).is_empty());
        assert!(stale_opportunities(&site(), t.path(), &[f("/best/", "从 2021 年起的召回记录", "2026-09-01")], day("2026-10-27")).is_empty());
        assert!(stale_opportunities(&site(), t.path(), &[f("/best/", "2021 年以来的召回记录", "2026-09-01")], day("2026-10-27")).is_empty());
        assert_eq!(recent_years_in("Best Exchanges 2025 (since 2019)"), vec![2025]);
    }

    #[test]
    fn rules_find_low_ctr_striking_declining_and_gaps() {
        let t = tempfile::tempdir().unwrap();
        let c = cache_dir(t.path());
        let r = |k: &str, k2: &str, clicks: f64, impr: f64, pos: f64| serde_json::json!({"key":k,"key2":k2,"clicks":clicks,"impressions":impr,"ctr":clicks/impr,"position":pos});
        write(&c, "gsc_pages.json", serde_json::json!([
            r("https://x.com/a", "", 2.0, 1000.0, 3.0),     // 点击率 0.2%，排名 3 → low_ctr
            r("https://x.com/b", "", 50.0, 1000.0, 12.0),   // 排名 12 → striking
            r("https://x.com/c", "", 10.0, 500.0, 6.0),     // 点击从 40 掉到 10 → declining
        ]));
        write(&c, "gsc_pages_prev.json", serde_json::json!([r("https://x.com/c", "", 40.0, 600.0, 4.0)]));
        write(&c, "gsc_query_page.json", serde_json::json!([
            r("gate", "https://x.com/a", 2.0, 1000.0, 3.0),
            r("gate fee", "https://x.com/b", 40.0, 800.0, 12.0),
            r("rare", "https://x.com/c", 0.0, 300.0, 35.0),
        ]));
        write(&c, "gsc_queries.json", serde_json::json!([r("rare", "", 0.0, 300.0, 35.0)]));
        let opps = opportunities(&site(), t.path());
        let kinds: Vec<&str> = opps.iter().map(|o| o.kind.as_str()).collect();
        assert!(kinds.contains(&"low_ctr"), "{kinds:?}");
        assert!(kinds.contains(&"striking"));
        assert!(kinds.contains(&"declining"));
        assert!(kinds.contains(&"content_gap"));
        let low = opps.iter().find(|o| o.kind == "low_ctr").unwrap();
        assert_eq!(low.page, "https://x.com/a");
        assert_eq!(low.queries[0].key, "gate");
        assert_eq!(low.change, "meta");
    }

    #[test]
    fn queue_dedupes_and_respects_dismissals() {
        let t = tempfile::tempdir().unwrap();
        let o = Opportunity { key: "low_ctr:a".into(), ..Default::default() };
        assert_eq!(enqueue(t.path(), &[o.clone()], 100, 1000).unwrap().len(), 1);
        assert_eq!(enqueue(t.path(), &[o.clone()], 200, 1000).unwrap().len(), 0, "仍在队列里");
        let id = load_queue(t.path())[0].id.clone();
        update_item(t.path(), &id, 300, |i| i.status = "dismissed".into()).unwrap();
        assert_eq!(enqueue(t.path(), &[o.clone()], 99_999, 1000).unwrap().len(), 0, "驳回过的不再提");
        update_item(t.path(), &id, 300, |i| i.status = "deployed".into()).unwrap();
        assert_eq!(enqueue(t.path(), &[o.clone()], 500, 1000).unwrap().len(), 0, "冷却期内");
        assert_eq!(enqueue(t.path(), &[o], 5000, 1000).unwrap().len(), 1, "冷却期过了可以再提");
    }

    const WL: &[&str] = &["meta_description", "title", "internal_links"];
    fn wl() -> Vec<String> {
        WL.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn description_and_title_edits_are_whitelisted() {
        let diff = "diff --git a/src/content/a.md b/src/content/a.md\nindex 1..2 100644\n--- a/src/content/a.md\n+++ b/src/content/a.md\n@@ -2 +2 @@\n-title: 旧标题\n+title: Gate 邀请码与手续费返佣：2026 最新说明\n@@ -3 +3 @@\n-description: 旧描述\n+description: 用 Gate 邀请码注册可以拿到手续费返佣，这里说明怎么填写、返佣比例和常见问题，以及与其它交易所的对比。\n";
        let c = classify(diff, &wl(), &|_| true);
        assert_eq!(c.kinds, vec!["title".to_string(), "meta_description".to_string()]);
        assert!(c.reasons.is_empty(), "{:?}", c.reasons);
        // 没勾选标题 → 不能自动上线
        let c = classify(diff, &["meta_description".to_string()], &|_| true);
        assert!(c.reasons.iter().any(|r| r.contains("标题")));
    }

    #[test]
    fn short_descriptions_body_edits_and_code_are_rejected() {
        let short = "diff --git a/a.md b/a.md\n--- a/a.md\n+++ b/a.md\n@@ -1 +1 @@\n-description: x\n+description: 太短\n";
        assert!(!classify(short, &wl(), &|_| true).reasons.is_empty());
        let body = "diff --git a/a.md b/a.md\n--- a/a.md\n+++ b/a.md\n@@ -9 +9 @@\n-旧的一段话\n+新的一段话\n";
        assert!(classify(body, &wl(), &|_| true).reasons.iter().any(|r| r.contains("正文")));
        let code = "diff --git a/src/x.ts b/src/x.ts\n--- a/src/x.ts\n+++ b/src/x.ts\n@@ -1 +1 @@\n-a\n+b\n";
        assert!(classify(code, &wl(), &|_| true).reasons.iter().any(|r| r.contains("不是页面内容")));
        let newfile = "diff --git a/n.md b/n.md\nnew file mode 100644\n--- /dev/null\n+++ b/n.md\n@@ -0,0 +1 @@\n+hi\n";
        assert!(!classify(newfile, &wl(), &|_| true).reasons.is_empty());
        let html_meta = "diff --git a/i.html b/i.html\n--- a/i.html\n+++ b/i.html\n@@ -3 +3 @@\n-<meta name=\"description\" content=\"old\">\n+<meta name=\"description\" content=\"一个足够长的描述，说明这个页面讲的是什么内容，以及读者能在这里得到哪些具体帮助和答案。\">\n";
        let c = classify(html_meta, &wl(), &|_| true);
        assert_eq!(c.kinds, vec!["meta_description".to_string()]);
        assert!(c.reasons.is_empty(), "{:?}", c.reasons);
    }

    #[test]
    fn internal_links_must_only_add_links_to_existing_pages() {
        let ok = "diff --git a/a.md b/a.md\n--- a/a.md\n+++ b/a.md\n@@ -5 +5 @@\n-想了解手续费可以看费率说明。\n+想了解手续费可以看[费率说明](/zh/fees/)。\n";
        let c = classify(ok, &wl(), &|p| p == "/zh/fees/");
        assert_eq!(c.kinds, vec!["internal_links".to_string()]);
        assert!(c.reasons.is_empty(), "{:?}", c.reasons);
        let missing = classify(ok, &wl(), &|_| false);
        assert!(missing.reasons.iter().any(|r| r.contains("不存在")));
        let reworded = "diff --git a/a.md b/a.md\n--- a/a.md\n+++ b/a.md\n@@ -5 +5 @@\n-想了解手续费可以看费率说明。\n+手续费请看[这里](/zh/fees/)。\n";
        assert!(classify(reworded, &wl(), &|_| true).reasons.iter().any(|r| r.contains("正文")));
        let html = "diff --git a/a.astro b/a.astro\n--- a/a.astro\n+++ b/a.astro\n@@ -5 +5 @@\n-<p>看费率说明</p>\n+<p>看<a href=\"/zh/fees/\">费率说明</a></p>\n";
        assert!(classify(html, &wl(), &|_| true).reasons.is_empty());
    }
}
