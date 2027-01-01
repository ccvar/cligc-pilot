//! VPS 部署：项目自带发布脚本（scp / ssh / rsync 到自己的服务器），由 Pilot 在构建检查通过后执行。
//!
//! 发布脚本通常要人在终端里输 SSH 密码，后台跑不了。做法是：
//! - 用 Pilot 里已有的 SSH 连接（凭据在钥匙串）在服务器上一次性加一把 Pilot 专用的部署公钥；
//!   私钥只进钥匙串，部署时才临时写进一个 0600 的临时目录，跑完即删。
//! - 执行发布脚本时，在 PATH 最前面放 `ssh` / `scp` 包装：强制只用这把密钥、只认已知主机、禁止交互。
//!   ssh 的同名选项「先出现的生效」，所以脚本自己写的 `-o PubkeyAuthentication=no`、`BatchMode=no` 都会被覆盖。
//!   发布脚本本身（备份、健康检查、失败恢复）原样保留。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::conns::Connection;

#[derive(Serialize, Deserialize, Clone)]
struct StoredKey {
    private: String,
    public: String,
}

pub const NO_KEY: &str = "还没有为部署授权：请在站点设置里点「为部署授权」";

fn account(ssh_conn_id: &str) -> String {
    format!("deploy-key:{ssh_conn_id}")
}

fn comment(ssh_conn_id: &str) -> String {
    format!("cligc-pilot-deploy-{}", &ssh_conn_id[..ssh_conn_id.len().min(8)])
}

