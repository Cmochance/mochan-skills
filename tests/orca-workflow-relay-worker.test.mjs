import test from 'node:test';
import assert from 'node:assert/strict';

import { createWorkflowRelayController } from '../orca-plugins/mochan-bar/plugin/src/workflow-worker.mjs';
import {
  WORKFLOW_SETTINGS_MAP,
  createOrcaBarController,
  createScopedOrca,
} from '../orca-plugins/mochan-bar/plugin/src/worker.mjs';

function makeFakeClock(startMs = 1_798_800_000_000) {
  let nowMs = startMs;
  let nextId = 1;
  /** @type {Map<number, { fn: Function, at: number, interval: number | null }>} */
  const timers = new Map();

  function setTimeoutImpl(fn, ms = 0) {
    const id = nextId++;
    timers.set(id, { fn, at: nowMs + Math.max(0, Number(ms) || 0), interval: null });
    return id;
  }
  function clearTimeoutImpl(id) {
    timers.delete(id);
  }
  function setIntervalImpl(fn, ms = 0) {
    const id = nextId++;
    const step = Math.max(1, Number(ms) || 1);
    timers.set(id, { fn, at: nowMs + step, interval: step });
    return id;
  }
  function clearIntervalImpl(id) {
    timers.delete(id);
  }
  async function advance(deltaMs) {
    const target = nowMs + deltaMs;
    while (true) {
      let earliestId = null;
      let earliestAt = Infinity;
      for (const [id, t] of timers.entries()) {
        if (t.at <= target && t.at < earliestAt) {
          earliestAt = t.at;
          earliestId = id;
        }
      }
      if (earliestId === null) break;
      const entry = timers.get(earliestId);
      nowMs = entry.at;
      if (entry.interval !== null) {
        entry.at = nowMs + entry.interval;
      } else {
        timers.delete(earliestId);
      }
      entry.fn();
      await new Promise((r) => setImmediate(r));
    }
    nowMs = target;
  }

  return {
    now: () => nowMs,
    timers,
    setTimeoutImpl,
    clearTimeoutImpl,
    setIntervalImpl,
    clearIntervalImpl,
    advance,
  };
}

function makeMockOrca(initialSettings = {}) {
  const settings = { ...initialSettings };
  const commands = new Map();
  const events = new Map();
  const panelHandlers = new Map();
  const settingsListeners = new Set();
  const posted = [];
  const hostCalls = [];
  const logs = [];

  const orca = {
    commands: {
      register(id, handler) {
        commands.set(id, handler);
        return { dispose() { commands.delete(id); } };
      },
    },
    events: {
      on(name, cb) {
        if (!events.has(name)) events.set(name, new Set());
        events.get(name).add(cb);
        return { dispose() { events.get(name)?.delete(cb); } };
      },
    },
    panels: {
      handle(name, cb) {
        panelHandlers.set(name, cb);
        return { dispose() { panelHandlers.delete(name); } };
      },
      post(channel, payload) {
        posted.push({ channel, payload });
      },
    },
    settings: {
      async get(key) {
        if (key !== undefined) return settings[key];
        return { ...settings };
      },
      async set(key, value) {
        settings[key] = value;
      },
      onDidChange(cb) {
        settingsListeners.add(cb);
        return { dispose() { settingsListeners.delete(cb); } };
      },
    },
    host: {
      has(method) {
        return ['statusBar.update', 'commands.run', 'workspace.open'].includes(method);
      },
      async call(method, params) {
        hostCalls.push({ method, params });
        return { ok: true };
      },
    },
    log(msg) { logs.push(msg); },
  };

  function emitEvent(name, payload) {
    for (const cb of [...(events.get(name) || [])]) cb(payload);
  }
  function emitSettingChange(key, value) {
    settings[key] = value;
    for (const cb of [...settingsListeners]) cb({ key });
  }

  return { orca, commands, panelHandlers, posted, hostCalls, logs, emitEvent, emitSettingChange };
}

