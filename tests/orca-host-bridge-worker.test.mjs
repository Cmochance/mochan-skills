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
  startBridgeDaemon,
  runProbeCommand,
} from '../orca-plugins/host-bridge/plugin/src/probe-runner.mjs';
import { createController } from '../orca-plugins/host-bridge/plugin/src/worker.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

const tick = () => new Promise((r) => setImmediate(r));

function makeTmpDir(tag) {
  return fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), `host-bridge-worker-${tag}-`)));
}

test('validateOrcaPlugins discovers all 5 local plugins including host-bridge and verifies manifest bounds', () => {
  const report = validateOrcaPlugins(REPO_ROOT, {
    platform: 'linux',
    env: {},
    spawnSyncImpl: () => {
      throw new Error('must not invoke orca CLI on linux without ORCA_CLI_COMMAND');
    },
  });
  assert.ok(report.results.length >= 5, `expected >= 5 plugins, got ${report.results.length}`);
  const hb = report.results.find((r) => r.rel.includes('host-bridge'));
  assert.ok(hb, 'host-bridge entry must be present');
  assert.equal(hb.ok, true, `unexpected errors: ${JSON.stringify(hb.errors)}`);

  const manifest = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, 'orca-plugins/host-bridge/plugin/orca-plugin.json'), 'utf8'),
  );
  assert.equal(manifest.id, 'host-bridge');
  assert.equal(manifest.version, '0.1.1');
  assert.equal(manifest.contributes.statusBarItems[0].icon, 'link');
  assert.equal(manifest.contributes.statusBarItems[0].text, undefined);
  assert.equal(manifest.contributes.panels[0].icon, 'link');
  const allowMutatingSetting = manifest.contributes.settings.find((s) => s.key === 'allowMutatingRpc');
  assert.ok(
    allowMutatingSetting?.description?.includes('controlled session rename/close'),
    'allowMutatingRpc description must mention controlled session rename/close',
  );
  assert.deepEqual(manifest.capabilities.map((c) => c.kind), ['settings:own']);
  assert.equal(manifest.contributes?.hooks, undefined);
});

test(
  'macOS native Orca CLI validates all 5 plugins including host-bridge',
  { skip: process.platform !== 'darwin' || !fs.existsSync('/Applications/Orca.app/Contents/Resources/bin/orca') },
  () => {
    const report = validateOrcaPlugins(REPO_ROOT, { platform: 'darwin', env: {} });
    assert.equal(report.available, true);
    assert.ok(report.results.length >= 5);
    const hb = report.results.find((r) => r.rel.includes('host-bridge'));
    assert.ok(hb, 'host-bridge entry must be present');
    assert.equal(hb.ok, true, `unexpected errors: ${JSON.stringify(hb.errors)}`);
  },
);

