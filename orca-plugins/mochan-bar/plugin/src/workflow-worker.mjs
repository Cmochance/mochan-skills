/**
 * Workflow Relay right-sidebar & status-bar controller bundled inside `mochan-bar`.
 * Zero external dependencies (pure Node ESM).
 *
 * Visibility & stream discipline:
 * - Panel visibility uses an 8s lease renewed every 3s while open.
 * - When activeLeases reaches 0, WAL fs.watch, 120ms coalesce & 1500ms fallback
 *   timers, and any in-flight `tail` subprocess are torn down immediately.
 * - Tail state & cursors are isolated by (workflowKey, nodeId, sessionId, streamGeneration).
 */

import fs from 'node:fs';
import os from 'node:os';
import {
  HANDLE_SAFE_MAX_BYTES,
  POST_SAFE_MAX_BYTES,
  normalizeSettings,
  resolveWatchPaths,
  resolveWorkflowProbeBinary,
  runWorkflowProbe,
  utf8JsonBytes,
} from './workflow-probe-runner.mjs';

const STATUS_BAR_ID = 'workflow-relay';
const LEASE_TTL_MS = 8_000;
const TOPOLOGY_DEBOUNCE_MS = 250;
const TOPOLOGY_POLL_MS = 30_000;
const TAIL_COALESCE_MS = 120;
const TAIL_FALLBACK_MS = 1_500;
const AGENT_SESSION_WAL_NAME = 'agent-session-domain.db-wal';

