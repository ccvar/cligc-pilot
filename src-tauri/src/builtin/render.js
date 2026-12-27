#!/usr/bin/env node
// render.js — Cligc Pilot 站点迁移用：用浏览器打开一批网页，等脚本跑完后把渲染出来的 HTML 存下来（JS 渲染的站直接抓 HTML 是空的）。
// 用法: node render.js --list <urls.json> --out <目录> [--wait 2500] [--timeout 30000]
// urls.json 是网址数组；第 i 个存成 <目录>/<i>.html。每完成一个打印一行 JSON {i, ok, final_url, error}。
// 加 --layout 1：不存 HTML，改成按桌面和手机两种宽度量排版（见 measureLayout），每个网址每种宽度打印一行
// {i, size, ok, status, issues:[{kind, sig, text, info}]}；统计代码一律不加载，检查不算进访问量。
// 只用 Pilot 自己的浏览器配置（数据目录下 browser-profile/migrate），不读取日常 Chrome 的账号、Cookie 或历史记录。
const { spawn } = require("child_process");
const fs = require("fs");
const path = require("path");

const args = process.argv.slice(2);
const opt = {};
for (let i = 0; i < args.length; i += 2) opt[String(args[i]).replace(/^--/, "")] = args[i + 1];
if (!opt.list || !opt.out) {
  process.stdout.write(JSON.stringify({ ok: false, error: "用法: node render.js --list <urls.json> --out <目录>" }) + "\n");
  process.exit(1);
}
const urls = JSON.parse(fs.readFileSync(opt.list, "utf8"));
const outDir = path.resolve(opt.out);
fs.mkdirSync(outDir, { recursive: true });
const wait = parseInt(opt.wait || "2500", 10) || 2500;
const timeout = parseInt(opt.timeout || "30000", 10) || 30000;
const layout = opt.layout === "1";
// 量排版时几个站点可能同时在跑，同一份浏览器配置不能给两个浏览器用：各用各的临时配置
const profile = layout ? path.join(outDir, "profile") : path.resolve(path.join(__dirname, "..", "browser-profile", "migrate"));
fs.mkdirSync(profile, { recursive: true });

function emit(v) { process.stdout.write(JSON.stringify(v) + "\n"); }
function sleep(ms) { return new Promise(r => setTimeout(r, ms)); }

function findBrowser() {
  const c = [];
  if (process.platform === "darwin") {
    c.push(
      "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
      "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
      "/Applications/Chromium.app/Contents/MacOS/Chromium",
      "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"
    );
  } else if (process.platform === "win32") {
    for (const base of [process.env["ProgramFiles"], process.env["ProgramFiles(x86)"], process.env.LOCALAPPDATA].filter(Boolean)) {
      c.push(path.join(base, "Google", "Chrome", "Application", "chrome.exe"), path.join(base, "Microsoft", "Edge", "Application", "msedge.exe"));
    }
  } else {
    c.push("/usr/bin/google-chrome", "/usr/bin/google-chrome-stable", "/usr/bin/chromium", "/usr/bin/chromium-browser", "/usr/bin/microsoft-edge");
  }
  return c.find(p => { try { return fs.existsSync(p); } catch { return false; } }) || null;
}

const SIZES = [["desktop", 1280, 900], ["mobile", 390, 844]];
const NO_TRACKING = ["google-analytics.com", "googletagmanager.com", "analytics.google.com", "clarity.ms", "cloudflareinsights.com", "hm.baidu.com", "doubleclick.net", "plausible.io", "umami.is"].map(h => "*" + h + "*");

