/**
 * Quota Bar sub-controller inside the unified `orca-bar` Orca Desktop plugin.
 * Zero external dependencies (pure Node ESM).
 *
 * @typedef {{ dispose(): void }} Disposable
 * @typedef {{
 *   commands: { register(id: string, handler: (args?: unknown, ctx?: unknown) => unknown): Disposable },
 *   settings: { get(key?: string): Promise<Record<string, unknown> | unknown>, onDidChange(cb: (change: { key: string }) => void): Disposable },
 *   host: { has(method: string): boolean, call(method: string, params: Record<string, unknown>): Promise<unknown> },
 *   log(message: string): void,
 * }} OrcaWorkerApi
 */

import { execFile } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import {
  EMPTY,
  ITEM_IDS,
  MODE_PRIORITY,
  PLUGIN_ROOT,
  PROBE_MAX_BUFFER,
  PROBE_TIMEOUT_MS,
  buildCollectArgs,
  composeEphemeralAg,
  getE2bSignalDir,
  hasAnyEnabled,
  normalizeSettings,
  resolveProbeBinary,
} from './quota-config.mjs';

export { resolveProbeBinary };

const E2B_SIGNAL_FILENAME = 'e2b-build-signal';
const E2B_SIGNAL_DEBOUNCE_MS = 500;

/**
 * Create a testable quota-bar controller bound to a scoped Orca worker API.
 *
 * @param {OrcaWorkerApi} orca
 * @param {{
 *   pluginRoot?: string,
 *   probeBin?: string,
 *   platform?: string,
 *   homedir?: string,
 *   env?: NodeJS.ProcessEnv,
 *   watchImpl?: typeof fs.watch,
 *   statImpl?: typeof fs.statSync,
 *   dirExistsImpl?: (dir: string) => boolean,
 *   setTimeoutImpl?: typeof setTimeout,
 *   clearTimeoutImpl?: typeof clearTimeout,
 *   execFileImpl?: typeof execFile,
 *   setIntervalImpl?: typeof setInterval,
 *   clearIntervalImpl?: typeof clearInterval,
 * }} [deps]
 */
