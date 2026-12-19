//! In-page DOM baseline capture, async `MutationObserver` send/poll helpers, and 4-state liveness verifier.

use std::path::Path;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::WebConfig;
use crate::orca_exec::{WebDriverError, WebSessionState, run_orca_json, unwrap_eval_payload};
use crate::orca_snapshot::{extract_review_json, extract_url_slug, is_reusable_app_thread_url};
pub use crate::poll_tracker::{PollStepOutcome, TurnPollTracker};

pub const GEMINI_APP_URL: &str = "https://gemini.google.com/app";

#[derive(Debug, Clone, Default)]
pub struct ResponseBaseline {
    pub count: usize,
    pub last_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InFlightProbe {
    Completed {
        url: String,
        text: String,
        parsed_json: Value,
    },
    ActiveGenerating {
        url: String,
    },
    NeedsTrackerSettlement {
        url: String,
    },
    AuthBlocked,
    IdleOrNotRunning,
}

pub(crate) fn classify_inflight_poll_payload(payload: &Value, default_url: &str) -> InFlightProbe {
    if payload
        .get("authBlocked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return InFlightProbe::AuthBlocked;
    }
    let url = payload
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or(default_url)
        .to_string();
    if payload
        .get("ready")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let text = payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let parsed_json = extract_review_json(&text).unwrap_or_else(|| {
            json!({
                "decision": "UNKNOWN",
                "parse_fallback": true
            })
        });
        return InFlightProbe::Completed {
            url,
            text,
            parsed_json,
        };
    }
    if payload
        .get("isGenerating")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return InFlightProbe::ActiveGenerating { url };
    }
    let ui_err = payload
        .get("uiError")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let is_new_turn = payload
        .get("isNewTurn")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !ui_err.is_empty() || is_new_turn {
        return InFlightProbe::NeedsTrackerSettlement { url };
    }
    InFlightProbe::IdleOrNotRunning
}

pub fn capture_response_baseline(
    cfg: &WebConfig,
    page_id: &str,
) -> Result<ResponseBaseline, WebDriverError> {
    const BASELINE_JS: &str = r#"(() => {
  const mr = Array.from(document.querySelectorAll('model-response'));
  const nodes = mr.length > 0
    ? mr
    : Array.from(document.querySelectorAll('message-content, [data-message-author-role="model"]'));
  const last = nodes.length > 0 ? ((nodes[nodes.length - 1].innerText || "").trim()) : "";
  return { baselineCount: nodes.length, lastText: last };
})()"#;
    let res = run_orca_json(
        &cfg.orca_bin,
        &[
            "eval",
            "--page",
            page_id,
            "--expression",
            BASELINE_JS,
            "--json",
        ],
        None,
    )?;
    let mut parsed_str_payload = Value::Null;
    let payload = unwrap_eval_payload(&res, &mut parsed_str_payload);
    let count = payload
        .get("baselineCount")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let last_text = payload
        .get("lastText")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(ResponseBaseline { count, last_text })
}

