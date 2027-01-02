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

function makeMainPauseSnapshot(state = 'waiting_human') {
  return {
    schemaVersion: 1,
    generatedAtMs: 1_798_800_100_000,
    focus: {
      focusedSessionId: 'd55dceb1-b2e8-4292-bb5c-445814036014',
      activeWorktreeId: 'repo-1::/tmp/mochan-skills',
      projectSlug: 'mochan-skills',
      isFocusedMainCoordinator: true,
      isFocusedBotHome: false,
    },
    selectedKey: 'mochan-skills:CHX-226',
    matchTier: 'focused_root',
    instances: [
      {
        key: 'mochan-skills:CHX-226',
        projectSlug: 'mochan-skills',
        issue: 'CHX-226',
        status: state === 'alert' ? 'active' : 'waiting_human',
        currentLabel: '主会话 · 线上真机验收',
        hopCount: 2,
        updatedAtMs: 1_798_800_100_000,
      },
    ],
    activeWorkflow: {
      key: 'mochan-skills:CHX-226',
      projectSlug: 'mochan-skills',
      issue: 'CHX-226',
      branch: 'feat/chx226-workflow-relay-ux-polish',
      overallStatus: 'waiting_human',
      rootSessionId: 'd55dceb1-b2e8-4292-bb5c-445814036014',
      activeStreamTarget: {
        nodeId: 'main:pause:54e0055cfc301d58:2',
        sessionId: 'd55dceb1-b2e8-4292-bb5c-445814036014',
        bot: 'coordinator',
        sendStartedAtMs: 1_798_800_050_000,
        baselineTurnAtMs: 1_798_800_049_999,
      },
      nodes: [
        {
          nodeId: 'relay:54e0055cfc301d58:hop:1',
          stepNumber: 1,
          kind: 'relay_bot',
          role: 'developer',
          title: 'developer · 初版编码实现',
          subtitle: '',
          state: 'completed',
          statusColor: 'green',
          isCurrent: false,
          badgeText: '已完成',
          badgeTone: 'success',
          defaultExpanded: false,
          startedAtMs: 1_798_800_000_000,
          endedAtMs: 1_798_800_040_000,
          durationMs: 40_000,
          progressRounds: [
            { id: 'r1', text: '第 1 轮：已完成结构梳理。', toolSummary: '已读取 3 个文件', isLatest: false },
            { id: 'r2', text: '第 2 轮：已完成全量实现与门禁验证。<img onerror=alert(1)>', toolSummary: '已运行 2 条命令', isLatest: true },
          ],
          conclusion: '第 2 轮：已完成全量实现与门禁验证。<img onerror=alert(1)>',
          diffStats: {
            category: 'Code',
            addedLines: 528,
            deletedLines: 65,
            partial: true,
            breakdownTooltip: 'Code +528 / -65 · Docs +24 / -0（部分统计：超限或损坏记录已略过）',
          },
          summaryBullets: [],
          jumpTarget: {
            kind: 'bot',
            sessionId: '11111111-1111-4111-8111-111111111111',
            bot: 'developer',
            worktreeId: null,
            buttonLabel: '打开 developer 侧聊',
          },
        },
        {
          nodeId: 'main:pause:54e0055cfc301d58:2',
          stepNumber: 2,
          kind: 'main_session',
          role: 'coordinator',
          title: '主会话 · 线上真机验收',
          subtitle: '',
          state,
          statusColor: state === 'alert' ? 'red' : 'orange',
          isCurrent: true,
          badgeText: '待验收',
          badgeTone: state === 'alert' ? 'danger' : 'warning',
          defaultExpanded: true,
          startedAtMs: 1_798_800_050_000,
          endedAtMs: null,
          durationMs: null,
          progressRounds: [],
          conclusion: '等待主会话完成线上真机验收与结果确认。',
          diffStats: null,
          summaryBullets: ['等待主会话完成线上真机验收与结果确认。'],
          jumpTarget: {
            kind: 'main',
            sessionId: 'd55dceb1-b2e8-4292-bb5c-445814036014',
            bot: null,
            worktreeId: 'repo-1::/tmp/mochan-skills',
            buttonLabel: '切回主会话窗口',
          },
        },
      ],
    },
    statusBar: {
      visible: true,
      text: 'CHX-226 · 主会话 · 线上真机验收 (2/2)',
      tone: 'warning',
      tooltip: 'CHX-226 (mochan-skills)',
    },
  };
}

