//! ACP（Agent Client Protocol）客户端，用于 Grok 和 Antigravity。
//!
//! 为什么走 ACP 而不是 `grok -p` 无头：无头流只有 thought/text/end——没有工具事件、
//! 也没有权限回调；ACP 两者齐备（`session/update` 的 tool_call*、`session/request_permission`），
//! 正是 Pilot 工具卡与批准卡需要的。协议均已真机实测（grok 0.2.99/0.2.101），
//! 单测夹具就是实测抓的帧。
//!
//! 进程生命周期：**一轮一进程**（spawn → initialize → session/new 或 session/load →
//! session/prompt → 收结果 → 杀进程）。选它的理由：与 run_turn 的取消模型（RunRegistry
//! 杀进程树）完全对齐、无常驻进程状态可坏；grok 会话本身持久化在 ~/.grok/sessions，
//! `session/load` 续轮是本地重放，代价可忽略。
//!
//! 多轮：session/new 结果里的 sessionId 存 conv.session_ref；续轮 `session/load` 同
//! id（cwd 必须与建会话时一致——Pilot 的 work_dir 按会话固定，天然满足）。load 的
//! 历史重放帧（user_message_chunk / 已完成的 tool_call）发生在 prompt 之前，靠
//! 「prompt 已发出」标志隔离，不会混进本轮渲染。
//!
//! 权限桥：`session/request_permission` → 按档位裁决：full 全放（进程同时挂
//! --always-approve）、plan 只读放行其余拒绝、auto 安全放行/危险弹卡、ask 全弹卡。
//! 弹卡＝写 permit pending 目录（与 claude 钩子中枢同一文件协议，前端批准卡零改动），
//! 轮询等用户决定；**超时/异常/找不到选项一律拒绝（fail-closed）**。注意 grok 语义：
//! 拒绝会取消整轮（stopReason=cancelled + cancellationCategory=PermissionRejected），
//! 不像 claude 把拒绝原因回给模型续跑——按用户主动决定处理，不算错误。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tauri::ipc::Channel;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};

use crate::agent::{self, RunRegistry, TurnEvent, TurnResult, TurnUsage};
use crate::convo::ToolCall;
use crate::conns::Connection;
use crate::permit::{self, PermMode};

/// 批准卡超时：与 claude 钩子中枢一致，15 分钟没人点＝拒绝。
const CARD_TIMEOUT_SECS: u64 = 15 * 60;
/// 批准卡没人点、这一轮因此停下时的说明开头。前端按它显示「继续」卡，别改成带「超时」的说法（会被当成网络问题自动重试）
pub(crate) const CARD_EXPIRED: &str = "等你确认超过 15 分钟没人点";

fn card_timeout() -> std::time::Duration {
    #[cfg(test)]
    if let Some(s) = std::env::var("PILOT_TEST_CARD_SECS").ok().and_then(|s| s.parse().ok()) {
        return std::time::Duration::from_secs(s);
    }
    std::time::Duration::from_secs(CARD_TIMEOUT_SECS)
}
/// initialize / session-new / session-load 的握手超时（不含 prompt——长任务合法，靠停止按钮）。
const HANDSHAKE_TIMEOUT_SECS: u64 = 120;

/// 本轮收集的状态（与 agent.rs Collect 同型，但 ACP 专用字段更少）。
struct State {
    /// 托管权限拦下了工具请求，而且之后模型没再说话：这一轮是停在被拦的地方，不是做完了
    managed_denied: bool,
    /// 这一次停下前拦下的第一个工具请求（命令或工具名 + 路径），写进失败原因，方便看是哪一步被拦
    denied_what: String,
    /// 批准卡没人点就过期的那一步，而且之后模型没再说话：这一轮停在这里，不是做完了
    expired: Option<ExpiredStep>,
    text: String,
    tools: Vec<ToolCall>,
    session_ref: String,
    /// stdout 里最后一条非 JSON 行（CLI 崩溃诊断线索）。
    raw_tail: String,
}

/// prompt 结果要点。
struct Done {
    stop_reason: String,
    cancel_category: String,
    usage: Option<TurnUsage>,
}

// Keep the Google sign-in shared, but give unattended ACP its own settings and
// transcripts. Do not load the user's default plugins, hooks, or MCP servers.
fn antigravity_managed_profile() -> Result<tempfile::TempDir, String> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .ok_or("找不到 Antigravity 的用户目录")?;
    let root = PathBuf::from(home).join(".gemini");
    let profile = tempfile::Builder::new().prefix("pilot-managed-").tempdir_in(root)
        .map_err(|e| format!("无法创建 Antigravity 托管配置：{e}"))?;
    let settings = serde_json::json!({
        "agentMode": "default",
        "toolPermission": "strict",
        "allowNonWorkspaceAccess": false,
        "permissions": {
            "ask": ["write_file(*)", "command(*)", "read_url(*)", "execute_url(*)", "mcp(*)"],
            "deny": ["download_url(*)"],
        },
    });
    std::fs::write(profile.path().join("settings.json"), settings.to_string())
        .map_err(|e| format!("无法写入 Antigravity 托管配置：{e}"))?;
    Ok(profile)
}

pub(crate) const MANAGED_DENIED: &str = "Antigravity 托管权限拒绝了工具请求";

/// Antigravity 当作回复发回来的额度提示：很短、只有这一段，并且认得出是限额
fn antigravity_quota_notice(text: &str) -> bool {
    let t = text.trim();
    t.chars().count() < 400 && agent::detect_usage_limit(t).is_some() && (t.starts_with('⚠') || t.to_ascii_lowercase().contains("quota"))
}

/// 干到一半额度用完：提示接在前面说过的话后面。从最后一个 ⚠ 到结尾正好是那条提示才算，返回提示本身
/// （ukneo：跑了 38 步后额度用完，被当成正常做完的一轮）
fn antigravity_quota_stop(text: &str) -> Option<&str> {
    let tail = text[text.rfind('⚠')?..].trim();
    let low = tail.to_ascii_lowercase();
    (antigravity_quota_notice(tail) && low.contains("quota reached") && low.contains("resets in")).then_some(tail)
}

/// 前半段说过话的，接着做之前空一行：Pilot 按行首认「新页面：」「不用改：」，粘在上一句后面就认不出来了
fn continue_gap(text: &str) -> &'static str {
    if text.trim().is_empty() || text.ends_with("\n\n") { "" } else { "\n\n" }
}

/// 被拦的工具请求说成一句：命令就写命令，其它写工具名和路径（截短）
fn denied_label(tool: &serde_json::Value) -> String {
    let raw = &tool["rawInput"];
    let cmd = raw.get("CommandLine").or_else(|| raw.get("command")).and_then(|s| s.as_str()).unwrap_or("");
    let s = if !cmd.is_empty() {
        format!("命令 {cmd}")
    } else {
        let name = tool["name"].as_str().or_else(|| tool["title"].as_str()).unwrap_or("未知工具");
        let path = ["Path", "TargetFile", "DirectoryPath", "SearchPath", "AbsolutePath", "path", "file_path", "Url", "url"]
            .iter().find_map(|k| raw[*k].as_str()).unwrap_or("");
        if path.is_empty() { name.to_string() } else { format!("{name} {path}") }
    };
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > 400 { format!("{}…", s.chars().take(400).collect::<String>()) } else { s }
}

/// 工具要读写的路径全在 Pilot 给托管 agy 开的临时配置目录里的 brain 下（`~/.gemini/pilot-managed-xxx/brain/…`）
fn agy_own_notes(tool: &serde_json::Value) -> bool {
    if !matches!(tool["kind"].as_str(), Some("edit" | "read" | "search")) {
        return false;
    }
    let raw = &tool["rawInput"];
    let mut targets: Vec<&str> = ["Path", "TargetFile", "AbsolutePath", "path", "file_path"].iter().filter_map(|k| raw[*k].as_str()).collect();
    if let Some(locations) = tool["locations"].as_array() {
        targets.extend(locations.iter().filter_map(|l| l["path"].as_str()));
    }
    let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) else { return false };
    let base = PathBuf::from(home).join(".gemini");
    let base = base.canonicalize().unwrap_or(base);
    !targets.is_empty() && targets.iter().all(|t| {
        let p = Path::new(t);
        if !p.is_absolute() || t.contains("..") { return false }
        // 文件可能还不存在：规范化它所在的目录
        let p = p.parent().and_then(|d| d.canonicalize().ok()).map(|d| d.join(p.file_name().unwrap_or_default())).unwrap_or_else(|| p.to_path_buf());
        let Ok(rest) = p.strip_prefix(&base) else { return false };
        let mut c = rest.components();
        c.next().is_some_and(|x| x.as_os_str().to_string_lossy().starts_with("pilot-managed-")) && c.next().is_some_and(|x| x.as_os_str() == "brain")
    })
}

fn antigravity_managed_permission(
    params: &serde_json::Value,
    work_dir: &Path,
    mode: PermMode,
) -> bool {
    let tool = &params["toolCall"];
    // 托管时可以跑命令（构建、站点自己的生成脚本、git commit），和无人值守的 Claude 用同一份危险清单
    // （推送、部署、删文件、外发、连服务器、读密钥，见 permit::is_dangerous）；还要在这次任务的工作区里跑
    // 计划档只读：只放 Pilot 的站点数据工具和只读查看命令（find / ls / grep 这类）
    if matches!(tool["name"].as_str(), Some("run_command" | "run_terminal_command")) {
        let raw = &tool["rawInput"];
        let cmd = raw.get("CommandLine").or_else(|| raw.get("command")).and_then(|s| s.as_str()).unwrap_or("");
        let allowed = |raw: &serde_json::Value, cmd: &str| managed_command_ok(raw, work_dir) && (mode != PermMode::Plan || read_only_command(cmd));
        if pilot_site_data_call(cmd) || allowed(raw, cmd) {
            return true;
        }
        // 查站点数据和别的命令写在同一条里（`grep …; ls …; node …/site-data.cjs …`）：分开写各自都放行，合起来也放行。
        // 把查站点数据的那几步拿掉，剩下的整条照原来的规则判（okexc：三步都是只读的，合成一条就被拦）
        let Some(rest) = without_site_data(cmd) else { return false };
        let mut raw = raw.clone();
        raw["CommandLine"] = rest.clone().into();
        return allowed(&raw, &rest);
    }
    // agy 自己的笔记（计划档也会先写 implementation_plan.md 这类到它的 brain 目录）：在 Pilot 给它开的临时配置目录里，
    // 不碰站点，放行。之前拦它会让整轮直接结束，计划任务就换成了 Claude
    if agy_own_notes(tool) {
        return true;
    }
    let write = match (tool["kind"].as_str(), tool["name"].as_str()) {
        (Some("read" | "search"), Some(
            "read_file" | "view_file" | "list_dir" | "grep_search" | "find_by_name"
        )) => false,
        (Some("edit"), Some(
            "write_file" | "edit_file" | "replace_file_content" | "multi_replace_file_content"
        )) if mode != PermMode::Plan => true,
        _ => return false,
    };
    let raw = &tool["rawInput"];
    let mut targets: Vec<&str> = [
        "Path", "TargetFile", "DirectoryPath", "SearchPath", "SearchDirectory",
        "Directory", "AbsolutePath", "path", "file_path",
    ].iter().filter_map(|name| raw[*name].as_str()).collect();
    if let Some(locations) = tool["locations"].as_array() {
        targets.extend(locations.iter().filter_map(|location| location["path"].as_str()));
    }
    let Ok(root) = work_dir.canonicalize() else { return false };
    !targets.is_empty() && targets.into_iter().all(|target| {
        if !write && site_skill_doc(&root, target) {
            return true;
        }
        let Ok(path) = crate::api_agent::scoped_path(&root, std::slice::from_ref(&root), target, write)
        else { return false };
        let relative = path.strip_prefix(&root).unwrap_or(&path);
        // 工作树里的 .git 是一行字的文件（写着仓库在哪），看它无妨；.git 目录里的东西照旧不给
        if !write && relative == Path::new(".git") && path.is_file() {
            return true;
        }
        // Keep repository metadata and agent settings out of the unattended tool scope.
        if relative.components().any(|part| {
            [".git", ".gemini", ".agent", ".agents"].iter()
                .any(|name| part.as_os_str().eq_ignore_ascii_case(name))
        }) {
            return false;
        }
        !write || (path != root
            && (!relative.starts_with(".pilot") || relative.starts_with(".pilot/content")
                // Pilot 自己的提示就让 AI 记这两个：待办和站点说明。之前拦着，写待办那一步整轮就停了（ieneo、excxh、oksur…）
                || relative == Path::new(".pilot/todo.json") || relative == Path::new(".pilot/site.md"))
            && !crate::api_agent::executes_code(relative))
    })
}

/// 站点仓库自带的技能文档（.claude/skills、.agents/skills 里的 .md）：是给 AI 看的说明，在工作区里就能读（cexask 被拦过）。
/// 同目录的设置文件不算；链接到工作区外的也不算
fn site_skill_doc(root: &Path, target: &str) -> bool {
    let Ok(path) = root.join(target).canonicalize() else { return false };
    path.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("md"))
        && path.strip_prefix(root).is_ok_and(|p| p.starts_with(".claude/skills") || p.starts_with(".agents/skills"))
}

/// 把命令按管道拆成几段，引号里的 `|`（如 grep 正则 `"a\|b"`）不算管道。
/// 引号外出现 `;` `&` `>` `<` 反引号、换行，或 `||`，或任何地方有 `$(` / 反引号，就不认（返回 None）。
/// 只放过单独成词的 `2>/dev/null` 和 `2>&1`（模型常顺手加，只是不看报错）
fn pipe_segments(cmd: &str) -> Option<Vec<String>> {
    // 单独成词的 2>/dev/null、2>&1 拿掉（在结尾或管道前都行）
    let cmd = format!(" {} ", cmd.trim().replace('|', " | "));
    let cmd = cmd.replace(" 2>/dev/null ", " ").replace(" 2>&1 ", " ").replace(" 2>/dev/null ", " ").replace(" 2>&1 ", " ");
    let cmd = cmd.trim();
    if cmd.contains("$(") || cmd.contains('`') {
        return None;
    }
    let (mut segs, mut cur, mut q) = (Vec::new(), String::new(), None::<char>);
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match (q, c) {
            (Some(open), _) if c == open => { q = None; cur.push(c); }
            (Some('"'), '\\') => { cur.push(c); if let Some(n) = chars.next() { cur.push(n); } }
            (Some(_), _) => cur.push(c),
            (None, '"' | '\'') => { q = Some(c); cur.push(c); }
            (None, '\\') => { cur.push(c); if let Some(n) = chars.next() { cur.push(n); } }
            (None, '|') => {
                if chars.peek() == Some(&'|') { return None; }
                segs.push(std::mem::take(&mut cur));
            }
            (None, ';' | '&' | '>' | '<' | '\n' | '\r') => return None,
            (None, _) => cur.push(c),
        }
    }
    if q.is_some() {
        return None;
    }
    segs.push(cur);
    let segs: Vec<String> = segs.into_iter().map(|s| s.trim().to_string()).collect();
    (!segs.iter().any(|s| s.is_empty())).then_some(segs)
}

