//! 站点相关的前端命令：导入、识别、设置、构建变量、构建并上线、Pages 部署记录。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::sites::{self, Detected, Site};
use crate::AppState;

fn now() -> u64 {
    crate::now_secs()
}

#[derive(Serialize)]
pub struct ImportPreview {
    pub detected: Detected,
    pub name: String,
    /// 实际要用的代码目录（本地＝所选文件夹；GitHub＝克隆位置）。
    pub dir: String,
}

#[tauri::command]
pub async fn detect_site_folder(path: String) -> Result<ImportPreview, String> {
    let dir = std::fs::canonicalize(path.trim()).map_err(|_| "文件夹不存在".to_string())?;
    if !dir.is_dir() {
        return Err("请选择一个文件夹".into());
    }
    let d = dir.clone();
    let detected = tauri::async_runtime::spawn_blocking(move || sites::detect(&d))
        .await
        .map_err(|e| e.to_string())?;
    Ok(ImportPreview { name: sites::default_name(&detected, &dir), detected, dir: dir.to_string_lossy().into_owned() })
}

/// GitHub 来源：先把仓库克隆到该连接的工作区（与仓库会话共用同一份检出），再识别。
#[tauri::command]
pub async fn detect_site_repo(state: tauri::State<'_, AppState>, conn_id: String, repo: String) -> Result<ImportPreview, String> {
    let conn = state.conns.get(&conn_id)?;
    if conn.kind != "github" {
        return Err("请选择一个 GitHub 连接".into());
    }
    crate::github::parse_repo(&repo)?;
    let token = crate::keychain::get_key(&conn.id)?;
    let dir = crate::github::repo_dir(&conn.skill_dir, &repo)?;
    crate::github::ensure_checkout(&conn.skill_dir, &dir.to_string_lossy(), &token, &conn.login, &conn.account_id).await?;
    let d = dir.clone();
    let detected = tauri::async_runtime::spawn_blocking(move || sites::detect(&d))
        .await
        .map_err(|e| e.to_string())?;
    let mut name = sites::default_name(&detected, &dir);
    if detected.domain.is_empty() {
        name = repo.split('/').nth(1).unwrap_or(&repo).to_string();
    }
    Ok(ImportPreview { detected, name, dir: dir.to_string_lossy().into_owned() })
}

#[tauri::command]
pub async fn list_cf_pages_projects(state: tauri::State<'_, AppState>, conn_id: String) -> Result<Vec<crate::cf::PagesProject>, String> {
    let conn = state.conns.get(&conn_id)?;
    if conn.kind != "cloudflare" {
        return Err("请选择一个 Cloudflare 连接".into());
    }
    let token = crate::keychain::get_key(&conn.id)?;
    crate::cf::list_pages_projects(&token, &conn.account_id).await
}

/// 在 Cloudflare 里找到的部署：哪个连接下的哪个 Pages 项目、怎么部署。
#[derive(serde::Serialize, Clone, Debug)]
pub struct DetectedDeploy {
    pub conn_id: String,
    pub conn_name: String,
    /// pages_git（Pages 绑定了 GitHub：推送到生产分支即上线）| direct（直接上传型 Pages 项目）
    pub mode: String,
    pub project: String,
    pub branch: String,
    /// 项目绑定的 GitHub 仓库（绑定 GitHub 时）
    pub source_repo: String,
    /// 怎么认出来的：domain（自定义域名）| repo（绑定的仓库就是这个站点的仓库）
    pub matched_by: String,
}

/// 这个站点的 GitHub 仓库：GitHub 来源用 repo，本地文件夹看 origin。
fn site_github_repo(site: &crate::sites::Site) -> String {
    if !site.repo.is_empty() {
        return site.repo.clone();
    }
    crate::sites::git_out(std::path::Path::new(&site.local_dir), &["remote", "get-url", "origin"])
        .and_then(|u| crate::sites::github_repo_from_url(&u))
        .unwrap_or_default()
}

/// 每个 Cloudflare 连接下的 Pages 项目（读不到的连接跳过）。
async fn all_pages_projects(conns: &crate::conns::ConnStore) -> Vec<(crate::conns::Connection, Vec<crate::cf::PagesProject>)> {
    let mut out = Vec::new();
    for c in conns.list().into_iter().filter(|c| c.kind == "cloudflare" && !c.account_id.is_empty()) {
        let Ok(token) = crate::keychain::get_key(&c.id) else { continue };
        if let Ok(p) = crate::cf::list_pages_projects(&token, &c.account_id).await {
            out.push((c, p));
        }
    }
    out
}

/// 在这些项目里找这个站点：自定义域名对得上，或者项目绑定的仓库就是这个站点的仓库。
fn match_cf_deploy(all: &[(crate::conns::Connection, Vec<crate::cf::PagesProject>)], site: &crate::sites::Site) -> Option<DetectedDeploy> {
    let bare = site.domain.trim().trim_start_matches("www.").to_ascii_lowercase();
    let repo = site_github_repo(site).to_ascii_lowercase();
    if bare.is_empty() && repo.is_empty() {
        return None;
    }
    for (c, projects) in all {
        let by_domain = projects.iter().find(|p| !bare.is_empty() && p.domains.iter().any(|d| d.trim_start_matches("www.").eq_ignore_ascii_case(&bare)));
        let (p, how) = match by_domain.map(|p| (p, "domain")).or_else(|| projects.iter().find(|p| !repo.is_empty() && p.source_repo.eq_ignore_ascii_case(&repo)).map(|p| (p, "repo"))) {
            Some(x) => x,
            None => continue,
        };
        // 绑定了 GitHub、而且绑的就是这个站点的仓库：推送即上线；否则当直接上传型项目
        let git = p.source_type == "github" && !p.source_repo.is_empty() && p.source_repo.eq_ignore_ascii_case(&repo);
        return Some(DetectedDeploy {
            conn_id: c.id.clone(),
            conn_name: if c.remark.trim().is_empty() { c.name.clone() } else { c.remark.clone() },
            mode: if git { "pages_git".into() } else { "direct".into() },
            project: p.name.clone(),
            branch: if p.production_branch.is_empty() { site.default_branch.clone() } else { p.production_branch.clone() },
            source_repo: p.source_repo.clone(),
            matched_by: how.into(),
        });
    }
    None
}

/// 在 Cloudflare 里识别这个站点的部署（站点设置里「从 Cloudflare 识别」）。
#[tauri::command]
pub async fn detect_cf_deploy(state: tauri::State<'_, AppState>, id: String) -> Result<Option<DetectedDeploy>, String> {
    let site = state.sites.get(&id)?;
    let all = all_pages_projects(&state.conns).await;
    // 匹配时会跑 git 读 origin（阻塞），别占着异步线程
    tauri::async_runtime::spawn_blocking(move || match_cf_deploy(&all, &site)).await.map_err(|e| e.to_string())
}

/// 没配置部署的站点，在 Cloudflare 里按域名 / 仓库识别出来的直接填上（只填没配置的，不改你设过的）。返回填了几个。
#[tauri::command]
pub async fn autodetect_cf_deploys(state: tauri::State<'_, AppState>) -> Result<Vec<String>, String> {
    let mut filled = Vec::new();
    let todo: Vec<crate::sites::Site> = state.sites.list().into_iter().filter(|s| s.deploy.mode == "none" && !s.domain.is_empty()).collect();
    if todo.is_empty() {
        return Ok(filled);
    }
    let all = all_pages_projects(&state.conns).await;
    // 每个站点都要跑一次 git 读 origin：整批放到阻塞线程里做
    let matched: Vec<(crate::sites::Site, DetectedDeploy)> = tauri::async_runtime::spawn_blocking(move || todo.into_iter().filter_map(|s| match_cf_deploy(&all, &s).map(|d| (s, d))).collect())
        .await
        .map_err(|e| e.to_string())?;
    for (site, d) in matched {
        let ok = state.sites.update(&site.id, crate::now_secs(), |s| {
            if s.deploy.mode == "none" {
                s.deploy.mode = d.mode.clone();
                s.deploy.cf_conn_id = d.conn_id.clone();
                s.deploy.project = d.project.clone();
                s.deploy.branch = d.branch.clone();
            }
            Ok(())
        });
        if ok.is_ok() {
            filled.push(format!("{}：Pages 项目 {}（{}）", site.name, d.project, if d.mode == "pages_git" { "绑定 GitHub" } else { "直接上传" }));
        }
    }
    Ok(filled)
}

#[derive(Deserialize)]
pub struct ImportRequest {
    pub source: String,
    #[serde(default)]
    pub local_dir: String,
    #[serde(default)]
    pub gh_conn_id: String,
    #[serde(default)]
    pub repo: String,
    pub name: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub framework: String,
    #[serde(default)]
    pub default_branch: String,
    pub build: sites::BuildConfig,
    pub deploy: sites::DeployConfig,
    /// 识别出的构建变量（如 deploy 脚本里的 GA_MEASUREMENT_ID），导入时写进钥匙串。
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub indexnow_key: String,
}