function makeSnapshot({
  key = 'mochan-skills:CHX-224',
  matchTier = 'active_tab_issue',
  nodeId = 'hop:inst1:2',
  sessionId = 'chat-shipper-1',
  sendStartedAtMs = 1_798_800_000_000,
  baselineTurnAtMs = 1_798_799_999_000,
  extraSummary = '',
} = {}) {
  return {
    schemaVersion: 1,
    generatedAtMs: 1_798_800_000_500,
    matchTier,
    selectedKey: key,
    statusBar: { text: 'Relay: CHX-224 · shipper', tone: 'accent', tooltip: 'Active relay' },
    instances: [
      { key, projectSlug: 'mochan-skills', issue: 'CHX-224', status: 'active', hopCount: 2, updatedAtMs: 1_798_800_000_500 },
      { key: 'mochan-skills:CHX-169', projectSlug: 'mochan-skills', issue: 'CHX-169', status: 'completed', hopCount: 5, updatedAtMs: 1_798_799_000_000 },
    ],
    activeWorkflow: {
      key,
      projectSlug: 'mochan-skills',
      issue: 'CHX-224',
      branch: 'feat/chx224-workflow-relay-sidebar',
      overallStatus: 'active',
      activeStreamTarget: nodeId
        ? { nodeId, sessionId, bot: 'shipper', sendStartedAtMs, baselineTurnAtMs }
        : null,
      nodes: [
        {
          nodeId: 'main:kickoff',
          stepNumber: 1,
          kind: 'main_session',
          role: 'coordinator',
          title: '主会话 · 需求讨论与立项',
          state: 'completed',
          badgeText: '已立项',
          badgeTone: 'success',
          defaultExpanded: false,
          summaryBullets: extraSummary ? [extraSummary] : ['立项完成'],
          jumpTarget: {
            kind: 'main',
            sessionId: 'main-session-uuid-1',
            worktreeId: 'wt-id-1',
            buttonLabel: '跳回主窗口',
          },
        },
        {
          nodeId: nodeId || 'hop:inst1:2',
          stepNumber: 2,
          kind: 'bot_step',
          role: 'shipper',
          title: 'shipper · 发版与验证',
          state: 'in_progress',
          badgeText: '执行中',
          badgeTone: 'accent',
          defaultExpanded: true,
          summaryBullets: [],
          jumpTarget: {
            kind: 'bot',
            bot: 'shipper',
            sessionId,
            buttonLabel: '打开 shipper 侧聊',
          },
        },
      ],
    },
  };
}

function makeWatchTracker() {
  const watchers = [];
  function watchImpl(targetPath, optsOrCb, maybeCb) {
    const cb = typeof optsOrCb === 'function' ? optsOrCb : maybeCb;
    const entry = { path: targetPath, cb, closed: false };
    watchers.push(entry);
    return {
      close() { entry.closed = true; },
      unref() {},
      on() {},
    };
  }
  return { watchers, watchImpl };
}

