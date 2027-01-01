<script lang="ts">
  import { aiName } from '$lib/aiNames';
  import { untrack } from 'svelte';
  import './site.css';
  import Icon from './Icon.svelte';
  import type { Site, Opportunity } from '$lib/types';
  import LineChart from './LineChart.svelte';
  import OpportunityRow from './OpportunityRow.svelte';
  import SiteReports from './SiteReports.svelte';
  import SiteRevenue from './SiteRevenue.svelte';
  import SiteSerp from './SiteSerp.svelte';
  import GscMark from '$lib/components/icons/GscMark.svelte';
  import BingMark from '$lib/components/icons/BingMark.svelte';
  import GaMark from '$lib/components/icons/GaMark.svelte';
  import { ago as agoTs, full, num, pct as pctF, delta as dlt } from './fmt';
  import { sites, loadDashboard, refreshSiteData } from '$lib/state/sites.svelte.js';
  import { isNoAccess } from '$lib/friendlyError';

  let { site }: { site: Site } = $props();
  const d = $derived(sites.dash[site.id]);
  const busy = $derived(!!sites.dataBusy[site.id]);
  const hasSources = $derived(!!(site.data.ga4_property || site.data.gsc_site || site.data.bing_site));
  $effect(() => { const id = site.id; void loadDashboard(id).then(() => { if (hasSources) void refreshSiteData(id, false); }); });

  // 默认看已经接上的那个源：只接了 GA4 的站点不该一打开就是空的 Search Console 表
  let qTab = $state<'gsc' | 'bing'>(untrack(() => (site.data.gsc_site || !site.data.bing_site ? 'gsc' : 'bing')));
  let pTab = $state<'gsc' | 'ga4' | 'bing'>(untrack(() => (site.data.gsc_site ? 'gsc' : site.data.ga4_property ? 'ga4' : site.data.bing_site ? 'bing' : 'gsc')));
  const n = num;
  const pct = pctF;
  const md = (iso: string) => { const m = /^\d{4}-(\d{2})-(\d{2})$/.exec(iso); return m ? `${+m[1]}月${+m[2]}日` : iso; };
  const fetched = $derived(Math.max(d?.meta.gsc.fetched_at ?? 0, d?.meta.ga4.fetched_at ?? 0, d?.meta.bing.fetched_at ?? 0));
  const path = (u: string) => { try { const x = new URL(u); return x.pathname + x.search; } catch { return u; } };
  const events = $derived((d?.ga4_events ?? []).filter((e) => !['page_view', 'session_start', 'first_visit', 'user_engagement', 'scroll'].includes(e.event)));
  const evNames = $derived([...new Set(events.filter((e) => !e.dim).map((e) => e.event))]);
  const allOpps = $derived<Opportunity[]>(d?.opportunities ?? []);
  // 判断模型标了「相关度低」的（和站点定位关系不大）可以先藏起来；没打相关度的照常显示
  const lowCount = $derived(allOpps.filter((o) => o.relevance != null && o.relevance < 1.5).length);
  let hideLow = $state(false);
  const opps = $derived(hideLow ? allOpps.filter((o) => o.relevance == null || o.relevance >= 1.5) : allOpps);
  const prevOf = (r: object) => (r as { prev_clicks?: number }).prev_clicks;
  const engines = $derived(d?.ga4_engines ?? []);
  const engineSum = $derived(engines.reduce((a, [, v]) => a + v, 0));
  // AI 搜索 / 聊天带来的访问：以最新一天为终点的近 28 天（和前 28 天），按来源合计
  const ai = $derived.by(() => {
    const rows = d?.ga4_ai ?? [];
    const end = rows.reduce((m, r) => (r.key > m ? r.key : m), '');
    if (!end) return null;
    const endT = Date.parse(end);
    const ago = (k: string) => Math.round((endT - Date.parse(k)) / 86400000);
    const by = new Map<string, number>();
    let cur = 0, prev = 0;
    for (const r of rows) {
      const a = ago(r.key);
      if (a >= 0 && a < 28) { cur += r.sessions; by.set(aiName(r.key2 ?? ''), (by.get(aiName(r.key2 ?? '')) ?? 0) + r.sessions); }
      else if (a >= 28 && a < 56) prev += r.sessions;
    }
    return { cur, prev, sources: [...by.entries()].sort((a, b) => b[1] - a[1]) };
  });
</script>

