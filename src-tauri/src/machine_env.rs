//! 发布卡在这台电脑自己的文件上（uiddo：发布脚本嫌 SSH 私钥的权限太宽，还没连服务器就停了）。
//! 和代码、和这次改动都没关系：AI 修不了，隔一会儿重试也没用，要你在本机处理。
//! 从报错里认出点名的本机文件，记下它们当时的样子；文件变了（改了权限、补上了）就马上接着上线。

use std::path::{Path, PathBuf};

/// 报错最后几行里点名的本机文件：在你的用户目录里、不在站点代码和 Pilot 的检出目录里。
/// 依赖缓存（node_modules、Go 模块缓存…）里的路径只是报错时顺带打出来的，不算
pub fn named_files(err: &str, skip: &[&Path]) -> Vec<PathBuf> {
    let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from) else { return Vec::new() };
    named_files_in(err, skip, &home)
}

fn named_files_in(err: &str, skip: &[&Path], home: &Path) -> Vec<PathBuf> {
    const CACHES: [&str; 8] = ["node_modules", "Library", "pkg", ".cache", ".npm", ".pnpm-store", ".cargo", ".rustup"];
    let lines: Vec<&str> = err.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let mut out: Vec<PathBuf> = Vec::new();
    for l in &lines[lines.len().saturating_sub(3)..] {
        // 引号里的整段当一个路径（可以带空格），其余按空白拆
        let quoted = ['\'', '"', '`'].iter().flat_map(|q| l.split(*q).skip(1).step_by(2));
        let words = l.split(|c: char| c.is_whitespace() || "'\"`()（）「」“”<>,，;；：".contains(c));
        for w in quoted.chain(words) {
            let w = w.trim().trim_end_matches(['.', '。', ':']);
            let p = match w.strip_prefix("~/") {
                Some(rest) => home.join(rest),
                None => PathBuf::from(w),
            };
            let Ok(rel) = p.strip_prefix(home) else { continue };
            if rel.as_os_str().is_empty() || skip.iter().any(|s| p.starts_with(s)) || rel.components().any(|c| CACHES.iter().any(|x| c.as_os_str() == *x)) || out.contains(&p) {
                continue;
            }
            out.push(p);
        }
    }
    out.truncate(5);
    out
}

/// 文件现在的样子：权限、大小、修改时间；不在就是「没有」
fn stamp(p: &Path) -> String {
    let Ok(m) = std::fs::metadata(p) else { return "没有".into() };
    #[cfg(unix)]
    let mode = std::os::unix::fs::PermissionsExt::mode(&m.permissions());
    #[cfg(not(unix))]
    let mode = m.permissions().readonly() as u32;
    let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    format!("{mode:o}-{}-{t}", m.len())
}

pub type Stamps = Vec<(String, String)>;

pub fn stamps(files: &[PathBuf]) -> Stamps {
    files.iter().map(|p| (p.to_string_lossy().to_string(), stamp(p))).collect()
}

/// 记下之后，这些文件里有哪个变了
pub fn changed(s: &Stamps) -> bool {
    s.iter().any(|(p, was)| stamp(Path::new(p)) != *was)
}

/// 报错里说事的那一两行，去掉「退出码 N」
pub fn reason(err: &str) -> String {
    let v: Vec<&str> = err.lines().map(str::trim).filter(|l| !l.is_empty() && !l.contains("退出码 ")).collect();
    v[v.len().saturating_sub(2)..].join(" / ").chars().take(240).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const UIDDO: &str = "发布失败：退出码 2\nOther users can read this key, so SSH would refuse it. Run: chmod 600 '/Users/me/env/dmit/id_rsa.pem'";

    #[test]
    fn files_on_this_computer_are_picked_out_of_the_error() {
        let home = Path::new("/Users/me");
        let site = Path::new("/Users/me/work/uiddo.com");
        let f = |e: &str| named_files_in(e, &[site], home).iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>();
        assert_eq!(f(UIDDO), vec!["/Users/me/env/dmit/id_rsa.pem"]);
        assert_eq!(f("SSH key not found: ~/.ssh/my key"), vec!["/Users/me/.ssh/my"]);
        assert_eq!(f("SSH key not found: '/Users/me/a b/key.pem'")[0], "/Users/me/a b/key.pem");
        // 站点代码、依赖缓存、系统目录、检出目录
        for e in ["/Users/me/work/uiddo.com/main.go:3: undefined", "open /Users/me/go/pkg/mod/cache/download/x: no such file", "/Users/me/Library/Caches/com.cligc.pilot/sites/a/work/b/deploy/publish.env missing", "/usr/bin/ssh: failed", "https://x.com/Users/me/a"] {
            assert!(f(e).is_empty(), "{e}");
        }
        assert!(f(&format!("{UIDDO}\na\nb\nc")).is_empty(), "只看最后三行");
        assert_eq!(reason(UIDDO), "Other users can read this key, so SSH would refuse it. Run: chmod 600 '/Users/me/env/dmit/id_rsa.pem'");
    }

    #[cfg(unix)]
    #[test]
    fn a_permission_change_or_a_new_file_counts_as_changed() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("key"), d.path().join("missing"));
        std::fs::write(&a, "k").unwrap();
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o755)).unwrap();
        let s = stamps(&[a.clone(), b.clone()]);
        assert!(!changed(&s) && !changed(&Vec::new()));
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(changed(&s));
        let s = stamps(&[a, b.clone()]);
        std::fs::write(&b, "x").unwrap();
        assert!(changed(&s));
    }
}
