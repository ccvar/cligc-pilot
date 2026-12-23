//! Pilot-owned Google logins. Never replace the machine's agy login or run logout.
//! agy uses files only inside a private HOME while the child runs. The durable
//! credential belongs to Pilot's keychain. Only display metadata crosses IPC.
use crate::{
    brains, keychain,
    quota::{self, Window},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::OnceLock,
    time::Duration,
};
use tokio::{process::Command, sync::RwLock};
use zeroize::Zeroizing;

static ROOT: OnceLock<PathBuf> = OnceLock::new();
static EDIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
pub static TURNS: RwLock<()> = RwLock::const_new(());
static LOGIN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CANCEL: tokio::sync::Notify = tokio::sync::Notify::const_new();
const NATIVE: &str = "local";
const FILES: [&str; 3] = [
    "antigravity-oauth-token",
    "antigravity-oauth-token-unified",
    "antigravity-oauth-token-unified-session",
];
const BUSY: &str = "Antigravity 正在运行，请在本轮结束后再切换或移除账号";
/// 另加的账号每个对话共用一个登录文件夹，同一时间只能有一个对话在跑
const CHAT_BUSY: &str = "这个 Google 账号已经有一个 Gemini 对话在跑：另加的账号同一时间只能开一个对话。等那个对话这一轮结束再发，或者在设置里切回本机账号";
const READ_FAILED: &str = "无法读取账号，请检查登录或网络";
const READ_TIMEOUT: &str = "读取账号超时";
type Res<T> = Result<T, String>;
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Account {
    id: String,
    email: String,
    name: String,
    #[serde(skip_deserializing)]
    windows: Vec<Window>,
    #[serde(skip_deserializing)]
    updated: i64,
    #[serde(skip_deserializing)]
    error: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Accounts {
    active: String,
    auto_switch: bool,
    accounts: Vec<Account>,
}
impl Default for Accounts {
    fn default() -> Self {
        Self {
            active: NATIVE.into(),
            auto_switch: false,
            accounts: vec![Account {
                id: NATIVE.into(),
                ..Default::default()
            }],
        }
    }
}
impl Accounts {
    fn get(&self, id: &str) -> Res<&Account> {
        self.accounts
            .iter()
            .find(|a| a.id == id)
            .ok_or_else(|| "找不到这个账号".into())
    }
    fn current(&self) -> Res<&Account> {
        self.get(&self.active)
    }
    fn save(&self) -> Res<()> {
        self.current()?;
        let mut cfg = self.clone();
        for a in &mut cfg.accounts {
            a.windows.clear();
            a.updated = 0;
            a.error.clear();
        }
        crate::sites::write_atomic(
            &file()?,
            &serde_json::to_vec(&cfg).map_err(|e| e.to_string())?,
        )?;
        Ok(())
    }
}
pub fn init(dir: &Path) {
    let _ = ROOT.set(dir.join("agy-accounts"));
    // Clean a credential left behind by an interrupted interactive turn, never a live profile.
    if let Ok(cfg) = load() {
        for a in cfg.accounts.iter().skip(1) {
            let h = dir.join("agy-accounts").join(&a.id);
            if let Ok(lock) = fs::File::open(h.join(".busy")) {
                if lock.try_lock().is_ok() {
                    clear_files(&h)
                }
            }
        }
    }
}
fn root() -> Res<&'static PathBuf> {
    ROOT.get().ok_or_else(|| "账号目录尚未初始化".into())
}
fn file() -> Res<PathBuf> {
    Ok(root()?.join("accounts.json"))
}
fn load() -> Res<Accounts> {
    if ROOT.get().is_none() {
        return Ok(Accounts::default());
    }
    let bytes = match fs::read(file()?) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Accounts::default()),
        Err(e) => return Err(e.to_string()),
    };
    let cfg: Accounts =
        serde_json::from_slice(&bytes).map_err(|_| "账号配置损坏，请检查 accounts.json")?;
    cfg.current()?;
    if cfg.accounts.first().is_none_or(|a| a.id != NATIVE)
        || cfg
            .accounts
            .iter()
            .skip(1)
            .any(|a| a.id == NATIVE || a.email.is_empty())
    {
        return Err("账号配置无效".into());
    }
    if cfg
        .accounts
        .iter()
        .any(|a| a.id != NATIVE && uuid::Uuid::parse_str(&a.id).is_err())
    {
        return Err("无效的账号标识".into());
    }
    Ok(cfg)
}
pub fn active_id() -> String {
    load().map(|c| c.active).unwrap_or_default()
}
pub fn label() -> String {
    load()
        .and_then(|c| Ok(c.current()?.label()))
        .unwrap_or_default()
}
impl Account {
    fn label(&self) -> String {
        if !self.name.is_empty() {
            self.name.clone()
        } else {
            self.email.clone()
        }
    }
    fn secret(&self) -> String {
        format!("agy:{}", self.id)
    }
}
fn private(path: &Path) -> Res<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .recursive(true)
        .create(path)
        .map_err(|e| e.to_string())?;
    if path.is_symlink() {
        return Err("账号目录不能使用符号链接".into());
    }
    Ok(())
}
fn clear_files(home: &Path) {
    if home.is_symlink() || home.join(".gemini").is_symlink() || data(home).is_symlink() {
        return;
    }
    for f in FILES {
        let _ = fs::remove_file(data(home).join(f));
    }
}
fn data(home: &Path) -> PathBuf {
    home.join(".gemini/antigravity-cli")
}
/// 换了 HOME 后 agy 跑的构建命令也跟着换：Go / npm / cargo 这些缓存会指向空的临时目录，
/// 每轮都要重新下载依赖，沙箱不让联网就直接构建失败（52 个 Go 站）。缓存位置固定回真正的家目录；
/// 你自己已经设了的变量原样继承，不覆盖。
fn tool_dirs(real: &Path) -> Vec<(&'static str, PathBuf)> {
    let mut v = vec![
        ("GOPATH", real.join("go")),
        ("CARGO_HOME", real.join(".cargo")),
        ("RUSTUP_HOME", real.join(".rustup")),
        ("npm_config_cache", real.join(".npm")),
        ("BUN_INSTALL_CACHE_DIR", real.join(".bun/install/cache")),
    ];
    if cfg!(target_os = "macos") {
        let caches = real.join("Library/Caches");
        v.extend([
            ("GOCACHE", caches.join("go-build")),
            ("GOENV", real.join("Library/Application Support/go/env")),
            ("npm_config_store_dir", real.join("Library/pnpm/store")),
            ("YARN_CACHE_FOLDER", caches.join("Yarn")),
            ("PIP_CACHE_DIR", caches.join("pip")),
            ("PLAYWRIGHT_BROWSERS_PATH", caches.join("ms-playwright")),
            ("HUGO_CACHEDIR", caches.join("hugo_cache")),
        ]);
    } else if cfg!(unix) {
        let caches = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).unwrap_or_else(|| real.join(".cache"));
        let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| real.join(".config"));
        v.extend([
            ("GOCACHE", caches.join("go-build")),
            ("GOENV", config.join("go/env")),
            ("PIP_CACHE_DIR", caches.join("pip")),
            ("PLAYWRIGHT_BROWSERS_PATH", caches.join("ms-playwright")),
        ]);
    }
    v
}
fn isolated(cmd: &mut Command, home: &Path) {
    if let Some(real) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from) {
        for (k, v) in tool_dirs(&real) {
            if std::env::var_os(k).is_none() {
                cmd.env(k, v);
            }
        }
    }
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
        .env_remove("AGY_ADC_AUTH")
        .env_remove("GOOGLE_APPLICATION_CREDENTIALS")
        .env_remove("GOOGLE_CLOUD_PROJECT")
        .env_remove("GOOGLE_CLOUD_QUOTA_PROJECT");
}
fn read_login(home: &Path) -> Res<Zeroizing<String>> {
    let mut parts = Zeroizing::new(Vec::<String>::new());
    private(&home.join(".gemini"))?;
    private(&data(home))?;
    for f in FILES {
        let p = data(home).join(f);
        if p.is_symlink() {
            return Err("无效的登录文件".into());
        }
        parts.push(match fs::read_to_string(p) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            _ => return Err("读取登录文件失败".into()),
        });
    }
    let unified = data(home).join(FILES[2]).exists();
    if unified && parts[2].is_empty() {
        parts[2] = "1".into();
    }
    if parts[usize::from(unified)].is_empty() {
        return Err("未找到独立登录，未保存账号。请检查 agy 版本".into());
    }
    Ok(Zeroizing::new(
        serde_json::to_string(&*parts).map_err(|_| "登录数据无效")?,
    ))
}
fn stage(home: &Path, secret: &str) -> Res<()> {
    private(home)?;
    private(&home.join(".gemini"))?;
    private(&data(home))?;
    let parts = Zeroizing::new(
        serde_json::from_str::<[String; 3]>(secret).map_err(|_| "登录已损坏，请重新绑定")?,
    );
    for (i, f) in FILES.iter().enumerate() {
        let p = data(home).join(f);
        if p.exists() || p.is_symlink() {
            fs::remove_file(&p).map_err(|_| "无法清理旧的登录文件")?;
        }
        if parts[i].is_empty() {
            continue;
        }
        let mut opts = fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        use std::io::Write;
        opts.create_new(true)
            .write(true)
            .open(p)
            .and_then(|mut f| f.write_all(parts[i].as_bytes()))
            .map_err(|_| "无法准备独立登录")?;
    }
    Ok(())
}
pub struct Profile {
    account: Account,
    home: Option<PathBuf>,
    _dir: Option<tempfile::TempDir>,
    original: Zeroizing<String>,
    _lock: Option<fs::File>,
}
impl Drop for Profile {
    fn drop(&mut self) {
        if let Some(home) = &self.home {
            if let Ok(next) = read_login(home) {
                if next != self.original
                    && keychain::get_named_secret_fresh(&self.account.secret())
                        .is_ok_and(|s| s == *self.original)
                {
                    let _ = keychain::set_named_secret(&self.account.secret(), &next);
                }
            }
            clear_files(home);
        }
    }
}
impl Profile {
    fn open(account: Account, chat: bool) -> Res<Self> {
        let mut p = Self {
            account,
            home: None,
            _dir: None,
            original: Zeroizing::new(String::new()),
            _lock: None,
        };
        if p.account.id == NATIVE {
            return Ok(p);
        }
        p.original = Zeroizing::new(
            keychain::get_named_secret_fresh(&p.account.secret())
                .map_err(|_| "取不到 Google 登录，请解锁钥匙串或重新绑定")?,
        );
        let home = if chat {
            let h = root()?.join(&p.account.id);
            private(&h)?;
            let lock = fs::File::create(h.join(".busy")).map_err(|_| CHAT_BUSY)?;
            lock.try_lock().map_err(|_| CHAT_BUSY)?;
            p._lock = Some(lock);
            h
        } else {
            let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
            let h = dir.path().to_owned();
            p._dir = Some(dir);
            h
        };
        if let Err(e) = stage(&home, &p.original) {
            clear_files(&home);
            return Err(e);
        }
        p.home = Some(home);
        Ok(p)
    }
    pub fn current(chat: bool) -> Res<Self> {
        Self::open(load()?.current()?.clone(), chat)
    }
    pub fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }
    pub fn apply(&self, cmd: &mut Command) {
        if let Some(h) = &self.home {
            isolated(cmd, h)
        }
    }
    pub fn account(&self) -> String {
        self.account.label()
    }
    pub fn id(&self) -> &str {
        &self.account.id
    }
    async fn output(&self, args: &[&str]) -> Res<String> {
        let mut cmd = cli()?;
        self.apply(&mut cmd);
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let out = tokio::time::timeout(
            Duration::from_secs(15),
            cmd.current_dir(dir.path()).args(args).output(),
        )
        .await
        .map_err(|_| READ_TIMEOUT)?
        .map_err(|_| "无法启动 agy")?;
        if !out.status.success() {
            return Err(READ_FAILED.into());
        }
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        if args == ["login", "--status"] {
            text.push_str(&String::from_utf8_lossy(&out.stderr));
        }
        Ok(text)
    }
    pub async fn verify(&self) -> Res<String> {
        let email = email_from_status(&self.output(&["login", "--status"]).await?)?;
        if !self.account.email.is_empty() && self.account.email != email {
            return Err("登录身份已改变，请刷新账号".into());
        }
        Ok(email)
    }
    pub async fn verify_bound(&self) -> Res<()> {
        if self.account.email.is_empty() {
            return Ok(());
        }
        // 每轮开始前都要联网核对一次；网络偶尔断一下不该让整轮失败、换成备用模型（gaterar）。身份变了这类不重试
        for wait in [2, 5] {
            match self.verify().await {
                Err(e) if e == READ_FAILED || e == READ_TIMEOUT => tokio::time::sleep(Duration::from_secs(wait)).await,
                r => return r.map(|_| ()),
            }
        }
        self.verify().await.map(|_| ())
    }
    async fn probe(&self) -> Res<Vec<Window>> {
        let raw = self.output(&["usage", "--json"]).await?;
        let rows = quota::gemini_rows(&serde_json::from_str(&raw).map_err(|_| "无法解析用量")?);
        if rows.is_empty() {
            return Err("未读到额度".into());
        }
        Ok(rows)
    }
}
fn cli() -> Res<Command> {
    let mut c = brains::antigravity_command(&brains::antigravity_bin().ok_or("未安装 agy")?);
    c.stdin(Stdio::null()).stderr(Stdio::piped());
    Ok(c)
}
fn email_from_status(s: &str) -> Res<String> {
    s.split_whitespace()
        .find(|s| s.contains('@') && s.len() <= 320 && !s.contains('/'))
        .map(|s| {
            s.trim_matches(|c: char| matches!(c, '<' | '>' | '(' | ')' | '.' | ','))
                .to_lowercase()
        })
        .ok_or_else(|| "未能核对 Google 账号".into())
}
fn changed() {
    use tauri::Emitter;
    if let Some(app) = crate::APP.get() {
        let _ = app.emit("agy-accounts-changed", ());
    }
}
const REGION_ERROR: &str = "Google 判定该账号所在地区暂不支持 Antigravity，未绑定。请核对该账号关联的国家或地区，或选择其他符合条件的账号。";
const REGION_PATTERNS: &[&str] = &[
    "not currently available in your location",
    "not available in your location",
    "not available in your country",
    "not available in your region",
];