function makeUxSandbox(initialSnap) {
  const pluginListeners = new Map();
  const docListeners = new Map();
  let appRenderCount = 0;

  const makeEl = (id, tag = 'div', dataset = {}) => {
    const listeners = new Map();
    const attrs = new Map();
    const classes = new Set();
    return {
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
      clientWidth: 320,
      clientHeight: 600,
      scrollHeight: 480,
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
      get firstElementChild() {
        return this.children[0] || null;
      },
      classList: {
        add: (...c) => c.forEach((x) => classes.add(x)),
        remove: (...c) => c.forEach((x) => classes.delete(x)),
        toggle: (c, f) => (f === undefined ? (classes.has(c) ? classes.delete(c) : classes.add(c)) : f ? classes.add(c) : classes.delete(c)),
        contains: (c) => classes.has(c),
      },
      setAttribute: (k, v) => attrs.set(k, String(v)),
      getAttribute: (k) => attrs.get(k) ?? null,
      removeAttribute: (k) => attrs.delete(k),
      scrollIntoView() {},
      querySelector(sel) {
        const cls = sel.replace(/^:scope\s*>\s*/, '').replace(/^\./, '');
        return this.children.find((c) => c.className.split(/\s+/).includes(cls)) || null;
      },
      querySelectorAll(sel) {
        const cls = sel.replace(/^:scope\s*>\s*/, '').replace(/^\./, '');
        return this.children.filter((c) => c.className.split(/\s+/).includes(cls));
      },
      insertBefore(n, ref) {
        n.parentElement = this;
        const i = this.children.indexOf(ref);
        if (i >= 0) this.children.splice(i, 0, n);
        else this.children.push(n);
        return n;
      },
      replaceWith(n) {
        if (!this.parentElement) return;
        const i = this.parentElement.children.indexOf(this);
        if (i >= 0) {
          n.parentElement = this.parentElement;
          this.parentElement.children.splice(i, 1, n);
        }
        this.parentElement = null;
      },
      remove() {
        if (!this.parentElement) return;
        const i = this.parentElement.children.indexOf(this);
        if (i >= 0) this.parentElement.children.splice(i, 1);
        this.parentElement = null;
      },
      getBoundingClientRect: () => ({ left: 10, right: 230, top: 8, bottom: 34, width: 220, height: 26 }),
      addEventListener(ev, fn) {
        if (!listeners.has(ev)) listeners.set(ev, []);
        listeners.get(ev).push(fn);
      },
      dispatch(ev, payload) {
        for (const fn of listeners.get(ev) || []) fn(payload);
      },
      closest(sel) {
        if (sel === 'button[data-action]' && this.dataset.action) return this;
        if (sel === '#dd-portal' && this.id === 'dd-portal') return this;
        if (sel === '#btn-instance' && this.id === 'btn-instance') return this;
        return null;
      },
    };
  };

  const els = new Map();
  for (const id of ['app', 'status-dot', 'btn-instance', 'lbl-instance', 'btn-refresh', 'dd-portal', 'notice-bar']) {
    els.set(id, makeEl(id));
  }
  let dyn = new Map();
  let completedBoxes = [];

  const parseFrag = (raw) => {
    const m = String(raw).trim().match(/^<([a-z0-9-]+)(?:\s+[^>]*class="([^"]*)")?[^>]*>([\s\S]*)<\/\1>$/i);
    if (!m) return null;
    const el = makeEl('', m[1]);
    el.className = m[2] || '';
    el._innerHTML = m[3] || '';
    el._outerHTML = String(raw).trim();
    return el;
  };

  const extractBalancedDivInner = (html, startIdx) => {
    let depth = 1;
    const re = /<\/?div\b[^>]*>/gi;
    re.lastIndex = startIdx;
    let m;
    while ((m = re.exec(html)) !== null) {
      if (m[0].startsWith('</')) {
        depth -= 1;
        if (depth === 0) return html.slice(startIdx, m.index);
      } else {
        depth += 1;
      }
    }
    return '';
  };

  const appEl = els.get('app');
  appEl.querySelectorAll = (sel) => (sel.includes('completed-rounds-box') ? completedBoxes : []);
  Object.defineProperty(appEl, 'innerHTML', {
    get() {
      return this._innerHTML;
    },
    set(v) {
      appRenderCount += 1;
      const html = String(v);
      this._innerHTML = html;
      dyn = new Map();
      completedBoxes = [];

      const dotM = html.match(/<span id="stream-node-dot" class="([^"]*)"/);
      if (dotM) {
        const d = makeEl('stream-node-dot', 'span');
        d.className = dotM[1];
        dyn.set('stream-node-dot', d);
      }
      const cardM = html.match(/<div id="stream-node-card" class="([^"]*)"/);
      if (cardM) {
        const c = makeEl('stream-node-card', 'div');
        c.className = cardM[1];
        dyn.set('stream-node-card', c);
      }
      const calloutM = html.match(/<div id="stream-main-callout" class="([^"]*)"([^>]*)>/);
      if (calloutM) {
        const el = makeEl('stream-main-callout', 'div');
        el.className = calloutM[1];
        el.hidden = /\bhidden\b/.test(calloutM[2]);
        el._innerHTML = extractBalancedDivInner(html, calloutM.index + calloutM[0].length);
        dyn.set('stream-main-callout', el);
      }
      const conclM = html.match(/<div id="stream-main-conclusion" class="([^"]*)"([^>]*)>/);
      if (conclM) {
        const el = makeEl('stream-main-conclusion', 'div');
        el.className = conclM[1];
        el.hidden = /\bhidden\b/.test(conclM[2]);
        el._innerHTML = extractBalancedDivInner(html, conclM.index + conclM[0].length);
        el.scrollHeight = 360;
        dyn.set('stream-main-conclusion', el);
        completedBoxes.push(el);
      }
      for (const _m of html.matchAll(/<div class="stream-box completed-rounds-box" data-bottom-pin="1">/g)) {
        const cb = makeEl('', 'div', { bottomPin: '1' });
        cb.className = 'stream-box completed-rounds-box';
        cb.scrollHeight = 420;
        completedBoxes.push(cb);
      }
      const boxM = html.match(/<div id="stream-box" class="stream-box">/);
      if (boxM) {
        const body = makeEl('', 'div');
        body.className = 'node-body';
        const wrap = makeEl('stream-wrap', 'div');
        wrap.className = 'stream-wrap';
        wrap.hidden = /<div id="stream-wrap" class="stream-wrap"[^>]*\bhidden\b/.test(html);
        wrap.parentElement = body;
        const box = makeEl('stream-box', 'div');
        box.className = 'stream-box';
        box.clientHeight = 200;
        box.scrollHeight = 500;
        box._innerHTML = extractBalancedDivInner(html, boxM.index + boxM[0].length);
        box.parentElement = wrap;
        const btn = makeEl('btn-scroll-bottom', 'button', { action: 'scroll-bottom' });
        btn.hidden = /<button[^>]*id="btn-scroll-bottom"[^>]*\bhidden\b/.test(html);
        btn.parentElement = wrap;
        wrap.children.push(box, btn);
        body.children.push(wrap);
        dyn.set('stream-wrap', wrap);
        dyn.set('stream-box', box);
        dyn.set('btn-scroll-bottom', btn);
      }
    },
  });

  const sandbox = {
    innerWidth: 320,
    innerHeight: 600,
    crypto: globalThis.crypto,
    console,
    URL,
    ResizeObserver: class {
      observe() {}
      disconnect() {}
    },
    setInterval: () => 1,
    clearInterval: () => {},
    setTimeout,
    clearTimeout,
    document: {
      visibilityState: 'visible',
      documentElement: makeEl('html', 'html'),
      body: makeEl('body', 'body'),
      createElement(tag) {
        const host = makeEl('', tag);
        Object.defineProperty(host, 'innerHTML', {
          get() { return this._innerHTML; },
          set(v) {
            this._innerHTML = String(v);
            this.children = [];
            const ch = parseFrag(v);
            if (ch) { ch.parentElement = this; this.children.push(ch); }
          },
        });
        return host;
      },
      getElementById: (id) => els.get(id) || dyn.get(id) || null,
      addEventListener(ev, fn) {
        if (!docListeners.has(ev)) docListeners.set(ev, []);
        docListeners.get(ev).push(fn);
      },
    },
    addEventListener() {},
    orca: {
      on() {},
      plugin: {
        on(ev, fn) { pluginListeners.set(ev, fn); },
        request: async (name) =>
          name === 'workflowRelay.getState'
            ? { contextEpoch: 1, snapshotSeq: 1, streamGeneration: 1, snapshot: initialSnap, tail: null, nodeExpansionOverrides: {} }
            : { ok: true },
      },
    },
  };
  sandbox.window = sandbox;
  sandbox.globalThis = sandbox;

  const html = fs.readFileSync(PANEL_HTML_PATH, 'utf8');
  const script = html.match(/<script\s+id="workflow-relay-panel-script">([\s\S]*?)<\/script>/)[1];
  vm.runInNewContext(script, sandbox, { filename: 'workflow-relay/index.html' });

  return {
    html,
    panel: sandbox.__workflowRelayPanel,
    els,
    getDyn: (id) => dyn.get(id) || null,
    getCompletedBoxes: () => completedBoxes,
    getRenderCount: () => appRenderCount,
    emitPlugin: (ev, payload) => pluginListeners.get(ev)?.(payload),
  };
}

