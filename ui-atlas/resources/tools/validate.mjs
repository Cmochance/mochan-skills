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

  for (const file of meta.distribution?.files || []) {
    if (file.path && !exists(path.join(entry.dir, file.path))) errors.push(`${entry.dirName}: distribution file missing: ${file.path}`);
  }

  if (meta.upstream) {
    const licenseFile = path.join(entry.dir, meta.license_file || 'LICENSE.upstream');
    if (!exists(licenseFile)) {
      errors.push(`${entry.dirName}: copied upstream entry must keep its license file (${meta.license_file || 'LICENSE.upstream'})`);
    } else if (meta.distribution?.files?.length) {
      // Files delivered standalone (meta.json distribution / registry.json) must carry the upstream notice
      // themselves; a LICENSE file sitting next to the entry is not copied by the consumer.
      const licenseNotice = normalizeLicenseText(fs.readFileSync(licenseFile, 'utf8'));
      for (const file of meta.distribution.files) {
        const deliveredFile = path.join(entry.dir, file.path);
        if (!exists(deliveredFile)) continue; // already reported as a missing distribution file above
        if (!normalizeLicenseText(fs.readFileSync(deliveredFile, 'utf8')).includes(licenseNotice)) {
          errors.push(`${entry.dirName}: distribution file ${file.path} must embed the upstream license notice (deliver the license alongside it or copy it into the file)`);
        }
      }
    }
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
