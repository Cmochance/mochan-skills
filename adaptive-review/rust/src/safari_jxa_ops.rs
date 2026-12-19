//! Safari JXA DOM interaction wrappers (baseline, upload, composer, verify_sent, poll, reload, archive).

use std::path::Path;
use std::time::Instant;

use serde_json::Value;

use crate::config::{SafariDriverConfig, WebConfig};
use crate::orca_exec::{WebDriverError, WebSessionState};
use crate::orca_poll::{GEMINI_APP_URL, ResponseBaseline, build_poll_turn_js_for_turn};
use crate::orca_snapshot::is_reusable_app_thread_url;
use crate::safari_jxa::{
    SafariTabTarget, check_safari_jxa_ok, json_str_or, run_safari_jxa_op, run_safari_jxa_op_until,
    safari_routing_args,
};

pub fn safari_jxa_reload_tab(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    expected_url: &str,
) -> Result<String, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "reload_tab",
            &target.win_id,
            expected_url,
            want_slot,
            want_acct,
        ],
    )?;
    match check_safari_jxa_ok(
        res,
        target,
        "SAFARI_RELOAD_FAILED",
        WebSessionState::FailedVerified,
    ) {
        Ok(ok) => Ok(json_str_or(&ok, "url", "")),
        Err(mut e) if e.code == "WEB_TAB_URL_DRIFTED" => {
            if let Some(observed) = e.session_url.take() {
                let sanitized = observed
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .split('?')
                    .next()
                    .unwrap_or("");
                if !sanitized.is_empty() {
                    e.message = format!("{} (observed: {sanitized})", e.message);
                }
            }
            e.session_url =
                is_reusable_app_thread_url(expected_url).then(|| expected_url.to_string());
            Err(e)
        }
        Err(e) => Err(e),
    }
}

pub fn safari_jxa_capture_baseline(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    expected_slug: &str,
) -> Result<ResponseBaseline, WebDriverError> {
    safari_jxa_capture_baseline_until(cfg, target, scfg, expected_slug, None)
}

pub(crate) fn safari_jxa_capture_baseline_until(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    expected_slug: &str,
    deadline: Option<Instant>,
) -> Result<ResponseBaseline, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "baseline",
            &target.win_id,
            want_slot,
            want_acct,
            expected_slug,
        ],
        deadline,
        "SAFARI_PRE_SUBMIT_TIMEOUT",
    )?;
    let ok = check_safari_jxa_ok(
        res,
        target,
        "SAFARI_BASELINE_FAILED",
        WebSessionState::NotStarted,
    )?;
    let count = ok.get("baselineCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    Ok(ResponseBaseline {
        count,
        last_text: json_str_or(&ok, "lastText", ""),
    })
}

pub fn safari_jxa_upload_bundle_datatransfer(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    bundle_path: &Path,
    expected_slug: &str,
) -> Result<(), WebDriverError> {
    safari_jxa_upload_bundle_datatransfer_until(cfg, target, scfg, bundle_path, expected_slug, None)
}

pub(crate) fn safari_jxa_upload_bundle_datatransfer_until(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    bundle_path: &Path,
    expected_slug: &str,
    deadline: Option<Instant>,
) -> Result<(), WebDriverError> {
    let path_str = bundle_path.to_str().ok_or_else(|| {
        WebDriverError::new(
            "BUNDLE_PATH_UTF8_ERROR",
            format!("bundle path '{}' is not valid UTF-8", bundle_path.display()),
        )
    })?;
    let fname = bundle_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("review_bundle.md");
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "upload_datatransfer",
            &target.win_id,
            path_str,
            fname,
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
        "SAFARI_UPLOAD_FAILED",
        WebSessionState::NotStarted,
    )?;
    Ok(())
}

