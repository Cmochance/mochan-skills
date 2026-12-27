import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

export const PLUGIN_ROOT = path.resolve(__dirname, '..');
export const PROBE_TIMEOUT_MS = 33_000;
export const PROBE_MAX_BUFFER = 256 * 1024;
/**
 * Master feature switch for the Kiro quota status-bar provider.
 * Dormant (`false`) by default: Kiro code remains intact and tested in `quota-bar-probe`,
 * while `mochan-bar` neither registers Kiro UI items nor triggers Kiro background I/O.
 * To re-enable:
 * 1. Set `KIRO_PROVIDER_ENABLED = true`;
 * 2. Restore `showKiro: 'showKiro'` in `QUOTA_SETTINGS_MAP` (`src/worker.mjs`);
 * 3. Restore the 3 Kiro entries (`quotaBar.openKiro`, `kiro` statusBarItem, `showKiro` setting) in `orca-plugin.json`;
 * 4. Restore `enable_kiro: true` in `run_collect_cmd` (`quota-bar/rust/src/cli.rs`) or pass `--enable-kiro` explicitly to `refresh-session` in `src/quota-worker.mjs`.
 */
export const KIRO_PROVIDER_ENABLED = false;
export const ITEM_IDS = Object.freeze(
  KIRO_PROVIDER_ENABLED
    ? ['antigravity', 'codex', 'kiro', 'opencode', 'e2b', 'session']
    : ['antigravity', 'codex', 'opencode', 'e2b', 'session'],
);
export const POPOVER_PROVIDER_NAMES = Object.freeze(
  KIRO_PROVIDER_ENABLED
    ? ['Antigravity', 'Models', 'Codex', 'Kiro', 'OpenCode', 'E2b', 'Session']
    : ['Antigravity', 'Models', 'Codex', 'OpenCode', 'E2b', 'Session'],
);
export const EMPTY = {
  antigravity: '\ue900 --/-- · --/--',
  codex: '\ue901 --/--',
  kiro: '\ue902 --',
  opencode: '\ue903 --',
  e2b: '\ue904 --',
  session: '-- · --',
};

export const MODE_PRIORITY = {
  cached: 1,
  models: 2,
  normal: 3,
  e2bSignal: 4,
  force: 5,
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
 * 1. `<pluginRoot>/../../quota-bar/bin/quota-bar-probe` (worktree / source tree build)
 * 2. `~/.local/bin/quota-bar-probe` (`make install-mochan-bar` symlink)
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

  const localCandidate = path.resolve(pluginRoot, '..', '..', 'quota-bar', 'bin', exeName);
  if (isExecutable(localCandidate)) {
    return localCandidate;
  }

  const userBinCandidate = path.join(homedir, '.local', 'bin', exeName);
  if (isExecutable(userBinCandidate)) {
    return userBinCandidate;
  }

  return exeName;
}

function resolveXdgCacheBase(rawXdg, homedir) {
  const trimmed = typeof rawXdg === 'string' ? rawXdg.trim() : '';
  if (!trimmed) return path.join(homedir, '.cache');
  if (trimmed === '~') return homedir;
  if (trimmed.startsWith('~/')) return path.join(homedir, trimmed.slice(2));
  return trimmed;
}

export function getE2bSignalDir({ platform = process.platform, homedir = os.homedir(), env = process.env } = {}) {
  if (platform === 'darwin') {
    return path.join(homedir, 'Library', 'Application Support', 'orca', 'plugins-data', 'quota-bar');
  }
  const cacheBase = resolveXdgCacheBase(env?.XDG_CACHE_HOME, homedir);
  return path.join(cacheBase, 'orca-quota-bar');
}

function clampInt(raw, fallback, min, max) {
  const n = Number(raw);
  if (!Number.isFinite(n)) return fallback;
  return Math.min(max, Math.max(min, Math.trunc(n)));
}

export function normalizeSettings(raw, opts = {}) {
  const obj = raw && typeof raw === 'object' ? raw : {};
  const displayMode = obj.displayMode === 'used' ? 'used' : 'remaining';
  const refreshIntervalSec = clampInt(obj.refreshIntervalSec, 120, 30, 900);
  const showAntigravity = obj.showAntigravity !== false;
  const showCodex = obj.showCodex !== false;
  const kiroEnabled = opts.kiroProviderEnabled ?? KIRO_PROVIDER_ENABLED;
  const showKiro = Boolean(kiroEnabled) && obj.showKiro !== false;
  const warningRemainingPct = clampInt(obj.warningRemainingPct, 20, 1, 99);
  const dangerRemainingPct = clampInt(obj.dangerRemainingPct, 5, 0, warningRemainingPct);
  return {
    displayMode,
    refreshIntervalSec,
    showAntigravity,
    showAntigravityModelTag: obj.showAntigravityModelTag === true,
    showCodex,
    showKiro,
    showOpenCode: obj.showOpenCode !== false,
    showE2b: obj.showE2b !== false,
    showSession: obj.showSession !== false,
    warningRemainingPct,
    dangerRemainingPct,
  };
}

export function buildCollectArgs(cfg, mode) {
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
    '--enable-e2b',
    cfg.showE2b ? 'true' : 'false',
    '--enable-session',
    cfg.showSession ? 'true' : 'false',
  ];
  if (mode === 'force') {
    args.push('--force-refresh');
  } else if (mode === 'e2bSignal') {
    args.push('--e2b-bypass-ttl');
  } else if (mode === 'models') {
    args.push('--models-only');
  } else if (mode === 'cached') {
    args.push('--cached-only');
  }
  return args;
}

export function hasAnyEnabled(cfg) {
  return (
    cfg.showAntigravity ||
    cfg.showAntigravityModelTag ||
    cfg.showCodex ||
    cfg.showKiro ||
    cfg.showOpenCode ||
    cfg.showE2b ||
    cfg.showSession
  );
}

function truncateChars(str, maxChars) {
  const chars = [...String(str ?? '')];
  return (chars.length > maxChars ? chars.slice(0, maxChars).join('') : chars.join('')).trim();
}

export function composeEphemeralAg(ephemeral, parsed, showModelTag) {
  const badge =
    showModelTag && typeof parsed.ag_model_badge === 'string' && parsed.ag_model_badge
      ? parsed.ag_model_badge
      : null;
  const mtip =
    badge && typeof parsed.ag_model_tooltip === 'string' && parsed.ag_model_tooltip
      ? parsed.ag_model_tooltip
      : null;
  return {
    text: truncateChars(badge ? `\ue900 ${ephemeral.quotaText} · ${badge}` : `\ue900 ${ephemeral.quotaText}`, 64),
    tooltip: truncateChars(mtip ? `${ephemeral.quotaTooltip} | ${mtip}` : ephemeral.quotaTooltip, 256),
    tone: ephemeral.quotaTone,
    visible: true,
  };
}
