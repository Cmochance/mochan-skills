import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const MAX_STDOUT_BYTES = 524_288;
const MAX_STDERR_BYTES = 65_536;
const ENV_WHITELIST = Object.freeze([
  'HOME',
  'PATH',
  'LANG',
  'TMPDIR',
  'XDG_CONFIG_HOME',
  'XDG_DATA_HOME',
  'XDG_CACHE_HOME',
  'ORCA_USER_DATA_PATH',
  'ORCA_CLI_COMMAND',
]);

export function isCleanAbsolutePath(p) {
  if (typeof p !== 'string' || p.length === 0) return false;
  if (/[\x00-\x1f\x7f\\]/.test(p)) return false;
  if (!path.isAbsolute(p)) return false;
  for (const seg of p.split('/')) {
    if (seg === '.' || seg === '..') return false;
  }
  return true;
}

function isPlainObject(val) {
  return Boolean(val) && typeof val === 'object' && !Array.isArray(val);
}

/**
 * Normalize Host Bridge settings.
 * Least-privilege defaults: both `enabled` and `allowMutatingRpc` default to `false`
 * so initial activation of `mochan-bar` never auto-starts a daemon or grants write RPC.
 */
export function normalizeSettings(raw, { readFailed = false } = {}) {
  if (readFailed || !isPlainObject(raw)) {
    return {
      enabled: false,
      allowMutatingRpc: false,
    };
  }
  return {
    enabled: raw.enabled === true,
    allowMutatingRpc: raw.allowMutatingRpc === true,
  };
}

export function resolvePaths(
  home = os.homedir(),
  env = process.env,
  platform = process.platform,
) {
  let userDataDir;
  if (isCleanAbsolutePath(env?.ORCA_USER_DATA_PATH || '')) {
    userDataDir = env.ORCA_USER_DATA_PATH;
  } else if (platform === 'darwin') {
    userDataDir = path.join(home, 'Library/Application Support/orca');
  } else {
    const xdg = isCleanAbsolutePath(env?.XDG_DATA_HOME || '')
      ? env.XDG_DATA_HOME
      : path.join(home, '.local/share');
    userDataDir = path.join(xdg, 'orca');
  }
  const stateDir = path.join(userDataDir, 'plugins-data/host-bridge/private');
  return { userDataDir, stateDir };
}