pub(crate) fn safari_jxa_prepare_composer(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    bundle_file_name: &str,
    expected_slug: &str,
    deadline: Option<Instant>,
) -> Result<(u64, u64), WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "prepare_composer",
            &target.win_id,
            bundle_file_name,
            want_slot,
            want_acct,
            expected_slug,
        ],
        deadline,
        "SAFARI_PRE_SUBMIT_TIMEOUT",
    )?;
    let ok = check_safari_jxa_ok(
        res,
        target,
        "SAFARI_PROMPT_INSERT_FAILED",
        WebSessionState::NotStarted,
    )?;
    let q = ok
        .get("queryCountBefore")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let m = ok
        .get("modelCountBefore")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Ok((q, m))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn safari_jxa_verify_composer(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    prompt: &str,
    bundle_file_name: &str,
    expected_slug: &str,
    deadline: Option<Instant>,
) -> Result<(), WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "verify_composer",
            &target.win_id,
            prompt,
            &cfg.skill_handle,
            bundle_file_name,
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
        "SAFARI_PROMPT_INSERT_FAILED",
        WebSessionState::NotStarted,
    )?;
    Ok(())
}

pub fn safari_jxa_insert_prompt(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    prompt: &str,
    expected_slug: &str,
) -> Result<(u64, u64), WebDriverError> {
    safari_jxa_insert_prompt_until(cfg, target, scfg, prompt, expected_slug, None)
}

pub(crate) fn safari_jxa_insert_prompt_until(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    prompt: &str,
    expected_slug: &str,
    deadline: Option<Instant>,
) -> Result<(u64, u64), WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "insert_prompt",
            &target.win_id,
            &cfg.skill_handle,
            prompt,
            want_slot,
            want_acct,
            expected_slug,
        ],
        deadline,
        "SAFARI_PRE_SUBMIT_TIMEOUT",
    )?;
    let ok = check_safari_jxa_ok(
        res,
        target,
        "SAFARI_PROMPT_INSERT_FAILED",
        WebSessionState::NotStarted,
    )?;
    let q = ok
        .get("queryCountBefore")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let m = ok
        .get("modelCountBefore")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Ok((q, m))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn safari_jxa_verify_sent_until(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    query_count_before: u64,
    model_count_before: u64,
    expected_slug: &str,
    deadline: Option<Instant>,
) -> Result<bool, WebDriverError> {
    let q_str = query_count_before.to_string();
    let m_str = model_count_before.to_string();
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "verify_sent",
            &target.win_id,
            &q_str,
            &m_str,
            want_slot,
            want_acct,
            expected_slug,
        ],
        deadline,
        "SAFARI_SEND_UNCONFIRMED",
    )?;
    if res.get("ok") == Some(&Value::Bool(false)) {
        return Err(check_safari_jxa_ok(
            res,
            target,
            "SAFARI_SEND_UNCONFIRMED",
            WebSessionState::FailedVerified,
        )
        .unwrap_err());
    }
    Ok(res
        .get("submitted")
        .and_then(Value::as_bool)
        .unwrap_or(false))
}

pub fn safari_jxa_poll_turn_once(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    baseline: &ResponseBaseline,
    expected_slug: &str,
) -> Result<Value, WebDriverError> {
    safari_jxa_poll_turn_once_for_turn(cfg, target, scfg, baseline, expected_slug, None)
}

pub(crate) fn safari_jxa_poll_turn_once_for_turn(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    baseline: &ResponseBaseline,
    expected_slug: &str,
    expected_tag: Option<&str>,
) -> Result<Value, WebDriverError> {
    let js = build_poll_turn_js_for_turn(baseline, 0, expected_tag);
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "poll_turn",
            &target.win_id,
            &js,
            want_slot,
            want_acct,
            expected_slug,
        ],
    )?;
    if res.get("ok") == Some(&Value::Bool(false)) {
        return Err(check_safari_jxa_ok(
            res,
            target,
            "SAFARI_POLL_FAILED",
            WebSessionState::FailedVerified,
        )
        .unwrap_err());
    }
    Ok(res)
}

pub fn safari_jxa_archive_thread(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    thread_tag: &str,
    url_slug: &str,
    project: &str,
) -> Result<String, String> {
    let fb = cfg.archive_fallback.as_str();
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "archive_thread",
            &target.win_id,
            thread_tag,
            url_slug,
            fb,
            project,
            want_slot,
            want_acct,
        ],
    )
    .map_err(|e| format!("{}: {}", e.code, e.message))?;
    if !res.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let detail = json_str_or(&res, "error", "unknown Safari JXA archive failure");
        return Err(format!("Safari sidebar archive failed: {detail}"));
    }
    Ok(json_str_or(&res, "action", "deleted"))
}

pub fn safari_default_app_url() -> &'static str {
    GEMINI_APP_URL
}
