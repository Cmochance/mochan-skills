import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const PLUGIN_ROOT = path.resolve(__dirname, '../orca-plugins/linear-issues');
const PANEL_HTML_PATH = path.resolve(PLUGIN_ROOT, 'plugin/panel/index.html');
const SAMPLE_SNAPSHOT = JSON.parse(
  fs.readFileSync(
    path.resolve(PLUGIN_ROOT, 'rust/tests/fixtures/snapshot_v1_sample.json'),
    'utf8',
  ),
);

function loadPanelModule(customDom = null) {
  const html = fs.readFileSync(PANEL_HTML_PATH, 'utf8');
  const match = html.match(/<script\s+id="linear-issues-panel-script">([\s\S]*?)<\/script>/);
  assert.ok(match, 'panel/index.html must contain inline <script id="linear-issues-panel-script">');

  assert.equal(/<script[^>]+src=/i.test(html), false, 'panel HTML must not load external scripts');
  assert.equal(/<link[^>]+href=/i.test(html), false, 'panel HTML must not load external stylesheets');

  const sandbox = customDom || {
    window: {},
    document: {
      readyState: 'loading',
      addEventListener() {},
      getElementById() { return null; },
      querySelector() { return null; },
    },
    URL,
    navigator: {},
    console,
    setTimeout,
    clearTimeout,
  };
  sandbox.window = sandbox;
  sandbox.globalThis = sandbox;

  vm.runInNewContext(match[1], sandbox, { filename: 'panel/index.html' });
  assert.ok(sandbox.__linearIssuesPanel, 'panel script must export __linearIssuesPanel helpers');
  return { html, panel: sandbox.__linearIssuesPanel };
}

function extractButtons(htmlChunk) {
  const buttons = [];
  const re = /<button\b([^>]*)>([\s\S]*?)<\/button>/gi;
  let m;
  while ((m = re.exec(htmlChunk)) !== null) {
    buttons.push({ attrs: m[1], inner: m[2] });
  }
  return buttons;
}

function assertAllButtonsAccessibleWithTooltip(htmlChunk, label) {
  const buttons = extractButtons(htmlChunk);
  assert.ok(buttons.length > 0, `${label}: expected at least one button`);
  for (const b of buttons) {
    const tipMatch = b.attrs.match(/\bdata-tooltip="([^"]*)"/);
    assert.ok(tipMatch && tipMatch[1].trim().length > 0, `${label}: button missing non-empty data-tooltip: <button${b.attrs}>`);
    assert.equal(/\btitle="/i.test(b.attrs), false, `${label}: button must not set native title: <button${b.attrs}>`);
    const ariaMatch = b.attrs.match(/\baria-label="([^"]*)"/);
    const visibleText = b.inner.replace(/<[^>]+>/g, '').trim();
    assert.ok(
      (ariaMatch && ariaMatch[1].trim().length > 0) || visibleText.length > 0,
      `${label}: button missing accessible name: <button${b.attrs}>${b.inner}</button>`,
    );
  }
}

test('hard guard: every non-test production source file is strictly < 760 lines and panel has 0 <select>', () => {
  const files = [
    PANEL_HTML_PATH,
    ...fs.readdirSync(path.join(PLUGIN_ROOT, 'plugin/src'))
      .filter((f) => f.endsWith('.mjs'))
      .map((f) => path.join(PLUGIN_ROOT, 'plugin/src', f)),
    ...fs.readdirSync(path.join(PLUGIN_ROOT, 'rust/src'))
      .filter((f) => f.endsWith('.rs'))
      .map((f) => path.join(PLUGIN_ROOT, 'rust/src', f)),
  ];
  assert.ok(files.length >= 14, 'expected all plugin and rust production files');
  for (const fp of files) {
    const lineCount = fs.readFileSync(fp, 'utf8').split('\n').length;
    assert.ok(
      lineCount < 760,
      `production file ${path.relative(PLUGIN_ROOT, fp)} has ${lineCount} lines (must be < 760)`,
    );
  }

  const html = fs.readFileSync(PANEL_HTML_PATH, 'utf8');
  assert.equal(/<select\b/i.test(html), false, 'panel HTML must have 0 native <select> tags');
  assert.equal(/id="hdr-title"/i.test(html), false, 'panel HTML must not contain #hdr-title');
});

