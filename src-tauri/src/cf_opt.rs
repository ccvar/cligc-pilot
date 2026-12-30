use crate::{cf, sites, AppState};
use serde_json::{json, Value};
use std::{fs, path::PathBuf, time::Duration};
use tauri::Manager;

/// 默认开启的几项。没有 Brotli：Cloudflare 2024-08 起废弃了这个设置和它的接口，非企业版默认就压缩
const BASE: &[&str] = &[
    "http2",
    "http3",
    "tls_1_3",
    "ipv6",
    "websockets",
    "early_hints",
];
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn disabled(s: &AppState) -> PathBuf {
    s.data_dir.join("cf-auto-disabled")
}
#[tauri::command]
pub fn cf_auto(state: tauri::State<'_, AppState>, enabled: Option<bool>) -> Result<bool, String> {
    let p = disabled(&state);
    match enabled {
        Some(false) => sites::write_atomic(&p, b"1")?,
        Some(true) if p.exists() => fs::remove_file(&p).map_err(|e| e.to_string())?,
        _ => {}
    }
    Ok(!p.exists())
}

async fn lookup(s: &AppState, site: &sites::Site) -> Result<(String, String, String), String> {
    let name = sites::normalize_domain(&site.domain)?;
    if name.is_empty() {
        return Err("等待绑定域名".into());
    }
    let mut conns = s.conns.list();
    conns.sort_by_key(|c| c.id != site.deploy.cf_conn_id);
    let mut err = "未找到活跃的同名 Zone，请检查域名、连接和 Zone 读取权限".to_string();
    for c in conns
        .iter()
        .filter(|c| c.kind == "cloudflare" && !c.account_id.is_empty())
    {
        let Ok(t) = crate::keychain::get_key(&c.id) else {
            continue;
        };
        let b = match cf::cf_get_query(
            &t,
            "/zones",
            &[
                ("name", &name),
                ("account.id", &c.account_id),
                ("status", "active"),
            ],
        )
        .await
        {
            Ok(b) => b,
            Err(e) => {
                err = e;
                continue;
            }
        };
        if let Some(z) = b["result"].as_array().and_then(|a| {
            a.iter().find(|z| {
                z["name"] == name && z["account"]["id"] == c.account_id && z["status"] == "active"
            })
        }) {
            if let Some(id) = z["id"]
                .as_str()
                .filter(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Ok((t, id.into(), c.account_id.clone()));
            }
        }
    }
    Err(err)
}

/// 新站自动优化最多试几次：没有同名域名、权限不够这类再试也没用的，不能每小时查一辈子
const AUTO_TRIES: u32 = 20;

/// 标记文件里记「下次什么时候试 已经试了几次」。返回 (这次该不该试, 试完写回的内容；None＝次数用完，不再试)
fn schedule(marker: &str, now: u64) -> (bool, Option<String>) {
    let mut parts = marker.split_whitespace();
    let next = parts.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let tries = parts.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0) + 1;
    if next > now {
        return (false, None);
    }
    // 间隔 1、2、3…最长 12 小时，20 次一共约 7 天，够域名接入生效
    (true, (tries < AUTO_TRIES).then(|| format!("{} {tries}", now + 3600 * u64::from(tries.min(12)))))
}

fn eligible(v: &Value, undo: bool) -> bool {
    v["editable"] == true && v["value"] == if undo { "on" } else { "off" }
}

async fn read(t: &str, id: &str, key: &str) -> Result<Value, String> {
    let b = cf::cf_get(t, &format!("/zones/{id}/settings/{key}")).await?;
    let v = &b["result"];
    if v["id"] != key || !v["value"].is_string() {
        return Err("设置格式不支持".into());
    }
    Ok(v.clone())
}

fn requested(action: &str, key: &str, vps: bool, keys: &[String]) -> bool {
    match action {
        "auto" => BASE.contains(&key),
        "apply" => (key != "always_online" || vps) && keys.iter().any(|k| k == key),
        "undo" => keys.iter().any(|k| k == key),
        _ => false,
    }
}

