//! 站点构建与上线：由 Pilot 自己执行（模型拿不到 Cloudflare Token）。
//! 流程：准备代码 → 安装依赖 → 构建 → 检查（任何一条失败都不上传）→ 上传（wrangler）→ IndexNow。
//! GitHub 来源和本地托管发布用独立工作树；手动「构建并上线」仍能发布本地文件夹当前内容。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::conns::{ConnStore, Connection};
use crate::site_jobs::Job;
use crate::sites::Site;

/// 构建 / 检查 / 上传这些步骤多久没有任何输出就算卡住（总时长另有上限，见 site_jobs::Job::exec）
const STEP_TIMEOUT: Duration = Duration::from_secs(20 * 60);

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct DeployRecord {
    pub id: String,
    pub ts: u64,
    pub ok: bool,
    /// manual | ops | rollback
    #[serde(default)]
    pub trigger: String,
    pub commit: String,
    pub message: String,
    pub url: String,
    /// 本次构建产物里内容有变化的网址数（据此提交 IndexNow）。
    pub changed: usize,
    #[serde(default)]
    pub indexnow: String,
    pub error: String,
    pub duration: u64,
    #[serde(default)]
    pub dirty: bool,
    /// 本地站点按指定提交在独立工作树里构建。
    #[serde(default)]
    pub isolated: bool,
    /// 线上验收的结果；attention＝不回滚、但要核对的问题。
    #[serde(default)]
    pub checks: Vec<crate::site_verify::Check>,
    #[serde(default)]
    pub attention: Vec<String>,
}

pub const DEPLOY_STEPS: &[(&str, &str)] = &[
    ("prepare", "准备代码"),
    ("install", "安装依赖"),
    ("build", "构建"),
    ("check", "检查"),
    ("upload", "上传"),
    ("verify", "线上验收"),
    ("indexnow", "提交 IndexNow"),
];

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn history_path(site_dir: &Path) -> PathBuf {
    site_dir.join("deploys.json")
}

pub fn load_history(site_dir: &Path) -> Vec<DeployRecord> {
    std::fs::read(history_path(site_dir))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub(crate) fn push_history(site_dir: &Path, rec: &DeployRecord) {
    let mut all = load_history(site_dir);
    all.insert(0, rec.clone());
    all.truncate(100);
    let _ = crate::sites::write_json(&history_path(site_dir), &all, true);
}

/// 改部署记录里的 IndexNow 状态（`f` 返回新状态，None＝不改）。
pub(crate) fn map_indexnow(site_dir: &Path, f: impl Fn(&str) -> Option<String>) {
    let mut all = load_history(site_dir);
    let mut changed = false;
    for r in &mut all {
        if let Some(v) = f(&r.indexnow) {
            r.indexnow = v;
            changed = true;
        }
    }
    if changed {
        let _ = crate::sites::write_json(&history_path(site_dir), &all, true);
    }
}

// ---------------------------------------------------------------------------
// 产物清单：按 HTML 文件内容哈希比对，得到「这次上线改了哪些网址」。
// ---------------------------------------------------------------------------

pub type Manifest = BTreeMap<String, String>;

fn walk_html(root: &Path, dir: &Path, out: &mut Manifest, depth: u8) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if p.is_dir() {
            if depth < 12 && !name.starts_with('.') && name != "node_modules" {
                walk_html(root, &p, out, depth + 1);
            }
        } else if name.ends_with(".html") {
            if let (Ok(rel), Ok(bytes)) = (p.strip_prefix(root), std::fs::read(&p)) {
                let rel = rel.to_string_lossy().replace('\\', "/");
                out.insert(rel, format!("{:x}", Sha256::digest(&bytes)));
            }
        }
    }
}

pub fn build_manifest(out_dir: &Path) -> Manifest {
    let mut m = Manifest::new();
    walk_html(out_dir, out_dir, &mut m, 0);
    m
}

/// HTML 文件路径 → 线上网址（Cloudflare Pages 的规则：`a/index.html`→`/a/`，`a.html`→`/a`）。
/// 404 页与 Pages 的特殊文件不算。
pub fn html_to_path(rel: &str) -> Option<String> {
    if rel == "404.html" || rel.ends_with("/404.html") {
        return None;
    }
    if rel == "index.html" {
        return Some("/".into());
    }
    if let Some(dir) = rel.strip_suffix("/index.html") {
        return Some(format!("/{dir}/"));
    }
    rel.strip_suffix(".html").map(|p| format!("/{p}"))
}

/// 新旧清单比对：新增或内容变化的页面网址（旧清单为空＝首次上线，全部算变化）。
pub fn changed_urls(old: &Manifest, new: &Manifest, domain: &str) -> Vec<String> {
    let mut out: Vec<String> = new
        .iter()
        .filter(|(k, v)| old.get(*k) != Some(*v))
        .filter_map(|(k, _)| html_to_path(k))
        .map(|p| format!("https://{domain}{p}"))
        .collect();
    out.sort();
    out
}

fn manifest_path(site_dir: &Path) -> PathBuf {
    site_dir.join("manifest.json")
}

pub fn load_manifest(site_dir: &Path) -> Manifest {
    std::fs::read(manifest_path(site_dir))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub(crate) fn save_manifest(site_dir: &Path, m: &Manifest) {
    let _ = crate::sites::write_json(&manifest_path(site_dir), m, false);
}

// ---------------------------------------------------------------------------

/// 找 wrangler：项目自带的优先（版本与项目一致），其次全局，最后 npx。
fn wrangler_cmd(dir: &Path) -> Result<(String, Vec<String>), String> {
    let local = dir.join("node_modules").join(".bin").join(if cfg!(windows) { "wrangler.cmd" } else { "wrangler" });
    if local.is_file() {
        return Ok((local.to_string_lossy().into_owned(), vec![]));
    }
    let global = crate::brains::resolve_bin("wrangler");
    if Path::new(&global).is_file() {
        return Ok((global, vec![]));
    }
    let npx = crate::brains::resolve_bin("npx");
    if Path::new(&npx).is_file() {
        return Ok((npx, vec!["--yes".into(), "wrangler@4".into()]));
    }
    Err("没有找到 wrangler，也没有 Node.js。请先安装 Node.js（nodejs.org），再执行 npm i -g wrangler。".into())
}

/// 从 wrangler 输出里找部署地址。
pub fn find_pages_url(log: &str) -> String {
    for word in log.split_whitespace().rev() {
        let w = word.trim_matches(|c: char| !c.is_ascii_graphic() || matches!(c, '(' | ')' | ',' | '"' | '\''));
        if w.starts_with("https://") && w.contains(".pages.dev") {
            return w.to_string();
        }
    }
    String::new()
}

/// Workers 的部署输出里找地址：优先 workers.dev，其次站点自己的域名。
pub fn find_deploy_url(log: &str, domain: &str) -> String {
    for word in log.split_whitespace() {
        let w = word.trim_matches(|c: char| !c.is_ascii_graphic() || matches!(c, '(' | ')' | ',' | '"' | '\''));
        if w.starts_with("https://") && w.contains(".workers.dev") {
            return w.to_string();
        }
    }
    if domain.is_empty() { String::new() } else { format!("https://{domain}") }
}

/// 依赖要不要装：没有 node_modules，或锁文件变了（Pilot 自己的部署目录才比对锁文件）。
fn needs_install(dir: &Path, stamp: Option<&Path>) -> bool {
    if !dir.join("package.json").exists() {
        return false;
    }
    if !dir.join("node_modules").exists() {
        return true;
    }
    // 链到站点文件夹的依赖：锁文件一样才会链过来（变了会先拆掉），不能在这装——npm ci 会动到站点文件夹里的依赖
    if crate::site_git::deps_linked(dir) {
        return false;
    }
    let Some(stamp) = stamp else { return false };
    let lock = ["package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lock"]
        .iter()
        .find_map(|f| std::fs::read(dir.join(f)).ok());
    let Some(lock) = lock else { return false };
    let hash = format!("{:x}", Sha256::digest(&lock));
    std::fs::read_to_string(stamp).ok().as_deref() != Some(hash.as_str())
}

/// 按锁文件完整装过一遍还是没有的包，一行一个：站点本来就这样，下次不再为它重装
const KNOWN_MISSING: &str = ".pilot-known-missing";

/// node_modules 在、但 package.json 里点名的包缺了哪些（往上几层的 node_modules 里有也算）。
/// cexask：AI 断网跑 pnpm install 装到一半，只留下 .pnpm，看着「装过了」，构建就报找不到 astro。
fn missing_deps(dir: &Path, install: &str) -> Vec<String> {
    let nm = dir.join("node_modules");
    if !nm.exists() {
        return Vec::new();
    }
    let known = std::fs::read_to_string(nm.join(KNOWN_MISSING)).unwrap_or_default();
    let Some(pkg) = std::fs::read(dir.join("package.json")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else { return Vec::new() };
    let prod = ["--prod", "--omit=dev", "--omit dev"].iter().any(|f| install.contains(f));
    let groups: &[&str] = if prod { &["dependencies"] } else { &["dependencies", "devDependencies"] };
    let optional = |n: &str| pkg["optionalDependencies"].get(n).is_some();
    let names = groups.iter().filter_map(|k| pkg[*k].as_object()).flat_map(|o| o.keys());
    names.filter(|n| !optional(n) && !known.lines().any(|k| k == n.as_str()) && !dir.ancestors().take(4).any(|a| a.join("node_modules").join(n.as_str()).exists())).cloned().collect()
}

fn write_install_stamp(dir: &Path, stamp: &Path) {
    if let Some(lock) = ["package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lock"]
        .iter()
        .find_map(|f| std::fs::read(dir.join(f)).ok())
    {
        let _ = std::fs::write(stamp, format!("{:x}", Sha256::digest(&lock)));
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    real(a) == real(b)
}

/// 构建要用的环境：站点构建变量（钥匙串）。
const PROXY_VARS: [&str; 6] = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"];

fn has_proxy_env() -> bool {
    PROXY_VARS.iter().any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()))
}

fn without_proxy(env: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = env.iter().filter(|(k, _)| !PROXY_VARS.contains(&k.as_str())).cloned().collect();
    out.extend(PROXY_VARS.iter().map(|k| (k.to_string(), crate::site_jobs::UNSET_ENV.to_string())));
    out
}

pub fn build_env(site: &Site, code: &Path, job: &Job) -> Vec<(String, String)> {
    // 填过的配置变量 + 能自动给的（SITE_URL＝https://<站点域名>）
    let env = crate::site_config::effective_values(site, code);
    for (_, v) in &env {
        job.add_secret(v);
    }
    env
}

/// 本机安装 / 构建 / 检查用的环境：配置变量里指向服务器上文件的路径（VPS 站点的 DB_PATH=/opt/xxx/data/xxx.db 这类）不传，
/// 本机没有那个目录，程序会打不开（比如 SQLite 报 unable to open database file），让它用代码里的默认值。
/// 只认名字像路径的变量（带 PATH / DIR / FILE / DB / DATA / ROOT / STORAGE / FOLDER），免得把 /api/v1 这类网址前缀也去掉。
/// 发布命令和同步到服务器的配置照旧用完整的值。
fn local_env(site: &Site, code: &Path, job: &Job) -> Vec<(String, String)> {
    let (keep, dropped) = drop_server_paths(build_env(site, code, job), |p| p.is_dir());
    if !dropped.is_empty() {
        job.line(&format!("{} 是服务器上的路径，本机构建和检查不用它（用代码里的默认值）", dropped.join("、")));
    }
    keep
}

fn drop_server_paths(env: Vec<(String, String)>, dir_exists: impl Fn(&Path) -> bool) -> (Vec<(String, String)>, Vec<String>) {
    const WORDS: [&str; 8] = ["PATH", "DIR", "FILE", "DB", "DATA", "ROOT", "STORAGE", "FOLDER"];
    let mut dropped = Vec::new();
    let keep = env
        .into_iter()
        .filter(|(k, v)| {
            let u = k.to_ascii_uppercase();
            let p = Path::new(v.trim());
            let server = WORDS.iter().any(|w| u.contains(w)) && p.is_absolute() && p.parent().is_some_and(|d| !dir_exists(d));
            if server {
                dropped.push(k.clone());
            }
            !server
        })
        .collect();
    (keep, dropped)
}

/// GitHub 来源：保证主检出存在并取最新，再把部署工作树切到 `origin/<分支>`。返回构建目录。
pub async fn prepare_github(site: &Site, gh: &Connection, site_dir: &Path, job: &Job) -> Result<PathBuf, String> {
    let token = crate::keychain::get_key(&gh.id)?;
    job.add_secret(&token);
    let main = crate::github::repo_dir(&gh.skill_dir, &site.repo)?;
    crate::github::ensure_checkout(&gh.skill_dir, &main.to_string_lossy(), &token, &gh.login, &gh.account_id).await?;
    let branch = if site.deploy.branch.is_empty() { site.default_branch.as_str() } else { site.deploy.branch.as_str() };
    job.line(&format!("拉取 {}@{branch}", site.repo));
    crate::site_git::git_ok(&main, &["fetch", "--quiet", "origin", branch], &token).await?;
    let dir = crate::sites::build_root(site_dir).join("deploy");
    crate::site_git::worktree_at(&main, &dir, &format!("origin/{branch}"), None).await?;
    crate::site_git::share_node_modules(&main, &dir);
    Ok(dir)
}

pub(crate) fn isolated_deploy_dir(site_dir: &Path) -> PathBuf {
    crate::sites::build_root(site_dir).join("deploy-local")
}

/// 按提交检出到独立目录，再从站点文件夹带上 git 不管的本地东西：依赖（node_modules）和采集的数据、本地配置这类被忽略的文件。
/// 不隔离时构建一直在站点文件夹里跑，这些都在；只检出提交的话 dzpto 缺 postcss（依赖没装）、excxh 缺 data/snapshot.json，每次都构建失败。
/// `out`：构建产物目录（相对仓库根），不带旧的，免得构建没产出也被当成产物。返回带进来的文件。
async fn prepare_local_commit(repo: &Path, dir: &Path, commit: &str, out: &[PathBuf]) -> Result<Vec<String>, String> {
    // 只接受已解析的提交，避免空提交或其他 ref 让发布静默换成主分支最新版本。
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("没有可构建的明确提交".into());
    }
    crate::site_git::worktree_at(repo, dir, commit, None).await?;
    crate::site_git::clean_ignored(dir).await;
    crate::site_git::unshare_node_modules_if_changed(dir);
    crate::site_git::share_node_modules(repo, dir);
    Ok(crate::site_git::seed_ignored(repo, dir, out).await)
}