export function createWorkflowRelayController(orca, deps = {}) {
  const home = deps.home ?? os.homedir();
  const env = deps.env ?? process.env;
  const platform = deps.platform ?? process.platform;
  const fsImpl = deps.fsImpl ?? fs;
  const watchImpl = deps.watchImpl ?? fs.watch;
  const setTimeoutImpl = deps.setTimeoutImpl ?? setTimeout;
  const clearTimeoutImpl = deps.clearTimeoutImpl ?? clearTimeout;
  const setIntervalImpl = deps.setIntervalImpl ?? setInterval;
  const clearIntervalImpl = deps.clearIntervalImpl ?? clearInterval;
  const probeBin =
    deps.probeBin !== undefined
      ? deps.probeBin
      : resolveWorkflowProbeBinary({ pluginDir: deps.pluginDir, home, platform, fsImpl });
  const runProbeImpl = deps.runProbeImpl ?? runWorkflowProbe;
  const watchPaths = resolveWatchPaths(home, env, platform);

  let settings = normalizeSettings(null);
  let disposed = false;
  let contextEpoch = 1;
  let snapshotSeq = 0;
  let streamGeneration = 0;
  let explicitSelectedKey = null;
  let lastAutoGoodKey = null;
  let latestSnapshot = null;

  /** @type {Map<string, Map<string, boolean>>} */
  const expansionByWorkflow = new Map();

  /** @type {Map<string, { gen: number, timer: any, abortCleanup: (() => void) | null }>} */
  const activeLeases = new Map();
  let nextLeaseGen = 1;

  // Topology refresh state
  let topologyPollTimer = null;
  let topologyDebounceTimer = null;
  let snapshotInFlight = null;
  let snapshotDirty = false;
  let snapshotAbort = null;
  const topologyWatchers = [];

  // Tail stream state (strictly active ONLY when activeLeases.size > 0 && activeStreamTarget != null)
  let activeStreamTupleKey = null;
  let tailCursor = null;
  let lastWorking = null;
  let lastTurnState = null;
  let latestTail = null;
  let walWatcher = null;
  let tailCoalesceTimer = null;
  let tailFallbackTimer = null;
  let tailInFlight = false;
  let tailDirty = false;
  let tailAbort = null;

  const disposables = [];

  function currentWorkflowKey() {
    return latestSnapshot?.activeWorkflow?.key ?? null;
  }

  function currentStreamTarget() {
    return latestSnapshot?.activeWorkflow?.activeStreamTarget ?? null;
  }

  function getOverridesObject(wfKey) {
    if (!wfKey) return {};
    const map = expansionByWorkflow.get(wfKey);
    if (!map || map.size === 0) return {};
    return Object.fromEntries(map.entries());
  }

  function buildPanelStatePayload() {
    return {
      kind: 'snapshot',
      contextEpoch,
      snapshotSeq,
      streamGeneration,
      explicitSelectedKey,
      snapshot: latestSnapshot,
      tail: latestTail,
      nodeExpansionOverrides: getOverridesObject(currentWorkflowKey()),
    };
  }

  function postPanel(channel, payload) {
    if (disposed || !orca?.panels?.post) return;
    let wire = payload;
    if (channel === 'workflowRelay.snapshot' && utf8JsonBytes(wire) > POST_SAFE_MAX_BYTES) {
      wire = { kind: 'snapshotReady', contextEpoch, snapshotSeq };
    }
    try {
      orca.panels.post(channel, wire);
    } catch {
      /* no open panels */
    }
  }

  async function pushStatusBar(sbPayload) {
    if (disposed || !orca?.host?.has?.('statusBar.update')) return;
    try {
      if (!settings.showStatusBar) {
        await orca.host.call('statusBar.update', { id: STATUS_BAR_ID, visible: false });
        return;
      }
      await orca.host.call('statusBar.update', {
        id: STATUS_BAR_ID,
        text: sbPayload?.text || 'Relay: --',
        tone: sbPayload?.tone || 'neutral',
        tooltip: sbPayload?.tooltip || 'Workflow Relay',
        visible: true,
      });
    } catch {
      /* ignore */
    }
  }

  function clearTailTimers() {
    if (tailCoalesceTimer !== null) {
      clearTimeoutImpl(tailCoalesceTimer);
      tailCoalesceTimer = null;
    }
    if (tailFallbackTimer !== null) {
      clearIntervalImpl(tailFallbackTimer);
      tailFallbackTimer = null;
    }
  }

  function closeWalWatcher() {
    if (walWatcher !== null) {
      try {
        walWatcher.close();
      } catch {
        /* ignore */
      }
      walWatcher = null;
    }
  }

  function abortInFlightTail() {
    if (tailAbort !== null) {
      tailAbort.abort();
      tailAbort = null;
    }
  }

  function stopTailPipeline({ bumpGeneration = false } = {}) {
    if (bumpGeneration) streamGeneration += 1;
    tailDirty = false;
    clearTailTimers();
    closeWalWatcher();
    abortInFlightTail();
  }

  function resetStreamTargetIfChanged() {
    const wfKey = currentWorkflowKey();
    const target = currentStreamTarget();
    const nextTuple =
      wfKey && target?.nodeId && target?.sessionId
        ? `${wfKey}\0${target.nodeId}\0${target.sessionId}`
        : null;
    if (nextTuple === activeStreamTupleKey) return false;
    activeStreamTupleKey = nextTuple;
    tailCursor = null;
    lastWorking = null;
    lastTurnState = null;
    latestTail = null;
    stopTailPipeline({ bumpGeneration: true });
    return true;
  }

  function syncFallbackTimer() {
    const target = currentStreamTarget();
    const shouldRun =
      !disposed &&
      activeLeases.size > 0 &&
      target !== null &&
      (latestTail === null || latestTail.working === true || latestTail.awaitingNewTurn === true);
    if (shouldRun && tailFallbackTimer === null) {
      tailFallbackTimer = setIntervalImpl(() => {
        if (disposed || activeLeases.size === 0 || !currentStreamTarget()) {
          stopTailPipeline();
          return;
        }
        void pollTailNow();
      }, TAIL_FALLBACK_MS);
    } else if (!shouldRun && tailFallbackTimer !== null) {
      clearIntervalImpl(tailFallbackTimer);
      tailFallbackTimer = null;
    }
  }

  function scheduleCoalescedTail() {
    if (disposed || activeLeases.size === 0 || !currentStreamTarget()) return;
    if (tailCoalesceTimer !== null) return;
    tailCoalesceTimer = setTimeoutImpl(() => {
      tailCoalesceTimer = null;
      void pollTailNow();
    }, TAIL_COALESCE_MS);
  }

  function ensureWalWatcher() {
    if (walWatcher !== null || disposed) return;
    try {
      walWatcher = watchImpl(watchPaths.orcaDataDir, { persistent: false }, (_eventType, fname) => {
        if (disposed || activeLeases.size === 0) return;
        if (fname && String(fname) !== AGENT_SESSION_WAL_NAME) return;
        scheduleCoalescedTail();
      });
      walWatcher?.unref?.();
      walWatcher?.on?.('error', () => {
        closeWalWatcher();
      });
    } catch {
      walWatcher = null;
    }
  }

  function buildTailArgs(target) {
    const args = ['tail', '--session-id', target.sessionId, '--json'];
    if (tailCursor?.source) args.push('--cursor-source', String(tailCursor.source));
    if (tailCursor?.epoch) args.push('--cursor-epoch', String(tailCursor.epoch));
    if (typeof tailCursor?.sequence === 'number') {
      args.push('--cursor-seq', String(tailCursor.sequence));
    }
    if (typeof lastWorking === 'boolean') args.push('--last-working', String(lastWorking));
    if (typeof lastTurnState === 'string' && lastTurnState.length > 0) {
      args.push('--last-turn-state', lastTurnState);
    }
    if (typeof target.sendStartedAtMs === 'number') {
      args.push('--hop-send-started-at-ms', String(target.sendStartedAtMs));
    }
    if (typeof target.baselineTurnAtMs === 'number') {
      args.push('--baseline-turn-at-ms', String(target.baselineTurnAtMs));
    }
    return args;
  }

  async function pollTailNow() {
    if (disposed || activeLeases.size === 0) return;
    const wfKey = currentWorkflowKey();
    const target = currentStreamTarget();
    if (!wfKey || !target?.sessionId) return;
    if (tailInFlight) {
      tailDirty = true;
      return;
    }
    const myGen = streamGeneration;
    const ac = new AbortController();
    tailAbort = ac;
    tailInFlight = true;
    tailDirty = false;
    try {
      const res = await runProbeImpl(probeBin, buildTailArgs(target), ac.signal);
      if (disposed || activeLeases.size === 0 || myGen !== streamGeneration) return;
      if (res && res.schemaVersion === 1) {
        if (res.cursor && typeof res.cursor === 'object') {
          tailCursor = res.cursor;
        }
        if (typeof res.working === 'boolean') lastWorking = res.working;
        if (typeof res.latestTurnState === 'string') lastTurnState = res.latestTurnState;
        if (res.mode !== 'unchanged') {
          latestTail = res;
          postPanel('workflowRelay.tail', {
            streamGeneration: myGen,
            workflowKey: wfKey,
            nodeId: target.nodeId,
            sessionId: target.sessionId,
            tail: res,
          });
        }
        syncFallbackTimer();
      }
    } catch {
      /* ignore transient tail error */
    } finally {
      if (tailAbort === ac) tailAbort = null;
      tailInFlight = false;
      if (tailDirty && !disposed && activeLeases.size > 0 && myGen === streamGeneration) {
        tailDirty = false;
        scheduleCoalescedTail();
      }
    }
  }

  function reconcileTailStream() {
    if (disposed || activeLeases.size === 0 || !currentStreamTarget()) {
      stopTailPipeline({ bumpGeneration: activeLeases.size === 0 && tailInFlight });
      return;
    }
    ensureWalWatcher();
    syncFallbackTimer();
    if (latestTail === null && !tailInFlight) {
      void pollTailNow();
    }
  }

  function releaseLease(panelInstanceId, expectedGen = null) {
    const existing = activeLeases.get(panelInstanceId);
    if (!existing) return;
    if (expectedGen !== null && existing.gen !== expectedGen) return;
    clearTimeoutImpl(existing.timer);
    if (existing.abortCleanup) existing.abortCleanup();
    activeLeases.delete(panelInstanceId);
    if (activeLeases.size === 0) {
      stopTailPipeline({ bumpGeneration: true });
    }
  }

  function renewLease(panelInstanceId, signal) {
    if (!panelInstanceId || disposed) return;
    const prev = activeLeases.get(panelInstanceId);
    if (prev) {
      clearTimeoutImpl(prev.timer);
      if (prev.abortCleanup) prev.abortCleanup();
    }
    const gen = nextLeaseGen++;
    let abortCleanup = null;
    if (signal) {
      if (signal.aborted) {
        activeLeases.delete(panelInstanceId);
        if (activeLeases.size === 0) stopTailPipeline({ bumpGeneration: true });
        return;
      }
      const onAbort = () => releaseLease(panelInstanceId, gen);
      signal.addEventListener('abort', onAbort, { once: true });
      abortCleanup = () => signal.removeEventListener('abort', onAbort);
    }
    const timer = setTimeoutImpl(() => releaseLease(panelInstanceId, gen), LEASE_TTL_MS);
    activeLeases.set(panelInstanceId, { gen, timer, abortCleanup });
  }

  function buildSnapshotArgs() {
    const args = ['snapshot', '--json'];
    if (explicitSelectedKey) {
      args.push('--selected-key', explicitSelectedKey);
    } else if (lastAutoGoodKey) {
      args.push('--last-auto-key', lastAutoGoodKey);
    }
    return args;
  }

  function refreshSnapshot({ bumpEpoch = false } = {}) {
    if (disposed) return Promise.resolve(null);
    if (bumpEpoch) contextEpoch += 1;
    if (snapshotInFlight) {
      snapshotDirty = true;
      return snapshotInFlight;
    }
    const run = (async () => {
      try {
        do {
          snapshotDirty = false;
          const runEpoch = contextEpoch;
          const ac = new AbortController();
          snapshotAbort = ac;
          let res = null;
          try {
            res = await runProbeImpl(probeBin, buildSnapshotArgs(), ac.signal);
          } catch {
            res = null;
          } finally {
            if (snapshotAbort === ac) snapshotAbort = null;
          }
          if (disposed || runEpoch !== contextEpoch) continue;
          if (res && res.schemaVersion === 1) {
            latestSnapshot = res;
            snapshotSeq += 1;
            if (!explicitSelectedKey && res.selectedKey && res.matchTier !== 'sticky_home' && res.matchTier !== 'none') {
              lastAutoGoodKey = res.selectedKey;
            }
            resetStreamTargetIfChanged();
            await pushStatusBar(res.statusBar);
            postPanel('workflowRelay.snapshot', buildPanelStatePayload());
            reconcileTailStream();
          }
        } while (snapshotDirty && !disposed);
      } finally {
        snapshotInFlight = null;
      }
      return latestSnapshot;
    })();
    snapshotInFlight = run;
    return run;
  }

  function scheduleTopologyRefresh({ bumpEpoch = false } = {}) {
    if (disposed) return;
    if (bumpEpoch) contextEpoch += 1;
    if (topologyDebounceTimer !== null) clearTimeoutImpl(topologyDebounceTimer);
    topologyDebounceTimer = setTimeoutImpl(() => {
      topologyDebounceTimer = null;
      void refreshSnapshot();
    }, TOPOLOGY_DEBOUNCE_MS);
  }

  function tryAddTopologyWatcher(targetPath) {
    try {
      const w = watchImpl(targetPath, { persistent: false }, () => {
        scheduleTopologyRefresh();
      });
      w?.unref?.();
      w?.on?.('error', () => {
        /* ignore watcher errors when directory rotates */
      });
      topologyWatchers.push(w);
    } catch {
      /* ignore missing watch target */
    }
  }

  async function handleOpenSession(input) {
    if (!input || typeof input !== 'object') {
      return { ok: false, errorCode: 'stale_or_unknown_node' };
    }
    if (input.contextEpoch !== contextEpoch || !latestSnapshot?.activeWorkflow) {
      return { ok: false, errorCode: 'stale_or_unknown_node' };
    }
    if (input.selectedKey != null && input.selectedKey !== latestSnapshot.selectedKey) {
      return { ok: false, errorCode: 'stale_or_unknown_node' };
    }
    const nodeId = typeof input.nodeId === 'string' ? input.nodeId : '';
    const nodes = Array.isArray(latestSnapshot.activeWorkflow.nodes)
      ? latestSnapshot.activeWorkflow.nodes
      : [];
    const node = nodes.find((n) => n.nodeId === nodeId);
    const jt = node?.jumpTarget;
    if (!jt || !jt.sessionId) {
      return { ok: false, errorCode: 'stale_or_unknown_node' };
    }

    if (jt.kind === 'bot') {
      if (!jt.bot) return { ok: false, errorCode: 'stale_or_unknown_node' };
      return runProbeImpl(
        probeBin,
        ['open-session', '--kind', 'bot', '--session-id', jt.sessionId, '--bot', jt.bot, '--json'],
        undefined,
      );
    }
    if (jt.kind === 'main') {
      if (jt.worktreeId && orca?.host?.has?.('workspace.open')) {
        await orca.host.call('workspace.open', { workspaceId: jt.worktreeId }).catch(() => {});
      }
      const args = ['open-session', '--kind', 'main', '--session-id', jt.sessionId];
      if (jt.worktreeId) args.push('--worktree', jt.worktreeId);
      args.push('--json');
      return runProbeImpl(probeBin, args, undefined);
    }
    return { ok: false, errorCode: 'stale_or_unknown_node' };
  }

  function registerHandlers() {
    const reg = (d) => {
      if (d) disposables.push(d);
    };

    reg(
      orca.commands.register('workflowRelay.refresh', () => {
        return refreshSnapshot();
      }),
    );
    reg(
      orca.commands.register('workflowRelay.statusBarPress', async () => {
        void refreshSnapshot();
        if (settings.toggleRightSidebarOnStatusClick && orca?.host?.has?.('commands.run')) {
          await orca.host.call('commands.run', { action: 'sidebar.right.toggle' }).catch(() => {});
        }
      }),
    );

    reg(
      orca.events.on('workspace.changed', () => {
        scheduleTopologyRefresh({ bumpEpoch: true });
      }),
    );
    reg(
      orca.settings.onDidChange(async () => {
        if (disposed) return;
        try {
          settings = normalizeSettings(await orca.settings.get());
        } catch {
          return;
        }
        await pushStatusBar(settings.showStatusBar ? latestSnapshot?.statusBar : null);
      }),
    );

    const handle = (name, fn) =>
      orca.panels.handle(name, async (input, ctx) => {
        try {
          if (input && utf8JsonBytes(input) > 60 * 1024) {
            return { ok: false, errorCode: 'invalid_input' };
          }
          const reply = await fn(input, ctx);
          return utf8JsonBytes(reply) <= HANDLE_SAFE_MAX_BYTES
            ? reply
            : { ok: false, errorCode: 'response_too_large' };
        } catch {
          return { ok: false, errorCode: 'request_failed' };
        }
      });

    reg(
      handle('workflowRelay.getState', async (input, ctx) => {
        const panelId = typeof input?.panelInstanceId === 'string' ? input.panelInstanceId : '';
        if (typeof input?.selectedKey === 'string' && input.selectedKey.length > 0) {
          if (input.selectedKey !== explicitSelectedKey) {
            explicitSelectedKey = input.selectedKey;
            await refreshSnapshot({ bumpEpoch: true });
          }
        }
        if (latestSnapshot === null) {
          await (snapshotInFlight ?? refreshSnapshot());
        }
        if (panelId) {
          if (input?.visible === false) {
            releaseLease(panelId);
          } else {
            renewLease(panelId, ctx?.signal);
            reconcileTailStream();
          }
        }
        return buildPanelStatePayload();
      }),
    );

    reg(
      handle('workflowRelay.setVisibility', async (input, ctx) => {
        const panelId = typeof input?.panelInstanceId === 'string' ? input.panelInstanceId : '';
        if (!panelId) return { ok: false, errorCode: 'invalid_panel_id' };
        if (input?.visible === true) {
          renewLease(panelId, ctx?.signal);
          reconcileTailStream();
        } else {
          releaseLease(panelId);
        }
        return { ok: true, activeLeaseCount: activeLeases.size };
      }),
    );

    reg(
      handle('workflowRelay.selectInstance', async (input) => {
        const nextKey =
          typeof input?.key === 'string' && input.key.trim().length > 0 ? input.key.trim() : null;
        explicitSelectedKey = nextKey;
        await refreshSnapshot({ bumpEpoch: true });
        return buildPanelStatePayload();
      }),
    );

    reg(
      handle('workflowRelay.setNodeExpanded', async (input) => {
        const wfKey = currentWorkflowKey();
        const nodeId = typeof input?.nodeId === 'string' ? input.nodeId : '';
        if (!wfKey || !nodeId) return { ok: false, errorCode: 'invalid_node' };
        let map = expansionByWorkflow.get(wfKey);
        if (!map) {
          map = new Map();
          expansionByWorkflow.set(wfKey, map);
        }
        if (input.expanded === null || input.expanded === undefined) {
          map.delete(nodeId);
        } else {
          map.set(nodeId, Boolean(input.expanded));
        }
        return { ok: true, nodeExpansionOverrides: getOverridesObject(wfKey) };
      }),
    );

    reg(handle('workflowRelay.openSession', handleOpenSession));
  }

  async function start() {
    disposed = false;
    try {
      settings = normalizeSettings(await orca.settings.get());
    } catch {
      settings = normalizeSettings(null);
    }
    if (disposed) return;
    registerHandlers();
    tryAddTopologyWatcher(watchPaths.relaysDir);
    tryAddTopologyWatcher(watchPaths.historyDir);
    tryAddTopologyWatcher(watchPaths.stagingRoot);
    tryAddTopologyWatcher(watchPaths.orchestrationWalPath);
    topologyPollTimer = setIntervalImpl(() => {
      void refreshSnapshot();
    }, TOPOLOGY_POLL_MS);
    void refreshSnapshot();
  }

  async function deactivate() {
    disposed = true;
    for (const panelId of [...activeLeases.keys()]) {
      releaseLease(panelId);
    }
    stopTailPipeline({ bumpGeneration: true });
    if (topologyDebounceTimer !== null) {
      clearTimeoutImpl(topologyDebounceTimer);
      topologyDebounceTimer = null;
    }
    if (topologyPollTimer !== null) {
      clearIntervalImpl(topologyPollTimer);
      topologyPollTimer = null;
    }
    if (snapshotAbort !== null) {
      snapshotAbort.abort();
      snapshotAbort = null;
    }
    while (topologyWatchers.length > 0) {
      try {
        topologyWatchers.pop()?.close();
      } catch {
        /* ignore */
      }
    }
    while (disposables.length > 0) {
      try {
        disposables.pop()?.dispose();
      } catch {
        /* ignore */
      }
    }
  }

  return { start, deactivate, refresh: refreshSnapshot };
}
