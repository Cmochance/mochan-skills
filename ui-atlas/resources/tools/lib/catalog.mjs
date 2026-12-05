import fs from 'node:fs';
import path from 'node:path';
import { ROOT, posixPath } from './entries.mjs';

export const KEBAB_RE = /^[a-z0-9]+(?:-[a-z0-9]+)*$/;
export const DATE_RE = /^\d{4}-\d{2}-\d{2}$/;
export const MAX_LLMS_LINES = 80;

export const CATALOG_SCOPES = new Set(['frontend-runtime', 'asset-pipeline']);
export const CATALOG_DOMAINS = new Set([
  'controls',
  'motion',
  'graphics',
  'data-viz',
  'tokens-icons',
  'asset-pipeline',
]);
export const CATALOG_STYLINGS = new Set([
  'agnostic',
  'tailwind',
  'css-variables',
  'canvas-webgl',
  'n/a',
]);
export const CATALOG_INSTALL_MODES = new Set([
  'npm',
  'shadcn-registry',
  'copy-paste',
  'cdn',
  'desktop-app',
]);
export const CATALOG_PRICINGS = new Set(['oss', 'freemium', 'paid']);
export const CATALOG_STATUSES = new Set([
  'preferred',
  'verified',
  'inbox',
  'stale',
  'deprecated',
]);
export const CATALOG_MAINTENANCES = new Set(['active', 'stale', 'archived']);

export function isHttpUrl(value) {
  if (typeof value !== 'string' || !value.trim()) return false;
  try {
    const parsed = new URL(value);
    return parsed.protocol === 'https:' || parsed.protocol === 'http:';
  } catch {
    return false;
  }
}

export function countLines(text) {
  if (!text) return 0;
  const trimmed = text.endsWith('\n') ? text.slice(0, -1) : text;
  return trimmed ? trimmed.split('\n').length : 0;
}

export function readCatalog(root = ROOT) {
  const catalogRoot = path.join(root, 'catalog');
  if (!fs.existsSync(catalogRoot)) return { files: [], sources: [] };
  const fileNames = fs.readdirSync(catalogRoot, { withFileTypes: true })
    .filter((d) => d.isFile() && d.name.endsWith('.json'))
    .map((d) => d.name)
    .sort((a, b) => a.localeCompare(b));

  const files = [];
  const sources = [];
  for (const fileName of fileNames) {
    const file = path.join(catalogRoot, fileName);
    const relFile = posixPath('catalog', fileName);
    const record = { fileName, file, relFile, items: null, parseError: null };
    try {
      const parsed = JSON.parse(fs.readFileSync(file, 'utf8'));
      if (!Array.isArray(parsed)) {
        record.parseError = 'catalog file root must be a JSON array';
      } else {
        record.items = parsed;
        for (const [index, item] of parsed.entries()) {
          sources.push({ item, fileName, relFile, index });
        }
      }
    } catch (error) {
      record.parseError = error.message;
    }
    files.push(record);
  }
  return { files, sources };
}

function isNonEmptyString(value) {
  return typeof value === 'string' && value.trim().length > 0;
}

function isNonEmptyStringArray(value, minLength = 1) {
  return Array.isArray(value) && value.length >= minLength && value.every(isNonEmptyString);
}

