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
import {
  BuildExitError,
  buildCargoCommandSteps,
  buildRemoteCargoShellCommand,
  collectRustArchiveFiles,
  computeWarmSandboxKey,
  ensureAbsentOrRegularFileSync,
  getGitTopLevel,
  getMainRepoRoot as workspaceGetMainRepoRoot,
  isSameGitRepoFamily,
  parseCargoTomlBinName,
  parseCargoTomlPackageName,
  resolveCleanupRepoFilter,
  resolveLocalCacheLayout,
  resolveRustTarget,
  resolveXdgCacheBase,
  shQuote,
} from './lib/e2b-workspace.mjs';

export { parseCargoTomlBinName };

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
const BUILD_SUBCOMMAND_ALIASES = new Set(['fmt', 'check', 'clippy', 'check-all', 'test']);
const MAX_OAUTH_CONFIG_BYTES = 64 * 1024;

class CloudUnavailableError extends BuildExitError {
  constructor(message, code = 1) {
    super(message, code);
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

function failCloudUnavailable(msg, code = 1) {
  throw new CloudUnavailableError(sanitizeE2bDiagnostic(msg, activeRedactionSecret), code);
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
  e2b-rust [fmt|check|clippy|check-all|test|build] [options]
  node scripts/e2b-build.mjs build --skill <dir> [options]
  node scripts/e2b-build.mjs templates [--tiers s,m,l] [--dry-run]
  node scripts/e2b-build.mjs status
  node scripts/e2b-build.mjs cleanup [--all] [--repo <name> | --all-repos]

Target selection (mutually exclusive; defaults to current working directory):
  --skill <dir>               Skill directory inside mochan-skills containing rust/Cargo.toml
  --manifest <Cargo.toml>     Path to a standalone crate or workspace root Cargo.toml
  --cwd <dir>                 Directory containing Cargo.toml or rust/Cargo.toml

Build & test options:
  --mode <mode>               fmt | check | clippy | check-all | test | release | all (default: test)
  -p, --package <pkg>         Select workspace package (repeatable)
  --filter <expr>             Test filter passed to cargo test (modes: test, all)
  --release-test              Run cargo test --release (mode: test only)
  --bin <name>                Binary name to build/install on release/all
  --out-dir <dir>             Destination directory inside repo for built release binary (non-skill)
  --tier <s|m|l>              Override resource tier (auto-selected by workload if omitted)
  --cpu <N>                   Hint vCPU count (1..=64; maps to tier s=2, m=4, l=8)
  --mem <MB>                  Hint memory MiB (512..=65536; maps to tier s=2048, m=4096, l=8192)
  --keep-warm                 Pause sandbox after successful build instead of killing
  --timeout <sec>             Sandbox cloud timeout seconds (${MIN_TIMEOUT_SEC}..=${MAX_TIMEOUT_SEC}; default: 600 ephemeral, 300 keep-warm)
  --force-local               Force local build directly (skip E2B)
  --shared-target <dir>       Override local shared CARGO_TARGET_DIR (must be gitignored if inside repo)
  --lock-file <file>          Override local shared cargo lock file
  --fallback-on-cloud-error   Fall back once to local build on cloud auth/template/create failures
  --simulate-est-gb <N>       Override estimated disk GB (non-negative float, for testing 10GB gate)
  --dry-run                   Print execution plan and disk estimate without creating sandboxes

Cleanup options:
  --all                       Kill both running and paused sandboxes and clear local warm cache
  --repo <name>               Filter sandboxes by metadata repo=<name>
  --all-repos                 Kill sandboxes across all repositories (omit repo metadata filter)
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

const ALLOWED_CMD_FLAGS = {
  build: new Set([
    '--skill', '--manifest', '--cwd', '-p', '--package', '--filter', '--release-test',
    '--out-dir', '--shared-target', '--lock-file', '--fallback-on-cloud-error',
    '--mode', '--tier', '--cpu', '--mem', '--bin', '--keep-warm', '--timeout',
    '--force-local', '--simulate-est-gb', '--dry-run',
  ]),
  templates: new Set(['--tiers', '--dry-run']),
  status: new Set([]),
  cleanup: new Set(['--all', '--repo', '--all-repos']),
};
const ALL_KNOWN_FLAGS = new Set(Object.values(ALLOWED_CMD_FLAGS).flatMap((s) => [...s]));

function parseArgs(argv) {
  const args = argv.slice(2);
  if (args[0] === '-h' || args[0] === '--help' || args[0] === 'help') {
    printHelp();
    process.exit(0);
  }
  let cmd = 'build';
  let idx = 0;
  let modeFromSubcommand = null;
  if (args.length > 0 && !args[0].startsWith('-')) {
    if (BUILD_SUBCOMMAND_ALIASES.has(args[0])) {
      cmd = 'build';
      modeFromSubcommand = args[0];
    } else {
      cmd = args[0];
    }
    idx = 1;
  }
  if (args.slice(idx).some((x) => x === '-h' || x === '--help')) {
    printHelp();
    process.exit(0);
  }
  if (!Object.hasOwn(ALLOWED_CMD_FLAGS, cmd)) {
    fail(`Unknown subcommand '${cmd}'. Use build | templates | status | cleanup.`);
  }
  const opts = {
    cmd,
    skill: null,
    manifest: null,
    cwd: null,
    packages: [],
    filter: null,
    releaseTest: false,
    outDir: null,
    sharedTarget: null,
    lockFile: null,
    fallbackOnCloudError: false,
    repo: null,
    allRepos: false,
    mode: modeFromSubcommand ?? 'test',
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
    if (!ALL_KNOWN_FLAGS.has(a)) {
      fail(`Unknown option: ${a}`);
    }
    if (!ALLOWED_CMD_FLAGS[cmd].has(a)) {
      fail(`Option '${a}' is not valid for subcommand '${cmd}'.`);
    }
    switch (a) {
      case '--skill':
        opts.skill = next();
        break;
      case '--manifest':
        opts.manifest = next();
        break;
      case '--cwd':
        opts.cwd = next();
        break;
      case '-p':
      case '--package':
        opts.packages.push(next());
        break;
      case '--filter':
        opts.filter = next();
        break;
      case '--release-test':
        opts.releaseTest = true;
        break;
      case '--out-dir':
        opts.outDir = next();
        break;
      case '--shared-target':
        opts.sharedTarget = next();
        break;
      case '--lock-file':
        opts.lockFile = next();
        break;
      case '--fallback-on-cloud-error':
        opts.fallbackOnCloudError = true;
        break;
      case '--repo': {
        const val = next();
        if (!val || val.startsWith('-')) {
          fail(`Invalid value for --repo: '${val}' (expected repository name, not an option)`);
        }
        opts.repo = val;
        break;
      }
      case '--all-repos':
        opts.allRepos = true;
        break;
      case '--mode': {
        const val = next();
        if (modeFromSubcommand !== null && val !== modeFromSubcommand) {
          fail(`Conflicting subcommand '${modeFromSubcommand}' and --mode '${val}'`);
        }
        opts.mode = val;
        break;
      }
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
      default:
        fail(`Unknown option: ${a}`);
    }
    idx++;
  }
  return opts;
}

export function getMainRepoRoot({
  repoRoot = REPO_ROOT,
  execFn = execFileSync,
  warnFn = log,
  env = process.env,
} = {}) {
  const isDefaultCall =
    repoRoot === REPO_ROOT && execFn === execFileSync && warnFn === log && env === process.env;
  const wrappedWarn = (msg) => {
    if (isDefaultCall) {
      if (warnedMainRepoFallback) return;
      warnedMainRepoFallback = true;
    }
    warnFn(msg);
  };
  return workspaceGetMainRepoRoot({ repoRoot, execFn, warnFn: wrappedWarn, env });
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
  if (opts.mode === 'release' || opts.mode === 'all' || opts.releaseTest) {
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
  failCloudUnavailable(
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
    failCloudUnavailable(
      `E2B authentication unavailable (E2B_API_KEY unset and 'e2b auth info' failed): ${detail}`,
    );
  }
  const cfgPath = path.join(os.homedir(), '.e2b', 'config.json');
  let fd = null;
  let rawText;
  try {
    try {
      fd = fs.openSync(cfgPath, LOCK_READ_FLAGS);
    } catch (err) {
      if (err?.code === 'ENOENT') {
        failCloudUnavailable(`Missing ${cfgPath}; run 'e2b auth login' or set E2B_API_KEY.`);
      }
      if (err?.code === 'ELOOP' || err?.code === 'EMLINK') {
        failCloudUnavailable(`Refusing symbolic link E2B OAuth config (${cfgPath}); run 'e2b auth login' or set E2B_API_KEY.`);
      }
      failCloudUnavailable(`Cannot read E2B OAuth config (${cfgPath}); run 'e2b auth login' or set E2B_API_KEY.`);
    }
    const st = fs.fstatSync(fd);
    if (!st.isFile() || st.size > MAX_OAUTH_CONFIG_BYTES) {
      failCloudUnavailable(`Invalid E2B OAuth config file (${cfgPath}); run 'e2b auth login' or set E2B_API_KEY.`);
    }
    rawText = readFdBounded(fd, MAX_OAUTH_CONFIG_BYTES, {
      label: `E2B OAuth config (${cfgPath})`,
    }).toString('utf8');
  } finally {
    if (fd !== null) {
      try {
        fs.closeSync(fd);
      } catch {
        // ignore close failure
      }
    }
  }
  let cfg;
  try {
    cfg = JSON.parse(rawText);
  } catch {
    throw new CloudUnavailableError(
      `Malformed JSON in E2B OAuth config (${cfgPath}); run 'e2b auth login' or set E2B_API_KEY.`,
    );
  }
  const accessToken = cfg?.tokens?.access_token;
  const projectId = cfg?.projectId;
  const domain = cfg?.projectDomain || undefined;
  if (!accessToken || !projectId) {
    failCloudUnavailable(`Incomplete E2B OAuth config in ${cfgPath}; run 'e2b auth login'.`);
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

function getWarmStatePath(mainRoot = getMainRepoRoot()) {
  return resolveLocalCacheLayout(mainRoot).warmStatePath;
}

function canonicalizeExistingAncestors(inputPath) {
  const resolved = path.resolve(inputPath);
  const tail = [];
  let cursor = resolved;
  while (true) {
    try {
      const real = fs.realpathSync(cursor);
      return tail.length > 0 ? path.join(real, ...tail.reverse()) : real;
    } catch (err) {
      if (!err || (err.code !== 'ENOENT' && err.code !== 'ENOTDIR')) {
        throw err;
      }
      const parent = path.dirname(cursor);
      if (parent === cursor) return resolved;
      tail.push(path.basename(cursor));
      cursor = parent;
    }
  }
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

function assertAllowedInternalWarmStatePath(statePathArg, trustedCwd = process.cwd()) {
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

  let contained = false;
  try {
    assertInsideRoot(os.tmpdir(), absStatePath, { strictChild: true });
    contained = true;
  } catch {
    // check exact allowed repo warm-state paths next
  }

  if (!contained) {
    const allowedExactFiles = new Set();
    const addAllowedForMain = (mainRoot) => {
      try {
        const layout = resolveLocalCacheLayout(mainRoot);
        const dir = path.dirname(layout.warmStatePath);
        assertNotSymlinkOrFileDir(dir);
        allowedExactFiles.add(canonicalizeExistingAncestors(layout.warmStatePath));
      } catch {
        // exclude symlinked or invalid cache dir
      }
    };
    addAllowedForMain(getMainRepoRoot({ repoRoot: REPO_ROOT }));
    const resolvedCwd = path.resolve(trustedCwd);
    const cwdTop = getGitTopLevel(resolvedCwd) ?? resolvedCwd;
    addAllowedForMain(getMainRepoRoot({ repoRoot: cwdTop }));
    const canonCandidate = canonicalizeExistingAncestors(absStatePath);
    if (allowedExactFiles.has(canonCandidate)) {
      contained = true;
    }
  }

  if (!contained) {
    fail(
      `${INTERNAL_WARM_MUTATE_CMD} refuses state path outside .e2b-cache or tmpdir (or allowed repo warm-state path): ${absStatePath}`,
    );
  }
  return absStatePath;
}

function runInternalWarmStateMutate(statePathArg) {
  const absStatePath = assertAllowedInternalWarmStatePath(statePathArg, process.cwd());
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
  ensureAbsentOrRegularFile(absStatePath, 'warm state file');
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

function resolveTrustedSkillBaseRoot(trustedCwd = process.cwd()) {
  const realCwd = canonicalizeExistingAncestors(trustedCwd);
  const realRepo = canonicalizeExistingAncestors(REPO_ROOT);
  if (realCwd === realRepo || realCwd.startsWith(realRepo + path.sep)) {
    return REPO_ROOT;
  }
  const cwdTop = getGitTopLevel(trustedCwd);
  if (
    cwdTop &&
    isSameGitRepoFamily(cwdTop, REPO_ROOT) &&
    ensureAbsentOrRegularFileSync(path.join(cwdTop, 'scripts', 'e2b-build.mjs'), 'builder script') !== null
  ) {
    return cwdTop;
  }
  return REPO_ROOT;
}

function runInternalInstallBinaryArgs(rawArgs) {
  if (rawArgs[1] === '--out-dir') {
    if (rawArgs.length < 4) {
      fail(
        `${INTERNAL_INSTALL_BIN_CMD} --out-dir requires <built> <dst> [--shared-target <dir>] [--lock-file <file>].`,
      );
    }
    const builtArg = rawArgs[2];
    const dstArg = rawArgs[3];
    let sharedTargetOverride = null;
    let lockFileOverride = null;
    for (let i = 4; i < rawArgs.length; i++) {
      const flag = rawArgs[i];
      if (flag === '--shared-target' && i + 1 < rawArgs.length && sharedTargetOverride === null) {
        sharedTargetOverride = rawArgs[++i];
      } else if (flag === '--lock-file' && i + 1 < rawArgs.length && lockFileOverride === null) {
        lockFileOverride = rawArgs[++i];
      } else {
        fail(`${INTERNAL_INSTALL_BIN_CMD} unexpected argument: ${flag}`);
      }
    }
    if (!builtArg || !dstArg || !path.isAbsolute(builtArg) || !path.isAbsolute(dstArg)) {
      fail(`${INTERNAL_INSTALL_BIN_CMD} requires absolute <built> and <dst> paths.`);
    }
    const binName = validateBinName(path.basename(builtArg), INTERNAL_INSTALL_BIN_CMD);
    if (path.basename(dstArg) !== binName) {
      fail(`${INTERNAL_INSTALL_BIN_CMD} refuses mismatched binary basename: ${dstArg}`);
    }
    const trustedCwd = process.cwd();
    const target = resolveRustTarget(
      { skill: null, manifest: null, cwd: trustedCwd, outDir: path.dirname(dstArg) },
      { cwd: trustedCwd, scriptRepoRoot: REPO_ROOT },
    );
    const cacheLayout = resolveLocalCacheLayout(target.mainRoot, {
      sharedTargetOverride,
      lockFileOverride,
    });
    const releaseDir = path.join(cacheLayout.sharedTarget, 'release');
    try {
      assertInsideRoot(target.worktreeRoot, dstArg, { strictChild: true, allowLeafSymlink: true });
      assertNotSymlinkOrFileDir(cacheLayout.sharedTarget);
      assertNotSymlinkOrFileDir(releaseDir);
      const realBuilt = assertInsideRoot(releaseDir, builtArg, { strictChild: true });
      if (path.dirname(realBuilt) !== fs.realpathSync(releaseDir)) {
        fail(`${INTERNAL_INSTALL_BIN_CMD} refuses nested artifact path: ${builtArg}`);
      }
    } catch (err) {
      if (err instanceof BuildExitError) throw err;
      fail(err?.message || String(err));
    }
    if (!ensureAbsentOrRegularFile(cacheLayout.lockFile, 'cargo lock file')) {
      fail(`${INTERNAL_INSTALL_BIN_CMD} requires pre-created lock file: ${cacheLayout.lockFile}`);
    }
    installBinarySafely(builtArg, dstArg);
    return;
  }

  if (rawArgs.length !== 3) {
    fail(`${INTERNAL_INSTALL_BIN_CMD} expects exactly 2 path arguments (<built> <dst>).`);
  }
  const builtArg = rawArgs[1];
  const dstArg = rawArgs[2];
  if (!builtArg || !dstArg || !path.isAbsolute(builtArg) || !path.isAbsolute(dstArg)) {
    fail(`${INTERNAL_INSTALL_BIN_CMD} requires absolute <built> and <dst> paths.`);
  }
  const skillBaseRoot = resolveTrustedSkillBaseRoot(process.cwd());
  const binName = validateBinName(path.basename(builtArg), INTERNAL_INSTALL_BIN_CMD);
  let dstDir;
  let skillDir;
  try {
    assertInsideRoot(skillBaseRoot, dstArg, { strictChild: true, allowLeafSymlink: true });
    dstDir = path.dirname(path.resolve(dstArg));
    skillDir = path.dirname(dstDir);
    if (path.basename(dstArg) !== binName || path.basename(dstDir) !== 'bin') {
      fail(`${INTERNAL_INSTALL_BIN_CMD} refuses unexpected destination path: ${dstArg}`);
    }
    assertInsideRoot(skillBaseRoot, skillDir, { strictChild: true });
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

  const mainRoot = getMainRepoRoot({ repoRoot: skillBaseRoot });
  const cacheLayout = resolveLocalCacheLayout(mainRoot);
  const sharedTarget = cacheLayout.sharedTarget;
  const releaseDir = path.join(sharedTarget, 'release');
  try {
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
  if (!ensureAbsentOrRegularFile(cacheLayout.lockFile, 'cargo lock file')) {
    fail(`${INTERNAL_INSTALL_BIN_CMD} requires pre-created lock file: ${cacheLayout.lockFile}`);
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
    cwd = undefined,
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
          ...(cwd ? { cwd } : {}),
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

function detectBinName(rustDir, requestedBin, packages = []) {
  if (requestedBin) return validateBinName(requestedBin, '--bin');
  const cargoToml = fs.readFileSync(path.join(rustDir, 'Cargo.toml'), 'utf8');
  if (packages.length > 0) {
    const rootPkg = parseCargoTomlPackageName(cargoToml);
    if (packages.length !== 1 || !rootPkg || packages[0] !== rootPkg) {
      return null;
    }
  }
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

function findFlockBin(pathEnv = undefined) {
  const dirs = [];
  if (typeof pathEnv === 'string') {
    dirs.push(...pathEnv.split(path.delimiter).filter(Boolean));
  } else {
    dirs.push('/usr/bin', '/bin');
    if (process.env.PATH) {
      dirs.push(...process.env.PATH.split(path.delimiter).filter(Boolean));
    }
  }
  for (const dir of dirs) {
    const cand = path.join(dir, 'flock');
    try {
      const st = fs.statSync(cand);
      if (st.isFile()) {
        fs.accessSync(cand, fs.constants.X_OK);
        return path.resolve(cand);
      }
    } catch {
      // try next candidate
    }
  }
  return null;
}

export function executeLockedShell({
  lockFile,
  cwd,
  env,
  fullShell,
  platform = process.platform,
  lockfBin = LOCKF_BIN,
  pathEnv = undefined,
  spawnFn = spawnSync,
}) {
  if (platform === 'darwin' && fs.existsSync(lockfBin)) {
    const lockFd = openLockFileNoFollow(lockFile, 'cargo lock file');
    try {
      const res = spawnFn(lockfBin, ['-s', '/dev/fd/3', '/bin/sh', '-c', fullShell], {
        cwd,
        env,
        stdio: ['inherit', 'inherit', 'inherit', lockFd],
      });
      return { strategy: 'lockf', res };
    } finally {
      try {
        fs.closeSync(lockFd);
      } catch {
        // ignore close failure
      }
    }
  }
  if (platform !== 'win32') {
    const flockBin = findFlockBin(pathEnv);
    if (flockBin) {
      const lockFd = openLockFileNoFollow(lockFile, 'cargo lock file');
      try {
        const res = spawnFn('/bin/sh', ['-c', `"$1" 3 && ${fullShell}`, 'sh', flockBin], {
          cwd,
          env,
          stdio: ['inherit', 'inherit', 'inherit', lockFd],
        });
        return { strategy: 'flock', res };
      } finally {
        try {
          fs.closeSync(lockFd);
        } catch {
          // ignore close failure
        }
      }
    }
  }
  return { strategy: 'none', res: null };
}

function runLocalCargo(target, cacheLayout, localOpts, resolvedBin, installDstPath, reason) {
  const label = target.isSkillMode ? target.targetLabel : `${target.repoName}:${target.targetLabel}`;
  log(`Running LOCAL build (${reason}) for ${label} [mode=${localOpts.mode}]`);
  const willCompileRelease = localOpts.mode === 'release' || localOpts.mode === 'all';
  const steps = buildCargoCommandSteps({
    mode: localOpts.mode,
    manifestPath: target.manifestPath,
    isWorkspace: target.isWorkspace,
    packages: localOpts.packages,
    filter: localOpts.filter,
    releaseTest: localOpts.releaseTest,
    releaseBin: willCompileRelease ? resolvedBin : null,
    quiet: true,
    includeReleaseInAll: true,
  });

  const hasKernelLock =
    hasDarwinLockf() || (process.platform !== 'win32' && findFlockBin() !== null);

  if (hasKernelLock) {
    const sharedTarget = cacheLayout.sharedTarget;
    const lockFile = cacheLayout.lockFile;
    const lockParent = path.dirname(lockFile);
    guardNotSymlinkOrFileDir(sharedTarget);
    guardNotSymlinkOrFileDir(lockParent);
    fs.mkdirSync(sharedTarget, { recursive: true });
    fs.mkdirSync(lockParent, { recursive: true });
    ensureNonSymlinkDir(sharedTarget, 'shared cargo target directory');
    ensureNonSymlinkDir(lockParent, 'cargo lock parent directory');
    guardNotSymlinkOrFileDir(path.join(sharedTarget, 'release'));
    ensureAbsentOrRegularFile(lockFile, 'cargo lock file');

    const env = sanitizedLocalCargoEnv(sharedTarget);
    let fullShell = steps.map((cmd) => cmd.map(shQuote).join(' ')).join(' && ');
    if (installDstPath != null) {
      const built = path.join(sharedTarget, 'release', resolvedBin);
      const scriptPath = fs.realpathSync(__filename);
      if (target.isSkillMode && !localOpts.sharedTarget && !localOpts.lockFile) {
        fullShell +=
          ` && ${shQuote(process.execPath)} ${shQuote(scriptPath)}` +
          ` ${shQuote(INTERNAL_INSTALL_BIN_CMD)} ${shQuote(built)} ${shQuote(installDstPath)}`;
      } else {
        const extraFlags = [];
        if (localOpts.sharedTarget != null) {
          extraFlags.push(`'--shared-target' ${shQuote(cacheLayout.sharedTarget)}`);
        }
        if (localOpts.lockFile != null) {
          extraFlags.push(`'--lock-file' ${shQuote(cacheLayout.lockFile)}`);
        }
        const extraStr = extraFlags.length > 0 ? ` ${extraFlags.join(' ')}` : '';
        fullShell +=
          ` && ${shQuote(process.execPath)} ${shQuote(scriptPath)}` +
          ` ${shQuote(INTERNAL_INSTALL_BIN_CMD)} '--out-dir' ${shQuote(built)} ${shQuote(installDstPath)}${extraStr}`;
      }
    }

    const { strategy, res } = executeLockedShell({
      lockFile,
      cwd: target.rustDir,
      env,
      fullShell,
    });
    if (res.error) fail(`Failed to spawn local ${strategy} build: ${res.error.message}`);
    if (res.status !== 0) {
      fail(`Local build failed with exit code ${res.status ?? 1}`, res.status ?? 1);
    }
    log(`Local build completed under shared ${strategy} (${sharedTarget}).`);
    return;
  }

  if (localOpts.sharedTarget != null || localOpts.lockFile != null) {
    fail(
      'Shared target cache requires /usr/bin/lockf (macOS) or flock (Linux) to serialize concurrent builds.',
    );
  }
  const isolatedTarget = fs.mkdtempSync(path.join(os.tmpdir(), 'e2b-rust-target-'));
  const env = sanitizedLocalCargoEnv(isolatedTarget);
  try {
    for (const [bin, ...cmdArgs] of steps) {
      const res = spawnSync(bin, cmdArgs, { cwd: target.rustDir, env, stdio: 'inherit' });
      if (res.error) fail(`Failed to spawn ${bin}: ${res.error.message}`);
      if (res.status !== 0) {
        fail(`Local cargo command failed with exit code ${res.status ?? 1}`, res.status ?? 1);
      }
    }
    if (installDstPath != null) {
      const built = path.join(isolatedTarget, 'release', resolvedBin);
      installBinarySafely(built, installDstPath);
    }
    log(`Local build completed (${isolatedTarget}).`);
  } finally {
    try {
      fs.rmSync(isolatedTarget, { recursive: true, force: true });
    } catch {
      // ignore cleanup failure
    }
  }
}

function createSourceTarball(rustDir, relFiles) {
  const tmpTar = path.join(
    os.tmpdir(),
    `mochan-rust-src-${process.pid}-${Date.now()}-${crypto.randomBytes(4).toString('hex')}.tar.gz`,
  );
  try {
    const res = spawnSync(
      'tar',
      ['-czf', tmpTar, '--no-recursion', '-C', rustDir, '--null', '-T', '-'],
      {
        input: Buffer.from(relFiles.join('\0') + '\0', 'utf8'),
        encoding: 'utf8',
        env: { ...process.env, COPYFILE_DISABLE: '1' },
      },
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
    failCloudUnavailable(`'e2b template list' failed: ${detail}`);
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
  const filter = resolveCleanupRepoFilter(
    { allRepos: false, repo: null },
    { scriptRepoRoot: REPO_ROOT, allowMissingContext: true },
  );
  if (filter.mainRoot) {
    const warmStatePath = resolveLocalCacheLayout(filter.mainRoot).warmStatePath;
    const warm = readWarmState(warmStatePath);
    const keys = Object.keys(warm);
    if (keys.length > 0) {
      log(`Local warm sandbox cache (${warmStatePath}): ${JSON.stringify(warm)}`);
    } else {
      log(`Local warm sandbox cache (${warmStatePath}): empty`);
    }
  } else {
    log('Local warm sandbox cache: none (not inside a git repository or Rust project)');
  }
  if (res.status !== 0) {
    fail(`'e2b sandbox list' exited ${res.status}`, res.status ?? 1);
  }
}

async function cmdCleanup(opts) {
  const filter = resolveCleanupRepoFilter(opts, { scriptRepoRoot: REPO_ROOT });
  const childEnv = buildE2bChildEnv(resolveCloudCredentials());
  const states = opts.all ? 'running,paused' : 'running';
  const scopeDesc = filter.allRepos ? 'all repos' : `repo=${filter.repoName}`;
  log(`Listing & cleaning E2B sandboxes (states=${states}, scope=${scopeDesc})...`);
  const killArgs = ['sandbox', 'kill', '-a', '-s', states];
  if (!filter.allRepos) {
    killArgs.push('-m', `repo=${filter.repoName}`);
  }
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
  if (opts.all && filter.mainRoot) {
    const warmStatePath = resolveLocalCacheLayout(filter.mainRoot).warmStatePath;
    mutateWarmState({ op: 'clear' }, { statePath: warmStatePath, cwd: filter.mainRoot });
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
  if (!VALID_MODES.has(opts.mode)) {
    fail(`Invalid --mode '${opts.mode}' (expected: ${[...VALID_MODES].join(', ')})`);
  }

  const target = resolveRustTarget(opts, { scriptRepoRoot: REPO_ROOT });
  const willCompileRelease = opts.mode === 'release' || opts.mode === 'all';
  const shouldInstallBinary = willCompileRelease && (target.isSkillMode || target.outDir !== null);
  let resolvedBin = null;
  if (shouldInstallBinary) {
    resolvedBin = detectBinName(target.rustDir, opts.bin, opts.packages);
    if (!resolvedBin) {
      fail(
        `Could not determine binary name from ${target.manifestPath}${opts.packages.length > 0 ? ` for package(s) ${opts.packages.join(', ')}` : ''}; pass --bin <name>.`,
      );
    }
  } else if (opts.bin != null) {
    resolvedBin = validateBinName(opts.bin, '--bin');
  }

  let installDstPath = null;
  if (shouldInstallBinary) {
    installDstPath = path.join(target.outDir, resolvedBin);
    try {
      assertInsideRoot(target.worktreeRoot, installDstPath, {
        strictChild: true,
        allowLeafSymlink: true,
      });
      assertNotSymlinkOrFileDir(target.outDir);
    } catch (err) {
      fail(err?.message || String(err));
    }
    const relDst = path.relative(
      canonicalizeExistingAncestors(target.worktreeRoot),
      canonicalizeExistingAncestors(installDstPath),
    ).split(path.sep);
    if (relDst[0] === '.git') {
      fail(`Refusing binary destination inside .git: ${installDstPath}`);
    }
  }

  const cacheLayout = resolveLocalCacheLayout(target.mainRoot, {
    sharedTargetOverride: opts.sharedTarget,
    lockFileOverride: opts.lockFile,
  });

  // Pre-validate full cargo command/filter/package combination before --dry-run or cloud calls.
  buildCargoCommandSteps({
    mode: opts.mode,
    manifestPath: target.manifestPath,
    isWorkspace: target.isWorkspace,
    packages: opts.packages,
    filter: opts.filter,
    releaseTest: opts.releaseTest,
    releaseBin: willCompileRelease ? resolvedBin : null,
  });

  const archive = collectRustArchiveFiles(target.rustDir);
  const desiredTier = selectTier(opts, archive.rsLines);
  const est = estimateDiskGb(desiredTier, opts.mode, archive.bytes, opts);
  const timeoutSec = opts.timeoutSec ?? (opts.keepWarm ? 300 : 600);
  const targetPlanDesc = target.isSkillMode
    ? `skill=${target.targetLabel}`
    : `repo=${target.repoName} target=${target.targetLabel}`;

  log(
    `Plan: ${targetPlanDesc} mode=${opts.mode} rs_lines=${archive.rsLines} tier=${desiredTier} (${TIERS[desiredTier].cpu}vCPU/${TIERS[desiredTier].memMb}MiB) est_disk=${est.totalGb}GB/${DISK_LIMIT_GB}GB keep_warm=${opts.keepWarm} timeout=${timeoutSec}s`,
  );

  // Gate 1: Explicit local override
  if (opts.forceLocal) {
    if (opts.dryRun) {
      log('[dry-run] Would execute locally (--force-local).');
      return;
    }
    runLocalCargo(target, cacheLayout, opts, resolvedBin, installDstPath, '--force-local');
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
    runLocalCargo(
      target,
      cacheLayout,
      opts,
      resolvedBin,
      installDstPath,
      'native macOS Mach-O release',
    );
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
    runLocalCargo(target, cacheLayout, opts, resolvedBin, installDstPath, reason);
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

  let activeTierKey;
  let Sandbox;
  let NotEnoughSpaceError;
  let authOpts;
  try {
    const availableTemplates = listAvailableTemplates(childEnv);
    activeTierKey = resolveTemplateForTier(desiredTier, availableTemplates);
    if (!activeTierKey) {
      failCloudUnavailable(
        `No mochan-rust-* E2B templates found. Run 'make e2b-templates' first, or pass --force-local.`,
      );
    }
    const sdk = await loadE2bSdk();
    Sandbox = sdk.Sandbox;
    NotEnoughSpaceError = sdk.NotEnoughSpaceError;
    authOpts = resolveE2bAuthOpts(creds);
  } catch (err) {
    if (err instanceof CloudUnavailableError && opts.fallbackOnCloudError) {
      const reason = `cloud unavailable (--fallback-on-cloud-error): ${err.message}`;
      log(`Cloud preparation unavailable (${err.message}); falling back to local build.`);
      runLocalCargo(target, cacheLayout, opts, resolvedBin, installDstPath, reason);
      return;
    }
    throw err;
  }

  const tierCfg = TIERS[activeTierKey];
  const warmStatePath = cacheLayout.warmStatePath;
  let sandbox = null;
  let finalState = 'none';
  let shutdownPromise = null;
  let fallbackToLocalReason = null;
  let buildFailed = false;
  let interrupted = false;
  let interruptExitCode = 130;
  const startedAt = Date.now();
  const warmKey = computeWarmSandboxKey({
    isSkillMode: target.isSkillMode,
    repoName: target.repoName,
    targetLabel: target.targetLabel,
    tierKey: activeTierKey,
    packages: opts.packages,
  });

  const tryClearWarmKey = (sid) => {
    try {
      mutateWarmState(
        { op: 'delete-if-match', key: warmKey, sandboxId: sid },
        { statePath: warmStatePath, cwd: target.rustDir },
      );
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
          mutateWarmState(
            {
              op: 'set',
              key: warmKey,
              entry: {
                sandboxId: sid,
                tier: activeTierKey,
                pausedAt: new Date().toISOString(),
              },
            },
            { statePath: warmStatePath, cwd: target.rustDir },
          );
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
    const warm = readWarmState(warmStatePath);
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
      let created;
      try {
        created = await Sandbox.create(tierCfg.name, {
          ...authOpts,
          timeoutMs: timeoutSec * 1000,
          lifecycle: {
            onTimeout: opts.keepWarm ? 'pause' : 'kill',
            autoResume: false,
          },
          metadata: {
            repo: target.repoName,
            skill: target.targetLabel,
            tier: activeTierKey,
            mode: opts.mode,
          },
        });
      } catch (createErr) {
        if (interrupted) {
          process.exit(interruptExitCode);
        }
        failCloudUnavailable(createErr?.message || String(createErr));
      }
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
          const tarBuf = createSourceTarball(target.rustDir, archive.relFiles);
          log(
            `Uploading ${(tarBuf.length / 1024).toFixed(1)} KiB source archive to /tmp/src.tar.gz...`,
          );
          await sandbox.files.write('/tmp/src.tar.gz', new Uint8Array(tarBuf));
          await sandbox.commands.run(
            'mkdir -p /workspace/src && find /workspace/src -mindepth 1 -maxdepth 1 ! -name target -exec rm -rf {} + && tar -xzf /tmp/src.tar.gz -C /workspace/src && rm -f /tmp/src.tar.gz',
          );

          const remoteCmd = buildRemoteCargoShellCommand({
            mode: opts.mode,
            isWorkspace: target.isWorkspace,
            packages: opts.packages,
            filter: opts.filter,
            releaseTest: opts.releaseTest,
            releaseBin: includeLinuxRelease ? resolvedBin : null,
            includeLinuxRelease,
          });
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

          if (includeLinuxRelease && shouldInstallBinary && installDstPath && resolvedBin) {
            const remoteBin = `/workspace/src/target/release/${resolvedBin}`;
            log(`Downloading Linux release binary from ${remoteBin}...`);
            const bytes = await sandbox.files.read(remoteBin, { format: 'bytes' });
            const tmpBin = path.join(os.tmpdir(), `${resolvedBin}-${process.pid}-${Date.now()}`);
            try {
              fs.writeFileSync(tmpBin, Buffer.from(bytes));
              installBinarySafely(tmpBin, installDstPath);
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
    if (err instanceof CloudUnavailableError && opts.fallbackOnCloudError && !interrupted) {
      fallbackToLocalReason = `cloud unavailable (--fallback-on-cloud-error): ${err.message}`;
      log(`Cloud sandbox creation unavailable (${err.message}); falling back to local build.`);
    } else {
      buildFailed = true;
      throw err;
    }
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
    runLocalCargo(target, cacheLayout, opts, resolvedBin, installDstPath, fallbackToLocalReason);
    return;
  }

  // On macOS host, `mode=all` runs heavy fmt/clippy/test in E2B and finishes with fast native Mach-O release + codesign.
  if (opts.mode === 'all' && process.platform === 'darwin') {
    const effKey = resolveEffectivePlatformKey();
    const signSuffix = isDarwinArm64(effKey) ? ' + ad-hoc codesign' : '';
    log(
      `E2B fmt/clippy/test passed; producing native ${effKey} release binary${signSuffix}...`,
    );
    runLocalCargo(
      target,
      cacheLayout,
      { ...opts, mode: 'release', filter: null, releaseTest: false },
      resolvedBin,
      installDstPath,
      'native macOS Mach-O release',
    );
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
    runInternalInstallBinaryArgs(rawArgs);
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
