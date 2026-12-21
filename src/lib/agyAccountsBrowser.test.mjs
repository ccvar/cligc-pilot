import {test} from 'node:test';
import assert from 'node:assert/strict';
import {fileURLToPath} from 'node:url';
import {createServer} from 'vite';
import {svelte} from '@sveltejs/vite-plugin-svelte';
const {chromium,webkit} = await import(process.env.PLAYWRIGHT_MODULE || 'playwright');

for (const engine of [chromium,webkit]) test(engine.name()+' Google account list, rename, switching, reserve opt-in and removal', async t => {
  const server = await createServer({
    configFile:false, root:fileURLToPath(new URL('../../',import.meta.url)),
    server:{host:'127.0.0.1',port:0}, optimizeDeps:{exclude:['@tauri-apps/api/core']},
    plugins:[{
      name:'agy-fixture', enforce:'pre',
      resolveId(id) { if (id==='@tauri-apps/api/core') return '\0quota-ipc'; },
      load(id) {
        if (id==='\0quota-ipc') return `
          const row = (id,email,used) => ({id,email,name:'',error:'',updated:Math.floor(Date.now()/1000),windows:
            ['每周','5 小时'].map(label=>({label,group:'gemini',used:id==='local'?(label==='每周'?33:21):used,reset:Math.floor(Date.now()/1000)+(label==='每周'?540000:9000)}))});
          const data={active:'local',auto_switch:false,accounts:[row('local','alphadev@example.org',96)]};
          export async function invoke(cmd,{action,id,value}) {
            if(cmd!=='agy_accounts') throw Error(cmd);
            if(action==='add'&&window.failLogin) throw Error('agy 需要在终端继续确认');
            if(action==='add'||action==='add_terminal') data.accounts.push(row('other','albert@example.org',12));
            if(action==='select') data.active=id;
            if(action==='rename') data.accounts.find(a=>a.id===id).name=value;
            if(action==='remove') {data.accounts=data.accounts.filter(a=>a.id!==id);data.auto_switch=false}
            if(action==='auto') data.auto_switch=value==='true';
            return structuredClone(data);
          }`;
      },
      configureServer(v) {
        v.middlewares.use(async (req,res,next)=>{
          if(req.url!=='/__quota') return next();
          res.setHeader('Content-Type','text/html');
          res.end(await v.transformIndexHtml(req.url,`<!doctype html><style>
            :root{--rail:#f9f9f7;--bg:white;--text:#292521;--accent:#33302a;--ok:#12805c;--warn:#b45309;--accent-soft:#edece7;--dim:#716e68;--border:#ebeae5;--border2:#dad9d3;--err:#c33;--faint:#aaa}
            body{margin:0;font-family:system-ui}aside{background:var(--bg);width:370px;height:100vh;display:flex;flex-direction:column;justify-content:flex-start}
          </style><aside><div style="height:50px"></div><div id="root" style="position:relative;border-top:1px solid var(--border);display:block;padding-right:12px"></div></aside><script type="module">
            import {mount} from 'svelte';
            import Accounts from '/src/lib/components/settings/AgyAccounts.svelte';
            mount(Accounts,{target:document.querySelector('#root')});
          </script>`));
        });
      }
    },svelte({configFile:false})]
  });
  t.after(()=>server.close());
  await server.listen();
  const browser=await engine.launch({headless:true});
  t.after(()=>browser.close());
  const page=await browser.newPage({userAgent:'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)',viewport:{width:390,height:710}});
  page.setDefaultTimeout(5000);
  await page.goto('http://127.0.0.1:'+server.httpServer.address().port+'/__quota');
  const button=name=>page.getByRole('button',{name,exact:true});
  await button('账号').click();
  await page.getByText('al***ev@example.org').waitFor();
  const toggle=page.getByRole('checkbox');
  assert.equal(await toggle.isDisabled(),true);
  await page.evaluate(()=>{window.failLogin=true});
  for (const label of ['刷新账号和额度','终端登录','添加 Google 账号']) {
    const control=button(label);
    assert.equal(await control.locator('svg').count(),1);
    assert.equal((await control.innerText()).trim(),'');
    assert.ok(await control.getAttribute('data-tip'));
  }
  await button('刷新账号和额度').click();
  await button('添加 Google 账号').click();
  await page.getByRole('alert').waitFor();
  assert.equal(await page.locator('section').count(),1);
  await button('终端登录').click();
  await page.getByRole('alert').waitFor({state:'hidden'});
  const other=page.locator('section').last();
  await other.getByText('al***rt@example.org').waitFor();
  assert.equal(await page.getByText('al***ev@example.org').count(),1);
  assert.equal(await page.locator('section .bar span').first().innerText(),'5 小时');
  await page.screenshot({path:'/tmp/pilot-accounts-'+engine.name()+'.png'});
  for(const width of [370,330,290]) {
    await page.locator('aside').evaluate((el,w)=>el.style.width=w+'px',width);
    assert.ok(await page.locator('.accounts,section,.bar,.identity').evaluateAll(els=>els.every(el=>el.scrollWidth<=el.clientWidth+1)));
  }
  await other.getByRole('button',{name:'备注'}).click();
  await page.getByLabel('账号备注').fill('Work');
  await button('保存').click();
  await button('切换').click();
  await other.getByText('使用中').waitFor();
  assert.equal(await other.getByText('剩余 88%').count(),2);
  assert.equal(await other.getByRole('button',{name:'移除'}).count(),0);
  await toggle.click();
  await page.locator('input:checked').waitFor();
  await page.screenshot({path:'/tmp/pilot-agy-accounts.png'});
  await button('切换').click();
  await button('移除').click();
  await button('确认移除').click();
  await button('账号 (1)').waitFor();
  assert.equal(await toggle.isChecked(),false);
});
