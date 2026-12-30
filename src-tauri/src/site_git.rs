//! 站点用到的 git 操作：部署目录（工作树）、运营分支、差异、合并与回退。
//! 全部由 Pilot 自己执行（模型不碰推送 / 合并），GitHub 凭据只经环境变量注入、不落 `.git/config`。

use std::path::{Path, PathBuf};
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(300);

pub struct GitOut {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// 本地来源的站点：主分支合并 / 回退后推到 origin（一般是 GitHub 私库），让远端和本地保持一致。
/// 只推快进，不强推：远端有本地没有的提交就推不上去、原样报错；没有 origin 返回 Ok(false)。
/// SSH 远端不弹密码框（BatchMode），没配好就直接失败。
pub async fn push_origin(main: &Path, branch: &str) -> Result<bool, String> {
    if git(main, &["remote", "get-url", "origin"], "").await.map(|o| o.ok).unwrap_or(false) {
        let refspec = format!("HEAD:refs/heads/{branch}");
        let args = ["-c", "core.sshCommand=ssh -o BatchMode=yes", "push", "-q", "origin", refspec.as_str()];
        let push = || git_ok(main, &args, "");
        let mut first = push().await;
        // 网络断了一下：隔几秒再推一次，不然 GitHub 上一直是旧代码，要等下次合并才跟上
        if first.as_ref().is_err_and(|e| git_network_blip(e) && !e.contains("超时")) {
            tokio::time::sleep(Duration::from_secs(5)).await;
            first = push().await;
        }
        match first {
            // 远端有本地没有的提交：先合进来再推一次（合不进来就把原来的错误报上去）
            Err(e) if e.contains("rejected") || e.contains("fetch first") || e.contains("non-fast-forward") => match sync_origin(main, branch).await {
                Ok(n) if n > 0 => push().await.map(|_| true),
                _ => Err(e),
            },
            r => r.map(|_| true),
        }
    } else {
        Ok(false)
    }
}

/// 推送重试后还是连不上 GitHub 时，错误以这个开头
pub const PUSH_NETWORK: &str = "连不上 GitHub，代码没推上去";

/// 推送失败后隔多少秒再试
pub const PUSH_WAITS: [u64; 2] = [15, 45];

/// git 报的是网络问题（再试一次多半就好），不是没权限、仓库不存在、远端有新提交这类再试也没用的。
/// 「unable to access」不能单独算：403、404 也是这么开头的
fn git_network_blip(e: &str) -> bool {
    const SIGNS: [&str; 19] = [
        "ssl_connect", "ssl_error_syscall", "ssl_read", "could not resolve host", "failed to connect", "couldn't connect", "timed out", "connection reset", "connection refused",
        "connection closed", "network is unreachable", "early eof", "hung up unexpectedly", "empty reply", "http2 framing", "returned error: 500", "returned error: 502", "returned error: 503", "returned error: 504",
    ];
    let low = e.to_ascii_lowercase();
    SIGNS.iter().any(|s| low.contains(s)) || e.contains("超时")
}

/// 上线前保证 GitHub 的这个分支上有 `commit`（Cloudflare 从 GitHub 拉代码构建）。返回 false＝本来就有，没有再推：
/// 合并完已经推过一次，再推一遍是多余的，正好断网就会把已经上线的说成没上线（dexask 的 USDC 网络那篇）。
/// 网络抖动隔一会儿再试；每次重试都先看一眼，上一次可能其实推上去了、只是没收到回应。只推快进，不强推
pub async fn ensure_pushed(main: &Path, commit: &str, branch: &str, waits: &[u64], canceled: impl Fn() -> bool, mut say: impl FnMut(&str)) -> Result<bool, String> {
    let ssh = "core.sshCommand=ssh -o BatchMode=yes -o ConnectTimeout=15";
    let refspec = format!("{commit}:refs/heads/{branch}");
    let mut waits = waits.iter();
    loop {
        if canceled() {
            return Err("已取消".into());
        }
        let e = match git_ok(main, &["-c", ssh, "fetch", "-q", "origin", branch], "").await {
            Err(e) if git_network_blip(&e) => e,
            seen => {
                // 取不到（没有这个分支、没权限）就直接推，让推送自己报原因
                if seen.is_ok() && git(main, &["merge-base", "--is-ancestor", commit, &format!("origin/{branch}")], "").await.is_ok_and(|o| o.ok) {
                    return Ok(false);
                }
                say(&format!("$ git push origin {}:{branch}", commit.get(..7).unwrap_or(commit)));
                match git_ok(main, &["-c", ssh, "push", "origin", &refspec], "").await {
                    Ok(_) => return Ok(true),
                    Err(e) if git_network_blip(&e) => e,
                    Err(e) => return Err(format!("推送到 GitHub 失败（Cloudflare 要从 GitHub 拉代码构建）：{}", e.replacen("git -c ", "git push ", 1))),
                }
            }
        };
        // 原始报错留在作业日志里
        say(&e);
        // git 自己等满几分钟才超时的，不再接着等
        match waits.next().filter(|_| !e.contains("超时")) {
            Some(s) => {
                say(&format!("连不上 GitHub，{s} 秒后重试"));
                // 等的时候点了取消：马上停，不再推
                for _ in 0..*s {
                    if canceled() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
            None => return Err(format!("{PUSH_NETWORK}（网络超时或连接中断）")),
        }
    }
}

/// 联网看一眼：GitHub 上这个分支有几个本地没有的提交。只更新 origin/<分支>，不动文件夹。
/// 没有 origin、或 GitHub 上还没有这个分支，返回 0。
pub async fn incoming(main: &Path, branch: &str) -> Result<usize, SyncError> {
    if !git(main, &["remote", "get-url", "origin"], "").await.map(|o| o.ok).unwrap_or(false) {
        return Ok(0);
    }
    let args = ["-c", "core.sshCommand=ssh -o BatchMode=yes -o ConnectTimeout=15", "fetch", "-q", "origin", branch];
    let mut r = git_ok(main, &args, "").await;
    if r.as_ref().is_err_and(|e| !no_remote_branch(e)) {
        // 网络抖一下，或正好和别的 fetch 撞上（锁住了引用）：隔几秒再试一次
        tokio::time::sleep(Duration::from_secs(3)).await;
        r = git_ok(main, &args, "").await;
    }
    match r {
        Ok(_) => {}
        Err(e) if no_remote_branch(&e) => return Ok(0),
        Err(e) => return Err(SyncError::Offline(e)),
    }
    let n = git_ok(main, &["rev-list", "--count", &format!("HEAD..origin/{branch}")], "").await.map_err(SyncError::Offline)?;
    Ok(n.trim().parse().unwrap_or(0))
}

fn no_remote_branch(e: &str) -> bool {
    e.contains("couldn't find remote ref")
}

/// 把 GitHub 上这个分支有、本地没有的提交合进本地（本地文件夹站点在 AI 开工、合并、上线、回退之前调）。
/// 远端常有自己的提交（GitHub Actions 每天把更新的数据提交回仓库，或者你在别的电脑上改了推上来），本地不跟上就推不上去，
/// 而远端的自动部署又按远端的代码上线，会把 Pilot 刚上线的改动盖掉（cexgc 2026-11 连着四条被盖掉）。
/// 返回合进来几个提交；没有 origin 返回 0。文件夹里有没提交的改动时什么都不动。
pub async fn sync_origin(main: &Path, branch: &str) -> Result<usize, SyncError> {
    let n = incoming(main, branch).await?;
    if n == 0 {
        return Ok(0);
    }
    // 下面合不进来时要恢复原样（reset --hard），有没提交的改动会被一起清掉
    if !is_clean(main).await {
        return Err(SyncError::Dirty(n));
    }
    if let Err(e) = git_commit_ok(main, &["merge", "--no-edit", "-q", &format!("origin/{branch}")]).await {
        let _ = git(main, &["merge", "--abort"], "").await;
        let _ = git(main, &["reset", "-q", "--hard", "HEAD"], "").await;
        return Err(SyncError::Conflict(e));
    }
    Ok(n)
}

#[derive(Debug)]
pub enum SyncError {
    /// 连不上 GitHub / 拿不到远端状态：没动本地
    Offline(String),
    /// 远端有这么多个新提交，但文件夹里有没提交的改动：没动
    Dirty(usize),
    /// 远端和本地改了同一处，合不进来：主分支已恢复原样
    Conflict(String),
}

/// 本地有还没推到 origin 这个分支的提交（只看本地记的远端状态，不联网）。没有这个远端分支时返回 false。
pub async fn ahead_of_origin(dir: &Path, branch: &str) -> bool {
    git_ok(dir, &["rev-list", "--count", &format!("origin/{branch}..HEAD")], "").await.is_ok_and(|n| n.trim() != "0")
}

/// 跑一条 git 命令。`token` 非空时注入 GitHub 凭据助手（见 github::git_env），并把输出里的 Token 抹掉。
pub async fn git(dir: &Path, args: &[&str], token: &str) -> Result<GitOut, String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if !token.is_empty() {
        cmd.envs(crate::github::git_env(token));
    }
    let out = tokio::time::timeout(GIT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| format!("git {} 超时", args.first().unwrap_or(&"")))?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "未找到 git，请先安装 Git".to_string()
            } else {
                format!("启动 git 失败：{e}")
            }
        })?;
    let scrub = |b: &[u8]| {
        let s = String::from_utf8_lossy(b).trim().to_string();
        if token.is_empty() { s } else { s.replace(token, "[已隐藏凭据]") }
    };
    Ok(GitOut {
        ok: out.status.success(),
        stdout: scrub(&out.stdout),
        stderr: scrub(&out.stderr),
    })
}

