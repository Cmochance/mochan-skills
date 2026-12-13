import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { validateOrcaPlugins } from '../scripts/check-skills.mjs';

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
  const realFont = path.join(REPO_ROOT, 'orca-plugins', 'quota-bar', 'plugin', 'fonts', 'provider-icons.woff');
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
  const fontPath = path.join(REPO_ROOT, 'orca-plugins', 'quota-bar', 'plugin', 'fonts', 'provider-icons.woff');
  assert.equal(fs.existsSync(fontPath), true, 'provider-icons.woff must exist');
  const buf = fs.readFileSync(fontPath);
  assert.ok(buf.length > 64 && buf.length < 64 * 1024, `unexpected font size ${buf.length}`);
  assert.equal(buf.subarray(0, 4).toString('ascii'), 'wOFF');
  assert.deepEqual([...buf.subarray(4, 8)], [0x00, 0x01, 0x00, 0x00]);
});

test('validateOrcaPlugins discovers all three local plugins without Orca CLI on Linux', () => {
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
  assert.ok(report.results.length >= 3, 'must discover all three plugins');
  assert.ok(report.results.find(r => r.rel.includes('update-advisor'))?.ok);
  const quotaEntry = report.results.find((r) => r.rel.includes('quota-bar'));
  assert.ok(quotaEntry, 'quota-bar entry must be present');
  assert.equal(quotaEntry.ok, true, `unexpected errors: ${JSON.stringify(quotaEntry.errors)}`);
  const linearEntry = report.results.find((r) => r.rel.includes('linear-issues'));
  assert.ok(linearEntry, 'linear-issues entry must be present');
  assert.equal(linearEntry.ok, true, `unexpected errors: ${JSON.stringify(linearEntry.errors)}`);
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

test('quota-bar plugin and Rust popover ship the exact same embedded font', () => {
  const root = path.join(REPO_ROOT, 'orca-plugins', 'quota-bar');
  const rs = fs.readFileSync(path.join(root, 'rust/src/icon_font_data.rs'), 'utf8');
  const encoded = rs.match(/PROVIDER_ICONS_WOFF_BASE64: &str = "([A-Za-z0-9+/=]+)";/);
  assert.ok(encoded);
  assert.deepEqual(Buffer.from(encoded[1], 'base64'), fs.readFileSync(path.join(root, 'plugin/fonts/provider-icons.woff')));
});

test('embedded quota card uses the native bridge without parsing account labels as HTML', async () => {
  const { runInNewContext } = await import('node:vm');
  const source = fs.readFileSync(path.join(REPO_ROOT, 'orca-plugins/quota-bar/rust/src/popover_html.rs'), 'utf8');
  const [, script] = source.match(/<script nonce="[^"]+">([\s\S]*?)<\/script>/);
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
  window.showQuotas({...state,telemetry:JSON.stringify({providers:{codex:points}})});
  assert.equal(flat(root).filter(n=>n.className==='slot').length,8*32);
  assert.ok(byText('0 / 11 条可计价'));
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
    fresh:20,cached:80,generated:80,visible:60,thinking:20,direct_cost_usd:0.04,errors:0,compactions:0};
  window.showQuotas({...state,tab:'session',telemetry:{active_session:{cards:[kiro],pages:[stats,{...stats,title:'主会话'}]}}});
  assert.ok(byText('≈40 t/s')&&byText('≈80%')&&byText('≈180')&&byText('$0.04'));
  assert.ok(byText('首 Token 延迟')&&byText('—'));
  byText('上下文窗口').onclick();
  assert.ok(byText('已使用 ≈20%'));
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
});

test('installed Orca validates all local plugins on macOS', { skip: process.platform !== 'darwin' || !fs.existsSync('/Applications/Orca.app/Contents/Resources/bin/orca') }, () => {
  const report=validateOrcaPlugins(REPO_ROOT);
  assert.equal(report.available,true);
  for(const name of ['quota-bar','linear-issues','update-advisor']){
    const entry=report.results.find(r=>r.rel.includes(name));
    assert.equal(entry?.ok,true,JSON.stringify(entry?.errors));
  }
});

test('Quota Bar 0.4.0 exposes five ordered left entries, six commands and nine settings',()=>{
  const manifest=JSON.parse(fs.readFileSync(path.join(REPO_ROOT,'orca-plugins/quota-bar/plugin/orca-plugin.json'),'utf8'));
  assert.equal(manifest.version,'0.4.0');
  const {commands,statusBarItems,settings}=manifest.contributes;
  assert.deepEqual(statusBarItems.map(x=>x.id),['antigravity','agy-model','codex','kiro','session']);
  assert.ok(statusBarItems.every(x=>x.alignment==='left'));
  assert.deepEqual(commands.map(x=>x.id),['quotaBar.refresh',...statusBarItems.map(x=>x.command)]);
  assert.equal(settings.length,9);
  assert.equal(statusBarItems[1].tooltip,'Antigravity · 模型统计');
});