test('main-session waiting <-> working in-place transition, collapsed dot update, dropdown & scroll preservation, and alert red invariant', async () => {
  const env = makeUxSandbox(makeMainPauseSnapshot('waiting_human'));
  await new Promise((r) => setImmediate(r));

  // Initial waiting state: orange dot + spinning ring, callout visible, stream-wrap hidden (no rounds yet)
  const renders0 = env.getRenderCount();
  assert.equal(renders0, 1);
  assert.ok(env.getDyn('stream-node-dot').className.includes('dot-orange'));
  assert.ok(env.getDyn('stream-node-dot').className.includes('is-current'));
  assert.equal(env.getDyn('stream-main-callout').hidden, false);
  assert.equal(env.getDyn('stream-wrap').hidden, true);
  assert.equal(env.els.get('app').innerHTML.includes('class="badge'), false, 'header text badge must be removed');
  assert.equal(env.els.get('app').innerHTML.includes('class="node-sub'), false, 'node-sub must be removed');
  assert.ok(env.els.get('app').innerHTML.includes('Code</span><span class="diff-sep">·</span><span class="diff-add">+528</span><span class="diff-sep">·</span><span class="diff-del">-65</span>'));
  assert.equal(env.els.get('app').innerHTML.includes('-65~'), false, 'diff-pill must not append trailing ~');
  assert.equal(env.els.get('app').innerHTML.includes('is-partial'), false, 'diff-pill must not emit is-partial class');

  // Open instance dropdown to verify tail transitions NEVER close it
  env.els.get('btn-instance').dispatch('click', { stopPropagation() {} });
  assert.equal(env.els.get('dd-portal').classList.contains('open'), true);

  // Transition 1: waiting -> working (in-place switch to blue dot, hide callout, show stream-wrap with full rounds, zero reasoning)
  env.emitPlugin('workflowRelay.tail', {
    streamGeneration: 1,
    tail: {
      mode: 'replace',
      working: true,
      awaitingNewTurn: false,
      cursor: { source: 'orcad_history', epoch: 'ep1', sequence: 10 },
      toolPills: [{ id: 't1', name: 'read_file', summary: 'main.js', state: 'running', durationMs: 20 }],
      progressRounds: [
        { id: 'm1', text: '第一轮验收：正在核对真实历史会话。', toolSummary: '已读取 2 个文件', isLatest: false },
        { id: 'm2', text: '第二轮验收：正在截图核查双主题排版。', toolSummary: null, isLatest: true },
      ],
      streamBlocks: [{ id: 'r0', role: 'reasoning', kind: 'message', text: 'REASONING_MUST_NEVER_SHOW' }],
    },
  });
  assert.equal(env.getRenderCount(), renders0, 'must patch in-place without renderAll()');
  assert.ok(env.getDyn('stream-node-dot').className.includes('dot-blue'));
  assert.equal(env.getDyn('stream-main-callout').hidden, true);
  assert.equal(env.getDyn('stream-wrap').hidden, false);
  assert.ok(env.getDyn('stream-box').innerHTML.includes('第一轮验收'));
  assert.ok(env.getDyn('stream-box').innerHTML.includes('第二轮验收'));
  assert.equal(env.getDyn('stream-box').innerHTML.includes('REASONING_MUST_NEVER_SHOW'), false);
  assert.equal(env.els.get('app').innerHTML.includes('pill-row'), false, 'expanded live card must not render .pill-row command pills');
  assert.equal(env.els.get('dd-portal').classList.contains('open'), true);

  // Unlock auto-scroll by scrolling up
  const box = env.getDyn('stream-box');
  box.scrollTop = 35;
  box.dispatch('scroll', {});
  assert.equal(env.getDyn('btn-scroll-bottom').hidden, false);

  // Transition 2: working -> stopped with existing progressRounds -> reverts dot to orange + restores callout + KEEPS progressRounds & scrollTop!
  env.emitPlugin('workflowRelay.tail', {
    streamGeneration: 1,
    tail: {
      mode: 'replace',
      working: false,
      awaitingNewTurn: false,
      cursor: { source: 'orcad_history', epoch: 'ep1', sequence: 12 },
      toolPills: [],
      progressRounds: [
        { id: 'm1', text: '第一轮验收：正在核对真实历史会话。', toolSummary: '已读取 2 个文件', isLatest: false },
        { id: 'm2', text: '第二轮验收：已整理真机结果待确认。', toolSummary: null, isLatest: true },
      ],
      streamBlocks: [],
    },
  });
  assert.equal(env.getRenderCount(), renders0);
  assert.ok(env.getDyn('stream-node-dot').className.includes('dot-orange'));
  assert.equal(env.getDyn('stream-main-callout').hidden, false, 'stopped turn must restore waiting callout');
  assert.equal(env.getDyn('stream-wrap').hidden, false, 'stopped turn must preserve existing progressRounds');
  assert.ok(box.innerHTML.includes('已整理真机结果待确认'));
  assert.equal(box.scrollTop, 35, 'unlocked scrollTop must be preserved');
  assert.equal(env.els.get('dd-portal').classList.contains('open'), true);

  // Transition 3: manually collapse active main node -> incoming working tail STILL updates dot to blue in-place!
  const collapseBtn = {
    dataset: { action: 'toggle-node', nodeId: 'main:pause:54e0055cfc301d58:2' },
    closest: (sel) => (sel === 'button[data-action]' ? collapseBtn : null),
  };
  env.els.get('app').dispatch('click', { target: collapseBtn });
  assert.equal(env.getDyn('stream-box'), null);
  const collapsedRenders = env.getRenderCount();

  env.emitPlugin('workflowRelay.tail', {
    streamGeneration: 1,
    tail: {
      mode: 'replace',
      working: true,
      awaitingNewTurn: false,
      cursor: { source: 'orcad_history', epoch: 'ep1', sequence: 15 },
      toolPills: [],
      progressRounds: [{ id: 'm3', text: '再次启动运行中。', toolSummary: null, isLatest: true }],
      streamBlocks: [],
    },
  });
  assert.equal(env.getRenderCount(), collapsedRenders);
  assert.ok(env.getDyn('stream-node-dot').className.includes('dot-blue'), 'collapsed node dot MUST still update to blue!');

  // Expand completed node #1 -> unified scrollable box pinned to bottom + XSS escaped
  const expandDevBtn = {
    dataset: { action: 'toggle-node', nodeId: 'relay:54e0055cfc301d58:hop:1' },
    closest: (sel) => (sel === 'button[data-action]' ? expandDevBtn : null),
  };
  env.els.get('app').dispatch('click', { target: expandDevBtn });
  assert.ok(env.els.get('app').innerHTML.includes('completed-rounds-box'));
  assert.ok(env.els.get('app').innerHTML.includes('第 1 轮：已完成结构梳理。'));
  assert.equal(env.els.get('app').innerHTML.includes('<img onerror=alert(1)>'), false);
  assert.ok(env.els.get('app').innerHTML.includes('&lt;img onerror=alert(1)&gt;'));
  const cboxes = env.getCompletedBoxes();
  assert.ok(cboxes.length >= 1 && cboxes.some((cb) => cb.scrollTop === cb.scrollHeight), 'completed box must pin scrollTop to bottom');

  // Alert state invariant: alert node ALWAYS keeps red dot & callout even when working == true!
  const alertEnv = makeUxSandbox(makeMainPauseSnapshot('alert'));
  await new Promise((r) => setImmediate(r));
  alertEnv.emitPlugin('workflowRelay.tail', {
    streamGeneration: 1,
    tail: {
      mode: 'replace',
      working: true,
      awaitingNewTurn: false,
      cursor: { source: 'orcad_history', epoch: 'ep1', sequence: 20 },
      toolPills: [],
      progressRounds: [{ id: 'a1', text: '正在排查告警', toolSummary: null, isLatest: true }],
      streamBlocks: [],
    },
  });
  assert.ok(alertEnv.getDyn('stream-node-dot').className.includes('dot-red'), 'alert node must stay red');
  assert.equal(alertEnv.getDyn('stream-main-callout').hidden, false, 'alert callout must stay visible');
});