async fn prepare_deploy_code(
    site: &Site, conns: &ConnStore, site_dir: &Path, job: &Job, commit: Option<&str>,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    let gh = conns.get(&site.gh_conn_id).ok();
    if site.source == "local" {
        let main = crate::site_git::code_dir(site, None)?;
        if let Some(commit) = commit {
            let dir = isolated_deploy_dir(site_dir);
            job.line(&format!("在独立工作目录构建提交 {}", commit.chars().take(7).collect::<String>()));
            let app = site.app_dir(Path::new(""));
            let out: PathBuf = app.join(&site.build.out_dir).components().filter(|c| !matches!(c, std::path::Component::CurDir)).collect();
            let out: Vec<PathBuf> = Some(out).filter(|p| !p.as_os_str().is_empty()).into_iter().collect();
            let seeded = prepare_local_commit(&main, &dir, commit, &out).await?;
            if !seeded.is_empty() {
                job.line(&format!("从站点文件夹带上 git 不管的本地文件（数据、配置、缓存）：{}", seeded.iter().take(12).cloned().collect::<Vec<_>>().join("、")));
            }
            return Ok((dir, Some(site_dir.join("install-local.stamp"))));
        }
        return Ok((main, None));
    }
    if site.source == "github" && site.deploy.mode != "vps" {
        let gh = gh.ok_or("站点的 GitHub 连接不存在")?;
        let dir = prepare_github(site, &gh, site_dir, job).await?;
        return Ok((dir, Some(site_dir.join("install.stamp"))));
    }
    Ok((crate::site_git::code_dir(site, gh.as_ref())?, None))
}

pub struct BuildOutcome {
    pub dir: PathBuf,
    pub out: PathBuf,
}

/// 安装 → 构建 → 检查。`stamp` 为 Pilot 自有目录的锁文件指纹位置（本地来源传 None：不替用户重装依赖）。
pub async fn build_and_check(site: &Site, code: &Path, stamp: Option<&Path>, job: &Job) -> Result<BuildOutcome, String> {
    // 站点在子目录里时，安装 / 构建 / 检查 / 上传都在子目录执行
    let app = site.app_dir(code);
    let dir = app.as_path();
    let env = local_env(site, code, job);
    // 依赖残缺：清掉，能从站点文件夹带就带，不能就在下面重装。站点文件夹里你自己装的那份不动
    let own = site.source != "local" || !same_dir(Path::new(&site.local_dir), code);
    let reinstall = if site.build.install.trim().is_empty() { crate::sites::install_cmd(dir) } else { site.build.install.clone() };
    // 不知道怎么装的不清：清了就补不回来
    let missing = if own && !reinstall.trim().is_empty() { missing_deps(dir, &reinstall) } else { Vec::new() };
    if !missing.is_empty() {
        job.line(&format!("依赖没装完整，缺 {}{}：清掉重新装", missing.iter().take(3).cloned().collect::<Vec<_>>().join("、"), if missing.len() > 3 { format!(" 等 {} 个包", missing.len()) } else { String::new() }));
        crate::site_git::drop_deps(&dir.join("node_modules"));
        if site.source == "local" && !site.local_dir.is_empty() {
            crate::site_git::share_node_modules(Path::new(&site.local_dir), code);
            // 站点文件夹里那份也不全：带过来没用，照样自己装
            if !missing_deps(dir, &reinstall).is_empty() {
                crate::site_git::drop_deps(&dir.join("node_modules"));
            }
        }
    }
    // 安装。没配安装命令的本地站（依赖是你自己装在站点文件夹里的）在 Pilot 自己的构建目录里构建、又带不上那份依赖（锁文件变了）时，按锁文件装一份
    let install = match site.build.install.trim() {
        "" if (stamp.is_some() || !missing.is_empty()) && !dir.join("node_modules").exists() => reinstall.clone(),
        "" => String::new(),
        c => c.to_string(),
    };
    if !install.is_empty() && needs_install(dir, stamp) {
        job.step("install", "running", &install);
        job.shell(&install, dir, &env, STEP_TIMEOUT).await.map_err(|e| {
            job.step("install", "failed", "");
            format!("安装依赖失败：{e}")
        })?;
        if let Some(s) = stamp {
            write_install_stamp(dir, s);
        }
        let still = if own { missing_deps(dir, &install) } else { Vec::new() };
        if !still.is_empty() {
            let _ = std::fs::write(dir.join("node_modules").join(KNOWN_MISSING), still.join("\n"));
        }
        job.step("install", "ok", "");
    } else {
        job.step("install", "skipped", "依赖已就绪");
    }
    // 构建
    if site.build.build.trim().is_empty() {
        job.step("build", "skipped", "纯静态站，不需要构建");
    } else {
        job.step("build", "running", &site.build.build);
        let mut r = job.shell(&site.build.build, dir, &env, STEP_TIMEOUT).await;
        // 本机设了 HTTP(S)_PROXY 时，wrangler 会把本地预渲染的请求也走代理（不看 NO_PROXY），
        // 构建报「fetch failed / other side closed」。去掉代理变量再试一次。
        if r.is_err() && !job.canceled() && has_proxy_env() {
            job.line("构建失败，本机设了代理环境变量（有的构建工具连本地请求也走代理），去掉代理再试一次");
            r = job.shell(&site.build.build, dir, &without_proxy(&env), STEP_TIMEOUT).await;
        }
        r.map_err(|e| {
            job.step("build", "failed", "");
            format!("构建失败：{e}")
        })?;
        job.step("build", "ok", "");
    }
    let out = dir.join(&site.build.out_dir);
    if !out.is_dir() {
        return Err(format!("构建产物目录 {} 不存在，请在站点设置里核对", site.build.out_dir));
    }
    // 检查
    if site.build.checks.is_empty() {
        job.step("check", "skipped", "没有配置检查命令");
    } else {
        for (i, c) in site.build.checks.iter().enumerate() {
            // 早先接入时把连服务器的 make 目标也当成了检查（如 publish-production.sh check）：跳过，不然每次都因为登不上服务器失败
            if let Some(line) = c.trim().strip_prefix("make ").filter(|t| !t.contains(' ')).and_then(|t| crate::sites::make_target_hits_server(dir, t.trim())) {
                job.line(&format!("跳过检查 {c}：它会连服务器（{line}），不是代码检查，可以在站点设置里去掉"));
                continue;
            }
            job.step("check", "running", &format!("{}/{} {c}", i + 1, site.build.checks.len()));
            job.shell(c, dir, &env, STEP_TIMEOUT).await.map_err(|e| {
                job.step("check", "failed", c);
                format!("检查没通过（{c}），已停止上线：{e}")
            })?;
        }
        job.step("check", "ok", "");
    }
    Ok(BuildOutcome { dir: dir.to_path_buf(), out })
}

/// Pages 项目不存在就建一个直接上传型的（非交互环境里 wrangler 不会替你建）。
pub async fn ensure_pages_project(token: &str, account_id: &str, project: &str, branch: &str, job: &Job) -> Result<(), String> {
    if crate::cf::get_pages_project(token, account_id, project).await?.is_none() {
        job.line(&format!("Pages 项目 {project} 不存在，正在创建"));
        crate::cf::create_pages_project(token, account_id, project, branch).await?;
    }
    Ok(())
}

/// wrangler deploy 失败，但只是因为令牌没有路由权限：脚本已经上传（「Uploaded xxx」），失败的只是重新设置路由。
fn routes_only_failure(log: &str) -> bool {
    let uploaded = log.lines().any(|l| l.trim_start().starts_with("Uploaded "));
    let routes = log.contains("was only partially updated") && log.contains("/routes) failed");
    let other = log.lines().any(|l| l.contains("[ERROR]") && !l.contains("Trigger configuration"));
    uploaded && routes && !other
}

