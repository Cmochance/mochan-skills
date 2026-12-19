//! Top-level helper functions spliced at compile time into `JXA_DISPATCH_SCRIPT` and
//! `SAFARI_JXA_DISPATCH_SCRIPT`. Keeps each Rust source file well under 800 lines.

macro_rules! jxa_helpers_js {
    () => {
        r##"ObjC.import("Foundation");

const PICKER_JS = `'button[aria-label*="模式选择器"], button[aria-label*="mode picker" i], button[aria-label*="model" i], [data-test-id="bard-mode-menu-button"]'`;

const MODEL_TIER_ALIASES = {
  carbon: ["carbon", "碳"],
  neon: ["neon", "氖"],
  helium: ["helium", "氦"],
  hydrogen: ["hydrogen", "氢"],
  argon: ["argon", "氩"]
};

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

function textMatchesAliasToken(textLower, tok) {
  if (!tok) return false;
  if (/^[a-z0-9]+$/i.test(tok)) {
    return new RegExp("(^|[^a-z0-9])" + tok + "([^a-z0-9]|$)", "i").test(textLower);
  }
  return textLower.includes(tok);
}

function normalizeModelKw(raw) {
  const lower = String(raw || "").trim().toLowerCase();
  for (const canon of Object.keys(MODEL_TIER_ALIASES)) {
    const list = MODEL_TIER_ALIASES[canon];
    if (list.some(al => textMatchesAliasToken(lower, al))) return canon;
  }
  return lower;
}

function textMatchesModelKw(text, modelKw) {
  const lower = String(text || "").toLowerCase();
  const canon = normalizeModelKw(modelKw);
  if (!canon) return false;
  const list = MODEL_TIER_ALIASES[canon] || [canon];
  return list.some(al => textMatchesAliasToken(lower, al));
}

function normalizeComposerReadback(raw, skillHandle) {
  let s = String(raw || "").replace(/\uFEFF/g, "");
  const sh = String(skillHandle || "").trim();
  if (sh.startsWith("@") && sh.length > 1) {
    const bare = sh.slice(1);
    s = s.split(sh).join(bare);
  }
  return s.replace(/[\s\u00A0]+/g, " ").trim();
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

function selectModelInPicker(t, pickerSelJs, rawModelKw) {
  const modelKw = normalizeModelKw(rawModelKw);
  const aliasesJson = JSON.stringify(MODEL_TIER_ALIASES);
  const readPickerLabel = () => String(t.execute({
    javascript: `(() => { const p = document.querySelector(${pickerSelJs}); return p ? ((p.getAttribute('aria-label') || '') + ' ' + (p.innerText || '')).trim() : ''; })()`
  }) || "");
  const curLabel = readPickerLabel();
  if (curLabel && textMatchesModelKw(curLabel, modelKw)) {
    return { ok: true, alreadyActive: true, picker: curLabel };
  }
  let lastSeen = [];
  let clicked = false;
  for (let expandTry = 0; expandTry < 2 && !clicked; expandTry++) {
    const opened = t.execute({
      javascript: `(() => { const p = document.querySelector(${pickerSelJs}); if (!p) return "no_picker"; p.click(); return "ok"; })()`
    });
    if (opened === "no_picker") {
      dismissOverlayMenus(t);
      return { ok: false, error_code: "WEB_MODEL_UNAVAILABLE", error: "model_picker_not_found:" + modelKw };
    }
    delay(0.35);
    const pickRaw = t.execute({
      javascript: `(() => {
        const ALIASES = ${aliasesJson};
        const kw = ${JSON.stringify(modelKw)};
        const toks = ALIASES[kw] || [kw];
        const matchTok = (txt, tok) => /^[a-z0-9]+$/i.test(tok)
          ? new RegExp("(^|[^a-z0-9])" + tok + "([^a-z0-9]|$)", "i").test(txt)
          : txt.includes(tok);
        const items = Array.from(document.querySelectorAll('[role="menuitemradio"], [role="menuitem"], [role="option"]'));
        const seen = items.slice(0, 6).map(e => ((e.innerText || '') || (e.getAttribute('aria-label') || '')).replace(/\s+/g, ' ').trim().slice(0, 32)).filter(Boolean);
        const hit = items.find(e => {
          const combined = ((e.innerText || '') + ' ' + (e.getAttribute('aria-label') || '')).toLowerCase();
          return toks.some(tk => matchTok(combined, tk));
        });
        if (!hit) return JSON.stringify({ status: "missing", seen });
        hit.click();
        return JSON.stringify({ status: "ok", seen });
      })()`
    });
    let parsed = { status: "missing", seen: [] };
    if (pickRaw === "ok") {
      parsed = { status: "ok", seen: [] };
    } else {
      try { parsed = JSON.parse(String(pickRaw || "{}")); } catch (_) {}
    }
    if (Array.isArray(parsed.seen) && parsed.seen.length > 0) lastSeen = parsed.seen;
    if (parsed.status === "ok") {
      clicked = true;
      break;
    }
    dismissOverlayMenus(t);
    delay(0.15);
  }
  delay(0.3);
  dismissOverlayMenus(t);
  if (!clicked) {
    const seenStr = lastSeen.join(", ");
    return {
      ok: false,
      error_code: "WEB_MODEL_UNAVAILABLE",
      error: "model_option_not_found:" + modelKw + " (seen: " + seenStr + ")"
    };
  }
  for (let attempt = 0; attempt < 4; attempt++) {
    if (attempt > 0) delay(0.15);
    const afterLabel = readPickerLabel();
    if (afterLabel && textMatchesModelKw(afterLabel, modelKw)) {
      return { ok: true, alreadyActive: false, picker: afterLabel };
    }
  }
  return { ok: false, error_code: "WEB_MODEL_UNAVAILABLE", error: "model_unverified:" + modelKw };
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

function selectThinkingInPicker(t, pickerSelJs, thinkingLvl) {
  const pickerNow = String(t.execute({ javascript: `(document.querySelector(${pickerSelJs})?.getAttribute('aria-label') || '')` }) || "");
  if (pickerHasThinkingLevel(pickerNow, thinkingLvl)) {
    dismissOverlayMenus(t);
    return { ok: true, alreadyActive: true };
  }
  const openThinkingSubmenu = () => {
    const opened = t.execute({ javascript: `(() => { const p = document.querySelector(${pickerSelJs}); if (!p) return "no_picker"; if (p.getAttribute('aria-expanded') !== 'true') p.click(); return "ok"; })()` });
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
    const outer = String(t.execute({ javascript: `(document.querySelector(${pickerSelJs})?.getAttribute('aria-label') || '')` }) || "");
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
    || msg.includes("允许来自 Apple 事件的 JavaScript")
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

function arRunUploadDatatransfer(t, bundlePath, fileName) {
  const nsData = $.NSData.dataWithContentsOfFile(bundlePath);
  if (!nsData || nsData.isNil()) return JSON.stringify({ ok: false, error: "failed_reading_bundle_file" });
  const b64 = ObjC.unwrap(nsData.base64EncodedStringWithOptions(0));
  const clearedCount = Number(t.execute({
    javascript: `(() => {
      const EXCLUDE_SEL = 'user-query, model-response, nav, mat-sidenav, conversations-list, [role="navigation"], a[href*="/app/"]';
      const ROOT_SEL = 'uploader-file-preview, gem-attachment, [data-test-id*="file-preview" i]';
      const previews = Array.from(document.querySelectorAll(ROOT_SEL))
        .filter(el => !el.closest(EXCLUDE_SEL) && !(el.parentElement && el.parentElement.closest(ROOT_SEL)));
      let clicked = 0;
      for (const p of previews) {
        const btn = p.querySelector('button[aria-label*="close" i], button[aria-label*="remove" i], button[aria-label*="移除"], button[aria-label*="删除"]');
        if (btn) { btn.click(); clicked++; }
      }
      return clicked;
    })()`
  }) || 0);
  if (clearedCount > 0) {
    for (let c = 0; c < 8; c++) {
      delay(0.15);
      const rem = Number(t.execute({
        javascript: `(() => {
          const EXCLUDE_SEL = 'user-query, model-response, nav, mat-sidenav, conversations-list, [role="navigation"], a[href*="/app/"]';
          const ROOT_SEL = 'uploader-file-preview, gem-attachment, [data-test-id*="file-preview" i]';
          return Array.from(document.querySelectorAll(ROOT_SEL))
            .filter(el => !el.closest(EXCLUDE_SEL) && !(el.parentElement && el.parentElement.closest(ROOT_SEL))).length;
        })()`
      }) || 0);
      if (rem === 0) break;
    }
  }
  const mountRaw = t.execute({
    javascript: `(() => {
      ${arSampleAttachmentPreviews.toString()}
      const prePreviews = arSampleAttachmentPreviews(true).length;
      const b64 = ${JSON.stringify(b64)}, fname = ${JSON.stringify(fileName)};
      const bin = atob(b64), bytes = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
      const file = new File([bytes], fname, { type: "text/markdown" });
      const mdInputs = Array.from(document.querySelectorAll('input[type="file"][accept*=".md"]'));
      const docFallback = Array.from(document.querySelectorAll('input[type="file"]')).find(el => !String(el.getAttribute('accept') || '').startsWith('image/'));
      const target = mdInputs[mdInputs.length - 1] || docFallback;
      if (!target) return JSON.stringify({ ok: false, error: "no_document_file_input" });
      const dt = new DataTransfer(); dt.items.add(file); target.files = dt.files;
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
        const spinner = Array.from(document.querySelectorAll('mat-progress-spinner, mat-spinner, [role="progressbar"]')).some(el => !el.closest(EXCLUDE_SEL) && el.getClientRects().length > 0);
        return arAttachmentMountVerdict(arSampleAttachmentPreviews(false), ${JSON.stringify(fileName)}, spinner);
      })()`
    });
    if (chk === "yes") { attached = true; break; }
  }
  dismissOverlayMenus(t);
  return JSON.stringify({ ok: attached, attached, error: attached ? "" : "composer_attachment_chip_timeout" });
}

function arRunInsertPrompt(t, skillHandle, fullPrompt) {
  const skillName = skillHandle.replace(/^@+/, "");
  const hasEd = t.execute({ javascript: `!!document.querySelector('[contenteditable="true"]')` });
  if (hasEd !== true && hasEd !== "true") return JSON.stringify({ ok: false, error: "composer_not_found" });
  const counts = JSON.parse(String(t.execute({
    javascript: `JSON.stringify((() => {
      const mr = document.querySelectorAll('model-response');
      const mCnt = mr.length > 0 ? mr.length : document.querySelectorAll('message-content, [data-message-author-role="model"]').length;
      return { q: document.querySelectorAll('user-query').length, m: mCnt };
    })())`
  }) || '{"q":0,"m":0}'));
  const qBefore = Number(counts.q || 0);
  const mrBefore = Number(counts.m || 0);
  let hasChip = false;

  const placeCaretAndInsertJs = (txt, clearFirst) => `(() => {
    const ed = document.querySelector('[contenteditable="true"]'); if (!ed) return false;
    ed.focus(); const sel = window.getSelection(), range = document.createRange();
    range.selectNodeContents(ed); if (!${clearFirst ? "true" : "false"}) range.collapse(false);
    sel.removeAllRanges(); sel.addRange(range);
    if (${clearFirst ? "true" : "false"}) document.execCommand("delete", false, null);
    if (${JSON.stringify(txt)}.length > 0) document.execCommand("insertText", false, ${JSON.stringify(txt)});
    return (ed.innerText || '').trim().length > 0;
  })()`;

  const idx = fullPrompt.indexOf(skillHandle);
  if (skillHandle.startsWith("@") && skillName.length > 0 && idx >= 0) {
    const prefix = fullPrompt.slice(0, idx);
    const suffix = fullPrompt.slice(idx + skillHandle.length).trimStart();
    if (prefix.length > 0) {
      t.execute({ javascript: placeCaretAndInsertJs(prefix, true) });
      t.execute({ javascript: placeCaretAndInsertJs("@", false) });
    } else {
      t.execute({ javascript: placeCaretAndInsertJs("@", true) });
    }
    for (let i = 0; i < 10; i++) {
      delay(0.18);
      const clicked = t.execute({
        javascript: `(() => { const sk = ${JSON.stringify(skillName.toLowerCase())}; const hit = Array.from(document.querySelectorAll('[role="menuitem"], [role="option"]')).find(e => (e.innerText || '').toLowerCase().includes(sk)); if (hit) { hit.click(); return "yes"; } return "no"; })()`
      });
      if (clicked === "yes") break;
    }
    delay(0.25);
    const parsedAppend = JSON.parse(t.execute({
      javascript: `(() => {
        const ed = document.querySelector('[contenteditable="true"]');
        if (!ed || !ed.querySelector('[data-at-mention-chip="true"]')) return JSON.stringify({ hasChip: false, nonEmpty: false });
        ed.focus(); const sel = window.getSelection(), range = document.createRange();
        range.selectNodeContents(ed); range.collapse(false); sel.removeAllRanges(); sel.addRange(range);
        const suf = ${JSON.stringify(suffix ? (" " + suffix) : "")};
        if (suf.length > 0) document.execCommand("insertText", false, suf);
        return JSON.stringify({ hasChip: true, nonEmpty: (ed.innerText || '').trim().length > 1 });
      })()`
    }));
    hasChip = !!(parsedAppend.hasChip && parsedAppend.nonEmpty);
  }
  if (!hasChip) {
    t.execute({ javascript: placeCaretAndInsertJs(fullPrompt, true) });
    const nonEmpty = t.execute({
      javascript: `(() => {
        const ed = document.querySelector('[contenteditable="true"]'); if (!ed) return false;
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
  const readback = String(t.execute({
    javascript: `(() => { const ed = document.querySelector('[contenteditable="true"]'); return ed ? (ed.innerText || '') : ''; })()`
  }) || "");
  if (normalizeComposerReadback(readback, skillHandle) !== normalizeComposerReadback(fullPrompt, skillHandle)) {
    return JSON.stringify({ ok: false, error: "composer_readback_mismatch" });
  }
  return JSON.stringify({ ok: true, hasChip, queryCountBefore: qBefore, modelCountBefore: mrBefore });
}

function arRunArchiveThread(t, threadTag, urlSlug, fallbackMode, projectName) {
  t.execute({ javascript: `(() => { if (document.querySelectorAll('a[href*="/app/"]').length === 0) { const tg = document.querySelector('button[aria-label*="主菜单"], button[aria-label*="打开边栏"], button[aria-label*="Main menu" i], [data-test-id="side-nav-menu-button"]'); if (tg && tg.getAttribute('aria-expanded') !== 'true') tg.click(); } })()` });
  for (let w = 0; w < 12; w++) {
    if (Number(t.execute({ javascript: `document.querySelectorAll('a[href*="/app/"]').length` }) || 0) > 0) break;
    delay(0.25);
  }
  let opened = "absent";
  for (let attempt = 0; attempt < 3; attempt++) {
    opened = t.execute({
      javascript: `(() => {
        ${hasHttpsHost.toString()} ${extractAppSlug.toString()}
        const slug = ${JSON.stringify(urlSlug)}, tag = ${JSON.stringify(threadTag)};
        const resolveAnchorSlug = (a) => { const h = (a.getAttribute('href') || '').trim(); if (!h) return ""; try { return extractAppSlug(new URL(h, document.baseURI || location.origin).href); } catch (_) { return ""; } };
        const rowKeyFor = (a) => { let r = a.parentElement, last = r || a; for (let i = 0; i < 5 && r; i++) { const threadAnchors = r.querySelectorAll('a[href*="/app/"]'); if (threadAnchors.length > 1) break; last = r; if (r.querySelector('button[aria-label*="更多选项"], button[aria-label*="More options" i]')) return r; r = r.parentElement; } return last; };
        const links = Array.from(document.querySelectorAll('a'));
        const hasAny = links.some(a => resolveAnchorSlug(a) !== "");
        let hit = null;
        if (slug) { hit = links.find(a => resolveAnchorSlug(a) === slug) || null; if (!hit && hasAny) return "absent"; }
        if (!hit && tag) {
          const seen = new Set(), tagHits = [];
          for (const a of links) { if (resolveAnchorSlug(a) !== "" || !(a.innerText || '').toLowerCase().includes(tag)) continue; const rk = rowKeyFor(a); if (!seen.has(rk)) { seen.add(rk); tagHits.push(a); } }
          if (tagHits.length === 0) return "absent"; if (tagHits.length > 1) return "ambiguous"; hit = tagHits[0];
        }
        if (!hit) return "absent";
        hit.dispatchEvent(new MouseEvent('mouseenter', { bubbles: true })); hit.dispatchEvent(new PointerEvent('pointerenter', { bubbles: true })); hit.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
        let r = hit.parentElement;
        for (let i = 0; i < 5 && r; i++) {
          if (r.querySelectorAll('a[href*="/app/"]').length > 1) break;
          r.dispatchEvent(new MouseEvent('mouseenter', { bubbles: true })); r.dispatchEvent(new PointerEvent('pointerenter', { bubbles: true }));
          const btn = r.querySelector('button[aria-label*="更多选项"], button[aria-label*="More options" i]');
          if (btn) { btn.click(); return "opened"; } r = r.parentElement;
        }
        return "no_more_btn";
      })()`
    });
    if (opened === "opened" || opened === "absent" || opened === "ambiguous") break;
    delay(0.2);
  }
  if (opened === "absent") {
    if (fallbackMode === "notebook") {
      return JSON.stringify({ ok: false, error: "sidebar_thread_not_found_for_notebook" });
    }
    return JSON.stringify({ ok: true, action: "already_absent_from_sidebar" });
  }
  if (opened === "ambiguous") return JSON.stringify({ ok: false, error: "ambiguous_sidebar_thread_tag" });
  if (opened !== "opened") return JSON.stringify({ ok: false, error: "failed_opening_sidebar_more_menu" });
  delay(0.35);
  const menuAct = t.execute({
    javascript: `(() => {
      const fb = ${JSON.stringify(fallbackMode)}, items = Array.from(document.querySelectorAll('[role="menuitem"], button'));
      if (fb === "notebook") { const nb = items.find(e => /添加至笔记本|添加到笔记本|移至笔记本|add to notebook|move to notebook/i.test((e.innerText || '') + ' ' + (e.getAttribute('aria-label') || ''))); if (nb) { nb.click(); return "open_notebook"; } return "missing_notebook_menu"; }
      const arch = items.find(e => e.getAttribute('role') === 'menuitem' && /^(归档|archive)(\\s|$)/i.test((e.innerText || '').trim()));
      if (arch) { arch.click(); return "archived"; }
      if (fb === "skip") return "skip";
      const del = items.find(e => e.getAttribute('role') === 'menuitem' && /^(删除|delete)(\\s|$)/i.test((e.innerText || '').trim()));
      if (del) { del.click(); return "confirm_delete"; }
      return "missing_action";
    })()`
  });
  if (menuAct === "archived") { delay(0.4); return JSON.stringify({ ok: true, action: "archived" }); }
  if (menuAct === "skip") return JSON.stringify({ ok: true, action: "archive_unavailable_skipped" });
  if (menuAct === "missing_notebook_menu") { dismissOverlayMenus(t); return JSON.stringify({ ok: false, error: "add_to_notebook_menuitem_not_found" }); }
  if (menuAct === "open_notebook") {
    const closeDlgJs = `(() => { const c = document.querySelector('button[aria-label*="关闭"], button[mat-dialog-close]'); if (c) c.click(); })()`;
    let dlgReady = false;
    for (let i = 0; i < 12; i++) { delay(0.25); if (t.execute({ javascript: `!!document.querySelector('move-to-project-dialog, mat-dialog-container [role="option"], mat-dialog-container [role="menuitem"], mat-dialog-container [role="listitem"], mat-dialog-container button, [role="dialog"] mat-list-option, [role="dialog"] [role="option"], [role="dialog"] [role="menuitem"], [role="dialog"] [role="listitem"], [role="dialog"] button')` })) { dlgReady = true; break; } }
    if (!dlgReady) { t.execute({ javascript: closeDlgJs }); dismissOverlayMenus(t); return JSON.stringify({ ok: false, error: "target_notebook_not_found:" + projectName }); }
    const pickRes = t.execute({
      javascript: `(() => {
        const proj = ${JSON.stringify(projectName)}, dlg = document.querySelector('move-to-project-dialog, mat-dialog-container, [role="dialog"]'); if (!dlg) return "no_dlg";
        const chromeRe = /^(移动|添加|确认|保存|确定|完成|取消|关闭|move|add|confirm|save|done|cancel|close)(\\s|$)/i;
        const isChrome = (el) => { const aria = (el.getAttribute && (el.getAttribute('aria-label') || '')) || ''; const txt = (el.innerText || '').trim(); return (el.hasAttribute && el.hasAttribute('mat-dialog-close')) || /关闭|close/i.test(aria) || chromeRe.test(txt); };
        const opts = Array.from(dlg.querySelectorAll('mat-list-option, [role="option"], [role="menuitem"], [role="listitem"], button')).filter(el => !isChrome(el));
        const norm = (el) => (el.innerText || '').trim().toLowerCase();
        const hit = (proj && opts.find(el => norm(el) === proj)) || opts.find(el => norm(el) === "other-reviews");
        if (!hit) return "missing"; hit.click(); return "clicked";
      })()`
    });
    if (pickRes !== "clicked") { t.execute({ javascript: closeDlgJs }); dismissOverlayMenus(t); return JSON.stringify({ ok: false, error: "target_notebook_not_found:" + projectName }); }
    delay(0.4);
    t.execute({ javascript: `(() => { const dlg = document.querySelector('move-to-project-dialog, mat-dialog-container, [role="dialog"]'); if (!dlg) return; const btn = Array.from(dlg.querySelectorAll('button')).find(b => /^(移动|添加|确认|保存|确定|完成|move|add|confirm|save|done)(\\s|$)/i.test((b.innerText || '').trim())); if (btn) btn.click(); })()` });
    for (let i = 0; i < 10; i++) { if (!t.execute({ javascript: `!!document.querySelector('move-to-project-dialog, mat-dialog-container, [role="dialog"]')` })) return JSON.stringify({ ok: true, action: "moved_to_notebook" }); delay(0.25); }
    t.execute({ javascript: closeDlgJs }); dismissOverlayMenus(t);
    return JSON.stringify({ ok: false, error: "notebook_move_dialog_did_not_close" });
  }
  if (menuAct === "confirm_delete") {
    delay(0.35);
    const confirmed = t.execute({ javascript: `(() => { const dlg = document.querySelector('mat-dialog-container, [role="dialog"]'); if (!dlg) return "no_dlg"; const btn = Array.from(dlg.querySelectorAll('button')).find(b => /^(删除|确认|delete|confirm)(\\s|$)/i.test((b.innerText || '').trim())); if (btn) { btn.click(); return "yes"; } return "no_btn"; })()` });
    if (confirmed === "yes") { delay(0.5); return JSON.stringify({ ok: true, action: "deleted" }); }
    return JSON.stringify({ ok: false, error: "failed_confirming_delete_dialog" });
  }
  return JSON.stringify({ ok: false, error: "archive_or_delete_menuitem_not_found" });
}
"##
    };
}

pub(crate) use jxa_helpers_js;