<div class="dt">
  {#if !hasSources}
    <div class="card">
      <h3><Icon name="database" />还没有接入数据源</h3>
      <p class="hint">在站点设置里接入 Google（GA4 + Search Console）和 Bing 后，这里会显示趋势、查询词、页面和 Pilot 按规则找出的运营机会。</p>
      <div class="row"><button class="btn small primary" onclick={() => (sites.tab = 'settings')}>去接入</button></div>
    </div>
    <SiteRevenue {site} />
  {:else}
    <div class="bar">
      <span class="faint">近 28 天，与前 28 天对比 · {#if fetched}<span data-tip={full(fetched)}>{agoTs(fetched)}同步</span>{:else}还没同步过{/if} · 每天早上 7 点、下午 3 点自动同步</span>
      <button class="ic-btn" onclick={() => refreshSiteData(site.id, true)} disabled={busy} aria-label="同步数据" data-tip={busy ? '同步中…' : '同步数据：从 Search Console、GA4 和 Bing 重新拉取'}>{#if busy}<span class="spin"></span>{:else}<Icon name="refresh" size={15} />{/if}</button>
    </div>
    <!-- 只显示还接着的数据源的错误（解绑后上次同步留下的报错不再挂着） -->
    {#if site.data.gsc_site && d?.meta.gsc.error}{#if isNoAccess(d.meta.gsc.error)}<div class="soft-note src"><GscMark size={13} />Search Console 没接入：已连接的 Google 账号都看不到 {site.domain}。到 Search Console 验证这个站点（或把账号加进去），再点右上角同步，Pilot 会自动接上。</div>{:else}<div class="err-note src"><GscMark size={13} />Search Console：{d.meta.gsc.error}</div>{/if}{/if}
    {#if site.data.ga4_property && d?.meta.ga4.error}{#if isNoAccess(d.meta.ga4.error)}<div class="soft-note src"><GaMark size={13} />GA4 没接入：已连接的 Google 账号都看不到 {site.domain} 的媒体资源。在 GA4 里把账号加进去，再点右上角同步，Pilot 会自动接上。</div>{:else}<div class="err-note src"><GaMark size={13} />GA4：{d.meta.ga4.error}</div>{/if}{/if}
    {#if site.data.bing_site && d?.meta.bing.error}<div class="err-note src"><BingMark size={13} />Bing：{d.meta.bing.error}</div>{:else if !site.data.bing_site && site.data.bing_auth}<div class="soft-note src"><BingMark size={13} />Bing：已把 {site.domain} 加到 Bing，正在验证，通过后开始拉数据。</div>{/if}

    {#if d}
      <div class="card groups" style="--g:{[site.data.gsc_site && '4fr', site.data.ga4_property && '2fr', site.data.bing_site && '1.2fr'].filter(Boolean).join(' ')}">
        {#if site.data.gsc_site}
          {@const moved = d.gsc_prev_totals.position > 0 ? d.gsc_prev_totals.position - d.gsc_totals.position : 0}
          <section class="grp" style="--n:4">
            <header><GscMark size={12} />Google 搜索<span class="faint">{d.meta.gsc.end ? `截至 ${md(d.meta.gsc.end)}` : ''}</span></header>
            <div class="stats">
              {#each [
                { l: '点击', v: n(d.gsc_totals.clicks), dl: dlt(d.gsc_totals.clicks, d.gsc_prev_totals.clicks) },
                { l: '展现', v: n(d.gsc_totals.impressions), dl: dlt(d.gsc_totals.impressions, d.gsc_prev_totals.impressions) },
                { l: '点击率', v: pct(d.gsc_totals.ctr), dl: dlt(d.gsc_totals.ctr, d.gsc_prev_totals.ctr) },
              ] as k (k.l)}
                <div class="stat"><small>{k.l}</small><b>{k.v}</b><em class:up={k.dl.dir > 0} class:down={k.dl.dir < 0}>{k.dl.text || '—'}</em></div>
              {/each}
              <div class="stat"><small>平均排名</small><b>{d.gsc_totals.position.toFixed(1)}</b><em class:up={moved > 0.05} class:down={moved < -0.05}>{moved > 0.05 ? `↑${moved.toFixed(1)} 位` : moved < -0.05 ? `↓${(-moved).toFixed(1)} 位` : '持平'}</em></div>
            </div>
          </section>
        {/if}
        {#if site.data.ga4_property}
          {@const v = dlt(d.ga4_totals.views, d.ga4_prev_views)}
          <section class="grp" style="--n:2">
            <header><GaMark size={13} />GA4 站内访问</header>
            <div class="stats">
              <div class="stat"><small>浏览量</small><b>{n(d.ga4_totals.views)}</b><em class:up={v.dir > 0} class:down={v.dir < 0}>{v.text || '—'}</em></div>
              <div class="stat"><small>会话</small><b>{n(d.ga4_totals.sessions)}</b><em>用户 {n(d.ga4_totals.users)}</em></div>
            </div>
          </section>
        {/if}
        {#if site.data.bing_site}
          <section class="grp" style="--n:1">
            <header><BingMark size={12} />Bing<span class="faint">{d.meta.bing.end ? `截至 ${md(d.meta.bing.end)}` : ''}</span></header>
            <div class="stats">
              <div class="stat"><small>点击</small><b>{n(d.bing_totals.clicks)}</b><em>展现 {n(d.bing_totals.impressions)}</em></div>
            </div>
          </section>
        {/if}
      </div>
      <p class="faint note src"><GscMark size={11} />Search Console 数据有 2–3 天延迟。</p>

      <SiteRevenue {site} />

      {#if d.gsc_daily.length || d.ga4_daily.length}
        <div class="card">
          <h3><Icon name="trend" />趋势 <span class="sub">近 90 天</span></h3>
          {#if d.gsc_daily.length}
            <div class="chart-src src"><GscMark size={12} />Google 搜索</div>
            <LineChart labels={d.gsc_daily.map((r) => r.key)} series={[
              { label: '点击', color: '#2f6fd8', values: d.gsc_daily.map((r) => r.clicks) },
              { label: '展现', color: '#9b8ee0', values: d.gsc_daily.map((r) => r.impressions) },
            ]} />
          {/if}
          {#if d.ga4_daily.length}
            <div class="chart-src src" style="margin-top:18px"><GaMark size={12} />GA4 站内访问</div>
            <div><LineChart height={110} labels={d.ga4_daily.map((r) => r.key)} series={[
              { label: '会话', color: '#12805c', values: d.ga4_daily.map((r) => r.sessions) },
              { label: '浏览量', color: '#b45309', values: d.ga4_daily.map((r) => r.views) },
            ]} /></div>
          {/if}
        </div>
      {/if}

      <div class="card">
        <h3><Icon name="bulb" />运营机会 <span class="sub">{allOpps.some((o) => o.relevance != null) ? '按规则算出，再按和站点定位的相关度排序' : '按固定规则从数据里算出，可复现'}</span>
          {#if lowCount}<span class="grow"></span><label class="low-filter" data-tip="判断模型（Jev）认为这些机会的搜索词和站点定位关系不大"><input type="checkbox" bind:checked={hideLow} />隐藏相关度低的（{lowCount}）</label>{/if}</h3>
        {#if opps.length}
          <div class="list">{#each opps.slice(0, 12) as o (o.key)}<OpportunityRow {site} opp={o} />{/each}</div>
        {:else}
          <p class="hint">暂时没有发现明显的机会（或数据还不够）。小站可以在「设置 → 数据源」里调低机会阈值。</p>
        {/if}
      </div>

      <div class="two">
        <div class="card">
          <h3><Icon name="search" />查询词 <span class="grow"></span>
            {#if site.data.bing_site && site.data.gsc_site}<span class="seg mini"><button class="src" class:on={qTab === 'gsc'} onclick={() => (qTab = 'gsc')}><GscMark size={11} />Google</button><button class="src" class:on={qTab === 'bing'} onclick={() => (qTab = 'bing')}><BingMark size={11} />Bing</button></span>{/if}
          </h3>
          <table class="tbl">
            <thead><tr><th>查询词</th><th class="num">点击</th><th class="num">展现</th><th class="num">点击率</th><th class="num">排名</th></tr></thead>
            <tbody>
              {#each (qTab === 'gsc' && site.data.gsc_site ? d.gsc_queries : d.bing_queries).slice(0, 25) as r (r.key)}
                <tr>
                  <td class="trunc" title={r.key}>{r.key}</td>
                  <td class="num">{n(r.clicks)}{#if prevOf(r) !== undefined && prevOf(r) !== r.clicks}<small class="tr" class:up={r.clicks > (prevOf(r) ?? 0)} class:down={r.clicks < (prevOf(r) ?? 0)}>{r.clicks > (prevOf(r) ?? 0) ? '↑' : '↓'}</small>{/if}</td>
                  <td class="num">{n(r.impressions)}</td>
                  <td class="num">{pct(r.ctr)}</td>
                  <td class="num">{r.position.toFixed(1)}</td>
                </tr>
              {:else}<tr><td colspan="5" class="faint">没有数据</td></tr>{/each}
            </tbody>
          </table>
        </div>
        <div class="card">
          <h3><Icon name="file" />页面 <span class="grow"></span>
            <span class="seg mini">
              {#if site.data.gsc_site}<button class="src" class:on={pTab === 'gsc'} onclick={() => (pTab = 'gsc')}><GscMark size={11} />Google</button>{/if}
              {#if site.data.ga4_property}<button class="src" class:on={pTab === 'ga4'} onclick={() => (pTab = 'ga4')}><GaMark size={11} />GA4</button>{/if}
              {#if site.data.bing_site}<button class="src" class:on={pTab === 'bing'} onclick={() => (pTab = 'bing')}><BingMark size={11} />Bing</button>{/if}
            </span>
          </h3>
          {#if pTab === 'ga4'}
            <table class="tbl">
              <thead><tr><th>页面</th><th class="num">浏览</th><th class="num">用户</th><th class="num">互动会话</th></tr></thead>
              <tbody>{#each d.ga4_pages.slice(0, 25) as r (r.key)}<tr><td class="trunc" title={r.key}>{r.key}</td><td class="num">{n(r.views)}</td><td class="num">{n(r.users)}</td><td class="num">{n(r.engaged)}</td></tr>{:else}<tr><td colspan="4" class="faint">没有数据</td></tr>{/each}</tbody>
            </table>
          {:else}
            <table class="tbl">
              <thead><tr><th>页面</th><th class="num">点击</th><th class="num">展现</th><th class="num">点击率</th><th class="num">排名</th></tr></thead>
              <tbody>
                {#each (pTab === 'bing' ? d.bing_pages : d.gsc_pages).slice(0, 25) as r (r.key)}
                  <tr><td class="trunc" title={r.key}>{path(r.key)}</td><td class="num">{n(r.clicks)}</td><td class="num">{n(r.impressions)}</td><td class="num">{pct(r.ctr)}</td><td class="num">{r.position.toFixed(1)}</td></tr>
                {:else}<tr><td colspan="5" class="faint">没有数据</td></tr>{/each}
              </tbody>
            </table>
          {/if}
        </div>
      </div>

      {#if site.domain}<SiteSerp {site} />{/if}

      {#if site.data.ga4_property}
        <div class="two">
          <div class="card">
            <h3><Icon name="route" />流量来源 <span class="sub src"><GaMark size={11} />GA4 · 近 28 天</span></h3>
            <table class="tbl">
              <thead><tr><th>来源 / 媒介</th><th class="num">会话</th><th class="num">用户</th></tr></thead>
              <tbody>{#each d.ga4_sources.slice(0, 15) as r (r.key)}<tr><td class="trunc">{r.key}</td><td class="num">{n(r.sessions)}</td><td class="num">{n(r.users)}</td></tr>{:else}<tr><td colspan="3" class="faint">没有数据</td></tr>{/each}</tbody>
            </table>
          </div>
          <div class="card">
            <h3><Icon name="search" />搜索引擎 <span class="sub src"><GaMark size={11} />GA4 · 近 28 天</span></h3>
            {#if engineSum}
              <table class="tbl">
                <thead><tr><th>搜索引擎</th><th class="num">会话</th><th class="num">占比</th></tr></thead>
                <tbody>{#each engines.slice(0, 10) as [name, v] (name)}<tr><td class="trunc">{name}</td><td class="num">{n(v)}</td><td class="num">{((v / engineSum) * 100).toFixed(1)}%</td></tr>{/each}</tbody>
              </table>
              <p class="hint">这是 GA4 记到的访问，和 Search Console、Bing 后台的点击数口径不同，会有出入。</p>
            {:else}
              <p class="hint">近 28 天还没有从搜索引擎来的访问。</p>
            {/if}
          </div>
          <div class="card">
            <h3><Icon name="target" />转化事件 <span class="sub src"><GaMark size={11} />GA4 · 近 28 天</span></h3>
            {#if evNames.length}
              {#each evNames as ev (ev)}
                {@const total = events.find((e) => e.event === ev && !e.dim)}
                <div class="ev"><b>{ev}</b><span class="faint">{n(total?.count ?? 0)} 次 · {n(total?.users ?? 0)} 人</span></div>
                {#each [...new Set(events.filter((e) => e.event === ev && e.dim).map((e) => e.dim))] as dim (dim)}
                  <div class="ev-dim">
                    <small>按 {dim}：</small>
                    {#each events.filter((e) => e.event === ev && e.dim === dim).sort((a, b) => b.count - a.count).slice(0, 8) as e (e.value)}<span class="pill">{e.value} · {n(e.count)}</span>{/each}
                  </div>
                {/each}
              {/each}
            {:else}
              <p class="hint">没有自定义事件。站点里埋的事件（如推荐链接点击）会出现在这里；要按参数拆分，需在 GA4 里把参数注册为自定义维度。</p>
            {/if}
          </div>
          <div class="card">
            <h3><Icon name="sparkles" />AI 带来的访问 <span class="sub src"><GaMark size={11} />GA4 · 近 28 天</span></h3>
            {#if ai && ai.cur + ai.prev > 0}
              {@const dl = dlt(ai.cur, ai.prev)}
              <div class="ai-top"><b>{n(ai.cur)}</b><span class="faint">次会话</span><em class:up={dl.dir > 0} class:down={dl.dir < 0}>{dl.text || '—'}</em></div>
              <table class="tbl">
                <thead><tr><th>来源</th><th class="num">会话</th></tr></thead>
                <tbody>{#each ai.sources.slice(0, 8) as [name, v] (name)}<tr><td class="trunc">{name}</td><td class="num">{n(v)}</td></tr>{/each}</tbody>
              </table>
            {:else}
              <p class="hint">近 28 天还没有从 ChatGPT、Perplexity、Gemini、DeepSeek 这些 AI 搜索 / 聊天点进来的访问。页面被 AI 引用、读者点了链接，就会出现在这里。上线时 Pilot 会给没有 llms.txt 的站点生成一份，方便 AI 读懂站点。</p>
            {/if}
          </div>
        </div>
      {/if}
    {:else}
      <p class="hint">正在读取…</p>
    {/if}
  {/if}
  <SiteReports {site} />
</div>

<style>
  .dt { display: flex; flex-direction: column; gap: 14px; }
  .bar { display: flex; align-items: center; justify-content: space-between; gap: 10px; flex-wrap: wrap; font-size: 12px; }
  .groups { display: grid; grid-template-columns: var(--g); padding: 0; overflow: hidden; }
  .grp { min-width: 0; padding: 14px 18px 16px; border-left: 1px solid var(--border); }
  .grp:first-child { border-left: none; }
  .grp header { display: flex; align-items: center; gap: 6px; font-size: 12px; font-weight: 600; margin-bottom: 10px; white-space: nowrap; }
  .grp header .faint { font-weight: 400; margin-left: 2px; min-width: 0; overflow: hidden; text-overflow: ellipsis; }
  .grp header :global(svg) { flex: none; }
  .grp .stats { grid-template-columns: repeat(var(--n), minmax(0, 1fr)); gap: 12px 16px; }
  @container page (max-width: 900px) {
    .groups { grid-template-columns: repeat(auto-fit, minmax(180px, 1fr)); }
    .grp:first-child { grid-column: 1 / -1; border-bottom: 1px solid var(--border); }
    .grp:nth-child(2) { border-left: none; }
  }
  .chart-src { font-size: 12px; color: var(--dim); margin: 2px 0 4px; }
  .note { margin: -6px 0 0; font-size: 11.5px; }
  .two :global(table.tbl th:first-child) { width: 44%; }
  .two { display: grid; grid-template-columns: repeat(auto-fit, minmax(360px, 1fr)); gap: 14px; }
  .seg.mini button { padding: 2px 8px; font-size: 11.5px; }
  .tr { font-size: 10.5px; margin-left: 2px; }
  .ev { display: flex; align-items: baseline; gap: 8px; font-size: 12.5px; margin-top: 8px; }
  .ev-dim { display: flex; flex-wrap: wrap; align-items: center; gap: 4px; margin: 4px 0 0 2px; }
  .ev-dim small { color: var(--dim); font-size: 11.5px; }
  .soft-note { display: flex; align-items: center; gap: 6px; padding: 8px 12px; border-radius: 10px; background: #fdf8ec; border: 1px solid #f0e4c4; font-size: 12.5px; color: #6b4a10; }
  .low-filter { display: inline-flex; align-items: center; gap: 5px; font-size: 12px; font-weight: 400; color: var(--dim); cursor: pointer; }
  .low-filter input { margin: 0; accent-color: var(--accent); }
  .ai-top { display: flex; align-items: baseline; gap: 6px; margin-bottom: 8px; }
  .ai-top b { font-size: 20px; font-weight: 600; font-variant-numeric: tabular-nums; }
  .ai-top em { font-style: normal; font-size: 12px; color: var(--faint); margin-left: 4px; }
  .ai-top em.up { color: var(--ok); }
  .ai-top em.down { color: var(--err); }
</style>