/// 把命令按 `&&`、`||`、`;`、换行拆成先后几步（引号里的不算）；单个 `&`（丢到后台）不认
fn chain_parts(cmd: &str) -> Option<Vec<String>> {
    let (mut parts, mut cur, mut q) = (Vec::new(), String::new(), None::<char>);
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match (q, c) {
            (Some(open), _) if c == open => { q = None; cur.push(c); }
            (Some('"'), '\\') | (None, '\\') => { cur.push(c); if let Some(n) = chars.next() { cur.push(n); } }
            (Some(_), _) => cur.push(c),
            // $'…' 里 \' 不是结尾，和普通引号对不上：不认
            (None, '$') if chars.peek() == Some(&'\'') => return None,
            // 注释到行尾为止：里面的撇号（don't）不是引号，不跳过的话会把后面几行当成引号里的文字
            (None, '#') if cur.is_empty() || cur.ends_with([' ', '\t']) => {
                while chars.peek().is_some_and(|n| *n != '\n') { chars.next(); }
            }
            (None, '"' | '\'') => { q = Some(c); cur.push(c); }
            (None, ';' | '\n') => parts.push(std::mem::take(&mut cur)),
            (None, '&') if chars.peek() == Some(&'&') => { chars.next(); parts.push(std::mem::take(&mut cur)); }
            (None, '|') if chars.peek() == Some(&'|') => { chars.next(); parts.push(std::mem::take(&mut cur)); }
            (None, '&') if cur.ends_with('>') => cur.push(c), // 2>&1
            (None, '&') => return None,
            (None, _) => cur.push(c),
        }
    }
    if q.is_some() { return None; }
    parts.push(cur);
    let parts: Vec<String> = parts.into_iter().map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect();
    (!parts.is_empty()).then_some(parts)
}

/// 只打印固定文字的 echo（模型拿来在几次查询之间加分隔线）
fn plain_echo(part: &str) -> bool {
    part.split_whitespace().next() == Some("echo") && !part.contains(['$', '`', '>', '<', '|'])
}

/// 管道后面接的只读过滤：head / tail / grep / wc / sort / uniq / jq，不带文件路径（只处理前面传来的输出）
fn read_only_filter(seg: &str) -> bool {
    let mut w = seg.split_whitespace();
    ["head", "tail", "grep", "rg", "wc", "sort", "uniq", "jq", "cut"].contains(&w.next().unwrap_or(""))
        && w.all(|t| { let t = t.trim_matches(|c| c == '"' || c == '\''); !t.starts_with('/') && !t.starts_with('~') && !t.contains("..") })
}

/// Pilot 自己的站点数据工具：`node <数据目录>/tools/site-data.cjs <数据目录>/sites/<站点>/cache …`，只读 Pilot 拉好的 JSON。
/// 任务说明里让模型用它查查询词等数据（计划、写内容都要），路径在工作区外面，单独认；后面只能用管道接只读过滤（head、jq 这类）
/// 也认用 `&&` / `;` 接起来的几次查询（效果复盘常一次查现在和 --prev 两段对比），中间可以夹 echo 分隔线
pub(crate) fn pilot_site_data_call(cmd: &str) -> bool {
    let Some(parts) = chain_parts(cmd) else { return false };
    parts.iter().any(|p| !plain_echo(p)) && parts.iter().all(|p| plain_echo(p) || site_data_pipeline(p))
}

