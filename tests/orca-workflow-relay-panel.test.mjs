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
  const scrollIntoViewCalls = [];
  let nextTimerId = 1;
  let resizeCb = null;
  let appRenderCount = 0;

  const makeEl = (id, tag = 'div', dataset = {}) => {
    const elListeners = new Map();
    const attrs = new Map();
    const classes = new Set();
    const el = {
      id,
      tagName: tag.toUpperCase(),
      className: '',
      hidden: false,
      style: {},
      dataset: { ...dataset },
      textContent: '',
      parentElement: null,
      children: [],
      _innerHTML: '',
      _outerHTML: '',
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
      get outerHTML() {
        return this._outerHTML || `<${tag} class="${this.className}">${this._innerHTML}</${tag}>`;
      },
      set outerHTML(v) {
        this._outerHTML = String(v);
      },
      get firstElementChild() {
        return this.children[0] || null;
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
      scrollIntoView(opts) {
        scrollIntoViewCalls.push({ id: this.id, opts });
      },
      contains() {
        return false;
      },
      querySelector(sel) {
        const cls = sel.replace(/^:scope\s*>\s*/, '').replace(/^\./, '');
        return this.children.find((c) => c.className.split(/\s+/).includes(cls)) || null;
      },
      querySelectorAll(sel) {
        const cls = sel.replace(/^:scope\s*>\s*/, '').replace(/^\./, '');
        return this.children.filter((c) => c.className.split(/\s+/).includes(cls));
      },
      insertBefore(newChild, refChild) {
        newChild.parentElement = this;
        const idx = this.children.indexOf(refChild);
        if (idx >= 0) this.children.splice(idx, 0, newChild);
        else this.children.push(newChild);
        return newChild;
      },
      replaceWith(newChild) {
        if (!this.parentElement) return;
        const idx = this.parentElement.children.indexOf(this);
        if (idx >= 0) {
          newChild.parentElement = this.parentElement;
          this.parentElement.children.splice(idx, 1, newChild);
        }
        this.parentElement = null;
      },
      remove() {
        if (!this.parentElement) return;
        const idx = this.parentElement.children.indexOf(this);
        if (idx >= 0) this.parentElement.children.splice(idx, 1);
        this.parentElement = null;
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
    return el;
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

  let dynamicEls = new Map();
  let activeNodeBody = null;
  let activeStreamWrap = null;
  let activeStreamBox = null;
  let activeScrollBtn = null;
  let ddOptionEls = new Map();

  function parseHtmlFragment(raw) {
    const m = String(raw).trim().match(/^<([a-z0-9-]+)(?:\s+[^>]*class="([^"]*)")?[^>]*>([\s\S]*)<\/\1>$/i);
    if (!m) return null;
    const child = makeEl('', m[1]);
    child.className = m[2] || '';
    child._innerHTML = m[3] || '';
    child._outerHTML = String(raw).trim();
    return child;
  }

  const appEl = els.get('app');
  Object.defineProperty(appEl, 'innerHTML', {
    get() {
      if (!activeStreamBox || !activeNodeBody) return this._innerHTML;
      const pillsHtml = activeNodeBody.children
        .filter((c) => c.className.split(/\s+/).includes('pill-row'))
        .map((c) => c.outerHTML)
        .join('');
      const btnHiddenAttr = activeScrollBtn?.hidden ? ' hidden' : '';
      const wrapHiddenAttr = activeStreamWrap?.hidden ? ' hidden' : '';
      return this._innerHTML
        .replace(/<div class="pill-row">[\s\S]*?<\/div>(?=<div id="stream-wrap" class="stream-wrap")/, '')
        .replace(
          /<div id="stream-wrap" class="stream-wrap"[^>]*>[\s\S]*?<\/div>(?=<div class="node-actions">|<\/div>)/,
          `${pillsHtml}<div id="stream-wrap" class="stream-wrap"${wrapHiddenAttr}><div id="stream-box" class="stream-box">${activeStreamBox._innerHTML}</div><button id="btn-scroll-bottom" class="sm primary scroll-btn"${btnHiddenAttr} type="button" data-action="scroll-bottom">↓ 回到底部</button></div>`,
        );
    },
    set(v) {
      appRenderCount += 1;
      const html = String(v);
      this._innerHTML = html;
      dynamicEls = new Map();
      activeNodeBody = null;
      activeStreamWrap = null;
      activeStreamBox = null;
      activeScrollBtn = null;
      const dotMatch = html.match(/<span id="stream-node-dot" class="([^"]*)"/);
      if (dotMatch) {
        const dotEl = makeEl('stream-node-dot', 'span');
        dotEl.className = dotMatch[1];
        dynamicEls.set('stream-node-dot', dotEl);
      }
      const cardMatch = html.match(/<div id="stream-node-card" class="([^"]*)"/);
      if (cardMatch) {
        const cardEl = makeEl('stream-node-card', 'div');
        cardEl.className = cardMatch[1];
        dynamicEls.set('stream-node-card', cardEl);
      }
      const calloutMatch = html.match(/<div id="stream-main-callout" class="([^"]*)"([^>]*)>/);
      if (calloutMatch) {
        const cEl = makeEl('stream-main-callout', 'div');
        cEl.className = calloutMatch[1];
        cEl.hidden = /\bhidden\b/.test(calloutMatch[2]);
        dynamicEls.set('stream-main-callout', cEl);
      }
      const conclMatch = html.match(/<div id="stream-main-conclusion" class="([^"]*)"([^>]*)>/);
      if (conclMatch) {
        const mEl = makeEl('stream-main-conclusion', 'div');
        mEl.className = conclMatch[1];
        mEl.hidden = /\bhidden\b/.test(conclMatch[2]);
        dynamicEls.set('stream-main-conclusion', mEl);
      }
      const streamMatch = html.match(/<div id="stream-box" class="stream-box">([\s\S]*?)<\/div>/);
      if (streamMatch) {
        const body = makeEl('', 'div');
        body.className = 'node-body';
        const wrap = makeEl('stream-wrap', 'div');
        wrap.className = 'stream-wrap';
        wrap.hidden = /<div id="stream-wrap" class="stream-wrap"[^>]*\bhidden\b/.test(html);
        wrap.parentElement = body;
        const box = makeEl('stream-box', 'div');
        box.className = 'stream-box';
        box.clientHeight = 200;
        box.scrollHeight = 400;
        box._innerHTML = streamMatch[1];
        box.parentElement = wrap;
        const scrollBtn = makeEl('btn-scroll-bottom', 'button', { action: 'scroll-bottom' });
        scrollBtn.className = 'sm primary scroll-btn';
        scrollBtn.hidden = /<button[^>]*id="btn-scroll-bottom"[^>]*\bhidden\b/.test(html);
        scrollBtn.parentElement = wrap;
        wrap.children.push(box, scrollBtn);
        const pillMatch = html.match(/<div class="pill-row">[\s\S]*?<\/div>(?=<div id="stream-wrap" class="stream-wrap")/);
        if (pillMatch) {
          const pillEl = parseHtmlFragment(pillMatch[0]);
          if (pillEl) {
            pillEl.parentElement = body;
            body.children.push(pillEl);
          }
        }
        body.children.push(wrap);
        activeNodeBody = body;
        activeStreamWrap = wrap;
        activeStreamBox = box;
        activeScrollBtn = scrollBtn;
        dynamicEls.set('stream-wrap', wrap);
        dynamicEls.set('stream-box', box);
        dynamicEls.set('btn-scroll-bottom', scrollBtn);
      }
    },
  });

  const ddPortalEl = els.get('dd-portal');
  Object.defineProperty(ddPortalEl, 'innerHTML', {
    get() {
      return this._innerHTML;
    },
    set(v) {
      const html = String(v);
      this._innerHTML = html;
      ddOptionEls = new Map();
      for (const m of html.matchAll(/id="(dd-opt-\d+)"/g)) {
        ddOptionEls.set(m[1], makeEl(m[1], 'button'));
      }
    },
  });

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
      createElement(tag) {
        const host = makeEl('', tag);
        Object.defineProperty(host, 'innerHTML', {
          get() {
            return this._innerHTML;
          },
          set(v) {
            this._innerHTML = String(v);
            this.children = [];
            const child = parseHtmlFragment(v);
            if (child) {
              child.parentElement = this;
              this.children.push(child);
            }
          },
        });
        return host;
      },
      getElementById: (id) => els.get(id) || dynamicEls.get(id) || ddOptionEls.get(id) || null,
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
    scrollIntoViewCalls,
    getAppRenderCount: () => appRenderCount,
    getActiveNodeBody: () => activeNodeBody,
    getActiveStreamBox: () => activeStreamBox,
    getActiveScrollBtn: () => activeScrollBtn,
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

  // XSS escaping across title, conclusion, tool pills, and progress rounds
  const xssSnap = makeSampleSnapshot();
  xssSnap.activeWorkflow.nodes[0].title = '主会话 <script>alert(1)</script>';
  const html = panel.renderTimelineHtml({
    snapshot: xssSnap,
    nodeExpansionOverrides: { 'main:kickoff': true },
    tail: {
      mode: 'replace',
      awaitingNewTurn: false,
      working: true,
      toolPills: [{ id: 't1', name: 'run<img onerror=alert(1)>', summary: 'cmd', state: 'running', durationMs: 120 }],
      progressRounds: [{ id: 'm1', text: 'hello <script>xss()</script>', toolSummary: null, isLatest: true }],
      streamBlocks: [{ id: 'm1', role: 'assistant', kind: 'message', text: 'hello <script>xss()</script>' }],
    },
    autoScrollLocked: true,
  });
  assert.equal(html.includes('<script>alert(1)</script>'), false);
  assert.equal(html.includes('<script>xss()</script>'), false);
  assert.equal(html.includes('<img onerror=alert(1)>'), false);
  assert.equal(html.includes('pill-row'), false, 'initial render must NEVER emit .pill-row even when tail.toolPills is non-empty');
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
      progressRounds: [{ id: 'fresh', text: 'LIVE_OUTPUT_OK', toolSummary: null, isLatest: true }],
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