async fn run(
    s: &AppState,
    site_id: &str,
    action: &str,
    expected: &str,
    keys: &[String],
) -> Result<Value, String> {
    let _guard = LOCK.lock().await;
    let site = s.sites.get(site_id)?;
    let auto = action == "auto";
    let undo = action == "undo";
    let pending = s.sites.data_dir(site_id).join("cf-auto.pending");
    if auto && (!pending.exists() || disabled(s).exists()) {
        return Err("自动任务已取消".into());
    }
    let (t, id, account) = lookup(s, &site).await?;
    if !auto && action != "scan" && expected != id {
        return Err("Zone 已变化，请重新检测".into());
    }
    if undo && pending.exists() {
        fs::remove_file(&pending).map_err(|e| e.to_string())?;
    }
    let dir = s.data_dir.join("cf-restore").join(&id);
    let mut items = vec![];
    let mut failed = false;
    for key in BASE
        .iter()
        .copied()
        .chain(["always_online", "always_use_https"])
    {
        // Keep the request rate below the shared API budget during fleet scans.
        tokio::time::sleep(Duration::from_millis(320)).await;
        let file = dir.join(key);
        let mut row = json!({"key":key,"restore":file.is_file()});
        let result: Result<(), String> = async {
            let mut v = read(&t, &id, key).await?;
            // 上次写入时没收到回应：开成功了就补上恢复记录，没成功就清掉
            let unsure = file.with_extension("pending");
            if unsure.is_file() {
                if v["value"] == "off" {
                    fs::remove_file(&unsure).map_err(|e| e.to_string())?;
                } else {
                    fs::rename(&unsure, &file).map_err(|e| e.to_string())?;
                }
            }
            // 自动任务重试时，Pilot 开过、现在又是关着的，是你自己关的：不再打开
            let closed_by_user = auto && file.is_file();
            let requested = requested(action, key, site.deploy.mode == "vps", keys) && !closed_by_user;
            if requested && eligible(&v, undo) && (!undo || file.is_file()) {
                if auto && disabled(s).exists() {
                    return Err("自动配置已暂停".into());
                }
                let current = s.sites.get(site_id)?;
                if current.domain != site.domain
                    || current.deploy.mode != site.deploy.mode
                    || current.deploy.cf_conn_id != site.deploy.cf_conn_id
                {
                    return Err("站点已变更，请重新检测".into());
                }
                if !undo {
                    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                    sites::write_atomic(&file.with_extension("pending"), b"off")?;
                }
                let target = if undo { "off" } else { "on" };
                cf::cf_send(
                    &t,
                    reqwest::Method::PATCH,
                    &format!("/zones/{id}/settings/{key}"),
                    Some(json!({"value":target})),
                )
                .await?;
                if !undo {
                    fs::rename(file.with_extension("pending"), &file).map_err(|e| e.to_string())?;
                }
                v = read(&t, &id, key).await?;
                if v["value"] != target {
                    return Err("写入后复核未通过".into());
                }
                row["changed"] = json!(true);
            }
            if v["value"] == "off" && file.exists() && !auto {
                fs::remove_file(&file).map_err(|e| e.to_string())?;
            }
            row["restore"] = json!(file.exists() && eligible(&v, true));
            row["value"] = v["value"].clone();
            row["ready"] = json!(eligible(&v, false));
            Ok(())
        }
        .await;
        if let Err(e) = result {
            if BASE.contains(&key) {
                failed = true
            }
            row["error"] = json!(e);
            row["restore"] = json!(false);
        }
        items.push(row);
    }
    Ok(
        json!({"zone":id,"account":account,"domain":site.domain,"vps":site.deploy.mode=="vps","indexnow":!site.data.indexnow_key.is_empty(),"items":items,"failed":failed}),
    )
}