test('visible panel idle > 16s keeps 8s lease alive via 3s renewal and stops cleanly after expiry', async () => {
  const clock = makeFakeClock();
  const { orca, panelHandlers, posted } = makeMockOrca();
  const { watchers, watchImpl } = makeWatchTracker();
  const probeCalls = [];

  const ctrl = createWorkflowRelayController(orca, {
    probeBin: '/fake/workflow-relay-probe',
    now: clock.now,
    setTimeoutImpl: clock.setTimeoutImpl,
    clearTimeoutImpl: clock.clearTimeoutImpl,
    setIntervalImpl: clock.setIntervalImpl,
    clearIntervalImpl: clock.clearIntervalImpl,
    watchImpl,
    runProbeImpl: async (_bin, args) => {
      probeCalls.push([...args]);
      if (args[0] === 'snapshot') return makeSnapshot();
      if (args[0] === 'tail') {
        return {
          schemaVersion: 1,
          mode: 'replace',
          source: 'orcad_history',
          cursor: { source: 'orcad_history', epoch: 'ep1', sequence: probeCalls.length },
          working: true,
          latestTurnState: 'running',
          awaitingNewTurn: false,
          toolPills: [],
          streamBlocks: [{ id: 'b1', role: 'assistant', kind: 'text', text: `tick-${probeCalls.length}` }],
        };
      }
      return { ok: true };
    },
  });

  await ctrl.start();
  await new Promise((r) => setImmediate(r));

  // Hidden before panel opens: 0 WAL watchers & 0 tail calls
  assert.equal(probeCalls.some((a) => a[0] === 'tail'), false);

  // Open visible panel
  const state = await panelHandlers.get('workflowRelay.getState')({ panelInstanceId: 'panel-1', visible: true });
  await new Promise((r) => setImmediate(r));
  assert.equal(state.snapshot.selectedKey, 'mochan-skills:CHX-224');

  const walWatchers = () => watchers.filter((w) => !w.closed && w.path.includes('orca'));
  assert.ok(walWatchers().length >= 1, 'visible panel with activeStreamTarget must watch WAL dir');
  const tailCountBeforeIdle = probeCalls.filter((a) => a[0] === 'tail').length;
  assert.ok(tailCountBeforeIdle >= 1);

  // Idle for 18s (> 16s) with 3s lease renewal -> lease never expires, 1.5s fallback keeps polling
  for (let step = 0; step < 6; step++) {
    await clock.advance(3_000);
    await panelHandlers.get('workflowRelay.setVisibility')({ panelInstanceId: 'panel-1', visible: true });
  }
  assert.ok(walWatchers().length >= 1, 'WAL watcher must remain active after > 16s with 3s renewals');
  assert.ok(probeCalls.filter((a) => a[0] === 'tail').length > tailCountBeforeIdle + 4);
  assert.ok(posted.some((m) => m.channel === 'workflowRelay.tail'));

  // Stop renewing and advance 9s (> 8s lease TTL) -> lease expires, WAL watcher closes, tail polling stops
  await clock.advance(9_000);
  const openWalAfterExpiry = watchers.filter((w) => !w.closed && w.path.endsWith('/orca'));
  assert.equal(openWalAfterExpiry.length, 0, 'WAL watcher must close immediately after 8s lease expiry');
  const tailCountAtExpiry = probeCalls.filter((a) => a[0] === 'tail').length;
  await clock.advance(6_000);
  assert.equal(probeCalls.filter((a) => a[0] === 'tail').length, tailCountAtExpiry, 'no tail calls after lease expiry');

  await ctrl.deactivate();
});

