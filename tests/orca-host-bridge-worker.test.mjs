import test from 'node:test';
import assert from 'node:assert/strict';
import { EventEmitter } from 'node:events';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { validateOrcaPlugins } from '../scripts/check-skills.mjs';
import {
  isCleanAbsolutePath,
  normalizeSettings,
  resolvePaths,
  resolveProbeBinary,
  startBridgeDaemon,
  runProbeCommand,
} from '../orca-plugins/mochan-bar/plugin/src/bridge-probe-runner.mjs';
import { createBridgeController as createController } from '../orca-plugins/mochan-bar/plugin/src/bridge-worker.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

const tick = () => new Promise((r) => setImmediate(r));

function makeTmpDir(tag) {
  return fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), `host-bridge-worker-${tag}-`)));
}

test('validateOrcaPlugins verifies mochan-bar hosts headless bridge without panel or status bar badge', () => {
  const report = validateOrcaPlugins(REPO_ROOT, {
    platform: 'linux',
    env: {},
    spawnSyncImpl: () => {
      throw new Error('must not invoke orca CLI on linux without ORCA_CLI_COMMAND');
    },
  });
  assert.equal(report.results.length, 2, `expected 2 plugins, got ${report.results.length}`);
  const ob = report.results.find((r) => r.rel.includes('mochan-bar'));
  assert.ok(ob, 'mochan-bar entry must be present');
  assert.equal(ob.ok, true, `unexpected errors: ${JSON.stringify(ob.errors)}`);

  const manifest = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, 'orca-plugins/mochan-bar/plugin/orca-plugin.json'), 'utf8'),
  );
  assert.equal(manifest.id, 'mochan-bar');
  assert.equal(manifest.contributes.statusBarItems.some((s) => s.id === 'bridge-status'), false);
  assert.equal(manifest.contributes.panels.some((p) => p.id === 'bridge'), false);
  assert.equal(manifest.contributes.commands.some((c) => c.id === 'hostBridge.togglePanel'), false);
  assert.equal(manifest.contributes.commands.some((c) => c.id === 'hostBridge.refreshStatus'), true);
  assert.equal(manifest.contributes.settings.find((s) => s.key === 'bridgeEnabled')?.default, false);
  assert.equal(manifest.contributes.settings.find((s) => s.key === 'bridgeAllowMutatingRpc')?.default, false);
  assert.equal(manifest.contributes?.hooks, undefined);
});

test(
  'macOS native Orca CLI validates mochan-bar and update-advisor',
  { skip: process.platform !== 'darwin' || !fs.existsSync('/Applications/Orca.app/Contents/Resources/bin/orca') },
  () => {
    const report = validateOrcaPlugins(REPO_ROOT, { platform: 'darwin', env: {} });
    assert.equal(report.available, true);
    assert.equal(report.results.length, 2);
    const ob = report.results.find((r) => r.rel.includes('mochan-bar'));
    assert.ok(ob, 'mochan-bar entry must be present');
    assert.equal(ob.ok, true, `unexpected errors: ${JSON.stringify(ob.errors)}`);
  },
);

