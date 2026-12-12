import test from 'node:test';
import assert from 'node:assert/strict';

import {
  createQuotaBarController,
  resolveProbeBinary,
} from '../orca-plugins/quota-bar/plugin/src/worker.mjs';

function makeFakeOrca(initialSettings = {}) {
  const registeredCommands = new Map();
  const settingsListeners = new Set();
  const hostCalls = [];
  const logs = [];
  const disposed = [];
  let currentSettings = {
    displayMode: 'remaining',
    refreshIntervalSec: 120,
    showAntigravity: true,
    showCodex: true,
    showKiro: true,
    warningRemainingPct: 20,
    dangerRemainingPct: 5,
    ...initialSettings,
  };

  return {
    registeredCommands,
    hostCalls,
    logs,
    disposed,
    setSettings(patch) {
      currentSettings = { ...currentSettings, ...patch };
    },
    emitSettingsChange(key = 'displayMode') {
      for (const fn of [...settingsListeners]) {
        fn({ key });
      }
    },
    api: {
      commands: {
        register(id, handler) {
          registeredCommands.set(id, handler);
          return {
            dispose() {
              disposed.push(`cmd:${id}`);
              registeredCommands.delete(id);
            },
          };
        },
      },
      settings: {
        async get(key) {
          if (typeof key === 'string') return currentSettings[key];
          return { ...currentSettings };
        },
        onDidChange(listener) {
          settingsListeners.add(listener);
          return {
            dispose() {
              disposed.push('settings');
              settingsListeners.delete(listener);
            },
          };
        },
      },
      host: {
        has(method) {
          return method === 'statusBar.update';
        },
        async call(method, params) {
          hostCalls.push({ method, params });
          return { ok: true };
        },
      },
      log(msg) {
        logs.push(msg);
      },
    },
  };
}

function makeFakeTimers() {
  let nextId = 1;
  const intervals = new Map();
  return {
    intervals,
    setInterval(fn, ms) {
      const id = nextId++;
      intervals.set(id, { fn, ms });
      return id;
    },
    clearInterval(id) {
      intervals.delete(id);
    },
  };
}

function sampleCollectOutput(overrides = {}) {
  return JSON.stringify({
    updated_at_ms: 1765500000000,
    items: {
      antigravity: {
        text: '\ue900 83/81 · 100/100',
        tooltip: 'Antigravity',
        tone: 'neutral',
        visible: true,
      },
      codex: {
        text: '\ue901 84/94',
        tooltip: 'Codex Plus',
        tone: 'neutral',
        visible: true,
      },
      kiro: {
        text: '\ue902 70% 70/100',
        tooltip: 'Kiro',
        tone: 'neutral',
        visible: true,
      },
      ...overrides,
    },
  });
}

async function flushMicrotasks(n = 8) {
  for (let i = 0; i < n; i++) {
    await Promise.resolve();
  }
}

test('activate resolves immediately before slow probe finishes and registers quotaBar.refresh', async () => {
  const fake = makeFakeOrca();
  const timers = makeFakeTimers();
  let resolveExec;
  const execCalls = [];
  const execFileImpl = (bin, args, opts, cb) => {
    execCalls.push({ bin, args, opts });
    resolveExec = () => cb(null, sampleCollectOutput(), '');
  };

  const controller = createQuotaBarController(fake.api, {
    probeBin: '/fake/quota-bar-probe',
    execFileImpl,
    setIntervalImpl: timers.setInterval,
    clearIntervalImpl: timers.clearInterval,
  });

  await controller.start();
  // start() resolved while first probe is still pending
  assert.equal(execCalls.length, 1);
  assert.equal(fake.registeredCommands.has('quotaBar.refresh'), true);
  assert.equal(fake.hostCalls.length, 0);

  resolveExec();
  await flushMicrotasks();
  assert.equal(fake.hostCalls.length, 3);
  controller.deactivate();
});

