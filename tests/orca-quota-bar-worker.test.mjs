import test from 'node:test';
import assert from 'node:assert/strict';

import {
  createQuotaBarController as createController,
  resolveProbeBinary,
} from '../orca-plugins/quota-bar/plugin/src/worker.mjs';

// No test should subscribe to the developer's real profile or quota cache.
function createQuotaBarController(host, options) {
  return createController(host, {watchImpl: () => ({close() {}}), ...options});
}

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
    showAntigravityModelTag: true,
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

function sampleCollectOutput(overrides = {}, top = {}) {
  return JSON.stringify({
    updated_at_ms: 1765500000000,
    items: {
      antigravity: {
        text: '\ue900 83/81 · 100/100',
        tooltip: 'Antigravity',
        tone: 'neutral',
        visible: true,
      },
      'agy-model': { text: '\ue900 neon-s', tooltip: 'gemini-4-neon-s', tone: 'success', visible: true },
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
      session: {text:'◎ 50.0% · ≈40t/s',tone:'neutral',tooltip:'Session',visible:true},
      ...overrides,
    },
    ...top,
  });
}

async function flushMicrotasks(n = 20) {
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
    dirExistsImpl: () => false,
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
  assert.equal(fake.hostCalls.length, 5);
  assert.equal(fake.hostCalls.find(c=>c.params.id==='agy-model').params.tone, 'success');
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
    dirExistsImpl: () => false,
    probeBin: '/missing/quota-bar-probe',
    execFileImpl,
    setIntervalImpl: timers.setInterval,
    clearIntervalImpl: timers.clearInterval,
  });

  await controller.start();
  await flushMicrotasks();

  const agyUpdate = fake.hostCalls.find((c) => c.params.id === 'antigravity');
  assert.equal(fake.hostCalls.length,5);
  assert.ok(agyUpdate, 'antigravity update expected on ENOENT');
  assert.equal(agyUpdate.params.text, '\ue900 build needed');
  assert.equal(agyUpdate.params.tone, 'warning');
  assert.equal(agyUpdate.params.visible, true);
  assert.equal(fake.hostCalls.find(c=>c.params.id==='agy-model').params.text,'\ue900 --');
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
    dirExistsImpl: () => false,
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
    dirExistsImpl: () => false,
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
    dirExistsImpl: () => false,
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
    dirExistsImpl: () => false,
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
      dirExistsImpl: () => false,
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

function windowHarness(platform = 'darwin', opts = {}) {
  const fake = makeFakeOrca(opts.settings);
  const recursive = new Map();
  const timers = makeFakeTimers();
  const calls = [];
  const watchers = [], profiles = [];
  let attempts = 0, closes = 0, debounce;
  const ctrl = createQuotaBarController(fake.api, {
    platform, homedir: '/synthetic/home', env: opts.env ?? {}, probeBin: '/synthetic/probe',
    dirExistsImpl: () => !!opts.models,
    execFileImpl: (bin, args, opts, cb) => calls.push({ bin, args, opts, cb }),
    setIntervalImpl: timers.setInterval, clearIntervalImpl: timers.clearInterval,
    statImpl(file, options) {
      assert.ok(/^\/synthetic\/home\/Library\/Application Support\/orca\/plugins-data\/quota-bar\/(?:cache-v1|telemetry-snapshot-v1)\.json$/.test(file));
      assert.equal(options.bigint, true);
      if (opts.stat?.id == null) throw Object.assign(new Error('not ready'), { code: 'ENOENT' });
      const [dev, ino, sec, nsec, size] = opts.stat.id.split(':').map(BigInt);
      return { dev, ino, mtimeNs: sec * 1_000_000_000n + nsec, size };
    },
    watchImpl(dir, listener, recursiveCallback) {
      if (recursiveCallback) {
        assert.equal(listener.recursive, true);
        recursive.set(dir, recursiveCallback);
        return { close() { recursive.delete(dir); closes++; } };
      }
      assert.ok(dir.startsWith('/synthetic/home/'));
      if (dir.endsWith('profiles/local-default')) {
        if(!opts.profile) throw Object.assign(new Error('missing'),{code:'ENOENT'});
        profiles.push(listener);return {close(){closes++}};
      }
      if ((opts.coldWatch ?? true) && attempts++ === 0) throw Object.assign(new Error('not ready'), {code: 'ENOENT'});
      watchers.push(listener);
      return { close() { closes++; } };
    },
    setTimeoutImpl(fn, delay) { debounce = { fn, delay }; return 1; },
    clearTimeoutImpl() { debounce = undefined; },
  });
  return { ctrl, fake, calls, watchers, profiles, recursive, get closes() { return closes; }, get debounce() { return debounce; } };
}

