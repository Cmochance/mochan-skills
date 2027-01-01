import { execFileSync, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { assertInsideRoot, assertNotSymlinkOrFileDir } from '../../cli/lib/fs-safe.mjs';

const SCRIPT_REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const VALID_MODES = new Set(['fmt', 'check', 'clippy', 'check-all', 'test', 'release', 'all']);
const PKG_NAME_RE = /^[A-Za-z0-9_][A-Za-z0-9_-]{0,127}$/;
const BIN_NAME_RE = /^[A-Za-z0-9._-]+$/;
const REPO_NAME_RE = /^[A-Za-z0-9._][A-Za-z0-9._-]{0,127}$/;
const SAFE_REMOTE_ARG_RE = /^[A-Za-z0-9_./=-]+$/;
const EXCLUDED_ARCHIVE_DIRS = new Set([
  '.git', 'target', '.cargo-target', '.build', 'build', 'dist', 'node_modules', '.e2b-cache',
  '.next', '.turbo', 'coverage', 'data', 'logs', 'screenshots', '__pycache__', '.pytest_cache', '.tavily', '.cloudflare',
]);
const EXCLUDED_EXACT_FILES = new Set(['.git', '.DS_Store', 'AGENTS.md', 'CLAUDE.md', 'GEMINI.md', '.netrc', '.npmrc', '.cargo-ok']);

let warnedDefaultMainRepoFallback = false;
const defaultWarnFn = (msg) => process.stderr.write(`[e2b-build] ${msg}\n`);

export class BuildExitError extends Error {
  constructor(message, code = 1) { super(message); this.exitCode = code; }
}

const wrapExit = (fn) => { try { return fn(); } catch (err) { if (err instanceof BuildExitError) throw err; throw new BuildExitError(err?.message || String(err)); } };
const assertPathString = (val, flag) => { if (typeof val !== 'string' || !val || val.includes('\0')) throw new BuildExitError(`Invalid ${flag} value: '${val}'`); };
const safeLstat = (p) => { try { return fs.lstatSync(p); } catch (err) { if (err?.code === 'ENOENT') return null; throw err; } };
export const shQuote = (value) => `'${String(value).replace(/'/g, "'\\''")}'`;
export function resolveXdgCacheBase(rawXdg, homedir = os.homedir()) {
  const trimmed = typeof rawXdg === 'string' ? rawXdg.trim() : '';
  if (!trimmed) return path.join(homedir, '.cache');
  const res = trimmed === '~' ? homedir : trimmed.startsWith('~/') ? path.join(homedir, trimmed.slice(2)) : trimmed;
  return path.isAbsolute(res) ? res : path.join(homedir, '.cache');
}
export const sanitizeMetadataValue = (raw, fallback = 'unknown') =>
  String(raw ?? '').trim().replace(/[^A-Za-z0-9._-]+/g, '_').replace(/^_+|_+$/g, '').slice(0, 128) || fallback;
export function ensureAbsentOrRegularFileSync(filePath, label) {
  const st = safeLstat(filePath);
  if (!st) return null;
  if (st.isSymbolicLink() || !st.isFile()) throw new BuildExitError(`Refusing non-regular or symbolic link ${label}: ${filePath}`);
  return st;
}
function ensureExistingDirSync(dirPath, label) {
  const st = safeLstat(dirPath);
  if (!st) throw new BuildExitError(`Missing ${label}: ${dirPath}`);
  if (st.isSymbolicLink() || !st.isDirectory()) throw new BuildExitError(`Refusing non-directory or symbolic link ${label}: ${dirPath}`);
  return st;
}
const ensureExistingRegularFileSync = (filePath, label) => {
  const st = ensureAbsentOrRegularFileSync(filePath, label);
  if (!st) throw new BuildExitError(`Missing ${label}: ${filePath}`);
  return st;
};

function canonicalizeWithTail(inputPath) {
  const resolved = path.resolve(inputPath);
  const tail = [];
  let cursor = resolved;
  while (true) {
    try {
      const real = fs.realpathSync(cursor);
      return tail.length > 0 ? path.join(real, ...tail.reverse()) : real;
    } catch (err) {
      if (!err || (err.code !== 'ENOENT' && err.code !== 'ENOTDIR')) throw err;
      const parent = path.dirname(cursor);
      if (parent === cursor) return resolved;
      tail.push(path.basename(cursor));
      cursor = parent;
    }
  }
}

function isPathInside(rootDir, targetPath, { strict = false } = {}) {
  const r = canonicalizeWithTail(rootDir);
  const t = canonicalizeWithTail(targetPath);
  const rn = process.platform === 'win32' ? r.toLowerCase() : r;
  const tn = process.platform === 'win32' ? t.toLowerCase() : t;
  const prefix = rn.endsWith(path.sep) ? rn : rn + path.sep;
  return strict ? tn.startsWith(prefix) : tn === rn || tn.startsWith(prefix);
}

function listLexicalPrefixes(absPath) {
  const prefixes = [];
  let cursor = path.resolve(absPath);
  while (true) {
    prefixes.push(cursor);
    const parent = path.dirname(cursor);
    if (parent === cursor) break;
    cursor = parent;
  }
  return prefixes.reverse();
}

function verifyDirChainNotSymlink(rootDir, dirCandidate) {
  const resolvedRoot = path.resolve(rootDir);
  const realRoot = canonicalizeWithTail(resolvedRoot);
  const resolvedCand = path.resolve(dirCandidate);
  const norm = (p) => (process.platform === 'win32' ? p.toLowerCase() : p);
  const normRealRoot = norm(realRoot);
  const normResolvedRoot = norm(resolvedRoot);
  const prefixes = listLexicalPrefixes(resolvedCand);
  let matchIdx = -1;
  for (let i = 0; i < prefixes.length; i++) {
    if (norm(canonicalizeWithTail(prefixes[i])) === normRealRoot) {
      matchIdx = i;
      break;
    }
  }
  if (matchIdx === -1) {
    if (isPathInside(realRoot, canonicalizeWithTail(resolvedCand))) {
      throw new BuildExitError(`Refusing symbolic link path jumping into ${resolvedRoot}: ${dirCandidate}`);
    }
    return;
  }
  const base = prefixes[matchIdx];
  if (norm(base) !== normResolvedRoot && norm(base) !== normRealRoot) {
    wrapExit(() => assertNotSymlinkOrFileDir(base));
  }
  for (let i = matchIdx + 1; i < prefixes.length; i++) {
    wrapExit(() => assertNotSymlinkOrFileDir(prefixes[i]));
  }
}

export function sanitizedGitEnv(baseEnv = process.env) {
  const env = Object.fromEntries(Object.entries(baseEnv).filter(([k]) => !k.toUpperCase().startsWith('GIT_') || k.toUpperCase() === 'GIT_EXEC_PATH'));
  env.GIT_OPTIONAL_LOCKS = '0';
  return env;
}
const gitOpts = (env) => ({ encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], env: sanitizedGitEnv(env) });
function runGitRevParse(startDir, flag, { execFn = execFileSync, env = process.env } = {}) {
  try {
    const out = execFn('git', ['-C', startDir, 'rev-parse', '--path-format=absolute', flag], gitOpts(env)).trim();
    return out ? path.resolve(startDir, out) : null;
  } catch { return null; }
}
export const getGitTopLevel = (startDir, opts = {}) => runGitRevParse(startDir, '--show-toplevel', opts);
export const getGitCommonDir = (startDir, opts = {}) => runGitRevParse(startDir, '--git-common-dir', opts);

