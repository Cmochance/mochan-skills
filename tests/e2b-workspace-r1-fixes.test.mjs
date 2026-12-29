#!/usr/bin/env node
/**
 * Hermetic regression tests for CHX-202 R1 review fixes (F1a, F1b, F2a, F2b, F3, F4, D1).
 */
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import {
  BuildExitError,
  resolveCleanupRepoFilter,
  resolveLocalCacheLayout,
  resolveRustTarget,
} from '../scripts/lib/e2b-workspace.mjs';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const BUILDER = path.join(REPO_ROOT, 'scripts', 'e2b-build.mjs');

function cleanEnv(extra = {}) {
  const env = Object.fromEntries(
    Object.entries(process.env).filter(
      ([k]) => !k.toUpperCase().startsWith('GIT_') || k.toUpperCase() === 'GIT_EXEC_PATH',
    ),
  );
  delete env.E2B_API_KEY;
  delete env.E2B_ACCESS_TOKEN;
  delete env.E2B_SDK_PATH;
  return { ...env, ...extra };
}

function writeExec(filePath, content) {
  fs.mkdirSync(path.dirname(filePath), { recursive: true });
  fs.writeFileSync(filePath, content, { mode: 0o755 });
  fs.chmodSync(filePath, 0o755);
}

function initGitRepo(dir, files = {}, extraEnv = {}) {
  fs.mkdirSync(dir, { recursive: true });
  for (const [rel, content] of Object.entries(files)) {
    const full = path.join(dir, rel);
    fs.mkdirSync(path.dirname(full), { recursive: true });
    fs.writeFileSync(full, content, 'utf8');
  }
  const env = cleanEnv(extraEnv);
  for (const args of [['init', '-q'], ['config', 'user.email', 't@e.co'], ['config', 'user.name', 'T']]) {
    assert.equal(spawnSync('git', ['-C', dir, ...args], { env }).status, 0);
  }
  if (Object.keys(files).length > 0) {
    assert.equal(spawnSync('git', ['-C', dir, 'add', '.'], { env }).status, 0);
    assert.equal(spawnSync('git', ['-C', dir, 'commit', '-q', '-m', 'init'], { env }).status, 0);
  }
}

function writeApiKey(homeDir, key = 'e2b_r1fix_key_12345678', mode = 0o600) {
  const keyPath = path.join(homeDir, '.config', 'e2b', 'api_key');
  fs.mkdirSync(path.dirname(keyPath), { recursive: true, mode: 0o700 });
  fs.writeFileSync(keyPath, `${key}\n`, { mode });
  fs.chmodSync(keyPath, mode);
  return keyPath;
}

function makeFakeCargo(binDir, produceBin) {
  writeExec(
    path.join(binDir, 'cargo'),
    `#!${process.execPath}
import fs from 'node:fs';
import path from 'node:path';
const args = process.argv.slice(2);
if (args.includes('--release') && process.env.CARGO_TARGET_DIR) {
  const rd = path.join(process.env.CARGO_TARGET_DIR, 'release');
  fs.mkdirSync(rd, { recursive: true });
  fs.writeFileSync(path.join(rd, ${JSON.stringify(produceBin)}), '#!/bin/sh\\necho built\\n', { mode: 0o755 });
}
`,
  );
}

function makeFakeE2b(binDir, logFile) {
  writeExec(
    path.join(binDir, 'e2b'),
    `#!${process.execPath}
import fs from 'node:fs';
fs.appendFileSync(${JSON.stringify(logFile)}, JSON.stringify(process.argv.slice(2)) + '\\n');
process.stdout.write('No sandboxes found\\n');
`,
  );
}

const readJsonl = (p) =>
  !fs.existsSync(p)
    ? []
    : fs.readFileSync(p, 'utf8').trim().split('\n').filter(Boolean).map((l) => JSON.parse(l));