test('popover clicks are distinct toggles; teardown closes exactly once after a click', async () => {
  const h = windowHarness();
  await h.ctrl.start();
  for (const p of ['Antigravity', 'Antigravity', 'Codex', 'Kiro']) {
    h.fake.registeredCommands.get('quotaBar.open' + p)();
  }
  assert.deepEqual(h.calls.slice(1).map(c => c.args.slice(0,3)), ['antigravity', 'antigravity', 'codex', 'kiro']
    .map(provider => ['popover-open', '--provider', provider]));
  h.calls[1].cb(null, '');
  h.ctrl.deactivate();
  h.ctrl.deactivate();
  assert.equal(h.calls.filter(c => c.args[0] === 'popover-close').length, 1);
  assert.equal(h.calls[4].opts.signal.aborted, true);
  h.calls[4].cb({code:2}, '');
  assert.equal(h.fake.hostCalls.length, 0);
  assert.equal(h.calls.length, 6);
});

test('cold cache watcher retries, filters, debounces for 350ms and reads only cached data', async () => {
  const h = windowHarness();
  await h.ctrl.start();
  assert.equal(h.watchers.length, 0);
  h.calls[0].cb(null, sampleCollectOutput());
  await flushMicrotasks(20);
  assert.equal(h.watchers.length, 1);
  h.watchers[0]('rename', 'cache-v1.json.lock');
  assert.equal(h.debounce, undefined);
  h.watchers[0]('rename', 'cache-v1.json');
  h.watchers[0]('change', 'cache-v1.json');
  assert.equal(h.debounce.delay, 350);
  h.debounce.fn();
  assert.equal(h.calls.length, 2);
  assert.ok(h.calls[1].args.includes('--cached-only'));
  h.ctrl.deactivate();
  assert.equal(h.closes, 1);
  assert.equal(h.calls.length, 2);
});

test('non-macOS open falls back to forced refresh without spawning close', async () => {
  const h = windowHarness('linux');
  await h.ctrl.start();
  h.calls[0].cb(null, sampleCollectOutput());
  await flushMicrotasks(20);
  h.fake.registeredCommands.get('quotaBar.openCodex')();
  h.calls[1].cb({code: 2}, '');
  assert.ok(h.calls[2].args.includes('--force-refresh'));
  h.ctrl.deactivate();
  assert.equal(h.calls.length, 3);
});

// Adjacent inodes deliberately exceed JS Number's exact integer range.
const idX = '1:9007199254740992:1700000001:500:256';
const idY = '1:9007199254740993:1700000001:500:256';
const idX2 = '1:101:1700000002:600:256';
const selfOutput = sampleCollectOutput({
  codex: { text: '\ue901 84/94*', tooltip: 'Unavailable (HTTP_401)', tone: 'warning', visible: true },
}, { cache_write_id: idX });

async function watchAfterCollect(stdout, diskId = idX) {
  const stat = { id: idX };
  const h = windowHarness('darwin', { stat });
  await h.ctrl.start();
  stat.id = diskId; // external replacement may happen before the probe callback
  h.calls[0].cb(null, stdout);
  await flushMicrotasks(20);
  assert.equal(h.watchers.length, 1);
  h.watchers[0]('rename', 'cache-v1.json');
  assert.equal(h.debounce.delay, 350);
  return { h, stat };
}

