//! Safari native background composer input (`orca computer set-value` + normalized full readback)
//! and pure `orca computer click` two-phase submission (zero synthetic JS click fallback).

use std::collections::HashSet;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::bounded_io::clamp_sleep_to_deadline;
use crate::chrome_driver::parse_send_button_index;
use crate::config::{SafariDriverConfig, WebConfig};
use crate::orca_exec::{WebDriverError, WebSessionState, run_orca_json_until};
use crate::safari_jxa::{
    SafariTabTarget, safari_jxa_insert_prompt_until, safari_jxa_prepare_composer,
    safari_jxa_verify_composer, safari_jxa_verify_sent_until, safari_jxa_verify_target_until,
};

pub(crate) enum SafariSubmitOutcome {
    Confirmed,
    ClickedUnconfirmed { inner_err: Option<WebDriverError> },
}

fn parse_composer_textbox_index(state_val: &Value) -> Option<u64> {
    let disabled: HashSet<u64> = state_val
        .pointer("/result/snapshot/disabledElementIndexes")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    let tree = state_val
        .pointer("/result/snapshot/treeText")
        .and_then(Value::as_str)?;
    for raw_line in tree.lines() {
        let trimmed = raw_line.trim();
        let Some((idx_tok, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(idx) = idx_tok.parse::<u64>() else {
            continue;
        };
        if disabled.contains(&idx) {
            continue;
        }
        let rest_l = rest.trim().to_ascii_lowercase();
        if rest_l.contains("搜索对话") || rest_l.contains("search chat") {
            continue;
        }
        if rest_l.starts_with("textbox ")
            || rest_l.starts_with("textarea ")
            || rest_l.starts_with("text area ")
            || rest_l.contains("问问 gemini")
            || rest_l.contains("ask gemini")
            || rest_l.contains("描述任务")
            || rest_l.contains("describe a task")
            || rest_l.contains("输入提示")
            || rest_l.contains("enter a prompt")
        {
            return Some(idx);
        }
    }
    None
}

/// Prepare composer, write prompt (preferring native `orca computer set-value` with full normalized
/// readback verification), and submit strictly via native `orca computer click`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn insert_and_submit_safari_prompt(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    prompt: &str,
    bundle_path: &Path,
    session_label: &str,
    expected_slug: &str,
    pre_submit_deadline: Option<Instant>,
) -> Result<SafariSubmitOutcome, WebDriverError> {
    let fname = bundle_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("review_bundle.md");
    let (mut q_before, mut mr_before) =
        safari_jxa_prepare_composer(cfg, target, scfg, fname, expected_slug, pre_submit_deadline)?;

    let cu_session = format!("ar-safari-{session_label}");
    let mut composer_filled_via_ax = false;
    let mut cached_send_idx: Option<u64> = None;

    for query_kw in ["问问", "Gemini", "描述任务", "发送", "Send"] {
        let Ok(state_val) = run_orca_json_until(
            &cfg.orca_bin,
            &[
                "computer",
                "get-app-state",
                "--app",
                "com.apple.Safari",
                "--window-id",
                &target.win_id,
                "--session",
                &cu_session,
                "--query",
                query_kw,
                "--no-screenshot",
                "--json",
            ],
            None,
            pre_submit_deadline,
            "SAFARI_PRE_SUBMIT_TIMEOUT",
        ) else {
            if pre_submit_deadline.is_some_and(|dl| Instant::now() >= dl) {
                return Err(WebDriverError::new(
                    "SAFARI_PRE_SUBMIT_TIMEOUT",
                    "pre-submit deadline exceeded while inspecting Safari composer",
                )
                .with_session(
                    WebSessionState::NotStarted,
                    Some(target.url.clone()),
                    Some(target.to_page_id()),
                ));
            }
            continue;
        };
        if cached_send_idx.is_none() {
            cached_send_idx = parse_send_button_index(&state_val);
        }
        if let Some(tb_idx) = parse_composer_textbox_index(&state_val) {
            let tb_str = tb_idx.to_string();
            let set_res = run_orca_json_until(
                &cfg.orca_bin,
                &[
                    "computer",
                    "set-value",
                    "--app",
                    "com.apple.Safari",
                    "--window-id",
                    &target.win_id,
                    "--session",
                    &cu_session,
                    "--element-index",
                    &tb_str,
                    "--value-stdin",
                    "--no-screenshot",
                    "--json",
                ],
                Some(prompt.as_bytes()),
                pre_submit_deadline,
                "SAFARI_PRE_SUBMIT_TIMEOUT",
            );
            match set_res {
                Ok(_) => {
                    safari_jxa_verify_composer(
                        cfg,
                        target,
                        scfg,
                        prompt,
                        fname,
                        expected_slug,
                        pre_submit_deadline,
                    )?;
                    composer_filled_via_ax = true;
                    break;
                }
                Err(e)
                    if matches!(e.code, "ORCA_COMMAND_FAILED" | "ORCA_API_ERROR") && {
                        let lower = e.message.to_ascii_lowercase();
                        lower.contains("verification_failed")
                            || lower.contains("set-value did not take effect")
                    } =>
                {
                    // Known AX contenteditable @skill chip quirk: accept ONLY if DOM readback
                    // passes exact full-prompt normalized equality + attachment in place.
                    safari_jxa_verify_composer(
                        cfg,
                        target,
                        scfg,
                        prompt,
                        fname,
                        expected_slug,
                        pre_submit_deadline,
                    )?;
                    composer_filled_via_ax = true;
                    break;
                }
                Err(e) => {
                    return Err(WebDriverError::new(
                        if e.code == "SAFARI_PRE_SUBMIT_TIMEOUT" {
                            "SAFARI_PRE_SUBMIT_TIMEOUT"
                        } else {
                            "SAFARI_PROMPT_INSERT_FAILED"
                        },
                        format!("Safari native set-value failed: {}", e.message),
                    )
                    .with_session(
                        WebSessionState::NotStarted,
                        Some(target.url.clone()),
                        Some(target.to_page_id()),
                    ));
                }
            }
        }
    }

    if !composer_filled_via_ax {
        let (qb, mb) = safari_jxa_insert_prompt_until(
            cfg,
            target,
            scfg,
            prompt,
            expected_slug,
            pre_submit_deadline,
        )?;
        q_before = qb;
        mr_before = mb;
    }

    // Mandatory pre-click checks: budget remaining + composer & attachment verified + target guard.
    if pre_submit_deadline.is_some_and(|dl| Instant::now() >= dl) {
        return Err(WebDriverError::new(
            "SAFARI_PRE_SUBMIT_TIMEOUT",
            "pre-submit deadline exceeded before clicking Send",
        )
        .with_session(
            WebSessionState::NotStarted,
            Some(target.url.clone()),
            Some(target.to_page_id()),
        ));
    }
    safari_jxa_verify_composer(
        cfg,
        target,
        scfg,
        prompt,
        fname,
        expected_slug,
        pre_submit_deadline,
    )?;
    let _ = safari_jxa_verify_target_until(
        cfg,
        target,
        scfg,
        expected_slug,
        true,
        pre_submit_deadline,
    )?;

    let fast_mode = cfg.poll_interval_ms <= 200;
    let ready_attempts = if fast_mode { 2 } else { 18 };
    let ready_sleep = if fast_mode {
        Duration::from_millis(15)
    } else {
        Duration::from_millis(450)
    };

    let mut clicked_via_ax = false;
    'wait_enable: for attempt in 0..ready_attempts {
        if pre_submit_deadline.is_some_and(|dl| Instant::now() >= dl) {
            return Err(WebDriverError::new(
                "SAFARI_PRE_SUBMIT_TIMEOUT",
                "pre-submit deadline exceeded before native Send click",
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(target.url.clone()),
                Some(target.to_page_id()),
            ));
        }
        let mut send_idx_opt = cached_send_idx.take();
        if send_idx_opt.is_none() {
            for query_kw in ["发送", "Send"] {
                let Ok(state_val) = run_orca_json_until(
                    &cfg.orca_bin,
                    &[
                        "computer",
                        "get-app-state",
                        "--app",
                        "com.apple.Safari",
                        "--window-id",
                        &target.win_id,
                        "--session",
                        &cu_session,
                        "--query",
                        query_kw,
                        "--no-screenshot",
                        "--json",
                    ],
                    None,
                    pre_submit_deadline,
                    "SAFARI_PRE_SUBMIT_TIMEOUT",
                ) else {
                    continue;
                };
                if let Some(idx) = parse_send_button_index(&state_val) {
                    send_idx_opt = Some(idx);
                    break;
                }
            }
        }
        if let Some(send_idx) = send_idx_opt {
            if pre_submit_deadline.is_some_and(|dl| Instant::now() >= dl) {
                return Err(WebDriverError::new(
                    "SAFARI_PRE_SUBMIT_TIMEOUT",
                    "pre-submit deadline exceeded immediately before click",
                )
                .with_session(
                    WebSessionState::NotStarted,
                    Some(target.url.clone()),
                    Some(target.to_page_id()),
                ));
            }
            let idx_str = send_idx.to_string();
            if run_orca_json_until(
                &cfg.orca_bin,
                &[
                    "computer",
                    "click",
                    "--app",
                    "com.apple.Safari",
                    "--window-id",
                    &target.win_id,
                    "--session",
                    &cu_session,
                    "--element-index",
                    &idx_str,
                    "--no-screenshot",
                    "--json",
                ],
                None,
                pre_submit_deadline,
                "SAFARI_PRE_SUBMIT_TIMEOUT",
            )
            .is_ok()
            {
                clicked_via_ax = true;
                break 'wait_enable;
            }
        }
        if attempt + 1 < ready_attempts {
            let Some(s) = clamp_sleep_to_deadline(ready_sleep, pre_submit_deadline) else {
                break;
            };
            thread::sleep(s);
        }
    }

    if !clicked_via_ax {
        return Err(WebDriverError::new(
            "SAFARI_SEND_CLICK_FAILED",
            "Safari Send button could not be clicked via `orca computer click` (synthetic JS click fallback is disabled)",
        )
        .with_session(
            WebSessionState::NotStarted,
            Some(target.url.clone()),
            Some(target.to_page_id()),
        ));
    }

    // Phase 2: Post-click confirmation under independent verify budget (10s prod / 160ms fast).
    // Any unconfirmed timeout OR post-click error (including WEB_TAB_URL_DRIFTED) returns
    // `ClickedUnconfirmed` so the driver persists `send_unconfirmed` and NEVER double-submits.
    let verify_budget = if fast_mode {
        Duration::from_millis(160)
    } else {
        Duration::from_secs(10)
    };
    let verify_deadline = Instant::now() + verify_budget;
    let verify_sleep = Duration::from_millis(cfg.poll_interval_ms.clamp(20, 200));
    loop {
        match safari_jxa_verify_sent_until(
            cfg,
            target,
            scfg,
            q_before,
            mr_before,
            expected_slug,
            Some(verify_deadline),
        ) {
            Ok(true) => return Ok(SafariSubmitOutcome::Confirmed),
            Ok(false) => {
                let Some(s) = clamp_sleep_to_deadline(verify_sleep, Some(verify_deadline)) else {
                    return Ok(SafariSubmitOutcome::ClickedUnconfirmed { inner_err: None });
                };
                thread::sleep(s);
            }
            Err(inner) => {
                return Ok(SafariSubmitOutcome::ClickedUnconfirmed {
                    inner_err: Some(inner),
                });
            }
        }
    }
}
