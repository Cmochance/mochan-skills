import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

import { parseArgs } from '../cli/mochan-skills.mjs';
import { loadManifest, loadPackageMeta, validateManifestData } from '../cli/lib/manifest.mjs';
import {
  findExecutableOnPath,
  getTargetDirs,
  isDirOnPath,
  resolveBinaryPath,
  resolvePaths,
} from '../cli/lib/platform.mjs';
import * as fsSafe from '../cli/lib/fs-safe.mjs';
import {
  assertInsideRoot,
  copyFileAtomic,
  copyTreePreservingLocal,
  escapePowerShellSingle,
  formatWindowsCmdLine,
  installBinaryAtomic,
  installBinEntry,
  installSymlinkAtomic,
  removeDirPreservingLocal,
  rewriteHooksJsonForWindows,
  writeFileAtomic,
} from '../cli/lib/fs-safe.mjs';
import { buildInstallPlan } from '../cli/lib/planner.mjs';
import {
  applyInstallPlan,
  getExistingPrimarySkillDirs,
  loadInstalledState,
  runDoctor,
  runUninstall,
  saveInstalledState,
} from '../cli/lib/installer.mjs';
import {
  isForbiddenTarballPath,
  stagePlatformPackage,
  syncVersion,
  validateRepo,
} from '../scripts/npm-pack.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

