//! Parameterized JXA (`osascript -l JavaScript`) dispatch script for Google Chrome Gemini driving.
//! All dynamic inputs arrive strictly through `argv` (`function run(argv)`) to prevent script injection.

pub const JXA_DISPATCH_SCRIPT: &str = concat!(
    crate::chrome_jxa_helpers::jxa_helpers_js!(),
    r##"
function run(argv) {
  const op = argv[0] || "";
  const chrome = Application("Google Chrome");

  if (op === "preflight") {
    if (!chrome.running()) {
      return JSON.stringify({ ok: true, running: false });
    }
    const wins = chrome.windows();
    for (let wi = 0; wi < wins.length; wi++) {
      const tabs = wins[wi].tabs();
      for (let ti = 0; ti < tabs.length; ti++) {
        const u = tabs[ti].url() || "";
        if (hasHttpsHost(u, "gemini.google.com")) {
          tabs[ti].execute({ javascript: "'ok'" });
          return JSON.stringify({ ok: true, verifiedOnExistingTab: true });
        }
      }
    }
    return JSON.stringify({ ok: true, deferredToProfileWindow: true });
  }

  if (op === "list_win_ids") {
    if (!chrome.running()) {
      return JSON.stringify({ ok: true, winIds: [] });
    }
    const ids = chrome.windows().map(w => String(w.id()));
    return JSON.stringify({ ok: true, winIds: ids });
  }

  if (op === "discover_or_verify") {
    const wantWin = argv[1] || "";
    const wantTab = argv[2] || "";
    const wantEmail = (argv[3] || "").toLowerCase();
    const phase = argv[4] || "pre";
    const preIdsCsv = argv[5] || "";
    const strictProfileNoEmail = argv[6] === "1";
    const preSet = new Set(preIdsCsv.split(",").map(s => s.trim()).filter(Boolean));

    if (!chrome.running()) {
      return JSON.stringify({ ok: true, found: false, running: false });
    }

    if (wantWin && wantTab) {
      try {
        const { t } = findTab(chrome, wantWin, wantTab);
        const u = t.url() || "";
        if (hasHttpsHost(u, "accounts.google.com")) {
          return JSON.stringify({ ok: true, found: true, authBlocked: true, winId: wantWin, tabId: wantTab, url: u });
        }
        if (hasHttpsHost(u, "gemini.google.com")) {
          const info = readTabAuthAndEmails(t);
          if (info.pageAuthBlocked) {
            return JSON.stringify({ ok: true, found: true, authBlocked: true, winId: wantWin, tabId: wantTab, url: u });
          }
          const matchedEmail = info.emails.find(s => !wantEmail || s.toLowerCase().includes(wantEmail)) || "";
          if (!wantEmail || matchedEmail) {
            return JSON.stringify({ ok: true, found: true, winId: wantWin, tabId: wantTab, url: u, email: matchedEmail });
          }
        }
      } catch (e) {
        if (isAppleEventsDisabledErr(e)) throw e;
      }
    }

    const wins = chrome.windows();
    for (let wi = 0; wi < wins.length; wi++) {
      const w = wins[wi];
      const winIdStr = String(w.id());
      const tabs = w.tabs();
      if (tabs.length !== 1) continue;
      const t = tabs[0];
      const u = t.url() || "";
      const isNewWin = phase === "post" && preIdsCsv !== "__LIST_FAILED__" && !preSet.has(winIdStr);

      if (hasHttpsHost(u, "accounts.google.com")) {
        if (phase === "post" && isNewWin) {
          return JSON.stringify({ ok: true, found: true, authBlocked: true, winId: winIdStr, tabId: String(t.id()), url: u });
        }
        continue;
      }
      if (!hasHttpsHost(u, "gemini.google.com")) continue;
      if (strictProfileNoEmail && !(phase === "post" && isNewWin)) continue;

      let info = null;
      try {
        info = readTabAuthAndEmails(t);
      } catch (e) {
        if (isAppleEventsDisabledErr(e)) throw e;
        continue;
      }
      if (info.pageAuthBlocked) {
        if (phase === "post" && isNewWin) {
          return JSON.stringify({ ok: true, found: true, authBlocked: true, winId: winIdStr, tabId: String(t.id()), url: u });
        }
        continue;
      }
      if (!info.hasUi) continue;
      if (phase !== "wait" && info.busyGenerating) continue;

      const matchedEmail = info.emails.find(s => !wantEmail || s.toLowerCase().includes(wantEmail)) || "";
      if (!wantEmail || matchedEmail) {
        return JSON.stringify({ ok: true, found: true, winId: winIdStr, tabId: String(t.id()), url: u, email: matchedEmail });
      }
    }
    return JSON.stringify({ ok: true, found: false });
  }

  if (op === "tag_title") {
    const { w, t, tabIndexOneBased, tabCount } = findTab(chrome, argv[1], argv[2]);
    if (tabCount > 1) { try { w.activeTabIndex = tabIndexOneBased; } catch (_) {} }
    t.execute({ javascript: `(() => { const tag = ${JSON.stringify(argv[3] || "")}; if (!document.title.startsWith(tag)) { window.__arOrigTitle = document.title; document.title = tag + " " + document.title; } return "ok"; })()` });
    return JSON.stringify({ ok: true });
  }

  if (op === "untag_title") {
    try {
      const { t } = findTab(chrome, argv[1], argv[2]);
      const tag = argv[3] || "";
      t.execute({
        javascript: `(() => {
          const tag = ${JSON.stringify(tag)};
          if (window.__arOrigTitle) {
            document.title = window.__arOrigTitle;
            delete window.__arOrigTitle;
          } else if (tag && document.title.startsWith(tag + " ")) {
            document.title = document.title.slice(tag.length + 1);
          }
          return "ok";
        })()`
      });
    } catch (_) {}
    return JSON.stringify({ ok: true });
  }

  if (op === "goto_url") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    const targetUrl = argv[3];
    t.url = targetUrl;
    waitTabReady(t, '[contenteditable="true"], rich-textarea, model-response');
    return JSON.stringify({ ok: true, url: t.url() || targetUrl });
  }

  if (op === "prepare_chat") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    const modelKw = normalizeModelKw(argv[3] || "Carbon");
    const thinkingLvl = (argv[4] || "").trim().toLowerCase();
    const modeKw = (argv[5] || "Chat").trim().toLowerCase();
    if (!["chat", "对话", "task", "tasks", "任务"].includes(modeKw)) {
      return JSON.stringify({ ok: false, error_code: "WEB_MODE_UNAVAILABLE", error: "invalid_gemini_mode:" + (argv[5] || "") });
    }
    const wantTask = modeKw === "task" || modeKw === "tasks" || modeKw === "任务";

    const needsNew = t.execute({ javascript: `(() => { const p = location.pathname || ""; return (document.querySelectorAll('model-response').length > 0 || (p !== "/app" && p !== "/app/")) ? "yes" : "no"; })()` });
    if (needsNew === "yes") {
      const clickedNew = t.execute({ javascript: `(() => { const a = Array.from(document.querySelectorAll('a, button')).find(e => /发起新对话|new chat/i.test(((e.getAttribute('aria-label') || '') + ' ' + (e.innerText || '')).trim()) && e.getClientRects().length > 0); if (a) { a.click(); return "clicked"; } return "none"; })()` });
      let resetOk = false;
      if (clickedNew === "clicked") {
        for (let i = 0; i < 12; i++) {
          delay(0.2);
          if (t.execute({ javascript: `(() => { const p = location.pathname || ""; return (document.querySelectorAll('model-response').length === 0 && (p === "/app" || p === "/app/") && !!document.querySelector('[contenteditable="true"], rich-textarea')) ? "yes" : "no"; })()` }) === "yes") { resetOk = true; break; }
        }
      }
      if (!resetOk) {
        t.url = "https://gemini.google.com/app";
        waitTabReady(t, '[contenteditable="true"], rich-textarea');
      }
    }

    const modeJs = (doClick) => `(() => {
      const wantTask = ${wantTask ? "true" : "false"};
      const findBtn = (taskFlag) => Array.from(document.querySelectorAll('button, [role="tab"], [role="radio"]')).find(b => {
        const txt = (b.innerText || '').trim(), aria = (b.getAttribute('aria-label') || '').trim();
        if (txt.includes('临时') || aria.includes('临时') || /temporary/i.test(txt + aria)) return false;
        return taskFlag ? (txt === '任务' || /^tasks?$/i.test(txt)) : (txt === '对话' || /^chat$/i.test(txt));
      });
      const btn = findBtn(wantTask);
      if (!btn) return (!wantTask && !findBtn(true) && document.querySelector('[contenteditable="true"], rich-textarea')) ? "pure_chat" : "missing";
      const active = btn.getAttribute('aria-pressed') === 'true' || btn.getAttribute('aria-selected') === 'true' || btn.getAttribute('aria-checked') === 'true';
      if (active) return "active";
      if (${doClick ? "true" : "false"}) { btn.click(); return "clicked"; }
      return "inactive";
    })()`;
    const m1 = t.execute({ javascript: modeJs(true) });
    if (m1 === "missing") return JSON.stringify({ ok: false, error_code: "WEB_MODE_UNAVAILABLE", error: "mode_button_not_found:" + modeKw });
    if (m1 === "clicked") {
      delay(0.35);
      const m2 = t.execute({ javascript: modeJs(false) });
      if (m2 !== "active" && m2 !== "pure_chat") return JSON.stringify({ ok: false, error_code: "WEB_MODE_UNAVAILABLE", error: "mode_switch_unverified:" + modeKw });
    }

    const modelRes = selectModelInPicker(t, PICKER_JS, modelKw);
    if (!modelRes.ok) return JSON.stringify(modelRes);

    if (!wantTask && ["high", "medium", "low"].includes(thinkingLvl)) {
      const thRes = selectThinkingInPicker(t, PICKER_JS, thinkingLvl);
      if (!thRes.ok) return JSON.stringify(thRes);
    }
    dismissOverlayMenus(t);
    const finalPicker = t.execute({ javascript: `(document.querySelector(${PICKER_JS})?.getAttribute('aria-label') || '')` });
    return JSON.stringify({ ok: true, url: t.url() || "", picker: finalPicker });
  }

  if (op === "set_model") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    const modelKw = normalizeModelKw(argv[3] || "");
    if (!modelKw) return JSON.stringify({ ok: true, skipped: true });
    return JSON.stringify(selectModelInPicker(t, PICKER_JS, modelKw));
  }

  if (op === "set_thinking") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    const thinkingLvl = (argv[3] || "").trim().toLowerCase();
    if (!["high", "medium", "low"].includes(thinkingLvl)) return JSON.stringify({ ok: true, skipped: true });
    return JSON.stringify(selectThinkingInPicker(t, PICKER_JS, thinkingLvl));
  }

  if (op === "reload_tab") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    const expSlug = extractAppSlug(argv[3] || "");
    const curUrl = t.url() || "";
    const curSlug = extractAppSlug(curUrl);
    if (!expSlug || !hasHttpsHost(curUrl, "gemini.google.com") || !curSlug || curSlug !== expSlug) {
      return JSON.stringify({ ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "tab_url_drifted_before_reload", url: curUrl });
    }
    t.reload();
    waitTabReady(t, '[contenteditable="true"], rich-textarea, model-response');
    const landedUrl = t.url() || "";
    let authBlocked = hasHttpsHost(landedUrl, "accounts.google.com");
    if (!authBlocked && hasHttpsHost(landedUrl, "gemini.google.com")) {
      try { authBlocked = !!readTabAuthAndEmails(t).pageAuthBlocked; } catch (e) { if (isAppleEventsDisabledErr(e)) throw e; }
    }
    if (authBlocked) return JSON.stringify({ ok: false, error_code: "WEB_AUTH_OR_CAPTCHA", error: "auth_blocked_after_reload", url: landedUrl });
    if (!hasHttpsHost(landedUrl, "gemini.google.com") || extractAppSlug(landedUrl) !== expSlug) {
      return JSON.stringify({ ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "tab_url_drifted_after_reload", url: landedUrl });
    }
    return JSON.stringify({ ok: true, url: landedUrl });
  }

  if (op === "baseline") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    return t.execute({
      javascript: `(() => {
        const mr = Array.from(document.querySelectorAll('model-response'));
        const nodes = mr.length > 0 ? mr : Array.from(document.querySelectorAll('message-content, [data-message-author-role="model"]'));
        const last = nodes.length > 0 ? ((nodes[nodes.length - 1].innerText || '').trim()) : '';
        return JSON.stringify({ ok: true, baselineCount: nodes.length, lastText: last });
      })()`
    });
  }

  if (op === "upload_datatransfer") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    return arRunUploadDatatransfer(t, argv[3], argv[4]);
  }

  if (op === "insert_prompt") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    return arRunInsertPrompt(t, (argv[3] || "").trim(), argv[4] || "");
  }

  if (op === "verify_sent") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    const qBefore = Number(argv[3] || 0);
    return t.execute({
      javascript: `(() => {
        const qNow = document.querySelectorAll('user-query').length;
        const hasStop = Array.from(document.querySelectorAll('button')).some(b => {
          if (b.disabled || b.getAttribute('aria-disabled') === 'true' || b.getClientRects().length === 0) return false;
          const s = ((b.getAttribute('aria-label') || '') + ' ' + (b.innerText || '')).trim();
          if (s.includes('更多选项') || /more options/i.test(s)) return false;
          return /停止回答|停止生成|立即回答|stop response|stop generating|answer now/i.test(s)
            || /^(停止|stop)$/i.test(s);
        });
        return JSON.stringify({ ok: true, submitted: (qNow > ${qBefore}) || hasStop });
      })()`
    });
  }

  if (op === "click_send_fallback") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    return t.execute({
      javascript: `(() => {
        const btn = Array.from(document.querySelectorAll('button')).find(b => {
          if (b.disabled || b.getAttribute('aria-disabled') === 'true' || b.getClientRects().length === 0) return false;
          const aria = (b.getAttribute('aria-label') || '').trim().toLowerCase();
          const txt = (b.innerText || '').trim().toLowerCase();
          if (aria.includes('更多选项') || aria.includes('more options')) return false;
          return aria === '发送' || txt === '发送' || aria === 'send' || txt === 'send' || aria.includes('send message') || aria.includes('发送消息');
        });
        if (btn) { btn.click(); return JSON.stringify({ ok: true, clicked: true }); }
        return JSON.stringify({ ok: false, clicked: false });
      })()`
    });
  }

  if (op === "poll_turn") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    const pollExpr = argv[3];
    return t.execute({ javascript: `JSON.stringify((${pollExpr}))` });
  }

  if (op === "archive_thread") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    if (!hasHttpsHost(t.url() || "", "gemini.google.com") || readTabAuthAndEmails(t).pageAuthBlocked) {
      return JSON.stringify({ ok: false, error: "WEB_AUTH_OR_CAPTCHA: Chrome Gemini session is not signed in" });
    }
    return arRunArchiveThread(
      t,
      (argv[3] || "").toLowerCase(),
      (argv[4] || "").toLowerCase(),
      (argv[5] || "notebook").toLowerCase(),
      (argv[6] || "").trim().toLowerCase()
    );
  }

  return JSON.stringify({ ok: false, error: "unknown_jxa_op:" + op });
}"##,
);
