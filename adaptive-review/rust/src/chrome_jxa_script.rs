//! Parameterized JXA (`osascript -l JavaScript`) dispatch script for Google Chrome Gemini driving.
//! All dynamic inputs arrive strictly through `argv` (`function run(argv)`) to prevent script injection.

pub const JXA_DISPATCH_SCRIPT: &str = r#"ObjC.import("Foundation");

function findTab(chrome, winId, tabId) {
  const w = chrome.windows.byId(winId);
  const t = w.tabs.byId(tabId);
  const _ = t.url();
  return { w, t };
}

function readEmailsOnTab(t) {
  const raw = t.execute({
    javascript: `JSON.stringify({
      readyState: document.readyState || "",
      hasUi: !!document.querySelector('[contenteditable="true"], rich-textarea, model-response'),
      emails: Array.from(document.querySelectorAll('[aria-label]'))
        .map(e => e.getAttribute('aria-label') || '')
        .filter(s => s.includes('@'))
    })`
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
        if (u.startsWith("https://gemini.google.com")) {
          tabs[ti].execute({ javascript: "'ok'" });
          return JSON.stringify({ ok: true, verifiedOnExistingTab: true });
        }
      }
    }
    return JSON.stringify({ ok: true, deferredToProfileWindow: true });
  }

  if (op === "discover_or_verify") {
    const wantWin = argv[1] || "";
    const wantTab = argv[2] || "";
    const wantEmail = (argv[3] || "").toLowerCase();
    if (!chrome.running()) {
      return JSON.stringify({ ok: true, found: false, running: false });
    }
    if (wantWin && wantTab) {
      try {
        const { t } = findTab(chrome, wantWin, wantTab);
        const u = t.url() || "";
        if (u.startsWith("https://accounts.google.com")) {
          return JSON.stringify({ ok: true, found: true, authBlocked: true, winId: wantWin, tabId: wantTab, url: u });
        }
        if (u.startsWith("https://gemini.google.com")) {
          const info = readEmailsOnTab(t);
          const matchedEmail = info.emails.find(s => !wantEmail || s.toLowerCase().includes(wantEmail)) || "";
          if (!wantEmail || matchedEmail) {
            return JSON.stringify({ ok: true, found: true, winId: wantWin, tabId: wantTab, url: u, email: matchedEmail });
          }
        }
      } catch (e) {
        if (String(e && e.message || e).includes("12") || String(e && e.message || e).includes("JavaScript")) {
          throw e;
        }
      }
    }
    const wins = chrome.windows();
    for (let wi = 0; wi < wins.length; wi++) {
      const w = wins[wi];
      const tabs = w.tabs();
      if (tabs.length !== 1) continue;
      const t = tabs[0];
      const u = t.url() || "";
      if (u.startsWith("https://accounts.google.com")) {
        return JSON.stringify({ ok: true, found: true, authBlocked: true, winId: String(w.id()), tabId: String(t.id()), url: u });
      }
      if (!u.startsWith("https://gemini.google.com")) continue;
      const info = readEmailsOnTab(t);
      if (!info.hasUi) continue;
      const matchedEmail = info.emails.find(s => !wantEmail || s.toLowerCase().includes(wantEmail)) || "";
      if (!wantEmail || matchedEmail) {
        return JSON.stringify({ ok: true, found: true, winId: String(w.id()), tabId: String(t.id()), url: u, email: matchedEmail });
      }
    }
    return JSON.stringify({ ok: true, found: false });
  }

  if (op === "tag_title") {
    const { t } = findTab(chrome, argv[1], argv[2]);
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

    const needsNew = t.execute({
      javascript: `(() => {
        const hasResp = document.querySelectorAll('model-response').length > 0;
        const path = location.pathname || "";
        return (hasResp || (path.startsWith("/app/") && path.length > 6)) ? "yes" : "no";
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
      if (clickedNew === "clicked") {
        delay(0.5);
      } else {
        t.url = "https://gemini.google.com/app";
        for (let i = 0; i < 35; i++) {
          delay(0.2);
          if (!t.loading()) break;
        }
      }
    }

    const curPicker = t.execute({
      javascript: `((document.querySelector('button[aria-label*="模式选择器"], button[aria-label*="mode picker" i], button[aria-label*="model" i]') || {}).getAttribute('aria-label') || '')`
    });
    if (!String(curPicker).toLowerCase().includes(modelKw)) {
      t.execute({
        javascript: `(() => {
          const p = document.querySelector('button[aria-label*="模式选择器"], button[aria-label*="mode picker" i], button[aria-label*="model" i]');
          if (p) p.click();
        })()`
      });
      delay(0.35);
      t.execute({
        javascript: `(() => {
          const kw = ${JSON.stringify(modelKw)};
          const items = Array.from(document.querySelectorAll('[role="menuitemradio"], [role="menuitem"], [role="option"]'));
          const hit = items.find(e => ((e.innerText || '') + ' ' + (e.getAttribute('aria-label') || '')).toLowerCase().includes(kw));
          if (hit) hit.click();
        })()`
      });
      delay(0.35);
    }

    if (thinkingLvl === "high" || thinkingLvl === "medium" || thinkingLvl === "low") {
      const wantZh = thinkingLvl === "high" ? "高" : (thinkingLvl === "medium" ? "中" : "低");
      const pickerNow = t.execute({
        javascript: `((document.querySelector('button[aria-label*="模式选择器"], button[aria-label*="mode picker" i]') || {}).getAttribute('aria-label') || '')`
      });
      if (!String(pickerNow).includes(wantZh) && !String(pickerNow).toLowerCase().includes(thinkingLvl)) {
        t.execute({
          javascript: `(() => {
            const p = document.querySelector('button[aria-label*="模式选择器"], button[aria-label*="mode picker" i]');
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
            const re = lvl === "high" ? /^(高|high)(\\s|$)/i : (lvl === "medium" ? /^(中|medium)(\\s|$)/i : /^(低|low)(\\s|$)/i);
            const items = Array.from(document.querySelectorAll('[role="menuitemradio"], [role="menuitem"]'));
            const hit = items.find(e => re.test((e.innerText || '').trim()));
            if (hit) hit.click();
          })()`
        });
        delay(0.3);
      }
    }

    if (modeKw === "chat" || modeKw === "对话") {
      t.execute({
        javascript: `(() => {
          const btn = Array.from(document.querySelectorAll('button')).find(b => {
            const txt = (b.innerText || '').trim();
            const aria = (b.getAttribute('aria-label') || '').trim();
            if (txt.includes('临时') || aria.includes('临时') || /temporary/i.test(txt + aria)) return false;
            return txt === '对话' || /^chat$/i.test(txt);
          });
          if (btn && btn.getAttribute('aria-pressed') === 'false') btn.click();
        })()`
      });
    }
    const finalPicker = t.execute({
      javascript: `((document.querySelector('button[aria-label*="模式选择器"], button[aria-label*="mode picker" i]') || {}).getAttribute('aria-label') || '')`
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
        const b64 = ${JSON.stringify(b64)};
        const fname = ${JSON.stringify(fileName)};
        const bin = atob(b64);
        const bytes = new Uint8Array(bin.length);
        for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
        const file = new File([bytes], fname, { type: "text/markdown" });
        const mdInputs = Array.from(document.querySelectorAll('input[type="file"][accept*=".md"]'));
        const target = mdInputs[mdInputs.length - 1] || document.querySelector('input[type="file"]');
        if (!target) return JSON.stringify({ ok: false, error: "no_file_input" });
        const dt = new DataTransfer();
        dt.items.add(file);
        target.files = dt.files;
        target.dispatchEvent(new Event("change", { bubbles: true }));
        return JSON.stringify({ ok: true, bytes: bytes.length });
      })()`
    });
    const mountObj = JSON.parse(mountRaw);
    if (!mountObj.ok) return mountRaw;

    const stemPrefix = fileName.slice(0, Math.min(10, fileName.length));
    let attached = false;
    for (let i = 0; i < 40; i++) {
      delay(0.25);
      const chk = t.execute({
        javascript: `(() => {
          const pfx = ${JSON.stringify(stemPrefix)};
          const hasChip = Array.from(document.querySelectorAll('button, [aria-label]')).some(e => {
            const s = (e.getAttribute('aria-label') || '') + ' ' + (e.innerText || '');
            return pfx.length > 0 && s.includes(pfx);
          }) || ((document.body && document.body.innerText) || '').includes(pfx);
          return hasChip ? "yes" : "no";
        })()`
      });
      if (chk === "yes") {
        attached = true;
        break;
      }
    }
    return JSON.stringify({ ok: attached, attached });
  }

  if (op === "insert_prompt") {
    const { t } = findTab(chrome, argv[1], argv[2]);
    const skillHandle = (argv[3] || "").trim();
    const fullPrompt = argv[4] || "";
    const skillName = skillHandle.replace(/^@+/, "");

    const qBefore = Number(t.execute({ javascript: `document.querySelectorAll('user-query').length` }) || 0);
    let hasChip = false;

    if (skillHandle.startsWith("@") && skillName.length > 0) {
      t.execute({
        javascript: `(() => {
          const ed = document.querySelector('[contenteditable="true"]');
          if (!ed) return "no_ed";
          ed.focus();
          document.execCommand("selectAll", false, null);
          document.execCommand("insertText", false, "@");
          return "typed_at";
        })()`
      });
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
      const cleaned = fullPrompt.replace(skillHandle, "").trimStart();
      const appendRes = t.execute({
        javascript: `(() => {
          const ed = document.querySelector('[contenteditable="true"]');
          if (!ed) return JSON.stringify({ hasChip: false });
          const chip = !!ed.querySelector('[data-at-mention-chip="true"]');
          if (!chip) return JSON.stringify({ hasChip: false });
          ed.focus();
          const sel = window.getSelection();
          const range = document.createRange();
          range.selectNodeContents(ed);
          range.collapse(false);
          sel.removeAllRanges();
          sel.addRange(range);
          document.execCommand("insertText", false, ${JSON.stringify(" " + cleaned)});
          return JSON.stringify({ hasChip: true });
        })()`
      });
      hasChip = !!JSON.parse(appendRes).hasChip;
    }

    if (!hasChip) {
      t.execute({
        javascript: `(() => {
          const ed = document.querySelector('[contenteditable="true"]');
          if (!ed) return "no_ed";
          ed.focus();
          document.execCommand("selectAll", false, null);
          document.execCommand("insertText", false, ${JSON.stringify(fullPrompt)});
          return "filled";
        })()`
      });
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
          const s = (b.getAttribute('aria-label') || '') + ' ' + (b.innerText || '');
          return /停止回答|停止生成|stop response|stop generating/i.test(s) && b.getClientRects().length > 0;
        });
        const ed = document.querySelector('[contenteditable="true"]');
        const edEmpty = ed ? ((ed.innerText || '').trim().length === 0) : false;
        return JSON.stringify({ ok: true, submitted: (qNow > ${qBefore}) || hasStop || edEmpty });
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

    const opened = t.execute({
      javascript: `(() => {
        const slug = ${JSON.stringify(urlSlug)};
        const tag = ${JSON.stringify(threadTag)};
        const links = Array.from(document.querySelectorAll('a'));
        const hit = (slug && links.find(a => (a.getAttribute('href') || '').toLowerCase().includes(slug)))
          || (tag && links.find(a => (a.innerText || '').toLowerCase().includes(tag)));
        if (!hit) return "absent";
        let row = hit.parentElement;
        for (let i = 0; i < 5 && row; i++) {
          const btn = row.querySelector('button[aria-label*="更多选项"], button[aria-label*="More options" i]');
          if (btn) { btn.click(); return "opened"; }
          row = row.parentElement;
        }
        return "no_more_btn";
      })()`
    });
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
          const btn = Array.from(dlg.querySelectorAll('button')).find(b => /^(删除|delete)(\\s|$)/i.test((b.innerText || '').trim()));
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