export function getMainRepoRoot({ repoRoot = SCRIPT_REPO_ROOT, execFn = execFileSync, warnFn = defaultWarnFn, env = process.env } = {}) {
  const isDefault = repoRoot === SCRIPT_REPO_ROOT && execFn === execFileSync && warnFn === defaultWarnFn && env === process.env;
  const emitWarn = (detail) => {
    if (isDefault) { if (warnedDefaultMainRepoFallback) return; warnedDefaultMainRepoFallback = true; }
    warnFn(`Warning: failed resolving git main repo root for ${repoRoot} (${detail}); falling back to ${repoRoot} (linked worktrees will not share cache).`);
  };
  try {
    const commonDir = execFn('git', ['-C', repoRoot, 'rev-parse', '--path-format=absolute', '--git-common-dir'], gitOpts(env)).trim();
    if (commonDir) return path.dirname(path.resolve(repoRoot, commonDir));
    emitWarn('git returned empty --git-common-dir');
  } catch (err) {
    emitWarn((typeof err?.stderr === 'string' && err.stderr.trim()) || err?.message || String(err));
  }
  return repoRoot;
}

export function isSameGitRepoFamily(dirA, dirB, opts = {}) {
  const commonA = getGitCommonDir(dirA, opts);
  const commonB = getGitCommonDir(dirB, opts);
  if (!commonA || !commonB) return false;
  const norm = (p) => { try { return fs.realpathSync(p); } catch { return path.resolve(p); } };
  return norm(commonA) === norm(commonB);
}

export function isGitIgnoredAndUntracked(repoRoot, absCandidatePath, { spawnFn = spawnSync, env = process.env } = {}) {
  const rel = path.relative(canonicalizeWithTail(repoRoot), canonicalizeWithTail(absCandidatePath)).split(path.sep).join('/');
  if (!rel || rel === '..' || rel.startsWith('../') || rel === '.git' || rel.startsWith('.git/')) return false;
  const opts = gitOpts(env);
  const ls = spawnFn('git', ['-C', repoRoot, 'ls-files', '--', rel], opts);
  if (ls.error || ls.status !== 0 || (ls.stdout || '').trim().length > 0) return false;
  for (const probe of [rel, `${rel.replace(/\/+$/, '')}/`]) {
    const ig = spawnFn('git', ['-C', repoRoot, 'check-ignore', '-q', '--no-index', '--', probe], opts);
    if (!ig.error && ig.status === 0) return true;
  }
  return false;
}

