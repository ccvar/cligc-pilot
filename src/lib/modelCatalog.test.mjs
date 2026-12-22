import {test} from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
import ts from 'typescript';
import { apiEffortValue, apiReasoningLevels, normalizeApiEffort } from './apiReasoning.ts';
import { appSource, asScript, read } from './testing/appSource.mjs';
import bundled from './models.json' with { type: 'json' };

const page=appSource();
const models=read('lib/state/models.ts');
const fx=fs.readFileSync(new URL('./ModelFx.svelte',import.meta.url),'utf8');
// 档位表在 effortStops.ts（对话框的模型面板和站点运营的模型菜单共用）
const es=read('lib/effortStops.ts');
const stopsOf=(value,protocol,codex=[])=>{ const [brain,...m]=value.split('::');
  return JSON.parse(evaluate(es,'export type Stop','/** 档位存的值','stopsFor(brain,model,protocol).map(s=>({v:s.v,l:s.l}))',
    {brain,model:m.join('::'),protocol,apiReasoningLevels,catalog:{codex}})); };
function evaluate(source,start,end,expression,context={}) {
  const from=source.indexOf(start),to=source.indexOf(end,from);
  assert.ok(from>=0&&to>from);
  return vm.runInNewContext(ts.transpileModule(asScript(source.slice(from,to))+`\nJSON.stringify(${expression})`,
    {compilerOptions:{target:ts.ScriptTarget.ES2022}}).outputText,context);
}
test('new presets use exact model IDs and preserve legacy choices',()=>{
  const lists={claude:bundled.claude.map(m=>({value:m.id,label:m.label})),
    codex:JSON.parse(evaluate(models,'const CODEX_MODELS =','// Grok（订阅通道）','CODEX_MODELS'))};
  for(const [family,id,label] of [['claude','claude-opus-5-6','Opus 5.6'],['claude','claude-sonnet-5-6','Sonnet 5.6'],
    ['claude','claude-opus-5-5','Opus 5.5'],['claude','claude-sonnet-5','Sonnet 5'],
    ['codex','gpt-6-sol','GPT-6 Sol'],['codex','gpt-6-luna','GPT-6 Luna']]) {
    assert.equal(lists[family].find(m=>m.value===id)?.label,label);
    assert.equal(lists[family].filter(m=>m.value===id).length,1);
  }
  assert.ok(lists.claude.some(m=>m.value==='claude-opus-5'));
  assert.ok(lists.codex.some(m=>m.value==='gpt-5.6-sol'));
  assert.equal(lists.codex[0].value,'');
  assert.match(page,/return b === 'claude' \? 'claude-sonnet-5' : ''/);
});
test('Grok 4.7 is selectable without changing existing or default models',()=>{
  const grok=JSON.parse(evaluate(models,'const GROK_MODELS =','function modelOptsFor','GROK_MODELS'));
  assert.equal(grok.find(m=>m.value==='grok-4.7')?.label,'Grok 4.7');
  assert.ok(grok.some(m=>m.value==='grok-4.6'));
  assert.equal(grok[0].value,'');
});
test('GPT-6 Codex effort levels follow subscription capabilities, Luna excludes ultra',()=>{
  for(const [model,expected] of [['gpt-6-sol',['','low','medium','high','xhigh','max','ultra']],
    ['gpt-6-luna',['','low','medium','high','xhigh','max']]]) {
    const stops=stopsOf('codex::'+model).map(s=>s.v);
    assert.deepEqual(stops,expected);
  }
});
test('fast mode is offered only for models the catalog marks',()=>{
  const fast=bundled.claude.filter(m=>m.fast).map(m=>m.id);
  // Opus 5.6 官方还没开放，Opus 4.8 已下线
  assert.deepEqual(fast.sort(),['claude-opus-5','claude-opus-5-5']);
  assert.match(models,/fastable = \(m: string\) => catalog\.claude\.some/);
  assert.match(fx,/fastable = \$derived\(.*catalog\.claude\.some/);
});
test('Codex effort levels follow the local model list when it has the model',()=>{
  const codex=[{id:'gpt-7',efforts:['low','medium','high','max','persistent']}];
  assert.deepEqual(stopsOf('codex::gpt-7',undefined,codex).map(s=>s.v),['','low','medium','high','max']);
  assert.deepEqual(stopsOf('codex::gpt-7').map(s=>s.v),['','low','medium','high']);
});
test('Luna displays max for a retained Sol ultra setting instead of falsely showing automatic',()=>{
  const state=JSON.parse(evaluate(fx,'  const effectiveEffort =','  /** 拖动中的',
    '({effectiveEffort,idx})',{brain:'codex',model:'gpt-6-luna',effort:'ultra',apiModel:false,
      stops:[{v:''},{v:'max'}],$derived:v=>v}));
  assert.deepEqual(state,{effectiveEffort:'max',idx:1});
});
test('API controls use protocol metadata rather than copying CLI effort tiers',()=>{
  for(const model of ['claude-opus-5-6','claude-sonnet-5-6','claude-opus-5-5','claude-fable-5-1','claude-sonnet-5-5']) {
    const value='api:claude-test::'+model;
    const stops=stopsOf(value,'anthropic_messages');
    assert.deepEqual(stops.map(s=>s.v),['','low','medium','high','xhigh','max']);
    assert.equal(stops[0].l,'默认');
    assert.equal(stops.at(-1).l,'最大');
  }
  for(const protocol of ['openai_chat','openai_responses']) {
    const value='api:openai-test::gpt-6-sol';
    const stops=stopsOf(value,protocol).map(s=>s.v);
    assert.deepEqual(stops,['',...apiReasoningLevels(protocol,'gpt-6-sol')]);
    assert.ok(!stops.includes('ultra'));
  }
  assert.match(page,/apiProtocol: apiProfile\(b\)\?\.protocol/);
  assert.match(page,/apiProtocol: apiProfile\(cur\)\?\.protocol/);
});
test('invalid retained API effort displays a pending-adjustment state',()=>{
  const state=JSON.parse(evaluate(fx,'  const effectiveEffort =','  /** 拖动中的',
    '({effectiveEffort,unsupportedApiEffort,idx})',{apiModel:true,apiProtocol:'anthropic_messages',
      model:'claude-sonnet-5-5',effort:'api:ultra',apiEffortValue,normalizeApiEffort,stops:[{v:''},{v:'high'}],$derived:v=>v}));
  assert.deepEqual(state,{effectiveEffort:'',unsupportedApiEffort:true,idx:0});
});

