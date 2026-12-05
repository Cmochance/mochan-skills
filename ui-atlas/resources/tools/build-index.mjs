import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { ROOT, posixPath, readEntries, stableJson, validateMeta, writeIfChanged } from './lib/entries.mjs';
import { countLines, readCatalog, validateCatalogCollection, validateLlmsBudget } from './lib/catalog.mjs';

const ENTRY_L0_RANK = { core: 0, approved: 1, candidate: 2 };

function indexItem({ meta }, root, warn) {
  const previews = (meta.screenshots || []).map((shot) => {
    const file = path.join(root, 'entries', meta.name, 'previews', `${shot.name}.png`);
    if (!fs.existsSync(file)) {
      warn(`${meta.name}: screenshots.${shot.name} configured but previews/${shot.name}.png is missing (run npm run shot)`);
      return null;
    }
    return {
      name: shot.name,
      path: posixPath('entries', meta.name, 'previews', `${shot.name}.png`),
    };
  }).filter(Boolean);
  return {
    name: meta.name,
    title: meta.title,
    kind: meta.kind,
    framework: meta.framework,
    status: meta.status,
    license: meta.license,
    summary: meta.summary,
    path: posixPath('entries', meta.name),
    customElement: meta.customElement || null,
    dependencies: meta.dependencies || [],
    install: meta.install || null,
    style: meta.style || {},
    accessibility: meta.accessibility || {},
    browser: meta.browser || {},
    triggers: Array.isArray(meta.triggers) ? meta.triggers : [],
    use_when: meta.use_when || [],
    avoid_when: meta.avoid_when || [],
    notes: Array.isArray(meta.notes) ? meta.notes : [],
    primary_preview: meta.primary_preview || null,
    previews,
    source: meta.source || null,
    upstream: meta.upstream || null,
  };
}

function indexSource(record) {
  return {
    ...record.item,
    catalog_file: record.relFile,
  };
}

function summarizeCandidateRisk(meta) {
  const unverifiedBrowsers = Object.entries(meta.browser || {})
    .filter(([, state]) => state !== 'verified')
    .map(([name]) => name);
  const unverifiedA11y = Object.entries(meta.accessibility || {})
    .filter(([, state]) => state === 'unverified')
    .map(([name]) => name.replaceAll('_', '-'));
  const parts = [];
  if (unverifiedBrowsers.length) parts.push(`unverified ${unverifiedBrowsers.join('/')}`);
  if (unverifiedA11y.length) parts.push(`a11y unverified: ${unverifiedA11y.join('/')}`);
  return parts.length ? parts.join('; ') : 'incomplete verification';
}

function computeStats(entries, sources) {
  const byScope = {};
  const byDomain = {};
  const entryByStatus = {};
  const sourceByStatus = {};

  for (const { meta } of entries) {
    entryByStatus[meta.status] = (entryByStatus[meta.status] || 0) + 1;
  }
  for (const source of sources) {
    byScope[source.scope] = (byScope[source.scope] || 0) + 1;
    byDomain[source.domain] = (byDomain[source.domain] || 0) + 1;
    sourceByStatus[source.status] = (sourceByStatus[source.status] || 0) + 1;
  }

  return {
    entries: entries.length,
    sources: sources.length,
    by_scope: byScope,
    by_domain: byDomain,
    by_status: {
      entries: entryByStatus,
      sources: sourceByStatus,
    },
  };
}

export function renderLlms(entries, sources = []) {
  const l0Entries = entries
    .filter(({ meta }) => meta.status in ENTRY_L0_RANK)
    .sort((a, b) => (
      ENTRY_L0_RANK[a.meta.status] - ENTRY_L0_RANK[b.meta.status]
      || a.meta.name.localeCompare(b.meta.name)
    ));

  const preferredSources = sources
    .filter((source) => source.scope === 'frontend-runtime' && source.status === 'preferred')
    .sort((a, b) => (
      a.domain.localeCompare(b.domain)
      || a.slot.localeCompare(b.slot)
      || a.id.localeCompare(b.id)
    ));

  const runtimeCount = sources.filter((s) => s.scope === 'frontend-runtime').length;
  const pipelineCount = sources.filter((s) => s.scope === 'asset-pipeline').length;

  const lines = [
    '# Mochan UI Atlas (L0 Routing Table)',
    '',
    'Three-tier UI/motion/graphics index (L0 this file <=80 lines -> L1 `ui-atlas find` -> L2 `ui-atlas show <id>`).',
    'Priority: `entries(core > approved)` -> `catalog(preferred > verified)` -> `entries(candidate)` (disclose risks) -> hand-roll only if absent.',
    '',
    '## Lookup Protocol',
    '1. Check Local Runnable Entries and Default Frontend Stack below first.',
    '2. If not covered, run `ui-atlas find "<keywords>"` (Top-5, `frontend-runtime` default; add `--include-pipeline` for offline DCC/export tools).',
    '3. Before adopting any match, run `ui-atlas show <id>` to verify `avoid_when`, license, and maintenance risks.',
    '',
    '## Local Runnable Entries (`entries/`)',
  ];

  if (!l0Entries.length) {
    lines.push('- (none yet)');
  } else {
    for (const { meta } of l0Entries) {
      const risk = meta.status === 'candidate' ? ` | RISK: ${summarizeCandidateRisk(meta)}` : '';
      lines.push(`- \`${meta.name}\` [${meta.status} | ${meta.kind} | ${meta.framework} | ${meta.license}] — ${meta.summary}${risk} (\`entries/${meta.name}/\`)`);
    }
  }

  lines.push('', '## Default Frontend Stack (`catalog/`, `frontend-runtime` + `preferred`)');
  if (!preferredSources.length) {
    lines.push('- (none yet)');
  } else {
    for (const source of preferredSources) {
      const triggers = source.triggers || [];
      const zh = triggers.filter((t) => /[^\x00-\x7f]/.test(t)).slice(0, 3);
      const en = triggers.filter((t) => !/[^\x00-\x7f]/.test(t)).slice(0, 2);
      const topTriggers = [...zh, ...en].length ? [...zh, ...en].join(', ') : triggers.slice(0, 5).join(', ');
      lines.push(`- \`${source.id}\` [${source.domain}/${source.slot} | ${source.frameworks.join(', ')} | ${source.license}] — ${source.install_hint} | Triggers: ${topTriggers}`);
    }
  }

  lines.push(
    '',
    '## CLI Quick Reference (`ui-atlas`)',
    '- `ui-atlas status` — Inventory counts by scope/domain/status and `llms.txt` line budget.',
    '- `ui-atlas find "数字滚动"` — Bilingual Top-5 search across `entries/` and `catalog/` (`frontend-runtime` default).',
    '- `ui-atlas find --domain motion --framework react` — Filter by `--domain`, `--kind`, `--slot`, `--framework`, `--status`, `--layer`.',
    '- `ui-atlas find blender --include-pipeline` — Include hidden `asset-pipeline` offline tools (`--scope asset-pipeline` for pipeline only).',
    '- `ui-atlas show <id>` — Full L2 details (`use_when`, `avoid_when`, install, risk/maintenance notes); add `--json` for raw JSON.',
    '',
    '## Inventory',
    `- Entries: ${entries.length} total (${l0Entries.length} in L0) | Catalog: ${sources.length} total (${runtimeCount} frontend-runtime, ${preferredSources.length} preferred; ${pipelineCount} asset-pipeline hidden by default)`,
  );

  return lines.join('\n') + '\n';
}

