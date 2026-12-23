  const DEFAULT_COLOR = '#8a8f98';
  const DD_GAP = 2, VIEWPORT_PAD = 6, NEW_WORKTREE_TARGET = '__new_worktree__';
  const CHEV_SVG = '<svg class="dd-chev" aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m6 9 6 6 6-6"/></svg>';
  const DEFAULT_AGENTS = [
    { id: 'antigravity', label: 'Antigravity' }, { id: 'claude', label: 'Claude Code' },
    { id: 'codex', label: 'Codex' }, { id: 'kiro', label: 'Kiro' },
    { id: 'gemini', label: 'Gemini CLI' }, { id: 'cursor', label: 'Cursor' },
    { id: 'opencode', label: 'OpenCode' }, { id: 'copilot', label: 'Copilot' },
    { id: 'droid', label: 'Droid' }, { id: 'kimi', label: 'Kimi' },
    { id: 'qwen-code', label: 'Qwen Code' }, { id: 'devin', label: 'Devin' },
  ];

  function escapeHtml(raw) {
    return String(raw ?? '').replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;').replace(/'/g, '&#39;');
  }
  function sanitizeHexColor(raw) {
    if (typeof raw !== 'string') return DEFAULT_COLOR;
    const s = raw.trim();
    return /^#[0-9a-fA-F]{6}$/.test(s) ? s.toLowerCase() : DEFAULT_COLOR;
  }
  function semanticStateDotColor(stateType) {
    switch (String(stateType || '').trim().toLowerCase()) {
      case 'started': return '#22c55e';
      case 'unstarted': return '#eab308';
      case 'backlog': case 'triage': return '#8a8f98';
      case 'completed': return '#5e6ad2';
      case 'canceled': case 'duplicate': return '#71717a';
      default: return '#8a8f98';
    }
  }
  function formatDataSourceLabel(dataSource, stale) {
    if (stale || dataSource === 'cache_offline') return 'Offline Cache';
    if (dataSource === 'graphql_linear_idx') return 'GraphQL Linear-idx';
    if (dataSource === 'graphql_secret') return 'GraphQL Keyring';
    if (dataSource === 'orca_cli') return 'Orca CLI';
    return 'Unavailable';
  }
  function isSafeLinearExternalUrl(raw) {
    if (typeof raw !== 'string') return false;
    const trimmed = raw.trim();
    if (!trimmed || trimmed.length > 2048) return false;
    try {
      const u = new URL(trimmed);
      return u.protocol === 'https:' && u.hostname === 'linear.app' && !u.username && !u.password && (u.port === '' || u.port === '443');
    } catch { return false; }
  }
  function computeDropdownPosition(triggerRect, menuWidth, menuHeight, viewportW, viewportH, bounds = {}) {
    const pad = VIEWPORT_PAD, gap = DD_GAP;
    const minX=Math.max(pad,bounds.left??pad),maxX=Math.min(viewportW-pad,bounds.right??viewportW-pad);
    const maxW=Math.max(0,maxX-minX);
    const width = Math.min(Math.max(menuWidth, triggerRect.width || 0), maxW);
    const left = Math.max(minX,Math.min(triggerRect.left,maxX-width));
    const spaceBelow = Math.max(0, viewportH - triggerRect.bottom - gap - pad);
    const spaceAbove = Math.max(0, triggerRect.top - gap - pad);
    if (menuHeight <= spaceBelow || spaceBelow >= spaceAbove) {
      const height = Math.min(menuHeight, spaceBelow);
      return { placement: 'bottom', top: triggerRect.bottom + gap, left, width, height, maxHeight: spaceBelow };
    }
    const height = Math.min(menuHeight, spaceAbove);
    return { placement: 'top', bottom:viewportH-triggerRect.top+gap, top: Math.max(pad, triggerRect.top - gap - height), left, width, height, maxHeight: spaceAbove };
  }
  function filterIssues(snapshot, filters) {
    if (!snapshot || !Array.isArray(snapshot.groups)) return [];
    const q = String(filters?.query || '').trim().toLowerCase();
    const assignee = filters?.assignee || 'all', milestone = filters?.milestone || 'all';
    const out = [];
    for (const group of snapshot.groups) {
      const matched = (group.issues || []).filter((iss) => {
        if (assignee !== 'all' && (iss.assignee?.id || '__unassigned__') !== assignee) return false;
        if (milestone !== 'all' && (iss.milestone?.id || '__none__') !== milestone) return false;
        if (q) {
          const hay = [iss.identifier, iss.title, iss.state?.name, iss.priorityLabel, iss.assignee?.displayName || iss.assignee?.name || ''].join(' ').toLowerCase();
          if (!hay.includes(q)) return false;
        }
        return true;
      });
      if (matched.length > 0) out.push({ ...group, issues: matched });
    }
    return out;
  }
  function applyLocalStateUpdate(snapshot, issueId, newState, removedFromOpen) {
    if (!snapshot || !Array.isArray(snapshot.groups)) return snapshot;
    const next = JSON.parse(JSON.stringify(snapshot));
    let movedIssue = null;
    for (const g of next.groups) {
      const idx = (g.issues || []).findIndex((i) => i.id === issueId);
      if (idx >= 0) { [movedIssue] = g.issues.splice(idx, 1); g.count = g.issues.length; break; }
    }
    if (!movedIssue) return snapshot;
    if (!removedFromOpen && newState) {
      const order = ['started', 'unstarted', 'backlog', 'triage'];
      const labels = { started: 'In Progress', unstarted: 'Todo', backlog: 'Backlog', triage: 'Triage' };
      const stType = order.includes(String(newState.stateType || '').toLowerCase()) ? String(newState.stateType).toLowerCase() : 'unstarted';
      movedIssue.state = { id: newState.id, name: newState.name, stateType: stType, color: sanitizeHexColor(newState.color) };
      let targetGroup = next.groups.find((g) => g.stateType === stType);
      if (!targetGroup) {
        targetGroup = { stateType: stType, label: labels[stType], count: 0, isLowerBound: Boolean(next.issuesTruncated), issues: [] };
        next.groups.push(targetGroup);
        next.groups.sort((a, b) => order.indexOf(a.stateType) - order.indexOf(b.stateType));
      }
      targetGroup.issues.push(movedIssue); targetGroup.issues.sort(compareIssuesInGroup);
      targetGroup.count = targetGroup.issues.length;
    }
    next.groups = next.groups.filter((g) => g.issues.length > 0);
    const counts = { totalOpen: 0, started: 0, unstarted: 0, backlog: 0, triage: 0, isLowerBound: Boolean(next.counts?.isLowerBound) };
    for (const g of next.groups) { counts.totalOpen += g.issues.length; if (g.stateType in counts) counts[g.stateType] += g.issues.length; }
    next.counts = counts;
    return next;
  }
  function buildWorkspaceOptionsForIssue(iss, snap) {
    const activeProj = snap?.activeOrcaProject;
    const allWs = Array.isArray(snap?.projectWorkspaces) ? snap.projectWorkspaces : [];
    const canNew = Boolean(activeProj?.kind === 'git' && activeProj?.projectId && snap?.workspaceInferenceComplete);
    const opts = [];
    const mainWs = allWs.find((w) => w.isMain);
    if (mainWs) opts.push({ value: mainWs.workspaceId, label: 'main', sub: mainWs.isCurrent ? 'current' : (mainWs.branch && mainWs.branch !== 'main' ? mainWs.branch : '') });
    if (canNew) opts.push({ value: NEW_WORKTREE_TARGET, label: 'New Worktree', sub: iss.suggestedBranchName || '' });
    for (const w of allWs) {
      if (mainWs && w.workspaceId === mainWs.workspaceId) continue;
      opts.push({ value: w.workspaceId, label: w.branch || w.name, sub: w.isCurrent ? 'current' : '' });
    }
    return opts;
  }
  function resolveSelectedWorkspaceTarget(iss, snap, cardWsMap) {
    const opts = buildWorkspaceOptionsForIssue(iss, snap);
    const saved = cardWsMap?.[iss.id];
    if (saved && opts.some((o) => o.value === saved)) return { value: saved, opts };
    const matchedId = iss.matchedWorkspaces?.[0]?.workspaceId;
    if (matchedId && opts.some((o) => o.value === matchedId)) return { value: matchedId, opts };
    const newOpt = opts.find((o) => o.value === NEW_WORKTREE_TARGET);
    return { value: newOpt ? newOpt.value : (opts[0]?.value || ''), opts };
  }
  function buildFilterOptions(snap) {
    const assignees = new Map();
    for (const g of snap?.groups || []) {
      for (const i of g.issues || []) {
        if (i.assignee?.id) assignees.set(i.assignee.id, i.assignee.displayName || i.assignee.name);
      }
    }
    return {
      assigneeOpts: [{ value: 'all', label: 'All assignees' }, { value: '__unassigned__', label: 'Unassigned' }, ...[...assignees.entries()].map(([id, n]) => ({ value: id, label: n }))],
      milestoneOpts: [{ value: 'all', label: 'All milestones' }, ...(snap?.milestones || []).map((m) => ({ value: m.id, label: m.name }))],
    };
  }
  function addChatButtonInner(state, issueId) {
    if (state?.addingChatIssues?.[issueId]) return '<span class="lbl-full">Adding…</span><span class="lbl-short">…</span>';
    if (state?.addedChatButtons?.[issueId]) return '<span class="lbl-full">Added ✓</span><span class="lbl-short">Added ✓</span>';
    return '<span class="lbl-full">Add to Chat</span><span class="lbl-short">Chat</span>';
  }
  function renderIssueCard(iss, snap, state) {
    const dotColor = semanticStateDotColor(iss.state?.stateType);
    const safeUrl = isSafeLinearExternalUrl(iss.url) ? iss.url : null;
    const agents = Array.isArray(state?.agents) && state.agents.length > 0 ? state.agents : DEFAULT_AGENTS;
    const selAgentId = state?.cardAgent?.[iss.id] || state?.defaultAgent || 'antigravity';
    const selAgent = agents.find((a) => a.id === selAgentId) || agents[0];
    const { value: selWsVal, opts: wsOpts } = resolveSelectedWorkspaceTarget(iss, snap, state?.cardWorkspace);
    const selWs = wsOpts.find((o) => o.value === selWsVal);
    const updating = Boolean(state?.updatingIssues?.[iss.id]), starting = Boolean(state?.startingIssues?.[iss.id]), addingChat = Boolean(state?.addingChatIssues?.[iss.id]);
    const canMutate = Boolean(snap?.canMutateStates && !snap?.stale);
    const metaParts = [];
    if (iss.childrenSummary) metaParts.push(`Subtasks ${iss.childrenSummary.completedFetched}/${iss.childrenSummary.childrenTruncated ? '50+' : iss.childrenSummary.totalFetched}`);
    if (iss.isCurrentWorkspace) metaParts.push('● Current workspace');
    const statusLabel = updating ? 'Updating…' : (iss.state?.name || 'State');
    const statusTip = canMutate ? `Change status for ${iss.identifier} in Linear` : 'Status change unavailable while offline or unmapped';
    const wsLabel = selWs ? selWs.label : 'No workspace';
    const detail = state?.expandedDetails?.[iss.id];
    const fields = [
      ['priority',iss.priorityLabel || priorities[iss.priority||0],'Priority'],
      ['assignee',iss.assignee?.displayName || iss.assignee?.name || 'Unassigned','Assignee'],
      ['milestone',iss.milestone?.name || 'Milestone','Milestone'],
    ].map(([key,value,name])=>fieldButton('edit-'+key,value,name,iss.id,!canMutate||updating,key==='milestone'&&!snap.supportsMilestones)).join('');
    const detailHtml = detail ? `<div class="detail-box">${detail.exceeded?'<div class="detail-warning">Description exceeds 4 MiB display limit; open in Linear to view full content.</div>':''}${escapeHtml(detail.description || (detail.exceeded?'':'(No description)'))}</div>` : '';
    return `<div class="issue-card${iss.isCurrentWorkspace ? ' current' : ''}" data-issue-id="${escapeHtml(iss.id)}">` +
      `<div class="row-between"><div class="row"><span class="dot" style="background:${dotColor}"></span><span class="id-tag">${escapeHtml(iss.identifier)}</span></div>` +
      `<button class="sm dd-btn dd-status" type="button" role="combobox" aria-haspopup="listbox" aria-expanded="false" aria-label="Change workflow state for ${escapeHtml(iss.identifier)}" data-dd="status" data-issue-id="${escapeHtml(iss.id)}" data-tooltip="${escapeHtml(statusTip)}"${!canMutate || updating ? ' disabled' : ''}><span class="dd-lbl">${escapeHtml(statusLabel)}</span>${CHEV_SVG}</button></div>` +
      `<div class="issue-title">${escapeHtml(iss.title)}</div><div class="fields">${fields}</div><div class="meta">${metaParts.join(' · ')}</div>` +
      `<div class="launch-row">` +
      `<button class="sm dd-btn dd-ws" type="button" role="combobox" aria-haspopup="listbox" aria-expanded="false" aria-label="Select target workspace for ${escapeHtml(iss.identifier)}" data-dd="workspace" data-issue-id="${escapeHtml(iss.id)}" data-tooltip="Choose target workspace (main, New Worktree, or existing worktree)"${wsOpts.length === 0 ? ' disabled' : ''}><span class="dd-lbl">${escapeHtml(wsLabel)}</span>${CHEV_SVG}</button>` +
      `<button class="sm dd-btn dd-agent" type="button" role="combobox" aria-haspopup="listbox" aria-expanded="false" aria-label="Select coding agent for ${escapeHtml(iss.identifier)}" data-dd="agent" data-issue-id="${escapeHtml(iss.id)}" data-tooltip="Choose coding agent provider (${escapeHtml(selAgent.label)})"><span class="dd-lbl">${escapeHtml(selAgent.label)}</span>${CHEV_SVG}</button>` +
      `<button class="sm primary btn-start" type="button" data-action="start-session" data-issue-id="${escapeHtml(iss.id)}" data-tooltip="Start ${escapeHtml(selAgent.label)} session in ${escapeHtml(wsLabel)}"${!selWs || starting ? ' disabled' : ''}>${starting ? 'Starting…' : 'Start'}</button></div>` +
      `<div class="aux-row">` +
      (safeUrl
        ? `<button class="sm" type="button" data-action="open-url" data-url="${escapeHtml(safeUrl)}" data-tooltip="Open ${escapeHtml(iss.identifier)} in Linear"><span class="lbl-full">Open in Linear</span><span class="lbl-short">Linear</span></button>`
        : `<button class="sm" type="button" data-action="open-url" disabled data-tooltip="No valid Linear URL"><span class="lbl-full">Open in Linear</span><span class="lbl-short">Linear</span></button>`) +
      `<button class="sm" type="button" data-action="detail" data-issue-id="${escapeHtml(iss.id)}" data-tooltip="Toggle full description for ${escapeHtml(iss.identifier)}"><span class="lbl-full">Description</span><span class="lbl-short">Description</span></button>` +
      `<button class="sm" type="button" data-action="add-to-chat" data-issue-id="${escapeHtml(iss.id)}" data-tooltip="Insert ${escapeHtml(iss.identifier)} into active Orca chat or terminal"${addingChat ? ' disabled' : ''}>${addChatButtonInner(state, iss.id)}</button></div>${detailHtml}</div>`;
  }
  function renderSnapshotHtml(state) {
    const snap = state?.snapshot;
    if (state?.loading && !snap) return '<div class="empty-box" data-state="loading">Loading Linear issues...</div>';
    if (!snap || snap.mappingStatus === 'no_orca_workspace') {
      return '<div class="empty-box" data-state="no_orca_workspace"><strong>No focused workspace</strong><div class="meta">Select a project worktree or folder in Orca to inspect its open Linear issues.</div></div>';
    }
    const st = snap.mappingStatus;
    if (st === 'source_unavailable') return '<div class="empty-box" data-state="source_unavailable"><strong>Linear source unavailable</strong><div class="meta">Could not reach Linear via GraphQL API or Orca CLI. Check your network, Orca Linear connector, or configure a Personal API Key.</div><div class="row"><button class="sm primary" data-action="open-key-modal" type="button" data-tooltip="Open Linear Personal API Key settings">Configure API Key</button><button class="sm" data-action="refresh" type="button" data-tooltip="Retry loading Linear issues">Retry</button></div></div>';
    if (st === 'catalog_truncated') return '<div class="empty-box" data-state="catalog_truncated"><strong>CLI project catalog truncated at 50 items</strong><div class="meta">Orca CLI lists up to 50 projects without cursor pagination. Configure a Personal API Key for full pagination.</div><div class="row"><button class="sm primary" data-action="open-key-modal" type="button" data-tooltip="Open Linear Personal API Key settings">Configure API Key</button><button class="sm" data-action="refresh" type="button" data-tooltip="Retry loading Linear issues">Retry</button></div></div>';
    if (st === 'binding_invalid') return '<div class="empty-box" data-state="binding_invalid"><strong>Configured project mapping not found</strong><div class="meta">The target in plugin setting projectMappingsJson was not found in the active Linear account. Update plugin settings to fix the mapping.</div><div class="row"><button class="sm" data-action="refresh" type="button" data-tooltip="Retry matching current project">Retry</button></div></div>';
    if (st === 'unmapped') return `<div class="empty-box" data-state="unmapped"><strong>No matching Linear project</strong><div class="meta">Active Orca project: ${escapeHtml(snap.activeOrcaProject?.name || 'unknown')}. Match the Linear project name or set projectMappingsJson in plugin settings.</div><div class="row"><button class="sm" data-action="refresh" type="button" data-tooltip="Retry automatic project matching">Retry</button>${snap.canCreateIssues&&!snap.stale?'<button class="sm primary" type="button" data-action="create-issue" data-tooltip="Create Issue">+ Create Issue</button>':''}</div></div>`;

    const plus = snap.counts?.isLowerBound ? '+' : '', total = snap.counts?.totalOpen ?? 0, started = snap.counts?.started ?? 0;
    const pct = snap.matchedLinearProject?.progressPct;
    const barPct = typeof pct === 'number' ? Math.max(0, Math.min(100, pct)) : (total > 0 ? Math.round((started / total) * 100) : 100);
    const { assigneeOpts, milestoneOpts } = buildFilterOptions(snap);
    const curA = assigneeOpts.find((o) => o.value === (state?.filters?.assignee || 'all')) || assigneeOpts[0];
    const curM = milestoneOpts.find((o) => o.value === (state?.filters?.milestone || 'all')) || milestoneOpts[0];
    const groups = filterIssues(snap, state?.filters);
    let html = `<div class="progress-wrap" data-state="mapped"><div class="row-between"><div class="overview-title-row"><span class="proj-name">${escapeHtml(snap.matchedLinearProject?.name || 'Linear Project')}</span><span class="total-inline">Total ${total}${plus}</span></div><div class="row">${snap.stale ? '<span class="badge warn">Offline Cache</span>' : ''}<button class="create-mark" type="button" data-action="create-issue" aria-label="Create Issue" data-tooltip="Create Issue"${!snap.canCreateIssues||snap.stale?' disabled':''}><svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" aria-hidden="true"><path d="M8 2v12M2 8h12"/></svg></button></div></div>` +
      `<div class="meta">${started} In Progress · ${snap.counts?.unstarted ?? 0} Todo · ${snap.counts?.backlog ?? 0} Backlog · ${snap.counts?.triage ?? 0} Triage</div>` +
      `<div class="bar"><span style="width:${barPct}%"></span></div><div class="filter-grid">` +
      `<button class="sm dd-btn" type="button" role="combobox" aria-haspopup="listbox" aria-expanded="false" aria-label="Filter by assignee" data-dd="assignee" data-tooltip="Filter open issues by assignee"><span class="dd-lbl">${escapeHtml(curA.label)}</span>${CHEV_SVG}</button>` +
      `<button class="sm dd-btn" type="button" role="combobox" aria-haspopup="listbox" aria-expanded="false" aria-label="Filter by milestone" data-dd="milestone" data-tooltip="Filter open issues by project milestone"><span class="dd-lbl">${escapeHtml(curM.label)}</span>${CHEV_SVG}</button></div></div>`;
    if(snap.issuesTruncated)html+='<div class="banner">Partial list. Open Linear for all issues.</div>';
    if (groups.length === 0) return html + '<div class="empty-box">No matching open issues.</div>';
    for (const g of groups) {
      html += `<div><div class="group-head"><span>${escapeHtml(g.label)}</span><span>${g.issues.length}${g.isLowerBound ? '+' : ''}</span></div>${g.issues.map((i) => renderIssueCard(i, snap, state)).join('')}</div>`;
    }
    return html;
  }
  async function openExternalSafe(url, orcaObj, showCopyFallback) {
    if (!isSafeLinearExternalUrl(url)) return { opened: false, reason: 'unsafe_url' };
    if (!orcaObj?.shell?.openExternal) { showCopyFallback?.(url); return { opened: false, reason: 'shell_unavailable' }; }
    try {
      const res = await orcaObj.shell.openExternal(url);
      if (!res || res.opened !== true) { showCopyFallback?.(url); return { opened: false, reason: res?.reason || 'cancelled' }; }
      return { opened: true };
    } catch { showCopyFallback?.(url); return { opened: false, reason: 'error' }; }
  }

  function reducePanelPatch(snapshot, snapshotSeq, contextEpoch, msg) {
    if (!snapshot || msg?.contextEpoch !== contextEpoch) return { action: 'ignore' };
    if (msg.snapshotSeq === snapshotSeq) return { action: 'dup' };
    if (msg.prevSnapshotSeq !== snapshotSeq) return { action: msg.snapshotSeq > snapshotSeq ? 'gap' : 'ignore' };
    if (msg.kind === 'teamStatesPatch') {
      if (!Array.isArray(msg.states) || !msg.teamKey) return { action: 'ignore' };
      return {
        action: 'apply',
        snapshotSeq: msg.snapshotSeq,
        snapshot: {
          ...snapshot,
          teamStates: { ...(snapshot.teamStates || {}), [msg.teamKey]: msg.states },
          teamStatesStatus: { ...(snapshot.teamStatesStatus || {}), [msg.teamKey]: 'loaded' },
        },
      };
    }
    if (msg.kind === 'issueStatePatch' && msg.state) {
      return {
        action: 'apply',
        snapshotSeq: msg.snapshotSeq,
        snapshot: applyLocalStateUpdate(snapshot, msg.issueId, msg.state, Boolean(msg.removedFromOpen)),
      };
    }
    return { action: 'ignore' };
  }

  const priorities=['No priority','Urgent','High','Medium','Low'];
  const KEY_REQUIRED='Requires Linear Personal API Key (GraphQL mode)';
  function fieldButton(kind,label,name,id,disabled,keyRequired) {
    return '<button class="sm dd-btn" type="button" role="combobox" aria-haspopup="listbox" aria-expanded="false" data-dd="'+escapeHtml(kind)+'" data-issue-id="'+escapeHtml(id)+'" aria-label="'+escapeHtml(name+': '+label)+'" data-tooltip="'+escapeHtml(keyRequired?KEY_REQUIRED:name+': '+label)+'"'+(disabled||keyRequired?' disabled':'')+'><span class="dd-lbl">'+escapeHtml(label)+'</span>'+CHEV_SVG+'</button>';
  }
  function compareIssuesInGroup(a, b) {
  return Number(!!b.isCurrentWorkspace) - Number(!!a.isCurrentWorkspace)
    || (a.priority || 5) - (b.priority || 5)
    || String(b.updatedAt || '').localeCompare(String(a.updatedAt || ''))
    || String(a.identifier || '').localeCompare(String(b.identifier || ''));
}
  const MAX_DESCRIPTION_DISPLAY_BYTES=4*1024*1024;
  async function readDescription(issue,request){
    if(!issue.descriptionDeferred){
      const text=issue.description||'';
      if(text.length>1024*1024 && new TextEncoder().encode(text).length>MAX_DESCRIPTION_DISPLAY_BYTES)return {exceeded:true};
      return {description:text};
    }
    let description='',offsetBytes=0;
    for(;;){
      const reply=await request(offsetBytes);
      if(!reply?.ok)throw Error('Description changed. Reopen to refresh.');
      if(reply.totalBytes>MAX_DESCRIPTION_DISPLAY_BYTES||reply.nextOffsetBytes>MAX_DESCRIPTION_DISPLAY_BYTES)return {exceeded:true};
      description+=reply.text;
      if(reply.done)return {description};
      if(!Number.isInteger(reply.nextOffsetBytes)||reply.nextOffsetBytes<=offsetBytes)throw Error('Invalid chunk');
      offsetBytes=reply.nextOffsetBytes;
    }
  }