test('missing probe binary (ENOENT) degrades cleanly with build needed warning and no throw', async () => {
  const fake = makeFakeOrca();
  const timers = makeFakeTimers();
  const execFileImpl = (_bin, _args, _opts, cb) => {
    const err = new Error('spawn quota-bar-probe ENOENT');
    err.code = 'ENOENT';
    cb(err, '', 'sensitive raw stderr must not be logged');
  };

  const controller = createQuotaBarController(fake.api, {
    probeBin: '/missing/quota-bar-probe',
    execFileImpl,
    setIntervalImpl: timers.setInterval,
    clearIntervalImpl: timers.clearInterval,
  });

  await controller.start();
  await flushMicrotasks();

  const agyUpdate = fake.hostCalls.find((c) => c.params.id === 'antigravity');
  assert.ok(agyUpdate, 'antigravity update expected on ENOENT');
  assert.equal(agyUpdate.params.text, '\ue900 build needed');
  assert.equal(agyUpdate.params.tone, 'warning');
  assert.equal(agyUpdate.params.visible, true);
  assert.ok(fake.logs.some((m) => m.includes('quota-bar-probe binary not found')));
  assert.ok(!fake.logs.some((m) => m.includes('sensitive raw stderr')));
  controller.deactivate();
});

test('disabling a provider passes --enable-kiro false and sets visible: false', async () => {
  const fake = makeFakeOrca({ showKiro: false });
  const timers = makeFakeTimers();
  const execCalls = [];
  const execFileImpl = (_bin, args, _opts, cb) => {
    execCalls.push(args);
    cb(
      null,
      sampleCollectOutput({
        kiro: { text: '\ue902 --', tooltip: 'Kiro disabled', tone: 'neutral', visible: false },
      }),
      '',
    );
  };

  const controller = createQuotaBarController(fake.api, {
    probeBin: '/fake/quota-bar-probe',
    execFileImpl,
    setIntervalImpl: timers.setInterval,
    clearIntervalImpl: timers.clearInterval,
  });

  await controller.start();
  await flushMicrotasks();

  assert.equal(execCalls.length, 1);
  const kiroIdx = execCalls[0].indexOf('--enable-kiro');
  assert.ok(kiroIdx >= 0 && execCalls[0][kiroIdx + 1] === 'false');
  const kiroUpdate = fake.hostCalls.find((c) => c.params.id === 'kiro');
  assert.equal(kiroUpdate.params.visible, false);
  controller.deactivate();
});

test('settings.onDidChange immediately triggers --cached-only refresh and resets polling interval', async () => {
  const fake = makeFakeOrca({ refreshIntervalSec: 120 });
  const timers = makeFakeTimers();
  const execCalls = [];
  const execFileImpl = (_bin, args, _opts, cb) => {
    execCalls.push(args);
    cb(null, sampleCollectOutput(), '');
  };

  const controller = createQuotaBarController(fake.api, {
    probeBin: '/fake/quota-bar-probe',
    execFileImpl,
    setIntervalImpl: timers.setInterval,
    clearIntervalImpl: timers.clearInterval,
  });

  await controller.start();
  await flushMicrotasks();
  assert.equal(execCalls.length, 1);
  assert.equal([...timers.intervals.values()][0].ms, 120_000);

  fake.setSettings({ displayMode: 'used', refreshIntervalSec: 60 });
  fake.emitSettingsChange('refreshIntervalSec');
  await flushMicrotasks();

  assert.equal(execCalls.length, 2);
  assert.ok(execCalls[1].includes('--cached-only'));
  assert.ok(execCalls[1].includes('used'));
  assert.equal(timers.intervals.size, 1);
  assert.equal([...timers.intervals.values()][0].ms, 60_000);
  controller.deactivate();
});

test('single-flight coalesces 3 repeated quotaBar.refresh clicks into exactly 1 queued --force-refresh', async () => {
  const fake = makeFakeOrca();
  const timers = makeFakeTimers();
  const pending = [];
  const execCalls = [];
  const execFileImpl = (_bin, args, _opts, cb) => {
    execCalls.push(args);
    pending.push(() => cb(null, sampleCollectOutput(), ''));
  };

  const controller = createQuotaBarController(fake.api, {
    probeBin: '/fake/quota-bar-probe',
    execFileImpl,
    setIntervalImpl: timers.setInterval,
    clearIntervalImpl: timers.clearInterval,
  });

  await controller.start();
  assert.equal(execCalls.length, 1);

  const refreshHandler = fake.registeredCommands.get('quotaBar.refresh');
  refreshHandler();
  refreshHandler();
  refreshHandler();
  assert.equal(execCalls.length, 1, 'must not spawn concurrent child while single-flight is running');

  // Finish initial run -> triggers exactly 1 coalesced --force-refresh
  pending.shift()();
  await flushMicrotasks();
  assert.equal(execCalls.length, 2);
  assert.ok(execCalls[1].includes('--force-refresh'));

  // Finish coalesced run -> no 3rd run
  pending.shift()();
  await flushMicrotasks();
  assert.equal(execCalls.length, 2);
  controller.deactivate();
});