test('panel theme tokens align with Orca 22 --orca-* variables, --brand #5e6ad2, monochrome SVG key icon, D1-A source hiding, and Total N layout', () => {
  const { html, panel } = loadPanelModule();

  // Real Orca CSS variables & brand accent decoupled from --orca-accent
  for (const token of [
    '--orca-background',
    '--orca-card',
    '--orca-popover',
    '--orca-popover-foreground',
    '--orca-secondary',
    '--orca-foreground',
    '--orca-muted',
    '--orca-muted-foreground',
    '--orca-border',
    '--orca-input',
    '--orca-ring',
    '--orca-font-sans',
    '--orca-font-mono',
    '--brand: #5e6ad2',
  ]) {
    assert.ok(html.includes(token), `CSS must use ${token}`);
  }

  // Monochrome SVG key button: no emoji, no visible text, has <svg> + aria-label + data-tooltip
  const keyBtnMatch = html.match(/<button[^>]*id="btn-key"[^>]*>([\s\S]*?)<\/button>/i);
  assert.ok(keyBtnMatch, '#btn-key must exist');
  assert.equal(keyBtnMatch[1].includes('🔑'), false, '#btn-key must not contain emoji');
  assert.equal(keyBtnMatch[1].replace(/<[^>]+>/g, '').trim(), '', '#btn-key must have icon-only SVG');
  assert.ok(keyBtnMatch[1].includes('<svg'), '#btn-key must render monochrome line SVG');

  // Data source formatting (source_unavailable -> Unavailable, never Orca CLI)
  assert.equal(panel.formatDataSourceLabel('graphql_linear_idx', false), 'GraphQL Linear-idx');
  assert.equal(panel.formatDataSourceLabel('graphql_secret', false), 'GraphQL Keyring');
  assert.equal(panel.formatDataSourceLabel('orca_cli', false), 'Orca CLI');
  assert.equal(panel.formatDataSourceLabel('cache_offline', true), 'Offline Cache');
  assert.equal(panel.formatDataSourceLabel('none', false), 'Unavailable');
  assert.equal(panel.formatDataSourceLabel(undefined, false), 'Unavailable');

  // Static HTML buttons (before script) 100% accessible with tooltip
  const staticBody = html.split('<script')[0];
  assertAllButtonsAccessibleWithTooltip(staticBody, 'static HTML');

  // Mapped view: Total N without parens, D1-A hides dataSource badge when not stale, shows Offline Cache when stale
  const mappedHtml = panel.renderSnapshotHtml({
    contextEpoch: 1,
    snapshotSeq: 1,
    loading: false,
    snapshot: SAMPLE_SNAPSHOT,
    defaultAgent: 'antigravity',
    filters: { query: '', assignee: 'all', milestone: 'all' },
  });
  assert.ok(mappedHtml.includes('Total 2'), 'Total N must be rendered without parentheses');
  assert.equal(mappedHtml.includes('(Total:'), false, 'must not render old parenthesized (Total: N)');
  assert.equal(mappedHtml.includes('graphql_secret'), false, 'D1-A must not expose raw dataSource badge');
  assert.equal(mappedHtml.includes('Offline Cache'), false, 'non-stale mapped view must hide Offline Cache badge');
  assert.equal(mappedHtml.includes('sel-bind-project'), false, 'project bind selector must be removed');
  assert.equal(mappedHtml.includes('data-action="bind-project"'), false, 'Bind button must be removed');

  // Semantic dot colors: started -> green #22c55e, unstarted -> yellow #eab308, backlog/triage -> gray #8a8f98
  assert.equal(panel.semanticStateDotColor('started'), '#22c55e');
  assert.equal(panel.semanticStateDotColor('unstarted'), '#eab308');
  assert.equal(panel.semanticStateDotColor('backlog'), '#8a8f98');
  assert.equal(panel.semanticStateDotColor('triage'), '#8a8f98');
  assert.ok(mappedHtml.includes('#22c55e'), 'started card must use green dot');
  assert.ok(mappedHtml.includes('#eab308'), 'unstarted card must use yellow dot');

  // 3-part launch row + 2nd aux row with Copy ID / Copy Branch on right
  assert.ok(mappedHtml.includes('launch-row'), 'must render launch-row');
  assert.ok(mappedHtml.includes('dd-ws'), 'must render workspace dropdown trigger');
  assert.ok(mappedHtml.includes('dd-agent'), 'must render agent dropdown trigger');
  assert.ok(mappedHtml.includes('data-action="start-session"'), 'must render start-session primary button');
  assert.ok(mappedHtml.includes('aux-row'), 'must render aux-row');
  assert.ok(mappedHtml.includes('dd-status'), 'must render status dropdown trigger');
  assert.equal(/<select\b/i.test(mappedHtml), false, 'rendered HTML must contain 0 <select>');
  assertAllButtonsAccessibleWithTooltip(mappedHtml, 'mapped cards');

  // Stale snapshot shows Offline Cache warning badge and disables status dropdown
  const staleSnap = {
    ...structuredClone(SAMPLE_SNAPSHOT),
    stale: true,
    dataSource: 'cache_offline',
    canMutateStates: false,
    counts: { ...SAMPLE_SNAPSHOT.counts, totalOpen: 500, isLowerBound: true },
  };
  const staleHtml = panel.renderSnapshotHtml({
    contextEpoch: 1,
    snapshotSeq: 2,
    loading: false,
    snapshot: staleSnap,
    defaultAgent: 'antigravity',
    filters: { query: '', assignee: 'all', milestone: 'all' },
  });
  assert.ok(staleHtml.includes('Offline Cache'), 'stale view must render Offline Cache warning badge');
  assert.ok(staleHtml.includes('Total 500+'), 'truncated view must render Total 500+');
});

