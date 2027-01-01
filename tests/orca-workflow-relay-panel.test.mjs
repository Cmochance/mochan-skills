import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');
const PANEL_HTML_PATH = path.resolve(
  REPO_ROOT,
  'orca-plugins/mochan-bar/plugin/panel/workflow-relay/index.html',
);

function makeSampleSnapshot(overrides = {}) {
  return {
    schemaVersion: 1,
    generatedAtMs: 1_798_800_050_000,
    focus: {
      focusedSessionId: 'd55dceb1-b2e8-4292-bb5c-445814036014',
      activeWorktreeId: 'repo-1::/tmp/mochan-skills',
      projectSlug: 'mochan-skills',
      isFocusedMainCoordinator: true,
      isFocusedBotHome: false,
    },
    selectedKey: 'mochan-skills:CHX-224',
    matchTier: 'focused_root',
    instances: [
      {
        key: 'mochan-skills:CHX-224',
        projectSlug: 'mochan-skills',
        issue: 'CHX-224',
        status: 'active',
        currentLabel: '编码实施 · 第 2 跳 · 执行中',
        hopCount: 2,
        updatedAtMs: 1_798_800_050_000,
      },
      {
        key: 'mochan-skills:CHX-169',
        projectSlug: 'mochan-skills',
        issue: 'CHX-169',
        status: 'completed',
        currentLabel: '发布收尾 · 已完成',
        hopCount: 5,
        updatedAtMs: 1_798_700_000_000,
      },
    ],
    activeWorkflow: {
      key: 'mochan-skills:CHX-224',
      projectSlug: 'mochan-skills',
      issue: 'CHX-224',
      branch: 'feat/chx224-workflow-relay-sidebar',
      overallStatus: 'active',
      rootSessionId: 'd55dceb1-b2e8-4292-bb5c-445814036014',
      activeStreamTarget: {
        nodeId: 'relay:54e0055cfc301d58:hop:2',
        sessionId: '11111111-1111-4111-8111-111111111111',
        bot: 'developer',
        sendStartedAtMs: 1_798_800_010_000,
        baselineTurnAtMs: null,
      },
      nodes: [
        {
          nodeId: 'main:kickoff',
          stepNumber: 1,
          kind: 'main_session',
          role: 'coordinator',
          title: '主会话 · 需求讨论与立项',
          subtitle: '已启动工作流 <script>alert(1)</script>',
          state: 'completed',
          badgeText: '已立项',
          badgeTone: 'success',
          defaultExpanded: false,
          startedAtMs: 1_798_800_000_000,
          endedAtMs: 1_798_800_010_000,
          durationMs: 10_000,
          summaryBullets: ['确定 <b>核心架构</b> 方案'],
          jumpTarget: {
            kind: 'main',
            sessionId: 'd55dceb1-b2e8-4292-bb5c-445814036014',
            bot: null,
            worktreeId: 'repo-1::/tmp/mochan-skills',
            buttonLabel: '切回主会话窗口',
          },
        },
        {
          nodeId: 'relay:54e0055cfc301d58:hop:2',
          stepNumber: 2,
          kind: 'relay_bot',
          role: 'developer',
          title: '编码实施 · 第 2 跳',
          subtitle: '实现右侧栏面板',
          state: 'in_progress',
          badgeText: '执行中',
          badgeTone: 'accent',
          defaultExpanded: true,
          startedAtMs: 1_798_800_010_000,
          endedAtMs: null,
          durationMs: null,
          summaryBullets: ['正在运行 TDD 闭环'],
          jumpTarget: {
            kind: 'bot',
            sessionId: '11111111-1111-4111-8111-111111111111',
            bot: 'developer',
            worktreeId: null,
            buttonLabel: '打开 developer 侧聊',
          },
        },
      ],
    },
    statusBar: {
      visible: true,
      text: 'CHX-224 · 执行中 (2/2)',
      tone: 'accent',
      tooltip: 'CHX-224 (mochan-skills)',
    },
    ...overrides,
  };
}