test('hidden/0x0/ctx.signal abort tears down WAL watcher & timers and aborts in-flight tail; late stale generation is dropped', async () => {
  const clock = makeFakeClock();
  const { orca, panelHandlers, posted } = makeMockOrca();
  const { watchers, watchImpl } = makeWatchTracker();

  let resolveDeferredTail;
  let capturedTailSignal = null;
  let tailCallIndex = 0;

  const ctrl = createWorkflowRelayController(orca, {
    probeBin: '/fake/workflow-relay-probe',
    now: clock.now,
    setTimeoutImpl: clock.setTimeoutImpl,
    clearTimeoutImpl: clock.clearTimeoutImpl,
    setIntervalImpl: clock.setIntervalImpl,
    clearIntervalImpl: clock.clearIntervalImpl,
    watchImpl,
    runProbeImpl: async (_bin, args, signal) => {
      if (args[0] === 'snapshot') return makeSnapshot();
      if (args[0] === 'tail') {
        tailCallIndex += 1;
        capturedTailSignal = signal;
        return await new Promise((resolve) => {
          resolveDeferredTail = resolve;
        });
      }
      return { ok: true };
    },
  });

  await ctrl.start();
  await new Promise((r) => setImmediate(r));

  // First open with oldCtx; re-open same panelInstanceId with newCtx -> aborting oldCtx must NOT drop new lease
  const oldAc = new AbortController();
  const newAc = new AbortController();
  await panelHandlers.get('workflowRelay.getState')({ panelInstanceId: 'p1', visible: true }, { signal: oldAc.signal });
  await panelHandlers.get('workflowRelay.getState')({ panelInstanceId: 'p1', visible: true }, { signal: newAc.signal });
  await new Promise((r) => setImmediate(r));
  assert.equal(tailCallIndex, 1);

  oldAc.abort();
  await new Promise((r) => setImmediate(r));
  assert.equal(capturedTailSignal.aborted, false, 'stale leaseGen ctx.signal abort must NOT cancel newer lease');

  // Now hide panel -> immediately aborts in-flight tail and closes WAL watcher
  await panelHandlers.get('workflowRelay.setVisibility')({ panelInstanceId: 'p1', visible: false });
  assert.equal(capturedTailSignal.aborted, true, 'hiding panel must abort in-flight tail subprocess');
  assert.equal(watchers.filter((w) => !w.closed && w.path.endsWith('/orca')).length, 0);

  // Late response from aborted old generation must NOT be posted
  const postedBeforeLate = posted.filter((m) => m.channel === 'workflowRelay.tail').length;
  resolveDeferredTail({
    schemaVersion: 1,
    mode: 'replace',
    source: 'orcad_history',
    cursor: { source: 'orcad_history', epoch: 'ep1', sequence: 9 },
    working: true,
    latestTurnState: 'running',
    awaitingNewTurn: false,
    toolPills: [],
    streamBlocks: [{ id: 'late', role: 'assistant', kind: 'text', text: 'SHOULD_BE_DROPPED' }],
  });
  await new Promise((r) => setImmediate(r));
  assert.equal(posted.filter((m) => m.channel === 'workflowRelay.tail').length, postedBeforeLate);

  // Re-open with activeCtx and abort activeCtx -> tears down WAL watcher
  const activeAc = new AbortController();
  await panelHandlers.get('workflowRelay.getState')({ panelInstanceId: 'p2', visible: true }, { signal: activeAc.signal });
  await new Promise((r) => setImmediate(r));
  assert.ok(watchers.filter((w) => !w.closed && w.path.endsWith('/orca')).length >= 1);
  activeAc.abort();
  await new Promise((r) => setImmediate(r));
  assert.equal(watchers.filter((w) => !w.closed && w.path.endsWith('/orca')).length, 0);

  await ctrl.deactivate();
});

test('same side-chat entering a new hop increments streamGeneration and resets cursor without replay', async () => {
  const clock = makeFakeClock();
  const { orca, panelHandlers, commands } = makeMockOrca();
  const { watchImpl } = makeWatchTracker();
  let currentSnap = makeSnapshot({
    nodeId: 'hop:inst1:2',
    sessionId: 'chat-shipper-reused',
    sendStartedAtMs: 1_798_800_000_000,
    baselineTurnAtMs: 1_798_799_999_000,
  });
  const tailInvocations = [];

  const ctrl = createWorkflowRelayController(orca, {
    probeBin: '/fake/workflow-relay-probe',
    now: clock.now,
    setTimeoutImpl: clock.setTimeoutImpl,
    clearTimeoutImpl: clock.clearTimeoutImpl,
    setIntervalImpl: clock.setIntervalImpl,
    clearIntervalImpl: clock.clearIntervalImpl,
    watchImpl,
    runProbeImpl: async (_bin, args) => {
      if (args[0] === 'snapshot') return currentSnap;
      if (args[0] === 'tail') {
        tailInvocations.push([...args]);
        return {
          schemaVersion: 1,
          mode: 'replace',
          source: 'orcad_history',
          cursor: { source: 'orcad_history', epoch: 'ep1', sequence: 42 },
          working: true,
          latestTurnState: 'running',
          awaitingNewTurn: false,
          toolPills: [],
          streamBlocks: [{ id: 'x', role: 'assistant', kind: 'text', text: 'stream' }],
        };
      }
      return { ok: true };
    },
  });

  await ctrl.start();
  const s1 = await panelHandlers.get('workflowRelay.getState')({ panelInstanceId: 'p1', visible: true });
  await new Promise((r) => setImmediate(r));
  const gen1 = s1.streamGeneration;
  assert.equal(tailInvocations.length, 1);

  // Trigger a second tail on hop 2 -> should include cursor sequence 42 and last-turn-state running
  await clock.advance(1_500);
  assert.ok(tailInvocations.length >= 2);
  assert.equal(tailInvocations[1][tailInvocations[1].indexOf('--cursor-seq') + 1], '42');
  assert.equal(tailInvocations[1][tailInvocations[1].indexOf('--last-turn-state') + 1], 'running');

  // Now same sessionId advances to hop 3 (nodeId changes!)
  currentSnap = makeSnapshot({
    nodeId: 'hop:inst1:3',
    sessionId: 'chat-shipper-reused',
    sendStartedAtMs: 1_798_800_050_000,
    baselineTurnAtMs: 1_798_800_049_000,
  });
  await commands.get('workflowRelay.refresh')();
  await new Promise((r) => setImmediate(r));

  const s2 = await panelHandlers.get('workflowRelay.getState')({ panelInstanceId: 'p1', visible: true });
  assert.ok(s2.streamGeneration > gen1, 'entering a new hop on the same side-chat must increment streamGeneration');

  const hop3Call = tailInvocations.at(-1);
  assert.equal(hop3Call.includes('--cursor-seq'), false, 'new hop must reset tail cursor to prevent replay');
  assert.equal(hop3Call.includes('--cursor-epoch'), false);
  assert.equal(hop3Call[hop3Call.indexOf('--hop-send-started-at-ms') + 1], '1798800050000');
  assert.equal(hop3Call[hop3Call.indexOf('--baseline-turn-at-ms') + 1], '1798800049000');

  await ctrl.deactivate();
});

