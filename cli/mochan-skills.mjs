#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  DEFAULT_PKG_ROOT,
  getModuleMap,
  loadManifest,
  loadPackageMeta,
  SUPPORTED_TARGETS,
} from './lib/manifest.mjs';
import {
  getPlatformKey,
  resolveBinaryPath,
  resolvePaths,
} from './lib/platform.mjs';
import { buildInstallPlan } from './lib/planner.mjs';
import {
  applyInstallPlan,
  getExistingPrimarySkillDirs,
  loadInstalledState,
  resolvePlanBinaries,
  runDoctor,
  runUninstall,
} from './lib/installer.mjs';

const __filename = fileURLToPath(import.meta.url);

function printHelp(manifest, pkg) {
  const profiles = Object.keys(manifest.profiles).join(', ');
  const targets = SUPPORTED_TARGETS.join(', ');
  console.log(`${pkg.name} v${pkg.version} — cross-platform plugin, skill & Rust CLI installer

Usage:
  mochan-skills list [--target <t>] [--all] [--json]
  mochan-skills install [modules...] [--profile <p>] [--target <t>] [options]
  mochan-skills update [--dry-run] [--json] [options]
  mochan-skills uninstall [modules... | --all] [--dry-run] [--json] [options]
  mochan-skills doctor [--json] [options]
  mochan-skills which <binary>

Options:
  -p, --profile <name>    Select a profile (${profiles}); repeatable or comma-separated
  -t, --target <harness>  Target harness (${targets}; default: agy); repeatable or comma-separated
      --bin-dir <dir>     Override CLI binary link/shim directory
      --data-dir <dir>    Override persistent data directory
      --home-dir <dir>    Override target home directory
      --dry-run           Show planned operations without writing files
      --no-plugin-cli     Stage plugins without running 'agy plugin validate/install'
      --skip-agents       Do not copy specialized agent definitions (e.g. adaptive-review)
      --all               Show all platforms/targets (list) or remove all managed modules (uninstall)
      --json              Output machine-readable JSON
  -h, --help              Show this help message
  -v, --version           Print package version

Examples:
  npx @cmochance/mochan-skills list
  npx @cmochance/mochan-skills install --profile core --dry-run
  npx @cmochance/mochan-skills install --profile core
  npx @cmochance/mochan-skills install adaptive-review ecc-ref tdd-workflow --target agy,claude
  npx @cmochance/mochan-skills doctor
`);
}

function splitMulti(flag, value) {
  const parts = value
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean);
  if (parts.length === 0) {
    throw new Error(`${flag} requires a non-empty value`);
  }
  return parts;
}

function requireNonEmpty(flag, value) {
  if (typeof value !== 'string' || value.trim().length === 0) {
    throw new Error(`${flag} requires a non-empty value`);
  }
  return value;
}

export function parseArgs(argv) {
  const positionals = [];
  const opts = {
    profiles: [],
    targets: [],
    binDir: null,
    dataDir: null,
    homeDir: null,
    dryRun: false,
    noPluginCli: false,
    skipAgents: false,
    skipCodesign: false,
    all: false,
    json: false,
    help: false,
    version: false,
  };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--') {
      positionals.push(...argv.slice(i + 1));
      break;
    }
    if (arg === '-h' || arg === '--help') {
      opts.help = true;
    } else if (arg === '-v' || arg === '--version') {
      opts.version = true;
    } else if (arg === '--dry-run') {
      opts.dryRun = true;
    } else if (arg === '--no-plugin-cli') {
      opts.noPluginCli = true;
    } else if (arg === '--skip-agents') {
      opts.skipAgents = true;
    } else if (arg === '--skip-codesign') {
      opts.skipCodesign = true;
    } else if (arg === '--all') {
      opts.all = true;
    } else if (arg === '--json') {
      opts.json = true;
    } else if (arg === '-p' || arg === '--profile') {
      opts.profiles.push(...splitMulti(arg, requireNonEmpty(arg, argv[++i])));
    } else if (arg.startsWith('--profile=')) {
      opts.profiles.push(...splitMulti('--profile', requireNonEmpty('--profile', arg.slice('--profile='.length))));
    } else if (arg === '-t' || arg === '--target') {
      opts.targets.push(...splitMulti(arg, requireNonEmpty(arg, argv[++i])));
    } else if (arg.startsWith('--target=')) {
      opts.targets.push(...splitMulti('--target', requireNonEmpty('--target', arg.slice('--target='.length))));
    } else if (arg === '--bin-dir') {
      opts.binDir = requireNonEmpty('--bin-dir', argv[++i]);
    } else if (arg.startsWith('--bin-dir=')) {
      opts.binDir = requireNonEmpty('--bin-dir', arg.slice('--bin-dir='.length));
    } else if (arg === '--data-dir') {
      opts.dataDir = requireNonEmpty('--data-dir', argv[++i]);
    } else if (arg.startsWith('--data-dir=')) {
      opts.dataDir = requireNonEmpty('--data-dir', arg.slice('--data-dir='.length));
    } else if (arg === '--home-dir') {
      opts.homeDir = requireNonEmpty('--home-dir', argv[++i]);
    } else if (arg.startsWith('--home-dir=')) {
      opts.homeDir = requireNonEmpty('--home-dir', arg.slice('--home-dir='.length));
    } else if (arg.startsWith('-')) {
      throw new Error(`Unknown option: ${arg}`);
    } else {
      positionals.push(arg);
    }
  }

  return { command: positionals[0] || null, rest: positionals.slice(1), opts };
}

