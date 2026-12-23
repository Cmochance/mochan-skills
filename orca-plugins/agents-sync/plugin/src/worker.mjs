import {
  collectWatchPlan,
  normalizeSettings,
  resolvePaths,
  runProbe,
  watchParentDirs,
} from './probe-runner.mjs';

const DEFAULT_RETRY_DELAYS = [5_000, 15_000, 60_000];
const MAX_BATCH_STEPS = 256;
const YIELD_INTERVAL_STEPS = 32;

function defaultYieldTurn(ms) {
  return new Promise((resolve) => {
    const t = setTimeout(resolve, ms);
    t.unref?.();
  });
}

export function createController(
  orca,
  {
    run = runProbe,
    watch = watchParentDirs,
    retryDelays = DEFAULT_RETRY_DELAYS,
    yieldTurn = defaultYieldTurn,
    home,
    env,
    platform,
  } = {},
) {
  let stopped = false;
  let settings = normalizeSettings({});
  let watcher = null;
  let retryTimer = null;
  let retryCount = 0;
  let inFlightAbort = null;
  let inFlightPromise = null;
  let queuedNextBatchCommand = null;
  let generation = 0;
  const disposables = [];

  function currentPaths() {
    return resolvePaths(settings, home, env, platform);
  }

  function clearRetry() {
    if (retryTimer) {
      clearTimeout(retryTimer);
      retryTimer = null;
    }
  }

  async function updateStatusBar(result) {
    if (stopped) return;
    const healthy = !result || (result.ok === true && (result.failedCount ?? 0) === 0);
    try {
      if (healthy) {
        await orca.host.call(
          'statusBar.update',
          settings.showStatusBarWhenHealthy
            ? {
                id: 'sync-status',
                visible: true,
                text: 'Rules Sync',
                tooltip: 'AGENTS.md and global rules are in sync',
              }
            : { id: 'sync-status', visible: false },
        );
      } else {
        const code = result.errorCode || 'sync_warning';
        const detail = result.lastError ? `: ${result.lastError}` : '';
        await orca.host.call('statusBar.update', {
          id: 'sync-status',
          visible: true,
          text: 'Rules Sync !',
          tooltip: `Rules sync warning (${code})${detail}`.slice(0, 180),
        });
      }
    } catch {
      /* statusBar host API is desktop-only */
    }
  }

  async function abortAndAwaitInFlight() {
    if (inFlightAbort) {
      inFlightAbort.abort();
    }
    if (inFlightPromise) {
      try {
        await inFlightPromise;
      } catch {
        /* ignore aborted run */
      }
    }
  }

  function scheduleRetryIfEligible(result, gen) {
    if (stopped || gen !== generation || !settings.enabled) return;
    const rawRetryAfter = result?.retryAfterMs;
    if (typeof rawRetryAfter === 'number' && Number.isFinite(rawRetryAfter) && rawRetryAfter > 0) {
      const clamped = Math.max(50, Math.min(60_000, Math.round(rawRetryAfter)));
      clearRetry();
      retryTimer = setTimeout(() => {
        retryTimer = null;
        if (!stopped && gen === generation && settings.enabled) {
          void trigger('sync-now', { preserveRetryCount: true });
        }
      }, clamped);
      retryTimer.unref?.();
      return;
    }
    if (result?.retryable === false) return;
    if (retryCount >= retryDelays.length) return;
    const delay = retryDelays[retryCount];
    retryCount += 1;
    clearRetry();
    retryTimer = setTimeout(() => {
      retryTimer = null;
      if (!stopped && gen === generation && settings.enabled) {
        void trigger('sync-now', { preserveRetryCount: true });
      }
    }, delay);
    retryTimer.unref?.();
  }

  async function executeSingleFlight(initialCommand, { preserveRetryCount = false } = {}) {
    if (stopped) return null;
    const myGen = generation;
    let batchCmd = initialCommand;
    let keepRetry = preserveRetryCount;
    let lastResult = null;

    while (!stopped && myGen === generation && batchCmd) {
      if (!settings.enabled && batchCmd !== 'manual-sync') break;
      const batchExcluded = new Set();
      let stepCmd = batchCmd;
      let stepCount = 0;
      if (!keepRetry) {
        retryCount = 0;
      }
      keepRetry = false;
      clearRetry();

      while (!stopped && myGen === generation) {
        if (!settings.enabled && stepCmd !== 'manual-sync') break;
        const ac = new AbortController();
        inFlightAbort = ac;
        const payload = {
          ...currentPaths(),
          maxDispatchesPerRun: 1,
          excludeUnitIds: [...batchExcluded],
        };
        let result;
        try {
          result = await run(stepCmd, payload, ac.signal);
        } catch (err) {
          result = {
            ok: false,
            retryable: true,
            errorCode: 'probe_exception',
            lastError: String(err?.message || err),
          };
        } finally {
          if (inFlightAbort === ac) inFlightAbort = null;
        }

        if (stopped || myGen !== generation) break;
        lastResult = result;
        await updateStatusBar(result);

        const healthy = result?.ok === true && (result?.failedCount ?? 0) === 0;
        if (healthy) {
          retryCount = 0;
        }

        const hasAttemptedField = Array.isArray(result?.attemptedUnitIds);
        const attempted = hasAttemptedField ? result.attemptedUnitIds : [];
        for (const uid of attempted) {
          if (typeof uid === 'string' && uid.length > 0) batchExcluded.add(uid);
        }
        const madeProgress = hasAttemptedField
          ? attempted.length > 0
          : (result?.dispatchedCount ?? 0) > 0;

        stepCount += 1;
        if (result?.hasMorePending === true) {
          if (!madeProgress) break;
          if (stepCount >= MAX_BATCH_STEPS) {
            const limitRes = {
              ok: false,
              retryable: false,
              failedCount: 1,
              errorCode: 'drain_step_limit',
              lastError: `reached max batch drain steps (${MAX_BATCH_STEPS})`,
            };
            lastResult = limitRes;
            await updateStatusBar(limitRes);
            break;
          }
          if (stepCount % YIELD_INTERVAL_STEPS === 0) {
            await yieldTurn(25);
            if (stopped || myGen !== generation) break;
          }
          if (stepCmd === 'startup-sync') {
            stepCmd = 'sync-now';
          }
          continue;
        }
        break;
      }

      if (stopped || myGen !== generation) break;
      if (queuedNextBatchCommand) {
        batchCmd = queuedNextBatchCommand;
        queuedNextBatchCommand = null;
        continue;
      }
      const healthy = lastResult?.ok === true && (lastResult?.failedCount ?? 0) === 0;
      const hasRetryAfter =
        typeof lastResult?.retryAfterMs === 'number' && lastResult.retryAfterMs > 0;
      if (lastResult && (!healthy || hasRetryAfter)) {
        scheduleRetryIfEligible(lastResult, myGen);
      }
      batchCmd = null;
    }
    return lastResult;
  }

  function trigger(command, opts = {}) {
    if (stopped) return Promise.resolve(null);
    if (!settings.enabled && command !== 'manual-sync') return Promise.resolve(null);
    if (inFlightPromise) {
      if (command === 'manual-sync' || queuedNextBatchCommand !== 'manual-sync') {
        queuedNextBatchCommand = command;
      }
      return inFlightPromise;
    }
    const p = executeSingleFlight(command, opts).finally(() => {
      if (inFlightPromise === p) inFlightPromise = null;
    });
    inFlightPromise = p;
    return p;
  }

  function armWatcher() {
    watcher?.dispose();
    watcher = null;
    if (stopped || !settings.enabled) return;
    watcher = watch(
      () => collectWatchPlan(currentPaths()),
      () => {
        if (!stopped && settings.enabled) {
          void trigger('sync-now');
        }
      },
      { delay: settings.debounceMs, home },
    );
  }

  async function onSettingsChanged() {
    if (stopped) return;
    const myGen = ++generation;
    let next;
    try {
      next = normalizeSettings((await orca.settings.get()) || {});
    } catch {
      if (stopped || myGen !== generation) return;
      next = normalizeSettings({ enabled: false });
    }
    if (stopped || myGen !== generation) return;
    settings = next;
    queuedNextBatchCommand = null;
    clearRetry();
    retryCount = 0;
    await abortAndAwaitInFlight();
    if (stopped || myGen !== generation) return;
    armWatcher();
    if (settings.enabled) {
      void trigger('sync-now');
    } else {
      await updateStatusBar(null);
    }
  }

  async function start() {
    const myGen = generation;
    let initial;
    try {
      initial = normalizeSettings((await orca.settings.get()) || {});
    } catch {
      if (stopped || myGen !== generation) return;
      initial = normalizeSettings({ enabled: false });
    }
    if (stopped || myGen !== generation) return;
    settings = initial;

    disposables.push(
      orca.commands.register('agentsSync.syncNow', () => {
        clearRetry();
        retryCount = 0;
        return trigger('manual-sync');
      }),
    );
    disposables.push(
      orca.settings.onDidChange(() => {
        void onSettingsChanged();
      }),
    );

    await updateStatusBar(null);
    armWatcher();
    if (settings.enabled) {
      void trigger('startup-sync');
    }
  }

  async function deactivate() {
    if (stopped) return;
    stopped = true;
    generation += 1;
    queuedNextBatchCommand = null;
    clearRetry();
    watcher?.dispose();
    watcher = null;
    for (const d of disposables.splice(0)) {
      d?.dispose?.();
    }
    await abortAndAwaitInFlight();
  }

  return { start, deactivate };
}

let active;

export default async function activate(orca) {
  if (active) await active.deactivate();
  active = createController(orca);
  await active.start();
}

export async function deactivate() {
  if (active) {
    const prev = active;
    active = undefined;
    await prev.deactivate();
  }
}
