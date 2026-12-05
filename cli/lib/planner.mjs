import path from 'node:path';
import { getModuleMap, SUPPORTED_TARGETS } from './manifest.mjs';
import { getExeExt, getTargetDirs, isWindowsPlatform } from './platform.mjs';

/**
 * Pure, side-effect-free install planner.
 * Reference: affaan-m/ECC@4adeee6 (scripts/install-plan.js, MIT)
 */
export function buildInstallPlan(
  manifest,
  {
    modules = [],
    profiles = [],
    targets = ['agy'],
    platformKey,
    paths,
    skipAgents = false,
    existingPrimarySkillDirs = null,
    env = process.env,
  },
) {
  const errors = [];
  const uniqueTargets = [...new Set(targets)];
  if (uniqueTargets.length === 0) {
    errors.push('At least one target harness must be specified.');
  }
  for (const t of uniqueTargets) {
    if (!SUPPORTED_TARGETS.includes(t)) {
      errors.push(`Unknown target '${t}'. Valid targets: ${SUPPORTED_TARGETS.join(', ')}`);
    }
  }

  const modMap = getModuleMap(manifest);
  const requestedSet = new Set();
  const requestedOrder = [];

  for (const profileName of profiles) {
    const ids = Object.hasOwn(manifest.profiles, profileName)
      ? manifest.profiles[profileName]
      : null;
    if (!ids) {
      const valid = Object.keys(manifest.profiles).join(', ');
      errors.push(`Unknown profile '${profileName}'. Valid profiles: ${valid}`);
      continue;
    }
    for (const id of ids) {
      if (!requestedSet.has(id)) {
        requestedSet.add(id);
        requestedOrder.push(id);
      }
    }
  }

  for (const id of modules) {
    if (!modMap.has(id)) {
      errors.push(`Unknown module '${id}'. Run 'mochan-skills list' to view available modules.`);
      continue;
    }
    if (!requestedSet.has(id)) {
      requestedSet.add(id);
      requestedOrder.push(id);
    }
  }

  if (errors.length === 0 && requestedOrder.length === 0) {
    errors.push(
      `No modules selected. Pass module IDs or --profile <${Object.keys(manifest.profiles).join('|')}>.`,
    );
  }

  if (errors.length > 0) {
    return {
      ok: false,
      errors,
      platformKey,
      targets: uniqueTargets,
      selected: [],
      skippedPlatform: [],
      skippedTarget: [],
      requiredBinaries: [],
    };
  }

  const isWin = isWindowsPlatform(platformKey);
  const exeExt = getExeExt(manifest, platformKey);
  const selected = [];
  const skippedPlatform = [];
  const skippedTarget = [];
  const requiredBinSet = new Set();

  for (const id of requestedOrder) {
    const mod = modMap.get(id);
    if (!mod.platforms.includes(platformKey)) {
      skippedPlatform.push({
        id: mod.id,
        kind: mod.kind,
        supportedPlatforms: mod.platforms,
        reason: (isWin && mod.windowsNote) || `Not supported on platform '${platformKey}'.`,
      });
      continue;
    }

    const activeTargets = uniqueTargets.filter((t) => mod.targets.includes(t));
    if (activeTargets.length === 0) {
      skippedTarget.push({
        id: mod.id,
        kind: mod.kind,
        supportedTargets: mod.targets,
        reason: `Only supports targets: ${mod.targets.join(', ')}.`,
      });
      continue;
    }

    const skillDestinations = [];
    const agentDestinations = [];
    for (const target of activeTargets) {
      const tdirs = getTargetDirs(target, paths.homeDir, env, {
        isolatedHome: Boolean(paths.isolatedHome),
      });
      if (mod.skillName) {
        skillDestinations.push({
          target,
          rootDir: tdirs.skillsDir,
          destDir: path.join(tdirs.skillsDir, mod.skillName),
        });
      }
      if (!skipAgents && Array.isArray(mod.agents) && tdirs.agentsDir) {
        for (const relAgent of mod.agents) {
          agentDestinations.push({
            target,
            rootDir: tdirs.agentsDir,
            sourceRel: relAgent,
            destPath: path.join(tdirs.agentsDir, path.basename(relAgent)),
          });
        }
      }
    }

    const pluginStagingDir = mod.kind === 'plugin'
      ? path.join(paths.pluginsStagingDir, mod.id)
      : null;

    // Preserve a previously installed primarySkillDir across incremental multi-target installs
    // so symlinks/launchers stay anchored beside the user's existing config.local.json.
    const existingPrimary = existingPrimarySkillDirs && existingPrimarySkillDirs.get(mod.id);
    const primarySkill = existingPrimary || skillDestinations[0] || null;
    const primarySkillDir = primarySkill?.destDir || null;

    const hookBinaries = [];
    const cliBinaries = [];
    for (const binName of mod.binaries) {
      requiredBinSet.add(binName);
      const bmeta = manifest.binaries[binName];
      const item = {
        name: binName,
        fileName: `${binName}${exeExt}`,
        kind: bmeta.kind,
        globalBin: bmeta.globalBin,
      };
      if (bmeta.kind === 'hook') {
        hookBinaries.push(item);
      } else {
        // Keep each Rust CLI inside its owning module's `bin/` directory so binaries
        // resolving `current_exe().parent().parent()` (agy-wt, agy-statusline, ecc-ref)
        // find their own hooks.json / config.example.json / config.local.json cleanly.
        let ownerRoot;
        let ownerTarget = null;
        let managedDir;
        if (pluginStagingDir) {
          ownerRoot = paths.pluginsStagingDir;
          managedDir = path.join(pluginStagingDir, 'bin');
        } else if (primarySkill) {
          ownerRoot = primarySkill.rootDir;
          ownerTarget = primarySkill.target;
          managedDir = path.join(primarySkill.destDir, 'bin');
        } else {
          ownerRoot = paths.managedBinDir;
          managedDir = paths.managedBinDir;
        }
        cliBinaries.push({
          ...item,
          ownerRoot,
          ownerTarget,
          managedPath: path.join(managedDir, `${binName}${exeExt}`),
        });
      }
    }

    const scriptBins = (mod.scriptBins || []).map((sb) => ({
      name: sb.name,
      entry: sb.entry,
      runtime: sb.runtime,
      primarySkillDir,
    }));

    selected.push({
      id: mod.id,
      kind: mod.kind,
      category: mod.category,
      sourceDir: mod.sourceDir,
      include: mod.include,
      skillName: mod.skillName,
      targets: activeTargets,
      primarySkill,
      pluginStagingDir,
      hookBinaries,
      cliBinaries,
      skillDestinations,
      agentDestinations,
      scriptBins,
      runtimeDeps: mod.runtimeDeps || [],
      postInstallHint: mod.postInstallHint || null,
    });
  }

  return {
    ok: true,
    errors: [],
    platformKey,
    targets: uniqueTargets,
    paths,
    selected,
    skippedPlatform,
    skippedTarget,
    requiredBinaries: [...requiredBinSet],
  };
}
