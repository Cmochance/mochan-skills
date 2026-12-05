import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import {
  assertInsideRoot,
  assertNotSymlinkOrFileDir,
  copyFileAtomic,
  copyTreePreservingLocal,
  installBinaryAtomic,
  installBinEntry,
  removeDirPreservingLocal,
  rewriteHooksJsonForWindows,
  spawnCliSafe,
  writeFileAtomic,
} from './fs-safe.mjs';
import { SUPPORTED_TARGETS } from './manifest.mjs';
import {
  findExecutableOnPath,
  getPlatformMeta,
  getTargetDirs,
  inspectPlatformPackage,
  isDirOnPath,
  isWindowsPlatform,
  resolveBinaryPath,
} from './platform.mjs';

export function loadInstalledState(stateFile) {
  if (!fs.existsSync(stateFile)) {
    return { schemaVersion: 1, modules: {} };
  }
  try {
    const parsed = JSON.parse(fs.readFileSync(stateFile, 'utf8'));
    if (
      !parsed ||
      typeof parsed !== 'object' ||
      Array.isArray(parsed) ||
      !parsed.modules ||
      typeof parsed.modules !== 'object' ||
      Array.isArray(parsed.modules)
    ) {
      return { schemaVersion: 1, modules: {} };
    }
    // Strip prototype chain noise by copying only own object entries.
    const cleanModules = Object.create(null);
    for (const [k, v] of Object.entries(parsed.modules)) {
      if (v && typeof v === 'object' && !Array.isArray(v)) {
        cleanModules[k] = v;
      }
    }
    return {
      schemaVersion: 1,
      updatedAt: parsed.updatedAt || null,
      lastVersion: parsed.lastVersion || null,
      lastPlatform: parsed.lastPlatform || null,
      modules: cleanModules,
    };
  } catch {
    return { schemaVersion: 1, modules: {} };
  }
}

export function saveInstalledState(stateFile, state) {
  const plainModules = {};
  for (const [k, v] of Object.entries(state.modules || {})) {
    plainModules[k] = v;
  }
  const payload = {
    schemaVersion: 1,
    updatedAt: state.updatedAt || new Date().toISOString(),
    lastVersion: state.lastVersion || null,
    lastPlatform: state.lastPlatform || null,
    modules: plainModules,
  };
  writeFileAtomic(stateFile, `${JSON.stringify(payload, null, 2)}\n`, { mode: 0o644 });
}

function getTrustedSkillRoot(target, paths, env) {
  if (!SUPPORTED_TARGETS.includes(target)) return null;
  return getTargetDirs(target, paths.homeDir, env, {
    isolatedHome: Boolean(paths.isolatedHome),
  }).skillsDir;
}

function getTrustedAgentRoot(target, paths, env) {
  if (!SUPPORTED_TARGETS.includes(target)) return null;
  return getTargetDirs(target, paths.homeDir, env, {
    isolatedHome: Boolean(paths.isolatedHome),
  }).agentsDir;
}

function isTrustedChildPath(rootDir, candidate, { allowLeafSymlink = true } = {}) {
  if (!rootDir || typeof candidate !== 'string' || !candidate) return false;
  try {
    assertInsideRoot(rootDir, candidate, { strictChild: true, allowLeafSymlink });
    return true;
  } catch {
    return false;
  }
}

function getManagedBinTrustedRoot(entry, paths, env) {
  if (typeof entry === 'string') {
    // Legacy flat string format from early state files: accept inside pluginsStagingDir,
    // managedBinDir, or any supported harness skillsDir.
    const roots = [paths.pluginsStagingDir, paths.managedBinDir];
    for (const t of SUPPORTED_TARGETS) {
      roots.push(getTrustedSkillRoot(t, paths, env));
    }
    for (const r of roots) {
      if (isTrustedChildPath(r, entry, { allowLeafSymlink: true })) return r;
    }
    return null;
  }
  if (!entry || typeof entry !== 'object' || typeof entry.path !== 'string') return null;
  if (entry.ownerKind === 'plugin') {
    return isTrustedChildPath(paths.pluginsStagingDir, entry.path) ? paths.pluginsStagingDir : null;
  }
  if (entry.ownerKind === 'skill' && entry.target) {
    const sr = getTrustedSkillRoot(entry.target, paths, env);
    return isTrustedChildPath(sr, entry.path) ? sr : null;
  }
  return isTrustedChildPath(paths.managedBinDir, entry.path) ? paths.managedBinDir : null;
}