/// Fast check after direct `input[type="file"][accept*=".md"]` upload verifying that Gemini mounted the attachment.
pub fn verify_attachment_mounted_fast(cfg: &WebConfig, page_id: &str, bundle_path: &Path) -> bool {
    let file_name = bundle_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let fname_json = serde_json::to_string(file_name).unwrap_or_else(|_| "\"\"".to_string());
    let wait_ms = if cfg.poll_interval_ms <= 200 { 0 } else { 350 };
    let check_js = format!(
        r#"(() => {{
  const fname = {fname_json};
  const hasAttachment = () => {{
    const inputs = Array.from(document.querySelectorAll('input[type="file"][accept*=".md"]'));
    if (inputs.some((el) => el.files && el.files.length > 0)) return true;
    if (!fname) return false;
    const bodyText = (document.body && document.body.innerText) || "";
    if (bodyText.includes(fname)) return true;
    return Array.from(document.querySelectorAll('button, [aria-label]')).some((el) => {{
      const lbl = (el.getAttribute("aria-label") || "") + " " + (el.innerText || "");
      return lbl.includes(fname);
    }});
  }};
  if (hasAttachment()) return {{ attachmentAttached: true }};
  if ({wait_ms} <= 0 || typeof MutationObserver === "undefined" || !document.body) {{
    return {{ attachmentAttached: false }};
  }}
  return new Promise((resolve) => {{
    let settled = false;
    const finish = (ok) => {{
      if (settled) return;
      settled = true;
      obs.disconnect();
      clearTimeout(timer);
      resolve({{ attachmentAttached: ok }});
    }};
    const obs = new MutationObserver(() => {{
      if (hasAttachment()) finish(true);
    }});
    obs.observe(document.body, {{ childList: true, subtree: true, attributes: true }});
    const timer = setTimeout(() => finish(hasAttachment()), {wait_ms});
  }});
}})()"#
    );

    let Ok(res) = run_orca_json(
        &cfg.orca_bin,
        &[
            "eval",
            "--page",
            page_id,
            "--expression",
            &check_js,
            "--json",
        ],
        None,
    ) else {
        return false;
    };
    let mut slot = Value::Null;
    let payload = unwrap_eval_payload(&res, &mut slot);
    payload
        .get("attachmentAttached")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Wait in-page via `MutationObserver` for the Gemini send button to enable and click it directly.
/// Checks `aria-label` and `innerText` separately so Material icon ligatures (`<mat-icon>send</mat-icon>`) never block matching.
pub fn try_wait_and_click_send_in_page(cfg: &WebConfig, page_id: &str) -> bool {
    let wait_ms = if cfg.poll_interval_ms <= 200 {
        0
    } else {
        10_000
    };
    let js = format!(
        r#"(() => {{
  /* waitSendAndClick */
  const hasComposer = !!document.querySelector('[contenteditable="true"], textarea, rich-textarea');
  if (!hasComposer) return {{ clicked: false, noComposer: true }};
  const isSendToken = (s) => {{
    if (!s || s.includes("更多选项") || s.includes("more options")) return false;
    return s === "发送"
      || s === "提交"
      || s === "send"
      || s === "submit"
      || s.includes("send message")
      || s.includes("start task")
      || s.includes("发送消息");
  }};
  const matchSend = (btn) => {{
    if (!btn || btn.getClientRects().length === 0) return false;
    const aria = (btn.getAttribute("aria-label") || "").trim().toLowerCase();
    const txt = (btn.innerText || "").trim().toLowerCase();
    if (aria.includes("更多选项") || aria.includes("more options") || txt.includes("更多选项") || txt.includes("more options")) {{
      return false;
    }}
    return isSendToken(aria) || isSendToken(txt);
  }};
  const tryClick = () => {{
    const btns = Array.from(document.querySelectorAll("button"));
    for (const btn of btns) {{
      if (!matchSend(btn)) continue;
      const disabled = btn.disabled || btn.getAttribute("aria-disabled") === "true";
      if (!disabled) {{
        btn.click();
        return true;
      }}
    }}
    return false;
  }};
  if (tryClick()) return {{ clicked: true }};
  if ({wait_ms} <= 0 || typeof MutationObserver === "undefined" || !document.body) {{
    return {{ clicked: false }};
  }}
  return new Promise((resolve) => {{
    let done = false;
    const finish = (clicked) => {{
      if (done) return;
      done = true;
      obs.disconnect();
      clearInterval(tick);
      clearTimeout(deadline);
      resolve({{ clicked }});
    }};
    const obs = new MutationObserver(() => {{
      if (tryClick()) finish(true);
    }});
    obs.observe(document.body, {{ childList: true, subtree: true, attributes: true }});
    const tick = setInterval(() => {{
      if (tryClick()) finish(true);
    }}, 50);
    const deadline = setTimeout(() => finish(tryClick()), {wait_ms});
  }});
}})()"#
    );

    let Ok(res) = run_orca_json(
        &cfg.orca_bin,
        &["eval", "--page", page_id, "--expression", &js, "--json"],
        None,
    ) else {
        return false;
    };
    let mut slot = Value::Null;
    let payload = unwrap_eval_payload(&res, &mut slot);
    payload
        .get("clicked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn build_poll_turn_js(baseline: &ResponseBaseline, wait_ms: u64) -> String {
    build_poll_turn_js_for_turn(baseline, wait_ms, None)
}