test('normalizeSettings enforces least-privilege false/false defaults and fails closed on read errors', () => {
  assert.deepEqual(normalizeSettings(null), {
    enabled: false,
    allowMutatingRpc: false,
  });
  assert.deepEqual(normalizeSettings([]), {
    enabled: false,
    allowMutatingRpc: false,
  });
  assert.deepEqual(
    normalizeSettings({ enabled: true, allowMutatingRpc: true }, { readFailed: true }),
    { enabled: false, allowMutatingRpc: false },
  );
  assert.deepEqual(
    normalizeSettings({ enabled: 'true', allowMutatingRpc: 'yes' }),
    { enabled: false, allowMutatingRpc: false },
  );
  assert.deepEqual(
    normalizeSettings({ enabled: true, allowMutatingRpc: true }),
    { enabled: true, allowMutatingRpc: true },
  );
  assert.deepEqual(normalizeSettings({}), {
    enabled: false,
    allowMutatingRpc: false,
  });
  assert.equal(isCleanAbsolutePath('/tmp/safe'), true);
  assert.equal(isCleanAbsolutePath('/tmp/../escape'), false);
  const paths = resolvePaths('/Users/demo', { ORCA_USER_DATA_PATH: '/tmp/orca-data' }, 'darwin');
  assert.equal(paths.userDataDir, '/tmp/orca-data');
  assert.equal(paths.stateDir, '/tmp/orca-data/plugins-data/host-bridge/private');

  const resolvedBin = resolveProbeBinary({
    pluginDir: '/repo/orca-plugins/mochan-bar/plugin',
    home: '/Users/demo',
    platform: 'darwin',
    fsImpl: {
      accessSync(p) {
        if (p !== '/repo/orca-plugins/host-bridge/bin/host-bridge-probe') throw new Error('ENOENT');
      },
      statSync() {
        return { isFile: () => true };
      },
    },
  });
  assert.equal(resolvedBin, '/repo/orca-plugins/host-bridge/bin/host-bridge-probe');
});

