<script lang="ts" module>
  // 放在模块里：离开总览页组件会销毁，批量任务还在后台跑，回来要能接着看进度、能停
  type Item = {key:string; value?:string; ready?:boolean; restore?:boolean; error?:string; changed?:boolean};
  type Result = {zone:string; account:string; domain:string; items:Item[]; vps:boolean; indexnow:boolean};
  const labels:Record<string,string>={http2:'HTTP/2',http3:'HTTP/3',tls_1_3:'TLS 1.3',ipv6:'IPv6',websockets:'WebSockets',early_hints:'Early Hints',always_online:'Always Online',always_use_https:'强制 HTTPS'};
  const base=Object.keys(labels).slice(0,6);
  let results=$state<Record<string,Result>>({});
  let errors=$state<Record<string,string>>({});
  let selected=$state<string[]>([]);
  let enabled=$state([...base]);
  let busy=$state(false), stop=$state(false), progress=$state('');
</script>
<script lang="ts">
  import CfMark from '$lib/components/icons/CfMark.svelte';
  import SiteIcon from './SiteIcon.svelte';
  import Icon from './Icon.svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { openUrl } from '@tauri-apps/plugin-opener';
  import { tip, hideTip } from '$lib/tip';
  const tips:Record<string,string> = {
    http2:'用途：让多个请求共用一条 TCP 连接。\n好处：减少建连开销，图片和脚本多的页面更受益。\n局限：丢包时，同一连接上的请求可能一起等待。',
    http3:'用途：通过 QUIC 传输网页内容。\n好处：网络丢包时，不同资源的加载较少互相拖累。\n局限：网络限制 UDP 时，浏览器可能需要回退，首次连接会多花时间。',
    tls_1_3:'用途：允许兼容的浏览器使用 TLS 1.3 加密连接。\n好处：减少握手往返，更快建立安全连接。\n局限：部分旧网络设备可能干扰连接。开启此项不会停用 TLS 1.2。',
    ipv6:'用途：让访客通过 IPv6 访问代理站点。\n好处：覆盖更多移动网络，源站仍可使用 IPv4。\n注意：只识别 IPv4 的日志或访问规则可能漏记、误判访客。',
    websockets:'用途：允许浏览器与服务器保持双向长连接。\n好处：聊天、行情等实时更新无需反复请求。\n局限：实际建立的长连接会占用服务器资源，静态页面通常没有收益。',
    early_hints:'用途：网页返回前，提前提示浏览器预连接或加载资源。\n好处：关键样式和字体可更早就绪，加快首屏显示。\n局限：依赖合适的 Link 响应头，提示不准确会浪费带宽。',
    always_online:'用途：源站无法连接时，尝试展示缓存或归档副本。\n好处：宕机期间仍可阅读部分公开页面。\n风险：副本可能过期，动态功能不可用。会与 Internet Archive 分享域名及热门路径。',
    always_use_https:'用途：将代理域名的 HTTP 请求重定向到 HTTPS。\n好处：引导访客使用加密连接，统一访问地址。\n风险：子域名证书无效会导致访问失败，跳转规则冲突可能造成循环。'
  };
  type Site = {id:string; domain:string};
  let { sites }: {sites:Site[]}=$props();
  let dialog:HTMLDialogElement;
  let auto=$state<boolean>();
  let message=$state('');
  let review=$state<''|'apply'|'undo'>('');
  let rows=$derived(sites.map(s=>({...s,r:results[s.id]?.domain===s.domain?results[s.id]:undefined})));
  function keys(r:Result|undefined,undo:boolean){
    return r?.items.filter(i=>undo?i.restore:i.ready&&enabled.includes(i.key)&&(i.key!=='always_online'||r.vps)).map(i=>i.key)??[];
  }
  let chosen=$derived(rows.filter(s=>selected.includes(s.id)));
  let pending=$derived(chosen.filter(s=>keys(s.r,false).length));
  let restore=$derived(chosen.filter(s=>keys(s.r,true).length));
  let failures=$derived(rows.filter(s=>errors[s.id]||s.r?.items.some(i=>i.error)).length);
  async function configure(enabled?:boolean){
    try{auto=await invoke<boolean>('cf_auto',{enabled:enabled??null})}catch(e){message=String(e)}
  }
  async function run(action:'scan'|'apply'|'undo'){
    const jobs=(action==='scan'?rows:action==='apply'?pending:restore).map(s=>({siteId:s.id,zone:s.r?.zone??'',keys:keys(s.r,action==='undo'),action}));
    review='';busy=true;stop=false;message='';
    if(action==='scan'){results={};errors={};selected=rows.map(s=>s.id)}
    let n=0,changed=0;
    for(const job of jobs){
      if(stop)break;
      progress=(action==='scan'?'检测中':action==='apply'?'优化中':'恢复中')+' '+(n+1)+' / '+jobs.length;
      try{
        const r=await invoke<Result>('cf_optimize',job);
        results[job.siteId]=r;delete errors[job.siteId];
        changed+=r.items.filter(i=>i.changed).length;
      }catch(e){errors[job.siteId]=String(e);delete results[job.siteId]}
      n++;
    }
    progress=(stop?'已停止':'已完成')+' '+n+' / '+jobs.length+(action==='scan'?'':' · 已复核 '+changed+' 项变更');
    busy=false;
  }
  let detail = $state('');
  let anchor: HTMLButtonElement | undefined;
  function dismiss(){ detail=''; anchor=undefined; }
  function position(panel:HTMLElement){
    if(!anchor)return;
    const box=anchor.getBoundingClientRect();
    const below=innerHeight-box.bottom-16;
    const above=box.top-16;
    const up=below<panel.offsetHeight && above>below;
    panel.style.maxHeight=Math.max(60,up?above:below)+'px';
    panel.style.top=(up?box.top-6-panel.offsetHeight:box.bottom+6)+'px';
    panel.style.left=Math.max(10,Math.min(box.left,innerWidth-panel.offsetWidth-10))+'px';
  }
  function outside(e:Event){
    if(detail && e.target instanceof Element && !e.target.closest('.cf-detail, .cf-trigger')) dismiss();
  }
