//! 模型清单：新模型不用发版就能出现在列表里。
//! - Claude：src/lib/models.json 随包自带一份，启动时和之后每天从 GitHub 上的同一个文件更新；取不到就用自带的 / 上次取到的。
//! - Codex、Grok：读它们自己维护在本机的 models_cache.json。
//! 在线清单只有名字、价格、能力这些数据，整份校验通过才用；这里只负责「列表里有什么」，不改任何已选的模型。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;
use tauri::Emitter;

const BUNDLED: &str = include_str!("../../src/lib/models.json");
const URL: &str = "https://raw.githubusercontent.com/ccvar/cligc-pilot/main/src/lib/models.json";
const MAX_BYTES: usize = 64 * 1024;
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const DAY: u64 = 86_400;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClaudeModel {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub sub: String,
    /// 支持 Fast：https://code.claude.com/docs/en/fast-mode
    #[serde(default)]
    pub fast: bool,
    /// 上下文窗口（token）；0＝不知道
    #[serde(default)]
    pub ctx: u64,
    /// 美元 / 百万 token：输入、输出、缓存读取、缓存写入（5 分钟）
    #[serde(default)]
    pub price: Option<[f64; 4]>,
    /// API 连接能选的思考等级（apiReasoningCapabilities.json 里没有的型号看这里）
    #[serde(default)]
    pub api_efforts: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Catalog {
    v: u32,
    /// 改一次加大一次：自带的和在线的谁新用谁
    rev: u64,
    pub claude: Vec<ClaudeModel>,
}

/// Codex / Grok 本机清单里的一个模型
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LocalModel {
    pub id: String,
    pub label: String,
    pub sub: String,
    pub efforts: Vec<String>,
    pub ctx: u64,
}

#[derive(Serialize)]
pub struct ModelLists {
    claude: Vec<ClaudeModel>,
    codex: Vec<LocalModel>,
    grok: Vec<LocalModel>,
}

/// 型号会作为 --model 的值传给客户端：只收字母开头的普通 ID
fn valid_id(id: &str) -> bool {
    id.len() <= 64
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}

fn valid_text(s: &str, max: usize) -> bool {
    s.chars().count() <= max && !s.chars().any(char::is_control)
}

fn parse(raw: &[u8]) -> Result<Catalog, String> {
    if raw.len() > MAX_BYTES {
        return Err("模型清单太大".into());
    }
    let c: Catalog = serde_json::from_slice(raw).map_err(|e| format!("模型清单格式不对：{e}"))?;
    if c.v != 1 {
        return Err(format!("不认识的模型清单版本：{}", c.v));
    }
    if c.claude.is_empty() || c.claude.len() > 60 {
        return Err("模型清单数量不对".into());
    }
    let mut seen = std::collections::HashSet::new();
    for m in &c.claude {
        let ok = valid_id(&m.id)
            && (m.id == "haiku" || m.id.starts_with("claude-"))
            && seen.insert(m.id.as_str())
            && !m.label.trim().is_empty()
            && valid_text(&m.label, 40)
            && valid_text(&m.sub, 80)
            && m.ctx <= 20_000_000
            && m.price.is_none_or(|p| p.iter().all(|v| v.is_finite() && *v > 0.0 && *v <= 1000.0))
            && m.api_efforts.iter().all(|e| EFFORTS.contains(&e.as_str()));
        if !ok {
            return Err(format!("模型清单里这一项不对：{}", m.id.chars().take(64).collect::<String>()));
        }
    }
    Ok(c)
}

fn slot() -> &'static RwLock<Arc<Catalog>> {
    static CURRENT: OnceLock<RwLock<Arc<Catalog>>> = OnceLock::new();
    CURRENT.get_or_init(|| RwLock::new(Arc::new(parse(BUNDLED.as_bytes()).expect("自带的 models.json 必须有效"))))
}

