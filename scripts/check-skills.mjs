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
    if (!target || target.includes('config.local.')) continue;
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

function main() {
  const skillFiles = walkFiles(REPO_ROOT, (name) => name === 'SKILL.md').sort();
  const skillReports = skillFiles.map(inspectSkill);
  const pluginReport = validatePlugins();

  const skillErrors = skillReports.filter((r) => r.errors.length > 0);
  const skillWarnings = skillReports.filter((r) => r.warnings.length > 0);
  const pluginFailures = pluginReport.results.filter((p) => !p.ok);

  if (JSON_OUT) {
    console.log(
      JSON.stringify(
        {
          skillsChecked: skillReports.length,
          skillErrors,
          skillWarnings,
          pluginsChecked: pluginReport.results.length,
          plugins: pluginReport.results,
        },
        null,
        2,
      ),
    );
  } else {
    console.log(
      `Checked ${skillReports.length} SKILL.md file(s) and ${pluginReport.results.length} plugin(s).`,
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
  }

  const hasFailure =
    skillErrors.length > 0 ||
    pluginFailures.length > 0 ||
    (STRICT && skillWarnings.length > 0);
  process.exit(hasFailure ? 1 : 0);
}

main();