pub fn build_poll_turn_js_for_turn(
    baseline: &ResponseBaseline,
    wait_ms: u64,
    expected_tag: Option<&str>,
) -> String {
    let base_text_json =
        serde_json::to_string(&baseline.last_text).unwrap_or_else(|_| "\"\"".to_string());
    let expected_tag_json =
        serde_json::to_string(expected_tag.unwrap_or("")).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(() => {{
  const baseCount = {base_count};
  const baseLast = {base_last};
  const expectedTag = {expected_tag};
  const isCannedRefusalText = (raw) => {{
    const t = String(raw || "").trim();
    if (!t || t.length >= 400 || t.includes("<<<REVIEW_JSON_START>>>") || t.includes("<<<REVIEW_JSON_END>>>")) return false;
    const low = t.toLowerCase();
    const standalone = [
      "理解不了这个问题，因此没法帮上忙",
      "无法满足此请求",
      "请恕我爱莫能助",
      "抱歉，我无法",
      "i can't help with that",
      "i cant help with that",
      "i cannot help with that",
      "i cannot ful" + String.fromCharCode(102) + "ill this request",
      "i'm sorry, but i can't help",
      "i'm sorry, i can't help"
    ];
    if (standalone.some(p => low.includes(p))) return true;
    const ids = [
      "语言模型", "文本ai", "文本 ai", "人工智能助手", "ai助手", "ai 助手", "程序代码",
      "language model", "text-based ai", "text based ai", "ai assistant"
    ];
    if (!ids.some(id => low.includes(id))) return false;
    const preds = [
      "爱莫能助", "没法帮", "无法提供", "无法协助", "无法帮助", "无法回答", "无法处理", "无法完成", "无法满足",
      "不能理解", "不能回复", "不能帮", "不能协助", "不能回答", "不能处理", "理解不了",
      "超出了我的能力", "超出了我的设计", "没法办到", "无能为力",
      "can't help", "cant help", "cannot help", "can't assist", "cannot assist",
      "unable to help", "unable to assist", "beyond my capabilities", "beyond my design"
    ];
    if (preds.some(p => low.includes(p))) return true;
    return low.includes("不具备") && (low.includes("能力") || low.includes("信息"));
  }};
  const inspectOnce = () => {{
    const href = location.href || "";
    const host = location.hostname || "";
    const hasChatUi = !!document.querySelector('model-response, rich-textarea, [contenteditable="true"]');
    const hasCaptchaWidget = !!document.querySelector('iframe[src*="recaptcha" i], #captcha-form, [data-sitekey]');
    if (host.includes("accounts.google.com")
        || /\/servicelogin|\/signin|\/challenge\//i.test(href)
        || hasCaptchaWidget
        || (!hasChatUi && /unusual traffic|verify it's you|recaptcha/i.test((document.body && document.body.innerText) || ""))) {{
      return {{ ready: false, isGenerating: false, isNewTurn: false, uiError: "", textLen: 0, thinkingLen: 0, progressLen: 0, modelResponseCount: 0, userQueryCount: 0, lastUserQueryText: "", authBlocked: true, url: href, text: "" }};
    }}
    const visibleActiveBtn = (re) => Array.from(document.querySelectorAll("button")).some((b) => {{
      if (b.disabled || b.getAttribute("aria-disabled") === "true" || b.getClientRects().length === 0) return false;
      const aria = (b.getAttribute("aria-label") || "").trim();
      const txt = (b.innerText || "").trim();
      if (aria.includes("的更多选项") || /more options for/i.test(aria) || txt.includes("的更多选项") || /more options for/i.test(txt)) {{
        return false;
      }}
      return (aria.length > 0 && re.test(aria)) || (txt.length > 0 && re.test(txt));
    }});
    const hasStopBtn = visibleActiveBtn(/^(停止回答|停止生成|停止|stop response|stop generating|stop)$/i)
      || visibleActiveBtn(/停止回答|停止生成|stop response|stop generating/i);
    const hasAnswerNowBtn = visibleActiveBtn(/立即回答|answer now/i);
    const hasStopOrAnswerBtn = hasStopBtn || hasAnswerNowBtn;

    const mr = Array.from(document.querySelectorAll("model-response"));
    const nodes = mr.length > 0
      ? mr
      : Array.from(document.querySelectorAll('message-content, [data-message-author-role="model"]'));
    const uqNodes = Array.from(document.querySelectorAll("user-query"));
    const lastUserQueryText = uqNodes.length > 0 ? ((uqNodes[uqNodes.length - 1].innerText || "").trim().slice(0, 1024)) : "";
    const lastNode = nodes.length > 0 ? nodes[nodes.length - 1] : null;
    const latest = lastNode ? ((lastNode.innerText || "").trim()) : "";
    const hasAddedNode = nodes.length > baseCount;
    const isDuplicateOfBaseline = hasAddedNode && baseCount > 0 && baseLast.length > 0 && latest.length > 0 && latest === baseLast;
    const isNewTurn = hasAddedNode && !isDuplicateOfBaseline;

    let domBusy = false;
    let hasFinishedControls = false;
    let rawThinkingLen = 0;
    if (lastNode) {{
      hasFinishedControls = Array.from(lastNode.querySelectorAll("button")).some((b) => {{
        if (b.disabled || b.getAttribute("aria-disabled") === "true" || b.getClientRects().length === 0) return false;
        const aria = (b.getAttribute("aria-label") || "").trim();
        const txt = (b.innerText || "").trim();
        const re = /^(答得好|答得不好|重做|听回答|good response|bad response|redo|regenerate|listen)$/i;
        return re.test(aria) || re.test(txt) || /答得好|答得不好|听回答|good response|bad response/i.test(aria);
      }});
      if (lastNode.querySelector('[aria-busy="true"], .processing-state-visible')) {{
        domBusy = true;
      }}
      const overlay = lastNode.querySelector('thinking-overlay, thinking-dots-animation, [data-test-id="thinking-overlay-content"]');
      if (overlay) {{
        rawThinkingLen = (overlay.textContent || "").trim().length;
        const dots = lastNode.querySelector("thinking-dots-animation");
        if (dots && dots.getClientRects().length > 0) {{
          domBusy = true;
        }}
      }}
      if (hasFinishedControls && !hasStopOrAnswerBtn) {{
        domBusy = false;
      }}
    }}

    const hasReviewMarkers = isNewTurn
      && latest.includes("<<<REVIEW_JSON_START>>>")
      && latest.includes("<<<REVIEW_JSON_END>>>")
      && !latest.startsWith("[Review:");
    const isCannedRefusal = !hasStopOrAnswerBtn
      && isNewTurn
      && !hasReviewMarkers
      && isCannedRefusalText(latest);
    if (isCannedRefusal) {{
      domBusy = false;
    }}
    const isGenerating = hasStopOrAnswerBtn || domBusy;
    const hasMarkers = hasReviewMarkers;
    const ready = !isGenerating && hasMarkers;

    let uiError = "";
    if (!isGenerating && !ready) {{
      if (isCannedRefusal) {{
        uiError = "chat_safety_refusal";
      }} else if (isDuplicateOfBaseline) {{
        uiError = "stale_round_duplicate";
      }} else {{
        const ed = document.querySelector('[contenteditable="true"]');
        const draftText = ed ? ((ed.innerText || "").trim()) : "";
        const tagToCheck = expectedTag || "[Review:";
        if (!hasAddedNode && draftText.length > 0 && draftText.includes(tagToCheck)) {{
          uiError = "turn_withdrawn";
        }} else {{
          const alertNode = document.querySelector('mat-snack-bar-container, simple-snack-bar, .error-banner');
          const alertText = alertNode ? ((alertNode.innerText || "").trim()) : "";
          if (/出错了|发生错误|无法完成|something went wrong|couldn't complete/i.test(alertText)) {{
            uiError = alertText.slice(0, 200);
          }} else if (isNewTurn && /^(出错了|发生错误|无法完成|something went wrong|couldn't complete)/i.test(latest)) {{
            uiError = latest.slice(0, 200);
          }}
        }}
      }}
    }}

    const textLen = isNewTurn ? latest.length : 0;
    const thinkingLen = isNewTurn ? rawThinkingLen : 0;
    return {{
      ready,
      isGenerating,
      hasStopOrAnswerBtn,
      domBusy,
      hasFinishedControls,
      hasMarkers,
      isNewTurn,
      uiError,
      textLen,
      thinkingLen,
      progressLen: textLen + thinkingLen,
      modelResponseCount: nodes.length,
      userQueryCount: uqNodes.length,
      lastUserQueryText,
      authBlocked: false,
      url: href,
      text: (ready || (hasMarkers && !hasStopOrAnswerBtn)) ? latest : ""
    }};
  }};

  const first = inspectOnce();
  if (first.authBlocked || first.ready || first.uiError || {wait_ms} <= 0 || typeof MutationObserver === "undefined" || !document.body) {{
    return first;
  }}

  return new Promise((resolve) => {{
    let settled = false;
    let debounced = null;
    const finish = (snap) => {{
      if (settled) return;
      settled = true;
      obs.disconnect();
      if (debounced) clearTimeout(debounced);
      clearInterval(tick);
      clearTimeout(timer);
      resolve(snap);
    }};
    const check = () => {{
      const cur = inspectOnce();
      if (cur.authBlocked || cur.ready || cur.uiError) {{
        finish(cur);
      }}
    }};
    const scheduleCheck = () => {{
      if (settled || debounced) return;
      debounced = setTimeout(() => {{
        debounced = null;
        check();
      }}, 100);
    }};
    const obs = new MutationObserver(scheduleCheck);
    obs.observe(document.body, {{ childList: true, subtree: true, characterData: true, attributes: true }});
    const tick = setInterval(check, 200);
    const timer = setTimeout(() => finish(inspectOnce()), {wait_ms});
  }});
}})()"#,
        base_count = baseline.count,
        base_last = base_text_json,
        expected_tag = expected_tag_json,
        wait_ms = wait_ms
    )
}

