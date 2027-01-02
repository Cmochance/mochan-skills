import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  validateMakefileRecipes,
  validateOrcaPlugins,
  validateTrackedHygiene,
} from '../scripts/check-skills.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

function makeTempRepo() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'orca-plugins-check-'));
}

function writeValidPlugin(repoRoot, subName = 'demo') {
  const pluginDir = path.join(repoRoot, 'orca-plugins', subName, 'plugin');
  fs.mkdirSync(path.join(pluginDir, 'src'), { recursive: true });
  fs.mkdirSync(path.join(pluginDir, 'fonts'), { recursive: true });
  fs.writeFileSync(path.join(pluginDir, 'src', 'worker.mjs'), 'export default function activate() {}\n');
  const realFont = path.join(REPO_ROOT, 'orca-plugins', 'mochan-bar', 'plugin', 'fonts', 'provider-icons.woff');
  fs.copyFileSync(realFont, path.join(pluginDir, 'fonts', 'provider-icons.woff'));
  const manifest = {
    manifestVersion: 2,
    execution: 'trusted-worker',
    id: subName,
    name: 'Demo',
    version: '0.1.0',
    engines: { orca: '>=1.4.300' },
    pluginApi: 1,
    main: 'src/worker.mjs',
    capabilities: [{ kind: 'settings:own' }],
    contributes: {
      fonts: [
        {
          family: 'DemoIcons',
          faces: [{ path: 'fonts/provider-icons.woff', weight: '400', style: 'normal' }],
        },
      ],
      statusBarItems: [
        { id: 'item1', text: '\ue900 100%', tooltip: 'Demo tooltip', alignment: 'left' },
      ],
    },
  };
  fs.writeFileSync(path.join(pluginDir, 'orca-plugin.json'), JSON.stringify(manifest, null, 2));
  return pluginDir;
}

test('provider-icons.woff exists with valid WOFF1 TrueType magic and < 64 KB', () => {
  const fontPath = path.join(REPO_ROOT, 'orca-plugins', 'mochan-bar', 'plugin', 'fonts', 'provider-icons.woff');
  assert.equal(fs.existsSync(fontPath), true, 'provider-icons.woff must exist');
  const buf = fs.readFileSync(fontPath);
  assert.ok(buf.length > 64 && buf.length < 64 * 1024, `unexpected font size ${buf.length}`);
  assert.equal(buf.subarray(0, 4).toString('ascii'), 'wOFF');
  assert.deepEqual([...buf.subarray(4, 8)], [0x00, 0x01, 0x00, 0x00]);
});

test('validateOrcaPlugins discovers exactly mochan-bar and update-advisor without Orca CLI on Linux', () => {
  let cliCalls = 0;
  const report = validateOrcaPlugins(REPO_ROOT, {
    platform: 'linux',
    env: {},
    spawnSyncImpl: () => {
      cliCalls += 1;
      return { status: 0, stdout: '{"valid":true,"errors":[]}', stderr: '' };
    },
  });
  assert.equal(cliCalls, 0, 'linux without ORCA_CLI_COMMAND must not invoke external CLI');
  assert.equal(report.results.length, 2, `must discover exactly 2 plugins (mochan-bar & update-advisor), got ${JSON.stringify(report.results.map(r => r.rel))}`);
  const mochanBarEntry = report.results.find((r) => r.rel.includes('mochan-bar'));
  assert.ok(mochanBarEntry, 'mochan-bar entry must be present');
  assert.equal(mochanBarEntry.ok, true, `unexpected errors: ${JSON.stringify(mochanBarEntry.errors)}`);
  const updateAdvisorEntry = report.results.find((r) => r.rel.includes('update-advisor'));
  assert.ok(updateAdvisorEntry, 'update-advisor entry must be present');
  assert.equal(updateAdvisorEntry.ok, true, `unexpected errors: ${JSON.stringify(updateAdvisorEntry.errors)}`);
  for (const retired of ['agents-sync', 'quota-bar', 'linear-issues', 'host-bridge']) {
    assert.equal(
      report.results.find((r) => r.rel.includes(retired)),
      undefined,
      `${retired} must no longer be a standalone Orca plugin`,
    );
  }
});

