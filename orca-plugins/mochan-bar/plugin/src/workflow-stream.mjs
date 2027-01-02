/**
 * Private visibility-lease & live tail stream state machine for `workflow-worker.mjs`.
 * Keeps `streamGeneration`, `cursorResetSeq`, `panelVisSeq`, and `pendingGetStateCount`
 * isolated so hidden panels hold zero WAL watchers and stale responses never leak.
 */

const LEASE_TTL_MS = 8_000;
const TAIL_COALESCE_MS = 120;
const TAIL_FALLBACK_MS = 1_500;
const MAX_VIS_SEQ_ENTRIES = 64;
const AGENT_SESSION_WAL_NAME = 'agent-session-domain.db-wal';

export function createWorkflowStreamManager({
  watchPaths,
  watchImpl,
  setTimeoutImpl,
  clearTimeoutImpl,
  setIntervalImpl,
  clearIntervalImpl,
  invokeProbe,
  postPanel,
  getWorkflowKey,
  getStreamTarget,
  buildPanelStatePayload,
  isDisposed,
}) {
  let streamGeneration = 0;
  let cursorResetSeq = 0;
  let nextLeaseGen = 1;

  /** @type {Map<string, { gen: number, timer: any, abortCleanup: (() => void) | null }>} */
  const activeLeases = new Map();
  /** @type {Map<string, number>} */
  const panelVisSeq = new Map();
  /** @type {Map<string, number>} */
  const pendingGetStateCount = new Map();

  let activeStreamTupleKey = null;
  let tailCursor = null;
  let lastWorking = null;
  let lastTurnState = null;
  let latestTail = null;
  let needsTailResync = false;
  let walWatcher = null;
  let tailCoalesceTimer = null;
  let tailFallbackTimer = null;
  let inFlightStreamGen = null;
  let inFlightTailPromise = null;
  let tailDirty = false;
  let tailAbort = null;

  function bumpPanelVisSeq(panelId) {
    if (!panelId) return;
    const next = (panelVisSeq.get(panelId) ?? 0) + 1;
    panelVisSeq.delete(panelId);
    panelVisSeq.set(panelId, next);
    if (panelVisSeq.size > MAX_VIS_SEQ_ENTRIES) {
      for (const k of [...panelVisSeq.keys()]) {
        if (panelVisSeq.size <= MAX_VIS_SEQ_ENTRIES) break;
        if (activeLeases.has(k) || (pendingGetStateCount.get(k) || 0) > 0) continue;
        panelVisSeq.delete(k);
      }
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
    if (activeLeases.size === 0) {
      needsTailResync = latestTail !== null;
      cursorResetSeq += 1;
      tailCursor = null;
      lastWorking = null;
      lastTurnState = null;
    }
    tailDirty = false;
    clearTailTimers();
    closeWalWatcher();
    abortInFlightTail();
  }

  function resetStreamTargetIfChanged() {
    const wfKey = getWorkflowKey();
    const target = getStreamTarget();
    const nextTuple =
      wfKey && target?.nodeId && target?.sessionId
        ? `${wfKey}\0${target.nodeId}\0${target.sessionId}`
        : null;
    if (nextTuple === activeStreamTupleKey) return false;
    activeStreamTupleKey = nextTuple;
    cursorResetSeq += 1;
    tailCursor = null;
    lastWorking = null;
    lastTurnState = null;
    latestTail = null;
    needsTailResync = false;
    stopTailPipeline({ bumpGeneration: true });
    return true;
  }

  function syncFallbackTimer() {
    const target = getStreamTarget();
    const shouldRun =
      !isDisposed() &&
      activeLeases.size > 0 &&
      target !== null &&
      (latestTail === null ||
        needsTailResync ||
        latestTail.working === true ||
        latestTail.awaitingNewTurn === true);
    if (shouldRun && tailFallbackTimer === null) {
      tailFallbackTimer = setIntervalImpl(() => {
        if (isDisposed() || activeLeases.size === 0 || !getStreamTarget()) {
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
    if (isDisposed() || activeLeases.size === 0 || !getStreamTarget()) return;
    if (tailCoalesceTimer !== null) return;
    tailCoalesceTimer = setTimeoutImpl(() => {
      tailCoalesceTimer = null;
      void pollTailNow();
    }, TAIL_COALESCE_MS);
  }

  function ensureWalWatcher() {
    if (walWatcher !== null || isDisposed()) return;
    try {
      walWatcher = watchImpl(watchPaths.orcaDataDir, { persistent: false }, (_eventType, fname) => {
        if (isDisposed() || activeLeases.size === 0) return;
        if (fname && String(fname) !== AGENT_SESSION_WAL_NAME) return;
        scheduleCoalescedTail();
      });
      walWatcher?.unref?.();
      walWatcher?.on?.('error', () => closeWalWatcher());
    } catch {
      walWatcher = null;
    }
  }

  function buildTailArgs(target) {
    const args = [
      'tail',
      '--orca-data-dir',
      watchPaths.orcaDataDir,
      '--session-id',
      target.sessionId,
      '--json',
    ];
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

  function pollTailNow() {
    if (isDisposed() || activeLeases.size === 0) return Promise.resolve();
    const wfKey = getWorkflowKey();
    const target = getStreamTarget();
    if (!wfKey || !target?.sessionId) return Promise.resolve();
    if (inFlightTailPromise !== null && inFlightStreamGen === streamGeneration) {
      tailDirty = true;
      return inFlightTailPromise;
    }
    const myGen = streamGeneration;
    const myResetSeq = cursorResetSeq;
    const ac = new AbortController();
    tailAbort = ac;
    inFlightStreamGen = myGen;
    tailDirty = false;
    const p = (async () => {
      try {
        const res = await invokeProbe(buildTailArgs(target), ac.signal);
        if (
          isDisposed() ||
          activeLeases.size === 0 ||
          myGen !== streamGeneration ||
          myResetSeq !== cursorResetSeq
        ) {
          return;
        }
        if (res && res.schemaVersion === 1) {
          needsTailResync = false;
          if (res.cursor && typeof res.cursor === 'object') {
            tailCursor = res.cursor;
          }
          if (typeof res.working === 'boolean') lastWorking = res.working;
          if (res.latestTurnState === null || typeof res.latestTurnState === 'string') {
            lastTurnState = res.latestTurnState;
          }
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
        if (inFlightTailPromise === p) {
          inFlightTailPromise = null;
          inFlightStreamGen = null;
        }
        if (tailDirty && !isDisposed() && activeLeases.size > 0 && myGen === streamGeneration) {
          tailDirty = false;
          scheduleCoalescedTail();
        }
      }
    })();
    inFlightTailPromise = p;
    return p;
  }

  function reconcileTailStream() {
    if (isDisposed() || activeLeases.size === 0 || !getStreamTarget()) {
      stopTailPipeline({ bumpGeneration: activeLeases.size === 0 && inFlightTailPromise !== null });
      return;
    }
    ensureWalWatcher();
    syncFallbackTimer();
    if ((latestTail === null || needsTailResync) && inFlightStreamGen !== streamGeneration) {
      void pollTailNow();
    }
  }

  function releaseLease(panelId, expectedGen = null) {
    const existing = activeLeases.get(panelId);
    if (!existing) {
      if (expectedGen === null) bumpPanelVisSeq(panelId);
      return;
    }
    if (expectedGen !== null && existing.gen !== expectedGen) return;
    bumpPanelVisSeq(panelId);
    clearTimeoutImpl(existing.timer);
    if (existing.abortCleanup) existing.abortCleanup();
    activeLeases.delete(panelId);
    if (activeLeases.size === 0) {
      stopTailPipeline({ bumpGeneration: true });
    }
  }

  function renewLease(panelId, signal) {
    if (!panelId || isDisposed()) return;
    const prev = activeLeases.get(panelId);
    if (prev) {
      clearTimeoutImpl(prev.timer);
      if (prev.abortCleanup) prev.abortCleanup();
    }
    const gen = nextLeaseGen++;
    let abortCleanup = null;
    if (signal) {
      if (signal.aborted) {
        bumpPanelVisSeq(panelId);
        activeLeases.delete(panelId);
        if (activeLeases.size === 0) stopTailPipeline({ bumpGeneration: true });
        return;
      }
      const onAbort = () => releaseLease(panelId, gen);
      signal.addEventListener('abort', onAbort, { once: true });
      abortCleanup = () => signal.removeEventListener('abort', onAbort);
    }
    const timer = setTimeoutImpl(() => releaseLease(panelId, gen), LEASE_TTL_MS);
    activeLeases.set(panelId, { gen, timer, abortCleanup });
  }

  function beginPendingGetState(panelId) {
    const startVisSeq = panelId ? (panelVisSeq.get(panelId) ?? 0) : 0;
    if (panelId) {
      pendingGetStateCount.set(panelId, (pendingGetStateCount.get(panelId) ?? 0) + 1);
    }
    return startVisSeq;
  }

  function endPendingGetState(panelId) {
    if (!panelId) return;
    const rem = (pendingGetStateCount.get(panelId) ?? 1) - 1;
    if (rem <= 0) pendingGetStateCount.delete(panelId);
    else pendingGetStateCount.set(panelId, rem);
  }

  function applyVisibilityAfterGetState(panelId, visible, startVisSeq, signal) {
    if (!panelId) return;
    if (visible === false) {
      releaseLease(panelId);
      return;
    }
    if (!isDisposed() && !signal?.aborted && (panelVisSeq.get(panelId) ?? 0) === startVisSeq) {
      const wasEmpty = activeLeases.size === 0;
      renewLease(panelId, signal);
      if (wasEmpty && activeLeases.size > 0) {
        postPanel('workflowRelay.snapshot', buildPanelStatePayload());
      }
      reconcileTailStream();
    }
  }

  function setVisibility(panelId, visible, signal) {
    if (visible === true) {
      const wasEmpty = activeLeases.size === 0;
      renewLease(panelId, signal);
      if (wasEmpty && activeLeases.size > 0) {
        postPanel('workflowRelay.snapshot', buildPanelStatePayload());
      }
      reconcileTailStream();
    } else {
      releaseLease(panelId);
    }
    return { ok: true, activeLeaseCount: activeLeases.size, streamGeneration };
  }

  async function forceResetAndPollTail() {
    needsTailResync = latestTail !== null;
    cursorResetSeq += 1;
    tailCursor = null;
    lastWorking = null;
    lastTurnState = null;
    if (activeLeases.size > 0 && getStreamTarget()) {
      if (inFlightTailPromise !== null) {
        abortInFlightTail();
        await inFlightTailPromise.catch(() => {});
      }
      await pollTailNow();
    }
  }

  function deactivateAll() {
    for (const panelId of [...activeLeases.keys()]) {
      releaseLease(panelId);
    }
    stopTailPipeline({ bumpGeneration: true });
  }

  return {
    getStreamGeneration: () => streamGeneration,
    getLatestTail: () => latestTail,
    resetStreamTargetIfChanged,
    reconcileTailStream,
    beginPendingGetState,
    endPendingGetState,
    applyVisibilityAfterGetState,
    setVisibility,
    forceResetAndPollTail,
    deactivateAll,
  };
}