export function stripTomlLineComment(line) {
  let inSingle = false; let inDouble = false; let escaped = false;
  for (let i = 0; i < line.length; i++) {
    const ch = line[i];
    if (inSingle) { if (ch === "'") inSingle = false; }
    else if (inDouble) { if (escaped) escaped = false; else if (ch === '\\') escaped = true; else if (ch === '"') inDouble = false; }
    else if (ch === "'") inSingle = true;
    else if (ch === '"') inDouble = true;
    else if (ch === '#') return line.slice(0, i);
  }
  return line;
}

function parseCargoTomlNames(tomlText) {
  let section = ''; let binName = null; let pkgName = null;
  for (const rawLine of tomlText.split(/\r?\n/)) {
    const line = stripTomlLineComment(rawLine).trim();
    if (!line) continue;
    if (line.startsWith('[[')) { const m = line.match(/^\[\[\s*([A-Za-z0-9_.-]+)\s*\]\]$/); section = m ? `[[${m[1]}]]` : ''; continue; }
    if (line.startsWith('[')) { const m = line.match(/^\[\s*([A-Za-z0-9_.-]+)\s*\]$/); section = m ? `[${m[1]}]` : ''; continue; }
    if (section !== '[[bin]]' && section !== '[package]') continue;
    const kv = line.match(/^name\s*=\s*(?:"([^"]+)"|'([^']+)')\s*$/);
    if (!kv) continue;
    const val = kv[1] ?? kv[2];
    if (section === '[[bin]]' && binName === null) binName = val;
    else if (section === '[package]' && pkgName === null) pkgName = val;
  }
  return { binName, pkgName };
}

export const parseCargoTomlPackageName = (tomlText) => parseCargoTomlNames(tomlText).pkgName;
export const parseCargoTomlBinName = (tomlText) => { const n = parseCargoTomlNames(tomlText); return n.binName ?? n.pkgName; };
export const detectCargoWorkspace = (tomlText) =>
  tomlText.split(/\r?\n/).some((l) => /^\[\s*workspace(?:\.[A-Za-z0-9_.-]+)?\s*\]$/.test(stripTomlLineComment(l).trim()));
export const hasWorkspaceInheritedFields = (tomlText) =>
  tomlText.split(/\r?\n/).some((l) => /^[A-Za-z0-9_-]+\s*\.\s*workspace\s*=\s*true\b/.test(stripTomlLineComment(l).trim()));

export function findEnclosingWorkspaceManifest(rustDir, stopAtDir = null) {
  let cursor = path.dirname(path.resolve(rustDir));
  const stopNorm = stopAtDir ? canonicalizeWithTail(stopAtDir) : null;
  while (true) {
    if (stopNorm !== null && !isPathInside(stopNorm, cursor)) return null;
    const cand = path.join(cursor, 'Cargo.toml');
    const st = safeLstat(cand);
    if (st && !st.isSymbolicLink() && st.isFile() && detectCargoWorkspace(fs.readFileSync(cand, 'utf8'))) return cand;
    const parent = path.dirname(cursor);
    if (parent === cursor) return null;
    cursor = parent;
  }
}

function probeRustManifestDir(baseDir) {
  ensureExistingDirSync(baseDir, 'target directory');
  if (ensureAbsentOrRegularFileSync(path.join(baseDir, 'Cargo.toml'), 'Cargo.toml')) return baseDir;
  const subRust = path.join(baseDir, 'rust');
  const subStat = safeLstat(subRust);
  if (!subStat) return null;
  if (subStat.isSymbolicLink() || !subStat.isDirectory()) {
    throw new BuildExitError(`Refusing non-directory or symbolic link rust directory: ${subRust}`);
  }
  return ensureAbsentOrRegularFileSync(path.join(subRust, 'Cargo.toml'), 'Cargo.toml') ? subRust : null;
}

