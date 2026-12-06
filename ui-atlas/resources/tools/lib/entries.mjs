import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

function realpathOrResolve(p) {
  try {
    return fs.realpathSync(p);
  } catch {
    return path.resolve(p);
  }
}

export const ROOT = path.resolve(path.dirname(realpathOrResolve(fileURLToPath(import.meta.url))), '..', '..');
export const STATUSES = new Set(['inbox', 'candidate', 'approved', 'core']);

export function readJson(file) {
  return JSON.parse(fs.readFileSync(file, 'utf8'));
}

export function stableJson(data) {
  return JSON.stringify(data, null, 2) + '\n';
}

export function writeIfChanged(file, contents) {
  const before = fs.existsSync(file) ? fs.readFileSync(file, 'utf8') : null;
  if (before === contents) return 'unchanged';
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, contents);
  return 'wrote';
}

export function readEntries(root = ROOT) {
  const entriesRoot = path.join(root, 'entries');
  if (!fs.existsSync(entriesRoot)) return [];
  return fs.readdirSync(entriesRoot, { withFileTypes: true })
    .filter((d) => d.isDirectory())
    .map((d) => {
      const dir = path.join(entriesRoot, d.name);
      const metaFile = path.join(dir, 'meta.json');
      const out = { dirName: d.name, dir, metaFile, meta: null, parseError: null };
      if (fs.existsSync(metaFile)) {
        try {
          out.meta = readJson(metaFile);
        } catch (error) {
          out.parseError = error.message;
        }
      }
      return out;
    })
    .sort((a, b) => a.dirName.localeCompare(b.dirName));
}

export function validateMeta(entry) {
  const errors = [];
  const label = entry.dirName;
  if (!entry.meta) {
    errors.push(`${label}: missing meta.json${entry.parseError ? ` (${entry.parseError})` : ''}`);
    return errors;
  }
  const meta = entry.meta;
  const requiredStrings = ['name', 'title', 'kind', 'framework', 'status', 'license', 'summary'];
  for (const key of requiredStrings) {
    if (typeof meta[key] !== 'string' || !meta[key].trim()) errors.push(`${label}: meta.${key} must be a non-empty string`);
  }
  if (meta.name && meta.name !== entry.dirName) errors.push(`${label}: meta.name must match the directory name`);
  if (meta.name && !/^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(meta.name)) errors.push(`${label}: meta.name must use lowercase letters, numbers and hyphens`);
  if (meta.status && !STATUSES.has(meta.status)) errors.push(`${label}: meta.status must be one of ${[...STATUSES].join(', ')}`);
  for (const key of ['use_when', 'avoid_when']) {
    if (!Array.isArray(meta[key])) errors.push(`${label}: meta.${key} must be an array`);
  }
  if (meta.dependencies && !Array.isArray(meta.dependencies)) errors.push(`${label}: meta.dependencies must be an array`);
  if (meta.customElement != null && (typeof meta.customElement !== 'string' || !meta.customElement.includes('-'))) {
    errors.push(`${label}: meta.customElement must be a custom-element tag name`);
  }
  if (meta.upstream?.commit && !/^[0-9a-f]{40}$/i.test(meta.upstream.commit)) {
    errors.push(`${label}: meta.upstream.commit must be a full commit SHA`);
  }
  if (meta.distribution?.files) {
    if (!Array.isArray(meta.distribution.files)) {
      errors.push(`${label}: meta.distribution.files must be an array`);
    } else {
      for (const [i, file] of meta.distribution.files.entries()) {
        if (!file.path || !file.target) errors.push(`${label}: meta.distribution.files[${i}] needs path and target`);
      }
    }
  }
  if (meta.screenshots) {
    if (!Array.isArray(meta.screenshots)) {
      errors.push(`${label}: meta.screenshots must be an array`);
    } else {
      for (const [i, shot] of meta.screenshots.entries()) {
        if (!/^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(shot?.name || '')) errors.push(`${label}: meta.screenshots[${i}].name must use lowercase letters, numbers and hyphens`);
      }
    }
  }
  if (meta.smoke?.assertions && !Array.isArray(meta.smoke.assertions)) errors.push(`${label}: meta.smoke.assertions must be an array`);
  return errors;
}

export function posixPath(...parts) {
  return parts.join('/').replaceAll(path.sep, '/');
}

export function isExecutedDirectly(metaUrl, argv1) {
  const entryArg = arguments.length >= 2 ? argv1 : process.argv[1];
  if (typeof entryArg !== 'string' || !entryArg) return false;
  let modulePath;
  try {
    modulePath = fileURLToPath(metaUrl);
  } catch {
    return false;
  }
  const normalize = (p) => (process.platform === 'win32' ? p.toLowerCase() : p);
  try {
    return normalize(fs.realpathSync(entryArg)) === normalize(fs.realpathSync(modulePath));
  } catch {
    return normalize(path.resolve(entryArg)) === normalize(path.resolve(modulePath));
  }
}

// Normalizes license text so one notice can be matched inside another regardless of comment wrappers
// (`/* ... */`, `// ...`, leading `*`) or line-ending style.
export function normalizeLicenseText(text) {
  return text
    .replace(/\r\n?/g, '\n')
    .split('\n')
    .map((line) => line
      .replace(/^\s*\/\*+/, '')
      .replace(/^\s*\/\/+/, '')
      .replace(/\*\/\s*$/, '')
      .replace(/^\s*\*+/, '')
      .trim())
    .join('\n')
    .replace(/\n{2,}/g, '\n\n')
    .trim();
}
