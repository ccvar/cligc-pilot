<script lang="ts">
  // 全部站点页顶部的汇总：跟着时间段、筛选和勾选的站点走。只看本地缓存，不额外请求。
  import { invoke } from '@tauri-apps/api/core';
  import GscMark from '$lib/components/icons/GscMark.svelte';
  import BingMark from '$lib/components/icons/BingMark.svelte';
  import GaMark from '$lib/components/icons/GaMark.svelte';
  import type { FleetTotals, SiteRow, TotalMetric } from '$lib/types';
  import { fleet, summaryFold, setSummaryFold, change } from '$lib/state/fleet.svelte.js';
  import { aiByName } from '$lib/aiNames';
  import { num } from './fmt';

  let { rows }: { rows: SiteRow[] } = $props();
  let t = $state<FleetTotals | null>(null);
  // 站点范围、时间段变了，或哪个站刚拉完数据，才重新算
  const key = $derived(JSON.stringify([fleet.days, rows.map((r) => `${r.id}:${r.summary.fetched_at}`).sort()]));
  let seq = 0;
  $effect(() => {
    void key;
    const mine = ++seq;
    const [ids, days] = [rows.map((r) => r.id), fleet.days];
    invoke<FleetTotals>('sites_totals', { ids, days }).then((v) => { if (mine === seq) t = v; }).catch(() => { if (mine === seq) t = null; });
  });

  const DAY = 86400000;
  const md = (ms: number) => { const d = new Date(ms); return `${d.getUTCMonth() + 1}月${d.getUTCDate()}日`; };
  const pct = (v: number) => (v < 0.1 ? (v * 100).toFixed(1) : String(Math.round(v * 100)));
  // 可比的部分不到一半时，涨跌代表不了整体，不显示
  const growth = (m: TotalMetric) => { const d = m.base * 2 >= m.now ? change(m.base, m.prev) : null; return typeof d === 'number' && Math.abs(d) >= 0.005 ? d : null; };
  const gtext = (d: number) => `${d > 0 ? '↑' : '↓'}${Math.abs(d) >= 1 ? Math.round(Math.abs(d) * 100) : Math.abs(d * 100).toFixed(1)}%`;

  const aiBy = $derived(aiByName(t?.ai_sources ?? []));

  const aiList = $derived(aiBy.slice(0, 8).map(([n, v]) => `${n} ${num(v)}`).join(' · ') + (aiBy.length > 8 ? ' 等' : ''));
  // 自然搜索按引擎。升级后没同步过的站点拆不出来：拆出来的不到九成就先不显示，免得把少数站当成全部
  const engines = $derived.by(() => {
    const list = t?.engines ?? [], sum = list.reduce((a, [, v]) => a + v, 0);
    return sum > 0 && sum >= (t?.channels.find((c) => c.key === 'search')?.sessions ?? 0) * 0.9 ? { list, sum } : null;
  });
  const engineLines = $derived(engines ? engines.list.slice(0, 10).map(([k, v]) => `${k} ${num(v)}（${pct(v / engines.sum)}%）`).join('\n') + (engines.list.length > 10 ? `\n另有 ${engines.list.length - 10} 家` : '') : '');
  // 卡片上的圆环：前五家 + 其他
  const engineBars = $derived.by(() => {
    if (!engines) return [];
    const top = engines.list.slice(0, 5), rest = engines.sum - top.reduce((a, [, v]) => a + v, 0);
    return [...top.map(([l, v]) => ({ l, v, rest: false })), ...(rest > 0 ? [engines.list.length === 6 ? { l: engines.list[5][0], v: rest, rest: false } : { l: '其他', v: rest, rest: true }] : [])];
  });
  // 都是搜索，用同一种蓝由深到浅；其他用灰
  const ENG = ['#174a8c', '#2f7fd6', '#6aa9ea', '#a3cbf4', '#cde2f9', '#c9c5bb'];
  // 圆环每段：从哪开始、多长（周长按 100 算），段与段之间留一点缝
  const ring = $derived.by(() => {
    let at = 0;
    return engineBars.map((b, i) => { const len = engines ? (b.v / engines.sum) * 100 : 0, seg = { ...b, at, len: Math.max(0.6, len - (engineBars.length > 1 ? 1.1 : 0)), c: ENG[b.rest ? 5 : i] }; at += len; return seg; });
  });
  const rate = (c: number, i: number) => (i > 0 ? `（点击率 ${((c / i) * 100).toFixed(1)}%）` : '');
  const cells = $derived(t ? [
    { k: 'users', l: '用户', m: t.users, end: t.ga_end, src: 'ga', color: '#7a6bd8',
      sub: `有互动的会话 ${num(t.engaged)}`,
      tip: `各站 GA4 用户按天加总，同一个人看了两个站会算两次。\n有互动的会话：停留超过 10 秒、看了两页以上或触发关键事件，更接近真人访问（共 ${num(t.sessions)} 次会话）` },
    { k: 'clicks', l: '搜索点击', m: t.clicks, end: t.search_end, src: 'search', color: '#1a9a72',
      sub: `Google + Bing 后台${t.impressions.now ? ` · 点击率 ${((t.clicks.now / t.impressions.now) * 100).toFixed(1)}%` : ''}`, tip: `Google ${num(t.google_clicks)}${rate(t.google_clicks, t.google_impressions)}\nBing ${num(t.clicks.now - t.google_clicks)}${rate(t.clicks.now - t.google_clicks, t.impressions.now - t.google_impressions)}` },
    { k: 'impr', l: '搜索曝光', m: t.impressions, end: t.search_end, src: 'search', color: '#2f7fd6',
      sub: '', tip: `Google ${num(t.google_impressions)}\nBing ${num(t.impressions.now - t.google_impressions)}` },
    { k: 'eng', l: '搜索引擎访问', m: t.engine_visits ?? { now: 0, base: 0, prev: 0, trend: [] }, end: t.ga_end, src: 'ga', color: '#2f7fd6',
      sub: 'GA4 会话', tip: `从搜索引擎点进来的会话，GA4 记的，和 Google、Bing 后台的点击口径不同${engineLines ? `\n${engineLines}` : ''}` },
    { k: 'ai', l: 'AI 带来的访问', m: t.ai, end: t.ga_end, src: 'ga', color: '#d1548a',
      sub: aiBy.length ? `主要来自 ${aiBy[0][0]}` : '还没有',
      tip: `从 ChatGPT、Perplexity 等点进来的会话，不是 AI 回答里引用的次数${aiBy.length ? `\n${aiList}` : ''}` },
  ] : []);
  const cellTip = (c: (typeof cells)[number]) => `${c.tip}\n截至 ${c.end ? md(Date.parse(c.end)) : '—'}（各站数据到齐的那天）${growth(c.m) === null ? (c.m.now ? '\n前一段数据不够，先不显示涨跌' : '') : `\n涨跌和再往前 ${t!.days} 天比，只算两段都有数据的站点`}`;

  const CH: Record<string, { l: string; c: string }> = {
    direct: { l: '直接访问', c: '#a99fe6' }, search: { l: '自然搜索', c: '#2f7fd6' }, ai: { l: 'AI', c: '#d1548a' }, referral: { l: '其它网站', c: '#1a9a72' }, other: { l: '其它', c: '#e0a030' },
  };
  const chTotal = $derived((t?.channels ?? []).reduce((n, c) => n + c.sessions, 0));
  // 半数以上站点有数才显示，不拿少数站代表全部
  const chOk = $derived(!!t && chTotal > 0 && t.channel_sites * 2 >= t.ga_sites);
  const chTip = (c: { key: string; sessions: number; engaged: number }) => {
    const e = c.sessions ? c.engaged / c.sessions : 0;
    return `${CH[c.key].l}：${num(c.sessions)} 次会话，${pct(e)}% 有互动${c.key === 'direct' && c.sessions >= 100 && e < 0.2 ? '\n互动这么少，可能混有机器人或采集程序' : ''}${c.key === 'ai' && aiBy.length ? `\n${aiList}` : ''}${c.key === 'search' ? `\n${engineLines || '按搜索引擎拆分，下次同步数据后显示'}` : ''}`;
  };

  const H = 28;
  const pts = (v: number[]) => { const top = Math.max(1, ...v); return v.map((x, i) => `${((i / Math.max(1, v.length - 1)) * 100).toFixed(2)},${(H - 1.5 - (x / top) * (H - 4)).toFixed(2)}`); };
  let hover = $state<{ k: string; i: number } | null>(null);
  function move(e: PointerEvent, k: string, n: number) {
    const r = (e.currentTarget as HTMLElement).getBoundingClientRect();
    hover = { k, i: Math.max(0, Math.min(n - 1, Math.round(((e.clientX - r.left) / r.width) * (n - 1)))) };
  }
  const any = $derived(!!t && (t.users.now > 0 || t.impressions.now > 0));
