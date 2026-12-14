<script lang="ts">
  import { onMount } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import BrainIcon from './BrainIcon.svelte';
  import Icon from './components/site/Icon.svelte';
  import { quotas, groupWindows, limitingWindow, percent, quotaColor, type QuotaSnapshot } from './quota.svelte.js';

  const providers = [
    { id: 'claude', group: 'claude', label: 'Claude' },
    { id: 'codex', group: 'codex', label: 'Codex' },
    { id: 'antigravity', group: 'gemini', label: 'Gemini' },
    { id: 'grok', group: 'grok', label: 'Grok' },
  ];
  // current：当前选中的模型（brain::model，新建对话默认用它）；onopen：打开明细时通知外面（页脚收起连接切换菜单）。
  // 这里不直接引启动器、连接状态，组件能单独挂起来测
  let { current = '', onopen = () => {} }: { current?: string; onopen?: () => void } = $props();
  let open = $state(false);
  let busy = $state(false);
  let error = $state(false);
  let root: HTMLDivElement;
  let trigger: HTMLButtonElement;
  const updated = $derived(quotas.data[0]?.updated);
  const GROUP_LABEL: Record<string, string> = { claude: 'Claude', codex: 'Codex', gemini: 'Gemini', third: '第三方模型' };
  // 圆环跟着当前模型：只有它自己用完才整圈变红。别家用完不影响眼下干活，换成右上角一个小圆点提醒
  const mine = $derived.by(() => {
    const [brain, model = ''] = current.split('::');
    const group = brain === 'antigravity' ? (model.startsWith('gemini-') ? 'gemini' : 'third') : brain;
    return GROUP_LABEL[group] ? { group, window: limitingWindow(group, model) } : null;
  });
  const others = $derived(Object.keys(GROUP_LABEL).filter(g => g !== mine?.group)
    .map(g => ({ group: g, window: limitingWindow(g) })).filter(o => o.window && o.window.used >= 70)
    .sort((a, b) => b.window!.used - a.window!.used));
  const dot = $derived(others[0] ? quotaColor(others[0].window!.used) : '');
  const tip = $derived([
    mine?.window ? `${GROUP_LABEL[mine.group]}（当前模型）· ${mine.window.label}已用 ${percent(mine.window.used)}` : mine ? `${GROUP_LABEL[mine.group]}（当前模型）· 暂无额度数据` : '当前模型没有订阅额度数据',
    ...others.map(o => `${GROUP_LABEL[o.group]} ${o.window!.label}${o.window!.used >= 99.5 ? '已用完' : '已用 ' + percent(o.window!.used)}${o.window!.reset ? '，' + until(o.window!.reset).replace('后', '后恢复') : ''}`),
  ].join('\n'));
  const now = () => Math.floor(Date.now() / 1000);
  // 多久后重置：35 分钟后 / 3 小时后 / 6 天后（具体时刻放在悬停提示里）
  const until = (t: number) => { const m = Math.max(0, Math.round((t - quotas.now) / 60)); return m < 60 ? `${m} 分钟后` : m < 1440 ? `${Math.round(m / 60)} 小时后` : `${Math.round(m / 1440)} 天后`; };
  const stamp = (t: number) => new Date(t * 1000).toLocaleString('zh-CN', {month:'numeric',day:'numeric',hour:'2-digit',minute:'2-digit',hour12:false});

  async function refresh(force = false) {
    if (busy) return;
    busy = true;
    try {
      quotas.data = await invoke<QuotaSnapshot[]>('subscription_usage', {force});
      error = false;
    } catch { error = true; quotas.data = []; }
    finally { quotas.now = now(); busy = false; }
  }

  onMount(() => {
    function poll() {
      quotas.now = now();
      if (!document.hidden && (!quotas.data.length || quotas.now - quotas.data[0].updated >= 300)) void refresh();
    }
    poll();
    const timer = setInterval(poll, 30000);
    document.addEventListener('visibilitychange', poll);
    return () => { clearInterval(timer); document.removeEventListener('visibilitychange', poll); };
  });
</script>

<svelte:window onpointerdown={e => { if (open && !root.contains(e.target as Node)) open = false; }}
  onkeydowncapture={e => { if (open && e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); open = false; trigger.focus(); } }} />