/// 在网页里跑：找正文被挤成窄条、文字叠在一起、内容超出屏幕。宁可漏报不误报
function measureLayout() {
  const issues = [], seen = new Set();
  const label = el => el.tagName.toLowerCase() + [...el.classList].filter(c => !/^(in|on|js|is-|active|show)/.test(c)).slice(0, 2).map(c => "." + c).join("");
  const pathOf = el => { const v = []; for (let e = el; e && e !== document.body && v.length < 4; e = e.parentElement) v.unshift(label(e)); return v.join(" > "); };
  const add = (kind, el, text, info) => {
    const sig = kind + "|" + (el ? pathOf(el) : "");
    if (seen.has(sig) || issues.length >= 12) return;
    seen.add(sig);
    issues.push({ kind, sig, text: String(text || "").replace(/\s+/g, " ").trim().slice(0, 50), info });
  };
  const vw = document.documentElement.clientWidth;
  const texts = [];
  const walk = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
  const cache = new Map();
  // 一个元素上的文字看不看得见、在不在正常排版里（浮层、固定条、滚动区里的不拿来比重叠）
  const about = el => {
    if (!el || el === document.documentElement) return { show: true, flow: true, skip: false };
    if (cache.has(el)) return cache.get(el);
    const up = about(el.parentElement), cs = getComputedStyle(el), b = el.getBoundingClientRect();
    const clipped = /hidden|clip/.test(cs.overflow + cs.overflowX + cs.overflowY) && (b.width <= 4 || b.height <= 4);
    const v = {
      show: up.show && cs.visibility !== "hidden" && +cs.opacity > 0.05 && !clipped && cs.clipPath === "none" && !el.matches("[aria-hidden=true]"),
      flow: up.flow && (cs.position === "static" || (cs.position === "relative" && cs.top === "auto" && cs.left === "auto")) && cs.transform === "none" && !/auto|scroll|hidden|clip/.test(cs.overflowX + cs.overflowY) && cs.float === "none",
      // 表格的窄列、代码、图表里的文字、竖排、按钮：窄是正常的
      skip: up.skip || /^(TABLE|PRE|CODE|SVG|BUTTON|SELECT|NAV|FIGURE|CANVAS)$/i.test(el.tagName) || cs.writingMode !== "horizontal-tb" || cs.whiteSpace === "nowrap" || cs.whiteSpace === "pre",
    };
    cache.set(el, v);
    return v;
  };
  for (let n; (n = walk.nextNode()) && texts.length < 6000;) {
    const t = n.data.trim(), el = n.parentElement;
    if (t.length < 2 || !el || /^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE)$/.test(el.tagName)) continue;
    const a = about(el);
    // 收起的 <details> 里的文字也量得到位置，但看不见
    if (!a.show || !el.checkVisibility()) continue;
    const range = document.createRange(); range.selectNodeContents(n);
    const rects = [...range.getClientRects()].filter(r => r.width > 1 && r.height > 1);
    if (!rects.length) continue;
    const fs = parseFloat(getComputedStyle(el).fontSize) || 16;
    const x0 = Math.min(...rects.map(r => r.left)), x1 = Math.max(...rects.map(r => r.right));
    const lines = new Set(rects.map(r => Math.round(r.top / 4))).size;
    texts.push({ el, t, rects, a });
    // 一段话每行只放得下几个字，而它所在的那一块其实很宽
    if (!a.skip && t.length >= 14 && lines >= 5 && x1 - x0 < fs * 6.5) {
      let box = el;
      while (box.parentElement && box !== document.body && /inline|contents/.test(getComputedStyle(box).display)) box = box.parentElement;
      const wide = [box, box.parentElement].filter(Boolean).map(e => e.getBoundingClientRect().width);
      // 并排的几张窄卡片把整行占满了：是有意的分栏，不算
      const y = (rects[0].top + rects[rects.length - 1].bottom) / 2;
      const beside = [...(box.parentElement ? box.parentElement.children : [])].filter(e => e !== box).some(e => { const b = e.getBoundingClientRect(); return b.width > 20 && b.top < y && b.bottom > y; });
      if (wide[0] > (x1 - x0) * 3 || (wide[1] > (x1 - x0) * 3 && !beside)) add("narrow", box, t, `一行只放得下 ${Math.max(1, Math.round(t.length / lines))} 个字，排成了 ${lines} 行`);
    }
  }
  // 两段正常排版里的文字压在一起
  const rows = [];
  for (const x of texts) if (x.a.flow) for (const r of x.rects) rows.push({ x, r });
  rows.sort((p, q) => p.r.top - q.r.top);
  for (let i = 0; i < rows.length; i++) {
    for (let j = i + 1; j < rows.length && rows[j].r.top < rows[i].r.bottom; j++) {
      const p = rows[i], q = rows[j];
      if (p.x.el === q.x.el || p.x.el.contains(q.x.el) || q.x.el.contains(p.x.el)) continue;
      const w = Math.min(p.r.right, q.r.right) - Math.max(p.r.left, q.r.left), h = Math.min(p.r.bottom, q.r.bottom) - Math.max(p.r.top, q.r.top);
      const small = Math.min(p.r.height, q.r.height);
      if (w > 12 && h > small * 0.6) add("overlap", q.x.el, p.x.t.slice(0, 22) + " / " + q.x.t.slice(0, 22), "两段文字叠在一起");
    }
  }
  const root = document.documentElement, over = root.scrollWidth - vw;
  const cut = [root, document.body].some(e => /hidden|clip/.test(getComputedStyle(e).overflowX));
  if (over > 12 && !cut) {
    let worst = null, far = vw + 12;
    for (const el of document.body.querySelectorAll("*")) {
      const b = el.getBoundingClientRect();
      if (b.width && b.right > far && about(el).show && el.checkVisibility()) { far = b.right; worst = el; }
    }
    if (worst) add("overflow", worst, worst.innerText || "", `比屏幕宽 ${Math.round(over)} 像素，要左右滑才看得全`);
  }
  const nav = performance.getEntriesByType("navigation")[0];
  return { status: (nav && nav.responseStatus) || 0, href: location.href, issues };
}