export function resolveRustTarget(
  opts,
  { cwd = process.cwd(), scriptRepoRoot = SCRIPT_REPO_ROOT, execFn = execFileSync, env = process.env } = {},
) {
  if ([opts.skill, opts.manifest, opts.cwd].filter((v) => v != null).length > 1) {
    throw new BuildExitError('--skill, --manifest, and --cwd are mutually exclusive.');
  }
  if (opts.skill != null) {
    const resolvedCwd = path.resolve(cwd);
    let skillBaseRoot = scriptRepoRoot;
    if (!isPathInside(scriptRepoRoot, resolvedCwd)) {
      const cwdTop = getGitTopLevel(resolvedCwd, { execFn, env });
      if (cwdTop && isSameGitRepoFamily(cwdTop, scriptRepoRoot, { execFn, env }) && ensureAbsentOrRegularFileSync(path.join(cwdTop, 'scripts', 'e2b-build.mjs'), 'builder script')) {
        skillBaseRoot = cwdTop;
      }
    }
    const skillArg = opts.skill;
    if (typeof skillArg !== 'string' || !skillArg || skillArg.includes('\0') || path.isAbsolute(skillArg)) {
      throw new BuildExitError(`--skill '${skillArg}' must be a relative subdirectory inside ${skillBaseRoot}`);
    }
    const trimmed = skillArg.replace(/[\\/]+$/, '');
    if (!trimmed || trimmed.split(/[\\/]/).some((seg) => seg === '.' || seg === '..')) {
      throw new BuildExitError(`--skill '${skillArg}' must resolve to a subdirectory inside ${skillBaseRoot}`);
    }
    const skillDir = path.join(skillBaseRoot, trimmed);
    wrapExit(() => { assertInsideRoot(skillBaseRoot, skillDir, { strictChild: true }); assertNotSymlinkOrFileDir(skillDir); });
    ensureExistingDirSync(skillDir, 'skill directory');
    const rustDir = path.join(skillDir, 'rust');
    ensureExistingDirSync(rustDir, 'skill rust directory');
    const manifestPath = path.join(rustDir, 'Cargo.toml');
    ensureExistingRegularFileSync(manifestPath, 'Cargo.toml');
    if (opts.outDir != null) throw new BuildExitError('--out-dir cannot be combined with --skill (skill binaries always install to <skill>/bin/).');
    const tomlText = fs.readFileSync(manifestPath, 'utf8');
    const mainRoot = getMainRepoRoot({ repoRoot: skillBaseRoot, execFn, env });
    return {
      isSkillMode: true, skillDir, rustDir, manifestPath, worktreeRoot: skillBaseRoot, mainRoot,
      repoName: sanitizeMetadataValue(path.basename(mainRoot), 'mochan-skills'),
      targetLabel: path.relative(skillBaseRoot, skillDir).split(path.sep).join('/'),
      outDir: path.join(skillDir, 'bin'), isWorkspace: detectCargoWorkspace(tomlText), detectedBin: parseCargoTomlBinName(tomlText),
    };
  }

  let rustDir;
  if (opts.manifest != null) {
    assertPathString(opts.manifest, '--manifest');
    const absManifest = path.resolve(cwd, opts.manifest);
    if (path.basename(absManifest) !== 'Cargo.toml') throw new BuildExitError(`--manifest must point to a Cargo.toml file: ${absManifest}`);
    rustDir = path.dirname(absManifest);
    ensureExistingDirSync(rustDir, 'manifest directory');
    ensureExistingRegularFileSync(absManifest, 'Cargo.toml');
  } else {
    if (opts.cwd != null) assertPathString(opts.cwd, '--cwd');
    const baseDir = opts.cwd != null ? path.resolve(cwd, opts.cwd) : path.resolve(cwd);
    rustDir = probeRustManifestDir(baseDir);
    if (!rustDir) {
      throw new BuildExitError(`No Cargo.toml found in ${baseDir} (or ${path.join(baseDir, 'rust')}); pass --manifest <Cargo.toml>, --cwd <dir>, or --skill <dir>.`);
    }
  }

  const manifestPath = path.join(rustDir, 'Cargo.toml');
  const detectedTop = getGitTopLevel(rustDir, { execFn, env });
  const topStat = detectedTop ? safeLstat(detectedTop) : null;
  const worktreeRoot = topStat && !topStat.isSymbolicLink() && topStat.isDirectory() ? detectedTop : rustDir;
  wrapExit(() => assertInsideRoot(worktreeRoot, rustDir));
  const tomlText = fs.readFileSync(manifestPath, 'utf8');
  const isWorkspace = detectCargoWorkspace(tomlText);
  if (!isWorkspace) {
    const enclosingWs = findEnclosingWorkspaceManifest(rustDir, detectedTop);
    if (enclosingWs !== null || hasWorkspaceInheritedFields(tomlText)) {
      const memberPkg = parseCargoTomlPackageName(tomlText) ?? '<package>';
      throw new BuildExitError(`Workspace member manifest '${manifestPath}' cannot be built in isolation (parent workspace: '${enclosingWs ?? 'inherited .workspace = true'}'). Run from the workspace root '${enclosingWs ? path.dirname(enclosingWs) : worktreeRoot}' and select the package with '-p ${memberPkg}'.`);
    }
  }
  const mainRoot = detectedTop ? getMainRepoRoot({ repoRoot: worktreeRoot, execFn, env }) : rustDir;
  let outDir = null;
  if (opts.outDir != null) {
    assertPathString(opts.outDir, '--out-dir');
    const absOut = path.resolve(cwd, opts.outDir);
    wrapExit(() => { assertInsideRoot(worktreeRoot, absOut, { strictChild: true }); assertNotSymlinkOrFileDir(absOut); });
    if (path.relative(canonicalizeWithTail(worktreeRoot), canonicalizeWithTail(absOut)).split(path.sep)[0] === '.git') throw new BuildExitError(`Refusing --out-dir inside .git: ${absOut}`);
    verifyDirChainNotSymlink(worktreeRoot, absOut);
    outDir = absOut;
  }
  const rel = path.relative(canonicalizeWithTail(worktreeRoot), canonicalizeWithTail(rustDir)).split(path.sep).join('/');
  return {
    isSkillMode: false, skillDir: null, rustDir, manifestPath, worktreeRoot, mainRoot,
    repoName: sanitizeMetadataValue(path.basename(mainRoot), 'rust-project'),
    targetLabel: rel || '.', outDir, isWorkspace, detectedBin: parseCargoTomlBinName(tomlText),
  };
}

