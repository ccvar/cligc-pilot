//! 站点文件夹里新建、还没进 git 的文件：哪些是站点的一部分，哪些只是放在那儿的。
//! 手动上线用的是文件夹当前的样子，新文件也跟着上线了；托管上线用的是仓库里的提交。漏提交的话，
//! 下次托管上线会把它们从线上去掉，或者测试找不到它们一直不过（coinglee 的两篇注册教程、gateneo 的字体）。
use std::path::Path;

use crate::sites::Site;

#[derive(Debug, Default, Clone, PartialEq, serde::Serialize)]
pub struct NewFiles {
    /// 站点的一部分（页面、文章、图片、字体、代码）：上线后要提交
    pub site: Vec<String>,
    /// 拿不准的（截图、说明文档、压缩包、本机配置…）：不自动提交，列出来
    pub other: Vec<String>,
}

/// 一次多出这么多，多半是没忽略的构建产物或依赖，不替用户提交
const TOO_MANY: usize = 300;
const MAX_SIZE: u64 = 10 * 1024 * 1024;

pub async fn new_files(site: &Site, dir: &Path) -> NewFiles {
    // -z：带空格、引号的文件名也是原样
    let Ok(list) = crate::site_git::git_ok(dir, &["ls-files", "--others", "--exclude-standard", "-z"], "").await else { return NewFiles::default() };
    let files: Vec<&str> = list.split('\0').filter(|f| !f.is_empty() && !noise(f)).collect();
    if files.is_empty() {
        return NewFiles::default();
    }
    let tracked = crate::site_git::git_ok(dir, &["ls-tree", "-d", "-z", "--name-only", "HEAD"], "").await.unwrap_or_default();
    let tracked: Vec<&str> = tracked.split('\0').filter(|d| !d.is_empty()).collect();
    let app = site.app_dir(dir);
    let prefix = app.strip_prefix(dir).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
    let docs = crate::managed::docs_are_published(&app, &site.build.out_dir);
    let outputs = crate::managed::build_outputs(&app);
    let mut out = NewFiles::default();
    for f in files {
        // 构建脚本自己写的数据文件：每次构建都会重写，不用提也不用提醒
        if outputs.iter().any(|g| f.rsplit('/').next() == Some(g.as_str())) {
            continue;
        }
        let known_dir = f.split_once('/').is_some_and(|(top, _)| tracked.contains(&top));
        let rel = if prefix.is_empty() { f } else { f.strip_prefix(&format!("{prefix}/")).unwrap_or(f) };
        if part_of_site(rel, known_dir, &site.build.out_dir, docs) && safe_to_commit(&dir.join(f)) {
            out.site.push(f.to_string());
        } else {
            out.other.push(f.to_string());
        }
    }
    if out.site.len() > TOO_MANY {
        out.other.append(&mut out.site);
    }
    out
}

/// 系统和工具随手写的，提都不用提
fn noise(f: &str) -> bool {
    let name = f.rsplit('/').next().unwrap_or(f);
    matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini") || name.ends_with(".pyc") || f.split('/').any(|p| matches!(p, "__pycache__" | "node_modules" | ".wrangler" | ".astro"))
}

/// `f` 相对站点代码目录；`known_dir`：最上层的目录仓库里本来就有
fn part_of_site(f: &str, known_dir: bool, out_dir: &str, docs_published: bool) -> bool {
    let lower = f.to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if lower.split('/').any(|p| p.starts_with('.') && p != ".well-known") {
        return false;
    }
    if matches!(ext, "zip" | "gz" | "tar" | "tgz" | "rar" | "7z" | "log" | "bak" | "tmp" | "db" | "sqlite" | "sqlite3" | "psd" | "sketch" | "env" | "pem" | "key" | "p12" | "pfx" | "orig" | "rej") {
        return false;
    }
    if name.contains("副本") || name.contains(" copy") || name.contains("credential") || (name.contains("secret") && matches!(ext, "json" | "txt" | "yaml" | "yml" | "toml")) {
        return false;
    }
    let out = out_dir.trim_start_matches("./").trim_matches('/');
    let root_is_site = matches!(out, "" | ".");
    let Some((top, _)) = lower.split_once('/') else {
        // 根目录下的单个文件：只有纯静态站（根目录就是网站）的网页资源算
        return root_is_site && matches!(ext, "html" | "css" | "js" | "svg" | "ico" | "webmanifest");
    };
    // 构建产物目录没写进 .gitignore
    if !root_is_site && f.starts_with(&format!("{out}/")) {
        return false;
    }
    if top == "docs" && docs_published {
        return true;
    }
    // uploads/ 是在 Pilot 对话里贴图、传文件存的地方
    if matches!(top, "uploads" | "shots" | "docs" | "notes" | "design" | "reports") || top.split(['-', '_']).any(|w| matches!(w, "tmp" | "temp" | "scratch")) {
        return false;
    }
    known_dir
}