pub(crate) fn validate(site: &mut Site, state: &AppState) -> Result<(), String> {
    site.name = site.name.trim().to_string();
    if site.name.is_empty() {
        return Err("请填写站点名称".into());
    }
    if site.name.chars().count() > 60 {
        return Err("站点名称最多 60 个字符".into());
    }
    site.domain = sites::normalize_domain(&site.domain)?;
    for c in [&site.build.install, &site.build.build].into_iter().chain(site.build.checks.iter()) {
        sites::check_command(c)?;
    }
    site.build.checks.retain(|c| !c.trim().is_empty());
    site.build.out_dir = site.build.out_dir.trim().trim_start_matches("./").to_string();
    if site.build.out_dir.is_empty() {
        site.build.out_dir = ".".into();
    }
    sites::check_out_dir(&site.build.out_dir)?;
    site.build.root = site.build.root.trim().trim_matches('/').to_string();
    sites::check_root(&site.build.root)?;
    match site.source.as_str() {
        "github" => {
            crate::github::parse_repo(&site.repo)?;
            let c = state.conns.get(&site.gh_conn_id).map_err(|_| "请选择 GitHub 连接".to_string())?;
            if c.kind != "github" {
                return Err("代码来源的连接不是 GitHub".into());
            }
        }
        "local" => {
            let p = Path::new(&site.local_dir);
            if !p.is_absolute() || !p.is_dir() {
                return Err("本地文件夹不存在".into());
            }
        }
        _ => return Err("未知的代码来源".into()),
    }
    if site.default_branch.trim().is_empty() {
        site.default_branch = "main".into();
    }
    if !crate::site_git::safe_branch(site.default_branch.trim()) {
        return Err("默认分支名不合法".into());
    }
    // 「算网站内容的代码文件」清单：依赖、构建 / 部署配置这类永远不能放行的，不能从整份保存里混进来
    if let Some(bad) = site.ops.content_code.iter().find(|p| crate::managed::never_allow(p) || p.contains("..") || p.starts_with('/')) {
        return Err(format!("{bad} 不能算作网站内容文件"));
    }
    site.deploy.env_file = site.deploy.env_file.trim().to_string();
    let f = &site.deploy.env_file;
    if !f.is_empty() && (!f.starts_with('/') || f.contains("..") || f.ends_with('/') || f.chars().any(|c| c.is_control() || c == '\'')) {
        return Err("服务器上的配置文件要写绝对路径，如 /opt/mysite/config/mysite.env".into());
    }
    match site.deploy.mode.as_str() {
        "none" => {}
        "vps" => {
            let c = state.conns.get(&site.deploy.ssh_conn_id).map_err(|_| "请选择部署用的 SSH 连接".to_string())?;
            if c.kind != "ssh" {
                return Err("VPS 部署要选一条远程（SSH）连接".into());
            }
            // 发布命令留空＝Pilot 托管：Pilot 自己配置服务器（nginx、HTTPS）并发布（见 site_vps_host）
            sites::check_command(&site.deploy.command)?;
            site.deploy.command = site.deploy.command.trim().to_string();
        }
        "direct" | "pages_git" | "workers" => {
            let c = state.conns.get(&site.deploy.cf_conn_id).map_err(|_| "请选择 Cloudflare 连接".to_string())?;
            if c.kind != "cloudflare" {
                return Err("部署用的连接不是 Cloudflare".into());
            }
            let p = site.deploy.project.trim().to_ascii_lowercase();
            let ok_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || (site.deploy.mode == "workers" && c == '_');
            if p.is_empty() || !p.chars().all(ok_char) || p.starts_with('-') || p.len() > 63 {
                return Err(if site.deploy.mode == "workers" { "Worker 名称只能用小写字母、数字、- 和 _".into() } else { "Pages 项目名只能用小写字母、数字和连字符".into() });
            }
            site.deploy.project = p;
            if site.deploy.mode == "pages_git" && site.source != "github" && site_github_repo(&site).is_empty() {
                return Err("「Pages 绑定 GitHub」要求站点代码在 GitHub 上：本地文件夹需要有指向 GitHub 的 origin".into());
            }
        }
        _ => return Err("请选择部署方式".into()),
    }
    if site.deploy.branch.trim().is_empty() {
        site.deploy.branch = site.default_branch.clone();
    }
    if !site.data.indexnow_key.is_empty() && !sites::is_indexnow_key(&site.data.indexnow_key) {
        return Err("IndexNow 密钥格式不对（8–128 位字母、数字或连字符）".into());
    }
    if !(1..=5).contains(&site.ops.level) {
        return Err("自动化档位只能是 1–5".into());
    }
    site.ops.whitelist.retain(|w| sites::WHITELIST_KINDS.contains(&w.as_str()));
    site.tags = sites::normalize_tags(&site.tags)?;
    if site.ops.brain == "codex" {
        return Err("无人值守的运营任务不能用 Codex（它没有逐条确认的钩子），请选 Claude、Grok 或 API 服务".into());
    }
    for s in [&site.ops.scan, &site.ops.health, &site.ops.report, &site.ops.review] {
        if !matches!(s.as_str(), "off" | "daily" | "weekly") {
            return Err("任务周期只能是 关闭 / 每天 / 每周".into());
        }
    }
    Ok(())
}

#[tauri::command]
pub fn list_sites(state: tauri::State<'_, AppState>) -> Vec<Site> {
    state.sites.list()
}

#[tauri::command]
pub async fn import_site(state: tauri::State<'_, AppState>, req: ImportRequest) -> Result<Site, String> {
    let t = now();
    let mut site = Site {
        id: String::new(),
        name: req.name,
        domain: req.domain,
        source: req.source,
        gh_conn_id: req.gh_conn_id,
        repo: req.repo.trim().to_string(),
        local_dir: req.local_dir,
        default_branch: req.default_branch,
        framework: req.framework,
        build: req.build,
        deploy: req.deploy,
        data: sites::DataBinding { indexnow_key: req.indexnow_key, ..Default::default() },
        ops: sites::OpsConfig::default(),
        pinned: false,
        tags: Vec::new(),
        origin: String::new(),
        migrate_from: String::new(),
        created_at: t,
        updated_at: t,
    };
    if site.source == "local" {
        site.local_dir = std::fs::canonicalize(&site.local_dir)
            .map_err(|_| "本地文件夹不存在".to_string())?
            .to_string_lossy()
            .into_owned();
        if site.repo.is_empty() {
            let dir = PathBuf::from(&site.local_dir);
            // 跑 git 是阻塞的，放到阻塞线程里
            site.repo = tauri::async_runtime::spawn_blocking(move || sites::git_out(&dir, &["remote", "get-url", "origin"]).and_then(|u| sites::github_repo_from_url(&u)))
                .await
                .map_err(|e| e.to_string())?
                .unwrap_or_default();
        }
    }
    validate(&mut site, &state)?;
    let site = state.sites.insert(site)?;
    let env: Vec<(String, String)> = req.env.into_iter().filter(|(k, _)| sites::check_env_key(k).is_ok()).collect();
    if !env.is_empty() {
        let keys = sites::save_env(&site.id, &env, &[])?;
        return state.sites.update(&site.id, now(), |s| {
            s.build.env_keys = keys;
            Ok(())
        });
    }
    Ok(site)
}

/// 制作站点：建文件夹、写需求记录、git init、登记站点、存定位，
/// 返回站点和第一版对话的第一条消息（前端用它在这个站点里开对话）。
#[derive(Serialize)]
pub struct CreatedSite {
    pub site: Site,
    pub message: String,
}

#[tauri::command]
pub async fn create_site(state: tauri::State<'_, AppState>, mut req: crate::site_make::CreateSiteRequest) -> Result<CreatedSite, String> {
    use crate::site_make as mk;
    // 快速制作可以不填名称：有域名先用域名，否则用占位名，等 AI 起好名字再改（见 apply_profile）
    if req.quick && req.name.trim().is_empty() {
        req.auto_name = true;
        req.name = if req.domain.trim().is_empty() { "新站点".into() } else { req.domain.trim().to_string() };
    }
    if req.name.trim().is_empty() {
        return Err("请填写站点名称".into());
    }
    if req.about.trim().is_empty() {
        return Err("请用一句话说清这是个什么站".into());
    }
    let build = mk::stack_build(&req.stack).ok_or("请选择技术栈")?;
    let parent = Path::new(req.parent_dir.trim());
    // 快速制作没有已有站点可参考时默认放 ~/Sites，第一次用还没有这个文件夹
    if req.quick && parent.is_absolute() && !parent.exists() {
        std::fs::create_dir_all(parent).map_err(|e| format!("建不了文件夹 {}：{e}", parent.display()))?;
    }
    if !parent.is_absolute() || !parent.is_dir() {
        return Err("存放位置不存在".into());
    }
    let domain = sites::normalize_domain(&req.domain)?;
    let taken = |d: &Path| d.exists() && std::fs::read_dir(d).map(|mut d| d.next().is_some()).unwrap_or(true);
    let base = mk::folder_name(&domain, if req.auto_name { "" } else { &req.name });
    let mut dir = parent.join(&base);
    // 快速制作不让你回头改名：重名就自动加序号
    if req.quick {
        let mut n = 2;
        while taken(&dir) && n < 100 {
            dir = parent.join(format!("{base}-{n}"));
            n += 1;
        }
    }
    if taken(&dir) {
        return Err(format!("{} 已经存在且不是空文件夹，换个名字或位置", dir.display()));
    }
    let t = now();
    let mut site = Site {
        id: String::new(),
        name: req.name.trim().to_string(),
        domain,
        source: "local".into(),
        gh_conn_id: String::new(),
        repo: String::new(),
        local_dir: dir.to_string_lossy().into_owned(),
        default_branch: "main".into(),
        framework: req.stack.clone(),
        build,
        deploy: sites::DeployConfig { mode: "none".into(), ..Default::default() },
        data: sites::DataBinding::default(),
        ops: sites::OpsConfig::default(),
        pinned: false,
        tags: Vec::new(),
        origin: "created".into(),
        migrate_from: String::new(),
        created_at: t,
        updated_at: t,
    };
    std::fs::create_dir_all(dir.join(".pilot")).map_err(|e| format!("创建文件夹失败：{e}"))?;
    std::fs::write(dir.join(".pilot/brief.md"), mk::brief_md(&req)).map_err(|e| e.to_string())?;
    let cleanup = |e: String| {
        let _ = std::fs::remove_dir_all(&dir);
        e
    };
    crate::launch_cmds::init_repo(&dir).await.map_err(cleanup)?;
    validate(&mut site, &state).map_err(cleanup)?;
    let site = state.sites.insert(site).map_err(cleanup)?;
    let data = state.sites.data_dir(&site.id);
    // 快速制作的定位只是一句话，记成 AI 的：AI 写回站点资料后用更完整的那份替换
    let by = if req.quick { "ai" } else { "user" };
    let _ = crate::site_stage::save_positioning(&data, &crate::site_stage::Positioning { text: mk::positioning_text(&req).chars().take(1200).collect(), by: by.into(), updated: t });
    if req.quick {
        let _ = std::fs::write(data.join(PROFILE_PENDING), serde_json::json!({ "auto_name": req.auto_name }).to_string());
    }
    Ok(CreatedSite { message: mk::first_message(&req), site })
}

#[derive(Serialize)]
pub struct Standards {
    pub content: &'static str,
    pub visual: &'static str,
}

/// 内置的内容标准和视觉标准全文（制作站点时可以展开看，再写补充要求）。
#[tauri::command]
pub fn site_standards() -> Standards {
    let (content, visual) = crate::site_make::standards();
    Standards { content, visual }
}

/// 快速制作建的站点：等 AI 写回 `.pilot/profile.json`（站点数据目录里的标记，读回一次就删掉）。
const PROFILE_PENDING: &str = "profile-pending.json";

/// 读回 AI 写的站点资料：没填名称的换成 AI 起的名字；定位没被人改过就换成更完整的那份。
fn apply_profile(state: &AppState, site: &Site, code: &Path) -> bool {
    let data = state.sites.data_dir(&site.id);
    let mark = data.join(PROFILE_PENDING);
    let Ok(raw) = std::fs::read(&mark) else { return false };
    let Some(p) = crate::site_make::load_profile(code) else { return false };
    let auto_name = serde_json::from_slice::<serde_json::Value>(&raw).ok().and_then(|v| v["auto_name"].as_bool()).unwrap_or(false);
    let name: String = p.name.trim().chars().take(60).collect();
    if auto_name && !name.is_empty() {
        let _ = state.sites.update(&site.id, now(), |s| {
            s.name = name;
            Ok(())
        });
    }
    crate::site_stage::update_from_ai(&data, &crate::site_make::profile_positioning(&p));
    std::fs::remove_file(mark).is_ok()
}

/// 站点制作的状态：站点约定写了没有、第一版进度、上线前检查（扫构建产物）。
#[derive(Serialize)]
pub struct MakeState {
    pub conventions: bool,
    /// AI 写在 .pilot/todo.json 里、我还没处理的事；None＝AI 还没写这个文件
    pub todos: Option<Vec<crate::site_make::Todo>>,
    /// .env.example 里声明的配置变量（「需要你处理」里对应变量名的输入直接存成配置变量）
    pub config: Vec<crate::site_config::ConfigVar>,
    pub steps: Vec<crate::site_make::MakeStep>,
    pub checks: Vec<crate::site_make::Check>,
    /// 构建产物的时间（index.html 的修改时间，秒）；0＝还没构建
    pub built_at: u64,
    /// 这次读回了 AI 写的站点资料（名称可能变了，前端刷新站点列表）
    pub profile: bool,
}

