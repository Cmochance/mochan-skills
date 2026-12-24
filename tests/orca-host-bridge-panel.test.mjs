import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';

const base = new URL('../orca-plugins/host-bridge/', import.meta.url);
const read = (f) => fs.readFileSync(new URL(f, base), 'utf8');
const html = read('plugin/panel/index.html');

function createMockPanelDom(handlers, requests) {
  const root = new Map();
  const node = (tag = 'div') => ({
    tag,
    children: [],
    style: {},
    dataset: {},
    attributes: {},
    textContent: '',
    disabled: false,
    hidden: false,
    className: '',
    setAttribute(k, v) { this.attributes[k] = v; },
    append(...items) { this.children.push(...items); },
    replaceChildren(...items) { this.children = items; },
  });
  const get = (id) => {
    if (!root.has(id)) root.set(id, node());
    return root.get(id);
  };
  const doc = {
    getElementById: get,
    createElement: node,
  };
  const win = {
    orca: {
      plugin: {
        on(name, fn) { handlers[name] = fn; },
        request(name, payload) { return requests(name, payload); },
      },
    },
  };
  return { root, get, doc, win };
}

function collectText(el) {
  if (!el) return '';
  return [el.textContent || '', ...(el.children || []).map(collectText)].filter(Boolean).join('\n');
}

