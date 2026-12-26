import test from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  BRIDGE_SETTINGS_MAP,
  LINEAR_SETTINGS_MAP,
  QUOTA_SETTINGS_MAP,
  createOrcaBarController,
  createScopedOrca,
} from '../orca-plugins/orca-bar/plugin/src/worker.mjs';
import { createQuotaBarController } from '../orca-plugins/orca-bar/plugin/src/quota-worker.mjs';
import { createBridgeController } from '../orca-plugins/orca-bar/plugin/src/bridge-worker.mjs';
import { PROBE_TIMEOUT_MS } from '../orca-plugins/orca-bar/plugin/src/quota-config.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

function makeMockOrca(initialSettings = {}, { throwOnGet = false } = {}) {
  const settings = { ...initialSettings };
  const commands = new Map();
  const events = new Map();
  const panelHandlers = new Map();
  const settingsListeners = new Set();
  const statusUpdates = [];
  const logs = [];
  const secrets = new Map();

  const orca = {
    commands: {
      register(id, handler) {
        commands.set(id, handler);
        return { dispose() { commands.delete(id); } };
      },
    },
    events: {
      on(name, cb) {
        if (!events.has(name)) events.set(name, new Set());
        events.get(name).add(cb);
        return { dispose() { events.get(name)?.delete(cb); } };
      },
    },
    panels: {
      handle(name, cb) {
        panelHandlers.set(name, cb);
        return { dispose() { panelHandlers.delete(name); } };
      },
      post() {},
    },
    secrets: {
      async get(k) { return secrets.get(k) ?? null; },
      async set(k, v) { secrets.set(k, v); },
      async delete(k) { secrets.delete(k); },
    },
    settings: {
      async get(key) {
        if (throwOnGet) throw new Error('settings read failed');
        if (key !== undefined) return settings[key];
        return { ...settings };
      },
      async set(key, value) {
        settings[key] = value;
      },
      onDidChange(cb) {
        settingsListeners.add(cb);
        return { dispose() { settingsListeners.delete(cb); } };
      },
    },
    host: {
      has(method) {
        return ['statusBar.update', 'commands.run', 'secrets.protection', 'workspace.readContext', 'project.list', 'workspace.list'].includes(method);
      },
      async call(method, params) {
        if (method === 'statusBar.update') {
          statusUpdates.push(params);
          return undefined;
        }
        if (method === 'secrets.protection') return { status: 'unavailable' };
        if (method === 'workspace.readContext') return null;
        if (method === 'project.list') return { projects: [], truncated: false };
        if (method === 'workspace.list') return { workspaces: [], truncated: false };
        return undefined;
      },
    },
    log(msg) { logs.push(msg); },
  };

  function emitSettingChange(key, value) {
    settings[key] = value;
    for (const cb of [...settingsListeners]) {
      cb({ key });
    }
  }

  return { orca, settings, commands, events, panelHandlers, statusUpdates, logs, emitSettingChange };
}

test('createScopedOrca maps get(), get(key), set(), filters onDidChange, and propagates get errors', async () => {
  const { orca, settings, emitSettingChange } = makeMockOrca({
    displayMode: 'used',
    linearRefreshIntervalSec: 180,
    linearUseLinearIdxKey: false,
    bridgeEnabled: false,
    bridgeAllowMutatingRpc: false,
  });

  const scopedQuota = createScopedOrca(orca, QUOTA_SETTINGS_MAP);
  const scopedLinear = createScopedOrca(orca, LINEAR_SETTINGS_MAP);
  const scopedBridge = createScopedOrca(orca, BRIDGE_SETTINGS_MAP);

  assert.deepEqual(await scopedQuota.settings.get(), { displayMode: 'used' });
  assert.equal(await scopedQuota.settings.get('displayMode'), 'used');
  assert.deepEqual(await scopedLinear.settings.get(), {
    refreshIntervalSec: 180,
    useLinearIdxKey: false,
  });
  assert.equal(await scopedLinear.settings.get('refreshIntervalSec'), 180);
  assert.deepEqual(await scopedBridge.settings.get(), {
    enabled: false,
    allowMutatingRpc: false,
  });
  assert.equal(await scopedBridge.settings.get('enabled'), false);

  await scopedLinear.settings.set('defaultAgent', 'codex');
  assert.equal(settings.linearDefaultAgent, 'codex');
  await scopedBridge.settings.set('allowMutatingRpc', true);
  assert.equal(settings.bridgeAllowMutatingRpc, true);

  const seenQuota = [];
  const seenLinear = [];
  const seenBridge = [];
  scopedQuota.settings.onDidChange((c) => seenQuota.push(c.key));
  scopedLinear.settings.onDidChange((c) => seenLinear.push(c.key));
  scopedBridge.settings.onDidChange((c) => seenBridge.push(c.key));

  emitSettingChange('displayMode', 'remaining');
  emitSettingChange('linearUseLinearIdxKey', true);
  emitSettingChange('bridgeEnabled', true);

  assert.deepEqual(seenQuota, ['displayMode']);
  assert.deepEqual(seenLinear, ['useLinearIdxKey']);
  assert.deepEqual(seenBridge, ['enabled']);

  // Underlying get() error propagates verbatim (never swallowed into {})
  const broken = makeMockOrca({}, { throwOnGet: true });
  const brokenBridge = createScopedOrca(broken.orca, BRIDGE_SETTINGS_MAP);
  await assert.rejects(() => brokenBridge.settings.get(), /settings read failed/);
  await assert.rejects(() => brokenBridge.settings.get('enabled'), /settings read failed/);
});

