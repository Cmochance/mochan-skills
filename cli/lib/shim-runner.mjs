import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { DEFAULT_PKG_ROOT, loadManifest, loadPackageMeta, SUPPORTED_TARGETS } from './manifest.mjs';
import { getPlatformKey, getTargetDirs, resolveBinaryPath, resolvePaths } from './platform.mjs';
import { assertInsideRoot } from './fs-safe.mjs';
import { loadInstalledState } from './installer.mjs';

function getTrustedInstalledSkillDir(rec, paths, env) {
  const skillList = Array.isArray(rec?.skillDirs) ? rec.skillDirs : [];
  const preferred = rec?.primarySkill?.destDir
    ? skillList.find((s) => s?.destDir === rec.primarySkill.destDir)
    : null;
  const candidates = preferred
    ? [preferred, ...skillList.filter((s) => s !== preferred)]
    : skillList;
  for (const cand of candidates) {
    if (!cand?.target || !SUPPORTED_TARGETS.includes(cand.target) || !cand.destDir) continue;
    const root = getTargetDirs(cand.target, paths.homeDir, env, {
      isolatedHome: Boolean(paths.isolatedHome),
    }).skillsDir;
    try {
      assertInsideRoot(root, cand.destDir, { strictChild: true });
      const st = fs.lstatSync(cand.destDir);
      if (!st.isSymbolicLink() && st.isDirectory() && fs.existsSync(path.join(cand.destDir, 'SKILL.md'))) {
        return cand.destDir;
      }
    } catch {
      // ignore untrusted path
    }
  }
  return null;
}

const STATE_ENV_BINS = new Map([
  ['agy-wt', 'AGY_WORKTREE_PLUGIN_ROOT'],
  ['agy-statusline', 'AGY_STATUSLINE_SKILL_ROOT'],
  ['ecc-ref', 'ECC_REF_CONFIG'],
  ['ui-atlas', 'UI_ATLAS_SKILL_ROOT'],
  ['app-pitfalls', 'APP_PITFALLS_SKILL_ROOT'],
]);

function buildChildEnv(binName, { platformKey, env }) {
  const nextEnv = { ...env };
  const targetEnvVar = STATE_ENV_BINS.get(binName);
  if (!targetEnvVar || nextEnv[targetEnvVar]) {
    return nextEnv;
  }

  const paths = resolvePaths({ platformKey, env });
  let state;
  try {
    state = loadInstalledState(paths.stateFile);
  } catch (err) {
    // Native shims are read-only (never write installed.json): warn and fall back so a
    // corrupt state file does not crash tool invocations with an unhandled stack trace.
    console.error(`WARN: ${err.message} Continuing without installed skill paths.`);
    state = { schemaVersion: 1, modules: Object.create(null) };
  }

  if (binName === 'agy-wt') {
    const rec = Object.hasOwn(state.modules, 'agy-worktree') ? state.modules['agy-worktree'] : null;
    if (rec?.pluginStagingDir) {
      try {
        assertInsideRoot(paths.pluginsStagingDir, rec.pluginStagingDir, { strictChild: true });
        const st = fs.lstatSync(rec.pluginStagingDir);
        if (!st.isSymbolicLink() && st.isDirectory()) {
          nextEnv.AGY_WORKTREE_PLUGIN_ROOT = rec.pluginStagingDir;
        }
      } catch {
        // ignore untrusted path
      }
    }
  } else if (binName === 'agy-statusline') {
    const rec = Object.hasOwn(state.modules, 'agy-statusline') ? state.modules['agy-statusline'] : null;
    const primary = getTrustedInstalledSkillDir(rec, paths, env);
    if (primary) {
      nextEnv.AGY_STATUSLINE_SKILL_ROOT = primary;
    }
  } else if (binName === 'ecc-ref') {
    const rec = Object.hasOwn(state.modules, 'ecc-ref') ? state.modules['ecc-ref'] : null;
    const primary = getTrustedInstalledSkillDir(rec, paths, env);
    if (primary) {
      const localCfg = path.join(primary, 'config.local.json');
      const exampleCfg = path.join(primary, 'config.example.json');
      if (fs.existsSync(localCfg)) nextEnv.ECC_REF_CONFIG = localCfg;
      else if (fs.existsSync(exampleCfg)) nextEnv.ECC_REF_CONFIG = exampleCfg;
    }
  } else if (binName === 'ui-atlas') {
    const rec = Object.hasOwn(state.modules, 'ui-atlas') ? state.modules['ui-atlas'] : null;
    const primary = getTrustedInstalledSkillDir(rec, paths, env);
    if (primary) {
      nextEnv.UI_ATLAS_SKILL_ROOT = primary;
    } else {
      const bundled = path.join(DEFAULT_PKG_ROOT, 'ui-atlas');
      if (fs.existsSync(path.join(bundled, 'SKILL.md'))) {
        nextEnv.UI_ATLAS_SKILL_ROOT = bundled;
      }
    }
  } else if (binName === 'app-pitfalls') {
    const rec = Object.hasOwn(state.modules, 'app-pitfalls') ? state.modules['app-pitfalls'] : null;
    const primary = getTrustedInstalledSkillDir(rec, paths, env);
    if (primary) {
      nextEnv.APP_PITFALLS_SKILL_ROOT = primary;
    } else {
      const bundled = path.join(DEFAULT_PKG_ROOT, 'app-pitfalls');
      if (fs.existsSync(path.join(bundled, 'SKILL.md'))) {
        nextEnv.APP_PITFALLS_SKILL_ROOT = bundled;
      }
    }
  }

  return nextEnv;
}

export function runNativeShim(binName, { args = process.argv.slice(2), env = process.env } = {}) {
  let manifest;
  let pkg;
  try {
    manifest = loadManifest(DEFAULT_PKG_ROOT);
    pkg = loadPackageMeta(DEFAULT_PKG_ROOT);
  } catch (err) {
    console.error(`ERROR: Failed to load @cmochance/mochan-skills manifest: ${err.message}`);
    process.exit(1);
  }

  const platformKey = getPlatformKey(env, process);
  const resolved = resolveBinaryPath(binName, {
    pkgRoot: DEFAULT_PKG_ROOT,
    pkgVersion: pkg.version,
    manifest,
    platformKey,
    env,
    requireExec: true,
  });

  if (!resolved.ok) {
    console.error(`ERROR: ${resolved.message}`);
    process.exit(resolved.reason === 'unsupported-platform' ? 2 : 1);
  }

  const childEnv = buildChildEnv(binName, { platformKey, env });
  const child = spawnSync(resolved.path, args, {
    stdio: 'inherit',
    env: childEnv,
  });

  if (child.error) {
    console.error(`ERROR: Failed to launch '${resolved.path}': ${child.error.message}`);
    process.exit(1);
  }

  if (child.signal) {
    try {
      process.kill(process.pid, child.signal);
    } catch {
      process.exit(128);
    }
    return;
  }

  process.exit(child.status ?? 1);
}
