//! 别把同一个页面的标题和主题改得太勤，也别随手动排名靠前的页面。
//!
//! 原来的冷却（site_ops::should_enqueue）只认「同一件事」：周计划刚改完标题，「点击率偏低」过几天又能改一次。
//! 搜索引擎要几天到几周才反映新标题，没等看出效果又改，分不清哪次有用。这里按页面算：
//! - 休整（`Rest`）：标题、描述、H1 或主题改过并上线后 28 天内不再改，任务自动往后排；
//! - 排名靠前（`Top`）：近 28 天平均排名前 3、有稳定点击的页面，要改这些得你确认。
//! 修错、更新过时数据、补内容、加内链都不受限制。
//!
//! 改没改到按结果看：比构建出来的页面，不信任务标签；没有静态产物的站拿线上页面对照代码差异。

use crate::site_data::{cache_dir, read_json, Row};
use crate::site_ops::{Opportunity, QueueItem};
use crate::site_verify as sv;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

pub const REST: u64 = 28 * 86_400;
/// 「有稳定点击」：近 28 天 Google 或 Bing 上至少这么多次。只有一两次点击的平均排名不可靠
const TOP_CLICKS: f64 = 3.0;
const TOP_POSITION: f64 = 3.0;

#[derive(Clone, Debug, PartialEq)]
pub enum Guard {
    /// 上次改标题 / 主题上线的时间
    Rest(u64),
    /// 平均排名、点击、哪个搜索引擎
    Top(f64, f64, &'static str),
}

/// 页面的键：只留路径，`/a/`、`/a`、`/a.html`、完整网址都算同一页
pub fn key(url: &str) -> String {
    let path = if url.contains("://") { sv::path_of(url) } else { url.to_string() };
    crate::site_make::norm_path(&crate::site_runner::percent_decode(&path))
}

/// 这个机会本身就是要改标题 / 描述的。只改过时年份的不算
fn retitles(o: &Opportunity) -> bool {
    o.change == "meta" && o.kind != "stale_year"
}

fn pages_of(o: &Opportunity) -> Vec<String> {
    if o.batch.is_empty() { Some(&o.page).filter(|p| !p.trim().is_empty()).map(|p| key(p)).into_iter().collect() } else { o.batch.iter().map(|p| key(p)).collect() }
}

fn opps(i: &QueueItem) -> impl Iterator<Item = &Opportunity> {
    std::iter::once(&i.opp).chain(&i.also)
}

/// 任务明说要改标题的页面
pub fn intended(i: &QueueItem) -> HashSet<String> {
    opps(i).filter(|o| retitles(o)).flat_map(pages_of).collect()
}

/// 早先上线、没有记录的：改标题的任务算；补内容的任务里写明了改标题 / 描述的也算（这类多半真的改了）
fn inferred(i: &QueueItem) -> Vec<String> {
    opps(i).filter(|o| retitles(o) || (o.change == "content" && ["标题", "描述"].iter().any(|w| o.title.contains(w)))).flat_map(pages_of).collect()
}

/// 修上线问题的任务不受限制
pub fn exempt(i: &QueueItem) -> bool {
    matches!(i.opp.kind.as_str(), "followup" | "deploy_fix")
}

/// 还在休整的页面 → 上次改标题 / 主题上线的时间。回滚掉的不算
pub fn resting(q: &[QueueItem], now: u64) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for i in q.iter().filter(|i| i.status == "deployed" && i.deployed_at > 0 && now < i.deployed_at + REST) {
        let pages = if i.core_checked { i.core_pages.clone() } else { inferred(i) };
        for p in pages {
            let t = out.entry(p).or_insert(0);
            *t = i.deployed_at.max(*t);
        }
    }
    out
}

