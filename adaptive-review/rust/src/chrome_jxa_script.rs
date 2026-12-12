//! Parameterized JXA (`osascript -l JavaScript`) dispatch script for Google Chrome Gemini driving.
//! All dynamic inputs arrive strictly through `argv` (`function run(argv)`) to prevent script injection.

pub const JXA_DISPATCH_SCRIPT: &str = r##"ObjC.import("Foundation");

function hasHttpsHost(u, host) {
  const escaped = host.replace(/\./g, "\\.");
  return new RegExp("^https://" + escaped + "(?:[/?#]|$)", "i").test(String(u || "").trim());
}

function extractAppSlug(u) {
  const clean = String(u || "").trim().split("#")[0].split("?")[0].replace(/\/+$/, "");
  if (!hasHttpsHost(clean, "gemini.google.com")) return "";
  const m = clean.match(/^https:\/\/gemini\.google\.com(?:\/u\/\d+)?\/app\/([A-Za-z0-9_-]+)$/i);
  return m ? m[1].toLowerCase() : "";
}

function normalizeModelKw(raw) {
  const lower = String(raw || "").trim().toLowerCase();
  for (const tier of ["carbon", "neon", "hydrogen", "argon"]) {
    if (new RegExp("(^|[^a-z0-9])" + tier + "([^a-z0-9]|$)", "i").test(lower)) return tier;
  }
  return lower;
}

function waitTabReady(t, sel) {
  for (let i = 0; i < 40; i++) {
    delay(0.2);
    try {
      if (!t.loading()) {
        const ok = t.execute({ javascript: `!!document.querySelector(${JSON.stringify(sel)})` });
        if (ok === true || ok === "true") break;
      }
    } catch (_) {}
  }
}

function dismissOverlayMenus(t) {
  try {
    t.execute({ javascript: `(() => { for (let i = 0; i < 3; i++) { const bd = document.querySelector('.cdk-overlay-backdrop-showing, .cdk-overlay-backdrop'); const menu = document.querySelector('[role="menu"], .mat-mdc-menu-panel'); if (!bd && !menu) break; document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', code: 'Escape', bubbles: true })); if (bd) bd.click(); } })()` });
  } catch (_) {}
}

function selectThinkingInPicker(t, PICKER_JS, thinkingLvl) {
  const wantZh = thinkingLvl === "high" ? "高" : (thinkingLvl === "medium" ? "中" : "低");
  const pickerNow = String(t.execute({ javascript: `(document.querySelector(${PICKER_JS})?.getAttribute('aria-label') || '')` }) || "");
  if (pickerNow.includes(wantZh) || new RegExp("(^|[^a-z0-9])" + thinkingLvl + "([^a-z0-9]|$)", "i").test(pickerNow)) {
    dismissOverlayMenus(t);
    return { ok: true, alreadyActive: true };
  }
  const opened = t.execute({ javascript: `(() => { const p = document.querySelector(${PICKER_JS}); if (!p) return "no_picker"; if (p.getAttribute('aria-expanded') !== 'true') p.click(); return "ok"; })()` });
  if (opened === "no_picker") return { ok: false, error_code: "WEB_THINKING_UNAVAILABLE", error: "model_picker_not_found" };
  delay(0.35);
  t.execute({ javascript: `(() => { const th = Array.from(document.querySelectorAll('[role="menuitem"], [role="menuitemradio"]')).find(e => /思考等级|thinking level/i.test((e.innerText || '') + ' ' + (e.getAttribute('aria-label') || ''))); if (th) { th.dispatchEvent(new MouseEvent('mouseenter', { bubbles: true })); th.dispatchEvent(new PointerEvent('pointerenter', { bubbles: true })); th.click(); } })()` });
  delay(0.35);
  const picked = t.execute({
    javascript: `(() => {
      const lvl = ${JSON.stringify(thinkingLvl)};
      const re = lvl === "high" ? /^((已选中|selected)\\s+)?(高|high)(\\s|$)/i : (lvl === "medium" ? /^((已选中|selected)\\s+)?(中|medium)(\\s|$)/i : /^((已选中|selected)\\s+)?(低|low)(\\s|$)/i);
      const hit = Array.from(document.querySelectorAll('[role="menuitemradio"], [role="menuitem"], [role="option"]')).find(e => re.test((e.innerText || '').trim()));
      if (!hit) return "missing";
      if (hit.getAttribute('aria-checked') !== 'true') hit.click();
      return "ok";
    })()`
  });
  delay(0.25);
  dismissOverlayMenus(t);
  return picked === "ok" ? { ok: true } : { ok: false, error_code: "WEB_THINKING_UNAVAILABLE", error: "thinking_option_not_found:" + thinkingLvl };
}