test('normalizeSettings fails closed on read errors, non-objects, and non-boolean fields', () => {
  assert.deepEqual(normalizeSettings(null), {
    enabled: false,
    showStatusBar: true,
    allowMutatingRpc: false,
  });
  assert.deepEqual(normalizeSettings([]), {
    enabled: false,
    showStatusBar: true,
    allowMutatingRpc: false,
  });
  assert.deepEqual(
    normalizeSettings({ enabled: true, showStatusBar: true, allowMutatingRpc: true }, { readFailed: true }),
    { enabled: false, showStatusBar: true, allowMutatingRpc: false },
  );
  assert.deepEqual(
    normalizeSettings({ enabled: 'true', showStatusBar: 1, allowMutatingRpc: 'yes' }),
    { enabled: false, showStatusBar: false, allowMutatingRpc: false },
  );
  assert.deepEqual(
    normalizeSettings({ enabled: true, showStatusBar: false, allowMutatingRpc: true }),
    { enabled: true, showStatusBar: false, allowMutatingRpc: true },
  );
  assert.deepEqual(normalizeSettings({}), {
    enabled: true,
    showStatusBar: true,
    allowMutatingRpc: false,
  });
  assert.equal(isCleanAbsolutePath('/tmp/safe'), true);
  assert.equal(isCleanAbsolutePath('/tmp/../escape'), false);
  const paths = resolvePaths('/Users/demo', { ORCA_USER_DATA_PATH: '/tmp/orca-data' }, 'darwin');
  assert.equal(paths.userDataDir, '/tmp/orca-data');
  assert.equal(paths.stateDir, '/tmp/orca-data/plugins-data/host-bridge/private');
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

test('worker registers handle synchronously before ready, isolates late ready, aborts probes, and honors showStatusBar', async () => {
  const statusUpdates = [];
  const posted = [];
  const handlers = {};
  const panelHandlers = {};
  const cmdCalls = [];
  let settings = { enabled: true, showStatusBar: true, allowMutatingRpc: true };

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
    panels: {
      handle: reg(panelHandlers),
      post: (name, payload) => posted.push({ name, payload }),
    },
    host: {
      call: async (method, payload) => {
        if (method === 'statusBar.update') statusUpdates.push(payload);
        else cmdCalls.push({ method, payload });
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
    runProbe: (cmd, input, signal) => {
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
          daemon: { running: true, pid: 1000, bridgeId: 'b1', socketName: 'bridge-v1.sock', allowMutatingRpc: true },
          channelA: { available: true, runtimeId: 'rt-1', readOnlyCount: 32, mutatingCount: 20 },
          channelB: { available: true, topology: { profileId: 'local-default', revision: 1, sourceKind: 'parts', executionHostId: 'local', activeWorktreeId: 'wt-1', activeGroupId: 'g1', layoutKind: 'single', groupCount: 1, isSingleNativeChatGroup: true, activeTab: null } },
          channelC: { supported: true, trusted: true, orcaRunning: true },
        });
      }
      return Promise.resolve({ ok: true, via: 'daemon', result: { method: input?.method, ok: true } });
    },
  });

  // Start without resolving ready yet; simulate deactivate / settings change racing before ready!
  const startPromise = ctrl.start();
  await tick();
  assert.equal(spawned.length, 1, 'daemon must be started synchronously');

  // Toggle showStatusBar=false while first daemon is still starting -> must cancel first daemon & start second!
  settings = { enabled: true, showStatusBar: false, allowMutatingRpc: false };
  const changePromise = handlers.settings();
  await tick();
  assert.equal(spawned[0].stopCalls, 1, 'first daemon must be stopped even before ready');
  assert.equal(spawned.length, 2, 'second daemon must start with updated allowMutatingRpc=false');
  assert.equal(spawned[1].input.allowMutatingRpc, false);

  // Late ready on first daemon must be ignored; second daemon becomes ready.
  spawned[0].resolveReady({ ok: true, ready: true, bridgeId: 'stale-b0' });
  spawned[1].resolveReady({ ok: true, ready: true, bridgeId: 'live-b1', socketName: 'bridge-v1.sock' });
  await Promise.all([startPromise, changePromise]);

  assert.equal(statusUpdates.at(-1).id, 'bridge-status');
  assert.equal(statusUpdates.at(-1).visible, false, 'showStatusBar=false must hide status bar item');

  // Toggle panel command delegates to sidebar.right.toggle.
  await handlers['hostBridge.togglePanel']();
  assert.deepEqual(cmdCalls.at(-1), { method: 'commands.run', payload: { action: 'sidebar.right.toggle' } });

  // Hold an in-flight probe and call deactivate() -> must abort probe and stop active daemon idempotently.
  holdProbe = true;
  const pingPromise = panelHandlers['hostBridge.pingRpc']();
  await tick();
  await ctrl.deactivate();
  await ctrl.deactivate();
  await pingPromise;
  assert.equal(abortedProbes, 1, 'deactivate must abort in-flight short probes');
  assert.equal(spawned[1].stopCalls, 1, 'deactivate must stop active daemon idempotently');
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
        return { enabled: true, showStatusBar: true, allowMutatingRpc: true };
      },
      onDidChange: (fn) => { handlers.settings = fn; return { dispose() {} }; },
    },
    commands: { register: () => ({ dispose() {} }) },
    panels: { handle: (id, fn) => { handlers[id] = fn; return { dispose() {} }; }, post() {} },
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
  const runningView = await handlers['hostBridge.state']();
  assert.equal(runningView.daemonState, 'running', 'stub without closedPromise must remain running');
  failRead = true;
  await handlers.settings();
  assert.equal(stopCount, 1, 'settings read failure must fail closed and stop daemon');
  const view = await handlers['hostBridge.state']();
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
  const statusUpdates = [];
  const handlers = {};
  const panelHandlers = {};
  const settings = { enabled: true, showStatusBar: true, allowMutatingRpc: false };
  const orca = {
    settings: {
      get: async () => ({ ...settings }),
      onDidChange: (fn) => { handlers.settings = fn; return { dispose() {} }; },
    },
    commands: { register: () => ({ dispose() {} }) },
    panels: { handle: (id, fn) => { panelHandlers[id] = fn; return { dispose() {} }; }, post() {} },
    host: {
      call: async (m, p) => {
        if (m === 'statusBar.update') statusUpdates.push(p);
        return {};
      },
    },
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
    runProbe: (cmd) => {
      if (cmd === 'call') {
        return Promise.resolve({ ok: false, error: { code: 'no_active_chat' } });
      }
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
  let view = await panelHandlers['hostBridge.state']();
  assert.equal(view.daemonState, 'running');
  assert.equal(view.status.daemon.bridgeId, 'b-0');

  // Start an in-flight refresh BEFORE unexpected daemon exit.
  const staleRefresh = panelHandlers['hostBridge.refresh']();
  await tick();
  assert.equal(pendingStatuses.length, 1);

  // Daemon crashes unexpectedly!
  daemons[0].triggerClose();
  await tick();
  await tick();

  view = await panelHandlers['hostBridge.state']();
  assert.equal(view.daemonState, 'error');
  assert.equal(view.lastError, 'bridge_unavailable');
  assert.equal(view.status.daemon.running, false);
  assert.equal(view.status.daemon.bridgeId, undefined);
  assert.equal(view.status.daemon.socketName, undefined);
  assert.equal(statusUpdates.at(-1).icon, 'link');
  assert.equal(Object.hasOwn(statusUpdates.at(-1), 'text'), false);
  assert.equal(statusUpdates.at(-1).tone, 'danger');

  // Stale in-flight status returning running:true MUST NOT resurrect daemonState or old bridgeId!
  pendingStatuses.shift()({
    ok: true,
    daemon: { running: true, pid: 5000, bridgeId: 'b-0', socketName: 'bridge-v1.sock' },
    channelA: { available: true, runtimeId: 'rt-keep' },
  });
  await staleRefresh;
  view = await panelHandlers['hostBridge.state']();
  assert.equal(view.daemonState, 'error');
  assert.equal(view.lastError, 'bridge_unavailable');
  assert.equal(view.status.daemon.running, false);
  assert.equal(view.status.daemon.bridgeId, undefined);
  assert.equal(view.status.channelA.runtimeId, 'rt-keep');

  // Inspect failure while daemon is in error state MUST NOT clobber bridge_unavailable.
  await panelHandlers['hostBridge.inspectComposer']();
  view = await panelHandlers['hostBridge.state']();
  assert.equal(view.lastError, 'bridge_unavailable');

  // Settings change starts generation 2; late close from generation 1 cannot pollute generation 2.
  initialStatusDone = false;
  await handlers.settings();
  daemons[0].triggerClose();
  await tick();
  view = await panelHandlers['hostBridge.state']();
  assert.equal(view.daemonState, 'running');

  // Concurrent same-gen refreshes completing out-of-order keep loading=true until last finishes and apply newest only.
  const r1 = panelHandlers['hostBridge.refresh']();
  const r2 = panelHandlers['hostBridge.refresh']();
  await tick();
  assert.equal(pendingStatuses.length, 2);

  // Resolve r2 (newer) with daemon.running=false first, then resolve r1 (older) with running=true.
  pendingStatuses[1]({ ok: true, daemon: { running: false, errorCode: 'bridge_unavailable' }, channelA: { runtimeId: 'rt-new' } });
  await r2;
  view = await panelHandlers['hostBridge.state']();
  assert.equal(view.loading, true, 'loading must remain true while r1 is still in flight');
  assert.equal(view.daemonState, 'error');

  pendingStatuses[0]({ ok: true, daemon: { running: true, bridgeId: 'stale' }, channelA: { runtimeId: 'rt-old' } });
  await r1;
  view = await panelHandlers['hostBridge.state']();
  assert.equal(view.loading, false, 'loading must return to false once all refreshes settle');
  assert.equal(view.daemonState, 'error', 'older refresh must not overwrite newer error state');
  assert.equal(view.status.channelA.runtimeId, 'rt-new');

  // Recovery refresh with running:true restores running & clears lastError.
  const r3 = panelHandlers['hostBridge.refresh']();
  await tick();
  pendingStatuses[2]({ ok: true, daemon: { running: true, bridgeId: 'b-1', socketName: 'bridge-v1.sock' } });
  await r3;
  view = await panelHandlers['hostBridge.state']();
  assert.equal(view.daemonState, 'running');
  assert.equal(view.lastError, null);

  await ctrl.deactivate();
});

