#!/usr/bin/env node
/**
 * Zero-cost local unit tests for scripts/e2b-build.mjs and Makefile worktree guard.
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
  getMainRepoRoot,
  installBinarySafely,
  loadE2bSdk,
  mutateWarmState,
  parseCargoTomlBinName,
  parseTemplateListOutput,
  resolveEffectivePlatformKey,
  withFileLock,
} from './e2b-build.mjs';

function trySymlink(target, linkPath, type = undefined) {
  try {
    fs.symlinkSync(target, linkPath, type);
    return true;
  } catch (err) {
    if (process.platform === 'win32' && (err?.code === 'EPERM' || err?.code === 'EACCES')) {
      return false;
    }
    throw err;
  }
}

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');
const BUILDER = path.join(REPO_ROOT, 'scripts', 'e2b-build.mjs');

function runBuilder(args) {
  return spawnSync('node', [BUILDER, ...args], {
    cwd: REPO_ROOT,
    encoding: 'utf8',
  });
}

test('rejects invalid numeric flags and path traversal inputs (F21)', () => {
  const badCases = [
    ['build', '--skill', 'tri-orchestrator', '--timeout', 'abc', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--timeout', '30', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--timeout', '99999', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--simulate-est-gb', '8.5GB', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--simulate-est-gb', '-1', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--cpu', 'abc', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--cpu', '-1', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--mem', '128', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--bin', '../../outside', '--dry-run'],
    ['build', '--skill', '../outside', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--mode', 'cross-macos', '--dry-run'],
    ['templates', '--tiers', '', '--dry-run'],
  ];
  for (const args of badCases) {
    const res = runBuilder(args);
    assert.notEqual(res.status, 0, `expected failure for ${args.join(' ')}, got stdout=${res.stdout}`);
  }
});

test('selects tiers, check-all mode, and triggers 10GB fallback gate', () => {
  const checkAll = runBuilder(['build', '--skill', 'tri-orchestrator', '--mode', 'check-all', '--dry-run']);
  assert.equal(checkAll.status, 0, checkAll.stderr);
  assert.match(checkAll.stderr, /mode=check-all/);
  assert.match(checkAll.stderr, /tier=m|tier=s/);

  const fallback = runBuilder([
    'build',
    '--skill',
    'tri-orchestrator',
    '--mode',
    'test',
    '--simulate-est-gb',
    '8.0',
    '--dry-run',
  ]);
  assert.equal(fallback.status, 0, fallback.stderr);
  assert.match(fallback.stderr, /10GB DISK GATE TRIGGERED/);
});

test('parseCargoTomlBinName respects sections, comments, and single quotes (F27)', () => {
  assert.equal(
    parseCargoTomlBinName(`
[package]
# name = "commented-out"
crate_name = "wrong"
name = 'pkg-single'
`),
    'pkg-single',
  );
  assert.equal(
    parseCargoTomlBinName(`
[package]
name = "pkg-name"
[[bin]]
# name = "ignored"
name = "actual-bin" # inline comment
`),
    'actual-bin',
  );
  assert.equal(
    parseCargoTomlBinName(`
[workspace]
members = ["a", "b"]
`),
    null,
  );
});

test('parseTemplateListOutput matches project/name exactly without substring false positives (F25)', () => {
  const sample = `
ACCESS    TEMPLATE ID            TEMPLATE NAME                   VCPUS
Private   2z066rogt5t8i46zf7wh   mochans-project/mochan-rust-l   8
Private   11111111111111111111   mochans-project/mochan-rust-small 2
`;
  assert.deepEqual(parseTemplateListOutput(sample), ['mochan-rust-l']);
});

test('Makefile assert_main_repo refuses linked worktree even with inherited GIT_DIR (F28)', () => {
  const gitCommon = spawnSync(
    'git',
    ['-C', REPO_ROOT, 'rev-parse', '--path-format=absolute', '--git-common-dir'],
    { encoding: 'utf8' },
  ).stdout.trim();
  const gitDir = spawnSync(
    'git',
    ['-C', REPO_ROOT, 'rev-parse', '--path-format=absolute', '--git-dir'],
    { encoding: 'utf8' },
  ).stdout.trim();

  if (gitDir !== gitCommon) {
    const res = spawnSync('make', ['-C', REPO_ROOT, 'install-readonly-guard'], {
      encoding: 'utf8',
      env: { ...process.env, GIT_DIR: gitCommon },
    });
    assert.notEqual(res.status, 0, 'install must fail inside linked worktree even with GIT_DIR');
  }
});

test('A-07: executing e2b-build.mjs through a symlink invokes CLI entrypoint', (t) => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-symlink-'));
  try {
    const link = path.join(tmp, 'e2b-build-link.mjs');
    if (!trySymlink(BUILDER, link, 'file')) {
      t.skip('symlinks require elevated privileges on this Windows host');
      return;
    }
    const res = spawnSync(process.execPath, [link, '--help'], {
      cwd: REPO_ROOT,
      encoding: 'utf8',
    });
    assert.equal(res.status, 0, res.stderr);
    assert.match(res.stdout, /Usage:/, 'symlink invocation must print help rather than exiting silently');

    const dry = spawnSync(
      process.execPath,
      [link, 'build', '--skill', 'agy-instincts', '--mode', 'fmt', '--dry-run'],
      { cwd: REPO_ROOT, encoding: 'utf8' },
    );
    assert.equal(dry.status, 0, dry.stderr);
    assert.match(dry.stderr, /Plan: skill=agy-instincts/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('B-05: loadE2bSdk fails closed on explicit E2B_SDK_PATH and reports probe errors', async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-sdk-err-'));
  try {
    // Whitespace-only E2B_SDK_PATH rejected
    await assert.rejects(
      () => loadE2bSdk({ env: { E2B_SDK_PATH: '   ' }, importFn: () => assert.fail('must not probe') }),
      /whitespace/,
    );

    // Missing explicit E2B_SDK_PATH rejected without probing fallback candidates
    const missing = path.join(tmp, 'missing-sdk.mjs');
    await assert.rejects(
      () => loadE2bSdk({ env: { E2B_SDK_PATH: missing }, importFn: () => assert.fail('must not probe') }),
      /does not exist/,
    );

    // Broken explicit E2B_SDK_PATH surfaces real import error (real dynamic import)
    const badSdk = path.join(tmp, 'broken-sdk.mjs');
    fs.writeFileSync(badSdk, "throw new Error('UNIQUE_SDK_BOOM_42');\n", 'utf8');
    await assert.rejects(
      () => loadE2bSdk({ env: { E2B_SDK_PATH: badSdk } }),
      /UNIQUE_SDK_BOOM_42/,
    );

    // Valid explicit E2B_SDK_PATH loads cleanly (including relative path)
    const okSdk = path.join(tmp, 'good-sdk.mjs');
    fs.writeFileSync(okSdk, 'export const Sandbox = { marker: 77 };\n', 'utf8');
    const relPath = path.relative(process.cwd(), okSdk);
    const loaded = await loadE2bSdk({ env: { E2B_SDK_PATH: relPath } });
    assert.equal(loaded.Sandbox.marker, 77);

    // Unset E2B_SDK_PATH preserves C-07 probe fallback and surfaces non-MODULE_NOT_FOUND errors
    const seen = [];
    await assert.rejects(
      () =>
        loadE2bSdk({
          env: {},
          existsFn: (p) => p.includes('/opt/homebrew/'),
          importFn: async (spec) => {
            seen.push(spec);
            if (spec === 'e2b') {
              const e = new Error('not installed');
              e.code = 'ERR_MODULE_NOT_FOUND';
              throw e;
            }
            throw new SyntaxError('BROKEN_GLOBAL_SDK');
          },
        }),
      /Probe errors:.*BROKEN_GLOBAL_SDK/,
    );
    assert.equal(seen.length, 2);

    // Existing absolute candidate throwing transitive ERR_MODULE_NOT_FOUND IS reported (F14)
    await assert.rejects(
      () =>
        loadE2bSdk({
          env: {},
          existsFn: (p) => p.includes('/opt/homebrew/'),
          importFn: async (spec) => {
            if (spec === 'e2b') {
              const e = new Error('missing');
              e.code = 'ERR_MODULE_NOT_FOUND';
              throw e;
            }
            const depErr = new Error("Cannot find package 'missing-transitive-dep'");
            depErr.code = 'ERR_MODULE_NOT_FOUND';
            throw depErr;
          },
        }),
      /Probe errors:.*missing-transitive-dep/,
    );

    // Unset E2B_SDK_PATH succeeds when Homebrew candidate imports
    const hb = await loadE2bSdk({
      env: {},
      existsFn: (p) => p.includes('/opt/homebrew/'),
      importFn: async (spec) => {
        if (spec === 'e2b') {
          const e = new Error('missing');
          e.code = 'ERR_MODULE_NOT_FOUND';
          throw e;
        }
        return { Sandbox: 'homebrew-ok' };
      },
    });
    assert.equal(hb.Sandbox, 'homebrew-ok');
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('B-05: getMainRepoRoot strips inherited GIT_* (keeping GIT_EXEC_PATH) and warns on fallback', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-git-root-'));
  try {
    const realRepo = path.join(tmp, 'real');
    const decoyRepo = path.join(tmp, 'decoy');
    fs.mkdirSync(realRepo);
    fs.mkdirSync(decoyRepo);
    const cleanEnv = Object.fromEntries(
      Object.entries(process.env).filter(([k]) => !k.startsWith('GIT_')),
    );
    assert.equal(spawnSync('git', ['-C', realRepo, 'init', '-q'], { env: cleanEnv }).status, 0);
    assert.equal(spawnSync('git', ['-C', decoyRepo, 'init', '-q'], { env: cleanEnv }).status, 0);

    const warnings = [];
    const resolved = getMainRepoRoot({
      repoRoot: realRepo,
      warnFn: (m) => warnings.push(m),
      env: {
        ...cleanEnv,
        GIT_DIR: path.join(decoyRepo, '.git'),
        GIT_WORK_TREE: decoyRepo,
        GIT_CONFIG_COUNT: '1',
        GIT_CEILING_DIRECTORIES: realRepo,
      },
    });
    assert.equal(fs.realpathSync(resolved), fs.realpathSync(realRepo));
    assert.equal(warnings.length, 0);

    // Preserves GIT_EXEC_PATH, strips mixed-case GIT_* keys (F19c), and sets GIT_OPTIONAL_LOCKS=0
    let capturedEnv = null;
    const fakeRoot = getMainRepoRoot({
      repoRoot: realRepo,
      env: { PATH: '/usr/bin', GIT_DIR: '/bad', Git_Work_Tree: '/bad2', GIT_EXEC_PATH: '/custom/git-core' },
      execFn: (_bin, _args, opts) => {
        capturedEnv = opts.env;
        return `${realRepo}/.git\n`;
      },
      warnFn: () => assert.fail('unexpected warning'),
    });
    assert.equal(fakeRoot, realRepo);
    assert.equal(capturedEnv.GIT_DIR, undefined);
    assert.equal(capturedEnv.Git_Work_Tree, undefined);
    assert.equal(capturedEnv.GIT_EXEC_PATH, '/custom/git-core');
    assert.equal(capturedEnv.GIT_OPTIONAL_LOCKS, '0');

    // Warns with stderr detail on git failure and empty stdout
    const errWarnings = [];
    const fallback = getMainRepoRoot({
      repoRoot: tmp,
      execFn: () => {
        const e = new Error('git failed');
        e.stderr = 'fatal: not a git repository';
        throw e;
      },
      warnFn: (m) => errWarnings.push(m),
    });
    assert.equal(fallback, tmp);
    assert.equal(errWarnings.length, 1);
    assert.match(errWarnings[0], /not a git repository/);

    const emptyWarnings = [];
    assert.equal(
      getMainRepoRoot({
        repoRoot: tmp,
        execFn: () => '  \n',
        warnFn: (m) => emptyWarnings.push(m),
      }),
      tmp,
    );
    assert.equal(emptyWarnings.length, 1);
    assert.match(emptyWarnings[0], /empty --git-common-dir/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('A-06: withFileLock fails closed on timeout, non-ENOENT, preserves replaced lock, and reclaims stale lock', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-lock-'));
  try {
    const lockPath = path.join(tmp, 'warm-sandboxes.json.lock');

    // Happy path & cleanup
    const val = withFileLock(lockPath, () => {
      assert.equal(fs.existsSync(lockPath), true);
      return 123;
    });
    assert.equal(val, 123);
    assert.equal(fs.existsSync(lockPath), false);

    // Callback error is preserved without masking and lock is cleaned up
    assert.throws(
      () =>
        withFileLock(lockPath, () => {
          throw new Error('PRIMARY_CALLBACK_ERR');
        }),
      /PRIMARY_CALLBACK_ERR/,
    );
    assert.equal(fs.existsSync(lockPath), false);

    // Live lock causes fail-closed timeout without running fn
    fs.writeFileSync(lockPath, JSON.stringify({ token: 'other', pid: 999999, createdAt: Date.now() }));
    let ran = false;
    assert.throws(
      () =>
        withFileLock(
          lockPath,
          () => {
            ran = true;
          },
          { timeoutMs: 80, staleMs: 60_000, pollMs: 10 },
        ),
      /Timed out after 80ms/,
    );
    assert.equal(ran, false);
    assert.equal(fs.existsSync(lockPath), true);

    // Stale lock is reclaimed via .reclaim serialization and .reclaim is cleaned up
    const past = new Date(Date.now() - 10_000);
    fs.utimesSync(lockPath, past, past);
    const reclaimed = withFileLock(lockPath, () => 'acquired', {
      timeoutMs: 500,
      staleMs: 1000,
      pollMs: 10,
    });
    assert.equal(reclaimed, 'acquired');
    assert.equal(fs.existsSync(lockPath), false);
    assert.equal(fs.existsSync(`${lockPath}.reclaim`), false);

    // Invalid lock options and non-finite clock timestamps fail immediately (F19b)
    assert.throws(() => withFileLock(lockPath, () => {}, { timeoutMs: -1 }), /Invalid lock timeoutMs/);
    assert.throws(() => withFileLock(lockPath, () => {}, { staleMs: 0 }), /Invalid lock staleMs/);
    assert.throws(() => withFileLock(lockPath, () => {}, { pollMs: 0 }), /Invalid lock pollMs/);
    assert.throws(
      () => withFileLock(lockPath, () => {}, { nowFn: () => Number.NaN }),
      /non-finite timestamp/,
    );
    assert.equal(fs.existsSync(lockPath), false);

    // If nowFn throws mid-tryCreateOwnedLock after lock replaced, replacement inode is NOT unlinked (F8)
    let callCount = 0;
    assert.throws(
      () =>
        withFileLock(lockPath, () => {}, {
          nowFn: () => {
            callCount++;
            if (callCount === 2) {
              // Simulate stall + external replacement of the empty lock before payload write
              fs.unlinkSync(lockPath);
              fs.writeFileSync(lockPath, JSON.stringify({ token: 'survivor', pid: 9, createdAt: 1 }));
              throw new Error('INJECTED_CLOCK_FAIL');
            }
            return Date.now();
          },
        }),
      /INJECTED_CLOCK_FAIL/,
    );
    assert.match(fs.readFileSync(lockPath, 'utf8'), /survivor/);
    fs.unlinkSync(lockPath);

    // Held fresh .reclaim sidecar blocks unsafe concurrent reclamation and times out fail-closed
    fs.writeFileSync(lockPath, 'stale-plain');
    fs.utimesSync(lockPath, past, past);
    fs.writeFileSync(`${lockPath}.reclaim`, JSON.stringify({ token: 'busy', pid: 1, createdAt: Date.now() }));
    assert.throws(
      () => withFileLock(lockPath, () => assert.fail('must not run'), { timeoutMs: 60, staleMs: 1000, pollMs: 10 }),
      /Timed out/,
    );

    // Orphaned STALE .reclaim sidecar expires and recovers instead of deadlocking forever (F1)
    fs.utimesSync(`${lockPath}.reclaim`, past, past);
    const recovered = withFileLock(lockPath, () => 'recovered-after-orphan', {
      timeoutMs: 500,
      staleMs: 1000,
      pollMs: 10,
    });
    assert.equal(recovered, 'recovered-after-orphan');
    assert.equal(fs.existsSync(lockPath), false);
    assert.equal(fs.existsSync(`${lockPath}.reclaim`), false);

    // Stale lock reclaimed even when timeoutMs === 0 (single immediate post-reclaim retry, F7)
    fs.writeFileSync(lockPath, 'stale-zero');
    fs.utimesSync(lockPath, past, past);
    assert.equal(
      withFileLock(lockPath, () => 'ok-zero', { timeoutMs: 0, staleMs: 1000, pollMs: 10 }),
      'ok-zero',
    );

    // Symlink .reclaim fails closed immediately
    fs.writeFileSync(lockPath, 'stale-plain');
    fs.utimesSync(lockPath, past, past);
    if (trySymlink(path.join(tmp, 'nope'), `${lockPath}.reclaim`, 'file')) {
      assert.throws(
        () => withFileLock(lockPath, () => assert.fail('must not run'), { timeoutMs: 2000, staleMs: 1000, pollMs: 10 }),
        /non-regular reclaim lock/,
      );
      fs.unlinkSync(`${lockPath}.reclaim`);
    }
    fs.unlinkSync(lockPath);

    // Owner verification: externally replaced lock (different inode) is NOT unlinked on release
    withFileLock(lockPath, () => {
      fs.unlinkSync(lockPath);
      fs.writeFileSync(lockPath, JSON.stringify({ token: 'new-owner', pid: 2, createdAt: Date.now() }));
    });
    assert.match(fs.readFileSync(lockPath, 'utf8'), /new-owner/);
    fs.unlinkSync(lockPath);

    // Owner verification: same inode overwritten with foreign token is NOT unlinked on release
    withFileLock(lockPath, () => {
      fs.writeFileSync(lockPath, JSON.stringify({ token: 'stolen-token', pid: 3, createdAt: Date.now() }));
    });
    assert.match(fs.readFileSync(lockPath, 'utf8'), /stolen-token/);
    fs.unlinkSync(lockPath);

    // Non-ENOENT / non-regular lock paths fail immediately (well under 2000ms timeout)
    const target = path.join(tmp, 'outside.txt');
    fs.writeFileSync(target, 'keep');
    for (const setup of [
      () => trySymlink(target, lockPath, 'file'),
      () => trySymlink(path.join(tmp, 'dangling'), lockPath, 'file'),
      () => {
        fs.mkdirSync(lockPath);
        return true;
      },
    ]) {
      if (!setup()) continue;
      const start = Date.now();
      assert.throws(
        () => withFileLock(lockPath, () => assert.fail('must not run'), { timeoutMs: 2000, pollMs: 25 }),
        /Refusing non-regular lock/,
      );
      assert.ok(Date.now() - start < 500, 'non-regular lock path must fail immediately');
      fs.rmSync(lockPath, { recursive: true, force: true });
    }

    // CHX-160: Release failure on normal return must propagate release error (no-unsafe-finally refactor)
    {
      const origUnlink = fs.unlinkSync;
      fs.unlinkSync = (p) => {
        if (String(p) === lockPath) {
          const e = new Error('INJECTED_RELEASE_FAIL');
          e.code = 'EACCES';
          throw e;
        }
        return origUnlink(p);
      };
      try {
        assert.throws(
          () => withFileLock(lockPath, () => 'normal-ok'),
          /INJECTED_RELEASE_FAIL/,
        );
      } finally {
        fs.unlinkSync = origUnlink;
        fs.rmSync(lockPath, { force: true });
      }
    }

    // CHX-160: tryReclaimStaleLock early-return branch (stale lock vanishes before unlink) + .reclaim release failure must throw
    {
      fs.writeFileSync(lockPath, JSON.stringify({ token: 'old-tok', pid: 99, createdAt: 1 }));
      fs.utimesSync(lockPath, past, past);
      const origUnlink = fs.unlinkSync;
      const origLstat = fs.lstatSync;
      let sawReclaim = false;
      fs.lstatSync = (p, opts) => {
        if (String(p) === lockPath && fs.existsSync(`${lockPath}.reclaim`) && !sawReclaim) {
          sawReclaim = true;
          // Simulate stale lock vanishing during inspectAndUnlink() -> early return true branch
          origUnlink(lockPath);
        }
        return origLstat(p, opts);
      };
      fs.unlinkSync = (p) => {
        if (String(p) === `${lockPath}.reclaim`) {
          const e = new Error('INJECTED_RECLAIM_RELEASE_FAIL');
          e.code = 'EACCES';
          throw e;
        }
        return origUnlink(p);
      };
      try {
        assert.throws(
          () => withFileLock(lockPath, () => 'never', { timeoutMs: 200, staleMs: 1000, pollMs: 10 }),
          /INJECTED_RECLAIM_RELEASE_FAIL/,
        );
      } finally {
        fs.lstatSync = origLstat;
        fs.unlinkSync = origUnlink;
        fs.rmSync(lockPath, { force: true });
        fs.rmSync(`${lockPath}.reclaim`, { force: true });
      }
    }

    // CHX-160: Dual error (callback error + release error) preserves primary error and logs warning
    {
      const origUnlink = fs.unlinkSync;
      const origStderrWrite = process.stderr.write;
      const stderrLogs = [];
      fs.unlinkSync = (p) => {
        if (String(p) === lockPath) {
          const e = new Error('SECONDARY_RELEASE_ERR');
          e.code = 'EIO';
          throw e;
        }
        return origUnlink(p);
      };
      process.stderr.write = (chunk, ...rest) => {
        stderrLogs.push(String(chunk));
        if (typeof rest.at(-1) === 'function') rest.at(-1)();
        return true;
      };
      try {
        assert.throws(
          () =>
            withFileLock(lockPath, () => {
              throw new Error('PRIMARY_WORK_ERR');
            }),
          /PRIMARY_WORK_ERR/,
        );
        assert.ok(
          stderrLogs.some((m) => m.includes('Warning: failed releasing lock') && m.includes('SECONDARY_RELEASE_ERR')),
          `expected release warning log, got: ${JSON.stringify(stderrLogs)}`,
        );
      } finally {
        fs.unlinkSync = origUnlink;
        process.stderr.write = origStderrWrite;
        fs.rmSync(lockPath, { force: true });
      }
    }
    assert.equal(fs.readFileSync(target, 'utf8'), 'keep');

    // Symlink parent directory fails closed (before mkdirSync)
    const realDir = path.join(tmp, 'real-dir');
    fs.mkdirSync(realDir);
    const linkDir = path.join(tmp, 'link-dir');
    if (trySymlink(realDir, linkDir, 'dir')) {
      assert.throws(
        () => withFileLock(path.join(linkDir, 'x.lock'), () => assert.fail('must not run')),
        /symlink/i,
      );
    }

    // Real EACCES on 0o000 stale lock fails immediately instead of spinning
    if (typeof process.getuid === 'function' && process.getuid() !== 0) {
      fs.writeFileSync(lockPath, 'stale');
      fs.utimesSync(lockPath, past, past);
      fs.chmodSync(lockPath, 0o000);
      const start = Date.now();
      try {
        assert.throws(
          () => withFileLock(lockPath, () => assert.fail('must not run'), { timeoutMs: 2000, staleMs: 1000 }),
          (err) => err?.code === 'EACCES' || /permission denied/i.test(String(err)),
        );
        assert.ok(Date.now() - start < 500, 'EACCES must propagate immediately');
      } finally {
        fs.chmodSync(lockPath, 0o600);
        fs.unlinkSync(lockPath);
      }
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

async function runConcurrentWarmWriters(statePath, useLockf, count = 6) {
  const script = `
    import { mutateWarmState } from ${JSON.stringify(new URL('./e2b-build.mjs', import.meta.url).href)};
    const idx = process.argv[1];
    mutateWarmState(
      { op: 'set', key: 'skill-' + idx + ':m', entry: { sandboxId: 'sb-' + idx, tier: 'm', pausedAt: '2026-12-06T00:00:00Z' } },
      { statePath: process.argv[2], useLockf: process.argv[3] === 'true', timeoutMs: 5000 },
    );
  `;
  const procs = Array.from({ length: count }, (_, i) =>
    new Promise((resolve, reject) => {
      const child = spawn(
        process.execPath,
        ['--input-type=module', '-e', script, String(i), statePath, String(useLockf)],
        { stdio: ['ignore', 'ignore', 'pipe'] },
      );
      let stderr = '';
      child.stderr.on('data', (d) => {
        stderr += d.toString();
      });
      child.on('error', reject);
      child.on('exit', (code) => {
        if (code === 0) resolve();
        else reject(new Error(`worker ${i} exited ${code}: ${stderr}`));
      });
    }),
  );
  await Promise.all(procs);
  const finalState = JSON.parse(fs.readFileSync(statePath, 'utf8'));
  assert.equal(Object.keys(finalState).length, count, `expected ${count} keys, got ${JSON.stringify(finalState)}`);
  for (let i = 0; i < count; i++) {
    assert.equal(finalState[`skill-${i}:m`].sandboxId, `sb-${i}`);
  }
}

test('A-06: mutateWarmState handles ops, rejects symlinks/forbidden keys, and preserves concurrent writes', async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-warm-'));
  try {
    const statePath = path.join(tmp, 'cache-fallback', 'warm-sandboxes.json');

    // Validation guards (incl. bounded entry fields F10, basename & timeout cap F11)
    for (const badOp of [
      null,
      [],
      { op: 'unknown' },
      { op: 'set', key: '__proto__', entry: { sandboxId: 's', tier: 'm', pausedAt: 't' } },
      { op: 'set', key: 'constructor', entry: { sandboxId: 's', tier: 'm', pausedAt: 't' } },
      { op: 'set', key: 'a:m', entry: { sandboxId: '', tier: 'm', pausedAt: 't' } },
      { op: 'set', key: 'a:m', entry: { sandboxId: 'x'.repeat(300), tier: 'm', pausedAt: 't' } },
      { op: 'set', key: 'a:m', entry: { sandboxId: 's', tier: 't'.repeat(80), pausedAt: 't' } },
      { op: 'delete-if-match', key: 'prototype', sandboxId: 's' },
      { op: 'delete-if-match', key: 'a:m', sandboxId: 'x'.repeat(300) },
    ]) {
      assert.throws(() => mutateWarmState(badOp, { statePath, useLockf: false }));
    }
    assert.throws(
      () => mutateWarmState({ op: 'clear' }, { statePath: path.join(tmp, 'wrong.json'), useLockf: false }),
      /warm-sandboxes\.json/,
    );
    assert.throws(
      () => mutateWarmState({ op: 'clear' }, { statePath, timeoutMs: 1e30, useLockf: false }),
      /Invalid lock timeoutMs/,
    );

    // set / delete-if-match / clear lifecycle
    mutateWarmState(
      { op: 'set', key: 'inst:m', entry: { sandboxId: 'sb-1', tier: 'm', pausedAt: '2026-12-06T00:00:00Z' } },
      { statePath, useLockf: false },
    );
    mutateWarmState(
      { op: 'delete-if-match', key: 'inst:m', sandboxId: 'sb-other' },
      { statePath, useLockf: false },
    );
    assert.equal(JSON.parse(fs.readFileSync(statePath, 'utf8'))['inst:m'].sandboxId, 'sb-1');
    mutateWarmState(
      { op: 'delete-if-match', key: 'inst:m', sandboxId: 'sb-1' },
      { statePath, useLockf: false },
    );
    assert.deepEqual(JSON.parse(fs.readFileSync(statePath, 'utf8')), {});

    // 6 concurrent writers via withFileLock fallback lose 0 updates
    await runConcurrentWarmWriters(statePath, false, 6);
    mutateWarmState({ op: 'clear' }, { statePath, useLockf: false });
    assert.deepEqual(JSON.parse(fs.readFileSync(statePath, 'utf8')), {});

    // Oversized (>1 MiB) warm-sandboxes.json fails on set, yet `clear` recovers cleanly (F10)
    fs.writeFileSync(statePath, ' '.repeat(1024 * 1024 + 8));
    assert.throws(
      () =>
        mutateWarmState(
          { op: 'set', key: 'k:m', entry: { sandboxId: 's', tier: 'm', pausedAt: 't' } },
          { statePath, useLockf: false },
        ),
      /exceeds 1048576 byte limit/,
    );
    mutateWarmState({ op: 'clear' }, { statePath, useLockf: false });
    assert.deepEqual(JSON.parse(fs.readFileSync(statePath, 'utf8')), {});

    // Symlink state file & lock file rejected
    const outside = path.join(tmp, 'outside.json');
    fs.writeFileSync(outside, '{"keep":true}');
    const symState = path.join(tmp, 'sym-dir', 'warm-sandboxes.json');
    fs.mkdirSync(path.dirname(symState), { recursive: true });
    if (trySymlink(outside, symState, 'file')) {
      assert.throws(() => mutateWarmState({ op: 'clear' }, { statePath: symState, useLockf: false }), /symbolic link/);
      assert.equal(fs.readFileSync(outside, 'utf8'), '{"keep":true}');
      fs.unlinkSync(symState);
    }
    if (trySymlink(outside, `${symState}.lock`, 'file')) {
      assert.throws(() => mutateWarmState({ op: 'clear' }, { statePath: symState, useLockf: false }), /symbolic link/);
      fs.unlinkSync(`${symState}.lock`);
    }

    // Internal CLI guards run on all platforms (F13, F18)
    const relRes = spawnSync(process.execPath, [BUILDER, '_warm-state-mutate', 'warm-sandboxes.json'], {
      input: '{"op":"clear"}',
      encoding: 'utf8',
    });
    assert.notEqual(relRes.status, 0);
    assert.match(relRes.stderr, /absolute state file path/);

    const badArgc = spawnSync(process.execPath, [BUILDER, '_warm-state-mutate'], {
      input: '{"op":"clear"}',
      encoding: 'utf8',
    });
    assert.notEqual(badArgc.status, 0);
    assert.match(badArgc.stderr, /expects exactly 1 path/);

    const wrongName = spawnSync(
      process.execPath,
      [BUILDER, '_warm-state-mutate', path.join(tmp, 'other.json')],
      { input: '{"op":"clear"}', encoding: 'utf8' },
    );
    assert.notEqual(wrongName.status, 0);
    assert.match(wrongName.stderr, /non-warm-sandboxes\.json/);

    const missingParent = spawnSync(
      process.execPath,
      [BUILDER, '_warm-state-mutate', path.join(tmp, 'no-such-dir', 'warm-sandboxes.json')],
      { input: '{"op":"clear"}', encoding: 'utf8' },
    );
    assert.notEqual(missingParent.status, 0);
    assert.match(missingParent.stderr, /parent directory does not exist/);
    assert.equal(fs.existsSync(path.join(tmp, 'no-such-dir')), false);

    const noLockDir = path.join(tmp, 'no-lock-dir');
    fs.mkdirSync(noLockDir);
    const missingLock = spawnSync(
      process.execPath,
      [BUILDER, '_warm-state-mutate', path.join(noLockDir, 'warm-sandboxes.json')],
      { input: '{"op":"clear"}', encoding: 'utf8' },
    );
    assert.notEqual(missingLock.status, 0);
    assert.match(missingLock.stderr, /pre-created lock file/);

    fs.writeFileSync(path.join(noLockDir, 'warm-sandboxes.json.lock'), '');
    const badJson = spawnSync(
      process.execPath,
      [BUILDER, '_warm-state-mutate', path.join(noLockDir, 'warm-sandboxes.json')],
      { input: '{invalid', encoding: 'utf8' },
    );
    assert.notEqual(badJson.status, 0);
    assert.match(badJson.stderr, /Invalid warm-state operation JSON/);

    const oversized = spawnSync(
      process.execPath,
      [BUILDER, '_warm-state-mutate', path.join(noLockDir, 'warm-sandboxes.json')],
      { input: 'x'.repeat(70 * 1024), encoding: 'utf8' },
    );
    assert.notEqual(oversized.status, 0);
    assert.match(oversized.stderr, /exceeds 65536 byte limit/);

    const outsideRoot = spawnSync(
      process.execPath,
      [BUILDER, '_warm-state-mutate', '/etc/warm-sandboxes.json'],
      { input: '{"op":"clear"}', encoding: 'utf8' },
    );
    assert.notEqual(outsideRoot.status, 0);
    assert.match(outsideRoot.stderr, /outside \.e2b-cache or tmpdir/);

    const badInstall = spawnSync(
      process.execPath,
      [BUILDER, '_install-binary', '/etc/passwd', path.join(REPO_ROOT, 'agy-instincts', 'bin', 'passwd')],
      { encoding: 'utf8' },
    );
    assert.notEqual(badInstall.status, 0);
    assert.match(badInstall.stderr, /Path traversal refused|refuses/i);

    // _install-binary destination validation rejects repo-root/bin, .git/bin, nonexistent skill, and mismatch (R2-1)
    const fakeBuilt = path.join(getMainRepoRoot(), '.cargo-target', 'release', 'fake-tool');
    for (const badDst of [
      path.join(REPO_ROOT, 'bin', 'fake-tool'),
      path.join(REPO_ROOT, '.git', 'bin', 'fake-tool'),
      path.join(REPO_ROOT, 'no-such-skill-dir', 'bin', 'fake-tool'),
      path.join(REPO_ROOT, 'agy-instincts', 'bin', 'different-name'),
      path.join(REPO_ROOT, 'agy-instincts', 'not-bin', 'fake-tool'),
    ]) {
      const res = spawnSync(process.execPath, [BUILDER, '_install-binary', fakeBuilt, badDst], {
        encoding: 'utf8',
      });
      assert.notEqual(res.status, 0, `expected failure for dst=${badDst}`);
      assert.match(res.stderr, /invalid destination|refus(?:es|ing)|missing Cargo\.toml/i);
    }

    // macOS /usr/bin/lockf /dev/fd/3 path: 0600 mode, concurrency, EX_TEMPFAIL (75), stderr forwarding (F3a, F12)
    if (process.platform === 'darwin' && fs.existsSync('/usr/bin/lockf')) {
      const lockfState = path.join(tmp, 'cache-lockf', 'warm-sandboxes.json');
      await runConcurrentWarmWriters(lockfState, true, 6);

      const lockPath = `${lockfState}.lock`;
      const lockMode = Number(fs.lstatSync(lockPath, { bigint: true }).mode & 0o777n);
      assert.equal(lockMode, 0o600, 'pre-opened lock file must be created with mode 0600');

      // Dangling symlink at .lock rejected without creating target file (F12)
      const dangDir = path.join(tmp, 'cache-dang');
      fs.mkdirSync(dangDir);
      const dangTarget = path.join(tmp, 'must-not-be-created');
      fs.symlinkSync(dangTarget, path.join(dangDir, 'warm-sandboxes.json.lock'));
      assert.throws(
        () => mutateWarmState({ op: 'clear' }, { statePath: path.join(dangDir, 'warm-sandboxes.json'), useLockf: true }),
        /symbolic link/,
      );
      assert.equal(fs.existsSync(dangTarget), false);

      // Corrupt warm-sandboxes.json warning on exit 0 is forwarded to parent stderr (F3a)
      fs.writeFileSync(lockfState, '{broken-json');
      const fwdScript = `
        import { mutateWarmState } from ${JSON.stringify(new URL('./e2b-build.mjs', import.meta.url).href)};
        mutateWarmState(
          { op: 'set', key: 'k:m', entry: { sandboxId: 'sb-9', tier: 'm', pausedAt: '2026-12-06T00:00:00Z' } },
          { statePath: process.argv[1], useLockf: true },
        );
      `;
      const fwdRes = spawnSync(process.execPath, ['--input-type=module', '-e', fwdScript, lockfState], {
        encoding: 'utf8',
      });
      assert.equal(fwdRes.status, 0, fwdRes.stderr);
      assert.match(fwdRes.stderr, /Warning: failed to parse/);

      const before = fs.readFileSync(lockfState, 'utf8');
      const readyFile = path.join(tmp, 'lock-ready');
      const holder = spawn(
        '/usr/bin/lockf',
        ['-k', lockPath, '/bin/sh', '-c', 'touch "$1" && exec sleep 5', '_', readyFile],
        { detached: true, stdio: 'ignore' },
      );
      const holderExit = once(holder, 'exit');
      try {
        const waitDeadline = Date.now() + 2000;
        while (!fs.existsSync(readyFile) && Date.now() < waitDeadline) {
          await new Promise((r) => setTimeout(r, 20));
        }
        assert.equal(fs.existsSync(readyFile), true, 'lockf holder did not acquire lock in time');
        assert.throws(
          () => mutateWarmState({ op: 'clear' }, { statePath: lockfState, timeoutMs: 0, useLockf: true }),
          /Timed out waiting for warm-state lock/,
        );
        assert.equal(fs.readFileSync(lockfState, 'utf8'), before);
      } finally {
        try {
          process.kill(-holder.pid, 'SIGKILL');
        } catch {
          // already exited
        }
        await holderExit;
      }
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('B-02: installBinarySafely reuses installBinaryAtomic (new inode, dangling symlink, dir refusal, /usr/bin/codesign)', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-install-'));
  try {
    const src1 = path.join(tmp, 'bin-v1');
    const src2 = path.join(tmp, 'bin-v2');
    fs.writeFileSync(src1, '#!/bin/sh\necho v1\n');
    fs.writeFileSync(src2, '#!/bin/sh\necho v2\n');
    const dst = path.join(tmp, 'out', 'my-tool');

    // Missing or directory source rejected
    assert.throws(() => installBinarySafely(path.join(tmp, 'missing'), dst, { skipCodesign: true }), /not found/);
    assert.throws(() => installBinarySafely(tmp, dst, { skipCodesign: true }), /regular file/);

    // Install v1 then v2 replaces inode & sets executable bit on POSIX
    installBinarySafely(src1, dst, { skipCodesign: true });
    const st1 = fs.lstatSync(dst, { bigint: true });
    if (process.platform !== 'win32') {
      assert.equal(Number(st1.mode & 0o777n), 0o755);
    }

    installBinarySafely(src2, dst, { skipCodesign: true });
    const st2 = fs.lstatSync(dst, { bigint: true });
    assert.notEqual(st1.ino, st2.ino, 'must unlink old inode before placing replacement');
    assert.match(fs.readFileSync(dst, 'utf8'), /v2/);

    // Rejects symlinked srcPath and symlinked dst parent directory (F2)
    const symSrc = path.join(tmp, 'sym-src');
    if (trySymlink(src1, symSrc, 'file')) {
      assert.throws(() => installBinarySafely(symSrc, dst, { skipCodesign: true }), /non-symlink regular file/);
    }
    const realOut = path.join(tmp, 'real-out-target');
    fs.mkdirSync(realOut);
    const symDstDir = path.join(tmp, 'sym-dst-dir');
    if (trySymlink(realOut, symDstDir, 'dir')) {
      assert.throws(
        () => installBinarySafely(src1, path.join(symDstDir, 'tool'), { skipCodesign: true }),
        /symlink/i,
      );
      assert.deepEqual(fs.readdirSync(realOut), []);
    }

    // Replaces dangling symlink & live symlink without overwriting symlink target
    fs.unlinkSync(dst);
    if (trySymlink(path.join(tmp, 'does-not-exist'), dst, 'file')) {
      installBinarySafely(src1, dst, { skipCodesign: true });
      assert.equal(fs.lstatSync(dst).isSymbolicLink(), false);
      assert.match(fs.readFileSync(dst, 'utf8'), /v1/);
    }

    const externalTarget = path.join(tmp, 'external.bin');
    fs.writeFileSync(externalTarget, 'UNTOUCHED');
    if (fs.existsSync(dst)) fs.unlinkSync(dst);
    if (trySymlink(externalTarget, dst, 'file')) {
      installBinarySafely(src2, dst, { skipCodesign: true });
      assert.equal(fs.lstatSync(dst).isSymbolicLink(), false);
      assert.equal(fs.readFileSync(externalTarget, 'utf8'), 'UNTOUCHED');
    }

    // Refuses real directory without removing its contents
    const dirDst = path.join(tmp, 'real-dir-dst');
    fs.mkdirSync(dirDst);
    fs.writeFileSync(path.join(dirDst, 'keep.txt'), 'safe');
    assert.throws(() => installBinarySafely(src1, dirDst, { skipCodesign: true }), /directory/i);
    assert.equal(fs.readFileSync(path.join(dirDst, 'keep.txt'), 'utf8'), 'safe');

    // Rosetta 2 detection promotes darwin-x64 -> darwin-arm64 so codesign still runs (F17)
    assert.equal(
      resolveEffectivePlatformKey({
        hostPlatformKey: 'darwin-x64',
        platform: 'darwin',
        spawnFn: () => ({ status: 0, stdout: '1\n', stderr: '' }),
      }),
      'darwin-arm64',
    );
    assert.equal(
      resolveEffectivePlatformKey({
        hostPlatformKey: 'darwin-x64',
        platform: 'darwin',
        spawnFn: () => ({ status: 0, stdout: '0\n', stderr: '' }),
      }),
      'darwin-x64',
    );

    // darwin-arm64 invokes absolute /usr/bin/codesign and cleans up staging file on failure
    if (process.platform === 'darwin') {
      const calls = [];
      installBinarySafely(src1, dst, {
        platformKey: 'darwin-arm64',
        spawnFn: (bin, args) => {
          calls.push({ bin, args });
          return { status: 0, stdout: '', stderr: '' };
        },
      });
      assert.equal(calls.length, 1);
      assert.equal(calls[0].bin, '/usr/bin/codesign');
      assert.deepEqual(calls[0].args.slice(0, 3), ['--force', '--sign', '-']);

      const beforeEntries = fs.readdirSync(path.dirname(dst));
      assert.throws(
        () =>
          installBinarySafely(src2, dst, {
            platformKey: 'darwin-arm64',
            spawnFn: () => ({ status: 1, stdout: '', stderr: 'sign failure' }),
          }),
        /codesign failed/,
      );
      assert.deepEqual(fs.readdirSync(path.dirname(dst)), beforeEntries, 'staging file must be cleaned up');
      assert.match(fs.readFileSync(dst, 'utf8'), /v1/, 'existing dst must survive failed codesign');
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
