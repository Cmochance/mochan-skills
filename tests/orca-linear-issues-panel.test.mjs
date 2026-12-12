import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const PANEL_HTML_PATH = path.resolve(
  __dirname,
  '../orca-plugins/linear-issues/plugin/panel/index.html',
);
const SAMPLE_SNAPSHOT = JSON.parse(
  fs.readFileSync(
    path.resolve(
      __dirname,
      '../orca-plugins/linear-issues/rust/tests/fixtures/snapshot_v1_sample.json',
    ),
    'utf8',
  ),
);

function loadPanelModule() {
  const html = fs.readFileSync(PANEL_HTML_PATH, 'utf8');
  const match = html.match(/<script\s+id="linear-issues-panel-script">([\s\S]*?)<\/script>/);
  assert.ok(match, 'panel/index.html must contain inline <script id="linear-issues-panel-script">');

  // Ensure CSP compliance: no external script/link tags
  assert.equal(/<script[^>]+src=/i.test(html), false, 'panel HTML must not load external scripts');
  assert.equal(/<link[^>]+href=/i.test(html), false, 'panel HTML must not load external stylesheets');

  const sandbox = {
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
  return sandbox.__linearIssuesPanel;
}

test('panel renders shared fixture, escapes XSS, sanitizes 6-digit hex color, and enforces https://linear.app URL whitelist', () => {
  const panel = loadPanelModule();

  // XSS escaping
  const xssSnap = structuredClone(SAMPLE_SNAPSHOT);
  xssSnap.groups[0].issues[0].title = '<img src=x onerror="alert(1)"> & "quoted"';
  xssSnap.groups[0].issues[0].state.color = 'red;background:url(evil)';
  xssSnap.groups[0].issues[0].url = 'javascript:alert(1)';

  const html = panel.renderSnapshotHtml({
    contextEpoch: 1,
    loading: false,
    snapshot: xssSnap,
    defaultAgent: 'antigravity',
    filters: { query: '', assignee: 'all', milestone: 'all' },
  });

  assert.equal(html.includes('<img src=x'), false, 'raw HTML must be escaped');
  assert.ok(html.includes('&lt;img src=x onerror=&quot;alert(1)&quot;&gt;'));
  assert.ok(html.includes('#8a8f98'), 'invalid color must fall back to #8a8f98');
  assert.equal(html.includes('javascript:alert(1)'), false);

  // Strict https://linear.app external URL whitelist
  assert.equal(panel.isSafeLinearExternalUrl('https://linear.app/acme/issue/CHX-108'), true);
  assert.equal(panel.isSafeLinearExternalUrl('https://linear.app:443/acme/issue/CHX-108'), true);
  assert.equal(panel.isSafeLinearExternalUrl('https://linear.app:8443/acme/issue/CHX-108'), false);
  assert.equal(panel.isSafeLinearExternalUrl('https://user@linear.app/acme/issue/CHX-108'), false);
  assert.equal(panel.isSafeLinearExternalUrl('https://evil.linear.app/acme'), false);
  assert.equal(panel.isSafeLinearExternalUrl('http://linear.app/acme'), false);
  assert.equal(panel.isSafeLinearExternalUrl('linear://issue/CHX-108'), false);

  // 6-digit hex color sanitizer
  assert.equal(panel.sanitizeHexColor('#4EA7FC'), '#4ea7fc');
  assert.equal(panel.sanitizeHexColor('#fff'), '#8a8f98');
  assert.equal(panel.sanitizeHexColor('rgb(1,2,3)'), '#8a8f98');
});

test('panel renders binding_invalid, catalog_truncated, filters, external shell fallback, and clipboard copy fallback', async () => {
  const panel = loadPanelModule();

  // binding_invalid view
  const invalidSnap = {
    ...structuredClone(SAMPLE_SNAPSHOT),
    mappingStatus: 'binding_invalid',
    matchedLinearProject: null,
    groups: [],
  };
  const invalidHtml = panel.renderSnapshotHtml({
    contextEpoch: 2,
    loading: false,
    snapshot: invalidSnap,
    defaultAgent: 'antigravity',
    filters: { query: '', assignee: 'all', milestone: 'all' },
  });
  assert.ok(invalidHtml.includes('data-state="binding_invalid"'));

  // catalog_truncated view
  const truncSnap = {
    ...structuredClone(SAMPLE_SNAPSHOT),
    mappingStatus: 'catalog_truncated',
    workspaceInferenceComplete: false,
    matchedLinearProject: null,
    groups: [],
  };
  const truncHtml = panel.renderSnapshotHtml({
    contextEpoch: 3,
    loading: false,
    snapshot: truncSnap,
    defaultAgent: 'antigravity',
    filters: { query: '', assignee: 'all', milestone: 'all' },
  });
  assert.ok(truncHtml.includes('data-state="catalog_truncated"'));
  assert.ok(truncHtml.includes('50'));

  // Search + milestone filter
  const filtered = panel.filterIssues(SAMPLE_SNAPSHOT, {
    query: 'keyboard',
    assignee: 'all',
    milestone: 'all',
  });
  assert.equal(filtered.length, 1);
  assert.equal(filtered[0].issues[0].identifier, 'CHX-111');

  // External link fallback when orca.shell missing or opened === false
  const fallbacks = [];
  await panel.openExternalSafe('https://linear.app/acme/issue/CHX-108', {}, (v) => fallbacks.push(v));
  assert.equal(fallbacks.length, 1);
  await panel.openExternalSafe(
    'https://linear.app/acme/issue/CHX-108',
    { shell: { openExternal: async () => ({ opened: false, reason: 'cancelled' }) } },
    (v) => fallbacks.push(v),
  );
  assert.equal(fallbacks.length, 2);

  // Clipboard failure triggers readonly copy box fallback
  const copyFallbacks = [];
  await panel.copyTextWithFallback(
    'feat/chx-108',
    { clipboard: { writeText: async () => { throw new Error('denied'); } } },
    (v) => copyFallbacks.push(v),
  );
  assert.deepEqual(copyFallbacks, ['feat/chx-108']);
});

test('F2a: panel renders synthetic source_unavailable snapshot with Retry button for both loading=false and loading=true', () => {
  const panel = loadPanelModule();
  const syntheticFailure = {
    schemaVersion: 1,
    mappingStatus: 'source_unavailable',
    diagnosticCode: 'cli_unavailable',
    groups: [],
    counts: {},
  };

  const htmlIdle = panel.renderSnapshotHtml({ loading: false, snapshot: syntheticFailure });
  assert.match(htmlIdle, /data-state="source_unavailable"/);
  assert.match(htmlIdle, /data-action="refresh"/);
  assert.match(htmlIdle, /Retry/);

  const htmlRetrying = panel.renderSnapshotHtml({ loading: true, snapshot: syntheticFailure });
  assert.match(htmlRetrying, /data-state="source_unavailable"/);
  assert.match(htmlRetrying, /data-action="refresh"/);
  assert.match(htmlRetrying, /Retry/);
  assert.equal(htmlRetrying.includes('data-state="loading"'), false);
});