test('F1a: relative --shared-target / --lock-file resolve consistently across parent and _install-binary', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-f1a-'));
  try {
    const repo = path.join(tmp, 'sub-rust-repo');
    initGitRepo(repo, {
      '.gitignore': 'custom-target/\nout/\n',
      'rust/Cargo.toml': '[package]\nname = "demo-bin"\nversion = "0.1.0"\n',
      'rust/src/main.rs': 'fn main() {}\n',
    });
    const fakeBin = path.join(tmp, 'bin');
    makeFakeCargo(fakeBin, 'demo-bin');
    const env = cleanEnv({ PATH: `${fakeBin}:${process.env.PATH}` });

    // 1) Both relative --shared-target and relative --lock-file
    const r1 = spawnSync(
      process.execPath,
      [BUILDER, 'build', '--shared-target', './custom-target', '--lock-file', './custom-target/custom.lock', '--out-dir', './out', '--mode', 'release', '--force-local'],
      { cwd: repo, encoding: 'utf8', env },
    );
    assert.equal(r1.status, 0, r1.stderr);
    assert.equal(fs.existsSync(path.join(repo, 'out', 'demo-bin')), true);
    assert.equal(fs.existsSync(path.join(repo, 'custom-target', 'custom.lock')), true);

    // 2) Relative --shared-target only (omitting --lock-file) infers custom-target/cargo.lock
    fs.rmSync(path.join(repo, 'out'), { recursive: true, force: true });
    fs.rmSync(path.join(repo, 'custom-target'), { recursive: true, force: true });
    const r2 = spawnSync(
      process.execPath,
      [BUILDER, 'build', '--shared-target', './custom-target', '--out-dir', './out', '--mode', 'release', '--force-local'],
      { cwd: repo, encoding: 'utf8', env },
    );
    assert.equal(r2.status, 0, r2.stderr);
    assert.equal(fs.existsSync(path.join(repo, 'out', 'demo-bin')), true);
    assert.equal(fs.existsSync(path.join(repo, 'custom-target', 'cargo.lock')), true);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('F1b: legacy 2-arg _install-binary follows dynamic resolveLocalCacheLayout (dot-build via global ignore)', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-f1b-'));
  try {
    const fakeHome = path.join(tmp, 'home');
    const xdgConfig = path.join(tmp, 'xdg-config');
    const ignoreFile = path.join(xdgConfig, 'git', 'ignore');
    fs.mkdirSync(path.dirname(ignoreFile), { recursive: true });
    fs.writeFileSync(ignoreFile, '.build/\ndemo-skill/bin/\n', 'utf8');
    fs.mkdirSync(fakeHome, { recursive: true });
    const gitConfigGlobal = path.join(fakeHome, '.gitconfig');
    fs.writeFileSync(gitConfigGlobal, `[core]\n\texcludesFile = ${ignoreFile}\n`, 'utf8');

    const tmpRepo = path.join(tmp, 'skill-repo');
    initGitRepo(
      tmpRepo,
      {
        'demo-skill/rust/Cargo.toml': '[package]\nname = "demo-skill-bin"\nversion = "0.1.0"\n',
        'demo-skill/rust/src/main.rs': 'fn main() {}\n',
      },
      { HOME: fakeHome, XDG_CONFIG_HOME: xdgConfig, GIT_CONFIG_GLOBAL: gitConfigGlobal },
    );

    // Copy real scripts & cli/lib into isolated repo (never touch real repo or worktree)
    for (const rel of ['scripts/e2b-build.mjs', 'scripts/lib/e2b-workspace.mjs']) {
      const dst = path.join(tmpRepo, rel);
      fs.mkdirSync(path.dirname(dst), { recursive: true });
      fs.copyFileSync(path.join(REPO_ROOT, rel), dst);
    }
    const cliLibSrc = path.join(REPO_ROOT, 'cli', 'lib');
    const cliLibDst = path.join(tmpRepo, 'cli', 'lib');
    fs.mkdirSync(cliLibDst, { recursive: true });
    for (const ent of fs.readdirSync(cliLibSrc)) {
      if (ent.endsWith('.mjs')) fs.copyFileSync(path.join(cliLibSrc, ent), path.join(cliLibDst, ent));
    }

    const isoEnv = cleanEnv({
      HOME: fakeHome,
      XDG_CONFIG_HOME: xdgConfig,
      GIT_CONFIG_GLOBAL: gitConfigGlobal,
    });
    const layout = resolveLocalCacheLayout(tmpRepo, { homedir: fakeHome, env: isoEnv });
    assert.equal(layout.layoutKind, 'dot-build');
    assert.equal(layout.sharedTarget, path.join(tmpRepo, '.build', 'cargo-target'));

    const fakeBin = path.join(tmp, 'bin');
    makeFakeCargo(fakeBin, 'demo-skill-bin');
    const res = spawnSync(
      process.execPath,
      [path.join(tmpRepo, 'scripts', 'e2b-build.mjs'), 'build', '--skill', 'demo-skill', '--mode', 'release', '--force-local'],
      { cwd: tmpRepo, encoding: 'utf8', env: { ...isoEnv, PATH: `${fakeBin}:${process.env.PATH}` } },
    );
    assert.equal(res.status, 0, res.stderr);
    assert.equal(fs.existsSync(path.join(tmpRepo, '.build', 'e2b-cargo.lock')), true);
    assert.equal(fs.existsSync(path.join(tmpRepo, '.build', 'cargo-target', 'release', 'demo-skill-bin')), true);
    assert.equal(fs.existsSync(path.join(tmpRepo, 'demo-skill', 'bin', 'demo-skill-bin')), true);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('F2a + F2b: non-git cleanup/status context safety, invalid top Cargo.toml refusal, and subcommand flag whitelist', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-f2-'));
  try {
    // 1) Non-git standalone crate (top Cargo.toml & sub rust/Cargo.toml) matches resolveRustTarget
    const topCrate = path.join(tmp, 'standalone-crate');
    fs.mkdirSync(path.join(topCrate, 'src'), { recursive: true });
    fs.writeFileSync(path.join(topCrate, 'Cargo.toml'), '[package]\nname = "s"\nversion = "0.1.0"\n');
    const tTop = resolveRustTarget({}, { cwd: topCrate });
    const fTop = resolveCleanupRepoFilter({}, { cwd: topCrate });
    assert.equal(fTop.repoName, tTop.repoName);
    assert.equal(fs.realpathSync(fTop.mainRoot), fs.realpathSync(tTop.mainRoot));
    assert.notEqual(fTop.repoName, 'mochan-skills');

    const subParent = path.join(tmp, 'sub-parent');
    fs.mkdirSync(path.join(subParent, 'rust', 'src'), { recursive: true });
    fs.writeFileSync(path.join(subParent, 'rust', 'Cargo.toml'), '[package]\nname = "sub"\nversion = "0.1.0"\n');
    const tSub = resolveRustTarget({}, { cwd: subParent });
    const fSub = resolveCleanupRepoFilter({}, { cwd: subParent });
    assert.equal(fSub.repoName, tSub.repoName);
    assert.equal(fs.realpathSync(fSub.mainRoot), fs.realpathSync(tSub.mainRoot));

    // 2) Illegal top-level symlink Cargo.toml + valid rust/Cargo.toml
    const mixedDir = path.join(tmp, 'mixed-non-git');
    fs.mkdirSync(path.join(mixedDir, 'rust', '.e2b-cache'), { recursive: true });
    fs.writeFileSync(path.join(mixedDir, 'rust', 'Cargo.toml'), '[package]\nname = "sub"\nversion = "0.1.0"\n');
    const warmFile = path.join(mixedDir, 'rust', '.e2b-cache', 'warm-sandboxes.json');
    const seededWarm = JSON.stringify({ 'rust:m': { sandboxId: 'sb-keep' } });
    fs.writeFileSync(warmFile, seededWarm, 'utf8');
    fs.symlinkSync(path.join(topCrate, 'Cargo.toml'), path.join(mixedDir, 'Cargo.toml'));

    const fakeHome = path.join(tmp, 'home');
    const keyPath = writeApiKey(fakeHome);
    const fakeBin = path.join(tmp, 'bin');
    const e2bLog = path.join(tmp, 'e2b.jsonl');
    makeFakeE2b(fakeBin, e2bLog);
    const baseEnv = cleanEnv({ HOME: fakeHome, PATH: `${fakeBin}:${process.env.PATH}` });

    const defMixed = spawnSync(process.execPath, [BUILDER, 'cleanup', '--all'], {
      cwd: mixedDir, encoding: 'utf8', env: baseEnv,
    });
    assert.notEqual(defMixed.status, 0);
    assert.equal(readJsonl(e2bLog).length, 0);
    assert.equal(fs.readFileSync(warmFile, 'utf8'), seededWarm);

    const expMixed = spawnSync(process.execPath, [BUILDER, 'cleanup', '--all', '--repo', 'rust'], {
      cwd: mixedDir, encoding: 'utf8', env: baseEnv,
    });
    assert.equal(expMixed.status, 0, expMixed.stderr);
    const expCalls = readJsonl(e2bLog);
    assert.ok(expCalls[0].includes('-m') && expCalls[0].includes('repo=rust'));
    assert.equal(fs.readFileSync(warmFile, 'utf8'), seededWarm, 'must not clear warm cache when top Cargo.toml is invalid');

    // 3) Blank non-git dir: cleanup refuses BEFORE resolveCloudCredentials (bad 0644 api_key)
    const blankDir = path.join(tmp, 'blank-dir');
    fs.mkdirSync(blankDir, { recursive: true });
    fs.rmSync(e2bLog, { force: true });
    if (process.platform !== 'win32') fs.chmodSync(keyPath, 0o644);
    const blankCleanup = spawnSync(process.execPath, [BUILDER, 'cleanup', '--all'], {
      cwd: blankDir, encoding: 'utf8', env: baseEnv,
    });
    assert.notEqual(blankCleanup.status, 0);
    assert.match(blankCleanup.stderr, /Cannot infer repository/);
    assert.equal(readJsonl(e2bLog).length, 0);
    if (process.platform !== 'win32') fs.chmodSync(keyPath, 0o600);

    // 4) Blank non-git dir: status succeeds, lists remote sandboxes, reports none local warm cache
    fs.rmSync(e2bLog, { force: true });
    const blankStatus = spawnSync(process.execPath, [BUILDER, 'status'], {
      cwd: blankDir, encoding: 'utf8', env: baseEnv,
    });
    assert.equal(blankStatus.status, 0, blankStatus.stderr);
    const statusCalls = readJsonl(e2bLog);
    assert.equal(statusCalls.length, 1);
    assert.deepEqual(statusCalls[0].slice(0, 2), ['sandbox', 'list']);
    assert.match(blankStatus.stderr, /Local warm sandbox cache: none \(not inside a git repository or Rust project\)/);

    // 5) Cross-subcommand invalid flags & --repo option swallowing -> non-zero & 0 e2b calls
    const badCmds = [
      ['cleanup', '--all', '--cwd', topCrate],
      ['cleanup', '--dry-run'],
      ['cleanup', '--all', '--repo', '--dry-run'],
      ['cleanup', '--repo', '--all-repos'],
      ['cleanup', '--repo'],
      ['build', '--all', '--dry-run'],
      ['--all', '--dry-run'],
      ['status', '--all'],
    ];
    for (const args of badCmds) {
      fs.rmSync(e2bLog, { force: true });
      const res = spawnSync(process.execPath, [BUILDER, ...args], {
        cwd: topCrate, encoding: 'utf8', env: baseEnv,
      });
      assert.notEqual(res.status, 0, `expected failure for ${args.join(' ')}`);
      assert.equal(readJsonl(e2bLog).length, 0, `must not invoke e2b for ${args.join(' ')}`);
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('F3: verifyDirChainNotSymlink blocks intra-repo, external-jump, and cycle symlinks while allowing real ignored dirs', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-f3-'));
  try {
    const repo = path.join(tmp, 'repo');
    initGitRepo(repo, {
      '.gitignore': 'real_dir/\n',
      'Cargo.toml': '[package]\nname = "p"\nversion = "0.1.0"\n',
      'src/main.rs': 'fn main() {}\n',
    });
    const realDir = path.join(repo, 'real_dir');
    fs.mkdirSync(realDir, { recursive: true });
    fs.symlinkSync(realDir, path.join(repo, 'sym_out'));
    const extSym = path.join(tmp, 'ext_sym');
    fs.symlinkSync(realDir, extSym);
    fs.symlinkSync(repo, path.join(repo, 'self_link'));

    // Intra-repo symlink
    assert.throws(
      () => resolveRustTarget({ outDir: './sym_out/nested' }, { cwd: repo }),
      (e) => e instanceof BuildExitError && /symlink|symbolic link/i.test(e.message),
    );
    assert.throws(
      () => resolveLocalCacheLayout(repo, { sharedTargetOverride: path.join(repo, 'sym_out', 'target') }),
      (e) => e instanceof BuildExitError && /symlink|symbolic link/i.test(e.message),
    );
    assert.throws(
      () => resolveLocalCacheLayout(repo, { lockFileOverride: path.join(repo, 'sym_out', 'nested', 'cargo.lock') }),
      (e) => e instanceof BuildExitError && /symlink|symbolic link/i.test(e.message),
    );

    // External jump symlink into repo/real_dir
    assert.throws(
      () => resolveRustTarget({ outDir: path.join(extSym, 'nested') }, { cwd: repo }),
      (e) => e instanceof BuildExitError && /symbolic link/i.test(e.message),
    );
    assert.throws(
      () => resolveLocalCacheLayout(repo, { sharedTargetOverride: path.join(extSym, 'target') }),
      (e) => e instanceof BuildExitError && /symbolic link/i.test(e.message),
    );

    // Intra-repo cycle symlink
    assert.throws(
      () => resolveRustTarget({ outDir: './self_link/real_dir' }, { cwd: repo }),
      (e) => e instanceof BuildExitError && /symlink|symbolic link/i.test(e.message),
    );

    // Normal ignored non-symlink path (compatible with macOS /tmp -> /private/tmp)
    const okTarget = resolveRustTarget({ outDir: './real_dir/nested' }, { cwd: repo });
    assert.equal(okTarget.outDir, path.join(repo, 'real_dir', 'nested'));
    const okLayout = resolveLocalCacheLayout(repo, { sharedTargetOverride: path.join(repo, 'real_dir', 'target') });
    assert.equal(okLayout.sharedTarget, path.join(repo, 'real_dir', 'target'));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('F4 + D1: non-virtual workspace -p binary inference requires root [package] name match and --release-test selects tier l', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-f4-'));
  try {
    const ws = path.join(tmp, 'non-virtual-ws');
    initGitRepo(ws, {
      '.gitignore': 'target/\nout/\n',
      'Cargo.toml':
        '[workspace]\nmembers = ["crates/sub-cli"]\n[package]\nname = "root-pkg"\nversion = "0.1.0"\n[[bin]]\nname = "root-bin"\npath = "src/main.rs"\n',
      'src/main.rs': 'fn main() {}\n',
      'crates/sub-cli/Cargo.toml': '[package]\nname = "sub-cli"\nversion = "0.1.0"\n',
      'crates/sub-cli/src/main.rs': 'fn main() {}\n',
    });

    const run = (args) => spawnSync(process.execPath, [BUILDER, ...args], { cwd: ws, encoding: 'utf8' });

    const subNoBin = run(['build', '--mode', 'release', '-p', 'sub-cli', '--out-dir', './out', '--dry-run']);
    assert.notEqual(subNoBin.status, 0);
    assert.match(subNoBin.stderr, /for package\(s\) sub-cli; pass --bin <name>/);

    const multiPkg = run(['build', '--mode', 'release', '-p', 'root-pkg', '-p', 'sub-cli', '--out-dir', './out', '--dry-run']);
    assert.notEqual(multiPkg.status, 0);
    assert.match(multiPkg.stderr, /pass --bin <name>/);

    const binAsPkg = run(['build', '--mode', 'release', '-p', 'root-bin', '--out-dir', './out', '--dry-run']);
    assert.notEqual(binAsPkg.status, 0);
    assert.match(binAsPkg.stderr, /pass --bin <name>/);

    const rootPkgOk = run(['build', '--mode', 'release', '-p', 'root-pkg', '--out-dir', './out', '--dry-run']);
    assert.equal(rootPkgOk.status, 0, rootPkgOk.stderr);

    const subWithBinOk = run(['build', '--mode', 'release', '-p', 'sub-cli', '--out-dir', './out', '--bin', 'sub-cli', '--dry-run']);
    assert.equal(subWithBinOk.status, 0, subWithBinOk.stderr);

    const relTestL = run(['test', '--release-test', '--dry-run']);
    assert.equal(relTestL.status, 0, relTestL.stderr);
    assert.match(relTestL.stderr, /tier=l/);

    const relTestExplicitS = run(['test', '--release-test', '--tier', 's', '--dry-run']);
    assert.equal(relTestExplicitS.status, 0, relTestExplicitS.stderr);
    assert.match(relTestExplicitS.stderr, /tier=s/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