test('panel escapes XSS, enforces https://linear.app URL whitelist, supports 1A optimistic state update, and renders non-mapped states', async () => {
  const { panel } = loadPanelModule();

  const xssSnap = structuredClone(SAMPLE_SNAPSHOT);
  xssSnap.groups[0].issues[0].title = '<img src=x onerror="alert(1)"> & "quoted"';
  xssSnap.groups[0].issues[0].url = 'javascript:alert(1)';

  const html = panel.renderSnapshotHtml({
    contextEpoch: 1,
    loading: false,
    snapshot: xssSnap,
    defaultAgent: 'antigravity',
    filters: { query: '', assignee: 'all', milestone: 'all' },
  });
  assert.equal(html.includes('<img src=x'), false);
  assert.ok(html.includes('&lt;img src=x onerror=&quot;alert(1)&quot;&gt;'));
  assert.equal(html.includes('javascript:alert(1)'), false);

  assert.equal(panel.isSafeLinearExternalUrl('https://linear.app/acme/issue/CHX-108'), true);
  assert.equal(panel.isSafeLinearExternalUrl('https://linear.app:443/acme/issue/CHX-108'), true);
  assert.equal(panel.isSafeLinearExternalUrl('https://linear.app:8443/acme/issue/CHX-108'), false);
  assert.equal(panel.isSafeLinearExternalUrl('https://user@linear.app/acme/issue/CHX-108'), false);
  assert.equal(panel.isSafeLinearExternalUrl('https://evil.linear.app/acme'), false);
  assert.equal(panel.isSafeLinearExternalUrl('http://linear.app/acme'), false);

  assert.equal(panel.sanitizeHexColor('#4EA7FC'), '#4ea7fc');
  assert.equal(panel.sanitizeHexColor('#fff'), '#8a8f98');

  // 1A optimistic local state update: move unstarted -> started, then remove completed
  const moved = panel.applyLocalStateUpdate(
    SAMPLE_SNAPSHOT,
    'issue-111',
    { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' },
    false,
  );
  assert.equal(moved.counts.totalOpen, 2);
  assert.equal(moved.counts.started, 2);
  assert.equal(moved.counts.unstarted, 0);
  assert.equal(moved.groups.length, 1);
  assert.equal(moved.groups[0].issues.length, 2);

  const removed = panel.applyLocalStateUpdate(
    moved,
    'issue-111',
    { id: 'st-done', name: 'Done', stateType: 'completed', color: '#5e6ad2' },
    true,
  );
  assert.equal(removed.counts.totalOpen, 1);
  assert.equal(removed.counts.started, 1);
  assert.equal(removed.groups[0].issues.length, 1);

  // Non-mapped views
  for (const st of ['binding_invalid', 'catalog_truncated', 'source_unavailable', 'unmapped']) {
    const viewHtml = panel.renderSnapshotHtml({
      contextEpoch: 2,
      loading: false,
      snapshot: { ...structuredClone(SAMPLE_SNAPSHOT), mappingStatus: st, matchedLinearProject: null, groups: [] },
      defaultAgent: 'antigravity',
      filters: { query: '', assignee: 'all', milestone: 'all' },
    });
    assert.ok(viewHtml.includes(`data-state="${st}"`), `must render ${st}`);
    if (extractButtons(viewHtml).length > 0) {
      assertAllButtonsAccessibleWithTooltip(viewHtml, `non-mapped ${st}`);
    }
  }

  // Synthetic source_unavailable while loading=true still shows Retry
  const htmlRetrying = panel.renderSnapshotHtml({
    loading: true,
    snapshot: { schemaVersion: 1, mappingStatus: 'source_unavailable', diagnosticCode: 'cli_unavailable', groups: [], counts: {} },
  });
  assert.match(htmlRetrying, /data-state="source_unavailable"/);
  assert.match(htmlRetrying, /data-action="refresh"/);
  assert.equal(htmlRetrying.includes('data-state="loading"'), false);

  // External link & clipboard fallbacks
  const fallbacks = [];
  await panel.openExternalSafe('https://linear.app/acme/issue/CHX-108', {}, (v) => fallbacks.push(v));
  await panel.openExternalSafe(
    'https://linear.app/acme/issue/CHX-108',
    { shell: { openExternal: async () => ({ opened: false, reason: 'cancelled' }) } },
    (v) => fallbacks.push(v),
  );
  assert.equal(fallbacks.length, 2);

  const copyFallbacks = [];
  await panel.copyTextWithFallback(
    'feat/chx-111',
    { clipboard: { writeText: async () => { throw new Error('denied'); } } },
    (v) => copyFallbacks.push(v),
  );
  assert.deepEqual(copyFallbacks, ['feat/chx-111']);
});

test('computeDropdownPosition keeps 2px flush gap, flips above when needed, and guarantees zero overlap & zero overflow even at viewportH=120', () => {
  const { panel } = loadPanelModule();

  const overlapArea = (a, b) => {
    const xOverlap = Math.max(0, Math.min(a.right, b.left + b.width) - Math.max(a.left, b.left));
    const yOverlap = Math.max(0, Math.min(a.bottom, b.top + b.height) - Math.max(a.top, b.top));
    return xOverlap * yOverlap;
  };

  // 1. Standard bottom placement: 2px gap flush below trigger
  const r1 = { left: 12, right: 140, top: 40, bottom: 64, width: 128, height: 24 };
  const p1 = panel.computeDropdownPosition(r1, 160, 140, 280, 600);
  assert.equal(p1.placement, 'bottom');
  assert.equal(p1.top, r1.bottom + 2);
  assert.equal(overlapArea(r1, p1), 0);

  // 2. Near bottom edge -> flips above trigger with 2px gap
  const r2 = { left: 100, right: 270, top: 540, bottom: 564, width: 170, height: 24 };
  const p2 = panel.computeDropdownPosition(r2, 200, 180, 280, 600);
  assert.equal(p2.placement, 'top');
  assert.equal(p2.top + p2.height, r2.top - 2);
  assert.equal(overlapArea(r2, p2), 0);
  assert.ok(p2.left >= 6 && p2.left + p2.width <= 280 - 6, 'narrow sidebar right edge must clamp');

  // 3. Tiny viewport (viewportH = 120): zero overlap & zero viewport overflow
  const r3 = { left: 20, right: 200, top: 50, bottom: 74, width: 180, height: 24 };
  const p3 = panel.computeDropdownPosition(r3, 180, 220, 260, 120);
  assert.equal(overlapArea(r3, p3), 0, 'must have ZERO overlap with trigger at viewportH=120');
  assert.ok(p3.top >= 6, `top ${p3.top} out of viewport`);
  assert.ok(p3.top + p3.height <= 120 - 6, `bottom ${p3.top + p3.height} overflows viewportH=120`);
  assert.ok(p3.left >= 6 && p3.left + p3.width <= 260 - 6);
});

test('interactive DOM sandbox: single-instance dropdown mutual exclusion, keyboard navigation, Esc close, and syncStatus banner', () => {
  const listeners = new Map();
  const makeEl = (id, tag = 'div') => {
    const elListeners = new Map();
    const attrs = new Map();
    const classes = new Set();
    return {
      id,
      tagName: tag.toUpperCase(),
      style: {},
      dataset: {},
      value: '',
      textContent: '',
      _innerHTML: '',
      get innerHTML() { return this._innerHTML; },
      set innerHTML(v) { this._innerHTML = String(v); },
      classList: {
        add: (...c) => c.forEach((x) => classes.add(x)),
        remove: (...c) => c.forEach((x) => classes.delete(x)),
        toggle: (c, force) => (force === undefined ? (classes.has(c) ? classes.delete(c) : classes.add(c)) : (force ? classes.add(c) : classes.delete(c))),
        contains: (c) => classes.has(c),
      },
      setAttribute: (k, v) => attrs.set(k, String(v)),
      getAttribute: (k) => attrs.get(k) ?? null,
      removeAttribute: (k) => attrs.delete(k),
      hasAttribute: (k) => attrs.has(k),
      focus() {},
      select() {},
      getBoundingClientRect: () => ({ left: 16, right: 160, top: 48, bottom: 72, width: 144, height: 24 }),
      addEventListener(ev, fn) {
        if (!elListeners.has(ev)) elListeners.set(ev, []);
        elListeners.get(ev).push(fn);
      },
      dispatch(ev, payload) {
        for (const fn of elListeners.get(ev) || []) fn(payload);
      },
      querySelectorAll() { return []; },
      querySelector() { return null; },
      closest() { return null; },
    };
  };

  const els = new Map();
  for (const id of [
    'app', 'toast-bar', 'copy-fallback', 'copy-fallback-input', 'copy-fallback-close',
    'key-modal', 'key-status-note', 'key-test-result', 'inp-api-key',
    'btn-key', 'btn-key-close', 'btn-key-test', 'btn-key-save', 'btn-key-clear',
    'btn-refresh', 'inp-search', 'dd-portal', 'ui-tooltip',
  ]) {
    els.set(id, makeEl(id));
  }

  let stateHandler = null;
  const sandbox = {
    window: {},
    innerWidth: 320,
    innerHeight: 600,
    document: {
      documentElement: makeEl('html', 'html'),
      body: makeEl('body', 'body'),
      getElementById: (id) => els.get(id) || null,
      querySelector: () => null,
      addEventListener(ev, fn) {
        if (!listeners.has(ev)) listeners.set(ev, []);
        listeners.get(ev).push(fn);
      },
    },
    orca: {
      on() {},
      plugin: {
        on(ev, fn) { if (ev === 'linearIssues.state') stateHandler = fn; },
        request: async () => ({ contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: SAMPLE_SNAPSHOT, defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' }),
      },
    },
    URL,
    navigator: {},
    console,
    setTimeout,
    clearTimeout,
  };
  sandbox.addEventListener = (ev, fn) => {
    if (!listeners.has(ev)) listeners.set(ev, []);
    listeners.get(ev).push(fn);
  };

  const { panel } = loadPanelModule(sandbox);

  // Trigger mutual exclusion + keyboard navigation via exported dropdown controller
  const trigA = makeEl('trig-a', 'button');
  const trigB = makeEl('trig-b', 'button');
  const chosen = [];
  panel.openDropdown(trigA, [
    { value: 'a1', label: 'Alpha' },
    { value: 'a2', label: 'Beta' },
  ], 'a1', (v) => chosen.push(v));
  assert.equal(trigA.getAttribute('aria-expanded'), 'true');
  assert.equal(els.get('dd-portal').classList.contains('open'), true);

  // Opening B must auto-close A (single-instance mutual exclusion)
  panel.openDropdown(trigB, [
    { value: 'b1', label: 'One' },
    { value: 'b2', label: 'Two' },
  ], 'b1', (v) => chosen.push(v));
  assert.equal(trigA.getAttribute('aria-expanded'), 'false');
  assert.equal(trigB.getAttribute('aria-expanded'), 'true');

  // Keyboard ArrowDown -> Enter selects 'b2' and closes dropdown
  const emitKey = (key) => {
    const ev = { key, preventDefault() {}, stopPropagation() {} };
    for (const fn of listeners.get('keydown') || []) fn(ev);
  };
  emitKey('ArrowDown');
  emitKey('Enter');
  assert.deepEqual(chosen, ['b2']);
  assert.equal(els.get('dd-portal').classList.contains('open'), false);

  // Re-open and press Escape -> closes without selecting
  panel.openDropdown(trigB, [{ value: 'b1', label: 'One' }], 'b1', (v) => chosen.push(v));
  assert.equal(els.get('dd-portal').classList.contains('open'), true);
  emitKey('Escape');
  assert.equal(els.get('dd-portal').classList.contains('open'), false);
  assert.equal(trigB.getAttribute('aria-expanded'), 'false');

  // syncStatus event renders warning banner in #toast-bar when project matches
  assert.ok(stateHandler, 'panel must register linearIssues.state listener');
  stateHandler({ kind: 'snapshot', contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: SAMPLE_SNAPSHOT, defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
  stateHandler({
    kind: 'syncStatus',
    contextEpoch: 1,
    orcaProjectKey: SAMPLE_SNAPSHOT.activeOrcaProject.orcaProjectKey,
    ok: false,
    message: 'State saved to Linear; list refresh failed — click ↻ to sync.',
  });
  assert.ok(els.get('toast-bar').innerHTML.includes('State saved to Linear'));
});