fn load(ssh_conn_id: &str) -> Option<StoredKey> {
    let raw = crate::keychain::get_named_secret(&account(ssh_conn_id)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// 公钥只允许 `ssh-ed25519 <base64> <注释>` 这种形状：它会被拼进远端的 shell 命令。
pub fn safe_pubkey(p: &str) -> bool {
    let parts: Vec<&str> = p.split_whitespace().collect();
    parts.len() == 3
        && parts[0] == "ssh-ed25519"
        && parts[1].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
        && parts[2].chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// 生成一把 ed25519 部署密钥（本机 ssh-keygen），存进钥匙串。已有就直接返回。
pub fn ensure_key(ssh_conn_id: &str) -> Result<String, String> {
    if let Some(k) = load(ssh_conn_id) {
        return Ok(k.public);
    }
    let t = tempfile::tempdir().map_err(|e| e.to_string())?;
    let path = t.path().join("k");
    let out = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", &comment(ssh_conn_id), "-f"])
        .arg(&path)
        .output()
        .map_err(|e| format!("生成部署密钥失败（需要系统自带的 ssh-keygen）：{e}"))?;
    if !out.status.success() {
        return Err(format!("生成部署密钥失败：{}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let private = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let public = std::fs::read_to_string(path.with_extension("pub")).map_err(|e| e.to_string())?.trim().to_string();
    if !safe_pubkey(&public) {
        return Err("生成的公钥格式不对".into());
    }
    let raw = serde_json::to_string(&StoredKey { private, public: public.clone() }).map_err(|e| e.to_string())?;
    crate::keychain::set_named_secret(&account(ssh_conn_id), &raw)?;
    Ok(public)
}

pub fn has_key(ssh_conn_id: &str) -> bool {
    load(ssh_conn_id).is_some()
}

pub fn public_key(ssh_conn_id: &str) -> Option<String> {
    load(ssh_conn_id).map(|k| k.public)
}

fn add_cmd(pubkey: &str) -> String {
    format!(
        "umask 077; mkdir -p ~/.ssh && touch ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys && \
(grep -qxF '{pubkey}' ~/.ssh/authorized_keys || printf '%s\\n' '{pubkey}' >> ~/.ssh/authorized_keys) && echo PILOT_KEY_OK"
    )
}

fn remove_cmd(comment: &str) -> String {
    format!(
        "umask 077; [ -f ~/.ssh/authorized_keys ] || exit 0; grep -v ' {comment}$' ~/.ssh/authorized_keys > ~/.ssh/authorized_keys.pilot-tmp; \
mv ~/.ssh/authorized_keys.pilot-tmp ~/.ssh/authorized_keys && echo PILOT_KEY_REMOVED"
    )
}

async fn session(sessions: &crate::ssh::SshSessions, conn: &Connection) -> Result<(), String> {
    let auth = crate::ssh::auth_for(conn)?;
    let expect = (!conn.ssh_fingerprint.is_empty()).then(|| conn.ssh_fingerprint.clone());
    sessions.ensure(&conn.id, &conn.ssh_host, conn.ssh_port, &auth, expect).await
}

/// 在服务器上加部署公钥（走 Pilot 里已认证的 SSH 连接），然后用这把密钥实际登录一次确认。
pub async fn install(sessions: &crate::ssh::SshSessions, conn: &Connection) -> Result<String, String> {
    let pubkey = ensure_key(&conn.id)?;
    if !safe_pubkey(&pubkey) {
        return Err("部署公钥格式不对".into());
    }
    session(sessions, conn).await?;
    let out = sessions.exec(&conn.id, &add_cmd(&pubkey), 30, false).await?;
    if !out.stdout.contains("PILOT_KEY_OK") {
        return Err(format!("在服务器上添加部署密钥失败：{}", out.stderr.trim()));
    }
    verify(conn).await?;
    Ok(pubkey)
}

/// 撤销：从服务器的 authorized_keys 删掉这把公钥，再删掉钥匙串里的私钥。
pub async fn revoke(sessions: &crate::ssh::SshSessions, conn: &Connection) -> Result<(), String> {
    session(sessions, conn).await?;
    let out = sessions.exec(&conn.id, &remove_cmd(&comment(&conn.id)), 30, false).await?;
    if !out.stdout.contains("PILOT_KEY_REMOVED") {
        return Err(format!("从服务器删除部署密钥失败：{}", out.stderr.trim()));
    }
    let _ = crate::keychain::delete_named_secret(&account(&conn.id));
    Ok(())
}

/// 部署时用的临时目录：私钥（0600）+ `ssh` / `scp` 包装。Drop 即删。
pub struct DeployShim {
    dir: tempfile::TempDir,
}

impl DeployShim {
    pub fn bin_dir(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    /// 这次发布自始至终没登录上服务器：返回原因。登录成功过（哪怕后来断了）就是 None，那时服务器上可能已经动过。
    pub fn never_connected(&self) -> Option<&'static str> {
        let st = self.dir.path().join("state");
        if st.join("connected").exists() {
            return None;
        }
        std::fs::read_to_string(st.join("offline")).ok().map(|l| offline_reason(&l))
    }
}

/// 没登录上就断了的报错（ssh 自己写的，行首匹配）：服务器忙、网络不通。密钥不对、主机指纹不对这类再试也没用的不在里面；
/// 复用连接的「Control socket connect(...): Connection refused」也不算，后面会直接连。
const NOT_CONNECTED: &str = "^(kex_exchange_identification|banner exchange|Connection (closed|reset) by |Connection timed out during banner exchange|ssh_exchange_identification|ssh: (connect to host|Could not resolve hostname))";

/// 隔多少秒重连（环境变量，只在跑发布脚本时给；别处用包装不重试）
const RETRY_ENV: &str = "PILOT_SSH_RETRY";

/// `ssh` 包装。`state` 是记登录情况的目录：
/// 登录前就断开的，隔一会儿重连这一次，不用重跑整个发布脚本。登录成功时 ssh 会执行 LocalCommand 留下标记，
/// 有标记就绝不重连——远程命令可能已经跑了，标准输入也可能已经读走。都连不上就把原因写进 `offline`。
fn ssh_wrapper(real: &str, key: &Path, state: &Path) -> String {
    let (opts, st) = (key_opts(key), state.display());
    format!(
        r#"#!/bin/sh
{WRAPPER_NOTE}
[ "$1" = "-G" ] && exec {real} "$@"
[ -n "${RETRY_ENV}" ] || exec {real} {opts} "$@"
log='{st}'/$$.log up='{st}'/$$.up
for wait in ${RETRY_ENV} end; do
  : > "$log"
  {real} -E "$log" -o PermitLocalCommand=yes -o "LocalCommand=touch '$up' '{st}/connected'" {opts} "$@"
  rc=$?
  cat "$log" >&2
  why=$(grep -E '{NOT_CONNECTED}' "$log" | tail -n 1)
  [ "$rc" -eq 255 ] && [ ! -e "$up" ] && [ -n "$why" ] || exit "$rc"
  if [ "$wait" = end ]; then
    printf '%s\n' "$why" > '{st}/offline'
    exit "$rc"
  fi
  echo "服务器暂时连不上，$wait 秒后再连一次" >&2
  sleep "$wait"
done
"#
    )
}

/// `scp` 包装：底下的连接交给上面的 `ssh`，同样会重连。
fn scp_wrapper(real: &str, key: &Path, ssh: &Path) -> String {
    format!("#!/bin/sh\n{WRAPPER_NOTE}\nexec {real} -S '{}' {} \"$@\"\n", ssh.display(), key_opts(key))
}

const WRAPPER_NOTE: &str = "# Cligc Pilot：只用部署密钥、只认已知主机、不交互。\n# ssh -G 只打印配置、不连接：原样交给 ssh，不然发布脚本自带的测试读到的是这里加的选项。";

fn key_opts(key: &Path) -> String {
    format!(
        "-i '{}' -o IdentitiesOnly=yes -o PubkeyAuthentication=yes -o PreferredAuthentications=publickey -o PasswordAuthentication=no -o KbdInteractiveAuthentication=no -o BatchMode=yes -o StrictHostKeyChecking=yes",
        key.display()
    )
}

/// ssh 的报错翻成一句话
fn offline_reason(line: &str) -> &'static str {
    let low = line.to_ascii_lowercase();
    if low.contains("resolve hostname") {
        "服务器地址解析不了"
    } else if low.contains("refused") {
        "SSH 端口拒绝连接"
    } else if low.contains("timed out") || low.contains("unreachable") || low.contains("no route") {
        "连接超时或网络不通"
    } else {
        "还没登录就被服务器断开，多半是同时登录它的连接太多"
    }
}

#[cfg(unix)]
fn chmod(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode));
}

pub fn shim(ssh_conn_id: &str) -> Result<DeployShim, String> {
    let k = load(ssh_conn_id).ok_or(NO_KEY)?;
    let dir = tempfile::Builder::new().prefix("pilot-deploy-").tempdir().map_err(|e| e.to_string())?;
    let key = dir.path().join("id_ed25519");
    std::fs::write(&key, &k.private).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    chmod(&key, 0o600);
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).map_err(|e| e.to_string())?;
    for (name, real) in [("ssh", crate::brains::resolve_bin("ssh")), ("scp", crate::brains::resolve_bin("scp"))] {
        let real = if Path::new(&real).is_file() { real } else { format!("/usr/bin/{name}") };
        let p = bin.join(name);
        std::fs::write(&p, if name == "ssh" { ssh_wrapper(&real, &key, &state) } else { scp_wrapper(&real, &key, &bin.join("ssh")) }).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        chmod(&p, 0o700);
    }
    Ok(DeployShim { dir })
}

/// 用部署密钥实际登录一次（不经过包装，直接调系统 ssh）。
pub async fn verify(conn: &Connection) -> Result<(), String> {
    let s = shim(&conn.id)?;
    let target = format!("{}@{}", conn.ssh_user, conn.ssh_host);
    let out = tokio::process::Command::new(s.bin_dir().join("ssh"))
        .args(["-p", &conn.ssh_port.to_string(), &target, "echo PILOT_DEPLOY_OK"])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| format!("启动 ssh 失败：{e}"))?;
    if String::from_utf8_lossy(&out.stdout).contains("PILOT_DEPLOY_OK") {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if err.contains("Host key verification failed") || err.contains("No ED25519 host key") || err.contains("known") {
        format!("本机的 known_hosts 里没有 {} 的主机密钥：先在终端里用 ssh 连一次这台服务器并确认指纹", conn.ssh_host)
    } else {
        format!("用部署密钥登录失败：{err}")
    })
}

/// 为发布脚本准备的环境：PATH 最前面是包装目录；连不上服务器时隔 30 秒、60 秒各重连一次。
pub fn deploy_env(s: &DeployShim) -> Vec<(String, String)> {
    let path = std::env::var("PATH").unwrap_or_default();
    vec![("PATH".into(), format!("{}:{path}", s.bin_dir().display())), (RETRY_ENV.into(), "30 60".into())]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_ed25519_keys_reach_the_remote_shell() {
        assert!(safe_pubkey("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEx+/= cligc-pilot-deploy-0102b4ab"));
        assert!(!safe_pubkey("ssh-ed25519 AAAA cligc' ; rm -rf ~ #"));
        assert!(!safe_pubkey("ssh-rsa AAAA x"));
        assert!(!safe_pubkey("ssh-ed25519 AAAA"));
    }

    #[test]
    fn remote_commands_only_touch_the_pilot_key() {
        let c = add_cmd("ssh-ed25519 AAAA cligc-pilot-deploy-1");
        assert!(c.contains("grep -qxF 'ssh-ed25519 AAAA cligc-pilot-deploy-1'"));
        let r = remove_cmd("cligc-pilot-deploy-1");
        assert!(r.contains("grep -v ' cligc-pilot-deploy-1$'"));
    }

    #[test]
    fn wrapper_forces_key_auth_before_script_options() {
        let w = ssh_wrapper("/usr/bin/ssh", Path::new("/tmp/k"), Path::new("/tmp/st"));
        let i_key = w.find("-i '/tmp/k'").unwrap();
        let args = w.rfind("\"$@\"").unwrap();
        assert!(i_key < args);
        assert!(w.contains("PubkeyAuthentication=yes"));
        assert!(w.contains("BatchMode=yes"));
        assert!(w.contains("StrictHostKeyChecking=yes"));
    }

    #[cfg(unix)]
    #[test]
    fn wrapper_leaves_option_printing_alone_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("pilot-shim-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (real, ssh) = (dir.join("real"), dir.join("ssh"));
        std::fs::write(&real, "#!/bin/sh\nprintf '%s ' \"$@\"\n").unwrap();
        std::fs::write(&ssh, ssh_wrapper(real.to_str().unwrap(), Path::new("/tmp/k"), &dir)).unwrap();
        chmod(&real, 0o700);
        chmod(&ssh, 0o700);
        let run = |args: &[&str]| String::from_utf8(std::process::Command::new(&ssh).args(args).output().unwrap().stdout).unwrap();
        assert_eq!(run(&["-G", "-F", "/dev/null", "root@x"]), "-G -F /dev/null root@x ");
        // 连接时都带上部署密钥，远程命令里碰巧有 -G 也一样
        assert!(run(&["root@x"]).contains("-i /tmp/k"));
        assert!(run(&["root@x", "tool", "-G"]).contains("StrictHostKeyChecking=yes"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 假 ssh：前 `fails` 次按 `how` 失败，之后执行 LocalCommand（登录成功）、把标准输入原样打出来
    #[cfg(unix)]
    fn run_fake(fails: u32, how: &str) -> (i32, String, u32, Option<&'static str>) {
        use std::io::Write as _;
        let d = tempfile::tempdir().unwrap();
        let (real, bin, st) = (d.path().join("real"), d.path().join("bin"), d.path().join("state"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&st).unwrap();
        std::fs::write(&real, format!(
            "#!/bin/sh\necho x >> '{0}/n'\nlog=$2\nlc=${{6#LocalCommand=}}\nif [ $(wc -l < '{0}/n') -le {fails} ]; then {how}; fi\nsh -c \"$lc\"\ncat\n",
            d.path().display()
        )).unwrap();
        let ssh = bin.join("ssh");
        std::fs::write(&ssh, ssh_wrapper(real.to_str().unwrap(), Path::new("/tmp/k"), &st)).unwrap();
        chmod(&real, 0o700);
        chmod(&ssh, 0o700);
        let mut c = std::process::Command::new(&ssh).args(["root@x", "sh -s"]).env(RETRY_ENV, "0 0")
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn().unwrap();
        let _ = c.stdin.take().unwrap().write_all(b"release script");
        let o = c.wait_with_output().unwrap();
        let n = std::fs::read_to_string(d.path().join("n")).unwrap().lines().count() as u32;
        (o.status.code().unwrap(), String::from_utf8(o.stdout).unwrap(), n, DeployShim { dir: d }.never_connected())
    }

    #[cfg(unix)]
    #[test]
    fn a_connection_dropped_before_login_is_dialed_again() {
        let drop = "echo 'Connection closed by 1.2.3.4 port 22' > \"$log\"; exit 255";
        assert_eq!(run_fake(2, drop), (0, "release script".into(), 3, None), "第三次连上，标准输入还在");
        let (rc, _, n, why) = run_fake(9, drop);
        assert_eq!((rc, n), (255, 3));
        assert!(why.unwrap().contains("连接太多"));
        // 再试也没用的：密钥不对；复用的连接没了
        for e in ["root@1.2.3.4: Permission denied (publickey).", "Control socket connect(/tmp/s): Connection refused", "Host key verification failed."] {
            let (rc, _, n, why) = run_fake(9, &format!("echo '{e}' > \"$log\"; exit 255"));
            assert_eq!((rc, n, why), (255, 1, None), "{e}");
        }
        // 登录成功之后才断的：远程可能已经动了，绝不重来
        let (rc, _, n, why) = run_fake(9, "sh -c \"$lc\"; echo 'Connection closed by 1.2.3.4 port 22' > \"$log\"; exit 255");
        assert_eq!((rc, n, why), (255, 1, None));
    }
}
