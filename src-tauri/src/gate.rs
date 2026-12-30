//! 上线判定（三层）。全自动、拦截等级是「标准」「放开」的方案用它；「稳妥」照旧用原来那套（managed::verdict 的全部原因）。
//! 两套每次都跑，结果写进站点目录的 `gate_shadow.jsonl`，用来查有没有放过不该放的。
//! 要整个换回原来的：在数据目录放一个空文件 `gate-old`（见 OLD_FLAG），不用发版。
//!
//! 原来的判定看源码「像不像」危险写法，像就停下等人，误报补不完（到 RULES_V 50，留着拦截原因的 80 条里 77 条人工照样上线）。
//! 新的分三层：
//! 1. 看结果不看写法：静态站拿这次构建的网页和上次上线的构建比，推荐链接、外部脚本、页面有没有真的变；
//! 2. 只有难挽回的才等人（`ask`）：推荐内容换了、页面没了、多了外部脚本、依赖 / 部署 / 密钥、没核实的内容；
//! 3. 其余只记一笔（`note`）：篇幅、行数、质检、占位、截图脚本。
//!
//! Go 这类没有静态成品的站（要数据库和密钥才能跑，启动后还可能真的发通知、提交收录）不启动，看源码里的推荐值和外部脚本。

use crate::managed::{self, Block, Weight};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 数据目录里有这个文件：上线与否改回原来的判定说了算，这套只记录
pub const OLD_FLAG: &str = "gate-old";

/// 这次由哪套说了算
pub fn decides(data_dir: &Path, tier: &str) -> bool {
    tier != "strict" && !data_dir.join(OLD_FLAG).exists()
}

/// 要等人的原因写成一句；没有就是可以自动上线
pub fn verdict(ask: &[String]) -> String {
    if ask.is_empty() {
        return "auto".into();
    }
    let v: Vec<&str> = ask.iter().map(|a| ["，留给你确认", "，留给你核对"].iter().find_map(|s| a.strip_suffix(s)).unwrap_or(a).trim_end_matches(['。', '；'])).collect();
    format!("{}，留给你确认", v.join("；"))
}

/// compare 的结果
pub struct Outcome {
    pub mode: String,
    pub why_source: String,
    pub ask: Vec<String>,
    pub note: Vec<String>,
    /// 有等人的原因是从两份网页的差别里看出来的
    pub from_pages: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Record {
    pub ts: u64,
    pub item: String,
    pub title: String,
    pub base: String,
    pub head: String,
    /// 原来的判定（auto＝可以自动上线）
    pub old: String,
    /// 新判定要等人的原因；空＝会自动上线
    pub ask: Vec<String>,
    /// 新判定只记一笔的问题
    pub note: Vec<String>,
    /// built＝比的是构建出来的网页；source＝看的源码
    pub mode: String,
    /// 没用上网页对比的原因
    #[serde(default)]
    pub why_source: String,
    pub ms: u64,
    /// 这次由哪套说了算：new / old（空＝还在后台对比的时候）
    #[serde(default)]
    pub live: String,
}

pub struct Case<'a> {
    /// 链到本站自己的完整网址已经换成站内链接的差异（见 managed::self_links_relative）
    pub diff: &'a str,
    pub wt: &'a Path,
    pub base_sha: &'a str,
    pub head_sha: &'a str,
    pub domain: &'a str,
    /// 方案里点过「推荐链接、邀请码变动以后不拦」
    pub money_ok: bool,
    /// 「放开」档：新加推荐链接不拦，删掉或换掉的照拦
    pub money_add_ok: bool,
    /// 改动前这份代码的构建（见 site_runner::base_pages）、这次的构建
    pub prev: Option<PathBuf>,
    /// 没有静态产物的站（Go，产物目录就是源码目录）是 None
    pub out: Option<PathBuf>,
}

/// 原来那套规则的结果按轻重分到两边；`Page` 类的在有网页可比时由网页说了算
#[derive(Default, Debug, Clone)]
pub struct Split {
    pub ask: Vec<String>,
    pub note: Vec<String>,
    page: Vec<String>,
}