export function resolveLocalCacheLayout(
  mainRoot,
  { sharedTargetOverride = null, lockFileOverride = null, homedir = os.homedir(), env = process.env, spawnFn = spawnSync } = {},
) {
  const absMain = path.resolve(mainRoot);
  ensureExistingDirSync(absMain, 'main repository root');
  const realMain = fs.realpathSync(absMain);
  const isGitMain = fs.existsSync(path.join(absMain, '.git'));
  const xdgBase = resolveXdgCacheBase(env?.XDG_CACHE_HOME, homedir);
  const hash12 = crypto.createHash('sha256').update(realMain).digest('hex').slice(0, 12);
  const xdgRepoDir = path.join(xdgBase, 'e2b-rust', `${sanitizeMetadataValue(path.basename(absMain), 'repo')}-${hash12}`);
  const realXdgRepoDir = canonicalizeWithTail(xdgRepoDir);
  if (isGitMain && isPathInside(realMain, realXdgRepoDir) && !isGitIgnoredAndUntracked(absMain, realXdgRepoDir, { spawnFn, env })) {
    throw new BuildExitError('XDG_CACHE_HOME resolves inside unignored repository path; refusing to pollute working tree.');
  }

  const verifyRepoCacheCandidate = (dirCandidate, fileCandidates = []) => {
    try {
      assertInsideRoot(absMain, dirCandidate, { strictChild: true });
      if (path.relative(realMain, canonicalizeWithTail(dirCandidate)).split(path.sep)[0] === '.git') return false;
      verifyDirChainNotSymlink(absMain, dirCandidate);
    } catch { return false; }
    for (const f of fileCandidates) ensureAbsentOrRegularFileSync(f, 'cache/lock file');
    if (!isGitMain) return true;
    return isGitIgnoredAndUntracked(absMain, dirCandidate, { spawnFn, env }) && fileCandidates.every((f) => isGitIgnoredAndUntracked(absMain, f, { spawnFn, env }));
  };
  const verifyOverrideRoot = (absPath, dirToVerify, label) => {
    const canon = canonicalizeWithTail(absPath);
    if (isPathInside(realMain, canon)) {
      if (canon === realMain) throw new BuildExitError(`Refusing ${label} equal to repo root: ${absPath}`);
      wrapExit(() => assertInsideRoot(absMain, absPath, { strictChild: true }));
      if (path.relative(realMain, canon).split(path.sep)[0] === '.git') throw new BuildExitError(`Refusing ${label} inside .git: ${absPath}`);
      verifyDirChainNotSymlink(absMain, dirToVerify);
      return;
    }
    for (const root of [xdgBase, os.tmpdir()]) { if (isPathInside(root, canon, { strict: true })) { verifyDirChainNotSymlink(root, dirToVerify); return; } }
    throw new BuildExitError(`Refusing ${label} outside repository, XDG cache, or tmpdir: ${absPath}`);
  };
  const dotBuildDir = path.join(absMain, '.build');
  const dotBuildStat = safeLstat(dotBuildDir);
  const mkPath = path.join(absMain, 'Makefile');
  const mkStat = safeLstat(mkPath);
  const usesAlyseLock =
    (Boolean(dotBuildStat && !dotBuildStat.isSymbolicLink() && dotBuildStat.isDirectory()) &&
      ensureAbsentOrRegularFileSync(path.join(dotBuildDir, 'alyse-make.lock'), 'alyse-make.lock') !== null) ||
    Boolean(mkStat && !mkStat.isSymbolicLink() && mkStat.isFile() && mkStat.size <= 262144 && fs.readFileSync(mkPath, 'utf8').includes('alyse-make.lock'));
  const hasDotBuildIgnoreRule = () => {
    if (!isGitMain) return false;
    const res = spawnFn('git', ['-C', absMain, 'check-ignore', '-v', '--no-index', '--', '.build/cargo-target'], gitOpts(env));
    if (res.error || res.status !== 0) return false;
    const meta = ((res.stdout || '').split(/\r?\n/)[0] || '').split('\t')[0] || '';
    const m = meta.match(/:(\d+):(.*)$/);
    return (m ? m[2] : meta).includes('.build');
  };
  const dotBuildCargoTarget = path.join(dotBuildDir, 'cargo-target');
  const dotBuildLock = path.join(dotBuildDir, usesAlyseLock ? 'alyse-make.lock' : 'e2b-cargo.lock');
  const stdTargetDir = path.join(absMain, 'target');
  const stdTargetLock = path.join(stdTargetDir, '.e2b-cargo.lock');
  const dotCargoTarget = path.join(absMain, '.cargo-target');
  const dotCargoLock = path.join(dotCargoTarget, 'cargo.lock');
  let sharedTarget; let defaultLock; let layoutKind;
  if (sharedTargetOverride != null) {
    assertPathString(sharedTargetOverride, '--shared-target');
    const absTarget = path.resolve(sharedTargetOverride);
    verifyOverrideRoot(absTarget, absTarget, '--shared-target');
    const normTarget = canonicalizeWithTail(absTarget);
    defaultLock = normTarget === canonicalizeWithTail(dotBuildCargoTarget) ? dotBuildLock : normTarget === canonicalizeWithTail(stdTargetDir) ? stdTargetLock : path.join(absTarget, 'cargo.lock');
    if (isGitMain && isPathInside(realMain, normTarget) && !verifyRepoCacheCandidate(absTarget, [defaultLock])) {
      throw new BuildExitError(`Refusing unignored or tracked --shared-target (or default lock) inside git repository: ${absTarget}`);
    }
    sharedTarget = absTarget; layoutKind = 'override';
  } else if ((usesAlyseLock || fs.existsSync(dotBuildDir) || hasDotBuildIgnoreRule()) && verifyRepoCacheCandidate(dotBuildCargoTarget, [dotBuildLock])) {
    sharedTarget = dotBuildCargoTarget; defaultLock = dotBuildLock; layoutKind = 'dot-build';
  } else if (verifyRepoCacheCandidate(dotCargoTarget, [dotCargoLock])) {
    sharedTarget = dotCargoTarget; defaultLock = dotCargoLock; layoutKind = 'dot-cargo-target';
  } else if (isGitMain && verifyRepoCacheCandidate(stdTargetDir, [stdTargetLock])) {
    sharedTarget = stdTargetDir; defaultLock = stdTargetLock; layoutKind = 'gitignored-target';
  } else {
    sharedTarget = path.join(xdgRepoDir, 'cargo-target');
    wrapExit(() => { assertNotSymlinkOrFileDir(xdgRepoDir); assertNotSymlinkOrFileDir(sharedTarget); });
    defaultLock = path.join(sharedTarget, 'cargo.lock'); layoutKind = 'xdg-cache';
  }

  let lockFile = defaultLock;
  if (lockFileOverride != null) {
    assertPathString(lockFileOverride, '--lock-file');
    const absLock = path.resolve(lockFileOverride);
    verifyOverrideRoot(absLock, path.dirname(absLock), '--lock-file');
    if (usesAlyseLock && canonicalizeWithTail(sharedTarget) === canonicalizeWithTail(dotBuildCargoTarget) && canonicalizeWithTail(absLock) !== canonicalizeWithTail(dotBuildLock)) {
      throw new BuildExitError(`Refusing --lock-file '${absLock}' that bypasses Makefile shared lock '${dotBuildLock}' for '${dotBuildCargoTarget}'.`);
    }
    lockFile = absLock;
  }
  ensureAbsentOrRegularFileSync(lockFile, 'cargo lock file');
  if (isGitMain && isPathInside(realMain, canonicalizeWithTail(lockFile)) && !isGitIgnoredAndUntracked(absMain, lockFile, { spawnFn, env })) {
    throw new BuildExitError(`Refusing unignored or tracked cargo lock file inside git repository: ${lockFile}`);
  }

  const p1 = path.join(absMain, '.e2b-cache', 'warm-sandboxes.json');
  const p2 = path.join(dotBuildDir, 'e2b-cache', 'warm-sandboxes.json');
  const p3 = path.join(xdgRepoDir, 'warm-sandboxes.json');
  let warmStatePath;
  if (verifyRepoCacheCandidate(path.dirname(p1), [p1, `${p1}.lock`])) warmStatePath = p1;
  else if (isGitMain && (layoutKind === 'dot-build' || hasDotBuildIgnoreRule()) && verifyRepoCacheCandidate(path.dirname(p2), [p2, `${p2}.lock`])) warmStatePath = p2;
  else {
    wrapExit(() => assertNotSymlinkOrFileDir(xdgRepoDir));
    ensureAbsentOrRegularFileSync(p3, 'warm state file');
    ensureAbsentOrRegularFileSync(`${p3}.lock`, 'warm state lock file');
    warmStatePath = p3;
  }
  return { mainRoot: absMain, sharedTarget, lockFile, warmStatePath, xdgRepoDir, layoutKind };
}