#[cfg(test)]
mod routes_failure_tests {
    #[test]
    fn the_dry_run_sandbox_blocks_ports_that_were_already_listening() {
        let ns = "Active Internet connections (including servers)\nProto Recv-Q Send-Q  Local Address          Foreign Address        (state)\ntcp4       0      0  127.0.0.1.7897         *.*                    LISTEN\ntcp46      0      0  *.8080                 *.*                    LISTEN\ntcp6       0      0  ::1.631                *.*                    LISTEN\ntcp4       0      0  192.168.1.5.50000      1.2.3.4.443            ESTABLISHED\n";
        assert_eq!(super::listening_ports(ns).into_iter().collect::<Vec<_>>(), vec![631, 7897, 8080]);
        #[cfg(target_os = "macos")]
        {
            let p = super::preflight_sandbox();
            assert!(p.contains("(allow network-outbound (remote ip \"localhost:*\"))"));
            // 真跑一次：本机临时起的服务连得上，外网连不上
            if std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
                let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let port = l.local_addr().unwrap().port();
                let p = p.replace(&format!("(deny network-outbound (remote ip \"localhost:{port}\"))"), "");
                let ok = |target: &str| std::process::Command::new("/usr/bin/sandbox-exec").args(["-p", &p, "/usr/bin/nc", "-z", "-G", "3", target.split(':').next().unwrap(), target.split(':').nth(1).unwrap()]).status().is_ok_and(|s| s.success());
                assert!(ok(&format!("127.0.0.1:{port}")), "测试自己起的本机服务要连得上");
                assert!(!ok("1.1.1.1:443"), "外网不许连");
            }
        }
    }

    #[test]
    fn preflight_failures_in_two_checkouts_ignore_the_checkout_dir() {
        use std::path::Path;
        let (a, b) = (Path::new("/x/sites/s/build/work/8783aa4e-efb2"), Path::new("/x/sites/s/build/work/8783aa4e-efb2-base"));
        let msg = |d: &Path| format!("退出码 1\nMissing {}/deploy/publish.env\nCopy deploy/publish.env.example to deploy/publish.env and fill in the SSH fields.", d.display());
        assert!(super::same_failure_in(&msg(a), a, &msg(b), b));
        assert!(!super::same_failure(&msg(a), &msg(b)), "不换目录就比不上（iepto 被误判成改动引起的）");
        assert!(!super::same_failure_in(&msg(a), a, "退出码 1\ni18n: 6 problem(s)", b));
    }

    #[tokio::test]
    async fn isolated_vps_scripts_can_read_local_publish_config_and_it_is_removed_afterward() {
        let main = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let m = main.path();
        std::fs::create_dir_all(m.join("scripts")).unwrap();
        std::fs::create_dir_all(m.join("deploy")).unwrap();
        std::fs::write(m.join("scripts/publish.sh"), "root_dir=$(pwd)\nconfig_file=${CFG:-$root_dir/deploy/publish.env}\n. \"$config_file\"\ntest \"$IEPTO_SSH_TARGET\" = deploy@example\n").unwrap();
        std::fs::write(m.join("deploy/publish.env"), "IEPTO_SSH_TARGET=deploy@example\n").unwrap();
        std::fs::write(m.join("deploy/tracked.env"), "x").unwrap();
        std::fs::write(m.join(".gitignore"), "deploy/publish.env\n").unwrap();
        for a in [&["init", "-q"][..], &["add", "-A"], &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]] {
            crate::site_git::git(m, a, "").await.unwrap();
        }
        std::fs::create_dir_all(wt.path().join("scripts")).unwrap();
        std::fs::copy(m.join("scripts/publish.sh"), wt.path().join("scripts/publish.sh")).unwrap();
        let site: crate::sites::Site = serde_json::from_value(serde_json::json!({"id": "s", "name": "s", "source": "local", "created_at": 0, "updated_at": 0, "local_dir": m.to_string_lossy(), "deploy": {"mode": "vps", "command": "scripts/publish.sh publish"}})).unwrap();
        let lent = super::lend_local_config(&site, wt.path()).await;
        assert_eq!(lent, vec!["deploy/publish.env".to_string()], "只拷 git 忽略、脚本点名的小文件");
        assert_eq!(std::fs::read_to_string(wt.path().join("deploy/publish.env")).unwrap(), "IEPTO_SSH_TARGET=deploy@example\n");
        assert!(!wt.path().join("deploy/tracked.env").exists());
        #[cfg(unix)]
        assert!(std::process::Command::new("/bin/sh").arg("scripts/publish.sh").current_dir(wt.path()).status().unwrap().success());
        super::remove_lent_config(wt.path(), &lent);
        assert!(!wt.path().join("deploy/publish.env").exists());
        assert!(m.join("deploy/publish.env").is_file());
    }

    #[test]
    fn preflight_failures_compare_by_where_they_stopped() {
        let base = "退出码 1\n自检结果: 6 通过 / 0 失败\n还原后: clean ✓\n2026/11/30 10:14:48 build: open data/snapshot.json: no such file or directory";
        let same = "退出码 1\n自检结果: 6 通过 / 0 失败\n还原后: clean ✓\n2026/11/30 11:02:01 build: open data/snapshot.json: no such file or directory";
        let head = "退出码 1\n  vi: 2 guide(s) not translated\n\ni18n: 6 problem(s) across 6 locale(s)";
        assert!(super::same_failure(base, same), "时间不一样不算区别");
        assert!(!super::same_failure(base, head), "卡在更前面的检查，是这次改动的问题");
        assert!(super::same_failure("x\nopen /var/folders/ab/T/tickmark-publish.Q1/x: denied", "x\nopen /var/folders/zz/T/tickmark-publish.R9/x: denied"));
    }

    #[test]
    fn upload_ok_but_routes_forbidden_counts_as_shipped() {
        let log = "Uploaded iosur (6.92 sec)\nNo targets deployed for iosur (2.30 sec)\n✘ [ERROR] Trigger configuration for \"iosur\" was only partially updated:\n  Routes:\n    - A request to the Cloudflare API (/accounts/x/workers/scripts/iosur/routes) failed.\n      - No access to the specified resource.\n";
        assert!(super::routes_only_failure(log));
        assert!(!super::routes_only_failure("✘ [ERROR] Build failed\n"), "没上传就不算");
        assert!(!super::routes_only_failure(&format!("{log}✘ [ERROR] A request to the Cloudflare API (/accounts/x/workers/scripts/iosur) failed.\n")));
    }
}

/// 用 wrangler 上传构建产物。返回部署地址。
/// 上传重试后还是连不上 Cloudflare 时，错误以这个开头
pub const UPLOAD_NETWORK: &str = "上传失败：连不上 Cloudflare";
/// 发布脚本自始至终没登录上服务器（重连过还是不行）时，错误以这个开头：线上没动过
pub const SERVER_OFFLINE: &str = "暂时连不上服务器";

/// 这次失败是网络抖动（再试一次多半就好），不是配置、权限这类再试也没用的问题。
fn network_blip(e: &str) -> bool {
    const SIGNS: [&str; 11] = ["timed out", "etimedout", "econnreset", "enotfound", "eai_again", "socket hang up", "fetch failed", "network connectivity", "connection reset", "error sending request", "bad gateway"];
    let low = e.to_ascii_lowercase();
    SIGNS.iter().any(|s| low.contains(s))
}

/// 上传到 Cloudflare。网络抖动不算失败：等一会儿再传，不用重新构建；都不行才返回错误（原始输出留在作业日志里）。
pub async fn upload(site: &Site, cf: &Connection, b: &BuildOutcome, commit: &str, message: &str, dirty: bool, job: &Job) -> Result<String, String> {
    for wait in [30, 60] {
        match upload_once(site, cf, b, commit, message, dirty, job).await {
            Err(e) if network_blip(&e) && !job.canceled() => {
                job.line(&format!("上传时网络出了问题，{wait} 秒后重试"));
                tokio::time::sleep(Duration::from_secs(wait)).await;
            }
            done => return done,
        }
    }
    upload_once(site, cf, b, commit, message, dirty, job).await.map_err(|e| if network_blip(&e) { format!("{UPLOAD_NETWORK}（网络超时或连接中断，重试了 2 次也没成功）") } else { e })
}

async fn upload_once(site: &Site, cf: &Connection, b: &BuildOutcome, commit: &str, message: &str, dirty: bool, job: &Job) -> Result<String, String> {
    let token = crate::keychain::get_key(&cf.id)?;
    job.add_secret(&token);
    if cf.account_id.is_empty() {
        return Err("这个 Cloudflare 连接没有账号 id，请重新连接".into());
    }
    let env = vec![
        ("CLOUDFLARE_API_TOKEN".to_string(), token.clone()),
        ("CLOUDFLARE_ACCOUNT_ID".to_string(), cf.account_id.clone()),
    ];
    if site.deploy.mode == "workers" {
        // Workers：名称、路由、绑定都在仓库的 wrangler 配置里，Pilot 只负责在构建检查通过后执行一次。
        let (prog, mut args) = wrangler_cmd(&b.dir)?;
        args.push("deploy".into());
        // 公开的配置变量随部署带上；密钥另外写进 Worker 的密钥（见 sync_config），绝不放进命令行——
        // 命令行参数 `ps` 里谁都看得到。拿不准是不是密钥的（没声明的）一律当密钥。
        let secret_of = crate::site_config::secret_map(site, &b.dir);
        for (k, v) in crate::site_config::effective_values(site, &b.dir) {
            if !secret_of.get(&k).copied().unwrap_or(true) {
                job.add_secret(&v);
                args.push("--var".into());
                args.push(format!("{k}:{v}"));
            }
        }
        // OpenNext 项目：wrangler 会自己转去调 `opennextjs-cloudflare deploy`，转交时参数不加引号，
        // 带空格的说明会被拆开（「Unknown argument: /en/...」）。这种项目不带说明。
        let opennext = std::fs::read_to_string(b.dir.join("package.json")).is_ok_and(|t| t.contains("\"@opennextjs/cloudflare\""));
        if !message.is_empty() && !opennext {
            args.push("--message".into());
            args.push(message.chars().take(100).collect());
        }
        job.line(&format!("$ wrangler deploy（Worker {}）", site.deploy.project));
        if let Err(e) = job.exec(&prog, &args, &b.dir, &env, STEP_TIMEOUT).await {
            if !routes_only_failure(&job.log_text()) {
                return Err(format!("上传失败：{e}"));
            }
            // 代码已经上传生效，只是令牌没有路由权限、wrangler 没能重新确认路由。已有的路由不受影响。
            job.line("新代码已经上传并生效。wrangler 随后想重新确认 Worker 的路由，但这个 Cloudflare 令牌没有「Workers 路由：编辑」权限，这一步没做成；已有的路由照常工作。以后要新增或修改路由，请在 Cloudflare 给令牌加上 区域 → Workers 路由 → 编辑。");
        }
        return Ok(find_deploy_url(&job.log_text(), &site.domain));
    }
    let branch = if site.deploy.branch.is_empty() { "main".to_string() } else { site.deploy.branch.clone() };
    ensure_pages_project(&token, &cf.account_id, &site.deploy.project, &branch, job).await?;
    let (prog, mut args) = wrangler_cmd(&b.dir)?;
    args.extend([
        "pages".into(),
        "deploy".into(),
        b.out.to_string_lossy().into_owned(),
        "--project-name".into(),
        site.deploy.project.clone(),
        "--branch".into(),
        branch,
    ]);
    if !commit.is_empty() {
        args.push("--commit-hash".into());
        args.push(commit.into());
    }
    if !message.is_empty() {
        args.push("--commit-message".into());
        args.push(message.chars().take(300).collect());
    }
    if dirty || commit.is_empty() {
        args.push("--commit-dirty=true".into());
    }
    job.line(&format!("$ wrangler pages deploy {} --project-name {}", site.build.out_dir, site.deploy.project));
    job.exec(&prog, &args, &b.dir, &env, STEP_TIMEOUT).await.map_err(|e| format!("上传失败：{e}"))?;
    Ok(find_pages_url(&job.log_text()))
}

/// 完整的「构建并上线」。`trigger`：manual | ops | rollback。
pub async fn run_deploy(
    site: Site,
    conns: ConnStore,
    site_dir: PathBuf,
    job: Job,
    trigger: &str,
) -> Result<DeployRecord, String> {
    // 别的电脑推到 GitHub 的先取下来，不然会用这边的旧代码盖掉。迁移中的站上的只是预览，不用
    let fresh = match crate::site_git::code_dir(&site, None) {
        Ok(main) if site.source == "local" && site.origin != "migrating" && main.join(".git").exists() => {
            crate::site_runner::pull_latest(&site, &main, &job, crate::site_runner::Pull::Manual).await.inspect_err(|_| job.step("prepare", "failed", ""))
        }
        _ => Ok(()),
    };
    let r = match fresh {
        Ok(()) => deploy_with(&site, &conns, &site_dir, &job, trigger, None, None).await,
        Err(e) => Err(e),
    };
    job.finish(&r.as_ref().map(|_| ()).map_err(|e| e.clone()));
    r
}

/// 在一个已有作业里构建并上线（运营任务、回滚复用它）；不结束作业。记录写进部署历史。
/// `spec`：这次要验收的页面（运营改动由调用方给出）；没给就只验收首页和构建产物里有变化的页面。
pub async fn deploy_with(site: &Site, conns: &ConnStore, site_dir: &Path, job: &Job, trigger: &str, spec: Option<crate::site_verify::Spec>, commit: Option<&str>) -> Result<DeployRecord, String> {
    let started = now();
    let mut rec = DeployRecord { id: uuid::Uuid::new_v4().to_string(), ts: started, trigger: trigger.into(), ..Default::default() };
    // 只有「构建并上线」（run_deploy，不带 spec）弹过确认框。运营上线也可能记成 manual（调度自动重新上线就是），它没人确认过，不能替你提交
    let confirmed = spec.is_none() && trigger == "manual";
    rec.isolated = site.source == "local" && commit.is_some();
    let result = deploy_inner(site, conns, site_dir, job, &mut rec, spec.unwrap_or_default(), commit).await;
    if result.is_ok() && confirmed && !rec.isolated {
        commit_shipped(site, &mut rec, job).await;
    }
    rec.duration = now().saturating_sub(started);
    rec.ok = result.is_ok();
    if let Err(e) = &result {
        rec.error = e.clone();
    }
    push_history(site_dir, &rec);
    result.map(|_| rec)
}

