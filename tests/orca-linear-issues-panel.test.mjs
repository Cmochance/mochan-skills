import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

import {
  applyIssueStateToCliPayload,
  applyIssueStateToSnapshot,
  buildMappedStatusBar,
} from '../orca-plugins/mochan-bar/plugin/src/linear-probe-runner.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const BACKEND_ROOT = path.resolve(__dirname, '../orca-plugins/linear-issues');
const MOCHAN_BAR_PLUGIN_ROOT = path.resolve(__dirname, '../orca-plugins/mochan-bar/plugin');
const PANEL_HTML_PATH = path.resolve(MOCHAN_BAR_PLUGIN_ROOT, 'panel/linear-issues/index.html');
const SAMPLE_SNAPSHOT = JSON.parse(
  fs.readFileSync(
    path.resolve(BACKEND_ROOT, 'rust/tests/fixtures/snapshot_v1_sample.json'),
    'utf8',
  ),
);

function flushMicrotasks(turns = 6) {
  let p = Promise.resolve();
  for (let i = 0; i < turns; i += 1) p = p.then(() => new Promise((r) => setImmediate(r)));
  return p;
}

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
  while ((m = re.exec(htmlChunk)) !== null) buttons.push({ attrs: m[1], inner: m[2] });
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

function makeInteractiveSandbox(requestHandler, timers = {}) {
  const listeners = new Map();
  const makeEl = (id, tag = 'div', dataset = {}) => {
    const elListeners = new Map();
    const attrs = new Map();
    const classes = new Set();
    return {
      id,
      tagName: tag.toUpperCase(),
      style: {},
      dataset: { ...dataset },
      value: '',
      textContent: '',
      disabled: false,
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
      closest(sel) {
        if (sel === 'button[data-dd]' && this.dataset.dd) return this;
        if (sel === 'button[data-dd-retry]' && this.dataset.ddRetry) return this;
        if (sel === 'button[data-dd-idx]' && this.dataset.ddIdx !== undefined) return this;
        if (sel === 'button[data-action]' && this.dataset.action) return this;
        if (sel === '.dd-btn' && this.dataset.dd) return this;
        if (sel === '#dd-portal' && this.id === 'dd-portal') return this;
        return null;
      },
    };
  };

  const els = new Map();
  for (const id of [
    'app', 'toast-bar', 'copy-fallback', 'copy-fallback-input', 'copy-fallback-close',
    'key-modal', 'key-status-note', 'key-test-result', 'inp-api-key',
    'btn-key', 'btn-key-close', 'btn-key-test', 'btn-key-save', 'btn-key-clear',
    'btn-refresh', 'inp-search', 'dd-portal', 'ui-tooltip',
    'create-modal','create-form','draft-title','draft-close','draft-fields','draft-files','draft-description','draft-date','draft-links','draft-pick','draft-copy','draft-options','draft-info','draft-submit',
  ]) {
    els.set(id, makeEl(id));
  }

  let stateHandler = null;
  const sandbox = {
    window: {},
    innerWidth: 320,crypto:globalThis.crypto,TextEncoder,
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
        request: requestHandler,
      },
    },
    URL,
    navigator: {},
    console,
    setTimeout,
    clearTimeout,
    ...timers,
  };
  sandbox.addEventListener = (ev, fn) => {
    if (!listeners.has(ev)) listeners.set(ev, []);
    listeners.get(ev).push(fn);
  };

  const { panel } = loadPanelModule(sandbox);
  const emitKey = (key) => {
    const ev = { key, preventDefault() {}, stopPropagation() {} };
    for (const fn of listeners.get('keydown') || []) fn(ev);
  };
  return { panel, els, makeEl, getStateHandler: () => stateHandler, emitKey };
}

test('hard guard: every non-test production source file is strictly < 760 lines and panel has 0 <select>', () => {
  const files = [
    PANEL_HTML_PATH,
    ...fs.readdirSync(path.join(MOCHAN_BAR_PLUGIN_ROOT, 'src'))
      .filter((f) => f.startsWith('linear-') && f.endsWith('.mjs'))
      .map((f) => path.join(MOCHAN_BAR_PLUGIN_ROOT, 'src', f)),
    ...fs.readdirSync(path.join(BACKEND_ROOT, 'rust/src'))
      .filter((f) => f.endsWith('.rs'))
      .map((f) => path.join(BACKEND_ROOT, 'rust/src', f)),
  ];
  assert.ok(files.length >= 14, 'expected all plugin and rust production files');
  for (const fp of files) {
    const lineCount = fs.readFileSync(fp, 'utf8').split('\n').length;
    assert.ok(
      lineCount < 760,
      `production file ${path.relative(BACKEND_ROOT, fp)} has ${lineCount} lines (must be < 760)`,
    );
  }

  const html = fs.readFileSync(PANEL_HTML_PATH, 'utf8');
  assert.equal(/<select\b/i.test(html), false, 'panel HTML must have 0 native <select> tags');
  assert.equal(/id="hdr-title"/i.test(html), false, 'panel HTML must not contain #hdr-title');
});

