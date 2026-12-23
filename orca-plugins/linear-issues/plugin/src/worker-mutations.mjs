import {
  applyIssueStateToSnapshot, applyIssueStateToCliPayload, isClosedStateType, isSameMutationContext,
  findIssueByIdExact, applyIssueFieldsToSnapshot, applyIssueFieldsToCliPayload,
  insertCreatedIssueToSnapshot, insertCreatedIssueToCliPayload, pickAndStageLocalFiles, discardFile,
  writeSystemClipboard, HANDLE_SAFE_MAX_BYTES, utf8JsonBytes
} from './probe-runner.mjs';

const RPC_BUDGET_MS=110_000, TTL=15*60*1000;
const CHAT_DIAGNOSTICS = Object.freeze({
  invalid_input: 'Invalid add-to-chat request.',
  invalid_identifier: 'Invalid Linear issue identifier.',
  invalid_profile: 'Orca profile configuration is invalid.',
  session_state_unavailable: 'Could not read the active Orca workspace session.',
  remote_workspace_unsupported: 'Add to Chat is only supported for local Orca workspaces.',
  no_focused_workspace: 'No focused local workspace found in Orca.',
  no_active_chat: 'Focus a local Orca chat or terminal tab before using Add to Chat.',
  terminal_layout_unavailable: 'Could not determine the active terminal pane layout.',
  target_changed: 'Active chat or terminal changed before insertion; try again.',
  terminal_not_found: 'Active local terminal could not be found.',
  terminal_not_writable: 'Active terminal rejected text input.',
  write_unconfirmed: 'Could not confirm text insertion; check the input before retrying.',
  ax_permission_denied: 'macOS Accessibility permission is required for Add to Chat.',
  ambiguous_orca_window: 'Multiple Orca windows are open; focus the target window and try again.',
  ambiguous_chat_composer: 'Multiple chat inputs are visible; click the target chat input and try again.',
  chat_composer_not_found: 'Could not locate the active Orca chat input.',
  ax_read_failed: 'Could not safely read the current chat draft.',
  rich_draft_preserve_guard: 'Focus the end of the chat draft with mentions or attachments, then retry.',
  orca_not_running: 'Orca Desktop window was not found.',
  unsupported_platform: 'Add to Chat for native chat is only supported on macOS.',
  probe_failed: 'Could not insert issue identifier into chat input.',
});
const fail=(reason='stale_context')=>({ok:false,reason});
const panel=ctx=>ctx?.panel?.id ?? 'default';
const validDraft=id=>typeof id==='string'&&/^[\w-]{1,128}$/.test(id);
export function projectPublicCreateResult(rec,extra={}) {
  return {ok:true,alreadyCreated:Boolean(extra.alreadyCreated),issue:rec.publicResponse.issue,
    insertedIntoCurrentView:rec.publicResponse.insertedIntoCurrentView,
    ...(Number.isInteger(extra.snapshotSeq)?{prevSnapshotSeq:extra.prevSnapshotSeq,snapshotSeq:extra.snapshotSeq}:{})};
}
export function createMutationHandlers(s,helpers) {
  const {deps,runProbeImpl,probeBin,orcaBin,nowFn,trigger,readSecretApiKey,postPanel,pushStatusBar,
    currentActiveProjectKey,dirtyDiskCacheProjects,postStateForEpoch}=helpers;
  const inFlightStateUpdates=new Set();
  // Owner-token single-flight lock for addToChat; purge() MUST NEVER clear this lock.
  let addToChatFlightToken = null;
  function applyConfirmedIssueState(ctx, state, removed) {
    if (s.disposed) return null;
    if (s.inMemoryCliCache?.payload && s.inMemoryCliCache.orcaProjectKey === ctx.originProjectKey) {
      s.inMemoryCliCache.payload = applyIssueStateToCliPayload(s.inMemoryCliCache.payload, ctx.issueId, state, removed);
    }
    if (
      s.contextEpoch !== ctx.enqueuedEpoch ||
      currentActiveProjectKey() !== ctx.originProjectKey ||
      !s.latestSnapshot ||
      !isSameMutationContext(s.latestMutationContext, ctx.enqueuedMutCtx) ||
      !findIssueByIdExact(s.latestSnapshot, ctx.issueId)
    ) {
      if (currentActiveProjectKey() === ctx.originProjectKey) trigger({ mode: 'cached', epoch: s.contextEpoch });
      return null;
    }
    const prevSnapshotSeq = s.currentSnapshotSeq;
    s.latestSnapshot = applyIssueStateToSnapshot(s.latestSnapshot, ctx.issueId, state, removed);
    s.currentSnapshotSeq += 1;
    void pushStatusBar(s.latestSnapshot.statusBar);
    postPanel({
      kind: 'issueStatePatch',
      contextEpoch:s.contextEpoch,
      prevSnapshotSeq,
      snapshotSeq: s.currentSnapshotSeq,
      issueId: ctx.issueId,
      state,
      removedFromOpen: removed,
    });
    return { prevSnapshotSeq, snapshotSeq: s.currentSnapshotSeq };
  }

  async function calibrateUnconfirmed(ctx, secretApiKey) {
    const calGen = s.mutationGeneration;
    const { err, stdout } = await runProbeImpl(
      probeBin,
      ['issue-detail'],
      {
        issueId: ctx.issueId,
        expectedContext:ctx.enqueuedMutCtx,
        workspaceId: ctx.enqueuedMutCtx.workspaceId || null,
        secretApiKey,
        useLinearIdxKey: s.settings.useLinearIdxKey,
        orcaBin: orcaBin || null,
      },
      undefined,
      15_000,
    );
    if (s.disposed || err || s.mutationGeneration !== calGen) return;
    let detail = null;
    try { detail = JSON.parse(stdout); } catch { return; }
    const st = detail?.ok === true && detail.issue?.id === ctx.issueId ? detail.issue.state : null;
    if (!st?.id) return;
    const cur = findIssueByIdExact(s.latestSnapshot, ctx.issueId);
    const removed = isClosedStateType(st.stateType);
    if (cur && !removed && cur.state?.id === st.id) return;
    applyConfirmedIssueState(ctx, st, removed);
  }

  async function handleUpdateIssueState(input) {
    const enqueuedAtMs = nowFn();
    if (input?.panelEpoch !== s.contextEpoch) return { ok: false, reason: 'stale_context' };
    const snap = s.latestSnapshot;
    if (!snap || snap.stale || !snap.canMutateStates || !s.latestMutationContext) {
      return { ok: false, reason: 'mutations_unavailable', message: 'Cannot update state while offline or unmapped.' };
    }
    const issue = findIssueByIdExact(snap, input?.issueId);
    if (!issue) return { ok: false, reason: 'issue_not_found', message: 'Issue not found in current view.' };
    const teamStates = Array.isArray(snap.teamStates?.[issue.teamKey]) ? snap.teamStates[issue.teamKey] : [];
    const targetState = teamStates.find((s) => s.id === input?.stateId);
    if (!targetState) return { ok: false, reason: 'invalid_state', message: 'Invalid workflow state for this issue.' };
    if (issue.state?.id === targetState.id) return { ok: true, noop: true, state: issue.state };
    if (inFlightStateUpdates.has(issue.id)) return { ok: false, reason: 'busy', message: 'State update already in progress for this issue.' };

    const enqueuedEpoch = s.contextEpoch;
    const enqueuedMutCtx = structuredClone(s.latestMutationContext);
    const originProjectKey = snap.activeOrcaProject?.orcaProjectKey || s.lastOrcaProjectKey;
    const patchCtx = { enqueuedEpoch, originProjectKey, enqueuedMutCtx, issueId: issue.id };
    const minRequiredMs = enqueuedMutCtx.dataSource === 'orca_cli' ? 94_000 : 27_000;
    inFlightStateUpdates.add(issue.id);

    const runTask = async () => {
      try {
        const checkPreconditions = () => {
          if (s.disposed || !isSameMutationContext(s.latestMutationContext, enqueuedMutCtx)) {
            return { ok: false, reason: 'stale_context', message: 'Project or credentials changed before update started.' };
          }
          const curIssue = findIssueByIdExact(s.latestSnapshot, issue.id);
          const curStates = s.latestSnapshot?.teamStates?.[issue.teamKey];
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

        s.mutationGeneration += 1;
        if (s.activeAbort !== null) { s.activeAbort.abort(); s.activeAbort = null; }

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
            useLinearIdxKey: s.settings.useLinearIdxKey,
            orcaBin: orcaBin || null,
          },
          undefined,
          probeTimeoutMs,
        );

        let parsed = null;
        if (!err) { try { parsed = JSON.parse(stdout); } catch { parsed = null; } }

        if (parsed?.ok === true) {
          s.mutationGeneration += 1;
          const removed = Boolean(parsed.removedFromOpen);
          if (!parsed.cacheSynced && originProjectKey) dirtyDiskCacheProjects.set(originProjectKey, s.mutationGeneration);
          const seq = parsed.state ? applyConfirmedIssueState(patchCtx, parsed.state, removed) : null;
          return { ok: true, state: parsed.state, removedFromOpen: removed, cacheSynced: Boolean(parsed.cacheSynced), ...(seq || {}) };
        }

        const unconfirmed = Boolean(err || !parsed || parsed.unconfirmed);
        if (parsed?.diagnosticCode === 'identity_mismatch') {
          s.mutationGeneration += 1;
          s.inMemoryCliCache = null;
          trigger({ mode: 'force', epoch: s.contextEpoch });
        } else if (unconfirmed) {
          s.mutationGeneration += 1;
          if (enqueuedMutCtx.dataSource !== 'orca_cli' && originProjectKey) dirtyDiskCacheProjects.set(originProjectKey, s.mutationGeneration);
          if (err || !parsed) void calibrateUnconfirmed(patchCtx, secretApiKey);
          else if (parsed.rechecked && parsed.recheckedIssue?.id===issue.id) {
            const row = parsed.recheckedIssue, cur=findIssueByIdExact(s.latestSnapshot,issue.id);
            if (row.state && row.state.id!==cur?.state?.id) applyConfirmedIssueState(patchCtx,row.state,isClosedStateType(row.state.stateType));
            if (enqueuedEpoch===s.contextEpoch && isSameMutationContext(s.latestMutationContext,enqueuedMutCtx)) publishRow(row,false);
          }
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

    const resultPromise = s.mutationChain.then(runTask, runTask);
    s.mutationChain = resultPromise.catch(() => {});
    return resultPromise;
  }

  async function handleGetTeamStates(input) {
    if (
      input?.panelEpoch !== s.contextEpoch ||
      input?.snapshotSeq !== s.currentSnapshotSeq ||
      !s.latestSnapshot ||
      s.latestSnapshot.stale ||
      !s.latestMutationContext
    ) return { ok: false, stale: true };

    const issue = findIssueByIdExact(s.latestSnapshot, input?.issueId);
    if (!issue || !issue.teamKey) return { ok: false, reason: 'issue_not_found' };

    const expectedTeamKey = issue.teamKey;
    const expectedTeamId = issue.teamId || null;
    const reqEpoch = s.contextEpoch;
    const reqSnapSeq = s.currentSnapshotSeq;
    const reqMutCtx = structuredClone(s.latestMutationContext);
    const isStale = () => (
      s.disposed || s.contextEpoch !== reqEpoch || s.currentSnapshotSeq !== reqSnapSeq ||
      !isSameMutationContext(s.latestMutationContext, reqMutCtx)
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
        useLinearIdxKey: s.settings.useLinearIdxKey,
        orcaBin: orcaBin || null,
      },
      undefined,
      15_000,
    );
    if (isStale()) return { ok: false, stale: true };

    let parsed = null;
    if (!err) { try { parsed = JSON.parse(stdout); } catch { parsed = null; } }

    if (parsed?.ok === true && Array.isArray(parsed.states) && String(parsed.teamKey || '').toUpperCase() === expectedTeamKey.toUpperCase()) {
      s.latestSnapshot = {
        ...s.latestSnapshot,
        teamStates: { ...(s.latestSnapshot.teamStates || {}), [expectedTeamKey]: parsed.states },
        teamStatesStatus: { ...(s.latestSnapshot.teamStatesStatus || {}), [expectedTeamKey]: 'loaded' },
      };
      if (s.inMemoryCliCache?.payload && s.inMemoryCliCache.orcaProjectKey === s.latestSnapshot.activeOrcaProject?.orcaProjectKey) {
        s.inMemoryCliCache.payload.teamStates = { ...(s.inMemoryCliCache.payload.teamStates || {}), [expectedTeamKey]: parsed.states };
        s.inMemoryCliCache.payload.teamStatesStatus = { ...(s.inMemoryCliCache.payload.teamStatesStatus || {}), [expectedTeamKey]: 'loaded' };
      }
      const prevSnapshotSeq = s.currentSnapshotSeq;
      s.currentSnapshotSeq += 1;
      postPanel({
        kind: 'teamStatesPatch',
        contextEpoch:s.contextEpoch,
        prevSnapshotSeq,
        snapshotSeq: s.currentSnapshotSeq,
        teamKey: expectedTeamKey,
        states: parsed.states,
      });
      return { ok: true, teamKey: expectedTeamKey, states: parsed.states, prevSnapshotSeq, snapshotSeq: s.currentSnapshotSeq };
    }

    if (parsed?.diagnosticCode === 'identity_mismatch') {
      trigger({ mode: 'force', epoch: s.contextEpoch });
    } else if (s.latestSnapshot) {
      s.latestSnapshot = {
        ...s.latestSnapshot,
        teamStatesStatus: { ...(s.latestSnapshot.teamStatesStatus || {}), [expectedTeamKey]: 'failed' },
      };
    }
    return { ok: false, message: parsed?.message || 'Failed to load workflow states.' };
  }



  const completedDraftCreations=new Map(),staged=new Map(),inProgress=new Set();
  const cancelledDrafts=new Map();
  // Retain only opaque, used IDs across TTL and epoch changes. No credentials or
  // issue payloads survive purge. Fail closed if this worker exhausts its budget.
  const spentDraftIds=new Set();
  const current=(input)=>!s.disposed && input?.panelEpoch===s.contextEpoch;
  const sameView=input=>current(input)&&input.snapshotSeq===s.currentSnapshotSeq;
  const bound=(id,ctx)=>({clientDraftId:id,callerPanelId:panel(ctx),contextEpoch:s.contextEpoch,
    authStateToken:s.latestCreateContext.authStateToken,expectedCreateContext:structuredClone(s.latestCreateContext),expiresAtMs:nowFn()+TTL});
  function valid(rec,input,ctx){
    return current(input)&&!!rec&&rec.contextEpoch===s.contextEpoch&&rec.clientDraftId===input.clientDraftId
      &&rec.callerPanelId===panel(ctx)&&nowFn()<=rec.expiresAtMs&&!!s.latestCreateContext
      &&isSameMutationContext(s.latestCreateContext,rec.expectedCreateContext);
  }
  function getValidCreatedDraft(input,ctx) {
    const rec=completedDraftCreations.get(input?.clientDraftId);
    return valid(rec,input,ctx)&&(!input.issueId||input.issueId===rec.publicResponse.issue.id)?rec:null;
  }
  function remove(token){
    const rec=staged.get(token);
    if(rec){clearTimeout(rec.timer);discardFile(rec.file);staged.delete(token);}
  }
  function purge(){
    for(const token of staged.keys())remove(token);
    completedDraftCreations.clear();cancelledDrafts.clear();
  }
  function prune(){
    for(const map of [completedDraftCreations,cancelledDrafts]) for(const [id,rec] of map) if(rec.expiresAtMs<nowFn())map.delete(id);
  }
  function publishRow(row,inserted) {
    if(!s.latestSnapshot)return {};
    s.latestSnapshot=inserted?insertCreatedIssueToSnapshot(s.latestSnapshot,row):applyIssueFieldsToSnapshot(s.latestSnapshot,row);
    if(s.inMemoryCliCache?.payload){
      s.inMemoryCliCache.payload=(inserted?insertCreatedIssueToCliPayload:applyIssueFieldsToCliPayload)(s.inMemoryCliCache.payload,row);
    }
    const prevSnapshotSeq=s.currentSnapshotSeq++;
    void pushStatusBar(s.latestSnapshot.statusBar);
    postStateForEpoch(s.contextEpoch);
    return {prevSnapshotSeq,snapshotSeq:s.currentSnapshotSeq};
  }
  async function probe(name,params,guard,signal,timeout,write=false) {
    const secretApiKey=await readSecretApiKey();
    if(!guard()||signal?.aborted)return fail();
    if(write){s.mutationGeneration++;s.activeAbort?.abort();}
    try{
      const {err,stdout}=await runProbeImpl(probeBin,[name],{...params,secretApiKey,useLinearIdxKey:s.settings.useLinearIdxKey,orcaBin:orcaBin||null},signal,timeout);
      const out=!err&&JSON.parse(stdout);
      if(out?.diagnosticCode==='identity_mismatch'&&guard()){
        purge();s.latestCreateContext=null;s.latestMutationContext=null;s.inMemoryCliCache=null;trigger({mode:'force'});
      }
      return out&&typeof out.ok==='boolean'?out:null;
    }catch{return null;}
    finally{if(write)s.mutationGeneration++;}
  }
  async function getTeamMetadata(input,ctx){
    if(!sameView(input)||!s.latestSnapshot)return fail();
    const snap=s.latestSnapshot, kind=input.kind||'all';
    const offset=input.offset??0;
    let limit=input.limit??100;
    if(!Number.isSafeInteger(offset)||offset<0||!Number.isSafeInteger(limit)||limit<1)return fail('invalid_input');
    limit=Math.min(limit,100);
    let data;
    if(kind==='projects'||kind==='teams') data={[kind]:snap[kind]||[]};
    else{
      const t=snap.teams?.find(t=>t.id===input.teamId&&t.key===input.teamKey);
      if(!t||!['all','states','members','labels','milestones'].includes(kind))return fail('invalid_team');
      const k=t.key, projectId=input.projectId||null;
      if(projectId&&!snap.projects?.some(p=>p.id===projectId&&p.teamIds?.includes(t.id)))return fail('invalid_project');
      const other=projectId && projectId!==snap.matchedLinearProject?.id;
      if(snap.teamMetadataStatus?.[k]!=='loaded' || (other&&!s.projectMilestones.has(projectId))){
        if(!s.latestCreateContext||snap.stale)return fail('offline');
        const res=await probe('team-metadata',{teamId:t.id,teamKey:k,projectId:other?projectId:null,expectedCreateContext:s.latestCreateContext},
          ()=>sameView(input),ctx?.signal,23000);
        if(!sameView(input)||!res?.ok)return fail('metadata_unavailable');
        if(other)s.projectMilestones.set(projectId,res.milestones||[]);
        for(const obj of [snap,s.inMemoryCliCache?.payload].filter(Boolean)){
          for(const [key,value] of Object.entries({teamMembers:res.members,teamLabels:res.labels,teamStates:res.states,teamStatesStatus:'loaded',teamMetadataStatus:'loaded'})){
            obj[key]={...obj[key],[k]:value};
          }
        }
      }
      data={states:snap.teamStates?.[k]||[],members:snap.teamMembers?.[k]||[],labels:snap.teamLabels?.[k]||[],milestones:other?s.projectMilestones.get(projectId):snap.milestones||[]};
      if(kind!=='all')data={[kind]:data[kind]};
    }
    while(limit>=1){
      const page={ok:true,hasMore:Object.values(data).some(a=>a.length>offset+limit),nextOffset:offset+limit};
      for(const [key,rows] of Object.entries(data))page[key]=rows.slice(offset,offset+limit);
      if(utf8JsonBytes(page)<=HANDLE_SAFE_MAX_BYTES)return page;
      limit=Math.floor(limit/2);
    }
    return fail('response_too_large');
  }
  function getCachedDescription(input) {
    if(!sameView(input))return fail();
    const issue=findIssueByIdExact(s.latestSnapshot,input.issueId);
    if(!issue)return fail('issue_not_found');
    const buf=Buffer.from(issue.description||''),off=input.offsetBytes??0;
    if(!Number.isInteger(off)||off<0||off>buf.length||(buf[off]&192)===128)return fail('invalid_offset');
    let end=Math.min(buf.length,off+128*1024);
    while(end<buf.length&&(buf[end]&192)===128)end--;
    return {ok:true,text:buf.toString('utf8',off,end),nextOffsetBytes:end,done:end===buf.length,totalBytes:buf.length};
  }
  async function copyIssueValue(input,ctx){
    if(!current(input))return fail();
    const issue=input.targetType==='created'?getValidCreatedDraft(input,ctx)?.publicResponse.issue:
      findIssueByIdExact(s.latestSnapshot,input.issueId);
    if(!issue)return fail();
    const value=input.field==='identifier'?issue.identifier:input.field==='branch'?(issue.branchName||issue.suggestedBranchName):null;
    if(!value)return fail('invalid_field');
    return {ok:await(deps.writeClipboard||writeSystemClipboard)(value)};
  }
  async function addToChat(input, ctx) {
    if (!current(input) || ctx?.signal?.aborted) return { ok: false, stale: true };
    const issue = findIssueByIdExact(s.latestSnapshot, input?.issueId);
    if (!issue?.identifier) return fail('issue_not_found');
    if (addToChatFlightToken !== null) {
      return { ok: false, reason: 'busy', message: 'Another Add to Chat request is already in progress.' };
    }
    const myToken = Symbol('addToChat');
    addToChatFlightToken = myToken;
    try {
      const { err, stdout } = await runProbeImpl(
        probeBin,
        ['add-to-chat'],
        { identifier: issue.identifier, orcaBin: orcaBin || null },
        ctx?.signal,
        8000,
      );
      if (!current(input) || ctx?.signal?.aborted) return { ok: false, stale: true };
      const parsed = !err && stdout ? JSON.parse(stdout) : (stdout ? JSON.parse(stdout) : null);
      if (parsed?.ok === true) {
        return { ok: true, targetKind: parsed.targetKind === 'terminal' ? 'terminal' : 'native_chat' };
      }
      const code = typeof parsed?.diagnosticCode === 'string' && Object.hasOwn(CHAT_DIAGNOSTICS, parsed.diagnosticCode)
        ? parsed.diagnosticCode
        : 'probe_failed';
      return { ok: false, reason: code, message: CHAT_DIAGNOSTICS[code] };
    } catch {
      if (!current(input) || ctx?.signal?.aborted) return { ok: false, stale: true };
      return { ok: false, reason: 'probe_failed', message: CHAT_DIAGNOSTICS.probe_failed };
    } finally {
      if (addToChatFlightToken === myToken) addToChatFlightToken = null;
    }
  }
  async function pickFiles(input,ctx){
    if(!current(input)||!s.latestCreateContext||!s.latestSnapshot?.supportsFileUpload||!validDraft(input.clientDraftId))return fail();
    const id=input.clientDraftId;
    const owner=bound(id,ctx);
    const used=()=>[...staged.values()].filter(x=>x.clientDraftId===id).length;
    if(used()>=5||completedDraftCreations.has(id))return fail('file_limit');
    let files;
    try{files=await pickAndStageLocalFiles(ctx?.signal,5-used(),deps.chooseFiles);}catch{return fail('selection_cancelled');}
    if(!valid(owner,input,ctx)||used()+files.length>5||ctx?.signal?.aborted||completedDraftCreations.has(id)){
      files.forEach(discardFile);return fail();
    }
    const result=[];
    for(const file of files){
      const timer=setTimeout(()=>remove(file.token),Math.max(1,owner.expiresAtMs-nowFn()));timer.unref?.();
      staged.set(file.token,{...owner,file,timer});
      result.push({attachmentToken:file.token,sizeBytes:file.expectedSizeBytes,name:file.name});
    }
    return {ok:true,files:result};
  }
  function discardDraftAttachments(input,ctx){
    if(!current(input))return fail();
    for(const [token,rec] of staged)if(valid(rec,input,ctx)&&(!input.attachmentToken||input.attachmentToken===token))remove(token);
    return {ok:true};
  }
  async function attachToIssue(input,ctx){
    const rec=getValidCreatedDraft(input,ctx);
    if(!rec||input.issueId!==rec.publicResponse.issue.id)return fail();
    const token=input.attachmentToken,entry=staged.get(token);
    if(token&&(!valid(entry,input,ctx)||!s.latestSnapshot?.supportsFileUpload))return fail();
    if(token){staged.delete(token);clearTimeout(entry.timer);}
    try{
      const res=await probe('attach-issue',{expectedCreateContext:rec.expectedCreateContext,issueId:rec.publicResponse.issue.id,
        file:entry?.file||null,links:input.links||[]},()=>valid(rec,input,ctx),ctx?.signal,42000,true);
      return res?.ok?{ok:true}:fail(res?.diagnosticCode||'attachment_failed');
    }finally{if(entry)discardFile(entry.file);}
  }
  async function createIssue(input,ctx){
    prune();
    const id=input?.clientDraftId;
    if(!current(input)||!validDraft(id)||!s.latestCreateContext||!s.latestSnapshot?.canCreateIssues)return fail();
    if(completedDraftCreations.has(id)){
      const rec=getValidCreatedDraft(input,ctx);
      return rec?projectPublicCreateResult(rec,{alreadyCreated:true}):fail();
    }
    if(cancelledDrafts.has(id))return {ok:false,unconfirmed:true};
    if(inProgress.has(id))return fail('busy');
    if(spentDraftIds.has(id))return fail();
    if(spentDraftIds.size>=4096)return fail('draft_limit');
    const owner=bound(id,ctx),snap=s.latestSnapshot;
    if(!snap.teams?.some(t=>t.id===input.teamId)||(!snap.supportsMilestones&&input.milestoneId))return fail('invalid_input');
    const body={expectedCreateContext:owner.expectedCreateContext};
    for(const key of ['teamId','title','description','projectId','priority','stateId','assigneeId','milestoneId','dueDate','labelIds','parentId']){
      if(Object.hasOwn(input,key))body[key]=input[key];
    }
    if(utf8JsonBytes(body)>48*1024)return fail('invalid_input');
    inProgress.add(id);spentDraftIds.add(id);
    try{
      const result=await probe('create-issue',body,()=>valid(owner,input,ctx),ctx?.signal,112000,true);
      if(!valid(owner,input,ctx))return {ok:false,unconfirmed:true};
      if(!result||result.unconfirmed ||(result.ok && !result.issue?.id)){
        cancelledDrafts.set(id,owner);
        return {ok:false,unconfirmed:true};
      }
      if(!result.ok){
        spentDraftIds.delete(id); // confirmed rejection, safe to correct the form
        return fail(result.diagnosticCode||'create_failed');
      }
      const row={...result.issue},issue={};
      delete row.authStateToken;delete row.createContext;
      for(const key of ['id','identifier','title','url','branchName','suggestedBranchName'])issue[key]=row[key];
      const inserted=!!result.insertedIntoCurrentView&&body.projectId===snap.matchedLinearProject?.id;
      const rec={...owner,publicResponse:{issue,insertedIntoCurrentView:inserted}};
      completedDraftCreations.set(id,rec);
      if(!result.cacheSynced)dirtyDiskCacheProjects.set(currentActiveProjectKey(),s.mutationGeneration);
      const seq=inserted?publishRow(row,true):{};
      return projectPublicCreateResult(rec,seq);
    }finally{inProgress.delete(id);}
  }
  function updateIssueField(input,ctx){
    const snap=s.latestSnapshot,expected=s.latestMutationContext;
    const issue=findIssueByIdExact(snap,input?.issueId);
    if(!current(input)||!issue||!expected||snap.stale||!snap.canMutateStates)return fail();
    const field=input.field;
    const prop={priority:'priority',assignee:'assigneeId',milestone:'milestoneId'}[field];
    if(!['priority','assignee','milestone'].includes(field)||!Object.hasOwn(input,prop))return fail('invalid_input');
    const value=input[prop];
    if(field==='priority'&&(!Number.isInteger(value)||value<0||value>4)
      || field==='assignee'&&value!==null&&!snap.teamMembers?.[issue.teamKey]?.some(m=>m.id===value)
      || field==='milestone'&&(!snap.supportsMilestones||value!==null&&!snap.milestones?.some(m=>m.id===value)))return fail('invalid_input');
    if(inFlightStateUpdates.has(issue.id))return fail('busy');
    const start=nowFn(),key=currentActiveProjectKey();
    const guard=()=>current(input)&&isSameMutationContext(s.latestMutationContext,expected)&&!!findIssueByIdExact(s.latestSnapshot,issue.id);
    inFlightStateUpdates.add(issue.id);
    const task=async()=>{
      try{
        if(nowFn()-start>14000||!guard())return fail('busy');
        const res=await probe('update-issue',{issueId:issue.id,expectedContext:expected,field,[prop]:value},guard,ctx?.signal,95000,true);
        if(!guard())return fail();
        const row=res?.recheckedIssue||res?.issue;
        if(!res?.cacheSynced&&expected.dataSource!=='orca_cli')dirtyDiskCacheProjects.set(key,s.mutationGeneration);
        if(!res){
          const cal=s.mutationGeneration;
          const detail=await probe('issue-detail',{issueId:issue.id,workspaceId:expected.workspaceId,expectedContext:expected},guard,ctx?.signal,13000);
          if(cal===s.mutationGeneration&&guard()&&detail?.issue?.id===issue.id)publishRow(detail.issue,false);
        }
        const seq=row?.id===issue.id?publishRow(row,false):{};
        return {ok:Boolean(res?.ok),unconfirmed:!res||!!res.unconfirmed,reason:res?.diagnosticCode,...seq};
      }finally{inFlightStateUpdates.delete(issue.id);}
    };
    const result=s.mutationChain.then(task,task);
    s.mutationChain=result.catch(()=>{});return result;
  }
  return {purge,handlers:{updateIssueState:handleUpdateIssueState,getTeamStates:handleGetTeamStates,updateIssueField,
    getTeamMetadata,getCachedDescription,createIssue,attachToIssue,pickFiles,discardDraftAttachments,copyIssueValue,addToChat}};
}