/// 手动上线时确认过带上未提交的改动，上线成功后线上就是这些改动：提交进代码并推到 GitHub（有 origin 才推），让代码和线上一致。
/// 不提交的话，之后谁撤销了，下次上线就把它们丢了；文件夹不干净还会挡住托管的自动上线。
/// 不在默认分支（在做别的事）、迁移中（上的只是预览）不动。
async fn commit_shipped(site: &Site, rec: &mut DeployRecord, job: &Job) {
    if site.source != "local" || site.origin == "migrating" {
        return;
    }
    let Ok(dir) = crate::site_git::code_dir(site, None) else { return };
    if crate::site_git::current_branch(&dir).await != site.default_branch {
        return;
    }
    let Some((dirty, _)) = crate::site_runner::dirty_files(site, &dir).await else { return };
    let mut files = shipped_files(&dir, dirty, &crate::managed::build_outputs(&site.app_dir(&dir)), rec.ts);
    // 新建的页面、文章、字体也跟着上线了：一起提交，不然托管下次上线（用仓库里的提交）会把它们从线上去掉
    let fresh = crate::new_files::new_files(site, &dir).await;
    let added = shipped_files(&dir, fresh.site, &[], rec.ts);
    files.extend(added.iter().cloned());
    if !fresh.other.is_empty() {
        job.line(&format!("文件夹里这些新文件没有自动提交（看着不像站点内容）：{}。是站点要用的，请手动提交", crate::new_files::names(&fresh.other)));
    }
    if files.is_empty() {
        return;
    }
    let names = file_names(&files);
    let message = format!("提交已上线的改动：{names}");
    match commit_only(&dir, &files, &added, &message).await {
        Ok(()) => {
            rec.commit = crate::site_git::head_sha(&dir).await;
            rec.message = message;
            rec.dirty = !crate::site_git::is_clean(&dir).await;
            job.line(&format!("这次带上的未提交改动已经上线，一并提交进代码：{names}"));
            crate::site_runner::push_after(site, &dir, job).await;
        }
        Err(e) => {
            rec.dirty = true;
            job.line(&format!("这次带上的未提交改动已经上线，但没能自动提交，需要你手动提交：{names}（{e}）"));
        }
    }
}

/// 提交说明里写的文件名：最多三个
pub(crate) fn file_names(files: &[String]) -> String {
    let more = if files.len() > 3 { format!(" 等 {} 个文件", files.len()) } else { String::new() };
    format!("{}{more}", files.iter().take(3).cloned().collect::<Vec<_>>().join("、"))
}

/// 这次上线确实带上了的改动：上线开始之后才改的不算（可能根本没进这次构建），构建脚本自动写的数据文件也不算。
pub(crate) fn shipped_files(dir: &Path, dirty: Vec<String>, outputs: &[String], started: u64) -> Vec<String> {
    dirty.into_iter().filter(|f| !outputs.iter().any(|g| f.rsplit('/').next() == Some(g.as_str())) && !crate::site_git::changed_since(dir, f, started)).collect()
}