fn top_pages(site_dir: &Path, domain: &str) -> BTreeMap<String, Guard> {
    let bare = |h: &str| h.trim().trim_start_matches("www.").to_ascii_lowercase();
    let mut out: BTreeMap<String, Guard> = BTreeMap::new();
    for (file, engine) in [("bing_pages.json", "Bing"), ("gsc_pages.json", "Google")] {
        let rows: Vec<Row> = read_json(&cache_dir(site_dir), file);
        for r in rows {
            let host = r.key.split("://").nth(1).and_then(|x| x.split('/').next()).unwrap_or("");
            if r.position <= 0.0 || r.position > TOP_POSITION || r.clicks < TOP_CLICKS || r.key.contains(['#', '?']) || bare(host) != bare(domain) {
                continue;
            }
            out.insert(key(&r.key), Guard::Top(r.position, r.clicks, engine));
        }
    }
    out
}

/// 这个站现在受保护的页面。两样都占的按休整算（先等，到期再看排名）
pub fn guards(site_dir: &Path, domain: &str, q: &[QueueItem], now: u64) -> BTreeMap<String, Guard> {
    let mut out = top_pages(site_dir, domain);
    out.extend(resting(q, now).into_iter().map(|(p, t)| (p, Guard::Rest(t))));
    out
}

/// 只改标题 / 描述、而且要改的页面都还在休整：等到什么时候再做。带着别的活的照做，标题那部分不动
pub fn wait_until(i: &QueueItem, rest: &BTreeMap<String, u64>) -> Option<u64> {
    if i.status != "open" || !opps(i).all(retitles) {
        return None;
    }
    let pages = intended(i);
    let until: Option<Vec<u64>> = pages.iter().map(|p| rest.get(p).map(|t| t + REST)).collect();
    until?.into_iter().max()
}

fn day(t: u64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_opt(t as i64, 0).single().map(|d| d.format("%-m 月 %-d 日").to_string()).unwrap_or_default()
}

/// 卡片上的说明；空＝不用等
pub fn wait_note(i: &QueueItem, rest: &BTreeMap<String, u64>) -> String {
    wait_until(i, rest).map(|t| format!("这一页 {} 刚改过标题或主题，等到 {} 再做，到时先看还需不需要改", day(t - REST), day(t))).unwrap_or_default()
}

fn describe(g: &Guard) -> String {
    match g {
        Guard::Rest(t) => format!("标题或主题 {} 刚改过，{} 之前不再改", day(*t), day(t + REST)),
        Guard::Top(p, c, e) => format!("{e} 平均排名第 {p:.1}，近 28 天 {c:.0} 次点击"),
    }
}

const LIST_MAX: usize = 30;

fn list(g: &BTreeMap<String, Guard>, first: &HashSet<String>) -> String {
    let (mut a, b): (Vec<_>, Vec<_>) = g.iter().partition(|(p, _)| first.contains(*p));
    a.extend(b);
    let mut s: String = a.iter().take(LIST_MAX).map(|(p, g)| format!("- {p}：{}\n", describe(g))).collect();
    if a.len() > LIST_MAX {
        s.push_str(&format!("（另有 {} 页，略）\n", a.len() - LIST_MAX));
    }
    s
}

/// 做计划时给 AI 看的
pub fn plan_brief(g: &BTreeMap<String, Guard>) -> String {
    if g.is_empty() {
        return String::new();
    }
    format!("【标题和主题先别动的页面】不要给下面这些页面安排改标题、改描述、换主题或整篇重写；更新过时数据、改错、补缺的内容、加站内链接可以安排：\n{}\n", list(g, &HashSet::new()))
}

