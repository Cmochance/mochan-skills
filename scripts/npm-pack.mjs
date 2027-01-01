#!/usr/bin/env node
/**
 * Packaging, manifest-integrity, version-sync, and platform-staging helper
 * for @cmochance/mochan-skills. Zero external dependencies.
 *
 * Reference: affaan-m/ECC@4adeee6 (scripts/ci/validate-install-manifests.js, MIT)
 */

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { loadManifest, loadPackageMeta, validateManifestData } from '../cli/lib/manifest.mjs';
import { spawnNpm } from '../cli/lib/fs-safe.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

const SEMVER_RE = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/;
const FORBIDDEN_LIFECYCLE_SCRIPTS = [
  'preinstall',
  'install',
  'postinstall',
  'preuninstall',
  'uninstall',
  'postuninstall',
];
const FORBIDDEN_TARBALL_PATTERNS = [
  /^archived\//i,
  /^assets\//i,
  /^orca-plugins\//i,
  /^\.github\//,
  /^\.git\//,
  /^npm\//,
  /^scripts\//,
  /^tests\//,
  /^AGENTS\.md$/,
  /^CONTRIBUTING\.md$/,
  /^SECURITY\.md$/,
  /^Makefile$/,
  /(?:^|\/)rust\//,
  /(?:^|\/)bin\//,
  /(?:^|\/)tests\//,
  /(?:^|\/)config\.local\./i,
  /(?:^|\/)passphrase\.local\./i,
  /(?:^|\/)mcp_config\.local\./i,
  /(?:^|\/)\.env(?:\.(?!example$).+)?$/i,
  /\.(?:pem|key|p12|sqlite\d*|db|log)$/i,
  /\.jsonl$/i,
  /(?:^|\/)__pycache__\//,
  /\.py[cod]$/i,
  /(?:^|\/)\.DS_Store$/,
];

export function isForbiddenTarballPath(relPath) {
  const norm = String(relPath).replace(/\\/g, '/');
  return FORBIDDEN_TARBALL_PATTERNS.some((re) => re.test(norm));
}

