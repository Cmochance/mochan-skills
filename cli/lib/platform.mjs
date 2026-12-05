import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { createRequire } from 'node:module';

export function getHostPlatformKey(proc = process) {
  return `${proc.platform}-${proc.arch}`;
}

export function getPlatformKey(env = process.env, proc = process) {
  if (env.MOCHAN_SKILLS_PLATFORM && env.MOCHAN_SKILLS_PLATFORM.trim()) {
    return env.MOCHAN_SKILLS_PLATFORM.trim();
  }
  return getHostPlatformKey(proc);
}

export function isWindowsPlatform(platformKey) {
  return typeof platformKey === 'string' && platformKey.startsWith('win32-');
}

export function isDarwinArm64(platformKey) {
  return platformKey === 'darwin-arm64';
}

export function getPlatformMeta(manifest, platformKey) {
  const platforms = manifest?.platforms;
  if (!platforms || !Object.hasOwn(platforms, platformKey)) return null;
  return platforms[platformKey];
}

export function getBinaryMeta(manifest, binName) {
  const binaries = manifest?.binaries;
  if (!binaries || !Object.hasOwn(binaries, binName)) return null;
  return binaries[binName];
}

export function getExeExt(manifest, platformKey) {
  const meta = getPlatformMeta(manifest, platformKey);
  if (meta) return meta.exeExt;
  return isWindowsPlatform(platformKey) ? '.exe' : '';
}

export function resolvePaths({
  homeDir,
  dataDir,
  binDir,
  platformKey = getPlatformKey(),
  env = process.env,
} = {}) {
  const isWin = isWindowsPlatform(platformKey);
  const isolatedHome = Boolean(
    (homeDir && String(homeDir).trim()) ||
      (env.MOCHAN_SKILLS_TEST_HOME && env.MOCHAN_SKILLS_TEST_HOME.trim()),
  );
  const resolvedHome = path.resolve(homeDir || env.MOCHAN_SKILLS_TEST_HOME || os.homedir());

  // When an explicit homeDir / MOCHAN_SKILLS_TEST_HOME is set, do not leak into
  // host LOCALAPPDATA or XDG_DATA_HOME unless dataDir / MOCHAN_SKILLS_HOME overrides it.
  const baseWinData = !isolatedHome && env.LOCALAPPDATA
    ? env.LOCALAPPDATA
    : path.join(resolvedHome, 'AppData', 'Local');
  const basePosixData = !isolatedHome && env.XDG_DATA_HOME
    ? env.XDG_DATA_HOME
    : path.join(resolvedHome, '.local', 'share');

  const defaultDataDir = isWin
    ? path.join(baseWinData, 'mochan-skills')
    : path.join(basePosixData, 'mochan-skills');
  const resolvedData = path.resolve(dataDir || env.MOCHAN_SKILLS_HOME || defaultDataDir);

  const defaultBinDir = isWin
    ? path.join(resolvedData, 'bin')
    : path.join(resolvedHome, '.local', 'bin');
  const resolvedBin = path.resolve(binDir || defaultBinDir);

  return {
    homeDir: resolvedHome,
    isolatedHome,
    dataDir: resolvedData,
    binDir: resolvedBin,
    managedBinDir: path.join(resolvedData, 'bin'),
    pluginsStagingDir: path.join(resolvedData, 'plugins'),
    stateFile: path.join(resolvedData, 'installed.json'),
  };
}

export function getTargetDirs(target, homeDir, env = process.env, { isolatedHome = false } = {}) {
  const base = path.resolve(homeDir);
  switch (target) {
    case 'agy':
      return {
        target,
        skillsDir: path.join(base, '.gemini', 'config', 'skills'),
        agentsDir: path.join(base, '.gemini', 'config', 'agents'),
        pluginsDir: path.join(base, '.gemini', 'config', 'plugins'),
      };
    case 'claude':
      return {
        target,
        skillsDir: path.join(base, '.claude', 'skills'),
        agentsDir: path.join(base, '.claude', 'agents'),
        pluginsDir: null,
      };
    case 'codex': {
      const codexHome = !isolatedHome && env.CODEX_HOME && env.CODEX_HOME.trim()
        ? path.resolve(env.CODEX_HOME.trim())
        : path.join(base, '.codex');
      return {
        target,
        skillsDir: path.join(codexHome, 'skills'),
        agentsDir: null,
        pluginsDir: null,
      };
    }
    case 'cursor':
      return {
        target,
        skillsDir: path.join(base, '.cursor', 'skills'),
        agentsDir: null,
        pluginsDir: null,
      };
    default:
      throw new Error(`Unsupported target harness: ${target}`);
  }
}