function arSampleAttachmentPreviews(markPre) {
  const EXCLUDE_SEL = 'user-query, model-response, nav, mat-sidenav, conversations-list, [role="navigation"], a[href*="/app/"]';
  const ROOT_SEL = 'uploader-file-preview, gem-attachment, [data-test-id*="file-preview" i]';
  const roots = Array.from(document.querySelectorAll(ROOT_SEL))
    .filter(el => !el.closest(EXCLUDE_SEL) && !(el.parentElement && el.parentElement.closest(ROOT_SEL)));
  return roots.map(el => {
    const parts = [el.getAttribute('aria-label') || '', el.innerText || ''];
    el.querySelectorAll('[aria-label]').forEach(c => parts.push(c.getAttribute('aria-label') || ''));
    const label = parts.join('\n');
    if (markPre) el.setAttribute('data-ar-pre-label', label);
    const pre = el.getAttribute('data-ar-pre-label');
    return { isNew: pre === null, preLabel: pre === null ? '' : pre, label };
  });
}

// @@AR_ATTACH_VERDICT_BEGIN@@
function arAttachmentMountVerdict(items, fname, spinner) {
  if (spinner) return "uploading";
  const lower = String(fname || "").trim().toLowerCase();
  const stem = lower.replace(/\.md$/i, "");
  if (!stem) return "no";
  const stripPrefix = s => String(s || "")
    .replace(/^\s*(close|remove|移除|删除附件)\s+/i, "")
    .replace(/\s*(\.\.\.|…)\s*/g, "...")
    .trim()
    .toLowerCase();
  const isEllipsis = s => /\.\.\.|…/.test(s);
  const ellipsisOk = s => {
    const parts = s.split(/\.\.\.|…/);
    if (parts.length !== 2) return false;
    const head = parts[0].trim();
    const tail = parts[1].trim().replace(/\.md$/i, "");
    return head.length >= 4 && tail.length >= 4
      && head.length + tail.length <= stem.length
      && stem.startsWith(head) && stem.endsWith(tail);
  };
  const extractFileTokens = raw => {
    const full = [];
    const ell = [];
    for (const rawLine of String(raw || "").split(/\n+/)) {
      const line = stripPrefix(rawLine);
      if (!line) continue;
      for (const tok of line.split(/\s+/)) {
        if (!tok) continue;
        if (isEllipsis(tok)) {
          ell.push(tok);
        } else if (/^[^\s\/\\]+\.md$/i.test(tok) || (/^[a-z0-9][a-z0-9._-]*$/i.test(tok) && /[-_]/.test(tok) && tok.length >= stem.length)) {
          full.push(tok);
        }
      }
    }
    return { full, ell, sig: [...new Set([...full, ...ell])].sort().join("|") };
  };
  for (const it of (items || [])) {
    if (!it) continue;
    const cur = extractFileTokens(it.label);
    if (!cur.sig) continue;
    if (!it.isNew) {
      const pre = extractFileTokens(it.preLabel);
      if (pre.sig === cur.sig) continue;
    }
    if (cur.full.length > 0) {
      if (cur.full.every(t => t === lower || t === stem)) return "yes";
      continue;
    }
    if (cur.ell.some(ellipsisOk)) return "yes";
  }
  return "no";
}
// @@AR_ATTACH_VERDICT_END@@

