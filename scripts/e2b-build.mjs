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
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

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

function log(msg) {
  process.stderr.write(`[e2b-build] ${msg}\n`);
}

function fail(msg, code = 1) {
  throw new BuildExitError(msg, code);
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
  const resolved = path.resolve(REPO_ROOT, skillArg);
  const rel = path.relative(REPO_ROOT, resolved);
  if (!rel || rel.startsWith('..') || path.isAbsolute(rel)) {
    fail(`--skill '${skillArg}' must resolve to a subdirectory inside ${REPO_ROOT}`);
  }
  return resolved;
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

function getMainRepoRoot() {
  try {
    const commonDir = execFileSync(
      'git',
      ['-C', REPO_ROOT, 'rev-parse', '--path-format=absolute', '--git-common-dir'],
      { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] },
    ).trim();
    if (commonDir) return path.dirname(commonDir);
  } catch {
    // Fallback to REPO_ROOT
  }
  return REPO_ROOT;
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

async function loadE2bSdk() {
  const candidates = [];
  if (process.env.E2B_SDK_PATH) candidates.push(process.env.E2B_SDK_PATH);
  candidates.push('e2b');
  candidates.push('/opt/homebrew/lib/node_modules/@e2b/cli/node_modules/e2b/dist/index.mjs');
  candidates.push('/usr/local/lib/node_modules/@e2b/cli/node_modules/e2b/dist/index.mjs');

  for (const cand of candidates) {
    try {
      if (cand.startsWith('/')) {
        if (!fs.existsSync(cand)) continue;
        return await import(pathToFileURL(cand).href);
      }
      return await import(cand);
    } catch {
      // try next candidate
    }
  }
  fail(
    'Unable to load E2B JS SDK. Install @e2b/cli or set E2B_SDK_PATH to e2b/dist/index.mjs.',
  );
}

function resolveE2bAuthOpts() {
  if (process.env.E2B_API_KEY) {
    return { apiKey: process.env.E2B_API_KEY };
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

function getWarmStatePath() {
  return path.join(getMainRepoRoot(), '.e2b-cache', 'warm-sandboxes.json');
}

function readWarmState() {
  const p = getWarmStatePath();
  if (!fs.existsSync(p)) return {};
  try {
    const parsed = JSON.parse(fs.readFileSync(p, 'utf8'));
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      log(`Warning: ${p} did not contain a JSON object; resetting warm state view.`);
      return {};
    }
    return parsed;
  } catch (err) {
    log(`Warning: failed to parse ${p} (${err?.message || err}); resetting warm state view.`);
    return {};
  }
}

function updateWarmState(mutator) {
  const p = getWarmStatePath();
  const dir = path.dirname(p);
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  const lockPath = `${p}.lock`;
  let lockFd = null;
  const deadline = Date.now() + 5000;
  while (lockFd === null) {
    try {
      lockFd = fs.openSync(lockPath, 'wx', 0o600);
    } catch (err) {
      if (err?.code !== 'EEXIST') throw err;
      try {
        const st = fs.statSync(lockPath);
        if (Date.now() - st.mtimeMs > 30_000) {
          fs.unlinkSync(lockPath);
          continue;
        }
      } catch {
        continue;
      }
      if (Date.now() >= deadline) {
        log(`Warning: timed out waiting for ${lockPath}; proceeding without lock.`);
        break;
      }
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 25);
    }
  }
  try {
    const state = readWarmState();
    mutator(state);
    const tmp = `${p}.tmp.${process.pid}.${Date.now()}`;
    fs.writeFileSync(tmp, JSON.stringify(state, null, 2) + '\n', { mode: 0o600 });
    fs.renameSync(tmp, p);
  } finally {
    if (lockFd !== null) {
      try {
        fs.closeSync(lockFd);
      } catch {
        // ignore
      }
      try {
        fs.unlinkSync(lockPath);
      } catch {
        // ignore
      }
    }
  }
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

function installBinarySafely(srcPath, dstPath) {
  if (!fs.existsSync(srcPath)) {
    fail(`Expected built binary not found: ${srcPath}`);
  }
  const dstDir = path.dirname(dstPath);
  fs.mkdirSync(dstDir, { recursive: true });
  const staging = path.join(dstDir, `.${path.basename(dstPath)}.staging.${process.pid}.${Date.now()}`);
  try {
    fs.copyFileSync(srcPath, staging);
    fs.chmodSync(staging, 0o755);
    if (process.platform === 'darwin') {
      const sign = spawnSync('codesign', ['--force', '--sign', '-', staging], {
        encoding: 'utf8',
      });
      if (sign.error || sign.status !== 0) {
        const detail = sign.error ? sign.error.message : (sign.stderr || sign.stdout || '').trim();
        fail(`codesign failed for ${staging}: ${detail}`);
      }
      log(`Signed macOS binary: ${dstPath}`);
    }
    // Remove previous inode before rename so Apple Silicon never reuses stale signature cache.
    if (fs.existsSync(dstPath)) {
      fs.unlinkSync(dstPath);
    }
    fs.renameSync(staging, dstPath);
  } catch (err) {
    try {
      if (fs.existsSync(staging)) fs.unlinkSync(staging);
    } catch {
      // ignore cleanup failure
    }
    throw err;
  }
}

function sanitizedLocalCargoEnv(sharedTarget) {
  const env = { ...process.env, CARGO_TARGET_DIR: sharedTarget };
  delete env.E2B_API_KEY;
  delete env.E2B_ACCESS_TOKEN;
  return env;
}

function runLocalCargo(skillDir, rustDir, mode, binName, reason) {
  log(`Running LOCAL build (${reason}) for ${path.basename(skillDir)} [mode=${mode}]`);
  const mainRoot = getMainRepoRoot();
  const sharedTarget = path.join(mainRoot, '.cargo-target');
  fs.mkdirSync(sharedTarget, { recursive: true });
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

  const hasLockf = process.platform === 'darwin' && fs.existsSync('/usr/bin/lockf');
  const env = sanitizedLocalCargoEnv(sharedTarget);

  if (hasLockf) {
    const shQuote = (s) => `'${s.replace(/'/g, "'\\''")}'`;
    const serializedSteps = steps.map((cmd) => cmd.map(shQuote).join(' ')).join(' && ');
    let fullShell = serializedSteps;
    if (resolvedBin) {
      const built = path.join(sharedTarget, 'release', resolvedBin);
      const dst = path.join(skillDir, 'bin', resolvedBin);
      const staging = path.join(
        skillDir,
        'bin',
        `.${resolvedBin}.staging.${process.pid}.${Date.now()}`,
      );
      const qBuilt = shQuote(built);
      const qDst = shQuote(dst);
      const qDstDir = shQuote(path.dirname(dst));
      const qStaging = shQuote(staging);
      // Verify built exists, stage + chmod + codesign BEFORE removing old dst, clean staging on failure.
      fullShell +=
        ` && test -f ${qBuilt}` +
        ` && mkdir -p ${qDstDir}` +
        ` && (cp ${qBuilt} ${qStaging} && chmod 0755 ${qStaging} && codesign --force --sign - ${qStaging} && rm -f ${qDst} && mv ${qStaging} ${qDst} || { rm -f ${qStaging}; exit 1; })`;
    }
    const res = spawnSync('/usr/bin/lockf', [lockFile, '/bin/sh', '-c', fullShell], {
      cwd: rustDir,
      env,
      stdio: 'inherit',
    });
    if (res.error) fail(`Failed to spawn /usr/bin/lockf: ${res.error.message}`);
    if (res.status !== 0) {
      fail(`Local build failed with exit code ${res.status ?? 1}`, res.status ?? 1);
    }
    log(`Local build completed under shared lockf (${sharedTarget}).`);
  } else {
    for (const [bin, ...cmdArgs] of steps) {
      const res = spawnSync(bin, cmdArgs, { cwd: rustDir, env, stdio: 'inherit' });
      if (res.error) fail(`Failed to spawn ${bin}: ${res.error.message}`);
      if (res.status !== 0) {
        fail(`Local cargo command failed with exit code ${res.status ?? 1}`, res.status ?? 1);
      }
    }
    if (resolvedBin) {
      const built = path.join(sharedTarget, 'release', resolvedBin);
      const dst = path.join(skillDir, 'bin', resolvedBin);
      installBinarySafely(built, dst);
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

function listAvailableTemplates() {
  const res = spawnSync('e2b', ['template', 'list'], { encoding: 'utf8' });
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
    const t = TIERS[key];
    if (!t) fail(`Unknown tier '${key}' (expected s|m|l)`);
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
    const res = spawnSync('e2b', cliArgs, { cwd: tplDir, stdio: 'inherit' });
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
  const res = spawnSync('e2b', ['sandbox', 'list', '-s', 'running,paused'], { stdio: 'inherit' });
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
  const states = opts.all ? 'running,paused' : 'running';
  log(`Listing & cleaning E2B sandboxes (states=${states})...`);
  const killArgs = ['sandbox', 'kill', '-a', '-s', states, '-m', 'repo=mochan-skills'];
  const res = spawnSync('e2b', killArgs, { stdio: 'inherit' });
  if (res.error) fail(`Failed to spawn e2b: ${res.error.message}`);
  if (res.status !== 0) {
    fail(
      `'e2b sandbox kill' failed with exit code ${res.status}; keeping warm cache intact.`,
      res.status ?? 1,
    );
  }
  if (opts.all) {
    updateWarmState((state) => {
      for (const k of Object.keys(state)) delete state[k];
    });
  }
  log('Post-cleanup sandbox check:');
  const listRes = spawnSync('e2b', ['sandbox', 'list', '-s', 'running,paused'], {
    stdio: 'inherit',
  });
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
    `Plan: skill=${path.basename(skillDir)} mode=${opts.mode} rs_lines=${rsLines} tier=${desiredTier} (${TIERS[desiredTier].cpu}vCPU/${TIERS[desiredTier].memMb}MiB) est_disk=${est.totalGb}GB/${DISK_LIMIT_GB}GB keep_warm=${opts.keepWarm} timeout=${timeoutSec}s`,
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
      log('[dry-run] On macOS, --mode release builds native Mach-O locally + codesign.');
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

  const availableTemplates = listAvailableTemplates();
  const activeTierKey = resolveTemplateForTier(desiredTier, availableTemplates);
  if (!activeTierKey) {
    fail(
      `No mochan-rust-* E2B templates found. Run 'make e2b-templates' first, or pass --force-local.`,
    );
  }

  const tierCfg = TIERS[activeTierKey];
  const { Sandbox, NotEnoughSpaceError } = await loadE2bSdk();
  const authOpts = resolveE2bAuthOpts();

  let sandbox = null;
  let finalState = 'none';
  let shutdownPromise = null;
  let fallbackToLocalReason = null;
  let buildFailed = false;
  let interrupted = false;
  let interruptExitCode = 130;
  const startedAt = Date.now();
  const warmKey = `${path.basename(skillDir)}:${activeTierKey}`;

  const clearWarmKey = (sid) => {
    updateWarmState((state) => {
      if (state[warmKey]?.sandboxId === sid) delete state[warmKey];
    });
  };

  const shutdownSandbox = (forceKill = false) => {
    if (!sandbox) return Promise.resolve();
    if (shutdownPromise) return shutdownPromise;
    const activeSandbox = sandbox;
    const sid = activeSandbox.sandboxId;
    const shouldPause = opts.keepWarm && !forceKill && !buildFailed && !interrupted;
    shutdownPromise = (async () => {
      try {
        if (shouldPause) {
          log(`Pausing sandbox ${sid} (--keep-warm)...`);
          await activeSandbox.pause();
          finalState = 'paused';
          updateWarmState((state) => {
            state[warmKey] = {
              sandboxId: sid,
              tier: activeTierKey,
              pausedAt: new Date().toISOString(),
            };
          });
        } else {
          log(`Killing sandbox ${sid}...`);
          await activeSandbox.kill();
          finalState = 'killed';
          clearWarmKey(sid);
        }
      } catch (err) {
        log(
          `Warning during sandbox ${shouldPause ? 'pause' : 'kill'} (${sid}): ${err?.message || err}`,
        );
        try {
          await activeSandbox.kill();
          finalState = 'killed-fallback';
          clearWarmKey(sid);
        } catch {
          finalState = 'shutdown-error';
        }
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
      shutdownSandbox(true).finally(() => process.exit(interruptExitCode));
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
          process.exit(interruptExitCode);
        }
      } catch (err) {
        log(`Warm sandbox ${prevId} unavailable (${err?.message || err}); creating fresh sandbox.`);
        clearWarmKey(prevId);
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
          skill: path.basename(skillDir),
          tier: activeTierKey,
          mode: opts.mode,
        },
      });
      sandbox = created;
      if (interrupted) {
        await shutdownSandbox(true);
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
            path.basename(skillDir),
            includeLinuxRelease,
          );
          log(`Executing remote command: ${remoteCmd}`);
          const runRes = await sandbox.commands.run(remoteCmd, {
            timeoutMs: cmdTimeoutMs,
            onStdout: (data) => process.stdout.write(data),
            onStderr: (data) => process.stderr.write(data),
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
    log(
      'E2B fmt/clippy/test passed; producing native macOS arm64 release binary + ad-hoc codesign...',
    );
    runLocalCargo(skillDir, rustDir, 'release', resolvedBin, 'native macOS Mach-O release');
  }
}

async function main() {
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

const isEntrypoint = process.argv[1] && path.resolve(process.argv[1]) === __filename;
if (isEntrypoint) {
  main().catch((err) => {
    if (err instanceof BuildExitError) {
      process.stderr.write(`[e2b-build] ERROR: ${err.message}\n`);
      process.exit(err.exitCode ?? 1);
    }
    process.stderr.write(`[e2b-build] ERROR: ${err?.stack || err?.message || String(err)}\n`);
    process.exit(1);
  });
}
