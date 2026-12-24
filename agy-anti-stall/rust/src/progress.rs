//! Deterministic `PreInvocation` silent-streak progress-reporting reminder engine.

use serde_json::{Map, Value};

use crate::config::Config;
use crate::detector::{first_str, first_usize};
use crate::transcript::TurnTranscript;

/// Marker tag embedded in injected `PreInvocation` `systemMessage` steps so backward
/// transcript scans deterministically reset the silent streak without duplicate reminders.
pub const PROGRESS_REMINDER_TAG: &str = "[anti-stall-progress]";

/// Hidden `systemMessage` injected when consecutive silent tool steps reach the configured threshold.
pub const DEFAULT_PROGRESS_REMINDER: &str = "\
[anti-stall-progress] 当前已连续多步静默调用工具。\n\
1. 若仍需继续调用工具：请先在隐藏 thinking 通道完成本步推理，并在同轮发起下一步工具调用时附 1 句自然日常中文（≤80 字）简明播报目前已查明的关键事实或阶段进展（只说已确认结果，不写推导草稿、代码变量名或“接下来先读某文件”的预告）。\n\
2. 若全部检查与修改已完成或需用户确认：请直接输出最终结论或待确认项，无需额外调用工具。切勿在可见正文中提及本提醒。";

/// Parsed fields from a `PreInvocation` hook stdin JSON object.
#[derive(Debug, Clone)]
pub struct PreInvocationPayload {
    /// Conversation UUID / identifier.
    pub conversation_id: String,
    /// Zero-based model invocation index within the current turn (`0` before first model call).
    pub invocation_num: usize,
    /// Latest user prompt (fallback turn hash input).
    pub last_user_input: String,
}

impl PreInvocationPayload {
    /// Extract fields from a parsed JSON object (supports camelCase and snake_case).
    #[must_use]
    pub fn from_map(map: &Map<String, Value>) -> Self {
        Self {
            conversation_id: first_str(map, &["conversationId", "conversation_id", "session_id"])
                .unwrap_or_default()
                .to_string(),
            invocation_num: first_usize(map, &["invocationNum", "invocation_num"]).unwrap_or(0),
            last_user_input: first_str(map, &["lastUserInput", "last_user_input"])
                .unwrap_or_default()
                .to_string(),
        }
    }
}

/// Pure decision returned by [`decide_progress_verdict`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgressVerdict {
    /// Emit `{}` and proceed untouched.
    Skip,
    /// Emit `injectSteps` containing `message`.
    Remind {
        /// Verified consecutive silent tool-calling steps.
        streak: usize,
        /// System message text to inject.
        message: String,
    },
}

/// Return `true` when `map` represents a `PreInvocation` hook event rather than `Stop`.
#[must_use]
pub fn is_pre_invocation_payload(map: &Map<String, Value>) -> bool {
    if let Some(ev) = first_str(map, &["hookEventName", "hook_event_name"])
        && !ev.is_empty()
    {
        return ev.eq_ignore_ascii_case("PreInvocation");
    }
    (map.contains_key("invocationNum")
        || map.contains_key("invocation_num")
        || map.contains_key("initialNumSteps")
        || map.contains_key("initial_num_steps"))
        && !map.contains_key("terminationReason")
        && !map.contains_key("termination_reason")
}

/// Decide whether `PreInvocation` should inject a progress-reporting reminder.
///
/// After `RuntimeEnv` loads configuration, invocations below the threshold or with reminder
/// features disabled short-circuit immediately without reading transcript logs or touching
/// `state.json` / `audit.jsonl`.
#[must_use]
pub fn decide_progress_verdict(
    payload: &PreInvocationPayload,
    turn: Option<&TurnTranscript>,
    config: &Config,
) -> ProgressVerdict {
    let threshold = config.progress_remind_after_silent_steps;
    let max_reminders = config.max_progress_reminders;
    if !config.enabled || threshold == 0 || max_reminders == 0 || payload.invocation_num < threshold
    {
        return ProgressVerdict::Skip;
    }

    let Some(turn) = turn else {
        return ProgressVerdict::Skip;
    };

    // Only remind immediately after a tool-calling step (never collide with a Stop continuation).
    let last_has_tools = turn
        .planner_responses
        .last()
        .and_then(|r| r.tool_calls.as_ref())
        .is_some_and(|calls| !calls.is_empty());
    if !last_has_tools {
        return ProgressVerdict::Skip;
    }

    if turn.trailing_silent_tool_steps < threshold
        || turn.progress_reminders_in_turn >= max_reminders
    {
        return ProgressVerdict::Skip;
    }

    ProgressVerdict::Remind {
        streak: turn.trailing_silent_tool_steps,
        message: DEFAULT_PROGRESS_REMINDER.to_string(),
    }
}
