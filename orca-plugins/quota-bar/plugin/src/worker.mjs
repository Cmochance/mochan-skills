/**
 * Orca Desktop trusted-worker entry for the `quota-bar` status bar plugin.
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
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const PLUGIN_ROOT = path.resolve(__dirname, '..');

const PROBE_TIMEOUT_MS = 25_000;
const PROBE_MAX_BUFFER = 256 * 1024;
const ITEM_IDS = ['antigravity', 'codex', 'kiro', 'opencode', 'session'];
const EMPTY = {
  antigravity: '\ue900 --/-- · --/--',
  codex: '\ue901 --/--',
  kiro: '\ue902 --',
  opencode: '\ue903 --',
  session: '◎ -- · --',
};

const MODE_PRIORITY = {
  cached: 1,
  models: 2,
  normal: 3,
  force: 4,
};

function defaultIsExecutable(candidate) {
  try {
    const st = fs.statSync(candidate);
    if (!st.isFile()) return false;
    fs.accessSync(candidate, fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

/**
 * Locate `quota-bar-probe`:
 * 1. `<pluginRoot>/../bin/quota-bar-probe` (worktree / source tree build)
 * 2. `~/.local/bin/quota-bar-probe` (`make install-quota-bar` symlink)
 * 3. `'quota-bar-probe'` on PATH
 *
 * @param {string} [pluginRoot]
 * @param {{ homedir?: string, platform?: string, isExecutable?: (p: string) => boolean }} [deps]
 */
export function resolveProbeBinary(pluginRoot = PLUGIN_ROOT, deps = {}) {
  const platform = deps.platform ?? process.platform;
  const exeName = platform === 'win32' ? 'quota-bar-probe.exe' : 'quota-bar-probe';
  const homedir = deps.homedir ?? os.homedir();
  const isExecutable = deps.isExecutable ?? defaultIsExecutable;

  const localCandidate = path.resolve(pluginRoot, '..', 'bin', exeName);
  if (isExecutable(localCandidate)) {
    return localCandidate;
  }

  const userBinCandidate = path.join(homedir, '.local', 'bin', exeName);
  if (isExecutable(userBinCandidate)) {
    return userBinCandidate;
  }

  return exeName;
}

function clampInt(raw, fallback, min, max) {
  const n = Number(raw);
  if (!Number.isFinite(n)) return fallback;
  return Math.min(max, Math.max(min, Math.trunc(n)));
}

function normalizeSettings(raw) {
  const obj = raw && typeof raw === 'object' ? raw : {};
  const displayMode = obj.displayMode === 'used' ? 'used' : 'remaining';
  const refreshIntervalSec = clampInt(obj.refreshIntervalSec, 120, 30, 900);
  const showAntigravity = obj.showAntigravity !== false;
  const showCodex = obj.showCodex !== false;
  const showKiro = obj.showKiro !== false;
  const warningRemainingPct = clampInt(obj.warningRemainingPct, 20, 1, 99);
  const dangerRemainingPct = clampInt(obj.dangerRemainingPct, 5, 0, warningRemainingPct);
  return {
    displayMode,
    refreshIntervalSec,
    showAntigravity,
    showAntigravityModelTag: obj.showAntigravityModelTag !== false,
    showCodex,
    showKiro,
    showOpenCode: obj.showOpenCode !== false,
    showSession: obj.showSession !== false,
    warningRemainingPct,
    dangerRemainingPct,
  };
}

function buildCollectArgs(cfg, mode) {
  const args = [
    'collect',
    '--display',
    cfg.displayMode,
    '--warn-remaining-pct',
    String(cfg.warningRemainingPct),
    '--danger-remaining-pct',
    String(cfg.dangerRemainingPct),
    '--enable-agy',
    cfg.showAntigravity ? 'true' : 'false',
    '--enable-agy-model',
    cfg.showAntigravityModelTag ? 'true' : 'false',
    '--enable-codex',
    cfg.showCodex ? 'true' : 'false',
    '--enable-kiro',
    cfg.showKiro ? 'true' : 'false',
    '--enable-opencode',
    cfg.showOpenCode ? 'true' : 'false',
    '--enable-session',
    cfg.showSession ? 'true' : 'false',
  ];
  if (mode === 'force') {
    args.push('--force-refresh');
  } else if (mode === 'models') {
    args.push('--models-only');
  } else if (mode === 'cached') {
    args.push('--cached-only');
  }
  return args;
}

