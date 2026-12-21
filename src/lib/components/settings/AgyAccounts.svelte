<script lang="ts">
  import RefreshIcon from '../icons/RefreshIcon.svelte';
  import Icon from '../site/Icon.svelte';
  import { onMount } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { maskAccountEmail, maskTip } from '../../mask';
  import { percent, type QuotaWindow } from '../../quota.svelte.js';

  type Account = { id:string; email:string; name:string; windows:QuotaWindow[]; updated:number; error:string };
  type Accounts = { active:string; accounts:Account[]; auto_switch:boolean };
  let open = $state(false);
  let data = $state<Accounts>();
  let busy = $state('');
  let error = $state('');
  const isMac = typeof navigator !== 'undefined' && /Macintosh|Mac OS X/i.test(navigator.userAgent);
  let edit = $state('');
  let draft = $state('');
  let remove = $state('');
  const date = (s:number) => new Date(s*1000).toLocaleString('zh-CN',{month:'numeric',day:'numeric',hour:'2-digit',minute:'2-digit',hour12:false});
  const updated = $derived(Math.max(0, ...data?.accounts.map(a=>a.updated) ?? []));
  const clock = (s:number) => new Date(s*1000).toLocaleTimeString('zh-CN',{hour:'2-digit',minute:'2-digit',hour12:false});
  function resetTime(s:number) {
    const day = new Date(s*1000);
    const today = new Date();
    if (day.toDateString()===today.toDateString()) return '今天 '+clock(s);
    today.setDate(today.getDate()+1);
    return day.toDateString()===today.toDateString() ? '明天 '+clock(s) : date(s);
  }
  function address(a:Account) {
    const text=maskAccountEmail(a.email);
    const peers=data?.accounts.filter(b=>maskAccountEmail(b.email)===text) ?? [];
    if (!text || peers.length<2) return text;
    // Distinguish masked addresses without exposing additional email characters.
    return text+' · '+(peers.findIndex(b=>b.id===a.id)+1);
  }
  async function run(action:string,id='',value='') {
    if (busy) return;
    busy=action;
    error='';
    try {
      data=await invoke<Accounts>('agy_accounts',{action,id,value});
      edit=remove='';
    } catch(e) {error=String(e)}
    finally {busy=''}
  }
  function reload(){if(open&&!busy) void run('list')}
  function cancel(){void invoke('agy_accounts',{action:'cancel',id:'',value:''}).catch(e=>error=String(e))}
  onMount(()=>{
    window.addEventListener('agychange',reload);
    return ()=>window.removeEventListener('agychange',reload);
  });