export function getExistingPrimarySkillDirs(stateFile, paths, env = process.env) {
  const state = loadInstalledState(stateFile);
  const map = new Map();
  for (const [id, rec] of Object.entries(state.modules)) {
    const skillList = Array.isArray(rec.skillDirs) ? rec.skillDirs : [];
    if (skillList.length === 0) continue;
    const preferred = rec.primarySkill?.destDir
      ? skillList.find((s) => s?.destDir === rec.primarySkill.destDir)
      : null;
    const candidates = preferred
      ? [preferred, ...skillList.filter((s) => s !== preferred)]
      : skillList;
    for (const cand of candidates) {
      if (!cand?.target || !cand?.destDir) continue;
      const trustedRoot = getTrustedSkillRoot(cand.target, paths, env);
      if (!isTrustedChildPath(trustedRoot, cand.destDir, { allowLeafSymlink: false })) continue;
      if (fs.existsSync(path.join(cand.destDir, 'SKILL.md'))) {
        map.set(id, { target: cand.target, rootDir: trustedRoot, destDir: cand.destDir });
        break;
      }
    }
  }
  return map;
}

export function resolvePlanBinaries(
  binNames,
  { pkgRoot, pkgVersion = null, manifest, platformKey, env = process.env, requireFn = null },
) {
  const resolvedBins = new Map();
  const missingBins = [];
  for (const binName of binNames) {
    const res = resolveBinaryPath(binName, {
      pkgRoot,
      pkgVersion,
      manifest,
      platformKey,
      env,
      requireFn,
    });
    if (res.ok) {
      resolvedBins.set(binName, res);
    } else {
      missingBins.push(res);
    }
  }
  return { resolvedBins, missingBins };
}

/**
 * Applies a validated install plan.
 * Reference: affaan-m/ECC@4adeee6 (scripts/install-apply.js, MIT)
 */
