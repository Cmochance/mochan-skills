#!/usr/bin/env node
/**
 * Repository-level Skill & Plugin validator for mochan-skills.
 * Zero external dependencies.
 *
 * Checks:
 *  1. Every non-archived SKILL.md has valid YAML frontmatter with `name` and `description`.
 *  2. No invalid unquoted `: ` or leading reserved `@` / `` ` `` in plain YAML values.
 *  3. Description character budget check (warn > 500 chars, error > 1200 chars).
 *  4. Local relative Markdown links inside SKILL.md resolve on disk (skipping config.local.*).
 *  5. Native `agy plugin validate` across all non-archived plugin directories (when `agy` is on PATH).
 *
 * Reference: affaan-m/ECC@4adeee6 (scripts/ci/validate-skills.js, scripts/skills-health.js, MIT)
 */

import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

const ARGV = new Set(process.argv.slice(2));
const STRICT = ARGV.has('--strict');
const REQUIRE_BINS = ARGV.has('--require-bins');
const REQUIRE_GIT = ARGV.has('--require-git');
const JSON_OUT = ARGV.has('--json');

const IGNORED_DIRS = new Set([
  '.git',
  'archived',
  'node_modules',
  'target',
  '.cargo-target',
  '.e2b-cache',
  '.build',
  'dist',
  '__pycache__',
  'bin',
]);

function walkFiles(dir, predicate, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (IGNORED_DIRS.has(entry.name)) continue;
    const full = path.join(dir, entry.name);
    if (entry.isSymbolicLink()) continue;
    if (entry.isDirectory()) {
      walkFiles(full, predicate, out);
    } else if (entry.isFile() && predicate(entry.name, full)) {
      out.push(full);
    }
  }
  return out;
}

function stripUnquotedComment(rawValue) {
  let inSingle = false;
  let inDouble = false;
  for (let i = 0; i < rawValue.length; i++) {
    const ch = rawValue[i];
    if (inDouble && ch === '\\') {
      i += 1;
      continue;
    }
    if (!inDouble && ch === "'") {
      if (inSingle && rawValue[i + 1] === "'") {
        i += 1;
      } else {
        inSingle = !inSingle;
      }
      continue;
    }
    if (!inSingle && ch === '"') {
      inDouble = !inDouble;
      continue;
    }
    if (!inSingle && !inDouble && ch === '#' && (i === 0 || /\s/.test(rawValue[i - 1]))) {
      return rawValue.slice(0, i).trim();
    }
  }
  return rawValue.trim();
}