test('panel enforces strict CSP, >=18 --orca-* theme tokens, bounded file lengths, zero native select/innerHTML/external assets', () => {
  for (const folder of ['rust/src', 'plugin/src', 'plugin/panel']) {
    for (const name of fs.readdirSync(new URL(folder, base))) {
      const lines = read(`${folder}/${name}`).trim().split('\n').length;
      assert.ok(lines < 750, `${folder}/${name} has ${lines} lines (>= 750)`);
    }
  }
  assert.match(html, /Content-Security-Policy/i);
  assert.match(html, /default-src 'none'/i);
  assert.doesNotMatch(html, /<select\b|innerHTML|outerHTML|insertAdjacentHTML/i);
  assert.doesNotMatch(html, /<script[^>]*src=|<link[^>]*href=|https?:\/\//i);
  const tokens = new Set(html.match(/--orca-[a-z-]+/g) || []);
  assert.ok(tokens.size >= 18, `expected >= 18 --orca-* tokens, got ${tokens.size}`);
  assert.doesNotMatch(read('plugin/src/worker.mjs'), /\bsetInterval\b/);
});

test('panel renders sanitized diagnostics without leaking authToken or absolute paths', async () => {
  const handlers = {};
  const sampleState = {
    settings: { enabled: true, showStatusBar: true, allowMutatingRpc: true },
    daemonState: 'running',
    loading: false,
    status: {
      ok: true,
      protocolVersion: 1,
      daemon: { running: true, pid: 1234, bridgeId: 'abcd1234efgh5678', socketName: 'bridge-v1.sock', allowMutatingRpc: true },
      channelA: { available: true, runtimeId: 'rt-abc123', readOnlyCount: 32, mutatingCount: 18 },
      channelB: {
        available: true,
        topology: {
          profileId: 'local-default',
          revision: 9,
          sourceKind: 'parts',
          executionHostId: 'local',
          activeWorktreeId: 'wt-1',
          activeGroupId: 'grp-1',
          layoutKind: 'single',
          groupCount: 1,
          isSingleNativeChatGroup: true,
          activeTab: {
            tabId: 'tab-1',
            entityId: 'ent-1',
            contentType: 'agent-session',
            executionHostId: 'local',
            viewMode: null,
            targetKind: 'native_chat',
            activeLeafId: null,
            paneKey: null,
          },
        },
      },
      channelC: { supported: true, trusted: true, orcaRunning: true },
    },
    lastInspect: {
      profileId: 'local-default',
      targetWorktreeId: 'wt-1',
      targetTabId: 'tab-1',
      draftKind: 'plain_text',
      utf16Len: 14,
      hasPills: false,
      focused: true,
    },
  };

  const { get, doc, win } = createMockPanelDom(handlers, async (name) => {
    if (name === 'hostBridge.state') return sampleState;
    return { ok: true };
  });

  const scriptMatch = html.match(/<script>([\s\S]*?)<\/script>/);
  assert.ok(scriptMatch, 'panel must have inline script');
  vm.runInNewContext(scriptMatch[1], { window: win, document: doc }, { timeout: 1000 });
  await new Promise((r) => setImmediate(r));

  const bodyText = [
    collectText(get('daemon-card')),
    collectText(get('channel-a-body')),
    collectText(get('channel-b-body')),
    collectText(get('channel-c-body')),
  ].join('\n');

  assert.match(bodyText, /bridge-v1\.sock/);
  assert.match(bodyText, /32/);
  assert.match(bodyText, /18/);
  assert.match(bodyText, /local-default/);
  assert.match(bodyText, /native_chat/);
  assert.match(bodyText, /plain_text/);
  assert.doesNotMatch(bodyText, /authToken|\/Users\/|\/private\/tmp/);
});

test('panel actionSeq isolates out-of-order responses and always re-enables buttons in finally', async () => {
  const handlers = {};
  const pendingPings = [];
  const { get, doc, win } = createMockPanelDom(handlers, (name) => {
    if (name === 'hostBridge.state') {
      return Promise.resolve({
        settings: { enabled: true, showStatusBar: true, allowMutatingRpc: false },
        daemonState: 'running',
        loading: false,
        status: null,
      });
    }
    if (name === 'hostBridge.pingRpc') {
      return new Promise((resolve, reject) => pendingPings.push({ resolve, reject }));
    }
    if (name === 'hostBridge.inspectComposer') {
      return Promise.reject(new Error('transport failed'));
    }
    return Promise.resolve({ ok: true });
  });

  vm.runInNewContext(html.match(/<script>([\s\S]*?)<\/script>/)[1], { window: win, document: doc }, { timeout: 1000 });
  await new Promise((r) => setImmediate(r));

  const pingBtn = get('btn-ping');
  const inspectBtn = get('btn-inspect');

  // Fire ping #1, then trigger ping #2 before #1 settles (simulating stale out-of-order resolution).
  const p1 = pingBtn.onclick();
  assert.equal(pingBtn.disabled, true);
  // Simulate button clicked again via refresh / second action sequence.
  const p2 = pingBtn.onclick();

  // Resolve #2 first with fresh runtimeId, then resolve stale #1 with stale runtimeId.
  pendingPings[1].resolve({ ok: true, result: { data: { runtimeId: 'fresh-rt-2', appVersion: '1.4.320' } } });
  await p2;
  assert.match(get('notice').textContent, /fresh-rt-2/);

  pendingPings[0].resolve({ ok: true, result: { data: { runtimeId: 'stale-rt-1', appVersion: '1.4.300' } } });
  await p1;
  assert.match(get('notice').textContent, /fresh-rt-2/, 'stale response must not overwrite newer notice');
  assert.equal(pingBtn.disabled, false, 'ping button must be re-enabled in finally');

  // Inspect rejection must still re-enable button in finally and show sanitized notice.
  await inspectBtn.onclick();
  assert.equal(inspectBtn.disabled, false, 'inspect button must be re-enabled after rejection');
  assert.ok(get('notice').textContent.length > 0);
});

test('panel shared noticeSeq clears recovered state errors, preserves faster Ping feedback, and deduplicates repeat errors', async () => {
  const handlers = {};
  const pending = { refresh: [], ping: [], inspect: [] };
  const baseState = {
    settings: { enabled: true, showStatusBar: true, allowMutatingRpc: false },
    daemonState: 'running',
    loading: false,
    status: null,
    lastError: null,
  };

  const { get, doc, win } = createMockPanelDom(handlers, (name) => {
    if (name === 'hostBridge.state') return Promise.resolve({ ...baseState });
    if (name === 'hostBridge.refresh') return new Promise((r) => pending.refresh.push(r));
    if (name === 'hostBridge.pingRpc') return new Promise((r) => pending.ping.push(r));
    if (name === 'hostBridge.inspectComposer') return new Promise((r) => pending.inspect.push(r));
    return Promise.resolve({ ok: true });
  });

  vm.runInNewContext(html.match(/<script>([\s\S]*?)<\/script>/)[1], { window: win, document: doc }, { timeout: 1000 });
  await new Promise((r) => setImmediate(r));

  // 1. State error shown, then cleared automatically when lastError becomes null.
  handlers['hostBridge.state']({ ...baseState, daemonState: 'error', lastError: 'bridge_unavailable' });
  assert.match(get('notice').textContent, /不可用/);
  handlers['hostBridge.state']({ ...baseState, daemonState: 'running', lastError: null });
  assert.equal(get('notice').textContent, '', 'clearing lastError must clear stale state-error notice');

  // 2. Slow refresh pending while fast Ping succeeds -> slow refresh completion MUST NOT erase Ping notice!
  const slowRefresh = get('btn-refresh').onclick();
  const fastPing = get('btn-ping').onclick();
  pending.ping.shift()({ ok: true, result: { data: { runtimeId: 'rt-fast', appVersion: '1.4.320' } } });
  await fastPing;
  assert.match(get('notice').textContent, /rt-fast/);
  pending.refresh.shift()({ ...baseState, lastError: null });
  await slowRefresh;
  assert.match(get('notice').textContent, /rt-fast/, 'slow refresh must not erase newer Ping feedback');

  // 3. Slow inspect pending while manual refresh clicks -> notice clears immediately, late inspect cannot overwrite.
  const slowInspect = get('btn-inspect').onclick();
  const clearRefresh = get('btn-refresh').onclick();
  assert.equal(get('notice').textContent, '', 'manual refresh must clear prior notice on click');
  pending.inspect.shift()({ ok: true, result: { draftKind: 'plain_text', utf16Len: 5 } });
  await slowInspect;
  assert.equal(get('notice').textContent, '', 'late inspect response must not overwrite newer refresh clear');
  assert.equal(get('btn-inspect').disabled, false);
  pending.refresh.shift()({ ...baseState, lastError: null });
  await clearRefresh;

  // 4. Repeat inspect error push (before or after Ping) must not overwrite Ping feedback, while NEW daemon error does!
  handlers['hostBridge.state']({ ...baseState, lastError: 'no_active_chat' });
  assert.match(get('notice').textContent, /对话输入框/);
  const pingAfterErr = get('btn-ping').onclick();
  // Duplicate state push before Ping response
  handlers['hostBridge.state']({ ...baseState, lastError: 'no_active_chat' });
  pending.ping.shift()({ ok: true, result: { data: { runtimeId: 'rt-ok', appVersion: '1.4.320' } } });
  await pingAfterErr;
  assert.match(get('notice').textContent, /rt-ok/);
  // Duplicate state push after Ping response MUST NOT overwrite Ping success notice
  handlers['hostBridge.state']({ ...baseState, lastError: 'no_active_chat' });
  assert.match(get('notice').textContent, /rt-ok/, 'repeated state error must not clobber Ping notice');
  // NEW daemon error (bridge_unavailable !== no_active_chat) MUST display immediately!
  handlers['hostBridge.state']({ ...baseState, daemonState: 'error', lastError: 'bridge_unavailable' });
  assert.match(get('notice').textContent, /不可用/, 'new daemon error must display immediately');
});

test('panel defaults Channel A policy counts to 32 read-only and 20 mutating when counts are omitted', async () => {
  const handlers = {};
  const { get, doc, win } = createMockPanelDom(handlers, async (name) => {
    if (name === 'hostBridge.state') {
      return {
        settings: { enabled: true, showStatusBar: true, allowMutatingRpc: true },
        daemonState: 'running',
        loading: false,
        status: { channelA: { available: true } },
      };
    }
    return { ok: true };
  });

  vm.runInNewContext(html.match(/<script>([\s\S]*?)<\/script>/)[1], { window: win, document: doc }, { timeout: 1000 });
  await new Promise((r) => setImmediate(r));

  const chAText = collectText(get('channel-a-body'));
  assert.match(chAText, /只读 32 \/ 写入 20/);
});
