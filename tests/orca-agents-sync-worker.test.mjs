import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import {
  DEFAULT_GLOBAL_TARGETS,
  isCleanAbsolutePath,
  hasSymlinkAncestorOrLeaf,
  normalizeSettings,
  resolvePaths,
  collectWatchPlan,
  watchParentDirs,
  runProbe,
} from '../orca-plugins/agents-sync/plugin/src/probe-runner.mjs';
import { createController } from '../orca-plugins/agents-sync/plugin/src/worker.mjs';

const tick = () => new Promise((r) => setImmediate(r));

function makeTmpDir(tag) {
  const raw = fs.mkdtempSync(path.join(os.tmpdir(), `agents-sync-worker-${tag}-`));
  return fs.realpathSync(raw);
}

test('path hygiene, $HOME/root/symlink watch bans, arm preserves timer, name==null wakeup, and missing dir check', async () => {
  const root = makeTmpDir('watch');
  try {
    const home = path.join(root, 'home');
    const agentsDir = path.join(home, '.agents');
    const symDir = path.join(home, '.codex');
    const realOutside = path.join(root, 'outside');
    fs.mkdirSync(agentsDir, { recursive: true });
    fs.mkdirSync(realOutside, { recursive: true });
    fs.symlinkSync(realOutside, symDir);

    assert.equal(DEFAULT_GLOBAL_TARGETS.length, 5);
    assert.equal(isCleanAbsolutePath('/a/b/c'), true);
    assert.equal(isCleanAbsolutePath('/a/../b'), false);
    assert.equal(isCleanAbsolutePath('/a/./b'), false);
    assert.equal(isCleanAbsolutePath('relative/path'), false);
    assert.equal(isCleanAbsolutePath('/a/b\n'), false);
    assert.equal(hasSymlinkAncestorOrLeaf(path.join(symDir, 'AGENTS.md')), true);
    assert.equal(hasSymlinkAncestorOrLeaf(path.join(agentsDir, 'AGENTS.md')), false);

    const watchedDirs = [];
    const callbacks = new Map();
    let fired = 0;

    const claudeDir = path.join(home, '.claude');
    const watcher = watchParentDirs(
      () => ({
        mode: 'default',
        targetFiles: [
          path.join(home, 'AGENTS.md'), // parent is $HOME -> MUST NOT watch!
          '/AGENTS.md', // parent is / -> MUST NOT watch!
          path.join(symDir, 'AGENTS.md'), // symlink parent -> MUST NOT watch!
          path.join(agentsDir, 'AGENTS.md'), // legit existing dir
          path.join(claudeDir, 'CLAUDE.md'), // missing dir -> picked up by missingCheckMs
        ],
        configRecoveryFile: null,
      }),
      () => {
        fired += 1;
      },
      {
        watch: (dir, cb) => {
          watchedDirs.push(dir);
          callbacks.set(dir, cb);
          return { on() {}, close() {} };
        },
        delay: 40,
        missingCheckMs: 50,
        home,
      },
    );

    assert.deepEqual(watchedDirs, [agentsDir], 'must never watch $HOME, /, or symlinked dir');

    // Trigger event with name == null -> schedules debounce timer.
    callbacks.get(agentsDir)('change', null);
    // Calling arm() while debounce timer is pending MUST NOT clear pending timer!
    watcher.arm();
    await new Promise((r) => setTimeout(r, 70));
    assert.equal(fired, 1, 'name==null must wake and arm() must preserve pending debounce');

    // Create previously missing ~/.claude dir -> missingCheckMs detects it and triggers signal.
    fs.mkdirSync(claudeDir, { recursive: true });
    await new Promise((r) => setTimeout(r, 130));
    assert.ok(watchedDirs.includes(claudeDir), 'missing dir must be armed once created');
    assert.ok(fired >= 2, 'newly created dir must trigger debounced sync');

    watcher.dispose();
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test('collectWatchPlan switches to config_invalid recovery-only mode when adopted config.local.json is deleted', () => {
  const root = makeTmpDir('cfg');
  try {
    const home = path.join(root, 'home');
    const stateDir = path.join(root, 'state');
    const cfgDir = path.join(home, '.config/agents-sync');
    fs.mkdirSync(stateDir, { recursive: true });
    fs.mkdirSync(cfgDir, { recursive: true });

    const resolved = resolvePaths({}, home, { ORCA_USER_DATA_PATH: root }, 'darwin');
    const pathsObj = { ...resolved, stateDir };

    // Before adoption: missing config.local.json -> default mode.
    const planDefault = collectWatchPlan(pathsObj);
    assert.equal(planDefault.mode, 'default');
    assert.equal(planDefault.targetFiles.length, 5);

    // Mark adoptedLocalConfig: true in stateDir/config_mode.json -> missing config.local.json MUST enter config_invalid recovery-only mode!
    fs.writeFileSync(
      path.join(stateDir, 'config_mode.json'),
      JSON.stringify({ adoptedLocalConfig: true, configPath: pathsObj.configPath }),
    );
    const planInvalid = collectWatchPlan(pathsObj);
    assert.equal(planInvalid.mode, 'config_invalid');
    assert.deepEqual(planInvalid.targetFiles, []);
    assert.equal(planInvalid.configRecoveryFile, pathsObj.configPath);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test('runProbe kills entire process group including grandchildren and waits for ESRCH on abort', async () => {
  const root = makeTmpDir('pgroup');
  try {
    const gcPidFile = path.join(root, 'gc.pid');
    const fakeProbe = path.join(root, 'fake-probe.sh');
    fs.writeFileSync(
      fakeProbe,
      `#!/bin/sh\nsleep 30 &\necho $! > '${gcPidFile}'\nwait\n`,
      { mode: 0o755 },
    );

    const ac = new AbortController();
    const p = runProbe('sync-now', { hello: 1 }, ac.signal, {
      findBinary: () => fakeProbe,
      timeoutMs: 10_000,
      killGraceMs: 100,
    });

    // Wait until grandchild pid file appears.
    for (let i = 0; i < 40 && !fs.existsSync(gcPidFile); i += 1) {
      await new Promise((r) => setTimeout(r, 25));
    }
    assert.equal(fs.existsSync(gcPidFile), true, 'grandchild pid file must be written');
    const gcPid = Number(fs.readFileSync(gcPidFile, 'utf8').trim());
    assert.ok(gcPid > 0);

    ac.abort();
    const res = await p;
    assert.equal(res.ok, false);

    // Grandchild MUST already be dead (ESRCH) when runProbe resolves!
    assert.throws(() => process.kill(gcPid, 0), { code: 'ESRCH' });
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test('worker controller handles hasMorePending drain, disable/deactivate wait, manual command, retry cap, and retryable:false stop', async () => {
  const calls = [];
  const statusUpdates = [];
  const handlers = {};
  const settings = {
    enabled: true,
    debounceMs: 500,
    showStatusBarWhenHealthy: false,
    curatorRecipient: '',
    configPath: '',
  };
  let signalCb;
  let disposedWatch = 0;

  const reg = (id, fn) => {
    handlers[id] = fn;
    return {
      dispose() {
        delete handlers[id];
      },
    };
  };
  const orca = {
    settings: {
      get: async () => ({ ...settings }),
      onDidChange: (fn) => reg('settings', fn),
    },
    commands: { register: reg },
    host: {
      call: async (method, payload) => {
        if (method === 'statusBar.update') statusUpdates.push(payload);
        return {};
      },
    },
  };

  let responses = [
    { ok: true, hasMorePending: true, failedCount: 0, dispatchedCount: 1 },
    { ok: true, hasMorePending: false, failedCount: 0, dispatchedCount: 1 },
  ];

  let releaseInFlight;
  let holdNext = false;
  let abortedCount = 0;

  const ctrl = createController(orca, {
    retryDelays: [15, 15, 15],
    watch: (_getPlan, onSignal) => {
      signalCb = onSignal;
      return {
        arm() {},
        dispose() {
          disposedWatch += 1;
        },
      };
    },
    run: (cmd, input, signal) => {
      calls.push({ cmd, input });
      if (holdNext) {
        holdNext = false;
        return new Promise((resolve) => {
          signal.addEventListener('abort', () => {
            abortedCount += 1;
            setTimeout(() => resolve({ ok: false, retryable: false, errorCode: 'aborted' }), 20);
          });
          releaseInFlight = () => resolve({ ok: true, hasMorePending: false, failedCount: 0 });
        });
      }
      return Promise.resolve(
        responses.shift() ?? { ok: true, hasMorePending: false, failedCount: 0 },
      );
    },
  });

  await ctrl.start();
  await tick();
  await tick();
  // startup-sync returned hasMorePending: true -> automatically drained with sync-now!
  assert.deepEqual(
    calls.map((c) => c.cmd),
    ['startup-sync', 'sync-now'],
  );
  assert.equal(calls[0].input.maxDispatchesPerRun, 1);
  assert.equal(statusUpdates.at(-1).visible, false);

  // Retryable failure retries at most 3 times and lights warning status bar.
  responses = [
    { ok: false, retryable: true, failedCount: 1, errorCode: 'orca_rejected' },
    { ok: false, retryable: true, failedCount: 1, errorCode: 'orca_rejected' },
    { ok: false, retryable: true, failedCount: 1, errorCode: 'orca_rejected' },
    { ok: false, retryable: true, failedCount: 1, errorCode: 'orca_rejected' },
  ];
  const beforeRetry = calls.length;
  signalCb();
  await new Promise((r) => setTimeout(r, 140));
  assert.equal(calls.length - beforeRetry, 4, '1 initial + 3 retries max');
  assert.equal(statusUpdates.at(-1).visible, true);

  // retryable: false (e.g., UnknownOutcome) stops automatic retries immediately.
  responses = [
    { ok: false, retryable: false, failedCount: 1, errorCode: 'orca_send_outcome_unknown' },
  ];
  const beforeNonRetry = calls.length;
  signalCb();
  await new Promise((r) => setTimeout(r, 80));
  assert.equal(calls.length - beforeNonRetry, 1, 'retryable:false must NOT auto-retry');

  // Manual command invokes manual-sync and clears warning when healthy.
  responses = [{ ok: true, hasMorePending: false, failedCount: 0, dispatchedCount: 1 }];
  await handlers['agentsSync.syncNow']();
  await tick();
  assert.equal(calls.at(-1).cmd, 'manual-sync');
  assert.equal(statusUpdates.at(-1).visible, false);

  // Running job is aborted and awaited during deactivate().
  holdNext = true;
  signalCb();
  await tick();
  await ctrl.deactivate();
  assert.equal(abortedCount, 1);
  assert.equal(Object.keys(handlers).length, 0);
  assert.ok(disposedWatch >= 1);
  assert.equal(typeof releaseInFlight, 'function');
  assert.equal(normalizeSettings({ debounceMs: 999999 }).debounceMs, 30000);
  assert.equal(normalizeSettings({ debounceMs: 10 }).debounceMs, 500);
});