function renderRegistry(entries) {
  return {
    $schema: 'https://ui.shadcn.com/schema/registry.json',
    name: 'mochan-ui-atlas',
    items: entries
      .filter(({ meta }) => Array.isArray(meta.distribution?.files) && meta.distribution.files.length)
      .map(({ meta }) => ({
        name: meta.name,
        type: meta.distribution.registry_type || 'registry:file',
        title: meta.title,
        description: meta.summary,
        author: meta.author || 'mochan-ui-atlas',
        categories: [...new Set([meta.kind, meta.framework, meta.style?.motion_level].filter(Boolean))],
        files: meta.distribution.files.map((file) => ({
          path: posixPath('entries', meta.name, file.path),
          type: file.type || meta.distribution.registry_type || 'registry:file',
          target: file.target,
        })),
        docs: `See entries/${meta.name}/README.md and entries/${meta.name}/meta.json before use.`,
      })),
  };
}

export function buildIndex(root = ROOT, { check = false, log = console.log, warn = console.warn, error = console.error } = {}) {
  const entries = readEntries(root);
  const catalog = readCatalog(root);
  const errors = [
    ...entries.flatMap((entry) => validateMeta(entry)),
    ...validateCatalogCollection(catalog, entries),
  ];

  const sortedEntries = [...entries].sort((a, b) => (a.meta?.name || a.dirName).localeCompare(b.meta?.name || b.dirName));
  const sortedSources = [...catalog.sources]
    .filter((record) => record.item && typeof record.item === 'object')
    .map(indexSource)
    .sort((a, b) => String(a.id || '').localeCompare(String(b.id || '')));

  const llmsText = errors.length ? '' : renderLlms(sortedEntries, sortedSources);
  if (!errors.length) {
    errors.push(...validateLlmsBudget(llmsText));
  }

  if (errors.length) {
    for (const line of errors) error(`ERROR ${line}`);
    return { errors, changed: 0, stale: 0 };
  }

  const index = {
    schemaVersion: 1,
    name: 'mochan-ui-atlas',
    stats: computeStats(sortedEntries, sortedSources),
    entries: sortedEntries.map((entry) => indexItem(entry, root, warn)),
    sources: sortedSources,
  };

  const outputs = [
    [path.join(root, 'index.json'), stableJson(index)],
    [path.join(root, 'registry.json'), stableJson(renderRegistry(sortedEntries))],
    [path.join(root, 'llms.txt'), llmsText],
  ];

  let changed = 0;
  let stale = 0;
  for (const [file, contents] of outputs) {
    if (check) {
      const before = fs.existsSync(file) ? fs.readFileSync(file, 'utf8') : null;
      if (before !== contents) {
        stale++;
        log(`stale ${path.relative(root, file)}`);
      } else {
        log(`ok ${path.relative(root, file)}`);
      }
    } else {
      const result = writeIfChanged(file, contents);
      if (result === 'wrote') changed++;
      log(`${result} ${path.relative(root, file)}`);
    }
  }
  if (!check) {
    log(`${sortedEntries.length} entries, ${sortedSources.length} catalog sources indexed (llms.txt ${countLines(llmsText)}/80 lines)${changed ? `, ${changed} files changed` : ''}`);
  }
  return { errors, changed, stale };
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  const { errors, stale } = buildIndex(ROOT, { check: process.argv.includes('--check') });
  if (errors.length || stale) process.exitCode = 1;
}