function makeMainNodeSnapshot(nodeId, title, conclusion, roundsShape) {
  const snap = makeMainPauseSnapshot('waiting_human');
  snap.activeWorkflow.activeStreamTarget.nodeId = nodeId;
  const mainNode = snap.activeWorkflow.nodes[1];
  mainNode.nodeId = nodeId;
  mainNode.title = title;
  mainNode.conclusion = conclusion;
  mainNode.summaryBullets = [conclusion];
  if (roundsShape === 'omitted') {
    delete mainNode.progressRounds;
  } else if (roundsShape === 'empty') {
    mainNode.progressRounds = [];
  } else if (roundsShape === 'legacy_fallback') {
    mainNode.progressRounds = [{ id: `fallback:${nodeId}`, text: conclusion, toolSummary: null, isLatest: true }];
  }
  return snap;
}

function makeTailMsg(working, awaitingNewTurn, rounds = [], seq = 10) {
  return {
    streamGeneration: 1,
    tail: {
      mode: 'replace',
      working,
      awaitingNewTurn,
      cursor: { source: awaitingNewTurn ? 'sqlite_journal' : 'orcad_history', epoch: 'ep1', sequence: seq },
      toolPills: [],
      progressRounds: rounds,
      streamBlocks: [],
    },
  };
}

