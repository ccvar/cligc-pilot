<script lang="ts">
  // 站点概览里的「在线情况」：首页每小时打开一次（最近 7 天的可用率、响应时间、每次检查一格），
  // HTTPS 证书每天看一次、域名每周查一次到期日，快到期标黄 / 红。
  import Icon from './Icon.svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { say } from '$lib/state/app.svelte.js';
  import { ago, full } from './fmt';
  import type { Site, HealthSum, MonitorView } from '$lib/types';

  let { site, embedded = false, onsummary }: { site: Site; embedded?: boolean; onsummary?: (s: HealthSum) => void } = $props();
  let m = $state<MonitorView | null>(null);
  let busy = $state(false);

  async function load(id: string) {
    try { m = await invoke<MonitorView>('site_monitor', { id }); } catch { m = null; }
  }
  $effect(() => { void load(site.id); });
  /** quiet：「全部重新检查」时不各自弹提示，出错照样提示 */
  export async function check(quiet = false) {
    if (busy) return;
    busy = true;
    try { m = await invoke<MonitorView>('check_site_monitor', { id: site.id }); if (!quiet || m.down) say(m.down ? '首页还是打不开' : m.last?.ok ? '首页、证书、域名都查过了' : '首页这次没打开，下次再看'); }
    catch (e) { say(String(e), 'err'); }
    finally { busy = false; }
  }

  const now = () => Date.now() / 1000;
  const days = (t: number) => Math.floor((t - now()) / 86400);
  const date = (t: number) => { const d = new Date(t * 1000); return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`; };
  function expiry(t: number, err: string, warn: number) {
    if (err) return { t: err, c: 'err' };
    if (!t) return { t: '还没查', c: 'faint' };
    const d = days(t);
    return { t: d < 0 ? `${date(t)}（已过期）` : `${date(t)}（还剩 ${d} 天）`, c: d <= 3 ? 'err' : d <= warn ? 'warn' : '' };
  }
  const cert = $derived(m ? expiry(m.cert_expires, m.cert_err, 14) : null);
  // 域名到期日没查到（查询服务连不上、后缀不公开）不等于快到期：有上次查到的日期就照它算，没有就写明没查到
  const dom = $derived(!m ? null : m.domain_expires || !m.domain_err ? expiry(m.domain_expires, '', 60) : { t: `没查到：${m.domain_err}`, c: 'faint' });
  $effect(() => {
    if (!m) return;
    const bad = [cert?.c, dom?.c];
    onsummary?.({
      tone: !m.checks ? 'none' : m.down || bad.includes('err') ? 'err' : bad.includes('warn') || m.uptime < 0.99 ? 'warn' : 'ok',
      status: !m.checks ? '还没检查' : m.down ? '打不开' : bad.includes('err') ? (cert?.c === 'err' ? (m.cert_err ? '证书有问题' : '证书快到期') : '域名快到期') : bad.includes('warn') ? (cert?.c === 'warn' ? '证书快到期' : '域名快到期') : '正常',
      sub: m.uptime >= 0 ? `近 7 天可用 ${(m.uptime * 100).toFixed(m.uptime === 1 ? 0 : 1)}%` : '每小时打开一次首页',
      checked: m.last?.ts ?? 0,
    });
  });
</script>

<div class="mon" class:card={!embedded}>
  {#if embedded}<div class="ph">{@render head()}</div>
  {:else}<h3><Icon name="activity" />在线情况{@render head()}</h3>{/if}
  {#if m}
    <dl class="kv">
      <dt>近 7 天</dt>
      <dd>{#if m.uptime < 0}<span class="faint">还没检查过</span>{:else}可用 <b class:err={m.uptime < 0.99}>{(m.uptime * 100).toFixed(m.uptime === 1 ? 0 : 1)}%</b>{#if m.avg_ms} · 平均 {m.avg_ms} 毫秒打开{/if} · 查了 {m.checks} 次{#if m.down && m.last?.err}<div class="err">{m.last.err}</div>{/if}{/if}</dd>
      <dt>HTTPS 证书</dt><dd class={cert?.c} data-tip={m.cert_checked ? `${ago(m.cert_checked)}查的；14 天内到期会提醒` : null}>{cert?.t}</dd>
      <dt>域名到期</dt><dd class={dom?.c} data-tip={m.domain_checked ? `${ago(m.domain_checked)}查的（公开注册信息 RDAP）；60 天内到期会提醒${m.domain_err && m.domain_expires ? `。最近一次没查到，显示的是之前查到的日期：${m.domain_err}` : ''}` : null}>{dom?.t}</dd>
    </dl>
  {/if}
</div>

{#snippet head()}
    <span class="sub">{#if !m?.checks}每小时自动打开一次首页{:else if m.down}<span class="err">打不开</span> · 从 {ago(m.down_since)}开始{:else}<span class="ok">正常</span>{#if m.last} · <span data-tip={full(m.last.ts)}>{ago(m.last.ts)}检查</span>{/if}{/if}</span>
    <span class="grow"></span>
    <button class="btn tiny" onclick={() => check()} disabled={busy} data-tip="现在就打开首页、看证书、查域名到期">{#if busy}<span class="spin"></span>检查中…{:else}<Icon name="refresh" size={11} />立即检查{/if}</button>
{/snippet}

<style>
  .ph { display: flex; align-items: center; gap: 8px; margin-bottom: 10px; min-height: 26px; }
  .ph .sub { font-size: 12px; color: var(--faint); }
  .ph .grow { flex: 1; }
  .mon .sub { font-size: 12px; color: var(--faint); font-weight: 400; }
  .ok { color: var(--ok); }
  .err { color: var(--err); }
  .warn { color: var(--warn); }
  .faint { color: var(--faint); }
</style>