/// 跑 git，失败即返回带 stderr 的错误。
pub async fn git_ok(dir: &Path, args: &[&str], token: &str) -> Result<String, String> {
    let o = git(dir, args, token).await?;
    if o.ok {
        Ok(o.stdout)
    } else {
        Err(format!(
            "git {} 失败：{}",
            args.first().unwrap_or(&""),
            if o.stderr.is_empty() { o.stdout } else { o.stderr }
        ))
    }
}

pub async fn head_sha(dir: &Path) -> String {
    git_ok(dir, &["rev-parse", "HEAD"], "").await.unwrap_or_default()
}

pub async fn head_subject(dir: &Path) -> String {
    git_ok(dir, &["log", "-1", "--format=%s"], "").await.unwrap_or_default()
}

/// 暂存区和 HEAD 一样：提交不会带来任何改动。
pub async fn nothing_staged(dir: &Path) -> bool {
    git(dir, &["diff", "--cached", "--quiet"], "").await.is_ok_and(|o| o.ok)
}

/// 最新提交的时间（秒）。读不到是 0。
pub async fn head_time(dir: &Path) -> u64 {
    git_ok(dir, &["log", "-1", "--format=%ct"], "").await.unwrap_or_default().trim().parse().unwrap_or(0)
}

/// 上一次提交（HEAD 的父提交）的时间（秒）；只有一次提交时为 0
pub async fn parent_time(dir: &Path) -> u64 {
    git_ok(dir, &["log", "-1", "--format=%ct", "HEAD~1"], "").await.unwrap_or_default().trim().parse().unwrap_or(0)
}

pub async fn current_branch(dir: &Path) -> String {
    git_ok(dir, &["branch", "--show-current"], "").await.unwrap_or_default()
}

/// 工作区是否干净（忽略未跟踪文件之外的一切改动都算脏）。
pub async fn is_clean(dir: &Path) -> bool {
    git(dir, &["status", "--porcelain", "--untracked-files=no"], "")
        .await
        .map(|o| o.ok && o.stdout.is_empty())
        .unwrap_or(false)
}

/// `branch` 里已经有 `commit` 了（commit 是它的祖先）。读不出来当作有，不去动分支。
pub async fn contains(dir: &Path, commit: &str, branch: &str) -> bool {
    let Ok(base) = git_ok(dir, &["merge-base", commit, branch], "").await else { return true };
    let Ok(tip) = git_ok(dir, &["rev-parse", &format!("{commit}^{{commit}}")], "").await else { return true };
    base.trim() == tip.trim()
}

/// 文件在 `ts`（秒）或之后改过。删掉的文件没有修改时间，看所在目录（删文件会更新目录的修改时间）；读不到时间也算改过。
pub fn changed_since(dir: &Path, file: &str, ts: u64) -> bool {
    let p = dir.join(file);
    let m = std::fs::metadata(&p).or_else(|_| std::fs::metadata(p.parent().unwrap_or(dir)));
    m.and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).is_none_or(|d| d.as_secs() >= ts)
}

/// 分支名只允许 `pilot/` 前缀下的安全字符，避免被拼进命令时出意外。
pub fn safe_branch(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && !name.starts_with('-')
        && !name.contains("..")
        && !name.ends_with('/')
        && !name.ends_with(".lock")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
}

/// 把一段任意文字转成分支名里可用的短 slug。
pub fn slugify(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
        if out.len() >= max {
            break;
        }
    }
    let s = out.trim_matches('-').to_string();
    if s.is_empty() { "change".into() } else { s }
}

/// 在 `repo` 上建（或复位）一个工作树到 `path`，检出 `rev`。
/// `branch` 为 Some 时新建该分支（已存在则重置到 rev），否则分离 HEAD。
/// 工作树与主检出共享对象库，所以不必重新下载；主检出被删时会自动 prune 掉失效记录。
pub async fn worktree_at(repo: &Path, path: &Path, rev: &str, branch: Option<&str>) -> Result<(), String> {
    let _ = git(repo, &["worktree", "prune"], "").await;
    let path_s = path.to_string_lossy().to_string();
    if path.join(".git").exists() {
        // 已有工作树：强制切到目标版本，丢弃上次残留的改动（这是 Pilot 自己的目录）。
        let ok = match branch {
            Some(b) => git(path, &["checkout", "--force", "-B", b, rev], "").await?,
            None => git(path, &["checkout", "--force", "--detach", rev], "").await?,
        };
        if ok.ok {
            let _ = git(path, &["clean", "-fdq", "-e", "node_modules"], "").await;
            return Ok(());
        }
        // 工作树坏了（主检出被重建过等）：删掉重来。
        let _ = std::fs::remove_dir_all(path);
    } else if path.exists() {
        let _ = std::fs::remove_dir_all(path);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建工作目录失败：{e}"))?;
    }
    if let Some(b) = branch {
        release_branch(repo, b, path).await;
    }
    match branch {
        Some(b) => git_ok(repo, &["worktree", "add", "--force", "-B", b, &path_s, rev], "").await?,
        None => git_ok(repo, &["worktree", "add", "--force", "--detach", &path_s, rev], "").await?,
    };
    Ok(())
}

/// 这个分支还检出在别的工作树里（构建目录挪过位置后留在旧目录的那份）：拿掉那份，-B 才能重建分支。
/// 只拿 Pilot 自己的工作树（路径里有 /work/ 或 /deploy/），用户自己开的不动。
async fn release_branch(repo: &Path, branch: &str, keep: &Path) {
    let list = git(repo, &["worktree", "list", "--porcelain"], "").await.map(|o| o.stdout).unwrap_or_default();
    let want = format!("branch refs/heads/{branch}");
    for block in list.split("\n\n").filter(|b| b.lines().any(|l| l == want)) {
        let Some(p) = block.lines().find_map(|l| l.strip_prefix("worktree ")) else { continue };
        let ours = p.contains("/work/") || p.contains("/deploy");
        if Path::new(p) != keep && ours {
            if !git(repo, &["worktree", "remove", "--force", p], "").await.map(|r| r.ok).unwrap_or(false) {
                let _ = std::fs::remove_dir_all(p);
                let _ = git(repo, &["worktree", "prune"], "").await;
            }
        }
    }
}