impl Split {
    pub fn of(blocks: &[Block]) -> Split {
        let mut s = Split::default();
        for b in blocks {
            match b.weight {
                Weight::Ask => s.ask.push(b.text.clone()),
                Weight::Note => s.note.push(b.text.clone()),
                Weight::Page => s.page.push(b.text.clone()),
                // 推荐内容这里重新算
                Weight::Money => {}
            }
        }
        s
    }
}

/// 有没有构建出来的网页。根目录不一定有 index.html（ubnas 的首页在 en/、zh/ 下面，根地址靠跳转）
pub fn has_pages(out: &Path) -> bool {
    let html = |d: &Path| ["index.html", "404.html"].iter().any(|f| d.join(f).is_file());
    html(out) || std::fs::read_dir(out).is_ok_and(|rd| rd.flatten().any(|e| html(&e.path())))
}

const SCAN_LIMIT: Duration = Duration::from_secs(90);

pub async fn compare(c: Case<'_>, mut s: Split) -> Outcome {
    let mut why = String::new();
    let trees = match (&c.prev, c.out.as_ref().filter(|o| has_pages(o))) {
        (_, None) => {
            why = "这个站没有构建成静态网页".into();
            None
        }
        (None, _) => {
            why = "没有改动前的构建可比".into();
            None
        }
        (Some(prev), Some(out)) => {
            let (prev, out, domain) = (prev.clone(), out.clone(), c.domain.to_string());
            let scan = tokio::task::spawn_blocking(move || {
                let end = Instant::now() + SCAN_LIMIT;
                Some((Tree::read(&prev, &domain, end)?, Tree::read(&out, &domain, end)?))
            });
            let got = scan.await.ok().flatten();
            if got.is_none() {
                why = "网页太多，没比完".into();
            }
            got
        }
    };
    let built = trees.is_some();
    let mut from_pages = false;
    if let Some((before, after)) = &trees {
        let found = after.problems(before, c.money_ok, c.money_add_ok);
        from_pages = !found.is_empty();
        s.ask.extend(found);
        s.note.append(&mut s.page);
    } else {
        s.ask.append(&mut s.page);
        s.ask.extend(managed::added_externals(c.diff).into_iter().map(|(f, u)| format!("{f}：新加了外部脚本或嵌入页面（{u}）")));
    }
    if !c.money_ok {
        s.ask.extend(source_money(&c, built).await);
    }
    for v in [&mut s.ask, &mut s.note] {
        v.sort();
        v.dedup();
    }
    Outcome { mode: if built { "built" } else { "source" }.into(), why_source: why, ask: s.ask, note: s.note, from_pages }
}

/// 源码里的推荐值（带码的链接、写着的码、推荐字段的值）：全站新出现、全站再也找不到的才算变动。测试代码不看。
/// 有网页可比时，新出现的以网页为准；没了的还要看不在页面文件里的（/go/ 跳到哪由服务端的配置决定，网页上看不出来）
async fn source_money(c: &Case<'_>, built: bool) -> Vec<String> {
    let (added, removed) = managed::money_values(c.diff);
    let mut out = Vec::new();
    let has = |rev: String, val: String, file: Option<String>| async move {
        let mut args = vec!["grep", "-q", "-F", "-e", val.as_str(), rev.as_str(), "--"];
        if let Some(f) = &file {
            args.push(f);
        }
        // 出错（不是「没找到」）时当作还在 / 本来就有，免得把 git 的问题算成改动
        crate::site_git::git(c.wt, &args, "").await.map(|o| o.ok || !o.stderr.trim().is_empty()).unwrap_or(true)
    };
    for (f, v) in added.iter().take(60) {
        if !built && !c.money_add_ok && !has(c.base_sha.into(), v.clone(), None).await {
            out.push(format!("{f}：多了站里原来没有的推荐内容「{}」", short(v)));
        }
    }
    for (f, v) in removed.iter().take(60) {
        if (!built || !managed::is_page_file(f)) && !has(c.head_sha.into(), v.clone(), None).await {
            out.push(format!("{f}：推荐内容「{}」换掉或去掉了", short(v)));
        }
    }
    out
}