test('deactivate aborts active child, cancels queued rerun, clears timers/disposables, and drops late updates', async () => {
  const fake = makeFakeOrca();
  const timers = makeFakeTimers();
  let aborted = false;
  let finishFirst;
  const execCalls = [];
  const execFileImpl = (_bin, args, opts, cb) => {
    execCalls.push(args);
    opts.signal.addEventListener('abort', () => {
      aborted = true;
    });
    finishFirst = () => cb(null, sampleCollectOutput(), '');
  };

  const controller = createQuotaBarController(fake.api, {
    probeBin: '/fake/quota-bar-probe',
    execFileImpl,
    setIntervalImpl: timers.setInterval,
    clearIntervalImpl: timers.clearInterval,
  });

  await controller.start();
  // Queue a force refresh while first is running
  fake.registeredCommands.get('quotaBar.refresh')();
  assert.equal(timers.intervals.size, 1);

  controller.deactivate();
  assert.equal(aborted, true, 'active subprocess AbortSignal must abort on deactivate');
  assert.equal(timers.intervals.size, 0, 'polling interval must be cleared');
  assert.ok(fake.disposed.includes('cmd:quotaBar.refresh'));
  assert.ok(fake.disposed.includes('settings'));

  // Even if callback fires late, no statusBar.update and no queued rerun may happen
  finishFirst();
  await flushMicrotasks();
  assert.equal(execCalls.length, 1);
  assert.equal(fake.hostCalls.length, 0);
});

test('resolveProbeBinary checks local sibling bin, ~/.local/bin, then PATH fallback', () => {
  const localBin = resolveProbeBinary('/repo/orca-plugins/quota-bar/plugin', {
    homedir: '/home/tester',
    isExecutable: (p) => p === '/repo/orca-plugins/quota-bar/bin/quota-bar-probe',
  });
  assert.equal(localBin, '/repo/orca-plugins/quota-bar/bin/quota-bar-probe');

  const homeBin = resolveProbeBinary('/installed/quota-bar', {
    homedir: '/home/tester',
    isExecutable: (p) => p === '/home/tester/.local/bin/quota-bar-probe',
  });
  assert.equal(homeBin, '/home/tester/.local/bin/quota-bar-probe');

  const pathFallback = resolveProbeBinary('/installed/quota-bar', {
    homedir: '/home/tester',
    isExecutable: () => false,
  });
  assert.equal(pathFallback, 'quota-bar-probe');
});

test('deactivate during pending settings.get prevents registering commands, listeners, timers, or probes (resolve & reject)', async () => {
  for (const outcome of ['resolve', 'reject']) {
    let settleSettings;
    let registerCalls = 0;
    let onDidChangeCalls = 0;
    const execCalls = [];
    const timers = makeFakeTimers();

    const api = {
      commands: {
        register() {
          registerCalls += 1;
          return { dispose() {} };
        },
      },
      settings: {
        get() {
          return new Promise((resolve, reject) => {
            settleSettings = () => {
              if (outcome === 'resolve') {
                resolve({ displayMode: 'remaining', refreshIntervalSec: 120 });
              } else {
                reject(new Error('settings unavailable'));
              }
            };
          });
        },
        onDidChange() {
          onDidChangeCalls += 1;
          return { dispose() {} };
        },
      },
      host: {
        has() {
          return true;
        },
        async call() {
          return { ok: true };
        },
      },
      log() {},
    };

    const controller = createQuotaBarController(api, {
      probeBin: '/fake/quota-bar-probe',
      execFileImpl: (_bin, args, _opts, cb) => {
        execCalls.push(args);
        cb(null, sampleCollectOutput(), '');
      },
      setIntervalImpl: timers.setInterval,
      clearIntervalImpl: timers.clearInterval,
    });

    const startPromise = controller.start();
    controller.deactivate();
    settleSettings();
    await startPromise;
    await flushMicrotasks();

    assert.equal(registerCalls, 0, `${outcome}: commands.register must not be called after deactivate`);
    assert.equal(onDidChangeCalls, 0, `${outcome}: settings.onDidChange must not be called after deactivate`);
    assert.equal(timers.intervals.size, 0, `${outcome}: polling timer must not be started after deactivate`);
    assert.equal(execCalls.length, 0, `${outcome}: probe subprocess must not be spawned after deactivate`);
  }
});