/// 去掉命令里查站点数据的步骤，返回剩下的（用 ; 接起来）；一步都没有、或命令拆不开就返回 None
fn without_site_data(cmd: &str) -> Option<String> {
    let parts = chain_parts(cmd)?;
    // `for p in a b; do node … --page "$p"; done` 里的循环变量可以当查询参数
    let vars: Vec<&str> = parts.iter().filter_map(|p| p.strip_prefix("for ")?.split_whitespace().next()).collect();
    let is_data = |p: &str| {
        let p = p.strip_prefix("do ").unwrap_or(p);
        let mut plain = p.to_string();
        for v in &vars {
            // 只替换查询参数里的，工具和缓存目录的路径里带变量照样不认（那两段原样比对）
            plain = plain.replace(&format!("${{{v}}}"), "x");
            let pat = format!("${v}");
            let mut from = 0;
            while let Some(i) = plain[from..].find(&pat).map(|i| from + i) {
                let end = i + pat.len();
                // $p2 不是循环变量 p
                if plain[end..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') { from = end; continue }
                plain.replace_range(i..end, "x");
                from = i + 1;
            }
        }
        let paths = |s: &str| s.split('"').take(4).map(String::from).collect::<Vec<_>>();
        paths(&plain) == paths(p) && site_data_pipeline(&plain)
    };
    let mut found = false;
    let rest: Vec<String> = parts.iter().filter_map(|p| {
        if !is_data(p) { return Some(p.clone()) }
        found = true;
        p.starts_with("do ").then(|| "do echo".to_string())
    }).collect();
    found.then(|| if rest.is_empty() { "echo".into() } else { rest.join("; ") })
}

fn site_data_pipeline(cmd: &str) -> bool {
    let Some(segs) = pipe_segments(cmd) else { return false };
    let call = segs[0].as_str();
    if call.contains('$') || !segs[1..].iter().all(|s| read_only_filter(s)) {
        return false;
    }
    // 路径里有空格（Application Support），模型会给两段路径加双引号：按引号拆成 node / 工具 / 空白 / 缓存目录 / 其余参数
    let quoted: Vec<&str> = call.split('"').collect();
    let (Some(tool), Some(cache)) = (quoted.get(1), quoted.get(3)) else { return false };
    let Some(root) = tool.strip_suffix("/tools/site-data.cjs").map(Path::new) else { return false };
    quoted[0].trim() == "node"
        && quoted.get(2).is_some_and(|g| g.trim().is_empty())
        && root.join("sites.json").is_file()
        && Path::new(cache).strip_prefix(root.join("sites")).is_ok_and(|rest| rest.components().count() == 2 && rest.ends_with("cache"))
        && !cache.contains("..")
}

/// 只读的查看命令：用 && / || / ; 接起来的每一步、用 | 接起来的每一段（引号里的不算）都只读只打印：
/// find / ls / grep / cat / head / tail / wc / sort / awk / git log 这类；也认 `for f in …; do …; done` 循环。
/// 不能写文件：没有 > 重定向（2>/dev/null 除外），find 不带 -exec / -delete，sort 不带 -o，awk 程序里不带 > | system
fn read_only_command(cmd: &str) -> bool {
    let Some(parts) = chain_parts(cmd) else { return false };
    parts.iter().all(|p| {
        let p = p.as_str();
        // for f in a b c / do <命令> / done
        if p == "done" { return true }
        if let Some(rest) = p.strip_prefix("for ") { return rest.split_whitespace().nth(1) == Some("in") && !rest.contains("$(") && !rest.contains(['`', '<', '>', '|', '&', '(']) }
        let p = p.strip_prefix("do ").unwrap_or(p);
        plain_echo(p) || read_only_pipeline(p)
    })
}

fn read_only_pipeline(cmd: &str) -> bool {
    let Some(segs) = pipe_segments(cmd) else { return false };
    segs.iter().all(|seg| read_only_segment(seg))
}

fn read_only_segment(seg: &str) -> bool {
    let mut w = seg.split_whitespace();
    let first = w.next().unwrap_or("");
    let args: Vec<&str> = w.collect();
    let has = |f: &str| args.iter().any(|a| *a == f || a.starts_with(&format!("{f}=")));
    match first {
        "find" => !["-exec", "-execdir", "-delete", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf", "-fls"].iter().any(|f| has(f)),
        // 长参数可以缩写（--comp=…）：--o… 写文件、--co… 会跑别的程序
        "sort" => !args.iter().any(|a| a.starts_with("-o") || a.starts_with("--o") || a.starts_with("--co")),
        "uniq" => args.iter().all(|a| a.starts_with('-')),
        "awk" => awk_only_prints(seg, &args),
        "git" => ["log", "show", "diff", "status", "ls-files", "grep", "blame", "rev-parse", "shortlog"].contains(&args.first().copied().unwrap_or("")) && !seg.contains("--output")
            // 这几个会跑外部程序
            && !args.iter().any(|a| a.starts_with("-O") || a.starts_with("--op") || a.starts_with("--ext") || a.starts_with("--textconv")),
        "rg" => !args.iter().any(|a| { let a = a.trim_matches(|c| c == '"' || c == '\''); a.starts_with("--pre") || a.starts_with("--hostname-bin") }),
"sed" => sed_prints_lines(&args),
        "ls" | "grep" | "cat" | "head" | "tail" | "wc" | "jq" | "cut" | "paste" | "tr" | "column" | "printf" | "echo"
        | "test" | "[" | "basename" | "dirname" | "stat" | "du" | "pwd" | "date" | "diff" | "nl" | "true" | "realpath" => true,
        _ => false,
    }
}

/// awk 只打印、不写文件（print > f）也不接命令（print | c、"c" | getline、system）。
/// 正则里的 |（/^(a|b):/）不算：先把正则和字符串拿掉再看
fn awk_only_prints(seg: &str, args: &[&str]) -> bool {
    if seg.contains("system") || seg.contains("getline") || seg.contains("@") || args.iter().any(|a| a.starts_with("-f") || a.starts_with("--") || a.starts_with("-i") || a.starts_with("-l") || a.starts_with("-E")) {
        return false;
    }
    let (mut plain, mut open) = (String::new(), None::<char>);
    let mut chars = seg.chars();
    while let Some(c) = chars.next() {
        match open {
            Some(_) if c == '\\' => { chars.next(); }
            Some(o) => if c == o { open = None },
            None if c == '"' && seg.contains('\'') => open = Some('"'),
            // 除号前面是数字、变量名、右括号；正则前面不是
            None if c == '/' && plain.trim_end().chars().last().is_none_or(|p| "~({};,!&|'\"".contains(p)) => open = Some('/'),
            None => plain.push(c),
        }
    }
    open.is_none() && !plain.replace("||", "").contains('|') && !plain.split([';', '{', '}']).any(|s| s.contains("print") && s.contains('>'))
}

/// `sed -n 10,80p 文件`：只打印几行。别的 sed 写法（-i、w、e）不认
fn sed_prints_lines(args: &[&str]) -> bool {
    let ["-n", script, files @ ..] = args else { return false };
    let script = script.trim_matches(|c| c == '"' || c == '\'');
    script.ends_with('p') && script.chars().all(|c| c.is_ascii_digit() || matches!(c, ',' | ';' | 'p')) && files.iter().all(|f| !f.starts_with('-'))
}

/// 托管的 Antigravity 想跑的命令能不能放行：不在危险清单里；工作目录在这次任务的工作区里；
/// 命令里写到的绝对路径、`..` 路径不出工作区（系统程序、/tmp、/dev/null 除外），不碰家目录
fn managed_command_ok(raw: &serde_json::Value, work_dir: &Path) -> bool {
    let Some(cmd) = raw.get("CommandLine").or_else(|| raw.get("command")).and_then(|s| s.as_str()) else { return false };
    // 危险词清单是按字面找的：只读查看命令里的 deploy、published、route 只是要找的文字（grep "^published:"、find … deploy），
    // 不当真；其它命令照样按清单拦
    // 提交说明是写给人看的话，里面的 route、delete、~30% 也不当真
    let cmd = without_commit_message(cmd);
    let cmd = cmd.as_str();
    if cmd.trim().is_empty() || dangerous_step(cmd) || cmd.contains("$HOME") || cmd.contains("${HOME}") {
        return false;
    }
    let Ok(root) = work_dir.canonicalize() else { return false };
    let inside = |p: &Path| {
        // 还不存在的路径（要新建的文件）：看它最近的已有上级
        let mut probe = p.to_path_buf();
        loop {
            if let Ok(c) = probe.canonicalize() { return c.starts_with(&root) }
            if !probe.pop() { return false }
        }
    };
    for key in ["Cwd", "cwd", "WorkingDirectory", "Directory"] {
        if let Some(d) = raw.get(key).and_then(|s| s.as_str()).filter(|d| !d.trim().is_empty()) {
            if !inside(&root.join(d)) {
                return false;
            }
        }
    }
    let back = cd_returns_inside(cmd, &root);
    const SYSTEM: &[&str] = &["/dev/null", "/dev/stdout", "/dev/stderr", "/tmp", "/private/tmp", "/usr/", "/bin/", "/opt/homebrew/"];
    let seps = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '|' | '&' | '(' | ')' | '<' | '>' | '=' | '`');
    cmd.split(seps).filter(|t| !t.is_empty()).all(|t| {
        if t.starts_with('~') {
            return false;
        }
        if t.starts_with("..") {
            return back || inside(&root.join(t));
        }
        if !t.starts_with('/') || SYSTEM.iter().any(|s| t == s.trim_end_matches('/') || t.starts_with(s)) {
            return true;
        }
        // 正则、sed 表达式这类以 / 开头但不是路径的（/^title/）：第一段在磁盘上不存在就不当路径
        let first = t.trim_start_matches('/').split('/').next().unwrap_or("");
        first.is_empty() || !Path::new("/").join(first).exists() || inside(Path::new(t))
    })
}

/// 有没有哪一步命中危险清单：一步一步看，`npm run build && grep "^published:" dist` 里只读的那步、
/// `git add internal/routes.go` 和 `go test ./internal/router` 里的文件路径不当真。命令拆不开就整条按字面查
fn dangerous_step(cmd: &str) -> bool {
    if !crate::permit::is_dangerous(cmd) {
        return false;
    }
    let Some(parts) = chain_parts(cmd) else { return true };
    parts.iter().any(|p| {
        if !crate::permit::is_dangerous(p) || read_only_command(p) {
            return false;
        }
        // 只有普通单词的才去掉路径再查；带引号、变量、管道、重定向的照旧按字面查
        let words: Vec<&str> = p.split_whitespace().collect();
        if p.contains(['"', '\'', '`', '$', '|', '<', '>', '(', ')', '\\', '{', '}']) {
            return true;
        }
        let rest = match words[..] {
            ["git", "add", ref args @ ..] => args.iter().filter(|a| a.starts_with('-')).copied().collect::<Vec<_>>(),
            // -exec、-toolexec、-vettool 会跑别的程序
            ["go", "test" | "vet", ref args @ ..] if args.iter().any(|a| a.contains("exec") || a.contains("vettool")) => return true,
            ["go", "test" | "vet", ref args @ ..] => args.iter().filter(|a| !a.starts_with("./")).copied().collect(),
            _ => return true,
        };
        crate::permit::is_dangerous(&rest.join(" "))
    })
}

/// 命中了危险清单，但只是文字里提到（无人值守的 Claude 用，见 permit::respond_unattended）：
/// 写文章的内容、提交说明、只读查看命令里的 deploy、route 这类词。真要执行的、拆不清楚的都返回 false。
/// 命中密钥、外发、删文件、连服务器这些词的，一律不在这里放行
pub(crate) fn only_mentions_danger(cmd: &str) -> bool {
    // 查 Pilot 拉好的站点数据：页面网址里有 route、delete 不算（--page check-vps-return-route）
    if pilot_site_data_call(cmd) {
        return true;
    }
    let cmd = without_article_text(cmd);
    let cmd = without_commit_message(&cmd);
    !crate::permit::is_dangerous(&cmd) || (!cmd.contains("<<") && crate::permit::only_common_words(&cmd) && !dangerous_step(&cmd))
}

/// 去掉只当文字用的 heredoc 正文：`cat > 文章.md <<'EOF' … EOF`（只认写进文章类文件的）、
/// `git commit -m "$(cat <<'EOF' … EOF\n)"`。标记必须带引号（不带的话正文里的 $(…) 会被执行）；认不准的原样留着照查
fn without_article_text(cmd: &str) -> String {
    let lines: Vec<&str> = cmd.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut n = 0;
    while n < lines.len() {
        let line = lines[n];
        n += 1;
        let tag_at = |mark: &str| line.split_once(mark).and_then(|(head, rest)| {
            let q = rest.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
            let tag = rest[1..].strip_suffix(q)?;
            (!tag.is_empty() && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).then_some((head, tag))
        });
        let article = tag_at("<<").filter(|(head, _)| {
            head.trim().strip_prefix("cat >").map(|f| f.trim_start_matches('>').trim()).is_some_and(|f| {
                !f.is_empty() && f.chars().all(|c| c.is_alphanumeric() || "/._-[]".contains(c))
                    && [".md", ".mdx", ".markdown", ".txt", ".html", ".csv"].iter().any(|e| f.to_lowercase().ends_with(e))
            })
        });
        let commit = tag_at("\"$(cat <<").filter(|(head, _)| {
            let last = head.rsplit(['&', ';', '|']).next().unwrap_or("").trim_start();
            last.starts_with("git commit ") && [" -m ", " -am "].iter().any(|f| head.ends_with(f)) && !last.contains(['"', '\'', '`', '$'])
        });
        let Some((head, tag)) = article.or(commit) else { out.push(line.into()); continue };
        // 前面有没收口的引号或别的 heredoc：这一行可能只是里面的文字，真正的结尾在别处，不能照这里去掉
        let before = format!("{}\n{head}", out.join("\n"));
        if before.contains("<<") || chain_parts(&before).is_none() {
            out.push(line.into());
            continue;
        }
        let Some(end) = lines[n..].iter().position(|l| *l == tag).map(|i| n + i) else { out.push(line.into()); continue };
        if article.is_some() {
            out.push("cat".into());
            n = end + 1;
        } else if let Some(rest) = lines.get(end + 1).and_then(|l| l.trim_start().strip_prefix(")\"")) {
            // `)"` 后面还接着别的（&& git push）：留着照查
            out.push(format!("{}x{rest}", line.split_once("\"$(cat <<").map_or("", |(h, _)| h)));
            n = end + 2;
        } else {
            out.push(line.into());
        }
    }
    out.join("\n")
}

/// 把 `git commit -m "…"` 里引号中的说明换成 x。双引号里有 $ 或反引号的会被执行，原样留着照查
fn without_commit_message(cmd: &str) -> String {
    let Some(parts) = chain_parts(cmd) else { return cmd.to_string() };
    let mut out = cmd.to_string();
    for part in parts.iter().filter(|p| p.starts_with("git commit ")) {
        let (mut kept, mut rest) = (String::new(), part.as_str());
        // 从前往后找引号外的每一段引号，看它前面是不是 -m
        while let Some(i) = rest.find(['"', '\'', '\\']) {
            let q = rest[i..].chars().next().unwrap_or('"');
            if q == '\\' { break }
            let body = &rest[i + 1..];
            let mut esc = false;
            let Some(end) = body.char_indices().find(|(_, c)| {
                let hit = *c == q && !esc;
                esc = q == '"' && *c == '\\' && !esc;
                hit
            }).map(|(n, _)| n) else { break };
            kept.push_str(&rest[..i]);
            let flag = [" -m ", " -am ", " --message ", " --message=", " -m"].iter().any(|f| kept.ends_with(f));
            let runs = q == '"' && body[..end].contains(['$', '`']);
            if flag && !runs { kept.push('x') } else { kept.push_str(&rest[i..i + end + 2]) }
            rest = &body[end + 1..];
        }
        kept.push_str(rest);
        out = out.replacen(part.as_str(), &kept, 1);
    }
    out
}

/// `cd site && node x.mjs && cd .. && git status`：先进子目录再退回来，没出工作区（cexgc 被拦过）。
/// 只认全用 && 接、不带引号的：前一步没成，后面的就不会跑，所以能照着算当前在哪；别的写法照旧按工作区根目录算
fn cd_returns_inside(cmd: &str, root: &Path) -> bool {
    let plain = cmd.replace("2>&1", " ").replace("2>/dev/null", " ");
    let steps: Vec<&str> = plain.split("&&").map(str::trim).collect();
    if steps.iter().any(|s| s.contains([';', '|', '&', '<', '>', '(', ')', '`', '$', '"', '\'', '\\', '\n', '\r', '{', '}'])) {
        return false;
    }
    let mut at = root.to_path_buf();
    steps.iter().all(|step| {
        let words: Vec<&str> = step.split_whitespace().collect();
        if let ["cd", dir] = words[..] {
            let Ok(next) = at.join(dir).canonicalize() else { return false };
            at = next;
            return at.starts_with(root);
        }
        // 夹着别的 cd（带参数、pushd 这类）算不准；其它步骤里的 .. 按当时所在的目录算
        !words.iter().any(|w| matches!(*w, "cd" | "pushd" | "popd"))
            && words.iter().flat_map(|w| w.split('=')).filter(|w| w.starts_with(".."))
                .all(|w| at.join(w).canonicalize().is_ok_and(|p| p.starts_with(root)))
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn run_turn(
    brain: &str,
    registry: RunRegistry,
    conn: Connection,
    work_dir: String,
    model: String,
    mode: PermMode,
    effort: String,
    pending_dir: PathBuf,
    ssh_js: PathBuf,
    lease: Option<&crate::bridge::Lease>,
    session_ref: String,
    is_first: bool,
    system: Option<String>,
    message: String,
    turn_id: String,
    channel: Channel<TurnEvent>,
    api_key: String,
    plugin_dir: Option<PathBuf>,
) -> TurnResult {
    let fail = |e: String, session_ref: String| {
        let _ = channel.send(TurnEvent::Done {
            ok: false,
            error: e.clone(),
        });
        TurnResult {
            ok: false,
            text: String::new(),
            tools: vec![],
            error: e,
            session_ref,
            usage: None,
            limit_reset: None,
        }
    };

    let model = model.trim().to_string();
    if !model.is_empty() && (model.starts_with('-') || model.contains(char::is_whitespace)) {
        return fail(format!("无效的模型标识: {model}"), session_ref);
    }

    let antigravity = brain == "antigravity";
    let managed = antigravity && crate::site_runner::is_unattended(&turn_id);
    // 托管（无人值守）的放行范围由 antigravity_managed_permission 自己定，只分计划档和其它档；
    // 你自己开的对话和 Grok 一样，按你选的询问 / 自动 / 全自动档走 decide
    let mode = if managed && mode != PermMode::Plan { PermMode::Ask } else { mode };
    let _account_guard = if antigravity {Some(crate::agy_accounts::TURNS.read().await)} else {None};
    let account = if antigravity {
        let p = match crate::agy_accounts::Profile::current(!managed) {
            Ok(p) => p, Err(e) => return fail(e, session_ref),
        };
        if let Err(e)=p.verify_bound().await {return fail(e,session_ref)}
        Some(p)
    } else {None};
    let session_ref = if let Some(p)=&account {
        if !is_first && !session_ref.is_empty() {
            let (id,sid)=session_ref.strip_prefix("pilot-agy:").and_then(|r|r.split_once(':')).unwrap_or(("local",&session_ref));
            if id!=p.id(){return fail("这段对话属于另一个 Google 账号，请切回原账号或新建对话".into(),session_ref)}
            sid.to_string()
        } else {session_ref}
    }else{session_ref};
    let profile = if managed {
        match antigravity_managed_profile() {
            Ok(profile) => Some(profile),
            Err(e) => return fail(e, session_ref),
        }
    } else {
        None
    };
    let mut cmd = if antigravity {
        let Some(path) = crate::brains::antigravity_bin() else {
            return fail("请先安装官方 Antigravity CLI（agy）".into(), session_ref);
        };
        let mut cmd = crate::brains::antigravity_command(&path);
        if let Some(p)=&account{p.apply(&mut cmd);}
        cmd.args(["acp", "--sandbox"]);
        if let Some(profile) = &profile {
            let Some(name) = profile.path().file_name() else {
                return fail("Antigravity 托管配置目录无效".into(), session_ref);
            };
            if let Some(home)=account.as_ref().and_then(|p|p.home()){
                // Isolated HOME already has a fresh default app directory. Keep its OAuth slot.
                if std::fs::copy(profile.path().join("settings.json"), home.join(".gemini/antigravity-cli/settings.json")).is_err(){
                    return fail("无法准备独立账号的托管权限".into(),session_ref);
                }
            }else{cmd.arg("--app-data-dir").arg(name);}
            cmd.arg("--include-default-customizations=false");
        }
        cmd
    } else {
        let mut cmd = Command::new(crate::brains::resolve_bin("grok"));
        cmd.arg("agent");
        if let Some(p) = plugin_dir.as_deref() {
            cmd.args(["--plugin-dir", &p.to_string_lossy()]);
        }
        if !model.is_empty() {
            cmd.args(["--model", &model]);
        }
        if matches!(effort.as_str(), "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max") {
            cmd.args(["--reasoning-effort", &effort]);
        }
        if mode == PermMode::Full {
            cmd.arg("--always-approve");
        }
        cmd.arg("stdio");
        cmd
    };
    if antigravity {
        // Pilot checks out GitHub sites itself. Never forward its publishing credentials to agy.
        cmd.current_dir(&work_dir);
        if managed {
            for key in [
                "GH_TOKEN", "GITHUB_TOKEN", "CLOUDFLARE_API_TOKEN",
                "CLOUDFLARE_API_KEY", "SSH_AUTH_SOCK",
            ] {
                cmd.env_remove(key);
            }
        }
    } else {
        agent::apply_env_cwd(&mut cmd, &conn, &work_dir, &api_key, lease);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW：跑 CLI 不弹控制台

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return fail(
                format!("启动 {brain} 失败（确认已安装并登录）: {e}"),
                session_ref,
            )
        }
    };
    let mut stdin = match child.stdin.take() {
        Some(s) => s,
        None => return fail("ACP stdin 不可用".into(), session_ref),
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let pid = child.id();
    let (_canceled, mut kill_rx) = registry.register(&turn_id);

    let st = Arc::new(Mutex::new(State {
        text: String::new(),
        tools: Vec::new(),
        session_ref: session_ref.clone(),
        raw_tail: String::new(),
        managed_denied: false,
        denied_what: String::new(),
        expired: None,
    }));
    let err_buf = Arc::new(Mutex::new(String::new()));
    let err_task = stderr.map(|s| collect_stderr(s, err_buf.clone()));

    let drive_res: Result<Done, String> = match stdout {
        Some(out) => {
            let fut = drive(
                &mut stdin,
                out,
                &st,
                &channel,
                is_first,
                &session_ref,
                system.as_deref(),
                &message,
                &work_dir,
                mode,
                &pending_dir,
                &ssh_js,
                &turn_id,
                antigravity.then_some((model.as_str(), effort.as_str())),
                managed,
            );
            tokio::select! {
                r = fut => r,
                _ = &mut kill_rx => Err("已停止".into()),
            }
        }
        None => Err("ACP stdout 不可用".into()),
    };

    // 一轮一进程：无论结局如何都把整棵进程树带走（grok 还会派生命令子进程）。
    agent::kill_tree(pid);
    let _ = child.kill().await;
    let _ = child.wait().await;
    if let Some(t) = err_task {
        let _ = t.await;
    }
    let canceled = registry.is_canceled(&turn_id);
    registry.unregister(&turn_id);
    // 清掉本会话遗留的批准卡（取消/超时路径 req 文件不会自删）。
    permit::sweep_conv(&pending_dir, &turn_id);

    // 停在没人点的批准卡上（前面有用户主动停止的不算）
    let expired = match &drive_res {
        Ok(done) if !canceled && stopped_on_denial(done) => {
            let (step, tools) = { let g = st.lock().unwrap(); (g.expired.clone(), g.tools.clone()) };
            match step { Some(step) => Some(expired_note(&work_dir, &step, &tools).await), None => None }
        }
        _ => None,
    };

    let s = st.lock().unwrap();
    let err_text = err_buf.lock().unwrap().clone();

    let (ok, mut text, error) = match (&drive_res, canceled) {
        (_, true) => (false, s.text.clone(), "已停止".to_string()),
        (Ok(done), _) => match done.stop_reason.as_str() {
            "end_turn" if antigravity && crate::brains::antigravity_needs_verification(&s.text) => (
                false, String::new(), crate::brains::ANTIGRAVITY_VERIFY.into()
            ),
            // 额度用完时 Antigravity 不报错，把「⚠ Individual quota reached… Resets in 27h…」当成一条正常回复结束这一轮：
            // 当成功的话托管会记成「AI 没有做出任何改动」、接着拿它开新回合，一条条失败下去
            "end_turn" if antigravity && s.tools.is_empty() && antigravity_quota_notice(&s.text) => (false, s.text.clone(), s.text.trim().to_string()),
            "end_turn" if antigravity && antigravity_quota_stop(&s.text).is_some() =>
                (false, s.text.clone(), antigravity_quota_stop(&s.text).unwrap_or_default().to_string()),
            _ if s.managed_denied && stopped_on_denial(done) =>
                (false, String::new(), if s.denied_what.is_empty() { MANAGED_DENIED.into() } else { format!("{MANAGED_DENIED}：{}", s.denied_what) }),
            _ if expired.is_some() => (false, s.text.clone(), expired.clone().unwrap_or_default()),
            "end_turn" => (true, s.text.clone(), String::new()),
            // 用户在批准卡上点了拒绝：grok 会取消整轮——这是用户主动决定，不算错误。
            "cancelled" if done.cancel_category == "PermissionRejected" => {
                let t = if s.text.trim().is_empty() {
                    "已按你的选择拒绝了该操作，本轮到此为止。需要继续，直接说下一步怎么做。"
                        .to_string()
                } else {
                    s.text.clone()
                };
                (true, t, String::new())
            }
            other => (false, s.text.clone(), format!("模型终止（{other}）")),
        },
        (Err(e), _) => {
            // 补上 stderr / stdout 尾行的诊断线索（限流/欠费信息常在 stderr）。
            let hint = agent::last_nonempty(&err_text)
                .or_else(|| {
                    if s.raw_tail.is_empty() {
                        None
                    } else {
                        Some(s.raw_tail.clone())
                    }
                })
                .unwrap_or_default();
            let msg = if antigravity && [e.as_str(), &err_text, &s.text]
                .into_iter().any(crate::brains::antigravity_needs_verification)
            {
                crate::brains::ANTIGRAVITY_VERIFY.into()
            } else if hint.is_empty() || e.contains(&hint) {
                e.clone()
            } else {
                format!("{e}（{hint}）")
            };
            (false, s.text.clone(), msg)
        }
    };

    let usage = drive_res.as_ref().ok().and_then(|d| d.usage.clone());
    let limit_reset = if ok || expired.is_some() {
        None
    } else {
        agent::detect_usage_limit(&format!("{error}\n{err_text}\n{}", s.raw_tail))
    };
    let persisted_text = text.to_string();
    let clean_text = persisted_text.trim().to_string();
    text = clean_text;

    let _ = channel.send(TurnEvent::Done {
        ok,
        error: error.clone(),
    });
    TurnResult {
        ok,
        text,
        tools: s.tools.clone(),
        error,
        session_ref: if managed { String::new() }
            else if let Some(p)=account.as_ref().filter(|p|p.home().is_some()&&!s.session_ref.is_empty()){
                format!("pilot-agy:{}:{}",p.id(),s.session_ref)
            }else{s.session_ref.clone()},
        usage,
        limit_reset,
    }
}

/// 没人点批准卡而没执行的那一步：做什么，和要改的文件（命令没有）
#[derive(Clone, PartialEq, Debug)]
struct ExpiredStep {
    what: String,
    path: String,
}

/// 路径写成相对工作目录的，看着短
fn relative_to(work_dir: &str, path: &str) -> String {
    let root = Path::new(work_dir);
    let p = Path::new(path);
    let real = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    p.strip_prefix(root).or_else(|_| p.strip_prefix(&real)).unwrap_or(p).to_string_lossy().into_owned()
}

fn expired_step(params: &serde_json::Value) -> ExpiredStep {
    let (kind, _, cmd, _, arg, _, _) = permission_facts(params);
    let short = |s: &str| if s.chars().count() > 160 { format!("{}…", s.chars().take(160).collect::<String>()) } else { s.to_string() };
    if !cmd.is_empty() {
        return ExpiredStep { what: format!("运行命令 {}", short(cmd.lines().next().unwrap_or(""))), path: String::new() };
    }
    if matches!(kind.as_str(), "edit" | "move" | "delete") {
        return ExpiredStep { what: if kind == "delete" { "删除" } else { "修改" }.into(), path: arg };
    }
    ExpiredStep { what: short(&arg), path: String::new() }
}

/// 停在没人点的批准卡上：写清停在哪一步、这一轮前面改了哪些文件还没提交
async fn expired_note(work_dir: &str, step: &ExpiredStep, tools: &[ToolCall]) -> String {
    let stopped = relative_to(work_dir, &step.path);
    let mut note = format!("{CARD_EXPIRED}，停在：{}（这一步没有执行）", format!("{} {stopped}", step.what).trim());
    let mut edited: Vec<&str> = tools.iter().filter(|t| t.label == "edit").map(|t| t.detail.as_str()).collect();
    // 没执行的那一步也在工具清单里：去掉最后一次
    if let Some(i) = edited.iter().rposition(|p| !stopped.is_empty() && relative_to(work_dir, p) == stopped) {
        edited.remove(i);
    }
    let mut seen = std::collections::HashSet::new();
    edited.retain(|p| seen.insert(*p));
    // 按文件自己所在的仓库查：接着托管任务聊的时候，改的常常是站点主目录，不是对话的工作目录
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let (mut left, mut all_known) = (Vec::new(), true);
    for path in edited {
        let full = Path::new(work_dir).join(path);
        let (Some(dir), Some(name)) = (full.parent(), full.file_name().and_then(|n| n.to_str())) else { continue };
        let spec = format!(":(literal){name}");
        let args = ["status", "--porcelain", "--untracked-files=all", "--", spec.as_str()];
        match tokio::time::timeout_at(deadline, crate::site_git::git_ok(dir, &args, "")).await {
            Ok(Ok(out)) if out.is_empty() => continue, // 已经提交了
            Ok(Ok(_)) => {}
            _ => all_known = false, // 不是 git 文件夹 / 查不出来：只说改过
        }
        left.push(relative_to(work_dir, path));
    }
    if !left.is_empty() {
        let head = if all_known { "前面已经改了、还没提交" } else { "前面已经改了" };
        let more = if left.len() > 8 { format!(" 等 {} 个文件", left.len()) } else { String::new() };
        note.push_str(&format!("\n{head}：{}{more}", left.iter().take(8).cloned().collect::<Vec<_>>().join("、")));
    }
    note
}

/// 协议主驱动：握手 → 建/载会话 → 发 prompt → 消费流直到 prompt 响应。
/// 顺序执行（权限等待期间不读流——agent 此刻本就阻塞在等我们应答）。
#[allow(clippy::too_many_arguments)]
async fn drive(
    stdin: &mut ChildStdin,
    stdout: tokio::process::ChildStdout,
    st: &Arc<Mutex<State>>,
    ch: &Channel<TurnEvent>,
    is_first: bool,
    session_ref: &str,
    system: Option<&str>,
    message: &str,
    work_dir: &str,
    mode: PermMode,
    pending_dir: &Path,
    ssh_js: &Path,
    conv_id: &str,
    antigravity: Option<(&str, &str)>,
    managed: bool,
) -> Result<Done, String> {
    let mut reader = BufReader::new(stdout);
    let managed_root = managed.then(|| Path::new(work_dir));
    let hs = std::time::Duration::from_secs(HANDSHAKE_TIMEOUT_SECS);

    send(stdin, &serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": 1,
            // 不给 fs/terminal 能力：文件与命令都由 grok 自己的内置工具执行（同无头行为），
            // Pilot 只做流渲染与权限裁决。
            "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false }
        }
    })).await?;
    tokio::time::timeout(
        hs,
        pump(
            stdin,
            &mut reader,
            st,
            ch,
            1,
            false,
            mode,
            pending_dir,
            ssh_js,
            conv_id,
            managed_root,
        ),
    )
    .await
    .map_err(|_| "ACP initialize 超时".to_string())??;

    let sid = if is_first {
        let mut params = serde_json::json!({ "cwd": work_dir, "mcpServers": [] });
        if let Some(sys) = system.filter(|_| antigravity.is_none()) {
            // _meta.rules＝追加到系统提示（append 语义，实测生效）；绝不用 systemPromptOverride
            //（那是整体替换，会把 grok 自身的代理框架掀掉）。
            params["_meta"] = serde_json::json!({ "rules": sys });
        }
        let res = tokio::time::timeout(hs, async {
            send(stdin, &serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": params })).await?;
            pump(stdin, &mut reader, st, ch, 2, false, mode, pending_dir, ssh_js, conv_id, managed_root).await
        })
        .await
        .map_err(|_| "ACP 建会话超时".to_string())??;
        let sid = res
            .get("sessionId")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string();
        if sid.is_empty() {
            return Err("ACP 未返回会话 id".into());
        }
        sid
    } else {
        tokio::time::timeout(hs, async {
            send(
                stdin,
                &serde_json::json!({
                    "jsonrpc": "2.0", "id": 2, "method": "session/load",
                    "params": { "sessionId": session_ref, "cwd": work_dir, "mcpServers": [] }
                }),
            )
            .await?;
            pump(
                stdin,
                &mut reader,
                st,
                ch,
                2,
                false,
                mode,
                pending_dir,
                ssh_js,
                conv_id,
                managed_root,
            )
            .await
        })
        .await
        .map_err(|_| "ACP 载入会话超时".to_string())??;
        session_ref.to_string()
    };
    st.lock().unwrap().session_ref = sid.clone();

    if let Some((model, effort)) = antigravity {
        let execution = if mode == PermMode::Plan { "plan" } else { "default" };
        // Set model before thought level because the supported levels depend on the model.
        for (id, (config, value)) in [(4, ("mode", execution)), (5, ("model", model)), (6, ("thought_level", effort))] {
            if value.is_empty() { continue; }
            tokio::time::timeout(hs, async {
                send(stdin, &serde_json::json!({
                    "jsonrpc": "2.0", "id": id, "method": "session/set_config_option",
                    "params": { "sessionId": sid, "configId": config, "value": value }
                })).await?;
                let response = pump(stdin, &mut reader, st, ch, id, false, mode, pending_dir, ssh_js, conv_id, managed_root).await?;
                if !response["configOptions"].as_array().is_some_and(|options| {
                    options.iter().any(|option| option["id"] == config && option["currentValue"] == value)
                }) {
                    return Err(format!("Antigravity 未确认设置 {config} = {value}"));
                }
                Ok::<(), String>(())
            }).await.map_err(|_| format!("Antigravity 设置 {config} 超时"))??;
        }
    }

    let mut prompt = match (antigravity, system.filter(|_| is_first)) {
        (Some(_), Some(system)) => format!("{system}\n\n{message}"),
        _ => message.to_string(),
    };

    if managed {
        // 和 antigravity_managed_permission 放行的范围一致，别让模型以为不能跑命令（dzpto：被告知只能用文件工具，构建要的生成命令没人跑）
        prompt.push_str(if mode == PermMode::Plan {
            "\n\n托管计划回合是只读的：不要修改文件；可以运行 Pilot 的站点数据工具（node …/tools/site-data.cjs）和 find、ls、grep、cat 这类只读命令；node -e、python3 -c 这类脚本和构建会被拒绝。路径写当前工作目录下的相对路径，不要写站点原来文件夹的绝对路径。"
        } else {
            "\n\n托管回合：可以在当前工作树里运行构建、检查、站点自己的脚本和 git add / git commit；推送、部署、删除文件、联网和工作树以外的路径会被拒绝。上线由 Pilot 执行。这一轮没有网络，截图工具和手机工具用不了：缺的截图写进 .pilot/todo.json。请报告改动。"
        });
    }
    send(
        stdin,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": { "sessionId": sid, "prompt": [{ "type": "text", "text": prompt }] }
        }),
    )
    .await?;
    // prompt 阶段不设总超时：长任务合法，取消交给停止按钮（外层 select 杀进程）。
    let res = pump(
        stdin,
        &mut reader,
        st,
        ch,
        3,
        true,
        mode,
        pending_dir,
        ssh_js,
        conv_id,
        managed_root,
    )
    .await?;
    let mut done = prompt_done(&res, antigravity.is_some());

    // agy 有一个工具请求被拒绝，就把整轮结束掉，前面读过、改过的全白费（chainvar：查了 37 步，最后想看一眼 .git 被拦）。
    // 在同一段会话里告诉它哪一步不行，让它换个做法接着做；放行范围不变，连着几次都停在被拦的地方才算失败
    for n in 0..MANAGED_CONTINUES {
        let (denied, gap) = {
            let mut g = st.lock().unwrap();
            if !managed || !g.managed_denied || !stopped_on_denial(&done) { break }
            g.managed_denied = false;
            let gap = continue_gap(&g.text);
            g.text.push_str(gap);
            (std::mem::take(&mut g.denied_what), gap)
        };
        if !gap.is_empty() { let _ = ch.send(TurnEvent::Delta { text: gap.into() }); }
        let id = 10 + n;
        send(stdin, &serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": { "sessionId": sid, "prompt": [{ "type": "text", "text": continue_prompt(&denied, mode, work_dir) }] }
        })).await?;
        let res = pump(stdin, &mut reader, st, ch, id, true, mode, pending_dir, ssh_js, conv_id, managed_root).await?;
        let next = prompt_done(&res, antigravity.is_some());
        done = Done { usage: add_usage(done.usage, next.usage), ..next };
    }
    Ok(done)
}

