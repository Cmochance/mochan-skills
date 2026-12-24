import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

import { loadManifest, loadPackageMeta } from '../cli/lib/manifest.mjs';
import { resolvePaths } from '../cli/lib/platform.mjs';
import { buildInstallPlan } from '../cli/lib/planner.mjs';
import { applyInstallPlan, saveInstalledState } from '../cli/lib/installer.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

function makeTempDir() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'app-pitfalls-cli-test-'));
}

function createFakeBinDir(dir, names) {
  fs.mkdirSync(dir, { recursive: true });
  for (const name of names) {
    const file = path.join(dir, name);
    fs.writeFileSync(
      file,
      `#!/bin/sh\nprintf "SKILL_ROOT=%s\\nPITFALLS_ROOT=%s\\n" "\${APP_PITFALLS_SKILL_ROOT-__UNSET__}" "\${APP_PITFALLS_ROOT-__UNSET__}"\n`,
      'utf8',
    );
    if (process.platform !== 'win32') {
      fs.chmodSync(file, 0o755);
    }
  }
}

test('app-pitfalls manifest entry, five-platform binary, profiles, and package bin are registered', () => {
  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);

  const bin = manifest.binaries['app-pitfalls'];
  assert.ok(bin, 'manifest.binaries must contain app-pitfalls');
  assert.equal(bin.module, 'app-pitfalls');
  assert.equal(bin.manifestPath, 'app-pitfalls/rust/Cargo.toml');
  assert.equal(bin.kind, 'cli');
  assert.equal(bin.globalBin, true);
  assert.deepEqual(bin.platforms, [
    'darwin-arm64',
    'darwin-x64',
    'linux-x64',
    'linux-arm64',
    'win32-x64',
  ]);

  assert.ok(manifest.profiles.portable.includes('app-pitfalls'));
  assert.ok(manifest.profiles.cli.includes('app-pitfalls'));
  assert.ok(manifest.profiles.all.includes('app-pitfalls'));

  const mod = manifest.modules.find((m) => m.id === 'app-pitfalls');
  assert.ok(mod, 'manifest.modules must contain app-pitfalls');
  assert.equal(mod.kind, 'cli-skill');
  assert.equal(mod.category, 'memory');
  assert.equal(mod.skillName, 'app-pitfalls');
  assert.deepEqual(mod.include, [
    'SKILL.md',
    'config.example.json',
    'NOTICE',
    'resources/llms.txt',
    'resources/index.json',
  ]);

  assert.equal(pkg.bin['app-pitfalls'], './cli/shims/app-pitfalls.mjs');
  const shimPath = path.join(REPO_ROOT, 'cli', 'shims', 'app-pitfalls.mjs');
  assert.equal(fs.existsSync(shimPath), true);
  if (process.platform !== 'win32') {
    assert.notEqual(fs.statSync(shimPath).mode & 0o111, 0);
  }
});