test('validateOrcaPlugins fails when explicit ORCA_CLI_COMMAND reports exit 2 or valid=false', () => {
  const tmp = makeTempRepo();
  try {
    writeValidPlugin(tmp, 'demo');
    const fakeCli = path.join(tmp, 'fake-orca');
    fs.writeFileSync(fakeCli, '#!/bin/sh\nexit 2\n');
    fs.chmodSync(fakeCli, 0o755);

    const resExit2 = validateOrcaPlugins(tmp, {
      platform: 'linux',
      env: { ORCA_CLI_COMMAND: fakeCli },
      spawnSyncImpl: () => ({
        status: 2,
        stdout: JSON.stringify({ valid: false, errors: ['bad manifest'] }),
        stderr: '',
      }),
    });
    assert.equal(resExit2.results.length, 1);
    assert.equal(resExit2.results[0].ok, false);
    assert.ok(resExit2.results[0].errors.some((e) => e.includes('orca plugin validate')));

    const resInvalidJson = validateOrcaPlugins(tmp, {
      platform: 'linux',
      env: { ORCA_CLI_COMMAND: fakeCli },
      spawnSyncImpl: () => ({
        status: 0,
        stdout: JSON.stringify({ valid: false, errors: ['schema error'] }),
        stderr: '',
      }),
    });
    assert.equal(resInvalidJson.results[0].ok, false);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('validateOrcaPlugins rejects broken JSON, reserved orca- prefix, bad font magic, and path traversal', () => {
  const tmp = makeTempRepo();
  try {
    // 1. Broken JSON
    const brokenDir = path.join(tmp, 'orca-plugins', 'broken', 'plugin');
    fs.mkdirSync(brokenDir, { recursive: true });
    fs.writeFileSync(path.join(brokenDir, 'orca-plugin.json'), '{not-json');

    // 2. Reserved orca- prefix
    const reservedDir = writeValidPlugin(tmp, 'reserved');
    const reservedManifestPath = path.join(reservedDir, 'orca-plugin.json');
    const reservedManifest = JSON.parse(fs.readFileSync(reservedManifestPath, 'utf8'));
    reservedManifest.id = 'orca-foo';
    fs.writeFileSync(reservedManifestPath, JSON.stringify(reservedManifest, null, 2));

    // 3. Bad font magic
    const badFontDir = writeValidPlugin(tmp, 'badfont');
    fs.writeFileSync(path.join(badFontDir, 'fonts', 'provider-icons.woff'), Buffer.from('NOTAFONT1234'));

    // 4. Path traversal in main
    const travDir = writeValidPlugin(tmp, 'traversal');
    fs.writeFileSync(path.join(tmp, 'orca-plugins', 'traversal', 'outside.mjs'), 'export default () => {}\n');
    const travManifestPath = path.join(travDir, 'orca-plugin.json');
    const travManifest = JSON.parse(fs.readFileSync(travManifestPath, 'utf8'));
    travManifest.main = '../outside.mjs';
    fs.writeFileSync(travManifestPath, JSON.stringify(travManifest, null, 2));

    // 5. Path traversal in panels[0].entry
    const panelTravDir = writeValidPlugin(tmp, 'paneltrav');
    fs.writeFileSync(path.join(tmp, 'orca-plugins', 'paneltrav', 'outside.html'), '<html></html>\n');
    const panelTravManifestPath = path.join(panelTravDir, 'orca-plugin.json');
    const panelTravManifest = JSON.parse(fs.readFileSync(panelTravManifestPath, 'utf8'));
    panelTravManifest.contributes.panels = [
      { id: 'bad-panel', title: 'Bad Panel', ui: 'html', entry: '../outside.html' },
    ];
    fs.writeFileSync(panelTravManifestPath, JSON.stringify(panelTravManifest, null, 2));

    const report = validateOrcaPlugins(tmp, {
      platform: 'linux',
      env: {},
      spawnSyncImpl: () => {
        throw new Error('must not call spawnSync on linux without ORCA_CLI_COMMAND');
      },
    });
    assert.equal(report.results.length, 5);
    for (const r of report.results) {
      assert.equal(r.ok, false, `expected failure for ${r.rel}`);
      assert.ok(r.errors.length > 0, `expected non-empty errors for ${r.rel}`);
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('validateOrcaPlugins rejects reserved orca-* legacy id without allowlist exception', () => {
  const tmp = makeTempRepo();
  try {
    const pluginDir = writeValidPlugin(tmp, 'legacy-bar');
    const manifestPath = path.join(pluginDir, 'orca-plugin.json');
    const manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
    const legacyReservedId = ['orca', 'bar'].join('-');
    manifest.id = legacyReservedId;
    fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2));

    const report = validateOrcaPlugins(tmp, {
      platform: 'linux',
      env: {},
      spawnSyncImpl: () => {
        throw new Error('must not call spawnSync on linux without ORCA_CLI_COMMAND');
      },
    });
    assert.equal(report.results.length, 1);
    assert.equal(report.results[0].ok, false, `reserved id ${legacyReservedId} must be rejected`);
    assert.ok(
      report.results[0].errors.some((e) => e.includes("must not start with reserved 'orca-' prefix")),
      `expected reserved prefix error, got: ${JSON.stringify(report.results[0].errors)}`,
    );
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('mochan-bar plugin and quota-bar Rust popover ship the exact same embedded font', () => {
  const rs = fs.readFileSync(path.join(REPO_ROOT, 'orca-plugins/quota-bar/rust/src/icon_font_data.rs'), 'utf8');
  const encoded = rs.match(/PROVIDER_ICONS_WOFF_BASE64: &str = "([A-Za-z0-9+/=]+)";/);
  assert.ok(encoded);
  assert.deepEqual(
    Buffer.from(encoded[1], 'base64'),
    fs.readFileSync(path.join(REPO_ROOT, 'orca-plugins/mochan-bar/plugin/fonts/provider-icons.woff')),
  );
});

function extractRustRawString(source, marker) {
  const idx = source.indexOf(marker);
  assert.ok(idx >= 0, `missing marker ${marker}`);
  const after = source.slice(idx + marker.length);
  const match = after.match(/r(#+)"([\s\S]*?)"\1/);
  assert.ok(match, `missing raw string after ${marker}`);
  return match[2];
}

function assemblePopoverHtmlFromRustSources(repoRoot) {
  const base = path.join(repoRoot, 'orca-plugins/quota-bar/rust/src');
  const htmlRs = fs.readFileSync(path.join(base, 'popover_html.rs'), 'utf8');
  const viewsRs = fs.readFileSync(path.join(base, 'popover_views.rs'), 'utf8');
  const fontRs = fs.readFileSync(path.join(base, 'icon_font_data.rs'), 'utf8');
  assert.doesNotMatch(htmlRs, /<select\b|innerHTML/i);
  assert.doesNotMatch(viewsRs, /<select\b|innerHTML/i);
  const template = extractRustRawString(htmlRs, 'pub fn popover_html() -> String');
  const extraCss = extractRustRawString(viewsRs, 'pub const POPOVER_EXTRA_CSS: &str =');
  const viewsJs = extractRustRawString(viewsRs, 'pub const POPOVER_VIEWS_JS: &str =');
  const woffMatch = fontRs.match(/PROVIDER_ICONS_WOFF_BASE64: &str = "([A-Za-z0-9+/=]+)";/);
  assert.ok(woffMatch);
  const html = template
    .replace('/*__POPOVER_EXTRA_CSS__*/', () => extraCss)
    .replace('/*__POPOVER_VIEWS_JS__*/', () => viewsJs)
    .replace('__WOFF__', () => woffMatch[1]);
  assert.doesNotMatch(html, /__POPOVER_|__WOFF__/);
  assert.equal((html.match(/<script nonce="quota">/g) || []).length, 1);
  assert.match(html, /Content-Security-Policy/);
  return { html, combinedSource: `${htmlRs}\n${viewsRs}` };
}

test('embedded quota card uses the native bridge without parsing account labels as HTML', async () => {
  const { runInNewContext } = await import('node:vm');
  const { html, combinedSource: source } = assemblePopoverHtmlFromRustSources(REPO_ROOT);
  const [, script] = html.match(/<script nonce="[^"]+">([\s\S]*?)<\/script>/);
  const sent = [];
  const element = tag => ({
    tag, children: [], style: {}, attributes: {},focus(){focused=this},contains(){return false},
    getBoundingClientRect(){return this.rect||{width:130,left:20,right:150,top:20,bottom:50,height:30}},
    setAttribute(key, value) { this.attributes[key] = value; },
    append(...children) { this.children.push(...children); },
    prepend(...children) { this.children.unshift(...children); },
    replaceChildren(...children) { this.children = children; },
  });
  const root = element('main');
  let focused;
  const listeners={},portal=element('div');
  const document = { createElement: element, createElementNS: (_ns,name) => element(name), getElementById: id => id==='panel'?root:portal, addEventListener(k,f){listeners[k]=f} };
  const window = { innerHeight:580, addEventListener(){},webkit: { messageHandlers: {
    quotaBar: { postMessage(message) { sent.push(JSON.parse(message)); } },
  } } };
  runInNewContext(script, { document, window, ResizeObserver: class { observe() {} } }, { timeout: 1000 });
  const flat = el => [el, ...el.children.flatMap(flat)];
  const byText = text => flat(root).find(el => el.textContent === text);
  const label = '<b>synthetic account</b>';
  const state = {
    tab: 'codex', mode: 'remaining', host_cli_available: true,
    pools: { codex: [{ name: 'Session', used: 88, limit: 100, countdown: '4h47m', clock: '14:00' }] },
    rows: [{ id: 'B', provider: 'codex', label, pools: [], active: false, age: 4 }],
    warn_remaining_pct: 12, danger_remaining_pct: 2,
  };
  window.showQuotas(state);
  assert.deepEqual(sent, [{ action: 'Ready' }]);
  assert.ok(byText(label));
  assert.ok(byText('Host snapshot · 4m ago'));
  assert.ok(byText('12%'));
  assert.equal(flat(root).find(el => el.className === 'fill warn').style.width, '12%');
  byText('Used').onclick();
  assert.ok(byText('88%'));
  byText('切换').onclick();
  assert.deepEqual(sent.at(-1), { action: 'Select', provider: 'codex', id: 'B' });
  window.showQuotas({ ...state, host_cli_available: false });
  assert.equal(byText('切换').disabled, true);
  assert.ok(!byText('Kiro'));
  byText('统计').onclick();
  assert.deepEqual(sent.at(-1),{action:'SetSubView',view:'analytics'});
  assert.equal(flat(root).filter(n=>n.className==='heat').length,371);
  const charts=flat(root).filter(n=>n.attributes.class==='spark');
  assert.equal(charts.length,3);
  for (const chart of charts) assert.equal(chart.children[0].attributes.points.split(' ').length,32);
  const periodButton=flat(root).find(n=>n.attributes.role==='combobox');periodButton.onclick();
  assert.deepEqual(sent.at(-1),{action:'Dropdown',open:true});
  listeners.keydown({key:'Escape',preventDefault(){},stopPropagation(){}});
  assert.equal(focused,periodButton);assert.ok(portal.hidden);
  assert.doesNotMatch(source,/<select\b|innerHTML/i);assert.match(source,/Content-Security-Policy/);
  for(const top of [20,455]){
   const r={left:355,width:120,right:475,top,bottom:top+30};
   const m=window.computeListboxPlacement(r,{width:222,height:120},{top:0,bottom:500,left:5,right:490},16,2);
   assert.ok(m.left+m.width<=474 && m.left>=21);
   assert.ok(top===20?m.top===52:m.top+m.height===453);
  }
  const points=Array.from({length:11},(_,n)=>[Date.now()-1000,null,'model-'+n,10*n,6,4,null,null,false]);
  points[10][6]=0;
  window.showQuotas({...state,telemetry:JSON.stringify({providers:{codex:points}})});
  const rows=flat(root).filter(n=>n.className==='modelRow');
  assert.ok(byText('模型详情'));assert.equal(rows.length,11);
  assert.deepEqual(rows[0].children.map(n=>n.textContent),['model-10','1','100','40%','≈$0.00']);
  assert.equal(rows.at(-1).children.at(-1).textContent,'—');
  assert.ok(byText('1 / 11 条可计价'));
  assert.doesNotMatch(source,/\.slot\b|\.rateNote\b|\.timeline\b|\.health\b|◎/);
  assert.doesNotMatch(source,/nav button:last-child/);
  assert.match(source,/nav > button:last-child/);
  assert.ok(!byText('标准价') && !byText('历史优惠价'));
  // Token M/k compact formatting & money 2-decimal (4-decimal <$0.01) assertions
  assert.equal(window.formatCompactTokens(584),'584');
  assert.equal(window.formatCompactTokens(63300),'63.3k');
  assert.equal(window.formatCompactTokens(999960),'1.00M');
  assert.equal(window.formatCompactTokens(38560000),'38.56M');
  assert.equal(window.formatCompactTokens(99995500),'100.0M');
  assert.equal(window.formatCompactTokens(3120500000),'3,120.5M');
  assert.ok(!window.formatCompactTokens(3120500000).includes('B'));
  assert.equal(window.formatMoney(1515.2329,true),'≈$1,515.23');
  assert.equal(window.formatMoney(0.0042,false),'$0.0042');
  // New 9-tuple (string rate_key in slot 7) + legacy 9-tuple (number/null in slot 7) + orchestrator & -fast price menu
  const nowMs=Date.now();
  const agPoints=[
    [nowMs-3000,'acc1','gemini-pro-orchestrator',100000,60000,40000,1515.2329,'gemini-4-hydrogen',false],
    [nowMs-2000,'acc2','gemini-pro-orchestrator',50000,30000,20000,10.5,'gemini-4-carbon',true],
    [nowMs-1500,'acc2','gpt-6.3-astra-fast',20000,10000,10000,1.2,'gpt-6.3-astra-fast',false],
    [nowMs-1200,'acc2','gpt-6.3-astra-ultra',25000,15000,10000,0.8,'gpt-6.3-astra',false],
    [nowMs-1000,'acc2','gemini-4-neon',5000,3000,2000,0.0042,0.0021,true],
  ];
  const modelRates={
    'gemini-4-hydrogen':{family:'gemini-4-hydrogen',short:'$1.5/$0.075/$7.5',detail:'gemini-4-hydrogen: 入$1.5 / 缓$0.075 / 出$7.5 /M'},
    'gemini-4-carbon':{family:'gemini-4-carbon',short:'$4/$0.2/$20',detail:'gemini-4-carbon: 入$4 / 缓$0.2 / 出$20 /M'},
    'gpt-6.3-astra-fast':{family:'gpt-6.3-astra-fast',short:'$16/$0.8/$80',detail:'gpt-6.3-astra-fast: 入$16 / 缓$0.8 / 出$80 /M'},
    'gpt-6.3-astra':{family:'gpt-6.3-astra',short:'$8/$0.4/$40',detail:'gpt-6.3-astra: 入$8 / 缓$0.4 / 出$40 (>272K: $16/$0.8/$60) /M'},
    'gemini-4-neon':{family:'gemini-4-neon',short:'$3/$0.15/$15',detail:'gemini-4-neon: 入$3 / 缓$0.15 / 出$15 /M'},
  };
  window.showQuotas({
    ...state,tab:'antigravity',view:'analytics',reopen:true,
    rows:[
      {id:'A1',provider:'antigravity',label:'Account 1',tag:'acc1',pools:[],active:true},
      {id:'A2',provider:'antigravity',label:'Account 2',tag:'acc2',pools:[],active:false},
    ],
    telemetry:JSON.stringify({providers:{antigravity:agPoints},model_rates:modelRates}),
  });
  assert.ok(byText('2 次错误'),'new and legacy 9-tuple error counts must be exact without NaN');
  const firstRow=flat(root).find(n=>n.className==='modelRow');
  assert.deepEqual(firstRow.children.map(n=>n.textContent),['gemini-pro-orchestrator','2','150.0k','40%','≈$1,525.73']);
  const prices=byText('模型价格');
  assert.equal(prices.attributes.role,'combobox');
  root.rect={left:2,right:386,top:0,bottom:330};
  prices.rect={left:276,right:370,width:94,top:242,bottom:267};
  const measurePortal=portal.getBoundingClientRect;
  portal.getBoundingClientRect=function(){
    assert.equal(this.style.maxWidth,'352px','limit width before measuring wrapped option heights');
    assert.equal(this.hidden,false);
    return {width:352,height:173}
  };
  prices.onclick();
  assert.equal(parseFloat(portal.style.left)+parseFloat(portal.style.width),370);
  assert.equal(parseFloat(portal.style.top)+parseFloat(portal.style.height),240);
  assert.equal(parseFloat(portal.style.height),173);
  const options=portal.children.filter(n=>n.className==='priceOpt');
  assert.equal(options.length,5);
  assert.ok(options.some(o=>o.children[1].textContent.includes('(>272K: $16/$0.8/$60) /M')));
  assert.ok(options.every(o=>o.attributes.role==='option'));
  options[0].onkeydown({key:'End',preventDefault(){}});
  assert.equal(focused,options.at(-1));
  listeners.keydown({key:'Escape',preventDefault(){},stopPropagation(){}});
  assert.equal(focused,prices);assert.ok(portal.hidden);
  assert.deepEqual(sent.at(-1),{action:'Dropdown',open:false});
  portal.getBoundingClientRect=measurePortal;
  const accCombo=flat(root).filter(n=>n.attributes.role==='combobox')[1];
  accCombo.onclick();
  portal.children.find(n=>n.textContent==='Account 1').onclick();
  byText('模型价格').onclick();
  assert.equal(portal.children.length,1);
  assert.equal(portal.children[0].children[0].textContent,'gemini-4-hydrogen');
  assert.ok(byText('≈$1,515.23'));
  assert.ok(byText('100.0k'));
  // OpenCode analytics tab: single ['统计'] tab, \ue903 OpenCode identity, and 全部渠道 dropdown
  window.showQuotas({
    ...state,tab:'opencode',view:'analytics',reopen:true,
    telemetry:JSON.stringify({
      providers:{opencode:[[nowMs-1000,'prov1','gpt-6.3-astra-ultra',38560000,20000000,18000000,33.41,'gpt-6.3-astra',false]]},
      opencode_providers:{prov1:'openai'},
      model_rates:modelRates,
    }),
  });
  assert.deepEqual(flat(root).find(n=>n.className==='tabs').children.map(n=>n.textContent),['统计']);
  const ocIdentity=flat(root).find(n=>n.className==='identity name');
  assert.ok(ocIdentity && ocIdentity.textContent.includes('OpenCode') && ocIdentity.children[0].textContent==='\ue903');
  assert.ok(flat(root).some(n=>n.attributes.role==='combobox' && n.textContent==='全部渠道'));
  assert.ok(byText('38.56M'));
  assert.ok(byText('≈$33.41'));
  // Kiro analytics must NOT display $0.04 / credit
  window.showQuotas({...state,tab:'kiro',view:'analytics',reopen:true,telemetry:JSON.stringify({providers:{kiro:[]}})});
  assert.ok(!flat(root).some(n=>String(n.textContent||'').includes('$0.04 / credit')));
  window.showQuotas({...state,tab:'kiro',view:'analytics',telemetry:{providers:{kiro:agPoints},model_rates:modelRates}});
  assert.ok(!byText('模型价格')&&byText('积分费用'));
  // Switch back to codex analytics for remaining existing assertions
  window.showQuotas({...state,tab:'codex',view:'analytics',reopen:true,telemetry:JSON.stringify({providers:{codex:points}})});
  flat(root).find(n=>n.attributes.role==='combobox').onclick();
  portal.children.find(n=>n.textContent==='全部').onclick();
  assert.ok(flat(root).some(n=>n.attributes['data-outside']==='true'&&n.title==='超出 90 天归档窗口'));
  window.showQuotas({...state,tab:'kiro',reopen:true,host_cli_available:false});
  assert.equal(byText('在终端登录 Kiro').disabled, true);
  assert.ok(!sent.some(m=>m.action==='Tab'));
  window.showQuotas({...state,tab:'session',reopen:true});
  assert.ok(byText('上下文窗口'));byText('会话统计').onclick();
  assert.deepEqual(sent.at(-1),{action:'SetSubView',view:'sessionStats'});
  assert.ok(!flat(root).some(n=>n.attributes.role==='combobox'||/登录|切换/.test(n.textContent)));
  const kiro={provider:'kiro',title:'Kiro #12345678',fresh:20,cached:80,context:{estimated:true,used:100,window:500}};
  const stats={title:'总',estimated_tps:true,estimated_cache:true,cache_hit_pct:80,average_tps:40,requests:1,
    fresh:20,cached:80,generated:80,visible:60,thinking:20,direct_cost_usd:0.04,errors:0,compactions:0,timed_ms:0,tool_ms:0};
  window.showQuotas({...state,tab:'session',telemetry:{active_session:{cards:[kiro],pages:[stats,{...stats,title:'reviewer'}]}}});
  assert.ok(byText('≈40 t/s')&&byText('≈80%')&&byText('≈180')&&byText('$0.04'));
  assert.ok(byText('首 Token 延迟')&&byText('—'));
  const metric=label=>flat(root).find(n=>n.className==='metric'&&n.children[0]?.textContent===label);
  for(const label of ['模型用时','工具用时'])assert.equal(metric(label)?.children[1]?.textContent,'—',label);
  byText('上下文窗口').onclick();
  assert.ok(byText('已使用 ≈20%'));
  assert.equal(flat(root).find(n=>n.className==='identity name').children.length,0);
  const mixed={...stats,estimated_cost:true,turns:1976,steps:12500,requests:10000,average_tps:1200,average_ttft:8403.4,timed_ms:16656856,tool_ms:24479197};
  window.showQuotas({...state,tab:'session',telemetry:{active_session:{title:'reviewer',retained:true,cards:[{...kiro,session_count:3}],pages:[mixed]}}});
  assert.ok(flat(root).some(n=>n.textContent?.includes('已合并 3 个会话')));
  assert.ok(flat(root).some(n=>n.textContent?.startsWith('最后活跃会话快照 · ')));
  byText('会话统计').onclick();
  for(const text of ['≈$0.04','≈1.2k t/s','8.4s','≈4h 38m','6h 48m','1,976 / 12.5k','10k / 0'])assert.ok(byText(text),text);
  for(const [raw,text] of [[null,'—'],[0,'0ms'],[999.4,'999ms'],[999.5,'1s'],[8403.4,'8.4s'],
    [59950,'1m 0s'],[3599500,'1h 0m'],[16656856,'4h 38m'],[24479197,'6h 48m'],[86370000,'1d 0h'],[90000000,'1d 1h']]){
    assert.equal(window.formatDurationMs(raw),text,String(raw));
  }
  for(const [raw,text] of [[1976,'1,976'],[10000,'10k'],[12500,'12.5k'],[1250000,'1.25M']])assert.equal(window.formatCompactCount(raw),text);
  assert.doesNotMatch(source,/\u540e\u7f00/);
  assert.doesNotMatch(source, /<select\b/i);
  assert.match(source, /\.dd-trigger\s*\{[^}]*max-width:\s*210px[^}]*text-overflow:\s*ellipsis/);
  const long = 'account'.repeat(30)+'@example.invalid';
  const models = { ...state, reopen:true, tab:'antigravity', view:'models', model_stats:{
    selected:'one', scopes:[
      {id:'one',label:long,total:3,entries:[{raw_model:'gemini-4-neon-s',count:3,total_pct:100,family_pct:100}]},
      {id:'two',label:'Local CLI / IDE',total:1,entries:[{raw_model:'gemini-4-carbon',count:1,total_pct:100,family_pct:100}]},
    ],
  }};
  window.showQuotas(models);
  assert.deepEqual(flat(root).find(n=>n.className==='tabs').children.map(n=>n.textContent),['额度','统计','模型']);
  assert.ok(byText('Antigravity · 模型'));
  assert.doesNotMatch(flat(root).map(n=>n.textContent).join(''),/\u540e\u7f00/);
  const trigger = () => flat(root).find(n => n.className==='dd-trigger');
  assert.ok(trigger());
  assert.ok(byText('gemini-4-neon-s'));
  assert.ok(!flat(root).some(n=>/登录|添加 Codex|账号对比|切换/.test(n.textContent)));
  const sentBefore = sent.length;
  portal.rect = { width: 310, height: 160 };
  root.rect = { left:10, right:390,top:0,bottom:540 };
  const open = y => {
    trigger().rect = {left:194,right:374,width:180,top:y,bottom:y+30};
    trigger().onclick();
    assert.equal(portal.hidden,false);
    const left=parseFloat(portal.style.left);
    assert.ok(left>=26 && left+portal.rect.width<=374);
    assert.deepEqual(sent.at(-1),{action:'Dropdown',open:true});
  };
  open(45);
  assert.equal(parseFloat(portal.style.top),77);
  flat(portal).find(n=>n.textContent==='Local CLI / IDE').onclick();
  assert.ok(byText('gemini-4-carbon'));
  assert.equal(portal.hidden,true);
  assert.ok(!sent.slice(sentBefore).some(m=>['Select','Login'].includes(m.action)));
  open(420);
  assert.equal(parseFloat(portal.style.top)+parseFloat(portal.style.height),418);
  window.showQuotas(models);
  assert.equal(portal.hidden,true);
  assert.equal(portal.children.length,0);
  open(420);
  const escape=()=>listeners.keydown({key:'Escape',preventDefault(){},stopPropagation(){}});
  escape();
  assert.equal(portal.hidden,true);
  assert.deepEqual(sent.at(-1),{action:'Dropdown',open:false});
  assert.equal(focused,trigger());
  assert.ok(!sent.slice(sentBefore).some(m=>m.action==='Close'));
  escape();
  assert.deepEqual(sent.at(-1),{action:'Close'});
  window.showQuotas({...models,view:'analytics'});
  assert.ok(!trigger() && byText('用量分布'));
  byText('模型').onclick();
  assert.deepEqual(sent.at(-1),{action:'SetSubView',view:'models'});
  assert.ok(trigger());

  // E2B tab: single 额度 tab, < $0.50 single-tier red bar, null sandboxes -> —, 5-column invoices, Login & Refresh
  const makeE2bState = (remaining_usd, credit_state_ok = true, extra = {}) => ({
    ...state,
    reopen: true,
    tab: 'e2b',
    view: 'quota',
    host_cli_available: true,
    e2b: {
      stale: false,
      diag: null,
      has_project: true,
      data: {
        credit_state_ok,
        remaining_usd,
        ledger_balance_usd: 99.93,
        total_granted_usd: 100.0,
        month_to_date_usd: 0.43892,
        today_utc_used_usd: 0.12,
        lifetime_used_usd: 0.51065,
        lifetime_vcpu_usd: 0.38644,
        lifetime_ram_usd: 0.12421,
        today_sandboxes: 14,
        month_sandboxes: 210,
        lifetime_sandboxes: 238,
        running_sandboxes: null,
        paused_sandboxes: null,
        nearest_expires_at_ms: Date.parse('2027-12-01T00:00:00Z'),
        daily_30d: Array.from({ length: 30 }, (_, i) => ({
          date: `2026-12-${String(i + 1).padStart(2, '0')}`,
          total_usd: i === 29 ? 0.12 : 0.01,
          vcpu_usd: 0.008,
          ram_usd: 0.002,
          sandboxes: i === 29 ? 14 : 1,
        })),
        invoices: [
          { created_date: '2026-12-01', status: 'paid', credits_used_cents: 7, total_cents: 0, remaining_cents: 0 },
          { created_date: '2026-12-15', status: 'open', credits_used_cents: 50, total_cents: 120, remaining_cents: 120 },
        ],
      },
      ...extra,
    },
  });
  // $5.00 (5%) & $0.50 must stay normal .fill (NO .warn, NO .danger)
  for (const safeRem of [15.0, 5.0, 0.5]) {
    window.showQuotas(makeE2bState(safeRem));
    assert.deepEqual(flat(root).find(n => n.className === 'tabs').children.map(n => n.textContent), ['额度']);
    const e2bId = flat(root).find(n => n.className === 'identity name');
    assert.ok(e2bId && e2bId.textContent.includes('E2B') && e2bId.children[0].textContent === '\ue904');
    assert.ok(flat(root).some(n => n.className === 'fill'), `expected .fill for $${safeRem}`);
    assert.ok(!flat(root).some(n => n.className === 'fill warn' || n.className === 'fill danger'), `must not warn/danger at $${safeRem}`);
  }
  // $0.49 (< $0.50) turns .fill.danger
  window.showQuotas(makeE2bState(0.49));
  assert.ok(flat(root).some(n => n.className === 'fill danger'));
  // Sandboxes null -> — (not 0), 30-day bars, 5-column invoices (日期/状态/赠金抵扣/折后总额/待缴金额)
  const invHead = flat(root).find(n => n.className === 'invHead');
  assert.deepEqual(invHead.children.map(n => n.textContent), ['日期', '状态', '赠金抵扣', '折后总额', '待缴金额']);
  const invRows = flat(root).filter(n => n.className === 'invRow');
  assert.equal(invRows.length, 2);
  assert.deepEqual(invRows[0].children.map(n => n.textContent), ['2026-12-01', 'paid', '$0.07', '$0.00', '$0.00']);
  assert.deepEqual(invRows[1].children.map(n => n.textContent), ['2026-12-15', 'open', '$0.50', '$1.20', '$1.20']);
  assert.equal(flat(root).filter(n => n.className === 'e2bBar').length, 30);
  assert.ok(flat(root).some(n => String(n.textContent || '').includes('运行中 — · 暂停 —')));
  byText('在终端登录 E2B').onclick();
  assert.deepEqual(sent.at(-1), { action: 'Login', provider: 'e2b' });
  byText('↻ 刷新').onclick();
  assert.deepEqual(sent.at(-1), { action: 'Refresh' });
});

test('installed Orca validates all local plugins on macOS', { skip: process.platform !== 'darwin' || !fs.existsSync('/Applications/Orca.app/Contents/Resources/bin/orca') }, () => {
  const report = validateOrcaPlugins(REPO_ROOT);
  assert.equal(report.available, true);
  assert.equal(report.results.length, 2);
  for (const name of ['mochan-bar', 'update-advisor']) {
    const entry = report.results.find((r) => r.rel.includes(name));
    assert.equal(entry?.ok, true, JSON.stringify(entry?.errors));
  }
});

test('Mochan Bar 0.2.0 exposes 7 capabilities, left-4/right-3 statusBarItems (kiro dormant, bridge-status absent), 2 panels (project-issues + workflow-relay), 12 commands, 20 settings with least-privilege bridge defaults, dual host-bridge binaries, and Apache-2.0 license', () => {
  const manifest = JSON.parse(fs.readFileSync(path.join(REPO_ROOT, 'orca-plugins/mochan-bar/plugin/orca-plugin.json'), 'utf8'));
  assert.equal(manifest.id, 'mochan-bar');
  assert.equal(manifest.name, 'Mochan Bar');
  assert.equal(manifest.version, '0.2.0');
  assert.deepEqual(manifest.capabilities.map((c) => c.kind), [
    'workspace:read',
    'workspace:write',
    'workspace:create',
    'agent:launch',
    'settings:own',
    'storage:own',
    'secrets:own',
  ]);
  const { events, commands, statusBarItems, panels, settings } = manifest.contributes;
  assert.deepEqual(events.map((e) => e.on), ['workspace.changed', 'workspace.created', 'workspace.removed']);
  assert.equal(statusBarItems.find((x) => x.id === 'e2b').text, '\ue904 --');
  assert.equal(statusBarItems.find((x) => x.id === 'session').text, '-- · --');
  assert.equal(statusBarItems.find((x) => x.id === 'workflow-relay').text, 'Relay: --');
  assert.equal(statusBarItems.some((x) => x.id === 'kiro'), false);
  assert.deepEqual(statusBarItems.map((x) => x.id), [
    'antigravity',
    'codex',
    'opencode',
    'e2b',
    'session',
    'project-summary',
    'workflow-relay',
  ]);
  assert.deepEqual(statusBarItems.filter((x) => x.alignment === 'left').map((x) => x.id), [
    'antigravity',
    'codex',
    'opencode',
    'e2b',
  ]);
  assert.deepEqual(statusBarItems.filter((x) => x.alignment === 'right').map((x) => x.id), [
    'session',
    'project-summary',
    'workflow-relay',
  ]);
  assert.equal(statusBarItems.some((x) => x.id === 'bridge-status'), false);
  assert.deepEqual(panels.map((p) => p.id), ['project-issues', 'workflow-relay']);
  assert.equal(panels[0].entry, 'panel/linear-issues/index.html');
  assert.equal(panels[1].entry, 'panel/workflow-relay/index.html');
  assert.equal(panels[1].whenHidden, 'close');
  assert.equal(commands.some((x) => x.id === 'quotaBar.openKiro'), false);
  assert.deepEqual(commands.map((x) => x.id), [
    'quotaBar.refresh',
    'quotaBar.openAntigravity',
    'quotaBar.openModels',
    'quotaBar.openCodex',
    'quotaBar.openOpenCode',
    'quotaBar.openE2b',
    'quotaBar.openSession',
    'linearIssues.refresh',
    'linearIssues.statusBarPress',
    'hostBridge.refreshStatus',
    'workflowRelay.refresh',
    'workflowRelay.statusBarPress',
  ]);
  assert.equal(settings.length, 20);
  assert.equal(settings.some((s) => s.key === 'showKiro'), false);
  const linearDefaultAgent = settings.find((s) => s.key === 'linearDefaultAgent');
  assert.equal(linearDefaultAgent?.enum?.length, 12);
  assert.ok(linearDefaultAgent?.enum?.includes('kiro'));
  assert.ok(settings.some((s) => s.key === 'showAntigravityModelTag' && s.default === false));
  assert.ok(settings.some((s) => s.key === 'showOpenCode' && s.default === true));
  assert.ok(settings.some((s) => s.key === 'showE2b' && s.default === true));
  assert.ok(settings.some((s) => s.key === 'linearUseLinearIdxKey' && s.default === true));
  assert.ok(settings.some((s) => s.key === 'bridgeEnabled' && s.default === false));
  assert.ok(settings.some((s) => s.key === 'bridgeAllowMutatingRpc' && s.default === false));
  assert.ok(settings.some((s) => s.key === 'workflowShowStatusBar' && s.default === true));
  assert.ok(settings.some((s) => s.key === 'workflowToggleRightSidebarOnStatusClick' && s.default === true));
  const makefileText = fs.readFileSync(path.join(REPO_ROOT, 'Makefile'), 'utf8');
  assert.match(makefileText, /--skill orca-plugins\/host-bridge --mode release --bin workflow-relay-probe/);
  assert.match(makefileText, /for bin_name in host-bridge-probe workflow-relay-probe;/);
  const apachePath = path.join(REPO_ROOT, 'orca-plugins/mochan-bar/plugin/LICENSE-APACHE-2.0');
  assert.equal(fs.existsSync(apachePath), true);
  assert.match(fs.readFileSync(apachePath, 'utf8'), /Apache License[\s\S]*Version 2\.0/);
});

test('Update Advisor 0.2.0 keeps only its existing private capabilities', () => {
  const manifest = JSON.parse(fs.readFileSync(path.join(REPO_ROOT, 'orca-plugins/update-advisor/plugin/orca-plugin.json'), 'utf8'));
  assert.equal(manifest.version, '0.2.0');
  assert.deepEqual(manifest.capabilities.map((c) => c.kind), ['settings:own', 'storage:own', 'secrets:own']);
});

test('validateTrackedHygiene fails closed on git ls-files failure and non-git dir under CI/requireGit', () => {
  // 1. `git ls-files` non-zero exit must fail closed
  const lsFail = validateTrackedHygiene(REPO_ROOT, {
    env: {},
    requireGit: true,
    spawnSyncImpl: (_cmd, args) => {
      if (args.includes('rev-parse')) {
        return { status: 0, stdout: 'true\n', stderr: '' };
      }
      return { status: 128, stdout: '', stderr: 'fatal: index corrupt' };
    },
  });
  assert.equal(lsFail.ok, false);
  assert.ok(lsFail.errors.length > 0);

  // 2. Non-git directory under CI (`GITHUB_ACTIONS=true`) must fail closed
  const ciNonGit = validateTrackedHygiene(REPO_ROOT, {
    env: { GITHUB_ACTIONS: 'true' },
    spawnSyncImpl: () => ({ status: 128, stdout: '', stderr: 'fatal: not a git repository' }),
  });
  assert.equal(ciNonGit.ok, false);
  assert.ok(ciNonGit.errors.length > 0);

  // 3. Non-git directory locally (without --require-git or CI) returns available: false, ok: true
  const localNonGit = validateTrackedHygiene(REPO_ROOT, {
    env: {},
    requireGit: false,
    spawnSyncImpl: () => ({ status: 128, stdout: '', stderr: 'fatal: not a git repository' }),
  });
  assert.equal(localNonGit.available, false);
  assert.equal(localNonGit.ok, true);
  assert.deepEqual(localNonGit.violations, []);

  // 4. Detects forbidden tracked files while allowing .env.example and test fixtures *.jsonl
  const tracked = [
    'README.md',
    'archived/old/.env.example',
    'pkg/.env.sample',
    'pkg/.env.template',
    'tests/fixtures/sample.jsonl',
    'agy-instincts/tests/mock.jsonl',
    'linear-index/config.local.json',
    'tri-orchestrator/mcp_config.local.json',
    '.env',
    'service/.env.production',
    'certs/dev.pem',
    'certs/app.key',
    'certs/id.p12',
    'certs/id.pfx',
    'data/cache.sqlite3',
    'data/index.db',
    'linear-index/issues.jsonl',
  ].join('\0');
  const scanRes = validateTrackedHygiene(REPO_ROOT, {
    env: {},
    requireGit: true,
    spawnSyncImpl: (_cmd, args) => {
      if (args.includes('rev-parse')) {
        return { status: 0, stdout: 'true\n', stderr: '' };
      }
      return { status: 0, stdout: tracked, stderr: '' };
    },
  });
  assert.equal(scanRes.available, true);
  assert.equal(scanRes.ok, false);
  const flaggedPaths = scanRes.violations.map((v) => v.path);
  assert.deepEqual(flaggedPaths, [
    'linear-index/config.local.json',
    'tri-orchestrator/mcp_config.local.json',
    '.env',
    'service/.env.production',
    'certs/dev.pem',
    'certs/app.key',
    'certs/id.p12',
    'certs/id.pfx',
    'data/cache.sqlite3',
    'data/index.db',
    'linear-index/issues.jsonl',
  ]);
});

function extractNoAiWorkflowRunScript() {
  const ymlPath = path.join(REPO_ROOT, '.github', 'workflows', 'no-ai-coauthor.yml');
  const raw = fs.readFileSync(ymlPath, 'utf8');
  const lines = raw.split(/\r?\n/);
  const runIdx = lines.findIndex((line) => /^\s+run:\s*\|\s*$/.test(line));
  assert.ok(runIdx >= 0, 'no-ai-coauthor.yml must contain a run: | block');
  const baseIndent = lines[runIdx].match(/^(\s*)/)[1].length;
  const body = [];
  for (let i = runIdx + 1; i < lines.length; i += 1) {
    const line = lines[i];
    if (line.trim() === '') {
      body.push('');
      continue;
    }
    const indent = line.match(/^(\s*)/)[1].length;
    if (indent <= baseIndent) break;
    body.push(line.slice(baseIndent + 2));
  }
  return `${body.join('\n')}\n`;
}

function runGitIn(cwd, args) {
  const res = spawnSync('git', ['-c', 'core.hooksPath=/dev/null', ...args], {
    cwd,
    encoding: 'utf8',
    env: {
      ...process.env,
      GIT_AUTHOR_NAME: 'Test Human',
      GIT_AUTHOR_EMAIL: 'human@example.com',
      GIT_COMMITTER_NAME: 'Test Human',
      GIT_COMMITTER_EMAIL: 'human@example.com',
    },
  });
  assert.equal(res.status, 0, `git ${args.join(' ')} failed: ${res.stderr}`);
  return res.stdout.trim();
}

function runWorkflowScript(cwd, scriptPath, envOverrides) {
  return spawnSync('bash', [scriptPath], {
    cwd,
    encoding: 'utf8',
    env: {
      PATH: process.env.PATH || '/usr/bin:/bin',
      HOME: cwd,
      ...envOverrides,
    },
  });
}

test('no-ai-coauthor workflow resolves PR/push/dispatch commit ranges deterministically', () => {
  const tmp = makeTempRepo();
  try {
    const scriptPath = path.join(tmp, 'no-ai-check.sh');
    fs.writeFileSync(scriptPath, extractNoAiWorkflowRunScript(), 'utf8');

    // 1. bash -n syntax check
    const syntax = spawnSync('bash', ['-n', scriptPath], { encoding: 'utf8' });
    assert.equal(syntax.status, 0, `bash -n failed: ${syntax.stderr}`);

    // 2. Synthetic 2-parent PR merge commit (first branch commit has AI trailer, last clean)
    const prRepo = path.join(tmp, 'pr-repo');
    fs.mkdirSync(prRepo);
    runGitIn(prRepo, ['init', '-q', '-b', 'main']);
    fs.writeFileSync(path.join(prRepo, 'base.txt'), 'base\n');
    runGitIn(prRepo, ['add', 'base.txt']);
    runGitIn(prRepo, ['commit', '-q', '-m', 'chore: base commit']);

    runGitIn(prRepo, ['checkout', '-q', '-b', 'feat']);
    fs.writeFileSync(path.join(prRepo, 'f1.txt'), 'first\n');
    runGitIn(prRepo, ['add', 'f1.txt']);
    runGitIn(prRepo, ['commit', '-q', '-m', 'feat: first\n\nCo-Authored-By: Claude <noreply@anthropic.com>']);
    fs.writeFileSync(path.join(prRepo, 'f2.txt'), 'second\n');
    runGitIn(prRepo, ['add', 'f2.txt']);
    runGitIn(prRepo, ['commit', '-q', '-m', 'feat: clean followup']);

    // Non-merge commit + invalid PR_BASE_SHA must fail closed with exit 2
    const nonMergeHead = runGitIn(prRepo, ['rev-parse', 'HEAD']);
    const nonMergeRes = runWorkflowScript(prRepo, scriptPath, {
      EVENT_NAME: 'pull_request',
      PR_BASE_SHA: 'deadbeefdeadbeefdeadbeefdeadbeefdeadbeef',
      PR_HEAD_SHA: nonMergeHead,
      GITHUB_SHA_VAL: nonMergeHead,
    });
    assert.equal(nonMergeRes.status, 2, `non-merge invalid PR_BASE_SHA must exit 2, got ${nonMergeRes.status}: ${nonMergeRes.stderr}`);

    // Create 2-parent merge commit on main
    runGitIn(prRepo, ['checkout', '-q', 'main']);
    runGitIn(prRepo, ['merge', '--no-ff', '-q', '-m', 'Merge branch feat into main', 'feat']);
    const mergeHead = runGitIn(prRepo, ['rev-parse', 'HEAD']);
    const mergeRes = runWorkflowScript(prRepo, scriptPath, {
      EVENT_NAME: 'pull_request',
      PR_BASE_SHA: 'deadbeefdeadbeefdeadbeefdeadbeefdeadbeef',
      PR_HEAD_SHA: mergeHead,
      GITHUB_SHA_VAL: mergeHead,
    });
    assert.equal(mergeRes.status, 1, `2-parent PR merge fallback must catch earlier commit, got ${mergeRes.status}: ${mergeRes.stderr}`);
    assert.match(mergeRes.stderr, /\[ai-coauthored-by\]/);

    // 3. Multi-commit push (first commit has Generated with Claude Code, last clean)
    const pushRepo = path.join(tmp, 'push-repo');
    fs.mkdirSync(pushRepo);
    runGitIn(pushRepo, ['init', '-q', '-b', 'main']);
    fs.writeFileSync(path.join(pushRepo, 'p1.txt'), '1\n');
    runGitIn(pushRepo, ['add', 'p1.txt']);
    runGitIn(pushRepo, ['commit', '-q', '-m', 'feat: first\n\nGenerated with Claude Code']);
    fs.writeFileSync(path.join(pushRepo, 'p2.txt'), '2\n');
    runGitIn(pushRepo, ['add', 'p2.txt']);
    runGitIn(pushRepo, ['commit', '-q', '-m', 'feat: clean second']);
    const pushHead = runGitIn(pushRepo, ['rev-parse', 'HEAD']);

    const unreachableBefore = runWorkflowScript(pushRepo, scriptPath, {
      EVENT_NAME: 'push',
      PUSH_BEFORE_SHA: 'deadbeefdeadbeefdeadbeefdeadbeefdeadbeef',
      GITHUB_SHA_VAL: pushHead,
    });
    assert.equal(unreachableBefore.status, 1, `unreachable PUSH_BEFORE_SHA must scan history, got ${unreachableBefore.status}: ${unreachableBefore.stderr}`);
    assert.match(unreachableBefore.stderr, /\[ai-generated-with\]/);

    const zeroBefore = runWorkflowScript(pushRepo, scriptPath, {
      EVENT_NAME: 'push',
      PUSH_BEFORE_SHA: '0000000000000000000000000000000000000000',
      GITHUB_SHA_VAL: pushHead,
    });
    assert.equal(zeroBefore.status, 1, `all-zero PUSH_BEFORE_SHA must scan history, got ${zeroBefore.status}: ${zeroBefore.stderr}`);
    assert.match(zeroBefore.stderr, /\[ai-generated-with\]/);

    // 4. Clean commit & root-commit workflow_dispatch exit 0
    const cleanRepo = path.join(tmp, 'clean-repo');
    fs.mkdirSync(cleanRepo);
    runGitIn(cleanRepo, ['init', '-q', '-b', 'main']);
    fs.writeFileSync(path.join(cleanRepo, 'c1.txt'), 'clean\n');
    runGitIn(cleanRepo, ['add', 'c1.txt']);
    runGitIn(cleanRepo, ['commit', '-q', '-m', 'chore: initial clean root']);
    const rootSha = runGitIn(cleanRepo, ['rev-parse', 'HEAD']);

    const rootDispatch = runWorkflowScript(cleanRepo, scriptPath, {
      EVENT_NAME: 'workflow_dispatch',
      GITHUB_SHA_VAL: rootSha,
    });
    assert.equal(rootDispatch.status, 0, `root workflow_dispatch must exit 0: ${rootDispatch.stderr}`);

    fs.writeFileSync(path.join(cleanRepo, 'c2.txt'), 'clean2\n');
    runGitIn(cleanRepo, ['add', 'c2.txt']);
    runGitIn(cleanRepo, ['commit', '-q', '-m', 'chore: second clean commit']);
    const secondSha = runGitIn(cleanRepo, ['rev-parse', 'HEAD']);

    const cleanPush = runWorkflowScript(cleanRepo, scriptPath, {
      EVENT_NAME: 'push',
      PUSH_BEFORE_SHA: rootSha,
      GITHUB_SHA_VAL: secondSha,
    });
    assert.equal(cleanPush.status, 0, `clean push must exit 0: ${cleanPush.stderr}`);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('validateMakefileRecipes flags single-quoted physical continuations (LF/CRLF) with zero FP on double quotes and comments', () => {
  const tmp = makeTempRepo();
  try {
    // 1. Missing Makefile returns available: false, ok: true
    const missing = validateMakefileRecipes(tmp);
    assert.deepEqual(missing, { available: false, ok: true, violations: [] });

    // 2. Real repository Makefile passes
    const repoRes = validateMakefileRecipes(REPO_ROOT);
    assert.equal(repoRes.available, true);
    assert.equal(repoRes.ok, true, `repo Makefile violations: ${JSON.stringify(repoRes.violations)}`);
    assert.deepEqual(repoRes.violations, []);

    // 3. Valid LF Makefile: double-quoted continuation + comment with single quote + valid single-quoted single line
    const validMf = [
      'demo:',
      '\t@echo "hello \\',
      '\t  world"',
      "\t@echo ok # don't break on comment quote \\",
      '\t@echo still_ok',
      "\t@node -e 'console.log(1)'",
      '',
    ].join('\n');
    fs.writeFileSync(path.join(tmp, 'Makefile'), validMf, 'utf8');
    const okRes = validateMakefileRecipes(tmp);
    assert.equal(okRes.available, true);
    assert.equal(okRes.ok, true, `unexpected violations: ${JSON.stringify(okRes.violations)}`);
    assert.deepEqual(okRes.violations, []);

    // 4. LF violation: single-quoted multi-line physical continuation reports exact 1-based line numbers
    const badLf = [
      'bad:',
      "\t@node -e 'const a = 1; \\",
      '\tconst b = 2; \\',
      "\tconsole.log(a + b);'",
      '',
    ].join('\n');
    fs.writeFileSync(path.join(tmp, 'Makefile'), badLf, 'utf8');
    const lfRes = validateMakefileRecipes(tmp);
    assert.equal(lfRes.available, true);
    assert.equal(lfRes.ok, false);
    assert.deepEqual(
      lfRes.violations.map((v) => v.line),
      [2, 3],
    );

    // 5. CRLF violation & define...endef block detection
    const badCrlf = [
      'define my_macro',
      '\t@echo "ok \\',
      '\t  still ok"',
      "\t@node -e 'const x = 1; \\",
      "\tconsole.log(x);'",
      'endef',
      '',
    ].join('\r\n');
    fs.writeFileSync(path.join(tmp, 'Makefile'), badCrlf, 'utf8');
    const crlfRes = validateMakefileRecipes(tmp);
    assert.equal(crlfRes.available, true);
    assert.equal(crlfRes.ok, false);
    assert.deepEqual(
      crlfRes.violations.map((v) => v.line),
      [4],
    );
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('check-skills.mjs CLI enforces validateMakefileRecipes in text and --json modes', () => {
  const tmp = makeTempRepo();
  try {
    const scriptsDir = path.join(tmp, 'scripts');
    fs.mkdirSync(scriptsDir, { recursive: true });
    const copiedCli = path.join(scriptsDir, 'check-skills.mjs');
    fs.copyFileSync(path.join(REPO_ROOT, 'scripts', 'check-skills.mjs'), copiedCli);

    const childEnv = { ...process.env };
    delete childEnv.GITHUB_ACTIONS;

    // 1. Valid Makefile in tempRoot -> both text and --json exit 0
    fs.writeFileSync(path.join(tmp, 'Makefile'), "ok:\n\t@echo 'hello'\n", 'utf8');
    const okText = spawnSync(process.execPath, [copiedCli], { encoding: 'utf8', env: childEnv });
    assert.equal(okText.status, 0, `expected exit 0 on valid Makefile: ${okText.stderr}`);
    const okJson = spawnSync(process.execPath, [copiedCli, '--json'], {
      encoding: 'utf8',
      env: childEnv,
    });
    assert.equal(okJson.status, 0, `expected --json exit 0 on valid Makefile: ${okJson.stderr}`);
    const okParsed = JSON.parse(okJson.stdout);
    assert.equal(okParsed.makefileRecipes.available, true);
    assert.equal(okParsed.makefileRecipes.ok, true);
    assert.deepEqual(okParsed.makefileRecipes.violations, []);

    // 2. Single-quoted continuation on line 3 -> non-zero exit + exact line in text and JSON
    fs.writeFileSync(
      path.join(tmp, 'Makefile'),
      "all:\n\t@echo ok\n\t@node -e 'console.log(1); \\\n\tconsole.log(2);'\n",
      'utf8',
    );
    const badText = spawnSync(process.execPath, [copiedCli], { encoding: 'utf8', env: childEnv });
    assert.notEqual(badText.status, 0, 'expected non-zero exit in text mode');
    assert.match(badText.stderr, /ERROR makefile:3:/);

    const badJson = spawnSync(process.execPath, [copiedCli, '--json'], {
      encoding: 'utf8',
      env: childEnv,
    });
    assert.notEqual(badJson.status, 0, 'expected non-zero exit in --json mode');
    const badParsed = JSON.parse(badJson.stdout);
    assert.equal(badParsed.makefileRecipes.ok, false);
    assert.equal(badParsed.makefileRecipes.violations[0].line, 3);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('Makefile E2B_KEEP_WARM only applies to build subcommands and verify-repo runs all 5 repo gates', () => {
  const runMakeDry = (args) =>
    spawnSync('make', ['--no-print-directory', '-C', REPO_ROOT, '-n', ...args], {
      encoding: 'utf8',
    });

  const defBuild = runMakeDry(['build-guardrails']);
  assert.equal(defBuild.status, 0, defBuild.stderr);
  assert.equal(defBuild.stdout.includes('--keep-warm'), false);

  const warmBuild = runMakeDry(['build-guardrails', 'E2B_KEEP_WARM=1']);
  assert.equal(warmBuild.status, 0, warmBuild.stderr);
  assert.equal(warmBuild.stdout.includes('--keep-warm'), true);

  for (const nonBuildTarget of ['e2b-cleanup', 'e2b-templates', 'e2b-status']) {
    const res = runMakeDry([nonBuildTarget, 'E2B_KEEP_WARM=1']);
    assert.equal(res.status, 0, `${nonBuildTarget}: ${res.stderr}`);
    assert.equal(
      res.stdout.includes('--keep-warm'),
      false,
      `${nonBuildTarget} must never receive --keep-warm: ${res.stdout}`,
    );
  }

  const verifyRepo = runMakeDry(['verify-repo']);
  assert.equal(verifyRepo.status, 0, `verify-repo dry-run failed: ${verifyRepo.stderr}`);
  const lines = verifyRepo.stdout
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean);
  assert.equal(lines.length, 5, `expected 5 verify-repo commands, got: ${JSON.stringify(lines)}`);
  assert.match(lines[0], /npm run lint:js/);
  assert.match(lines[1], /scripts\/check-skills\.mjs --strict --require-git/);
  assert.match(lines[2], /scripts\/audit-security\.mjs agentshield/);
  assert.match(lines[3], /npm test/);
  assert.match(lines[4], /scripts\/npm-pack\.mjs verify-pack/);
});
