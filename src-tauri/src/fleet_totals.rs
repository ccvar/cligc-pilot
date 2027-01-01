//! 全部站点页顶部的汇总：用户、搜索曝光、搜索点击、AI 带来的访问、流量渠道。
//! 都从本地缓存的按天数据加总，截到「各站数据基本到齐」的那天，免得末尾几天看着像暴跌。

use chrono::{Duration, NaiveDate};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::site_data::{cache_dir, channel_of, engine_of, engine_totals, read_json, GaRow, Row};

/// 一项数据：本段合计、每天的数；base / prev 是算涨跌用的（只算前一段也有数据的站点和来源）
#[derive(Serialize, Default, Debug, PartialEq)]
pub struct Metric {
    pub now: f64,
    pub base: f64,
    pub prev: f64,
    pub trend: Vec<f64>,
}

#[derive(Serialize, Default, Debug)]
pub struct Channel {
    /// direct / search / ai / referral / other
    pub key: String,
    pub sessions: f64,
    pub engaged: f64,
}

#[derive(Serialize, Default, Debug)]
pub struct Totals {
    pub days: u32,
    /// GA4 / 搜索数据截到哪天（没有数据为空）
    pub ga_end: String,
    pub search_end: String,
    pub users: Metric,
    pub sessions: f64,
    pub engaged: f64,
    pub impressions: Metric,
    pub clicks: Metric,
    /// 其中 Google 的曝光、点击（剩下的是 Bing）
    pub google_impressions: f64,
    pub google_clicks: f64,
    pub ai: Metric,
    /// AI 访问按来源（GA4 的 sessionSource），多的在前
    pub ai_sources: Vec<(String, f64)>,
    pub channels: Vec<Channel>,
    /// 自然搜索按搜索引擎（GA4 会话），多的在前；升级后还没同步过的站点可能不在里面
    pub engines: Vec<(String, f64)>,
    /// 各搜索引擎带来的会话合计、按天、涨跌（只有合计可用时 trend 全是 0）
    pub engine_visits: Metric,
    /// 有 GA4 数据的站点数、其中能算出这段时间渠道的站点数
    pub ga_sites: usize,
    pub channel_sites: usize,
}

const CHANNELS: [&str; 5] = ["direct", "search", "ai", "referral", "other"];

fn parse(d: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()
}

/// 数据到齐的最后一天：那天有数据的站点数，达到再往前 7 天中位数的八成
fn complete_end(sites: &[HashSet<NaiveDate>]) -> Option<NaiveDate> {
    let mut count: BTreeMap<NaiveDate, usize> = BTreeMap::new();
    for d in sites.iter().flatten() {
        *count.entry(*d).or_default() += 1;
    }
    let newest = *count.keys().next_back()?;
    // 最多往回找 7 天：再早就不是「还没到齐」，用最新的
    (0..7)
        .map(|i| newest - Duration::days(i))
        .find(|d| {
            let mut before: Vec<usize> = (1..=7).map(|i| count.get(&(*d - Duration::days(i))).copied().unwrap_or(0)).collect();
            before.sort_unstable();
            count.get(d).copied().unwrap_or(0) as f64 >= before[3] as f64 * 0.8
        })
        .or(Some(newest))
}

/// 把一个站点一个来源的按天数据加进去。comparable：前一段的数据齐，可以拿来算涨跌
fn add(m: &mut Metric, rows: impl Iterator<Item = (NaiveDate, f64)>, end: NaiveDate, days: i64, comparable: bool) {
    m.trend.resize(days as usize, 0.0);
    for (d, v) in rows {
        let ago = (end - d).num_days();
        if (0..days).contains(&ago) {
            m.now += v;
            m.trend[(days - 1 - ago) as usize] += v;
            if comparable {
                m.base += v;
            }
        } else if comparable && (days..days * 2).contains(&ago) {
            m.prev += v;
        }
    }
}

struct Loaded {
    dir: PathBuf,
    ga: Vec<(NaiveDate, GaRow)>,
    gsc: Vec<(NaiveDate, Row)>,
    bing: Vec<(NaiveDate, Row)>,
}

fn dated<T>(rows: Vec<T>, key: impl Fn(&T) -> &str) -> Vec<(NaiveDate, T)> {
    rows.into_iter().filter_map(|r| parse(key(&r)).map(|d| (d, r))).collect()
}

fn dates<T>(rows: &[(NaiveDate, T)]) -> HashSet<NaiveDate> {
    rows.iter().map(|(d, _)| *d).collect()
}

