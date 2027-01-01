  const LEASE_RENEW_MS = 3000;
  const exportsObj = {
    escapeHtml,
    formatDurationMs,
    computeDropdownPosition,
    isNodeExpanded,
    computeAutoScrollState,
    buildInstanceOptions,
    renderStreamInnerHtml,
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
    const box = document.getElementById('stream-box');
    if (!box) return;
    if (uiState.autoScrollLocked) {
      box.scrollTop = box.scrollHeight || 0;
    }
    box.addEventListener('scroll', () => {
      const nextLocked = computeAutoScrollState(box);
      if (nextLocked !== uiState.autoScrollLocked) {
        uiState.autoScrollLocked = nextLocked;
        renderAll();
      }
    });
  }

  function renderAll() {
    closeDropdown();
    updateHeader();
    appEl.innerHTML = renderTimelineHtml(uiState);
    bindStreamScroll();
  }

  function closeDropdown() {
    if (!ddActive) return;
    btnInstance?.setAttribute?.('aria-expanded', 'false');
    btnInstance?.removeAttribute?.('aria-controls');
    ddPortal.classList.remove('open');
    ddPortal.innerHTML = '';
    ddActive = null;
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
    if (typeof msg.contextEpoch === 'number' && msg.contextEpoch < uiState.contextEpoch) return;
    if (msg.contextEpoch === uiState.contextEpoch && typeof msg.snapshotSeq === 'number' && msg.snapshotSeq < uiState.snapshotSeq) {
      return;
    }
    const prevNodeId = uiState.snapshot?.activeWorkflow?.activeStreamTarget?.nodeId || null;
    const nextNodeId = msg.snapshot?.activeWorkflow?.activeStreamTarget?.nodeId || null;
    uiState.contextEpoch = msg.contextEpoch ?? uiState.contextEpoch;
    uiState.snapshotSeq = msg.snapshotSeq ?? uiState.snapshotSeq;
    if (typeof msg.streamGeneration === 'number') {
      if (msg.streamGeneration !== uiState.streamGeneration) {
        uiState.tail = null;
        uiState.autoScrollLocked = true;
      }
      uiState.streamGeneration = msg.streamGeneration;
    }
    if (prevNodeId !== nextNodeId) {
      uiState.autoScrollLocked = true;
    }
    if (msg.snapshot !== undefined) uiState.snapshot = msg.snapshot;
    if (msg.tail !== undefined) uiState.tail = msg.tail;
    if (msg.nodeExpansionOverrides && typeof msg.nodeExpansionOverrides === 'object') {
      uiState.nodeExpansionOverrides = { ...msg.nodeExpansionOverrides };
    }
    if (msg.explicitSelectedKey !== undefined) {
      uiState.explicitSelectedKey = msg.explicitSelectedKey;
    }
    renderAll();
  }

  function applyTailMessage(msg) {
    if (!msg || typeof msg.streamGeneration !== 'number') return;
    if (msg.streamGeneration !== uiState.streamGeneration) return;
    if (msg.tail?.mode === 'unchanged') return;
    uiState.tail = msg.tail || null;
    renderAll();
  }

  function computePanelVisible() {
    const docEl = document.documentElement;
    return (
      document.visibilityState === 'visible' &&
      (docEl?.clientWidth || 0) > 0 &&
      (docEl?.clientHeight || 0) > 0
    );
  }

  function fetchState() {
    return window.orca?.plugin
      ?.request('workflowRelay.getState', {
        panelInstanceId,
        selectedKey: uiState.explicitSelectedKey,
        visible: lastVisible,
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
    void fetchState();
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
      renderAll();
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
