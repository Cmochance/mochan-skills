/**
 * Orca Desktop trusted-worker entry for the `linear-issues` plugin.
 * Zero external dependencies (pure Node ESM).
 */

import { createMutationHandlers } from './worker-mutations.mjs';
import {
  POST_SAFE_MAX_BYTES, HANDLE_SAFE_MAX_BYTES, prepareWireViewState, utf8JsonBytes,
  AGENT_CATALOG,
  ALLOWED_AGENTS,
  PLUGIN_ROOT,
  PROBE_MAX_STDIN,
  defaultRunProbe,
  executeStartSession,
  findIssueInSnapshot, findIssueByIdExact,
  formatDataSourceLabel,
  gatherHostContext,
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
const MODE_PRIORITY = { cached: 1, swr: 2, normal: 2, force: 3 };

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
  let latestCreateContext = null;
  const projectMilestones = new Map();
  const inFlightSessions = new Set();

  let timer = null;
  let activeFlightEpoch = null;
  let queued = null;
  let activeAbort = null;
  let disposed = false;
  const disposables = [];

  const currentActiveProjectKey = () => latestSnapshot?.activeOrcaProject?.orcaProjectKey ?? lastOrcaProjectKey;

  const mutations=createMutationHandlers({
    projectMilestones,
    get disposed(){return disposed;},
    get contextEpoch(){return contextEpoch;},
    get currentSnapshotSeq(){return currentSnapshotSeq;},set currentSnapshotSeq(v){currentSnapshotSeq=v;},
    get latestSnapshot(){return latestSnapshot;},set latestSnapshot(v){latestSnapshot=v;},
    get latestMutationContext(){return latestMutationContext;},set latestMutationContext(v){latestMutationContext=v;},
    get inMemoryCliCache(){return inMemoryCliCache;},set inMemoryCliCache(v){inMemoryCliCache=v;},
    get mutationGeneration(){return mutationGeneration;},set mutationGeneration(v){mutationGeneration=v;},
    get mutationChain(){return mutationChain;},set mutationChain(v){mutationChain=v;},
    get lastOrcaProjectKey(){return lastOrcaProjectKey;},
    get activeAbort(){return activeAbort;},set activeAbort(v){activeAbort=v;},
    get settings(){return settings;},
    get latestCreateContext(){return latestCreateContext;},set latestCreateContext(v){latestCreateContext=v;},
  },{deps,runProbeImpl,probeBin,orcaBin,nowFn,trigger,readSecretApiKey,postPanel,pushStatusBar,currentActiveProjectKey,dirtyDiskCacheProjects,postStateForEpoch});
  function resetPrivate() {
    latestCreateContext=null;
    mutations.purge();
    projectMilestones.clear();
  }
  function postPanel(payload) {
    if (disposed || !orca?.panels?.post) return;
    if(payload?.kind==='snapshot' && utf8JsonBytes(payload)<=POST_SAFE_MAX_BYTES)payload=prepareWireViewState(payload);
    if(utf8JsonBytes(payload)>POST_SAFE_MAX_BYTES)payload={kind:'snapshotReady',contextEpoch,snapshotSeq:currentSnapshotSeq};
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
    resetPrivate();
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

  function adoptSnapshot(parsed, hostCtx, local, readonly=false) {
    if (parsed.dataSource==='orca_cli' && parsed.cliMemoryPayload) {
      const payload=parsed.cliMemoryPayload;
      const fetched=payload.fetchedAtMs || nowFn();
      inMemoryCliCache = {orcaProjectKey:payload.orcaProjectKey, payload,
        issuesExpiresAtMs:fetched+settings.refreshIntervalSec*1000,
        metadataExpiresAtMs:(payload.metadataFetchedAtMs??fetched)+600_000};
    } else if(!local || parsed.dataSource!=='orca_cli') inMemoryCliCache=null;
    const stale=Boolean(readonly||parsed.stale);
    const {mutationContext,createContext,cliMemoryPayload,authStateToken,...publicSnap}=parsed;
    const nextCtx=stale?null:createContext??null;
    if(stale||!isSameMutationContext(latestCreateContext,nextCtx)) resetPrivate();
    projectMilestones.clear();
    latestCreateContext=nextCtx;
    latestMutationContext=stale?null:mutationContext??null;
    latestSnapshot={...publicSnap,stale,mutationContext:null,cliMemoryPayload:null,
      ...(stale?{canMutateStates:false,canCreateIssues:false,supportsFileUpload:false}:{})};
    if(parsed.cacheDirty)dirtyDiskCacheProjects.set(hostCtx.orcaProjectKey,mutationGeneration);
    currentSnapshotSeq++;
    lastFailureCode=null;
    loading=false;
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
        const cache=hostCtx.orcaProjectKey && inMemoryCliCache?.orcaProjectKey===hostCtx.orcaProjectKey ? inMemoryCliCache:null;
        const expiry=cache && (nowFn()>cache.issuesExpiresAtMs || nowFn()>cache.metadataExpiresAtMs);
        let effectiveMode = diskDirty?'force':mode;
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
          inMemoryRawIssues: null,
        };
        const callQuery=async (local)=>{
          const args=['query'];
          if(effectiveMode==='force')args.push('--force-refresh');
          else if(local)args.push('--cached-only');
          const request={...queryInput};
          if(cache && effectiveMode!=='force'){
            if(local||!expiry)request.inMemoryRawIssues=cache.payload;
            else if(nowFn()<=cache.metadataExpiresAtMs){
              const {issues,...metadata}=cache.payload;
              request.inMemoryCachedMetadata=metadata;
            }
          }
          if(utf8JsonBytes(request)>PROBE_MAX_STDIN){
            inMemoryCliCache=null;request.inMemoryRawIssues=null;delete request.inMemoryCachedMetadata;
            if(utf8JsonBytes(request)>PROBE_MAX_STDIN)return {err:Object.assign(new Error(),{code:'INPUT_TOO_LARGE'}),stdout:''};
          }
          const ac=new AbortController();activeAbort=ac;
          try {return await runProbeImpl(probeBin,args,request,ac.signal);}
          catch(err){return {err,stdout:''};}
          finally{if(activeAbort===ac)activeAbort=null;}
        };
        let probeResult=null,firstFrame=false;
        const valid=()=>!disposed&&runEpoch===contextEpoch&&mutationGeneration===startGen;
        if(effectiveMode==='swr'||effectiveMode==='cached'){
          const local=await callQuery(true);
          let snap=null;
          if(!local.err)try{snap=JSON.parse(local.stdout);}catch{/* retry online */}
          if(!valid()||local.err?.code==='INPUT_TOO_LARGE'||local.err?.name==='AbortError'||local.err?.code==='ENOENT')probeResult=local;
          else if(snap?.schemaVersion===1 && snap.mappingStatus==='mapped'){
            const fresh=snap.stale===false && snap.metadataComplete===true && snap.metadataFetchedAtMs>0 &&
              nowFn()-snap.metadataFetchedAtMs<=600_000 && !expiry;
            if(fresh)probeResult=local;
            else{
              adoptSnapshot(snap,hostCtx,true,true);
              postStateForEpoch(runEpoch);firstFrame=true;
            }
          }
          if(!probeResult)effectiveMode='normal';
        }
        probeResult??=await callQuery(false);
        const { err, stdout } = probeResult;
        if (disposed || runEpoch !== contextEpoch) {
          resolveWaiters(waiters, { ok: false, epoch: runEpoch, snapshot: null, errorCode: 'epoch_changed' });
          break;
        }

        loading = false;
        let outcome = { ok: false, epoch: runEpoch, snapshot: null, errorCode: null };

        if (valid() && firstFrame && err && latestSnapshot) {
          adoptSnapshot(latestSnapshot,hostCtx,true,true);postStateForEpoch(runEpoch);
        }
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
            if(firstFrame && parsed.mappingStatus==='source_unavailable' && latestSnapshot) {
              adoptSnapshot(latestSnapshot,hostCtx,true,true);
            } else adoptSnapshot(parsed,hostCtx,effectiveMode==='cached'||effectiveMode==='swr');
            const cleanSnap=latestSnapshot;
            const dirtyGen = dirtyDiskCacheProjects.get(hostCtx.orcaProjectKey);
            if (!parsed.cacheDirty && cleanSnap.dataSource!=='orca_cli' && dirtyGen !== undefined && startGen >= dirtyGen && cleanSnap.mappingStatus === 'mapped' && cleanSnap.stale === false) {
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
      trigger({ mode: sameProject ? 'cached' : 'swr', epoch: nextEpoch });
    };

    reg(orca.events.on('workspace.changed', (p) => { void onWorkspaceChanged(p); }));
    reg(orca.events.on('workspace.created', () => trigger({ mode: 'cached', epoch: contextEpoch })));
    reg(orca.events.on('workspace.removed', () => trigger({ mode: 'cached', epoch: contextEpoch })));

    reg(orca.settings.onDidChange(async (change) => {
      if (disposed) return;
      try { settings = normalizeSettings(await orca.settings.get()); } catch { return; }
      mutations.purge();projectMilestones.clear();
      resetTimer();
      await pushStatusBar(settings.showStatusBar ? latestSnapshot?.statusBar : null);
      if (change?.key === 'useLinearIdxKey' || change?.key === 'projectMappingsJson') {
        trigger({ mode: 'force', epoch: bumpEpoch({ clearCliCache: true }) });
      } else {
        postStateForEpoch(contextEpoch);
      }
    }));

    const handle=(name,fn)=>orca.panels.handle(name,async(input,ctx)=>{
      try {
        if(input && utf8JsonBytes(input)>60*1024)return {ok:false,reason:'invalid_input'};
        const reply=await fn(input,ctx);
        return utf8JsonBytes(reply)<=HANDLE_SAFE_MAX_BYTES?reply:{ok:false,reason:'response_too_large'};
      } catch {return {ok:false,reason:'request_failed'};}
    });
    for(const [name,fn] of Object.entries(mutations.handlers))reg(handle('linearIssues.'+name,fn));
    reg(handle('linearIssues.getState', async () => prepareWireViewState(buildViewState(contextEpoch))));
    reg(handle('linearIssues.refresh', async (input) => {
      trigger({ mode: input?.forceRefresh === false ? 'normal' : 'force', epoch: contextEpoch });
      return { ok: true, contextEpoch };
    }));
    reg(handle('linearIssues.startSession', handleStartSession));

    reg(handle('linearIssues.getIssueDetail', async (input) => {
      const reqEpoch = input?.panelEpoch ?? contextEpoch;
      if (reqEpoch !== contextEpoch) return { ok: false, stale: true };
      const issueId = typeof input?.issueId === 'string' ? input.issueId.trim() : '';
      if (!issueId || !findIssueByIdExact(latestSnapshot,issueId)) return { ok: false, reason: 'invalid_params' };
      const expectedContext=latestMutationContext, seq=currentSnapshotSeq;
      const stale=()=>disposed || reqEpoch!==contextEpoch || seq!==currentSnapshotSeq;
      const secretApiKey = await readSecretApiKey();
      if (stale()) return { ok: false, stale: true };
      const { err, stdout } = await runProbeImpl(probeBin, ['issue-detail'], {
        issueId, expectedContext,
        workspaceId: latestSnapshot?.matchedLinearProject?.workspaceId || null,
        secretApiKey,
        useLinearIdxKey: settings.useLinearIdxKey,
        orcaBin: orcaBin || null,
      }, undefined);
      if (stale()) return { ok: false, stale: true };
      if (err) return { ok: false, reason: 'probe_failed' };
      try { return JSON.parse(stdout); } catch { return { ok: false, reason: 'invalid_json' }; }
    }));

    reg(handle('linearIssues.saveApiKey', async (input) => {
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
    reg(handle('linearIssues.clearApiKey', async () => {
      try { await orca.secrets.delete(KEYRING_SLOT_NAME); } catch { /* ignore */ }
      const ep = bumpEpoch({ clearCliCache: true });
      trigger({ mode: 'force', epoch: ep });
      return { ok: true, contextEpoch: ep };
    }));
    reg(handle('linearIssues.testApiKey', async (input) => {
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
    trigger({ mode: 'swr', epoch: contextEpoch });
  }

  function deactivate() {
    disposed = true;resetPrivate();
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
