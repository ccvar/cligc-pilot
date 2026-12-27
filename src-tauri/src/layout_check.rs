//! 上线前看一眼排版：把改完的网站在本机跑起来，用浏览器按桌面和手机两种宽度打开这次改到的页面，
//! 找正文被挤成窄条、文字叠在一起、内容超出屏幕（怎么量见 builtin/render.js 的 measureLayout）。
//! 线上现在就有的同样问题是旧毛病，不算这次的。打不开、量不了就跳过，不挡上线。
//! 来由：ccvar 的 /zh/pay/paypal 步骤里写了小列表，被外层步骤的两栏样式套住，文字挤成一条，而别的检查全过。
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::site_jobs::Job;
use crate::sites::Site;

/// 一次最多看几个页面：每个页面两种宽度、本机和线上各开一遍
const MAX_PAGES: usize = 6;

#[derive(serde::Deserialize, Clone, Debug, PartialEq)]
pub struct Issue {
    pub kind: String,
    /// 哪一类元素上的哪一种问题：和线上对比用
    pub sig: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub info: String,
}

#[derive(serde::Deserialize, Clone, Debug)]
struct Row {
    i: usize,
    size: String,
    ok: bool,
    #[serde(default)]
    status: u16,
    /// 最后停在哪个地址
    #[serde(default)]
    href: String,
    #[serde(default)]
    issues: Vec<Issue>,
}

/// 查的结果：看了几个页面、这次新出现的问题（给人看的一句话）
#[derive(Default, Debug)]
pub struct Outcome {
    pub pages: usize,
    pub problems: Vec<String>,
}

/// 要看的页面路径：新页面在前，去重，只要本站的
fn paths(pages: &[String], new_pages: &[String], domain: &str) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for u in new_pages.iter().chain(pages) {
        let path = match reqwest::Url::parse(u) {
            Ok(x) if x.host_str().is_some_and(|h| h.trim_start_matches("www.") == domain.trim_start_matches("www.")) => x.path().to_string(),
            Ok(_) => continue,
            Err(_) if u.starts_with('/') && !u.starts_with("//") => u.clone(),
            Err(_) => continue,
        };
        if !v.contains(&path) {
            v.push(path);
        }
    }
    v.truncate(MAX_PAGES);
    v
}

/// 本机量到的里面，线上（这次看的任何一个页面、同一种宽度）没有的才算这次引起的
fn fresh(local: &[Row], live: &[Row], paths: &[String]) -> Vec<String> {
    let old: HashSet<(&str, &str)> = live.iter().flat_map(|r| r.issues.iter().map(|x| (r.size.as_str(), x.sig.as_str()))).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for r in local.iter().filter(|r| r.ok && r.status < 400) {
        for x in r.issues.iter().filter(|x| !old.contains(&(r.size.as_str(), x.sig.as_str()))) {
            if !seen.insert((r.i, x.sig.as_str())) {
                continue; // 桌面和手机上是同一处，说一次就够
            }
            let what = match x.kind.as_str() {
                "narrow" => "正文被挤成窄条",
                "overlap" => "文字重叠",
                _ => "内容超出屏幕",
            };
            let place = x.sig.split_once('|').map(|(_, p)| p).unwrap_or("");
            let size = if r.size == "mobile" { "手机宽度" } else { "桌面宽度" };
            out.push(format!("{}（{size}）{what}：「{}」{}，位置 {place}", paths.get(r.i).map(String::as_str).unwrap_or(""), x.text, x.info));
        }
    }
    out
}

