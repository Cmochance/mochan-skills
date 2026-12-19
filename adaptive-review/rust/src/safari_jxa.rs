//! macOS Safari JXA (`osascript -l JavaScript`) runner with bounded streaming pipes,
//! shared deadline clamping, zero-focus launch, and guarded DOM helpers.

use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::bounded_io::{
    DEFAULT_PIPE_GRACE, clamp_sleep_to_deadline, clamp_timeout_to_deadline,
    collect_pipes_with_shared_grace, spawn_bounded_reader,
};
use crate::chrome_jxa::{MAX_JXA_PIPE_BYTES, PER_JXA_TIMEOUT_SECS, wait_child_with_timeout};
use crate::config::{SafariDriverConfig, WebConfig, extract_gemini_user_slot};
use crate::orca_exec::{WebDriverError, WebSessionState};
use crate::orca_poll::ResponseBaseline;
use crate::orca_snapshot::is_auth_or_captcha_blocked;
use crate::safari_jxa_script::SAFARI_JXA_DISPATCH_SCRIPT;

pub use crate::safari_jxa_ops::*;

#[derive(Debug, Clone)]
pub struct SafariTabTarget {
    pub win_id: String,
    pub url: String,
}

impl SafariTabTarget {
    pub fn to_page_id(&self) -> String {
        format!("safari:{}", self.win_id)
    }

    pub fn parse_page_id(raw: &str) -> Option<String> {
        let rest = raw.strip_prefix("safari:")?;
        if rest.is_empty() || rest.contains(':') {
            return None;
        }
        Some(rest.to_string())
    }
}

pub(crate) fn json_str_or(v: &Value, key: &str, default: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or(default)
        .to_string()
}

fn is_safari_apple_events_js_disabled_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    msg.contains("允许来自 Apple 事件的 JavaScript")
        || msg.contains("允许 Apple 事件中的 JavaScript")
        || lower.contains("allow javascript from apple events")
        || (lower.contains("javascript") && msg.contains("(12)"))
}

pub fn run_safari_jxa_op(cfg: &WebConfig, op_args: &[&str]) -> Result<Value, WebDriverError> {
    run_safari_jxa_op_until(cfg, op_args, None, "SAFARI_OSASCRIPT_TIMEOUT")
}

/// Execute one parameterized Safari JXA operation with bounded streaming pipes and shared deadline.
pub fn run_safari_jxa_op_until(
    cfg: &WebConfig,
    op_args: &[&str],
    deadline: Option<Instant>,
    timeout_code: &'static str,
) -> Result<Value, WebDriverError> {
    let op = op_args.first().copied().unwrap_or("");
    let timeout = clamp_timeout_to_deadline(
        Duration::from_secs(PER_JXA_TIMEOUT_SECS),
        deadline,
        timeout_code,
        op,
    )?;

    let mut cmd = Command::new(&cfg.chrome_runtime.osascript_bin);
    cmd.args(["-l", "JavaScript", "-e", SAFARI_JXA_DISPATCH_SCRIPT, "--"])
        .args(op_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        WebDriverError::new(
            "SAFARI_OSASCRIPT_FAILED",
            format!("failed to spawn osascript for safari op '{op}': {e}"),
        )
    })?;

    let out_h = spawn_bounded_reader(child.stdout.take(), MAX_JXA_PIPE_BYTES);
    let err_h = spawn_bounded_reader(child.stderr.take(), MAX_JXA_PIPE_BYTES);

    let status = wait_child_with_timeout(
        &mut child,
        timeout,
        timeout_code,
        format!(
            "safari osascript op '{op}' timed out after {}ms",
            timeout.as_millis()
        ),
        "SAFARI_OSASCRIPT_FAILED",
        "failed waiting on safari osascript",
    )?;

    let (stdout_bytes, stderr_bytes) =
        collect_pipes_with_shared_grace(out_h, err_h, None, DEFAULT_PIPE_GRACE);
    let stdout_str = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    let stderr_str = String::from_utf8_lossy(&stderr_bytes).trim().to_string();

    if !status.success() {
        if is_safari_apple_events_js_disabled_error(&stderr_str)
            || is_safari_apple_events_js_disabled_error(&stdout_str)
        {
            return Err(WebDriverError::new(
                "SAFARI_APPLE_EVENTS_JS_DISABLED",
                "Safari 'Allow JavaScript from Apple Events' is disabled; enable it once in Safari menu: 开发 (Develop) -> 允许来自 Apple 事件的 JavaScript",
            )
            .with_session(WebSessionState::NotStarted, None, None));
        }
        return Err(WebDriverError::new(
            "SAFARI_OSASCRIPT_FAILED",
            format!("safari osascript op '{op}' exited with {status} (reason: non_zero_exit)"),
        ));
    }

    serde_json::from_str::<Value>(&stdout_str).map_err(|_| {
        WebDriverError::new(
            "SAFARI_INVALID_JSON",
            format!("invalid JSON from safari osascript op '{op}' (reason: json_parse_error)"),
        )
    })
}