/// 动手改之前给 AI 看的
pub fn work_brief(i: &QueueItem, g: &BTreeMap<String, Guard>) -> String {
    if g.is_empty() || exempt(i) {
        return String::new();
    }
    let want = intended(i);
    let free = |p: &String, x: &Guard| want.contains(p) && (i.by_you || matches!(x, Guard::Top(..)));
    let (go, keep): (BTreeMap<_, _>, BTreeMap<_, _>) = g.clone().into_iter().partition(|(p, x)| free(p, x));
    let mut s = String::new();
    if !keep.is_empty() {
        let mine: HashSet<String> = opps(i).flat_map(pages_of).collect();
        s.push_str(&format!("【标题和主题先别动的页面】下面这些页面不要改标题、描述和 H1，不要换主题，排名靠前的也不要整篇重写；改错、更新过时数据、补缺的内容、加站内链接可以。和这条任务的其它要求冲突时以这里为准，在说明里写一句：\n{}\n", list(&keep, &mine)));
    }
    if !go.is_empty() {
        s.push_str(&format!("【改标题要小心的页面】下面这些页面这次可以改标题，但保留正在带来排名的词，只改必要的地方，不换主题：\n{}\n", list(&go, &HashSet::new())));
    }
    s
}

// ---------------------------------------------------------------------------
// 改完以后：哪些页面的标题 / 主题真的变了
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub page: String,
    /// 改了什么（标题「旧」→「新」）
    pub what: String,
}

const BODY: &str = "正文换掉了约";

impl Change {
    /// 标题、描述或 H1 变了；只是正文换得多的不算（那个只管排名靠前的页面）
    pub fn titled(&self) -> bool {
        !self.what.starts_with(BODY)
    }
}

