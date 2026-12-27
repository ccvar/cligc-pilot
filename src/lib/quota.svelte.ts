export type QuotaWindow = { group: string; label: string; used: number; reset: number | null; reset_text: string };
export type QuotaSnapshot = { account?:string; brain: string; updated: number; windows: QuotaWindow[]; note: string };
export const quotas = $state<{ data: QuotaSnapshot[]; now: number }>({data: [], now: 0});

// 旧数据照常显示，读到新的再换（Pilot 在后台放一阵再切回来，不先空几秒）；已经过了重置时间的窗口不算
export function groupWindows(group: string) {
  return quotas.data
    .flatMap(s => s.windows).filter(w => w.group === group && (!w.reset || w.reset > quotas.now));
}

export function limitingWindow(group: string, model = '') {
  return groupWindows(group).filter(w => !/^(Sonnet|Opus)/.test(w.label) || model.includes(w.label.split(' ')[0].toLowerCase()))
    .sort((a, b) => b.used - a.used)[0];
}

export function modelQuota(value: string) {
  const [brain, model = ''] = value.split('::');
  const group = brain === 'antigravity' && model.startsWith('gemini-') ? 'gemini' : brain;
  if (!['claude','codex','gemini'].includes(group)) return '';
  const window = limitingWindow(group, model);
  return window ? `剩余 ${percent(100 - window.used)}` : '';
}

/** 换上新读到的数据。某一家这次没读到（超时），同一个账号半小时内的旧数字先留着 */
export function mergeQuotas(old: QuotaSnapshot[], fresh: QuotaSnapshot[], now: number): QuotaSnapshot[] {
  return fresh.map(s => {
    const prev = s.windows.length ? undefined : old.find(o => o.brain === s.brain);
    return prev?.windows.length && prev.account === s.account && now - prev.updated < 1800 ? prev : s;
  });
}

export function percent(n: number) {
  return n > 0 && n < 0.5 ? '<1%' : n < 100 && n >= 99.5 ? '>99%' : Math.round(n) + '%';
}
export function quotaColor(used: number) {
  return used >= 90 ? 'var(--err)' : used >= 70 ? '#c77d15' : 'var(--accent)';
}