#[tauri::command]
pub async fn site_make_state(state: tauri::State<'_, AppState>, id: String, full: Option<bool>) -> Result<MakeState, String> {
    use crate::site_make as mk;
    let site = state.sites.get(&id)?;
    let gh = state.conns.get(&site.gh_conn_id).ok();
    let code = crate::site_git::code_dir(&site, gh.as_ref())?;
    let app = site.app_dir(&code);
    // GitHub 来源的「构建并检查」在 <站点数据>/deploy 工作树里构建（见 site_deploy::prepare_github），产物在那里
    let deploy = state.sites.build_dir(&id).join("deploy");
    let built_app = if site.source == "github" && deploy.is_dir() { site.app_dir(&deploy) } else { app.clone() };
    let out = mk::out_dir(&built_app, &site.build.out_dir);
    let commits = if full.unwrap_or(true) && code.join(".git").exists() {
        crate::site_git::git(&code, &["rev-list", "--count", "HEAD"], "").await.map(|o| o.stdout.trim().parse().unwrap_or(0)).unwrap_or(0)
    } else {
        0
    };
    let built_at = crate::static_server::built_at(&out).unwrap_or(0);
    let profile = apply_profile(&state, &site, &code);
    let todos = mk::load_todos(&code);
    let config = crate::site_config::vars(&site, &code);
    // 不要 full：只看站点约定和待办（站点看板每次打开都会问，别去扫整个构建产物）
    if !full.unwrap_or(true) {
        return Ok(MakeState { conventions: mk::has_conventions(&code), todos, config, steps: vec![], checks: vec![], built_at, profile });
    }
    let (steps, mut checks) = tokio::task::spawn_blocking(move || (mk::progress(&app, &code, &built_app, &site.build.out_dir, commits), mk::readiness(&out)))
        .await
        .map_err(|e| e.to_string())?;
    if let Some(t) = &todos {
        if built_at > 0 {
            checks.push(mk::todo_check(t));
        }
    }
    Ok(MakeState { conventions: steps.iter().any(|s| s.key == "conventions" && s.done), todos, config, steps, checks, built_at, profile })
}

/// 「继续制作」的消息：按当前进度列出还没完成的项，带上最新标准。
#[tauri::command]
pub async fn site_continue_message(state: tauri::State<'_, AppState>, id: String) -> Result<String, String> {
    use crate::site_make as mk;
    let site = state.sites.get(&id)?;
    let code = crate::site_git::code_dir(&site, state.conns.get(&site.gh_conn_id).ok().as_ref())?;
    let commits = crate::site_git::git(&code, &["rev-list", "--count", "HEAD"], "").await.map(|o| o.stdout.trim().parse().unwrap_or(0)).unwrap_or(0);
    let deploy = state.sites.build_dir(&id).join("deploy");
    let built_app = if site.source == "github" && deploy.is_dir() { site.app_dir(&deploy) } else { site.app_dir(&code) };
    let steps = mk::progress(&site.app_dir(&code), &code, &built_app, &site.build.out_dir, commits);
    let pending: Vec<&str> = steps.iter().filter(|s| !s.done).map(|s| s.label).collect();
    Ok(mk::continue_message(&pending, &site.framework))
}

/// 把文件夹移到废纸篓（可恢复），不直接删。
fn move_to_trash(p: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSFileManager, NSString, NSURL};
        let url = NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy()));
        NSFileManager::defaultManager()
            .trashItemAtURL_resultingItemURL_error(&url, None)
            .map_err(|e| format!("移到废纸篓失败：{}", e.localizedDescription()))
    }
    #[cfg(target_os = "windows")]
    {
        let path = p.to_string_lossy().replace('\'', "''");
        let script = format!("Add-Type -AssemblyName Microsoft.VisualBasic; [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteDirectory('{path}', 'OnlyErrorDialogs', 'SendToRecycleBin')");
        let ok = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &script]).status().map(|s| s.success()).unwrap_or(false);
        if ok { Ok(()) } else { Err("移到回收站失败".into()) }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let ok = std::process::Command::new("gio").args(["trash", &p.to_string_lossy()]).status().map(|s| s.success()).unwrap_or(false);
        if ok { Ok(()) } else { Err("移到废纸篓失败（需要 gio）".into()) }
    }
}

/// 放弃一个在 Pilot 里制作的站点：文件夹移到废纸篓，再从 Pilot 移除。只对「在 Pilot 里制作的本地站点」开放——
/// 导入的站点是用户自己的代码，只能「移除」不能删文件夹。
#[tauri::command]
pub fn discard_made_site(state: tauri::State<'_, AppState>, id: String) -> Result<(), String> {
    let site = state.sites.get(&id)?;
    if site.origin != "created" || site.source != "local" {
        return Err("只有在 Pilot 里制作的站点才能连文件夹一起删除".into());
    }
    if state.site_jobs.running(&id) {
        return Err("站点有任务正在运行，请先停止".into());
    }
    let conv = format!("site:{id}");
    if state.convos.list().iter().any(|c| c.conn_id == conv && c.status == "running") {
        return Err("站点下有对话正在运行，请先停止".into());
    }
    let dir = Path::new(&site.local_dir);
    if dir.is_dir() {
        move_to_trash(dir)?;
    }
    remove_site(state, id)
}

/// 让 AI 把需要我处理的事整理成 .pilot/todo.json 的消息（老一点的站点，AI 只在汇报里写了）。
#[tauri::command]
pub fn site_todo_request_message() -> String {
    format!("请把需要我处理的事（要我提供的信息、要我做的决定、你能做但要我点头的事）整理写进 `.pilot/todo.json`，只改这个文件，提交一次。\n\n{}", crate::site_make::TODO_SPEC)
}

/// 看板上把一条待办标成「已处理 / 不需要」：直接从 .pilot/todo.json 里删掉（AI 下次读到的就是剩下的）。
#[tauri::command]
pub fn site_todo_handled(state: tauri::State<'_, AppState>, id: String, todo_id: String) -> Result<(), String> {
    let site = state.sites.get(&id)?;
    let code = crate::site_git::code_dir(&site, state.conns.get(&site.gh_conn_id).ok().as_ref())?;
    crate::site_make::remove_todo(&code, &todo_id).map(|_| ())
}

/// 站点配置变量：.env.example 里声明的 + Pilot 里手动加的、哪些还没填、同步到哪、有没有改动没同步。不返回值。
#[tauri::command]
pub fn site_config_state(state: tauri::State<'_, AppState>, id: String) -> Result<crate::site_config::ConfigState, String> {
    let site = state.sites.get(&id)?;
    let code = crate::site_git::code_dir(&site, state.conns.get(&site.gh_conn_id).ok().as_ref())?;
    Ok(crate::site_config::state(&site, &code, &state.sites.data_dir(&id)))
}

/// 把配置变量同步到部署目标（Pages 环境变量 / Worker 密钥 / 服务器 env 文件）。
#[tauri::command]
pub async fn site_config_sync(state: tauri::State<'_, AppState>, id: String) -> Result<String, String> {
    let site = state.sites.get(&id)?;
    let code = crate::site_git::code_dir(&site, state.conns.get(&site.gh_conn_id).ok().as_ref())?;
    crate::site_config::sync(&site, &state.conns, &code, &state.sites.data_dir(&id)).await
}

/// 从线上读取配置变量：服务器上的 env 文件、Pages 环境变量、Worker 绑定。只填 Pilot 里还没有的值，
/// 两边不一样的保留 Pilot 的；Cloudflare 的密钥读不到值，只记下「线上已有」。
#[tauri::command]
pub async fn site_config_pull(state: tauri::State<'_, AppState>, id: String) -> Result<ConfigPulled, String> {
    let site = state.sites.get(&id)?;
    let code = crate::site_git::code_dir(&site, state.conns.get(&site.gh_conn_id).ok().as_ref())?;
    let pulled = crate::site_config::pull(&site, &state.conns, &code).await?;
    let site = if pulled.fill.is_empty() {
        site
    } else {
        let keys = sites::save_env(&id, &pulled.fill, &[])?;
        state.sites.update(&id, now(), |s| {
            s.build.env_keys = keys;
            Ok(())
        })?
    };
    let message = crate::site_config::record_pull(&site, &code, &state.sites.data_dir(&id), &pulled)?;
    Ok(ConfigPulled { message, site })
}

/// 只把一个配置变量同步到部署目标。
#[tauri::command]
pub async fn site_config_sync_one(state: tauri::State<'_, AppState>, id: String, key: String) -> Result<String, String> {
    let site = state.sites.get(&id)?;
    let code = crate::site_git::code_dir(&site, state.conns.get(&site.gh_conn_id).ok().as_ref())?;
    crate::site_config::sync_one(&site, &state.conns, &code, &state.sites.data_dir(&id), &key).await
}

/// 配置变量卡上点「显示」：取一个已填变量在 Pilot 里存的值（只给界面看，不进日志、不给 AI）。
#[tauri::command]
pub fn site_config_reveal(state: tauri::State<'_, AppState>, id: String, key: String) -> Result<String, String> {
    let site = state.sites.get(&id)?;
    if !site.build.env_keys.contains(&key) {
        return Err(format!("{key} 还没有值"));
    }
    sites::load_env(&id).into_iter().find(|(k, _)| k == &key).map(|(_, v)| v).ok_or_else(|| format!("钥匙串里没找到 {key} 的值"))
}

#[derive(Serialize)]
pub struct ConfigPulled {
    message: String,
    site: Site,
}

/// 保存站点设置。代码来源（source / 仓库 / 文件夹）在导入后不可改，只能删掉重导。
#[tauri::command]
pub fn save_site(state: tauri::State<'_, AppState>, site: Site) -> Result<Site, String> {
    let current = state.sites.get(&site.id)?;
    let mut next = site;
    next.source = current.source.clone();
    next.repo = if current.source == "github" { current.repo.clone() } else { next.repo };
    // 档位只由托管方案决定（见 managed_cmds::sync），界面上没有改它的地方：整份保存里带来的档位不接受
    next.ops.level = current.ops.level;
    next.local_dir = current.local_dir.clone();
    next.build.env_keys = current.build.env_keys.clone();
    // 来源（created / migrating / migrated / 导入）只由建站、迁移流程改，设置里存不动：
    // 前端要是把导入的站点传成 created，「放弃站点」就会把用户自己的文件夹扔进废纸篓。
    // 迁移中不能填正式域名，不然预览上线会把线上域名切过来。
    next.origin = current.origin.clone();
    next.migrate_from = current.migrate_from.clone();
    if current.origin == "migrating" && !next.domain.trim().is_empty() {
        return Err("这个站点还在改版：正式域名会在「切换到新站」时自动填上，现在先留空".into());
    }
    validate(&mut next, &state)?;
    state.sites.update(&current.id, now(), move |s| {
        *s = next;
        Ok(())
    })
}

