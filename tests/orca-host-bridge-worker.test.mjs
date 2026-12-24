import test from 'node:test';
import assert from 'node:assert/strict';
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

test('validateOrcaPlugins discovers all 5 local plugins including host-bridge', () => {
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
});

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
          channelA: { available: true, runtimeId: 'rt-1', readOnlyCount: 32, mutatingCount: 18 },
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
    runProbe: async () => ({ ok: true }),
  });

  await ctrl.start();
  assert.equal(startCount, 1);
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