test('3-state nodeExpansionOverrides persists across panel reopen & snapshot updates, and selectInstance stays separate from lastAutoGoodKey', async () => {
  const clock = makeFakeClock();
  const { orca, panelHandlers, posted } = makeMockOrca();
  const { watchImpl } = makeWatchTracker();
  const snapshotArgs = [];
  let matchTier = 'active_tab_issue';

  const ctrl = createWorkflowRelayController(orca, {
    probeBin: '/fake/workflow-relay-probe',
    now: clock.now,
    setTimeoutImpl: clock.setTimeoutImpl,
    clearTimeoutImpl: clock.clearTimeoutImpl,
    setIntervalImpl: clock.setIntervalImpl,
    clearIntervalImpl: clock.clearIntervalImpl,
    watchImpl,
    runProbeImpl: async (_bin, args) => {
      if (args[0] === 'snapshot') {
        snapshotArgs.push([...args]);
        return makeSnapshot({ matchTier });
      }
      return { schemaVersion: 1, mode: 'unchanged', source: 'orcad_history', working: false, awaitingNewTurn: false, toolPills: [], streamBlocks: [] };
    },
  });

  await ctrl.start();
  await new Promise((r) => setImmediate(r));
  await panelHandlers.get('workflowRelay.getState')({ panelInstanceId: 'p1', visible: true });

  // Manually collapse a defaultExpanded: true node
  await panelHandlers.get('workflowRelay.setNodeExpanded')({ nodeId: 'hop:inst1:2', expanded: false });
  // Close & reopen panel -> override stays false
  await panelHandlers.get('workflowRelay.setVisibility')({ panelInstanceId: 'p1', visible: false });
  const reopened = await panelHandlers.get('workflowRelay.getState')({ panelInstanceId: 'p2', visible: true });
  assert.deepEqual(reopened.nodeExpansionOverrides, { 'hop:inst1:2': false });

  // Reset override with null -> removed
  await panelHandlers.get('workflowRelay.setNodeExpanded')({ nodeId: 'hop:inst1:2', expanded: null });
  const reset = await panelHandlers.get('workflowRelay.getState')({ panelInstanceId: 'p2', visible: true });
  assert.deepEqual(reset.nodeExpansionOverrides, {});

  // Explicit selection passes --selected-key; clearing to null restores auto without overwriting lastAutoGoodKey
  await panelHandlers.get('workflowRelay.selectInstance')({ key: 'mochan-skills:CHX-169' });
  const explicitCall = snapshotArgs.at(-1);
  assert.equal(explicitCall[explicitCall.indexOf('--selected-key') + 1], 'mochan-skills:CHX-169');

  await panelHandlers.get('workflowRelay.selectInstance')({ key: null });
  const autoCall = snapshotArgs.at(-1);
  assert.equal(autoCall.includes('--selected-key'), false);
  assert.equal(autoCall[autoCall.indexOf('--last-auto-key') + 1], 'mochan-skills:CHX-224');

  // sticky_home fallback must NOT overwrite lastAutoGoodKey with another key
  matchTier = 'sticky_home';
  await ctrl.refresh();
  await ctrl.refresh();
  const afterSticky = snapshotArgs.at(-1);
  assert.equal(afterSticky[afterSticky.indexOf('--last-auto-key') + 1], 'mochan-skills:CHX-224');

  // Oversized snapshot (> 220 KiB) degrades post to snapshotReady
  const hugeSnap = makeSnapshot({ extraSummary: 'A'.repeat(235 * 1024) });
  posted.length = 0;
  // Trigger a refresh via a fresh controller instance with huge snapshot
  const ctrlHuge = createWorkflowRelayController(orca, {
    probeBin: '/fake/workflow-relay-probe',
    now: clock.now,
    setTimeoutImpl: clock.setTimeoutImpl,
    clearTimeoutImpl: clock.clearTimeoutImpl,
    setIntervalImpl: clock.setIntervalImpl,
    clearIntervalImpl: clock.clearIntervalImpl,
    watchImpl,
    runProbeImpl: async (_bin, args) => (args[0] === 'snapshot' ? hugeSnap : { ok: true }),
  });
  await ctrlHuge.start();
  await new Promise((r) => setImmediate(r));
  const lastSnapPost = posted.filter((m) => m.channel === 'workflowRelay.snapshot').at(-1);
  assert.equal(lastSnapPost?.payload?.kind, 'snapshotReady');

  await ctrlHuge.deactivate();
  await ctrl.deactivate();
});