export function createQuotaBarController(orca, deps = {}) {
  const pluginRoot = deps.pluginRoot ?? PLUGIN_ROOT;
  const platform = deps.platform ?? process.platform;
  const homedir = deps.homedir ?? os.homedir();
  const env = deps.env ?? process.env;
  const probeBin = deps.probeBin ?? resolveProbeBinary(pluginRoot, { platform, homedir });
  const watchImpl = deps.watchImpl ?? fs.watch;
  const statImpl = deps.statImpl ?? fs.statSync;
  const dirExistsImpl = deps.dirExistsImpl ?? (dir => {
    try { return fs.lstatSync(dir).isDirectory(); } catch { return false; }
  });
  const modelWatchers = new Map();
  let modelTimer = null;
  const setTimeoutImpl = deps.setTimeoutImpl ?? setTimeout;
  const clearTimeoutImpl = deps.clearTimeoutImpl ?? clearTimeout;
  const cacheDir = platform === 'darwin'
    ? path.join(homedir, 'Library', 'Application Support', 'orca', 'plugins-data', 'quota-bar')
    : path.join(env.XDG_CACHE_HOME || path.join(homedir, '.cache'), 'orca-quota-bar');
  const cacheFile = path.join(cacheDir, 'cache-v1.json');
  const e2bSignalDir = getE2bSignalDir({ platform, homedir, env });
  /** @type {string | null} */
  let ownCacheWriteId = null;
  const telemetryFile = path.join(cacheDir, 'telemetry-snapshot-v1.json');
  let profileWatcher = null, sessionAbort = null, nextSession = null;
  let profileTimer = null, telemetryTimer = null, ownTelemetryWriteId = null, sessionRevision = 0;
  let cacheWatcher = null;
  let watchDebounceTimer = null;
  let e2bSignalWatcher = null;
  let e2bSignalTimer = null;
  let pendingE2bSignal = false;
  let popoverSessionActive = false;
  // Clicks must not be coalesced: two rapid toggles must both reach the native host.
  const pendingOpens = new Set();
  const execFileImpl = deps.execFileImpl ?? execFile;
  const setIntervalImpl = deps.setIntervalImpl ?? setInterval;
  const clearIntervalImpl = deps.clearIntervalImpl ?? clearInterval;

  let settings = normalizeSettings(null);
  let timer = null;
  let running = false;
  /** @type {null | 'cached' | 'models' | 'normal' | 'e2bSignal' | 'force'} */
  let queuedMode = null;
  let queuedCacheSync = false;
  /** @type {AbortController | null} */
  let activeAbort = null;
  let disposed = false;
  /** @type {{ scopeKey: string | null, displayMode: string, warn: number, danger: number, quotaText: string, quotaTooltip: string, quotaTone: string } | null} */
  let agEphemeral = null;
  /** @type {Disposable[]} */
  const disposables = [];

  function cacheFileIdentity(file = cacheFile) {
    try {
      const st = statImpl(file, { bigint: true });
      const sec = st.mtimeNs / 1_000_000_000n;
      const nsec = st.mtimeNs % 1_000_000_000n;
      return `${st.dev}:${st.ino}:${sec}:${nsec}:${st.size}`;
    } catch {
      return null;
    }
  }

  function onCacheDebounce() {
    watchDebounceTimer = null;
    if (disposed) return;
    // The rename can precede stdout. Wait for the receipt before classifying this event.
    if (running) {
      watchDebounceTimer = setTimeoutImpl(onCacheDebounce, 350);
      return;
    }
    const id = cacheFileIdentity();
    if (id !== null && ownCacheWriteId !== null && id === ownCacheWriteId) return;
    trigger({ cachedOnly: true });
  }

  function clearE2bSignalWatcher() {
    if (e2bSignalTimer !== null) clearTimeoutImpl(e2bSignalTimer);
    e2bSignalTimer = null;
    e2bSignalWatcher?.close();
    e2bSignalWatcher = null;
  }

  function ensureE2bSignalWatcher() {
    if (disposed || !settings.showE2b) {
      pendingE2bSignal = false;
      clearE2bSignalWatcher();
      return;
    }
    if (e2bSignalWatcher !== null) return;
    try {
      const watcher = watchImpl(e2bSignalDir, (_event, file) => {
        if (disposed || !settings.showE2b) return;
        if (file != null && String(file) !== E2B_SIGNAL_FILENAME) return;
        if (e2bSignalTimer !== null) clearTimeoutImpl(e2bSignalTimer);
        e2bSignalTimer = setTimeoutImpl(() => {
          e2bSignalTimer = null;
          if (!disposed && settings.showE2b) {
            trigger({ e2bBypassTtl: true });
          }
        }, E2B_SIGNAL_DEBOUNCE_MS);
      });
      e2bSignalWatcher = watcher;
      watcher.unref?.();
      watcher.on?.('error', () => {
        if (e2bSignalWatcher === watcher) {
          watcher.close();
          e2bSignalWatcher = null;
        }
      });
    } catch {
      // Cache directory may not exist yet; retried on future collections / setting changes.
      e2bSignalWatcher = null;
    }
  }

  // Focus changes use a separate single-flight lane. Never let its cached quota
  // envelopes overwrite the other three items or their ephemeral diagnostics.
  function runRefreshSession() {
    if (disposed || !settings.showSession) return;
    if (sessionAbort) {
      nextSession = true;
      return;
    }
    const ac = new AbortController();
    sessionAbort = ac;
    const ticket = ++sessionRevision;
    const done = async (error, stdout) => {
      try {
        if (disposed || error || !settings.showSession) return;
        const result = JSON.parse(String(stdout));
        const item = result.items?.session;
        if (ticket === sessionRevision && nextSession === null && typeof item?.text === 'string') {
          if (typeof result.telemetry_write_id === 'string' && result.telemetry_write_id !== '') {
            ownTelemetryWriteId = result.telemetry_write_id;
          }
          await pushStatusUpdate('session', item);
        }
      } catch { /* malformed or stale responses are never logged */ }
      finally {
        if (sessionAbort === ac) sessionAbort = null;
        const again = nextSession;
        nextSession = null;
        if (again) runRefreshSession();
      }
    };
    try {
      execFileImpl(probeBin, ['refresh-session'],
        { timeout: 5000, maxBuffer: PROBE_MAX_BUFFER, signal: ac.signal, windowsHide: true }, done);
    } catch (error) { void done(error); }
  }

  function onTelemetryDebounce() {
    telemetryTimer = null;
    if (disposed || (!settings.showSession && !settings.showOpenCode)) return;
    if (running || sessionAbort) {
      telemetryTimer = setTimeoutImpl(onTelemetryDebounce, 350);
      return;
    }
    const id = cacheFileIdentity(telemetryFile);
    if (id === null || id !== ownTelemetryWriteId) trigger({ cachedOnly: true });
  }

  function watchProfile() {
    if (disposed || !settings.showSession) {
      profileWatcher?.close();
      profileWatcher = null;
      sessionAbort?.abort();
      nextSession = null;
      if (profileTimer !== null) clearTimeoutImpl(profileTimer);
      profileTimer = null;
      if (disposed || !settings.showOpenCode) {
        if (telemetryTimer !== null) clearTimeoutImpl(telemetryTimer);
        telemetryTimer = null;
      }
      return;
    }
    if (profileWatcher || platform !== 'darwin') return;
    try {
      const dir = path.join(homedir, 'Library', 'Application Support', 'orca', 'profiles', 'local-default');
      const watcher = watchImpl(dir, (_event, file) => {
        if (disposed || !settings.showSession || !/^profile-state\.db(?:-wal)?$/.test(String(file))) return;
        sessionRevision++;
        if (profileTimer !== null) clearTimeoutImpl(profileTimer);
        profileTimer = setTimeoutImpl(() => { profileTimer = null; runRefreshSession(); }, 400);
      });
      profileWatcher = watcher;
      watcher.unref?.();
      watcher.on?.('error', () => {
        if (profileWatcher === watcher) { watcher.close(); profileWatcher = null; }
      });
    } catch { /* Retry once the profile exists. */ }
  }

  function clearModelWatchers() {
    if (modelTimer !== null) clearTimeoutImpl(modelTimer);
    modelTimer = null;
    for (const watcher of modelWatchers.values()) watcher.close();
    modelWatchers.clear();
  }

  function ensureModelWatchers() {
    if (disposed || platform !== 'darwin' || !settings.showAntigravityModelTag) {
      clearModelWatchers();
      return;
    }
    const raw = env.AGY_DATA_DIR?.trim() || '~/.gemini/antigravity-cli';
    const agy = raw === '~' ? homedir : raw.startsWith('~/') ? path.join(homedir, raw.slice(2)) : raw;
    const dirs = new Set([
      path.join(homedir, 'Library', 'Application Support', 'orca', 'agy-sessions'),
      path.join(agy, 'conversations'),
    ]);
    if (path.basename(agy) === 'antigravity-cli') {
      dirs.add(path.join(path.dirname(agy), 'antigravity', 'conversations'));
    }
    for (const dir of dirs) {
      if (!dirExistsImpl(dir)) {
        modelWatchers.get(dir)?.close();
        modelWatchers.delete(dir);
        continue;
      }
      if (modelWatchers.has(dir)) continue;
      try {
        const watcher = watchImpl(dir, { recursive: true }, (_event, file) => {
          if (disposed || !settings.showAntigravityModelTag || !/\.db(?:-wal)?$/.test(String(file))) return;
          if (modelTimer !== null) clearTimeoutImpl(modelTimer);
          modelTimer = setTimeoutImpl(() => {
            modelTimer = null;
            if (settings.showAntigravityModelTag) trigger({ modelsOnly: true });
          }, 800);
        });
        modelWatchers.set(dir, watcher);
        watcher.unref?.();
        watcher.on?.('error', () => {
          if (modelWatchers.get(dir) === watcher) {
            watcher.close();
            modelWatchers.delete(dir);
          }
        });
      } catch { /* New or replaced source directories are retried on the next collection. */ }
    }
  }

  function ensureCacheWatcher() {
    watchProfile();
    ensureModelWatchers();
    ensureE2bSignalWatcher();
    if (disposed || cacheWatcher !== null) return;
    try {
      const watcher = watchImpl(cacheDir, (_event, file) => {
        if (
          !disposed &&
          (settings.showSession || settings.showOpenCode) &&
          String(file) === 'telemetry-snapshot-v1.json'
        ) {
          if (telemetryTimer !== null) clearTimeoutImpl(telemetryTimer);
          telemetryTimer = setTimeoutImpl(onTelemetryDebounce, 350);
          return;
        }
        if (disposed || (file != null && String(file) !== 'cache-v1.json')) return;
        if (watchDebounceTimer !== null) clearTimeoutImpl(watchDebounceTimer);
        watchDebounceTimer = setTimeoutImpl(onCacheDebounce, 350);
      });
      cacheWatcher = watcher;
      watcher.unref?.();
      watcher.on?.('error', () => {
        if (cacheWatcher === watcher) {
          watcher.close();
          cacheWatcher = null;
        }
      });
    } catch {
      // The first successful collection creates the cache directory. Retry then.
      cacheWatcher = null;
    }
  }

  function openPopover(provider) {
    if (disposed) return;
    ensureCacheWatcher();
    const ac = new AbortController();
    pendingOpens.add(ac);
    popoverSessionActive = true;
    const args = ['popover-open', '--provider', provider, ...buildCollectArgs(settings, 'normal').slice(1)];
    const complete = (err) => {
      if (disposed) return;
      pendingOpens.delete(ac);
      if (err?.code === 2 && platform !== 'darwin') {
        trigger({ forceRefresh: true });
      } else if (err && !ac.signal.aborted) {
        orca.log('[warn] quota-bar window unavailable');
      }
    };
    try {
      execFileImpl(probeBin, args, { timeout: 4_000, signal: ac.signal, windowsHide: true }, complete);
    } catch (err) {
      complete(err);
    }
  }

  function resetTimer() {
    if (timer !== null) {
      clearIntervalImpl(timer);
      timer = null;
    }
    if (disposed) return;
    timer = setIntervalImpl(() => {
      if (pendingE2bSignal && settings.showE2b) {
        trigger({ e2bBypassTtl: true });
      } else {
        trigger({ forceRefresh: false, cachedOnly: false });
      }
    }, settings.refreshIntervalSec * 1000);
  }

  async function pushStatusUpdate(id, payload) {
    if (disposed || !orca?.host || !orca.host.has('statusBar.update')) return;
    try {
      await orca.host.call('statusBar.update', {
        id,
        text: payload.text,
        tone: payload.tone,
        tooltip: payload.tooltip,
        visible: payload.visible,
      });
    } catch {
      // Host may be shutting down or rate-limiting; never crash worker loop.
    }
  }

  async function hideAllItems() {
    for (const id of ITEM_IDS) {
      await pushStatusUpdate(id, {
        text: EMPTY[id],
        tone: 'neutral',
        tooltip: 'Quota Bar (hidden)',
        visible: false,
      });
    }
  }

  async function handleMissingBinary() {
    if (disposed) return;
    orca.log('[warn] quota-bar-probe binary not found');
    const enabledMap = {
      antigravity: settings.showAntigravity || settings.showAntigravityModelTag,
      codex: settings.showCodex,
      kiro: settings.showKiro,
      opencode: settings.showOpenCode,
      e2b: settings.showE2b,
      session: settings.showSession,
    };
    let warnedFirst = false;
    for (const id of ITEM_IDS) {
      const visible = enabledMap[id];
      if (visible && !warnedFirst) {
        warnedFirst = true;
        await pushStatusUpdate(id, {
          text: '\ue900 build needed',
          tone: 'warning',
          tooltip: 'quota-bar-probe not found. Run make install-orca-bar in mochan-skills.',
          visible: true,
        });
      } else {
        await pushStatusUpdate(id, {
          text: EMPTY[id],
          tone: 'neutral',
          tooltip: 'quota-bar-probe not found.',
          visible,
        });
      }
    }
  }

  function execProbe(mode) {
    const args = buildCollectArgs(settings, mode);
    const ac = new AbortController();
    activeAbort = ac;

    return new Promise((resolve) => {
      try {
        execFileImpl(
          probeBin,
          args,
          {
            timeout: PROBE_TIMEOUT_MS,
            maxBuffer: PROBE_MAX_BUFFER,
            signal: ac.signal,
            windowsHide: true,
          },
          (err, stdout) => {
            if (activeAbort === ac) {
              activeAbort = null;
            }
            resolve({ err, stdout: typeof stdout === 'string' ? stdout : String(stdout ?? '') });
          },
        );
      } catch (err) {
        if (activeAbort === ac) {
          activeAbort = null;
        }
        resolve({ err, stdout: '' });
      }
    });
  }

  async function runSingleFlight(initialMode) {
    running = true;
    /** @type {null | 'cached' | 'models' | 'normal' | 'e2bSignal' | 'force'} */
    let currentMode = initialMode;
    let syncQuotaItems = false;

    try {
      while (currentMode !== null && !disposed) {
        if (!hasAnyEnabled(settings)) {
          await hideAllItems();
        } else {
          const initialRevision = sessionRevision;
          // Re-evaluate after every earlier host await; a WAL event may already
          // have completed a newer single-item update by the time we get to it.
          const sessionFresh = () => initialRevision === sessionRevision && sessionAbort === null;
          const { err, stdout } = await execProbe(currentMode);
          if (disposed) break;

          if (err) {
            if (err.code === 'ENOENT') {
              await handleMissingBinary();
            } else if (err.name !== 'AbortError' && err.code !== 'ABORT_ERR') {
              orca.log('[warn] quota-bar-probe execution failed');
            }
          } else {
            ensureCacheWatcher();
            let parsed = null;
            try {
              parsed = JSON.parse(stdout);
            } catch {
              orca.log('[warn] quota-bar-probe returned invalid JSON');
            }
            if (parsed && parsed.items && typeof parsed.items === 'object') {
              if (currentMode === 'e2bSignal') {
                pendingE2bSignal = settings.showE2b && parsed.e2b_skipped_asleep === true;
              } else if (currentMode === 'force') {
                pendingE2bSignal = false;
              }
              // Only the probe can attest its own write under lock. A no-op keeps the prior receipt.
              const mayWrite = currentMode !== 'cached' && currentMode !== 'models';
              if (mayWrite && typeof parsed.cache_write_id === 'string' && parsed.cache_write_id !== '') {
                ownCacheWriteId = parsed.cache_write_id;
              }
              if (mayWrite) {
                agEphemeral =
                  settings.showAntigravity &&
                  parsed.ag_ephemeral_degraded === true &&
                  typeof parsed.ag_quota_text === 'string' &&
                  typeof parsed.ag_quota_tooltip === 'string'
                    ? {
                        scopeKey: typeof parsed.ag_scope_key === 'string' ? parsed.ag_scope_key : null,
                        displayMode: settings.displayMode,
                        warn: settings.warningRemainingPct,
                        danger: settings.dangerRemainingPct,
                        quotaText: parsed.ag_quota_text,
                        quotaTooltip: parsed.ag_quota_tooltip,
                        quotaTone: typeof parsed.ag_quota_tone === 'string' ? parsed.ag_quota_tone : 'neutral',
                      }
                    : null;
              } else if (
                agEphemeral !== null &&
                (!settings.showAntigravity ||
                  (typeof parsed.ag_scope_key === 'string' ? parsed.ag_scope_key : null) !== agEphemeral.scopeKey ||
                  settings.displayMode !== agEphemeral.displayMode ||
                  settings.warningRemainingPct !== agEphemeral.warn ||
                  settings.dangerRemainingPct !== agEphemeral.danger)
              ) {
                agEphemeral = null;
              }
              for (const id of ITEM_IDS) {
                // Model-only filesystem events must not overwrite the other 4 items.
                if (currentMode === 'models' && !syncQuotaItems && id !== 'antigravity') continue;
                let item = parsed.items[id];
                if (id === 'antigravity' && !mayWrite && agEphemeral !== null && item && typeof item === 'object') {
                  item = composeEphemeralAg(agEphemeral, parsed, settings.showAntigravityModelTag);
                }
                if (item && typeof item === 'object' && typeof item.text === 'string') {
                  if (id === 'session' && !sessionFresh()) continue;
                  if (
                    (id === 'session' || id === 'opencode') &&
                    sessionFresh() &&
                    mayWrite &&
                    typeof parsed.telemetry_write_id === 'string' &&
                    parsed.telemetry_write_id !== ''
                  ) {
                    ownTelemetryWriteId = parsed.telemetry_write_id;
                  }
                  await pushStatusUpdate(id, item);
                }
              }
            }
          }
        }

        if (disposed) break;
        currentMode = queuedMode;
        syncQuotaItems = queuedCacheSync;
        queuedCacheSync = false;
        queuedMode = null;
      }
    } finally {
      running = false;
      activeAbort = null;
    }
  }

  function promoteQueued(nextMode) {
    // A model scan also returns the quota cache. Render it if settings changed mid-flight.
    if (nextMode === 'cached') queuedCacheSync = true;
    if (queuedMode === null || MODE_PRIORITY[nextMode] > MODE_PRIORITY[queuedMode]) {
      queuedMode = nextMode;
    }
  }

  function trigger(opts = {}) {
    if (disposed) return;
    /** @type {'cached' | 'models' | 'normal' | 'e2bSignal' | 'force'} */
    const mode = opts.forceRefresh
      ? 'force'
      : opts.e2bBypassTtl
        ? 'e2bSignal'
        : opts.modelsOnly
          ? 'models'
          : opts.cachedOnly
            ? 'cached'
            : 'normal';

    if (running) {
      if (mode === 'normal') {
        // Drop overlapping background ticks without queueing.
        return;
      }
      promoteQueued(mode);
      return;
    }

    void runSingleFlight(mode);
  }

  async function onSettingsChanged(_change) {
    if (disposed) return;
    try {
      const raw = await orca.settings.get();
      if (disposed) return;
      settings = normalizeSettings(raw);
    } catch {
      return;
    }
    resetTimer();
    watchProfile();
    ensureModelWatchers();
    ensureE2bSignalWatcher();
    if (!hasAnyEnabled(settings)) {
      if (!running) {
        void hideAllItems();
      } else {
        promoteQueued('cached');
      }
      return;
    }
    trigger({ forceRefresh: false, cachedOnly: true });
  }

  async function start() {
    disposed = false;
    try {
      const raw = await orca.settings.get();
      settings = normalizeSettings(raw);
    } catch {
      settings = normalizeSettings(null);
    }
    if (disposed) return;

    const cmdDisp = orca.commands.register('quotaBar.refresh', () => {
      trigger({ forceRefresh: true, cachedOnly: false });
    });
    disposables.push(cmdDisp);
    for (const name of ['Antigravity', 'Models', 'Codex', 'Kiro', 'OpenCode', 'E2b', 'Session']) {
      disposables.push(orca.commands.register('quotaBar.open' + name, () => openPopover(name.toLowerCase())));
    }

    const settingsDisp = orca.settings.onDidChange((change) => {
      void onSettingsChanged(change);
    });
    disposables.push(settingsDisp);

    resetTimer();
    ensureCacheWatcher();
    // Kick off first probe asynchronously so activate() resolves immediately without blocking host.
    trigger({ forceRefresh: false, cachedOnly: false });
  }

  function deactivate() {
    disposed = true;
    agEphemeral = null;
    pendingE2bSignal = false;
    watchProfile();
    clearModelWatchers();
    clearE2bSignalWatcher();
    queuedCacheSync = false;
    queuedMode = null;
    if (timer !== null) {
      clearIntervalImpl(timer);
      timer = null;
    }
    if (activeAbort !== null) {
      activeAbort.abort();
      activeAbort = null;
    }
    if (watchDebounceTimer !== null) clearTimeoutImpl(watchDebounceTimer);
    watchDebounceTimer = null;
    cacheWatcher?.close();
    cacheWatcher = null;
    for (const ac of pendingOpens) ac.abort();
    pendingOpens.clear();
    if (popoverSessionActive && platform === 'darwin') {
      popoverSessionActive = false;
      try {
        execFileImpl(probeBin, ['popover-close'], { timeout: 1_500, windowsHide: true }, () => {});
      } catch {
        // Teardown must also succeed if the binary was removed or replaced.
      }
    }
    popoverSessionActive = false;
    while (disposables.length > 0) {
      const d = disposables.pop();
      try {
        d?.dispose();
      } catch {
        // Ignore host dispose errors during teardown.
      }
    }
  }

  return {
    start,
    trigger,
    onSettingsChanged,
    deactivate,
  };
}
