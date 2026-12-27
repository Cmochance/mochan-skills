/**
 * Headless Host Bridge sub-controller inside the unified `mochan-bar` plugin.
 * No sidebar panel and no status bar item; manages the authenticated 0600
 * local Unix socket daemon lifecycle and `hostBridge.refreshStatus` command.
 */

import {
  normalizeSettings,
  resolvePaths,
  runProbeCommand,
  startBridgeDaemon,
} from './bridge-probe-runner.mjs';

const DAEMON_STOP_BUDGET_MS = 1_400;

export function createBridgeController(
  orca,
  {
    startDaemon = startBridgeDaemon,
    runProbe = runProbeCommand,
    home,
    env,
    platform,
  } = {},
) {
  let stopped = false;
  let generation = 0;
  let settings = normalizeSettings(null, { readFailed: true });
  let activeDaemonHandle = null;
  let daemonState = 'stopped';
  let latestStatus = null;
  let lastError = null;
  let loading = false;
  let workerRefreshSeq = 0;
  let inFlightRefreshes = 0;

  const inFlightProbeControllers = new Set();
  const stoppedHandles = new WeakSet();
  const disposables = [];

  function invalidateLatestDaemonStatus(errorCode = 'bridge_unavailable') {
    if (latestStatus && typeof latestStatus === 'object') {
      latestStatus = {
        ...latestStatus,
        daemon: { running: false, errorCode },
      };
    }
  }

  function currentPaths() {
    return resolvePaths(home, env, platform);
  }

  function sanitizedView() {
    return {
      settings: {
        enabled: settings.enabled,
        allowMutatingRpc: settings.allowMutatingRpc,
      },
      daemonState,
      loading,
      status: latestStatus,
      lastError,
    };
  }

  function abortInFlightProbes() {
    for (const ac of inFlightProbeControllers) {
      ac.abort();
    }
    inFlightProbeControllers.clear();
  }

  async function stopHandleOnce(handle) {
    if (!handle || stoppedHandles.has(handle)) return;
    stoppedHandles.add(handle);
    try {
      await handle.stop(DAEMON_STOP_BUDGET_MS);
    } catch {
      /* best-effort shutdown */
    }
  }

  async function stopActiveDaemon() {
    const handle = activeDaemonHandle;
    activeDaemonHandle = null;
    await stopHandleOnce(handle);
  }

  async function runTrackedProbe(command, payload) {
    if (stopped) return { ok: false, errorCode: 'stopped' };
    const ac = new AbortController();
    inFlightProbeControllers.add(ac);
    try {
      return await runProbe(command, payload, ac.signal);
    } catch {
      return { ok: false, errorCode: 'probe_error' };
    } finally {
      inFlightProbeControllers.delete(ac);
    }
  }

  async function refreshDiagnostics(expectedGen = generation) {
    if (stopped || expectedGen !== generation) return sanitizedView();
    const myRefreshSeq = ++workerRefreshSeq;
    const sampledHandle = activeDaemonHandle;
    inFlightRefreshes += 1;
    loading = true;
    try {
      const paths = currentPaths();
      const report = await runTrackedProbe('status', {
        userDataDir: paths.userDataDir,
        stateDir: paths.stateDir,
      });
      if (stopped || expectedGen !== generation || myRefreshSeq !== workerRefreshSeq) {
        return sanitizedView();
      }
      if (report?.ok === true) {
        if (settings.enabled) {
          const handleStillLive =
            activeDaemonHandle !== null &&
            activeDaemonHandle === sampledHandle &&
            !stoppedHandles.has(sampledHandle);
          if (report.daemon?.running === true && handleStillLive) {
            latestStatus = report;
            daemonState = 'running';
            lastError = null;
          } else {
            const errorCode = report.daemon?.errorCode || 'bridge_unavailable';
            latestStatus = {
              ...report,
              daemon: { running: false, errorCode },
            };
            if (daemonState !== 'starting') {
              daemonState = 'error';
              lastError = errorCode;
            }
          }
        } else {
          latestStatus = report;
        }
      } else {
        lastError = report?.errorCode || 'bridge_unavailable';
      }
    } finally {
      if (!stopped && expectedGen === generation) {
        inFlightRefreshes = Math.max(0, inFlightRefreshes - 1);
        if (inFlightRefreshes === 0) {
          loading = false;
        }
      }
    }
    return sanitizedView();
  }

  async function applySettingsAndSync(myGen) {
    abortInFlightProbes();
    await stopActiveDaemon();
    if (stopped || myGen !== generation) return;

    lastError = null;
    if (!settings.enabled) {
      daemonState = 'disabled';
      latestStatus = null;
      return;
    }

    const paths = currentPaths();
    // Register handle synchronously BEFORE awaiting readyPromise so deactivate()
    // or a concurrent settings change can cancel startup immediately.
    const handle = startDaemon({
      userDataDir: paths.userDataDir,
      stateDir: paths.stateDir,
      allowMutatingRpc: settings.allowMutatingRpc,
    });
    activeDaemonHandle = handle;
    daemonState = 'starting';

    const ready = await handle.readyPromise;
    if (stopped || myGen !== generation || activeDaemonHandle !== handle) {
      if (activeDaemonHandle === handle) activeDaemonHandle = null;
      await stopHandleOnce(handle);
      return;
    }

    if (ready?.ok === true && ready?.ready === true) {
      daemonState = 'running';
      lastError = null;
      if (handle.closedPromise && typeof handle.closedPromise.then === 'function') {
        void handle.closedPromise.then(() => {
          if (
            stopped ||
            myGen !== generation ||
            activeDaemonHandle !== handle ||
            stoppedHandles.has(handle)
          ) {
            return;
          }
          activeDaemonHandle = null;
          daemonState = 'error';
          lastError = 'bridge_unavailable';
          invalidateLatestDaemonStatus('bridge_unavailable');
        });
      }
      await refreshDiagnostics(myGen);
    } else {
      daemonState = 'error';
      lastError = ready?.errorCode || 'bridge_unavailable';
      if (activeDaemonHandle === handle) activeDaemonHandle = null;
      await stopHandleOnce(handle);
    }
  }

  async function readNormalizedSettings() {
    try {
      const raw = await orca.settings.get();
      return normalizeSettings(raw, { readFailed: false });
    } catch {
      return normalizeSettings(null, { readFailed: true });
    }
  }

  async function onSettingsChanged() {
    if (stopped) return;
    const myGen = ++generation;
    inFlightRefreshes = 0;
    loading = false;
    abortInFlightProbes();
    await stopActiveDaemon();
    if (stopped || myGen !== generation) return;
    const next = await readNormalizedSettings();
    if (stopped || myGen !== generation) return;
    settings = next;
    await applySettingsAndSync(myGen);
  }

  async function start() {
    const myGen = ++generation;
    settings = await readNormalizedSettings();
    if (stopped || myGen !== generation) return;

    disposables.push(
      orca.commands.register('hostBridge.refreshStatus', () => refreshDiagnostics(generation)),
    );
    disposables.push(orca.settings.onDidChange(() => onSettingsChanged()));

    await applySettingsAndSync(myGen);
  }

  async function deactivate() {
    if (stopped) return;
    stopped = true;
    generation += 1;
    inFlightRefreshes = 0;
    loading = false;
    for (const d of disposables.splice(0)) {
      d?.dispose?.();
    }
    abortInFlightProbes();
    await stopActiveDaemon();
  }

  return { start, deactivate, getState: sanitizedView };
}

export const createController = createBridgeController;