export function resolveProbeBinary({
  pluginDir,
  home = os.homedir(),
  platform = process.platform,
  fsImpl = fs,
} = {}) {
  const file = platform === 'win32' ? 'host-bridge-probe.exe' : 'host-bridge-probe';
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

function isGroupAlive(pid, killImpl) {
  if (!(pid > 0)) return false;
  try {
    killImpl(-pid, 0);
    return true;
  } catch (err) {
    return err?.code !== 'ESRCH';
  }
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

async function waitForGroupEsrch(pid, killImpl, deadlineMs, stepMs = 15) {
  while (Date.now() < deadlineMs) {
    if (!isGroupAlive(pid, killImpl)) return;
    await new Promise((r) => {
      setTimeout(r, Math.min(stepMs, Math.max(1, deadlineMs - Date.now())));
    });
  }
}

async function raceWithTimeout(promise, ms) {
  let timer;
  try {
    await Promise.race([
      promise,
      new Promise((r) => {
        timer = setTimeout(r, ms);
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

export function startBridgeDaemon(
  input,
  {
    spawnImpl = spawn,
    findBinary = resolveProbeBinary,
    killImpl = process.kill,
    platform = process.platform,
    readyTimeoutMs = 4_000,
    env = process.env,
  } = {},
) {
  const bin = findBinary();
  if (!bin) {
    return {
      pid: null,
      readyPromise: Promise.resolve({ ok: false, errorCode: 'probe_missing' }),
      closedPromise: Promise.resolve(),
      stop: async () => {},
    };
  }

  const isUnix = platform !== 'win32';
  let child;
  try {
    child = spawnImpl(bin, ['serve'], {
      env: buildMinimalEnv(env),
      stdio: ['pipe', 'pipe', 'pipe'],
      detached: isUnix,
      windowsHide: true,
    });
  } catch (err) {
    return {
      pid: null,
      readyPromise: Promise.resolve({
        ok: false,
        errorCode: 'probe_spawn_failed',
        message: String(err?.message || err),
      }),
      closedPromise: Promise.resolve(),
      stop: async () => {},
    };
  }

  let closed = false;
  let readySettled = false;
  let resolveReady;
  const readyPromise = new Promise((resolve) => {
    resolveReady = resolve;
  });
  let resolveClosed;
  const closedPromise = new Promise((resolve) => {
    resolveClosed = resolve;
  });

  function settleReady(val) {
    if (readySettled) return;
    readySettled = true;
    clearTimeout(readyTimer);
    resolveReady(val);
  }

  const readyTimer = setTimeout(() => {
    settleReady({ ok: false, errorCode: 'ready_timeout' });
  }, readyTimeoutMs);
  readyTimer.unref?.();

  let outBuf = '';
  let outBytes = 0;

  child.stdout?.setEncoding('utf8');
  child.stdout?.on('data', (chunk) => {
    if (readySettled) return;
    outBytes += Buffer.byteLength(chunk);
    if (outBytes > MAX_STDOUT_BYTES) {
      settleReady({ ok: false, errorCode: 'probe_output_overflow' });
      return;
    }
    outBuf += chunk;
    const nl = outBuf.indexOf('\n');
    if (nl < 0) return;
    const line = outBuf.slice(0, nl).trim();
    try {
      const parsed = JSON.parse(line);
      if (parsed?.ok === true && parsed?.ready === true) {
        settleReady({
          ok: true,
          ready: true,
          protocolVersion: parsed.protocolVersion ?? 1,
          bridgeId: typeof parsed.bridgeId === 'string' ? parsed.bridgeId : '',
          pid: typeof parsed.pid === 'number' ? parsed.pid : child.pid,
          socketName: typeof parsed.socketName === 'string' ? parsed.socketName : 'bridge-v1.sock',
          allowMutatingRpc: parsed.allowMutatingRpc === true,
        });
      } else {
        settleReady({
          ok: false,
          errorCode: typeof parsed?.errorCode === 'string' ? parsed.errorCode : 'bridge_unavailable',
        });
      }
    } catch {
      settleReady({ ok: false, errorCode: 'probe_invalid_json' });
    }
  });
  child.stdout?.on('error', () => settleReady({ ok: false, errorCode: 'probe_stdout_error' }));
  child.stderr?.on('data', () => {
    /* drain stderr without buffering unboundedly */
  });
  child.stderr?.on('error', () => {
    /* ignore */
  });
  child.stdin?.on('error', () => {
    /* ignore EPIPE if daemon exits early */
  });
  child.on('error', () => {
    closed = true;
    settleReady({ ok: false, errorCode: 'probe_error' });
    resolveClosed();
  });
  child.on('close', () => {
    closed = true;
    settleReady({ ok: false, errorCode: 'daemon_exited' });
    resolveClosed();
  });

  try {
    child.stdin?.write(`${JSON.stringify(input ?? {})}\n`);
  } catch {
    settleReady({ ok: false, errorCode: 'probe_stdin_error' });
  }

  let stopPromise = null;
  function stop(totalBudgetMs = 1_400) {
    if (stopPromise) return stopPromise;
    stopPromise = (async () => {
      settleReady({ ok: false, errorCode: 'stopped' });
      const clampedBudget = Math.max(100, Math.min(1_800, Number(totalBudgetMs) || 1_400));
      const deadline = Date.now() + clampedBudget;

      try {
        child.stdin?.end();
      } catch {
        /* ignore */
      }

      if (!closed) {
        signalProcessGroup(child, 'SIGTERM', isUnix, killImpl);
        const termBudget = Math.min(900, Math.max(50, deadline - Date.now() - 250));
        await raceWithTimeout(closedPromise, termBudget);
      }

      if (!closed || (isUnix && child.pid > 0 && isGroupAlive(child.pid, killImpl))) {
        signalProcessGroup(child, 'SIGKILL', isUnix, killImpl);
        const killWait = Math.min(500, Math.max(50, deadline - Date.now()));
        await raceWithTimeout(closedPromise, killWait);
        if (isUnix && child.pid > 0) {
          await waitForGroupEsrch(child.pid, killImpl, deadline);
        }
      }
    })();
    return stopPromise;
  }

  return {
    pid: child.pid ?? null,
    readyPromise,
    closedPromise,
    stop,
  };
}

export function runProbeCommand(
  command,
  input,
  signal,
  {
    spawnImpl = spawn,
    findBinary = resolveProbeBinary,
    killImpl = process.kill,
    platform = process.platform,
    timeoutMs = 10_000,
    killGraceMs = 800,
    env = process.env,
  } = {},
) {
  const bin = findBinary();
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
      child = spawnImpl(bin, [command], {
        env: buildMinimalEnv(env),
        stdio: ['pipe', 'pipe', 'pipe'],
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

    async function finish(result) {
      if (settled) return;
      settled = true;
      clearTimeout(timeoutTimer);
      if (killTimer) clearTimeout(killTimer);
      signal?.removeEventListener('abort', onAbort);
      if (isUnix && child.pid > 0 && (terminatedReason || isGroupAlive(child.pid, killImpl))) {
        signalProcessGroup(child, 'SIGKILL', isUnix, killImpl);
        await waitForGroupEsrch(child.pid, killImpl, Date.now() + 500);
      }
      resolve(result);
    }

    child.on('error', () => void finish({ ok: false, errorCode: 'probe_error' }));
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
    child.stdin?.on('error', () => {
      /* ignore EPIPE */
    });
    child.on('close', () => {
      if (terminatedReason) {
        void finish({ ok: false, errorCode: terminatedReason });
        return;
      }
      try {
        void finish(JSON.parse(outBuf.trim()));
      } catch {
        void finish({ ok: false, errorCode: 'probe_invalid_json' });
      }
    });

    try {
      child.stdin?.end(JSON.stringify(input ?? {}));
    } catch {
      terminate('probe_stdin_error');
    }
  });
}