/// 软链接、太大的、里面有私钥的不提交
fn safe_to_commit(p: &Path) -> bool {
    let Ok(m) = std::fs::symlink_metadata(p) else { return false };
    if !m.is_file() || m.len() > MAX_SIZE {
        return false;
    }
    let marker = b"PRIVATE KEY-----";
    std::fs::read(p).is_ok_and(|b| !b.windows(marker.len()).any(|w| w == marker))
}

/// 写给人看的文件名：最多五个
pub fn names(files: &[String]) -> String {
    let more = if files.len() > 5 { format!(" 等 {} 个文件", files.len()) } else { String::new() };
    format!("{}{more}", files.iter().take(5).cloned().collect::<Vec<_>>().join("、"))
}

/// 把文件夹里的新文件放进另一份代码（验证「是不是就差它们」用）
pub fn copy_into(from: &Path, files: &[String], to: &Path) -> std::io::Result<()> {
    for f in files {
        let dst = to.join(f);
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::copy(from.join(f), dst)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_files_and_loose_files_are_told_apart() {
        let yes = |f| assert!(part_of_site(f, true, "dist", false), "{f}");
        let no = |f| assert!(!part_of_site(f, true, "dist", false), "{f}");
        yes("internal/web/content/guides/cn/zh/how-to-register-okx.md");
        yes("public/fonts/jetbrains-mono-latin.woff2");
        yes("public/.well-known/security.txt");
        yes("src/content/how-to-keep-secret-phrase.md");
        for f in ["uploads/image.png", "docs/plan.md", "notes/audit.md", ".claude/launch.json", "report.csv", "src/.env.local", "src/a.key", "data/site.db", "src/a 副本.md", "dist/index.html", "shots-tmp/a.png", "src/client_secret.json"] {
            no(f);
        }
        assert!(!part_of_site("newdir/a.md", false, "dist", false), "仓库里没有的顶层目录拿不准，列出来");
        assert!(part_of_site("docs/plan.md", true, "docs/.vitepress/dist", true));
        assert!(part_of_site("about.html", false, ".", false) && !part_of_site("about.html", false, "dist", false));
        assert!(noise(".DS_Store") && noise("a/__pycache__/b.pyc") && !noise("src/a.md"));
    }

    #[tokio::test]
    async fn new_files_are_read_from_the_folder() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        let g = |a: &'static [&'static str]| async move { crate::site_git::git_ok(d, a, "").await.unwrap() };
        g(&["init", "-q", "-b", "main"]).await;
        for p in ["src", "uploads"] {
            std::fs::create_dir_all(d.join(p)).unwrap();
        }
        std::fs::write(d.join("src/old.md"), "old").unwrap();
        g(&["add", "-A"]).await;
        crate::site_git::git_commit_ok(d, &["commit", "-qm", "first"]).await.unwrap();
        std::fs::write(d.join("src/新 文章.md"), "new").unwrap();
        std::fs::write(d.join("src/id.md"), "-----BEGIN PRIVATE KEY-----").unwrap();
        std::fs::write(d.join("uploads/a.png"), "x").unwrap();
        std::fs::write(d.join(".DS_Store"), "x").unwrap();
        let site: Site = serde_json::from_value(serde_json::json!({"id": "t", "name": "t", "source": "local", "created_at": 0, "updated_at": 0})).unwrap();
        let n = new_files(&site, d).await;
        assert_eq!(n.site, vec!["src/新 文章.md"]);
        assert_eq!(n.other, vec!["src/id.md", "uploads/a.png"]);
        let to = tempfile::tempdir().unwrap();
        copy_into(d, &n.site, to.path()).unwrap();
        assert_eq!(std::fs::read_to_string(to.path().join("src/新 文章.md")).unwrap(), "new");
    }

    /// 拿真实站点看分类对不对：PILOT_SITES=sites.json 的路径，EXTRA=额外的文件夹（逗号分隔）
    #[tokio::test]
    #[ignore]
    async fn live_classify() {
        let raw = std::fs::read_to_string(std::env::var("PILOT_SITES").unwrap()).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let list = v.as_array().or_else(|| v["sites"].as_array()).unwrap().clone();
        let mut sites: Vec<Site> = list.into_iter().filter_map(|s| serde_json::from_value(s).ok()).collect();
        for d in std::env::var("EXTRA").unwrap_or_default().split(',').filter(|d| !d.is_empty()) {
            let mut s = sites[0].clone();
            s.name = d.into();
            s.local_dir = d.into();
            sites.push(s);
        }
        for s in sites.iter().filter(|s| s.source == "local") {
            let n = new_files(s, Path::new(&s.local_dir)).await;
            if n != NewFiles::default() {
                println!("{}\n  站点：{:?}\n  其他：{:?}", s.name, n.site, n.other);
            }
        }
    }
}