function emitError(message, json) {
  if (json) {
    console.log(JSON.stringify({ ok: false, error: message }, null, 2));
  } else {
    console.error(`ERROR: ${message}`);
  }
}

function cmdList(manifest, platformKey, paths, opts) {
  const state = loadInstalledState(paths.stateFile);
  const targetFilter = opts.targets.length > 0 ? opts.targets : null;
  if (targetFilter) {
    for (const t of targetFilter) {
      if (!SUPPORTED_TARGETS.includes(t)) {
        emitError(`Unknown target '${t}'. Valid targets: ${SUPPORTED_TARGETS.join(', ')}`, opts.json);
        return 2;
      }
    }
  }

  const rows = manifest.modules
    .map((m) => ({
      id: m.id,
      kind: m.kind,
      category: m.category,
      skillName: m.skillName,
      binaries: m.binaries,
      targets: m.targets,
      supportedOnPlatform: m.platforms.includes(platformKey),
      installed: Object.hasOwn(state.modules, m.id),
      summary: m.summary,
      windowsNote: m.windowsNote || null,
    }))
    .filter((r) => (opts.all ? true : r.supportedOnPlatform))
    .filter((r) => (!targetFilter ? true : targetFilter.some((t) => r.targets.includes(t))));

  if (opts.json) {
    console.log(JSON.stringify({ ok: true, platformKey, profiles: manifest.profiles, modules: rows }, null, 2));
    return 0;
  }

  console.log(`Platform: ${platformKey}  (${rows.length}/${manifest.modules.length} module(s) shown; pass --all to view unsupported)\n`);
  console.log('ID                    KIND          TARGETS                STATUS     SUMMARY');
  console.log('--------------------  ------------  ---------------------  ---------  -------');
  for (const r of rows) {
    const status = r.installed ? 'installed' : r.supportedOnPlatform ? 'ready' : 'pending';
    console.log(
      `${r.id.padEnd(20)}  ${r.kind.padEnd(12)}  ${r.targets.join(',').padEnd(21)}  ${status.padEnd(9)}  ${r.summary}`,
    );
  }
  console.log(`\nProfiles: ${Object.keys(manifest.profiles).join(', ')}`);
  return 0;
}

