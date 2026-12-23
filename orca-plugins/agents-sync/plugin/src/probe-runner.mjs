import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

export const DEFAULT_GLOBAL_TARGETS = Object.freeze([
  '~/.agents/AGENTS.md',
  '~/.gemini/config/AGENTS.md',
  '~/.codex/AGENTS.md',
  '~/.claude/CLAUDE.md',
  '~/.config/opencode/AGENTS.md',
]);

const MAX_CONFIG_BYTES = 65_536;
const MAX_STDOUT_BYTES = 524_288;
const MAX_STDERR_BYTES = 65_536;
const ALLOWED_GLOBAL_FILES = new Set(['AGENTS.md', 'CLAUDE.md']);

export function isCleanAbsolutePath(p) {
  if (typeof p !== 'string' || p.length === 0) return false;
  if (/[\x00-\x1f\x7f\\]/.test(p)) return false;
  if (!path.isAbsolute(p)) return false;
  const parts = p.split('/');
  for (const seg of parts) {
    if (seg === '.' || seg === '..') return false;
  }
  return true;
}

export function hasSymlinkAncestorOrLeaf(absPath, lstatImpl = fs.lstatSync) {
  if (!isCleanAbsolutePath(absPath)) return true;
  const parts = absPath.split('/').filter(Boolean);
  let cur = '/';
  for (const part of parts) {
    cur = cur === '/' ? `/${part}` : `${cur}/${part}`;
    try {
      const st = lstatImpl(cur);
      if (st.isSymbolicLink()) return true;
    } catch (err) {
      if (err?.code === 'ENOENT') return false;
      return true;
    }
  }
  return false;
}

export function normalizeSettings(raw = {}) {
  const rawDebounce = Number(raw?.debounceMs);
  const debounceMs = Number.isFinite(rawDebounce)
    ? Math.max(500, Math.min(30_000, Math.round(rawDebounce)))
    : 3000;
  return {
    enabled: raw?.enabled !== false,
    debounceMs,
    curatorRecipient: typeof raw?.curatorRecipient === 'string' ? raw.curatorRecipient.trim() : '',
    showStatusBarWhenHealthy: raw?.showStatusBarWhenHealthy === true,
    configPath: typeof raw?.configPath === 'string' ? raw.configPath.trim() : '',
  };
}

function isExecutableFile(p, fsImpl) {
  try {
    fsImpl.accessSync(p, fs.constants.X_OK);
    return fsImpl.statSync(p).isFile();
  } catch {
    return false;
  }
}

export function resolvePaths(
  settings = {},
  home = os.homedir(),
  env = process.env,
  platform = process.platform,
  { fsImpl = fs } = {},
) {
  const norm = normalizeSettings(settings);
  let baseData;
  if (isCleanAbsolutePath(env.ORCA_USER_DATA_PATH || '')) {
    baseData = env.ORCA_USER_DATA_PATH;
  } else if (platform === 'darwin') {
    baseData = path.join(home, 'Library/Application Support/orca');
  } else {
    const xdg = isCleanAbsolutePath(env.XDG_DATA_HOME || '')
      ? env.XDG_DATA_HOME
      : path.join(home, '.local/share');
    baseData = path.join(xdg, 'orca');
  }
  const stateDir = path.join(baseData, 'plugins-data/agents-sync/private');
  const explicitConfigPath = norm.configPath.length > 0;
  const configPath = explicitConfigPath
    ? norm.configPath
    : path.join(home, '.config/agents-sync/config.local.json');
  const darwinAppBin = '/Applications/Orca.app/Contents/Resources/bin/orca';
  const orcaBin = isCleanAbsolutePath(env.ORCA_CLI_COMMAND || '')
    ? env.ORCA_CLI_COMMAND
    : platform === 'darwin' && isExecutableFile(darwinAppBin, fsImpl)
      ? darwinAppBin
      : 'orca';
  return {
    stateDir,
    configPath,
    explicitConfigPath,
    homeDir: home,
    orcaBin,
    curatorRecipient: norm.curatorRecipient,
    enabled: norm.enabled,
  };
}