/// 只提交这几个文件（已跟踪的改动和删除，加上 `added` 里新建的），暂存区里别的东西不动。没提交成，新文件恢复成没跟踪的样子。
pub(crate) async fn commit_only(dir: &Path, files: &[String], added: &[String], message: &str) -> Result<(), String> {
    let with = |head: &[&'static str]| head.iter().copied().map(str::to_string).chain(added.iter().cloned()).collect::<Vec<String>>();
    if !added.is_empty() {
        let args = with(&["--literal-pathspecs", "add", "--"]);
        crate::site_git::git_ok(dir, &args.iter().map(String::as_str).collect::<Vec<_>>(), "").await?;
    }
    let mut args = vec!["--literal-pathspecs", "commit", "-qm", message, "--only", "--"];
    args.extend(files.iter().map(String::as_str));
    let r = crate::site_git::git_commit_ok(dir, &args).await.map(|_| ());
    if r.is_err() && !added.is_empty() {
        let args = with(&["--literal-pathspecs", "reset", "-q", "--"]);
        let _ = crate::site_git::git(dir, &args.iter().map(String::as_str).collect::<Vec<_>>(), "").await;
    }
    r
}

/// 上次上线的构建产物里的全部页面。
pub(crate) fn all_page_urls(site: &Site, site_dir: &Path) -> Vec<String> {
    load_manifest(site_dir).keys().filter_map(|k| html_to_path(k)).map(|p| format!("https://{}{p}", site.domain)).collect()
}

/// Pilot 随上线放进构建产物的验证文件（只在这次上传的产物里，不改代码）：IndexNow 密钥文件、Bing 的 BingSiteAuth.xml。
fn add_verify_files(site: &Site, site_dir: &Path, out: &Path, job: &Job) {
    add_noindex_headers(site, site_dir, out, job);
    if !site.data.indexnow_key.is_empty() {
        let f = out.join(format!("{}.txt", site.data.indexnow_key));
        if !f.exists() && std::fs::write(&f, &site.data.indexnow_key).is_ok() {
            job.line("已把 IndexNow 验证文件放进构建产物");
        }
    }
    // 站点自己没有 llms.txt：按页面标题和描述生成一份（给 AI 搜索看的站点目录，见 page_audit）
    if !site.domain.is_empty() && !out.join("llms.txt").exists() {
        let txt = crate::page_audit::llms_txt(&site.name, &site.domain, out);
        if std::fs::write(out.join("llms.txt"), txt).is_ok() {
            job.line("已生成 llms.txt 放进构建产物（给 AI 搜索看的站点目录）");
        }
    }
    // Pilot 把站点加到 Bing 后一直带上（Bing 会定期复查验证）
    if !site.data.bing_auth.is_empty() {
        let f = out.join("BingSiteAuth.xml");
        if !f.exists() && std::fs::write(&f, format!("<?xml version=\"1.0\"?>\n<users>\n\t<user>{}</user>\n</users>\n", site.data.bing_auth)).is_ok() {
            job.line("已把 Bing 验证文件放进构建产物");
        }
    }
}

/// Pages 直传：pages.dev 预览地址和迁移的测试域名不让搜索引擎收录（追加到产物的 `_headers`，按主机名生效，不影响正式域名）。
/// 站点还没有正式域名、又不是迁移中的（pages.dev 就是它唯一的地址）不加。
fn add_noindex_headers(site: &Site, site_dir: &Path, out: &Path, job: &Job) {
    if site.deploy.mode != "direct" || site.deploy.project.is_empty() {
        return;
    }
    let mut hosts = crate::migrate_cmds::noindex_hosts(site_dir);
    if !site.domain.is_empty() || site.origin == "migrating" {
        // 预览部署（分支 / 哈希地址）Cloudflare 默认就带 noindex，只管生产的 pages.dev
        hosts.push(format!("{}.pages.dev", site.deploy.project));
    }
    if hosts.is_empty() {
        return;
    }
    let f = out.join("_headers");
    if std::fs::write(&f, with_noindex(&std::fs::read_to_string(&f).unwrap_or_default(), &hosts)).is_ok() {
        job.line(&format!("预览地址不让搜索引擎收录：{}", hosts.join("、")));
    }
}

fn with_noindex(existing: &str, hosts: &[String]) -> String {
    let mut s = existing.to_string();
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    for h in hosts {
        // 产物目录就是源码目录（纯 HTML 站）时 _headers 会被反复追加，先看有没有
        if s.contains(&format!("https://{h}/*")) {
            continue;
        }
        s.push_str(&format!("https://{h}/*\n  X-Robots-Tag: noindex\n"));
    }
    s
}

pub const REPUBLISH_STEPS: &[(&str, &str)] = &[("prepare", "核对构建产物"), ("upload", "上传"), ("indexnow", "提交 IndexNow")];

/// 上次上线的构建产物还原样在磁盘上（同一个提交、没有未提交改动、页面清单和上线时一致）就返回它，否则说明原因。
pub async fn live_build(site: &Site, site_dir: &Path) -> Result<(BuildOutcome, DeployRecord), String> {
    if site.deploy.mode != "direct" {
        return Err("只有 Pilot 上传到 Pages 的站点能直接补文件".into());
    }
    let last = load_history(site_dir).into_iter().filter(|r| r.ok).max_by_key(|r| r.ts).ok_or("还没成功上线过")?;
    if last.commit.is_empty() || last.dirty {
        return Err("上次上线的不是一个干净的提交".into());
    }
    let code = if site.source == "github" {
        crate::sites::build_root(site_dir).join("deploy")
    } else {
        let main = crate::site_git::code_dir(site, None)?;
        if crate::site_git::head_sha(&main).await != last.commit {
            return Err("代码在上次上线后有新提交".into());
        }
        // 别的电脑可能已经上线过更新的代码：再传一遍上次的产物会把它盖掉
        match crate::site_git::incoming(&main, &site.default_branch).await {
            Ok(0) => {}
            Ok(_) => return Err("GitHub 上有更新的提交".into()),
            Err(_) => return Err("连不上 GitHub，没法确认代码是不是最新的".into()),
        }
        if !crate::site_git::is_clean(&main).await {
            return Err("代码有没提交的改动".into());
        }
        if last.isolated { isolated_deploy_dir(site_dir) } else { main }
    };
    if crate::site_git::head_sha(&code).await != last.commit {
        return Err("构建目录不再是上次上线的提交".into());
    }
    let dir = site.app_dir(&code);
    let out = dir.join(&site.build.out_dir);
    let saved = load_manifest(site_dir);
    if !out.is_dir() || saved.is_empty() || build_manifest(&out) != saved {
        return Err("构建产物和上线时的不一样（重新构建过）".into());
    }
    Ok((BuildOutcome { dir, out }, last))
}

/// 线上缺的只是 Pilot 放的验证文件时：拿上次上线的构建产物原样补上文件再传一次，不重新构建，页面内容不变。
/// IndexNow 密钥刚生效，顺带把全站页面提交一次。
pub async fn run_republish(site: Site, conns: ConnStore, site_dir: PathBuf, job: Job) -> Result<DeployRecord, String> {
    let started = now();
    let mut rec = DeployRecord { id: uuid::Uuid::new_v4().to_string(), ts: started, trigger: "files".into(), ..Default::default() };
    let result = async {
        job.step("prepare", "running", "");
        let (built, last) = live_build(&site, &site_dir).await.inspect_err(|_| job.step("prepare", "failed", ""))?;
        rec.commit = last.commit.clone();
        rec.message = last.message.clone();
        rec.isolated = last.isolated;
        job.step("prepare", "ok", &format!("和线上同一版 {}，不重新构建", last.commit.get(..7).unwrap_or_default()));
        add_verify_files(&site, &site_dir, &built.out, &job);
        let cf = conns.get(&site.deploy.cf_conn_id).map_err(|_| "请先在站点设置里选择 Cloudflare 连接".to_string())?;
        job.step("upload", "running", &site.deploy.project);
        let url = upload(&site, &cf, &built, &rec.commit, &rec.message, false, &job).await.inspect_err(|_| job.step("upload", "failed", ""))?;
        job.step("upload", "ok", &url);
        job.set_url(&url);
        rec.url = url;
        if site.data.indexnow_key.is_empty() || site.domain.is_empty() {
            job.step("indexnow", "skipped", "站点没有配置 IndexNow 密钥");
            rec.indexnow = "skipped".into();
        } else {
            let urls = all_page_urls(&site, &site_dir);
            job.step("indexnow", "running", &format!("{} 个网址", urls.len()));
            // 刚上传的文件边缘要几秒才看得到
            tokio::time::sleep(Duration::from_secs(5)).await;
            rec.indexnow = crate::indexnow::submit_step(&site, &site_dir, &urls, &job).await;
        }
        Ok::<(), String>(())
    }
    .await;
    rec.duration = now().saturating_sub(started);
    rec.ok = result.is_ok();
    if let Err(e) = &result {
        rec.error = e.clone();
    }
    // 先记历史再结束作业：界面在作业结束时会重新读部署记录
    push_history(&site_dir, &rec);
    job.finish(&result);
    result.map(|_| rec)
}

pub const CHECK_STEPS: &[(&str, &str)] = &[
    ("prepare", "准备代码"),
    ("install", "安装依赖"),
    ("build", "构建"),
    ("check", "检查"),
];

/// 预检：只跑「准备代码 → 安装 → 构建 → 检查」，不上传。GitHub 来源检查的是生产分支的最新代码。
pub async fn run_check(site: Site, conns: ConnStore, site_dir: PathBuf, job: Job) -> Result<(), String> {
    let result = async {
        job.step("prepare", "running", "");
        let (dir, stamp) = match site.source.as_str() {
            "github" => {
                let gh = conns.get(&site.gh_conn_id).map_err(|_| "站点的 GitHub 连接不存在".to_string())?;
                (prepare_github(&site, &gh, &site_dir, &job).await?, Some(site_dir.join("install.stamp")))
            }
            _ => (crate::site_git::code_dir(&site, None)?, None),
        };
        job.step("prepare", "ok", &crate::site_git::head_sha(&dir).await.get(..7).unwrap_or("非 git 目录").to_string());
        build_and_check(&site, &dir, stamp.as_deref(), &job).await.map(|_| ())
    }
    .await;
    job.finish(&result);
    result
}

async fn deploy_inner(site: &Site, conns: &ConnStore, site_dir: &Path, job: &Job, rec: &mut DeployRecord, mut spec: crate::site_verify::Spec, commit: Option<&str>) -> Result<(), String> {
    if !matches!(site.deploy.mode.as_str(), "direct" | "workers" | "vps") {
        return Err("这个站点不是由 Pilot 直接上传部署的".into());
    }
    if site.deploy.mode == "vps" {
        deploy_vps(site, conns, site_dir, job, rec, commit).await?;
        spec.domain = site.domain.clone();
        let rep = crate::site_verify::run(&spec, job, true).await;
        return finish_verify(job, rec, &rep);
    }
    if site.deploy.project.trim().is_empty() {
        return Err(if site.deploy.mode == "workers" { "请先在站点设置里填写 Worker 名称".into() } else { "请先在站点设置里填写 Cloudflare Pages 项目".into() });
    }
    let cf = conns.get(&site.deploy.cf_conn_id).map_err(|_| "请先在站点设置里选择 Cloudflare 连接".to_string())?;
    // 准备代码
    job.step("prepare", "running", "");
    let (dir, stamp) = prepare_deploy_code(site, conns, site_dir, job, commit).await
        .inspect_err(|_| job.step("prepare", "failed", ""))?;
    if dir.join(".git").exists() {
        rec.commit = crate::site_git::head_sha(&dir).await;
        rec.message = crate::site_git::head_subject(&dir).await;
        rec.dirty = site.source == "local" && !rec.isolated && !crate::site_git::is_clean(&dir).await;
    }
    job.step(
        "prepare",
        "ok",
        &match (rec.commit.get(..7), rec.dirty) {
            (Some(c), true) => format!("{c}（含未提交改动）"),
            (Some(c), false) => c.to_string(),
            _ => "非 git 目录".into(),
        },
    );
    let built = build_and_check(site, &dir, stamp.as_deref(), job).await?;
    let repo_key = crate::indexnow::use_repo_key(site, &built.dir, job);
    let site = repo_key.as_ref().unwrap_or(site);
    add_verify_files(site, site_dir, &built.out, job);
    let manifest = build_manifest(&built.out);
    // 上传
    job.step("upload", "running", &site.deploy.project);
    // Pages：配置变量先写进项目的环境变量（Functions 运行时读得到，后台也看得见）；构建时已经注入过了，这一步失败不挡上线
    if site.deploy.mode == "direct" {
        sync_config(site, conns, &dir, site_dir, job, true).await;
    }
    let url = upload(site, &cf, &built, &rec.commit, &rec.message, rec.dirty, job)
        .await
        .inspect_err(|_| job.step("upload", "failed", ""))?;
    job.step("upload", "ok", &url);
    job.set_url(&url);
    rec.url = url;
    // Pages：域名打开要真是这一版。旧的 Worker 路由、别的项目绑着这个域名都会抢在 Pages 前面回应。
    // 这里只查、只报，**不动** Cloudflare 里的任何东西（无人值守的运营上线也会走到这）：
    // 删路由、解绑域名要用户在上线向导里看着清单确认（launch_cmds::site_domain_check auto=true）。
    let mut domain_notes = Vec::new();
    if site.deploy.mode == "direct" && !site.domain.is_empty() {
        let dc = crate::launch_cmds::domain_check(conns, site, false).await;
        if dc.compared && !dc.same {
            job.line(&format!("域名：{} 打开还是「{}」，不是这次上线的「{}」", site.domain, dc.live_title, dc.pages_title));
            for i in &dc.issues {
                job.line(&format!("  · {}{}", i.text, if i.fix.is_empty() { String::new() } else { format!("（可在上线向导里「{}」）", i.fix) }));
            }
            domain_notes.push(format!("{} 打开的还不是这次上线的版本：到上线向导里检查域名，确认后再处理占用它的路由或项目", site.domain));
        }
    }
    // Workers：密钥要 Worker 已经存在才写得进去，所以放在部署之后（公开变量已经随 --var 带上）
    if site.deploy.mode == "workers" {
        sync_config(site, conns, &dir, site_dir, job, false).await;
    }
    // 线上验收：这次改到的页面（调用方给的 + 构建产物里有变化的）逐个打开
    let old = load_manifest(site_dir);
    let changed_all = if site.domain.is_empty() { Vec::new() } else { changed_urls(&old, &manifest, &site.domain) };
    let first_deploy = old.is_empty();
    spec.domain = site.domain.clone();
    if !site.domain.is_empty() {
        spec.built = manifest.keys().filter_map(|k| html_to_path(k)).map(|p| format!("https://{}{p}", site.domain)).collect();
        if !first_deploy {
            let old_urls: std::collections::HashSet<String> = old.keys().filter_map(|k| html_to_path(k)).map(|p| format!("https://{}{p}", site.domain)).collect();
            for u in changed_all.iter().take(8) {
                let is_new = !old_urls.contains(u);
                let list = if is_new { &mut spec.new_pages } else { &mut spec.pages };
                if !list.contains(u) {
                    list.push(u.clone());
                }
            }
        }
    }
    let mut rep = crate::site_verify::run(&spec, job, true).await;
    // 项目自己的地址都正常、域名却指着别的东西：验收查的是别人的页面，重新上传也没用
    if let Some(why) = crate::launch_cmds::domain_taken(conns, site, &rep).await {
        job.step("verify", "failed", &why);
        rec.checks = rep.checks.clone();
        rec.attention = domain_notes;
        return Err(format!("{}{why}", crate::site_verify::DOMAIN_TAKEN));
    }
    if !rep.hard.is_empty() && rep.deploy_issue && !job.canceled() {
        // 构建产物里有这个页面，线上却打不开：多半是部署没到位，重新上传一次再验收
        job.line(&format!("构建产物里有这些页面，线上却打不开（{}），像是部署没到位，重新上传一次", rep.hard.join("；")));
        job.step("upload", "running", "重新上传");
        let url = upload(site, &cf, &built, &rec.commit, &rec.message, rec.dirty, job).await.inspect_err(|_| job.step("upload", "failed", ""))?;
        job.step("upload", "ok", &url);
        rep = crate::site_verify::run(&spec, job, true).await;
    }
    // 域名被别的东西占着也算「待核对」（finish_verify 会把 attention 整个换成验收结果，所以在它之后补）
    let verified = finish_verify(job, rec, &rep);
    rec.attention.extend(domain_notes);
    verified?;
    // IndexNow：只提交内容有变化、并且验收通过的页面（有页面级问题的先不提交）
    let held: Vec<&String> = spec.pages.iter().chain(&spec.new_pages).filter(|u| !rep.passed.contains(u)).collect();
    let mut changed: Vec<String> = changed_all.into_iter().filter(|u| !held.contains(&u)).collect();
    for u in &rep.passed {
        if !changed.contains(u) {
            changed.push(u.clone());
        }
    }
    rec.changed = changed.len();
    save_manifest(site_dir, &manifest);
    if site.data.indexnow_key.is_empty() || site.domain.is_empty() {
        job.step("indexnow", "skipped", "站点没有配置 IndexNow 密钥");
        rec.indexnow = "skipped".into();
    } else if changed.is_empty() {
        job.step("indexnow", "skipped", "没有页面内容变化");
        rec.indexnow = "nothing".into();
    } else {
        rec.indexnow = crate::indexnow::submit_step(site, site_dir, &changed, job).await;
    }
    Ok(())
}

/// 把验收结果写进作业步骤和部署记录：严重问题返回错误（以 HARD_PREFIX 开头，调用方据此回滚）。
fn finish_verify(job: &Job, rec: &mut DeployRecord, rep: &crate::site_verify::Report) -> Result<(), String> {
    rec.checks = rep.checks.clone();
    rec.attention = rep.soft.clone();
    if rep.checks.is_empty() {
        job.step("verify", "skipped", "站点没有填域名");
        return Ok(());
    }
    for c in rep.checks.iter().filter(|c| !c.ok) {
        job.line(&format!("线上验收 ✗ {}{}", c.label, if c.detail.is_empty() { String::new() } else { format!("：{}", c.detail) }));
    }
    if !rep.hard.is_empty() {
        job.step("verify", "failed", &rep.hard.join("；"));
        return Err(format!("{}{}", crate::site_verify::HARD_PREFIX, rep.hard.join("；")));
    }
    let ok = rep.checks.iter().filter(|c| c.ok).count();
    if rep.soft.is_empty() {
        job.step("verify", "ok", &format!("{ok} 项都通过"));
    } else {
        job.step("verify", "ok", &format!("网站正常，{} 项待核对", rep.soft.len()));
        job.line(&format!("线上验收：网站正常，但有 {} 项待核对：{}", rep.soft.len(), rep.soft.join("；")));
    }
    Ok(())
}

/// 上线时顺手把配置变量同步到部署目标：有改动才同步，失败只记一行，不挡上线（构建时已经注入）。
/// `ensure_pages`：Pages 第一次上线时项目可能还没建，先建好再写变量。
async fn sync_config(site: &Site, conns: &ConnStore, code: &Path, site_dir: &Path, job: &Job, ensure_pages: bool) {
    if !crate::site_config::state(site, code, site_dir).needs_sync {
        return;
    }
    if ensure_pages {
        if let Ok(cf) = conns.get(&site.deploy.cf_conn_id) {
            if let Ok(token) = crate::keychain::get_key(&cf.id) {
                let branch = if site.deploy.branch.is_empty() { "main" } else { &site.deploy.branch };
                let _ = ensure_pages_project(&token, &cf.account_id, &site.deploy.project, branch, job).await;
            }
        }
    }
    for (_, v) in crate::sites::load_env(&site.id) {
        job.add_secret(&v);
    }
    match crate::site_config::sync(site, conns, code, site_dir).await {
        Ok(note) => job.line(&format!("配置变量：{note}")),
        Err(e) => job.line(&format!("配置变量没同步上：{e}（这次构建已经用上了最新的值）")),
    }
}

/// VPS：准备代码 → 安装 → 构建 → 检查 → 执行项目自带的发布命令（带 Pilot 部署密钥的 ssh / scp 包装）。
/// 发布脚本自己负责上传、备份、健康检查与失败恢复；IndexNow 通常由服务器上的程序自己推，这里不重复。
/// 这个站现在发不了：不连服务器就查得出的问题。AI 动手和合并之前先看一眼，不然改动进了主分支才发现发不出去。
pub const NOT_DEPLOYABLE: &str = "站点还不能上线：";
pub fn deploy_blocker(site: &Site, conns: &ConnStore) -> Option<String> {
    if site.deploy.mode != "vps" || crate::site_vps_host::managed(site) {
        return None;
    }
    let why = match conns.get(&site.deploy.ssh_conn_id) {
        Err(_) => "请先在站点设置里选择部署用的 SSH 连接",
        Ok(c) if !crate::site_vps::has_key(&c.id) => crate::site_vps::NO_KEY,
        Ok(_) => return None,
    };
    Some(format!("{NOT_DEPLOYABLE}{why}"))
}

async fn deploy_vps(site: &Site, conns: &ConnStore, site_dir: &Path, job: &Job, rec: &mut DeployRecord, commit: Option<&str>) -> Result<(), String> {
    let ssh = conns.get(&site.deploy.ssh_conn_id).map_err(|_| "请先在站点设置里选择部署用的 SSH 连接".to_string())?;
    job.step("prepare", "running", "");
    let (dir, stamp) = prepare_deploy_code(site, conns, site_dir, job, commit).await
        .inspect_err(|_| job.step("prepare", "failed", ""))?;
    if dir.join(".git").exists() {
        rec.commit = crate::site_git::head_sha(&dir).await;
        rec.message = crate::site_git::head_subject(&dir).await;
        rec.dirty = !rec.isolated && !crate::site_git::is_clean(&dir).await;
    }
    job.step("prepare", "ok", rec.commit.get(..7).unwrap_or("非 git 目录"));
    let built = build_and_check(site, &dir, stamp.as_deref(), job).await?;
    job.step("upload", "running", &format!("{}@{}", ssh.ssh_user, ssh.ssh_host));
    // Pilot 托管：打包上传、原子切换、换跳转规则（服务器由「配置服务器」配好）
    if crate::site_vps_host::managed(site) {
        rec.url = crate::site_vps_host::publish(site, conns, site_dir, &built.out, job).await.inspect_err(|_| job.step("upload", "failed", ""))?;
        job.step("upload", "ok", &site.domain);
        job.set_url(&rec.url);
        job.step("indexnow", "skipped", "");
        rec.indexnow = "skipped".into();
        return Ok(());
    }
    // 配置变量合并写进服务器上的 env 文件（发布脚本 / 服务从那里读）
    sync_config(site, conns, &dir, site_dir, job, false).await;
    let shim = crate::site_vps::shim(&ssh.id).inspect_err(|_| job.step("upload", "failed", ""))?;
    let mut env = build_env(site, &dir, job);
    env.extend(crate::site_vps::deploy_env(&shim));
    let app_dir = site.app_dir(&dir);
    let confirmed = confirmed_command(&site.deploy.command, &site.domain, &script_text(&site.deploy.command, &app_dir));
    if confirmed.is_some() {
        job.line(&format!("发布脚本要求确认域名，这次带上 --confirm {}", site.domain));
    }
    // Git 检出里没有本机的 publish.env；和合并前空跑一样，只临时提供脚本点名的配置。
    let lent = if rec.isolated { lend_local_config(site, &dir).await } else { Vec::new() };
    let result = job.shell(confirmed.as_deref().unwrap_or(&site.deploy.command), &app_dir, &env, STEP_TIMEOUT).await;
    remove_lent_config(&dir, &lent);
    result.map_err(|e| {
        job.step("upload", "failed", "");
        if let Some(why) = shim.never_connected() {
            return format!("{SERVER_OFFLINE} {}（{why}；重连了 2 次也没成功），线上还是原来的样子", ssh.ssh_host);
        }
        match missing_args(&site.deploy.command, &e) {
            Some(full) => format!("发布失败：发布命令少了参数。脚本的用法是「{full}」，现在设的是「{}」。改好发布命令再重新上线（脚本的完整输出见日志）", site.deploy.command.trim()),
            None => format!("发布失败：{e}"),
        }
    })?;
    drop(shim);
    job.step("upload", "ok", &site.domain);
    rec.url = if site.domain.is_empty() { String::new() } else { format!("https://{}", site.domain) };
    job.set_url(&rec.url);
    job.step("indexnow", "skipped", "VPS 站点由服务器上的程序自己推送");
    rec.indexnow = "skipped".into();
    Ok(())
}

/// 发布脚本空跑时的沙盒（sandbox-exec 是 macOS 自带的）：不许连外网；本机的连接放行——测试自己起的服务（stocknas 的 Go 测试用
/// httptest 在 127.0.0.1 上起服务再去连，全拦掉测试就成片失败，改动前的代码也一样，判成了改动引起的）；
/// 但空跑开始前本机已经在监听的端口（代理 127.0.0.1:7897、开着的开发服务器、数据库）都拦掉，不然经本机代理照样出得去。
/// 端口用 netstat 列（lsof 看不到别的用户起的进程，代理常常就是那样跑的）
fn preflight_sandbox() -> String {
    let mut p = String::from("(version 1)(allow default)(deny network-outbound)(allow network-outbound (remote unix-socket))(allow network-outbound (remote ip \"localhost:*\"))");
    let out = std::process::Command::new("/usr/sbin/netstat").args(["-an", "-p", "tcp"]).output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    for port in listening_ports(&out) {
        p.push_str(&format!("(deny network-outbound (remote ip \"localhost:{port}\"))"));
    }
    p
}

/// netstat -an 里正在监听的 TCP 端口（127.0.0.1.7897、*.8080、::1.631 这些的末段）
fn listening_ports(netstat: &str) -> std::collections::BTreeSet<u16> {
    netstat
        .lines()
        .filter(|l| l.split_whitespace().last() == Some("LISTEN"))
        .filter_map(|l| l.split_whitespace().nth(3)?.rsplit('.').next()?.parse().ok())
        .collect()
}


/// 空跑时换成「记一笔就停」的命令：连服务器、传文件、调云服务的。走到它们就说明上传前的本地步骤都过了
const PREFLIGHT_STOPS: &[&str] = &["ssh", "scp", "sftp", "rsync", "sshpass", "curl", "wget", "wrangler", "vercel", "netlify", "firebase", "aws", "gcloud", "gsutil", "az", "fly", "flyctl", "heroku", "docker", "kubectl", "lftp", "ftp", "rclone", "s3cmd", "nc"];

/// 能不能在合并前空跑这个站的发布脚本：自带发布脚本的 VPS 站（Pilot 托管的服务器另有流程），只在 macOS 上（要 sandbox-exec 断网）
pub fn can_preflight(site: &Site) -> bool {
    cfg!(target_os = "macos") && site.deploy.mode == "vps" && !crate::site_vps_host::managed(site) && !site.deploy.command.trim().is_empty() && Path::new("/usr/bin/sandbox-exec").is_file()
}

/// 合并前把发布脚本空跑一遍：断网，ssh / scp / rsync / curl 这些换成只记一笔就停的假命令，git 只拦 push / fetch 这类。
/// 发布脚本上传前自己跑的检查（excxh 的 tickmark i18n 翻译检查、构建、verify）照常执行，走到第一次连服务器就停。
/// 原来这些检查只在合并进主分支之后、真发布时才跑，没过就成了「已合并进主分支，上线没完成」，主分支卡住，之后每次发布都失败。
/// Ok＝走到了连服务器那一步（或者断网也跑完了）；Err＝没走到就失败了（输出在日志里）
pub async fn deploy_preflight(site: &Site, dir: &Path, job: &Job) -> Result<(), String> {
    let tmp = tempfile::Builder::new().prefix("pilot-preflight-").tempdir().map_err(|e| e.to_string())?;
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
    let mark = tmp.path().join("reached");
    let stop = format!("echo \"$(basename \"$0\") $*\" > '{}'\necho '[Pilot 空跑] 到这一步要连服务器了，空跑到此为止' >&2\nexit 97\n", mark.display());
    let write = |name: &str, body: &str| -> Result<(), String> {
        let p = bin.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}")).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
        }
        Ok(())
    };
    for n in PREFLIGHT_STOPS {
        // ssh -G（只解析配置就退出）、-V（版本）不连服务器：stocknas 的发布脚本测试拿真的 ssh -G 核对拼出来的参数
        let body = if *n == "ssh" { format!("for a in \"$@\"; do case \"$a\" in -G|-V) exec /usr/bin/ssh \"$@\";; esac; done\n{stop}") } else { stop.clone() };
        write(n, &body)?;
    }
    let git = crate::brains::resolve_bin("git");
    let git = if Path::new(&git).is_file() { git } else { "/usr/bin/git".to_string() };
    write("git", &format!("case \"$1\" in push|fetch|pull|clone|ls-remote)\n{stop};;\nesac\nexec '{git}' \"$@\"\n"))?;
    let mut env = build_env(site, dir, job);
    let path = env.iter().rev().find(|(k, _)| k == "PATH").map(|(_, v)| v.clone()).unwrap_or_else(|| std::env::var("PATH").unwrap_or_default());
    env.push(("PATH".into(), format!("{}:{path}", bin.display())));
    // 代理变量去掉：外网本来就断了，留着只会让程序去连本机的代理端口（已拦）
    env.extend(PROXY_VARS.iter().map(|k| (k.to_string(), crate::site_jobs::UNSET_ENV.to_string())));
    let app_dir = site.app_dir(dir);
    let cmd = confirmed_command(&site.deploy.command, &site.domain, &script_text(&site.deploy.command, &app_dir)).unwrap_or_else(|| site.deploy.command.clone());
    let lent = lend_local_config(site, dir).await;
    if !lent.is_empty() {
        job.line(&format!("发布脚本要读的本地配置（git 不管、检出的目录里没有）从站点文件夹拷一份进来，空跑完删掉：{}", lent.join("、")));
    }
    job.line(&format!("合并前空跑一遍发布脚本（{}）：断网，上传前的本地检查照常跑，走到连服务器那一步就停", cmd.trim()));
    let r = job.shell(&format!("/usr/bin/sandbox-exec -p '{}' /bin/sh -c '{}'", preflight_sandbox(), cmd.replace('\'', "'\\''")), &app_dir, &env, STEP_TIMEOUT).await;
    remove_lent_config(dir, &lent);
    if let Ok(at) = std::fs::read_to_string(&mark) {
        job.line(&format!("发布脚本的本地检查都过了，空跑停在「{}」", at.trim().chars().take(80).collect::<String>()));
        return Ok(());
    }
    r.map_err(|e| format!("发布脚本上传前的检查没过（合并前空跑）：{e}"))
}