function cmdInstall(manifest, pkg, platformKey, paths, rest, opts) {
  const targets = opts.targets.length > 0 ? opts.targets : ['agy'];
  const existingPrimarySkillDirs = getExistingPrimarySkillDirs(paths.stateFile, paths);
  const plan = buildInstallPlan(manifest, {
    modules: rest,
    profiles: opts.profiles,
    targets,
    platformKey,
    paths,
    skipAgents: opts.skipAgents,
    existingPrimarySkillDirs,
  });

  if (!plan.ok) {
    if (opts.json) {
      console.log(JSON.stringify(plan, null, 2));
    } else {
      for (const e of plan.errors) console.error(`ERROR: ${e}`);
    }
    return 2;
  }

  const result = applyInstallPlan(plan, {
    pkgRoot: DEFAULT_PKG_ROOT,
    pkgVersion: pkg.version,
    manifest,
    dryRun: opts.dryRun,
    skipPluginCli: opts.noPluginCli,
    skipCodesign: opts.skipCodesign,
  });

  if (opts.json) {
    console.log(
      JSON.stringify(
        {
          ok: result.ok,
          dryRun: result.dryRun,
          platformKey,
          targets: plan.targets,
          installed: result.installed,
          skippedPlatform: plan.skippedPlatform,
          skippedTarget: plan.skippedTarget,
          missingBins: result.missingBins,
          preserved: result.preserved,
          warnings: result.warnings,
          hints: result.hints,
        },
        null,
        2,
      ),
    );
    return result.ok ? 0 : 1;
  }

  if (!result.ok) {
    for (const mb of result.missingBins) {
      console.error(`ERROR: ${mb.message}`);
    }
    return 1;
  }

  const verb = opts.dryRun ? 'Would install' : 'Installed';
  console.log(`${verb} ${result.installed.length} module(s) for platform ${platformKey} (targets: ${plan.targets.join(', ')}):`);
  for (const m of result.installed) {
    const extras = [];
    if (m.pluginStagingDir) {
      extras.push(m.pluginRegistered ? 'plugin registered' : `staged: ${m.pluginStagingDir}`);
    }
    if (m.skillDirs?.length) extras.push(`skills: ${m.skillDirs.join(', ')}`);
    if (m.binLinks?.length) extras.push(`bins: ${m.binLinks.join(', ')}`);
    console.log(`  - ${m.id} (${m.kind})${extras.length ? ` — ${extras.join(' | ')}` : ''}`);
  }

  if (plan.skippedPlatform.length > 0) {
    console.log(`\nSkipped (${plan.skippedPlatform.length} unsupported on ${platformKey}):`);
    for (const s of plan.skippedPlatform) {
      console.log(`  - ${s.id}: ${s.reason}`);
    }
  }
  if (plan.skippedTarget.length > 0) {
    console.log(`\nSkipped (${plan.skippedTarget.length} not applicable to target ${plan.targets.join(',')}):`);
    for (const s of plan.skippedTarget) {
      console.log(`  - ${s.id}: ${s.reason}`);
    }
  }
  if (result.preserved.length > 0) {
    console.log(`\nPreserved local user file(s): ${result.preserved.length}`);
    for (const p of result.preserved) console.log(`  - ${p}`);
  }
  for (const w of result.warnings) console.warn(`WARN: ${w}`);
  if (result.hints.length > 0) {
    console.log('\nNext steps:');
    for (const h of result.hints) console.log(`  * ${h}`);
  }
  return 0;
}