function expandTilde(raw, homeDir) {
  if (typeof raw !== 'string' || raw.length === 0 || /[\x00-\x1f\x7f\\]/.test(raw)) return null;
  let full = raw;
  if (raw.startsWith('~/')) {
    const rest = raw.slice(2);
    if (!rest) return null;
    full = `${homeDir.replace(/\/+$/, '')}/${rest}`;
  }
  return isCleanAbsolutePath(full) ? full : null;
}

function pathsOverlap(a, b) {
  const normA = a.replace(/\/+$/, '') || '/';
  const normB = b.replace(/\/+$/, '') || '/';
  return (
    normA === normB ||
    normA.startsWith(normB === '/' ? '/' : `${normB}/`) ||
    normB.startsWith(normA === '/' ? '/' : `${normA}/`)
  );
}

function validRecipient(raw) {
  return typeof raw === 'string' && /^bot:[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(raw.trim());
}

function validRepoId(id) {
  return typeof id === 'string' && id !== 'global' && /^[a-z0-9][a-z0-9_-]{0,63}$/.test(id);
}

export function hasAdoptedLocalConfig(stateDir, fsImpl = fs) {
  if (!isCleanAbsolutePath(stateDir)) return true;
  const modePath = path.join(stateDir, 'config_mode.json');
  try {
    const st = fsImpl.lstatSync(modePath);
    if (st.isSymbolicLink() || !st.isFile() || st.size > MAX_CONFIG_BYTES) return true;
  } catch (err) {
    if (err?.code === 'ENOENT') return false;
    return true;
  }
  if (hasSymlinkAncestorOrLeaf(modePath, fsImpl.lstatSync)) return true;
  try {
    const parsed = JSON.parse(fsImpl.readFileSync(modePath, 'utf8'));
    return parsed?.adoptedLocalConfig === true;
  } catch {
    return true;
  }
}

export function collectWatchPlan(resolvedPaths, fsImpl = fs) {
  const { stateDir, configPath, explicitConfigPath, homeDir, curatorRecipient } = resolvedPaths || {};
  const lstat = fsImpl.lstatSync;
  const safeConfigRecovery =
    isCleanAbsolutePath(configPath) && !hasSymlinkAncestorOrLeaf(path.dirname(configPath), lstat)
      ? configPath
      : null;

  if (!isCleanAbsolutePath(homeDir) || !isCleanAbsolutePath(stateDir) || !isCleanAbsolutePath(configPath)) {
    return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
  }
  if (pathsOverlap(configPath, stateDir)) {
    return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: null };
  }

  let cfgStat;
  try {
    cfgStat = lstat(configPath);
  } catch (err) {
    if (err?.code === 'ENOENT') {
      if (!explicitConfigPath && !hasAdoptedLocalConfig(stateDir, fsImpl)) {
        const defaults = DEFAULT_GLOBAL_TARGETS.map((t) => expandTilde(t, homeDir)).filter(Boolean);
        return { mode: 'default', targetFiles: defaults, configRecoveryFile: safeConfigRecovery };
      }
      return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
    }
    return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
  }

  const uid = typeof process.getuid === 'function' ? process.getuid() : cfgStat.uid;
  if (
    hasSymlinkAncestorOrLeaf(configPath, lstat) ||
    !cfgStat.isFile() ||
    cfgStat.uid !== uid ||
    cfgStat.size > MAX_CONFIG_BYTES
  ) {
    return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
  }

  let parsed;
  try {
    parsed = JSON.parse(fsImpl.readFileSync(configPath, 'utf8'));
  } catch {
    return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
    return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
  }

  if (
    parsed.curator_recipient !== undefined &&
    parsed.curator_recipient !== null &&
    typeof parsed.curator_recipient !== 'string'
  ) {
    return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
  }
  const cfgRecip =
    typeof parsed.curator_recipient === 'string' && parsed.curator_recipient.trim().length > 0
      ? parsed.curator_recipient.trim()
      : '';
  const effectiveRecipient = curatorRecipient || cfgRecip || 'bot:curator';
  if (!validRecipient(effectiveRecipient)) {
    return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
  }

  const targetFiles = [];
  const globalParents = [];
  if (parsed.global_group !== undefined && parsed.global_group !== null) {
    const gg = parsed.global_group;
    if (typeof gg !== 'object' || Array.isArray(gg)) {
      return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
    }
    if (gg.enabled !== undefined && typeof gg.enabled !== 'boolean') {
      return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
    }
    if (gg.targets !== undefined && gg.targets !== null && !Array.isArray(gg.targets)) {
      return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
    }
    const enabled = gg.enabled !== false;
    const rawTargets = Array.isArray(gg.targets)
      ? gg.targets
      : enabled
        ? DEFAULT_GLOBAL_TARGETS
        : [];
    if (enabled && rawTargets.length === 0) {
      return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
    }
    const seen = new Set();
    const normHome = homeDir.replace(/\/+$/, '');
    for (const raw of rawTargets) {
      if (typeof raw !== 'string') {
        return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
      }
      const abs = expandTilde(raw.trim(), homeDir);
      if (!abs || seen.has(abs)) {
        return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
      }
      if (!abs.startsWith(`${normHome}/`)) {
        return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
      }
      const relParts = abs.slice(normHome.length + 1).split('/').filter(Boolean);
      const leaf = path.basename(abs);
      const parent = path.dirname(abs);
      if (
        relParts.length < 2 ||
        !ALLOWED_GLOBAL_FILES.has(leaf) ||
        pathsOverlap(parent, configPath) ||
        pathsOverlap(parent, stateDir)
      ) {
        return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
      }
      seen.add(abs);
      globalParents.push(parent);
      if (enabled) targetFiles.push(abs);
    }
  }

  if (Object.hasOwn(parsed, 'repos') && !Array.isArray(parsed.repos)) {
    return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
  }
  const repos = Array.isArray(parsed.repos) ? parsed.repos : [];
  const seenIds = new Set();
  const repoPaths = [];
  for (const repo of repos) {
    if (
      !repo ||
      typeof repo !== 'object' ||
      Array.isArray(repo) ||
      !validRepoId(repo.id) ||
      seenIds.has(repo.id) ||
      typeof repo.repo_path !== 'string' ||
      (repo.enabled !== undefined && typeof repo.enabled !== 'boolean')
    ) {
      return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
    }
    const rp = expandTilde(repo.repo_path.trim(), homeDir);
    if (
      !rp ||
      pathsOverlap(rp, configPath) ||
      pathsOverlap(rp, stateDir) ||
      globalParents.some((gp) => pathsOverlap(gp, rp)) ||
      repoPaths.some((prev) => pathsOverlap(prev, rp))
    ) {
      return { mode: 'config_invalid', targetFiles: [], configRecoveryFile: safeConfigRecovery };
    }
    seenIds.add(repo.id);
    repoPaths.push(rp);
    if (repo.enabled !== false) {
      targetFiles.push(path.join(rp, 'AGENTS.md'));
    }
  }

  if (safeConfigRecovery) targetFiles.push(safeConfigRecovery);
  return { mode: 'local', targetFiles, configRecoveryFile: safeConfigRecovery };
}

