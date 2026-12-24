//! Core library entry point for `anti-stall-guard`, an Antigravity `PreInvocation` + `Stop` hook.

pub(crate) mod async_gate;
pub mod config;
pub mod detector;
pub mod progress;
pub mod state;
pub mod transcript;

use serde_json::{Value, json};

use crate::config::RuntimeEnv;
use crate::detector::{
    StopPayload, Verdict, build_turn_key, build_turn_key_parts, decide_verdict, prefix_chars,
};
use crate::progress::{PreInvocationPayload, ProgressVerdict, decide_progress_verdict};
use crate::state::{
    AuditRecord, IncrementOutcome, RemindOutcome, append_audit_record, get_turn_continue_count,
    now_ms, try_increment_turn_continue, try_record_progress_reminder,
};
use crate::transcript::load_best_current_turn;

const MAX_AUDIT_CID_CHARS: usize = 128;
const MAX_AUDIT_REASON_CHARS: usize = 64;
const MAX_AUDIT_WHY_CHARS: usize = 128;

/// Serialized JSON response emitted to Antigravity on `stdout`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutput {
    /// `Stop` hook: permit the agent loop to terminate normally.
    Allow,
    /// `Stop` hook: block termination and inject `reason` as a system message.
    Continue(String),
    /// `PreInvocation` hook: proceed with empty `{}` result.
    PreInvocationEmpty,
    /// `PreInvocation` hook: inject a hidden `systemMessage` reminder.
    PreInvocationRemind(String),
}

impl HookOutput {
    /// Format as a single newline-terminated JSON line per the `PreInvocation`/`Stop` hook contract.
    #[must_use]
    pub fn to_json_line(&self) -> String {
        match self {
            Self::Allow => "{\"decision\":\"allow\"}\n".to_string(),
            Self::Continue(reason) => {
                let mut line = json!({
                    "decision": "continue",
                    "reason": reason,
                })
                .to_string();
                line.push('\n');
                line
            }
            Self::PreInvocationEmpty => "{}\n".to_string(),
            Self::PreInvocationRemind(msg) => {
                let mut line = json!({
                    "injectSteps": [{
                        "systemMessage": {
                            "systemMessage": msg,
                        }
                    }]
                })
                .to_string();
                line.push('\n');
                line
            }
        }
    }
}

fn is_unescaped_quote(raw: &[u8], quote_idx: usize) -> bool {
    let mut backslashes = 0usize;
    let mut i = quote_idx;
    while i > 0 && raw[i - 1] == b'\\' {
        backslashes += 1;
        i -= 1;
    }
    backslashes.is_multiple_of(2)
}

fn skip_ascii_ws(raw: &[u8], mut idx: usize) -> usize {
    while idx < raw.len() && raw[idx].is_ascii_whitespace() {
        idx += 1;
    }
    idx
}

/// Match an unescaped JSON `"<key>" \s* :` anywhere in `raw` (ASCII case-insensitive key),
/// yielding the byte index right after `:` on each match.
fn find_unescaped_json_key_value_start(raw: &[u8], key: &[u8], mut from: usize) -> Option<usize> {
    let needed = key.len() + 2;
    while from + needed <= raw.len() {
        let rel = raw[from..].iter().position(|&b| b == b'"')?;
        let q = from + rel;
        from = q + 1;
        if !is_unescaped_quote(raw, q) || q + needed > raw.len() {
            continue;
        }
        if raw[q + 1 + key.len()] != b'"'
            || !raw[q + 1..q + 1 + key.len()].eq_ignore_ascii_case(key)
        {
            continue;
        }
        let colon = skip_ascii_ws(raw, q + needed);
        if colon < raw.len() && raw[colon] == b':' {
            return Some(skip_ascii_ws(raw, colon + 1));
        }
    }
    None
}

fn has_unescaped_json_key(raw: &[u8], key: &[u8]) -> bool {
    find_unescaped_json_key_value_start(raw, key, 0).is_some()
}