export function applyInstallPlan(
  plan,
  {
    pkgRoot,
    pkgVersion,
    manifest,
    dryRun = false,
    skipPluginCli = false,
    skipCodesign = false,
    env = process.env,
    requireFn = null,
    spawnFn = spawnSync,
  },
) {
  const { platformKey, paths } = plan;
  const isWin = isWindowsPlatform(platformKey);

  // Pre-resolve every required native binary before touching disk (fail-fast).
  const { resolvedBins, missingBins } = resolvePlanBinaries(plan.requiredBinaries, {
    pkgRoot,
    pkgVersion,
    manifest,
    platformKey,
    env,
    requireFn,
  });

  if (missingBins.length > 0) {
    return {
      ok: false,
      dryRun,
      missingBins,
      installed: [],
      preserved: [],
      warnings: [],
      hints: [],
    };
  }

  const agyBin = !skipPluginCli ? findExecutableOnPath(['agy'], env, process.platform === 'win32') : null;
  const installed = [];
  const preserved = [];
  const warnings = [];
  const hints = [];

  if (dryRun) {
    for (const item of plan.selected) {
      installed.push({
        id: item.id,
        kind: item.kind,
        targets: item.targets,
        pluginStagingDir: item.pluginStagingDir,
        skillDirs: item.skillDestinations.map((d) => d.destDir),
        agentFiles: item.agentDestinations.map((d) => d.destPath),
        binaries: [...item.hookBinaries, ...item.cliBinaries].map((b) => ({
          name: b.name,
          source: resolvedBins.get(b.name).path,
          managedPath: b.managedPath || null,
        })),
        scriptBins: item.scriptBins.map((s) => s.name),
      });
      if (item.postInstallHint) hints.push(`[${item.id}] ${item.postInstallHint}`);
    }
    return { ok: true, dryRun: true, missingBins: [], installed, preserved, warnings, hints };
  }

  const state = loadInstalledState(paths.stateFile);
  const now = new Date().toISOString();
  let stateDirty = false;

  try {
    for (const item of plan.selected) {
      const srcModuleDir = path.join(pkgRoot, item.sourceDir);
      const prev = Object.hasOwn(state.modules, item.id) ? state.modules[item.id] : null;
      const modRecord = {
        id: item.id,
        kind: item.kind,
        version: pkgVersion,
        platform: platformKey,
        installedAt: now,
        targets: item.targets,
        primarySkill: item.primarySkill
          ? { target: item.primarySkill.target, destDir: item.primarySkill.destDir }
          : null,
        pluginStagingDir: null,
        skillDirs: [],
        agentFiles: [],
        managedBins: [],
        binLinks: [],
        pluginRegistered: false,
      };

      const copyStats = { copied: 0, preserved: [], skippedSymlinks: [] };
      let agyAttempted = false;

      if (item.kind === 'plugin' && item.pluginStagingDir) {
        assertNotSymlinkOrFileDir(paths.pluginsStagingDir);
        assertInsideRoot(paths.pluginsStagingDir, item.pluginStagingDir, { strictChild: true });
        assertNotSymlinkOrFileDir(item.pluginStagingDir);
        fs.mkdirSync(item.pluginStagingDir, { recursive: true });

        for (const rel of item.include) {
          const srcPath = path.join(srcModuleDir, rel);
          const dstPath = path.join(item.pluginStagingDir, rel);
          assertInsideRoot(item.pluginStagingDir, dstPath, { strictChild: true });
          copyTreePreservingLocal(srcPath, dstPath, copyStats);
        }

        // Stage BOTH hook binaries and plugin-owned CLI binaries (e.g. agy-wt) into
        // <pluginStagingDir>/bin/ BEFORE running `agy plugin validate/install`.
        const allPluginBins = [...item.hookBinaries, ...item.cliBinaries];
        if (allPluginBins.length > 0) {
          const pluginBinDir = path.join(item.pluginStagingDir, 'bin');
          assertNotSymlinkOrFileDir(pluginBinDir);
          fs.mkdirSync(pluginBinDir, { recursive: true });
          for (const pb of allPluginBins) {
            const srcBin = resolvedBins.get(pb.name).path;
            const dstBin = path.join(pluginBinDir, pb.fileName);
            assertInsideRoot(pluginBinDir, dstBin, { strictChild: true });
            installBinaryAtomic(srcBin, dstBin, { platformKey, skipCodesign, spawnFn });
          }
          if (isWin && item.hookBinaries.length > 0) {
            const hooksFile = path.join(item.pluginStagingDir, 'hooks.json');
            if (fs.existsSync(hooksFile)) {
              const rewritten = rewriteHooksJsonForWindows(
                fs.readFileSync(hooksFile, 'utf8'),
                item.hookBinaries.map((h) => h.name),
              );
              writeFileAtomic(hooksFile, rewritten);
            }
          }
        }

        modRecord.pluginStagingDir = item.pluginStagingDir;

        if (agyBin) {
          agyAttempted = true;
          let val;
          try {
            val = spawnCliSafe(
              agyBin,
              ['plugin', 'validate', item.pluginStagingDir, '--strict'],
              { encoding: 'utf8' },
              spawnFn,
            );
          } catch (err) {
            val = { error: err, status: null, stdout: '', stderr: '' };
          }
          if (val.error || val.status !== 0) {
            const detail = val.error ? val.error.message : `${val.stdout || ''}${val.stderr || ''}`.trim();
            warnings.push(`[${item.id}] agy plugin validate --strict failed: ${detail}`);
          } else {
            let inst;
            try {
              inst = spawnCliSafe(
                agyBin,
                ['plugin', 'install', item.pluginStagingDir],
                { encoding: 'utf8' },
                spawnFn,
              );
            } catch (err) {
              inst = { error: err, status: null, stdout: '', stderr: '' };
            }
            if (inst.error || inst.status !== 0) {
              const detail = inst.error ? inst.error.message : `${inst.stdout || ''}${inst.stderr || ''}`.trim();
              warnings.push(`[${item.id}] agy plugin install failed: ${detail}`);
            } else {
              modRecord.pluginRegistered = true;
            }
          }
        } else {
          hints.push(
            `[${item.id}] Staged plugin at ${item.pluginStagingDir}. Register with: agy plugin install "${item.pluginStagingDir}"`,
          );
        }
      }

      for (const dest of item.skillDestinations) {
        assertNotSymlinkOrFileDir(dest.rootDir);
        assertInsideRoot(dest.rootDir, dest.destDir, { strictChild: true });
        assertNotSymlinkOrFileDir(dest.destDir);
        fs.mkdirSync(dest.destDir, { recursive: true });
        for (const rel of item.include) {
          const srcPath = path.join(srcModuleDir, rel);
          const dstPath = path.join(dest.destDir, rel);
          assertInsideRoot(dest.destDir, dstPath, { strictChild: true });
          copyTreePreservingLocal(srcPath, dstPath, copyStats);
        }
        modRecord.skillDirs.push({ target: dest.target, destDir: dest.destDir });
      }

      for (const ag of item.agentDestinations) {
        assertNotSymlinkOrFileDir(ag.rootDir);
        assertInsideRoot(ag.rootDir, ag.destPath, { strictChild: true });
        const srcAgent = path.join(srcModuleDir, ag.sourceRel);
        copyFileAtomic(srcAgent, ag.destPath, { mode: 0o644 });
        modRecord.agentFiles.push({ target: ag.target, destPath: ag.destPath });
      }

      for (const cb of item.cliBinaries) {
        assertInsideRoot(cb.ownerRoot, cb.managedPath, { strictChild: true });
        // Plugin CLI binaries were already staged above before `agy plugin install`.
        if (item.kind !== 'plugin') {
          const srcBin = resolvedBins.get(cb.name).path;
          assertNotSymlinkOrFileDir(path.dirname(cb.managedPath));
          installBinaryAtomic(srcBin, cb.managedPath, { platformKey, skipCodesign, spawnFn });
        }
        modRecord.managedBins.push({
          path: cb.managedPath,
          ownerKind: item.kind === 'plugin' ? 'plugin' : cb.ownerTarget ? 'skill' : 'managed',
          target: cb.ownerTarget || null,
        });

        const links = installBinEntry(cb.managedPath, paths.binDir, cb.name, {
          platformKey,
          runtime: null,
        });
        modRecord.binLinks.push(...links);
      }

      for (const sb of item.scriptBins) {
        if (!sb.primarySkillDir) continue;
        const targetScript = path.join(sb.primarySkillDir, sb.entry);
        if (!isWin && process.platform !== 'win32') {
          try {
            fs.chmodSync(targetScript, 0o755);
          } catch {
            // ignore if target lacks chmod support
          }
        }
        const links = installBinEntry(targetScript, paths.binDir, sb.name, {
          platformKey,
          runtime: sb.runtime,
        });
        modRecord.binLinks.push(...links);
      }

      if (copyStats.preserved.length > 0) {
        preserved.push(...copyStats.preserved);
      }
      if (item.postInstallHint) {
        hints.push(`[${item.id}] ${item.postInstallHint}`);
      }

      // Merge validated previous targets/paths for incremental multi-target installs.
      if (prev && typeof prev === 'object') {
        const validPrevTargets = (Array.isArray(prev.targets) ? prev.targets : []).filter((t) =>
          SUPPORTED_TARGETS.includes(t),
        );
        modRecord.targets = [...new Set([...validPrevTargets, ...modRecord.targets])];

        const skillByDir = new Map();
        for (const sd of Array.isArray(prev.skillDirs) ? prev.skillDirs : []) {
          const trustedRoot = getTrustedSkillRoot(sd?.target, paths, env);
          if (
            isTrustedChildPath(trustedRoot, sd?.destDir, { allowLeafSymlink: false }) &&
            fs.existsSync(sd.destDir)
          ) {
            skillByDir.set(sd.destDir, { target: sd.target, destDir: sd.destDir });
          }
        }
        for (const sd of modRecord.skillDirs) {
          skillByDir.set(sd.destDir, sd);
        }
        modRecord.skillDirs = [...skillByDir.values()];

        const agentByPath = new Map();
        for (const ag of Array.isArray(prev.agentFiles) ? prev.agentFiles : []) {
          const trustedRoot = getTrustedAgentRoot(ag?.target, paths, env);
          if (
            isTrustedChildPath(trustedRoot, ag?.destPath, { allowLeafSymlink: true }) &&
            fs.existsSync(ag.destPath)
          ) {
            agentByPath.set(ag.destPath, { target: ag.target, destPath: ag.destPath });
          }
        }
        for (const ag of modRecord.agentFiles) {
          agentByPath.set(ag.destPath, ag);
        }
        modRecord.agentFiles = [...agentByPath.values()];

        // Retain only the current run's managedBins/binLinks (pruning stale cross-platform
        // or old --bin-dir paths instead of letting drift accumulate indefinitely).
        if (!modRecord.pluginStagingDir && prev.pluginStagingDir) {
          if (isTrustedChildPath(paths.pluginsStagingDir, prev.pluginStagingDir)) {
            modRecord.pluginStagingDir = prev.pluginStagingDir;
          }
        }
        if (!agyAttempted) {
          modRecord.pluginRegistered = Boolean(prev.pluginRegistered);
        }
      }

      state.modules[item.id] = modRecord;
      stateDirty = true;
      installed.push({
        id: item.id,
        kind: item.kind,
        targets: modRecord.targets,
        copiedFiles: copyStats.copied,
        preservedFiles: copyStats.preserved,
        pluginStagingDir: modRecord.pluginStagingDir,
        pluginRegistered: modRecord.pluginRegistered,
        skillDirs: modRecord.skillDirs.map((s) => s.destDir),
        agentFiles: modRecord.agentFiles.map((a) => a.destPath),
        binLinks: modRecord.binLinks,
      });
    }
  } finally {
    if (stateDirty) {
      state.updatedAt = now;
      state.lastVersion = pkgVersion;
      state.lastPlatform = platformKey;
      saveInstalledState(paths.stateFile, state);
    }
  }

  const installedAnyBin = installed.some((m) => m.binLinks.length > 0);
  if (installedAnyBin && !isDirOnPath(paths.binDir, env, isWin)) {
    hints.push(`Add '${paths.binDir}' to your PATH to invoke installed CLIs directly.`);
  }

  return {
    ok: true,
    dryRun: false,
    missingBins: [],
    installed,
    preserved,
    warnings,
    hints,
  };
}