pub(crate) fn safari_routing_args(scfg: &SafariDriverConfig) -> (&str, &str) {
    let slot = extract_gemini_user_slot(&scfg.app_url).unwrap_or("");
    let acct = scfg.account_selector.as_deref().unwrap_or("");
    (slot, acct)
}

pub(crate) fn check_safari_jxa_ok(
    res: Value,
    target: &SafariTabTarget,
    fallback_code: &'static str,
    default_state: WebSessionState,
) -> Result<Value, WebDriverError> {
    if res.get("ok").and_then(Value::as_bool).unwrap_or(true) {
        return Ok(res);
    }
    let code = match res.get("error_code").and_then(Value::as_str) {
        Some("WEB_MODE_UNAVAILABLE") => "WEB_MODE_UNAVAILABLE",
        Some("WEB_MODEL_UNAVAILABLE") => "WEB_MODEL_UNAVAILABLE",
        Some("WEB_THINKING_UNAVAILABLE") => "WEB_THINKING_UNAVAILABLE",
        Some("WEB_TAB_URL_DRIFTED") => "WEB_TAB_URL_DRIFTED",
        Some("WEB_TAB_NOT_FOUND") => "WEB_TAB_NOT_FOUND",
        Some("WEB_AUTH_OR_CAPTCHA") => "WEB_AUTH_OR_CAPTCHA",
        Some("SAFARI_ACCOUNT_MISMATCH") => "SAFARI_ACCOUNT_MISMATCH",
        Some("SAFARI_WINDOW_BUSY") => "SAFARI_WINDOW_BUSY",
        Some("SAFARI_HISTORY_HYDRATION_TIMEOUT") => "SAFARI_HISTORY_HYDRATION_TIMEOUT",
        Some("SAFARI_ATTACHMENT_LOST") => "SAFARI_ATTACHMENT_LOST",
        Some("SAFARI_COMPOSER_DIRTY") => "SAFARI_COMPOSER_DIRTY",
        Some("SAFARI_PROMPT_INSERT_FAILED") => "SAFARI_PROMPT_INSERT_FAILED",
        Some("WEB_PROJECT_THREAD_NOT_FOUND") => "WEB_PROJECT_THREAD_NOT_FOUND",
        Some("WEB_PROJECT_THREAD_AMBIGUOUS") => "WEB_PROJECT_THREAD_AMBIGUOUS",
        Some("WEB_PROJECT_THREAD_MODE_MISMATCH") => "WEB_PROJECT_THREAD_MODE_MISMATCH",
        _ => fallback_code,
    };
    let detail = res
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("Safari JXA operation failed");
    let state = if code == "WEB_AUTH_OR_CAPTCHA"
        || res
            .get("authBlocked")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        WebSessionState::AuthBlocked
    } else if matches!(
        code,
        "SAFARI_HISTORY_HYDRATION_TIMEOUT"
            | "SAFARI_ACCOUNT_MISMATCH"
            | "SAFARI_WINDOW_BUSY"
            | "SAFARI_ATTACHMENT_LOST"
            | "SAFARI_COMPOSER_DIRTY"
            | "SAFARI_PROMPT_INSERT_FAILED"
            | "WEB_MODE_UNAVAILABLE"
            | "WEB_MODEL_UNAVAILABLE"
            | "WEB_THINKING_UNAVAILABLE"
            | "WEB_PROJECT_THREAD_NOT_FOUND"
            | "WEB_PROJECT_THREAD_AMBIGUOUS"
            | "WEB_PROJECT_THREAD_MODE_MISMATCH"
    ) {
        WebSessionState::NotStarted
    } else {
        default_state
    };
    let mut err = WebDriverError::new(code, detail);
    err.session_state = state;
    err.browser_page_id = Some(target.to_page_id());
    if let Some(u) = res
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        err.session_url = Some(u.to_string());
    }
    Err(err)
}

