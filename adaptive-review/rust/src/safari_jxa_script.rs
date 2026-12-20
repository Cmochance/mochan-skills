//! Parameterized JXA (`osascript -l JavaScript`) dispatch script for native macOS Safari Gemini driving.
//! All dynamic inputs arrive strictly through `argv` (`function run(argv)`) to prevent script injection.

pub const SAFARI_JXA_DISPATCH_SCRIPT: &str = concat!(
    crate::chrome_jxa_helpers::jxa_helpers_js!(),
    crate::safari_project_jxa_js::safari_project_jxa_js!(),
    r##"
function extractUrlPathSlot(u) {
  const clean = String(u || "").trim().split("#")[0].split("?")[0].replace(/\/+$/, "");
  const m = clean.match(/^https:\/\/gemini\.google\.com\/u\/(\d+)\/app(?:\/|$)/i);
  return m ? m[1] : "";
}

function extractAppBasePath(appUrl) {
  const clean = String(appUrl || "").trim().split("#")[0].split("?")[0].replace(/\/+$/, "");
  const m = clean.match(/^https:\/\/gemini\.google\.com(\/u\/\d+\/app|\/app)$/i);
  return m ? m[1].toLowerCase() : "/app";
}

function extractEmailTokens(rawList) {
  const out = [];
  const re = /[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}/gi;
  for (const s of (rawList || [])) {
    const matches = String(s || "").match(re);
    if (matches) {
      for (const m of matches) out.push(m.toLowerCase());
    }
  }
  return out;
}

function emailMatchesSelector(tokens, selector) {
  const sel = String(selector || "").trim().toLowerCase();
  if (!sel) return tokens[0] || "";
  for (const em of tokens) {
    if (sel.includes("@")) {
      if (em === sel) return em;
    } else if (em === sel || em.split("@")[0] === sel) {
      return em;
    }
  }
  return "";
}

function wrapSafariTab(safari, rawTab) {
  return {
    raw: rawTab,
    url() { return String(rawTab.url() || ""); },
    loading() {
      try {
        return safari.doJavaScript("document.readyState !== 'complete'", { in: rawTab }) === true;
      } catch (e) {
        if (isAppleEventsDisabledErr(e)) throw e;
        return false;
      }
    },
    execute(opts) {
      return safari.doJavaScript(opts.javascript, { in: rawTab });
    },
    reload() {
      safari.doJavaScript("location.reload()", { in: rawTab });
    }
  };
}

function findSafariWindowById(safari, winId) {
  const want = String(winId || "").trim();
  if (!want) return null;
  const wins = safari.windows();
  for (let i = 0; i < wins.length; i++) {
    if (String(wins[i].id()) === want) return wins[i];
  }
  return null;
}

const AR_NAV_MARK = "__arNavPending";

function armSafariNavigation(safari, w, rawTab) {
  const tabs = w.tabs();
  if (!tabs || tabs.length !== 1) return { ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "safari_window_not_single_tab" };
  const u = String(rawTab.url() || "").trim();
  if (hasHttpsHost(u, "accounts.google.com")) return { ok: false, authBlocked: true, error_code: "WEB_AUTH_OR_CAPTCHA", error: "safari_auth_origin", url: u };
  if (!hasHttpsHost(u, "gemini.google.com")) return { ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "safari_non_gemini_origin", url: u };
  let back;
  try {
    back = safari.doJavaScript(
      `(() => { /*__arNavMark*/ window.${AR_NAV_MARK} = 1; return window.${AR_NAV_MARK} === 1 ? "marked" : "unmarked"; })()`,
      { in: rawTab }
    );
  } catch (e) {
    if (isAppleEventsDisabledErr(e)) throw e;
    return { ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "safari_nav_mark_failed", url: u };
  }
  if (back !== "marked") return { ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "safari_nav_mark_failed", url: u };
  return { ok: true };
}

function waitSafariTabReady(safari, rawTab, sel, expectedSlug) {
  const exp = String(expectedSlug || "").trim().toLowerCase();
  let u = "";
  for (let i = 0; i < 40; i++) {
    delay(0.2);
    try { u = String(rawTab.url() || "").trim(); } catch (_) { return { state: "drift", url: "" }; }
    if (!u || u === "about:blank") continue;
    if (hasHttpsHost(u, "accounts.google.com")) return { state: "auth", url: u };
    if (!hasHttpsHost(u, "gemini.google.com")) return { state: "drift", url: u };
    if (exp && extractAppSlug(u) !== exp) continue;
    try {
      const raw = safari.doJavaScript(
        `(() => { /*__arNavReady*/ return JSON.stringify({ stale: window.${AR_NAV_MARK} === 1, done: document.readyState === 'complete', ui: !!document.querySelector(${JSON.stringify(sel)}) }); })()`,
        { in: rawTab }
      );
      const s = JSON.parse(String(raw || "{}"));
      if (s && s.stale === false && s.done === true && s.ui === true) return { state: "ready", url: u };
    } catch (e) {
      if (isAppleEventsDisabledErr(e)) throw e;
    }
  }
  return { state: "timeout", url: u };
}

function navWaitError(res, timeoutCode, reason) {
  if (res.state === "auth") return { ok: false, authBlocked: true, error_code: "WEB_AUTH_OR_CAPTCHA", error: "safari_nav_auth_blocked", url: res.url };
  if (res.state === "drift") return { ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "safari_nav_target_drifted", url: res.url };
  return { ok: false, error_code: timeoutCode, error: reason, url: res.url };
}

const CLEAN_NEW_CHAT_JS = (appPath) => `(() => { const p = (location.pathname || "").replace(/\\/+$/, "").toLowerCase(); return (document.querySelectorAll('model-response').length === 0 && p === ${JSON.stringify(appPath)} && !!document.querySelector('[contenteditable="true"], rich-textarea')) ? "yes" : "no"; })()`;

function verifySafariWindowAndAccount(safari, opts) {
  const w = opts.winObj || findSafariWindowById(safari, opts.wantWin);
  if (!w) {
    return { ok: false, error_code: "WEB_TAB_NOT_FOUND", error: "safari_window_not_found" };
  }
  const winId = String(w.id());
  const wantSlot = String(opts.wantSlot || "").trim();
  const wantAccount = String(opts.wantAccount || "").trim();
  const expSlug = String(opts.expectedSlug || "").trim().toLowerCase();
  const requireIdle = !!opts.requireIdle;
  const waitForEmail = opts.waitForEmail !== false;

  const checkUrlAndTabs = () => {
    const tabs = w.tabs();
    if (!tabs || tabs.length !== 1) {
      return { ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "safari_window_not_single_tab", winId };
    }
    const rawTab = tabs[0];
    const u = String(rawTab.url() || "").trim();
    if (hasHttpsHost(u, "accounts.google.com")) {
      return { ok: false, authBlocked: true, error_code: "WEB_AUTH_OR_CAPTCHA", error: "safari_auth_origin", winId, url: u };
    }
    if (!hasHttpsHost(u, "gemini.google.com")) {
      return { ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "safari_non_gemini_origin", winId, url: u };
    }
    if (expSlug && extractAppSlug(u) !== expSlug) {
      return { ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "safari_slug_drifted", winId, url: u };
    }
    if (wantSlot && extractUrlPathSlot(u) !== wantSlot) {
      return { ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "slot_mismatch", winId, url: u };
    }
    return { ok: true, rawTab, url: u };
  };

  let pre = checkUrlAndTabs();
  if (!pre.ok) return pre;

  let rawTab = pre.rawTab;
  let u = pre.url;
  let t = wrapSafariTab(safari, rawTab);
  let info = readTabAuthAndEmails(t);
  if (info.pageAuthBlocked) {
    return { ok: false, authBlocked: true, error_code: "WEB_AUTH_OR_CAPTCHA", error: "safari_page_auth_blocked", winId, url: u };
  }

  let tokens = extractEmailTokens(info.emails);
  if (wantAccount && tokens.length === 0 && waitForEmail) {
    for (let i = 0; i < 15; i++) {
      delay(0.2);
      pre = checkUrlAndTabs();
      if (!pre.ok) return pre;
      rawTab = pre.rawTab;
      u = pre.url;
      t = wrapSafariTab(safari, rawTab);
      info = readTabAuthAndEmails(t);
      if (info.pageAuthBlocked) {
        return { ok: false, authBlocked: true, error_code: "WEB_AUTH_OR_CAPTCHA", error: "safari_page_auth_blocked", winId, url: u };
      }
      tokens = extractEmailTokens(info.emails);
      if (tokens.length > 0) break;
    }
  }

  let matchedEmail = tokens[0] || "";
  if (wantAccount) {
    if (tokens.length === 0) {
      return { ok: false, error_code: "SAFARI_ACCOUNT_MISMATCH", error: "safari_account_email_unhydrated", winId, url: u };
    }
    matchedEmail = emailMatchesSelector(tokens, wantAccount);
    if (!matchedEmail) {
      return { ok: false, error_code: "SAFARI_ACCOUNT_MISMATCH", error: "safari_account_mismatch", winId, url: u };
    }
  }

  if (requireIdle && info.busyGenerating) {
    return { ok: false, busy: true, error_code: "SAFARI_WINDOW_BUSY", error: "safari_window_busy_generating", winId, url: u };
  }
  return { ok: true, w, rawTab, t, winId, url: u, info, email: matchedEmail };
}

function run(argv) {
  const op = argv[0] || "";
  const safari = Application("Safari");

  if (op === "preflight") {
    if (!safari.running()) {
      return JSON.stringify({ ok: true, running: false });
    }
    const wins = safari.windows();
    for (let wi = 0; wi < wins.length; wi++) {
      const tabs = wins[wi].tabs();
      if (!tabs || tabs.length !== 1) continue;
      const u = String(tabs[0].url() || "").trim();
      if (hasHttpsHost(u, "gemini.google.com")) {
        safari.doJavaScript("'ok'", { in: tabs[0] });
        return JSON.stringify({ ok: true, verifiedOnExistingTab: true });
      }
    }
    return JSON.stringify({ ok: true, deferredToWindow: true });
  }

  if (op === "list_win_ids") {
    if (!safari.running()) {
      return JSON.stringify({ ok: true, winIds: [] });
    }
    const ids = safari.windows().map(w => String(w.id()));
    return JSON.stringify({ ok: true, winIds: ids });
  }

  if (op === "open_window") {
    const appUrl = argv[1] || "https://gemini.google.com/app";
    if (!safari.running()) {
      return JSON.stringify({ ok: false, notRunning: true, winId: "", url: appUrl });
    }
    const doc = safari.Document({ url: appUrl });
    safari.documents.push(doc);
    const wins = safari.windows();
    const w = wins.length > 0 ? wins[0] : null;
    const winId = w ? String(w.id()) : "";
    if (!winId) {
      return JSON.stringify({ ok: false, error: "safari_open_window_empty_id", winId: "", url: appUrl });
    }
    try {
      const inset = { x: 120, y: 90, width: 1120, height: 760 };
      if (typeof w.bounds === "function") {
        w.bounds(inset);
      } else {
        w.bounds = inset;
      }
    } catch (_) {}
    return JSON.stringify({ ok: true, winId, url: appUrl });
  }

  if (op === "discover_or_verify") {
    const wantWin = argv[1] || "";
    const wantSlot = argv[2] || "";
    const wantAccount = argv[3] || "";
    const phase = argv[4] || "pre";
    const preIdsCsv = argv[5] || "";
    const excludeWin = String(argv[6] || "").trim();
    const preSet = new Set(preIdsCsv.split(",").map(s => s.trim()).filter(Boolean));
    const requireIdle = phase !== "wait";

    if (!safari.running()) {
      return JSON.stringify({ ok: true, found: false, running: false });
    }

    if (wantWin && wantWin !== excludeWin) {
      try {
        const v = verifySafariWindowAndAccount(safari, {
          wantWin, wantSlot, wantAccount, requireIdle, waitForEmail: true
        });
        if (v.authBlocked) {
          return JSON.stringify({ ok: true, found: true, authBlocked: true, winId: v.winId || wantWin, url: v.url || "" });
        }
        if (v.ok && v.info.hasUi) {
          return JSON.stringify({ ok: true, found: true, winId: v.winId, url: v.url, email: v.email });
        }
        if (phase === "wait") {
          return JSON.stringify({ ok: true, found: false, error_code: v.error_code || "", error: v.error || "" });
        }
      } catch (e) {
        if (isAppleEventsDisabledErr(e)) throw e;
      }
    }

    const wins = safari.windows();
    let lastReject = null;
    for (let wi = 0; wi < wins.length; wi++) {
      const w = wins[wi];
      const winIdStr = String(w.id());
      if (excludeWin && winIdStr === excludeWin) continue;
      const tabs = w.tabs();
      if (!tabs || tabs.length !== 1) continue;
      const u = String(tabs[0].url() || "").trim();
      const isNewWin = phase === "post" && preIdsCsv !== "__LIST_FAILED__" && !preSet.has(winIdStr);

      if (hasHttpsHost(u, "accounts.google.com")) {
        if (phase === "post" && isNewWin) {
          return JSON.stringify({ ok: true, found: true, authBlocked: true, winId: winIdStr, url: u });
        }
        continue;
      }
      if (!hasHttpsHost(u, "gemini.google.com")) continue;
      if (wantSlot && extractUrlPathSlot(u) !== wantSlot) {
        if (phase === "post" && isNewWin) lastReject = { error_code: "WEB_TAB_URL_DRIFTED", error: "slot_mismatch" };
        continue;
      }

      try {
        const v = verifySafariWindowAndAccount(safari, {
          winObj: w, wantSlot, wantAccount, requireIdle, waitForEmail: (phase === "post" && isNewWin)
        });
        if (v.authBlocked) {
          if (phase === "post" && isNewWin) {
            return JSON.stringify({ ok: true, found: true, authBlocked: true, winId: winIdStr, url: v.url || u });
          }
          continue;
        }
        if (!v.ok) {
          if (phase === "post" && isNewWin) lastReject = v;
          continue;
        }
        if (!v.info.hasUi) continue;
        return JSON.stringify({ ok: true, found: true, winId: v.winId, url: v.url, email: v.email });
      } catch (e) {
        if (isAppleEventsDisabledErr(e)) throw e;
      }
    }
    return JSON.stringify({
      ok: true,
      found: false,
      rejectCode: lastReject ? (lastReject.error_code || "") : "",
      rejectError: lastReject ? (lastReject.error || "") : ""
    });
  }

  if (op === "verify_target") {
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[2], wantAccount: argv[3], expectedSlug: argv[4],
      requireIdle: argv[5] === "1", waitForEmail: true
    });
    if (!v.ok) {
      return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, winId: v.winId || argv[1], url: v.url || "" });
    }
    return JSON.stringify({ ok: true, winId: v.winId, url: v.url, email: v.email });
  }

  if (op === "goto_url") {
    const winId = argv[1] || "";
    const targetUrl = argv[2] || "";
    const wantSlot = argv[3] || "";
    const wantAccount = argv[4] || "";
    const waitMode = String(argv[5] || "0");
    const waitHistory = waitMode === "1" || waitMode === "empty_ok";
    const allowEmpty = waitMode === "empty_ok";
    const expSlug = extractAppSlug(targetUrl);

    const pre = verifySafariWindowAndAccount(safari, {
      wantWin: winId, wantSlot: "", wantAccount: "", requireIdle: false, waitForEmail: false
    });
    if (!pre.ok) {
      return JSON.stringify({ ok: false, authBlocked: !!pre.authBlocked, error_code: pre.error_code, error: pre.error, url: pre.url || "" });
    }
    if (pre.url.replace(/\/+$/, "") !== targetUrl.trim().replace(/\/+$/, "")) {
      const preSlug = extractAppSlug(pre.url);
      const arm = armSafariNavigation(safari, pre.w, pre.rawTab);
      if (!arm.ok) return JSON.stringify(arm);
      pre.rawTab.url = targetUrl;
      const nav = waitSafariTabReady(safari, pre.rawTab, '[contenteditable="true"], rich-textarea, model-response', expSlug);
      if (nav.state !== "ready") {
        const navSlug = extractAppSlug(nav.url);
        const driftedToOtherSlug = nav.state === "timeout" && expSlug && navSlug && navSlug !== expSlug && navSlug !== preSlug;
        const timeoutCode = (waitHistory && !driftedToOtherSlug) ? "SAFARI_HISTORY_HYDRATION_TIMEOUT" : "WEB_TAB_URL_DRIFTED";
        return JSON.stringify(navWaitError(nav, timeoutCode, "safari_nav_not_committed"));
      }
    }

    const post = verifySafariWindowAndAccount(safari, {
      wantWin: winId, wantSlot, wantAccount, expectedSlug: expSlug, requireIdle: false, waitForEmail: true
    });
    if (!post.ok) {
      return JSON.stringify({ ok: false, authBlocked: !!post.authBlocked, error_code: post.error_code, error: post.error, url: post.url || "" });
    }
    if (!waitHistory) {
      return JSON.stringify({ ok: true, url: post.url });
    }
    if (!expSlug) {
      return JSON.stringify({ ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "missing_expected_thread_slug", url: post.url });
    }

    let prevCount = -1;
    let prevText = "";
    let emptyStable = 0;
    const historyJs = `JSON.stringify((() => { /*__arHistorySample*/
      const hasUi = !!document.querySelector('[contenteditable="true"], rich-textarea, model-response');
      const hasComposer = !!document.querySelector('[contenteditable="true"], rich-textarea');
      const hasCaptcha = !!document.querySelector('iframe[src*="recaptcha" i], #captcha-form, [data-sitekey]');
      const hasSignInLink = !!document.querySelector('a[href*="accounts.google.com/ServiceLogin" i], a[href*="accounts.google.com/signin" i]');
      const hasSignInBtn = !hasUi && Array.from(document.querySelectorAll('a, button')).some(e => {
        const s = ((e.innerText || '') + ' ' + (e.getAttribute('aria-label') || '')).trim();
        return /^(登录|sign in)$/i.test(s) && e.getClientRects().length > 0;
      });
      const mr = Array.from(document.querySelectorAll('model-response'));
      const nodes = mr.length > 0 ? mr : Array.from(document.querySelectorAll('message-content, [data-message-author-role="model"]'));
      const lastNode = nodes.length > 0 ? nodes[nodes.length - 1] : null;
      const lastText = lastNode ? ((lastNode.innerText || '').trim()) : '';
      const spinner = Array.from(document.querySelectorAll('mat-progress-spinner, mat-spinner, [role="progressbar"], [aria-busy="true"]'))
        .some(el => el.getClientRects().length > 0);
      const busyGenerating = Array.from(document.querySelectorAll('button')).some(b => {
        if (b.disabled || b.getAttribute('aria-disabled') === 'true' || b.getClientRects().length === 0) return false;
        const s = ((b.getAttribute('aria-label') || '') + ' ' + (b.innerText || '')).trim();
        if (s.includes('更多选项') || /more options/i.test(s)) return false;
        return /停止回答|停止生成|立即回答|stop response|stop generating|answer now/i.test(s) || /^(停止|stop)$/i.test(s);
      });
      let domBusy = false;
      if (lastNode) {
        const hasFinished = Array.from(lastNode.querySelectorAll('button')).some(b => {
          if (b.disabled || b.getAttribute('aria-disabled') === 'true' || b.getClientRects().length === 0) return false;
          const s = ((b.getAttribute('aria-label') || '') + ' ' + (b.innerText || '')).trim();
          return /^(答得好|答得不好|重做|听回答|good response|bad response|redo|regenerate|listen)$/i.test(s);
        });
        if (lastNode.querySelector('[aria-busy="true"], .processing-state-visible')) domBusy = true;
        const dots = lastNode.querySelector('thinking-dots-animation');
        if (dots && dots.getClientRects().length > 0) domBusy = true;
        if (hasFinished && !busyGenerating) domBusy = false;
      }
      return { count: nodes.length, lastText, domBusy, busyGenerating, spinner, hasComposer, readyState: document.readyState || 'complete', pageAuthBlocked: hasCaptcha || hasSignInLink || hasSignInBtn, stale: window.__arNavPending === 1 };
    })())`;

    for (let i = 0; i < 40; i++) {
      if (i > 0) delay(0.25);
      const stepV = verifySafariWindowAndAccount(safari, {
        wantWin: winId, wantSlot, wantAccount: "", expectedSlug: expSlug, requireIdle: false, waitForEmail: false
      });
      if (!stepV.ok) {
        return JSON.stringify({ ok: false, authBlocked: !!stepV.authBlocked, error_code: stepV.error_code, error: stepV.error, url: stepV.url || "" });
      }
      const sample = JSON.parse(stepV.t.execute({ javascript: historyJs }));
      if (sample.pageAuthBlocked) {
        return JSON.stringify({ ok: false, authBlocked: true, error_code: "WEB_AUTH_OR_CAPTCHA", error: "auth_blocked_during_history_hydration", url: stepV.url });
      }
      if (!sample.stale && sample.count >= 1 && sample.lastText.length > 0 && !sample.domBusy && !sample.busyGenerating) {
        emptyStable = 0;
        if (sample.count === prevCount && sample.lastText === prevText) {
          return JSON.stringify({ ok: true, url: stepV.url, baselineCount: sample.count, lastText: sample.lastText });
        }
        prevCount = sample.count;
        prevText = sample.lastText;
      } else if (allowEmpty && !sample.stale && sample.count === 0 && sample.readyState === "complete" && sample.hasComposer && !sample.spinner && !sample.busyGenerating) {
        prevCount = -1;
        prevText = "";
        emptyStable++;
        if (emptyStable >= 3) {
          return JSON.stringify({ ok: true, url: stepV.url, baselineCount: 0, lastText: "" });
        }
      } else {
        prevCount = -1;
        prevText = "";
        emptyStable = 0;
      }
    }
    return JSON.stringify({ ok: false, error_code: "SAFARI_HISTORY_HYDRATION_TIMEOUT", error: "history_response_not_hydrated_or_unstable", url: post.url });
  }

  if (op === "prepare_chat") {
    const winId = argv[1] || "";
    const modelKw = normalizeModelKw(argv[2] || "Carbon");
    const thinkingLvl = (argv[3] || "").trim().toLowerCase();
    const modeKw = (argv[4] || "Chat").trim().toLowerCase();
    const appUrl = argv[5] || "https://gemini.google.com/app";
    const wantSlot = argv[6] || "";
    const wantAccount = argv[7] || "";
    const appPath = extractAppBasePath(appUrl);

    if (!["chat", "对话", "task", "tasks", "任务"].includes(modeKw)) {
      return JSON.stringify({ ok: false, error_code: "WEB_MODE_UNAVAILABLE", error: "invalid_gemini_mode:" + (argv[4] || "") });
    }
    const wantTask = modeKw === "task" || modeKw === "tasks" || modeKw === "任务";

    let v = verifySafariWindowAndAccount(safari, {
      wantWin: winId, wantSlot, wantAccount, requireIdle: true, waitForEmail: true
    });
    if (!v.ok) {
      return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, url: v.url || "" });
    }
    let t = v.t;

    const needsNew = t.execute({
      javascript: `(() => { const p = (location.pathname || "").replace(/\\/+$/, "").toLowerCase(); return (document.querySelectorAll('model-response').length > 0 || p !== ${JSON.stringify(appPath)}) ? "yes" : "no"; })()`
    });
    if (needsNew === "yes") {
      const clickedNew = t.execute({
        javascript: `(() => { const a = Array.from(document.querySelectorAll('a, button')).find(e => /发起新对话|new chat/i.test(((e.getAttribute('aria-label') || '') + ' ' + (e.innerText || '')).trim()) && e.getClientRects().length > 0); if (a) { a.click(); return "clicked"; } return "none"; })()`
      });
      let resetOk = false;
      if (clickedNew === "clicked") {
        for (let i = 0; i < 12; i++) {
          delay(0.2);
          const curU = String(v.rawTab.url() || "");
          if (!hasHttpsHost(curU, "gemini.google.com")) break;
          if (t.execute({ javascript: CLEAN_NEW_CHAT_JS(appPath) }) === "yes") {
            resetOk = true;
            break;
          }
        }
      }
      if (!resetOk) {
        const arm = armSafariNavigation(safari, v.w, v.rawTab);
        if (!arm.ok) return JSON.stringify(arm);
        v.rawTab.url = appUrl;
        const nav = waitSafariTabReady(safari, v.rawTab, '[contenteditable="true"], rich-textarea', "");
        if (nav.state !== "ready") {
          return JSON.stringify(navWaitError(nav, "WEB_TAB_URL_DRIFTED", "safari_hard_reset_not_committed"));
        }
        const clean = safari.doJavaScript(CLEAN_NEW_CHAT_JS(appPath), { in: v.rawTab });
        if (clean !== "yes") {
          return JSON.stringify({ ok: false, error_code: "WEB_TAB_URL_DRIFTED", error: "safari_hard_reset_not_clean", url: nav.url });
        }
      }
      v = verifySafariWindowAndAccount(safari, {
        wantWin: winId, wantSlot, wantAccount, requireIdle: true, waitForEmail: true
      });
      if (!v.ok) {
        return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, url: v.url || "" });
      }
      t = v.t;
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
    return JSON.stringify({ ok: true, url: t.url() || appUrl, picker: finalPicker });
  }

  if (op === "set_model") {
    const modelKw = normalizeModelKw(argv[2] || "");
    if (!modelKw) return JSON.stringify({ ok: true, skipped: true });
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[3], wantAccount: argv[4], expectedSlug: argv[5], requireIdle: true, waitForEmail: true
    });
    if (!v.ok) return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, url: v.url || "" });
    return JSON.stringify(selectModelInPicker(v.t, PICKER_JS, modelKw));
  }

  if (op === "set_thinking") {
    const thinkingLvl = (argv[2] || "").trim().toLowerCase();
    if (!["high", "medium", "low"].includes(thinkingLvl)) return JSON.stringify({ ok: true, skipped: true });
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[3], wantAccount: argv[4], expectedSlug: argv[5], requireIdle: true, waitForEmail: true
    });
    if (!v.ok) return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, url: v.url || "" });
    return JSON.stringify(selectThinkingInPicker(v.t, PICKER_JS, thinkingLvl));
  }

  if (op === "reload_tab") {
    const expectedUrl = argv[2] || "";
    const expSlug = extractAppSlug(expectedUrl);
    const pre = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[3], wantAccount: argv[4], expectedSlug: expSlug, requireIdle: false, waitForEmail: false
    });
    if (!pre.ok || !expSlug) {
      return JSON.stringify({ ok: false, authBlocked: !!pre.authBlocked, error_code: pre.error_code || "WEB_TAB_URL_DRIFTED", error: pre.error || "tab_url_drifted_before_reload", url: pre.url || "" });
    }
    const arm = armSafariNavigation(safari, pre.w, pre.rawTab);
    if (!arm.ok) return JSON.stringify(arm);
    pre.t.reload();
    const nav = waitSafariTabReady(safari, pre.rawTab, '[contenteditable="true"], rich-textarea, model-response', expSlug);
    if (nav.state !== "ready") {
      return JSON.stringify(navWaitError(nav, "WEB_TAB_URL_DRIFTED", "safari_reload_not_committed"));
    }
    const post = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[3], wantAccount: argv[4], expectedSlug: expSlug, requireIdle: false, waitForEmail: true
    });
    if (!post.ok) {
      return JSON.stringify({ ok: false, authBlocked: !!post.authBlocked, error_code: post.error_code, error: post.error, url: post.url || "" });
    }
    return JSON.stringify({ ok: true, url: post.url });
  }

  if (op === "baseline") {
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[2], wantAccount: argv[3], expectedSlug: argv[4], requireIdle: false, waitForEmail: false
    });
    if (!v.ok) return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, url: v.url || "" });
    return v.t.execute({
      javascript: `(() => {
        const mr = Array.from(document.querySelectorAll('model-response'));
        const nodes = mr.length > 0 ? mr : Array.from(document.querySelectorAll('message-content, [data-message-author-role="model"]'));
        const last = nodes.length > 0 ? ((nodes[nodes.length - 1].innerText || '').trim()) : '';
        return JSON.stringify({ ok: true, baselineCount: nodes.length, lastText: last });
      })()`
    });
  }

  if (op === "upload_datatransfer") {
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[4], wantAccount: argv[5], expectedSlug: argv[6], requireIdle: true, waitForEmail: true
    });
    if (!v.ok) return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, url: v.url || "" });
    return arRunUploadDatatransfer(v.t, argv[2], argv[3]);
  }

  if (op === "prepare_composer") {
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[3], wantAccount: argv[4], expectedSlug: argv[5], requireIdle: true, waitForEmail: false
    });
    if (!v.ok) return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, url: v.url || "" });
    const fname = argv[2] || "";
    return v.t.execute({
      javascript: `(() => {
        ${arSampleAttachmentPreviews.toString()} ${arAttachmentMountVerdict.toString()}
        const items = arSampleAttachmentPreviews(false).map(it => ({ ...it, isNew: true }));
        if (${JSON.stringify(fname)} && arAttachmentMountVerdict(items, ${JSON.stringify(fname)}, false) !== "yes") {
          return JSON.stringify({ ok: false, error_code: "SAFARI_ATTACHMENT_LOST", error: "attachment_missing_before_compose" });
        }
        const ed = document.querySelector('[contenteditable="true"]');
        if (!ed) return JSON.stringify({ ok: false, error_code: "SAFARI_PROMPT_INSERT_FAILED", error: "composer_not_found" });
        if ((ed.innerText || '').trim().length > 0) {
          ed.focus();
          const sel = window.getSelection(), range = document.createRange();
          range.selectNodeContents(ed); sel.removeAllRanges(); sel.addRange(range);
          document.execCommand("delete", false, null);
          if ((ed.innerText || '').trim().length > 0) {
            ed.textContent = "";
            ed.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'deleteContentBackward' }));
          }
          if ((ed.innerText || '').trim().length > 0) {
            return JSON.stringify({ ok: false, error_code: "SAFARI_COMPOSER_DIRTY", error: "failed_clearing_composer_draft" });
          }
        }
        const mr = document.querySelectorAll('model-response');
        const mNodes = mr.length > 0 ? mr : document.querySelectorAll('message-content, [data-message-author-role="model"]');
        const uq = document.querySelectorAll('user-query');
        const keepTail = (mNodes.length > 0 && mNodes[mNodes.length - 1].querySelectorAll('*').length > 700) ? 0 : 1;
        for (let i = 0; i + keepTail < mNodes.length; i++) mNodes[i].setAttribute('aria-hidden', 'true');
        for (let i = 0; i + 1 < uq.length; i++) uq[i].setAttribute('aria-hidden', 'true');
        return JSON.stringify({ ok: true, queryCountBefore: uq.length, modelCountBefore: mNodes.length });
      })()`
    });
  }

  if (op === "verify_composer") {
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[5], wantAccount: argv[6], expectedSlug: argv[7], requireIdle: true, waitForEmail: false
    });
    if (!v.ok) return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, url: v.url || "" });
    const prompt = argv[2] || "";
    const skillHandle = argv[3] || "";
    const fname = argv[4] || "";
    return v.t.execute({
      javascript: `(() => {
        ${arSampleAttachmentPreviews.toString()} ${arAttachmentMountVerdict.toString()} ${normalizeComposerReadback.toString()}
        const items = arSampleAttachmentPreviews(false).map(it => ({ ...it, isNew: true }));
        const attached = !${JSON.stringify(fname)} || arAttachmentMountVerdict(items, ${JSON.stringify(fname)}, false) === "yes";
        if (!attached) return JSON.stringify({ ok: false, attached: false, matched: false, error_code: "SAFARI_ATTACHMENT_LOST", error: "attachment_lost_before_send" });
        const ed = document.querySelector('[contenteditable="true"]');
        if (!ed) return JSON.stringify({ ok: false, attached: true, matched: false, error_code: "SAFARI_PROMPT_INSERT_FAILED", error: "composer_not_found" });
        const got = normalizeComposerReadback(ed.innerText || '', ${JSON.stringify(skillHandle)});
        const want = normalizeComposerReadback(${JSON.stringify(prompt)}, ${JSON.stringify(skillHandle)});
        if (got !== want) return JSON.stringify({ ok: false, attached: true, matched: false, error_code: "SAFARI_PROMPT_INSERT_FAILED", error: "composer_readback_mismatch" });
        return JSON.stringify({ ok: true, attached: true, matched: true });
      })()`
    });
  }

  if (op === "insert_prompt") {
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[4], wantAccount: argv[5], expectedSlug: argv[6], requireIdle: true, waitForEmail: false
    });
    if (!v.ok) return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, url: v.url || "" });
    return arRunInsertPrompt(v.t, (argv[2] || "").trim(), argv[3] || "");
  }

  if (op === "verify_sent") {
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[4], wantAccount: argv[5], expectedSlug: argv[6], requireIdle: false, waitForEmail: false
    });
    if (!v.ok) return JSON.stringify({ ok: false, submitted: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, url: v.url || "" });
    const qBefore = Number(argv[2] || 0);
    const mrBefore = Number(argv[3] || 0);
    return v.t.execute({
      javascript: `(() => {
        const qNow = document.querySelectorAll('user-query').length;
        const mr = document.querySelectorAll('model-response');
        const mrNow = mr.length > 0 ? mr.length : document.querySelectorAll('message-content, [data-message-author-role="model"]').length;
        const hasStop = Array.from(document.querySelectorAll('button')).some(b => {
          if (b.disabled || b.getAttribute('aria-disabled') === 'true' || b.getClientRects().length === 0) return false;
          const s = ((b.getAttribute('aria-label') || '') + ' ' + (b.innerText || '')).trim();
          if (s.includes('更多选项') || /more options/i.test(s)) return false;
          return /停止回答|停止生成|立即回答|stop response|stop generating|answer now/i.test(s) || /^(停止|stop)$/i.test(s);
        });
        return JSON.stringify({ ok: true, submitted: (qNow > ${qBefore}) || (mrNow > ${mrBefore}) || hasStop });
      })()`
    });
  }

  if (op === "find_project_thread") {
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[3], wantAccount: argv[4], requireIdle: true, waitForEmail: true
    });
    if (!v.ok) return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, url: v.url || "" });
    return arRunFindProjectThread(v.t, argv[2] || "");
  }

  if (op === "verify_tasks_mode") {
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[3], wantAccount: argv[4], expectedSlug: argv[2], requireIdle: true, waitForEmail: false
    });
    if (!v.ok) return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: v.error, url: v.url || "" });
    return arRunVerifyTasksMode(v.t, argv[2] || "");
  }

  if (op === "rename_pin_thread") {
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[4], wantAccount: argv[5], requireIdle: false, waitForEmail: false
    });
    if (!v.ok) return JSON.stringify({ ok: false, error_code: v.error_code, error: v.error });
    return arRunRenameAndPinThread(v.t, argv[2] || "", argv[3] || "");
  }

  if (op === "poll_turn") {
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[3], wantAccount: argv[4], expectedSlug: argv[5], requireIdle: false, waitForEmail: false
    });
    if (!v.ok) {
      if (v.authBlocked) return JSON.stringify({ authBlocked: true, url: v.url || "" });
      return JSON.stringify({ ok: false, error_code: v.error_code, error: v.error, url: v.url || "" });
    }
    const pollExpr = argv[2];
    return v.t.execute({ javascript: `JSON.stringify((${pollExpr}))` });
  }

  if (op === "archive_thread") {
    const v = verifySafariWindowAndAccount(safari, {
      wantWin: argv[1], wantSlot: argv[6], wantAccount: argv[7], requireIdle: false, waitForEmail: true
    });
    if (!v.ok) {
      return JSON.stringify({ ok: false, authBlocked: !!v.authBlocked, error_code: v.error_code, error: (v.error_code ? (v.error_code + ": ") : "") + (v.error || "safari_archive_guard_failed") });
    }
    return arRunArchiveThread(v.t, (argv[2] || "").toLowerCase(), (argv[3] || "").toLowerCase(), (argv[4] || "notebook").toLowerCase(), (argv[5] || "").trim().toLowerCase());
  }

  return JSON.stringify({ ok: false, error: "unknown_jxa_op:" + op });
}"##,
);