export function validateCatalogItem(record) {
  const errors = [];
  const { item, relFile, index } = record;
  const label = `${relFile}[${index}]${isNonEmptyString(item?.id) ? ` (${item.id})` : ''}`;
  if (!item || typeof item !== 'object' || Array.isArray(item)) {
    errors.push(`${label}: item must be a JSON object`);
    return errors;
  }

  for (const key of ['id', 'name', 'url', 'slot', 'install_hint', 'license', 'summary']) {
    if (!isNonEmptyString(item[key])) errors.push(`${label}: ${key} must be a non-empty string`);
  }
  if (isNonEmptyString(item.id) && !KEBAB_RE.test(item.id)) {
    errors.push(`${label}: id must be kebab-case`);
  }
  if (isNonEmptyString(item.slot) && !KEBAB_RE.test(item.slot)) {
    errors.push(`${label}: slot must be kebab-case`);
  }
  if (isNonEmptyString(item.url) && !isHttpUrl(item.url)) {
    errors.push(`${label}: url must be a valid http(s) URL`);
  }

  if (!CATALOG_SCOPES.has(item.scope)) {
    errors.push(`${label}: scope must be one of ${[...CATALOG_SCOPES].join(', ')}`);
  }
  if (!CATALOG_DOMAINS.has(item.domain)) {
    errors.push(`${label}: domain must be one of ${[...CATALOG_DOMAINS].join(', ')}`);
  }
  if (!CATALOG_STYLINGS.has(item.styling)) {
    errors.push(`${label}: styling must be one of ${[...CATALOG_STYLINGS].join(', ')}`);
  }
  if (!CATALOG_INSTALL_MODES.has(item.install_mode)) {
    errors.push(`${label}: install_mode must be one of ${[...CATALOG_INSTALL_MODES].join(', ')}`);
  }
  if (!CATALOG_PRICINGS.has(item.pricing)) {
    errors.push(`${label}: pricing must be one of ${[...CATALOG_PRICINGS].join(', ')}`);
  }
  if (!CATALOG_STATUSES.has(item.status)) {
    errors.push(`${label}: status must be one of ${[...CATALOG_STATUSES].join(', ')}`);
  }
  if (!CATALOG_MAINTENANCES.has(item.maintenance)) {
    errors.push(`${label}: maintenance must be one of ${[...CATALOG_MAINTENANCES].join(', ')}`);
  }
  if (item.maintenance_note !== undefined && item.maintenance_note !== null && typeof item.maintenance_note !== 'string') {
    errors.push(`${label}: maintenance_note must be a string when present`);
  }
  if (item.install_note !== undefined && item.install_note !== null && typeof item.install_note !== 'string') {
    errors.push(`${label}: install_note must be a string when present`);
  }

  if (!isNonEmptyStringArray(item.kinds, 1)) {
    errors.push(`${label}: kinds must be a non-empty array of strings`);
  }
  if (!isNonEmptyStringArray(item.frameworks, 1)) {
    errors.push(`${label}: frameworks must be a non-empty array of strings`);
  }
  if (!isNonEmptyStringArray(item.triggers, 3)) {
    errors.push(`${label}: triggers must be an array of at least 3 non-empty strings`);
  }
  if (!isNonEmptyStringArray(item.use_when, 1)) {
    errors.push(`${label}: use_when must be a non-empty array of strings`);
  }
  if (!isNonEmptyStringArray(item.avoid_when, 1)) {
    errors.push(`${label}: avoid_when must be a non-empty array of strings`);
  }

  if (!item.discovered_from || typeof item.discovered_from !== 'object' || Array.isArray(item.discovered_from)) {
    errors.push(`${label}: discovered_from must be an object with url and date`);
  } else {
    if (!isHttpUrl(item.discovered_from.url)) {
      errors.push(`${label}: discovered_from.url must be a valid http(s) URL`);
    }
    if (typeof item.discovered_from.date !== 'string' || !DATE_RE.test(item.discovered_from.date)) {
      errors.push(`${label}: discovered_from.date must use YYYY-MM-DD format`);
    }
  }

  if (!Array.isArray(item.promoted_entries) || !item.promoted_entries.every((id) => isNonEmptyString(id) && KEBAB_RE.test(id))) {
    errors.push(`${label}: promoted_entries must be an array of kebab-case strings`);
  }

  // Anti-bloat maintenance gate: stale/archived cannot be preferred
  if (item.status === 'preferred' && (item.maintenance === 'stale' || item.maintenance === 'archived')) {
    errors.push(`${label}: maintenance=${item.maintenance} cannot be marked status=preferred`);
  }

  return errors;
}

export function validateCatalogCollection(catalog, entries = []) {
  const errors = [];
  for (const file of catalog.files || []) {
    if (file.parseError) errors.push(`${file.relFile}: ${file.parseError}`);
  }

  const seenIds = new Map();
  for (const entry of entries) {
    const id = entry.meta?.name || entry.dirName;
    if (id) seenIds.set(id, `entries/${entry.dirName}`);
  }

  const preferredBySlot = new Map();
  for (const record of catalog.sources || []) {
    errors.push(...validateCatalogItem(record));
    const item = record.item;
    if (!item || typeof item !== 'object') continue;

    if (isNonEmptyString(item.id)) {
      if (seenIds.has(item.id)) {
        errors.push(`${record.relFile} (${item.id}): duplicate id already defined in ${seenIds.get(item.id)}`);
      } else {
        seenIds.set(item.id, record.relFile);
      }
    }

    if (item.status === 'preferred' && isNonEmptyString(item.scope) && isNonEmptyString(item.domain) && isNonEmptyString(item.slot)) {
      const slotKey = `${item.scope}/${item.domain}/${item.slot}`;
      if (preferredBySlot.has(slotKey)) {
        errors.push(`${record.relFile} (${item.id}): slot ${slotKey} already has preferred item ${preferredBySlot.get(slotKey)} (max 1 preferred per scope/domain/slot)`);
      } else {
        preferredBySlot.set(slotKey, item.id);
      }
    }
  }

  return errors;
}

export function validateLlmsBudget(llmsText, maxLines = MAX_LLMS_LINES) {
  const lines = countLines(llmsText);
  if (lines > maxLines) {
    return [`llms.txt exceeds ${maxLines}-line L0 budget (got ${lines} lines)`];
  }
  return [];
}
