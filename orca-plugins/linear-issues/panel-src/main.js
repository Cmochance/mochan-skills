  const exportsObj = {
    escapeHtml, sanitizeHexColor, semanticStateDotColor, formatDataSourceLabel,
    isSafeLinearExternalUrl, computeDropdownPosition, filterIssues, applyLocalStateUpdate,
    reducePanelPatch, renderSnapshotHtml, openExternalSafe, addChatButtonInner, compareIssuesInGroup, readDescription,
  };
  globalThis.__linearIssuesPanel = exportsObj;
  if (typeof document === 'undefined' || !document.getElementById('app')) return;

  const uiState = {
    contextEpoch: 0, snapshotSeq: 0, loading: true, snapshot: null,
    defaultAgent: 'antigravity', agents: DEFAULT_AGENTS, keyProtectionStatus: 'unknown',
    filters: { query: '', assignee: 'all', milestone: 'all' },
    expandedDetails: {}, cardWorkspace: {}, cardAgent: {}, updatingIssues: {}, startingIssues: {}, addingChatIssues: {}, addedChatButtons: {},
  };
  const addedChatTimers = new Map(), activeAddChatReq = new Map();
  let addChatSeq = 0;
  function clearAddedChatState() {
    for (const timer of addedChatTimers.values()) clearTimeout(timer);
    addedChatTimers.clear();
    activeAddChatReq.clear();
    uiState.addingChatIssues = {};
    uiState.addedChatButtons = {};
  }
  function markAddedToChat(issueId) {
    if (addedChatTimers.has(issueId)) clearTimeout(addedChatTimers.get(issueId));
    uiState.addedChatButtons[issueId] = true;
    render(issueId);
    const timer = setTimeout(() => {
      if (addedChatTimers.get(issueId) !== timer || !uiState.addedChatButtons[issueId]) return;
      delete uiState.addedChatButtons[issueId];
      addedChatTimers.delete(issueId);
      render(issueId);
    }, 1500);
    timer.unref?.();
    addedChatTimers.set(issueId, timer);
  }
  const $ = (id) => document.getElementById(id);
  const appEl = $('app'), toastEl = $('toast-bar'), copyBar = $('copy-fallback'), copyInp = $('copy-fallback-input');
  const keyModal = $('key-modal'), keyStatusNote = $('key-status-note'), keyTestResult = $('key-test-result'), keyInput = $('inp-api-key');
  const ddPortal = $('dd-portal'), tipEl = $('ui-tooltip');
  let ddActive = null;

  const hideTooltip = () => tipEl?.classList.remove('open');
  function showTooltip(target) {
    const text = target?.getAttribute?.('data-tooltip');
    if (!text || !tipEl) return;
    tipEl.textContent = text;
    tipEl.classList.add('open');
    const r = target.getBoundingClientRect(), vw = window.innerWidth || 320, vh = window.innerHeight || 600;
    const estW = Math.min(240, Math.max(80, text.length * 6.5 + 16)), estH = 28;
    tipEl.style.left = `${Math.round(Math.max(VIEWPORT_PAD, Math.min(r.left, vw - estW - VIEWPORT_PAD)))}px`;
    tipEl.style.top = `${Math.round(r.bottom + 6 + estH <= vh - VIEWPORT_PAD ? r.bottom + 6 : Math.max(VIEWPORT_PAD, r.top - estH - 6))}px`;
  }
  function closeDropdown() {
    if (!ddActive) return;
    ddActive.trigger?.setAttribute?.('aria-expanded', 'false');
    ddActive.trigger?.removeAttribute?.('aria-controls');
    ddPortal.classList.remove('open');
    ddPortal.innerHTML = '';
    ddActive = null;
  }
  function positionPortal(trigger, itemCount) {
    const rect = trigger.getBoundingClientRect(), vw = window.innerWidth || 320, vh = window.innerHeight || 600;
    const card=trigger.closest?.('.issue-card, .progress-wrap, .composer, .empty-box'),bounds={};
    if(card&&window.getComputedStyle){
      const r=card.getBoundingClientRect(),css=window.getComputedStyle(card);
      bounds.left=r.left+parseFloat(css.paddingLeft)+parseFloat(css.borderLeftWidth);
      bounds.right=r.right-parseFloat(css.paddingRight)-parseFloat(css.borderRightWidth);
    }
    Object.assign(ddPortal.style,{width:'max-content',maxWidth:'none',maxHeight:'none',top:'0',bottom:'auto'});
    ddPortal.classList.add('open');
    const measured=ddPortal.getBoundingClientRect();
    const pos=computeDropdownPosition(rect,Math.max(measured.width,ddPortal.scrollWidth||0)+2,Math.min(260,ddPortal.scrollHeight||itemCount*26+8),vw,vh,bounds);
    Object.assign(ddPortal.style,{left:pos.left+'px',top:pos.placement==='top'?'auto':pos.top+'px',
      bottom:pos.placement==='top'?pos.bottom+'px':'auto',width:pos.width+'px',maxWidth:pos.width+'px',maxHeight:pos.height+'px'});
  }
  function renderDropdownOptions() {
    if (!ddActive) return;
    ddPortal.innerHTML = ddActive.items.map((item, idx) => {
      const sel = item.value === ddActive.selectedValue ? 'true' : 'false';
      const act = idx === ddActive.activeIndex ? ' active' : '';
      const dot = item.dotColor ? `<span class="dot" style="background:${sanitizeHexColor(item.dotColor)}"></span>` : '';
      const sub = item.sub ? `<span class="dd-opt-sub">${escapeHtml(item.sub)}</span>` : '';
      return `<button id="dd-opt-${idx}" class="dd-opt${act}" type="button" role="option" aria-selected="${sel}" data-dd-idx="${idx}" data-tooltip="${escapeHtml(item.tooltip || item.label)}">${dot}<span class="dd-opt-lbl">${escapeHtml(item.label)}</span>${sub}</button>`;
    }).join('');
  }
  function openDropdown(trigger, items, selectedValue, onSelect) {
    if (ddActive?.trigger === trigger) { closeDropdown(); return; }
    closeDropdown(); hideTooltip();
    ddActive = { trigger, items, selectedValue, activeIndex: Math.max(0, items.findIndex((i) => i.value === selectedValue)), onSelect };
    trigger.setAttribute('aria-expanded', 'true');
    trigger.setAttribute('aria-controls', 'dd-portal');
    renderDropdownOptions();
    positionPortal(trigger, items.length);
    ddPortal.classList.add('open');
  }
  function openDropdownMessage(trigger, text, retryFn) {
    closeDropdown(); hideTooltip();
    ddActive = { trigger, items: [], selectedValue: null, activeIndex: -1, onSelect: null, retryFn };
    trigger.setAttribute('aria-expanded', 'true');
    trigger.setAttribute('aria-controls', 'dd-portal');
    ddPortal.innerHTML = `<div class="dd-msg"><span>${escapeHtml(text)}</span>${retryFn ? '<button class="sm" type="button" data-dd-retry="1" data-tooltip="Retry loading team workflow states">Retry</button>' : ''}</div>`;
    positionPortal(trigger, 1);
    ddPortal.classList.add('open');
    return ddActive;
  }
  exportsObj.openDropdown = openDropdown;
  exportsObj.closeDropdown = closeDropdown;

  const showCopyBox = (text) => { copyInp.value = String(text ?? ''); copyBar.classList.add('open'); copyInp.focus(); copyInp.select(); };
  const showNotice = (msg, extraHtml = '') => {
    toastEl.style.display = msg ? 'block' : 'none';
    toastEl.innerHTML = msg ? `<div class="banner"><div>${escapeHtml(msg)}</div>${extraHtml}</div>` : '';
  };
  function findIssueLocal(issueId) {
    for (const g of uiState.snapshot?.groups || []) for (const i of g.issues || []) if (i.id === issueId) return i;
    return null;
  }
  function updateKeyButtonTooltip() {
    const srcLabel = formatDataSourceLabel(uiState.snapshot?.dataSource, Boolean(uiState.snapshot?.stale));
    $('btn-key')?.setAttribute?.('data-tooltip', `Configure Linear API Key · Source: ${srcLabel}`);
  }
  function reconcileFilters(snap) {
    const { assigneeOpts, milestoneOpts } = buildFilterOptions(snap);
    if (!assigneeOpts.some((o) => o.value === uiState.filters.assignee)) uiState.filters.assignee = 'all';
    if (!milestoneOpts.some((o) => o.value === uiState.filters.milestone)) uiState.filters.milestone = 'all';
  }
  function render(onlyIssueId) {
    // An Add to Chat feedback update must not destroy keyboard focus or dismiss an open menu.
    if (onlyIssueId && appEl.querySelectorAll) {
      for (const button of appEl.querySelectorAll('button[data-action="add-to-chat"]')) {
        if (button.dataset.issueId === onlyIssueId) {
          button.disabled = Boolean(uiState.addingChatIssues[onlyIssueId]);
          button.innerHTML = addChatButtonInner(uiState, onlyIssueId);
        }
      }
      return;
    }
    closeDropdown(); updateKeyButtonTooltip(); appEl.innerHTML = renderSnapshotHtml(uiState);
  }
  function openKeyModal() {
    closeDropdown();
    const prot = uiState.keyProtectionStatus === 'os-keyring' ? 'OS keyring available.' : 'OS keyring unavailable (write disabled; auto-detects linear-index or uses Orca CLI).';
    keyStatusNote.textContent = `${prot} Active source: ${formatDataSourceLabel(uiState.snapshot?.dataSource, Boolean(uiState.snapshot?.stale))}.`;
    keyTestResult.textContent = ''; keyInput.value = ''; keyModal.classList.add('open');
  }
  let resyncInFlight = false, resyncEpoch = null, pendingResyncMaxSeq = 0;
  function requestResync(targetSeq) {
    if (!window.orca?.plugin?.request) return;
    const reqEpoch = uiState.contextEpoch;
    if (resyncInFlight) {
      if (resyncEpoch === reqEpoch) pendingResyncMaxSeq = Math.max(pendingResyncMaxSeq, Number(targetSeq) || 0);
      return;
    }
    resyncInFlight = true; resyncEpoch = reqEpoch; pendingResyncMaxSeq = 0;
    runResync(reqEpoch, 1);
  }
  function runResync(reqEpoch, retriesLeft) {
    Promise.resolve(window.orca.plugin.request('linearIssues.getState', {}))
      .then((s) => {
        if (s && s.contextEpoch === reqEpoch && reqEpoch === uiState.contextEpoch &&
            Number.isInteger(s.snapshotSeq) && s.snapshotSeq >= uiState.snapshotSeq) applyStateMessage(s);
      })
      .catch(() => {})
      .finally(() => {
        if (retriesLeft > 0 && reqEpoch === uiState.contextEpoch && pendingResyncMaxSeq > uiState.snapshotSeq) {
          pendingResyncMaxSeq = 0; runResync(reqEpoch, retriesLeft - 1); return;
        }
        resyncInFlight = false; resyncEpoch = null; pendingResyncMaxSeq = 0;
      });
  }
  function applyPatch(msg) {
    const r = reducePanelPatch(uiState.snapshot, uiState.snapshotSeq, uiState.contextEpoch, msg);
    if (r.action === 'gap') { requestResync(msg.snapshotSeq); return r.action; }
    if (r.action !== 'apply') return r.action;
    uiState.snapshot = r.snapshot; uiState.snapshotSeq = r.snapshotSeq;
    if (msg.kind === 'issueStatePatch') render();
    return r.action;
  }
  function applyStateMessage(msg) {
    if (!msg || (msg.contextEpoch??uiState.contextEpoch)<uiState.contextEpoch || (msg.contextEpoch===uiState.contextEpoch&&msg.snapshotSeq<uiState.snapshotSeq)) return;
    if(msg.kind==='snapshotReady'){
      if(msg.contextEpoch!==uiState.contextEpoch)applyStateMessage({...msg,kind:'loading'});
      requestResync(msg.snapshotSeq);return;
    }
    if (msg.kind === 'teamStatesPatch' || msg.kind === 'issueStatePatch') { applyPatch(msg); return; }
    if (msg.kind && msg.kind !== 'snapshot' && msg.kind !== 'loading') return;
    if(msg.contextEpoch>uiState.contextEpoch || msg.snapshot?.stale || msg.snapshot?.dataSource!==uiState.snapshot?.dataSource && uiState.snapshot)closeDraft(true);
    if (msg.kind === 'loading') {
      clearAddedChatState();
      uiState.contextEpoch = msg.contextEpoch ?? uiState.contextEpoch;
      uiState.snapshotSeq = msg.snapshotSeq ?? uiState.snapshotSeq;
      uiState.loading = true; uiState.snapshot = null; uiState.expandedDetails = {};
      uiState.cardWorkspace = {}; uiState.cardAgent = {}; uiState.updatingIssues = {}; uiState.startingIssues = {};
      showNotice(''); render(); return;
    }
    const prevProj = uiState.snapshot?.activeOrcaProject?.orcaProjectKey, nextProj = msg.snapshot?.activeOrcaProject?.orcaProjectKey;
    if (msg.contextEpoch > uiState.contextEpoch || prevProj !== nextProj) clearAddedChatState();
    uiState.contextEpoch = msg.contextEpoch ?? uiState.contextEpoch;
    uiState.snapshotSeq = msg.snapshotSeq ?? uiState.snapshotSeq;
    uiState.loading = Boolean(msg.loading);
    uiState.expandedDetails={};
    uiState.snapshot = msg.snapshot ?? null;
    uiState.defaultAgent = msg.defaultAgent || uiState.defaultAgent;
    if (Array.isArray(msg.agents) && msg.agents.length > 0) uiState.agents = msg.agents;
    uiState.keyProtectionStatus = msg.keyProtectionStatus || uiState.keyProtectionStatus;
    if (prevProj && nextProj && prevProj !== nextProj) { uiState.expandedDetails = {}; uiState.cardWorkspace = {}; uiState.cardAgent = {}; }
    reconcileFilters(uiState.snapshot);
    render();
  }
  async function handleStatusSelection(iss, targetState) {
    if (!iss || !targetState || iss.state?.id === targetState.id || uiState.updatingIssues[iss.id]) return;
    const reqEpoch = uiState.contextEpoch;
    uiState.updatingIssues[iss.id] = true; render();
    let r = null, errText = null;
    try {
      r = await window.orca.plugin.request('linearIssues.updateIssueState', { panelEpoch: reqEpoch, issueId: iss.id, stateId: targetState.id, stateName: targetState.name }, { timeoutMs: 115_000 });
    } catch (err) { errText = String(err?.message || 'request error'); }
    if (uiState.contextEpoch !== reqEpoch) return;
    delete uiState.updatingIssues[iss.id];
    if (r?.ok && !r.noop && r.state) {
      if (Number.isInteger(r.snapshotSeq)) applyPatch({ kind: 'issueStatePatch', contextEpoch: reqEpoch, prevSnapshotSeq: r.prevSnapshotSeq, snapshotSeq: r.snapshotSeq, issueId: iss.id, state: r.state, removedFromOpen: Boolean(r.removedFromOpen) });
      else requestResync(uiState.snapshotSeq + 1);
    }
    render();
    if (errText) showNotice(`Failed to update ${iss.identifier}: ${errText}`);
    else if (!r?.ok) showNotice(r?.message || `Failed to update ${iss.identifier} status.`);
  }
  async function openStatusDropdown(trigger, iss) {
    const tk = iss.teamKey;
    const bindMenu = (list) => {
      const items = list.map((s) => ({ value: s.id, label: s.name, dotColor: semanticStateDotColor(s.stateType), stateObj: s }));
      openDropdown(trigger, items, iss.state?.id, (val) => { void handleStatusSelection(iss, items.find((i) => i.value === val)?.stateObj); });
    };
    const showStates = (list) => { if (list.length > 0) bindMenu(list); else openDropdownMessage(trigger, 'No workflow states available.'); };
    const snap = uiState.snapshot, states = snap?.teamStates?.[tk];
    if (snap?.teamStatesStatus?.[tk] === 'loaded' && Array.isArray(states)) {
      if (ddActive?.trigger === trigger) { closeDropdown(); return; }
      showStates(states); return;
    }
    const loadStates = async () => {
      const pendingSession = openDropdownMessage(trigger, 'Loading workflow states…');
      const reqEpoch = uiState.contextEpoch;
      const r = await window.orca.plugin.request('linearIssues.getTeamStates', { panelEpoch: reqEpoch, snapshotSeq: uiState.snapshotSeq, issueId: iss.id })
        .catch(() => ({ ok: false, message: 'Failed to load workflow states.' }));
      const okStates = r?.ok && Array.isArray(r.states);
      if (okStates && Number.isInteger(r.snapshotSeq)) {
        applyPatch({ kind: 'teamStatesPatch', contextEpoch: reqEpoch, prevSnapshotSeq: r.prevSnapshotSeq, snapshotSeq: r.snapshotSeq, teamKey: r.teamKey || tk, states: r.states });
      }
      if (ddActive !== pendingSession) return;
      if (okStates) { closeDropdown(); showStates(r.states); }
      else if (!r?.stale) openDropdownMessage(trigger, r?.message || 'Failed to load states.', () => { void loadStates(); });
      else closeDropdown();
    };
    void loadStates();
  }

  ddPortal.addEventListener('click', (ev) => {
    if (ev.target.closest?.('button[data-dd-retry]') && ddActive?.retryFn) { ddActive.retryFn(); return; }
    const optBtn = ev.target.closest?.('button[data-dd-idx]');
    if (!optBtn || !ddActive) return;
    const item = ddActive.items[Number(optBtn.dataset.ddIdx)], cb = ddActive.onSelect;
    closeDropdown(); if (item && cb) cb(item.value);
  });
  document.addEventListener('keydown', (ev) => {
    if (!ddActive) return;
    const len = ddActive.items.length;
    if (ev.key === 'Escape') { ev.preventDefault(); closeDropdown(); return; }
    if (len === 0) return;
    if (ev.key === 'ArrowDown') { ev.preventDefault(); ddActive.activeIndex = (ddActive.activeIndex + 1) % len; renderDropdownOptions(); }
    else if (ev.key === 'ArrowUp') { ev.preventDefault(); ddActive.activeIndex = (ddActive.activeIndex - 1 + len) % len; renderDropdownOptions(); }
    else if (ev.key === 'Home') { ev.preventDefault(); ddActive.activeIndex = 0; renderDropdownOptions(); }
    else if (ev.key === 'End') { ev.preventDefault(); ddActive.activeIndex = len - 1; renderDropdownOptions(); }
    else if (ev.key === 'Enter' || ev.key === ' ') {
      ev.preventDefault();
      const item = ddActive.items[ddActive.activeIndex], cb = ddActive.onSelect;
      closeDropdown(); if (item && cb) cb(item.value);
    }
  });
  document.addEventListener('click', (ev) => { if (ddActive && !ev.target.closest?.('#dd-portal') && !ev.target.closest?.('.dd-btn')) closeDropdown(); });
  window.addEventListener('scroll', (ev) => { if(!ddPortal.contains?.(ev.target)){closeDropdown(); hideTooltip();} }, true);
  window.addEventListener('resize', () => { closeDropdown(); hideTooltip(); });
  document.addEventListener('pointerover', (ev) => { const t = ev.target.closest?.('[data-tooltip]'); if (t) showTooltip(t); else hideTooltip(); });
  document.addEventListener('focusin', (ev) => { const t = ev.target.closest?.('[data-tooltip]'); if (t) showTooltip(t); });
  document.addEventListener('pointerout', (ev) => { if (!ev.relatedTarget?.closest?.('[data-tooltip]')) hideTooltip(); });
  document.addEventListener('focusout', hideTooltip);

  $('copy-fallback-close').addEventListener('click', () => copyBar.classList.remove('open'));
  $('btn-key').addEventListener('click', openKeyModal);
  $('btn-key-close').addEventListener('click', () => keyModal.classList.remove('open'));
  $('btn-refresh').addEventListener('click', () => window.orca?.plugin?.request('linearIssues.refresh', { forceRefresh: true }).catch(() => {}));
  $('inp-search').addEventListener('input', (e) => { uiState.filters.query = e.target.value; render(); });
  const btnKeyTest = $('btn-key-test'), btnKeySave = $('btn-key-save'), btnKeyClear = $('btn-key-clear');
  btnKeyTest.addEventListener('click', async () => {
    if (btnKeyTest.disabled) return;
    btnKeyTest.disabled = true; keyTestResult.textContent = 'Testing...';
    try {
      const res = await window.orca.plugin.request('linearIssues.testApiKey', { apiKey: keyInput.value });
      keyTestResult.textContent = res?.ok ? `Connected: ${res.viewerDisplayName || ''} (${res.organizationName || ''})` : `Failed: ${res?.diagnosticCode || 'invalid key'}`;
    } catch (err) { keyTestResult.textContent = `Failed: ${String(err?.message || 'request error')}`; }
    finally { btnKeyTest.disabled = false; }
  });
  btnKeySave.addEventListener('click', async () => {
    if (btnKeySave.disabled) return;
    btnKeySave.disabled = true;
    try {
      const res = await window.orca.plugin.request('linearIssues.saveApiKey', { apiKey: keyInput.value });
      if (res?.ok) { keyModal.classList.remove('open'); showNotice('API Key saved. Refreshing...'); }
      else keyTestResult.textContent = res?.message || res?.reason || 'Failed to save key';
    } catch (err) { keyTestResult.textContent = String(err?.message || 'Failed to save key'); }
    finally { btnKeySave.disabled = false; }
  });
  btnKeyClear.addEventListener('click', async () => {
    if (btnKeyClear.disabled) return;
    btnKeyClear.disabled = true;
    try { await window.orca.plugin.request('linearIssues.clearApiKey', {}); keyModal.classList.remove('open'); showNotice('API Key cleared.'); }
    catch (err) { keyTestResult.textContent = String(err?.message || 'Failed to clear key'); }
    finally { btnKeyClear.disabled = false; }
  });

  appEl.addEventListener('mousedown', (ev) => {
    if (ev.target?.closest?.('button[data-action]')?.dataset.action === 'add-to-chat') ev.preventDefault();
  });
  appEl.addEventListener('click', async (ev) => {
    const ddBtn = ev.target.closest?.('button[data-dd]');
    if (ddBtn) {
      ev.stopPropagation();
      const kind = ddBtn.dataset.dd;
      if (kind === 'assignee') { openDropdown(ddBtn, buildFilterOptions(uiState.snapshot).assigneeOpts, uiState.filters.assignee, (v) => { uiState.filters.assignee = v; render(); }); return; }
      if (kind === 'milestone') { openDropdown(ddBtn, buildFilterOptions(uiState.snapshot).milestoneOpts, uiState.filters.milestone, (v) => { uiState.filters.milestone = v; render(); }); return; }
      const iss = findIssueLocal(ddBtn.dataset.issueId);
      if (!iss) return;
      if (kind.startsWith('edit-')) {void openField(ddBtn,iss,kind.slice(5));return;}
      if (kind === 'status') { void openStatusDropdown(ddBtn, iss); return; }
      if (kind === 'workspace') { const { value, opts } = resolveSelectedWorkspaceTarget(iss, uiState.snapshot, uiState.cardWorkspace); openDropdown(ddBtn, opts, value, (v) => { uiState.cardWorkspace[iss.id] = v; render(); }); return; }
      if (kind === 'agent') { openDropdown(ddBtn, uiState.agents.map((a) => ({ value: a.id, label: a.label })), uiState.cardAgent[iss.id] || uiState.defaultAgent, (v) => { uiState.cardAgent[iss.id] = v; render(); }); return; }
    }
    const btn = ev.target.closest?.('button[data-action]');
    if (!btn) return;
    const action = btn.dataset.action;
    if (action === 'open-key-modal') { openKeyModal(); return; }
    if (action === 'refresh') { await window.orca.plugin.request('linearIssues.refresh', { forceRefresh: true }); return; }
    if (action==='create-issue'){openDraft();return;}
    if (action === 'add-to-chat') {
      const iss = findIssueLocal(btn.dataset.issueId);
      if (!iss || uiState.addingChatIssues[iss.id]) return;
      if (addedChatTimers.has(iss.id)) { clearTimeout(addedChatTimers.get(iss.id)); addedChatTimers.delete(iss.id); }
      delete uiState.addedChatButtons[iss.id];
      const reqEpoch = uiState.contextEpoch, token = ++addChatSeq;
      activeAddChatReq.set(iss.id, token);
      uiState.addingChatIssues[iss.id] = true;
      render(iss.id);
      let res = null, failedMsg = null;
      try {
        res = await rpc('addToChat', { panelEpoch: reqEpoch, issueId: iss.id }, 10000);
      } catch {
        failedMsg = `Could not insert ${iss.identifier} into chat input.`;
      } finally {
        const owned = activeAddChatReq.get(iss.id) === token && reqEpoch === uiState.contextEpoch;
        if (owned) {
          activeAddChatReq.delete(iss.id);
          delete uiState.addingChatIssues[iss.id];
          if (res?.ok) markAddedToChat(iss.id);
          else {
            render(iss.id);
            if (!res?.stale) {
              showNotice(res?.message || failedMsg || `Could not insert ${iss.identifier} into chat input.`);
            }
          }
        }
      }
      return;
    }
    if (action === 'open-url') { await openExternalSafe(btn.dataset.url || '', window.orca, showCopyBox); return; }
    if (action === 'start-session') {
      const issueId = btn.dataset.issueId, iss = findIssueLocal(issueId);
      if (!iss || uiState.startingIssues[issueId]) return;
      const { value: workspaceTarget } = resolveSelectedWorkspaceTarget(iss, uiState.snapshot, uiState.cardWorkspace);
      const agent = uiState.cardAgent[issueId] || uiState.defaultAgent;
      uiState.startingIssues[issueId] = true; render();
      try {
        const r = await window.orca.plugin.request('linearIssues.startSession', { panelEpoch: uiState.contextEpoch, issueId, workspaceTarget, agent }, { timeoutMs: 90_000 });
        delete uiState.startingIssues[issueId]; render();
        if (r?.ok) showNotice(r.reused ? `Reused existing worktree and launched ${agent}.` : `Launched ${agent} session.`);
        else if (r?.needsSetupDecision) {
          showNotice('Project setup script requires confirmation.', '<div class="row"><button class="sm primary" id="btn-confirm-skip" type="button" data-tooltip="Create worktree and skip project setup script">Create with setup: skip</button></div>');
          $('btn-confirm-skip')?.addEventListener('click', async () => {
            const r2 = await window.orca.plugin.request('linearIssues.startSession', { panelEpoch: uiState.contextEpoch, issueId, workspaceTarget, agent, setup: 'skip' }, { timeoutMs: 90_000 });
            showNotice(r2?.ok ? 'Worktree created (setup skipped).' : (r2?.message || r2?.reason || 'Failed'));
          });
        } else if (r?.workspaceCreated) showNotice(`Worktree created (${r.workspaceId}), agent launch failed. Retry Start.`);
        else showNotice(`Start failed: ${r?.message || r?.reason || 'error'}`);
      } catch (err) { delete uiState.startingIssues[issueId]; render(); showNotice(`Start failed: ${String(err?.message || 'error')}`); }
      return;
    }
    if (action === 'detail') {
      const issueId = btn.dataset.issueId;
      if (uiState.expandedDetails[issueId]) { delete uiState.expandedDetails[issueId]; render(); return; }
      const issue=findIssueLocal(issueId),guard=viewGuard();
      if(!issue)return;
      const pending={description:'Loading…'};
      uiState.expandedDetails[issueId]=pending;render();
      try{
        const detail=await readDescription(issue,offsetBytes=>rpc('getCachedDescription',{...guard,issueId,offsetBytes}));
        if(currentView(guard)&&uiState.expandedDetails[issueId]===pending){uiState.expandedDetails[issueId]=detail;render();}
      }catch{if(currentView(guard)){delete uiState.expandedDetails[issueId];render();showNotice('Description unavailable. Reopen to retry.');}}
    }
  });

  setupComposer();
  window.orca?.on?.('theme', (t) => document.documentElement.classList.toggle('light', t?.colorScheme === 'light'));
  if (window.orca?.plugin) {
    window.orca.plugin.on('linearIssues.state', applyStateMessage);
    window.orca.plugin.request('linearIssues.getState', {}).then(applyStateMessage).catch(() => {});
  }