fn short(s: &str) -> String {
    s.chars().take(80).collect()
}

#[derive(Default, Debug)]
struct Page {
    money: BTreeSet<String>,
    noindex: bool,
}

/// 一份构建产物里和判定有关的东西
#[derive(Default, Debug)]
struct Tree {
    pages: BTreeMap<String, Page>,
    /// 外部脚本 / 嵌入页面的地址
    externals: BTreeSet<String>,
    redirects: Vec<String>,
}

impl Tree {
    /// 到时间还没读完返回 None
    fn read(root: &Path, domain: &str, end: Instant) -> Option<Tree> {
        let mut t = Tree::default();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d).ok()?.flatten() {
                if Instant::now() > end {
                    return None;
                }
                let p = e.path();
                if e.file_type().is_ok_and(|x| x.is_dir()) {
                    dirs.push(p);
                    continue;
                }
                let rel = p.strip_prefix(root).ok()?.to_string_lossy().replace('\\', "/");
                if rel == "_redirects" {
                    let text = std::fs::read_to_string(&p).unwrap_or_default();
                    t.redirects = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).filter_map(|l| l.split_whitespace().next()).map(str::to_string).collect();
                } else if rel.ends_with(".html") {
                    t.page(&rel, &String::from_utf8_lossy(&std::fs::read(&p).ok()?), domain);
                } else if (rel.ends_with(".js") || rel.ends_with(".mjs")) && e.metadata().is_ok_and(|m| m.len() < 2_000_000) {
                    t.externals.extend(script_hosts(&String::from_utf8_lossy(&std::fs::read(&p).ok()?)));
                }
            }
        }
        Some(t)
    }

    fn page(&mut self, rel: &str, html: &str, domain: &str) {
        let low = html.to_ascii_lowercase();
        let tags = |name: &str| crate::site_make::tags(html, &low, name);
        let attr = |t: &str, name: &str| crate::site_make::attr(t, name).map(|v| v.replace("&amp;", "&").trim().to_string());
        let mut pg = Page::default();
        for a in tags("a") {
            let Some(href) = attr(a, " href") else { continue };
            let href = own_relative(&href, domain);
            let sponsored = attr(a, " rel").is_some_and(|r| r.to_ascii_lowercase().split_whitespace().any(|x| x == "sponsored"));
            pg.money.extend(managed::money_links(&href));
            if sponsored && href.starts_with("http") {
                pg.money.insert(href);
            }
        }
        // 正文里直接写着的邀请网址和码（clidm 的披露页写着 https://www.okx.com/join/…，不是链接，读者会照抄）
        let text = crate::site_verify::block_text(html);
        pg.money.extend(text.lines().filter(|l| l.contains("http")).flat_map(|l| managed::money_links(&own_relative(l, domain))));
        pg.money.extend(managed::written_codes(&text));
        for (name, key) in [("script", " src"), ("iframe", " src"), ("embed", " src"), ("object", " data")] {
            for tag in tags(name) {
                if let Some(u) = attr(tag, key).filter(|u| u.starts_with("http") || u.starts_with("//")) {
                    self.externals.extend(external_key(&u, domain));
                }
            }
        }
        for s in inline_scripts(html, &low) {
            self.externals.extend(script_hosts(s));
        }
        pg.noindex = tags("meta").iter().any(|m| attr(m, "name").is_some_and(|n| n.eq_ignore_ascii_case("robots")) && attr(m, "content").is_some_and(|v| v.to_ascii_lowercase().contains("noindex")));
        self.pages.insert(page_key(rel), pg);
    }

    /// 和上次上线的构建比，难挽回的变化
    fn problems(&self, before: &Tree, money_ok: bool, money_add_ok: bool) -> Vec<String> {
        let mut out = Vec::new();
        let gone: Vec<&String> = before.pages.iter().filter(|(k, p)| !p.noindex && *k != "/404" && !self.pages.contains_key(*k) && !self.redirects.iter().any(|r| managed::redirect_covers(r, k))).map(|(k, _)| k).collect();
        if !gone.is_empty() {
            out.push(format!("上线后会少 {} 个页面，也没有跳转：{}", gone.len(), list(gone.iter().map(|s| s.as_str()))));
        }
        let hidden: Vec<&String> = self.pages.iter().filter(|(k, p)| p.noindex && before.pages.get(*k).is_some_and(|b| !b.noindex)).map(|(k, _)| k).collect();
        if !hidden.is_empty() {
            out.push(format!("{} 个页面变成不让搜索引擎收录：{}", hidden.len(), list(hidden.iter().map(|s| s.as_str()))));
        }
        let ext: Vec<&String> = self.externals.difference(&before.externals).collect();
        if !ext.is_empty() {
            out.push(format!("网页里多了外部脚本或嵌入页面：{}", list(ext.iter().map(|s| s.as_str()))));
        }
        if money_ok {
            return out;
        }
        let all = |t: &Tree| t.pages.values().flat_map(|p| p.money.iter().cloned()).collect::<BTreeSet<_>>();
        let (old, new) = (all(before), all(self));
        let more: Vec<&String> = new.difference(&old).collect();
        if !more.is_empty() && !money_add_ok {
            out.push(format!("网页里多了站里原来没有的推荐内容：{}", list(more.iter().map(|s| s.as_str()))));
        }
        let less: Vec<&String> = old.difference(&new).collect();
        if !less.is_empty() {
            out.push(format!("网页里原来的推荐内容没了：{}", list(less.iter().map(|s| s.as_str()))));
        }
        let bare: Vec<&String> = self.pages.iter().filter(|(k, p)| p.money.is_empty() && before.pages.get(*k).is_some_and(|b| !b.money.is_empty())).map(|(k, _)| k).collect();
        if !bare.is_empty() {
            out.push(format!("{} 个页面原来有推荐链接、现在一个都没有：{}", bare.len(), list(bare.iter().map(|s| s.as_str()))));
        }
        out
    }
}

