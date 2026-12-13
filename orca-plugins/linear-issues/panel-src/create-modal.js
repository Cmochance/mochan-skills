
  const rpc=(name,params,timeoutMs=30000)=>window.orca.plugin.request('linearIssues.'+name,params,{timeoutMs});
  const viewGuard=()=>({panelEpoch:uiState.contextEpoch,snapshotSeq:uiState.snapshotSeq});
  const currentView=guard=>guard.panelEpoch===uiState.contextEpoch&&guard.snapshotSeq===uiState.snapshotSeq;
  const option=(value,label)=>({value,label});
  const options=rows=>(rows||[]).map(r=>option(r.id,r.displayName||r.name));
  const priorityOptions=priorities.map((label,i)=>option(i,label));
  async function pages(kind,team,projectId){
    const guard=viewGuard(),data={};
    let offset=0;
    for(;;){
      const r=await rpc('getTeamMetadata',{...guard,teamId:team?.id,teamKey:team?.key,projectId,kind,offset,limit:100});
      if(!currentView(guard)||!r?.ok)throw Error('Options changed');
      for(const [k,rows] of Object.entries(r))if(Array.isArray(rows))(data[k]??=[]).push(...rows);
      if(!r.hasMore)return data;
      if(r.nextOffset<=offset)throw Error('Invalid page');
      offset=r.nextOffset;
    }
  }
  function teamOptions(snap,t,projectId){
    const key=t?.key;
    if(!key)return Promise.resolve({});
    if(snap.teamMetadataStatus?.[key]==='loaded'&&!snap.teamMetadataPaginated?.[key]&&(!projectId||projectId===snap.matchedLinearProject?.id)){
      return Promise.resolve({states:snap.teamStates?.[key],members:snap.teamMembers?.[key],labels:snap.teamLabels?.[key],milestones:snap.milestones});
    }
    return pages('all',t,projectId);
  }
  async function openField(btn,issue,field){
    const snap=uiState.snapshot,guard=viewGuard();
    const t=snap.teams?.find(t=>t.key===issue.teamKey);
    let opts=priorityOptions,selected=issue.priority;
    if(field==='assignee'){
      selected=issue.assignee?.id??null;
      const pending=openDropdownMessage(btn,'Loading…');
      try{
        const rows=await teamOptions(snap,t);
        if(ddActive!==pending||!currentView(guard))return;
        closeDropdown();
        if(!rows.members)throw Error('Missing team');
        opts=[option(null,'Unassigned'),...options(rows.members)];
      }catch{if(currentView(guard))openDropdownMessage(btn,'Members unavailable',()=>void openField(btn,issue,field));return;}
    }
    if(field==='milestone'){selected=issue.milestone?.id??null;opts=[option(null,'No milestone'),...options(snap.milestones)];}
    openDropdown(btn,opts,selected,async value=>{
      if(value===selected||!currentView(guard))return;
      const key=field==='priority'?'priority':field+'Id';
      uiState.updatingIssues[issue.id]=true;render();
      try{
        const res=await rpc('updateIssueField',{...guard,issueId:issue.id,field,[key]:value},115000);
        if(guard.panelEpoch!==uiState.contextEpoch)return;
        if(!res?.ok)showNotice(res?.unconfirmed?'Update unconfirmed. Check Linear before retrying.':'Could not update field.');
        if(res?.snapshotSeq>uiState.snapshotSeq)requestResync(res.snapshotSeq);
      }catch{if(guard.panelEpoch===uiState.contextEpoch)showNotice('Update unconfirmed. Check Linear before retrying.');}
      finally{if(guard.panelEpoch===uiState.contextEpoch){delete uiState.updatingIssues[issue.id];render();}}
    });
  }

  let draft=null;
  function closeDraft(force=false){
    if(!draft||!force&&draft.busy)return;
    const d=draft;draft=null;closeDropdown();
    $('create-modal').classList.remove('open');
    void rpc('discardDraftAttachments',d.guard).catch(()=>{});
    $('create-form').reset?.();
    $('draft-options').innerHTML='';$('draft-files').innerHTML='';$('draft-info').textContent='';
    d.previous?.focus?.();
  }
  function openDraft(){
    const snap=uiState.snapshot;
    if(!snap?.canCreateIssues||snap.stale||draft)return;
    const project=snap.matchedLinearProject;
    const team=snap.teams.find(t=>project?.teamIds?.includes(t.id))||snap.teams[0];
    if(!team)return;
    const id=globalThis.crypto?.randomUUID?.()||Array.from(globalThis.crypto.getRandomValues(new Uint8Array(16))).join('-');
    draft={guard:{clientDraftId:id,panelEpoch:uiState.contextEpoch},previous:document.activeElement,
      snap,teams:snap.teams,projects:snap.projects,team,revision:0,files:[],data:{priority:0,teamId:team.id,projectId:project?.teamIds?.includes(team.id)?project.id:null,labelIds:[]}};
    $('create-modal').classList.add('open');$('draft-submit').hidden=false;$('draft-copy').hidden=true;
    $('draft-info').textContent='';$('draft-fields').disabled=false;$('draft-close').disabled=false;
    $('draft-title').focus();
    void refreshDraft(draft,true);
  }
  async function refreshDraft(d,initial=false){
    const revision=++d.revision;
    d.loading=true;d.rows={};
    renderDraft(d);
    try{
      if(initial){
        if(d.snap.teamsTruncated)d.teams=(await pages('teams')).teams;
        if(d.snap.projectsTruncated)d.projects=(await pages('projects')).projects;
      }
      const rows=await teamOptions(d.snap,d.team,d.data.projectId);
      if(draft!==d||d.revision!==revision)return;
      d.rows=rows;d.error=false;
    }catch{d.error=true;}
    finally{if(draft===d&&d.revision===revision){d.loading=false;renderDraft(d);}}
  }
  function draftFields(d){
    const rows=d.rows,data=d.data,projects=(d.projects||[]).filter(p=>p.teamIds?.includes(data.teamId));
    const parents=d.snap.groups.flatMap(g=>g.issues).map(i=>option(i.id,i.identifier+' '+i.title));
    return [
      ['teamId','Team',options(d.teams)],
      ['stateId','Status',[option(null,'Default'),...options(rows.states)]],
      ['priority','Priority',priorityOptions],
      ['assigneeId','Assignee',[option(null,'Unassigned'),...options(rows.members)]],
      ['labelIds','Labels',options(rows.labels).map(o=>({...o,label:(data.labelIds.includes(o.value)?'✓ ':'')+o.label}))],
      ['projectId','Project',[option(null,'No Project'),...options(projects)]],
      ['milestoneId','Milestone',[option(null,'No milestone'),...options(rows.milestones)]],
      ['parentId','Parent',[option(null,'No parent'),...parents]],
    ];
  }
  function renderDraft(d){
    if(draft!==d)return;
    const locked=!!(d.busy||d.created||d.unconfirmed);
    $('draft-close').disabled=!!d.busy;
    $('draft-submit').disabled=locked||d.loading;
    $('draft-fields').disabled=locked;
    $('draft-pick').disabled=!d.snap.supportsFileUpload||d.files.length>=5;
    $('draft-pick').setAttribute('data-tooltip',d.snap.supportsFileUpload?'Choose up to five files, 20 MiB each':KEY_REQUIRED);
    $('draft-options').innerHTML=draftFields(d).map(([field,label,opts])=>{
      const selected=field==='labelIds'?d.data.labelIds.length+' selected':opts.find(o=>o.value===(d.data[field]??null))?.label;
      const milestone=field==='milestoneId';
      return '<div><div class="meta">'+label+'</div>'+fieldButton('draft-'+field,selected||label,label,'',
        d.loading||!opts.length||milestone&&!d.data.projectId,milestone&&!d.snap.supportsMilestones)+'</div>';
    }).join('');
    $('draft-files').innerHTML=d.files.map((f,i)=>'<div class="file-row"><span>'+escapeHtml(f.name)+'</span><button type="button" data-remove="'+i+'" aria-label="Remove file" data-tooltip="Remove file">×</button></div>').join('');
    if(d.loading||d.error)$('draft-info').textContent=d.loading?'Loading options…':'Some options unavailable. Reopen to retry.';
    else if(!d.created&&!d.busy&&!d.unconfirmed)$('draft-info').textContent='';
  }
  function selectDraft(d,field,value){
    if(d!==draft||d.busy||d.created)return;
    const data=d.data;
    if(field==='labelIds'){
      const found=data.labelIds.indexOf(value);
      if(found!==-1)data.labelIds.splice(found,1);
      else if(data.labelIds.length<20)data.labelIds.push(value);
      else{$('draft-info').textContent='Choose up to 20 labels.';return;}
    }else data[field]=value;
    if(field==='teamId'){
      d.team=d.teams.find(t=>t.id===value);
      Object.assign(data,{stateId:null,assigneeId:null,labelIds:[],milestoneId:null});
      if(!d.projects.some(p=>p.id===data.projectId&&p.teamIds?.includes(value)))data.projectId=null;
    }
    if(field==='teamId'||field==='projectId'){data.milestoneId=null;void refreshDraft(d);}
    else renderDraft(d);
  }
  async function submitDraft(){
    const d=draft;
    if(!d||d.busy||d.created||d.unconfirmed||d.loading)return;
    const status=$('draft-info');
    const body={...d.guard,...d.data,title:$('draft-title').value.trim(),description:$('draft-description').value,dueDate:$('draft-date').value||null};
    const links=$('draft-links').value.split(/\r?\n/).map(s=>s.trim()).filter(Boolean);
    if(!body.title){status.textContent='Title is required.';$('draft-title').focus();return;}
    const bytes=s=>new TextEncoder().encode(s).length;
    if(bytes(body.description)>32768||bytes(JSON.stringify({method:'linearIssues.createIssue',body}))>48*1024){
      status.textContent='Description must fit 32 KiB and issue data 48 KiB.';return;
    }
    if(links.length>10||links.some(l=>{try{const u=new URL(l);return bytes(l)>2048||!/^https?:\/\//.test(l)||!!u.username||!!u.password||/\s/.test(l);}catch{return true;}})){
      status.textContent='Use up to ten complete HTTP(S) links, one per line.';return;
    }
    d.busy=true;renderDraft(d);status.textContent='Creating issue…';
    try{
      const res=await rpc('createIssue',body,115000);
      if(draft!==d)return;
      if(!res?.ok){
        if(res?.unconfirmed)throw Error('unconfirmed');
        d.busy=false;renderDraft(d);status.textContent='Could not create issue. Check your team and field choices.';return;
      }
      d.created=res.issue;$('draft-submit').hidden=true;$('draft-copy').hidden=false;
      const name=d.created.identifier;
      status.textContent=name+' created.';
      const tasks=d.files.map(f=>({attachmentToken:f.attachmentToken}));
      if(links.length)tasks.push({links});
      let failures=0;
      for(const item of tasks){
        if(draft!==d)return;
        try{if(!(await rpc('attachToIssue',{...d.guard,issueId:d.created.id,...item},45000))?.ok)failures++;}
        catch{failures++;}
      }
      if(draft===d)status.textContent=name+' created.'+(failures?' Some attachments or links failed. Check Linear.':'');
    }catch{
      if(draft===d){d.unconfirmed=true;status.textContent='Creation unconfirmed. Check Linear before creating another issue.';}
    }finally{if(draft===d){d.busy=false;renderDraft(d);}}
  }
  function setupComposer(){
    if(!$('create-modal'))return;
    $('draft-close').addEventListener('click',()=>closeDraft());
    $('draft-options').addEventListener('click',ev=>{
      const btn=ev.target.closest?.('button[data-dd]'),d=draft;
      if(!btn||!d)return;
      const field=btn.dataset.dd.slice(6),row=draftFields(d).find(r=>r[0]===field);
      if(row)openDropdown(btn,row[2],d.data[field]??null,v=>selectDraft(d,field,v));
    });
    $('draft-pick').addEventListener('click',async()=>{
      const d=draft;if(!d||d.busy)return;
      d.busy=true;renderDraft(d);
      try{
        const res=await rpc('pickFiles',d.guard,110000);
        if(!res?.ok)throw Error('selection');
        d.files.push(...res.files);
      }catch{if(draft===d)$('draft-info').textContent='Selection cancelled or file unavailable.';}
      finally{d.busy=false;renderDraft(d);}
    });
    $('draft-files').addEventListener('click',ev=>{
      const i=ev.target.dataset.remove;
      if(i==null||!draft)return;
      const [file]=draft.files.splice(Number(i),1);
      void rpc('discardDraftAttachments',{...draft.guard,attachmentToken:file.attachmentToken}).catch(()=>{});
      renderDraft(draft);
    });
    $('draft-copy').addEventListener('click',async()=>{
      if(!draft?.created)return;
      const r=await rpc('copyIssueValue',{...draft.guard,targetType:'created',field:'identifier',issueId:draft.created.id});
      $('draft-info').textContent=r?.ok?'Copied ✓':'Copy unavailable.';
    });
    $('create-form').addEventListener('submit',ev=>{ev.preventDefault();void submitDraft();});
    $('create-modal').addEventListener('keydown',ev=>{
      if(ddActive)return;
      if(ev.key==='Escape'){ev.preventDefault();closeDraft();}
      if(ev.key==='Enter'&&(ev.metaKey||ev.ctrlKey)){ev.preventDefault();void submitDraft();}
      if(ev.key==='Tab'){
        const controls=[...$('create-modal').querySelectorAll('button:enabled:not([hidden]),input:enabled,textarea:enabled')];
        const last=controls.at(-1),first=controls[0];
        if(ev.shiftKey&&ev.target===first){ev.preventDefault();last?.focus();}
        else if(!ev.shiftKey&&ev.target===last){ev.preventDefault();first?.focus();}
      }
    });
  }
