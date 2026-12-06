import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { ROOT, normalizeLicenseText, readEntries, validateMeta } from './lib/entries.mjs';
import { readCatalog, validateCatalogCollection, validateLlmsBudget } from './lib/catalog.mjs';

function exists(file) {
  return fs.existsSync(file);
}

function isNonEmptyDirectory(dir) {
  try {
    return fs.statSync(dir).isDirectory() && fs.readdirSync(dir).some((name) => !name.startsWith('.'));
  } catch {
    return false;
  }
}

const BINARY_PROBE_BYTES = 8192;

function readDelivery(file) {
  const buffer = fs.readFileSync(file);
  const isBinary = buffer.subarray(0, BINARY_PROBE_BYTES).includes(0);
  return { isBinary, text: isBinary ? null : buffer.toString('utf8') };
}

// Validates one delivery set (`meta.distribution.files` or a registry item's `files`).
// Structural problems are always reported; when `licenseNotice` is provided, the set must either contain a
// file carrying the upstream license text or have every delivered text file embed it. A set that only
// delivers binary assets therefore needs the license bundled alongside them.
export function validateDeliveryFiles({ entryName, baseDir, label = 'distribution', files, licenseNotice = null }) {
  const errors = [];
  if (!Array.isArray(files)) {
    errors.push(`${entryName}: ${label} must be an array`);
    return errors;
  }
  const delivered = [];
  for (const [index, file] of files.entries()) {
    const rel = file?.path;
    if (typeof rel !== 'string' || !rel.trim()) {
      errors.push(`${entryName}: ${label}[${index}] needs a non-empty path`);
      continue;
    }
    if (path.isAbsolute(rel) || path.posix.isAbsolute(rel) || path.win32.isAbsolute(rel)) {
      errors.push(`${entryName}: ${label}[${index}] must be a relative path: ${rel}`);
      continue;
    }
    if (/[\\/]$/.test(rel)) {
      errors.push(`${entryName}: ${label}[${index}] must not end with a path separator: ${rel}`);
      continue;
    }
    const full = path.resolve(baseDir, rel);
    const relative = path.relative(baseDir, full);
    if (!relative || path.isAbsolute(relative) || relative === '..' || relative.startsWith(`..${path.sep}`)) {
      errors.push(`${entryName}: ${label}[${index}] path escapes the entry directory: ${rel}`);
      continue;
    }
    let stat;
    try {
      stat = fs.statSync(full);
    } catch {
      errors.push(`${entryName}: ${label} file missing: ${rel}`);
      continue;
    }
    if (!stat.isFile()) {
      errors.push(`${entryName}: ${label}[${index}] is not a regular file: ${rel}`);
      continue;
    }
    delivered.push({ rel, full });
  }
  if (!licenseNotice) return errors;

  // Read one file at a time and keep only the booleans needed for the verdict.
  const verdicts = [];
  let carriesLicense = false;
  for (const file of delivered) {
    try {
      const { isBinary, text } = readDelivery(file.full);
      const hasNotice = text !== null && normalizeLicenseText(text).includes(licenseNotice);
      carriesLicense ||= hasNotice;
      verdicts.push({ rel: file.rel, isBinary, hasNotice });
    } catch (error) {
      errors.push(`${entryName}: ${label} could not be read: ${file.rel} (${error.message})`);
    }
  }
  if (carriesLicense) return errors;
  for (const { rel, isBinary, hasNotice } of verdicts) {
    if (isBinary) {
      errors.push(`${entryName}: ${label} delivers binary file ${rel} without a bundled upstream license file`);
    } else if (!hasNotice) {
      errors.push(`${entryName}: ${label} file ${rel} must embed the upstream license notice (deliver the license alongside it or copy it into the file)`);
    }
  }
  return errors;
}