fn list_existing_safari_win_ids_csv(cfg: &WebConfig, deadline: Option<Instant>) -> String {
    run_safari_jxa_op_until(
        cfg,
        &["list_win_ids"],
        deadline,
        "SAFARI_PRE_SUBMIT_TIMEOUT",
    )
    .ok()
    .filter(|v| v.get("ok").and_then(Value::as_bool).unwrap_or(false))
    .map(|v| {
        v.get("winIds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default()
    })
    .unwrap_or_else(|| "__LIST_FAILED__".to_string())
}

struct SafariDiscoverOutcome {
    target: Option<SafariTabTarget>,
    reject: Option<(&'static str, String)>,
}

fn probe_safari_discover(
    cfg: &WebConfig,
    want_win: &str,
    scfg: &SafariDriverConfig,
    phase: &str,
    pre_win_csv: &str,
    exclude_win: &str,
    deadline: Option<Instant>,
) -> Result<SafariDiscoverOutcome, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let mut args = vec![
        "discover_or_verify",
        want_win,
        want_slot,
        want_acct,
        phase,
        pre_win_csv,
    ];
    if !exclude_win.is_empty() {
        args.push(exclude_win);
    }
    let res = run_safari_jxa_op_until(cfg, &args, deadline, "SAFARI_PRE_SUBMIT_TIMEOUT")?;
    if !res.get("found").and_then(Value::as_bool).unwrap_or(false) {
        let reject = res
            .get("rejectCode")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|c| {
                let code = match c {
                    "SAFARI_ACCOUNT_MISMATCH" => "SAFARI_ACCOUNT_MISMATCH",
                    "WEB_TAB_URL_DRIFTED" => "WEB_TAB_URL_DRIFTED",
                    "SAFARI_WINDOW_BUSY" => "SAFARI_WINDOW_BUSY",
                    _ => "SAFARI_WINDOW_OPEN_TIMEOUT",
                };
                (code, json_str_or(&res, "rejectError", "window_rejected"))
            });
        return Ok(SafariDiscoverOutcome {
            target: None,
            reject,
        });
    }
    let target = SafariTabTarget {
        win_id: json_str_or(&res, "winId", ""),
        url: json_str_or(&res, "url", &scfg.app_url),
    };
    if res
        .get("authBlocked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || is_auth_or_captcha_blocked(&target.url, "")
    {
        let page_id = target.to_page_id();
        return Err(WebDriverError::new(
            "WEB_AUTH_OR_CAPTCHA",
            "Safari is not signed in to Gemini or encountered a verification challenge",
        )
        .with_session(
            WebSessionState::AuthBlocked,
            Some(target.url),
            Some(page_id),
        ));
    }
    Ok(SafariDiscoverOutcome {
        target: Some(target),
        reject: None,
    })
}

pub fn launch_background_safari_window(
    cfg: &WebConfig,
    scfg: &SafariDriverConfig,
) -> Result<Option<String>, WebDriverError> {
    launch_background_safari_window_until(cfg, scfg, None)
}

pub(crate) fn launch_background_safari_window_until(
    cfg: &WebConfig,
    scfg: &SafariDriverConfig,
    deadline: Option<Instant>,
) -> Result<Option<String>, WebDriverError> {
    // Zero-focus rule: NEVER call `open -g -a Safari` when Safari is already running.
    let first = run_safari_jxa_op_until(
        cfg,
        &["open_window", &scfg.app_url],
        deadline,
        "SAFARI_PRE_SUBMIT_TIMEOUT",
    )?;
    let opened = if first
        .get("notRunning")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let open_timeout = clamp_timeout_to_deadline(
            Duration::from_secs(15),
            deadline,
            "SAFARI_PRE_SUBMIT_TIMEOUT",
            "open_safari",
        )?;
        let mut cmd = Command::new(&cfg.chrome_runtime.open_bin);
        cmd.args(["-g", "-a", "Safari"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| {
            WebDriverError::new(
                "SAFARI_LAUNCH_FAILED",
                format!(
                    "failed launching Safari via '{}': {e}",
                    cfg.chrome_runtime.open_bin.display()
                ),
            )
            .with_session(WebSessionState::NotStarted, None, None)
        })?;
        let err_h = spawn_bounded_reader(child.stderr.take(), 64 * 1024);
        let status = wait_child_with_timeout(
            &mut child,
            open_timeout,
            "SAFARI_LAUNCH_TIMEOUT",
            "timed out waiting for `open -g -a Safari`".to_string(),
            "SAFARI_LAUNCH_FAILED",
            "failed waiting on open Safari",
        )
        .map_err(|e| e.with_session(WebSessionState::NotStarted, None, None))?;
        let _ = collect_pipes_with_shared_grace(None, err_h, None, DEFAULT_PIPE_GRACE);
        if !status.success() {
            return Err(WebDriverError::new(
                "SAFARI_LAUNCH_FAILED",
                format!("open Safari exited with {status}"),
            )
            .with_session(WebSessionState::NotStarted, None, None));
        }
        run_safari_jxa_op_until(
            cfg,
            &["open_window", &scfg.app_url],
            deadline,
            "SAFARI_PRE_SUBMIT_TIMEOUT",
        )?
    } else {
        first
    };

    if !opened.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let detail = json_str_or(&opened, "error", "safari_open_window_failed");
        return Err(
            WebDriverError::new("SAFARI_LAUNCH_FAILED", detail).with_session(
                WebSessionState::NotStarted,
                None,
                None,
            ),
        );
    }
    let win_id = opened
        .get("winId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            WebDriverError::new(
                "SAFARI_LAUNCH_FAILED",
                "Safari open_window returned ok=true with empty winId",
            )
            .with_session(WebSessionState::NotStarted, None, None)
        })?;
    Ok(Some(win_id))
}