function cmdUpdate(manifest, pkg, platformKey, paths, opts) {
  const state = loadInstalledState(paths.stateFile);
  const entries = Object.entries(state.modules);
  if (entries.length === 0) {
    if (opts.json) {
      console.log(JSON.stringify({ ok: true, dryRun: opts.dryRun, updated: [], message: 'No managed modules installed.' }, null, 2));
    } else {
      console.log('No managed modules recorded yet. Run `mochan-skills install --profile core` first.');
    }
    return 0;
  }

  const modMap = getModuleMap(manifest);
  const existingPrimarySkillDirs = getExistingPrimarySkillDirs(paths.stateFile, paths);
  const unknownModules = [];
  const allWarnings = [];
  const groups = new Map();

  for (const [id, rec] of entries) {
    if (!modMap.has(id)) {
      unknownModules.push(id);
      allWarnings.push(`Recorded module '${id}' is no longer in manifests/modules.json (run 'mochan-skills uninstall ${id}' to remove).`);
      continue;
    }
    const rawTargets = Array.isArray(rec.targets)
      ? rec.targets.filter((t) => SUPPORTED_TARGETS.includes(t))
      : [];
    const normTargets = rawTargets.length > 0 ? [...new Set(rawTargets)].sort() : ['agy'];
    const key = normTargets.join(',');
    if (!groups.has(key)) groups.set(key, { targets: normTargets, modules: [] });
    groups.get(key).modules.push(id);
  }

  // Build every target group's plan first and pre-resolve the UNION of required binaries
  // so group 1 never mutates disk when group 2 is missing a binary.
  const plans = [];
  const unionBins = new Set();
  const allSkippedPlatform = [];
  const allSkippedTarget = [];
  for (const group of groups.values()) {
    const plan = buildInstallPlan(manifest, {
      modules: group.modules,
      targets: group.targets,
      platformKey,
      paths,
      skipAgents: opts.skipAgents,
      existingPrimarySkillDirs,
    });
    if (!plan.ok) {
      allWarnings.push(...plan.errors);
      continue;
    }
    plans.push(plan);
    allSkippedPlatform.push(...plan.skippedPlatform);
    allSkippedTarget.push(...plan.skippedTarget);
    for (const b of plan.requiredBinaries) unionBins.add(b);
  }

  const { missingBins } = resolvePlanBinaries([...unionBins], {
    pkgRoot: DEFAULT_PKG_ROOT,
    pkgVersion: pkg.version,
    manifest,
    platformKey,
  });

  if (missingBins.length > 0) {
    if (opts.json) {
      console.log(
        JSON.stringify(
          {
            ok: false,
            dryRun: opts.dryRun,
            updated: [],
            unknownModules,
            skippedPlatform: allSkippedPlatform,
            skippedTarget: allSkippedTarget,
            missingBins,
            preserved: [],
            warnings: allWarnings,
            hints: [],
          },
          null,
          2,
        ),
      );
    } else {
      for (const mb of missingBins) console.error(`ERROR: ${mb.message}`);
      for (const w of allWarnings) console.warn(`WARN: ${w}`);
    }
    return 1;
  }

  const allInstalled = [];
  const allPreserved = [];
  const allHints = [];
  for (const plan of plans) {
    const res = applyInstallPlan(plan, {
      pkgRoot: DEFAULT_PKG_ROOT,
      pkgVersion: pkg.version,
      manifest,
      dryRun: opts.dryRun,
      skipPluginCli: opts.noPluginCli,
      skipCodesign: opts.skipCodesign,
    });
    allInstalled.push(...res.installed);
    allPreserved.push(...res.preserved);
    allWarnings.push(...res.warnings);
    allHints.push(...res.hints);
  }

  const ok = unknownModules.length === 0;
  if (opts.json) {
    console.log(
      JSON.stringify(
        {
          ok,
          dryRun: opts.dryRun,
          updated: allInstalled,
          unknownModules,
          skippedPlatform: allSkippedPlatform,
          skippedTarget: allSkippedTarget,
          missingBins: [],
          preserved: allPreserved,
          warnings: allWarnings,
          hints: [...new Set(allHints)],
        },
        null,
        2,
      ),
    );
    return ok ? 0 : 1;
  }

  const verb = opts.dryRun ? 'Would update' : 'Updated';
  console.log(`${verb} ${allInstalled.length} module(s) to v${pkg.version}.`);
  for (const m of allInstalled) console.log(`  - ${m.id} (${m.targets.join(',')})`);
  if (allSkippedPlatform.length > 0) {
    console.log(`\nSkipped (${allSkippedPlatform.length} unsupported on ${platformKey}):`);
    for (const s of allSkippedPlatform) console.log(`  - ${s.id}: ${s.reason}`);
  }
  if (allPreserved.length > 0) {
    console.log(`\nPreserved local user file(s): ${allPreserved.length}`);
    for (const p of allPreserved) console.log(`  - ${p}`);
  }
  for (const w of allWarnings) console.warn(`WARN: ${w}`);
  for (const h of new Set(allHints)) console.log(`  * ${h}`);
  return ok ? 0 : 1;
}

function cmdUninstall(paths, rest, opts) {
  if (!opts.all && rest.length === 0) {
    emitError('Pass module ID(s) to uninstall or --all.', opts.json);
    return 2;
  }
  const res = runUninstall({
    paths,
    modules: rest,
    all: opts.all,
    dryRun: opts.dryRun,
  });
  if (opts.json) {
    console.log(JSON.stringify(res, null, 2));
    return res.ok ? 0 : 1;
  }
  const verb = opts.dryRun ? 'Would remove' : 'Removed';
  console.log(`${verb} ${res.removed.length} module(s).`);
  for (const r of res.removed) {
    console.log(`  - ${r.id} (${r.kind})${r.partial ? ' [partial]' : ''}`);
  }
  if (res.notInstalled.length > 0) {
    console.log(`Not managed/installed: ${res.notInstalled.join(', ')}`);
  }
  if (res.preserved.length > 0) {
    console.log('Preserved user local file(s):');
    for (const p of res.preserved) console.log(`  - ${p}`);
  }
  for (const w of res.warnings) console.warn(`WARN: ${w}`);
  for (const h of res.hints) console.log(`  * ${h}`);
  return res.ok ? 0 : 1;
}