/// 分支还在、但工作树不在 `path`（构建目录挪过位置）：分支原来的工作树还在就整个挪过来（git worktree move，
/// 改动和状态都保留），不在了就在 `path` 重新检出这个分支。不用 -B：分支还检出在别处时 git 不让强制改它。
pub async fn reattach_worktree(repo: &Path, path: &Path, branch: &str) -> Result<(), String> {
    let _ = git(repo, &["worktree", "prune"], "").await;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建工作目录失败：{e}"))?;
    }
    let list = git(repo, &["worktree", "list", "--porcelain"], "").await.map(|o| o.stdout).unwrap_or_default();
    let want = format!("branch refs/heads/{branch}");
    let old = list.split("\n\n").find(|b| b.lines().any(|l| l == want)).and_then(|b| b.lines().find_map(|l| l.strip_prefix("worktree ")).map(PathBuf::from));
    if let Some(old) = old.filter(|o| o.is_dir() && o != path) {
        let (o, p) = (old.to_string_lossy().to_string(), path.to_string_lossy().to_string());
        if git(repo, &["worktree", "move", &o, &p], "").await.map(|r| r.ok).unwrap_or(false) {
            return Ok(());
        }
    }
    git_ok(repo, &["worktree", "add", "--force", &path.to_string_lossy(), branch], "").await.map(|_| ())
}

pub async fn remove_worktree(repo: &Path, path: &Path) {
    let p = path.to_string_lossy().to_string();
    let _ = git(repo, &["worktree", "remove", "--force", &p], "").await;
    let _ = std::fs::remove_dir_all(path);
    let _ = git(repo, &["worktree", "prune"], "").await;
}

/// 工作树里 git 忽略的文件（构建产物、构建缓存）清掉，装好的依赖留着：回到「刚检出、装好依赖」的样子。返回清掉了哪些。
/// AI 在工作树里自己跑过构建会留下缓存，失败的结果也会被记住（Next.js 没下到字体那次），Pilot 接着在这里构建就跟着失败，
/// 改动前的代码在干净目录里又能过，账就算到了改动头上。要验证的是提交进去的内容，不是文件夹里剩下的东西。
/// 只用在 Pilot 自己的工作树上。
pub async fn clean_ignored(worktree: &Path) -> Vec<String> {
    let Ok(out) = git_ok(worktree, &["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"], "").await else { return Vec::new() };
    let mut gone = Vec::new();
    for rel in out.split('\0').map(|p| p.trim_end_matches('/')).filter(|p| !p.is_empty()) {
        if Path::new(rel).components().any(|c| !matches!(c, std::path::Component::Normal(n) if n != "node_modules")) {
            continue;
        }
        let full = worktree.join(rel);
        let ok = match std::fs::symlink_metadata(&full) {
            // 整个目录都没入库时 git 只报最外面那层：里面装着依赖的不动
            Ok(m) if m.is_dir() => !holds_node_modules(&full) && std::fs::remove_dir_all(&full).is_ok(),
            Ok(_) => std::fs::remove_file(&full).is_ok(),
            Err(_) => false,
        };
        if ok {
            gone.push(rel.to_string());
        }
    }
    for app in std::iter::once(worktree.to_path_buf()).chain(nested_apps(worktree).iter().map(|r| worktree.join(r))) {
        if shared_from(&app.join("node_modules")).is_some() && std::fs::read_link(app.join("node_modules")).is_err() {
            drop_content_caches(&app.join("node_modules"));
        }
    }
    gone
}

/// 把主检出里 git 忽略的本地文件（采集的数据、本地配置、构建缓存）带进按提交检出的目录，`skip` 里的相对路径（构建产物目录）不带。
/// 不隔离时构建一直在主检出里跑，这些文件一直都在；按提交检出的目录里没有，构建就失败（excxh 读 data/snapshot.json）。
/// 依赖（node_modules）另由 share_node_modules 处理。macOS 上用 APFS 克隆（写时复制，几百兆也是瞬间），改不到原件。
pub async fn seed_ignored(main: &Path, worktree: &Path, skip: &[PathBuf]) -> Vec<String> {
    let Ok(out) = git_ok(main, &["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"], "").await else { return Vec::new() };
    let mut seeded = Vec::new();
    for rel in out.split('\0').map(|p| p.trim_end_matches('/')).filter(|p| !p.is_empty()) {
        let r = Path::new(rel);
        if r.components().any(|c| !matches!(c, std::path::Component::Normal(n) if n != "node_modules")) || skip.iter().any(|s| r.starts_with(s)) {
            continue;
        }
        let (src, dst) = (main.join(rel), worktree.join(rel));
        if dst.exists() || std::fs::symlink_metadata(&src).is_ok_and(|m| m.is_dir()) && holds_node_modules(&src) {
            continue;
        }
        if let Some(parent) = dst.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if clone_path(&src, &dst) {
            seeded.push(rel.to_string());
        }
    }
    seeded
}