test('RF-1: main:pause suppresses duplicate conclusion & bot dispatch wording across omitted/empty/fallback progressRounds; post_research & shipper_single keep static conclusion', async () => {
  for (const shape of ['omitted', 'empty', 'legacy_fallback']) {
    // A. main:pause:* -> no duplicate box, no bot dispatch placeholder, full 4-state lifecycle
    const env = makeUxSandbox(
      makeMainNodeSnapshot('main:pause:54e0055cfc301d58:2', '主会话 · 线上真机验收', '等待主会话完成线上真机验收与结果确认。', shape),
    );
    await new Promise((r) => setImmediate(r));

    // State 1: pre-first-frame
    assert.equal(env.getDyn('stream-main-callout').hidden, false, `[${shape}] pause callout visible pre-tail`);
    assert.equal(env.getDyn('stream-main-conclusion').hidden, true, `[${shape}] pause must hide duplicate conclusion box`);
    assert.equal(env.getDyn('stream-main-conclusion').innerHTML, '', `[${shape}] pause conclusion slot must be empty`);
    assert.equal(env.getDyn('stream-wrap').hidden, true, `[${shape}] pause must hide stream-wrap pre-tail`);

    // State 2: awaitingNewTurn: true
    env.emitPlugin('workflowRelay.tail', makeTailMsg(false, true, [], 10));
    assert.equal(env.getDyn('stream-main-callout').hidden, false, `[${shape}] pause callout visible on awaitingNewTurn`);
    assert.equal(env.getDyn('stream-main-conclusion').hidden, true, `[${shape}] pause conclusion stays hidden`);
    assert.equal(env.getDyn('stream-wrap').hidden, true, `[${shape}] pause stream-wrap stays hidden`);
    assert.equal(env.getDyn('stream-box').innerHTML.includes('已投递新跳指令'), false, `[${shape}] no bot dispatch wording`);
    assert.ok(env.getDyn('stream-box').innerHTML.includes('等待主会话开启新回合'), `[${shape}] main awaitingNewTurn wording`);

    // State 3: working: true
    env.emitPlugin('workflowRelay.tail', makeTailMsg(true, false, [{ id: 'm1', text: '正在主窗口核验真机效果。', toolSummary: null, isLatest: true }], 11));
    assert.ok(env.getDyn('stream-node-dot').className.includes('dot-blue'), `[${shape}] working flips dot blue`);
    assert.equal(env.getDyn('stream-main-callout').hidden, true);
    assert.equal(env.getDyn('stream-main-conclusion').hidden, true);
    assert.equal(env.getDyn('stream-wrap').hidden, false);
    assert.ok(env.getDyn('stream-box').innerHTML.includes('正在主窗口核验真机效果。'));

    // State 4: working: false with produced rounds
    env.emitPlugin('workflowRelay.tail', makeTailMsg(false, false, [{ id: 'm1', text: '已确认真机效果通过。', toolSummary: null, isLatest: true }], 12));
    assert.ok(env.getDyn('stream-node-dot').className.includes('dot-orange'), `[${shape}] stopped flips dot orange`);
    assert.equal(env.getDyn('stream-main-callout').hidden, false);
    assert.equal(env.getDyn('stream-main-conclusion').hidden, true);
    assert.equal(env.getDyn('stream-wrap').hidden, false);
    assert.ok(env.getDyn('stream-box').innerHTML.includes('已确认真机效果通过。'));

    // B. main:post_research & main:shipper_single:* -> MUST preserve #stream-main-conclusion before & on awaitingNewTurn
    for (const [nid, title, concl] of [
      ['main:post_research', '主会话 · 方向对齐与路线拍板', '总账阶段 1：已完成架构调研并列出 3 个方案权衡。'],
      ['main:shipper_single:msg-1', '主会话 · 线上真机验收', '单步发版摘要：已完成本机插件覆盖安装。'],
    ]) {
      const sEnv = makeUxSandbox(makeMainNodeSnapshot(nid, title, concl, shape));
      await new Promise((r) => setImmediate(r));

      // State 1: pre-first-frame
      assert.equal(sEnv.getDyn('stream-main-conclusion').hidden, false, `[${shape}][${nid}] static conclusion visible pre-tail`);
      assert.ok(sEnv.getDyn('stream-main-conclusion').innerHTML.includes(concl));
      assert.equal(sEnv.getDyn('stream-wrap').hidden, true);

      // State 2: awaitingNewTurn: true -> static conclusion MUST stay visible!
      sEnv.emitPlugin('workflowRelay.tail', makeTailMsg(false, true, [], 10));
      assert.equal(sEnv.getDyn('stream-main-conclusion').hidden, false, `[${shape}][${nid}] static conclusion visible after awaitingNewTurn`);
      assert.ok(sEnv.getDyn('stream-main-conclusion').innerHTML.includes(concl));
      assert.equal(sEnv.getDyn('stream-wrap').hidden, true);
      assert.equal(sEnv.getDyn('stream-box').innerHTML.includes('已投递新跳指令'), false);

      // State 3: working: true -> hides static conclusion and shows stream-wrap
      sEnv.emitPlugin('workflowRelay.tail', makeTailMsg(true, false, [{ id: 's1', text: '正在主会话起草定稿。', toolSummary: null, isLatest: true }], 11));
      assert.equal(sEnv.getDyn('stream-main-conclusion').hidden, true);
      assert.equal(sEnv.getDyn('stream-wrap').hidden, false);

      // State 4: working: false with produced rounds -> keeps stream-wrap visible
      sEnv.emitPlugin('workflowRelay.tail', makeTailMsg(false, false, [{ id: 's1', text: '已拍板选型并准备派发。', toolSummary: null, isLatest: true }], 12));
      assert.equal(sEnv.getDyn('stream-main-conclusion').hidden, true);
      assert.equal(sEnv.getDyn('stream-wrap').hidden, false);
    }
  }
});