test('CHX-229/R2 F10/C1/C2: no .pill-row command pills rendered, collapsed cache, topology dedup, scroll lock, and heartbeat streamGeneration sync', async () => {
  const requests = [];
  const snap = makeSampleSnapshot();
  let heartbeatGen = 1;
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
      if (name === 'workflowRelay.setVisibility' && input.visible === true) {
        return { ok: true, streamGeneration: heartbeatGen };
      }
      return { ok: true };
    },
  });
  await new Promise((r) => setImmediate(r));

  assert.equal(env.panel.renderToolPillsHtml, undefined, 'renderToolPillsHtml must be removed');
  const initialRenders = env.getAppRenderCount();
  assert.equal(initialRenders, 1);

  // Open dropdown before tail updates & periodic unchanged snapshots — neither should close it or re-render!
  env.els.get('btn-instance').dispatch('click', { stopPropagation() {} });
  assert.equal(env.els.get('dd-portal').classList.contains('open'), true);

  // Scroll up in #stream-box -> unlocks autoScroll without calling renderAll() and without jumping to top
  const box = env.getActiveStreamBox();
  assert.ok(box, 'expanded stream node must mount #stream-box');
  box.scrollTop = 40;
  box.dispatch('scroll', {});
  assert.equal(env.getAppRenderCount(), initialRenders, 'unlocking auto-scroll must NOT call renderAll()');
  assert.equal(box.scrollTop, 40, 'unlocking auto-scroll must preserve scrollTop');
  assert.equal(env.getActiveScrollBtn().hidden, false, 'scroll-bottom button must appear when unlocked');
  assert.equal(env.els.get('dd-portal').classList.contains('open'), true);

  // Tail update 1: non-empty toolPills MUST NEVER render .pill-row while updating stream in-place & keeping scrollTop/dropdown
  env.emitPlugin('workflowRelay.tail', {
    streamGeneration: 1,
    tail: {
      mode: 'replace',
      working: true,
      awaitingNewTurn: false,
      toolPills: [{ id: 'p1', name: 'cargo check', summary: 'pass', state: 'completed', durationMs: 500 }],
      streamBlocks: [{ id: 'b1', role: 'assistant', kind: 'text', text: 'STEP_1' }],
    },
  });
  assert.equal(env.getAppRenderCount(), initialRenders, 'tail update must patch in-place without renderAll()');
  assert.equal(env.getActiveNodeBody().querySelectorAll('.pill-row').length, 0, 'must never render .pill-row');
  assert.equal(env.els.get('app').innerHTML.includes('pill-row'), false);
  assert.equal(env.els.get('app').innerHTML.includes('cargo check'), false);
  assert.equal(env.els.get('app').innerHTML.includes('STEP_1'), true);
  assert.equal(box.scrollTop, 40, 'unlocked tail update must keep prevScrollTop');
  assert.equal(env.els.get('dd-portal').classList.contains('open'), true);

  // Tail update 2: updated toolPills STILL render 0 .pill-row while refreshing stream text
  env.emitPlugin('workflowRelay.tail', {
    streamGeneration: 1,
    tail: {
      mode: 'replace',
      working: true,
      awaitingNewTurn: false,
      toolPills: [{ id: 'p2', name: 'cargo test', summary: '10/10', state: 'running', durationMs: 900 }],
      streamBlocks: [{ id: 'b2', role: 'assistant', kind: 'text', text: 'STEP_2' }],
    },
  });
  assert.equal(env.getActiveNodeBody().querySelectorAll('.pill-row').length, 0);
  assert.equal(env.els.get('app').innerHTML.includes('cargo test'), false);
  assert.equal(env.els.get('app').innerHTML.includes('STEP_2'), true);

  // Tail update 3: empty toolPills -> still 0 .pill-row
  env.emitPlugin('workflowRelay.tail', {
    streamGeneration: 1,
    tail: {
      mode: 'replace',
      working: true,
      awaitingNewTurn: false,
      toolPills: [],
      streamBlocks: [{ id: 'b3', role: 'assistant', kind: 'text', text: 'STEP_3' }],
    },
  });
  assert.equal(env.getActiveNodeBody().querySelectorAll('.pill-row').length, 0);
  assert.equal(env.els.get('app').innerHTML.includes('STEP_3'), true);

  // Tail update 4: re-added toolPills -> still 0 .pill-row
  env.emitPlugin('workflowRelay.tail', {
    streamGeneration: 1,
    tail: {
      mode: 'replace',
      working: true,
      awaitingNewTurn: false,
      toolPills: [{ id: 'p3', name: 'clippy', summary: '0 warn', state: 'completed', durationMs: 300 }],
      streamBlocks: [{ id: 'b4', role: 'assistant', kind: 'text', text: 'STEP_4' }],
    },
  });
  assert.equal(env.getActiveNodeBody().querySelectorAll('.pill-row').length, 0);
  assert.equal(env.els.get('app').innerHTML.includes('clippy'), false);
  assert.equal(env.els.get('app').innerHTML.includes('STEP_4'), true);
  assert.equal(env.getAppRenderCount(), initialRenders);

  // Periodic unchanged topology snapshot skips renderAll(), keeps dropdown open and scrollTop intact!
  env.emitPlugin('workflowRelay.snapshot', {
    contextEpoch: 1,
    snapshotSeq: 2,
    streamGeneration: 1,
    snapshot: makeSampleSnapshot(),
    nodeExpansionOverrides: {},
  });
  assert.equal(env.getAppRenderCount(), initialRenders, 'unchanged topology snapshot must skip renderAll()');
  assert.equal(env.els.get('dd-portal').classList.contains('open'), true);
  assert.equal(box.scrollTop, 40);

  // Clicking scroll-bottom re-locks scroll in-place without renderAll()
  env.els.get('app').dispatch('click', { target: env.getActiveScrollBtn() });
  assert.equal(env.getAppRenderCount(), initialRenders, 'scroll-bottom click must NOT call renderAll()');
  assert.equal(box.scrollTop, box.scrollHeight);
  assert.equal(env.getActiveScrollBtn().hidden, true);

  // C1: Heartbeat setVisibility response advances streamGeneration & stale snapshot cannot regress it
  heartbeatGen = 5;
  const [leaseTimer] = [...env.intervals.values()];
  leaseTimer.fn();
  await new Promise((r) => setImmediate(r));

  // Stale snapshot under same (contextEpoch=1, snapshotSeq=2) with lower streamGeneration=1 must NOT regress gen 5
  env.emitPlugin('workflowRelay.snapshot', {
    contextEpoch: 1,
    snapshotSeq: 2,
    streamGeneration: 1,
    snapshot: makeSampleSnapshot(),
    tail: {
      mode: 'replace',
      working: true,
      awaitingNewTurn: false,
      toolPills: [],
      streamBlocks: [{ id: 'old', role: 'assistant', kind: 'text', text: 'REGRESSED_TAIL' }],
    },
    nodeExpansionOverrides: {},
  });
  assert.equal(env.els.get('app').innerHTML.includes('REGRESSED_TAIL'), false);

  // Matching gen 5 tail renders immediately!
  env.emitPlugin('workflowRelay.tail', {
    streamGeneration: 5,
    tail: {
      mode: 'replace',
      working: true,
      awaitingNewTurn: false,
      toolPills: [],
      streamBlocks: [{ id: 'gen5', role: 'assistant', kind: 'text', text: 'GEN5_RECOVERED_OK' }],
    },
  });
  assert.equal(env.els.get('app').innerHTML.includes('GEN5_RECOVERED_OK'), true);

  // Manually collapse active stream node -> incoming tail ONLY caches, never re-renders or auto-expands
  const collapseBtn = {
    dataset: { action: 'toggle-node', nodeId: 'relay:54e0055cfc301d58:hop:2' },
    closest(sel) {
      return sel === 'button[data-action]' ? this : null;
    },
  };
  env.els.get('app').dispatch('click', { target: collapseBtn });
  const collapsedRenderCount = env.getAppRenderCount();
  assert.equal(env.getActiveStreamBox(), null, 'collapsed stream node must unmount #stream-box');

  env.emitPlugin('workflowRelay.tail', {
    streamGeneration: 5,
    tail: {
      mode: 'replace',
      working: true,
      awaitingNewTurn: false,
      toolPills: [],
      streamBlocks: [{ id: 'cached', role: 'assistant', kind: 'text', text: 'CACHED_WHILE_COLLAPSED' }],
    },
  });
  assert.equal(env.getAppRenderCount(), collapsedRenderCount, 'tail on collapsed node must NOT re-render');
  assert.equal(env.getActiveStreamBox(), null, 'tail must NOT auto-expand manually collapsed node');

  // Re-expanding the node immediately shows the cached tail!
  env.els.get('app').dispatch('click', { target: collapseBtn });
  assert.equal(env.els.get('app').innerHTML.includes('CACHED_WHILE_COLLAPSED'), true);

  // C1: Manual refresh button passes forceRefresh: true
  env.els.get('btn-refresh').dispatch('click', {});
  await new Promise((r) => setImmediate(r));
  assert.equal(
    requests.some((r) => r.name === 'workflowRelay.getState' && r.input.forceRefresh === true),
    true,
    'manual refresh click must send forceRefresh: true',
  );
});