function inspectSkill(filePath) {
  const rel = path.relative(REPO_ROOT, filePath);
  const errors = [];
  const warnings = [];
  const raw = fs.readFileSync(filePath, 'utf8').replace(/^\uFEFF/, '');
  if (!raw.trim()) {
    errors.push('SKILL.md is empty');
    return { rel, errors, warnings };
  }

  const fmMatch = raw.match(/^---\r?\n([\s\S]*?)\r?\n---(?:\r?\n|$)/);
  if (!fmMatch) {
    errors.push('missing YAML frontmatter (--- ... ---)');
    return { rel, errors, warnings };
  }

  const lines = fmMatch[1].split(/\r?\n/);
  const values = Object.create(null);
  let inBlock = false;
  let blockIndent = -1;
  let blockKey = null;
  let blockLines = [];

  const flushBlock = () => {
    if (blockKey) {
      values[blockKey] = blockLines.join(' ').replace(/\s+/g, ' ').trim();
    }
    inBlock = false;
    blockIndent = -1;
    blockKey = null;
    blockLines = [];
  };

  for (const line of lines) {
    if (inBlock) {
      const indent = line.match(/^(\s*)/)[1].length;
      if (line.trim() === '' || indent > blockIndent) {
        blockLines.push(line.trim());
        continue;
      }
      flushBlock();
    }
    const m = line.match(/^([A-Za-z0-9_-]+):\s*(.*)$/);
    if (!m) continue;
    const key = m[1];
    const val = stripUnquotedComment(m[2]);

    if (/^[|>](?:[+-]?\d+|\d+[+-]?|[+-])?$/.test(val)) {
      inBlock = true;
      blockIndent = line.match(/^(\s*)/)[1].length;
      blockKey = key;
      blockLines = [];
      continue;
    }

    const isQuoted =
      /^"(?:[^"\\]|\\.)*"$/.test(val) || /^'(?:[^']|'')*'$/.test(val);
    if (!isQuoted && val !== '') {
      if (val.includes(': ')) {
        errors.push(`${key}: unquoted value contains ': ' (invalid YAML scalar)`);
      }
      if (/^[@`]/.test(val)) {
        errors.push(`${key}: unquoted value starts with reserved YAML char '${val[0]}'`);
      }
    }
    values[key] = isQuoted ? val.slice(1, -1) : val;
  }
  if (inBlock) flushBlock();

  if (!values.name || !values.name.trim()) {
    errors.push('frontmatter missing required `name`');
  }
  if (!values.description || !values.description.trim()) {
    errors.push('frontmatter missing required `description`');
  } else {
    const dlen = values.description.length;
    if (dlen > 1200) {
      errors.push(`description too long (${dlen} chars > 1200)`);
    } else if (dlen > 500) {
      warnings.push(`description exceeds recommended 500-char budget (${dlen} chars)`);
    }
  }

  // Validate relative markdown links in body (outside fenced code blocks).
  const body = raw.slice(fmMatch[0].length);
  const bodyNoFences = body.replace(/```[\s\S]*?```/g, '');
  const linkRe = /!?\[[^\]]*\]\(([^)]+)\)/g;
  const baseDir = path.dirname(filePath);
  for (const match of bodyNoFences.matchAll(linkRe)) {
    let target = match[1].trim().split(/\s+/)[0];
    if (
      !target ||
      target.startsWith('#') ||
      /^(?:https?|mailto|file|conversation):/i.test(target) ||
      target.includes('<') ||
      target.includes('>')
    ) {
      continue;
    }
    target = target.split('#')[0].split('?')[0];
    if (!target || target.includes('config.local.') || target.includes('passphrase.local.')) continue;
    const resolved = path.resolve(baseDir, target);
    if (!fs.existsSync(resolved)) {
      errors.push(`broken relative link: ${match[1]}`);
    }
  }

  return { rel, name: values.name || '', errors, warnings };
}

function validatePlugins() {
  const results = [];
  const agyCheck = spawnSync('agy', ['--version'], { encoding: 'utf8' });
  if (agyCheck.status !== 0) {
    return { available: false, results };
  }

  for (const entry of fs.readdirSync(REPO_ROOT, { withFileTypes: true })) {
    if (!entry.isDirectory() || IGNORED_DIRS.has(entry.name)) continue;
    const pdir = path.join(REPO_ROOT, entry.name);
    const manifest = path.join(pdir, 'plugin.json');
    if (!fs.existsSync(manifest)) continue;

    // Check if hooks reference ./bin/... that might not be compiled yet
    let missingBins = false;
    const hooksPath = path.join(pdir, 'hooks.json');
    if (fs.existsSync(hooksPath)) {
      const hooksRaw = fs.readFileSync(hooksPath, 'utf8');
      for (const m of hooksRaw.matchAll(/"command"\s*:\s*"(\.\/bin\/[^"\s]+)"/g)) {
        if (!fs.existsSync(path.join(pdir, m[1]))) {
          missingBins = true;
        }
      }
    }

    const args = ['plugin', 'validate', pdir];
    if (STRICT && (!missingBins || REQUIRE_BINS)) {
      args.push('--strict');
    }
    const res = spawnSync('agy', args, { encoding: 'utf8' });
    results.push({
      plugin: entry.name,
      ok: res.status === 0,
      missingBins,
      output: `${res.stdout || ''}${res.stderr || ''}`.trim(),
    });
  }
  return { available: true, results };
}

const UNSAFE_ORCA_DISPLAY_RE = /(?![\u200c\u200d])[\p{Cc}\p{Cf}\p{Cs}\p{Zl}\p{Zp}]/u;
const ALLOWED_FONT_FLAVORS = new Set(['00010000', '4f54544f', '74727565']); // TrueType, OTTO, true

function assertSafePluginRelativePath(pluginDir, relPath, label, errors) {
  if (typeof relPath !== 'string' || !relPath.trim() || path.isAbsolute(relPath)) {
    errors.push(`${label} must be a non-empty relative path`);
    return null;
  }
  const normalized = path.posix.normalize(relPath.replace(/\\/g, '/'));
  if (normalized === '..' || normalized.startsWith('../')) {
    errors.push(`${label} escapes plugin root: ${relPath}`);
    return null;
  }
  const full = path.resolve(pluginDir, relPath);
  if (!fs.existsSync(full)) {
    errors.push(`${label} not found: ${relPath}`);
    return null;
  }
  let realPlugin;
  let realTarget;
  try {
    realPlugin = fs.realpathSync(pluginDir);
    realTarget = fs.realpathSync(full);
  } catch {
    errors.push(`${label} cannot be resolved: ${relPath}`);
    return null;
  }
  if (realTarget !== realPlugin && !realTarget.startsWith(realPlugin + path.sep)) {
    errors.push(`${label} resolves outside plugin root: ${relPath}`);
    return null;
  }
  return realTarget;
}

function validateFontMagic(filePath, relPath, errors) {
  const ext = path.extname(relPath).toLowerCase();
  if (ext !== '.woff' && ext !== '.woff2') {
    errors.push(`font '${relPath}' must be .woff or .woff2`);
    return;
  }
  const buf = fs.readFileSync(filePath);
  if (buf.length < 8) {
    errors.push(`font '${relPath}' is truncated (< 8 bytes)`);
    return;
  }
  const sig = buf.subarray(0, 4).toString('ascii');
  const flavorHex = buf.subarray(4, 8).toString('hex');
  if (ext === '.woff' && sig !== 'wOFF') {
    errors.push(`font '${relPath}' has invalid WOFF1 signature '${sig}'`);
    return;
  }
  if (ext === '.woff2' && sig !== 'wOF2') {
    errors.push(`font '${relPath}' has invalid WOFF2 signature '${sig}'`);
    return;
  }
  if (!ALLOWED_FONT_FLAVORS.has(flavorHex)) {
    errors.push(`font '${relPath}' has unsupported SFNT flavor 0x${flavorHex}`);
  }
}

function resolveOrcaCliCommand(env, platform, spawnSyncImpl) {
  if (env.ORCA_CLI_COMMAND && String(env.ORCA_CLI_COMMAND).trim()) {
    return { cmd: String(env.ORCA_CLI_COMMAND).trim(), explicit: true };
  }
  if (platform === 'linux') {
    return { cmd: null, explicit: false };
  }
  if (platform === 'darwin') {
    const macAppBin = '/Applications/Orca.app/Contents/Resources/bin/orca';
    if (fs.existsSync(macAppBin)) {
      return { cmd: macAppBin, explicit: false };
    }
  }
  const probe = spawnSyncImpl('orca', ['--version'], { encoding: 'utf8' });
  if (probe && !probe.error && probe.status === 0) {
    return { cmd: 'orca', explicit: false };
  }
  return { cmd: null, explicit: false };
}

export function validateOrcaPlugins(rootDir = REPO_ROOT, opts = {}) {
  const env = opts.env ?? process.env;
  const platform = opts.platform ?? process.platform;
  const spawnSyncImpl = opts.spawnSyncImpl ?? spawnSync;

  const orcaPluginsDir = path.join(rootDir, 'orca-plugins');
  if (!fs.existsSync(orcaPluginsDir)) {
    return { available: false, results: [] };
  }

  const manifests = walkFiles(orcaPluginsDir, (name) => name === 'orca-plugin.json').sort();
  if (manifests.length === 0) {
    return { available: false, results: [] };
  }

  const { cmd: orcaCli, explicit: explicitCli } = resolveOrcaCliCommand(
    env,
    platform,
    spawnSyncImpl,
  );
  const results = [];

  for (const manifestPath of manifests) {
    const pluginDir = path.dirname(manifestPath);
    const rel = path.relative(rootDir, pluginDir).split(path.sep).join('/');
    const errors = [];

    let manifest;
    try {
      manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
    } catch (err) {
      errors.push(`invalid JSON in orca-plugin.json: ${err.message}`);
      results.push({ rel, ok: false, errors });
      continue;
    }

    if (!manifest || typeof manifest !== 'object' || Array.isArray(manifest)) {
      errors.push('orca-plugin.json must be a JSON object');
    } else {
      if (manifest.manifestVersion !== 2) {
        errors.push(`manifestVersion must be 2 (got ${String(manifest.manifestVersion)})`);
      }
      if (typeof manifest.id !== 'string' || !manifest.id.trim()) {
        errors.push('manifest missing required string `id`');
      } else if (manifest.id.startsWith('orca-')) {
        errors.push(`plugin id '${manifest.id}' must not start with reserved 'orca-' prefix`);
      }
      if (typeof manifest.main === 'string') {
        assertSafePluginRelativePath(pluginDir, manifest.main, 'main', errors);
      }

      const contributes = manifest.contributes || {};
      if (Array.isArray(contributes.fonts)) {
        for (const font of contributes.fonts) {
          for (const face of font?.faces || []) {
            const target = assertSafePluginRelativePath(
              pluginDir,
              face?.path,
              `font face '${String(face?.path)}'`,
              errors,
            );
            if (target) {
              validateFontMagic(target, face.path, errors);
            }
          }
        }
      }

      const displayFields = [];
      if (typeof manifest.name === 'string') displayFields.push(['name', manifest.name]);
      if (typeof manifest.description === 'string') {
        displayFields.push(['description', manifest.description]);
      }
      if (Array.isArray(contributes.panels)) {
        for (const panel of contributes.panels) {
          assertSafePluginRelativePath(
            pluginDir,
            panel?.entry,
            `panel '${String(panel?.id)}' entry`,
            errors,
          );
          if (typeof panel?.title === 'string') {
            displayFields.push([`panels[${panel.id}].title`, panel.title]);
          }
        }
      }
      if (Array.isArray(contributes.statusBarItems)) {
        for (const item of contributes.statusBarItems) {
          if (typeof item?.text === 'string') {
            displayFields.push([`statusBarItems[${item.id}].text`, item.text]);
          }
          if (typeof item?.tooltip === 'string') {
            displayFields.push([`statusBarItems[${item.id}].tooltip`, item.tooltip]);
          }
        }
      }
      for (const [field, val] of displayFields) {
        if (UNSAFE_ORCA_DISPLAY_RE.test(val)) {
          errors.push(`${field} contains unsafe control/invisible/bidi characters`);
        }
      }
    }

    if (orcaCli) {
      const cliMissing =
        explicitCli &&
        (orcaCli.includes('/') || orcaCli.includes('\\')) &&
        !fs.existsSync(orcaCli);
      if (cliMissing) {
        errors.push(`ORCA_CLI_COMMAND not found: ${orcaCli}`);
      } else {
        const res = spawnSyncImpl(orcaCli, ['plugin', 'validate', pluginDir, '--json'], {
          encoding: 'utf8',
        });
        const status = res?.status;
        if (res?.error || (status !== 0 && status !== 3)) {
          const detail = res?.error
            ? res.error.message
            : `${res?.stdout || ''}${res?.stderr || ''}`.trim();
          errors.push(`orca plugin validate failed (exit ${String(status)}): ${detail}`);
        } else {
          try {
            const parsed = JSON.parse(String(res.stdout || '').trim());
            const valid = parsed?.valid === true || parsed?.result?.valid === true;
            const cliErrors = parsed?.errors ?? parsed?.result?.errors ?? [];
            if (!valid || (Array.isArray(cliErrors) && cliErrors.length > 0)) {
              errors.push(
                `orca plugin validate reported invalid plugin: ${JSON.stringify(cliErrors)}`,
              );
            }
          } catch (err) {
            errors.push(`orca plugin validate returned non-JSON output: ${err.message}`);
          }
        }
      }
    }

    results.push({ rel, ok: errors.length === 0, errors });
  }

  return { available: Boolean(orcaCli), results };
}

const TRACKED_TEST_FIXTURE_DIRS = new Set([
  'tests',
  'test',
  '__tests__',
  'fixtures',
  '__fixtures__',
  'testdata',
]);

function classifyTrackedHygieneViolation(relPath) {
  const norm = relPath.replace(/\\/g, '/');
  const segs = norm.toLowerCase().split('/').filter(Boolean);
  const base = segs.at(-1) || '';
  if (base === 'config.local' || base.startsWith('config.local.')) {
    return 'local-config';
  }
  if (base === 'passphrase.local' || base.startsWith('passphrase.local.')) {
    return 'local-passphrase';
  }
  if (base === 'mcp_config.local' || base.startsWith('mcp_config.local.')) {
    return 'local-mcp-config';
  }
  if (
    base === '.env' ||
    (base.startsWith('.env.') && !/\.(?:example|sample|template)$/.test(base))
  ) {
    return 'env-secret';
  }
  if (/\.(?:pem|key|p12|pfx)$/.test(base)) {
    return 'private-key-or-cert';
  }
  if (/\.(?:sqlite3?|sqlite-[a-z0-9_-]+|db)$/.test(base)) {
    return 'local-database';
  }
  if (base.endsWith('.jsonl')) {
    const dirSegs = segs.slice(0, -1);
    const inFixture = dirSegs.some((s) => TRACKED_TEST_FIXTURE_DIRS.has(s));
    if (!inFixture) {
      return 'tracked-jsonl-index';
    }
  }
  return null;
}

export function validateTrackedHygiene(rootDir = REPO_ROOT, opts = {}) {
  const env = opts.env ?? process.env;
  const spawnSyncImpl = opts.spawnSyncImpl ?? spawnSync;
  const requireGit = Boolean(opts.requireGit ?? (REQUIRE_GIT || env.GITHUB_ACTIONS === 'true'));

  const probe = spawnSyncImpl('git', ['-C', rootDir, 'rev-parse', '--is-inside-work-tree'], {
    encoding: 'utf8',
  });
  if (probe?.error || probe?.signal || probe?.status !== 0) {
    const stderr = String(probe?.stderr || '').trim();
    const clearlyNonGit =
      !probe?.error && !probe?.signal && /not a git repository/i.test(stderr);
    if (clearlyNonGit && !requireGit) {
      return { available: false, ok: true, errors: [], violations: [] };
    }
    const detail = probe?.error
      ? probe.error.message
      : probe?.signal
        ? `terminated by signal ${probe.signal}`
        : stderr || `exit ${String(probe?.status)}`;
    return {
      available: false,
      ok: false,
      errors: [`git worktree probe failed (${detail})`],
      violations: [],
    };
  }

  const ls = spawnSyncImpl('git', ['-C', rootDir, 'ls-files', '-z'], {
    encoding: 'utf8',
    maxBuffer: 32 * 1024 * 1024,
  });
  if (ls?.error || ls?.signal || ls?.status !== 0) {
    const detail = ls?.error
      ? ls.error.message
      : ls?.signal
        ? `terminated by signal ${ls.signal}`
        : String(ls?.stderr || '').trim() || `exit ${String(ls?.status)}`;
    return {
      available: true,
      ok: false,
      errors: [`git ls-files -z failed (${detail})`],
      violations: [],
    };
  }

  const violations = [];
  for (const raw of String(ls.stdout || '').split('\0')) {
    if (!raw) continue;
    const category = classifyTrackedHygieneViolation(raw);
    if (category) {
      violations.push({ path: raw.replace(/\\/g, '/'), category });
    }
  }

  return {
    available: true,
    ok: violations.length === 0,
    errors: [],
    violations,
  };
}

export function validateMakefileRecipes(rootDir = REPO_ROOT) {
  const makefilePath = path.join(rootDir, 'Makefile');
  if (!fs.existsSync(makefilePath)) {
    return { available: false, ok: true, violations: [] };
  }
  const raw = fs.readFileSync(makefilePath, 'utf8');
  const rawLines = raw.split(/\r?\n/);
  const violations = [];

  let inRecipe = false;
  let inSingle = false;
  let inDouble = false;

  for (let idx = 0; idx < rawLines.length; idx += 1) {
    const line = rawLines[idx];
    const lineNum = idx + 1;
    let isRecipeStart = false;

    if (!inRecipe) {
      if (!line.startsWith('\t')) {
        continue;
      }
      inRecipe = true;
      inSingle = false;
      inDouble = false;
      isRecipeStart = true;
    }

    const body = line.startsWith('\t') ? line.slice(1) : line;
    let startIdx = 0;
    if (isRecipeStart) {
      while (startIdx < body.length && (body[startIdx] === '@' || body[startIdx] === '-' || body[startIdx] === '+')) {
        startIdx += 1;
      }
    }

    let continues = false;
    let atWordStart = true;
    let inComment = false;

    for (let i = startIdx; i < body.length; i += 1) {
      const ch = body[i];
      const isLast = i === body.length - 1;

      if (inComment) {
        if (ch === '\\' && isLast) {
          continues = true;
        }
        continue;
      }

      if (inSingle) {
        if (ch === "'") {
          inSingle = false;
          atWordStart = false;
        } else if (ch === '\\' && isLast) {
          continues = true;
        }
        continue;
      }

      if (inDouble) {
        if (ch === '\\') {
          if (isLast) {
            continues = true;
          } else {
            i += 1;
          }
          continue;
        }
        if (ch === '"') {
          inDouble = false;
          atWordStart = false;
        }
        continue;
      }

      if (ch === '#' && atWordStart) {
        inComment = true;
        continue;
      }
      if (ch === '\\') {
        if (isLast) {
          continues = true;
        } else {
          i += 1;
          atWordStart = false;
        }
        continue;
      }
      if (ch === "'") {
        inSingle = true;
        atWordStart = false;
        continue;
      }
      if (ch === '"') {
        inDouble = true;
        atWordStart = false;
        continue;
      }
      atWordStart = /\s/.test(ch) || ch === ';' || ch === '|' || ch === '&' || ch === '(' || ch === ')';
    }

    if (continues && inSingle) {
      violations.push({
        line: lineNum,
        message:
          'single-quoted recipe spans physical line continuation (\\<LF> inside single quotes passes literal backslash+newline to /bin/sh)',
      });
    }

    if (!continues) {
      inRecipe = false;
      inSingle = false;
      inDouble = false;
    }
  }

  return {
    available: true,
    ok: violations.length === 0,
    violations,
  };
}

function main() {
  const skillFiles = walkFiles(REPO_ROOT, (name) => name === 'SKILL.md').sort();
  const skillReports = skillFiles.map(inspectSkill);
  const pluginReport = validatePlugins();
  const orcaPluginReport = validateOrcaPlugins(REPO_ROOT);
  const makefileRecipesReport = validateMakefileRecipes(REPO_ROOT);
  const trackedHygieneReport = validateTrackedHygiene(REPO_ROOT);

  const skillErrors = skillReports.filter((r) => r.errors.length > 0);
  const skillWarnings = skillReports.filter((r) => r.warnings.length > 0);
  const pluginFailures = pluginReport.results.filter((p) => !p.ok);
  const orcaPluginFailures = orcaPluginReport.results.filter((p) => !p.ok);

  if (JSON_OUT) {
    console.log(
      JSON.stringify(
        {
          skillsChecked: skillReports.length,
          skillErrors,
          skillWarnings,
          pluginsChecked: pluginReport.results.length,
          plugins: pluginReport.results,
          orcaPluginsChecked: orcaPluginReport.results.length,
          orcaPlugins: orcaPluginReport.results,
          makefileRecipes: makefileRecipesReport,
          trackedHygiene: trackedHygieneReport,
        },
        null,
        2,
      ),
    );
  } else {
    console.log(
      `Checked ${skillReports.length} SKILL.md file(s), ${pluginReport.results.length} agy plugin(s), ${orcaPluginReport.results.length} Orca plugin(s), Makefile recipes (${makefileRecipesReport.available ? 'checked' : 'skipped'}), and tracked-file hygiene (${trackedHygieneReport.available ? 'git' : 'skipped'}).`,
    );
    for (const r of skillReports) {
      for (const w of r.warnings) {
        console.warn(`WARN  ${r.rel}: ${w}`);
      }
      for (const e of r.errors) {
        console.error(`ERROR ${r.rel}: ${e}`);
      }
    }
    for (const p of pluginReport.results) {
      if (!p.ok) {
        console.error(`ERROR plugin/${p.plugin}: agy plugin validate failed\n${p.output}`);
      } else if (p.missingBins) {
        console.warn(`WARN  plugin/${p.plugin}: validated without ./bin/ build artifacts`);
      }
    }
    for (const op of orcaPluginReport.results) {
      if (!op.ok) {
        for (const e of op.errors) {
          console.error(`ERROR orca-plugin/${op.rel}: ${e}`);
        }
      }
    }
    for (const v of makefileRecipesReport.violations) {
      console.error(`ERROR makefile:${v.line}: ${v.message}`);
    }
    for (const err of trackedHygieneReport.errors) {
      console.error(`ERROR tracked-hygiene: ${err}`);
    }
    for (const v of trackedHygieneReport.violations) {
      console.error(`ERROR tracked-hygiene: ${v.path} [${v.category}]`);
    }
  }

  const hasFailure =
    skillErrors.length > 0 ||
    pluginFailures.length > 0 ||
    orcaPluginFailures.length > 0 ||
    !makefileRecipesReport.ok ||
    !trackedHygieneReport.ok ||
    (STRICT && skillWarnings.length > 0);
  process.exit(hasFailure ? 1 : 0);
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