class Cdp {
  constructor(child) {
    this.child = child; this.nextId = 1; this.pending = new Map(); this.buffer = Buffer.alloc(0);
    child.stdio[4].on("data", chunk => this.onData(chunk));
  }
  onData(chunk) {
    this.buffer = Buffer.concat([this.buffer, chunk]);
    for (;;) {
      const end = this.buffer.indexOf(0);
      if (end < 0) break;
      const raw = this.buffer.subarray(0, end).toString("utf8");
      this.buffer = this.buffer.subarray(end + 1);
      let msg; try { msg = JSON.parse(raw); } catch { continue; }
      const p = msg.id && this.pending.get(msg.id);
      if (!p) continue;
      this.pending.delete(msg.id); clearTimeout(p.timer);
      if (msg.error) p.reject(new Error(msg.error.message || "CDP error")); else p.resolve(msg.result || {});
    }
  }
  send(method, params = {}, sessionId, waitMs = 15000) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => { this.pending.delete(id); reject(new Error(method + " timed out")); }, waitMs);
      this.pending.set(id, { resolve, reject, timer });
      const msg = { id, method, params }; if (sessionId) msg.sessionId = sessionId;
      this.child.stdio[3].write(JSON.stringify(msg) + "\0");
    });
  }
}

/// 打开网址，等加载完再等一会儿让脚本跑完
async function open(cdp, sessionId, url) {
  const nav = await cdp.send("Page.navigate", { url: url }, sessionId, timeout);
  if (nav.errorText) throw new Error(nav.errorText);
  const deadline = Date.now() + timeout;
  for (;;) {
    const r = await cdp.send("Runtime.evaluate", { expression: "document.readyState", returnByValue: true }, sessionId);
    if ((r.result && r.result.value) === "complete" || Date.now() > deadline) break;
    await sleep(300);
  }
  await sleep(wait);
}

async function main() {
  const browser = findBrowser();
  if (!browser) { emit({ ok: false, error: "没找到可用浏览器。请安装 Google Chrome、Microsoft Edge、Chromium 或 Brave。" }); process.exitCode = 1; return; }
  const child = spawn(browser, [
    "--headless=new", "--remote-debugging-pipe", "--disable-gpu", "--hide-scrollbars", "--mute-audio",
    "--no-first-run", "--no-default-browser-check", "--disable-extensions", "--use-mock-keychain", "--password-store=basic",
    "--user-data-dir=" + profile, "--window-size=1280,900", "about:blank",
  ], { stdio: ["ignore", "ignore", "ignore", "pipe", "pipe"], windowsHide: true });
  const cdp = new Cdp(child);
  try {
    await cdp.send("Browser.getVersion");
    const { targetId } = await cdp.send("Target.createTarget", { url: "about:blank" });
    const { sessionId } = await cdp.send("Target.attachToTarget", { targetId, flatten: true });
    await cdp.send("Page.enable", {}, sessionId);
    await cdp.send("Runtime.enable", {}, sessionId);
    if (layout) {
      await cdp.send("Network.enable", {}, sessionId);
      await cdp.send("Network.setBlockedURLs", { urls: NO_TRACKING }, sessionId);
    }
    for (let i = 0; i < urls.length; i++) {
      if (layout) {
        for (const [size, width, height] of SIZES) {
          try {
            await cdp.send("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile: size === "mobile" }, sessionId);
            await open(cdp, sessionId, urls[i]);
            const r = await cdp.send("Runtime.evaluate", { expression: "(" + measureLayout + ")()", returnByValue: true }, sessionId, 20000);
            if (r.exceptionDetails) throw new Error((r.exceptionDetails.exception || {}).description || "evaluate failed");
            emit({ i, size, ok: true, ...r.result.value });
          } catch (e) {
            emit({ i, size, ok: false, error: String(e && e.message || e) });
          }
        }
        continue;
      }
      try {
        await open(cdp, sessionId, urls[i]);
        const r = await cdp.send("Runtime.evaluate", { expression: "({html:'<!doctype html>'+document.documentElement.outerHTML,href:location.href})", returnByValue: true }, sessionId, 20000);
        const v = (r.result && r.result.value) || {};
        fs.writeFileSync(path.join(outDir, i + ".html"), v.html || "");
        emit({ i, ok: true, final_url: v.href || urls[i] });
      } catch (e) {
        emit({ i, ok: false, error: String(e && e.message || e) });
      }
    }
  } finally {
    try { await cdp.send("Browser.close", {}, undefined, 1000); } catch { /* ignore */ }
    try { child.kill("SIGTERM"); } catch { /* ignore */ }
  }
}
main().catch(e => { emit({ ok: false, error: String(e && e.stack || e) }); process.exitCode = 1; });
