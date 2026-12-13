/**
 * Orca Desktop trusted-worker entry for the `linear-issues` plugin.
 * Zero external dependencies (pure Node ESM).
 */

import {
  AGENT_CATALOG,
  ALLOWED_AGENTS,
  PLUGIN_ROOT,
  PROBE_MAX_STDIN,
  applyIssueStateToCliPayload,
  applyIssueStateToSnapshot,
  defaultRunProbe,
  executeStartSession,
  findIssueByIdExact,
  findIssueInSnapshot,
  formatDataSourceLabel,
  gatherHostContext,
  isClosedStateType,
  isSameMutationContext,
  normalizePersonalApiKey,
  normalizeSettings,
  resolveOrcaBinPath,
  resolveProbeBinary,
} from './probe-runner.mjs';

export {
  AGENT_CATALOG,
  ALLOWED_AGENTS,
  defaultRunProbe,
  formatDataSourceLabel,
  normalizePersonalApiKey,
  resolveProbeBinary,
};

const STATUS_BAR_ID = 'project-summary';
const KEYRING_SLOT_NAME = 'linearApiKey';
const RPC_BUDGET_MS = 110_000;
const MODE_PRIORITY = { cached: 1, normal: 2, force: 3 };

function resolveWaiters(list, value) {
  while (list.length > 0) {
    const fn = list.shift();
    try { fn(value); } catch { /* ignore */ }
  }
}