/// 托管回合停在被拦的工具请求上时，同一段会话里最多接着做几次
const MANAGED_CONTINUES: u64 = 4;

fn stopped_on_denial(done: &Done) -> bool {
    done.stop_reason == "end_turn" || (done.stop_reason == "cancelled" && done.cancel_category == "PermissionRejected")
}

/// 被拦后接着做的提示：说清哪一步不行；只是查看就换写法，不许做的事不要换法子绕
fn continue_prompt(denied: &str, mode: PermMode, work_dir: &str) -> String {
    let scope = if mode == PermMode::Plan {
        "这一轮是只读的：查看用文件工具，或 find、ls、grep、cat 这类命令，一条命令只做一件事；查站点数据用 site-data 工具。"
    } else {
        "推送、部署、删除文件、联网和工作树以外的路径都不能用；编辑用文件工具，构建和提交照常在工作树里跑，一条命令只做一件事。"
    };
    format!("刚才这一步被 Pilot 的托管权限拒绝了，没有执行：{denied}\n{scope}\n当前工作目录是 {work_dir}，路径写相对这里的（长路径容易抄错，抄错了也会被当成工作区外拒绝）。\n如果只是想查看信息，换成允许的写法；如果是不允许的操作，不要换别的办法去做它，跳过。前面做的都还在，不用重来，请接着完成原来的任务，并按原来的要求给出最后的回复；没有它就做不完的，说明原因。")
}

fn add_usage(a: Option<TurnUsage>, b: Option<TurnUsage>) -> Option<TurnUsage> {
    match (a, b) {
        (Some(a), Some(b)) => Some(TurnUsage {
            input: a.input + b.input, output: a.output + b.output,
            cache_read: a.cache_read + b.cache_read, cache_create: a.cache_create + b.cache_create,
        }),
        (a, b) => a.or(b),
    }
}

fn prompt_done(res: &serde_json::Value, antigravity: bool) -> Done {

    let stop_reason = res
        .get("stopReason")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let meta = &res["_meta"];
    Done {
        stop_reason,
        cancel_category: meta
            .get("cancellationCategory")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        usage: if antigravity {
            antigravity_usage(&res["usage"])
        } else {
            usage_from_meta(meta)
        },
    }
}

/// 读流直到等到 `want_id` 的响应：期间处理 agent 的请求（权限）与通知（流式渲染）。
/// streaming=false 时忽略 session/update（session/load 的历史重放不进本轮渲染）。
#[allow(clippy::too_many_arguments)]
async fn pump(
    stdin: &mut ChildStdin,
    reader: &mut BufReader<tokio::process::ChildStdout>,
    st: &Arc<Mutex<State>>,
    ch: &Channel<TurnEvent>,
    want_id: u64,
    streaming: bool,
    mode: PermMode,
    pending_dir: &Path,
    ssh_js: &Path,
    conv_id: &str,
    managed_root: Option<&Path>,
) -> Result<serde_json::Value, String> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .await
            .map_err(|e| format!("读取 ACP 输出失败: {e}"))?;
        if n == 0 {
            return Err("ACP 进程意外退出".into());
        }
        let cow = String::from_utf8_lossy(&buf);
        let line = cow.trim_end_matches(['\n', '\r']);
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
            let t: String = line.trim().chars().take(300).collect();
            st.lock().unwrap().raw_tail = t;
            continue;
        };
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        if !method.is_empty() {
            if msg.get("id").is_some() {
                // agent → client 请求：目前只有权限一种要真正处理；其余一律「不支持」，
                // 让 agent 走兜底（我们没有声明 fs/terminal 能力，正常不会有别的请求）。
                if method == "session/request_permission" {
                    let allow = if let Some(root) = managed_root {
                        antigravity_managed_permission(&msg["params"], root, mode)
                    } else {
                        let answer = decide_and_wait(&msg["params"], mode, pending_dir, ssh_js, conv_id).await;
                        // 过期和你点了拒绝不一样：记下停在哪，好让你回来接着做
                        st.lock().unwrap().expired = answer.is_none().then(|| expired_step(&msg["params"]));
                        answer.unwrap_or(false)
                    };
                    let mut options = msg["params"]["options"].clone();
                    if managed_root.is_some() {
                        if !allow {
                            let mut g = st.lock().unwrap();
                            g.managed_denied = true;
                            if g.denied_what.is_empty() { g.denied_what = denied_label(&msg["params"]["toolCall"]); }
                        }
                        if let Some(list) = options.as_array_mut() {
                            list.retain(|option| matches!(option["kind"].as_str(), Some("allow_once" | "reject_once")));
                        }
                    }
                    let out = permission_response(&msg["id"], &options, allow);
                    send(stdin, &out).await?;
                } else {
                    send(stdin, &serde_json::json!({
                        "jsonrpc": "2.0", "id": msg["id"], "error": { "code": -32601, "message": "not supported" }
                    })).await?;
                }
            } else if streaming && method == "session/update" {
                let update = &msg["params"]["update"];
                match update.get("sessionUpdate").and_then(|value| value.as_str()) {
                    Some("agent_thought_chunk") => {
                        let _ = ch.send(TurnEvent::Activity {
                            activity_id: "native:reasoning".into(),
                            label: "reasoning".into(),
                            detail: String::new(),
                            error: String::new(),
                            status: "running".into(),
                            kind: "reasoning".into(),
                            phase: "正在分析与规划".into(),
                            current: None,
                            total: None,
                        });
                    }
                    Some("tool_call" | "agent_message_chunk") => {
                        let _ = ch.send(TurnEvent::Activity {
                            activity_id: "native:reasoning".into(),
                            label: String::new(),
                            detail: String::new(),
                            error: String::new(),
                            status: "completed".into(),
                            kind: "reasoning".into(),
                            phase: String::new(),
                            current: None,
                            total: None,
                        });
                    }
                    _ => {}
                }
                if let Some((activity_id, label, detail, error, status)) =
                    grok_activity_update(update)
                {
                    let _ = ch.send(TurnEvent::Activity {
                        activity_id,
                        kind: agent::activity_kind(&label).into(),
                        label,
                        detail,
                        error,
                        status,
                        phase: String::new(),
                        current: None,
                        total: None,
                    });
                }
                if let Some((label, detail, delta)) = parse_update(update) {
                    if let Some(text) = delta {
                        {
                            let mut g = st.lock().unwrap();
                            // 被拦之后又说话了：它自己接着往下做了，不算停在被拦的地方
                            if !text.trim().is_empty() { g.managed_denied = false; g.denied_what.clear(); g.expired = None; }
                            g.text.push_str(&text);
                        }
                        let _ = ch.send(TurnEvent::Delta { text });
                    } else {
                        {
                            let mut g = st.lock().unwrap();
                            let at = crate::convo::utf16_len(&g.text);
                            g.tools.push(ToolCall { label: label.clone(), detail: detail.clone(), at });
                        }
                        let _ = ch.send(TurnEvent::Tool { label, detail });
                    }
                }
            }
            continue;
        }
        // 响应帧：只认我们等的 id（agent 偶发自导自演的 "skills-reload" 响应帧，忽略）。
        if msg.get("id").and_then(|i| i.as_u64()) == Some(want_id) {
            if let Some(err) = msg.get("error") {
                let m = err
                    .get("message")
                    .and_then(|s| s.as_str())
                    .unwrap_or("未知错误");
                return Err(format!("ACP: {m}"));
            }
            return Ok(msg
                .get("result")
                .cloned()
                .unwrap_or(serde_json::Value::Null));
        }
    }
}