test('own cache write only: skip cached refresh and preserve the stale marker and diagnostic', async () => {
  const { h } = await watchAfterCollect(selfOutput);
  h.debounce.fn();
  assert.equal(h.calls.length, 1);
  assert.ok(h.calls.every(c => !c.args.includes('--cached-only')));
  assert.equal(h.fake.hostCalls.length, 5);
  const { params } = h.fake.hostCalls.find(c => c.params.id === 'codex');
  assert.equal(params.text, '\ue901 84/94*');
  assert.equal(params.tooltip, 'Unavailable (HTTP_401)');
  h.ctrl.deactivate();
});

for (const [scenario, stdout, diskId] of [
  ['external overwrite before callback', selfOutput, idY],
  ['no write id', sampleCollectOutput(), idX],
  ['invalid stdout', 'not json', idX],
  ['stat failure', selfOutput, null],
]) {
  test('cache watcher: ' + scenario + ' triggers exactly one cached sync', async () => {
    const { h } = await watchAfterCollect(stdout, diskId);
    h.debounce.fn();
    assert.equal(h.calls.length, 2);
    assert.ok(h.calls[1].args.includes('--cached-only'));
    h.ctrl.deactivate();
  });
}

test('cache watcher defers while a probe is running and checks the new identity after it finishes', async () => {
  const { h, stat } = await watchAfterCollect(selfOutput);
  h.fake.registeredCommands.get('quotaBar.refresh')();
  assert.equal(h.calls.length, 2);
  h.watchers[0]('change', 'cache-v1.json');
  const pending = h.debounce;
  pending.fn();
  assert.equal(h.calls.length, 2);
  assert.notEqual(h.debounce, pending);
  assert.equal(h.debounce.delay, 350);
  h.calls[1].cb(null, sampleCollectOutput({}, { cache_write_id: idX2 }));
  stat.id = idX2;
  await flushMicrotasks(20);
  h.debounce.fn();
  assert.equal(h.calls.length, 2);
  h.ctrl.deactivate();
});

test('cache watcher retains the last own identity across a subsequent no-op collect', async () => {
  const { h } = await watchAfterCollect(selfOutput);
  h.fake.registeredCommands.get('quotaBar.refresh')();
  h.calls[1].cb(null, sampleCollectOutput());
  await flushMicrotasks(20);
  h.debounce.fn();
  assert.equal(h.calls.length, 2);
  h.ctrl.deactivate();
});

test('profile WAL refresh updates only session, suppresses telemetry receipts and tears down cleanly', async()=>{
 const stat={id:idX};
 const h=windowHarness('darwin',{profile:true,stat,coldWatch:false});
 await h.ctrl.start();
 assert.equal(h.fake.registeredCommands.size,6);
 assert.ok(h.fake.registeredCommands.has('quotaBar.openSession'));
 h.calls[0].cb(null,sampleCollectOutput({},{telemetry_write_id:idX}));await flushMicrotasks();
 assert.equal(h.fake.hostCalls.length, 5);
 h.watchers[0]('rename','telemetry-snapshot-v1.json');h.debounce.fn();
 assert.equal(h.calls.length,1);
 h.profiles[0]('change','profile-state.db-wal');
 assert.equal(h.debounce.delay,400);h.debounce.fn();
 assert.equal(h.calls[1].args[0],'refresh-session');
 h.calls[1].cb(null,sampleCollectOutput({},{telemetry_write_id:idX2}));await flushMicrotasks();
 assert.deepEqual(h.fake.hostCalls.slice(5).map(c=>c.params.id),['session']);
 stat.id=idX2;h.watchers[0]('rename','telemetry-snapshot-v1.json');h.debounce.fn();assert.equal(h.calls.length,2);
 stat.id=idX;h.watchers[0]('rename','telemetry-snapshot-v1.json');h.debounce.fn();
 assert.ok(h.calls.at(-1).args.includes('--cached-only'));
 h.calls.at(-1).cb(null,sampleCollectOutput());await flushMicrotasks();
 assert.deepEqual(h.fake.hostCalls.slice(-5).map(c=>c.params.id),['antigravity','agy-model','codex','kiro','session']);
 h.profiles[0]('change','profile-state.db');h.debounce.fn();
 const c=h.calls.at(-1);assert.equal(c.args[0],'refresh-session');
 h.ctrl.deactivate();assert.equal(c.opts.signal.aborted,true);assert.equal(h.closes,2);
});

