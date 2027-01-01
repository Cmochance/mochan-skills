#!/usr/bin/env node
/**
 * Hermetic TDD tests for cross-repo e2b-rust CLI (CHX-202: T1-T6 + Makefile install-e2b-rust).
 */
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import {
  BuildExitError, buildCargoCommandSteps, buildRemoteCargoShellCommand, collectRustArchiveFiles,
  computeWarmSandboxKey, resolveCleanupRepoFilter, resolveLocalCacheLayout, resolveRustTarget,
  validatePackageNames, validateTestFilter,
} from '../scripts/lib/e2b-workspace.mjs';
import { mutateWarmState } from '../scripts/e2b-build.mjs';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const BUILDER = path.join(REPO_ROOT, 'scripts', 'e2b-build.mjs');

function cleanEnv(extra = {}) {
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([k]) => !k.toUpperCase().startsWith('GIT_') || k.toUpperCase() === 'GIT_EXEC_PATH'),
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

function initGitRepo(dir, files = {}) {
  fs.mkdirSync(dir, { recursive: true });
  for (const [rel, content] of Object.entries(files)) {
    const full = path.join(dir, rel);
    fs.mkdirSync(path.dirname(full), { recursive: true });
    fs.writeFileSync(full, content, 'utf8');
  }
  const env = cleanEnv();
  for (const args of [['init', '-q'], ['config', 'user.email', 't@e.co'], ['config', 'user.name', 'T']]) {
    assert.equal(spawnSync('git', ['-C', dir, ...args], { env }).status, 0);
  }
  if (Object.keys(files).length > 0) {
    assert.equal(spawnSync('git', ['-C', dir, 'add', '.'], { env }).status, 0);
    assert.equal(spawnSync('git', ['-C', dir, 'commit', '-q', '-m', 'init'], { env }).status, 0);
  }
}

function writeApiKey(homeDir, key = 'e2b_test_key_1234567890', mode = 0o600) {
  const keyPath = path.join(homeDir, '.config', 'e2b', 'api_key');
  fs.mkdirSync(path.dirname(keyPath), { recursive: true, mode: 0o700 });
  fs.writeFileSync(keyPath, `${key}\n`, { mode });
  fs.chmodSync(keyPath, mode);
  return keyPath;
}

const readJsonl = (p) => (!fs.existsSync(p) ? [] : fs.readFileSync(p, 'utf8').trim().split('\n').filter(Boolean).map((l) => JSON.parse(l)));
const runBuilder = (args, opts = {}) => spawnSync(process.execPath, [BUILDER, ...args], { encoding: 'utf8', ...opts });

function spawnAsync(cmd, args, opts = {}) {
  return new Promise((resolve, reject) => {
    const p = spawn(cmd, args, opts);
    let err = '';
    p.stderr?.on('data', (d) => (err += d));
    p.on('error', reject);
    p.on('exit', (c) => (c === 0 ? resolve() : reject(new Error(err || `exit ${c}`))));
  });
}

function writeFakeSdk(filePath, { remoteCmdLog = null, readyFile = null } = {}) {
  fs.writeFileSync(
    filePath,
    `import fs from 'node:fs'; export class NotEnoughSpaceError extends Error {}
export const Sandbox = { async create() {
  if (process.env.FAKE_SB === 'create-fail') throw new Error('boom create');
  return { sandboxId: 'sb-fake', files: { async write() {} }, commands: { async run(c) {
    if (c.includes('df -Pm')) return { exitCode: 0, stdout: '5000\\n', stderr: '' };
    if (${JSON.stringify(remoteCmdLog)} && c.includes('cargo')) fs.writeFileSync(${JSON.stringify(remoteCmdLog)}, c);
    if (process.env.FAKE_SB === 'exit-101') return { exitCode: 101, stdout: '', stderr: 'err\\n' };
    if (process.env.FAKE_SB === 'enospc') return { exitCode: 1, stdout: '', stderr: 'No space left on device\\n' };
    if (${JSON.stringify(readyFile)} && process.env.FAKE_SB === 'sleep') { fs.writeFileSync(${JSON.stringify(readyFile)}, '1'); await new Promise((r) => setTimeout(r, 10000)); }
    return { exitCode: 0, stdout: 'ok\\n', stderr: '' };
  } }, async kill() {} };
} };`,
  );
}

function makeFakeCargo(binDir, logFile, { failOnBin = null, sleepMs = 0, produceBin = null } = {}) {
  writeExec(
    path.join(binDir, 'cargo'),
    `#!${process.execPath}
import fs from 'node:fs'; import path from 'node:path';
const args = process.argv.slice(2); const tStart = Date.now();
if (${sleepMs} > 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ${sleepMs});
fs.appendFileSync(${JSON.stringify(logFile)}, JSON.stringify({ args, cwd: process.cwd(), hasApiKey: Object.hasOwn(process.env, 'E2B_API_KEY'), tStart, tEnd: Date.now() }) + '\\n');
const bi = args.indexOf('--bin');
if (${JSON.stringify(failOnBin)} && bi >= 0 && args[bi + 1] === ${JSON.stringify(failOnBin)}) process.exit(101);
if (${JSON.stringify(produceBin)} && args.includes('--release') && process.env.CARGO_TARGET_DIR) {
  const rd = path.join(process.env.CARGO_TARGET_DIR, 'release'); fs.mkdirSync(rd, { recursive: true });
  fs.writeFileSync(path.join(rd, ${JSON.stringify(produceBin)}), '#!/bin/sh\\necho ok\\n', { mode: 0o755 });
}`,
  );
}