/// stderr 收集（诊断用：限流/欠费/升级提示都打在这）。用 tokio::spawn 而非 tauri 运行时，
/// 让 #[ignore] 的真机集成测试能在普通 tokio 里跑通整条 run_turn 路径。
fn collect_stderr(
    reader: tokio::process::ChildStderr,
    sink: Arc<Mutex<String>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut r = BufReader::new(reader);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let cow = String::from_utf8_lossy(&buf);
                    let mut s = sink.lock().unwrap();
                    s.push_str(cow.trim_end_matches(['\n', '\r']));
                    s.push('\n');
                }
            }
        }
    })
}

async fn send(stdin: &mut ChildStdin, msg: &serde_json::Value) -> Result<(), String> {
    let mut line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| format!("写入 grok stdin 失败: {e}"))?;
    stdin
        .flush()
        .await
        .map_err(|e| format!("写入 grok stdin 失败: {e}"))
}

// ---- 流事件解析（纯函数，夹具可测）----

fn grok_activity_update(u: &serde_json::Value) -> Option<(String, String, String, String, String)> {
    let update = u.get("sessionUpdate").and_then(|value| value.as_str())?;
    let activity_id = u
        .get("toolCallId")
        .and_then(|value| value.as_str())?
        .to_string();
    match update {
        "tool_call" => {
            let (label, fallback_detail) = tool_card(u);
            let detail = u
                .pointer("/rawInput/description")
                .and_then(|value| value.as_str())
                .unwrap_or(&fallback_detail)
                .chars()
                .take(200)
                .collect();
            Some((activity_id, label, detail, String::new(), "running".into()))
        }
        "tool_call_update" => {
            let status = match u.get("status").and_then(|value| value.as_str()) {
                Some("completed") => "completed",
                Some("failed") => "failed",
                Some("cancelled" | "canceled") => "canceled",
                Some("pending" | "in_progress" | "running") => "running",
                _ => return None,
            };
            let error = if status == "failed" {
                agent::failure_detail(u)
            } else {
                String::new()
            };
            Some((
                activity_id,
                String::new(),
                String::new(),
                error,
                status.into(),
            ))
        }
        _ => None,
    }
}

/// session/update → 渲染事件：Some((_,_,Some(text)))＝文本增量；Some((label,detail,None))＝工具卡；
/// None＝忽略（思考流、历史重放的 user_message_chunk、计划等）。工具更新帧由
/// `grok_activity_update` 消费，不再伪装成新的命令卡。
pub(crate) fn parse_update(u: &serde_json::Value) -> Option<(String, String, Option<String>)> {
    match u.get("sessionUpdate").and_then(|s| s.as_str()) {
        Some("agent_message_chunk") => {
            let t = u["content"].get("text").and_then(|t| t.as_str())?;
            Some((String::new(), String::new(), Some(t.to_string())))
        }
        Some("tool_call") => {
            let (label, detail) = tool_card(u);
            Some((label, detail, None))
        }
        _ => None,
    }
}

/// 工具卡：label 与另两家词汇对齐（命令类＝exec，同 codex；detail＝命令本体）。
fn tool_card(u: &serde_json::Value) -> (String, String) {
    let meta = &u["_meta"]["x.ai/tool"];
    let name = meta
        .get("name")
        .and_then(|s| s.as_str())
        .or_else(|| u.get("name").and_then(|s| s.as_str()))
        .or_else(|| u.get("title").and_then(|s| s.as_str()))
        .unwrap_or("tool");
    let raw = &u["rawInput"];
    let label = match name {
        "run_terminal_command" | "run_command" => "exec",
        "read_file" => "read",
        "search_replace" | "write_file" | "create_file" | "edit_file" | "replace_file_content" | "multi_replace_file_content" => "edit",
        "web_search" => "search",
        "web_fetch" => "fetch",
        "list_dir" => "ls",
        "grep" => "grep",
        other => other,
    };
    let detail = raw
        .get("command")
        .and_then(|s| s.as_str())
        .or_else(|| raw.get("file_path").and_then(|s| s.as_str()))
        .or_else(|| raw.get("path").and_then(|s| s.as_str()))
        .or_else(|| raw.get("url").and_then(|s| s.as_str()))
        .or_else(|| raw.get("query").and_then(|s| s.as_str()))
        .or_else(|| raw.get("CommandLine").and_then(|s| s.as_str()))
        .or_else(|| raw.get("Path").and_then(|s| s.as_str()))
        .or_else(|| raw.get("TargetFile").and_then(|s| s.as_str()))
        .or_else(|| raw.get("description").and_then(|s| s.as_str()))
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            u.get("title")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| raw.to_string())
        });
    (label.to_string(), detail.chars().take(200).collect())
}

/// prompt 响应 _meta → 本轮用量。顶层字段＝最后一次模型调用（inputTokens 为**全量**上下文，
/// 含缓存），与 claude「最后一条 assistant 的 usage＝会话大小」同口径：
/// input 取未缓存部分，ctx = input + cache_read 复原全量。
pub(crate) fn usage_from_meta(meta: &serde_json::Value) -> Option<TurnUsage> {
    let g = |k: &str| meta.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
    let input_full = g("inputTokens");
    let cached = g("cachedReadTokens");
    let output = g("outputTokens");
    if input_full + cached + output == 0 {
        return None;
    }
    Some(TurnUsage {
        input: input_full.saturating_sub(cached),
        output,
        cache_read: cached,
        cache_create: 0,
    })
}

fn antigravity_usage(usage: &serde_json::Value) -> Option<TurnUsage> {
    usage.as_object()?;
    let tokens = |key| usage[key].as_u64().unwrap_or(0);
    Some(TurnUsage {
        input: tokens("inputTokens"),
        output: tokens("outputTokens"),
        cache_read: tokens("cachedReadTokens"),
        cache_create: tokens("cachedWriteTokens"),
    })
}

// ---- 权限桥 ----

#[derive(PartialEq, Debug)]
pub(crate) enum Decision {
    Allow,
    Deny,
    /// 弹批准卡（dangerous 控制卡片的红色强调）。
    Card {
        dangerous: bool,
    },
}

/// 档位 × 工具类别 → 裁决。对齐 claude 档位语义：
/// 只读（read/search/think 或标 read_only）任何档位直接放行（claude 的钩子同样放行只读）；
/// full 全放；plan 非只读一律拒；ask 非只读全弹卡；
/// auto＝acceptEdits 语义：编辑放行、命令安全放行、危险命令/网络抓取/删除弹卡、未知弹卡（安全侧）。
pub(crate) fn decide(
    mode: PermMode,
    kind: &str,
    read_only: bool,
    cmd: &str,
    ssh_js: &str,
) -> Decision {
    if read_only || matches!(kind, "read" | "search" | "think") {
        return Decision::Allow;
    }
    // AI 桥调用自带 Pilot 侧确认（bridge.rs，在 Rust 里）→ 这里放行，否则同一条远程命令弹两张卡。
    // 与 claude 钩子里的 BRIDGE 正则同一判定（permit::is_bridge_cmd）。plan 档仍旧拒：不动手就是不动手。
    if mode != PermMode::Plan && kind == "execute" && permit::is_bridge_cmd(cmd, ssh_js) {
        return Decision::Allow;
    }
    match mode {
        PermMode::Full => Decision::Allow,
        PermMode::Plan => Decision::Deny,
        PermMode::Ask => Decision::Card {
            dangerous: kind == "fetch" || kind == "delete" || permit::is_dangerous(cmd),
        },
        PermMode::Auto => match kind {
            "edit" | "move" => Decision::Allow,
            "execute" => {
                if permit::is_dangerous(cmd) {
                    Decision::Card { dangerous: true }
                } else {
                    Decision::Allow
                }
            }
            "fetch" | "delete" => Decision::Card { dangerous: true },
            _ => Decision::Card { dangerous: false },
        },
    }
}

/// 从 ACP 权限请求里抽（kind, read_only, cmd, desc, arg, tool 展示名, toolCallId）。
pub(crate) fn permission_facts(
    params: &serde_json::Value,
) -> (String, bool, String, String, String, String, String) {
    let tc = &params["toolCall"];
    let meta = &tc["_meta"]["x.ai/tool"];
    let kind = tc
        .get("kind")
        .and_then(|s| s.as_str())
        .or_else(|| meta.get("kind").and_then(|s| s.as_str()))
        .unwrap_or("")
        .to_string();
    let read_only = meta
        .get("read_only")
        .and_then(|b| b.as_bool())
        .unwrap_or(false);
    let raw = &tc["rawInput"];
    let cmd = raw
        .get("command").or_else(|| raw.get("CommandLine"))
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let desc = raw
        .get("description")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let arg = raw
        .get("url")
        .and_then(|s| s.as_str())
        .or_else(|| raw.get("file_path").and_then(|s| s.as_str()))
        .or_else(|| raw.get("path").and_then(|s| s.as_str()))
        .or_else(|| raw.get("Path").or_else(|| raw.get("TargetFile")).and_then(|s| s.as_str()))
        .or_else(|| tc.get("title").and_then(|s| s.as_str()))
        .unwrap_or("")
        .to_string();
    // 展示名对齐 claude 工具词汇：前端 permitDesc 按 Bash/WebFetch/Write 合成人话标题。
    let tool = match kind.as_str() {
        "execute" => "Bash".to_string(),
        "fetch" => "WebFetch".to_string(),
        "edit" | "move" | "delete" => "Write".to_string(),
        _ => meta
            .get("name")
            .and_then(|s| s.as_str())
            .or_else(|| tc.get("title").and_then(|s| s.as_str()))
            .unwrap_or("tool")
            .to_string(),
    };
    let call_id = tc
        .get("toolCallId")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    (kind, read_only, cmd, desc, arg, tool, call_id)
}

/// 裁决 + 需要时弹卡等待。写卡失败、文件损坏 → 拒绝（fail-closed）；没人点到过期 → None（也不执行，但和你点了拒绝分开）。
async fn decide_and_wait(
    params: &serde_json::Value,
    mode: PermMode,
    pending_dir: &Path,
    ssh_js: &Path,
    conv_id: &str,
) -> Option<bool> {
    let (kind, read_only, cmd, desc, arg, tool, call_id) = permission_facts(params);
    match decide(mode, &kind, read_only, &cmd, &ssh_js.to_string_lossy()) {
        Decision::Allow => Some(true),
        Decision::Deny => Some(false),
        Decision::Card { dangerous } => {
            let id = card_id(&call_id);
            let payload = serde_json::json!({
                "id": id, "conv": conv_id, "tool": tool, "cmd": cmd,
                "input": params["toolCall"]["rawInput"],
                "dangerous": dangerous, "mode": mode.as_str(),
                "ts": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0),
                "desc": desc, "arg": arg,
            });
            wait_card(pending_dir, &id, &payload).await
        }
    }
}

/// 批准卡 id：优先复用 toolCallId（已是 uuid 形态），字符不合白名单就换本地 uuid——
/// 必须过 permit::respond 的 safe_id 校验，否则前端点了也应答不进来。
fn card_id(call_id: &str) -> String {
    let ok = !call_id.is_empty()
        && call_id.len() <= 128
        && call_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if ok {
        call_id.to_string()
    } else {
        format!("g{}", uuid::Uuid::new_v4().simple())
    }
}

/// 写批准卡请求文件并轮询应答；任何 IO 失败 → 拒绝（fail-closed）；没人点到过期 → None。
async fn wait_card(pending_dir: &Path, id: &str, payload: &serde_json::Value) -> Option<bool> {
    if std::fs::create_dir_all(pending_dir).is_err() {
        return Some(false);
    }
    let req = pending_dir.join(format!("{id}.req.json"));
    let resp = pending_dir.join(format!("{id}.resp.json"));
    let Ok(body) = serde_json::to_vec(payload) else {
        return Some(false);
    };
    if std::fs::write(&req, body).is_err() {
        return Some(false);
    }
    let deadline = std::time::Instant::now() + card_timeout();
    loop {
        if let Some(allow) = poll_card_once(&req, &resp) {
            return Some(allow);
        }
        if std::time::Instant::now() > deadline {
            let _ = std::fs::remove_file(&req);
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
}

/// 查看一次应答文件：Some(决定)＝已应答（连带清理两份文件）；None＝还没人点。
/// 应答文件损坏按拒绝处理（fail-closed）。
pub(crate) fn poll_card_once(req: &Path, resp: &Path) -> Option<bool> {
    if !resp.exists() {
        return None;
    }
    let allow = std::fs::read(resp)
        .ok()
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .and_then(|v| {
            v.get("decision")
                .and_then(|d| d.as_str())
                .map(|d| d == "allow")
        })
        .unwrap_or(false);
    let _ = std::fs::remove_file(resp);
    let _ = std::fs::remove_file(req);
    Some(allow)
}

/// 组装权限应答：按 allow 选 allow_once / reject_once 选项；找不到对应选项时
/// 落到任何 reject 类选项，再不行就 cancelled（等效拒绝——fail-closed）。
pub(crate) fn permission_response(
    id: &serde_json::Value,
    options: &serde_json::Value,
    allow: bool,
) -> serde_json::Value {
    let pick = |want: &str| {
        options.as_array().and_then(|a| {
            a.iter()
                .find(|o| {
                    o.get("kind")
                        .and_then(|k| k.as_str())
                        .map(|k| k.contains(want))
                        .unwrap_or(false)
                })
                .and_then(|o| o.get("optionId").and_then(|s| s.as_str()))
                .map(|s| s.to_string())
        })
    };
    let opt = if allow { pick("allow") } else { None }.or_else(|| pick("reject"));
    match opt {
        Some(option_id) => serde_json::json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "outcome": { "outcome": "selected", "optionId": option_id } }
        }),
        None => serde_json::json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "outcome": { "outcome": "cancelled" } }
        }),
    }
}

