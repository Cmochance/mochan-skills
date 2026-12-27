#!/usr/bin/env node
/**
 * E2B Cloud Rust Builder for mochan-skills (pilot).
 *
 * Features:
 * - Selects CPU & memory tier by workload (s: 2vCPU/2GB, m: 4vCPU/4GB, l: 8vCPU/8GB)
 * - Enforces 10GB disk budget with pre-flight estimation (>=8.0GB => fallback local),
 *   fail-closed remote `df -Pm /workspace` check (<2560MiB prune, <2048MiB or error => kill + local),
 *   and runtime ENOSPC detection covering upload, untar, and cargo steps
 * - Triple anti-leak shutdown defense:
 *     1) Cloud-side hard timeout (60..=1800s; kill or pause on timeout)
 *     2) try/finally + idempotent SIGINT/SIGTERM/SIGHUP handler with in-flight create abort guard
 *     3) Audit summary line + explicit cleanup subcommand
 * - Reuses either E2B_API_KEY or local `e2b auth login` OAuth session (~/.e2b/config.json)
 * - Local fallback uses shared <main_repo>/.cargo-target + macOS /usr/bin/lockf serialization
 *   with atomic sibling-temp staging + codesign before replacing <skill>/bin/<bin>
 */

import { execFileSync, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import {
  assertInsideRoot,
  assertNotSymlinkOrFileDir,
  installBinaryAtomic,
} from '../cli/lib/fs-safe.mjs';
import { getHostPlatformKey, isDarwinArm64 } from '../cli/lib/platform.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

const LOCKF_BIN = '/usr/bin/lockf';
const SYSCTL_BIN = '/usr/sbin/sysctl';
const LOCKF_EX_TEMPFAIL = 75;
const MAX_LOCKF_TIMEOUT_SEC = 2_147_483_647;
const DEFAULT_LOCK_TIMEOUT_MS = 5000;
const DEFAULT_LOCK_STALE_MS = 30_000;
const DEFAULT_LOCK_POLL_MS = 25;
const MAX_LOCK_FILE_BYTES = 4096;
const MAX_API_KEY_BYTES = 4096;
const MAX_WARM_STATE_BYTES = 1024 * 1024;
const MAX_WARM_OP_STDIN_BYTES = 64 * 1024;
const MAX_WARM_SANDBOX_ID_LEN = 256;
const MAX_WARM_TIER_LEN = 64;
const MAX_WARM_TIMESTAMP_LEN = 128;
const WARM_STATE_FILENAME = 'warm-sandboxes.json';
const INTERNAL_WARM_MUTATE_CMD = '_warm-state-mutate';
const INTERNAL_INSTALL_BIN_CMD = '_install-binary';
const FORBIDDEN_STATE_KEYS = new Set(['__proto__', 'constructor', 'prototype']);
const LOCK_SLEEP_BUF = new Int32Array(new SharedArrayBuffer(4));
const LOCK_OPEN_FLAGS =
  fs.constants.O_CREAT |
  fs.constants.O_EXCL |
  fs.constants.O_RDWR |
  (fs.constants.O_NOFOLLOW ?? 0);
const LOCK_READ_FLAGS =
  fs.constants.O_RDONLY | (fs.constants.O_NOFOLLOW ?? 0) | (fs.constants.O_NONBLOCK ?? 0);
const LOCKF_PREOPEN_FLAGS =
  fs.constants.O_CREAT |
  fs.constants.O_RDONLY |
  (fs.constants.O_NOFOLLOW ?? 0) |
  (fs.constants.O_NONBLOCK ?? 0);
const ATOMIC_WRITE_FLAGS =
  fs.constants.O_CREAT |
  fs.constants.O_EXCL |
  fs.constants.O_WRONLY |
  (fs.constants.O_NOFOLLOW ?? 0);

let warnedMainRepoFallback = false;
let cachedEffectivePlatformKey = null;
let activeRedactionSecret = null;
let buildSignalEmitted = false;

const DISK_LIMIT_GB = 10.0;
const DISK_FALLBACK_THRESHOLD_GB = 8.0; // Fallback to local when estimated usage >= 8.0GB (< 2.0GB headroom)
const REMOTE_CLEANUP_MIN_FREE_MIB = 2560; // 2.5 GiB
const REMOTE_HARD_MIN_FREE_MIB = 2048; // 2.0 GiB
const MIN_TIMEOUT_SEC = 60;
const MAX_TIMEOUT_SEC = 1800;

const BIN_NAME_RE = /^[A-Za-z0-9._-]+$/;

const TIERS = {
  s: { name: 'mochan-rust-s', cpu: 2, memMb: 2048, baseDiskGb: 2.8 },
  m: { name: 'mochan-rust-m', cpu: 4, memMb: 4096, baseDiskGb: 2.8 },
  l: { name: 'mochan-rust-l', cpu: 8, memMb: 8192, baseDiskGb: 2.8 },
};

const MODE_TARGET_EST_GB = {
  fmt: 0.2,
  check: 1.2,
  clippy: 1.5,
  'check-all': 1.6,
  test: 1.8,
  release: 2.2,
  all: 3.0,
};

const VALID_MODES = new Set(Object.keys(MODE_TARGET_EST_GB));

class BuildExitError extends Error {
  constructor(message, code = 1) {
    super(message);
    this.exitCode = code;
  }
}

export function sanitizeE2bDiagnostic(raw, secret = activeRedactionSecret) {
  let text = raw == null ? '' : String(raw);
  if (typeof secret === 'string' && secret.length > 0) {
    text = text.split(secret).join('<REDACTED>');
  }
  text = text.replace(/e2b_[A-Za-z0-9_-]{12,}/g, '<REDACTED>');
  text = text.replace(/(Bearer\s+|X-API-KEY["':=\s]+)[A-Za-z0-9._~+/=-]+/gi, '<REDACTED>');
  return text;
}

function log(msg) {
  process.stderr.write(`[e2b-build] ${sanitizeE2bDiagnostic(msg, activeRedactionSecret)}\n`);
}

function fail(msg, code = 1) {
  throw new BuildExitError(sanitizeE2bDiagnostic(msg, activeRedactionSecret), code);
}

function writeSanitizedSubprocessOutput(res) {
  if (res?.stdout) {
    process.stdout.write(sanitizeE2bDiagnostic(res.stdout, activeRedactionSecret));
  }
  if (res?.stderr) {
    process.stderr.write(sanitizeE2bDiagnostic(res.stderr, activeRedactionSecret));
  }
}

function printHelp() {
  process.stdout.write(`Usage:
  node scripts/e2b-build.mjs build --skill <dir> [options]
  node scripts/e2b-build.mjs templates [--tiers s,m,l] [--dry-run]
  node scripts/e2b-build.mjs status
  node scripts/e2b-build.mjs cleanup [--all]

Build options:
  --skill <dir>          Skill directory inside repo containing rust/Cargo.toml (e.g. tri-orchestrator)
  --mode <mode>          fmt | check | clippy | check-all | test | release | all (default: test)
                         - check-all: cargo fmt --check + clippy -D warnings
                         - release: native Mach-O on macOS (local); Linux E2B release + download on Linux
                         - all: E2B fmt+clippy+test + native release binary installed to <skill>/bin/<bin>
  --tier <s|m|l>         Override resource tier (auto-selected by workload if omitted)
  --cpu <N>              Hint vCPU count (1..=64; maps to matching tier s=2, m=4, l=8)
  --mem <MB>             Hint memory MiB (512..=65536; maps to matching tier s=2048, m=4096, l=8192)
  --bin <name>           Binary name to install into <skill>/bin/<name> on release/all
  --keep-warm            Pause sandbox after successful build instead of killing (for rapid iteration)
  --timeout <sec>        Sandbox cloud timeout seconds (${MIN_TIMEOUT_SEC}..=${MAX_TIMEOUT_SEC}; default: 600 ephemeral, 300 keep-warm)
  --force-local          Force local build directly (skip E2B)
  --simulate-est-gb <N>  Override estimated disk GB (non-negative float, for testing 10GB fallback gate)
  --dry-run              Print execution plan and disk estimate without creating sandboxes
`);
}

function parseStrictInt(flag, raw, min, max) {
  if (!/^\d+$/.test(raw)) {
    fail(`Invalid integer for ${flag}: '${raw}'`);
  }
  const n = Number.parseInt(raw, 10);
  if (!Number.isSafeInteger(n) || n < min || n > max) {
    fail(`${flag} must be between ${min} and ${max}, got '${raw}'`);
  }
  return n;
}

function parseStrictNonNegativeFloat(flag, raw) {
  if (!/^\d+(?:\.\d+)?$/.test(raw)) {
    fail(`Invalid non-negative number for ${flag}: '${raw}'`);
  }
  const n = Number(raw);
  if (!Number.isFinite(n) || n < 0) {
    fail(`Invalid non-negative number for ${flag}: '${raw}'`);
  }
  return n;
}

function validateBinName(name, source) {
  if (!name || name === '.' || name === '..' || !BIN_NAME_RE.test(name)) {
    fail(`Invalid binary name '${name}' from ${source} (must match ${BIN_NAME_RE})`);
  }
  return name;
}

function resolveSkillDir(skillArg) {
  if (!skillArg || typeof skillArg !== 'string' || skillArg.includes('\0') || path.isAbsolute(skillArg)) {
    fail(`--skill '${skillArg}' must be a relative subdirectory inside ${REPO_ROOT}`);
  }
  const trimmed = skillArg.replace(/[\\/]+$/, '');
  if (!trimmed || trimmed.split(/[\\/]/).some((seg) => seg === '.' || seg === '..')) {
    fail(`--skill '${skillArg}' must resolve to a subdirectory inside ${REPO_ROOT}`);
  }
  const candidate = path.join(REPO_ROOT, trimmed);
  try {
    assertInsideRoot(REPO_ROOT, candidate, { strictChild: true });
    assertNotSymlinkOrFileDir(candidate);
  } catch (err) {
    fail(err?.message || String(err));
  }
  return candidate;
}

function formatSkillLabel(skillDir) {
  return path.relative(REPO_ROOT, skillDir).split(path.sep).join('/');
}

function parseArgs(argv) {
  const args = argv.slice(2);
  if (args.length === 0 || args[0] === '-h' || args[0] === '--help') {
    printHelp();
    process.exit(0);
  }
  let cmd = 'build';
  let idx = 0;
  if (!args[0].startsWith('-')) {
    cmd = args[0];
    idx = 1;
  }
  const opts = {
    cmd,
    skill: null,
    mode: 'test',
    tier: null,
    cpu: null,
    mem: null,
    bin: null,
    keepWarm: false,
    timeoutSec: null,
    forceLocal: false,
    simulateEstGb: null,
    dryRun: false,
    tiers: ['s', 'm', 'l'],
    tiersExplicit: false,
    all: false,
  };
  while (idx < args.length) {
    const a = args[idx];
    const next = () => {
      if (idx + 1 >= args.length) fail(`Missing value for ${a}`);
      return args[++idx];
    };
    switch (a) {
      case '--skill':
        opts.skill = next();
        break;
      case '--mode':
        opts.mode = next();
        break;
      case '--tier':
        opts.tier = next();
        break;
      case '--cpu':
        opts.cpu = parseStrictInt('--cpu', next(), 1, 64);
        break;
      case '--mem':
        opts.mem = parseStrictInt('--mem', next(), 512, 65536);
        break;
      case '--bin':
        opts.bin = validateBinName(next(), '--bin');
        break;
      case '--keep-warm':
        opts.keepWarm = true;
        break;
      case '--timeout':
        opts.timeoutSec = parseStrictInt('--timeout', next(), MIN_TIMEOUT_SEC, MAX_TIMEOUT_SEC);
        break;
      case '--force-local':
        opts.forceLocal = true;
        break;
      case '--simulate-est-gb':
        opts.simulateEstGb = parseStrictNonNegativeFloat('--simulate-est-gb', next());
        break;
      case '--dry-run':
        opts.dryRun = true;
        break;
      case '--tiers': {
        const rawTiers = next();
        const parsed = rawTiers
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean);
        if (parsed.length === 0) {
          fail('--tiers must list at least one tier (s, m, l)');
        }
        opts.tiers = parsed;
        opts.tiersExplicit = true;
        break;
      }
      case '--all':
        opts.all = true;
        break;
      case '-h':
      case '--help':
        printHelp();
        process.exit(0);
      default:
        fail(`Unknown option: ${a}`);
    }
    idx++;
  }
  return opts;
}

function sanitizedGitEnv(baseEnv = process.env) {
  const env = {};
  for (const [key, val] of Object.entries(baseEnv)) {
    const upper = key.toUpperCase();
    if (upper.startsWith('GIT_') && upper !== 'GIT_EXEC_PATH') continue;
    env[key] = val;
  }
  env.GIT_OPTIONAL_LOCKS = '0';
  return env;
}

export function getMainRepoRoot({
  repoRoot = REPO_ROOT,
  execFn = execFileSync,
  warnFn = log,
  env = process.env,
} = {}) {
  const isDefaultCall =
    repoRoot === REPO_ROOT && execFn === execFileSync && warnFn === log && env === process.env;
  const emitWarning = (detail) => {
    if (isDefaultCall) {
      if (warnedMainRepoFallback) return;
      warnedMainRepoFallback = true;
    }
    warnFn(
      `Warning: failed resolving git main repo root for ${repoRoot} (${detail}); ` +
        `falling back to ${repoRoot} (linked worktrees will not share cache).`,
    );
  };
  try {
    const commonDir = execFn(
      'git',
      ['-C', repoRoot, 'rev-parse', '--path-format=absolute', '--git-common-dir'],
      { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], env: sanitizedGitEnv(env) },
    ).trim();
    if (commonDir) return path.dirname(path.resolve(repoRoot, commonDir));
    emitWarning('git returned empty --git-common-dir');
  } catch (err) {
    const stderr = typeof err?.stderr === 'string' ? err.stderr.trim() : '';
    const detail = stderr || err?.message || String(err);
    emitWarning(detail);
  }
  return repoRoot;
}

function walkRustStats(rustDir) {
  let bytes = 0;
  let rsLines = 0;
  function walk(dir) {
    for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
      if (ent.name === 'target' || ent.name === '.git') continue;
      const full = path.join(dir, ent.name);
      if (ent.isDirectory()) {
        walk(full);
      } else if (ent.isFile()) {
        const st = fs.statSync(full);
        bytes += st.size;
        if (ent.name.endsWith('.rs')) {
          const text = fs.readFileSync(full, 'utf8');
          rsLines += text ? text.split('\n').length : 0;
        }
      }
    }
  }
  walk(rustDir);
  return { bytes, rsLines };
}

function selectTier(opts, rsLines) {
  if (opts.tier) {
    if (!TIERS[opts.tier]) fail(`Invalid --tier '${opts.tier}' (expected s|m|l)`);
    return opts.tier;
  }
  if (opts.cpu !== null || opts.mem !== null) {
    const cpu = opts.cpu ?? 0;
    const mem = opts.mem ?? 0;
    if (cpu > 4 || mem > 4096) return 'l';
    if (cpu > 2 || mem > 2048) return 'm';
    return 's';
  }
  if (opts.mode === 'release' || opts.mode === 'all') {
    return 'l';
  }
  if (['fmt', 'check', 'clippy', 'check-all'].includes(opts.mode) && rsLines < 1500) {
    return 's';
  }
  return 'm';
}

function estimateDiskGb(tierKey, mode, srcBytes, opts) {
  if (opts.simulateEstGb !== null) {
    return {
      totalGb: opts.simulateEstGb,
      baseGb: TIERS[tierKey].baseDiskGb,
      srcGb: srcBytes / 1024 ** 3,
      targetGb: MODE_TARGET_EST_GB[mode],
      simulated: true,
    };
  }
  const baseGb = TIERS[tierKey].baseDiskGb;
  const srcGb = srcBytes / 1024 ** 3;
  const targetGb = MODE_TARGET_EST_GB[mode] ?? 2.0;
  const registryOverheadGb = 0.5;
  const totalGb = Number((baseGb + srcGb + targetGb + registryOverheadGb).toFixed(2));
  return { totalGb, baseGb, srcGb, targetGb, simulated: false };
}

export async function loadE2bSdk({
  env = process.env,
  importFn = (spec) => import(spec),
  existsFn = fs.existsSync,
} = {}) {
  if (Object.hasOwn(env, 'E2B_SDK_PATH') && env.E2B_SDK_PATH !== undefined && env.E2B_SDK_PATH !== '') {
    const trimmed = String(env.E2B_SDK_PATH).trim();
    if (!trimmed) {
      fail('E2B_SDK_PATH is set but contains only whitespace.');
    }
    const explicitPath = path.resolve(trimmed);
    if (!existsFn(explicitPath)) {
      fail(`E2B_SDK_PATH does not exist: ${explicitPath}`);
    }
    try {
      return await importFn(pathToFileURL(explicitPath).href);
    } catch (err) {
      fail(`Failed loading E2B SDK from E2B_SDK_PATH (${explicitPath}): ${err?.message || err}`);
    }
  }

  // Zero-dependency release (C-07): probe global @e2b/cli installations when unset.
  const candidates = [
    'e2b',
    '/opt/homebrew/lib/node_modules/@e2b/cli/node_modules/e2b/dist/index.mjs',
    '/usr/local/lib/node_modules/@e2b/cli/node_modules/e2b/dist/index.mjs',
  ];
  const probeErrors = [];

  for (const cand of candidates) {
    try {
      if (cand.startsWith('/')) {
        if (!existsFn(cand)) continue;
        return await importFn(pathToFileURL(cand).href);
      }
      return await importFn(cand);
    } catch (err) {
      if (cand.startsWith('/') || (err?.code !== 'ERR_MODULE_NOT_FOUND' && err?.code !== 'ENOENT')) {
        probeErrors.push(`${cand}: ${err?.message || err}`);
      }
    }
  }
  const detail = probeErrors.length > 0 ? ` Probe errors: ${probeErrors.join('; ')}` : '';
  fail(
    `Unable to load E2B JS SDK. Install @e2b/cli or set E2B_SDK_PATH to e2b/dist/index.mjs.${detail}`,
  );
}

function validateApiKeyString(raw, sourceLabel) {
  if (Buffer.byteLength(raw, 'utf8') > MAX_API_KEY_BYTES) {
    fail(`Invalid E2B API key from ${sourceLabel}: exceeds ${MAX_API_KEY_BYTES} byte limit.`);
  }
  // Reject non-CR/LF ASCII control characters before trimming (including \x00, \v, \f, ESC, DEL).
  if (/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/.test(raw)) {
    fail(`Invalid E2B API key from ${sourceLabel}: contains ASCII control characters.`);
  }
  const trimmed = raw.trim();
  if (!trimmed) {
    fail(`Invalid E2B API key from ${sourceLabel}: value is empty after trimming.`);
  }
  if (Buffer.byteLength(trimmed, 'utf8') > MAX_API_KEY_BYTES) {
    fail(`Invalid E2B API key from ${sourceLabel}: exceeds ${MAX_API_KEY_BYTES} byte limit.`);
  }
  if (/[\s\x00-\x1f\x7f]/.test(trimmed)) {
    fail(`Invalid E2B API key from ${sourceLabel}: contains internal whitespace or control characters.`);
  }
  return trimmed;
}

export function resolveCloudCredentials({
  env = process.env,
  homedir = os.homedir(),
  apiKeyFile = null,
  platform = process.platform,
  getuid = process.getuid,
} = {}) {
  const isDefaultCall =
    env === process.env &&
    apiKeyFile === null &&
    platform === process.platform &&
    getuid === process.getuid;

  if (Object.hasOwn(env, 'E2B_API_KEY') && env.E2B_API_KEY !== undefined && env.E2B_API_KEY !== '') {
    const apiKey = validateApiKeyString(String(env.E2B_API_KEY), 'E2B_API_KEY');
    if (isDefaultCall) activeRedactionSecret = apiKey;
    return { kind: 'apiKey', apiKey };
  }

  const keyPath = apiKeyFile ?? path.join(homedir, '.config', 'e2b', 'api_key');
  const parentDir = path.dirname(keyPath);
  let parentStat;
  try {
    parentStat = fs.lstatSync(parentDir);
  } catch (err) {
    if (err?.code === 'ENOENT') {
      if (isDefaultCall) activeRedactionSecret = null;
      return { kind: 'oauth' };
    }
    fail(`Cannot stat E2B API key parent directory ${parentDir}: ${err?.message || err}`);
  }
  if (parentStat.isSymbolicLink() || !parentStat.isDirectory()) {
    fail(`Refusing symlink or non-directory E2B API key parent: ${parentDir}`);
  }
  if (platform !== 'win32' && typeof getuid === 'function' && parentStat.uid !== getuid()) {
    fail(`Refusing E2B API key parent directory not owned by current user: ${parentDir}`);
  }

  let fd = null;
  try {
    try {
      fd = fs.openSync(keyPath, LOCK_READ_FLAGS);
    } catch (err) {
      if (err?.code === 'ENOENT') {
        if (isDefaultCall) activeRedactionSecret = null;
        return { kind: 'oauth' };
      }
      if (err?.code === 'ELOOP' || err?.code === 'EMLINK') {
        fail(`Refusing symbolic link E2B API key file: ${keyPath}`);
      }
      fail(`Cannot open E2B API key file ${keyPath}: ${err?.message || err}`);
    }
    const st = fs.fstatSync(fd);
    if (!st.isFile()) {
      fail(`Refusing non-regular E2B API key file: ${keyPath}`);
    }
    if (platform !== 'win32' && typeof getuid === 'function') {
      if (st.uid !== getuid()) {
        fail(`Refusing E2B API key file not owned by current user: ${keyPath}`);
      }
      if ((st.mode & 0o077) !== 0) {
        fail(`Refusing E2B API key file with unsafe permissions (expected 0600): ${keyPath}`);
      }
    }
    if (st.size > MAX_API_KEY_BYTES) {
      fail(`E2B API key file exceeds ${MAX_API_KEY_BYTES} byte limit: ${keyPath}`);
    }
    const rawBuf = readFdBounded(fd, MAX_API_KEY_BYTES, {
      label: `E2B API key file (${keyPath})`,
    });
    const apiKey = validateApiKeyString(rawBuf.toString('utf8'), keyPath);
    if (isDefaultCall) activeRedactionSecret = apiKey;
    return { kind: 'apiKey', apiKey };
  } finally {
    if (fd !== null) {
      try {
        fs.closeSync(fd);
      } catch {
        // ignore close failure
      }
    }
  }
}

export function buildE2bChildEnv(creds, baseEnv = process.env) {
  if (creds?.kind === 'apiKey') {
    const childEnv = { ...baseEnv, E2B_API_KEY: creds.apiKey };
    delete childEnv.E2B_ACCESS_TOKEN;
    return childEnv;
  }
  return { ...baseEnv };
}

function resolveXdgCacheBase(rawXdg, homedir) {
  const trimmed = typeof rawXdg === 'string' ? rawXdg.trim() : '';
  if (!trimmed) return path.join(homedir, '.cache');
  if (trimmed === '~') return homedir;
  if (trimmed.startsWith('~/')) return path.join(homedir, trimmed.slice(2));
  return trimmed;
}

export function getE2bBuildSignalPath({
  platform = process.platform,
  homedir = os.homedir(),
  env = process.env,
} = {}) {
  if (platform === 'darwin') {
    return path.join(
      homedir,
      'Library',
      'Application Support',
      'orca',
      'plugins-data',
      'quota-bar',
      'e2b-build-signal',
    );
  }
  const cacheBase = resolveXdgCacheBase(env?.XDG_CACHE_HOME, homedir);
  return path.join(cacheBase, 'orca-quota-bar', 'e2b-build-signal');
}

export function emitE2bBuildSignal({
  signalPath = getE2bBuildSignalPath(),
  force = false,
  platform = process.platform,
  getuid = process.getuid,
} = {}) {
  if (!force && buildSignalEmitted) return false;
  let tmpPath = null;
  let fd = null;
  try {
    const dir = path.dirname(signalPath);
    const dirStat = fs.lstatSync(dir);
    if (dirStat.isSymbolicLink() || !dirStat.isDirectory()) return false;
    if (platform !== 'win32' && typeof getuid === 'function' && dirStat.uid !== getuid()) {
      return false;
    }
    try {
      const existing = fs.lstatSync(signalPath);
      if (existing.isSymbolicLink() || existing.isDirectory()) return false;
    } catch (err) {
      if (err?.code !== 'ENOENT') return false;
    }
    tmpPath = path.join(
      dir,
      `.e2b-build-signal.${process.pid}.${crypto.randomBytes(6).toString('hex')}.tmp`,
    );
    fd = fs.openSync(tmpPath, ATOMIC_WRITE_FLAGS, 0o600);
    const payload = Buffer.from(`${Date.now()}\n`, 'utf8');
    writeAllSync(fd, payload, 'e2b-build-signal temp file');
    fs.closeSync(fd);
    fd = null;
    fs.renameSync(tmpPath, signalPath);
    tmpPath = null;
    if (!force) buildSignalEmitted = true;
    return true;
  } catch {
    if (fd !== null) {
      try {
        fs.closeSync(fd);
      } catch {
        // ignore close failure
      }
    }
    if (tmpPath) {
      try {
        fs.unlinkSync(tmpPath);
      } catch {
        // ignore cleanup failure
      }
    }
    return false;
  }
}

export function hasKilledSandboxOutput(stdout) {
  const clean = (stdout || '').replace(/\x1b\[[0-9;]*[A-Za-z]/g, '');
  return /^Sandbox\s+\S+\s+has been killed\b/m.test(clean);
}

function resolveE2bAuthOpts(creds) {
  if (creds?.kind === 'apiKey') {
    return { apiKey: creds.apiKey };
  }
  // Ensure OAuth access token is fresh via e2b CLI (never log token values).
  const refresh = spawnSync('e2b', ['auth', 'info'], {
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  if (refresh.error || refresh.status !== 0) {
    const detail = refresh.error
      ? refresh.error.message
      : (refresh.stderr || refresh.stdout || '').trim();
    fail(
      `E2B authentication unavailable (E2B_API_KEY unset and 'e2b auth info' failed): ${detail}`,
    );
  }
  const cfgPath = path.join(os.homedir(), '.e2b', 'config.json');
  if (!fs.existsSync(cfgPath)) {
    fail(`Missing ${cfgPath}; run 'e2b auth login' or set E2B_API_KEY.`);
  }
  const cfg = JSON.parse(fs.readFileSync(cfgPath, 'utf8'));
  const accessToken = cfg?.tokens?.access_token;
  const projectId = cfg?.projectId;
  const domain = cfg?.projectDomain || undefined;
  if (!accessToken || !projectId) {
    fail(`Incomplete E2B OAuth config in ${cfgPath}; run 'e2b auth login'.`);
  }
  return {
    apiHeaders: {
      Authorization: `Bearer ${accessToken}`,
      'X-Team-ID': projectId,
    },
    ...(domain ? { domain } : {}),
  };
}

function hasDarwinLockf() {
  return process.platform === 'darwin' && fs.existsSync(LOCKF_BIN);
}

/**
 * Resolves the effective host platform key, promoting `darwin-x64` running under
 * Apple Silicon Rosetta 2 (`sysctl.proc_translated === 1`) to `darwin-arm64` so
 * native `arm64` Rust binaries still receive ad-hoc `/usr/bin/codesign` (C-01).
 */
export function resolveEffectivePlatformKey({
  hostPlatformKey = getHostPlatformKey(),
  platform = process.platform,
  spawnFn = spawnSync,
} = {}) {
  const isDefault =
    hostPlatformKey === getHostPlatformKey() &&
    platform === process.platform &&
    spawnFn === spawnSync;
  if (isDefault && cachedEffectivePlatformKey !== null) {
    return cachedEffectivePlatformKey;
  }
  let effective = hostPlatformKey;
  if (platform === 'darwin' && hostPlatformKey === 'darwin-x64') {
    try {
      const probe = spawnFn(SYSCTL_BIN, ['-in', 'sysctl.proc_translated'], {
        encoding: 'utf8',
        stdio: ['ignore', 'pipe', 'ignore'],
      });
      if (!probe.error && probe.status === 0 && (probe.stdout || '').trim() === '1') {
        effective = 'darwin-arm64';
      }
    } catch {
      // keep darwin-x64 if sysctl probe is unavailable
    }
  }
  if (isDefault) cachedEffectivePlatformKey = effective;
  return effective;
}

function getWarmStatePath() {
  const mainRoot = getMainRepoRoot();
  const cacheDir = path.join(mainRoot, '.e2b-cache');
  try {
    assertInsideRoot(mainRoot, cacheDir, { strictChild: true });
  } catch (err) {
    fail(err?.message || String(err));
  }
  return path.join(cacheDir, WARM_STATE_FILENAME);
}

function guardNotSymlinkOrFileDir(dirPath) {
  try {
    assertNotSymlinkOrFileDir(path.resolve(dirPath));
  } catch (err) {
    fail(err?.message || String(err));
  }
}

function ensureNonSymlinkDir(dirPath, label) {
  const resolved = path.resolve(dirPath);
  const st = fs.lstatSync(resolved);
  if (st.isSymbolicLink() || !st.isDirectory()) {
    fail(`Refusing non-directory or symbolic link ${label}: ${resolved}`);
  }
}

function ensureAbsentOrRegularFile(filePath, label) {
  let st;
  try {
    st = fs.lstatSync(filePath);
  } catch (err) {
    if (err?.code === 'ENOENT') return null;
    throw err;
  }
  if (st.isSymbolicLink() || !st.isFile()) {
    fail(`Refusing non-regular or symbolic link ${label}: ${filePath}`);
  }
  return st;
}

function sameBigIntInode(a, b) {
  return a.dev === b.dev && a.ino === b.ino;
}

function writeAllSync(fd, buf, label) {
  let written = 0;
  while (written < buf.length) {
    const n = fs.writeSync(fd, buf, written, buf.length - written);
    if (n <= 0) {
      fail(`Short write (0 bytes) while writing ${label}.`);
    }
    written += n;
  }
}

function readFdBounded(
  fd,
  maxBytes,
  { label = 'input', retryEagain = false, timeoutMs = DEFAULT_LOCK_TIMEOUT_MS } = {},
) {
  const chunks = [];
  let total = 0;
  const buf = Buffer.alloc(4096);
  const deadline = retryEagain ? performance.now() + timeoutMs : 0;
  while (true) {
    let n;
    try {
      n = fs.readSync(fd, buf, 0, buf.length, null);
    } catch (err) {
      if (retryEagain && (err?.code === 'EAGAIN' || err?.code === 'EWOULDBLOCK')) {
        const remaining = deadline - performance.now();
        if (remaining <= 0) {
          fail(`Timed out waiting for readable data from ${label}.`);
        }
        Atomics.wait(LOCK_SLEEP_BUF, 0, 0, Math.min(5, Math.max(1, Math.ceil(remaining))));
        continue;
      }
      throw err;
    }
    if (n === 0) break;
    total += n;
    if (total > maxBytes) {
      fail(`${label} exceeds ${maxBytes} byte limit.`);
    }
    chunks.push(Buffer.from(buf.subarray(0, n)));
  }
  return Buffer.concat(chunks, total);
}

function openLockFileNoFollow(lockPath, label) {
  let fd = null;
  try {
    try {
      fd = fs.openSync(lockPath, LOCKF_PREOPEN_FLAGS, 0o600);
    } catch (err) {
      if (err?.code === 'ELOOP' || err?.code === 'EMLINK') {
        fail(`Refusing symbolic link ${label}: ${lockPath}`);
      }
      throw err;
    }
    const fst = fs.fstatSync(fd, { bigint: true });
    if (!fst.isFile()) {
      fail(`Refusing non-regular ${label}: ${lockPath}`);
    }
    const after = fs.lstatSync(lockPath, { bigint: true });
    if (after.isSymbolicLink() || !after.isFile() || !sameBigIntInode(fst, after)) {
      fail(`Refusing ${label} that changed while opening: ${lockPath}`);
    }
    return fd;
  } catch (err) {
    if (fd !== null) {
      try {
        fs.closeSync(fd);
      } catch {
        // ignore close failure
      }
    }
    throw err;
  }
}

function readWarmState(statePath = getWarmStatePath()) {
  guardNotSymlinkOrFileDir(path.dirname(statePath));

  let raw = '';
  const maxAttempts = 3;
  for (let attempt = 1; attempt <= maxAttempts; attempt++) {
    const lst = ensureAbsentOrRegularFile(statePath, 'warm state file');
    if (!lst) return Object.create(null);

    let fd = null;
    try {
      try {
        fd = fs.openSync(statePath, LOCK_READ_FLAGS);
      } catch (err) {
        if (err?.code === 'ENOENT') return Object.create(null);
        if (err?.code === 'ELOOP' || err?.code === 'EMLINK') {
          fail(`Refusing symbolic link warm state file: ${statePath}`);
        }
        throw err;
      }
      const fst = fs.fstatSync(fd, { bigint: true });
      if (!fst.isFile()) {
        fail(`Refusing non-regular warm state file: ${statePath}`);
      }
      let after;
      try {
        after = fs.lstatSync(statePath, { bigint: true });
      } catch (err) {
        if (err?.code === 'ENOENT') return Object.create(null);
        throw err;
      }
      if (after.isSymbolicLink() || !after.isFile()) {
        fail(`Refusing non-regular or symbolic link warm state file: ${statePath}`);
      }
      if (!sameBigIntInode(fst, after)) {
        // Benign concurrent atomic rename by another writer — retry bounded times.
        if (attempt < maxAttempts) continue;
        fail(`Warm state file changed while opening: ${statePath}`);
      }
      if (fst.size > BigInt(MAX_WARM_STATE_BYTES)) {
        fail(`Warm state file exceeds ${MAX_WARM_STATE_BYTES} byte limit: ${statePath}`);
      }
      raw = readFdBounded(fd, MAX_WARM_STATE_BYTES, {
        label: `Warm state file (${statePath})`,
      }).toString('utf8');
      break;
    } finally {
      if (fd !== null) {
        try {
          fs.closeSync(fd);
        } catch {
          // ignore close failure
        }
      }
    }
  }

  try {
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      log(`Warning: ${statePath} did not contain a JSON object; resetting warm state view.`);
      return Object.create(null);
    }
    const clean = Object.create(null);
    for (const [k, v] of Object.entries(parsed)) {
      if (FORBIDDEN_STATE_KEYS.has(k)) continue;
      clean[k] = v;
    }
    return clean;
  } catch (err) {
    log(`Warning: failed to parse ${statePath} (${err?.message || err}); resetting warm state view.`);
    return Object.create(null);
  }
}

function writeWarmStateAtomic(statePath, state, { createDir = true } = {}) {
  const dir = path.resolve(path.dirname(statePath));
  guardNotSymlinkOrFileDir(dir);
  if (createDir) {
    fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  }
  ensureNonSymlinkDir(dir, 'warm state directory');
  ensureAbsentOrRegularFile(statePath, 'warm state file');

  const payload = Buffer.from(JSON.stringify(state, null, 2) + '\n', 'utf8');
  if (payload.length > MAX_WARM_STATE_BYTES) {
    fail(`Warm state payload exceeds ${MAX_WARM_STATE_BYTES} byte limit (${payload.length} bytes).`);
  }

  const tmp = path.join(
    dir,
    `.${path.basename(statePath)}.${process.pid}.${crypto.randomBytes(6).toString('hex')}.tmp`,
  );
  let fd = null;
  let tmpStat = null;
  try {
    fd = fs.openSync(tmp, ATOMIC_WRITE_FLAGS, 0o600);
    tmpStat = fs.fstatSync(fd, { bigint: true });
    writeAllSync(fd, payload, `warm state temp file ${tmp}`);
    fs.fsyncSync(fd);
    fs.closeSync(fd);
    fd = null;

    ensureNonSymlinkDir(dir, 'warm state directory');
    ensureAbsentOrRegularFile(statePath, 'warm state file');
    const afterTmp = fs.lstatSync(tmp, { bigint: true });
    if (afterTmp.isSymbolicLink() || !afterTmp.isFile() || !sameBigIntInode(tmpStat, afterTmp)) {
      fail(`Warm state temp file changed before rename: ${tmp}`);
    }
    fs.renameSync(tmp, statePath);
  } catch (err) {
    if (fd !== null) {
      try {
        fs.closeSync(fd);
      } catch {
        // ignore close failure
      }
    }
    try {
      const dirSt = fs.lstatSync(dir);
      if (!dirSt.isSymbolicLink() && dirSt.isDirectory() && tmpStat) {
        const curTmp = fs.lstatSync(tmp, { bigint: true });
        if (!curTmp.isSymbolicLink() && curTmp.isFile() && sameBigIntInode(tmpStat, curTmp)) {
          fs.unlinkSync(tmp);
        }
      }
    } catch {
      // ignore cleanup failure (C-06)
    }
    throw err;
  }
}

function readNow(nowFn) {
  const now = nowFn();
  if (typeof now !== 'number' || !Number.isFinite(now)) {
    fail(`Lock clock returned non-finite timestamp: ${now}`);
  }
  return now;
}

function tryCreateOwnedLock(targetPath, token, nowFn = Date.now) {
  const fd = fs.openSync(targetPath, LOCK_OPEN_FLAGS, 0o600);
  let ownStat = null;
  let fdClosed = false;
  try {
    ownStat = fs.fstatSync(fd, { bigint: true });
    const createdAt = readNow(nowFn);
    const payload = Buffer.from(
      JSON.stringify({ token, pid: process.pid, createdAt }) + '\n',
      'utf8',
    );
    writeAllSync(fd, payload, `lock file ${targetPath}`);
    return { fd, ownStat, token, acquiredAt: createdAt };
  } catch (err) {
    if (process.platform === 'win32') {
      try {
        fs.closeSync(fd);
      } catch {
        // ignore close failure
      }
      fdClosed = true;
    }
    try {
      if (ownStat) {
        const cur = fs.lstatSync(targetPath, { bigint: true });
        if (!cur.isSymbolicLink() && cur.isFile() && sameBigIntInode(ownStat, cur)) {
          fs.unlinkSync(targetPath);
        }
      }
    } catch {
      // ignore cleanup failure (C-06)
    }
    if (!fdClosed) {
      try {
        fs.closeSync(fd);
      } catch {
        // ignore close failure
      }
    }
    throw err;
  }
}

function readLockToken(targetPath, expectedStat) {
  let fd = null;
  try {
    fd = fs.openSync(targetPath, LOCK_READ_FLAGS);
    const fst = fs.fstatSync(fd, { bigint: true });
    if (!fst.isFile() || !sameBigIntInode(fst, expectedStat)) {
      return { status: 'changed', token: null };
    }
    if (fst.size > BigInt(MAX_LOCK_FILE_BYTES)) {
      return { status: 'ok', token: null };
    }
    let raw;
    try {
      raw = readFdBounded(fd, MAX_LOCK_FILE_BYTES, { label: `lock file (${targetPath})` });
    } catch (err) {
      if (err instanceof BuildExitError) return { status: 'ok', token: null };
      throw err;
    }
    const text = raw.toString('utf8').trim();
    if (!text) return { status: 'ok', token: null };
    try {
      const parsed = JSON.parse(text);
      return {
        status: 'ok',
        token: typeof parsed?.token === 'string' && parsed.token.length > 0 ? parsed.token : null,
      };
    } catch {
      return { status: 'ok', token: null };
    }
  } catch (err) {
    if (err?.code === 'ENOENT') return { status: 'missing', token: null };
    if (err?.code === 'ELOOP' || err?.code === 'EMLINK') {
      return { status: 'changed', token: null };
    }
    throw err;
  } finally {
    if (fd !== null) {
      try {
        fs.closeSync(fd);
      } catch {
        // ignore close failure
      }
    }
  }
}

function releaseOwnedLock(targetPath, handle) {
  let fdClosed = false;
  const closeFd = () => {
    if (fdClosed) return;
    fdClosed = true;
    try {
      fs.closeSync(handle.fd);
    } catch {
      // ignore close failure
    }
  };
  try {
    let cur;
    try {
      cur = fs.lstatSync(targetPath, { bigint: true });
    } catch (err) {
      if (err?.code === 'ENOENT') return;
      throw err;
    }
    // On POSIX, keep handle.fd open until after unlink so the kernel cannot recycle handle.ownStat.ino.
    if (cur.isSymbolicLink() || !cur.isFile() || !sameBigIntInode(cur, handle.ownStat)) {
      return;
    }
    const tok = readLockToken(targetPath, handle.ownStat);
    if (tok.status !== 'ok' || tok.token !== handle.token) {
      return;
    }
    if (process.platform === 'win32') {
      // Close before unlink on Windows NTFS to avoid STATUS_DELETE_PENDING EPERM.
      closeFd();
    }
    try {
      fs.unlinkSync(targetPath);
    } catch (err) {
      if (err?.code !== 'ENOENT') throw err;
    }
  } finally {
    closeFd();
  }
}

function tryReclaimStaleLock(lockPath, observedStat, observedToken, staleMs, nowFn) {
  const reclaimPath = `${lockPath}.reclaim`;
  const reclaimToken = crypto.randomBytes(16).toString('hex');
  let reclaimHandle = null;
  try {
    reclaimHandle = tryCreateOwnedLock(reclaimPath, reclaimToken, nowFn);
  } catch (err) {
    if (err?.code !== 'EEXIST') throw err;
    let rst;
    try {
      rst = fs.lstatSync(reclaimPath, { bigint: true });
    } catch (statErr) {
      if (statErr?.code === 'ENOENT') return false;
      throw statErr;
    }
    if (rst.isSymbolicLink() || !rst.isFile()) {
      fail(`Refusing non-regular reclaim lock path: ${reclaimPath}`);
    }
    // Recover from an orphaned .reclaim sidecar (e.g., SIGKILL/OOM of a prior reclaimer)
    // without spawning recursive .reclaim.reclaim files.
    if (readNow(nowFn) - Number(rst.mtimeMs) > staleMs) {
      const rtok = readLockToken(reclaimPath, rst);
      if (rtok.status === 'ok') {
        try {
          const rst2 = fs.lstatSync(reclaimPath, { bigint: true });
          if (
            !rst2.isSymbolicLink() &&
            rst2.isFile() &&
            sameBigIntInode(rst, rst2) &&
            readNow(nowFn) - Number(rst2.mtimeMs) > staleMs
          ) {
            fs.unlinkSync(reclaimPath);
          }
        } catch (unlinkErr) {
          if (unlinkErr?.code !== 'ENOENT') throw unlinkErr;
        }
      }
    }
    return false;
  }

  let primaryErr = null;
  let hasPrimaryErr = false;
  let releaseError = null;
  let hasReleaseError = false;
  let reclaimed = false;
  const inspectAndUnlink = () => {
    let cur;
    try {
      cur = fs.lstatSync(lockPath, { bigint: true });
    } catch (err) {
      if (err?.code === 'ENOENT') {
        return true;
      }
      throw err;
    }
    if (cur.isSymbolicLink() || !cur.isFile()) {
      fail(`Refusing non-regular lock path: ${lockPath}`);
    }
    if (!sameBigIntInode(cur, observedStat)) {
      return false;
    }
    if (readNow(nowFn) - Number(cur.mtimeMs) <= staleMs) {
      return false;
    }
    const recheckTok = readLockToken(lockPath, observedStat);
    if (recheckTok.status === 'missing') {
      return true;
    }
    if (recheckTok.status !== 'ok' || recheckTok.token !== observedToken) {
      return false;
    }
    try {
      fs.unlinkSync(lockPath);
    } catch (err) {
      if (err?.code !== 'ENOENT') throw err;
    }
    return true;
  };
  try {
    reclaimed = inspectAndUnlink();
  } catch (err) {
    primaryErr = err;
    hasPrimaryErr = true;
  } finally {
    try {
      releaseOwnedLock(reclaimPath, reclaimHandle);
    } catch (releaseErr) {
      if (hasPrimaryErr) {
        log(
          `Warning: failed releasing reclaim lock ${reclaimPath}: ${releaseErr?.message || releaseErr}`,
        );
      } else {
        releaseError = releaseErr;
        hasReleaseError = true;
      }
    }
  }
  if (hasPrimaryErr) throw primaryErr;
  if (hasReleaseError) throw releaseError;
  return reclaimed;
}

export function withFileLock(
  lockPath,
  fn,
  {
    timeoutMs = DEFAULT_LOCK_TIMEOUT_MS,
    staleMs = DEFAULT_LOCK_STALE_MS,
    pollMs = DEFAULT_LOCK_POLL_MS,
    nowFn = Date.now,
  } = {},
) {
  if (!Number.isFinite(timeoutMs) || timeoutMs < 0) {
    fail(`Invalid lock timeoutMs: ${timeoutMs}`);
  }
  if (!Number.isFinite(staleMs) || staleMs <= 0) {
    fail(`Invalid lock staleMs: ${staleMs}`);
  }
  if (!Number.isFinite(pollMs) || pollMs < 1) {
    fail(`Invalid lock pollMs: ${pollMs}`);
  }

  const absLockPath = path.resolve(lockPath);
  const dir = path.dirname(absLockPath);
  guardNotSymlinkOrFileDir(dir);
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  ensureNonSymlinkDir(dir, 'lock directory');

  const token = crypto.randomBytes(16).toString('hex');
  // Use monotonic clock for wait deadlines by default so NTP jumps never stall/truncate waits.
  const useMonotonic = nowFn === Date.now;
  const clockNow = () => (useMonotonic ? performance.now() : readNow(nowFn));
  const deadline = clockNow() + timeoutMs;
  const remainingOrFail = () => {
    const remaining = deadline - clockNow();
    if (remaining <= 0) {
      fail(`Timed out after ${timeoutMs}ms waiting for lock: ${absLockPath}`);
    }
    return remaining;
  };
  let reclaimedRetryUsed = false;
  let handle = null;

  while (handle === null) {
    try {
      handle = tryCreateOwnedLock(absLockPath, token, nowFn);
    } catch (err) {
      if (err?.code !== 'EEXIST') throw err;
      let st;
      try {
        st = fs.lstatSync(absLockPath, { bigint: true });
      } catch (statErr) {
        if (statErr?.code === 'ENOENT') {
          remainingOrFail();
          continue;
        }
        throw statErr;
      }
      if (st.isSymbolicLink() || !st.isFile()) {
        fail(`Refusing non-regular lock path: ${absLockPath}`);
      }
      if (readNow(nowFn) - Number(st.mtimeMs) > staleMs) {
        const tok = readLockToken(absLockPath, st);
        if (tok.status === 'missing' || tok.status === 'changed') {
          remainingOrFail();
          continue;
        }
        if (tryReclaimStaleLock(absLockPath, st, tok.token, staleMs, nowFn)) {
          // Allow one immediate post-reclaim retry even when timeoutMs === 0.
          if (!reclaimedRetryUsed) {
            reclaimedRetryUsed = true;
            continue;
          }
          remainingOrFail();
          continue;
        }
      }
      const remaining = remainingOrFail();
      Atomics.wait(LOCK_SLEEP_BUF, 0, 0, Math.min(pollMs, Math.max(1, Math.ceil(remaining))));
    }
  }

  let primaryErr = null;
  let hasPrimaryErr = false;
  let releaseError = null;
  let hasReleaseError = false;
  let result;
  try {
    result = fn();
  } catch (err) {
    primaryErr = err;
    hasPrimaryErr = true;
  } finally {
    try {
      // If held close to staleMs, briefly serialize release under .reclaim when free to
      // narrow the race with a concurrent stale-lock reclaimer.
      let releaseGuard = null;
      const reclaimPath = `${absLockPath}.reclaim`;
      try {
        if (readNow(nowFn) - handle.acquiredAt >= staleMs / 2) {
          releaseGuard = tryCreateOwnedLock(reclaimPath, crypto.randomBytes(16).toString('hex'), nowFn);
        }
      } catch {
        releaseGuard = null;
      }
      try {
        releaseOwnedLock(absLockPath, handle);
      } finally {
        if (releaseGuard) {
          try {
            releaseOwnedLock(reclaimPath, releaseGuard);
          } catch {
            // ignore guard release error
          }
        }
      }
    } catch (releaseErr) {
      if (hasPrimaryErr) {
        log(`Warning: failed releasing lock ${absLockPath}: ${releaseErr?.message || releaseErr}`);
      } else {
        releaseError = releaseErr;
        hasReleaseError = true;
      }
    }
  }
  if (hasPrimaryErr) throw primaryErr;
  if (hasReleaseError) throw releaseError;
  return result;
}

function validateWarmKey(key) {
  if (typeof key !== 'string' || key.length === 0 || key.length > 256 || FORBIDDEN_STATE_KEYS.has(key)) {
    fail(`Invalid warm-state key: ${JSON.stringify(key)}`);
  }
}

function validateWarmStateOp(op) {
  if (!op || typeof op !== 'object' || Array.isArray(op)) {
    fail('Warm-state operation must be a JSON object.');
  }
  let valid;
  switch (op.op) {
    case 'clear':
      valid = { op: 'clear' };
      break;
    case 'set': {
      validateWarmKey(op.key);
      const entry = op.entry;
      if (
        !entry ||
        typeof entry !== 'object' ||
        Array.isArray(entry) ||
        typeof entry.sandboxId !== 'string' ||
        entry.sandboxId.length === 0 ||
        entry.sandboxId.length > MAX_WARM_SANDBOX_ID_LEN ||
        typeof entry.tier !== 'string' ||
        entry.tier.length === 0 ||
        entry.tier.length > MAX_WARM_TIER_LEN ||
        typeof entry.pausedAt !== 'string' ||
        entry.pausedAt.length === 0 ||
        entry.pausedAt.length > MAX_WARM_TIMESTAMP_LEN
      ) {
        fail(
          'Warm-state set operation requires bounded entry { sandboxId, tier, pausedAt }.',
        );
      }
      valid = {
        op: 'set',
        key: op.key,
        entry: { sandboxId: entry.sandboxId, tier: entry.tier, pausedAt: entry.pausedAt },
      };
      break;
    }
    case 'delete-if-match':
      validateWarmKey(op.key);
      if (
        typeof op.sandboxId !== 'string' ||
        op.sandboxId.length === 0 ||
        op.sandboxId.length > MAX_WARM_SANDBOX_ID_LEN
      ) {
        fail('Warm-state delete-if-match operation requires bounded non-empty sandboxId.');
      }
      valid = { op: 'delete-if-match', key: op.key, sandboxId: op.sandboxId };
      break;
    default:
      fail(`Unknown warm-state operation: ${JSON.stringify(op.op)}`);
  }
  if (Buffer.byteLength(JSON.stringify(valid), 'utf8') > MAX_WARM_OP_STDIN_BYTES) {
    fail(`Warm-state operation exceeds ${MAX_WARM_OP_STDIN_BYTES} byte limit.`);
  }
  return valid;
}

function applyWarmStateOp(statePath, op, { createDir = true } = {}) {
  const valid = validateWarmStateOp(op);
  if (valid.op === 'clear') {
    // Skip readWarmState so `cleanup --all` always recovers even from an oversized file.
    writeWarmStateAtomic(statePath, Object.create(null), { createDir });
    return;
  }
  const state = readWarmState(statePath);
  if (valid.op === 'set') {
    state[valid.key] = valid.entry;
  } else if (valid.op === 'delete-if-match') {
    if (state[valid.key]?.sandboxId === valid.sandboxId) {
      delete state[valid.key];
    }
  }
  writeWarmStateAtomic(statePath, state, { createDir });
}

function assertAllowedInternalWarmStatePath(statePathArg) {
  if (!statePathArg || !path.isAbsolute(statePathArg) || statePathArg.includes('\0')) {
    fail(`${INTERNAL_WARM_MUTATE_CMD} requires an absolute state file path.`);
  }
  if (statePathArg.split(/[\\/]/).some((seg) => seg === '.' || seg === '..')) {
    fail(`${INTERNAL_WARM_MUTATE_CMD} refuses relative segments in path: ${statePathArg}`);
  }
  const absStatePath = path.resolve(statePathArg);
  if (path.basename(absStatePath) !== WARM_STATE_FILENAME) {
    fail(`${INTERNAL_WARM_MUTATE_CMD} refuses non-${WARM_STATE_FILENAME} path: ${absStatePath}`);
  }
  const mainRoot = getMainRepoRoot();
  const cacheDir = path.join(mainRoot, '.e2b-cache');
  const allowedRoots = [os.tmpdir()];
  try {
    assertInsideRoot(mainRoot, cacheDir, { strictChild: true });
    assertNotSymlinkOrFileDir(cacheDir);
    allowedRoots.unshift(cacheDir);
  } catch {
    // Exclude symlinked or invalid .e2b-cache from allowed roots (R2-2).
  }
  let contained = false;
  for (const root of allowedRoots) {
    try {
      assertInsideRoot(root, absStatePath, { strictChild: true });
      contained = true;
      break;
    } catch {
      // try next allowed root
    }
  }
  if (!contained) {
    fail(
      `${INTERNAL_WARM_MUTATE_CMD} refuses state path outside .e2b-cache or tmpdir: ${absStatePath}`,
    );
  }
  return absStatePath;
}

function runInternalWarmStateMutate(statePathArg) {
  const absStatePath = assertAllowedInternalWarmStatePath(statePathArg);
  const dir = path.dirname(absStatePath);
  let dirStat;
  try {
    dirStat = fs.lstatSync(dir);
  } catch (err) {
    fail(`${INTERNAL_WARM_MUTATE_CMD} parent directory does not exist: ${dir} (${err?.message || err})`);
  }
  if (dirStat.isSymbolicLink() || !dirStat.isDirectory()) {
    fail(`${INTERNAL_WARM_MUTATE_CMD} refuses non-directory or symbolic link parent: ${dir}`);
  }
  const lockPath = `${absStatePath}.lock`;
  const lockStat = ensureAbsentOrRegularFile(lockPath, 'warm state lock file');
  if (!lockStat) {
    fail(`${INTERNAL_WARM_MUTATE_CMD} requires pre-created lock file: ${lockPath}`);
  }
  const raw = readFdBounded(0, MAX_WARM_OP_STDIN_BYTES, {
    label: 'Warm-state operation payload',
    retryEagain: true,
  }).toString('utf8');
  let parsed;
  try {
    parsed = JSON.parse(raw);
  } catch (err) {
    fail(`Invalid warm-state operation JSON: ${err?.message || err}`);
  }
  applyWarmStateOp(absStatePath, parsed, { createDir: false });
}

function runInternalInstallBinary(builtArg, dstArg) {
  if (!builtArg || !dstArg || !path.isAbsolute(builtArg) || !path.isAbsolute(dstArg)) {
    fail(`${INTERNAL_INSTALL_BIN_CMD} requires absolute <built> and <dst> paths.`);
  }
  const binName = validateBinName(path.basename(builtArg), INTERNAL_INSTALL_BIN_CMD);
  let dstDir;
  let skillDir;
  try {
    assertInsideRoot(REPO_ROOT, dstArg, { strictChild: true, allowLeafSymlink: true });
    dstDir = path.dirname(path.resolve(dstArg));
    skillDir = path.dirname(dstDir);
    if (path.basename(dstArg) !== binName || path.basename(dstDir) !== 'bin') {
      fail(`${INTERNAL_INSTALL_BIN_CMD} refuses unexpected destination path: ${dstArg}`);
    }
    assertInsideRoot(REPO_ROOT, skillDir, { strictChild: true });
    ensureNonSymlinkDir(skillDir, 'skill directory');
    ensureNonSymlinkDir(path.join(skillDir, 'rust'), 'skill rust directory');
  } catch (err) {
    if (err instanceof BuildExitError) throw err;
    fail(`${INTERNAL_INSTALL_BIN_CMD} invalid destination (${dstArg}): ${err?.message || err}`);
  }
  if (!ensureAbsentOrRegularFile(path.join(skillDir, 'rust', 'Cargo.toml'), 'skill Cargo.toml')) {
    fail(`${INTERNAL_INSTALL_BIN_CMD} missing Cargo.toml for destination: ${dstArg}`);
  }
  guardNotSymlinkOrFileDir(dstDir);

  const mainRoot = getMainRepoRoot();
  const sharedTarget = path.join(mainRoot, '.cargo-target');
  const releaseDir = path.join(sharedTarget, 'release');
  try {
    assertInsideRoot(mainRoot, sharedTarget, { strictChild: true });
    assertNotSymlinkOrFileDir(sharedTarget);
    assertNotSymlinkOrFileDir(releaseDir);
    const realBuilt = assertInsideRoot(releaseDir, builtArg, { strictChild: true });
    if (path.dirname(realBuilt) !== fs.realpathSync(releaseDir)) {
      fail(`${INTERNAL_INSTALL_BIN_CMD} refuses nested artifact path: ${builtArg}`);
    }
  } catch (err) {
    if (err instanceof BuildExitError) throw err;
    fail(err?.message || String(err));
  }
  if (!ensureAbsentOrRegularFile(path.join(sharedTarget, 'cargo.lock'), 'cargo lock file')) {
    fail(`${INTERNAL_INSTALL_BIN_CMD} requires pre-created cargo.lock under ${sharedTarget}`);
  }
  installBinarySafely(builtArg, dstArg);
}

/**
 * Mutates `warm-sandboxes.json` under an exclusive fail-closed lock.
 * Note: `useLockf: true` (persistent kernel `flock(2)` file) and `useLockf: false`
 * (`O_EXCL` lockfile) use incompatible semantics and MUST NOT be mixed on the same `statePath`.
 */
export function mutateWarmState(
  op,
  {
    statePath = getWarmStatePath(),
    timeoutMs = DEFAULT_LOCK_TIMEOUT_MS,
    staleMs = DEFAULT_LOCK_STALE_MS,
    pollMs = DEFAULT_LOCK_POLL_MS,
    useLockf = hasDarwinLockf(),
  } = {},
) {
  const validOp = validateWarmStateOp(op);
  if (
    !Number.isFinite(timeoutMs) ||
    timeoutMs < 0 ||
    timeoutMs > MAX_LOCKF_TIMEOUT_SEC * 1000
  ) {
    fail(`Invalid lock timeoutMs: ${timeoutMs} (expected 0..=${MAX_LOCKF_TIMEOUT_SEC * 1000})`);
  }
  const absStatePath = path.resolve(statePath);
  if (path.basename(absStatePath) !== WARM_STATE_FILENAME) {
    fail(`warm-state mutation requires filename ${WARM_STATE_FILENAME}: ${absStatePath}`);
  }
  const dir = path.dirname(absStatePath);
  guardNotSymlinkOrFileDir(dir);
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  ensureNonSymlinkDir(dir, 'warm state directory');
  ensureAbsentOrRegularFile(absStatePath, 'warm state file');
  const lockPath = `${absStatePath}.lock`;
  ensureAbsentOrRegularFile(lockPath, 'warm state lock file');

  if (useLockf) {
    const timeoutSec = Math.min(MAX_LOCKF_TIMEOUT_SEC, Math.max(0, Math.ceil(timeoutMs / 1000)));
    const scriptPath = fs.realpathSync(__filename);
    const lockFd = openLockFileNoFollow(lockPath, 'warm state lock file');
    try {
      const res = spawnSync(
        LOCKF_BIN,
        [
          '-s',
          '-t',
          String(Math.trunc(timeoutSec)),
          '/dev/fd/3',
          process.execPath,
          scriptPath,
          INTERNAL_WARM_MUTATE_CMD,
          absStatePath,
        ],
        {
          input: JSON.stringify(validOp),
          encoding: 'utf8',
          stdio: ['pipe', 'ignore', 'pipe', lockFd],
        },
      );
      if (res.error) {
        fail(`Failed to spawn ${LOCKF_BIN}: ${res.error.message}`);
      }
      if (res.status === LOCKF_EX_TEMPFAIL) {
        fail(`Timed out waiting for warm-state lock (${lockPath}) after ${timeoutSec}s.`);
      }
      if (res.signal) {
        fail(`Warm-state lock helper terminated by signal ${res.signal}.`);
      }
      if (res.status !== 0) {
        const detail = (res.stderr || '').trim() || `exit ${res.status}`;
        fail(`Warm-state update failed: ${detail}`);
      }
      if (res.stderr) {
        process.stderr.write(res.stderr);
      }
    } finally {
      try {
        fs.closeSync(lockFd);
      } catch {
        // ignore close failure
      }
    }
    return;
  }

  withFileLock(lockPath, () => applyWarmStateOp(absStatePath, validOp), {
    timeoutMs,
    staleMs,
    pollMs,
  });
}

function stripTomlLineComment(line) {
  let inSingle = false;
  let inDouble = false;
  let escaped = false;
  for (let i = 0; i < line.length; i++) {
    const ch = line[i];
    if (inSingle) {
      if (ch === "'") inSingle = false;
      continue;
    }
    if (inDouble) {
      if (escaped) {
        escaped = false;
      } else if (ch === '\\') {
        escaped = true;
      } else if (ch === '"') {
        inDouble = false;
      }
      continue;
    }
    if (ch === "'") inSingle = true;
    else if (ch === '"') inDouble = true;
    else if (ch === '#') return line.slice(0, i);
  }
  return line;
}

export function parseCargoTomlBinName(tomlText) {
  let section = '';
  let binName = null;
  let pkgName = null;
  for (const rawLine of tomlText.split(/\r?\n/)) {
    const line = stripTomlLineComment(rawLine).trim();
    if (!line) continue;
    if (line.startsWith('[[')) {
      const m = line.match(/^\[\[\s*([A-Za-z0-9_.-]+)\s*\]\]$/);
      section = m ? `[[${m[1]}]]` : '';
      continue;
    }
    if (line.startsWith('[')) {
      const m = line.match(/^\[\s*([A-Za-z0-9_.-]+)\s*\]$/);
      section = m ? `[${m[1]}]` : '';
      continue;
    }
    if (section !== '[[bin]]' && section !== '[package]') continue;
    const kv = line.match(/^name\s*=\s*(?:"([^"]+)"|'([^']+)')\s*$/);
    if (!kv) continue;
    const val = kv[1] ?? kv[2];
    if (section === '[[bin]]' && binName === null) {
      binName = val;
    } else if (section === '[package]' && pkgName === null) {
      pkgName = val;
    }
  }
  return binName ?? pkgName;
}

function detectBinName(rustDir, requestedBin) {
  if (requestedBin) return validateBinName(requestedBin, '--bin');
  const cargoToml = fs.readFileSync(path.join(rustDir, 'Cargo.toml'), 'utf8');
  const detected = parseCargoTomlBinName(cargoToml);
  if (!detected) return null;
  return validateBinName(detected, 'Cargo.toml');
}

export function installBinarySafely(
  srcPath,
  dstPath,
  { platformKey = resolveEffectivePlatformKey(), skipCodesign = false, spawnFn = spawnSync } = {},
) {
  let srcStat;
  try {
    srcStat = fs.lstatSync(srcPath);
  } catch (err) {
    if (err?.code === 'ENOENT') {
      fail(`Expected built binary not found: ${srcPath}`);
    }
    fail(`Cannot stat built binary ${srcPath}: ${err?.message || err}`);
  }
  if (srcStat.isSymbolicLink() || !srcStat.isFile()) {
    fail(`Expected built binary to be a non-symlink regular file: ${srcPath}`);
  }
  const dstDir = path.resolve(path.dirname(dstPath));
  guardNotSymlinkOrFileDir(dstDir);
  try {
    // Reuse shared atomic installer (C-01: unlink old inode + /usr/bin/codesign on darwin-arm64).
    installBinaryAtomic(srcPath, dstPath, { platformKey, skipCodesign, spawnFn });
  } catch (err) {
    fail(err?.message || String(err));
  }
  if (process.platform === 'darwin' && isDarwinArm64(platformKey) && !skipCodesign) {
    log(`Signed macOS binary: ${dstPath}`);
  }
}

function sanitizedLocalCargoEnv(sharedTarget) {
  const env = { ...process.env, CARGO_TARGET_DIR: sharedTarget };
  delete env.E2B_API_KEY;
  delete env.E2B_ACCESS_TOKEN;
  return env;
}

function runLocalCargo(skillDir, rustDir, mode, binName, reason) {
  log(`Running LOCAL build (${reason}) for ${formatSkillLabel(skillDir)} [mode=${mode}]`);
  const mainRoot = getMainRepoRoot();
  const sharedTarget = path.join(mainRoot, '.cargo-target');
  try {
    assertInsideRoot(mainRoot, sharedTarget, { strictChild: true });
    assertNotSymlinkOrFileDir(sharedTarget);
  } catch (err) {
    fail(err?.message || String(err));
  }
  fs.mkdirSync(sharedTarget, { recursive: true });
  ensureNonSymlinkDir(sharedTarget, 'shared cargo target directory');
  guardNotSymlinkOrFileDir(path.join(sharedTarget, 'release'));
  const lockFile = path.join(sharedTarget, 'cargo.lock');
  const manifestPath = path.join(rustDir, 'Cargo.toml');

  const needsInstall = mode === 'release' || mode === 'all';
  const resolvedBin = needsInstall ? detectBinName(rustDir, binName) : null;
  if (needsInstall && !resolvedBin) {
    fail(
      `Could not determine binary name from ${manifestPath} (workspace manifest?); pass --bin <name>.`,
    );
  }

  const steps = [];
  if (mode === 'fmt') {
    steps.push(['cargo', 'fmt', '--all', '--manifest-path', manifestPath, '--', '--check']);
  } else if (mode === 'check') {
    steps.push(['cargo', 'check', '-q', '--manifest-path', manifestPath]);
  } else if (mode === 'clippy') {
    steps.push([
      'cargo',
      'clippy',
      '-q',
      '--manifest-path',
      manifestPath,
      '--all-targets',
      '--',
      '-D',
      'warnings',
    ]);
  } else if (mode === 'check-all') {
    steps.push(['cargo', 'fmt', '--all', '--manifest-path', manifestPath, '--', '--check']);
    steps.push([
      'cargo',
      'clippy',
      '-q',
      '--manifest-path',
      manifestPath,
      '--all-targets',
      '--',
      '-D',
      'warnings',
    ]);
  } else if (mode === 'test') {
    steps.push(['cargo', 'test', '-q', '--manifest-path', manifestPath]);
  } else if (mode === 'release') {
    steps.push(['cargo', 'build', '-q', '--release', '--manifest-path', manifestPath]);
  } else if (mode === 'all') {
    steps.push(['cargo', 'fmt', '--all', '--manifest-path', manifestPath, '--', '--check']);
    steps.push([
      'cargo',
      'clippy',
      '-q',
      '--manifest-path',
      manifestPath,
      '--all-targets',
      '--',
      '-D',
      'warnings',
    ]);
    steps.push(['cargo', 'test', '-q', '--manifest-path', manifestPath]);
    steps.push(['cargo', 'build', '-q', '--release', '--manifest-path', manifestPath]);
  }

  const hasLockf = hasDarwinLockf();
  const env = sanitizedLocalCargoEnv(sharedTarget);
  let dstPath = null;
  if (resolvedBin) {
    dstPath = path.join(skillDir, 'bin', resolvedBin);
    const dstDir = path.dirname(dstPath);
    try {
      assertInsideRoot(skillDir, dstDir, { strictChild: true });
      assertNotSymlinkOrFileDir(dstDir);
    } catch (err) {
      fail(err?.message || String(err));
    }
  }

  if (hasLockf) {
    const shQuote = (s) => `'${s.replace(/'/g, "'\\''")}'`;
    const serializedSteps = steps.map((cmd) => cmd.map(shQuote).join(' ')).join(' && ');
    let fullShell = serializedSteps;
    if (resolvedBin && dstPath) {
      const built = path.join(sharedTarget, 'release', resolvedBin);
      const scriptPath = fs.realpathSync(__filename);
      // Execute unified installBinarySafely while still holding lockf so both cross-worktree
      // .cargo-target reads and same-worktree binary installs stay strictly serialized (B-02).
      fullShell +=
        ` && ${shQuote(process.execPath)} ${shQuote(scriptPath)}` +
        ` ${shQuote(INTERNAL_INSTALL_BIN_CMD)} ${shQuote(built)} ${shQuote(dstPath)}`;
    }
    const lockFd = openLockFileNoFollow(lockFile, 'cargo lock file');
    try {
      const res = spawnSync(LOCKF_BIN, ['-s', '/dev/fd/3', '/bin/sh', '-c', fullShell], {
        cwd: rustDir,
        env,
        stdio: ['inherit', 'inherit', 'inherit', lockFd],
      });
      if (res.error) fail(`Failed to spawn ${LOCKF_BIN}: ${res.error.message}`);
      if (res.status !== 0) {
        fail(`Local build failed with exit code ${res.status ?? 1}`, res.status ?? 1);
      }
      log(`Local build completed under shared lockf (${sharedTarget}).`);
    } finally {
      try {
        fs.closeSync(lockFd);
      } catch {
        // ignore close failure
      }
    }
  } else {
    for (const [bin, ...cmdArgs] of steps) {
      const res = spawnSync(bin, cmdArgs, { cwd: rustDir, env, stdio: 'inherit' });
      if (res.error) fail(`Failed to spawn ${bin}: ${res.error.message}`);
      if (res.status !== 0) {
        fail(`Local cargo command failed with exit code ${res.status ?? 1}`, res.status ?? 1);
      }
    }
    if (resolvedBin && dstPath) {
      const built = path.join(sharedTarget, 'release', resolvedBin);
      installBinarySafely(built, dstPath);
    }
    log(`Local build completed (${sharedTarget}).`);
  }
}

function createSourceTarball(rustDir) {
  const tmpTar = path.join(os.tmpdir(), `mochan-rust-src-${process.pid}-${Date.now()}.tar.gz`);
  try {
    const res = spawnSync(
      'tar',
      ['--exclude=target', '--exclude=.git', '-czf', tmpTar, '-C', rustDir, '.'],
      { encoding: 'utf8', env: { ...process.env, COPYFILE_DISABLE: '1' } },
    );
    if (res.error || res.status !== 0) {
      const detail = res.error ? res.error.message : res.stderr || '';
      fail(`Failed to archive ${rustDir}: ${detail}`);
    }
    return fs.readFileSync(tmpTar);
  } finally {
    try {
      if (fs.existsSync(tmpTar)) fs.unlinkSync(tmpTar);
    } catch {
      // ignore
    }
  }
}

function buildRemoteShellCommand(mode, skillName, includeLinuxRelease) {
  const shared =
    'export RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH CARGO_TERM_COLOR=always; cd /workspace/src';
  switch (mode) {
    case 'fmt':
      return `${shared} && cargo fmt --all -- --check`;
    case 'check':
      return `${shared} && cargo check`;
    case 'clippy':
      return `${shared} && cargo clippy --all-targets -- -D warnings`;
    case 'check-all':
      return `${shared} && cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings`;
    case 'test':
      return `${shared} && cargo test`;
    case 'release':
      return `${shared} && cargo build --release`;
    case 'all':
      return includeLinuxRelease
        ? `${shared} && cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test && cargo build --release`
        : `${shared} && cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test`;
    default:
      fail(`Unsupported mode '${mode}' for ${skillName}`);
  }
}

function escapeRegExp(str) {
  return str.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

export function parseTemplateListOutput(stdout) {
  // Strip ANSI escapes; `e2b template list` formats names as `<project>/<template-name>` or `<template-name>`.
  const clean = (stdout || '').replace(/\x1b\[[0-9;]*[A-Za-z]/g, '');
  const found = [];
  for (const t of Object.values(TIERS)) {
    const re = new RegExp(`(?:^|[\\s/])${escapeRegExp(t.name)}(?=[\\s,]|$)`, 'm');
    if (re.test(clean)) found.push(t.name);
  }
  return found;
}

function listAvailableTemplates(childEnv) {
  const res = spawnSync('e2b', ['template', 'list'], {
    encoding: 'utf8',
    env: childEnv,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  if (res.error || res.status !== 0) {
    const detail = res.error
      ? res.error.message
      : (res.stderr || res.stdout || '').trim();
    fail(`'e2b template list' failed: ${detail}`);
  }
  return parseTemplateListOutput(res.stdout || '');
}

function resolveTemplateForTier(desiredTier, availableTemplates) {
  const order =
    desiredTier === 'l'
      ? ['l', 'm', 's']
      : desiredTier === 'm'
        ? ['m', 's', 'l']
        : ['s', 'm', 'l'];
  for (const k of order) {
    if (availableTemplates.includes(TIERS[k].name)) {
      if (k !== desiredTier) {
        log(
          `Template ${TIERS[desiredTier].name} not built yet; falling back to available tier '${k}' (${TIERS[k].name}).`,
        );
      }
      return k;
    }
  }
  return null;
}

async function cmdTemplates(opts) {
  const tplDir = path.join(REPO_ROOT, 'scripts', 'e2b-templates');
  const dockerfileName = 'rust-builder.Dockerfile';
  const dockerfile = path.join(tplDir, dockerfileName);
  if (!fs.existsSync(dockerfile)) {
    fail(`Missing Dockerfile: ${dockerfile}`);
  }
  for (const key of opts.tiers) {
    if (!TIERS[key]) fail(`Unknown tier '${key}' (expected s|m|l)`);
  }
  const childEnv = opts.dryRun ? null : buildE2bChildEnv(resolveCloudCredentials());
  for (const key of opts.tiers) {
    const t = TIERS[key];
    const cliArgs = [
      'template',
      'create',
      t.name,
      '-p',
      tplDir,
      '-d',
      dockerfileName,
      '--cpu-count',
      String(t.cpu),
      '--memory-mb',
      String(t.memMb),
    ];
    log(`Building E2B template '${t.name}' (${t.cpu} vCPU / ${t.memMb} MiB)...`);
    if (opts.dryRun) {
      log(`[dry-run] e2b ${cliArgs.join(' ')}`);
      continue;
    }
    const res = spawnSync('e2b', cliArgs, {
      cwd: tplDir,
      env: childEnv,
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    writeSanitizedSubprocessOutput(res);
    if (res.error) fail(`Failed to spawn e2b: ${res.error.message}`);
    if (res.status !== 0) {
      log(
        `Template '${t.name}' build exited ${res.status} (account tier limits may cap higher CPU/RAM specs).`,
      );
      if (opts.tiersExplicit || key === 's' || key === 'm') {
        fail(`Template '${t.name}' build failed`, res.status ?? 1);
      }
    }
  }
}

async function cmdStatus() {
  const childEnv = buildE2bChildEnv(resolveCloudCredentials());
  const res = spawnSync('e2b', ['sandbox', 'list', '-s', 'running,paused'], {
    env: childEnv,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  writeSanitizedSubprocessOutput(res);
  if (res.error) fail(`Failed to spawn e2b: ${res.error.message}`);
  const warm = readWarmState();
  const keys = Object.keys(warm);
  if (keys.length > 0) {
    log(`Local warm sandbox cache (${getWarmStatePath()}): ${JSON.stringify(warm)}`);
  } else {
    log(`Local warm sandbox cache (${getWarmStatePath()}): empty`);
  }
  if (res.status !== 0) {
    fail(`'e2b sandbox list' exited ${res.status}`, res.status ?? 1);
  }
}

async function cmdCleanup(opts) {
  const childEnv = buildE2bChildEnv(resolveCloudCredentials());
  const states = opts.all ? 'running,paused' : 'running';
  log(`Listing & cleaning E2B sandboxes (states=${states})...`);
  const killArgs = ['sandbox', 'kill', '-a', '-s', states, '-m', 'repo=mochan-skills'];
  const res = spawnSync('e2b', killArgs, {
    env: childEnv,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  writeSanitizedSubprocessOutput(res);
  if (res.error) fail(`Failed to spawn e2b: ${res.error.message}`);
  if (res.status !== 0) {
    fail(
      `'e2b sandbox kill' failed with exit code ${res.status}; keeping warm cache intact.`,
      res.status ?? 1,
    );
  }
  if (hasKilledSandboxOutput(res.stdout)) {
    emitE2bBuildSignal();
  }
  if (opts.all) {
    mutateWarmState({ op: 'clear' });
  }
  log('Post-cleanup sandbox check:');
  const listRes = spawnSync('e2b', ['sandbox', 'list', '-s', 'running,paused'], {
    env: childEnv,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  writeSanitizedSubprocessOutput(listRes);
  if (listRes.error || listRes.status !== 0) {
    fail(`Post-cleanup 'e2b sandbox list' failed`, listRes.status ?? 1);
  }
}

async function cmdBuild(opts) {
  if (!opts.skill) fail('Missing --skill <dir> (e.g. --skill tri-orchestrator)');
  if (!VALID_MODES.has(opts.mode)) {
    fail(`Invalid --mode '${opts.mode}' (expected: ${[...VALID_MODES].join(', ')})`);
  }

  const skillDir = resolveSkillDir(opts.skill);
  const rustDir = path.join(skillDir, 'rust');
  if (!fs.existsSync(path.join(rustDir, 'Cargo.toml'))) {
    fail(`Missing ${path.join(rustDir, 'Cargo.toml')}`);
  }

  const needsBinaryInstall = opts.mode === 'release' || opts.mode === 'all';
  const resolvedBin = needsBinaryInstall ? detectBinName(rustDir, opts.bin) : null;
  if (needsBinaryInstall && !resolvedBin) {
    fail(
      `Could not determine binary name from ${path.join(rustDir, 'Cargo.toml')}; pass --bin <name>.`,
    );
  }

  const { bytes: srcBytes, rsLines } = walkRustStats(rustDir);
  const desiredTier = selectTier(opts, rsLines);
  const est = estimateDiskGb(desiredTier, opts.mode, srcBytes, opts);
  const timeoutSec = opts.timeoutSec ?? (opts.keepWarm ? 300 : 600);

  log(
    `Plan: skill=${formatSkillLabel(skillDir)} mode=${opts.mode} rs_lines=${rsLines} tier=${desiredTier} (${TIERS[desiredTier].cpu}vCPU/${TIERS[desiredTier].memMb}MiB) est_disk=${est.totalGb}GB/${DISK_LIMIT_GB}GB keep_warm=${opts.keepWarm} timeout=${timeoutSec}s`,
  );

  // Gate 1: Explicit local override
  if (opts.forceLocal) {
    if (opts.dryRun) {
      log('[dry-run] Would execute locally (--force-local).');
      return;
    }
    runLocalCargo(skillDir, rustDir, opts.mode, resolvedBin, '--force-local');
    return;
  }

  // Gate 1b: On macOS, `--mode release` produces native Mach-O directly locally (E2B is Linux x86_64).
  if (opts.mode === 'release' && process.platform === 'darwin') {
    if (opts.dryRun) {
      const willSign = isDarwinArm64(resolveEffectivePlatformKey());
      log(
        `[dry-run] On macOS, --mode release builds native Mach-O locally${willSign ? ' + codesign' : ''}.`,
      );
      return;
    }
    runLocalCargo(skillDir, rustDir, 'release', resolvedBin, 'native macOS Mach-O release');
    return;
  }

  // Gate 2: Pre-flight 10GB disk threshold -> automatic local fallback
  if (est.totalGb >= DISK_FALLBACK_THRESHOLD_GB) {
    const reason = `estimated disk ${est.totalGb}GB >= ${DISK_FALLBACK_THRESHOLD_GB}GB threshold (10GB E2B cap)`;
    log(`10GB DISK GATE TRIGGERED: ${reason} -> falling back to local build.`);
    if (opts.dryRun) {
      log('[dry-run] Would execute locally due to 10GB disk gate.');
      return;
    }
    runLocalCargo(skillDir, rustDir, opts.mode, resolvedBin, reason);
    return;
  }

  if (opts.dryRun) {
    log(
      `[dry-run] Would run on E2B template '${TIERS[desiredTier].name}' (onTimeout=${opts.keepWarm ? 'pause' : 'kill'}), then ${opts.keepWarm ? 'pause' : 'kill'} immediately.`,
    );
    return;
  }

  const creds = resolveCloudCredentials();
  const childEnv = buildE2bChildEnv(creds);
  const availableTemplates = listAvailableTemplates(childEnv);
  const activeTierKey = resolveTemplateForTier(desiredTier, availableTemplates);
  if (!activeTierKey) {
    fail(
      `No mochan-rust-* E2B templates found. Run 'make e2b-templates' first, or pass --force-local.`,
    );
  }

  const tierCfg = TIERS[activeTierKey];
  const { Sandbox, NotEnoughSpaceError } = await loadE2bSdk();
  const authOpts = resolveE2bAuthOpts(creds);

  let sandbox = null;
  let finalState = 'none';
  let shutdownPromise = null;
  let fallbackToLocalReason = null;
  let buildFailed = false;
  let interrupted = false;
  let interruptExitCode = 130;
  const startedAt = Date.now();
  const warmKey = `${formatSkillLabel(skillDir)}:${activeTierKey}`;

  const tryClearWarmKey = (sid) => {
    try {
      mutateWarmState({ op: 'delete-if-match', key: warmKey, sandboxId: sid });
    } catch (err) {
      log(`Warning: failed clearing warm cache for ${sid}: ${err?.message || err}`);
    }
  };

  const shutdownSandbox = (forceKill = false) => {
    if (!sandbox) return Promise.resolve();
    if (shutdownPromise) return shutdownPromise;
    const activeSandbox = sandbox;
    const sid = activeSandbox.sandboxId;
    const shouldPause = opts.keepWarm && !forceKill && !buildFailed && !interrupted;
    shutdownPromise = (async () => {
      if (shouldPause) {
        try {
          log(`Pausing sandbox ${sid} (--keep-warm)...`);
          await activeSandbox.pause();
          finalState = 'paused';
        } catch (err) {
          log(`Warning during sandbox pause (${sid}): ${err?.message || err}`);
          try {
            await activeSandbox.kill();
            finalState = 'killed-fallback';
          } catch (killErr) {
            log(`Warning during fallback sandbox kill (${sid}): ${killErr?.message || killErr}`);
            finalState = 'shutdown-error';
            return;
          }
          tryClearWarmKey(sid);
          return;
        }
        try {
          mutateWarmState({
            op: 'set',
            key: warmKey,
            entry: {
              sandboxId: sid,
              tier: activeTierKey,
              pausedAt: new Date().toISOString(),
            },
          });
        } catch (cacheErr) {
          // Kill the paused sandbox rather than leaving an untracked billable instance.
          log(
            `Warning: paused sandbox ${sid} could not be recorded in warm cache (${cacheErr?.message || cacheErr}); killing to prevent leak.`,
          );
          try {
            await activeSandbox.kill();
            finalState = 'killed-fallback';
          } catch (killErr) {
            log(`Warning during fallback sandbox kill (${sid}): ${killErr?.message || killErr}`);
            finalState = 'shutdown-error';
            return;
          }
          tryClearWarmKey(sid);
        }
      } else {
        try {
          log(`Killing sandbox ${sid}...`);
          await activeSandbox.kill();
          finalState = 'killed';
        } catch (err) {
          log(`Warning during sandbox kill (${sid}): ${err?.message || err}`);
          try {
            await activeSandbox.kill();
            finalState = 'killed-fallback';
          } catch (killErr) {
            log(`Warning during fallback sandbox kill (${sid}): ${killErr?.message || killErr}`);
            finalState = 'shutdown-error';
            return;
          }
        }
        tryClearWarmKey(sid);
      }
    })();
    return shutdownPromise;
  };

  const signalExitCodes = { SIGINT: 130, SIGTERM: 143, SIGHUP: 129 };
  const onSignal = (sig) => {
    interrupted = true;
    interruptExitCode = signalExitCodes[sig] ?? 130;
    log(`Received ${sig}; waiting for E2B sandbox shutdown before exit...`);
    if (sandbox) {
      shutdownSandbox(true).finally(() => {
        emitE2bBuildSignal();
        process.exit(interruptExitCode);
      });
    }
    // If Sandbox.create/connect is still in flight, the await site checks `interrupted` and kills immediately.
  };
  process.on('SIGINT', onSignal);
  process.on('SIGTERM', onSignal);
  process.on('SIGHUP', onSignal);

  const isEnospcError = (err, extraText = '') => {
    const errText = `${err?.message || ''} ${err?.stderr || ''} ${err?.stdout || ''} ${extraText}`;
    return (
      (NotEnoughSpaceError && err instanceof NotEnoughSpaceError) ||
      /No space left on device|ENOSPC/i.test(errText)
    );
  };

  try {
    // Reuse paused warm sandbox if --keep-warm requested and record exists
    const warm = readWarmState();
    if (opts.keepWarm && warm[warmKey]?.sandboxId) {
      const prevId = warm[warmKey].sandboxId;
      try {
        log(`Resuming warm sandbox ${prevId} (${tierCfg.name})...`);
        const connected = await Sandbox.connect(prevId, {
          ...authOpts,
          timeoutMs: timeoutSec * 1000,
        });
        sandbox = connected;
        if (interrupted) {
          await shutdownSandbox(true);
          emitE2bBuildSignal();
          process.exit(interruptExitCode);
        }
      } catch (err) {
        log(`Warm sandbox ${prevId} unavailable (${err?.message || err}); creating fresh sandbox.`);
        tryClearWarmKey(prevId);
      }
    }

    if (!sandbox) {
      if (interrupted) process.exit(interruptExitCode);
      log(
        `Creating E2B sandbox from '${tierCfg.name}' (${tierCfg.cpu}vCPU/${tierCfg.memMb}MiB, timeout=${timeoutSec}s, onTimeout=${opts.keepWarm ? 'pause' : 'kill'})...`,
      );
      const created = await Sandbox.create(tierCfg.name, {
        ...authOpts,
        timeoutMs: timeoutSec * 1000,
        lifecycle: {
          onTimeout: opts.keepWarm ? 'pause' : 'kill',
          autoResume: false,
        },
        metadata: {
          repo: 'mochan-skills',
          skill: formatSkillLabel(skillDir),
          tier: activeTierKey,
          mode: opts.mode,
        },
      });
      sandbox = created;
      if (interrupted) {
        await shutdownSandbox(true);
        emitE2bBuildSignal();
        process.exit(interruptExitCode);
      }
    }

    log(`Sandbox ready: ${sandbox.sandboxId}`);

    // Gate 3: Fail-closed live remote free disk check on /workspace (in MiB)
    const checkFreeMib = async () => {
      const df = await sandbox.commands.run("df -Pm /workspace | awk 'NR==2 {print $(NF-2)}'");
      const val = Number.parseInt((df.stdout || '').trim(), 10);
      return Number.isFinite(val) ? val : -1;
    };

    let freeMib = await checkFreeMib();
    if (freeMib < 0) {
      fallbackToLocalReason = 'unable to verify remote /workspace free disk space (fail-closed)';
      log(`10GB DISK RUNTIME GUARD: ${fallbackToLocalReason} -> killing sandbox & falling back local.`);
      await shutdownSandbox(true);
    } else {
      log(`Remote /workspace free disk before build: ${freeMib} MiB (~${(freeMib / 1024).toFixed(2)} GiB)`);
      if (freeMib < REMOTE_CLEANUP_MIN_FREE_MIB) {
        log(
          `Free disk < ${REMOTE_CLEANUP_MIN_FREE_MIB} MiB; pruning remote target caches...`,
        );
        await sandbox.commands.run(
          'rm -rf /workspace/src/target/debug/incremental /workspace/src/target/debug/deps /workspace/src/target/release /tmp/src.tar.gz',
        );
        freeMib = await checkFreeMib();
        log(`Remote /workspace free disk after prune: ${freeMib} MiB`);
      }
      if (freeMib < REMOTE_HARD_MIN_FREE_MIB) {
        fallbackToLocalReason = `remote /workspace free disk ${freeMib} MiB < ${REMOTE_HARD_MIN_FREE_MIB} MiB hard floor`;
        log(
          `10GB DISK RUNTIME GUARD: ${fallbackToLocalReason} -> killing sandbox & falling back local.`,
        );
        await shutdownSandbox(true);
      } else {
        const includeLinuxRelease =
          process.platform !== 'darwin' && (opts.mode === 'release' || opts.mode === 'all');
        const cmdTimeoutMs = Math.max(30, timeoutSec - 30) * 1000;

        try {
          const tarBuf = createSourceTarball(rustDir);
          log(
            `Uploading ${(tarBuf.length / 1024).toFixed(1)} KiB source archive to /tmp/src.tar.gz...`,
          );
          await sandbox.files.write('/tmp/src.tar.gz', new Uint8Array(tarBuf));
          await sandbox.commands.run(
            'mkdir -p /workspace/src && find /workspace/src -mindepth 1 -maxdepth 1 ! -name target -exec rm -rf {} + && tar -xzf /tmp/src.tar.gz -C /workspace/src && rm -f /tmp/src.tar.gz',
          );

          const remoteCmd = buildRemoteShellCommand(
            opts.mode,
            formatSkillLabel(skillDir),
            includeLinuxRelease,
          );
          log(`Executing remote command: ${remoteCmd}`);
          const runRes = await sandbox.commands.run(remoteCmd, {
            timeoutMs: cmdTimeoutMs,
            onStdout: (data) =>
              process.stdout.write(sanitizeE2bDiagnostic(data, activeRedactionSecret)),
            onStderr: (data) =>
              process.stderr.write(sanitizeE2bDiagnostic(data, activeRedactionSecret)),
          });
          if (runRes.exitCode !== 0) {
            const combined = `${runRes.stdout || ''}\n${runRes.stderr || ''}`;
            if (isEnospcError(null, combined)) {
              fallbackToLocalReason = 'remote build exhausted 10GB disk (ENOSPC)';
              log(
                `10GB DISK RUNTIME ENOSPC: ${fallbackToLocalReason} -> killing sandbox & falling back local.`,
              );
              await shutdownSandbox(true);
            } else {
              buildFailed = true;
              throw new BuildExitError(
                `Remote cargo command exited with code ${runRes.exitCode}`,
                runRes.exitCode,
              );
            }
          }
        } catch (err) {
          if (isEnospcError(err)) {
            fallbackToLocalReason = 'remote build exhausted 10GB disk (ENOSPC)';
            log(
              `10GB DISK RUNTIME ENOSPC: ${fallbackToLocalReason} -> killing sandbox & falling back local.`,
            );
            await shutdownSandbox(true);
          } else {
            buildFailed = true;
            if (typeof err?.exitCode === 'number' && err.exitCode !== 0) {
              throw new BuildExitError(
                `Remote cargo command failed with exit code ${err.exitCode}`,
                err.exitCode,
              );
            }
            throw err;
          }
        }

        if (!fallbackToLocalReason) {
          const afterMib = await checkFreeMib();
          log(
            `Remote /workspace free disk after build: ${afterMib} MiB (~${(afterMib / 1024).toFixed(2)} GiB)`,
          );

          if (includeLinuxRelease && resolvedBin) {
            const remoteBin = `/workspace/src/target/release/${resolvedBin}`;
            log(`Downloading Linux release binary from ${remoteBin}...`);
            const bytes = await sandbox.files.read(remoteBin, { format: 'bytes' });
            const tmpBin = path.join(os.tmpdir(), `${resolvedBin}-${process.pid}-${Date.now()}`);
            try {
              fs.writeFileSync(tmpBin, Buffer.from(bytes));
              const dst = path.join(skillDir, 'bin', resolvedBin);
              installBinarySafely(tmpBin, dst);
            } finally {
              try {
                if (fs.existsSync(tmpBin)) fs.unlinkSync(tmpBin);
              } catch {
                // ignore
              }
            }
          }
        }
      }
    }
  } catch (err) {
    buildFailed = true;
    throw err;
  } finally {
    process.off('SIGINT', onSignal);
    process.off('SIGTERM', onSignal);
    process.off('SIGHUP', onSignal);
    await shutdownSandbox(buildFailed || interrupted);
    const elapsedSec = ((Date.now() - startedAt) / 1000).toFixed(1);
    if (sandbox) {
      emitE2bBuildSignal();
      log(
        `SUMMARY sandbox=${sandbox.sandboxId} tier=${activeTierKey} elapsed=${elapsedSec}s final_state=${finalState}`,
      );
    }
  }

  if (fallbackToLocalReason) {
    runLocalCargo(skillDir, rustDir, opts.mode, resolvedBin, fallbackToLocalReason);
    return;
  }

  // On macOS host, `mode=all` runs heavy fmt/clippy/test in E2B and finishes with fast native Mach-O release + codesign.
  if (opts.mode === 'all' && process.platform === 'darwin') {
    const effKey = resolveEffectivePlatformKey();
    const signSuffix = isDarwinArm64(effKey) ? ' + ad-hoc codesign' : '';
    log(
      `E2B fmt/clippy/test passed; producing native ${effKey} release binary${signSuffix}...`,
    );
    runLocalCargo(skillDir, rustDir, 'release', resolvedBin, 'native macOS Mach-O release');
  }
}

async function main() {
  const rawArgs = process.argv.slice(2);
  if (rawArgs[0] === INTERNAL_WARM_MUTATE_CMD) {
    if (rawArgs.length !== 2) {
      fail(`${INTERNAL_WARM_MUTATE_CMD} expects exactly 1 path argument.`);
    }
    runInternalWarmStateMutate(rawArgs[1]);
    return;
  }
  if (rawArgs[0] === INTERNAL_INSTALL_BIN_CMD) {
    if (rawArgs.length !== 3) {
      fail(`${INTERNAL_INSTALL_BIN_CMD} expects exactly 2 path arguments (<built> <dst>).`);
    }
    runInternalInstallBinary(rawArgs[1], rawArgs[2]);
    return;
  }
  const opts = parseArgs(process.argv);
  switch (opts.cmd) {
    case 'build':
      await cmdBuild(opts);
      break;
    case 'templates':
      await cmdTemplates(opts);
      break;
    case 'status':
      await cmdStatus();
      break;
    case 'cleanup':
      await cmdCleanup(opts);
      break;
    default:
      fail(`Unknown subcommand '${opts.cmd}'. Use build | templates | status | cleanup.`);
  }
}

function isExecutedDirectly() {
  if (!process.argv[1]) return false;
  try {
    const a = fs.realpathSync(process.argv[1]);
    const b = fs.realpathSync(__filename);
    return process.platform === 'win32' ? a.toLowerCase() === b.toLowerCase() : a === b;
  } catch {
    const a = path.resolve(process.argv[1]);
    return process.platform === 'win32' ? a.toLowerCase() === __filename.toLowerCase() : a === __filename;
  }
}

if (isExecutedDirectly()) {
  main().catch((err) => {
    if (err instanceof BuildExitError) {
      process.stderr.write(
        `[e2b-build] ERROR: ${sanitizeE2bDiagnostic(err.message, activeRedactionSecret)}\n`,
      );
      process.exit(err.exitCode ?? 1);
    }
    process.stderr.write(
      `[e2b-build] ERROR: ${sanitizeE2bDiagnostic(err?.stack || err?.message || String(err), activeRedactionSecret)}\n`,
    );
    process.exit(1);
  });
}
