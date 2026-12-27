import { test } from 'node:test';
import assert from 'node:assert/strict';
import { buildMasker } from './domainMask.ts';
import { mask } from './mask.ts';

const m = buildMasker([
  { name: 'bbvar.com', domain: 'bbvar.com', repo: 'ccvar/bbvar', local_dir: '/Users/x/work/bbvar.com' },
  { name: 'htxneo', domain: 'htxneo.com', repo: 'ccvar/htxneo.com', local_dir: '' },
  { name: '币圈导航', domain: 'crnav.co.uk', repo: '', local_dir: '' },
  { name: 'cligc.com', domain: 'cligc.com', repo: 'ccvar/cligc_web', local_dir: '' },
], mask);

test('domains, site names and repos are masked wherever they appear', () => {
  for (const [a, b] of [
    ['bbvar.com', 'b***r.com'], ['https://www.BBVAR.com/zh/fees?x=1', 'https://www.B***R.com/zh/fees?x=1'],
    ['cms.bbvar.com', 'c***r.com'], ['bbvar.pages.dev', 'b***r.pages.dev'], ['crnav.co.uk', 'c***v.co.uk'],
    ['ccvar/bbvar', 'c***r/b***r'], ['ccvar/htxneo.com', 'c***r/h***o.com'], ['ccvar 提交：改首页', 'c***r 提交：改首页'], ['htxneo', 'h***o'], ['币圈导航', '币***航'],
    ['bbvar.com、htxneo.com 等 3 个站点', 'b***r.com、h***o.com 等 3 个站点'], ['/work/bbvar.com/src', '/work/b***r.com/src'],
    ['stranger-site.io', 's***e.io'], ['ab.com', 'a***.com'], ['me@bbvar.com', 'm***@b***r.com'],
  ]) assert.equal(m(a), b);
});

test('ordinary text, files, versions and public services stay readable', () => {
  for (const s of ['近 28 天', 'src/pages/index.astro', 'package.json', 'README.md', '0.6.78', 'Cligc Pilot', 'chatgpt.com', 'www.google.com', 'Cloudflare Pages', '69,272', '↑47.2%']) assert.equal(m(s), s);
});

test('masking twice changes nothing more, and an empty site list still masks domains', () => {
  for (const s of ['https://bbvar.com/a', 'ccvar/bbvar', 'htxneo · me@bbvar.com', 'bbvar.pages.dev']) assert.equal(m(m(s)), m(s));
  assert.equal(buildMasker([], mask)('bbvar.com'), 'b***r.com');
});