// Never send raw agy output to a log or the renderer. It may contain OAuth URLs.
fn login_failure(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> String {
    let has = |terms: &[&str]| {
        [stderr, stdout].iter().any(|bytes| {
            let text = Zeroizing::new(String::from_utf8_lossy(bytes).to_ascii_lowercase());
            terms.iter().any(|term| text.contains(term))
        })
    };
    if has(REGION_PATTERNS) {
        return REGION_ERROR.into();
    }
    let reason = if has(&[
        "verification required",
        "eligibility check failed",
        "not eligible",
    ]) {
        "Google 要求验证账号或检查使用资格，请按 Antigravity 的提示完成验证"
    } else if has(&[
        "invalid_grant",
        "invalid grant",
        "authorization code expired",
        "state mismatch",
    ]) {
        "授权码已失效或与本次登录不匹配，请关闭旧登录页后重新添加"
    } else if has(&[
        "access_denied",
        "permission_denied",
        "access denied",
        "403 forbidden",
    ]) {
        "Google 拒绝了授权，请确认账号或组织允许使用 Antigravity"
    } else if has(&[
        "timeout",
        "timed out",
        "deadline exceeded",
        "connection reset",
        "connection refused",
        "dial tcp",
        "tls handshake",
        "no such host",
        "proxyconnect",
        "network is unreachable",
        "x509:",
    ]) {
        "agy 连接 Google 服务失败，请检查网络和代理后重试"
    } else if has(&[
        "keyring",
        "keychain",
        "permission denied",
        "failed to save",
        "read-only file system",
        "failed to store",
    ]) {
        "agy 未能保存登录，请检查本机存储权限"
    } else if has(&[
        "interactive",
        "not a tty",
        "end of file",
        "eof",
        "terms of service",
        "select a plan",
    ]) {
        "agy 需要在终端继续确认，请使用终端登录"
    } else if has(&[
        "token exchange",
        "exchange token",
        "exchange code",
        "oauth2:",
    ]) {
        "Google 回调后 agy 换取登录凭据失败，请重试"
    } else {
        "agy 未完成登录，未检测到可核验的独立账号"
    };
    let status = code
        .map(|n| format!("退出码 {n}"))
        .unwrap_or_else(|| "进程中断".into());
    format!("{reason}（{status}）")
}

async fn browser_login(home: &Path) -> Res<Option<String>> {
    let mut cmd = cli()?;
    isolated(&mut cmd, home);
    cmd.current_dir(home)
        .arg("login")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd.spawn().map_err(|_| "无法打开 Google 登录")?;
    // antigravity_command uses kill_on_drop for cancellation and timeout.
    let mut out = child
        .wait_with_output()
        .await
        .map_err(|_| "无法读取 agy 登录结果")?;
    let failure =
        (!out.status.success()).then(|| login_failure(out.status.code(), &out.stdout, &out.stderr));
    use zeroize::Zeroize;
    out.stdout.zeroize();
    out.stderr.zeroize();
    if failure.as_deref() == Some(REGION_ERROR) {
        return Err(REGION_ERROR.into());
    }
    Ok(failure)
}

#[cfg(target_os = "macos")]
async fn terminal_login(home: &Path) -> Res<Option<String>> {
    use std::os::unix::fs::PermissionsExt;
    let bin = brains::antigravity_bin().ok_or("未安装 agy")?;
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\"'\"'"));
    // Only the isolated directory and executable paths are in the script.
    // Never pass the login URL, token, or proxy credentials in argv.
    let script = home.join("Pilot-Google.command");
    let done = home.join("login-result");
    // A pseudo-terminal preserves interactive prompts. Never record the stream:
    // the result file contains just an exit code or a fixed reason.
    let body = format!(
        r#"#!/bin/zsh -f
umask 077
cd -- {} || exit 1
export HOME="$PWD" USERPROFILE="$PWD" AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1
unset AGY_ADC_AUTH GOOGLE_APPLICATION_CREDENTIALS GOOGLE_CLOUD_PROJECT GOOGLE_CLOUD_QUOTA_PROJECT GEMINI_API_KEY GOOGLE_API_KEY
export NO_PROXY=localhost,127.0.0.1,::1,.local
echo 'Pilot · 请在浏览器登录，返回这里完成可能出现的确认。请勿分享登录链接。'
/usr/bin/script -q /dev/null {} login | /usr/bin/tee /dev/tty | /usr/bin/grep -iE {} >/dev/null
codes=("${{pipestatus[@]}}")
result=$codes[1]
if [[ "$codes[3]" == 0 && "$result" != 0 ]]; then result=region; fi
echo "$result" > login-result.tmp && /bin/mv login-result.tmp login-result
echo '请回到 Pilot 核对账号绑定结果。'
"#,
        quote(home.to_str().ok_or("登录目录无效")?),
        quote(&bin),
        quote(&REGION_PATTERNS.join("|"))
    );
    fs::write(&script, body).map_err(|_| "无法创建登录终端")?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700))
        .map_err(|_| "无法设置登录终端权限")?;
    let status = Command::new("/usr/bin/open")
        .arg(&script)
        .status()
        .await
        .map_err(|_| "无法启动登录终端")?;
    if !status.success() {
        return Err("无法打开登录终端".into());
    }
    loop {
        if let Ok(r) = fs::read_to_string(&done) {
            if r.trim() == "region" {
                return Err(REGION_ERROR.into());
            }
            let code = r.trim().parse::<i32>().ok();
            return Ok((code != Some(0)).then(|| "终端登录未完成，请查看终端中的 agy 提示".into()));
        }
        tokio::time::sleep(Duration::from_millis(350)).await;
    }
}
#[cfg(not(target_os = "macos"))]
async fn terminal_login(_: &Path) -> Res<Option<String>> {
    Err("当前系统不支持终端登录".into())
}