test('bridge defaults to false/false on first boot, restores safely in order, and fails closed on read error', async () => {
  const startedPayloads = [];
  let stopCalls = 0;
  const startDaemon = (payload) => {
    startedPayloads.push(payload);
    return {
      pid: 1001,
      readyPromise: Promise.resolve({ ok: true, ready: true, pid: 1001, allowMutatingRpc: payload.allowMutatingRpc }),
      closedPromise: new Promise(() => {}),
      stop: async () => { stopCalls += 1; },
    };
  };
  const runProbe = async () => ({ ok: true, daemon: { running: true } });

  // 1) Empty first-boot settings -> zero daemon starts (bridgeEnabled=false, bridgeAllowMutatingRpc=false)
  const { orca, emitSettingChange } = makeMockOrca({});
  const scopedBridge = createScopedOrca(orca, BRIDGE_SETTINGS_MAP);
  const ctrl = createBridgeController(scopedBridge, {
    startDaemon,
    runProbe,
    home: '/tmp/test-home',
    env: {},
    platform: 'darwin',
  });
  await ctrl.start();
  assert.equal(startedPayloads.length, 0, 'first boot with empty settings must NOT start host-bridge daemon');

  // 2) Step 1 of restore: set bridgeAllowMutatingRpc=false (or true) while bridgeEnabled is still false -> STILL 0 starts
  emitSettingChange('bridgeAllowMutatingRpc', true);
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(startedPayloads.length, 0, 'changing bridgeAllowMutatingRpc while disabled must NOT start daemon');

  // 3) Step 2 of restore: set bridgeEnabled=true -> starts daemon ONCE with exact restored allowMutatingRpc=true
  emitSettingChange('bridgeEnabled', true);
  await new Promise((r) => setTimeout(r, 30));
  assert.equal(startedPayloads.length, 1);
  assert.equal(startedPayloads[0].allowMutatingRpc, true);

  await ctrl.deactivate();
  assert.equal(stopCalls, 1);

  // 4) Settings read error -> fail-closed (0 starts)
  const broken = makeMockOrca({}, { throwOnGet: true });
  const brokenScoped = createScopedOrca(broken.orca, BRIDGE_SETTINGS_MAP);
  const brokenCtrl = createBridgeController(brokenScoped, {
    startDaemon,
    runProbe,
    home: '/tmp/test-home',
    env: {},
    platform: 'darwin',
  });
  await brokenCtrl.start();
  assert.equal(startedPayloads.length, 1, 'read error must keep daemon stopped');
  await brokenCtrl.deactivate();
});

test('createOrcaBarController rolls back in reverse order on activation failure and isolates deactivate errors', async () => {
  const { orca } = makeMockOrca({});
  const trace = [];

  const failingCtrl = createOrcaBarController(orca, {
    createQuota: () => ({
      async start() { trace.push('quota:start'); },
      async deactivate() { trace.push('quota:deactivate'); },
    }),
    createLinear: () => ({
      async start() { trace.push('linear:start'); },
      async deactivate() { trace.push('linear:deactivate'); },
    }),
    createBridge: () => ({
      async start() {
        trace.push('bridge:start');
        throw new Error('bridge_boot_boom');
      },
      async deactivate() { trace.push('bridge:deactivate'); },
    }),
  });

  await assert.rejects(() => failingCtrl.start(), /bridge_boot_boom/);
  assert.deepEqual(trace, ['quota:start', 'linear:start', 'bridge:start', 'linear:deactivate', 'quota:deactivate']);

  // Idempotent deactivate & error isolation across modules
  const teardownTrace = [];
  const okCtrl = createOrcaBarController(orca, {
    createQuota: () => ({
      async start() {},
      async deactivate() { teardownTrace.push('quota:deactivate'); },
    }),
    createLinear: () => ({
      async start() {},
      async deactivate() {
        teardownTrace.push('linear:deactivate-throw');
        throw new Error('linear cleanup error');
      },
    }),
    createBridge: () => ({
      async start() {},
      async deactivate() { teardownTrace.push('bridge:deactivate'); },
    }),
  });
  await okCtrl.start();
  await okCtrl.deactivate();
  await okCtrl.deactivate();
  assert.deepEqual(teardownTrace, ['bridge:deactivate', 'linear:deactivate-throw', 'quota:deactivate']);
});