#[cfg(test)]
mod tests {
    /// 没人点批准卡：不执行、也不算你拒绝；写清停在哪、前面改了哪些还没提交（excxf 改完中文停在英文，没人知道）
    #[tokio::test]
    async fn an_unanswered_card_says_where_it_stopped() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("站点 a");
        std::fs::create_dir_all(repo.join("web")).unwrap();
        for f in ["web/zh.html", "web/en.html", "web/done.html"] { std::fs::write(repo.join(f), "x").unwrap(); }
        let git = |args: &[&str]| assert!(std::process::Command::new("git").args(args).current_dir(&repo).status().unwrap().success());
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@example.test", "commit", "-qm", "x"]);
        std::fs::write(repo.join("web/zh.html"), "y").unwrap();
        std::fs::write(repo.join("web/新页.html"), "y").unwrap();
        let abs = |f: &str| repo.join(f).to_string_lossy().into_owned();
        let tool = |label: &str, detail: String| ToolCall { label: label.into(), detail, at: 0 };
        let tools = [tool("read", abs("web/zh.html")), tool("edit", abs("web/done.html")), tool("edit", abs("web/zh.html")), tool("edit", abs("web/新页.html")), tool("edit", abs("web/en.html"))];
        let dir = repo.to_string_lossy().into_owned();
        let step = expired_step(&json!({"toolCall": {"kind": "edit", "name": "write_file", "rawInput": {"TargetFile": abs("web/en.html")}}}));
        let note = expired_note(&dir, &step, &tools).await;
        assert_eq!(note, format!("{CARD_EXPIRED}，停在：修改 web/en.html（这一步没有执行）\n前面已经改了、还没提交：web/zh.html、web/新页.html"));
        // 同一个文件前面改过一次、第二次停住：前面那次照样列出来
        let step = ExpiredStep { what: "修改".into(), path: abs("web/zh.html") };
        assert!(expired_note(&dir, &step, &[tools[2].clone(), tools[2].clone()]).await.contains("还没提交：web/zh.html"));
        let step = expired_step(&json!({"toolCall": {"kind": "execute", "rawInput": {"CommandLine": "npm run build"}}}));
        assert_eq!(expired_note(&dir, &step, &[]).await, format!("{CARD_EXPIRED}，停在：运行命令 npm run build（这一步没有执行）"));
        // 改的文件不在对话的工作目录里（excxf：工作目录是托管的工作区，改的是站点主目录）：照样查得到
        let away = t.path().join("work");
        std::fs::create_dir(&away).unwrap();
        let note = expired_note(&away.to_string_lossy(), &step, &tools).await;
        assert!(note.contains(&format!("还没提交：{}、{}", abs("web/zh.html"), abs("web/新页.html"))) && !note.contains("done.html"), "{note}");
        // 不是 git 文件夹：只说改了哪些
        let plain = t.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        assert!(expired_note(&plain.to_string_lossy(), &step, &[tool("edit", plain.join("a.txt").to_string_lossy().into_owned())]).await.ends_with("前面已经改了：a.txt"));
    }
    /// 实测（本机已登录的 agy）：改两个文件，第一张卡点允许，第二张没人点 → 写明停在哪；发「继续」后同一段会话把第二个做完
    #[tokio::test]
    #[ignore = "makes live Antigravity requests using the local Google account"]
    async fn live_antigravity_unanswered_card_can_be_continued() {
        std::env::set_var("PILOT_TEST_CARD_SECS", "20");
        // 系统临时目录里的文件 agy 改起来不问，要放在用户目录下
        let temp = tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("target")).unwrap();
        let data = temp.path().join("data");
        let repo = temp.path().join("site");
        std::fs::create_dir_all(&repo).unwrap();
        for f in ["zh.txt", "en.txt"] { std::fs::write(repo.join(f), "old-link\n").unwrap(); }
        let git = |args: &[&str]| assert!(std::process::Command::new("git").args(args).current_dir(&repo).status().unwrap().success());
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@example.test", "commit", "-qm", "x"]);
        let pending = data.join("permit/pending");
        // 和 excxf 那次一样：对话的工作目录是别处，改的是站点主目录（agy 改工作目录外的文件才要确认）
        let work = temp.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let (zh, en) = (repo.join("zh.txt").to_string_lossy().into_owned(), repo.join("en.txt").to_string_lossy().into_owned());
        let turn = |sref: String, first: bool, msg: &str| run_turn(
            "antigravity", RunRegistry::default(), crate::workspace_connection(&work.to_string_lossy()),
            work.to_string_lossy().into_owned(), "gemini-4-neon".into(), PermMode::Ask, "medium".into(), pending.clone(), PathBuf::new(), None,
            sref, first, None, msg.to_string(), uuid::Uuid::new_v4().to_string(), Channel::new(|_| Ok(())), String::new(), None);
        // 点允许：limit 张之后就不点了
        let clicker = |limit: usize| {
            let dir = pending.clone();
            tokio::spawn(async move {
                let mut n = 0;
                loop {
                    for p in crate::permit::list_pending(&dir) {
                        println!("card {} {}", p.tool, p.id);
                        if n < limit { n += 1; let _ = crate::permit::respond(&dir, &p.id, true); }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            })
        };
        let c = clicker(1);
        let r = turn(String::new(), true, &format!("Using the file editing tool only (no terminal), replace old-link with new-link in {zh} first, then in {en}, one edit per file. Finish with DONE_OK.")).await;
        c.abort();
        println!("ok={} error={} text={} tools={:?}", r.ok, r.error, r.text, r.tools.iter().map(|t| format!("{} {}", t.label, t.detail)).collect::<Vec<_>>());
        assert!(!r.ok && r.error.starts_with(CARD_EXPIRED) && r.limit_reset.is_none(), "{}", r.error);
        assert!(r.error.contains("en.txt（这一步没有执行）") && r.error.contains("还没提交：") && r.error.ends_with("zh.txt"), "{}", r.error);
        assert_eq!(std::fs::read_to_string(repo.join("en.txt")).unwrap(), "old-link\n");
        let c = clicker(9);
        let r2 = turn(r.session_ref, false, &format!("继续：刚才停在「修改 {en}」，等我确认时我不在，不是拒绝。从这一步接着做，前面改好的不用重来。")).await;
        c.abort();
        println!("ok={} error={} text={}", r2.ok, r2.error, r2.text);
        assert!(r2.ok, "{}", r2.error);
        for f in ["zh.txt", "en.txt"] { assert_eq!(std::fs::read_to_string(repo.join(f)).unwrap().trim(), "new-link", "{f}") }
        // 主动点拒绝：照旧停下，不出「继续」
        let dir = pending.clone();
        let deny = tokio::spawn(async move { loop { for p in crate::permit::list_pending(&dir) { let _ = crate::permit::respond(&dir, &p.id, false); } tokio::time::sleep(std::time::Duration::from_millis(200)).await; } });
        let r3 = turn(String::new(), true, &format!("Using the file editing tool, replace new-link with third in {zh}.")).await;
        deny.abort();
        println!("ok={} error={} text={}", r3.ok, r3.error, r3.text);
        assert!(!r3.error.starts_with(CARD_EXPIRED));
        assert_eq!(std::fs::read_to_string(repo.join("zh.txt")).unwrap().trim(), "new-link");
    }
    #[test]
    fn tricks_do_not_hide_a_real_command() {
        let cases = [
            "for x in $(npm run deploy); do echo $x; done",
            "for x in `npm run deploy`; do echo $x; done",
            "ls deploy # don't\nnpm run deploy # it's",
            "grep route a # it's here\nnpm publish\necho 'x'",
            "ls deploy $'\\'' ; npm run deploy '",
            "grep deploy a <<EOF\nit's\nEOF\nnpm run deploy # '",
            "ls deploy\n(npm run deploy)",
            "ls deploy; { npm run deploy; }",
            "ls deploy; if true; then npm run deploy; fi",
            "ls deploy; X=1 npm run deploy",
            "ls deploy; command npm run deploy",
            "ls deploy && eval \"npm run deploy\"",
            "cat <(npm run deploy)",
            "grep deploy a | xargs npm run deploy",
            "find . -name deploy -exec npm run deploy \\;",
            "rg --pre ./deploy.sh x", "rg --pre=./deploy.sh x", "git grep -O./deploy.sh x", "git grep --open-files-in-pager=./deploy.sh x",
            "git diff --ext-diff deploy", "sort --compress-program=./deploy.sh a", "git log --output=deploy.sh",
            "awk 'BEGIN{print 1 | \"npm run deploy\"}'", "awk 'BEGIN{\"npm run deploy\"|getline}'", "awk 'BEGIN{c=\"npm run deploy\"; print | c}'", "awk 'BEGIN{print \"npm run deploy\" | c}' c=sh", "awk -f deploy.awk a",
            "awk '{f=\"deploy.sh\"; print > f}' a", "awk '{print 1/1 | c; x=/deploy/}' a", "sort --comp=./deploy.sh a", "sort -o deploy a", "rg '--pre' ./deploy.sh x",
            "git add deploy; npm run deploy", "go test -exec ./deploy.sh ./x", "go vet -vettool=./deploy ./x",
        ];
        let bad: Vec<_> = cases.iter().filter(|c| only_mentions_danger(c)).collect();
        assert!(bad.is_empty(), "{bad:#?}");
        for ok in ["awk '/^(route|deploy)/{print $2}' a.md", "awk -F: '$1>5 && /deploy/ {print $2/100, \"a|b\"}' a | sort -k2 -rn", "for f in deploy/*.md; do head -3 \"$f\"; done", "rg -n 'deploy' src", "sort -t: -k3 deploy.txt"] {
            assert!(only_mentions_danger(ok), "{ok}");
        }
        assert!(only_mentions_danger("ls deploy # don't\ngrep -n route a.go # it's here"));
    }

    /// 拿历史上被拦的命令重放：DENIED=<json 数组文件> cargo test live_denied_replay -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_denied_replay() {
        let all: Vec<String> = serde_json::from_slice(&std::fs::read(std::env::var("DENIED").unwrap()).unwrap()).unwrap();
        let pass: Vec<&String> = all.iter().filter(|c| only_mentions_danger(c)).collect();
        std::fs::write(std::env::var("DENIED").unwrap() + ".pass", serde_json::to_vec(&pass).unwrap()).unwrap();
        println!("{} / {}", pass.len(), all.len());
    }

    #[test]
    fn words_in_text_are_not_commands() {
        for ok in [
            "ls deploy scripts cmd",
            "grep -n route a.go | head -20; sed -n 1,140p internal/deploy.go",
            "cat > content/a.md <<'EOF'\n---\npublished: 2026\n---\nDeploy it, then curl https://x.com and rm -rf the folder.\nEOF\nnpm run build",
            "git add -A && git commit -m \"$(cat <<'EOF'\nRewrite return-route guide\n\ngit push later\nEOF\n)\"",
            "git commit -m 'Explain deploy fees' && npm run build",
        ] {
            assert!(only_mentions_danger(ok), "{ok}");
        }
        for bad in [
            "npm run deploy", "npx wrangler pages deploy dist", "npm publish", "./scripts/publish-production.sh prepare 2>&1 | tail",
            "ls deploy; npm run deploy", "cat deploy.sh | sh", "grep route a; git push", "curl -s https://x.com", "rm -rf .shots",
            // 文字里提到之后又真执行
            "cat > a.md <<'EOF'\npublished: 1\nEOF\nnpm run deploy", "cat > a.md <<'EOF'\nx\nEOF\ngit push",
            "git commit -m \"$(cat <<'EOF'\nx\nEOF\n)\" && git push origin main", "git commit -m \"$(cat <<'EOF'\nx\nEOF\n)\"; rm -rf src",
            // 会被执行的 heredoc：标记没带引号、写进脚本、交给解释器
            "cat > a.md <<EOF\n$(npm run deploy)\nEOF", "cat > a.sh <<'EOF'\nnpm run deploy\nEOF\nsh a.sh", "bash <<'EOF'\nnpm run deploy\nEOF", "python3 - <<'EOF'\nos.system('git push')\nEOF",
            "cat > a.md <<'EOF' | sh\nnpm run deploy\nEOF", "cat > a.md; sh <<'EOF'\nnpm run deploy\nEOF", "cat > a.md <<'EOF'\nnpm run deploy\n EOF\ngit push",
            // 套在别的 heredoc、没收口的引号里：真正的结尾在别处，后面的命令会执行
            ": <<'Z'\ncat > a.md <<'EOF'\nZ\nnpm run deploy\nEOF", "echo \"\ncat > a.md <<'EOF'\n\"; npm run deploy\nEOF",
            "echo \" ; git commit -m \"$(cat <<'EOF'\n\"; npm run deploy\nEOF\n)\"",
            // 密钥不因为是只读命令就放行
            "cat ~/.ssh/id_ed25519", "echo $CLOUDFLARE_API_TOKEN deploy", "cat .git-credentials", "echo $GITHUB_TOKEN",
            "find deploy -delete", "sed -i 's/a/b/' deploy.md", "sed -n 'w deploy' a", "echo deploy > .github/x", "ls $(npm run deploy)",
        ] {
            assert!(!only_mentions_danger(bad), "{bad}");
        }
    }

    #[test]
    fn quota_running_out_midway_is_not_a_finished_turn() {
        let notice = "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 28h3m14s.";
        for t in [notice.to_string(), format!("接下来改标题。\n\n{notice}"), format!("⚠ 注意图片。接下来改标题。{notice}\n")] {
            assert_eq!(antigravity_quota_stop(&t), Some(notice), "{t}");
        }
        assert!(crate::agent::detect_usage_limit(notice).is_some_and(|t| t > 0), "能读出恢复时间");
        // 正文里讲额度、或提示后面又说完了的，不算
        for t in ["改好了。\n新页面：无", "⚠ 页面里写了 API quota reached 时怎么办，已补一节。", &format!("{notice}\n\n{}", "已经恢复，改完了。".repeat(60))] {
            assert_eq!(antigravity_quota_stop(t), None, "{t}");
        }
    }
    #[test]
    fn a_continued_reply_starts_on_its_own_line() {
        for before in ["", "先看模板。", "先看模板。\n\n"] {
            let reply = format!("{before}{}不用改：站点有意这样", continue_gap(before));
            assert!(reply.lines().any(|l| l.starts_with("不用改：")), "{reply}");
        }
        assert_eq!(continue_gap(""), "");
    }
    #[test]
    fn antigravity_quota_reply_is_a_limit() {
        assert!(super::antigravity_quota_notice("⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 27h34m52s."));
        assert!(!super::antigravity_quota_notice("改好了：把标题改成了「USDT 提现选哪个网络」，rate limit 相关说明也加上了。"));
    }

    use super::*;
    use serde_json::json;

    /// 实测夹具（grok 0.2.101 ACP，2026-07-14 抓包）：tool_call 更新帧。
    fn fx_tool_call() -> serde_json::Value {
        serde_json::from_str(r#"{"sessionUpdate": "tool_call", "toolCallId": "call-10e3413a-bc60-4abc-acf3-ab38f2ba1aa0-0", "title": "run_terminal_command", "rawInput": {"command": "echo acp-probe", "description": "Echo acp-probe to stdout"}, "_meta": {"x.ai/tool": {"version": 1, "name": "run_terminal_command", "kind": "execute", "namespace": "grok_build", "label": "Run Command", "read_only": false}}}"#).unwrap()
    }
    /// 实测夹具：权限请求 params。
    fn fx_permission() -> serde_json::Value {
        serde_json::from_str(r#"{"sessionId": "019f5e32-d00f-7012-8e59-b4ca70d5ab3c", "toolCall": {"toolCallId": "call-10e3413a-bc60-4abc-acf3-ab38f2ba1aa0-0", "kind": "execute", "title": "Execute `echo acp-probe`", "rawInput": {"variant": "Bash", "command": "echo acp-probe", "description": "Echo acp-probe to stdout", "is_background": false}, "_meta": {"x.ai/tool": {"version": 1, "name": "run_terminal_command", "kind": "execute", "namespace": "grok_build", "label": "Run Command", "read_only": false, "input": {"command": "echo acp-probe", "description": "Echo acp-probe to stdout"}}}}, "options": [{"optionId": "allow-once", "name": "Yes, proceed", "kind": "allow_once"}, {"optionId": "reject-once", "name": "No, and tell Grok what to do differently", "kind": "reject_once"}]}"#).unwrap()
    }
    /// 实测夹具：prompt 响应的 _meta（end_turn 那轮）。
    fn fx_meta() -> serde_json::Value {
        serde_json::from_str(r#"{"sessionId": "019f5e32-d00f-7012-8e59-b4ca70d5ab3c", "requestId": "431146b2-3b85-4a6a-a2da-d8fe8c813d96", "promptId": "431146b2-3b85-4a6a-a2da-d8fe8c813d96", "totalTokens": 13156, "modelId": "grok-4.5", "inputTokens": 13079, "outputTokens": 76, "cachedReadTokens": 12928, "reasoningTokens": 44, "usage": {"inputTokens": 26014, "outputTokens": 136, "totalTokens": 26150, "cachedReadTokens": 14208, "reasoningTokens": 69, "modelCalls": 2, "numTurns": 2}}"#).unwrap()
    }

    #[test]
    fn parse_update_text_tool_and_ignored() {
        // 文本增量
        let d = parse_update(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"你好"}}),
        );
        assert_eq!(d, Some((String::new(), String::new(), Some("你好".into()))));
        // 工具卡：命令类 label=exec、detail=命令本体（与 codex 卡片同款词汇）
        let t = parse_update(&fx_tool_call()).expect("tool_call 应产卡");
        assert_eq!(t.0, "exec");
        assert_eq!(t.1, "echo acp-probe");
        assert!(t.2.is_none());
        // 思考流 / 更新帧 / 历史重放不渲染
        assert!(parse_update(
            &json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"x"}})
        )
        .is_none());
        assert!(parse_update(
            &json!({"sessionUpdate":"tool_call_update","toolCallId":"c","status":"completed"})
        )
        .is_none());
        assert!(parse_update(
            &json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"旧消息"}})
        )
        .is_none());
    }

    #[test]
    fn grok_activity_parser_tracks_tool_lifecycle_without_fabricating_progress() {
        let started =
            grok_activity_update(&fx_tool_call()).expect("tool call should start activity");
        assert_eq!(
            started,
            (
                "call-10e3413a-bc60-4abc-acf3-ab38f2ba1aa0-0".into(),
                "exec".into(),
                "Echo acp-probe to stdout".into(),
                String::new(),
                "running".into(),
            )
        );
        let completed = grok_activity_update(&json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-10e3413a-bc60-4abc-acf3-ab38f2ba1aa0-0",
            "status": "completed"
        }))
        .expect("terminal update should finish activity");
        assert_eq!(completed.0, started.0);
        assert!(completed.1.is_empty());
        assert_eq!(completed.4, "completed");
        let failed = grok_activity_update(&json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-2",
            "status": "failed",
            "content": [{"type":"content","content":{"type":"text","text":"抓取网页时连接超时"}}]
        }))
        .expect("failed update is still a real terminal state");
        assert_eq!(failed.3, "抓取网页时连接超时");
        assert_eq!(failed.4, "failed");
        assert!(grok_activity_update(&json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "50% complete"}
        }))
        .is_none());
    }

    #[test]
    fn usage_meta_maps_to_claude_semantics() {
        // 顶层＝最后一次调用：input 拆成未缓存 + cache_read，ctx 复原为全量 13079。
        let u = usage_from_meta(&fx_meta()).expect("有用量");
        assert_eq!(u.input, 13079 - 12928);
        assert_eq!(u.cache_read, 12928);
        assert_eq!(u.output, 76);
        assert_eq!(u.input + u.cache_read + u.cache_create, 13079); // = apply_usage 的 ctx 口径
        assert!(usage_from_meta(&json!({})).is_none());
    }

    #[test]
    fn decide_matrix_matches_claude_semantics() {
        use Decision::*;
        const JS: &str = "/d/tools/ssh.js";
        // 只读任何档位放行
        for m in [
            PermMode::Plan,
            PermMode::Ask,
            PermMode::Auto,
            PermMode::Full,
        ] {
            assert_eq!(decide(m, "read", true, "", JS), Allow);
            assert_eq!(decide(m, "search", false, "", JS), Allow);
        }
        // full 全放
        assert_eq!(
            decide(PermMode::Full, "execute", false, "rm -rf /", JS),
            Allow
        );
        // plan 非只读一律拒（fail-closed 的只读模式）
        assert_eq!(decide(PermMode::Plan, "execute", false, "ls", JS), Deny);
        assert_eq!(decide(PermMode::Plan, "edit", false, "", JS), Deny);
        // ask 全弹卡；危险命令红色强调
        assert_eq!(
            decide(PermMode::Ask, "execute", false, "npm install", JS),
            Card { dangerous: false }
        );
        assert_eq!(
            decide(
                PermMode::Ask,
                "execute",
                false,
                "wrangler pages deploy ./dist",
                JS
            ),
            Card { dangerous: true }
        );
        // auto＝acceptEdits：编辑放行、安全命令放行、危险命令/抓取/删除弹卡、未知弹卡
        assert_eq!(decide(PermMode::Auto, "edit", false, "", JS), Allow);
        assert_eq!(
            decide(PermMode::Auto, "execute", false, "npm run build", JS),
            Allow
        );
        assert_eq!(
            decide(PermMode::Auto, "execute", false, "git push origin main", JS),
            Card { dangerous: true }
        );
        assert_eq!(
            decide(PermMode::Auto, "fetch", false, "", JS),
            Card { dangerous: true }
        );
        assert_eq!(
            decide(PermMode::Auto, "delete", false, "", JS),
            Card { dangerous: true }
        );
        assert_eq!(
            decide(PermMode::Auto, "other", false, "", JS),
            Card { dangerous: false }
        );
    }

    #[test]
    fn permission_facts_from_fixture() {
        let (kind, read_only, cmd, desc, _arg, tool, call_id) = permission_facts(&fx_permission());
        assert_eq!(kind, "execute");
        assert!(!read_only);
        assert_eq!(cmd, "echo acp-probe");
        assert_eq!(desc, "Echo acp-probe to stdout");
        assert_eq!(tool, "Bash"); // 前端 permitDesc 词汇
        assert_eq!(call_id, "call-10e3413a-bc60-4abc-acf3-ab38f2ba1aa0-0");
        assert_eq!(card_id(&call_id), call_id); // uuid 形态直接复用
        assert!(card_id("../evil").starts_with('g')); // 不合法字符换本地 id
    }

    #[test]
    fn permission_response_picks_options_fail_closed() {
        let opts = fx_permission()["options"].clone();
        let ok = permission_response(&json!(0), &opts, true);
        assert_eq!(ok["result"]["outcome"]["optionId"], "allow-once");
        let no = permission_response(&json!(0), &opts, false);
        assert_eq!(no["result"]["outcome"]["optionId"], "reject-once");
        // allow 选项缺失 → 落到 reject（宁拒不放）
        let only_reject = json!([{ "optionId": "r", "kind": "reject_always" }]);
        let fallback = permission_response(&json!(1), &only_reject, true);
        assert_eq!(fallback["result"]["outcome"]["optionId"], "r");
        // 没有任何选项 → cancelled（等效拒绝）
        let none = permission_response(&json!(2), &json!([]), true);
        assert_eq!(none["result"]["outcome"]["outcome"], "cancelled");
    }

    #[test]
    fn antigravity_managed_edits_stay_in_the_worktree() {
        let t = tempfile::tempdir().unwrap();
        let work = t.path().join("site");
        std::fs::create_dir(&work).unwrap();
        let edit = |path: &str| json!({
            "toolCall": {"kind": "edit", "name": "write_file", "rawInput": {"Path": path}},
        });
        for path in ["index.html", "posts/new.md"] {
            assert!(antigravity_managed_permission(&edit(path), &work, PermMode::Ask));
            assert!(!antigravity_managed_permission(&edit(path), &work, PermMode::Plan));
        }
        for path in ["../outside.html", ".pilot/profile.json", ".git/config", ".env", "package.json"] {
            assert!(!antigravity_managed_permission(&edit(path), &work, PermMode::Ask), "{path}");
        }
        let read = |path: &str| json!({
            "toolCall": {"kind": "read", "name": "read_file", "rawInput": {"Path": path}},
        });
        assert!(antigravity_managed_permission(&read("index.html"), &work, PermMode::Plan));
        assert!(!antigravity_managed_permission(&read("../outside.html"), &work, PermMode::Ask));
        // 工作树的 .git 是一行字的文件：能看不能改；.git 目录和里面的东西不给
        std::fs::write(work.join(".git"), "gitdir: /x\n").unwrap();
        assert!(antigravity_managed_permission(&read(".git"), &work, PermMode::Ask));
        assert!(antigravity_managed_permission(&read(&work.join(".git").to_string_lossy()), &work, PermMode::Plan));
        assert!(!antigravity_managed_permission(&edit(".git"), &work, PermMode::Ask));
        std::fs::remove_file(work.join(".git")).unwrap();
        std::fs::create_dir(work.join(".git")).unwrap();
        std::fs::write(work.join(".git/config"), "x").unwrap();
        assert!(!antigravity_managed_permission(&read(".git"), &work, PermMode::Ask));
        assert!(!antigravity_managed_permission(&read(".git/config"), &work, PermMode::Ask));
        // Pilot 让 AI 写的待办和站点说明能写，.pilot 里别的照旧不行
        for ok in [".pilot/todo.json", ".pilot/site.md"] {
            assert!(antigravity_managed_permission(&edit(ok), &work, PermMode::Ask), "{ok}");
            assert!(!antigravity_managed_permission(&edit(ok), &work, PermMode::Plan), "{ok}");
        }
        assert!(!antigravity_managed_permission(&edit(".pilot/profile.json"), &work, PermMode::Ask));
        // 站点自带的技能文档能读不能改，设置文件和指到外面的链接不行
        std::fs::create_dir_all(work.join(".claude/skills/ops")).unwrap();
        std::fs::write(work.join(".claude/skills/ops/SKILL.md"), "x").unwrap();
        std::fs::write(work.join(".claude/settings.json"), "{}").unwrap();
        assert!(antigravity_managed_permission(&read(".claude/skills/ops/SKILL.md"), &work, PermMode::Plan));
        assert!(!antigravity_managed_permission(&edit(".claude/skills/ops/SKILL.md"), &work, PermMode::Ask));
        for bad in [".claude/settings.json", ".claude/skills/../settings.json", ".claude/skills/ops/none.md"] {
            assert!(!antigravity_managed_permission(&read(bad), &work, PermMode::Ask), "{bad}");
        }
        #[cfg(unix)]
        {
            let secret = work.parent().unwrap().join("secret.md");
            std::fs::write(&secret, "x").unwrap();
            std::os::unix::fs::symlink(&secret, work.join(".claude/skills/ops/link.md")).unwrap();
            assert!(!antigravity_managed_permission(&read(".claude/skills/ops/link.md"), &work, PermMode::Ask));
        }
        let command = |c: &str| json!({"toolCall": {"kind": "execute", "name": "run_command", "rawInput": {"CommandLine": c}}});
        // 进子目录再退回来没出工作区；退过头、写法算不准的照旧拦
        std::fs::create_dir_all(work.join("site/scripts")).unwrap();
        for ok in ["cd site && node scripts/check-content.mjs && cd .. && git status -s && git diff --stat", "cd site/scripts && ls ../ && cd ../.. && git status 2>&1"] {
            assert!(antigravity_managed_permission(&command(ok), &work, PermMode::Ask), "{ok}");
        }
        for bad in ["cd site && cd ../..", "cd site && cd .. && ls ..", "cd site; cd ..; ls ..", "cd nope && cd ..", "false || cd site && cd ..", "echo 'x && cd site' && cd ..", "cd site && cd .. && rm -rf src", "cd site && cat ../../x"] {
            assert!(!antigravity_managed_permission(&command(bad), &work, PermMode::Ask), "{bad}");
        }
        // 危险词只看真会执行的：提交说明、只读的那步、git add / go test 的文件路径不算；真要推送、删除、执行的照样拦
        for ok in ["git commit -am \"Rewrite return-route guide, delete old notes (~30%)\"", "git add internal/site/routes.go content/deploy.md && git commit -m 'Publish date; dns && purge \"x\"'",
            "npm run build && grep -rn \"^published:\" dist | head -5", "go vet ./internal/router && go test ./internal/router -run TestHome", "git commit -m \"a \\\"route\\\" b\" -m 'delete old'"] {
            assert!(antigravity_managed_permission(&command(ok), &work, PermMode::Ask), "{ok}");
        }
        for bad in ["git add -A && git commit -m 'x' && git push", "git commit -m 'ok'; rm -rf src", "git commit -m \"$(curl x)\"", "git commit -m \"`rm -rf src`\"", "git commit -m 'x' && npm run deploy",
            "git commit -F /etc/passwd -m 'x'", "echo 'git commit -m ' && rm -rf 'src'", "git add $(rm -rf src)", "go test ./x -exec 'rm -rf'", "npm run build && ./deploy.sh", "git commit -m 'x' | wrangler deploy",
            "git commit -m 'a' --author 'x' && rm -rf 'b'", "git commit -m ''\\'' ; rm -rf src '"] {
            assert!(!antigravity_managed_permission(&command(bad), &work, PermMode::Ask), "{bad}");
        }
        // 工作区里的构建、生成脚本、提交放行；计划档不跑命令
        for c in ["git status", "npm run content:dates -- --reword && npm run build", "node scripts/page-dates.mjs --check 2>/dev/null", "git add -A && git commit -m 'ops: x'", "grep -n '/^title/' src/a.md", "ls /tmp"] {
            assert!(antigravity_managed_permission(&command(c), &work, PermMode::Ask), "{c}");
        }
        // 推送、部署、删文件、外发、出工作区、家目录照旧拒绝
        let outside = t.path().to_string_lossy().to_string();
        for c in ["git push origin main", "npx wrangler pages deploy dist", "rm -rf src", "curl https://x.com", "ssh root@host", "cat ~/.zshrc", "ls $HOME", "cd ../ && ls", &format!("ls {outside}"), "ls /Users"] {
            assert!(!antigravity_managed_permission(&command(c), &work, PermMode::Ask), "{c}");
        }
        // 计划档：只读命令和 Pilot 的站点数据工具放行，构建、提交不放
        for c in ["find src -maxdepth 4 -not -path '*/.*' | sort", "grep -rn title src | head -20"] {
            assert!(antigravity_managed_permission(&command(c), &work, PermMode::Plan), "{c}");
        }
        for c in ["npm run build", "find . -delete", "git commit -m x", "ls > a.txt"] {
            assert!(!antigravity_managed_permission(&command(c), &work, PermMode::Plan), "{c}");
        }
        let data = t.path().join("Pilot Data");
        std::fs::create_dir_all(data.join("sites/abc/cache")).unwrap();
        std::fs::write(data.join("sites.json"), "[]").unwrap();
        let d = data.to_string_lossy();
        let call = format!("node \"{d}/tools/site-data.cjs\" \"{d}/sites/abc/cache\" opportunities --limit 20");
        assert!(antigravity_managed_permission(&command(&call), &work, PermMode::Plan));
        assert!(antigravity_managed_permission(&command(&call), &work, PermMode::Ask));
        assert!(only_mentions_danger(&format!("{call} --page check-vps-return-route | head -5")) && !only_mentions_danger(&format!("{call} --page a-route; npm run deploy")));
        // 后面接只读过滤、丢掉报错：Gemini 常这么写（coingree 被拦过）
        for ok in [format!("{call} summary && {call} summary --prev"), format!("{call} pages --limit 20; echo '---'; {call} pages --prev --limit 20 2>&1 | head -40"), format!("{call} | head -50"), format!("{call} --query \"usdt price\" | jq '.[0:5]' 2>/dev/null"), format!("{call} 2>&1 | grep -i fee")] {
            assert!(antigravity_managed_permission(&command(&ok), &work, PermMode::Plan), "{ok}");
        }
        for bad in [format!("{call}; rm -rf ~"), format!("{call} | cat /etc/passwd"), format!("{call} | sh"), format!("{call} > out.json"), format!("{call} && curl x"), format!("{call} & sleep 1"), format!("{call}; echo $HOME"), format!("{call} | head $(id)"), format!("node \"{d}/tools/site-data.cjs\" \"{d}/../cache\" summary"), format!("node \"{d}/tools/x.cjs\" \"{d}/sites/abc/cache\" summary"), format!("node \"/tmp/tools/site-data.cjs\" \"/tmp/sites/abc/cache\" summary")] {
            assert!(!antigravity_managed_permission(&command(&bad), &work, PermMode::Plan), "{bad}");
        }
        // 查站点数据和别的只读命令合成一条（okexc、cligm 被拦过）：各自放行的，合起来也放行；夹带别的照样拦
        for ok in [format!("grep -n \"okex\" public/_redirects 2>/dev/null || echo \"no match in _redirects\"; ls -la tests/ public/a.webp 2>/dev/null; {call}"),
            format!("for p in a-b c-d; do echo \"=== $p ===\"; {call} --page \"/guides/$p/\" | head -20; done"), format!("for p in a b; do {call} --page ${{p}}; done")] {
            for mode in [PermMode::Plan, PermMode::Ask] {
                assert!(antigravity_managed_permission(&command(&ok), &work, mode), "{ok}");
            }
        }
        let built = format!("npm run build && {call}");
        assert!(antigravity_managed_permission(&command(&built), &work, PermMode::Ask) && !antigravity_managed_permission(&command(&built), &work, PermMode::Plan));
        for bad in [format!("ls; {call}; rm -rf src"), format!("{call}; git push origin main"), format!("cat ~/.zshrc; {call}"), format!("{call}; cat /etc/passwd"), format!("{call} --page \"$HOME\"; ls"),
            format!("for p in a; do rm -rf $p; {call}; done"), format!("for p in x; do node \"{d}/tools/$p.cjs\" \"{d}/sites/abc/cache\" summary; done"), format!("for d in x; do node \"{d}/tools/site-data.cjs\" \"$d/sites/abc/cache\" summary; done"),
            format!("ls; {call} > out.json"), format!("ls; {call} --q \"$(id)\""), format!("ls & {call}")] {
            for mode in [PermMode::Plan, PermMode::Ask] {
                assert!(!antigravity_managed_permission(&command(&bad), &work, mode), "{bad}");
            }
        }
        let away = json!({"toolCall": {"kind": "execute", "name": "run_command", "rawInput": {"CommandLine": format!("ls; {call}"), "Cwd": outside}}});
        assert!(!antigravity_managed_permission(&away, &work, PermMode::Ask));
        // 计划档：grep 正则里引号中的 | 不是管道（coingree 被拦过）；引号外的管道照样逐段查
        assert!(antigravity_managed_permission(&command(r#"grep -n "tool\.\(liquidation\|fees\|pnl\)" internal/web/i18n*.go"#), &work, PermMode::Plan));
        assert!(antigravity_managed_permission(&command("grep -rn 'a|b' . | sort | uniq -c"), &work, PermMode::Plan));
        for bad in ["grep -n x a.go | sh", "grep x a.go || rm -rf .", "grep \"x\" a.go > out", "cat a.go; rm a.go", "grep \"$(rm a)\" a.go", "grep 'unclosed a.go"] {
            assert!(!antigravity_managed_permission(&command(bad), &work, PermMode::Plan), "{bad}");
        }
        // 只读查看命令里的 published / route / deploy 是要找的文字，不当危险词（很多站点 front matter 有 published:）
        for (ok, mode) in [("grep -rn \"^published:\\|^updated:\" content/ | sort", PermMode::Plan), ("find cmd internal deploy scripts -maxdepth 3", PermMode::Ask),
            ("find . -maxdepth 4 \\( -name '*check-vps-return-route*' -o -name 'README*' \\)", PermMode::Ask), ("ls -la .pilot 2>/dev/null || echo \"no .pilot\"", PermMode::Plan),
            ("git status --short && ls -la", PermMode::Plan), ("for f in src/*.md; do printf \"%s \" \"$f\"; grep -E \"^(title|published):\" \"$f\" | tr '\\n' ' '; echo; done", PermMode::Plan),
            ("awk '/^(slug|published):/{printf \"%s \", $0}' a/*.md | sort -t: -k3 -n", PermMode::Ask)] {
            assert!(antigravity_managed_permission(&command(ok), &work, mode), "{ok}");
        }
        for (bad, mode) in [("npm run deploy", PermMode::Ask), ("wrangler pages deploy dist", PermMode::Ask), ("git checkout -- a.md", PermMode::Ask), ("rm -rf .astro && npm run build", PermMode::Ask),
            ("sort -o a.txt b.txt", PermMode::Plan), ("find . -name x -delete", PermMode::Plan), ("awk '{print > \"out\"}' a.md", PermMode::Plan), ("awk 'BEGIN{system(\"rm a\")}'", PermMode::Plan),
            ("git push origin main", PermMode::Ask), ("ls && npm run build", PermMode::Plan), ("grep x a.md & sleep 9", PermMode::Plan), ("cat a.md | sh", PermMode::Plan)] {
            assert!(!antigravity_managed_permission(&command(bad), &work, mode), "{bad}");
        }
        // agy 自己的计划笔记写在 ~/.gemini/pilot-managed-xxx/brain 下：计划档也放行；别的 .gemini 目录、站点外的路径不放
        let home = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".gemini");
        std::fs::create_dir_all(&home).unwrap();
        let prof = tempfile::Builder::new().prefix("pilot-managed-").tempdir_in(&home).unwrap();
        std::fs::create_dir_all(prof.path().join("brain/abc")).unwrap();
        let note = |p: &Path| json!({"toolCall": {"kind": "edit", "name": "write_file", "rawInput": {"TargetFile": p.to_string_lossy()}}});
        assert!(antigravity_managed_permission(&note(&prof.path().join("brain/abc/implementation_plan.md")), &work, PermMode::Plan));
        for p in [prof.path().join("settings.json"), home.join("settings.json"), prof.path().join("brain/../settings.json"), t.path().join("x.md")] {
            assert!(!antigravity_managed_permission(&note(&p), &work, PermMode::Plan), "{p:?}");
        }
        let cwd = |d: &str| json!({"toolCall": {"kind": "execute", "name": "run_command", "rawInput": {"CommandLine": "npm run build", "Cwd": d}}});
        assert!(antigravity_managed_permission(&cwd(&work.to_string_lossy()), &work, PermMode::Ask));
        assert!(!antigravity_managed_permission(&cwd(&outside), &work, PermMode::Ask));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(t.path(), work.join("escape")).unwrap();
            assert!(!antigravity_managed_permission(&edit("escape/outside.html"), &work, PermMode::Ask));
        }
    }

    #[test]
    fn antigravity_usage_counts_cached_input_and_output() {
        let u = antigravity_usage(&json!({
            "inputTokens": 12740, "outputTokens": 388, "cachedReadTokens": 7985,
            "cachedWriteTokens": 0, "totalTokens": 21113,
        })).unwrap();
        assert_eq!(u.input + u.cache_read + u.cache_create + u.output, 21113);
    }

    /// 实测（本机已登录的 agy）：「自动」档下只读命令和改文件不弹卡；同样的事「询问」档要弹卡
    #[tokio::test]
    #[ignore = "makes live Antigravity requests using the local Google account"]
    async fn live_antigravity_auto_mode_skips_ordinary_cards() {
        std::env::set_var("PILOT_TEST_CARD_SECS", "20");
        let temp = tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("target")).unwrap();
        let (work, site) = (temp.path().join("work"), temp.path().join("site"));
        for d in [&work, &site] { std::fs::create_dir_all(d).unwrap(); }
        for mode in [PermMode::Ask, PermMode::Auto] {
            std::fs::write(site.join("zh.txt"), "old-link\n").unwrap();
            let pending = temp.path().join(mode.as_str());
            let (dir, seen) = (pending.clone(), Arc::new(Mutex::new(std::collections::BTreeSet::new())));
            let log = seen.clone();
            let clicker = tokio::spawn(async move { loop {
                for p in crate::permit::list_pending(&dir) {
                    log.lock().unwrap().insert(format!("{} {}{}", p.tool, p.cmd, p.arg));
                    let _ = crate::permit::respond(&dir, &p.id, true);
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            } });
            let file = site.join("zh.txt").to_string_lossy().into_owned();
            let r = run_turn(
                "antigravity", RunRegistry::default(), crate::workspace_connection(&work.to_string_lossy()),
                work.to_string_lossy().into_owned(), "gemini-4-neon".into(), mode, "medium".into(), pending, PathBuf::new(), None,
                String::new(), true, None,
                format!("First run this terminal command exactly: grep -rn \"old-link\" {}\nThen, with the file editing tool, replace old-link with new-link in {file}. Finish with DONE_OK.", site.to_string_lossy()),
                uuid::Uuid::new_v4().to_string(), Channel::new(|_| Ok(())), String::new(), None).await;
            clicker.abort();
            let cards = seen.lock().unwrap().clone();
            println!("{} ok={} error={} cards={cards:?} tools={:?}", mode.as_str(), r.ok, r.error, r.tools.iter().map(|t| &t.label).collect::<Vec<_>>());
            assert!(r.ok, "{}", r.error);
            assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), "new-link");
            assert_eq!(cards.is_empty(), mode == PermMode::Auto, "{cards:?}");
        }
    }

    // Run explicitly with a signed-in Google Antigravity CLI.
    #[tokio::test]
    #[ignore = "makes a live Antigravity request using the local Google account"]
    async fn antigravity_acp_live_chat() {
        let dir = std::env::temp_dir().join(format!("pilot-agy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let work_dir = dir.to_string_lossy().into_owned();
        let result = run_turn(
            "antigravity",
            RunRegistry::default(),
            crate::workspace_connection(&work_dir),
            work_dir,
            "gemini-4-neon".into(),
            PermMode::Ask,
            "medium".into(),
            dir.join("pending"),
            dir.join("ssh.js"),
            None,
            String::new(),
            true,
            None,
            "Reply with exactly: Pilot Gemini 4 OK. Do not use any tools.".into(),
            uuid::Uuid::new_v4().to_string(),
            Channel::<TurnEvent>::new(|_| Ok(())),
            String::new(),
            None,
        ).await;
        assert!(result.ok, "{}", result.error);
        assert!(result.text.contains("Pilot Gemini 4 OK"), "{}", result.text);
        assert!(!result.session_ref.is_empty());
    }

    /// 真机端到端（消耗真实请求，手动跑）：
    /// `cargo test --lib -- --ignored grok_acp_live_end_to_end --nocapture`
    /// 覆盖：spawn→initialize→session/new(+rules)→prompt→工具事件→usage→session/load 续跑。
    #[tokio::test]
    #[ignore]
    async fn grok_acp_live_end_to_end() {
        let dir = std::env::temp_dir().join(format!("acp-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let work_dir = dir.to_string_lossy().into_owned();
        let conn: Connection = serde_json::from_value(json!({
            "id": "t", "name": "t", "skill_dir": work_dir,
            "key_prefix": "", "key_kind": "", "created_at": "",
        }))
        .unwrap();
        let ch = || Channel::<TurnEvent>::new(|_| Ok(()));
        let pend = dir.join("pending");

        // 轮 1：全新会话 + 触发一次命令执行（full 档 → --always-approve，不弹卡）。
        let r1 = run_turn(
            "grok",
            RunRegistry::default(),
            conn.clone(),
            work_dir.clone(),
            String::new(),
            PermMode::Full,
            String::new(),
            pend.clone(),
            std::path::PathBuf::from("/d/tools/ssh.js"),
            None,
            String::new(),
            true,
            Some("测试规则：所有回答的最后一行必须是单独的一个字「哞」。".into()),
            "运行 shell 命令 echo pilot-live 并告诉我输出".into(),
            "live-1".into(),
            ch(),
            String::new(),
            None,
        )
        .await;
        eprintln!(
            "turn1 ok={} err={} session={} tools={:?} text={}",
            r1.ok,
            r1.error,
            r1.session_ref,
            r1.tools
                .iter()
                .map(|t| format!("{}:{}", t.label, t.detail))
                .collect::<Vec<_>>(),
            r1.text
        );
        assert!(r1.ok, "轮1失败: {}", r1.error);
        assert!(!r1.session_ref.is_empty(), "应拿到 sessionId");
        assert!(
            r1.tools
                .iter()
                .any(|t| t.label == "exec" && t.detail.contains("echo pilot-live")),
            "应有工具卡: {:?}",
            r1.tools.iter().map(|t| &t.detail).collect::<Vec<_>>()
        );
        assert!(r1.text.contains("哞"), "rules 追加语义应生效: {}", r1.text);
        let u = r1.usage.expect("应有用量");
        assert!(u.input + u.cache_read + u.output > 0);

        // 轮 2：session/load 续跑（新进程），验证多轮记忆。
        let r2 = run_turn(
            "grok",
            RunRegistry::default(),
            conn,
            work_dir,
            String::new(),
            PermMode::Full,
            String::new(),
            pend,
            std::path::PathBuf::from("/d/tools/ssh.js"),
            None,
            r1.session_ref.clone(),
            false,
            None,
            "我刚才让你运行的命令原文是什么？只回答命令本身".into(),
            "live-2".into(),
            ch(),
            String::new(),
            None,
        )
        .await;
        eprintln!("turn2 ok={} err={} text={}", r2.ok, r2.error, r2.text);
        assert!(r2.ok, "轮2失败: {}", r2.error);
        assert!(
            r2.text.contains("echo pilot-live"),
            "resume 应记得首轮命令: {}",
            r2.text
        );
        assert_eq!(r2.session_ref, r1.session_ref, "续跑不换 session");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn poll_card_roundtrip_and_fail_closed() {
        let dir = std::env::temp_dir().join(format!("acp-card-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let req = dir.join("t1.req.json");
        let resp = dir.join("t1.resp.json");
        std::fs::write(&req, b"{}").unwrap();
        // 没应答 → None（继续等）
        assert_eq!(poll_card_once(&req, &resp), None);
        // 批准 → true，两份文件都被清掉
        std::fs::write(&resp, br#"{"decision":"allow"}"#).unwrap();
        assert_eq!(poll_card_once(&req, &resp), Some(true));
        assert!(!req.exists() && !resp.exists());
        // 应答文件损坏 → 拒绝（fail-closed）
        std::fs::write(&req, b"{}").unwrap();
        std::fs::write(&resp, b"not-json").unwrap();
        assert_eq!(poll_card_once(&req, &resp), Some(false));
        std::fs::remove_dir_all(&dir).ok();
    }
}