async fn add(terminal: bool) -> Res<()> {
    let _login = LOGIN.try_lock().map_err(|_| "正在登录")?;
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    private(&data(dir.path()))?;
    // Reject CLI versions that ignore the private HOME and reuse the OS login.
    let mut check = cli()?;
    isolated(&mut check, dir.path());
    let status = tokio::time::timeout(
        Duration::from_secs(10),
        check
            .current_dir(dir.path())
            .args(["login", "--status"])
            .output(),
    )
    .await
    .map_err(|_| "无法检查账号隔离")?
    .map_err(|_| "无法启动 agy")?;
    if status.status.code() != Some(1)
        || ![status.stdout, status.stderr].iter().any(|s| {
            String::from_utf8_lossy(s)
                .to_lowercase()
                .contains("not signed in")
        })
    {
        return Err("当前 agy 无法确认登录隔离，已停止添加，请升级客户端".into());
    }
    let login = async {
        if terminal {
            terminal_login(dir.path()).await
        } else {
            browser_login(dir.path()).await
        }
    };
    let warning = tokio::select! {
        biased;
        _=CANCEL.notified()=>return Err("已取消本次 Google 登录".into()),
        _=tokio::time::sleep(Duration::from_secs(300))=>return Err("等待 Google 登录超过 5 分钟，请重新添加".into()),
        result=login=>result?,
    };
    // agy may have committed its OAuth state before a later step fails.
    // Never trust the callback or exit status alone. Recheck in a second clean HOME.
    let secret = read_login(dir.path()).map_err(|e| warning.clone().unwrap_or(e))?;
    let mut account = Account {
        id: uuid::Uuid::new_v4().to_string(),
        ..Default::default()
    };
    // A second, clean HOME must reproduce the login from the saved files alone.
    let test = tempfile::tempdir().map_err(|e| e.to_string())?;
    stage(test.path(), &secret)?;
    let probe = Profile {
        account: account.clone(),
        home: Some(test.path().to_owned()),
        _dir: Some(test),
        original: secret,
        _lock: None,
    };
    account.email = probe
        .verify()
        .await
        .map_err(|e| warning.clone().unwrap_or(e))?;
    if let Some(reason) = warning {
        // Confirm the account is usable before accepting an abnormal CLI exit.
        let models = probe
            .output(&["models"])
            .await
            .map_err(|_| reason.clone())?;
        if brains::antigravity_models(&models).is_empty() {
            return Err(reason);
        }
    }
    let _edit = EDIT.lock().await;
    let mut cfg = load()?;
    let native = Profile::open(
        Account {
            id: NATIVE.into(),
            ..Default::default()
        },
        false,
    )?
    .verify()
    .await
    .ok();
    if native.as_ref() == Some(&account.email)
        || cfg.accounts.iter().any(|a| a.email == account.email)
    {
        return Err("该 Google 账号已绑定，请选择其他账号".into());
    }
    let key = account.secret();
    if let Err(e) = keychain::set_named_secret(&key, &read_login(probe.home().unwrap())?) {
        let _ = keychain::delete_named_secret(&key);
        return Err(e);
    }
    cfg.accounts.push(account);
    if let Err(e) = cfg.save() {
        let _ = keychain::delete_named_secret(&key);
        return Err(e);
    }
    changed();
    Ok(())
}
/// 别的账号最近一次读到的用量（只在内存里，不写进 accounts.json）：打开用量面板先拿它显示，
/// 不用每次都等 agy 跑完（读一次约 6 秒），后台再刷新
static LAST: std::sync::Mutex<Vec<Account>> = std::sync::Mutex::new(Vec::new());
fn remember(a: &Account) {
    if a.error.is_empty() && !a.windows.is_empty() {
        let mut last = LAST.lock().unwrap();
        last.retain(|x| x.id != a.id);
        last.push(a.clone());
    }
}
fn with_last(mut cfg: Accounts) -> Accounts {
    let last = LAST.lock().unwrap();
    for a in &mut cfg.accounts {
        if let Some(x) = last.iter().find(|x| x.id == a.id && (a.email.is_empty() || x.email == a.email)) {
            a.windows = x.windows.clone();
            a.updated = x.updated;
        }
    }
    cfg
}
async fn inspect(mut a: Account) -> Account {
    let result = async {
        let p = Profile::open(a.clone(), false)?;
        a.email = p.verify().await?;
        let windows = p.probe().await?;
        a.windows = windows;
        a.updated = chrono::Utc::now().timestamp();
        Ok::<_, String>(())
    }
    .await;
    if let Err(e) = result {
        a.error = e;
    }
    remember(&a);
    a
}
async fn list() -> Res<Accounts> {
    inspect_accounts(load()?).await
}
async fn inspect_accounts(mut cfg: Accounts) -> Res<Accounts> {
    let mut jobs = tokio::task::JoinSet::new();
    for (i, a) in cfg.accounts.iter().cloned().enumerate() {
        jobs.spawn(async move { (i, inspect(a).await) });
    }
    while let Some(r) = jobs.join_next().await {
        let (i, a) = r.map_err(|_| "读取账号失败")?;
        cfg.accounts[i] = a;
    }
    Ok(cfg)
}
#[tauri::command]
pub async fn agy_accounts(action: String, id: String, value: String) -> Res<Accounts> {
    match action.as_str() {
        "list" => {}
        // The subscription summary already probes the active profile.
        "other_usage" | "other_cached" => {
            let mut cfg = load()?;
            cfg.accounts.retain(|a| a.id != cfg.active);
            // other_cached：只拿上次读到的（立刻返回），没读过的 updated 是 0
            if action == "other_cached" { return Ok(with_last(cfg)); }
            return inspect_accounts(cfg).await;
        }
        "cancel" => {
            CANCEL.notify_waiters();
            return load();
        }
        "add" | "add_terminal" => add(action == "add_terminal").await?,
        _ => {
            let _lock = EDIT.lock().await;
            let mut cfg = load()?;
            match action.as_str() {
                "auto" => {
                    if value != "true" && value != "false" {
                        return Err("无效的开关".into());
                    }
                    cfg.auto_switch = value == "true";
                    if cfg.auto_switch {
                        if cfg.accounts.len() < 2 {
                            return Err("请先添加另一个 Google 账号".into());
                        }
                        let a = cfg
                            .accounts
                            .iter_mut()
                            .find(|a| a.id == NATIVE)
                            .ok_or("缺少本机账号")?;
                        a.email.clear();
                        a.email = Profile::open(a.clone(), false)?.verify().await?;
                        if cfg
                            .accounts
                            .iter()
                            .skip(1)
                            .any(|a| a.email == cfg.accounts[0].email)
                        {
                            return Err("本机账号与已绑定的账号重复".into());
                        }
                    } else {
                        cfg.accounts[0].email.clear();
                    }
                    cfg.save()?;
                }
                "rename" => {
                    let name = value.trim();
                    if name.chars().count() > 32 || name.chars().any(char::is_control) {
                        return Err("备注最多 32 个字符".into());
                    }
                    cfg.accounts
                        .iter_mut()
                        .find(|a| a.id == id)
                        .ok_or("找不到账号")?
                        .name = name.into();
                    cfg.save()?;
                }
                "select" => {
                    let mut a = cfg.get(&id)?.clone();
                    if id == NATIVE {
                        a.email.clear()
                    }
                    let p = Profile::open(a, false)?;
                    let email = p.verify().await?;
                    if brains::antigravity_models(&p.output(&["models"]).await?).is_empty() {
                        return Err("未读到可用的 Gemini 4 模型，请检查账号权限".into());
                    }
                    let _idle = TURNS.try_write().map_err(|_| BUSY)?;
                    if id == NATIVE && cfg.auto_switch {
                        if cfg.accounts.iter().skip(1).any(|a| a.email == email) {
                            return Err("本机账号与已绑定的账号重复，请先关闭自动切换".into());
                        }
                        cfg.accounts[0].email = email;
                    }
                    cfg.active = id;
                    cfg.save()?;
                }
                "remove" => {
                    let _idle = TURNS.try_write().map_err(|_| BUSY)?;
                    if id == NATIVE || id == cfg.active {
                        return Err("请先切换到其他账号。本机登录由 agy 管理".into());
                    }
                    let key = cfg.get(&id)?.secret();
                    let before = cfg.clone();
                    cfg.accounts.retain(|a| a.id != id);
                    if cfg.accounts.len() == 1 {
                        cfg.auto_switch = false;
                        cfg.accounts[0].email.clear();
                    }
                    cfg.save()?;
                    if let Err(e) = keychain::delete_named_secret(&key) {
                        before.save()?;
                        return Err(e);
                    }
                }
                _ => return Err("未知的账号操作".into()),
            }
            changed();
        }
    }
    list().await
}
fn remaining(rows: &[Window]) -> Option<f64> {
    let now = chrono::Utc::now().timestamp();
    rows.iter()
        .filter(|w| w.group == "gemini" && w.reset.is_none_or(|r| r > now))
        .map(|w| 100. - w.used)
        .reduce(f64::min)
}
fn choose(
    accounts: &[Account],
    current: &str,
    reserve: u32,
    excluded: &[String],
) -> Option<String> {
    accounts
        .iter()
        .filter(|a| {
            a.id != current
                && !excluded.contains(&a.id)
                && a.error.is_empty()
                && !a.email.is_empty()
        })
        .filter_map(|a| Some((a, remaining(&a.windows)?)))
        .filter(|(_, left)| *left > reserve as f64 + 1e-7)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(a, _)| a.id.clone())
}
pub fn enabled(m: &(String, String)) -> bool {
    m.0 == "antigravity"
        && m.1.starts_with("gemini-")
        && load().is_ok_and(|c| c.auto_switch && c.accounts.len() > 1)
}
pub async fn rotate(
    from: &str,
    reserve: u32,
    model: &(String, String),
    excluded: &[String],
) -> bool {
    let _edit = EDIT.lock().await;
    let Ok(mut cfg) = load() else { return false };
    if !cfg.auto_switch {
        return false;
    }
    if cfg.active != from {
        return !excluded.contains(&cfg.active);
    }
    if TURNS.try_write().is_err() {
        return false;
    }
    let mut candidates = vec![];
    let mut jobs = tokio::task::JoinSet::new();
    for a in &cfg.accounts {
        if a.id == from || excluded.contains(&a.id) || crate::site_runner::agy_limited(model, &a.id)
        {
            continue;
        }
        jobs.spawn(inspect(a.clone()));
    }
    while let Some(r) = jobs.join_next().await {
        if let Ok(a) = r {
            candidates.push(a)
        }
    }
    while let Some(id) = choose(&candidates, from, reserve, excluded) {
        let Some(i) = candidates.iter().position(|a| a.id == id) else {
            break;
        };
        let Ok(p) = Profile::open(candidates.remove(i), false) else {
            continue;
        };
        if p.verify().await.is_err() {
            continue;
        }
        let Ok(models) = p.output(&["models"]).await else {
            continue;
        };
        if !brains::antigravity_models(&models)
            .iter()
            .any(|(m, _)| m == &model.1)
        {
            continue;
        }
        let Ok(_idle) = TURNS.try_write() else {
            return false;
        };
        cfg.active = id;
        if cfg.save().is_err() {
            return false;
        }
        changed();
        return true;
    }
    false
}
pub fn has_alternative(m: &(String, String)) -> bool {
    load().is_ok_and(|cfg| {
        cfg.accounts
            .iter()
            .any(|a| a.id != cfg.active && !crate::site_runner::agy_limited(m, &a.id))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn swapped_home_keeps_build_caches_in_the_real_home() {
        let real = std::env::var_os("HOME").map(PathBuf::from).unwrap();
        let mut cmd = Command::new("true");
        isolated(&mut cmd, Path::new("/tmp/pilot-agy-x"));
        let env: std::collections::HashMap<_, _> = cmd.as_std().get_envs().collect();
        assert_eq!(env[std::ffi::OsStr::new("HOME")], Some(std::ffi::OsStr::new("/tmp/pilot-agy-x")));
        for k in ["GOPATH", "CARGO_HOME", "npm_config_cache"] {
            if std::env::var_os(k).is_none() {
                let v = env[std::ffi::OsStr::new(k)].unwrap();
                assert!(Path::new(v).starts_with(&real), "{k}");
            }
        }
        #[cfg(target_os = "macos")]
        if std::env::var_os("GOCACHE").is_none() {
            assert_eq!(env[std::ffi::OsStr::new("GOCACHE")], Some(real.join("Library/Caches/go-build").as_os_str()));
        }
    }
    #[test]
    fn login_errors_are_specific_and_never_include_oauth_material() {
        let region=b"Error: Your current account is not eligible for Antigravity, because it is not currently available in your location.";
        assert_eq!(login_failure(Some(1), b"", region), REGION_ERROR);
        assert_eq!(login_failure(Some(1), region, b""), REGION_ERROR);
        let msg = login_failure(
            Some(1),
            b"https://example.invalid/?code=private",
            b"dial tcp: timeout",
        );
        assert!(msg.contains("网络") && msg.contains("退出码 1"));
        assert!(!msg.contains("private") && !msg.contains("https"));
        assert!(login_failure(Some(2), b"", b"invalid_grant").contains("授权码"));
        assert!(login_failure(Some(1), b"", b"unexpected EOF").contains("终端"));
    }
    #[test]
    fn prefer_largest_usable_shared_window_and_skip_unknown() {
        let sample = |id: &str, h: f64, w: f64| Account {
            id: id.into(),
            email: format!("{id}@example.org"),
            windows: quota::gemini_rows(
                &serde_json::json!({"command":{"data":{"groups":[{"buckets":[
                    {"id":"gemini-5h","window":"5h","remaining_fraction":h},
                    {"id":"gemini-weekly","window":"weekly","remaining_fraction":w},
                    {"id":"3p-weekly","window":"weekly","remaining_fraction":0}
                ]}]}}}),
            ),
            ..Default::default()
        };
        let mut a = vec![
            sample("a", 1., 1.),
            sample("b", 0.9, 0.1),
            sample("c", 0.4, 0.5),
            sample("d", 0.8, 0.8),
        ];
        a[3].error = "verification".into();
        assert_eq!(choose(&a, "a", 10, &[]).as_deref(), Some("c"));
        assert!(choose(&a, "a", 10, &["c".into()]).is_none());
        assert!(choose(&a, "a", 40, &[]).is_none());
    }
    #[tokio::test]
    #[ignore = "use a temporary copy of two dev accounts; requires real keychain"]
    async fn live_dev_account_rotation() {
        assert!(std::env::var_os("PILOT_TEST_REAL_KEYCHAIN").is_some());
        let original = PathBuf::from(std::env::var_os("PILOT_TEST_AGY_CONFIG").unwrap());
        let dir = tempfile::tempdir().unwrap();
        init(dir.path());
        let raw = fs::read(&original).unwrap();
        crate::sites::write_atomic(&file().unwrap(), &raw).unwrap();
        let cfg = list().await.unwrap();
        assert_eq!(cfg.accounts.len(), 2);
        for a in &cfg.accounts {
            assert!(a.error.is_empty(), "{}", a.error);
            assert!(!a.email.is_empty() && remaining(&a.windows).is_some());
            println!("{}: {} windows, limiting remaining {:.1}%", if a.id==NATIVE {"native"} else {"Pilot"},a.windows.len(),remaining(&a.windows).unwrap());
        }
        assert!(cfg.accounts[0].email!=cfg.accounts[1].email);
        let initial=cfg.active.clone();
        let other=cfg.accounts.iter().find(|a|a.id!=initial).unwrap().id.clone();
        let m=("antigravity".into(),"gemini-4-neon".into());
        agy_accounts("auto".into(),String::new(),"true".into()).await.unwrap();
        assert!(enabled(&m));
        let mut attempts = Vec::new();
        crate::site_runner::managed_gemini_turn(&m, initial.clone(), 0, false, "任务".into(),
            || false, |line| println!("{line}"), |prompt| {
                attempts.push((active_id(), prompt));
                std::future::ready(if attempts.len() == 1 {
                    Err(format!("{}simulated quota limit", crate::site_ops::AI_LIMIT))
                } else { Ok(()) })
            }).await.unwrap();
        assert_eq!(attempts.len(), 2);
        assert!(attempts[0].0 == initial && attempts[1].0 == other);
        assert!(attempts[1].1.contains("先检查工作区"));
        assert!(active_id()==other);
        assert!(!rotate(&other,0,&m,&[initial.clone()]).await);
        agy_accounts("select".into(),initial.clone(),String::new()).await.unwrap();
        assert!(active_id()==initial);
        assert!(fs::read(original).unwrap()==raw);
        println!("Separate identities verified, rotation and manual return passed, original settings unchanged.");
    }
    #[tokio::test]
    #[ignore = "real installed CLI, no login changes"]
    async fn live_native_and_empty_profile() {
        let profile = Profile::current(false).unwrap();
        let email = profile.verify().await.unwrap();
        let rows = profile.probe().await.unwrap();
        assert!(remaining(&rows).is_some());
        let d = tempfile::tempdir().unwrap();
        let mut cmd = cli().unwrap();
        isolated(&mut cmd, d.path());
        let out = cmd.args(["login", "--status"]).output().await.unwrap();
        assert!(!out.status.success());
        assert_eq!(profile.verify().await.unwrap(), email);
        println!("Native identity unchanged, Gemini windows available, empty profile signed out.");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn isolated_account_lifecycle() {
        // Own process: never change PATH, keychain or app directory for other tests.
        if std::env::var_os("PILOT_TEST_AGY_CHILD").is_none() {
            use std::os::unix::fs::PermissionsExt;
            let d = tempfile::tempdir().unwrap();
            let bin = d.path().join("agy");
            fs::write(&bin,r#"#!/bin/sh
set -eu
f="$HOME/.gemini/antigravity-cli/antigravity-oauth-token"
if [ "$*" = "login" ]; then
    test "$AGY_CLI_FORCE_FILE_TOKEN_STORAGE" = 1
    echo "fixture-secret" > "$f"
    echo "post-login command failed" >&2
    exit 1
fi
if [ "${AGY_CLI_FORCE_FILE_TOKEN_STORAGE:-}" = 1 ]; then
    test -f "$f" || { echo "not signed in" >&2; exit 1; }
    email=other@example.org
else
    email=local@example.org
fi
case "$*" in
 "login --status") echo "Signed in as $email (Google OAuth)." ;;
 "usage --json") echo '{"command":{"data":{"groups":[{"buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0.6}]}]}}}' ;;
 models) echo "gemini-4-neon  Gemini 4 Neon" ;;
 *) exit 1 ;;
esac
"#).unwrap();
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .env_remove("PILOT_TEST_REAL_KEYCHAIN")
                .env_remove("AGY_CLI_FORCE_FILE_TOKEN_STORAGE")
                .env("PILOT_TEST_AGY_CHILD", "1")
                .env("HOME", d.path())
                .env("PATH", d.path())
                .args([
                    "--exact",
                    "agy_accounts::tests::isolated_account_lifecycle",
                    "--nocapture",
                ])
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        init(dir.path());
        let call = |action: &str, id: &str, value: &str| {
            agy_accounts(action.into(), id.into(), value.into())
        };
        let cfg = call("add", "", "").await.unwrap();
        assert_eq!(cfg.accounts.len(), 2);
        assert!(!cfg.auto_switch);
        assert!(!serde_json::to_string(&cfg)
            .unwrap()
            .contains("fixture-secret"));
        assert!(!fs::read_to_string(file().unwrap())
            .unwrap()
            .contains("fixture-secret"));
        assert!(call("add", "", "").await.is_err());
        let id = &cfg.accounts[1].id;
        assert_eq!(
            cfg.accounts[1].email, "other@example.org",
            "{}",
            cfg.accounts[1].error
        );
        call("rename", id, "Work").await.unwrap();
        let m = ("antigravity".into(), "gemini-4-neon".into());
        assert!(!enabled(&m));
        assert!(!rotate(NATIVE, 10, &m, &[]).await);
        call("auto", "", "true").await.unwrap();
        assert!(enabled(&m));
        let selected = crate::site_runner::managed_gemini_turn(&m, active_id(), 10, true,
            "任务".into(), || false, |_| {}, |_| std::future::ready(Ok(active_id()))).await.unwrap();
        assert_eq!(&selected, id);
        let others = call("other_usage", "", "").await.unwrap();
        assert_eq!(others.accounts.len(), 1);
        assert_eq!(others.accounts[0].id, NATIVE);
        assert!(!others.accounts[0].windows.is_empty());
        call("select", NATIVE, "").await.unwrap();
        let guard = TURNS.read().await;
        assert!(call("select", id, "").await.is_err());
        assert!(!rotate(NATIVE, 10, &m, &[]).await);
        drop(guard);
        assert!(!rotate(NATIVE, 60, &m, &[]).await);
        assert_eq!(active_id(), NATIVE);
        assert!(rotate(NATIVE, 10, &m, &[]).await);
        assert_eq!(&active_id(), id);
        assert_eq!(label(), "Work");
        let mut bad = cfg.accounts[1].clone();
        bad.email = "wrong@example.org".into();
        assert!(Profile::open(bad, false).unwrap().verify().await.is_err());
        assert!(!rotate(id, 10, &m, &[NATIVE.into()]).await);
        let path = {
            let p = Profile::current(true).unwrap();
            p.verify_bound().await.unwrap();
            let path = data(p.home().unwrap()).join(FILES[0]);
            assert!(path.exists());
            path
        };
        assert!(!path.exists());
        assert!(call("remove", id, "").await.is_err());
        call("select", NATIVE, "").await.unwrap();
        assert_eq!(active_id(), NATIVE);
        let last = call("remove", id, "").await.unwrap();
        assert_eq!(last.accounts.len(), 1);
        assert!(!last.auto_switch);
        assert!(keychain::get_named_secret_fresh(&cfg.accounts[1].secret()).is_err());
    }
}
