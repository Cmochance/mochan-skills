import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { ROOT } from './lib/entries.mjs';
import { MAX_LLMS_LINES, countLines } from './lib/catalog.mjs';

const VALID_LAYERS = new Set(['entries', 'catalog', 'all']);
const VALID_SCOPES = new Set(['frontend-runtime', 'asset-pipeline', 'all']);

const USAGE = `ui-atlas — Progressive lookup CLI for Mochan UI Atlas

Usage:
  ui-atlas status [--json]
  ui-atlas find [keywords...] [options]
  ui-atlas show <id> [--json]

Find options:
  --domain <d>           Filter by domain (controls|motion|graphics|data-viz|tokens-icons|asset-pipeline)
  --kind <k>             Filter by kind tag (comma-separated allowed)
  --slot <s>             Filter by functional slot (comma-separated allowed)
  --framework <f>        Filter by framework (e.g. react, vue, vanilla-js, web-component, desktop)
  --status <s1,s2>       Filter by status (core|approved|candidate|preferred|verified|inbox|stale|deprecated)
  --layer <l>            entries | catalog | all (default: all)
  --scope <s>            frontend-runtime | asset-pipeline | all (default: frontend-runtime)
  --include-pipeline     Include asset-pipeline tools (equivalent to --scope all)
  --limit <n>            Max results to display (default: 5)
  --json                 Output raw JSON
`;

function loadIndex(root = ROOT) {
  const indexFile = path.join(root, 'index.json');
  if (!fs.existsSync(indexFile)) {
    throw new Error(`index.json not found at ${indexFile}; run "npm run build" in ${root}`);
  }
  return JSON.parse(fs.readFileSync(indexFile, 'utf8'));
}

function normalizeEntry(entry) {
  return {
    layer: 'entries',
    id: entry.name,
    name: entry.title || entry.name,
    scope: 'frontend-runtime',
    domain: entry.domain || 'controls',
    slot: entry.slot || entry.kind,
    kinds: [entry.kind].filter(Boolean),
    frameworks: [entry.framework].filter(Boolean),
    status: entry.status,
    maintenance: 'active',
    maintenance_note: null,
    license: entry.license,
    pricing: 'oss',
    install_mode: entry.install?.command ? 'shadcn-registry' : 'copy-paste',
    install_hint: entry.install?.command || entry.install?.manual || `entries/${entry.name}/`,
    url: entry.source || entry.path,
    summary: entry.summary || '',
    triggers: entry.triggers || [],
    use_when: entry.use_when || [],
    avoid_when: entry.avoid_when || [],
    raw: entry,
  };
}

function normalizeSource(source) {
  return {
    layer: 'catalog',
    id: source.id,
    name: source.name,
    scope: source.scope,
    domain: source.domain,
    slot: source.slot,
    kinds: source.kinds || [],
    frameworks: source.frameworks || [],
    status: source.status,
    maintenance: source.maintenance || 'active',
    maintenance_note: source.maintenance_note || null,
    license: source.license,
    pricing: source.pricing || 'oss',
    install_mode: source.install_mode,
    install_hint: source.install_hint,
    url: source.url,
    summary: source.summary || '',
    triggers: source.triggers || [],
    use_when: source.use_when || [],
    avoid_when: source.avoid_when || [],
    raw: source,
  };
}

export function riskFlags(item) {
  const flags = [];
  if (item.status === 'stale' || item.maintenance === 'stale') flags.push('[STALE]');
  if (item.status === 'deprecated') flags.push('[DEPRECATED]');
  if (item.maintenance === 'archived') flags.push('[ARCHIVED]');
  if (item.status === 'candidate') flags.push('[CANDIDATE]');
  if (item.status === 'inbox') flags.push('[INBOX]');
  if (/\bA?GPL\b/i.test(String(item.license || ''))) flags.push('[GPL]');
  if (item.scope === 'asset-pipeline') flags.push('[PIPELINE]');
  return flags;
}

function tierRank(item) {
  if (item.layer === 'entries') {
    if (item.status === 'core') return 7;
    if (item.status === 'approved') return 6;
    if (item.status === 'candidate') return 3;
    if (item.status === 'inbox') return 2;
    return 0;
  }
  if (item.status === 'preferred') return 5;
  if (item.status === 'verified') return 4;
  if (item.status === 'inbox') return 2;
  if (item.status === 'stale') return 1;
  return 0; // deprecated
}

