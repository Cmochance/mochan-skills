/**
 * Workflow Relay right-sidebar & status-bar controller bundled inside `mochan-bar`.
 * Zero external dependencies (pure Node ESM).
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
import { createWorkflowStreamManager } from './workflow-stream.mjs';
import { createTopologyWatcherSet } from './workflow-watchers.mjs';

const STATUS_BAR_ID = 'workflow-relay';
const TOPOLOGY_DEBOUNCE_MS = 250;
const TOPOLOGY_POLL_MS = 30_000;
const MAX_EXPANSION_WORKFLOWS = 32;
const MAX_EXPANSION_NODES = 128;

export function createWorkflowRelayController(orca, deps = {}) {
  const home = deps.home ?? os.homedir();
  const env = deps.env ?? process.env;
  const platform = deps.platform ?? process.platform;
  const hasExplicitFs = deps.fsImpl !== undefined;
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
  let explicitSelectedKey = null;
  let lastAutoGoodKey = null;
  let latestSnapshot = null;

  /** @type {Map<string, Map<string, boolean>>} */
  const expansionByWorkflow = new Map();

  let topologyPollTimer = null;
  let topologyDebounceTimer = null;
  let snapshotInFlight = null;
  let snapshotDirty = false;
  let snapshotAbort = null;
  const disposables = [];

  function invokeProbe(args, signal) {
    return runProbeImpl(probeBin, args, signal, { env, platform });
  }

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

  const stream = createWorkflowStreamManager({
    watchPaths,
    watchImpl,
    setTimeoutImpl,
    clearTimeoutImpl,
    setIntervalImpl,
    clearIntervalImpl,
    invokeProbe,
    postPanel,
    getWorkflowKey: currentWorkflowKey,
    getStreamTarget: currentStreamTarget,
    buildPanelStatePayload: () => buildPanelStatePayload(),
    isDisposed: () => disposed,
  });

  const topologyWatcherSet = createTopologyWatcherSet({
    watchPaths,
    platform,
    fsImpl,
    hasExplicitFs,
    watchImpl,
    onChange: () => scheduleTopologyRefresh(),
  });

  function buildPanelStatePayload() {
    return {
      kind: 'snapshot',
      contextEpoch,
      snapshotSeq,
      streamGeneration: stream.getStreamGeneration(),
      explicitSelectedKey,
      snapshot: latestSnapshot,
      tail: stream.getLatestTail(),
      nodeExpansionOverrides: getOverridesObject(currentWorkflowKey()),
    };
  }

  async function pushStatusBar(sbPayload) {
    if (disposed || !orca?.host?.has?.('statusBar.update')) return;
    try {
      const visible = Boolean(settings.showStatusBar && sbPayload && sbPayload.visible !== false);
      if (!visible) {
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

  function buildSnapshotArgs() {
    const args = [
      'snapshot',
      '--orca-data-dir',
      watchPaths.orcaDataDir,
      '--relay-state-dir',
      watchPaths.relayStateDir,
      '--staging-root',
      watchPaths.stagingRoot,
      '--json',
    ];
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
          topologyWatcherSet.reconcile();
          const runEpoch = contextEpoch;
          const ac = new AbortController();
          snapshotAbort = ac;
          let res = null;
          try {
            res = await invokeProbe(buildSnapshotArgs(), ac.signal);
          } catch {
            res = null;
          } finally {
            if (snapshotAbort === ac) snapshotAbort = null;
          }
          if (disposed || runEpoch !== contextEpoch) continue;
          if (res && res.schemaVersion === 1) {
            const prevSelected = latestSnapshot?.selectedKey ?? null;
            if (prevSelected !== null && res.selectedKey !== prevSelected) {
              contextEpoch += 1;
            }
            latestSnapshot = res;
            snapshotSeq += 1;
            if (
              !explicitSelectedKey &&
              res.selectedKey &&
              res.matchTier !== 'sticky_home' &&
              res.matchTier !== 'none'
            ) {
              lastAutoGoodKey = res.selectedKey;
            }
            stream.resetStreamTargetIfChanged();
            await pushStatusBar(res.statusBar);
            postPanel('workflowRelay.snapshot', buildPanelStatePayload());
            stream.reconcileTailStream();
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

  async function forceRefreshNow() {
    if (disposed) return buildPanelStatePayload();
    await refreshSnapshot();
    await stream.forceResetAndPollTail();
    return buildPanelStatePayload();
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

  async function handleOpenSession(input) {
    if (!input || typeof input !== 'object') {
      return { ok: false, errorCode: 'stale_or_unknown_node' };
    }
    if (input.contextEpoch !== contextEpoch || !latestSnapshot?.activeWorkflow) {
      return { ok: false, errorCode: 'stale_or_unknown_node' };
    }
    if (
      typeof input.selectedKey !== 'string' ||
      input.selectedKey.length === 0 ||
      input.selectedKey !== latestSnapshot.selectedKey
    ) {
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
      return invokeProbe(
        [
          'open-session',
          '--orca-data-dir',
          watchPaths.orcaDataDir,
          '--kind',
          'bot',
          '--session-id',
          jt.sessionId,
          '--bot',
          jt.bot,
          '--json',
        ],
        undefined,
      );
    }
    if (jt.kind === 'main') {
      if (jt.worktreeId && orca?.host?.has?.('workspace.open')) {
        await orca.host.call('workspace.open', { workspaceId: jt.worktreeId }).catch(() => {});
      }
      const args = [
        'open-session',
        '--orca-data-dir',
        watchPaths.orcaDataDir,
        '--kind',
        'main',
        '--session-id',
        jt.sessionId,
      ];
      if (jt.worktreeId) args.push('--worktree', jt.worktreeId);
      args.push('--json');
      return invokeProbe(args, undefined);
    }
    return { ok: false, errorCode: 'stale_or_unknown_node' };
  }

  function registerHandlers() {
    const reg = (d) => {
      if (d) disposables.push(d);
    };

    reg(orca.commands.register('workflowRelay.refresh', () => forceRefreshNow()));
    reg(
      orca.commands.register('workflowRelay.statusBarPress', async () => {
        void forceRefreshNow();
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
        const startVisSeq = stream.beginPendingGetState(panelId);
        try {
          if (input?.forceRefresh === true) {
            await forceRefreshNow();
          } else if (latestSnapshot === null) {
            await (snapshotInFlight ?? refreshSnapshot());
          }
          stream.applyVisibilityAfterGetState(panelId, input?.visible, startVisSeq, ctx?.signal);
          return buildPanelStatePayload();
        } finally {
          stream.endPendingGetState(panelId);
        }
      }),
    );

    reg(
      handle('workflowRelay.setVisibility', async (input, ctx) => {
        const panelId = typeof input?.panelInstanceId === 'string' ? input.panelInstanceId : '';
        if (!panelId) return { ok: false, errorCode: 'invalid_panel_id' };
        return stream.setVisibility(panelId, input?.visible === true, ctx?.signal);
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
        const nodes = latestSnapshot?.activeWorkflow?.nodes;
        const knownNode = Array.isArray(nodes) && nodes.some((n) => n.nodeId === nodeId);
        if (!wfKey || !nodeId || !knownNode) return { ok: false, errorCode: 'invalid_node' };
        let map = expansionByWorkflow.get(wfKey);
        if (!map) {
          if (expansionByWorkflow.size >= MAX_EXPANSION_WORKFLOWS) {
            const oldest = expansionByWorkflow.keys().next().value;
            if (oldest !== undefined) expansionByWorkflow.delete(oldest);
          }
          map = new Map();
          expansionByWorkflow.set(wfKey, map);
        }
        if (input.expanded === null || input.expanded === undefined) {
          map.delete(nodeId);
        } else {
          if (!map.has(nodeId) && map.size >= MAX_EXPANSION_NODES) {
            const oldestNode = map.keys().next().value;
            if (oldestNode !== undefined) map.delete(oldestNode);
          }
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
    topologyWatcherSet.reconcile();
    topologyPollTimer = setIntervalImpl(() => {
      void refreshSnapshot();
    }, TOPOLOGY_POLL_MS);
    void refreshSnapshot();
  }

  async function deactivate() {
    disposed = true;
    stream.deactivateAll();
    topologyWatcherSet.closeAll();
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