export function createLinearIssuesController(orca, deps = {}) {
  const pluginRoot = deps.pluginRoot ?? PLUGIN_ROOT;
  const probeBin = deps.probeBin ?? resolveProbeBinary(pluginRoot);
  const runProbeImpl = deps.runProbeImpl ?? defaultRunProbe;
  const setIntervalImpl = deps.setIntervalImpl ?? setInterval;
  const clearIntervalImpl = deps.clearIntervalImpl ?? clearInterval;
  const orcaBin = deps.orcaBin !== undefined ? deps.orcaBin : resolveOrcaBinPath();
  const nowFn = deps.now ?? Date.now;

  let settings = normalizeSettings(null);
  let contextEpoch = 1;
  let currentSnapshotSeq = 0;
  let lastOrcaProjectKey = null;
  let latestSnapshot = null;
  let latestMutationContext = null;
  let lastFailureCode = null;
  let loading = false;
  let keyProtectionStatus = 'unknown';
  let inMemoryCliCache = null;

  let mutationGeneration = 0;
  let mutationChain = Promise.resolve();
  const dirtyDiskCacheProjects = new Map();
  const inFlightStateUpdates = new Set();
  const inFlightSessions = new Set();

  let timer = null;
  let activeFlightEpoch = null;
  let queued = null;
  let activeAbort = null;
  let disposed = false;
  const disposables = [];

  const currentActiveProjectKey = () => latestSnapshot?.activeOrcaProject?.orcaProjectKey ?? lastOrcaProjectKey;

  function postPanel(payload) {
    if (disposed || !orca?.panels?.post) return;
    try { orca.panels.post('linearIssues.state', payload); } catch { /* no open panels */ }
  }

  function viewSnapshot() {
    if (latestSnapshot) return latestSnapshot;
    if (lastFailureCode) {
      return {
        schemaVersion: 1,
        mappingStatus: 'source_unavailable',
        diagnosticCode: lastFailureCode,
        groups: [],
        counts: {},
        mutationContext: null,
        canMutateStates: false,
      };
    }
    return null;
  }

  function buildViewState(epoch) {
    return {
      contextEpoch: epoch,
      snapshotSeq: currentSnapshotSeq,
      loading,
      snapshot: viewSnapshot(),
      defaultAgent: settings.defaultAgent,
      agents: AGENT_CATALOG,
      keyProtectionStatus,
    };
  }

  function postStateForEpoch(runEpoch) {
    if (disposed || runEpoch !== contextEpoch) return;
    postPanel({ kind: 'snapshot', ...buildViewState(runEpoch) });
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
        text: sbPayload?.text || 'Linear: --',
        tone: sbPayload?.tone || 'neutral',
        tooltip: sbPayload?.tooltip || 'Linear Issues',
        visible: true,
      });
    } catch { /* ignore */ }
  }

  async function publishFailure(runEpoch, code, statusBarPayload) {
    if (disposed || runEpoch !== contextEpoch) return;
    if (!latestSnapshot) lastFailureCode = code;
    if (statusBarPayload) await pushStatusBar(statusBarPayload);
    postStateForEpoch(runEpoch);
  }

  async function checkSecretsProtection() {
    try {
      const res = await orca.host.call('secrets.protection', {});
      keyProtectionStatus = res && typeof res === 'object' && res.status === 'os-keyring'
        ? 'os-keyring'
        : 'unavailable';
    } catch {
      keyProtectionStatus = 'unavailable';
    }
    return keyProtectionStatus;
  }

  async function readSecretApiKey() {
    if ((await checkSecretsProtection()) !== 'os-keyring') return null;
    try {
      const val = await orca.secrets.get(KEYRING_SLOT_NAME);
      return typeof val === 'string' && val.length > 0 ? val : null;
    } catch {
      return null;
    }
  }

  function bumpEpoch({ clearCliCache = true } = {}) {
    contextEpoch += 1;
    currentSnapshotSeq += 1;
    if (clearCliCache) inMemoryCliCache = null;
    latestSnapshot = null;
    latestMutationContext = null;
    lastFailureCode = null;
    loading = true;
    queued = null;
    activeFlightEpoch = null;
    if (activeAbort !== null) { activeAbort.abort(); activeAbort = null; }
    postPanel({ kind: 'loading', contextEpoch, snapshotSeq: currentSnapshotSeq });
    return contextEpoch;
  }

  function resetTimer() {
    if (timer !== null) { clearIntervalImpl(timer); timer = null; }
    if (!disposed) timer = setIntervalImpl(() => trigger({ mode: 'normal' }), settings.refreshIntervalSec * 1000);
  }

  function validCliCacheForKey(orcaProjectKey) {
    if (!inMemoryCliCache || !orcaProjectKey || inMemoryCliCache.orcaProjectKey !== orcaProjectKey) return null;
    if (nowFn() > inMemoryCliCache.expiresAtMs) { inMemoryCliCache = null; return null; }
    return inMemoryCliCache.payload;
  }

  async function runFlight(initialMode, initialEpoch, initialWaiters = []) {
    let current = { mode: initialMode, epoch: initialEpoch, waiters: initialWaiters };
    activeFlightEpoch = initialEpoch;
    try {
      while (current !== null && !disposed) {
        const { mode, epoch: runEpoch, waiters } = current;
        if (runEpoch !== contextEpoch) {
          resolveWaiters(waiters, { ok: false, epoch: runEpoch, snapshot: null, errorCode: 'epoch_changed' });
          break;
        }
        loading = true;
        const startGen = mutationGeneration;

        const hostCtx = await gatherHostContext(orca);
        if (disposed || runEpoch !== contextEpoch) {
          resolveWaiters(waiters, { ok: false, epoch: runEpoch, snapshot: null, errorCode: 'epoch_changed' });
          break;
        }
        if (hostCtx.orcaProjectKey !== lastOrcaProjectKey) {
          inMemoryCliCache = null;
          lastOrcaProjectKey = hostCtx.orcaProjectKey;
        }

        const secretApiKey = await readSecretApiKey();
        if (disposed || runEpoch !== contextEpoch) {
          resolveWaiters(waiters, { ok: false, epoch: runEpoch, snapshot: null, errorCode: 'epoch_changed' });
          break;
        }

        const diskDirty = Boolean(hostCtx.orcaProjectKey && dirtyDiskCacheProjects.has(hostCtx.orcaProjectKey));
        const effectiveMode = diskDirty ? 'force' : mode;
        const args = ['query'];
        if (effectiveMode === 'force') args.push('--force-refresh');
        else if (effectiveMode === 'cached') args.push('--cached-only');

        const queryInput = {
          context: hostCtx.context,
          projects: hostCtx.projects,
          projectsTruncated: hostCtx.projectsTruncated,
          workspaces: hostCtx.workspaces,
          workspacesTruncated: hostCtx.workspacesTruncated,
          settingsMappingsJson: settings.projectMappingsJson || null,
          secretApiKey,
          useLinearIdxKey: settings.useLinearIdxKey,
          orcaBin: orcaBin || null,
          ttlSecs: settings.refreshIntervalSec,
          inMemoryRawIssues: effectiveMode === 'force' ? null : validCliCacheForKey(hostCtx.orcaProjectKey),
        };

        const byteLen = (o) => Buffer.byteLength(JSON.stringify(o), 'utf8');
        let inputBytes = byteLen(queryInput);
        if (inputBytes > PROBE_MAX_STDIN && queryInput.inMemoryRawIssues) {
          inMemoryCliCache = null;
          queryInput.inMemoryRawIssues = null;
          inputBytes = byteLen(queryInput);
        }

        let probeResult;
        if (inputBytes > PROBE_MAX_STDIN) {
          probeResult = { err: Object.assign(new Error('Probe input too large'), { code: 'INPUT_TOO_LARGE' }), stdout: '' };
        } else {
          const ac = new AbortController();
          activeAbort = ac;
          probeResult = await runProbeImpl(probeBin, args, queryInput, ac.signal);
          if (activeAbort === ac) activeAbort = null;
        }

        const { err, stdout } = probeResult;
        if (disposed || runEpoch !== contextEpoch) {
          resolveWaiters(waiters, { ok: false, epoch: runEpoch, snapshot: null, errorCode: 'epoch_changed' });
          break;
        }

        loading = false;
        let outcome = { ok: false, epoch: runEpoch, snapshot: null, errorCode: null };

        if (mutationGeneration !== startGen) {
          outcome.errorCode = 'superseded_by_mutation';
        } else if (err) {
          if (err.code === 'INPUT_TOO_LARGE') {
            orca.log('[warn] linear-issues-probe input exceeds 8 MiB');
            outcome.errorCode = 'invalid_input';
            await publishFailure(runEpoch, 'invalid_input', { text: 'Linear: error', tone: 'warning', tooltip: 'Host context too large for linear-issues-probe.' });
          } else if (err.code === 'ENOENT') {
            orca.log('[warn] linear-issues-probe binary not found');
            outcome.errorCode = 'cli_unavailable';
            await publishFailure(runEpoch, 'cli_unavailable', { text: 'Linear: build needed', tone: 'warning', tooltip: 'linear-issues-probe not found. Run make install-linear-issues in mochan-skills.' });
          } else if (err.name !== 'AbortError' && err.code !== 'ABORT_ERR') {
            orca.log('[warn] linear-issues-probe query failed');
            outcome.errorCode = err.message === 'Probe timeout' ? 'deadline_exceeded' : 'subprocess_failed';
            await publishFailure(runEpoch, outcome.errorCode, { text: 'Linear: error', tone: 'warning', tooltip: 'linear-issues-probe failed. Click to retry.' });
          } else {
            outcome.errorCode = 'aborted';
          }
        } else {
          let parsed = null;
          try { parsed = JSON.parse(stdout); } catch { orca.log('[warn] invalid probe JSON'); }
          if (parsed && typeof parsed === 'object' && parsed.schemaVersion === 1) {
            if (parsed.dataSource === 'orca_cli' && parsed.cliMemoryPayload) {
              inMemoryCliCache = {
                orcaProjectKey: parsed.cliMemoryPayload.orcaProjectKey,
                expiresAtMs: nowFn() + settings.refreshIntervalSec * 1000,
                payload: parsed.cliMemoryPayload,
              };
            }
            latestMutationContext = parsed.mutationContext ? structuredClone(parsed.mutationContext) : null;
            const cleanSnap = { ...parsed, cliMemoryPayload: null, mutationContext: null };
            latestSnapshot = cleanSnap;
            currentSnapshotSeq += 1;
            lastFailureCode = null;
            const dirtyGen = dirtyDiskCacheProjects.get(hostCtx.orcaProjectKey);
            if (dirtyGen !== undefined && startGen >= dirtyGen && cleanSnap.mappingStatus === 'mapped' && cleanSnap.stale === false) {
              dirtyDiskCacheProjects.delete(hostCtx.orcaProjectKey);
            }
            await pushStatusBar(cleanSnap.statusBar);
            postStateForEpoch(runEpoch);
            outcome = { ok: true, epoch: runEpoch, snapshot: cleanSnap, errorCode: null };
          } else {
            outcome.errorCode = 'malformed_response';
            await publishFailure(runEpoch, 'malformed_response', { text: 'Linear: error', tone: 'warning', tooltip: 'linear-issues-probe returned invalid output.' });
          }
        }

        resolveWaiters(waiters, outcome);
        if (disposed || runEpoch !== contextEpoch) break;
        if (queued && queued.epoch === contextEpoch) {
          current = { mode: queued.mode, epoch: queued.epoch, waiters: [] };
          queued = null;
        } else {
          current = null;
          queued = null;
        }
      }
    } finally {
      if (activeFlightEpoch === initialEpoch) activeFlightEpoch = null;
    }
  }

  function trigger({ mode = 'normal', epoch = contextEpoch } = {}) {
    if (disposed || epoch !== contextEpoch) return;
    if (activeFlightEpoch === epoch) {
      if (mode === 'normal' && queued === null) return;
      if (queued === null || queued.epoch < epoch || MODE_PRIORITY[mode] > MODE_PRIORITY[queued.mode]) {
        queued = { mode, epoch };
      }
      return;
    }
    void runFlight(mode, epoch);
  }

  function applyConfirmedIssueState(ctx, state, removed) {
    if (disposed) return null;
    if (inMemoryCliCache?.payload && inMemoryCliCache.orcaProjectKey === ctx.originProjectKey) {
      inMemoryCliCache.payload = applyIssueStateToCliPayload(inMemoryCliCache.payload, ctx.issueId, state, removed);
    }
    if (
      contextEpoch !== ctx.enqueuedEpoch ||
      currentActiveProjectKey() !== ctx.originProjectKey ||
      !latestSnapshot ||
      !isSameMutationContext(latestMutationContext, ctx.enqueuedMutCtx) ||
      !findIssueByIdExact(latestSnapshot, ctx.issueId)
    ) {
      if (currentActiveProjectKey() === ctx.originProjectKey) trigger({ mode: 'cached', epoch: contextEpoch });
      return null;
    }
    const prevSnapshotSeq = currentSnapshotSeq;
    latestSnapshot = applyIssueStateToSnapshot(latestSnapshot, ctx.issueId, state, removed);
    currentSnapshotSeq += 1;
    void pushStatusBar(latestSnapshot.statusBar);
    postPanel({
      kind: 'issueStatePatch',
      contextEpoch,
      prevSnapshotSeq,
      snapshotSeq: currentSnapshotSeq,
      issueId: ctx.issueId,
      state,
      removedFromOpen: removed,
    });
    return { prevSnapshotSeq, snapshotSeq: currentSnapshotSeq };
  }

  async function calibrateUnconfirmed(ctx, secretApiKey) {
    const calGen = mutationGeneration;
    const { err, stdout } = await runProbeImpl(
      probeBin,
      ['issue-detail'],
      {
        issueId: ctx.issueId,
        workspaceId: ctx.enqueuedMutCtx.workspaceId || null,
        secretApiKey,
        useLinearIdxKey: settings.useLinearIdxKey,
        orcaBin: orcaBin || null,
      },
      undefined,
      15_000,
    );
    if (disposed || err || mutationGeneration !== calGen) return;
    let detail = null;
    try { detail = JSON.parse(stdout); } catch { return; }
    const st = detail?.ok === true && detail.issue?.id === ctx.issueId ? detail.issue.state : null;
    if (!st?.id) return;
    const cur = findIssueByIdExact(latestSnapshot, ctx.issueId);
    const removed = isClosedStateType(st.stateType);
    if (cur && !removed && cur.state?.id === st.id) return;
    applyConfirmedIssueState(ctx, st, removed);
  }

  async function handleUpdateIssueState(input) {
    const enqueuedAtMs = nowFn();
    if (input?.panelEpoch !== contextEpoch) return { ok: false, reason: 'stale_context' };
    const snap = latestSnapshot;
    if (!snap || snap.stale || !snap.canMutateStates || !latestMutationContext) {
      return { ok: false, reason: 'mutations_unavailable', message: 'Cannot update state while offline or unmapped.' };
    }
    const issue = findIssueByIdExact(snap, input?.issueId);
    if (!issue) return { ok: false, reason: 'issue_not_found', message: 'Issue not found in current view.' };
    const teamStates = Array.isArray(snap.teamStates?.[issue.teamKey]) ? snap.teamStates[issue.teamKey] : [];
    const targetState = teamStates.find((s) => s.id === input?.stateId);
    if (!targetState) return { ok: false, reason: 'invalid_state', message: 'Invalid workflow state for this issue.' };
    if (issue.state?.id === targetState.id) return { ok: true, noop: true, state: issue.state };
    if (inFlightStateUpdates.has(issue.id)) return { ok: false, reason: 'busy', message: 'State update already in progress for this issue.' };

    const enqueuedEpoch = contextEpoch;
    const enqueuedMutCtx = structuredClone(latestMutationContext);
    const originProjectKey = snap.activeOrcaProject?.orcaProjectKey || lastOrcaProjectKey;
    const patchCtx = { enqueuedEpoch, originProjectKey, enqueuedMutCtx, issueId: issue.id };
    const minRequiredMs = enqueuedMutCtx.dataSource === 'orca_cli' ? 94_000 : 27_000;
    inFlightStateUpdates.add(issue.id);

    const runTask = async () => {
      try {
        const checkPreconditions = () => {
          if (disposed || !isSameMutationContext(latestMutationContext, enqueuedMutCtx)) {
            return { ok: false, reason: 'stale_context', message: 'Project or credentials changed before update started.' };
          }
          const curIssue = findIssueByIdExact(latestSnapshot, issue.id);
          const curStates = latestSnapshot?.teamStates?.[issue.teamKey];
          if (!curIssue || !Array.isArray(curStates) || !curStates.some((s) => s.id === targetState.id)) {
            return { ok: false, reason: 'stale_context', message: 'Project or credentials changed before update started.' };
          }
          const remainingMs = enqueuedAtMs + RPC_BUDGET_MS - nowFn();
          if (remainingMs < minRequiredMs) return { ok: false, reason: 'busy', message: 'Update queue busy; please retry.' };
          return { ok: true, remainingMs };
        };

        const check1 = checkPreconditions();
        if (!check1.ok) return check1;
        const secretApiKey = await readSecretApiKey();
        const check2 = checkPreconditions();
        if (!check2.ok) return check2;

        mutationGeneration += 1;
        if (activeAbort !== null) { activeAbort.abort(); activeAbort = null; }

        const probeTimeoutMs = Math.min(100_000, Math.max(2_000, check2.remainingMs - 2_000));
        const { err, stdout } = await runProbeImpl(
          probeBin,
          ['update-state'],
          {
            issueId: issue.id,
            stateId: targetState.id,
            stateName: targetState.name,
            expectedContext: enqueuedMutCtx,
            secretApiKey,
            useLinearIdxKey: settings.useLinearIdxKey,
            orcaBin: orcaBin || null,
          },
          undefined,
          probeTimeoutMs,
        );

        let parsed = null;
        if (!err) { try { parsed = JSON.parse(stdout); } catch { parsed = null; } }

        if (parsed?.ok === true) {
          mutationGeneration += 1;
          const removed = Boolean(parsed.removedFromOpen);
          if (!parsed.cacheSynced && originProjectKey) dirtyDiskCacheProjects.set(originProjectKey, mutationGeneration);
          const seq = parsed.state ? applyConfirmedIssueState(patchCtx, parsed.state, removed) : null;
          return { ok: true, state: parsed.state, removedFromOpen: removed, cacheSynced: Boolean(parsed.cacheSynced), ...(seq || {}) };
        }

        const unconfirmed = Boolean(err || !parsed || parsed.unconfirmed);
        if (parsed?.diagnosticCode === 'identity_mismatch') {
          mutationGeneration += 1;
          inMemoryCliCache = null;
          trigger({ mode: 'force', epoch: contextEpoch });
        } else if (unconfirmed) {
          mutationGeneration += 1;
          if (enqueuedMutCtx.dataSource !== 'orca_cli' && originProjectKey) dirtyDiskCacheProjects.set(originProjectKey, mutationGeneration);
          void calibrateUnconfirmed(patchCtx, secretApiKey);
        }
        return {
          ok: false,
          unconfirmed,
          diagnosticCode: parsed?.diagnosticCode || 'write_unconfirmed',
          message: parsed?.message || 'State update could not be confirmed; refreshing current issue state.',
        };
      } finally {
        inFlightStateUpdates.delete(issue.id);
      }
    };

    const resultPromise = mutationChain.then(runTask, runTask);
    mutationChain = resultPromise.catch(() => {});
    return resultPromise;
  }

  async function handleGetTeamStates(input) {
    if (
      input?.panelEpoch !== contextEpoch ||
      input?.snapshotSeq !== currentSnapshotSeq ||
      !latestSnapshot ||
      latestSnapshot.stale ||
      !latestMutationContext
    ) return { ok: false, stale: true };

    const issue = findIssueByIdExact(latestSnapshot, input?.issueId);
    if (!issue || !issue.teamKey) return { ok: false, reason: 'issue_not_found' };

    const expectedTeamKey = issue.teamKey;
    const expectedTeamId = issue.teamId || null;
    const reqEpoch = contextEpoch;
    const reqSnapSeq = currentSnapshotSeq;
    const reqMutCtx = structuredClone(latestMutationContext);
    const isStale = () => (
      disposed || contextEpoch !== reqEpoch || currentSnapshotSeq !== reqSnapSeq ||
      !isSameMutationContext(latestMutationContext, reqMutCtx)
    );

    const secretApiKey = await readSecretApiKey();
    if (isStale()) return { ok: false, stale: true };

    const { err, stdout } = await runProbeImpl(
      probeBin,
      ['team-states'],
      {
        teamId: expectedTeamId,
        teamKey: expectedTeamKey,
        expectedContext: reqMutCtx,
        secretApiKey,
        useLinearIdxKey: settings.useLinearIdxKey,
        orcaBin: orcaBin || null,
      },
      undefined,
      15_000,
    );
    if (isStale()) return { ok: false, stale: true };

    let parsed = null;
    if (!err) { try { parsed = JSON.parse(stdout); } catch { parsed = null; } }

    if (parsed?.ok === true && Array.isArray(parsed.states) && String(parsed.teamKey || '').toUpperCase() === expectedTeamKey.toUpperCase()) {
      latestSnapshot = {
        ...latestSnapshot,
        teamStates: { ...(latestSnapshot.teamStates || {}), [expectedTeamKey]: parsed.states },
        teamStatesStatus: { ...(latestSnapshot.teamStatesStatus || {}), [expectedTeamKey]: 'loaded' },
      };
      if (inMemoryCliCache?.payload && inMemoryCliCache.orcaProjectKey === latestSnapshot.activeOrcaProject?.orcaProjectKey) {
        inMemoryCliCache.payload.teamStates = { ...(inMemoryCliCache.payload.teamStates || {}), [expectedTeamKey]: parsed.states };
        inMemoryCliCache.payload.teamStatesStatus = { ...(inMemoryCliCache.payload.teamStatesStatus || {}), [expectedTeamKey]: 'loaded' };
      }
      const prevSnapshotSeq = currentSnapshotSeq;
      currentSnapshotSeq += 1;
      postPanel({
        kind: 'teamStatesPatch',
        contextEpoch,
        prevSnapshotSeq,
        snapshotSeq: currentSnapshotSeq,
        teamKey: expectedTeamKey,
        states: parsed.states,
      });
      return { ok: true, teamKey: expectedTeamKey, states: parsed.states, prevSnapshotSeq, snapshotSeq: currentSnapshotSeq };
    }

    if (parsed?.diagnosticCode === 'identity_mismatch') {
      trigger({ mode: 'force', epoch: contextEpoch });
    } else if (latestSnapshot) {
      latestSnapshot = {
        ...latestSnapshot,
        teamStatesStatus: { ...(latestSnapshot.teamStatesStatus || {}), [expectedTeamKey]: 'failed' },
      };
    }
    return { ok: false, message: parsed?.message || 'Failed to load workflow states.' };
  }

  async function handleStartSession(input) {
    if (input?.panelEpoch !== contextEpoch) return { ok: false, reason: 'stale_context' };
    const snap = latestSnapshot;
    const issue = findIssueInSnapshot(snap, input?.issueId);
    if (!snap || !issue) return { ok: false, reason: 'issue_not_found' };
    if (inFlightSessions.has(issue.id)) return { ok: false, reason: 'busy' };

    const agent = ALLOWED_AGENTS.includes(input?.agent) ? input.agent : settings.defaultAgent;
    const target = typeof input?.workspaceTarget === 'string' ? input.workspaceTarget.trim() : '';
    if (!target) return { ok: false, reason: 'invalid_target' };

    inFlightSessions.add(issue.id);
    try {
      return await executeStartSession(orca, {
        snap,
        issue,
        target,
        agent,
        setup: input?.setup,
        onWorktreeChanged: () => trigger({ mode: 'cached', epoch: contextEpoch }),
      });
    } finally {
      inFlightSessions.delete(issue.id);
    }
  }

  function registerHandlers() {
    const reg = (d) => { if (d) disposables.push(d); };
    reg(orca.commands.register('linearIssues.refresh', () => trigger({ mode: 'force', epoch: contextEpoch })));
    reg(orca.commands.register('linearIssues.statusBarPress', async () => {
      trigger({ mode: 'force', epoch: contextEpoch });
      if (settings.toggleRightSidebarOnStatusClick && orca.host.has('commands.run')) {
        await orca.host.call('commands.run', { action: 'sidebar.right.toggle' }).catch(() => {});
      }
    }));

    const onWorkspaceChanged = async (payload) => {
      if (disposed) return;
      const nextWsId = payload?.workspaceId || null;
      const curProjId = latestSnapshot?.activeOrcaProject?.projectId || null;
      let sameProject = false;
      if (nextWsId && curProjId) {
        try {
          const wsRes = await orca.host.call('workspace.list', { includeStatus: false });
          sameProject = Boolean((wsRes?.workspaces || []).find((w) => w.id === nextWsId && w.projectId === curProjId));
        } catch { sameProject = false; }
      }
      const nextEpoch = bumpEpoch({ clearCliCache: !sameProject });
      trigger({ mode: sameProject ? 'cached' : 'normal', epoch: nextEpoch });
    };

    reg(orca.events.on('workspace.changed', (p) => { void onWorkspaceChanged(p); }));
    reg(orca.events.on('workspace.created', () => trigger({ mode: 'cached', epoch: contextEpoch })));
    reg(orca.events.on('workspace.removed', () => trigger({ mode: 'cached', epoch: contextEpoch })));

    reg(orca.settings.onDidChange(async (change) => {
      if (disposed) return;
      try { settings = normalizeSettings(await orca.settings.get()); } catch { return; }
      resetTimer();
      await pushStatusBar(settings.showStatusBar ? latestSnapshot?.statusBar : null);
      if (change?.key === 'useLinearIdxKey' || change?.key === 'projectMappingsJson') {
        trigger({ mode: 'force', epoch: bumpEpoch({ clearCliCache: true }) });
      } else {
        postStateForEpoch(contextEpoch);
      }
    }));

    reg(orca.panels.handle('linearIssues.getState', async () => buildViewState(contextEpoch)));
    reg(orca.panels.handle('linearIssues.refresh', async (input) => {
      trigger({ mode: input?.forceRefresh === false ? 'normal' : 'force', epoch: contextEpoch });
      return { ok: true, contextEpoch };
    }));
    reg(orca.panels.handle('linearIssues.updateIssueState', handleUpdateIssueState));
    reg(orca.panels.handle('linearIssues.getTeamStates', handleGetTeamStates));
    reg(orca.panels.handle('linearIssues.startSession', handleStartSession));

    reg(orca.panels.handle('linearIssues.getIssueDetail', async (input) => {
      const reqEpoch = input?.panelEpoch ?? contextEpoch;
      if (reqEpoch !== contextEpoch) return { ok: false, stale: true };
      const issueId = typeof input?.issueId === 'string' ? input.issueId.trim() : '';
      if (!issueId) return { ok: false, reason: 'invalid_params' };
      const secretApiKey = await readSecretApiKey();
      if (disposed || reqEpoch !== contextEpoch) return { ok: false, stale: true };
      const { err, stdout } = await runProbeImpl(probeBin, ['issue-detail'], {
        issueId,
        workspaceId: latestSnapshot?.matchedLinearProject?.workspaceId || null,
        secretApiKey,
        useLinearIdxKey: settings.useLinearIdxKey,
        orcaBin: orcaBin || null,
      }, undefined);
      if (disposed || reqEpoch !== contextEpoch) return { ok: false, stale: true };
      if (err) return { ok: false, reason: 'probe_failed' };
      try { return JSON.parse(stdout); } catch { return { ok: false, reason: 'invalid_json' }; }
    }));

    reg(orca.panels.handle('linearIssues.saveApiKey', async (input) => {
      if ((await checkSecretsProtection()) !== 'os-keyring') {
        return { ok: false, reason: 'keyring_unavailable', message: 'OS keyring unavailable.' };
      }
      const normalized = normalizePersonalApiKey(input?.apiKey);
      if (!normalized) return { ok: false, reason: 'invalid_api_key_format' };
      await orca.secrets.set(KEYRING_SLOT_NAME, normalized);
      const ep = bumpEpoch({ clearCliCache: true });
      trigger({ mode: 'force', epoch: ep });
      return { ok: true, contextEpoch: ep };
    }));
    reg(orca.panels.handle('linearIssues.clearApiKey', async () => {
      try { await orca.secrets.delete(KEYRING_SLOT_NAME); } catch { /* ignore */ }
      const ep = bumpEpoch({ clearCliCache: true });
      trigger({ mode: 'force', epoch: ep });
      return { ok: true, contextEpoch: ep };
    }));
    reg(orca.panels.handle('linearIssues.testApiKey', async (input) => {
      const normalized = normalizePersonalApiKey(input?.apiKey);
      if (!normalized) return { ok: false, validFormat: false, diagnosticCode: 'invalid_api_key' };
      const { err, stdout } = await runProbeImpl(probeBin, ['test-key'], { apiKey: normalized }, undefined);
      if (err) return { ok: false, validFormat: true, diagnosticCode: 'subprocess_failed' };
      try { return JSON.parse(stdout); } catch { return { ok: false, validFormat: true, diagnosticCode: 'malformed_response' }; }
    }));
  }

  async function start() {
    disposed = false;
    try { settings = normalizeSettings(await orca.settings.get()); } catch { settings = normalizeSettings(null); }
    if (disposed) return;
    await checkSecretsProtection();
    if (disposed) return;
    registerHandlers();
    resetTimer();
    trigger({ mode: 'normal', epoch: contextEpoch });
  }

  function deactivate() {
    disposed = true;
    queued = null;
    activeFlightEpoch = null;
    inMemoryCliCache = null;
    latestSnapshot = null;
    latestMutationContext = null;
    lastFailureCode = null;
    if (timer !== null) { clearIntervalImpl(timer); timer = null; }
    if (activeAbort !== null) { activeAbort.abort(); activeAbort = null; }
    while (disposables.length > 0) {
      try { disposables.pop()?.dispose(); } catch { /* ignore */ }
    }
  }

  return { start, trigger, deactivate };
}

let activeController = null;

export default async function activate(orca) {
  if (activeController !== null) deactivate();
  activeController = createLinearIssuesController(orca);
  await activeController.start();
}

export function deactivate() {
  if (activeController !== null) {
    activeController.deactivate();
    activeController = null;
  }
}
