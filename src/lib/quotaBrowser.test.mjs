import {test} from 'node:test';
import assert from 'node:assert/strict';
import {fileURLToPath} from 'node:url';
import {createServer} from 'vite';
import {svelte} from '@sveltejs/vite-plugin-svelte';
const {chromium} = await import(process.env.PLAYWRIGHT_MODULE || 'playwright');

test('subscription rings and model labels use shared windows, never token counts', async t => {
  const server = await createServer({
    configFile:false, root:fileURLToPath(new URL('../../',import.meta.url)),
    server:{host:'127.0.0.1',port:0}, optimizeDeps:{exclude:['@tauri-apps/api/core']},
    plugins:[{
      name:'quota-fixture', enforce:'pre',
      resolveId(id) { if (id==='@tauri-apps/api/core') return '\0quota-ipc'; },
      load(id) {
        if (id==='\0quota-ipc') return `
          export async function invoke(cmd,args) {
            if (cmd==='usage_stats') return {window_a:{grok:1250}};

            const updated = Math.floor(Date.now()/1000);
            const row = (group,label,used) => ({group,label,used,reset:updated+7200});
            if(cmd==='agy_accounts' && args.action==='other_cached') return {accounts:[]};
            if(cmd==='agy_accounts' && args.action==='other_usage') {
              return {accounts:window.single ? [] : [{id:'extra',email:window.swapped?'alphadev@example.org':'alphatest@example.org',name:'',updated,error:'',
                windows:[row('gemini','每周',77),row('gemini','5 小时',12),row('third','每周',56)]}]};
            }
            if (cmd!=='subscription_usage') throw Error(cmd);
            return [
              {brain:'claude',updated,windows:[row('claude','5 小时',0),row('claude','每周',15)]},
              {brain:'codex',updated,windows:[row('codex','5 小时',args.force?92:83),row('codex','每周',44)]},
              {brain:'antigravity',account:window.swapped?'alphatest@example.org':'alphadev@example.org',updated,windows:[row('gemini','每周',4.03),row('gemini','5 小时',0),row('third','每周',99)]}
            ];
          }`;
      },
      configureServer(v) {
        v.middlewares.use(async (req,res,next)=>{
          if(req.url!=='/__quota') return next();
          res.setHeader('Content-Type','text/html');
          res.end(await v.transformIndexHtml(req.url,`<!doctype html><style>
            :root{--rail:#f9f9f7;--bg:white;--text:#292521;--accent:#087f5b;--accent-soft:#e7f6ef;--dim:#716e68;--border:#ebeae5;--border2:#dad9d3;--err:#c33;--faint:#aaa}
            body{margin:0;font-family:system-ui}aside{background:var(--rail);width:240px;height:100vh;display:flex;flex-direction:column;justify-content:flex-end}
          </style><aside><div style="height:50px"></div><div id="root" style="position:relative;border-top:1px solid var(--border);display:flex;justify-content:flex-end"></div></aside><script type="module">
            import {mount} from 'svelte';
            import Quota from '/src/lib/SubscriptionQuota.svelte';
            import {modelQuota} from '/src/lib/quota.svelte.ts';
            window.label=modelQuota; mount(Quota,{target:document.querySelector('#root'),props:{current:'claude::opus'}});
          </script>`));
        });
      }
    },svelte({configFile:false})]
  });
  t.after(()=>server.close());
  await server.listen();
  const browser=await chromium.launch({headless:true});
  t.after(()=>browser.close());
  const page=await browser.newPage({viewport:{width:390,height:710}});
  page.setDefaultTimeout(5000);
  await page.goto('http://127.0.0.1:'+server.httpServer.address().port+'/__quota');
  // 圆环跟着当前模型（Claude 每周 15%），别家快用完的放提示和小圆点里（第三方模型 99% → 红点）
  await page.locator('[data-tip*="15%"]').waitFor();
  const tip = await page.getByRole('button',{name:/AI 订阅用量/}).getAttribute('data-tip');
  assert.match(tip,/^Claude（当前模型）· 每周已用 15%/);
  assert.match(tip,/第三方模型 每周已用 99%/);
  assert.match(tip,/Codex 5 小时已用 83%/);
  assert.equal(await page.locator('.dot').evaluate(e=>getComputedStyle(e).backgroundColor),'rgb(204, 51, 51)');
  await page.getByRole('button',{name:/AI 订阅用量/}).click();
  await page.getByText('83%',{exact:true}).waitFor();
  assert.deepEqual(await page.evaluate(()=>['claude::opus','codex::gpt','antigravity::gemini-4-neon','api:x::gpt','grok::grok'].map(window.label)),['剩余 85%','剩余 17%','剩余 96%','','']);
  await page.getByText('al***ev@example.org').waitFor();
  await page.getByText('al***st@example.org').waitFor();
  assert.equal(await page.getByText('使用中').count(),1);
  assert.equal(await page.locator('.additional').count(),1);
  await page.getByText('77%',{exact:true}).waitFor();
  assert.equal(await page.evaluate(()=>window.label('antigravity::gemini-4-neon')),'剩余 96%');
  await page.screenshot({path:'/tmp/pilot-quota-preview.png'});
  await page.getByRole('button',{name:'刷新'}).click();
  await page.getByText('92%',{exact:true}).waitFor();
  await page.locator('summary').last().click();
  await page.getByText('56%',{exact:true}).waitFor();
  await page.evaluate(()=>{window.swapped=true;window.dispatchEvent(new Event('agychange'))});
  await page.locator('.additional').getByText('al***ev@example.org').waitFor();
  assert.equal(await page.locator('.name:has(.active) .email').innerText(),'al***st@example.org');
  await page.evaluate(()=>{window.single=true;window.dispatchEvent(new Event('agychange'))});
  await page.getByText('99%',{exact:true}).waitFor();
  assert.equal(await page.locator('.additional').count(),0);
  await page.keyboard.press('Escape');
  assert.equal(await page.locator('.detail').count(),0);
});