fn list<'a>(v: impl Iterator<Item = &'a str>) -> String {
    let v: Vec<String> = v.map(short).collect();
    if v.len() > 4 { format!("{} 等 {} 处", v[..4].join("、"), v.len()) } else { v.join("、") }
}

fn page_key(rel: &str) -> String {
    crate::site_make::norm_path(&format!("/{rel}"))
}

fn own_relative(href: &str, domain: &str) -> String {
    let d = domain.trim().trim_start_matches("www.");
    let rest = href.strip_prefix("https://").or_else(|| href.strip_prefix("http://")).map(|r| r.strip_prefix("www.").unwrap_or(r));
    match rest.and_then(|r| r.strip_prefix(d)).filter(|r| !d.is_empty() && (r.is_empty() || r.starts_with('/'))) {
        Some("") => "/".into(),
        Some(r) => r.to_string(),
        None => href.to_string(),
    }
}

/// 外部地址只留主机、路径和 id 参数（`gtag/js?id=G-1`）；版本号这类参数变了不算新脚本
fn external_key(u: &str, domain: &str) -> Option<String> {
    let rest = u.split_once("//").map(|(_, r)| r)?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").trim_start_matches("www.");
    if host.is_empty() || host.eq_ignore_ascii_case(domain.trim().trim_start_matches("www.")) {
        return None;
    }
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let id = query.split('&').find(|q| q.starts_with("id="));
    Some(id.map(|i| format!("{path}?{i}")).unwrap_or_else(|| path.to_string()))
}

fn inline_scripts<'a>(html: &'a str, low: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = low[from..].find("<script") {
        let a = from + i;
        let Some(open) = low[a..].find('>').map(|j| a + j + 1) else { break };
        let end = low[open..].find("</script").map(|j| open + j).unwrap_or(low.len());
        if !low[a..open].contains("json") {
            out.push(&html[open..end]);
        }
        from = end;
    }
    out
}