pub fn ensure_safari_gemini_tab(
    cfg: &WebConfig,
    preferred_page_id: Option<&str>,
    scfg: &SafariDriverConfig,
) -> Result<SafariTabTarget, WebDriverError> {
    ensure_safari_gemini_tab_with_opts(cfg, preferred_page_id, scfg, None, None)
}

pub(crate) fn ensure_safari_gemini_tab_with_opts(
    cfg: &WebConfig,
    preferred_page_id: Option<&str>,
    scfg: &SafariDriverConfig,
    exclude_win_id: Option<&str>,
    deadline: Option<Instant>,
) -> Result<SafariTabTarget, WebDriverError> {
    let _ = run_safari_jxa_op_until(cfg, &["preflight"], deadline, "SAFARI_PRE_SUBMIT_TIMEOUT")?;
    let exclude = exclude_win_id.unwrap_or("");
    let want_win = preferred_page_id
        .and_then(SafariTabTarget::parse_page_id)
        .filter(|w| exclude.is_empty() || w != exclude)
        .unwrap_or_default();

    if let Some(found) =
        probe_safari_discover(cfg, &want_win, scfg, "pre", "", exclude, deadline)?.target
    {
        return Ok(found);
    }

    let pre_win_csv = list_existing_safari_win_ids_csv(cfg, deadline);
    let opened_win =
        launch_background_safari_window_until(cfg, scfg, deadline)?.unwrap_or_default();

    let local_wait_dl = Instant::now() + Duration::from_secs(15);
    let wait_deadline = match deadline {
        Some(dl) => dl.min(local_wait_dl),
        None => local_wait_dl,
    };
    let step_sleep = Duration::from_millis(cfg.poll_interval_ms.clamp(25, 350));
    let mut last_reject: Option<(&'static str, String)> = None;
    loop {
        let out = probe_safari_discover(
            cfg,
            &opened_win,
            scfg,
            "post",
            &pre_win_csv,
            exclude,
            deadline,
        )?;
        if let Some(target) = out.target {
            return Ok(target);
        }
        if out.reject.is_some() {
            last_reject = out.reject;
        }
        if Instant::now() >= wait_deadline {
            if deadline.is_some_and(|dl| Instant::now() >= dl) {
                return Err(WebDriverError::new(
                    "SAFARI_PRE_SUBMIT_TIMEOUT",
                    "pre-submit deadline exceeded waiting for Safari Gemini window",
                )
                .with_session(WebSessionState::NotStarted, None, None));
            }
            if let Some((code, msg)) = last_reject {
                return Err(WebDriverError::new(
                    code,
                    format!("Safari window rejected during verification: {msg}"),
                )
                .with_session(WebSessionState::NotStarted, None, None));
            }
            return Err(WebDriverError::new(
                "SAFARI_WINDOW_OPEN_TIMEOUT",
                "timed out waiting for dedicated background Safari Gemini window to finish loading",
            )
            .with_session(WebSessionState::NotStarted, None, None));
        }
        if let Some(s) = clamp_sleep_to_deadline(step_sleep, Some(wait_deadline)) {
            thread::sleep(s);
        }
    }
}

pub fn find_existing_safari_gemini_tab(
    cfg: &WebConfig,
    preferred_page_id: Option<&str>,
    scfg: &SafariDriverConfig,
) -> Result<Option<SafariTabTarget>, WebDriverError> {
    let _ = run_safari_jxa_op(cfg, &["preflight"])?;
    let want_win = preferred_page_id
        .and_then(SafariTabTarget::parse_page_id)
        .unwrap_or_default();
    Ok(probe_safari_discover(cfg, &want_win, scfg, "wait", "", "", None)?.target)
}

pub fn safari_jxa_verify_target(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    expected_slug: &str,
    require_idle: bool,
) -> Result<String, WebDriverError> {
    safari_jxa_verify_target_until(cfg, target, scfg, expected_slug, require_idle, None)
}

pub(crate) fn safari_jxa_verify_target_until(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    expected_slug: &str,
    require_idle: bool,
    deadline: Option<Instant>,
) -> Result<String, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let idle_flag = if require_idle { "1" } else { "0" };
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "verify_target",
            &target.win_id,
            want_slot,
            want_acct,
            expected_slug,
            idle_flag,
        ],
        deadline,
        "SAFARI_PRE_SUBMIT_TIMEOUT",
    )?;
    let ok = check_safari_jxa_ok(
        res,
        target,
        "SAFARI_TARGET_VERIFICATION_FAILED",
        WebSessionState::NotStarted,
    )?;
    Ok(json_str_or(&ok, "url", &target.url))
}

