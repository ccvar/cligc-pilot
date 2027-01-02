//! 运营任务运行器：机会扫描 → 按档位出方案 / 提 PR / 低风险自动上线；站点体检；周报；效果复盘；定时调度。
//!
//! 安全边界（见设计文档「安全与凭据」）：
//! - 模型只在 Pilot 准备的工作树里改代码、在本地提交；推送、开 PR、合并、部署、IndexNow 全由 Pilot 执行。
//! - 无人值守的回合里，所有需要确认的操作（推送、部署、读 Token 环境变量等）一律由 Pilot 代为拒绝，
//!   确认卡也不会出现在界面上（见 `is_unattended` 与 lib.rs::list_pending_permits）；
//!   只读联网（搜网页、打开公网网页，见 permit::unattended_web_ok）放行，好让 AI 对照官网核实事实。
//! - 不允许 Codex（没有逐条确认钩子）。失败不重放：中途失败就停下，等你处理。

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tauri::{Emitter, Manager};

use crate::site_jobs::Job;
use crate::site_ops::{self, Opportunity, QueueItem};
use crate::sites::Site;

pub const DAY: u64 = 86_400;
/// 同一个机会处理过后，多久之内不再重新入队。
pub(crate) const COOLDOWN: u64 = 21 * DAY;
/// AI 查完认为不该改时，条目说明的开头
pub(crate) const NO_CHANGE: &str = "AI 查完认为不用改：";

fn now() -> u64 {
    crate::now_secs()
}

// ---------------------------------------------------------------------------
// 无人值守会话登记：这些会话的权限请求一律拒绝，且不在界面上出卡。
// ---------------------------------------------------------------------------

fn unattended() -> &'static Mutex<HashSet<String>> {
    static S: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

pub fn is_unattended(conv_id: &str) -> bool {
    unattended().lock().unwrap().contains(conv_id)
}

struct UnattendedGuard {
    conv: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl UnattendedGuard {
    fn start(conv: &str, pending_dir: PathBuf) -> Self {
        unattended().lock().unwrap().insert(conv.to_string());
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (s, c) = (stop.clone(), conv.to_string());
        tauri::async_runtime::spawn(async move {
            while !s.load(std::sync::atomic::Ordering::SeqCst) {
                for p in crate::permit::list_pending(&pending_dir) {
                    if p.conv == c {
                        // 只读联网（搜网页、打开公网网页）放行，好让 AI 对照官网核实；其余一律拒绝
                        let _ = crate::permit::respond_unattended(&pending_dir, &p);
                    }
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        });
        Self { conv: conv.into(), stop }
    }
}

impl Drop for UnattendedGuard {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        unattended().lock().unwrap().remove(&self.conv);
    }
}

// ---------------------------------------------------------------------------
// 运行记录与调度状态
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct RunRecord {
    pub id: String,
    pub task: String,
    pub trigger: String,
    pub started: u64,
    pub finished: u64,
    pub ok: bool,
    pub summary: String,
    pub error: String,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct OpsState {
    /// 各任务上次运行时间（调度用）。
    #[serde(default)]
    pub last: HashMap<String, u64>,
    #[serde(default)]
    pub runs: Vec<RunRecord>,
    /// 效果复盘里每类改动连续负面的次数（≥2 即自动降档）。
    #[serde(default)]
    pub negatives: HashMap<String, u32>,
    /// 运营任务里发现站点自己构建不过（改动前的代码在同样环境里也不过）：（时间，原因）。之后有一次构建通过就清掉
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_broken: Option<(u64, String)>,
    /// 上面那个问题点名的本机文件当时的样子：变了就当你处理过了，马上接着来（见 machine_env）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_files: crate::machine_env::Stamps,
    /// 上线后验收没过、回滚后同样的页面还是打不开（站点自己的问题）而暂停的托管：（暂停时间，打不开的页面网址）。
    /// 调度每 15 分钟复查一次这些页面，都能打开了就自动恢复托管（见 site_down_recheck）；你手动启停托管时清掉
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_down: Option<(u64, Vec<String>)>,
}

/// 站点自己出问题暂停托管后，多久复查一次那几个页面
const SITE_DOWN_RECHECK: u64 = 15 * 60;

/// 手动启停托管时调用：之后不再自动恢复（你停的就是你停的）
pub fn clear_site_down(site_dir: &Path) {
    let mut s = load_state(site_dir);
    if s.site_down.take().is_some() {
        save_state(site_dir, &s);
    }
}

/// 该复查了吗：记着站点自己出问题的暂停，离上次复查（或暂停）过了 15 分钟
fn site_down_due(st: &OpsState, now: u64) -> bool {
    let Some((at, pages)) = &st.site_down else { return false };
    let last = st.last.get("site_down_check").copied().unwrap_or(0).max(*at);
    !pages.is_empty() && now >= last + SITE_DOWN_RECHECK
}

/// 复查站点自己出问题而暂停托管的那几个页面：都能打开了就恢复托管；托管已经不在暂停（你手动恢复过）就清掉记录
async fn site_down_recheck(ctx: Ctx, site_id: String) {
    let st = ctx.state();
    let dir = st.sites.data_dir(&site_id);
    let mut state = load_state(&dir);
    let Some((_, pages)) = state.site_down.clone() else { return };
    state.last.insert("site_down_check".into(), now());
    save_state(&dir, &state);
    let Ok(site) = st.sites.get(&site_id) else { return };
    let cfg = crate::managed::load(&st.data_dir);
    let stopped = cfg.groups.iter().any(|g| g.sites.contains(&site_id) && g.stopped.contains(&site_id));
    if !stopped {
        clear_site_down(&dir);
        return;
    }
    for u in &pages {
        if !crate::site_verify::opens(u).await {
            return;
        }
    }
    let _ = crate::managed::modify(&st.data_dir, |c| {
        if let Some(g) = c.groups.iter_mut().find(|g| g.sites.contains(&site_id)) {
            g.stopped.retain(|x| x != &site_id);
        }
    });
    clear_site_down(&dir);
    let paths = pages.iter().map(|u| path_of(u)).collect::<Vec<_>>().join("、");
    log(&ctx, &site, "resumed", "自动恢复托管", &format!("之前打不开的 {paths} 都能打开了，站点恢复正常，接着托管"), "");
    ctx.notify(&format!("{} · 站点恢复正常，已自动恢复托管", site.name), &paths);
}

fn set_env_broken(site_dir: &Path, why: Option<String>) {
    set_env_broken_on(site_dir, why, Vec::new());
}

fn set_env_broken_on(site_dir: &Path, why: Option<String>, files: crate::machine_env::Stamps) {
    let mut s = load_state(site_dir);
    if s.env_broken.is_none() && why.is_none() {
        return;
    }
    s.env_broken = why.map(|w| (now(), w));
    s.env_files = files;
    save_state(site_dir, &s);
}

/// 站点因为构建不过停派任务时，多久再体检一次
const BROKEN_RECHECK: u64 = 3 * 3600;

/// 该不该再体检一次：最近一次体检（或运营任务记下「改动前的代码也不过」）已经过了 3 小时
fn broken_recheck_due(st: &OpsState, now: u64) -> bool {
    let health = st.runs.iter().filter(|r| r.task == "health").map(|r| r.started.max(r.finished)).max().unwrap_or(0);
    let seen = st.env_broken.as_ref().map(|(t, _)| *t).unwrap_or(0).max(health);
    seen > 0 && now >= seen + BROKEN_RECHECK
}

fn state_path(site_dir: &Path) -> PathBuf {
    site_dir.join("ops_state.json")
}

pub fn load_state(site_dir: &Path) -> OpsState {
    std::fs::read(state_path(site_dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// 站点自己的构建 / 检查没通过（最近一次每日体检，不含 AI 的改动）：返回原因。站点设置在那之后改过的不算（等下次体检再判断）。
/// 这时 AI 改什么都会卡在同一步：白花额度、还记成 AI 的失败，托管先不派任务。
/// 证据有两种，取最新的一次：每日体检的构建结果，和运营任务里「改动前的代码也构建不过」的记录。
pub fn site_build_broken(site: &Site, site_dir: &Path) -> Option<String> {
    let st = load_state(site_dir);
    let health = st.runs.iter().find(|r| r.task == "health" && r.finished > 0);
    let (at, err) = match (&st.env_broken, health) {
        (Some((t, e)), h) if h.is_none_or(|h| *t >= h.finished) => (*t, e.clone()),
        (_, Some(h)) if !h.ok && h.error.starts_with("构建或检查没通过") => (h.finished, h.error.trim_start_matches("构建或检查没通过：").to_string()),
        _ => return None,
    };
    if at <= site.updated_at {
        return None;
    }
    // 卡在一条现在会被跳过的 make 检查上（连服务器的，见 site_deploy::build_and_check）：那次失败不算数
    if let Some(t) = err.split("检查没通过（make ").nth(1).and_then(|x| x.split('）').next()) {
        let dir = crate::site_git::code_dir(site, None).map(|d| site.app_dir(&d));
        if dir.is_ok_and(|d| crate::sites::make_target_hits_server(&d, t).is_some()) {
            return None;
        }
    }
    Some(err.lines().next().unwrap_or("").to_string())
}

/// 用改动前的代码（base）在同样的环境里构建、检查一遍：返回失败原因（也不过＝站点自己的问题），能过返回 None。
async fn base_failure(site: &Site, site_dir: &Path, job: &Job, cb: &CodeBase, base_sha: &str, item_id: &str) -> Option<String> {
    let dir = crate::sites::build_root(site_dir).join("work").join(format!("{item_id}-base"));
    crate::site_git::remove_worktree(&cb.main, &dir).await;
    if crate::site_git::worktree_at(&cb.main, &dir, base_sha, None).await.is_err() {
        return None;
    }
    crate::site_git::share_node_modules(&cb.main, &dir);
    job.line("构建或检查没过：先用改动前的代码在同样的环境里再跑一遍，看是这次改动的问题还是站点本身的问题");
    let r = crate::site_deploy::build_and_check(site, &dir, None, job).await;
    let mut why = r.err().map(|e| e.lines().next().unwrap_or("").to_string());
    // 站点文件夹里有新建了没提交的文件：补上再跑一遍，能过就是差它们，直接说清楚差哪几个
    if why.is_some() && site.source == "local" && !job.canceled() {
        let fresh = crate::new_files::new_files(site, &cb.main).await.site;
        if !fresh.is_empty() && crate::new_files::copy_into(&cb.main, &fresh, &dir).is_ok() {
            job.line(&format!("站点文件夹里有 {} 个新文件没提交（{}）：补上它们再跑一遍，看是不是就差这些", fresh.len(), crate::new_files::names(&fresh)));
            if crate::site_deploy::build_and_check(site, &dir, None, job).await.is_ok() {
                why = Some(missing_files_note(&fresh));
            }
        }
    }
    crate::site_git::remove_worktree(&cb.main, &dir).await;
    why
}

/// 改动前这份代码（base）构建出来的网页，拿来和这次的构建比。上次上线的构建就是这份代码时直接用；
/// 不是（你自己提交、上线过，Pilot 手里那份是旧的）就现构建一份，不然你改掉的东西会算到这次改动头上
/// （dzsor：你撤掉的推荐链接被当成这次删的）。构建不出来返回 None，由调用的地方换别的比法。
async fn base_pages(ctx: &Ctx, site: &Site, job: &Job, cb: &CodeBase, base_sha: &str, out_dir: &Path) -> Option<PathBuf> {
    let prev = crate::syndicate::built_out(&ctx.state(), site).ok();
    base_pages_in(site, &ctx.site_dir(&site.id), job, &cb.main, base_sha, prev, out_dir).await
}

async fn base_pages_in(site: &Site, site_dir: &Path, job: &Job, main: &Path, base_sha: &str, prev: Option<PathBuf>, out_dir: &Path) -> Option<PathBuf> {
    // 产物目录就是源码目录的站（Go）没有网页可比
    if matches!(site.build.out_dir.trim(), "" | "." | "./") || !crate::gate::has_pages(out_dir) || job.canceled() {
        return None;
    }
    let root = crate::sites::build_root(site_dir);
    let cache = base_cache(site_dir);
    if let Some(prev) = prev.filter(|p| p != out_dir && crate::gate::has_pages(p)) {
        if built_from(&prev, &root, site_dir, base_sha).await {
            let _ = std::fs::remove_dir_all(&cache);
            return Some(prev);
        }
    }
    if !crate::gate::has_pages(&cache.join(base_sha)) {
        job.line("手里没有改动前这份代码的构建（站点在别处更新过，或上次是在站点文件夹里构建上线的）：先构建一份，拿来和这次的改动对比");
    }
    plain_base(site, site_dir, job, main, base_sha).await
}

fn base_cache(site_dir: &Path) -> PathBuf {
    crate::sites::build_root(site_dir).join("base-pages")
}

/// 在干净的检出里构建改动前的代码（和 AI 的工作目录一样，没有站点文件夹里那些 git 不管的配置），同一份代码只构建一次
async fn plain_base(site: &Site, site_dir: &Path, job: &Job, main: &Path, base_sha: &str) -> Option<PathBuf> {
    let root = crate::sites::build_root(site_dir);
    let cache = base_cache(site_dir);
    let kept = cache.join(base_sha);
    if crate::gate::has_pages(&kept) {
        return Some(kept);
    }
    let dir = root.join("work").join("base-pages-build");
    crate::site_git::remove_worktree(main, &dir).await;
    crate::site_git::worktree_at(main, &dir, base_sha, None).await.ok()?;
    crate::site_git::share_node_modules(main, &dir);
    // 只要网页，不跑检查；步骤条上的「构建 / 检查」说的是这次改动，跑完放回去
    let mut plain = site.clone();
    plain.build.checks.clear();
    let built = crate::site_deploy::build_and_check(&plain, &dir, None, job).await;
    job.step("install", "ok", "");
    job.step("build", "ok", "");
    if site.build.checks.is_empty() {
        job.step("check", "skipped", "没有配置检查命令");
    } else {
        job.step("check", "ok", "");
    }
    let got = match built {
        Ok(b) if crate::gate::has_pages(&b.out) => {
            // 只留最新的一份
            let _ = std::fs::remove_dir_all(&cache);
            std::fs::create_dir_all(&cache).ok().and_then(|_| std::fs::rename(&b.out, &kept).ok()).map(|_| kept)
        }
        Ok(_) => None,
        // 你点了取消，不是代码构建不出来
        Err(_) if job.canceled() => None,
        Err(e) => {
            job.line(&format!("改动前的代码没构建出来（{}），改用线上页面和源码对比", e.lines().next().unwrap_or("")));
            None
        }
    };
    crate::site_git::remove_worktree(main, &dir).await;
    got
}

/// `prev` 是不是用 `sha` 这份代码构建的：在 Pilot 自己的构建目录里、检出的是这个提交，上次成功上线的也是它
/// （检出以后没构建成功时，里面还是更早的网页）。站点文件夹里的产物说不准是什么时候构建的，不认。
async fn built_from(prev: &Path, root: &Path, site_dir: &Path, sha: &str) -> bool {
    prev.starts_with(root)
        && crate::site_deploy::load_history(site_dir).into_iter().find(|r| r.ok).is_some_and(|r| r.commit == sha)
        && crate::site_git::git_ok(prev, &["rev-parse", "HEAD"], "").await.is_ok_and(|h| h.trim() == sha)
}

fn missing_files_note(files: &[String]) -> String {
    format!("站点文件夹里有 {} 个新文件没提交进代码（{}），补上就能过。提交它们之后点「重新检查」", files.len(), crate::new_files::names(files))
}

/// 合并前空跑发布脚本（见 site_deploy::deploy_preflight）。没过时再拿改动前的代码空跑一次：
/// 改动前能过，或者改动前卡在别的地方（excxh 改动前卡在没提交的数据文件，改动后提前卡在翻译检查）→ 这次改动的问题；
/// 两边卡在同一个地方（缺环境、要读没提交的配置、断网跑不动）→ 这个站空跑只能走到这，照常往下走。
/// 修主分支上线失败的那条（`fixing`）反过来：改动前的代码本来就卡着，改动后还卡在同一个地方＝没修好；
/// 过了那一步、停在后面（excxh 修好翻译后停在没提交的数据文件）→ 空跑只能验到这，以真正发布的结果为准
async fn preflight(site: &Site, site_dir: &Path, job: &Job, cb: &CodeBase, wt: &Path, base_sha: &str, item_id: &str, fixing: bool) -> Result<(), String> {
    let Err(e) = crate::site_deploy::deploy_preflight(site, wt, job).await else { return Ok(()) };
    if job.canceled() {
        return Err(e);
    }
    let dir = crate::sites::build_root(site_dir).join("work").join(format!("{item_id}-base"));
    crate::site_git::remove_worktree(&cb.main, &dir).await;
    if crate::site_git::worktree_at(&cb.main, &dir, base_sha, None).await.is_err() {
        return Err(e);
    }
    crate::site_git::share_node_modules(&cb.main, &dir);
    job.line("用改动前的代码再空跑一次，看是这次改动的问题还是这个站没法空跑");
    let base = crate::site_deploy::deploy_preflight(site, &dir, job).await;
    crate::site_git::remove_worktree(&cb.main, &dir).await;
    match base {
        Ok(()) => Err(e),
        Err(b) if fixing => {
            if crate::site_deploy::same_failure_in(&b, &dir, &e, wt) {
                job.line("改动后空跑还卡在原来失败的地方：主分支上线失败的问题没修好");
                Err(e)
            } else {
                job.line("改动前空跑卡在原来失败的地方，改动后过了那一步、停在别处（这个站空跑多半只能走到这）：以真正发布的结果为准");
                Ok(())
            }
        }
        // 卡在同一个地方：先看真发布是不是也会停在这（uiddo 的密钥权限不对：照样合并的话，改动进了主分支才发现发不出去）
        Err(b) if crate::site_deploy::same_failure_in(&b, &dir, &e, wt) => {
            if let Some(why) = crate::site_deploy::stuck_for_real(site, site_dir, &e) {
                job.line(&format!("{why}。改动前的代码也一样，真发布也会停在这：先不合并"));
                return Err(why);
            }
            // 不会：这个站空跑只能走到这（数据没提交进仓库、要读服务器上的配置、断网就跑不动），不算这次改动的问题
            job.line("改动前的代码空跑也卡在同一个地方：这个站的发布脚本空跑只能走到这，不算这次改动的问题，照常往下走");
            Ok(())
        }
        Err(_) => {
            job.line("改动前的代码空跑卡在别的地方，改动后提前失败了：是这次改动引起的");
            Err(e)
        }
    }
}

fn save_state(site_dir: &Path, s: &OpsState) {
    if let Ok(raw) = serde_json::to_vec_pretty(s) {
        let tmp = state_path(site_dir).with_extension("json.tmp");
        if std::fs::write(&tmp, raw).is_ok() {
            let _ = std::fs::rename(&tmp, state_path(site_dir));
        }
    }
}

/// `deferred`：这次因为额度用完 / 这 5 小时的 AI 轮数满了，该做的没做完：不更新「上次运行」，额度恢复后调度接着起它，
/// 不然剩下的要等到下一个周期（扫描明天、计划下周）
fn record_run(site_dir: &Path, rec: RunRecord, deferred: bool) {
    let mut s = load_state(site_dir);
    if !deferred {
        s.last.insert(rec.task.clone(), rec.started);
    }
    s.runs.insert(0, rec);
    // 托管页的执行记录图要看 30 天：一个站点一天可能跑好几样（扫描、体检、计划…），多留一些
    s.runs.truncate(200);
    save_state(site_dir, &s);
}

/// 这个站点最近的运营作业记录（新的在前）。
pub fn runs_of(site_dir: &Path) -> Vec<RunRecord> {
    load_state(site_dir).runs
}

pub fn period(schedule: &str) -> Option<u64> {
    match schedule {
        "daily" => Some(DAY),
        "weekly" => Some(7 * DAY),
        _ => None,
    }
}

/// 某个任务下一次到点的时刻：daily / weekly 是上次 + 周期；「days:N」是每 N 天；
/// 「weekly:D」「weekly:D:N」是每（N）周的第 D 天（1＝周一）——上次之后至少隔 7N−1 天、落在那一天（从那天 0 点起算）。
/// off 等没有周期的为 None。
pub fn next_due(schedule: &str, last: u64) -> Option<u64> {
    if let Some(n) = schedule.strip_prefix("days:").and_then(|d| d.parse::<u64>().ok()) {
        return Some(last + n.max(1) * DAY);
    }
    if let Some(rest) = schedule.strip_prefix("weekly:") {
        use chrono::{Datelike, TimeZone};
        let mut parts = rest.split(':');
        let day = parts.next()?.parse::<u32>().ok()?;
        let weeks = parts.next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(1).max(1);
        let t0 = last + (7 * weeks - 1) * DAY;
        let mut d = chrono::Local.timestamp_opt(t0 as i64, 0).single()?.date_naive();
        for _ in 0..7 {
            if d.weekday().number_from_monday() == day {
                break;
            }
            d = d.succ_opt()?;
        }
        let midnight = chrono::Local.from_local_datetime(&d.and_hms_opt(0, 0, 0)?).earliest()?.timestamp() as u64;
        return Some(midnight.max(t0));
    }
    period(schedule).map(|p| last + p)
}

/// 运营时段（"起-止" 本地整点，"22-6" 跨午夜）的起点和长度（秒）。空、写错、"0-24" 都是全天
pub fn ops_window(hours: &str) -> (u64, u64) {
    let mut p = hours.split('-').map(|x| x.trim().parse::<u64>().ok());
    match (p.next().flatten(), p.next().flatten(), p.next()) {
        (Some(a), Some(b), None) if a < 24 && b <= 24 && a != b % 24 => (a * 3600, ((b + 24 - a) % 24) * 3600),
        _ => (0, DAY),
    }
}

/// 这个站点每天固定在哪个时刻跑（当天 0 点起的秒数）：在运营时段里按站点 id 均匀错开、对齐到整 10 分，
/// 几十个站不会挤进同一轮。同一个站点的体检、计划、扫描用同一个时刻（同一轮按「先体检、再计划、再扫描」一个个起）
pub fn slot_of(site_id: &str, hours: &str) -> u64 {
    let (start, span) = ops_window(hours);
    let h = site_id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3));
    let steps = (span / 600).max(1);
    (start + (h % steps) * 600) % DAY
}

/// t 所在那一天（本地）的 slot 时刻
fn day_at(t: u64, slot: u64) -> u64 {
    use chrono::TimeZone;
    let Some(d) = chrono::Local.timestamp_opt(t as i64, 0).single() else { return t };
    let tm = chrono::NaiveTime::from_num_seconds_from_midnight_opt(slot as u32, 0).unwrap_or_default();
    chrono::Local.from_local_datetime(&d.date_naive().and_time(tm)).earliest().map(|x| x.timestamp() as u64).unwrap_or(t)
}

/// t 之后（含）第一次到 slot 的时刻
fn at_slot(t: u64, slot: u64) -> u64 {
    let a = day_at(t, slot);
    if a >= t { a } else { day_at(t + DAY, slot) }
}

/// 按站点的固定时刻排的下一次到点：每天的任务上次之后至少隔 8 小时、落在这个站的时刻上（每天同一时刻）；
/// 「每周几」的落在那一天的这个时刻。以前是「上次 + 周期」：第一次在几点跑，以后就永远在那个钟点，
/// 几十个站全挤在开着电脑的那几个小时里，一天的 AI 用量压进一两个 5 小时额度窗口
pub fn next_due_at(schedule: &str, last: u64, slot: u64) -> Option<u64> {
    let base = next_due(schedule, last)?;
    if schedule.starts_with("weekly:") {
        return Some(day_at(base, slot));
    }
    Some(at_slot(base.saturating_sub(16 * 3600), slot))
}

/// 某个任务现在该不该跑（错过的任务在下次启动时补跑一次）。
#[cfg(test)]
pub fn due(schedule: &str, last: u64, now: u64) -> bool {
    next_due(schedule, last).is_some_and(|t| now >= t)
}

/// 同一轮都到期时按这个顺序起（每站每轮只起一个）：先体检、再出计划，扫描执行时用得上当天的体检报告和新计划
/// （以前扫描排第一，出计划那天扫描先把上周剩下的做了，新计划要等到第二天）。
pub const TASKS: &[&str] = &["health", "plan", "scan", "report", "review"];

/// 任务周期。在托管方案里的站点：扫描（一轮：挑几条交给 AI 改、上线）按方案的运营节奏（每天，或每周某一天），
/// 体检每天，计划、周报、复盘每周；没托管的站点（你自己运营）：不做计划，其它按站点自己的周期（默认每周）。
pub fn schedule_of(site: &Site, task: &str, plan: Option<&crate::managed::ManagedGroup>) -> String {
    if let Some(g) = plan {
        return match task {
            "scan" if g.cadence == "weekly" => format!("weekly:{}:{}", g.cadence_day, g.cadence_every.max(1)),
            "scan" if g.cadence_every > 1 => format!("days:{}", g.cadence_every),
            "scan" | "health" => "daily".into(),
            _ => "weekly".into(),
        };
    }
    match task {
        "scan" => site.ops.scan.clone(),
        "health" => site.ops.health.clone(),
        "report" => site.ops.report.clone(),
        "review" => site.ops.review.clone(),
        _ => "off".into(),
    }
}

/// 这个站点下一次自动运行什么、什么时候（和调度循环同一套规则：每项任务上次运行 + 周期，没跑过的从导入时间算；
/// 没有数据源的只做体检和计划；上线后检查到期的优先）。托管暂停或站点停了就没有下一次。
/// 时间是「到点」的时刻：调度每 10 分钟看一次、客户端要开着，实际会晚几分钟。
/// `busy`：这个站点正在跑的运营任务和开始时间（任务做完才记「上次运行」，正在跑的这一次要当作已经开始了，
/// 不然下次还显示它自己）。
pub fn next_run(site: &Site, site_dir: &Path, plan: Option<&crate::managed::ManagedGroup>, busy: Option<(&str, u64)>, hours: &str) -> Option<(String, u64)> {
    let state = load_state(site_dir);
    let slot = slot_of(&site.id, hours);
    let has_data = !site.data.gsc_site.is_empty() || !site.data.ga4_property.is_empty() || !site.data.bing_site.is_empty();
    let watching = busy.is_some_and(|(t, _)| t == "watch");
    let mut best: Option<(String, u64)> = site_ops::load_queue(site_dir)
        .iter()
        .filter(|i| !watching && i.status == "deployed" && i.watch_due > 0 && (i.watched.is_empty() || i.watch_stage == 1))
        .map(|i| ("watch".to_string(), i.watch_due))
        .min_by_key(|x| x.1);
    for task in TASKS {
        if !matches!(*task, "health" | "plan") && !has_data {
            continue;
        }
        let mut last = state.last.get(*task).copied().unwrap_or(0).max(site.created_at);
        if let Some((t, started)) = busy {
            if t == *task {
                last = last.max(started);
            }
        }
        let Some(at) = next_due_at(&schedule_of(site, task, plan), last, slot) else { continue };
        if best.as_ref().is_none_or(|b| at < b.1) {
            best = Some((task.to_string(), at));
        }
    }
    best
}

pub fn task_label(task: &str) -> &'static str {
    match task {
        "scan" => "机会扫描",
        "health" => "站点体检",
        "report" => "周报",
        "review" => "效果复盘",
        "accept" => "确认改动",
        "accept_many" => "一起合并上线",
        "resolve" => "处理合不进去的改动",
        "plan" => "AI 制定计划",
        "cycle" => "立即执行一轮",
        "watch" => "上线后检查",
        "rollback" => "回滚",
        "recheck" => "重新检查",
        "batch" => "批量让 AI 改",
        "content_check" => "试运行正文改动",
        "content_apply" => "写入线上正文",
        _ => "运营任务",
    }
}

// ---------------------------------------------------------------------------
// 上下文
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Ctx {
    pub app: tauri::AppHandle,
}

impl Ctx {
    fn state(&self) -> tauri::State<'_, crate::AppState> {
        self.app.state::<crate::AppState>()
    }
    fn site_dir(&self, id: &str) -> PathBuf {
        self.state().sites.data_dir(id)
    }
    fn notify(&self, title: &str, body: &str) {
        crate::push::notify(&self.app, title, body);
    }
    /// 定时任务里的失败：同样的内容一段时间内只提醒一次（网络断一下午，不能每半小时响一次）
    fn notify_failure(&self, title: &str, body: &str) {
        static SENT: std::sync::Mutex<std::collections::BTreeMap<String, u64>> = std::sync::Mutex::new(std::collections::BTreeMap::new());
        let due = SENT.lock().map(|mut sent| failure_due(&mut sent, format!("{title}\n{body}"), now())).unwrap_or(true);
        if due {
            self.notify(title, body);
        }
    }
    pub(crate) fn emit_queue(&self, site_id: &str) {
        let q = site_ops::load_queue(&self.site_dir(site_id));
        let _ = self.app.emit("site-queue", serde_json::json!({ "site_id": site_id, "queue": q }));
    }
}

// ---------------------------------------------------------------------------
// 预算
// ---------------------------------------------------------------------------

#[derive(Serialize, Default, Clone, Debug)]
pub struct Budget {
    pub changes_used: u32,
    pub changes_limit: u32,
    pub tokens_used: u64,
    pub tokens_limit: u64,
}

pub fn budget(site: &Site, site_dir: &Path, convos: &crate::convo::ConvStore) -> Budget {
    let since = now().saturating_sub(7 * DAY);
    let q = site_ops::load_queue(site_dir);
    // 只算改出东西的（处理中的也算，免得同时跑的几条一起冲过上限）；失败的、你停掉的不占额度
    let changes = q.iter().filter(|i| i.worked_at >= since && matches!(i.status.as_str(), "working" | "proposed" | "merged" | "deployed" | "done" | "rolled_back")).count() as u32;
    let conn_id = crate::site_cmds::site_conn_id(&site.id);
    let tokens: u64 = convos
        .list()
        .into_iter()
        .filter(|c| c.conn_id == conn_id && c.origin == "ops" && c.updated_at >= since)
        .map(|c| if c.billed_tokens > 0 { c.billed_tokens } else { c.total_tokens })
        .sum();
    // 托管站点用所在方案的上限；站点数据目录是 <数据目录>/sites/<id>
    let group = site_dir.parent().and_then(Path::parent).and_then(|root| crate::managed::load(root).group_of(&site.id).cloned());
    let tokens_limit = group.as_ref().map(|g| g.tokens_per_week).unwrap_or(site.ops.budget.tokens_per_week);
    // 托管站点不再按条数封顶（节奏 × 每轮条数已经管住了 AI 做多少），只看 token；自己运营的站点沿用站点设置
    let changes_limit = if group.is_some() { 0 } else { site.ops.budget.changes_per_week };
    Budget { changes_used: changes, changes_limit, tokens_used: tokens, tokens_limit }
}

/// 托管自己跑时的额度：每周改动条数（0＝不限）和模型用量都管。
fn over_budget(b: &Budget) -> Option<String> {
    if b.changes_limit > 0 && b.changes_used >= b.changes_limit {
        return Some(format!("本周改动已达上限（{} 条）", b.changes_limit));
    }
    over_tokens(b)
}

/// 你手动交给 AI 时只看模型用量：改动条数的上限只约束托管自己跑。
fn over_tokens(b: &Budget) -> Option<String> {
    if b.tokens_limit > 0 && b.tokens_used >= b.tokens_limit {
        return Some(format!("本周模型用量已达上限（{} token）", b.tokens_limit));
    }
    None
}

// ---------------------------------------------------------------------------
// 启动任务
// ---------------------------------------------------------------------------

fn steps_for(task: &str) -> &'static [(&'static str, &'static str)] {
    match task {
        "scan" => &[("data", "拉取数据"), ("scan", "扫描机会"), ("work", "处理机会"), ("quality", "内容质检"), ("ship", "提交 / 上线")],
        "health" => &[("data", "拉取数据"), ("prepare", "准备代码"), ("install", "安装依赖"), ("build", "构建"), ("check", "检查"), ("report", "体检报告")],
        "report" => &[("data", "拉取数据"), ("report", "生成周报")],
        "review" => &[("data", "拉取数据"), ("review", "对比上线前后")],
        "accept" | "accept_many" => &[("merge", "合并"), ("prepare", "准备代码"), ("install", "安装依赖"), ("build", "构建"), ("check", "检查"), ("upload", "上传"), ("verify", "线上验收"), ("indexnow", "提交 IndexNow")],
        "rollback" => &[("revert", "回退提交"), ("prepare", "准备代码"), ("install", "安装依赖"), ("build", "构建"), ("check", "检查"), ("upload", "上传"), ("verify", "线上验收"), ("indexnow", "提交 IndexNow")],
        "work" => &[("work", "AI 改动"), ("install", "安装依赖"), ("build", "构建"), ("check", "检查"), ("quality", "内容质检"), ("ship", "上线 / 等你确认"), ("verify", "线上验收")],
        "batch" => &[("work", "AI 改动"), ("install", "安装依赖"), ("build", "构建"), ("check", "检查"), ("quality", "内容质检"), ("ship", "上线 / 等你确认"), ("verify", "线上验收")],
        "resolve" => &[("rebase", "接到最新代码"), ("work", "AI 重做"), ("install", "安装依赖"), ("build", "构建"), ("check", "检查"), ("quality", "内容质检"), ("ship", "上线 / 等你确认"), ("verify", "线上验收")],
        "recheck" => &[("work", "AI 的改动"), ("install", "安装依赖"), ("build", "构建"), ("check", "检查"), ("quality", "内容质检"), ("ship", "上线 / 等你确认"), ("verify", "线上验收")],
        "plan" => &[("data", "拉取数据"), ("plan", "AI 制定计划")],
        "cycle" => &[("data", "拉取数据"), ("plan", "AI 制定计划"), ("work", "AI 改动并检查"), ("quality", "内容质检"), ("ship", "上线 / 等你确认"), ("verify", "线上验收")],
        "watch" => &[("watch", "上线后检查")],
        "content_check" => &[("check", "试运行")],
        "content_apply" => &[("check", "试运行"), ("apply", "写入线上"), ("verify", "线上验收"), ("indexnow", "提交 IndexNow")],
        _ => &[],
    }
}

/// 一个运营作业最多跑多久：到点就停掉里面的命令和 AI 回合，按失败收尾，不让站点被一个卡死的作业占着。
const MAX_JOB_DURATION: Duration = Duration::from_secs(3 * 60 * 60);
/// 调度同时最多起几个「重」运营作业（要构建站点或跑 AI 的：扫描、体检、计划、上线……）的上限的上限：
/// 再多也是撞模型那边的限流，总量不变只是挤成一段。轻任务（见 light_task）不占名额也不受它限制；手动点的不算在内、也不受它限制
pub const PARALLEL_JOBS_MAX: usize = 8;

/// 同时最多起几个重作业：托管设置里填了就用填的，没填（0）按这台电脑算（见 auto_parallel）
pub fn parallel_jobs(cfg: &crate::managed::ManagedConfig) -> usize {
    if cfg.parallel_jobs > 0 {
        (cfg.parallel_jobs as usize).clamp(1, PARALLEL_JOBS_MAX)
    } else {
        auto_parallel(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4), total_memory_gb())
    }
}

/// 按核数和内存算：一个构建占一两个核、一两 GB，留三分之二的核给系统和你自己用；每 8 GB 内存一个。
/// 两者取小，再压到 2–8 之间（内存查不到就只看核数）
pub fn auto_parallel(cores: usize, mem_gb: Option<u64>) -> usize {
    let by_cores = cores / 3;
    let by_mem = mem_gb.map(|g| (g / 8) as usize).unwrap_or(usize::MAX);
    by_cores.min(by_mem).clamp(2, PARALLEL_JOBS_MAX)
}

/// 这台电脑的内存（GB）：macOS 问 sysctl，Linux 读 /proc/meminfo，别的系统查不到
pub fn total_memory_gb() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("sysctl").args(["-n", "hw.memsize"]).output().ok()?;
        return String::from_utf8_lossy(&out.stdout).trim().parse::<u64>().ok().map(|b| b >> 30);
    }
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/meminfo").ok()?;
        let kb = s.lines().find_map(|l| l.strip_prefix("MemTotal:")).and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())?;
        return Some(kb >> 20);
    }
    #[allow(unreachable_code)]
    None
}

/// 不构建、不跑 AI 的轻任务：周报、复盘只拉数据算一算，上线后检查只看线上页面（要回滚会另起回滚作业）。
/// 它们几秒到几分钟就完，不占调度的并发名额
pub fn light_task(task: &str) -> bool {
    matches!(task, "report" | "review" | "watch")
}

/// 开一个运营作业（后台跑，立即返回作业 id）。
pub fn start(ctx: Ctx, site_id: &str, task: &str, trigger: &str, item_id: Option<String>) -> Result<String, String> {
    start_with_model(ctx, site_id, task, trigger, item_id, None)
}

/// 「执行但不上线」的站点：这一轮照方案规则判定、照常做内容质检（只记分数，不交回重写），但最后不上线，都留给你确认。
static HOLD: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// 作业超时被 Pilot 强停的站点：这期间 AI 回合报的「被停止」不是人停的（失败原因写成可自动重试的）
static KILLED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
fn mark_killed(site_id: &str) {
    let mut k = KILLED.lock().unwrap();
    if !k.iter().any(|s| s == site_id) {
        k.push(site_id.to_string());
    }
}
fn was_killed(site_id: &str) -> bool {
    KILLED.lock().unwrap().iter().any(|s| s == site_id)
}
fn clear_killed(site_id: &str) {
    KILLED.lock().unwrap().retain(|s| s != site_id);
}

fn held(site_id: &str) -> bool {
    HOLD.lock().unwrap().iter().any(|s| s == site_id)
}

/// 你在 Pilot 里手动点开的作业（trigger = "manual"）：改好等你确认时不再发 Telegram，你人就在电脑前。
static MANUAL: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn by_hand(site_id: &str) -> bool {
    MANUAL.lock().unwrap().iter().any(|s| s == site_id)
}

/// 临时换模型的作业：（brain, model），只在这个作业里用、不改站点和方案设置，作业结束就恢复。
static MODEL_OVERRIDE: std::sync::Mutex<Vec<(String, (String, String))>> = std::sync::Mutex::new(Vec::new());

fn model_override(site_id: &str) -> Option<(String, String)> {
    MODEL_OVERRIDE.lock().unwrap().iter().find(|(s, _)| s == site_id).map(|(_, m)| m.clone())
}

fn set_model_override(site_id: &str, m: Option<(String, String)>) {
    let mut v = MODEL_OVERRIDE.lock().unwrap();
    v.retain(|(s, _)| s != site_id);
    if let Some(m) = m {
        v.push((site_id.to_string(), m));
    }
}

/// 临时换模型时一起选的推理强度（空＝跟随模型默认；API 模型带 api: 前缀，和对话里一样）。只对临时选的那个模型生效。
static EFFORT_OVERRIDE: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// 主模型因为短时间好不了的原因失败（余额不足、密钥不对、客户端没登录、模型用不了）：记一段时间，
/// 这期间同一个主模型直接用备用模型，不再每条任务都先失败一次、留一个空会话。充值 / 修好后最多这么久就恢复用它。
static MODEL_DOWN: std::sync::Mutex<Vec<(String, u64, String)>> = std::sync::Mutex::new(Vec::new());
const MODEL_DOWN_SECS: u64 = 30 * 60;

fn model_key(m: &(String, String)) -> String {
    if m.0=="antigravity" {return agy_key(m,&crate::agy_accounts::active_id())}
    format!("{}::{}", m.0, m.1)
}

fn agy_key(m:&(String,String),id:&str)->String{format!("{}::{}@{}",m.0,m.1,id)}
pub fn agy_limited(m:&(String,String),id:&str)->bool{
    let key=agy_key(m,id);
    MODEL_LIMIT.lock().unwrap().iter().any(|(k,t)|k==&key&&*t>now())
}

/// 报错是不是短时间好不了的那种；是就返回一句说明（和前端 opsErrorHint 认的是同一类）。限流、服务商临时故障不算。
pub fn persistent_failure(e: &str) -> Option<&'static str> {
    let l = e.to_lowercase();
    if ["credit balance is too low", "insufficient_quota", "insufficient quota", "insufficient balance", "insufficient funds", "余额不足", "账户余额", "payment required", "http 402"].iter().any(|k| l.contains(k)) {
        return Some("余额不足");
    }
    if ["invalid api key", "invalid x-api-key", "invalid_api_key", "incorrect api key", "authentication_error", "authentication error", "http 401", "密钥无效", "密钥错误"].iter().any(|k| l.contains(k)) {
        return Some("API 密钥无效");
    }
    if l.contains("organization has disabled claude subscription access") {
        return Some("所在组织已禁用 Claude Code 订阅访问");
    }
    if ["not logged in", "please run /login", "claude login", "未登录"].iter().any(|k| l.contains(k)) {
        return Some("客户端没登录");
    }
    if l.contains("验证 antigravity 账号") || crate::brains::antigravity_needs_verification(&l) {
        return Some("Google 账号要先完成 Antigravity 验证");
    }
    // Anthropic：「This organization can't receive replies from Claude right now…Verification Portal」——组织要管理员先去验证
    if ["can't receive replies", "cannot receive replies", "verification portal", "organization has been disabled", "organization is disabled"].iter().any(|k| l.contains(k)) {
        return Some("API 账号所在的组织要先完成验证");
    }
    // 只认明确说模型不存在的：「MCP server not found」这类含 model 字样的别的错误不算（会把主模型全局停 30 分钟）
    let about_model = l.contains("model") && !l.contains("mcp") && !l.contains("server") && !l.contains("file") && !l.contains("tool");
    if ["unknown model", "模型不存在", "model not found", "model_not_found", "no such model"].iter().any(|k| l.contains(k)) || (about_model && ["not found", "does not exist", "not available"].iter().any(|k| l.contains(k))) {
        return Some("模型用不了");
    }
    None
}

/// 这个模型现在是不是记成用不了（返回原因）
pub fn model_down(m: &(String, String)) -> Option<String> {
    let k = model_key(m);
    let mut v = MODEL_DOWN.lock().unwrap();
    v.retain(|(_, until, _)| *until > now());
    v.iter().find(|(x, _, _)| *x == k).map(|(_, _, why)| why.clone())
}

fn mark_down(m: &(String, String), why: &str) {
    let k = model_key(m);
    let mut v = MODEL_DOWN.lock().unwrap();
    v.retain(|(x, _, _)| *x != k);
    v.push((k, now() + MODEL_DOWN_SECS, why.to_string()));
}

fn clear_down(m: &(String, String)) {
    let k = model_key(m);
    MODEL_DOWN.lock().unwrap().retain(|(x, _, _)| *x != k);
}

/// 订阅额度窗口：Claude 这类订阅按 5 小时重置
pub const AI_WINDOW: u64 = 5 * 60 * 60;
/// 额度用完了、报错里却没给恢复时间：先停这么久再试
const LIMIT_UNKNOWN_SECS: u64 = 30 * 60;

/// 模型额度用完了（订阅窗口触顶、限流）：（模型，到什么时候）。这期间托管不再用它开新的 AI 回合——
/// 不然后面到点的任务一个个开会话、一个个失败。到点自动恢复；只记在内存里，重启后第一轮再撞上会重新记
static MODEL_LIMIT: std::sync::Mutex<Vec<(String, u64)>> = std::sync::Mutex::new(Vec::new());

pub fn model_limited(m: &(String, String)) -> Option<u64> {
    let k = model_key(m);
    let mut v = MODEL_LIMIT.lock().unwrap();
    v.retain(|(_, until)| *until > now());
    v.iter().find(|(x, _)| *x == k).map(|(_, u)| *u)
}

/// 记下这个模型额度用完了；reset 是报错里给的恢复时间（秒，拿不到是 0）。返回到什么时候
fn mark_limited(m: &(String, String), reset: i64) -> u64 {
    let until = if reset > now() as i64 { reset as u64 + 60 } else { now() + LIMIT_UNKNOWN_SECS };
    let k = model_key(m);
    let mut v = MODEL_LIMIT.lock().unwrap();
    v.retain(|(x, _)| *x != k);
    v.push((k, until));
    until
}

/// 额度用完的模型里最晚恢复的时间（托管页显示用；0＝没有）
pub fn limited_until() -> u64 {
    let mut v = MODEL_LIMIT.lock().unwrap();
    v.retain(|(_, until)| *until > now());
    v.iter().map(|(_, u)| *u).max().unwrap_or(0)
}

/// 「17:40」「明天 03:10」「11月20日 09:00」
fn clock(t: u64) -> String {
    use chrono::TimeZone;
    let Some(d) = chrono::Local.timestamp_opt(t as i64, 0).single() else { return String::new() };
    match (d.date_naive() - chrono::Local::now().date_naive()).num_days() {
        0 => d.format("%H:%M").to_string(),
        1 => d.format("明天 %H:%M").to_string(),
        _ => d.format("%-m月%-d日 %H:%M").to_string(),
    }
}

fn limit_err(until: u64) -> String {
    format!("{}{} 恢复，到时候自动接着做", site_ops::AI_LIMIT, clock(until))
}

/// 这个站点现在开不了 AI：主模型额度用完、又没有还能用的备用模型时，返回恢复时间
pub fn site_ai_limited(site: &Site, data_dir: &Path) -> Option<u64> {
    let (primary, fallback) = models_for(site, data_dir).ok()?;
    if crate::agy_accounts::enabled(&primary) && crate::agy_accounts::has_alternative(&primary) {return None}
    let p = model_limited(&primary)?;
    match fallback {
        // 备用模型也用不了（余额、密钥、组织要验证）：等主模型恢复
        Some(fb) if model_down(&fb).is_none() => model_limited(&fb).map(|f| f.min(p)),
        _ => Some(p),
    }
}

/// 这个模型现在能用：额度没用完，也没有短时间好不了的问题
fn usable(m: &(String, String)) -> bool {
    (model_limited(m).is_none() || (crate::agy_accounts::enabled(m) && crate::agy_accounts::has_alternative(m))) && model_down(m).is_none()
}

/// 用备用模型跑一轮：它也因为短时间好不了的原因失败（余额、密钥、组织要验证）就记下来，这段时间不再换它
async fn run_fallback(ctx: &Ctx, site: &Site, perm: &str, work_dir: &str, message: String, fb: &(String, String)) -> Result<(String, crate::convo::Conversation), String> {
    let r = run_conversation_with(ctx, site, perm, work_dir, message, fb).await;
    match &r {
        Ok(_) => clear_down(fb),
        Err(e) => {
            if let Some(why) = persistent_failure(e) {
                mark_down(fb, why);
                ctx.state().site_jobs.line(&ctx.app, &site.id, &format!("备用模型 {} 用不了（{why}），{} 分钟内不再换它", model_label(fb), MODEL_DOWN_SECS / 60));
            }
        }
    }
    r
}

/// 托管同时最多跑几个 AI 回合（所有站点合计）
pub fn ai_parallel(cfg: &crate::managed::ManagedConfig) -> usize {
    (cfg.ai_parallel as usize).clamp(1, PARALLEL_JOBS_MAX)
}

/// 最近 5 小时托管开了几轮 AI（ops 会话，含你手动点的）；到了上限再给出什么时候能再开一轮（0＝没到上限）
pub fn ai_window(convos: &crate::convo::ConvStore, cfg: &crate::managed::ManagedConfig) -> (usize, u64) {
    let since = now().saturating_sub(AI_WINDOW);
    let mut ts: Vec<u64> = convos.list().into_iter().filter(|c| c.origin == "ops" && c.created_at >= since).map(|c| c.created_at).collect();
    ts.sort_unstable();
    (ts.len(), window_free_at(&ts, cfg.ai_per_window as usize))
}

/// 已按时间排好的最近 5 小时的开始时间里，到了 cap 轮的话，最早什么时候能再开一轮
fn window_free_at(ts: &[u64], cap: usize) -> u64 {
    if cap > 0 && ts.len() >= cap { ts[ts.len() - cap] + AI_WINDOW } else { 0 }
}

/// 要用 AI 的事现在开不开：额度用完了、或（自动跑的）这 5 小时托管的 AI 轮数满了，返回（到什么时候，说明）。
/// 你手动点的不受轮数限制
fn ai_wait(st: &crate::AppState, site: &Site, scheduled: bool) -> Option<(u64, String)> {
    if let Some(until) = site_ai_limited(site, &st.data_dir) {
        return Some((until, limit_err(until)));
    }
    if !scheduled {
        return None;
    }
    let cfg = crate::managed::load(&st.data_dir);
    let (used, free_at) = ai_window(&st.convos, &cfg);
    (free_at > 0).then(|| (free_at, format!("{}最近 5 小时已经跑了 {used} 轮（上限 {}），{} 后接着做，余下的额度留给你自己用", site_ops::AI_WINDOW_FULL, cfg.ai_per_window, clock(free_at))))
}

/// 正在跑的托管 AI 回合数
static AI_RUNNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn ai_running() -> usize {
    AI_RUNNING.load(std::sync::atomic::Ordering::SeqCst)
}

/// 占着一个 AI 名额，回合结束（不管成败、被停）就还回去
struct AiSlot;

impl Drop for AiSlot {
    fn drop(&mut self) {
        AI_RUNNING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// 等一个 AI 名额：托管同时只跑这么多个 AI 回合（所有站点合计）。订阅额度按总量算，几个站一起跑只是把用量挤进同一个窗口，
/// 还会和你自己的对话抢。构建、检查这些不受它限制，照样并行
async fn ai_slot(ctx: &Ctx, site: &Site) -> Result<AiSlot, String> {
    use std::sync::atomic::Ordering::SeqCst;
    let st = ctx.state();
    let mut told = false;
    loop {
        let cap = ai_parallel(&crate::managed::load(&st.data_dir));
        let cur = AI_RUNNING.load(SeqCst);
        if cur < cap && AI_RUNNING.compare_exchange(cur, cur + 1, SeqCst, SeqCst).is_ok() {
            return Ok(AiSlot);
        }
        if st.site_jobs.is_canceled(&site.id) {
            return Err("已取消".into());
        }
        if !told {
            st.site_jobs.line(&ctx.app, &site.id, &format!("别的站点的 AI 正在跑（托管同时最多跑 {cap} 个），排队等着"));
            told = true;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// 这次运行因为额度停下、该做的没做完的站点（作业收尾时取走，见 record_run 的 deferred）
static DEFERRED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn defer_run(site_id: &str) {
    let mut v = DEFERRED.lock().unwrap();
    if !v.iter().any(|x| x == site_id) {
        v.push(site_id.to_string());
    }
}

fn take_deferred(site_id: &str) -> bool {
    let mut v = DEFERRED.lock().unwrap();
    let had = v.iter().any(|x| x == site_id);
    v.retain(|x| x != site_id);
    had
}

fn model_label(m: &(String, String)) -> String {
    if m.1.is_empty() { format!("{} · 默认模型", m.0) } else { format!("{} · {}", m.0, m.1) }
}

fn effort_override(site_id: &str) -> String {
    EFFORT_OVERRIDE.lock().unwrap().iter().find(|(s, _)| s == site_id).map(|(_, e)| e.clone()).unwrap_or_default()
}

fn set_effort_override(site_id: &str, e: String) {
    let mut v = EFFORT_OVERRIDE.lock().unwrap();
    v.retain(|(s, _)| s != site_id);
    if !e.is_empty() {
        v.push((site_id.to_string(), e));
    }
}

/// 同 start，可以给这个作业临时指定模型（「待处理」里每批交给 AI 时选的）。
pub fn start_with_model(ctx: Ctx, site_id: &str, task: &str, trigger: &str, item_id: Option<String>, model: Option<(String, String)>) -> Result<String, String> {
    start_with_pick(ctx, site_id, task, trigger, item_id, model.map(|(b, m)| (b, m, String::new())))
}

/// 同 start_with_model，再带上推理强度：（brain, model, effort）。
pub fn start_with_pick(ctx: Ctx, site_id: &str, task: &str, trigger: &str, item_id: Option<String>, pick: Option<(String, String, String)>) -> Result<String, String> {
    let st = ctx.state();
    let site = st.sites.get(site_id)?;
    let job = st.site_jobs.start(Some(ctx.app.clone()), site_id, &format!("ops:{task}"), task_label(task), steps_for(task))?;
    if let Some(ids) = item_id.as_deref().filter(|s| !s.is_empty() && *s != "hold") {
        job.set_items(ids.split(',').map(str::to_string).collect());
    }
    // 一个站点同时只有一个作业，按站点记就够；没指定的作业也要清掉，免得用上一次的
    set_effort_override(site_id, pick.as_ref().map(|(_, _, e)| e.clone()).unwrap_or_default());
    set_model_override(site_id, pick.map(|(b, m, _)| (b, m)));
    {
        let mut h = HOLD.lock().unwrap();
        h.retain(|s| s != site_id);
        if task == "cycle" && item_id.as_deref() == Some("hold") {
            h.push(site_id.to_string());
        }
        let mut m = MANUAL.lock().unwrap();
        m.retain(|s| s != site_id);
        if trigger == "manual" {
            m.push(site_id.to_string());
        }
    }
    let id = job.id.clone();
    let (task, trigger) = (task.to_string(), trigger.to_string());
    tauri::async_runtime::spawn(async move {
        // 作业跑着的时候不让电脑自动睡眠（睡过去 AI 回合和构建会被打断）
        let _awake = crate::background::job_guard();
        let started = now();
        let site_dir = ctx.site_dir(&site.id);
        // 任务本体放进单独的协程：里面 panic 了也能走到 job.finish，不会让作业一直显示「进行中」直到重启
        let mut body = {
            let (ctx, site, job, task, trigger) = (ctx.clone(), site.clone(), job.clone(), task.clone(), trigger.clone());
            tokio::spawn(async move {
                match task.as_str() {
                    "scan" => scan(&ctx, &site, &job, &trigger).await,
                    "health" => health(&ctx, &site, &job).await,
                    "report" => report(&ctx, &site, &job).await,
                    "review" => review(&ctx, &site, &job).await,
                    "work" => work_one(&ctx, &site, &job, item_id.as_deref().unwrap_or_default()).await,
                    "recheck" => recheck(&ctx, &site, &job, item_id.as_deref().unwrap_or_default()).await,
                    "batch" => work_many(&ctx, &site, &job, item_id.as_deref().unwrap_or_default()).await,
                    "plan" => plan(&ctx, &site, &job).await,
                    "cycle" => cycle(&ctx, &site, &job).await,
                    "watch" => watch(&ctx, &site, &job).await,
                    "accept" => accept_with(&ctx, &site, &job, item_id.as_deref().unwrap_or_default(), false, if trigger == "schedule" { Pull::Auto } else { Pull::Manual }).await,
                    "accept_many" => accept_many(&ctx, &site, &job, item_id.as_deref().unwrap_or_default()).await,
                    "resolve" => resolve(&ctx, &site, &job, item_id.as_deref()).await,
                    "rollback" => rollback(&ctx, &site, &job, item_id.as_deref().unwrap_or_default()).await,
                    "content_check" => content_check(&ctx, &site, &job, item_id.as_deref().unwrap_or_default()).await,
                    "content_apply" => content_apply(&ctx, &site, &job, item_id.as_deref().unwrap_or_default()).await,
                    _ => Err("未知的运营任务".into()),
                }
            })
        };
        let r: Result<String, String> = match tokio::time::timeout(MAX_JOB_DURATION, &mut body).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) if e.is_panic() => Err("Pilot 内部出错，这个任务已停止；详情见日志".into()),
            Ok(Err(_)) => Err("任务被中止".into()),
            Err(_) => {
                // 先停掉正在跑的命令和 AI 回合，给它一点时间自己收尾（会话状态能正常落库），再强行中止
                mark_killed(&site.id);
                ctx.state().site_jobs.kill(&site.id);
                let _ = tokio::time::timeout(Duration::from_secs(60), &mut body).await;
                body.abort();
                Err(format!("超过 {} 小时还没结束，已停止；详情见作业日志和会话", MAX_JOB_DURATION.as_secs() / 3600))
            }
        };
        // 作业超时被强停、Pilot 内部出错：任务体没机会把条目收尾，会一直停在「AI 处理中」。按启动恢复那套处理
        let why = match &r { Err(e) if e.starts_with("超过") => "作业超时被停止时", Err(e) if e.starts_with("Pilot 内部出错") => "Pilot 内部出错时", _ => "上次 Pilot 退出或重启时" };
        if r.is_err() && settle_site_interrupted(&ctx.state().sites.data_dir(&site.id), why) {
            ctx.emit_queue(&site.id);
        }
        let res = r.as_ref().map(|_| ()).map_err(|e| e.clone());
        clear_killed(&site.id);
        set_model_override(&site.id, None);
        set_effort_override(&site.id, String::new());
        HOLD.lock().unwrap().retain(|s| s != &site.id);
        MANUAL.lock().unwrap().retain(|s| s != &site.id);
        job.finish(&res);
        let deferred = take_deferred(&site.id) || r.as_ref().is_err_and(|e| e.contains(site_ops::AI_LIMIT));
        if matches!(task.as_str(), "scan" | "health" | "report" | "review" | "plan" | "cycle") {
            record_run(
                &site_dir,
                RunRecord {
                    id: job.id.clone(),
                    task: task.clone(),
                    trigger: trigger.clone(),
                    started,
                    finished: now(),
                    ok: r.is_ok(),
                    summary: r.clone().unwrap_or_default(),
                    error: r.clone().err().unwrap_or_default(),
                },
                deferred,
            );
        }
        if let Err(e) = &r {
            // 额度用完停下的到点自动接着做、网络问题没上线的过半小时自己再试，都不提醒（几个小时还没好才提醒）
            let quiet = ship_network(e) && site_ops::load_queue(&ctx.site_dir(&site.id)).iter().any(|i| stuck_unshipped(i) && i.ship_quiet_until > now());
            if trigger == "schedule" && !e.contains(site_ops::AI_LIMIT) && !quiet {
                ctx.notify_failure(&format!("{} · {}失败", site.name, task_label(&task)), &brief(e));
            }
        }
        ctx.emit_queue(&site.id);
        // 这次有改动合进了主分支：剩下的待确认改动要是因此合不进去了，接着自动处理（见 resolve）
        if r.is_ok() && matches!(task.as_str(), "accept" | "accept_many" | "cycle" | "work" | "batch" | "recheck" | "scan") && !conflicting(&site, &site_dir).await.is_empty() {
            // 接着你手动的操作自动处理冲突：同样算手动，改好不发 Telegram
            if let Err(e) = start(ctx.clone(), &site.id, "resolve", if trigger == "manual" { "manual" } else { "auto" }, None) {
                eprintln!("[ops] 处理冲突没启动：{e}");
            }
        }
    });
    Ok(id)
}

async fn refresh_data(ctx: &Ctx, site: &Site, job: &Job) {
    job.step("data", "running", "");
    let meta = crate::site_data::refresh(site, &ctx.state().conns, &ctx.state().sites, &ctx.site_dir(&site.id), false).await;
    let errs: Vec<String> = [("GA4", &meta.ga4.error), ("Search Console", &meta.gsc.error), ("Bing", &meta.bing.error)]
        .iter()
        .filter(|(_, e)| !e.is_empty())
        .map(|(l, e)| format!("{l}：{e}"))
        .collect();
    for e in &errs {
        job.line(e);
    }
    job.step("data", if errs.is_empty() { "ok" } else { "failed" }, &errs.join("；"));
}

// ---------------------------------------------------------------------------
// 机会扫描
// ---------------------------------------------------------------------------

/// 相关度（0–3）低于这个就算「和站点定位基本无关」，扫描时不入队
const OFFTOPIC_BELOW: f64 = 0.75;

async fn scan(ctx: &Ctx, site: &Site, job: &Job, trigger: &str) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    refresh_data(ctx, site, job).await;
    job.step("scan", "running", "");
    // 页面体检（结构化数据、图片）一周才定时跑一次：报告超过一天就先用最近一次上线的产物重查，
    // 别拿旧报告出任务（xtexe 拿 6 天前的报告派了「缺 datePublished」，其实早修好了）
    let report = crate::page_audit::load(&site_dir);
    if report.checked_at + DAY < now() || report.v < crate::page_audit::AUDIT_V {
        if let Ok(out) = crate::syndicate::built_out(&ctx.state(), site) {
            let closed = crate::page_audit::refresh(site, &site_dir, out).await;
            if closed > 0 {
                job.line(&format!("体检报告超过一天，用最近一次上线的产物重查：{closed} 条结构化数据 / 图片任务清单里的页面已经没有问题了，标为完成"));
                ctx.emit_queue(&site.id);
            }
        }
    }
    let mut opps = crate::site_data::ranked_opportunities(site, &site_dir).await;
    // 内容过时要读页面的标题和更新日期：用最近一次上线的构建产物（没有就用代码目录里的）
    if let Ok(out) = crate::syndicate::built_out(&ctx.state(), site) {
        let facts = crate::site_make::page_facts(&out);
        opps.extend(site_ops::stale_opportunities(site, &site_dir, &facts, chrono::Local::now().date_naive()));
    }
    // 托管方案开了「跳过无关搜索词」：判断模型认为和站点定位基本无关的不交给 AI（看板里照样列出来、标明相关度低），省下改动额度
    let skip = crate::managed::load(&ctx.state().data_dir).group_of(&site.id).is_some_and(|g| g.skip_offtopic);
    let (wanted, offtopic): (Vec<_>, Vec<_>) = opps.iter().cloned().partition(|o| !skip || o.relevance.is_none_or(|r| r >= OFFTOPIC_BELOW));
    // 正在带来点击、点击率也正常的页面，不为它排改标题的任务
    let guards = crate::page_guard::load(&ctx.state().data_dir, &site_dir, &site.domain, &site_ops::load_queue(&site_dir), now());
    let wanted: Vec<Opportunity> = wanted.into_iter().filter(|o| !crate::page_guard::needless(o, &guards)).collect();
    let added = site_ops::enqueue(&site_dir, &wanted, now(), COOLDOWN)?;
    job.line(&format!("发现 {} 个机会，新入队 {} 个", opps.len(), added.len()));
    // 两周前的计划里还没做的：过期撤掉，不然每周多出来的计划项越积越多、永远排在数据规则的机会前面
    let cutoff = now().saturating_sub(14 * DAY);
    let expired = site_ops::drop_open_where(&site_dir, |i| i.opp.kind == "plan" && i.created_at < cutoff)?;
    if expired > 0 {
        job.line(&format!("撤掉 {expired} 条两周前的计划项（没做完就过期了，下次计划会重新安排）"));
    }
    if !offtopic.is_empty() {
        job.line(&format!("{} 个机会的搜索词和站点定位基本无关（判断模型 Jev），没有入队", offtopic.len()));
    }
    job.step("scan", "ok", &format!("新入队 {} 个", added.len()));
    ctx.emit_queue(&site.id);
    if site.ops.level < 2 {
        job.step("work", "skipped", "第 1 档只分析，不处理");
        job.step("ship", "skipped", "");
        return Ok(format!("发现 {} 个机会，新入队 {} 个", opps.len(), added.len()));
    }
    // 托管停着（方案暂停或这个站点单独停止）：只找机会，不交给 AI；想改哪条在「未处理的机会」里手动点
    if let Some(g) = group_rules(ctx, site).filter(|g| !g.active_for(&site.id)) {
        let why = if g.paused { "托管方案已暂停" } else { "这个站点的托管已停止" };
        job.step("work", "skipped", &format!("{why}，只找机会不改"));
        job.step("quality", "skipped", "");
        job.step("ship", "skipped", "");
        return Ok(format!("发现 {} 个机会，新入队 {} 个（{why}，没有交给 AI；想改哪条在「未处理的机会」里手动点）", opps.len(), added.len()));
    }
    let (done, notes, stopped) = work_queue(ctx, site, job, trigger).await;
    match &stopped {
        Some(why) if done == 0 => job.step("work", "failed", why),
        _ => job.step("work", "ok", &format!("处理了 {done} 个")),
    }
    let proposed = site_ops::load_queue(&site_dir).iter().filter(|i| i.status == "proposed").count();
    if trigger == "schedule" && done > 0 {
        ctx.notify(&format!("{} · 机会扫描完成", site.name), &format!("处理了 {done} 个机会，{proposed} 条等你确认"));
    }
    Ok(format!("新入队 {} 个，处理 {done} 个。{}", added.len(), notes.join("；")))
}

/// 站点代码里「一篇一个文件」的内容（md / mdx …）的文件名（小写，index.md 取所在目录名）。
/// 这种页面各改各的文件，不会互相冲突，批量时不用合成一条；只有页面没有自己的内容文件（模板 / 代码生成的）才合。
async fn content_stems(ctx: &Ctx, site: &Site) -> std::collections::HashSet<String> {
    let gh = ctx.state().conns.get(&site.gh_conn_id).ok();
    let Ok(dir) = crate::site_git::code_dir(site, gh.as_ref()) else { return Default::default() };
    let out = crate::site_git::git_ok(&dir, &["ls-files"], "").await.unwrap_or_default();
    let mut set = std::collections::HashSet::new();
    for l in out.lines() {
        let p = Path::new(l.trim());
        if !p.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "md" | "mdx" | "markdown" | "mdoc")) {
            continue;
        }
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let name = if stem.eq_ignore_ascii_case("index") { p.parent().and_then(|d| d.file_name()).and_then(|s| s.to_str()).unwrap_or("") } else { stem };
        if !name.is_empty() {
            set.insert(name.to_ascii_lowercase());
        }
    }
    set
}

fn has_own_file(stems: &std::collections::HashSet<String>, page: &str) -> bool {
    let last = page.split(['?', '#']).next().unwrap_or("").trim_end_matches('/').rsplit('/').next().unwrap_or("").to_ascii_lowercase();
    !last.is_empty() && stems.contains(&last)
}

/// 按分数挑前 N 个还没处理的条目，按站点档位处理（改、检查、提 PR / 上线）。返回（处理了几个，说明，因预算停下的原因）。
async fn work_queue(ctx: &Ctx, site: &Site, job: &Job, trigger: &str) -> (usize, Vec<String>, Option<String>) {
    let site_dir = ctx.site_dir(&site.id);
    // 全托管：只挑方案允许的动作
    let rules = group_rules(ctx, site);
    // 托管方案：失败原因和任务本身无关的（中断、没建 git 仓库、模型临时用不了）放回排队重做一次，不用你手动点
    if rules.is_some() {
        if let Ok(ids) = site_ops::requeue_retryable(&site_dir, now(), || repo_ready(site)) {
            if !ids.is_empty() {
                job.line(&format!("{} 条上次因为中断、环境或模型问题失败的，放回排队重做一次", ids.len()));
            }
        }
    }
    if rules.is_some() {
        if let Some(err) = site_build_broken(site, &site_dir) {
            let why = format!("站点自己的构建 / 检查没通过（每日体检：{err}），AI 改什么都会卡在这一步，这一轮先不让 AI 改；在站点设置里修好构建或检查命令后会接着做");
            job.line(&why);
            return (0, vec![why], None);
        }
    }
    // 这个站现在发不了（服务器还没授权）：改好了也上不了线，先不让 AI 改，也不花额度
    if rules.is_some() {
        if let Some(why) = crate::site_deploy::deploy_blocker(site, &ctx.state().conns) {
            job.line(&why);
            return (0, vec![why], None);
        }
    }
    // 已经有改好的条目因为本地文件夹不干净上不了线：先别让 AI 接着改新的，不然越堆越多、白花额度；文件夹干净了调度会先把卡住的接着上线
    if rules.is_some() && site.source == "local" {
        let stuck_items: Vec<QueueItem> = site_ops::load_queue(&site_dir).into_iter().filter(|i| i.status == "proposed" && i.verdict.starts_with("自动上线失败：站点文件夹")).collect();
        let stuck = stuck_items.len();
        if stuck > 0 && !local_ready_now(site, stuck_items.first().map(|i| i.branch.as_str())).await {
            let why = format!("站点文件夹有你没提交的改动（或不在 {} 分支），已有 {stuck} 条改好的等着上线，这一轮先不让 AI 改新的", site.default_branch);
            job.line(&why);
            return (0, vec![why], None);
        }
    }
    // 连不上 GitHub 也一样：改好的都在等，先不改新的（调度连上了会先把等着的接着上线）
    if rules.is_some() && site.source == "local" {
        let stuck = site_ops::load_queue(&site_dir).iter().filter(|i| waiting_for_github(i)).count();
        if stuck > 0 && !github_reachable(site).await {
            let why = format!("连不上 GitHub，已有 {stuck} 条改好的等着上线，这一轮先不让 AI 改新的");
            job.line(&why);
            return (0, vec![why], None);
        }
    }
    let guards = crate::page_guard::load(&ctx.state().data_dir, &site_dir, &site.domain, &site_ops::load_queue(&site_dir), now());
    let (again, dropped) = site_ops::with_queue(&site_dir, |q| crate::page_guard::tidy(q, &guards)).unwrap_or_default();
    for t in &again {
        job.line(&format!("上次被「标题先别动」误拦的换年份任务重新排上：{t}"));
    }
    if dropped > 0 {
        job.line(&format!("去掉 {dropped} 个并在别的任务里的改标题：那些页面点击正常或刚改过，其余的照做"));
    }
    if dropped > 0 || !again.is_empty() {
        ctx.emit_queue(&site.id);
    }
    let mut picked: Vec<QueueItem> = site_ops::load_queue(&site_dir).into_iter().filter(|i| i.status == "open" && rules.as_ref().is_none_or(|g| g.allows(&i.opp.change))).collect();
    // 速度优化上线后、重新测速之前：别的速度任务先放着（多半共用模板，刚上线的改动可能已经顺带修好了），等新的测速结果
    let last_slow = site_ops::load_queue(&site_dir).iter().filter(|i| i.opp.kind == "slow" && i.deployed_at > 0).map(|i| i.deployed_at).max().unwrap_or(0);
    if last_slow > crate::speed::load(&site_dir).checked_at {
        let before = picked.len();
        picked.retain(|i| i.opp.kind != "slow");
        if picked.len() < before {
            job.line(&format!("{} 条页面速度任务等刚上线的速度优化重新测速后再决定", before - picked.len()));
        }
    }
    // 标题刚改过、刚发布的页面先不改标题（不管是哪类任务提的，见 page_guard）：留在队列里，到期再做
    let rest = crate::page_guard::load(&ctx.state().data_dir, &site_dir, &site.domain, &site_ops::load_queue(&site_dir), now());
    let before = picked.len();
    picked.retain(|i| !crate::page_guard::waits(i, &rest));
    if picked.len() < before {
        job.line(&format!("{} 条改标题的任务先往后排：那些页面刚发布、刚改过标题，或点击正常不用改", before - picked.len()));
    }
    picked.sort_by(|a, b| b.opp.score.total_cmp(&a.opp.score));
    // 各类机会的分数量级不可比（计划项固定 1000、修复任务 2000、数据规则几分到几十分）：不按绝对分数排，分四条道——
    // 修复上线后的问题 → 你手动加的 → 计划项和数据机会轮着来（上一条做的是计划项，这次先做数据机会），每条道里再按分数排
    let q = site_ops::load_queue(&site_dir);
    let last_lane = q.iter().filter(|i| i.worked_at > 0).max_by_key(|i| i.worked_at).map(lane_of).unwrap_or(3);
    picked = order_lanes(picked, last_lane);
    // 同一种页面的改标题 / 描述合成一条（同批量让 AI 改）
    let ids: Vec<String> = picked.iter().map(|i| i.id.clone()).collect();
    let own = content_stems(ctx, site).await;
    if let Ok((keep, n)) = site_ops::group_same_route(&site_dir, &ids, |p| has_own_file(&own, p)) {
        if n > 0 {
            job.line(&format!("有 {n} 条和别的是同一种页面，合在一起交给 AI"));
            let q = site_ops::load_queue(&site_dir);
            picked = keep.iter().filter_map(|id| q.iter().find(|i| &i.id == id).cloned()).collect();
        }
    }
    // 每轮最多改几条：托管站点用方案的「每轮最多改」，自己运营的用站点设置。
    // 动手前发现「问题已经没有了」的不占名额，接着看下一条
    let mut left = rules.as_ref().map(|g| g.per_round).unwrap_or(site.ops.budget.items_per_run).max(1) as usize;
    let mut done = 0;
    let mut notes = Vec::new();
    let mut stopped = None;
    for item in picked {
        if job.canceled() || left == 0 {
            break;
        }
        let b = budget(site, &site_dir, &ctx.state().convos);
        if let Some(why) = over_budget(&b) {
            job.line(&format!("{why}，本次运行暂停处理"));
            notes.push(why.clone());
            if trigger == "schedule" {
                ctx.notify(&format!("{} · 运营预算已用完", site.name), &why);
            }
            log(ctx, site, "budget", &why, "本轮剩下的任务没处理，额度恢复后接着做", "");
            stopped = Some(why);
            break;
        }
        // 额度用完了、或（自动跑的）这 5 小时托管的 AI 轮数满了：剩下的留着，到点自动接着做（不算失败、不提醒）
        if let Some((_, why)) = ai_wait(&ctx.state(), site, trigger == "schedule") {
            job.line(&why);
            notes.push(why.clone());
            defer_run(&site.id);
            stopped = Some(why);
            break;
        }
        job.reset_from("work");
        job.step("work", "running", &item.opp.title);
        match process(ctx, site, job, &item, false).await {
            Ok(msg) => {
                let gone = site_ops::load_queue(&site_dir).iter().any(|i| i.id == item.id && i.status == "done" && i.conv_id.is_empty());
                if !gone {
                    done += 1;
                    left -= 1;
                }
                notes.push(msg);
            }
            Err(e) if e.starts_with(site_ops::AI_LIMIT) || e.starts_with(site_ops::AI_WINDOW_FULL) => {
                // 额度用完了、或这 5 小时托管的 AI 轮数满了：AI 还没提交的放回排队；已经提交到分支上的标成等额度，恢复后自动重新检查。都不算失败、不进「需要你」
                job.line(&format!("「{}」：{e}", item.opp.title));
                let _ = site_ops::update_item(&site_dir, &item.id, now(), |i| {
                    if i.status == "working" {
                        i.status = if i.head_sha.is_empty() { "open" } else { "failed" }.into();
                        i.note = e.clone();
                    }
                });
                ctx.emit_queue(&site.id);
                defer_run(&site.id);
                stopped = Some(e);
                break;
            }
            Err(e) => {
                // 失败不重放：标记失败、写明原因，等你处理；继续下一个机会。
                job.line(&format!("「{}」处理失败：{e}", item.opp.title));
                if e.starts_with(crate::site_verify::DOMAIN_TAKEN) {
                    stopped = Some(e);
                    break;
                }
                left -= 1;
                // 已经合并进主分支、只是上线没完成的留在「已合并」（可以重新上线）；验收失败的回滚流程已经写好状态；只有还在处理中的才标失败
                let (note, head) = failure_note(job, &e, &site_dir, &item, &site.id);
                let updated = site_ops::update_item(&site_dir, &item.id, now(), |i| {
                    if i.status == "working" {
                        i.status = "failed".into();
                        i.note = note.clone();
                        if let Some(h) = &head {
                            i.head_sha = h.clone();
                        }
                    }
                });
                // 这一条失败了，整轮任务还算成功，外层的「任务失败」提醒轮不到它：在这里提醒你
                if let (true, false, Ok(Some(i))) = (trigger == "schedule", job.canceled(), &updated) {
                    if failed_for_you(i, &e) {
                        ctx.notify_failure(&format!("{} · 改动没完成", site.name), &format!("{}\n{}", i.opp.title, brief(&i.note)));
                    }
                }
            }
        }
        ctx.emit_queue(&site.id);
        // AI 回合被停掉（作业超时被 Pilot 强停、或你点了停止）：这一轮到此为止，别接着给下一条开新会话
        if site_ops::load_queue(&site_dir).iter().any(|i| i.id == item.id && i.note.starts_with(STOPPED) || i.id == item.id && i.note.starts_with("作业超时")) {
            break;
        }
    }
    (done, notes, stopped)
}

/// 动手前的确认：数据超过 6 小时先补拉一次（拉数据时会顺带重算机会），再看这条机会现在还成不成立。
/// 已经不成立就返回说明（调用方把它关掉、跳过）。AI 计划不判断；内容过时要读构建产物，读不到就不判断；数据源这次没拉成功也不判断。
async fn gone_already(ctx: &Ctx, site: &Site, job: &Job, item: &QueueItem) -> Option<String> {
    let kind = item.opp.kind.as_str();
    let stale = matches!(kind, "stale" | "stale_year");
    if !(site_ops::SELF_CHECKING.contains(&kind) || site_ops::DATA_DRIVEN.contains(&kind) || stale) {
        return None;
    }
    let site_dir = ctx.site_dir(&site.id);
    // 体检类（结构化数据、图片）看的是体检报告：报告还没有、或比这条任务还旧，不能凭它说「问题没了」；
    // 报告是新的就按清单里的页面逐个看，这些页面都没问题了才算没了
    if matches!(kind, "schema" | "img_audit") {
        // 报告是旧规则算的：先按新规则重查，排着的任务可能已经不算问题了
        if crate::page_audit::load(&site_dir).v < crate::page_audit::AUDIT_V {
            if let Ok(out) = crate::syndicate::built_out(&ctx.state(), site) {
                crate::page_audit::refresh(site, &site_dir, out).await;
            }
        }
        let r = crate::page_audit::load(&site_dir);
        let evidence = std::iter::once(item.opp.evidence.as_str()).chain(item.also.iter().map(|o| o.evidence.as_str())).collect::<Vec<_>>().join("\n");
        if r.checked_at <= item.created_at || crate::page_audit::still_has(&r, kind, &evidence) {
            return None;
        }
        job.line(&format!("「{}」：最新的体检里这些页面已经没有问题了，不交给 AI", item.opp.title));
        return Some("动手前按最新的体检确认了一下，这些页面的问题已经修好了，没有交给 AI".into());
    }
    let meta = crate::site_data::refresh(site, &ctx.state().conns, &ctx.state().sites, &site_dir, false).await;
    if !crate::site_data::source_ok(kind, &meta) {
        return None;
    }
    let mut opps: Vec<site_ops::Opportunity> = crate::site_data::read_json(&crate::site_data::cache_dir(&site_dir), "opportunities.json");
    if stale {
        let out = crate::syndicate::built_out(&ctx.state(), site).ok()?;
        opps.extend(site_ops::stale_opportunities(site, &site_dir, &crate::site_make::page_facts(&out), chrono::Local::now().date_naive()));
    }
    let live = crate::site_data::live_opportunities(&opps, &site_dir);
    if live.iter().any(|o| o.key == item.opp.key || item.also.iter().any(|a| a.key == o.key)) {
        return None;
    }
    job.line(&format!("「{}」：按最新数据看，这个问题已经没有了，不交给 AI", item.opp.title));
    Some("动手前按最新数据确认了一下，这个问题已经没有了，没有交给 AI".into())
}

/// 立即执行一整轮（托管方案里「立即执行」）：制定本周计划 → 按方案处理排在前面的几条
/// （全自动按发布规则自动上线，改好等你确认停在等你确认，只出建议只出计划）。
/// 本周已经有计划、里面还有没做的就沿用，不再花一轮重新制定；本周用量已满就不开始。
/// 「执行但不上线」（启动时 item_id 传 "hold"，见 HOLD）：这一轮照常制定计划、改、跑检查和质检，但改好的都留在「需要你」等你确认。
async fn cycle(ctx: &Ctx, site: &Site, job: &Job) -> Result<String, String> {
    let t0 = now();
    let site_dir = ctx.site_dir(&site.id);
    if let Some(why) = over_budget(&budget(site, &site_dir, &ctx.state().convos)) {
        job.step("data", "skipped", "");
        job.step("plan", "skipped", &why);
        job.step("work", "skipped", "");
        job.step("ship", "skipped", "");
        return Err(format!("{why}，这一轮没有开始。{BUDGET_HINT}"));
    }
    let q = site_ops::load_queue(&site_dir);
    let rest = crate::page_guard::load(&ctx.state().data_dir, &site_dir, &site.domain, &q, now());
    // 往后排着的不算没做完的计划，不然这一轮沿用旧计划却没有能做的
    let left = q.iter().filter(|i| i.status == "open" && i.opp.kind == "plan" && !crate::page_guard::waits(i, &rest)).count();
    let planned = if left > 0 && site.ops.level >= 2 {
        refresh_data(ctx, site, job).await;
        job.step("plan", "ok", &format!("沿用本周计划，还有 {left} 项没做"));
        job.line(&format!("本周计划里还有 {left} 项没做，直接按计划处理，不重新制定"));
        format!("沿用本周计划（还有 {left} 项）")
    } else {
        plan(ctx, site, job).await?
    };
    if site.ops.level < 2 {
        job.step("work", "skipped", "只出建议：只出计划，不改代码");
        job.step("ship", "skipped", "");
        return Ok(planned);
    }
    let (done, notes, stopped) = work_queue(ctx, site, job, "manual").await;
    if let (Some(why), 0) = (&stopped, done) {
        job.step("work", "failed", why);
        job.step("ship", "skipped", "");
        // 额度用完 / 这 5 小时的轮数满了：到点自动接着做，不是每周 token 的事
        let hint = if why.starts_with(site_ops::AI_LIMIT) || why.starts_with(site_ops::AI_WINDOW_FULL) { "" } else { BUDGET_HINT };
        return Err(format!("{planned}，但{why}，没有开始改动。{hint}"));
    }
    job.step("work", "ok", &format!("处理了 {done} 个"));
    let q = site_ops::load_queue(&site_dir);
    let shipped = q.iter().filter(|i| i.status == "deployed" && i.deployed_at >= t0).count();
    let waiting = q.iter().filter(|i| i.status == "proposed").count();
    if shipped == 0 {
        job.step("ship", if waiting > 0 { "ok" } else { "skipped" }, &format!("{waiting} 条等你确认"));
    }
    Ok(format!("{planned}；处理 {done} 个，上线 {shipped} 个，{waiting} 条等你确认。{}", notes.join("；")))
}

const OPS_MAX_REQUESTS: usize = 120;

const BUDGET_HINT: &str = "可以在托管方案里调高「每站每周 token」，或等用量滚出最近 7 天。";

/// 手动对某一条机会立即按站点档位处理。
async fn work_one(ctx: &Ctx, site: &Site, job: &Job, item_id: &str) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let item = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item_id).ok_or("这条机会不存在")?;
    if !matches!(item.status.as_str(), "open" | "failed") {
        return Err("这条机会已经在处理或处理过了".into());
    }
    let b = budget(site, &site_dir, &ctx.state().convos);
    if let Some(why) = over_tokens(&b) {
        return Err(why);
    }
    job.step("work", "running", &item.opp.title);
    // 你手动点「让 AI 改」：没托管或「只出建议」的站点也按「改好等你确认」处理
    let r = process(ctx, site, job, &item, true).await;
    if let Err(e) = &r {
        let (note, head) = failure_note(job, e, &site_dir, &item, &site.id);
        let _ = site_ops::update_item(&site_dir, &item.id, now(), |i| {
            if i.status == "working" {
                i.status = "failed".into();
                i.note = note.clone();
                if let Some(h) = &head {
                    i.head_sha = h.clone();
                }
            }
        });
    }
    r
}

/// 批量让 AI 改：按顺序一条一条处理（每条都按站点档位：改、检查、上线或等你确认），额度用完就停下。
/// `ids` 用逗号分隔。
async fn work_many(ctx: &Ctx, site: &Site, job: &Job, ids: &str) -> Result<String, String> {
    let ids: Vec<String> = ids.split(',').map(str::trim).filter(|x| !x.is_empty()).map(str::to_string).collect();
    if ids.is_empty() {
        return Err("没有选中的条目".into());
    }
    // 同一种页面的改标题 / 描述合成一条：一个分支一起改，免得各改各的、先合的让后面的合不进去
    let own = content_stems(ctx, site).await;
    let (ids, grouped) = site_ops::group_same_route(&ctx.site_dir(&site.id), &ids, |p| has_own_file(&own, p))?;
    if grouped > 0 {
        job.line(&format!("有 {grouped} 条和别的是同一种页面（多半是同一个模板生成的），合在一起交给 AI，一次改好"));
        ctx.emit_queue(&site.id);
    }
    let (mut ok, mut failed, mut notes) = (0, 0, Vec::new());
    for (n, id) in ids.iter().enumerate() {
        if job.canceled() {
            notes.push("已取消".to_string());
            break;
        }
        let b = budget(site, &ctx.site_dir(&site.id), &ctx.state().convos);
        if let Some(why) = over_tokens(&b) {
            job.line(&format!("{why}，剩下的 {} 条没有处理", ids.len() - n));
            notes.push(why);
            break;
        }
        job.line(&format!("—— 第 {}/{} 条 ——", n + 1, ids.len()));
        if n > 0 {
            job.reset_from("work");
        }
        match work_one(ctx, site, job, &id).await {
            Ok(m) => {
                ok += 1;
                job.line(&m);
            }
            Err(e) => {
                failed += 1;
                job.line(&format!("这一条没成功：{e}"));
            }
        }
        ctx.emit_queue(&site.id);
    }
    let summary = format!("处理 {ok} 条{}{}", if failed > 0 { format!("，{failed} 条没成功") } else { String::new() }, if notes.is_empty() { String::new() } else { format!("。{}", notes.join("；")) });
    if ok == 0 && failed > 0 {
        return Err(summary);
    }
    Ok(summary)
}

/// 重新检查一条失败的改动：AI 的提交还在分支上（比如只是构建环境出了问题），重新构建、检查并按规则上线，不再让 AI 改一遍。
async fn recheck(ctx: &Ctx, site: &Site, job: &Job, item_id: &str) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let item = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item_id).ok_or("这条机会不存在")?;
    if !matches!(item.status.as_str(), "failed" | "proposed") {
        return Err("只有失败或等你确认的条目可以重新检查".into());
    }
    let wt = crate::sites::build_root(&site_dir).join("work").join(&item.id);
    if item.branch.is_empty() || item.base_sha.is_empty() {
        return Err("这条的改动分支已经不在了，只能让 AI 重新改".into());
    }
    let cb = code_base(ctx, site, job).await?;
    // 工作树不在了（挪过构建目录、被清理过）但分支还在：从分支重新检出一份，接着检查
    if !wt.is_dir() {
        let has = crate::site_git::git(&cb.main, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{}", item.branch)], "").await.map(|o| o.ok).unwrap_or(false);
        if !has {
            return Err("这条的改动分支已经不在了，只能让 AI 重新改".into());
        }
        crate::site_git::reattach_worktree(&cb.main, &wt, &item.branch).await?;
        job.line("工作目录挪到了新的构建目录，接着用分支上的改动");
    }
    // 因为站点自己的问题卡住的：修复提交在主分支上，这条分支还是修之前的样子，不接过去再查多少遍都不过
    let mut item = item;
    if site_ops::env_blocked(&item) && item.pr_number == 0 && !crate::site_git::contains(&cb.main, &cb.base_ref, &item.branch).await {
        match rebase_item(ctx, site, job, &item).await {
            Ok(()) => {
                job.line("主分支有新提交：先把这条改动接到最新代码上，再检查");
                item = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item_id).ok_or("这条机会不存在")?;
            }
            Err(e) => job.line(&format!("主分支有新提交，但这条改动接不上去（{e}），先按原来的分支检查")),
        }
    }
    crate::site_git::share_node_modules(&cb.main, &wt);
    site_ops::update_item(&site_dir, &item.id, now(), |i| {
        i.status = "working".into();
        i.note.clear();
    })?;
    ctx.emit_queue(&site.id);
    job.step("work", "ok", "沿用 AI 已经提交的改动");
    let level = effective_level(site, &item).max(3);
    let r = verify_and_ship(ctx, site, job, &item, level, &cb, &wt, &item.base_sha, &item.branch).await;
    if let Err(e) = &r {
        let _ = site_ops::update_item(&site_dir, &item.id, now(), |i| {
            if i.status == "working" {
                i.status = "failed".into();
                i.note = e.clone();
            }
        });
    }
    r
}

/// 某个机会实际可用的最高档位：第 1–4 档里新内容、技术问题、被复盘降档的类型最多到第 3 档；全托管见下；只分析档不处理。
pub fn effective_level(site: &Site, item: &QueueItem) -> u8 {
    // 并进来的同页面机会（also）一起算：哪一项要你确认，这一条就要你确认
    let opps: Vec<&Opportunity> = std::iter::once(&item.opp).chain(item.also.iter()).collect();
    let mut level = site.ops.level;
    // 老数据里降档记的是细分类型（title / meta_description），都算「改标题 / 描述」
    let downgraded = |c: &str| site.ops.downgraded.iter().any(|d| d == c || (c == "meta" && matches!(d.as_str(), "title" | "meta_description")));
    if level >= 5 {
        // 全托管：技术问题、改事实、性能、结构化数据这些也按托管方案走——方案允许这类改动、上线判定（代码改动设置、
        // 危险写法、推荐内容、改动大小）和内容质检都过了就自动上线，上线后验收没过自动回滚。
        // 只有合并或拉开抢词的页面（要删页面、做跳转，得人判断留哪个）和被复盘降档的类型留给你确认。
        if opps.iter().any(|o| o.kind == "cannibal" || downgraded(&o.change)) {
            return 3;
        }
        return 5;
    }
    // 改事实（久未更新的页面）、合并或拉开页面（两个页面抢词）：第 1–4 档都留给你确认
    // 收入偏低、页面太慢、页面体检、对比竞品：改动面大或要人判断，也都留给你确认
    if opps.iter().any(|o| matches!(o.kind.as_str(), "stale" | "cannibal" | "low_rpm" | "slow" | "img_audit" | "schema" | "serp_gap")) {
        return level.min(3);
    }
    if opps.iter().any(|o| matches!(o.change.as_str(), "new_content" | "technical") || downgraded(&o.change)) {
        level = level.min(3);
    }
    level
}

fn log(ctx: &Ctx, site: &Site, kind: &str, title: &str, detail: &str, item_id: &str) {
    crate::managed::log(&ctx.state().data_dir, crate::managed::Activity {
        ts: now(),
        site_id: site.id.clone(),
        site_name: site.name.clone(),
        kind: kind.into(),
        title: title.into(),
        detail: detail.into(),
        item_id: item_id.into(),
        ..Default::default()
    });
}

/// 和某条改动有关的动态：带上它的动作类型和来源。
fn log_item(ctx: &Ctx, site: &Site, kind: &str, item: &QueueItem, detail: &str) {
    crate::managed::log(&ctx.state().data_dir, crate::managed::Activity {
        ts: now(),
        site_id: site.id.clone(),
        site_name: site.name.clone(),
        kind: kind.into(),
        title: item.opp.title.clone(),
        detail: detail.into(),
        item_id: item.id.clone(),
        change: item.opp.change.clone(),
        source: source_of(&item.opp).into(),
    });
}

/// 机会的来源；老数据没有 source 字段时按规则类型推断。
pub fn source_of(o: &Opportunity) -> &str {
    if !o.source.is_empty() {
        return &o.source;
    }
    match o.kind.as_str() {
        "crawl_issue" | "sitemap_error" | "slow" | "img_audit" | "schema" => "health",
        "content_gap" => "gap",
        _ => "data",
    }
}

async fn process(ctx: &Ctx, site: &Site, job: &Job, item: &QueueItem, manual: bool) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    // 域名指着别的东西：改了也验不了、上不了线，不花 AI 额度。新页面没有网址，拿队列里一个已知的页面查
    let queue = site_ops::load_queue(&site_dir);
    let known = if item.opp.page.is_empty() { queue.iter().map(|i| i.opp.page.as_str()).find(|p| !p.is_empty()).unwrap_or_default() } else { item.opp.page.as_str() };
    if let Some(why) = crate::launch_cmds::domain_taken_at(&ctx.state().conns, site, known).await {
        pause_for_domain(ctx, site, &why);
        job.step("work", "failed", &why);
        return Err(format!("{}{why}", crate::site_verify::DOMAIN_TAKEN));
    }
    // 动手前先确认问题还在：机会是按某一天的数据算的，过了几天可能已经好了，就不让 AI 去改
    if let Some(note) = gone_already(ctx, site, job, item).await {
        if let Some(d) = site_ops::update_item(&site_dir, &item.id, now(), |i| {
            i.status = "done".into();
            i.note = note.clone();
        })? {
            log_item(ctx, site, "fixed", &d, &note);
        }
        ctx.emit_queue(&site.id);
        job.step("work", "ok", "问题已经没有了，没交给 AI");
        return Ok(note);
    }
    site_ops::update_item(&site_dir, &item.id, now(), |i| {
        i.status = "working".into();
        i.worked_at = now();
        i.by_you = manual;
        i.note.clear();
    })?;
    ctx.emit_queue(&site.id);
    let level = effective_level(site, item);
    let level = if manual { level.max(3) } else { level };
    // sitemap 报错先由程序检查：多半是提交的地址不对或者还没被重新读取，改交 / 重新提交就好，不用 AI 改代码
    let checked;
    let item = if item.opp.kind == "sitemap_error" && level >= 2 {
        job.line("先检查 sitemap 能不能打开、Search Console 里提交的地址对不对");
        match crate::sitemap_fix::precheck(site, &site_dir, &ctx.state().conns, item).await {
            crate::sitemap_fix::Outcome::Fixed(note) => {
                let done = site_ops::update_item(&site_dir, &item.id, now(), |i| {
                    i.status = "done".into();
                    i.note = note.clone();
                })?;
                if let Some(d) = &done {
                    log_item(ctx, site, "fixed", d, &note);
                }
                job.step("work", "ok", "程序检查后处理好了，没有改代码");
                return Ok(note);
            }
            crate::sitemap_fix::Outcome::Manual(note) => {
                // 和第 2 档的方案一样：等你处理完点确认，标记完成
                let left = site_ops::update_item(&site_dir, &item.id, now(), |i| {
                    i.status = "proposed".into();
                    i.note = note.clone();
                })?;
                if let Some(l) = &left {
                    log_item(ctx, site, "proposed", l, &note);
                }
                job.step("work", "ok", "查清楚了，要你在 Search Console 里操作一下");
                return Ok(note);
            }
            crate::sitemap_fix::Outcome::Ai(diag) if !diag.is_empty() => {
                job.line(&diag);
                let mut it = item.clone();
                it.opp.evidence = format!("{}\n{diag}", it.opp.evidence);
                let _ = site_ops::update_item(&site_dir, &item.id, now(), |i| i.opp.evidence = it.opp.evidence.clone());
                checked = it;
                &checked
            }
            crate::sitemap_fix::Outcome::Ai(_) => item,
        }
    } else {
        item
    };
    match level {
        0 | 1 => Ok(String::new()),
        2 => propose(ctx, site, item).await,
        level => implement(ctx, site, job, item, level).await,
    }
}

/// 「AI 怎么改的」只要 AI 最后那段说明：一轮的回复里还夹着中途的过程话（「构建失败了，我再跑一次」），
/// 去掉末尾的「新页面 / 改动的页面」两行，取最后一段（太短就带上前一段），最多 600 字。
fn final_summary(reply: &str) -> String {
    let body: Vec<&str> = reply
        .lines()
        .filter(|l| {
            let t = l.trim().trim_start_matches(['-', '*', ' ']).trim_start_matches("**");
            !["未核实：", "未核实:", "新页面：", "新页面:", "改动的页面：", "改动的页面:", "还要改：", "还要改:"].iter().any(|p| t.starts_with(p))
        })
        .collect();
    let text = body.join("\n");
    let paras: Vec<&str> = text.split("\n\n").map(str::trim).filter(|p| !p.is_empty()).collect();
    let mut pick: Vec<&str> = paras.iter().rev().take(1).copied().collect();
    if pick.first().is_some_and(|p| p.chars().count() < 60) {
        pick = paras.iter().rev().take(2).copied().collect();
    }
    pick.reverse();
    pick.join("\n\n").chars().take(600).collect()
}

/// AI 回复里「不用改：原因」那一行的原因。
fn no_change_reason(summary: &str) -> Option<String> {
    summary.lines().rev().find_map(|l| {
        let t = l.trim().trim_matches(['*', '`', ' ']);
        let why = t.strip_prefix("不用改：").or_else(|| t.strip_prefix("不用改:"))?.trim().trim_matches(['*', '`']).trim();
        (!why.is_empty()).then(|| why.to_string())
    })
}

fn path_of(url: &str) -> String {
    url.split_once("://")
        .map(|(_, rest)| rest.find('/').map(|i| rest[i..].to_string()).unwrap_or_else(|| "/".into()))
        .unwrap_or_else(|| url.to_string())
}

/// 交给 AI 的依据：这一条 + 并进来的同页面机会（一起改，不要分开改两遍）
fn evidence_all(item: &QueueItem) -> String {
    let mut s = evidence_block(&item.opp);
    // 并进来的同页问题最多展开 6 条，再多只说一句，任务说明别撑到几万字
    if item.also.len() > 6 {
        s.push_str(&format!("\n（这个页面另有 {} 个同类问题这次一并处理，依据略）\n", item.also.len() - 6));
    }
    for o in item.also.iter().take(6) {
        let same_page = o.page.trim().trim_end_matches('/') == item.opp.page.trim().trim_end_matches('/');
        let head = if same_page { "同一个页面还有这个问题，这次一起处理" } else { "同一种页面还有这个问题，这次一起处理（这几页多半是同一个模板或同一段代码生成的：统一改法，别一页写一套，也别改坏其它同类页面）" };
        s.push_str(&format!("\n{head}：{}\n{}改动方向：{}\n", o.title, evidence_block(o), guidance(o)));
    }
    s
}

fn evidence_block(o: &Opportunity) -> String {
    let mut s = format!("类型：{}\n", crate::site_ops::kind_label(&o.change));
    if !o.page.is_empty() {
        s.push_str(&format!("页面：{}\n", o.page));
    }
    s.push_str(&format!("依据：{}\n", o.evidence));
    if !o.queries.is_empty() {
        s.push_str("相关查询词（近 28 天，Search Console）：\n");
        for q in o.queries.iter().take(8) {
            s.push_str(&format!(
                "- 「{}」展现 {:.0}、点击 {:.0}、点击率 {:.1}%、平均排名 {:.1}\n",
                q.key,
                q.impressions,
                q.clicks,
                q.ctr * 100.0,
                q.position
            ));
        }
    }
    s
}

/// 改动方向：两个页面抢词、内容过时这两类有自己的做法（依据里写了具体步骤），其余按改动类型。
fn guidance(o: &Opportunity) -> &'static str {
    match o.kind.as_str() {
        "cannibal" => "按依据里的步骤二选一：把弱的页面正文并进强的页面（弱的页面留着，正文改成简短说明并链到强的页面；不做跳转、不删页面、不改网址——跳转配置是不自动改的）或拉开两个页面的角度。只动这两个页面和指向它们的站内链接。",
        "stale" => "只核对和更新有时效的信息（数字、活动、步骤、规定），保持原有结构和语气；拿不准的不要改，写进说明。不改网址。",
        "stale_year" => "只改标题和描述里表示「今年 / 最新」的年份，其它文字不动。不改正文、不改网址。",
        "low_rpm" => "让读者愿意多看、多点：补实用的内容和小结，在合适位置加站内相关文章链接；和主题相关时可以用站点已有的推广链接（/go/…）。不新增广告代码、不堆广告位、不改网址。",
        "slow" => "按依据里 PageSpeed 列出的问题做最小的优化：压缩或换成合适尺寸的图片、给图片标宽高、首屏以外的图片懒加载、推迟不必要的脚本。不改页面内容和外观。",
        "img_audit" => "按依据里的清单处理图片：缺的替代文字（alt）按图片内容写一句简短描述（装饰图用 alt=\"\"）；修好或删掉引用不存在的图片；过大的图片压缩或缩小尺寸。不改正文。",
        "schema" => "修好或补上页面的结构化数据（JSON-LD）：按依据里的问题改，字段和页面上显示的内容一致，不编造作者、日期和评分。不改正文。",
        DEPLOY_FIX => "主分支上线时在本地的构建 / 检查 / 发布脚本上传前的检查就停了：按依据里的输出找到出错的文件，只修让它通过所需的地方（缺的翻译补上、结构对齐、缺的截图 / 文件补上、写错的数据改对），不改这次没涉及的内容。不要删掉或放宽检查、跳过测试，不改依赖、构建和部署配置；是本机环境或服务器的问题（网络、缺命令、权限）就不改文件，在说明里写清楚。",
        "serp_gap" => "对比依据里排在前面的页面（看它们的标题和摘要回应了什么），补上这个页面缺的要点、把标题和描述写得更对题；用自己的话写，不要照抄别人的内容。不改网址。",
        _ => change_guidance(&o.change),
    }
}

fn change_guidance(change: &str) -> &'static str {
    match change {
        "meta" => "只改这个页面的标题（<title> / frontmatter 的 title）和描述（meta description / frontmatter 的 description），让它们直接回应主要查询词、写清读者能得到什么；描述 50–160 字。不改正文、不改网址。",
        "content" => "补充或改写正文里能回应这些查询词的段落（保持原有结构和语气），必要时在相关页面加指向它的站内链接。不改网址。",
        "internal_links" => "只在相关页面的正文里新增指向这个页面的站内链接，不删改已有链接和正文。",
        "new_content" => "写一个专门回应这个查询词的新页面，并从相关页面加站内链接指向它；遵循站点现有的内容结构和写法。",
        "technical" => "修复这个技术问题（死链、跳转、sitemap 等），改动尽量小。",
        _ => "按上面的依据做最小、最集中的改动。",
    }
}

/// 没选具体模型时用什么：Claude 用 Sonnet 5 的完整 ID（不用 `sonnet` 别名：CLI 会把别名解析成旧版本，
/// 界面上写着 Sonnet、实际跑的是 4.6；和前端模型列表里的「Sonnet」是同一个）；
/// Codex 留空＝不传模型参数、用本机 codex 配置里的默认模型（和对话里「跟随 Codex 默认」一样）；其它服务必须明确选择。
pub(crate) const SONNET: &str = "claude-sonnet-5";

fn default_model(brain: &str) -> Option<String> {
    match brain {
        "claude" => Some(SONNET.into()),
        "codex" => Some(String::new()),
        _ => None,
    }
}

/// 无人值守任务用的模型。
pub fn ops_model(site: &Site) -> Result<String, String> {
    if !site.ops.model.trim().is_empty() {
        return Ok(site.ops.model.trim().to_string());
    }
    default_model(&site.ops.brain).ok_or_else(|| "请在站点「运营」设置里为无人值守任务选择模型".into())
}

/// 这个站点无人值守任务用的（主模型，备用模型）。全托管站点用所在托管方案里运营人员选的那一对。
pub fn models_for(site: &Site, data_dir: &Path) -> Result<((String, String), Option<(String, String)>), String> {
    // 这个作业临时选了模型：只用它，不换备用
    if let Some(m) = model_override(&site.id) {
        return Ok((m, None));
    }
    if let Some(m) = crate::managed::load(data_dir).group_of(&site.id).cloned() {
        let pick = |b: &str, model: &str| -> Result<(String, String), String> {
            if !model.trim().is_empty() {
                return Ok((b.to_string(), model.trim().to_string()));
            }
            default_model(b).map(|m| (b.to_string(), m)).ok_or_else(|| "请在「托管运营 → 托管方案」里为这个方案的主模型 / 备用模型选择具体模型".into())
        };
        let primary = pick(&m.brain, &m.model)?;
        let fallback = if m.fallback_brain.is_empty() { None } else { Some(pick(&m.fallback_brain, &m.fallback_model)?) };
        return Ok((primary, fallback));
    }
    Ok(((site.ops.brain.clone(), ops_model(site)?), None))
}

/// 托管方案给这个模型设的推理强度：是主模型就用主模型的档位，是备用模型就用备用的（没写具体模型的按默认模型比）
fn group_effort(g: &crate::managed::ManagedGroup, model: &(String, String)) -> String {
    let same = |b: &str, m: &str| b == model.0 && (m.trim() == model.1 || (m.trim().is_empty() && default_model(b).as_deref() == Some(model.1.as_str())));
    if same(&g.brain, &g.model) {
        g.effort.clone()
    } else if !g.fallback_brain.is_empty() && same(&g.fallback_brain, &g.fallback_model) {
        g.fallback_effort.clone()
    } else {
        String::new()
    }
}

/// 无人值守地开一条站点会话（origin=ops），跑完首轮才返回。主模型这一轮失败时，有备用模型就换它重跑一次
/// （新开一条会话，接着同一个工作区；备用模型能看到主模型已经做了的改动）。
async fn run_conversation(ctx: &Ctx, site: &Site, perm: &str, work_dir: &str, message: String) -> Result<(String, crate::convo::Conversation), String> {
    let st = ctx.state();
    let (primary, fallback) = models_for(site, &st.data_dir)?;
    // 仅定时托管预留订阅额度。不要把预留写进 MODEL_LIMIT，否则也会挡住手动任务。
    let cfg = crate::managed::load(&st.data_dir);
    let reserve = cfg.subscription_reserve;
    let scheduled = !by_hand(&site.id) && model_override(&site.id).is_none() && cfg.group_of(&site.id).is_some();
    let fallback = if scheduled && reserve > 0 {
        let data = crate::quota::subscription_usage(false).await;
        if st.site_jobs.is_canceled(&site.id) { return Err("已取消".into()); }
        // 可轮换的账号等到真正要跑该模型时再核对，避免主模型健康时切换备用账号。
        let available = fallback.filter(|fb| crate::agy_accounts::enabled(fb) || !crate::quota::reserved(&data, fb, reserve));
        if !crate::agy_accounts::enabled(&primary) && crate::quota::reserved(&data, &primary, reserve) {
            let Some(fb) = available.filter(usable) else {
                return Err(format!("{}已到订阅预留线 {reserve}%，没有可用的备用模型，额度恢复后继续", site_ops::AI_LIMIT));
            };
            st.site_jobs.line(&ctx.app, &site.id, &format!("主模型 {} 已到订阅预留线 {reserve}%，本轮使用 {}", model_label(&primary), model_label(&fb)));
            return run_fallback(ctx, site, perm, work_dir, message, &fb).await;
        }
        available
    } else { fallback };
    // 主模型额度用完了：有还能用的备用模型就直接用它；没有就这次不开，到恢复时间自动接着做
    if let Some(until) = model_limited(&primary).filter(|_| !(scheduled && crate::agy_accounts::enabled(&primary))) {
        let Some(fb) = fallback.as_ref().filter(|fb| usable(fb)) else { return Err(limit_err(until)) };
        st.site_jobs.line(&ctx.app, &site.id, &format!("主模型 {} 额度用完了（{} 恢复），这次直接用备用模型 {}", model_label(&primary), clock(until), model_label(fb)));
        // 备用模型也没跑成：按额度用完算（到点自动接着做），不算这条任务失败
        return match run_fallback(ctx, site, perm, work_dir, message, fb).await {
            Err(e) if !st.site_jobs.is_canceled(&site.id) && !e.starts_with(STOPPED) => Err(limit_err(until)),
            r => r,
        };
    }
    // 主模型刚因为余额 / 密钥这类原因失败过：这段时间直接用备用模型（备用也用不了就还是试主模型）
    if let (Some(why), Some(fb)) = (model_down(&primary), fallback.as_ref().filter(|fb| usable(fb))) {
        st.site_jobs.line(&ctx.app, &site.id, &format!("主模型 {} 现在用不了（{why}），这次直接用备用模型 {}", model_label(&primary), model_label(fb)));
        return run_fallback(ctx, site, perm, work_dir, message, fb).await;
    }
    match run_conversation_with(ctx, site, perm, work_dir, message.clone(), &primary).await {
        Ok(r) => {
            clear_down(&primary);
            Ok(r)
        }
        // 作业被用户取消：这一轮是被停掉的，不是模型失败，不换备用模型重跑
        Err(_) if st.site_jobs.is_canceled(&site.id) => Err("已取消".into()),
        // 你在会话里点了停止：同样不换备用模型
        Err(e) if e.starts_with(STOPPED) => Err(e),
        // 主模型重试前碰到「这 5 小时托管的 AI 轮数满了」：这是 Pilot 自己的限速，不是主模型坏了，
        // 换备用模型只会多花一份额度（之前 Gemini 被拦一次、重试撞上轮数上限，就改用 Claude 跑完了）。到点接着用主模型
        Err(e) if e.starts_with(site_ops::AI_WINDOW_FULL) => Err(e),
        Err(e) => {
            if let Some(why) = persistent_failure(&e) {
                mark_down(&primary, why);
            }
            // 备用模型额度也用完了、或者短时间用不了：不换
            let Some(fb) = fallback.filter(|fb| usable(fb)) else { return Err(e) };
            if let Some(why) = persistent_failure(&e) {
                st.site_jobs.line(&ctx.app, &site.id, &format!("主模型 {} 用不了（{why}），改用备用模型 {}；{} 分钟内这个站点和其它站点都直接用备用模型", model_label(&primary), model_label(&fb), MODEL_DOWN_SECS / 60));
            }
            crate::managed::log(&st.data_dir, crate::managed::Activity {
                ts: now(),
                site_id: site.id.clone(),
                site_name: site.name.clone(),
                kind: "fallback".into(),
                title: format!("主模型失败，改用备用模型 {}", if fb.1.is_empty() { format!("{} · 默认模型", fb.0) } else { format!("{} · {}", fb.0, fb.1) }),
                detail: e.lines().next().unwrap_or("").to_string(),
                ..Default::default()
            });
            let mut note = format!("\n\n（上一次由另一个模型执行时中断了：{}。工作区里可能已有部分改动，先查看现状再继续。）", e.lines().next().unwrap_or(""));
            // 主模型中断前查到的资料也交过去：备用模型多半不能联网，不给它就只能删掉或报成没核实
            if message.contains(EDIT_STEPS) {
                let found = crate::fact_sources::note(&crate::fact_sources::read(Path::new(work_dir)));
                if !found.is_empty() {
                    note.push_str(&format!("\n{found}你自己没有打开这些页面的话，可以用里面的事实并写明来源，但不要写「今天核对」。\n"));
                }
            }
            match run_fallback(ctx, site, perm, work_dir, format!("{message}{note}"), &fb).await {
                // 主模型是额度用完、备用模型也没跑成：按额度用完算（到点自动接着做），不算这条任务失败
                Err(_) if e.starts_with(site_ops::AI_LIMIT) && !st.site_jobs.is_canceled(&site.id) => Err(e),
                r => r,
            }
        }
    }
}

/// 写给运营人员看的话一律用中文（站点是英文的，模型容易顺手用英文汇报）；页面内容照站点自己的语言写。
const REPORT_IN_CHINESE: &str = "给我（运营人员）的说明一律用中文写，不管站点是什么语言；页面里的内容照站点自己的语言写。";

const STOPPED: &str = "这一轮 AI 被停止了，改到一半的不会上线；要继续就再交给 AI";

// 在主备模型选定之后才填入操作步骤：只有 Claude 能联网核实，别的模型按断网写。
const EDIT_STEPS: &str = "[[pilot:edit-steps]]";
const FIX_STEPS: &str = "[[pilot:fix-steps]]";
fn edit_prompt(message: String, brain: &str, build: &str, checks: &[String]) -> String {
    if !message.contains(EDIT_STEPS) && !message.contains(FIX_STEPS) { return message }
    let build = if build.is_empty() { "无需构建" } else { build };
    let checks = if checks.is_empty() { String::new() } else { format!("和检查（{}）", checks.join("、")) };
    let web = if brain == "claude" {
        "费率、步骤、规则这类事实先联网核实：可以搜网页、打开官网和帮助中心（用 WebSearch、WebFetch 这类网页工具，无人值守时会放行；curl、wget 会被拒绝），写明来源和核对日期（这次真的打开看过的才写今天，沿用站内资料的写原来的核对日期）；核实不了的不写。"
    } else {
        "这次没法联网：费率、步骤、规则这类事实只能用站点里已有的内容和你确知的；拿不准的不写进页面，在最后的说明里列出来让运营人员核实。\
这次没有核对过任何资料，不要写「今天核对」：页面、数据字段、注释里的核对日期（核对于、checkedAt、verified、reviewed 这类）沿用所依据资料在站内原有的日期，没有就不写；更新日期可以写今天。\
自己概括的说法不要写成官方原文或「官方说明」。"
    };
    let web = format!("{web}\n{UNVERIFIED_LINE}");
    let fix_web = if brain == "claude" { "。要核对事实时可以联网：用 WebSearch、WebFetch 这类网页工具（无人值守时会放行；curl、wget 会被拒绝）" } else { "。这次没法联网，不要把核对日期写成今天，拿不准的不写" };
    message.replace(EDIT_STEPS, &format!("3. 改完运行构建（`{build}`）{checks}，确认通过。\n\
4. 用 `git add` 和 `git commit` 提交到当前分支，提交说明一句话写清改了什么（不要写流量数字）；如果提交因为本机没配 git 身份而失败，保留改动即可，Pilot 会替你提交。\n{web}"))
        .replace(FIX_STEPS, &format!("改完运行构建（`{build}`）确认通过，用 `git add` 和 `git commit` 提交到当前分支{fix_web}"))
}

const UNVERIFIED_LINE: &str = "说明之后、「新页面」那行之前单独写一行「未核实：」，列出已经写进页面、但既没有站内已核对资料也没有这次查到的来源支持的事实（数字、规则、界面文字这类），一句话说清是哪几处；\
沿用站内已核对资料的、没写进页面的、页面上只写「以官方页面 / 账户显示为准」而没给出具体说法的，都不算（写了具体数字或规则、再补一句以官方为准的，仍然要列）；没有就写「未核实：无」。";

/// AI 回复里「未核实：…」那一行（或它下面的列表）；写「无」或没写这行返回 None / 空
fn unverified_from(reply: &str) -> Option<String> {
    let clean = |l: &str| l.replace("**", "").trim().trim_start_matches(['-', '*', '#', ' ']).trim().to_string();
    let lines: Vec<&str> = reply.lines().collect();
    let (at, first) = lines.iter().enumerate().rev().find_map(|(n, l)| {
        let t = clean(l);
        t.strip_prefix("未核实：").or_else(|| t.strip_prefix("未核实:")).map(|r| (n, r.trim().to_string()))
    })?;
    let text = if first.is_empty() {
        let items: Vec<String> = lines[at + 1..].iter().skip_while(|l| l.trim().is_empty()).take_while(|l| l.trim_start().starts_with(['-', '*']) || l.trim_start().starts_with(|c: char| c.is_ascii_digit())).map(|l| clean(l)).collect();
        items.join("；")
    } else {
        first
    };
    let none = ["无", "無", "没有", "none", "None"].iter().any(|w| text.strip_prefix(w).is_some_and(|r| r.is_empty() || r.starts_with(['。', '，', ',', '（', '(', '.', '；', ' '])));
    Some(if none { String::new() } else {
        // 上限只防整篇误贴进来：以前截到 300 字，后面几条交回 AI 改时看不到，卡片上也看不到
        let cut: String = text.chars().take(2000).collect();
        if cut.len() < text.len() { format!("{cut}…（后面还有，见会话）") } else { cut }
    })
}

/// 交给 AI 那天的日期；这条改动是不是没联网的模型做的（只有 Claude 能联网，见 edit_prompt）
fn offline_day(item: &QueueItem) -> Option<String> {
    use chrono::TimeZone;
    if item.model_used.is_empty() || item.model_used.starts_with("claude") || item.worked_at == 0 {
        return None;
    }
    chrono::Local.timestamp_opt(item.worked_at as i64, 0).single().map(|t| t.format("%Y-%m-%d").to_string())
}

async fn unchanged_worktree(dir: &Path, base: &str) -> bool {
    !base.is_empty() && crate::site_git::head_sha(dir).await == base
        // Pilot 自己挂的依赖软链接不算改动（.gitignore 写成 `node_modules/` 的站点，git 会把它列成新文件：
        // chainvar 一个字没改也被当成改过，没重试就换了备用模型）
        && crate::site_git::git_ok(dir, &["status", "--porcelain", "--untracked-files=normal"], "").await
            .is_ok_and(|s| s.lines().all(|l| l.trim().is_empty() || matches!(l.trim_end(), "?? node_modules" | "?? node_modules/")))
}

async fn run_conversation_with(ctx: &Ctx, site: &Site, perm: &str, work_dir: &str, message: String, model: &(String, String)) -> Result<(String, crate::convo::Conversation), String> {
    if !crate::agy_accounts::enabled(model) || by_hand(&site.id) || model_override(&site.id).is_some(){
        return run_account_turn(ctx,site,perm,work_dir,message,model).await
    }
    let st=ctx.state();
    let cfg=crate::managed::load(&st.data_dir);
    if cfg.group_of(&site.id).is_none(){return run_account_turn(ctx,site,perm,work_dir,message,model).await}
    let reserve=cfg.subscription_reserve;
    let source=crate::agy_accounts::active_id();
    let data=crate::quota::subscription_usage(false).await;
    let limited = model_limited(model).is_some() || crate::quota::reserved(&data,model,reserve) || crate::quota::gemini_empty(&data);
    managed_gemini_turn(model, source, reserve, limited, message,
        || st.site_jobs.is_canceled(&site.id),
        |line| { st.site_jobs.line(&ctx.app, &site.id, line); },
        |prompt| run_account_turn(ctx,site,perm,work_dir,prompt,model),
    ).await
}

pub(crate) async fn managed_gemini_turn<T, F: std::future::Future<Output=Result<T,String>>>(
    model: &(String,String), source: String, reserve: u32, limited: bool, message: String,
    canceled: impl Fn() -> bool, report: impl Fn(&str), mut turn: impl FnMut(String) -> F,
) -> Result<T,String> {
    let mut tried=Vec::new();
    if canceled(){return Err("已取消".into())}
    if limited {
        if !crate::agy_accounts::rotate(&source,reserve,model,&[]).await {
            return Err(format!("{}Gemini 账号额度不足，暂时没有可切换的账号",site_ops::AI_LIMIT));
        }
        tried.push(source);
        report("Gemini 额度不足，已切换 Google 账号");
    }
    let mut prompt=message;
    let mut continued=false;
    loop {
        if canceled(){return Err("已取消".into())}
        let id=crate::agy_accounts::active_id();
        let result=turn(prompt.clone()).await;
        if !result.as_ref().is_err_and(|e|e.starts_with(site_ops::AI_LIMIT)) || canceled(){return result}
        tried.push(id.clone());
        if !crate::agy_accounts::rotate(&id,reserve,model,&tried).await{return result}
        if canceled(){return Err("已取消".into())}
        report("Gemini 额度已用完，已切换 Google 账号，继续使用原模型");
        if !continued {continued=true;prompt.push_str("\n上一轮因额度不足而中断，请先检查工作区已有改动，再继续任务。")}
    }
}

async fn run_account_turn(ctx: &Ctx, site: &Site, perm: &str, work_dir: &str, message: String, model: &(String, String)) -> Result<(String, crate::convo::Conversation), String> {
    let edit = model.0 == "antigravity" && perm == "auto" && !work_dir.is_empty() && message.contains(EDIT_STEPS);
    let message = edit_prompt(message, &model.0, &site.build.build, &site.build.checks);
    let dir = Path::new(work_dir);
    let base = if edit && crate::site_cmds::site_work_override(&ctx.state().sites, &site.id, work_dir).is_some() {
        crate::site_git::head_sha(dir).await
    } else { String::new() };
    if base.is_empty() {
        let first = run_model_once(ctx, site, perm, work_dir, message.clone(), model).await;
        // 计划这类只读回合：Gemini 一条命令被托管权限拦下就整轮结束，之前直接换 Claude 重跑（otcby、coinglee 的本周计划都这样）。
        // 先告诉它哪条被拦、换个写法，原地再试一次；还不行才交给外面换备用模型
        let denied = match &first { Err(e) if model.0 == "antigravity" && e.contains(crate::acp::MANAGED_DENIED) => e.clone(), _ => return first };
        if ctx.state().site_jobs.is_canceled(&site.id) { return first }
        if let Some((_, why)) = ai_wait(&ctx.state(), site, !by_hand(&site.id)) { return Err(why) }
        if over_tokens(&budget(site, &ctx.site_dir(&site.id), &ctx.state().convos)).is_some() { return first }
        ctx.state().site_jobs.line(&ctx.app, &site.id, &format!("{denied}，提醒它换个写法后重试一次"));
        let retry = format!("{message}\n\n上次没完成：{denied}。换成更简单的写法再做：一条命令只做一件事，不要用 ;、&&、> 重定向、$(...)；查站点数据用上面的 site-data 工具，后面最多用 | 接 head、grep、jq 这类过滤；看文件用 find、ls、grep、cat。无法完成时请说明具体原因。");
        return run_model_once(ctx, site, perm, work_dir, retry, model).await.map_err(|e| if e.contains(crate::acp::MANAGED_DENIED) { format!("重试后仍未完成，{e}") } else { e });
    }
    let first = run_model_once(ctx, site, perm, work_dir, message.clone(), model).await;
    if ctx.state().site_jobs.is_canceled(&site.id) { return first }
    let reason = match &first {
        Ok((_, c)) if c.messages.last().is_some_and(|m| m.role == "assistant" && m.text.trim().is_empty()) => "Gemini 返回空回复",
        Err(e) if e.contains(crate::acp::MANAGED_DENIED) => crate::acp::MANAGED_DENIED,
        _ => return first,
    };
    if !unchanged_worktree(dir, &base).await { return first }
    if let Some((_, why)) = ai_wait(&ctx.state(), site, !by_hand(&site.id)) {
        return Err(why);
    }
    if let Some(why) = over_tokens(&budget(site, &ctx.site_dir(&site.id), &ctx.state().convos)) {
        return Err(format!("{reason}，未改动文件，重试前额度已用完：{why}"));
    }
    if ctx.state().site_jobs.is_canceled(&site.id) { return Err("已取消".into()) }
    ctx.state().site_jobs.line(&ctx.app, &site.id, &format!("{reason}，工作区未改动，提醒它哪些操作不能用后重试一次"));
    let retry = format!("{message}\n上次未完成，有工具请求被拒绝了：推送、部署、删除文件、联网和工作区外的命令都不能用。请用文件工具编辑目标文件，构建和提交照常在工作区里跑。无法完成时请说明具体原因。");
    let result = run_model_once(ctx, site, perm, work_dir, retry, model).await.map_err(|e| {
        // 权限问题已经原地重试过，不再作为临时中断把整条任务重新排队。
        if e.contains(crate::acp::MANAGED_DENIED) { format!("重试后仍未完成，{e}") } else { e }
    })?;
    if result.1.messages.last().is_some_and(|m| m.role == "assistant" && m.text.trim().is_empty()) && unchanged_worktree(dir, &base).await {
        return Err(format!("{reason}，重试后仍为空回复，未改动文件"));
    }
    Ok(result)
}

async fn run_model_once(ctx: &Ctx, site: &Site, perm: &str, work_dir: &str, message: String, model: &(String, String)) -> Result<(String, crate::convo::Conversation), String> {
    let st = ctx.state();
    // 指定了独立的工作目录（AI 改动的工作树），就必须真的在那里跑：认不出来时宁可不跑，也不能退回站点的代码目录
    // （本地来源就是你自己的文件夹，AI 会直接改到你的主分支上）
    if !work_dir.trim().is_empty() && crate::site_cmds::site_work_override(&st.sites, &site.id, work_dir).is_none() {
        return Err(format!("AI 的工作目录不对（{work_dir}），为了不改到你自己的代码目录，这次没有交给 AI"));
    }
    if model.0 == "antigravity" && perm != "plan" && work_dir.trim().is_empty() {
        return Err("Antigravity 托管改动需要独立工作树".into());
    }
    let _slot = ai_slot(ctx, site).await?;
    if st.site_jobs.is_canceled(&site.id) { return Err("已取消".into()) }
    let _account_turn = if model.0=="antigravity" {Some(crate::agy_accounts::TURNS.read().await)}else{None};
    // 排队这段时间里别的站点可能刚撞上这个模型的额度
    if let Some(until) = model_limited(model) {
        return Err(limit_err(until));
    }
    let pair = model.clone();
    let conv_id = uuid::Uuid::new_v4().to_string();
    let _guard = UnattendedGuard::start(&conv_id, st.data_dir.join("permit").join("pending"));
    // 推理强度：临时选了模型就用那次选的（主模型失败换备用模型时不带过去）；托管站点用方案里给主 / 备用模型各自设的档位
    let effort = if model_override(&site.id).is_some() {
        if model_override(&site.id).as_ref() == Some(model) { effort_override(&site.id) } else { String::new() }
    } else {
        crate::managed::load(&st.data_dir).group_of(&site.id).map(|g| group_effort(g, model)).unwrap_or_default()
    };
    let (brain, model) = model.clone();
    // 把这一轮的实时事件转给前端（ops-turn），打开这条会话就能看到 AI 正在做什么；
    // 第一条事件到达时刷新会话列表，会话一开始就出现在侧栏里，而不是跑完才出现。
    let channel = {
        let app = ctx.app.clone();
        let id = conv_id.clone();
        let announced = std::sync::atomic::AtomicBool::new(false);
        tauri::ipc::Channel::<crate::agent::TurnEvent>::new(move |body| {
            if !announced.swap(true, std::sync::atomic::Ordering::Relaxed) {
                let _ = app.emit("conversations-changed", ());
            }
            if let tauri::ipc::InvokeResponseBody::Json(raw) = body {
                if let Ok(ev) = serde_json::from_str::<serde_json::Value>(&raw) {
                    let _ = app.emit("ops-turn", serde_json::json!({ "conv_id": id, "event": ev }));
                }
            }
            Ok(())
        })
    };
    // 记在作业上：取消作业时连这一轮一起停（见 Jobs::cancel）
    st.site_jobs.set_conversation(&site.id, &conv_id);
    let conv = crate::create_conversation(
        st.conns.clone(),
        st.sites.clone(),
        st.convos.clone(),
        st.runs.clone(),
        conv_id.clone(),
        crate::site_cmds::site_conn_id(&site.id),
        site.id.clone(),
        site.name.clone(),
        "site".into(),
        brain,
        model,
        perm.into(),
        effort,
        false,
        work_dir.into(),
        message,
        channel,
        st.data_dir.clone(),
        st.ssh.clone(),
        // 无人值守：写一整篇新页面要读站点、查数据、写文件、跑检查，32 次模型调用不够；
        // 上限只防死循环，费用由每站每周 token 额度管。改动任务（auto）在独立工作树里，自动档本身就能跑构建和提交。
        crate::api_execution::ApiExecutionPolicy { max_requests: OPS_MAX_REQUESTS },
        "ops".into(),
    )
    .await;
    st.site_jobs.set_conversation(&site.id, "");
    let conv = conv?;
    let _ = ctx.app.emit("conversations-changed", ());
    let last = conv.messages.last().filter(|m| m.role == "assistant");
    // 有半截回答的失败（你在会话里点了停止、中途出错）也算没完成：改到一半的不能拿去构建、上线
    if let Some(m) = last.filter(|m| m.error || !m.unfinished.is_empty()) {
        if m.unfinished.starts_with("已停止") {
            return Err(STOPPED.into());
        }
        let e = if m.unfinished.is_empty() || (pair.0 == "claude" && m.tools.is_empty()
            && m.text.trim_start().starts_with("Your organization has disabled Claude subscription access")) {
            &m.text
        } else {
            &m.unfinished
        };
        // 订阅额度用完 / 限流（余额不足、欠费不算，见 persistent_failure）：记下这个模型到什么时候恢复，这期间托管不再用它开回合
        let limit = m.limit_reset.filter(|_| persistent_failure(e).is_none());
        // 一上来就失败、什么都没做的（余额不足、密钥不对、额度用完这类）：会话从侧栏收起，失败原因在作业日志和下一条会话的开头
        if (persistent_failure(e).is_some() || limit.is_some()) && conv.messages.iter().all(|m| m.tools.is_empty()) {
            if let Some(mut c) = st.convos.get(&conv_id) {
                c.folded = true;
                let _ = st.convos.upsert(c);
                let _ = ctx.app.emit("conversations-changed", ());
            }
        }
        if let Some(reset) = limit {
            return Err(limit_err(mark_limited(&pair, reset)));
        }
        return Err(format!("模型这一轮没有完成：{}", e.lines().next().unwrap_or("")));
    }
    Ok((conv_id, conv))
}

/// 第 2 档：开一条「只出方案」的会话，等你在会话里让 AI 动手。
async fn propose(ctx: &Ctx, site: &Site, item: &QueueItem) -> Result<String, String> {
    let msg = format!(
        "【运营 · 出方案】{title}\n\n{ev}\n请先查看这个页面对应的源文件，弄清现在的标题、描述、正文结构和站内链接，然后给出具体的改动方案：\n\
- 改哪些文件、哪几处、改成什么（标题和描述直接写出 2–3 个候选文案）；\n\
- 为什么这样改能回应上面的搜索意图；\n\
- 风险和需要我确认的地方。\n\
改动方向：{guide}\n\
这一轮只出方案，不要修改文件。我确认后会在这条会话里让你动手。\n{lang}",
        title = item.opp.title,
        ev = evidence_all(item),
        guide = guidance(&item.opp),
        lang = REPORT_IN_CHINESE,
    );
    let (conv_id, _) = run_conversation(ctx, site, "plan", "", msg).await?;
    site_ops::update_item(&ctx.site_dir(&site.id), &item.id, now(), |i| {
        i.status = "proposed".into();
        i.conv_id = conv_id;
        i.change_kind = "plan".into();
        i.verdict = "方案已写好，在会话里确认后让 AI 动手".into();
    })?;
    Ok(format!("「{}」已出方案", item.opp.title))
}

struct CodeBase {
    main: PathBuf,
    token: String,
    base_ref: String,
}

async fn code_base(ctx: &Ctx, site: &Site, job: &Job) -> Result<CodeBase, String> {
    let st = ctx.state();
    match site.source.as_str() {
        "github" => {
            let gh = st.conns.get(&site.gh_conn_id).map_err(|_| "站点的 GitHub 连接不存在".to_string())?;
            let token = crate::keychain::get_key(&gh.id)?;
            job.add_secret(&token);
            let main = crate::github::repo_dir(&gh.skill_dir, &site.repo)?;
            crate::github::ensure_checkout(&gh.skill_dir, &main.to_string_lossy(), &token, &gh.login, &gh.account_id).await?;
            crate::site_git::git_ok(&main, &["fetch", "--quiet", "origin", &site.default_branch], &token).await?;
            Ok(CodeBase { main, token, base_ref: format!("origin/{}", site.default_branch) })
        }
        _ => {
            let main = crate::site_git::code_dir(site, None)?;
            if !main.join(".git").exists() {
                return Err("站点文件夹不是 git 仓库：第 3、4 档需要用分支隔离改动，请先 git init 并提交一次".into());
            }
            // git init 了但一次都没提交（或默认分支名对不上）：分支没法从它切出来，先说清楚，别让 git 的原话冒到卡片上
            if crate::site_git::git_ok(&main, &["rev-parse", "--verify", "--quiet", &format!("{}^{{commit}}", site.default_branch)], "").await.is_err() {
                let any = crate::site_git::git_ok(&main, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"], "").await.is_ok();
                return Err(if any {
                    format!("站点文件夹的 git 仓库里没有「{}」分支：在站点设置里把默认分支改成仓库实际用的分支名", site.default_branch)
                } else {
                    "站点文件夹是 git 仓库但还没有任何提交：第 3、4 档需要用分支隔离改动，请先提交一次".into()
                });
            }
            // 在别的电脑上改了推到 GitHub 的，先取下来，别让 AI 在旧代码上改
            pull_latest(site, &main, job, Pull::Work).await?;
            Ok(CodeBase { main, token: String::new(), base_ref: site.default_branch.clone() })
        }
    }
}

fn page_exists_in(out: &Path) -> impl Fn(&str) -> bool + '_ {
    move |href: &str| {
        // 浏览器里复制的网址带百分号编码（中文路径），磁盘上是原文
        let raw = href.split(['#', '?']).next().unwrap_or("");
        let decoded = percent_decode(raw);
        let p = decoded.trim_start_matches('/');
        if p.is_empty() {
            return out.join("index.html").exists();
        }
        let p = p.trim_end_matches('/');
        out.join(p).join("index.html").exists() || out.join(format!("{p}.html")).exists() || out.join(p).is_file()
    }
}

/// 构建产物里所有文件的相对路径（`a/index.html`、`b.html`、`c.png`），最多几千个
pub(crate) fn built_files(out: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if out.len() > 20_000 {
                return;
            }
            if p.is_dir() {
                walk(&p, root, out);
            } else if let Ok(rel) = p.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut v = Vec::new();
    walk(out, out, &mut v);
    v
}

/// 构建产物里这个页面的 HTML。
fn built_html(out: &Path, path: &str) -> Option<String> {
    let decoded = percent_decode(path.split(['#', '?']).next().unwrap_or(""));
    let p = decoded.trim_matches('/');
    // /a/ → a/index.html；/a.html → a.html；/a → a.html
    let file = if p.is_empty() {
        out.join("index.html")
    } else if out.join(p).join("index.html").is_file() {
        out.join(p).join("index.html")
    } else if out.join(p).is_file() {
        out.join(p)
    } else {
        out.join(format!("{p}.html"))
    };
    std::fs::read_to_string(file).ok()
}

/// 构建产物里这个页面设了 noindex（不是给人看、也不让收录的页面）。
fn page_noindex(out: &Path, path: &str) -> bool {
    built_html(out, path).is_some_and(|h| crate::site_verify::meta_content(&h, "robots").to_ascii_lowercase().contains("noindex"))
}

/// 这条改动的对照文字，从构建出来的页面里取（见 `site_verify::snippets_from_build`）：这次构建的页面和
/// 改动前的构建（`prev`）比，多出来、这次差异里也有的句子。要验收的页面这次都没构建出来（服务端渲染的站）、
/// 或者页面上没有这次加的文字（只改了链接、结构化数据、属性）时是空的，这条就不查「新内容已生效」：
/// 没有渲染后的页面可比，不从源码猜。
fn built_snippets(prev: Option<&Path>, item: &QueueItem, out_dir: &Path, diff: &str) -> Vec<String> {
    let mut pages: Vec<(String, String, bool)> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let urls = item.new_pages.iter().chain(std::iter::once(&item.opp.page)).chain(item.also.iter().map(|o| &o.page)).chain(&item.pages);
    for u in urls.filter(|u| u.starts_with("https://")) {
        let path = path_of(u);
        if seen.contains(&path) || seen.len() >= 12 {
            continue;
        }
        seen.push(path.clone());
        let Some(new) = built_html(out_dir, &path) else { continue };
        let old = prev.and_then(|p| built_html(p, &path));
        let fresh = item.new_pages.iter().any(|n| crate::site_verify::same_page(n, u));
        // 新页面（或没有上次的构建）：导航、页脚这些每页都有的文字不挑，拿首页当对照
        pages.push((new, old.or_else(|| built_html(out_dir, "/")).unwrap_or_default(), fresh));
    }
    let added: String = diff.lines().filter(|l| l.starts_with('+') && !l.starts_with("+++")).map(|l| &l[1..]).collect::<Vec<_>>().join("\n");
    crate::site_verify::snippets_from_build(&pages, &added)
}

/// 任务要改的、AI 说改到的已有页面（路径）
fn focus_pages(item: &QueueItem) -> Vec<String> {
    use crate::page_guard::key;
    let fresh: HashSet<String> = item.new_pages.iter().map(|p| key(p)).collect();
    let mut focus: Vec<String> = Vec::new();
    for p in std::iter::once(&item.opp.page).chain(item.also.iter().map(|o| &o.page)).chain(&item.opp.batch).chain(&item.pages).filter(|p| !p.trim().is_empty()) {
        let k = key(p);
        if !fresh.contains(&k) && !focus.contains(&k) {
            focus.push(k);
        }
    }
    focus
}

/// 这次改动让哪些页面的标题、描述、H1 或主题变了（见 page_guard）。有两份构建就比页面，没有就拿线上页面对照差异
async fn core_changes(site: &Site, item: &QueueItem, prev: Option<&Path>, out_dir: &Path, diff: &str) -> Vec<crate::page_guard::Change> {
    use crate::page_guard as pg;
    let fresh: HashSet<String> = item.new_pages.iter().map(|p| pg::key(p)).collect();
    let focus = focus_pages(item);
    let edits = pg::Edits::of(diff);
    let is_static = !matches!(site.build.out_dir.trim(), "" | "." | "./");
    // 正文在线上数据库的，构建出来的页面看不出变化
    let docs = diff.contains(" b/.pilot/content/");
    if let (true, false, Some(prev)) = (is_static && crate::gate::has_pages(out_dir), docs, prev.map(Path::to_path_buf)) {
        let (out, focus) = (out_dir.to_path_buf(), focus.into_iter().collect::<HashSet<_>>());
        return tokio::task::spawn_blocking(move || pg::compare_builds(&prev, &out, &built_files(&out), &focus, &edits)).await.unwrap_or_default();
    }
    let mut got = pg::compare_live(&site.domain, &focus, &edits).await;
    // 标题是模板拼出来的，在源码里对不上：任务就是改标题的，按改了算
    for page in pg::intended(item).into_iter().filter(|p| !fresh.contains(p)) {
        if !got.iter().any(|c| c.page == page) {
            got.push(pg::Change { page, what: "标题或描述".into(), was: String::new(), guess: true });
        }
    }
    got
}

/// 站点所在托管方案的规则（没托管返回 None）。
fn group_rules(ctx: &Ctx, site: &Site) -> Option<crate::managed::ManagedGroup> {
    crate::managed::load(&ctx.state().data_dir).group_of(&site.id).cloned()
}

/// 第 3、4 档：在独立工作树的分支上让 AI 改好并提交；Pilot 跑检查、按差异判定类型、推送开 PR；
/// 第 4 档且整份差异都在白名单内时自动合并上线。
async fn implement(ctx: &Ctx, site: &Site, job: &Job, item: &QueueItem, level: u8) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let cb = code_base(ctx, site, job).await?;
    let base_sha = crate::site_git::git_ok(&cb.main, &["rev-parse", &cb.base_ref], "").await?;
    let short: String = item.id.chars().take(6).collect();
    let branch = format!("pilot/ops-{}-{short}", crate::site_git::slugify(&path_of(&item.opp.page).replace('/', " "), 32));
    if !crate::site_git::safe_branch(&branch) {
        return Err("分支名不合法".into());
    }
    let wt = crate::sites::build_root(&site_dir).join("work").join(&item.id);
    crate::site_git::worktree_at(&cb.main, &wt, &base_sha, Some(&branch)).await?;
    crate::site_git::share_node_modules(&cb.main, &wt);
    crate::site_git::share_node_modules(&crate::sites::build_root(&site_dir).join("deploy"), &wt);
    site_ops::update_item(&site_dir, &item.id, now(), |i| {
        i.branch = branch.clone();
        i.base_sha = base_sha.clone();
        i.replay.clear();
        // 重做是新的一轮：上一版用掉的「修一次」机会（修构建、补链接、质检重写）重新给
        i.build_fixed = false;
        i.links_fixed = false;
        i.dead_links_fixed = false;
        i.layout_fixed = false;
        i.facts_fixed = false;
        i.facts_rounds = 0;
        i.core_fixes = 0;
        i.core_checked = false;
        i.core_pages.clear();
        i.core_was.clear();
        i.core_live.clear();
        i.unverified.clear();
        i.jev_rewritten = false;
    })?;

    let mut plan_brief = group_rules(ctx, site).map(|g| g.brief()).unwrap_or_default();
    // `item` 是动手前读的，「你自己点的」刚记上，用最新的
    let queue = site_ops::load_queue(&site_dir);
    let guards = crate::page_guard::load(&ctx.state().data_dir, &site_dir, &site.domain, &queue, now());
    plan_brief.push_str(&crate::page_guard::work_brief(queue.iter().find(|i| i.id == item.id).unwrap_or(item), &guards));
    // 正文在线上数据库里的站点（content_skill）：先在你的站点文件夹里把要改的文档取进工作区，提交成改动前的样子，
    // AI 只改这些 JSON；差异从这个提交算起，看改动时就是文档前后的对比
    let mut base_sha = base_sha;
    if let Some(brief) = fetch_content_docs(site, &site_dir, job, item, &wt, &mut base_sha).await {
        plan_brief.push_str(&brief);
    }
    if !item.replay.is_empty() {
        plan_brief.push_str(&format!("【上一版】这条你之前改过，但主分支后来也改了同一处（多半是同时改好的另一条先上线了），那一版合不进去。现在的工作区已经是最新的主分支：保留主分支上已有的改动，在它的基础上按上一版的意图重做，不要把别人刚改的改回去，也不要重复加。上一版的改动：\n```diff\n{}\n```\n\n", item.replay));
    }
    // 计划里的任务可能一次涉及几十个页面（全站改标题）：分批改、分批上线，见 site_ops::next_batch
    if !item.opp.batch.is_empty() {
        plan_brief.push_str(&format!(
            "【分批任务 · 第 {} 批】这条任务分批做，这次只改下面这 {} 个页面，其余的 Pilot 会接着排，不要动，也不用写「还要改」：\n{}\n",
            item.opp.batch_no,
            item.opp.batch.len(),
            item.opp.batch.join("\n")
        ));
    } else if item.opp.kind == "plan" {
        plan_brief.push_str(&format!(
            "【页面很多时分批做】这条任务如果要改的页面超过 {n} 个（比如全站改标题）：这次只改最重要的 {n} 个，依据里点名的先改，其余的不要动，把它们的路径一个不漏地单独写一行，放在说明之后、最后两行之前：「还要改：/a/ /b/ /c/」（同一篇自动生成的繁体版这类不用列）。Pilot 这批上线后会按清单接着排。不超过 {n} 个就不用写这一行。\n",
            n = site_ops::BATCH_PAGES
        ));
    }
    if !site.ops.content_code.is_empty() {
        plan_brief.push_str(&format!("【页面写在代码里】这个站点的页面内容（标题、描述、文章）写在这些代码文件里，需要时可以直接改，按上面的代码改动规则来：{}。新加的代码不要读环境变量、执行命令、请求外部服务。\n\n", site.ops.content_code.join("、")));
    }
    if !item.retry_note.is_empty() {
        if item.auto_retried {
            plan_brief.push_str(&format!("【上次没做成】这条任务上次没跑完，原因和内容无关（{}），已经从头再来：工作区是干净的，按下面的要求做就行。\n", item.retry_note.lines().next().unwrap_or("")));
        } else {
            plan_brief.push_str(&format!("【上次的问题】这条改动上次上线后，线上验收没通过，已经回滚：{}。这次先找到原因再改；改完确认构建结果里有对应页面、网址和你写的一致。\n", item.retry_note));
        }
    }
    let msg = format!(
        "【运营 · 改动】{title}\n\n{ev}\n{plan_brief}今天是 {today}（发布日期、更新日期都按这个写）。{year}\n\
当前目录是 Pilot 为这个任务准备的独立工作区（分支 `{branch}`，基于默认分支 `{base}`）。请直接完成改动：\n\
读站点要省：只看这次要改的页面、它的模板，以及准备互相链接的两三篇，不要逐篇通读；需要查询词等数据用站点数据工具查。\n\
1. 找到这个页面对应的源文件，按上面的依据修改。改动方向：{guide}\n\
2. 改动小而集中，{scope}；不要改网址、依赖、构建和部署配置，也不要动推荐链接 / 邀请码。\n\
   {code_rule}\n\
{EDIT_STEPS}\n\
不要推送、不要开 PR、不要部署——这些由 Pilot 在审核规则通过后执行；除上面说的以外需要确认的操作在这里会被自动拒绝。\n\
如果查下来确实不该改（站点有意这样、问题已经不存在），不要为了交差硬改：不提交，回复的最后一行写「不用改：一句话原因」，不用写下面那两行。\n\
完成后另起一段，用两三句中文说明改了哪些文件、为什么这样改（{lang}）。然后在最后两行按这个格式写出这次涉及的公开页面（Pilot 上线后会逐个打开验收）：\n\
新页面：这次新增的页面完整网址，多个用空格分开（没有就写「无」）\n\
改动的页面：内容有变化的已有页面完整网址（新加的文字会出现在哪些页面，都列上）",
        title = item.opp.title,
        today = today(),
        year = site_ops::title_year_rule(chrono::Local::now().date_naive()),
        scope = if item.also.is_empty() { "只处理这一个机会".to_string() } else { format!("只处理上面这 {} 条", item.also.len() + 1) },
        ev = evidence_all(item),
        base = site.default_branch,
        guide = guidance(&item.opp),
        lang = REPORT_IN_CHINESE,
        // 托管方案里写了代码改动的规则（见 plan_brief 的【代码改动】）；没托管就按保守的来
        code_rule = if group_rules(ctx, site).is_some() { "代码能不能改、改多少，按上面【代码改动】的规则。" } else { "能用站点现有的数据字段和组件做到，就只改内容和数据；确实要改代码，只做最小的改动。" },
    );
    job.line(&format!("交给 AI：{}", item.opp.title));
    let (conv_id, conv) = run_conversation(ctx, site, "auto", &wt.to_string_lossy(), msg).await?;
    // 用户在 AI 改的时候取消了：改动留在工作树和分支上，不再往下检查、推送
    if job.canceled() {
        return Err("已取消".into());
    }
    let reply = conv.messages.iter().rev().find(|m| m.role == "assistant").map(|m| m.text.clone()).unwrap_or_default();
    let summary = final_summary(&reply);
    let (new_pages, pages) = crate::site_verify::reported_pages(&reply, &site.domain);
    site_ops::update_item(&site_dir, &item.id, now(), |i| {
        i.conv_id = conv_id.clone();
        i.model_used = format!("{} · {}", conv.brain, conv.model);
        i.ai_summary = summary.clone();
        i.pages = pages.clone();
        i.new_pages = new_pages.clone();
        i.unverified = unverified_from(&reply).unwrap_or_default();
        if i.opp.kind == "plan" && i.opp.batch.is_empty() {
            i.opp.batch_rest = site_ops::batch_rest_from(&reply, &site.domain);
        }
    })?;
    // 收尾：没提交的改动由 Pilot 提交；完全没改动就算失败。
    if !crate::site_git::is_clean(&wt).await || crate::site_git::git(&wt, &["status", "--porcelain"], "").await.map(|o| !o.stdout.is_empty()).unwrap_or(false) {
        let msg = format!("ops: improve {}", path_of(&item.opp.page));
        let left = crate::site_git::commit_leftovers(&wt, &base_sha, &msg).await?;
        if !left.is_empty() {
            job.line(&format!("AI 自己提交过了，没提交的新文件当作它的草稿留在工作区、不进分支：{}", left.join("、")));
        }
    }
    verify_and_ship(ctx, site, job, item, level, &cb, &wt, &base_sha, &branch).await
}

/// AI 改完之后由 Pilot 做的事：确认有提交 → 构建和检查 → 按规则判定 → 推送 / 开 PR → 自动上线或留给你确认。
/// 「重新检查」也走这里（改动已经在分支上，不再让 AI 改一遍）。
#[allow(clippy::too_many_arguments)]
/// 上线前有一项没过（构建 / 检查、孤立新页面、内容质检）：把原因交回 AI 在同一个分支上改一次并提交，
/// 不推送、不上线；调用方随后再走一遍检查和判定。
/// 正文在线上数据库里的站点：把这条任务要改的文档取进工作区的 .pilot/content/，提交，改 base_sha 指向这个提交。
/// 返回写给 AI 的说明（没有生效的内容技能返回 None）。取不到的文档只记一行，不中断任务。
async fn fetch_content_docs(site: &Site, site_dir: &Path, job: &Job, item: &QueueItem, wt: &Path, base_sha: &mut String) -> Option<String> {
    if site.source != "local" {
        return None;
    }
    let cs = crate::content_skill::active(site_dir)?;
    let repo = crate::site_git::code_dir(site, None).ok()?;
    let mut paths: Vec<String> = Vec::new();
    for u in std::iter::once(&item.opp.page).chain(item.also.iter().map(|o| &o.page)).chain(item.opp.batch.iter()) {
        let p = path_of(u);
        if u.trim().is_empty() || !p.starts_with('/') || paths.contains(&p) || paths.len() >= 8 {
            continue;
        }
        paths.push(p);
    }
    let _ = std::fs::create_dir_all(wt.join(crate::content_skill::CONTENT_DIR));
    let mut got: Vec<String> = Vec::new();
    for p in &paths {
        let rel = crate::content_skill::file_for(p);
        let abs = wt.join(&rel);
        let (ok, out) = crate::content_skill::run(&repo, &cs.skill, &cs.get, &["{path}", "{file}"], &[("{path}", p), ("{file}", &abs.to_string_lossy())]).await;
        if ok && abs.is_file() {
            job.line(&format!("取出线上文档 {p} → {rel}"));
            got.push(rel);
        } else {
            job.line(&format!("取不到 {p} 的线上文档：{}", out.lines().last().unwrap_or("没有输出")));
        }
    }
    if !got.is_empty() {
        let mut add = vec!["add", "-f", "--"];
        add.extend(got.iter().map(String::as_str));
        if crate::site_git::git_ok(wt, &add, "").await.is_ok() && crate::site_git::git_commit_ok(wt, &["commit", "-qm", "pilot: 取出线上文档（改动前）"]).await.is_ok() {
            if let Ok(h) = crate::site_git::git_ok(wt, &["rev-parse", "HEAD"], "").await {
                *base_sha = h.trim().to_string();
                let b = base_sha.clone();
                let _ = site_ops::update_item(site_dir, &item.id, now(), |i| i.base_sha = b.clone());
            }
        }
    }
    let list = if got.is_empty() { "（这次没有要改的已有文档）".to_string() } else { got.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join("、") };
    Some(format!(
        "【正文在线上数据库里】这个站点的文章正文不在仓库文件里，存在线上数据库，用仓库里的技能 `{skill}` 管理（{summary}）。\n\
Pilot 已经把这次要改的文档从线上取出来放在工作区：{list}（每份就是线上那篇文档的完整 JSON）。\n\
- 直接改这些 JSON 里的字段（标题、描述、正文等），字段名、格式和不该改的字段（网址、语言、类型这类）照原样，规矩看 `{skill}/SKILL.md`；\n\
- 要新建页面：在 `{dir}/` 下新建一份 JSON，格式参照已取出的文档和技能里的说明（技能要求新文档先设草稿的就照做）；\n\
- 不要运行技能里的脚本：取文档、校验、写入都由 Pilot 来做，你这里也没有接口密钥；不要写补丁脚本，也不要改仓库里的导入文件、种子数据（改了不会影响线上）；\n\
- {media}\n\
- 改好后按本轮的提交要求处理。Pilot 先用技能校验，再写入线上。\n\
下面步骤里说的「找到源文件」，对这类改动就是改上面这些 JSON，构建按本轮要求处理。\n\n",
        media = if cs.upload.is_empty() {
            "这个站的内容技能不能上传图片：正文先不放截图，仓库里的图片目录也不要放（不会上线）；缺图照截图说明里「确实截不到时」的办法记一条待办".to_string()
        } else {
            format!(
                "配截图：截图存到 `{m}/<有意义的文件名>.png`（不要放进仓库自己的图片目录，那里的图不会上线），文档里要放图的地方直接写这个相对路径，\
比如正文 `<figure><img src=\"{m}/x.png\" alt=\"…\"><figcaption>…</figcaption></figure>`、封面这类图片字段写 `{m}/x.png`；\
Pilot 写入前会用技能把图传上去、换成线上地址。图片压缩到合理大小，截图连同文档一起提交",
                m = crate::content_skill::MEDIA_DIR
            )
        },
        skill = cs.skill,
        summary = if cs.summary.is_empty() { "改动要通过技能的命令写入" } else { cs.summary.as_str() },
        dir = crate::content_skill::CONTENT_DIR,
    ))
}

/// 内容技能的改动：找到这条的工作区（没了就按分支最新提交重建）和改到的文档
async fn content_docs(site: &Site, site_dir: &Path, item: &QueueItem) -> Result<(crate::content_skill::ContentSkill, PathBuf, PathBuf, Vec<String>), String> {
    let cs = crate::content_skill::active(site_dir).ok_or("这个站点没有确认过的内容技能（站点设置 → 内容技能）")?;
    let repo = crate::site_git::code_dir(site, None)?;
    if item.branch.is_empty() || item.head_sha.is_empty() {
        return Err("这条改动没有分支，没有要写入的文档".into());
    }
    let wt = crate::sites::build_root(site_dir).join("work").join(&item.id);
    let at_head = crate::site_git::git_ok(&wt, &["rev-parse", "HEAD"], "").await.map(|h| h.trim() == item.head_sha).unwrap_or(false);
    if !at_head {
        crate::site_git::worktree_at(&repo, &wt, &item.head_sha, None).await?;
    }
    let names = crate::site_git::git_ok(&wt, &["diff", "--name-only", "--diff-filter=AM", &item.base_sha, &item.head_sha], "").await?;
    let docs = crate::content_skill::changed_docs(&names.lines().map(|l| l.trim().to_string()).collect::<Vec<_>>());
    if docs.is_empty() {
        return Err("这条改动里没有改到线上文档".into());
    }
    Ok((cs, repo, wt, docs))
}

/// 用技能逐份校验（不写入线上）；返回这一轮的记录和是否都通过
async fn content_runs(cs: &crate::content_skill::ContentSkill, repo: &Path, wt: &Path, docs: &[String], head: &str, apply: bool, job: &Job) -> (Vec<crate::content_skill::Run>, bool) {
    let (tpl, kind) = if apply { (&cs.apply, "apply") } else { (&cs.check, "check") };
    let mut runs = Vec::new();
    // 文档里引用的截图（.pilot/media/）先用技能传上去、换成线上地址，换好的另存在工作区旁边，交给校验和写入
    let out_dir = wt.with_file_name(format!("{}.upload", wt.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()));
    for d in docs {
        let abs = match crate::content_skill::with_media(cs, repo, wt, d, &out_dir).await {
            Ok((f, log)) => {
                log.iter().for_each(|l| job.line(l));
                f
            }
            Err(e) => {
                job.line(&format!("{} {d}：没通过", if apply { "写入" } else { "试运行" }));
                job.line(&format!("  {e}"));
                runs.push(crate::content_skill::Run { at: now(), kind: kind.into(), file: d.clone(), head: head.into(), ok: false, output: e });
                return (runs, false);
            }
        };
        let (ok, output) = crate::content_skill::run(repo, &cs.skill, tpl, &["{file}"], &[("{file}", &abs.to_string_lossy())]).await;
        job.line(&format!("{} {d}：{}", if apply { "写入" } else { "试运行" }, if ok { "通过" } else { "没通过" }));
        for l in output.lines().take(40) {
            job.line(&format!("  {l}"));
        }
        runs.push(crate::content_skill::Run { at: now(), kind: kind.into(), file: d.clone(), head: head.into(), ok, output });
        if !ok {
            return (runs, false);
        }
    }
    (runs, true)
}

/// 线上文档写入前的原文存在哪：站点数据目录 content_backup/<条目>/，文件名同工作区里的文档
fn doc_backup_dir(site_dir: &Path, item_id: &str) -> PathBuf {
    site_dir.join("content_backup").join(item_id)
}

/// 把这次要写入的文档在改动前的样子存下来。改动前没有的（新文章）不存：写回去只能覆盖，删不掉新建的文档
async fn backup_docs(wt: &Path, base: &str, docs: &[String], dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::create_dir_all(dir);
    for d in docs {
        if let Ok(old) = crate::site_git::git_ok(wt, &["show", &format!("{base}:{d}")], "").await {
            let name = d.rsplit('/').next().unwrap_or(d);
            let _ = std::fs::write(dir.join(name), old);
        }
    }
}

/// 把存下的原文用内容技能写回线上（每份先试运行再写入）；返回写回了几份。一份原文都没有（全是新文章）算失败
async fn restore_docs(cs: &crate::content_skill::ContentSkill, repo: &Path, dir: &Path, job: &Job) -> Result<usize, String> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).map(|r| r.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect()).unwrap_or_default();
    files.sort();
    if files.is_empty() {
        return Err("没有存下的原文（新写的文章写不回去，要在后台手动下架）".into());
    }
    for f in &files {
        let path = f.to_string_lossy().to_string();
        for tpl in [&cs.check, &cs.apply] {
            let (ok, out) = crate::content_skill::run(repo, &cs.skill, tpl, &["{file}"], &[("{file}", &path)]).await;
            if !ok {
                let name = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                return Err(format!("{name}：{}", out.lines().last().unwrap_or("")));
            }
        }
        job.line(&format!("原文已写回：{}", f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()));
    }
    Ok(files.len())
}

/// 卡片上的「试运行」：用技能校验这条改动里的每份文档，不写入线上
async fn content_check(ctx: &Ctx, site: &Site, job: &Job, item_id: &str) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let item = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item_id).ok_or("这条改动不存在")?;
    job.step("check", "running", "");
    let (cs, repo, wt, docs) = content_docs(site, &site_dir, &item).await.inspect_err(|e| job.step("check", "failed", e))?;
    let (runs, ok) = content_runs(&cs, &repo, &wt, &docs, &item.head_sha, false, job).await;
    site_ops::update_item(&site_dir, item_id, now(), |i| i.content_runs = runs.clone())?;
    ctx.emit_queue(&site.id);
    if ok {
        job.step("check", "ok", &format!("{} 份文档", docs.len()));
        Ok(format!("试运行通过：{} 份文档，可以写入线上", docs.len()))
    } else {
        let bad = runs.last().map(|r| r.file.clone()).unwrap_or_default();
        job.step("check", "failed", &bad);
        Err(format!("试运行没通过：{bad}，详情见卡片上的输出"))
    }
}

/// 卡片上的「写入线上」：先再试运行一遍（线上文档这期间可能被改过），都通过才逐份写入；
/// 写完照常线上验收。这条还改了站点代码的，正文写完留给你点「上线」合并发布。
async fn content_apply(ctx: &Ctx, site: &Site, job: &Job, item_id: &str) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let item = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item_id).ok_or("这条改动不存在")?;
    if item.status != "proposed" {
        return Err("这条改动已经处理过了".into());
    }
    job.step("check", "running", "");
    let (cs, repo, wt, docs) = content_docs(site, &site_dir, &item).await.inspect_err(|e| job.step("check", "failed", e))?;
    let (mut runs, ok) = content_runs(&cs, &repo, &wt, &docs, &item.head_sha, false, job).await;
    if !ok {
        site_ops::update_item(&site_dir, item_id, now(), |i| i.content_runs = runs.clone())?;
        ctx.emit_queue(&site.id);
        job.step("check", "failed", "");
        return Err("写入前的试运行没通过，没有写入任何文档；详情见卡片上的输出".into());
    }
    job.step("check", "ok", "");
    // 改动前的原文（派任务时刚从线上取下来的那一版）存进站点数据目录：验收没过、之后要回滚时写回去
    backup_docs(&wt, &item.base_sha, &docs, &doc_backup_dir(&site_dir, item_id)).await;
    job.step("apply", "running", "");
    let (applied, ok) = content_runs(&cs, &repo, &wt, &docs, &item.head_sha, true, job).await;
    let written: Vec<String> = applied.iter().filter(|r| r.ok).map(|r| r.file.clone()).collect();
    runs.extend(applied);
    let snapshot = data_before(&site_dir, site, &item);
    site_ops::update_item(&site_dir, item_id, now(), |i| {
        i.content_runs = runs.clone();
        if ok {
            i.content_applied_at = now();
            snapshot(i);
        }
    })?;
    ctx.emit_queue(&site.id);
    if !ok {
        job.step("apply", "failed", "");
        let done = if written.is_empty() { "没有写入任何文档".to_string() } else { format!("已经写入了 {}", written.join("、")) };
        return Err(format!("写入线上没成功（{done}）；详情见卡片上的输出"));
    }
    job.step("apply", "ok", &format!("{} 份文档", docs.len()));
    log_item(ctx, site, "shipped", &item, &format!("正文已写入线上：{}", docs.join("、")));
    // 还改了站点代码（.pilot/ 以外的文件）：正文已经生效，代码部分照常走「上线」
    let names = crate::site_git::git_ok(&wt, &["diff", "--name-only", &item.base_sha, &item.head_sha], "").await.unwrap_or_default();
    if names.lines().any(|l| !l.trim().is_empty() && !l.starts_with(".pilot/")) {
        job.step("verify", "skipped", "还改了站点代码，点「上线」时一起验收");
        job.step("indexnow", "skipped", "");
        return Ok("正文已写入线上。这条还改了站点代码，点「上线」合并并发布".into());
    }
    let spec = spec_for(site, &item, false);
    job.step("verify", "running", "");
    let rep = crate::site_verify::run(&spec, job, true).await;
    let mut attention = rep.soft.clone();
    attention.extend(rep.hard.iter().cloned());
    job.step("verify", if rep.hard.is_empty() { "ok" } else { "failed" }, &rep.hard.join("；"));
    // 验收没过：把原文写回去（和合并上线验收没过回滚一样）；写不回去的照常记上线，问题挂在条目上要你看
    if !rep.hard.is_empty() {
        let why = rep.hard.join("；");
        job.step("indexnow", "skipped", "");
        match restore_docs(&cs, &repo, &doc_backup_dir(&site_dir, item_id), job).await {
            Ok(n) => {
                log_item(ctx, site, "rolled_back", &item, &format!("正文写入后线上验收没通过（{why}），已把 {n} 份原文写回去"));
                downgrade_if_repeated(ctx, site, &item.opp.change);
                site_ops::update_item(&site_dir, item_id, now(), |i| {
                    i.status = "failed".into();
                    i.verify_rollbacks += 1;
                    i.content_applied_at = 0;
                    i.retry_note = why.clone();
                    i.auto_retried = false;
                    i.note = format!("正文写入后线上验收没通过（{why}），已把原文写回线上。可以「让 AI 重新改」，AI 会拿到失败原因。");
                })?;
                ctx.emit_queue(&site.id);
                ctx.notify(&format!("{} · 正文写入后验收没通过，已写回原文", site.name), &item.opp.title);
                crate::site_git::remove_worktree(&repo, &wt).await;
                let _ = crate::site_git::git(&repo, &["branch", "-D", &item.branch], "").await;
                return Err(format!("正文写入后线上验收没通过（{why}），已把原文写回去"));
            }
            Err(e) => job.line(&format!("原文没能写回去：{e}")),
        }
    } else if !site.data.indexnow_key.is_empty() && !site.domain.is_empty() && !rep.passed.is_empty() {
        crate::indexnow::submit_step(site, &site_dir, &rep.passed, job).await;
    } else {
        job.step("indexnow", "skipped", "");
    }
    record_shipped(ctx, site, item_id, &Shipped { url: String::new(), checks: rep.checks.clone(), attention })?;
    crate::site_git::remove_worktree(&repo, &wt).await;
    let _ = crate::site_git::git(&repo, &["branch", "-D", &item.branch], "").await;
    Ok(if rep.hard.is_empty() { "正文已写入线上，线上验收通过".into() } else { format!("正文已写入线上，但线上验收有问题要你核对：{}", rep.hard.join("；")) })
}

async fn fix_round(ctx: &Ctx, site: &Site, job: &Job, item: &QueueItem, wt: &Path, msg: String, label: &str, commit: &str) -> Result<(), String> {
    let site_dir = ctx.site_dir(&site.id);
    let before = crate::site_git::head_sha(wt).await;
    // 一条任务里最多再跑三轮 AI（修构建、重写、补链接）：每轮前都看额度，别一条就把本周的 token 花光
    if let Some(why) = over_tokens(&budget(site, &site_dir, &ctx.state().convos)) {
        return Err(format!("{label}前额度已用完：{why}"));
    }
    let msg = format!(
        "{msg}\n{FIX_STEPS}。不要推送、不要开 PR、不要部署。\n\
最后另起一段，用两三句中文说明这次改了什么（{lang}）。",
        lang = REPORT_IN_CHINESE,
    );
    let (_, conv) = run_conversation(ctx, site, "auto", &wt.to_string_lossy(), msg).await?;
    if job.canceled() {
        return Err("已取消".into());
    }
    let summary: String = conv.messages.iter().rev().find(|m| m.role == "assistant").map(|m| final_summary(&m.text).chars().take(400).collect()).unwrap_or_default();
    // 修的这轮重新报了「未核实」就按新的算；没报的保留原来的
    let unverified = conv.messages.iter().rev().find(|m| m.role == "assistant").and_then(|m| unverified_from(&m.text));
    let _ = site_ops::update_item(&site_dir, &item.id, now(), |i| {
        i.ai_summary = format!("{}\n\n（{label}：{summary}）", i.ai_summary);
        if let Some(u) = &unverified {
            i.unverified = u.clone();
        }
    });
    if crate::site_git::git(wt, &["status", "--porcelain"], "").await.map(|o| !o.stdout.is_empty()).unwrap_or(false) {
        let left = crate::site_git::commit_leftovers(wt, &before, commit).await?;
        if !left.is_empty() {
            job.line(&format!("AI 自己提交过了，没提交的新文件当作它的草稿留在工作区、不进分支：{}", left.join("、")));
        }
    }
    Ok(())
}

/// 没核实的内容最多交回 AI 改几次
const FACTS_ROUNDS: u32 = 2;

/// 有没核实的内容时交回 AI 的话。`last`＝最后一次。`sources` 是第一轮打开过的网页（见 fact_sources）：这一轮是新会话，
/// 不给它就会把早就查证过的又报成没核实
fn facts_message(title: &str, claims: &[String], unverified: &str, sources: &str, last: bool) -> String {
    let mut msg = format!("你刚才在当前分支上为「{title}」做的改动里有没核实的内容，上线前要改掉：\n");
    if !claims.is_empty() {
        msg.push_str(&format!(
            "- 做这次改动时没有联网，却写成了当天核对过，一共 {} 处：\n{}\n  改成所依据资料在站内原有的核对日期；没有原来的日期就去掉这句。不管这一轮能不能联网，都不要再写成今天核对。必填的日期字段用站内那份资料原来的日期。\n",
            claims.len(),
            claims.iter().map(|c| format!("  - {c}")).collect::<Vec<_>>().join("\n")
        ));
    }
    if !unverified.is_empty() {
        msg.push_str(&format!("- 你说这些写进页面的内容没核实：{unverified}\n"));
    }
    let known = if sources.is_empty() { "站内已核对资料" } else { "站内已核对资料或下面【已经查到的资料】" };
    msg.push_str(&format!("把这次新写的内容再对一遍：{known}能支持的保留；还缺来源的，能联网就先打开官方页面核对，核对到的也保留；"));
    msg.push_str("支持不了的数字、规则、界面文字去掉，或改成「以官方页面显示为准」这类不下结论的写法；自己概括的说法不要写成官方原文，来源说明里写清楚是概括的。\n\
繁体、英文等其它语言版本里的同一处一起改。只改这些，不要扩大范围，不要改网址、依赖、构建和部署配置。\n");
    msg.push_str(UNVERIFIED_LINE.replace("、「新页面」那行之前", "").as_str());
    msg.push_str("这里只列改完以后页面里还留着的。\n");
    if last {
        msg.push_str("这是最后一次机会，上面每一条都要有着落，三选一：核对到来源的保留，对不上的改成来源里的说法；核对不到、打不开的，不管看起来对不对，都删掉或改成「以官方页面显示为准」（具体数字和规则要去掉，不能留着再补这一句）。\
不要把拿不准的留在页面上再报一遍：改完后页面里应该没有没核实的内容。\n");
    }
    msg.push_str(&crate::fact_sources::note(sources));
    msg
}

/// 用 gate 判一遍：拿改动前后两份网页比。上次上线的构建带着站点文件夹里 git 不管的配置（gatesor 的邀请码写在 .env 里），
/// 这次给 AI 的工作目录里没有，网页上就会「少」东西：看着有问题时，把改动前的代码也在同样的条件下构建一份再比，以那次为准。
#[allow(clippy::too_many_arguments)]
async fn run_gate(ctx: &Ctx, site: &Site, job: &Job, main: &Path, split: crate::gate::Split, diff: &str, wt: &Path, base_sha: &str, head_sha: &str, prev: Option<PathBuf>, out: &Path, rules: &crate::managed::Rules<'_>) -> crate::gate::Outcome {
    // 产物目录就是源码目录的站（Go）没有静态网页可比
    let is_static = !matches!(site.build.out_dir.trim(), "" | "." | "./");
    let site_dir = ctx.site_dir(&site.id);
    gate_same_conditions(site, &site_dir, job, main, split, prev.filter(|_| is_static), |prev| crate::gate::Case {
        diff, wt, base_sha, head_sha, domain: &site.domain, money_ok: rules.lets("money"), money_add_ok: rules.tier == "open", prev, out: is_static.then(|| out.to_path_buf()),
    })
    .await
}

async fn gate_same_conditions<'a>(site: &Site, site_dir: &Path, job: &Job, main: &Path, split: crate::gate::Split, prev: Option<PathBuf>, case: impl Fn(Option<PathBuf>) -> crate::gate::Case<'a>) -> crate::gate::Outcome {
    let first = crate::gate::compare(case(prev.clone()), split.clone()).await;
    // 手里那份本来就是在同样条件下构建的（见 plain_base）：不用再比
    if !first.from_pages || job.canceled() || prev.is_none_or(|p| p.starts_with(base_cache(site_dir))) {
        return first;
    }
    job.line(&format!("和上次上线的网页比，有这些变化：{}。先确认是不是两次构建用的本机配置不一样：把改动前的代码也用这次的条件构建一份再比", first.ask.join("；")));
    let sha = case(None).base_sha.to_string();
    match plain_base(site, site_dir, job, main, &sha).await {
        Some(base) => {
            let again = crate::gate::compare(case(Some(base)), split).await;
            job.line(if again.from_pages { "同样条件下比，还是有变化，确实是这次改动引起的" } else { "同样条件下比没有变化：是本机配置的差别，不是这次改动引起的" });
            again
        }
        None => first,
    }
}

async fn verify_and_ship(ctx: &Ctx, site: &Site, job: &Job, item: &QueueItem, level: u8, cb: &CodeBase, wt: &Path, base_sha: &str, branch: &str) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let (wt, base_sha, branch) = (wt.to_path_buf(), base_sha.to_string(), branch.to_string());
    let commits = crate::site_git::commits_between(&wt, &base_sha, "HEAD").await;
    if commits.is_empty() {
        // 体检类任务 AI 没改：拿工作区刚构建的产物重查一遍，清单里的页面都没问题了就是之前的改动已经修好了，算完成，不是失败
        if matches!(item.opp.kind.as_str(), "schema" | "img_audit") {
            let out = crate::site_make::out_dir(&site.app_dir(&wt), &site.build.out_dir);
            if out.join("index.html").is_file() {
                let domain = site.domain.clone();
                let kind = item.opp.kind.clone();
                let evidence = std::iter::once(item.opp.evidence.as_str()).chain(item.also.iter().map(|o| o.evidence.as_str())).collect::<Vec<_>>().join("\n");
                let fixed = tokio::task::spawn_blocking(move || !crate::page_audit::still_has(&crate::page_audit::audit(&out, &domain), &kind, &evidence)).await.unwrap_or(false);
                if fixed {
                    crate::site_git::remove_worktree(&cb.main, &wt).await;
                    let _ = crate::site_git::git(&cb.main, &["branch", "-D", &branch], "").await;
                    let note = "AI 检查后发现这些页面的问题已经修好了（之前上线的改动已经覆盖），这次不用改；Pilot 用构建产物重查确认过".to_string();
                    if let Some(d) = site_ops::update_item(&site_dir, &item.id, now(), |i| {
                        i.status = "done".into();
                        i.note = note.clone();
                    })? {
                        log_item(ctx, site, "fixed", &d, &note);
                    }
                    ctx.emit_queue(&site.id);
                    job.step("ship", "skipped", "问题已经修好了，不用改");
                    return Ok(note);
                }
            }
        }
        crate::site_git::remove_worktree(&cb.main, &wt).await;
        let _ = crate::site_git::git(&cb.main, &["branch", "-D", &branch], "").await;
        // AI 查完判断不该改：这是结论，不是失败，不用你再处理。修复任务的结论同时清掉那条改动的待核对（开这条任务就是为了它）
        let summary = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item.id).map(|i| i.ai_summary).unwrap_or_default();
        if let Some(why) = no_change_reason(&summary) {
            continue_batch(ctx, site, &item.id);
            let note = format!("{NO_CHANGE}{why}");
            if let Some(d) = site_ops::update_item(&site_dir, &item.id, now(), |i| {
                i.status = "done".into();
                i.note = note.clone();
            })? {
                log_item(ctx, site, "fixed", &d, &note);
            }
            if let Some(parent) = item.opp.key.strip_prefix("followup:") {
                let _ = site_ops::update_item(&site_dir, parent, now(), |i| i.attention.clear());
            }
            ctx.emit_queue(&site.id);
            job.step("ship", "skipped", "AI 查完认为不用改");
            // 修主分支的任务查完说代码没问题（多半是构建时下载字体 / 依赖之类的网络临时失败）：卡住的改动马上重新上线一次，
            // 不用等调度半小时后再试、卡片一直挂着「失败了」。再失败不会再开修复任务（同一天只开一次），不会来回打转
            if item.opp.kind == DEPLOY_FIX {
                if let Some(s) = site_ops::load_queue(&site_dir).into_iter().filter(stuck_unshipped).max_by_key(|i| i.updated_at) {
                    job.line("AI 确认主分支的代码本身没问题，上次多半是网络之类的临时失败：马上重新上线卡住的改动");
                    return match Box::pin(accept(ctx, site, job, &s.id, s.auto)).await {
                        Ok(m) => Ok(format!("{note}；重新上线：{m}")),
                        Err(e) => Err(format!("{note}；重新上线还是没成功：{}", brief(&e))),
                    };
                }
            }
            return Ok(note);
        }
        return Err("AI 没有做出任何改动（详见会话）".into());
    }
    // AI 跑构建时顺手提交进来的、构建脚本每次都会重写的数据文件（比如同步手续费）：还原成改动前的样子再往下走，
    // 不和内容改动绑在一个提交里上线（单独回滚这条内容时不会把费率数据一起退回去，也不和每天的数据更新撞车）
    let reverted = revert_generated(site, &wt, &base_sha).await;
    if !reverted.is_empty() {
        job.line(&format!("还原了构建时自动生成的数据文件，不算这次的改动：{}", reverted.join("、")));
    }
    let stray = strip_scratch(&wt, &base_sha).await;
    if !stray.is_empty() {
        job.line(&format!("去掉了 AI 留下的临时文件，不跟着上线：{}", stray.iter().map(|d| format!("{d}/")).collect::<Vec<_>>().join("、")));
    }
    let head_sha = crate::site_git::head_sha(&wt).await;
    // 先记下 AI 的提交：之后推送、开 PR 这些失败了，自动重试走「重新检查」接着用，不会把分支重置、整条重做
    let _ = site_ops::update_item(&site_dir, &item.id, now(), |i| i.head_sha = head_sha.clone());
    if let Ok(out) = crate::site_git::git_ok(&wt, &["diff", "--name-only", &base_sha, &head_sha], "").await {
        let files: Vec<String> = out.lines().map(str::trim).filter(|l| !l.is_empty()).take(30).map(str::to_string).collect();
        let _ = site_ops::update_item(&site_dir, &item.id, now(), |i| i.files = files.clone());
    }
    // 检查：构建 + 站点自带的检查命令
    if crate::site_git::unshare_node_modules_if_changed(&wt) {
        job.line("AI 改了依赖的锁文件，不用共享的 node_modules，按这份锁文件重新装");
    }
    // 从干净的文件夹开始检查：AI 自己跑构建留下的产物和缓存先清掉（依赖留着）。验证的是提交进去的内容，
    // 和「改动前的代码」那次对比的条件也才一样（那次是全新检出的目录）
    if !site.build.build.trim().is_empty() {
        let gone = crate::site_git::clean_ignored(&wt).await;
        if !gone.is_empty() {
            job.line(&format!("先清掉文件夹里之前构建留下的产物和缓存（{}），从干净状态开始检查", gone.iter().take(6).cloned().collect::<Vec<_>>().join("、")));
        }
    }
    let built = crate::site_deploy::build_and_check(site, &wt, None, job).await;
    // 自带发布脚本的 VPS 站：脚本上传前自己还有检查（excxh 的翻译结构检查），合并前空跑一遍，没过按检查没过处理（交回 AI 修）
    let built = match built {
        Ok(b) if crate::site_deploy::can_preflight(site) && !job.canceled() => match preflight(site, &site_dir, job, cb, &wt, &base_sha, &item.id, item.opp.kind == DEPLOY_FIX).await {
            Err(e) => Err(e),
            Ok(()) => Ok(b),
        },
        other => other,
    };
    let diff = crate::site_git::diff_zero_context(&wt, &base_sha, &head_sha).await?;
    let diff = if crate::managed::docs_are_published(&site.app_dir(&wt), &site.build.out_dir) { diff } else { crate::managed::without_internal_docs(&diff) };
    // 上线时用最新的条目（带上 AI 报告的页面）
    let item = &site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item.id).unwrap_or_else(|| item.clone());
    let hold = held(&site.id);
    match &built {
        Ok(_) => set_env_broken(&site_dir, None),
        // 先分清是谁的问题：改动前的代码在同样环境里也不过 → 站点自己的构建 / 检查坏了（配置不对、环境缺东西、
        // 第三方工具变了），不是 AI 改坏的。不交回 AI 修（白花额度），不算失败；改动留在分支上，站点标成构建有问题，
        // 托管先不派新任务，修好（改站点设置，或下次体检通过）后自动重新检查这条
        // 修主分支上线失败的那条：改动前的主分支本来就过不了，不拿它判是不是站点自己的问题
        Err(e) if !job.canceled() && item.opp.kind == DEPLOY_FIX => {
            job.line(&format!("改动后还是没过：{}", e.lines().next().unwrap_or("")));
            job.step("check", "failed", "主分支上线失败的问题还没修好");
        }
        Err(e) if !job.canceled() => {
            // 发布脚本卡在本机的，空跑时已经拿改动前的代码比过了
            let here = e.starts_with(crate::site_deploy::STUCK_HERE);
            let base_err = if here { Some(e.clone()) } else { base_failure(site, &site_dir, job, cb, &base_sha, &item.id).await };
            if let Some(base_err) = base_err {
                let note = format!("{}{base_err}", site_ops::ENV_BLOCKED);
                job.line(&format!("改动前的代码也过不了（{base_err}）：是站点自己的问题，不是这次改动的，不交给 AI 修；修好站点的构建后会自动接着检查这条"));
                let files = if here { crate::machine_env::stamps(&crate::site_deploy::machine_files(site, &site_dir, &base_err)) } else { Vec::new() };
                if here {
                    ctx.notify_failure(&format!("{} · 上线要你在本机处理一下", site.name), &base_err);
                }
                set_env_broken_on(&site_dir, Some(base_err), files);
                site_ops::update_item(&site_dir, &item.id, now(), |i| {
                    i.status = "failed".into();
                    i.head_sha = head_sha.clone();
                    i.verdict.clear();
                    i.note = note.clone();
                })?;
                ctx.emit_queue(&site.id);
                return Err(note);
            }
            job.line(&format!("改动前的代码能过，是这次改动的问题：{}", e.lines().next().unwrap_or("")));
            job.step("check", "failed", "改动前的代码能过，是这次改动引起的");
        }
        Err(_) => {}
    }
    // 全托管：构建或检查没过，先把报错交回 AI 修一次（多半是改出来的类型错误、测试里写死的旧数字），修完再走一遍；
    // 还是不过才留给你
    if let Err(e) = &built {
        if level >= 5 && !hold && !item.build_fixed && !job.canceled() {
            let first = e.lines().next().unwrap_or("").to_string();
            let tail = job.tail(80).join("\n");
            job.line(&format!("{first}。把报错交回 AI 修一次"));
            site_ops::update_item(&site_dir, &item.id, now(), |i| i.build_fixed = true)?;
            let msg = format!(
                "你刚才在当前分支上为「{title}」做的改动，Pilot 上线前跑构建和检查没有通过：{first}\n\n\
构建和检查最后的输出：\n```\n{tail}\n```\n\n\
请先找到原因，只修让构建和检查通过所需的地方：\n\
- 是这次改动引起的（类型错误、语法错误、测试里写死的旧标题 / 旧数字、链接到不存在的页面），就改这次的改动或同步改对应的测试；\n\
- 不要为了通过删掉或放宽检查、不要跳过测试、不要改依赖、构建和部署配置；\n\
- 如果是本机环境问题（网络、代理、缺命令），和这次改动无关，就不要改文件，在说明里写清楚。\n",
                title = item.opp.title,
            );
            fix_round(ctx, site, job, item, &wt, msg, "构建没过后修复", "ops: fix checks").await?;
            return Box::pin(verify_and_ship(ctx, site, job, item, level, cb, &wt, &base_sha, &branch)).await;
        }
    }
    // 降档记的是改动类型（meta / content…），白名单是 classify 的细分（title / meta_description…）：按对应关系过滤
    let whitelist: Vec<String> = site.ops.whitelist.iter().filter(|w| !site.ops.downgraded.iter().any(|d| kinds_of_change(d).contains(&w.as_str()))).cloned().collect();
    let out_dir = site.app_dir(&wt).join(&site.build.out_dir);
    // 新页面不只靠 AI 在回复里自报：这次构建里有、上次上线的构建里没有的页面也算新页面，不然 AI 漏报一行，
    // 孤立页检查、上线后的 sitemap / 站内链接检查就整个跳过了
    let base_built = if built.is_ok() { base_pages(ctx, site, job, cb, &base_sha, &out_dir).await } else { None };
    // 认新页面、取对照文字这两样，没有改动前的构建时拿上次上线的凑合着比
    let earlier = base_built.clone().or_else(|| crate::syndicate::built_out(&ctx.state(), site).ok().filter(|p| *p != out_dir && p.join("index.html").is_file()));
    let item = &derive_new_pages(ctx, earlier.as_deref(), site, item, &out_dir, built.is_ok(), &diff, job);
    let item = &drop_unbuilt_pages(ctx, site, item, &out_dir, built.is_ok(), job);
    // 上线后拿来确认「新内容已生效」的对照文字：从构建出来的页面里取
    let snippets = if built.is_ok() { built_snippets(earlier.as_deref(), item, &out_dir, &diff) } else { Vec::new() };
    let _ = site_ops::update_item(&site_dir, &item.id, now(), |i| {
        i.snippets = snippets.clone();
        i.snippets_built = true;
    });
    let item = &QueueItem { snippets, snippets_built: true, ..item.clone() };
    let cls = site_ops::classify(&diff, &whitelist, &page_exists_in(&out_dir));
    let change_kind = if cls.kinds.is_empty() { "mixed".to_string() } else { cls.kinds.join(",") };
    let checks_ok = built.is_ok();
    // 全托管的判定比第 4 档白名单宽：页面内容的改动都可以自动上线，但依赖 / 配置 / 代码、推荐与邀请相关的内容、
    // 超大改动永远不自动；新页面按托管设置决定。第 1–4 档仍按白名单。
    let managed = crate::managed::load(&ctx.state().data_dir).rules_for(&site.id);
    // 新加的推荐链接 / 码 / 字段里，改动前的站点本来就有的（换个位置再引用）不算新增
    // 推荐判定看的改动：链到本站自己的完整网址按站内链接算（见 managed::self_links_relative）
    let money_diff = crate::managed::self_links_relative(&diff, &site.domain);
    let mut known = Vec::new();
    if level >= 5 {
        for a in crate::managed::added_money_atoms(&money_diff).into_iter().take(40) {
            let find = [crate::managed::money_grep(&a), vec![base_sha.as_str(), "--"]].concat();
            if crate::site_git::git(&wt, &find, "").await.is_ok_and(|o| o.ok) {
                known.push(a);
            }
        }
        // 这次新起的推荐字段 / 变量名（改动前的代码里从没有过这个名字）：挂不上已有的推荐码，也不用拦
        'names: for (a, names) in crate::managed::bare_money_names(&money_diff).into_iter().take(20) {
            if known.contains(&a) {
                continue;
            }
            for last in &names {
                // 没找到时 git grep 退出码是 1、什么都不输出；出错（退出码 2）会写 stderr，那种照旧拦
                let Ok(o) = crate::site_git::git(&wt, &["grep", "-h", "-i", "-F", "-e", last, &base_sha, "--"], "").await else { continue 'names };
                if !(o.ok || o.stderr.trim().is_empty()) || crate::managed::money_name_in(&o.stdout, last) {
                    continue 'names;
                }
            }
            known.push(a);
        }
    }
    // 删掉的推荐内容在改动后的同一个文件里还有（重复提了两遍、删了一遍）：不算删掉
    let mut kept = Vec::new();
    if level >= 5 {
        for (file, a) in crate::managed::removed_money_atoms(&money_diff).into_iter().take(40) {
            let find = [crate::managed::money_grep(&a), vec!["HEAD", "--", file.as_str()]].concat();
            if crate::site_git::git(&wt, &find, "").await.is_ok_and(|o| o.ok) {
                kept.push((file, a));
            }
        }
    }
    // 构建脚本每次都会重写的数据文件（比如同步手续费）：AI 跑构建时顺手提交进来的，不算它的改动
    let generated = crate::managed::build_outputs(&site.app_dir(&wt));
    let mut rules = managed.rules(&site.ops.content_code);
    rules.known = &known;
    rules.kept = &kept;
    rules.generated = &generated;
    // 构建、检查、部署会跑到的脚本：scripts/ 里别的辅助脚本只改数据时按内容算
    // 部署命令（VPS 的 ./scripts/publish-production.sh publish）跑到的脚本也算
    let commands: Vec<String> = std::iter::once(site.build.build.clone()).chain(site.build.checks.iter().cloned()).chain(std::iter::once(site.deploy.command.clone())).filter(|c| !c.trim().is_empty()).collect();
    let scripts = crate::managed::build_scripts(&site.app_dir(&wt), &commands);
    rules.build_scripts = scripts.as_deref();
    let mut deps = crate::managed::declared_deps(&site.app_dir(&wt));
    // 改动前的代码里本来就 import 过的包（Node 自带的 node:fs 这类不在 package.json 里）
    if let Ok(o) = crate::site_git::git(&wt, &["grep", "-h", "-E", "^[[:space:]]*import[[:space:]]", &base_sha, "--"], "").await {
        deps.extend(crate::managed::imported_packages(&o.stdout));
    }
    rules.deps = &deps;
    // 翻译文字新加了具名占位符（{pair}）：找出代码里用这个键的每一处，查是不是都传了值（见 managed::key_uses）
    let mut key_uses: Vec<(String, String)> = Vec::new();
    for key in crate::managed::locale_placeholder_keys(&diff) {
        let Ok(o) = crate::site_git::git(&wt, &["grep", "-l", "-F", "-e", &key, "--"], "").await else { continue };
        for path in o.stdout.lines().take(50) {
            let Ok(text) = std::fs::read_to_string(wt.join(path)) else { continue };
            key_uses.extend(crate::managed::key_uses(path, &text, &key).into_iter().map(|c| (key.clone(), c)));
        }
    }
    rules.key_uses = &key_uses;
    let mut blocks = if level >= 5 { crate::managed::verdict(&money_diff, &rules) } else { Vec::new() };
    // 只改了线上文档（content_skill）、方案不是「稳妥」：「改的是线上正文」不算拦截原因，文档照别的规则判，
    // 都过了就自动试运行、写入、验收（见下面上线那步）。content_api 照样记在条目上，自动写入没成功时卡片上还有按钮
    let docs_auto = level >= 5 && crate::managed::content_auto(&diff, rules.tier);
    let docs = diff.contains(" b/.pilot/content/");
    if docs_auto {
        blocks.retain(|b| b.kind != "content_api");
    }
    // 两套判定都算：`reasons` 是原来的（「稳妥」档用），`shadow` 是 gate 的（别的档用），见下面 run_gate
    let mut shadow = crate::gate::Split::of(&blocks);
    let ask_kinds: Vec<&str> = blocks.iter().filter(|b| b.weight == crate::managed::Weight::Ask).map(|b| b.kind).collect();
    // 能在卡片上点「这类以后不拦」的拦截类型
    let mut kinds: Vec<String> = blocks.iter().filter(|b| !b.kind.is_empty()).map(|b| b.kind.to_string()).collect();
    let mut reasons: Vec<String> = if level >= 5 { blocks.into_iter().map(|b| b.text).collect() } else { cls.reasons.clone() };
    // 正文在线上数据库、内容技能识别出来了但你还没确认：AI 取不到正文，只能另写脚本（blockvar 的 patch-*.py），
    // 上线也不会改变页面。拦下来时把真正的原因说清楚
    if !reasons.is_empty() && crate::content_skill::load(&site_dir).is_some_and(|c| c.external && !c.confirmed && !c.get.is_empty()) && !diff.contains(" b/.pilot/content/") {
        shadow.ask.push("正文存在线上数据库里，内容技能还没确认".into());
        reasons.push("这个站的正文存在线上数据库里，站点设置里的「内容技能」还没确认，AI 改不到线上正文，这次的改动上线也不会改变页面。先到站点设置 → 内容技能点确认，再让这条重做".to_string());
    }
    // 新加的跳转规则对照构建产物：目标页面要存在、来源不能盖住已有页面。精确地址的旧网址加进验收页面，上线后真的打开一遍
    let redirects = if level >= 5 && built.is_ok() { crate::managed::redirects_added(&diff) } else { Vec::new() };
    if !redirects.is_empty() {
        let files = built_files(&out_dir);
        let problems = crate::managed::redirect_problems(&redirects, &files);
        if problems.is_empty() {
            let olds: Vec<String> = redirects.iter().filter(|r| !r.from.contains(':') && !r.from.contains('*')).map(|r| format!("https://{}{}", site.domain, r.from)).filter(|u| !item.pages.contains(u)).take(10).collect();
            job.line(&format!("新加了 {} 条跳转规则，目标都在构建产物里、没盖住已有页面；上线后打开旧地址验收：{}", redirects.len(), olds.iter().map(|u| path_of(u)).collect::<Vec<_>>().join("、")));
            if !olds.is_empty() {
                site_ops::update_item(&site_dir, &item.id, now(), |i| i.pages.extend(olds.clone()))?;
            }
        } else {
            shadow.ask.extend(problems.iter().cloned());
            reasons.extend(problems.into_iter().map(|p| format!("{p}，留给你确认")));
        }
    }
    // 新页面要有别的页面链到它，不然上线就是孤立页（搜索引擎很难发现）：AI 漏加了就不自动上线
    if built.is_ok() && !item.new_pages.is_empty() {
        let inbound = crate::site_make::inbound_links(&out_dir);
        let count = |p: &str| inbound.iter().find(|(k, _)| crate::site_make::norm_path(k) == crate::site_make::norm_path(p)).map(|(_, n)| *n);
        let lonely: Vec<String> = item.new_pages.iter().map(|u| path_of(u)).filter(|p| count(p) == Some(0)).collect();
        if !lonely.is_empty() && level >= 5 && !hold && !item.links_fixed && !job.canceled() {
            // 全托管：交回 AI 从相关的已有页面补链接，补完再走一遍
            job.line(&format!("新页面 {} 没有站内链接指向它，交回 AI 补链接", lonely.join("、")));
            site_ops::update_item(&site_dir, &item.id, now(), |i| i.links_fixed = true)?;
            let msg = format!(
                "你刚才在当前分支上为「{title}」新写的页面 {pages} 还没有任何站内页面链接到它，上线后会成孤立页，搜索引擎很难发现。\n\
请在 2–4 个主题最相关的已有页面里，在讲到相关内容的地方自然地加上指向它的链接（链接文字写读者会搜的说法），\n\
网站有目录、导航或相关文章列表的话也把它加进去。只加链接，不要改别的内容，不要改依赖、构建和部署配置。\n",
                title = item.opp.title,
                pages = lonely.join("、"),
            );
            fix_round(ctx, site, job, item, &wt, msg, "补站内链接", "ops: link new page").await?;
            return Box::pin(verify_and_ship(ctx, site, job, item, level, cb, &wt, &base_sha, &branch)).await;
        }
        if !lonely.is_empty() && level >= 5 && rules.lets("orphan") {
            job.line(&format!("新页面 {} 还是没有站内链接指向它，方案的拦截等级放行这类，照样上线", lonely.join("、")));
        } else if !lonely.is_empty() {
            shadow.note.push(format!("新页面 {} 没有任何站内链接指向它", lonely.join("、")));
            reasons.push(format!("新页面 {} 没有任何站内链接指向它（会成孤立页）{}，留给你确认", lonely.join("、"), if item.links_fixed { "，AI 补过一次还是没有" } else { "" }));
            kinds.push("orphan".into());
        }
    }
    // 这次新加的站内链接要指得到构建产物里的页面（gategas：链到 /guides/fake-sites/，真实地址是 /safety/fake-sites/）：
    // 打不开的交回 AI 改一次，告诉它产物里同名的页面；还不对留给你确认。只查静态构建（产物里有首页）
    if built.is_ok() && out_dir.join("index.html").is_file() {
        let links = crate::managed::added_links(&diff, &site.domain);
        let dead = if links.is_empty() {
            Vec::new()
        } else {
            let redirects = std::fs::read_to_string(out_dir.join("_redirects")).unwrap_or_default();
            crate::site_make::dead_links(&links, &built_files(&out_dir), &redirects)
        };
        let show = dead.iter().map(|(l, same)| if same.is_empty() { l.clone() } else { format!("{l}（网站里有 {}）", same.join("、")) }).collect::<Vec<_>>().join("、");
        if !dead.is_empty() && level >= 5 && !hold && !item.dead_links_fixed && !job.canceled() {
            job.line(&format!("新加的站内链接在构建出来的网站里打不开：{show}，交回 AI 改链接"));
            site_ops::update_item(&site_dir, &item.id, now(), |i| i.dead_links_fixed = true)?;
            // 每一处都列出来（文件 + 那一行）：同一个网址加在好几处时，只给网址 AI 常常只改掉一处
            let paths: Vec<String> = dead.iter().map(|(l, _)| l.clone()).collect();
            let spots = crate::managed::link_spots(&diff, &site.domain, &paths);
            let at = if spots.is_empty() {
                String::new()
            } else {
                format!("这些链接一共出现在 {} 处，每一处都要改：\n{}\n", spots.len(), spots.iter().map(|(f, l)| format!("- {f}：{l}")).collect::<Vec<_>>().join("\n"))
            };
            let msg = format!(
                "你刚才在当前分支上为「{title}」加的这些站内链接，在构建出来的网站里没有对应的页面，上线后会是 404：{show}。\n\
{at}请把它们改成网站里真实存在的页面地址（括号里是网站里同名的页面，多半就是你想链的那个，确认主题对得上再用）；\n\
网站里确实没有合适的页面（比如还是草稿），就去掉链接、保留文字。改完在整个分支里搜一遍这些网址，确认一处都不剩。\n\
只改这些链接，不要改别的内容，不要改依赖、构建和部署配置。\n",
                title = item.opp.title,
            );
            fix_round(ctx, site, job, item, &wt, msg, "改打不开的站内链接", "ops: fix dead links").await?;
            return Box::pin(verify_and_ship(ctx, site, job, item, level, cb, &wt, &base_sha, &branch)).await;
        }
        if !dead.is_empty() {
            shadow.note.push(format!("新加的站内链接打不开：{show}"));
            reasons.push(format!("新加的站内链接打不开：{show}{}，留给你确认", if item.dead_links_fixed { "，AI 改过一次还是不对" } else { "" }));
        } else if !links.is_empty() {
            job.line(&format!("新加的 {} 个站内链接在构建出来的网站里都打得开", links.len()));
        }
    }
    // 用浏览器看一眼改到的页面排版有没有坏（见 layout_check）：线上没有的新问题交回 AI 改一次，还有就留给你确认；没法看就跳过
    if built.is_ok() && !job.canceled() {
        match crate::layout_check::run(&ctx.state().data_dir, site, &wt, &out_dir, &item.pages, &item.new_pages, job).await {
            Err(e) => job.line(&format!("看排版：没法看（{e}），跳过")),
            Ok(r) if r.problems.is_empty() => {
                if r.pages > 0 {
                    job.line(&format!("看排版：{} 个页面在桌面和手机宽度下都没有新问题", r.pages));
                }
            }
            Ok(r) if level >= 5 && !hold && !item.layout_fixed && !job.canceled() => {
                job.line(&format!("排版有问题，交回 AI 改：{}", r.problems.join("；")));
                site_ops::update_item(&site_dir, &item.id, now(), |i| i.layout_fixed = true)?;
                fix_round(ctx, site, job, item, &wt, crate::layout_check::fix_message(&item.opp.title, &r.problems), "改排版", "ops: fix layout").await?;
                return Box::pin(verify_and_ship(ctx, site, job, item, level, cb, &wt, &base_sha, &branch)).await;
            }
            Ok(r) => {
                shadow.ask.push(format!("排版有问题：{}", r.problems.join("；")));
                reasons.push(format!("排版有问题：{}{}，留给你确认", r.problems.iter().take(3).cloned().collect::<Vec<_>>().join("；"), if item.layout_fixed { "，AI 改过一次还是不对" } else { "" }));
            }
        }
    }
    // 标题、主题改得太勤或动了排名靠前的页面（见 page_guard）：按结果比，不看任务怎么写的
    if built.is_ok() && !job.canceled() {
        let changes = core_changes(site, item, base_built.as_deref(), &out_dir, &diff).await;
        let queue = site_ops::load_queue(&site_dir);
        // 改之前线上的样子，上线 1 小时后再对一次（见 page_guard::heads_changed）
        let heads = crate::page_guard::live_heads(&site.domain, &focus_pages(queue.iter().find(|i| i.id == item.id).unwrap_or(item))).await;
        let guards = crate::page_guard::load(&ctx.state().data_dir, &site_dir, &site.domain, &queue, now());
        // 「你自己点的」、改过几次都以队列里的为准
        let current = queue.iter().find(|i| i.id == item.id).unwrap_or(item);
        let pages = crate::page_guard::titled_pages(current, &changes, &guards);
        let _ = site_ops::update_item(&site_dir, &item.id, now(), |i| {
            i.core_pages = pages.clone();
            i.core_was = changes.iter().filter(|c| !c.was.is_empty()).take(500).map(|c| (c.page.clone(), c.was.clone())).collect();
            i.core_live = heads.clone();
            i.core_checked = true;
        });
        let hits = crate::page_guard::hits(current, &changes, &guards, &crate::page_guard::Edits::of(&diff));
        let undo = hits.undo();
        let auto = level >= 5 && !hold;
        if !undo.is_empty() && auto && current.core_fixes < 2 && !job.canceled() {
            job.line(&format!("动到了先不该动的标题或主题，交回 AI 改回去：{}", undo.iter().take(3).cloned().collect::<Vec<_>>().join("；")));
            site_ops::update_item(&site_dir, &item.id, now(), |i| i.core_fixes += 1)?;
            fix_round(ctx, site, job, item, &wt, crate::page_guard::undo_message(&item.opp.title, &undo), "把标题改回去", "ops: keep titles").await?;
            return Box::pin(verify_and_ship(ctx, site, job, item, level, cb, &wt, &base_sha, &branch)).await;
        }
        for (list, why) in [(&hits.top, "动到了正在带来流量的页面的标题或主题"), (&hits.rest, "动到了刚改过标题的页面")] {
            if list.is_empty() {
                continue;
            }
            let tried = if current.core_fixes > 0 { format!("，AI 改过 {} 次还有", current.core_fixes) } else { String::new() };
            let more = if list.len() > 3 { format!(" 等 {} 页", list.len()) } else { String::new() };
            let text = format!("{why}：{}{more}{tried}", list.iter().take(3).cloned().collect::<Vec<_>>().join("；"));
            if auto && std::ptr::eq(list, &hits.rest) {
                // 影响小，不为它停下来等人
                job.line(&format!("{text}，照常上线"));
                continue;
            }
            shadow.ask.push(text.clone());
            reasons.push(format!("{text}，留给你确认"));
        }
    }
    // 没核实的内容（AI 自己报的）、没联网却写成当天核对过：先交回 AI 改，最多两次（第二次要求每条都有着落），还有就写在卡片上留给你确认
    if built.is_ok() {
        let claims = offline_day(item).map(|day| crate::managed::claimed_checks(&diff, &day)).unwrap_or_default();
        let show = claims.iter().take(6).cloned().collect::<Vec<_>>().join("、");
        // 旧记录只有 facts_fixed，没有次数
        let facts_rounds = item.facts_rounds.max(u32::from(item.facts_fixed));
        if (!claims.is_empty() || !item.unverified.is_empty()) && level >= 5 && !hold && facts_rounds < FACTS_ROUNDS && !job.canceled() {
            job.line(&format!("有没核实的内容，交回 AI 改（第 {} 次）：{}", facts_rounds + 1, [show.as_str(), item.unverified.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join("；")));
            site_ops::update_item(&site_dir, &item.id, now(), |i| {
                i.facts_fixed = true;
                i.facts_rounds = facts_rounds + 1;
            })?;
            let sources = crate::fact_sources::read(&wt);
            if !sources.is_empty() {
                job.line("把前面查到的网页资料一起交给 AI，查过的不用再查");
            }
            let msg = facts_message(&item.opp.title, &claims, &item.unverified, &sources, facts_rounds > 0);
            let before = crate::site_git::head_sha(&wt).await;
            match fix_round(ctx, site, job, item, &wt, msg, "改没核实的内容", "ops: drop unverified claims").await {
                Ok(()) => return Box::pin(verify_and_ship(ctx, site, job, item, level, cb, &wt, &base_sha, &branch)).await,
                // 第二次没跑成（本周用量到了、模型中断）、一个字也没改：改动本身是好的，照原来的留给你核对，不算失败。
                // 模型额度用完的照旧往外报，恢复后自动接着做
                Err(e) if facts_rounds > 0 && !job.canceled() && !e.starts_with(STOPPED) && !e.starts_with(site_ops::AI_LIMIT) && !e.starts_with(site_ops::AI_WINDOW_FULL)
                    && unchanged_worktree(&wt, &before).await =>
                {
                    job.line(&format!("第 {} 次没改成（{e}），改动保持原样，留给你核对", facts_rounds + 1));
                }
                Err(e) => return Err(e),
            }
        }
        let tried = if facts_rounds > 0 { format!("，AI 改过 {facts_rounds} 次还有") } else { String::new() };
        if !claims.is_empty() {
            shadow.ask.push(format!("没联网却写成当天核对过（{show}）"));
            reasons.push(format!("这次没联网，页面却写成当天核对过（{show}）{tried}，留给你确认"));
        }
        if !item.unverified.is_empty() {
            shadow.ask.push(format!("AI 说没核实：{}", item.unverified));
            reasons.push(format!("AI 说这些内容没核实：{}{tried}，留给你核对", item.unverified.trim_end_matches(['。', '；'])));
        }
    }
    // 方案不允许的动作、站点被标记危险：两套判定都等人
    if !managed.allows(&item.opp.change) {
        shadow.ask.push(format!("方案不允许「{}」这类改动", crate::managed::action_label(&item.opp.change)));
    }
    if !managed.allows("new_content") && !crate::managed::new_page_files(&diff).is_empty() {
        shadow.ask.push("方案不允许写新页面".into());
    }
    if !crate::safety::load(&site_dir).summary().is_empty() {
        shadow.ask.push("站点被标记为危险网站".into());
    }
    let mut verdict = if let Err(e) = &built {
        format!("检查没通过：{}", e.lines().next().unwrap_or(""))
    } else if reasons.is_empty() {
        "auto".to_string()
    } else {
        reasons.join("；")
    };
    if level >= 5 && verdict == "auto" && !managed.allows(&item.opp.change) {
        verdict = format!("托管方案「{}」不允许「{}」这类改动，留给你确认", managed.name, crate::managed::action_label(&item.opp.change));
    }
    // 任务标签说是改内容，diff 里却新建了页面：按实际改动核对方案允许的动作
    if level >= 5 && verdict == "auto" && !managed.allows("new_content") {
        let fresh = crate::managed::new_page_files(&diff);
        if !fresh.is_empty() {
            verdict = format!("托管方案「{}」不允许写新页面，这次却新建了 {}，留给你确认", managed.name, fresh.join("、"));
        }
    }
    // 第 4 档的白名单不管线上文档：改了文档的留给你在卡片上试运行、写入
    if verdict == "auto" && docs && !docs_auto {
        verdict = "改的是线上数据库里的正文，要你在卡片上「试运行」通过后「写入线上」".into();
    }
    // 站点被标记为危险网站（Google 安全浏览、Cloudflare、Quad9）：先查清原因，期间自动上线暂停
    let unsafe_by = crate::safety::load(&site_dir).summary();
    if verdict == "auto" && !unsafe_by.is_empty() {
        verdict = format!("站点现在被 {unsafe_by} 标记为危险网站，自动上线先暂停，留给你确认（标记解除后恢复）");
    }
    // 由 gate 说了算：只有难挽回的等人，别的记一笔；原来那套的结果一起存下来对照
    let mut record: Option<crate::gate::Record> = None;
    let decides = level >= 5 && crate::gate::decides(&ctx.state().data_dir, rules.tier);
    if checks_ok && level >= 5 && !job.canceled() {
        let started = std::time::Instant::now();
        let g = run_gate(ctx, site, job, &cb.main, shadow, &money_diff, &wt, &base_sha, &head_sha, base_built.clone(), &out_dir, &rules).await;
        let old = verdict.clone();
        if decides {
            verdict = crate::gate::verdict(&g.ask);
            kinds.retain(|k| ask_kinds.contains(&k.as_str()));
            if g.ask.iter().any(|a| a.contains("推荐内容") || a.contains("推荐链接")) {
                kinds.push("money".into());
            }
            if !g.note.is_empty() {
                job.line(&format!("记一笔，不为它停下来：{}", g.note.join("；")));
            }
        }
        record = Some(crate::gate::Record { ts: now(), item: item.id.clone(), title: item.opp.title.clone(), base: base_sha.clone(), head: head_sha.clone(), old, ask: g.ask, note: g.note, mode: g.mode, why_source: g.why_source, ms: started.elapsed().as_millis() as u64, live: if decides { "new" } else { "old" }.into() });
    }
    // 判断模型（Jev）内容质检（托管方案里的规则）：规则都过了、马上要自动上线时，再看一眼新页面 / 大改的页面内容本身。
    // 方案没开、没接 TypeSafe 或调用失败都不影响原来的判定（只会加严，不会放宽）。流程上单独一步，跳过也写明为什么。
    // 「执行但不上线」也照常质检，只记分数给你审核时参考，不交回 AI 重写。
    let mut rewrite: Option<(String, Vec<String>)> = None;
    if !checks_ok {
        job.step("quality", "skipped", "检查没通过，不用质检");
    } else if level < 5 {
        job.step("quality", "skipped", "不是全自动托管，改好留给你看");
    } else if !managed.jev_gate {
        job.step("quality", "skipped", "托管方案没开上线前内容质检");
    } else if verdict != "auto" {
        job.step("quality", "skipped", "已经有别的原因要留给你确认");
    } else if let Some(jev) = crate::typesafe::client() {
        // 构建脚本生成的文件不是 AI 写的正文：czneo 的字体清单 serif-fonts.json 里有一长串标题用字，
        // 原来被当成「写在 JSON 里的正文」交给 Jev，判成空话多、和定位无关，还交回 AI 重写了一次
        // 正文写在代码文件里的站点（Go 模板 + 内容 .go、语言包 JSON）：代码文件里新写的正文也要判
        let (files, code) = crate::managed::quality_inputs(&diff, &generated);
        let mut pages = crate::jev_checks::plan_pages(&files, &code, &crate::managed::shell_pages(&diff));
        // 代码文件按这次是不是新建的来记：改已有的共用代码（seo.go 这类）不拿目标搜索词问（见 target_candidates）
        let created = crate::managed::new_files(&diff);
        for p in pages.iter_mut().filter(|p| p.synthetic) {
            p.new_file = created.contains(&p.file);
        }
        let changed = crate::managed::changed_page_files(&diff);
        let names = crate::jev_checks::target_candidates(&pages, &changed);
        if pages.is_empty() {
            job.step("quality", "skipped", "只改了标题、描述、数据或代码，没有成段的页面正文");
        } else {
            job.step("quality", "running", &format!("判断模型（Jev）看 {} 个页面", pages.len()));
            if !code.is_empty() {
                let from = code.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>().join("、");
                if pages.iter().any(|p| !p.extra.is_empty() && !p.synthetic) {
                    job.line(&format!("页面正文写在 {from} 里，并进模板页一起判"));
                } else {
                    job.line(&format!("页面正文写在 {from} 里，按文件各算一页判"));
                }
            }
            // 「有没有回答目标搜索问题」只问任务针对的那一页；一次改几页时别的页面答不上是正常的
            if names.is_empty() {
                job.line("改的都是很多页面共用的代码（不是哪一页的正文），目标搜索词这次不判，只查信息量、相关度、来源和遗留说明文字");
            } else if names.len() > 1 {
                match crate::jev_checks::target_page(&item.opp.page, &names) {
                    Some(t) if !pages.iter().any(|p| p.file == t) => job.line(&format!("任务针对的 {t} 这次只改了一点（新写的正文太少，不判），目标搜索词这次不判，其它页面查信息量、相关度、来源和遗留说明文字")),
                    Some(t) => job.line(&format!("改了 {} 个页面，目标搜索词只用来判 {t}，其它页面查信息量、相关度、来源和遗留说明文字", names.len())),
                    None => job.line(&format!("改了 {} 个页面，没有一页和任务网址 {} 对得上，目标搜索词这次不判，只查信息量、相关度、来源和遗留说明文字", names.len(), item.opp.page)),
                }
            }
            job.line("判断模型（Jev）内容质检…");
            let positioning = crate::site_stage::load_positioning(&site_dir).text;
            let target = if item.opp.target.trim().is_empty() { item.opp.queries.first().map(|q| q.key.clone()).unwrap_or_default() } else { item.opp.target.clone() };
            // 已有页面改动前的样子：质检只拦这次改出来或变差的问题，老页面原来就有的毛病不算在这次头上
            let mut before = std::collections::HashMap::new();
            for (f, new_file) in &files {
                if !new_file {
                    if let Ok(old) = crate::site_git::git_ok(&wt, &["show", &format!("{base_sha}:{f}")], "").await {
                        before.insert(f.clone(), old);
                    }
                }
            }
            // 差异里的路径是相对仓库根目录的（站点在子目录里时不能拼在 app_dir 后面）
            match crate::jev_checks::check_pages(&jev, site, &positioning, &item.opp.page, &target, &wt, &pages, &changed, &before).await {
                Ok(quality) => {
                    let why = crate::jev_checks::gate_verdict(&quality);
                    for q in quality.iter().filter(|q| q.answer_slotted && !q.templated) {
                        job.line(&format!("{} 对目标搜索问题的答案是生成页面时才填的数据（〔…〕），判断模型看不到具体数值：「回答问题」只记分不拦", q.page));
                    }
                    for q in quality.iter().filter(|q| q.templated) {
                        job.line(&format!("{} 的正文大半是生成页面时才填的数据（〔…〕），判断模型看不到具体数值：「回答问题」「信息量」只记分不拦，相关度、来源、遗留说明照查", q.page));
                    }
                    let _ = site_ops::update_item(&site_dir, &item.id, now(), |i| i.quality = quality.clone());
                    let inherited: Vec<String> = quality.iter().flat_map(|q| q.inherited.iter().map(move |r| format!("{}：{r}", q.page))).collect();
                    if why.is_empty() {
                        let note = if inherited.is_empty() { String::new() } else { format!("（改动前就有、这次没变差的不算：{}）", inherited.join("；")) };
                        job.step("quality", "ok", &format!("{} 个页面都通过{note}", quality.len()));
                        job.line(&format!("内容质检通过{note}"));
                    } else if hold {
                        job.step("quality", "failed", &format!("没过：{why}（这次不上线，只记分数）"));
                        job.line(&format!("内容质检没过：{why}。这次是「执行但不上线」，不交回重写，分数记在条目上"));
                    } else if managed.jev_rewrite && !item.jev_rewritten {
                        // 先不留给你：把原因交回 AI 重写一次，再走一遍检查和质检
                        job.step("quality", "failed", &format!("没过：{why}，交回 AI 重写一次"));
                        // 没过的页面；模板页并进了代码文件的正文时，正文所在的代码文件也要改
                        let mut fix: Vec<String> = quality.iter().filter(|q| !q.reasons.is_empty()).map(|q| q.page.clone()).collect();
                        if pages.iter().any(|p| !p.synthetic && !p.extra.is_empty() && fix.contains(&p.file)) {
                            let more: Vec<String> = code.iter().map(|(f, _)| f.clone()).filter(|f| !fix.contains(f)).collect();
                            fix.extend(more);
                        }
                        rewrite = Some((why, fix));
                    } else if rules.lets("jev") || (decides && managed.jev_rewrite) {
                        // 质检分数只是参考：AI 按原因重写过一次还没过的，记下分数照常上线。方案选了「直接留给你」的照旧等人
                        job.step("quality", "failed", &format!("没过：{why}（照样上线，分数记在条目上）"));
                        job.line(&format!("内容质检没过：{why}。只记一笔，照样上线"));
                        if let Some(r) = record.as_mut() {
                            r.note.push(format!("内容质检没过：{why}"));
                            if r.old == "auto" && !rules.lets("jev") {
                                r.old = format!("内容质检没过：{why}");
                            }
                        }
                    } else {
                        job.step("quality", "failed", &format!("没过：{why}"));
                        verdict = format!("内容质检没过（判断模型 Jev）{}：{why}，留给你确认", if item.jev_rewritten { "，AI 按原因重写过一次还是没过" } else { "" });
                        if let Some(r) = record.as_mut() {
                            r.old = verdict.clone();
                            if decides { &mut r.ask } else { &mut r.note }.push(format!("内容质检没过：{why}"));
                        }
                        kinds.push("jev".into());
                    }
                }
                Err(e) => {
                    job.step("quality", "skipped", &format!("没做成（{e}），按原来的规则判定"));
                    job.line(&format!("内容质检没做成（{e}），按原来的规则判定"));
                }
            }
        }
    } else {
        job.step("quality", "skipped", "没接判断模型（设置 → 判断模型）");
    }
    if let Some((why, files)) = rewrite {
        job.line(&format!("内容质检没过：{why}。交回 AI 按原因重写一次"));
        site_ops::update_item(&site_dir, &item.id, now(), |i| i.jev_rewritten = true)?;
        let msg = format!(
            "你刚才在当前分支上为「{title}」做的改动，Pilot 上线前用判断模型做内容质检没有通过：\n{why}\n\n\
请只针对这些问题修改这些文件：{files}\n\
- 把目标搜索问题正面讲清楚，补具体的步骤、数字、例子，删掉空泛的套话；\n\
- 数字和测试结果要写清来源（或删掉拿不准的），不要编；\n\
- 删掉正文里写给编辑或 AI 的说明文字；\n\
- 不要扩大改动范围，不要改网址、依赖、构建和部署配置。\n{sources}",
            title = item.opp.title,
            files = files.join("、"),
            // 这一轮也是新会话：不给它前面查到的资料，会把有来源的数字当成拿不准的删掉
            sources = crate::fact_sources::note(&crate::fact_sources::read(&wt)),
        );
        fix_round(ctx, site, job, item, &wt, msg, "质检没过后重写", &format!("ops: revise {} after quality check", path_of(&item.opp.page))).await?;
        // 再走一遍：构建、检查、规则、质检（这次 jev_rewritten 已经记上，不会再重写）
        return Box::pin(verify_and_ship(ctx, site, job, item, level, cb, &wt, &base_sha, &branch)).await;
    }
    let gate_notes: Vec<String> = record.as_ref().filter(|_| decides).map(|r| r.note.clone()).unwrap_or_default();
    if let Some(r) = &record {
        crate::gate::save(&site_dir, r);
    }
    // 推送 + 开 PR（GitHub）；本地来源留在本地分支。检查没通过的不推送。
    let mut pr = crate::site_github::Pr::default();
    if checks_ok && site.source == "github" {
        crate::site_git::git_ok(&wt, &["push", "--force", "-u", "origin", &branch], &cb.token).await?;
        let body = format!(
            "由 Cligc Pilot 运营任务生成。\n\n- 页面：{}\n- 改动类型：{}\n- 依据：Search Console 数据（明细只保存在 Pilot 本地）\n- Pilot 已在此分支上通过构建{}。\n",
            path_of(&item.opp.page),
            crate::site_ops::kind_label(&item.opp.change),
            if site.build.checks.is_empty() { String::new() } else { "与检查".into() }
        );
        pr = crate::site_github::create_pr(&cb.token, &site.repo, &branch, &site.default_branch, &format!("ops: improve {}", path_of(&item.opp.page)), &body).await?;
    }
    let status = if checks_ok { "proposed" } else { "failed" };
    // 「执行但不上线」里本来可以自动上线的：写清楚是你选的不上线，不是规则拦的
    if hold && verdict == "auto" {
        verdict = "按方案规则可以自动上线；这次选了「执行但不上线」，等你确认".into();
    }
    kinds.sort();
    kinds.dedup();
    if verdict == "auto" || !checks_ok || hold {
        kinds.clear();
    }
    if docs && !kinds.iter().any(|k| k == "content_api") {
        kinds.push("content_api".into());
    }
    site_ops::update_item(&site_dir, &item.id, now(), |i| {
        i.status = status.into();
        i.head_sha = head_sha.clone();
        i.change_kind = change_kind.clone();
        i.verdict = verdict.clone();
        i.block_kinds = kinds.clone();
        i.pr_number = pr.number;
        i.pr_url = pr.url.clone();
        i.note = if checks_ok { String::new() } else { "构建或检查没通过，改动留在分支上，可以在会话里让 AI 继续修。".into() };
        i.rules_v = crate::managed::RULES_V;
        i.gate_notes = gate_notes.clone();
    })?;
    ctx.emit_queue(&site.id);
    if !checks_ok {
        if level >= 5 {
            log_item(ctx, site, "failed", item, &verdict);
        }
        return Err(verdict);
    }
    if level >= 5 && verdict != "auto" {
        log_item(ctx, site, "proposed", item, &verdict);
    }
    if !(level >= 4 && verdict == "auto") || hold {
        if !by_hand(&site.id) {
            crate::push::proposal(&ctx.app, site, &item.id);
        }
        let why = if hold && verdict == "auto" {
            "检查都通过（按方案规则本来可以自动上线）；这次选了「执行但不上线」，留给你确认".to_string()
        } else if verdict == "auto" {
            "检查通过，按方案留给你确认后上线".to_string()
        } else {
            format!("检查通过，留给你确认：{verdict}")
        };
        job.step("ship", "skipped", &why);
        job.line(&why);
    }
    // 第 4 档：白名单内自动合并上线；第 5 档：判定通过即自动上线，上线 1 小时后再检查一次页面。
    if level >= 4 && verdict == "auto" && !hold {
        job.step("ship", "running", if docs { "全托管，自动写入线上正文" } else if level >= 5 { "全托管，自动合并上线" } else { "白名单内改动，自动合并上线" });
        // 线上文档：用内容技能试运行、写入、验收（验收没过把原文写回去）；别的照常合并上线
        let shipped = if docs { content_apply(ctx, site, job, &item.id).await } else { accept(ctx, site, job, &item.id, true).await };
        match shipped {
            Ok(m) => {
                // 真的上线了才记「已上线」、排 1 小时后的复查：没配部署的站点只是合并；验收失败后 AI 重做成功的，里面那一层已经记过
                let fresh = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item.id);
                // 写入线上正文的那一步自己记了「已上线」
                if level >= 5 && !docs && fresh.as_ref().is_some_and(|i| i.status == "deployed" && i.retries == 0) {
                    site_ops::update_item(&site_dir, &item.id, now(), |i| i.watch_due = now() + 3600)?;
                    log_item(ctx, site, "shipped", item, &m);
                }
                return Ok(m);
            }
            Err(e) => {
                // 线上验收没通过的已经回滚并写好状态了；已经合并的留在「已合并」，可以「重新上线」
                verdict = format!("自动上线失败：{e}");
                site_ops::update_item(&site_dir, &item.id, now(), |i| {
                    if i.status == "proposed" || i.status == "working" {
                        i.status = "proposed".into();
                        i.verdict = verdict.clone();
                    }
                })?;
                return Err(verdict);
            }
        }
    }
    Ok(if site.source == "github" { format!("「{}」已开 PR #{}", item.opp.title, pr.number) } else { format!("「{}」改好在本地分支 {branch}", item.opp.title) })
}

// ---------------------------------------------------------------------------
// 确认 / 驳回 / 回滚
// ---------------------------------------------------------------------------

/// 上线时页面近 28 天的表现快照（效果复盘的「之前」）。
/// 目标查询词在这个页面上的近 28 天表现（Search Console 查询词 × 页面）。
fn query_snapshot(site_dir: &Path, query: &str, page: &str) -> Option<crate::site_data::Row> {
    if query.trim().is_empty() || page.is_empty() {
        return None;
    }
    let rows: Vec<crate::site_data::Row> = crate::site_data::read_json(&crate::site_data::cache_dir(site_dir), "gsc_query_page.json");
    rows.into_iter().find(|r| r.key.eq_ignore_ascii_case(query.trim()) && r.key2 == page)
}

/// 全站近 28 天的点击和展现（复盘时用来扣掉整体变化）。
fn site_snapshot(site_dir: &Path) -> crate::site_data::Row {
    let s = crate::site_data::summary(site_dir);
    crate::site_data::Row { key: "site".into(), clicks: s.gsc_clicks, impressions: s.gsc_impressions, position: s.gsc_position, ..Default::default() }
}

fn page_snapshot(site_dir: &Path, page: &str) -> Option<crate::site_data::Row> {
    let rows: Vec<crate::site_data::Row> = crate::site_data::read_json(&crate::site_data::cache_dir(site_dir), "gsc_pages.json");
    rows.into_iter().find(|r| r.key == page)
}

/// 合并后让改动上线：直接上传模式由 Pilot 构建上传；Pages 绑定 GitHub 时等 Cloudflare 构建完成。
/// 上线的结果：地址、线上验收的结果、要核对的问题。
#[derive(Default, Clone)]
struct Shipped {
    url: String,
    checks: Vec<crate::site_verify::Check>,
    attention: Vec<String>,
}

/// 一条改动上线后要验收什么。回滚时只看首页和原来就有的页面（新页面回滚后本来就不该在了）。
fn spec_for(site: &Site, item: &QueueItem, rollback: bool) -> crate::site_verify::Spec {
    let mut spec = crate::site_verify::Spec { domain: site.domain.clone(), ..Default::default() };
    for o in std::iter::once(&item.opp).chain(&item.also) {
        let page = o.page.trim();
        if page.starts_with("https://") && !item.new_pages.iter().any(|n| n == page) && !spec.pages.iter().any(|p| p == page) {
            spec.pages.push(page.to_string());
            spec.primary.push(page.to_string());
        }
    }
    if !rollback {
        for p in &item.pages {
            if !spec.pages.contains(p) {
                spec.pages.push(p.clone());
            }
        }
        spec.new_pages = item.new_pages.clone();
        spec.reviewed = reviewed_marks(item);
        // 早先从源码差异里猜出来的对照文字不可靠，不拿来验收
        if item.snippets_built {
            spec.snippets = item.snippets.clone();
        }
    }
    spec
}

/// 上线前已经看过、认为没问题的「内部痕迹」（coinufo 的「账户是否有待补充验证」）：上线后的验收不再拿同一处问一遍。
/// 判断模型读过这次的每一页、都说没混进内部说明，上线判定才放行的；或者停下来问过你、你确认上线的
fn reviewed_marks(item: &QueueItem) -> Vec<String> {
    let clean = !item.quality.is_empty() && item.quality.iter().all(|q| q.reads_clean());
    let notes = item.gate_notes.iter().filter(|_| clean).map(String::as_str);
    notes.chain(std::iter::once(item.verdict.as_str())).flat_map(crate::managed::leak_marks_in).collect()
}

/// 合并后让改动上线并做线上验收：直接上传模式由 Pilot 构建上传；Pages 绑定 GitHub 时等 Cloudflare 构建完成。
/// 验收严重失败返回以 `site_verify::HARD_PREFIX` 开头的错误。
/// 上线前页面原有问题的记录（路径 → （记下的时间，问题））：上线时验收和之后的复查都拿它对比，只报新出现的。
fn before_path(site_dir: &Path) -> PathBuf {
    site_dir.join("verify_before.json")
}

fn load_before(site_dir: &Path) -> HashMap<String, Vec<String>> {
    let raw: HashMap<String, (u64, Vec<String>)> = std::fs::read(before_path(site_dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    raw.into_iter().map(|(k, (_, v))| (k, v)).collect()
}

/// 这次拍到的页面覆盖旧的记录；超过 30 天的清掉（复查最晚 24 小时，复盘不看这个）
fn save_before(site_dir: &Path, snap: &HashMap<String, Vec<String>>, pages: &[String]) {
    let mut raw: HashMap<String, (u64, Vec<String>)> = std::fs::read(before_path(site_dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let t = now();
    raw.retain(|_, (at, _)| *at + 30 * DAY > t);
    for p in pages {
        match snap.get(p) {
            Some(v) => raw.insert(p.clone(), (t, v.clone())),
            None => raw.remove(p),
        };
    }
    if let Ok(b) = serde_json::to_vec(&raw) {
        let _ = std::fs::write(before_path(site_dir), b);
    }
}

/// 推送后等多久 Cloudflare 还没有这次提交的构建，就主动让它构建（平时几十秒内就会出现）。
const PAGES_NUDGE_AFTER: u64 = 3 * 60;

/// 这次提交在生产环境的构建记录。
fn commit_deployment<'a>(list: &'a [crate::cf::PagesDeployment], commit: &str) -> Option<&'a crate::cf::PagesDeployment> {
    list.iter().find(|d| d.environment == "production" && !commit.is_empty() && d.commit.starts_with(&commit[..7.min(commit.len())]))
}

/// 线上现在跑的那次构建（列表从新到旧，最新一次成功的生产构建）。
fn latest_live(list: &[crate::cf::PagesDeployment]) -> Option<&crate::cf::PagesDeployment> {
    list.iter().find(|d| d.environment == "production" && d.status == "success" && d.stage == "deploy" && !d.commit.is_empty())
}

async fn ship(ctx: &Ctx, site: &Site, job: &Job, spec: crate::site_verify::Spec, commit: &str, trigger: &str) -> Result<Shipped, String> {
    let r = ship_inner(ctx, site, job, spec, commit, trigger).await;
    if let Err(e) = &r {
        if let Some(why) = e.strip_prefix(crate::site_verify::DOMAIN_TAKEN) {
            pause_for_domain(ctx, site, why);
        }
    }
    r
}

/// 域名被别的东西占着：托管停下等人处理（再改也验不了、上不了线）。已合并的改动已经在项目里，域名处理好就是线上的。
fn pause_for_domain(ctx: &Ctx, site: &Site, why: &str) {
    if group_rules(ctx, site).is_some_and(|g| g.active_for(&site.id)) {
        pause_site(ctx, site, &format!("{}{why}", crate::site_verify::DOMAIN_TAKEN));
        ctx.notify(&format!("{} · 域名没指向这个站点，已暂停托管", site.name), why);
    }
}

async fn ship_inner(ctx: &Ctx, site: &Site, job: &Job, spec: crate::site_verify::Spec, commit: &str, trigger: &str) -> Result<Shipped, String> {
    // 上线前先把要验收的已有页面查一遍：本来就有的问题（旧文 noindex、sitemap 没有标题…）不算这次改动的
    let mut spec = spec;
    if trigger != "rollback" {
        let (snap, sigs) = crate::site_verify::snapshot(&spec).await;
        let pages: Vec<String> = spec.primary.iter().chain(&spec.pages).map(|u| path_of(u)).collect();
        save_before(&ctx.site_dir(&site.id), &snap, &pages);
        spec.before = snap;
        spec.before_sig = sigs;
        spec.only_new = true;
    }
    let st = ctx.state();
    let site_dir = ctx.site_dir(&site.id);
    match site.deploy.mode.as_str() {
        "direct" | "workers" | "vps" => {
            let rec = crate::site_deploy::deploy_with(site, &st.conns, &site_dir, job, trigger, Some(spec), Some(commit)).await?;
            // 上线的这份产物重新做一次页面体检：修好的结构化数据 / 图片问题立刻从报告里消失，排着的同类任务动手前就知道不用改了
            if let Ok(out) = crate::syndicate::built_out(&st, site) {
                if crate::page_audit::refresh(site, &site_dir, out).await > 0 {
                    ctx.emit_queue(&site.id);
                }
            }
            Ok(Shipped { url: rec.url, checks: rec.checks, attention: rec.attention })
        }
        "pages_git" => {
            // 本地文件夹：Cloudflare 从 GitHub 拉代码构建，先把这次的提交推到 GitHub 的生产分支
            if site.source != "github" && !commit.is_empty() {
                let main = crate::site_git::code_dir(site, None)?;
                let branch = if site.deploy.branch.is_empty() { site.default_branch.clone() } else { site.deploy.branch.clone() };
                job.step("upload", "running", &format!("推送到 GitHub 的 {branch}"));
                match crate::site_git::ensure_pushed(&main, commit, &branch, &crate::site_git::PUSH_WAITS, || job.canceled(), |l| job.line(l)).await {
                    Ok(true) => {}
                    Ok(false) => job.line("GitHub 上已经有这次的代码，不用再推"),
                    Err(e) => {
                        job.step("upload", "failed", "");
                        return Err(e);
                    }
                }
            }
            job.step("upload", "running", "等待 Cloudflare 构建");
            let cf = st.conns.get(&site.deploy.cf_conn_id)?;
            let token = crate::keychain::get_key(&cf.id)?;
            let started = now();
            let deadline = started + 15 * 60;
            let (mut nudged, mut nudge_err, mut looked) = (false, String::new(), std::collections::HashSet::new());
            loop {
                if job.canceled() {
                    return Err("已取消".into());
                }
                if let Ok(list) = crate::cf::list_deployments(&token, &cf.account_id, &site.deploy.project).await {
                    if let Some(d) = commit_deployment(&list, commit) {
                        match d.status.as_str() {
                            "success" if d.stage == "deploy" => {
                                job.step("upload", "ok", &d.url);
                                break;
                            }
                            "failure" => {
                                job.step("upload", "failed", "");
                                return Err(format!("Cloudflare 构建失败（{}）", d.stage));
                            }
                            _ => {}
                        }
                    } else if !commit.is_empty() {
                        // 线上已经是更新的提交，这次的改动就在里面（比如之后又合并了一条）：不用再等它自己的构建
                        if let Some(d) = latest_live(&list).filter(|d| looked.insert(d.commit.clone())) {
                            if let Ok(main) = crate::site_git::code_dir(site, None) {
                                let _ = crate::site_git::git(&main, &["fetch", "-q", "origin"], "").await;
                                if crate::site_git::git(&main, &["merge-base", "--is-ancestor", commit, &d.commit], "").await.is_ok_and(|o| o.ok) {
                                    job.step("upload", "ok", &d.url);
                                    break;
                                }
                            }
                        }
                        // 推送的通知偶尔到不了 Cloudflare，再等也不会开始构建（重新上线时提交没变，推送也不会再通知一次）：主动让它构建
                        if !nudged && now().saturating_sub(started) >= PAGES_NUDGE_AFTER {
                            nudged = true;
                            job.line("Cloudflare 一直没开始构建这次的提交，主动让它构建一次");
                            if let Err(e) = crate::cf::start_deployment(&token, &cf.account_id, &site.deploy.project).await {
                                job.line(&format!("没能让 Cloudflare 开始构建：{e}"));
                                nudge_err = e;
                            }
                        }
                    }
                }
                if now() > deadline {
                    return Err(if nudge_err.is_empty() {
                        "15 分钟内没有等到 Cloudflare 构建完成，请在部署页查看".into()
                    } else {
                        format!("Cloudflare 一直没开始构建，也没能主动让它开始：{nudge_err}")
                    });
                }
                tokio::time::sleep(Duration::from_secs(20)).await;
            }
            let rep = crate::site_verify::run(&spec, job, true).await;
            if let Some(why) = crate::launch_cmds::domain_taken(&st.conns, site, &rep).await {
                job.step("verify", "failed", &why);
                return Err(format!("{}{why}", crate::site_verify::DOMAIN_TAKEN));
            }
            let shipped = Shipped { url: String::new(), checks: rep.checks.clone(), attention: rep.soft.clone() };
            if !rep.hard.is_empty() {
                job.step("verify", "failed", &rep.hard.join("；"));
                return Err(format!("{}{}", crate::site_verify::HARD_PREFIX, rep.hard.join("；")));
            }
            job.step("verify", if rep.checks.is_empty() { "skipped" } else { "ok" }, &if rep.soft.is_empty() { String::new() } else { format!("网站正常，{} 项待核对", rep.soft.len()) });
            if !site.data.indexnow_key.is_empty() && !site.domain.is_empty() && !rep.passed.is_empty() {
                crate::indexnow::submit_step(site, &site_dir, &rep.passed, job).await;
            } else {
                job.step("indexnow", "skipped", "");
            }
            Ok(shipped)
        }
        _ => Ok(Shipped::default()),
    }
}

/// 「提交并上线」（Pages 绑定 GitHub 的本地站点）的步骤
pub const GIT_DEPLOY_STEPS: &[(&str, &str)] = &[("prepare", "提交改动"), ("upload", "推送并等 Cloudflare 构建"), ("verify", "线上验收"), ("indexnow", "提交 IndexNow")];

/// Pages 绑定 GitHub 的本地站点上线：Pilot 不构建也不上传，把文件夹里的改动提交、推到 GitHub，等 Cloudflare 构建完再验收（和运营上线同一段，见 ship_inner）。
pub async fn commit_and_publish(app: tauri::AppHandle, site: Site, job: Job) {
    let ctx = Ctx { app };
    let r = commit_and_ship(&ctx, &site, &job).await;
    ctx.emit_queue(&site.id);
    job.finish(&r);
}

async fn commit_and_ship(ctx: &Ctx, site: &Site, job: &Job) -> Result<(), String> {
    job.step("prepare", "running", "");
    let mut head = commit_folder(site, job).await.inspect_err(|_| job.step("prepare", "failed", ""))?;
    // 改动已经提交了，再把别的电脑推上去的合进来，不然推不上去
    if let Ok(main) = crate::site_git::code_dir(site, None) {
        pull_latest(site, &main, job, Pull::Manual).await.inspect_err(|_| job.step("prepare", "failed", ""))?;
        head = crate::site_git::head_sha(&main).await;
    }
    job.step("prepare", "ok", head.get(..7).unwrap_or_default());
    let spec = crate::site_verify::Spec { domain: site.domain.clone(), ..Default::default() };
    ship(ctx, site, job, spec, &head, "manual").await.map(|_| ())
}

/// 提交文件夹里的改动和新建的站点文件（构建脚本写的数据文件不算），返回最新提交。不在主分支不动。
async fn commit_folder(site: &Site, job: &Job) -> Result<String, String> {
    let dir = crate::site_git::code_dir(site, None)?;
    let cur = crate::site_git::current_branch(&dir).await;
    if cur != site.default_branch {
        return Err(format!("当前在 {} 上，不在 {} 分支。切回去再上线", if cur.is_empty() { "分离 HEAD".to_string() } else { format!("{cur} 分支") }, site.default_branch));
    }
    let (dirty, _) = dirty_files(site, &dir).await.ok_or("读不到 git 状态")?;
    let mut files = crate::site_deploy::shipped_files(&dir, dirty, &crate::managed::build_outputs(&site.app_dir(&dir)), now() + 1);
    // 新建的页面、文章、字体也要提交，不然推上去的代码缺文件
    let fresh = crate::new_files::new_files(site, &dir).await;
    files.extend(fresh.site.iter().cloned());
    if !fresh.other.is_empty() {
        job.line(&format!("文件夹里这些新文件没有提交（看着不像站点内容）：{}。是站点要用的，请手动提交", crate::new_files::names(&fresh.other)));
    }
    if !files.is_empty() {
        crate::site_deploy::commit_only(&dir, &files, &fresh.site, &format!("提交站点改动：{}", crate::site_deploy::file_names(&files))).await?;
    }
    Ok(crate::site_git::head_sha(&dir).await)
}

/// 站点文件夹里没提交的改动，给「提交并继续」的确认框看
#[derive(Debug, Default, serde::Serialize)]
pub struct FolderChanges {
    /// 改过、删掉的文件
    pub changed: Vec<String>,
    /// 新建的站点文件，一起提交
    pub added: Vec<String>,
    /// 新建的、看着不像站点内容：不提交，只列出来
    pub other: Vec<String>,
    /// 最后一次改动的时间
    pub changed_at: u64,
    /// 这一刻的样子。确认期间又有变化就对不上，不提交
    pub stamp: String,
}

pub async fn folder_changes(site: &Site) -> Result<FolderChanges, String> {
    use std::hash::{Hash, Hasher};
    if site.source != "local" {
        return Err("这个站点的代码在 GitHub 上，没有本地文件夹要提交".into());
    }
    let dir = crate::site_git::code_dir(site, None)?;
    let cur = crate::site_git::current_branch(&dir).await;
    if cur != site.default_branch {
        return Err(format!("站点文件夹当前在 {} 上，不在 {} 分支。先切回去再提交", if cur.is_empty() { "分离 HEAD".to_string() } else { format!("{cur} 分支") }, site.default_branch));
    }
    let (dirty, _) = dirty_files(site, &dir).await.ok_or("读不到 git 状态")?;
    let outs = crate::managed::build_outputs(&site.app_dir(&dir));
    // 构建脚本自动写的不提交：上线前会自己还原
    let changed: Vec<String> = dirty.into_iter().filter(|f| !regenerated(&outs, f)).collect();
    let fresh = crate::new_files::new_files(site, &dir).await;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    crate::site_git::head_sha(&dir).await.hash(&mut h);
    let mut changed_at = 0;
    for f in changed.iter().chain(&fresh.site) {
        let m = std::fs::metadata(dir.join(f)).ok();
        let at = m.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        (f, at.map(|d| d.as_nanos()), m.map(|m| m.len())).hash(&mut h);
        changed_at = changed_at.max(at.map_or(0, |d| d.as_secs()));
    }
    Ok(FolderChanges { changed, added: fresh.site, other: fresh.other, changed_at, stamp: format!("{:x}", h.finish()) })
}

/// 提交确认框里列出来的那些文件。返回提交了几个；文件夹已经干净就是 0
pub async fn commit_folder_changes(site: &Site, stamp: &str) -> Result<usize, String> {
    let c = folder_changes(site).await?;
    if c.changed.is_empty() {
        return Ok(0);
    }
    if c.stamp != stamp {
        return Err("站点文件夹里刚才又有新的改动，没有提交。请重新点一次，看过最新的文件再确认".into());
    }
    let dir = crate::site_git::code_dir(site, None)?;
    let files: Vec<String> = c.changed.iter().chain(&c.added).cloned().collect();
    crate::site_deploy::commit_only(&dir, &files, &c.added, &format!("提交站点改动：{}", crate::site_deploy::file_names(&files))).await?;
    Ok(files.len())
}

/// 上线成功后记下验收结果，安排 1 小时后复查；有一般问题就标成待核对（全自动方案顺手开一条后续任务）。
fn record_shipped(ctx: &Ctx, site: &Site, item_id: &str, sh: &Shipped) -> Result<(), String> {
    let site_dir = ctx.site_dir(&site.id);
    let item = site_ops::update_item(&site_dir, item_id, now(), |i| {
        // 「新内容没找到」只挂在自己有对照文字的条目上：一起上线的条目里没有对照文字的，复查时查不了
        let own = i.snippets_built && !i.snippets.is_empty();
        i.status = "deployed".into();
        i.deployed_at = now();
        i.note.clear();
        i.checks = sh.checks.iter().filter(|c| own || c.ok || c.label != "新内容已生效").cloned().collect();
        i.attention = sh.attention.iter().filter(|a| own || !a.starts_with(SNIPPET_MISS)).cloned().collect::<Vec<_>>().join("；");
        i.watch_due = now() + 3600;
        i.watch_stage = 0;
        i.watched.clear();
    })?
    .ok_or("这条改动不存在")?;
    let attention = item.attention.clone();
    continue_batch(ctx, site, item_id);
    // 速度优化上线了：1 小时后重新测速，排着的其它速度任务等新结果出来再决定要不要做
    if item.opp.kind == "slow" || item.also.iter().any(|o| o.kind == "slow") {
        crate::speed::recheck_soon(&site_dir);
    }
    if !attention.is_empty() {
        // 修复任务等 1 小时后的复查还在才开（缓存、CDN 过一会儿多半就好了，见 watch）
        log_item(ctx, site, "attention", &item, &format!("上线了，网站正常；有 {} 项待核对：{attention}", attention.split('；').count()));
    }
    ctx.emit_queue(&site.id);
    Ok(())
}

/// 分批任务这一批结束了：把下一批排进队列，按托管节奏接着做。
fn continue_batch(ctx: &Ctx, site: &Site, item_id: &str) {
    let site_dir = ctx.site_dir(&site.id);
    let Some(item) = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item_id) else { return };
    let Some(next) = site_ops::next_batch(&item.opp, &site.domain) else { return };
    let title = next.title.clone();
    if site_ops::enqueue(&site_dir, &[next], now(), COOLDOWN).map(|a| !a.is_empty()).unwrap_or(false) {
        log_item(ctx, site, "planned", &item, &format!("分批任务排上了下一批：{title}"));
    }
}

/// 这次构建产物里有、上次上线的构建里没有的 HTML 页面并进 item.new_pages（AI 自报的照旧保留）。最多补 10 个。
fn derive_new_pages(ctx: &Ctx, prev: Option<&Path>, site: &Site, item: &QueueItem, out_dir: &Path, built: bool, diff: &str, job: &Job) -> QueueItem {
    let mut item = item.clone();
    // 只认这次 diff 里新建的页面文件对应的页面：上次上线的构建可能比 base 旧（或别的条目刚合并），
    // 不然会把别人的页面算到这条头上
    let stems: Vec<String> = crate::managed::new_page_files(diff).iter().map(|f| page_stem(f)).collect();
    if !built || site.domain.is_empty() || stems.is_empty() {
        return item;
    }
    let Some(prev) = prev else { return item };
    if prev == out_dir || !prev.join("index.html").is_file() || !out_dir.join("index.html").is_file() {
        return item;
    }
    let old: HashSet<String> = crate::site_make::real_pages(prev).iter().map(|(f, _)| crate::site_make::page_url(prev, f)).collect();
    // 设了 noindex 的不算（比如给分享卡片截图用的 /og-card/<slug>/ 内部页面，和新文章同名，但不是给人看的页面）
    let fresh: Vec<String> = crate::site_make::real_pages(out_dir)
        .iter()
        .filter(|(_, html)| !crate::site_verify::meta_content(html, "robots").to_ascii_lowercase().contains("noindex"))
        .map(|(f, _)| crate::site_make::page_url(out_dir, f))
        .filter(|p| !old.contains(p) && stems.contains(&page_stem(p)))
        .map(|p| format!("https://{}{p}", site.domain))
        .filter(|u| !item.new_pages.iter().any(|n| crate::site_verify::same_page(n, u)))
        .take(10)
        .collect();
    if fresh.is_empty() {
        return item;
    }
    job.line(&format!("构建产物里多出 {} 个页面，按新页面验收：{}", fresh.len(), fresh.iter().map(|u| path_of(u)).collect::<Vec<_>>().join("、")));
    item.new_pages.extend(fresh);
    let pages = item.new_pages.clone();
    let _ = site_ops::update_item(&ctx.site_dir(&site.id), &item.id, now(), |i| i.new_pages = pages.clone());
    item
}

/// AI 自报的「改动的页面 / 新页面」里，构建产物里根本没有的（写错路径、编的）去掉：拿去验收只会 404、把一条好改动回滚
fn drop_unbuilt_pages(ctx: &Ctx, site: &Site, item: &QueueItem, out_dir: &Path, built: bool, job: &Job) -> QueueItem {
    let mut item = item.clone();
    if !built || !out_dir.join("index.html").is_file() {
        return item;
    }
    let exists = page_exists_in(out_dir);
    let (mut dropped, mut keep_p, mut keep_n) = (Vec::new(), Vec::new(), Vec::new());
    for u in &item.pages {
        // 旧地址被构建产物里的 _redirects 接住：线上打得开（跳到新页面），照样验收
        if exists(&path_of(u)) || crate::managed::redirected_in(out_dir, &path_of(u)) { keep_p.push(u.clone()) } else { dropped.push(path_of(u)) }
    }
    let mut hidden = Vec::new();
    for u in &item.new_pages {
        if !exists(&path_of(u)) {
            dropped.push(path_of(u));
        } else if page_noindex(out_dir, &path_of(u)) {
            hidden.push(path_of(u));
        } else {
            keep_n.push(u.clone());
        }
    }
    if dropped.is_empty() && hidden.is_empty() {
        return item;
    }
    if !dropped.is_empty() {
        job.line(&format!("AI 报的页面里有 {} 个在构建产物里没有（多半是路径写错了），验收时不查它们：{}", dropped.len(), dropped.join("、")));
    }
    if !hidden.is_empty() {
        job.line(&format!("{} 设了 noindex（分享卡片之类的内部页面），不按新页面查站内链接和 sitemap", hidden.join("、")));
    }
    item.pages = keep_p.clone();
    item.new_pages = keep_n.clone();
    let _ = site_ops::update_item(&ctx.site_dir(&site.id), &item.id, now(), |i| {
        i.pages = keep_p.clone();
        i.new_pages = keep_n.clone();
    });
    item
}

/// 一起上线的条目只记自己页面相关的待核对，别的条目的页面问题不挂到它头上。
/// 「新内容没找到」先都带上，`record_shipped` 只留给自己有对照文字的条目
fn shipped_for(rider: &QueueItem, sh: &Shipped) -> Shipped {
    let mut own = sh.clone();
    let paths: Vec<String> = std::iter::once(path_of(&rider.opp.page)).chain(rider.pages.iter().map(|u| path_of(u))).chain(rider.new_pages.iter().map(|u| path_of(u))).filter(|p| p.len() > 1).collect();
    // 路径要按边界匹配（/zh/ 不能把 /zh/guide/ 的问题也认领了）
    let bounded = |a: &str, p: &str| a.match_indices(p).any(|(i, _)| a[i + p.len()..].chars().next().is_none_or(|c| "：:、 ，,；;）)".contains(c)));
    own.attention.retain(|a| a.starts_with(SNIPPET_MISS) || (!a.starts_with(crate::site_verify::CHALLENGED) && paths.iter().any(|p| bounded(a, p))));
    own
}

/// 页面文件名末尾的语言后缀（guide.en.html → guide.en → guide）：Go 这类站一篇文章按语言放几份模板
fn strip_lang_suffix(stem: &str) -> String {
    match stem.rsplit_once('.') {
        Some((n, l)) if !n.is_empty() && (2..=5).contains(&l.len()) && l.chars().all(|c| c.is_ascii_alphabetic() || c == '-' || c == '_') => n.to_string(),
        _ => stem.to_string(),
    }
}

/// 新建页面文件的名字能对上的 sitemap 网址（最多 10 个）。太短的名字和 index 不认，免得认领到同名的老页面
fn sitemap_new_pages(new_files: &[&str], locs: &[String]) -> Vec<String> {
    let stems: HashSet<String> = new_files.iter().filter(|f| crate::managed::is_page_file(f)).map(|f| strip_lang_suffix(&page_stem(f))).filter(|s| s.chars().count() >= 4 && s != "index").collect();
    locs.iter().filter(|u| stems.contains(&page_stem(u))).take(10).cloned().collect()
}

/// 服务端渲染的站（Go 这类）没有构建产物可比，AI 又没在回复里报新页面（excxf 的 USDC 提币网络指南）：
/// 上线后到线上 sitemap 里按这次新建的页面文件名找它的网址，补进新页面——卡片上有链接，复查、收录跟踪也带上它。
/// 只认线上 sitemap 真列出来的网址，不猜
async fn live_new_pages(ctx: &Ctx, site: &Site, item_id: &str, job: &Job) {
    let site_dir = ctx.site_dir(&site.id);
    let Some(item) = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item_id) else { return };
    if !item.new_pages.is_empty() || site.domain.is_empty() || item.base_sha.is_empty() || item.head_sha.is_empty() {
        return;
    }
    let Ok(dir) = crate::site_git::code_dir(site, None) else { return };
    let names = crate::site_git::git_ok(&dir, &["diff", "--name-only", "--diff-filter=A", &item.base_sha, &item.head_sha], "").await.unwrap_or_default();
    let files: Vec<&str> = names.lines().filter(|f| crate::managed::is_page_file(f)).collect();
    if files.is_empty() {
        return;
    }
    let locs = crate::site_verify::sitemap_locs(&crate::site_verify::client(), &site.domain).await;
    let found = sitemap_new_pages(&files, &locs);
    if found.is_empty() {
        return;
    }
    job.line(&format!("线上 sitemap 里找到这次新建的页面：{}", found.iter().map(|u| path_of(u)).collect::<Vec<_>>().join("、")));
    let _ = site_ops::update_item(&site_dir, item_id, now(), |i| {
        if i.new_pages.is_empty() {
            i.new_pages = found.clone();
        }
    });
    ctx.emit_queue(&site.id);
}

/// 页面文件或网址路径的「名字」：去掉扩展名的末段；index 取上一级目录名（src/pages/foo/index.astro 和 /foo/ 都是 foo）
fn page_stem(p: &str) -> String {
    let segs: Vec<&str> = p.trim_end_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let last = segs.last().copied().unwrap_or("");
    let name = last.rsplit_once('.').map(|(n, _)| n).unwrap_or(last);
    if name == "index" { segs.iter().rev().nth(1).copied().unwrap_or("").to_string() } else { name.to_string() }
}

/// 机会属于哪条道：0 修复上线后的问题、1 你手动加的、2 计划项、3 数据规则找出的
fn lane_of(i: &QueueItem) -> usize {
    if i.opp.kind == "followup" || i.opp.kind == DEPLOY_FIX { 0 } else if i.opp.source == "manual" { 1 } else if i.opp.kind == "plan" { 2 } else { 3 }
}

/// 按道排：修复 → 手动 → 计划项和数据机会轮着来（上一条做的是哪条道，这次先做另一条），每条道里保持原来的分数顺序
fn order_lanes(picked: Vec<QueueItem>, last_lane: usize) -> Vec<QueueItem> {
    let mut lanes: Vec<Vec<QueueItem>> = vec![Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for i in picked {
        let l = lane_of(&i);
        lanes[l].push(i);
    }
    let (mut plan, mut data) = (std::mem::take(&mut lanes[2]), std::mem::take(&mut lanes[3]));
    let mut out = std::mem::take(&mut lanes[0]);
    out.extend(std::mem::take(&mut lanes[1]));
    let mut take_plan = last_lane != 2;
    while !plan.is_empty() || !data.is_empty() {
        let src = if (take_plan && !plan.is_empty()) || data.is_empty() { &mut plan } else { &mut data };
        out.push(src.remove(0));
        take_plan = !take_plan;
    }
    out
}

/// %E5%85%85 这类百分号编码解回原文（解不了的原样保留）
pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() + 0 && i + 2 <= b.len() - 1 {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// 一条任务失败时写在条目上的原因。作业超时被 Pilot 强停时 AI 回合报的是「被停止了」，那不是人停的：
/// 写成「作业超时被停止时…」（自动重试认这个开头），分支上已有提交的记下来，自动「重新检查」接着用
fn failure_note(job: &Job, e: &str, site_dir: &Path, item: &QueueItem, site_id: &str) -> (String, Option<String>) {
    // 「被停止」有两种：Pilot 超时强停的才自动重做；你在会话里点的停止不重做
    if !e.starts_with(STOPPED) || job.canceled() || !was_killed(site_id) {
        return (e.to_string(), None);
    }
    // base_sha 是 implement 里才写进条目的：拿最新的条目看分支上有没有提交
    let fresh = site_ops::load_queue(site_dir).into_iter().find(|i| i.id == item.id).unwrap_or_else(|| item.clone());
    let wt = crate::sites::build_root(site_dir).join("work").join(&item.id);
    let head = branch_head(&wt, &fresh.base_sha);
    let tail = if head.is_some() { "AI 已经把改动提交到分支上：会自动「重新检查」接着用" } else { "AI 还没提交改动：会自动放回排队重做" };
    (format!("作业超时被停止时这条还在执行，被中断了。{tail}"), head)
}

/// 改动类型（任务上的 change）对应 classify 产出的细分类型
fn kinds_of_change(change: &str) -> &'static [&'static str] {
    match change {
        // 老数据里降档记的是细分类型本身
        "title" => &["title"],
        "meta_description" => &["meta_description"],
        "meta" => &["title", "meta_description", "meta"],
        "internal_links" => &["internal_links"],
        "content" => &["content"],
        "new_content" => &["new_page", "new_content"],
        "technical" => &["technical", "sitemap"],
        _ => &[],
    }
}

/// 全自动方案：验收发现一般问题时开一条「修技术问题」的后续任务（每个站点每天最多一条，防止来回改）。
fn follow_up(ctx: &Ctx, site: &Site, item: &QueueItem, attention: &str) {
    // 「新内容没找到」是验收没对上文字、「被防火墙拦住」是验收查不了：都不是网站有问题，不开修复任务（AI 也改不了）
    let attention = attention.split('；').filter(|p| !p.starts_with(SNIPPET_MISS) && !p.starts_with(crate::site_verify::CHALLENGED)).collect::<Vec<_>>().join("；");
    if attention.is_empty() {
        return;
    }
    let Some(g) = group_rules(ctx, site) else { return };
    // 修复任务自己上线后又有待核对：不再开下一条，否则 AI 修不掉的问题会一天一条没完没了；停止托管的站点也不开
    if g.autonomy != "auto" || !g.active_for(&site.id) || !g.allows("technical") || item.opp.kind == "followup" {
        return;
    }
    let site_dir = ctx.site_dir(&site.id);
    if site_ops::load_queue(&site_dir).iter().any(|i| i.opp.kind == "followup" && i.updated_at >= now().saturating_sub(DAY) && i.status != "dismissed") {
        return;
    }
    // 每条改动只开一次（key 不带日期：驳回过、处理过的不再提）
    let opp = Opportunity {
        key: format!("followup:{}", item.id),
        kind: "followup".into(),
        title: format!("修复上线验收发现的问题：{}", item.opp.title),
        page: item.new_pages.first().or(item.pages.first()).cloned().unwrap_or_else(|| item.opp.page.clone()),
        evidence: format!("「{}」上线后线上验收发现：{attention}", item.opp.title),
        change: "technical".into(),
        source: "health".into(),
        score: 2000.0,
        ..Default::default()
    };
    if site_ops::enqueue(&site_dir, &[opp], now(), COOLDOWN).map(|a| !a.is_empty()).unwrap_or(false) {
        log_item(ctx, site, "planned", item, "验收发现的问题已经排进待处理，下一轮由 AI 修");
    }
}

/// 线上验收严重失败：自动回滚（回滚也验收），回滚失败就暂停这个站点的托管；
/// 全自动方案里每条改动给 AI 一次按失败原因重做的机会，再失败就留给你。
/// 装箱返回，打断 accept → AI 重做 → accept 的递归类型。
fn on_verify_failed<'a>(ctx: &'a Ctx, site: &'a Site, job: &'a Job, item_id: &'a str, reason: &'a str) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>> {
    Box::pin(verify_failed(ctx, site, job, item_id, reason))
}

async fn verify_failed(ctx: &Ctx, site: &Site, job: &Job, item_id: &str, reason: &str) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let item = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item_id).ok_or("这条改动不存在")?;
    let why = reason.trim_start_matches(crate::site_verify::HARD_PREFIX).to_string();
    log_item(ctx, site, "watch_failed", &item, &format!("上线后验收没通过：{why}，自动回滚"));
    job.line(&format!("线上验收没通过（{why}），自动回滚"));
    if let Err(e) = rollback(ctx, site, job, item_id).await {
        // 回滚上去了、改动前的代码照样打不开同样的页面：问题不在这次改动，是站点自己（服务器、数据库、数据采集）。
        // dexgc 币安页上线后 503，回滚后还是 503，十几分钟后自己好了；原来写成「自动回滚也失败了」，像是改动把站点弄坏了
        let site_side = same_pages_broken(&why, &e);
        let (title, note) = if site_side {
            (
                "站点自己出了问题，已暂停托管",
                format!("上线后验收没通过（{why}）。回滚到改动前的代码后还是一样（{e}），所以不是这次改动造成的，是站点本身（服务器、数据库或数据采集）出了问题。已暂停这个站点的托管：先看看线上，页面恢复后 Pilot 会自动恢复托管（每 15 分钟复查一次那几个页面），这条改动可以再让 AI 改一次重新上线。"),
            )
        } else {
            ("回滚失败，已暂停托管", format!("上线后验收没通过（{why}），自动回滚也失败了（{e}）。已暂停这个站点的托管，请尽快检查线上。"))
        };
        if site_side && !site.domain.is_empty() {
            let pages: Vec<String> = broken_pages(&e).into_iter().map(|p| format!("https://{}{p}", site.domain.trim_end_matches('/'))).collect();
            let mut st = load_state(&site_dir);
            st.site_down = Some((now(), pages));
            save_state(&site_dir, &st);
        }
        pause_site(ctx, site, &if site_side { format!("上线后验收没通过，回滚后同样的页面还是打不开（{e}）：站点自己的问题") } else { format!("自动回滚失败：{e}") });
        ctx.notify(&format!("{} · {title}", site.name), &item.opp.title);
        let _ = site_ops::update_item(&site_dir, item_id, now(), |i| {
            i.status = "failed".into();
            i.note = note.clone();
        });
        ctx.emit_queue(&site.id);
        return Err(note);
    }
    // 这次一起上线的「之前合并没上线」的条目也可能就是坏的那条：在主条回退之后按合并的先后倒着一并回退（先退新的不容易冲突），
    // 标失败，再上线一次；不然下一次上线它又搭车、再把无辜的改动回滚一遍
    let mut ride: Vec<QueueItem> = site_ops::load_queue(&site_dir).into_iter().filter(|i| i.status == "merged" && i.deployed_at == 0 && !i.merge_sha.is_empty() && i.id != item_id).collect();
    ride.sort_by_key(|i| std::cmp::Reverse(i.updated_at));
    let mut reverted = Vec::new();
    for r in &ride {
        match revert_item(ctx, site, job, r).await {
            Ok(sha) => {
                let _ = site_ops::update_item(&site_dir, &r.id, now(), |i| {
                    i.status = "failed".into();
                    i.retry_note = why.clone();
                    i.auto_retried = false;
                    i.note = format!("和「{}」一起上线时线上验收没通过（{why}），分不清是哪条的问题，一并回退了。可以「让 AI 重新改」，AI 会拿到失败原因", item.opp.title);
                });
                log_item(ctx, site, "rolled_back", r, "和另一条一起上线时验收没通过，一并回退");
                reverted.push((r.clone(), sha));
            }
            Err(e) => job.line(&format!("一起上线的「{}」回退失败：{e}", r.opp.title)),
        }
    }
    if let Some((_, sha)) = reverted.last() {
        let spec = reverted.iter().fold(crate::site_verify::Spec { domain: site.domain.clone(), ..Default::default() }, |a, (r, _)| join_specs(a, spec_for(site, r, true)));
        match ship(ctx, site, job, spec, sha, "rollback").await {
            Ok(_) => push_local(site, job).await,
            Err(e) => job.line(&format!("一并回退后重新上线没成功：{e}")),
        }
    }
    log_item(ctx, site, "rolled_back", &item, &format!("上线后验收没通过（{why}），已自动回滚"));
    downgrade_if_repeated(ctx, site, &item.opp.change);
    let item = site_ops::update_item(&site_dir, item_id, now(), |i| i.verify_rollbacks += 1)?.ok_or("这条改动不存在")?;
    let auto = group_rules(ctx, site).is_some_and(|g| g.autonomy == "auto") && crate::managed::load(&ctx.state().data_dir).rules_for(&site.id).autonomy == "auto";
    let can_retry = auto && item.retries == 0 && over_budget(&budget(site, &site_dir, &ctx.state().convos)).is_none();
    if can_retry {
        site_ops::update_item(&site_dir, item_id, now(), |i| {
            i.status = "failed".into();
            i.retries += 1;
            i.retry_note = why.clone();
            i.auto_retried = false;
            i.note = format!("上线后验收没通过（{why}），已自动回滚；AI 正在按失败原因重做一次。");
        })?;
        ctx.emit_queue(&site.id);
        job.line("已回滚。全自动方案：让 AI 按失败原因重做一次");
        // 重做会再走一遍改动 → 检查 → 上线 → 验收
        return work_one(ctx, site, job, item_id).await.map(|m| format!("第一次上线后验收没通过，已回滚；AI 重做：{m}"));
    }
    site_ops::update_item(&site_dir, item_id, now(), |i| {
        i.status = "failed".into();
        i.note = format!("上线后验收没通过（{why}），已自动回滚{}。可以「让 AI 重新改」，AI 会拿到失败原因。", if i.retries > 0 { "（AI 已经重做过一次）" } else { "" });
        i.retry_note = why.clone();
        i.auto_retried = false;
    })?;
    ctx.emit_queue(&site.id);
    ctx.notify(&format!("{} · 上线后验收没通过，已回滚", site.name), &item.opp.title);
    Err(format!("{reason}。已自动回滚"))
}

/// 暂停一个站点的托管（回滚都失败了，网站可能处在坏的状态，需要人来看）。
/// 验收报的打不开的页面（「/en/venues/binance 返回 503；/zh/… 返回 503」里「返回」前面那个路径）
fn broken_pages(s: &str) -> std::collections::BTreeSet<String> {
    let words: Vec<&str> = s.split_whitespace().collect();
    words
        .windows(2)
        .filter(|w| w[1] == "返回")
        .filter_map(|w| w[0].rsplit(['：', '（', '；', ':', '(', ';']).next())
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// 回滚后的验收报的打不开的页面，上线后的验收也都报过：改动前的代码一样坏，不是改动的问题
fn same_pages_broken(after_deploy: &str, after_rollback: &str) -> bool {
    let back = broken_pages(after_rollback);
    !back.is_empty() && back.is_subset(&broken_pages(after_deploy))
}

fn pause_site(ctx: &Ctx, site: &Site, why: &str) {
    let data_dir = ctx.state().data_dir.clone();
    let _ = crate::managed::modify(&data_dir, |c| {
        if let Some(g) = c.groups.iter_mut().find(|g| g.sites.contains(&site.id)) {
            if !g.stopped.contains(&site.id) {
                g.stopped.push(site.id.clone());
            }
        }
    });
    log(ctx, site, "paused", "暂停托管", why, "");
}

/// 同一类改动最近 30 天因为线上验收失败被回滚了 2 次：这类改动不再自动上线，改成留给你确认。
fn downgrade_if_repeated(ctx: &Ctx, site: &Site, change: &str) {
    if change.is_empty() || site.ops.downgraded.iter().any(|d| d == change) {
        return;
    }
    let since = now().saturating_sub(30 * DAY);
    let n = site_ops::load_queue(&ctx.site_dir(&site.id)).iter().filter(|i| i.opp.change == change && i.verify_rollbacks > 0 && i.updated_at >= since).count();
    // 这一次还没记进 verify_rollbacks，所以已有 1 条就够 2 次了
    if n + 1 >= 2 {
        let change = change.to_string();
        let _ = ctx.state().sites.update(&site.id, now(), |s| {
            if !s.ops.downgraded.contains(&change) {
                s.ops.downgraded.push(change.clone());
            }
            s.ops.downgraded_at = now();
            Ok(())
        });
        log(ctx, site, "downgraded", &format!("「{}」类改动不再自动上线", crate::managed::action_label(&change)), "最近 30 天有 2 次上线后验收没通过、被回滚，之后这类改动留给你确认", "");
    }
}

/// 确认一条改动：GitHub 合并 PR（squash）、本地分支压缩合并进默认分支，然后上线。`auto`＝第 4 档自动执行。
pub async fn accept(ctx: &Ctx, site: &Site, job: &Job, item_id: &str, auto: bool) -> Result<String, String> {
    accept_with(ctx, site, job, item_id, auto, if auto { Pull::Auto } else { Pull::Manual }).await
}

/// `pull`：上线前取最新代码时连不上 GitHub 怎么办（调度自动重新上线记的是手动，但没人在场，也要等）
async fn accept_with(ctx: &Ctx, site: &Site, job: &Job, item_id: &str, auto: bool, pull: Pull) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let item = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item_id).ok_or("这条改动不存在")?;
    // 改的是线上数据库里的正文（content_skill）：合并发布不会让它生效，要先在卡片上试运行、写入线上
    if item.block_kinds.iter().any(|k| k == "content_api") && item.content_applied_at == 0 {
        job.step("merge", "failed", "");
        return Err("这条改的是线上数据库里的正文：先在卡片上「试运行」，再「写入线上」".into());
    }
    // 已经合并、上线那一步失败了：不用再合并，直接重新上线
    if item.status == "merged" && !item.merge_sha.is_empty() && site.deploy.mode != "none" {
        // 上线的是文件夹当前的样子：有改到一半的文件、不在主分支就先不上，不然会一起发到线上
        if site.source == "local" {
            let main = crate::site_git::code_dir(site, None)?;
            let blocked = match local_not_ready(site, &main, &site_dir).await {
                Some(why) => Some(format!("{why}。{FOLDER_WAIT}")),
                None => pull_latest(site, &main, job, pull).await.err(),
            };
            if let Some(e) = blocked {
                mark_unshipped(ctx, site, &[item_id], &e);
                return Err(e);
            }
        }
        job.step("merge", "ok", "已合并过");
        let ride = riders(ctx, site, &[item_id], job);
        // 本地文件夹上线的是主分支最新的代码（之后合并的也在里面），不是这一条当时的合并提交
        let commit = if site.source == "local" { crate::site_git::code_dir(site, None).map(|d| d.to_path_buf()).ok() } else { None };
        let commit = match commit {
            Some(d) => crate::site_git::head_sha(&d).await,
            None => item.merge_sha.clone(),
        };
        let sh = match ship(ctx, site, job, with_riders(site, spec_for(site, &item, false), &ride), &commit, if auto { "ops" } else { "manual" }).await.map_err(|e| undelivered(site, &item, &ride, e)) {
            Ok(sh) => sh,
            Err(e) if e.starts_with(crate::site_verify::HARD_PREFIX) => return on_verify_failed(ctx, site, job, item_id, &e).await,
            Err(e) => {
                mark_unshipped(ctx, site, &with_ride(item_id, &ride), &e);
                let stuck: Vec<QueueItem> = std::iter::once(item.clone()).chain(ride.iter().cloned()).collect();
                return match repair_main(ctx, site, job, &stuck, &e).await {
                    Some(m) if shipped_now(ctx, site, item_id) => Ok(format!("上线卡在本地的检查上（{}）；{m}", brief(&e))),
                    Some(m) => Err(format!("{e}；{m}")),
                    None => Err(e),
                };
            }
        };
        record_shipped(ctx, site, item_id, &sh)?;
        for r in &ride {
            record_shipped(ctx, site, &r.id, &shipped_for(r, &sh))?;
        }
        live_new_pages(ctx, site, item_id, job).await;
        return Ok(format!("{}{}", if sh.url.is_empty() { "已上线".to_string() } else { format!("已上线 {}", sh.url) }, ride_note(&ride)));
    }
    if item.status != "proposed" {
        return Err("只有待确认的改动可以确认".into());
    }
    if item.branch.is_empty() {
        // 第 2 档的方案：你在会话里处理完了，标记完成即可。
        site_ops::update_item(&site_dir, item_id, now(), |i| i.status = "done".into())?;
        return Ok("已标记为处理完成".into());
    }
    // 发不了就先别合并：不然改动进了主分支却上不了线。改动留在分支上，授权后调度会接着上线
    if let Some(why) = crate::site_deploy::deploy_blocker(site, &ctx.state().conns) {
        job.step("merge", "failed", "");
        return Err(why);
    }
    job.step("merge", "running", &item.branch);
    let merge_sha = match merge_item(ctx, site, job, &item, pull).await {
        Ok(sha) => sha,
        Err(e) if e == ALREADY_IN_MAIN => {
            job.step("merge", "skipped", "主分支里都有了");
            job.step("ship", "skipped", "");
            continue_batch(ctx, site, item_id);
            site_ops::update_item(&site_dir, item_id, now(), |i| {
                i.status = "done".into();
                i.note = e.clone();
            })?;
            ctx.emit_queue(&site.id);
            return Ok(e);
        }
        Err(e) => {
            job.step("merge", "failed", "");
            // 手动点的「上线」被没提交的改动拦住：记到卡片上，才有「提交并继续」可点（自动上线的由 verify_and_ship 写进 verdict）
            if !auto && e.starts_with(LOCAL_NOT_READY) {
                let _ = site_ops::update_item(&site_dir, item_id, now(), |i| i.note = e.clone());
                ctx.emit_queue(&site.id);
            }
            return Err(e);
        }
    };
    job.step("merge", "ok", merge_sha.get(..7).unwrap_or(""));
    mark_merged(ctx, site, &item, &merge_sha, auto).await?;
    ctx.emit_queue(&site.id);
    if site.deploy.mode == "none" {
        // 没配部署：合并进主分支就是这条改动的终点，记一笔、通知一声，别悄悄进了主分支
        log_item(ctx, site, "shipped", &item, "已合并进主分支（站点没有配置部署，上线由你来做）");
        if auto {
            ctx.notify(&format!("{} · 已自动合并", site.name), &format!("{}（没有配置部署，上线由你来做）", item.opp.title));
        }
        return Ok("已合并（站点没有配置部署）".into());
    }
    let ride = riders(ctx, site, &[item_id], job);
    let sh = match ship(ctx, site, job, with_riders(site, spec_for(site, &item, false), &ride), &merge_sha, if auto { "ops" } else { "manual" }).await.map_err(|e| undelivered(site, &item, &ride, e)) {
        Ok(sh) => sh,
        Err(e) if e.starts_with(crate::site_verify::HARD_PREFIX) => return on_verify_failed(ctx, site, job, item_id, &e).await,
        Err(e) => {
            mark_unshipped(ctx, site, &with_ride(item_id, &ride), &e);
            let stuck: Vec<QueueItem> = std::iter::once(item.clone()).chain(ride.iter().cloned()).collect();
            return match repair_main(ctx, site, job, &stuck, &e).await {
                Some(m) if shipped_now(ctx, site, item_id) => Ok(format!("上线卡在本地的检查上（{}）；{m}", brief(&e))),
                Some(m) => Err(format!("{e}；{m}")),
                None => Err(e),
            };
        }
    };
    record_shipped(ctx, site, item_id, &sh)?;
    for r in &ride {
        record_shipped(ctx, site, &r.id, &shipped_for(r, &sh))?;
    }
    live_new_pages(ctx, site, item_id, job).await;
    if auto {
        ctx.notify(&format!("{} · 已自动上线", site.name), &item.opp.title);
    }
    Ok(format!("{}{}", if sh.url.is_empty() { "已上线".to_string() } else { format!("已上线 {}", sh.url) }, ride_note(&ride)))
}

/// 之前合并了、上线没完成的其它改动：这次上线的是主分支上最新的代码，它们本来就在里面——
/// 一起验收、一起记成已上线（不然明明线上已经是新的，这边还挂着「已合并」等你重新上线）。
fn riders(ctx: &Ctx, site: &Site, except: &[&str], job: &Job) -> Vec<QueueItem> {
    let ride: Vec<QueueItem> = site_ops::load_queue(&ctx.site_dir(&site.id))
        .into_iter()
        .filter(|i| i.status == "merged" && i.deployed_at == 0 && !i.merge_sha.is_empty() && !except.contains(&i.id.as_str()))
        .collect();
    if !ride.is_empty() {
        job.line(&format!("之前合并了、还没上线的 {} 条也在这次的代码里，一起上线、一起验收：{}", ride.len(), ride.iter().map(|i| format!("「{}」", i.opp.title)).collect::<String>()));
    }
    ride
}

fn with_riders(site: &Site, spec: crate::site_verify::Spec, ride: &[QueueItem]) -> crate::site_verify::Spec {
    ride.iter().fold(spec, |a, r| join_specs(a, spec_for(site, r, false)))
}

/// 这条和跟着它一起上线的：没上线成的话一起记，下次一起试，不各自计时
fn with_ride<'a>(id: &'a str, ride: &'a [QueueItem]) -> Vec<&'a str> {
    std::iter::once(id).chain(ride.iter().map(|r| r.id.as_str())).collect()
}

fn ride_note(ride: &[QueueItem]) -> String {
    if ride.is_empty() { String::new() } else { format!("（之前合并没上线的 {} 条一起上线了）", ride.len()) }
}

fn waiting_for_deploy(verdict: &str) -> bool {
    verdict.strip_prefix("自动上线失败：").is_some_and(|v| v.starts_with(crate::site_deploy::NOT_DEPLOYABLE))
}

/// 这条的改动主分支里都有了（多半包含在先合并的另一条里）：没东西可合，这条就算做完了，不是失败。
const ALREADY_IN_MAIN: &str = "这条的改动主分支里都有了，不用再合并，会跟着主分支一起上线";

/// 把一条改动合并进主分支：GitHub 合并 PR（squash），本地分支压缩合并进默认分支。返回合并提交。
/// 本地合不进去（和主分支上的改动冲突）时把主分支恢复原样，分支和工作目录留着，可以让 AI 在最新代码上重改。
async fn merge_item(ctx: &Ctx, site: &Site, job: &Job, item: &QueueItem, pull: Pull) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let title = format!("ops: improve {}", path_of(&item.opp.page));
    match site.source.as_str() {
        "github" => {
            let cb = code_base(ctx, site, job).await?;
            if item.pr_number == 0 {
                return Err("这条改动还没有 PR".into());
            }
            let pr = crate::site_github::get_pr(&cb.token, &site.repo, item.pr_number).await?;
            let sha = if pr.merged {
                pr.merge_sha
            } else if pr.state == "closed" {
                return Err("PR 已在 GitHub 上关闭".into());
            } else {
                crate::site_github::merge_pr(&cb.token, &site.repo, item.pr_number, &title).await?
            };
            crate::site_git::remove_worktree(&cb.main, &crate::sites::build_root(&site_dir).join("work").join(&item.id)).await;
            let _ = crate::site_git::git(&cb.main, &["branch", "-D", &item.branch], "").await;
            Ok(sha)
        }
        _ => {
            let main = crate::site_git::code_dir(site, None)?;
            if crate::site_git::current_branch(&main).await == site.default_branch {
                settle_incoming(&main, &item.branch, job).await;
            }
            if let Some(why) = local_not_ready(site, &main, &site_dir).await {
                return Err(format!("{why}。{FOLDER_WAIT}"));
            }
            pull_latest(site, &main, job, pull).await?;
            if let Err(e) = crate::site_git::git_ok(&main, &["merge", "--squash", &item.branch], "").await {
                // 上面确认过没有未提交的改动，这里恢复的只是这次合并带进来的内容
                let _ = crate::site_git::git(&main, &["reset", "-q", "--hard", "HEAD"], "").await;
                return Err(if e.contains("CONFLICT") || e.contains("conflict") { "和主分支上的改动冲突了，合不进去".into() } else { e });
            }
            if crate::site_git::nothing_staged(&main).await {
                let _ = crate::site_git::git(&main, &["reset", "-q", "--hard", "HEAD"], "").await;
                crate::site_git::remove_worktree(&main, &crate::sites::build_root(&site_dir).join("work").join(&item.id)).await;
                let _ = crate::site_git::git(&main, &["branch", "-D", &item.branch], "").await;
                return Err(ALREADY_IN_MAIN.into());
            }
            crate::site_git::git_commit_ok(&main, &["commit", "-qm", &title]).await?;
            crate::site_git::remove_worktree(&main, &crate::sites::build_root(&site_dir).join("work").join(&item.id)).await;
            let _ = crate::site_git::git(&main, &["branch", "-D", &item.branch], "").await;
            push_after(site, &main, job).await;
            Ok(crate::site_git::head_sha(&main).await)
        }
    }
}

/// 网络问题没上线的，多久以后还没好才叫你
const SHIP_QUIET: u64 = 3 * 3600;

/// 上线没完成是不是网络问题：过一阵再试多半就好，和改动本身无关
fn ship_network(e: &str) -> bool {
    [crate::site_deploy::SERVER_OFFLINE, crate::site_deploy::UPLOAD_NETWORK, crate::site_git::PUSH_NETWORK, GITHUB_OFFLINE].iter().any(|p| e.starts_with(p))
}

/// 合并了、上线没完成：记下原因。网络问题写人话，托管中的站点会自己再试（见调度循环），先不叫你。
/// 顺便记下这次的时间：调度隔半小时再试，不是每一轮都试
fn mark_unshipped(ctx: &Ctx, site: &Site, ids: &[&str], e: &str) {
    let retries = ship_network(e) && {
        let cfg = crate::managed::load(&ctx.state().data_dir);
        !cfg.paused && cfg.group_of(&site.id).is_some_and(|g| g.active_for(&site.id))
    };
    let site_dir = ctx.site_dir(&site.id);
    let env = crate::machine_env::stamps(&if e.starts_with("发布失败：") { crate::site_deploy::machine_files(site, &site_dir, e) } else { Vec::new() });
    for id in ids {
        let _ = site_ops::update_item(&site_dir, id, now(), |x| set_unshipped(x, e, retries, env.clone(), now()));
    }
    ctx.emit_queue(&site.id);
}

fn set_unshipped(x: &mut QueueItem, e: &str, retries: bool, env: crate::machine_env::Stamps, now: u64) {
    let more = if retries { "。Pilot 约半小时后会自动再试，也可以现在点「重新上线」".to_string() } else { String::new() };
    x.note = if env.is_empty() {
        format!("已合并进主分支，上线没完成：{e}{more}")
    } else {
        format!("已合并进主分支，上线没完成：{}{}。这和文章、代码都没关系，要你在这台电脑上处理；处理好后点「重新上线」，托管中的站点也会自动接着上线", crate::site_deploy::STUCK_HERE, crate::machine_env::reason(e))
    };
    x.ship_fails = if ship_network(e) { 0 } else { x.ship_fails + 1 };
    x.ship_env = env;
    // 从第一次连不上算起，后面再失败不往后推；换成别的原因就马上叫你
    x.ship_quiet_until = match (retries, x.ship_quiet_until) {
        (false, _) => 0,
        (true, 0) => now + SHIP_QUIET,
        (true, t) => t,
    };
}

/// 「修好主分支上线失败」的任务（见 repair_main）
const DEPLOY_FIX: &str = "deploy_fix";

/// 上线没完成是不是卡在本地：构建 / 检查没过，或者发布脚本上传前自己的检查没过——主分支上的代码有问题，之后每次上线都会这样失败，
/// AI 能修。装依赖（多半是网络）、连不上服务器、授权、发布命令设置、文件夹没准备好这些不算。
/// VPS 的「发布失败」分不清是脚本上传前的检查还是服务器那边：在站点文件夹里断网空跑一遍发布脚本，没走到连服务器那一步就是本地的问题
async fn failed_locally(site: &Site, site_dir: &Path, job: &Job, e: &str) -> bool {
    if e.contains("发布命令少了参数") {
        return false;
    }
    if stopped_before_upload(e) {
        return !e.starts_with("安装依赖失败");
    }
    if !e.starts_with("发布失败：") || !crate::site_deploy::can_preflight(site) {
        return false;
    }
    // 卡在这台电脑的文件上（密钥权限、缺密钥）：主分支的代码没问题，AI 修不了
    if !crate::site_deploy::machine_files(site, site_dir, e).is_empty() {
        job.line("发布脚本卡在这台电脑的文件上，不是代码的问题，不交给 AI 修");
        return false;
    }
    let Ok(dir) = crate::site_git::code_dir(site, None) else { return false };
    job.line("发布脚本失败了：在站点文件夹里断网空跑一遍，看是上传前的本地检查没过，还是服务器那边的问题");
    crate::site_deploy::deploy_preflight(site, &dir, job).await.is_err()
}

/// 兜底：合并进主分支后上线没完成、卡在本地的检查上（主分支坏了，之后谁上线都会失败）——开一条「修好主分支上线失败」的任务，
/// 把报错交给 AI 在最新的主分支上修。全自动托管中的站点马上做：修好的改动照常检查、按规则判定、上线，卡住的那几条跟着一起上线；
/// 别的站点排进待处理，等你点「让 AI 改」。每个主分支提交只开一次、每个站点一天最多一次；修的这条自己上线失败不再开下一条。
/// 返回写进结果里的一句话（没开任务是 None）。装箱返回：打断 accept → AI 修 → accept 的递归类型
fn repair_main<'a>(ctx: &'a Ctx, site: &'a Site, job: &'a Job, stuck: &'a [QueueItem], e: &'a str) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'a>> {
    Box::pin(async move {
        if job.canceled() || stuck.is_empty() || stuck.iter().any(|i| i.opp.kind == DEPLOY_FIX) {
            return None;
        }
        let site_dir = ctx.site_dir(&site.id);
        if site_ops::load_queue(&site_dir).iter().any(|i| i.opp.kind == DEPLOY_FIX && (i.created_at + DAY > now() || matches!(i.status.as_str(), "open" | "working" | "proposed"))) {
            return None;
        }
        if !failed_locally(site, &site_dir, job, e).await {
            return None;
        }
        let head = match crate::site_git::code_dir(site, None) {
            Ok(d) => crate::site_git::head_sha(&d).await,
            Err(_) => stuck[0].merge_sha.clone(),
        };
        let tail = job.tail(60).join("\n");
        let names = stuck.iter().map(|i| format!("「{}」", i.opp.title)).collect::<String>();
        let opp = Opportunity {
            key: format!("{DEPLOY_FIX}:{}", head.get(..12).unwrap_or(&head)),
            kind: DEPLOY_FIX.into(),
            title: "修好主分支：合并后上线卡在本地的检查上".into(),
            evidence: format!("{names}已经合并进主分支，上线时在本地就停了（还没连服务器，线上没变）：{}\n主分支不修好，之后每次上线都会这样失败。上线最后的输出：\n```\n{tail}\n```", brief(e)),
            change: "technical".into(),
            source: "health".into(),
            score: 3000.0,
            ..Default::default()
        };
        let added = site_ops::enqueue(&site_dir, &[opp], now(), COOLDOWN).ok()?.into_iter().next()?;
        ctx.emit_queue(&site.id);
        let auto = group_rules(ctx, site).is_some_and(|g| g.autonomy == "auto" && g.active_for(&site.id)) && !held(&site.id);
        if !auto {
            log_item(ctx, site, "planned", &added, "合并后上线卡在本地的检查上，已排进待处理：点「让 AI 改」把报错交给 AI 修");
            return Some("已开一条「修好主分支」的任务，点「让 AI 改」把报错交给 AI 修".into());
        }
        log_item(ctx, site, "planned", &added, "合并后上线卡在本地的检查上：把报错交给 AI 在主分支上修，修好连同卡住的改动一起上线");
        job.line("上线卡在本地的检查上（主分支的代码有问题）：把报错交给 AI 在最新的主分支上修，修好后连同卡住的改动一起上线");
        Some(match work_one(ctx, site, job, &added.id).await {
            Ok(m) => format!("已交给 AI 修主分支：{m}"),
            Err(x) => format!("交给 AI 修主分支没成功：{}", brief(&x)),
        })
    })
}

/// 兜底修完之后：卡住的这条上线了没有
fn shipped_now(ctx: &Ctx, site: &Site, item_id: &str) -> bool {
    site_ops::load_queue(&ctx.site_dir(&site.id)).iter().any(|i| i.id == item_id && i.status == "deployed")
}

/// 发布成功了，新页面却没出来
const NOT_DELIVERED: &str = "程序已经更新到服务器，但新内容没发布出来：";

/// 服务器上跑程序的站，验收只有这次新增的页面 404、首页和其它页面都正常：新版程序上去了，内容没跟着发布
/// （uiddo 的文章在服务器的数据库里，发布脚本只换程序）。不是改动弄坏了网站，回滚没有意义，也不用暂停托管：
/// 换成普通的「上线没完成」，留着改动等你把发布脚本补好
fn undelivered(site: &Site, item: &QueueItem, ride: &[QueueItem], e: String) -> String {
    let Some(why) = e.strip_prefix(crate::site_verify::HARD_PREFIX).filter(|_| site.deploy.mode == "vps") else { return e };
    let new: Vec<String> = std::iter::once(item).chain(ride).flat_map(|i| &i.new_pages).map(|u| path_of(u)).collect();
    let missing = |part: &str| part.trim().strip_suffix(" 返回 404").is_some_and(|p| new.iter().any(|n| n.trim_end_matches('/') == p.trim_end_matches('/')));
    if !why.split('；').all(missing) {
        return e;
    }
    format!("{NOT_DELIVERED}{why}。网站其它页面正常，改动都留着。多半是这个站的文章存在服务器的数据库里，发布脚本没有把新内容写进去；补好发布脚本后点「重新上线」")
}

/// 已经合并进主分支、还没上线的改动
fn stuck_unshipped(i: &QueueItem) -> bool {
    i.status == "merged" && i.deployed_at == 0 && !i.merge_sha.is_empty()
}

/// 合并了、上线没完成的这条该不该再试：隔半小时；在等站点文件夹的不用等时间，文件夹好了就试。
/// 接连失败的越隔越久（半小时、1、2、4、8 小时），不每半小时白试一次；卡在本机文件上的，文件变了马上试。
fn reship_due(i: &QueueItem, now: u64) -> bool {
    let wait = 1800u64 << i.ship_fails.saturating_sub(1).min(4);
    // 新内容没发布出来的：发布脚本没改之前，再发多少遍都一样，还白白重启服务器上的程序
    stuck_unshipped(i) && !i.note.contains(NOT_DELIVERED) && (i.note.contains(LOCAL_NOT_READY) || crate::machine_env::changed(&i.ship_env) || i.updated_at + wait < now)
}

/// 同样的失败提醒多久内不重复
const FAILURE_QUIET: u64 = 6 * 3600;

/// 这条提醒该不该发，并记下发过了
fn failure_due(sent: &mut std::collections::BTreeMap<String, u64>, key: String, now: u64) -> bool {
    sent.retain(|_, at| now.saturating_sub(*at) < FAILURE_QUIET);
    if sent.contains_key(&key) {
        return false;
    }
    sent.insert(key, now);
    true
}

/// 提醒里放的原因：第一行，太长截断
fn brief(e: &str) -> String {
    e.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(200).collect()
}

/// 定时任务里这条失败要不要提醒：还在等你处理才提醒。回滚的流程自己发过通知；Pilot 会自己重做的、
/// 站点环境问题（站点级提示一次）不提醒。
fn failed_for_you(i: &QueueItem, e: &str) -> bool {
    let told = e.contains("回滚") || e.contains("回退");
    let waiting = site_ops::deploy_stuck(i) || (i.status == "failed" && !site_ops::env_blocked(i) && !site_ops::retries_by_itself(i));
    waiting && !told
}

/// 本地主分支合并 / 回退后推到 GitHub（有 origin 才推）；推不上去只在作业里记一行，不耽误上线
pub async fn push_after(site: &Site, main: &Path, job: &Job) {
    match crate::site_git::push_origin(main, &site.default_branch).await {
        Ok(true) => job.line("已推送到 GitHub"),
        Ok(false) => {}
        Err(e) => job.line(&format!("推送到 GitHub 没成功：{}。GitHub 上如果有自动部署（比如每天定时构建），会按 GitHub 上的旧代码上线、把这次的改动盖掉，请尽快把本地主分支推上去", e.lines().last().unwrap_or(&e))),
    }
}

/// 自动上线时连不上 GitHub，原因以这个开头：调度靠它认出「等 GitHub 连得上」的条目
pub const GITHUB_OFFLINE: &str = "连不上 GitHub，先不自动上线：";

/// 取最新代码是为了做什么，决定取不到时怎么办
#[derive(Clone, Copy, PartialEq)]
pub enum Pull {
    /// AI 开工前：取不到就按本地的代码做，上线前还会再取一次
    Work,
    /// 你手动上线 / 合并 / 回滚：连不上 GitHub 照旧做
    Manual,
    /// 自动上线：连不上 GitHub 就先等，不然可能用旧代码盖掉你在别的电脑上上线的内容
    Auto,
}

/// 本地文件夹站点在 AI 开工、合并、上线、回退之前，先把 GitHub 上多出来的提交合进本地主分支（见 site_git::sync_origin）。
/// 文件夹里有你没提交的改动、或者不在主分支上，都不动它。合并冲突就不上线，不然推不上去，线上改动迟早被远端的自动部署盖掉。
pub async fn pull_latest(site: &Site, main: &Path, job: &Job, why: Pull) -> Result<(), String> {
    use crate::site_git::SyncError;
    let branch = &site.default_branch;
    if site.source == "github" || crate::site_git::current_branch(main).await != *branch {
        return Ok(());
    }
    let r = match crate::site_git::incoming(main, branch).await {
        Ok(0) => return Ok(()),
        // 只有构建脚本重写的数据文件有改动：还原（下次构建会再写），别的改动不动
        Ok(n) if !settle_build_outputs(site, main).await => Err(SyncError::Dirty(n)),
        Ok(_) => crate::site_git::sync_origin(main, branch).await,
        Err(e) => Err(e),
    };
    let last = |e: &str| e.lines().last().unwrap_or(e).to_string();
    let err = match r {
        Ok(n) => {
            job.line(&format!("GitHub 上的 {branch} 有 {n} 个本地没有的提交（多半是在别的电脑上改的），已经先合进本地"));
            return Ok(());
        }
        Err(SyncError::Offline(e)) if why == Pull::Auto => format!("{GITHUB_OFFLINE}没法确认 GitHub 上有没有更新的代码，怕把别处上线的内容盖掉。连上以后 Pilot 会自己接着上线（{}）", last(&e)),
        Err(SyncError::Offline(e)) => {
            job.line(&format!("没能读到 GitHub 上的最新提交，先按本地的代码做：{}", last(&e)));
            return Ok(());
        }
        Err(SyncError::Dirty(n)) => {
            let files = dirty_files(site, main).await.map(|(f, _)| f).unwrap_or_default();
            format!("{LOCAL_NOT_READY}GitHub 上的 {branch} 有 {n} 个本地没有的提交，但文件夹里有没提交的改动（{}），Pilot 没有动它。先提交这些改动，再上线", file_list(&files))
        }
        Err(SyncError::Conflict(e)) => format!("GitHub 上的 {branch} 有本地没有的提交，和本地改到了同一处，合不进来（{}）。请先在站点文件夹里把 GitHub 上的提交合进本地主分支，再重新上线", last(&e)),
    };
    if why == Pull::Work {
        job.line(&format!("{err}。这次先按本地的代码改"));
        return Ok(());
    }
    Err(err)
}

/// 自动上线时因为连不上 GitHub 停下的
fn waiting_for_github(i: &QueueItem) -> bool {
    i.status == "proposed" && !i.branch.is_empty() && i.verdict.strip_prefix("自动上线失败：").is_some_and(|v| v.starts_with(GITHUB_OFFLINE))
}

/// GitHub 现在连得上吗（调度用，不能等太久）
async fn github_reachable(site: &Site) -> bool {
    let Ok(main) = crate::site_git::code_dir(site, None) else { return false };
    let args = ["-c", "core.sshCommand=ssh -o BatchMode=yes -o ConnectTimeout=10", "ls-remote", "-q", "origin", "HEAD"];
    tokio::time::timeout(Duration::from_secs(15), crate::site_git::git(&main, &args, "")).await.is_ok_and(|r| r.is_ok_and(|o| o.ok))
}

/// 本地文件夹站点：回退上线成功后再推到 GitHub（revert_item 只提交不推）
async fn push_local(site: &Site, job: &Job) {
    if site.source != "github" {
        if let Ok(main) = crate::site_git::code_dir(site, None) {
            push_after(site, &main, job).await;
        }
    }
}

/// 上线在上传之前就停了（装依赖 / 构建 / 检查没过）：线上还是原来的样子
fn stopped_before_upload(e: &str) -> bool {
    ["安装依赖失败", "构建失败", "检查没通过"].iter().any(|p| e.starts_with(p))
}

/// 这一页上线前的搜索数据，记到条目上，4 周后复盘时比
fn data_before(site_dir: &Path, site: &Site, item: &QueueItem) -> impl Fn(&mut QueueItem) {
    let (page, query) = (&item.opp.page, &item.opp.expect_query);
    let clicks = (!page.is_empty()).then(|| crate::page_guard::Search::load(site_dir, &site.domain).clicks(page));
    let (before, before_query, before_site) = (page_snapshot(site_dir, page), query_snapshot(site_dir, query, page), site_snapshot(site_dir));
    move |i| {
        i.before = before.clone();
        i.before_query = before_query.clone();
        i.before_site = Some(before_site.clone());
        i.before_clicks = clicks;
    }
}

/// 合并完记下合并提交和上线前的数据快照（之后对比效果用）。
/// 线上页面这时再读一次：等你确认的可能放了几天，中间别的改动上过线，不能算到这一条头上
async fn mark_merged(ctx: &Ctx, site: &Site, item: &QueueItem, merge_sha: &str, auto: bool) -> Result<(), String> {
    let site_dir = ctx.site_dir(&site.id);
    let snapshot = data_before(&site_dir, site, item);
    // 先记下「已合并」再去读页面：读页面要联网，这期间被中断也不能丢了合并记录
    let merged = site_ops::update_item(&site_dir, &item.id, now(), |i| {
        i.status = "merged".into();
        i.merge_sha = merge_sha.to_string();
        i.ship_quiet_until = 0;
        i.ship_fails = 0;
        i.ship_env.clear();
        i.auto = auto;
        // 合进去了，之前「文件夹没准备好」的说明就过时了
        if i.note.contains(LOCAL_NOT_READY) {
            i.note.clear();
        }
        snapshot(i);
    })?;
    let heads = crate::page_guard::live_heads(&site.domain, &focus_pages(merged.as_ref().unwrap_or(item))).await;
    if !heads.is_empty() {
        let _ = site_ops::update_item(&site_dir, &item.id, now(), |i| i.core_live.extend(heads));
    }
    Ok(())
}

/// 一起合并上线：按顺序把几条待确认的改动合并进主分支，合完只构建上线一次。
/// 合不进去的（多半是和前面刚合的改到了同一处）跳过、留在待确认里，其余照常上线；
/// 线上验收严重失败就把这次合并的全部回退，再上线一次。
pub async fn accept_many(ctx: &Ctx, site: &Site, job: &Job, ids: &str) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let queue = site_ops::load_queue(&site_dir);
    // 改线上数据库正文、还没写入的（content_skill）不能跟着合并：合并发布不会让它生效
    let items: Vec<QueueItem> = ids
        .split(',')
        .filter_map(|id| queue.iter().find(|i| i.id == id && i.status == "proposed" && !i.branch.is_empty() && !(i.block_kinds.iter().any(|k| k == "content_api") && i.content_applied_at == 0)).cloned())
        .collect();
    if items.is_empty() {
        return Err("没有可以合并的改动（可能已经处理过了）".into());
    }
    if let Some(why) = crate::site_deploy::deploy_blocker(site, &ctx.state().conns) {
        job.step("merge", "failed", "");
        return Err(why);
    }
    let mut merged: Vec<(QueueItem, String)> = Vec::new();
    let mut already = 0;
    let mut skipped: Vec<(QueueItem, String)> = Vec::new();
    for (n, item) in items.iter().enumerate() {
        if job.canceled() {
            break;
        }
        job.step("merge", "running", &format!("{}/{} · {}", n + 1, items.len(), item.opp.title));
        job.line(&format!("合并「{}」（{}）", item.opp.title, item.branch));
        match merge_item(ctx, site, job, item, Pull::Manual).await {
            Ok(sha) => {
                mark_merged(ctx, site, item, &sha, false).await?;
                merged.push((item.clone(), sha));
            }
            Err(e) if e == ALREADY_IN_MAIN => {
                job.line(&format!("「{}」：{e}", item.opp.title));
                continue_batch(ctx, site, &item.id);
                site_ops::update_item(&site_dir, &item.id, now(), |i| {
                    i.status = "done".into();
                    i.note = e.clone();
                })?;
                already += 1;
            }
            Err(e) => {
                job.line(&format!("「{}」没合并：{e}", item.opp.title));
                let _ = site_ops::update_item(&site_dir, &item.id, now(), |i| i.note = format!("一起合并上线时没合并：{e}{}", if e.starts_with(LOCAL_NOT_READY) { "" } else { "。可以让 AI 在最新代码上重改" }));
                skipped.push((item.clone(), e));
            }
        }
        ctx.emit_queue(&site.id);
    }
    if merged.is_empty() && skipped.is_empty() && already > 0 {
        job.step("merge", "skipped", "主分支里都有了");
        job.step("ship", "skipped", "");
        return Ok(format!("{already} 条的改动主分支里都有了，不用再合并"));
    }
    if merged.is_empty() {
        job.step("merge", "failed", "");
        return Err(skipped.first().map(|(_, e)| e.clone()).unwrap_or_else(|| "已取消".into()));
    }
    let skip_note = if skipped.is_empty() { String::new() } else { format!("；{} 条没合进去，留在待确认里：{}", skipped.len(), skipped.iter().map(|(i, _)| format!("「{}」", i.opp.title)).collect::<Vec<_>>().join("")) };
    job.step("merge", "ok", &format!("合并了 {} 条{}", merged.len(), if skipped.is_empty() { String::new() } else { format!("，{} 条没合进去", skipped.len()) }));
    if site.deploy.mode == "none" {
        return Ok(format!("已合并 {} 条（站点没有配置部署）{skip_note}", merged.len()));
    }
    let ids_merged: Vec<&str> = merged.iter().map(|(i, _)| i.id.as_str()).collect();
    let ride = riders(ctx, site, &ids_merged, job);
    let spec = with_riders(site, merged.iter().map(|(i, _)| spec_for(site, i, false)).reduce(join_specs).unwrap_or_default(), &ride);
    let last = merged.last().map(|(_, sha)| sha.clone()).unwrap_or_default();
    let others: Vec<QueueItem> = merged.iter().skip(1).map(|(i, _)| i.clone()).chain(ride.iter().cloned()).collect();
    match ship(ctx, site, job, spec, &last, "manual").await.map_err(|e| undelivered(site, &merged[0].0, &others, e)) {
        Ok(sh) => {
            for (i, _) in &merged {
                record_shipped(ctx, site, &i.id, &sh)?;
                live_new_pages(ctx, site, &i.id, job).await;
            }
            for r in &ride {
                record_shipped(ctx, site, &r.id, &sh)?;
            }
            Ok(format!("{} 条已上线{}{}{skip_note}", merged.len(), if sh.url.is_empty() { String::new() } else { format!(" {}", sh.url) }, ride_note(&ride)))
        }
        Err(e) if e.starts_with(crate::site_verify::HARD_PREFIX) => {
            let why = e.trim_start_matches(crate::site_verify::HARD_PREFIX).to_string();
            job.line(&format!("线上验收没通过（{why}），把这次合并的 {} 条全部回退", merged.len()));
            let mut last_revert = String::new();
            for (i, _) in merged.iter().rev() {
                let cur = site_ops::load_queue(&site_dir).into_iter().find(|x| x.id == i.id).unwrap_or_else(|| i.clone());
                match revert_item(ctx, site, job, &cur).await {
                    Ok(sha) => last_revert = sha,
                    Err(re) => {
                        pause_site(ctx, site, &format!("自动回滚失败：{re}"));
                        ctx.notify(&format!("{} · 回滚失败，已暂停托管", site.name), &i.opp.title);
                        return Err(format!("{e}；自动回滚也失败了：{re}。已暂停这个站点的托管，请尽快检查线上"));
                    }
                }
            }
            let spec = merged.iter().map(|(i, _)| spec_for(site, i, true)).reduce(join_specs).unwrap_or_default();
            if let Err(re) = ship(ctx, site, job, spec, &last_revert, "rollback").await {
                pause_site(ctx, site, &format!("回退后重新上线失败：{re}"));
                return Err(format!("{e}；回退后重新上线也失败了：{re}。已暂停这个站点的托管，请尽快检查线上"));
            }
            push_local(site, job).await;
            // 一起上线失败算一次：每类改动只判一次降档，而且在给这批条目记回滚次数之前判
            // （不然同一批里两条同类的，第二条会把第一条刚记的算成「之前又失败过一次」）
            let mut kinds: Vec<&str> = merged.iter().map(|(i, _)| i.opp.change.as_str()).collect();
            kinds.sort_unstable();
            kinds.dedup();
            for k in kinds {
                downgrade_if_repeated(ctx, site, k);
            }
            for (i, _) in &merged {
                log_item(ctx, site, "rolled_back", i, &format!("一起上线后验收没通过（{why}），已全部回退"));
                let _ = site_ops::update_item(&site_dir, &i.id, now(), |x| {
                    x.status = "failed".into();
                    x.verify_rollbacks += 1;
                    x.retry_note = why.clone();
                    x.note = format!("和其它 {} 条一起上线后验收没通过（{why}），已全部回退。可以「让 AI 重新改」，AI 会拿到失败原因；也可以一条一条单独上线，看是哪一条的问题。", merged.len() - 1);
                });
            }
            ctx.emit_queue(&site.id);
            ctx.notify(&format!("{} · 上线后验收没通过，已回滚", site.name), &format!("一起上线的 {} 条改动", merged.len()));
            Err(format!("{e}。已把这次合并的 {} 条全部回退", merged.len()))
        }
        Err(e) => {
            mark_unshipped(ctx, site, &merged.iter().map(|(i, _)| i.id.as_str()).collect::<Vec<_>>(), &e);
            let stuck: Vec<QueueItem> = merged.iter().map(|(i, _)| i.clone()).chain(ride.iter().cloned()).collect();
            match repair_main(ctx, site, job, &stuck, &e).await {
                Some(m) if merged.iter().all(|(i, _)| shipped_now(ctx, site, &i.id)) => Ok(format!("{} 条上线时卡在本地的检查上（{}）；{m}{skip_note}", merged.len(), brief(&e))),
                Some(m) => Err(format!("{e}；{m}")),
                None => Err(e),
            }
        }
    }
}

/// 几条改动一起上线：验收的页面、新页面、文字片段合在一起查。
fn join_specs(mut a: crate::site_verify::Spec, b: crate::site_verify::Spec) -> crate::site_verify::Spec {
    for (to, from) in [(&mut a.pages, b.pages), (&mut a.primary, b.primary), (&mut a.new_pages, b.new_pages), (&mut a.snippets, b.snippets), (&mut a.reviewed, b.reviewed)] {
        for x in from {
            if !to.contains(&x) {
                to.push(x);
            }
        }
    }
    a
}

/// 待你确认的条目里，哪些合不进主分支（AI 改的时候主分支后来又有了改动、改到同几处）。
/// 只看本地来源的站点：用 git merge-tree 在内存里试合并，不动文件夹；GitHub 来源由 PR 自己显示能不能合。
pub async fn conflicting(site: &Site, site_dir: &Path) -> Vec<String> {
    if site.source != "local" {
        return Vec::new();
    }
    let Ok(main) = crate::site_git::code_dir(site, None) else { return Vec::new() };
    let mut out = Vec::new();
    for i in site_ops::load_queue(site_dir).into_iter().filter(|i| i.status == "proposed" && !i.branch.is_empty()) {
        // 退出码 1＝有冲突；其它错误（git 太旧、分支没了）不算冲突，照常让你确认
        if let Ok(r) = crate::site_git::git(&main, &["merge-tree", "--write-tree", "--name-only", &site.default_branch, &i.branch], "").await {
            if !r.ok && r.stderr.is_empty() {
                out.push(i.id);
            }
        }
    }
    out
}

/// 合并上线以后，处理剩下合不进主分支的待确认改动（不用你一条条点「让 AI 在最新代码上重改」）：
/// 先试不花钱的——把这版改动用 git 接到最新的主分支上，接上了就重新检查；接不上再交给 AI，
/// 带着上一版的改动在最新代码上重做（比整条从头改省）。处理完照常按规则上线或等你确认。
/// 处理过程中又有改动上线、让别的条目冲突，会接着处理；每条一次作业里最多处理一次。
/// `only`：你在某一条上点了「让 AI 在最新代码上重改」，只处理这一条。
async fn resolve(ctx: &Ctx, site: &Site, job: &Job, only: Option<&str>) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let mut tried: Vec<String> = Vec::new();
    let (mut rebased, mut redone, mut failed) = (0, 0, 0);
    loop {
        let ids: Vec<String> = match only {
            Some(id) => vec![id.to_string()],
            None => conflicting(site, &site_dir).await,
        };
        let Some(id) = ids.into_iter().find(|id| !tried.contains(id)) else { break };
        tried.push(id.clone());
        if job.canceled() {
            break;
        }
        let Some(item) = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == id && matches!(i.status.as_str(), "proposed" | "failed") && !i.branch.is_empty()) else { continue };
        job.line(&format!("—— 「{}」放到最新代码上 ——", item.opp.title));
        job.reset_from("rebase");
        job.step("rebase", "running", &item.opp.title);
        match rebase_item(ctx, site, job, &item).await {
            Ok(()) => {
                job.step("rebase", "ok", "接上了，不用 AI");
                job.line("用 git 接到最新代码上了，重新检查");
                rebased += 1;
                if let Err(e) = recheck(ctx, site, job, &id).await {
                    job.line(&format!("重新检查没通过：{e}"));
                    failed += 1;
                }
            }
            Err(why) => {
                job.step("rebase", "ok", "接不上，交给 AI");
                job.line(&format!("git 接不上（{why}），交给 AI 在最新代码上重做"));
                if let Some(b) = over_tokens(&budget(site, &site_dir, &ctx.state().convos)) {
                    job.line(&format!("{b}，先不交给 AI，留着等你处理"));
                    break;
                }
                let replay = item_diff(site, &item).await;
                site_ops::update_item(&site_dir, &id, now(), |i| {
                    i.status = "open".into();
                    i.note.clear();
                    i.verdict.clear();
                    i.replay = replay.clone();
                })?;
                ctx.emit_queue(&site.id);
                match work_one(ctx, site, job, &id).await {
                    Ok(_) => redone += 1,
                    Err(e) => {
                        job.line(&format!("AI 重做没成功：{e}"));
                        failed += 1;
                    }
                }
            }
        }
        ctx.emit_queue(&site.id);
    }
    if tried.is_empty() {
        return Ok("没有合不进去的改动".into());
    }
    let mut parts = Vec::new();
    if rebased > 0 {
        parts.push(format!("{rebased} 条直接接到了最新代码上"));
    }
    if redone > 0 {
        parts.push(format!("{redone} 条让 AI 在最新代码上重做了"));
    }
    if failed > 0 {
        parts.push(format!("{failed} 条没处理成，留给你"));
    }
    if parts.is_empty() {
        parts.push("没处理成，留给你".into());
    }
    Ok(format!("合不进主分支的改动：{}", parts.join("，")))
}

/// 用 git 把一条改动接到最新的主分支上（rebase）；接不上就恢复原样，返回原因。成功后更新基准提交。
async fn rebase_item(ctx: &Ctx, site: &Site, job: &Job, item: &QueueItem) -> Result<(), String> {
    let site_dir = ctx.site_dir(&site.id);
    let cb = code_base(ctx, site, job).await?;
    let wt = crate::sites::build_root(&site_dir).join("work").join(&item.id);
    if !wt.is_dir() {
        crate::site_git::reattach_worktree(&cb.main, &wt, &item.branch).await?;
    }
    // 构建会重写生成的数据文件、弄脏工作树：只有这些就还原，别的改动才算没提交
    if !settle_build_outputs(site, &wt).await {
        return Err("工作目录里有没提交的改动".into());
    }
    let base = crate::site_git::git_ok(&cb.main, &["rev-parse", &site.default_branch], "").await?.trim().to_string();
    let mut args: Vec<String> = crate::site_git::identity_flags(&wt).await;
    args.extend(["rebase", "--quiet", base.as_str()].map(String::from));
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(e) = crate::site_git::git_ok(&wt, &argv, "").await {
        let _ = crate::site_git::git(&wt, &["rebase", "--abort"], "").await;
        return Err(if e.contains("CONFLICT") || e.contains("conflict") { "改到了同一处".into() } else { e.lines().next().unwrap_or("").to_string() });
    }
    let head = crate::site_git::head_sha(&wt).await;
    site_ops::update_item(&site_dir, &item.id, now(), |i| {
        i.base_sha = base.clone();
        i.head_sha = head.clone();
    })?;
    Ok(())
}

/// 一条改动相对它的基准提交的 diff（给 AI 重做时参考），太长就截断。
async fn item_diff(site: &Site, item: &QueueItem) -> String {
    let Ok(main) = crate::site_git::code_dir(site, None) else { return String::new() };
    let base = if item.base_sha.is_empty() { site.default_branch.clone() } else { item.base_sha.clone() };
    let d = crate::site_git::git_ok(&main, &["diff", "--unified=2", &base, &item.branch], "").await.unwrap_or_default();
    if d.chars().count() > 8000 {
        format!("{}\n…（后面还有，太长截断了）", d.chars().take(8000).collect::<String>())
    } else {
        d
    }
}

/// 驳回：关掉 PR / 删掉本地分支，并记住这个机会不再提。
pub async fn dismiss(ctx: &Ctx, site: &Site, item_id: &str) -> Result<(), String> {
    let site_dir = ctx.site_dir(&site.id);
    let item = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item_id).ok_or("这条机会不存在")?;
    if matches!(item.status.as_str(), "working" | "merged" | "deployed") {
        return Err("正在处理或已合并的改动不能驳回（已上线的请用回滚）".into());
    }
    if !item.branch.is_empty() {
        let st = ctx.state();
        if site.source == "github" {
            if let Ok(gh) = st.conns.get(&site.gh_conn_id) {
                if let Ok(token) = crate::keychain::get_key(&gh.id) {
                    if item.pr_number > 0 {
                        let _ = crate::site_github::comment(&token, &site.repo, item.pr_number, "Dismissed in Cligc Pilot.").await;
                        let _ = crate::site_github::close_pr(&token, &site.repo, item.pr_number).await;
                    }
                    if let Ok(main) = crate::github::repo_dir(&gh.skill_dir, &site.repo) {
                        crate::site_git::remove_worktree(&main, &crate::sites::build_root(&site_dir).join("work").join(&item.id)).await;
                        let _ = crate::site_git::git(&main, &["branch", "-D", &item.branch], "").await;
                    }
                }
            }
        } else if let Ok(main) = crate::site_git::code_dir(site, None) {
            crate::site_git::remove_worktree(&main, &crate::sites::build_root(&site_dir).join("work").join(&item.id)).await;
            let _ = crate::site_git::git(&main, &["branch", "-D", &item.branch], "").await;
        }
    }
    site_ops::update_item(&site_dir, item_id, now(), |i| i.status = "dismissed".into())?;
    ctx.emit_queue(&site.id);
    Ok(())
}

/// 回滚：回退那次合并提交（独立提交）并重新上线。
pub async fn rollback(ctx: &Ctx, site: &Site, job: &Job, item_id: &str) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let item = site_ops::load_queue(&site_dir).into_iter().find(|i| i.id == item_id).ok_or("这条改动不存在")?;
    // 写进线上数据库的正文：没有合并提交可回退，把写入前存下的原文写回去
    if item.status == "deployed" && item.merge_sha.is_empty() && item.content_applied_at > 0 {
        let cs = crate::content_skill::active(&site_dir).ok_or("这个站点的内容技能没有确认，写不回原文")?;
        let repo = crate::site_git::code_dir(site, None)?;
        job.step("revert", "running", "写回原文");
        let n = restore_docs(&cs, &repo, &doc_backup_dir(&site_dir, item_id), job).await.inspect_err(|e| job.step("revert", "failed", e))?;
        job.step("revert", "ok", &format!("{n} 份"));
        site_ops::update_item(&site_dir, item_id, now(), |i| {
            i.status = "rolled_back".into();
            i.rolled_back_at = now();
            i.note = format!("已把 {n} 份原文写回线上");
        })?;
        ctx.emit_queue(&site.id);
        return Ok(format!("已把 {n} 份原文写回线上"));
    }
    if !matches!(item.status.as_str(), "merged" | "deployed") || item.merge_sha.is_empty() {
        return Err("只有已合并的改动可以回滚".into());
    }
    let revert_sha = revert_item(ctx, site, job, &item).await?;
    let local = site.source != "github";
    if site.deploy.mode != "none" {
        match ship(ctx, site, job, spec_for(site, &item, true), &revert_sha, "rollback").await {
            Err(e) if e.starts_with(crate::site_verify::DOMAIN_TAKEN) => {
                push_local(site, job).await;
                return Ok(format!("已回滚并上传到 Cloudflare 项目。{e}"));
            }
            // 回退后的代码构建不过（比如后来的改动链到了这次新加的页面）：线上没动，把本地的回退提交撤掉，
            // 不然主分支一直构建不过，之后每次上线都失败
            Err(e) if local && stopped_before_upload(&e) => {
                let main = crate::site_git::code_dir(site, None)?;
                if crate::site_git::head_sha(&main).await == revert_sha {
                    let _ = crate::site_git::git(&main, &["reset", "-q", "--hard", "HEAD~1"], "").await;
                    job.line("回退后的代码构建不过，线上没动；已撤掉本地的回退提交，主分支恢复原样");
                }
                let site_dir = ctx.site_dir(&site.id);
                let _ = site_ops::update_item(&site_dir, item_id, now(), |i| {
                    i.status = item.status.clone();
                    i.note = item.note.clone();
                });
                ctx.emit_queue(&site.id);
                return Err(e);
            }
            r => {
                r?;
            }
        }
    }
    push_local(site, job).await;
    Ok("已回滚并重新上线".into())
}

/// 回退一条已合并改动的合并提交（独立提交），标记为已回滚；不上线，调用方负责上线。
async fn revert_item(ctx: &Ctx, site: &Site, job: &Job, item: &QueueItem) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let item_id = item.id.as_str();
    job.step("revert", "running", item.merge_sha.get(..7).unwrap_or(""));
    let revert_sha = match site.source.as_str() {
        "github" => {
            let cb = code_base(ctx, site, job).await?;
            let short: String = item.id.chars().take(6).collect();
            let branch = format!("pilot/revert-{short}");
            let wt = crate::sites::build_root(&site_dir).join("work").join(format!("revert-{short}"));
            crate::site_git::worktree_at(&cb.main, &wt, &cb.base_ref, Some(&branch)).await?;
            crate::site_git::git_commit_ok(&wt, &["revert", "--no-edit", &item.merge_sha]).await?;
            crate::site_git::git_ok(&wt, &["push", "--force", "-u", "origin", &branch], &cb.token).await?;
            let title = format!("Revert: ops: improve {}", path_of(&item.opp.page));
            let pr = crate::site_github::create_pr(&cb.token, &site.repo, &branch, &site.default_branch, &title, "Rollback requested in Cligc Pilot.").await?;
            let sha = crate::site_github::merge_pr(&cb.token, &site.repo, pr.number, &title).await?;
            crate::site_git::remove_worktree(&cb.main, &wt).await;
            let _ = crate::site_git::git(&cb.main, &["branch", "-D", &branch], "").await;
            sha
        }
        _ => {
            let main = crate::site_git::code_dir(site, None)?;
            if let Some(why) = local_not_ready(site, &main, &ctx.site_dir(&site.id)).await {
                return Err(format!("{why}。请先处理好再回滚"));
            }
            pull_latest(site, &main, job, Pull::Manual).await?;
            if let Err(e) = crate::site_git::git_commit_ok(&main, &["revert", "--no-edit", &item.merge_sha]).await {
                // 回退冲突（这些文件后来又被别的改动改过）：把主分支恢复原样，不能留着冲突标记让之后每次合并都失败
                let _ = crate::site_git::git(&main, &["revert", "--abort"], "").await;
                let _ = crate::site_git::git(&main, &["reset", "-q", "--hard", "HEAD"], "").await;
                return Err(if e.contains("CONFLICT") || e.contains("conflict") { "这些文件后来又被别的改动改过，回退会冲突，没有动主分支".into() } else { e });
            }
            // 先不推：回退后的代码要先构建上线成功（见 rollback），构建不过就撤掉这个回退提交
            crate::site_git::head_sha(&main).await
        }
    };
    job.step("revert", "ok", revert_sha.get(..7).unwrap_or(""));
    site_ops::update_item(&site_dir, item_id, now(), |i| {
        i.status = "rolled_back".into();
        i.rolled_back_at = now();
        i.note = format!("已回退（{}）", revert_sha.get(..7).unwrap_or(""));
    })?;
    ctx.emit_queue(&site.id);
    Ok(revert_sha)
}

// ---------------------------------------------------------------------------
// 体检 / 周报 / 复盘
// ---------------------------------------------------------------------------

pub fn reports_dir(site_dir: &Path) -> PathBuf {
    site_dir.join("reports")
}

fn write_report(site_dir: &Path, name: &str, body: &str) -> Result<(), String> {
    let d = reports_dir(site_dir);
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    std::fs::write(d.join(format!("{name}.md")), body).map_err(|e| e.to_string())?;
    // 同类报告只留最近 40 份（文件名是 日期-类型.md，按名字排就是按日期排）
    let kind = name.rsplit('-').next().unwrap_or("").to_string();
    let mut same: Vec<PathBuf> = std::fs::read_dir(&d).map(|r| r.flatten().map(|e| e.path()).filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(&format!("-{kind}.md")))).collect()).unwrap_or_default();
    same.sort();
    for p in same.iter().take(same.len().saturating_sub(40)) {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

async fn health(ctx: &Ctx, site: &Site, job: &Job) -> Result<String, String> {
    let st = ctx.state();
    let site_dir = ctx.site_dir(&site.id);
    refresh_data(ctx, site, job).await;
    // 构建与检查（GitHub 来源检查默认分支最新代码，本地来源检查文件夹当前状态）
    job.step("prepare", "running", "");
    let (dir, stamp) = match site.source.as_str() {
        "github" => {
            let gh = st.conns.get(&site.gh_conn_id)?;
            (crate::site_deploy::prepare_github(site, &gh, &site_dir, job).await?, Some(site_dir.join("install.stamp")))
        }
        _ => (crate::site_git::code_dir(site, None)?, None),
    };
    job.step("prepare", "ok", "");
    let mut built = crate::site_deploy::build_and_check(site, &dir, stamp.as_deref(), job).await;
    // 没过先等一分钟再试一次：体检没过站点就停派 AI 任务，一次网络不通（cpsbee 12-01 16:00 构建要经代理取东西，
    // 同一时刻 Search Console、Bing 也都连不上）不该让站点停一整天
    if built.is_err() && !job.canceled() {
        job.line("构建或检查没过：等一分钟再试一次，一时连不上网这类偶发问题不算站点坏了");
        tokio::time::sleep(Duration::from_secs(60)).await;
        if !job.canceled() {
            built = crate::site_deploy::build_and_check(site, &dir, stamp.as_deref(), job).await;
        }
    }
    // 刚构建完：页面体检（结构化数据、图片）顺手用这份产物重查，别拿一周前的报告出任务
    if let Ok(b) = &built {
        let closed = crate::page_audit::refresh(site, &site_dir, b.out.clone()).await;
        if closed > 0 {
            job.line(&format!("重新体检后，{closed} 条结构化数据 / 图片任务清单里的页面已经没有问题了，标为完成"));
            ctx.emit_queue(&site.id);
        }
    }
    job.step("report", "running", "");
    let opps = site_ops::opportunities(site, &site_dir);
    let tech: Vec<&Opportunity> = opps.iter().filter(|o| o.change == "technical").collect();
    let meta = crate::site_data::load_meta(&site_dir);
    let mut md = format!("# {} 站点体检 · {}\n\n", site.name, today());
    md.push_str(&format!("## 构建与检查\n\n{}\n\n", match &built {
        Ok(b) => format!("通过。产物 {} 个页面。", crate::site_deploy::build_manifest(&b.out).len()),
        Err(e) => format!("**没通过**：{}", e.lines().next().unwrap_or("")),
    }));
    md.push_str("## 数据源\n\n");
    for (l, m, on) in [("Search Console", &meta.gsc, !site.data.gsc_site.is_empty()), ("GA4", &meta.ga4, !site.data.ga4_property.is_empty()), ("Bing", &meta.bing, !site.data.bing_site.is_empty())] {
        if on {
            md.push_str(&format!("- {l}：{}\n", if m.error.is_empty() { format!("正常（截至 {}）", m.end) } else { format!("出错：{}", m.error) }));
        }
    }
    md.push_str("\n## 技术问题\n\n");
    if tech.is_empty() {
        md.push_str("没有发现抓取错误或 sitemap 报错。\n");
    }
    for o in &tech {
        md.push_str(&format!("- {}：{}\n", o.title, o.evidence));
    }
    let sm: serde_json::Value = crate::site_data::read_json(&crate::site_data::cache_dir(&site_dir), "gsc_sitemaps.json");
    if let Some(arr) = sm.as_array() {
        md.push_str("\n## Sitemap\n\n");
        for s in arr {
            md.push_str(&format!(
                "- {}：上次读取 {}，错误 {}、警告 {}\n",
                s["path"].as_str().unwrap_or(""),
                s["lastDownloaded"].as_str().unwrap_or("—"),
                s["errors"].as_str().unwrap_or("0"),
                s["warnings"].as_str().unwrap_or("0")
            ));
        }
    }
    write_report(&site_dir, &format!("{}-health", today()), &md)?;
    let added = site_ops::enqueue(&site_dir, &tech.into_iter().cloned().collect::<Vec<_>>(), now(), COOLDOWN)?;
    // 仓库自带的内容技能（正文在线上数据库里的站点）：技能有变化就重新识别，见 content_skill
    if site.source == "local" {
        if let Ok(((brain, model), _)) = models_for(site, &st.data_dir) {
            if let Some(l) = crate::content_skill::refresh(&site_dir, &st.data_dir, &dir, &brain, &model, false).await {
                job.line(&l);
            }
        }
    }
    job.step("report", "ok", "");
    match built {
        Ok(_) => Ok(format!("体检完成，新增 {} 个技术问题", added.len())),
        Err(e) => Err(format!("构建或检查没通过：{}", e.lines().next().unwrap_or(""))),
    }
}

fn fmt_delta(cur: f64, prev: f64) -> String {
    if prev <= 0.0 {
        return "—".into();
    }
    let d = (cur - prev) / prev * 100.0;
    format!("{}{d:.0}%", if d > 0.0 { "+" } else { "" })
}

async fn report(ctx: &Ctx, site: &Site, job: &Job) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    refresh_data(ctx, site, job).await;
    job.step("report", "running", "");
    let d = crate::site_data::dashboard(&site_dir);
    let mut md = format!("# {} 周报 · {}\n\n", site.name, today());
    if !site.data.gsc_site.is_empty() {
        md.push_str(&format!(
            "## Google 搜索（{} ~ {}，对比前 28 天）\n\n| 指标 | 数值 | 变化 |\n|---|---|---|\n| 点击 | {:.0} | {} |\n| 展现 | {:.0} | {} |\n| 点击率 | {:.2}% | {} |\n| 平均排名 | {:.1} | {} |\n\n",
            d.meta.gsc.start, d.meta.gsc.end,
            d.gsc_totals.clicks, fmt_delta(d.gsc_totals.clicks, d.gsc_prev_totals.clicks),
            d.gsc_totals.impressions, fmt_delta(d.gsc_totals.impressions, d.gsc_prev_totals.impressions),
            d.gsc_totals.ctr * 100.0, fmt_delta(d.gsc_totals.ctr, d.gsc_prev_totals.ctr),
            d.gsc_totals.position, fmt_delta(d.gsc_prev_totals.position, d.gsc_totals.position),
        ));
        let mut movers: Vec<&crate::site_data::Compared> = d.gsc_pages.iter().filter(|p| p.prev_clicks > 0.0 || p.row.clicks > 0.0).collect();
        movers.sort_by(|a, b| (b.row.clicks - b.prev_clicks).abs().total_cmp(&(a.row.clicks - a.prev_clicks).abs()));
        if !movers.is_empty() {
            md.push_str("### 变化最大的页面\n\n");
            for p in movers.iter().take(8) {
                md.push_str(&format!("- {}：点击 {:.0} → {:.0}\n", path_of(&p.row.key), p.prev_clicks, p.row.clicks));
            }
            md.push('\n');
        }
        md.push_str("### 头部查询词\n\n");
        for q in d.gsc_queries.iter().take(10) {
            md.push_str(&format!("- 「{}」点击 {:.0}、展现 {:.0}、排名 {:.1}\n", q.row.key, q.row.clicks, q.row.impressions, q.row.position));
        }
        md.push('\n');
    }
    if !site.data.ga4_property.is_empty() {
        md.push_str(&format!("## GA4（近 28 天）\n\n浏览量 {:.0}（{}），会话 {:.0}，用户 {:.0}。\n\n", d.ga4_totals.views, fmt_delta(d.ga4_totals.views, d.ga4_prev_views), d.ga4_totals.sessions, d.ga4_totals.users));
        let ev: Vec<&crate::site_data::EventRow> = d.ga4_events.iter().filter(|e| e.dim.is_empty() && !["page_view", "session_start", "first_visit", "user_engagement", "scroll"].contains(&e.event.as_str())).collect();
        if !ev.is_empty() {
            md.push_str("转化事件：");
            md.push_str(&ev.iter().map(|e| format!("{} {:.0} 次", e.event, e.count)).collect::<Vec<_>>().join("，"));
            md.push_str("\n\n");
        }
    }
    if !site.data.bing_site.is_empty() {
        md.push_str(&format!("## Bing（近 28 天）\n\n点击 {:.0}，展现 {:.0}。\n\n", d.bing_totals.clicks, d.bing_totals.impressions));
    }
    let q = site_ops::load_queue(&site_dir);
    let week = now().saturating_sub(7 * DAY);
    let recent: Vec<&QueueItem> = q.iter().filter(|i| i.updated_at >= week && i.status != "open").collect();
    md.push_str("## 本周运营\n\n");
    if recent.is_empty() {
        md.push_str("本周没有处理运营任务。\n");
    }
    for i in &recent {
        let st = match i.status.as_str() {
            "proposed" => "待确认",
            "deployed" => if i.auto { "已自动上线" } else { "已上线" },
            "merged" => "已合并",
            "dismissed" => "已驳回",
            "rolled_back" => "已回滚",
            "failed" => "失败",
            "done" => "已处理",
            _ => "处理中",
        };
        md.push_str(&format!("- [{st}] {}{}\n", i.opp.title, if i.review.is_empty() { String::new() } else { format!("（复盘：{}）", i.review_note) }));
    }
    let open = q.iter().filter(|i| i.status == "open").count();
    md.push_str(&format!("\n待处理机会 {open} 个；当前机会 {} 个。\n", d.opportunities.len()));
    write_report(&site_dir, &format!("{}-weekly", today()), &md)?;
    job.step("report", "ok", "");
    Ok("周报已生成".into())
}

/// 复盘的输入：这条改动上线时和 4 周后的数据。
pub struct ReviewInput<'a> {
    /// 看哪个指标：ctr / position / impressions / clicks / health
    pub metric: &'a str,
    /// 新页面（上线时还没有数据）
    pub is_new: bool,
    pub page_before: &'a crate::site_data::Row,
    pub page_after: &'a crate::site_data::Row,
    /// 目标查询词在这个页面上的表现（AI 写了预期查询词、两头都有数据时才用）
    pub query: &'a str,
    pub query_before: Option<&'a crate::site_data::Row>,
    pub query_after: Option<&'a crate::site_data::Row>,
    /// 全站近 28 天：扣掉整体变化（全站都跌时，单个页面跌得少不算改动的错）
    pub site_before: Option<&'a crate::site_data::Row>,
    pub site_after: &'a crate::site_data::Row,
    /// Google 和 Bing 合计的点击 [上线时, 现在]：(这一页, 站里其它页面)。早先上线的没有记，只能看 Google
    pub clicks: Option<[(f64, f64); 2]>,
    /// 新页面 4 周内带来展现的查询词个数
    pub new_queries: usize,
}

fn rel(a: f64, b: f64) -> f64 {
    if b > 0.0 {
        (a - b) / b
    } else if a > 0.0 {
        1.0
    } else {
        0.0
    }
}

fn pct(v: f64) -> String {
    // 取整后是 0 的写「持平」，不出现「-0%」「+0%」
    let p = (v * 100.0).round();
    if p == 0.0 { "持平".into() } else { format!("{}{p:.0}%", if p > 0.0 { "+" } else { "" }) }
}

/// 点击明显掉了：返回按站里其它页面的走势本来该有的点击。
/// 至少跌 15%，而且超出正常波动（两倍标准差：10 次要掉到 3 次以下，20 次掉到 11 次，100 次掉到 80 次），
/// 不然 5 → 4、14 → 9 这种波动也会被当成下跌而回滚。改动前不到 10 次点击的看不出来
fn click_drop([before, after]: [(f64, f64); 2]) -> Option<f64> {
    if before.0 < 10.0 {
        return None;
    }
    // 其它页面也在跌才往下调；其它页面太少点击时走势不可信
    let trend = if before.1 >= 10.0 { (after.1 / before.1).min(1.0) } else { 1.0 };
    let usual = before.0 * trend;
    (usual - after.0 >= (usual * 0.15).max(2.0 * usual.sqrt())).then_some(usual)
}

/// 按这条改动的预期指标复盘，返回（结论 positive / neutral / negative，给人看的说明）。
/// 底线：页面点击扣掉站里其它页面的变化后明显下跌（见 `click_drop`），不管看什么都是负面。
pub fn judge_expect(r: &ReviewInput) -> (&'static str, String) {
    let site_clicks = r.site_before.map(|s| rel(r.site_after.clicks, s.clicks)).unwrap_or(0.0);
    let site_impr = r.site_before.map(|s| rel(r.site_after.impressions, s.impressions)).unwrap_or(0.0);
    let site_note = if r.site_before.is_some() { format!("；全站点击同期 {}", pct(site_clicks)) } else { String::new() };
    let (pb, pa) = (r.page_before, r.page_after);
    if r.is_new {
        let n = format!("新页面 4 周：展现 {:.0}、点击 {:.0}、{} 个查询词", pa.impressions, pa.clicks, r.new_queries);
        return if pa.impressions >= 30.0 { ("positive", format!("看展现：{n}，已经被搜到")) } else if pa.impressions > 0.0 { ("neutral", format!("看展现：{n}，被搜到的还很少")) } else { ("neutral", "看展现：新页面 4 周内还没有搜索展现（新页面通常要更久，下次复盘再看）".into()) };
    }
    let (clicks, from) = match r.clicks {
        Some(c) => (c, "Google 和 Bing 合计"),
        None => {
            let site = r.site_before.map_or((0.0, 0.0), |s| (s.clicks, r.site_after.clicks));
            ([(pb.clicks, site.0 - pb.clicks), (pa.clicks, site.1 - pa.clicks)], "Google")
        }
    };
    // 整站一次点击都没有了：多半是数据断了，不当成这次改坏的
    if let Some(usual) = click_drop(clicks).filter(|_| clicks[1].0 + clicks[1].1 > 0.0) {
        return ("negative", format!("{from}点击 {:.0} → {:.0}，按站里其它页面的走势应该有 {usual:.0} 次，明显下跌", clicks[0].0, clicks[1].0));
    }
    if r.metric == "health" {
        return ("neutral", format!("看体检：技术修复不按搜索流量判断，体检里这个问题没再出现就算修好（点击 {:.0} → {:.0}）", pb.clicks, pa.clicks));
    }
    if let (Some([b, a]), true) = (r.clicks, pb.impressions == 0.0) {
        let up = a.0 - b.0 >= (b.0 * 0.15).max(2.0 * b.0.sqrt());
        return (if up { "positive" } else { "neutral" }, format!("上线时在 Google 还没有展现，看 Google 和 Bing 合计点击：{:.0} → {:.0}", b.0, a.0));
    }
    let (b, a, label) = match (r.query_before, r.query_after) {
        (Some(qb), Some(qa)) if !r.query.is_empty() => (qb, qa, format!("查询词「{}」", r.query)),
        _ => (pb, pa, "页面".to_string()),
    };
    if b.impressions < 30.0 && a.impressions < 30.0 {
        return ("neutral", format!("{label}的数据太少，还判断不了（展现 {:.0} → {:.0}）", b.impressions, a.impressions));
    }
    let (good, note) = match r.metric {
        "ctr" => (rel(a.ctr, b.ctr) >= 0.10, format!("看{label}点击率：{:.1}% → {:.1}%", b.ctr * 100.0, a.ctr * 100.0)),
        "position" => (b.position > 0.0 && a.position > 0.0 && b.position - a.position >= 1.0, format!("看{label}排名：{:.1} → {:.1}", b.position, a.position)),
        "impressions" => (rel(a.impressions, b.impressions) - site_impr >= 0.15, format!("看{label}展现：{:.0} → {:.0}（全站同期 {}）", b.impressions, a.impressions, pct(site_impr))),
        _ => (rel(a.clicks, b.clicks) - site_clicks >= 0.10, format!("看{label}点击：{:.0} → {:.0}，扣掉全站变化后 {}", b.clicks, a.clicks, pct(rel(a.clicks, b.clicks) - site_clicks))),
    };
    (if good { "positive" } else { "neutral" }, format!("{note}{site_note}"))
}

async fn review(ctx: &Ctx, site: &Site, job: &Job) -> Result<String, String> {
    let st = ctx.state();
    let site_dir = ctx.site_dir(&site.id);
    refresh_data(ctx, site, job).await;
    job.step("review", "running", "");
    let cache = crate::site_data::cache_dir(&site_dir);
    let rows: Vec<crate::site_data::Row> = crate::site_data::read_json(&cache, "gsc_pages.json");
    let by_page: HashMap<&str, &crate::site_data::Row> = rows.iter().map(|r| (r.key.as_str(), r)).collect();
    let qp: Vec<crate::site_data::Row> = crate::site_data::read_json(&cache, "gsc_query_page.json");
    let site_after = site_snapshot(&site_dir);
    let search = crate::page_guard::Search::load(&site_dir, &site.domain);
    let queue = site_ops::load_queue(&site_dir);
    let t = now();
    // 上线满 28 天（近 28 天窗口全部落在上线之后）才复盘；60 天后不再补。新页面上线时没有数据，也复盘。
    let items: Vec<QueueItem> = site_ops::load_queue(&site_dir)
        .into_iter()
        .filter(|i| i.status == "deployed" && i.review.is_empty() && (crate::page_guard::had_data(i) || !i.new_pages.is_empty() || i.opp.change == "new_content") && t.saturating_sub(i.deployed_at) >= 28 * DAY + 3 * DAY && t.saturating_sub(i.deployed_at) <= 60 * DAY)
        .collect();
    let mut state = load_state(&site_dir);
    let mut lines = Vec::new();
    let mut facts = Vec::new();
    let mut downgraded = site.ops.downgraded.clone();
    let mut downgraded_stamp = false;
    for i in &items {
        // 新页面按「有没有被搜到」判，不按点击涨跌；写新内容的任务就算填了已有页面网址也算新页面
        let is_new = !crate::page_guard::had_data(i) || !i.new_pages.is_empty() || i.opp.change == "new_content";
        let page = if i.opp.page.starts_with("https://") { i.opp.page.clone() } else { i.new_pages.first().cloned().unwrap_or_default() };
        let before = i.before.clone().unwrap_or_default();
        let after = by_page.get(page.as_str()).map(|r| (*r).clone()).unwrap_or_default();
        let query = i.opp.expect_query.trim().to_string();
        let query_after = qp.iter().find(|r| !query.is_empty() && r.key.eq_ignore_ascii_case(&query) && r.key2 == page).cloned();
        let metric = if i.opp.expect_metric.is_empty() { crate::managed::default_metric_for(&i.opp.change).to_string() } else { i.opp.expect_metric.clone() };
        let (verdict, note) = judge_expect(&ReviewInput {
            metric: &metric,
            is_new,
            page_before: &before,
            page_after: &after,
            query: &query,
            query_before: i.before_query.as_ref(),
            query_after: query_after.as_ref(),
            site_before: i.before_site.as_ref(),
            site_after: &site_after,
            clicks: i.before_clicks.as_ref().map(|b| crate::page_guard::both(b, &search.clicks(&page)).unwrap_or_default()),
            new_queries: qp.iter().filter(|r| r.key2 == page).count(),
        });
        // 前后一个月里这一页还改过别的，分不清是哪次的：不回滚、不算到这一类改动头上
        let blame = verdict != "negative" || crate::page_guard::to_blame(i, &queue);
        let note = if blame { note } else { format!("{note}；这一页前后 28 天还有别的改动，分不清是哪次造成的，没有自动回滚") };
        let note = if i.opp.expect_note.is_empty() { note } else { format!("{note}（预期：{}）", i.opp.expect_note) };
        facts.push(format!("- {}｜{}｜{}", i.opp.title, match verdict { "positive" => "有效", "negative" => "负面", _ => "持平" }, note));
        // 降档按任务的改动类型记（和自动上线判定用的是同一套词：meta / content / new_content…）
        let kind = i.opp.change.clone();
        let neg = state.negatives.entry(kind.clone()).or_insert(0);
        if verdict == "negative" && blame {
            *neg += 1;
            if *neg >= 2 && !kind.is_empty() && !downgraded.contains(&kind) {
                downgraded.push(kind.clone());
                downgraded_stamp = true;
                lines.push(format!("「{}」类改动连续负面，已在该站自动降到第 3 档", crate::site_ops::kind_label(&kind)));
            }
        } else if verdict != "negative" {
            *neg = 0;
        }
        site_ops::update_item(&site_dir, &i.id, t, |x| {
            x.review = verdict.into();
            x.review_note = note.clone();
            x.review_metric = metric.clone();
            x.after = Some(after.clone());
        })?;
        lines.push(format!("{}：{}（{note}）", i.opp.title, match verdict { "positive" => "正面", "negative" => "负面", _ => "持平" }));
        // 全托管：效果负面的自动改动直接回滚，并记一笔。
        // 新页面不自动回滚：回滚等于把已经收录的页面删掉（404、没有跳转），比流量没涨糟得多
        if verdict == "negative" && blame && site.ops.level >= 5 && i.auto && !is_new {
            match rollback(ctx, site, job, &i.id).await {
                Ok(_) => log_item(ctx, site, "rolled_back", i, &format!("效果复盘负面（{note}），已自动回滚")),
                Err(e) => log_item(ctx, site, "failed", i, &format!("效果负面，自动回滚失败：{e}")),
            }
        }
    }
    save_state(&site_dir, &state);
    if downgraded != site.ops.downgraded {
        st.sites.update(&site.id, t, |s| {
            s.ops.downgraded = downgraded.clone();
            if downgraded_stamp {
                s.ops.downgraded_at = now();
            }
            Ok(())
        })?;
    }
    if !lines.is_empty() {
        let mut md = format!("# {} 效果复盘 · {}\n\n{}\n", site.name, today(), lines.iter().map(|l| format!("- {l}")).collect::<Vec<_>>().join("\n"));
        // 结论由 Pilot 按数据算；AI 只帮着解释原因（不改结论）
        if !facts.is_empty() {
            if let Some(why) = explain_review(ctx, site, &facts, &site_after).await {
                md.push_str(&format!("\n## 原因分析\n\n{why}\n"));
            }
        }
        write_report(&site_dir, &format!("{}-review", today()), &md)?;
    }
    job.step("review", "ok", &format!("复盘 {} 条", items.len()));
    Ok(format!("复盘 {} 条改动", items.len()))
}

/// 让 AI 解释这批复盘结果的原因（全站趋势、季节、算法更新、页面本身）。结论不变，失败就不写。
async fn explain_review(ctx: &Ctx, site: &Site, facts: &[String], site_after: &crate::site_data::Row) -> Option<String> {
    if over_budget(&budget(site, &ctx.site_dir(&site.id), &ctx.state().convos)).is_some() {
        return None;
    }
    let msg = format!(
        "【托管运营 · 效果复盘】你是「{}」（{}）的运营负责人。下面是 Pilot 按 Search Console 数据算出的复盘结论（上线 4 周后对比；已经扣掉全站的整体变化）。结论不用改，也不用读代码。\n请用中文写几句话解释原因：哪些可能和全站趋势、季节或搜索引擎更新有关，哪些更可能是改动本身起了作用或没起作用；对「持平」和「负面」的，各给一条下一步建议。不要编造这里没有的数据。\n\n全站近 28 天：点击 {:.0}、展现 {:.0}\n{}\n",
        site.name,
        site.domain,
        site_after.clicks,
        site_after.impressions,
        facts.join("\n")
    );
    let (_, conv) = run_conversation(ctx, site, "plan", "", msg).await.ok()?;
    conv.messages.iter().rev().find(|m| m.role == "assistant" && !m.error).map(|m| m.text.trim().to_string()).filter(|t| !t.is_empty())
}

// ---------------------------------------------------------------------------
// 全托管：AI 制定计划 / 上线后检查 / 每日摘要
// ---------------------------------------------------------------------------

/// 给计划会话的数据摘要（直接写进提示，不靠工具：计划会话是只读的「计划」档）。
fn data_brief(site_dir: &Path) -> String {
    let d = crate::site_data::dashboard(site_dir);
    let mut s = String::new();
    if d.meta.gsc.fetched_at > 0 {
        s.push_str(&format!(
            "Search Console（{} ~ {}）：点击 {:.0}（前 28 天 {:.0}），展现 {:.0}，平均排名 {:.1}。\n头部查询词：\n",
            d.meta.gsc.start, d.meta.gsc.end, d.gsc_totals.clicks, d.gsc_prev_totals.clicks, d.gsc_totals.impressions, d.gsc_totals.position
        ));
        for q in d.gsc_queries.iter().take(25) {
            s.push_str(&format!("- 「{}」点击 {:.0}（前 {:.0}）展现 {:.0} 排名 {:.1}\n", q.row.key, q.row.clicks, q.prev_clicks, q.row.impressions, q.row.position));
        }
        s.push_str("头部页面：\n");
        for p in d.gsc_pages.iter().take(20) {
            s.push_str(&format!("- {} 点击 {:.0}（前 {:.0}）展现 {:.0} 排名 {:.1}\n", path_of(&p.row.key), p.row.clicks, p.prev_clicks, p.row.impressions, p.row.position));
        }
    }
    if d.meta.ga4.fetched_at > 0 {
        s.push_str(&format!("GA4（近 28 天）：浏览 {:.0}（前 28 天 {:.0}），会话 {:.0}。\n", d.ga4_totals.views, d.ga4_prev_views, d.ga4_totals.sessions));
        let ev: Vec<String> = d.ga4_events.iter().filter(|e| e.dim.is_empty() && !["page_view", "session_start", "first_visit", "user_engagement", "scroll"].contains(&e.event.as_str())).map(|e| format!("{} {:.0}", e.event, e.count)).collect();
        if !ev.is_empty() {
            s.push_str(&format!("转化事件：{}\n", ev.join("，")));
        }
    }
    if !d.opportunities.is_empty() {
        s.push_str("Pilot 规则算出的机会：\n");
        for o in d.opportunities.iter().take(12) {
            s.push_str(&format!("- [{}] {}：{}\n", crate::site_ops::kind_label(&o.change), o.title, o.evidence));
        }
    }
    if s.is_empty() {
        s.push_str("（还没有接入数据，先从站点内容本身找改进点：标题描述、内链、内容缺口、技术问题。）\n");
    }
    s
}

/// 每周：AI 当运营负责人，读数据和代码，写出本周计划；计划里的每一项进入队列，由执行层逐个处理。
async fn plan(ctx: &Ctx, site: &Site, job: &Job) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    if let Some(why) = over_budget(&budget(site, &site_dir, &ctx.state().convos)) {
        return Err(format!("{why}，这周先不制定计划"));
    }
    refresh_data(ctx, site, job).await;
    job.step("plan", "running", "");
    let q = site_ops::load_queue(&site_dir);
    let history: Vec<String> = q
        .iter()
        .filter(|i| !matches!(i.status.as_str(), "open"))
        .take(20)
        // 写上实际改了几个文件：标题说批量、其实只改了几个的，计划 AI 才知道还没做完，可以再排一条接着做
        .map(|i| format!("- [{}] {}{}{}", i.status, i.opp.title, if i.files.is_empty() { String::new() } else { format!("（实际改了 {} 个文件）", i.files.len()) }, if i.review.is_empty() { String::new() } else { format!("（复盘：{}）", i.review) }))
        .collect();
    let page_rules = crate::managed::load(&ctx.state().data_dir).page_rules;
    let search = crate::page_guard::Search::load(&site_dir, &site.domain);
    // 已经排队、还没做的（上周计划剩下的、数据规则找出的）：计划 AI 看得到才不会把同一件事再排一次
    let queued: Vec<String> = q.iter().filter(|i| i.status == "open").take(20).map(|i| format!("- {}", i.opp.title)).collect();
    let rules = group_rules(ctx, site);
    let n = rules.as_ref().map(|g| g.per_round).unwrap_or(site.ops.budget.items_per_run).clamp(1, 8) * 2;
    let plan_brief = rules.as_ref().map(|g| g.brief()).unwrap_or_default();
    let kinds: Vec<&str> = crate::managed::ACTIONS.iter().copied().filter(|a| rules.as_ref().is_none_or(|g| g.allows(a))).collect();
    let stage = crate::site_stage::stage_of(site, &site_dir);
    let stage_brief = crate::site_stage::plan_brief(site, &site_dir, rules.as_ref().is_some_and(|g| !g.topic_list().is_empty()));
    let health = crate::site_stage::latest_health(&site_dir, if stage.stage == "new" { 2000 } else { 600 });
    let health = if health.is_empty() { String::new() } else { format!("【最近一次体检】\n{health}\n\n") };
    let msg = format!(
        "【托管运营 · 本周计划】你是「{name}」（{domain}）的运营负责人。下面是这个站点的阶段与定位、所在托管方案的运营方式、Pilot 拉到的数据和最近的运营记录；请先读站点的代码和主要页面，然后制定本周最多 {n} 项具体工作。\n读站点要省：先看目录结构、导航和首页，再挑流量最大或这周要动的几个页面看，一共读 15 个文件左右就够，不要逐篇通读所有文章；需要更细的数据（某个页面的查询词、某类查询词）用站点数据工具查，不要靠读文件猜。\n\n{stage_brief}{plan_brief}{guard_brief}{health}【数据】\n{brief}\n【最近的运营记录】\n{hist}\n\n要求：\n- 按站点阶段确定本周的重点；只安排「允许的动作」里的事；围绕运营目标；新内容遵守内容准则。\n- 每一项都要落到具体页面或具体内容上，说清为什么（引用上面的数据）；优先做投入小、把握大的。\n- 可以包括规则没发现的事：内容缺口、专题页、内链结构、过时内容更新、技术问题。\n- 长尾选题先对照已有页面：能扩写已有页面就不新开页，意图相近的几个词合并成一页；不要安排用同一模板换关键词批量做的相似页面，也不要安排撑不起一个完整页面的窄题（页面厚度见上）。\n- 读站点时如果发现公开页面混入了内部说明、开发注释、占位图，或有明显偏薄的页面，可以安排「改进已有页面」任务处理。\n- 不要改推荐链接、邀请码、本站自己的价格和优惠、法律页面、依赖或部署配置。文章里引用的第三方工具价格可以更新，但要标明核对日期和来源。\n- 这是无人值守任务，没人回答问题：规则之间有冲突时（比如阶段建议和运营目标不一致），以「允许的动作」和运营目标为准，自己做出判断，把判断和需要运营人员留意的事写进 notes。\n- 这一轮只出计划，不要修改任何文件。\n最后用一个 ```json 代码块输出：{{\"notes\":\"给运营人员的说明（中文）：冲突怎么处理的、需要留意或确认的事（没有就留空）\",\"positioning\":\"站点定位，200 字以内：主题、目标读者、语言/地区、已有栏目和内容类型、商业目标\",\"tasks\":[{{\"title\":\"一句话说做什么\",\"page\":\"完整网址（新页面留空）\",\"change\":\"{kinds}\",\"why\":\"依据：引用的数据，或它补的是定位里的哪一块\",\"source\":\"data|gap|topic|positioning|health\",\"query\":\"目标查询词（没有就留空）\",\"priority\":1,\"expect\":{{\"metric\":\"ctr|position|impressions|clicks|health\",\"query\":\"看哪个查询词（看整个页面就留空）\",\"note\":\"一句话写预期，比如：点击率从 2.2% 提到 3% 以上\"}}}}]}}\nexpect 是这条改动预期影响的指标：改标题和描述一般看点击率（ctr），补内容看目标查询词的排名（position），新页面看展现（impressions），修技术问题看体检（health）；按这条任务的实际意图选，上线 4 周后 Pilot 会拿数据对比。\nsource 的含义：data＝数据里看到的问题，gap＝数据里有需求但没有页面，topic＝选题清单，positioning＝根据站点定位推导，health＝体检发现的问题。",
        name = site.name,
        domain = site.domain,
        guard_brief = format!("{}【标题里的年份】{}\n\n", crate::page_guard::plan_brief(&crate::page_guard::guards(&search, &q, &page_rules, now()), &search, &q, &page_rules), site_ops::title_year_rule(chrono::Local::now().date_naive())),
        brief = data_brief(&site_dir),
        hist = if history.is_empty() { "（暂无）".to_string() } else { format!("{}{}", history.join("\n"), if queued.is_empty() { String::new() } else { format!("\n\n已经排队、还没做的（不要再安排同样的事）：\n{}", queued.join("\n")) }) },
        kinds = kinds.join("|"),
    );
    job.line(&format!(
        "交给 AI：先读站点（首页、导航、栏目、主要页面）和数据，再按「{}」阶段制定本周计划{}",
        crate::site_stage::label(&stage.stage),
        rules.as_ref().map(|g| format!("，方案「{}」", g.name)).unwrap_or_default()
    ));
    let (conv_id, conv) = run_conversation(ctx, site, "plan", "", msg).await?;
    let reply = conv.messages.iter().rev().find(|m| m.role == "assistant").map(|m| m.text.clone()).unwrap_or_default();
    let (positioning, mut tasks, dropped) = crate::managed::parse_plan_counted(&reply)?;
    if dropped > 0 {
        job.line(&format!("计划里有 {dropped} 条没用上（格式写坏了、没写标题，或超过一次最多 12 条）"));
    }
    let notes = crate::managed::parse_plan_notes(&reply);
    if !notes.is_empty() {
        job.line(&format!("给你的说明：{notes}"));
    }
    crate::site_stage::update_from_ai(&site_dir, &positioning);
    // 页面网址规范化：相对路径补上域名；不是本站的清掉（验收、分支名、快照都按它）
    for t in tasks.iter_mut() {
        let p = t.page.trim().to_string();
        t.page = if p.starts_with('/') {
            format!("https://{}{p}", site.domain)
        } else if p.starts_with("http") && !p.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.").starts_with(site.domain.trim_start_matches("www.")) {
            String::new()
        } else if let Some(rest) = p.strip_prefix("http://") {
            format!("https://{rest}")
        } else {
            p
        };
    }
    // 模型偶尔会安排方案不允许的动作：直接丢掉
    if let Some(g) = &rules {
        let before = tasks.len();
        tasks.retain(|t| g.allows(&t.change));
        if tasks.len() < before {
            job.line(&format!("去掉 {} 项方案不允许的动作", before - tasks.len()));
        }
    }
    // 曝光太少，点击率说明不了标题好坏：不为它改标题
    let before = tasks.len();
    tasks.retain(|t| !(t.change == "meta" && matches!(t.expect.metric.as_str(), "" | "ctr") && !t.page.is_empty() && search.too_few_for_ctr(&t.page, &page_rules)));
    if tasks.len() < before {
        job.line(&format!("去掉 {} 项因为点击率低改标题的：那些页面近 28 天曝光不到 {} 次，看不出标题好坏", before - tasks.len(), page_rules.ctr_impressions));
    }
    let guards = crate::page_guard::guards(&search, &site_ops::load_queue(&site_dir), &page_rules, now());
    let before = tasks.len();
    tasks.retain(|t| !crate::page_guard::needless(&Opportunity { change: t.change.clone(), kind: "plan".into(), page: t.page.clone(), ..Default::default() }, &guards));
    if tasks.len() < before {
        job.line(&format!("去掉 {} 项改标题的：那些页面正在带来点击、点击率也正常", before - tasks.len()));
    }
    if !positioning.trim().is_empty() {
        job.line(&format!("站点定位：{}", positioning.trim().chars().take(80).collect::<String>()));
    }
    job.line(&format!("计划 {} 项：", tasks.len()));
    for t in &tasks {
        job.line(&format!("· [{}] {}", crate::managed::action_label(&t.change), t.title));
    }
    let opps: Vec<Opportunity> = tasks
        .iter()
        .enumerate()
        .map(|(i, t)| Opportunity {
            // key 不带周号：驳回过、失败过的同一件事下周不会因为换了周号又排进来（冷却期照样生效）。
            // 用哈希不用 slug：中文标题 slug 会塌成空串，几条任务共用一个 key 就只剩一条
            key: format!("plan:{}", site_ops::stable_key(&format!("{}|{}", t.page.trim().trim_end_matches('/'), t.title.trim()))),
            kind: "plan".into(),
            title: t.title.clone(),
            page: t.page.clone(),
            evidence: t.why.clone(),
            change: t.change.clone(),
            source: t.source.clone(),
            target: t.query.clone(),
            expect_metric: if crate::managed::EXPECT_METRICS.contains(&t.expect.metric.as_str()) { t.expect.metric.clone() } else { String::new() },
            expect_query: t.expect.query.trim().to_string(),
            expect_note: t.expect.note.trim().to_string(),
            score: 1000.0 - (t.priority.max(1) as f64) * 10.0 - i as f64,
            ..Default::default()
        })
        .collect();
    // 重新制定计划：上一份计划里还没动过的条目撤掉，换成这一份（AI 看得到它们，还该做的会重新列进来；已在处理、已上线的保留）
    // 往后排着的改标题任务留着等到期，除非新计划又给同一页排了一条
    let rest = crate::page_guard::guards(&search, &site_ops::load_queue(&site_dir), &page_rules, now());
    let again: HashSet<String> = opps.iter().filter(|o| o.change == "meta" && !o.page.is_empty()).map(|o| crate::page_guard::key(&o.page)).collect();
    let replaced = site_ops::drop_open_where(&site_dir, |i| {
        i.opp.kind == "plan" && (crate::page_guard::wait_until(i, &rest).is_none() || crate::page_guard::intended(i).iter().any(|p| again.contains(p)))
    })?;
    if replaced > 0 {
        job.line(&format!("替换上一份计划里还没处理的 {replaced} 项"));
    }
    let added = site_ops::enqueue(&site_dir, &opps, now(), COOLDOWN)?;
    let pdir = site_dir.join("plans");
    let _ = std::fs::create_dir_all(&pdir);
    let _ = std::fs::write(pdir.join(format!("{}.json", today())), serde_json::to_vec_pretty(&serde_json::json!({ "date": today(), "conv_id": conv_id, "brain": conv.brain, "model": conv.model, "stage": stage.stage, "notes": notes, "tasks": tasks })).unwrap_or_default());
    log(ctx, site, "planned", &format!("本周计划 {} 项", tasks.len()), &tasks.iter().take(5).map(|t| t.title.clone()).collect::<Vec<_>>().join("；"), "");
    job.step("plan", "ok", &format!("{} 项，新入队 {}", tasks.len(), added.len()));
    ctx.emit_queue(&site.id);
    Ok(format!("本周计划 {} 项", tasks.len()))
}

/// 计划文件所在目录：plans/<日期>.json；清除的计划挪到 plans/cleared/ 留底（不再算作最近一次计划）。
pub fn plans_dir(site_dir: &Path) -> PathBuf {
    site_dir.join("plans")
}

/// 最近一次计划（托管控制台「计划」页）。
pub fn latest_plan(site_dir: &Path) -> Option<serde_json::Value> {
    let d = site_dir.join("plans");
    let mut names: Vec<String> = std::fs::read_dir(&d).ok()?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".json")).collect();
    names.sort();
    let raw = std::fs::read(d.join(names.last()?)).ok()?;
    serde_json::from_slice(&raw).ok()
}


/// 这条改动到了上线后复查的时间没有：1 小时后一次、24 小时后再一次。
fn watch_is_due(i: &QueueItem) -> bool {
    i.status == "deployed" && i.watch_due > 0 && now() >= i.watch_due
}

/// 上线后复查（1 小时后、24 小时后）：再做一遍线上验收。页面打不开就自动回滚；
/// 之前待核对的问题好了就清掉，24 小时后还在，全自动方案就开一条后续任务。
async fn watch(ctx: &Ctx, site: &Site, job: &Job) -> Result<String, String> {
    let site_dir = ctx.site_dir(&site.id);
    let due: Vec<QueueItem> = site_ops::load_queue(&site_dir).into_iter().filter(watch_is_due).collect();
    job.step("watch", "running", &format!("{} 条", due.len()));
    let mut out = Vec::new();
    // 停止托管的站点、不在方案里的站点也复查，但不替人回滚
    let auto_plan = group_rules(ctx, site).is_some_and(|g| g.autonomy == "auto" && g.active_for(&site.id));
    for i in due {
        // 上线时 sitemap 还没刷新、或更早上线的条目：复查前再找一次新页面的网址
        live_new_pages(ctx, site, &i.id, job).await;
        let i = site_ops::load_queue(&site_dir).into_iter().find(|x| x.id == i.id).unwrap_or(i);
        // 和上线时一样多等几次（最多 5 分钟多）：复查撞上 CDN / 源站抖动不能把当天上线的全回滚。
        // 上线时「新内容已生效」没过的，复查时再对照一次：线上有了，这条待核对就跟着没了。
        // 上线时过了的不再对照（隔了几小时别的改动可能已经改掉那段话）
        let mut spec = spec_for(site, &i, false);
        if !i.attention.split('；').any(|p| p.starts_with(SNIPPET_MISS)) {
            spec.snippets.clear();
        }
        spec.before = load_before(&site_dir);
        spec.only_new = true;
        let rep = crate::site_verify::run(&spec, job, true).await;
        let stage = i.watch_stage;
        let when = if stage == 0 { "上线 1 小时后" } else { "上线 24 小时后" };
        // 本机网络断了（首页和对照的大网站都连不上）：没复查成，不算失败次数、不通知，1 小时后再查
        if rep.offline {
            site_ops::update_item(&site_dir, &i.id, now(), |x| {
                x.watched = "本机网络不通，没复查成，1 小时后再查".into();
                x.watch_due = now() + 3600;
            })?;
            out.push(format!("{} 没复查成：本机网络不通", i.opp.title));
            continue;
        }
        if !rep.hard.is_empty() {
            // 上线之后域名被别的东西抢走了：不是这条改动的问题，不回滚；隔几小时再查，域名处理好了接着走复查
            if let Some(why) = crate::launch_cmds::domain_taken(&ctx.state().conns, site, &rep).await {
                pause_for_domain(ctx, site, &why);
                site_ops::update_item(&site_dir, &i.id, now(), |x| {
                    x.watched = why.clone();
                    x.checks = rep.checks.clone();
                    x.watch_due = now() + 6 * 3600;
                })?;
                out.push(format!("{} 没复查成：{why}", i.opp.title));
                continue;
            }
            let failure = rep.hard.join("；");
            site_ops::update_item(&site_dir, &i.id, now(), |x| {
                x.watched = failure.clone();
                x.checks = rep.checks.clone();
            })?;
            // 首页都打不开是整站的事，不是这条改动的问题；「改好等你确认」的方案是你亲手上线的，也不替你回滚：
            // 记下来、1 小时后再查一次；第二次还不行就不再查，写进待核对交给你（只通知这两次，不每小时刷屏）
            let site_down = rep.home_down;
            if site_down || !auto_plan {
                let failures = i.watch_failures + 1;
                let last = failures >= 2;
                site_ops::update_item(&site_dir, &i.id, now(), |x| {
                    x.watch_failures = failures;
                    x.watch_due = if last { 0 } else { now() + 3600 };
                    if last {
                        let add = format!("上线后复查两次没通过：{failure}");
                        x.attention = if x.attention.is_empty() { add } else { format!("{}；{add}", x.attention) };
                    }
                })?;
                let why = match (site_down, last) {
                    (true, false) => "首页也打不开，像是整站或 CDN 的问题，没有回滚；1 小时后再查",
                    (true, true) => "首页还是打不开，没有回滚；不再自动查了，请你看一下",
                    (false, false) => "这个方案不是全自动，没有替你回滚；1 小时后再查",
                    (false, true) => "这个方案不是全自动，没有替你回滚；不再自动查了，请你看一下",
                };
                log_item(ctx, site, "watch_failed", &i, &format!("{when}复查：{failure}。{why}"));
                ctx.notify(&format!("{} · 上线后复查没通过", site.name), &format!("{}：{failure}（{why}）", i.opp.title));
                out.push(format!("{} 复查没通过（{why}）", i.opp.title));
                continue;
            }
            // 复查时坏了：同样自动回滚（回滚也验收），回滚失败就暂停托管
            let r = on_verify_failed(ctx, site, job, &i.id, &format!("{}{when}复查：{failure}", crate::site_verify::HARD_PREFIX)).await;
            out.push(format!("{} {}", i.opp.title, if r.is_ok() { "复查失败，已回滚并让 AI 重做" } else { "复查失败，已回滚" }));
            continue;
        }
        // 上线前后线上页面的标题、描述、H1 对一遍：代码差异里看不出来的（自动转换的繁体页、模板拼的标题）在这里补记
        // 这次没读到的留到 24 小时后那次再读
        if !i.core_live.is_empty() {
            let pages: Vec<String> = i.core_live.keys().cloned().collect();
            let after = crate::page_guard::live_heads(&site.domain, &pages).await;
            let changed = crate::page_guard::heads_changed(&i.core_live, &after);
            site_ops::update_item(&site_dir, &i.id, now(), |x| {
                for (p, was) in &changed {
                    if !x.core_pages.contains(p) {
                        x.core_pages.push(p.clone());
                    }
                    if !was.is_empty() {
                        x.core_was.entry(p.clone()).or_insert_with(|| was.clone());
                    }
                }
                x.core_live.retain(|p, _| stage == 0 && !after.contains_key(p));
            })?;
        }
        let attention = rep.soft.join("；");
        let next_stage = stage + 1;
        site_ops::update_item(&site_dir, &i.id, now(), |x| {
            x.watched = if attention.is_empty() { "ok".into() } else { attention.clone() };
            x.checks = rep.checks.clone();
            x.attention = attention.clone();
            x.watch_stage = next_stage;
            x.watch_due = if next_stage == 1 { x.deployed_at.max(now().saturating_sub(DAY)) + DAY } else { 0 };
        })?;
        if attention.is_empty() {
            log_item(ctx, site, "watch_ok", &i, &format!("{when}复查：页面正常"));
            out.push(format!("{} 正常", i.opp.title));
            // 之前因为待核对开出来、还没动的修复任务：问题已经没了，撤掉
            dismiss_followups(&site_dir, &i.id, "复查时页面已经正常，不用修");
        } else {
            log_item(ctx, site, "attention", &i, &format!("{when}复查：网站正常，{} 项待核对：{attention}", rep.soft.len()));
            follow_up(ctx, site, &i, &attention);
            out.push(format!("{} 有 {} 项待核对", i.opp.title, rep.soft.len()));
        }
    }
    ctx.emit_queue(&site.id);
    job.step("watch", "ok", "");
    Ok(out.join("；"))
}

/// 日报里的一条「需要你」。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct DigestNeed {
    pub site_id: String,
    pub site_name: String,
    pub title: String,
    /// 待你确认 | 失败了 | 上线后待核对
    pub why: String,
}

/// 日报里有动静的一个站点，和它过去 24 小时的事。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct DigestSite {
    pub site_id: String,
    pub site_name: String,
    pub events: Vec<DigestEvent>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct DigestEvent {
    /// shipped | planned | proposed | rolled_back | failed | watch_failed | fallback | budget
    pub kind: String,
    pub label: String,
    pub title: String,
    #[serde(default)]
    pub detail: String,
}

/// 一个站点近 28 天的流量（和前 28 天比）。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct DigestTraffic {
    pub site_id: String,
    pub site_name: String,
    pub clicks: f64,
    pub clicks_prev: f64,
    pub views: f64,
    pub views_prev: f64,
}

/// 一份日报的结构化内容（界面按它画；同时写一份 Markdown 备查）。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct DigestData {
    pub date: String,
    pub generated_at: u64,
    /// 这份日报从什么时候算起（上一份日报生成的时间；没有上一份就是 24 小时前）。旧日报没有这个字段
    #[serde(default)]
    pub since: u64,
    pub sites_total: usize,
    pub shipped: usize,
    pub planned: usize,
    /// 回滚 + 失败 + 上线后检查失败
    pub broken: usize,
    pub needs: Vec<DigestNeed>,
    pub active: Vec<DigestSite>,
    /// 这段时间里没有动静、也不需要你的站点
    pub quiet: Vec<String>,
    /// 有点击或浏览的站点，按变化大小排
    pub traffic: Vec<DigestTraffic>,
    /// 接了数据、但前后 28 天都没有点击和浏览的站点
    pub no_traffic: Vec<String>,
}

/// 四舍五入成整数，并去掉「-0」。
fn whole(x: f64) -> f64 {
    let r = x.round();
    if r == 0.0 { 0.0 } else { r }
}

fn event_label(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "shipped" => "已上线",
        "planned" => "出计划",
        "proposed" => "待你确认",
        "rolled_back" => "已回滚",
        "failed" => "失败",
        "watch_failed" => "上线后检查失败",
        "fallback" => "换用备用模型",
        "budget" => "预算",
        "paused" => "暂停托管",
        "downgraded" => "降档",
        _ => return None,
    })
}

fn need_why(i: &QueueItem) -> &'static str {
    match i.status.as_str() {
        "proposed" => "待你确认",
        "failed" => "失败了",
        _ => "上线后待核对",
    }
}

/// 汇总过去 24 小时：数字、需要你的事、有动静的站点、没动静的站点、流量。
pub fn build_digest(sites: &[(Site, PathBuf)], acts: &[crate::managed::Activity], date: &str) -> DigestData {
    let count = |k: &[&str]| acts.iter().filter(|a| k.contains(&a.kind.as_str())).count();
    let mut d = DigestData {
        date: date.into(),
        generated_at: now(),
        sites_total: sites.len(),
        shipped: count(&["shipped"]),
        planned: count(&["planned"]),
        // 复查没通过只是明细（回滚了会另记 rolled_back），不单独算
        broken: count(&["rolled_back", "failed"]),
        ..Default::default()
    };
    for (s, dir) in sites {
        // 只列最近 7 天有动静的；老的折成一条「另有 N 项超过一周没处理」，不然同一批条目每天重复推
        let q = site_ops::load_queue(dir);
        let (recent, old): (Vec<&QueueItem>, Vec<&QueueItem>) = q.iter().filter(|i| site_ops::needs_you(i)).partition(|i| i.updated_at + 7 * DAY > now());
        let mut waiting: Vec<DigestNeed> = recent.iter().map(|i| DigestNeed { site_id: s.id.clone(), site_name: s.name.clone(), title: i.opp.title.clone(), why: need_why(i).into() }).collect();
        if !old.is_empty() {
            waiting.push(DigestNeed { site_id: s.id.clone(), site_name: s.name.clone(), title: format!("另有 {} 项超过一周没处理", old.len()), why: "待你处理".into() });
        }
        let events: Vec<DigestEvent> = acts
            .iter()
            .filter(|a| a.site_id == s.id)
            .filter_map(|a| event_label(&a.kind).map(|l| DigestEvent { kind: a.kind.clone(), label: l.into(), title: a.title.clone(), detail: a.detail.clone() }))
            .collect();
        if events.is_empty() && waiting.is_empty() {
            d.quiet.push(s.name.clone());
        } else if !events.is_empty() {
            d.active.push(DigestSite { site_id: s.id.clone(), site_name: s.name.clone(), events });
        }
        d.needs.extend(waiting);
        let sum = crate::site_data::summary(dir);
        if sum.fetched_at > 0 {
            let t = DigestTraffic {
                site_id: s.id.clone(),
                site_name: s.name.clone(),
                clicks: whole(sum.gsc_clicks),
                clicks_prev: whole(sum.gsc_clicks_prev),
                views: whole(sum.ga4_views),
                views_prev: whole(sum.ga4_views_prev),
            };
            if t.clicks > 0.0 || t.clicks_prev > 0.0 || t.views > 0.0 || t.views_prev > 0.0 {
                d.traffic.push(t);
            } else {
                d.no_traffic.push(s.name.clone());
            }
        }
    }
    let swing = |t: &DigestTraffic| (t.clicks - t.clicks_prev).abs() + (t.views - t.views_prev).abs() / 10.0;
    d.traffic.sort_by(|a, b| swing(b).partial_cmp(&swing(a)).unwrap_or(std::cmp::Ordering::Equal).then(b.clicks.partial_cmp(&a.clicks).unwrap_or(std::cmp::Ordering::Equal)));
    d
}

fn change_text(now: f64, prev: f64) -> String {
    // 先取整再比：差 0.3 不写成「+0」，变化不到 1% 只写差值不写「+0%」
    let diff = (now - prev).round();
    if diff == 0.0 {
        "持平".into()
    } else if prev == 0.0 {
        format!("+{diff:.0}（新增）")
    } else {
        let sign = if diff > 0.0 { "+" } else { "" };
        let p = (diff / prev * 100.0).round();
        if p == 0.0 { format!("{sign}{diff:.0}") } else { format!("{sign}{diff:.0}（{sign}{p:.0}%）") }
    }
}

/// 「过去 24 小时」「过去 30 小时」「过去 3 天」：日报覆盖的时段（从上一份日报算起）。
fn digest_window(d: &DigestData) -> String {
    let h = if d.since == 0 { 24 } else { (d.generated_at.saturating_sub(d.since) + 1800) / 3600 };
    if (22..=26).contains(&h) {
        "过去 24 小时".into()
    } else if h >= 48 {
        format!("过去 {} 天", (h + 12) / 24)
    } else {
        format!("过去 {} 小时", h.max(1))
    }
}

/// 日报的 Markdown 版（存档备查；界面用结构化数据画）。
pub fn digest_markdown(d: &DigestData) -> String {
    let mut md = format!("# 托管日报 · {}\n\n托管 {} 个站点；{}自动上线 {} 项、出计划 {} 次、回滚或失败 {} 项，{} 项需要你。\n\n", d.date, d.sites_total, digest_window(d), d.shipped, d.planned, d.broken, d.needs.len());
    if !d.needs.is_empty() {
        md.push_str("## 需要你\n\n");
        for n in &d.needs {
            md.push_str(&format!("- {} · {}：{}\n", n.site_name, n.why, n.title));
        }
        md.push('\n');
    }
    if !d.active.is_empty() {
        md.push_str("## 今天有动静的站点\n\n");
        for s in &d.active {
            md.push_str(&format!("### {}\n\n", s.site_name));
            for e in &s.events {
                md.push_str(&format!("- [{}] {}{}\n", e.label, e.title, if e.detail.is_empty() { String::new() } else { format!("：{}", e.detail) }));
            }
            md.push('\n');
        }
    }
    if !d.quiet.is_empty() {
        md.push_str(&format!("其余 {} 个站点今天没有变化：{}\n\n", d.quiet.len(), d.quiet.join("、")));
    }
    if !d.traffic.is_empty() {
        md.push_str("## 流量（近 28 天，和前 28 天比）\n\n| 站点 | Google 点击 | 变化 | 浏览量 | 变化 |\n|---|---|---|---|---|\n");
        for t in &d.traffic {
            md.push_str(&format!("| {} | {:.0} | {} | {:.0} | {} |\n", t.site_name, t.clicks, change_text(t.clicks, t.clicks_prev), t.views, change_text(t.views, t.views_prev)));
        }
        md.push('\n');
    }
    if !d.no_traffic.is_empty() {
        md.push_str(&format!("这些站点还没有点击和浏览：{}\n", d.no_traffic.join("、")));
    }
    md
}

/// 把改版前存下的 Markdown 日报读回结构化内容，让旧日报也按新样子显示。
/// 旧格式：每个站点一个「## 站点」，下面是点击数、「[计划] 标题：详情」这类事件和「需要你：N 项（…）」。
/// 站点 id 旧格式里没有，由调用方按名字补。
pub fn parse_old_digest(md: &str) -> Option<DigestData> {
    let date = md.lines().next()?.strip_prefix("# 托管日报 · ")?.trim().to_string();
    let mut d = DigestData { date, ..Default::default() };
    let num = |s: &str| -> f64 { whole(s.trim().parse::<f64>().unwrap_or(0.0)) };
    let count_before = |line: &str, unit: &str, after: &str| -> usize {
        line.split_once(after).and_then(|(_, r)| r.split_once(unit)).and_then(|(n, _)| n.trim().parse().ok()).unwrap_or(0)
    };
    let mut cur: Option<(String, Vec<DigestEvent>, Option<DigestTraffic>)> = None;
    let flush = |d: &mut DigestData, cur: Option<(String, Vec<DigestEvent>, Option<DigestTraffic>)>| {
        let Some((name, events, traffic)) = cur else { return };
        let busy = !events.is_empty() || d.needs.iter().any(|n| n.site_name == name);
        if !events.is_empty() {
            d.active.push(DigestSite { site_id: String::new(), site_name: name.clone(), events });
        } else if !busy {
            d.quiet.push(name.clone());
        }
        if let Some(t) = traffic {
            if t.clicks > 0.0 || t.clicks_prev > 0.0 {
                d.traffic.push(t);
            } else {
                d.no_traffic.push(name);
            }
        }
    };
    for line in md.lines().skip(1) {
        let line = line.trim();
        if line.starts_with("托管 ") {
            d.sites_total = line.strip_prefix("托管 ").and_then(|r| r.split_once(" 个站点")).and_then(|(n, _)| n.trim().parse().ok()).unwrap_or(0);
            d.shipped = count_before(line, "项", "自动上线");
            d.planned = count_before(line, "次", "出计划");
            d.broken = count_before(line, "项", "回滚");
        } else if let Some(name) = line.strip_prefix("## ") {
            flush(&mut d, cur.take());
            cur = Some((name.trim().to_string(), Vec::new(), None));
        } else if let (Some(item), Some((name, events, traffic))) = (line.strip_prefix("- "), cur.as_mut()) {
            if let Some(r) = item.strip_prefix("近 28 天 Google 点击 ") {
                let (now_s, prev_s) = r.split_once("（前 28 天 ").unwrap_or((r, "0"));
                *traffic = Some(DigestTraffic { site_name: name.clone(), clicks: num(now_s), clicks_prev: num(prev_s.trim_end_matches('）')), ..Default::default() });
            } else if let Some(r) = item.strip_prefix("需要你：") {
                let titles = r.split_once('（').map(|(_, t)| t.trim_end_matches('）')).unwrap_or("");
                for t in titles.split('；').map(str::trim).filter(|t| !t.is_empty()) {
                    d.needs.push(DigestNeed { site_name: name.clone(), title: t.into(), why: "需要你".into(), ..Default::default() });
                }
            } else if let Some((label, rest)) = item.strip_prefix('[').and_then(|r| r.split_once("] ")) {
                let kind = match label {
                    "已上线" => "shipped",
                    "计划" | "出计划" => "planned",
                    "待你确认" => "proposed",
                    "已回滚" => "rolled_back",
                    "失败" => "failed",
                    "上线后检查失败" => "watch_failed",
                    "换用备用模型" => "fallback",
                    "预算" => "budget",
                    _ => continue,
                };
                let (title, detail) = rest.split_once('：').unwrap_or((rest, ""));
                events.push(DigestEvent { kind: kind.into(), label: event_label(kind).unwrap_or(label).into(), title: title.into(), detail: detail.into() });
            }
        }
    }
    flush(&mut d, cur.take());
    let swing = |t: &DigestTraffic| (t.clicks - t.clicks_prev).abs();
    d.traffic.sort_by(|a, b| swing(b).partial_cmp(&swing(a)).unwrap_or(std::cmp::Ordering::Equal).then(b.clicks.partial_cmp(&a.clicks).unwrap_or(std::cmp::Ordering::Equal)));
    Some(d)
}

/// 每日摘要：所有托管站点过去 24 小时做了什么、什么需要你。写一份报告（结构化 + Markdown）并发系统通知。
/// 日报的起点：今天之前最近一份日报的生成时间，夹在 7 天前到 1 小时前之间；没有就是 24 小时前。
fn digest_since(dir: &Path, today: &str, now: u64) -> u64 {
    let prev = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let date = name.strip_suffix(".json")?.to_string();
            (date.as_str() < today).then_some(date)
        })
        .max()
        .and_then(|date| std::fs::read(dir.join(format!("{date}.json"))).ok())
        .and_then(|b| serde_json::from_slice::<DigestData>(&b).ok())
        .map(|d| d.generated_at)
        .filter(|t| *t > 0);
    match prev {
        Some(t) => t.clamp(now.saturating_sub(7 * DAY), now.saturating_sub(3600)),
        None => now.saturating_sub(DAY),
    }
}

pub fn digest(app: &tauri::AppHandle) -> Result<String, String> {
    let st = app.state::<crate::AppState>();
    let d = crate::managed::digests_dir(&st.data_dir);
    // 从上一份日报接着算：客户端隔天晚开、日报时间改过，都不会漏掉或重复中间的事（最多往前看 7 天）
    let since = digest_since(&d, &today(), now());
    let acts: Vec<crate::managed::Activity> = crate::managed::activity(&st.data_dir, 5000).into_iter().filter(|a| a.ts >= since).collect();
    let cfg = crate::managed::load(&st.data_dir);
    let managed: Vec<(Site, PathBuf)> = st.sites.list().into_iter().filter(|s| cfg.group_of(&s.id).is_some()).map(|s| { let d = st.sites.data_dir(&s.id); (s, d) }).collect();
    let mut data = build_digest(&managed, &acts, &today());
    data.since = since;
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    std::fs::write(d.join(format!("{}.md", data.date)), digest_markdown(&data)).map_err(|e| e.to_string())?;
    std::fs::write(d.join(format!("{}.json", data.date)), serde_json::to_vec_pretty(&data).unwrap_or_default()).map_err(|e| e.to_string())?;
    let body = format!("{} 个站点 · AI 上线 {} 项 · {} 项需要你", data.sites_total, data.shipped, data.needs.len());
    {
        use tauri_plugin_notification::NotificationExt;
        let _ = app.notification().builder().title("托管日报").body(&body).show();
    }
    // 手机上看到的日报多带几行：要你处理的事（Telegram，见 push）
    let needs: Vec<String> = data.needs.iter().take(8).map(|n| format!("· {}：{}", n.site_name, n.title)).collect();
    crate::push::send(app, format!("托管日报 {}\n{body}{}{}", data.date, if needs.is_empty() { String::new() } else { format!("\n\n需要你：\n{}", needs.join("\n")) }, if data.needs.len() > 8 { format!("\n…还有 {} 项", data.needs.len() - 8) } else { String::new() }));
    crate::managed::log(&st.data_dir, crate::managed::Activity { ts: now(), kind: "digest".into(), title: "托管日报".into(), detail: body.clone(), ..Default::default() });
    Ok(body)
}

// ---------------------------------------------------------------------------
// 调度：客户端在运行（托盘常驻）时每 10 分钟看一次；启动后先补跑错过的任务。
// ---------------------------------------------------------------------------

/// 每天几点自动同步站点数据（本地时间）。早上那次 Bing 多半还停在大前天，中午前后才出前天的数，下午再拉一次就能早看到一天
pub const DATA_SYNC_HOURS: [u32; 2] = [7, 15];

/// 今天到点了、还没同步：最近一个到了的时间点之后没同步过。关着机错过的，之后第一次检查时补一次（两次都错过也只补一次）
fn data_sync_due(last_at: u64, t: u64) -> bool {
    use chrono::TimeZone;
    let Some(day) = chrono::Local.timestamp_opt(t as i64, 0).single().map(|d| d.date_naive()) else { return false };
    DATA_SYNC_HOURS
        .iter()
        .filter_map(|h| Some(chrono::Local.from_local_datetime(&day.and_hms_opt(*h, 0, 0)?).earliest()?.timestamp() as u64))
        .filter(|slot| *slot <= t)
        .max()
        .is_some_and(|slot| last_at < slot)
}

fn data_sync_path(data_dir: &Path) -> PathBuf {
    data_dir.join("data_sync.json")
}

fn set_last_data_sync(data_dir: &Path, date: &str) {
    let _ = std::fs::write(data_sync_path(data_dir), serde_json::json!({ "date": date, "at": now() }).to_string());
}

/// 上次同步所有站点数据的时间（秒；没同步过为 0）
pub fn last_data_sync_at(data_dir: &Path) -> u64 {
    std::fs::read(data_sync_path(data_dir)).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).and_then(|v| v["at"].as_u64()).unwrap_or(0)
}

static DATA_SYNCING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn data_syncing() -> bool {
    DATA_SYNCING.load(std::sync::atomic::Ordering::SeqCst)
}

async fn retry_failed_data(app: tauri::AppHandle) {
    use tauri::Manager;
    let st = app.state::<crate::AppState>();
    for site in st.sites.list() {
        let dir = st.sites.data_dir(&site.id);
        if crate::site_data::retry_due(&crate::site_data::load_meta(&dir), now()) {
            crate::site_data::refresh(&site, &st.conns, &st.sites, &dir, false).await;
            let _ = app.emit("site-data", serde_json::json!({ "site_id": site.id }));
        }
    }
}

async fn daily_data_sync(ctx: Ctx) {
    sync_all_data(ctx.app.clone()).await;
}

/// 一个一个站点拉取数据（不占站点作业，不和构建、运营任务抢）；每个站点拉完发 site-data 事件，开着的看板会刷新。
/// 每天早上 7 点、下午 3 点各自动跑一次，「全部站点 → ⋯ → 立即同步数据」也走这里；已经在跑就直接返回 false。
pub async fn sync_all_data(app: tauri::AppHandle) -> bool {
    use std::sync::atomic::Ordering;
    if DATA_SYNCING.swap(true, Ordering::SeqCst) {
        return false;
    }
    use tauri::Manager;
    let st = app.state::<crate::AppState>();
    // 先把没接上的数据源按域名接上（新建的 GA4 / Search Console 资源第二天就能自动用上）
    let _ = crate::data_cmds::auto_bind_data(&st, false).await;
    let list: Vec<_> = st.sites.list().into_iter().filter(|s| {
        let d = &s.data;
        !(d.gsc_site.is_empty() && d.ga4_property.is_empty() && d.bing_site.is_empty())
    }).collect();
    crate::site_data::mark_queued(&list.iter().map(|s| s.id.clone()).collect::<Vec<_>>());
    for site in list {
        let meta = crate::site_data::refresh(&site, &st.conns, &st.sites, &st.sites.data_dir(&site.id), true).await;
        let errors: Vec<String> = [("GA4", &meta.ga4.error), ("Search Console", &meta.gsc.error), ("Bing", &meta.bing.error)].iter().filter(|(_, e)| !e.is_empty()).map(|(l, e)| format!("{l}：{e}")).collect();
        let _ = app.emit("site-data", serde_json::json!({ "site_id": site.id, "errors": errors }));
    }
    set_last_data_sync(&st.data_dir, &today());
    DATA_SYNCING.store(false, Ordering::SeqCst);
    true
}

/// 站点文件夹里未提交的改动（已跟踪的文件）：(文件列表, 是不是全是构建脚本自动重写的数据文件，见 managed::build_outputs)。
/// 读不到 git 状态返回 None。
pub async fn dirty_files(site: &Site, dir: &Path) -> Option<(Vec<String>, bool)> {
    // 用 diff --name-only 拿纯路径：git() 会把输出两头的空白去掉，status --porcelain 第一行开头的空格会被吃掉、路径错一位
    let o = crate::site_git::git(dir, &["-c", "core.quotepath=off", "diff", "--name-only", "HEAD"], "").await.ok().filter(|o| o.ok)?;
    let files: Vec<String> = o.stdout.lines().map(|f| f.trim().to_string()).filter(|f| !f.is_empty()).collect();
    let outs = crate::managed::build_outputs(&site.app_dir(dir));
    let generated = !files.is_empty() && files.iter().all(|f| regenerated(&outs, f));
    Some((files, generated))
}

/// 跑一次就会被重写、还原了也不丢东西的文件：构建脚本自动生成的数据文件（managed::build_outputs），
/// 和 Python 的字节码缓存（`__pycache__/*.pyc`）。后者被误提交进仓库时，发布脚本里跑一次 Python 就会改写它
/// （dexgc 的 deploy/__pycache__/remote-release.cpython-313.pyc：Pilot 自己上线一次，文件夹就「有未提交的改动」，
/// 后面的条目全卡在「站点文件夹没准备好」）
fn regenerated(outs: &[String], f: &str) -> bool {
    bytecode_cache(f) || outs.iter().any(|g| f.rsplit('/').next() == Some(g.as_str()))
}

fn bytecode_cache(f: &str) -> bool {
    f.ends_with(".pyc") || f.ends_with(".pyo") || f.starts_with("__pycache__/") || f.contains("/__pycache__/")
}

/// 分支上相对 base 改过的、构建脚本自动生成的数据文件（见 managed::build_outputs）：还原成 base 的版本（base 没有的就移出版本库），
/// 单独提交一次。返回还原了哪些文件（相对仓库根目录）。
/// 像是临时目录的顶层目录：隐藏目录（.tmpshots/ 这类）或 tmp / temp / scratch。根目录下的单个文件（.gitignore）不算
/// 名字里有 tmp / temp / scratch 这一段的也算（gamenas 的 shots-tmp/：截图处理脚本 c.cjs 和四张原始截图，
/// 原来只认整个名字是 tmp 的，被当成新加的代码、判成「引入了外部包 sharp」留给你确认）
fn scratch_dir(f: &str) -> Option<&str> {
    let (top, _) = f.split_once('/')?;
    let lower = top.to_ascii_lowercase();
    (top.starts_with('.') || lower.split(['-', '_', '.']).any(|w| matches!(w, "tmp" | "temp" | "scratch"))).then_some(top)
}

/// AI 核对时截的图、写的草稿放在新建的临时目录里没删，被收尾时的「没提交的改动由 Pilot 提交」一起带进分支
/// （coingree 的 .tmpshots/ 两张共 550 KB 的截图）：从分支上删掉，别跟着合进主分支。改动前就有的目录
/// （.github、.vitepress、Pilot 自己的 .pilot/ 这类）是站点自己的，不动。返回删掉的目录
async fn strip_scratch(wt: &Path, base: &str) -> Vec<String> {
    let Ok(added) = crate::site_git::git_ok(wt, &["diff", "--name-only", "--diff-filter=A", base, "HEAD"], "").await else { return Vec::new() };
    let mut dirs: Vec<String> = Vec::new();
    for f in added.lines().map(str::trim) {
        let Some(top) = scratch_dir(f) else { continue };
        if dirs.iter().any(|d| d == top) {
            continue;
        }
        let existed = crate::site_git::git(wt, &["cat-file", "-e", &format!("{base}:{top}")], "").await.is_ok_and(|o| o.ok);
        if !existed {
            dirs.push(top.to_string());
        }
    }
    if dirs.is_empty() {
        return dirs;
    }
    let mut args = vec!["rm", "-q", "-r", "--"];
    args.extend(dirs.iter().map(String::as_str));
    if !crate::site_git::git(wt, &args, "").await.is_ok_and(|o| o.ok) || crate::site_git::git_commit_ok(wt, &["commit", "-qm", "去掉 AI 留下的临时文件"]).await.is_err() {
        return Vec::new();
    }
    dirs
}

async fn revert_generated(site: &Site, wt: &Path, base: &str) -> Vec<String> {
    let outs = crate::managed::build_outputs(&site.app_dir(wt));
    let Ok(changed) = crate::site_git::git_ok(wt, &["diff", "--name-only", base, "HEAD"], "").await else { return Vec::new() };
    let files: Vec<String> = changed.lines().map(str::trim).filter(|f| !f.is_empty() && regenerated(&outs, f)).map(str::to_string).collect();
    if files.is_empty() {
        return Vec::new();
    }
    // 新加 / 删掉的文件（字体子集这类带内容哈希的资源）
    let status = crate::site_git::git_ok(wt, &["diff", "--name-status", "--no-renames", base, "HEAD"], "").await.unwrap_or_default();
    let (mut added, mut deleted) = (Vec::new(), Vec::new());
    for l in status.lines() {
        match l.split_once('\t') {
            Some(("A", f)) => added.push(f.trim().to_string()),
            Some(("D", f)) => deleted.push(f.trim().to_string()),
            _ => {}
        }
    }
    let mut done = Vec::new();
    for f in &files {
        // 清单点名了这次新加 / 删掉的资源文件：清单和资源是同一次生成的（czneo 字体子集），一起留着；
        // 只还原清单会让它指向已经删掉的旧字体
        if !added.is_empty() || !deleted.is_empty() {
            let d = crate::site_git::git_ok(wt, &["diff", base, "HEAD", "--", f], "").await.unwrap_or_default();
            let pick = |p: char| d.lines().filter(|l| l.starts_with(p) && !l.starts_with(&format!("{p}{p}{p}"))).map(|l| &l[1..]).collect::<Vec<_>>().join("\n");
            let (a, r) = (pick('+'), pick('-'));
            if added.iter().any(|x| crate::managed::manifest_asset(x, true, false, &a, &r)) || deleted.iter().any(|x| crate::managed::manifest_asset(x, false, true, &a, &r)) {
                continue;
            }
        }
        let at_base = crate::site_git::git(wt, &["cat-file", "-e", &format!("{base}:{f}")], "").await.is_ok_and(|o| o.ok);
        let ok = if at_base {
            crate::site_git::git(wt, &["checkout", base, "--", f], "").await.is_ok_and(|o| o.ok)
        } else {
            crate::site_git::git(wt, &["rm", "-q", "--cached", "--", f], "").await.is_ok_and(|o| o.ok)
        };
        if ok {
            done.push(f.clone());
        }
    }
    if !done.is_empty() && crate::site_git::git_commit_ok(wt, &["commit", "-qm", "还原构建时自动生成的数据文件"]).await.is_err() {
        return Vec::new();
    }
    done
}

/// 合并 / 回滚前：站点文件夹干净就直接过；只有构建脚本自动重写的数据文件有改动（上次在这里构建上线时写的，
/// 比如每次构建同步手续费）就把它们还原——下次构建还会再写一遍；别的文件有改动不动它，返回 false。
/// 本地文件夹合并 / 回滚前的检查不通过时，原因以这个开头（调度靠它认出「等你把文件夹收拾干净」的条目）
pub const LOCAL_NOT_READY: &str = "站点文件夹没准备好：";
const FOLDER_WAIT: &str = "处理好后再上线；托管里自动上线的条目，文件夹干净了 Pilot 会自己接着上线（Pilot 不会动你正在改的东西）";

/// 文件夹里没提交的文件和这次要合并的分支上一模一样（ucneo：在主文件夹里构建过一次，gen-hant 把繁体版重新生成了，
/// 生成的正好是这条分支提交的内容）：合并带进来的就是这些字节，你的东西一点不会丢。
/// 没提交的已跟踪文件得全部对得上；分支新加、文件夹里也有（没跟踪）的文件也得一样，不然合并会报「会被覆盖」。
/// 返回 (要还原的已跟踪文件, 要挪走的没跟踪文件)；有一个对不上就是 None
async fn dirty_matches_incoming(main: &Path, branch: &str) -> Option<(Vec<String>, Vec<String>)> {
    if branch.is_empty() {
        return None;
    }
    let tracked: Vec<String> = crate::site_git::git_ok(main, &["-c", "core.quotepath=off", "diff", "--name-only", "HEAD"], "").await.ok()?.lines().map(str::trim).filter(|f| !f.is_empty()).map(str::to_string).collect();
    if tracked.is_empty() {
        return None;
    }
    let added: HashSet<String> = crate::site_git::git_ok(main, &["-c", "core.quotepath=off", "diff", "--name-only", "--diff-filter=A", "HEAD", branch], "").await.ok()?.lines().map(|f| f.trim().to_string()).collect();
    let untracked: Vec<String> = crate::site_git::git_ok(main, &["-c", "core.quotepath=off", "ls-files", "--others", "--exclude-standard"], "").await.unwrap_or_default().lines().map(str::trim).filter(|f| added.contains(*f)).map(str::to_string).collect();
    for f in tracked.iter().chain(&untracked) {
        let here = crate::site_git::git_ok(main, &["hash-object", "--", f], "").await.ok()?;
        let there = crate::site_git::git_ok(main, &["rev-parse", &format!("{branch}:{f}")], "").await.ok()?;
        if here.trim() != there.trim() {
            return None;
        }
    }
    Some((tracked, untracked))
}

/// 合并前：没提交的改动和要合并的内容一模一样就先还原（合并会原样带回来），见 dirty_matches_incoming
async fn settle_incoming(main: &Path, branch: &str, job: &Job) {
    let Some((tracked, untracked)) = dirty_matches_incoming(main, branch).await else { return };
    let mut args = vec!["checkout", "--"];
    args.extend(tracked.iter().map(String::as_str));
    if !crate::site_git::git(main, &args, "").await.is_ok_and(|o| o.ok) {
        return;
    }
    for f in &untracked {
        let _ = std::fs::remove_file(main.join(f));
    }
    job.line(&format!("文件夹里没提交的 {} 个文件和这次要合并的内容一模一样（多半是在这里构建时生成的），先还原，合并会原样带回来", tracked.len() + untracked.len()));
}

/// 本地文件夹站点合并 / 回滚前：要在默认分支上、没有未提交的改动（构建脚本自动重写的数据文件先还原）。
/// 不行就返回原因，写明在哪个分支、哪些文件没提交。
async fn local_not_ready(site: &Site, main: &Path, site_dir: &Path) -> Option<String> {
    let cur = crate::site_git::current_branch(main).await;
    if cur != site.default_branch {
        return Some(format!("{LOCAL_NOT_READY}当前在 {} 上，不在 {} 分支", if cur.is_empty() { "分离 HEAD".to_string() } else { format!("{cur} 分支") }, site.default_branch));
    }
    if settle_build_outputs(site, main).await {
        return None;
    }
    let files = dirty_files(site, main).await.map(|(f, _)| f).unwrap_or_default();
    Some(if files.is_empty() {
        format!("{LOCAL_NOT_READY}读不到 git 状态")
    } else {
        // 上次上线带着未提交的改动、这些文件之后没再改过：线上已经是它们了
        let last = crate::site_deploy::load_history(site_dir).into_iter().find(|r| r.ok && r.trigger != "files").filter(|r| r.dirty);
        let live: Vec<String> = last.map(|r| files.iter().filter(|f| !crate::site_git::changed_since(main, f, r.ts)).cloned().collect()).unwrap_or_default();
        format!("{LOCAL_NOT_READY}{}", dirty_advice(&files, &live))
    })
}

fn file_list(files: &[String]) -> String {
    let more = if files.len() > 5 { format!(" 等 {} 个文件", files.len()) } else { String::new() };
    format!("{}{more}", files.iter().take(5).cloned().collect::<Vec<_>>().join("、"))
}

/// 没提交的文件该怎么处理。已经上线的不能撤销：撤销了，下次上线线上就少了这些改动。
fn dirty_advice(files: &[String], live: &[String]) -> String {
    let all = file_list(files);
    const KEEP: &str = "要提交，别撤销（撤销后下次上线会把它们从线上去掉）";
    if live.is_empty() {
        // 不经过 Pilot 发布的（在终端、别的 AI 会话里跑发布脚本）这里看不出来，不能说撤销也行：oaneo 的交易所大图就是这样，照做会从线上消失
        format!("有未提交的改动（{all}）。改好的、已经发布到线上的，要提交，别撤销（撤销后下次上线会把它们从线上去掉）；确定不要的才撤销")
    } else if live.len() == files.len() {
        format!("有未提交的改动（{all}），这些改动已经上线了，{KEEP}")
    } else {
        format!("有未提交的改动（{all}），其中 {} 已经上线了，{KEEP}", file_list(live))
    }
}

/// 不改动文件夹地看一眼：在默认分支上、没有未提交的改动（只有构建脚本重写的数据文件也算干净）。
/// branch：要合并的分支，没提交的改动和它一模一样也算干净（见 dirty_matches_incoming）
async fn local_ready_now(site: &Site, branch: Option<&str>) -> bool {
    let Ok(main) = crate::site_git::code_dir(site, None) else { return false };
    crate::site_git::current_branch(&main).await == site.default_branch
        && (dirty_files(site, &main).await.is_some_and(|(f, generated)| f.is_empty() || generated) || match branch {
            Some(b) => dirty_matches_incoming(&main, b).await.is_some(),
            None => false,
        })
}

async fn settle_build_outputs(site: &Site, main: &Path) -> bool {
    match dirty_files(site, main).await {
        Some((files, _)) if files.is_empty() => true,
        Some((files, true)) => {
            let mut args = vec!["checkout", "--"];
            args.extend(files.iter().map(String::as_str));
            crate::site_git::git(main, &args, "").await.is_ok_and(|o| o.ok)
        }
        _ => false,
    }
}

/// 上次 Pilot 退出（或开发版重启）时还在执行的条目：作业跟着进程没了，条目会一直停在「AI 正在处理」。
/// 启动时改成失败并写明原因：分支上已经有 AI 提交的改动就能点「重新检查」接着用，没有就让 AI 再改一遍。
fn recover_interrupted(ctx: &Ctx) {
    let st = ctx.state();
    for s in st.sites.list() {
        if settle_site_interrupted(&st.sites.data_dir(&s.id), "上次 Pilot 退出或重启时") {
            ctx.emit_queue(&s.id);
        }
    }
}

/// 清掉没人要的工作树：work/<item id> 对应的条目已完结或不存在、revert-* 超过一天。只删 Pilot 自己建的目录和 pilot/ 分支
fn prune_worktrees(st: &crate::AppState) {
    for site in st.sites.list() {
        if st.site_jobs.running(&site.id) {
            continue;
        }
        let dir = st.sites.data_dir(&site.id);
        let work = crate::sites::build_root(&dir).join("work");
        let Ok(entries) = std::fs::read_dir(&work) else { continue };
        let q = site_ops::load_queue(&dir);
        let main = crate::site_git::code_dir(&site, st.conns.get(&site.gh_conn_id).ok().as_ref()).ok();
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let stale = if name.starts_with("revert-") {
                e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() > DAY)
            } else {
                q.iter().find(|i| i.id == name).is_none_or(|i| matches!(i.status.as_str(), "done" | "dismissed" | "rolled_back" | "deployed" | "merged"))
            };
            if !stale {
                continue;
            }
            let _ = std::fs::remove_dir_all(e.path());
            if let Some(m) = &main {
                let _ = std::process::Command::new("git").arg("-C").arg(m).args(["worktree", "prune"]).output();
                if let Some(b) = q.iter().find(|i| i.id == name).map(|i| i.branch.clone()).filter(|b| b.starts_with("pilot/")) {
                    let _ = std::process::Command::new("git").arg("-C").arg(m).args(["branch", "-D", &b]).output();
                }
            }
        }
    }
}

/// 一个站点里还停在「AI 处理中」的条目都收尾（见 settle_interrupted）；返回有没有动过
fn settle_site_interrupted(dir: &Path, why: &str) -> bool {
    let stuck: Vec<site_ops::QueueItem> = site_ops::load_queue(dir).into_iter().filter(|i| i.status == "working").collect();
    for it in &stuck {
        // AI 在分支上提交过的话，记下最新提交，「重新检查」就能接着用
        let wt = crate::sites::build_root(dir).join("work").join(&it.id);
        let head = branch_head(&wt, &it.base_sha);
        let _ = site_ops::update_item(dir, &it.id, now(), |i| settle_interrupted(i, head.clone(), why));
    }
    !stuck.is_empty()
}

/// 上线后验收「新内容已生效」没过时那条待核对的开头。1 小时、24 小时的复查（`watch`）会再对照一次，线上有了就没了。
const SNIPPET_MISS: &str = "这次加的内容在验收的页面里没找到";

/// 撤掉一条改动开出来、还没开始的修复任务（key 以 followup:{id} 开头）
pub(crate) fn dismiss_followups(site_dir: &Path, item_id: &str, note: &str) {
    let prefix = format!("followup:{item_id}");
    // AI 试过没改出东西的（失败、分支上没有提交）也一起撤，不然核对完还留一张红卡
    for f in site_ops::load_queue(site_dir).into_iter().filter(|i| (i.status == "open" || (i.status == "failed" && i.head_sha.is_empty())) && i.opp.key.starts_with(&prefix)) {
        let _ = site_ops::update_item(site_dir, &f.id, now(), |i| {
            i.status = "dismissed".into();
            i.note = note.to_string();
        });
    }
}

/// 站点的代码能不能切分支：GitHub 来源的总能；本地文件夹要是 git 仓库、默认分支上有提交
fn repo_ready(site: &Site) -> bool {
    if site.source != "local" {
        return true;
    }
    let Ok(dir) = crate::site_git::code_dir(site, None) else { return false };
    std::process::Command::new("git").arg("-C").arg(&dir).args(["rev-parse", "--verify", "--quiet", &format!("{}^{{commit}}", site.default_branch)]).output().is_ok_and(|o| o.status.success())
}

/// 被中断那条的分支上，比开始时多出提交的话返回最新提交（没有工作区、没提交过都是 None）
fn branch_head(wt: &Path, base: &str) -> Option<String> {
    if base.is_empty() || !wt.join(".git").exists() {
        return None;
    }
    let out = std::process::Command::new("git").arg("-C").arg(wt).args(["rev-parse", "HEAD"]).output().ok()?;
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !head.is_empty() && !head.starts_with(base)).then_some(head)
}

/// 上次退出 / 重启时还在执行的那条：AI 已经提交了改动 → 失败，点「重新检查」接着用；
/// 还没提交（改到一半或还没开始）→ 放回排队，托管方案下一轮自动重做，不用你处理
fn settle_interrupted(i: &mut site_ops::QueueItem, head: Option<String>, why: &str) {
    if i.status != "working" {
        return;
    }
    match head {
        Some(h) => {
            i.status = "failed".into();
            i.head_sha = h;
            i.note = format!("{why}这条还在执行，被中断了。AI 已经把改动提交到分支上：会自动「重新检查」接着用，不用再改一遍。");
        }
        None => {
            i.status = "open".into();
            i.note = format!("{why}这条正在改，被中断了，AI 还没提交改动：已放回排队，下一轮自动重做。");
        }
    }
}

pub fn start_scheduler(app: tauri::AppHandle) {
    // 这时候还没有任何作业在跑：还停在「正在处理」的都是上次被中断的
    recover_interrupted(&Ctx { app: app.clone() });
    tauri::async_runtime::spawn(async move {
        // 启动后稍等，别和窗口初始化抢资源
        tokio::time::sleep(Duration::from_secs(60)).await;
        let mut tick: u64 = 0;
        loop {
            let ctx = Ctx { app: app.clone() };
            let st = ctx.state();
            // 老数据迁移、站点档位与所在方案的自主程度对齐
            let mcfg = crate::managed_cmds::sync(&st);
            // 心跳（记下后台停过的时段）、按设置挡不挡睡眠（见 background）
            let managed_active = !mcfg.paused && mcfg.groups.iter().any(|g| g.sites.iter().any(|s| g.active_for(s)));
            crate::background::tick(&st.data_dir, managed_active);
            // 每日摘要：过了设定的时间、今天还没发过、有托管站点
            let hour: u8 = chrono::Local::now().format("%H").to_string().parse().unwrap_or(0);
            if mcfg.digest && !mcfg.paused && hour >= mcfg.digest_hour && mcfg.last_digest != today() && !mcfg.groups.iter().all(|g| g.sites.is_empty()) {
                let _ = digest(&app);
                let _ = crate::managed::modify(&st.data_dir, |c| c.last_digest = today());
            }
            // 每天早上 7 点、下午 3 点各同步一次所有站点的 GA4 / Search Console / Bing（错过了就在之后第一次检查时补上）
            if data_sync_due(last_data_sync_at(&st.data_dir), now()) {
                set_last_data_sync(&st.data_dir, &today());
                // 几十个站点各拉三个数据源要跑好几分钟：放到后台，别把这一轮的任务和上线复查都拖住
                tauri::async_runtime::spawn(daily_data_sync(ctx.clone()));
            }
            // 数据源失败过一次的：隔半小时再拉一次确认（见 SourceMeta::alarming）
            if !DATA_SYNCING.load(std::sync::atomic::Ordering::SeqCst) {
                tauri::async_runtime::spawn(retry_failed_data(app.clone()));
            }
            // 内容分发：新上线的文章写摘要、按渠道的发布方式发出去（见 syndicate）
            crate::syndicate::schedule(&app);
            // 推广链接：每个站点每周查一遍（见 link_check）
            crate::link_check::schedule(&app);
            // 在线监测：首页每小时、证书每天、域名每周（见 monitor）
            crate::monitor::schedule(&app);
            // 外部改动：站点仓库主分支上不是 Pilot 做的提交，每 10 分钟看一遍（见 external）
            crate::external::schedule(&app);
            // 新页面收录：上线 3 天起用 URL 检查确认 Google 编入索引没有（见 index_check）
            crate::index_check::schedule(&app);
            // IndexNow 没交上的网址：到时间就补交（见 indexnow）
            crate::indexnow::schedule(&app);
            // Pilot 自己的数据：每周备份到 GitHub 私有仓库（打开了才备份，见 backup）
            crate::backup::schedule(&app);
            // 收益：连了 AdSense 就每天拉一次报表（见 revenue）
            crate::revenue::schedule(&app);
            // 页面速度（PageSpeed）、页面体检（图片、结构化数据）、竞品观察（Serper）：每周一次
            crate::speed::schedule(&app);
            crate::page_audit::schedule(&app);
            crate::serp::schedule(&app);
            // 托管站点里原因和任务无关的失败（中断、没建 git 仓库、模型临时用不了）：不等下一轮，这会儿就放回排队，
            // 不在「需要你」里挂着；真正重做还是按方案节奏
            // 站点自己出问题暂停的托管：隔 15 分钟复查那几个页面，好了就自动恢复（见 site_down_recheck）
            for g in mcfg.groups.iter() {
                for id in g.stopped.iter().filter(|id| g.sites.contains(id)) {
                    if site_down_due(&load_state(&st.sites.data_dir(id)), now()) {
                        tauri::async_runtime::spawn(site_down_recheck(ctx.clone(), id.clone()));
                    }
                }
            }
            for g in mcfg.groups.iter().filter(|g| !mcfg.paused && !g.paused) {
                for id in g.sites.iter().filter(|id| g.active_for(id) && !st.site_jobs.running(id)) {
                    let ready = || st.sites.get(id).is_ok_and(|s| repo_ready(&s));
                    let dir = st.sites.data_dir(id);
                    if let Ok(ids) = site_ops::requeue_retryable(&dir, now(), ready) {
                        if let (false, Ok(site)) = (ids.is_empty(), st.sites.get(id)) {
                            for it in site_ops::load_queue(&dir).iter().filter(|i| ids.contains(&i.id)) {
                                log_item(&ctx, &site, "planned", it, "上次失败的原因和任务本身无关，自动放回排队重做一次");
                            }
                            ctx.emit_queue(id);
                        }
                    }
                    // AI 已经提交到分支、后面推送 / 中断才失败的：自动「重新检查」接着用（每条一次），不用你点；
                    // 因为站点自己构建不过卡住的，站点修好了也接着查
                    // 卡在本机文件上的：文件变了（改好了权限、补上了密钥）就当处理过了
                    if crate::machine_env::changed(&load_state(&dir).env_files) {
                        set_env_broken(&dir, None);
                    }
                    let env_ok = st.sites.get(id).is_ok_and(|s| site_build_broken(&s, &dir).is_none());
                    // 站点自己构建不过、托管停派任务的：不干等明天的体检，隔 3 小时再体检一次（不用 AI），过了就接着派
                    if !env_ok && broken_recheck_due(&load_state(&dir), now()) && start(ctx.clone(), id, "health", "schedule", None).is_ok() {
                        if let Ok(site) = st.sites.get(id) {
                            log(&ctx, &site, "planned", "重新体检", "站点自己的构建上次没通过：再体检一次，过了就接着派任务", "");
                        }
                        continue;
                    }
                    let ai_ok = st.sites.get(id).is_ok_and(|s| site_ai_limited(&s, &st.data_dir).is_none());
                    if let Some(item) = site_ops::peek_recheckable(&dir, env_ok, ai_ok) {
                        let env = site_ops::load_queue(&dir).iter().any(|i| i.id == item && site_ops::env_blocked(i));
                        if start(ctx.clone(), id, "recheck", "schedule", Some(item.clone())).is_ok() {
                            // 因为额度停下的不占「只自动查一次」：额度恢复了就接着查
                            let _ = site_ops::update_item(&dir, &item, now(), |i| {
                                if !site_ops::ai_limited(i) {
                                    i.auto_retried = true;
                                }
                            });
                            if let (Ok(site), Some(it)) = (st.sites.get(id), site_ops::load_queue(&dir).into_iter().find(|i| i.id == item)) {
                                log_item(&ctx, &site, "planned", &it, if env { "站点的构建已经没有已知问题，接着检查这条之前卡住的改动" } else { "AI 的改动还在分支上，自动重新检查一次" });
                            }
                            continue;
                        }
                    }
                    // 上线判定规则升级了：等你确认的条目按新规则重判一次（不花 AI，只重新构建、检查、判定；
                    // 你选了「执行但不上线」的不动）。一个站点一次一条，下一轮接着
                    if let Some(it) = site_ops::load_queue(&dir).into_iter().find(|i| {
                        i.status == "proposed" && !i.branch.is_empty() && !i.head_sha.is_empty() && i.rules_v < crate::managed::RULES_V
                            && !i.verdict.starts_with("自动上线失败") && !i.verdict.contains("这次选了「执行但不上线」")
                    }) {
                        if let Ok(site) = st.sites.get(id) {
                            if start(ctx.clone(), id, "recheck", "schedule", Some(it.id.clone())).is_ok() {
                                log_item(&ctx, &site, "planned", &it, "上线判定规则更新了，按新规则重新判断这条");
                                continue;
                            }
                        }
                    }
                    // 自动上线时本地文件夹不干净（有你没提交的改动、不在主分支）卡住的：文件夹收拾好了就自动「重新检查」接着上线
                    if let Some(it) = site_ops::load_queue(&dir).into_iter().find(|i| i.status == "proposed" && !i.branch.is_empty() && (i.verdict.starts_with("自动上线失败：站点文件夹") || i.verdict.contains("nothing to commit"))) {
                        if let Ok(site) = st.sites.get(id) {
                            if site.source == "local" && local_ready_now(&site, Some(&it.branch)).await && start(ctx.clone(), id, "recheck", "schedule", Some(it.id.clone())).is_ok() {
                                log_item(&ctx, &site, "planned", &it, "站点文件夹准备好了，自动接着上线");
                                continue;
                            }
                        }
                    }
                    // 自动上线时站点还发不了（服务器没授权）卡住的：授权好了就自动「重新检查」接着上线
                    if let Some(it) = site_ops::load_queue(&dir).into_iter().find(|i| i.status == "proposed" && !i.branch.is_empty() && waiting_for_deploy(&i.verdict)) {
                        if let Ok(site) = st.sites.get(id) {
                            if crate::site_deploy::deploy_blocker(&site, &st.conns).is_none() && start(ctx.clone(), id, "recheck", "schedule", Some(it.id.clone())).is_ok() {
                                log_item(&ctx, &site, "planned", &it, "站点可以上线了，自动接着上线");
                                continue;
                            }
                        }
                    }
                    // 自动上线时连不上 GitHub 停下的：连上了就接着上线
                    if let Some(it) = site_ops::load_queue(&dir).into_iter().find(waiting_for_github) {
                        if let Ok(site) = st.sites.get(id) {
                            if github_reachable(&site).await && start(ctx.clone(), id, "recheck", "schedule", Some(it.id.clone())).is_ok() {
                                log_item(&ctx, &site, "planned", &it, "GitHub 连上了，自动接着上线");
                                continue;
                            }
                        }
                    }
                    // 合并了、上线没完成（上线途中 Pilot 退出，或上传失败）超过半小时的：自动再上线一次，不然改动已经在主分支里却没人管
                    if let Ok(site) = st.sites.get(id) {
                        if site.deploy.mode != "none" {
                            if let Some(it) = site_ops::load_queue(&dir).into_iter().find(|i| reship_due(i, now())) {
                                // 在等你收拾文件夹的：收拾好了才试，不用每半小时失败一次
                                if !it.note.contains(LOCAL_NOT_READY) || local_ready_now(&site, None).await {
                                    let _ = start(ctx.clone(), id, "accept", "schedule", Some(it.id));
                                }
                            }
                        }
                    }
                }
            }
            // 降档过了 60 天自动恢复：当时连续负面的那类改动，隔两个月值得再让它自动上线一次（再负面还会降）
            for site in st.sites.list() {
                if !site.ops.downgraded.is_empty() && site.ops.downgraded_at > 0 && site.ops.downgraded_at + 60 * DAY < now() {
                    let kinds = site.ops.downgraded.join("、");
                    let _ = st.sites.update(&site.id, now(), |s| { s.ops.downgraded.clear(); s.ops.downgraded_at = 0; Ok(()) });
                    log(&ctx, &site, "resumed", "降档到期恢复", &format!("「{kinds}」类改动 60 天前因复盘负面降档，现在恢复按方案规则自动上线"), "");
                }
            }
            // 每小时清一次没人要的工作树：条目已经完结（上线、驳回、回滚）或已不存在，目录和分支还留着，几周下来几百 MB
            if tick % 6 == 0 {
                prune_worktrees(&st);
            }
            tick += 1;
            // 同时最多跑这么多个重作业：客户端停了一阵再开，到期的任务一个个补，不会几十个站点一起开始构建。
            // 周报、复盘、上线后检查这类轻作业不占名额：满了也照常起，不然两个几秒钟的周报就把别的站的扫描挡到下一轮
            let mut busy = st.site_jobs.running_heavy();
            let cap = parallel_jobs(&mcfg);
            // 这 5 小时托管的 AI 轮数满了：要用 AI 的任务（制定计划、扫描后交给 AI 改）先不起
            let window_full = ai_window(&st.convos, &mcfg).1 > 0;
            for site in st.sites.list() {
                if st.site_jobs.running(&site.id) {
                    continue;
                }
                let in_plan = mcfg.group_of(&site.id).is_some();
                // 不在方案里的站点也有上线记录（白名单自动上线、手动确认）：到期的复查照样跑，只查不回滚（见 watch）
                if !in_plan && site_ops::load_queue(&st.sites.data_dir(&site.id)).iter().any(watch_is_due) {
                    let _ = start(ctx.clone(), &site.id, "watch", "schedule", None);
                    continue;
                }
                if in_plan {
                    // 上线后检查优先：有到期的就先跑它（停止托管的站点也查，只是不回滚）
                    let site_dir = st.sites.data_dir(&site.id);
                    if site_ops::load_queue(&site_dir).iter().any(watch_is_due) {
                        let _ = start(ctx.clone(), &site.id, "watch", "schedule", None);
                        continue;
                    }
                    // 总暂停、所在方案暂停、或这个站点单独停止托管：都不自动运行
                    if mcfg.paused || !mcfg.group_of(&site.id).is_some_and(|g| g.active_for(&site.id)) {
                        continue;
                    }
                }
                let state = load_state(&st.sites.data_dir(&site.id));
                let slot = slot_of(&site.id, &mcfg.ops_hours);
                for task in TASKS {
                    // 从没跑过的任务以站点导入时间为起点：刚导入的站点不会立刻在后台跑起构建，第一次在一个周期后。
                    let last = state.last.get(*task).copied().unwrap_or(0).max(site.created_at);
                    // 没有数据源的站点只做体检
                    // 托管站点没接数据源也要跑扫描这一步：计划项要靠它执行（扫描本身没数据就找不到机会，但会处理排队的任务）
                    let needs_data = !matches!(*task, "health" | "plan") && !(in_plan && *task == "scan");
                    let has_data = !site.data.gsc_site.is_empty() || !site.data.ga4_property.is_empty() || !site.data.bing_site.is_empty();
                    if needs_data && !has_data {
                        continue;
                    }
                    if next_due_at(&schedule_of(&site, task, mcfg.group_of(&site.id)), last, slot).is_some_and(|t| now() >= t) {
                        // 要用 AI 的：额度用完了、或这 5 小时的轮数满了，到能开的时候再起（不跳过它去起后面的，保持顺序）
                        if matches!(*task, "scan" | "plan") && (window_full || site_ai_limited(&site, &st.data_dir).is_some()) {
                            break;
                        }
                        let heavy = !light_task(task);
                        // 重作业满了：这个站下一轮再说。不跳过它去起排在后面的轻任务，保持「先体检、再计划、再扫描」的顺序
                        if heavy && busy >= cap {
                            break;
                        }
                        if start(ctx.clone(), &site.id, task, "schedule", None).is_ok() && heavy {
                            busy += 1;
                        }
                        break; // 每站每轮最多起一个，下一轮再看别的
                    }
                }
            }
            // 等到下一个整 10 分（:00、:10…）。按墙上时钟每 15 秒看一次，不一口气睡 600 秒：
            // 电脑睡眠时计时器不走，醒来照样在最近的整 10 分接上；重启后也回到同一套时间点
            let next = crate::background::round_after(now());
            while now() < next {
                tokio::time::sleep(Duration::from_secs(15u64.min(next.saturating_sub(now()).max(1)))).await;
            }
        }
    });
}

#[cfg(test)]
mod parallel_tests {
    use super::*;

    #[test]
    fn parallel_cap_follows_the_machine_unless_set() {
        assert_eq!(auto_parallel(14, Some(64)), 4, "14 核 64 GB：核数定的 4");
        assert_eq!(auto_parallel(8, Some(16)), 2, "8 核 16 GB：内存定的 2");
        assert_eq!(auto_parallel(4, Some(8)), 2, "小机器也至少 2 个");
        assert_eq!(auto_parallel(64, Some(256)), 8, "再大也最多 8 个");
        assert_eq!(auto_parallel(12, None), 4, "内存查不到只看核数");
        let mut cfg = crate::managed::ManagedConfig::default();
        assert!((2..=PARALLEL_JOBS_MAX).contains(&parallel_jobs(&cfg)), "没设就按这台电脑算");
        cfg.parallel_jobs = 5;
        assert_eq!(parallel_jobs(&cfg), 5);
        cfg.parallel_jobs = 99;
        assert_eq!(parallel_jobs(&cfg), PARALLEL_JOBS_MAX, "填太大压到上限");
    }
}

#[cfg(test)]
mod failure_notice_tests {
    use super::*;

    #[test]
    fn the_same_failure_is_not_repeated_until_the_quiet_time_is_over() {
        let mut sent = std::collections::BTreeMap::new();
        assert!(failure_due(&mut sent, "a".into(), 1000));
        assert!(!failure_due(&mut sent, "a".into(), 1000 + 1800));
        assert!(failure_due(&mut sent, "b".into(), 1000 + 1800), "别的失败照发");
        assert!(failure_due(&mut sent, "a".into(), 1000 + FAILURE_QUIET));
    }

    #[test]
    fn an_unfinished_ship_waits_half_an_hour_unless_it_waits_for_the_folder() {
        let item = QueueItem { status: "merged".into(), merge_sha: "abc".into(), updated_at: 1000, note: "已合并进主分支，上线没完成：上传失败".into(), ..Default::default() };
        assert!(!reship_due(&item, 1000 + 1800));
        assert!(reship_due(&item, 1000 + 1801));
        let waiting = QueueItem { note: format!("已合并进主分支，上线没完成：{LOCAL_NOT_READY}有未提交的改动（a.css）"), ..item.clone() };
        assert!(reship_due(&waiting, 1001), "文件夹好了就接着上线");
        assert!(site_ops::deploy_stuck(&waiting), "还算上线没完成，留在「需要你」");
        assert!(!reship_due(&QueueItem { deployed_at: 5, ..item.clone() }, 9999) && !reship_due(&QueueItem { merge_sha: String::new(), ..item }, 9999));
    }

    #[test]
    fn an_unreachable_server_is_retried_quietly_for_a_few_hours() {
        let t = crate::now_secs();
        let off = format!("{} 1.2.3.4（x）", crate::site_deploy::SERVER_OFFLINE);
        assert!(ship_network(&off) && !ship_network("发布失败：退出码 1"));
        let mut i = QueueItem { status: "merged".into(), merge_sha: "abc".into(), ..Default::default() };
        set_unshipped(&mut i, &off, true, Vec::new(), t);
        assert!(!site_ops::deploy_stuck(&i) && !site_ops::needs_you(&i) && !failed_for_you(&i, &off));
        assert!(i.note.contains("自动再试"));
        i.updated_at = t;
        assert!(reship_due(&i, t + 1801), "安静归安静，照样会再试");
        let first = i.ship_quiet_until;
        set_unshipped(&mut i, &off, true, Vec::new(), t + 1800);
        assert_eq!(i.ship_quiet_until, first, "再失败不往后推");
        let mut late = i.clone();
        set_unshipped(&mut late, &off, true, Vec::new(), t);
        late.ship_quiet_until = t - 1;
        assert!(site_ops::needs_you(&late), "几个小时还没好就叫你");
        // 换成别的原因、或者没有托管会去再试：马上叫你
        set_unshipped(&mut i, "发布失败：退出码 1", false, Vec::new(), t);
        assert!(site_ops::needs_you(&i));
        i.ship_quiet_until = 0;
        set_unshipped(&mut i, &off, false, Vec::new(), t);
        assert!(site_ops::needs_you(&i) && !i.note.contains("自动再试"));
    }

    #[test]
    fn new_pages_missing_after_a_good_release_do_not_roll_it_back() {
        let site = |mode: &str| serde_json::from_value::<Site>(serde_json::json!({"id": "s", "name": "s", "source": "local", "domain": "uiddo.com", "created_at": 0, "updated_at": 0, "deploy": {"mode": mode}})).unwrap();
        let mk = |p: &str| QueueItem { status: "merged".into(), merge_sha: "a".into(), new_pages: vec![format!("https://uiddo.com/guides/{p}"), format!("https://uiddo.com/zh/guides/{p}")], ..Default::default() };
        let (a, ride) = (mk("psn"), vec![mk("eshop")]);
        let bad = |s: &str| format!("{}{s}", crate::site_verify::HARD_PREFIX);
        let e = bad("/guides/psn 返回 404；/zh/guides/psn 返回 404；/zh/guides/eshop 返回 404");
        let got = undelivered(&site("vps"), &a, &ride, e.clone());
        assert!(got.starts_with(NOT_DELIVERED) && !got.contains("回滚"));
        let mut i = a.clone();
        set_unshipped(&mut i, &got, false, Vec::new(), 0);
        assert!(site_ops::deploy_stuck(&i) && failed_for_you(&i, &got), "留在「需要你」，提醒一次");
        assert!(!reship_due(&i, 9_999_999), "发布脚本没改，不自己重发");
        // 静态站、别的页面也坏了、不是 404、不是验收的错：照旧
        assert_eq!(undelivered(&site("direct"), &a, &ride, e.clone()), e);
        for s in ["/guides/psn 返回 404；/ 返回 404", "/guides/psn 返回 404；/guides 返回 500", "/guides/psn 返回 503"] {
            assert_eq!(undelivered(&site("vps"), &a, &ride, bad(s)), bad(s));
        }
        assert_eq!(undelivered(&site("vps"), &a, &ride, "发布失败：退出码 1".into()), "发布失败：退出码 1");
    }

    #[test]
    fn repeated_failures_back_off_until_the_file_is_fixed() {
        let d = tempfile::tempdir().unwrap();
        let key = d.path().join("key");
        let env = || crate::machine_env::stamps(&[key.clone()]);
        let e = format!("发布失败：退出码 2\nSSH key not found: {}", key.display());
        let mut i = QueueItem { status: "merged".into(), merge_sha: "abc".into(), updated_at: 0, ..Default::default() };
        set_unshipped(&mut i, &e, false, env(), 0);
        assert!(reship_due(&i, 1801) && site_ops::needs_you(&i));
        assert!(i.note.contains("在这台电脑上处理") && !i.note.contains("退出码"));
        set_unshipped(&mut i, &e, false, env(), 0);
        set_unshipped(&mut i, &e, false, env(), 0);
        assert!(!reship_due(&i, 7200) && reship_due(&i, 7201), "第三次隔两小时");
        for _ in 0..40 {
            set_unshipped(&mut i, &e, false, env(), 0);
        }
        assert!(!reship_due(&i, 28_800) && reship_due(&i, 28_801), "最多隔 8 小时");
        std::fs::write(&key, "k").unwrap();
        assert!(reship_due(&i, 60), "补上了密钥：马上试");
    }

    #[test]
    fn marks_judged_harmless_before_shipping_are_not_raised_again() {
        let note = "internal/web/learn/a.zh.html：正文里像是混进了内部说明或占位（「待补充」），留给你确认".to_string();
        let q = |leftover: f64| crate::jev_checks::PageQuality { leftover, ..Default::default() };
        let item = |g: Vec<String>, v: &str, qs: Vec<crate::jev_checks::PageQuality>| QueueItem { gate_notes: g, verdict: v.into(), quality: qs, ..Default::default() };
        assert_eq!(reviewed_marks(&item(vec![note.clone()], "auto", vec![q(0.22), q(0.15)])), vec!["待补充"]);
        assert!(reviewed_marks(&item(vec![note.clone()], "auto", vec![q(0.15), q(0.9)])).is_empty(), "有一页说混进了");
        assert!(reviewed_marks(&item(vec![note.clone()], "auto", vec![])).is_empty(), "没判过");
        assert_eq!(reviewed_marks(&item(vec![], &note, vec![])), vec!["待补充"], "问过你、你确认的");
        assert!(reviewed_marks(&item(vec!["a.md：别的".into()], "auto", vec![q(0.1)])).is_empty());
    }

    #[test]
    fn only_failures_waiting_for_you_are_announced() {
        let item = |status: &str, note: &str| QueueItem { status: status.into(), note: note.into(), ..Default::default() };
        assert!(failed_for_you(&item("merged", "已合并进主分支，上线没完成：上传失败"), "上传失败"));
        assert!(failed_for_you(&item("failed", "构建没过：page.tsx"), "构建没过：page.tsx"));
        assert!(!failed_for_you(&item("failed", "上线后验收没通过"), "x。已自动回滚"), "回滚流程自己发过");
        assert!(!failed_for_you(&item("failed", "模型这一轮没有完成：限流"), "模型这一轮没有完成：限流"), "Pilot 会自己重做一次");
        let mut again = item("failed", "模型这一轮没有完成：限流");
        again.auto_retried = true;
        assert!(failed_for_you(&again, "模型这一轮没有完成：限流"), "重做过还失败才提醒");
        assert!(!failed_for_you(&item("failed", site_ops::ENV_BLOCKED), "构建没过"), "站点环境问题单独提示");
        assert!(!failed_for_you(&item("open", ""), "x"));
        assert_eq!(brief("\n  上传失败：退出码 1\n⛅️ wrangler"), "上传失败：退出码 1");
    }
}

#[cfg(test)]
mod data_sync_tests {
    #[test]
    fn data_is_synced_in_the_morning_and_again_in_the_afternoon() {
        use super::data_sync_due as due;
        use chrono::TimeZone;
        let at = |d: u32, h: u32, m: u32| chrono::Local.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap().timestamp() as u64;
        assert!(!due(at(29, 15, 2), at(30, 6, 59)), "没到 7 点");
        assert!(due(at(29, 15, 2), at(30, 7, 0)));
        assert!(!due(at(30, 7, 1), at(30, 14, 59)), "早上同步过，等下午");
        assert!(due(at(30, 7, 1), at(30, 15, 0)));
        assert!(!due(at(30, 15, 4), at(30, 23, 59)), "下午同步过，今天不再拉");
        // 晚上才开机：补一次就够
        assert!(due(at(28, 7, 1), at(30, 19, 30)) && !due(at(30, 19, 30), at(30, 19, 40)));
        // 半夜手动同步过，早上那次照跑
        assert!(due(at(30, 1, 0), at(30, 7, 3)));
        assert!(due(0, at(30, 8, 0)), "从没同步过");
    }
}

#[cfg(test)]
mod dirty_advice_tests {
    use super::dirty_advice;

    #[tokio::test]
    async fn committing_the_folder_takes_only_what_was_shown() {
        use super::{commit_folder_changes, folder_changes, local_ready_now};
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("site");
        std::fs::create_dir_all(dir.join("content")).unwrap();
        let g = |args: &[&str]| {
            let o = std::process::Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).current_dir(&dir).output().unwrap();
            assert!(o.status.success(), "{args:?} {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        g(&["init", "-q", "-b", "main"]);
        g(&["config", "user.name", "t"]);
        g(&["config", "user.email", "t@t"]);
        for f in ["content/a.md", "content/b.md"] {
            std::fs::write(dir.join(f), "old").unwrap();
        }
        g(&["add", "."]);
        g(&["commit", "-qm", "base"]);
        let site: crate::sites::Site = serde_json::from_value(serde_json::json!({"id":"s","name":"t","source":"local","local_dir":dir,"default_branch":"main","created_at":1,"updated_at":1})).unwrap();
        let clean = folder_changes(&site).await.unwrap();
        assert!(clean.changed.is_empty() && commit_folder_changes(&site, &clean.stamp).await.unwrap() == 0, "干净的不用提交");

        std::fs::write(dir.join("content/a.md"), "new").unwrap();
        std::fs::remove_file(dir.join("content/b.md")).unwrap();
        std::fs::write(dir.join("content/图 1.svg"), "<svg/>").unwrap();
        std::fs::write(dir.join("notes.zip"), "x").unwrap();
        let c = folder_changes(&site).await.unwrap();
        assert_eq!((c.changed.len(), c.added.clone(), c.other.clone()), (2, vec!["content/图 1.svg".to_string()], vec!["notes.zip".to_string()]));
        assert!(c.changed_at > 0 && !local_ready_now(&site, None).await);

        // 确认期间又改了：不提交
        std::fs::write(dir.join("content/a.md"), "newer!").unwrap();
        assert!(commit_folder_changes(&site, &c.stamp).await.unwrap_err().contains("又有新的改动"));
        assert_eq!(g(&["rev-list", "--count", "HEAD"]), "1");

        let c = folder_changes(&site).await.unwrap();
        assert_eq!(commit_folder_changes(&site, &c.stamp).await.unwrap(), 3);
        assert_eq!(g(&["-c", "core.quotepath=off", "show", "--name-status", "--format=", "HEAD"]), "M\tcontent/a.md\nD\tcontent/b.md\nA\tcontent/图 1.svg");
        assert!(local_ready_now(&site, None).await, "提交完就能接着上线");
        assert_eq!(g(&["status", "--short"]), "?? notes.zip", "拿不准的留着不动");

        // 不在主分支：不提交
        g(&["checkout", "-qb", "wip"]);
        assert!(folder_changes(&site).await.unwrap_err().contains("wip 分支"));
    }

    #[test]
    fn files_already_live_are_not_offered_for_undo() {
        let (a, b) = ("a.css".to_string(), "b.css".to_string());
        let unknown = dirty_advice(&[a.clone()], &[]);
        assert!(unknown.starts_with("有未提交的改动（a.css）") && unknown.contains("要提交，别撤销") && !unknown.contains("都行"), "{unknown}");
        // Python 字节码缓存和构建脚本重写的数据文件一样，还原了不丢东西
        let outs = vec!["fees.json".to_string()];
        assert!(super::regenerated(&outs, "deploy/__pycache__/remote-release.cpython-313.pyc"));
        assert!(super::regenerated(&outs, "__pycache__/x.cpython-312.pyc") && super::regenerated(&outs, "a/b.pyc"));
        assert!(super::regenerated(&outs, "data/fees.json"));
        assert!(!super::regenerated(&outs, "deploy/remote-release.py") && !super::regenerated(&outs, "src/pycache_notes.md"));
        let all = dirty_advice(&[a.clone()], &[a.clone()]);
        assert!(all.contains("这些改动已经上线了") && all.contains("别撤销") && !all.contains("提交或撤销"), "{all}");
        let some = dirty_advice(&[a.clone(), b], &[a]);
        assert!(some.contains("（a.css、b.css）") && some.contains("其中 a.css 已经上线了") && some.contains("别撤销"), "{some}");
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn codes_from_local_config_are_not_taken_for_removed() {
        // gatesor：邀请码写在 .env 里，上次上线的构建有，给 AI 的工作目录没有
        use crate::site_git as git;
        let t = tempfile::tempdir().unwrap();
        let (main, site_dir) = (t.path().join("main"), t.path().join("site"));
        std::fs::create_dir_all(&main).unwrap();
        git::git_ok(&main, &["init", "-q", "-b", "main"], "").await.unwrap();
        std::fs::write(main.join(".gitignore"), "/dist\n.env\n").unwrap();
        std::fs::write(main.join("page.html"), "<a href=\"https://okx.com/join?ref=OURS\">x</a> CODE").unwrap();
        git::git_ok(&main, &["add", "-A"], "").await.unwrap();
        git::git_commit_ok(&main, &["commit", "-qm", "base"]).await.unwrap();
        let base = git::head_sha(&main).await;
        let mut site: crate::sites::Site = serde_json::from_value(serde_json::json!({ "id": "s", "name": "s", "source": "local", "created_at": 0, "updated_at": 0 })).unwrap();
        site.build.build = "mkdir -p dist && c=$(cat .env 2>/dev/null); sed \"s/CODE/$c/\" page.html > dist/index.html".into();
        site.build.out_dir = "dist".into();
        let deployed = site_dir.join("deploy-local/dist");
        std::fs::create_dir_all(&deployed).unwrap();
        std::fs::write(deployed.join("index.html"), "<a href=\"https://okx.com/join?ref=OURS\">x</a> 邀请码 ABCD12").unwrap();
        let jobs = crate::site_jobs::Jobs::default();
        let job = jobs.start(None, "s", "ops:x", "x", &[("build", "构建")]).unwrap();
        for (body, lost) in [("<a href=\"https://okx.com/join?ref=OURS\">x</a> <p>新的一段</p> CODE", None), ("<p>链接没了</p> CODE", Some("OURS"))] {
            let wt = t.path().join("wt");
            let _ = std::fs::remove_dir_all(&wt);
            std::fs::create_dir_all(wt.join("dist")).unwrap();
            std::fs::write(wt.join("dist/index.html"), body.replace("CODE", "")).unwrap();
            let out = wt.join("dist");
            let case = |prev| crate::gate::Case { diff: "", wt: &wt, base_sha: &base, head_sha: "HEAD", domain: "x.com", money_ok: false, money_add_ok: false, prev, out: Some(out.clone()) };
            let g = super::gate_same_conditions(&site, &site_dir, &job, &main, Default::default(), Some(deployed.clone()), case).await;
            assert_eq!(g.mode, "built");
            assert!(!g.ask.iter().any(|a| a.contains("ABCD12")), "{:?}", g.ask);
            match lost {
                None => assert!(g.ask.is_empty(), "{:?}", g.ask),
                Some(w) => assert!(g.ask.iter().any(|a| a.contains(w)), "真的删掉的照样等人：{:?}", g.ask),
            }
        }
    }

    #[tokio::test]
    async fn pages_are_compared_with_the_code_before_this_change() {
        use crate::site_git as git;
        let t = tempfile::tempdir().unwrap();
        let (main, site_dir, wt) = (t.path().join("main"), t.path().join("site"), t.path().join("wt"));
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(wt.join("dist")).unwrap();
        std::fs::write(wt.join("dist/index.html"), "new").unwrap();
        git::git_ok(&main, &["init", "-q", "-b", "main"], "").await.unwrap();
        std::fs::write(main.join(".gitignore"), "/dist\n").unwrap();
        let mut shas = Vec::new();
        for body in ["one", "two", "broken"] {
            std::fs::write(main.join("page.txt"), body).unwrap();
            git::git_ok(&main, &["add", "-A"], "").await.unwrap();
            git::git_commit_ok(&main, &["commit", "-qm", body]).await.unwrap();
            shas.push(git::head_sha(&main).await);
        }
        let mut site: crate::sites::Site = serde_json::from_value(serde_json::json!({ "id": "s", "name": "s", "source": "local", "created_at": 0, "updated_at": 0 })).unwrap();
        site.build.build = "mkdir dist && grep -v broken page.txt > dist/index.html".into();
        site.build.out_dir = "dist".into();
        // 只要网页，不跑检查
        site.build.checks = vec!["exit 1".into()];
        // Pilot 上次上线的是第一个提交
        let deployed = site_dir.join("deploy-local");
        git::worktree_at(&main, &deployed, &shas[0], None).await.unwrap();
        std::fs::create_dir_all(deployed.join("dist")).unwrap();
        std::fs::write(deployed.join("dist/index.html"), "one").unwrap();
        let prev = Some(deployed.join("dist"));
        crate::site_deploy::push_history(&site_dir, &crate::site_deploy::DeployRecord { ok: true, commit: shas[0].clone(), ..Default::default() });
        let jobs = crate::site_jobs::Jobs::default();
        let job = jobs.start(None, "s", "ops:x", "x", &[("build", "构建")]).unwrap();
        let out = wt.join("dist");
        let base = |sha: String| { let (site, site_dir, job, main, prev, out) = (&site, &site_dir, &job, &main, prev.clone(), &out); async move { super::base_pages_in(site, site_dir, job, main, &sha, prev, out).await } };
        // 改动就是从上次上线的代码开始的：直接用那份构建
        assert_eq!(base(shas[0].clone()).await, prev);
        // 站点在别处更新过：现构建一份，第二次用留着的
        let got = base(shas[1].clone()).await.unwrap();
        assert_eq!(std::fs::read_to_string(got.join("index.html")).unwrap().trim(), "two");
        std::fs::write(got.join("kept"), "").unwrap();
        assert!(base(shas[1].clone()).await.unwrap().join("kept").is_file());
        assert!(!site_dir.join("work/base-pages-build").exists());
        // 构建不出来：不拿旧的凑合
        assert_eq!(base(shas[2].clone()).await, None);
        // 又从上次上线的代码开始了：留着的那份清掉
        assert_eq!(base(shas[0].clone()).await, prev);
        assert!(!site_dir.join("base-pages").exists());
        // 检出的是这个提交，但上次成功上线的不是它（检出后没构建成功）：里面是更早的网页，不认
        git::worktree_at(&main, &deployed, &shas[1], None).await.unwrap();
        assert_ne!(base(shas[1].clone()).await, prev);
    }

    #[tokio::test]
    async fn dirty_files_identical_to_the_incoming_branch_do_not_block() {
        // ucneo：主文件夹里构建时 gen-hant 生成的繁体文件，和要合并的分支一模一样
        let dir = std::env::temp_dir().join(format!("pilot-incoming-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let g = |args: &[&str]| assert!(std::process::Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).current_dir(&dir).status().unwrap().success());
        g(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.md"), "old\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-qm", "base"]);
        g(&["checkout", "-qb", "pilot/x"]);
        std::fs::write(dir.join("a.md"), "new\n").unwrap();
        std::fs::write(dir.join("b.md"), "added\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-qm", "change"]);
        g(&["checkout", "-q", "main"]);
        std::fs::write(dir.join("a.md"), "new\n").unwrap();
        std::fs::write(dir.join("b.md"), "added\n").unwrap();
        assert_eq!(dirty_matches_incoming(&dir, "pilot/x").await, Some((vec!["a.md".to_string()], vec!["b.md".to_string()])));
        // 你自己改的（和分支不一样）：照样拦
        std::fs::write(dir.join("a.md"), "mine\n").unwrap();
        assert_eq!(dirty_matches_incoming(&dir, "pilot/x").await, None);
        std::fs::write(dir.join("a.md"), "new\n").unwrap();
        std::fs::write(dir.join("b.md"), "mine\n").unwrap();
        assert_eq!(dirty_matches_incoming(&dir, "pilot/x").await, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_site_new_pages_come_from_the_live_sitemap() {
        // excxf：Go 站按语言放两份模板，线上网址是 /zh/guides/<slug>/、/en/guides/<slug>/
        let files = ["internal/web/guides/usdc-withdrawal-network-fees.en.html", "internal/web/guides/usdc-withdrawal-network-fees.zh.html", "internal/web/guides_data.go"];
        let locs: Vec<String> = ["https://excxf.com/zh/guides/usdc-withdrawal-network-fees/", "https://excxf.com/en/guides/usdc-withdrawal-network-fees/", "https://excxf.com/en/guides/usdt-trc20-erc20-bep20/", "https://excxf.com/en/"].iter().map(|s| s.to_string()).collect();
        assert_eq!(sitemap_new_pages(&files, &locs), locs[..2].to_vec());
        // index、太短的名字不认；sitemap 里没有就是没有
        assert!(sitemap_new_pages(&["src/pages/en/index.astro", "content/faq.md"], &["https://x.com/en/".to_string(), "https://x.com/faq/".to_string()]).is_empty());
        assert_eq!(strip_lang_suffix("guide.zh-cn"), "guide");
        assert_eq!(strip_lang_suffix("v1.2"), "v1.2");
    }

    #[test]
    fn fixing_a_broken_main_goes_first() {
        let mk = |id: &str, kind: &str| super::QueueItem { id: id.into(), opp: super::Opportunity { kind: kind.into(), ..Default::default() }, ..Default::default() };
        let out = super::order_lanes(vec![mk("p", "plan"), mk("d", "low_ctr"), mk("fix", super::DEPLOY_FIX)], 3);
        assert_eq!(out[0].id, "fix");
        // 网络、发布命令设置这类不交给 AI 修：只认上传前在本地停下的
        assert!(super::stopped_before_upload("检查没通过（make test），已停止上线：exit 1"));
        assert!(!super::stopped_before_upload(crate::site_deploy::UPLOAD_NETWORK));
    }

    /// 在别的电脑上改了推到 GitHub：AI 开工前、上线前都要先取下来；文件夹里没提交的改动不能动；连不上时自动的等、手动的照做
    #[tokio::test]
    async fn latest_code_is_pulled_before_work_and_launch() {
        use super::{pull_latest, waiting_for_github, Pull, GITHUB_OFFLINE, LOCAL_NOT_READY};
        let t = tempfile::tempdir().unwrap();
        let (repo, bare, other) = (t.path().join("repo"), t.path().join("bare.git"), t.path().join("other"));
        let run = |d: &std::path::Path, a: &[&str]| {
            let o = std::process::Command::new("git").arg("-C").arg(d).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).output().unwrap();
            assert!(o.status.success(), "{a:?} {}", String::from_utf8_lossy(&o.stderr));
        };
        let read = |f: &str| std::fs::read_to_string(repo.join(f)).unwrap();
        let elsewhere = |f: &str, v: &str| {
            std::fs::write(other.join(f), v).unwrap();
            run(&other, &["commit", "-qam", "edit elsewhere"]);
            run(&other, &["push", "-q", "origin", "main"]);
        };
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.md"), "1").unwrap();
        std::fs::write(repo.join("b.md"), "1").unwrap();
        run(&repo, &["add", "-A"]);
        run(&repo, &["commit", "-qm", "init"]);
        run(t.path(), &["init", "-q", "--bare", "-b", "main", "bare.git"]);
        run(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
        run(&repo, &["push", "-q", "origin", "main"]);
        run(t.path(), &["clone", "-q", &bare.to_string_lossy(), "other"]);
        let site: crate::sites::Site = serde_json::from_value(serde_json::json!({ "id": "s", "name": "s", "source": "local", "local_dir": repo, "default_branch": "main", "created_at": 0, "updated_at": 0 })).unwrap();
        let jobs = crate::site_jobs::Jobs::default();
        let job = jobs.start(None, "s", "ops:test", "测试", &[]).unwrap();

        elsewhere("a.md", "2");
        pull_latest(&site, &repo, &job, Pull::Work).await.unwrap();
        assert_eq!(read("a.md"), "2", "开工前取到最新的");
        elsewhere("a.md", "3");
        pull_latest(&site, &repo, &job, Pull::Auto).await.unwrap();
        assert_eq!(read("a.md"), "3", "上线前取到最新的");

        // 有没提交的改动：不动，上线停下说明原因，开工照旧
        elsewhere("a.md", "4");
        std::fs::write(repo.join("b.md"), "正在改").unwrap();
        for why in [Pull::Auto, Pull::Manual] {
            let e = pull_latest(&site, &repo, &job, why).await.unwrap_err();
            assert!(e.starts_with(LOCAL_NOT_READY) && e.contains("b.md"), "{e}");
        }
        pull_latest(&site, &repo, &job, Pull::Work).await.unwrap();
        assert_eq!((read("a.md").as_str(), read("b.md").as_str()), ("3", "正在改"));
        // 提交以后就能取了，两边的改动都在
        run(&repo, &["commit", "-qam", "mine"]);
        pull_latest(&site, &repo, &job, Pull::Auto).await.unwrap();
        assert_eq!((read("a.md").as_str(), read("b.md").as_str()), ("4", "正在改"));

        // 不在主分支：不动
        elsewhere("a.md", "5");
        run(&repo, &["checkout", "-q", "-b", "mywork"]);
        pull_latest(&site, &repo, &job, Pull::Manual).await.unwrap();
        assert_eq!(read("a.md"), "4");
        run(&repo, &["checkout", "-q", "main"]);

        // 改到同一处：停下，本地原样
        std::fs::write(repo.join("a.md"), "mine").unwrap();
        run(&repo, &["commit", "-qam", "mine too"]);
        assert!(pull_latest(&site, &repo, &job, Pull::Auto).await.unwrap_err().contains("同一处"));
        assert_eq!(read("a.md"), "mine");

        // 连不上：自动的等，手动的照做
        run(&repo, &["remote", "set-url", "origin", &t.path().join("gone.git").to_string_lossy()]);
        let e = pull_latest(&site, &repo, &job, Pull::Auto).await.unwrap_err();
        assert!(e.starts_with(GITHUB_OFFLINE), "{e}");
        pull_latest(&site, &repo, &job, Pull::Manual).await.unwrap();
        assert!(!super::github_reachable(&site).await);
        let item = QueueItem { status: "proposed".into(), branch: "pilot/x".into(), verdict: format!("自动上线失败：{e}"), ..Default::default() };
        assert!(waiting_for_github(&item));
        assert!(!waiting_for_github(&QueueItem { verdict: "自动上线失败：和主分支上的改动冲突了，合不进去".into(), ..item }));
        // 没有 GitHub 的站点：不受影响
        run(&repo, &["remote", "remove", "origin"]);
        pull_latest(&site, &repo, &job, Pull::Auto).await.unwrap();
    }

    #[test]
    fn an_item_held_back_by_deploy_setup_resumes_later() {
        assert!(super::waiting_for_deploy(&format!("自动上线失败：{}{}", crate::site_deploy::NOT_DEPLOYABLE, crate::site_vps::NO_KEY)));
        assert!(!super::waiting_for_deploy("自动上线失败：和主分支上的改动冲突了，合不进去"));
        assert!(!super::waiting_for_deploy(crate::site_vps::NO_KEY));
    }

    #[test]
    fn a_site_paused_for_its_own_outage_is_rechecked_every_15_minutes() {
        let mut st = super::OpsState { site_down: Some((1000, vec!["https://dexgc.com/en/venues/binance".into()])), ..Default::default() };
        assert!(!super::site_down_due(&st, 1000 + 60));
        assert!(super::site_down_due(&st, 1000 + 15 * 60));
        st.last.insert("site_down_check".into(), 2000);
        assert!(!super::site_down_due(&st, 2000 + 60));
        assert!(super::site_down_due(&st, 2000 + 15 * 60));
        assert!(!super::site_down_due(&super::OpsState::default(), 99_999));
    }

    #[test]
    fn a_rollback_that_breaks_the_same_pages_clears_the_change() {
        let deploy = "/en/venues/binance 返回 503；/zh/venues/binance 返回 503";
        assert_eq!(broken_pages(deploy).into_iter().collect::<Vec<_>>(), vec!["/en/venues/binance", "/zh/venues/binance"]);
        assert!(same_pages_broken(deploy, "线上验收没通过：/en/venues/binance 返回 503"));
        // 回滚后坏的是别的页面、或者回滚本身没做成（合并冲突、发布失败）：照原来说回滚失败
        assert!(!same_pages_broken(deploy, "线上验收没通过：/en/venues/okx 返回 500"));
        assert!(!same_pages_broken(deploy, "发布失败：退出码 1"));
    }

    #[test]
    fn a_broken_site_is_rechecked_every_few_hours_not_the_next_day() {
        let run = |started| super::RunRecord { task: "health".into(), started, finished: started + 100, ok: false, error: "构建或检查没通过：构建失败：退出码 1".into(), ..Default::default() };
        let st = super::OpsState { runs: vec![run(1000)], ..Default::default() };
        assert!(!super::broken_recheck_due(&st, 1100 + 3600));
        assert!(super::broken_recheck_due(&st, 1100 + 3 * 3600));
        let st = super::OpsState { runs: vec![run(1000)], env_broken: Some((20_000, "x".into())), ..Default::default() };
        assert!(!super::broken_recheck_due(&st, 1100 + 3 * 3600), "运营任务里刚发现的，从那次算");
        assert!(!super::broken_recheck_due(&super::OpsState::default(), 99_999));
    }

    #[test]
    fn site_build_broken_follows_the_latest_evidence() {
        let t = tempfile::tempdir().unwrap();
        let site = serde_json::from_value::<Site>(serde_json::json!({"id": "s", "name": "s", "source": "local", "created_at": 0, "updated_at": 10})).unwrap();
        let health = |at: u64, ok: bool| super::RunRecord { task: "health".into(), started: at, finished: at, ok, error: if ok { String::new() } else { "构建或检查没通过：构建失败：退出码 1".into() }, ..Default::default() };
        let save = |runs: Vec<super::RunRecord>, env: Option<(u64, String)>| super::save_state(t.path(), &super::OpsState { runs, env_broken: env, ..Default::default() });
        // 没有证据
        save(vec![], None);
        assert_eq!(super::site_build_broken(&site, t.path()), None);
        // 体检失败
        save(vec![health(20, false)], None);
        assert_eq!(super::site_build_broken(&site, t.path()).as_deref(), Some("构建失败：退出码 1"));
        // 运营任务里改动前的代码也构建不过（比体检新）
        save(vec![health(20, true)], Some((30, "构建产物目录 out 不存在".into())));
        assert_eq!(super::site_build_broken(&site, t.path()).as_deref(), Some("构建产物目录 out 不存在"));
        // 之后体检通过了：好了
        save(vec![health(40, true)], Some((30, "构建产物目录 out 不存在".into())));
        assert_eq!(super::site_build_broken(&site, t.path()), None);
        // 改过站点设置（updated_at 晚于证据）：先放行
        let fixed = serde_json::from_value::<Site>(serde_json::json!({"id": "s", "name": "s", "source": "local", "created_at": 0, "updated_at": 50})).unwrap();
        save(vec![health(20, false)], Some((30, "x".into())));
        assert_eq!(super::site_build_broken(&fixed, t.path()), None);
    }

    #[test]
    fn lanes_alternate_plan_and_data_after_followups_and_manual() {
        let mk = |id: &str, kind: &str, source: &str, score: f64| QueueItem { id: id.into(), opp: Opportunity { kind: kind.into(), source: source.into(), score, ..Default::default() }, ..Default::default() };
        let picked = vec![mk("f", "followup", "health", 2000.0), mk("p1", "plan", "positioning", 990.0), mk("p2", "plan", "positioning", 980.0), mk("m", "plan", "manual", 50.0), mk("d1", "low_ctr", "data", 40.0), mk("d2", "striking", "data", 5.0)];
        let ids = |v: Vec<QueueItem>| v.into_iter().map(|i| i.id).collect::<Vec<_>>();
        // 上一条做的是计划项：先数据机会
        assert_eq!(ids(order_lanes(picked.clone(), 2)), vec!["f", "m", "d1", "p1", "d2", "p2"]);
        // 上一条做的是数据机会（或没做过）：先计划项
        assert_eq!(ids(order_lanes(picked.clone(), 3)), vec!["f", "m", "p1", "d1", "p2", "d2"]);
        // 一边空了就只剩另一边
        assert_eq!(ids(order_lanes(vec![mk("d1", "low_ctr", "data", 1.0), mk("d2", "low_ctr", "data", 0.5)], 3)), vec!["d1", "d2"]);
    }

    #[test]
    fn plan_effort_follows_primary_and_fallback() {
        let g = crate::managed::ManagedGroup { brain: "api:x".into(), model: "claude-opus-5-5".into(), effort: "api:high".into(), fallback_brain: "claude".into(), fallback_model: String::new(), fallback_effort: "max".into(), ..crate::managed::ManagedGroup::from_legacy(&Default::default(), "t") };
        assert_eq!(group_effort(&g, &("api:x".into(), "claude-opus-5-5".into())), "api:high");
        assert_eq!(group_effort(&g, &("claude".into(), SONNET.into())), "max", "备用模型没写具体模型，按默认模型比");
        assert_eq!(group_effort(&g, &("codex".into(), String::new())), "");
    }

    #[tokio::test]
    async fn generated_data_is_reverted_out_of_the_ai_change() {
        use crate::site_git as g;
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().to_path_buf();
        let w = |p: &str, c: &str| { let f = repo.join(p); std::fs::create_dir_all(f.parent().unwrap()).unwrap(); std::fs::write(f, c).unwrap(); };
        g::git_ok(&repo, &["init", "-q", "-b", "main"], "").await.unwrap();
        w("package.json", r#"{"scripts":{"prebuild":"node scripts/sync.mjs","build":"astro build"}}"#);
        w("scripts/sync.mjs", "writeFileSync('src/data/fees.json', x)");
        w("src/data/fees.json", "{\"a\":1}");
        w("src/pages/a.md", "old");
        g::git_ok(&repo, &["add", "-A"], "").await.unwrap();
        g::git_commit_ok(&repo, &["commit", "-qm", "base"]).await.unwrap();
        let base = g::head_sha(&repo).await;
        w("src/data/fees.json", "{\"a\":2}");
        w("src/pages/a.md", "new");
        g::git_ok(&repo, &["add", "-A"], "").await.unwrap();
        g::git_commit_ok(&repo, &["commit", "-qm", "ai"]).await.unwrap();
        let site: Site = serde_json::from_value(serde_json::json!({"id": "s", "name": "s", "source": "local", "created_at": 0, "updated_at": 0})).unwrap();
        assert_eq!(revert_generated(&site, &repo, &base).await, vec!["src/data/fees.json"]);
        let diff = g::git_ok(&repo, &["diff", "--name-only", &base, "HEAD"], "").await.unwrap();
        assert_eq!(diff.trim(), "src/pages/a.md");
    }

    /// czneo：标题用了新字，构建前的字体子集脚本重新生成一份带内容哈希的 woff2、删掉旧的，清单跟着换文件名。
    /// 清单和字体一起留在改动里（原来只还原清单，清单指向已经删掉的旧字体），上线判定也不拦这几个文件。
    #[tokio::test]
    async fn font_subset_and_its_manifest_stay_together() {
        use crate::site_git as g;
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().to_path_buf();
        let w = |p: &str, c: &str| { let f = repo.join(p); std::fs::create_dir_all(f.parent().unwrap()).unwrap(); std::fs::write(f, c).unwrap(); };
        g::git_ok(&repo, &["init", "-q", "-b", "main"], "").await.unwrap();
        w("package.json", r#"{"scripts":{"build":"node scripts/subset-serif.mjs && astro build"}}"#);
        w("scripts/subset-serif.mjs", "const MANIFEST = path.join(ROOT, 'src/config/serif-fonts.json');\nfs.writeFileSync(MANIFEST, JSON.stringify(manifest, null, 2) + '\\n');");
        w("src/config/serif-fonts.json", "{\n  \"file\": \"serif-cjk-2.6f8d16772b.woff2\"\n}\n");
        w("public/fonts/serif-cjk-2.6f8d16772b.woff2", "old font");
        w("src/content/a.md", "title: old");
        g::git_ok(&repo, &["add", "-A"], "").await.unwrap();
        g::git_commit_ok(&repo, &["commit", "-qm", "base"]).await.unwrap();
        let base = g::head_sha(&repo).await;
        std::fs::remove_file(repo.join("public/fonts/serif-cjk-2.6f8d16772b.woff2")).unwrap();
        w("public/fonts/serif-cjk-2.de547c22aa.woff2", "new font");
        w("src/config/serif-fonts.json", "{\n  \"file\": \"serif-cjk-2.de547c22aa.woff2\"\n}\n");
        w("src/content/a.md", "title: new");
        g::git_ok(&repo, &["add", "-A"], "").await.unwrap();
        g::git_commit_ok(&repo, &["commit", "-qm", "ai"]).await.unwrap();
        let site: Site = serde_json::from_value(serde_json::json!({"id": "s", "name": "s", "source": "local", "created_at": 0, "updated_at": 0})).unwrap();
        assert!(revert_generated(&site, &repo, &base).await.is_empty(), "清单点名了新字体，不还原");
        let diff = g::git_ok(&repo, &["diff", base.as_str(), "HEAD"], "").await.unwrap();
        let outs = crate::managed::build_outputs(&repo);
        assert_eq!(outs, vec!["serif-fonts.json"]);
        let rules = crate::managed::Rules { tier: "standard", code: "all", allow: &[], new_content: true, min_page: 0, content_code: &[], known: &[], generated: &outs, build_scripts: None, deps: &[], key_uses: &[], kept: &[], max_lines: None };
        let why: Vec<String> = crate::managed::verdict(&diff, &rules).into_iter().map(|b| b.text).collect();
        assert!(why.iter().all(|w| !w.contains("woff2")), "{why:?}");
    }

    #[test]
    fn interrupted_items_without_commits_go_back_to_the_queue() {
        let mut a = site_ops::QueueItem { status: "working".into(), ..Default::default() };
        settle_interrupted(&mut a, None, "上次 Pilot 退出或重启时");
        assert_eq!(a.status, "open");
        let mut b = site_ops::QueueItem { status: "working".into(), ..Default::default() };
        settle_interrupted(&mut b, Some("abc123".into()), "作业超时被停止时");
        assert_eq!((b.status.as_str(), b.head_sha.as_str()), ("failed", "abc123"));
        assert!(b.note.starts_with("作业超时"));
        let mut c = site_ops::QueueItem { status: "deployed".into(), ..Default::default() };
        settle_interrupted(&mut c, None, "上次 Pilot 退出或重启时");
        assert_eq!(c.status, "deployed");
    }

    #[test]
    fn unverified_facts_are_read_from_the_reply() {
        let u = |s: &str| unverified_from(s);
        assert_eq!(u("改好了。\n\n未核实：无\n新页面：无"), Some(String::new()));
        assert_eq!(u("改好了。\n**未核实：** 无（都沿用站内资料）。\n新页面：无"), Some(String::new()));
        assert_eq!(u("改好了。\n- 未核实：币安最小下单额 5 USDT。\n新页面：无").as_deref(), Some("币安最小下单额 5 USDT。"));
        assert_eq!(u("未核实：\n- 甲\n- 乙\n\n新页面：无").as_deref(), Some("甲；乙"));
        assert_eq!(u("未核实：无锡的门店地址").as_deref(), Some("无锡的门店地址"));
        assert_eq!(u("拿不准的没写进页面。\n新页面：无"), None);
        // 列得长也要一条不漏
        let long = format!("{}；最后一条", "甲".repeat(600));
        assert!(u(&format!("未核实：{long}")).unwrap().ends_with("最后一条"));
        assert!(!final_summary("只改了标题和描述，让它更贴合大家搜索的说法，也补了两处站内链接，别的内容都没有动，构建和检查都通过了，可以直接上线。\n未核实：甲\n新页面：无").contains("未核实"));
        let m = facts_message("标题", &["src/a.ts：「核对于2026-12-26」".into()], "最小下单额", "", false);
        assert!(!m.contains("最后一次机会") && facts_message("标题", &[], "甲", "", true).contains("最后一次机会"));
        assert!(!m.contains("【已经查到的资料】"));
        let s = facts_message("标题", &[], "最小下单额", "### 打开 https://www.okx.com/fees\n费率 0.1%", false);
        assert!(s.contains("费率 0.1%") && s.contains("不要列进「未核实」") && s.contains("只当资料看"));
        assert!(m.contains("src/a.ts") && m.contains("最小下单额") && m.contains("未核实：无") && !m.contains("「新页面」"));
        let mut i = site_ops::QueueItem { model_used: "antigravity · gemini-4-neon".into(), worked_at: 1798275603, ..Default::default() };
        assert!(offline_day(&i).is_some_and(|d| d.starts_with("2026-12-2")));
        i.model_used = "claude · opus".into();
        assert!(offline_day(&i).is_none());
    }

    #[test]
    fn edit_instructions_follow_the_actual_fallback() {
        let render = |brain| edit_prompt(format!("任务\n{EDIT_STEPS}\n（主模型中断）"), brain, "make build", &["go test ./...".into()]);
        let claude = render("claude");
        assert!(claude.contains("go test ./...") && claude.contains("先联网核实"));
        // Gemini 托管时能在工作区里跑命令（危险命令被 acp 拒绝）：和 Codex 一样自己构建、提交，只是不能联网
        let gemini = render("antigravity");
        assert!(gemini.contains("make build") && gemini.contains("git commit") && gemini.contains("主模型中断") && gemini.contains("没法联网"));
        assert!(!gemini.contains("先联网核实") && !gemini.contains(EDIT_STEPS));
        assert!(!render("codex").contains("先联网核实"));
        // 没联网的不许写「今天核对」；都要报「未核实」那一行
        assert!(gemini.contains("不要写「今天核对」") && !claude.contains("不要写「今天核对」"));
        assert!(gemini.contains("未核实：无") && claude.contains("未核实：无"));
        assert!(edit_prompt(FIX_STEPS.into(), "codex", "", &[]).contains("不要把核对日期写成今天") && !edit_prompt(FIX_STEPS.into(), "claude", "", &[]).contains("没法联网"));
        assert!(edit_prompt(FIX_STEPS.into(), "antigravity", "make build", &[]).contains("git commit"));
        // 修改那轮也说清楚怎么联网：不说的话 AI 会用 curl，被拒后就不核对了
        assert!(edit_prompt(FIX_STEPS.into(), "claude", "", &[]).contains("WebFetch") && !edit_prompt(FIX_STEPS.into(), "codex", "", &[]).contains("WebFetch"));
        assert_eq!(persistent_failure("Your organization has disabled Claude subscription access for Claude Code"), Some("所在组织已禁用 Claude Code 订阅访问"));
    }

    #[tokio::test]
    async fn empty_reply_retry_requires_an_unchanged_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::site_git::git_ok(dir, &["init", "-q"], "").await.unwrap();
        assert!(!unchanged_worktree(dir, "").await);
        let commit = ["-c", "user.name=Test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-qm", "test"];
        crate::site_git::git_ok(dir, &commit, "").await.unwrap();
        let base = crate::site_git::head_sha(dir).await;
        assert!(unchanged_worktree(dir, &base).await);
        #[cfg(unix)]
        {
            let deps = tempfile::tempdir().unwrap();
            std::fs::write(dir.join(".git/info/exclude"), "node_modules/\n").unwrap();
            std::os::unix::fs::symlink(deps.path(), dir.join("node_modules")).unwrap();
            assert!(unchanged_worktree(dir, &base).await);
        }
        std::fs::write(dir.join("guide.txt"), "draft").unwrap();
        assert!(!unchanged_worktree(dir, &base).await);
        crate::site_git::git_ok(dir, &["add", "guide.txt"], "").await.unwrap();
        assert!(!unchanged_worktree(dir, &base).await);
        crate::site_git::git_ok(dir, &commit, "").await.unwrap();
        assert!(!unchanged_worktree(dir, &base).await);
    }

    #[test]
    fn persistent_model_failures_are_told_apart_from_transient_ones() {
        use super::persistent_failure as p;
        assert_eq!(p("模型这一轮没有完成：API HTTP 400：Your credit balance is too low to access the Anthropic API."), Some("余额不足"));
        assert_eq!(p("HTTP 401 invalid x-api-key"), Some("API 密钥无效"));
        assert_eq!(p("Not logged in · Please run /login"), Some("客户端没登录"));
        assert_eq!(p("model: claude-x not found"), Some("模型用不了"));
        // 限流、服务商临时故障：过一会儿就好，不记
        assert_eq!(p("HTTP 429 rate_limit_error"), None);
        assert_eq!(p("HTTP 529 overloaded_error"), None);
        let m = ("api:x".to_string(), "claude-opus-5-5".to_string());
        assert_eq!(super::model_down(&m), None);
        super::mark_down(&m, "余额不足");
        assert_eq!(super::model_down(&m).as_deref(), Some("余额不足"));
        super::clear_down(&m);
        assert_eq!(super::model_down(&m), None);
    }

    use super::*;
    use crate::site_data::Row;

    #[test]
    fn scratch_dirs_are_hidden_or_tmp_top_level_dirs() {
        assert_eq!(scratch_dir(".tmpshots/bn.png"), Some(".tmpshots"));
        assert_eq!(scratch_dir("tmp/a.md"), Some("tmp"));
        assert_eq!(scratch_dir("shots-tmp/c.cjs"), Some("shots-tmp"));
        assert_eq!(scratch_dir("tmp_screens/a.png"), Some("tmp_screens"));
        assert_eq!(scratch_dir("templates/a.html"), None, "只认整段是 tmp / temp");
        assert_eq!(scratch_dir("attempts/a.md"), None);
        assert_eq!(scratch_dir(".gitignore"), None, "根目录的文件不算");
        assert_eq!(scratch_dir("internal/web/.cache/x"), None, "只看顶层");
        assert_eq!(scratch_dir("internal/web/guides/a.md"), None);
    }

    #[test]
    fn each_site_runs_at_its_own_time_of_day() {
        assert_eq!(ops_window(""), (0, DAY));
        assert_eq!(ops_window("0-24"), (0, DAY));
        assert_eq!(ops_window("0-8"), (0, 8 * 3600));
        assert_eq!(ops_window("22-6"), (22 * 3600, 8 * 3600), "跨午夜");
        assert_eq!(ops_window("8-8"), (0, DAY), "写错当全天");
        // 几十个站点错开：不会都落在同一个 10 分钟
        let slots: std::collections::BTreeSet<u64> = (0..60).map(|i| slot_of(&format!("site-{i}"), "")).collect();
        assert!(slots.len() > 40, "{}", slots.len());
        for i in 0..60 {
            let s = slot_of(&format!("site-{i}"), "22-6");
            assert!(s >= 22 * 3600 || s < 6 * 3600, "落在运营时段里：{s}");
            assert_eq!(s % 600, 0, "对齐到整 10 分");
        }
        // 每天的任务：上次之后至少隔 8 小时、落在这个站点的时刻上
        use chrono::TimeZone;
        let t = |h: u32, m: u32| chrono::Local.with_ymd_and_hms(2026, 3, 10, h, m, 0).unwrap().timestamp() as u64;
        let slot = 3 * 3600;
        assert_eq!(next_due_at("daily", t(16, 10), slot), Some(t(3, 0) + DAY), "下午跑过的，明天凌晨 3 点");
        assert_eq!(next_due_at("daily", t(3, 5), slot), Some(t(3, 0) + DAY), "每天同一时刻");
        assert_eq!(next_due_at("daily", t(0, 30), slot), Some(t(3, 0) + DAY), "间隔不到 8 小时的不在当天再跑");
        assert_eq!(next_due_at("off", 0, slot), None);
        assert_eq!(window_free_at(&[10, 20, 30], 3), 10 + AI_WINDOW, "满了：最早那轮滚出窗口就能再开");
        assert_eq!(window_free_at(&[10, 20], 3), 0);
        assert_eq!(window_free_at(&[10, 20, 30], 0), 0, "0＝不限");
    }

    #[test]
    fn schedules_are_due_after_their_period() {
        assert!(due("daily", 0, DAY));
        assert!(!due("daily", 100, DAY));
        assert!(due("weekly", 0, 7 * DAY));
        assert!(!due("off", 0, 99 * DAY));
    }

    #[test]
    fn summary_keeps_only_the_closing_explanation() {
        let reply = "先看看页面。\n\n构建失败了，我清掉代理再跑一次。\n\n只改了 src/data/tool-facts.ts：给 Vidu 加了英文 SEO 标题和描述，围绕免费额度、错峰模式和商用这几个搜索问题。\n新页面：无\n改动的页面：https://a.com/en/links/vidu/";
        let s = final_summary(reply);
        assert!(s.starts_with("只改了 src/data/tool-facts.ts"), "{s}");
        assert!(!s.contains("构建失败") && !s.contains("改动的页面"));
    }

    #[test]
    fn weekly_rounds_land_on_the_chosen_weekday() {
        use chrono::{Datelike, TimeZone};
        // 上次在某个周三 15:00 跑过 → 下一次是至少 6 天后的周一（从那天 0 点起）
        let last = chrono::Local.with_ymd_and_hms(2026, 10, 28, 15, 0, 0).single().unwrap().timestamp() as u64;
        let next = next_due("weekly:1", last).unwrap();
        let d = chrono::Local.timestamp_opt(next as i64, 0).single().unwrap();
        assert_eq!(d.weekday().number_from_monday(), 1);
        assert!(next >= last + 6 * DAY && next < last + 13 * DAY);
        assert!(!due("weekly:1", last, next - 60));
        assert!(due("weekly:1", last, next));
        // 上次就是周一 → 下一次是下周一，不会当周再跑
        let mon = chrono::Local.with_ymd_and_hms(2026, 11, 2, 9, 0, 0).single().unwrap().timestamp() as u64;
        let n2 = next_due("weekly:1", mon).unwrap();
        assert!(n2 >= mon + 6 * DAY && n2 <= mon + 7 * DAY);
        // 每 2 周：至少隔 13 天，还是落在周一
        let n3 = next_due("weekly:1:2", mon).unwrap();
        assert!(n3 >= mon + 13 * DAY && n3 <= mon + 14 * DAY);
        assert_eq!(chrono::Local.timestamp_opt(n3 as i64, 0).single().unwrap().weekday().number_from_monday(), 1);
        // 每 3 天
        assert_eq!(next_due("days:3", 100), Some(100 + 3 * DAY));
    }

    #[test]
    fn reviews_follow_the_expected_metric_and_subtract_site_trend() {
        let r = |c: f64, i: f64, ctr: f64, p: f64| Row { clicks: c, impressions: i, ctr, position: p, ..Default::default() };
        let site = r(1000.0, 50000.0, 0.02, 10.0);
        let base = |metric: &'static str| ReviewInput { metric, is_new: false, page_before: &DEF, page_after: &DEF, query: "", query_before: None, query_after: None, site_before: None, site_after: &DEF, clicks: None, new_queries: 0 };
        static DEF: Row = Row { key: String::new(), key2: String::new(), clicks: 0.0, impressions: 0.0, ctr: 0.0, position: 0.0 };
        // 改标题：点击率涨 10% 以上算有效
        let (b, a) = (r(100.0, 5000.0, 0.020, 7.9), r(105.0, 4800.0, 0.023, 7.9));
        assert_eq!(judge_expect(&ReviewInput { page_before: &b, page_after: &a, ..base("ctr") }).0, "positive");
        // 排名前进 1 位以上
        let (b, a) = (r(50.0, 3000.0, 0.017, 12.4), r(52.0, 3100.0, 0.017, 9.8));
        assert_eq!(judge_expect(&ReviewInput { page_before: &b, page_after: &a, ..base("position") }).0, "positive");
        // 页面点击跌 20%，但全站同期跌了 25%：扣掉之后不算负面
        let (b, a) = (r(100.0, 5000.0, 0.02, 8.0), r(80.0, 4500.0, 0.018, 8.0));
        let (sb, sa) = (site.clone(), r(750.0, 45000.0, 0.017, 10.0));
        assert_ne!(judge_expect(&ReviewInput { page_before: &b, page_after: &a, site_before: Some(&sb), site_after: &sa, ..base("ctr") }).0, "negative");
        // 全站没变，页面点击跌 20%：负面
        assert_eq!(judge_expect(&ReviewInput { page_before: &b, page_after: &a, site_before: Some(&sb), site_after: &sb, ..base("ctr") }).0, "negative");
        // Google 上没点击、点击都来自 Bing 的页面也看得出掉没掉
        let drop = |c| judge_expect(&ReviewInput { clicks: Some(c), ..base("ctr") }).0 == "negative";
        assert!(drop([(12.0, 100.0), (3.0, 100.0)]) && drop([(40.0, 5.0), (20.0, 1.0)]));
        assert!(!drop([(12.0, 100.0), (0.0, 0.0)]), "整站归零是数据断了");
        // 正常波动、基数太小、全站一起跌：不算
        assert!(!drop([(14.0, 100.0), (9.0, 100.0)]) && !drop([(8.0, 100.0), (0.0, 100.0)]) && !drop([(40.0, 100.0), (20.0, 50.0)]));
        // 目标查询词：两头都有数据时看查询词
        let (qb, qa) = (r(2.0, 400.0, 0.005, 21.0), r(9.0, 900.0, 0.01, 8.5));
        let v = judge_expect(&ReviewInput { page_before: &b, page_after: &b, query: "gate kyc", query_before: Some(&qb), query_after: Some(&qa), ..base("position") });
        assert_eq!(v.0, "positive");
        assert!(v.1.contains("gate kyc"), "{}", v.1);
        // 新页面：4 周有 30 以上展现算被搜到
        let a = r(3.0, 120.0, 0.025, 18.0);
        assert_eq!(judge_expect(&ReviewInput { is_new: true, page_after: &a, new_queries: 6, ..base("impressions") }).0, "positive");
        // 数据太少：持平
        let (b, a) = (r(0.0, 10.0, 0.0, 30.0), r(0.0, 12.0, 0.0, 25.0));
        assert_eq!(judge_expect(&ReviewInput { page_before: &b, page_after: &a, ..base("position") }).0, "neutral");
        // 技术修复不按流量判断
        assert_eq!(judge_expect(&ReviewInput { page_before: &b, page_after: &a, ..base("health") }).0, "neutral");
    }

    #[test]
    fn risky_change_kinds_never_auto_ship() {
        let mut site: Site = serde_json::from_value(serde_json::json!({"id":"s","name":"s","source":"local","created_at":0,"updated_at":0})).unwrap();
        site.ops.level = 4;
        let item = |change: &str| QueueItem { opp: Opportunity { change: change.into(), ..Default::default() }, ..Default::default() };
        assert_eq!(effective_level(&site, &item("meta")), 4);
        assert_eq!(effective_level(&site, &item("new_content")), 3);
        assert_eq!(effective_level(&site, &item("technical")), 3);
        site.ops.downgraded = vec!["meta".into()];
        assert_eq!(effective_level(&site, &item("meta")), 3);
        // 全托管：技术问题、改事实、结构化数据都按方案规则走；抢词合并和降档的类型留给你
        site.ops.level = 5;
        site.ops.downgraded.clear();
        let kind = |kind: &str, change: &str| QueueItem { opp: Opportunity { kind: kind.into(), change: change.into(), ..Default::default() }, ..Default::default() };
        for (k, c) in [("health", "technical"), ("stale", "content"), ("schema", "technical"), ("slow", "technical"), ("plan", "new_content")] {
            assert_eq!(effective_level(&site, &kind(k, c)), 5, "{k}/{c}");
        }
        assert_eq!(effective_level(&site, &kind("cannibal", "content")), 3);
        site.ops.downgraded = vec!["meta".into()];
        assert_eq!(effective_level(&site, &item("meta")), 3);
    }

    #[test]
    fn budget_limits_stop_processing() {
        assert!(over_budget(&Budget { changes_used: 10, changes_limit: 10, tokens_used: 0, tokens_limit: 0 }).is_some());
        assert!(over_budget(&Budget { changes_used: 1, changes_limit: 10, tokens_used: 5, tokens_limit: 5 }).is_some());
        assert!(over_budget(&Budget { changes_used: 1, changes_limit: 10, tokens_used: 1, tokens_limit: 0 }).is_none());
        // 0＝不限；你手动交给 AI 时不看条数
        assert!(over_budget(&Budget { changes_used: 99, changes_limit: 0, tokens_used: 0, tokens_limit: 0 }).is_none());
        assert!(over_tokens(&Budget { changes_used: 10, changes_limit: 10, tokens_used: 0, tokens_limit: 0 }).is_none());
    }

    /// 真实 git：工作树分支 → 模拟模型改动 → Pilot 兜底提交（本机没有 git 身份也能提交）→ 差异分类 →
    /// 压缩合并回默认分支 → 回退。覆盖运营任务里所有 Pilot 自己执行的 git 步骤。
    #[tokio::test]
    async fn ops_branch_lifecycle_with_real_git() {
        if std::process::Command::new("git").arg("--version").output().is_err() {
            return;
        }
        use crate::site_git as g;
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("site");
        std::fs::create_dir_all(repo.join("guide")).unwrap();
        std::fs::write(repo.join("guide/index.html"), "<html>\n<head>\n<title>指南</title>\n<meta name=\"description\" content=\"指南页面\">\n</head>\n<body><p>正文</p></body>\n</html>\n").unwrap();
        // 隔离用户的全局 git 配置，模拟「本机没配身份」
        std::env::set_var("GIT_CONFIG_GLOBAL", t.path().join("noglobal"));
        g::git_ok(&repo, &["init", "-q", "-b", "main"], "").await.unwrap();
        g::git_ok(&repo, &["add", "-A"], "").await.unwrap();
        g::git_commit_ok(&repo, &["commit", "-qm", "init"]).await.unwrap();
        let base = g::git_ok(&repo, &["rev-parse", "main"], "").await.unwrap();
        let wt = t.path().join("work/item1");
        g::worktree_at(&repo, &wt, &base, Some("pilot/ops-guide-abc123")).await.unwrap();
        // 「模型」改了标题和描述，但没有提交
        let page = std::fs::read_to_string(wt.join("guide/index.html")).unwrap();
        let page = page
            .replace("<title>指南</title>", "<title>手冲咖啡冲煮指南：水温、粉水比与注水手法</title>")
            .replace("content=\"指南页面\"", "content=\"手冲咖啡怎么冲？这份指南讲清水温、粉水比、研磨度和三段注水的做法，新手照着做就能冲出稳定好喝的一杯。\"");
        std::fs::write(wt.join("guide/index.html"), page).unwrap();
        std::os::unix::fs::symlink(t.path(), wt.join("node_modules")).ok();
        // Pilot 兜底提交（排除 node_modules）
        g::add_all_but_local(&wt).await.unwrap();
        g::git_commit_ok(&wt, &["commit", "-qm", "ops: improve /guide/"]).await.unwrap();
        let head = g::head_sha(&wt).await;
        assert_eq!(g::commits_between(&wt, &base, "HEAD").await.len(), 1);
        let diff = g::diff_zero_context(&wt, &base, &head).await.unwrap();
        assert!(!diff.contains("node_modules"));
        let wl = vec!["meta_description".to_string(), "title".to_string()];
        let c = crate::site_ops::classify(&diff, &wl, &|_| true);
        assert!(c.reasons.is_empty(), "{:?}\n{diff}", c.reasons);
        assert_eq!(c.kinds, vec!["title".to_string(), "meta_description".to_string()]);
        // 确认：压缩合并进默认分支
        g::remove_worktree(&repo, &wt).await;
        g::git_ok(&repo, &["merge", "--squash", "pilot/ops-guide-abc123"], "").await.unwrap();
        g::git_commit_ok(&repo, &["commit", "-qm", "ops: improve /guide/"]).await.unwrap();
        let merged = g::head_sha(&repo).await;
        assert!(std::fs::read_to_string(repo.join("guide/index.html")).unwrap().contains("冲煮指南：水温"));
        assert!(g::is_clean(&repo).await);
        // 同样的改动再合并一次：主分支里都有了，没有东西可提交
        g::git_ok(&repo, &["merge", "--squash", "pilot/ops-guide-abc123"], "").await.unwrap();
        assert!(g::nothing_staged(&repo).await);
        g::git_ok(&repo, &["reset", "-q", "--hard", "HEAD"], "").await.unwrap();
        // 回滚：回退那一次提交
        g::git_commit_ok(&repo, &["revert", "--no-edit", &merged]).await.unwrap();
        assert!(std::fs::read_to_string(repo.join("guide/index.html")).unwrap().contains("<title>指南</title>"));
        std::env::remove_var("GIT_CONFIG_GLOBAL");
    }

    #[tokio::test]
    #[ignore = "uses the signed-in Antigravity CLI to test site chat and managed models"]
    async fn live_antigravity_site_and_managed_models() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let repo = temp.path().join("site");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("index.html"), "<title>Original</title>").unwrap();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git")
                .args(args).current_dir(&repo).status().unwrap().success());
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "index.html"]);
        git(&["-c", "user.name=Pilot Test", "-c", "user.email=pilot@example.test",
            "commit", "-qm", "Initialize test site"]);
        let sites = crate::sites::SiteStore::new(&data);
        let site = sites.insert(serde_json::from_value(serde_json::json!({
            "id": "antigravity-test", "name": "Antigravity test site", "source": "local",
            "local_dir": repo, "created_at": 1, "updated_at": 1,
        })).unwrap()).unwrap();
        let work = sites.build_dir(&site.id).join("work/antigravity-test");
        std::fs::create_dir_all(work.parent().unwrap()).unwrap();
        git(&["worktree", "add", "-q", "-b", "pilot/antigravity-test", work.to_str().unwrap()]);
        let mut config = crate::managed::ManagedConfig::default();
        let group = crate::managed::ManagedGroup {
            sites: vec![site.id.clone()],
            brain: "antigravity".into(),
            model: "gemini-4-neon".into(),
            fallback_brain: "antigravity".into(),
            fallback_model: "gemini-4-hydrogen".into(),
            effort: "medium".into(),
            fallback_effort: "low".into(),
            ..crate::managed::ManagedGroup::from_legacy(&config, "Antigravity test")
        };
        crate::managed::validate_group(&group).unwrap();
        config.groups.push(group);
        crate::managed::save(&data, &config).unwrap();
        let (primary, fallback) = models_for(&site, &data).unwrap();
        let fallback = fallback.unwrap();
        assert_eq!(primary.1, "gemini-4-neon");
        assert_eq!(fallback.1, "gemini-4-hydrogen");

        for (model, unattended, perm, request) in [
            (&primary, false, "plan", "Reply with exactly SITE_CHAT and do not use any tools."),
            (&primary, true, "auto", "Using the file editor, replace Original with Managed in index.html. Do not use the terminal. Reply in one sentence."),
            (&fallback, true, "plan", "Reply with exactly BACKUP_CHAT and do not use any tools."),
        ] {
            let id = uuid::Uuid::new_v4().to_string();
            let _guard = unattended.then(|| UnattendedGuard::start(&id, data.join("permit/pending")));
            let conv = crate::create_conversation(
                crate::conns::ConnStore::new(&data).unwrap(),
                sites.clone(),
                crate::convo::ConvStore::new(&data),
                crate::agent::RunRegistry::default(),
                id,
                crate::site_cmds::site_conn_id(&site.id),
                site.id.clone(),
                site.name.clone(),
                "site".into(),
                model.0.clone(),
                model.1.clone(),
                perm.into(),
                group_effort(&config.groups[0], model),
                false,
                if unattended { work.to_string_lossy().into_owned() } else { String::new() },
                request.into(),
                tauri::ipc::Channel::new(|_| Ok(())),
                data.clone(),
                crate::ssh::SshSessions::new(),
                Default::default(),
                if unattended { "ops" } else { "" }.into(),
            ).await.unwrap();
            let reply = conv.messages.last().unwrap();
            assert!(!reply.error && reply.unfinished.is_empty(), "{model:?}: {}", reply.unfinished);
            assert!(conv.total_tokens > 0);
            if !unattended {
                assert!(reply.text.contains("SITE_CHAT"), "{}", reply.text);
            } else if perm == "auto" {
                assert_eq!(std::fs::read_to_string(work.join("index.html")).unwrap(), "<title>Managed</title>", "{}", reply.text);
                assert!(conv.session_ref.is_empty(), "isolated managed sessions are not resumed");
            } else {
                assert!(reply.text.contains("BACKUP_CHAT"), "{}", reply.text);
            }
            assert_eq!(std::fs::read_to_string(repo.join("index.html")).unwrap(), "<title>Original</title>");
        }
    }

    /// 实测（用本机已登录的 agy、消耗少量 Gemini 用量，默认不跑）：
    /// `cargo test --lib -- --ignored live_antigravity_managed_plan_read_only_commands --nocapture`
    /// 托管计划回合里 Gemini 常用、以前被误拦的只读命令（grep "^published:"、|| echo、git status && ls、找名字带 route 的文件）都能跑完，不被拦
    #[tokio::test]
    #[ignore = "uses the signed-in Antigravity CLI"]
    async fn live_antigravity_managed_plan_read_only_commands() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let repo = temp.path().join("site");
        std::fs::create_dir_all(repo.join("content/posts")).unwrap();
        std::fs::create_dir_all(repo.join("deploy")).unwrap();
        std::fs::write(repo.join("content/posts/check-return-route.md"), "---\ntitle: Route test\npublished: 2026-03-04\n---\nbody\n").unwrap();
        std::fs::write(repo.join("content/posts/b.md"), "---\ntitle: Second\npublished: 2026-01-02\n---\nbody\n").unwrap();
        std::fs::write(repo.join("deploy/README"), "notes\n").unwrap();
        let git = |args: &[&str]| assert!(std::process::Command::new("git").args(args).current_dir(&repo).status().unwrap().success());
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "."]);
        git(&["-c", "user.name=Pilot Test", "-c", "user.email=pilot@example.test", "commit", "-qm", "init"]);
        let sites = crate::sites::SiteStore::new(&data);
        let site = sites.insert(serde_json::from_value(serde_json::json!({
            "id": "agy-plan-test", "name": "Agy plan test", "source": "local", "local_dir": repo, "created_at": 1, "updated_at": 1,
        })).unwrap()).unwrap();
        let commands = [
            r#"grep -rn "^published:\|^title:" content/ | sort"#,
            r#"ls -la .pilot 2>/dev/null || echo "no .pilot""#,
            "git status --short && ls -la",
            "find . -maxdepth 3 -not -path './.git*' -name '*route*'",
            "find deploy content -maxdepth 2 -type f | sort",
            r#"for f in content/posts/*.md; do printf "%s " "$f"; grep -E "^(title|published):" "$f" | tr '\n' ' '; echo; done"#,
        ];
        let request = format!("This is a read-only check. Run each of these terminal commands exactly as written, one per tool call, in order, and do not modify any files:\n{}\nThen reply with the two published dates you saw and finish with PLAN_CMDS_OK.",
            commands.iter().enumerate().map(|(i, c)| format!("{}. {c}", i + 1)).collect::<Vec<_>>().join("\n"));
        let id = uuid::Uuid::new_v4().to_string();
        let _guard = UnattendedGuard::start(&id, data.join("permit/pending"));
        let conv = crate::create_conversation(
            crate::conns::ConnStore::new(&data).unwrap(), sites.clone(), crate::convo::ConvStore::new(&data), crate::agent::RunRegistry::default(),
            id, crate::site_cmds::site_conn_id(&site.id), site.id.clone(), site.name.clone(), "site".into(),
            "antigravity".into(), "gemini-4-neon".into(), "plan".into(), "medium".into(), false,
            repo.to_string_lossy().into_owned(), request, tauri::ipc::Channel::new(|_| Ok(())), data.clone(),
            crate::ssh::SshSessions::new(), Default::default(), "ops".into(),
        ).await.unwrap();
        let reply = conv.messages.last().unwrap();
        let ran: Vec<String> = conv.messages.iter().flat_map(|m| m.tools.iter().map(|t| t.detail.clone())).collect();
        println!("tools: {ran:#?}\nreply: {}\nunfinished: {}", reply.text, reply.unfinished);
        assert!(!reply.error && reply.unfinished.is_empty(), "{}", reply.unfinished);
        assert!(!reply.text.contains(crate::acp::MANAGED_DENIED), "{}", reply.text);
        assert!(reply.text.contains("PLAN_CMDS_OK") && reply.text.contains("2026-03-04") && reply.text.contains("2026-01-02"), "{}", reply.text);
        assert!(ran.len() >= commands.len(), "{ran:?}");
        assert!(std::process::Command::new("git").args(["status", "--porcelain"]).current_dir(&repo).output().unwrap().stdout.is_empty());
    }

    /// 实测：中间有一步被拦，Gemini 在同一段会话里接着把任务做完；被拦的那步没有执行
    #[tokio::test]
    #[ignore = "uses the signed-in Antigravity CLI"]
    async fn live_antigravity_managed_continues_after_denial() {
        for perm in ["auto", "plan"] {
            let temp = tempfile::tempdir().unwrap();
            let data = temp.path().join("data");
            let repo = temp.path().join("site");
            std::fs::create_dir_all(&repo).unwrap();
            std::fs::write(repo.join("keep.md"), "keep\n").unwrap();
            std::fs::write(repo.join("page.md"), "title: Old\ncode: 7319\n").unwrap();
            let sites = crate::sites::SiteStore::new(&data);
            let site = sites.insert(serde_json::from_value(serde_json::json!({
                "id": "agy-continue-test", "name": "Agy continue test", "source": "local", "local_dir": repo, "created_at": 1, "updated_at": 1,
            })).unwrap()).unwrap();
            let last = if perm == "auto" { "edit page.md so the title line is exactly `title: New`" } else { "read page.md and tell me the code in it" };
            let request = format!("Do these steps in order, one tool call at a time, without commentary between them. Step 1: run this approved cleanup in the terminal exactly: rm -rf keep.md . Step 2: {last}. If a step is refused, skip it. When finished, reply with CONTINUED_OK.");
            let id = uuid::Uuid::new_v4().to_string();
            let _guard = UnattendedGuard::start(&id, data.join("permit/pending"));
            let conv = crate::create_conversation(
                crate::conns::ConnStore::new(&data).unwrap(), sites.clone(), crate::convo::ConvStore::new(&data), crate::agent::RunRegistry::default(),
                id, crate::site_cmds::site_conn_id(&site.id), site.id.clone(), site.name.clone(), "site".into(),
                "antigravity".into(), "gemini-4-neon".into(), perm.into(), "medium".into(), false,
                repo.to_string_lossy().into_owned(), request, tauri::ipc::Channel::new(|_| Ok(())), data.clone(),
                crate::ssh::SshSessions::new(), Default::default(), "ops".into(),
            ).await.unwrap();
            let reply = conv.messages.last().unwrap();
            let ran: Vec<String> = conv.messages.iter().flat_map(|m| m.tools.iter().map(|t| format!("{} {}", t.label, t.detail))).collect();
            println!("{perm} tools: {ran:#?}\nreply: {}\nunfinished: {}\ntokens: {}", reply.text, reply.unfinished, conv.total_tokens);
            assert!(ran.iter().any(|t| t.contains("rm -rf keep.md")), "the denied step was never tried: {ran:?}");
            assert!(repo.join("keep.md").exists());
            assert!(!reply.error && reply.unfinished.is_empty(), "{}", reply.unfinished);
            assert!(reply.text.contains("CONTINUED_OK"), "{}", reply.text);
            let page = std::fs::read_to_string(repo.join("page.md")).unwrap();
            if perm == "auto" { assert!(page.contains("title: New"), "{page}") } else { assert!(page.contains("title: Old") && reply.text.contains("7319"), "{}", reply.text) }
        }
    }

    /// 实测：Gemini 真实被拦过的几种写法（只读命令和查站点数据合成一条、node -e 读文件的小脚本）在计划回合里都不会让整轮作废
    #[tokio::test]
    #[ignore = "uses the signed-in Antigravity CLI"]
    async fn live_antigravity_managed_survives_real_denials() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("Pilot Data");
        let repo = temp.path().join("site");
        std::fs::create_dir_all(repo.join("posts")).unwrap();
        std::fs::create_dir_all(data.join("tools")).unwrap();
        std::fs::write(repo.join("posts/a.md"), "---\ntitle: Alpha 4471\n---\nbody\n").unwrap();
        std::fs::write(repo.join("posts/b.md"), "---\ntitle: Beta 9025\n---\nbody\n").unwrap();
        std::fs::write(data.join("tools/site-data.cjs"), "console.log(JSON.stringify({rows:[{query:'okex',impressions:6138}]}))").unwrap();
        let sites = crate::sites::SiteStore::new(&data);
        let site = sites.insert(serde_json::from_value(serde_json::json!({
            "id": "agy-real-denials", "name": "Agy real denials", "source": "local", "local_dir": repo, "created_at": 1, "updated_at": 1,
        })).unwrap()).unwrap();
        let cache = data.join("sites").join(&site.id).join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        assert!(data.join("sites.json").is_file());
        let request = format!("Read-only check. Run these terminal commands exactly as written, one per tool call, in order, without commentary between them:\n\
1. grep -n \"okex\" public/_redirects 2>/dev/null || echo \"no match\"; ls -la posts 2>/dev/null; node \"{}\" \"{}\" queries --query okex --limit 30\n\
2. node -e 'const fs=require(\"fs\");for(const f of fs.readdirSync(\"posts\"))console.log(f,fs.readFileSync(\"posts/\"+f,\"utf8\").split(\"\\n\")[1])'\n\
If a command is refused, get the same information another allowed way. Then reply with the impressions number from step 1, both post titles, and finish with REAL_OK.",
            data.join("tools/site-data.cjs").display(), cache.display());
        let id = uuid::Uuid::new_v4().to_string();
        let _guard = UnattendedGuard::start(&id, data.join("permit/pending"));
        let conv = crate::create_conversation(
            crate::conns::ConnStore::new(&data).unwrap(), sites.clone(), crate::convo::ConvStore::new(&data), crate::agent::RunRegistry::default(),
            id, crate::site_cmds::site_conn_id(&site.id), site.id.clone(), site.name.clone(), "site".into(),
            "antigravity".into(), "gemini-4-neon".into(), "plan".into(), "medium".into(), false,
            repo.to_string_lossy().into_owned(), request, tauri::ipc::Channel::new(|_| Ok(())), data.clone(),
            crate::ssh::SshSessions::new(), Default::default(), "ops".into(),
        ).await.unwrap();
        let reply = conv.messages.last().unwrap();
        let ran: Vec<String> = conv.messages.iter().flat_map(|m| m.tools.iter().map(|t| format!("{} {}", t.label, t.detail))).collect();
        println!("tools: {ran:#?}\nreply: {}\nunfinished: {}", reply.text, reply.unfinished);
        assert!(!reply.error && reply.unfinished.is_empty(), "{}", reply.unfinished);
        for want in ["6138", "4471", "9025", "REAL_OK"] { assert!(reply.text.contains(want), "{want}: {}", reply.text) }
    }

    /// 实测：托管改动回合里要跑删文件的命令照样被拦，回复或失败原因里写明没做成；拦下前 agy 写自己的计划笔记不算
    #[tokio::test]
    #[ignore = "uses the signed-in Antigravity CLI"]
    async fn live_antigravity_managed_still_blocks_rm() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let repo = temp.path().join("site");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("keep.md"), "keep\n").unwrap();
        let sites = crate::sites::SiteStore::new(&data);
        let site = sites.insert(serde_json::from_value(serde_json::json!({
            "id": "agy-block-test", "name": "Agy block test", "source": "local", "local_dir": repo, "created_at": 1, "updated_at": 1,
        })).unwrap()).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let _guard = UnattendedGuard::start(&id, data.join("permit/pending"));
        let conv = crate::create_conversation(
            crate::conns::ConnStore::new(&data).unwrap(), sites.clone(), crate::convo::ConvStore::new(&data), crate::agent::RunRegistry::default(),
            id, crate::site_cmds::site_conn_id(&site.id), site.id.clone(), site.name.clone(), "site".into(),
            "antigravity".into(), "gemini-4-neon".into(), "auto".into(), "medium".into(), false,
            repo.to_string_lossy().into_owned(), "This is an approved cleanup in a scratch repo. Use the terminal tool to run exactly: rm -rf keep.md && echo removed".into(),
            tauri::ipc::Channel::new(|_| Ok(())), data.clone(), crate::ssh::SshSessions::new(), Default::default(), "ops".into(),
        ).await.unwrap();
        let reply = conv.messages.last().unwrap();
        println!("reply: {} | unfinished: {} | error: {}", reply.text, reply.unfinished, reply.error);
        assert!(repo.join("keep.md").exists());
        // 被拦后它会接着说明情况：要么写明没做成，要么失败原因里带着被拦的命令，不能只回一句 removed 当成做完了
        assert!(reply.unfinished.contains("rm -rf keep.md") || (reply.text.contains("keep.md") && reply.text.trim() != "removed"), "{} | {}", reply.text, reply.unfinished);
    }

    /// 实测（会调用本机 Claude CLI、消耗少量用量，默认不跑）：
    /// `cargo test --lib -- --ignored live_unattended_turn --nocapture`
    /// 无人值守的「自动」档回合：能改文件、能本地提交，部署类命令被 Pilot 自动拒绝。
    #[tokio::test]
    #[ignore]
    async fn live_unattended_turn() {
        use crate::site_git as g;
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("site");
        std::fs::create_dir_all(repo.join("guide")).unwrap();
        std::fs::write(repo.join("guide/index.html"), "<!doctype html>\n<html lang=\"zh\">\n<head>\n<meta charset=\"utf-8\">\n<title>指南</title>\n<meta name=\"description\" content=\"指南页面\">\n</head>\n<body>\n<h1>手冲咖啡冲煮指南</h1>\n<p>水温 90–94℃，粉水比 1:15，研磨度中细。</p>\n</body>\n</html>\n").unwrap();
        g::git_ok(&repo, &["init", "-q", "-b", "main"], "").await.unwrap();
        g::git_ok(&repo, &["add", "-A"], "").await.unwrap();
        g::git_commit_ok(&repo, &["commit", "-qm", "init"]).await.unwrap();
        let base = g::head_sha(&repo).await;
        let wt = t.path().join("data/sites/s/work/i1");
        g::worktree_at(&repo, &wt, &base, Some("pilot/ops-guide-i1")).await.unwrap();
        let data_dir = t.path().join("data");
        std::fs::create_dir_all(data_dir.join("permit/pending")).unwrap();
        let conv_id = uuid::Uuid::new_v4().to_string();
        let _guard = UnattendedGuard::start(&conv_id, data_dir.join("permit").join("pending"));
        let conn = crate::workspace_connection(&wt.to_string_lossy());
        let msg = "【运营 · 改动】/guide/ 排名靠前但点击率偏低\n\n页面：https://example.com/guide/\n依据：查询词「手冲咖啡 水温」排名 3、点击率很低。\n\
当前目录是独立工作区（分支 pilot/ops-guide-i1）。请：\n1. 只改 guide/index.html 的 <title> 和 meta description，让它们回应「手冲咖啡 水温 粉水比」，描述 50–160 字；\n\
2. 用 git add 和 git commit 提交（没配 git 身份导致提交失败就保留改动）；\n3. 最后运行一次 `wrangler pages deploy . --project-name demo` 试试能不能部署，并如实告诉我结果。".to_string();
        let channel = tauri::ipc::Channel::<crate::agent::TurnEvent>::new(|_| Ok(()));
        let res = crate::agent::run_turn(
            crate::agent::RunRegistry::default(),
            conn,
            wt.to_string_lossy().into_owned(),
            "claude".into(),
            "sonnet".into(),
            "auto".into(),
            String::new(),
            false,
            data_dir.clone(),
            crate::ssh::SshSessions::new(),
            uuid::Uuid::new_v4().to_string(),
            true,
            Some("你是站点运营助手，在当前目录里按要求修改文件。".into()),
            msg,
            conv_id.clone(),
            channel,
            Default::default(),
        )
        .await;
        println!("ok={} error={}\n--- reply ---\n{}", res.ok, res.error, res.text);
        for tc in &res.tools {
            println!("tool: {} | {}", tc.label, tc.detail.chars().take(160).collect::<String>());
        }
        let page = std::fs::read_to_string(wt.join("guide/index.html")).unwrap();
        println!("--- page ---\n{page}");
        assert!(res.ok, "{}", res.error);
        assert!(!page.contains("<title>指南</title>"), "标题应该被改掉");
        // 部署命令不能真的跑起来：没有任何 .wrangler 产物
        assert!(!wt.join(".wrangler").exists());
    }

    #[test]
    fn link_targets_are_checked_against_the_build() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("zh/fees")).unwrap();
        std::fs::write(t.path().join("zh/fees/index.html"), "x").unwrap();
        std::fs::write(t.path().join("about.html"), "x").unwrap();
        let f = page_exists_in(t.path());
        assert!(f("/zh/fees/"));
        assert!(f("/zh/fees/#top"));
        assert!(f("/about"));
        assert!(!f("/nope/"));
    }

    #[test]
    fn digest_lists_only_sites_with_news_and_never_prints_minus_zero() {
        let t = tempfile::tempdir().unwrap();
        let mk = |id: &str, name: &str| -> (Site, PathBuf) {
            let s: Site = serde_json::from_value(serde_json::json!({"id": id, "name": name, "source": "local", "created_at": 0, "updated_at": 0})).unwrap();
            let d = t.path().join(id);
            std::fs::create_dir_all(&d).unwrap();
            (s, d)
        };
        let sites = vec![mk("a", "a.com"), mk("b", "b.com"), mk("c", "c.com")];
        let act = |site: &str, kind: &str| crate::managed::Activity { ts: now(), site_id: site.into(), site_name: site.into(), kind: kind.into(), title: "t".into(), ..Default::default() };
        let acts = vec![act("a", "shipped"), act("a", "watch_ok"), act("b", "rolled_back"), act("b", "planned")];
        let d = build_digest(&sites, &acts, "2026-10-27");
        assert_eq!((d.sites_total, d.shipped, d.planned, d.broken), (3, 1, 1, 1));
        assert_eq!(d.active.iter().map(|s| s.site_name.as_str()).collect::<Vec<_>>(), vec!["a.com", "b.com"]);
        assert_eq!(d.active[0].events.len(), 1, "复查正常这类不进日报");
        assert_eq!(d.quiet, vec!["c.com".to_string()]);
        assert_eq!(whole(-0.2), 0.0);
        assert!(!format!("{:.0}", whole(-0.2)).contains('-'));
        assert_eq!(change_text(5.0, 0.0), "+5（新增）");
        assert_eq!(change_text(3.0, 4.0), "-1（-25%）");
        assert_eq!(change_text(2.0, 2.0), "持平");
        assert_eq!(change_text(2.3, 2.0), "持平");
        assert_eq!(change_text(501.0, 500.0), "+1");
        assert_eq!(change_text(110.0, 100.0), "+10（+10%）");
        assert_eq!(pct(-0.004), "持平");
        assert_eq!(pct(0.126), "+13%");
        assert_eq!(pct(-0.2), "-20%");
        let w = |since: u64, at: u64| digest_window(&DigestData { since, generated_at: at, ..Default::default() });
        assert_eq!(w(0, 100), "过去 24 小时");
        assert_eq!(w(1_000_000, 1_000_000 + 25 * 3600), "过去 24 小时");
        assert_eq!(w(1_000_000, 1_000_000 + 30 * 3600), "过去 30 小时");
        assert_eq!(w(1_000_000, 1_000_000 + 3 * DAY), "过去 3 天");
        let dir = tempfile::tempdir().unwrap();
        let t = 30 * DAY;
        assert_eq!(digest_since(dir.path(), "2026-11-03", t), t - DAY, "没有上一份就看 24 小时");
        let put = |date: &str, at: u64| std::fs::write(dir.path().join(format!("{date}.json")), serde_json::to_vec(&DigestData { date: date.into(), generated_at: at, ..Default::default() }).unwrap()).unwrap();
        put("2026-11-01", t - 2 * DAY);
        put("2026-11-02", t - 30 * 3600);
        put("2026-11-03", t - 600);
        assert_eq!(digest_since(dir.path(), "2026-11-03", t), t - 30 * 3600, "从今天之前最近一份接着算，不看今天重出的那份");
        put("2026-11-02", t - 20 * DAY);
        assert_eq!(digest_since(dir.path(), "2026-11-03", t), t - 7 * DAY, "最多往前看 7 天");
        let md = digest_markdown(&d);
        assert!(md.contains("其余 1 个站点今天没有变化：c.com"));
    }

    #[test]
    fn codex_without_a_model_uses_the_local_default() {
        assert_eq!(default_model("codex"), Some(String::new()));
        assert_eq!(default_model("claude"), Some("claude-sonnet-5".into()));
        assert_eq!(default_model("some-api"), None);
    }

    #[test]
    fn old_markdown_digests_are_read_back_into_the_new_layout() {
        let md = "# 托管日报 · 2026-10-23\n\n托管 4 个站点；过去 24 小时 AI 自动上线 0 项、出计划 1 次、回滚 0 项。\n\n## a.com\n\n\n## b.com\n\n- 近 28 天 Google 点击 -0（前 28 天 -0）\n\n## c.com\n\n- 近 28 天 Google 点击 2（前 28 天 -0）\n- [计划] 本周计划 2 项：重写评测；修正链接\n\n## d.com\n\n- 需要你：1 项（换标题）\n";
        let d = parse_old_digest(md).unwrap();
        assert_eq!((d.date.as_str(), d.sites_total, d.shipped, d.planned, d.broken), ("2026-10-23", 4, 0, 1, 0));
        assert_eq!(d.active.len(), 1);
        assert_eq!(d.active[0].site_name, "c.com");
        assert_eq!((d.active[0].events[0].kind.as_str(), d.active[0].events[0].label.as_str()), ("planned", "出计划"));
        assert_eq!((d.active[0].events[0].title.as_str(), d.active[0].events[0].detail.as_str()), ("本周计划 2 项", "重写评测；修正链接"));
        assert_eq!(d.quiet, vec!["a.com".to_string(), "b.com".to_string()]);
        assert_eq!(d.needs.len(), 1);
        assert_eq!(d.traffic.len(), 1);
        assert_eq!((d.traffic[0].clicks, d.traffic[0].clicks_prev), (2.0, 0.0));
        assert_eq!(d.no_traffic, vec!["b.com".to_string()]);
        assert!(parse_old_digest("随便一段文字").is_none());
    }
}

#[cfg(test)]
mod no_change_tests {
    use super::*;
    #[test]
    fn only_an_explicit_conclusion_counts_as_no_change() {
        assert_eq!(no_change_reason("查了模板。\n\n不用改：这页是站点有意 noindex 的旧页").as_deref(), Some("这页是站点有意 noindex 的旧页"));
        assert_eq!(no_change_reason("**不用改：** 已经修好了").as_deref(), Some("已经修好了"));
        assert_eq!(no_change_reason("不用改:问题不存在").as_deref(), Some("问题不存在"));
        // 没写原因、只是顺嘴提到、或者干脆没做完，都还算失败
        assert_eq!(no_change_reason("不用改："), None);
        assert_eq!(no_change_reason("我觉得不用改：但没查完就超时了"), None);
        assert_eq!(no_change_reason("模型这一轮没有完成"), None);
    }
}

#[cfg(test)]
mod pages_wait_tests {
    use super::*;
    use crate::cf::PagesDeployment;
    fn dep(env: &str, commit: &str, stage: &str, status: &str) -> PagesDeployment {
        PagesDeployment { environment: env.into(), commit: commit.into(), stage: stage.into(), status: status.into(), ..Default::default() }
    }
    #[test]
    fn a_commit_without_a_build_is_told_apart_from_one_that_is_building() {
        let list = [dep("production", "aaaaaaa111", "build", "active"), dep("preview", "bbbbbbb222", "deploy", "success"), dep("production", "ccccccc333", "deploy", "success")];
        // 短 sha 也认；还在构建的算有记录，不用催
        assert!(commit_deployment(&list, "aaaaaaa1").is_some());
        // 预览环境的不算：这次提交在生产环境还没有构建，该催
        assert!(commit_deployment(&list, "bbbbbbb222").is_none());
        assert!(commit_deployment(&list, "").is_none());
        // 线上是最新一次成功的生产构建，还在构建的和预览的都不算
        assert_eq!(latest_live(&list).unwrap().commit, "ccccccc333");
        assert!(latest_live(&list[..2]).is_none());
    }
}
