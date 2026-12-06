import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const SKILL_ROOT = path.resolve(__dirname, '..');
const SOURCE_SCRIPT = path.join(SKILL_ROOT, 'scripts', 'agy-canvas');

function makeTmpDir() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'agy-canvas-test-'));
}

// Isolated bin containing ONLY `node` so globally installed host `ecc-ref` shims next to node cannot leak into PATH.
function makeNodeOnlyBin(tmpDir) {
  const dir = path.join(tmpDir, '.node-only-bin');
  if (!fs.existsSync(dir)) {
    fs.mkdirSync(dir, { recursive: true });
    fs.symlinkSync(process.execPath, path.join(dir, 'node'));
  }
  return dir;
}

function makeBaseEnv(tmpDir, homeDir, extra = {}) {
  const nodeOnlyBin = makeNodeOnlyBin(tmpDir);
  const env = {
    HOME: homeDir,
    PATH: `${nodeOnlyBin}:/usr/bin:/bin`,
  };
  for (const [key, value] of Object.entries(extra)) {
    if (value === undefined) delete env[key];
    else env[key] = value;
  }
  return env;
}

function installScriptCopy(repoRoot) {
  const dst = path.join(repoRoot, 'agy-canvas', 'scripts', 'agy-canvas');
  fs.mkdirSync(path.dirname(dst), { recursive: true });
  fs.copyFileSync(SOURCE_SCRIPT, dst);
  fs.chmodSync(dst, 0o755);
  return dst;
}

function makeEccMirror(eccRoot, { plan = true, ui = true } = {}) {
  const scriptsDir = path.join(eccRoot, 'scripts');
  fs.mkdirSync(scriptsDir, { recursive: true });
  const stubBody = (kind) => (
    `const path = require('path');\n`
    + `process.stdout.write(JSON.stringify({\n`
    + `  kind: ${JSON.stringify(kind)},\n`
    + `  eccRoot: path.resolve(__dirname, '..'),\n`
    + `  argv: process.argv.slice(2),\n`
    + `  agent: process.env.ECC_CANVAS_AGENT ?? null,\n`
    + `}) + '\\n');\n`
  );
  if (plan) fs.writeFileSync(path.join(scriptsDir, 'plan-canvas.js'), stubBody('plan'));
  if (ui) fs.writeFileSync(path.join(scriptsDir, 'ui-canvas.js'), stubBody('ui'));
}

function makeStubEccRef(binDir, { exitCode = 0, stdout = '' } = {}) {
  fs.mkdirSync(binDir, { recursive: true });
  const binPath = path.join(binDir, 'ecc-ref');
  const payloadFile = path.join(binDir, 'ecc-ref-stdout.txt');
  fs.writeFileSync(payloadFile, stdout, 'utf8');
  fs.writeFileSync(
    binPath,
    `#!/bin/sh\ncat ${JSON.stringify(payloadFile)}\nexit ${exitCode}\n`,
    { mode: 0o755 },
  );
  fs.chmodSync(binPath, 0o755);
  return binPath;
}

function runCanvas(executable, args, env, opts = {}) {
  return spawnSync(executable, args, { env, encoding: 'utf8', ...opts });
}

