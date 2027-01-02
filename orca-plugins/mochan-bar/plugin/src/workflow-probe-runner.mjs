import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

export const POST_SAFE_MAX_BYTES = 220 * 1024;
export const HANDLE_SAFE_MAX_BYTES = 480 * 1024;
const MAX_STDOUT_BYTES = 524_288;
const MAX_STDERR_BYTES = 65_536;

const ENV_WHITELIST = Object.freeze([
  'HOME',
  'PATH',
  'LANG',
  'TMPDIR',
  'APPDATA',
  'XDG_CONFIG_HOME',
  'XDG_DATA_HOME',
  'XDG_CACHE_HOME',
  'XDG_STATE_HOME',
  'ORCA_USER_DATA_PATH',
  'ORCA_BOT_RELAY_STATE_DIR',
  'ORCA_CLI_COMMAND',
]);

export function utf8JsonBytes(value) {
  return Buffer.byteLength(JSON.stringify(value ?? null), 'utf8');
}

export function isCleanAbsolutePath(p, platform = process.platform) {
  if (typeof p !== 'string' || p.length === 0) return false;
  if (/[\x00-\x1f\x7f]/.test(p)) return false;
  if (platform === 'win32') {
    if (!path.win32.isAbsolute(p)) return false;
    for (const seg of p.split(/[\\/]/)) {
      if (seg === '.' || seg === '..') return false;
    }
    return true;
  }
  if (p.includes('\\') || !path.posix.isAbsolute(p)) return false;
  for (const seg of p.split('/')) {
    if (seg === '.' || seg === '..') return false;
  }
  return true;
}

export function normalizeSettings(raw) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
    return {
      showStatusBar: true,
      toggleRightSidebarOnStatusClick: true,
    };
  }
  return {
    showStatusBar: raw.showStatusBar !== false,
    toggleRightSidebarOnStatusClick: raw.toggleRightSidebarOnStatusClick !== false,
  };
}

export function resolveWatchPaths(
  home = os.homedir(),
  env = process.env,
  platform = process.platform,
) {
  const pathMod = platform === 'win32' ? path.win32 : path.posix;
  let orcaDataDir;
  if (isCleanAbsolutePath(env?.ORCA_USER_DATA_PATH || '', platform)) {
    orcaDataDir = env.ORCA_USER_DATA_PATH;
  } else if (platform === 'darwin') {
    orcaDataDir = pathMod.join(home, 'Library/Application Support/orca');
  } else if (platform === 'win32') {
    const appData = isCleanAbsolutePath(env?.APPDATA || '', platform)
      ? env.APPDATA
      : pathMod.join(home, 'AppData', 'Roaming');
    orcaDataDir = pathMod.join(appData, 'orca');
  } else {
    const xdg = isCleanAbsolutePath(env?.XDG_DATA_HOME || '', platform)
      ? env.XDG_DATA_HOME
      : pathMod.join(home, '.local/share');
    orcaDataDir = pathMod.join(xdg, 'orca');
  }

  const relayStateDir = isCleanAbsolutePath(env?.ORCA_BOT_RELAY_STATE_DIR || '', platform)
    ? env.ORCA_BOT_RELAY_STATE_DIR
    : pathMod.join(home, '.local/state/orca-bot-relay');

  const stagingRoot = pathMod.join(home, '.cache/orca-workflow');

  return {
    orcaDataDir,
    relayStateDir,
    relaysDir: pathMod.join(relayStateDir, 'relays'),
    historyDir: pathMod.join(relayStateDir, 'history'),
    stagingRoot,
  };
}

export function resolveActiveProfileDir(orcaDataDir, fsImpl = fs, platform = process.platform) {
  const pathMod = platform === 'win32' ? path.win32 : path.posix;
  try {
    const idxPath = pathMod.join(orcaDataDir, 'orca-profile-index.json');
    const raw = fsImpl.readFileSync(idxPath, 'utf8');
    if (typeof raw !== 'string' || raw.length > 65_536) return null;
    const parsed = JSON.parse(raw);
    const pid = typeof parsed?.activeProfileId === 'string' ? parsed.activeProfileId.trim() : '';
    if (!pid || pid.length > 128 || !/^[A-Za-z0-9._-]+$/.test(pid) || pid === '.' || pid === '..') {
      return null;
    }
    return pathMod.join(orcaDataDir, 'profiles', pid);
  } catch {
    return null;
  }
}