#[tauri::command]
pub async fn cf_optimize(
    state: tauri::State<'_, AppState>,
    site_id: String,
    action: String,
    zone: String,
    keys: Vec<String>,
) -> Result<Value, String> {
    if !matches!(action.as_str(), "scan" | "apply" | "undo") {
        return Err("未知操作".into());
    }
    run(&state, &site_id, &action, &zone, &keys).await
}

pub fn start(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        let s = app.state::<AppState>();
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            if disabled(&s).exists() {
                continue;
            }
            for site in s.sites.list() {
                let marker = s.sites.data_dir(&site.id).join("cf-auto.pending");
                if !marker.is_file() || site.domain.is_empty() || disabled(&s).exists() {
                    continue;
                }
                let (due, next) = schedule(&fs::read_to_string(&marker).unwrap_or_default(), crate::now_secs());
                if !due {
                    continue;
                }
                let last_try = next.is_none();
                if let Some(n) = next {
                    let _ = sites::write_atomic(&marker, n.as_bytes());
                }
                match run(&s, &site.id, "auto", "", &[]).await {
                    Ok(v) if v["failed"] == false => {
                        let _ = fs::remove_file(marker);
                    }
                    _ if last_try => {
                        let _ = fs::remove_file(marker);
                    }
                    _ => {}
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn policy_boundaries() {
        let all = vec![
            "always_online".to_string(),
            "always_use_https".to_string(),
            "http3".to_string(),
        ];
        assert!(!requested("scan", "http3", true, &all));
        assert!(requested("auto", "http3", false, &[]));
        assert!(!requested("auto", "always_online", true, &all));
        assert!(!requested("auto", "always_use_https", false, &all));
        assert!(!requested("apply", "always_online", false, &all));
        assert!(requested("apply", "always_online", true, &all));
        assert!(!requested("apply", "ipv6", true, &all));
        assert!(requested("undo", "always_online", false, &all));
    }
    #[test]
    fn new_site_queue_respects_preference() {
        let temp = tempfile::tempdir().unwrap();
        let store = sites::SiteStore::new(temp.path());
        for enabled in [true, false] {
            if !enabled {
                fs::write(temp.path().join("cf-auto-disabled"), "1").unwrap();
            }
            let site=store.insert(serde_json::from_value(json!({"id":"","name":"test","source":"local","local_dir":enabled.to_string(),"created_at":1,"updated_at":1})).unwrap()).unwrap();
            assert_eq!(
                store.data_dir(&site.id).join("cf-auto.pending").exists(),
                enabled
            );
        }
    }
    #[test]
    fn auto_retries_back_off_and_give_up() {
        assert_eq!(schedule("0", 1000), (true, Some("4600 1".into())), "新站马上试");
        assert_eq!(schedule("4600 1", 2000), (false, None), "没到时间不试");
        assert_eq!(schedule("4600 1", 4600), (true, Some("11800 2".into())));
        assert_eq!(schedule("9 19", 10), (true, None), "最后一次，试完不再排");
        let (mut now, mut marker, mut n) = (0u64, "0".to_string(), 0);
        while let (true, next) = schedule(&marker, now) {
            n += 1;
            let Some(m) = next else { break };
            now = m.split(' ').next().unwrap().parse().unwrap();
            marker = m;
        }
        assert!(n == 20 && (5..9).contains(&(now / 86400)), "{n} 次，{} 天", now / 86400);
    }
    #[test]
    fn only_explicit_off() {
        assert!(eligible(&json!({"editable":true,"value":"off"}), false));
        assert!(!eligible(&json!({"editable":false,"value":"off"}), false));
        assert!(!eligible(&json!({"editable":true,"value":"zrt"}), false));
        assert!(eligible(&json!({"editable":true,"value":"on"}), true));
        assert!(!BASE.contains(&"always_online") && !BASE.contains(&"always_use_https"));
    }
}