function readFrontmatterName(skillMdPath) {
  const raw = fs.readFileSync(skillMdPath, 'utf8').replace(/^\uFEFF/, '');
  const fm = raw.match(/^---\r?\n([\s\S]*?)\r?\n---(?:\r?\n|$)/);
  if (!fm) return null;
  for (const line of fm[1].split(/\r?\n/)) {
    const m = line.match(/^name:\s*(.+?)\s*$/);
    if (!m) continue;
    const val = m[1].replace(/^["']|["']$/g, '').trim();
    return val || null;
  }
  return null;
}

function getTrackedTopModules(rootDir) {
  const res = spawnSync('git', ['--no-pager', 'ls-files'], {
    cwd: rootDir,
    encoding: 'utf8',
  });
  if (res.status !== 0 || !res.stdout) return null;
  const mods = new Set();
  for (const line of res.stdout.split(/\r?\n/)) {
    if (!line || line.startsWith('archived/')) continue;
    const parts = line.split('/');
    if (parts.length === 2 && (parts[1] === 'SKILL.md' || parts[1] === 'plugin.json')) {
      mods.add(parts[0]);
    }
  }
  return mods;
}

function isSameOrAncestor(ancestor, descendant) {
  const isWin = process.platform === 'win32';
  const a = isWin ? path.resolve(ancestor).toLowerCase() : path.resolve(ancestor);
  const d = isWin ? path.resolve(descendant).toLowerCase() : path.resolve(descendant);
  const prefix = a.endsWith(path.sep) ? a : a + path.sep;
  return a === d || d.startsWith(prefix);
}

export function validateRepo(rootDir = REPO_ROOT) {
  const errors = [];
  const pkgPath = path.join(rootDir, 'package.json');
  const manifestPath = path.join(rootDir, 'manifests', 'modules.json');

  if (!fs.existsSync(pkgPath)) return ['missing root package.json'];
  if (!fs.existsSync(manifestPath)) return ['missing manifests/modules.json'];

  const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
  const manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));

  errors.push(...validateManifestData(manifest));

  if (pkg.name !== manifest.packageName) {
    errors.push(`package.json name '${pkg.name}' != manifest.packageName '${manifest.packageName}'`);
  }
  if (!SEMVER_RE.test(String(pkg.version || ''))) {
    errors.push(`invalid package.json version: ${String(pkg.version)}`);
  }

  // Zero install lifecycle scripts (supply-chain & --ignore-scripts safety)
  const scripts = pkg.scripts || {};
  for (const hook of FORBIDDEN_LIFECYCLE_SCRIPTS) {
    if (Object.hasOwn(scripts, hook)) {
      errors.push(`package.json must not define lifecycle script '${hook}'`);
    }
  }

  if (!Array.isArray(pkg.files) || pkg.files.length === 0) {
    errors.push('package.json must define an explicit files whitelist');
  } else {
    for (const reqRoot of [
      'LICENSE',
      'NOTICE',
      'README.md',
      'README.zh-CN.md',
      'manifests/modules.json',
      '!**/config.local.*',
      '!**/passphrase.local.*',
      '!**/mcp_config.local.*',
    ]) {
      if (!pkg.files.includes(reqRoot)) {
        errors.push(`package.json files missing required entry '${reqRoot}'`);
      }
    }
  }

  // Verify bin entries exist & are executable on POSIX
  const bins = pkg.bin || {};
  if (!Object.hasOwn(bins, 'mochan-skills')) {
    errors.push(`package.json bin missing 'mochan-skills'`);
  }
  for (const [binName, meta] of Object.entries(manifest.binaries || {})) {
    if (meta.globalBin && !Object.hasOwn(bins, binName)) {
      errors.push(`package.json bin missing globalBin '${binName}'`);
    }
    if (!meta.globalBin && Object.hasOwn(bins, binName)) {
      errors.push(`package.json bin should not expose hook binary '${binName}'`);
    }
    const cargoPath = path.join(rootDir, meta.manifestPath);
    if (!fs.existsSync(cargoPath)) {
      errors.push(`binary '${binName}' manifestPath not found: ${meta.manifestPath}`);
    }
  }
  for (const [binName, relTarget] of Object.entries(bins)) {
    const full = path.join(rootDir, relTarget);
    if (!fs.existsSync(full)) {
      errors.push(`package.json bin '${binName}' target not found: ${relTarget}`);
    } else if (process.platform !== 'win32') {
      const mode = fs.statSync(full).mode;
      if ((mode & 0o111) === 0) {
        errors.push(`package.json bin '${binName}' is not executable: ${relTarget}`);
      }
    }
  }

  // Verify optionalDependencies & npm/<platform>/package.json version/ABI alignment
  const optDeps = pkg.optionalDependencies || {};
  for (const [platKey, platMeta] of Object.entries(manifest.platforms || {})) {
    const depVer = Object.hasOwn(optDeps, platMeta.packageName) ? optDeps[platMeta.packageName] : undefined;
    if (depVer !== pkg.version) {
      errors.push(
        `optionalDependencies['${platMeta.packageName}'] is '${String(depVer)}', expected '${pkg.version}'`,
      );
    }
    const tplPath = path.join(rootDir, 'npm', platKey, 'package.json');
    if (!fs.existsSync(tplPath)) {
      errors.push(`missing platform package template: npm/${platKey}/package.json`);
      continue;
    }
    const tpl = JSON.parse(fs.readFileSync(tplPath, 'utf8'));
    if (tpl.name !== platMeta.packageName) {
      errors.push(`npm/${platKey}/package.json name '${tpl.name}' != '${platMeta.packageName}'`);
    }
    if (tpl.version !== pkg.version) {
      errors.push(`npm/${platKey}/package.json version '${tpl.version}' != '${pkg.version}'`);
    }
    if (!Array.isArray(tpl.os) || tpl.os.length !== 1 || tpl.os[0] !== platMeta.os) {
      errors.push(`npm/${platKey}/package.json os must be ['${platMeta.os}']`);
    }
    if (!Array.isArray(tpl.cpu) || tpl.cpu.length !== 1 || tpl.cpu[0] !== platMeta.cpu) {
      errors.push(`npm/${platKey}/package.json cpu must be ['${platMeta.cpu}']`);
    }
    if (platMeta.libc) {
      if (!Array.isArray(tpl.libc) || tpl.libc.length !== 1 || tpl.libc[0] !== platMeta.libc) {
        errors.push(`npm/${platKey}/package.json libc must be ['${platMeta.libc}']`);
      }
    }
    for (const hook of FORBIDDEN_LIFECYCLE_SCRIPTS) {
      if (tpl.scripts && Object.hasOwn(tpl.scripts, hook)) {
        errors.push(`npm/${platKey}/package.json must not define '${hook}'`);
      }
    }
  }
  const expectedOptNames = new Set(Object.values(manifest.platforms || {}).map((p) => p.packageName));
  for (const depName of Object.keys(optDeps)) {
    if (!expectedOptNames.has(depName)) {
      errors.push(`unexpected optionalDependency '${depName}' not in manifests/modules.json`);
    }
  }

  // Verify every module include/agent/scriptBin exists on disk & SKILL.md name parity
  const manifestIds = new Set();
  for (const mod of manifest.modules || []) {
    manifestIds.add(mod.id);
    const modDir = path.join(rootDir, mod.sourceDir);
    if (!fs.existsSync(modDir)) {
      errors.push(`module '${mod.id}' sourceDir missing: ${mod.sourceDir}`);
      continue;
    }
    for (const inc of mod.include || []) {
      if (!fs.existsSync(path.join(modDir, inc))) {
        errors.push(`module '${mod.id}' include path missing: ${mod.sourceDir}/${inc}`);
      }
    }
    for (const ag of mod.agents || []) {
      if (!fs.existsSync(path.join(modDir, ag))) {
        errors.push(`module '${mod.id}' agent path missing: ${mod.sourceDir}/${ag}`);
      }
    }
    for (const sb of mod.scriptBins || []) {
      if (!fs.existsSync(path.join(modDir, sb.entry))) {
        errors.push(`module '${mod.id}' scriptBin missing: ${mod.sourceDir}/${sb.entry}`);
      }
    }
    if (mod.kind !== 'plugin') {
      const skillMd = path.join(modDir, 'SKILL.md');
      if (!fs.existsSync(skillMd)) {
        errors.push(`skill module '${mod.id}' missing SKILL.md`);
      } else {
        const fmName = readFrontmatterName(skillMd);
        if (fmName && fmName !== mod.skillName) {
          errors.push(
            `module '${mod.id}' skillName '${mod.skillName}' != SKILL.md frontmatter name '${fmName}'`,
          );
        }
      }
    } else if (!fs.existsSync(path.join(modDir, 'plugin.json'))) {
      errors.push(`plugin module '${mod.id}' missing plugin.json`);
    }
  }

  // Verify every tracked active module is declared in manifests/modules.json
  const tracked = getTrackedTopModules(rootDir);
  if (tracked) {
    for (const dir of tracked) {
      if (!manifestIds.has(dir)) {
        errors.push(`tracked module '${dir}' is missing from manifests/modules.json`);
      }
    }
    for (const id of manifestIds) {
      if (!tracked.has(id)) {
        errors.push(`manifest module '${id}' is not tracked as an active module in git`);
      }
    }
  }

  // Verify 'all' profile equals exact active module set
  const allProfile = new Set(manifest.profiles?.all || []);
  for (const id of manifestIds) {
    if (!allProfile.has(id)) {
      errors.push(`profile 'all' is missing module '${id}'`);
    }
  }

  return errors;
}