test('app-pitfalls install copies bundled resources + binary and excludes rust/ source', () => {
  const manifest = loadManifest(REPO_ROOT);
  const pkg = loadPackageMeta(REPO_ROOT);
  const tmp = makeTempDir();
  try {
    const home = path.join(tmp, 'home');
    const fakeBins = path.join(tmp, 'bins');
    createFakeBinDir(fakeBins, ['app-pitfalls']);
    const env = { MOCHAN_SKILLS_BIN_DIR: fakeBins };
    const paths = resolvePaths({ homeDir: home, platformKey: 'linux-x64', env });

    const plan = buildInstallPlan(manifest, {
      modules: ['app-pitfalls'],
      targets: ['agy'],
      platformKey: 'linux-x64',
      paths,
      env,
    });
    assert.equal(plan.ok, true);
    const res = applyInstallPlan(plan, {
      pkgRoot: REPO_ROOT,
      pkgVersion: pkg.version,
      manifest,
      skipPluginCli: true,
      env,
    });
    assert.equal(res.ok, true);

    const skillDir = path.join(home, '.gemini', 'config', 'skills', 'app-pitfalls');
    assert.ok(fs.existsSync(path.join(skillDir, 'SKILL.md')));
    assert.ok(fs.existsSync(path.join(skillDir, 'config.example.json')));
    assert.ok(fs.existsSync(path.join(skillDir, 'NOTICE')));
    assert.ok(fs.existsSync(path.join(skillDir, 'resources', 'llms.txt')));
    assert.ok(fs.existsSync(path.join(skillDir, 'resources', 'index.json')));
    assert.ok(fs.existsSync(path.join(skillDir, 'bin', 'app-pitfalls')));
    assert.equal(fs.existsSync(path.join(skillDir, 'rust')), false);
    if (process.platform !== 'win32') {
      assert.equal(
        fs.readlinkSync(path.join(paths.binDir, 'app-pitfalls')),
        path.join(skillDir, 'bin', 'app-pitfalls'),
      );
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('app-pitfalls shim handles three-state APP_PITFALLS_SKILL_ROOT injection', () => {
  if (process.platform === 'win32') return;
  const tmp = makeTempDir();
  try {
    const platBinDir = path.join(tmp, 'plat-bins');
    createFakeBinDir(platBinDir, ['app-pitfalls']);
    const shimPath = path.join(REPO_ROOT, 'cli', 'shims', 'app-pitfalls.mjs');
    const cleanHome = path.join(tmp, 'isolated-home');
    fs.mkdirSync(cleanHome, { recursive: true });

    const baseEnv = { ...process.env };
    delete baseEnv.MOCHAN_SKILLS_HOME;
    delete baseEnv.APP_PITFALLS_ROOT;
    delete baseEnv.APP_PITFALLS_SKILL_ROOT;
    delete baseEnv.APP_PITFALLS_CONFIG;

    // 1. Fresh global install (no installed.json entry): falls back to bundled app-pitfalls/
    const runBundled = spawnSync(process.execPath, [shimPath, 'status'], {
      encoding: 'utf8',
      env: {
        ...baseEnv,
        HOME: cleanHome,
        MOCHAN_SKILLS_TEST_HOME: cleanHome,
        MOCHAN_SKILLS_PLATFORM: 'linux-x64',
        MOCHAN_SKILLS_BIN_DIR: platBinDir,
      },
    });
    assert.equal(runBundled.status, 0, runBundled.stderr);
    assert.equal(
      runBundled.stdout.trim(),
      `SKILL_ROOT=${path.join(REPO_ROOT, 'app-pitfalls')}\nPITFALLS_ROOT=__UNSET__`,
    );

    // 2. Installed trusted skill dir takes precedence over bundled fallback
    const installedSkillDir = path.join(cleanHome, '.gemini', 'config', 'skills', 'app-pitfalls');
    fs.mkdirSync(installedSkillDir, { recursive: true });
    fs.writeFileSync(
      path.join(installedSkillDir, 'SKILL.md'),
      '---\nname: app-pitfalls\ndescription: x\n---\n',
    );
    const paths = resolvePaths({ homeDir: cleanHome, platformKey: 'linux-x64', env: {} });
    saveInstalledState(paths.stateFile, {
      modules: {
        'app-pitfalls': {
          id: 'app-pitfalls',
          kind: 'cli-skill',
          targets: ['agy'],
          primarySkill: { target: 'agy', destDir: installedSkillDir },
          skillDirs: [{ target: 'agy', destDir: installedSkillDir }],
        },
      },
    });

    const runInstalled = spawnSync(process.execPath, [shimPath, 'status'], {
      encoding: 'utf8',
      env: {
        ...baseEnv,
        HOME: cleanHome,
        MOCHAN_SKILLS_TEST_HOME: cleanHome,
        MOCHAN_SKILLS_PLATFORM: 'linux-x64',
        MOCHAN_SKILLS_BIN_DIR: platBinDir,
      },
    });
    assert.equal(runInstalled.status, 0, runInstalled.stderr);
    assert.equal(
      runInstalled.stdout.trim(),
      `SKILL_ROOT=${installedSkillDir}\nPITFALLS_ROOT=__UNSET__`,
    );

    // 3. Explicit caller APP_PITFALLS_SKILL_ROOT is preserved unchanged
    const explicitDir = path.join(tmp, 'explicit-skill-root');
    fs.mkdirSync(explicitDir, { recursive: true });
    const runExplicit = spawnSync(process.execPath, [shimPath, 'status'], {
      encoding: 'utf8',
      env: {
        ...baseEnv,
        HOME: cleanHome,
        MOCHAN_SKILLS_TEST_HOME: cleanHome,
        MOCHAN_SKILLS_PLATFORM: 'linux-x64',
        MOCHAN_SKILLS_BIN_DIR: platBinDir,
        APP_PITFALLS_SKILL_ROOT: explicitDir,
      },
    });
    assert.equal(runExplicit.status, 0, runExplicit.stderr);
    assert.equal(
      runExplicit.stdout.trim(),
      `SKILL_ROOT=${explicitDir}\nPITFALLS_ROOT=__UNSET__`,
    );
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