fn unescaped_json_key_eq_str(raw: &[u8], key: &[u8], expected: &[u8]) -> Option<bool> {
    let val_start = find_unescaped_json_key_value_start(raw, key, 0)?;
    if val_start >= raw.len() || raw[val_start] != b'"' {
        return Some(false);
    }
    let end_q = val_start + 1 + expected.len();
    Some(
        end_q < raw.len()
            && raw[end_q] == b'"'
            && raw[val_start + 1..end_q].eq_ignore_ascii_case(expected),
    )
}

/// Best-effort unescaped JSON key/value sniff across the in-memory `raw` buffer (`<= 4 MiB + 1`)
/// so malformed or oversized `PreInvocation` payloads fail open as `{}` while empty or `Stop`
/// payloads continue failing open as `Allow` (does not parse full JSON nesting and cannot inspect
/// tail bytes beyond the `4 MiB + 1` stdin cap).
#[must_use]
pub fn raw_looks_like_pre_invocation(raw: &[u8]) -> bool {
    for key in [b"hookEventName".as_slice(), b"hook_event_name".as_slice()] {
        if let Some(is_pre) = unescaped_json_key_eq_str(raw, key, b"PreInvocation") {
            return is_pre;
        }
    }
    if has_unescaped_json_key(raw, b"terminationReason")
        || has_unescaped_json_key(raw, b"termination_reason")
    {
        return false;
    }
    [
        b"invocationNum".as_slice(),
        b"invocation_num".as_slice(),
        b"initialNumSteps".as_slice(),
        b"initial_num_steps".as_slice(),
    ]
    .into_iter()
    .any(|k| has_unescaped_json_key(raw, k))
}

fn fail_open_for_raw(raw: &[u8]) -> HookOutput {
    if raw_looks_like_pre_invocation(raw) {
        HookOutput::PreInvocationEmpty
    } else {
        HookOutput::Allow
    }
}

/// Evaluate raw `stdin` bytes from a `PreInvocation` or `Stop` hook event and return the
/// fail-open [`HookOutput`].
#[must_use]
pub fn evaluate_raw(raw: &[u8], env: &RuntimeEnv) -> HookOutput {
    let Ok(text) = std::str::from_utf8(raw) else {
        return fail_open_for_raw(raw);
    };
    if text.trim().is_empty() {
        return HookOutput::Allow;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        return fail_open_for_raw(raw);
    };
    let Some(map) = parsed.as_object() else {
        return fail_open_for_raw(raw);
    };

    evaluate_payload_map(map, env)
}

/// Evaluate a parsed `PreInvocation` or `Stop` hook JSON object with injected [`RuntimeEnv`].
#[must_use]
pub fn evaluate_payload_map(map: &serde_json::Map<String, Value>, env: &RuntimeEnv) -> HookOutput {
    if progress::is_pre_invocation_payload(map) {
        return evaluate_pre_invocation_map(map, env);
    }

    let payload = StopPayload::from_map(map);

    // Avoid disk I/O altogether when cheap gates already allow stop.
    if !env.config.enabled
        || !payload.fully_idle
        || env.config.max_continues == 0
        || payload.execution_num >= env.config.max_continues
        || (payload.termination_reason != "NO_TOOL_CALL"
            && !(payload.termination_reason == "MAX_INVOCATIONS"
                && env.config.resume_max_invocations))
    {
        let verdict = decide_verdict(&payload, None, 0, &env.config);
        return finalize_verdict(&payload, None, verdict, env);
    }

    let turn = load_best_current_turn(map, env.home_dir.as_deref(), env.agy_data_dir.as_deref());

    let turn_key = build_turn_key(&payload, turn.as_ref());
    let local_count = get_turn_continue_count(&env.state_dir, &turn_key);

    let verdict = decide_verdict(&payload, turn.as_ref(), local_count, &env.config);
    finalize_verdict(&payload, Some(&turn_key), verdict, env)
}