test('openSession resolves jumpTarget strictly by nodeId for current contextEpoch and calls workspace.open before main open-session', async () => {
  const clock = makeFakeClock();
  const { orca, panelHandlers, hostCalls } = makeMockOrca();
  const { watchImpl } = makeWatchTracker();
  const callOrder = [];

  const origHostCall = orca.host.call;
  orca.host.call = async (method, params) => {
    if (method === 'workspace.open') callOrder.push(`host:${method}:${params.workspaceId}`);
    return origHostCall(method, params);
  };

  const ctrl = createWorkflowRelayController(orca, {
    probeBin: '/fake/workflow-relay-probe',
    now: clock.now,
    setTimeoutImpl: clock.setTimeoutImpl,
    clearTimeoutImpl: clock.clearTimeoutImpl,
    setIntervalImpl: clock.setIntervalImpl,
    clearIntervalImpl: clock.clearIntervalImpl,
    watchImpl,
    runProbeImpl: async (_bin, args) => {
      if (args[0] === 'snapshot') return makeSnapshot();
      if (args[0] === 'open-session') {
        callOrder.push(`probe:${args.join(' ')}`);
        return { ok: true };
      }
      return { schemaVersion: 1, mode: 'unchanged', source: 'orcad_history', working: false, awaitingNewTurn: false, toolPills: [], streamBlocks: [] };
    },
  });

  await ctrl.start();
  const state = await panelHandlers.get('workflowRelay.getState')({ panelInstanceId: 'p1', visible: false });

  // Stale epoch rejected
  const staleRes = await panelHandlers.get('workflowRelay.openSession')({
    contextEpoch: state.contextEpoch - 1,
    selectedKey: state.snapshot.selectedKey,
    nodeId: 'hop:inst1:2',
  });
  assert.equal(staleRes.ok, false);
  assert.equal(staleRes.errorCode, 'stale_or_unknown_node');

  // Unknown nodeId rejected even if panel supplies spoofed sessionId/bot
  const spoofRes = await panelHandlers.get('workflowRelay.openSession')({
    contextEpoch: state.contextEpoch,
    selectedKey: state.snapshot.selectedKey,
    nodeId: 'non-existent-node',
    sessionId: 'attacker-session',
    bot: 'attacker-bot',
  });
  assert.equal(spoofRes.ok, false);
  assert.equal(spoofRes.errorCode, 'stale_or_unknown_node');
  assert.equal(callOrder.length, 0);

  // Valid bot node -> invokes open-session --kind bot with authoritative target
  const botRes = await panelHandlers.get('workflowRelay.openSession')({
    contextEpoch: state.contextEpoch,
    selectedKey: state.snapshot.selectedKey,
    nodeId: 'hop:inst1:2',
  });
  assert.equal(botRes.ok, true);
  assert.match(callOrder.at(-1), /probe:open-session --kind bot --session-id chat-shipper-1 --bot shipper --json/);

  // Valid main node -> workspace.open MUST precede open-session --kind main
  callOrder.length = 0;
  const mainRes = await panelHandlers.get('workflowRelay.openSession')({
    contextEpoch: state.contextEpoch,
    selectedKey: state.snapshot.selectedKey,
    nodeId: 'main:kickoff',
  });
  assert.equal(mainRes.ok, true);
  assert.equal(callOrder[0], 'host:workspace.open:wt-id-1');
  assert.match(
    callOrder[1],
    /probe:open-session --kind main --session-id main-session-uuid-1 --worktree wt-id-1 --json/,
  );
  assert.ok(hostCalls.some((c) => c.method === 'workspace.open' && c.params.workspaceId === 'wt-id-1'));

  await ctrl.deactivate();
});