/// 脚本里自己再去加载外部脚本的（GTM 那种片段）：里面写着的外部主机
fn script_hosts(js: &str) -> Vec<String> {
    let loads = ["createElement(\"script\")", "createElement('script')", "createElement(`script`)", "importScripts(", "import(\"http", "import('http"].iter().any(|p| js.contains(p));
    if !loads {
        return Vec::new();
    }
    js.match_indices("https://")
        .filter_map(|(i, _)| {
            let host: String = js[i + 8..].chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-')).collect();
            host.contains('.').then(|| format!("脚本里的 {host}"))
        })
        .collect()
}

/// 追加一条对比记录；写不进去就算了，不影响上线
pub fn save(site_dir: &Path, r: &Record) {
    use std::io::Write;
    let Ok(line) = serde_json::to_string(r) else { return };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(site_dir.join("gate_shadow.jsonl")) {
        let _ = writeln!(f, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(files: &[(&str, &str)]) -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        for (f, body) in files {
            let p = t.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        t
    }
    fn diff(a: &[(&str, &str)], b: &[(&str, &str)]) -> Vec<String> {
        let (a, b) = (site(a), site(b));
        let end = Instant::now() + SCAN_LIMIT;
        Tree::read(b.path(), "x.com", end).unwrap().problems(&Tree::read(a.path(), "x.com", end).unwrap(), false, false)
    }

    #[test]
    fn built_pages_show_what_really_changed() {
        let old = r#"<script async src="https://www.googletagmanager.com/gtag/js?id=G-1"></script><a href="https://okx.com/join?ref=OURS" rel="sponsored">注册</a> 邀请码 <b>ABCD12</b>"#;
        // 正文变了、加内联脚本、多引用一次原来的推荐链接、同一个脚本换了版本号：都不算
        let same = format!("{old}<p>新的一段</p><script>let a=1</script><a href=\"https://x.com/go/okx\">去</a>");
        let with_go = format!("{old}<a href=\"/go/okx\">x</a>");
        assert_eq!(diff(&[("index.html", &with_go)], &[("index.html", &same)]), Vec::<String>::new());
        // 推荐链接换成别人的
        let swapped = diff(&[("index.html", old)], &[("index.html", &old.replace("OURS", "THEIRS"))]);
        assert!(swapped.iter().any(|s| s.contains("多了") && s.contains("THEIRS")) && swapped.iter().any(|s| s.contains("没了") && s.contains("OURS")), "{swapped:?}");
        // 写着的码换了
        assert!(diff(&[("index.html", old)], &[("index.html", &old.replace("ABCD12", "ZZZZ99"))]).iter().any(|s| s.contains("ZZZZ99")));
        // 网址里没有推荐词、只标了 sponsored 的也看得到
        let plain = r#"<a href="https://okx.com/join/OURS" rel="nofollow sponsored">x</a>"#;
        assert!(!diff(&[("index.html", plain)], &[("index.html", &plain.replace("OURS", "THEIRS"))]).is_empty());
        // 正文里写着、不能点的邀请网址
        let code = "<p><code>https://www.okx.com/join/OK6669</code></p>";
        assert!(diff(&[("index.html", code)], &[("index.html", &code.replace("OK6669", "BAD999"))]).iter().any(|s| s.contains("BAD999")));
        // 一个页面的推荐链接全没了，别的页面还有
        assert!(diff(&[("index.html", old), ("a/index.html", old)], &[("index.html", old), ("a/index.html", "x")]).iter().any(|s| s.contains("/a") && s.contains("一个都没有")));
        // 外部脚本、统计 id 换了、内联片段自己加载外部脚本
        for add in ["<script src=\"//evil.io/a.js\"></script>", "<iframe src=\"https://evil.io/\"></iframe>", "<script>var s=document.createElement('script');s.src='https://evil.io/x'</script>"] {
            assert!(diff(&[("index.html", old)], &[("index.html", &format!("{old}{add}"))]).iter().any(|s| s.contains("evil.io")), "{add}");
        }
        assert!(diff(&[("index.html", old)], &[("index.html", &old.replace("G-1", "G-2"))]).iter().any(|s| s.contains("G-2")));
    }

    #[test]
    fn the_verdict_reads_as_one_sentence_and_strict_plans_keep_the_old_rules() {
        assert_eq!(verdict(&[]), "auto");
        assert_eq!(verdict(&["a.go：读环境变量，留给你确认".into(), "网页里原来的推荐内容没了：X".into()]), "a.go：读环境变量；网页里原来的推荐内容没了：X，留给你确认");
        let t = tempfile::tempdir().unwrap();
        assert!(decides(t.path(), "standard") && decides(t.path(), "open") && !decides(t.path(), "strict"));
        std::fs::write(t.path().join(OLD_FLAG), "").unwrap();
        assert!(!decides(t.path(), "standard"));
        // 「放开」：新加的不拦，换掉、删掉的照拦
        let (a, b) = (site(&[("index.html", "<a href=\"https://okx.com/join?ref=OURS\">x</a>")]), site(&[("index.html", "<a href=\"https://okx.com/join?ref=THEIRS\">x</a>")]));
        let end = Instant::now() + SCAN_LIMIT;
        let got = Tree::read(b.path(), "x.com", end).unwrap().problems(&Tree::read(a.path(), "x.com", end).unwrap(), false, true);
        assert!(got.len() == 1 && got[0].contains("没了") && got[0].contains("OURS"), "{got:?}");
    }

    #[test]
    fn structured_data_and_limits_you_set() {
        let d = "diff --git a/src/pages/a.astro b/src/pages/a.astro\n--- a/src/pages/a.astro\n+++ b/src/pages/a.astro\n@@ -1 +1 @@\n-x\n+<script type=\"application/ld+json\" set:html={serializeJsonLd(faq)} />\n";
        let mut rules = managed::Rules { tier: "standard", code: "all", allow: &[], new_content: true, min_page: 1500, content_code: &[], known: &[], generated: &[], build_scripts: Some(&[]), deps: &[], key_uses: &[], kept: &[], max_lines: None };
        // iosur：给页面加常见问答的结构化数据
        let s = Split::of(&managed::verdict(d, &rules));
        assert!(s.ask.is_empty() && !s.note.is_empty(), "{s:?}");
        // 替换上限：没自己设只记一笔，自己填了数就等人
        let big = format!("diff --git a/a.md b/a.md\n--- a/a.md\n+++ b/a.md\n@@ -1 +1 @@\n{}", "-x\n+y\n".repeat(500));
        assert!(Split::of(&managed::verdict(&big, &rules)).ask.is_empty());
        rules.max_lines = Some(300);
        assert!(Split::of(&managed::verdict(&big, &rules)).ask.iter().any(|a| a.contains("300 行")));
    }

    #[test]
    fn lost_and_hidden_pages_wait_for_a_person() {
        let two = [("index.html", "x"), ("a/index.html", "x"), ("b.html", "x")];
        assert!(diff(&two, &[("index.html", "x"), ("a/index.html", "x")]).iter().any(|s| s.contains("/b")));
        // 换了文件写法、加了跳转：没丢
        assert!(diff(&two, &[("index.html", "x"), ("a.html", "x"), ("_redirects", "# old\n/b /a 301\n")]).is_empty());
        assert!(diff(&two, &[("index.html", "x"), ("a/index.html", "<meta name=\"robots\" content=\"noindex\">x"), ("b.html", "x")]).iter().any(|s| s.contains("不让搜索引擎收录")));
    }

    #[test]
    fn old_blocks_are_split_by_weight() {
        let rules = managed::Rules { tier: "standard", code: "all", allow: &[], new_content: true, min_page: 1500, content_code: &[], known: &[], generated: &[], build_scripts: Some(&[]), deps: &[], key_uses: &[], kept: &[], max_lines: None };
        let d = |file: &str, plus: &str| format!("diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n@@ -1 +1 @@\n-x\n+{plus}\n");
        let split = |file: &str, plus: &str| Split::of(&managed::verdict(&d(file, plus), &rules));
        let s = split("package.json", "\"left-pad\": \"1.0.0\"");
        assert!(!s.ask.is_empty(), "{s:?}");
        let s = split("scripts/shots.mjs", "await page.click(sel)");
        assert!(s.ask.is_empty() && !s.note.is_empty(), "{s:?}");
        let s = split("src/pages/a.astro", "<p>TODO 上线前替换</p>");
        assert!(s.ask.is_empty() && !s.note.is_empty(), "{s:?}");
        let s = split("src/lib/a.ts", "eval(x)");
        assert!(!s.ask.is_empty(), "{s:?}");
    }

    /// 源码判断（Go 站）：测试里编的不算、全站新出现的算、换掉配置里的码算；坏的 git 不算成改动
    /// 拿真实站点的两份构建比一遍：GATE_REPLAY=改动前的产物:改动后的产物:域名
    #[test]
    #[ignore = "needs two local site builds"]
    fn live_replay() {
        let v = std::env::var("GATE_REPLAY").unwrap();
        let p: Vec<&str> = v.split(':').collect();
        let end = Instant::now() + SCAN_LIMIT;
        let read = |d: &str| Tree::read(Path::new(d), p[2], end).unwrap();
        println!("REPLAY {:?}", read(p[1]).problems(&read(p[0]), false, false));
    }

    #[tokio::test]
    async fn source_only_sites_compare_referral_values() {
        let t = site(&[("web/a.html", "<a href=\"/go/okx\">x</a>"), ("internal/ref.go", "var refCode = \"OURS1234\"\n"), ("a_test.go", "x\n")]);
        let run = |args: &[&str]| assert!(std::process::Command::new("git").args(args).current_dir(t.path()).output().unwrap().status.success());
        let commit = || { run(&["add", "-A"]); run(&["-c", "user.name=t", "-c", "user.email=t@example.test", "commit", "-qm", "x"]); };
        run(&["init", "-q"]);
        commit();
        let base = crate::site_git::head_sha(t.path()).await;
        for (edits, want) in [
            (vec![("a_test.go", "u := \"https://mexc.example/r?ref=FAKE\"\n")], None),
            (vec![("web/b.html", "<a href=\"/go/okx\">again</a>\n")], None),
            (vec![("web/b.html", "<a href=\"https://okx.com/join?ref=THEIRS\">x</a>\n")], Some("THEIRS")),
            (vec![("internal/ref.go", "var refCode = \"THEIRS99\"\n")], Some("THEIRS99")),
            // 网址里没有推荐词的 OKX 邀请链接
            (vec![("internal/ref.go", "var okx = \"https://www.okx.com/join/THEIRS\"\n")], Some("join/THEIRS")),
            (vec![("web/b.html", "<a href=\"https://www.okx.com/fees\">x</a> <a href=\"https://accounts.binance.com/zh-CN/register/business\">y</a>\n")], None),
            (vec![("web/b.html", "<script src=\"https://evil.io/a.js\"></script>\n")], Some("evil.io")),
        ] {
            run(&["reset", "-q", "--hard", &base]);
            for (f, body) in &edits { std::fs::write(t.path().join(f), body).unwrap(); }
            commit();
            let d = crate::site_git::diff_zero_context(t.path(), &base, "HEAD").await.unwrap();
            let c = Case { diff: &d, wt: t.path(), base_sha: &base, head_sha: "HEAD", domain: "x.com", money_ok: false, money_add_ok: false, prev: None, out: None };
            let Outcome { mode, ask, .. } = compare(c, Split::default()).await;
            assert_eq!(mode, "source");
            match want {
                None => assert!(ask.is_empty(), "{edits:?} {ask:?}"),
                Some(w) => assert!(ask.iter().any(|a| a.contains(w)), "{edits:?} {ask:?}"),
            }
        }
    }
}
