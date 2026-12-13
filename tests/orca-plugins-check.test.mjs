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

test('installed Orca validates all local plugins on macOS', { skip: process.platform !== 'darwin' || !fs.existsSync('/Applications/Orca.app/Contents/Resources/bin/orca') }, () => {
  const report=validateOrcaPlugins(REPO_ROOT);
  assert.equal(report.available,true);
  for(const name of ['quota-bar','linear-issues','update-advisor']){
    const entry=report.results.find(r=>r.rel.includes(name));
    assert.equal(entry?.ok,true,JSON.stringify(entry?.errors));
  }
});