test('statusBar renders icon-only link item with neutral/warning/danger tones and zero text field across lifecycle states', async () => {
  const statusUpdates = [];
  const handlers = {};
  let settings = { enabled: true, showStatusBar: true, allowMutatingRpc: true };
  let readyMode = 'hold';
  const pendingReady = [];

  const orca = {
    settings: {
      get: async () => ({ ...settings }),
      onDidChange: (fn) => { handlers.settings = fn; return { dispose() {} }; },
    },
    commands: { register: () => ({ dispose() {} }) },
    panels: { handle: () => ({ dispose() {} }), post() {} },
    host: {
      call: async (method, payload) => {
        if (method === 'statusBar.update') statusUpdates.push(payload);
        return {};
      },
    },
  };

  const ctrl = createController(orca, {
    home: '/Users/demo',
    env: { ORCA_USER_DATA_PATH: '/tmp/orca-demo' },
    platform: 'darwin',
    startDaemon: () => {
      if (readyMode === 'hold') {
        return {
          pid: 6100,
          readyPromise: new Promise((resolve) => pendingReady.push(resolve)),
          async stop() {},
        };
      }
      if (readyMode === 'fail') {
        return {
          pid: 6101,
          readyPromise: Promise.resolve({ ok: false, errorCode: 'probe_missing' }),
          async stop() {},
        };
      }
      return {
        pid: 6102,
        readyPromise: Promise.resolve({ ok: true, ready: true, bridgeId: 'b-ok' }),
        async stop() {},
      };
    },
    runProbe: async () => ({ ok: true, daemon: { running: true, bridgeId: 'b-ok' } }),
  });

  // 1. starting -> warning
  const startPromise = ctrl.start();
  await tick();
  const startingPayload = statusUpdates.at(-1);
  assert.equal(startingPayload.visible, true);
  assert.equal(startingPayload.icon, 'link');
  assert.equal(startingPayload.tone, 'warning');
  assert.equal(startingPayload.tooltip, 'Orca Host Bridge starting…');
  assert.equal(Object.hasOwn(startingPayload, 'text'), false);

  // 2. running (read/write) -> neutral
  pendingReady.shift()({ ok: true, ready: true, bridgeId: 'b-ok' });
  await startPromise;
  const runningRw = statusUpdates.at(-1);
  assert.equal(runningRw.tone, 'neutral');
  assert.equal(runningRw.tooltip, 'Orca Host Bridge active (read/write)');

  // 3. running (read-only) -> neutral
  readyMode = 'ok';
  settings = { enabled: true, showStatusBar: true, allowMutatingRpc: false };
  await handlers.settings();
  const runningRo = statusUpdates.at(-1);
  assert.equal(runningRo.tone, 'neutral');
  assert.equal(runningRo.tooltip, 'Orca Host Bridge active (read-only)');

  // 4. disabled -> warning
  settings = { enabled: false, showStatusBar: true, allowMutatingRpc: false };
  await handlers.settings();
  const disabledPayload = statusUpdates.at(-1);
  assert.equal(disabledPayload.tone, 'warning');
  assert.equal(disabledPayload.tooltip, 'Orca Host Bridge is disabled in plugin settings');

  // 5. error -> danger
  readyMode = 'fail';
  settings = { enabled: true, showStatusBar: true, allowMutatingRpc: false };
  await handlers.settings();
  const errorPayload = statusUpdates.at(-1);
  assert.equal(errorPayload.tone, 'danger');
  assert.equal(errorPayload.tooltip, 'Orca Host Bridge status: probe_missing');

  for (const payload of statusUpdates.filter((u) => u.visible === true)) {
    assert.equal(payload.icon, 'link');
    assert.equal(Object.hasOwn(payload, 'text'), false);
  }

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