test('RF-6: generated index.html aligns .node-dot at left: -22px and stays under 700 lines', () => {
  const html = fs.readFileSync(PANEL_HTML_PATH, 'utf8');
  const lines = html.split('\n').length;
  assert.ok(lines < 700, `generated index.html must stay < 700 lines, got ${lines}`);
  assert.match(html, /\.node-dot\s*\{[^}]*left:\s*-22px\b/, '.node-dot must use left: -22px to center on x=9px timeline rail');
  assert.match(html, /\.node-dot\s*\{[^}]*top:\s*8px\b/, '.node-dot must keep top: 8px to align with row 1');
});

test('CHX-229: collapsed card renders fixed two-line header (.node-main > .node-title + .node-meta) and borderless inline diff', () => {
  const snap = makeMainPauseSnapshot('waiting_human');
  snap.activeWorkflow.nodes.push(
    {
      nodeId: 'relay:54e0055cfc301d58:hop:3',
      stepNumber: 3,
      kind: 'relay_bot',
      role: 'reviewer',
      title: 'reviewer · 正在执行代码审查',
      subtitle: '',
      state: 'in_progress',
      statusColor: 'blue',
      isCurrent: false,
      defaultExpanded: false,
      durationMs: null,
      diffStats: null,
      progressRounds: [],
      summaryBullets: [],
      jumpTarget: null,
    },
    {
      nodeId: 'relay:54e0055cfc301d58:hop:4',
      stepNumber: 4,
      kind: 'relay_bot',
      role: 'plan-verifier',
      title: 'plan-verifier · 投递中',
      subtitle: '',
      state: 'delivering',
      statusColor: 'blue',
      isCurrent: false,
      defaultExpanded: false,
      durationMs: null,
      diffStats: {},
      progressRounds: [],
      summaryBullets: [],
      jumpTarget: null,
    },
  );

  const env = makeUxSandbox(snap);
  const rendered = env.panel.renderTimelineHtml({
    snapshot: snap,
    nodeExpansionOverrides: {},
    tail: null,
    autoScrollLocked: true,
  });

  // Node #1: has diffStats (even with partial: true) + durationMs -> two-line structure, NO ~ and NO is-partial, title tooltip preserved
  assert.match(
    rendered,
    /<button class="node-head"[^>]*data-node-id="relay:54e0055cfc301d58:hop:1"[^>]*><span class="step-num">#1<\/span><span class="node-main"><span class="node-title" title="developer · 初版编码实现">developer · 初版编码实现<\/span><span class="node-meta"><span class="diff-pill" title="[^"]+"><span class="diff-cat">Code<\/span><span class="diff-sep">·<\/span><span class="diff-add">\+528<\/span><span class="diff-sep">·<\/span><span class="diff-del">-65<\/span><\/span><span class="dur">40s<\/span><\/span><\/span><\/button>/,
    'node with diffStats and durationMs must render .node-main > .node-title + .node-meta without ~ or is-partial',
  );
  const partialDiffHtml = env.panel.renderDiffPillHtml({
    category: 'Code',
    addedLines: 12,
    deletedLines: 3,
    partial: true,
    breakdownTooltip: 'Code +12 / -3（部分统计：超限或损坏记录已略过）',
  });
  assert.ok(partialDiffHtml.includes('title="Code +12 / -3（部分统计：超限或损坏记录已略过）"'));
  assert.equal(partialDiffHtml.includes('~'), false, 'renderDiffPillHtml must never emit ~ even when partial=true');
  assert.equal(partialDiffHtml.includes('is-partial'), false, 'renderDiffPillHtml must never emit is-partial class');

  // Node #2: waiting_human without diffStats & durationMs -> row 2 shows 无文件改动 + 待处理
  assert.match(
    rendered,
    /<button class="node-head"[^>]*data-node-id="main:pause:54e0055cfc301d58:2"[^>]*><span class="step-num">#2<\/span><span class="node-main"><span class="node-title" title="主会话 · 线上真机验收">主会话 · 线上真机验收<\/span><span class="node-meta"><span class="diff-empty">无文件改动<\/span><span class="dur">待处理<\/span><\/span><\/span><\/button>/,
    'waiting_human node without diffStats/durationMs must render 无文件改动 and 待处理 in .node-meta',
  );

  // Node #3 & #4: in_progress / delivering without diffStats or category -> row 2 shows 无文件改动 + 进行中
  assert.match(
    rendered,
    /<button class="node-head"[^>]*data-node-id="relay:54e0055cfc301d58:hop:3"[^>]*><span class="step-num">#3<\/span><span class="node-main"><span class="node-title" title="reviewer · 正在执行代码审查">reviewer · 正在执行代码审查<\/span><span class="node-meta"><span class="diff-empty">无文件改动<\/span><span class="dur">进行中<\/span><\/span><\/span><\/button>/,
    'in_progress node without durationMs must render 进行中 placeholder',
  );
  assert.match(
    rendered,
    /<button class="node-head"[^>]*data-node-id="relay:54e0055cfc301d58:hop:4"[^>]*><span class="step-num">#4<\/span><span class="node-main"><span class="node-title" title="plan-verifier · 投递中">plan-verifier · 投递中<\/span><span class="node-meta"><span class="diff-empty">无文件改动<\/span><span class="dur">进行中<\/span><\/span><\/span><\/button>/,
    'delivering node with empty diffStats object must fallback to 无文件改动 and 进行中',
  );

  // CSS assertions on generated index.html
  const html = env.html;
  const nodeHeadRule = html.match(/\.node-head\s*\{[^}]*\}/);
  assert.ok(nodeHeadRule, 'must contain .node-head CSS rule');
  assert.match(nodeHeadRule[0], /align-items:\s*flex-start\b/);
  assert.match(nodeHeadRule[0], /padding:\s*7px 9px\b/);
  assert.match(nodeHeadRule[0], /gap:\s*7px\b/);

  const stepNumRule = html.match(/\.step-num\s*\{[^}]*\}/);
  assert.ok(stepNumRule, 'must contain .step-num CSS rule');
  assert.match(stepNumRule[0], /line-height:\s*17px\b/);

  const nodeMainRule = html.match(/\.node-main\s*\{[^}]*\}/);
  assert.ok(nodeMainRule, 'must contain .node-main CSS rule');
  assert.match(nodeMainRule[0], /flex-direction:\s*column\b/);
  assert.match(nodeMainRule[0], /min-width:\s*0\b/);

  const nodeMetaRule = html.match(/\.node-meta\s*\{[^}]*\}/);
  assert.ok(nodeMetaRule, 'must contain .node-meta CSS rule');
  assert.match(nodeMetaRule[0], /justify-content:\s*space-between\b/);
  assert.match(nodeMetaRule[0], /min-height:\s*14px\b/);

  const diffEmptyRule = html.match(/\.diff-empty\s*\{[^}]*\}/);
  assert.ok(diffEmptyRule, 'must contain .diff-empty CSS rule');
  assert.match(diffEmptyRule[0], /font-size:\s*10\.5px\b/);

  const diffPillRule = html.match(/\.diff-pill\s*\{[^}]*\}/);
  assert.ok(diffPillRule, 'must contain .diff-pill CSS rule');
  assert.match(diffPillRule[0], /border:\s*0\b/, '.diff-pill must have border: 0');
  assert.match(diffPillRule[0], /background:\s*transparent\b/, '.diff-pill must have background: transparent');
  assert.match(diffPillRule[0], /border-radius:\s*0\b/, '.diff-pill must have border-radius: 0');
  assert.match(diffPillRule[0], /padding:\s*0\b/, '.diff-pill must have padding: 0');
  assert.equal(/border-radius:\s*999px/i.test(diffPillRule[0]), false, '.diff-pill must NOT use capsule border-radius: 999px');
  assert.equal(/\.diff-pill\.is-partial\s*\{/.test(html), false, '.diff-pill.is-partial dashed border rule must be removed');
  assert.equal(/\.pill-row\s*\{|\.pill\s*\{|\.pill-dot\b|\.pill-txt\b/.test(html), false, 'unused .pill-row/.pill CSS rules must be removed');
});