test('R2 F21/F22/F29/F30: CSS dot visibility, light theme contrast tokens, nowrap meta-id, combobox a11y, and Lucide NOTICE', () => {
  const env = makeSandbox({ visible: true });
  const html = env.html;

  // F21: .node must NOT clip left-positioned .node-dot with overflow: hidden
  const nodeRule = html.match(/\.node\s*\{[^}]*\}/);
  assert.ok(nodeRule, 'must contain .node CSS rule');
  assert.equal(/overflow\s*:\s*hidden/i.test(nodeRule[0]), false, '.node must NOT have overflow: hidden');

  // F22: light theme high-contrast tokens and zero hardcoded #8c96f0 on .badge.accent
  const lightBlock = html.match(/html\.light\s*\{[^}]*\}/);
  assert.ok(lightBlock, 'must contain html.light CSS block');
  assert.ok(lightBlock[0].includes('--warn: #b45309'), 'light theme must define --warn: #b45309');
  assert.ok(lightBlock[0].includes('--warn-fg: #92400e'), 'light theme must define --warn-fg: #92400e');
  assert.ok(lightBlock[0].includes('--ok-fg: #166534'), 'light theme must define --ok-fg: #166534');
  assert.ok(lightBlock[0].includes('--accent-badge-fg: #3730a3'), 'light theme must define --accent-badge-fg: #3730a3');
  assert.equal(html.includes('#8c96f0'), false, 'must remove hardcoded #8c96f0 in favor of --accent-badge-fg');

  // F30: .wf-meta-id must prevent wrapping/shrinking
  const metaIdRule = html.match(/\.wf-meta-id\s*\{[^}]*\}/);
  assert.ok(metaIdRule, 'must contain .wf-meta-id CSS rule');
  assert.ok(/white-space\s*:\s*nowrap/i.test(metaIdRule[0]), '.wf-meta-id must have white-space: nowrap');
  assert.ok(/flex-shrink\s*:\s*0/i.test(metaIdRule[0]), '.wf-meta-id must have flex-shrink: 0');

  // F29: aria-activedescendant + scrollIntoView + Tab & resize close
  const btn = env.els.get('btn-instance');
  btn.dispatch('click', { stopPropagation() {} });
  assert.equal(btn.getAttribute('aria-activedescendant'), 'dd-opt-0');
  assert.ok(env.scrollIntoViewCalls.some((c) => c.id === 'dd-opt-0' && c.opts?.block === 'nearest'));

  env.emitPlugin('workflowRelay.snapshot', {
    contextEpoch: 1,
    snapshotSeq: 1,
    streamGeneration: 1,
    snapshot: makeSampleSnapshot(),
    nodeExpansionOverrides: {},
  });
  btn.dispatch('click', { stopPropagation() {} });
  env.emitDoc('keydown', { key: 'ArrowDown', preventDefault() {} });
  assert.equal(btn.getAttribute('aria-activedescendant'), 'dd-opt-1');
  env.emitDoc('keydown', { key: 'End', preventDefault() {} });
  assert.equal(btn.getAttribute('aria-activedescendant'), 'dd-opt-2');
  env.emitDoc('keydown', { key: 'Home', preventDefault() {} });
  assert.equal(btn.getAttribute('aria-activedescendant'), 'dd-opt-0');

  // Tab closes without preventDefault and clears aria-activedescendant
  let tabPrevented = false;
  env.emitDoc('keydown', {
    key: 'Tab',
    preventDefault() {
      tabPrevented = true;
    },
  });
  assert.equal(tabPrevented, false, 'Tab must not call preventDefault');
  assert.equal(env.els.get('dd-portal').classList.contains('open'), false);
  assert.equal(btn.getAttribute('aria-activedescendant'), null);

  // Window resize closes open dropdown
  btn.dispatch('click', { stopPropagation() {} });
  assert.equal(env.els.get('dd-portal').classList.contains('open'), true);
  env.emitWin('resize', {});
  assert.equal(env.els.get('dd-portal').classList.contains('open'), false);
  assert.equal(btn.getAttribute('aria-activedescendant'), null);

  // F29: NOTICE includes verbatim Lucide ISC license notice
  const noticeText = fs.readFileSync(
    path.resolve(REPO_ROOT, 'orca-plugins/workflow-relay/NOTICE'),
    'utf8',
  );
  assert.ok(noticeText.includes('Copyright (c) for portions of Lucide'), 'NOTICE must include verbatim Lucide ISC copyright');
  assert.ok(noticeText.includes('Permission to use, copy, modify, and/or distribute'), 'NOTICE must include verbatim ISC permission text');
});