#[tauri::command]
pub fn remove_site(state: tauri::State<'_, AppState>, id: String) -> Result<(), String> {
    if state.site_jobs.running(&id) {
        return Err("站点有任务正在运行，请先停止".into());
    }
    let conv_id = format!("site:{id}");
    if state.convos.list().iter().any(|c| c.conn_id == conv_id && c.status == "running") {
        return Err("站点下有对话正在运行，请先停止".into());
    }
    state.sites.remove(&id)?;
    sites::delete_env(&id);
    let _ = state.convos.remove_by_conn_id(&conv_id);
    Ok(())
}

/// 下线并删除：把站从网上撤下来（迁移站点先恢复域名；Cloudflare Pages 解除自定义域名、删掉指向它的 CNAME、删除项目），
/// 再从 Pilot 移除；`trash_folder` 时本地文件夹移到废纸篓。返回做了什么、还有什么要你自己处理。
#[tauri::command]
pub async fn site_takedown(state: tauri::State<'_, AppState>, id: String, trash_folder: bool) -> Result<Vec<String>, String> {
    let site = state.sites.get(&id)?;
    if state.site_jobs.running(&id) {
        return Err("站点有任务正在运行，请先停止".into());
    }
    let conv_id = format!("site:{id}");
    if state.convos.list().iter().any(|c| c.conn_id == conv_id && c.status == "running") {
        return Err("站点下有对话正在运行，请先停止".into());
    }
    let mut notes = Vec::new();
    if matches!(site.origin.as_str(), "migrating" | "migrated") {
        notes.extend(crate::migrate_cmds::takedown_migration(&state, &site).await?);
    }
    match site.deploy.mode.as_str() {
        "direct" | "pages_git" if !site.deploy.project.is_empty() => {
            let cf = state.conns.get(&site.deploy.cf_conn_id).map_err(|_| "站点的 Cloudflare 连接不存在，没法下线：先在设置里选好连接".to_string())?;
            let token = crate::keychain::get_key(&cf.id)?;
            let project = site.deploy.project.clone();
            let target = format!("{project}.pages.dev");
            for d in crate::cf::list_pages_domains(&token, &cf.account_id, &project).await.unwrap_or_default() {
                let _ = crate::cf::delete_pages_domain(&token, &cf.account_id, &project, &d).await;
                // 只删指向这个项目的 CNAME，别的记录不碰
                for c in state.conns.list().into_iter().filter(|c| c.kind == "cloudflare") {
                    let Ok(t) = crate::keychain::get_key(&c.id) else { continue };
                    let Ok(Some(z)) = crate::cf::zone_for(&t, &d).await else { continue };
                    for r in crate::cf::all_dns_records(&t, &z.id).await.unwrap_or_default() {
                        if r.name.eq_ignore_ascii_case(&d) && r.kind == "CNAME" && r.content.trim_end_matches('.').eq_ignore_ascii_case(&target) {
                            let _ = crate::cf::delete_dns_record(&t, &z.id, &r.id).await;
                        }
                    }
                    break;
                }
                notes.push(format!("{d} 不再指向这个站"));
            }
            crate::cf::delete_pages_project(&token, &cf.account_id, &project).await?;
            notes.push(format!("删除了 Cloudflare Pages 项目 {project}（{target} 打不开了）"));
        }
        "workers" if !site.deploy.project.is_empty() => notes.push(format!("Cloudflare Workers 上的 {} Pilot 还不能替你删：到 Cloudflare 后台 → Workers 和 Pages 里删掉它", site.deploy.project)),
        "vps" => notes.push("服务器上的网站文件和配置 Pilot 还不能替你删：登录服务器手动删掉".into()),
        _ => {}
    }
    state.sites.remove(&id)?;
    sites::delete_env(&id);
    let _ = state.convos.remove_by_conn_id(&conv_id);
    if trash_folder && site.source == "local" && !site.local_dir.is_empty() {
        let p = std::path::PathBuf::from(&site.local_dir);
        if p.is_dir() {
            match move_to_trash(&p) {
                Ok(()) => notes.push(format!("文件夹 {} 移到了废纸篓", site.local_dir)),
                Err(e) => notes.push(format!("文件夹没移成：{e}")),
            }
        }
    }
    notes.push(format!("已从 Pilot 移除「{}」", site.name));
    Ok(notes)
}

#[tauri::command]
pub fn site_env_keys(state: tauri::State<'_, AppState>, id: String) -> Result<Vec<String>, String> {
    state.sites.get(&id)?;
    let mut keys: Vec<String> = sites::load_env(&id).into_iter().map(|(k, _)| k).collect();
    keys.sort();
    Ok(keys)
}

#[tauri::command]
pub fn set_site_env(
    state: tauri::State<'_, AppState>,
    id: String,
    set: Vec<(String, String)>,
    remove: Vec<String>,
) -> Result<Site, String> {
    state.sites.get(&id)?;
    let keys = sites::save_env(&id, &set, &remove)?;
    state.sites.update(&id, now(), |s| {
        s.build.env_keys = keys;
        Ok(())
    })
}

#[derive(Serialize)]
pub struct SiteStatus {
    pub code_dir: String,
    pub exists: bool,
    pub git: bool,
    pub branch: String,
    pub dirty: bool,
    pub head: String,
    pub head_subject: String,
    pub job: Option<crate::site_jobs::JobState>,
    pub last_deploy: Option<crate::site_deploy::DeployRecord>,
    /// 文件夹里有没上线的改动（见 `undeployed`）：站点对话里的「构建并上线」卡片看它
    pub undeployed: bool,
    /// 文件夹最近一次改动的时间（秒）：最新提交和未提交文件里较晚的那个。没用 Pilot 上线过的站点，
    /// 卡片只认这次对话开始之后的改动（对话之前的改动多半已经用别的方式上线了）
    pub changed_at: u64,
}

/// 站点文件夹里有没有还没上线的改动：没成功上线过；当前提交不是上次成功上线的那一版；
/// 或者有未提交的改动、而且是上次上线开始之后才改的——上次上线把未提交的改动一起传上去了的，不算。
/// 没用 Pilot 上线过的导入站点多半已经用别的方式上线了：只有未提交的改动、或加进 Pilot 之后的新提交才算（`since`＝加进 Pilot 的时间）。
async fn undeployed(dir: &std::path::Path, dirty: bool, head: &str, history: &[crate::site_deploy::DeployRecord], since: u64) -> bool {
    // 「补验证文件」是原样重传上次的构建产物，不代表文件夹现在的样子
    let Some(r) = history.iter().find(|r| r.ok && r.trigger != "files") else {
        if dirty || head.is_empty() {
            return true;
        }
        let t = crate::site_git::git_ok(dir, &["log", "-1", "--format=%ct"], "").await.ok();
        return t.and_then(|t| t.trim().parse::<u64>().ok()).is_none_or(|t| t >= since);
    };
    if !head.is_empty() && head != r.commit {
        return true;
    }
    if !dirty {
        return false;
    }
    if !r.dirty {
        return true;
    }
    let Ok(o) = crate::site_git::git(dir, &["diff", "--name-only", "HEAD"], "").await else { return true };
    o.stdout.lines().map(str::trim).filter(|l| !l.is_empty()).any(|f| crate::site_git::changed_since(dir, f, r.ts))
}

/// VPS 站点在 Pilot 外面发布过（站点自己的发布脚本、别的会话）：服务器不报当前是哪一版，Pilot 只认得自己的上线记录。
/// 拿上次上线之后这几次提交改过的静态文件（样式、脚本、图片），和线上同一个文件逐字节比：都是最新提交的样子，就是已经上线了。
/// 没改静态文件、取不到、对不上：判断不了，照旧算没上线（只在有证据时放过）。结果按（文件夹，提交）记 10 分钟
async fn vps_serves_head(dir: &std::path::Path, domain: &str, last: &str, head: &str) -> bool {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (u64, bool)>>> = std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(Default::default);
    let key = format!("{}|{last}|{head}", dir.display());
    let now = crate::now_secs();
    if let Some((at, v)) = seen.lock().unwrap().get(&key).copied() {
        if now < at + 600 {
            return v;
        }
    }
    let v = vps_serves_head_now(dir, domain, last, head).await;
    seen.lock().unwrap().insert(key, (now, v));
    v
}

async fn vps_serves_head_now(dir: &std::path::Path, domain: &str, last: &str, head: &str) -> bool {
    let domain = domain.trim();
    if domain.is_empty() || last.is_empty() || head.is_empty() {
        return false;
    }
    let Ok(names) = crate::site_git::git_ok(dir, &["diff", "--name-only", &format!("{last}..{head}")], "").await else { return false };
    let Ok(client) = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).user_agent("Mozilla/5.0 (compatible; CligcPilot/1.0)").build() else { return false };
    let mut checked = 0;
    for f in names.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let urls = static_urls(f);
        if urls.is_empty() {
            continue;
        }
        // 删掉的文件、这几次提交改完又改回去的文件：说明不了什么
        let Some(new) = show_bytes(dir, head, f).await else { continue };
        if show_bytes(dir, last, f).await.as_deref() == Some(new.as_slice()) {
            continue;
        }
        let mut matched = false;
        for u in &urls {
            let url = format!("https://{domain}{u}?_pv={}", crate::now_secs());
            let Ok(r) = client.get(&url).send().await else { continue };
            if r.status().is_success() && r.bytes().await.is_ok_and(|b| b.as_ref() == new.as_slice()) {
                matched = true;
                break;
            }
        }
        if !matched {
            return false;
        }
        checked += 1;
        if checked >= 6 {
            break;
        }
    }
    checked > 0
}

/// 仓库里的静态文件在线上的地址：…/static/x → /static/x；public/x → /x；根目录的 static/x 两种都试
fn static_urls(path: &str) -> Vec<String> {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if !matches!(ext.as_str(), "css" | "js" | "mjs" | "svg" | "png" | "jpg" | "jpeg" | "webp" | "avif" | "gif" | "ico" | "woff2" | "webmanifest") {
        return Vec::new();
    }
    let mut v: Vec<String> = Vec::new();
    if let Some(rest) = path.strip_prefix("static/") {
        v.push(format!("/{rest}"));
        v.push(format!("/static/{rest}"));
    } else if let Some(i) = path.find("/static/") {
        v.push(path[i..].to_string());
    }
    if let Some(rest) = path.strip_prefix("public/") {
        v.push(format!("/{rest}"));
    } else if let Some(i) = path.find("/public/") {
        v.push(format!("/{}", &path[i + "/public/".len()..]));
    }
    v
}

/// 某个提交里一个文件的原始内容（图片这类二进制也行）
async fn show_bytes(dir: &std::path::Path, rev: &str, path: &str) -> Option<Vec<u8>> {
    let o = tokio::process::Command::new("git").arg("-C").arg(dir).arg("show").arg(format!("{rev}:{path}")).output().await.ok()?;
    o.status.success().then_some(o.stdout)
}