/// 发布脚本里点名要读、站点文件夹里有、git 忽略所以检出的目录里没有的小文件（iepto 的 deploy/publish.env：服务器地址这类连接信息）：
/// 执行脚本前从站点文件夹拷进检出的目录（拷贝，脚本改不到原件），调用方执行完删除。
/// 不然脚本第一步就停在「Missing deploy/publish.env」，后面的测试、构建一样都跑不到，空跑等于没跑
async fn lend_local_config(site: &Site, dir: &Path) -> Vec<String> {
    let Ok(main) = crate::site_git::code_dir(site, None) else { return Vec::new() };
    if main == dir {
        return Vec::new();
    }
    let app = site.app_dir(dir);
    let script = script_text(&site.deploy.command, &app);
    let mut out: Vec<String> = Vec::new();
    for tok in script.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))) {
        // `$root_dir/deploy/publish.env` 拆出来是 `root_dir/deploy/publish.env`：从每个 `/` 之后试，找站点文件夹里真有的那个
        let starts = std::iter::once(0).chain(tok.match_indices('/').map(|(i, _)| i + 1));
        for i in starts {
            let rel = tok[i..].trim_start_matches("./");
            if rel.is_empty() || !rel.contains('/') || rel.contains("..") || out.iter().any(|o| o == rel) {
                continue;
            }
            let src = main.join(rel);
            let small = std::fs::metadata(&src).is_ok_and(|m| m.is_file() && m.len() <= 64 * 1024);
            if !small || dir.join(rel).exists() {
                continue;
            }
            if !crate::site_git::git(&main, &["check-ignore", "-q", "--", rel], "").await.is_ok_and(|o| o.ok) {
                continue;
            }
            if let Some(parent) = dir.join(rel).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::copy(&src, dir.join(rel)).is_ok() {
                out.push(rel.to_string());
            }
            break;
        }
    }
    out
}

fn remove_lent_config(dir: &Path, lent: &[String]) {
    for rel in lent {
        let _ = std::fs::remove_file(dir.join(rel));
    }
}

/// 两次空跑是不是卡在同一个地方：比最后三行输出，数字、临时目录不算区别。
/// excxh：改动前的代码卡在「build: open data/snapshot.json」（数据没提交进仓库，检出的目录里没有，这个站空跑只能走到这），
/// 改动后卡在更前面的翻译检查「i18n: 6 problem(s)」——不一样，就是这次改动引起的
/// 两边的报错里各自带着自己的检出目录（iepto：「Missing …/work/<条目>/deploy/publish.env」和「…/work/<条目>-base/…」），先把目录换掉再比
pub fn same_failure_in(a: &str, a_dir: &Path, b: &str, b_dir: &Path) -> bool {
    // 脚本里 `cd … && pwd` 拿到的是解析过链接的真实路径，两种写法都换
    let strip = |s: &str, d: &Path| {
        let mut s = s.to_string();
        for p in [d.to_path_buf(), std::fs::canonicalize(d).unwrap_or_default()] {
            let p = p.to_string_lossy().to_string();
            if p.len() > 1 {
                s = s.replace(&p, "<dir>");
            }
        }
        s
    };
    same_failure(&strip(a, a_dir), &strip(b, b_dir))
}