export function resolveWorkflowProbeBinary({
  pluginDir,
  home = os.homedir(),
  platform = process.platform,
  fsImpl = fs,
} = {}) {
  const file = platform === 'win32' ? 'workflow-relay-probe.exe' : 'workflow-relay-probe';
  const candidates = [
    pluginDir
      ? path.resolve(pluginDir, '..', '..', 'host-bridge', 'bin', file)
      : fileURLToPath(new URL(`../../../host-bridge/bin/${file}`, import.meta.url)),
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

function buildMinimalEnv(baseEnv = process.env) {
  const env = {};
  for (const key of ENV_WHITELIST) {
    if (baseEnv?.[key]) env[key] = baseEnv[key];
  }
  return env;
}

function signalProcessGroup(child, sig, isUnix, killImpl) {
  if (isUnix && child.pid > 0) {
    try {
      killImpl(-child.pid, sig);
      return;
    } catch {
      /* process group already gone */
    }
  }
  try {
    child.kill(sig);
  } catch {
    /* ignore */
  }
}

export function runWorkflowProbe(
  bin,
  args,
  signal,
  {
    spawnImpl = spawn,
    killImpl = process.kill,
    platform = process.platform,
    timeoutMs = 2_500,
    killGraceMs = 400,
    env = process.env,
  } = {},
) {
  if (!bin) {
    return Promise.resolve({ ok: false, errorCode: 'probe_missing' });
  }
  if (signal?.aborted) {
    return Promise.resolve({ ok: false, errorCode: 'aborted' });
  }

  return new Promise((resolve) => {
    const isUnix = platform !== 'win32';
    let child;
    try {
      child = spawnImpl(bin, args, {
        env: buildMinimalEnv(env),
        stdio: ['ignore', 'pipe', 'pipe'],
        detached: isUnix,
        windowsHide: true,
      });
    } catch {
      resolve({ ok: false, errorCode: 'probe_spawn_failed' });
      return;
    }

    let settled = false;
    let terminatedReason = null;
    let outBuf = '';
    let outBytes = 0;
    let errBytes = 0;
    let killTimer = null;

    function terminate(reason) {
      if (terminatedReason) return;
      terminatedReason = reason;
      signalProcessGroup(child, 'SIGTERM', isUnix, killImpl);
      killTimer = setTimeout(() => {
        signalProcessGroup(child, 'SIGKILL', isUnix, killImpl);
      }, killGraceMs);
      killTimer.unref?.();
    }

    const timeoutTimer = setTimeout(() => terminate('probe_timeout'), timeoutMs);
    timeoutTimer.unref?.();

    const onAbort = () => terminate('aborted');
    signal?.addEventListener('abort', onAbort, { once: true });

    function finish(result) {
      if (settled) return;
      settled = true;
      clearTimeout(timeoutTimer);
      if (killTimer) clearTimeout(killTimer);
      signal?.removeEventListener('abort', onAbort);
      if (isUnix && child.pid > 0 && terminatedReason) {
        signalProcessGroup(child, 'SIGKILL', isUnix, killImpl);
      }
      resolve(result);
    }

    child.on('error', () => finish({ ok: false, errorCode: 'probe_error' }));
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
      if (errBytes > MAX_STDERR_BYTES) terminate('probe_stderr_overflow');
    });
    child.stderr?.on('error', () => terminate('probe_stderr_error'));
    child.on('close', () => {
      if (terminatedReason) {
        finish({ ok: false, errorCode: terminatedReason });
        return;
      }
      try {
        finish(JSON.parse(outBuf.trim()));
      } catch {
        finish({ ok: false, errorCode: 'probe_invalid_json' });
      }
    });
  });
}