fn squash(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// 只看字，不看数字和标点：2025 改成 2026、费率从 0.1% 改成 0.08% 都不算改标题
fn words(s: &str) -> String {
    s.chars().filter(|c| c.is_alphabetic()).flat_map(char::to_lowercase).collect()
}

/// 差异里删掉、加上的文字（去掉空白，方便和页面上的句子对）
pub struct Edits {
    removed: String,
    added: String,
}

impl Edits {
    pub fn of(diff: &str) -> Edits {
        let side = |sign: char, head: &str| {
            let t: String = diff.lines().filter(|l| l.starts_with(sign) && !l.starts_with(head)).map(|l| format!("{}\n", squash(&sv::decode(&l[1..])))).collect();
            t.replace("\\\"", "\"")
        };
        Edits { removed: side('-', "---"), added: side('+', "+++") }
    }
}

/// 标题里最能代表它的一段（去掉「 | 站名」这类后缀）
fn main_part(s: &str) -> String {
    let long = |v: Vec<&str>| v.into_iter().max_by_key(|x| x.chars().count()).unwrap_or("").to_string();
    squash(&long(s.split(['|', '｜', '—', '–', '·', '_']).flat_map(|x| x.split(" - ")).collect()))
}

/// 两边去掉相同的头尾，剩下变了的那一段
fn middle(a: &str, b: &str) -> (String, String) {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let n = a.len().min(b.len());
    let head = (0..n).take_while(|&i| a[i] == b[i]).count();
    let tail = (0..n - head).take_while(|&i| a[a.len() - 1 - i] == b[b.len() - 1 - i]).count();
    (a[head..a.len() - tail].iter().collect(), b[head..b.len() - tail].iter().collect())
}

/// 页面上这段文字的变化是不是这次改出来的（别的改动后来上线了、每次构建都变的行情也会让两次构建不一样）
fn ours(old: &str, new: &str, e: &Edits) -> bool {
    let has = |hay: &str, s: &str| s.chars().count() >= 2 && hay.contains(s);
    let (o, n) = (squash(old), squash(new));
    let (mo, mn) = middle(&o, &n);
    has(&e.removed, &main_part(old)) || has(&e.added, &main_part(new)) || (has(&e.added, &mn) && (mo.is_empty() || has(&e.removed, &mo))) || (mn.is_empty() && has(&e.removed, &mo))
}

/// 没有改后的页面可看：页面上这段文字在删掉的那几行里，所在的那段文字加上的行里又没有了
fn gone_from_source(old: &str, e: &Edits) -> bool {
    let part: String = main_part(old).chars().take(40).collect();
    if part.chars().count() < 4 {
        return false;
    }
    let ends = |c: char| matches!(c, '"' | '`' | '<' | '>' | '\n');
    // 整段对得上才算没变：后面加了几个字也是改标题
    let added: HashSet<String> = e.added.split(ends).map(words).collect();
    e.removed.match_indices(&part).any(|(at, _)| {
        let from = e.removed[..at].rfind(ends).map(|i| i + e.removed[i..].chars().next().map_or(1, char::len_utf8)).unwrap_or(0);
        let to = e.removed[at..].find(ends).map(|i| at + i).unwrap_or(e.removed.len());
        !added.contains(&words(&e.removed[from..to]))
    })
}

fn h1(html: &str) -> String {
    let low = html.to_ascii_lowercase();
    let Some(a) = low.find("<h1") else { return String::new() };
    let end = low[a..].find("</h1").map(|i| a + i).unwrap_or(a);
    sv::visible_text(&html[a..end])
}

fn clip(s: &str) -> String {
    if s.chars().count() > 50 { format!("{}…", s.chars().take(50).collect::<String>()) } else { s.to_string() }
}

/// 原来的正文这次删掉或换掉了多少（只算差异里真的删了的句子）
fn rewritten(old: &str, new: Option<&str>, e: &Edits) -> Option<usize> {
    let (removed, after) = (words(&e.removed), words(&new.map(sv::visible_text).unwrap_or_else(|| e.added.clone())));
    let all: HashSet<String> = sv::sentences(old).into_iter().filter(|s| sv::distinctive(s)).map(|s| words(&s)).filter(|s| !s.is_empty()).collect();
    let lost = all.iter().filter(|s| !after.contains(*s) && removed.contains(*s)).count();
    (lost >= 6 && lost * 5 >= all.len() * 2).then(|| lost * 100 / all.len())
}

/// 一个页面改动前后比：标题、描述、H1、正文大半换掉。`new` 是 None＝没有改后的页面，只能对照差异。空＝没动到
pub fn core_change(old: &str, new: Option<&str>, e: &Edits, body: bool) -> String {
    let mut out = Vec::new();
    let pick: [(&str, fn(&str) -> String); 3] = [("标题", sv::html_title), ("描述", |h| sv::meta_content(h, "description")), ("H1", h1)];
    for (name, get) in pick {
        let was = get(old);
        if was.is_empty() {
            continue;
        }
        match new.map(get) {
            Some(now) if words(&was) != words(&now) && ours(&was, &now, e) => out.push(format!("{name}「{}」→「{}」", clip(&was), clip(&now))),
            None if gone_from_source(&was, e) => out.push(format!("{name}（原来是「{}」）", clip(&was))),
            _ => {}
        }
    }
    if let Some(p) = body.then(|| rewritten(old, new, e)).flatten() {
        out.push(format!("{BODY} {p}%"));
    }
    out.join("，")
}

const SCAN_LIMIT: Duration = Duration::from_secs(40);

/// 比两份构建里的每个页面（改模板会一次改到很多页）。`focus`：这些页面连正文一起比
pub fn compare_builds(prev: &Path, out: &Path, files: &[String], focus: &HashSet<String>, e: &Edits) -> Vec<Change> {
    let end = Instant::now() + SCAN_LIMIT;
    let mut v = Vec::new();
    // 要紧的页面先比，时间不够时先保证它们
    let mut files: Vec<(&String, String)> = files.iter().filter(|f| f.ends_with(".html")).map(|f| (f, key(&format!("/{f}")))).collect();
    files.sort_by_key(|(_, p)| !focus.contains(p));
    for (f, page) in files {
        if Instant::now() > end {
            break;
        }
        let (Ok(a), Ok(b)) = (std::fs::read_to_string(prev.join(f)), std::fs::read_to_string(out.join(f))) else { continue };
        if a == b {
            continue;
        }
        let what = core_change(&a, Some(&b), e, focus.contains(&page));
        if !what.is_empty() {
            v.push(Change { page, what });
        }
    }
    v
}

/// 没有两份构建可比的站（Go、服务端渲染、正文在数据库里）：打开线上现在的页面，对照这次的差异
pub async fn compare_live(domain: &str, pages: &[String], e: &Edits) -> Vec<Change> {
    let client = sv::client();
    let mut v = Vec::new();
    for page in pages.iter().take(12) {
        let get = async { client.get(format!("https://{domain}{page}")).timeout(Duration::from_secs(15)).send().await.ok()?.error_for_status().ok()?.text().await.ok() };
        let Some(html) = get.await else { continue };
        let what = core_change(&html, None, e, true);
        if !what.is_empty() {
            v.push(Change { page: page.clone(), what });
        }
    }
    v
}

/// 这次不该动、却动了的页面
#[derive(Default, Debug, PartialEq)]
pub struct Hits {
    /// 不是任务要改的，或者还在休整：先交回 AI 改回去
    pub undo: Vec<String>,
    /// 排名靠前、任务就是要改标题：改好等你确认
    pub ask: Vec<String>,
}

pub fn hits(i: &QueueItem, changes: &[Change], g: &BTreeMap<String, Guard>) -> Hits {
    let mut h = Hits::default();
    if exempt(i) {
        return h;
    }
    let want = intended(i);
    for c in changes {
        let Some(x) = g.get(&c.page) else { continue };
        if matches!(x, Guard::Rest(_)) && !c.titled() {
            continue;
        }
        let line = format!("{}：{}（{}）", c.page, c.what, describe(x));
        match x {
            Guard::Rest(_) if i.by_you && want.contains(&c.page) => {}
            Guard::Top(..) if want.contains(&c.page) => h.ask.push(line),
            _ => h.undo.push(line),
        }
    }
    h
}

pub fn undo_message(title: &str, undo: &[String]) -> String {
    format!(
        "你刚才在当前分支上为「{title}」做的改动，动到了这次不该动的标题、描述、H1，或把正文大半换掉了：\n{}\n\n\
请把这些页面的标题、描述和 H1 改回改动前的写法（用 git diff 看原来是什么；过时的年份和数字可以保留更新后的），正文恢复原有的主要段落。\n\
这次补的内容、改的错、更新的数据和站内链接都留着。只改这些，不要动别的页面，不要改网址、依赖、构建和部署配置。\n",
        undo.iter().take(20).map(|l| format!("- {l}")).collect::<Vec<_>>().join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: u64 = 86_400;

    fn item(kind: &str, change: &str, page: &str, status: &str, at: u64) -> QueueItem {
        QueueItem { opp: Opportunity { kind: kind.into(), change: change.into(), page: page.into(), ..Default::default() }, status: status.into(), deployed_at: at, ..Default::default() }
    }

    #[test]
    fn a_page_rests_whoever_changed_its_title() {
        let now = 100 * D;
        let rest = |q: &[QueueItem]| resting(q, now);
        let done = item("plan", "meta", "https://a.com/x/", "deployed", now - 6 * D);
        // 周计划改过，「点击率偏低」要等；网址写法不同也认得
        let next = item("low_ctr", "meta", "https://www.a.com/x", "open", 0);
        assert_eq!(wait_until(&next, &rest(&[done.clone()])), Some(now + 22 * D));
        assert!(wait_note(&next, &rest(&[done.clone()])).contains("再做"));
        // 满 28 天、回滚掉的、别的页面、补内容、只改年份：不等
        assert_eq!(wait_until(&next, &rest(&[item("plan", "meta", "https://a.com/x/", "deployed", now - 28 * D)])), None);
        assert_eq!(wait_until(&next, &rest(&[item("plan", "meta", "https://a.com/x/", "rolled_back", now - D)])), None);
        assert_eq!(wait_until(&item("low_ctr", "meta", "https://a.com/y", "open", 0), &rest(&[done.clone()])), None);
        assert_eq!(wait_until(&item("plan", "content", "https://a.com/x", "open", 0), &rest(&[done.clone()])), None);
        assert_eq!(wait_until(&item("stale_year", "meta", "https://a.com/x", "open", 0), &rest(&[done.clone()])), None);
        // 没写页面的不等
        assert_eq!(wait_until(&item("plan", "meta", "", "open", 0), &rest(&[done.clone()])), None);
        // 还带着补内容的活：照做
        let mut both = next.clone();
        both.also = vec![item("striking", "content", "https://a.com/x", "", 0).opp];
        assert_eq!(wait_until(&both, &rest(&[done])), None);
        // 有记录的按实际改到的算：补内容的任务顺手改了标题也算，标着改标题其实没改的不算
        let mut c = item("plan", "content", "https://a.com/x", "deployed", now - D);
        (c.core_checked, c.core_pages) = (true, vec!["/x".into()]);
        assert!(wait_until(&next, &rest(&[c])).is_some());
        let mut m = item("plan", "meta", "https://a.com/x", "deployed", now - D);
        m.core_checked = true;
        assert_eq!(wait_until(&next, &rest(&[m])), None);
    }

    fn page(title: &str, desc: &str, h: &str, body: &str) -> String {
        format!("<html><head><title>{title} | 站名</title><meta name=\"description\" content=\"{desc}\"></head><body><h1>{h}</h1>{body}</body></html>")
    }

    #[test]
    fn title_changes_are_read_from_the_built_page() {
        let a = page("欧易 C2C 汇率怎么看", "2025 年的费率", "欧易汇率", "<p>正文</p>");
        let d = "--- a/x.md\n+++ b/x.md\n-title: 欧易 C2C 汇率怎么看\n+title: 欧意人民币价格今日查询\n";
        let b = page("欧意人民币价格今日查询", "2025 年的费率", "欧易汇率", "<p>正文</p>");
        assert!(core_change(&a, Some(&b), &Edits::of(d), true).starts_with("标题「欧易"));
        // 只换数字不算
        let year = page("欧易 C2C 汇率怎么看", "2026 年的费率", "欧易汇率", "<p>正文</p>");
        assert_eq!(core_change(&a, Some(&year), &Edits::of("-description: 2025 年的费率\n+description: 2026 年的费率\n"), true), "");
        // 标题变了但不是这次改的
        assert_eq!(core_change(&a, Some(&b), &Edits::of("-旧的一段\n+新的一段\n"), true), "");
        // 模板里的词换了：页面标题里有变量，也认得
        let (t1, t2) = (page("BTC 手续费一览", "", "", ""), page("BTC 费用对照", "", "", ""));
        assert!(!core_change(&t1, Some(&t2), &Edits::of("-<title>{c} 手续费一览 | 站名</title>\n+<title>{c} 费用对照 | 站名</title>\n"), false).is_empty());
    }

    #[test]
    fn title_changes_are_found_without_a_build() {
        let a = page("欧易 C2C 汇率怎么看", "看懂买价和卖价的差别", "", "");
        let gone = |d: &str| core_change(&a, None, &Edits::of(d), true);
        assert!(gone("-  \"title\": \"欧易 C2C 汇率怎么看\",\n+  \"title\": \"欧意价格查询\",\n").contains("标题"));
        // 后面加了字也是改标题
        assert!(gone("-title: \"欧易 C2C 汇率怎么看\"\n+title: \"欧易 C2C 汇率怎么看，附对照\"\n").contains("标题"));
        assert!(gone("-title: 欧易 C2C 汇率怎么看\n+title: 欧易 C2C 汇率怎么看，附对照\n").contains("标题"));
        // 同一行里标题没变、改的是别的字段
        assert_eq!(gone("-{\"title\":\"欧易 C2C 汇率怎么看\",\"n\":\"一\"}\n+{\"title\":\"欧易 C2C 汇率怎么看\",\"n\":\"二\"}\n"), "");
        assert_eq!(gone("+新加的一段\n"), "");
    }

    #[test]
    fn replacing_most_of_the_body_counts_but_adding_does_not() {
        let line = |i: usize| format!("第{}段讲的是交易所手续费怎么计算和减免", ["一", "二", "三", "四", "五", "六", "七", "八", "九", "十"][i]);
        let p = |v: &[String]| v.iter().map(|s| format!("<p>{s}。</p>")).collect::<String>();
        let old: Vec<String> = (0..10).map(line).collect();
        let html = |v: &[String]| page("标题", "描述", "", &p(v));
        let more: Vec<String> = old.iter().cloned().chain(["新加的一段说明提币要注意的网络和地址".to_string()]).collect();
        assert_eq!(core_change(&html(&old), Some(&html(&more)), &Edits::of("+新加的一段说明提币要注意的网络和地址。"), true), "");
        let cut: Vec<String> = old[7..].to_vec();
        let d: String = old[..7].iter().map(|s| format!("-{s}。\n")).collect();
        assert!(core_change(&html(&old), Some(&html(&cut)), &Edits::of(&d), true).contains("正文换掉了约 70%"));
        assert!(core_change(&html(&old), None, &Edits::of(&d), true).contains("正文"));
    }

    #[test]
    fn guarded_pages_go_back_to_the_ai_or_wait_for_you() {
        let g: BTreeMap<String, Guard> = [("/x".to_string(), Guard::Rest(5 * D)), ("/top".to_string(), Guard::Top(1.8, 6.0, "Bing"))].into();
        let c = |p: &str| vec![Change { page: p.into(), what: "标题「a」→「b」".into() }];
        let content = item("plan", "content", "https://a.com/x", "working", 0);
        assert_eq!(hits(&content, &c("/x"), &g).undo.len(), 1);
        assert_eq!(hits(&content, &c("/top"), &g).undo.len(), 1);
        assert_eq!(hits(&content, &c("/other"), &g), Hits::default());
        // 任务就是要改前 3 名页面的标题：等你确认，不改回去
        let meta = item("low_ctr", "meta", "https://a.com/top", "working", 0);
        let h = hits(&meta, &c("/top"), &g);
        assert!(h.undo.is_empty() && h.ask[0].contains("Bing 平均排名第 1.8"));
        // 休整中的页面你自己点了「让 AI 改」：听你的
        let mut mine = item("low_ctr", "meta", "https://a.com/x", "working", 0);
        assert_eq!(hits(&mine, &c("/x"), &g).undo.len(), 1);
        mine.by_you = true;
        assert_eq!(hits(&mine, &c("/x"), &g), Hits::default());
        assert!(work_brief(&mine, &g).contains("【改标题要小心的页面】"));
        assert!(work_brief(&content, &g).contains("- /x：标题或主题"));
        // 只是正文换得多：休整的页面不管，排名靠前的管
        let b = |p: &str| vec![Change { page: p.into(), what: format!("{BODY} 60%") }];
        assert_eq!(hits(&content, &b("/x"), &g), Hits::default());
        assert_eq!(hits(&content, &b("/top"), &g).undo.len(), 1);
        // 修上线问题的不拦
        assert_eq!(hits(&item("deploy_fix", "technical", "", "working", 0), &c("/x"), &g), Hits::default());
    }

    #[test]
    fn top_pages_need_steady_clicks() {
        let t = tempfile::tempdir().unwrap();
        let dir = cache_dir(t.path());
        std::fs::create_dir_all(&dir).unwrap();
        let row = |k: &str, clicks: f64, position: f64| Row { key: k.into(), clicks, position, impressions: 50.0, ..Default::default() };
        std::fs::write(dir.join("gsc_pages.json"), serde_json::to_vec(&vec![row("https://www.a.com/top/", 5.0, 2.4), row("https://a.com/one", 1.0, 1.0), row("https://a.com/low", 9.0, 4.2), row("https://b.a.com/sub", 9.0, 1.0)]).unwrap()).unwrap();
        std::fs::write(dir.join("bing_pages.json"), serde_json::to_vec(&vec![row("https://a.com/bing", 6.0, 2.9)]).unwrap()).unwrap();
        assert_eq!(guards(t.path(), "a.com", &[], D).keys().cloned().collect::<Vec<_>>(), ["/bing", "/top"]);
    }

    /// 真实改动倒着重放（现在的线上页面当「改动前」，差异加减对调）：CASES 是 [{html, diff}] 的 json，逐条打印结果
    /// cargo test --lib page_guard::tests::live_replay -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_replay() {
        #[derive(serde::Deserialize)]
        struct C { id: String, html: String, new: Option<String>, diff: String }
        let cases: Vec<C> = serde_json::from_slice(&std::fs::read(std::env::var("CASES").unwrap()).unwrap()).unwrap();
        for c in cases {
            println!("CASE\t{}\t{}", c.id, core_change(&c.html, c.new.as_deref(), &Edits::of(&c.diff), true));
        }
    }

    /// 真实站点改动前后各构建一份，比出来的结果：PAIRS 是 [{id, prev, out, diff, focus}] 的 json
    #[test]
    #[ignore]
    fn live_builds() {
        #[derive(serde::Deserialize)]
        struct P { id: String, prev: String, out: String, diff: String, focus: Vec<String> }
        let v: Vec<P> = serde_json::from_slice(&std::fs::read(std::env::var("PAIRS").unwrap()).unwrap()).unwrap();
        for p in v {
            let (a, b) = (Path::new(&p.prev), Path::new(&p.out));
            let files = crate::site_runner::built_files(b);
            let t = Instant::now();
            let got = compare_builds(a, b, &files, &p.focus.iter().map(|x| key(x)).collect(), &Edits::of(&p.diff));
            let every = files.iter().filter(|f| f.ends_with(".html")).count();
            println!("PAIR\t{}\t{every} 页 {} ms，改到 {} 页", p.id, t.elapsed().as_millis(), got.len());
            for c in got.iter().take(6) {
                println!("PAIR\t    {} {}", c.page, c.what);
            }
        }
    }

    /// 真实数据上看一眼（只读）：cargo test --lib page_guard::tests::live_overview -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_overview() {
        let root = std::path::PathBuf::from(std::env::var("SITES").unwrap());
        let now = crate::now_secs();
        let (mut r, mut t, mut w) = (0, 0, 0);
        for d in std::fs::read_dir(root).unwrap().flatten().map(|e| e.path()) {
            let raw = std::fs::read(d.join("queue.json")).unwrap_or_default();
            let q: Vec<QueueItem> = serde_json::from_slice(&raw).unwrap_or_default();
            let rows: Vec<Row> = [read_json::<Vec<Row>>(&cache_dir(&d), "gsc_pages.json"), read_json(&cache_dir(&d), "bing_pages.json")].concat();
            let hosts: HashSet<String> = rows.iter().filter_map(|x| x.key.split("://").nth(1)?.split('/').next().map(|h| h.trim_start_matches("www.").to_string())).collect();
            let rest = resting(&q, now);
            r += rest.len();
            for h in hosts {
                for (p, g) in top_pages(&d, &h) {
                    t += 1;
                    println!("前 3 名 {h}{p}：{}", describe(&g));
                }
            }
            for i in &q {
                let n = wait_note(i, &rest);
                if !n.is_empty() {
                    w += 1;
                    println!("延后 {}：{n}", i.opp.title);
                }
            }
        }
        println!("休整 {r} 页，前 3 名 {t} 页，延后 {w} 条");
    }
}
