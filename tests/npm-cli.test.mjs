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
import {
  assertInsideRoot,
  copyTreePreservingLocal,
  escapePowerShellSingle,
  formatWindowsCmdLine,
  installBinaryAtomic,
  installBinEntry,
  removeDirPreservingLocal,
  rewriteHooksJsonForWindows,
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
import { stagePlatformPackage, syncVersion, validateRepo } from '../scripts/npm-pack.mjs';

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
    assert.equal(winPlan.selected.length, 11);
    assert.equal(winPlan.skippedPlatform.length, 10);
    assert.ok(winPlan.skippedPlatform.every((s) => s.reason.includes('CHX-57')));
    assert.ok(winPlan.selected.some((i) => i.id === 'ui-atlas'));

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
    fs.writeFileSync(path.join(dst, 'config.local.json'), '{"secret":"from-user"}\n');
    fs.writeFileSync(path.join(dst, 'issues.jsonl'), '{"id":"1"}\n');
    if (process.platform !== 'win32') {
      fs.symlinkSync('/etc/hosts', path.join(src, 'evil-link'));
    }

    const stats = copyTreePreservingLocal(src, dst);
    assert.equal(fs.readFileSync(path.join(dst, 'SKILL.md'), 'utf8'), '# fresh\n');
    assert.equal(fs.readFileSync(path.join(dst, 'config.local.json'), 'utf8'), '{"secret":"from-user"}\n');
    assert.equal(fs.existsSync(path.join(dst, 'evil-link')), false);
    assert.equal(stats.preserved.length, 1);

    const rmRes = removeDirPreservingLocal(dst, tmp);
    assert.equal(fs.existsSync(path.join(dst, 'SKILL.md')), false);
    assert.equal(fs.existsSync(path.join(dst, 'config.local.json')), true);
    assert.equal(fs.existsSync(path.join(dst, 'issues.jsonl')), true);
    assert.equal(rmRes.preserved.length, 2);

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

test('loadInstalledState recovers from corrupt JSON, modules: null, and modules: []', () => {
  const tmp = makeTempDir();
  try {
    const f = path.join(tmp, 'installed.json');
    for (const bad of ['{bad json', 'null', '[]', '{"modules":null}', '{"modules":[]}']) {
      fs.writeFileSync(f, bad);
      const st = loadInstalledState(f);
      assert.deepEqual(Object.keys(st.modules), []);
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
    assert.equal(JSON.parse(listWin.stdout).modules.length, 11);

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

    createFakeBinDir(srcBins, ['ecc-ref', 'ui-atlas'], { exeExt: '.exe' });
    const staged = stagePlatformPackage({
      platformKey: 'win32-x64',
      fromDir: srcBins,
      outDir: outPkg,
      version: 'v0.2.0',
      rootDir: REPO_ROOT,
    });
    assert.equal(staged.version, '0.2.0');
    assert.equal(staged.binaries.length, 5);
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