/// `sites`：所有站点（判断哪天到齐要看全部）；`picked`：要汇总的站点
pub fn totals(sites: &[(String, PathBuf)], picked: &HashSet<String>, days: u32) -> Totals {
    let loaded: Vec<(bool, Loaded)> = sites
        .iter()
        .map(|(id, dir)| {
            let c = cache_dir(dir);
            let l = Loaded {
                ga: dated(read_json::<Vec<GaRow>>(&c, "ga4_daily.json"), |r| &r.key),
                gsc: dated(read_json::<Vec<Row>>(&c, "gsc_daily.json"), |r| &r.key),
                bing: dated(read_json::<Vec<Row>>(&c, "bing_daily.json"), |r| &r.key),
                dir: c,
            };
            (picked.contains(id), l)
        })
        .collect();
    let ends = |f: &dyn Fn(&Loaded) -> HashSet<NaiveDate>| complete_end(&loaded.iter().map(|(_, l)| f(l)).collect::<Vec<_>>());
    let ga_end = ends(&|l| dates(&l.ga));
    let (g_end, b_end) = (ends(&|l| dates(&l.gsc)), ends(&|l| dates(&l.bing)));
    // Google 和 Bing 出数有早有晚：截到两家都到齐的那天；其中一家停了好几天就不等它
    let search_end = match (g_end, b_end) {
        (Some(a), Some(b)) if (a - b).num_days().abs() <= 5 => Some(a.min(b)),
        (a, b) => a.max(b),
    };
    let d = days as i64;
    let mut t = Totals { days, ga_end: ga_end.map(|x| x.to_string()).unwrap_or_default(), search_end: search_end.map(|x| x.to_string()).unwrap_or_default(), ..Default::default() };
    // 前一段从哪天开始；最早一天的数据晚于它，就不拿这个站算涨跌
    let covers = |first: Option<NaiveDate>, end: NaiveDate| first.is_some_and(|f| f <= end - Duration::days(d * 2 - 1));
    let mut sources: HashMap<String, f64> = HashMap::new();
    let mut chans: HashMap<&'static str, (f64, f64)> = HashMap::new();
    let mut engines: Vec<(String, f64)> = Vec::new();
    for (_, l) in loaded.iter().filter(|(p, _)| *p) {
        if let Some(end) = search_end {
            for (_, r) in l.gsc.iter().filter(|(k, _)| (0..d).contains(&(end - *k).num_days())) {
                t.google_impressions += r.impressions;
                t.google_clicks += r.clicks;
            }
            for rows in [&l.gsc, &l.bing] {
                let ok = covers(rows.iter().map(|r| r.0).min(), end);
                add(&mut t.clicks, rows.iter().map(|(k, r)| (*k, r.clicks)), end, d, ok);
                add(&mut t.impressions, rows.iter().map(|(k, r)| (*k, r.impressions)), end, d, ok);
            }
        }
        let Some(end) = ga_end else { continue };
        if l.ga.is_empty() {
            continue;
        }
        t.ga_sites += 1;
        let ok = covers(l.ga.iter().map(|r| r.0).min(), end);
        add(&mut t.users, l.ga.iter().map(|(k, r)| (*k, r.users)), end, d, ok);
        let inside = |k: NaiveDate| (0..d).contains(&(end - k).num_days());
        for (_, r) in l.ga.iter().filter(|(k, _)| inside(*k)) {
            t.sessions += r.sessions;
            t.engaged += r.engaged;
        }
        // AI 按天的明细只拉近 90 天：前一段落在外面就不比
        let ai = dated(read_json::<Vec<GaRow>>(&l.dir, "ga4_ai.json"), |r| &r.key);
        add(&mut t.ai, ai.iter().map(|(k, r)| (*k, r.sessions)), end, d, ok && d * 2 <= 80);
        for (_, r) in ai.iter().filter(|(k, _)| inside(*k)) {
            *sources.entry(r.key2.clone()).or_default() += r.sessions;
        }
        add_channels(&mut chans, &mut t.channel_sites, &l.dir, end, d);
        if l.dir.join("ga4_engines.json").is_file() {
            let rows = dated(read_json::<Vec<GaRow>>(&l.dir, "ga4_engines.json"), |r| &r.key);
            // 明细存 95 天：前一段落在外面就不比
            add(&mut t.engine_visits, rows.iter().map(|(k, r)| (*k, r.sessions)), end, d, ok && d * 2 <= 80);
            engines.extend(rows.into_iter().filter(|(k, _)| inside(*k)).map(|(_, r)| (r.key2, r.sessions)));
        } else if d == 28 {
            // 升级后还没同步过：先用近 28 天的来源合计
            for (e, v) in read_json::<Vec<GaRow>>(&l.dir, "ga4_sources.json").into_iter().filter_map(|r| engine_of(&r.key).map(|e| (e, r.sessions))) {
                t.engine_visits.now += v;
                engines.push((e, v));
            }
        }
    }
    t.ai_sources = sources.into_iter().collect();
    t.ai_sources.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    t.engines = engine_totals(engines.into_iter());
    t.channels = CHANNELS
        .iter()
        .filter_map(|k| chans.get(k).filter(|c| c.0 > 0.0).map(|c| Channel { key: k.to_string(), sessions: c.0, engaged: c.1 }))
        .collect();
    t
}

