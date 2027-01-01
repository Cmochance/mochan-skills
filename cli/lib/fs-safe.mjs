import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { isSafeId } from './manifest.mjs';
import { isDarwinArm64, isWindowsPlatform } from './platform.mjs';

const PRESERVED_FILE_PATTERNS = [
  /^config\.local\./i,
  /^passphrase\.local\./i,
  /^mcp_config\.local\./i,
  /\.jsonl$/i,
];

const IGNORED_COPY_NAMES = new Set(['.DS_Store', '__pycache__']);
const CODESIGN_BIN = '/usr/bin/codesign';

export function isPreservedUserFile(fileName) {
  return PRESERVED_FILE_PATTERNS.some((re) => re.test(fileName));
}

export function isIgnoredCopyEntry(fileName) {
  return IGNORED_COPY_NAMES.has(fileName) || /\.py[cod]$/i.test(fileName);
}

/**
 * Resolves the deepest existing ancestor via realpathSync and re-attaches the
 * remaining non-existent tail so containment checks catch symlinks below a root
 * (as well as macOS /var -> /private/var) without requiring the leaf to exist.
 */
function canonicalizeWithTail(inputPath) {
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

export function assertInsideRoot(
  rootDir,
  targetPath,
  { strictChild = false, allowLeafSymlink = false } = {},
) {
  if (typeof targetPath !== 'string' || targetPath.length === 0 || targetPath.includes('\0')) {
    const desc = typeof targetPath === 'string' ? targetPath : Object.prototype.toString.call(targetPath);
    throw new Error(`Path traversal refused (invalid target path): '${desc}' vs '${rootDir}'`);
  }
  if (targetPath.split(/[\\/]/).some((seg) => seg === '.' || seg === '..')) {
    throw new Error(`Path traversal refused (relative segment): '${targetPath}' vs '${rootDir}'`);
  }
  if (
    (strictChild || allowLeafSymlink) &&
    /[\\/]+$/.test(targetPath) &&
    path.parse(targetPath).root !== targetPath
  ) {
    throw new Error(`Path traversal refused (trailing separator): '${targetPath}' vs '${rootDir}'`);
  }

  const realRoot = canonicalizeWithTail(rootDir);
  const resolvedTarget = path.resolve(targetPath);
  let realTarget;
  if (allowLeafSymlink) {
    const parent = path.dirname(resolvedTarget);
    if (parent === resolvedTarget) {
      realTarget = canonicalizeWithTail(resolvedTarget);
    } else {
      realTarget = path.join(canonicalizeWithTail(parent), path.basename(resolvedTarget));
    }
  } else {
    realTarget = canonicalizeWithTail(resolvedTarget);
  }

  const isWinHost = process.platform === 'win32';
  const r = isWinHost ? realRoot.toLowerCase() : realRoot;
  const t = isWinHost ? realTarget.toLowerCase() : realTarget;
  const prefix = r.endsWith(path.sep) ? r : r + path.sep;
  if (strictChild) {
    if (!t.startsWith(prefix)) {
      throw new Error(`Path traversal refused (must be strict child): '${targetPath}' vs '${rootDir}'`);
    }
    return realTarget;
  }
  if (t !== r && !t.startsWith(prefix)) {
    throw new Error(`Path traversal refused: '${targetPath}' escapes '${rootDir}'`);
  }
  return realTarget;
}

export function assertNotSymlinkOrFileDir(dirPath) {
  try {
    const st = fs.lstatSync(dirPath);
    if (st.isSymbolicLink()) {
      throw new Error(
        `Refusing to write through existing symlink '${dirPath}'. Remove the legacy symlink first and re-run install.`,
      );
    }
    if (!st.isDirectory()) {
      throw new Error(`Refusing to overwrite non-directory path '${dirPath}' with a directory.`);
    }
  } catch (err) {
    if (err && err.code === 'ENOENT') return;
    throw err;
  }
}

function randomTag() {
  return `${process.pid}.${crypto.randomBytes(8).toString('hex')}`;
}

function ensureNotRealDirectory(dst) {
  try {
    const st = fs.lstatSync(dst);
    if (st.isDirectory() && !st.isSymbolicLink()) {
      throw new Error(`Refusing to overwrite existing directory: ${dst}`);
    }
    return st;
  } catch (err) {
    if (err && err.code === 'ENOENT') return null;
    throw err;
  }
}

export function unlinkIfSymlinkToDir(dst, existingStat) {
  if (!existingStat || !existingStat.isSymbolicLink()) return;
  let targetStat;
  try {
    targetStat = fs.statSync(dst);
  } catch (err) {
    // Dangling, looping, or non-directory-component symlink target is safe to replace via renameSync.
    if (err && (err.code === 'ENOENT' || err.code === 'ELOOP' || err.code === 'ENOTDIR')) {
      return;
    }
    throw err;
  }
  if (targetStat.isDirectory()) {
    fs.rmSync(dst, { force: true });
  }
}

function isSamePathOrInode(a, b) {
  const ra = path.resolve(a);
  const rb = path.resolve(b);
  if (ra === rb) return true;
  if (process.platform === 'win32' || process.platform === 'darwin') {
    if (ra.toLowerCase() === rb.toLowerCase()) return true;
  }
  if (process.platform !== 'win32') {
    try {
      const sa = fs.lstatSync(ra);
      const sb = fs.lstatSync(rb);
      if (sa.dev === sb.dev && sa.ino === sb.ino) return true;
    } catch {
      // ignore missing path
    }
  }
  return false;
}

export function writeFileAtomic(dst, content, { mode = 0o644 } = {}) {
  const parent = path.dirname(dst);
  fs.mkdirSync(parent, { recursive: true });
  const existing = ensureNotRealDirectory(dst);
  const tmp = path.join(parent, `.${path.basename(dst)}.${randomTag()}.tmp`);
  try {
    fs.writeFileSync(tmp, content, {
      encoding: 'utf8',
      flag: 'wx',
      mode: process.platform === 'win32' ? undefined : mode,
    });
    if (process.platform !== 'win32') {
      fs.chmodSync(tmp, mode);
    }
    unlinkIfSymlinkToDir(dst, existing);
    fs.renameSync(tmp, dst);
  } catch (err) {
    try {
      fs.rmSync(tmp, { force: true });
    } catch {
      // ignore cleanup failure
    }
    throw err;
  }
}

export function copyFileAtomic(src, dst, { mode = null } = {}) {
  const parent = path.dirname(dst);
  fs.mkdirSync(parent, { recursive: true });
  const existing = ensureNotRealDirectory(dst);
  const tmp = path.join(parent, `.${path.basename(dst)}.${randomTag()}.tmp`);
  try {
    fs.copyFileSync(src, tmp, fs.constants.COPYFILE_EXCL);
    if (process.platform !== 'win32' && mode !== null) {
      fs.chmodSync(tmp, mode);
    }
    unlinkIfSymlinkToDir(dst, existing);
    fs.renameSync(tmp, dst);
  } catch (err) {
    try {
      fs.rmSync(tmp, { force: true });
    } catch {
      // ignore cleanup failure
    }
    throw err;
  }
}

export function installBinaryAtomic(
  src,
  dst,
  { platformKey, skipCodesign = false, spawnFn = spawnSync } = {},
) {
  const parent = path.dirname(dst);
  fs.mkdirSync(parent, { recursive: true });
  ensureNotRealDirectory(dst);

  const tmp = path.join(parent, `.${path.basename(dst)}.${randomTag()}.tmp`);
  try {
    fs.copyFileSync(src, tmp, fs.constants.COPYFILE_EXCL);
    if (!isWindowsPlatform(platformKey) && process.platform !== 'win32') {
      fs.chmodSync(tmp, 0o755);
    }
    if (isDarwinArm64(platformKey) && process.platform === 'darwin' && !skipCodesign) {
      const sign = spawnFn(CODESIGN_BIN, ['--force', '--sign', '-', path.resolve(tmp)], {
        encoding: 'utf8',
      });
      if (sign.error || sign.status !== 0) {
        const detail = sign.error ? sign.error.message : (sign.stderr || sign.stdout || '').trim();
        throw new Error(`codesign failed for '${dst}': ${detail || `exit ${sign.status}`}`);
      }
    }
    // Apple Silicon AMFI rule: unlink old inode before placing replacement binary.
    fs.rmSync(dst, { force: true });
    fs.renameSync(tmp, dst);
  } catch (err) {
    try {
      fs.rmSync(tmp, { force: true });
    } catch {
      // ignore cleanup failure
    }
    throw err;
  }
}

export function copyTreePreservingLocal(
  src,
  dst,
  stats = { copied: 0, preserved: [], skippedSymlinks: [] },
) {
  const st = fs.lstatSync(src);
  if (st.isSymbolicLink()) {
    stats.skippedSymlinks.push(src);
    return stats;
  }
  const base = path.basename(src);
  if (isIgnoredCopyEntry(base)) return stats;

  if (st.isDirectory()) {
    assertNotSymlinkOrFileDir(dst);
    fs.mkdirSync(dst, { recursive: true });
    for (const entry of fs.readdirSync(src, { withFileTypes: true })) {
      if (isIgnoredCopyEntry(entry.name)) continue;
      copyTreePreservingLocal(path.join(src, entry.name), path.join(dst, entry.name), stats);
    }
    return stats;
  }

  if (st.isFile()) {
    if (isPreservedUserFile(base)) {
      stats.preserved.push(fs.existsSync(dst) ? dst : src);
      return stats;
    }
    const mode = process.platform === 'win32'
      ? null
      : (st.mode & 0o111) !== 0
        ? 0o755
        : 0o644;
    copyFileAtomic(src, dst, { mode });
    stats.copied += 1;
  }
  return stats;
}

export function installSymlinkAtomic(target, linkPath) {
  const parent = path.dirname(linkPath);
  fs.mkdirSync(parent, { recursive: true });
  const existing = ensureNotRealDirectory(linkPath);
  const tmpLink = path.join(parent, `.${path.basename(linkPath)}.${randomTag()}.lnk`);
  try {
    fs.symlinkSync(target, tmpLink);
    unlinkIfSymlinkToDir(linkPath, existing);
    fs.renameSync(tmpLink, linkPath);
  } catch (err) {
    try {
      fs.rmSync(tmpLink, { force: true });
    } catch {
      // ignore cleanup failure
    }
    throw err;
  }
}

export function escapeCmdPath(p) {
  if (/[\r\n\0"]/.test(p)) {
    throw new Error(`Unsafe character in Windows wrapper path: ${p}`);
  }
  return p.replace(/%/g, '%%');
}

export function escapePowerShellSingle(p) {
  if (/[\r\n\0\u0085\u2028\u2029]/.test(p)) {
    throw new Error(`Unsafe character in PowerShell wrapper path: ${p}`);
  }
  // PowerShell lexer treats U+2018..U+201B as single-quote delimiters alongside ASCII '.
  return p.replace(/['\u2018\u2019\u201a\u201b]/g, '$&$&');
}

export function installWindowsLauncher(targetFile, binDir, binName, runtime) {
  if (!isSafeId(binName)) {
    throw new Error(`Invalid binary name: ${binName}`);
  }
  assertNotSymlinkOrFileDir(binDir);
  fs.mkdirSync(binDir, { recursive: true });
  const cmdPath = path.join(binDir, `${binName}.cmd`);
  const ps1Path = path.join(binDir, `${binName}.ps1`);
  assertInsideRoot(binDir, cmdPath, { strictChild: true, allowLeafSymlink: true });
  assertInsideRoot(binDir, ps1Path, { strictChild: true, allowLeafSymlink: true });

  const cmdTarget = escapeCmdPath(targetFile);
  const psTarget = escapePowerShellSingle(targetFile);

  if (runtime === 'exe') {
    const cmdBody = [
      '@echo off',
      'setlocal DisableDelayedExpansion',
      'set "NoDefaultCurrentDirectoryInExePath=1"',
      `"${cmdTarget}" %*`,
      'exit /b %errorlevel%',
      '',
    ].join('\r\n');
    const psBody = [
      '#!/usr/bin/env pwsh',
      `& '${psTarget}' @args`,
      'exit $LASTEXITCODE',
      '',
    ].join('\r\n');
    writeFileAtomic(cmdPath, cmdBody);
    writeFileAtomic(ps1Path, psBody);
    return [cmdPath, ps1Path];
  }

  if (runtime === 'python3') {
    // Prefer `py -3` over `python` to avoid the Windows Store 0-byte python.exe stub.
    // Use $PATH: in where.exe + NoDefaultCurrentDirectoryInExePath to block CWD hijacking,
    // and goto labels (outside parens) so %errorlevel% is evaluated after python exits.
    const cmdBody = [
      '@echo off',
      'setlocal DisableDelayedExpansion',
      'set "NoDefaultCurrentDirectoryInExePath=1"',
      'set "PY_BIN="',
      'for /f "delims=" %%I in (\'%SystemRoot%\\System32\\where.exe $PATH:py 2^>nul\') do (',
      '  set "PY_BIN=%%I"',
      '  goto :run_py',
      ')',
      'for /f "delims=" %%I in (\'%SystemRoot%\\System32\\where.exe $PATH:python 2^>nul\') do (',
      '  set "PY_BIN=%%I"',
      '  goto :run_python',
      ')',
      'echo ERROR: Python 3.10+ not found on PATH. >&2',
      'exit /b 127',
      ':run_py',
      `"%PY_BIN%" -3 "${cmdTarget}" %*`,
      'exit /b %errorlevel%',
      ':run_python',
      `"%PY_BIN%" "${cmdTarget}" %*`,
      'exit /b %errorlevel%',
      '',
    ].join('\r\n');
    const psBody = [
      '#!/usr/bin/env pwsh',
      '$launcher = Get-Command py -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1',
      'if ($launcher) {',
      `  & $launcher.Source -3 '${psTarget}' @args`,
      '  exit $LASTEXITCODE',
      '}',
      '$py = Get-Command python -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1',
      'if ($py) {',
      `  & $py.Source '${psTarget}' @args`,
      '  exit $LASTEXITCODE',
      '}',
      '[Console]::Error.WriteLine("ERROR: Python 3.10+ not found on PATH.")',
      'exit 127',
      '',
    ].join('\r\n');
    writeFileAtomic(cmdPath, cmdBody);
    writeFileAtomic(ps1Path, psBody);
    return [cmdPath, ps1Path];
  }

  if (runtime === 'node') {
    const cmdBody = [
      '@echo off',
      'setlocal DisableDelayedExpansion',
      'set "NoDefaultCurrentDirectoryInExePath=1"',
      'set "NODE_BIN="',
      'for /f "delims=" %%I in (\'%SystemRoot%\\System32\\where.exe $PATH:node 2^>nul\') do (',
      '  set "NODE_BIN=%%I"',
      '  goto :run_node',
      ')',
      'echo ERROR: Node.js 18+ not found on PATH. >&2',
      'exit /b 127',
      ':run_node',
      `"%NODE_BIN%" "${cmdTarget}" %*`,
      'exit /b %errorlevel%',
      '',
    ].join('\r\n');
    const psBody = [
      '#!/usr/bin/env pwsh',
      '$nodeBin = Get-Command node -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1',
      'if ($nodeBin) {',
      `  & $nodeBin.Source '${psTarget}' @args`,
      '  exit $LASTEXITCODE',
      '}',
      '[Console]::Error.WriteLine("ERROR: Node.js 18+ not found on PATH.")',
      'exit 127',
      '',
    ].join('\r\n');
    writeFileAtomic(cmdPath, cmdBody);
    writeFileAtomic(ps1Path, psBody);
    return [cmdPath, ps1Path];
  }

  throw new Error(`Unsupported Windows launcher runtime '${runtime}' for '${binName}'.`);
}

export function installBinEntry(
  targetFile,
  binDir,
  binName,
  { platformKey, runtime = null } = {},
) {
  if (!isSafeId(binName)) {
    throw new Error(`Invalid binary name: ${binName}`);
  }
  if (isWindowsPlatform(platformKey)) {
    if (runtime === null) {
      const sameExe = path.join(binDir, `${binName}.exe`);
      if (isSamePathOrInode(targetFile, sameExe)) {
        return [sameExe];
      }
      // Emit .cmd/.ps1 launchers instead of copying .exe so current_exe() stays
      // inside <module>/bin/ (preserving per-module config.local.json discovery).
      return installWindowsLauncher(targetFile, binDir, binName, 'exe');
    }
    return installWindowsLauncher(targetFile, binDir, binName, runtime);
  }

  assertNotSymlinkOrFileDir(binDir);
  const linkPath = path.join(binDir, binName);
  assertInsideRoot(binDir, linkPath, { strictChild: true, allowLeafSymlink: true });
  if (!isSamePathOrInode(targetFile, linkPath)) {
    installSymlinkAtomic(targetFile, linkPath);
  }
  return [linkPath];
}

/**
 * Spawns npm without hitting Windows Node >=18.20.2/24 EINVAL on npm.cmd
 * (CVE-2024-27980) and without enabling `shell: true`.
 */
export function spawnNpm(args, opts = {}, spawnFn = spawnSync) {
  if (process.platform === 'win32') {
    const envExec = process.env.npm_execpath;
    const candidates = [
      envExec && /(?:^|[\\/])npm-cli\.js$/i.test(envExec) ? envExec : null,
      path.join(path.dirname(process.execPath), 'node_modules', 'npm', 'bin', 'npm-cli.js'),
    ].filter(Boolean);
    for (const cliJs of candidates) {
      if (fs.existsSync(cliJs)) {
        return spawnFn(process.execPath, [cliJs, ...args], opts);
      }
    }
    return {
      status: null,
      stdout: '',
      stderr: '',
      error: new Error('Could not locate npm-cli.js for safe Windows invocation.'),
    };
  }
  return spawnFn('npm', args, opts);
}

/**
 * Spawns a CLI command safely on Windows even when resolved to a .cmd/.bat shim
 * (avoiding direct .cmd spawn EINVAL under Node CVE-2024-27980).
 */
export function formatWindowsCmdLine(exePath, args) {
  const safeArg = (value) => {
    // Reject `%`, `!`, cmd metacharacters, and trailing `\` (which would escape
    // the closing quote). Unlike batch files, `cmd.exe /c` does NOT collapse `%%`.
    if (/[\r\n\0"&|<>^%!]/u.test(value) || value.endsWith('\\')) {
      throw new Error(`Refusing unsafe character in Windows .cmd argument: ${value}`);
    }
    return `"${value}"`;
  };
  const parts = [safeArg(exePath), ...args.map(safeArg)];
  return `"${parts.join(' ')}"`;
}

export function spawnCliSafe(exePath, args, opts = {}, spawnFn = spawnSync) {
  if (process.platform === 'win32' && /\.(?:cmd|bat)$/i.test(exePath)) {
    const cmdLine = formatWindowsCmdLine(exePath, args);
    const comspec = process.env.ComSpec || 'cmd.exe';
    return spawnFn(comspec, ['/d', '/s', '/c', cmdLine], {
      ...opts,
      windowsVerbatimArguments: true,
    });
  }
  return spawnFn(exePath, args, opts);
}

export function rewriteHooksJsonForWindows(rawJson, binaryNames) {
  const binSet = new Set(binaryNames);
  const parsed = JSON.parse(rawJson);

  function visit(node) {
    if (Array.isArray(node)) {
      for (const item of node) visit(item);
      return;
    }
    if (!node || typeof node !== 'object') return;
    if (typeof node.command === 'string') {
      const m = node.command.match(/^\.\/bin\/([A-Za-z0-9._-]+)$/);
      if (m && binSet.has(m[1]) && !m[1].endsWith('.exe')) {
        node.command = `./bin/${m[1]}.exe`;
      }
    }
    for (const val of Object.values(node)) {
      visit(val);
    }
  }

  visit(parsed);
  return `${JSON.stringify(parsed, null, 2)}\n`;
}

export function removeDirPreservingLocal(dirPath, rootGuard) {
  const result = { removed: [], preserved: [] };
  const safeDir = assertInsideRoot(rootGuard, dirPath, { strictChild: true, allowLeafSymlink: true });
  let topStat;
  try {
    topStat = fs.lstatSync(safeDir);
  } catch (err) {
    if (err && err.code === 'ENOENT') return result;
    throw err;
  }

  function clean(current, preStat = null) {
    const st = preStat || fs.lstatSync(current);
    if (st.isSymbolicLink() || st.isFile()) {
      const name = path.basename(current);
      if (st.isFile() && isPreservedUserFile(name)) {
        result.preserved.push(current);
        return false;
      }
      fs.rmSync(current, { force: true });
      result.removed.push(current);
      return true;
    }
    if (st.isDirectory()) {
      let allRemoved = true;
      for (const entry of fs.readdirSync(current)) {
        const childRemoved = clean(path.join(current, entry));
        if (!childRemoved) allRemoved = false;
      }
      if (allRemoved) {
        fs.rmdirSync(current);
      }
      return allRemoved;
    }
    return false;
  }

  clean(safeDir, topStat);
  return result;
}