function splitCsv(value) {
  return String(value || '')
    .split(',')
    .map((part) => part.trim().toLowerCase())
    .filter(Boolean);
}

function frameworkAliases(fw) {
  const lower = fw.toLowerCase();
  if (lower === 'vanilla' || lower === 'vanilla-js' || lower === 'js') return new Set(['vanilla', 'vanilla-js']);
  return new Set([lower]);
}

function matchFramework(item, requestedList) {
  if (!requestedList.length) return { matched: true, bonus: 0 };
  const itemFws = new Set((item.frameworks || []).map((f) => f.toLowerCase()));
  let exact = false;
  let agnostic = false;
  for (const req of requestedList) {
    for (const alias of frameworkAliases(req)) {
      if (itemFws.has(alias)) exact = true;
    }
    if (req !== 'desktop' && itemFws.has('agnostic')) agnostic = true;
  }
  if (exact) return { matched: true, bonus: 25 };
  if (agnostic) return { matched: true, bonus: 0 };
  return { matched: false, bonus: 0 };
}

function tokenizeQuery(keywords) {
  const phrase = keywords.join(' ').trim().toLowerCase();
  if (!phrase) return { phrase: '', tokens: [] };
  const tokens = [...new Set(
    phrase.split(/[\s,，、/|]+/).map((t) => t.trim()).filter(Boolean),
  )];
  return { phrase, tokens };
}