test('startBridgeDaemon cancels before ready/partial JSON and SIGKILLs SIGTERM-resistant process under 1500ms', async () => {
  const root = makeTmpDir('stubborn');
  try {
    const stubbornBin = path.join(root, 'stubborn-probe.sh');
    fs.writeFileSync(
      stubbornBin,
      [
        '#!/bin/sh',
        'trap "" TERM',
        'printf \'{"partial":true\'',
        'sleep 30',
      ].join('\n'),
      { mode: 0o755 },
    );

    const handle = startBridgeDaemon(
      { userDataDir: root, stateDir: path.join(root, 'state'), allowMutatingRpc: false },
      { findBinary: () => stubbornBin, readyTimeoutMs: 5000 },
    );
    assert.ok(handle.pid > 0, 'daemon handle must expose spawned pid synchronously');
    await new Promise((r) => setTimeout(r, 80));

    const startedStop = Date.now();
    await handle.stop(1400);
    const elapsed = Date.now() - startedStop;
    assert.ok(elapsed < 1500, `stop() took ${elapsed}ms, must be < 1500ms`);

    const ready = await handle.readyPromise;
    assert.equal(ready.ok, false, 'readyPromise must settle as cancelled after stop()');
    assert.throws(() => process.kill(handle.pid, 0), { code: 'ESRCH' });
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test('headless worker registers handle synchronously before ready, isolates late ready, handles lock conflict, and aborts probes on deactivate', async () => {
  const statusUpdates = [];
  const handlers = {};
  let settings = { enabled: true, allowMutatingRpc: true };

  const reg = (map) => (id, fn) => {
    map[id] = fn;
    return { dispose() { delete map[id]; } };
  };
  const orca = {
    settings: {
      get: async () => ({ ...settings }),
      onDidChange: (fn) => reg(handlers)('settings', fn),
    },
    commands: { register: reg(handlers) },
    host: {
      call: async (method, payload) => {
        if (method === 'statusBar.update') statusUpdates.push(payload);
        return {};
      },
    },
  };

  const spawned = [];
  let abortedProbes = 0;
  let holdProbe = false;

  const ctrl = createController(orca, {
    home: '/Users/demo',
    env: { ORCA_USER_DATA_PATH: '/tmp/orca-demo' },
    platform: 'darwin',
    startDaemon: (input) => {
      let resolveReady;
      let stopped = false;
      const entry = {
        input,
        stopCalls: 0,
        resolveReady: (v) => resolveReady(v),
        handle: {
          pid: 1000 + spawned.length,
          readyPromise: new Promise((r) => { resolveReady = r; }),
          async stop() {
            entry.stopCalls += 1;
            stopped = true;
            resolveReady({ ok: false, errorCode: 'stopped' });
          },
          get stopped() { return stopped; },
        },
      };
      spawned.push(entry);
      return entry.handle;
    },
    runProbe: (cmd, _input, signal) => {
      if (holdProbe) {
        holdProbe = false;
        return new Promise((resolve) => {
          signal.addEventListener('abort', () => {
            abortedProbes += 1;
            resolve({ ok: false, errorCode: 'aborted' });
          }, { once: true });
        });
      }
      if (cmd === 'status') {
        return Promise.resolve({
          ok: true,
          protocolVersion: 1,
          daemon: { running: true, pid: 1000, bridgeId: 'b1', socketName: 'bridge-v1.sock', allowMutatingRpc: false },
        });
      }
      return Promise.resolve({ ok: true });
    },
  });

  // Start without resolving ready yet; simulate settings change racing before ready!
  const startPromise = ctrl.start();
  await tick();
  assert.equal(spawned.length, 1, 'daemon must be started synchronously');

  settings = { enabled: true, allowMutatingRpc: false };
  const changePromise = handlers.settings();
  await tick();
  assert.equal(spawned[0].stopCalls, 1, 'first daemon must be stopped even before ready');
  assert.equal(spawned.length, 2, 'second daemon must start with updated allowMutatingRpc=false');
  assert.equal(spawned[1].input.allowMutatingRpc, false);

  // Late ready on first daemon must be ignored; second daemon becomes ready.
  spawned[0].resolveReady({ ok: true, ready: true, bridgeId: 'stale-b0' });
  spawned[1].resolveReady({ ok: true, ready: true, bridgeId: 'live-b1', socketName: 'bridge-v1.sock' });
  await Promise.all([startPromise, changePromise]);

  // Headless: zero status bar updates and only hostBridge.refreshStatus command
  assert.equal(statusUpdates.length, 0);
  assert.equal(Object.hasOwn(handlers, 'hostBridge.togglePanel'), false);
  assert.equal(typeof handlers['hostBridge.refreshStatus'], 'function');

  // Lock conflict (daemon_already_running) transitions cleanly to error and stops handle
  settings = { enabled: true, allowMutatingRpc: false };
  const conflictPromise = handlers.settings();
  await tick();
  spawned[2].resolveReady({ ok: false, errorCode: 'daemon_already_running' });
  await conflictPromise;
  assert.equal(ctrl.getState().daemonState, 'error');
  assert.equal(ctrl.getState().lastError, 'daemon_already_running');
  assert.equal(spawned[2].stopCalls, 1);

  // Hold an in-flight status probe and call deactivate() -> must abort probe idempotently.
  holdProbe = true;
  const refreshPromise = handlers['hostBridge.refreshStatus']();
  await tick();
  await ctrl.deactivate();
  await ctrl.deactivate();
  await refreshPromise;
  assert.equal(abortedProbes, 1, 'deactivate must abort in-flight probes');
});

test('settings read error fails closed (stops daemon and disables mutating RPC)', async () => {
  const handlers = {};
  let failRead = false;
  let stopCount = 0;
  let startCount = 0;
  const orca = {
    settings: {
      get: async () => {
        if (failRead) throw new Error('boom');
        return { enabled: true, allowMutatingRpc: true };
      },
      onDidChange: (fn) => { handlers.settings = fn; return { dispose() {} }; },
    },
    commands: { register: () => ({ dispose() {} }) },
    host: { call: async () => ({}) },
  };
  const ctrl = createController(orca, {
    home: '/Users/demo',
    env: { ORCA_USER_DATA_PATH: '/tmp/orca-demo' },
    platform: 'darwin',
    startDaemon: () => {
      startCount += 1;
      return {
        pid: 4242,
        readyPromise: Promise.resolve({ ok: true, ready: true, bridgeId: 'b1' }),
        async stop() { stopCount += 1; },
      };
    },
    runProbe: async () => ({ ok: true, daemon: { running: true } }),
  });

  await ctrl.start();
  assert.equal(startCount, 1);
  assert.equal(ctrl.getState().daemonState, 'running');
  failRead = true;
  await handlers.settings();
  assert.equal(stopCount, 1, 'settings read failure must fail closed and stop daemon');
  const view = ctrl.getState();
  assert.equal(view.settings.enabled, false);
  assert.equal(view.settings.allowMutatingRpc, false);
  assert.equal(JSON.stringify(view).includes('authToken'), false);
  await ctrl.deactivate();
});

test('runProbeCommand fails cleanly when binary is missing or aborted', async () => {
  const missing = await runProbeCommand('status', {}, null, { findBinary: () => null });
  assert.equal(missing.ok, false);
  assert.equal(missing.errorCode, 'probe_missing');
  const ac = new AbortController();
  ac.abort();
  const aborted = await runProbeCommand('status', {}, ac.signal, { findBinary: () => '/bin/true' });
  assert.equal(aborted.ok, false);
  assert.equal(aborted.errorCode, 'aborted');
});

test('unexpected daemon exit invalidates status, blocks stale in-flight resurrection, and isolates generations', async () => {
  const handlers = {};
  const settings = { enabled: true, allowMutatingRpc: false };
  const orca = {
    settings: {
      get: async () => ({ ...settings }),
      onDidChange: (fn) => { handlers.settings = fn; return { dispose() {} }; },
    },
    commands: { register: (id, fn) => { handlers[id] = fn; return { dispose() {} }; } },
    host: { call: async () => ({}) },
  };

  const daemons = [];
  const pendingStatuses = [];
  let initialStatusDone = false;

  const ctrl = createController(orca, {
    home: '/Users/demo',
    env: { ORCA_USER_DATA_PATH: '/tmp/orca-demo' },
    platform: 'darwin',
    startDaemon: () => {
      let resolveClosed;
      const entry = {
        triggerClose: () => resolveClosed(),
        handle: {
          pid: 5000 + daemons.length,
          readyPromise: Promise.resolve({ ok: true, ready: true, bridgeId: `b-${daemons.length}` }),
          closedPromise: new Promise((r) => { resolveClosed = r; }),
          async stop() { resolveClosed(); },
        },
      };
      daemons.push(entry);
      return entry.handle;
    },
    runProbe: () => {
      if (!initialStatusDone) {
        initialStatusDone = true;
        return Promise.resolve({
          ok: true,
          daemon: { running: true, pid: 5000, bridgeId: 'b-0', socketName: 'bridge-v1.sock' },
          channelA: { available: true },
        });
      }
      return new Promise((resolve) => pendingStatuses.push(resolve));
    },
  });

  await ctrl.start();
  let view = ctrl.getState();
  assert.equal(view.daemonState, 'running');
  assert.equal(view.status.daemon.bridgeId, 'b-0');

  const staleRefresh = handlers['hostBridge.refreshStatus']();
  await tick();
  assert.equal(pendingStatuses.length, 1);

  daemons[0].triggerClose();
  await tick();
  await tick();

  view = ctrl.getState();
  assert.equal(view.daemonState, 'error');
  assert.equal(view.lastError, 'bridge_unavailable');
  assert.equal(view.status.daemon.running, false);

  pendingStatuses.shift()({
    ok: true,
    daemon: { running: true, pid: 5000, bridgeId: 'b-0', socketName: 'bridge-v1.sock' },
    channelA: { available: true, runtimeId: 'rt-keep' },
  });
  await staleRefresh;
  view = ctrl.getState();
  assert.equal(view.daemonState, 'error');
  assert.equal(view.lastError, 'bridge_unavailable');
  assert.equal(view.status.daemon.running, false);
  assert.equal(view.status.channelA.runtimeId, 'rt-keep');

  // Generation 2 isolates late close from generation 1
  initialStatusDone = false;
  await handlers.settings();
  daemons[0].triggerClose();
  await tick();
  assert.equal(ctrl.getState().daemonState, 'running');

  // Out-of-order concurrent refreshes keep loading=true until last finishes
  const r1 = handlers['hostBridge.refreshStatus']();
  const r2 = handlers['hostBridge.refreshStatus']();
  await tick();
  pendingStatuses[1]({ ok: true, daemon: { running: false, errorCode: 'bridge_unavailable' }, channelA: { runtimeId: 'rt-new' } });
  await r2;
  assert.equal(ctrl.getState().loading, true);
  assert.equal(ctrl.getState().daemonState, 'error');

  pendingStatuses[0]({ ok: true, daemon: { running: true, bridgeId: 'stale' }, channelA: { runtimeId: 'rt-old' } });
  await r1;
  view = ctrl.getState();
  assert.equal(view.loading, false);
  assert.equal(view.daemonState, 'error');
  assert.equal(view.status.channelA.runtimeId, 'rt-new');

  // Recovery refresh restores running
  const r3 = handlers['hostBridge.refreshStatus']();
  await tick();
  pendingStatuses[2]({ ok: true, daemon: { running: true, bridgeId: 'b-1', socketName: 'bridge-v1.sock' } });
  await r3;
  view = ctrl.getState();
  assert.equal(view.daemonState, 'running');
  assert.equal(view.lastError, null);

  await ctrl.deactivate();
});

test('startBridgeDaemon.stop keeps shutdown timers ref-ed (zero unref) and clears raced timers', async () => {
  const child = Object.assign(new EventEmitter(), {
    pid: 98765,
    stdout: Object.assign(new EventEmitter(), { setEncoding() {} }),
    stderr: new EventEmitter(),
    stdin: Object.assign(new EventEmitter(), { write() {}, end() {} }),
    kill() {},
  });
  let livenessChecks = 0;
  let sigkills = 0;
  const killImpl = (pid, sig) => {
    assert.equal(pid, -98765);
    if (sig === 'SIGTERM') return;
    if (sig === 'SIGKILL') { sigkills += 1; child.emit('close', null, 'SIGKILL'); return; }
    if (sig === 0 && ++livenessChecks > 2) throw Object.assign(new Error('ESRCH'), { code: 'ESRCH' });
  };
  const handle = startBridgeDaemon(
    { userDataDir: '/tmp/hb-u', stateDir: '/tmp/hb-s', allowMutatingRpc: false },
    { findBinary: () => '/usr/bin/true', spawnImpl: () => child, killImpl, platform: 'linux', readyTimeoutMs: 5000 },
  );
  const origSetTimeout = globalThis.setTimeout;
  const origClearTimeout = globalThis.clearTimeout;
  const activeTimers = new Set();
  let unrefCalls = 0;
  let createdTimers = 0;
  globalThis.setTimeout = (fn, ms, ...rest) => {
    createdTimers += 1;
    const ref = origSetTimeout((...a) => { activeTimers.delete(ref); fn(...a); }, ms, ...rest);
    activeTimers.add(ref);
    const origUnref = ref.unref?.bind(ref);
    if (origUnref) ref.unref = () => { unrefCalls += 1; return origUnref(); };
    return ref;
  };
  globalThis.clearTimeout = (t) => { activeTimers.delete(t); return origClearTimeout(t); };
  try {
    await handle.stop(500);
  } finally {
    globalThis.setTimeout = origSetTimeout;
    globalThis.clearTimeout = origClearTimeout;
    for (const lingering of activeTimers) origClearTimeout(lingering);
  }
  assert.equal(sigkills, 1, 'stop() must escalate to SIGKILL');
  assert.equal(livenessChecks, 3, 'waitForGroupEsrch must poll until ESRCH on 3rd check');
  assert.ok(createdTimers >= 4, `expected >= 4 shutdown timers, got ${createdTimers}`);
  assert.equal(unrefCalls, 0, 'shutdown timers must stay ref-ed so Node 22 event loop does not exit early');
  assert.equal(activeTimers.size, 0, 'all raced shutdown timers must be cleared before stop() resolves');
});
