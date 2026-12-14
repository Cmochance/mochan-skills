import {approvedOrigin, paths, signalFiles, watchSignals, runProbe, copyToClipboard} from './probe-runner.mjs';
const slots = { decision: 'geminiDecisionApiKey', advisor: 'advisorApiKey' };
const allowed = ['auto','opencode','custom_api','offline_only'];
const failure = {ok:false,error:'action_unavailable'};

function parseVer(v) {
  if (typeof v!=='string' || v.length>32 || !/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(v)) return null;
  const parts=v.split('.').map(Number);
  return parts.every(n=>n<=4294967295) ? parts : null;
}
function cmpVer(a,b) {
  const x=parseVer(a),y=parseVer(b);
  return x&&y ? x[0]-y[0] || x[1]-y[1] || x[2]-y[2] : NaN;
}
function lowerBound(current) {
  const a=current.localVersion,b=current.activePush?.localVersion;
  return parseVer(a) && (!parseVer(b) || cmpVer(a,b)>0) ? a : b;
}
function allowedVersions(current) {
  const p=current.activePush, lower=lowerBound(current);
  if (!p || !parseVer(lower) || !parseVer(p.remoteVersion)) return [];
  const values=[p.remoteVersion,...(p.versions||[]),...(p.suggestedTags||[]).flatMap(t=>[t.version,...(t.versions||[])])];
  return [...new Set(values)].filter(v=>cmpVer(v,lower)>0 && cmpVer(v,p.remoteVersion)<=0).sort((a,b)=>cmpVer(b,a));
}