function makeSandbox({ requestImpl, visible = true } = {}) {
  const docListeners = new Map();
  const winListeners = new Map();
  const pluginListeners = new Map();
  const intervals = new Map();
  let nextTimerId = 1;
  let resizeCb = null;

  const makeEl = (id, tag = 'div', dataset = {}) => {
    const elListeners = new Map();
    const attrs = new Map();
    const classes = new Set();
    return {
      id,
      tagName: tag.toUpperCase(),
      style: {},
      dataset: { ...dataset },
      textContent: '',
      _innerHTML: '',
      clientWidth: visible ? 320 : 0,
      clientHeight: visible ? 600 : 0,
      scrollHeight: 400,
      scrollTop: 0,
      get innerHTML() {
        return this._innerHTML;
      },
      set innerHTML(v) {
        this._innerHTML = String(v);
      },
      classList: {
        add: (...c) => c.forEach((x) => classes.add(x)),
        remove: (...c) => c.forEach((x) => classes.delete(x)),
        toggle: (c, force) =>
          force === undefined
            ? classes.has(c)
              ? classes.delete(c)
              : classes.add(c)
            : force
              ? classes.add(c)
              : classes.delete(c),
        contains: (c) => classes.has(c),
      },
      setAttribute: (k, v) => attrs.set(k, String(v)),
      getAttribute: (k) => attrs.get(k) ?? null,
      removeAttribute: (k) => attrs.delete(k),
      focus() {},
      contains() {
        return false;
      },
      getBoundingClientRect: () => ({
        left: 10,
        right: 230,
        top: 8,
        bottom: 34,
        width: 220,
        height: 26,
      }),
      addEventListener(ev, fn) {
        if (!elListeners.has(ev)) elListeners.set(ev, []);
        elListeners.get(ev).push(fn);
      },
      dispatch(ev, payload) {
        for (const fn of elListeners.get(ev) || []) fn(payload);
      },
      closest(sel) {
        if (sel === 'button[data-dd-idx]' && this.dataset.ddIdx !== undefined) return this;
        if (sel === 'button[data-action]' && this.dataset.action) return this;
        if (sel === '#dd-portal' && this.id === 'dd-portal') return this;
        if (sel === '#btn-instance' && this.id === 'btn-instance') return this;
        return null;
      },
    };
  };

  const els = new Map();
  for (const id of [
    'app',
    'status-dot',
    'btn-instance',
    'lbl-instance',
    'btn-refresh',
    'dd-portal',
    'notice-bar',
  ]) {
    els.set(id, makeEl(id));
  }
  const docEl = makeEl('html', 'html');

  const sandbox = {
    innerWidth: 320,
    innerHeight: 600,
    crypto: globalThis.crypto,
    console,
    URL,
    ResizeObserver: class {
      constructor(cb) {
        resizeCb = cb;
      }
      observe() {}
      disconnect() {}
    },
    setInterval(fn, ms) {
      const id = nextTimerId++;
      intervals.set(id, { fn, ms });
      return id;
    },
    clearInterval(id) {
      intervals.delete(id);
    },
    setTimeout,
    clearTimeout,
    document: {
      visibilityState: visible ? 'visible' : 'hidden',
      documentElement: docEl,
      body: makeEl('body', 'body'),
      getElementById: (id) => els.get(id) || null,
      addEventListener(ev, fn) {
        if (!docListeners.has(ev)) docListeners.set(ev, []);
        docListeners.get(ev).push(fn);
      },
    },
    addEventListener(ev, fn) {
      if (!winListeners.has(ev)) winListeners.set(ev, []);
      winListeners.get(ev).push(fn);
    },
    orca: {
      on() {},
      plugin: {
        on(ev, fn) {
          pluginListeners.set(ev, fn);
        },
        request: requestImpl || (async () => ({ ok: true })),
      },
    },
  };
  sandbox.window = sandbox;
  sandbox.globalThis = sandbox;

  const html = fs.readFileSync(PANEL_HTML_PATH, 'utf8');
  const match = html.match(/<script\s+id="workflow-relay-panel-script">([\s\S]*?)<\/script>/);
  assert.ok(match, 'workflow-relay/index.html must contain inline script');
  vm.runInNewContext(match[1], sandbox, { filename: 'workflow-relay/index.html' });
  assert.ok(sandbox.__workflowRelayPanel, 'must export __workflowRelayPanel');

  return {
    html,
    panel: sandbox.__workflowRelayPanel,
    sandbox,
    els,
    docEl,
    intervals,
    emitDoc: (ev, payload = {}) => {
      for (const fn of docListeners.get(ev) || []) fn(payload);
    },
    emitWin: (ev, payload = {}) => {
      for (const fn of winListeners.get(ev) || []) fn(payload);
    },
    emitPlugin: (ev, payload) => pluginListeners.get(ev)?.(payload),
    triggerResize: () => resizeCb?.(),
  };
}