function cmdDoctor(manifest, pkg, platformKey, paths, opts) {
  const report = runDoctor({
    pkgRoot: DEFAULT_PKG_ROOT,
    pkgVersion: pkg.version,
    manifest,
    platformKey,
    paths,
  });
  if (opts.json) {
    console.log(JSON.stringify(report, null, 2));
    return report.ok ? 0 : 1;
  }

  console.log(`${pkg.name} v${report.version} doctor`);
  console.log(`  Node.js:          v${report.node}`);
  console.log(`  Platform:         ${report.platformKey} (${report.platformSupported ? 'supported' : 'unsupported'})`);
  if (report.platformPackage) {
    const pkgStatus = report.platformPackage.installed
      ? `installed (v${report.platformPackage.version})`
      : report.platformPackage.status === 'version-mismatch'
        ? `VERSION MISMATCH (found v${report.platformPackage.version}, expected v${report.version})`
        : 'not installed';
    console.log(`  Platform package: ${report.platformPackage.name} (${pkgStatus})`);
  }
  console.log(`  Data directory:   ${report.paths.dataDir}`);
  console.log(`  Bin directory:    ${report.paths.binDir} (${report.paths.binDirOnPath ? 'on PATH' : 'NOT on PATH'})`);
  console.log(`  Managed modules:  ${report.stateError ? 'ERROR (state unreadable)' : report.installedCount}`);
  console.log(
    `  Native binaries:  ${report.binariesSummary.resolved}/${report.binariesSummary.supported} resolved (${report.binariesSummary.total} total)`,
  );
  for (const [name, info] of Object.entries(report.binaries)) {
    const tag = info.ok
      ? `OK (${info.source})`
      : info.supported
        ? `MISSING (${info.reason})`
        : 'PENDING (unsupported on platform)';
    console.log(`    - ${name.padEnd(20)} ${tag}`);
  }
  console.log('  Host tools:');
  for (const [tool, loc] of Object.entries(report.tools)) {
    if (tool === 'codesign' && process.platform !== 'darwin') continue;
    console.log(`    - ${tool.padEnd(10)} ${loc || 'not found'}`);
  }
  if (report.stateError) {
    console.error(`\n  Install state error: ${report.stateError}`);
  }
  if (report.stateDrift.length > 0) {
    console.warn('\n  State drift detected (run `mochan-skills update` to repair):');
    for (const d of report.stateDrift) console.warn(`    - [${d.id}] missing ${d.missing}`);
  }
  return report.ok ? 0 : 1;
}

function cmdWhich(manifest, pkg, platformKey, rest, opts) {
  const binName = rest[0];
  if (!binName) {
    emitError('Usage: mochan-skills which <binary>', opts.json);
    return 2;
  }
  const res = resolveBinaryPath(binName, {
    pkgRoot: DEFAULT_PKG_ROOT,
    pkgVersion: pkg.version,
    manifest,
    platformKey,
  });
  const exitCode = res.ok ? 0 : res.reason === 'unsupported-platform' ? 2 : 1;
  if (opts.json) {
    console.log(JSON.stringify(res, null, 2));
    return exitCode;
  }
  if (!res.ok) {
    console.error(`ERROR: ${res.message}`);
    return exitCode;
  }
  console.log(res.path);
  return 0;
}

function main() {
  const pkg = loadPackageMeta(DEFAULT_PKG_ROOT);
  const manifest = loadManifest(DEFAULT_PKG_ROOT);
  const rawArgv = process.argv.slice(2);
  const wantsJson = rawArgv.includes('--json');

  let parsed;
  try {
    parsed = parseArgs(rawArgv);
  } catch (err) {
    emitError(err.message, wantsJson);
    process.exit(2);
  }

  const { command, rest, opts } = parsed;
  if (opts.version) {
    console.log(pkg.version);
    process.exit(0);
  }
  if (opts.help || !command || command === 'help') {
    printHelp(manifest, pkg);
    process.exit(0);
  }

  const platformKey = getPlatformKey();
  const paths = resolvePaths({
    homeDir: opts.homeDir,
    dataDir: opts.dataDir,
    binDir: opts.binDir,
    platformKey,
  });

  let code = 0;
  try {
    switch (command) {
      case 'list':
      case 'ls':
        code = cmdList(manifest, platformKey, paths, opts);
        break;
      case 'install':
      case 'add':
        code = cmdInstall(manifest, pkg, platformKey, paths, rest, opts);
        break;
      case 'update':
      case 'upgrade':
        code = cmdUpdate(manifest, pkg, platformKey, paths, opts);
        break;
      case 'uninstall':
      case 'remove':
      case 'rm':
        code = cmdUninstall(paths, rest, opts);
        break;
      case 'doctor':
        code = cmdDoctor(manifest, pkg, platformKey, paths, opts);
        break;
      case 'which':
        code = cmdWhich(manifest, pkg, platformKey, rest, opts);
        break;
      default:
        emitError(`Unknown command '${command}'. Run 'mochan-skills --help' for usage.`, opts.json);
        code = 2;
        break;
    }
  } catch (err) {
    emitError(err.message, opts.json);
    code = 1;
  }
  process.exit(code);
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
  main();
}
