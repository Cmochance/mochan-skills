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
  t.execute({
    javascript: `(() => {
      const hasList = !!document.querySelector('conversations-list, mat-sidenav, nav a[href*="/app/"]');
      if (!hasList) {
        const tg = document.querySelector('button[aria-label*="主菜单"], button[aria-label*="打开边栏"], button[aria-label*="Main menu" i], [data-test-id="side-nav-menu-button"]');
        if (tg && tg.getAttribute('aria-expanded') !== 'true') tg.click();
      }
    })()`
  });
  for (let w = 0; w < 10; w++) {
    const ok = t.execute({
      javascript: `!!document.querySelector('conversations-list, mat-sidenav, nav, [role="navigation"]')`
    });
    if (ok === true || ok === "true") break;
    delay(0.2);
  }
}

function arRunFindProjectThread(t, projectName) {
  ensureSafariSidebarExpanded(t);
  const raw = t.execute({
    javascript: `(() => { /*__arFindProjectThread*/
      ${hasHttpsHost.toString()} ${extractAppSlug.toString()} ${normalizeProjectThreadTitle.toString()}
      const wantTitle = normalizeProjectThreadTitle(${JSON.stringify(projectName)});
      const sidebar = document.querySelector('conversations-list, mat-sidenav, nav, [role="navigation"]');
      if (!sidebar) {
        return JSON.stringify({ ok: false, error_code: "WEB_PROJECT_THREAD_NOT_FOUND", error: "sidebar_unverified" });
      }
      const EXCLUDE = 'user-query, model-response, [role="dialog"], mat-dialog-container, [data-test-id*="notebook" i], [data-test-id*="project-list" i], notebook-list';
      const bySlug = new Map();
      for (const a of Array.from(sidebar.querySelectorAll('a[href*="/app/"]'))) {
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
  const opened = t.execute({
    javascript: `(() => {
      ${hasHttpsHost.toString()} ${extractAppSlug.toString()}
      const wantSlug = ${JSON.stringify(String(slug || "").toLowerCase())};
      const links = Array.from(document.querySelectorAll('a[href*="/app/"]'));
      const hit = links.find(a => {
        try { return extractAppSlug(new URL(a.getAttribute('href') || '', document.baseURI || location.origin).href) === wantSlug; } catch (_) { return false; }
      });
      if (!hit) return "no_link";
      let r = hit.parentElement;
      for (let i = 0; i < 5 && r; i++) {
        if (r.querySelectorAll('a[href*="/app/"]').length > 1) break;
        const btn = r.querySelector('button[aria-label*="更多选项"], button[aria-label*="More options" i]');
        if (btn) { btn.click(); return "opened"; }
        r = r.parentElement;
      }
      return "no_btn";
    })()`
  });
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
  const openMenu = () => t.execute({
    javascript: `(() => {
      ${hasHttpsHost.toString()} ${extractAppSlug.toString()}
      const wantSlug = ${JSON.stringify(String(slug || "").toLowerCase())};
      const hit = Array.from(document.querySelectorAll('a[href*="/app/"]')).find(a => {
        try { return extractAppSlug(new URL(a.getAttribute('href') || '', document.baseURI || location.origin).href) === wantSlug; } catch (_) { return false; }
      });
      if (!hit) return "no_link";
      let r = hit.parentElement;
      for (let i = 0; i < 5 && r; i++) {
        if (r.querySelectorAll('a[href*="/app/"]').length > 1) break;
        const btn = r.querySelector('button[aria-label*="更多选项"], button[aria-label*="More options" i]');
        if (btn) { btn.click(); return "opened"; }
        r = r.parentElement;
      }
      return "no_btn";
    })()`
  });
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