<div class="quota" bind:this={root} data-no-drag>
  <button type="button" class="summary" bind:this={trigger} aria-label={'AI 订阅用量：' + tip} data-tip={tip} aria-expanded={open}
    onclick={() => { open = !open; if (open) { onopen(); void refresh(); } }}>
    <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
      <circle cx="8" cy="8" r="6" stroke="var(--border2)" />
      {#if mine?.window}<circle cx="8" cy="8" r="6" pathLength="100" stroke={quotaColor(mine.window.used)} stroke-dasharray={Math.min(mine.window.used, 100)+' 100'} transform="rotate(-90 8 8)" />{/if}
    </svg>
    {#if dot}<span class="dot" style:background={dot}></span>{/if}
  </button>
  {#if open}
    <section class="detail" aria-label="订阅额度详情">
      <header><strong>订阅用量</strong><button type="button" class="refresh" class:spin={busy} aria-label="刷新" data-tip={busy ? '更新中…' : '刷新'} disabled={busy} onclick={() => refresh(true)}><Icon name="refresh" size={13} /></button></header>
      {#if error}<p class="muted">读取失败，请稍后刷新</p>{/if}
      {#each providers as p}
        {@const snapshot = quotas.data.find(s => s.brain === p.id)}
        {@const windows = groupWindows(p.group)}
        {#if p.id === 'grok' || !windows.length}
          <div class="name"><BrainIcon brain={p.id} size={13} />{p.label}<span class="muted">{p.id === 'grok' ? '暂无额度接口' : busy ? '查询中…' : snapshot?.note || '暂无数据'}</span></div>
        {:else}
          <div class="name"><BrainIcon brain={p.id} size={13} />{p.label}</div>
          {@render bars(p.group)}
        {/if}
        {#if p.id === 'antigravity' && groupWindows('third').length}
          <div class="name sub">第三方模型（Antigravity）</div>
          {@render bars('third')}
        {/if}
      {/each}
      {#if updated}<p class="muted foot">更新于 {stamp(updated)}</p>{/if}
    </section>
  {/if}
</div>

{#snippet bars(group: string)}
  {#each groupWindows(group).sort((a,b) => Number(b.label === '5 小时') - Number(a.label === '5 小时')) as w}
    <div class="line" data-tip={w.reset ? stamp(w.reset) + ' 重置' : w.reset_text ? w.reset_text + ' 重置' : undefined}>
      <span class="lbl">{w.label.replace(/^(Sonnet|Opus) 每周$/, '$1')}</span>
      <span class="track"><i style:width={Math.min(w.used, 100)+'%'} style:background={quotaColor(w.used)}></i></span>
      <b>{percent(w.used)}</b>
      <span class="muted when">{w.reset ? until(w.reset) : ''}</span>
    </div>
  {/each}
{/snippet}

<style>
  /* 不设 position：明细面板按页脚（.foot-wrap）定位，左边和连接切换菜单对齐，固定 300px 宽，侧栏窄时伸到右边内容区上面 */
  .quota { flex: none; display: flex; align-items: center; padding-right: 8px; color: var(--text); font-size: 12px; }
  button { background: none; color: inherit; font: inherit; border: 0; cursor: pointer; }
  .summary { position: relative; display: flex; align-items: center; justify-content: center; width: 26px; height: 26px; border-radius: 6px; }
  .dot { position: absolute; top: 5.5px; right: 5.5px; width: 3px; height: 3px; border-radius: 50%; box-shadow: 0 0 0 1px var(--rail); }
  .summary:hover, .summary[aria-expanded=true] { background: var(--accent-soft); }
  svg { fill: none; stroke-width: 2; }
  .detail { position: absolute; z-index: 100; bottom: calc(100% + 4px); left: 8px; width: 300px; max-height: calc(100vh - 135px); overflow: auto; background: var(--bg); padding: 10px 12px 8px; border: 1px solid var(--border); border-radius: 12px; box-shadow: 0 8px 28px #29251b1c; box-sizing: border-box; }
  header { display: flex; justify-content: space-between; align-items: center; margin-bottom: 2px; }
  strong { font-size: 13px; font-weight: 600; }
  .refresh { display: flex; align-items: center; justify-content: center; width: 24px; height: 24px; color: var(--dim); border-radius: 6px; }
  .refresh:hover { background: var(--accent-soft); color: var(--text); }
  .refresh.spin :global(svg) { animation: spin .8s linear infinite; }
  @keyframes spin { to { transform: rotate(360deg); } }
  .name { display: flex; gap: 6px; align-items: center; font-weight: 600; font-size: 12px; margin: 10px 0 3px; white-space: nowrap; }
  .name .muted { font-weight: 400; margin-left: auto; }
  .name.sub { font-weight: 400; color: var(--dim); font-size: 11px; margin-top: 6px; }
  .muted { color: var(--dim); font-size: 11px; margin: 0; }
  .line { display: grid; grid-template-columns: 38px minmax(0, 1fr) 32px 54px; gap: 6px; align-items: center; height: 20px; }
  .lbl { color: var(--dim); font-size: 11.5px; white-space: nowrap; }
  b { text-align: right; font-weight: 500; font-variant-numeric: tabular-nums; font-size: 11.5px; }
  .when { text-align: right; white-space: nowrap; font-variant-numeric: tabular-nums; }
  .track { background: var(--border); border-radius: 3px; height: 4px; overflow: hidden; }
  i { display: block; height: 100%; border-radius: inherit; }
  .foot { margin-top: 10px; padding-top: 6px; border-top: 1px solid var(--border); }
</style>