test('panel theme tokens align with Orca 22 --orca-* variables, --brand #5e6ad2, monochrome SVG key icon, D1-A source hiding, and Total N layout', () => {
  const { html, panel } = loadPanelModule();

  for (const token of [
    '--orca-background', '--orca-card', '--orca-popover', '--orca-popover-foreground',
    '--orca-secondary', '--orca-foreground', '--orca-muted', '--orca-muted-foreground',
    '--orca-border', '--orca-input', '--orca-ring', '--orca-font-sans', '--orca-font-mono',
    '--brand: #5e6ad2',
  ]) {
    assert.ok(html.includes(token), `CSS must use ${token}`);
  }

  const keyBtnMatch = html.match(/<button[^>]*id="btn-key"[^>]*>([\s\S]*?)<\/button>/i);
  assert.ok(keyBtnMatch, '#btn-key must exist');
  assert.equal(keyBtnMatch[1].includes('🔑'), false, '#btn-key must not contain emoji');
  assert.equal(keyBtnMatch[1].replace(/<[^>]+>/g, '').trim(), '', '#btn-key must have icon-only SVG');
  assert.ok(keyBtnMatch[1].includes('<svg'), '#btn-key must render monochrome line SVG');

  assert.equal(panel.formatDataSourceLabel('graphql_linear_idx', false), 'GraphQL Linear-idx');
  assert.equal(panel.formatDataSourceLabel('graphql_secret', false), 'GraphQL Keyring');
  assert.equal(panel.formatDataSourceLabel('orca_cli', false), 'Orca CLI');
  assert.equal(panel.formatDataSourceLabel('cache_offline', true), 'Offline Cache');
  assert.equal(panel.formatDataSourceLabel('none', false), 'Unavailable');
  assert.equal(panel.formatDataSourceLabel(undefined, false), 'Unavailable');

  assertAllButtonsAccessibleWithTooltip(html.split('<script')[0], 'static HTML');

  const mappedHtml = panel.renderSnapshotHtml({
    contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: SAMPLE_SNAPSHOT,
    defaultAgent: 'antigravity', filters: { query: '', assignee: 'all', milestone: 'all' },
  });
  assert.ok(mappedHtml.includes('Total 2'));
  assert.equal(mappedHtml.includes('(Total:'), false);
  assert.equal(mappedHtml.includes('graphql_secret'), false);
  assert.equal(mappedHtml.includes('Offline Cache'), false);
  assert.equal(mappedHtml.includes('sel-bind-project'), false);
  assert.equal(mappedHtml.includes('data-action="bind-project"'), false);

  assert.equal(panel.semanticStateDotColor('started'), '#22c55e');
  assert.equal(panel.semanticStateDotColor('unstarted'), '#eab308');
  assert.equal(panel.semanticStateDotColor('backlog'), '#8a8f98');
  assert.equal(panel.semanticStateDotColor('triage'), '#8a8f98');
  assert.ok(mappedHtml.includes('#22c55e'));
  assert.ok(mappedHtml.includes('#eab308'));
  assert.ok(mappedHtml.includes('launch-row'));
  assert.ok(mappedHtml.includes('dd-ws'));
  assert.ok(mappedHtml.includes('dd-agent'));
  assert.ok(mappedHtml.includes('data-action="start-session"'));
  assert.ok(mappedHtml.includes('aux-row'));
  assert.ok(mappedHtml.includes('dd-status'));
  assert.equal(/<select\b/i.test(mappedHtml), false);
  assertAllButtonsAccessibleWithTooltip(mappedHtml, 'mapped cards');

  const staleSnap = {
    ...structuredClone(SAMPLE_SNAPSHOT),
    stale: true, dataSource: 'cache_offline', canMutateStates: false,
    counts: { ...SAMPLE_SNAPSHOT.counts, totalOpen: 500, isLowerBound: true },
  };
  const staleHtml = panel.renderSnapshotHtml({
    contextEpoch: 1, snapshotSeq: 2, loading: false, snapshot: staleSnap,
    defaultAgent: 'antigravity', filters: { query: '', assignee: 'all', milestone: 'all' },
  });
  assert.ok(staleHtml.includes('Offline Cache'));
  assert.ok(staleHtml.includes('Total 500+'));
});

