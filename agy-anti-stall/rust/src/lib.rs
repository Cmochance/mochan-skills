//! Core library entry point for `anti-stall-guard`, an Antigravity `Stop` hook.

pub(crate) mod async_gate;
pub mod config;
pub mod detector;
pub mod state;
pub mod transcript;

use serde_json::{Value, json};

use crate::config::RuntimeEnv;
use crate::detector::{StopPayload, Verdict, build_turn_key, decide_verdict, prefix_chars};
use crate::state::{
    AuditRecord, IncrementOutcome, append_audit_record, get_turn_continue_count, now_ms,
    try_increment_turn_continue,
};
use crate::transcript::load_best_current_turn;

const MAX_AUDIT_CID_CHARS: usize = 128;
const MAX_AUDIT_REASON_CHARS: usize = 64;
const MAX_AUDIT_WHY_CHARS: usize = 128;

/// Serialized JSON response emitted to Antigravity on `stdout`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutput {
    /// Permit the agent loop to terminate normally.
    Allow,
    /// Block termination and inject `reason` as a system message.
    Continue(String),
}

impl HookOutput {
    /// Format as a single newline-terminated JSON line per the `Stop` hook contract.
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
        }
    }
}

/// Evaluate raw `stdin` bytes from a `Stop` hook event and return the fail-open [`HookOutput`].
#[must_use]
pub fn evaluate_raw(raw: &[u8], env: &RuntimeEnv) -> HookOutput {
    let Ok(text) = std::str::from_utf8(raw) else {
        return HookOutput::Allow;
    };
    if text.trim().is_empty() {
        return HookOutput::Allow;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        return HookOutput::Allow;
    };
    let Some(map) = parsed.as_object() else {
        return HookOutput::Allow;
    };

    evaluate_payload_map(map, env)
}

/// Evaluate a parsed `Stop` hook JSON object with injected [`RuntimeEnv`].
#[must_use]
pub fn evaluate_payload_map(map: &serde_json::Map<String, Value>, env: &RuntimeEnv) -> HookOutput {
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