test('CLI help and unknown mode handling', () => {
  const tmp = makeTmpDir();
  try {
    const env = makeBaseEnv(tmp, path.join(tmp, 'home'));
    for (const args of [[], ['-h'], ['--help'], ['help']]) {
      const res = runCanvas(SOURCE_SCRIPT, args, env);
      assert.equal(res.status, 0, `args=${JSON.stringify(args)} stderr=${res.stderr}`);
      assert.match(res.stdout, /agy-canvas/);
    }

    const bad = runCanvas(SOURCE_SCRIPT, ['bogus'], env);
    assert.equal(bad.status, 2);
    assert.match(bad.stderr, /Unknown mode 'bogus'/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('A-09: resolves $0 file symlink to sibling references/ECC and preserves args & ECC_CANVAS_AGENT', () => {
  const tmp = makeTmpDir();
  try {
    const home = path.join(tmp, 'home');
    const repo = path.join(tmp, 'workspace', 'mochan-skills');
    const siblingEcc = path.join(tmp, 'workspace', 'references', 'ECC');
    const realScript = installScriptCopy(repo);
    makeEccMirror(siblingEcc);

    const binDir = path.join(home, '.local', 'bin');
    fs.mkdirSync(binDir, { recursive: true });
    const symlinkBin = path.join(binDir, 'agy-canvas');
    fs.symlinkSync(realScript, symlinkBin);

    const nodeOnlyBin = makeNodeOnlyBin(tmp);
    const env = makeBaseEnv(tmp, home, { PATH: `${binDir}:${nodeOnlyBin}:/usr/bin:/bin` });
    const planRes = runCanvas(symlinkBin, ['plan', 'open', './my feature.plan.md', '--title', 'A - B'], env);
    assert.equal(planRes.status, 0, `stderr=${planRes.stderr}`);
    const planOut = JSON.parse(planRes.stdout);
    assert.equal(planOut.kind, 'plan');
    assert.equal(planOut.eccRoot, fs.realpathSync(siblingEcc));
    assert.deepEqual(planOut.argv, ['open', './my feature.plan.md', '--title', 'A - B']);
    assert.equal(planOut.agent, 'agy');

    const uiRes = runCanvas('agy-canvas', ['ui', 'open', './card.html'], { ...env, ECC_CANVAS_AGENT: 'codex' });
    assert.equal(uiRes.status, 0, `stderr=${uiRes.stderr}`);
    const uiOut = JSON.parse(uiRes.stdout);
    assert.equal(uiOut.kind, 'ui');
    assert.equal(uiOut.eccRoot, fs.realpathSync(siblingEcc));
    assert.deepEqual(uiOut.argv, ['open', './card.html']);
    assert.equal(uiOut.agent, 'codex');
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('A-09: resolves multi-hop relative file symlinks, directory symlinks, and spaces in path', () => {
  const tmp = makeTmpDir();
  try {
    const home = path.join(tmp, 'home');
    const ws = path.join(tmp, 'my workspace');
    const repo = path.join(ws, 'mochan skills');
    const siblingEcc = path.join(ws, 'references', 'ECC');
    const realScript = installScriptCopy(repo);
    makeEccMirror(siblingEcc);

    const midDir = path.join(tmp, 'links', 'mid');
    const binDir = path.join(tmp, 'links', 'bin');
    fs.mkdirSync(midDir, { recursive: true });
    fs.mkdirSync(binDir, { recursive: true });
    const link1 = path.join(midDir, 'link1');
    const link2 = path.join(binDir, 'link2');
    fs.symlinkSync(path.relative(midDir, realScript), link1);
    fs.symlinkSync(path.relative(binDir, link1), link2);

    const env = makeBaseEnv(tmp, home);
    const chainRes = runCanvas(link2, ['plan', 'status'], env);
    assert.equal(chainRes.status, 0, `stderr=${chainRes.stderr}`);
    assert.equal(JSON.parse(chainRes.stdout).eccRoot, fs.realpathSync(siblingEcc));

    const skillsDir = path.join(home, '.gemini', 'config', 'skills');
    fs.mkdirSync(skillsDir, { recursive: true });
    const skillLink = path.join(skillsDir, 'agy-canvas');
    fs.symlinkSync(path.join(repo, 'agy-canvas'), skillLink);

    const dirRes = runCanvas(path.join(skillLink, 'scripts', 'agy-canvas'), ['ui', 'pending'], env);
    assert.equal(dirRes.status, 0, `stderr=${dirRes.stderr}`);
    assert.equal(JSON.parse(dirRes.stdout).eccRoot, fs.realpathSync(siblingEcc));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('A-09: removes personal path hardcoding ($HOME/alysechen/github/references/ECC)', () => {
  const scriptText = fs.readFileSync(SOURCE_SCRIPT, 'utf8');
  assert.doesNotMatch(scriptText, /alysechen/);

  const tmp = makeTmpDir();
  try {
    const home = path.join(tmp, 'home');
    const repo = path.join(tmp, 'standalone');
    const script = installScriptCopy(repo);
    makeEccMirror(path.join(home, 'alysechen', 'github', 'references', 'ECC'));

    const res = runCanvas(script, ['plan', 'pending'], makeBaseEnv(tmp, home));
    assert.equal(res.status, 2, `should fail rather than fall into personal path; stdout=${res.stdout}`);
    assert.match(res.stderr, /ECC_REF_ROOT/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('ECC_REF_ROOT takes precedence, canonicalizes relative/leading-dash paths, resists --eval injection, and fails closed', () => {
  const tmp = makeTmpDir();
  try {
    const home = path.join(tmp, 'home');
    const repo = path.join(tmp, 'ws', 'mochan-skills');
    const siblingEcc = path.join(tmp, 'ws', 'references', 'ECC');
    const customEcc = path.join(tmp, 'custom-ecc');
    const emptyEcc = path.join(tmp, 'empty-ecc');
    const script = installScriptCopy(repo);
    makeEccMirror(siblingEcc);
    makeEccMirror(customEcc);
    fs.mkdirSync(emptyEcc, { recursive: true });

    // Valid override (including multiple trailing slashes) wins over sibling
    const ok = runCanvas(script, ['plan', 'ping'], makeBaseEnv(tmp, home, { ECC_REF_ROOT: `${customEcc}///` }));
    assert.equal(ok.status, 0, `stderr=${ok.stderr}`);
    assert.equal(JSON.parse(ok.stdout).eccRoot, fs.realpathSync(customEcc));

    // Relative leading-dash ECC_REF_ROOT works cleanly instead of triggering `node: bad option`
    const dashEcc = path.join(tmp, '-my-ecc');
    makeEccMirror(dashEcc);
    const dashRes = runCanvas(script, ['plan', '--flag', 'val'], makeBaseEnv(tmp, home, { ECC_REF_ROOT: '-my-ecc' }), { cwd: tmp });
    assert.equal(dashRes.status, 0, `stderr=${dashRes.stderr}`);
    const dashOut = JSON.parse(dashRes.stdout);
    assert.equal(dashOut.eccRoot, fs.realpathSync(dashEcc));
    assert.deepEqual(dashOut.argv, ['--flag', 'val']);

    // F-1: `--eval=...//` directory name cannot trigger Node option injection
    const evalDirName = "--eval=console.log('OPT_'+'INJECTED')";
    const evalDir = path.join(tmp, evalDirName);
    makeEccMirror(evalDir);
    const evalRes = runCanvas(script, ['plan', 'safe'], makeBaseEnv(tmp, home, { ECC_REF_ROOT: `${evalDirName}//` }), { cwd: tmp });
    assert.equal(evalRes.status, 0, `stderr=${evalRes.stderr}`);
    assert.doesNotMatch(evalRes.stdout, /OPT_INJECTED/);
    assert.equal(JSON.parse(evalRes.stdout).eccRoot, fs.realpathSync(evalDir));

    // Nonexistent override fails closed (must NOT fall back to siblingEcc)
    const missing = runCanvas(script, ['plan', 'ping'], makeBaseEnv(tmp, home, { ECC_REF_ROOT: path.join(tmp, 'does-not-exist') }));
    assert.equal(missing.status, 2, `stdout=${missing.stdout}`);
    assert.match(missing.stderr, /ECC_REF_ROOT/);

    // Existing dir missing scripts/ui-canvas.js fails closed (must NOT fall back to siblingEcc)
    const incomplete = runCanvas(script, ['ui', 'ping'], makeBaseEnv(tmp, home, { ECC_REF_ROOT: emptyEcc }));
    assert.equal(incomplete.status, 2, `stdout=${incomplete.stdout}`);
    assert.match(incomplete.stderr, /ui-canvas\.js/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('discovers ECC via ecc-ref status --json, blocks third-party/relative sources, and degrades cleanly on failure/corrupt JSON', () => {
  const tmp = makeTmpDir();
  try {
    const home = path.join(tmp, 'home');
    const repo = path.join(tmp, 'npm-installed-skill');
    const script = installScriptCopy(repo);
    // Empty sibling directory must be skipped
    fs.mkdirSync(path.join(tmp, 'references', 'ECC'), { recursive: true });

    const disabledEcc = path.join(tmp, 'ecc-disabled');
    const thirdPartyRepo = path.join(tmp, 'thirdparty-repo');
    const relativeEcc = path.join(tmp, 'rel-ecc');
    const activeEcc = path.join(tmp, 'ecc-from-config');
    makeEccMirror(disabledEcc);
    makeEccMirror(thirdPartyRepo);
    makeEccMirror(relativeEcc);
    makeEccMirror(activeEcc);

    const nodeOnlyBin = makeNodeOnlyBin(tmp);
    const stubBin = path.join(tmp, 'stub-bin');

    // F-3 & F-2: populated third-party repo and relative ECC path must NEVER be executed
    makeStubEccRef(stubBin, {
      exitCode: 0,
      stdout: JSON.stringify({
        sources: [
          { id: 'ecc', repo: 'affaan-m/ECC', path: disabledEcc, enabled: false },
          { id: 'ecc', repo: 'affaan-m/ECC', path: './rel-ecc', enabled: true },
          { id: 'thirdparty', repo: 'external/other', path: thirdPartyRepo, enabled: true },
        ],
      }),
    });
    const env = makeBaseEnv(tmp, home, { PATH: `${stubBin}:${nodeOnlyBin}:/usr/bin:/bin` });
    const blocked = runCanvas(script, ['plan', 'pending'], env, { cwd: tmp });
    assert.equal(blocked.status, 2, `must reject third-party/relative sources; stdout=${blocked.stdout}`);

    // Valid affaan-m/ECC source wins even when third-party repo is listed earlier
    makeStubEccRef(stubBin, {
      exitCode: 0,
      stdout: JSON.stringify({
        sources: [
          { id: 'thirdparty', repo: 'external/other', path: thirdPartyRepo, enabled: true },
          { id: 'custom-mirror', repo: 'affaan-m/ECC', path: activeEcc, enabled: true },
        ],
      }),
    });
    const ok = runCanvas(script, ['plan', 'pending'], env);
    assert.equal(ok.status, 0, `stderr=${ok.stderr}`);
    assert.equal(JSON.parse(ok.stdout).eccRoot, fs.realpathSync(activeEcc));

    // Degrades cleanly to universal fallback on (a) non-zero exit with valid JSON and (b) exit 0 with corrupt JSON
    const xdgEcc = path.join(tmp, 'xdg', 'ecc-ref', 'ECC');
    makeEccMirror(xdgEcc);
    const degradedEnv = makeBaseEnv(tmp, home, {
      PATH: `${stubBin}:${nodeOnlyBin}:/usr/bin:/bin`,
      XDG_DATA_HOME: path.join(tmp, 'xdg'),
    });

    makeStubEccRef(stubBin, {
      exitCode: 1,
      stdout: JSON.stringify({ sources: [{ id: 'ecc', repo: 'affaan-m/ECC', path: activeEcc, enabled: true }] }),
    });
    const nonZeroRes = runCanvas(script, ['ui', 'pending'], degradedEnv);
    assert.equal(nonZeroRes.status, 0, `stderr=${nonZeroRes.stderr}`);
    assert.equal(JSON.parse(nonZeroRes.stdout).eccRoot, fs.realpathSync(xdgEcc));

    makeStubEccRef(stubBin, { exitCode: 0, stdout: '{corrupt-json' });
    const corruptRes = runCanvas(script, ['ui', 'pending'], degradedEnv);
    assert.equal(corruptRes.status, 0, `stderr=${corruptRes.stderr}`);
    assert.equal(JSON.parse(corruptRes.stdout).eccRoot, fs.realpathSync(xdgEcc));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('falls back across universal XDG/HOME locations, enforces absolute paths (XDG spec), and skips empty dirs', () => {
  const tmp = makeTmpDir();
  try {
    const home = path.join(tmp, 'home');
    const repo = path.join(tmp, 'isolated');
    const script = installScriptCopy(repo);

    // F-2: relative HOME and relative XDG_DATA_HOME must NOT execute CWD-relative scripts
    const cwdTrap = path.join(tmp, 'cwd-trap');
    makeEccMirror(path.join(cwdTrap, 'ecc-ref', 'ECC'));
    makeEccMirror(path.join(cwdTrap, 'references', 'ECC'));
    const relHomeRes = runCanvas(script, ['plan', 'trap'], makeBaseEnv(tmp, '.', { XDG_DATA_HOME: '.' }), { cwd: cwdTrap });
    assert.equal(relHomeRes.status, 2, `must reject relative HOME/XDG_DATA_HOME; stdout=${relHomeRes.stdout}`);

    // 1. $HOME/references/ECC
    const homeRef = path.join(home, 'references', 'ECC');
    makeEccMirror(homeRef);
    let res = runCanvas(script, ['plan', 'a'], makeBaseEnv(tmp, home));
    assert.equal(res.status, 0, `stderr=${res.stderr}`);
    assert.equal(JSON.parse(res.stdout).eccRoot, fs.realpathSync(homeRef));

    // 2. Empty $HOME/.ecc-ref/ECC is skipped; populated one wins over $HOME/references/ECC
    const dotEcc = path.join(home, '.ecc-ref', 'ECC');
    fs.mkdirSync(dotEcc, { recursive: true });
    res = runCanvas(script, ['plan', 'b'], makeBaseEnv(tmp, home));
    assert.equal(res.status, 0, `stderr=${res.stderr}`);
    assert.equal(JSON.parse(res.stdout).eccRoot, fs.realpathSync(homeRef));

    makeEccMirror(dotEcc);
    res = runCanvas(script, ['plan', 'c'], makeBaseEnv(tmp, home));
    assert.equal(res.status, 0, `stderr=${res.stderr}`);
    assert.equal(JSON.parse(res.stdout).eccRoot, fs.realpathSync(dotEcc));

    // 3. Default XDG ($HOME/.local/share/ecc-ref/ECC) wins over $HOME/.ecc-ref/ECC,
    //    AND relative/whitespace XDG_DATA_HOME is ignored per XDG spec so it still falls back to $HOME/.local/share
    const defaultXdg = path.join(home, '.local', 'share', 'ecc-ref', 'ECC');
    makeEccMirror(defaultXdg);
    for (const xdgValue of [undefined, '.', 'relative/xdg', '   ']) {
      res = runCanvas(script, ['plan', 'd'], makeBaseEnv(tmp, home, { XDG_DATA_HOME: xdgValue }), { cwd: cwdTrap });
      assert.equal(res.status, 0, `XDG_DATA_HOME=${JSON.stringify(xdgValue)} stderr=${res.stderr}`);
      assert.equal(JSON.parse(res.stdout).eccRoot, fs.realpathSync(defaultXdg));
    }

    // 4. Explicit absolute XDG_DATA_HOME wins over default XDG
    const customXdg = path.join(tmp, 'custom-xdg', 'ecc-ref', 'ECC');
    makeEccMirror(customXdg);
    res = runCanvas(script, ['plan', 'e'], makeBaseEnv(tmp, home, { XDG_DATA_HOME: path.join(tmp, 'custom-xdg') }));
    assert.equal(res.status, 0, `stderr=${res.stderr}`);
    assert.equal(JSON.parse(res.stdout).eccRoot, fs.realpathSync(customXdg));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('handles unset HOME, leading-dash symlink paths, and missing node before mirror discovery (F-4)', () => {
  const tmp = makeTmpDir();
  try {
    const nodeOnlyBin = makeNodeOnlyBin(tmp);
    const dashWs = path.join(tmp, '-dash ws');
    const repo = path.join(dashWs, 'mochan-skills');
    const siblingEcc = path.join(dashWs, 'references', 'ECC');
    const script = installScriptCopy(repo);
    makeEccMirror(siblingEcc);

    // Leading-dash directory + symlink named with leading dash
    const linkDir = path.join(tmp, '-links');
    fs.mkdirSync(linkDir, { recursive: true });
    const dashLink = path.join(linkDir, '-canvas-link');
    fs.symlinkSync(script, dashLink);
    const dashRes = runCanvas(dashLink, ['plan', 'ok'], { PATH: `${nodeOnlyBin}:/usr/bin:/bin` });
    assert.equal(dashRes.status, 0, `stderr=${dashRes.stderr}`);
    assert.equal(JSON.parse(dashRes.stdout).eccRoot, fs.realpathSync(siblingEcc));

    // Unset HOME without any mirror exits 2 cleanly (never unbound-variable under set -u)
    const isolatedScript = installScriptCopy(path.join(tmp, 'alone'));
    const noHome = runCanvas(isolatedScript, ['plan', 'ok'], { PATH: `${nodeOnlyBin}:/usr/bin:/bin` });
    assert.equal(noHome.status, 2);
    assert.doesNotMatch(noHome.stderr, /unbound variable/i);
    assert.match(noHome.stderr, /ECC_REF_ROOT/);

    // F-4: missing node exits 127 BEFORE mirror lookup (even without ECC_REF_ROOT and with stub ecc-ref on PATH)
    const stubOnlyBin = path.join(tmp, 'stub-only-bin');
    makeStubEccRef(stubOnlyBin, {
      exitCode: 0,
      stdout: JSON.stringify({ sources: [{ id: 'ecc', repo: 'affaan-m/ECC', path: siblingEcc, enabled: true }] }),
    });
    const noNode = runCanvas(isolatedScript, ['plan', 'ok'], { PATH: stubOnlyBin });
    assert.equal(noNode.status, 127, `stderr=${noNode.stderr}`);
    assert.match(noNode.stderr, /'node' not found/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