fn eval_poll_with_retry(
    cfg: &WebConfig,
    page_id: &str,
    js: &str,
    last_url: &str,
) -> Result<Value, WebDriverError> {
    let retry_delay = if cfg.poll_interval_ms <= 200 {
        Duration::from_millis(15)
    } else {
        Duration::from_millis(250)
    };
    let mut attempts = 0;
    loop {
        attempts += 1;
        match run_orca_json(
            &cfg.orca_bin,
            &["eval", "--page", page_id, "--expression", js, "--json"],
            None,
        ) {
            Ok(val) => return Ok(val),
            Err(err) => {
                let is_transient = matches!(
                    err.code,
                    "ORCA_COMMAND_TIMEOUT"
                        | "ORCA_COMMAND_FAILED"
                        | "ORCA_API_ERROR"
                        | "ORCA_INVALID_JSON"
                        | "ORCA_WAIT_FAILED"
                );
                if is_transient && attempts < 3 {
                    thread::sleep(retry_delay);
                    continue;
                }
                if is_transient {
                    // Post-submission transient IPC error cannot prove the browser session stopped:
                    // classify as `StillRunning` so `handle_web_failure` never silently downgrades.
                    return Err(err.with_session(
                        WebSessionState::StillRunning,
                        Some(last_url.to_string()),
                        Some(page_id.to_string()),
                    ));
                }
                return Err(err);
            }
        }
    }
}