fn add_channels(out: &mut HashMap<&'static str, (f64, f64)>, sites: &mut usize, dir: &Path, end: NaiveDate, days: i64) {
    let mut put = |k: &str, r: &GaRow| {
        if let Some(k) = CHANNELS.iter().find(|c| **c == k) {
            let e = out.entry(k).or_default();
            e.0 += r.sessions;
            e.1 += r.engaged;
        }
    };
    if dir.join("ga4_channels.json").is_file() {
        for (_, r) in dated(read_json::<Vec<GaRow>>(dir, "ga4_channels.json"), |r| &r.key).iter().filter(|(k, _)| (0..days).contains(&(end - *k).num_days())) {
            put(&r.key2, r);
        }
        *sites += 1;
    } else if days == 28 {
        // 升级后还没同步过：先用近 28 天的来源合计
        for r in read_json::<Vec<GaRow>>(dir, "ga4_sources.json") {
            put(channel_of(&r.key), &r);
        }
        *sites += 1;
    }
}

#[tauri::command]
pub async fn sites_totals(state: tauri::State<'_, crate::AppState>, ids: Vec<String>, days: u32) -> Result<Totals, String> {
    if !crate::site_data::WIN_DAYS.contains(&days) {
        return Err("不支持的统计时间段".into());
    }
    let sites: Vec<_> = state.sites.list().into_iter().map(|s| { let dir = state.sites.data_dir(&s.id); (s.id, dir) }).collect();
    tauri::async_runtime::spawn_blocking(move || totals(&sites, &ids.into_iter().collect(), days)).await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(ago: i64) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 26).unwrap() - Duration::days(ago)
    }

    #[test]
    fn the_last_day_counts_only_when_most_sites_have_reported() {
        let site = |from: i64| (from..40).map(d).collect::<HashSet<_>>();
        // 10 个站里只有 2 个出了最新一天：截到前一天
        let mut v: Vec<_> = (0..8).map(|_| site(1)).collect();
        v.extend([site(0), site(0)]);
        assert_eq!(complete_end(&v), Some(d(1)));
        // 都到齐了就用最新一天；个别站早就停了不影响
        let mut v: Vec<_> = (0..9).map(|_| site(0)).collect();
        v.push(site(30));
        assert_eq!(complete_end(&v), Some(d(0)));
        assert_eq!(complete_end(&[]), None);
    }

    #[test]
    fn growth_only_compares_sources_that_cover_both_periods() {
        let mut m = Metric::default();
        let rows = |n: i64, v: f64| (0..n).map(move |i| (d(i), v));
        add(&mut m, rows(14, 2.0), d(0), 7, true);
        add(&mut m, rows(8, 5.0), d(0), 7, false);
        assert_eq!((m.now, m.base, m.prev), (49.0, 14.0, 14.0));
        assert_eq!(m.trend, vec![7.0; 7]);
    }

    #[test]
    fn totals_follow_the_picked_sites_and_fall_back_to_28_day_sources() {
        let root = std::env::temp_dir().join(format!("pilot-totals-{}", std::process::id()));
        let mk = |id: &str, v: f64| {
            let dir = root.join(id);
            let c = cache_dir(&dir);
            std::fs::create_dir_all(&c).unwrap();
            let ga: Vec<GaRow> = (0..60).map(|i| GaRow { key: d(i).to_string(), users: v, sessions: v, engaged: 1.0, ..Default::default() }).collect();
            std::fs::write(c.join("ga4_daily.json"), serde_json::to_vec(&ga).unwrap()).unwrap();
            let src = vec![
                GaRow { key: "(direct) / (none)".into(), sessions: 9.0, ..Default::default() },
                GaRow { key: "chatgpt.com / referral".into(), sessions: 1.0, ..Default::default() },
                GaRow { key: "m.sogou.com / referral".into(), sessions: 4.0, ..Default::default() },
            ];
            std::fs::write(c.join("ga4_sources.json"), serde_json::to_vec(&src).unwrap()).unwrap();
            (id.to_string(), dir)
        };
        let sites = vec![mk("a", 1.0), mk("b", 10.0)];
        let all: HashSet<String> = ["a", "b"].map(String::from).into();
        let one: HashSet<String> = ["b"].map(String::from).into();
        let t = totals(&sites, &all, 28);
        assert_eq!((t.users.now, t.users.prev, t.engaged, t.ga_sites), (308.0, 308.0, 56.0, 2));
        assert_eq!(t.channels.iter().map(|c| (c.key.as_str(), c.sessions)).collect::<Vec<_>>(), [("direct", 18.0), ("search", 8.0), ("ai", 2.0)]);
        assert_eq!(t.engines, [("搜狗".to_string(), 8.0)]);
        assert_eq!((t.engine_visits.now, t.engine_visits.base), (8.0, 0.0), "只有合计的不算涨跌");
        assert_eq!(totals(&sites, &one, 28).users.now, 280.0);
        // 别的时间段没有按天渠道：不拿 28 天的数顶替
        let w = totals(&sites, &all, 7);
        assert_eq!((w.users.now, w.channels.len(), w.channel_sites), (77.0, 0, 0));
        let ch = vec![GaRow { key: d(1).to_string(), key2: "search".into(), sessions: 3.0, engaged: 2.0, ..Default::default() }];
        std::fs::write(cache_dir(&sites[0].1).join("ga4_channels.json"), serde_json::to_vec(&ch).unwrap()).unwrap();
        let w = totals(&sites, &all, 7);
        assert_eq!((w.channels[0].key.as_str(), w.channels[0].sessions, w.channel_sites), ("search", 3.0, 1));
        assert!(w.engines.is_empty());
        let en = vec![GaRow { key: d(1).to_string(), key2: "百度".into(), sessions: 3.0, ..Default::default() }, GaRow { key: d(20).to_string(), key2: "百度".into(), sessions: 50.0, ..Default::default() }];
        std::fs::write(cache_dir(&sites[0].1).join("ga4_engines.json"), serde_json::to_vec(&en).unwrap()).unwrap();
        assert_eq!(totals(&sites, &all, 7).engines, [("百度".to_string(), 3.0)]);
        let w = totals(&sites, &one, 7).engine_visits;
        assert_eq!(w.now, 0.0, "没选的站点不算");
        let w = totals(&sites, &["a".to_string()].into(), 14).engine_visits;
        assert_eq!((w.now, w.base, w.prev), (3.0, 3.0, 50.0));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn google_part_uses_the_same_window_as_the_total() {
        let dir = std::env::temp_dir().join(format!("pilot-split-{}", std::process::id()));
        let c = cache_dir(&dir);
        std::fs::create_dir_all(&c).unwrap();
        let rows = |v: f64| (0..40).map(|i| Row { key: d(i).to_string(), clicks: v, impressions: v * 10.0, ..Default::default() }).collect::<Vec<_>>();
        std::fs::write(c.join("gsc_daily.json"), serde_json::to_vec(&rows(1.0)).unwrap()).unwrap();
        std::fs::write(c.join("bing_daily.json"), serde_json::to_vec(&rows(3.0)).unwrap()).unwrap();
        let t = totals(&[("a".into(), dir.clone())], &["a".to_string()].into(), 7);
        assert_eq!((t.clicks.now, t.google_clicks, t.impressions.now, t.google_impressions), (28.0, 7.0, 280.0, 70.0));
        let w = crate::site_data::compute_summary(&dir).wins[&7].clone();
        assert_eq!((w.clicks, w.google_clicks, w.impressions, w.google_impressions), (28.0, 7.0, 280.0, 70.0));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 用真实数据核对：PILOT_DATA=…/com.cligc.pilot cargo test real_totals -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_totals() {
        let root = PathBuf::from(std::env::var("PILOT_DATA").unwrap()).join("sites");
        let sites: Vec<_> = std::fs::read_dir(root).unwrap().flatten().filter(|e| e.path().is_dir()).map(|e| (e.file_name().to_string_lossy().to_string(), e.path())).collect();
        let all: HashSet<String> = sites.iter().map(|s| s.0.clone()).collect();
        for days in crate::site_data::WIN_DAYS {
            let at = std::time::Instant::now();
            let mut t = totals(&sites, &all, days);
            t.ai_sources.truncate(3);
            println!("{} 用时 {:?}", serde_json::to_string(&t).unwrap(), at.elapsed());
        }
    }
}
