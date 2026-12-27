// 脱敏显示：把一段文字里的域名、站点名、仓库名换成「b***r.com」这样，截图分享时认不出是哪个站。
// 只负责换文字；什么时候换、换界面上的哪些地方在 state/privacy.svelte.ts。邮箱、IP 先过 mask()，由调用方传进来。
export type MaskSite = { name: string; domain: string; repo: string; local_dir: string };

// 只认常见后缀：不然 index.astro、package.json 这类文件名也会被当成域名
const TLD = 'com|net|org|io|ai|co|cn|app|dev|xyz|me|cc|top|info|vip|online|store|shop|tech|pro|biz|club|cloud|blog|news|fun|live|wiki|link|gg|tv|to|so|us|uk|hk|tw|jp|kr|sg|de|fr|ru|in|eu';
// 大家都在用的服务，不是你的站点，照常显示
const PUBLIC = ['google.com', 'googleapis.com', 'gmail.com', 'bing.com', 'github.com', 'githubusercontent.com', 'cloudflare.com', 'chatgpt.com', 'openai.com', 'anthropic.com', 'claude.ai', 'claude.com', 'perplexity.ai', 'deepseek.com', 'doubao.com', 'qianwen.com', 'meta.ai', 'you.com', 'poe.com', 'wordpress.com', 'blogger.com', 'telegram.org', 't.me', 'npmjs.com', 'nodejs.org', 'apple.com', 'icloud.com', 'microsoft.com', 'outlook.com', 'qq.com', 'baidu.com', 'sogou.com', 'yahoo.com', 'yandex.com', 'duckduckgo.com', 'web.dev', 'schema.org', 'typesafe.ai', 'serper.dev', 'indexnow.org'];
// 后缀有两段的：前面那段才是要遮的
const DOUBLE = /\.(pages\.dev|workers\.dev|github\.io|blogspot\.com|wordpress\.com|vercel\.app|netlify\.app|(?:com|net|org|co)\.[a-z]{2})$/i;

const esc = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
const under = (host: string, root: string) => host === root || host.endsWith(`.${root}`);
/** 只遮中间：留第一个和最后一个字，两个字以内的只留第一个 */
const middle = (s: string) => { const c = Array.from(s); return `${c[0] ?? ''}***${c.length > 2 ? c[c.length - 1] : ''}`; };

function maskHost(host: string): string {
  const www = /^www\./i.test(host) ? host.slice(0, 4) : '';
  const rest = host.slice(www.length);
  const suffix = DOUBLE.exec(rest)?.[0] ?? rest.slice(rest.lastIndexOf('.'));
  return www + middle(rest.slice(0, rest.length - suffix.length)) + suffix;
}

/** 按现有站点生成脱敏函数；不是你的站点、但看着是域名的也遮，常见服务除外。已经脱敏过的再过一遍不变。 */
export function buildMasker(list: MaskSite[], mask: (s: string) => string): (s: string) => string {
  const own = new Set<string>();
  const repos = new Set<string>();
  const words = new Set<string>();
  // 太短的词（两三个字母）容易误伤正常文字，不单独遮
  const word = (s: string) => { const w = s.trim().toLowerCase(); if (Array.from(w).length >= (/[^\x00-\x7f]/.test(w) ? 2 : 4)) words.add(w); };
  for (const s of list) {
    const d = s.domain.trim().toLowerCase();
    if (d) { own.add(d); word(d.split('.')[0]); }
    if (s.name.includes('.')) own.add(s.name.trim().toLowerCase()); else word(s.name);
    if (s.repo.includes('/')) { repos.add(s.repo.toLowerCase()); for (const p of s.repo.split('/')) word(p); }
    const dir = s.local_dir.split(/[\\/]/).filter(Boolean).pop() ?? '';
    if (dir) word(dir);
  }
  const alt = (xs: Iterable<string>) => [...xs].sort((a, b) => b.length - a.length).map(esc).join('|');
  const repoRe = repos.size ? new RegExp(`(^|[^a-z0-9])(${alt(repos)})(?![a-z0-9])`, 'gi') : null;
  const hostRe = new RegExp(`(^|[^a-z0-9*.-])((?:[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\\.)+(?:${TLD}${own.size ? `|${alt(new Set([...own].map((d) => d.slice(d.lastIndexOf('.') + 1))))}` : ''}))(?![a-z0-9-]|\\.[a-z0-9])`, 'gi');
  // Pilot 自己的名字和 cligc.com 同名，不遮
  const wordRe = words.size ? new RegExp(`(^|[^a-z0-9*])(${alt(words)})(?![a-z0-9]| Pilot)`, 'gi') : null;
  return (s) => {
    if (!s || s.length < 2) return s;
    let out = mask(s);
    if (repoRe) out = out.replace(repoRe, (_, pre: string, repo: string) => pre + repo.split('/').map((x) => (x.includes('.') ? maskHost(x) : middle(x))).join('/'));
    if (out.includes('.')) out = out.replace(hostRe, (all, pre: string, host: string) => {
      const h = host.toLowerCase();
      const mine = [...own].some((d) => under(h, d));
      return !mine && !DOUBLE.test(h) && PUBLIC.some((d) => under(h, d)) ? all : pre + maskHost(host);
    });
    if (wordRe) out = out.replace(wordRe, (_, pre: string, w: string) => pre + middle(w));
    return out;
  };
}