/// Non-blocking single-shot inspection of an in-flight session tab for `web-review` re-entry.
pub fn probe_inflight_turn_once(
    cfg: &WebConfig,
    page_id: &str,
    baseline: &ResponseBaseline,
) -> Result<InFlightProbe, WebDriverError> {
    probe_inflight_turn_once_for_turn(cfg, page_id, baseline, None)
}

pub fn probe_inflight_turn_once_for_turn(
    cfg: &WebConfig,
    page_id: &str,
    baseline: &ResponseBaseline,
    expected_tag: Option<&str>,
) -> Result<InFlightProbe, WebDriverError> {
    let js = build_poll_turn_js_for_turn(baseline, 0, expected_tag);
    let eval_res = run_orca_json(
        &cfg.orca_bin,
        &["eval", "--page", page_id, "--expression", &js, "--json"],
        None,
    )?;
    let mut slot = Value::Null;
    let payload = unwrap_eval_payload(&eval_res, &mut slot);
    Ok(classify_inflight_poll_payload(payload, GEMINI_APP_URL))
}

fn verify_orca_tab_slug_matches(
    cfg: &WebConfig,
    page_id: &str,
    baseline: &ResponseBaseline,
    expected_url: &str,
    phase: &str,
) -> Result<(), WebDriverError> {
    let js = build_poll_turn_js(baseline, 0);
    let eval_res = eval_poll_with_retry(cfg, page_id, &js, expected_url)?;
    let mut slot = Value::Null;
    let payload = unwrap_eval_payload(&eval_res, &mut slot);
    let cur_url = payload
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if payload
        .get("authBlocked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(WebDriverError::new(
            "WEB_AUTH_OR_CAPTCHA",
            format!("Orca browser redirected to sign-in or challenge {phase}"),
        )
        .with_session(
            WebSessionState::AuthBlocked,
            Some(if cur_url.is_empty() {
                expected_url.to_string()
            } else {
                cur_url.to_string()
            }),
            Some(page_id.to_string()),
        ));
    }
    if !is_reusable_app_thread_url(cur_url)
        || extract_url_slug(cur_url) != extract_url_slug(expected_url)
    {
        return Err(WebDriverError::new(
            "WEB_TAB_URL_DRIFTED",
            format!(
                "Orca browser tab drifted {phase}: expected '{expected_url}', observed '{}'",
                if cur_url.is_empty() {
                    "<empty>"
                } else {
                    cur_url
                }
            ),
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(expected_url.to_string()),
            Some(page_id.to_string()),
        ));
    }
    Ok(())
}