test('models-only settings keep the worker active, degrade on ENOENT and open the models tab', async () => {
  const settings = { showAntigravity: false, showKiro: false, showCodex: false, showAntigravityModelTag: true, showSession: false };
  const h = windowHarness('darwin', { settings });
  await h.ctrl.start();
  const args = h.calls[0].args;
  assert.equal(args[args.indexOf('--enable-agy-model') + 1], 'true');
  h.calls[0].cb({ code:'ENOENT' }, '');
  await flushMicrotasks();
  const item = h.fake.hostCalls.find(c => c.params.id === 'agy-model').params;
  assert.equal(item.visible, true);
  assert.equal(item.text, '\ue900 build needed');
  h.fake.registeredCommands.get('quotaBar.openModels')();
  assert.deepEqual(h.calls.at(-1).args.slice(0, 3), ['popover-open','--provider','models']);
  h.fake.setSettings({ showAntigravityModelTag:false });
  h.fake.emitSettingsChange();
  await flushMicrotasks();
  assert.ok(h.fake.hostCalls.slice(-5).every(c => !c.params.visible));
  h.ctrl.deactivate();
});

test('model switch off suppresses model scans and hides only that status item', async () => {
  const h = windowHarness('darwin', {models:true, settings:{showAntigravityModelTag:false}});
  await h.ctrl.start();
  const args = h.calls[0].args;
  assert.equal(args[args.indexOf('--enable-agy-model') + 1], 'false');
  h.calls[0].cb(null, sampleCollectOutput({'agy-model': {text:'\ue900 --',visible:false}}));
  await flushMicrotasks();
  assert.equal(h.fake.hostCalls.find(c=>c.params.id==='agy-model').params.visible,false);
  assert.equal(h.recursive.size,0);
  h.ctrl.deactivate();
});

test('recursive model watchers coalesce db and WAL, follow AGY_DATA_DIR and close on deactivate', async () => {
  for (const root of ['/synthetic/home/.gemini/antigravity-cli','~/.gemini/antigravity-cli','~/custom']) {
    const h = windowHarness('darwin',{coldWatch:false,models:true,env:{AGY_DATA_DIR:root}});
    await h.ctrl.start();
    h.calls[0].cb(null,sampleCollectOutput());
    await flushMicrotasks();
    const dirs = ['/synthetic/home/Library/Application Support/orca/agy-sessions',
      root.endsWith('custom') ? '/synthetic/home/custom/conversations' : '/synthetic/home/.gemini/antigravity-cli/conversations'];
    if (!root.endsWith('custom')) dirs.push('/synthetic/home/.gemini/antigravity/conversations');
    assert.deepEqual([...h.recursive.keys()].sort(),dirs.sort());
    const notify = h.recursive.get(dirs.at(-1));
    notify('change','conversation.db-shm');
    assert.equal(h.debounce,undefined);
    notify('rename','nested/example.db');
    notify('change','nested/example.db-wal');
    assert.equal(h.debounce.delay,800);
    h.debounce.fn();
    assert.equal(h.calls.length,2);
    assert.ok(h.calls.at(-1).args.includes('--models-only'));
    h.ctrl.deactivate();
    assert.equal(h.recursive.size,0);
    assert.equal(h.closes,dirs.length+1);
  }
});