test('workflow-relay/index.html obeys CSP, < 700 lines, 0 <select>, 0 <a href>', () => {
  assert.equal(fs.existsSync(PANEL_HTML_PATH), true, 'generated workflow-relay/index.html must exist');
  const html = fs.readFileSync(PANEL_HTML_PATH, 'utf8');
  const lineCount = html.split('\n').length;
  assert.ok(lineCount < 700, `generated index.html must be < 700 lines, got ${lineCount}`);
  assert.equal(/<select\b/i.test(html), false, 'panel must NEVER contain native <select>');
  assert.equal(/<a\b[^>]*href=/i.test(html), false, 'panel must NEVER contain <a href>');
  assert.equal(/<script[^>]+src=/i.test(html), false, 'panel must not load external scripts');
  assert.equal(/<link[^>]+href=/i.test(html), false, 'panel must not load external links');
});

test('pure helpers: XSS escaping, 3-state expansion, dropdown placement, and sticky auto-scroll', () => {
  const { panel } = makeSandbox({ visible: false });
  const snap = makeSampleSnapshot();

  // XSS escaping across subtitle, bullets, tool pills, and stream text
  const html = panel.renderTimelineHtml({
    snapshot: snap,
    nodeExpansionOverrides: { 'main:kickoff': true },
    tail: {
      mode: 'replace',
      awaitingNewTurn: false,
      working: true,
      toolPills: [{ id: 't1', name: 'run<img onerror=alert(1)>', summary: 'cmd', state: 'running', durationMs: 120 }],
      streamBlocks: [{ id: 'm1', role: 'assistant', kind: 'message', text: 'hello <script>xss()</script>' }],
    },
    autoScrollLocked: true,
  });
  assert.equal(html.includes('<script>alert(1)</script>'), false);
  assert.equal(html.includes('<script>xss()</script>'), false);
  assert.equal(html.includes('<img onerror=alert(1)>'), false);
  assert.ok(html.includes('&lt;script&gt;alert(1)&lt;/script&gt;'));
  assert.ok(html.includes('&lt;script&gt;xss()&lt;/script&gt;'));
  assert.equal(/<a\b[^>]*href=/i.test(html), false);
  assert.equal(/<select\b/i.test(html), false);

  // 3-state expansion: default true -> manually collapsed false stays false!
  assert.equal(panel.isNodeExpanded({ nodeId: 'n1', defaultExpanded: true }, {}), true);
  assert.equal(panel.isNodeExpanded({ nodeId: 'n1', defaultExpanded: true }, { n1: false }), false);
  assert.equal(panel.isNodeExpanded({ nodeId: 'n2', defaultExpanded: false }, { n2: true }), true);

  // Dropdown placement: 2px gap below, flips above when tight, never exceeds right bound
  const below = panel.computeDropdownPosition(
    { left: 10, right: 200, top: 20, bottom: 46, width: 190, height: 26 },
    220,
    120,
    320,
    600,
    { left: 8, right: 312 },
  );
  assert.equal(below.placement, 'bottom');
  assert.equal(below.top, 48);
  assert.ok(below.left + below.width <= 312);

  const above = panel.computeDropdownPosition(
    { left: 10, right: 200, top: 520, bottom: 546, width: 190, height: 26 },
    220,
    160,
    320,
    600,
    { left: 8, right: 312 },
  );
  assert.equal(above.placement, 'top');
  assert.equal(above.top + above.height, 518);

  // Auto-scroll lock/unlock
  assert.equal(panel.computeAutoScrollState({ scrollHeight: 500, scrollTop: 200, clientHeight: 200 }), false);
  assert.equal(panel.computeAutoScrollState({ scrollHeight: 500, scrollTop: 290, clientHeight: 200 }), true);
});