</script>

{#snippet marks(src: string)}{#if src === 'ga'}<GaMark size={11} />{:else}<GscMark size={11} /><BingMark size={11} />{/if}{/snippet}
{#snippet delta(m: TotalMetric)}{@const d = growth(m)}{#if d !== null}<span class="fs-d" class:up={d > 0} class:down={d < 0}>{gtext(d)}</span>{/if}{/snippet}

<!-- 走势线。同一张卡片里的两条用同一个 hover 键：移到哪条上，两条都标出同一天 -->
{#snippet spark(c: (typeof cells)[number], key: string)}
  {@const p = pts(c.m.trend)}
  {@const h = hover?.k === key && hover.i < p.length ? hover.i : -1}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="fs-p" onpointermove={(e) => move(e, key, p.length)} onpointerleave={() => (hover = null)}>
    <svg viewBox="0 0 100 {H}" preserveAspectRatio="none" aria-hidden="true">
      <polygon points="0,{H} {p.join(' ')} 100,{H}" fill={c.color} fill-opacity=".08" />
      <polyline points={p.join(' ')} fill="none" stroke={c.color} stroke-width="1.6" stroke-linejoin="round" stroke-linecap="round" vector-effect="non-scaling-stroke" />
    </svg>
    {#if h >= 0}{@const [x, y] = p[h].split(',')}<i class="fs-dot" style="left:{x}%;top:{y}px;background:{c.color}"></i>{/if}
  </div>
{/snippet}

{#if t && any}
  <section class="card fs" class:fold={summaryFold.on} aria-label="{rows.length} 个站点近 {t.days} 天汇总">
    {#if summaryFold.on}
      <div class="fs-line">
        <span class="fs-days">近 {t.days} 天</span>
        {#each cells.filter((c) => c.k !== 'eng' || engines) as c (c.k)}<span data-tip={cellTip(c)}>{c.l} <b>{num(c.m.now)}</b>{@render delta(c.m)}</span>{/each}
      </div>
    {:else}
      <div class="fs-grid">
        {#each cells as c (c.k)}
          {@const p = pts(c.m.trend)}
          {@const h = hover?.k === c.k && hover.i < p.length ? hover.i : -1}
          {#if c.k === 'impr'}<!-- 和点击在同一张卡片里 -->
          {:else if c.k === 'eng'}
          <div class="fs-c">
            {#if engines}
              <div class="fs-e">
                <div class="fs-el">
                  <div class="fs-h"><span data-tip={cellTip(c)}>{c.l}</span>{@render delta(c.m)}</div>
                  <div class="fs-eb">
                    <div><b class="fs-n"><span data-tip={cellTip(c)}>{num(engines.sum)}</span></b><div class="fs-s" data-tip={h >= 0 ? null : cellTip(c)}>{@render marks(c.src)}<span>{#if h >= 0}{md(Date.parse(c.end) - (p.length - 1 - h) * DAY)} <b>{num(c.m.trend[h])}</b>{:else}{c.sub}{/if}</span></div></div>
                    <svg class="fs-ring" viewBox="0 0 42 42" role="img" aria-label={engineLines} data-tip={engineLines}>{#each ring as b (b.l)}<circle cx="21" cy="21" r="15.915" fill="none" stroke={b.c} stroke-width="8" stroke-dasharray="{b.len} {100 - b.len}" stroke-dashoffset={25 - b.at} />{/each}</svg>
                  </div>
                  {#if p.length > 1}{@render spark(c, 'eng')}{/if}
                </div>
                <div class="fs-el2" data-tip={engineLines}>{#each ring as b (b.l)}<i style="background:{b.c}"></i><span>{b.l}</span><b>{pct(b.v / engines.sum)}%</b>{/each}</div>
              </div>
            {:else}<div class="fs-h"><span>{c.l}</span></div><p class="fs-none fs-wait">{t.channels.some((x) => x.key === 'search') ? `近 ${t.days} 天的，下次同步数据后显示` : '还没有从搜索引擎来的访问'}</p>{/if}
          </div>
          {:else}
          <div class="fs-c">
            {#if c.k === 'clicks'}
              {@const im = cells.find((x) => x.k === 'impr')!}
              <div class="fs-two">{#each [c, im] as x (x.k)}<div><div class="fs-h"><span data-tip={cellTip(x)}>{x.l}</span>{@render delta(x.m)}</div><b class="fs-n"><span data-tip={cellTip(x)}>{num(x.m.now)}</span></b></div>{/each}</div>
            {:else}
            <div class="fs-h"><span data-tip={cellTip(c)}>{c.l}</span>{@render delta(c.m)}</div>
            <b class="fs-n"><span data-tip={cellTip(c)}>{num(c.m.now)}</span></b>
            {/if}
            <div class="fs-s" data-tip={h >= 0 ? null : cellTip(c)}>{@render marks(c.src)}<span>{#if h >= 0}{md(Date.parse(c.end) - (p.length - 1 - h) * DAY)} {#if c.k === 'clicks'}{@const iv = t.impressions.trend[h] ?? 0}点击 <b>{num(c.m.trend[h])}</b> · 曝光 <b>{num(iv)}</b>{iv ? ` · ${((c.m.trend[h] / iv) * 100).toFixed(1)}%` : ''}{:else}<b>{num(c.m.trend[h])}</b>{/if}{:else}{c.sub}{/if}</span></div>
            {#if c.k === 'clicks'}
              {@const im = cells.find((x) => x.k === 'impr')!}
              <div class="fs-two">{@render spark(c, 'clicks')}{@render spark(im, 'clicks')}</div>
            {:else}{@render spark(c, c.k)}{/if}
          </div>
          {/if}
        {/each}
      </div>
      <div class="fs-ch">
        <span class="fs-cl" data-tip={chOk && t.channel_sites < t.ga_sites ? `按 ${t.channel_sites} 个站点算，其余站点等下次同步` : '按 GA4 的会话来源分'}>流量渠道</span>
        {#if chOk}
          <div class="fs-bar">{#each t.channels as c (c.key)}<i style="flex:{c.sessions};background:{CH[c.key].c}" data-tip={chTip(c)}></i>{/each}</div>
          <div class="fs-lg">{#each t.channels as c (c.key)}<span data-tip={chTip(c)}><i style="background:{CH[c.key].c}"></i>{CH[c.key].l} <b>{pct(c.sessions / chTotal)}%</b></span>{/each}</div>
        {:else}
          <span class="fs-none">{t.days === 28 || !t.ga_sites ? '还没有渠道数据' : `近 ${t.days} 天的渠道，下次同步数据后显示`}</span>
        {/if}
      </div>
    {/if}
    <button class="fs-x" onclick={() => setSummaryFold(!summaryFold.on)} aria-expanded={!summaryFold.on} aria-label={summaryFold.on ? '展开汇总' : '收起汇总'} data-tip={summaryFold.on ? '展开汇总' : '收起汇总'}>
      <svg class:open={!summaryFold.on} width="12" height="12" viewBox="0 0 12 12" fill="none" aria-hidden="true"><path d="M3 4.5 6 7.5 9 4.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" /></svg>
    </button>
  </section>
{/if}

<style>
  .card.fs { padding: 0; position: relative; flex: none; }
  .fs-grid { display: grid; grid-template-columns: minmax(0, .85fr) minmax(0, 1.3fr) minmax(0, 1.2fr) minmax(0, .95fr); }
  .fs-c { padding: 12px 16px 8px; min-width: 0; border-left: 1px solid var(--border); }
  .fs-c:first-child { border-left: none; }
  .fs-h { display: flex; justify-content: space-between; align-items: baseline; gap: 6px; font-size: 12px; color: var(--dim); white-space: nowrap; }
  .fs-c:last-child .fs-h { padding-right: 20px; } /* 给右上角的收起按钮让位 */
  .fs-d { font-size: 11px; font-weight: 600; font-variant-numeric: tabular-nums; color: var(--dim); }
  .fs-d.up { color: var(--ok); }
  .fs-d.down { color: var(--err); }
  .fs-n { display: block; font-size: 22px; font-weight: 650; line-height: 1.35; font-variant-numeric: tabular-nums; letter-spacing: -.01em; }
  .fs-s { display: flex; align-items: center; gap: 4px; font-size: 11px; color: var(--faint); white-space: nowrap; min-width: 0; }
  .fs-s span { overflow: hidden; text-overflow: ellipsis; }
  .fs-s b { color: var(--text); font-weight: 600; font-variant-numeric: tabular-nums; }
  .fs-two { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 20px; }
  .fs-e { display: flex; justify-content: space-between; gap: 18px; }
  .fs-el { flex: 1 1 auto; min-width: 0; }
  .fs-eb { display: flex; justify-content: space-between; gap: 10px; }
  /* 和左边的数字、来源两行一样高，下面的走势线才能和旁边卡片的对齐 */
  .fs-ring { flex: none; width: 44px; height: 44px; margin: 3px 4px -4px 0; }
  /* 图例占满卡片高度，六行正好 */
  .fs-el2 { flex: none; display: grid; grid-template-columns: 8px auto auto; gap: 0 6px; align-items: center; align-content: start; font-size: 11px; line-height: 15.5px; color: var(--dim); white-space: nowrap; }
  .fs-el2 i { width: 8px; height: 8px; border-radius: 2px; }
  .fs-el2 span { max-width: 62px; overflow: hidden; text-overflow: ellipsis; }
  .fs-el2 b { color: var(--text); font-weight: 600; text-align: right; font-variant-numeric: tabular-nums; }
  .fs-p { position: relative; height: 28px; margin-top: 6px; }
  .fs-p svg { display: block; width: 100%; height: 28px; overflow: visible; }
  .fs-dot { position: absolute; width: 8px; height: 8px; margin: -4px 0 0 -4px; border-radius: 50%; box-shadow: 0 0 0 2px var(--card); pointer-events: none; }
  .fs-ch { display: flex; align-items: center; gap: 8px 14px; flex-wrap: wrap; padding: 9px 16px; border-top: 1px solid var(--border); font-size: 12px; color: var(--dim); }
  /* 一整条分段、两头小圆角、不用灰色：灰色圆头长条会被看成滚动条 */
  .fs-bar { flex: 1 1 160px; display: flex; gap: 2px; height: 12px; border-radius: 3px; overflow: hidden; }
  .fs-bar i { min-width: 3px; }
  .fs-lg { display: flex; flex-wrap: wrap; gap: 4px 14px; }
  .fs-lg span { white-space: nowrap; }
  .fs-lg i { display: inline-block; width: 8px; height: 8px; border-radius: 2px; margin-right: 5px; }
  .fs-lg b, .fs-line b { color: var(--text); font-weight: 600; font-variant-numeric: tabular-nums; }
  .fs-none { color: var(--faint); }
  .fs-wait { margin: 10px 0 0; font-size: 12px; }
  .fs-line { display: flex; flex-wrap: wrap; gap: 4px 20px; padding: 8px 40px 8px 16px; font-size: 12px; color: var(--dim); }
  .fs-line .fs-d { margin-left: 5px; }
  .fs-days { color: var(--faint); }
  .fs-x { position: absolute; top: 8px; right: 8px; width: 22px; height: 22px; display: grid; place-items: center; border: none; border-radius: 6px; background: none; color: var(--faint); cursor: pointer; }
  .fs.fold .fs-x { top: 6px; }
  .fs-x:hover { background: var(--su-hover); color: var(--text); }
  .fs-x svg { transition: transform .15s; }
  .fs-x svg.open { transform: rotate(180deg); }
  @container page (max-width: 1080px) {
    .fs-e { gap: 10px; }
    .fs-eb { gap: 6px; }
    .fs-ring { margin-right: 0; }
  }
  @container page (max-width: 920px) {
    .fs-grid { grid-template-columns: repeat(2, minmax(0, 1fr)); }
    .fs-c:nth-child(3) { border-left: none; }
    .fs-c:nth-child(n + 3) { border-top: 1px solid var(--border); }
    .fs-c:nth-child(2) .fs-h { padding-right: 20px; }
    .fs-c:last-child .fs-h { padding-right: 0; }
  }
  @media (prefers-reduced-motion: reduce) { .fs-x svg { transition: none; } }
</style>