pub fn poll_gemini_response(
    cfg: &WebConfig,
    page_id: &str,
    baseline: &ResponseBaseline,
) -> Result<(String, String, Value), WebDriverError> {
    poll_gemini_response_for_url(cfg, page_id, baseline, None)
}

pub fn poll_gemini_response_for_url(
    cfg: &WebConfig,
    page_id: &str,
    baseline: &ResponseBaseline,
    expected_url: Option<&str>,
) -> Result<(String, String, Value), WebDriverError> {
    poll_gemini_response_for_turn(cfg, page_id, baseline, expected_url, None)
}

pub fn poll_gemini_response_for_turn(
    cfg: &WebConfig,
    page_id: &str,
    baseline: &ResponseBaseline,
    expected_url: Option<&str>,
    expected_tag: Option<&str>,
) -> Result<(String, String, Value), WebDriverError> {
    let mut tracker = TurnPollTracker::new_with_expected_url(cfg, expected_url);
    loop {
        let slice_wait_ms = tracker.next_in_page_wait_ms(cfg);
        let js = build_poll_turn_js_for_turn(baseline, slice_wait_ms, expected_tag);
        let eval_res = eval_poll_with_retry(cfg, page_id, &js, &tracker.last_url)?;
        let mut slot = Value::Null;
        let payload = unwrap_eval_payload(&eval_res, &mut slot);
        match tracker.step(cfg, page_id, payload) {
            PollStepOutcome::Ready {
                url,
                text,
                parsed_json,
            } => return Ok((url, text, parsed_json)),
            PollStepOutcome::ReloadOnce { url, settle_dur } => {
                verify_orca_tab_slug_matches(cfg, page_id, baseline, &url, "before reload")?;
                crate::orca_exec::goto_url(cfg, page_id, &url)?;
                thread::sleep(settle_dur);
                verify_orca_tab_slug_matches(cfg, page_id, baseline, &url, "after reload")?;
            }
            PollStepOutcome::Continue { sleep_dur } => thread::sleep(sleep_dur),
            PollStepOutcome::Failed(err) => return Err(err),
        }
    }
}
