//! Compile-time JXA snippets spliced into `SAFARI_JXA_DISPATCH_SCRIPT` for project-level
//! pinned Tasks thread discovery, positive Tasks mode verification, and best-effort rename/pin.

macro_rules! safari_project_jxa_js {
    () => {
        r##"
function normalizeProjectThreadTitle(raw) {
  return String(raw || "")
    .replace(/\uFEFF/g, "")
    .replace(/\s+/g, " ")
    .trim()
    .toLowerCase();
}

function ensureSafariSidebarExpanded(t) {
  const readyCheckJs = `(() => {
    ${hasHttpsHost.toString()} ${extractAppSlug.toString()}
    const hasValidSlugLink = (root) => {
      if (!root) return false;
      for (const a of Array.from(root.querySelectorAll('a[href*="/app/"]'))) {
        const href = (a.getAttribute('href') || '').trim();
        if (!href) continue;
        try {
          if (extractAppSlug(new URL(href, document.baseURI || location.origin).href)) return true;
        } catch (_) {}
      }
      return false;
    };
    const spinnerVisible = () => Array.from(document.querySelectorAll('[data-test-id="loading-content-spinner"]')).some(el => {
      try { return el.getClientRects && el.getClientRects().length > 0; } catch (_) { return true; }
    });
    const convRoots = Array.from(document.querySelectorAll('conversations-list, [data-test-id="all-conversations"]'));
    if (convRoots.some(r => hasValidSlugLink(r))) return true;
    if (convRoots.some(r => {
      try { return r.getBoundingClientRect && r.getBoundingClientRect().width > 80; } catch (_) { return false; }
    }) && !spinnerVisible()) return true;
    const navRoots = Array.from(document.querySelectorAll('side-navigation-v2, bard-sidenav, mat-sidenav, nav, [role="navigation"]'));
    return navRoots.some(r => hasValidSlugLink(r)) && !spinnerVisible();
  })()`;

  const alreadyReady = t.execute({ javascript: readyCheckJs });
  if (alreadyReady === true || alreadyReady === "true") return;

  t.execute({
    javascript: `(() => {
      if (document.querySelector('button[aria-label="关闭边栏"][aria-expanded="true"]')) return;
      const sel = '[data-test-id="side-nav-menu-button"], button[aria-label*="主菜单"], button[aria-label*="Main menu" i], button[aria-label*="打开边栏"]:not([data-test-id*="sparkle" i]):not(.side-nav-sparkle-button)';
      const candidates = Array.from(document.querySelectorAll(sel));
      const tg = candidates.find(el => {
        const dt = (el.getAttribute('data-test-id') || '').toLowerCase();
        const cls = (el.getAttribute('class') || '');
        if (dt.includes('sparkle') || cls.includes('side-nav-sparkle-button')) return false;
        return el.getAttribute('aria-expanded') !== 'true';
      });
      if (tg) tg.click();
    })()`
  });
  for (let w = 0; w < 15; w++) {
    const ok = t.execute({ javascript: readyCheckJs });
    if (ok === true || ok === "true") break;
    delay(0.2);
  }
}

function buildOpenSafariRowMenuJs(slug) {
  return `(() => {
    ${hasHttpsHost.toString()} ${extractAppSlug.toString()}
    const wantSlug = ${JSON.stringify(String(slug || "").toLowerCase())};
    const matchLink = (list) => list.find(a => {
      try { return extractAppSlug(new URL(a.getAttribute('href') || '', document.baseURI || location.origin).href) === wantSlug; } catch (_) { return false; }
    });
    const convRoots = Array.from(document.querySelectorAll('conversations-list, [data-test-id="all-conversations"]'));
    let hit = null;
    for (const root of convRoots) {
      hit = matchLink(Array.from(root.querySelectorAll('a[href*="/app/"]')));
      if (hit) break;
    }
    if (!hit) {
      hit = matchLink(Array.from(document.querySelectorAll('a[href*="/app/"]')));
    }
    if (!hit) return "no_link";
    const dispatchHover = (el) => {
      if (!el || typeof el.dispatchEvent !== 'function') return;
      if (typeof MouseEvent === 'function') {
        el.dispatchEvent(new MouseEvent('mouseenter', { bubbles: true }));
        el.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
      }
      if (typeof PointerEvent === 'function') {
        el.dispatchEvent(new PointerEvent('pointerenter', { bubbles: true }));
      }
    };
    dispatchHover(hit);
    const moreSel = 'button[aria-label*="更多选项"], button[aria-label*="More options" i], button.mat-mdc-menu-trigger';
    const tryRow = (r) => {
      if (!r || r.querySelectorAll('a[href*="/app/"]').length > 1) return false;
      dispatchHover(r);
      const btn = r.querySelector(moreSel);
      if (btn) { btn.click(); return true; }
      return false;
    };
    const directRow = hit.closest ? hit.closest('gem-nav-list-item, [data-test-id="conversation"]') : null;
    if (directRow && tryRow(directRow)) return "opened";
    let r = hit.parentElement;
    for (let i = 0; i < 5 && r; i++) {
      if (r.querySelectorAll('a[href*="/app/"]').length > 1) break;
      if (tryRow(r)) return "opened";
      r = r.parentElement;
    }
    return "no_btn";
  })()`;
}

function arRunFindProjectThread(t, projectName) {
  ensureSafariSidebarExpanded(t);
  const raw = t.execute({
    javascript: `(() => { /*__arFindProjectThread*/
      ${hasHttpsHost.toString()} ${extractAppSlug.toString()} ${normalizeProjectThreadTitle.toString()}
      const wantTitle = normalizeProjectThreadTitle(${JSON.stringify(projectName)});
      const resolveConversationRoots = () => {
        const primary = Array.from(document.querySelectorAll('conversations-list, [data-test-id="all-conversations"]'));
        if (primary.length > 0) return primary;
        return Array.from(document.querySelectorAll('side-navigation-v2, bard-sidenav, mat-sidenav, nav, [role="navigation"]'));
      };
      const roots = resolveConversationRoots();
      if (roots.length === 0) {
        return JSON.stringify({ ok: false, error_code: "WEB_PROJECT_THREAD_NOT_FOUND", error: "sidebar_unverified" });
      }
      const EXCLUDE = 'user-query, model-response, [role="dialog"], mat-dialog-container, [data-test-id*="notebook" i], [data-test-id*="project-list" i], notebook-list';
      const bySlug = new Map();
      for (const root of roots) {
        for (const a of Array.from(root.querySelectorAll('a[href*="/app/"]'))) {
          if (a.closest(EXCLUDE)) continue;
          const href = (a.getAttribute('href') || '').trim();
          let full = "";
          try { full = new URL(href, document.baseURI || location.origin).href; } catch (_) {}
          const slug = extractAppSlug(full);
          if (!slug) continue;
          const txt = normalizeProjectThreadTitle(a.innerText || a.getAttribute('aria-label') || '');
          if (!bySlug.has(slug) || (txt && txt.length > (bySlug.get(slug).title || '').length)) {
            bySlug.set(slug, { slug, url: full, title: txt });
          }
        }
      }
      const hits = [];
      for (const entry of bySlug.values()) {
        if (entry.title === wantTitle) hits.push(entry);
      }
      if (hits.length > 1) {
        return JSON.stringify({
          ok: false,
          error_code: "WEB_PROJECT_THREAD_AMBIGUOUS",
          error: "duplicate_project_thread_slugs:" + hits.map(h => h.slug).join(",")
        });
      }
      if (hits.length === 1) {
        return JSON.stringify({ ok: true, found: true, slug: hits[0].slug, url: hits[0].url, sidebarVerified: true });
      }
      return JSON.stringify({ ok: true, found: false, sidebarVerified: true });
    })()`
  });
  return String(raw || '{"ok":false,"error_code":"WEB_PROJECT_THREAD_NOT_FOUND","error":"sidebar_unverified"}');
}

function arRunVerifyTasksMode(t, slug) {
  const directRaw = t.execute({
    javascript: `(() => { /*__arVerifyTasksMode*/
      const btns = Array.from(document.querySelectorAll('button, [role="tab"], [role="radio"]'));
      let chatActive = false, tasksActive = false;
      for (const b of btns) {
        const txt = (b.innerText || '').trim(), aria = (b.getAttribute('aria-label') || '').trim();
        if (txt.includes('临时') || aria.includes('临时') || /temporary/i.test(txt + aria)) continue;
        const active = b.getAttribute('aria-pressed') === 'true' || b.getAttribute('aria-selected') === 'true' || b.getAttribute('aria-checked') === 'true';
        if (!active) continue;
        if (txt === '对话' || /^chat$/i.test(txt)) chatActive = true;
        if (txt === '任务' || /^tasks?$/i.test(txt)) tasksActive = true;
      }
      if (chatActive && !tasksActive) {
        return JSON.stringify({ ok: false, error_code: "WEB_PROJECT_THREAD_MODE_MISMATCH", error: "chat_mode_active" });
      }
      if (tasksActive) {
        return JSON.stringify({ ok: true, isTasks: true, proof: "mode_bar_tasks_active" });
      }
      const ed = document.querySelector('[contenteditable="true"], rich-textarea, textarea');
      const ph = ed ? ((ed.getAttribute('aria-label') || '') + ' ' + (ed.getAttribute('data-placeholder') || '') + ' ' + (ed.getAttribute('placeholder') || '')) : '';
      if (/描述任务|describe a task/i.test(ph)) {
        return JSON.stringify({ ok: true, isTasks: true, proof: "composer_task_placeholder" });
      }
      return JSON.stringify({ ok: false, needSidebarCheck: true });
    })()`
  });
  let direct = { ok: false, needSidebarCheck: false };
  try { direct = JSON.parse(String(directRaw || "{}")); } catch (_) {}
  if (direct.ok || direct.error_code) {
    dismissOverlayMenus(t);
    return JSON.stringify(direct);
  }

  ensureSafariSidebarExpanded(t);
  const opened = t.execute({ javascript: buildOpenSafariRowMenuJs(slug) });
  if (opened !== "opened") {
    dismissOverlayMenus(t);
    return JSON.stringify({ ok: false, error_code: "WEB_PROJECT_THREAD_MODE_MISMATCH", error: "tasks_mode_unverified" });
  }
  delay(0.3);
  const menuCheck = JSON.parse(String(t.execute({
    javascript: `JSON.stringify((() => {
      const items = Array.from(document.querySelectorAll('[role="menuitem"], .mat-mdc-menu-panel button'));
      const texts = items.map(e => ((e.innerText || '') + ' ' + (e.getAttribute('aria-label') || '')).trim());
      const hasNb = texts.some(s => /添加至笔记本|添加到笔记本|移至笔记本|add to notebook|move to notebook/i.test(s));
      const hasStd = texts.some(s => /重命名|rename|置顶|固定|pin|删除|delete/i.test(s));
      return { hasNb, hasStd };
    })())`
  }) || '{"hasNb":false,"hasStd":false}'));
  dismissOverlayMenus(t);
  if (menuCheck.hasNb) {
    return JSON.stringify({ ok: false, error_code: "WEB_PROJECT_THREAD_MODE_MISMATCH", error: "chat_notebook_menu_present" });
  }
  if (menuCheck.hasStd) {
    return JSON.stringify({ ok: true, isTasks: true, proof: "sidebar_menu_without_notebook" });
  }
  return JSON.stringify({ ok: false, error_code: "WEB_PROJECT_THREAD_MODE_MISMATCH", error: "tasks_mode_unverified" });
}

function arRunRenameAndPinThread(t, slug, projectTitle) {
  ensureSafariSidebarExpanded(t);
  const openMenu = () => t.execute({ javascript: buildOpenSafariRowMenuJs(slug) });
  let renamed = false, pinned = false;
  if (openMenu() === "opened") {
    delay(0.3);
    const rAct = t.execute({
      javascript: `(() => {
        const it = Array.from(document.querySelectorAll('[role="menuitem"], button')).find(e => /^(重命名|rename)(\\s|$)/i.test((e.innerText || '').trim()));
        if (!it) return "no";
        it.click();
        return "clicked";
      })()`
    });
    if (rAct === "clicked") {
      delay(0.3);
      const saved = t.execute({
        javascript: `(() => {
          const inp = document.querySelector('[role="dialog"] input, mat-dialog-container input');
          if (!inp) return "no";
          inp.focus(); inp.value = ${JSON.stringify(projectTitle)};
          inp.dispatchEvent(new Event('input', { bubbles: true }));
          const okBtn = Array.from(document.querySelectorAll('[role="dialog"] button, mat-dialog-container button')).find(b => /^(重命名|保存|确认|rename|save|ok)$/i.test((b.innerText || '').trim()));
          if (okBtn) { okBtn.click(); return "ok"; }
          return "no_btn";
        })()`
      });
      renamed = saved === "ok";
      delay(0.3);
    }
    dismissOverlayMenus(t);
  }
  if (openMenu() === "opened") {
    delay(0.3);
    const pAct = t.execute({
      javascript: `(() => {
        const it = Array.from(document.querySelectorAll('[role="menuitem"], button')).find(e => /^(置顶|固定|pin)(\\s|$)/i.test((e.innerText || '').trim()));
        if (!it) return "no";
        it.click();
        return "ok";
      })()`
    });
    pinned = pAct === "ok";
    delay(0.25);
    dismissOverlayMenus(t);
  }
  return JSON.stringify({ ok: true, renamed, pinned });
}
"##
    };
}

pub(crate) use safari_project_jxa_js;