export function runUninstall({
  paths,
  modules = [],
  all = false,
  dryRun = false,
  env = process.env,
}) {
  const state = loadInstalledState(paths.stateFile);
  const trackedIds = Object.keys(state.modules);
  const targets = all ? trackedIds : [...new Set(modules)];

  const removed = [];
  const notInstalled = [];
  const preserved = [];
  const warnings = [];
  const hints = [];
  let stateDirty = false;

  try {
    for (const id of targets) {
      if (!Object.hasOwn(state.modules, id)) {
        notInstalled.push(id);
        continue;
      }
      const rec = state.modules[id];
      const modPreserved = [];

      if (dryRun) {
        removed.push({ id, kind: rec.kind, preserved: modPreserved, partial: false });
        continue;
      }

      const remainingBinLinks = [];
      const remainingManagedBins = [];
      const remainingAgentFiles = [];
      const remainingSkillDirs = [];
      let remainingPluginDir = null;

      for (const link of Array.isArray(rec.binLinks) ? rec.binLinks : []) {
        if (!isTrustedChildPath(paths.binDir, link, { allowLeafSymlink: true })) {
          warnings.push(`[${id}] Refused to delete bin entry outside '${paths.binDir}': ${String(link)}`);
          if (typeof link === 'string' && fs.existsSync(link)) remainingBinLinks.push(link);
          continue;
        }
        try {
          fs.rmSync(link, { force: true });
        } catch (err) {
          warnings.push(`[${id}] Failed to remove bin entry '${link}': ${err.message}`);
          remainingBinLinks.push(link);
        }
      }

      for (const mb of Array.isArray(rec.managedBins) ? rec.managedBins : []) {
        const mbPath = typeof mb === 'string' ? mb : mb?.path;
        const trustedRoot = getManagedBinTrustedRoot(mb, paths, env);
        if (!trustedRoot) {
          warnings.push(`[${id}] Refused to delete untrusted managed binary path: ${String(mbPath)}`);
          continue;
        }
        try {
          fs.rmSync(mbPath, { force: true });
        } catch (err) {
          warnings.push(`[${id}] Failed to remove managed binary '${mbPath}': ${err.message}`);
          remainingManagedBins.push(mb);
        }
      }

      for (const ag of Array.isArray(rec.agentFiles) ? rec.agentFiles : []) {
        const trustedRoot = getTrustedAgentRoot(ag?.target, paths, env);
        if (!isTrustedChildPath(trustedRoot, ag?.destPath, { allowLeafSymlink: true })) {
          warnings.push(`[${id}] Refused to delete untrusted agent path: ${String(ag?.destPath)}`);
          continue;
        }
        try {
          fs.rmSync(ag.destPath, { force: true });
        } catch (err) {
          warnings.push(`[${id}] Failed to remove agent file '${ag.destPath}': ${err.message}`);
          remainingAgentFiles.push(ag);
        }
      }

      for (const sd of Array.isArray(rec.skillDirs) ? rec.skillDirs : []) {
        const trustedRoot = getTrustedSkillRoot(sd?.target, paths, env);
        if (!isTrustedChildPath(trustedRoot, sd?.destDir, { allowLeafSymlink: true })) {
          warnings.push(`[${id}] Refused to delete untrusted skill dir: ${String(sd?.destDir)}`);
          continue;
        }
        try {
          const r = removeDirPreservingLocal(sd.destDir, trustedRoot);
          modPreserved.push(...r.preserved);
        } catch (err) {
          warnings.push(`[${id}] Failed to remove skill dir '${sd.destDir}': ${err.message}`);
          remainingSkillDirs.push(sd);
        }
      }

      if (rec.pluginStagingDir) {
        if (!isTrustedChildPath(paths.pluginsStagingDir, rec.pluginStagingDir, { allowLeafSymlink: true })) {
          warnings.push(`[${id}] Refused to delete untrusted plugin dir: ${String(rec.pluginStagingDir)}`);
        } else {
          try {
            const r = removeDirPreservingLocal(rec.pluginStagingDir, paths.pluginsStagingDir);
            modPreserved.push(...r.preserved);
            if (rec.pluginRegistered) {
              hints.push(`[${id}] If still registered in agy, remove it via: agy plugin uninstall ${id}`);
            }
          } catch (err) {
            warnings.push(`[${id}] Failed to remove plugin dir '${rec.pluginStagingDir}': ${err.message}`);
            remainingPluginDir = rec.pluginStagingDir;
          }
        }
      }

      const hasRemaining =
        remainingBinLinks.length > 0 ||
        remainingManagedBins.length > 0 ||
        remainingAgentFiles.length > 0 ||
        remainingSkillDirs.length > 0 ||
        Boolean(remainingPluginDir);

      if (hasRemaining) {
        const nextPrimary =
          (rec.primarySkill?.destDir
            ? remainingSkillDirs.find((s) => s?.destDir === rec.primarySkill.destDir)
            : null) ||
          remainingSkillDirs[0] ||
          null;
        state.modules[id] = {
          ...rec,
          primarySkill: nextPrimary
            ? { target: nextPrimary.target, destDir: nextPrimary.destDir }
            : null,
          binLinks: remainingBinLinks,
          managedBins: remainingManagedBins,
          agentFiles: remainingAgentFiles,
          skillDirs: remainingSkillDirs,
          pluginStagingDir: remainingPluginDir,
          pluginRegistered: remainingPluginDir ? Boolean(rec.pluginRegistered) : false,
        };
      } else {
        delete state.modules[id];
      }
      stateDirty = true;

      preserved.push(...modPreserved);
      removed.push({ id, kind: rec.kind, preserved: modPreserved, partial: hasRemaining });
    }
  } finally {
    if (!dryRun && stateDirty) {
      state.updatedAt = new Date().toISOString();
      saveInstalledState(paths.stateFile, state);
    }
  }

  return {
    ok: warnings.length === 0,
    dryRun,
    removed,
    notInstalled,
    preserved,
    warnings,
    hints,
  };
}

