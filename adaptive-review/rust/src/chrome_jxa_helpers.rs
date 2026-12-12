//! Top-level helper functions spliced at compile time into `JXA_DISPATCH_SCRIPT`.
//! Keeps the single `&'static str` script intact while keeping each Rust source file well under 800 lines.

macro_rules! jxa_helpers_js {
    () => {
        r##"ObjC.import("Foundation");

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

function pickerShownLevel(label) {
  const s = String(label || "");
  for (const lvl of ["high", "medium", "low"]) {
    if (new RegExp("(^|[^a-z0-9])" + lvl + "([^a-z0-9]|$)", "i").test(s)) return lvl;
  }
  const m = s.match(/\s(高|中|低)[”"」]?\s*$/);
  if (m) return m[1] === "高" ? "high" : (m[1] === "中" ? "medium" : "low");
  return "";
}

function pickerHasThinkingLevel(label, lvl) {
  return pickerShownLevel(label) === lvl;
}

function selectThinkingInPicker(t, PICKER_JS, thinkingLvl) {
  const pickerNow = String(t.execute({ javascript: `(document.querySelector(${PICKER_JS})?.getAttribute('aria-label') || '')` }) || "");
  if (pickerHasThinkingLevel(pickerNow, thinkingLvl)) {
    dismissOverlayMenus(t);
    return { ok: true, alreadyActive: true };
  }
  const openThinkingSubmenu = () => {
    const opened = t.execute({ javascript: `(() => { const p = document.querySelector(${PICKER_JS}); if (!p) return "no_picker"; if (p.getAttribute('aria-expanded') !== 'true') p.click(); return "ok"; })()` });
    if (opened === "no_picker") return false;
    delay(0.35);
    t.execute({ javascript: `(() => { const th = Array.from(document.querySelectorAll('[role="menuitem"], [role="menuitemradio"]')).find(e => !e.disabled && e.getAttribute('aria-disabled') !== 'true' && /思考等级|thinking level/i.test((e.innerText || '') + ' ' + (e.getAttribute('aria-label') || ''))); if (th) { th.dispatchEvent(new MouseEvent('mouseenter', { bubbles: true })); th.dispatchEvent(new PointerEvent('pointerenter', { bubbles: true })); th.click(); } })()` });
    delay(0.35);
    return true;
  };
  if (!openThinkingSubmenu()) {
    dismissOverlayMenus(t);
    return { ok: false, error_code: "WEB_THINKING_UNAVAILABLE", error: "model_picker_not_found" };
  }
  const picked = t.execute({
    javascript: `(() => {
      const lvl = ${JSON.stringify(thinkingLvl)};
      const re = lvl === "high" ? /^((已选中|selected)\\s+)?(高|high)(\\s|$)/i : (lvl === "medium" ? /^((已选中|selected)\\s+)?(中|medium)(\\s|$)/i : /^((已选中|selected)\\s+)?(低|low)(\\s|$)/i);
      const hit = Array.from(document.querySelectorAll('[role="menuitemradio"], [role="menuitem"], [role="option"]'))
        .find(e => !e.disabled && e.getAttribute('aria-disabled') !== 'true' && re.test((e.innerText || '').trim()));
      if (!hit) return "missing";
      if (hit.getAttribute('aria-checked') !== 'true') hit.click();
      return "ok";
    })()`
  });
  delay(0.2);
  if (picked !== "ok") {
    dismissOverlayMenus(t);
    return { ok: false, error_code: "WEB_THINKING_UNAVAILABLE", error: "thinking_option_not_found:" + thinkingLvl };
  }
  const thinkingCheckedJs = (lvl) => `(() => { /*__arVerifyThinking*/
    const lvl = ${JSON.stringify(lvl)};
    const re = lvl === "high" ? /^((已选中|selected)\\s+)?(高|high)(\\s|$)/i : (lvl === "medium" ? /^((已选中|selected)\\s+)?(中|medium)(\\s|$)/i : /^((已选中|selected)\\s+)?(低|low)(\\s|$)/i);
    const hit = Array.from(document.querySelectorAll('[role="menuitemradio"], [role="option"]')).find(e => re.test((e.innerText || '').trim()));
    if (!hit) return "closed";
    return (hit.getAttribute('aria-checked') === 'true' || hit.getAttribute('aria-selected') === 'true') ? "checked" : "unchecked";
  })()`;
  let verified = false;
  let reopened = false;
  for (let attempt = 0; attempt < 4 && !verified; attempt++) {
    if (attempt > 0) delay(0.15);
    const outer = String(t.execute({ javascript: `(document.querySelector(${PICKER_JS})?.getAttribute('aria-label') || '')` }) || "");
    if (pickerShownLevel(outer) === thinkingLvl) { verified = true; break; }
    let st = t.execute({ javascript: thinkingCheckedJs(thinkingLvl) });
    if (st === "closed" && !reopened) {
      reopened = true;
      if (openThinkingSubmenu()) {
        st = t.execute({ javascript: thinkingCheckedJs(thinkingLvl) });
      }
    }
    if (st === "checked") verified = true;
  }
  dismissOverlayMenus(t);
  return verified ? { ok: true } : { ok: false, error_code: "WEB_THINKING_UNAVAILABLE", error: "thinking_switch_unverified:" + thinkingLvl };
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
        if (tok === lower || tok === stem) {
          full.push(tok);
        } else if (isEllipsis(tok)) {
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
"##
    };
}

pub(crate) use jxa_helpers_js;