test('T1: zero-arg default build, help flags, member rejection with [package] name, symlinks, and git-common-dir check', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-t1-'));
  try {
    const wsDir = path.join(tmp, 'ws-repo');
    initGitRepo(wsDir, {
      '.gitignore': '.build/\ntarget/\n',
      'Cargo.toml': '[workspace]\nmembers = ["crates/alyse-cli"]\n',
      'crates/alyse-cli/Cargo.toml': '[package]\nname = "alyse-pkg"\nversion.workspace = true\n[[bin]]\nname = "alyse-bin"\n',
      'crates/alyse-cli/src/main.rs': 'fn main() {}\n',
    });
    for (const flag of ['-h', '--help', 'help']) {
      const h = runBuilder([flag], { cwd: wsDir });
      assert.equal(h.status, 0, h.stderr);
      assert.match(h.stdout, /Usage:/);
    }
    const fakeBin = path.join(tmp, 'bin');
    const fakeHome = path.join(tmp, 'home');
    writeApiKey(fakeHome);
    const remoteCmdLog = path.join(tmp, 'remote-cmd.txt');
    const fakeSdk = path.join(tmp, 'sdk.mjs');
    writeFakeSdk(fakeSdk, { remoteCmdLog });
    writeExec(path.join(fakeBin, 'e2b'), `#!${process.execPath}\nprocess.stdout.write('Private id1 p/mochan-rust-m 4\\n');\n`);
    const zeroArg = runBuilder([], { cwd: wsDir, env: cleanEnv({ HOME: fakeHome, PATH: `${fakeBin}:${process.env.PATH}`, E2B_SDK_PATH: fakeSdk }) });
    assert.equal(zeroArg.status, 0, zeroArg.stderr);
    assert.ok(!zeroArg.stdout.includes('Usage:') && /mode=test/.test(zeroArg.stderr));
    assert.match(fs.readFileSync(remoteCmdLog, 'utf8'), /cargo test --workspace/);

    assert.throws(() => resolveRustTarget({ skill: 'a', manifest: 'Cargo.toml' }, { cwd: wsDir }), BuildExitError);
    assert.throws(() => resolveRustTarget({ skill: 'a', cwd: wsDir }, { cwd: wsDir }), BuildExitError);
    const symDir = path.join(tmp, 'sym-pkg');
    fs.mkdirSync(symDir);
    fs.symlinkSync(path.join(wsDir, 'Cargo.toml'), path.join(symDir, 'Cargo.toml'));
    assert.throws(() => resolveRustTarget({ cwd: symDir }, { cwd: symDir }), BuildExitError);
    const dirLink = path.join(tmp, 'dir-link');
    fs.symlinkSync(wsDir, dirLink);
    assert.throws(() => resolveRustTarget({ cwd: dirLink }, { cwd: tmp }), BuildExitError);

    const memberDir = path.join(wsDir, 'crates', 'alyse-cli');
    for (const opts of [{ cwd: memberDir }, { manifest: path.join(memberDir, 'Cargo.toml') }]) {
      assert.throws(() => resolveRustTarget(opts, { cwd: memberDir }), (e) => e instanceof BuildExitError && e.message.includes('-p alyse-pkg') && !e.message.includes('-p alyse-bin'));
    }

    const fakeOrigin = path.join(tmp, 'origin-skills');
    initGitRepo(fakeOrigin, { 'scripts/e2b-build.mjs': '// b\n', 'my-skill/rust/Cargo.toml': '[package]\nname = "o"\n' });
    const siblingWt = path.join(tmp, 'sibling-wt');
    assert.equal(spawnSync('git', ['-C', fakeOrigin, 'worktree', 'add', '-q', '-b', 'wt-b', siblingWt], { env: cleanEnv() }).status, 0);
    assert.equal(fs.realpathSync(resolveRustTarget({ skill: 'my-skill' }, { cwd: siblingWt, scriptRepoRoot: fakeOrigin }).worktreeRoot), fs.realpathSync(siblingWt));
    const unrelated = path.join(tmp, 'unrelated');
    initGitRepo(unrelated, { 'scripts/e2b-build.mjs': '// d\n', 'my-skill/rust/Cargo.toml': '[package]\nname = "d"\n' });
    assert.equal(fs.realpathSync(resolveRustTarget({ skill: 'my-skill' }, { cwd: unrelated, scriptRepoRoot: fakeOrigin }).worktreeRoot), fs.realpathSync(fakeOrigin));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('T2: subcommand aliases, filter/package injection safety, macOS mode=all filter clear, --bin binding, warmKey cap', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-t2-'));
  try {
    const wsDir = path.join(tmp, 'ws');
    initGitRepo(wsDir, {
      '.gitignore': 'target/\nout/\n',
      'Cargo.toml': '[workspace]\nmembers = ["pkg-a", "pkg-b"]\n',
      'pkg-a/Cargo.toml': '[package]\nname = "pkg-a"\nversion = "0.1.0"\n',
      'pkg-a/src/main.rs': 'fn main() {}\n',
      'pkg-b/Cargo.toml': '[package]\nname = "pkg-b"\nversion = "0.1.0"\n',
      'pkg-b/src/main.rs': 'fn main() {}\n',
    });
    for (const alias of ['test', 'check-all', 'clippy']) {
      const r = runBuilder([alias, '--dry-run'], { cwd: wsDir });
      assert.ok(r.status === 0 && new RegExp(`mode=${alias}`).test(r.stderr));
    }
    assert.notEqual(runBuilder(['clippy', '--mode', 'test', '--dry-run'], { cwd: wsDir }).status, 0);
    assert.notEqual(runBuilder(['clippy', '--filter', 'x', '--dry-run'], { cwd: wsDir }).status, 0);
    assert.throws(() => validatePackageNames(['-x']), BuildExitError);
    assert.throws(() => validatePackageNames(['--release']), BuildExitError);
    assert.throws(() => validateTestFilter('foo', 'clippy'), BuildExitError);
    assert.throws(() => validateTestFilter('-x', 'test'), BuildExitError);

    const trickyFilter = "it's $HOME; `id` test";
    assert.match(buildRemoteCargoShellCommand({ mode: 'test', isWorkspace: true, filter: trickyFilter }), /cargo test --workspace 'it'\\''s \$HOME; `id` test'/);
    const fakeBin = path.join(tmp, 'bin');
    const cargoLog = path.join(tmp, 'cargo.jsonl');
    makeFakeCargo(fakeBin, cargoLog);
    assert.equal(runBuilder(['test', '--filter', trickyFilter, '--force-local'], { cwd: wsDir, env: cleanEnv({ PATH: `${fakeBin}:${process.env.PATH}` }) }).status, 0);
    assert.equal(readJsonl(cargoLog).at(-1).args.at(-1), trickyFilter);

    const relDir = path.join(wsDir, 'target', 'release');
    fs.mkdirSync(relDir, { recursive: true });
    fs.writeFileSync(path.join(relDir, 'bin-a'), 'STALE');
    const fakeBin2 = path.join(tmp, 'bin2');
    makeFakeCargo(fakeBin2, path.join(tmp, 'cargo2.jsonl'), { failOnBin: 'bin-a' });
    assert.notEqual(
      runBuilder(['build', '--mode', 'release', '-p', 'pkg-b', '--out-dir', './out', '--bin', 'bin-a', '--force-local'], { cwd: wsDir, env: cleanEnv({ PATH: `${fakeBin2}:${process.env.PATH}` }) }).status,
      0,
    );
    assert.equal(fs.existsSync(path.join(wsDir, 'out', 'bin-a')), false);
    const stepArgs = buildCargoCommandSteps({ mode: 'release', packages: ['pkg-b'], releaseBin: 'bin-a' })[0];
    assert.ok(stepArgs.includes('--bin') && stepArgs.includes('bin-a'));

    if (process.platform === 'darwin') {
      const fakeHome = path.join(tmp, 'home-all');
      writeApiKey(fakeHome);
      const fakeSdk = path.join(tmp, 'sdk-all.mjs');
      writeFakeSdk(fakeSdk);
      const fakeBinAll = path.join(tmp, 'bin-all');
      const logAll = path.join(tmp, 'cargo-all.jsonl');
      makeFakeCargo(fakeBinAll, logAll);
      writeExec(path.join(fakeBinAll, 'e2b'), `#!${process.execPath}\nprocess.stdout.write('Private id1 p/mochan-rust-l 8\\n');\n`);
      const allRes = runBuilder(['build', '--mode', 'all', '--filter', 'only_this_test'], {
        cwd: wsDir,
        env: cleanEnv({ HOME: fakeHome, PATH: `${fakeBinAll}:${process.env.PATH}`, E2B_SDK_PATH: fakeSdk }),
      });
      assert.equal(allRes.status, 0, allRes.stderr);
      const allCalls = readJsonl(logAll);
      assert.ok(allCalls.length === 1 && allCalls[0].args[0] === 'build' && allCalls[0].args.includes('--release') && !allCalls[0].args.includes('only_this_test'));
    }

    assert.equal(computeWarmSandboxKey({ isSkillMode: true, repoName: 'mochan-skills', targetLabel: 'tri-orchestrator', tierKey: 'm' }), 'tri-orchestrator:m');
    const capped = computeWarmSandboxKey({ isSkillMode: false, repoName: 'r'.repeat(60), targetLabel: 't'.repeat(60), tierKey: 'l', packages: ['a'.repeat(120), 'b'.repeat(120)] });
    assert.ok(capped.length <= 126 && /:l:h_[0-9a-f]{24}$/.test(capped));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('T3: archive file filtering and GNU/BSD tar compatibility from external cwd with same-named Makefile', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-t3-'));
  try {
    const extCwd = path.join(tmp, 'ext-cwd');
    const rustDir = path.join(tmp, 'target-repo');
    const secretOutside = path.join(tmp, 'secret.rs');
    fs.mkdirSync(extCwd, { recursive: true });
    fs.writeFileSync(path.join(extCwd, 'Makefile'), 'EXTERNAL_MAKEFILE\n');
    fs.writeFileSync(secretOutside, 'const S: &str = "leak";\n');

    const included = {
      Makefile: 'TARGET_MAKEFILE\n', 'Cargo.toml': '[workspace]\nmembers = ["crates/a"]\n',
      'crates/a/Cargo.toml': '[package]\nname = "a"\nversion = "0.1.0"\n', 'crates/a/src/lib.rs': 'pub fn ok() -> bool { true }\n',
      'prompts/coder.md': '# p\n', 'tests/fixtures/sample.json': '{"ok":true}\n',
      'config/workflow.example.yaml': 'ex: true\n', '.env.example': 'FOO=bar\n',
      'session-archive/passphrase.example.txt': 'REPLACE_WITH_YOUR_PASSPHRASE\n',
    };
    const excluded = [
      '.git', 'config/workflow.yaml', 'crates/a/workflow.yaml', 'config.local.json',
      'passphrase.local.txt', 'session-archive/passphrase.local.txt', '.cargo/credentials.toml',
      '.env', '.env.production', 'example.key', 'secret.token', 'cert.pem', 'AGENTS.md',
      'data/app.sqlite', 'node_modules/pkg/index.js', '.build/cache.txt',
    ];
    for (const [rel, val] of [...Object.entries(included), ...excluded.map((e) => [e, 'SECRET\n'])]) {
      const full = path.join(rustDir, rel);
      fs.mkdirSync(path.dirname(full), { recursive: true });
      fs.writeFileSync(full, val);
    }
    fs.symlinkSync(secretOutside, path.join(rustDir, 'crates', 'a', 'leak.rs'));

    const { relFiles } = collectRustArchiveFiles(rustDir);
    assert.deepEqual(relFiles, Object.keys(included).sort());

    const tarBins = ['tar', ...(spawnSync('gtar', ['--version']).status === 0 ? ['gtar'] : [])];
    for (const tarBin of tarBins) {
      const tarPath = path.join(tmp, `out-${tarBin}.tar.gz`);
      const extractDir = path.join(tmp, `extract-${tarBin}`);
      fs.mkdirSync(extractDir, { recursive: true });
      const pack = spawnSync(tarBin, ['-czf', tarPath, '--no-recursion', '-C', rustDir, '--null', '-T', '-'], {
        cwd: extCwd, input: Buffer.from(relFiles.join('\0') + '\0', 'utf8'), env: { ...process.env, COPYFILE_DISABLE: '1' },
      });
      assert.equal(pack.status, 0, `${tarBin}: ${pack.stderr}`);
      assert.equal(spawnSync(tarBin, ['-xzf', tarPath, '-C', extractDir]).status, 0);
      assert.equal(fs.readFileSync(path.join(extractDir, 'Makefile'), 'utf8'), 'TARGET_MAKEFILE\n');
      for (const k of Object.keys(included)) assert.equal(fs.existsSync(path.join(extractDir, k)), true, k);
      for (const d of [...excluded, 'crates/a/leak.rs']) assert.equal(fs.existsSync(path.join(extractDir, d)), false, d);
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('T4: cache/lock inference, gitignore guard, cross-worktree lockf & Linux flock fd-mode serialization without ./3', async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-t4-'));
  try {
    const xdgHome = path.join(tmp, 'xdg');
    const agentMain = path.join(tmp, 'agent-main');
    initGitRepo(agentMain, {
      '.gitignore': '.build/\ntarget/\nout/\n', Makefile: 'LOCK := .build/alyse-make.lock\n',
      'Cargo.toml': '[package]\nname = "demo"\nversion = "0.1.0"\n', 'src/main.rs': 'fn main() {}\n',
    });
    const lay = resolveLocalCacheLayout(agentMain, { env: { XDG_CACHE_HOME: xdgHome } });
    assert.equal(lay.layoutKind, 'dot-build');
    assert.equal(lay.sharedTarget, path.join(agentMain, '.build', 'cargo-target'));
    assert.equal(lay.lockFile, path.join(agentMain, '.build', 'alyse-make.lock'));
    assert.equal(lay.warmStatePath, path.join(agentMain, '.build', 'e2b-cache', 'warm-sandboxes.json'));

    assert.equal(resolveLocalCacheLayout(agentMain, { sharedTargetOverride: path.join(agentMain, '.build', 'cargo-target'), env: { XDG_CACHE_HOME: xdgHome } }).lockFile, path.join(agentMain, '.build', 'alyse-make.lock'));
    assert.throws(() => resolveLocalCacheLayout(agentMain, { sharedTargetOverride: path.join(agentMain, '.build', 'cargo-target'), lockFileOverride: path.join(agentMain, '.build', 'other.lock'), env: { XDG_CACHE_HOME: xdgHome } }), /bypasses Makefile shared lock/);
    assert.equal(resolveLocalCacheLayout(agentMain, { sharedTargetOverride: path.join(agentMain, 'target'), env: { XDG_CACHE_HOME: xdgHome } }).lockFile, path.join(agentMain, 'target', '.e2b-cargo.lock'));

    const unigRepo = path.join(tmp, 'unignored');
    initGitRepo(unigRepo, { 'Cargo.toml': '[package]\nname = "u"\nversion = "0.1.0"\n', 'src/lib.rs': '' });
    for (const d of ['.build', '.cargo-target', '.e2b-cache']) fs.mkdirSync(path.join(unigRepo, d));
    const layUnig = resolveLocalCacheLayout(unigRepo, { env: { XDG_CACHE_HOME: xdgHome } });
    assert.equal(layUnig.layoutKind, 'xdg-cache');
    assert.throws(() => resolveLocalCacheLayout(unigRepo, { sharedTargetOverride: path.join(unigRepo, '.build'), env: { XDG_CACHE_HOME: xdgHome } }), /unignored or tracked/i);
    assert.throws(() => resolveLocalCacheLayout(unigRepo, { lockFileOverride: path.join(unigRepo, 'dirty.lock'), env: { XDG_CACHE_HOME: xdgHome } }), /unignored or tracked/i);

    const fakeBin = path.join(tmp, 'bin-unig');
    makeFakeCargo(fakeBin, path.join(tmp, 'unig-cargo.jsonl'));
    assert.equal(runBuilder(['check', '--force-local'], { cwd: unigRepo, env: cleanEnv({ PATH: `${fakeBin}:${process.env.PATH}`, XDG_CACHE_HOME: xdgHome }) }).status, 0);
    mutateWarmState({ op: 'set', key: 'u:m', entry: { sandboxId: 'sb-1', tier: 'm', pausedAt: '2026-12-29T00:00:00Z' } }, { statePath: layUnig.warmStatePath, cwd: unigRepo });
    assert.equal(spawnSync('git', ['-C', unigRepo, 'status', '--porcelain'], { encoding: 'utf8', env: cleanEnv() }).stdout.trim(), '');

    const wt1 = path.join(tmp, 'wt1');
    const wt2 = path.join(tmp, 'wt2');
    assert.equal(spawnSync('git', ['-C', agentMain, 'worktree', 'add', '-q', '-b', 'b1', wt1], { env: cleanEnv() }).status, 0);
    assert.equal(spawnSync('git', ['-C', agentMain, 'worktree', 'add', '-q', '-b', 'b2', wt2], { env: cleanEnv() }).status, 0);

    const raceBin = path.join(tmp, 'bin-race');
    const raceLog = path.join(tmp, 'race.jsonl');
    makeFakeCargo(raceBin, raceLog, { sleepMs: 220, produceBin: 'demo' });
    await Promise.all([wt1, wt2].map((wt) => spawnAsync(process.execPath, [BUILDER, 'build', '--mode', 'release', '--bin', 'demo', '--out-dir', './out', '--force-local'], { cwd: wt, env: cleanEnv({ PATH: `${raceBin}:${process.env.PATH}`, XDG_CACHE_HOME: xdgHome }) })));
    const raceRuns = readJsonl(raceLog).sort((a, b) => a.tStart - b.tStart);
    assert.ok(raceRuns.length === 2 && raceRuns[1].tStart >= raceRuns[0].tEnd - 10);

    const flockDir = path.join(tmp, 'flock-bin');
    const flockLog = path.join(tmp, 'flock.jsonl');
    const fakeFlock = path.join(flockDir, 'flock');
    writeExec(fakeFlock, `#!/usr/bin/env python3\nimport fcntl, json, os, sys\nfd = int(sys.argv[1]); st = os.fstat(fd); fcntl.flock(fd, fcntl.LOCK_EX)\nwith open(${JSON.stringify(flockLog)}, 'a') as f: f.write(json.dumps({"exe": sys.argv[0], "arg": sys.argv[1], "ino": st.st_ino}) + "\\n")\n`);
    const flockTiming = path.join(tmp, 'flock-timing.jsonl');
    const lockFile = path.join(agentMain, '.build', 'alyse-make.lock');
    fs.mkdirSync(path.dirname(lockFile), { recursive: true });
    const workerCode = `import { executeLockedShell } from ${JSON.stringify(new URL('../scripts/e2b-build.mjs', import.meta.url).href)};
const [wt, lockFile, flockDir, tf] = process.argv.slice(1);
const sh = ${JSON.stringify(process.execPath)} + ' -e ' + JSON.stringify("const fs=require('node:fs');const s=Date.now();Atomics.wait(new Int32Array(new SharedArrayBuffer(4)),0,0,200);fs.appendFileSync(" + JSON.stringify(tf) + ",JSON.stringify({s,e:Date.now()})+'\\\\n');");
executeLockedShell({ lockFile, cwd: wt, env: process.env, fullShell: sh, platform: 'linux', pathEnv: flockDir });`;
    await Promise.all([wt1, wt2].map((wt) => spawnAsync(process.execPath, ['--input-type=module', '-e', workerCode, wt, lockFile, flockDir, flockTiming])));
    const lockIno = Number(fs.lstatSync(lockFile, { bigint: true }).ino);
    const fCalls = readJsonl(flockLog);
    assert.equal(fCalls.length, 2);
    for (const c of fCalls) assert.ok(fs.realpathSync(c.exe) === fs.realpathSync(fakeFlock) && c.arg === '3' && c.ino === lockIno);
    const timings = readJsonl(flockTiming).sort((a, b) => a.s - b.s);
    assert.ok(timings[1].s >= timings[0].e - 10);
    assert.equal(fs.existsSync(path.join(wt1, '3')) || fs.existsSync(path.join(wt2, '3')), false);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('T5: internal subprocess trusted cwd checks (TMPDIR-isolated wrong-repo refusal) and cross-repo cleanup', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-t5-'));
  try {
    const [repoA, repoB, repoC, xdgHome, isoTmp] = ['repoA', 'repoB', 'repoC-xdg', 'xdg', 'iso-tmp'].map((n) => path.join(tmp, n));
    fs.mkdirSync(isoTmp, { recursive: true });
    initGitRepo(repoA, { '.gitignore': '.cargo-target/\n.e2b-cache/\nout/\n', 'Cargo.toml': '[package]\nname = "a"\nversion = "0.1.0"\n', 'src/main.rs': 'fn main(){}\n' });
    initGitRepo(repoB, { '.gitignore': '.cargo-target/\n.e2b-cache/\nout/\n', 'Cargo.toml': '[package]\nname = "b"\nversion = "0.1.0"\n', 'src/main.rs': 'fn main(){}\n' });
    initGitRepo(repoC, { 'Cargo.toml': '[package]\nname = "c"\nversion = "0.1.0"\n', 'src/lib.rs': '' });

    const layA = resolveLocalCacheLayout(repoA, { env: { XDG_CACHE_HOME: xdgHome } });
    const builtA = path.join(layA.sharedTarget, 'release', 'a');
    fs.mkdirSync(path.dirname(builtA), { recursive: true });
    fs.writeFileSync(builtA, '#!/bin/sh\necho ok\n', { mode: 0o755 });
    const dstA = path.join(repoA, 'out', 'a');
    assert.notEqual(runBuilder(['_install-binary', '--out-dir', builtA, dstA], { cwd: repoA }).status, 0);
    fs.writeFileSync(layA.lockFile, '');
    assert.notEqual(runBuilder(['_install-binary', '--out-dir', builtA, dstA], { cwd: repoB }).status, 0);
    assert.notEqual(runBuilder(['_install-binary', '--out-dir', builtA, path.join(repoA, '.git', 'a')], { cwd: repoA }).status, 0);
    assert.equal(runBuilder(['_install-binary', '--out-dir', builtA, dstA], { cwd: repoA }).status, 0);

    const layC = resolveLocalCacheLayout(repoC, { env: { XDG_CACHE_HOME: xdgHome } });
    for (const sid of ['sb-1', 'sb-2']) mutateWarmState({ op: 'set', key: 'c:m', entry: { sandboxId: sid, tier: 'm', pausedAt: '2026-12-29T00:00:00Z' } }, { statePath: layC.warmStatePath, cwd: repoC });
    assert.equal(JSON.parse(fs.readFileSync(layC.warmStatePath, 'utf8'))['c:m'].sandboxId, 'sb-2');

    const layB = resolveLocalCacheLayout(repoB, { env: { XDG_CACHE_HOME: xdgHome } });
    fs.mkdirSync(path.dirname(layB.warmStatePath), { recursive: true });
    fs.writeFileSync(`${layB.warmStatePath}.lock`, '');
    const wrongWarm = runBuilder(['_warm-state-mutate', layB.warmStatePath], {
      cwd: repoA, input: '{"op":"clear"}', env: cleanEnv({ TMPDIR: isoTmp, TMP: isoTmp, TEMP: isoTmp, XDG_CACHE_HOME: xdgHome }),
    });
    assert.ok(wrongWarm.status !== 0 && /outside \.e2b-cache or tmpdir/.test(wrongWarm.stderr));

    assert.deepEqual(resolveCleanupRepoFilter({ allRepos: true }, { cwd: repoA }), { allRepos: true, repoName: null, mainRoot: null });
    assert.equal(resolveCleanupRepoFilter({ repo: 'custom-repo' }, { cwd: repoA }).repoName, 'custom-repo');
    assert.throws(() => resolveCleanupRepoFilter({ allRepos: true, repo: 'x' }, { cwd: repoA }), BuildExitError);

    const fakeBin = path.join(tmp, 'bin-clean');
    const cleanLog = path.join(tmp, 'clean-calls.jsonl');
    const fakeHome = path.join(tmp, 'home-clean');
    writeApiKey(fakeHome);
    writeExec(path.join(fakeBin, 'e2b'), `#!${process.execPath}\nimport fs from 'node:fs';\nfs.appendFileSync(${JSON.stringify(cleanLog)}, JSON.stringify(process.argv.slice(2)) + '\\n');\nprocess.exit(process.env.FAIL_KILL === '1' && process.argv[3] === 'kill' ? 1 : 0);\n`);
    fs.mkdirSync(path.dirname(layA.warmStatePath), { recursive: true });
    fs.writeFileSync(layA.warmStatePath, JSON.stringify({ 'a:m': { sandboxId: 'sb-keep' } }));
    assert.notEqual(runBuilder(['cleanup', '--all'], { cwd: repoA, env: cleanEnv({ HOME: fakeHome, PATH: `${fakeBin}:${process.env.PATH}`, FAIL_KILL: '1' }) }).status, 0);
    assert.match(fs.readFileSync(layA.warmStatePath, 'utf8'), /sb-keep/);
    assert.equal(runBuilder(['cleanup', '--all-repos'], { cwd: repoA, env: cleanEnv({ HOME: fakeHome, PATH: `${fakeBin}:${process.env.PATH}` }) }).status, 0);
    const cleanCalls = readJsonl(cleanLog);
    assert.ok(cleanCalls[0].includes('repo=repoA') && !cleanCalls.at(-2).includes('-m'));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('T6: --fallback-on-cloud-error boundaries, corrupt OAuth zero-leakage sentinel, and native ENOSPC fallback', async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-t6-'));
  try {
    const repo = path.join(tmp, 'proj');
    initGitRepo(repo, { '.gitignore': 'target/\n', 'Cargo.toml': '[package]\nname = "p"\nversion = "0.1.0"\n', 'src/lib.rs': '' });
    const xdgHome = path.join(tmp, 'xdg');
    const sentinel = 'SENTINEL_CORRUPT_OAUTH_987654';
    const fakeHome = path.join(tmp, 'home');
    fs.mkdirSync(path.join(fakeHome, '.e2b'), { recursive: true });
    fs.writeFileSync(path.join(fakeHome, '.e2b', 'config.json'), `{corrupt "${sentinel}"`);

    const fakeBin = path.join(tmp, 'bin');
    const cargoLog = path.join(tmp, 'cargo.jsonl');
    makeFakeCargo(fakeBin, cargoLog);
    writeExec(path.join(fakeBin, 'e2b'), `#!${process.execPath}\nconst a = process.argv.slice(2);\nif (a[0] === 'auth') process.exit(0);\nif (a[0] === 'template' && a[1] === 'list') { if (process.env.FAKE_TPL === 'fail') process.exit(1); if (process.env.FAKE_TPL === 'empty') { process.stdout.write('No templates\\n'); process.exit(0); } process.stdout.write('Private id1 p/mochan-rust-s 2\\nPrivate id2 p/mochan-rust-m 4\\n'); }\n`);
    const readyFile = path.join(tmp, 'sigterm-ready');
    const fakeSdk = path.join(tmp, 'sdk.mjs');
    writeFakeSdk(fakeSdk, { readyFile });
    const runCase = (args, extraEnv = {}) => {
      fs.rmSync(cargoLog, { force: true });
      const res = runBuilder(args, { cwd: repo, env: cleanEnv({ HOME: fakeHome, XDG_CACHE_HOME: xdgHome, PATH: `${fakeBin}:${process.env.PATH}`, E2B_SDK_PATH: fakeSdk, ...extraEnv }) });
      return { res, localCalls: readJsonl(cargoLog) };
    };

    const corruptOff = runCase(['check']);
    assert.ok(corruptOff.res.status !== 0 && !(corruptOff.res.stdout + corruptOff.res.stderr).includes(sentinel) && corruptOff.localCalls.length === 0);
    const corruptOn = runCase(['check', '--fallback-on-cloud-error']);
    assert.ok(corruptOn.res.status === 0 && !(corruptOn.res.stdout + corruptOn.res.stderr).includes(sentinel) && corruptOn.localCalls.length === 1);

    const keyPath = writeApiKey(fakeHome, 'e2b_t6_valid_key_123456', 0o400);
    for (const extraEnv of [{ FAKE_TPL: 'fail' }, { FAKE_TPL: 'empty' }, { FAKE_SB: 'create-fail' }]) {
      const r = runCase(['check', '--fallback-on-cloud-error'], extraEnv);
      assert.ok(r.res.status === 0 && r.localCalls.length === 1 && r.localCalls[0].hasApiKey === false);
    }
    assert.ok(runCase(['check', '--fallback-on-cloud-error'], { FAKE_SB: 'exit-101' }).res.status === 101 && readJsonl(cargoLog).length === 0);
    assert.ok(runCase(['check', '--fallback-on-cloud-error'], { E2B_SDK_PATH: path.join(tmp, 'nope.mjs') }).res.status !== 0 && readJsonl(cargoLog).length === 0);
    if (process.platform !== 'win32') {
      fs.chmodSync(keyPath, 0o644);
      assert.ok(runCase(['check', '--fallback-on-cloud-error']).res.status !== 0 && readJsonl(cargoLog).length === 0);
      fs.chmodSync(keyPath, 0o400);
    }

    fs.rmSync(cargoLog, { force: true });
    const sigChild = spawn(process.execPath, [BUILDER, 'check', '--fallback-on-cloud-error'], { cwd: repo, env: cleanEnv({ HOME: fakeHome, XDG_CACHE_HOME: xdgHome, PATH: `${fakeBin}:${process.env.PATH}`, E2B_SDK_PATH: fakeSdk, FAKE_SB: 'sleep' }) });
    const sigExit = once(sigChild, 'exit');
    for (let i = 0; i < 100 && !fs.existsSync(readyFile); i++) await new Promise((r) => setTimeout(r, 25));
    assert.equal(fs.existsSync(readyFile), true);
    sigChild.kill('SIGTERM');
    assert.ok((await sigExit)[0] === 143 && !fs.existsSync(cargoLog));

    const enospc = runCase(['check'], { FAKE_SB: 'enospc' });
    assert.ok(enospc.res.status === 0 && enospc.localCalls.length === 1);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('Makefile install-e2b-rust: refuses linked worktree and atomically replaces symlink in isolated HOME', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-mk-'));
  try {
    const gitCommon = spawnSync('git', ['-C', REPO_ROOT, 'rev-parse', '--path-format=absolute', '--git-common-dir'], { encoding: 'utf8' }).stdout.trim();
    const gitDir = spawnSync('git', ['-C', REPO_ROOT, 'rev-parse', '--path-format=absolute', '--git-dir'], { encoding: 'utf8' }).stdout.trim();
    if (gitDir !== gitCommon) {
      const wtDeny = spawnSync('make', ['-C', REPO_ROOT, 'install-e2b-rust'], { encoding: 'utf8', env: cleanEnv({ HOME: path.join(tmp, 'u') }) });
      assert.ok(wtDeny.status !== 0 && /Refusing to run install (?:inside a linked git worktree|outside the main repository)/.test(wtDeny.stderr));
    }
    const mkText = fs.readFileSync(path.join(REPO_ROOT, 'Makefile'), 'utf8');
    const fakeMain = path.join(tmp, 'main-repo');
    initGitRepo(fakeMain, { Makefile: mkText, 'scripts/e2b-build.mjs': '#!/usr/bin/env node\nconsole.log("Usage:");\n' });
    const fakeHome = path.join(tmp, 'home');
    const dst = path.join(fakeHome, '.local', 'bin', 'e2b-rust');
    const env = cleanEnv({ HOME: fakeHome });
    const r1 = spawnSync('make', ['-C', fakeMain, 'install-e2b-rust'], { encoding: 'utf8', env });
    assert.equal(r1.status, 0, r1.stderr);
    assert.ok(fs.lstatSync(dst).isSymbolicLink() && fs.realpathSync(dst) === fs.realpathSync(path.join(fakeMain, 'scripts', 'e2b-build.mjs')));
    fs.unlinkSync(dst); fs.symlinkSync(path.join(tmp, 'old-target'), dst);
    const r2 = spawnSync('make', ['-C', fakeMain, 'install-e2b-rust'], { encoding: 'utf8', env });
    assert.equal(r2.status, 0, r2.stderr);
    assert.equal(fs.realpathSync(dst), fs.realpathSync(path.join(fakeMain, 'scripts', 'e2b-build.mjs')));
    fs.unlinkSync(dst); fs.writeFileSync(dst, 'keep');
    assert.ok(spawnSync('make', ['-C', fakeMain, 'install-e2b-rust'], { encoding: 'utf8', env }).status !== 0 && fs.readFileSync(dst, 'utf8') === 'keep');
    fs.unlinkSync(dst); fs.mkdirSync(dst);
    assert.ok(spawnSync('make', ['-C', fakeMain, 'install-e2b-rust'], { encoding: 'utf8', env }).status !== 0 && fs.lstatSync(dst).isDirectory());
    fs.rmdirSync(dst);
    const recipeJs = mkText.match(/install-e2b-rust:[\s\S]*?@\$\(NODE\)\s+-e\s+'([^']*)'/)?.[1] ?? '';
    assert.ok(recipeJs.length > 0 && !recipeJs.includes('\\'), 'GNU Make 4.x preserves backslash-newline inside single quotes');
    const rDirect = spawnSync(process.execPath, ['-e', recipeJs], { cwd: fakeMain, encoding: 'utf8', env });
    assert.equal(rDirect.status, 0, rDirect.stderr);
  } finally { fs.rmSync(tmp, { recursive: true, force: true }); }
});