test('quota-worker uses 33s timeout, handles e2b-build-signal with --e2b-bypass-ttl, and coalesces asleep signals', async () => {
  assert.equal(PROBE_TIMEOUT_MS, 33_000);

  const { orca, commands } = makeMockOrca({
    showAntigravity: true,
    showCodex: true,
    showKiro: true,
    showOpenCode: true,
    showE2b: true,
    showSession: false,
    refreshIntervalSec: 120,
  });

  const probeCalls = [];
  let returnAsleep = false;
  let intervalCb = null;
  const watchers = new Map();
  const pendingTimers = new Map();
  let nextTimerId = 1;

  const sampleOut = (skippedAsleep = false) => JSON.stringify({
    updated_at_ms: Date.now(),
    e2b_skipped_asleep: skippedAsleep,
    items: {
      antigravity: { text: '\ue900 90%/95%', tooltip: 'AG', tone: 'neutral', visible: true },
      codex: { text: '\ue901 80%/90%', tooltip: 'CX', tone: 'neutral', visible: true },
      kiro: { text: '\ue902 100%', tooltip: 'K', tone: 'neutral', visible: true },
      opencode: { text: '\ue903 1M', tooltip: 'OC', tone: 'neutral', visible: true },
      e2b: { text: '\ue904 $99.49', tooltip: 'E2B', tone: 'neutral', visible: true },
      session: { text: '-- · --', tooltip: 'S', tone: 'neutral', visible: false },
    },
  });

  const ctrl = createQuotaBarController(orca, {
    pluginRoot: path.join(REPO_ROOT, 'orca-plugins', 'orca-bar', 'plugin'),
    probeBin: '/fake/quota-bar-probe',
    platform: 'darwin',
    homedir: '/Users/tester',
    env: {},
    watchImpl: (dir, optsOrCb, maybeCb) => {
      const cb = typeof optsOrCb === 'function' ? optsOrCb : maybeCb;
      const w = { close() { watchers.delete(dir); }, unref() {}, on() {} };
      watchers.set(dir, cb);
      return w;
    },
    setIntervalImpl: (cb) => {
      intervalCb = cb;
      return 1;
    },
    clearIntervalImpl: () => { intervalCb = null; },
    setTimeoutImpl: (cb, ms) => {
      const id = nextTimerId++;
      pendingTimers.set(id, { cb, ms });
      return id;
    },
    clearTimeoutImpl: (id) => { pendingTimers.delete(id); },
    execFileImpl: (_bin, args, _opts, cb) => {
      probeCalls.push([...args]);
      if (args[0] === 'popover-open') {
        cb(null, '');
        return;
      }
      cb(null, sampleOut(returnAsleep));
    },
  });

  await ctrl.start();
  // Initial normal collect
  assert.equal(probeCalls.length, 1);
  assert.equal(probeCalls[0][0], 'collect');
  assert.equal(probeCalls[0].includes('--force-refresh'), false);
  assert.equal(probeCalls[0].includes('--e2b-bypass-ttl'), false);

  const signalDir = '/Users/tester/Library/Caches/quota-bar';
  const signalWatchCb = watchers.get(signalDir);
  assert.ok(signalWatchCb, 'must watch ~/Library/Caches/quota-bar for e2b-build-signal');

  // Emit two build signals while display is asleep -> debounce 500ms -> single --e2b-bypass-ttl probe (never --force-refresh!)
  returnAsleep = true;
  signalWatchCb('rename', 'e2b-build-signal');
  signalWatchCb('rename', 'e2b-build-signal');
  assert.equal(pendingTimers.size, 1, 'rapid build signals must debounce into one timer');
  const [firstTimer] = [...pendingTimers.values()];
  assert.equal(firstTimer.ms, 500);
  pendingTimers.clear();
  firstTimer.cb();
  await new Promise((r) => setTimeout(r, 10));

  assert.equal(probeCalls.length, 2);
  assert.equal(probeCalls[1].includes('--e2b-bypass-ttl'), true);
  assert.equal(probeCalls[1].includes('--force-refresh'), false);

  // Display wakes up: next regular interval poll merges pendingE2bSignal into ONE --e2b-bypass-ttl refresh
  returnAsleep = false;
  intervalCb();
  await new Promise((r) => setTimeout(r, 10));
  assert.equal(probeCalls.length, 3);
  assert.equal(probeCalls[2].includes('--e2b-bypass-ttl'), true);
  assert.equal(probeCalls[2].includes('--force-refresh'), false);

  // Subsequent interval poll returns to normal mode (pendingE2bSignal cleared!)
  intervalCb();
  await new Promise((r) => setTimeout(r, 10));
  assert.equal(probeCalls.length, 4);
  assert.equal(probeCalls[3].includes('--e2b-bypass-ttl'), false);
  assert.equal(probeCalls[3].includes('--force-refresh'), false);

  // openPopover('e2b') ONLY invokes popover-open IPC and does NOT run an extra collect
  const beforePopover = probeCalls.length;
  commands.get('quotaBar.openE2b')();
  await new Promise((r) => setTimeout(r, 10));
  assert.equal(probeCalls.length, beforePopover + 1);
  assert.equal(probeCalls.at(-1)[0], 'popover-open');
  assert.equal(probeCalls.at(-1)[2], 'e2b');

  ctrl.deactivate();
});