/// 合并前空跑停下的地方，是不是真发布时也会停（不是断网空跑才有的限制）。是就返回原因：再合并也发不出去，要先在本机处理。
/// - 上一次真发布就停在同一个地方；
/// - 这个站还没发布成功过，报错又点名了这台电脑上的文件（密钥权限不对、缺密钥文件）。
/// 发布成功过的站（最近一次是成功的）空跑一直停在这：只是空跑的限制，不算
pub fn stuck_for_real(site: &Site, site_dir: &Path, err: &str) -> Option<String> {
    let root = crate::sites::build_root(site_dir);
    let hist = load_history(site_dir);
    let again = hist.first().is_some_and(|r| !r.ok && same_stop(&r.error, err, &root));
    let never = !hist.iter().any(|r| r.ok) && !machine_files(site, site_dir, err).is_empty();
    (again || never).then(|| format!("{STUCK_HERE}{}", crate::machine_env::reason(err)))
}

/// 发布脚本还没连服务器就停了，原因在这台电脑上
pub const STUCK_HERE: &str = "发布脚本在这台电脑上就停了：";

/// 报错里点名的、站点代码之外的本机文件
pub fn machine_files(site: &Site, site_dir: &Path, err: &str) -> Vec<PathBuf> {
    let root = crate::sites::build_root(site_dir);
    let main = crate::site_git::code_dir(site, None).unwrap_or_else(|_| root.clone());
    crate::machine_env::named_files(err, &[&root, &main])
}