pub fn current() -> Arc<Catalog> {
    slot().read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// 比现在的旧就不用（升级应用后，自带的可能比上次取到的新）
fn newer(now: &Catalog, got: &Catalog) -> bool {
    got.rev >= now.rev && got != now
}

fn install(c: Catalog) -> bool {
    let mut g = slot().write().unwrap_or_else(|e| e.into_inner());
    let ok = newer(&g, &c);
    if ok {
        *g = Arc::new(c);
    }
    ok
}

/// 这个 Claude 型号在清单里的资料；带日期后缀的快照也算
pub fn claude(model: &str) -> Option<ClaudeModel> {
    current().claude.iter().find(|m| crate::api_reasoning::model_matches(model, &m.id)).cloned()
}

async fn fetch(url: &str) -> Result<Vec<u8>, String> {
    let mut resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?
        .get(url)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status() != reqwest::StatusCode::OK {
        return Err(format!("HTTP {}", resp.status()));
    }
    let mut raw = Vec::new();
    while let Some(part) = resp.chunk().await.map_err(|e| e.to_string())? {
        raw.extend_from_slice(&part);
        if raw.len() > MAX_BYTES {
            return Err("模型清单太大".into());
        }
    }
    Ok(raw)
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 先用上次取到的，再在后台更新。Codex / Grok 的清单由它们自己改写，每半小时让界面重读一次。
pub fn start(app: tauri::AppHandle, data_dir: &Path) {
    let cache = data_dir.join("model_catalog.json");
    if let Some(c) = std::fs::read(&cache).ok().and_then(|raw| parse(&raw).ok()) {
        install(c);
    }
    tauri::async_runtime::spawn(async move {
        let mut fetched_at = 0;
        loop {
            // 按时钟算而不是按 sleep 累计：电脑睡眠时计时会停
            if now().saturating_sub(fetched_at) >= DAY {
                match fetch(URL).await.and_then(|raw| parse(&raw).map(|c| (raw, c))) {
                    Ok((raw, c)) => {
                        fetched_at = now();
                        if install(c) {
                            let _ = crate::sites::write_atomic(&cache, &raw);
                        }
                    }
                    Err(e) => eprintln!("[models] 在线模型清单没取到，继续用现有的：{e}"),
                }
            }
            let _ = app.emit("models-changed", ());
            tokio::time::sleep(Duration::from_secs(1800)).await;
        }
    });
}

fn home_dir(var: &str, sub: &str) -> Option<PathBuf> {
    std::env::var_os(var).map(PathBuf::from).or_else(|| {
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(|h| PathBuf::from(h).join(sub))
    })
}

fn local(id: &str, name: Option<&str>, desc: Option<&str>, efforts: Vec<String>, ctx: Option<u64>) -> Option<LocalModel> {
    let clean = |s: &str, n: usize| s.chars().filter(|c| !c.is_control()).take(n).collect::<String>().trim().to_string();
    valid_id(id).then(|| LocalModel {
        id: id.into(),
        label: name.map(|n| clean(n, 40)).filter(|n| !n.is_empty()).unwrap_or_else(|| id.into()),
        sub: desc.map(|d| clean(d, 80)).unwrap_or_default(),
        efforts,
        ctx: ctx.unwrap_or(0),
    })
}

/// Codex 的 models_cache.json：只要它自己会显示的（visibility=list），顺序照它的
fn codex_models(v: &serde_json::Value) -> Vec<LocalModel> {
    let mut list: Vec<_> = v["models"].as_array().into_iter().flatten().filter(|m| m["visibility"] == "list").collect();
    list.sort_by_key(|m| m["priority"].as_i64().unwrap_or(i64::MAX));
    list.into_iter()
        .filter_map(|m| {
            let efforts = m["supported_reasoning_levels"].as_array().into_iter().flatten()
                .filter_map(|l| l["effort"].as_str().map(String::from)).collect();
            local(m["slug"].as_str()?, m["display_name"].as_str(), m["description"].as_str(), efforts, m["context_window"].as_u64())
        })
        .collect()
}

/// Grok 的 models_cache.json：{ "models": { id: { "info": {…} } } }，没有顺序，按版本号从新到旧排。
/// 只取名字和说明，不碰里面的 api_key 等字段。
fn grok_models(v: &serde_json::Value) -> Vec<LocalModel> {
    let version = |id: &str| -> Vec<u32> {
        id.trim_start_matches("grok-").split('-').next().unwrap_or("").split('.').filter_map(|p| p.parse().ok()).collect()
    };
    let mut list: Vec<_> = v["models"].as_object().into_iter().flatten()
        .filter(|(id, m)| id.starts_with("grok-") && m["info"]["hidden"] != true)
        .filter_map(|(id, m)| local(id, m["info"]["name"].as_str(), m["info"]["description"].as_str(), vec![], None))
        .collect();
    list.sort_by(|a, b| version(&b.id).cmp(&version(&a.id)).then(a.id.len().cmp(&b.id.len())).then(a.id.cmp(&b.id)));
    list
}

fn read_cache(dir: Option<PathBuf>, pick: fn(&serde_json::Value) -> Vec<LocalModel>) -> Vec<LocalModel> {
    dir.and_then(|d| std::fs::read(d.join("models_cache.json")).ok())
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .map(|v| pick(&v))
        .unwrap_or_default()
}

#[tauri::command]
pub async fn model_lists() -> Result<ModelLists, String> {
    tauri::async_runtime::spawn_blocking(|| ModelLists {
        claude: current().claude.clone(),
        codex: read_cache(home_dir("CODEX_HOME", ".codex"), codex_models),
        grok: read_cache(home_dir("GROK_HOME", ".grok"), grok_models),
    })
    .await
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn with(model: serde_json::Value) -> Result<Catalog, String> {
        parse(json!({ "v": 1, "rev": 1, "claude": [model] }).to_string().as_bytes())
    }

    #[test]
    fn rejects_anything_that_is_not_plain_model_data() {
        assert!(with(json!({ "id": "claude-next-6", "label": "Next 6", "future_field": 1 })).is_ok());
        for bad in [
            json!({ "id": "--dangerously-skip-permissions", "label": "x" }),
            json!({ "id": "claude-x --flag", "label": "x" }),
            json!({ "id": "gpt-6", "label": "x" }),
            json!({ "id": "claude-x", "label": "" }),
            json!({ "id": "claude-x", "label": "a\nb" }),
            json!({ "id": "claude-x", "label": "x", "price": [1, 2, 0, 3] }),
            json!({ "id": "claude-x", "label": "x", "price": [1, 2] }),
            json!({ "id": "claude-x", "label": "x", "api_efforts": ["ultra"] }),
        ] {
            assert!(with(bad.clone()).is_err(), "{bad}");
        }
        assert!(parse(br#"{"v":2,"rev":1,"claude":[{"id":"claude-x","label":"x"}]}"#).is_err());
        assert!(parse(br#"{"v":1,"rev":1,"claude":[]}"#).is_err());
        assert!(parse(&vec![b' '; MAX_BYTES + 1]).is_err());
        assert!(parse(b"<html>").is_err());
    }

    #[test]
    fn older_list_never_replaces_a_newer_one() {
        let at = |rev: u64, label: &str| Catalog { rev, ..with(json!({ "id": "claude-x", "label": label })).unwrap() };
        assert!(newer(&at(2, "a"), &at(3, "a")));
        assert!(newer(&at(2, "a"), &at(2, "b")));
        assert!(!newer(&at(2, "a"), &at(2, "a")));
        assert!(!newer(&at(2, "a"), &at(1, "b")));
    }

    #[test]
    fn reads_codex_and_grok_caches() {
        let codex = codex_models(&json!({ "models": [
            { "slug": "gpt-6-luna", "display_name": "GPT-6-Luna", "visibility": "list", "priority": 9, "context_window": 272000,
              "supported_reasoning_levels": [{ "effort": "low" }, { "effort": "max" }] },
            { "slug": "gpt-hidden", "visibility": "hide", "priority": 1 },
            { "slug": "--bad", "visibility": "list", "priority": 1 },
            { "slug": "gpt-7", "visibility": "list", "priority": 1 } ] }));
        assert_eq!(codex.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["gpt-7", "gpt-6-luna"]);
        assert_eq!(codex[1].efforts, ["low", "max"]);
        assert_eq!(codex[0].label, "gpt-7");
        let grok = grok_models(&json!({ "models": {
            "grok-4.7-build-fast": { "info": { "name": "Grok 4.7 Fast" } }, "grok-4.7": { "info": {} },
            "grok-4.10": { "info": {} }, "grok-4.6": { "info": { "hidden": true } }, "my-own": { "info": {} } } }));
        assert_eq!(grok.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["grok-4.10", "grok-4.7", "grok-4.7-build-fast"]);
        assert!(codex_models(&json!(null)).is_empty() && grok_models(&json!([])).is_empty());
    }

    /// 看本机真实的清单读出来是什么：cargo test --lib live_local_lists -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_local_lists() {
        println!("LISTS={}", serde_json::to_string(&model_lists().await.unwrap()).unwrap());
    }

    #[tokio::test]
    async fn fetches_over_http_and_refuses_errors_and_oversized_files() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let serve = |status: &'static str, body: Vec<u8>| async move {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/models.json", l.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut s, _) = l.accept().await.unwrap();
                let _ = s.read(&mut [0u8; 2048]).await;
                let _ = s.write_all(format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes()).await;
                let _ = s.write_all(&body).await;
            });
            url
        };
        let ok = fetch(&serve("200 OK", BUNDLED.as_bytes().to_vec()).await).await.unwrap();
        assert_eq!(parse(&ok).unwrap(), parse(BUNDLED.as_bytes()).unwrap());
        assert!(fetch(&serve("404 Not Found", b"404".to_vec()).await).await.is_err());
        assert!(fetch(&serve("200 OK", vec![b' '; MAX_BYTES + 1]).await).await.is_err());
    }
}
