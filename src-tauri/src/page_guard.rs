//! 别把同一个页面的标题和主题改得太勤，也别随手动正在带来流量的页面。
//!
//! 原来的冷却（site_ops::should_enqueue）只认「同一件事」：周计划刚改完标题，「点击率偏低」过几天又能改一次。
//! 搜索引擎要几天到几周才反映新标题，没等看出效果又改，分不清哪次有用。这里按页面算（数字都在托管设置里，见 `Rules`）：
//! - 休整：标题、描述、H1 改过，或新页面刚发布，一段时间内不再改，任务自动往后排。有曝光的等满间隔、效果复盘出来再放开；
//!   没曝光的（含没收录的）没有数据可等，间隔短一些。改回原来的标题不拦；
//! - 有流量或排名靠前：点击正常就不动标题、不大幅重写；点击率明显偏低的才自动改，掉了由复盘自动回滚，不用人确认。
//!   看点击不只看排名：流量大多来自第 4–10 名，平均排名又常被长尾词拉低。
//! 修错、更新过时数据、补内容、加内链都不受限制。
//!
//! 改没改到按结果看：比构建出来的页面，不信任务标签；没有静态产物的站拿线上页面对照代码差异。

use crate::site_data::{cache_dir, read_json, Row};
use crate::site_ops::{Opportunity, QueueItem};
use crate::site_verify as sv;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

const DAY: u64 = 86_400;
/// 效果复盘在上线后第 31 天起做（site_runner::review）：间隔满了复盘还没出来，最多再等这么久
const REVIEW_WAIT: u64 = 7 * DAY;
/// 按排名保护的也要有这么多点击：只有一两次点击的平均排名不可靠
const TOP_CLICKS: f64 = 3.0;

/// 托管设置 → 页面保护。所有方案共用
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Rules {
    pub on: bool,
    /// 标题、描述、H1 改过或新页面发布后，隔几天才能再改（0＝不限）
    pub rest_days: u32,
    /// 近 28 天没有曝光的页面用这个间隔（0＝不限）
    pub quiet_days: u32,
    /// 近 28 天搜索点击到这么多次的页面，点击正常就不动标题（0＝不看点击）
    pub clicks: u32,
    /// 平均排名在前几名的页面，点击正常就不动标题（0＝不看排名）
    pub top: u32,
    /// 近 28 天曝光不到这么多次的，不因为点击率低改标题（0＝不限）。第 9 名的常见点击率约 2%，
    /// 30 次曝光本来就常常一次点击都没有，看不出标题好坏；100 次和「点击率偏低」扫描的起点一致
    pub ctr_impressions: u32,
}

impl Default for Rules {
    fn default() -> Self {
        Rules { on: true, rest_days: 28, quiet_days: 14, clicks: 10, top: 3, ctr_impressions: 100 }
    }
}

impl Rules {
    pub fn check(&self) -> Result<(), String> {
        if self.rest_days > 180 || self.quiet_days > 180 {
            return Err("改标题的间隔应在 0–180 天之间".into());
        }
        if self.top > 20 {
            return Err("排名应在 0–20 之间".into());
        }
        Ok(())
    }
}

