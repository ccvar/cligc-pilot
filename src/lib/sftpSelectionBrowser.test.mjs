import { test } from 'node:test';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { createServer } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

const { chromium, webkit } = await import(process.env.PLAYWRIGHT_MODULE || 'playwright');

// Mount the actual tree and context menu. Only the in-memory fixture sees removal requests.
test('remote keyboard selection, copy, paste, rename and confirmed deletion', async t => {
  const root = fileURLToPath(new URL('../../', import.meta.url));
  const server = await createServer({
    root, configFile: false, server: { host: '127.0.0.1', port: 0 },
    resolve: { alias: { $lib: root + 'src/lib' } },
    plugins: [{
      name: 'mock-sftp', enforce: 'pre',
      resolveId(id, importer) {
        if (id.startsWith('@tauri-apps/') || (importer?.endsWith('sftp.svelte.ts') &&
          ['./env', './app.svelte.js', './editor.svelte.js', './workbench.svelte.js'].includes(id)) ||
          id.endsWith('/workbench.svelte.js') || id.endsWith('/state/env')) return '\0mock-remote';
      },
      load(id) {
        if (id !== '\0mock-remote') return;
        return `
          export const workbench={wb:{filesW:380},termState:{}}, app={}, isMac=true, pilotWindowLabel='test';
          export const missingSshCredential=()=>false, repairActiveSshCredential=null, bytesToB64=null, sftpEdit=null;
          export const Channel=null,open=null,save=null,revealItemInDir=null;
          window.renames=[]; window.copies=[]; window.calls=[]; window.prompts=[]; window.errors=[];
          export const say=(msg,kind)=>{if(kind==='err')window.errors.push(msg)};
          export const confirmDialog=async msg=>{window.prompts.push(msg);return window.approve};
          export async function invoke(cmd,args) {
            if(cmd==='sftp_home') return '/test';
            if(cmd==='sftp_list') return (args.path==='/test'?['a','b','c','folder','link']:['child.txt'])
              .filter(name=>!window.calls.some(c=>c.path===args.path+'/'+name && name!=='b'))
              .map(name=>({name,dir:['folder','link'].includes(name),link:name==='link',size:1,mtime:1,perms:''}));
            if(cmd==='sftp_rename') {window.renames.push(args);return;}
            if(cmd==='sftp_copy') {window.copies.push(args);return;}
            if(cmd!=='sftp_remove') throw Error(cmd);
            window.calls.push(args);
            if(args.path==='/test/b') throw Error('denied');
          }`;
      },
      configureServer(server) {
        server.middlewares.use(async (req,res,next) => {
          if (req.url !== '/__selection') return next();
          res.setHeader('Content-Type','text/html');
          res.end(await server.transformIndexHtml(req.url, `<!doctype html><div id="root" style="height:600px"></div>
            <script type="module">
              import {mount} from 'svelte';
              import Panel from '/src/lib/components/remote/SftpPanel.svelte';
              import Menu from '/src/lib/components/remote/SftpContextMenu.svelte';
              mount(Panel,{target:document.querySelector('#root'),props:{connId:'mock'}});
              mount(Menu,{target:document.body});
            </script>`));
        });
      }
    }, svelte({configFile:false})],
  });
  t.after(() => server.close());
  await server.listen();
  const browser = await (process.env.PLAYWRIGHT_BROWSER === "webkit" ? webkit : chromium).launch({headless:true});
  t.after(() => browser.close());
  const page = await browser.newPage();
  page.setDefaultTimeout(6000);
  page.on('pageerror', err => console.error(err.message));
  await page.goto('http://127.0.0.1:'+server.httpServer.address().port+'/__selection');
  const click = (name, ...modifiers) => page.getByText(name,{exact:true}).click({modifiers});
  const selected = () => page.locator('[aria-selected=true] .fname-t').allTextContents();
  await click('a');
  await click('b','Meta');
  await page.keyboard.press('Enter');
  assert.equal(await page.locator('.file-rename input').count(),0);
  await page.keyboard.press('Meta+c');
  await page.keyboard.press('Meta+v');
  await page.waitForFunction(()=>window.copies.length===2);
  assert.deepEqual(await page.evaluate(()=>window.copies.map(c=>c.to)),['/test/a 副本','/test/b 副本']);
  await click('folder');
  await page.keyboard.press('Enter');
  const rename = page.locator('.file-rename input');
  await rename.waitFor();
  assert.equal(await rename.evaluate(el=>el.value.slice(el.selectionStart,el.selectionEnd)),'folder');
  await rename.fill('cancelled');
  await page.keyboard.press('Escape');
  assert.deepEqual(await page.evaluate(()=>window.renames),[]);
  await page.keyboard.press('Control+v');
  await page.waitForFunction(()=>window.copies.length===4);
  assert.deepEqual(await page.evaluate(()=>window.copies.slice(2).map(c=>c.to)),['/test/folder/a','/test/folder/b']);
  await page.keyboard.press('Control+a');
  assert.equal((await selected()).length,5);
  await page.keyboard.press('Escape');
  assert.deepEqual(await selected(),[]);
  await click('c');
  await click('a','Shift');
  assert.deepEqual(await selected(),['a','b','c']);
  await click('b','Control');
  assert.deepEqual(await selected(),['a','c']);
  await click('b','Meta');
  await page.getByText('a',{exact:true}).click({button:'right'});
  await page.getByRole('menuitem',{name:'删除选中的 3 项…'}).click();
  assert.deepEqual(await page.evaluate(()=>window.calls),[]);
  assert.deepEqual(await selected(),['a','b','c']);
  await page.getByRole('button',{name:'展开',exact:true}).click();
  await click('child.txt');
  await page.keyboard.press('Enter');
  await rename.waitFor();
  assert.equal(await rename.evaluate(el=>el.value.slice(el.selectionStart,el.selectionEnd)),'child');
  await page.keyboard.press('Escape');
  await click('a');
  await click('child.txt','Shift');
  await page.getByRole('button',{name:'展开',exact:true}).click();
  assert.deepEqual(await selected(),['a','b','c','folder']);
  await page.getByRole('button',{name:'展开',exact:true}).click();
  await click('a');
  await click('link','Shift');
  assert.equal((await selected()).length,6);
  await page.keyboard.press('Control+c');
  await page.keyboard.press('Control+v');
  await page.waitForFunction(()=>window.copies.length===9);
  assert.deepEqual(await page.evaluate(()=>window.copies.slice(4).map(c=>c.from)),['/test/a','/test/b','/test/c','/test/folder','/test/link']);
  await page.evaluate(()=>window.approve=true);
  await page.keyboard.press('Delete');
  await page.waitForFunction(()=>window.errors.length>0);
  const { calls, prompts, errors } = await page.evaluate(()=>({calls, prompts, errors}));
  assert.equal(prompts.length,2);
  assert.match(prompts[1],/全部内容/);
  assert.deepEqual(calls, ['a','b','c','folder','link'].map(name=>({connId:'mock',path:'/test/'+name,dir:name==='folder'})));
  assert.match(errors[0],/b.*denied/);
  assert.deepEqual(await selected(),['b']);
  await click('b');
  await page.keyboard.press('Enter');
  await rename.fill('new.txt');
  await page.keyboard.press('Enter');
  await page.waitForFunction(()=>window.renames.length===1);
  assert.deepEqual(await page.evaluate(()=>window.renames),[{connId:'mock',from:'/test/b',to:'/test/new.txt'}]);
});