</script>
<div class="accounts">
  <div class="line">
    <button class="head" type="button" aria-expanded={open} onclick={()=>{open=!open;reload()}}>
      <svg class:open width="10" height="10" viewBox="0 0 12 12" fill="none"><path d="M3 4.5L6 7.5L9 4.5" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/></svg>
      账号{data ? ' ('+data.accounts.length+')' : ''}
    </button>
    {#if open}
      {#if updated}<small data-tip={'最近更新于 '+date(updated)}>{clock(updated)} 更新</small>{/if}
      <div class="actions">
        <button type="button" aria-label="刷新账号和额度" data-tip="刷新账号和额度" disabled={!!busy} onclick={reload}>
          <RefreshIcon spinning={busy==='list'} />
        </button>
        {#if isMac}
          <button type="button" aria-label="终端登录" data-tip="通过终端登录 Google 账号" disabled={!!busy} onclick={()=>run('add_terminal')}>
            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <rect x="2.5" y="4" width="19" height="16" rx="3"/><path d="m7 9 3 3-3 3m6 0h4"/>
            </svg>
          </button>
        {/if}
        <button type="button" aria-label="添加 Google 账号" data-tip="通过浏览器添加 Google 账号" disabled={!!busy} onclick={()=>run('add')}>
          <Icon name="plus" size={13} />
        </button>
      </div>
    {/if}
  </div>
  {#if open}
    {#if busy}
      <div class="line" role="status">
        {#if busy==='add'||busy==='add_terminal'}{busy==='add_terminal'?'请在终端完成登录，取消时请同时关闭登录终端':'请在浏览器授权，然后等待 Pilot 核对账号'}<button onclick={cancel}>取消</button>
        {:else}{busy==='select'?'正在核对身份并切换…':'正在更新账号和额度…'}{/if}
      </div>
    {/if}
    {#if error}<p role="alert">{error}</p>{/if}
    {#if data}
      {#each data.accounts as a (a.id)}
        {@const active=data.active===a.id}
        {@const email=address(a)}
        <section>
          <div class="identity">
            <div class="who">
              <b data-tip={maskTip(a.email,email)}>{a.name||email||'本机登录'}</b>
              <span class="source">{a.id==='local'?'本机 agy':'Pilot'}{a.name?' · '+email:''}</span>
            </div>
            <div class="tools">
              <button aria-label="备注" data-tip="编辑账号备注" disabled={!!busy} onclick={()=>{edit=a.id;draft=a.name;remove=''}}><Icon name="pencil" size={12}/></button>
              {#if a.id!=='local'&&!active}
                <button class="delete" aria-label="移除" data-tip="移除账号" disabled={!!busy} onclick={()=>{remove=a.id;edit=''}}><Icon name="trash" size={12}/></button>
              {/if}
            </div>
            {#if active}<span class="badge">使用中</span>
            {:else}<button class="select" disabled={!!busy} onclick={()=>run('select',a.id)}>切换</button>{/if}
          </div>
          {#if edit===a.id}
            <form class="line" onsubmit={e=>{e.preventDefault();void run('rename',a.id,draft)}}>
              <input aria-label="账号备注" placeholder="留空恢复邮箱显示" maxlength="32" bind:value={draft}/>
              <button class="primary" disabled={!!busy}>保存</button><button type="button" onclick={()=>edit=''}>取消</button>
            </form>
          {:else if remove===a.id}
            <div class="line">从 Pilot 移除登录？<button class="danger" disabled={!!busy} onclick={()=>run('remove',a.id)}>确认移除</button><button onclick={()=>remove=''}>取消</button></div>
          {/if}
          {#if a.error}<p role="alert">{a.error}</p>{/if}
          {#each a.windows.filter(w=>w.group==='gemini').sort((a,b)=>Number(b.label==='5 小时')-Number(a.label==='5 小时')) as w}
            <div class="bar" class:low={w.used>=70} class:critical={w.used>=90}>
              <span>{w.label}</span>
              <i aria-hidden="true"><i style:width={100-w.used+'%'}></i></i>
              <span class="left">剩余 {percent(100-w.used)}</span>
              <span class="reset" data-tip={w.reset?date(w.reset)+' 重置':undefined}>{w.reset ? resetTime(w.reset)+' 重置' : '重置时间未知'}</span>
            </div>
          {/each}
        </section>
      {/each}
      <label>
        托管时自动切换账号
        <input type="checkbox" checked={data.auto_switch} disabled={!!busy||data.accounts.length<2}
          onchange={e=>{const next=e.currentTarget.checked;e.currentTarget.checked=!next;void run('auto','',String(next))}} />
      </label>
      <p>{data.accounts.length<2?'添加第二个 Google 账号后可开启。':'额度用完或达到预留线时，优先切到剩余额度最多的可用账号，再尝试备用模型。'}</p>
      <details>
        <summary>账号与登录说明</summary>
        <p>新增登录仅供 Pilot 使用，凭据保存在系统钥匙串。切换不影响终端里的 agy。已有对话需切回原账号继续。</p>
      </details>
    {/if}
  {/if}
</div>
<style>
  .accounts{margin:4px 0 0 30px;font-size:11.5px;color:var(--dim);line-height:1.5}
  .line,button,label{display:flex;align-items:center;gap:7px}
  .line>:first-child{flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
  .line{margin:3px 0;flex-wrap:wrap}
  button{background:none;border:0;padding:1px 0;cursor:pointer;color:inherit;font:inherit;gap:5px}
  button:disabled{opacity:.5;cursor:default}
  button:hover,.primary,.badge{color:var(--accent)}
  .actions{display:flex;gap:0}
  .actions :global(.rfz){width:12px;height:12px}
  .actions button{width:26px;height:26px;padding:0;justify-content:center;border-radius:6px}
  .actions button:enabled:is(:hover,:focus-visible){background:var(--accent-soft);color:var(--accent)}
  .head svg{color:var(--faint);transform:rotate(-90deg)}
  .head svg.open{transform:none}
  small,.source,.reset,p,summary{font-size:10.5px}
  small,.reset,.bar{font-variant-numeric:tabular-nums}
  section{border-top:1px solid var(--border);padding:11px 0 13px;container-type:inline-size}
  .identity,.tools,.badge,.select{display:flex;align-items:center}
  .identity{gap:6px;margin-bottom:8px}
  .who{flex:1;min-width:0}
  .who>*{display:block;white-space:nowrap;text-overflow:ellipsis;overflow:hidden}
  b,label{color:var(--text);font-size:12px;font-weight:550}
  .source{margin-top:1px}
  .tools button{width:22px;height:22px;border-radius:5px;justify-content:center}
  .tools button:enabled:hover{background:var(--accent-soft)}
  .tools .delete:enabled:hover{color:var(--err)}
  .badge,.select{justify-content:center;font-size:11px;box-sizing:border-box;width:53px;height:23px;border-radius:6px}
  .badge{color:var(--ok);background:color-mix(in srgb,var(--ok) 8%,transparent);gap:4px}
  .badge:before{content:'';border-radius:50%;width:5px;height:5px;background:currentColor}
  .select{border:1px solid var(--border2);color:var(--text)}
  .select:enabled:hover{background:var(--rail);border-color:var(--faint)}
  .bar{display:grid;grid-template-columns:36px minmax(36px,1fr) 63px 105px;align-items:center;gap:6px;font-size:11px;margin-top:6px;--meter:var(--ok)}
  .bar.low{--meter:var(--warn)}
  .bar.critical{--meter:var(--err)}
  .left,.reset{text-align:right;white-space:nowrap}
  .left{color:var(--text);font-weight:500}
  .low .left{color:var(--meter)}
  i{display:block;background:var(--border);height:4px;border-radius:4px}
  i i{background:var(--meter)}
  @container (max-width:280px){
    .bar{grid-template-columns:36px 1fr 63px;row-gap:1px}
    .reset{grid-column:2/-1}
  }
  label{border-top:1px solid var(--border);padding-top:11px;justify-content:space-between;cursor:pointer}
  input{margin:0}
  label input{appearance:none;width:27px;height:16px;border-radius:10px;background:var(--border2);padding:2px;cursor:pointer}
  label input:checked{background:var(--ok)}
  label input:disabled{opacity:.55;cursor:default}
  label input:before{content:'';display:block;width:12px;height:12px;background:white;border-radius:50%;box-shadow:0 1px 2px #0002}
  label input:checked:before{transform:translateX(11px)}
  summary{cursor:pointer}
  form input{border:1px solid var(--border2);border-radius:5px;padding:4px;color:var(--text);background:var(--bg)}
  p{margin:5px 0}
  [role=alert],.danger{color:var(--err)}
</style>
