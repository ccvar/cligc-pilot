//! 站点数据：GA4 / Search Console / Bing 的拉取、本地缓存与看板汇总。
//! 缓存放在 `<站点数据>/cache/`（JSON，不进代码仓库）。模型通过随附的 site-data.js 只读查询这些文件，
//! 拿不到任何数据源凭据。Search Console 有 2–3 天延迟，统一以「最近有数据的那天」为截止日。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::conns::ConnStore;
use crate::google::{self, SearchRow};
use crate::sites::{Site, SiteStore};

/// 两次自动拉取的最小间隔（打开看板 / 运营任务开始前会按需拉）。
pub const STALE_SECS: u64 = 6 * 3600;

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct SourceMeta {
    pub fetched_at: u64,
    /// 数据覆盖的区间（YYYY-MM-DD）。
    pub start: String,
    pub end: String,
    pub error: String,
    /// 连续失败了几次（成功清零）、最后一次失败的时间
    #[serde(default)]
    pub fails: u32,
    #[serde(default)]
    pub last_try: u64,
}

impl SourceMeta {
    /// 算不算「数据源出错」：偶尔失败一次（超时、限流）下次多半就好了，连着失败才算；自己好不了的马上算。
    pub fn alarming(&self) -> bool {
        !self.error.is_empty() && (self.fails >= 2 || stays_broken(&self.error))
    }
    /// 失败过一次、还没确认：隔半小时再拉一次
    fn retry_due(&self, now: u64) -> bool {
        !self.error.is_empty() && !stays_broken(&self.error) && self.fails < 2 && now.saturating_sub(self.last_try) >= 1800
    }
}