/// Makefile 里 `run` / `dev` 这一条最后的 `go run …`，端口换成 `port`。
/// 改成先编译到 `bin` 再运行：`go run` 每次都往 Go 的缓存里存一份几十 MB 的程序，编译到临时目录用完就删。
/// 带 Makefile 变量、要先做别的构建的看不懂，返回 None
fn go_run_cmd(makefile: &str, port: u16, bin: &str) -> Option<String> {
    let mut lines = makefile.lines();
    lines.find(|l| ["run:", "dev:"].iter().any(|t| l.starts_with(t)))?;
    let recipe: Vec<&str> = lines.take_while(|l| l.starts_with('\t')).map(|l| l.trim().trim_start_matches('@')).collect();
    let last = recipe.last()?;
    if !last.contains("go run ") || recipe.join("\n").contains("$(") || recipe[..recipe.len() - 1].iter().any(|l| !l.starts_with("mkdir ")) {
        return None;
    }
    let mut cmd = String::new();
    let mut rest: &str = last;
    while let Some(at) = rest.find(':') {
        let (head, tail) = (&rest[..at], &rest[at + 1..]);
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        if !(4..=5).contains(&digits) {
            cmd.push_str(&rest[..at + 1]);
            rest = tail;
            continue;
        }
        cmd.push_str(head);
        // `:8080`、`0.0.0.0:8080` 会对外网开口：只听本机
        if let Some(h) = cmd.strip_suffix("0.0.0.0") {
            cmd.truncate(h.len());
        }
        if !cmd.ends_with(|c: char| c.is_ascii_alphanumeric()) {
            cmd.push_str("127.0.0.1");
        }
        cmd.push_str(&format!(":{port}"));
        rest = &tail[digits..];
    }
    cmd.push_str(rest);
    // `变量=值… go run 包 参数…`；包前面带开关的（-tags 之类）不猜
    let (vars, rest) = cmd.split_once("go run ")?;
    let (pkg, args) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
    if pkg.starts_with('-') || cmd.contains("&&") || cmd.contains(';') {
        return None;
    }
    let before: String = recipe[..recipe.len() - 1].iter().map(|l| format!("{l} && ")).collect();
    Some(format!("{before}go build -o '{bin}' {pkg} && {vars}'{bin}' {args}").trim_end().to_string())
}

/// 本机跑着的网站；丢掉时停掉
enum Server {
    Static(tokio::task::JoinHandle<()>),
    Go(Option<std::process::Child>, #[allow(dead_code)] tempfile::TempDir),
}
impl Drop for Server {
    fn drop(&mut self) {
        match self {
            Server::Static(t) => t.abort(),
            Server::Go(c, _) => {
                if let Some(c) = c.take() {
                    crate::kill_preview_tree(c);
                }
            }
        }
    }
}

/// 把改完的网站在本机跑起来，返回地址
async fn serve(app: &Path, out: &Path, wt: &Path, job: &Job) -> Result<(Server, String), String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let origin = format!("http://127.0.0.1:{port}");
    if out.join("index.html").is_file() {
        let task = tokio::spawn(crate::static_server::serve(out.to_path_buf(), listener));
        return Ok((Server::Static(task), origin));
    }
    drop(listener);
    if !app.join("go.mod").is_file() {
        return Err("不是静态网站，也不是 Go 网站".into());
    }
    let makefile = std::fs::read_to_string(app.join("Makefile")).unwrap_or_default();
    // 在临时目录里跑一份提交好的代码：网站启动会建数据库、写数据文件，别留在工作区里跟着提交
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let bin = tmp.path().join(if cfg!(windows) { "site.exe" } else { "site" });
    let cmd = go_run_cmd(&makefile, port, &bin.to_string_lossy()).ok_or("Makefile 里没有能直接用的 go run 启动命令")?;
    let tar = tmp.path().join("code.tar");
    let code = tmp.path().join("code");
    std::fs::create_dir_all(&code).map_err(|e| e.to_string())?;
    crate::site_git::git_ok(wt, &["archive", "--format=tar", "-o", &tar.to_string_lossy(), "HEAD"], "").await?;
    let ok = tokio::process::Command::new("tar").arg("-xf").arg(&tar).arg("-C").arg(&code).status().await.map_err(|e| e.to_string())?.success();
    if !ok {
        return Err("解不开代码包".into());
    }
    let dir = code.join(app.strip_prefix(wt).unwrap_or(Path::new("")));
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).map_err(|e| e.to_string())?;
    let (addr, port_s, data_s, db) = (format!("127.0.0.1:{port}"), port.to_string(), data.to_string_lossy().into_owned(), data.join("site.db").to_string_lossy().into_owned());
    // 网站启动时可能会提交 IndexNow、抓行情：代理指到一个没人听的端口，本机这份连不出去
    const NOWHERE: &str = "http://127.0.0.1:9";
    let env = [
        ("ADDR", addr.as_str()),
        ("APP_ADDR", &addr),
        ("LISTEN_ADDR", &addr),
        ("PORT", &port_s),
        ("DATA_DIR", &data_s),
        ("DB_PATH", &db),
        ("DATABASE_PATH", &db),
        ("HTTP_PROXY", NOWHERE),
        ("HTTPS_PROXY", NOWHERE),
        ("http_proxy", NOWHERE),
        ("https_proxy", NOWHERE),
        ("NO_PROXY", "127.0.0.1,localhost"),
        ("no_proxy", "127.0.0.1,localhost"),
        ("GOPROXY", "off"),
    ];
    job.line("看排版：在本机临时跑一份改好的网站");
    let child = crate::spawn_preview_cmd(&cmd, &dir.to_string_lossy(), &env)?;
    let mut server = Server::Go(Some(child), tmp);
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build().map_err(|e| e.to_string())?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(120) && !job.canceled() {
        if let Server::Go(Some(c), _) = &mut server {
            if let Ok(Some(_)) = c.try_wait() {
                return Err("本机启动后自己退出了".into());
            }
        }
        if client.get(&origin).send().await.is_ok() {
            return Ok((server, origin));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err("本机启动超时".into())
}

async fn measure(script: &Path, origin: &str, paths: &[String]) -> Result<Vec<Row>, String> {
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let urls: Vec<String> = paths.iter().map(|p| format!("{}{p}", origin.trim_end_matches('/'))).collect();
    let list = tmp.path().join("urls.json");
    std::fs::write(&list, serde_json::to_vec(&urls).unwrap_or_default()).map_err(|e| e.to_string())?;
    let run = tokio::process::Command::new(crate::brains::resolve_bin("node"))
        .arg(script)
        .args(["--layout", "1", "--wait", "1000", "--timeout", "15000", "--list"])
        .arg(&list)
        .arg("--out")
        .arg(tmp.path().join("out"))
        .kill_on_drop(true)
        .output();
    let o = tokio::time::timeout(Duration::from_secs(30 + paths.len() as u64 * 40), run).await.map_err(|_| "浏览器超时".to_string())?.map_err(|e| format!("启动浏览器失败：{e}"))?;
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    let rows: Vec<Row> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    if rows.is_empty() {
        let why = text.lines().find_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()?["error"].as_str().map(str::to_string));
        return Err(why.unwrap_or_else(|| "浏览器没有结果".into()));
    }
    Ok(rows)
}