export function runDoctor({
  pkgRoot,
  pkgVersion,
  manifest,
  platformKey,
  paths,
  env = process.env,
  requireFn = null,
}) {
  const isWin = isWindowsPlatform(platformKey);
  const hostIsWin = process.platform === 'win32';
  const nodeMajor = Number(process.versions.node.split('.')[0]);
  const platMeta = getPlatformMeta(manifest, platformKey);
  const platInfo = inspectPlatformPackage(manifest, pkgRoot, platformKey, {
    expectedVersion: pkgVersion,
    requireFn,
  });

  const binaries = {};
  let supportedCount = 0;
  let resolvedCount = 0;
  for (const [name, meta] of Object.entries(manifest.binaries)) {
    const supported = meta.platforms.includes(platformKey);
    if (supported) supportedCount += 1;
    const res = resolveBinaryPath(name, {
      pkgRoot,
      pkgVersion,
      manifest,
      platformKey,
      env,
      requireFn,
    });
    if (res.ok) resolvedCount += 1;
    binaries[name] = {
      supported,
      ok: res.ok,
      source: res.ok ? res.source : null,
      path: res.ok ? res.path : null,
      reason: res.ok ? null : res.reason,
    };
  }

  const tools = {
    agy: findExecutableOnPath(['agy'], env, hostIsWin),
    git: findExecutableOnPath(['git'], env, hostIsWin),
    python: findExecutableOnPath(hostIsWin ? ['py', 'python', 'python3'] : ['python3', 'python'], env, hostIsWin),
    codesign: process.platform === 'darwin'
      ? (fs.existsSync('/usr/bin/codesign') ? '/usr/bin/codesign' : null)
      : null,
  };

  const state = loadInstalledState(paths.stateFile);
  const stateDrift = [];
  for (const [id, rec] of Object.entries(state.modules)) {
    for (const sd of Array.isArray(rec.skillDirs) ? rec.skillDirs : []) {
      if (sd?.destDir && !fs.existsSync(sd.destDir)) {
        stateDrift.push({ id, missing: sd.destDir });
      }
    }
    for (const ag of Array.isArray(rec.agentFiles) ? rec.agentFiles : []) {
      if (ag?.destPath && !fs.existsSync(ag.destPath)) {
        stateDrift.push({ id, missing: ag.destPath });
      }
    }
    if (rec.pluginStagingDir && !fs.existsSync(rec.pluginStagingDir)) {
      stateDrift.push({ id, missing: rec.pluginStagingDir });
    }
    for (const mb of Array.isArray(rec.managedBins) ? rec.managedBins : []) {
      const p = typeof mb === 'string' ? mb : mb?.path;
      if (p && !fs.existsSync(p)) {
        stateDrift.push({ id, missing: p });
      }
    }
    for (const link of Array.isArray(rec.binLinks) ? rec.binLinks : []) {
      if (!fs.existsSync(link)) {
        stateDrift.push({ id, missing: link });
      }
    }
  }

  return {
    ok:
      nodeMajor >= 18 &&
      Boolean(platMeta) &&
      resolvedCount === supportedCount &&
      stateDrift.length === 0,
    version: pkgVersion,
    node: process.versions.node,
    platformKey,
    platformSupported: Boolean(platMeta),
    platformPackage: platMeta
      ? {
          name: platMeta.packageName,
          installed: platInfo.status === 'ok',
          status: platInfo.status,
          version: platInfo.version,
          dir: platInfo.dir,
        }
      : null,
    paths: {
      dataDir: paths.dataDir,
      binDir: paths.binDir,
      binDirOnPath: isDirOnPath(paths.binDir, env, isWin),
      stateFile: paths.stateFile,
    },
    binariesSummary: {
      total: Object.keys(manifest.binaries).length,
      supported: supportedCount,
      resolved: resolvedCount,
    },
    binaries,
    tools,
    installedCount: Object.keys(state.modules).length,
    stateDrift,
  };
}