test('worker.mjs 4-controller activation rollback, idempotent error-isolated deactivate, and WORKFLOW_SETTINGS_MAP scoping', async () => {
  const { orca, emitSettingChange } = makeMockOrca({
    workflowShowStatusBar: false,
    workflowToggleRightSidebarOnStatusClick: true,
    bridgeEnabled: false,
  });

  const scopedWorkflow = createScopedOrca(orca, WORKFLOW_SETTINGS_MAP);
  assert.deepEqual(await scopedWorkflow.settings.get(), {
    showStatusBar: false,
    toggleRightSidebarOnStatusClick: true,
  });
  const seen = [];
  scopedWorkflow.settings.onDidChange((c) => seen.push(c.key));
  emitSettingChange('workflowShowStatusBar', true);
  emitSettingChange('bridgeEnabled', true);
  assert.deepEqual(seen, ['showStatusBar']);

  // 4th controller failure rolls back bridge -> linear -> quota in exact reverse order
  const trace = [];
  const failing = createOrcaBarController(orca, {
    createQuota: () => ({
      async start() { trace.push('quota:start'); },
      async deactivate() { trace.push('quota:deactivate'); },
    }),
    createLinear: () => ({
      async start() { trace.push('linear:start'); },
      async deactivate() { trace.push('linear:deactivate'); },
    }),
    createBridge: () => ({
      async start() { trace.push('bridge:start'); },
      async deactivate() { trace.push('bridge:deactivate'); },
    }),
    createWorkflow: () => ({
      async start() {
        trace.push('workflow:start');
        throw new Error('workflow_boot_fail');
      },
      async deactivate() { trace.push('workflow:deactivate'); },
    }),
  });
  await assert.rejects(() => failing.start(), /workflow_boot_fail/);
  assert.deepEqual(trace, [
    'quota:start',
    'linear:start',
    'bridge:start',
    'workflow:start',
    'bridge:deactivate',
    'linear:deactivate',
    'quota:deactivate',
  ]);

  // Idempotent error-isolated 4-controller teardown
  const teardown = [];
  const okCtrl = createOrcaBarController(orca, {
    createQuota: () => ({
      async start() {},
      async deactivate() { teardown.push('quota:deactivate'); },
    }),
    createLinear: () => ({
      async start() {},
      async deactivate() { teardown.push('linear:deactivate'); },
    }),
    createBridge: () => ({
      async start() {},
      async deactivate() {
        teardown.push('bridge:deactivate-throw');
        throw new Error('bridge cleanup error');
      },
    }),
    createWorkflow: () => ({
      async start() {},
      async deactivate() { teardown.push('workflow:deactivate'); },
    }),
  });
  await okCtrl.start();
  await okCtrl.deactivate();
  await okCtrl.deactivate();
  assert.deepEqual(teardown, [
    'workflow:deactivate',
    'bridge:deactivate-throw',
    'linear:deactivate',
    'quota:deactivate',
  ]);
});