fn clone_path(src: &Path, dst: &Path) -> bool {
    #[cfg(target_os = "macos")]
    if std::process::Command::new("cp").arg("-cRp").arg(src).arg(dst).status().is_ok_and(|s| s.success()) {
        return true;
    }
    copy_tree(src, dst).is_ok()
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    let m = std::fs::symlink_metadata(src)?;
    if m.is_dir() {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else if m.is_file() {
        std::fs::copy(src, dst).map(|_| ())
    } else {
        Ok(())
    }
}

fn holds_node_modules(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    rd.flatten().any(|e| e.file_name() == "node_modules" || (e.file_type().is_ok_and(|t| t.is_dir()) && holds_node_modules(&e.path())))
}

/// Pilot 替 AI 收尾提交：`git add -A`，但不带依赖、上传文件和 Pilot 自己的 API 目录。
/// 已经被站点 .gitignore 忽略的不再在排除里点名：git 遇到点名的路径是被忽略的，会报「paths are ignored」
/// 并返回失败（文件其实暂存了）。cpsbee 的 .gitignore 写的是 `/node_modules`，工作树里挂的依赖软链接
/// 正好被它忽略，两条运营任务改完都卡在「git add 失败」；写成 `node_modules/` 的站点不忽略软链接，所以没事
pub async fn add_all_but_local(dir: &Path) -> Result<(), String> {
    let mut args: Vec<String> = ["add", "-A", "--", "."].iter().map(|s| s.to_string()).collect();
    for p in ["node_modules", "uploads", ".pilot-api-home"] {
        if git(dir, &["check-ignore", "-q", p], "").await.is_ok_and(|o| o.ok) {
            continue;
        }
        args.push(format!(":(exclude){p}"));
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    git_ok(dir, &args, "").await.map(|_| ())
}

/// AI 改完后工作区还有没提交的东西时由 Pilot 收尾提交。返回没提交、留在工作区的新文件。
/// - AI 这一轮一次都没提交（本机没配 git 身份之类）：全部提交（`add_all_but_local`）；
/// - AI 自己提交过：它已经挑好了哪些属于这次改动，只补提交已有文件上的改动，新文件当作草稿不进分支。
///   cpsbee 京东联盟、Trip.com 两条：AI 提交了页面改动，查官方原文时下载的网页和截图（.jdtmp/、.tmpshots/）
///   留在工作区，原来会被一并 `git add -A` 进分支
pub async fn commit_leftovers(dir: &Path, since: &str, msg: &str) -> Result<Vec<String>, String> {
    let committed = !since.is_empty() && head_sha(dir).await.trim() != since.trim();
    let mut left = Vec::new();
    if committed {
        git_ok(dir, &["add", "-u"], "").await?;
        left = git_ok(dir, &["ls-files", "--others", "--exclude-standard", "--directory"], "").await.unwrap_or_default().lines().map(|l| l.trim_end_matches('/').to_string()).filter(|l| !l.is_empty() && !matches!(l.as_str(), "node_modules" | "uploads" | ".pilot-api-home")).collect();
    } else {
        add_all_but_local(dir).await?;
    }
    if !nothing_staged(dir).await {
        let _ = git_commit_ok(dir, &["commit", "-qm", msg]).await;
    }
    Ok(left)
}

const LOCKS: [&str; 4] = ["package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lock"];

fn same_files(a: &Path, b: &Path, names: &[&str]) -> bool {
    names.iter().all(|f| std::fs::read(a.join(f)).ok() == std::fs::read(b.join(f)).ok())
}

/// 主检出里 node_modules 已装好时，工作树直接用那份依赖，省掉每次运营任务都重新 `npm ci`。
/// 锁文件不一致就不挂（依赖可能不同），交给安装步骤处理。
/// 工作树里的 node_modules 是自己的文件夹，里面的包一个个链过去，缓存（.astro、.vite 这些）自己留一份：
/// 整个文件夹链过去的话，Astro 读好的文章存在 node_modules/.astro/data-store.json，同一个站同时有两处在构建
/// （Pilot 在工作树里，你或别的 AI 在站点文件夹里）就会互相覆盖，把另一版的内容构建出来（dzsor 实测 59 个文件串了）。
/// 每次用之前都调：已经挂好的跟着主检出补上新装的包、去掉没了的。
/// 代码在子文件夹里的站（cexask 的 site/）依赖也在那里，一样要挂：没挂的话 AI 自己断网装，装到一半留下残缺的一份。
pub fn share_node_modules(main: &Path, worktree: &Path) {
    share_one(main, worktree);
    for rel in nested_apps(main) {
        if worktree.join(&rel).join("package.json").is_file() && !would_be_committed(worktree, &rel) {
            share_one(&main.join(&rel), &worktree.join(&rel));
        }
    }
}

/// 站点没让 git 忽略子文件夹里的依赖：挂了会被当成新文件提交，不挂，交给安装步骤。
/// 先问里面的文件：`node_modules/` 这种写法只认文件夹，文件夹还没建时直接问它答「不忽略」
fn would_be_committed(worktree: &Path, rel: &Path) -> bool {
    let p = rel.join("node_modules").join("x");
    std::process::Command::new("git").arg("-C").arg(worktree).args(["check-ignore", "-q", "--"]).arg(p).status().is_ok_and(|s| s.code() == Some(1))
}

/// 子文件夹里自己带锁文件的项目（最多往下两层）。没有自己的锁文件的是工作区里的子包，依赖跟着根目录走
fn nested_apps(root: &Path) -> Vec<PathBuf> {
    fn walk(root: &Path, rel: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(root.join(rel)).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            // 不跟着软链接走
            if name.starts_with('.') || matches!(name.as_str(), "node_modules" | "dist" | "build" | "vendor") || !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let (sub, dir) = (rel.join(&name), e.path());
            if dir.join("package.json").is_file() && LOCKS.iter().any(|l| dir.join(l).is_file()) {
                out.push(sub.clone());
            }
            if depth > 1 {
                walk(root, &sub, depth - 1, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, Path::new(""), 2, &mut out);
    out
}

fn share_one(main: &Path, worktree: &Path) {
    let src = main.join("node_modules");
    let dst = worktree.join("node_modules");
    let next = needs_own_copy(&src, worktree);
    let from = shared_from(&dst);
    if from.as_ref() == Some(&src) || (next && std::fs::read_link(&dst).is_ok()) {
        let linked = dst.join(LINKED_MARK).is_file();
        // 早先整个文件夹链过来的、主检出的依赖没了或换了版本的：拆掉重来
        let stale = std::fs::read_link(&dst).is_ok() || linked == next || !src.is_dir() || !same_files(main, worktree, &LOCKS) || !same_files(&src, &dst, &[".package-lock.json"]);
        if !stale {
            if linked && !link_packages(&src, &dst) {
                drop_deps(&dst);
            }
            return;
        }
        drop_deps(&dst);
    }
    if !src.is_dir() || dst.exists() || !same_files(main, worktree, &LOCKS) {
        return;
    }
    // Next.js 的 Turbopack 不认指到项目外面的软链接（「Symlink node_modules is invalid」，构建直接失败）：
    // macOS 上改用 APFS 克隆（写时复制，几秒、不多占空间），克隆不了就不挂，交给安装步骤。
    if next {
        #[cfg(target_os = "macos")]
        {
            let ok = std::process::Command::new("cp").arg("-cR").arg(&src).arg(&dst).status().is_ok_and(|s| s.success());
            if ok {
                let _ = std::fs::remove_file(dst.join(LINKED_MARK));
                drop_content_caches(&dst);
                let _ = std::fs::write(dst.join(SHARED_MARK), src.to_string_lossy().as_bytes());
            } else {
                let _ = std::fs::remove_dir_all(&dst);
            }
        }
        return;
    }
    let ok = std::fs::create_dir(&dst).is_ok() && std::fs::write(dst.join(LINKED_MARK), src.to_string_lossy().as_bytes()).is_ok() && link_packages(&src, &dst);
    if !ok {
        drop_deps(&dst);
    }
}

/// 缓存里记着「上次读到的内容」的：不从主检出带，检查前也清掉
const CONTENT_CACHES: [&str; 5] = [".astro/data-store.json", ".astro/vite-sync", ".vite", ".vite-temp", ".cache/wrangler"];

/// 把 `src` 里的包一个个链进 `dst`：补上没有的，去掉指向已经不在的。缓存文件夹（点开头的）第一次克隆一份，之后各用各的
/// （下载好的字体、处理过的图片带上，不用每次重来）；带 @ 的、.bin 和 .pnpm 是文件夹套文件夹，往里再链一层，免得在工作树里装包时写进主检出。
fn link_packages(src: &Path, dst: &Path) -> bool {
    for e in std::fs::read_dir(dst).into_iter().flatten().flatten() {
        let p = e.path();
        if std::fs::read_link(&p).is_ok_and(|t| t.starts_with(src)) && !p.exists() {
            let _ = remove_link(&p);
        }
    }
    let Ok(rd) = std::fs::read_dir(src) else { return false };
    for e in rd.flatten() {
        let (from, name) = (e.path(), e.file_name().to_string_lossy().into_owned());
        let to = dst.join(&name);
        if [SHARED_MARK, LINKED_MARK].contains(&name.as_str()) {
            continue;
        }
        if (name.starts_with('@') || matches!(name.as_str(), ".bin" | ".pnpm")) && from.is_dir() {
            if std::fs::create_dir_all(&to).is_err() || !link_packages(&from, &to) {
                return false;
            }
            continue;
        }
        if std::fs::symlink_metadata(&to).is_ok() {
            continue;
        }
        if name.starts_with('.') {
            // 缓存带不过来不要紧，构建会重新生成
            if clone_path(&from, &to) {
                drop_content_caches(dst);
            }
        } else if std::fs::symlink_metadata(&from).is_ok_and(|m| m.is_file()) {
            // 单个文件复制一份：链过去的话，改它就是改主检出的
            if std::fs::copy(&from, &to).is_err() {
                return false;
            }
        } else if make_link(&from, &to).is_err() {
            return false;
        }
    }
    true
}

fn drop_content_caches(node_modules: &Path) {
    for c in CONTENT_CACHES {
        let p = node_modules.join(c);
        let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
    }
}

fn make_link(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(from, to);
    #[cfg(windows)]
    return if from.is_dir() { std::os::windows::fs::symlink_dir(from, to) } else { std::os::windows::fs::symlink_file(from, to) };
}

fn remove_link(p: &Path) -> std::io::Result<()> {
    std::fs::remove_file(p).or_else(|_| std::fs::remove_dir(p))
}

/// 拆掉工作树里挂着的依赖；只拆链接和自己的缓存，不顺着链接动主检出
pub fn drop_deps(dst: &Path) -> bool {
    if std::fs::read_link(dst).is_ok() { remove_link(dst).is_ok() } else { std::fs::remove_dir_all(dst).is_ok() }
}

/// 挂着的依赖来自哪个 node_modules；自己装的返回 None
fn shared_from(dst: &Path) -> Option<PathBuf> {
    std::fs::read_link(dst).ok().or_else(|| [LINKED_MARK, SHARED_MARK].iter().find_map(|m| std::fs::read_to_string(dst.join(m)).ok()).map(PathBuf::from))
}

/// 这里的包是链到主检出的：不能在这装依赖
pub fn deps_linked(dir: &Path) -> bool {
    let nm = dir.join("node_modules");
    std::fs::read_link(&nm).is_ok() || nm.join(LINKED_MARK).is_file()
}

/// 克隆来的 node_modules 里记着来源的位置
const SHARED_MARK: &str = ".pilot-shared-from";
/// 包一个个链过来的 node_modules 里记着来源的位置
const LINKED_MARK: &str = ".pilot-linked-from";

/// 不能链、要整份克隆的：Next.js；还有 pnpm 装的——它重装时顺着 .pnpm 里的链接改到来源那份，
/// 把启动脚本里的路径写成这个工作树的，工作树一删，站点文件夹里的命令就坏了（cexask 实测改了 958 个文件）。
/// 克隆目前只有 macOS 能做，别的系统上 pnpm 的照旧链
fn needs_own_copy(src: &Path, worktree: &Path) -> bool {
    uses_next(worktree) || (cfg!(target_os = "macos") && src.join(".pnpm").is_dir())
}

fn uses_next(dir: &Path) -> bool {
    let Ok(t) = std::fs::read_to_string(dir.join("package.json")) else { return false };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else { return false };
    ["dependencies", "devDependencies"].iter().any(|k| v.get(k).and_then(|d| d.get("next")).is_some())
}

/// AI 在工作树里动了锁文件（装了包、升了版本）：拆掉共享的 node_modules，让构建按这份锁文件在工作树里重装，
/// 不然检查用的还是主检出的旧依赖，结果不可信。返回拆没拆。
pub fn unshare_node_modules_if_changed(worktree: &Path) -> bool {
    let mut changed = unshare_one(worktree);
    for rel in nested_apps(worktree) {
        changed |= unshare_one(&worktree.join(rel));
    }
    changed
}

fn unshare_one(worktree: &Path) -> bool {
    let dst = worktree.join("node_modules");
    let Some(src) = shared_from(&dst) else { return false };
    let Some(main) = src.parent() else { return false };
    if same_files(main, worktree, &LOCKS) && same_files(main, worktree, &["package.json"]) {
        return false;
    }
    drop_deps(&dst)
}

/// `base..head` 之间的统一差异（零上下文，供改动分类用）。
pub async fn diff_zero_context(dir: &Path, base: &str, head: &str) -> Result<String, String> {
    git_ok(dir, &["diff", "--no-color", "--no-ext-diff", "-U0", "--no-renames", &format!("{base}...{head}")], "").await
}

/// 给人看的差异（带上下文）。
pub async fn diff_for_review(dir: &Path, base: &str, head: &str) -> Result<String, String> {
    git_ok(dir, &["diff", "--no-color", "--no-ext-diff", "--stat", "-p", &format!("{base}...{head}")], "").await
}

pub async fn commits_between(dir: &Path, base: &str, head: &str) -> Vec<String> {
    git_ok(dir, &["log", "--format=%H", &format!("{base}..{head}")], "")
        .await
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Pilot 自己提交时用的身份参数：仓库已有身份就不覆盖；没有（本机没配 git 身份）时临时用 Cligc Pilot，
/// 只作用于这一次命令，不写进用户的配置。
pub async fn identity_flags(dir: &Path) -> Vec<String> {
    let has = |k: &'static str| async move { git(dir, &["config", k], "").await.map(|o| o.ok && !o.stdout.is_empty()).unwrap_or(false) };
    let mut out = Vec::new();
    if !has("user.name").await {
        out.extend(["-c".to_string(), "user.name=Cligc Pilot".to_string()]);
    }
    if !has("user.email").await {
        out.extend(["-c".to_string(), "user.email=pilot@localhost".to_string()]);
    }
    out
}

/// 以 Pilot 的名义跑一条会产生提交的 git 命令（commit / merge / revert）。做出的提交记下来（见 `note_own_commit`）。
pub async fn git_commit_ok(dir: &Path, args: &[&str]) -> Result<String, String> {
    let flags = identity_flags(dir).await;
    let mut all: Vec<&str> = flags.iter().map(String::as_str).collect();
    all.extend_from_slice(args);
    let out = git_ok(dir, &all, "").await?;
    note_own_commit(dir).await;
    Ok(out)
}

/// Pilot 自己做出的提交：sha 记在仓库的 .git/pilot-commits 里（一行一个；工作树和远端都看不到）。
/// 仓库配了用户身份时作者名分不出是谁做的，外部改动检测（external）靠这份记录分清。
pub async fn note_own_commit(dir: &Path) {
    let sha = head_sha(dir).await;
    let Some(p) = own_commits_path(dir).await else { return };
    if sha.is_empty() {
        return;
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{sha}");
    }
}

pub async fn own_commits(dir: &Path) -> std::collections::HashSet<String> {
    let Some(p) = own_commits_path(dir).await else { return Default::default() };
    std::fs::read_to_string(p).map(|s| s.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()).unwrap_or_default()
}

/// 工作树和主仓库共用一份记录（工作树的 .git 只是个指针文件）
async fn own_commits_path(dir: &Path) -> Option<PathBuf> {
    let common = git_ok(dir, &["rev-parse", "--git-common-dir"], "").await.ok()?;
    let common = Path::new(&common);
    Some(if common.is_absolute() { common.to_path_buf() } else { dir.join(common) }.join("pilot-commits"))
}

/// 站点主代码目录：本地来源就是用户的文件夹；GitHub 来源是 GitHub 连接工作区里的检出。
pub fn code_dir(site: &crate::sites::Site, gh: Option<&crate::conns::Connection>) -> Result<PathBuf, String> {
    match site.source.as_str() {
        "local" => {
            let p = PathBuf::from(&site.local_dir);
            if !p.is_dir() {
                return Err(format!("站点文件夹不存在：{}", site.local_dir));
            }
            Ok(p)
        }
        "github" => {
            let gh = gh.ok_or("站点的 GitHub 连接不存在，请在站点设置里重新选择")?;
            crate::github::repo_dir(&gh.skill_dir, &site.repo)
        }
        other => Err(format!("未知的代码来源：{other}")),
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn after_the_ai_committed_its_scratch_files_stay_out_of_the_branch() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("r");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&repo).args(a).output().unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("page.md"), "1").unwrap();
        run(&["add", "-A"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "one"]);
        let base = head_sha(&repo).await;
        // AI 没提交：全部收进来
        std::fs::write(repo.join("new.md"), "x").unwrap();
        assert!(commit_leftovers(&repo, &base, "m").await.unwrap().is_empty());
        assert_eq!(git_ok(&repo, &["show", "--name-only", "--format=", "HEAD"], "").await.unwrap().trim(), "new.md");
        // AI 提交过：已有文件的改动补上，下载的草稿不进分支
        let base = head_sha(&repo).await;
        std::fs::write(repo.join("page.md"), "2").unwrap();
        run(&["add", "-A"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "ai"]);
        std::fs::write(repo.join("new.md"), "y").unwrap();
        std::fs::create_dir_all(repo.join(".jdtmp")).unwrap();
        std::fs::write(repo.join(".jdtmp/a.html"), "x").unwrap();
        assert_eq!(commit_leftovers(&repo, &base, "m").await.unwrap(), vec![".jdtmp".to_string()]);
        assert_eq!(git_ok(&repo, &["show", "--name-only", "--format=", "HEAD"], "").await.unwrap().trim(), "new.md");
    }

    #[tokio::test]
    async fn pilot_commit_skips_linked_dependencies_whether_or_not_gitignore_matches_them() {
        // cpsbee 写的是 `/node_modules`（忽略软链接），多数站写 `node_modules/`（只忽略文件夹，软链接照样算新文件）
        for ignore in ["/node_modules\n", "node_modules/\n"] {
            let t = tempfile::tempdir().unwrap();
            let repo = t.path().join("r");
            std::fs::create_dir_all(&repo).unwrap();
            let run = |a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&repo).args(a).output().unwrap().status.success(), "{a:?}");
            run(&["init", "-q", "-b", "main"]);
            std::fs::write(repo.join(".gitignore"), ignore).unwrap();
            run(&["add", "-A"]);
            run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "one"]);
            std::os::unix::fs::symlink(t.path(), repo.join("node_modules")).unwrap();
            std::fs::write(repo.join("page.md"), "x").unwrap();
            add_all_but_local(&repo).await.unwrap_or_else(|e| panic!("{ignore:?}: {e}"));
            let staged = git_ok(&repo, &["diff", "--cached", "--name-only"], "").await.unwrap();
            assert_eq!(staged.trim(), "page.md", "{ignore:?}");
        }
    }

    #[tokio::test]
    async fn clean_ignored_keeps_dependencies_and_untracked_work() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path();
        let run = |a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(repo).args(a).output().unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join(".gitignore"), "/.next/\n/node_modules\n*.log\n").unwrap();
        std::fs::write(repo.join("a.txt"), "1").unwrap();
        run(&["add", "-A"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "one"]);
        // AI 跑构建留下的缓存和日志、装好的依赖（根目录的被忽略；子项目那份所在的目录整个没入库，git 只报最外层 apps/）、还没提交的新文件
        let left = [".next/cache/turbopack/db", "build.log", "node_modules/pkg/debug.log", "apps/web/node_modules/x/y.log", "notes.txt"];
        for f in left {
            std::fs::create_dir_all(repo.join(f).parent().unwrap()).unwrap();
            std::fs::write(repo.join(f), "x").unwrap();
        }
        assert_eq!(clean_ignored(repo).await, vec![".next", "build.log"]);
        assert!(!repo.join(".next").exists() && !repo.join("build.log").exists());
        for f in &left[2..] {
            assert!(repo.join(f).exists(), "{f} 要留着");
        }
        assert!(repo.join("a.txt").exists());
        assert!(clean_ignored(repo).await.is_empty(), "清过了就没东西可清");
    }

    #[tokio::test]
    async fn unpushed_commits_are_noticed() {
        let t = tempfile::tempdir().unwrap();
        let (repo, bare) = (t.path().join("site"), t.path().join("origin.git"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&bare).unwrap();
        git_ok(&bare, &["init", "-q", "--bare", "-b", "main"], "").await.unwrap();
        git_ok(&repo, &["init", "-q", "-b", "main"], "").await.unwrap();
        std::fs::write(repo.join("a"), "1").unwrap();
        git_ok(&repo, &["add", "-A"], "").await.unwrap();
        git_commit_ok(&repo, &["commit", "-qm", "one"]).await.unwrap();
        assert!(!ahead_of_origin(&repo, "main").await, "没有远端分支");
        git_ok(&repo, &["remote", "add", "origin", bare.to_str().unwrap()], "").await.unwrap();
        git_ok(&repo, &["push", "-q", "origin", "main"], "").await.unwrap();
        assert!(!ahead_of_origin(&repo, "main").await);
        std::fs::write(repo.join("a"), "2").unwrap();
        git_commit_ok(&repo, &["commit", "-qam", "two"]).await.unwrap();
        assert!(ahead_of_origin(&repo, "main").await);
        // 推送带提交号也要更新本地记的远端状态（上线就是这样推的）
        let head = head_sha(&repo).await;
        git_ok(&repo, &["push", "-q", "origin", &format!("{head}:refs/heads/main")], "").await.unwrap();
        assert!(!ahead_of_origin(&repo, "main").await);
    }

    #[test]
    fn git_network_trouble_is_told_apart_from_real_push_errors() {
        for e in [
            "fatal: unable to access 'https://github.com/a/b.git/': LibreSSL SSL_connect: SSL_ERROR_SYSCALL in connection to github.com:443",
            "fatal: unable to access 'https://github.com/a/b.git/': Could not resolve host: github.com",
            "ssh: connect to host github.com port 22: Operation timed out",
            "fatal: unable to access 'https://github.com/a/b.git/': The requested URL returned error: 502",
            "git push 超时",
        ] {
            assert!(git_network_blip(e), "{e}");
        }
        for e in [
            "fatal: unable to access 'https://github.com/a/b.git/': The requested URL returned error: 403",
            "remote: Repository not found.",
            "! [rejected] main -> main (fetch first)",
            "git@github.com: Permission denied (publickey). fatal: Could not read from remote repository.",
        ] {
            assert!(!git_network_blip(e), "{e}");
        }
    }

    #[tokio::test]
    async fn shipping_does_not_push_twice_and_rides_out_network_trouble() {
        let t = tempfile::tempdir().unwrap();
        let (repo, bare) = (t.path().join("repo"), t.path().join("bare.git"));
        let run = |d: &Path, a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(d).args(a).output().unwrap().status.success(), "{a:?}");
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        let commit = |m: &str| run(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", m]);
        commit("a");
        run(t.path(), &["init", "-q", "--bare", "-b", "main", "bare.git"]);
        run(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        let first = head_sha(&repo).await;
        assert!(ensure_pushed(&repo, &first, "main", &[], || false, |_| {}).await.unwrap(), "远端还没有这个分支：推");
        let mut said = Vec::new();
        assert!(!ensure_pushed(&repo, &first, "main", &[], || false, |l| said.push(l.to_string())).await.unwrap() && said.is_empty(), "已经有了：不再推");
        commit("b");
        let second = head_sha(&repo).await;
        assert!(ensure_pushed(&repo, &second, "main", &[], || false, |_| {}).await.unwrap());
        assert_eq!(head_sha(&bare).await, second);
        assert!(!ensure_pushed(&repo, &first, "main", &[], || false, |_| {}).await.unwrap(), "线上已经更新：旧提交在里面，不推也不报错");

        // 断网（连一个没人听的端口）：重试完给人话；中途恢复了就接着推上去
        commit("c");
        let third = head_sha(&repo).await;
        run(&repo, &["remote", "set-url", "origin", "http://127.0.0.1:9/a.git"]);
        let mut said = Vec::new();
        let e = ensure_pushed(&repo, &third, "main", &[0, 0], || false, |l| said.push(l.to_string())).await.unwrap_err();
        assert!(e.starts_with(PUSH_NETWORK) && !e.contains("fatal"), "{e}");
        assert_eq!(said.iter().filter(|l| l.contains("秒后重试")).count(), 2, "{said:?}");
        let ok = ensure_pushed(&repo, &third, "main", &[0], || false, |l| {
            if l.contains("秒后重试") {
                run(&repo, &["remote", "set-url", "origin", bare.to_str().unwrap()]);
            }
        });
        assert!(ok.await.unwrap());
        assert_eq!(head_sha(&bare).await, third);

        // 等着重试时点了取消：不等完，也不再推
        commit("d");
        let fourth = head_sha(&repo).await;
        run(&repo, &["remote", "set-url", "origin", "http://127.0.0.1:9/a.git"]);
        let stop = std::cell::Cell::new(false);
        let at = std::time::Instant::now();
        let e = ensure_pushed(&repo, &fourth, "main", &[60, 60], || stop.get(), |l| if l.contains("秒后重试") {
            stop.set(true);
            run(&repo, &["remote", "set-url", "origin", bare.to_str().unwrap()]);
        }).await.unwrap_err();
        assert!(e == "已取消" && at.elapsed().as_secs() < 20, "{e}");
        assert_eq!(head_sha(&bare).await, third, "取消后没有再推");

        // 合并后的那次推送（各种站点都会推）：断一下也再试一次
        run(&repo, &["remote", "set-url", "origin", "http://127.0.0.1:9/a.git"]);
        let heal = async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            run(&repo, &["remote", "set-url", "origin", bare.to_str().unwrap()]);
        };
        let (r, _) = tokio::join!(push_origin(&repo, "main"), heal);
        assert!(r.unwrap());
        assert_eq!(head_sha(&bare).await, fourth);

        // 不是网络问题：不重试，原样报出来
        run(&repo, &["remote", "set-url", "origin", t.path().join("none.git").to_str().unwrap()]);
        let mut said = Vec::new();
        let e = ensure_pushed(&repo, &third, "main", &[0, 0], || false, |l| said.push(l.to_string())).await.unwrap_err();
        assert!(e.starts_with("推送到 GitHub 失败") && e.contains("：git push 失败：") && !said.iter().any(|l| l.contains("重试")), "{e} {said:?}");
    }

    #[tokio::test]
    async fn push_origin_fast_forwards_and_skips_without_remote() {
        let t = tempfile::tempdir().unwrap();
        let (repo, bare) = (t.path().join("repo"), t.path().join("bare.git"));
        let run = |d: &Path, a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(d).args(a).output().unwrap().status.success(), "{a:?}");
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "a"]);
        assert!(!push_origin(&repo, "main").await.unwrap(), "没有 origin 不推");
        run(t.path(), &["init", "-q", "--bare", "bare.git"]);
        run(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
        assert!(push_origin(&repo, "main").await.unwrap());
        run(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "b"]);
        assert!(push_origin(&repo, "main").await.unwrap());
        let head = String::from_utf8(std::process::Command::new("git").arg("-C").arg(&repo).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap();
        let remote = String::from_utf8(std::process::Command::new("git").arg("-C").arg(&bare).args(["rev-parse", "main"]).output().unwrap().stdout).unwrap();
        assert_eq!(head, remote);
    }

    /// cexgc：GitHub Actions 每天把提现费提交回 origin/main，本地 main 和远端分叉，Pilot 推不上去，
    /// 夜里的自动部署按远端旧代码上线、盖掉 Pilot 的改动。合并前先把远端多出来的提交合进来，推送被拒也先合再推。
    #[tokio::test]
    async fn remote_commits_are_merged_before_pushing() {
        let t = tempfile::tempdir().unwrap();
        let (repo, bare, bot) = (t.path().join("repo"), t.path().join("bare.git"), t.path().join("bot"));
        let run = |d: &Path, a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(d).args(a).output().unwrap().status.success(), "{a:?}");
        let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("fees.json"), "1").unwrap();
        std::fs::write(repo.join("page.md"), "a").unwrap();
        run(&repo, &["add", "-A"]);
        run(&repo, &[&id[..], &["commit", "-qm", "init"]].concat());
        run(t.path(), &["init", "-q", "--bare", "bare.git"]);
        run(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
        assert!(push_origin(&repo, "main").await.unwrap());
        assert_eq!(sync_origin(&repo, "main").await.unwrap(), 0, "远端没有新提交");
        // 远端：机器人提交了新数据
        run(t.path(), &["clone", "-q", &bare.to_string_lossy(), "bot"]);
        std::fs::write(bot.join("fees.json"), "2").unwrap();
        run(&bot, &[&id[..], &["commit", "-qam", "Update withdrawal fees"]].concat());
        run(&bot, &["push", "-q", "origin", "main"]);
        // 本地：Pilot 合并了一条改动
        std::fs::write(repo.join("page.md"), "b").unwrap();
        run(&repo, &[&id[..], &["commit", "-qam", "ops: improve"]].concat());
        assert_eq!(sync_origin(&repo, "main").await.unwrap(), 1);
        assert_eq!(std::fs::read_to_string(repo.join("fees.json")).unwrap(), "2");
        assert_eq!(std::fs::read_to_string(repo.join("page.md")).unwrap(), "b");
        assert!(push_origin(&repo, "main").await.unwrap());
        // 推送被拒（远端又有新提交）：先合进来再推
        run(&bot, &["pull", "-q", "--no-rebase", "origin", "main"]);
        std::fs::write(bot.join("fees.json"), "3").unwrap();
        run(&bot, &[&id[..], &["commit", "-qam", "Update withdrawal fees"]].concat());
        run(&bot, &["push", "-q", "origin", "main"]);
        std::fs::write(repo.join("page.md"), "c").unwrap();
        run(&repo, &[&id[..], &["commit", "-qam", "ops: improve 2"]].concat());
        assert!(push_origin(&repo, "main").await.unwrap());
        let head = String::from_utf8(std::process::Command::new("git").arg("-C").arg(&repo).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap();
        let remote = String::from_utf8(std::process::Command::new("git").arg("-C").arg(&bare).args(["rev-parse", "main"]).output().unwrap().stdout).unwrap();
        assert_eq!(head, remote);
        assert_eq!(std::fs::read_to_string(repo.join("fees.json")).unwrap(), "3");
        // 两边改了同一处：合不进来，本地原样
        run(&bot, &["pull", "-q", "--no-rebase", "origin", "main"]);
        std::fs::write(bot.join("page.md"), "remote").unwrap();
        run(&bot, &[&id[..], &["commit", "-qam", "edit on github"]].concat());
        run(&bot, &["push", "-q", "origin", "main"]);
        std::fs::write(repo.join("page.md"), "local").unwrap();
        run(&repo, &[&id[..], &["commit", "-qam", "ops: improve 3"]].concat());
        let before = String::from_utf8(std::process::Command::new("git").arg("-C").arg(&repo).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap();
        assert!(matches!(sync_origin(&repo, "main").await, Err(SyncError::Conflict(_))));
        let after = String::from_utf8(std::process::Command::new("git").arg("-C").arg(&repo).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap();
        assert_eq!(before, after);
        assert_eq!(std::fs::read_to_string(repo.join("page.md")).unwrap(), "local");
        assert!(is_clean(&repo).await);
        // 有没提交的改动：不合并，也不能清掉它
        std::fs::write(repo.join("fees.json"), "正在改").unwrap();
        assert!(matches!(sync_origin(&repo, "main").await, Err(SyncError::Dirty(1))));
        assert!(push_origin(&repo, "main").await.is_err());
        assert_eq!(std::fs::read_to_string(repo.join("fees.json")).unwrap(), "正在改");
        // GitHub 上还没有这个分支：不算连不上
        assert_eq!(incoming(&repo, "nope").await.unwrap(), 0);
        run(&repo, &["remote", "set-url", "origin", &t.path().join("gone.git").to_string_lossy()]);
        assert!(matches!(incoming(&repo, "main").await, Err(SyncError::Offline(_))));
    }

    use super::*;

    /// 拿真实站点试：SHARE_DEPS=站点文件夹:工作树
    #[test]
    #[ignore = "links a real site's dependencies into a scratch checkout"]
    fn live_share_deps() {
        let v = std::env::var("SHARE_DEPS").unwrap();
        let (main, wt) = v.split_once(':').unwrap();
        let t = std::time::Instant::now();
        share_node_modules(Path::new(main), Path::new(wt));
        println!("SHARED {} {:?}", deps_linked(Path::new(wt)), t.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn worktrees_share_packages_but_not_caches() {
        let t = tempfile::tempdir().unwrap();
        let (main, wt) = (t.path().join("main"), t.path().join("wt"));
        let put = |f: PathBuf, body: &str| { std::fs::create_dir_all(f.parent().unwrap()).unwrap(); std::fs::write(f, body).unwrap(); };
        let nm = main.join("node_modules");
        for d in [&main, &wt] {
            put(d.join("package-lock.json"), "1");
            put(d.join("package.json"), "{}");
        }
        put(nm.join("astro/index.js"), "astro");
        put(nm.join("@astrojs/rss/index.js"), "rss");
        put(nm.join(".bin/astro"), "bin");
        put(nm.join(".package-lock.json"), "1");
        put(nm.join(".astro/data-store.json"), "主文件夹的文章");
        put(nm.join(".astro/assets/a.webp"), "img");
        put(nm.join(".cache/fonts/a.ttf"), "font");
        let w = wt.join("node_modules");
        let read = |p: PathBuf| std::fs::read_to_string(p).ok();
        // 老版本整个文件夹链过来的，换成新的挂法
        std::os::unix::fs::symlink(&nm, &w).unwrap();
        share_node_modules(&main, &wt);
        assert!(std::fs::read_link(&w).is_err() && deps_linked(&wt));
        assert_eq!(read(w.join("astro/index.js")).as_deref(), Some("astro"));
        assert_eq!(read(w.join("@astrojs/rss/index.js")).as_deref(), Some("rss"));
        assert_eq!(read(w.join(".bin/astro")).as_deref(), Some("bin"));
        // 图片、字体缓存带上，读好的文章不带
        assert!(w.join(".astro/assets/a.webp").is_file() && w.join(".cache/fonts/a.ttf").is_file());
        assert!(!w.join(".astro/data-store.json").exists());
        // 各写各的缓存；在工作树里加包也写不进主文件夹
        put(w.join(".astro/data-store.json"), "工作树的文章");
        put(w.join("@astrojs/new/index.js"), "x");
        put(w.join("newpkg/index.js"), "x");
        put(w.join(".bin/astro"), "改过");
        put(w.join(".bin/newpkg"), "x");
        assert_eq!(read(nm.join(".astro/data-store.json")).as_deref(), Some("主文件夹的文章"));
        assert_eq!(read(nm.join(".bin/astro")).as_deref(), Some("bin"));
        assert!(!nm.join(".bin/newpkg").exists());
        assert!(!nm.join("@astrojs/new").exists() && !nm.join("newpkg").exists());
        // 再挂一次：补上新装的，去掉没了的，自己的缓存留着
        put(nm.join("added/index.js"), "added");
        std::fs::remove_dir_all(nm.join("@astrojs/rss")).unwrap();
        share_node_modules(&main, &wt);
        assert!(w.join("added/index.js").is_file() && std::fs::symlink_metadata(w.join("@astrojs/rss")).is_err());
        assert_eq!(read(w.join(".astro/data-store.json")).as_deref(), Some("工作树的文章"));
        // 别处的依赖不会盖掉已经挂好的
        share_node_modules(&t.path().join("deploy"), &wt);
        assert!(w.join("astro/index.js").is_file());
        assert!(!unshare_node_modules_if_changed(&wt));
        // 主文件夹装了新版本（锁文件两边都跟着变）：重新挂
        for d in [&main, &wt] {
            put(d.join("package-lock.json"), "2");
        }
        put(nm.join(".package-lock.json"), "2");
        share_node_modules(&main, &wt);
        assert!(deps_linked(&wt) && !w.join("newpkg").exists());
        // 工作树的锁文件变了：拆掉，主文件夹的依赖一个不少
        put(wt.join("package-lock.json"), "3");
        assert!(unshare_node_modules_if_changed(&wt) && !w.exists());
        assert!(nm.join("astro/index.js").is_file() && nm.join("@astrojs").is_dir());
        // 主文件夹的依赖被删了：不留一堆断掉的链接
        put(wt.join("package-lock.json"), "2");
        share_node_modules(&main, &wt);
        std::fs::remove_dir_all(&nm).unwrap();
        share_node_modules(&main, &wt);
        assert!(!w.exists());
    }

    #[cfg(unix)]
    #[test]
    fn apps_in_a_subfolder_get_their_packages_too() {
        // cexask：代码在 site/ 里
        let t = tempfile::tempdir().unwrap();
        let (main, wt) = (t.path().join("main"), t.path().join("wt"));
        let put = |f: PathBuf, body: &str| { std::fs::create_dir_all(f.parent().unwrap()).unwrap(); std::fs::write(f, body).unwrap(); };
        for d in [&main, &wt] {
            put(d.join("site/pnpm-lock.yaml"), "1");
            put(d.join("site/package.json"), "{}");
            // 工作区里的子包：没有自己的锁文件，不单独挂
            put(d.join("packages/ui/package.json"), "{}");
        }
        put(main.join("site/node_modules/astro/index.js"), "astro");
        put(main.join("packages/ui/node_modules/x/index.js"), "x");
        // 没忽略的不挂，免得依赖被提交进仓库
        assert!(std::process::Command::new("git").arg("-C").arg(&wt).args(["init", "-q"]).status().unwrap().success());
        share_node_modules(&main, &wt);
        assert!(!wt.join("site/node_modules").exists());
        put(wt.join(".gitignore"), "node_modules/\n");
        share_node_modules(&main, &wt);
        assert!(deps_linked(&wt.join("site")) && wt.join("site/node_modules/astro/index.js").is_file());
        assert!(!wt.join("node_modules").exists() && !wt.join("packages/ui/node_modules").exists());
        put(wt.join("site/pnpm-lock.yaml"), "2");
        assert!(unshare_node_modules_if_changed(&wt) && !wt.join("site/node_modules").exists());
        assert!(main.join("site/node_modules/astro/index.js").is_file());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pnpm_packages_are_copied_so_a_reinstall_cannot_reach_the_site_folder() {
        let t = tempfile::tempdir().unwrap();
        let (main, wt) = (t.path().join("main"), t.path().join("wt"));
        let put = |f: PathBuf, body: &str| { std::fs::create_dir_all(f.parent().unwrap()).unwrap(); std::fs::write(f, body).unwrap(); };
        for d in [&main, &wt] {
            put(d.join("pnpm-lock.yaml"), "1");
            put(d.join("package.json"), "{}");
        }
        let (nm, w) = (main.join("node_modules"), wt.join("node_modules"));
        let bin = ".pnpm/astro@1/node_modules/astro/bin.js";
        put(nm.join(bin), "bin");
        put(nm.join(".astro/data-store.json"), "主文件夹的文章");
        std::os::unix::fs::symlink(".pnpm/astro@1/node_modules/astro", nm.join("astro")).unwrap();
        // 以前链过来的换成克隆
        std::fs::create_dir_all(&w).unwrap();
        put(w.join(LINKED_MARK), &nm.to_string_lossy());
        for _ in 0..2 {
            share_node_modules(&main, &wt);
            assert!(!deps_linked(&wt) && w.join("astro/bin.js").is_file());
            assert!(!w.join(".astro/data-store.json").exists());
            put(w.join(bin), "改过");
            assert_eq!(std::fs::read_to_string(nm.join(bin)).unwrap(), "bin");
        }
        put(wt.join("pnpm-lock.yaml"), "2");
        assert!(unshare_node_modules_if_changed(&wt) && !w.exists() && nm.join(bin).is_file());
    }

    #[tokio::test]
    async fn reattach_moves_the_old_worktree_with_spaces() {
        let root = std::env::temp_dir().join(format!("reattach-{}", uuid::Uuid::new_v4()));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |d: &Path, a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(d).args(a).status().unwrap().success());
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "init"]);
        // AI 的工作树在带空格的旧目录里，分支上有一次提交
        let old = root.join("Application Support/work/i1");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        run(&repo, &["worktree", "add", "-q", "-b", "pilot/ops-x", &old.to_string_lossy()]);
        std::fs::write(old.join("f.txt"), "ai").unwrap();
        run(&old, &["add", "f.txt"]);
        run(&old, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "ai"]);
        // 构建目录挪了：在新位置接上
        let new = root.join("Caches/work/i1");
        reattach_worktree(&repo, &new, "pilot/ops-x").await.unwrap();
        assert_eq!(std::fs::read_to_string(new.join("f.txt")).unwrap(), "ai");
        assert_eq!(current_branch(&new).await, "pilot/ops-x");
        assert!(!old.exists());
        // 让 AI 重新改：在另一个新位置用 -B 重建同名分支，旧的那份（这里是刚挪过去的 new）要先让出来
        let again = root.join("Caches/work/i1-again");
        worktree_at(&repo, &again, "main", Some("pilot/ops-x")).await.unwrap();
        assert_eq!(current_branch(&again).await, "pilot/ops-x");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn branch_names_are_restricted() {
        assert!(safe_branch("pilot/ops-meta-1"));
        for bad in ["", "-x", "a..b", "a/", "x.lock", "a b", "a;b", "a~1"] {
            assert!(!safe_branch(bad), "{bad}");
        }
        assert_eq!(slugify("改 /zh/exchanges 的 Title!!", 30), "zh-exchanges-title");
        assert_eq!(slugify("中文", 10), "change");
    }

    /// 真实 git：工作树能建、能复位，删掉主检出里的分支记录也不影响下次重建。
    #[tokio::test]
    async fn worktrees_can_be_created_and_reset() {
        if std::process::Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            let s = std::process::Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
            assert!(s.status.success(), "{args:?}: {}", String::from_utf8_lossy(&s.stderr));
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "1").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "one"]);
        let wt = t.path().join("wt");
        worktree_at(&repo, &wt, "main", None).await.unwrap();
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "1");
        std::fs::write(wt.join("a.txt"), "dirty").unwrap();
        std::fs::write(repo.join("a.txt"), "2").unwrap();
        run(&["commit", "-qam", "two"]);
        worktree_at(&repo, &wt, "main", None).await.unwrap();
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "2");
        let br = t.path().join("br");
        worktree_at(&repo, &br, "main", Some("pilot/x")).await.unwrap();
        assert_eq!(current_branch(&br).await, "pilot/x");
        assert!(is_clean(&br).await);
        std::fs::write(br.join("a.txt"), "3").unwrap();
        assert!(!is_clean(&br).await);
        remove_worktree(&repo, &br).await;
        assert!(!br.exists());
    }

    #[tokio::test]
    async fn contains_tells_whether_a_branch_has_the_latest_main() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        git_ok(d, &["init", "-q", "-b", "main"], "").await.unwrap();
        let commit = |n: &'static str| async move {
            std::fs::write(d.join(n), n).unwrap();
            git_ok(d, &["add", "-A"], "").await.unwrap();
            git_commit_ok(d, &["commit", "-qm", n]).await.unwrap();
        };
        commit("a").await;
        git_ok(d, &["branch", "pilot/x"], "").await.unwrap();
        assert!(contains(d, "main", "pilot/x").await);
        commit("fix").await;
        assert!(!contains(d, "main", "pilot/x").await);
        git_ok(d, &["branch", "-f", "pilot/x", "main"], "").await.unwrap();
        assert!(contains(d, "main", "pilot/x").await && contains(d, "main", "nope").await);
    }
}