function makeTempDir(prefix = 'mochan-npm-test-') {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

function createFakeBinDir(dir, names, { exeExt = '' } = {}) {
  fs.mkdirSync(dir, { recursive: true });
  for (const name of names) {
    const file = path.join(dir, `${name}${exeExt}`);
    fs.writeFileSync(file, `#!/bin/sh\necho "mock:${name}:$*"\n`, 'utf8');
    if (process.platform !== 'win32') fs.chmodSync(file, 0o755);
  }
}

test('repository manifest and package.json pass full integrity validation', () => {
  const errors = validateRepo(REPO_ROOT);
  assert.deepEqual(errors, []);
});

test('importing parseArgs does not trigger main() and rejects empty --flag= values', () => {
  const parsed = parseArgs(['install', '--profile=core,docs', '--target', 'agy', 'ecc-ref']);
  assert.equal(parsed.command, 'install');
  assert.deepEqual(parsed.opts.profiles, ['core', 'docs']);
  assert.deepEqual(parsed.opts.targets, ['agy']);
  assert.deepEqual(parsed.rest, ['ecc-ref']);

  assert.throws(() => parseArgs(['install', '--bin-dir=']), /non-empty/);
  assert.throws(() => parseArgs(['install', '--profile=']), /non-empty/);
  assert.throws(() => parseArgs(['install', '--profile=,']), /non-empty/);
  assert.throws(() => parseArgs(['install', '--target=']), /non-empty/);
});

test('validateManifestData rejects path traversal, dot IDs, duplicate skillName, and platform mismatch', () => {
  const valid = loadManifest(REPO_ROOT);
  const bad = structuredClone(valid);
  bad.modules[0].include.push('../escape');
  bad.modules[1].id = '..';
  const statsMod = bad.modules.find((m) => m.id === 'agy-stats');
  statsMod.skillName = 'ecc-ref';
  bad.binaries['ar-route'].platforms = ['darwin-arm64'];
  bad.binaries['orphan-bin'] = {
    module: 'ecc-ref',
    manifestPath: 'ecc-ref/rust/Cargo.toml',
    kind: 'cli',
    globalBin: false,
    platforms: ['darwin-arm64'],
  };
  const errors = validateManifestData(bad);
  assert.ok(errors.some((e) => e.includes('unsafe include path')));
  assert.ok(errors.some((e) => e.includes('invalid module id')));
  assert.ok(errors.some((e) => e.includes('duplicate skillName')));
  assert.ok(errors.some((e) => e.includes('claims platform')));
  assert.ok(errors.some((e) => e.includes('orphan binary')));
});

test('buildInstallPlan partitions win32-x64, omits windowsNote on non-Windows, maps agy-stats -> stats', () => {
  const manifest = loadManifest(REPO_ROOT);
  const tmp = makeTempDir();
  try {
    const winPaths = resolvePaths({ homeDir: tmp, platformKey: 'win32-x64', env: {} });
    const winPlan = buildInstallPlan(manifest, {
      profiles: ['all'],
      targets: ['agy'],
      platformKey: 'win32-x64',
      paths: winPaths,
    });
    assert.equal(winPlan.ok, true);
    assert.equal(winPlan.selected.length, 13);
    assert.equal(winPlan.skippedPlatform.length, 13);
    assert.ok(winPlan.skippedPlatform.every((s) => s.reason.includes('CHX-57')));
    assert.ok(winPlan.skippedPlatform.some((s) => s.id === 'dot-bridge'));
    assert.ok(winPlan.skippedPlatform.some((s) => s.id === 'x-search'));
    assert.ok(winPlan.skippedPlatform.some((s) => s.id === 'session-archive'));
    assert.ok(winPlan.selected.some((i) => i.id === 'ui-atlas'));
    assert.ok(winPlan.selected.some((i) => i.id === 'app-pitfalls'));
    assert.ok(winPlan.selected.some((i) => i.id === 'swarm-eval'));

    // COR-17: non-Windows unsupported platform must NOT display windowsNote
    const bsdPaths = resolvePaths({ homeDir: tmp, platformKey: 'freebsd-x64', env: {} });
    const bsdPlan = buildInstallPlan(manifest, {
      modules: ['agy-worktree'],
      targets: ['agy'],
      platformKey: 'freebsd-x64',
      paths: bsdPaths,
    });
    assert.equal(bsdPlan.ok, true);
    assert.equal(bsdPlan.skippedPlatform.length, 1);
    assert.doesNotMatch(bsdPlan.skippedPlatform[0].reason, /CHX-57/);

    const macPaths = resolvePaths({ homeDir: tmp, platformKey: 'darwin-arm64', env: {} });
    const statsPlan = buildInstallPlan(manifest, {
      modules: ['agy-stats', 'adaptive-review', 'agy-worktree'],
      targets: ['agy', 'claude', 'codex'],
      platformKey: 'darwin-arm64',
      paths: macPaths,
    });
    assert.equal(statsPlan.ok, true);
    const statsItem = statsPlan.selected.find((i) => i.id === 'agy-stats');
    assert.equal(path.basename(statsItem.skillDestinations[0].destDir), 'stats');
    // COR-3: cli-skill binary resides inside <primarySkillDir>/bin/
    assert.equal(
      statsItem.cliBinaries[0].managedPath,
      path.join(statsItem.skillDestinations[0].destDir, 'bin', 'agy-stats'),
    );
    // COR-2: plugin CLI binary resides inside <pluginStagingDir>/bin/
    const wtItem = statsPlan.selected.find((i) => i.id === 'agy-worktree');
    assert.equal(
      wtItem.cliBinaries[0].managedPath,
      path.join(wtItem.pluginStagingDir, 'bin', 'agy-wt'),
    );

    const arItem = statsPlan.selected.find((i) => i.id === 'adaptive-review');
    assert.equal(arItem.skillDestinations.length, 3);
    assert.equal(arItem.agentDestinations.length, 4);

    const noAgentsPlan = buildInstallPlan(manifest, {
      modules: ['adaptive-review'],
      targets: ['agy'],
      platformKey: 'darwin-arm64',
      paths: macPaths,
      skipAgents: true,
    });
    assert.equal(noAgentsPlan.selected[0].agentDestinations.length, 0);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('buildInstallPlan handles unknown entries and prototype-chain keys safely', () => {
  const manifest = loadManifest(REPO_ROOT);
  const paths = resolvePaths({ homeDir: os.tmpdir(), platformKey: 'linux-x64', env: {} });
  const res = buildInstallPlan(manifest, {
    modules: ['no-such-module', 'toString'],
    profiles: ['constructor'],
    targets: ['no-such-target'],
    platformKey: 'linux-x64',
    paths,
  });
  assert.equal(res.ok, false);
  assert.equal(res.errors.length, 4);
});

test('resolvePaths and getTargetDirs isolate explicit homeDir from LOCALAPPDATA/XDG_DATA_HOME/CODEX_HOME', () => {
  const tmp = makeTempDir();
  try {
    const poisonedEnv = {
      LOCALAPPDATA: path.join(tmp, 'host-localappdata'),
      XDG_DATA_HOME: path.join(tmp, 'host-xdg'),
      CODEX_HOME: path.join(tmp, 'host-codex'),
    };
    const fakeHome = path.join(tmp, 'isolated-home');
    const winP = resolvePaths({ homeDir: fakeHome, platformKey: 'win32-x64', env: poisonedEnv });
    assert.ok(winP.dataDir.startsWith(fakeHome));
    assert.ok(winP.binDir.startsWith(fakeHome));

    const posixP = resolvePaths({ homeDir: fakeHome, platformKey: 'linux-x64', env: poisonedEnv });
    assert.ok(posixP.dataDir.startsWith(fakeHome));
    const codexDirs = getTargetDirs('codex', fakeHome, poisonedEnv, {
      isolatedHome: posixP.isolatedHome,
    });
    assert.equal(codexDirs.skillsDir, path.join(fakeHome, '.codex', 'skills'));

    // Without isolatedHome, CODEX_HOME is honored
    const realCodex = getTargetDirs('codex', fakeHome, poisonedEnv, { isolatedHome: false });
    assert.equal(realCodex.skillsDir, path.join(tmp, 'host-codex', 'skills'));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('fs-safe guards traversal, strictChild, symlink escape, dangling symlinks, and hooks rewrite', () => {
  const tmp = makeTempDir();
  try {
    const root = path.join(tmp, 'root');
    const outside = path.join(tmp, 'outside');
    fs.mkdirSync(root, { recursive: true });
    fs.mkdirSync(outside, { recursive: true });

    assert.throws(() => assertInsideRoot(root, path.join(root, '..', 'outside')), /Path traversal/);
    assert.throws(() => assertInsideRoot(root, root, { strictChild: true }), /strict child/);
    assert.doesNotThrow(() => assertInsideRoot(root, path.join(root, 'sub', 'file.txt'), { strictChild: true }));

    if (process.platform !== 'win32') {
      // Ancestor symlink escape detection (SEC-2)
      const escapeLink = path.join(root, 'link-out');
      fs.symlinkSync(outside, escapeLink);
      assert.throws(
        () => assertInsideRoot(root, path.join(escapeLink, 'secret.txt'), { strictChild: true }),
        /Path traversal/,
      );
      // Leaf symlink itself is inside root when allowLeafSymlink is true
      assert.doesNotThrow(() =>
        assertInsideRoot(root, escapeLink, { strictChild: true, allowLeafSymlink: true }),
      );

      // COR-21a: removeDirPreservingLocal deletes dangling symlinks
      const dangling = path.join(root, 'dangling-skill');
      fs.symlinkSync(path.join(tmp, 'does-not-exist'), dangling);
      const dRes = removeDirPreservingLocal(dangling, root);
      assert.equal(dRes.removed.length, 1);
      assert.throws(() => fs.lstatSync(dangling), /ENOENT/);

      // SEC-2: copyTreePreservingLocal refuses writing through an existing dst symlink
      const srcDir = path.join(tmp, 'src-dir');
      fs.mkdirSync(srcDir, { recursive: true });
      fs.writeFileSync(path.join(srcDir, 'a.txt'), 'hi');
      assert.throws(() => copyTreePreservingLocal(srcDir, escapeLink), /existing symlink/);
    }

    const src = path.join(tmp, 'src');
    const dst = path.join(tmp, 'dst');
    fs.mkdirSync(src, { recursive: true });
    fs.mkdirSync(dst, { recursive: true });
    fs.writeFileSync(path.join(src, 'SKILL.md'), '# fresh\n');
    fs.writeFileSync(path.join(src, 'config.local.json'), '{"secret":"from-src"}\n');
    fs.writeFileSync(path.join(src, 'passphrase.local.txt'), 'from-src-pass\n');
    fs.writeFileSync(path.join(src, 'passphrase.local.bak'), 'from-src-bak\n');
    fs.writeFileSync(path.join(dst, 'config.local.json'), '{"secret":"from-user"}\n');
    fs.writeFileSync(path.join(dst, 'passphrase.local.txt'), 'user-real-pass\n');
    fs.writeFileSync(path.join(dst, 'issues.jsonl'), '{"id":"1"}\n');
    if (process.platform !== 'win32') {
      fs.symlinkSync('/etc/hosts', path.join(src, 'evil-link'));
    }

    const stats = copyTreePreservingLocal(src, dst);
    assert.equal(fs.readFileSync(path.join(dst, 'SKILL.md'), 'utf8'), '# fresh\n');
    assert.equal(fs.readFileSync(path.join(dst, 'config.local.json'), 'utf8'), '{"secret":"from-user"}\n');
    assert.equal(fs.readFileSync(path.join(dst, 'passphrase.local.txt'), 'utf8'), 'user-real-pass\n');
    assert.equal(fs.existsSync(path.join(dst, 'passphrase.local.bak')), false);
    assert.equal(fs.existsSync(path.join(dst, 'evil-link')), false);
    assert.equal(stats.preserved.length, 3);

    const rmRes = removeDirPreservingLocal(dst, tmp);
    assert.equal(fs.existsSync(path.join(dst, 'SKILL.md')), false);
    assert.equal(fs.existsSync(path.join(dst, 'config.local.json')), true);
    assert.equal(fs.readFileSync(path.join(dst, 'passphrase.local.txt'), 'utf8'), 'user-real-pass\n');
    assert.equal(fs.existsSync(path.join(dst, 'issues.jsonl')), true);
    assert.equal(rmRes.preserved.length, 3);

    const hooksRaw = JSON.stringify({
      guard: {
        Stop: [
          { type: 'command', command: './bin/anti-stall-guard' },
          { type: 'command', command: './scripts/other.sh' },
        ],
      },
    });
    const once = rewriteHooksJsonForWindows(hooksRaw, ['anti-stall-guard']);
    assert.match(once, /\.\/bin\/anti-stall-guard\.exe/);
    assert.match(once, /\.\/scripts\/other\.sh/);
    assert.equal(rewriteHooksJsonForWindows(once, ['anti-stall-guard']), once);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('installBinaryAtomic replaces inode on POSIX and calls /usr/bin/codesign on darwin-arm64', () => {
  const tmp = makeTempDir();
  try {
    const src1 = path.join(tmp, 'src1');
    const src2 = path.join(tmp, 'src2');
    const dst = path.join(tmp, 'target-bin');
    fs.writeFileSync(src1, 'binary-v1');
    fs.writeFileSync(src2, 'binary-v2');

    const signCalls = [];
    const mockSpawn = (cmd, args) => {
      signCalls.push({ cmd, args });
      return { status: 0, stdout: '', stderr: '' };
    };

    installBinaryAtomic(src1, dst, { platformKey: 'darwin-arm64', spawnFn: mockSpawn });
    const ino1 = fs.statSync(dst).ino;
    installBinaryAtomic(src2, dst, { platformKey: 'darwin-arm64', spawnFn: mockSpawn });
    const ino2 = fs.statSync(dst).ino;

    assert.equal(fs.readFileSync(dst, 'utf8'), 'binary-v2');
    if (process.platform === 'darwin') {
      assert.equal(signCalls.length, 2);
      assert.equal(signCalls[0].cmd, '/usr/bin/codesign');
      assert.deepEqual(signCalls[0].args.slice(0, 3), ['--force', '--sign', '-']);
    }
    if (process.platform !== 'win32') {
      assert.notEqual(ino1, ino2);
    }

    const dirDst = path.join(tmp, 'real-dir');
    fs.mkdirSync(dirDst);
    assert.throws(
      () => installBinaryAtomic(src1, dirDst, { platformKey: 'linux-x64', skipCodesign: true }),
      /existing directory/,
    );
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('Windows wrappers harden against CWD hijack, DelayedExpansion, swallowed errorlevel, and Unicode quotes', () => {
  const tmp = makeTempDir();
  try {
    const scriptDir = path.join(tmp, "user's O\u2019Brien 100% dir");
    const binDir = path.join(tmp, 'bin');
    fs.mkdirSync(scriptDir, { recursive: true });
    const scriptPath = path.join(scriptDir, 'linear-idx');
    fs.writeFileSync(scriptPath, 'print("ok")\n');

    // SEC-6: dot bin names refused
    assert.throws(
      () => installBinEntry(scriptPath, binDir, '..', { platformKey: 'win32-x64', runtime: 'python3' }),
      /Invalid binary name/,
    );
    assert.throws(() => escapePowerShellSingle('bad\u2028path'), /Unsafe character/);

    const created = installBinEntry(scriptPath, binDir, 'linear-idx', {
      platformKey: 'win32-x64',
      runtime: 'python3',
    });
    assert.equal(created.length, 2);
    const cmdText = fs.readFileSync(path.join(binDir, 'linear-idx.cmd'), 'utf8');
    const ps1Text = fs.readFileSync(path.join(binDir, 'linear-idx.ps1'), 'utf8');

    assert.ok(cmdText.includes('setlocal DisableDelayedExpansion'));
    assert.ok(cmdText.includes('NoDefaultCurrentDirectoryInExePath=1'));
    assert.ok(cmdText.includes('$PATH:py'));
    assert.ok(cmdText.indexOf('$PATH:py') < cmdText.indexOf('$PATH:python'));
    assert.ok(cmdText.includes(':run_py\r\n'));
    assert.ok(cmdText.includes('100%% dir'));
    assert.doesNotMatch(cmdText, /if %errorlevel%==0 \(/);

    assert.ok(ps1Text.includes("user''s O\u2019\u2019Brien 100% dir"));
    assert.ok(ps1Text.indexOf('Get-Command py ') < ps1Text.indexOf('Get-Command python '));

    // Native .exe launcher preserves current_exe() inside module/bin
    const exePath = path.join(tmp, 'ecc-ref', 'bin', 'ecc-ref.exe');
    fs.mkdirSync(path.dirname(exePath), { recursive: true });
    fs.writeFileSync(exePath, 'mz');
    const exeLaunchers = installBinEntry(exePath, binDir, 'ecc-ref', { platformKey: 'win32-x64' });
    assert.equal(exeLaunchers.length, 2);
    assert.ok(fs.readFileSync(path.join(binDir, 'ecc-ref.cmd'), 'utf8').includes('ecc-ref.exe'));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('installBinEntry does not replace binary with self-symlink on case-different path', () => {
  if (process.platform === 'win32') return;
  const tmp = makeTempDir();
  try {
    const dir = path.join(tmp, 'MyBin');
    fs.mkdirSync(dir, { recursive: true });
    const file = path.join(dir, 'ecc-ref');
    fs.writeFileSync(file, 'real-binary');
    fs.chmodSync(file, 0o755);
    installBinEntry(file, process.platform === 'darwin' ? path.join(tmp, 'mybin') : dir, 'ecc-ref', {
      platformKey: 'darwin-arm64',
    });
    assert.equal(fs.lstatSync(file).isSymbolicLink(), false);
    assert.equal(fs.readFileSync(file, 'utf8'), 'real-binary');
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('resolveBinaryPath guards version mismatch, wrong-OS local checkout, relative env, and proto keys', () => {
  const manifest = loadManifest(REPO_ROOT);
  const tmp = makeTempDir();
  try {
    assert.equal(
      resolveBinaryPath('toString', { pkgRoot: tmp, manifest, platformKey: 'linux-x64' }).reason,
      'unknown-binary',
    );
    assert.equal(
      resolveBinaryPath('ecc-ref', { pkgRoot: tmp, manifest, platformKey: 'constructor' }).reason,
      'unsupported-platform',
    );

    // COR-7: local-checkout binary must NOT resolve when platformKey != hostPlatformKey
    const fakeLocalBin = path.join(tmp, 'adaptive-review', 'bin');
    createFakeBinDir(fakeLocalBin, ['ar-route']);
    const crossRes = resolveBinaryPath('ar-route', {
      pkgRoot: tmp,
      manifest,
      platformKey: 'linux-x64',
      hostPlatformKey: 'darwin-arm64',
      env: {},
      requireFn: { resolve: () => { throw new Error('missing'); } },
    });
    assert.equal(crossRes.ok, false);
    assert.equal(crossRes.reason, 'missing-binary');

    // SEC-14: relative MOCHAN_SKILLS_BIN_DIR is ignored
    const relRes = resolveBinaryPath('ar-route', {
      pkgRoot: tmp,
      manifest,
      platformKey: 'linux-x64',
      hostPlatformKey: 'darwin-arm64',
      env: { MOCHAN_SKILLS_BIN_DIR: './relative-bins' },
      requireFn: { resolve: () => { throw new Error('missing'); } },
    });
    assert.equal(relRes.ok, false);

    // SEC-8: optional platform package version mismatch refused
    const platDir = path.join(tmp, 'plat-pkg');
    createFakeBinDir(path.join(platDir, 'bin'), ['ar-route']);
    fs.writeFileSync(
      path.join(platDir, 'package.json'),
      JSON.stringify({ name: '@cmochance/mochan-skills-linux-x64', version: '0.0.9' }),
    );
    const mockReq = { resolve: () => path.join(platDir, 'package.json') };
    const mismatch = resolveBinaryPath('ar-route', {
      pkgRoot: tmp,
      pkgVersion: '0.1.0',
      manifest,
      platformKey: 'linux-x64',
      hostPlatformKey: 'darwin-arm64',
      env: {},
      requireFn: mockReq,
    });
    assert.equal(mismatch.ok, false);
    assert.equal(mismatch.reason, 'version-mismatch');

    // Exact matching version succeeds
    fs.writeFileSync(
      path.join(platDir, 'package.json'),
      JSON.stringify({ name: '@cmochance/mochan-skills-linux-x64', version: '0.1.0' }),
    );
    const matched = resolveBinaryPath('ar-route', {
      pkgRoot: tmp,
      pkgVersion: '0.1.0',
      manifest,
      platformKey: 'linux-x64',
      hostPlatformKey: 'darwin-arm64',
      env: {},
      requireFn: mockReq,
      requireExec: true,
    });
    assert.equal(matched.ok, true);
    assert.equal(matched.source, 'platform-package');
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('Windows PATH parsing splits on semicolons and strips quotes', () => {
  const tmp = makeTempDir();
  try {
    const dirA = path.join(tmp, 'dir A');
    fs.mkdirSync(dirA, { recursive: true });
    fs.writeFileSync(path.join(dirA, 'tool.CMD'), '@echo ok\r\n');
    const winEnv = { PATH: `"${dirA}";C:\\Windows\\System32`, PATHEXT: '.EXE;.CMD' };
    assert.equal(isDirOnPath(dirA, winEnv, true), true);
    assert.equal(findExecutableOnPath(['tool'], winEnv, true), path.join(dirA, 'tool.CMD'));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('A-04: loadInstalledState fails closed on corrupt/unreadable/dangling state and callers preserve disk', () => {
  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);
  const tmp = makeTempDir();
  try {
    const f = path.join(tmp, 'installed.json');

    // Missing state file (ENOENT) returns empty null-prototype modules map
    const emptyState = loadInstalledState(f);
    assert.equal(emptyState.schemaVersion, 1);
    assert.deepEqual(Object.keys(emptyState.modules), []);
    assert.equal(Object.getPrototypeOf(emptyState.modules), null);

    // Corrupt JSON, invalid shapes, and non-object module entries fail closed as Corrupt install state
    const corruptPayloads = [
      '{bad json',
      '',
      'null',
      '[]',
      '{}',
      '{"modules":null}',
      '{"modules":[]}',
      '{"modules":"bad"}',
      '{"schemaVersion":1,"modules":{"modA":null}}',
      '{"schemaVersion":1,"modules":{"modA":[]}}',
      '{"schemaVersion":1,"modules":{"modA":"corrupt"}}',
    ];
    for (const bad of corruptPayloads) {
      fs.writeFileSync(f, bad);
      assert.throws(() => loadInstalledState(f), /Corrupt install state/);
    }

    // COR-F1 + SEC-F5: unsupported schemaVersion checked before v1 modules shape and safe on non-coercible objects
    for (const unsupported of [
      '{"schemaVersion":2,"modules":{}}',
      '{"schemaVersion":2,"packages":{}}',
      '{"schemaVersion":2,"modules":[]}',
      '{"schemaVersion":{"toString":null,"valueOf":null},"modules":{}}',
    ]) {
      fs.writeFileSync(f, unsupported);
      assert.throws(() => loadInstalledState(f), /Unsupported install state schemaVersion/);
    }

    // Directory at stateFile (EISDIR) fails closed
    const dirState = path.join(tmp, 'state-as-dir');
    fs.mkdirSync(dirState);
    assert.throws(() => loadInstalledState(dirState), /Failed to read install state/);

    if (process.platform !== 'win32') {
      // Dangling symlink fails closed instead of silently overwriting the symlink
      const danglingState = path.join(tmp, 'dangling-installed.json');
      fs.symlinkSync(path.join(tmp, 'missing-target.json'), danglingState);
      assert.throws(() => loadInstalledState(danglingState), /Failed to read install state/);

      // Unreadable state file (EACCES) fails closed (non-root)
      if (typeof process.getuid === 'function' && process.getuid() !== 0) {
        const lockedState = path.join(tmp, 'locked-installed.json');
        fs.writeFileSync(lockedState, '{"schemaVersion":1,"modules":{}}\n');
        fs.chmodSync(lockedState, 0o000);
        try {
          assert.throws(() => loadInstalledState(lockedState), /Failed to read install state/);
        } finally {
          fs.chmodSync(lockedState, 0o644);
        }
      }
    }

    // Mutating callers (applyInstallPlan / runUninstall / getExistingPrimarySkillDirs) fail closed
    // without touching disk or overwriting corrupt installed.json
    const corruptHome = path.join(tmp, 'corrupt-home');
    const paths = resolvePaths({ homeDir: corruptHome, platformKey: 'linux-x64', env: {} });
    fs.mkdirSync(path.dirname(paths.stateFile), { recursive: true });
    const corruptPayload = '{truncated-by-crash';
    fs.writeFileSync(paths.stateFile, corruptPayload);

    assert.throws(() => getExistingPrimarySkillDirs(paths.stateFile, paths, {}), /Corrupt install state/);

    const plan = buildInstallPlan(manifest, {
      modules: ['tdd-workflow'],
      targets: ['agy'],
      platformKey: 'linux-x64',
      paths,
    });
    assert.throws(
      () =>
        applyInstallPlan(plan, {
          pkgRoot: REPO_ROOT,
          pkgVersion: pkg.version,
          manifest,
          dryRun: true,
          skipPluginCli: true,
          env: {},
        }),
      /Corrupt install state/,
    );
    assert.throws(
      () => applyInstallPlan(plan, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env: {} }),
      /Corrupt install state/,
    );
    assert.equal(fs.readFileSync(paths.stateFile, 'utf8'), corruptPayload);
    assert.equal(fs.existsSync(path.join(corruptHome, '.gemini', 'config', 'skills', 'tdd-workflow')), false);

    assert.throws(() => runUninstall({ paths, all: true, env: {} }), /Corrupt install state/);
    assert.equal(fs.readFileSync(paths.stateFile, 'utf8'), corruptPayload);

    // runDoctor reports stateError with ok=false and installedCount=null while keeping diagnostics
    const doc = runDoctor({
      pkgRoot: REPO_ROOT,
      pkgVersion: pkg.version,
      manifest,
      platformKey: 'linux-x64',
      paths,
      env: {},
    });
    assert.equal(doc.ok, false);
    assert.equal(doc.installedCount, null);
    assert.match(doc.stateError || '', /Corrupt install state/);

    // CLI subprocesses exit 1 on corrupt installed.json and leave the file untouched
    const cli = path.join(REPO_ROOT, 'cli', 'mochan-skills.mjs');
    const baseEnv = { ...process.env };
    delete baseEnv.MOCHAN_SKILLS_HOME;
    delete baseEnv.MOCHAN_SKILLS_BIN_DIR;
    const cliEnv = { ...baseEnv, MOCHAN_SKILLS_PLATFORM: 'linux-x64', MOCHAN_SKILLS_TEST_HOME: corruptHome };
    for (const args of [
      ['list', '--json'],
      ['install', 'tdd-workflow', '--dry-run', '--json'],
      ['update', '--json'],
      ['uninstall', '--all', '--json'],
      ['doctor', '--json'],
    ]) {
      const r = spawnSync(process.execPath, [cli, ...args], { encoding: 'utf8', env: cliEnv });
      assert.equal(r.status, 1, `expected exit 1 for ${args.join(' ')}, got ${r.status}: ${r.stdout}${r.stderr}`);
      const out = JSON.parse(r.stdout);
      assert.equal(out.ok, false);
      assert.equal(fs.readFileSync(paths.stateFile, 'utf8'), corruptPayload);
    }

    // Native shims stay resilient on corrupt installed.json (read-only, never overwrite state)
    if (process.platform !== 'win32') {
      const fakeBins = path.join(tmp, 'shim-bins');
      createFakeBinDir(fakeBins, ['ar-route']);
      const uiStub = path.join(fakeBins, 'ui-atlas');
      fs.writeFileSync(
        uiStub,
        '#!/bin/sh\nprintf "SKILL_ROOT=%s\\n" "${UI_ATLAS_SKILL_ROOT-__UNSET__}"\n',
        'utf8',
      );
      fs.chmodSync(uiStub, 0o755);

      const shimEnv = { ...cliEnv, HOME: corruptHome, MOCHAN_SKILLS_BIN_DIR: fakeBins };
      delete shimEnv.UI_ATLAS_SKILL_ROOT;

      // ar-route does not consume state: zero warning, exit 0
      const arRun = spawnSync(process.execPath, [path.join(REPO_ROOT, 'cli', 'shims', 'ar-route.mjs'), '--version'], {
        encoding: 'utf8',
        env: shimEnv,
      });
      assert.equal(arRun.status, 0, arRun.stderr);
      assert.equal(arRun.stderr, '');

      // ui-atlas consumes state: warns on stderr, falls back to bundled skill dir, does not touch installed.json
      const uiRun = spawnSync(process.execPath, [path.join(REPO_ROOT, 'cli', 'shims', 'ui-atlas.mjs'), 'doctor'], {
        encoding: 'utf8',
        env: shimEnv,
      });
      assert.equal(uiRun.status, 0, uiRun.stderr);
      assert.match(uiRun.stderr, /WARN:.*Corrupt install state/);
      assert.equal(uiRun.stdout.trim(), `SKILL_ROOT=${path.join(REPO_ROOT, 'ui-atlas')}`);
      assert.equal(fs.readFileSync(paths.stateFile, 'utf8'), corruptPayload);
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('A-04: scriptBins chmodSync warns only on ENOTSUP/EOPNOTSUPP and fails closed on ENOENT/EACCES/symlink escape', () => {
  if (process.platform === 'win32') return;
  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);
  const tmp = makeTempDir();
  try {
    // 1. ENOTSUP / EOPNOTSUPP emits warning and still installs bin link
    for (const code of ['ENOTSUP', 'EOPNOTSUPP']) {
      const home = path.join(tmp, `home-${code}`);
      const paths = resolvePaths({ homeDir: home, platformKey: 'linux-x64', env: {} });
      const plan = buildInstallPlan(manifest, {
        modules: ['linear-index'],
        targets: ['agy'],
        platformKey: 'linux-x64',
        paths,
      });
      const res = applyInstallPlan(plan, {
        pkgRoot: REPO_ROOT,
        pkgVersion: pkg.version,
        manifest,
        skipPluginCli: true,
        env: {},
        chmodFn: () => {
          const err = new Error(`mock ${code}`);
          err.code = code;
          throw err;
        },
      });
      assert.equal(res.ok, true);
      assert.ok(res.warnings.some((w) => w.includes(code)));
      assert.ok(fs.lstatSync(path.join(paths.binDir, 'linear-idx')).isSymbolicLink());
    }

    // 2. EACCES / EPERM fails closed and does not record the failed module
    for (const code of ['EACCES', 'EPERM']) {
      const home = path.join(tmp, `home-${code}`);
      const paths = resolvePaths({ homeDir: home, platformKey: 'linux-x64', env: {} });
      const plan = buildInstallPlan(manifest, {
        modules: ['linear-index'],
        targets: ['agy'],
        platformKey: 'linux-x64',
        paths,
      });
      assert.throws(
        () =>
          applyInstallPlan(plan, {
            pkgRoot: REPO_ROOT,
            pkgVersion: pkg.version,
            manifest,
            skipPluginCli: true,
            env: {},
            chmodFn: () => {
              const err = new Error(`mock ${code}`);
              err.code = code;
              throw err;
            },
          }),
        new RegExp(`Failed to chmod script.*${code}`),
      );
      assert.equal(fs.existsSync(paths.stateFile), false);
    }

    // 3. Real ENOENT on missing script in existing primarySkillDir fails loudly (no broken dangling bin link)
    const homeMissing = path.join(tmp, 'home-missing-script');
    const pathsMissing = resolvePaths({ homeDir: homeMissing, platformKey: 'linux-x64', env: {} });
    const pInit = buildInstallPlan(manifest, {
      modules: ['linear-index'],
      targets: ['agy'],
      platformKey: 'linux-x64',
      paths: pathsMissing,
    });
    applyInstallPlan(pInit, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env: {} });
    const agySkillDir = path.join(homeMissing, '.gemini', 'config', 'skills', 'linear-index');
    const agyScript = path.join(agySkillDir, 'scripts', 'linear-idx');
    fs.rmSync(agyScript);
    fs.rmSync(path.join(pathsMissing.binDir, 'linear-idx'));

    const existingPrimary = getExistingPrimarySkillDirs(pathsMissing.stateFile, pathsMissing, {});
    const pInc = buildInstallPlan(manifest, {
      modules: ['linear-index'],
      targets: ['claude'],
      platformKey: 'linux-x64',
      paths: pathsMissing,
      existingPrimarySkillDirs: existingPrimary,
    });
    assert.throws(
      () => applyInstallPlan(pInc, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env: {} }),
      /Script binary entry.*not accessible.*ENOENT/,
    );
    assert.equal(fs.existsSync(path.join(pathsMissing.binDir, 'linear-idx')), false);

    // COR-F2: directory at script entry is rejected before chmodFn / installBinEntry
    fs.mkdirSync(agyScript);
    assert.throws(
      () => applyInstallPlan(pInc, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env: {} }),
      /must be a regular file/,
    );
    fs.rmdirSync(agyScript);

    // SEC-F4 (a): intra-skill symlink (scripts/linear-idx -> ../config.local.json) is refused before chmodFn
    const intraSecret = path.join(agySkillDir, 'config.local.json');
    fs.writeFileSync(intraSecret, '{"token":"keep-0600"}\n', { mode: 0o600 });
    fs.symlinkSync(path.join('..', 'config.local.json'), agyScript);
    assert.throws(
      () => applyInstallPlan(pInc, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env: {} }),
      /Refusing symlink script binary entry/,
    );
    assert.equal(fs.statSync(intraSecret).mode & 0o777, 0o600);
    fs.rmSync(agyScript);

    // 4. Symlink escape inside existing primarySkillDir is blocked before chmodSync
    const outsideVictim = path.join(tmp, 'outside-victim.sh');
    fs.writeFileSync(outsideVictim, '#!/bin/sh\n', { mode: 0o600 });
    fs.symlinkSync(outsideVictim, agyScript);
    assert.throws(
      () => applyInstallPlan(pInc, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env: {} }),
      /Path traversal/,
    );
    assert.equal(fs.statSync(outsideVictim).mode & 0o777, 0o600);
    fs.rmSync(agyScript);

    // SEC-F4 (b) + COR-F2: Windows target fails closed on missing script and dangling outside symlink
    const winHome = path.join(tmp, 'home-win-script');
    const winPaths = resolvePaths({ homeDir: winHome, platformKey: 'win32-x64', env: {} });
    const winInit = buildInstallPlan(manifest, {
      modules: ['linear-index'],
      targets: ['agy'],
      platformKey: 'win32-x64',
      paths: winPaths,
    });
    applyInstallPlan(winInit, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env: {} });
    const winScript = path.join(winHome, '.gemini', 'config', 'skills', 'linear-index', 'scripts', 'linear-idx');
    fs.rmSync(winScript);
    fs.rmSync(path.join(winPaths.binDir, 'linear-idx.cmd'));
    fs.rmSync(path.join(winPaths.binDir, 'linear-idx.ps1'));
    const winExisting = getExistingPrimarySkillDirs(winPaths.stateFile, winPaths, {});
    const winInc = buildInstallPlan(manifest, {
      modules: ['linear-index'],
      targets: ['claude'],
      platformKey: 'win32-x64',
      paths: winPaths,
      existingPrimarySkillDirs: winExisting,
    });
    assert.throws(
      () => applyInstallPlan(winInc, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env: {} }),
      /Script binary entry.*not accessible.*ENOENT/,
    );
    assert.equal(fs.existsSync(path.join(winPaths.binDir, 'linear-idx.cmd')), false);
    fs.symlinkSync(path.join(tmp, 'outside-nonexistent.py'), winScript);
    assert.throws(
      () => applyInstallPlan(winInc, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env: {} }),
      /Refusing symlink script binary entry/,
    );

    // SEC-F4 (d): symlinked primarySkillDir is rejected by getExistingPrimarySkillDirs and applyInstallPlan
    const siblingSkillDir = path.join(homeMissing, '.gemini', 'config', 'skills', 'sibling-skill');
    fs.mkdirSync(path.join(siblingSkillDir, 'scripts'), { recursive: true });
    fs.writeFileSync(path.join(siblingSkillDir, 'SKILL.md'), '---\nname: sibling\ndescription: x\n---\n');
    const siblingScript = path.join(siblingSkillDir, 'scripts', 'linear-idx');
    fs.writeFileSync(siblingScript, '#!/bin/sh\n', { mode: 0o600 });
    fs.rmSync(agySkillDir, { recursive: true, force: true });
    fs.symlinkSync(siblingSkillDir, agySkillDir);
    assert.equal(getExistingPrimarySkillDirs(pathsMissing.stateFile, pathsMissing, {}).has('linear-index'), false);
    assert.throws(
      () => applyInstallPlan(pInc, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env: {} }),
      /existing symlink/,
    );
    assert.equal(fs.statSync(siblingScript).mode & 0o777, 0o600);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('A-08 + SEC-F1/F2/F3/F5: uninstall & fs-safe block flat strings, bad ownerKind, non-bin/preserved paths, symlink .., trailing /, and non-coercible JSON', () => {
  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);
  const tmp = makeTempDir();
  try {
    const home = path.join(tmp, 'home');
    const fakeBins = path.join(tmp, 'bins');
    createFakeBinDir(fakeBins, ['agy-stats']);
    const env = { MOCHAN_SKILLS_BIN_DIR: fakeBins };
    const paths = resolvePaths({ homeDir: home, platformKey: 'linux-x64', env });

    const plan = buildInstallPlan(manifest, {
      modules: ['agy-stats'],
      targets: ['agy'],
      platformKey: 'linux-x64',
      paths,
      env,
    });
    applyInstallPlan(plan, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env });

    // Plant victim files inside trusted roots to prove flat strings, bad ownerKinds,
    // non-bin skill/plugin paths, and preserved files inside bin/ are NOT trusted
    const otherSkillDir = path.join(home, '.gemini', 'config', 'skills', 'other-skill');
    const otherSkillVictim = path.join(otherSkillDir, 'config.local.json');
    const otherSkillBinPreserved = path.join(otherSkillDir, 'bin', 'config.local.json');
    fs.mkdirSync(path.dirname(otherSkillBinPreserved), { recursive: true });
    fs.writeFileSync(otherSkillVictim, '{"keep":"skill-victim"}');
    fs.writeFileSync(otherSkillBinPreserved, '{"keep":"bin-preserved"}');

    const pluginVictim = path.join(paths.pluginsStagingDir, 'agy-worktree', 'config.local.json');
    fs.mkdirSync(path.dirname(pluginVictim), { recursive: true });
    fs.writeFileSync(pluginVictim, '{"keep":"plugin-victim"}');

    fs.mkdirSync(paths.managedBinDir, { recursive: true });
    const missingTargetVictim = path.join(paths.managedBinDir, 'missing-target-victim');
    const bogusKindVictim = path.join(paths.managedBinDir, 'bogus-kind-victim');
    const validManagedBin = path.join(paths.managedBinDir, 'legit-managed-bin');
    fs.writeFileSync(missingTargetVictim, 'keep-1');
    fs.writeFileSync(bogusKindVictim, 'keep-2');
    fs.writeFileSync(validManagedBin, 'remove-me');

    const state = loadInstalledState(paths.stateFile);
    state.modules['agy-stats'].managedBins.push(
      otherSkillVictim,
      { path: otherSkillVictim, ownerKind: 'skill', target: 'agy' },
      { path: otherSkillBinPreserved, ownerKind: 'skill', target: 'agy' },
      { path: pluginVictim, ownerKind: 'plugin', target: null },
      { path: missingTargetVictim, ownerKind: 'skill', target: null },
      { path: bogusKindVictim, ownerKind: 'bogus', target: null },
      { path: { toString: null, valueOf: null }, ownerKind: 'managed', target: null },
      { path: validManagedBin, ownerKind: 'managed', target: null },
    );

    // SEC-F1 + SEC-F2: symlink + .. escape and trailing '/' symlink dereference vectors on POSIX
    const outsideBase = path.join(tmp, 'outside-project');
    const outsideNested = path.join(outsideBase, 'dev-repo');
    const outsideSecret = path.join(outsideBase, 'secrets.env');
    const outsideTrailDir = path.join(tmp, 'outside-trail');
    const outsideTrailFile = path.join(outsideTrailDir, 'important.txt');
    let devLink = null;
    let trailLink = null;
    if (process.platform !== 'win32') {
      fs.mkdirSync(outsideNested, { recursive: true });
      fs.writeFileSync(outsideSecret, 'TOP-SECRET');
      fs.mkdirSync(outsideTrailDir, { recursive: true });
      fs.writeFileSync(outsideTrailFile, 'DO-NOT-WIPE');

      const skillsRoot = path.join(home, '.gemini', 'config', 'skills');
      devLink = path.join(skillsRoot, 'dev-skill');
      trailLink = path.join(skillsRoot, 'trail-skill');
      fs.symlinkSync(outsideNested, devLink);
      fs.symlinkSync(outsideTrailDir, trailLink);

      // Direct assertInsideRoot & removeDirPreservingLocal guards
      assert.throws(
        () => assertInsideRoot(skillsRoot, `${devLink}/../secrets.env`, { strictChild: true, allowLeafSymlink: true }),
        /Path traversal/,
      );
      assert.throws(
        () => assertInsideRoot(skillsRoot, `${trailLink}/`, { strictChild: true, allowLeafSymlink: true }),
        /Path traversal/,
      );
      assert.throws(() => removeDirPreservingLocal(`${trailLink}/`, skillsRoot), /Path traversal/);
      assert.throws(() => removeDirPreservingLocal(`${trailLink}/.`, skillsRoot), /Path traversal/);
      assert.equal(fs.readFileSync(outsideTrailFile, 'utf8'), 'DO-NOT-WIPE');

      state.modules['agy-stats'].managedBins.push({
        path: `${devLink}/../secrets.env`,
        ownerKind: 'skill',
        target: 'agy',
      });
      state.modules['agy-stats'].skillDirs.push(
        { target: 'agy', destDir: `${trailLink}/` },
        { target: 'agy', destDir: `${trailLink}/.` },
      );
    }

    // R2-F1: assertInsideRoot and runDoctor handle non-coercible objects without TypeError
    assert.throws(() => assertInsideRoot(tmp, { toString: null, valueOf: null }), /Path traversal/);
    state.modules['agy-stats'].skillDirs.push({ target: 'agy', destDir: { toString: null, valueOf: null } });
    state.modules['agy-stats'].agentFiles.push({ target: 'agy', destPath: { toString: null, valueOf: null } });
    state.modules['agy-stats'].pluginStagingDir = { toString: null, valueOf: null };

    saveInstalledState(paths.stateFile, state);

    // runDoctor ignores legacy flat strings and non-string path entries without throwing
    const doc = runDoctor({ pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, platformKey: 'linux-x64', paths, env });
    assert.equal(doc.stateError, null);
    assert.deepEqual(doc.stateDrift, []);

    // SEC-F5: runUninstall must NOT throw TypeError on non-coercible object and must finish cleanly
    const res = runUninstall({ paths, modules: ['agy-stats'], env });
    assert.equal(res.ok, false);
    const refusedMbWarnings = res.warnings.filter((w) => w.includes('Refused to delete untrusted managed binary path'));
    assert.equal(refusedMbWarnings.length, process.platform === 'win32' ? 7 : 8);
    assert.equal(fs.existsSync(otherSkillVictim), true);
    assert.equal(fs.existsSync(otherSkillBinPreserved), true);
    assert.equal(fs.existsSync(pluginVictim), true);
    assert.equal(fs.existsSync(missingTargetVictim), true);
    assert.equal(fs.existsSync(bogusKindVictim), true);
    assert.equal(fs.existsSync(validManagedBin), false);
    if (process.platform !== 'win32') {
      assert.equal(fs.readFileSync(outsideSecret, 'utf8'), 'TOP-SECRET');
      assert.equal(fs.readFileSync(outsideTrailFile, 'utf8'), 'DO-NOT-WIPE');
      assert.equal(fs.lstatSync(trailLink).isSymbolicLink(), true);
    }
    // State persisted cleanly after uninstall (agy-stats removed because no valid remaining paths failed)
    assert.equal(Object.hasOwn(loadInstalledState(paths.stateFile).modules, 'agy-stats'), false);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('B-05: unlinkIfSymlinkToDir tolerates ENOENT/ELOOP/ENOTDIR, unlinks dir symlinks safely, and propagates EACCES', () => {
  if (process.platform === 'win32') return;
  const tmp = makeTempDir();
  try {
    // 1. Dangling symlink (ENOENT) is safely replaced by writeFileAtomic
    const dangling = path.join(tmp, 'dangling-dst');
    fs.symlinkSync(path.join(tmp, 'does-not-exist'), dangling);
    writeFileAtomic(dangling, 'fresh-1');
    assert.equal(fs.lstatSync(dangling).isFile(), true);
    assert.equal(fs.readFileSync(dangling, 'utf8'), 'fresh-1');

    // 2. Self-loop symlink (ELOOP) is safely replaced by writeFileAtomic
    const loop = path.join(tmp, 'loop-dst');
    fs.symlinkSync(loop, loop);
    writeFileAtomic(loop, 'fresh-2');
    assert.equal(fs.lstatSync(loop).isFile(), true);
    assert.equal(fs.readFileSync(loop, 'utf8'), 'fresh-2');

    // 3. Symlink through regular file (ENOTDIR) is safely replaced by copyFileAtomic
    const regularFile = path.join(tmp, 'reg.txt');
    fs.writeFileSync(regularFile, 'src-content');
    const notDirLink = path.join(tmp, 'notdir-dst');
    fs.symlinkSync(path.join(regularFile, 'impossible-child'), notDirLink);
    copyFileAtomic(regularFile, notDirLink);
    assert.equal(fs.lstatSync(notDirLink).isFile(), true);
    assert.equal(fs.readFileSync(notDirLink, 'utf8'), 'src-content');

    // 4. Symlink to real directory is unlinked before replacement without harming target dir contents
    const targetDir = path.join(tmp, 'real-dir');
    fs.mkdirSync(targetDir);
    const sentinel = path.join(targetDir, 'keep.txt');
    fs.writeFileSync(sentinel, 'untouched');
    const dirLink = path.join(tmp, 'dir-link');
    fs.symlinkSync(targetDir, dirLink);
    installSymlinkAtomic(regularFile, dirLink);
    assert.equal(fs.readlinkSync(dirLink), regularFile);
    assert.equal(fs.readFileSync(sentinel, 'utf8'), 'untouched');

    if (typeof process.getuid === 'function' && process.getuid() !== 0) {
      // 5. statSync EACCES is propagated (not swallowed)
      const lockedTargetParent = path.join(tmp, 'locked-target');
      const innerDir = path.join(lockedTargetParent, 'sub');
      fs.mkdirSync(innerDir, { recursive: true });
      const lockedLink = path.join(tmp, 'link-into-locked');
      fs.symlinkSync(innerDir, lockedLink);
      fs.chmodSync(lockedTargetParent, 0o000);
      try {
        assert.throws(() => writeFileAtomic(lockedLink, 'should-fail'), (err) => err?.code === 'EACCES');
      } finally {
        fs.chmodSync(lockedTargetParent, 0o755);
      }

      // 6. rmSync EACCES on symlink-to-dir inside read-only parent is propagated
      assert.equal(typeof fsSafe.unlinkIfSymlinkToDir, 'function');
      const roParent = path.join(tmp, 'ro-parent');
      fs.mkdirSync(roParent);
      const roLink = path.join(roParent, 'link-to-dir');
      fs.symlinkSync(targetDir, roLink);
      const existingStat = fs.lstatSync(roLink);
      fs.chmodSync(roParent, 0o555);
      try {
        assert.throws(() => fsSafe.unlinkIfSymlinkToDir(roLink, existingStat), (err) => err?.code === 'EACCES');
      } finally {
        fs.chmodSync(roParent, 0o755);
      }
      assert.equal(fs.lstatSync(roLink).isSymbolicLink(), true);
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('applyInstallPlan fails fast on missing binary without mutating disk (isolated pkgRoot)', () => {
  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);
  const tmp = makeTempDir();
  try {
    const fakePkgRoot = path.join(tmp, 'pkg');
    fs.mkdirSync(fakePkgRoot, { recursive: true });
    const paths = resolvePaths({ homeDir: path.join(tmp, 'home'), platformKey: 'linux-x64', env: {} });
    const plan = buildInstallPlan(manifest, {
      modules: ['adaptive-review', 'tdd-workflow'],
      targets: ['agy'],
      platformKey: 'linux-x64',
      paths,
    });
    const res = applyInstallPlan(plan, {
      pkgRoot: fakePkgRoot,
      pkgVersion: pkg.version,
      manifest,
      env: {},
      requireFn: { resolve: () => { throw new Error('missing'); } },
    });
    assert.equal(res.ok, false);
    assert.equal(res.missingBins.length, 1);
    assert.equal(res.missingBins[0].binName, 'ar-route');
    assert.equal(fs.existsSync(path.join(tmp, 'home', '.gemini', 'config', 'skills', 'tdd-workflow')), false);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('end-to-end install (agy-worktree, per-module bins, incremental primarySkillDir, tampered uninstall, win32)', () => {
  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);
  const tmp = makeTempDir();
  try {
    const homePosix = path.join(tmp, 'home-posix');
    const fakeBins = path.join(tmp, 'fake-bins-posix');
    createFakeBinDir(fakeBins, [
      'anti-stall-guard',
      'worktree-guard',
      'agy-wt',
      'ar-route',
      'agy-stats',
      'agy-statusline',
      'ecc-ref',
    ]);
    const fakePathDir = path.join(tmp, 'fake-path');
    createFakeBinDir(fakePathDir, ['agy']);

    const envPosix = { MOCHAN_SKILLS_BIN_DIR: fakeBins, PATH: fakePathDir };
    const pathsPosix = resolvePaths({ homeDir: homePosix, platformKey: 'linux-x64', env: envPosix });

    // Pre-create user config.local.json inside linear-index destination
    const linearAgyDir = path.join(homePosix, '.gemini', 'config', 'skills', 'linear-index');
    fs.mkdirSync(linearAgyDir, { recursive: true });
    fs.writeFileSync(path.join(linearAgyDir, 'config.local.json'), '{"default_team":"CHX"}\n');

    let wtBinExistedDuringValidate = false;
    const spawned = [];
    const mockSpawn = (cmd, args) => {
      spawned.push({ cmd: path.basename(cmd), args });
      if (args[1] === 'validate' && args[2].endsWith('agy-worktree')) {
        wtBinExistedDuringValidate =
          fs.existsSync(path.join(args[2], 'bin', 'agy-wt')) &&
          fs.existsSync(path.join(args[2], 'bin', 'worktree-guard'));
      }
      return { status: 0, stdout: 'ok', stderr: '' };
    };

    const plan1 = buildInstallPlan(manifest, {
      modules: ['agy-worktree', 'adaptive-review', 'agy-stats', 'agy-statusline', 'ecc-ref', 'linear-index'],
      targets: ['agy'],
      platformKey: 'linux-x64',
      paths: pathsPosix,
      env: envPosix,
    });
    const res1 = applyInstallPlan(plan1, {
      pkgRoot: REPO_ROOT,
      pkgVersion: pkg.version,
      manifest,
      env: envPosix,
      spawnFn: mockSpawn,
    });
    assert.equal(res1.ok, true);
    // COR-2: both agy-wt and worktree-guard staged BEFORE `agy plugin validate --strict`
    assert.equal(wtBinExistedDuringValidate, true);
    if (process.platform !== 'win32') {
      assert.equal(
        fs.readlinkSync(path.join(pathsPosix.binDir, 'agy-wt')),
        path.join(pathsPosix.pluginsStagingDir, 'agy-worktree', 'bin', 'agy-wt'),
      );
    }
    // COR-3: agy-statusline and ecc-ref live in separate <skillDir>/bin/ dirs
    assert.ok(fs.existsSync(path.join(homePosix, '.gemini', 'config', 'skills', 'agy-statusline', 'bin', 'agy-statusline')));
    assert.ok(fs.existsSync(path.join(homePosix, '.gemini', 'config', 'skills', 'ecc-ref', 'bin', 'ecc-ref')));
    assert.ok(fs.existsSync(path.join(homePosix, '.gemini', 'config', 'skills', 'stats', 'bin', 'agy-stats')));
    assert.equal(fs.existsSync(path.join(pathsPosix.managedBinDir, 'ecc-ref')), false);

    // COR-12: failed `agy plugin validate` on re-install flips pluginRegistered back to false
    const wtPlanFail = buildInstallPlan(manifest, {
      modules: ['agy-worktree'],
      targets: ['agy'],
      platformKey: 'linux-x64',
      paths: pathsPosix,
      env: envPosix,
    });
    const resFail = applyInstallPlan(wtPlanFail, {
      pkgRoot: REPO_ROOT,
      pkgVersion: pkg.version,
      manifest,
      env: envPosix,
      spawnFn: () => ({ status: 1, stdout: '', stderr: 'bad plugin' }),
    });
    assert.equal(resFail.warnings.length, 1);
    assert.equal(loadInstalledState(pathsPosix.stateFile).modules['agy-worktree'].pluginRegistered, false);

    // COR-9: incremental install of linear-index to claude keeps agy as primarySkillDir
    const existingPrimary = getExistingPrimarySkillDirs(pathsPosix.stateFile, pathsPosix, envPosix);
    const plan2 = buildInstallPlan(manifest, {
      modules: ['linear-index', 'adaptive-review'],
      targets: ['claude'],
      platformKey: 'linux-x64',
      paths: pathsPosix,
      existingPrimarySkillDirs: existingPrimary,
      env: envPosix,
    });
    applyInstallPlan(plan2, {
      pkgRoot: REPO_ROOT,
      pkgVersion: pkg.version,
      manifest,
      env: envPosix,
      skipPluginCli: true,
    });
    if (process.platform !== 'win32') {
      assert.equal(
        fs.readlinkSync(path.join(pathsPosix.binDir, 'linear-idx')),
        path.join(linearAgyDir, 'scripts', 'linear-idx'),
      );
    }

    // COR-10: doctor flags missing agentFile and returns ok=false on unsupported platform
    const agentFile = path.join(homePosix, '.gemini', 'config', 'agents', 'security-reviewer.md');
    fs.rmSync(agentFile);
    const docDrift = runDoctor({
      pkgRoot: REPO_ROOT,
      pkgVersion: pkg.version,
      manifest,
      platformKey: 'linux-x64',
      paths: pathsPosix,
      env: envPosix,
    });
    assert.ok(docDrift.stateDrift.some((d) => d.missing === agentFile));
    const docUnsup = runDoctor({
      pkgRoot: REPO_ROOT,
      pkgVersion: pkg.version,
      manifest,
      platformKey: 'freebsd-x64',
      paths: pathsPosix,
      env: envPosix,
    });
    assert.equal(docUnsup.ok, false);

    // SEC-1: tamper installed.json with rootDir="/" pointing to an outside victim file
    const victimDir = path.join(tmp, 'victim-ssh');
    fs.mkdirSync(victimDir, { recursive: true });
    const victimFile = path.join(victimDir, 'id_ed25519');
    fs.writeFileSync(victimFile, 'DO-NOT-DELETE');
    const tampered = loadInstalledState(pathsPosix.stateFile);
    tampered.modules['adaptive-review'].skillDirs.push({
      target: 'agy',
      rootDir: '/',
      destDir: victimDir,
    });
    tampered.modules['adaptive-review'].agentFiles.push({
      target: 'agy',
      rootDir: '/',
      destPath: victimFile,
    });
    saveInstalledState(pathsPosix.stateFile, tampered);

    // Uninstall prototype key 'toString' does not remove anything
    const protoUn = runUninstall({ paths: pathsPosix, modules: ['toString'], env: envPosix });
    assert.equal(protoUn.removed.length, 0);
    assert.deepEqual(protoUn.notInstalled, ['toString']);

    // Uninstall with mismatched --bin-dir warns and retains the existing bin link (COR-8)
    const wrongBinPaths = resolvePaths({
      homeDir: homePosix,
      binDir: path.join(tmp, 'other-bin'),
      platformKey: 'linux-x64',
      env: envPosix,
    });
    const wrongRes = runUninstall({ paths: wrongBinPaths, modules: ['agy-stats'], env: envPosix });
    assert.equal(wrongRes.ok, false);
    assert.ok(wrongRes.warnings.some((w) => w.includes('Refused to delete bin entry')));
    assert.ok(loadInstalledState(pathsPosix.stateFile).modules['agy-stats']);

    // Full uninstall refuses deleting victimDir/victimFile AND preserves linear-index/config.local.json
    const unAll = runUninstall({ paths: pathsPosix, all: true, env: envPosix });
    assert.equal(unAll.ok, false); // warnings emitted for tampered paths
    assert.equal(fs.existsSync(victimFile), true);
    assert.equal(fs.readFileSync(victimFile, 'utf8'), 'DO-NOT-DELETE');
    assert.equal(fs.existsSync(path.join(linearAgyDir, 'config.local.json')), true);
    assert.equal(fs.existsSync(path.join(linearAgyDir, 'SKILL.md')), false);

    // Simulated win32-x64 lifecycle: hooks.json -> .exe + .cmd/.ps1 launchers (preserving current_exe())
    const homeWin = path.join(tmp, 'home-win');
    const fakeWinBins = path.join(tmp, 'fake-bins-win');
    createFakeBinDir(fakeWinBins, ['anti-stall-guard', 'ar-route'], { exeExt: '.exe' });
    const envWin = { MOCHAN_SKILLS_BIN_DIR: fakeWinBins };
    const pathsWin = resolvePaths({ homeDir: homeWin, platformKey: 'win32-x64', env: envWin });
    const winPlan = buildInstallPlan(manifest, {
      modules: ['agy-anti-stall', 'adaptive-review', 'linear-index'],
      targets: ['agy'],
      platformKey: 'win32-x64',
      paths: pathsWin,
      env: envWin,
    });
    const winRes = applyInstallPlan(winPlan, {
      pkgRoot: REPO_ROOT,
      pkgVersion: pkg.version,
      manifest,
      skipPluginCli: true,
      env: envWin,
    });
    assert.equal(winRes.ok, true);
    const stagedHooks = fs.readFileSync(
      path.join(pathsWin.pluginsStagingDir, 'agy-anti-stall', 'hooks.json'),
      'utf8',
    );
    assert.match(stagedHooks, /\.\/bin\/anti-stall-guard\.exe/);
    assert.ok(fs.existsSync(path.join(homeWin, '.gemini', 'config', 'skills', 'adaptive-review', 'bin', 'ar-route.exe')));
    assert.ok(fs.existsSync(path.join(pathsWin.binDir, 'ar-route.cmd')));
    assert.ok(fs.existsSync(path.join(pathsWin.binDir, 'ar-route.ps1')));
    assert.ok(fs.existsSync(path.join(pathsWin.binDir, 'linear-idx.cmd')));
    assert.ok(fs.existsSync(path.join(pathsWin.binDir, 'linear-idx.ps1')));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('CLI subprocess: list, which --json exit codes, update resilience, and native shim forwarding', () => {
  const tmp = makeTempDir();
  try {
    const cli = path.join(REPO_ROOT, 'cli', 'mochan-skills.mjs');
    const pkg = loadPackageMeta(REPO_ROOT);
    const baseEnv = { ...process.env };
    delete baseEnv.MOCHAN_SKILLS_HOME;
    delete baseEnv.MOCHAN_SKILLS_BIN_DIR;

    const ver = spawnSync(process.execPath, [cli, '--version'], { encoding: 'utf8', env: baseEnv });
    assert.equal(ver.status, 0);
    assert.equal(ver.stdout.trim(), pkg.version);

    const listWin = spawnSync(process.execPath, [cli, 'list', '--json'], {
      encoding: 'utf8',
      env: { ...baseEnv, MOCHAN_SKILLS_PLATFORM: 'win32-x64', MOCHAN_SKILLS_TEST_HOME: tmp },
    });
    assert.equal(listWin.status, 0);
    assert.equal(JSON.parse(listWin.stdout).modules.length, 13);

    // COR-16: JSON error envelope + which --json exit code parity (2 for unsupported-platform)
    const badTarget = spawnSync(process.execPath, [cli, 'list', '--target', 'bogus', '--json'], {
      encoding: 'utf8',
      env: { ...baseEnv, MOCHAN_SKILLS_TEST_HOME: tmp },
    });
    assert.equal(badTarget.status, 2);
    assert.equal(JSON.parse(badTarget.stdout).ok, false);

    const whichJson = spawnSync(process.execPath, [cli, 'which', 'agy-stats', '--json'], {
      encoding: 'utf8',
      env: { ...baseEnv, MOCHAN_SKILLS_PLATFORM: 'win32-x64', MOCHAN_SKILLS_TEST_HOME: tmp },
    });
    assert.equal(whichJson.status, 2);
    assert.equal(JSON.parse(whichJson.stdout).reason, 'unsupported-platform');

    // COR-6: update with removed module + empty targets: [] updates valid sibling & exits 1
    const updHome = path.join(tmp, 'upd-home');
    const updPaths = resolvePaths({ homeDir: updHome, platformKey: 'linux-x64', env: {} });
    saveInstalledState(updPaths.stateFile, {
      modules: {
        'removed-legacy-mod': { id: 'removed-legacy-mod', kind: 'doc-skill', targets: ['agy'] },
        'tdd-workflow': { id: 'tdd-workflow', kind: 'doc-skill', targets: [] },
      },
    });
    const updRes = spawnSync(process.execPath, [cli, 'update', '--json', '--no-plugin-cli'], {
      encoding: 'utf8',
      env: { ...baseEnv, MOCHAN_SKILLS_PLATFORM: 'linux-x64', MOCHAN_SKILLS_TEST_HOME: updHome },
    });
    assert.equal(updRes.status, 1);
    const updJson = JSON.parse(updRes.stdout);
    assert.deepEqual(updJson.unknownModules, ['removed-legacy-mod']);
    assert.equal(updJson.updated.length, 1);
    assert.equal(updJson.updated[0].id, 'tdd-workflow');
    assert.ok(fs.existsSync(path.join(updHome, '.gemini', 'config', 'skills', 'tdd-workflow', 'SKILL.md')));

    // COR-6: multi-group update fails fast when group 2 is missing a binary (group 1 untouched)
    const ffHome = path.join(tmp, 'ff-home');
    const ffPaths = resolvePaths({ homeDir: ffHome, platformKey: 'linux-x64', env: {} });
    saveInstalledState(ffPaths.stateFile, {
      modules: {
        'security-review': { id: 'security-review', kind: 'doc-skill', targets: ['agy'] },
        'adaptive-review': { id: 'adaptive-review', kind: 'cli-skill', targets: ['claude'] },
      },
    });
    const ffRes = spawnSync(process.execPath, [cli, 'update', '--json', '--no-plugin-cli'], {
      encoding: 'utf8',
      env: { ...baseEnv, MOCHAN_SKILLS_PLATFORM: 'linux-x64', MOCHAN_SKILLS_TEST_HOME: ffHome },
    });
    assert.equal(ffRes.status, 1);
    assert.equal(fs.existsSync(path.join(ffHome, '.gemini', 'config', 'skills', 'security-review')), false);

    // Unsupported binary shim on win32-x64 exits with code 2 and CHX-57 note
    const statsShim = path.join(REPO_ROOT, 'cli', 'shims', 'agy-stats.mjs');
    const unsup = spawnSync(process.execPath, [statsShim, '--help'], {
      encoding: 'utf8',
      env: { ...baseEnv, MOCHAN_SKILLS_PLATFORM: 'win32-x64' },
    });
    assert.equal(unsup.status, 2);
    assert.match(unsup.stderr, /CHX-57/);

    if (process.platform !== 'win32') {
      const fakeBins = path.join(tmp, 'bins');
      createFakeBinDir(fakeBins, ['ar-route']);
      const arShim = path.join(REPO_ROOT, 'cli', 'shims', 'ar-route.mjs');
      const run = spawnSync(process.execPath, [arShim, '--staged', '--round', '1'], {
        encoding: 'utf8',
        env: {
          ...baseEnv,
          MOCHAN_SKILLS_PLATFORM: 'linux-x64',
          MOCHAN_SKILLS_BIN_DIR: fakeBins,
        },
      });
      assert.equal(run.status, 0);
      assert.equal(run.stdout.trim(), 'mock:ar-route:--staged --round 1');
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('stagePlatformPackage guards destructive --out paths, rejects symlinks, and syncVersion aligns all manifests', () => {
  const tmp = makeTempDir();
  try {
    const srcBins = path.join(tmp, 'src-win');
    const outPkg = path.join(tmp, 'out-win');
    createFakeBinDir(srcBins, ['anti-stall-guard', 'agy-guardrails', 'ar-route'], { exeExt: '.exe' });

    // SEC-11: refuse repo root, homedir, and ancestor of --from
    assert.throws(
      () => stagePlatformPackage({ platformKey: 'win32-x64', fromDir: srcBins, outDir: REPO_ROOT, rootDir: REPO_ROOT }),
      /Refusing destructive/,
    );
    assert.throws(
      () => stagePlatformPackage({ platformKey: 'win32-x64', fromDir: srcBins, outDir: tmp, rootDir: REPO_ROOT }),
      /Refusing destructive/,
    );
    assert.throws(
      () => stagePlatformPackage({ platformKey: 'constructor', fromDir: srcBins, outDir: outPkg, rootDir: REPO_ROOT }),
      /Unknown platform/,
    );

    if (process.platform !== 'win32') {
      const target = path.join(tmp, 'real-ecc.exe');
      fs.writeFileSync(target, 'mz');
      fs.symlinkSync(target, path.join(srcBins, 'ecc-ref.exe'));
      assert.throws(
        () => stagePlatformPackage({ platformKey: 'win32-x64', fromDir: srcBins, outDir: outPkg, rootDir: REPO_ROOT }),
        /symlinked binary/,
      );
      fs.rmSync(path.join(srcBins, 'ecc-ref.exe'));
    }

    assert.throws(
      () => stagePlatformPackage({ platformKey: 'win32-x64', fromDir: srcBins, outDir: outPkg, rootDir: REPO_ROOT }),
      /ecc-ref\.exe/,
    );

    createFakeBinDir(srcBins, ['ecc-ref', 'ui-atlas', 'app-pitfalls'], { exeExt: '.exe' });
    const staged = stagePlatformPackage({
      platformKey: 'win32-x64',
      fromDir: srcBins,
      outDir: outPkg,
      version: 'v0.2.0',
      rootDir: REPO_ROOT,
    });
    assert.equal(staged.version, '0.2.0');
    assert.equal(staged.binaries.length, 6);
    const stagedPkg = JSON.parse(fs.readFileSync(path.join(outPkg, 'package.json'), 'utf8'));
    assert.equal(stagedPkg.version, '0.2.0');
    assert.deepEqual(stagedPkg.os, ['win32']);

    // syncVersion on isolated temp copy
    const fakeRepo = path.join(tmp, 'fake-repo');
    fs.mkdirSync(path.join(fakeRepo, 'manifests'), { recursive: true });
    fs.copyFileSync(path.join(REPO_ROOT, 'package.json'), path.join(fakeRepo, 'package.json'));
    fs.copyFileSync(path.join(REPO_ROOT, 'manifests', 'modules.json'), path.join(fakeRepo, 'manifests', 'modules.json'));
    for (const pk of ['darwin-arm64', 'darwin-x64', 'linux-x64', 'linux-arm64', 'win32-x64']) {
      fs.mkdirSync(path.join(fakeRepo, 'npm', pk), { recursive: true });
      fs.copyFileSync(
        path.join(REPO_ROOT, 'npm', pk, 'package.json'),
        path.join(fakeRepo, 'npm', pk, 'package.json'),
      );
    }
    syncVersion('v1.2.3-rc.1', fakeRepo);
    const syncedRoot = JSON.parse(fs.readFileSync(path.join(fakeRepo, 'package.json'), 'utf8'));
    assert.equal(syncedRoot.version, '1.2.3-rc.1');
    assert.equal(syncedRoot.optionalDependencies['@cmochance/mochan-skills-win32-x64'], '1.2.3-rc.1');
    const syncedLinux = JSON.parse(fs.readFileSync(path.join(fakeRepo, 'npm', 'linux-x64', 'package.json'), 'utf8'));
    assert.equal(syncedLinux.version, '1.2.3-rc.1');
    assert.deepEqual(syncedLinux.libc, ['glibc']);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('R2 regressions: formatWindowsCmdLine rejects %/!/trailing-backslash and partial uninstall clears stale primarySkill', () => {
  assert.equal(
    formatWindowsCmdLine('C:\\Tools\\agy.cmd', ['plugin', 'install', 'C:\\Users\\Alice\\dir']),
    '""C:\\Tools\\agy.cmd" "plugin" "install" "C:\\Users\\Alice\\dir""',
  );
  assert.throws(() => formatWindowsCmdLine('C:\\agy.cmd', ['C:\\%TEMP%\\x']), /unsafe character/i);
  assert.throws(() => formatWindowsCmdLine('C:\\agy.cmd', ['C:\\!VAR!\\x']), /unsafe character/i);
  assert.throws(() => formatWindowsCmdLine('C:\\agy.cmd', ['C:\\trailing\\']), /unsafe character/i);

  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);
  const tmp = makeTempDir();
  try {
    const home = path.join(tmp, 'home');
    const customBin = path.join(tmp, 'custom-bin');
    const pathsCustom = resolvePaths({ homeDir: home, binDir: customBin, platformKey: 'linux-x64', env: {} });
    const p1 = buildInstallPlan(manifest, {
      modules: ['linear-index'],
      targets: ['agy'],
      platformKey: 'linux-x64',
      paths: pathsCustom,
    });
    applyInstallPlan(p1, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env: {} });

    // User creates config.local.json inside agy skill dir, then runs partial uninstall with wrong binDir
    const agyDir = path.join(home, '.gemini', 'config', 'skills', 'linear-index');
    fs.writeFileSync(path.join(agyDir, 'config.local.json'), '{"default_team":"CHX"}\n');
    const defaultPaths = resolvePaths({ homeDir: home, platformKey: 'linux-x64', env: {} });
    const partial = runUninstall({ paths: defaultPaths, modules: ['linear-index'], env: {} });
    assert.equal(partial.ok, false);
    assert.equal(fs.existsSync(path.join(agyDir, 'config.local.json')), true);
    assert.equal(fs.existsSync(path.join(agyDir, 'SKILL.md')), false);
    assert.equal(loadInstalledState(defaultPaths.stateFile).modules['linear-index'].primarySkill, null);

    // Subsequent install to claude must anchor linear-idx in claude (NOT deleted agy dir)
    const existingPrimary = getExistingPrimarySkillDirs(defaultPaths.stateFile, defaultPaths, {});
    assert.equal(existingPrimary.has('linear-index'), false);
    const p2 = buildInstallPlan(manifest, {
      modules: ['linear-index'],
      targets: ['claude'],
      platformKey: 'linux-x64',
      paths: defaultPaths,
      existingPrimarySkillDirs: existingPrimary,
    });
    applyInstallPlan(p2, { pkgRoot: REPO_ROOT, pkgVersion: pkg.version, manifest, skipPluginCli: true, env: {} });
    const claudeScript = path.join(home, '.claude', 'skills', 'linear-index', 'scripts', 'linear-idx');
    assert.ok(fs.existsSync(claudeScript));
    if (process.platform !== 'win32') {
      assert.equal(fs.readlinkSync(path.join(defaultPaths.binDir, 'linear-idx')), claudeScript);
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('ui-atlas nested resources include copies runtime data + bin and excludes dev tools', () => {
  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);
  const tmp = makeTempDir();
  try {
    const home = path.join(tmp, 'home');
    const fakeBins = path.join(tmp, 'bins');
    createFakeBinDir(fakeBins, ['ui-atlas']);
    const env = { MOCHAN_SKILLS_BIN_DIR: fakeBins };
    const paths = resolvePaths({ homeDir: home, platformKey: 'linux-x64', env });

    const plan = buildInstallPlan(manifest, {
      modules: ['ui-atlas'],
      targets: ['agy'],
      platformKey: 'linux-x64',
      paths,
      env,
    });
    assert.equal(plan.ok, true);
    const res = applyInstallPlan(plan, {
      pkgRoot: REPO_ROOT,
      pkgVersion: pkg.version,
      manifest,
      skipPluginCli: true,
      env,
    });
    assert.equal(res.ok, true);

    const skillDir = path.join(home, '.gemini', 'config', 'skills', 'ui-atlas');
    assert.ok(fs.existsSync(path.join(skillDir, 'SKILL.md')));
    assert.ok(fs.existsSync(path.join(skillDir, 'config.example.json')));
    assert.ok(fs.existsSync(path.join(skillDir, 'NOTICE')));
    assert.ok(fs.existsSync(path.join(skillDir, 'resources', 'llms.txt')));
    assert.ok(fs.existsSync(path.join(skillDir, 'resources', 'index.json')));
    assert.ok(fs.existsSync(path.join(skillDir, 'resources', 'registry.json')));
    assert.ok(fs.existsSync(path.join(skillDir, 'resources', 'catalog', 'motion.json')));
    assert.ok(fs.existsSync(path.join(skillDir, 'resources', 'entries', 'sakuga-button', 'src', 'button.js')));
    assert.ok(fs.existsSync(path.join(skillDir, 'bin', 'ui-atlas')));
    assert.equal(fs.existsSync(path.join(skillDir, 'resources', 'tools')), false);
    assert.equal(fs.existsSync(path.join(skillDir, 'resources', 'gallery')), false);
    assert.equal(fs.existsSync(path.join(skillDir, 'resources', 'package.json')), false);
    if (process.platform !== 'win32') {
      assert.equal(
        fs.readlinkSync(path.join(paths.binDir, 'ui-atlas')),
        path.join(skillDir, 'bin', 'ui-atlas'),
      );
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('ui-atlas npm shim injects UI_ATLAS_SKILL_ROOT (bundled fallback & installed skill) without setting UI_ATLAS_ROOT', () => {
  if (process.platform === 'win32') return;
  const tmp = makeTempDir();
  try {
    const platBinDir = path.join(tmp, 'separate-platform-pkg', 'bin');
    fs.mkdirSync(platBinDir, { recursive: true });
    const stubBin = path.join(platBinDir, 'ui-atlas');
    fs.writeFileSync(
      stubBin,
      '#!/bin/sh\nprintf "SKILL_ROOT=%s\\nATLAS_ROOT=%s\\n" "${UI_ATLAS_SKILL_ROOT-__UNSET__}" "${UI_ATLAS_ROOT-__UNSET__}"\n',
      'utf8',
    );
    fs.chmodSync(stubBin, 0o755);

    const shimPath = path.join(REPO_ROOT, 'cli', 'shims', 'ui-atlas.mjs');
    const cleanHome = path.join(tmp, 'isolated-home');
    fs.mkdirSync(cleanHome, { recursive: true });

    const baseEnv = { ...process.env };
    delete baseEnv.MOCHAN_SKILLS_HOME;
    delete baseEnv.UI_ATLAS_ROOT;
    delete baseEnv.UI_ATLAS_SKILL_ROOT;
    delete baseEnv.UI_ATLAS_CONFIG;

    // 1. Fresh global npm install (no `mochan-skills install ui-atlas` state): points to bundled package ui-atlas/
    const runBundled = spawnSync(process.execPath, [shimPath, 'doctor'], {
      encoding: 'utf8',
      env: {
        ...baseEnv,
        HOME: cleanHome,
        MOCHAN_SKILLS_TEST_HOME: cleanHome,
        MOCHAN_SKILLS_PLATFORM: 'linux-x64',
        MOCHAN_SKILLS_BIN_DIR: platBinDir,
      },
    });
    assert.equal(runBundled.status, 0, runBundled.stderr);
    assert.equal(
      runBundled.stdout.trim(),
      `SKILL_ROOT=${path.join(REPO_ROOT, 'ui-atlas')}\nATLAS_ROOT=__UNSET__`,
    );

    // 2. After installing ui-atlas into isolated HOME: shim points UI_ATLAS_SKILL_ROOT to trusted installed skill dir
    const installedSkillDir = path.join(cleanHome, '.gemini', 'config', 'skills', 'ui-atlas');
    fs.mkdirSync(installedSkillDir, { recursive: true });
    fs.writeFileSync(path.join(installedSkillDir, 'SKILL.md'), '---\nname: ui-atlas\ndescription: x\n---\n');
    const paths = resolvePaths({ homeDir: cleanHome, platformKey: 'linux-x64', env: {} });
    saveInstalledState(paths.stateFile, {
      modules: {
        'ui-atlas': {
          id: 'ui-atlas',
          kind: 'cli-skill',
          targets: ['agy'],
          primarySkill: { target: 'agy', destDir: installedSkillDir },
          skillDirs: [{ target: 'agy', destDir: installedSkillDir }],
        },
      },
    });

    const runInstalled = spawnSync(process.execPath, [shimPath, 'doctor'], {
      encoding: 'utf8',
      env: {
        ...baseEnv,
        HOME: cleanHome,
        MOCHAN_SKILLS_TEST_HOME: cleanHome,
        MOCHAN_SKILLS_PLATFORM: 'linux-x64',
        MOCHAN_SKILLS_BIN_DIR: platBinDir,
      },
    });
    assert.equal(runInstalled.status, 0, runInstalled.stderr);
    assert.equal(
      runInstalled.stdout.trim(),
      `SKILL_ROOT=${installedSkillDir}\nATLAS_ROOT=__UNSET__`,
    );
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('dot-bridge module manifest entry, profile membership, and executable shim pass verification', () => {
  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);
  assert.ok(manifest.binaries['dot-bridge']);
  assert.equal(manifest.binaries['dot-bridge'].module, 'dot-bridge');
  assert.equal(manifest.binaries['dot-bridge'].globalBin, true);
  assert.ok(manifest.profiles.cli.includes('dot-bridge'));
  assert.ok(manifest.profiles.all.includes('dot-bridge'));
  assert.equal(pkg.bin['dot-bridge'], './cli/shims/dot-bridge.mjs');

  const shimPath = path.join(REPO_ROOT, 'cli', 'shims', 'dot-bridge.mjs');
  assert.equal(fs.existsSync(shimPath), true);
  if (process.platform !== 'win32') {
    assert.notEqual(fs.statSync(shimPath).mode & 0o111, 0);
    const tmp = makeTempDir();
    try {
      const fakeBins = path.join(tmp, 'bins');
      createFakeBinDir(fakeBins, ['dot-bridge']);
      const run = spawnSync(process.execPath, [shimPath, '--version'], {
        encoding: 'utf8',
        env: {
          ...process.env,
          HOME: tmp,
          MOCHAN_SKILLS_TEST_HOME: tmp,
          MOCHAN_SKILLS_PLATFORM: 'linux-x64',
          MOCHAN_SKILLS_BIN_DIR: fakeBins,
        },
      });
      assert.equal(run.status, 0, run.stderr);
      assert.equal(run.stdout.trim(), 'mock:dot-bridge:--version');
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  }
});

test('x-search module manifest entry, profile membership, and executable shim pass verification', () => {
  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);
  assert.ok(manifest.binaries['x-search']);
  assert.equal(manifest.binaries['x-search'].module, 'x-search');
  assert.equal(manifest.binaries['x-search'].globalBin, true);
  assert.ok(manifest.profiles.cli.includes('x-search'));
  assert.ok(manifest.profiles.all.includes('x-search'));
  assert.equal(pkg.bin['x-search'], './cli/shims/x-search.mjs');

  const shimPath = path.join(REPO_ROOT, 'cli', 'shims', 'x-search.mjs');
  assert.equal(fs.existsSync(shimPath), true);
  if (process.platform !== 'win32') {
    assert.notEqual(fs.statSync(shimPath).mode & 0o111, 0);
    const tmp = makeTempDir();
    try {
      const fakeBins = path.join(tmp, 'bins');
      createFakeBinDir(fakeBins, ['x-search']);
      const run = spawnSync(process.execPath, [shimPath, '--version'], {
        encoding: 'utf8',
        env: {
          ...process.env,
          HOME: tmp,
          MOCHAN_SKILLS_TEST_HOME: tmp,
          MOCHAN_SKILLS_PLATFORM: 'linux-x64',
          MOCHAN_SKILLS_BIN_DIR: fakeBins,
        },
      });
      assert.equal(run.status, 0, run.stderr);
      assert.equal(run.stdout.trim(), 'mock:x-search:--version');
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  }
});

test('session-archive module manifest entry, profile membership, and executable shim pass verification', () => {
  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);
  assert.ok(manifest.binaries['session-archive']);
  assert.equal(manifest.binaries['session-archive'].module, 'session-archive');
  assert.equal(manifest.binaries['session-archive'].globalBin, true);
  assert.ok(manifest.profiles.cli.includes('session-archive'));
  assert.ok(manifest.profiles.all.includes('session-archive'));
  assert.equal(pkg.bin['session-archive'], './cli/shims/session-archive.mjs');

  const mod = manifest.modules.find((m) => m.id === 'session-archive');
  assert.ok(mod, 'session-archive module must exist in manifests/modules.json');
  assert.equal(mod.kind, 'cli-skill');
  assert.equal(mod.category, 'memory');
  assert.equal(mod.skillName, 'session-archive');
  assert.deepEqual(mod.binaries, ['session-archive']);
  assert.deepEqual(mod.include, [
    'SKILL.md',
    'config.example.json',
    'passphrase.example.txt',
    'NOTICE',
  ]);
  assert.ok(pkg.files.includes('session-archive/SKILL.md'));
  assert.ok(pkg.files.includes('session-archive/config.example.json'));
  assert.ok(pkg.files.includes('session-archive/passphrase.example.txt'));
  assert.ok(pkg.files.includes('session-archive/NOTICE'));
  assert.ok(pkg.files.includes('!**/passphrase.local.*'));
  assert.equal(
    fs.existsSync(path.join(REPO_ROOT, 'session-archive', 'passphrase.example.txt')),
    true,
  );
  assert.equal(isForbiddenTarballPath('session-archive/passphrase.local.txt'), true);
  assert.equal(isForbiddenTarballPath('passphrase.local.txt'), true);
  assert.equal(isForbiddenTarballPath('session-archive/passphrase.example.txt'), false);

  // R3-F1: uninstall session-archive AND uninstall --all preserve passphrase.local.txt verbatim
  if (process.platform !== 'win32') {
    for (const uninstallAll of [false, true]) {
      const tmpU = makeTempDir();
      try {
        const homeU = path.join(tmpU, 'home');
        const fakeBinsU = path.join(tmpU, 'fake-bins');
        createFakeBinDir(fakeBinsU, ['session-archive']);
        const envU = { MOCHAN_SKILLS_BIN_DIR: fakeBinsU };
        const pathsU = resolvePaths({ homeDir: homeU, platformKey: 'linux-x64', env: envU });
        const planU = buildInstallPlan(manifest, {
          modules: ['session-archive'],
          targets: ['agy'],
          platformKey: 'linux-x64',
          paths: pathsU,
          env: envU,
        });
        const resU = applyInstallPlan(planU, {
          pkgRoot: REPO_ROOT,
          pkgVersion: pkg.version,
          manifest,
          env: envU,
          skipCodesign: true,
        });
        assert.equal(resU.ok, true);
        const saSkillDir = path.join(homeU, '.gemini', 'config', 'skills', 'session-archive');
        const ppFile = path.join(saSkillDir, 'passphrase.local.txt');
        fs.writeFileSync(ppFile, 'keep-my-passphrase-123\n');
        const uRes = uninstallAll
          ? runUninstall({ paths: pathsU, all: true, env: envU })
          : runUninstall({ paths: pathsU, modules: ['session-archive'], env: envU });
        assert.equal(uRes.ok, true);
        assert.equal(fs.existsSync(path.join(saSkillDir, 'SKILL.md')), false);
        assert.equal(fs.existsSync(ppFile), true);
        assert.equal(fs.readFileSync(ppFile, 'utf8'), 'keep-my-passphrase-123\n');
      } finally {
        fs.rmSync(tmpU, { recursive: true, force: true });
      }
    }
  }

  const shimPath = path.join(REPO_ROOT, 'cli', 'shims', 'session-archive.mjs');
  assert.equal(fs.existsSync(shimPath), true);
  if (process.platform !== 'win32') {
    assert.notEqual(fs.statSync(shimPath).mode & 0o111, 0);
    const tmp = makeTempDir();
    try {
      const fakeBins = path.join(tmp, 'bins');
      createFakeBinDir(fakeBins, ['session-archive']);
      const run = spawnSync(process.execPath, [shimPath, '--version'], {
        encoding: 'utf8',
        env: {
          ...process.env,
          HOME: tmp,
          MOCHAN_SKILLS_TEST_HOME: tmp,
          MOCHAN_SKILLS_PLATFORM: 'linux-x64',
          MOCHAN_SKILLS_BIN_DIR: fakeBins,
        },
      });
      assert.equal(run.status, 0, run.stderr);
      assert.equal(run.stdout.trim(), 'mock:session-archive:--version');
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  }
});

test('swarm-eval doc-skill manifest entry, agy-only target filtering, and SKILL.md metadata pass verification', () => {
  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);

  const mod = manifest.modules.find((m) => m.id === 'swarm-eval');
  assert.ok(mod, 'swarm-eval module must exist in manifests/modules.json');
  assert.equal(mod.kind, 'doc-skill');
  assert.equal(mod.category, 'review');
  assert.equal(mod.skillName, 'swarm-eval');
  assert.deepEqual(mod.binaries, []);
  assert.deepEqual(mod.targets, ['agy']);
  assert.deepEqual(mod.platforms, [
    'darwin-arm64',
    'darwin-x64',
    'linux-x64',
    'linux-arm64',
    'win32-x64',
  ]);
  assert.deepEqual(mod.include, ['SKILL.md', 'NOTICE']);

  assert.ok(manifest.profiles.docs.includes('swarm-eval'));
  assert.ok(manifest.profiles.all.includes('swarm-eval'));
  assert.equal(manifest.profiles.core.includes('swarm-eval'), false);
  assert.equal(manifest.profiles.portable.includes('swarm-eval'), false);

  assert.ok(pkg.files.includes('swarm-eval/SKILL.md'));
  assert.ok(pkg.files.includes('swarm-eval/NOTICE'));

  const tmp = makeTempDir();
  try {
    const winPaths = resolvePaths({ homeDir: tmp, platformKey: 'win32-x64', env: {} });
    const agyPlan = buildInstallPlan(manifest, {
      modules: ['swarm-eval'],
      targets: ['agy'],
      platformKey: 'win32-x64',
      paths: winPaths,
    });
    assert.equal(agyPlan.ok, true);
    assert.equal(agyPlan.selected.length, 1);
    assert.equal(agyPlan.selected[0].id, 'swarm-eval');
    assert.equal(agyPlan.selected[0].skillDestinations.length, 1);
    assert.equal(agyPlan.selected[0].skillDestinations[0].target, 'agy');
    assert.equal(
      agyPlan.selected[0].skillDestinations[0].destDir,
      path.join(winPaths.homeDir, '.gemini', 'config', 'skills', 'swarm-eval'),
    );
    assert.equal(agyPlan.skippedPlatform.length, 0);
    assert.equal(agyPlan.skippedTarget.length, 0);

    const macPaths = resolvePaths({ homeDir: tmp, platformKey: 'darwin-arm64', env: {} });
    const claudePlan = buildInstallPlan(manifest, {
      modules: ['swarm-eval'],
      targets: ['claude'],
      platformKey: 'darwin-arm64',
      paths: macPaths,
    });
    assert.equal(claudePlan.ok, true);
    assert.equal(claudePlan.selected.length, 0);
    assert.equal(claudePlan.skippedTarget.length, 1);
    assert.equal(claudePlan.skippedTarget[0].id, 'swarm-eval');
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }

  const skillPath = path.join(REPO_ROOT, 'swarm-eval', 'SKILL.md');
  assert.equal(fs.existsSync(skillPath), true, 'swarm-eval/SKILL.md must exist');
  const rawSkill = fs.readFileSync(skillPath, 'utf8').replace(/^\uFEFF/, '');
  const fmMatch = rawSkill.match(/^---\r?\n([\s\S]*?)\r?\n---(?:\r?\n|$)/);
  assert.ok(fmMatch, 'swarm-eval/SKILL.md must have YAML frontmatter');

  const values = Object.create(null);
  let blockKey = null;
  let blockIndent = -1;
  let blockLines = [];
  const flushBlock = () => {
    if (blockKey) {
      values[blockKey] = blockLines.join(' ').replace(/\s+/g, ' ').trim();
    }
    blockKey = null;
    blockIndent = -1;
    blockLines = [];
  };
  for (const line of fmMatch[1].split(/\r?\n/)) {
    if (blockKey) {
      const indent = line.match(/^(\s*)/)[1].length;
      if (line.trim() === '' || indent > blockIndent) {
        blockLines.push(line.trim());
        continue;
      }
      flushBlock();
    }
    const m = line.match(/^([A-Za-z0-9_-]+):\s*(.*)$/);
    if (!m) continue;
    const key = m[1];
    const val = m[2].trim();
    if (/^[|>](?:[+-]?\d+|\d+[+-]?|[+-])?$/.test(val)) {
      blockKey = key;
      blockIndent = line.match(/^(\s*)/)[1].length;
      blockLines = [];
      continue;
    }
    values[key] = val.replace(/^["']|["']$/g, '').trim();
  }
  flushBlock();

  assert.equal(values.name, 'swarm-eval');
  assert.ok(values.description && values.description.length > 0);
  assert.ok(
    values.description.length <= 500,
    `swarm-eval description must be <= 500 chars (got ${values.description.length})`,
  );

  // R1 F1: pre-run status snapshot for active/historical swarm coexistence & conditional [done] guard
  assert.match(
    rawSkill,
    /swarm\{action:"status"\}[\s\S]*运行前成员快照/,
    'swarm-eval/SKILL.md must require a pre-run swarm status snapshot for coexistence and killed-name avoidance',
  );
  assert.match(
    rawSkill,
    /严禁发送\s*`\[done\]/,
    'swarm-eval/SKILL.md must forbid posting [done] when other coexisting non-monitor members remain live',
  );

  // R1 F2: forbid external delegation routers (tri-router MCP) and subagent/workflow spawning
  assert.match(rawSkill, /tri-router/, 'swarm-eval/SKILL.md must forbid tri-router MCP delegation');
  assert.match(
    rawSkill,
    /invoke_subagent/,
    'swarm-eval/SKILL.md must forbid invoke_subagent spawning inside eval worker briefs',
  );

  const noticePath = path.join(REPO_ROOT, 'swarm-eval', 'NOTICE');
  assert.equal(fs.existsSync(noticePath), true, 'swarm-eval/NOTICE must exist');
  const noticeRaw = fs.readFileSync(noticePath, 'utf8');
  assert.ok(noticeRaw.includes('affaan-m/ECC@4adeee6'));
});