/// 查这次改到的页面。Err＝没法查（写进日志就行，不挡上线）
pub async fn run(data_dir: &Path, site: &Site, wt: &Path, out: &Path, pages: &[String], new_pages: &[String], job: &Job) -> Result<Outcome, String> {
    let paths = paths(pages, new_pages, &site.domain);
    if paths.is_empty() {
        return Ok(Outcome::default());
    }
    let script: PathBuf = crate::tools::ensure_render(data_dir).map_err(|e| e.to_string())?;
    let (server, origin) = serve(&site.app_dir(wt), out, wt, job).await?;
    let local = measure(&script, &origin, &paths).await;
    tokio::task::spawn_blocking(move || drop(server)).await.ok();
    // 本机这份跳去了线上域名：看到的是线上的旧页面，不能算看过
    let local: Vec<Row> = local?.into_iter().filter(|r| r.href.starts_with(&origin)).collect();
    let seen: HashSet<usize> = local.iter().filter(|r| r.ok && r.status < 400).map(|r| r.i).collect();
    if seen.is_empty() {
        return Err("改到的页面在本机这份里打不开".into());
    }
    let mut problems = fresh(&local, &[], &paths);
    if !problems.is_empty() {
        // 和线上比：首页也看，新页面用的公共部分（导航、页脚）有旧毛病时不算到它头上
        let mut live = paths.clone();
        if !live.iter().any(|p| p == "/") {
            live.push("/".into());
        }
        let rows = measure(&script, &format!("https://{}", site.domain), &live).await.map_err(|e| format!("线上的打不开，没法对比：{e}"))?;
        if !rows.iter().any(|r| r.ok && r.status < 400) {
            return Err("线上的打不开，没法对比".into());
        }
        problems = fresh(&local, &rows, &paths);
    }
    Ok(Outcome { pages: seen.len(), problems })
}