function isContainedRegularFile(containerDir, candidatePath, { requireExec = false } = {}) {
  try {
    const st = fs.statSync(candidatePath);
    if (!st.isFile()) return false;
    const realContainer = fs.realpathSync(containerDir);
    const realCandidate = fs.realpathSync(candidatePath);
    const isWinHost = process.platform === 'win32';
    const c = isWinHost ? realContainer.toLowerCase() : realContainer;
    const f = isWinHost ? realCandidate.toLowerCase() : realCandidate;
    const prefix = c.endsWith(path.sep) ? c : c + path.sep;
    if (!f.startsWith(prefix)) return false;
    if (requireExec && process.platform !== 'win32') {
      fs.accessSync(realCandidate, fs.constants.X_OK);
    }
    return true;
  } catch {
    return false;
  }
}

export function inspectPlatformPackage(
  manifest,
  pkgRoot,
  platformKey,
  { expectedVersion = null, requireFn = null } = {},
) {
  const platMeta = getPlatformMeta(manifest, platformKey);
  if (!platMeta) return { status: 'unsupported', dir: null, version: null };
  const req = requireFn || createRequire(path.join(pkgRoot, 'package.json'));
  let pkgJsonPath;
  try {
    pkgJsonPath = req.resolve(`${platMeta.packageName}/package.json`);
  } catch {
    return { status: 'missing', dir: null, version: null, packageName: platMeta.packageName };
  }

  try {
    const platPkg = JSON.parse(fs.readFileSync(pkgJsonPath, 'utf8'));
    if (platPkg?.name !== platMeta.packageName) {
      return {
        status: 'invalid',
        dir: path.dirname(pkgJsonPath),
        version: platPkg?.version || null,
        packageName: platMeta.packageName,
        detail: `resolved package.json name '${String(platPkg?.name)}' != '${platMeta.packageName}'`,
      };
    }
    if (expectedVersion && platPkg.version !== expectedVersion) {
      return {
        status: 'version-mismatch',
        dir: path.dirname(pkgJsonPath),
        version: String(platPkg.version || ''),
        expectedVersion,
        packageName: platMeta.packageName,
      };
    }
    return {
      status: 'ok',
      dir: path.dirname(pkgJsonPath),
      version: String(platPkg.version || ''),
      packageName: platMeta.packageName,
    };
  } catch (err) {
    return {
      status: 'invalid',
      dir: path.dirname(pkgJsonPath),
      version: null,
      packageName: platMeta.packageName,
      detail: err.message,
    };
  }
}

export function resolvePlatformPackageDir(
  manifest,
  pkgRoot,
  platformKey,
  requireFn = null,
  expectedVersion = null,
) {
  const info = inspectPlatformPackage(manifest, pkgRoot, platformKey, {
    expectedVersion,
    requireFn,
  });
  return info.status === 'ok' ? info.dir : null;
}