export function watchParentDirs(
  getPlan,
  onSignal,
  {
    watch = fs.watch,
    lstat = fs.lstatSync,
    realpath = fs.realpathSync,
    delay = 3000,
    missingCheckMs = 60_000,
    home = os.homedir(),
  } = {},
) {
  const handles = [];
  let missingDirs = new Set();
  let stopped = false;
  let debounceTimer = null;

  let realHome = home;
  try {
    realHome = realpath(home);
  } catch {
    /* keep raw home */
  }

  function closeHandles() {
    while (handles.length > 0) {
      try {
        handles.pop().close();
      } catch {
        /* ignore close errors */
      }
    }
  }

  function enqueue() {
    if (stopped) return;
    if (debounceTimer) clearTimeout(debounceTimer);
    debounceTimer = setTimeout(() => {
      debounceTimer = null;
      if (!stopped) {
        arm();
        onSignal();
      }
    }, delay);
    debounceTimer.unref?.();
  }

  function isSafeWatchDir(dir) {
    if (!isCleanAbsolutePath(dir) || dir === '/') return false;
    if (hasSymlinkAncestorOrLeaf(dir, lstat)) return false;
    try {
      const st = lstat(dir);
      if (!st.isDirectory()) return false;
      const real = realpath(dir);
      if (real === '/' || real === realHome) return false;
      return true;
    } catch {
      return false;
    }
  }

  function arm() {
    if (stopped) return;
    closeHandles();
    missingDirs = new Set();
    const plan = typeof getPlan === 'function' ? getPlan() : getPlan;
    const files = [...(plan?.targetFiles || [])];
    if (plan?.configRecoveryFile) files.push(plan.configRecoveryFile);

    const byDir = new Map();
    for (const file of files) {
      if (!isCleanAbsolutePath(file)) continue;
      const dir = path.dirname(file);
      const leaf = path.basename(file);
      try {
        lstat(dir);
      } catch (err) {
        if (err?.code === 'ENOENT' && !hasSymlinkAncestorOrLeaf(dir, lstat)) {
          missingDirs.add(dir);
        }
        continue;
      }
      if (!isSafeWatchDir(dir)) continue;
      const names = byDir.get(dir) || new Set();
      names.add(leaf);
      byDir.set(dir, names);
    }

    for (const [dir, names] of byDir) {
      try {
        const handle = watch(dir, (_event, name) => {
          if (name == null || names.has(String(name))) enqueue();
        });
        handle.on?.('error', () => {
          if (!stopped) {
            arm();
            enqueue();
          }
        });
        handle.unref?.();
        handles.push(handle);
      } catch {
        /* optional directory may fail to watch */
      }
    }
  }

  arm();
  const missingInterval = setInterval(() => {
    if (stopped || missingDirs.size === 0) return;
    let foundNew = false;
    for (const dir of missingDirs) {
      if (isSafeWatchDir(dir)) {
        foundNew = true;
        break;
      }
    }
    if (foundNew) {
      arm();
      enqueue();
    }
  }, missingCheckMs);
  missingInterval.unref?.();

  return {
    arm,
    dispose() {
      stopped = true;
      if (debounceTimer) clearTimeout(debounceTimer);
      debounceTimer = null;
      clearInterval(missingInterval);
      closeHandles();
    },
  };
}