/// 最新提交的时间和未提交文件的修改时间里较晚的那个（秒）
async fn changed_at(dir: &std::path::Path, dirty: bool) -> u64 {
    let mut t = crate::site_git::git_ok(dir, &["log", "-1", "--format=%ct"], "").await.ok().and_then(|t| t.trim().parse::<u64>().ok()).unwrap_or(0);
    if dirty {
        // 改过的已跟踪文件 + 新文件，都只要纯路径（git() 会去掉输出两头的空白，status --porcelain 的第一行会错位）
        let tracked = crate::site_git::git(dir, &["diff", "--name-only", "HEAD"], "").await.map(|o| o.stdout).unwrap_or_default();
        let untracked = crate::site_git::git(dir, &["ls-files", "--others", "--exclude-standard"], "").await.map(|o| o.stdout).unwrap_or_default();
        for f in tracked.lines().chain(untracked.lines()).map(str::trim).filter(|f| !f.is_empty()) {
            let p = dir.join(f);
            let m = std::fs::metadata(&p).or_else(|_| std::fs::metadata(p.parent().unwrap_or(dir)));
            if let Some(s) = m.and_then(|m| m.modified()).ok().and_then(|x| x.duration_since(std::time::UNIX_EPOCH).ok()) {
                t = t.max(s.as_secs());
            }
        }
    }
    t
}

/// 文件夹里新建、还没进 git 的文件（上线确认框里列出来）
#[tauri::command]
pub async fn site_new_files(state: tauri::State<'_, AppState>, id: String) -> Result<crate::new_files::NewFiles, String> {
    let site = state.sites.get(&id)?;
    let dir = PathBuf::from(&site.local_dir);
    if site.source != "local" || !dir.join(".git").exists() {
        return Ok(Default::default());
    }
    Ok(crate::new_files::new_files(&site, &dir).await)
}

#[tauri::command]
pub async fn site_status(state: tauri::State<'_, AppState>, id: String) -> Result<SiteStatus, String> {
    let site = state.sites.get(&id)?;
    let gh = state.conns.get(&site.gh_conn_id).ok();
    let dir = match site.source.as_str() {
        "github" => gh.as_ref().map(|g| crate::github::repo_dir(&g.skill_dir, &site.repo)).transpose()?.unwrap_or_default(),
        _ => PathBuf::from(&site.local_dir),
    };
    let git = dir.join(".git").exists();
    let (branch, dirty, head, head_subject) = if git {
        (
            crate::site_git::current_branch(&dir).await,
            !crate::site_git::is_clean(&dir).await,
            crate::site_git::head_sha(&dir).await,
            crate::site_git::head_subject(&dir).await,
        )
    } else {
        Default::default()
    };
    let site_dir = state.sites.data_dir(&id);
    let history = crate::site_deploy::load_history(&site_dir);
    // 在 Pilot 里从零做的站点没上线过就是没上线过
    let since = if site.origin == "created" { 0 } else { site.created_at };
    // 只有构建脚本自动重写的数据文件变了（上次在这里构建时写的）不算没上线的改动
    let real_dirty = dirty && !crate::site_runner::dirty_files(&site, &dir).await.is_some_and(|(_, generated)| generated);
    // 推送到 GitHub 就上线的站点在 Pilot 里没有上线记录：有没提交的改动或没推的提交才算没上线
    let mut undeployed = git && if git_deploys(&site) { real_dirty || crate::site_git::ahead_of_origin(&dir, &site.default_branch).await } else { undeployed(&dir, real_dirty, &head, &history, since).await };
    // VPS 站点在外面发布过：线上的静态文件已经是最新提交的样子，就不算没上线（见 vps_serves_head）
    if undeployed && !real_dirty && site.deploy.mode == "vps" {
        if let Some(last) = history.iter().find(|r| r.ok && r.trigger != "files") {
            if !head.is_empty() && head != last.commit && vps_serves_head(&dir, &site.domain, &last.commit, &head).await {
                undeployed = false;
            }
        }
    }
    let changed_at = if undeployed { changed_at(&dir, real_dirty).await } else { 0 };
    Ok(SiteStatus {
        code_dir: dir.to_string_lossy().into_owned(),
        exists: dir.is_dir(),
        git,
        branch,
        dirty,
        head,
        head_subject,
        job: state.site_jobs.snapshot(&id),
        last_deploy: history.into_iter().next(),
        undeployed,
        changed_at,
    })
}

#[tauri::command]
pub fn site_deploys(state: tauri::State<'_, AppState>, id: String) -> Result<Vec<crate::site_deploy::DeployRecord>, String> {
    state.sites.get(&id)?;
    Ok(crate::site_deploy::load_history(&state.sites.data_dir(&id)))
}

#[tauri::command]
pub fn site_job(state: tauri::State<'_, AppState>, id: String) -> Option<crate::site_jobs::JobState> {
    state.site_jobs.snapshot(&id)
}

#[tauri::command]
pub fn cancel_site_job(state: tauri::State<'_, AppState>, id: String) -> bool {
    state.site_jobs.cancel(&id)
}

/// 构建并上线（后台作业，立即返回作业 id；进度走 site-job 事件）。
#[tauri::command]
pub fn deploy_site(app: tauri::AppHandle, state: tauri::State<'_, AppState>, id: String) -> Result<String, String> {
    start_deploy(app, &state, id)
}

/// 已经提交、但还没上线的站点（「全部站点」上的「全部上线」用）：
/// 由 Pilot 直接上传部署（direct / workers / vps）、用 Pilot 成功上线过、现在没有作业在跑，
/// 主分支最新提交不是上次成功上线的那一版。文件夹里有未提交改动的不算（不替你把改到一半的东西传上去）。
/// GitHub 来源的看远端生产分支（Pilot 上线时也是拉远端最新的）。
/// 在 Pilot 外面部署过最新版的不算（`deployed_outside`），Pilot 的上线记录里看不到这种部署。
#[derive(Serialize)]
pub struct PendingDeploy {
    pub id: String,
    pub name: String,
    /// 最新提交的说明（本地来源；GitHub 来源为空）
    pub subject: String,
}

#[tauri::command]
pub async fn undeployed_sites(state: tauri::State<'_, AppState>) -> Result<Vec<PendingDeploy>, String> {
    let mut out = Vec::new();
    for site in state.sites.list() {
        if !matches!(site.deploy.mode.as_str(), "direct" | "workers" | "vps") || state.site_jobs.running(&site.id) || bulk().lock().unwrap().queued(&site.id) {
            continue;
        }
        let history = crate::site_deploy::load_history(&state.sites.data_dir(&site.id));
        let Some(last) = history.iter().find(|r| r.ok && r.trigger != "files") else { continue };
        let (head, subject, head_time) = match site.source.as_str() {
            "local" => {
                let dir = PathBuf::from(&site.local_dir);
                // 有新建了没提交的页面也不算干净：上线会带上它们，要单独点上线、在确认框里看过
                if !dir.join(".git").exists() || !crate::site_git::is_clean(&dir).await || !crate::new_files::new_files(&site, &dir).await.site.is_empty() {
                    continue;
                }
                (crate::site_git::head_sha(&dir).await, crate::site_git::head_subject(&dir).await, crate::site_git::head_time(&dir).await)
            }
            "github" => {
                let Ok(gh) = state.conns.get(&site.gh_conn_id) else { continue };
                let Ok(token) = crate::keychain::get_key(&gh.id) else { continue };
                let Ok(dir) = crate::github::repo_dir(&gh.skill_dir, &site.repo) else { continue };
                // 上线记录记的是部署分支（没设就是默认分支）的提交：比的也要是同一条分支
                let branch = if site.deploy.branch.trim().is_empty() { site.default_branch.as_str() } else { site.deploy.branch.trim() };
                let r = crate::site_git::git_ok(&dir, &["ls-remote", "origin", &format!("refs/heads/{branch}")], &token).await.unwrap_or_default();
                (r.split_whitespace().next().unwrap_or("").to_string(), String::new(), 0)
            }
            _ => continue,
        };
        if !head.is_empty() && head != last.commit {
            // 只查看上去没上线的站点；查不到（没网、没权限）就还按没上线算
            let pilot_until = history.iter().map(|r| r.ts + r.duration).max().unwrap_or(0);
            let prev_time = if site.source == "local" { crate::site_git::parent_time(std::path::Path::new(&site.local_dir)).await } else { 0 };
            let outside = if site.deploy.mode == "vps" {
                // 服务器不报版本：拿改过的静态文件和线上比（见 vps_serves_head）
                site.source == "local" && vps_serves_head(std::path::Path::new(&site.local_dir), &site.domain, &last.commit, &head).await
            } else {
                deployed_outside(&cf_deployments(&state, &site).await.unwrap_or_default(), &head, head_time, prev_time, pilot_until)
            };
            if !outside {
                out.push(PendingDeploy { id: site.id.clone(), name: site.name.clone(), subject });
            }
        }
    }
    Ok(out)
}

/// Workers 上传可以比最新提交早这么多（秒）还算是这次提交的：部署脚本写进仓库的文件（IndexNow 记录、种子数据、
/// 版本号）要部署完才能提交，「先部署、后提交」差个几十秒到几分钟。上传还得晚于上一次提交，不然是更早的版本。
const DEPLOY_BEFORE_COMMIT_GRACE: u64 = 10 * 60;

/// 最新提交是不是已经在 Pilot 外面部署上去了（项目自己的部署脚本、命令行）。
/// 只看 Cloudflare 上最新的那次生产部署，它要晚于 Pilot 最后一次上线的结束时间（否则是 Pilot 自己传的，
/// 比如验收没过的版本）。Pages 部署带提交号，直接比；Workers 没有提交号，按时间：上传不早于最新提交，
/// 或早不过 `DEPLOY_BEFORE_COMMIT_GRACE` 且晚于上一次提交（`prev_time`），回滚和改密钥不算上传。
fn deployed_outside(deps: &[crate::cf::PagesDeployment], head: &str, head_time: u64, prev_time: u64, pilot_until: u64) -> bool {
    let at = |d: &crate::cf::PagesDeployment| chrono::DateTime::parse_from_rfc3339(&d.created_on).map(|t| t.timestamp().max(0) as u64).unwrap_or(0);
    let Some(d) = deps.iter().filter(|d| d.environment == "production" && d.status == "success").max_by_key(|d| at(d)) else { return false };
    if at(d) <= pilot_until {
        return false;
    }
    if d.commit.is_empty() {
        let t = at(d);
        matches!(d.trigger.as_str(), "deployment" | "ad_hoc") && head_time > 0 && (t >= head_time || (t + DEPLOY_BEFORE_COMMIT_GRACE >= head_time && t > prev_time))
    } else {
        head.starts_with(&d.commit)
    }
}

/// 「全部上线」的进度：这一批有哪些站点、做到第几个、各自成没成。界面上按钮换成「正在上线 3/14」。
#[derive(Serialize, Clone, Default)]
pub struct BulkDeploy {
    /// (站点 id, 站点名)，按上线顺序
    pub sites: Vec<(String, String)>,
    /// 正在上线的是第几个（从 0 数）；等于 sites.len() 表示这一批做完了
    pub at: usize,
    /// 上线失败或没开起来的站点名
    pub failed: Vec<String>,
    /// 这一批做完的时间（秒）；界面上过一会儿就不再显示结果
    pub finished_at: u64,
}