fn evaluate_pre_invocation_map(
    map: &serde_json::Map<String, Value>,
    env: &RuntimeEnv,
) -> HookOutput {
    let payload = PreInvocationPayload::from_map(map);
    let threshold = env.config.progress_remind_after_silent_steps;
    let max_reminders = env.config.max_progress_reminders;

    // Zero transcript/lock/audit I/O short-circuit after config load.
    if !env.config.enabled
        || threshold == 0
        || max_reminders == 0
        || payload.invocation_num < threshold
    {
        return HookOutput::PreInvocationEmpty;
    }

    let turn = load_best_current_turn(map, env.home_dir.as_deref(), env.agy_data_dir.as_deref());
    match decide_progress_verdict(&payload, turn.as_ref(), &env.config) {
        ProgressVerdict::Skip => HookOutput::PreInvocationEmpty,
        ProgressVerdict::Remind { streak, message } => {
            let turn_key = build_turn_key_parts(
                &payload.conversation_id,
                &payload.last_user_input,
                turn.as_ref().and_then(|t| t.last_user_step),
            );
            let transcript_reminds = turn.as_ref().map_or(0, |t| t.progress_reminders_in_turn);
            match try_record_progress_reminder(
                &env.state_dir,
                &turn_key,
                payload.invocation_num,
                threshold,
                max_reminders,
                transcript_reminds,
            ) {
                Ok(RemindOutcome::Recorded(_)) => {
                    if env.config.audit_log {
                        let cid = prefix_chars(&payload.conversation_id, MAX_AUDIT_CID_CHARS);
                        let why_full = format!("silent_tool_streak:{streak}");
                        let short_why = prefix_chars(&why_full, MAX_AUDIT_WHY_CHARS);
                        append_audit_record(
                            &env.state_dir,
                            &AuditRecord {
                                ts_ms: now_ms(),
                                cid,
                                termination_reason: "PRE_INVOCATION",
                                fully_idle: false,
                                execution_num: payload.invocation_num,
                                continuation_active: false,
                                decision: "remind",
                                why: short_why,
                            },
                        );
                    }
                    HookOutput::PreInvocationRemind(message)
                }
                Ok(RemindOutcome::Debounced(_) | RemindOutcome::Capped(_)) => {
                    HookOutput::PreInvocationEmpty
                }
                Err(err) => {
                    eprintln!(
                        "Warning: anti-stall-guard failed to persist reminder state (failing open): {err}"
                    );
                    HookOutput::PreInvocationEmpty
                }
            }
        }
    }
}

fn finalize_verdict(
    payload: &StopPayload,
    turn_key: Option<&str>,
    verdict: Verdict,
    env: &RuntimeEnv,
) -> HookOutput {
    match verdict {
        Verdict::Allow { why } => {
            log_audit(payload, "allow", &why, env);
            HookOutput::Allow
        }
        Verdict::Continue { why, reason } => {
            if let Some(key) = turn_key {
                match try_increment_turn_continue(&env.state_dir, key, env.config.max_continues) {
                    Ok(IncrementOutcome::Incremented(_)) => {
                        log_audit(payload, "continue", &why, env);
                        HookOutput::Continue(reason)
                    }
                    Ok(IncrementOutcome::Capped(count)) => {
                        let capped_why =
                            format!("local_counter_cap({count}>={})", env.config.max_continues);
                        log_audit(payload, "allow", &capped_why, env);
                        HookOutput::Allow
                    }
                    Err(err) => {
                        eprintln!(
                            "Warning: anti-stall-guard failed to persist state (failing open): {err}"
                        );
                        log_audit(payload, "allow", "state_persist_failed", env);
                        HookOutput::Allow
                    }
                }
            } else {
                log_audit(payload, "allow", "missing_turn_key", env);
                HookOutput::Allow
            }
        }
    }
}

fn log_audit(payload: &StopPayload, decision: &str, why: &str, env: &RuntimeEnv) {
    if !env.config.audit_log {
        return;
    }
    let cid = prefix_chars(&payload.conversation_id, MAX_AUDIT_CID_CHARS);
    let term_reason = prefix_chars(&payload.termination_reason, MAX_AUDIT_REASON_CHARS);
    let short_why = prefix_chars(why, MAX_AUDIT_WHY_CHARS);

    append_audit_record(
        &env.state_dir,
        &AuditRecord {
            ts_ms: now_ms(),
            cid,
            termination_reason: term_reason,
            fully_idle: payload.fully_idle,
            execution_num: payload.execution_num,
            continuation_active: payload.continuation_active,
            decision,
            why: short_why,
        },
    );
}