function isExcludedArchiveFile(relPosixPath, fileName) {
  if (EXCLUDED_EXACT_FILES.has(fileName)) return true;
  const lower = fileName.toLowerCase();
  if (lower === 'workflow.yaml' || lower === 'credentials.toml' || lower === '.cargo-credentials') return true;
  if (/(?:^|\/)\.cargo\/credentials(?:\.toml)?$/i.test(relPosixPath)) return true;
  if (/^(?:(?:mcp_)?config|passphrase)\.local\./i.test(fileName) || /\.local\.(?:ya?ml|json|toml|env)$/i.test(fileName)) return true;
  if (fileName === '.env' || (fileName.startsWith('.env.') && !/^\.env\.(?:example|sample|template)$/i.test(fileName))) return true;
  return /\.(?:tsbuildinfo|py[cod]|log|jsonl|pem|key|p12|pfx|jks|keystore|token|secret|credentials|db|db-wal|db-shm|sqlite\d*)$/i.test(fileName) ||
    /\.sqlite-/i.test(fileName) || /^id_(?:rsa|ed25519|ecdsa|dsa)(?:\.|$)/i.test(fileName);
}

export function collectRustArchiveFiles(rustDir) {
  ensureExistingDirSync(rustDir, 'rust source directory');
  const relFiles = []; let bytes = 0; let rsLines = 0;
  const walk = (dir, relPrefix) => {
    for (const ent of fs.readdirSync(dir)) {
      const full = path.join(dir, ent);
      const st = fs.lstatSync(full);
      if (st.isSymbolicLink()) continue;
      const relPosix = relPrefix ? `${relPrefix}/${ent}` : ent;
      if (st.isDirectory()) { if (!EXCLUDED_ARCHIVE_DIRS.has(ent)) walk(full, relPosix); }
      else if (st.isFile() && !isExcludedArchiveFile(relPosix, ent)) {
        relFiles.push(relPosix); bytes += st.size;
        if (ent.endsWith('.rs')) { const text = fs.readFileSync(full, 'utf8'); rsLines += text ? text.split('\n').length : 0; }
      }
    }
  };
  walk(rustDir, '');
  relFiles.sort();
  if (relFiles.length === 0) throw new BuildExitError(`No archivable source files found under ${rustDir}`);
  return { relFiles, bytes, rsLines };
}
export function validatePackageNames(packages) {
  if (!Array.isArray(packages)) throw new BuildExitError('packages must be an array.');
  for (const pkg of packages) if (typeof pkg !== 'string' || !PKG_NAME_RE.test(pkg)) throw new BuildExitError(`Invalid package name '${pkg}' (must match ${PKG_NAME_RE}).`);
  return packages;
}
export function validateTestFilter(filter, mode) {
  if (filter == null) return null;
  if (mode !== 'test' && mode !== 'all') throw new BuildExitError(`--filter is only supported with --mode test or --mode all (got '${mode}').`);
  if (typeof filter !== 'string' || !filter || Buffer.byteLength(filter, 'utf8') > 256 || /[\x00-\x1f\x7f]/.test(filter) || filter.startsWith('-')) throw new BuildExitError(`Invalid --filter value: ${JSON.stringify(filter)}`);
  return filter;
}
export function computeWarmSandboxKey({ isSkillMode, repoName, targetLabel, tierKey, packages = [] }) {
  if (isSkillMode && packages.length === 0) return `${targetLabel}:${tierKey}`;
  const raw = `${repoName}:${targetLabel}:${tierKey}${packages.length > 0 ? `:${[...packages].sort().join(',')}` : ''}`;
  if (raw.length <= 200) return raw;
  return `${repoName.slice(0, 48)}:${targetLabel.slice(0, 48)}:${tierKey}:h_${crypto.createHash('sha256').update(raw).digest('hex').slice(0, 24)}`;
}
export function buildCargoCommandSteps({ mode, manifestPath = null, isWorkspace = false, packages = [], filter = null, releaseTest = false, releaseBin = null, quiet = true, includeReleaseInAll = true }) {
  if (!VALID_MODES.has(mode)) throw new BuildExitError(`Invalid --mode '${mode}' (expected: ${[...VALID_MODES].join(', ')})`);
  validatePackageNames(packages);
  validateTestFilter(filter, mode);
  if (releaseTest && mode !== 'test') throw new BuildExitError(`--release-test is only supported with --mode test (got '${mode}').`);
  if (releaseBin != null && (typeof releaseBin !== 'string' || releaseBin === '.' || releaseBin === '..' || !BIN_NAME_RE.test(releaseBin))) throw new BuildExitError(`Invalid binary name '${releaseBin}'`);
  const qArgs = quiet ? ['-q'] : [];
  const manifestArgs = manifestPath ? ['--manifest-path', manifestPath] : [];
  const scopeArgs = packages.length > 0 ? packages.flatMap((p) => ['-p', p]) : isWorkspace ? ['--workspace'] : [];
  const fmtScopeArgs = packages.length > 0 ? packages.flatMap((p) => ['-p', p]) : ['--all'];
  const fmtStep = ['cargo', 'fmt', ...fmtScopeArgs, ...manifestArgs, '--', '--check'];
  const checkStep = ['cargo', 'check', ...qArgs, ...manifestArgs, ...scopeArgs];
  const clippyStep = ['cargo', 'clippy', ...qArgs, ...manifestArgs, ...scopeArgs, '--all-targets', '--', '-D', 'warnings'];
  const testStep = (isRel) => ['cargo', 'test', ...qArgs, ...(isRel ? ['--release'] : []), ...manifestArgs, ...scopeArgs, ...(filter ? [filter] : [])];
  const releaseStep = ['cargo', 'build', ...qArgs, '--release', ...manifestArgs, ...scopeArgs, ...(releaseBin ? ['--bin', releaseBin] : [])];
  return { fmt: [fmtStep], check: [checkStep], clippy: [clippyStep], 'check-all': [fmtStep, clippyStep], test: [testStep(releaseTest)], release: [releaseStep], all: includeReleaseInAll ? [fmtStep, clippyStep, testStep(false), releaseStep] : [fmtStep, clippyStep, testStep(false)] }[mode];
}