function verifyPack(rootDir = REPO_ROOT) {
  const valErrors = validateRepo(rootDir);
  if (valErrors.length > 0) {
    return { ok: false, errors: valErrors };
  }

  const res = spawnNpm(['pack', '--dry-run', '--json', '--ignore-scripts'], {
    cwd: rootDir,
    encoding: 'utf8',
    maxBuffer: 16 * 1024 * 1024,
  });
  if (res.error || res.status !== 0) {
    const detail = res.error
      ? res.error.message
      : (res.stderr || res.stdout || `exit ${String(res.status)}`).trim();
    return {
      ok: false,
      errors: [`npm pack --dry-run failed: ${detail}`],
    };
  }

  let parsed;
  try {
    const out = res.stdout.trim();
    const start = out.indexOf('[');
    parsed = JSON.parse(start >= 0 ? out.slice(start) : out);
  } catch (err) {
    return { ok: false, errors: [`failed to parse npm pack --json output: ${err.message}`] };
  }

  const info = Array.isArray(parsed) ? parsed[0] : parsed;
  const files = (info.files || []).map((f) => String(f.path).replace(/\\/g, '/'));
  const fileSet = new Set(files);
  const errors = [];

  for (const f of files) {
    for (const re of FORBIDDEN_TARBALL_PATTERNS) {
      if (re.test(f)) {
        errors.push(`forbidden file leaked into npm tarball: ${f} (matched ${re})`);
        break;
      }
    }
  }

  const manifest = loadManifest(rootDir);
  const pkg = loadPackageMeta(rootDir);

  const requiredExact = [
    'package.json',
    'LICENSE',
    'NOTICE',
    'README.md',
    'README.zh-CN.md',
    'manifests/modules.json',
    'Rust-Skill/NOTICE',
    ...Object.values(pkg.bin || {}).map((p) => p.replace(/^\.\//, '')),
  ];
  for (const req of requiredExact) {
    if (!fileSet.has(req)) {
      errors.push(`required file missing from npm tarball: ${req}`);
    }
  }

  for (const mod of manifest.modules) {
    for (const inc of mod.include) {
      const rel = `${mod.sourceDir}/${inc}`;
      const full = path.join(rootDir, rel);
      const isDir = fs.statSync(full).isDirectory();
      if (isDir) {
        const prefix = `${rel}/`;
        if (!files.some((f) => f.startsWith(prefix))) {
          errors.push(`module '${mod.id}' directory missing from npm tarball: ${rel}/`);
        }
      } else if (!fileSet.has(rel)) {
        errors.push(`module '${mod.id}' file missing from npm tarball: ${rel}`);
      }
    }
  }

  return {
    ok: errors.length === 0,
    errors,
    entryCount: files.length,
    sizeBytes: info.size,
    unpackedSizeBytes: info.unpackedSize,
    filename: info.filename,
  };
}

export function syncVersion(rawVersion, rootDir = REPO_ROOT) {
  const version = rawVersion.replace(/^v/, '');
  if (!SEMVER_RE.test(version)) {
    throw new Error(`Invalid semver version: '${rawVersion}'`);
  }
  const manifest = loadManifest(rootDir);
  const rootPkgPath = path.join(rootDir, 'package.json');
  const rootPkg = JSON.parse(fs.readFileSync(rootPkgPath, 'utf8'));
  rootPkg.version = version;
  rootPkg.optionalDependencies = rootPkg.optionalDependencies || {};
  for (const platMeta of Object.values(manifest.platforms)) {
    rootPkg.optionalDependencies[platMeta.packageName] = version;
  }
  fs.writeFileSync(rootPkgPath, `${JSON.stringify(rootPkg, null, 2)}\n`, 'utf8');

  for (const platKey of Object.keys(manifest.platforms)) {
    const tplPath = path.join(rootDir, 'npm', platKey, 'package.json');
    const tpl = JSON.parse(fs.readFileSync(tplPath, 'utf8'));
    tpl.version = version;
    fs.writeFileSync(tplPath, `${JSON.stringify(tpl, null, 2)}\n`, 'utf8');
  }
  return version;
}

export function stagePlatformPackage({
  platformKey,
  fromDir,
  outDir,
  version = null,
  rootDir = REPO_ROOT,
}) {
  const manifest = loadManifest(rootDir);
  if (!Object.hasOwn(manifest.platforms, platformKey)) {
    throw new Error(
      `Unknown platform '${platformKey}'. Valid: ${Object.keys(manifest.platforms).join(', ')}`,
    );
  }
  const platMeta = manifest.platforms[platformKey];

  const tplPath = path.join(rootDir, 'npm', platformKey, 'package.json');
  const tpl = JSON.parse(fs.readFileSync(tplPath, 'utf8'));
  if (version) {
    const clean = version.replace(/^v/, '');
    if (!SEMVER_RE.test(clean)) throw new Error(`Invalid semver version: '${version}'`);
    tpl.version = clean;
  }

  const resolvedFrom = path.resolve(fromDir);
  const resolvedOut = path.resolve(outDir);
  const resolvedRoot = path.resolve(rootDir);
  const fsRoot = path.parse(resolvedOut).root;

  if (
    resolvedOut === fsRoot ||
    isSameOrAncestor(resolvedOut, os.homedir()) ||
    isSameOrAncestor(resolvedOut, resolvedRoot) ||
    isSameOrAncestor(resolvedOut, resolvedFrom)
  ) {
    throw new Error(`Refusing destructive --out directory '${resolvedOut}'. Choose an isolated subdirectory.`);
  }

  const expectedBins = Object.entries(manifest.binaries)
    .filter(([, meta]) => meta.platforms.includes(platformKey))
    .map(([name]) => `${name}${platMeta.exeExt}`);

  const missing = [];
  for (const fileName of expectedBins) {
    const src = path.join(resolvedFrom, fileName);
    let st;
    try {
      st = fs.lstatSync(src);
    } catch {
      missing.push(fileName);
      continue;
    }
    if (st.isSymbolicLink()) {
      throw new Error(`Refusing symlinked binary in --from directory: ${src}`);
    }
    if (!st.isFile() || st.size === 0) {
      missing.push(fileName);
    }
  }
  if (missing.length > 0) {
    throw new Error(
      `Missing or empty binary file(s) for '${platformKey}' in ${resolvedFrom}: ${missing.join(', ')}`,
    );
  }

  fs.rmSync(resolvedOut, { recursive: true, force: true });
  const outBinDir = path.join(resolvedOut, 'bin');
  fs.mkdirSync(outBinDir, { recursive: true });

  for (const fileName of expectedBins) {
    const dst = path.join(outBinDir, fileName);
    fs.copyFileSync(path.join(resolvedFrom, fileName), dst);
    if (platMeta.os !== 'win32' && process.platform !== 'win32') {
      fs.chmodSync(dst, 0o755);
    }
  }

  fs.writeFileSync(path.join(resolvedOut, 'package.json'), `${JSON.stringify(tpl, null, 2)}\n`, 'utf8');
  fs.copyFileSync(path.join(rootDir, 'LICENSE'), path.join(resolvedOut, 'LICENSE'));
  fs.copyFileSync(path.join(rootDir, 'NOTICE'), path.join(resolvedOut, 'NOTICE'));
  const readme = [
    `# ${tpl.name}`,
    '',
    `Prebuilt **${platformKey}** (\`${platMeta.rustTarget}\`) native binaries for [\`${manifest.packageName}\`](https://github.com/Cmochance/mochan-skills).`,
    '',
    'Do not install this package directly; install the main package instead:',
    '',
    '```bash',
    `npm install -g ${manifest.packageName}`,
    '# or',
    `npx ${manifest.packageName} install --profile core`,
    '```',
    '',
    '## Included Binaries',
    '',
    ...expectedBins.map((b) => `- \`bin/${b}\``),
    '',
  ].join('\n');
  fs.writeFileSync(path.join(resolvedOut, 'README.md'), readme, 'utf8');

  return { packageName: tpl.name, version: tpl.version, outDir: resolvedOut, binaries: expectedBins };
}

function printBuildMatrix(platformKey, rootDir = REPO_ROOT) {
  const manifest = loadManifest(rootDir);
  const platKeys = platformKey ? [platformKey] : Object.keys(manifest.platforms);
  const out = {};

  for (const pk of platKeys) {
    if (!Object.hasOwn(manifest.platforms, pk)) {
      throw new Error(`Unknown platform '${pk}'.`);
    }
    const platMeta = manifest.platforms[pk];
    const bins = Object.entries(manifest.binaries)
      .filter(([, meta]) => meta.platforms.includes(pk))
      .map(([name, meta]) => ({
        name,
        fileName: `${name}${platMeta.exeExt}`,
        module: meta.module,
        manifestPath: meta.manifestPath,
        kind: meta.kind,
        globalBin: meta.globalBin,
      }));
    out[pk] = {
      platform: pk,
      packageName: platMeta.packageName,
      rustTarget: platMeta.rustTarget,
      exeExt: platMeta.exeExt,
      binaries: bins,
    };
  }

  console.log(JSON.stringify(platformKey ? out[platformKey] : out, null, 2));
}

function parseFlag(args, name) {
  const idx = args.indexOf(name);
  if (idx === -1) return null;
  return args[idx + 1] || null;
}

function main() {
  const [cmd, ...rest] = process.argv.slice(2);
  if (!cmd || cmd === '--help' || cmd === '-h') {
    console.log(`Usage:
  node scripts/npm-pack.mjs validate
  node scripts/npm-pack.mjs prepack
  node scripts/npm-pack.mjs verify-pack
  node scripts/npm-pack.mjs sync-version <x.y.z>
  node scripts/npm-pack.mjs stage-platform --platform <key> --from <dir> --out <dir> [--version <x.y.z>]
  node scripts/npm-pack.mjs matrix [--platform <key>]`);
    process.exit(0);
  }

  if (cmd === 'validate' || cmd === 'prepack') {
    const errors = validateRepo(REPO_ROOT);
    if (errors.length > 0) {
      console.error(`npm-pack ${cmd} FAILED (${errors.length} error(s)):`);
      for (const e of errors) console.error(`  - ${e}`);
      process.exit(1);
    }
    const manifest = loadManifest(REPO_ROOT);
    console.log(
      `npm-pack ${cmd} OK: ${manifest.modules.length} modules, ${Object.keys(manifest.binaries).length} binaries, ${Object.keys(manifest.platforms).length} platforms.`,
    );
    process.exit(0);
  }

  if (cmd === 'verify-pack') {
    const res = verifyPack(REPO_ROOT);
    if (!res.ok) {
      console.error(`npm-pack verify-pack FAILED (${res.errors.length} error(s)):`);
      for (const e of res.errors) console.error(`  - ${e}`);
      process.exit(1);
    }
    const sizeKb = (res.sizeBytes / 1024).toFixed(1);
    const unpackedMb = (res.unpackedSizeBytes / (1024 * 1024)).toFixed(2);
    console.log(
      `npm-pack verify-pack OK: ${res.filename} (${res.entryCount} files, ${sizeKb} kB packed, ${unpackedMb} MB unpacked).`,
    );
    process.exit(0);
  }

  if (cmd === 'sync-version') {
    if (!rest[0]) {
      console.error('ERROR: sync-version requires <x.y.z>');
      process.exit(2);
    }
    const ver = syncVersion(rest[0], REPO_ROOT);
    console.log(`Synced version ${ver} across package.json, optionalDependencies, and npm/*/package.json.`);
    process.exit(0);
  }

  if (cmd === 'stage-platform') {
    const platformKey = parseFlag(rest, '--platform');
    const fromDir = parseFlag(rest, '--from');
    const outDir = parseFlag(rest, '--out');
    const version = parseFlag(rest, '--version');
    if (!platformKey || !fromDir || !outDir) {
      console.error('ERROR: stage-platform requires --platform, --from, and --out');
      process.exit(2);
    }
    const info = stagePlatformPackage({ platformKey, fromDir, outDir, version, rootDir: REPO_ROOT });
    console.log(
      `Staged ${info.packageName}@${info.version} -> ${info.outDir} (${info.binaries.length} binary file(s)).`,
    );
    process.exit(0);
  }

  if (cmd === 'matrix') {
    const platformKey = parseFlag(rest, '--platform');
    printBuildMatrix(platformKey, REPO_ROOT);
    process.exit(0);
  }

  console.error(`ERROR: Unknown subcommand '${cmd}'`);
  process.exit(2);
}

function isExecutedDirectly() {
  if (!process.argv[1]) return false;
  try {
    return fs.realpathSync(process.argv[1]) === fs.realpathSync(__filename);
  } catch {
    return path.resolve(process.argv[1]) === __filename;
  }
}

if (isExecutedDirectly()) {
  try {
    main();
  } catch (err) {
    console.error(`ERROR: ${err.message}`);
    process.exit(1);
  }
}