test('a coalesced model event also renders a pending settings change, but not unrelated diagnostics', async () => {
  const h = windowHarness('darwin', {models:true});
  await h.ctrl.start();
  h.fake.setSettings({showCodex:false});
  h.fake.emitSettingsChange();
  await flushMicrotasks();
  h.ctrl.trigger({modelsOnly:true});
  h.calls[0].cb(null,sampleCollectOutput());
  await flushMicrotasks();
  assert.ok(h.calls[1].args.includes('--models-only'));
  h.calls[1].cb(null,sampleCollectOutput({codex:{text:'--',visible:false}}));
  await flushMicrotasks();
  const rows=h.fake.hostCalls.filter(c=>c.params.id==='codex');
  assert.equal(rows.at(-1).params.visible,false);
  h.ctrl.trigger({modelsOnly:true});
  h.calls[2].cb(null,sampleCollectOutput());
  await flushMicrotasks();
  assert.equal(h.fake.hostCalls.filter(c=>c.params.id==='codex').length,rows.length);
  h.ctrl.deactivate();
});

test('session alone remains enabled and disabling all five hides every item', async () => {
  const h=windowHarness('darwin',{settings:{showAntigravity:false,showAntigravityModelTag:false,showCodex:false,showKiro:false,showSession:true}});
  await h.ctrl.start();
  assert.equal(h.calls[0].args[h.calls[0].args.indexOf('--enable-session')+1],'true');
  h.calls[0].cb({code:'ENOENT'},'');
  await flushMicrotasks();
  assert.deepEqual(h.fake.hostCalls.filter(c=>c.params.visible).map(c=>c.params.id),['session']);
  h.fake.setSettings({showSession:false});h.fake.emitSettingsChange();
  await flushMicrotasks();
  assert.equal(h.fake.hostCalls.length,10);
  assert.ok(h.fake.hostCalls.slice(5).every(c=>!c.params.visible));
  h.ctrl.deactivate();
});

for(const mode of ['normal','models+sync']) {
  test('focus during awaited '+mode+' push keeps the new badge and receipt',async()=>{
    const stat={id:idX};
    const h=windowHarness('darwin',{profile:true,stat,coldWatch:false});
    await h.ctrl.start();
    if(mode==='models+sync'){
      h.ctrl.trigger({cachedOnly:true});
      h.ctrl.trigger({modelsOnly:true});
      h.calls[0].cb(null,sampleCollectOutput());await flushMicrotasks(50);
      assert.ok(h.calls[1].args.includes('--models-only'));
      h.fake.hostCalls.length=0;
    }
    const call=h.fake.api.host.call;
    let release;
    h.fake.api.host.call=async (method,p)=>{
      if (p.id==='antigravity')await new Promise(r=>{release=r});
      return call(method,p);
    };
    h.calls.at(-1).cb(null,sampleCollectOutput({session:{text:'A'}},{telemetry_write_id:idX}));
    await flushMicrotasks();
    assert.equal(typeof release,'function');
    h.profiles[0]('change','profile-state.db-wal'); h.debounce.fn();
    assert.deepEqual(h.calls.at(-1).args,['refresh-session']);
    stat.id=idX2;
    h.calls.at(-1).cb(null,sampleCollectOutput({session:{text:'B'}},{telemetry_write_id:idX2}));
    await flushMicrotasks(); release(); await flushMicrotasks(50);
    assert.deepEqual(h.fake.hostCalls.map(c=>c.params.id),['session','antigravity','agy-model','codex','kiro']);
    assert.equal(h.fake.hostCalls[0].params.text,'B');
    const count=h.calls.length;
    h.watchers[0]('rename','telemetry-snapshot-v1.json');h.debounce.fn();
    assert.equal(h.calls.length,count);
    h.ctrl.deactivate();
  });
}