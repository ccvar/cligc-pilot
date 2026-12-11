//! Native API agent. Protocol transcripts are kept locally, never mixed with CLI sessions.
//! Only a confirmed Claude output-limit response can be regenerated once. Never
//! replay tools or automatically retry network failures / uncertain side effects.
use crate::agent::{RunRegistry, TurnEvent, TurnResult, TurnUsage};
use crate::api_execution::{ApiExecutionPolicy, StopReason};
use crate::api_profiles::{self, ApiProfile};
use crate::convo::ToolCall;
use crate::conns::Connection;
use crate::permit::{self, PermMode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tauri::ipc::Channel;

#[path = "api_agent_recovery.rs"]
mod recovery;
#[path = "api_agent_tools.rs"]
mod tool_runtime;
pub(crate) use tool_runtime::{executes_code, scoped_path};

const MAX_HISTORY_BYTES: usize = 2 * 1024 * 1024;
const MAX_STREAM_BYTES: usize = 8 * 1024 * 1024;
/// 跑一批工具之前估历史会涨多少：每个工具结果按这个数算（命令输出两路各最多 128 KiB，
/// 但绝大多数结果远小于此；估大了会提前拒跑，估小了由 shrink_tool_results 兜底）。
const TOOL_RESULT_ESTIMATE: usize = 64 * 1024;
const HISTORY_FULL: &str = "API 会话已达到本地上下文上限，请新建会话；未自动截断历史";
/// 等响应头 / 两个流事件之间最多等多久：模型长时间生成时 SSE 一直有块到，这里没字节才是真断了。
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// 一次请求的总上限：max_output_tokens 可到一百万，一口气生成几十分钟是正常的。
const STREAM_TOTAL_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
static ACTIVE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();


#[derive(Serialize, Deserialize)]
struct History {
    scope: String,
    protocol: String,
    system: String,
    /// Fingerprint of the effective system + tool schema used for Claude's
    /// retained reasoning. Legacy histories did not record this prefix.
    #[serde(default)]
    thinking_prefix: String,
    items: Vec<Value>,
    /// Set before side effects; cleared atomically with all recorded tool results.
    interrupted: bool,
    /// 最早有几张图已经换成一句说明（只增不减）：之后每次请求都按这个数发，历史前缀保持不变。
    #[serde(default)]
    images_skipped: usize,
}

/// 去掉 `from` 之后（不含）助手消息里的思考块：前面的内容变了，之后的思考签名都不再有效。
/// 只去后面的、留前面的——前面那些的前缀没变，签名仍然有效。
fn strip_thinking_after(items: &mut Vec<Value>, from: Option<usize>) -> usize {
    let mut removed = 0;
    let mut index = 0;
    items.retain_mut(|item| {
        let here = index;
        index += 1;
        if from.is_some_and(|f| here <= f) || item["role"] != "assistant" {
            return true;
        }
        let Some(blocks) = item["content"].as_array_mut() else {
            return true;
        };
        let before = blocks.len();
        blocks.retain(|block| {
            !matches!(
                block["type"].as_str(),
                Some("thinking" | "redacted_thinking")
            )
        });
        removed += before - blocks.len();
        // Do not send an empty assistant turn after removing thinking-only
        // output. Later reasoning was removed as well, avoiding a gap.
        before == blocks.len() || !blocks.is_empty()
    });
    removed
}

impl History {
    fn prepare_thinking_prefix(&mut self, system: &str, definitions: &[Value]) -> usize {
        if self.protocol != "anthropic_messages" {
            return 0;
        }
        let prefix = format!(
            "{:x}",
            Sha256::digest(json!([system, definitions]).to_string().as_bytes())
        );
        if self.thinking_prefix == prefix {
            return 0;
        }
        // A changed prefix invalidates every later reasoning block. Old
        // versions never saved the effective prompt, so migrate them once too.
        // Preserve all user text, tool calls and results; never replay a tool.
        let removed = strip_thinking_after(&mut self.items, None);
        self.thinking_prefix = prefix;
        removed
    }

    /// 图多了要多放掉几张最早的：被换成说明的那张图之后的思考签名都失效了（前缀变了），
    /// 先把它们去掉，再记下放掉了几张。返回去掉的思考块数；没有新放掉的图时什么都不改。
    fn prepare_image_skip(&mut self) -> usize {
        let want = image_skip(&image_sizes(&self.items)).max(self.images_skipped);
        if want <= self.images_skipped {
            return 0;
        }
        // 工具循环中途不放图：最后一条助手消息（带 tool_use）的思考块必须原样跟着
        // tool_result 一起发回去，改了前面的图就得去掉它，API 会报
        // "a final assistant message must start with a thinking block"。等这轮结束、
        // 下一条用户消息进来再放。
        if self.protocol == "anthropic_messages" && ends_with_tool_result(&self.items) {
            return 0;
        }
        let first = image_item(&self.items, self.images_skipped);
        self.images_skipped = want;
        if self.protocol != "anthropic_messages" {
            return 0;
        }
        match first {
            Some(at) => strip_thinking_after(&mut self.items, Some(at)),
            None => 0,
        }
    }
}

/// 历史是否停在一组工具结果上（正处于工具循环中途）。
fn ends_with_tool_result(items: &[Value]) -> bool {
    items.last().is_some_and(|item| {
        item["role"] == "user"
            && item["content"]
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"))
    })
}

/// 第 `nth` 张图（从 0 数，按历史顺序）在哪条消息里。
fn image_item(items: &[Value], nth: usize) -> Option<usize> {
    let mut seen = 0;
    for (i, item) in items.iter().enumerate() {
        let n = image_sizes(std::slice::from_ref(item)).len();
        if seen + n > nth {
            return Some(i);
        }
        seen += n;
    }
    None
}

struct SessionGuard(String);
impl SessionGuard {
    fn lock(key: String) -> Result<Self, String> {
        if !ACTIVE
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(key.clone())
        {
            return Err("这个 API 会话正在执行，请等待当前回合结束".into());
        }
        Ok(Self(key))
    }
}
impl Drop for SessionGuard {
    fn drop(&mut self) {
        ACTIVE.get().unwrap().lock().unwrap().remove(&self.0);
    }
}

fn scope(
    conn: &Connection,
    work_dir: &Path,
    profile: &ApiProfile,
    model: &str,
    conversation_id: &str,
) -> String {
    let material = json!([
        conn.id,
        conn.kind,
        work_dir,
        profile.id,
        profile.protocol,
        profile.base_url,
        model,
        conversation_id
    ]);
    format!("{:x}", Sha256::digest(material.to_string().as_bytes()))
}

fn session_id(session_ref: &str, _is_first: bool) -> Result<String, String> {
    // The conversation store seeds this before starting a first API turn. Keep
    // that ID even on the first turn so process crashes cannot lose the link to
    // a transcript which has already started executing side effects.
    if session_ref.is_empty() {
        return Ok(uuid::Uuid::new_v4().to_string());
    }
    let id = session_ref
        .strip_prefix("api:")
        .ok_or("API 会话标识不匹配，请新建会话")?;
    uuid::Uuid::parse_str(id).map_err(|_| "API 会话标识无效")?;
    Ok(id.to_string())
}

fn ensure_new_history(path: &Path) -> Result<(), String> {
    if path
        .try_exists()
        .map_err(|e| format!("检查 API 会话历史失败：{e}"))?
    {
        return Err("此 API 会话已开始过，不能以首轮方式覆盖历史。请核对执行记录后新建会话".into());
    }
    Ok(())
}

fn save_history(path: &Path, history: &History) -> Result<(), String> {
    let body = serde_json::to_vec(history).map_err(|e| e.to_string())?;
    if body.len() > MAX_HISTORY_BYTES {
        return Err(HISTORY_FULL.into());
    }
    std::fs::create_dir_all(path.parent().ok_or("会话目录无效")?).map_err(|e| e.to_string())?;
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    use std::io::Write;
    let mut file = opts
        .open(&temp)
        .map_err(|e| format!("保存 API 会话失败：{e}"))?;
    file.write_all(&body)
        .and_then(|_| file.sync_all())
        .map_err(|e| e.to_string())?;
    std::fs::rename(&temp, path).map_err(|e| format!("替换 API 会话失败：{e}"))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_turn(
    registry: RunRegistry,
    conn: Connection,
    work_dir: String,
    profile_id: String,
    model: String,
    effort: String,
    mode: PermMode,
    data_dir: PathBuf,
    lease: Option<&crate::bridge::Lease>,
    session_ref: String,
    is_first: bool,
    system: Option<String>,
    message: String,
    turn_id: String,
    channel: Channel<TurnEvent>,
    site_key: String,
    policy: ApiExecutionPolicy,
) -> TurnResult {
    let mut result = TurnResult {
        ok: false,
        text: String::new(),
        tools: vec![],
        error: String::new(),
        session_ref: session_ref.clone(),
        usage: None,
        limit_reset: None,
    };
    let (_canceled, mut stop) = registry.register(&turn_id);
    let operation = execute(
            &conn,
            &work_dir,
            &profile_id,
            &model,
            &effort,
            mode,
            &data_dir,
            lease,
            &session_ref,
            is_first,
            system,
            &message,
            &turn_id,
            &channel,
            &site_key,
            &mut result,
            &policy,
    );
    let outcome = tokio::select! { out = operation => out, _ = &mut stop => Err("已停止；已执行的操作不会自动重试".into()) };
    registry.unregister(&turn_id);
    permit::sweep_conv(&data_dir.join("permit/pending"), &turn_id);
    result.ok = outcome.is_ok();
    result.error = outcome.err().unwrap_or_default();
    if !result.ok {
        result.limit_reset = crate::agent::detect_usage_limit(&result.error);
    }
    result.text = result.text.trim().to_string();
    let _ = channel.send(TurnEvent::Done {
        ok: result.ok,
        error: result.error.clone(),
    });
    result
}

#[allow(clippy::too_many_arguments)]
async fn execute(
    conn: &Connection,
    work_dir: &str,
    profile_id: &str,
    model: &str,
    effort: &str,
    mode: PermMode,
    data_dir: &Path,
    lease: Option<&crate::bridge::Lease>,
    session_ref: &str,
    is_first: bool,
    system: Option<String>,
    message: &str,
    turn_id: &str,
    channel: &Channel<TurnEvent>,
    site_key: &str,
    result: &mut TurnResult,
    policy: &ApiExecutionPolicy,
) -> Result<(), String> {
    policy.check_boundary(0).map_err(|stop| stop.to_string())?;
    let loaded = api_profiles::load_enabled(data_dir, profile_id)?;
    let profile = &loaded.profile;
    let model = if model.trim().is_empty() {
        &profile.default_model
    } else {
        model
    };
    if model.trim().is_empty() {
        return Err("请先为 API 服务选择模型".into());
    }
    if !profile.models.iter().any(|m| m == model) {
        return Err("该模型已不在此 API 服务中，请重新选择模型".into());
    }
    // Reject stale/unsupported explicit selections before creating or appending
    // a transcript. Never display an effort while silently using a default.
    crate::api_reasoning::validate(&profile.protocol, model, effort)?;
    let work = std::fs::canonicalize(work_dir).map_err(|e| format!("工作目录不可用：{e}"))?;
    let id = session_id(session_ref, is_first)?;
    let scope = scope(conn, &work, profile, model, turn_id);
    let path = data_dir
        .join("api-sessions")
        .join(&scope)
        .join(format!("{id}.json"));
    let _guard = SessionGuard::lock(path.to_string_lossy().into_owned())?;
    let tools = tool_runtime::Tools::new(
        conn,
        &work,
        data_dir,
        mode,
        turn_id,
        lease,
        site_key,
    )?
    .with_vision(profile.protocol != "openai_chat");
    let mut history = if !is_first && !session_ref.is_empty() {
        let raw = std::fs::read(&path).map_err(|_| "无法恢复此 API 会话（工作区、接口或模型可能已变化），请新建会话；不会借用其他工作区历史".to_string())?;
        if raw.len() > MAX_HISTORY_BYTES {
            return Err("API 会话历史超过安全上限".into());
        }
        let mut value: History =
            serde_json::from_slice(&raw).map_err(|_| "API 会话历史损坏，未自动覆盖".to_string())?;
        if value.scope != scope || value.protocol != profile.protocol {
            return Err("API 会话归属不匹配".into());
        }
        if value.interrupted {
            // Older versions kept this flag until final assistant text, even
            // when every tool result was already durable. Recover only after
            // validating the ENTIRE transcript, never from a flag alone.
            if !recovery::can_resume_legacy(&value.protocol, &value.items) {
                return Err(
                    "上一回合有工具执行结果未确认。为避免重复发布或重复写入，请核对执行记录后新建会话"
                        .into(),
                );
            }
            value.interrupted = false;
            save_history(&path, &value)?;
        }
        value
    } else {
        ensure_new_history(&path)?;
        History {
            scope,
            protocol: profile.protocol.clone(),
            system: system.unwrap_or_default(),
            thinking_prefix: String::new(),
            items: vec![],
            interrupted: false,
            images_skipped: 0,
        }
    };
    history
        .items
        .push(json!({"role":"user", "content":message}));
    save_history(&path, &history)?;
    result.session_ref = format!("api:{id}");
    execute_model_loop_with_policy(
        profile,
        model,
        effort,
        &loaded.api_key,
        &tools,
        &mut history,
        &path,
        channel,
        site_key,
        result,
        policy,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(dead_code))]
async fn execute_model_loop(
    profile: &ApiProfile,
    model: &str,
    effort: &str,
    api_key: &str,
    tools: &tool_runtime::Tools<'_>,
    history: &mut History,
    path: &Path,
    channel: &Channel<TurnEvent>,
    site_key: &str,
    result: &mut TurnResult,
) -> Result<(), String> {
    execute_model_loop_with_policy(
        profile,
        model,
        effort,
        api_key,
        tools,
        history,
        path,
        channel,
        site_key,
        result,
        &ApiExecutionPolicy::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_model_loop_with_policy(
    profile: &ApiProfile,
    model: &str,
    effort: &str,
    api_key: &str,
    tools: &tool_runtime::Tools<'_>,
    history: &mut History,
    path: &Path,
    channel: &Channel<TurnEvent>,
    site_key: &str,
    result: &mut TurnResult,
    policy: &ApiExecutionPolicy,
) -> Result<(), String> {
    execute_model_loop_inner(
        profile, model, effort, api_key, tools, history, path, channel, site_key, result, policy,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_model_loop_inner(
    profile: &ApiProfile,
    model: &str,
    effort: &str,
    api_key: &str,
    tools: &tool_runtime::Tools<'_>,
    history: &mut History,
    path: &Path,
    channel: &Channel<TurnEvent>,
    site_key: &str,
    result: &mut TurnResult,
    policy: &ApiExecutionPolicy,
) -> Result<(), String> {
    policy.check_boundary(0).map_err(|stop| stop.to_string())?;
    let instructions = format!("{}\n\n{}", history.system, tools.instructions());
    let definitions = tools.definitions();
    let removed_thinking = history.prepare_thinking_prefix(&instructions, &definitions);
    // Commit the migration before any request. A failed request or restart must
    // never resurrect the old, invalid blocks or change the already-sent prefix.
    save_history(path, history)?;
    if removed_thinking > 0 {
        let _ = channel.send(TurnEvent::Activity {
            activity_id: "api-thinking-migration".into(),
            label: "已兼容旧会话的思考历史".into(),
            detail: "运行说明已更新，已移除旧思考签名；正文、工具调用和执行结果完整保留".into(),
            error: String::new(),
            status: "completed".into(),
            kind: "reasoning".into(),
            phase: "继续原会话".into(),
            current: None,
            total: None,
        });
    }
    let client = api_profiles::http_client()?;
    let mut recovered = false;
    let mut retry_pending = false;
    // 按进展判断要不要停：原地打转、连续失败才停（见 api_execution）
    let mut guard = crate::api_execution::ProgressGuard::default();
    for request_index in 0..policy.max_requests {
        policy
            .check_boundary(request_index)
            .map_err(|stop| stop.to_string())?;
        // 文字部分（图片只算引用）不超过 2 MB；看过的图片不会撑爆请求：只带最近的，更早的换成一句说明（见 image_skip）
        let text_body = request_body_with(profile, model, effort, &instructions, &history.items, &definitions, None)?;
        let mut body = serde_json::to_vec(&text_body).map_err(|e| e.to_string())?;
        if body.len() > MAX_HISTORY_BYTES {
            return Err("上下文已达到安全上限，请新建会话；未自动丢弃历史".into());
        }
        // 历史里有图才需要再组一遍请求（把引用换成图片块）；没图时上面量过大小的那份就是要发的
        if !image_sizes(&history.items).is_empty() {
            // 这次要多放掉几张旧图：先去掉之后失效的思考签名并存盘，再按记下的张数发
            let before = history.images_skipped;
            history.prepare_image_skip();
            if history.images_skipped != before {
                save_history(path, history)?;
            }
            let with_images = request_body_with(
                profile,
                model,
                effort,
                &instructions,
                &history.items,
                &definitions,
                Some(history.images_skipped),
            )?;
            body = serde_json::to_vec(&with_images).map_err(|e| e.to_string())?;
        }
        let text_checkpoint = result.text.len();
        let reply = stream_request_bytes(&client, profile, api_key, body, |delta| {
            let safe = tool_runtime::redact(delta, &[api_key, site_key]);
            result.text.push_str(&safe);
            let _ = channel.send(TurnEvent::Delta { text: safe });
        })
        .await
        .map_err(|e| tool_runtime::redact(&e, &[api_key, site_key]))?;
        add_usage(&mut result.usage, &reply.usage);
        if reply.output_limited {
            // A confirmed terminal max_tokens response cannot run ANY tools,
            // even complete-looking calls preceding a clipped JSON block.
            // Keep its billed usage, but neither its text nor arguments enter
            // model history. The next request includes all prior tool results.
            result.text.truncate(text_checkpoint);
            let _ = channel.send(TurnEvent::TextReset {
                text: result.text.clone(),
            });
            if recovered {
                let error = format!("Claude 单次输出达到 {} token 上限（max_tokens），自动恢复一次后仍未完成。已保存此前完整工具结果；可在设置 → API 服务 → 高级设置提高单次最大输出 token，或要求分文件、分步骤生成后继续，无需重建会话。", profile.max_output_tokens);
                let _ = channel.send(TurnEvent::Activity {
                    activity_id: "api-output-recovery".into(),
                    label: "输出恢复未完成".into(),
                    detail: "已保留此前完整工具结果".into(),
                    error: error.clone(),
                    status: "failed".into(),
                    kind: "reasoning".into(),
                    phase: String::new(),
                    current: None,
                    total: None,
                });
                return Err(error);
            }
            recovered = true;
            retry_pending = true;
            // Append the recovery hint instead of editing system: Claude binds
            // signatures to the entire preceding prefix, including system.
            history.items.push(json!({"role":"user", "content":"Pilot 输出恢复提示：本轮有回复因输出上限被截断，该回复中的工具调用均未执行、未写入历史。请根据现有完整工具结果继续下一步，不要重做已经完成的操作。保持回复简短，一次只生成一个较小文件或一个步骤，避免在单次工具参数中放入整个项目。"}));
            save_history(path, history)?;
            let _ = channel.send(TurnEvent::Activity {
                activity_id: "api-output-recovery".into(),
                label: "输出达到上限，正在恢复".into(),
                detail: format!(
                    "按原上限 {} token 重新生成一次；不会重放此前工具操作",
                    profile.max_output_tokens
                ),
                error: String::new(),
                status: "running".into(),
                kind: "reasoning".into(),
                phase: "缩短输出，分步骤继续".into(),
                current: None,
                total: None,
            });
            continue;
        }
        if retry_pending {
            retry_pending = false;
            let _ = channel.send(TurnEvent::Activity {
                activity_id: "api-output-recovery".into(),
                label: "输出恢复完成".into(),
                detail: "继续处理当前回复；此前工具结果已保留".into(),
                error: String::new(),
                status: "completed".into(),
                kind: "reasoning".into(),
                phase: "输出恢复完成".into(),
                current: None,
                total: None,
            });
        }
        let calls = reply.calls()?;
        if calls
            .iter()
            .any(|call| recorded_call_id(&profile.protocol, &history.items, &call.id))
        {
            return Err(
                "模型返回了已记录的工具调用 ID，已阻止重复执行；请核对执行记录后继续".into(),
            );
        }
        let before_reply = history.items.len();
        history.items.extend(reply.items);
        if calls.is_empty() {
            history.interrupted = false;
            save_history(&path, &history)?;
            return Ok(());
        }
        // 先估这批工具跑完历史会有多大（现在的 + 这条回复里的调用参数 + 每个结果按上限估）。超了就一个都不跑：
        // 不然工具跑了、结果却存不下，历史停在「有调用没结果」上，之后每轮都只能报错让人新建会话
        if serialized_len(history)? + calls.len() * TOOL_RESULT_ESTIMATE > MAX_HISTORY_BYTES {
            history.items.truncate(before_reply);
            return Err("上下文已到上限，请新建会话；这次要执行的工具都没有运行".into());
        }
        history.interrupted = true;
        save_history(&path, &history)?;
        let mut outputs = Vec::new();
        let mut stuck: Option<StopReason> = None;
        for call in calls {
            let detail = tool_runtime::redact(&call.arguments.to_string(), &[api_key, site_key]);
            let at = crate::convo::utf16_len(&result.text);
            result.tools.push(ToolCall { label: call.name.clone(), detail: detail.clone(), at });
            let _ = channel.send(TurnEvent::Tool {
                label: call.name.clone(),
                detail: detail.clone(),
            });
            activity(channel, &call.id, &call.name, &detail, "running", "");
            let mut output = tools.execute(&call.name, &call.arguments).await;
            // view_image：压缩一份存进会话目录，历史里只记引用，发请求时才展开（历史文件有大小上限）
            let mut image = None;
            if let Some(src) = output.as_ref().ok().and_then(|v| v["image_file"].as_str()).map(str::to_string) {
                output = match prepare_image(Path::new(&src), &path.with_extension("images")) {
                    Ok((marker, w, h)) => {
                        image = Some(marker);
                        // 带上文件的修改时间和大小：截图到同一个文件再看，进展判断看得出不是原地打转
                        let meta = std::fs::metadata(&src).ok();
                        Ok(json!({"opened": src, "width": w, "height": h,
                            "modified": meta.as_ref().map(tool_runtime::modified_ms).unwrap_or(0),
                            "size": meta.map(|m| m.len()).unwrap_or(0)}))
                    }
                    Err(e) => Err(e),
                };
            }
            let failed = output
                .as_ref()
                .map(|v| v["success"] == false)
                .unwrap_or(true);
            let output = match output {
                Ok(value) => value,
                Err(error) => json!({"error":error}),
            };
            let safe = tool_runtime::redact(&output.to_string(), &[api_key, site_key]);
            activity(
                channel,
                &call.id,
                &call.name,
                &detail,
                if failed { "failed" } else { "completed" },
                if failed { &safe } else { "" },
            );
            if stuck.is_none() {
                stuck = guard.observe(&call.name, &call.arguments, &safe, failed).err();
            }
            outputs.push((call.id, safe, failed, image));
        }
        let results_from = history.items.len();
        append_tool_outputs_with_images(&profile.protocol, &mut history.items, outputs)?;
        // Clear only alongside all results in the same atomic write. A crash
        // mid-batch or failed save leaves the on-disk flag true, so unfinished
        // side effects remain blocked rather than being replayed.
        history.interrupted = false;
        let mut saved = save_history(path, history);
        // 结果比估的还大、存不下：把这批结果截短也要存下来（并注明），不能留着「有调用没结果」的死局
        for cap in [8000, 1000, 100] {
            if saved.as_ref().err().is_none_or(|e| e != HISTORY_FULL) || !shrink_tool_results(&mut history.items, results_from, cap) {
                break;
            }
            saved = save_history(path, history);
        }
        saved?;
        // 这一批的结果都已存好再停：继续时 AI 能看到，不会重做
        if let Some(stop) = stuck {
            return Err(stop.to_string());
        }
    }
    Err(StopReason::RequestBudget {
        limit: policy.max_requests,
    }
    .to_string())
}

/// 历史存成文件有多大（和 save_history 量的是同一份）。
fn serialized_len(history: &History) -> Result<usize, String> {
    serde_json::to_vec(history).map(|b| b.len()).map_err(|e| e.to_string())
}

/// 工具结果太大、历史存不下时，把 `from` 之后的结果正文截到 `cap` 个字符并注明（三种协议的结果形状都认）。
/// 返回有没有改到东西；没有就说明不是结果大，截了也没用。
fn shrink_tool_results(items: &mut [Value], from: usize, cap: usize) -> bool {
    const NOTE: &str = "…（结果过长，为了把这一轮存下来已截短；需要时重新查看）";
    let mut changed = false;
    let mut cut = |s: &mut Value| {
        let Some(text) = s.as_str() else { return };
        // 上一轮已经截过的：只看正文长度，同样的上限不再重复截
        let text = text.strip_suffix(NOTE).unwrap_or(text);
        if text.chars().count() <= cap {
            return;
        }
        let short: String = text.chars().take(cap).collect();
        *s = json!(format!("{short}{NOTE}"));
        changed = true;
    };
    for item in items.iter_mut().skip(from) {
        if item["type"] == "function_call_output" {
            cut(&mut item["output"]);
        } else if item["role"] == "tool" {
            cut(&mut item["content"]);
        } else if item["role"] == "user" {
            let Some(blocks) = item["content"].as_array_mut() else { continue };
            for block in blocks.iter_mut().filter(|b| b["type"] == "tool_result") {
                if block["content"].is_string() {
                    cut(&mut block["content"]);
                } else if let Some(parts) = block["content"].as_array_mut() {
                    for part in parts.iter_mut().filter(|p| p["type"] == "text") {
                        cut(&mut part["text"]);
                    }
                }
            }
        }
    }
    changed
}

fn activity(
    channel: &Channel<TurnEvent>,
    id: &str,
    name: &str,
    detail: &str,
    status: &str,
    error: &str,
) {
    let _ = channel.send(TurnEvent::Activity {
        activity_id: format!("api-{id}"),
        label: name.into(),
        detail: detail.into(),
        error: error.into(),
        status: status.into(),
        kind: "tool".into(),
        phase: String::new(),
        current: None,
        total: None,
    });
}

#[cfg(test)]
fn request_body(
    profile: &ApiProfile,
    model: &str,
    effort: &str,
    system: &str,
    items: &[Value],
    definitions: &[Value],
) -> Result<Value, String> {
    request_body_with(profile, model, effort, system, items, definitions, Some(image_skip(&image_sizes(items))))
}

/// images=None：图片保持引用（只用来量文字部分有多大）；Some(n)：换成图片块，最早的 n 张只留一句说明。
fn request_body_with(
    profile: &ApiProfile,
    model: &str,
    effort: &str,
    system: &str,
    items: &[Value],
    definitions: &[Value],
    images: Option<usize>,
) -> Result<Value, String> {
    let expanded = match images { Some(skip) => expand_images(&profile.protocol, items, skip), None => items.to_vec() };
    let items = expanded.as_slice();
    let tools: Vec<Value> = definitions.iter().map(|d| match profile.protocol.as_str() {
        "openai_responses" => json!({"type":"function","name":d["name"],"description":d["description"],"parameters":d["parameters"],"strict":false}),
        "anthropic_messages" => json!({"name":d["name"],"description":d["description"],"input_schema":d["parameters"]}),
        _ => json!({"type":"function","function":d}),
    }).collect();
    let mut body = match profile.protocol.as_str() {
        "openai_responses" => {
            json!({"model":model,"instructions":system,"input":items,"tools":tools,
            "stream":true,"store":false,"include":["reasoning.encrypted_content"],"max_output_tokens":profile.max_output_tokens})
        }
        "anthropic_messages" => {
            // 提示缓存：在对话最后一条打一个断点，工具定义、system 和之前的历史都作为前缀缓存。
            // 工具循环里每一步都会重发整段历史，不加缓存每一步都按全价计入（一轮计划能到上百万输入 token）。
            json!({"model":model,"system":system,"messages":with_cache_breakpoint(items),"tools":tools,
            "stream":true,"max_tokens":profile.max_output_tokens})
        }
        "openai_chat" => {
            let mut messages = vec![json!({"role":"system","content":system})];
            messages.extend_from_slice(items);
            let mut body = json!({"model":model,"messages":messages,"tools":tools,"stream":true,
                "stream_options":{"include_usage":true}});
            // Modern OpenAI reasoning models reject the legacy max_tokens key.
            // Keep the configured cap; unrelated compatible endpoints retain
            // the existing parameter rather than inheriting an unknown schema.
            let limit_key = if crate::api_reasoning::uses_chat_completion_tokens(model) {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            body[limit_key] = json!(profile.max_output_tokens);
            body
        }
        _ => return Err("此 API 协议不受支持，未自动改用其他协议".into()),
    };
    crate::api_reasoning::apply(&profile.protocol, model, effort, &mut body)?;
    Ok(body)
}

/// 给最后一条消息的最后一个内容块打缓存断点。只动数组内容（工具循环里最后一条总是 tool_result），
/// 字符串内容原样发，不改写历史的形状；思考块不能打，跳过。
fn with_cache_breakpoint(items: &[Value]) -> Vec<Value> {
    let mut items = items.to_vec();
    let Some(last) = items.last_mut() else { return items };
    if let Some(block) = last["content"].as_array_mut().and_then(|a| a.last_mut()) {
        if !matches!(block["type"].as_str(), Some("thinking" | "redacted_thinking")) && block.is_object() {
            block["cache_control"] = json!({"type":"ephemeral"});
        }
    }
    items
}

#[cfg(test)]
fn append_tool_outputs(
    protocol: &str,
    items: &mut Vec<Value>,
    outputs: Vec<(String, String, bool)>,
) -> Result<(), String> {
    append_tool_outputs_with_images(protocol, items, outputs.into_iter().map(|(a, b, c)| (a, b, c, None)).collect())
}

/// 工具结果写进历史。带图的（view_image）：Anthropic 把图放进这条 tool_result；
/// OpenAI Responses 的 function_call_output 只收文字，图随后作为一条用户消息补上。
fn append_tool_outputs_with_images(
    protocol: &str,
    items: &mut Vec<Value>,
    outputs: Vec<(String, String, bool, Option<Value>)>,
) -> Result<(), String> {
    match protocol {
        "openai_responses" => {
            let mut images = vec![];
            for (id, output, _, image) in outputs {
                items.push(json!({"type":"function_call_output","call_id":id,"output":output}));
                if let Some(img) = image {
                    images.push(img);
                }
            }
            for img in images {
                items.push(json!({"role":"user","content":[{"type":"input_text","text":"（view_image 打开的图片）"}, img]}));
            }
        }
        "anthropic_messages" => items.push(json!({"role":"user","content":outputs.into_iter().map(|(id,output,error,image)| match image {
            Some(img) => json!({"type":"tool_result","tool_use_id":id,"content":[{"type":"text","text":output}, img],"is_error":error}),
            None => json!({"type":"tool_result","tool_use_id":id,"content":output,"is_error":error}),
        }).collect::<Vec<_>>()})),
        "openai_chat" => items.extend(outputs.into_iter().map(|(id,output,_,_)| json!({"role":"tool","tool_call_id":id,"content":output}))),
        _ => return Err("不支持的 API 协议".into()),
    }
    Ok(())
}

/// 图片引用：`{"type":"pilot_image","file":…,"media_type":…}`。只存在历史里，发请求前由 expand_images 换成真正的图片块。
const IMAGE_MAX_EDGE: u32 = 1568;
const IMAGE_MAX_BYTES: u64 = 3_700_000;

/// 把 view_image 要看的图压缩一份存进会话目录，返回（引用, 宽, 高）。
/// macOS 用系统自带的 sips 缩到长边 1568、转 JPEG；其它平台原样复制，太大就让模型改截首屏。
fn prepare_image(src: &Path, dir: &Path) -> Result<(Value, u32, u32), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let id = uuid::Uuid::new_v4().to_string();
    let jpg = dir.join(format!("{id}.jpg"));
    let squeezed = cfg!(target_os = "macos")
        && std::process::Command::new("sips")
            .args(["-Z", &IMAGE_MAX_EDGE.to_string(), "-s", "format", "jpeg", "-s", "formatOptions", "80"])
            .arg(src)
            .arg("--out")
            .arg(&jpg)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        && jpg.is_file();
    let (file, media) = if squeezed {
        (jpg, "image/jpeg".to_string())
    } else {
        let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("png").to_ascii_lowercase();
        let media = match ext.as_str() { "jpg" | "jpeg" => "image/jpeg", "webp" => "image/webp", "gif" => "image/gif", _ => "image/png" };
        let dest = dir.join(format!("{id}.{ext}"));
        std::fs::copy(src, &dest).map_err(|e| format!("读取图片失败：{e}"))?;
        (dest, media.to_string())
    };
    let bytes = std::fs::read(&file).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > IMAGE_MAX_BYTES {
        let _ = std::fs::remove_file(&file);
        return Err("图片太大：截首屏（不要 --full-page），或把宽度设小一点再看".into());
    }
    let (w, h) = image_dims(&bytes).unwrap_or((0, 0));
    if w > 8000 || h > 8000 {
        let _ = std::fs::remove_file(&file);
        return Err(format!("图片尺寸 {w}×{h} 太大：截首屏或分段截再看"));
    }
    Ok((json!({"type":"pilot_image","file":file.to_string_lossy(),"media_type":media}), w, h))
}

/// PNG / JPEG 的宽高（只读文件头）。
fn image_dims(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() > 24 && b.starts_with(b"\x89PNG") {
        let be = |i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        return Some((be(16), be(20)));
    }
    if b.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2;
        while i + 9 < b.len() {
            if b[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = b[i + 1];
            let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
            if (0xC0..=0xCF).contains(&marker) && ![0xC4, 0xC8, 0xCC].contains(&marker) {
                let h = u16::from_be_bytes([b[i + 5], b[i + 6]]) as u32;
                let w = u16::from_be_bytes([b[i + 7], b[i + 8]]) as u32;
                return Some((w, h));
            }
            i += 2 + len;
        }
    }
    None
}

/// 一次请求最多带多少张图、多少字节（接口单次请求上限 32 MB、100 张图）。
/// 接口不记得上一轮，每次请求都要把历史重发一遍；截图大多只在看的那一两步有用（核对页面、找按钮），
/// 一直带着既占上下文、又每次都要计费（缓存命中也按一成算）。所以只带最近的，
/// 更早的换成一句说明（写明文件在哪，需要时 AI 重新查看），历史本身一张不丢。
const MAX_IMAGES: usize = 20;
/// 超过上限时一次放掉的张数：成批放，带上的图在一批里才变一次，前缀缓存不用每轮重建
const IMAGE_STEP: usize = 10;
const MAX_IMAGE_TOTAL: u64 = 24 * 1024 * 1024;

/// 历史里按时间顺序引用的每张图的文件大小。
fn image_sizes(items: &[Value]) -> Vec<u64> {
    fn walk(v: &Value, out: &mut Vec<u64>) {
        if v["type"] == "pilot_image" {
            out.push(v["file"].as_str().and_then(|f| std::fs::metadata(f).ok()).map(|m| m.len()).unwrap_or(0));
            return;
        }
        match v {
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(m) => m.values().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    items.iter().for_each(|v| walk(v, &mut out));
    out
}

/// 历史里引用了几张图、文件一共多大。
#[cfg(test)]
fn image_load(items: &[Value]) -> (usize, u64) {
    let s = image_sizes(items);
    (s.len(), s.iter().sum())
}

/// 这次请求要跳过最早的几张图：张数超过 MAX_IMAGES 时成批放掉，再按总字节放到不超过上限为止。
fn image_skip(sizes: &[u64]) -> usize {
    let n = sizes.len();
    let mut skip = if n > MAX_IMAGES { ((n - MAX_IMAGES - 1) / IMAGE_STEP + 1) * IMAGE_STEP } else { 0 };
    while skip < n && sizes[skip..].iter().sum::<u64>() > MAX_IMAGE_TOTAL {
        skip += 1;
    }
    skip.min(n)
}

/// 发请求前把历史里的图片引用换成各协议的图片块（文件不在了就换成一句说明）。
/// 图太多时最早的几张只留一句说明（image_skip），AI 需要的话可以重新查看那个文件。
fn expand_images(protocol: &str, items: &[Value], skip: usize) -> Vec<Value> {
    fn walk(protocol: &str, v: &mut Value, idx: &mut usize, skip: usize) {
        if v["type"] == "pilot_image" {
            let file = v["file"].as_str().unwrap_or("").to_string();
            let media = v["media_type"].as_str().unwrap_or("image/png").to_string();
            let anthropic = protocol == "anthropic_messages";
            let me = *idx;
            *idx += 1;
            if me < skip {
                let note = format!("（之前看过的一张图片，为了不超过接口的请求上限这次没有再附上：{file}；需要的话重新查看它）");
                *v = if anthropic { json!({"type":"text","text":note}) } else { json!({"type":"input_text","text":note}) };
                return;
            }
            *v = match std::fs::read(&file) {
                Ok(bytes) => {
                    use base64::Engine;
                    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
                    if anthropic {
                        json!({"type":"image","source":{"type":"base64","media_type":media,"data":data}})
                    } else {
                        json!({"type":"input_image","image_url":format!("data:{media};base64,{data}")})
                    }
                }
                Err(_) if anthropic => json!({"type":"text","text":"（这张图片的文件已不在了）"}),
                Err(_) => json!({"type":"input_text","text":"（这张图片的文件已不在了）"}),
            };
            return;
        }
        match v {
            Value::Array(a) => a.iter_mut().for_each(|x| walk(protocol, x, idx, skip)),
            Value::Object(m) => m.values_mut().for_each(|x| walk(protocol, x, idx, skip)),
            _ => {}
        }
    }
    let mut idx = 0;
    let mut out = items.to_vec();
    out.iter_mut().for_each(|v| walk(protocol, v, &mut idx, skip));
    out
}

fn recorded_call_id(protocol: &str, items: &[Value], id: &str) -> bool {
    items.iter().any(|item| match protocol {
        "anthropic_messages" if item["role"] == "assistant" => {
            item["content"].as_array().is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| block["type"] == "tool_use" && block["id"] == id)
            })
        }
        "openai_responses" => item["type"] == "function_call" && item["call_id"] == id,
        "openai_chat" if item["role"] == "assistant" => item["tool_calls"]
            .as_array()
            .is_some_and(|calls| calls.iter().any(|call| call["id"] == id)),
        _ => false,
    })
}

struct Call {
    id: String,
    name: String,
    arguments: Value,
}
struct Reply {
    protocol: String,
    items: Vec<Value>,
    usage: TurnUsage,
    // A completed stream can still have hit its output budget. Such a response
    // carries usage only: none of its text, thinking or tools may be replayed.
    output_limited: bool,
}
impl Reply {
    fn calls(&self) -> Result<Vec<Call>, String> {
        if self.output_limited {
            return Err("模型输出达到上限，本次响应中的工具均未执行".into());
        }
        let mut calls = Vec::new();
        for item in &self.items {
            let raw: Vec<&Value> = match self.protocol.as_str() {
                "openai_responses" if item["type"] == "function_call" => vec![item],
                "anthropic_messages" => item["content"]
                    .as_array()
                    .map(|x| x.iter().filter(|x| x["type"] == "tool_use").collect())
                    .unwrap_or_default(),
                "openai_chat" => item["tool_calls"]
                    .as_array()
                    .map(|x| x.iter().collect())
                    .unwrap_or_default(),
                _ => vec![],
            };
            for tool in raw {
                let (id, name, args) = match self.protocol.as_str() {
                    "openai_responses" => (&tool["call_id"], &tool["name"], &tool["arguments"]),
                    "anthropic_messages" => (&tool["id"], &tool["name"], &tool["input"]),
                    _ => (
                        &tool["id"],
                        &tool["function"]["name"],
                        &tool["function"]["arguments"],
                    ),
                };
                let arguments = if let Some(text) = args.as_str() {
                    // 没有参数的工具（如 site_deploy）有的接口给空字符串
                    if text.trim().is_empty() { json!({}) } else { serde_json::from_str(text).map_err(|_| "模型返回的工具参数不是有效 JSON")? }
                } else {
                    args.clone()
                };
                if !arguments.is_object() {
                    return Err("工具参数必须是对象".into());
                }
                calls.push(Call {
                    id: id
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or("工具缺少调用 ID")?
                        .into(),
                    name: name.as_str().ok_or("工具缺少名称")?.into(),
                    arguments,
                });
            }
        }
        if calls.len() > 32 {
            return Err("模型一次请求过多工具，未执行".into());
        }
        let mut ids = HashSet::new();
        if calls.iter().any(|x| !ids.insert(&x.id)) {
            return Err("模型返回重复的工具调用 ID，未执行".into());
        }
        Ok(calls)
    }
}

fn usage(v: &Value) -> TurnUsage {
    let cached = v["input_tokens_details"]["cached_tokens"]
        .as_u64()
        .or_else(|| v["prompt_tokens_details"]["cached_tokens"].as_u64())
        .unwrap_or(0);
    TurnUsage {
        input: v["input_tokens"]
            .as_u64()
            .or_else(|| v["prompt_tokens"].as_u64())
            .unwrap_or(0)
            .saturating_sub(cached),
        output: v["output_tokens"]
            .as_u64()
            .or_else(|| v["completion_tokens"].as_u64())
            .unwrap_or(0),
        cache_read: v["cache_read_input_tokens"].as_u64().unwrap_or(cached),
        cache_create: v["cache_creation_input_tokens"].as_u64().unwrap_or(0),
    }
}
fn add_usage(total: &mut Option<TurnUsage>, value: &TurnUsage) {
    let total = total.get_or_insert_with(TurnUsage::default);
    total.input = total.input.saturating_add(value.input);
    total.output = total.output.saturating_add(value.output);
    total.cache_read = total.cache_read.saturating_add(value.cache_read);
    total.cache_create = total.cache_create.saturating_add(value.cache_create);
}

/// Byte-oriented framing preserves split UTF-8 codepoints and CRLF across HTTP chunks.
#[derive(Default)]
struct Sse {
    bytes: Vec<u8>,
    /// 已经找过事件边界的前缀长度：一个几 MB 的事件分成上千块到达时，不用每块都从头再扫一遍
    scanned: usize,
}
impl Sse {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, String> {
        self.bytes.extend_from_slice(bytes);
        if self.bytes.len() > MAX_STREAM_BYTES {
            return Err("API 流事件超过安全上限".into());
        }
        let mut out = Vec::new();
        loop {
            // 退回 3 个字节：边界（最长 4 字节）可能一半在上一块里
            let from = self.scanned.saturating_sub(3);
            let tail = &self.bytes[from..];
            let lf = tail.windows(2).position(|x| x == b"\n\n").map(|p| (from + p, 2));
            let crlf = tail.windows(4).position(|x| x == b"\r\n\r\n").map(|p| (from + p, 4));
            let Some((end, skip)) = [lf, crlf].into_iter().flatten().min_by_key(|x| x.0) else {
                self.scanned = self.bytes.len();
                break;
            };
            self.scanned = 0;
            let frame = String::from_utf8(self.bytes.drain(..end + skip).collect())
                .map_err(|_| "API 返回了无效 UTF-8")?;
            let data = frame
                .lines()
                .filter_map(|l| {
                    l.strip_prefix("data:")
                        .map(|s| s.strip_prefix(' ').unwrap_or(s))
                })
                .collect::<Vec<_>>()
                .join("\n");
            if !data.is_empty() {
                out.push(data);
            }
        }
        Ok(out)
    }
}

#[derive(Default)]
struct Accumulator {
    items: BTreeMap<usize, Value>,
    /// 工具参数的 JSON 片段（Anthropic input_json_delta / Chat Completions 的 arguments），结束时一次性解析或写回
    partial: BTreeMap<usize, String>,
    /// 文字 / 思考 / 签名的增量，按（块序号, 字段）攒在这里，结束时一次写回；
    /// 直接往 Value 里拼每次都要把整段字符串复制一遍，长回复是 O(n²)
    strings: BTreeMap<(usize, &'static str), String>,
    closed_blocks: HashSet<usize>,
    text: String,
    usage: TurnUsage,
    complete: bool,
    stop: String,
}
impl Accumulator {
    fn event(&mut self, protocol: &str, v: &Value) -> Result<String, String> {
        if v["type"] == "error" || v.get("error").is_some_and(|e| !e.is_null()) {
            return Err(api_error(v));
        }
        let mut delta = String::new();
        let index = v["index"]
            .as_u64()
            .or_else(|| v["output_index"].as_u64())
            .unwrap_or(0) as usize;
        match protocol {
            "openai_responses" => match v["type"].as_str().unwrap_or("") {
                "response.output_text.delta" => delta = v["delta"].as_str().unwrap_or("").into(),
                "response.output_item.done" => {
                    self.items.insert(index, v["item"].clone());
                }
                "response.completed" => {
                    self.complete = true;
                    self.usage = usage(&v["response"]["usage"]);
                    if let Some(items) = v["response"]["output"].as_array() {
                        self.items = items.iter().cloned().enumerate().collect();
                    }
                }
                "response.failed" | "response.incomplete" | "response.cancelled" => {
                    return Err(api_error(&v["response"]))
                }
                _ => {}
            },
            "anthropic_messages" => match v["type"].as_str().unwrap_or("") {
                "message_start" => self.usage = usage(&v["message"]["usage"]),
                "content_block_start" => {
                    if self.items.contains_key(&index) {
                        return Err("API 内容块序号重复，未执行工具".into());
                    }
                    self.items.insert(index, v["content_block"].clone());
                }
                "content_block_delta" => {
                    if self.closed_blocks.contains(&index) {
                        return Err("API 内容块已结束，未执行工具".into());
                    }
                    let item = self.items.get_mut(&index).ok_or("API 工具流顺序异常")?;
                    let d = &v["delta"];
                    // 攒到 strings 里，起点是 content_block_start 里已有的那段（通常是空串）
                    let mut grow = |key: &'static str, text: &str| {
                        self.strings
                            .entry((index, key))
                            .or_insert_with(|| item[key].as_str().unwrap_or("").to_string())
                            .push_str(text);
                    };
                    match d["type"].as_str().unwrap_or("") {
                        "text_delta" => {
                            delta = d["text"].as_str().unwrap_or("").into();
                            grow("text", &delta);
                        }
                        "input_json_delta" => {
                            if item["type"] != "tool_use" {
                                return Err("API 工具参数出现在非工具内容块中".into());
                            }
                            self.partial.entry(index).or_default().push_str(
                                d["partial_json"].as_str().ok_or("API 工具参数片段无效")?,
                            );
                        }
                        "thinking_delta" => grow("thinking", d["thinking"].as_str().unwrap_or("")),
                        "signature_delta" => grow("signature", d["signature"].as_str().unwrap_or("")),
                        _ => {}
                    }
                }
                "content_block_stop" => {
                    if !self.items.contains_key(&index) || !self.closed_blocks.insert(index) {
                        return Err("API 内容块结束顺序异常".into());
                    }
                    // A capped tool can end with incomplete JSON. Wait until
                    // message_stop tells us whether to validate or discard it.
                }
                "message_delta" => {
                    self.stop = v["delta"]["stop_reason"].as_str().unwrap_or("").into();
                    if let Some(output) = v["usage"]["output_tokens"].as_u64() {
                        self.usage.output = output;
                    }
                }
                "message_stop" => {
                    if !matches!(
                        self.stop.as_str(),
                        "end_turn" | "tool_use" | "stop_sequence" | "max_tokens"
                    ) {
                        return Err(format!("Claude 回合未正常完成：{}", self.stop));
                    }
                    self.complete = true;
                }
                _ => {}
            },
            "openai_chat" => {
                if v["usage"].is_object() {
                    self.usage = usage(&v["usage"]);
                }
                let choice = &v["choices"][0];
                let d = &choice["delta"];
                delta = d["content"].as_str().unwrap_or("").into();
                if let Some(calls) = d["tool_calls"].as_array() {
                    for call in calls {
                        let idx = call["index"].as_u64().ok_or("API 工具调用缺少序号")? as usize;
                        let target=self.items.entry(idx).or_insert_with(||json!({"id":"","type":"function","function":{"name":"","arguments":""}}));
                        // OpenAI 只在第一块带 id / name，但不少兼容网关每块都重复发：
                        // 直接覆盖，拼接会得到 "call_abccall_abc" / "read_fileread_file"
                        if let Some(id) = call["id"].as_str().filter(|s| !s.is_empty()) {
                            target["id"] = json!(id);
                        }
                        if let Some(name) = call["function"]["name"].as_str().filter(|s| !s.is_empty()) {
                            target["function"]["name"] = json!(name);
                        }
                        if let Some(args) = call["function"]["arguments"].as_str() {
                            self.partial
                                .entry(idx)
                                .or_insert_with(|| target["function"]["arguments"].as_str().unwrap_or("").to_string())
                                .push_str(args);
                        }
                    }
                }
                if let Some(reason) = choice["finish_reason"].as_str() {
                    if !matches!(reason, "stop" | "tool_calls") {
                        return Err(format!("API 回合未正常完成：{reason}"));
                    }
                    self.complete = true;
                    self.stop = reason.into();
                }
            }
            _ => return Err("不支持的流协议".into()),
        }
        self.text.push_str(&delta);
        Ok(delta)
    }
    fn finish(mut self, protocol: &str) -> Result<Reply, String> {
        if !self.complete {
            return Err("API 连接在回合完成前断开，未标记成功，也不会自动重试".into());
        }
        // 攒好的文字 / 思考 / 签名一次写回各自的块
        for ((index, key), text) in std::mem::take(&mut self.strings) {
            if let Some(item) = self.items.get_mut(&index) {
                item[key] = json!(text);
            }
        }
        if protocol == "openai_chat" {
            for (index, args) in std::mem::take(&mut self.partial) {
                if let Some(item) = self.items.get_mut(&index) {
                    item["function"]["arguments"] = json!(args);
                }
            }
        }
        if protocol == "anthropic_messages"
            && self.items.values().any(|block| {
                !matches!(
                    block["type"].as_str(),
                    Some("text" | "thinking" | "redacted_thinking" | "tool_use")
                )
            })
        {
            // No server tools are registered by this executor. Never regenerate
            // a response containing unknown/provider-side execution blocks.
            return Err(
                "Claude 返回了不支持的内容或服务端工具，无法安全恢复，未执行本地工具".into(),
            );
        }
        if protocol == "anthropic_messages" && self.stop == "max_tokens" {
            // Discard the entire capped response, including fully formed tool
            // blocks before the truncated one. The caller may retry only from
            // its already persisted, fully acknowledged tool checkpoint.
            return Ok(Reply {
                protocol: protocol.into(),
                items: vec![],
                usage: self.usage,
                output_limited: true,
            });
        }
        if protocol == "anthropic_messages" {
            let has_tools = self.items.values().any(|block| block["type"] == "tool_use");
            if (self.stop == "tool_use") != has_tools {
                return Err("Claude 结束状态与工具调用内容不一致，未执行工具".into());
            }
            if self
                .items
                .keys()
                .any(|index| !self.closed_blocks.contains(index))
            {
                return Err("API 内容块未完整结束，未执行工具".into());
            }
            for (index, args) in self.partial {
                // 没有参数的工具，Claude 流里的 partial_json 是空字符串
                self.items.get_mut(&index).ok_or("API 工具流顺序异常")?["input"] =
                    if args.trim().is_empty() { json!({}) } else { serde_json::from_str(&args).map_err(|_| "API 工具参数 JSON 不完整")? };
            }
        }
        let items = match protocol {
            "openai_responses" => self.items.into_values().collect(),
            "anthropic_messages" => vec![
                json!({"role":"assistant","content":self.items.into_values().collect::<Vec<_>>()}),
            ],
            _ => {
                let mut msg = json!({"role":"assistant","content":self.text});
                if !self.items.is_empty() {
                    msg["tool_calls"] = json!(self.items.into_values().collect::<Vec<_>>());
                }
                vec![msg]
            }
        };
        Ok(Reply {
            protocol: protocol.into(),
            items,
            usage: self.usage,
            output_limited: false,
        })
    }
}
fn api_error(v: &Value) -> String {
    let error = if v["error"].is_object() {
        &v["error"]
    } else {
        v
    };
    let message = error["message"]
        .as_str()
        .or_else(|| error["code"].as_str())
        .unwrap_or("模型 API 请求失败或输出不完整");
    message.chars().take(600).collect()
}

#[cfg(test)]
async fn stream_request(
    client: &reqwest::Client,
    profile: &ApiProfile,
    key: &str,
    body: Value,
    on_delta: impl FnMut(&str),
) -> Result<Reply, String> {
    let bytes = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
    stream_request_bytes(client, profile, key, bytes, on_delta).await
}

/// 读下一块响应：最多等空闲上限和总上限里先到的那个；None 表示流正常结束。
async fn next_chunk(response: &mut reqwest::Response, deadline: tokio::time::Instant) -> Result<Option<Vec<u8>>, String> {
    let total = format!("API 响应超过 {} 小时还没结束，已停止", STREAM_TOTAL_TIMEOUT.as_secs() / 3600);
    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    if left.is_zero() {
        return Err(total);
    }
    let wait = left.min(STREAM_IDLE_TIMEOUT);
    match tokio::time::timeout(wait, response.chunk()).await {
        Ok(r) => r.map(|c| c.map(|b| b.to_vec())).map_err(|e| format!("API 流中断：{}", e.without_url())),
        Err(_) if wait < STREAM_IDLE_TIMEOUT => Err(total),
        Err(_) => Err(format!("API 流中断：{} 秒没有收到任何数据", STREAM_IDLE_TIMEOUT.as_secs())),
    }
}

/// 发请求、读 SSE 流。超时按「多久没有字节」算（STREAM_IDLE_TIMEOUT），不是整个请求一刀切：
/// 一次生成几十万 token 要很久，但流一直在动；另有总上限 STREAM_TOTAL_TIMEOUT 兜底。
/// 请求体是已经序列化好的字节（调用方量过大小的那份，不再序列化一遍）。
async fn stream_request_bytes(
    client: &reqwest::Client,
    profile: &ApiProfile,
    key: &str,
    body: Vec<u8>,
    mut on_delta: impl FnMut(&str),
) -> Result<Reply, String> {
    let route = match profile.protocol.as_str() {
        "openai_responses" => "responses",
        "anthropic_messages" => "messages",
        "openai_chat" => "chat/completions",
        _ => return Err("不支持的 API 协议".into()),
    };
    let deadline = tokio::time::Instant::now() + STREAM_TOTAL_TIMEOUT;
    let mut req = client
        .post(api_profiles::endpoint(profile, route)?)
        // 盖掉 http_client 上 300 秒的整请求超时；空闲超时在下面自己计
        .timeout(STREAM_TOTAL_TIMEOUT)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body);
    req = if profile.protocol == "anthropic_messages" {
        req.header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
    } else {
        req.bearer_auth(key)
    };
    let mut response = tokio::time::timeout(STREAM_IDLE_TIMEOUT, req.send())
        .await
        .map_err(|_| format!("API 请求失败：{} 秒内没有收到响应", STREAM_IDLE_TIMEOUT.as_secs()))?
        .map_err(|e| format!("API 请求失败：{}", e.without_url()))?;
    let status = response.status();
    if !status.is_success() {
        let mut data = Vec::new();
        while let Some(chunk) = next_chunk(&mut response, deadline).await.map_err(|_| "读取 API 错误失败")? {
            if data.len() + chunk.len() > 64 * 1024 {
                break;
            }
            data.extend_from_slice(&chunk);
        }
        let message = serde_json::from_slice::<Value>(&data)
            .map(|v| api_error(&v))
            .unwrap_or_else(|_| "服务返回了非 JSON 错误，请检查接口地址与协议".into());
        return Err(format!("API HTTP {}：{}", status.as_u16(), message));
    }
    if !response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.contains("text/event-stream"))
    {
        return Err("该接口未返回 SSE 流，请检查协议和地址；未自动改用其他接口".into());
    }
    let mut sse = Sse::default();
    let mut acc = Accumulator::default();
    let mut received = 0;
    while let Some(chunk) = next_chunk(&mut response, deadline).await? {
        received += chunk.len();
        if received > MAX_STREAM_BYTES {
            return Err("API 响应超过安全大小上限".into());
        }
        for data in sse.push(&chunk)? {
            if data == "[DONE]" {
                return acc.finish(&profile.protocol);
            }
            let event: Value =
                serde_json::from_str(&data).map_err(|_| "API 返回了无效的 SSE JSON")?;
            let delta = acc.event(&profile.protocol, &event)?;
            if !delta.is_empty() {
                on_delta(&delta);
            }
            if acc.complete && profile.protocol != "openai_chat" {
                return acc.finish(&profile.protocol);
            }
        }
    }
    acc.finish(&profile.protocol)
}

#[cfg(test)]
#[path = "api_agent_execution_tests.rs"]
mod execution_tests;

#[cfg(test)]
#[path = "api_agent_binding_tests.rs"]
mod binding_tests;

#[cfg(test)]
#[path = "api_agent_binding_live_tests.rs"]
mod binding_live_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub(super) fn profile(protocol: &str, url: &str) -> ApiProfile {
        ApiProfile {
            id: "11111111-1111-4111-8111-111111111111".into(),
            name: "mock".into(),
            protocol: protocol.into(),
            base_url: url.into(),
            enabled: true,
            models: vec!["test-model".into()],
            default_model: "test-model".into(),
            max_output_tokens: 512,
        }
    }
    pub(super) fn conn() -> Connection {
        serde_json::from_value(
            json!({"id":"workspace-a","name":"test","kind":"workspace","skill_dir":"",
            "key_prefix":"","key_kind":"","created_at":""}),
        )
        .unwrap()
    }
    pub(super) fn event(v: Value) -> String {
        format!("data: {}\n\n", v)
    }
    /// Local-only HTTP fixture, inspecting actual JSON and auth headers without credential vault access.
    pub(super) async fn server(
        responses: Vec<(u16, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<(String, Value)>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let header_end = loop {
                    let mut chunk = [0u8; 4096];
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&chunk[..n]);
                    if let Some(p) = bytes.windows(4).position(|x| x == b"\r\n\r\n") {
                        break p + 4;
                    }
                };
                let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
                let length = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                while bytes.len() < header_end + length {
                    let mut chunk = [0u8; 4096];
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&chunk[..n]);
                }
                requests.push((
                    headers,
                    serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap(),
                ));
                let content_type = if status == 200 {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let header=format!("HTTP/1.1 {status} fixture\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len());
                socket.write_all(header.as_bytes()).await.unwrap();
                // Deliberately fragment multi-byte characters and JSON fields.
                for chunk in body.as_bytes().chunks(7) {
                    socket.write_all(chunk).await.unwrap();
                }
            }
            requests
        });
        (format!("http://{addr}/v1"), task)
    }
    #[test]
    fn sse_preserves_utf8_and_crlf() {
        let bytes = "data: {\"text\":\"你好\"}\r\n\r\n".as_bytes();
        let mut parser = Sse::default();
        let mut data = vec![];
        for b in bytes {
            data.extend(parser.push(&[*b]).unwrap());
        }
        assert_eq!(data, vec!["{\"text\":\"你好\"}"]);
    }
    #[test]
    fn sse_resumes_scanning_where_it_left_off() {
        // 一个大事件分很多块到、边界本身也被拆开：结果和一次性收到完全一样
        let big = "x".repeat(300_000);
        let stream = format!("data: {{\"a\":\"{big}\"}}\n\ndata: [DONE]\r\n\r\ndata: tail\n\n");
        let mut whole = Sse::default();
        let expect = whole.push(stream.as_bytes()).unwrap();
        assert_eq!(expect.len(), 3);
        for size in [1usize, 7, 1024, 65_536] {
            let mut parser = Sse::default();
            let mut got = vec![];
            for chunk in stream.as_bytes().chunks(size) {
                got.extend(parser.push(chunk).unwrap());
            }
            assert_eq!(got, expect, "chunk size {size}");
            assert!(parser.bytes.is_empty() && parser.scanned == 0);
        }
    }
    #[test]
    fn oversized_tool_results_are_shrunk_in_every_protocol() {
        let long = "y".repeat(5000);
        let mut items = vec![
            json!({"role":"user","content":"keep"}),
            json!({"type":"function_call_output","call_id":"a","output":long}),
            json!({"role":"tool","tool_call_id":"b","content":long}),
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":long,"is_error":false},
                {"type":"tool_result","tool_use_id":"d","content":[{"type":"text","text":long},{"type":"pilot_image","file":"/x.jpg","media_type":"image/jpeg"}],"is_error":false}]}),
        ];
        assert!(shrink_tool_results(&mut items, 1, 1000));
        let text = serde_json::to_string(&items).unwrap();
        assert!(text.len() < 4 * 1200 + 600, "{}", text.len());
        assert_eq!(text.matches("已截短").count(), 4);
        assert_eq!(items[0]["content"], "keep", "from 之前的不动");
        assert_eq!(items[3]["content"][1]["content"][1]["type"], "pilot_image", "图片引用保留");
        // 已经够短：没有东西可截，返回 false，调用方不会白白再存一次
        assert!(!shrink_tool_results(&mut items, 1, 1000));
    }
    #[test]
    fn api_default_requests_omit_all_reasoning_controls() {
        for protocol in ["openai_responses", "anthropic_messages", "openai_chat"] {
            for model in ["test-model", "gpt-6-sol", "claude-sonnet-5-5"] {
                let p = profile(protocol, "https://example.test/v1");
                let body = request_body(&p, model, "", "system", &[], &[]).unwrap();
                for key in ["reasoning", "reasoning_effort", "thinking", "output_config"] {
                    assert!(
                        body.get(key).is_none(),
                        "default {protocol}/{model} added {key}"
                    );
                }
                assert_eq!(body["model"], model);
            }
        }
    }
    #[test]
    fn anthropic_request_marks_cache_breakpoints() {
        let p = profile("anthropic_messages", "https://example.test/v1");
        let items = vec![
            json!({"role":"user","content":"读一下站点"}),
            json!({"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"read_file","input":{}}]}),
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"x","is_error":false}]}),
        ];
        let body = request_body(&p, "claude-sonnet-5-5", "", "system", &items, &[]).unwrap();
        assert_eq!(body["system"], "system");
        assert_eq!(body["messages"][2]["content"][0]["cache_control"]["type"], "ephemeral");
        assert!(body["messages"][0]["content"].is_string(), "只给最后一条打断点");
        let body = request_body(&p, "claude-sonnet-5-5", "", "", &items[..1], &[]).unwrap();
        assert_eq!(body["messages"][0]["content"], "读一下站点", "字符串内容原样发");
    }
    #[test]
    fn api_request_rejects_invalid_effort_without_falling_back() {
        let p = profile("anthropic_messages", "https://example.test/v1");
        assert!(request_body(&p, "claude-sonnet-5-5", "api:ultra", "", &[], &[]).is_err());
        assert!(request_body(&p, "claude-opus-4-6", "api:xhigh", "", &[], &[]).is_err());
        assert!(request_body(&p, "test-model", "api:high", "", &[], &[]).is_err());
        let p = profile("openai_chat", "https://example.test/v1");
        assert!(request_body(&p, "gpt-6-sol", "api:high", "", &[], &[]).is_err());
    }
    #[test]
    fn chat_reasoning_uses_completion_limit_without_changing_compatible_models() {
        let p = profile("openai_chat", "https://example.test/v1");
        let body = request_body(&p, "gpt-5.6-sol", "api:high", "system", &[], &[]).unwrap();
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["max_completion_tokens"], p.max_output_tokens);
        assert!(body.get("max_tokens").is_none());
        let body = request_body(&p, "gpt-6-sol", "api:none", "system", &[], &[]).unwrap();
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["max_completion_tokens"], p.max_output_tokens);
        let body = request_body(&p, "custom-compatible-model", "", "system", &[], &[]).unwrap();
        assert_eq!(body["max_tokens"], p.max_output_tokens);
        assert!(body.get("max_completion_tokens").is_none());
    }
    #[test]
    fn histories_are_scoped_to_connection_conversation_profile_model_endpoint() {
        let p = profile("openai_responses", "https://api.openai.com/v1");
        let c = conn();
        let w = Path::new("/test/work");
        let original = scope(&c, w, &p, "m", "conv-a");
        assert_ne!(original, scope(&c, w, &p, "m", "conv-b"));
        assert_ne!(original, scope(&c, w, &p, "other", "conv-a"));
        let mut other = c.clone();
        other.id = "workspace-b".into();
        assert_ne!(original, scope(&other, w, &p, "m", "conv-a"));
        let mut p2 = p.clone();
        p2.base_url = "https://gateway.example/v1".into();
        assert_ne!(original, scope(&c, w, &p2, "m", "conv-a"));
        p2 = p.clone();
        p2.id = "different".into();
        assert_ne!(original, scope(&c, w, &p2, "m", "conv-a"));
        assert!(session_id("../../outside", false).is_err());
    }
    #[test]
    fn first_turn_preserves_seed_and_cannot_overwrite_crashed_history() {
        let id = uuid::Uuid::new_v4().to_string();
        let reference = format!("api:{id}");
        assert_eq!(session_id(&reference, true).unwrap(), id);
        assert_eq!(session_id(&reference, false).unwrap(), id);
        assert!(session_id("legacy-cli-session", true).is_err());
        assert!(uuid::Uuid::parse_str(&session_id("", true).unwrap()).is_ok());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        ensure_new_history(&path).unwrap();
        let interrupted = History {
            scope: "scope".into(),
            protocol: "openai_responses".into(),
            system: String::new(),
            thinking_prefix: String::new(),
            items: vec![],
            interrupted: true,
            images_skipped: 0,
        };
        save_history(&path, &interrupted).unwrap();
        assert!(ensure_new_history(&path).is_err());
        let persisted: History = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(persisted.interrupted);
    }

    #[test]
    fn explicit_history_limits_do_not_drop_old_messages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let mut h = History {
            scope: "x".into(),
            protocol: "openai_responses".into(),
            system: "".into(),
            thinking_prefix: String::new(),
            items: vec![json!({"role":"user","content":"keep"})],
            interrupted: false,
            images_skipped: 0,
        };
        save_history(&path, &h).unwrap();
        h.items
            .push(json!({"role":"user","content":"x".repeat(MAX_HISTORY_BYTES)}));
        assert!(save_history(&path, &h).is_err());
        assert!(std::fs::read_to_string(path).unwrap().contains("keep"));
    }
    #[test]
    fn duplicate_tools_and_truncated_streams_are_errors() {
        let mut acc = Accumulator::default();
        acc.event(
            "openai_responses",
            &json!({"type":"response.output_text.delta","delta":"partial"}),
        )
        .unwrap();
        assert!(acc.finish("openai_responses").is_err());
        let reply = Reply {
            protocol: "openai_responses".into(),
            usage: TurnUsage::default(),
            output_limited: false,
            items: vec![
                json!({"type":"function_call","call_id":"a","name":"write_file","arguments":"{}"}),
                json!({"type":"function_call","call_id":"a","name":"write_file","arguments":"{}"}),
            ],
        };
        assert!(reply.calls().is_err());
    }
    fn anthropic_accumulator(events: Vec<Value>) -> Accumulator {
        let mut accumulator = Accumulator::default();
        accumulator.event("anthropic_messages", &json!({
            "type":"message_start", "message":{"usage":{
                "input_tokens":120, "cache_read_input_tokens":30, "cache_creation_input_tokens":10
            }}
        })).unwrap();
        for event in events {
            accumulator.event("anthropic_messages", &event).unwrap();
        }
        accumulator
    }
    fn anthropic_tool_events(arguments: &str, closed: bool) -> Vec<Value> {
        let mut events = vec![
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"write-1","name":"write_file","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":arguments}}),
        ];
        if closed {
            events.push(json!({"type":"content_block_stop","index":0}));
        }
        events
    }
    fn stop_anthropic(accumulator: &mut Accumulator, reason: &str) -> Result<String, String> {
        accumulator.event("anthropic_messages", &json!({
            "type":"message_delta", "delta":{"stop_reason":reason}, "usage":{"output_tokens":8192}
        }))?;
        accumulator.event("anthropic_messages", &json!({"type":"message_stop"}))
    }
    #[test]
    fn anthropic_output_limit_discards_text_thinking_and_every_tool_block() {
        let cases = vec![
            vec![
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"unfinished answer"}}),
                json!({"type":"content_block_stop","index":0}),
            ],
            vec![
                json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"unfinished private reasoning"}}),
                json!({"type":"content_block_stop","index":0}),
            ],
            anthropic_tool_events("{\"path\":\"index.html\",\"content\":\"incomplete", true),
            anthropic_tool_events("{\"path\":\"index.html\",\"content\":\"incomplete", false),
            anthropic_tool_events(
                r#"{"path":"index.html","content":"complete","overwrite":true}"#,
                true,
            ),
        ];
        for events in cases {
            let mut accumulator = anthropic_accumulator(events);
            stop_anthropic(&mut accumulator, "max_tokens").unwrap();
            let reply = accumulator.finish("anthropic_messages").unwrap();
            assert!(reply.output_limited);
            assert!(
                reply.items.is_empty(),
                "capped response content must not enter history"
            );
            assert!(
                reply.calls().is_err(),
                "capped response must never enter tool execution"
            );
            assert_eq!(reply.usage.input, 120);
            assert_eq!(reply.usage.output, 8192);
            assert_eq!(reply.usage.cache_read, 30);
            assert_eq!(reply.usage.cache_create, 10);
        }
    }
    #[test]
    fn anthropic_output_limit_discards_completed_tools_before_truncated_tool() {
        let mut events = anthropic_tool_events(
            r#"{"path":"done.html","content":"done","overwrite":true}"#,
            true,
        );
        events.extend([
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"write-2","name":"write_file","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"next.html\",\"content\":\"cut off"}}),
            json!({"type":"content_block_stop","index":1}),
        ]);
        let mut accumulator = anthropic_accumulator(events);
        stop_anthropic(&mut accumulator, "max_tokens").unwrap();
        let reply = accumulator.finish("anthropic_messages").unwrap();
        assert!(reply.output_limited);
        assert!(reply.items.is_empty());
        assert!(reply.calls().is_err());
    }
    #[test]
    fn anthropic_tool_without_arguments_gets_empty_object() {
        // 没有参数的工具（site_deploy）：Claude 流里 partial_json 是空字符串
        let mut accumulator = anthropic_accumulator(anthropic_tool_events("", true));
        stop_anthropic(&mut accumulator, "tool_use").unwrap();
        let reply = accumulator.finish("anthropic_messages").unwrap();
        assert_eq!(reply.items[0]["content"][0]["input"], json!({}));
    }
    #[test]
    fn anthropic_output_limit_requires_message_stop_not_just_stop_reason() {
        let mut accumulator = anthropic_accumulator(anthropic_tool_events("{\"path\":", true));
        accumulator.event("anthropic_messages", &json!({
            "type":"message_delta", "delta":{"stop_reason":"max_tokens"}, "usage":{"output_tokens":8192}
        })).unwrap();
        let error = accumulator.finish("anthropic_messages").err().unwrap();
        assert!(error.contains("连接在回合完成前断开"));
    }
    #[test]
    fn anthropic_output_limit_does_not_relax_normal_tool_validation() {
        for (arguments, closed) in [("{\"path\":", true), (r#"{"path":"index.html"}"#, false)] {
            let mut accumulator = anthropic_accumulator(anthropic_tool_events(arguments, closed));
            stop_anthropic(&mut accumulator, "tool_use").unwrap();
            assert!(accumulator.finish("anthropic_messages").is_err());
        }
        let mut accumulator = anthropic_accumulator(anthropic_tool_events("[]", true));
        stop_anthropic(&mut accumulator, "tool_use").unwrap();
        let reply = accumulator.finish("anthropic_messages").unwrap();
        assert!(!reply.output_limited);
        assert!(reply.calls().is_err());
        let mut accumulator = anthropic_accumulator(anthropic_tool_events(
            r#"{"path":"index.html","content":"ok","overwrite":true}"#,
            true,
        ));
        stop_anthropic(&mut accumulator, "tool_use").unwrap();
        let reply = accumulator.finish("anthropic_messages").unwrap();
        assert!(!reply.output_limited);
        assert_eq!(reply.calls().unwrap()[0].arguments["path"], "index.html");
        assert_eq!(reply.usage.output, 8192);
    }
    #[test]
    fn anthropic_output_limit_does_not_recover_other_abnormal_stops() {
        for reason in [
            "refusal",
            "model_context_window_exceeded",
            "pause_turn",
            "unknown",
            "",
        ] {
            let mut accumulator = anthropic_accumulator(vec![]);
            assert!(
                stop_anthropic(&mut accumulator, reason).is_err(),
                "{reason}"
            );
            assert!(accumulator.finish("anthropic_messages").is_err());
        }
    }
    #[tokio::test]
    async fn responses_stream_tool_roundtrip_keeps_encrypted_reasoning() {
        let reasoning =
            json!({"type":"reasoning","id":"r1","summary":[],"encrypted_content":"opaque"});
        let tool = json!({"type":"function_call","id":"f1","call_id":"call1","name":"list_files","arguments":"{\"path\":\".\"}"});
        let first = event(
            json!({"type":"response.completed","response":{"output":[reasoning,tool],"usage":{"input_tokens":10,"output_tokens":3}}}),
        );
        let last = event(json!({"type":"response.output_text.delta","delta":"完成"}))
            + &event(
                json!({"type":"response.completed","response":{"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"完成","annotations":[]}]}],"usage":{"input_tokens":20,"output_tokens":2}}}),
            );
        let (url, server) = server(vec![(200, first), (200, last)]).await;
        let p = profile("openai_responses", &url);
        let client = api_profiles::http_client().unwrap();
        let mut items = vec![json!({"role":"user","content":"list"})];
        let reply = stream_request(
            &client,
            &p,
            "mock-secret",
            request_body(&p, "gpt-6-sol", "api:high", "system", &items, &[]).unwrap(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(reply.calls().unwrap()[0].name, "list_files");
        items.extend(reply.items);
        append_tool_outputs(
            &p.protocol,
            &mut items,
            vec![("call1".into(), "[]".into(), false)],
        )
        .unwrap();
        let mut text = String::new();
        let final_reply = stream_request(
            &client,
            &p,
            "mock-secret",
            request_body(&p, "gpt-6-sol", "api:high", "system", &items, &[]).unwrap(),
            |s| text.push_str(s),
        )
        .await
        .unwrap();
        assert_eq!(text, "完成");
        assert!(final_reply.calls().unwrap().is_empty());
        let requests = server.await.unwrap();
        assert!(requests[0]
            .0
            .to_ascii_lowercase()
            .contains("authorization: bearer mock-secret"));
        assert_eq!(requests[1].1["input"][1]["encrypted_content"], "opaque");
        assert_eq!(requests[1].1["input"][3]["type"], "function_call_output");
        assert_eq!(requests[0].1["store"], false);
        for (_, body) in &requests {
            assert_eq!(body["reasoning"]["effort"], "high");
            assert_eq!(body["max_output_tokens"], p.max_output_tokens);
        }
    }
    #[tokio::test]
    async fn anthropic_stream_preserves_thinking_signature_and_tools() {
        let parts = vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":8,"cache_read_input_tokens":2}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"opaque thought"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signed"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tool1","name":"read_file","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"SKILL.md\"}"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":4}}),
            json!({"type":"message_stop"}),
        ];
        let (url, server) = server(vec![(200, parts.into_iter().map(event).collect())]).await;
        let p = profile("anthropic_messages", &url);
        let client = api_profiles::http_client().unwrap();
        let reply = stream_request(
            &client,
            &p,
            "secret",
            request_body(
                &p,
                "claude-sonnet-5-5",
                "api:xhigh",
                "s",
                &[json!({"role":"user","content":"read"})],
                &[],
            )
            .unwrap(),
            |_| panic!("thinking must not stream as user text"),
        )
        .await
        .unwrap();
        assert_eq!(reply.calls().unwrap()[0].arguments["path"], "SKILL.md");
        assert_eq!(reply.items[0]["content"][0]["signature"], "signed");
        assert_eq!(reply.usage.input, 8);
        let mut items = reply.items;
        append_tool_outputs(
            &p.protocol,
            &mut items,
            vec![("tool1".into(), "contents".into(), false)],
        )
        .unwrap();
        let next = request_body(&p, "claude-sonnet-5-5", "api:xhigh", "s", &items, &[]).unwrap();
        assert_eq!(next["messages"][1]["content"][0]["tool_use_id"], "tool1");
        assert_eq!(next["output_config"]["effort"], "xhigh");
        assert_eq!(next["thinking"]["type"], "adaptive");
        let requests = server.await.unwrap();
        assert_eq!(requests[0].1["output_config"]["effort"], "xhigh");
        assert_eq!(requests[0].1["thinking"]["type"], "adaptive");
        assert_eq!(requests[0].1["max_tokens"], p.max_output_tokens);
        assert!(requests[0]
            .0
            .to_ascii_lowercase()
            .contains("x-api-key: secret"));
        assert!(!requests[0]
            .0
            .to_ascii_lowercase()
            .contains("authorization:"));
    }
    #[tokio::test]
    async fn http_and_stream_errors_never_become_success() {
        let responses = vec![
            (
                400,
                json!({"error":{"message":"unsupported model"}}).to_string(),
            ),
            (
                200,
                event(json!({"type":"error","error":{"message":"overloaded"}})),
            ),
            (
                200,
                event(json!({"type":"response.output_text.delta","delta":"partial"})),
            ),
        ];
        let (url, server) = server(responses).await;
        let p = profile("openai_responses", &url);
        let client = api_profiles::http_client().unwrap();
        for _ in 0..3 {
            assert!(stream_request(&client, &p, "test", json!({}), |_| {})
                .await
                .is_err());
        }
        server.await.unwrap();
    }
    #[test]
    fn chat_tool_fragments_are_assembled_and_nonstop_rejected() {
        let mut a = Accumulator::default();
        a.event("openai_chat",&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"read_file","arguments":"{\"pa"}}]}}]})).unwrap();
        a.event("openai_chat",&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a\"}"}}]},"finish_reason":"tool_calls"}]})).unwrap();
        assert_eq!(
            a.finish("openai_chat").unwrap().calls().unwrap()[0].arguments["path"],
            "a"
        );
        assert!(Accumulator::default()
            .event(
                "openai_chat",
                &json!({"choices":[{"finish_reason":"length"}]})
            )
            .is_err());
        assert!(Accumulator::default()
            .event("anthropic_messages", &json!({"type":"message_stop"}))
            .is_err());
    }
    #[tokio::test]
    async fn registry_cancellation_interrupts_pending_api_wait() {
        let registry = RunRegistry::default();
        let (_, mut stop) = registry.register("turn");
        let copy = registry.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            copy.cancel("turn");
        });
        let stopped =
            tokio::select! {_=&mut stop=>true,_=tokio::time::sleep(Duration::from_secs(1))=>false};
        assert!(stopped);
        assert!(registry.is_canceled("turn"));
        registry.unregister("turn");
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;

    // 2×3 的红色 PNG
    const PNG: &[u8] = &[137,80,78,71,13,10,26,10,0,0,0,13,73,72,68,82,0,0,0,2,0,0,0,3,8,2,0,0,0,18,22,241,77,0,0,0,18,73,68,65,84,120,156,99,248,207,192,0,66,12,72,4,0,63,2,11,245,20,12,90,227,0,0,0,0,73,69,78,68,174,66,96,130];

    #[test]
    fn old_images_are_left_out_in_batches_instead_of_stopping() {
        let small = vec![1000u64; 20];
        assert_eq!(image_skip(&small), 0, "20 张以内全带上");
        assert_eq!(image_skip(&vec![1000; 21]), 10, "超过就放掉最早的一批");
        assert_eq!(image_skip(&vec![1000; 30]), 10, "同一批里不变，前缀缓存稳定");
        assert_eq!(image_skip(&vec![1000; 31]), 20);
        let big = vec![5 * 1024 * 1024u64; 10];
        assert_eq!(image_skip(&big), 6, "按字节再放到 24 MB 以内");
        // 被放掉的图换成一句说明，不再是图片块
        let items: Vec<Value> = (0..21).map(|i| json!({"role":"user","content":[{"type":"pilot_image","file":format!("/nope/{i}.png"),"media_type":"image/png"}]})).collect();
        let sent = expand_images("anthropic_messages", &items, image_skip(&image_sizes(&items)));
        assert!(sent[0]["content"][0]["text"].as_str().unwrap().contains("这次没有再附上"));
        assert!(sent[20]["content"][0]["text"].as_str().unwrap().contains("文件已不在了"), "最近的照常处理");
    }

    #[test]
    fn skipping_more_images_drops_only_the_thinking_after_the_changed_image() {
        let img = |i: usize| json!({"type":"pilot_image","file":format!("/nope/{i}.png"),"media_type":"image/png"});
        let think = |t: &str| json!({"role":"assistant","content":[{"type":"thinking","thinking":"","signature":t},{"type":"text","text":t}]});
        // 一开始 2 轮对话、没有图：第一轮的思考在任何图之前，之后永远保留
        let mut items = vec![json!({"role":"user","content":[{"type":"text","text":"开始"}]}), think("a")];
        for i in 0..21 {
            items.push(json!({"role":"user","content":[img(i)]}));
            items.push(think(&format!("t{i}")));
        }
        let mut h = History { scope: String::new(), protocol: "anthropic_messages".into(), system: String::new(), thinking_prefix: String::new(), items, interrupted: false, images_skipped: 0 };
        let removed = h.prepare_image_skip();
        assert_eq!(h.images_skipped, 10);
        assert_eq!(removed, 21, "第 0 张图之后的思考全部去掉");
        assert_eq!(h.items[1]["content"][0]["type"], "thinking", "图之前的思考保留");
        assert!(h.items.iter().skip(2).all(|it| it["content"].as_array().unwrap().iter().all(|b| b["type"] != "thinking")));
        assert_eq!(h.items.len(), 44, "正文还在，消息不丢");
        // 同一批里再请求：不再改动
        assert_eq!(h.prepare_image_skip(), 0);
        // 多了 10 张：只去掉第 10 张图之后的新思考
        for i in 21..31 {
            h.items.push(json!({"role":"user","content":[img(i)]}));
            h.items.push(think(&format!("n{i}")));
        }
        let removed = h.prepare_image_skip();
        assert_eq!((h.images_skipped, removed), (20, 10));
        // 放掉的张数只增不减：发出去的内容和上次一致
        let sent = expand_images("anthropic_messages", &h.items, h.images_skipped);
        assert!(sent[2]["content"][0]["text"].as_str().unwrap().contains("这次没有再附上"));
    }

    #[test]
    fn view_image_is_stored_as_a_reference_and_expanded_per_protocol() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("shot.png");
        std::fs::write(&src, PNG).unwrap();
        let (marker, w, h) = prepare_image(&src, &t.path().join("s.images")).unwrap();
        assert_eq!((w, h), (2, 3));
        assert_eq!(marker["type"], "pilot_image");
        // 历史里只有引用，不含图片数据
        let mut items = vec![];
        append_tool_outputs_with_images("anthropic_messages", &mut items, vec![("t1".into(), "{}".into(), false, Some(marker.clone()))]).unwrap();
        assert!(!serde_json::to_string(&items).unwrap().contains("base64"));
        let sent = expand_images("anthropic_messages", &items, 0);
        assert_eq!(sent[0]["content"][0]["content"][1]["type"], "image");
        assert_eq!(sent[0]["content"][0]["content"][1]["source"]["type"], "base64");
        // Responses：文字结果 + 一条带图的用户消息
        let mut items = vec![];
        append_tool_outputs_with_images("openai_responses", &mut items, vec![("c1".into(), "{}".into(), false, Some(marker))]).unwrap();
        let sent = expand_images("openai_responses", &items, 0);
        assert_eq!(sent[0]["type"], "function_call_output");
        assert!(sent[1]["content"][1]["image_url"].as_str().unwrap().starts_with("data:image/"));
        // 图片只算引用：文字部分很小，图片另计
        assert_eq!(image_load(&items).0, 1);
        let p = tests::profile("openai_responses", "http://127.0.0.1:1");
        let text_only = request_body_with(&p, "m", "", "", &items, &[], None).unwrap().to_string();
        assert!(!text_only.contains("base64") && text_only.len() < 2000);
        // 文件没了：换成一句说明，不让请求失败
        let gone = json!({"type":"pilot_image","file":"/nope.jpg","media_type":"image/jpeg"});
        assert_eq!(expand_images("anthropic_messages", &[gone], 0)[0]["type"], "text");
    }
}
