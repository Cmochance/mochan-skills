  const LEASE_RENEW_MS = 3000;
  const exportsObj = {
    escapeHtml,
    formatDurationMs,
    computeDropdownPosition,
    isNodeExpanded,
    computeAutoScrollState,
    buildInstanceOptions,
    resolveNodeVisualState,
    renderDiffPillHtml,
    renderRoundsListHtml,
    renderStreamInnerHtml,
    renderToolPillsHtml,
    renderTimelineHtml,
  };
  globalThis.__workflowRelayPanel = exportsObj;

  if (typeof document === 'undefined' || !document.getElementById('app')) return;

  const $ = (id) => document.getElementById(id);
  const appEl = $('app');
  const statusDotEl = $('status-dot');
  const btnInstance = $('btn-instance');
  const lblInstance = $('lbl-instance');
  const btnRefresh = $('btn-refresh');
  const ddPortal = $('dd-portal');
  const noticeBar = $('notice-bar');

  const panelInstanceId = `wrp-${globalThis.crypto?.randomUUID?.() || `${Date.now()}-${Math.random().toString(36).slice(2, 10)}`}`;
  const uiState = {
    contextEpoch: 0,
    snapshotSeq: 0,
    streamGeneration: 0,
    explicitSelectedKey: null,
    snapshot: null,
    tail: null,
    nodeExpansionOverrides: {},
    autoScrollLocked: true,
  };

  let ddActive = null;
  let lastVisible = false;
  let leaseTimer = null;
  let lastTopologyKey = null;

  function computeTopologyKey() {
    const snap = uiState.snapshot;
    if (!snap) return 'loading';
    const ov = {};
    for (const k of Object.keys(uiState.nodeExpansionOverrides || {}).sort()) {
      ov[k] = Boolean(uiState.nodeExpansionOverrides[k]);
    }
    return JSON.stringify({ k: snap.selectedKey ?? null, wf: snap.activeWorkflow ?? null, ov });
  }

  function syncScrollButton() {
    const btn = $('btn-scroll-bottom');
    if (btn) btn.hidden = Boolean(uiState.autoScrollLocked);
  }

  function findActiveStreamNode() {
    const wf = uiState.snapshot?.activeWorkflow;
    const sid = wf?.activeStreamTarget?.nodeId || null;
    if (!sid || !Array.isArray(wf?.nodes)) return null;
    return wf.nodes.find((n) => n.nodeId === sid) || null;
  }

  function pinCompletedBoxesToBottom() {
    const boxes = appEl.querySelectorAll?.('.completed-rounds-box') || [];
    for (const el of boxes) {
      if (el.dataset?.bottomPinned === '1') continue;
      el.scrollTop = el.scrollHeight || 0;
      if (el.dataset) el.dataset.bottomPinned = '1';
    }
  }

  function syncToolPillsInPlace(box, tail) {
    const wrap = box.parentElement;
    const body = wrap?.parentElement;
    if (!wrap || !body) return;
    const nextHtml = renderToolPillsHtml(tail);
    const existing = body.querySelector?.(':scope > .pill-row') || body.querySelector?.('.pill-row') || null;
    if (!nextHtml) {
      existing?.remove?.();
      return;
    }
    const tmp = document.createElement?.('div');
    if (!tmp) return;
    tmp.innerHTML = nextHtml;
    const nextEl = tmp.firstElementChild;
    if (!nextEl) return;
    if (existing) existing.replaceWith?.(nextEl);
    else body.insertBefore?.(nextEl, wrap);
  }

  function updateStreamInPlace() {
    const node = findActiveStreamNode();
    // Step 1: update left dot & card frame BEFORE checking #stream-box so collapsed nodes stay live
    if (node) {
      const vis = resolveNodeVisualState(node, true, uiState.tail);
      const dotEl = $('stream-node-dot');
      if (dotEl) dotEl.className = `node-dot dot-${vis.dotColor}${node.isCurrent ? ' is-current' : ''}`;
      const cardEl = $('stream-node-card');
      if (cardEl) cardEl.className = `node${vis.cardClass ? ` ${vis.cardClass}` : ''}`;
    }
    // Step 2: if expanded, patch callout/wrap/pills/box in-place without renderAll()
    const box = $('stream-box');
    if (!box) return false;
    const prevScrollTop = box.scrollTop || 0;
    if (node) {
      const vis = resolveNodeVisualState(node, true, uiState.tail);
      const hideWrap = shouldHideStreamWrap(node, uiState.tail);
      const callout = $('stream-main-callout');
      if (callout) callout.hidden = vis.isMainWorking;
      const mainConcl = $('stream-main-conclusion');
      if (mainConcl) mainConcl.hidden = !hideWrap || !mainConcl.innerHTML;
      const wrap = $('stream-wrap');
      if (wrap) wrap.hidden = hideWrap;
      syncToolPillsInPlace(box, hideWrap ? null : uiState.tail);
    } else {
      syncToolPillsInPlace(box, uiState.tail);
    }
    box.innerHTML = renderStreamInnerHtml(uiState.tail, node);
    box.scrollTop = uiState.autoScrollLocked ? box.scrollHeight || 0 : prevScrollTop;
    syncScrollButton();
    return true;
  }

  function showNotice(msg) {
    if (!noticeBar) return;
    noticeBar.textContent = msg || '';
    noticeBar.classList.toggle('open', Boolean(msg));
  }

  function updateHeader() {
    const snap = uiState.snapshot;
    const wf = snap?.activeWorkflow;
    if (statusDotEl) {
      statusDotEl.className = 'status-dot';
      if (wf?.nodes?.some((n) => n.state === 'alert')) statusDotEl.classList.add('alert');
      else if (wf?.overallStatus === 'active') statusDotEl.classList.add('active');
      else if (wf?.overallStatus === 'waiting_human' || wf?.overallStatus === 'unconfirmed') statusDotEl.classList.add('waiting');
      else if (wf?.overallStatus === 'completed') statusDotEl.classList.add('completed');
    }
    if (lblInstance) {
      if (uiState.explicitSelectedKey && wf) {
        lblInstance.textContent = `${wf.issue} · ${wf.projectSlug}`;
      } else if (wf) {
        lblInstance.textContent = `自动 · ${wf.issue}`;
      } else {
        lblInstance.textContent = '跟随当前主窗口（自动）';
      }
    }
  }

  function bindStreamScroll() {
    const box = $('stream-box');
    if (!box) return;
    if (uiState.autoScrollLocked) {
      box.scrollTop = box.scrollHeight || 0;
    }
    syncScrollButton();
    if (box.dataset?.scrollBound === '1') return;
    if (box.dataset) box.dataset.scrollBound = '1';
    box.addEventListener('scroll', () => {
      const nextLocked = computeAutoScrollState(box);
      if (nextLocked !== uiState.autoScrollLocked) {
        uiState.autoScrollLocked = nextLocked;
        syncScrollButton();
      }
    });
  }

  function renderAll() {
    closeDropdown();
    updateHeader();
    appEl.innerHTML = renderTimelineHtml(uiState);
    lastTopologyKey = computeTopologyKey();
    pinCompletedBoxesToBottom();
    bindStreamScroll();
  }

  function closeDropdown() {
    if (!ddActive) return;
    btnInstance?.setAttribute?.('aria-expanded', 'false');
    btnInstance?.removeAttribute?.('aria-controls');
    btnInstance?.removeAttribute?.('aria-activedescendant');
    ddPortal.classList.remove('open');
    ddPortal.innerHTML = '';
    ddActive = null;
  }

  function syncActiveDescendant() {
    if (!ddActive || ddActive.items.length === 0) return;
    const optId = `dd-opt-${ddActive.activeIndex}`;
    btnInstance?.setAttribute?.('aria-activedescendant', optId);
    document.getElementById(optId)?.scrollIntoView?.({ block: 'nearest' });
  }

  function renderDropdownOptions() {
    if (!ddActive) return;
    ddPortal.innerHTML = ddActive.items
      .map((item, idx) => {
        const sel = item.value === ddActive.selectedValue ? 'true' : 'false';
        const act = idx === ddActive.activeIndex ? ' active' : '';
        const sub = item.sub ? `<span class="dd-opt-sub">${escapeHtml(item.sub)}</span>` : '';
        return `<button id="dd-opt-${idx}" class="dd-opt${act}" type="button" role="option" aria-selected="${sel}" data-dd-idx="${idx}"><span class="dd-opt-lbl">${escapeHtml(item.label)}</span>${sub}</button>`;
      })
      .join('');
    syncActiveDescendant();
  }

  function openInstanceDropdown() {
    if (ddActive) {
      closeDropdown();
      return;
    }
    const items = buildInstanceOptions(uiState.snapshot);
    const curVal = uiState.explicitSelectedKey || AUTO_KEY;
    ddActive = {
      items,
      selectedValue: curVal,
      activeIndex: Math.max(0, items.findIndex((i) => i.value === curVal)),
    };
    btnInstance.setAttribute('aria-expanded', 'true');
    btnInstance.setAttribute('aria-controls', 'dd-portal');
    renderDropdownOptions();
    const rect = btnInstance.getBoundingClientRect();
    const vw = window.innerWidth || 320;
    const vh = window.innerHeight || 600;
    const pos = computeDropdownPosition(rect, Math.max(220, rect.width || 0), Math.min(260, items.length * 28 + 8), vw, vh, {
      left: 6,
      right: vw - 6,
    });
    Object.assign(ddPortal.style, {
      left: `${pos.left}px`,
      top: pos.placement === 'top' ? 'auto' : `${pos.top}px`,
      bottom: pos.placement === 'top' ? `${pos.bottom}px` : 'auto',
      width: `${pos.width}px`,
      maxWidth: `${pos.width}px`,
      maxHeight: `${pos.height}px`,
    });
    ddPortal.classList.add('open');
  }

  function selectInstanceValue(val) {
    const nextKey = val === AUTO_KEY ? null : val;
    uiState.explicitSelectedKey = nextKey;
    uiState.autoScrollLocked = true;
    showNotice('');
    window.orca?.plugin?.request('workflowRelay.selectInstance', { key: nextKey }).then((res) => {
      if (res && res.snapshot) applyStatePayload(res);
    }).catch(() => {});
  }

  function applyStatePayload(msg) {
    if (!msg) return;
    if (msg.kind === 'snapshotReady') {
      void fetchState();
      return;
    }
    const incomingEpoch = typeof msg.contextEpoch === 'number' ? msg.contextEpoch : uiState.contextEpoch;
    const incomingSeq = typeof msg.snapshotSeq === 'number' ? msg.snapshotSeq : uiState.snapshotSeq;
    if (incomingEpoch < uiState.contextEpoch) return;
    if (incomingEpoch === uiState.contextEpoch && incomingSeq < uiState.snapshotSeq) return;
    const sameStatePoint = incomingEpoch === uiState.contextEpoch && incomingSeq === uiState.snapshotSeq;
    const prevNodeId = uiState.snapshot?.activeWorkflow?.activeStreamTarget?.nodeId || null;
    const nextNodeId = msg.snapshot?.activeWorkflow?.activeStreamTarget?.nodeId || null;
    uiState.contextEpoch = incomingEpoch;
    uiState.snapshotSeq = incomingSeq;
    let staleGen = false;
    let tailChanged = false;
    if (typeof msg.streamGeneration === 'number') {
      if (sameStatePoint && msg.streamGeneration < uiState.streamGeneration) {
        staleGen = true;
      } else if (msg.streamGeneration !== uiState.streamGeneration) {
        uiState.streamGeneration = msg.streamGeneration;
        uiState.tail = null;
        uiState.autoScrollLocked = true;
        tailChanged = true;
      }
    }
    if (prevNodeId !== nextNodeId) {
      uiState.tail = null;
      uiState.autoScrollLocked = true;
      tailChanged = true;
    }
    if (msg.snapshot !== undefined) uiState.snapshot = msg.snapshot;
    if (!staleGen && msg.tail !== undefined) {
      uiState.tail = msg.tail;
      tailChanged = true;
    }
    if (msg.nodeExpansionOverrides && typeof msg.nodeExpansionOverrides === 'object') {
      uiState.nodeExpansionOverrides = { ...msg.nodeExpansionOverrides };
    }
    if (msg.explicitSelectedKey !== undefined) {
      uiState.explicitSelectedKey = msg.explicitSelectedKey;
    }
    const nextTopologyKey = computeTopologyKey();
    if (nextTopologyKey === lastTopologyKey) {
      updateHeader();
      if (tailChanged) updateStreamInPlace();
      return;
    }
    renderAll();
  }

  function applyTailMessage(msg) {
    if (!msg || typeof msg.streamGeneration !== 'number') return;
    if (msg.streamGeneration !== uiState.streamGeneration) return;
    if (msg.tail?.mode === 'unchanged') return;
    const prevEpoch = uiState.tail?.cursor?.epoch || null;
    const nextEpoch = msg.tail?.cursor?.epoch || null;
    if (prevEpoch && nextEpoch && prevEpoch !== nextEpoch) {
      uiState.tail = null;
      uiState.autoScrollLocked = true;
    }
    uiState.tail = msg.tail || null;
    updateStreamInPlace();
  }

  function computePanelVisible() {
    const docEl = document.documentElement;
    return (
      document.visibilityState === 'visible' &&
      (docEl?.clientWidth || 0) > 0 &&
      (docEl?.clientHeight || 0) > 0
    );
  }

  function fetchState(extra = {}) {
    return window.orca?.plugin
      ?.request('workflowRelay.getState', {
        panelInstanceId,
        selectedKey: uiState.explicitSelectedKey,
        visible: lastVisible,
        ...extra,
      })
      .then(applyStatePayload)
      .catch(() => {});
  }

  function stopLeaseTimer() {
    if (leaseTimer !== null) {
      clearInterval(leaseTimer);
      leaseTimer = null;
    }
  }

  function syncVisibility(forceReport = false) {
    const vis = computePanelVisible();
    if (!forceReport && vis === lastVisible) return;
    lastVisible = vis;
    if (vis) {
      stopLeaseTimer();
      void fetchState();
      leaseTimer = setInterval(() => {
        if (!computePanelVisible()) {
          syncVisibility(true);
          return;
        }
        window.orca?.plugin
          ?.request('workflowRelay.setVisibility', { panelInstanceId, visible: true })
          .then((res) => {
            if (typeof res?.streamGeneration === 'number' && res.streamGeneration > uiState.streamGeneration) {
              uiState.streamGeneration = res.streamGeneration;
              uiState.tail = null;
              uiState.autoScrollLocked = true;
              updateStreamInPlace();
            }
          })
          .catch(() => {});
      }, LEASE_RENEW_MS);
    } else {
      stopLeaseTimer();
      window.orca?.plugin
        ?.request('workflowRelay.setVisibility', { panelInstanceId, visible: false })
        .catch(() => {});
    }
  }

  btnInstance.addEventListener('click', (ev) => {
    ev.stopPropagation();
    openInstanceDropdown();
  });
  btnRefresh.addEventListener('click', () => {
    showNotice('');
    void fetchState({ forceRefresh: true });
  });

  ddPortal.addEventListener('click', (ev) => {
    const optBtn = ev.target.closest?.('button[data-dd-idx]');
    if (!optBtn || !ddActive) return;
    const item = ddActive.items[Number(optBtn.dataset.ddIdx)];
    closeDropdown();
    if (item) selectInstanceValue(item.value);
  });

  document.addEventListener('keydown', (ev) => {
    if (!ddActive) return;
    const len = ddActive.items.length;
    if (ev.key === 'Escape') {
      ev.preventDefault();
      closeDropdown();
      return;
    }
    if (ev.key === 'Tab') {
      closeDropdown();
      return;
    }
    if (len === 0) return;
    if (ev.key === 'ArrowDown') {
      ev.preventDefault();
      ddActive.activeIndex = (ddActive.activeIndex + 1) % len;
      renderDropdownOptions();
    } else if (ev.key === 'ArrowUp') {
      ev.preventDefault();
      ddActive.activeIndex = (ddActive.activeIndex - 1 + len) % len;
      renderDropdownOptions();
    } else if (ev.key === 'Home') {
      ev.preventDefault();
      ddActive.activeIndex = 0;
      renderDropdownOptions();
    } else if (ev.key === 'End') {
      ev.preventDefault();
      ddActive.activeIndex = len - 1;
      renderDropdownOptions();
    } else if (ev.key === 'Enter' || ev.key === ' ') {
      ev.preventDefault();
      const item = ddActive.items[ddActive.activeIndex];
      closeDropdown();
      if (item) selectInstanceValue(item.value);
    }
  });

  document.addEventListener('click', (ev) => {
    if (ddActive && !ev.target.closest?.('#dd-portal') && !ev.target.closest?.('#btn-instance')) {
      closeDropdown();
    }
  });

  appEl.addEventListener('click', (ev) => {
    const btn = ev.target.closest?.('button[data-action]');
    if (!btn) return;
    const action = btn.dataset.action;
    if (action === 'toggle-node') {
      const nodeId = btn.dataset.nodeId;
      const nodes = uiState.snapshot?.activeWorkflow?.nodes || [];
      const node = nodes.find((n) => n.nodeId === nodeId);
      if (!node) return;
      const nextExpanded = !isNodeExpanded(node, uiState.nodeExpansionOverrides);
      uiState.nodeExpansionOverrides[nodeId] = nextExpanded;
      renderAll();
      window.orca?.plugin
        ?.request('workflowRelay.setNodeExpanded', { nodeId, expanded: nextExpanded })
        .catch(() => {});
      return;
    }
    if (action === 'scroll-bottom') {
      uiState.autoScrollLocked = true;
      const box = $('stream-box');
      if (box) box.scrollTop = box.scrollHeight || 0;
      syncScrollButton();
      return;
    }
    if (action === 'open-session') {
      const nodeId = btn.dataset.nodeId;
      showNotice('');
      window.orca?.plugin
        ?.request('workflowRelay.openSession', {
          contextEpoch: uiState.contextEpoch,
          selectedKey: uiState.snapshot?.selectedKey || null,
          nodeId,
        })
        .then((res) => {
          if (!res?.ok) showNotice(`无法打开目标会话（${res?.errorCode || 'host_rejected'}）`);
        })
        .catch(() => showNotice('无法打开目标会话'));
    }
  });

  if (typeof ResizeObserver === 'function') {
    const ro = new ResizeObserver(() => syncVisibility(false));
    ro.observe(document.documentElement);
  }
  document.addEventListener('visibilitychange', () => syncVisibility(false));
  window.addEventListener('resize', closeDropdown);
  window.addEventListener('pagehide', () => {
    lastVisible = false;
    stopLeaseTimer();
    window.orca?.plugin
      ?.request('workflowRelay.setVisibility', { panelInstanceId, visible: false })
      .catch(() => {});
  });

  window.orca?.on?.('theme', (t) => document.documentElement.classList.toggle('light', t?.colorScheme === 'light'));
  if (window.orca?.plugin) {
    window.orca.plugin.on('workflowRelay.snapshot', applyStatePayload);
    window.orca.plugin.on('workflowRelay.tail', applyTailMessage);
  }
  syncVisibility(true);