export function resolveProbeBinary({ pluginDir, home = os.homedir(), platform = process.platform, fsImpl = fs } = {}) {
  const file = platform === 'win32' ? 'agents-sync-probe.exe' : 'agents-sync-probe';
  const candidates = [
    pluginDir
      ? path.resolve(pluginDir, '../bin', file)
      : fileURLToPath(new URL(`../../bin/${file}`, import.meta.url)),
    path.join(home, '.local/bin', file),
  ];
  return (
    candidates.find((p) => {
      try {
        fsImpl.accessSync(p, fs.constants.X_OK);
        return fsImpl.statSync(p).isFile();
      } catch {
        return false;
      }
    }) || null
  );
}

function isGroupAlive(pid, killImpl) {
  try {
    killImpl(-pid, 0);
    return true;
  } catch (err) {
    return err?.code !== 'ESRCH';
  }
}

async function waitForGroupEsrch(pid, killImpl, recheckMs, recheckMaxMs) {
  const deadline = Date.now() + recheckMaxMs;
  while (Date.now() < deadline) {
    if (!isGroupAlive(pid, killImpl)) return;
    await new Promise((r) => setTimeout(r, recheckMs));
  }
}

export function runProbe(
  command,
  input,
  signal,
  {
    spawnImpl = spawn,
    findBinary = resolveProbeBinary,
    killImpl = process.kill,
    platform = process.platform,
    timeoutMs = 25_000,
    killGraceMs = 1_500,
    recheckMs = 20,
    recheckMaxMs = 2_000,
  } = {},
) {
  const bin = findBinary();
  if (!bin) {
    return Promise.resolve({
      ok: false,
      retryable: false,
      errorCode: 'probe_missing',
      lastError: 'agents-sync-probe binary not found',
    });
  }
  if (signal?.aborted) {
    return Promise.resolve({ ok: false, retryable: false, errorCode: 'aborted', lastError: 'aborted' });
  }

  return new Promise((resolve) => {
    const env = {};
    for (const key of [
      'HOME',
      'PATH',
      'LANG',
      'TMPDIR',
      'XDG_CONFIG_HOME',
      'XDG_DATA_HOME',
      'XDG_CACHE_HOME',
      'ORCA_USER_DATA_PATH',
      'ORCA_CLI_COMMAND',
    ]) {
      if (process.env[key]) env[key] = process.env[key];
    }

    const isUnix = platform !== 'win32';
    let child;
    try {
      child = spawnImpl(bin, [command], {
        env,
        stdio: ['pipe', 'pipe', 'pipe'],
        detached: isUnix,
        windowsHide: true,
      });
    } catch (err) {
      resolve({
        ok: false,
        retryable: true,
        errorCode: 'probe_spawn_failed',
        lastError: String(err?.message || err),
      });
      return;
    }

    let settled = false;
    let terminatedReason = null;
    let outBuf = '';
    let outBytes = 0;
    let errBuf = '';
    let errBytes = 0;
    let killTimer = null;

    function signalGroup(sig) {
      if (isUnix && child.pid > 0) {
        try {
          killImpl(-child.pid, sig);
        } catch {
          /* ESRCH or already exited */
        }
      } else {
        try {
          child.kill(sig);
        } catch {
          /* ignore */
        }
      }
    }

    function terminate(reason) {
      if (terminatedReason) return;
      terminatedReason = reason;
      signalGroup('SIGTERM');
      killTimer = setTimeout(() => {
        signalGroup('SIGKILL');
      }, killGraceMs);
      killTimer.unref?.();
    }

    const timeoutTimer = setTimeout(() => terminate('probe_timeout'), timeoutMs);
    timeoutTimer.unref?.();

    const onAbort = () => terminate('aborted');
    signal?.addEventListener('abort', onAbort, { once: true });

    async function finish(result) {
      if (settled) return;
      settled = true;
      clearTimeout(timeoutTimer);
      if (killTimer) clearTimeout(killTimer);
      signal?.removeEventListener('abort', onAbort);

      if (isUnix && child.pid > 0 && (terminatedReason || isGroupAlive(child.pid, killImpl))) {
        signalGroup('SIGKILL');
        await waitForGroupEsrch(child.pid, killImpl, recheckMs, recheckMaxMs);
      }
      resolve(result);
    }

    child.on('error', (err) => {
      void finish({
        ok: false,
        retryable: true,
        errorCode: 'probe_error',
        lastError: String(err?.message || err),
      });
    });

    child.stdout?.setEncoding('utf8');
    child.stdout?.on('data', (chunk) => {
      outBytes += Buffer.byteLength(chunk);
      if (outBytes > MAX_STDOUT_BYTES) {
        terminate('probe_output_overflow');
        return;
      }
      outBuf += chunk;
    });
    child.stdout?.on('error', () => terminate('probe_stdout_error'));

    child.stderr?.setEncoding('utf8');
    child.stderr?.on('data', (chunk) => {
      errBytes += Buffer.byteLength(chunk);
      if (errBytes > MAX_STDERR_BYTES) {
        terminate('probe_stderr_overflow');
        return;
      }
      errBuf += chunk;
    });
    child.stderr?.on('error', () => terminate('probe_stderr_error'));

    child.stdin?.on('error', () => {
      /* ignore broken pipe if probe exits early */
    });

    child.on('close', () => {
      if (terminatedReason) {
        void finish({
          ok: false,
          retryable: terminatedReason === 'probe_timeout',
          errorCode: terminatedReason,
          lastError: errBuf.trim() || terminatedReason,
        });
        return;
      }
      try {
        const parsed = JSON.parse(outBuf.trim());
        void finish(parsed);
      } catch {
        void finish({
          ok: false,
          retryable: true,
          errorCode: 'probe_invalid_json',
          lastError: errBuf.trim() || 'probe did not emit valid JSON',
        });
      }
    });

    try {
      child.stdin?.end(JSON.stringify(input));
    } catch {
      terminate('probe_stdin_error');
    }
  });
}