test('interactive combobox keyboard selection, 3s visibility lease renewal start/stop, and stream generation filtering', async () => {
  const requests = [];
  const snap = makeSampleSnapshot();
  const env = makeSandbox({
    visible: true,
    requestImpl: async (name, input) => {
      requests.push({ name, input });
      if (name === 'workflowRelay.getState') {
        return {
          contextEpoch: 1,
          snapshotSeq: 1,
          streamGeneration: 1,
          snapshot: snap,
          tail: null,
          nodeExpansionOverrides: {},
        };
      }
      return { ok: true };
    },
  });
  await new Promise((r) => setImmediate(r));

  // Initial load calls getState and starts 3000ms lease renewal timer
  assert.equal(requests.some((r) => r.name === 'workflowRelay.getState'), true);
  assert.equal(env.intervals.size, 1, 'visible panel must start 3s lease renewal interval');
  const [leaseTimer] = [...env.intervals.values()];
  assert.equal(leaseTimer.ms, 3_000);

  // Firing lease renewal calls setVisibility(visible: true)
  leaseTimer.fn();
  await new Promise((r) => setImmediate(r));
  assert.equal(
    requests.some((r) => r.name === 'workflowRelay.setVisibility' && r.input.visible === true),
    true,
  );

  // Open combobox -> ArrowDown -> ArrowDown -> Enter selects CHX-169 (index 0=auto, 1=CHX-224, 2=CHX-169)
  env.els.get('btn-instance').dispatch('click', { stopPropagation() {} });
  assert.equal(env.els.get('dd-portal').classList.contains('open'), true);
  env.emitDoc('keydown', { key: 'ArrowDown', preventDefault() {} });
  env.emitDoc('keydown', { key: 'ArrowDown', preventDefault() {} });
  env.emitDoc('keydown', { key: 'Enter', preventDefault() {} });
  await new Promise((r) => setImmediate(r));
  assert.equal(
    requests.some((r) => r.name === 'workflowRelay.selectInstance' && r.input.key === 'mochan-skills:CHX-169'),
    true,
  );

  // Stream generation filtering: mismatched generation is ignored; matching generation renders live blocks
  env.emitPlugin('workflowRelay.tail', {
    streamGeneration: 99,
    tail: {
      mode: 'replace',
      working: true,
      awaitingNewTurn: false,
      toolPills: [],
      streamBlocks: [{ id: 'stale', role: 'assistant', kind: 'text', text: 'STALE_LEAK' }],
    },
  });
  assert.equal(env.els.get('app').innerHTML.includes('STALE_LEAK'), false);

  env.emitPlugin('workflowRelay.tail', {
    streamGeneration: 1,
    tail: {
      mode: 'replace',
      working: true,
      awaitingNewTurn: false,
      toolPills: [{ id: 'p1', name: 'cargo test', summary: 'ok', state: 'completed', durationMs: 1200 }],
      streamBlocks: [{ id: 'fresh', role: 'assistant', kind: 'text', text: 'LIVE_OUTPUT_OK' }],
    },
  });
  assert.equal(env.els.get('app').innerHTML.includes('LIVE_OUTPUT_OK'), true);

  // Resize to 0x0 (hidden in Orca display:none) stops 3s timer and sends visible: false!
  env.docEl.clientWidth = 0;
  env.docEl.clientHeight = 0;
  env.triggerResize();
  await new Promise((r) => setImmediate(r));
  assert.equal(env.intervals.size, 0, 'hidden 0x0 panel must stop 3s renewal interval');
  assert.equal(
    requests.some((r) => r.name === 'workflowRelay.setVisibility' && r.input.visible === false),
    true,
  );
});