function hasAnyEnabled(cfg) {
  return cfg.showAntigravity || cfg.showAntigravityModelTag || cfg.showCodex || cfg.showKiro || cfg.showOpenCode || cfg.showSession;
}

function truncateChars(str, maxChars) {
  const chars = [...String(str ?? '')];
  return (chars.length > maxChars ? chars.slice(0, maxChars).join('') : chars.join('')).trim();
}

function composeEphemeralAg(ephemeral, parsed, showModelTag) {
  const badge = showModelTag && typeof parsed.ag_model_badge === 'string' && parsed.ag_model_badge ? parsed.ag_model_badge : null;
  const mtip = badge && typeof parsed.ag_model_tooltip === 'string' && parsed.ag_model_tooltip ? parsed.ag_model_tooltip : null;
  return {
    text: truncateChars(badge ? `\ue900 ${ephemeral.quotaText} · ${badge}` : `\ue900 ${ephemeral.quotaText}`, 64),
    tooltip: truncateChars(mtip ? `${ephemeral.quotaTooltip} | ${mtip}` : ephemeral.quotaTooltip, 256),
    tone: ephemeral.quotaTone,
    visible: true,
  };
}

/**
 * Create a testable quota-bar controller bound to an Orca worker API.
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
  /** @type {string | null} */
  let ownCacheWriteId = null;
  const telemetryFile = path.join(cacheDir,'telemetry-snapshot-v1.json');
  let profileWatcher = null, sessionAbort = null, nextSession = null;
  let profileTimer = null, telemetryTimer = null, ownTelemetryWriteId = null, sessionRevision = 0;
  let cacheWatcher = null;
  let watchDebounceTimer = null;
  let popoverSessionActive = false;
  // Clicks must not be coalesced: two rapid toggles must both reach the native host.
  const pendingOpens = new Set();
  const execFileImpl = deps.execFileImpl ?? execFile;
  const setIntervalImpl = deps.setIntervalImpl ?? setInterval;
  const clearIntervalImpl = deps.clearIntervalImpl ?? clearInterval;

  let settings = normalizeSettings(null);
  let timer = null;
  let running = false;
  /** @type {null | 'cached' | 'models' | 'normal' | 'force'} */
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
      const watcher = watchImpl(dir, (_event,file) => {
        if (disposed || !settings.showSession || !/^profile-state\.db(?:-wal)?$/.test(String(file))) return;
        sessionRevision++;
        if (profileTimer !== null) clearTimeoutImpl(profileTimer);
        profileTimer = setTimeoutImpl(() => {profileTimer = null;runRefreshSession();},400);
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
      trigger({ forceRefresh: false, cachedOnly: false });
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
          tooltip: 'quota-bar-probe not found. Run make install-quota-bar in mochan-skills.',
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
    /** @type {null | 'cached' | 'models' | 'normal' | 'force'} */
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
    /** @type {'cached' | 'models' | 'normal' | 'force'} */
    const mode = opts.forceRefresh ? 'force' : opts.modelsOnly ? 'models' : opts.cachedOnly ? 'cached' : 'normal';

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
    for (const name of ['Antigravity', 'Models', 'Codex', 'Kiro', 'OpenCode', 'Session']) {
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
    watchProfile();
    clearModelWatchers();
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

/** @type {ReturnType<typeof createQuotaBarController> | null} */
let activeController = null;

/**
 * Orca Desktop plugin worker activation entrypoint (must be default export).
 * @param {OrcaWorkerApi} orca
 */
export default async function activate(orca) {
  if (activeController !== null) {
    deactivate();
  }
  activeController = createQuotaBarController(orca);
  await activeController.start();
}

export function deactivate() {
  if (activeController !== null) {
    activeController.deactivate();
    activeController = null;
  }
}
