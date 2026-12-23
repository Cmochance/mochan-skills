import {
  collectWatchPlan,
  normalizeSettings,
  resolvePaths,
  runProbe,
  watchParentDirs,
} from './probe-runner.mjs';

const DEFAULT_RETRY_DELAYS = [5_000, 15_000, 60_000];

export function createController(
  orca,
  {
    run = runProbe,
    watch = watchParentDirs,
    retryDelays = DEFAULT_RETRY_DELAYS,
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
  let pendingCommand = null;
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
    let cmd = initialCommand;
    let lastResult = null;
    if (!preserveRetryCount) {
      retryCount = 0;
    }
    clearRetry();

    while (!stopped && myGen === generation && cmd) {
      if (!settings.enabled && cmd !== 'manual-sync') break;
      const ac = new AbortController();
      inFlightAbort = ac;
      const payload = { ...currentPaths(), maxDispatchesPerRun: 1 };
      let result;
      try {
        result = await run(cmd, payload, ac.signal);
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

      if (pendingCommand) {
        cmd = pendingCommand;
        pendingCommand = null;
        continue;
      }
      if (result?.hasMorePending === true && (settings.enabled || cmd === 'manual-sync')) {
        cmd = 'sync-now';
        continue;
      }
      if (!healthy) {
        scheduleRetryIfEligible(result, myGen);
      }
      cmd = null;
    }
    return lastResult;
  }

  function trigger(command, opts = {}) {
    if (stopped) return Promise.resolve(null);
    if (!settings.enabled && command !== 'manual-sync') return Promise.resolve(null);
    if (inFlightPromise) {
      if (command === 'manual-sync' || pendingCommand !== 'manual-sync') {
        pendingCommand = command;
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
    try {
      settings = normalizeSettings((await orca.settings.get()) || {});
    } catch {
      settings = normalizeSettings({ enabled: false });
    }
    if (stopped) return;
    generation += 1;
    pendingCommand = null;
    clearRetry();
    retryCount = 0;
    await abortAndAwaitInFlight();
    if (stopped) return;
    armWatcher();
    if (settings.enabled) {
      void trigger('sync-now');
    } else {
      await updateStatusBar(null);
    }
  }

  async function start() {
    try {
      settings = normalizeSettings((await orca.settings.get()) || {});
    } catch {
      settings = normalizeSettings({ enabled: false });
    }
    if (stopped) return;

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
    pendingCommand = null;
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