pub fn safari_jxa_goto_and_wait_history(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    url: &str,
) -> Result<(String, ResponseBaseline), WebDriverError> {
    safari_jxa_goto_and_wait_history_mode(cfg, target, scfg, url, "1", None)
}

pub(crate) fn safari_jxa_goto_and_wait_history_mode(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    url: &str,
    wait_mode: &str,
    deadline: Option<Instant>,
) -> Result<(String, ResponseBaseline), WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "goto_url",
            &target.win_id,
            url,
            want_slot,
            want_acct,
            wait_mode,
        ],
        deadline,
        "SAFARI_PRE_SUBMIT_TIMEOUT",
    )?;
    let ok = check_safari_jxa_ok(
        res,
        target,
        "SAFARI_HISTORY_HYDRATION_TIMEOUT",
        WebSessionState::NotStarted,
    )?;
    let count = ok.get("baselineCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    Ok((
        json_str_or(&ok, "url", url),
        ResponseBaseline {
            count,
            last_text: json_str_or(&ok, "lastText", ""),
        },
    ))
}

pub fn safari_jxa_prepare_new_chat(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    effective_model: &str,
    mode: &str,
    thinking_level: Option<&str>,
    deadline: Option<Instant>,
) -> Result<String, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "prepare_chat",
            &target.win_id,
            effective_model,
            thinking_level.unwrap_or(""),
            mode,
            &scfg.app_url,
            want_slot,
            want_acct,
        ],
        deadline,
        "SAFARI_PRE_SUBMIT_TIMEOUT",
    )?;
    let ok = check_safari_jxa_ok(
        res,
        target,
        "SAFARI_PREPARE_CHAT_FAILED",
        WebSessionState::NotStarted,
    )?;
    Ok(json_str_or(&ok, "url", &scfg.app_url))
}

pub(crate) fn safari_jxa_set_model_in_thread(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    effective_model: &str,
    expected_slug: &str,
    deadline: Option<Instant>,
) -> Result<(), WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "set_model",
            &target.win_id,
            effective_model,
            want_slot,
            want_acct,
            expected_slug,
        ],
        deadline,
        "SAFARI_PRE_SUBMIT_TIMEOUT",
    )?;
    check_safari_jxa_ok(
        res,
        target,
        "WEB_MODEL_UNAVAILABLE",
        WebSessionState::NotStarted,
    )?;
    Ok(())
}

pub fn safari_jxa_set_thinking_in_thread(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    thinking_level: Option<&str>,
    expected_slug: &str,
) -> Result<(), WebDriverError> {
    safari_jxa_set_thinking_in_thread_until(cfg, target, scfg, thinking_level, expected_slug, None)
}

pub(crate) fn safari_jxa_set_thinking_in_thread_until(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    thinking_level: Option<&str>,
    expected_slug: &str,
    deadline: Option<Instant>,
) -> Result<(), WebDriverError> {
    let Some(lvl) = thinking_level else {
        return Ok(());
    };
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "set_thinking",
            &target.win_id,
            lvl,
            want_slot,
            want_acct,
            expected_slug,
        ],
        deadline,
        "SAFARI_PRE_SUBMIT_TIMEOUT",
    )?;
    check_safari_jxa_ok(
        res,
        target,
        "WEB_THINKING_UNAVAILABLE",
        WebSessionState::NotStarted,
    )?;
    Ok(())
}