/// 不会自己好的错误：没权限、连接被删、凭据失效，要人处理
fn stays_broken(e: &str) -> bool {
    no_access(e) || ["sufficient permission", "not have permission", "permission_denied", "连接已被删除", "拒绝了凭据", "重新登录", "不是 Google"].iter().any(|p| e.contains(p))
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct DataFailure {
    ts: u64,
    source: String,
    error: String,
}

/// 这次拉取的结果。失败时留着旧数据的区间，把错误记进 data_errors.json（最近 30 条）：成功后 error 就清空了，之后还能查到原因。
fn settle(dir: &Path, source: &str, old: &SourceMeta, res: Result<(String, String), String>) -> SourceMeta {
    match res {
        Ok((start, end)) => SourceMeta { fetched_at: now(), start, end, ..Default::default() },
        Err(error) => {
            let mut log: Vec<DataFailure> = read_json(dir, "data_errors.json");
            log.insert(0, DataFailure { ts: now(), source: source.into(), error: error.clone() });
            log.truncate(30);
            let _ = write_json(dir, "data_errors.json", &log);
            SourceMeta { error, fails: old.fails + 1, last_try: now(), ..old.clone() }
        }
    }
}

/// 这个站有没有失败过一次、到时间再确认的数据源
pub fn retry_due(meta: &CacheMeta, now: u64) -> bool {
    [&meta.ga4, &meta.gsc, &meta.bing].iter().any(|m| m.retry_due(now))
}

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct CacheMeta {
    #[serde(default)]
    pub ga4: SourceMeta,
    #[serde(default)]
    pub gsc: SourceMeta,
    #[serde(default)]
    pub bing: SourceMeta,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct Row {
    /// 查询词 / 页面网址 / 日期 / 来源…
    pub key: String,
    /// 第二维（查询词×页面时的页面）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key2: String,
    pub clicks: f64,
    pub impressions: f64,
    pub ctr: f64,
    pub position: f64,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct GaRow {
    pub key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key2: String,
    pub sessions: f64,
    pub users: f64,
    pub views: f64,
    pub engaged: f64,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct EventRow {
    pub event: String,
    /// 拆分维度名（空＝不拆分）与取值。
    #[serde(default)]
    pub dim: String,
    #[serde(default)]
    pub value: String,
    pub count: f64,
    pub users: f64,
}

pub fn cache_dir(site_dir: &Path) -> PathBuf {
    site_dir.join("cache")
}

fn write_json<T: Serialize>(dir: &Path, name: &str, v: &T) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let raw = serde_json::to_vec(v).map_err(|e| e.to_string())?;
    let p = dir.join(name);
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, raw).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

pub fn read_json<T: for<'de> Deserialize<'de> + Default>(dir: &Path, name: &str) -> T {
    std::fs::read(dir.join(name))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn load_meta(site_dir: &Path) -> CacheMeta {
    read_json(&cache_dir(site_dir), "meta.json")
}

fn day(offset_days: i64) -> String {
    (chrono::Utc::now().date_naive() - chrono::Duration::days(offset_days))
        .format("%Y-%m-%d")
        .to_string()
}

fn now() -> u64 {
    crate::now_secs()
}

fn search_rows(rows: Vec<SearchRow>) -> Vec<Row> {
    rows.into_iter()
        .map(|r| Row {
            key: r.keys.first().cloned().unwrap_or_default(),
            key2: r.keys.get(1).cloned().unwrap_or_default(),
            clicks: r.clicks,
            impressions: r.impressions,
            ctr: r.ctr,
            position: r.position,
        })
        .collect()
}

/// 连接里存的 Google 凭据。
fn google_cred(conns: &ConnStore, conn_id: &str) -> Result<(String, google::Credential), String> {
    let c = conns.get(conn_id).map_err(|_| "站点的 Google 连接已被删除".to_string())?;
    if c.kind != "google" {
        return Err("数据源连接不是 Google".into());
    }
    let raw = crate::keychain::get_key(&c.id)?;
    Ok((c.id.clone(), google::parse_credential(&c.key_kind, &raw)?))
}

pub async fn google_token(conns: &ConnStore, conn_id: &str, scopes: &[&str]) -> Result<String, String> {
    let (id, cred) = google_cred(conns, conn_id)?;
    google::access_token(&id, &cred, scopes).await
}

/// 算「AI 带来的访问」的来源（GA4 的 sessionSource，部分匹配、不分大小写）
pub const AI_SOURCES: &str = "chatgpt|openai|perplexity|gemini\\.google|bard\\.google|copilot|claude\\.ai|deepseek|kimi|moonshot|doubao|yuanbao|tongyi|qianwen|metaso|you\\.com|phind|poe\\.com|meta\\.ai|grok|mistral|wenxin|yiyan|aisearch\\.sogou";

/// 搜索引擎的域名：GA4 只认一部分引擎，cn.bing.com、搜狗、百度手机版这些会记成「引荐」，实际是搜索
fn is_search_host(h: &str) -> bool {
    const HOSTS: [&str; 17] = ["bing.com", "sogou.com", "so.com", "360.cn", "so.qq.com", "quark.cn", "sm.cn", "duckduckgo.com", "ecosia.org", "qwant.com", "search.brave.com", "kagi.com", "startpage.com", "search.naver.com", "petalsearch.com", "ya.ru", "metacrawler.com"];
    let bare = h.strip_prefix("www.").or_else(|| h.strip_prefix("m.")).unwrap_or(h);
    HOSTS.iter().any(|s| h == *s || h.strip_suffix(s).is_some_and(|p| p.ends_with('.')))
        // 百度、Google、Yandex 还有很多不是搜索的子域名（贴吧、邮箱、Search Console），只认搜索首页
        || bare == "baidu.com" || bare.starts_with("google.") || bare.starts_with("yandex.")
        || h.starts_with("search.yahoo.") || h.contains(".search.yahoo.")
}

/// 一条来源（GA4 的 sessionSourceMedium，如「google / organic」）算哪个渠道：direct / search / ai / referral / other
pub fn channel_of(source_medium: &str) -> &'static str {
    let s = source_medium.to_lowercase();
    let (src, medium) = s.split_once(" / ").unwrap_or((&s, ""));
    if AI_SOURCES.split('|').any(|p| src.contains(&p.replace('\\', ""))) {
        "ai"
    } else if src == "(direct)" {
        "direct"
    } else if medium == "organic" || (medium == "referral" && is_search_host(src)) {
        "search"
    } else if medium == "referral" {
        "referral"
    } else {
        "other"
    }
}

/// 自然搜索里是哪家搜索引擎（显示名）；不是自然搜索的返回 None。没列到的引擎原样用来源名
pub fn engine_of(source_medium: &str) -> Option<String> {
    if channel_of(source_medium) != "search" {
        return None;
    }
    // 顺序有讲究：so.qq.com 要先于 so.com
    const NAMES: [(&str, &str); 22] = [
        ("google", "Google"), ("bing", "Bing"), ("sogou", "搜狗"), ("so.qq.com", "QQ 搜索"), ("yahoo", "雅虎"), ("baidu", "百度"), ("duckduckgo", "DuckDuckGo"), ("yandex", "Yandex"), ("ya.ru", "Yandex"),
        ("360", "360 搜索"), ("so.com", "360 搜索"), ("quark", "夸克"), ("sm.cn", "夸克"), ("ecosia", "Ecosia"), ("qwant", "Qwant"), ("brave", "Brave"), ("kagi", "Kagi"), ("startpage", "Startpage"),
        ("naver", "Naver"), ("petalsearch", "Petal"), ("coccoc", "Cốc Cốc"), ("seznam", "Seznam"),
    ];
    let s = source_medium.to_lowercase();
    let src = s.split(" / ").next().unwrap_or_default();
    Some(NAMES.iter().find(|(k, _)| src.contains(k)).map_or_else(|| src.to_string(), |(_, n)| n.to_string()))
}

/// 各搜索引擎带来的会话，多的在前
pub fn engine_totals(rows: impl Iterator<Item = (String, f64)>) -> Vec<(String, f64)> {
    let mut m: std::collections::HashMap<String, f64> = Default::default();
    for (k, v) in rows {
        *m.entry(k).or_default() += v;
    }
    let mut out: Vec<_> = m.into_iter().filter(|x| x.1 > 0.0).collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

/// 近 28 天各搜索引擎带来的会话（按来源合计算）
fn engines_28d(cache: &Path) -> Vec<(String, f64)> {
    engine_totals(read_json::<Vec<GaRow>>(cache, "ga4_sources.json").into_iter().filter_map(|r| engine_of(&r.key).map(|e| (e, r.sessions))))
}

/// 按天 × 来源的明细合成按天 × 搜索引擎（只留自然搜索）
fn by_engine(rows: &[GaRow]) -> Vec<GaRow> {
    let mut m: std::collections::BTreeMap<(String, String), f64> = Default::default();
    for r in rows {
        if let Some(e) = engine_of(&r.key2) {
            *m.entry((r.key.clone(), e)).or_default() += r.sessions;
        }
    }
    m.into_iter().map(|((key, key2), sessions)| GaRow { key, key2, sessions, ..Default::default() }).collect()
}

/// 按天 × 来源的明细合成按天 × 渠道（明细行太多，不留）
fn by_channel(rows: Vec<GaRow>) -> Vec<GaRow> {
    let mut m: std::collections::BTreeMap<(String, &'static str), GaRow> = Default::default();
    for r in rows {
        let ch = channel_of(&r.key2);
        let e = m.entry((r.key.clone(), ch)).or_insert_with(|| GaRow { key: r.key.clone(), key2: ch.into(), ..Default::default() });
        e.sessions += r.sessions;
        e.users += r.users;
        e.views += r.views;
        e.engaged += r.engaged;
    }
    m.into_values().collect()
}

/// GA4：近 190 天按天（全部站点列表要算近 90 天和前 90 天，再留几天给出数晚的）、近 28 天（和前 28 天）按页面、来源、事件。
async fn fetch_ga4(token: &str, property: &str, dir: &Path) -> Result<(String, String), String> {
    let (start90, end) = (day(90), day(1));
    let start190 = day(190);
    let (start28, prev_start, prev_end) = (day(28), day(56), day(29));
    let gm = ["sessions", "totalUsers", "screenPageViews", "engagedSessions"];
    let to_ga = |rows: Vec<(Vec<String>, Vec<f64>)>| -> Vec<GaRow> {
        rows.into_iter()
            .map(|(d, m)| GaRow {
                key: d.first().cloned().unwrap_or_default(),
                key2: d.get(1).cloned().unwrap_or_default(),
                sessions: m.first().copied().unwrap_or(0.0),
                users: m.get(1).copied().unwrap_or(0.0),
                views: m.get(2).copied().unwrap_or(0.0),
                engaged: m.get(3).copied().unwrap_or(0.0),
            })
            .collect()
    };
    let mut daily = to_ga(google::ga4_report(token, property, &start190, &end, &["date"], &gm, 400, None).await?);
    for r in daily.iter_mut() {
        // GA4 的 date 是 YYYYMMDD
        if r.key.len() == 8 {
            r.key = format!("{}-{}-{}", &r.key[..4], &r.key[4..6], &r.key[6..]);
        }
    }
    write_json(dir, "ga4_daily.json", &daily)?;
    let pages = to_ga(google::ga4_report(token, property, &start28, &end, &["pagePath"], &["screenPageViews", "totalUsers", "sessions", "engagedSessions"], 1000, None).await?)
        .into_iter()
        .map(|r| GaRow { views: r.sessions, sessions: r.views, ..r })
        .collect::<Vec<_>>();
    write_json(dir, "ga4_pages.json", &pages)?;
    let prev = to_ga(google::ga4_report(token, property, &prev_start, &prev_end, &["pagePath"], &["screenPageViews", "totalUsers", "sessions", "engagedSessions"], 1000, None).await?)
        .into_iter()
        .map(|r| GaRow { views: r.sessions, sessions: r.views, ..r })
        .collect::<Vec<_>>();
    write_json(dir, "ga4_pages_prev.json", &prev)?;
    let sources = to_ga(google::ga4_report(token, property, &start28, &end, &["sessionSourceMedium"], &gm, 50, None).await?);
    write_json(dir, "ga4_sources.json", &sources)?;
    // AI 搜索 / 聊天带来的访问（ChatGPT、Perplexity、Gemini…）：按天、按来源，近 90 天。拉不到不影响别的
    let ai_filter = json!({ "filter": { "fieldName": "sessionSource", "stringFilter": { "matchType": "PARTIAL_REGEXP", "value": AI_SOURCES, "caseSensitive": false } } });
    if let Ok(rows) = google::ga4_report(token, property, &start90, &end, &["date", "sessionSource"], &["sessions", "totalUsers", "screenPageViews", "engagedSessions"], 2000, Some(ai_filter)).await {
        let mut ai = to_ga(rows);
        for r in ai.iter_mut() {
            if r.key.len() == 8 {
                r.key = format!("{}-{}-{}", &r.key[..4], &r.key[4..6], &r.key[6..]);
            }
        }
        write_json(dir, "ga4_ai.json", &ai)?;
    }
    // 流量渠道：按天、按来源拉近 90 天，合成按天 × 渠道。拉不到不影响别的
    if let Ok(rows) = google::ga4_report(token, property, &day(95), &end, &["date", "sessionSourceMedium"], &gm, 100_000, None).await {
        let mut rows = to_ga(rows);
        for r in rows.iter_mut() {
            if r.key.len() == 8 {
                r.key = format!("{}-{}-{}", &r.key[..4], &r.key[4..6], &r.key[6..]);
            }
        }
        write_json(dir, "ga4_engines.json", &by_engine(&rows))?;
        write_json(dir, "ga4_channels.json", &by_channel(rows))?;
    }
    // 事件：先按事件名，再按注册过的事件级自定义维度拆分（如 exchange / placement）。
    let standard = ["page_view", "session_start", "first_visit", "user_engagement", "scroll"];
    let mut events: Vec<EventRow> = google::ga4_report(token, property, &start28, &end, &["eventName"], &["eventCount", "totalUsers"], 100, None)
        .await?
        .into_iter()
        .map(|(d, m)| EventRow {
            event: d.first().cloned().unwrap_or_default(),
            dim: String::new(),
            value: String::new(),
            count: m.first().copied().unwrap_or(0.0),
            users: m.get(1).copied().unwrap_or(0.0),
        })
        .collect();
    let custom: Vec<&str> = events.iter().map(|e| e.event.as_str()).filter(|e| !standard.contains(e)).collect();
    if !custom.is_empty() {
        let filter = json!({ "notExpression": { "filter": { "fieldName": "eventName", "inListFilter": { "values": standard } } } });
        if let Ok(dims) = google::ga4_event_dimensions(token, property).await {
            for d in dims.iter().take(4) {
                let name = format!("customEvent:{d}");
                if let Ok(rows) = google::ga4_report(token, property, &start28, &end, &["eventName", &name], &["eventCount", "totalUsers"], 200, Some(filter.clone())).await {
                    events.extend(rows.into_iter().filter(|(dv, _)| dv.get(1).is_some_and(|v| !v.is_empty() && v != "(not set)")).map(|(dv, m)| EventRow {
                        event: dv[0].clone(),
                        dim: d.clone(),
                        value: dv[1].clone(),
                        count: m.first().copied().unwrap_or(0.0),
                        users: m.get(1).copied().unwrap_or(0.0),
                    }));
                }
            }
        }
    }
    write_json(dir, "ga4_events.json", &events)?;
    Ok((start90, end))
}

/// Search Console：近 190 天按天（全部站点列表要算近 90 天和前 90 天，再留几天给出数晚的）；近 28 天与前 28 天的查询词、页面；查询词×页面；sitemap。
async fn fetch_gsc(token: &str, site: &str, dir: &Path) -> Result<(String, String), String> {
    let daily = search_rows(google::gsc_query(token, site, &day(190), &day(1), &["date"], 1000).await?);
    // 以最近一天有数据的日期为截止日。查询用的是 dataState=all，最近两天的数据还不完整：往前退两天，
    // 不然「近 28 天」末尾少算、「前 28 天」是完整的，页面会系统性地被判成下滑
    let end = daily.iter().map(|r| r.key.clone()).max().unwrap_or_else(|| day(3));
    let end_d = chrono::NaiveDate::parse_from_str(&end, "%Y-%m-%d").unwrap_or_else(|_| chrono::Utc::now().date_naive()) - chrono::Duration::days(2);
    let fmt = |d: chrono::NaiveDate| d.format("%Y-%m-%d").to_string();
    let start = fmt(end_d - chrono::Duration::days(27));
    let prev_end = fmt(end_d - chrono::Duration::days(28));
    let prev_start = fmt(end_d - chrono::Duration::days(55));
    write_json(dir, "gsc_daily.json", &daily)?;
    write_json(dir, "gsc_queries.json", &search_rows(google::gsc_query(token, site, &start, &end, &["query"], 5000).await?))?;
    write_json(dir, "gsc_queries_prev.json", &search_rows(google::gsc_query(token, site, &prev_start, &prev_end, &["query"], 5000).await?))?;
    write_json(dir, "gsc_pages.json", &search_rows(google::gsc_query(token, site, &start, &end, &["page"], 5000).await?))?;
    write_json(dir, "gsc_pages_prev.json", &search_rows(google::gsc_query(token, site, &prev_start, &prev_end, &["page"], 5000).await?))?;
    write_json(dir, "gsc_query_page.json", &search_rows(google::gsc_query(token, site, &start, &end, &["query", "page"], 5000).await?))?;
    if let Ok(sm) = google::gsc_sitemaps(token, site).await {
        write_json(dir, "gsc_sitemaps.json", &sm)?;
    }
    Ok((start, end))
}

/// Bing 的统计是按周给的行，按「最近 28 天」聚合（排名按展现量加权）。
fn aggregate_bing(rows: &[crate::bing::BingRow], from: &str) -> Vec<Row> {
    let mut m: HashMap<String, (f64, f64, f64)> = HashMap::new();
    for r in rows.iter().filter(|r| r.day.as_str() >= from && !r.key.is_empty()) {
        let e = m.entry(r.key.clone()).or_default();
        e.0 += r.clicks;
        e.1 += r.impressions;
        e.2 += r.position * r.impressions;
    }
    let mut out: Vec<Row> = m
        .into_iter()
        .map(|(key, (c, i, p))| Row {
            key,
            key2: String::new(),
            clicks: c,
            impressions: i,
            ctr: if i > 0.0 { c / i } else { 0.0 },
            position: if i > 0.0 { p / i } else { 0.0 },
        })
        .collect();
    out.sort_by(|a, b| b.impressions.total_cmp(&a.impressions));
    out
}

async fn fetch_bing(key: &str, site: &str, dir: &Path) -> Result<(String, String), String> {
    let traffic = crate::bing::traffic_stats(key, site).await?;
    let latest = traffic.iter().map(|r| r.day.clone()).max().unwrap_or_else(|| day(1));
    let latest_d = chrono::NaiveDate::parse_from_str(&latest, "%Y-%m-%d").unwrap_or_else(|_| chrono::Utc::now().date_naive());
    let from = (latest_d - chrono::Duration::days(27)).format("%Y-%m-%d").to_string();
    let daily: Vec<Row> = traffic
        .iter()
        .map(|r| Row { key: r.day.clone(), key2: String::new(), clicks: r.clicks, impressions: r.impressions, ctr: if r.impressions > 0.0 { r.clicks / r.impressions } else { 0.0 }, position: 0.0 })
        .collect();
    write_json(dir, "bing_daily.json", &daily)?;
    let q = crate::bing::query_stats(key, site).await?;
    write_json(dir, "bing_queries.json", &aggregate_bing(&q, &from))?;
    let p = crate::bing::page_stats(key, site).await?;
    write_json(dir, "bing_pages.json", &aggregate_bing(&p, &from))?;
    if let Ok(issues) = crate::bing::crawl_issues(key, site).await {
        write_json(dir, "bing_crawl.json", &issues)?;
    }
    if let Ok(n) = crate::bing::index_count(key, site).await {
        write_json(dir, "bing_index.json", &serde_json::json!({ "in_index": n }))?;
    }
    Ok((from, latest))
}

/// 这一类机会依赖的数据源这次拉成功了没有（没拉成功的，不凭旧数据判断问题好没好）
pub fn source_ok(kind: &str, meta: &CacheMeta) -> bool {
    let ok = |m: &SourceMeta| m.fetched_at > 0 && m.error.is_empty();
    match kind {
        "sitemap_error" | "low_ctr" | "striking" | "declining" | "content_gap" | "cannibal" | "stale" | "stale_year" => ok(&meta.gsc),
        "crawl_issue" => ok(&meta.bing),
        "low_rpm" => ok(&meta.ga4),
        _ => true,
    }
}

/// 现在还成立的机会：自动算出来的 + 速度、体检报告里还有问题的（手动交给 AI 的不受「低于 50 分 / 问题够多」的门槛限制）
pub fn live_opportunities(opps: &[crate::site_ops::Opportunity], site_dir: &Path) -> Vec<crate::site_ops::Opportunity> {
    let mut live = opps.to_vec();
    for key in crate::speed::live_keys(site_dir).into_iter().chain(crate::page_audit::tasks(site_dir).into_iter().map(|o| o.key)) {
        live.push(crate::site_ops::Opportunity { key, ..Default::default() });
    }
    live
}

/// 正在拉数据和排队等着拉的站点、批量健康检查在不在跑（全部站点列表上显示「同步中」，变了发 site-data-sync 事件）。
#[derive(Serialize, Clone, Default, Debug)]
pub struct SyncState {
    pub running: Vec<String>,
    pub queued: Vec<String>,
    pub health: bool,
}

static SYNC: std::sync::Mutex<SyncState> = std::sync::Mutex::new(SyncState { running: Vec::new(), queued: Vec::new(), health: false });

pub fn sync_state() -> SyncState {
    SYNC.lock().map(|s| s.clone()).unwrap_or_default()
}

fn update_sync(f: impl FnOnce(&mut SyncState)) {
    let snap = match SYNC.lock() {
        Ok(mut s) => {
            f(&mut s);
            s.clone()
        }
        Err(_) => return,
    };
    if let Some(app) = crate::APP.get() {
        use tauri::Emitter;
        let _ = app.emit("site-data-sync", snap);
    }
}

/// 批量同步开始前把要拉的站点都标成「排队中」
pub fn mark_queued(ids: &[String]) {
    update_sync(|s| {
        for id in ids {
            if !s.queued.contains(id) && !s.running.contains(id) {
                s.queued.push(id.clone());
            }
        }
    });
}

/// 排了队但最后没拉（站点被删了之类）
pub fn unqueue(id: &str) {
    update_sync(|s| s.queued.retain(|x| x != id));
}

pub fn set_health_running(on: bool) {
    update_sync(|s| s.health = on);
}

/// 拉数据期间站点算「同步中」，拉完（包括出错、中途返回）自动去掉
struct Syncing(String);
impl Syncing {
    fn start(id: &str) -> Self {
        update_sync(|s| {
            s.queued.retain(|x| x != id);
            s.running.push(id.to_string());
        });
        Syncing(id.to_string())
    }
}
impl Drop for Syncing {
    fn drop(&mut self) {
        let id = self.0.clone();
        update_sync(|s| {
            if let Some(i) = s.running.iter().position(|x| *x == id) {
                s.running.remove(i);
            }
        });
    }
}

async fn ga4_via(conns: &ConnStore, conn: &str, property: &str, dir: &Path) -> Result<(String, String), String> {
    let token = google_token(conns, conn, &google::read_scopes()).await?;
    fetch_ga4(&token, property, dir).await
}

async fn gsc_via(conns: &ConnStore, conn: &str, url: &str, dir: &Path) -> Result<(String, String), String> {
    let token = google_token(conns, conn, &google::read_scopes()).await?;
    fetch_gsc(&token, url, dir).await
}

/// Google 说这个账号没有这个资源的权限（`google::api` 的 403）：绑定可能已经过期，值得按域名重新找。
fn no_access(e: &str) -> bool {
    e.starts_with("没有权限")
}

/// 所有 Google 账号，站点现在用的排最前。
fn google_conns(conns: &ConnStore, first: &str) -> Vec<crate::conns::Connection> {
    let mut list: Vec<_> = conns.list().into_iter().filter(|c| c.kind == "google").collect();
    list.sort_by_key(|c| c.id != first);
    list
}

/// 按域名挑 Search Console 资源，跳过刚报没权限的那个。
fn pick_gsc(sites: &[google::GscSite], domain: &str, skip: Option<&str>) -> Option<String> {
    let rest: Vec<google::GscSite> = sites.iter().filter(|s| Some(s.url.as_str()) != skip).cloned().collect();
    google::match_gsc_site(&rest, domain).map(|g| g.url.clone())
}

/// 绑定的资源没权限了（换了账号验证、改成了网域资源、账号被移除…）：到所有 Google 账号里按域名重新找。
async fn find_gsc_binding(conns: &ConnStore, domain: &str, cur_conn: &str, cur_url: &str) -> Option<(String, String)> {
    if domain.is_empty() {
        return None;
    }
    for c in google_conns(conns, cur_conn) {
        let Ok(token) = google_token(conns, &c.id, &google::read_scopes()).await else { continue };
        let Ok(sites) = google::list_gsc_sites(&token).await else { continue };
        if let Some(url) = pick_gsc(&sites, domain, (c.id == cur_conn).then_some(cur_url)) {
            return Some((c.id, url));
        }
    }
    None
}

/// 同上，GA4：按媒体资源里网页数据流的网址匹配域名，名字里带域名的媒体资源先查。
async fn find_ga4_binding(conns: &ConnStore, domain: &str, cur_conn: &str, cur_prop: &str) -> Option<(String, String, String)> {
    if domain.is_empty() {
        return None;
    }
    let label = domain.trim_start_matches("www.").split('.').next().unwrap_or_default().to_lowercase();
    for c in google_conns(conns, cur_conn) {
        let Ok(token) = google_token(conns, &c.id, &google::read_scopes()).await else { continue };
        let Ok(mut props) = google::list_ga4_properties(&token).await else { continue };
        props.sort_by_key(|p| !p.name.to_lowercase().contains(&label));
        for p in props {
            if c.id == cur_conn && p.property == cur_prop {
                continue;
            }
            let hosts = google::ga4_stream_hosts(&token, &p.property).await.unwrap_or_default();
            if hosts.iter().any(|h| google::same_host(h, domain)) {
                return Some((c.id, p.property, p.name));
            }
        }
    }
    None
}

/// 拉取站点配置的全部数据源（各自独立，一个失败不影响其它）。`force=false` 时跳过 6 小时内拉过的源。
pub async fn refresh(site: &Site, conns: &ConnStore, store: &SiteStore, site_dir: &Path, force: bool) -> CacheMeta {
    let dir = cache_dir(site_dir);
    let mut meta = load_meta(site_dir);
    let due = |m: &SourceMeta| force || !m.error.is_empty() || now().saturating_sub(m.fetched_at) > STALE_SECS;
    let d = &site.data;
    // 真要联网拉才算「同步中」（缓存还新的话一闪而过，不显示）
    let any_due = (!d.ga4_property.is_empty() && due(&meta.ga4)) || (!d.gsc_site.is_empty() && due(&meta.gsc)) || (!d.bing_site.is_empty() && due(&meta.bing));
    let _syncing = any_due.then(|| Syncing::start(&site.id));
    if !any_due {
        unqueue(&site.id);
    }
    // GA4 和 Search Console 各用各的连接（可能是两个 Google 账号）；同一条连接时令牌有缓存，不会重复换取。
    if !d.google_conn_id.is_empty() && !d.ga4_property.is_empty() && due(&meta.ga4) {
        let mut res = ga4_via(conns, &d.google_conn_id, &d.ga4_property, &dir).await;
        if res.as_ref().is_err_and(|e| no_access(e)) {
            if let Some((cid, prop, name)) = find_ga4_binding(conns, &site.domain, &d.google_conn_id, &d.ga4_property).await {
                res = ga4_via(conns, &cid, &prop, &dir).await;
                if res.is_ok() {
                    let _ = store.update(&site.id, now(), |x| {
                        // 换 GA4 账号时，原来跟着旧账号的 Search Console 改记成它自己的账号
                        if x.data.gsc_conn_id.is_empty() && !x.data.gsc_site.is_empty() && x.data.google_conn_id != cid {
                            x.data.gsc_conn_id = x.data.google_conn_id.clone();
                        }
                        x.data.google_conn_id = cid;
                        x.data.ga4_property = prop;
                        x.data.ga4_property_name = name;
                        Ok(())
                    });
                }
            }
        }
        meta.ga4 = settle(&dir, "GA4", &meta.ga4, res);
    }
    if !d.gsc_conn().is_empty() && !d.gsc_site.is_empty() && due(&meta.gsc) {
        let mut res = gsc_via(conns, d.gsc_conn(), &d.gsc_site, &dir).await;
        if res.as_ref().is_err_and(|e| no_access(e)) {
            if let Some((cid, url)) = find_gsc_binding(conns, &site.domain, d.gsc_conn(), &d.gsc_site).await {
                res = gsc_via(conns, &cid, &url, &dir).await;
                if res.is_ok() {
                    let _ = store.update(&site.id, now(), |x| {
                        if x.data.google_conn_id.is_empty() { x.data.google_conn_id = cid.clone(); }
                        x.data.gsc_conn_id = if x.data.google_conn_id == cid { String::new() } else { cid };
                        x.data.gsc_site = url;
                        Ok(())
                    });
                }
            }
        }
        meta.gsc = settle(&dir, "Search Console", &meta.gsc, res);
    }
    if !d.bing_conn_id.is_empty() && !d.bing_site.is_empty() && due(&meta.bing) {
        let res = match conns.get(&d.bing_conn_id).and_then(|c| crate::keychain::get_key(&c.id)) {
            Ok(key) => fetch_bing(&key, &d.bing_site, &dir).await,
            Err(_) => Err("站点的 Bing 连接已被删除".to_string()),
        };
        meta.bing = settle(&dir, "Bing", &meta.bing, res);
    }
    let _ = write_json(&dir, "meta.json", &meta);
    // 机会列表跟着数据一起重算，模型的查询工具和看板读的是同一份。
    let opps = ranked_opportunities(site, site_dir).await;
    let _ = write_json(&dir, "opportunities.json", &opps);
    // 已经好了的问题（sitemap 不报错了、页面不慢了、点击率回来了…）还排在待处理里：自动关掉；这次没拉成功的数据源不算数
    let _ = crate::site_ops::close_resolved(site_dir, &live_opportunities(&opps, site_dir), now(), |kind| source_ok(kind, &meta));
    let _ = write_json(&dir, "summary.json", &compute_summary(site_dir));
    meta
}

/// 按规则算出机会，接上了判断模型（Jev）就再按「和站点定位的相关度」调整排序（打过的有缓存，不重复问）。
/// 只调顺序、标出相关度，不改变交不交给 AI——那是托管方案的规则（skip_offtopic），见 site_runner::scan。
pub async fn ranked_opportunities(site: &Site, site_dir: &Path) -> Vec<crate::site_ops::Opportunity> {
    let mut opps = crate::site_ops::opportunities(site, site_dir);
    if let Some(jev) = crate::typesafe::client() {
        crate::jev_checks::rank_opportunities(&jev, site, site_dir, &mut opps).await;
    }
    opps
}

/// 全部站点总览用的一行摘要（每次拉数据后写一份小文件，站点再多也只读小文件）。
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Summary {
    pub gsc_clicks: f64,
    pub gsc_clicks_prev: f64,
    pub gsc_impressions: f64,
    pub gsc_position: f64,
    pub ga4_views: f64,
    pub ga4_views_prev: f64,
    pub bing_clicks: f64,
    pub opportunities: usize,
    pub data_end: String,
    pub fetched_at: u64,
    pub errors: Vec<String>,
    /// 摘要格式版本：旧版缓存（没有下面这些字段）读到时重算一次
    #[serde(default)]
    pub v: u32,
    /// GA4 近 28 天用户（按天加总）和前 28 天
    #[serde(default)]
    pub users: f64,
    #[serde(default)]
    pub users_prev: f64,
    /// 近 28 天每天的会话数（趋势小图用，旧的在前）
    #[serde(default)]
    pub sessions_trend: Vec<f64>,
    /// Google 近 28 天和前 28 天的点击，各去掉点击最多的两天：判断「流量下滑」用，一两天的突发流量不算基数
    #[serde(default)]
    pub clicks_steady: f64,
    #[serde(default)]
    pub clicks_steady_prev: f64,
    /// 搜索：Google + Bing 近 28 天点击、前 28 天点击、展示
    #[serde(default)]
    pub search_clicks: f64,
    #[serde(default)]
    pub search_clicks_prev: f64,
    #[serde(default)]
    pub search_impressions: f64,
    /// Google 近 28 天有展示的页面数（Search Console 的站点地图接口不再给收录数，用它近似「已编入」）
    #[serde(default)]
    pub google_pages: usize,
    /// 站点地图里提交的网址数（不算站点地图索引文件本身）
    #[serde(default)]
    pub sitemap_urls: f64,
    /// Bing 索引里的网址数（GetCrawlStats 最新一天的 InIndex）
    #[serde(default)]
    pub bing_indexed: f64,
    /// AI 搜索 / 聊天带来的会话：近 28 天、前 28 天
    #[serde(default)]
    pub ai_sessions: f64,
    #[serde(default)]
    pub ai_sessions_prev: f64,
    /// 近 7 / 14 / 28 / 90 天（和前一段同样长的时间比）：全部站点列表可以切换统计时间段
    #[serde(default)]
    pub wins: std::collections::BTreeMap<u32, Win>,
    /// 各数据源按天数据的最新一天（YYYY-MM-DD；近 N 天就从这天往前算）
    #[serde(default)]
    pub ga4_end: String,
    #[serde(default)]
    pub gsc_end: String,
    #[serde(default)]
    pub bing_end: String,
    /// Search Console 有几天的数据（新验证的站要等几天才有）
    #[serde(default)]
    pub gsc_days: usize,
}

/// 一个时间段的用户、搜索点击、展示、每天会话（和前一段同样长的时间比；按天数据不够覆盖前一段时前一段记 0，界面上就不显示涨跌）
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Win {
    pub users: f64,
    pub users_prev: f64,
    pub clicks: f64,
    pub clicks_prev: f64,
    /// 算涨跌用的本段点击：只算前一段也有数据的来源（Bing 只给一个多月的按天数据，比 28 / 90 天时只拿 Google 比）
    #[serde(default)]
    pub clicks_base: f64,
    pub impressions: f64,
    /// 其中 Google 的点击、展示（剩下的是 Bing）
    #[serde(default)]
    pub google_clicks: f64,
    #[serde(default)]
    pub google_impressions: f64,
    /// 从 AI（ChatGPT、Gemini…）点进来的会话，和按来源的明细（多的在前）
    #[serde(default)]
    pub ai: f64,
    #[serde(default)]
    pub ai_prev: f64,
    #[serde(default)]
    pub ai_sources: Vec<(String, f64)>,
    /// 从各搜索引擎点进来的会话（GA4），和按引擎的明细（多的在前）。None＝没有 GA4 数据，或升级后还没同步过
    #[serde(default)]
    pub search_visits: Option<f64>,
    #[serde(default)]
    pub search_visits_prev: f64,
    #[serde(default)]
    pub engines: Vec<(String, f64)>,
    #[serde(default)]
    pub trend: Vec<f64>,
}

/// 全部站点列表能选的统计时间段（天）
pub const WIN_DAYS: [u32; 4] = [7, 14, 28, 90];

pub const SUMMARY_V: u32 = 11;

/// 按天数据够不够覆盖「前一段」：最早一天要早于最新一天往前 2×days−1 天
fn covers<T>(rows: &[T], date: impl Fn(&T) -> &str, days: i64) -> bool {
    let ds: Vec<_> = rows.iter().filter_map(|r| chrono::NaiveDate::parse_from_str(date(r), "%Y-%m-%d").ok()).collect();
    match (ds.iter().min(), ds.iter().max()) {
        (Some(a), Some(b)) => (*b - *a).num_days() >= days * 2 - 1,
        _ => false,
    }
}

/// 按日期的行里，以最新一天为终点的近 days 天和再往前 days 天的合计
fn windows<T>(rows: &[T], date: impl Fn(&T) -> &str, val: impl Fn(&T) -> f64, days: i64) -> (f64, f64, Vec<(String, f64)>) {
    let Some(end) = rows.iter().map(|r| date(r)).max().and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()) else { return (0.0, 0.0, Vec::new()) };
    let (mut cur, mut prev, mut series) = (0.0, 0.0, Vec::new());
    for r in rows {
        let Ok(d) = chrono::NaiveDate::parse_from_str(date(r), "%Y-%m-%d") else { continue };
        let ago = (end - d).num_days();
        if (0..days).contains(&ago) {
            cur += val(r);
            series.push((date(r).to_string(), val(r)));
        } else if (days..days * 2).contains(&ago) {
            prev += val(r);
        }
    }
    series.sort_by(|a, b| a.0.cmp(&b.0));
    (cur, prev, series)
}

pub fn compute_summary(site_dir: &Path) -> Summary {
    let dir = cache_dir(site_dir);
    let meta = load_meta(site_dir);
    let gq: Vec<Row> = read_json(&dir, "gsc_queries.json");
    let gqp: Vec<Row> = read_json(&dir, "gsc_queries_prev.json");
    let ga: Vec<GaRow> = read_json(&dir, "ga4_pages.json");
    let gap: Vec<GaRow> = read_json(&dir, "ga4_pages_prev.json");
    let bq: Vec<Row> = read_json(&dir, "bing_queries.json");
    let opps: Vec<crate::site_ops::Opportunity> = read_json(&dir, "opportunities.json");
    let t = totals(&gq);
    let gad: Vec<GaRow> = read_json(&dir, "ga4_daily.json");
    let gsd: Vec<Row> = read_json(&dir, "gsc_daily.json");
    let bsd: Vec<Row> = read_json(&dir, "bing_daily.json");
    let gp: Vec<Row> = read_json(&dir, "gsc_pages.json");
    let sitemaps: Vec<serde_json::Value> = read_json(&dir, "gsc_sitemaps.json");
    let users = windows(&gad, |r| &r.key, |r| r.users, 28);
    let ai_rows: Vec<GaRow> = read_json(&dir, "ga4_ai.json");
    let ai = windows(&ai_rows, |r| &r.key, |r| r.sessions, 28);
    let engine_rows: Option<Vec<GaRow>> = (!gad.is_empty() && dir.join("ga4_engines.json").is_file()).then(|| read_json(&dir, "ga4_engines.json"));
    let sessions = windows(&gad, |r| &r.key, |r| r.sessions, 28);
    let g = windows(&gsd, |r| &r.key, |r| r.clicks, 28);
    let steady = steady_clicks(&gsd);
    let b = windows(&bsd, |r| &r.key, |r| r.clicks, 28);
    let gi = windows(&gsd, |r| &r.key, |r| r.impressions, 28);
    let bi = windows(&bsd, |r| &r.key, |r| r.impressions, 28);
    let errors = [("GA4", &meta.ga4), ("Search Console", &meta.gsc), ("Bing", &meta.bing)]
        .iter()
        .filter(|(_, m)| m.alarming())
        .map(|(l, m)| format!("{l}：{}", m.error))
        .collect();
    Summary {
        gsc_clicks: t.clicks,
        gsc_clicks_prev: totals(&gqp).clicks,
        gsc_impressions: t.impressions,
        gsc_position: t.position,
        ga4_views: ga.iter().map(|r| r.views).sum(),
        ga4_views_prev: gap.iter().map(|r| r.views).sum(),
        bing_clicks: bq.iter().map(|r| r.clicks).sum(),
        opportunities: opps.len(),
        data_end: if meta.gsc.end.is_empty() { meta.ga4.end.clone() } else { meta.gsc.end.clone() },
        fetched_at: meta.gsc.fetched_at.max(meta.ga4.fetched_at).max(meta.bing.fetched_at),
        errors,
        v: SUMMARY_V,
        users: users.0,
        users_prev: users.1,
        sessions_trend: sessions.2.into_iter().map(|(_, v)| v).collect(),
        clicks_steady: steady.0,
        clicks_steady_prev: steady.1,
        search_clicks: g.0 + b.0,
        search_clicks_prev: g.1 + b.1,
        search_impressions: gi.0 + bi.0,
        google_pages: gp.iter().filter(|r| r.impressions > 0.0).count(),
        sitemap_urls: sitemaps
            .iter()
            .filter(|m| !m["isSitemapsIndex"].as_bool().unwrap_or(false))
            .flat_map(|m| m["contents"].as_array().cloned().unwrap_or_default())
            .map(|c| c["submitted"].as_str().and_then(|n| n.parse::<f64>().ok()).or_else(|| c["submitted"].as_f64()).unwrap_or(0.0))
            .sum(),
        bing_indexed: read_json::<serde_json::Value>(&dir, "bing_index.json")["in_index"].as_f64().unwrap_or(0.0),
        ai_sessions: ai.0,
        ai_sessions_prev: ai.1,
        wins: WIN_DAYS
            .iter()
            .map(|&n| {
                let d = n as i64;
                let u = windows(&gad, |r| &r.key, |r| r.users, d);
                let s = windows(&gad, |r| &r.key, |r| r.sessions, d);
                let (g, b) = (windows(&gsd, |r| &r.key, |r| r.clicks, d), windows(&bsd, |r| &r.key, |r| r.clicks, d));
                let (gi, bi) = (windows(&gsd, |r| &r.key, |r| r.impressions, d), windows(&bsd, |r| &r.key, |r| r.impressions, d));
                // 前一段没被按天数据盖住的来源不参与比较（刚改成拉 180 天、Bing 只给一个多月），免得拿半截数据算出假涨跌
                let (gc, bc) = (covers(&gsd, |r| &r.key, d), covers(&bsd, |r| &r.key, d));
                let (base, prev) = (if gc { g.0 } else { 0.0 } + if bc { b.0 } else { 0.0 }, if gc { g.1 } else { 0.0 } + if bc { b.1 } else { 0.0 });
                let (ai, ai_prev, ai_sources) = ai_window(&ai_rows, gad.iter().map(|r| r.key.as_str()).max().unwrap_or_default(), d);
                // 按天明细和 AI 访问一样算；升级后还没同步过的，近 28 天先用来源合计
                let (search_visits, search_prev, engines) = match &engine_rows {
                    Some(rows) => {
                        let (now, prev, by) = ai_window(rows, gad.iter().map(|r| r.key.as_str()).max().unwrap_or_default(), d);
                        (Some(now), prev, by)
                    }
                    None if n == 28 && !gad.is_empty() => {
                        let by = engines_28d(&dir);
                        (Some(by.iter().map(|x| x.1).sum()), 0.0, by)
                    }
                    None => (None, 0.0, Vec::new()),
                };
                let w = Win {
                    search_visits,
                    search_visits_prev: if d * 2 <= 80 && covers(&gad, |r| &r.key, d) { search_prev } else { 0.0 },
                    engines,
                    users: u.0,
                    users_prev: if covers(&gad, |r| &r.key, d) { u.1 } else { 0.0 },
                    clicks: g.0 + b.0,
                    clicks_prev: prev,
                    clicks_base: base,
                    impressions: gi.0 + bi.0,
                    google_clicks: g.0,
                    google_impressions: gi.0,
                    ai,
                    // 明细只拉近 90 天：前一段落在外面、或站点那时还没有数据，就不比
                    ai_prev: if d * 2 <= 80 && covers(&gad, |r| &r.key, d) { ai_prev } else { 0.0 },
                    ai_sources,
                    trend: s.2.into_iter().map(|(_, v)| v).collect(),
                };
                (n, w)
            })
            .collect(),
        ga4_end: gad.iter().map(|r| r.key.clone()).max().unwrap_or_default(),
        gsc_end: gsd.iter().map(|r| r.key.clone()).max().unwrap_or_default(),
        bing_end: bsd.iter().map(|r| r.key.clone()).max().unwrap_or_default(),
        gsc_days: gsd.len(),
    }
}

/// 截到 GA4 最新一天的近 days 天 AI 访问、前一段、按来源的明细。AI 访问不是每天都有，不能拿它自己最近的一天当终点
fn ai_window(rows: &[GaRow], end: &str, days: i64) -> (f64, f64, Vec<(String, f64)>) {
    let parse = |d: &str| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok();
    let Some(end) = parse(end) else { return Default::default() };
    let (mut cur, mut prev, mut by) = (0.0, 0.0, std::collections::BTreeMap::<String, f64>::new());
    for r in rows {
        let Some(ago) = parse(&r.key).map(|d| (end - d).num_days()) else { continue };
        if (0..days).contains(&ago) {
            cur += r.sessions;
            *by.entry(r.key2.clone()).or_default() += r.sessions;
        } else if (days..days * 2).contains(&ago) {
            prev += r.sessions;
        }
    }
    let mut by: Vec<_> = by.into_iter().collect();
    by.sort_by(|a, b| b.1.total_cmp(&a.1));
    (cur, prev, by)
}

/// 近 28 天和前 28 天按天的点击，各去掉最高的两天再加总。按天数据是全部点击，不受隐去的搜索词影响。
fn steady_clicks(daily: &[Row]) -> (f64, f64) {
    let trimmed = |mut days: Vec<f64>| -> f64 {
        days.sort_by(|a, b| b.total_cmp(a));
        days.iter().skip(2).sum()
    };
    let mut keys: Vec<&str> = daily.iter().map(|r| r.key.as_str()).collect();
    keys.sort_unstable();
    let Some(end) = keys.last().and_then(|k| chrono::NaiveDate::parse_from_str(k, "%Y-%m-%d").ok()) else { return (0.0, 0.0) };
    let (mut now, mut prev) = (Vec::new(), Vec::new());
    for r in daily {
        let Ok(d) = chrono::NaiveDate::parse_from_str(&r.key, "%Y-%m-%d") else { continue };
        match (end - d).num_days() {
            0..=27 => now.push(r.clicks),
            28..=55 => prev.push(r.clicks),
            _ => {}
        }
    }
    (trimmed(now), trimmed(prev))
}

/// 读摘要；还没有（旧缓存）就现算一份存下。
pub fn summary(site_dir: &Path) -> Summary {
    let dir = cache_dir(site_dir);
    if dir.join("summary.json").exists() {
        let s: Summary = read_json(&dir, "summary.json");
        // 旧版摘要缺新字段：有数据就按缓存重算一份（不联网）
        if s.v >= SUMMARY_V || !has_any_data(site_dir) {
            return s;
        }
        let s = compute_summary(site_dir);
        let _ = write_json(&dir, "summary.json", &s);
        return s;
    }
    if !has_any_data(site_dir) {
        return Summary::default();
    }
    let s = compute_summary(site_dir);
    let _ = write_json(&dir, "summary.json", &s);
    s
}

pub fn has_any_data(site_dir: &Path) -> bool {
    let m = load_meta(site_dir);
    m.ga4.fetched_at > 0 || m.gsc.fetched_at > 0 || m.bing.fetched_at > 0
}

// ---------------------------------------------------------------------------
// 看板汇总
// ---------------------------------------------------------------------------

#[derive(Serialize, Default, Clone, Debug, PartialEq)]
pub struct Totals {
    pub clicks: f64,
    pub impressions: f64,
    pub ctr: f64,
    pub position: f64,
}

fn totals(rows: &[Row]) -> Totals {
    let c: f64 = rows.iter().map(|r| r.clicks).sum();
    let i: f64 = rows.iter().map(|r| r.impressions).sum();
    let p: f64 = rows.iter().map(|r| r.position * r.impressions).sum();
    Totals { clicks: c, impressions: i, ctr: if i > 0.0 { c / i } else { 0.0 }, position: if i > 0.0 { p / i } else { 0.0 } }
}

#[derive(Serialize, Default)]
pub struct GaTotals {
    pub sessions: f64,
    pub users: f64,
    pub views: f64,
    pub engaged: f64,
}

fn ga_totals(rows: &[GaRow]) -> GaTotals {
    GaTotals {
        sessions: rows.iter().map(|r| r.sessions).sum(),
        users: rows.iter().map(|r| r.users).sum(),
        views: rows.iter().map(|r| r.views).sum(),
        engaged: rows.iter().map(|r| r.engaged).sum(),
    }
}

/// 页面的前后对比（查询词、页面表格里的「变化」列用）。
#[derive(Serialize, Default, Clone)]
pub struct Compared {
    #[serde(flatten)]
    pub row: Row,
    pub prev_clicks: f64,
    pub prev_impressions: f64,
    pub prev_position: f64,
}

fn compare(cur: Vec<Row>, prev: &[Row], limit: usize) -> Vec<Compared> {
    let pm: HashMap<&str, &Row> = prev.iter().map(|r| (r.key.as_str(), r)).collect();
    cur.into_iter()
        .take(limit)
        .map(|r| {
            let p = pm.get(r.key.as_str());
            Compared {
                prev_clicks: p.map(|p| p.clicks).unwrap_or(0.0),
                prev_impressions: p.map(|p| p.impressions).unwrap_or(0.0),
                prev_position: p.map(|p| p.position).unwrap_or(0.0),
                row: r,
            }
        })
        .collect()
}

#[derive(Serialize, Default)]
pub struct Dashboard {
    pub meta: CacheMeta,
    pub gsc_daily: Vec<Row>,
    pub gsc_totals: Totals,
    pub gsc_prev_totals: Totals,
    pub gsc_queries: Vec<Compared>,
    pub gsc_pages: Vec<Compared>,
    pub gsc_sitemaps: Value,
    pub ga4_daily: Vec<GaRow>,
    pub ga4_totals: GaTotals,
    pub ga4_prev_views: f64,
    pub ga4_pages: Vec<GaRow>,
    pub ga4_sources: Vec<GaRow>,
    pub ga4_events: Vec<EventRow>,
    pub bing_daily: Vec<Row>,
    pub bing_totals: Totals,
    pub bing_queries: Vec<Row>,
    pub bing_pages: Vec<Row>,
    pub bing_crawl: Value,
    pub opportunities: Vec<crate::site_ops::Opportunity>,
    /// AI 带来的访问：按天 × 来源（近 90 天）
    pub ga4_ai: Vec<GaRow>,
    /// 各搜索引擎带来的会话（GA4 近 28 天），多的在前
    pub ga4_engines: Vec<(String, f64)>,
}

fn sort_rows(mut v: Vec<Row>) -> Vec<Row> {
    v.sort_by(|a, b| b.clicks.total_cmp(&a.clicks).then(b.impressions.total_cmp(&a.impressions)));
    v
}

/// 站点数据页的图表只看近 90 天（按天数据存了 180 天，给全部站点列表算前 90 天用）
fn last_days<T>(rows: Vec<T>, date: impl Fn(&T) -> &str, days: i64) -> Vec<T> {
    let Some(end) = rows.iter().filter_map(|r| chrono::NaiveDate::parse_from_str(date(r), "%Y-%m-%d").ok()).max() else { return rows };
    rows.into_iter().filter(|r| chrono::NaiveDate::parse_from_str(date(r), "%Y-%m-%d").map(|d| (end - d).num_days() < days).unwrap_or(true)).collect()
}

pub fn dashboard(site_dir: &Path) -> Dashboard {
    let dir = cache_dir(site_dir);
    let gq: Vec<Row> = read_json(&dir, "gsc_queries.json");
    let gqp: Vec<Row> = read_json(&dir, "gsc_queries_prev.json");
    let gp: Vec<Row> = read_json(&dir, "gsc_pages.json");
    let gpp: Vec<Row> = read_json(&dir, "gsc_pages_prev.json");
    let ga_pages: Vec<GaRow> = read_json(&dir, "ga4_pages.json");
    let ga_prev: Vec<GaRow> = read_json(&dir, "ga4_pages_prev.json");
    let bq: Vec<Row> = read_json(&dir, "bing_queries.json");
    let bp: Vec<Row> = read_json(&dir, "bing_pages.json");
    let mut ga_pages_sorted = ga_pages.clone();
    ga_pages_sorted.sort_by(|a, b| b.views.total_cmp(&a.views));
    Dashboard {
        meta: load_meta(site_dir),
        gsc_daily: last_days(read_json(&dir, "gsc_daily.json"), |r: &Row| &r.key, 93),
        gsc_totals: totals(&gq),
        gsc_prev_totals: totals(&gqp),
        gsc_queries: compare(sort_rows(gq), &gqp, 50),
        gsc_pages: compare(sort_rows(gp), &gpp, 50),
        gsc_sitemaps: read_json(&dir, "gsc_sitemaps.json"),
        ga4_daily: last_days(read_json(&dir, "ga4_daily.json"), |r: &GaRow| &r.key, 90),
        ga4_totals: ga_totals(&ga_pages),
        ga4_prev_views: ga_prev.iter().map(|r| r.views).sum(),
        ga4_pages: ga_pages_sorted.into_iter().take(50).collect(),
        ga4_sources: read_json(&dir, "ga4_sources.json"),
        ga4_events: read_json(&dir, "ga4_events.json"),
        bing_daily: read_json(&dir, "bing_daily.json"),
        bing_totals: totals(&bq),
        bing_queries: sort_rows(bq).into_iter().take(50).collect(),
        bing_pages: sort_rows(bp).into_iter().take(50).collect(),
        bing_crawl: read_json(&dir, "bing_crawl.json"),
        opportunities: read_json(&dir, "opportunities.json"),
        ga4_ai: read_json(&dir, "ga4_ai.json"),
        ga4_engines: engines_28d(&dir),
    }
}

/// 站点会话里「数据查询工具」的说明；站点还没有任何缓存数据时返回空串（不白占提示词）。
pub fn tool_prompt(data_dir: &Path, site_dir: &Path) -> String {
    if !has_any_data(site_dir) {
        return String::new();
    }
    let js = crate::tools::site_data_js_path(data_dir);
    let cache = cache_dir(site_dir);
    let m = load_meta(site_dir);
    let mut have = Vec::new();
    if m.gsc.fetched_at > 0 {
        have.push(format!("Search Console（{} ~ {}）", m.gsc.start, m.gsc.end));
    }
    if m.ga4.fetched_at > 0 {
        have.push(format!("GA4（截至 {}）", m.ga4.end));
    }
    if m.bing.fetched_at > 0 {
        have.push(format!("Bing（截至 {}）", m.bing.end));
    }
    format!(
        "【站点数据（只读）】Pilot 已把这个站点的数据拉到本地：{have}。用随附工具查询，输出 JSON：\n\
`node \"{js}\" \"{cache}\" <命令> [选项]`\n\
命令：`summary`（总览）、`queries`（查询词）、`pages`（页面）、`query-pages`（查询词×页面）、`events`（GA4 事件）、`daily`（按天趋势）、`opportunities`（Pilot 按规则算出的机会）、`sitemaps`。\n\
常用选项：`--source gsc|bing|ga4`、`--min-impressions N`、`--max-ctr 0.02`、`--min-position 8 --max-position 20`、`--page <网址片段>`、`--query <词片段>`、`--sort clicks|impressions|ctr|position`、`--limit 50`、`--prev`（前 28 天，用来对比）。\n\
例：最近 28 天展现超过 500、点击率低于 2% 的查询词：`queries --min-impressions 500 --max-ctr 0.02`。\n\
如果你是 Pilot 的 API 执行器（有 site_data 工具），直接调用 site_data：cache 填 `{cache}`，command 填上面的命令，选项写进 options（如 {{\"min-impressions\":500,\"max-ctr\":0.02}}）；它只读、任何权限档位都能用，不需要 run_command。\n\
数据只用来判断改什么；不要把具体流量数字写进代码、提交说明或 PR 描述。",
        have = have.join("、"),
        js = js.to_string_lossy(),
        cache = cache.to_string_lossy(),
    )
}

#[cfg(test)]
mod rebind_tests {
    use super::*;
    use crate::google::GscSite;
    #[test]
    fn a_stale_binding_is_replaced_by_what_the_account_can_really_see() {
        let g = |u: &str| GscSite { url: u.into(), permission: "siteOwner".into() };
        // 还是旧地址：不算找到（不然会一直拿同一个资源重试）
        assert_eq!(pick_gsc(&[g("https://bgvar.com/")], "bgvar.com", Some("https://bgvar.com/")), None);
        // 同账号改成了网域资源
        let both = [g("https://bgvar.com/"), g("sc-domain:bgvar.com")];
        assert_eq!(pick_gsc(&both, "bgvar.com", Some("https://bgvar.com/")).as_deref(), Some("sc-domain:bgvar.com"));
        // 另一个账号下同样的地址（不跳过）
        assert_eq!(pick_gsc(&[g("https://bgvar.com/")], "bgvar.com", None).as_deref(), Some("https://bgvar.com/"));
        // 别的站点的资源不会被认错
        assert_eq!(pick_gsc(&[g("sc-domain:other.com")], "bgvar.com", None), None);
    }
    #[test]
    fn only_a_403_counts_as_a_stale_binding() {
        assert!(no_access("没有权限：User does not have sufficient permission for site"));
        assert!(!no_access("对应的 Google API 还没启用：x"));
        assert!(!no_access("Google 凭据无效或已过期"));
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;

    #[test]
    fn one_failure_is_not_an_alarm_until_it_happens_again() {
        let dir = tempfile::tempdir().unwrap();
        let ok = SourceMeta { start: "a".into(), end: "b".into(), fetched_at: 5, ..Default::default() };
        let first = settle(dir.path(), "GA4", &ok, Err("请求超时".into()));
        assert_eq!((first.fails, first.end.as_str()), (1, "b"));
        assert!(!first.alarming());
        let meta = CacheMeta { ga4: first.clone(), ..Default::default() };
        assert!(!retry_due(&meta, first.last_try + 60));
        assert!(retry_due(&meta, first.last_try + 1800));
        let second = settle(dir.path(), "GA4", &first, Err("请求超时".into()));
        assert!(second.alarming());
        assert!(!second.retry_due(second.last_try + 7200), "确认过了，不再半小时一次");
        // 成功清零，原因还查得到
        let back = settle(dir.path(), "GA4", &second, Ok(("c".into(), "d".into())));
        assert_eq!((back.fails, back.error.as_str(), back.last_try), (0, "", 0));
        let log: Vec<DataFailure> = read_json(dir.path(), "data_errors.json");
        assert_eq!(log.len(), 2);
        assert_eq!((log[0].source.as_str(), log[0].error.as_str()), ("GA4", "请求超时"));
    }

    #[test]
    fn what_will_not_fix_itself_alarms_at_once() {
        for e in ["没有权限：看不到这个资源", "站点的 Bing 连接已被删除", "Google 拒绝了凭据（invalid_grant）", "OAuth 凭据损坏，请重新登录"] {
            let m = SourceMeta { error: e.into(), fails: 1, ..Default::default() };
            assert!(m.alarming(), "{e}");
            assert!(!m.retry_due(u64::MAX), "{e}");
        }
    }

    #[test]
    fn an_error_from_before_this_version_gets_confirmed() {
        let old = SourceMeta { error: "请求超时".into(), ..Default::default() };
        assert!(!old.alarming());
        assert!(old.retry_due(10_000));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sources_map_to_channels() {
        for (s, want) in [("(direct) / (none)", "direct"), ("google / organic", "search"), ("chatgpt.com / referral", "ai"), ("gemini.google.com / referral", "ai"), ("claude.ai / (not set)", "ai"), ("cn.bing.com / referral", "search"), ("m.sogou.com / referral", "search"), ("hk.search.yahoo.com / referral", "search"), ("m.baidu.com / referral", "search"), ("www.google.com.hk / referral", "search"), ("yandex.com.tr / referral", "search"), ("aisearch.sogou.com / referral", "ai"), ("wenxin.baidu.com / referral", "ai"), ("tieba.baidu.com / referral", "referral"), ("search.google.com / referral", "referral"), ("notbing.com / referral", "referral"), ("example.com / referral", "referral"), ("(not set) / (not set)", "other"), ("x / social", "other")] {
            assert_eq!(channel_of(s), want, "{s}");
        }
        let r = |k2: &str, n: f64| GaRow { key: "2026-12-01".into(), key2: k2.into(), sessions: n, ..Default::default() };
        let out = by_channel(vec![r("google / organic", 2.0), r("bing / organic", 3.0), r("(direct) / (none)", 1.0)]);
        assert_eq!(out.iter().map(|x| (x.key2.as_str(), x.sessions)).collect::<Vec<_>>(), [("direct", 1.0), ("search", 5.0)]);
    }

    #[test]
    fn search_visits_are_split_by_engine() {
        for (s, want) in [("google / organic", Some("Google")), ("www.google.com.hk / referral", Some("Google")), ("cn.bing.com / referral", Some("Bing")), ("m.sogou.com / referral", Some("搜狗")), ("so.qq.com / referral", Some("QQ 搜索")), ("m.so.com / referral", Some("360 搜索")), ("hk.search.yahoo.com / referral", Some("雅虎")), ("ya.ru / referral", Some("Yandex")), ("newone / organic", Some("newone")), ("aisearch.sogou.com / referral", None), ("chatgpt.com / organic", None), ("google / cpc", None), ("tieba.baidu.com / referral", None), ("(direct) / (none)", None)] {
            assert_eq!(engine_of(s).as_deref(), want, "{s}");
        }
        let r = |k2: &str, n: f64| GaRow { key: "2026-12-01".into(), key2: k2.into(), sessions: n, ..Default::default() };
        let out = by_engine(&[r("sogou / organic", 2.0), r("m.sogou.com / referral", 3.0), r("google / organic", 9.0), r("(direct) / (none)", 1.0)]);
        assert_eq!(engine_totals(out.into_iter().map(|x| (x.key2, x.sessions))), [("Google".to_string(), 9.0), ("搜狗".to_string(), 5.0)]);
    }

    #[test]
    fn the_site_list_gets_search_visits_even_before_the_next_sync() {
        let t = tempfile::tempdir().unwrap();
        let c = cache_dir(t.path());
        std::fs::create_dir_all(&c).unwrap();
        let day = |ago: i64| (chrono::NaiveDate::from_ymd_opt(2026, 12, 30).unwrap() - chrono::Duration::days(ago)).to_string();
        let put = |f: &str, v: &Vec<GaRow>| std::fs::write(c.join(f), serde_json::to_vec(v).unwrap()).unwrap();
        // 没有 GA4 数据：不知道，不是 0
        assert!(compute_summary(t.path()).wins[&28].search_visits.is_none());
        put("ga4_daily.json", &(0..100).map(|i| GaRow { key: day(i), sessions: 1.0, ..Default::default() }).collect());
        put("ga4_sources.json", &vec![GaRow { key: "m.sogou.com / referral".into(), sessions: 5.0, ..Default::default() }]);
        let w = compute_summary(t.path()).wins;
        assert_eq!((w[&28].search_visits, w[&28].engines.clone()), (Some(5.0), vec![("搜狗".to_string(), 5.0)]));
        assert!(w[&7].search_visits.is_none(), "不拿 28 天的数顶 7 天");
        let r = |ago: i64, e: &str, n: f64| GaRow { key: day(ago), key2: e.into(), sessions: n, ..Default::default() };
        put("ga4_engines.json", &vec![r(1, "搜狗", 2.0), r(2, "Bing", 3.0), r(9, "Bing", 4.0)]);
        let w = compute_summary(t.path()).wins;
        assert_eq!((w[&7].search_visits, w[&7].search_visits_prev), (Some(5.0), 4.0));
        assert_eq!(w[&7].engines[0].0, "Bing");
        assert_eq!((w[&90].search_visits, w[&90].search_visits_prev), (Some(9.0), 0.0));
    }

    #[test]
    fn ai_visits_are_counted_up_to_the_latest_ga_day() {
        let r = |k: &str, s: &str, n: f64| GaRow { key: k.into(), key2: s.into(), sessions: n, ..Default::default() };
        let rows = [r("2026-12-20", "chatgpt.com", 3.0), r("2026-12-20", "gemini.google.com", 5.0), r("2026-12-10", "chatgpt.com", 2.0), r("2026-10-01", "chatgpt.com", 9.0)];
        assert_eq!(ai_window(&rows, "2026-12-26", 7), (8.0, 0.0, vec![("gemini.google.com".into(), 5.0), ("chatgpt.com".into(), 3.0)]));
        assert_eq!(ai_window(&rows, "2026-12-26", 14).1, 2.0);
        // 最近没有 AI 访问的站就是 0，不拿很久以前的顶上
        assert_eq!(ai_window(&rows[3..], "2026-12-26", 28).0, 0.0);
        assert_eq!(ai_window(&rows, "", 28).0, 0.0);
    }

    #[test]
    fn a_one_or_two_day_spike_does_not_count_as_a_baseline() {
        let day = |offset: i64, clicks: f64| Row { key: (chrono::NaiveDate::from_ymd_opt(2026, 11, 3).unwrap() - chrono::Duration::days(offset)).format("%Y-%m-%d").to_string(), clicks, ..Default::default() };
        // coinufo 的样子：前一段两天突发 51 + 28，平时几乎没有点击
        let mut spike: Vec<Row> = (0..56).map(|i| day(i, if i % 9 == 0 { 1.0 } else { 0.0 })).collect();
        spike[35].clicks = 51.0;
        spike[34].clicks = 28.0;
        let (now, prev) = steady_clicks(&spike);
        assert!(prev < 20.0, "{prev}");
        assert!(now < 5.0, "{now}");
        // 真的掉了：前一段每天 10，这一段每天 2
        let fall: Vec<Row> = (0..56).map(|i| day(i, if i < 28 { 2.0 } else { 10.0 })).collect();
        assert_eq!(steady_clicks(&fall), (52.0, 260.0));
        assert_eq!(steady_clicks(&[]), (0.0, 0.0));
    }

    #[test]
    fn windows_split_last_28_days_from_the_28_before() {
        let rows: Vec<(String, f64)> = (0..60).map(|i| ((chrono::NaiveDate::from_ymd_opt(2026, 9, 1).unwrap() + chrono::Duration::days(i)).format("%Y-%m-%d").to_string(), 1.0)).collect();
        let (cur, prev, series) = windows(&rows, |r| &r.0, |r| r.1, 28);
        assert_eq!((cur, prev, series.len()), (28.0, 28.0, 28));
        assert_eq!(series.last().unwrap().0, "2026-10-30");
        // 60 天的数据够比 28 天，不够比 90 天
        assert!(covers(&rows, |r| &r.0, 28) && !covers(&rows, |r| &r.0, 90));
        // 近 7 天：从同一个最新日往前 7 天，前一段再往前 7 天
        let (cur, prev, series) = windows(&rows, |r| &r.0, |r| r.1, 7);
        assert_eq!((cur, prev, series.len(), series[0].0.as_str()), (7.0, 7.0, 7, "2026-10-24"));
        assert_eq!(windows(&Vec::<(String, f64)>::new(), |r| &r.0, |r| r.1, 28).0, 0.0);
    }

    use super::*;

    #[test]
    fn bing_rows_aggregate_over_the_window() {
        let rows = vec![
            crate::bing::BingRow { key: "a".into(), day: "2026-10-01".into(), clicks: 1.0, impressions: 10.0, position: 4.0 },
            crate::bing::BingRow { key: "a".into(), day: "2026-10-08".into(), clicks: 3.0, impressions: 30.0, position: 8.0 },
            crate::bing::BingRow { key: "a".into(), day: "2026-08-01".into(), clicks: 99.0, impressions: 99.0, position: 1.0 },
            crate::bing::BingRow { key: "b".into(), day: "2026-10-08".into(), clicks: 0.0, impressions: 5.0, position: 20.0 },
        ];
        let out = aggregate_bing(&rows, "2026-09-20");
        assert_eq!(out[0].key, "a");
        assert_eq!(out[0].clicks, 4.0);
        assert_eq!(out[0].impressions, 40.0);
        assert!((out[0].position - 7.0).abs() < 1e-9);
        assert!((out[0].ctr - 0.1).abs() < 1e-9);
        assert_eq!(out[1].key, "b");
    }

    #[test]
    fn totals_weight_position_by_impressions() {
        let t = totals(&[
            Row { key: "a".into(), clicks: 10.0, impressions: 100.0, position: 2.0, ..Default::default() },
            Row { key: "b".into(), clicks: 0.0, impressions: 300.0, position: 10.0, ..Default::default() },
        ]);
        assert_eq!(t.clicks, 10.0);
        assert!((t.ctr - 0.025).abs() < 1e-9);
        assert!((t.position - 8.0).abs() < 1e-9);
    }

    #[test]
    fn dashboard_reads_an_empty_cache() {
        let t = tempfile::tempdir().unwrap();
        let d = dashboard(t.path());
        assert!(d.gsc_queries.is_empty());
        assert!(!has_any_data(t.path()));
        assert_eq!(tool_prompt(t.path(), t.path()), "");
    }
}