export function resolveBinaryPath(
  binName,
  {
    pkgRoot,
    pkgVersion = null,
    manifest,
    platformKey = getPlatformKey(),
    hostPlatformKey = getHostPlatformKey(),
    env = process.env,
    requireFn = null,
    requireExec = false,
  },
) {
  const binMeta = getBinaryMeta(manifest, binName);
  if (!binMeta) {
    return {
      ok: false,
      reason: 'unknown-binary',
      binName,
      message: `Unknown binary '${binName}'.`,
    };
  }

  const platMeta = getPlatformMeta(manifest, platformKey);
  const exeExt = getExeExt(manifest, platformKey);
  const fileName = `${binName}${exeExt}`;
  const isWinTarget = isWindowsPlatform(platformKey);
  const checkExec = requireExec && !isWinTarget && process.platform !== 'win32';

  if (!platMeta) {
    const supported = Object.keys(manifest.platforms).join(', ');
    return {
      ok: false,
      reason: 'unsupported-platform',
      binName,
      platformKey,
      message: `Platform '${platformKey}' is not in the prebuilt matrix (${supported}). Build from source with Cargo 1.88+ if supported.`,
    };
  }

  if (!binMeta.platforms.includes(platformKey)) {
    const mod = manifest.modules.find((m) => m.id === binMeta.module);
    const note = isWinTarget && mod?.windowsNote ? ` ${mod.windowsNote}` : '';
    return {
      ok: false,
      reason: 'unsupported-platform',
      binName,
      platformKey,
      message: `Binary '${binName}' is not yet available for '${platformKey}'.${note}`,
    };
  }

  // 1. Explicit override directory (require absolute path to prevent CWD .env hijacking)
  if (env.MOCHAN_SKILLS_BIN_DIR && env.MOCHAN_SKILLS_BIN_DIR.trim()) {
    const rawOverride = env.MOCHAN_SKILLS_BIN_DIR.trim();
    if (path.isAbsolute(rawOverride)) {
      const overrideDir = path.resolve(rawOverride);
      const overridePath = path.join(overrideDir, fileName);
      if (isContainedRegularFile(overrideDir, overridePath, { requireExec: checkExec })) {
        return { ok: true, binName, path: overridePath, source: 'env-override' };
      }
    }
  }

  // 2. Installed optionalDependency platform package (exact name & version verified)
  const platInfo = inspectPlatformPackage(manifest, pkgRoot, platformKey, {
    expectedVersion: pkgVersion,
    requireFn,
  });
  if (platInfo.status === 'version-mismatch') {
    return {
      ok: false,
      reason: 'version-mismatch',
      binName,
      platformKey,
      expectedPackage: platMeta.packageName,
      expectedVersion: platInfo.expectedVersion,
      foundVersion: platInfo.version,
      message:
        `Refusing mismatched binary package '${platMeta.packageName}@${platInfo.version}' ` +
        `(expected '${platInfo.expectedVersion}'). Reinstall '${manifest.packageName}@${platInfo.expectedVersion}'.`,
    };
  }
  if (platInfo.status === 'ok') {
    const platBinDir = path.join(platInfo.dir, 'bin');
    const candidate = path.join(platBinDir, fileName);
    if (isContainedRegularFile(platBinDir, candidate, { requireExec: checkExec })) {
      return {
        ok: true,
        binName,
        path: candidate,
        source: 'platform-package',
        packageName: platMeta.packageName,
      };
    }
  }

  // 3. Developer local git checkout fallback — strictly when target matches host OS/arch
  if (platformKey === hostPlatformKey) {
    const localBinDir = path.join(pkgRoot, binMeta.module, 'bin');
    const localCandidate = path.join(localBinDir, fileName);
    if (isContainedRegularFile(localBinDir, localCandidate, { requireExec: checkExec })) {
      return { ok: true, binName, path: localCandidate, source: 'local-checkout' };
    }
  }

  return {
    ok: false,
    reason: 'missing-binary',
    binName,
    platformKey,
    expectedPackage: platMeta.packageName,
    message:
      `Could not find prebuilt binary '${fileName}' for '${platformKey}'. ` +
      `Expected optional package '${platMeta.packageName}' (check you did not install with --omit=optional / --no-optional), ` +
      `or set MOCHAN_SKILLS_BIN_DIR to an absolute directory containing '${fileName}'.`,
  };
}

function splitPathEnv(rawPath, isWin) {
  const delim = isWin ? ';' : ':';
  return rawPath
    .split(delim)
    .map((seg) => (isWin ? seg.trim().replace(/^"(.*)"$/, '$1') : seg.trim()))
    .filter(Boolean);
}

export function findExecutableOnPath(names, env = process.env, isWin = process.platform === 'win32') {
  const rawPath = env.PATH || env.Path || '';
  if (!rawPath) return null;
  const dirs = splitPathEnv(rawPath, isWin);
  const exts = isWin
    ? (env.PATHEXT || '.EXE;.CMD;.BAT;.COM').split(';').filter(Boolean)
    : [''];

  for (const name of names) {
    for (const dir of dirs) {
      const hasExt = isWin && path.extname(name) !== '';
      const candidates = hasExt ? [path.join(dir, name)] : exts.map((ext) => path.join(dir, `${name}${ext}`));
      for (const candidate of candidates) {
        try {
          const st = fs.statSync(candidate);
          if (!st.isFile()) continue;
          if (!isWin && (st.mode & 0o111) === 0) continue;
          return candidate;
        } catch {
          // continue scanning
        }
      }
    }
  }
  return null;
}

export function isDirOnPath(dirPath, env = process.env, isWin = process.platform === 'win32') {
  const rawPath = env.PATH || env.Path || '';
  if (!rawPath) return false;
  const target = normalizeForCompare(path.resolve(dirPath), isWin);
  for (const entry of splitPathEnv(rawPath, isWin)) {
    if (normalizeForCompare(path.resolve(entry), isWin) === target) {
      return true;
    }
  }
  return false;
}

function normalizeForCompare(p, isWin) {
  const trimmed = p.length > 1 ? p.replace(/[\\/]+$/, '') : p;
  return isWin ? trimmed.toLowerCase() : trimmed;
}