</script>
<svelte:window onpointerdown={outside} onfocusin={outside} onresize={dismiss}/>
<button class="ic-btn entry" aria-label="Cloudflare 批量优化" aria-haspopup="dialog"
  data-tip={busy?'Cloudflare · '+progress:'Cloudflare · 检测并批量优化站点配置'}
  onclick={()=>{dialog.showModal();void configure()}}>
  {#if busy}<span class="spin"></span>{:else}<CfMark size={19}/>{/if}
</button>
<dialog class="su modal cf" bind:this={dialog} aria-label="Cloudflare 批量优化" oncancel={e=>{if(detail){e.preventDefault();dismiss()}}} onclose={()=>{dismiss();hideTip();review=''}}>
  <header class="sheet-head">
    <b><CfMark size={22}/>Cloudflare 批量优化 <span class="count">{rows.length} 个站点</span></b>
    <button class="ic-btn" aria-label={busy?'后台继续':'关闭'} title={busy?'后台继续':'关闭'} onclick={()=>dialog.close()}><Icon name="x" size={16}/></button>
  </header>
  <div class="sheet-body" onscroll={dismiss}>
    {#if !review}
      <section class="card settings">
        <label class="line">
          <span><b>新站自动优化</b><small>新增、导入或迁移后自动开启下方 6 项默认配置，域名未就绪时会重试。</small></span>
          <input class="toggle" type="checkbox" role="switch" aria-label="新站自动优化" checked={auto===true} disabled={auto===undefined||busy} onchange={e=>void configure(e.currentTarget.checked)}/>
        </label>
        <fieldset disabled={busy}>
          {#each Object.keys(tips) as key}
            <span hidden id={'cf-help-'+key}>{tips[key]}</span>
          {/each}
          <div class="options">
            <b>本次优化</b>
            {#each base as key}
              <label data-tip={tips[key]} use:tip={tips[key]}><input aria-describedby={'cf-help-'+key} type="checkbox" bind:group={enabled} value={key}/>{labels[key]}</label>
            {/each}
          </div>
          <div class="options">
            <b>按需开启</b>
            <label data-tip={tips["always_online"]} use:tip={tips["always_online"]}><input aria-describedby={'cf-help-'+"always_online"} type="checkbox" bind:group={enabled} value="always_online"/>Always Online <span class="pill">仅 VPS</span></label>
            <label data-tip={tips["always_use_https"]} use:tip={tips["always_use_https"]}><input aria-describedby={'cf-help-'+"always_use_https"} type="checkbox" bind:group={enabled} value="always_use_https"/>强制 HTTPS</label>
          </div>
        </fieldset>
        {#if enabled.includes('always_online')}<small class="warn">仅选择可公开归档的静态 VPS 站。启用即接受补充条款，并向 Internet Archive 分享域名及热门路径。</small>{/if}
        {#if enabled.includes('always_use_https')}<small class="warn">请确认所有子域名证书有效，且现有跳转不会形成循环。</small>{/if}
      </section>
    {:else}
      <div class="notice"><b>{review==='undo'?'确认恢复配置':'确认批量优化'}</b>
        <small>{review==='undo'?'将关闭下表中由 Pilot 开启的项目。':'仅开启下表列出的项目。'}变更会影响对应 Zone 下的所有子域名。</small>
        {#if review==='apply'&&enabled.includes('always_online')}<small class="warn">开启 Always Online 即同意向 Internet Archive 分享域名及热门路径。</small>{/if}
      </div>
    {/if}
    {#if message}<small class="warn">{message}</small>{/if}
    <div class="line">
      <b>{review?'变更预览':'站点配置'}</b>
      {#if !review}
        <span class="count" aria-live="polite">{progress||'尚未检测'}</span>
        {#if failures}<span class="pill warn">{failures} 站异常</span>{/if}
        <span class="grow"></span>
        {#if busy}<button class="btn small" disabled={stop} onclick={()=>stop=true}><span class="spin"></span>当前站完成后停止</button>
        {:else}<button class="btn small" class:primary={!progress} disabled={!rows.length} onclick={()=>run('scan')}><Icon name="refresh" size={13}/>{progress?'重新检测':'一键检测'}</button>{/if}
      {/if}
    </div>
    <div class="scroll" onscroll={dismiss}>
      <table class="tbl">
        <thead><tr>
          {#if !review}<th><input aria-label="全选" type="checkbox" disabled={busy||!progress} indeterminate={chosen.length>0&&chosen.length<rows.length} checked={chosen.length===rows.length&&!!rows.length} onchange={e=>selected=e.currentTarget.checked?rows.map(s=>s.id):[]}/></th>{/if}
          <th>站点</th><th>{review==='undo'?'将关闭':'待开启'}</th><th>检测明细</th><th>手动配置</th>
        </tr></thead>
        <tbody>
          {#each (review==='undo'?restore:review==='apply'?pending:rows) as s,i (s.id)}
            <tr>
              {#if !review}<td><input aria-label={'选择站点 '+(i+1)} disabled={busy||!s.r} type="checkbox" bind:group={selected} value={s.id}/></td>{/if}
              <td><b class="site-name"><SiteIcon id={s.id} size={15} /><span>{s.domain||'等待域名'}</span></b></td>
              {#if s.r}
                {@const r=s.r}
                <td class:warn={!!keys(r,review==='undo').length}>{keys(r,review==='undo').map(k=>labels[k]).join('、')||'—'}</td>
                <td>
                  <button class="cf-trigger" aria-expanded={detail===s.id}
                    onclick={e=>{if(detail===s.id) dismiss(); else {anchor=e.currentTarget;detail=s.id}}}>
                    <span aria-hidden="true" class="arrow">▸</span><span class="pill" class:ok={!r.items.some(v=>v.error)} class:warn={r.items.some(v=>v.error)}>{r.items.filter(v=>v.value==='on'||v.value==='zrt').length} 项已开{r.items.some(v=>v.error)?' · 有异常':''}</span>
                  </button>
                  {#if detail===s.id}
                    <div class="cf-detail" use:position>
                      <b>检测明细</b>
                      {#each r.items as it}
                        <div class="setting">
                          <span>{labels[it.key]}</span>
                          <span class:warn={!!it.error} class:active={!it.error&&it.value!=='off'}>
                            {it.error?it.error:it.value==='off'?'已关':'已开'}{it.changed?' ✓':''}{it.value==='off'&&!it.ready?'（只读）':''}
                          </span>
                        </div>
                      {/each}
                        <small>IndexNow 密钥{r.indexnow?'已配置':'未配置'}</small>
                    </div>
                  {/if}
                </td>
                <td><button class="btn quiet tiny" onclick={()=>openUrl('https://dash.cloudflare.com/'+encodeURIComponent(r.account)+'/'+encodeURIComponent(r.domain)+'/caching/configuration')}>缓存设置 <Icon name="external" size={12}/></button></td>
              {:else if errors[s.id]}<td colspan="3" class="warn">{errors[s.id]}</td>
              {:else}<td class="count">—</td><td class="count">{busy?'等待检测':'未检测'}</td><td class="count">—</td>{/if}
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
    <details class="help"><summary>检测权限与 Crawler Hints</summary>
      检测需读取 Zone 和 Zone Settings，优化需编辑权限。仅匹配同名活跃 Zone。Crawler Hints 请在各站「缓存设置」中确认，IndexNow 仅检查本地密钥。
    </details>
  </div>
  <footer class="sheet-foot">
    {#if review}
      <button class="btn" onclick={()=>review=''}>取消</button>
      <button class="btn primary" onclick={()=>{if(review)void run(review)}}>确认{review==='undo'?'恢复':'优化'} {(review==='undo'?restore:pending).length} 站</button>
    {:else}
      <span class="count grow">{progress?'已选 '+chosen.length+' 站 · '+pending.length+' 站可优化':'检测只读取配置，不会修改站点'}</span>
      <button class="btn quiet" disabled={busy||!restore.length} onclick={()=>review='undo'}><Icon name="history" size={14}/>恢复配置</button>
      <button class="btn primary" disabled={busy||!pending.length} onclick={()=>review='apply'}>批量优化{pending.length?' ('+pending.length+')':''}</button>
    {/if}
  </footer>
</dialog>
<style>
  .entry.ic-btn{width:28px;height:28px}
  dialog.su.modal.cf:not([open]){display:none}
  dialog.su.modal.cf{padding:0;width:min(860px,calc(100vw - 40px));height:min(690px,90vh);max-height:90vh;color:var(--text);font-size:13px;line-height:1.5;text-align:left;white-space:normal}
  dialog::backdrop{background:rgba(25,20,10,.2);backdrop-filter:blur(1.5px)}
  .cf .sheet-body{flex:1;min-height:0}
  .cf .sheet-body>*{flex:none}
  .cf .sheet-body>.scroll{flex:1;min-height:124px;overflow:auto;border:1px solid var(--border);border-radius:10px;background:var(--card)}
  .settings.card{padding:12px 16px}
  .line,.options,label{display:flex;align-items:center;gap:8px}
  .grow{flex:1}
  .settings .line{justify-content:space-between;border-bottom:1px solid var(--border);padding-bottom:10px}
  small,.count,.help{font-size:12px;color:var(--dim);font-weight:400}
  small{display:block;margin-top:3px}
  .count{color:var(--faint);font-variant-numeric:tabular-nums}
  fieldset{padding:0;margin:0;border:0;min-width:0}
  .options{margin-top:10px;flex-wrap:wrap;gap:8px 15px;font-size:12px}
  .options b{color:var(--dim);font-weight:500;width:56px}
  label,summary,input{cursor:pointer}
  label{gap:5px}
  input{margin:0;accent-color:var(--accent);vertical-align:middle}
  .toggle{appearance:none;width:30px;height:18px;padding:2px;border-radius:10px;background:var(--border2);transition:background .15s}
  .toggle:checked{background:var(--ok)}
  .toggle::before{content:'';display:block;width:14px;height:14px;background:white;border-radius:50%;box-shadow:var(--shadow-sm);transition:transform .15s}
  .toggle:checked::before{transform:translateX(12px)}
  .cf table.tbl{width:100%;border-collapse:separate;border-spacing:0;font-size:12px}
  .cf table.tbl th{position:sticky;top:0;background:var(--rail);z-index:1}
  .cf table.tbl :is(td,th):first-child{padding-left:14px}
  .cf table.tbl :is(td,th):last-child{padding-right:14px;text-align:right}
  .cf table.tbl td:last-child > .btn.tiny{margin-right:-9px;vertical-align:middle}
  .cf table.tbl td{overflow-wrap:anywhere;padding-block:9px}
  .cf table.tbl td b{font-weight:550;font-size:13px}
  .cf table.tbl tr:hover{background:var(--su-hover)}
  .help[open] summary{margin-bottom:5px}
  .warn{color:var(--su-warn-ink)}
  .site-name{display:flex;align-items:center;gap:7px}
  .cf-trigger{display:inline-flex;align-items:center;gap:5px;vertical-align:middle;border:0;background:none;padding:0;color:var(--dim);cursor:pointer;white-space:nowrap}
  .cf-trigger[aria-expanded=true] .arrow{transform:rotate(90deg)}
  .cf-detail{position:fixed;z-index:10;box-sizing:border-box;width:246px;overflow:auto;overscroll-behavior:contain;padding:12px 14px;border-radius:12px;background:var(--card);border:1px solid var(--border);box-shadow:var(--shadow-lg);text-align:left;font-size:12px;line-height:1.5;white-space:normal}
  .cf-detail b{display:block;margin-bottom:6px}
  .setting{display:flex;justify-content:space-between;gap:12px;padding:3px 0}
  .setting span:first-child{flex:none}
  .setting span:last-child{text-align:right;overflow-wrap:anywhere}
  .setting .active{color:var(--ok)}
  .cf-detail small{border-top:1px solid var(--border);padding-top:8px;margin-top:6px}
</style>