test('panel escapes XSS, enforces https://linear.app URL whitelist, and renders non-mapped states', async () => {
  const { panel } = loadPanelModule();

  const xssSnap = structuredClone(SAMPLE_SNAPSHOT);
  xssSnap.groups[0].issues[0].title = '<img src=x onerror="alert(1)"> & "quoted"';
  xssSnap.groups[0].issues[0].url = 'javascript:alert(1)';

  const html = panel.renderSnapshotHtml({
    contextEpoch: 1, loading: false, snapshot: xssSnap,
    defaultAgent: 'antigravity', filters: { query: '', assignee: 'all', milestone: 'all' },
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

  for (const st of ['binding_invalid', 'catalog_truncated', 'source_unavailable', 'unmapped']) {
    const viewHtml = panel.renderSnapshotHtml({
      contextEpoch: 2, loading: false,
      snapshot: { ...structuredClone(SAMPLE_SNAPSHOT), mappingStatus: st, matchedLinearProject: null, groups: [] },
      defaultAgent: 'antigravity', filters: { query: '', assignee: 'all', milestone: 'all' },
    });
    assert.ok(viewHtml.includes(`data-state="${st}"`));
    if (extractButtons(viewHtml).length > 0) assertAllButtonsAccessibleWithTooltip(viewHtml, `non-mapped ${st}`);
  }

  const htmlRetrying = panel.renderSnapshotHtml({
    loading: true,
    snapshot: { schemaVersion: 1, mappingStatus: 'source_unavailable', diagnosticCode: 'cli_unavailable', groups: [], counts: {} },
  });
  assert.match(htmlRetrying, /data-state="source_unavailable"/);
  assert.match(htmlRetrying, /data-action="refresh"/);
  assert.equal(htmlRetrying.includes('data-state="loading"'), false);

  const fallbacks = [];
  await panel.openExternalSafe('https://linear.app/acme/issue/CHX-108', {}, (v) => fallbacks.push(v));
  await panel.openExternalSafe(
    'https://linear.app/acme/issue/CHX-108',
    { shell: { openExternal: async () => ({ opened: false, reason: 'cancelled' }) } },
    (v) => fallbacks.push(v),
  );
  assert.equal(fallbacks.length, 2);

  const copyFallbacks = [];
  await panel.openExternalSafe('javascript:alert(1)', {}, (v) => copyFallbacks.push(v));
  assert.deepEqual(copyFallbacks, []);
  assert.equal(panel.copyTextWithFallback, undefined, 'card copy helper must be removed');
  assert.equal(typeof panel.addChatButtonInner, 'function', 'addChatButtonInner must be exported');
});

test('CHX-111 v3 parity: applyIssueStateToSnapshot matches panel.applyLocalStateUpdate, buildMappedStatusBar matches Rust fixture, and applyIssueStateToCliPayload is immutable', () => {
  const { panel } = loadPanelModule();
  const norm = (x) => JSON.parse(JSON.stringify({ groups: x.groups, counts: x.counts }));

  // 1. Move last issue out of unstarted -> started (unstarted group removed)
  const snap1 = structuredClone(SAMPLE_SNAPSHOT);
  const snap1Copy = structuredClone(snap1);
  const w1 = applyIssueStateToSnapshot(snap1, 'issue-111', { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' }, false);
  const p1 = panel.applyLocalStateUpdate(snap1, 'issue-111', { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' }, false);
  assert.deepEqual(norm(w1), norm(p1));
  assert.deepEqual(snap1, snap1Copy, 'input must not be mutated');

  // 2. Terminal state removal
  const w2 = applyIssueStateToSnapshot(w1, 'issue-111', { id: 'st-done', name: 'Done', stateType: 'completed', color: '#5e6ad2' }, true);
  const p2 = panel.applyLocalStateUpdate(w1, 'issue-111', { id: 'st-done', name: 'Done', stateType: 'completed', color: '#5e6ad2' }, true);
  assert.deepEqual(norm(w2), norm(p2));

  // 3. Lower-bound / truncated preservation when creating a new group
  const truncSnap = structuredClone(SAMPLE_SNAPSHOT);
  truncSnap.issuesTruncated = true;
  truncSnap.counts.isLowerBound = true;
  const w3 = applyIssueStateToSnapshot(truncSnap, 'issue-111', { id: 'st-backlog', name: 'Backlog', stateType: 'backlog', color: '#8a8f98' }, false);
  const p3 = panel.applyLocalStateUpdate(truncSnap, 'issue-111', { id: 'st-backlog', name: 'Backlog', stateType: 'backlog', color: '#8a8f98' }, false);
  assert.deepEqual(norm(w3), norm(p3));
  assert.equal(w3.counts.isLowerBound, true);
  assert.equal(w3.groups.find((g) => g.stateType === 'backlog').isLowerBound, true);

  // StatusBar parity against Rust-generated fixture
  assert.deepEqual(buildMappedStatusBar(SAMPLE_SNAPSHOT), SAMPLE_SNAPSHOT.statusBar);

  // Removing currentWorkspaceIssueId updates or clears Current: segment
  const removedCur = applyIssueStateToSnapshot(SAMPLE_SNAPSHOT, 'issue-108', { id: 'st-done', name: 'Done', stateType: 'completed', color: '#5e6ad2' }, true);
  assert.equal(removedCur.currentWorkspaceIssueId, null);
  assert.equal(removedCur.statusBar.tooltip.includes('Current:'), false);
  assert.equal(removedCur.statusBar.text, 'Linear: 0/1');

  const dualCur = structuredClone(SAMPLE_SNAPSHOT);
  dualCur.groups[1].issues[0].isCurrentWorkspace = true;
  const removedCur2 = applyIssueStateToSnapshot(dualCur, 'issue-108', { id: 'st-done', name: 'Done', stateType: 'completed', color: '#5e6ad2' }, true);
  assert.equal(removedCur2.currentWorkspaceIssueId, 'issue-111');
  assert.ok(removedCur2.statusBar.tooltip.includes('Current: CHX-111'));

  // Stale & 41-char ASCII / CJK truncation
  const staleBar = buildMappedStatusBar({ ...SAMPLE_SNAPSHOT, stale: true });
  assert.ok(staleBar.tooltip.includes('(stale)'));
  const ascii41 = buildMappedStatusBar({
    ...SAMPLE_SNAPSHOT,
    matchedLinearProject: { ...SAMPLE_SNAPSHOT.matchedLinearProject, name: 'a'.repeat(41) },
  });
  assert.ok(ascii41.tooltip.startsWith(`${'a'.repeat(37)}... · `));
  const cjk41 = buildMappedStatusBar({
    ...SAMPLE_SNAPSHOT,
    matchedLinearProject: { ...SAMPLE_SNAPSHOT.matchedLinearProject, name: '中'.repeat(41) },
  });
  assert.ok(cjk41.tooltip.startsWith(`${'中'.repeat(39)}… · `));

  // applyIssueStateToCliPayload
  const cliPayload = {
    issues: [
      { id: 'issue-108', state: { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' } },
      { id: 'issue-111', state: { id: 'st-todo', name: 'Todo', stateType: 'unstarted', color: '#eab308' } },
    ],
  };
  const cliCopy = structuredClone(cliPayload);
  const cliUpd = applyIssueStateToCliPayload(cliPayload, 'issue-111', { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' }, false);
  assert.equal(cliUpd.issues[1].state.id, 'st-started');
  assert.deepEqual(cliPayload, cliCopy, 'applyIssueStateToCliPayload must not mutate input');
  const cliRem = applyIssueStateToCliPayload(cliPayload, 'issue-108', { id: 'st-done', name: 'Done', stateType: 'completed', color: '#5e6ad2' }, true);
  assert.equal(cliRem.issues.length, 1);
  assert.equal(applyIssueStateToCliPayload(cliPayload, 'missing-id', { id: 'st-done', name: 'Done', stateType: 'completed', color: '#5e6ad2' }, false), cliPayload);
});

test('CHX-111 v3 reducePanelPatch covers teamStatesPatch and issueStatePatch (apply, empty, dup, gap, cross-epoch ignore, immutability)', () => {
  const { panel } = loadPanelModule();
  const base = structuredClone(SAMPLE_SNAPSHOT);
  const baseCopy = structuredClone(base);

  // teamStatesPatch: apply (including empty array), dup, gap, cross-epoch ignore
  const tsApply = panel.reducePanelPatch(base, 5, 2, {
    kind: 'teamStatesPatch', contextEpoch: 2, prevSnapshotSeq: 5, snapshotSeq: 6, teamKey: 'OPS', states: [],
  });
  assert.equal(tsApply.action, 'apply');
  assert.equal(tsApply.snapshotSeq, 6);
  assert.deepEqual(JSON.parse(JSON.stringify(tsApply.snapshot.teamStates.OPS)), []);
  assert.equal(tsApply.snapshot.teamStatesStatus.OPS, 'loaded');
  assert.deepEqual(base, baseCopy, 'reducePanelPatch must not mutate input');

  assert.equal(panel.reducePanelPatch(base, 5, 2, { kind: 'teamStatesPatch', contextEpoch: 2, prevSnapshotSeq: 4, snapshotSeq: 5, teamKey: 'OPS', states: [] }).action, 'dup');
  assert.equal(panel.reducePanelPatch(base, 5, 2, { kind: 'teamStatesPatch', contextEpoch: 2, prevSnapshotSeq: 6, snapshotSeq: 7, teamKey: 'OPS', states: [] }).action, 'gap');
  assert.equal(panel.reducePanelPatch(base, 5, 2, { kind: 'teamStatesPatch', contextEpoch: 1, prevSnapshotSeq: 5, snapshotSeq: 6, teamKey: 'OPS', states: [] }).action, 'ignore');

  // issueStatePatch: apply, dup, gap, cross-epoch ignore
  const stObj = { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' };
  const isApply = panel.reducePanelPatch(base, 5, 2, {
    kind: 'issueStatePatch', contextEpoch: 2, prevSnapshotSeq: 5, snapshotSeq: 6, issueId: 'issue-111', state: stObj, removedFromOpen: false,
  });
  assert.equal(isApply.action, 'apply');
  assert.equal(isApply.snapshotSeq, 6);
  assert.equal(isApply.snapshot.counts.started, 2);

  assert.equal(panel.reducePanelPatch(base, 5, 2, { kind: 'issueStatePatch', contextEpoch: 2, prevSnapshotSeq: 4, snapshotSeq: 5, issueId: 'issue-111', state: stObj }).action, 'dup');
  assert.equal(panel.reducePanelPatch(base, 5, 2, { kind: 'issueStatePatch', contextEpoch: 2, prevSnapshotSeq: 7, snapshotSeq: 8, issueId: 'issue-111', state: stObj }).action, 'gap');
  assert.equal(panel.reducePanelPatch(base, 5, 2, { kind: 'issueStatePatch', contextEpoch: 3, prevSnapshotSeq: 5, snapshotSeq: 6, issueId: 'issue-111', state: stObj }).action, 'ignore');
});

test('computeDropdownPosition keeps 2px flush gap, flips above when needed, and guarantees zero overlap & zero overflow even at viewportH=120', () => {
  const { panel } = loadPanelModule();
  const overlapArea = (a, b) => {
    const xOverlap = Math.max(0, Math.min(a.right, b.left + b.width) - Math.max(a.left, b.left));
    const yOverlap = Math.max(0, Math.min(a.bottom, b.top + b.height) - Math.max(a.top, b.top));
    return xOverlap * yOverlap;
  };

  const r1 = { left: 12, right: 140, top: 40, bottom: 64, width: 128, height: 24 };
  const p1 = panel.computeDropdownPosition(r1, 160, 140, 280, 600);
  assert.equal(p1.placement, 'bottom');
  assert.equal(p1.top, r1.bottom + 2);
  assert.equal(overlapArea(r1, p1), 0);

  const r2 = { left: 100, right: 270, top: 540, bottom: 564, width: 170, height: 24 };
  const p2 = panel.computeDropdownPosition(r2, 200, 180, 280, 600);
  assert.equal(p2.placement, 'top');
  assert.equal(p2.top + p2.height, r2.top - 2);
  assert.equal(overlapArea(r2, p2), 0);
  assert.ok(p2.left >= 6 && p2.left + p2.width <= 280 - 6);

  const r3 = { left: 20, right: 200, top: 50, bottom: 74, width: 180, height: 24 };
  const p3 = panel.computeDropdownPosition(r3, 180, 220, 260, 120);
  assert.equal(overlapArea(r3, p3), 0);
  assert.ok(p3.top >= 6 && p3.top + p3.height <= 120 - 6 && p3.left >= 6 && p3.left + p3.width <= 260 - 6);
});

test('interactive DOM sandbox: single-instance dropdown mutual exclusion, keyboard navigation, Esc close, and unknown event preservation', () => {
  const { panel, els, makeEl, getStateHandler, emitKey } = makeInteractiveSandbox(
    async () => ({ contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: SAMPLE_SNAPSHOT, defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' }),
  );

  const trigA = makeEl('trig-a', 'button');
  const trigB = makeEl('trig-b', 'button');
  const chosen = [];
  panel.openDropdown(trigA, [{ value: 'a1', label: 'Alpha' }, { value: 'a2', label: 'Beta' }], 'a1', (v) => chosen.push(v));
  assert.equal(trigA.getAttribute('aria-expanded'), 'true');
  assert.equal(els.get('dd-portal').classList.contains('open'), true);

  panel.openDropdown(trigB, [{ value: 'b1', label: 'One' }, { value: 'b2', label: 'Two' }], 'b1', (v) => chosen.push(v));
  assert.equal(trigA.getAttribute('aria-expanded'), 'false');
  assert.equal(trigB.getAttribute('aria-expanded'), 'true');

  emitKey('ArrowDown');
  emitKey('Enter');
  assert.deepEqual(chosen, ['b2']);
  assert.equal(els.get('dd-portal').classList.contains('open'), false);

  panel.openDropdown(trigB, [{ value: 'b1', label: 'One' }], 'b1', (v) => chosen.push(v));
  emitKey('Escape');
  assert.equal(els.get('dd-portal').classList.contains('open'), false);
  assert.equal(trigB.getAttribute('aria-expanded'), 'false');

  // Unknown event kind (e.g. retired syncStatus) must NOT wipe rendered snapshot cards
  const stateHandler = getStateHandler();
  stateHandler({ kind: 'snapshot', contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: SAMPLE_SNAPSHOT, defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
  assert.ok(els.get('app').innerHTML.includes('CHX-108'));
  stateHandler({ kind: 'syncStatus', contextEpoch: 1, ok: false, message: 'legacy' });
  assert.ok(els.get('app').innerHTML.includes('CHX-108'), 'unknown event must not wipe snapshot');
});

test('CHX-111 v3 F1 DOM sandbox: T1-3 first load (both patch orders), T1-4 retry, T1-5 Esc late response, T1-6 switch button, T1-7 empty states, T1-8 gap resync', async () => {
  const threeStates = [
    { id: 's1', name: 'Backlog', stateType: 'backlog', color: '#8a8f98', position: 0 },
    { id: 's2', name: 'Todo', stateType: 'unstarted', color: '#eab308', position: 1 },
    { id: 's3', name: 'In Progress', stateType: 'started', color: '#22c55e', position: 2 },
  ];
  const makeMissingSnap = () => ({
    ...structuredClone(SAMPLE_SNAPSHOT),
    teamStates: {},
    teamStatesStatus: { CHX: 'missing' },
  });
  const countOptions = (html) => (html.match(/role="option"/g) || []).length;

  // T1-3 (both patch-before-RPC and patch-after-RPC orders)
  for (const patchFirst of [true, false]) {
    let pendingTs = null;
    const { els, makeEl, getStateHandler } = makeInteractiveSandbox((method) => {
      if (method === 'linearIssues.getState') return Promise.resolve({ contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: makeMissingSnap(), defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
      if (method === 'linearIssues.getTeamStates') return new Promise((r) => { pendingTs = r; });
      return Promise.resolve({ ok: true });
    });
    await flushMicrotasks();
    const trig = makeEl('st-btn', 'button', { dd: 'status', issueId: 'issue-108' });
    els.get('app').dispatch('click', { target: trig, stopPropagation() {} });
    await flushMicrotasks();
    assert.ok(pendingTs);

    const patchMsg = { kind: 'teamStatesPatch', contextEpoch: 1, prevSnapshotSeq: 1, snapshotSeq: 2, teamKey: 'CHX', states: threeStates };
    const rpcRes = { ok: true, teamKey: 'CHX', states: threeStates, prevSnapshotSeq: 1, snapshotSeq: 2 };
    if (patchFirst) { getStateHandler()(patchMsg); pendingTs(rpcRes); }
    else { pendingTs(rpcRes); await flushMicrotasks(); getStateHandler()(patchMsg); }
    await flushMicrotasks();

    assert.equal(els.get('dd-portal').classList.contains('open'), true, `patchFirst=${patchFirst}: portal must stay open`);
    assert.equal(countOptions(els.get('dd-portal').innerHTML), 3, `patchFirst=${patchFirst}: must render 3 options`);
    assert.equal(trig.getAttribute('aria-expanded'), 'true');
  }

  // T1-4: failure shows Retry -> clicking Retry loads 3 options
  let attempt = 0;
  const { els: els4, makeEl: mk4 } = makeInteractiveSandbox((method) => {
    if (method === 'linearIssues.getState') return Promise.resolve({ contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: makeMissingSnap(), defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
    if (method === 'linearIssues.getTeamStates') {
      attempt += 1;
      if (attempt === 1) return Promise.resolve({ ok: false, message: 'Temporary error' });
      return Promise.resolve({ ok: true, teamKey: 'CHX', states: threeStates, prevSnapshotSeq: 1, snapshotSeq: 2 });
    }
    return Promise.resolve({ ok: true });
  });
  await flushMicrotasks();
  const trig4 = mk4('st-btn-4', 'button', { dd: 'status', issueId: 'issue-108' });
  els4.get('app').dispatch('click', { target: trig4, stopPropagation() {} });
  await flushMicrotasks();
  assert.ok(els4.get('dd-portal').innerHTML.includes('data-dd-retry="1"'));
  const retryBtn = mk4('retry-btn', 'button', { ddRetry: '1' });
  els4.get('dd-portal').dispatch('click', { target: retryBtn });
  await flushMicrotasks();
  assert.equal(els4.get('dd-portal').classList.contains('open'), true);
  assert.equal(countOptions(els4.get('dd-portal').innerHTML), 3);
  assert.equal(trig4.getAttribute('aria-expanded'), 'true');

  // T1-5: Esc while loading -> late response keeps closed, second click uses cached states (no 2nd RPC)
  let tsCalls5 = 0;
  let resolveTs5 = null;
  const { els: els5, makeEl: mk5, emitKey: emitKey5 } = makeInteractiveSandbox((method) => {
    if (method === 'linearIssues.getState') return Promise.resolve({ contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: makeMissingSnap(), defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
    if (method === 'linearIssues.getTeamStates') { tsCalls5 += 1; return new Promise((r) => { resolveTs5 = r; }); }
    return Promise.resolve({ ok: true });
  });
  await flushMicrotasks();
  const trig5 = mk5('st-btn-5', 'button', { dd: 'status', issueId: 'issue-108' });
  els5.get('app').dispatch('click', { target: trig5, stopPropagation() {} });
  await flushMicrotasks();
  emitKey5('Escape');
  assert.equal(els5.get('dd-portal').classList.contains('open'), false);
  resolveTs5({ ok: true, teamKey: 'CHX', states: threeStates, prevSnapshotSeq: 1, snapshotSeq: 2 });
  await flushMicrotasks();
  assert.equal(els5.get('dd-portal').classList.contains('open'), false, 'T1-5: late response after Esc must not reopen');
  els5.get('app').dispatch('click', { target: trig5, stopPropagation() {} });
  await flushMicrotasks();
  assert.equal(tsCalls5, 1, 'T1-5: second click must reuse merged states without 2nd RPC');
  assert.equal(countOptions(els5.get('dd-portal').innerHTML), 3);

  // T1-6: switch to Agent dropdown while loading -> late status response preserves Agent menu
  let resolveTs6 = null;
  const { els: els6, makeEl: mk6 } = makeInteractiveSandbox((method) => {
    if (method === 'linearIssues.getState') return Promise.resolve({ contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: makeMissingSnap(), defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
    if (method === 'linearIssues.getTeamStates') return new Promise((r) => { resolveTs6 = r; });
    return Promise.resolve({ ok: true });
  });
  await flushMicrotasks();
  const trig6 = mk6('st-btn-6', 'button', { dd: 'status', issueId: 'issue-108' });
  const agentBtn6 = mk6('ag-btn-6', 'button', { dd: 'agent', issueId: 'issue-111' });
  els6.get('app').dispatch('click', { target: trig6, stopPropagation() {} });
  await flushMicrotasks();
  els6.get('app').dispatch('click', { target: agentBtn6, stopPropagation() {} });
  await flushMicrotasks();
  resolveTs6({ ok: true, teamKey: 'CHX', states: threeStates, prevSnapshotSeq: 1, snapshotSeq: 2 });
  await flushMicrotasks();
  assert.ok(els6.get('dd-portal').innerHTML.includes('Claude Code'), 'T1-6: Agent menu must remain open');

  // T1-7: empty states [] shows "No workflow states available." with 0 options
  const { els: els7, makeEl: mk7 } = makeInteractiveSandbox((method) => {
    if (method === 'linearIssues.getState') return Promise.resolve({ contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: makeMissingSnap(), defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
    if (method === 'linearIssues.getTeamStates') return Promise.resolve({ ok: true, teamKey: 'CHX', states: [], prevSnapshotSeq: 1, snapshotSeq: 2 });
    return Promise.resolve({ ok: true });
  });
  await flushMicrotasks();
  const trig7 = mk7('st-btn-7', 'button', { dd: 'status', issueId: 'issue-108' });
  els7.get('app').dispatch('click', { target: trig7, stopPropagation() {} });
  await flushMicrotasks();
  assert.ok(els7.get('dd-portal').innerHTML.includes('No workflow states available.'));
  assert.equal(countOptions(els7.get('dd-portal').innerHTML), 0);

  // T1-8: gap in teamStatesPatch triggers exactly 1 getState resync and applies result
  let getStateCount8 = 0;
  const { els: els8, getStateHandler: gsh8 } = makeInteractiveSandbox((method) => {
    if (method === 'linearIssues.getState') {
      getStateCount8 += 1;
      if (getStateCount8 === 1) return Promise.resolve({ contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: makeMissingSnap(), defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
      const healed = structuredClone(SAMPLE_SNAPSHOT);
      healed.matchedLinearProject.name = 'healed-project';
      return Promise.resolve({ contextEpoch: 1, snapshotSeq: 4, loading: false, snapshot: healed, defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
    }
    return Promise.resolve({ ok: true });
  });
  await flushMicrotasks();
  assert.equal(getStateCount8, 1);
  gsh8()({ kind: 'teamStatesPatch', contextEpoch: 1, prevSnapshotSeq: 3, snapshotSeq: 4, teamKey: 'CHX', states: threeStates });
  await flushMicrotasks();
  assert.equal(getStateCount8, 2, 'T1-8: gap must trigger 1 getState resync');
  assert.ok(els8.get('app').innerHTML.includes('healed-project'));
});

test('CHX-111 v3 requestResync guards and handleStatusSelection missing-seq / cross-epoch behavior', async () => {
  // 1. requestResync: epoch switch drops old resync; lower seq drops; higher gap while in-flight retries at most once (<=2)
  let initDone = false;
  const pendingGets = [];
  const { els, getStateHandler } = makeInteractiveSandbox((method) => {
    if (method === 'linearIssues.getState') {
      if (!initDone) {
        initDone = true;
        return Promise.resolve({ contextEpoch: 1, snapshotSeq: 2, loading: false, snapshot: SAMPLE_SNAPSHOT, defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
      }
      return new Promise((r) => pendingGets.push(r));
    }
    return Promise.resolve({ ok: true });
  });
  await flushMicrotasks();

  // Trigger gap to seq=5, while in flight trigger gap to seq=8 -> first returns seq=5, retries once for seq=8 (total <= 2)
  getStateHandler()({ kind: 'teamStatesPatch', contextEpoch: 1, prevSnapshotSeq: 4, snapshotSeq: 5, teamKey: 'CHX', states: [] });
  getStateHandler()({ kind: 'teamStatesPatch', contextEpoch: 1, prevSnapshotSeq: 7, snapshotSeq: 8, teamKey: 'CHX', states: [] });
  await flushMicrotasks();
  assert.equal(pendingGets.length, 1);
  // Lower seq (1 < 2) must be ignored
  const staleSnap = structuredClone(SAMPLE_SNAPSHOT);
  staleSnap.matchedLinearProject.name = 'stale-should-ignore';
  pendingGets.shift()({ contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: staleSnap, defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
  await flushMicrotasks();
  assert.equal(els.get('app').innerHTML.includes('stale-should-ignore'), false, 'lower seq resync must be dropped');
  assert.equal(pendingGets.length, 1, 'higher pending gap triggers 1 retry (total 2)');

  // Loading bumps epoch to 2 before retry resolves -> old epoch resync must be dropped
  getStateHandler()({ kind: 'loading', contextEpoch: 2, snapshotSeq: 9 });
  const oldEpochSnap = structuredClone(SAMPLE_SNAPSHOT);
  oldEpochSnap.matchedLinearProject.name = 'old-epoch-leak';
  pendingGets.shift()({ contextEpoch: 1, snapshotSeq: 8, loading: false, snapshot: oldEpochSnap, defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
  await flushMicrotasks();
  assert.equal(els.get('app').innerHTML.includes('old-epoch-leak'), false, 'cross-epoch resync must be dropped');
  assert.equal(pendingGets.length, 0, 'must not exceed 2 getState calls');

  // 2. handleStatusSelection: RPC ok WITHOUT snapshotSeq does NOT locally move card and triggers 1 getState; cross-epoch error suppresses toast
  let getStateCalls2 = 0;
  let pendingUpd2 = null;
  const { els: els2, makeEl: mk2, getStateHandler: gsh2 } = makeInteractiveSandbox((method) => {
    if (method === 'linearIssues.getState') {
      getStateCalls2 += 1;
      return Promise.resolve({ contextEpoch: 1, snapshotSeq: 1, loading: false, snapshot: SAMPLE_SNAPSHOT, defaultAgent: 'antigravity', keyProtectionStatus: 'os-keyring' });
    }
    if (method === 'linearIssues.updateIssueState') return new Promise((r) => { pendingUpd2 = r; });
    return Promise.resolve({ ok: true });
  });
  await flushMicrotasks();
  assert.equal(getStateCalls2, 1);

  const stTrig = mk2('st-trig', 'button', { dd: 'status', issueId: 'issue-111' });
  els2.get('app').dispatch('click', { target: stTrig, stopPropagation() {} });
  await flushMicrotasks();
  // Pick index 2 ('In Progress') from SAMPLE_SNAPSHOT.teamStates.CHX
  const optBtn = mk2('opt-2', 'button', { ddIdx: '2' });
  els2.get('dd-portal').dispatch('click', { target: optBtn });
  await flushMicrotasks();
  assert.ok(pendingUpd2);

  // Resolve WITHOUT snapshotSeq -> must NOT move card locally, must call getState once
  pendingUpd2({ ok: true, state: { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' }, removedFromOpen: false });
  await flushMicrotasks();
  assert.equal(getStateCalls2, 2, 'missing snapshotSeq must trigger 1 getState resync');

  // Cross-epoch failure must NOT show old error toast
  els2.get('app').dispatch('click', { target: stTrig, stopPropagation() {} });
  await flushMicrotasks();
  els2.get('dd-portal').dispatch('click', { target: optBtn });
  await flushMicrotasks();
  gsh2()({ kind: 'loading', contextEpoch: 2, snapshotSeq: 2 });
  pendingUpd2({ ok: false, message: 'old epoch failure' });
  await flushMicrotasks();
  assert.equal(els2.get('toast-bar').innerHTML.includes('old epoch failure'), false, 'cross-epoch failure must not show toast');
});

test('CHX-114 build is deterministic and all production files are below 760 lines',async()=>{
 const {execFileSync}=await import('node:child_process');
 for(const sub of ['panel-src','scripts','rust/src']){
   for(const name of fs.readdirSync(path.join(BACKEND_ROOT,sub),{recursive:true})){
     const file=path.join(BACKEND_ROOT,sub,name);
     if(fs.statSync(file).isFile())assert.ok(fs.readFileSync(file,'utf8').trimEnd().split('\n').length<760,name);
   }
 }
 for(const fp of [
   PANEL_HTML_PATH,
   ...fs.readdirSync(path.join(MOCHAN_BAR_PLUGIN_ROOT,'src'))
     .filter(f=>f.startsWith('linear-')&&f.endsWith('.mjs'))
     .map(f=>path.join(MOCHAN_BAR_PLUGIN_ROOT,'src',f)),
 ]){
   assert.ok(fs.readFileSync(fp,'utf8').trimEnd().split('\n').length<760,fp);
 }
 const build=path.join(BACKEND_ROOT,'scripts/build-panel.mjs');
 for(let i=0;i<2;i++)execFileSync(process.execPath,[build,'--check']);
});
test('CHX-114/132 compact card, create controls, adaptive dropdown bounds and workspace-first ordering',()=>{
 const {panel,html}=loadPanelModule();
 const snap=structuredClone(SAMPLE_SNAPSHOT);snap.canMutateStates=true;
 const card=panel.renderSnapshotHtml({snapshot:snap});
 for(const word of ['Open in Linear','Description','Add to Chat','Linear','Chat','edit-priority','edit-assignee','edit-milestone','create-issue'])assert.ok(card.includes(word),word);
 for(const removed of ['Linear ↗','Copy ID','Copy Branch','data-action="copy"'])assert.ok(!card.includes(removed),removed);
 assertAllButtonsAccessibleWithTooltip(card,'cards');
 assert.ok(/repeat\(3,\s*minmax\(0,\s*1fr\)\)/.test(html)&&/container-type:\s*inline-size/.test(html)&&/@container\s*\(max-width:\s*300px\)/.test(html));
 assert.ok(!/repeat\(4,\s*minmax/.test(html));
 const noUrlSnap=structuredClone(snap);noUrlSnap.groups[0].issues[0].url='javascript:bad()';
 const noUrlHtml=panel.renderSnapshotHtml({snapshot:noUrlSnap});
 assert.match(noUrlHtml,/data-action="open-url"[^>]*disabled/);
 const cli=panel.renderSnapshotHtml({snapshot:{...snap,supportsMilestones:false,dataSource:'orca_cli'}});
 assert.match(cli,/data-dd="edit-milestone"[^>]*Requires Linear Personal API Key[^>]*disabled/);
 assert.ok(panel.renderSnapshotHtml({snapshot:{...snap,mappingStatus:'unmapped'}}).includes('+ Create Issue'));
 const bounds={left:22,right:82},pos=panel.computeDropdownPosition({top:160,bottom:180,left:55,width:24},320,80,240,200,bounds);
 assert.equal(pos.left,22);assert.equal(pos.width,60);assert.equal(pos.bottom,42);
 const a={priority:4,isCurrentWorkspace:true},b={priority:1,isCurrentWorkspace:false};
 assert.equal([a,b].sort(panel.compareIssuesInGroup)[0],a);
});
test('CHX-114 complete deferred descriptions are read to done, never silently truncated',async()=>{
 const {panel}=loadPanelModule();
 let n=0;
 const value=await panel.readDescription({descriptionDeferred:true},async()=>({ok:true,text:'汉',nextOffsetBytes:++n*3,done:n===20}));
 assert.equal(value.description,'汉'.repeat(20));
 const large=await panel.readDescription({descriptionDeferred:true},async()=>({ok:true,text:'',nextOffsetBytes:1,totalBytes:4200000,done:false}));
 assert.ok(large.exceeded);
});

test('CHX-114 rendered iframe: native-copy RPC, local description, priority, keyboard create and attachment failure lock',async()=>{
  const snap=structuredClone(SAMPLE_SNAPSHOT);snap.canMutateStates=true;snap.canCreateIssues=true;
  snap.groups[0].issues[0].description='Full description <b>literal</b>';
  const calls=[],state={contextEpoch:5,snapshotSeq:1,snapshot:snap};
  const ui=makeInteractiveSandbox(async(name,args,options)=>{
    calls.push({name,args,options});
    if(name==='linearIssues.getState')return state;
    if(name==='linearIssues.createIssue')return {ok:true,issue:{id:'created',identifier:'DEV-9'}};
    if(name==='linearIssues.attachToIssue')return {ok:false};
    return {ok:true};
  });
  await flushMicrotasks();
  const el=id=>ui.els.get(id),click=attrs=>el('app').dispatch('click',{target:ui.makeEl('action','button',attrs),stopPropagation(){}});
  click({action:'detail',issueId:'issue-108'});await flushMicrotasks();
  assert.ok(el('app').innerHTML.includes('Full description &lt;b&gt;literal&lt;/b&gt;'));
  assert.equal(calls.length,1,'inline description requires no issue-detail');
  click({action:'add-to-chat',issueId:'issue-108'});await flushMicrotasks();
  assert.equal(calls.at(-1).name,'linearIssues.addToChat');
  assert.equal(calls.at(-1).args.panelEpoch,5);
  assert.equal(calls.at(-1).args.issueId,'issue-108');
  click({dd:'edit-priority',issueId:'issue-108'});ui.emitKey('Home');ui.emitKey('Enter');await flushMicrotasks();
  assert.equal(calls.at(-1).name,'linearIssues.updateIssueField');assert.equal(calls.at(-1).args.priority,0);
  click({action:'create-issue'});await flushMicrotasks();
  assert.ok(el('create-modal').classList.contains('open'));
  for(const key of ['Team','Status','Priority','Assignee','Labels','Project','Milestone','Parent'])assert.ok(el('draft-options').innerHTML.includes(key));
  el('draft-title').value='Fixture';el('draft-description').value='## Content';el('draft-links').value='https://example.org';
  const enter=()=>el('create-modal').dispatch('keydown',{key:'Enter',metaKey:true,preventDefault(){}});
  enter();enter();await flushMicrotasks();enter();await flushMicrotasks();
  const created=calls.filter(x=>x.name==='linearIssues.createIssue');assert.equal(created.length,1);
  assert.equal(created[0].args.projectId,'lin-proj-1');assert.equal(created[0].args.description,'## Content');
  assert.equal(created[0].options.timeoutMs,115000);assert.equal(calls.at(-1).options.timeoutMs,45000);
  assert.match(el('draft-info').textContent,/DEV-9 created.+failed/);assert.equal(el('draft-submit').hidden,true);
  el('create-modal').dispatch('keydown',{key:'Escape',preventDefault(){}});
  assert.equal(el('create-modal').classList.contains('open'),false);
});

// Exercise the generated iframe and its delegated card actions, not the panel source in isolation.
test('CHX-119 search uses title case for ID, Title and State', () => {
  const { html } = loadPanelModule();
  const input = html.match(/<input id="inp-search"[^>]*>/)?.[0] || '';
  assert.match(input, /placeholder="Filter ID, Title, State\.\.\."/);
  assert.ok(!html.includes('Filter ID, title, state...'));
});

async function openChatPanel(request) {
  const state = { contextEpoch: 5, snapshotSeq: 1, snapshot: structuredClone(SAMPLE_SNAPSHOT) };
  let now = 0;
  const pending = new Map();
  const ui = makeInteractiveSandbox(async (name, input, options) => name === 'linearIssues.getState' ? state : request(name, input, options), {
    setTimeout(fn, delay) { pending.set(fn, now + delay); return fn; },
    clearTimeout(fn) { pending.delete(fn); },
  });
  const tick = ms => {
    now += ms;
    for (const [fn, deadline] of [...pending]) {
      if (now >= deadline) { pending.delete(fn); fn(); }
    }
  };
  await flushMicrotasks();
  const el = id => ui.els.get(id);
  const click = async (issueId = 'issue-108', action = 'add-to-chat') => {
    el('app').dispatch('click', { target: ui.makeEl('action', 'button', { action, issueId }), stopPropagation() {} });
    await flushMicrotasks();
  };
  const button = (issueId = 'issue-108') => extractButtons(el('app').innerHTML).find(({attrs}) =>
    attrs.includes('data-action="add-to-chat"') && attrs.includes('data-issue-id="' + issueId + '"'));
  const noBanner = () => {
    assert.equal(el('toast-bar').innerHTML, '');
    assert.notEqual(el('toast-bar').style.display, 'block');
    assert.ok(!el('copy-fallback').classList.contains('open'));
  };
  return { ui, el, click, button, state, noBanner, tick, publish: ui.getStateHandler() };
}

test('CHX-132 add-to-chat success shows Adding… then Added ✓ for 1500ms, clears old Added ✓ on retry, and updates mounted button without closing dropdown', async () => {
  let resolveReq;
  const { ui, el, click, button, noBanner, tick } = await openChatPanel(() => new Promise(r => { resolveReq = r; }));
  assert.ok(button().inner.includes('Add to Chat') && button().inner.includes('>Chat<'));
  const p1 = click('issue-108');
  await flushMicrotasks();
  assert.ok(button().inner.includes('Adding…'));
  resolveReq({ ok: true, targetKind: 'native_chat' });
  await p1;
  await flushMicrotasks();
  noBanner();
  assert.ok(button().inner.includes('Added ✓'));

  // Retry while Added ✓ is active clears old feedback immediately to Adding…
  const p2 = click('issue-108');
  await flushMicrotasks();
  assert.ok(button().inner.includes('Adding…') && !button().inner.includes('Added ✓'));
  resolveReq({ ok: true, targetKind: 'terminal' });
  await p2;
  await flushMicrotasks();
  assert.ok(button().inner.includes('Added ✓'));

  // Expiry updates mounted button in-place without closing an open dropdown
  const mounted = ui.makeEl('btn-add', 'button', { action: 'add-to-chat', issueId: 'issue-108' });
  mounted.innerHTML = button().inner;
  el('app').querySelectorAll = () => [mounted];
  const trigger = ui.makeEl('trigger', 'button', { dd: 'agent' });
  ui.panel.openDropdown(trigger, [{ value: 'a', label: 'A' }], 'a', () => {});
  tick(1500);
  assert.ok(mounted.innerHTML.includes('Add to Chat'));
  assert.equal(mounted.disabled, false);
  assert.ok(el('dd-portal').classList.contains('open'));
});

test('CHX-132 add-to-chat handles rejection, timeout, stale response, and never opens copy-fallback', async () => {
  let mode = 'reject';
  const { el, click, button } = await openChatPanel(() => {
    if (mode === 'reject') return Promise.reject(new Error('timeout'));
    if (mode === 'bizfail') return Promise.resolve({ ok: false, reason: 'no_active_chat', message: 'Focus a chat tab.' });
    return Promise.resolve({ ok: false, stale: true });
  });

  await click('issue-108');
  assert.match(el('toast-bar').innerHTML, /Could not insert CHX-108 into chat input/);
  assert.equal(el('copy-fallback').classList.contains('open'), false);
  assert.ok(button().inner.includes('Add to Chat'));
  assert.equal(button().attrs.includes('disabled'), false);

  mode = 'bizfail';
  await click('issue-108');
  assert.match(el('toast-bar').innerHTML, /Focus a chat tab\./);
  assert.equal(el('copy-fallback').classList.contains('open'), false);

  mode = 'stale';
  el('toast-bar').innerHTML = '';
  el('toast-bar').style.display = 'none';
  await click('issue-108');
  assert.equal(el('toast-bar').innerHTML, '', 'stale response must not show toast');
});

test('CHX-132 same-epoch loading resets activeAddChatReq so late reject or business failure never pollutes new view toast or button', async () => {
  for (const kind of ['reject', 'bizfail']) {
    let settleFirst;
    const { el, click, button, publish, state } = await openChatPanel(() => new Promise((resolve, reject) => {
      settleFirst = { resolve, reject };
    }));
    const p = click('issue-108');
    await flushMicrotasks();
    assert.ok(button().inner.includes('Adding…'));

    // Same epoch (5) loading event clears view and activeAddChatReq, then fresh snapshot arrives
    publish({ kind: 'loading', contextEpoch: 5, snapshotSeq: 2 });
    publish({ ...state, contextEpoch: 5, snapshotSeq: 3 });
    assert.ok(button().inner.includes('Add to Chat'));
    assert.equal(el('toast-bar').innerHTML, '');

    if (kind === 'reject') settleFirst.reject(new Error('old timeout'));
    else settleFirst.resolve({ ok: false, message: 'old error' });
    await p;
    await flushMicrotasks();

    assert.equal(el('toast-bar').innerHTML, '', `same-epoch loading + late ${kind} must not show old error`);
    assert.ok(button().inner.includes('Add to Chat'), `same-epoch loading + late ${kind} must keep fresh button intact`);
    assert.equal(button().attrs.includes('disabled'), false);
  }
});

// Tests panel-internal mousedown delegation & inner <span> closest() bubbling only;
// does not infer host <webview> focus preservation behavior.
test('CHX-132 mousedown delegation calls preventDefault only for add-to-chat button and its inner span', async () => {
  const { ui, el } = await openChatPanel(() => ({ ok: true }));
  const addBtn = ui.makeEl('btn-add', 'button', { action: 'add-to-chat', issueId: 'issue-108' });
  const innerSpan = {
    closest: (sel) => (sel === 'button[data-action]' ? addBtn : null),
  };
  const detailBtn = ui.makeEl('btn-detail', 'button', { action: 'detail', issueId: 'issue-108' });

  let prevented = 0;
  el('app').dispatch('mousedown', { target: addBtn, preventDefault() { prevented += 1; } });
  assert.equal(prevented, 1, 'add-to-chat button itself must call preventDefault once');

  el('app').dispatch('mousedown', { target: innerSpan, preventDefault() { prevented += 1; } });
  assert.equal(prevented, 2, 'inner span inside add-to-chat button must call preventDefault once');

  el('app').dispatch('mousedown', { target: detailBtn, preventDefault() { prevented += 1; } });
  assert.equal(prevented, 2, 'detail button must not call preventDefault');
});