function isAppleEventsDisabledErr(e) {
  const msg = String((e && e.message) || e || "");
  const lower = msg.toLowerCase();
  return msg.includes("允许 Apple 事件中的 JavaScript")
    || lower.includes("allow javascript from apple events")
    || (lower.includes("javascript") && msg.includes("12"));
}

function findTab(chrome, winId, tabId) {
  const w = chrome.windows.byId(winId);
  const tabs = w.tabs();
  for (let i = 0; i < tabs.length; i++) {
    if (String(tabs[i].id()) === String(tabId)) {
      const _ = tabs[i].url();
      return { w, t: tabs[i], tabIndexOneBased: i + 1, tabCount: tabs.length };
    }
  }
  const t = w.tabs.byId(tabId);
  const _ = t.url();
  return { w, t, tabIndexOneBased: 1, tabCount: tabs.length };
}

function readTabAuthAndEmails(t) {
  const raw = t.execute({
    javascript: `JSON.stringify((() => {
      const hasUi = !!document.querySelector('[contenteditable="true"], rich-textarea, model-response');
      const hasCaptcha = !!document.querySelector('iframe[src*="recaptcha" i], #captcha-form, [data-sitekey]');
      const hasSignInLink = !!document.querySelector('a[href*="accounts.google.com/ServiceLogin" i], a[href*="accounts.google.com/signin" i]');
      const hasSignInBtn = !hasUi && Array.from(document.querySelectorAll('a, button')).some(e => {
        const s = ((e.innerText || '') + ' ' + (e.getAttribute('aria-label') || '')).trim();
        return /^(登录|sign in)$/i.test(s) && e.getClientRects().length > 0;
      });
      const acctNodes = Array.from(document.querySelectorAll(
        'a[href*="SignOutOptions" i], [aria-label*="Google 账号"], [aria-label*="Google 帐号"], [aria-label*="Google Account" i]'
      ));
      const emails = acctNodes
        .map(e => (e.getAttribute('aria-label') || '') + ' ' + (e.innerText || ''))
        .filter(s => s.includes('@'));
      const busyGenerating = Array.from(document.querySelectorAll('button')).some(b => {
        if (b.disabled || b.getAttribute('aria-disabled') === 'true' || b.getClientRects().length === 0) return false;
        const s = ((b.getAttribute('aria-label') || '') + ' ' + (b.innerText || '')).trim();
        if (s.includes('更多选项') || /more options/i.test(s)) return false;
        return /停止回答|停止生成|立即回答|stop response|stop generating|answer now/i.test(s)
          || /^(停止|stop)$/i.test(s);
      });
      return {
        hasUi,
        pageAuthBlocked: hasCaptcha || hasSignInLink || hasSignInBtn,
        emails,
        busyGenerating
      };
    })())`
  });
  return JSON.parse(raw);
}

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
    const PICKER_JS = `'button[aria-label*="模式选择器"], button[aria-label*="mode picker" i], button[aria-label*="model" i]'`;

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

    const curPicker = String(t.execute({ javascript: `(document.querySelector(${PICKER_JS})?.getAttribute('aria-label') || '')` }) || "");
    if (!curPicker.toLowerCase().includes(modelKw)) {
      t.execute({ javascript: `(() => { document.querySelector(${PICKER_JS})?.click(); })()` });
      delay(0.35);
      const modelHit = t.execute({ javascript: `(() => { const kw = ${JSON.stringify(modelKw)}; const hit = Array.from(document.querySelectorAll('[role="menuitemradio"], [role="menuitem"], [role="option"]')).find(e => ((e.innerText || '') + ' ' + (e.getAttribute('aria-label') || '')).toLowerCase().includes(kw)); if (!hit) return "missing"; hit.click(); return "ok"; })()` });
      delay(0.3);
      dismissOverlayMenus(t);
      if (modelHit !== "ok") return JSON.stringify({ ok: false, error_code: "WEB_MODEL_UNAVAILABLE", error: "model_option_not_found:" + modelKw });
      const afterPicker = String(t.execute({ javascript: `(document.querySelector(${PICKER_JS})?.getAttribute('aria-label') || '')` }) || "");
      if (afterPicker && !afterPicker.toLowerCase().includes(modelKw)) return JSON.stringify({ ok: false, error_code: "WEB_MODEL_UNAVAILABLE", error: "model_unverified:" + modelKw });
    }

    if (!wantTask && ["high", "medium", "low"].includes(thinkingLvl)) {
      const thRes = selectThinkingInPicker(t, PICKER_JS, thinkingLvl);
      if (!thRes.ok) return JSON.stringify(thRes);
    }
    dismissOverlayMenus(t);
    const finalPicker = t.execute({ javascript: `(document.querySelector(${PICKER_JS})?.getAttribute('aria-label') || '')` });
    return JSON.stringify({ ok: true, url: t.url() || "", picker: finalPicker });
  }

  if (op === "set_thinking") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    const thinkingLvl = (argv[3] || "").trim().toLowerCase();
    const PICKER_JS = `'button[aria-label*="模式选择器"], button[aria-label*="mode picker" i], button[aria-label*="model" i]'`;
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
    const bundlePath = argv[3];
    const fileName = argv[4];
    const nsData = $.NSData.dataWithContentsOfFile(bundlePath);
    if (!nsData || nsData.isNil()) {
      return JSON.stringify({ ok: false, error: "failed_reading_bundle_file" });
    }
    const b64 = ObjC.unwrap(nsData.base64EncodedStringWithOptions(0));
    const mountRaw = t.execute({
      javascript: `(() => {
        ${arSampleAttachmentPreviews.toString()}
        const prePreviews = arSampleAttachmentPreviews(true).length;
        const b64 = ${JSON.stringify(b64)};
        const fname = ${JSON.stringify(fileName)};
        const bin = atob(b64);
        const bytes = new Uint8Array(bin.length);
        for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
        const file = new File([bytes], fname, { type: "text/markdown" });
        const mdInputs = Array.from(document.querySelectorAll('input[type="file"][accept*=".md"]'));
        const docFallback = Array.from(document.querySelectorAll('input[type="file"]'))
          .find(el => !String(el.getAttribute('accept') || '').startsWith('image/'));
        const target = mdInputs[mdInputs.length - 1] || docFallback;
        if (!target) return JSON.stringify({ ok: false, error: "no_document_file_input" });
        const dt = new DataTransfer();
        dt.items.add(file);
        target.files = dt.files;
        target.dispatchEvent(new Event("change", { bubbles: true }));
        return JSON.stringify({ ok: true, bytes: bytes.length, prePreviews });
      })()`
    });
    const mountObj = JSON.parse(mountRaw);
    if (!mountObj.ok) return mountRaw;

    let attached = false;
    for (let i = 0; i < 40; i++) {
      delay(0.25);
      const chk = t.execute({
        javascript: `(() => {
          ${arSampleAttachmentPreviews.toString()}
          ${arAttachmentMountVerdict.toString()}
          const EXCLUDE_SEL = 'user-query, model-response, nav, mat-sidenav, conversations-list, [role="navigation"], a[href*="/app/"]';
          const spinner = Array.from(document.querySelectorAll('mat-progress-spinner, mat-spinner, [role="progressbar"]'))
            .some(el => !el.closest(EXCLUDE_SEL) && el.getClientRects().length > 0);
          return arAttachmentMountVerdict(arSampleAttachmentPreviews(false), ${JSON.stringify(fileName)}, spinner);
        })()`
      });
      if (chk === "yes") {
        attached = true;
        break;
      }
    }
    dismissOverlayMenus(t);
    return JSON.stringify({ ok: attached, attached, error: attached ? "" : "composer_attachment_chip_timeout" });
  }

  if (op === "insert_prompt") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    const skillHandle = (argv[3] || "").trim();
    const fullPrompt = argv[4] || "";
    const skillName = skillHandle.replace(/^@+/, "");

    const hasEd = t.execute({ javascript: `!!document.querySelector('[contenteditable="true"]')` });
    if (hasEd !== true && hasEd !== "true") {
      return JSON.stringify({ ok: false, error: "composer_not_found" });
    }
    const qBefore = Number(t.execute({ javascript: `document.querySelectorAll('user-query').length` }) || 0);
    let hasChip = false;

    const placeCaretAndInsertJs = (txt, clearFirst) => `(() => {
      const ed = document.querySelector('[contenteditable="true"]');
      if (!ed) return false;
      ed.focus();
      const sel = window.getSelection();
      const range = document.createRange();
      range.selectNodeContents(ed);
      if (!${clearFirst ? "true" : "false"}) range.collapse(false);
      sel.removeAllRanges();
      sel.addRange(range);
      if (${clearFirst ? "true" : "false"}) document.execCommand("delete", false, null);
      document.execCommand("insertText", false, ${JSON.stringify(txt)});
      return (ed.innerText || '').trim().length > 0;
    })()`;

    if (skillHandle.startsWith("@") && skillName.length > 0) {
      t.execute({ javascript: placeCaretAndInsertJs("@", true) });
      for (let i = 0; i < 10; i++) {
        delay(0.18);
        const clicked = t.execute({
          javascript: `(() => {
            const sk = ${JSON.stringify(skillName.toLowerCase())};
            const items = Array.from(document.querySelectorAll('[role="menuitem"], [role="option"]'));
            const hit = items.find(e => (e.innerText || '').toLowerCase().includes(sk));
            if (hit) { hit.click(); return "yes"; }
            return "no";
          })()`
        });
        if (clicked === "yes") break;
      }
      delay(0.25);
      const idx = fullPrompt.indexOf(skillHandle);
      const cleaned = (idx >= 0
        ? (fullPrompt.slice(0, idx) + fullPrompt.slice(idx + skillHandle.length))
        : fullPrompt).trimStart();
      const appendRes = t.execute({
        javascript: `(() => {
          const ed = document.querySelector('[contenteditable="true"]');
          if (!ed || !ed.querySelector('[data-at-mention-chip="true"]')) {
            return JSON.stringify({ hasChip: false, nonEmpty: false });
          }
          ed.focus();
          const sel = window.getSelection();
          const range = document.createRange();
          range.selectNodeContents(ed);
          range.collapse(false);
          sel.removeAllRanges();
          sel.addRange(range);
          document.execCommand("insertText", false, ${JSON.stringify(" " + cleaned)});
          return JSON.stringify({ hasChip: true, nonEmpty: (ed.innerText || '').trim().length > 1 });
        })()`
      });
      const parsedAppend = JSON.parse(appendRes);
      hasChip = !!(parsedAppend.hasChip && parsedAppend.nonEmpty);
    }

    if (!hasChip) {
      t.execute({ javascript: placeCaretAndInsertJs(fullPrompt, true) });
      const nonEmpty = t.execute({
        javascript: `(() => {
          const ed = document.querySelector('[contenteditable="true"]');
          if (!ed) return false;
          if ((ed.innerText || '').trim().length > 0) return true;
          ed.textContent = ${JSON.stringify(fullPrompt)};
          ed.dispatchEvent(new InputEvent('input', { bubbles: true, data: ${JSON.stringify(fullPrompt)}, inputType: 'insertText' }));
          return (ed.innerText || '').trim().length > 0;
        })()`
      });
      if (nonEmpty !== true && nonEmpty !== "true") {
        return JSON.stringify({ ok: false, error: "composer_empty_after_insert" });
      }
    }
    dismissOverlayMenus(t);
    return JSON.stringify({ ok: true, hasChip, queryCountBefore: qBefore });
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
    const threadTag = (argv[3] || "").toLowerCase();
    const urlSlug = (argv[4] || "").toLowerCase();
    const fallbackMode = (argv[5] || "notebook").toLowerCase();
    const projectName = (argv[6] || "").trim().toLowerCase();

    t.execute({
      javascript: `(() => {
        if (document.querySelectorAll('a[href*="/app/"]').length === 0) {
          const toggle = document.querySelector(
            'button[aria-label*="主菜单"], button[aria-label*="打开边栏"], button[aria-label*="Main menu" i], [data-test-id="side-nav-menu-button"]'
          );
          if (toggle && toggle.getAttribute('aria-expanded') !== 'true') toggle.click();
        }
      })()`
    });
    for (let w = 0; w < 12; w++) {
      if (Number(t.execute({ javascript: `document.querySelectorAll('a[href*="/app/"]').length` }) || 0) > 0) break;
      delay(0.25);
    }

    let opened = "absent";
    for (let attempt = 0; attempt < 3; attempt++) {
      opened = t.execute({
        javascript: `(() => {
          const slug = ${JSON.stringify(urlSlug)};
          const tag = ${JSON.stringify(threadTag)};
          const appLinks = Array.from(document.querySelectorAll('a[href*="/app/"]'));
          const allLinks = appLinks.length > 0 ? appLinks : Array.from(document.querySelectorAll('a'));
          const slugRe = slug ? new RegExp("/app/" + slug.replace(/[.*+?^\${}()|[\\]\\\\]/g, "\\\\$&") + "(?:[/?#]|$)", "i") : null;
          const hit = (slugRe && appLinks.find(a => slugRe.test(a.getAttribute('href') || '')))
            || (tag && allLinks.find(a => (a.innerText || '').toLowerCase().includes(tag)));
          if (!hit) return "absent";
          hit.dispatchEvent(new MouseEvent('mouseenter', { bubbles: true }));
          hit.dispatchEvent(new PointerEvent('pointerenter', { bubbles: true }));
          hit.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
          let row = hit.parentElement;
          for (let i = 0; i < 5 && row; i++) {
            const threadAnchors = row.querySelectorAll('a[href*="/app/"]');
            if (threadAnchors.length > 1) break;
            row.dispatchEvent(new MouseEvent('mouseenter', { bubbles: true }));
            row.dispatchEvent(new PointerEvent('pointerenter', { bubbles: true }));
            const btn = row.querySelector('button[aria-label*="更多选项"], button[aria-label*="More options" i]');
            if (btn) { btn.click(); return "opened"; }
            row = row.parentElement;
          }
          return "no_more_btn";
        })()`
      });
      if (opened === "opened" || opened === "absent") break;
      delay(0.2);
    }
    if (opened === "absent") return JSON.stringify({ ok: true, action: "already_absent_from_sidebar" });
    if (opened !== "opened") return JSON.stringify({ ok: false, error: "failed_opening_sidebar_more_menu" });
    delay(0.35);
    const menuAct = t.execute({
      javascript: `(() => {
        const fb = ${JSON.stringify(fallbackMode)};
        const items = Array.from(document.querySelectorAll('[role="menuitem"], button'));
        const arch = items.find(e => e.getAttribute('role') === 'menuitem' && /^(归档|archive)(\\s|$)/i.test((e.innerText || '').trim()));
        if (arch) { arch.click(); return "archived"; }
        if (fb === "notebook") {
          const nb = items.find(e => /添加至笔记本|添加到笔记本|移至笔记本|add to notebook|move to notebook/i.test((e.innerText || '') + ' ' + (e.getAttribute('aria-label') || '')));
          if (nb) { nb.click(); return "open_notebook"; }
          return "missing_notebook_menu";
        }
        if (fb === "skip") return "skip";
        const del = items.find(e => e.getAttribute('role') === 'menuitem' && /^(删除|delete)(\\s|$)/i.test((e.innerText || '').trim()));
        if (del) { del.click(); return "confirm_delete"; }
        return "missing_action";
      })()`
    });
    if (menuAct === "archived") { delay(0.4); return JSON.stringify({ ok: true, action: "archived" }); }
    if (menuAct === "skip") return JSON.stringify({ ok: true, action: "archive_unavailable_skipped" });
    if (menuAct === "missing_notebook_menu") {
      dismissOverlayMenus(t);
      return JSON.stringify({ ok: false, error: "add_to_notebook_menuitem_not_found" });
    }
    if (menuAct === "open_notebook") {
      const closeDlgJs = `(() => { const c = document.querySelector('button[aria-label*="关闭"], button[mat-dialog-close]'); if (c) c.click(); })()`;
      let dlgReady = false;
      for (let i = 0; i < 12; i++) {
        delay(0.25);
        if (t.execute({ javascript: `!!document.querySelector('move-to-project-dialog, mat-dialog-container [role="option"], [role="dialog"] mat-list-option, [role="dialog"] [role="option"]')` })) {
          dlgReady = true; break;
        }
      }
      if (!dlgReady) {
        t.execute({ javascript: closeDlgJs }); dismissOverlayMenus(t);
        return JSON.stringify({ ok: false, error: "target_notebook_not_found:" + projectName });
      }
      const pickRes = t.execute({
        javascript: `(() => {
          const proj = ${JSON.stringify(projectName)};
          const dlg = document.querySelector('move-to-project-dialog, mat-dialog-container, [role="dialog"]');
          if (!dlg) return "no_dlg";
          const opts = Array.from(dlg.querySelectorAll('mat-list-option, [role="option"]'));
          const norm = (el) => (el.innerText || '').trim().toLowerCase();
          const hit = (proj && opts.find(el => norm(el) === proj)) || opts.find(el => norm(el) === "other-reviews");
          if (!hit) return "missing";
          hit.click();
          return "clicked";
        })()`
      });
      if (pickRes !== "clicked") {
        t.execute({ javascript: closeDlgJs }); dismissOverlayMenus(t);
        return JSON.stringify({ ok: false, error: "target_notebook_not_found:" + projectName });
      }
      delay(0.4);
      t.execute({
        javascript: `(() => {
          const dlg = document.querySelector('move-to-project-dialog, mat-dialog-container, [role="dialog"]');
          if (!dlg) return;
          const btn = Array.from(dlg.querySelectorAll('button')).find(b => /^(移动|添加|确认|保存|确定|move|add|confirm|save)(\\s|$)/i.test((b.innerText || '').trim()));
          if (btn) btn.click();
        })()`
      });
      for (let i = 0; i < 10; i++) {
        if (!t.execute({ javascript: `!!document.querySelector('move-to-project-dialog, mat-dialog-container, [role="dialog"]')` })) {
          return JSON.stringify({ ok: true, action: "moved_to_notebook" });
        }
        delay(0.25);
      }
      t.execute({ javascript: closeDlgJs }); dismissOverlayMenus(t);
      return JSON.stringify({ ok: false, error: "notebook_move_dialog_did_not_close" });
    }
    if (menuAct === "confirm_delete") {
      delay(0.35);
      const confirmed = t.execute({
        javascript: `(() => {
          const dlg = document.querySelector('mat-dialog-container, [role="dialog"]');
          if (!dlg) return "no_dlg";
          const btn = Array.from(dlg.querySelectorAll('button')).find(b => /^(删除|确认|delete|confirm)(\\s|$)/i.test((b.innerText || '').trim()));
          if (btn) { btn.click(); return "yes"; }
          return "no_btn";
        })()`
      });
      if (confirmed === "yes") { delay(0.5); return JSON.stringify({ ok: true, action: "deleted" }); }
      return JSON.stringify({ ok: false, error: "failed_confirming_delete_dialog" });
    }
    return JSON.stringify({ ok: false, error: "archive_or_delete_menuitem_not_found" });
  }

  return JSON.stringify({ ok: false, error: "unknown_jxa_op:" + op });
}"##;