export function buildRemoteCargoShellCommand({ mode, isWorkspace = false, packages = [], filter = null, releaseTest = false, releaseBin = null, includeLinuxRelease = false }) {
  const steps = buildCargoCommandSteps({ mode, manifestPath: null, isWorkspace, packages, filter, releaseTest, releaseBin, quiet: false, includeReleaseInAll: includeLinuxRelease });
  const header = 'export RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo CARGO_TARGET_DIR=/workspace/src/target PATH=/usr/local/cargo/bin:$PATH CARGO_TERM_COLOR=always; cd /workspace/src';
  return `${header} && ${steps.map((s) => s.map((a) => (SAFE_REMOTE_ARG_RE.test(a) ? a : shQuote(a))).join(' ')).join(' && ')}`;
}

export function resolveCleanupRepoFilter(
  opts,
  { cwd = process.cwd(), scriptRepoRoot = SCRIPT_REPO_ROOT, execFn = execFileSync, env = process.env, allowMissingContext = false } = {},
) {
  if (opts.allRepos && opts.repo != null) throw new BuildExitError('--all-repos and --repo are mutually exclusive.');
  if (opts.allRepos) return { allRepos: true, repoName: null, mainRoot: null };
  if (opts.repo != null && (typeof opts.repo !== 'string' || opts.repo === '.' || opts.repo === '..' || !REPO_NAME_RE.test(opts.repo))) {
    throw new BuildExitError(`Invalid --repo name: '${opts.repo}'`);
  }
  const resolvedCwd = path.resolve(cwd);
  let cwdMainRoot = null;
  let cwdRepoName = null;
  if (isPathInside(scriptRepoRoot, resolvedCwd)) {
    cwdMainRoot = getMainRepoRoot({ repoRoot: scriptRepoRoot, execFn, env });
    cwdRepoName = sanitizeMetadataValue(path.basename(cwdMainRoot), 'mochan-skills');
  } else {
    const gitTop = getGitTopLevel(resolvedCwd, { execFn, env });
    const topSt = gitTop ? safeLstat(gitTop) : null;
    if (gitTop && topSt && !topSt.isSymbolicLink() && topSt.isDirectory()) {
      cwdMainRoot = getMainRepoRoot({ repoRoot: gitTop, execFn, env });
      cwdRepoName = sanitizeMetadataValue(path.basename(cwdMainRoot), 'rust-project');
    } else if (opts.repo != null) {
      try {
        const nonGitDir = probeRustManifestDir(resolvedCwd);
        if (nonGitDir) {
          cwdMainRoot = nonGitDir;
          cwdRepoName = sanitizeMetadataValue(path.basename(nonGitDir), 'rust-project');
        }
      } catch {
        cwdMainRoot = null;
        cwdRepoName = null;
      }
    } else {
      const cwdSt = safeLstat(resolvedCwd);
      const nonGitDir = cwdSt && !cwdSt.isSymbolicLink() && cwdSt.isDirectory() ? probeRustManifestDir(resolvedCwd) : null;
      if (nonGitDir) {
        cwdMainRoot = nonGitDir;
        cwdRepoName = sanitizeMetadataValue(path.basename(nonGitDir), 'rust-project');
      }
    }
  }
  if (opts.repo != null) {
    return { allRepos: false, repoName: opts.repo, mainRoot: cwdRepoName === opts.repo ? cwdMainRoot : null };
  }
  if (cwdMainRoot === null) {
    if (allowMissingContext) return { allRepos: false, repoName: null, mainRoot: null };
    throw new BuildExitError('Cannot infer repository outside a git repository or Rust project; pass --repo <name> or --all-repos.');
  }
  return { allRepos: false, repoName: cwdRepoName, mainRoot: cwdMainRoot };
}