/// 交回 AI 修的话
pub fn fix_message(title: &str, problems: &[String]) -> String {
    format!(
        "你刚才在当前分支上为「{title}」做的改动，Pilot 用浏览器打开看了一遍，排版有问题（线上现在没有）：\n{}\n\n\
请找到原因改好：\n\
- 多半是网站的样式套到了不该套的地方：比如步骤写成 `.steps li {{ display: grid }}`，正文里的小列表也被排成窄栏，改成只管自己那一层的 `.steps > li`（同一组里的 ::before、:last-child 和手机宽度下的规则一起改）；\n\
- 样式不好改，就换一种内容写法（比如把小列表改成段落），意思不能少；\n\
- 内容超出屏幕：宽表格、长网址、大图要能在自己的框里滚动或换行；\n\
- 只改和这几处有关的地方，不要改依赖、构建和部署配置。\n",
        problems.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(i: usize, size: &str, sigs: &[&str]) -> Row {
        let issues = sigs.iter().map(|s| Issue { kind: s.split('|').next().unwrap().into(), sig: s.to_string(), text: "字".into(), info: "窄".into() }).collect();
        Row { i, size: size.into(), ok: true, status: 200, href: String::new(), issues }
    }

    #[test]
    fn only_problems_the_live_site_does_not_have_count() {
        let p = vec!["/a".to_string(), "/b".to_string()];
        let local = [row(0, "desktop", &["narrow|ol > li"]), row(0, "mobile", &["narrow|ol > li", "overflow|table"]), row(1, "mobile", &["overflow|table"])];
        let live = [row(1, "mobile", &["overflow|table"])];
        let v = fresh(&local, &live, &p);
        assert_eq!(v.len(), 1, "同一处桌面和手机只说一次，线上已有的不算：{v:?}");
        assert!(v[0].starts_with("/a（桌面宽度）正文被挤成窄条"), "{v:?}");
        // 本机打不开的页面（404 页）不拿来判
        let missing = Row { status: 404, ..row(0, "desktop", &["narrow|x"]) };
        assert!(fresh(&[missing], &[], &p).is_empty());
    }

    #[test]
    fn looks_at_new_pages_first_and_only_this_site() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let v = paths(&s(&["https://a.com/x", "https://b.com/no", "/y"]), &s(&["https://www.a.com/new", "https://a.com/x?p=1"]), "a.com");
        assert_eq!(v, ["/new", "/x", "/y"]);
    }

    #[test]
    fn go_sites_start_from_their_own_makefile() {
        let c = |m: &str| go_run_cmd(m, 5000, "/t/site");
        assert_eq!(c("test:\n\tgo test ./...\n\nrun:\n\tgo run ./cmd/server\n\nx:\n").as_deref(), Some("go build -o '/t/site' ./cmd/server && '/t/site'"));
        assert_eq!(
            c("run:\n\tENV=dev ADDR=:8080 BASE_URL=http://localhost:8080 DB_PATH=data/dev.db go run ./cmd/iepto\n").as_deref(),
            Some("go build -o '/t/site' ./cmd/iepto && ENV=dev ADDR=127.0.0.1:5000 BASE_URL=http://localhost:5000 DB_PATH=data/dev.db '/t/site'")
        );
        assert_eq!(c("run:\n\t@mkdir -p data\n\tgo run ./cmd/w -addr :8090\n").as_deref(), Some("mkdir -p data && go build -o '/t/site' ./cmd/w && '/t/site' -addr 127.0.0.1:5000"));
        // 要先构建前端、带变量、直接跑旧程序的：不猜
        assert_eq!(c("run:\n\tnpm run build\n\tgo run ./cmd/dzpto -addr :8092\n"), None);
        assert_eq!(c("run:\n\t$(BIN) serve\n"), None);
        assert_eq!(c("build:\n\tgo build\n"), None);
    }

    /// 真跑一遍（要本机有 Node、Chrome、Go）：
    /// LAYOUT_REPO=<网站代码> LAYOUT_DOMAIN=ccvar.com LAYOUT_OUT=. LAYOUT_PAGES=/zh/pay/paypal cargo test -- --ignored layout_check::tests::live
    #[tokio::test]
    #[ignore]
    async fn live_site_from_env() {
        let Ok(repo) = std::env::var("LAYOUT_REPO") else { return };
        let domain = std::env::var("LAYOUT_DOMAIN").unwrap();
        let out = Path::new(&repo).join(std::env::var("LAYOUT_OUT").unwrap_or_else(|_| ".".into()));
        let pages: Vec<String> = std::env::var("LAYOUT_PAGES").unwrap().split(',').map(str::to_string).collect();
        let site: Site = serde_json::from_value(serde_json::json!({ "id": "s", "name": "s", "domain": domain, "source": "local", "local_dir": repo, "created_at": 0, "updated_at": 0 })).unwrap();
        let jobs = crate::site_jobs::Jobs::default();
        let job = jobs.start(None, "s", "ops:test", "测试", &[]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let r = run(tmp.path(), &site, Path::new(&repo), &out, &pages, &[], &job).await;
        println!("RESULT {r:#?}");
    }
}