impl BulkDeploy {
    /// 还没轮到或正在上线：这些站点不再列进「有改动没上线」
    fn queued(&self, id: &str) -> bool {
        self.sites.iter().skip(self.at).any(|(s, _)| s == id)
    }
}

fn bulk() -> &'static std::sync::Mutex<BulkDeploy> {
    static B: std::sync::OnceLock<std::sync::Mutex<BulkDeploy>> = std::sync::OnceLock::new();
    B.get_or_init(Default::default)
}

#[tauri::command]
pub fn deploy_many_status() -> BulkDeploy {
    bulk().lock().unwrap().clone()
}

/// 「全部上线」：按顺序一个个构建并上线（等上一个跑完再开下一个，不让几个站点同时构建），每个照常线上验收。
/// 中途有站点开不了作业（比如正在跑别的）就记为失败、跳过它。上一批还没做完时不接新的。返回排上的站点数。
#[tauri::command]
pub fn deploy_many(app: tauri::AppHandle, state: tauri::State<'_, AppState>, ids: Vec<String>) -> Result<usize, String> {
    {
        let mut b = bulk().lock().unwrap();
        if b.at < b.sites.len() {
            return Err(format!("上一批还在上线（{}/{}），做完再点", b.at + 1, b.sites.len()));
        }
        let sites: Vec<(String, String)> = ids.iter().filter_map(|id| state.sites.get(id).ok().map(|s| (s.id, s.name))).collect();
        *b = BulkDeploy { sites, at: 0, failed: Vec::new(), finished_at: 0 };
    }
    let n = bulk().lock().unwrap().sites.len();
    tauri::async_runtime::spawn(async move {
        use tauri::Manager;
        let state = app.state::<AppState>();
        let sites = bulk().lock().unwrap().sites.clone();
        for (i, (id, name)) in sites.into_iter().enumerate() {
            bulk().lock().unwrap().at = i;
            let ok = match start_deploy(app.clone(), &state, id.clone()) {
                Ok(_) => {
                    while state.site_jobs.running(&id) {
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    }
                    crate::site_deploy::load_history(&state.sites.data_dir(&id)).first().is_some_and(|r| r.ok)
                }
                Err(_) => false,
            };
            if !ok {
                bulk().lock().unwrap().failed.push(name);
            }
        }
        let mut b = bulk().lock().unwrap();
        b.at = b.sites.len();
        b.finished_at = now();
    });
    Ok(n)
}

/// 本地文件夹的站点，靠推送到 GitHub 触发 Cloudflare 构建上线
fn git_deploys(site: &crate::sites::Site) -> bool {
    site.deploy.mode == "pages_git" && site.source != "github"
}

pub(crate) fn start_deploy(app: tauri::AppHandle, state: &AppState, id: String) -> Result<String, String> {
    let mut site = state.sites.get(&id)?;
    // IndexNow 自动配好：Pilot 构建的站点没有密钥就生成一个，验证文件上线时放进构建产物（不改代码）
    if site.data.indexnow_key.is_empty() && !site.domain.is_empty() && matches!(site.deploy.mode.as_str(), "direct" | "workers") {
        let key = crate::bing::new_indexnow_key();
        site = state.sites.update(&id, now(), |s| {
            s.data.indexnow_key = key.clone();
            Ok(())
        })?;
    }
    // Pages 绑定 GitHub 的本地站点：提交、推送，Cloudflare 构建
    if git_deploys(&site) {
        let job = state.site_jobs.start(Some(app.clone()), &id, "deploy", "提交并上线", crate::site_runner::GIT_DEPLOY_STEPS)?;
        let job_id = job.id.clone();
        tauri::async_runtime::spawn(crate::site_runner::commit_and_publish(app, site, job));
        return Ok(job_id);
    }
    if !matches!(site.deploy.mode.as_str(), "direct" | "workers" | "vps") {
        return Err(if site.deploy.mode == "pages_git" {
            "这个站点由 Cloudflare 在合并后自动构建，可以在下方「重新部署」".into()
        } else {
            "请先在站点设置里配置部署方式".into()
        });
    }
    let job = state.site_jobs.start(Some(app.clone()), &id, "deploy", "构建并上线", crate::site_deploy::DEPLOY_STEPS)?;
    let job_id = job.id.clone();
    let conns = state.conns.clone();
    let site_dir = state.sites.data_dir(&id);
    tauri::async_runtime::spawn(async move {
        // 迁移中的站点：上线到预览地址 / 发布到服务器成功后接着实测每个旧地址
        if crate::site_deploy::run_deploy(site, conns, site_dir, job, "manual").await.is_ok() {
            crate::migrate_cmds::live_after_deploy(app, id).await;
        }
    });
    Ok(job_id)
}

/// 线上缺 Pilot 放的验证文件（IndexNow / Bing）：上次上线的构建产物还在就原样补文件再传（不重新构建）；
/// `fallback`：产物对不上时改走完整的构建并上线（界面上点「现在上线」时为 true，自动触发时为 false）。
#[tauri::command]
pub async fn site_publish_files(app: tauri::AppHandle, state: tauri::State<'_, AppState>, id: String, fallback: Option<bool>) -> Result<String, String> {
    start_publish_files(&app, &state, &id, fallback.unwrap_or(false)).await
}

pub(crate) async fn start_publish_files(app: &tauri::AppHandle, state: &AppState, id: &str, fallback: bool) -> Result<String, String> {
    let site = state.sites.get(id)?;
    let site_dir = state.sites.data_dir(id);
    match crate::site_deploy::live_build(&site, &site_dir).await {
        Ok(_) => {
            let job = state.site_jobs.start(Some(app.clone()), id, "deploy", "补上验证文件", crate::site_deploy::REPUBLISH_STEPS)?;
            let job_id = job.id.clone();
            let conns = state.conns.clone();
            tauri::async_runtime::spawn(async move {
                let _ = crate::site_deploy::run_republish(site, conns, site_dir, job).await;
            });
            Ok(job_id)
        }
        Err(_) if fallback => start_deploy(app.clone(), state, id.to_string()),
        Err(e) => Err(e),
    }
}

/// 会话工作目录属于哪个站点（GitHub 来源：同一条连接、仓库检出目录一致；本地来源：站点文件夹）。
pub(crate) fn site_for_work(conn: &crate::conns::Connection, work: &Path) -> Option<Site> {
    use tauri::Manager;
    let app = crate::APP.get()?;
    let state = app.state::<AppState>();
    let work = std::fs::canonicalize(work).ok()?;
    state.sites.list().into_iter().find(|s| {
        let dir = if s.source == "github" {
            if s.gh_conn_id != conn.id { return false; }
            crate::github::repo_dir(&conn.skill_dir, &s.repo).ok()
        } else {
            Some(std::path::PathBuf::from(&s.local_dir))
        };
        dir.and_then(|d| std::fs::canonicalize(d).ok()).is_some_and(|d| d == work)
    })
}

/// 替会话启动「构建并上线」并等它跑完（最多 15 分钟），返回结果给 AI 汇报。确认由调用方先做。
pub(crate) async fn deploy_and_wait(site_id: &str) -> Result<serde_json::Value, String> {
    use tauri::Manager;
    let app = crate::APP.get().ok_or("Pilot 还没准备好")?.clone();
    let state = app.state::<AppState>();
    let started_secs = crate::now_secs();
    let job_id = start_deploy(app.clone(), &state, site_id.to_string())?;
    let started = std::time::Instant::now();
    let site_dir = state.sites.data_dir(site_id);
    // 作业槽位每站只有一个：我们的跑完后别的任务可能马上接上，槽位里就不是我们的了。
    // 部署记录（开始时间不早于发起时刻）是这次上线留下的凭据，槽位被顶掉就从它读结果。
    let our_record = || crate::site_deploy::load_history(&site_dir).into_iter().find(|r| r.ts >= started_secs);
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let Some(j) = state.site_jobs.snapshot(site_id) else { return Err("上线作业不见了".into()) };
        if j.id == job_id && j.status != "running" {
            let failed: Vec<String> = j.steps.iter().filter(|s| s.status == "failed").map(|s| format!("{}：{}", s.label, s.detail)).collect();
            return Ok(serde_json::json!({
                "status": j.status, "url": j.url, "error": j.error, "failed_steps": failed,
                "log_tail": j.log.iter().rev().take(12).rev().cloned().collect::<Vec<_>>(),
            }));
        }
        if j.id != job_id {
            return match our_record() {
                Some(r) => Ok(serde_json::json!({
                    "status": if r.ok { "ok" } else { "failed" }, "url": r.url, "error": r.error,
                    "note": "上线已结束，站点随后又开始了别的任务；这是这次上线的结果",
                })),
                None => Err("上线作业被别的任务顶掉了，没留下部署记录".into()),
            };
        }
        if started.elapsed() > std::time::Duration::from_secs(900) {
            return Ok(serde_json::json!({ "status": "running", "note": "上线还在跑，进度在 Pilot 站点页" }));
        }
    }
}

/// 预检：构建并跑检查，不上传（后台作业）。
#[tauri::command]
pub fn check_site(app: tauri::AppHandle, state: tauri::State<'_, AppState>, id: String) -> Result<String, String> {
    let site = state.sites.get(&id)?;
    let job = state.site_jobs.start(Some(app), &id, "check", "构建预检", crate::site_deploy::CHECK_STEPS)?;
    let job_id = job.id.clone();
    let conns = state.conns.clone();
    let site_dir = state.sites.data_dir(&id);
    tauri::async_runtime::spawn(async move {
        let _ = crate::site_deploy::run_check(site, conns, site_dir, job).await;
    });
    Ok(job_id)
}

fn cf_for(state: &AppState, site: &Site) -> Result<(String, String), String> {
    let cf = state.conns.get(&site.deploy.cf_conn_id).map_err(|_| "站点没有配置 Cloudflare 连接".to_string())?;
    Ok((crate::keychain::get_key(&cf.id)?, cf.account_id))
}

#[tauri::command]
pub async fn site_pages_deployments(state: tauri::State<'_, AppState>, id: String) -> Result<Vec<crate::cf::PagesDeployment>, String> {
    let site = state.sites.get(&id)?;
    cf_deployments(&state, &site).await
}

async fn cf_deployments(state: &AppState, site: &Site) -> Result<Vec<crate::cf::PagesDeployment>, String> {
    if site.deploy.project.is_empty() || site.deploy.mode == "vps" {
        return Ok(vec![]);
    }
    let (token, acct) = cf_for(state, site)?;
    if site.deploy.mode == "workers" {
        return crate::cf::list_worker_deployments(&token, &acct, &site.deploy.project).await;
    }
    match crate::cf::list_deployments(&token, &acct, &site.deploy.project).await {
        Ok(v) => Ok(v),
        Err(e) if e.contains("404") || e.to_lowercase().contains("not found") => Ok(vec![]),
        Err(e) => Err(e),
    }
}

