//! Subscription snapshots from the signed-in clients. Never cache raw CLI output.
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
};

#[derive(Clone, Debug, Serialize)]
pub struct Window {
    pub(crate) group: String,
    label: String,
    pub(crate) used: f64,
    pub(crate) reset: Option<i64>,
    reset_text: String,
}

impl Window {
    fn new(group: &str, label: &str, used: f64, reset: Option<i64>) -> Option<Self> {
        if !(0.0..=100.0).contains(&used) {
            return None;
        }
        Some(Self {
            group: group.into(),
            label: label.into(),
            used,
            reset,
            reset_text: String::new(),
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    brain: &'static str,
    windows: Vec<Window>,
    updated: i64,
    note: &'static str,
    #[serde(skip)]
    account_id: String,
    #[serde(skip)]
    account_key: String,
    account: String,
}

fn claude_rows(text: &str) -> Vec<Window> {
    text.lines()
        .filter_map(|line| {
            let (name, value) = line.trim().split_once(": ")?;
            let label = match name {
                "Current session" => "5 小时",
                "Current week (all models)" => "每周",
                "Current week (Sonnet only)" => "Sonnet 每周",
                "Current week (Opus only)" => "Opus 每周",
                _ => return None,
            };
            let (pct, tail) = value.split_once("% used")?;
            let mut w = Window::new("claude", label, pct.parse().ok()?, None)?;
            if let Some((_, reset)) = tail.split_once("resets ") {
                w.reset = claude_reset(reset, chrono::Local::now());
                w.reset_text = reset.chars().take(80).collect();
            }
            Some(w)
        })
        .collect()
}

/// Claude 的 /usage 只给本机时区的文字（「Dec 20 at 10:59am (Asia/Taipei)」「8:19pm (Asia/Taipei)」），
/// 折成时间戳，界面才能统一写成「3 小时后重置」。只有时刻的按今天算、已过就算明天；
/// 没写年份的取离现在最近的将来（12 月底看到「Jan 2」是明年）。认不出来返回 None，界面退回原文
fn claude_reset(text: &str, now: DateTime<chrono::Local>) -> Option<i64> {
    use chrono::{Datelike, Duration as D, NaiveDate, NaiveTime, TimeZone};
    let t = text.split(" (").next()?.trim().trim_end_matches('.');
    let (day, time) = match t.rsplit_once(" at ") {
        Some((d, tm)) => (Some(d.trim().trim_end_matches(',')), tm.trim()),
        None => (None, t),
    };
    let time = time.to_ascii_lowercase().replace(' ', "");
    let (clock, pm) = if let Some(c) = time.strip_suffix("pm") { (c, true) } else { (time.strip_suffix("am")?, false) };
    let (h, m) = match clock.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None => (clock.parse::<u32>().ok()?, 0),
    };
    let h = (h % 12) + if pm { 12 } else { 0 };
    let tm = NaiveTime::from_hms_opt(h, m, 0)?;
    let today = now.date_naive();
    let date = match day {
        None => today,
        Some(d) => {
            // 跨年时带年份：「Jan 3, 2027 at 11am」
            let (d, year) = match d.split_once(',') {
                Some((d, y)) => (d.trim(), Some(y.trim().parse::<i32>().ok()?)),
                None => (d, None),
            };
            let (mon, dd) = d.split_once(' ')?;
            let month = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"].iter().position(|x| mon.to_ascii_lowercase().starts_with(x))? as u32 + 1;
            let dd: u32 = dd.trim().parse().ok()?;
            let this = NaiveDate::from_ymd_opt(year.unwrap_or(today.year()), month, dd)?;
            if year.is_none() && this < today - D::days(1) { NaiveDate::from_ymd_opt(today.year() + 1, month, dd)? } else { this }
        }
    };
    let mut at = chrono::Local.from_local_datetime(&date.and_time(tm)).earliest()?;
    if day.is_none() && at < now {
        at += D::days(1);
    }
    Some(at.timestamp())
}

pub(crate) fn gemini_rows(data: &Value) -> Vec<Window> {
    let mut out = vec![];
    for group in data["command"]["data"]["groups"]
        .as_array()
        .into_iter()
        .flatten()
    {
        for b in group["buckets"].as_array().into_iter().flatten() {
            let key = match b["id"].as_str().unwrap_or("").split('-').next() {
                Some("gemini") => "gemini",
                Some("3p") => "third",
                _ => continue,
            };
            let label = match b["window"].as_str() {
                Some("5h") => "5 小时",
                Some("weekly") => "每周",
                _ => continue,
            };
            let Some(left) = b["remaining_fraction"].as_f64() else {
                continue;
            };
            let reset = b["reset_time"]
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.timestamp());
            if let Some(w) = Window::new(key, label, (1.0 - left) * 100.0, reset) {
                out.push(w);
            }
        }
    }
    out
}

fn codex_rows(data: &Value) -> Vec<Window> {
    let limits = &data["rateLimits"];
    ["primary", "secondary"]
        .into_iter()
        .filter_map(|k| {
            let w = &limits[k];
            let label = match w["windowDurationMins"].as_u64()? {
                300 => "5 小时".into(),
                10080 => "每周".into(),
                n => format!("{n} 分钟"),
            };
            Window::new(
                "codex",
                &label,
                w["usedPercent"].as_f64()?,
                w["resetsAt"].as_i64(),
            )
        })
        .collect()
}

async fn codex(cmd: &mut Command) -> Option<Vec<Window>> {
    let mut child = cmd.arg("app-server").stdin(Stdio::piped()).spawn().ok()?;
    let input = child.stdin.as_mut()?;
    let mut lines = BufReader::new(child.stdout.take()?).lines();
    for (id, method, params) in [
        (
            1,
            "initialize",
            json!({"clientInfo":{"name":"pilot","version":env!("CARGO_PKG_VERSION")}}),
        ),
        (2, "account/rateLimits/read", json!({})),
    ] {
        let msg = json!({"id":id, "method":method, "params":params});
        input.write_all(format!("{msg}\n").as_bytes()).await.ok()?;
        loop {
            let line = lines.next_line().await.ok()??;
            let Ok(reply) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if reply["id"] != id {
                continue;
            }
            if !reply["result"].is_object() {
                return None;
            }
            if id == 2 {
                return Some(codex_rows(&reply["result"]));
            }
            break;
        }
    }
    None
}

async fn read(brain: &str, account: &mut String) -> Option<Vec<Window>> {
    let profile = if brain == "antigravity" {
        Some(crate::agy_accounts::Profile::current(false).ok()?)
    } else { None };
    let mut cmd = match brain {
        "antigravity" => crate::brains::antigravity_command(&crate::brains::antigravity_bin()?),
        "claude" | "codex" => Command::new(crate::brains::resolve_bin(brain)),
        _ => return None,
    };
    if let Some(p) = profile.as_ref() {
        let email=p.verify().await;
        if account.is_empty(){ *account=email.unwrap_or_else(|_|"本机 agy".into()); }
        else if email.is_err(){return None}
        p.apply(&mut cmd);
    }
    let dir = tempfile::tempdir().ok()?;
    cmd.current_dir(dir.path())
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    if brain == "codex" {
        return codex(&mut cmd).await;
    }
    if brain == "claude" {
        crate::brains::apply_claude_oauth_token(&mut cmd);
        cmd.args([
            "-p",
            "/usage",
            "--output-format",
            "json",
            "--no-session-persistence",
            "--tools",
            "",
            "--max-turns",
            "1",
            "--setting-sources",
            "user",
        ]);
    } else {
        cmd.args(["usage", "--json"]);
    }
    let out = cmd.output().await.ok()?;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    Some(if brain == "claude" {
        if v["is_error"] == true || v["total_cost_usd"].as_f64()? != 0.0 {
            return None;
        }
        claude_rows(v["result"].as_str()?)
    } else {
        gemini_rows(&v)
    })
}

async fn snapshot(brain: &'static str) -> Snapshot {
    let agy=brain=="antigravity";
    let account_id=if agy {crate::agy_accounts::active_id()}else{String::new()};
    let mut account=if agy {crate::agy_accounts::label()}else{String::new()};
    let account_key=account.clone();
    let windows = tokio::time::timeout(Duration::from_secs(22), read(brain, &mut account))
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let note = if windows.is_empty() {
        "未读到额度，请检查登录或客户端版本"
    } else {
        ""
    };
    Snapshot {
        brain, account_id, account_key, account,
        windows,
        updated: Utc::now().timestamp(),
        note,
    }
}

static CACHE: tokio::sync::Mutex<Vec<Snapshot>> = tokio::sync::Mutex::const_new(Vec::new());

#[tauri::command]
pub async fn subscription_usage(force: bool) -> Vec<Snapshot> {
    let mut cache = CACHE.lock().await;
    let now = Utc::now().timestamp();
    if cache
        .first()
        .is_none_or(|s| now - s.updated >= if force { 5 } else { 290 })
    {
        let (claude, codex, gemini) = tokio::join!(
            snapshot("claude"),
            snapshot("codex"),
            snapshot("antigravity")
        );
        *cache = vec![claude, codex, gemini];
    }
    if let Some(row)=cache.iter_mut().find(|s|s.brain=="antigravity"){
        if row.account_id!=crate::agy_accounts::active_id() || row.account_key!=crate::agy_accounts::label() {
            *row=snapshot("antigravity").await;
        }
    }
    cache.clone()
}

// Only current windows applicable to this model participate in scheduled routing.
pub fn reserved(data: &[Snapshot], model: &(String, String), reserve: u32) -> bool {
    let now = Utc::now().timestamp();
    reserve > 0
        && data
            .iter()
            .filter(|s| s.brain == model.0 && now - s.updated < 360)
            .flat_map(|s| &s.windows)
            .any(|w| {
                let shared = w.group == model.0
                    || (w.group == "gemini"
                        && model.0 == "antigravity"
                        && model.1.starts_with("gemini-"));
                let applies = match w.label.as_str() {
                    "Sonnet 每周" => model.1.contains("sonnet"),
                    "Opus 每周" => model.1.contains("opus"),
                    _ => true,
                };
                shared
                    && applies
                    && w.reset.is_none_or(|t| t > now)
                    && w.used + 1e-7 >= 100.0 - f64::from(reserve)
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn weekly_model_reserve_does_not_block_other_models() {
        let data = [Snapshot {
            brain: "claude",
            windows: claude_rows(
                "Current week (Sonnet only): 95% used\nCurrent week (all models): 20% used",
            ),
            updated: Utc::now().timestamp(),
            account_id: String::new(), account_key: String::new(), account: String::new(),note: "",
        }];
        let sonnet = ("claude".into(), "claude-sonnet-5-5".into());
        assert!(reserved(&data, &sonnet, 5));
        assert!(!reserved(&data, &sonnet, 0));
        assert!(!reserved(&data, &("claude".into(), "opus".into()), 5));
    }
    #[test]
    fn subscription_windows_are_distinct_from_tokens_and_context() {
        let c = claude_rows("Current session: 0% used\nCurrent week (all models): 15% used · resets Dec 20 at 10:59am (Asia/Taipei)\nTop tools: 90% used");
        assert_eq!(c.len(), 2);
        assert!(c[1].reset_text.starts_with("Dec 20"));
        use chrono::TimeZone;
        let now = chrono::Local.with_ymd_and_hms(2026, 12, 14, 18, 0, 0).unwrap();
        let at = |y, mo, d, h, mi| chrono::Local.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap().timestamp();
        assert_eq!(claude_reset("Dec 20 at 10:59am (Asia/Taipei)", now), Some(at(2026, 12, 20, 10, 59)));
        assert_eq!(claude_reset("Dec 14 at 8:19pm (Asia/Taipei)", now), Some(at(2026, 12, 14, 20, 19)));
        assert_eq!(claude_reset("8pm (Asia/Taipei)", now), Some(at(2026, 12, 14, 20, 0)));
        assert_eq!(claude_reset("5:30am (Asia/Taipei)", now), Some(at(2026, 12, 15, 5, 30)), "只写时刻、已经过了：明天");
        assert_eq!(claude_reset("Jan 2 at 9am (Asia/Taipei)", now), Some(at(2027, 1, 2, 9, 0)), "12 月看到 1 月：明年");
        assert_eq!(claude_reset("Jan 3, 2027 at 11am (Asia/Taipei)", now), Some(at(2027, 1, 3, 11, 0)), "跨年时带年份");
        assert_eq!(claude_reset("soon", now), None);
        let x = codex_rows(
            &json!({"rateLimits":{"primary":{"usedPercent":64,"windowDurationMins":300,"resetsAt":123},"secondary":{"usedPercent":101,"windowDurationMins":10080}}}),
        );
        assert_eq!(x.len(), 1);
        assert_eq!(x[0].used, 64.);
        let windows = gemini_rows(&json!({"command":{"data":{"groups":[{"buckets":[
            {"id":"gemini-5h","window":"5h","remaining_fraction":0.25},
            {"id":"3p-weekly","window":"weekly","remaining_fraction":0},
            {"id":"gemini-weekly","window":"weekly"}]}]}}}));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].used, 75.);
        let mut data = vec![Snapshot {
            brain: "antigravity",
            windows,
            updated: Utc::now().timestamp(),
            account_id: String::new(), account_key: String::new(), account: String::new(),note: "",
        }];
        let model = ("antigravity".into(), "gemini-4-neon".into());
        assert!(!reserved(&data, &model, 10));
        assert!(reserved(&data, &model, 25));
        assert!(!reserved(&data, &("claude".into(), "opus".into()), 25));
        data[0].updated -= 400;
        assert!(!reserved(&data, &model, 25));
    }

    #[tokio::test]
    #[ignore = "queries installed clients for live subscription quotas"]
    async fn live_subscription_windows() {
        let rows = subscription_usage(true).await;
        for row in &rows {
            println!("{row:?}");
        }
        assert!(rows.iter().all(|s| s.windows.len() >= 2));
    }
}

pub fn gemini_empty(data:&[Snapshot])->bool{
    let now=Utc::now().timestamp();
    data.iter().filter(|s|s.brain=="antigravity"&&now-s.updated<360)
        .flat_map(|s|&s.windows).any(|w|w.group=="gemini"&&w.reset.is_none_or(|t|t>now)&&w.used>=100.)
}