/// 一个页面近 28 天在 Google 和 Bing 上合计的表现；`best`：点击够的那个搜索引擎上的平均排名
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Traffic {
    pub clicks: f64,
    pub impressions: f64,
    /// 按各搜索引擎的平均排名，常见的点击次数
    usual: f64,
    best: Option<(f64, &'static str)>,
    /// 分开的点击：[Google, Bing]
    by: [f64; 2],
}

/// [Google, Bing] 各自的（这一页的点击, 站里其它页面的点击）；没有新鲜数据的那家是 None
pub type Clicks = [Option<(f64, f64)>; 2];

/// 两个时候都有数据的搜索引擎合起来：[当时, 现在]。整站归零的那家多半是数据断了（掉绑、接口没给），不拿来比
pub fn both(before: &Clicks, after: &Clicks) -> Option<[(f64, f64); 2]> {
    let ok = |c: &(f64, f64)| c.0 + c.1 > 0.0;
    before.iter().zip(after).filter_map(|(b, a)| Some((b.filter(ok)?, a.filter(ok)?))).fold(None, |sum, (b, a)| {
        let [x, y] = sum.unwrap_or_default();
        Some([(x.0 + b.0, x.1 + b.1), (y.0 + a.0, y.1 + a.1)])
    })
}

/// 站点各页面的搜索数据。`known`：拉到过数据；没接数据源的站不能把「没数据」当成「没曝光」
#[derive(Default, Debug)]
pub struct Search {
    known: bool,
    /// [Google, Bing] 的数据是不是新鲜的（最近拉成功过、没报错）
    fresh: [bool; 2],
    pages: BTreeMap<String, Traffic>,
}

impl Search {
    pub fn load(site_dir: &Path, domain: &str) -> Search {
        let bare = |h: &str| h.trim().trim_start_matches("www.").to_ascii_lowercase();
        let meta = crate::site_data::load_meta(site_dir);
        let mut out = Search { known: meta.gsc.fetched_at > 0 || meta.bing.fetched_at > 0, ..Default::default() };
        out.fresh = [&meta.gsc, &meta.bing].map(|m| m.error.is_empty() && m.fetched_at + 3 * DAY > crate::now_secs());
        for (n, (file, engine)) in [("gsc_pages.json", "Google"), ("bing_pages.json", "Bing")].into_iter().enumerate() {
            // 同一页的 http / www / 带不带斜杠是分开记的，先合起来，排名按曝光加权
            let mut m: BTreeMap<String, (f64, f64, f64)> = BTreeMap::new();
            for r in read_json::<Vec<Row>>(&cache_dir(site_dir), file) {
                let host = r.key.split("://").nth(1).and_then(|x| x.split('/').next()).unwrap_or("");
                if r.key.contains(['#', '?']) || bare(host) != bare(domain) {
                    continue;
                }
                let e = m.entry(key(&r.key)).or_default();
                *e = (e.0 + r.clicks, e.1 + r.impressions, e.2 + r.position * r.impressions);
            }
            for (p, (clicks, impressions, weighted)) in m {
                let t = out.pages.entry(p).or_default();
                t.clicks += clicks;
                t.by[n] += clicks;
                t.impressions += impressions;
                let pos = if impressions > 0.0 { weighted / impressions } else { 0.0 };
                t.usual += if pos > 0.0 { impressions * crate::site_ops::expected_ctr(pos) } else { 0.0 };
                if clicks >= TOP_CLICKS && pos > 0.0 && t.best.is_none_or(|(b, _)| pos < b) {
                    t.best = Some((pos, engine));
                }
            }
        }
        out
    }

    /// 上线时记下来，复盘时比
    pub fn clicks(&self, page: &str) -> Clicks {
        let mine = self.pages.get(&key(page)).map_or([0.0; 2], |t| t.by);
        [0, 1].map(|n| self.fresh[n].then(|| (mine[n], self.pages.values().map(|t| t.by[n]).sum::<f64>() - mine[n])))
    }

    /// 曝光太少，点击率说明不了标题好坏
    pub fn too_few_for_ctr(&self, page: &str, r: &Rules) -> bool {
        r.on && self.known && self.pages.get(&key(page)).map_or(0.0, |t| t.impressions) < r.ctr_impressions as f64
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rest {
    /// 上次改标题上线（或发布）的时间、什么时候放开
    pub since: u64,
    pub until: u64,
    /// 那次改之前的标题；空＝不知道，或者是新页面
    pub was: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Guard {
    pub rest: Option<Rest>,
    /// 有流量或排名靠前：写明依据；空＝不是
    pub top: String,
    /// 有流量，但点击率不到同排名常见的一半：标题可以改
    pub low: bool,
}

pub type Guards = BTreeMap<String, Guard>;

/// 页面的键：只留路径，`/a/`、`/a`、`/a.html`、完整网址都算同一页
pub fn key(url: &str) -> String {
    let path = if url.contains("://") { sv::path_of(url) } else { url.to_string() };
    crate::site_make::norm_path(&crate::site_runner::percent_decode(&path))
}

/// 这个机会本身就是要改标题 / 描述的。只改过时年份的不算
fn retitles(o: &Opportunity) -> bool {
    o.change == "meta" && o.kind != "stale_year"
}

/// 任务里要换过时年份的页面：只换数字不算改标题，受保护的页面也照换
fn year_pages(i: &QueueItem) -> HashSet<String> {
    opps(i).filter(|o| o.kind == "stale_year").flat_map(pages_of).collect()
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

/// 这条改动动过这一页的标题
fn titled_on(i: &QueueItem, page: &str) -> bool {
    if i.core_checked { i.core_pages.iter().any(|p| p == page) } else { inferred(i).iter().any(|p| p == page) }
}

/// 改之前就有搜索数据、能比前后的
pub fn had_data(i: &QueueItem) -> bool {
    i.before.is_some() || i.before_clicks.iter().flatten().flatten().any(|c| c.0 > 0.0)
}

/// 这一页点击掉了，能不能算到这条改动头上：前后 28 天里只改过这一次，或者只有这次动了标题
pub fn to_blame(i: &QueueItem, q: &[QueueItem]) -> bool {
    let page = key(&i.opp.page);
    let near: Vec<&QueueItem> = q
        .iter()
        .filter(|o| o.id != i.id && o.status == "deployed" && o.deployed_at.abs_diff(i.deployed_at) < 28 * DAY)
        .filter(|o| opps(o).any(|x| pages_of(x).contains(&page)) || o.core_pages.contains(&page))
        .collect();
    near.is_empty() || (titled_on(i, &page) && !near.iter().any(|o| titled_on(o, &page)))
}

/// 修上线问题的、你自己写的任务不受限制（你说要改就改）
pub fn exempt(i: &QueueItem) -> bool {
    theirs(&i.opp)
}

fn theirs(o: &Opportunity) -> bool {
    matches!(o.kind.as_str(), "followup" | "deploy_fix") || o.source == "manual"
}

/// 这条改动最近一次让标题变的时间：上线；上线超过一天才回滚的，回滚又变了一次，从回滚算。
/// 上线后很快验收没过回滚的不算，搜索引擎多半还没看到
fn changed_at(i: &QueueItem) -> Option<u64> {
    match i.status.as_str() {
        "deployed" if i.deployed_at > 0 => Some(i.deployed_at),
        "rolled_back" if i.deployed_at > 0 && i.rolled_back_at >= i.deployed_at + DAY => Some(i.rolled_back_at),
        _ => None,
    }
}

fn resting(q: &[QueueItem], search: &Search, r: &Rules, now: u64) -> BTreeMap<String, Rest> {
    let mut out: BTreeMap<String, Rest> = BTreeMap::new();
    for i in q {
        let Some(since) = changed_at(i) else { continue };
        let live = i.status == "deployed";
        let fresh: Vec<String> = i.new_pages.iter().map(|p| key(p)).collect();
        let titled = if i.core_checked { i.core_pages.clone() } else { inferred(i) };
        for p in titled.into_iter().chain(fresh.iter().filter(|_| live).cloned()) {
            let seen = !search.known || search.pages.get(&p).is_some_and(|t| t.impressions > 0.0);
            let days = if seen { r.rest_days } else { r.quiet_days } as u64;
            // 有数据可复盘、还没复盘的：等复盘出来，不然分不清是哪次改动的效果
            let reviewing = seen && live && days >= 28 && i.review.is_empty() && had_data(i) && key(&i.opp.page) == p;
            let until = since + days * DAY + if reviewing { REVIEW_WAIT } else { 0 };
            if days == 0 || now >= until || out.get(&p).is_some_and(|x| x.since >= since) {
                continue;
            }
            let was = if live { i.core_was.get(&p).cloned().unwrap_or_default() } else { String::new() };
            out.insert(p, Rest { since, until, was });
        }
    }
    out
}

fn top_reason(t: &Traffic, r: &Rules) -> String {
    let ranked = t.best.filter(|(pos, _)| r.top > 0 && *pos <= r.top as f64);
    if let Some((pos, e)) = ranked {
        return format!("{e} 平均排名第 {pos:.1}，近 28 天 {:.0} 次点击", t.clicks);
    }
    if r.clicks > 0 && t.clicks >= r.clicks as f64 { format!("近 28 天 {:.0} 次搜索点击", t.clicks) } else { String::new() }
}

/// 这个站现在受保护的页面
pub fn guards(search: &Search, q: &[QueueItem], r: &Rules, now: u64) -> Guards {
    let mut out = Guards::new();
    if !r.on {
        return out;
    }
    for (p, t) in &search.pages {
        let top = top_reason(t, r);
        if !top.is_empty() {
            let g = out.entry(p.clone()).or_default();
            g.low = t.impressions >= r.ctr_impressions as f64 && t.clicks < t.usual * 0.5;
            g.top = top;
        }
    }
    // 试过改标题、点击掉了又回滚的：说明原来的标题更好，不反复试
    for i in q.iter().filter(|i| i.status == "rolled_back" && i.review == "negative") {
        for (_, g) in out.iter_mut().filter(|(p, _)| titled_on(i, p)) {
            g.low = false;
        }
    }
    for (p, rest) in resting(q, search, r, now) {
        out.entry(p).or_default().rest = Some(rest);
    }
    out
}

pub fn load(data_dir: &Path, site_dir: &Path, domain: &str, q: &[QueueItem], now: u64) -> Guards {
    guards(&Search::load(site_dir, domain), q, &crate::managed::load(data_dir).page_rules, now)
}

/// 只改标题 / 描述、而且要改的页面都还在休整：等到什么时候再做。带着别的活的照做，标题那部分不动
pub fn wait_until(i: &QueueItem, g: &Guards) -> Option<u64> {
    wait(i, g).map(|(_, until)| until)
}

fn wait(i: &QueueItem, g: &Guards) -> Option<(u64, u64)> {
    if i.status != "open" || exempt(i) || !opps(i).all(retitles) {
        return None;
    }
    let rest: Option<Vec<(u64, u64)>> = intended(i).iter().map(|p| g.get(p)?.rest.as_ref().map(|r| (r.since, r.until))).collect();
    rest?.into_iter().max_by_key(|(_, until)| *until)
}

/// 这一页点击正常，标题先不动
fn healthy(g: &Guard) -> bool {
    !g.top.is_empty() && !g.low
}

/// 只改标题的任务，要改的页面现在都不该动（休整，或点击正常）：先不做
pub fn waits(i: &QueueItem, g: &Guards) -> bool {
    let want = intended(i);
    i.status == "open" && !exempt(i) && opps(i).all(retitles) && !want.is_empty() && want.iter().all(|p| g.get(p).is_some_and(|x| x.rest.is_some() || healthy(x)))
}

/// 这个机会只是改一个点击正常的页面的标题：不用排
pub fn needless(o: &Opportunity, g: &Guards) -> bool {
    let pages = pages_of(o);
    retitles(o) && !pages.is_empty() && pages.iter().all(|p| g.get(p).is_some_and(healthy))
}

/// 每轮挑任务之前整理队列，返回（重新排上的, 去掉的改标题机会数）：
/// - 换年份的任务以前被「标题先别动」的名单误拦、当成「不用改」关掉的，重新排一次；
/// - 几件事并成一条的，去掉里面现在不该做的改标题（点击正常，或还在休整），不让 AI 拿到互相矛盾的要求。
///   扫描和周计划到时候会重新提；你自己加的、修上线问题的不去掉。
pub fn tidy(q: &mut [QueueItem], g: &Guards) -> (Vec<String>, usize) {
    let mut again = Vec::new();
    for i in q.iter_mut().filter(|i| i.status == "done" && !i.year_retried && !year_pages(i).is_empty()) {
        if i.note.starts_with(crate::site_runner::NO_CHANGE) && ["先别动", "保护名单"].iter().any(|w| i.note.contains(w)) {
            i.status = "open".into();
            i.year_retried = true;
            i.note.clear();
            again.push(i.opp.title.clone());
        }
    }
    let idle = |o: &Opportunity| {
        let pages = pages_of(o);
        !theirs(o) && retitles(o) && !pages.is_empty() && pages.iter().all(|p| g.get(p).is_some_and(|x| x.rest.is_some() || healthy(x)))
    };
    let mut dropped = 0;
    for i in q.iter_mut().filter(|i| i.status == "open" && !i.by_you && !exempt(i) && !i.also.is_empty()) {
        // 全都不该做的整条往后排（见 waits），不在这里拆
        if opps(i).all(idle) {
            continue;
        }
        let before = i.also.len();
        i.also.retain(|o| !idle(o));
        dropped += before - i.also.len();
        if idle(&i.opp) {
            i.opp = i.also.remove(0);
            dropped += 1;
        }
    }
    (again, dropped)
}

fn day(t: u64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_opt(t as i64, 0).single().map(|d| d.format("%-m 月 %-d 日").to_string()).unwrap_or_default()
}

/// 卡片上的说明；空＝不用等
pub fn wait_note(i: &QueueItem, g: &Guards) -> String {
    match wait(i, g) {
        Some((since, until)) => format!("这一页 {} 刚发布或改过标题，等到 {} 再做，到时先看还需不需要改", day(since), day(until)),
        None if waits(i, g) => "这一页正在带来点击、点击率也正常，先不动标题；明显偏低了再改".into(),
        None => String::new(),
    }
}

fn describe(g: &Guard) -> String {
    let mut v = Vec::new();
    if let Some(r) = &g.rest {
        v.push(format!("{} 刚发布或改过标题，{} 前先不改", day(r.since), day(r.until)));
    }
    if !g.top.is_empty() {
        v.push(if g.low { format!("{}，但点击率不到同排名常见的一半", g.top) } else { g.top.clone() });
    }
    v.join("；")
}

const LIST_MAX: usize = 30;

fn list(g: &Guards, first: &HashSet<String>) -> String {
    let (mut a, b): (Vec<_>, Vec<_>) = g.iter().partition(|(p, _)| first.contains(*p));
    a.extend(b);
    let mut s: String = a
        .iter()
        .take(LIST_MAX)
        .map(|(p, x)| {
            let was = x.rest.as_ref().filter(|r| first.contains(*p) && !r.was.is_empty()).map(|r| format!("；上次改之前的标题是「{}」，确认是那次改标题造成下滑时可以改回它", r.was)).unwrap_or_default();
            format!("- {p}：{}{was}\n", describe(x))
        })
        .collect();
    if a.len() > LIST_MAX {
        s.push_str(&format!("（另有 {} 页，略）\n", a.len() - LIST_MAX));
    }
    s
}

/// 做计划时给 AI 看的
pub fn plan_brief(g: &Guards, search: &Search, q: &[QueueItem], r: &Rules) -> String {
    if !r.on {
        return String::new();
    }
    let mut s = String::new();
    let (low, keep): (Guards, Guards) = g.clone().into_iter().partition(|(_, x)| x.rest.is_none() && x.low);
    if !low.is_empty() {
        s.push_str(&format!("【有流量但点击率偏低的页面】可以安排改标题和描述，保留正在带来排名的词，不换主题：\n{}\n", list(&low, &HashSet::new())));
    }
    if !keep.is_empty() {
        s.push_str(&format!("【标题和主题先别动的页面】不要给下面这些页面安排改标题、改描述、换主题或整篇重写；更新过时数据、改错、补缺的内容、加站内链接可以安排：\n{}\n", list(&keep, &HashSet::new())));
    }
    if r.ctr_impressions > 0 {
        s.push_str(&format!("【曝光少的页面】近 28 天曝光不到 {} 次的页面，点击率说明不了问题，不要因为点击率低去改标题；没有曝光的页面先补内容、加站内链接。\n\n", r.ctr_impressions));
    }
    // 查过还没收录的新页面（后来在 Google 有曝光的说明已经收了）
    let missing: Vec<String> = q
        .iter()
        .filter(|i| i.status == "deployed" && i.index_state == "not_indexed" && !i.index_note.is_empty())
        .filter(|i| !i.new_pages.iter().any(|p| search.pages.get(&key(p)).is_some_and(|t| t.impressions > 0.0)))
        .take(10)
        .map(|i| format!("- {}", i.index_note))
        .collect();
    if !missing.is_empty() {
        s.push_str(&format!(
            "【Google 还没收录的页面】改标题一般解决不了收录，按卡住的原因安排：「已发现」多半是站内链接少，从已收录的相关页面加链接；「已抓取」多半是内容薄或和已有页面重复，加厚内容或合并：\n{}\n\n",
            missing.join("\n")
        ));
    }
    s
}

/// 动手改之前给 AI 看的
pub fn work_brief(i: &QueueItem, g: &Guards) -> String {
    if g.is_empty() || exempt(i) {
        return String::new();
    }
    let want = intended(i);
    let (go, keep): (Guards, Guards) = g.clone().into_iter().partition(|(p, x)| want.contains(p) && (i.by_you || (x.rest.is_none() && !healthy(x))));
    let mine: HashSet<String> = opps(i).flat_map(pages_of).collect();
    let mut s = String::new();
    if !keep.is_empty() {
        s.push_str(&format!("【标题和主题先别动的页面】下面这些页面不要改标题、描述和 H1，不要换主题，写着点击次数的也不要整篇重写；改错、更新过时数据、补缺的内容、加站内链接可以。和这条任务的其它要求冲突时以这里为准，在说明里写一句：\n{}\n", list(&keep, &mine)));
    }
    let mut years: Vec<String> = year_pages(i).into_iter().filter(|p| keep.contains_key(p)).collect();
    if !years.is_empty() {
        years.sort();
        s.push_str(&format!("【年份照换】{} 虽然在上面的名单里，这条任务要换的过时年份照样换：标题、描述和 H1 里只把年份换掉，其它字一个不动。这不算违反上面的规定，不要因为在名单里就回「不用改」。\n\n", years.join("、")));
    }
    if !go.is_empty() {
        s.push_str(&format!("【改标题要小心的页面】下面这些页面这次可以改标题，但保留正在带来排名的词，只改必要的地方，不换主题：\n{}\n", list(&go, &mine)));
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
    /// 标题变了的，原来的标题
    pub was: String,
    /// 没比出来，只是按任务猜的
    pub guess: bool,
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

/// 这次把标题改掉了的，原来的标题；没动标题是空的
fn old_title(old: &str, new: Option<&str>, e: &Edits) -> String {
    let was = sv::html_title(old);
    let gone = match new.map(sv::html_title) {
        Some(now) => words(&was) != words(&now),
        None => gone_from_source(&was, e),
    };
    if gone { was } else { String::new() }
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
            v.push(Change { page, what, was: old_title(&a, Some(&b), e), guess: false });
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
            v.push(Change { page: page.clone(), what, was: old_title(&html, None, e), guess: false });
        }
    }
    v
}

pub type Heads = BTreeMap<String, [String; 3]>;

/// 线上页面现在的 [标题, 描述, H1]；打不开的不在里面
pub async fn live_heads(domain: &str, pages: &[String]) -> Heads {
    let client = sv::client();
    let mut set = tokio::task::JoinSet::new();
    for page in pages.iter().take(12).cloned() {
        let req = client.get(format!("https://{domain}{page}")).timeout(Duration::from_secs(15));
        set.spawn(async move {
            let html = req.send().await.ok()?.error_for_status().ok()?.text().await.ok()?;
            Some((page, [sv::html_title(&html), sv::meta_content(&html, "description"), h1(&html)]))
        });
    }
    let mut out = Heads::new();
    while let Some(r) = set.join_next().await {
        out.extend(r.ok().flatten());
    }
    out
}

/// 上线前后都读到了、标题 / 描述 / H1 的字变了的页面 → 原来的标题（标题没变是空的）。
/// 从代码差异里看不出来的靠它：自动转换的繁体页、标题由模板或数据库拼出来的页面。只有数字变了（价格、年份）不算
pub fn heads_changed(before: &Heads, after: &Heads) -> BTreeMap<String, String> {
    let differs = |a: &str, b: &str| !a.is_empty() && !b.is_empty() && words(a) != words(b);
    before
        .iter()
        .filter_map(|(p, a)| Some((p, a, after.get(p)?)))
        .filter(|(_, a, b)| a.iter().zip(b.iter()).any(|(x, y)| differs(x, y)))
        .map(|(p, a, b)| (p.clone(), if differs(&a[0], &b[0]) { a[0].clone() } else { String::new() }))
        .collect()
}

/// 记到这条改动上的：标题变了的页面。猜的只算这次允许改的——不该动的页面 AI 多半照说的没动
pub fn titled_pages(i: &QueueItem, changes: &[Change], g: &Guards) -> Vec<String> {
    let free = |p: &str| i.by_you || g.get(p).is_none_or(|x| x.rest.is_none() && !healthy(x));
    changes.iter().filter(|c| c.titled() && (!c.guess || free(&c.page))).map(|c| c.page.clone()).take(500).collect()
}

/// 这次不该动、却动了的页面
#[derive(Default, Debug, PartialEq)]
pub struct Hits {
    /// 刚改过标题、还在休整的：交回 AI 改回去；改不回去就照常上线（复盘会看效果）
    pub rest: Vec<String>,
    /// 有流量、不该动的：交回 AI 改回去；改不回去才要你确认（这一页不是任务的主页面，复盘看不到）
    pub top: Vec<String>,
}

pub fn hits(i: &QueueItem, changes: &[Change], g: &Guards, e: &Edits) -> Hits {
    let mut h = Hits::default();
    if exempt(i) {
        return h;
    }
    let want = intended(i);
    for c in changes.iter().filter(|c| !c.guess) {
        let Some(x) = g.get(&c.page) else { continue };
        let line = format!("{}：{}（{}）", c.page, c.what, describe(x));
        let wanted = want.contains(&c.page);
        // 刚改过的又要改：你自己点的、改回原来标题的不拦
        let back = |r: &Rest| {
            let was = main_part(&r.was);
            was.chars().count() >= 4 && !c.was.is_empty() && e.added.contains(&was)
        };
        let resting = c.titled() && x.rest.as_ref().is_some_and(|r| !back(r) && !(i.by_you && wanted));
        let restored = x.rest.as_ref().is_some_and(back);
        // 有流量的：你点的、点击率偏低任务就是来改标题的，放行；效果由复盘看着，掉了自动回滚
        let allowed = restored || (wanted && (i.by_you || x.low));
        if !x.top.is_empty() && (resting || !allowed) {
            h.top.push(line);
        } else if resting {
            h.rest.push(line);
        }
    }
    h
}

impl Hits {
    pub fn undo(&self) -> Vec<String> {
        self.top.iter().chain(&self.rest).cloned().collect()
    }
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

    /// 有曝光的页面
    fn seen(pages: &[&str]) -> Search {
        Search { known: true, fresh: [true; 2], pages: pages.iter().map(|p| (p.to_string(), Traffic { impressions: 40.0, ..Default::default() })).collect() }
    }

    #[test]
    fn a_page_rests_whoever_changed_its_title() {
        let now = 100 * D;
        let rest = |q: &[QueueItem]| guards(&seen(&["/x", "/y"]), q, &Rules::default(), now);
        let done = item("plan", "meta", "https://a.com/x/", "deployed", now - 6 * D);
        // 周计划改过，「点击率偏低」要等；网址写法不同也认得
        let next = item("low_ctr", "meta", "https://www.a.com/x", "open", 0);
        assert_eq!(wait_until(&next, &rest(&[done.clone()])), Some(now + 22 * D));
        assert!(wait_note(&next, &rest(&[done.clone()])).contains("再做"));
        // 满 28 天、别的页面、补内容、只改年份：不等
        assert_eq!(wait_until(&next, &rest(&[item("plan", "meta", "https://a.com/x/", "deployed", now - 28 * D)])), None);
        assert_eq!(wait_until(&item("low_ctr", "meta", "https://a.com/y", "open", 0), &rest(&[done.clone()])), None);
        assert_eq!(wait_until(&item("plan", "content", "https://a.com/x", "open", 0), &rest(&[done.clone()])), None);
        assert_eq!(wait_until(&item("stale_year", "meta", "https://a.com/x", "open", 0), &rest(&[done.clone()])), None);
        // 没写页面的不等
        assert_eq!(wait_until(&item("plan", "meta", "", "open", 0), &rest(&[done.clone()])), None);
        // 还带着补内容的活：照做
        let mut both = next.clone();
        both.also = vec![item("striking", "content", "https://a.com/x", "", 0).opp];
        assert_eq!(wait_until(&both, &rest(&[done.clone()])), None);
        // 有记录的按实际改到的算：补内容的任务顺手改了标题也算，标着改标题其实没改的不算
        let mut c = item("plan", "content", "https://a.com/x", "deployed", now - D);
        (c.core_checked, c.core_pages) = (true, vec!["/x".into()]);
        assert!(wait_until(&next, &rest(&[c])).is_some());
        let mut m = item("plan", "meta", "https://a.com/x", "deployed", now - D);
        m.core_checked = true;
        assert_eq!(wait_until(&next, &rest(&[m])), None);
        // 关掉、间隔填 0：不等
        for r in [Rules { on: false, ..Default::default() }, Rules { rest_days: 0, ..Default::default() }] {
            assert_eq!(wait_until(&next, &guards(&seen(&["/x"]), &[done.clone()], &r, now)), None);
        }
    }

    #[test]
    fn how_long_a_page_rests_depends_on_what_there_is_to_wait_for() {
        let now = 100 * D;
        let next = item("low_ctr", "meta", "https://a.com/x", "open", 0);
        let wait = |s: &Search, i: QueueItem| wait_until(&next, &guards(s, &[i], &Rules::default(), now));
        let done = |ago: u64| item("plan", "meta", "https://a.com/x", "deployed", now - ago * D);
        // 没曝光：14 天就放开；没接数据源的不能当没曝光
        assert_eq!(wait(&seen(&[]), done(10)), Some(now + 4 * D));
        assert_eq!(wait(&seen(&[]), done(14)), None);
        assert_eq!(wait(&Search::default(), done(14)), Some(now + 14 * D));
        // 复盘没出来：满 28 天再等，最晚 35 天；复盘完就放开
        let mut r = done(29);
        r.before = Some(Row::default());
        assert_eq!(wait(&seen(&["/x"]), r.clone()), Some(now + 6 * D));
        r.review = "neutral".into();
        assert_eq!(wait(&seen(&["/x"]), r.clone()), None);
        r.review.clear();
        r.deployed_at = now - 35 * D;
        assert_eq!(wait(&seen(&["/x"]), r), None);
        // 刚发布的新页面从发布那天算
        let mut n = item("plan", "new_content", "", "deployed", now - 5 * D);
        n.new_pages = vec!["https://a.com/x/".into()];
        assert_eq!(wait(&seen(&["/x"]), n.clone()), Some(now + 23 * D));
        assert_eq!(wait(&seen(&[]), n), Some(now + 9 * D));
        // 回滚又改了一次标题：从回滚那天重新算；上线当天就回滚的不算
        let mut b = item("plan", "meta", "https://a.com/x", "rolled_back", now - 40 * D);
        b.rolled_back_at = now - 8 * D;
        assert_eq!(wait(&seen(&["/x"]), b.clone()), Some(now + 20 * D));
        b.rolled_back_at = b.deployed_at + 3600;
        assert_eq!(wait(&seen(&["/x"]), b), None);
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
        let rest = |was: &str| Guard { rest: Some(Rest { since: 5 * D, until: 33 * D, was: was.into() }), ..Default::default() };
        let top = "Bing 平均排名第 1.8，近 28 天 6 次点击";
        let mut g: Guards = [("/x".to_string(), rest("")), ("/top".to_string(), Guard { top: top.into(), ..Default::default() })].into();
        let c = |p: &str| vec![Change { page: p.into(), what: "标题「a」→「b」".into(), was: "a".into(), guess: false }];
        let e = Edits::of("-title: 现在的标题写法\n+title: 原来的标题写法\n");
        let content = item("plan", "content", "https://a.com/x", "working", 0);
        assert_eq!(hits(&content, &c("/x"), &g, &e).rest.len(), 1);
        assert_eq!(hits(&content, &c("/top"), &g, &e).top.len(), 1);
        assert_eq!(hits(&content, &c("/other"), &g, &e), Hits::default());
        // 任务就是要改有流量页面的标题：点击正常的不动，偏低的、你点的放行，都不用确认
        let mut meta = item("low_ctr", "meta", "https://a.com/top", "open", 0);
        assert_eq!(hits(&meta, &c("/top"), &g, &e).top.len(), 1);
        assert!(waits(&meta, &g) && needless(&meta.opp, &g) && wait_note(&meta, &g).contains("点击率也正常") && wait_until(&meta, &g).is_none());
        g.get_mut("/top").unwrap().low = true;
        assert_eq!(hits(&meta, &c("/top"), &g, &e), Hits::default());
        assert_eq!(hits(&content, &c("/top"), &g, &e).top.len(), 1, "不是来改标题的，还是不能动");
        assert!(!waits(&meta, &g) && !needless(&meta.opp, &g) && work_brief(&meta, &g).contains("【改标题要小心的页面】"));
        g.get_mut("/top").unwrap().low = false;
        meta.by_you = true;
        assert_eq!(hits(&meta, &c("/top"), &g, &e), Hits::default());
        // 休整中的页面你自己点了「让 AI 改」：听你的
        let mut mine = item("low_ctr", "meta", "https://a.com/x", "working", 0);
        assert_eq!(hits(&mine, &c("/x"), &g, &e).rest.len(), 1);
        mine.by_you = true;
        assert_eq!(hits(&mine, &c("/x"), &g, &e), Hits::default());
        assert!(work_brief(&mine, &g).contains("【改标题要小心的页面】"));
        assert!(work_brief(&content, &g).contains("- /x："));
        g.get_mut("/x").unwrap().top = top.into();
        assert_eq!(hits(&mine, &c("/x"), &g, &e), Hits::default());
        // 改回上次改之前的标题：休整期内也不拦，有流量的也一样
        g.insert("/x".into(), rest("原来的标题写法 | 站名"));
        assert_eq!(hits(&content, &c("/x"), &g, &e), Hits::default());
        assert!(work_brief(&content, &g).contains("可以改回它"));
        g.get_mut("/x").unwrap().top = top.into();
        assert_eq!(hits(&content, &c("/x"), &g, &e), Hits::default());
        g.insert("/x".into(), rest(""));
        // 只是正文换得多：休整的页面不管，有流量的管
        let b = |p: &str| vec![Change { page: p.into(), what: format!("{BODY} 60%"), was: String::new(), guess: false }];
        assert_eq!(hits(&content, &b("/x"), &g, &e), Hits::default());
        assert_eq!(hits(&content, &b("/top"), &g, &e).top.len(), 1);
        // 你自己写的任务：说改就改，不拦也不往后排
        let mut own = item("plan", "meta", "https://a.com/top", "open", 0);
        own.opp.source = "manual".into();
        assert!(hits(&own, &c("/top"), &g, &e) == Hits::default() && !waits(&own, &g));
        // 没比出来、按任务猜的：不当成动了，也不记成改过；这次允许改的才记
        let guess = vec![Change { guess: true, ..c("/x").remove(0) }, Change { guess: true, ..c("/free").remove(0) }];
        assert_eq!(hits(&content, &guess, &g, &e), Hits::default());
        assert_eq!(titled_pages(&content, &guess, &g), ["/free"]);
        // 修上线问题的不拦
        assert_eq!(hits(&item("deploy_fix", "technical", "", "working", 0), &c("/x"), &g, &e), Hits::default());
    }

    #[test]
    fn a_stale_year_is_replaced_even_on_a_protected_page() {
        let mut g: Guards = [("/x".to_string(), Guard { top: "近 28 天 18 次搜索点击".into(), ..Default::default() })].into();
        let year = |status: &str| item("stale_year", "meta", "https://a.com/x/", status, 0);
        let low = item("low_ctr", "meta", "https://a.com/x", "open", 0).opp;
        assert!(work_brief(&year("open"), &g).contains("【年份照换】/x "));
        assert!(!work_brief(&item("plan", "content", "https://a.com/x", "open", 0), &g).contains("【年份照换】"));
        assert!(!work_brief(&item("stale_year", "meta", "https://a.com/y", "open", 0), &g).contains("【年份照换】"));
        // 并在一起的「点击率偏低」：点击正常就去掉，不管它是主是次
        let mut a = year("open");
        a.also = vec![low.clone()];
        let mut b = QueueItem { opp: low.clone(), ..year("open") };
        b.also = vec![year("open").opp];
        let mut mine = QueueItem { by_you: true, ..a.clone() };
        mine.id = "mine".into();
        let mut q = [a.clone(), b, mine];
        assert_eq!(tidy(&mut q, &g), (vec![], 2));
        assert!(q[..2].iter().all(|i| i.opp.kind == "stale_year" && i.also.is_empty()) && q[2].also.len() == 1);
        // 并进来的是你自己加的：不去掉
        let mut own = a.clone();
        own.also[0].source = "manual".into();
        assert_eq!(tidy(&mut [own], &g).1, 0);
        // 真的偏低：留着
        g.get_mut("/x").unwrap().low = true;
        assert_eq!(tidy(&mut [a.clone()], &g).1, 0);
        // 全是改标题的：不拆，整条往后排
        g.get_mut("/x").unwrap().low = false;
        let mut both = QueueItem { opp: low.clone(), ..year("open") };
        both.also = vec![low];
        assert_eq!(tidy(&mut [both], &g).1, 0);
        // 被名单误拦关掉的重新排一次，只一次；别的理由不重排
        let done = |why: &str| QueueItem { note: format!("{}{why}", crate::site_runner::NO_CHANGE), ..year("done") };
        let mut q = [done("在「标题和主题先别动的页面」保护名单中"), done("这页是 2026 年的存档")];
        assert_eq!(tidy(&mut q, &g).0.len(), 1);
        assert!(q[0].status == "open" && q[0].year_retried && q[1].status == "done");
        (q[0].status, q[0].note) = ("done".into(), done("保护名单").note);
        assert!(tidy(&mut q, &g).0.is_empty());
    }

    #[test]
    fn title_changes_are_seen_on_the_live_page() {
        let h = |t: &str, d: &str| [t.to_string(), d.to_string(), String::new()];
        let before: Heads = [("/hant/x".into(), h("加密貨幣新手教程", "介紹")), ("/pay".into(), h("微信買幣 ¥6.63", "舊的描述")), ("/price".into(), h("BTC $100", "2026 年")), ("/gone".into(), h("a 頁", ""))].into();
        let after: Heads = [("/hant/x".into(), h("加密貨幣入門教程", "介紹")), ("/pay".into(), h("微信買幣 ¥6.70", "新的說明")), ("/price".into(), h("BTC $101", "2027 年"))].into();
        let got = heads_changed(&before, &after);
        assert_eq!(got.into_iter().collect::<Vec<_>>(), [("/hant/x".to_string(), "加密貨幣新手教程".to_string()), ("/pay".to_string(), String::new())]);
    }

    #[test]
    fn pages_with_traffic_are_protected_at_any_rank() {
        let t = tempfile::tempdir().unwrap();
        let dir = cache_dir(t.path());
        std::fs::create_dir_all(&dir).unwrap();
        let row = |k: &str, clicks: f64, position: f64| Row { key: k.into(), clicks, position, impressions: 50.0, ..Default::default() };
        let g = vec![row("https://www.a.com/top/", 5.0, 2.4), row("https://a.com/one", 1.0, 1.0), row("https://a.com/tail", 9.0, 38.9), row("https://b.a.com/sub", 90.0, 1.0), row("http://a.com/split", 6.0, 7.0), row("https://a.com/split/", 5.0, 7.0)];
        std::fs::write(dir.join("gsc_pages.json"), serde_json::to_vec(&g).unwrap()).unwrap();
        // 单看 Google 不到 10 次，加上 Bing 就到了
        std::fs::write(dir.join("bing_pages.json"), serde_json::to_vec(&vec![row("https://a.com/tail", 4.0, 6.0), row("https://a.com/few", 9.0, 6.0)]).unwrap()).unwrap();
        let s = Search::load(t.path(), "a.com");
        let keys = |r: &Rules| guards(&s, &[], r, D).keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&Rules::default()), ["/split", "/tail", "/top"]);
        assert_eq!(keys(&Rules { clicks: 0, ..Default::default() }), ["/top"]);
        assert_eq!(keys(&Rules { top: 0, ..Default::default() }), ["/split", "/tail"]);
        // 曝光够、点击不到同排名常见的一半才算偏低
        let low = |clicks: f64, impressions: f64| {
            let t = Traffic { clicks, impressions, usual: impressions * 0.05, ..Default::default() };
            guards(&Search { known: true, fresh: [true; 2], pages: [("/p".to_string(), t)].into() }, &[], &Rules::default(), D)["/p"].low
        };
        assert!(low(10.0, 500.0) && !low(20.0, 500.0) && !low(10.0, 90.0));
        // 曝光太少的不看点击率；没拉到过数据的不判断
        let known = Search { known: true, fresh: [false; 2], pages: s.pages };
        assert!(known.too_few_for_ctr("https://a.com/new", &Rules::default()) && !known.too_few_for_ctr("https://a.com/split", &Rules::default()));
        let c = Search { fresh: [true, true], ..known };
        assert_eq!(c.clicks("https://a.com/tail/"), [Some((9.0, 17.0)), Some((4.0, 9.0))]);
        assert_eq!(Search { fresh: [true, false], ..c }.clicks("https://a.com/tail/")[1], None);
        assert!(!Search::default().too_few_for_ctr("https://a.com/new", &Rules::default()));
    }

    #[test]
    fn a_source_that_went_dark_is_not_a_drop() {
        let c = |g: (f64, f64), b: (f64, f64)| [Some(g), Some(b)];
        // Bing 整站归零：只比 Google
        assert_eq!(both(&c((2.0, 10.0), (12.0, 30.0)), &c((2.0, 9.0), (0.0, 0.0))), Some([(2.0, 10.0), (2.0, 9.0)]));
        assert_eq!(both(&c((2.0, 10.0), (12.0, 30.0)), &c((1.0, 9.0), (3.0, 30.0))), Some([(14.0, 40.0), (4.0, 39.0)]));
        // 后来才绑的、这次没拉成功的：不比
        assert_eq!(both(&[None, Some((12.0, 30.0))], &[Some((2.0, 9.0)), None]), None);
    }

    #[test]
    fn a_drop_is_pinned_on_one_change_and_not_retried() {
        let mk = |id: &str, change: &str, day: u64| QueueItem { id: id.into(), ..item("plan", change, "https://a.com/x", "deployed", day * D) };
        let (t, c, c2, old) = (mk("t", "meta", 60), mk("c", "content", 70), mk("c2", "content", 65), mk("o", "meta", 20));
        assert!(to_blame(&t, &[t.clone(), old.clone()]) && to_blame(&t, &[t.clone(), c.clone()]));
        assert!(!to_blame(&c, &[t.clone(), c.clone()]) && !to_blame(&c, &[c.clone(), c2]));
        // 只有 Bing 数据的页面也能复盘
        let mut b = c.clone();
        assert!(!had_data(&b));
        b.before_clicks = Some([None, Some((12.0, 30.0))]);
        assert!(had_data(&b));
        // 试过、掉了、回滚了的：点击率再低也不再试
        let s = Search { known: true, fresh: [true; 2], pages: [("/x".to_string(), Traffic { clicks: 10.0, impressions: 500.0, usual: 25.0, ..Default::default() })].into() };
        assert!(guards(&s, &[], &Rules::default(), 200 * D)["/x"].low);
        let bad = QueueItem { status: "rolled_back".into(), review: "negative".into(), rolled_back_at: 95 * D, ..t };
        assert!(!guards(&s, &[bad], &Rules::default(), 200 * D)["/x"].low);
    }

    #[test]
    fn the_plan_hears_about_quiet_and_unindexed_pages() {
        let mut i = item("plan", "new_content", "", "deployed", D);
        (i.new_pages, i.index_state, i.index_note) = (vec!["https://a.com/n/".into()], "not_indexed".into(), "/n/：已发现 - 尚未编入索引".into());
        let q = [i];
        let r = Rules::default();
        let b = plan_brief(&Guards::new(), &seen(&[]), &q, &r);
        assert!(b.contains("不到 100 次") && b.contains("- /n/：已发现"), "{b}");
        assert!(!plan_brief(&Guards::new(), &seen(&["/n"]), &q, &r).contains("/n/"), "后来有曝光了，就是收录了");
        assert_eq!(plan_brief(&Guards::new(), &seen(&[]), &q, &Rules { on: false, ..r }), "");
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

    /// 真实队列上试一遍整理和说明（只读，不写回）：SITES=…/sites cargo test --lib page_guard::tests::live_tidy -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_tidy() {
        let root = std::path::PathBuf::from(std::env::var("SITES").unwrap());
        let sites: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(root.parent().unwrap().join("sites.json")).unwrap()).unwrap();
        for s in &sites {
            let (d, domain) = (root.join(s["id"].as_str().unwrap()), s["domain"].as_str().unwrap_or(""));
            let mut q: Vec<QueueItem> = serde_json::from_slice(&std::fs::read(d.join("queue.json")).unwrap_or_default()).unwrap_or_default();
            let g = guards(&Search::load(&d, domain), &q, &Rules::default(), crate::now_secs());
            let (again, dropped) = tidy(&mut q, &g);
            if again.len() + dropped > 0 {
                println!("TIDY {domain} 重新排上 {again:?} 去掉 {dropped}");
            }
            for i in q.iter().filter(|i| i.status == "open" && !year_pages(i).is_empty()) {
                let b = work_brief(i, &g);
                println!("TIDY   {domain} {} 还并着 {:?} waits={} | {}", i.opp.title, i.also.iter().map(|o| &o.kind).collect::<Vec<_>>(), waits(i, &g), b.lines().find(|l| l.contains("年份照换")).unwrap_or("不在名单里"));
            }
        }
        let h = live_heads("bsvar.com", &["/hant/guide/c/beginner".into(), "/no-such-page-xyz".into()]).await;
        println!("TIDY 线上 {h:?}");
    }

    /// 真实数据上看一眼（只读）：cargo test --lib page_guard::tests::live_overview -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_overview() {
        let root = std::path::PathBuf::from(std::env::var("SITES").unwrap());
        let now = crate::now_secs();
        let sites: serde_json::Value = serde_json::from_slice(&std::fs::read(root.parent().unwrap().join("sites.json")).unwrap()).unwrap();
        let sites = sites.as_array().cloned().or_else(|| sites["sites"].as_array().cloned()).unwrap();
        let (mut rest, mut quiet, mut top, mut clicks, mut all, mut wait) = (0, 0, 0, 0.0, 0.0, 0);
        for s in &sites {
            let (d, domain) = (root.join(s["id"].as_str().unwrap()), s["domain"].as_str().unwrap_or(""));
            let q: Vec<QueueItem> = serde_json::from_slice(&std::fs::read(d.join("queue.json")).unwrap_or_default()).unwrap_or_default();
            let search = Search::load(&d, domain);
            let g = guards(&search, &q, &Rules::default(), now);
            all += search.pages.values().map(|t| t.clicks).sum::<f64>();
            for (p, x) in &g {
                if x.rest.is_some() {
                    rest += 1;
                    quiet += search.pages.get(p).is_none_or(|t| t.impressions == 0.0) as usize;
                }
                if !x.top.is_empty() {
                    top += 1;
                    clicks += search.pages[p].clicks;
                    if x.low {
                        println!("LIVE 有流量但偏低 {domain}{p}：{}", x.top);
                    }
                }
            }
            for i in &q {
                let n = wait_note(i, &g);
                if !n.is_empty() {
                    wait += 1;
                    println!("LIVE 延后 {domain} {}：{n}", i.opp.title);
                }
            }
        }
        println!("LIVE 休整 {rest} 页（没曝光 {quiet}），有流量 {top} 页占点击 {clicks}/{all}，延后 {wait} 条");
    }
}