#[tauri::command]
pub async fn retry_pages_deployment(state: tauri::State<'_, AppState>, id: String, deployment_id: String) -> Result<crate::cf::PagesDeployment, String> {
    let site = state.sites.get(&id)?;
    let (token, acct) = cf_for(&state, &site)?;
    let d = crate::cf::retry_deployment(&token, &acct, &site.deploy.project, &deployment_id).await?;
    crate::external::note_own_deploy(&state.sites.data_dir(&id), &d.id);
    Ok(d)
}

#[tauri::command]
pub async fn rollback_pages_deployment(state: tauri::State<'_, AppState>, id: String, deployment_id: String) -> Result<crate::cf::PagesDeployment, String> {
    let site = state.sites.get(&id)?;
    let (token, acct) = cf_for(&state, &site)?;
    let d = crate::cf::rollback_deployment(&token, &acct, &site.deploy.project, &deployment_id).await?;
    crate::external::note_own_deploy(&state.sites.data_dir(&id), &d.id);
    Ok(d)
}

// ---------------------------------------------------------------------------
// VPS 部署授权
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub struct VpsKeyStatus {
    pub has_key: bool,
    pub public_key: String,
    pub host: String,
}

fn vps_conn(state: &AppState, site: &Site) -> Result<crate::conns::Connection, String> {
    let c = state.conns.get(&site.deploy.ssh_conn_id).map_err(|_| "请先在站点设置里选择部署用的 SSH 连接并保存".to_string())?;
    if c.kind != "ssh" {
        return Err("部署连接不是 SSH 连接".into());
    }
    Ok(c)
}

#[tauri::command]
pub fn vps_key_status(state: tauri::State<'_, AppState>, id: String) -> Result<VpsKeyStatus, String> {
    let site = state.sites.get(&id)?;
    let c = vps_conn(&state, &site)?;
    Ok(VpsKeyStatus { has_key: crate::site_vps::has_key(&c.id), public_key: crate::site_vps::public_key(&c.id).unwrap_or_default(), host: format!("{}@{}", c.ssh_user, c.ssh_host) })
}

/// 为部署授权：生成 Pilot 专用部署密钥，通过这条 SSH 连接加进服务器的 authorized_keys，并实际登录验证一次。
#[tauri::command]
pub async fn setup_vps_key(state: tauri::State<'_, AppState>, id: String) -> Result<VpsKeyStatus, String> {
    let site = state.sites.get(&id)?;
    let c = vps_conn(&state, &site)?;
    let pk = crate::site_vps::install(&state.ssh, &c).await?;
    Ok(VpsKeyStatus { has_key: true, public_key: pk, host: format!("{}@{}", c.ssh_user, c.ssh_host) })
}

#[tauri::command]
pub async fn revoke_vps_key(state: tauri::State<'_, AppState>, id: String) -> Result<(), String> {
    let site = state.sites.get(&id)?;
    let c = vps_conn(&state, &site)?;
    crate::site_vps::revoke(&state.ssh, &c).await
}

// ---------------------------------------------------------------------------
// 站点会话：运行环境与系统提示
// ---------------------------------------------------------------------------

/// 站点会话的连接 id（侧栏归属）：`site:<站点 id>`。
pub fn site_conn_id(site_id: &str) -> String {
    format!("site:{site_id}")
}

/// 站点会话的运行环境：GitHub 来源借用该站的 GitHub 连接（Token 注入、检出在其工作区）；
/// 本地来源用一个不带任何凭据的合成连接，cwd 就是用户的文件夹。返回（连接、cwd、附件用的 project）。
pub fn site_runtime(
    sites: &sites::SiteStore,
    conns: &crate::conns::ConnStore,
    site_id: &str,
) -> Result<(crate::conns::Connection, String, String, Site), String> {
    let site = sites.get(site_id)?;
    match site.source.as_str() {
        "github" => {
            let conn = conns.get(&site.gh_conn_id).map_err(|_| "站点的 GitHub 连接已被删除，请在站点设置里重新选择".to_string())?;
            let dir = crate::github::repo_dir(&conn.skill_dir, &site.repo)?;
            std::fs::create_dir_all(&dir).map_err(|e| format!("建仓库目录失败: {e}"))?;
            let repo = site.repo.clone();
            Ok((conn, dir.to_string_lossy().into_owned(), repo, site))
        }
        _ => {
            if !Path::new(&site.local_dir).is_dir() {
                return Err(format!("站点文件夹不存在：{}", site.local_dir));
            }
            let mut conn = crate::workspace_connection(&site.local_dir);
            conn.id = site_conn_id(&site.id);
            conn.name = site.name.clone();
            Ok((conn, site.local_dir.clone(), String::new(), site))
        }
    }
}

/// 站点会话的工作目录覆盖：只接受站点数据目录下、真实存在的目录（运营任务的工作树），
/// 其它一律忽略——不能让一条会话记录把模型带到任意路径去。
pub fn site_work_override(sites: &sites::SiteStore, site_id: &str, dir: &str) -> Option<String> {
    if dir.trim().is_empty() {
        return None;
    }
    // 站点的数据目录和构建目录（AI 改动的工作树在构建目录里，见 sites::build_root）都认
    let p = std::fs::canonicalize(dir.trim()).ok()?;
    let ok = [sites.data_dir(site_id), sites.build_dir(site_id)].iter().filter_map(|r| std::fs::canonicalize(r).ok()).any(|root| p.starts_with(&root));
    (ok && p.is_dir()).then(|| p.to_string_lossy().into_owned())
}

/// 站点会话的系统提示：站点概况 + 改代码的流程 + 上线交给 Pilot + 数据查询工具。
pub fn site_system_prompt(site: &Site, login: &str, data_tool: &str) -> String {
    let checks = if site.build.checks.is_empty() {
        "（未配置）".to_string()
    } else {
        site.build.checks.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join("、")
    };
    let build = if site.build.build.is_empty() { "（纯静态，无需构建）".to_string() } else { format!("`{}`", site.build.build) };
    let domain = if site.domain.is_empty() { "（未填写域名）".to_string() } else { format!("https://{}", site.domain) };
    let flow = if site.source == "github" {
        format!(
            "代码在 GitHub 仓库 `{repo}`，当前目录是 Pilot 克隆好的检出（提交作者 `{login}`，凭据已注入）。\
【改代码的流程】不要直接提交到默认分支 `{branch}`：先 `git switch -c pilot/<简短主题>`，小步提交、写清楚提交说明；\
改完先跑构建与检查并如实报告。需要发布时：有 `github_publish` 工具就用它（Pilot 代为推送并开 PR，合并用 `github_merge`；询问 / 自动档会先请用户确认，全自动档直接执行）；\
没有这个工具时 `git push -u origin <分支>`，再用 `gh pr create` 开 PR（写清改了什么、为什么、怎么验证），没有 gh 就把 `https://github.com/{repo}/compare/<分支>?expand=1` 给用户。\
不要读取、打印 GITHUB_TOKEN / GH_TOKEN，不要改 credential 相关配置；强制推送、删分支、合并 PR 都要先征得用户同意。",
            repo = site.repo,
            branch = site.default_branch,
        )
    } else {
        "代码就在用户的本地文件夹（当前目录）。改动直接落在这里：除非用户要求，不要自己提交、切分支、改写历史或推送；\
改完列出改了哪些文件，用户可以在站点页里检查差异，再按下面【上线】说的方式上线。"
            .to_string()
    };
    let data = if data_tool.is_empty() {
        String::new()
    } else {
        format!("\n{data_tool}")
    };
    format!(
        "你是站点「{name}」（{domain}）的运营与维护助手。{flow}\n\
【站点信息】{root}框架 {framework}；构建 {build}，产物目录 `{out}`；上线前检查：{checks}。\n\
【上线】上线由 Pilot 负责：{how_live}\
你不要自己部署——不要运行 `wrangler pages deploy`、`npm run deploy` 之类的命令，也拿不到 Cloudflare 凭据。\
用户要你上线时：有 `site_deploy` 工具就调用它（询问 / 自动档 Pilot 先请用户确认，全自动档直接执行；构建并上线、跑完把结果给你）；GitHub 来源先合并进默认分支（`github_merge` 传 deploy=true 可以合并完直接上线）；\
没有这个工具时：{deploy_btn}\n\
【干活的规矩】仓库里有 `.pilot/site.md`（站点约定：内容放哪、页面格式、新增一页要改哪些地方）就先读它并照着做，改了目录结构或页面格式时同步更新它；\
再读 README、目录结构和相关页面，弄清现状再改；改动前用一两句话说明打算怎么改。\
改完先跑构建（和检查命令）确认通过再交付。面向访客的文字遵循随消息附带的公开文案规范。\
不要把流量、收入等运营数字写进代码、提交说明或 PR 描述（仓库可能是公开的）。{data}\n\
用用户所用语言回复，简洁说明做了什么、结果如何、还需要用户确认什么。",
        name = site.name,
        how_live = if git_deploys(site) {
            "用户点「提交并上线」，或运营任务审核通过后，Pilot 会提交并推送到 GitHub，由 Cloudflare 构建，Pilot 再做线上验收。"
        } else if site.deploy.mode == "pages_git" {
            "合并进默认分支后 Cloudflare 会自动构建，运营任务审核通过后 Pilot 会合并并做线上验收。"
        } else {
            "用户在站点页点「构建并上线」，或运营任务审核通过后，Pilot 会构建、跑检查、上传 Cloudflare 并提交 IndexNow。"
        },
        // 本地站点改完没上线时，对话输入框上方有上线按钮（见前端 SiteDeployBar）；按钮名字跟部署方式走，不能说站点页有不存在的按钮
        deploy_btn = if git_deploys(site) {
            "改完后对话输入框上方会出现「提交并上线」按钮，请用户点它（Pilot 会先确认一次，然后提交、推送到 GitHub，由 Cloudflare 构建）；不要自己提交推送，也不要让用户去站点页找。"
        } else if site.deploy.mode == "pages_git" {
            "合并进默认分支后 Cloudflare 会自动构建上线，不用点按钮。"
        } else if site.source != "github" && matches!(site.deploy.mode.as_str(), "direct" | "workers" | "vps") {
            "改完后对话输入框上方会出现「构建并上线」按钮，请用户点它（Pilot 会先确认一次）；不要说你没有上线工具、也不要让用户去站点页找。"
        } else {
            "请用户在站点页点「构建并上线」。"
        },
        framework = if site.framework.is_empty() { "未知" } else { &site.framework },
        out = site.build.out_dir,
        root = if site.build.root.is_empty() { String::new() } else { format!("站点代码在仓库的 `{}/` 子目录里（构建、检查命令都在那里执行，页面和静态文件也在那里）；", site.build.root) },
    )
}

/// 全部站点的图标（data URL，没有就不出现在结果里）。各站并行查，本地文件优先，线上结果缓存 7 天。
#[tauri::command]
pub async fn site_icons(state: tauri::State<'_, AppState>) -> Result<std::collections::HashMap<String, String>, String> {
    let mut set = tokio::task::JoinSet::new();
    for site in state.sites.list() {
        let gh = state.conns.get(&site.gh_conn_id).ok();
        let code = crate::site_git::code_dir(&site, gh.as_ref()).ok().map(|c| site.app_dir(&c));
        let dir = state.sites.data_dir(&site.id);
        set.spawn(async move {
            let url = crate::site_icon::icon_for(&site, &dir, code).await;
            (site.id, url)
        });
    }
    let mut out = std::collections::HashMap::new();
    while let Some(r) = set.join_next().await {
        if let Ok((id, url)) = r {
            if !url.is_empty() {
                out.insert(id, url);
            }
        }
    }
    Ok(out)
}