function escapeRegExp(str) {
  return str.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function containsToken(haystack, token) {
  if (!token) return false;
  if (/^[a-z0-9-]+$/.test(token)) {
    return new RegExp(`(?:^|[^a-z0-9])${escapeRegExp(token)}`).test(haystack);
  }
  return haystack.includes(token);
}

function scoreItem(item, { phrase, tokens }) {
  if (!phrase) return { matched: true, exactId: false, score: 0, matchedOn: [] };

  const id = item.id.toLowerCase();
  const name = item.name.toLowerCase();
  const slot = (item.slot || '').toLowerCase();
  const slotSpaces = slot.replaceAll('-', ' ');
  const kinds = (item.kinds || []).map((k) => k.toLowerCase());
  const triggers = (item.triggers || []).map((t) => t.toLowerCase());
  const textFields = [
    item.summary,
    ...(item.use_when || []),
    ...(item.frameworks || []),
    item.domain,
  ].join(' ').toLowerCase();

  let score = 0;
  let exactId = false;
  const matchedOn = new Set();

  if (phrase === id || phrase === name) {
    exactId = true;
    score += 220;
    matchedOn.add('id');
  }
  if (phrase === slot || phrase === slotSpaces || kinds.includes(phrase)) {
    score += 130;
    matchedOn.add('slot/kind');
  }
  if (triggers.some((t) => t === phrase)) {
    score += 110;
    matchedOn.add('trigger');
  } else if (triggers.some((t) => containsToken(t, phrase) || (t.length >= 2 && containsToken(phrase, t)))) {
    score += 75;
    matchedOn.add('trigger');
  }

  let matchedTokenCount = 0;
  for (const token of tokens) {
    let tokenBest = 0;
    if (token === id || token === name) {
      if (tokens.length === 1) exactId = true;
      tokenBest = Math.max(tokenBest, 120);
      matchedOn.add('id');
    } else if (containsToken(id, token) || containsToken(name, token)) {
      tokenBest = Math.max(tokenBest, 65);
      matchedOn.add('id');
    }

    if (token === slot || kinds.includes(token)) {
      tokenBest = Math.max(tokenBest, 100);
      matchedOn.add('slot/kind');
    } else if (containsToken(slot, token) || kinds.some((k) => containsToken(k, token))) {
      tokenBest = Math.max(tokenBest, 55);
      matchedOn.add('slot/kind');
    }

    if (triggers.some((t) => t === token)) {
      tokenBest = Math.max(tokenBest, 90);
      matchedOn.add('trigger');
    } else if (triggers.some((t) => containsToken(t, token) || (t.length >= 2 && containsToken(token, t)))) {
      tokenBest = Math.max(tokenBest, 55);
      matchedOn.add('trigger');
    }

    if (tokenBest === 0 && containsToken(textFields, token)) {
      tokenBest = 25;
      matchedOn.add('text');
    }

    if (tokenBest > 0) {
      matchedTokenCount++;
      score += tokenBest;
    }
  }

  if (tokens.length > 1 && matchedTokenCount === tokens.length) {
    score += 35;
  }

  return {
    matched: score > 0,
    exactId,
    score,
    matchedOn: [...matchedOn],
  };
}

function parseFindArgs(args) {
  const opts = {
    keywords: [],
    domains: [],
    kinds: [],
    slots: [],
    frameworks: [],
    statuses: [],
    layer: 'all',
    scope: 'frontend-runtime',
    explicitScope: false,
    includePipeline: false,
    limit: 5,
    json: false,
  };

  for (let i = 0; i < args.length; i++) {
    const raw = args[i];
    if (!raw.startsWith('-')) {
      opts.keywords.push(raw);
      continue;
    }
    const eqIdx = raw.indexOf('=');
    const flag = eqIdx >= 0 ? raw.slice(0, eqIdx) : raw;
    const inlineValue = eqIdx >= 0 ? raw.slice(eqIdx + 1) : null;

    const takeValue = () => {
      if (inlineValue !== null) return inlineValue;
      const next = args[++i];
      if (next === undefined) throw new Error(`missing value for ${flag}`);
      return next;
    };

    switch (flag) {
      case '--domain': opts.domains.push(...splitCsv(takeValue())); break;
      case '--kind': opts.kinds.push(...splitCsv(takeValue())); break;
      case '--slot': opts.slots.push(...splitCsv(takeValue())); break;
      case '--framework': opts.frameworks.push(...splitCsv(takeValue())); break;
      case '--status': opts.statuses.push(...splitCsv(takeValue())); break;
      case '--layer': {
        const val = takeValue().toLowerCase();
        if (!VALID_LAYERS.has(val)) throw new Error(`invalid --layer "${val}" (expected entries|catalog|all)`);
        opts.layer = val;
        break;
      }
      case '--scope': {
        const val = takeValue().toLowerCase();
        if (!VALID_SCOPES.has(val)) throw new Error(`invalid --scope "${val}" (expected frontend-runtime|asset-pipeline|all)`);
        opts.scope = val;
        opts.explicitScope = true;
        break;
      }
      case '--include-pipeline':
        opts.includePipeline = true;
        if (!opts.explicitScope) opts.scope = 'all';
        break;
      case '--limit': {
        const val = Number(takeValue());
        if (!Number.isInteger(val) || val < 1) throw new Error(`invalid --limit "${val}" (expected positive integer)`);
        opts.limit = val;
        break;
      }
      case '--json':
        opts.json = true;
        break;
      default:
        throw new Error(`unknown option "${flag}"`);
    }
  }
  return opts;
}

function compareCodeUnits(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

export function findItems(index, opts) {
  const allItems = [
    ...(index.entries || []).map(normalizeEntry),
    ...(index.sources || []).map(normalizeSource),
  ];
  const query = tokenizeQuery(opts.keywords);

  const runFilter = (scopeOverride) => {
    const results = [];
    for (const item of allItems) {
      if (opts.layer !== 'all' && item.layer !== opts.layer) continue;
      if (scopeOverride !== 'all' && item.scope !== scopeOverride) continue;
      if (opts.domains.length && !opts.domains.includes(item.domain.toLowerCase())) continue;
      if (opts.kinds.length && !item.kinds.some((k) => opts.kinds.includes(k.toLowerCase()))) continue;
      if (opts.slots.length && !opts.slots.includes(item.slot.toLowerCase())) continue;
      if (opts.statuses.length && !opts.statuses.includes(item.status.toLowerCase())) continue;

      const fw = matchFramework(item, opts.frameworks);
      if (!fw.matched) continue;

      const match = scoreItem(item, query);
      if (!match.matched) continue;

      results.push({
        item,
        exactId: match.exactId,
        tier: tierRank(item),
        score: match.score + fw.bonus,
        matchedOn: match.matchedOn,
        flags: riskFlags(item),
      });
    }

    results.sort((a, b) => (
      Number(b.exactId) - Number(a.exactId)
      || b.tier - a.tier
      || b.score - a.score
      || compareCodeUnits(a.item.id, b.item.id)
    ));
    return results;
  };

  const primary = runFilter(opts.scope);
  let hiddenPipelineCount = 0;
  if (opts.scope === 'frontend-runtime' && !primary.length && opts.layer !== 'entries') {
    hiddenPipelineCount = runFilter('asset-pipeline').length;
  }

  return {
    total: primary.length,
    results: primary.slice(0, opts.limit),
    hiddenPipelineCount,
  };
}

function formatStatus(index, root) {
  const llmsFile = path.join(root, 'llms.txt');
  const llmsLines = fs.existsSync(llmsFile) ? countLines(fs.readFileSync(llmsFile, 'utf8')) : 0;
  const entries = index.entries || [];
  const sources = index.sources || [];

  const countBy = (arr, fn) => arr.reduce((acc, item) => {
    const key = fn(item);
    acc[key] = (acc[key] || 0) + 1;
    return acc;
  }, {});

  const data = {
    entries: {
      total: entries.length,
      by_status: countBy(entries, (e) => e.status),
    },
    catalog: {
      total: sources.length,
      by_scope: countBy(sources, (s) => s.scope),
      by_domain: countBy(sources, (s) => s.domain),
      by_status: countBy(sources, (s) => s.status),
    },
    llms: {
      lines: llmsLines,
      budget: MAX_LLMS_LINES,
      ok: llmsLines <= MAX_LLMS_LINES,
    },
  };

  const fmtMap = (obj) => Object.entries(obj)
    .sort(([a], [b]) => compareCodeUnits(a, b))
    .map(([k, v]) => `${k}=${v}`)
    .join(', ') || 'none';

  const text = [
    'Mochan UI Atlas Status',
    `  entries:  ${data.entries.total} (${fmtMap(data.entries.by_status)})`,
    `  catalog:  ${data.catalog.total}`,
    `    scope:  ${fmtMap(data.catalog.by_scope)}`,
    `    domain: ${fmtMap(data.catalog.by_domain)}`,
    `    status: ${fmtMap(data.catalog.by_status)}`,
    `  llms.txt: ${data.llms.lines}/${data.llms.budget} lines (${data.llms.ok ? 'OK' : 'OVER BUDGET'})`,
  ].join('\n');

  return { data, text };
}

function formatFindOutput(found, opts) {
  if (opts.json) {
    return JSON.stringify({
      scope: opts.scope,
      layer: opts.layer,
      total: found.total,
      hidden_pipeline: found.hiddenPipelineCount,
      results: found.results.map((r) => ({
        layer: r.item.layer,
        id: r.item.id,
        name: r.item.name,
        scope: r.item.scope,
        domain: r.item.domain,
        slot: r.item.slot,
        status: r.item.status,
        maintenance: r.item.maintenance,
        license: r.item.license,
        frameworks: r.item.frameworks,
        install_hint: r.item.install_hint,
        url: r.item.url,
        summary: r.item.summary,
        flags: r.flags,
        matched_on: r.matchedOn,
      })),
    }, null, 2);
  }

  if (!found.results.length) {
    if (found.hiddenPipelineCount > 0) {
      return `No matches in ${opts.scope} (${found.hiddenPipelineCount} hidden in asset-pipeline; re-run with --include-pipeline).`;
    }
    return `No matches in ${opts.scope}.`;
  }

  const lines = [
    `Found ${found.total} match${found.total === 1 ? '' : 'es'} (showing ${found.results.length}, scope=${opts.scope}):`,
  ];
  for (const [idx, r] of found.results.entries()) {
    const item = r.item;
    const flagStr = r.flags.length ? ` ${r.flags.join(' ')}` : '';
    lines.push(`${idx + 1}. [${item.layer}/${item.status}]${flagStr} ${item.id} (${item.domain}/${item.slot}) | ${item.frameworks.join(', ')} | ${item.license} | ${item.install_hint}`);
    lines.push(`   ${item.summary}`);
  }
  return lines.join('\n');
}

function formatShow(record) {
  const item = record.layer === 'entries' ? normalizeEntry(record.raw) : normalizeSource(record.raw);
  const flags = riskFlags(item);
  const lines = [
    `${item.id} — ${item.name} [${item.layer}/${item.status}]${flags.length ? ` ${flags.join(' ')}` : ''}`,
    `Scope/Domain: ${item.scope} | ${item.domain}/${item.slot}`,
    `Frameworks:   ${item.frameworks.join(', ')}`,
    `License:      ${item.license}${item.pricing ? ` (${item.pricing})` : ''}`,
  ];

  if (item.layer === 'catalog') {
    const raw = record.raw;
    lines.push(`Maintenance:  ${raw.maintenance}${raw.maintenance_note ? ` — ${raw.maintenance_note}` : ''}`);
    lines.push(`URL:          ${raw.url}`);
    lines.push(`Install:      [${raw.install_mode}] ${raw.install_hint}`);
    if (raw.install_note) lines.push(`Install note: ${raw.install_note}`);
    lines.push(`Styling:      ${raw.styling} | Kinds: ${(raw.kinds || []).join(', ')}`);
    lines.push(`Catalog file: ${raw.catalog_file}`);
    lines.push(`Summary:      ${raw.summary}`);
    if (raw.triggers?.length) lines.push(`Triggers:     ${raw.triggers.join(', ')}`);
    lines.push('Use when:');
    for (const u of raw.use_when || []) lines.push(`  - ${u}`);
    lines.push('Avoid when:');
    for (const a of raw.avoid_when || []) lines.push(`  - ${a}`);
    if (raw.discovered_from) lines.push(`Source:       ${raw.discovered_from.url} (${raw.discovered_from.date})`);
    if (raw.promoted_entries?.length) lines.push(`Promoted:     ${raw.promoted_entries.join(', ')}`);
  } else {
    const raw = record.raw;
    lines.push(`Path:         ${raw.path}/`);
    if (raw.customElement) lines.push(`Element:      <${raw.customElement}>`);
    lines.push(`Install:      ${raw.install?.command || raw.install?.manual || 'manual copy'}`);
    if (raw.source) lines.push(`Upstream:     ${raw.source}${raw.upstream?.commit ? ` @ ${raw.upstream.commit.slice(0, 10)}` : ''}`);
    lines.push(`Summary:      ${raw.summary}`);
    if (raw.browser) {
      const bStr = Object.entries(raw.browser).map(([k, v]) => `${k}=${v}`).join(', ');
      lines.push(`Browser:      ${bStr}`);
    }
    if (raw.accessibility) {
      const aStr = Object.entries(raw.accessibility).map(([k, v]) => `${k}=${v}`).join(', ');
      lines.push(`A11y:         ${aStr}`);
    }
    if (raw.use_when?.length) {
      lines.push('Use when:');
      for (const u of raw.use_when) lines.push(`  - ${u}`);
    }
    if (raw.avoid_when?.length) {
      lines.push('Avoid when:');
      for (const a of raw.avoid_when) lines.push(`  - ${a}`);
    }
    if (raw.notes?.length) {
      lines.push('Notes:');
      for (const n of raw.notes) lines.push(`  - ${n}`);
    }
  }
  return lines.join('\n');
}

export function runCli(argv = process.argv.slice(2), { root = ROOT, stdout = console.log, stderr = console.error } = {}) {
  const [command, ...rest] = argv;
  if (!command || command === '-h' || command === '--help' || command === 'help') {
    stdout(USAGE.trimEnd());
    return 0;
  }

  try {
    const index = loadIndex(root);
    if (command === 'status') {
      const json = rest.includes('--json');
      const unknown = rest.filter((arg) => arg !== '--json');
      if (unknown.length) throw new Error(`unknown status option: ${unknown.join(' ')}`);
      const res = formatStatus(index, root);
      stdout(json ? JSON.stringify(res.data, null, 2) : res.text);
      return 0;
    }

    if (command === 'find') {
      const opts = parseFindArgs(rest);
      const found = findItems(index, opts);
      stdout(formatFindOutput(found, opts));
      return 0;
    }

    if (command === 'show') {
      const json = rest.includes('--json');
      const positional = rest.filter((arg) => !arg.startsWith('-'));
      const unknown = rest.filter((arg) => arg.startsWith('-') && arg !== '--json');
      if (unknown.length) throw new Error(`unknown show option: ${unknown.join(' ')}`);
      const id = positional[0];
      if (!id) throw new Error('usage: ui-atlas show <id> [--json]');

      const entry = (index.entries || []).find((e) => e.name === id);
      const source = (index.sources || []).find((s) => s.id === id);
      const record = entry ? { layer: 'entries', raw: entry } : source ? { layer: 'catalog', raw: source } : null;
      if (!record) {
        stderr(`Not found: ${id}`);
        return 1;
      }
      stdout(json ? JSON.stringify({ layer: record.layer, ...record.raw }, null, 2) : formatShow(record));
      return 0;
    }

    throw new Error(`unknown command "${command}"`);
  } catch (error) {
    stderr(`ui-atlas: ${error.message}`);
    return 1;
  }
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  process.exitCode = runCli(process.argv.slice(2));
}
