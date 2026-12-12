//! Parameterized JXA (`osascript -l JavaScript`) dispatch script for Google Chrome Gemini driving.
//! All dynamic inputs arrive strictly through `argv` (`function run(argv)`) to prevent script injection.

pub const JXA_DISPATCH_SCRIPT: &str = r#"ObjC.import("Foundation");

function hasHttpsHost(u, host) {
  const escaped = host.replace(/\./g, "\\.");
  return new RegExp("^https://" + escaped + "(?:[/?#]|$)", "i").test(String(u || "").trim());
}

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
    if (tabCount > 1) {
      try { w.activeTabIndex = tabIndexOneBased; } catch (_) {}
    }
    const tag = argv[3] || "";
    t.execute({
      javascript: `(() => {
        const tag = ${JSON.stringify(tag)};
        if (!document.title.startsWith(tag)) {
          window.__arOrigTitle = document.title;
          document.title = tag + " " + document.title;
        }
        return "ok";
      })()`
    });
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
    for (let i = 0; i < 40; i++) {
      delay(0.2);
      try {
        if (!t.loading()) {
          const ready = t.execute({
            javascript: `!!document.querySelector('[contenteditable="true"], rich-textarea, model-response')`
          });
          if (ready === true || ready === "true") break;
        }
      } catch (_) {}
    }
    return JSON.stringify({ ok: true, url: t.url() || targetUrl });
  }

  if (op === "prepare_chat") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    const modelKw = (argv[3] || "Carbon").toLowerCase();
    const thinkingLvl = (argv[4] || "").toLowerCase();
    const modeKw = (argv[5] || "Chat").toLowerCase();
    const PICKER_JS = `'button[aria-label*="模式选择器"], button[aria-label*="mode picker" i], button[aria-label*="model" i]'`;

    const needsNew = t.execute({
      javascript: `(() => {
        const hasResp = document.querySelectorAll('model-response').length > 0;
        const path = location.pathname || "";
        return (hasResp || (path !== "/app" && path !== "/app/")) ? "yes" : "no";
      })()`
    });
    if (needsNew === "yes") {
      const clickedNew = t.execute({
        javascript: `(() => {
          const a = Array.from(document.querySelectorAll('a, button')).find(e => {
            const s = ((e.getAttribute('aria-label') || '') + ' ' + (e.innerText || '')).trim();
            return /发起新对话|new chat/i.test(s) && e.getClientRects().length > 0;
          });
          if (a) { a.click(); return "clicked"; }
          return "none";
        })()`
      });
      let resetOk = false;
      if (clickedNew === "clicked") {
        for (let i = 0; i < 12; i++) {
          delay(0.2);
          const chk = t.execute({
            javascript: `(() => {
              const p = location.pathname || "";
              const clean = document.querySelectorAll('model-response').length === 0
                && (p === "/app" || p === "/app/")
                && !!document.querySelector('[contenteditable="true"], rich-textarea');
              return clean ? "yes" : "no";
            })()`
          });
          if (chk === "yes") { resetOk = true; break; }
        }
      }
      if (!resetOk) {
        t.url = "https://gemini.google.com/app";
        for (let i = 0; i < 40; i++) {
          delay(0.2);
          try {
            if (!t.loading()) {
              const hydrated = t.execute({
                javascript: `!!document.querySelector('[contenteditable="true"], rich-textarea')`
              });
              if (hydrated === true || hydrated === "true") break;
            }
          } catch (_) {}
        }
      }
    }

    const dismissMenusJs = `(() => {
      if (document.querySelector('[role="menu"]')) {
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', code: 'Escape', bubbles: true }));
        if (document.body) document.body.click();
      }
    })()`;

    const curPicker = t.execute({
      javascript: `(document.querySelector(${PICKER_JS})?.getAttribute('aria-label') || '')`
    });
    if (!String(curPicker).toLowerCase().includes(modelKw)) {
      t.execute({ javascript: `(() => { document.querySelector(${PICKER_JS})?.click(); })()` });
      delay(0.35);
      t.execute({
        javascript: `(() => {
          const kw = ${JSON.stringify(modelKw)};
          const items = Array.from(document.querySelectorAll('[role="menuitemradio"], [role="menuitem"], [role="option"]'));
          const hit = items.find(e => ((e.innerText || '') + ' ' + (e.getAttribute('aria-label') || '')).toLowerCase().includes(kw));
          if (hit) hit.click();
        })()`
      });
      delay(0.3);
      t.execute({ javascript: dismissMenusJs });
    }

    if (thinkingLvl === "high" || thinkingLvl === "medium" || thinkingLvl === "low") {
      const wantZh = thinkingLvl === "high" ? "高" : (thinkingLvl === "medium" ? "中" : "低");
      const pickerNow = t.execute({
        javascript: `(document.querySelector(${PICKER_JS})?.getAttribute('aria-label') || '')`
      });
      if (!String(pickerNow).includes(wantZh) && !String(pickerNow).toLowerCase().includes(thinkingLvl)) {
        t.execute({
          javascript: `(() => {
            const p = document.querySelector(${PICKER_JS});
            if (p && p.getAttribute('aria-expanded') !== 'true') p.click();
          })()`
        });
        delay(0.35);
        t.execute({
          javascript: `(() => {
            const items = Array.from(document.querySelectorAll('[role="menuitem"], [role="menuitemradio"]'));
            const th = items.find(e => /思考等级|thinking level/i.test((e.innerText || '') + ' ' + (e.getAttribute('aria-label') || '')));
            if (th) {
              th.dispatchEvent(new MouseEvent('mouseenter', { bubbles: true }));
              th.dispatchEvent(new PointerEvent('pointerenter', { bubbles: true }));
              th.click();
            }
          })()`
        });
        delay(0.35);
        t.execute({
          javascript: `(() => {
            const lvl = ${JSON.stringify(thinkingLvl)};
            const re = lvl === "high"
              ? /^((已选中|selected)\\s+)?(高|high)(\\s|$)/i
              : (lvl === "medium"
                  ? /^((已选中|selected)\\s+)?(中|medium)(\\s|$)/i
                  : /^((已选中|selected)\\s+)?(低|low)(\\s|$)/i);
            const items = Array.from(document.querySelectorAll('[role="menuitemradio"], [role="menuitem"]'));
            const hit = items.find(e => re.test((e.innerText || '').trim()));
            if (hit && hit.getAttribute('aria-checked') !== 'true') hit.click();
          })()`
        });
        delay(0.25);
        t.execute({ javascript: dismissMenusJs });
      }
    }

    if (modeKw === "chat" || modeKw === "对话" || modeKw === "task" || modeKw === "tasks" || modeKw === "任务") {
      const wantTask = modeKw === "task" || modeKw === "tasks" || modeKw === "任务";
      t.execute({
        javascript: `(() => {
          const wantTask = ${wantTask ? "true" : "false"};
          const btn = Array.from(document.querySelectorAll('button')).find(b => {
            const txt = (b.innerText || '').trim();
            const aria = (b.getAttribute('aria-label') || '').trim();
            if (txt.includes('临时') || aria.includes('临时') || /temporary/i.test(txt + aria)) return false;
            return wantTask ? (txt === '任务' || /^tasks?$/i.test(txt)) : (txt === '对话' || /^chat$/i.test(txt));
          });
          if (btn && btn.getAttribute('aria-pressed') === 'false') btn.click();
        })()`
      });
    }
    const finalPicker = t.execute({
      javascript: `(document.querySelector(${PICKER_JS})?.getAttribute('aria-label') || '')`
    });
    return JSON.stringify({ ok: true, url: t.url() || "", picker: finalPicker });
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
        const EXCLUDE_SEL = 'user-query, model-response, nav, mat-sidenav, conversations-list, [role="navigation"], a[href*="/app/"]';
        const countComposerChips = () => Array.from(document.querySelectorAll(
          '[data-test-id*="file" i], button[aria-label^="close " i], button[aria-label*="移除"], button[aria-label*="删除附件"], button[aria-label*="remove" i]'
        )).filter(el => !el.closest(EXCLUDE_SEL)).length;

        const preChips = countComposerChips();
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
        window.__arPreUploadChips = preChips;
        return JSON.stringify({ ok: true, bytes: bytes.length, preChips });
      })()`
    });
    const mountObj = JSON.parse(mountRaw);
    if (!mountObj.ok) return mountRaw;

    const stemNoExt = fileName.replace(/\.md$/i, "");
    let attached = false;
    for (let i = 0; i < 40; i++) {
      delay(0.25);
      const chk = t.execute({
        javascript: `(() => {
          const EXCLUDE_SEL = 'user-query, model-response, nav, mat-sidenav, conversations-list, [role="navigation"], a[href*="/app/"]';
          const fname = ${JSON.stringify(fileName)};
          const stem = ${JSON.stringify(stemNoExt)};
          const pre = Number(window.__arPreUploadChips || 0);
          const chips = Array.from(document.querySelectorAll(
            '[data-test-id*="file" i], button[aria-label^="close " i], button[aria-label*="移除"], button[aria-label*="remove" i]'
          )).filter(el => !el.closest(EXCLUDE_SEL));
          const namedInComposer = Array.from(document.querySelectorAll('button, [aria-label], div, span'))
            .some(el => {
              if (el.closest(EXCLUDE_SEL) || el.children.length > 3) return false;
              const s = (el.getAttribute('aria-label') || '') + ' ' + (el.innerText || '');
              return s.includes(fname) || (stem.length > 0 && s.includes(stem));
            });
          const mdInputs = Array.from(document.querySelectorAll('input[type="file"][accept*=".md"]'));
          const hasInputFiles = mdInputs.some(el => el.files && el.files.length > 0);
          const uploadingSpinner = Array.from(document.querySelectorAll('mat-progress-spinner, mat-spinner, [role="progressbar"]'))
            .some(el => !el.closest(EXCLUDE_SEL) && el.getClientRects().length > 0);
          if (uploadingSpinner) return "uploading";
          return (namedInComposer || (chips.length > pre && hasInputFiles)) ? "yes" : "no";
        })()`
      });
      if (chk === "yes") {
        attached = true;
        break;
      }
    }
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
    const fallbackMode = (argv[5] || "delete").toLowerCase();

    // Expand collapsed sidebar if no conversation links are visible yet
    t.execute({
      javascript: `(() => {
        const hasThreadLinks = document.querySelectorAll('a[href*="/app/"]').length > 0;
        if (!hasThreadLinks) {
          const toggle = document.querySelector(
            'button[aria-label*="主菜单"], button[aria-label*="打开边栏"], button[aria-label*="Main menu" i], [data-test-id="side-nav-menu-button"]'
          );
          if (toggle && toggle.getAttribute('aria-expanded') !== 'true') toggle.click();
        }
      })()`
    });
    for (let w = 0; w < 12; w++) {
      const cnt = Number(t.execute({ javascript: `document.querySelectorAll('a[href*="/app/"]').length` }) || 0);
      if (cnt > 0) break;
      delay(0.25);
    }

    let opened = "absent";
    for (let attempt = 0; attempt < 3; attempt++) {
      opened = t.execute({
        javascript: `(() => {
          const slug = ${JSON.stringify(urlSlug)};
          const tag = ${JSON.stringify(threadTag)};
          const links = Array.from(document.querySelectorAll('a[href*="/app/"], a'));
          const hit = (slug && links.find(a => (a.getAttribute('href') || '').toLowerCase().includes(slug)))
            || (tag && links.find(a => (a.innerText || '').toLowerCase().includes(tag)));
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
    if (opened === "absent") {
      return JSON.stringify({ ok: true, action: "already_absent_from_sidebar" });
    }
    if (opened !== "opened") {
      return JSON.stringify({ ok: false, error: "failed_opening_sidebar_more_menu" });
    }
    delay(0.35);
    const menuAct = t.execute({
      javascript: `(() => {
        const fb = ${JSON.stringify(fallbackMode)};
        const items = Array.from(document.querySelectorAll('[role="menuitem"]'));
        const arch = items.find(e => /^(归档|archive)(\\s|$)/i.test((e.innerText || '').trim()));
        if (arch) { arch.click(); return "archived"; }
        if (fb === "skip") return "skip";
        const del = items.find(e => /^(删除|delete)(\\s|$)/i.test((e.innerText || '').trim()));
        if (del) { del.click(); return "confirm_delete"; }
        return "missing_action";
      })()`
    });
    if (menuAct === "archived") {
      delay(0.4);
      return JSON.stringify({ ok: true, action: "archived" });
    }
    if (menuAct === "skip") {
      return JSON.stringify({ ok: true, action: "archive_unavailable_skipped" });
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
      if (confirmed === "yes") {
        delay(0.5);
        return JSON.stringify({ ok: true, action: "deleted" });
      }
      return JSON.stringify({ ok: false, error: "failed_confirming_delete_dialog" });
    }
    return JSON.stringify({ ok: false, error: "archive_or_delete_menuitem_not_found" });
  }

  return JSON.stringify({ ok: false, error: "unknown_jxa_op:" + op });
}"#;