#[derive(serde::Serialize)]
pub struct SiteStageView {
    #[serde(flatten)]
    pub stage: crate::site_stage::StageInfo,
    pub positioning: crate::site_stage::Positioning,
}

/// 站点阶段（自动判断 / 手动指定）和 AI 归纳的站点定位。
#[tauri::command]
pub fn site_stage_info(state: tauri::State<'_, AppState>, id: String) -> Result<SiteStageView, String> {
    let site = state.sites.get(&id)?;
    let dir = state.sites.data_dir(&id);
    Ok(SiteStageView { stage: crate::site_stage::stage_of(&site, &dir), positioning: crate::site_stage::load_positioning(&dir) })
}

/// 运营人员改写站点定位（之后 AI 照用、不覆盖）；传空串＝交还给 AI 下次重新归纳。
#[tauri::command]
pub fn save_site_positioning(state: tauri::State<'_, AppState>, id: String, text: String) -> Result<crate::site_stage::Positioning, String> {
    state.sites.get(&id)?;
    let dir = state.sites.data_dir(&id);
    let text = text.trim();
    if text.chars().count() > 1200 {
        return Err("站点定位太长了（1200 字以内）".into());
    }
    let p = if text.is_empty() {
        crate::site_stage::Positioning { by: "ai".into(), ..crate::site_stage::load_positioning(&dir) }
    } else {
        crate::site_stage::Positioning { text: text.into(), by: "user".into(), updated: crate::now_secs() }
    };
    crate::site_stage::save_positioning(&dir, &p)?;
    Ok(p)
}

#[cfg(test)]
mod cf_match_tests {
    use super::*;
    #[test]
    fn finds_pages_project_by_domain_or_repo() {
        let conn: crate::conns::Connection = serde_json::from_value(serde_json::json!({"id": "cf1", "name": "CF", "kind": "cloudflare", "skill_dir": "", "key_prefix": "", "key_kind": "cf_token", "account_id": "a", "login": "", "created_at": "1"})).unwrap();
        let pr = |name: &str, domains: &[&str], ty: &str, repo: &str| crate::cf::PagesProject { name: name.into(), domains: domains.iter().map(|d| d.to_string()).collect(), production_branch: "main".into(), source_type: ty.into(), source_repo: repo.into(), ..Default::default() };
        let all = vec![(conn, vec![pr("other", &["other.com"], "", ""), pr("xtexe", &["xtexe.pages.dev", "xtexe.com"], "github", "ccvar/xtexe.com")])];
        let mut site: crate::sites::Site = serde_json::from_value(serde_json::json!({"id": "s", "name": "s", "source": "local", "created_at": 0, "updated_at": 0})).unwrap();
        site.domain = "www.xtexe.com".into();
        site.repo = "ccvar/xtexe.com".into();
        let d = match_cf_deploy(&all, &site).unwrap();
        assert_eq!((d.project.as_str(), d.mode.as_str(), d.matched_by.as_str(), d.branch.as_str()), ("xtexe", "pages_git", "domain", "main"));
        // 仓库对不上：当直接上传型
        site.repo = "someone/else".into();
        assert_eq!(match_cf_deploy(&all, &site).unwrap().mode, "direct");
        // 域名对不上、仓库对得上
        site.domain = "new.example".into();
        site.repo = "ccvar/xtexe.com".into();
        assert_eq!(match_cf_deploy(&all, &site).unwrap().matched_by, "repo");
        site.repo = String::new();
        site.local_dir = "/nonexistent".into();
        assert!(match_cf_deploy(&all, &site).is_none());
    }
}

#[cfg(test)]
mod trash_tests {
    /// 真的会往废纸篓里放一个空文件夹，所以默认不跑：cargo test -- --ignored trash
    #[test]
    #[ignore]
    fn moves_a_folder_to_the_trash() {
        let d = std::env::temp_dir().join(format!("pilot-trash-check-{}", std::process::id()));
        std::fs::create_dir_all(d.join("x")).unwrap();
        super::move_to_trash(&d).unwrap();
        assert!(!d.exists());
    }
}

#[cfg(test)]
mod work_dir_tests {
    use super::*;

    #[test]
    fn work_override_accepts_build_dir_and_refuses_others() {
        // 数据目录带空格（像 Application Support），构建目录就会挪到没空格的地方
        let base = std::env::temp_dir().join(format!("wo {}", uuid::Uuid::new_v4()));
        let store = sites::SiteStore::new(&base);
        let wt = store.build_dir("s1").join("work").join("item");
        std::fs::create_dir_all(&wt).unwrap();
        assert!(site_work_override(&store, "s1", &wt.to_string_lossy()).is_some());
        // 别的目录（比如用户自己的代码目录）不认，调用方就不会在那里跑
        let elsewhere = std::env::temp_dir().join(format!("user-code-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert!(site_work_override(&store, "s1", &elsewhere.to_string_lossy()).is_none());
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&elsewhere);
        let _ = std::fs::remove_dir_all(store.build_dir("s1"));
    }
}

#[cfg(test)]
mod static_url_tests {
    #[test]
    fn repo_static_files_map_to_their_live_address() {
        // oaneo：Go 站把静态文件放在 internal/web/static/ 下，线上是 /static/…
        assert_eq!(super::static_urls("internal/web/static/css/site.css"), vec!["/static/css/site.css"]);
        assert_eq!(super::static_urls("public/og/a.png"), vec!["/og/a.png"]);
        assert_eq!(super::static_urls("static/js/x.js"), vec!["/js/x.js", "/static/js/x.js"]);
        assert_eq!(super::static_urls("web/public/favicon.ico"), vec!["/favicon.ico"]);
        // 模板、Go 代码、正文、不在静态目录里的样式：线上没有原样的文件，不拿来比
        for p in ["internal/web/templates/layout.html", "internal/web/web.go", "content/a.md", "src/styles/a.css"] {
            assert!(super::static_urls(p).is_empty(), "{p}");
        }
    }

    /// 拿真实站点跑一遍：VPS_DIR=~/work/oaneo.com VPS_DOMAIN=oaneo.com VPS_LAST=<上次上线的提交> VPS_EXPECT=1
    #[tokio::test]
    #[ignore]
    async fn vps_serves_head_real() {
        let (dir, domain, last) = (std::env::var("VPS_DIR").unwrap(), std::env::var("VPS_DOMAIN").unwrap(), std::env::var("VPS_LAST").unwrap());
        let dir = std::path::PathBuf::from(dir);
        let head = crate::site_git::head_sha(&dir).await;
        assert_eq!(super::vps_serves_head_now(&dir, &domain, &last, &head).await, std::env::var("VPS_EXPECT").as_deref() == Ok("1"));
    }
}

#[cfg(test)]
mod undeployed_tests {
    use super::deployed_outside;
    use crate::cf::PagesDeployment;

    const COMMIT_AT: u64 = 1793848595; // 2026-11-05T03:16:35Z
    fn worker(created_on: &str, trigger: &str) -> PagesDeployment {
        PagesDeployment { environment: "production".into(), status: "success".into(), created_on: created_on.into(), trigger: trigger.into(), ..Default::default() }
    }
    fn pages(created_on: &str, commit: &str) -> PagesDeployment {
        PagesDeployment { commit: commit.into(), trigger: "ad_hoc".into(), ..worker(created_on, "") }
    }

    const PREV_AT: u64 = COMMIT_AT - 86_400;

    #[test]
    fn a_worker_uploaded_after_the_commit_is_already_live() {
        let deps = [worker("2026-11-05T02:56:09.299Z", "deployment"), worker("2026-11-05T03:19:24.717Z", "deployment")];
        assert!(deployed_outside(&deps, "37dbe25", COMMIT_AT, PREV_AT, 1793718111));
        // 没读到提交时间（GitHub 来源）就不下结论
        assert!(!deployed_outside(&deps, "37dbe25", 0, 0, 1793718111));
        // 提交比最新部署晚一小时：确实没上线
        assert!(!deployed_outside(&deps, "37dbe25", COMMIT_AT + 3600, PREV_AT, 1793718111));
    }

    #[test]
    fn a_worker_uploaded_just_before_the_commit_counts_as_that_commit() {
        // cpsbee：部署脚本写完 IndexNow 记录和种子数据才提交，上传比提交早 35 秒
        let deps = [worker("2026-11-05T03:16:00Z", "deployment")];
        assert!(deployed_outside(&deps, "37dbe25", COMMIT_AT, PREV_AT, 1793718111));
        // 早了 11 分钟：不算
        assert!(!deployed_outside(&deps, "37dbe25", COMMIT_AT + 11 * 60, PREV_AT, 1793718111));
        // 早了 1 分钟但上一次提交更晚（部署的是上一个版本）：不算
        assert!(!deployed_outside(&deps, "37dbe25", COMMIT_AT + 60, COMMIT_AT + 30, 1793718111));
        // 回滚不算上传
        assert!(!deployed_outside(&[worker("2026-11-05T03:16:00Z", "rollback")], "37dbe25", COMMIT_AT, PREV_AT, 1793718111));
    }

    #[test]
    fn a_rollback_or_secret_change_is_not_a_deploy_of_the_latest_commit() {
        for t in ["rollback", "secret"] {
            let deps = [worker("2026-11-05T03:00:00Z", "deployment"), worker("2026-11-05T03:19:24Z", t)];
            assert!(!deployed_outside(&deps, "37dbe25", COMMIT_AT, PREV_AT, 1793718111), "{t}");
        }
    }

    #[test]
    fn pages_is_compared_by_commit() {
        let deps = [pages("2026-11-05T03:19:24Z", "aaaa")];
        assert!(deployed_outside(&deps, "aaaa", 0, 0, 1793718111));
        assert!(!deployed_outside(&deps, "bbbb", COMMIT_AT, PREV_AT, 1793718111));
        // 预览部署和失败的部署不算线上
        let preview = PagesDeployment { environment: "preview".into(), ..pages("2026-11-05T03:19:24Z", "aaaa") };
        let failed = PagesDeployment { status: "failure".into(), ..pages("2026-11-05T03:19:24Z", "aaaa") };
        assert!(!deployed_outside(&[preview, failed], "aaaa", 0, 0, 1793718111));
    }

    #[test]
    fn what_pilot_uploaded_itself_does_not_count() {
        // Pilot 传了最新提交、验收没过：上线记录的结束时间晚于这次上传，还算没上线
        let deps = [pages("2026-11-05T03:19:24Z", "aaaa"), worker("2026-11-05T03:19:24Z", "deployment")];
        assert!(!deployed_outside(&deps, "aaaa", COMMIT_AT, PREV_AT, COMMIT_AT + 600));
        assert!(!deployed_outside(&[], "aaaa", COMMIT_AT, PREV_AT, 0));
    }
}