function checkLocalReferences(entry, errors) {
  const demoFile = path.join(entry.dir, 'demo', 'index.html');
  if (!exists(demoFile)) return;
  const html = fs.readFileSync(demoFile, 'utf8');
  const refs = [
    ...html.matchAll(/<script[^>]+src=["']([^"']+)["']/g),
    ...html.matchAll(/<link[^>]+href=["']([^"']+)["']/g),
    ...html.matchAll(/<img[^>]+src=["']([^"']+)["']/g),
    ...html.matchAll(/\bimport\s*(?:[^'"]*?\sfrom\s*)?["'](\.[^"']+)["']/g),
    ...html.matchAll(/\bimport\s*\(\s*["'](\.[^"']+)["']\s*\)/g),
    ...html.matchAll(/url\(\s*["']?([^"')]+?)["']?\s*\)/g),
  ].map((match) => match[1]).filter((ref) => !/^(https?:|data:|blob:|#)/.test(ref));
  const srcsetRefs = [...html.matchAll(/srcset=["']([^"']+)["']/g)]
    .flatMap((match) => match[1].split(','))
    .map((candidate) => candidate.trim().split(/\s+/)[0])
    .filter(Boolean);
  for (const ref of [...refs, ...srcsetRefs]) {
    if (/^(https?:|data:|blob:|#)/.test(ref)) continue;
    const file = ref.startsWith('/')
      ? path.join(ROOT, ref.slice(1))
      : path.resolve(path.dirname(demoFile), ref);
    if (!exists(file)) errors.push(`${entry.dirName}: demo references missing file ${ref}`);
  }
}

export function validateEntry(entry) {
  const errors = validateMeta(entry);
  const warnings = [];
  if (!entry.meta) return { errors, warnings };
  const meta = entry.meta;

  if (meta.status !== 'inbox') {
    for (const rel of ['README.md', 'demo/index.html']) {
      if (!exists(path.join(entry.dir, rel))) errors.push(`${entry.dirName}: missing ${rel}`);
    }
    if (!isNonEmptyDirectory(path.join(entry.dir, 'src'))) errors.push(`${entry.dirName}: src/ is missing or empty`);
  }

  const distributionFiles = meta.distribution?.files || [];
  let licenseNotice = null;
  if (meta.upstream) {
    const licenseRel = meta.license_file || 'LICENSE.upstream';
    const licenseFile = path.join(entry.dir, licenseRel);
    if (!exists(licenseFile)) {
      errors.push(`${entry.dirName}: copied upstream entry must keep its license file (${licenseRel})`);
    } else {
      try {
        licenseNotice = normalizeLicenseText(fs.readFileSync(licenseFile, 'utf8'));
        if (!licenseNotice) errors.push(`${entry.dirName}: upstream license file ${licenseRel} is empty`);
      } catch (error) {
        errors.push(`${entry.dirName}: upstream license file ${licenseRel} could not be read (${error.message})`);
      }
    }
  }
  if (distributionFiles.length) {
    errors.push(...validateDeliveryFiles({
      entryName: entry.dirName,
      baseDir: entry.dir,
      files: distributionFiles,
      licenseNotice: licenseNotice || null,
    }));
  }

  checkLocalReferences(entry, errors);

  const previews = path.join(entry.dir, 'previews');
  const hasPreview = isNonEmptyDirectory(previews) && fs.readdirSync(previews).some((name) => /\.(png|gif|webp|jpg|jpeg)$/i.test(name));
  if (['approved', 'core'].includes(meta.status)) {
    if (!hasPreview) errors.push(`${entry.dirName}: approved/core entries need at least one preview image`);
    if (meta.browser?.chromium !== 'verified') errors.push(`${entry.dirName}: approved/core requires browser.chromium verified`);
    for (const browser of ['firefox', 'safari', 'mobile']) {
      const state = meta.browser?.[browser];
      if (!state || state === 'unverified') errors.push(`${entry.dirName}: approved/core requires a browser.${browser} conclusion (currently ${state || 'missing'})`);
    }
    for (const aspect of ['keyboard', 'focus_visible', 'screen_reader', 'form_support']) {
      const state = meta.accessibility?.[aspect];
      if (!state || state === 'unverified') errors.push(`${entry.dirName}: approved/core requires an accessibility.${aspect} conclusion (currently ${state || 'missing'})`);
    }
  }
  if (!hasPreview) warnings.push(`${entry.dirName}: no preview image yet`);

  for (const [browser, state] of Object.entries(meta.browser || {})) {
    if (state !== 'verified') warnings.push(`${entry.dirName}: browser.${browser} is ${state}`);
  }
  if (meta.accessibility?.screen_reader !== 'verified') warnings.push(`${entry.dirName}: screen reader support is not verified`);

  return { errors, warnings };
}

export function validateAll(root = ROOT, { log = console.log, warn = console.warn, error = console.error } = {}) {
  const entries = readEntries(root);
  const catalog = readCatalog(root);
  let errorCount = 0;
  let warningCount = 0;

  for (const entry of entries) {
    const { errors, warnings } = validateEntry(entry);
    errorCount += errors.length;
    warningCount += warnings.length;
    for (const line of errors) error(`ERROR ${line}`);
    for (const line of warnings) warn(`warn  ${line}`);
    if (!errors.length) log(`ok    entries/${entry.dirName}`);
  }

  const catalogErrors = validateCatalogCollection(catalog, entries);
  errorCount += catalogErrors.length;
  for (const line of catalogErrors) error(`ERROR ${line}`);
  if (!catalogErrors.length && catalog.files.length) {
    for (const file of catalog.files) {
      log(`ok    ${file.relFile} (${file.items?.length || 0} sources)`);
    }
  }

  const llmsFile = path.join(root, 'llms.txt');
  if (exists(llmsFile)) {
    const llmsErrors = validateLlmsBudget(fs.readFileSync(llmsFile, 'utf8'));
    errorCount += llmsErrors.length;
    for (const line of llmsErrors) error(`ERROR ${line}`);
    if (!llmsErrors.length) log('ok    llms.txt (within 80-line L0 budget)');
  }

  log(`${entries.length} entries, ${catalog.sources.length} catalog sources, ${errorCount} errors, ${warningCount} warnings`);
  return errorCount;
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  if (validateAll() > 0) process.exitCode = 1;
}
