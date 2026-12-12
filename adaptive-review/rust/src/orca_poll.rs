//! In-page DOM baseline capture, async `MutationObserver` send/poll helpers, and 4-state liveness verifier.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::WebConfig;
use crate::orca_exec::{WebDriverError, WebSessionState, run_orca_json, unwrap_eval_payload};
use crate::orca_snapshot::extract_review_json;

pub const GEMINI_APP_URL: &str = "https://gemini.google.com/app";
const MAX_IN_PAGE_LONG_POLL_MS: u64 = 8_000;
const UNBOUNDED_IDLE_START_GUARD_SECS: u64 = 120;
const ZOMBIE_DOM_BUSY_STAGNANT_SECS: u64 = 45;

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
    AuthBlocked,
    IdleOrNotRunning,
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
    let base_text_json =
        serde_json::to_string(&baseline.last_text).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(() => {{
  const baseCount = {base_count};
  const baseLast = {base_last};
  const inspectOnce = () => {{
    const href = location.href || "";
    const host = location.hostname || "";
    const hasChatUi = !!document.querySelector('model-response, rich-textarea, [contenteditable="true"]');
    const hasCaptchaWidget = !!document.querySelector('iframe[src*="recaptcha" i], #captcha-form, [data-sitekey]');
    if (host.includes("accounts.google.com")
        || /\/servicelogin|\/signin|\/challenge\//i.test(href)
        || hasCaptchaWidget
        || (!hasChatUi && /unusual traffic|verify it's you|recaptcha/i.test((document.body && document.body.innerText) || ""))) {{
      return {{ ready: false, isGenerating: false, isNewTurn: false, uiError: "", textLen: 0, thinkingLen: 0, progressLen: 0, authBlocked: true, url: href, text: "" }};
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
    const lastNode = nodes.length > 0 ? nodes[nodes.length - 1] : null;
    const latest = lastNode ? ((lastNode.innerText || "").trim()) : "";
    const isNewTurn = (nodes.length > baseCount) || (latest.length > 0 && latest !== baseLast);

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

    const isGenerating = hasStopOrAnswerBtn || domBusy;
    const hasMarkers = isNewTurn
      && latest.includes("<<<REVIEW_JSON_START>>>")
      && latest.includes("<<<REVIEW_JSON_END>>>")
      && !latest.startsWith("[Review:");
    const ready = !isGenerating && hasMarkers;

    let uiError = "";
    if (!isGenerating && !ready) {{
      const alertNode = document.querySelector('mat-snack-bar-container, simple-snack-bar, .error-banner');
      const alertText = alertNode ? ((alertNode.innerText || "").trim()) : "";
      if (/出错了|发生错误|无法完成|something went wrong|couldn't complete/i.test(alertText)) {{
        uiError = alertText.slice(0, 200);
      }} else if (isNewTurn && /^(出错了|发生错误|无法完成|something went wrong|couldn't complete)/i.test(latest)) {{
        uiError = latest.slice(0, 200);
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
      isNewTurn,
      uiError,
      textLen,
      thinkingLen,
      progressLen: textLen + thinkingLen,
      authBlocked: false,
      url: href,
      text: ready ? latest : ""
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
    let js = build_poll_turn_js(baseline, 0);
    let eval_res = run_orca_json(
        &cfg.orca_bin,
        &["eval", "--page", page_id, "--expression", &js, "--json"],
        None,
    )?;
    let mut slot = Value::Null;
    let payload = unwrap_eval_payload(&eval_res, &mut slot);

    if payload
        .get("authBlocked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(InFlightProbe::AuthBlocked);
    }
    let url = payload
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or(GEMINI_APP_URL)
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
        return Ok(InFlightProbe::Completed {
            url,
            text,
            parsed_json,
        });
    }
    if payload
        .get("isGenerating")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(InFlightProbe::ActiveGenerating { url });
    }
    Ok(InFlightProbe::IdleOrNotRunning)
}

pub enum PollStepOutcome {
    Ready {
        url: String,
        text: String,
        parsed_json: Value,
    },
    Continue {
        sleep_dur: Duration,
    },
    Failed(WebDriverError),
}

/// Shared 4-state liveness & zombie-DOM state machine used by both Orca browser and Chrome drivers.
pub struct TurnPollTracker {
    started_at: Instant,
    deadline: Option<Instant>,
    fast_test_mode: bool,
    prev_progress: Option<(usize, usize)>,
    ever_saw_activity: bool,
    settled_stopped_new_turn_polls: u32,
    settled_idle_since: Option<Instant>,
    settled_ui_error_polls: u32,
    zombie_dom_busy_since: Option<Instant>,
    pub last_url: String,
}

impl TurnPollTracker {
    pub fn new(cfg: &WebConfig) -> Self {
        let started_at = Instant::now();
        let deadline = (cfg.task_timeout_secs > 0)
            .then(|| started_at + Duration::from_secs(cfg.task_timeout_secs));
        Self {
            started_at,
            deadline,
            fast_test_mode: cfg.poll_interval_ms <= 200,
            prev_progress: None,
            ever_saw_activity: false,
            settled_stopped_new_turn_polls: 0,
            settled_idle_since: None,
            settled_ui_error_polls: 0,
            zombie_dom_busy_since: None,
            last_url: GEMINI_APP_URL.to_string(),
        }
    }

    pub fn next_in_page_wait_ms(&self, cfg: &WebConfig) -> u64 {
        if self.fast_test_mode {
            0
        } else if let Some(dl) = self.deadline {
            let rem_ms = dl.saturating_duration_since(Instant::now()).as_millis() as u64;
            rem_ms.min(cfg.poll_interval_ms.clamp(250, MAX_IN_PAGE_LONG_POLL_MS))
        } else {
            cfg.poll_interval_ms.clamp(250, MAX_IN_PAGE_LONG_POLL_MS)
        }
    }

    pub fn step(&mut self, cfg: &WebConfig, page_id: &str, payload: &Value) -> PollStepOutcome {
        if let Some(u) = payload.get("url").and_then(Value::as_str)
            && !u.is_empty()
        {
            self.last_url = u.to_string();
        }

        if payload
            .get("authBlocked")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return PollStepOutcome::Failed(
                WebDriverError::new(
                    "WEB_AUTH_OR_CAPTCHA",
                    "Gemini Web redirected to login or challenge during task execution",
                )
                .with_session(
                    WebSessionState::AuthBlocked,
                    Some(self.last_url.clone()),
                    Some(page_id.to_string()),
                ),
            );
        }

        if payload
            .get("ready")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let parsed_json = extract_review_json(text).unwrap_or_else(|| {
                json!({
                    "decision": "UNKNOWN",
                    "parse_fallback": true
                })
            });
            return PollStepOutcome::Ready {
                url: self.last_url.clone(),
                text: text.to_string(),
                parsed_json,
            };
        }

        let raw_is_generating = payload
            .get("isGenerating")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_stop_or_answer = payload
            .get("hasStopOrAnswerBtn")
            .and_then(Value::as_bool)
            .unwrap_or(raw_is_generating);
        let dom_busy = payload
            .get("domBusy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_new_turn = payload
            .get("isNewTurn")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ui_error = payload
            .get("uiError")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();

        let (text_len, thinking_len) = if is_new_turn {
            let tl = payload.get("textLen").and_then(Value::as_u64);
            let thl = payload.get("thinkingLen").and_then(Value::as_u64);
            match (tl, thl) {
                (Some(a), Some(b)) => (a as usize, b as usize),
                _ => (
                    payload
                        .get("progressLen")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize,
                    0,
                ),
            }
        } else {
            (0, 0)
        };

        let progress_grew = is_new_turn
            && self
                .prev_progress
                .is_some_and(|(pt, pth)| text_len > pt || thinking_len > pth);
        if is_new_turn {
            self.prev_progress = Some((text_len, thinking_len));
        }

        // Zombie `aria-busy="true"` breaker: if "停止回答" / "立即回答" are gone and only orphan
        // `domBusy` remains with zero text/thinking byte growth, expire `domBusy` after grace.
        let zombie_grace = if self.fast_test_mode || cfg.task_timeout_secs < 15 {
            Duration::from_millis(cfg.poll_interval_ms.saturating_mul(4).max(120))
        } else {
            Duration::from_secs(ZOMBIE_DOM_BUSY_STAGNANT_SECS)
        };
        let is_generating = if has_stop_or_answer {
            self.zombie_dom_busy_since = None;
            true
        } else if raw_is_generating && dom_busy {
            if progress_grew {
                self.zombie_dom_busy_since = None;
                true
            } else {
                let z_start = *self.zombie_dom_busy_since.get_or_insert_with(Instant::now);
                z_start.elapsed() < zombie_grace
            }
        } else {
            self.zombie_dom_busy_since = None;
            raw_is_generating
        };

        let active_now = is_generating || progress_grew;

        if active_now {
            self.ever_saw_activity = true;
            self.settled_stopped_new_turn_polls = 0;
            self.settled_idle_since = None;
            self.settled_ui_error_polls = 0;
        } else if !ui_error.is_empty() {
            self.settled_ui_error_polls += 1;
            if self.settled_ui_error_polls >= 2 {
                return PollStepOutcome::Failed(
                    WebDriverError::new(
                        "WEB_SESSION_FAILED_VERIFIED",
                        format!("Gemini Web session stopped with UI error: {ui_error}"),
                    )
                    .with_session(
                        WebSessionState::FailedVerified,
                        Some(self.last_url.clone()),
                        Some(page_id.to_string()),
                    ),
                );
            }
        } else if is_new_turn {
            self.ever_saw_activity = true;
            self.settled_stopped_new_turn_polls += 1;
            let idle_start = *self.settled_idle_since.get_or_insert_with(Instant::now);
            let min_idle_elapsed = self.fast_test_mode
                || cfg.task_timeout_secs < 15
                || idle_start.elapsed() >= Duration::from_secs(6);
            if self.settled_stopped_new_turn_polls >= 3 && min_idle_elapsed {
                return PollStepOutcome::Failed(
                    WebDriverError::new(
                        "WEB_SESSION_STOPPED_WITHOUT_OUTPUT",
                        "Gemini Web generation stopped across 3 consecutive checks without producing review JSON markers",
                    )
                    .with_session(
                        WebSessionState::FailedVerified,
                        Some(self.last_url.clone()),
                        Some(page_id.to_string()),
                    ),
                );
            }
        }

        if let Some(dl) = self.deadline
            && Instant::now() >= dl
        {
            if active_now {
                return PollStepOutcome::Failed(
                    WebDriverError::new(
                        "WEB_SESSION_STILL_RUNNING",
                        format!(
                            "Gemini Web session is still actively generating after {}s window; continue waiting via `ar-route web-wait`",
                            cfg.task_timeout_secs
                        ),
                    )
                    .with_session(
                        WebSessionState::StillRunning,
                        Some(self.last_url.clone()),
                        Some(page_id.to_string()),
                    ),
                );
            }
            return PollStepOutcome::Failed(
                WebDriverError::new(
                    "WEB_REVIEW_TIMEOUT",
                    format!(
                        "timed out after {}s with Gemini Web idle and no review output",
                        cfg.task_timeout_secs
                    ),
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(self.last_url.clone()),
                    Some(page_id.to_string()),
                ),
            );
        }

        if self.deadline.is_none()
            && !self.ever_saw_activity
            && self.started_at.elapsed() >= Duration::from_secs(UNBOUNDED_IDLE_START_GUARD_SECS)
        {
            return PollStepOutcome::Failed(
                WebDriverError::new(
                    "WEB_SESSION_STOPPED_WITHOUT_OUTPUT",
                    format!(
                        "Gemini Web did not start generating within {}s after prompt submission",
                        UNBOUNDED_IDLE_START_GUARD_SECS
                    ),
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(self.last_url.clone()),
                    Some(page_id.to_string()),
                ),
            );
        }

        let sleep_dur = if self.fast_test_mode {
            Duration::from_millis(cfg.poll_interval_ms)
        } else if !ui_error.is_empty() {
            Duration::from_millis(1500)
        } else {
            Duration::from_millis(50)
        };
        PollStepOutcome::Continue { sleep_dur }
    }
}

pub fn poll_gemini_response(
    cfg: &WebConfig,
    page_id: &str,
    baseline: &ResponseBaseline,
) -> Result<(String, String, Value), WebDriverError> {
    let mut tracker = TurnPollTracker::new(cfg);
    loop {
        let slice_wait_ms = tracker.next_in_page_wait_ms(cfg);
        let js = build_poll_turn_js(baseline, slice_wait_ms);
        let eval_res = eval_poll_with_retry(cfg, page_id, &js, &tracker.last_url)?;
        let mut slot = Value::Null;
        let payload = unwrap_eval_payload(&eval_res, &mut slot);
        match tracker.step(cfg, page_id, payload) {
            PollStepOutcome::Ready {
                url,
                text,
                parsed_json,
            } => return Ok((url, text, parsed_json)),
            PollStepOutcome::Continue { sleep_dur } => thread::sleep(sleep_dur),
            PollStepOutcome::Failed(err) => return Err(err),
        }
    }
}
