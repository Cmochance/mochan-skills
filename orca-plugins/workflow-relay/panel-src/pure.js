  const DD_GAP = 2, VIEWPORT_PAD = 6, AUTO_SCROLL_THRESHOLD_PX = 24;
  const AUTO_KEY = '__auto__';

  function escapeHtml(raw) {
    return String(raw ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function formatDurationMs(ms) {
    if (typeof ms !== 'number' || !Number.isFinite(ms) || ms < 0) return '';
    if (ms < 1000) return `${Math.round(ms)}ms`;
    const secs = Math.round(ms / 1000);
    if (secs < 60) return `${secs}s`;
    const mins = Math.floor(secs / 60);
    const remS = secs % 60;
    if (mins < 60) return `${mins}m${remS > 0 ? ` ${remS}s` : ''}`;
    const hrs = Math.floor(mins / 60);
    const remM = mins % 60;
    return `${hrs}h${remM > 0 ? ` ${remM}m` : ''}`;
  }

  function computeDropdownPosition(triggerRect, menuWidth, menuHeight, viewportW, viewportH, bounds = {}) {
    const pad = VIEWPORT_PAD, gap = DD_GAP;
    const minX = Math.max(pad, bounds.left ?? pad);
    const maxX = Math.min(viewportW - pad, bounds.right ?? viewportW - pad);
    const maxW = Math.max(0, maxX - minX);
    const width = Math.min(Math.max(menuWidth, triggerRect.width || 0), maxW);
    const left = Math.max(minX, Math.min(triggerRect.left, maxX - width));
    const spaceBelow = Math.max(0, viewportH - triggerRect.bottom - gap - pad);
    const spaceAbove = Math.max(0, triggerRect.top - gap - pad);
    if (menuHeight <= spaceBelow || spaceBelow >= spaceAbove) {
      const height = Math.min(menuHeight, spaceBelow);
      return { placement: 'bottom', top: triggerRect.bottom + gap, left, width, height, maxHeight: spaceBelow };
    }
    const height = Math.min(menuHeight, spaceAbove);
    return {
      placement: 'top',
      bottom: viewportH - triggerRect.top + gap,
      top: Math.max(pad, triggerRect.top - gap - height),
      left,
      width,
      height,
      maxHeight: spaceAbove,
    };
  }

  function isNodeExpanded(node, overrides) {
    if (!node) return false;
    if (overrides && Object.hasOwn(overrides, node.nodeId)) {
      return Boolean(overrides[node.nodeId]);
    }
    return Boolean(node.defaultExpanded);
  }

  function computeAutoScrollState(el) {
    if (!el) return true;
    const dist = (el.scrollHeight || 0) - (el.scrollTop || 0) - (el.clientHeight || 0);
    return dist <= AUTO_SCROLL_THRESHOLD_PX;
  }

  function statusLabel(status) {
    switch (status) {
      case 'active': return '进行中';
      case 'waiting_human': return '待处理';
      case 'completed': return '已完成';
      case 'canceled': return '已取消';
      case 'unconfirmed': return '未确认';
      default: return status || '--';
    }
  }

  function buildInstanceOptions(snapshot) {
    const opts = [{ value: AUTO_KEY, label: '跟随当前主窗口（自动）', sub: '' }];
    const list = Array.isArray(snapshot?.instances) ? snapshot.instances : [];
    for (const inst of list) {
      opts.push({
        value: inst.key,
        label: `${inst.issue} · ${inst.projectSlug}`,
        sub: `${statusLabel(inst.status)} (${inst.hopCount})`,
      });
    }
    return opts;
  }

  function toneDotClass(tone) {
    if (tone === 'success' || tone === 'accent' || tone === 'warning' || tone === 'danger') return tone;
    return 'neutral';
  }

  function mainFocusPrompt(node) {
    if (node.state === 'alert') return `⚠ ${node.title}：请在主会话排查并处理阻塞`;
    if (node.badgeText === '待确认合并') return '⏸ PR 检查已全绿，等待你在主窗口确认合并';
    if (node.badgeText === '验收中') return '⏸ 升级安装已完成，等待线上真机验收确认';
    if (node.badgeText === '待派编码') return '⏸ 方案已定稿，等待你在主窗口拍板并派发编码';
    if (node.state === 'waiting_human') return '⏸ 等待你在主窗口拍板取舍';
    return '⟳ 主会话正在执行工作流操作';
  }

  function renderStreamInnerHtml(tail) {
    if (!tail) return '<div class="stream-empty">正在连接后台会话实时流…</div>';
    if (tail.awaitingNewTurn) {
      return '<div class="stream-empty">已投递新跳指令，等待助手开启本轮回合…</div>';
    }
    const blocks = Array.isArray(tail.streamBlocks) ? tail.streamBlocks : [];
    if (blocks.length === 0) {
      return tail.working
        ? '<div class="stream-empty">助手正在思考并准备首段输出…</div>'
        : '<div class="stream-empty">暂无最新文本输出</div>';
    }
    return blocks
      .map((b) => {
        const cls = b.role === 'reasoning' ? ' reasoning' : b.kind === 'status' ? ' status' : '';
        const roleTag = b.role === 'reasoning' ? '思考' : b.kind === 'status' ? '状态' : '输出';
        return `<div class="stream-blk${cls}"><span class="stream-role">${roleTag}</span><div>${escapeHtml(b.text)}</div></div>`;
      })
      .join('');
  }

  function renderToolPillsHtml(tail) {
    const pills = Array.isArray(tail?.toolPills) ? tail.toolPills : [];
    if (pills.length === 0) return '';
    const inner = pills
      .map((p) => {
        const dcls = p.state === 'running' ? ' running' : p.state === 'failed' ? ' failed' : '';
        const dur = typeof p.durationMs === 'number' ? ` ${formatDurationMs(p.durationMs)}` : '';
        const txt = p.summary ? `${p.name}: ${p.summary}` : p.name;
        return `<span class="pill"><span class="pill-dot${dcls}"></span><span class="pill-txt">${escapeHtml(txt)}</span>${dur ? `<span>${escapeHtml(dur)}</span>` : ''}</span>`;
      })
      .join('');
    return `<div class="pill-row">${inner}</div>`;
  }

  function renderNodeBodyHtml(node, isStreamNode, tail, autoScrollLocked) {
    const parts = [];
    const isActiveMain = node.kind === 'main_session' && (node.state === 'waiting_human' || node.state === 'alert');
    if (isActiveMain) {
      const ccls = node.state === 'alert' ? ' danger' : node.badgeTone === 'accent' ? ' accent' : '';
      parts.push(`<div class="main-callout${ccls}">${escapeHtml(mainFocusPrompt(node))}</div>`);
    }
    if (isStreamNode) {
      parts.push(renderToolPillsHtml(tail));
      parts.push(
        `<div class="stream-wrap"><div id="stream-box" class="stream-box">${renderStreamInnerHtml(tail)}</div>` +
          `<button id="btn-scroll-bottom" class="sm primary scroll-btn"${autoScrollLocked ? ' hidden' : ''} type="button" data-action="scroll-bottom">↓ 回到底部</button>` +
          '</div>',
      );
    } else if (Array.isArray(node.summaryBullets) && node.summaryBullets.length > 0) {
      const lis = node.summaryBullets.slice(0, 6).map((b) => `<li>${escapeHtml(b)}</li>`).join('');
      parts.push(`<ul class="bullets">${lis}</ul>`);
    }
    if (node.jumpTarget) {
      const btnCls = isActiveMain ? 'sm primary' : 'sm';
      parts.push(
        `<div class="node-actions"><button class="${btnCls}" type="button" data-action="open-session" data-node-id="${escapeHtml(node.nodeId)}">${escapeHtml(node.jumpTarget.buttonLabel || '打开会话')}</button></div>`,
      );
    }
    return `<div class="node-body">${parts.join('')}</div>`;
  }

  function renderTerminalStrip(status) {
    if (status === 'completed') return '<div class="terminal-strip completed">✓ 工作流已完成归档</div>';
    if (status === 'canceled') return '<div class="terminal-strip">工作流已取消/搁置</div>';
    if (status === 'unconfirmed') return '<div class="terminal-strip unconfirmed">⚠ 工作流清理前存在未确认投递</div>';
    return '';
  }

  function renderTimelineHtml(state) {
    const snap = state?.snapshot;
    if (!snap) {
      return '<div class="empty-box" data-state="loading"><strong>正在加载工作流接力状态…</strong></div>';
    }
    const wf = snap.activeWorkflow;
    if (!wf) {
      return '<div class="empty-box" data-state="empty"><strong>当前窗口暂无关联工作流</strong><div>切换到进行中的项目工作区，或从上方下拉框选择历史工作流实例。</div></div>';
    }
    const streamNodeId = wf.activeStreamTarget?.nodeId || null;
    const nodes = Array.isArray(wf.nodes) ? wf.nodes : [];
    const branchHtml = wf.branch ? `<span class="wf-branch">${escapeHtml(wf.branch)}</span>` : '';
    const cards = nodes
      .map((node) => {
        const expanded = isNodeExpanded(node, state?.nodeExpansionOverrides);
        const isStreamNode = streamNodeId !== null && node.nodeId === streamNodeId;
        const isActiveMain = node.kind === 'main_session' && (node.state === 'waiting_human' || node.state === 'alert');
        const cardCls =
          node.state === 'alert'
            ? ' alert-node'
            : isStreamNode
              ? ' active-bot'
              : isActiveMain
                ? ' main-focus'
                : '';
        const dotCls = toneDotClass(node.badgeTone);
        const durTxt = formatDurationMs(node.durationMs);
        const bodyHtml = expanded ? renderNodeBodyHtml(node, isStreamNode, state?.tail, state?.autoScrollLocked !== false) : '';
        return (
          `<div class="node${cardCls}" data-node-id="${escapeHtml(node.nodeId)}">` +
          `<span class="node-dot ${dotCls}"></span>` +
          `<button class="node-head" type="button" data-action="toggle-node" data-node-id="${escapeHtml(node.nodeId)}" aria-expanded="${expanded ? 'true' : 'false'}">` +
          `<span class="step-num">#${node.stepNumber}</span>` +
          `<span class="node-titles"><span class="node-title">${escapeHtml(node.title)}</span>` +
          (node.subtitle ? `<span class="node-sub">${escapeHtml(node.subtitle)}</span>` : '') +
          '</span>' +
          `<span class="badge ${dotCls}">${escapeHtml(node.badgeText)}</span>` +
          (durTxt ? `<span class="dur">${escapeHtml(durTxt)}</span>` : '') +
          '</button>' +
          bodyHtml +
          '</div>'
        );
      })
      .join('');
    return (
      `<div class="wf-meta"><span class="wf-meta-id">${escapeHtml(wf.issue)} · ${escapeHtml(wf.projectSlug)}</span>${branchHtml}</div>` +
      `<div class="timeline">${cards}</div>` +
      renderTerminalStrip(wf.overallStatus)
    );
  }
