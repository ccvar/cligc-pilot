import { untrack } from 'svelte';
import { buildMasker } from '$lib/domainMask';
import { mask } from '$lib/mask';
import { sites } from './sites.svelte.js';

// 脱敏显示：开着时，界面上每段文字在画出来之前过一遍 buildMasker，关掉换回原文。
// 站点名、域名散在几十个组件里，逐个改一定会漏；统一换界面文字，新加的界面也自动生效。
// 只换显示：数据、点击、搜索、交给 AI 的内容都是原文。
const KEY = 'cligc.pilot.privacy';
export const privacy = $state({ on: read() });
function read(): boolean {
  try { return localStorage.getItem(KEY) === '1'; } catch { return false; }
}
export function setPrivacy(on: boolean) {
  privacy.on = on;
  try { localStorage.setItem(KEY, on ? '1' : '0'); } catch { /* 存不了就只在这次有效 */ }
}

// 原文不动的地方：对话、代码、终端、正在编辑的内容；确认框要看清操作的是哪个站
const SKIP = '[data-no-mask], pre, .cm-editor, .term, [contenteditable="true"], textarea, script, style';
const HIDE = 'pv-hide';

let masker: (s: string) => string = (s) => s;
const kept = new WeakMap<Text, { orig: string; shown: string }>();

function maskText(n: Text) {
  const now = n.data;
  const k = kept.get(n);
  // 界面更新会直接写新的原文进来：和我们换上去的不一样，就是新内容
  const orig = k && k.shown === now ? k.orig : now;
  const shown = masker(orig);
  if (shown === orig) kept.delete(n); else kept.set(n, { orig, shown });
  if (shown !== now) n.data = shown;
}
function walk(root: Node, f: (n: Text) => void) {
  if (root.nodeType === Node.TEXT_NODE) { if (!root.parentElement?.closest(SKIP)) f(root as Text); return; }
  if (!(root instanceof Element) || root.closest(SKIP)) return;
  const w = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT, (n) =>
    n instanceof Element ? (n.matches(SKIP) ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_SKIP) : NodeFilter.FILTER_ACCEPT);
  while (w.nextNode()) f(w.currentNode as Text);
}
// 输入框里的内容不能换（一保存就真改了）：有要遮的就显示成圆点
function maskInputs() {
  for (const el of document.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>('input, textarea')) {
    const hide = privacy.on && !el.closest('[data-no-mask], .cm-editor, .term, .composer') && !!el.value && masker(el.value) !== el.value;
    if (el.classList.contains(HIDE) !== hide) el.classList.toggle(HIDE, hide);
  }
}

export function initPrivacy() {
  $effect(() => {
    if (!privacy.on) return;
    masker = buildMasker(sites.list.map((s) => ({ name: s.name, domain: s.domain, repo: s.repo, local_dir: s.local_dir })), mask);
    return untrack(() => {
      walk(document.body, maskText);
      maskInputs();
      // 在下一次绘制之前回调，不会闪一下原文
      const ob = new MutationObserver((list) => {
        for (const m of list) {
          if (m.type === 'characterData') walk(m.target, maskText);
          else for (const n of m.addedNodes) if (n.isConnected) walk(n, maskText);
        }
        maskInputs();
      });
      ob.observe(document.body, { subtree: true, childList: true, characterData: true });
      document.addEventListener('input', maskInputs, true);
      return () => {
        ob.disconnect();
        document.removeEventListener('input', maskInputs, true);
        walk(document.body, (n) => { const k = kept.get(n); if (k && k.shown === n.data) n.data = k.orig; kept.delete(n); });
        for (const el of document.querySelectorAll(`.${HIDE}`)) el.classList.remove(HIDE);
      };
    });
  });
}