/// 空跑和真发布的检出目录不一样：目录里的路径只比文件名
fn same_stop(a: &str, b: &str, root: &Path) -> bool {
    let root = root.to_string_lossy().to_string();
    let norm = |s: &str| {
        s.lines()
            .filter(|l| !l.contains("退出码 "))
            .map(|l| l.split_whitespace().map(|w| if w.contains(&root) { format!("<dir>/{}", w.rsplit('/').next().unwrap_or("")) } else { w.to_string() }).collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let (a, b) = (norm(a), norm(b));
    !a.trim().is_empty() && same_failure(&a, &b)
}

pub fn same_failure(a: &str, b: &str) -> bool {
    let norm = |s: &str| -> Vec<String> {
        let lines: Vec<String> = s
            .lines()
            .map(|l| {
                l.split_whitespace()
                    .map(|w| if w.contains("/var/folders/") || w.contains("/tmp/") || w.contains("/T/") || w.contains("pilot-preflight-") { "<tmp>".to_string() } else { w.chars().map(|c| if c.is_ascii_digit() { '#' } else { c }).collect() })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|l| !l.is_empty())
            .collect();
        lines[lines.len().saturating_sub(3)..].to_vec()
    };
    norm(a) == norm(b)
}

/// 发布命令第一段指向的脚本内容（读不到是空）。
fn script_text(cmd: &str, app_dir: &Path) -> String {
    cmd.split_whitespace().next().and_then(|s| std::fs::read_to_string(app_dir.join(s)).ok()).unwrap_or_default()
}

/// 发布脚本要求 `publish --confirm <域名>` 防误发、命令里没带时（导入时会补，老站点的设置里可能没有）：带上这个站自己的域名。
/// 脚本里写的必须正好是这个域名，别的都不猜。
fn confirmed_command(cmd: &str, domain: &str, script: &str) -> Option<String> {
    let cmd = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    let wanted = ["publish", "--confirm", domain];
    (!domain.is_empty() && cmd.ends_with(" publish") && script.lines().any(|l| l.split_whitespace().collect::<Vec<_>>().windows(3).any(|w| w == wanted))).then(|| format!("{cmd} --confirm {domain}"))
}

/// 发布脚本因为参数不对打印了用法：用法里有一行是「现在的命令 + 更多参数」，就把那一行当作该用的命令。
/// 比如命令设成 `./scripts/publish-production.sh publish`，脚本要求 `publish --confirm cexqa.com`。
/// 开头的 `./` 不算区别：脚本的用法常常不写它。
fn missing_args(cmd: &str, out: &str) -> Option<String> {
    let full = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    let cmd = full.trim_start_matches("./");
    if cmd.is_empty() {
        return None;
    }
    out.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .map(|l| l.trim_start_matches("./").to_string())
        .find(|l| {
            l.len() > cmd.len() && l.starts_with(cmd) && l[cmd.len()..].starts_with(' ')
                // 带占位参数的用法（RELEASE_ID、<file>、[options]）要人来填，不当成可以直接用的命令
                && !l[cmd.len()..].split_whitespace().any(|t| t.contains(['<', '[']) || (t.len() > 1 && t.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')))
        })
        .map(|l| format!("{full}{}", &l[cmd.len()..]))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn local_deploy_builds_the_requested_commit_without_dirtying_main() {
        use super::*;
        use crate::site_git as git;
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("source");
        let deploy = temp.path().join("deploy-local");
        let thumbnail = "public/guide-960.webp";
        std::fs::create_dir_all(main.join("public")).unwrap();
        git::git_ok(&main, &["init", "-q", "-b", "main"], "").await.unwrap();
        std::fs::write(main.join(thumbnail), "committed thumbnail").unwrap();
        std::fs::write(main.join("index.html"), "first version").unwrap();
        git::git_ok(&main, &["add", "-A"], "").await.unwrap();
        git::git_commit_ok(&main, &["commit", "-qm", "publish"]).await.unwrap();
        let release = git::head_sha(&main).await;
        std::fs::write(main.join("index.html"), "later version").unwrap();
        git::git_ok(&main, &["add", "index.html"], "").await.unwrap();
        git::git_commit_ok(&main, &["commit", "-qm", "later version"]).await.unwrap();

        prepare_local_commit(&main, &deploy, &release, &[]).await.unwrap();
        assert_eq!(git::head_sha(&deploy).await, release);
        assert_eq!(std::fs::read_to_string(deploy.join("index.html")).unwrap(), "first version");
        // 缩略图生成器重写已跟踪的图片，只会使发布工作树变脏。
        std::fs::write(deploy.join(thumbnail), "regenerated thumbnail").unwrap();
        assert!(!git::is_clean(&deploy).await);
        assert!(git::is_clean(&main).await);
        assert_eq!(std::fs::read_to_string(main.join(thumbnail)).unwrap(), "committed thumbnail");

        std::fs::write(main.join(thumbnail), "a manual edit").unwrap();
        let site: Site = serde_json::from_value(serde_json::json!({
            "id": "test", "name": "test", "source": "local", "created_at": 0, "updated_at": 0,
        })).unwrap();
        let (changed, generated) = crate::site_runner::dirty_files(&site, &main).await.unwrap();
        assert_eq!(changed, vec![thumbnail]);
        assert!(!generated);
        prepare_local_commit(&main, &deploy, &release, &[]).await.unwrap();
        assert_eq!(std::fs::read_to_string(deploy.join(thumbnail)).unwrap(), "committed thumbnail");
        assert_eq!(std::fs::read_to_string(main.join(thumbnail)).unwrap(), "a manual edit");
    }

    #[tokio::test]
    async fn isolated_build_brings_local_data_and_dependencies_but_not_old_output() {
        use super::*;
        use crate::site_git as git;
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("source");
        let deploy = temp.path().join("deploy-local");
        std::fs::create_dir_all(main.join("data")).unwrap();
        git::git_ok(&main, &["init", "-q", "-b", "main"], "").await.unwrap();
        std::fs::write(main.join(".gitignore"), "/node_modules\n/dist\ndata/snapshot.json\ndeploy/publish.env\n").unwrap();
        std::fs::write(main.join("package.json"), "{}").unwrap();
        std::fs::write(main.join("package-lock.json"), "{\"v\":1}").unwrap();
        std::fs::write(main.join("data/tracked.json"), "1").unwrap();
        git::git_ok(&main, &["add", "-A"], "").await.unwrap();
        git::git_commit_ok(&main, &["commit", "-qm", "i"]).await.unwrap();
        let release = git::head_sha(&main).await;
        // excxh：采集程序写的数据；dzpto：自己装在站点文件夹里的依赖；还有上次构建留下的产物
        for (f, body) in [("data/snapshot.json", "snap"), ("node_modules/postcss/package.json", "{}"), ("dist/index.html", "old"), ("deploy/publish.env", "X=1")] {
            std::fs::create_dir_all(main.join(f).parent().unwrap()).unwrap();
            std::fs::write(main.join(f), body).unwrap();
        }
        let seeded = prepare_local_commit(&main, &deploy, &release, &[PathBuf::from("dist")]).await.unwrap();
        assert_eq!(std::fs::read_to_string(deploy.join("data/snapshot.json")).unwrap(), "snap");
        assert!(deploy.join("node_modules/postcss/package.json").is_file(), "依赖要带上");
        assert!(!deploy.join("dist").exists(), "旧产物不带，免得构建没产出也当成产物");
        assert!(seeded.contains(&"data/snapshot.json".to_string()) && !seeded.iter().any(|s| s.contains("node_modules")));
        assert!(!needs_install(&deploy, Some(&temp.path().join("stamp"))), "链过来的依赖不在构建目录里重装");
        // 改构建目录里的数据不影响站点文件夹；再准备一次照样带上
        std::fs::write(deploy.join("data/snapshot.json"), "changed").unwrap();
        prepare_local_commit(&main, &deploy, &release, &[PathBuf::from("dist")]).await.unwrap();
        assert_eq!(std::fs::read_to_string(main.join("data/snapshot.json")).unwrap(), "snap");
        assert_eq!(std::fs::read_to_string(deploy.join("data/snapshot.json")).unwrap(), "snap");
        assert!(git::is_clean(&main).await);
    }

    #[test]
    fn usage_output_suggests_the_full_command() {
        let out = "退出码 2\nUsage:\n  ./scripts/publish-production.sh prepare\n  ./scripts/publish-production.sh publish --confirm cexqa.com\n  ./scripts/publish-production.sh rollback RELEASE_ID --confirm cexqa.com\n";
        assert_eq!(super::missing_args("./scripts/publish-production.sh publish", out).as_deref(), Some("./scripts/publish-production.sh publish --confirm cexqa.com"));
        assert_eq!(super::missing_args("./scripts/publish-production.sh  publish ", out).as_deref(), Some("./scripts/publish-production.sh publish --confirm cexqa.com"));
        // 占位参数（RELEASE_ID）那一行不算；别的失败不猜
        assert_eq!(super::missing_args("./scripts/publish-production.sh rollback", out), None);
        assert_eq!(super::missing_args("./deploy.sh", "退出码 1\nssh: connect to host x port 22: Connection refused"), None);
        // dexgc 的用法没写 ./
        assert_eq!(super::missing_args("./scripts/publish-production.sh publish", "  scripts/publish-production.sh publish --confirm dexgc.com").as_deref(), Some("./scripts/publish-production.sh publish --confirm dexgc.com"));
    }

    #[test]
    fn a_site_that_cannot_publish_is_known_before_any_work() {
        let dir = tempfile::tempdir().unwrap();
        let conns = crate::conns::ConnStore::new(dir.path()).unwrap();
        let site = |v: serde_json::Value| serde_json::from_value::<crate::sites::Site>(serde_json::json!({"id": "s", "name": "s", "source": "local", "created_at": 0, "updated_at": 0, "deploy": v})).unwrap();
        let vps = site(serde_json::json!({"mode": "vps", "command": "./publish.sh"}));
        assert!(super::deploy_blocker(&vps, &conns).is_some_and(|w| w.starts_with(super::NOT_DEPLOYABLE)));
        // 别的部署方式、Pilot 托管发布都不看这个
        assert_eq!(super::deploy_blocker(&site(serde_json::json!({"mode": "direct"})), &conns), None);
        assert_eq!(super::deploy_blocker(&site(serde_json::json!({"mode": "vps", "command": ""})), &conns), None);
    }

    #[test]
    fn a_publish_script_that_asks_for_its_domain_gets_it() {
        let cmd = "./scripts/publish-production.sh publish";
        let script = "usage() {\n  scripts/publish-production.sh publish --confirm dexgc.com\n  scripts/publish-production.sh vacuum --confirm dexgc.com\n}";
        assert_eq!(super::confirmed_command(cmd, "dexgc.com", script).as_deref(), Some("./scripts/publish-production.sh publish --confirm dexgc.com"));
        // 脚本写的是别的域名、不要求确认、命令已经带了、不是 publish：都不动
        assert_eq!(super::confirmed_command(cmd, "other.com", script), None);
        assert_eq!(super::confirmed_command(cmd, "dexgc.com.au", script), None);
        assert_eq!(super::confirmed_command(cmd, "dexgc.com", "publish) go ;;"), None);
        assert_eq!(super::confirmed_command("./x.sh publish --confirm dexgc.com", "dexgc.com", script), None);
        assert_eq!(super::confirmed_command("./x.sh vacuum", "dexgc.com", script), None);
        assert_eq!(super::confirmed_command(cmd, "", script), None);
    }

    #[test]
    fn noindex_rules_are_per_host_and_keep_existing_headers() {
        let h = super::with_noindex("/*\n  X-Frame-Options: DENY", &["new.example.com".into(), "proj.pages.dev".into()]);
        assert_eq!(h, "/*\n  X-Frame-Options: DENY\nhttps://new.example.com/*\n  X-Robots-Tag: noindex\nhttps://proj.pages.dev/*\n  X-Robots-Tag: noindex\n");
    }

    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_dry_run_that_would_fail_for_real_holds_the_merge() {
        use super::*;
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("sites/s");
        std::fs::create_dir_all(&dir).unwrap();
        let site = serde_json::from_value::<Site>(serde_json::json!({"id": "s", "name": "s", "source": "local", "local_dir": t.path(), "created_at": 0, "updated_at": 0})).unwrap();
        let key = format!("Other users can read this key. Run: chmod 600 '{}/env-x/id_rsa.pem'", std::env::var("HOME").unwrap());
        let dry = |e: &str| format!("发布脚本上传前的检查没过（合并前空跑）：退出码 2\n{e}");
        let save = |r: &[(bool, String)]| {
            let _ = std::fs::remove_file(history_path(&dir));
            for (ok, error) in r {
                push_history(&dir, &DeployRecord { ok: *ok, error: error.clone(), ..Default::default() });
            }
        };
        let root = crate::sites::build_root(&dir);
        let missing = |id: &str| format!("Missing {}/work/{id}/data/snapshot.json", root.display());
        // 从没发布成功过：点名了本机文件就停；只是检出的目录里缺东西，说不准，照旧往下走
        save(&[]);
        assert!(stuck_for_real(&site, &dir, &dry(&key)).unwrap().starts_with(STUCK_HERE));
        assert!(stuck_for_real(&site, &dir, &dry(&missing("a"))).is_none());
        // 一直发布得出去的站，空跑停在哪都只是空跑的限制
        save(&[(true, String::new())]);
        assert!(stuck_for_real(&site, &dir, &dry(&key)).is_none());
        // 上次真发布就停在同一处（检出目录不同不算区别）；停在别处的不算
        save(&[(true, String::new()), (false, format!("发布失败：退出码 1\n{}", missing("b")))]);
        assert!(stuck_for_real(&site, &dir, &dry(&missing("a"))).is_some());
        assert!(stuck_for_real(&site, &dir, &dry("i18n: 6 problem(s)")).is_none());
    }

    #[test]
    fn network_blips_are_told_apart_from_real_upload_errors() {
        assert!(network_blip("上传失败：退出码 1 ✘ [ERROR] The request to Cloudflare's API timed out. This is likely due to network connectivity issues"));
        assert!(network_blip("上传失败：fetch failed") && network_blip("读取项目失败：error sending request for url") && network_blip("read ECONNRESET"));
        assert!(!network_blip("上传失败：退出码 1 ✘ [ERROR] A request to the Cloudflare API failed. Authentication error [code: 10000]"));
        assert!(!network_blip("这个 Cloudflare 连接没有账号 id，请重新连接"));
    }

    #[tokio::test]
    async fn what_a_manual_deploy_shipped_gets_committed_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("pilot-shipped-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let git = |args: &'static [&'static str]| {
            let dir = dir.clone();
            async move { assert!(crate::site_git::git(&dir, args, "").await.unwrap().ok, "{args:?}") }
        };
        git(&["init", "-q"]).await;
        for f in ["src/a.css", "src/later.css", "src/gone.css", "src/fees.json"] {
            std::fs::write(dir.join(f), "old").unwrap();
        }
        git(&["add", "-A"]).await;
        crate::site_git::git_commit_ok(&dir, &["commit", "-qm", "first"]).await.unwrap();

        std::fs::write(dir.join("src/a.css"), "fixed").unwrap();
        std::fs::remove_file(dir.join("src/gone.css")).unwrap();
        std::fs::write(dir.join("src/fees.json"), "rebuilt").unwrap();
        std::fs::write(dir.join("uploads.png"), "untracked").unwrap();
        let started = now() + 100;
        // 上线开始之后才改的
        std::fs::write(dir.join("src/later.css"), "editing").unwrap();
        let later = std::time::SystemTime::now() + Duration::from_secs(200);
        std::fs::File::options().write(true).open(dir.join("src/later.css")).unwrap().set_modified(later).unwrap();

        let dirty = vec!["src/a.css".to_string(), "src/fees.json".into(), "src/gone.css".into(), "src/later.css".into()];
        let files = shipped_files(&dir, dirty, &["fees.json".to_string()], started);
        assert_eq!(files, vec!["src/a.css", "src/gone.css"]);

        // 新建的文章一起提交；文件名里的方括号（Astro 的动态路由）按原样认
        std::fs::write(dir.join("src/[slug].md"), "new page").unwrap();
        let added = vec!["src/[slug].md".to_string()];
        let files: Vec<String> = files.into_iter().chain(added.clone()).collect();
        // 提交不成：新文件恢复成没跟踪的
        assert!(commit_only(&dir, &["nope.md".to_string()], &added, "x").await.is_err());
        assert!(crate::site_git::git_ok(&dir, &["ls-files", "--others"], "").await.unwrap().contains("[slug].md"));

        commit_only(&dir, &files, &added, "提交已上线的改动").await.unwrap();
        let o = crate::site_git::git_ok(&dir, &["show", "--name-status", "--format=%s", "HEAD"], "").await.unwrap();
        assert!(o.starts_with("提交已上线的改动"), "{o}");
        assert!(o.contains("A\tsrc/[slug].md") && o.contains("M\tsrc/a.css") && o.contains("D\tsrc/gone.css"), "{o}");
        assert!(!o.contains("later") && !o.contains("fees") && !o.contains("uploads"), "{o}");
        // 没提交的还留在文件夹里，原样不动
        assert_eq!(std::fs::read_to_string(dir.join("src/later.css")).unwrap(), "editing");
        assert!(!crate::site_git::is_clean(&dir).await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_env_drops_server_only_paths() {
        let env = vec![
            ("DB_PATH".to_string(), "/opt/oaneo/data/oaneo.db".to_string()),
            ("DATA_DIR".to_string(), "/tmp/here".to_string()),
            ("API_PREFIX".to_string(), "/api/v1".to_string()),
            ("BASE_URL".to_string(), "https://oaneo.com".to_string()),
            ("UPLOAD_DIR".to_string(), "uploads".to_string()),
        ];
        // 本机只有 /tmp 这一层
        let (keep, dropped) = drop_server_paths(env, |p| p == Path::new("/") || p == Path::new("/tmp"));
        assert_eq!(dropped, vec!["DB_PATH"]);
        assert_eq!(keep.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), vec!["DATA_DIR", "API_PREFIX", "BASE_URL", "UPLOAD_DIR"]);
    }

    #[test]
    fn html_paths_map_to_pages_urls() {
        assert_eq!(html_to_path("index.html").as_deref(), Some("/"));
        assert_eq!(html_to_path("zh/index.html").as_deref(), Some("/zh/"));
        assert_eq!(html_to_path("about.html").as_deref(), Some("/about"));
        assert_eq!(html_to_path("404.html"), None);
        assert_eq!(html_to_path("zh/404.html"), None);
        assert_eq!(html_to_path("x.css"), None);
    }

    #[test]
    fn only_new_or_changed_pages_are_reported() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        std::fs::create_dir_all(d.join("zh")).unwrap();
        std::fs::write(d.join("index.html"), "a").unwrap();
        std::fs::write(d.join("zh/index.html"), "b").unwrap();
        std::fs::write(d.join("404.html"), "nf").unwrap();
        let first = build_manifest(d);
        assert_eq!(first.len(), 3);
        assert_eq!(
            changed_urls(&Manifest::new(), &first, "x.com"),
            vec!["https://x.com/".to_string(), "https://x.com/zh/".to_string()]
        );
        std::fs::write(d.join("zh/index.html"), "b2").unwrap();
        std::fs::write(d.join("new.html"), "n").unwrap();
        let second = build_manifest(d);
        assert_eq!(
            changed_urls(&first, &second, "x.com"),
            vec!["https://x.com/new".to_string(), "https://x.com/zh/".to_string()]
        );
    }

    #[test]
    fn deployment_url_is_found_in_wrangler_output() {
        let log = "Uploading... (12/12)\n✨ Deployment complete! Take a peek over at https://abc123.gatesor.pages.dev\n";
        assert_eq!(find_pages_url(log), "https://abc123.gatesor.pages.dev");
        assert_eq!(find_pages_url("no url"), "");
    }

    #[test]
    fn install_is_needed_only_when_missing_or_lock_changed() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        assert!(!needs_install(d, None));
        std::fs::write(d.join("package.json"), "{}").unwrap();
        assert!(needs_install(d, None));
        std::fs::create_dir_all(d.join("node_modules")).unwrap();
        assert!(!needs_install(d, None));
        std::fs::write(d.join("package-lock.json"), "v1").unwrap();
        let stamp = d.join("stamp");
        assert!(needs_install(d, Some(&stamp)));
        write_install_stamp(d, &stamp);
        assert!(!needs_install(d, Some(&stamp)));
        std::fs::write(d.join("package-lock.json"), "v2").unwrap();
        assert!(needs_install(d, Some(&stamp)));
    }

    #[test]
    fn half_installed_packages_are_noticed() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("repo/site");
        let put = |f: &str| { let p = d.join(f); std::fs::create_dir_all(p.parent().unwrap()).unwrap(); std::fs::write(p, "{}").unwrap(); };
        put("package.json");
        std::fs::write(d.join("package.json"), r#"{"dependencies":{"astro":"1","@astrojs/rss":"1"},"devDependencies":{"vitest":"1"},"optionalDependencies":{"fsevents":"1"}}"#).unwrap();
        assert!(missing_deps(&d, "").is_empty(), "没装过的走正常安装");
        // cexask：断网装到一半，只有 .pnpm
        put("node_modules/.pnpm/lock.yaml");
        assert_eq!(missing_deps(&d, "").len(), 3);
        put("node_modules/astro/package.json");
        put("node_modules/@astrojs/rss/package.json");
        assert_eq!(missing_deps(&d, "npm ci"), vec!["vitest"]);
        assert!(missing_deps(&d, "npm ci --omit=dev").is_empty());
        // 提到上一层 node_modules 的也算有
        put("../node_modules/vitest/package.json");
        assert!(missing_deps(&d, "npm ci").is_empty());
        // 完整装过还是没有的包不再反复重装；别的包后来缺了照样发现
        std::fs::remove_dir_all(d.join("node_modules/astro")).unwrap();
        assert_eq!(missing_deps(&d, "npm ci"), vec!["astro"]);
        std::fs::write(d.join("node_modules/.pilot-known-missing"), "astro").unwrap();
        assert!(missing_deps(&d, "npm ci").is_empty());
        std::fs::remove_dir_all(d.join("node_modules/@astrojs")).unwrap();
        assert_eq!(missing_deps(&d, "npm ci"), vec!["@astrojs/rss"]);
    }
}
