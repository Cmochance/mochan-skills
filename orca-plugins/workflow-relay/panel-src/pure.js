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

  function baseDotColor(node) {
    if (['green', 'blue', 'orange', 'red', 'neutral'].includes(node?.statusColor)) {
      return node.statusColor;
    }
    if (node?.state === 'completed') return 'green';
    if (node?.state === 'alert') return 'red';
    if (node?.state === 'waiting_human' || node?.state === 'unconfirmed') return 'orange';
    if (node?.state === 'in_progress' || node?.state === 'delivering') return 'blue';
    return 'neutral';
  }

  function resolveNodeVisualState(node, isStreamNode, tail) {
    const isMainWorking =
      Boolean(isStreamNode) &&
      node?.kind === 'main_session' &&
      node?.state !== 'alert' &&
      Boolean(tail && !tail.awaitingNewTurn && tail.working === true);
    const dotColor = node?.state === 'alert' ? 'red' : isMainWorking ? 'blue' : baseDotColor(node);
    const cardClass =
      node?.state === 'alert'
        ? 'alert-node'
        : isStreamNode && (node?.kind !== 'main_session' || isMainWorking)
          ? 'active-bot'
          : node?.kind === 'main_session' && node?.state === 'waiting_human'
            ? 'main-focus'
            : '';
    return { isMainWorking, dotColor, cardClass };
  }

  function mainFocusPrompt(node) {
    if (node.state === 'alert') return `⚠ ${node.title}：请在主会话排查并处理阻塞`;
    if (node.title?.includes('确认合并')) return '⏸ PR 检查已就绪，等待你在主窗口确认合并';
    if (node.title?.includes('线上真机验收')) return '⏸ 升级安装已完成，等待线上真机验收确认';
    if (node.title?.includes('方案确认')) return '⏸ 方案已定稿，等待你在主窗口拍板并派发编码';
    if (node.state === 'waiting_human') return '⏸ 等待你在主窗口拍板与确认';
    return '⟳ 主会话正在执行工作流操作';
  }

  function renderDiffPillHtml(diffStats) {
    if (!diffStats || !diffStats.category) return '';
    const partial = Boolean(diffStats.partial);
    const tipAttr = diffStats.breakdownTooltip ? ` title="${escapeHtml(diffStats.breakdownTooltip)}"` : '';
    const add = Number(diffStats.addedLines) || 0;
    const del = Number(diffStats.deletedLines) || 0;
    return (
      `<span class="diff-pill${partial ? ' is-partial' : ''}"${tipAttr}>` +
      `<span class="diff-cat">${escapeHtml(diffStats.category)}</span>` +
      `<span class="diff-sep">·</span>` +
      `<span class="diff-add">+${add}</span>` +
      `<span class="diff-sep">·</span>` +
      `<span class="diff-del">-${del}${partial ? '~' : ''}</span>` +
      '</span>'
    );
  }

  function getRealNodeRounds(node) {
    if (!Array.isArray(node?.progressRounds)) return [];
    return node.progressRounds.filter(
      (r) => r && typeof r.text === 'string' && r.text.trim() && !String(r.id || '').startsWith('fallback:'),
    );
  }

  function getNodeFallbackRounds(node) {
    const real = getRealNodeRounds(node);
    if (real.length > 0) return real;
    if (typeof node?.conclusion === 'string' && node.conclusion.trim()) {
      return [{ id: 'c', text: node.conclusion.trim(), toolSummary: null, isLatest: true }];
    }
    if (Array.isArray(node?.summaryBullets) && node.summaryBullets.length > 0) {
      return [{ id: 'b', text: node.summaryBullets.join('\n\n'), toolSummary: null, isLatest: true }];
    }
    return [];
  }

  function extractTailRounds(tail) {
    if (Array.isArray(tail?.progressRounds) && tail.progressRounds.length > 0) {
      return tail.progressRounds;
    }
    const blocks = Array.isArray(tail?.streamBlocks) ? tail.streamBlocks : [];
    const safe = blocks.filter((b) => b && b.role !== 'reasoning' && b.role !== 'user' && String(b.text || '').trim());
    return safe.map((b, i) => ({
      id: b.id || String(i),
      text: String(b.text),
      toolSummary: null,
      isLatest: i === safe.length - 1,
    }));
  }

  function shouldHideStreamWrap(node, tail) {
    if (node?.kind !== 'main_session') return false;
    const hasLive = Boolean(
      tail && !tail.awaitingNewTurn && (tail.working === true || extractTailRounds(tail).length > 0),
    );
    const hasNodeRounds = getRealNodeRounds(node).length > 0;
    return !(hasLive || hasNodeRounds);
  }

  function renderRoundsListHtml(rounds) {
    return rounds
      .map((r, idx) => {
        const isLatest = r.isLatest === true || idx === rounds.length - 1;
        const meta = r.toolSummary ? `<div class="round-meta">${escapeHtml(r.toolSummary)}</div>` : '';
        return `<div class="round-item${isLatest ? ' latest' : ''}"><div class="round-text">${escapeHtml(r.text)}</div>${meta}</div>`;
      })
      .join('');
  }

  function renderStreamInnerHtml(tail, node) {
    const preReal = getRealNodeRounds(node);
    if (!tail) {
      if (preReal.length > 0) return renderRoundsListHtml(preReal);
      return '<div class="stream-empty">正在连接后台会话实时流…</div>';
    }
    if (tail.awaitingNewTurn) {
      if (node?.kind === 'main_session') {
        if (preReal.length > 0) return renderRoundsListHtml(preReal);
        return '<div class="stream-empty">等待主会话开启新回合…</div>';
      }
      return '<div class="stream-empty">已投递新跳指令，等待助手开启本轮回合…</div>';
    }
    const rounds = extractTailRounds(tail);
    if (rounds.length === 0) {
      if (!tail.working && preReal.length > 0) return renderRoundsListHtml(preReal);
      return tail.working
        ? '<div class="stream-empty">助手正在分析并整理进展…</div>'
        : '<div class="stream-empty">暂无最新结论输出</div>';
    }
    return renderRoundsListHtml(rounds);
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
    const vis = resolveNodeVisualState(node, isStreamNode, tail);
    if (isStreamNode) {
      const hideWrap = shouldHideStreamWrap(node, tail);
      if (node.kind === 'main_session') {
        const ccls = node.state === 'alert' ? ' danger' : '';
        parts.push(`<div id="stream-main-callout" class="main-callout${ccls}"${vis.isMainWorking ? ' hidden' : ''}>${escapeHtml(mainFocusPrompt(node))}</div>`);
        const nid = String(node.nodeId || '');
        const suppressFallbackConcl =
          getRealNodeRounds(node).length === 0 && (nid.startsWith('main:pause:') || nid === 'main:post_review');
        const fallbackRounds = suppressFallbackConcl ? [] : getNodeFallbackRounds(node);
        const conclInner = fallbackRounds.length > 0 ? renderRoundsListHtml(fallbackRounds) : '';
        parts.push(`<div id="stream-main-conclusion" class="stream-box completed-rounds-box" data-bottom-pin="1"${!hideWrap || !conclInner ? ' hidden' : ''}>${conclInner}</div>`);
      }
      parts.push(hideWrap ? '' : renderToolPillsHtml(tail));
      parts.push(
        `<div id="stream-wrap" class="stream-wrap"${hideWrap ? ' hidden' : ''}><div id="stream-box" class="stream-box">${renderStreamInnerHtml(tail, node)}</div>` +
          `<button id="btn-scroll-bottom" class="sm primary scroll-btn"${autoScrollLocked ? ' hidden' : ''} type="button" data-action="scroll-bottom">↓ 回到底部</button>` +
          '</div>',
      );
    } else {
      if (node.kind === 'main_session' && (node.state === 'waiting_human' || node.state === 'alert')) {
        const ccls = node.state === 'alert' ? ' danger' : '';
        parts.push(`<div class="main-callout${ccls}">${escapeHtml(mainFocusPrompt(node))}</div>`);
      }
      const rounds = getNodeFallbackRounds(node);
      if (rounds.length > 0) {
        parts.push(`<div class="stream-box completed-rounds-box" data-bottom-pin="1">${renderRoundsListHtml(rounds)}</div>`);
      }
    }
    if (node.jumpTarget) {
      const btnCls = node.kind === 'main_session' && (node.state === 'waiting_human' || node.state === 'alert') ? 'sm primary' : 'sm';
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
        const vis = resolveNodeVisualState(node, isStreamNode, state?.tail);
        const durTxt = formatDurationMs(node.durationMs);
        const timeTxt = durTxt || (node.state === 'in_progress' || node.state === 'delivering' ? '进行中' : '待处理');
        const diffHtml = renderDiffPillHtml(node.diffStats) || '<span class="diff-empty">无文件改动</span>';
        const bodyHtml = expanded ? renderNodeBodyHtml(node, isStreamNode, state?.tail, state?.autoScrollLocked !== false) : '';
        const dotRing = node.isCurrent ? '<span class="node-dot-ring"></span>' : '';
        return (
          `<div${isStreamNode ? ' id="stream-node-card"' : ''} class="node${vis.cardClass ? ` ${vis.cardClass}` : ''}" data-node-id="${escapeHtml(node.nodeId)}">` +
          `<span${isStreamNode ? ' id="stream-node-dot"' : ''} class="node-dot dot-${vis.dotColor}${node.isCurrent ? ' is-current' : ''}">${dotRing}<span class="node-dot-core"></span></span>` +
          `<button class="node-head" type="button" data-action="toggle-node" data-node-id="${escapeHtml(node.nodeId)}" aria-expanded="${expanded ? 'true' : 'false'}">` +
          `<span class="step-num">#${node.stepNumber}</span>` +
          '<span class="node-main">' +
          `<span class="node-title" title="${escapeHtml(node.title)}">${escapeHtml(node.title)}</span>` +
          `<span class="node-meta">${diffHtml}<span class="dur">${escapeHtml(timeTxt)}</span></span>` +
          '</span>' +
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