export function createController(orca, {run = runProbe, watch = watchSignals, copy = copyToClipboard} = {}) {
  let stopped = false, checking = false, pendingRecheck = false, retry = false;
  let startupDone = false, syncedRevision = 0, policySync = null, reanalyzeCancelled = false;
  let current = {}, settings = {}, unwatch, revision = 0, status = {keyring:false};
  const jobs = new Set(), handlers = [];
  const register = d => handlers.push(d);
  async function protectedStore() {
    try { return (await orca.host.call('secrets.protection', {}))?.status === 'os-keyring'; }
    catch { return false; }
  }
  function backend() { return allowed.includes(settings.analysisBackend) ? settings.analysisBackend : 'auto'; }
  function origin() { return approvedOrigin(settings.customApiBaseUrl); }
  function view() {
    return {...current, ...status, reanalyzeCancelled, loading: checking, origin: origin(), backend: backend()};
  }
  function post() {
    if (!stopped) try { orca.panels.post('advisor.state', view()); } catch { /* no visible frame */ }
  }
  async function publish(next) {
    if (stopped) return;
    if (next.badge) {
      if ((next.pushGeneration ?? 0) < (current.pushGeneration ?? 0) ||
          (next.prefGeneration ?? 0) < (current.prefGeneration ?? 0)) return;
      current = next;
      const {visible, text} = next.badge;
      try {
        await orca.host.call('statusBar.update', visible
          ? {id:'recommendation',icon:'rocket',visible:true,text:text.slice(0,64),tooltip:'打开右侧栏 · 更新建议'}
          : {id:'recommendation',visible:false});
      } catch { /* desktop-only */ }
    } else current = {...current, error:next.error || 'probe_failed'};
    post();
  }
  async function credentials() {
    const keyring = await protectedStore();
    let decisionKey, advisorKey;
    if (keyring && !stopped) {
      try {
        decisionKey = await orca.secrets.get(slots.decision);
        if (['auto','custom_api'].includes(backend()) && origin() && await orca.storage.get('approvedApiOrigin') === origin())
          advisorKey = await orca.secrets.get(slots.advisor);
      } catch { /* fail closed */ }
    }
    status = {keyring,hasDecisionApiKey:!!decisionKey,hasAdvisorApiKey:!!advisorKey};
    if (backend()==='offline_only') return {};
    return {decisionKey,advisorKey,approvedApiOrigin:advisorKey ? origin() : ''};
  }
  async function invoke(command, extra = {}, test = false) {
    const version = revision;
    const controller = new AbortController();
    jobs.add(controller);
    try {
      const creds = test ? {} : await credentials();
      if (stopped || version !== revision) return failure;
      const params = {...paths(settings), analysisBackend:backend(),
        customApiBaseUrl:origin() ? new URL(settings.customApiBaseUrl).href.replace(/\/$/, '') : '',
        customModel: typeof settings.customModel === 'string' ? settings.customModel : '',
        ...creds,...extra};
      const next = await run(command,params,controller.signal);
      if (stopped || version !== revision) return failure;
      if (!test) await publish(next);
      return next;
    } catch { if (!test && !stopped && version===revision) await publish(failure); return failure; }
    finally { jobs.delete(controller); }
  }
  async function syncPolicy(rev) {
    const r = await invoke('get-state', {syncPolicy: true});
    if (!stopped && rev === revision && r !== failure && r.ok !== false) syncedRevision = rev;
  }
  // Do not consume the signal until the latest policy is on disk.
  async function barrier() {
    while (!stopped && startupDone && syncedRevision !== revision) {
      const rev = revision;
      await (policySync ??= syncPolicy(rev));
      if (stopped) return false;
      if (rev !== revision) continue; // a newer change replaced policySync
      if (syncedRevision !== rev) {
        policySync = null;
        return false; // leave the signal unconsumed until another real event
      }
    }
    return !stopped;
  }
  async function check(cmd = 'check-push') {
    if (stopped) return;
    retry ||= cmd === 'reanalyze';
    if (checking) { pendingRecheck = true; return; }
    checking = true; post();
    try {
      do {
        if (!await barrier() || stopped) break;
        if (startupDone && syncedRevision !== revision) { pendingRecheck = true; continue; }
        pendingRecheck = false;
        // Until a baseline exists, startup-sync owns both policy and fresh-state seeding.
        const command = !startupDone ? 'startup-sync' : retry ? 'reanalyze' : cmd;
        if (command === 'reanalyze') { retry = false; reanalyzeCancelled = false; }
        const rev = revision;
        const result = await invoke(command, {manualRetry: command === 'reanalyze'});
        if (command === 'startup-sync' && rev === revision && result !== failure && result.badge) {
          startupDone = true;
          syncedRevision = rev;
        }
        // A cancelled manual force is never replayed by an automatic recheck.
        if (command === 'reanalyze' && result === failure && rev !== revision && !stopped) {
          reanalyzeCancelled = true;
          post();
        }
        if (retry && startupDone) pendingRecheck = true;
        cmd = 'check-push';
      } while (!stopped && pendingRecheck);
    } finally { checking = false; post(); }
  }
  async function policyChanged() {
    revision++;
    for (const job of jobs) job.abort(); // includes an older revision's get-state
    if (checking) pendingRecheck = true;
    if (!startupDone) { post(); return; }
    const rev = revision;
    const pending = policySync = syncPolicy(rev);
    await pending;
    // Don't cache a failure or discard a newer revision's barrier.
    if (policySync === pending && syncedRevision !== rev) policySync = null;
  }
  async function handleKey(input) {
    try {
      const {action,slot,key}=input || {};
      if (!Object.hasOwn(slots,slot) || stopped) return failure;
      if (!await protectedStore()) return {ok:false,error:'keyring_unavailable'};
      if (stopped) return failure;
      const name=slots[slot];
      if (action==='clear') {
        await orca.secrets.delete(name);
        if (slot==='advisor') await orca.storage.delete('approvedApiOrigin');
      } else {
        if (typeof key!=='string'|| !/^[!-~]{1,512}$/.test(key) || /["\\]/.test(key)) return {ok:false,error:'invalid_key_format'};
        if (slot==='advisor' && (!origin() || input.origin!==origin())) return {ok:false,error:'origin_unapproved'};
        if (action==='test') {
          if (backend()==='offline_only') return {ok:false,error:'offline_only'};
          const decision=slot==='decision';
          const result=await invoke(decision?'test-decision-key':'test-api-key',
            decision?{decisionKey:key}:{advisorKey:key,approvedApiOrigin:origin()},true);
          return result.ok===true ? {ok:true} : {ok:false,error:result.error || 'action_unavailable'};
        }
        if (action!=='save') return failure;
        // Never leave an old key bound to a newly approved endpoint on a failed write.
        if (slot==='advisor') await orca.storage.delete('approvedApiOrigin');
        await orca.secrets.set(name,key);
        if (slot==='advisor' && input.origin===origin()) await orca.storage.set('approvedApiOrigin',input.origin);
      }
      await policyChanged();
      return {ok:true};
    } catch { return failure; }
  }
  async function preference({slug, side}={}) {
    const saved=current.tagPreferences || {};
    const rules=[...(saved.effectiveTags||[]),...(saved.skipTags||[])];
    const suggested=current.activePush?.suggestedTags || [];
    const pool=side==='remove' ? [...rules,...suggested] : [...suggested,...rules];
    const item=pool.find(t=>t.slug===slug);
    if (!item || !['effective','skip','remove'].includes(side)) return failure;
    const result=await invoke('set-tag-pref',{slug:item.slug,label:item.label,side});
    if (result.needsSemantic && !stopped) void invoke('refresh-semantic');
    return {ok:result.ok};
  }
  function arm() {
    unwatch?.();
    unwatch=watch(()=>signalFiles(paths(settings)),()=>void check());
  }
  async function start() {
    try { settings = await orca.settings.get() || {}; } catch { settings={analysisBackend:'offline_only'}; }
    if (stopped) return;
    register(orca.panels.handle('advisor.state',()=>view()));
    register(orca.panels.handle('advisor.key',handleKey));
    register(orca.panels.handle('advisor.pref',preference));
    register(orca.panels.handle('advisor.copy',async input=>{
      const version=input?.version;
      if (stopped || typeof version!=='string' || !allowedVersions(current).includes(version))
        return {ok:false,error:'invalid_version'};
      try { return await copy(version); } catch { return {ok:false,error:'clipboard_unavailable'}; }
    }));
    register(orca.panels.handle('advisor.retry',()=>{void check('reanalyze');return {ok:true};}));
    register(orca.commands.register('advisor.retry',()=>void check('reanalyze')));
    register(orca.commands.register('advisor.show',async()=>{
      try { await orca.host.call('commands.run',{action:'sidebar.right.toggle'}); } catch { /* sidebar remains available manually */ }
    }));
    register(orca.settings.onDidChange(async()=>{
      try { settings=await orca.settings.get(); } catch { settings={analysisBackend:'offline_only'}; }
      if (!stopped) { arm(); await policyChanged(); }
    }));
    arm();
    // Hide the static manifest item while the local baseline is being checked.
    try { await orca.host.call('statusBar.update',{id:'recommendation',visible:false}); } catch { /* no status bar */ }
    void check('startup-sync');
  }
  function deactivate() {
    if (stopped) return;
    stopped=true; revision++; pendingRecheck=false; unwatch?.();
    for (const job of jobs) job.abort();
    for (const d of handlers.splice(0)) d?.dispose?.();
  }
  return {start,deactivate};
}
let active;
export default async function activate(orca) { active?.deactivate(); active=createController(orca); await active.start(); }
export function deactivate() { active?.deactivate(); active=undefined; }
