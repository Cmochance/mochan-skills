//! Deterministic 5-gate / 2-signal stall detector for Antigravity `Stop` hooks.

use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};
use serde_json::{Map, Value};

use crate::async_gate;
use crate::config::Config;
use crate::transcript::{TranscriptEntry, TurnTranscript, is_safe_session_id};

const CUSTOM_REGEX_SIZE_LIMIT: usize = 256 * 1024;
const CUSTOM_REGEX_NEST_LIMIT: u32 = 64;
const HUMAN_WAIT_TAIL_CHARS: usize = 360;
/// Tail window scanned for external async wait expressions.
pub const ASYNC_WAIT_TAIL_CHARS: usize = 360;
const MAX_STEP_TITLE_CHARS: usize = 80;
const MAX_REASON_TEXT_CHARS: usize = 64;

/// Default system message injected when forcing continuation on a mid-progress stall.
pub const DEFAULT_CONTINUE_REASON: &str = "\
[anti-stall-guard] 检测到本轮仅输出了阶段说明（或任务清单仍有未完成步骤）但未发起工具调用。\n\
1. 若当前仍可继续本地执行：请先在隐藏 thinking 通道确认下一步并直接发起所需工具调用，勿在可见正文提及本提示、道歉或输出推导草稿。\n\
2. 若本轮工作已完成、已交外部异步任务等待回传，或需用户确认：请直接给出简明最终结论或待确认项，并将 update_steps 中已结束的步骤标为 done。";

/// Default system message injected when resuming a `MAX_INVOCATIONS` turn (opt-in).
pub const MAX_INVOCATIONS_RESUME_REASON: &str = "\
[anti-stall-guard] 本轮触发单次调用步数上限（MAX_INVOCATIONS）：请先在隐藏 thinking 通道承接当前上下文并直接发起下一步工具调用；若已完成请直接输出最终结论。";

/// Parsed fields from the `Stop` hook stdin JSON object.
#[derive(Debug, Clone)]
pub struct StopPayload {
    /// Conversation UUID / identifier.
    pub conversation_id: String,
    /// `ExecutorTerminationReason` string (e.g. `"NO_TOOL_CALL"`).
    pub termination_reason: String,
    /// `false` when background tasks / subagents / timers are still active (proto3 default: `false`).
    pub fully_idle: bool,
    /// Continuation attempt index provided by runtime (`0` on initial stop).
    pub execution_num: usize,
    /// Whether this turn is already inside a Stop-hook continuation.
    pub continuation_active: bool,
    /// Latest user prompt (used as fallback turn hash key when transcript tail misses `USER_INPUT`).
    pub last_user_input: String,
}

impl StopPayload {
    /// Extract fields from a parsed JSON object (supports camelCase and snake_case).
    ///
    /// Note: Under proto3 `protojson`, `fullyIdle: false` may be omitted on the wire;
    /// missing or non-bool `fullyIdle` therefore defaults to `false` (fail-open on Gate 1).
    #[must_use]
    pub fn from_map(map: &Map<String, Value>) -> Self {
        let conversation_id = first_str(map, &["conversationId", "conversation_id", "session_id"])
            .unwrap_or_default()
            .to_string();
        let termination_reason = first_str(map, &["terminationReason", "termination_reason"])
            .unwrap_or_default()
            .to_string();
        let fully_idle = first_bool(map, &["fullyIdle", "fully_idle"]).unwrap_or(false);
        let execution_num = first_usize(map, &["executionNum", "execution_num"]).unwrap_or(0);
        let continuation_active =
            first_bool(map, &["continuationActive", "continuation_active"]).unwrap_or(false);
        let last_user_input = first_str(map, &["lastUserInput", "last_user_input"])
            .unwrap_or_default()
            .to_string();

        Self {
            conversation_id,
            termination_reason,
            fully_idle,
            execution_num,
            continuation_active,
            last_user_input,
        }
    }
}

/// Evaluation verdict before writing state/stdout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Let the agent loop stop normally.
    Allow {
        /// Machine-readable reason recorded in audit log.
        why: String,
    },
    /// Block the stop and inject `reason` to re-enter the execution loop.
    Continue {
        /// Machine-readable reason recorded in audit log.
        why: String,
        /// System message injected into the conversation.
        reason: String,
    },
}

static LEGACY_HUMAN_WAIT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:ESCALATE_NEEDS_HUMAN|请确认|请先确认|是否继续|要不要|是否需要我|是否需要继续|需要你|麻烦提供|请告诉我|请回复|你希望|请选择|等待你的|确认后我再|你觉得|可行吗|好吗|请告知|需要你补充|please confirm|would you like|let me know|which option|need your input|should i proceed|waiting for your)",
    )
    .ok()
});

/// Strong final-completion headings / summary phrases (not mid-task test-pass milestones).
static STRONG_COMPLETION_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?im)(?:^#+\s*(?:总结|结论|完成|改动|变更|验证|结果|交付|Summary|Conclusion|Result|Changes|Verification)|已全部完成|已完成全部|修改已完成|修复已完成|最终结论|汇报完毕|交付完成|结论[:：]|总结如下|改动如下|task complete|completed successfully|ready for review)",
    )
    .ok()
});

/// Test/verification milestone phrases that may appear mid-task before further work.
static MILESTONE_PASS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(?:全部通过|测试通过|验证通过|all tests pass)").ok());

static SECOND_PERSON_ADVICE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:你可以|你先|建议你|建议先|请先|你需要|只需|只需要|可以尝试|you can\b|you should\b|you may\b|please run\b|try running\b|try to )",
    )
    .ok()
});

static FIRST_PERSON_SWITCH_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|[，,；;。:：—\s])(?:我去|我先|我将|我会|我来|我再|我现在|我马上|我立即|我立刻|我这就|我接着|我顺手|我继续|我准备|我开始|接下来我|下面我|我们先|我们去|我们将|我们会|我们马上|我们继续|我们开始|let me\b|i(?:'ll|\s+will|\s+am\s+going\s+to|'m\s+going\s+to)\b|we(?:'ll|\s+will|\s+are\s+going\s+to|'re\s+going\s+to)\b)",
    )
    .ok()
});

static FORWARD_INTENT_ZH_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[，,；;。:：—\s])(?:接下来|下一步|马上|立即|立刻|这就|接着|然后|随后|再(?:去|先)?|我去|我先|我将|我会|我来|我再|我现在|我马上|我立即|我立刻|我这就|我接着|我顺手|我继续|我准备|我开始|我们先|我们去|我们将|我们会|我们马上|我们继续|我们开始|正在|准备|开始|继续|现在(?:我|先|开始|继续|去|来|马上)|下面(?:我|先|开始|继续|去|来))[^。！？\n]{0,36}(?:检查|查看|读取|搜索|排查|分析|修改|编辑|编写|运行|执行|测试|验证|构建|修复|重构|定位|对比|拉取|安装|清理|确认一下|看看|扫一遍|跑一遍|试一下|推进|实现|处理|评估|核实|核对)[^。！？\n了]{0,18}[。…!！:：]*$",
    )
    .ok()
});

static FORWARD_INTENT_EN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|[.,;:\s])(?:(?:next|now),?\s+)?(?:let me|i(?:'ll| will| am going to|'m going to)|we(?:'ll| will))\s+(?:(?:first|now|quickly|just|also|briefly|next|go ahead and)\s+)*(?:check|read|inspect|search|edit|update|fix|run|test|verify|build|investigate|look at|refactor|implement|review|scan|audit|compare|open|trace|debug)[^?!\n]{0,70}[.:…]*$",
    )
    .ok()
});

static IN_PROGRESS_ELLIPSIS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:正在|开始|准备|继续|马上|接下来|我先|我去|checking|running|inspecting|investigating|building|testing|loading|scanning|searching)",
    )
    .ok()
});

static LIST_ITEM_LINE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:[-*•]\s+|\d+[.)、]\s+)").ok());

pub(crate) fn re_is_match(re: &LazyLock<Option<Regex>>, text: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(text))
}

pub(crate) fn matches_in_progress_ellipsis(text: &str) -> bool {
    re_is_match(&IN_PROGRESS_ELLIPSIS_RE, text)
}

pub(crate) fn matches_first_person_switch(text: &str) -> bool {
    re_is_match(&FIRST_PERSON_SWITCH_RE, text)
}

pub(crate) fn is_list_item_line(line: &str) -> bool {
    re_is_match(&LIST_ITEM_LINE_RE, line)
}

pub(crate) fn clause_has_forward_intent(clause: &str, extra_forward: &[Regex]) -> bool {
    if line_has_forward_intent(clause, extra_forward) {
        return true;
    }
    let sanitized = async_gate::sanitize_inline_code_for_intent(clause);
    sanitized != clause && line_has_forward_intent(&sanitized, extra_forward)
}

fn compile_custom_patterns(patterns: &[String]) -> Vec<Regex> {
    patterns
        .iter()
        .filter_map(|pat| {
            match RegexBuilder::new(pat)
                .size_limit(CUSTOM_REGEX_SIZE_LIMIT)
                .dfa_size_limit(CUSTOM_REGEX_SIZE_LIMIT)
                .nest_limit(CUSTOM_REGEX_NEST_LIMIT)
                .build()
            {
                Ok(re) => Some(re),
                Err(err) => {
                    eprintln!("Warning: anti-stall-guard ignored invalid regex '{pat}': {err}");
                    None
                }
            }
        })
        .collect()
}

/// Extract sanitized unfinished (`in_progress` / `pending`) step titles from the latest
/// `update_steps` tool call in the current turn. Handles both native JSON arrays and
/// protojson-stringified arrays.
#[must_use]
pub fn extract_unfinished_steps(responses: &[TranscriptEntry]) -> Vec<String> {
    let mut latest_steps: Option<Vec<Value>> = None;

    for resp in responses {
        let Some(calls) = resp.tool_calls.as_deref() else {
            continue;
        };
        for tc in calls {
            if tc.name.as_deref() != Some("update_steps") {
                continue;
            }
            let Some(args) = tc.args.as_ref().and_then(Value::as_object) else {
                continue;
            };
            let Some(raw_steps) = args.get("steps") else {
                continue;
            };
            if let Some(parsed) = parse_steps_value(raw_steps) {
                latest_steps = Some(parsed);
            }
        }
    }

    let Some(steps) = latest_steps else {
        return Vec::new();
    };

    steps
        .into_iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let status = obj.get("status").and_then(Value::as_str)?;
            if matches!(status, "in_progress" | "pending") {
                let raw_title = obj.get("title").and_then(Value::as_str).unwrap_or("");
                Some(sanitize_step_title(raw_title))
            } else {
                None
            }
        })
        .collect()
}

/// Strip control characters / newlines, collapse whitespace, and cap length so untrusted
/// step titles cannot inject forged system directives or bloat stdout.
fn sanitize_step_title(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_STEP_TITLE_CHARS * 3));
    let mut prev_space = true;
    let mut chars_written = 0usize;
    let mut truncated = false;

    for ch in raw.trim().chars() {
        let mapped = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }

        if chars_written >= MAX_STEP_TITLE_CHARS {
            truncated = true;
            break;
        }
        cleaned.push(mapped);
        chars_written += 1;
    }

    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return "(untitled)".to_string();
    }
    if truncated {
        format!("{trimmed}…")
    } else {
        trimmed.to_string()
    }
}

fn parse_steps_value(val: &Value) -> Option<Vec<Value>> {
    match val {
        Value::Array(arr) => Some(arr.clone()),
        Value::String(s) => {
            let parsed: Value = serde_json::from_str(s).ok()?;
            match parsed {
                Value::Array(arr) => Some(arr),
                Value::String(inner) => match serde_json::from_str::<Value>(&inner).ok()? {
                    Value::Array(arr) => Some(arr),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_waiting_for_human_with_trailing(
    text: &str,
    extra_patterns: &[Regex],
    trailing_self_action: bool,
) -> bool {
    let stripped = text
        .trim()
        .trim_end_matches(['"', '\'', '`', '”', '’', '）', ')', ']', '*', '_', '~']);
    if stripped.ends_with(['?', '？']) {
        return true;
    }
    if trailing_self_action {
        return false;
    }
    let tail = suffix_chars(text, HUMAN_WAIT_TAIL_CHARS);
    if re_is_match(&LEGACY_HUMAN_WAIT_RE, tail) || async_gate::matches_declarative_human_wait(tail)
    {
        return true;
    }
    extra_patterns.iter().any(|re| re.is_match(tail))
}

/// Return `true` if `text` appears to be asking the user a question or requesting human approval.
#[must_use]
pub fn is_waiting_for_human(text: &str, extra_patterns: &[Regex]) -> bool {
    let trailing_self_action = async_gate::has_trailing_immediate_self_action(text, &[]);
    is_waiting_for_human_with_trailing(text, extra_patterns, trailing_self_action)
}

/// Return `true` if `text` exhibits strong final-completion or summary headings/phrases.
#[must_use]
pub fn is_strong_completion_summary(text: &str) -> bool {
    re_is_match(&STRONG_COMPLETION_RE, text)
}

/// Return `true` if `text` exhibits either strong completion markers or verification-pass milestones.
#[must_use]
pub fn is_completion_summary(text: &str) -> bool {
    re_is_match(&STRONG_COMPLETION_RE, text) || re_is_match(&MILESTONE_PASS_RE, text)
}

fn line_has_forward_intent(line: &str, extra_forward: &[Regex]) -> bool {
    if re_is_match(&FORWARD_INTENT_ZH_RE, line) && !ends_with_past_result(line) {
        return true;
    }
    if re_is_match(&FORWARD_INTENT_EN_RE, line) {
        return true;
    }
    extra_forward.iter().any(|re| re.is_match(line))
}

/// Return `true` if a short non-question reply looks like mid-work forward progress narration
/// where the model forgot to attach a tool call.
#[must_use]
pub fn looks_like_progress_stall(
    text: &str,
    max_progress_chars: usize,
    extra_forward: &[Regex],
) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().count() > max_progress_chars {
        return false;
    }
    if is_strong_completion_summary(trimmed) {
        return false;
    }

    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let tail_line = lines.last().copied().unwrap_or(trimmed);

    // Block second-person advice across the whole short reply unless tail_line explicitly
    // pivots into a first-person agent action.
    if re_is_match(&SECOND_PERSON_ADVICE_RE, trimmed)
        && !re_is_match(&FIRST_PERSON_SWITCH_RE, tail_line)
    {
        return false;
    }

    if tail_line.ends_with([':', '：']) {
        return true;
    }
    if (tail_line.ends_with('…') || tail_line.ends_with("..."))
        && re_is_match(&IN_PROGRESS_ELLIPSIS_RE, tail_line)
    {
        return true;
    }

    if line_has_forward_intent(tail_line, extra_forward)
        || async_gate::has_trailing_immediate_self_action(trimmed, extra_forward)
    {
        return true;
    }

    // Multi-line plan lead-in: line 1 ends with `:` / `：` and expresses forward intent,
    // followed exclusively by bullet/numbered list items.
    if lines.len() >= 2
        && lines[0].ends_with([':', '：'])
        && lines[1..]
            .iter()
            .all(|l| re_is_match(&LIST_ITEM_LINE_RE, l))
        && (re_is_match(&FIRST_PERSON_SWITCH_RE, lines[0])
            || line_has_forward_intent(lines[0], extra_forward))
    {
        return true;
    }

    false
}

fn ends_with_past_result(line: &str) -> bool {
    let stripped = line.trim_end_matches(['。', '!', '！', '.', ' ', '\t']);
    stripped.ends_with("通过")
        || stripped.ends_with("完成")
        || stripped.ends_with("成功")
        || stripped.ends_with("失败")
        || stripped.ends_with("完毕")
}

/// Pure core evaluation combining the 5 short-circuit gates and 2 stall signals.
#[must_use]
pub fn decide_verdict(
    payload: &StopPayload,
    turn: Option<&TurnTranscript>,
    local_continue_count: usize,
    config: &Config,
) -> Verdict {
    if !config.enabled {
        return Verdict::Allow {
            why: "disabled_by_config".to_string(),
        };
    }

    // Gate 1: active background tasks/subagents/timers -> MUST allow stop for reactive wakeup.
    if !payload.fully_idle {
        return Verdict::Allow {
            why: "background_tasks_running".to_string(),
        };
    }

    // Gate 2: dual circuit-breaker (runtime executionNum + local per-turn counter).
    if config.max_continues == 0 {
        return Verdict::Allow {
            why: "max_continues_zero".to_string(),
        };
    }
    if payload.execution_num >= config.max_continues {
        return Verdict::Allow {
            why: format!(
                "execution_num_cap({}>={})",
                payload.execution_num, config.max_continues
            ),
        };
    }
    if local_continue_count >= config.max_continues {
        return Verdict::Allow {
            why: format!(
                "local_counter_cap({}>={})",
                local_continue_count, config.max_continues
            ),
        };
    }

    // Gate 3: terminationReason allowlist.
    if payload.termination_reason == "MAX_INVOCATIONS" && config.resume_max_invocations {
        return Verdict::Continue {
            why: "resume_max_invocations".to_string(),
            reason: MAX_INVOCATIONS_RESUME_REASON.to_string(),
        };
    }
    if payload.termination_reason != "NO_TOOL_CALL" {
        let short_reason = prefix_chars(&payload.termination_reason, MAX_REASON_TEXT_CHARS);
        return Verdict::Allow {
            why: format!("ignored_termination_reason:{short_reason}"),
        };
    }

    let Some(turn) = turn else {
        return Verdict::Allow {
            why: "transcript_unavailable".to_string(),
        };
    };
    let Some(last_resp) = turn.planner_responses.last() else {
        return Verdict::Allow {
            why: "no_planner_response".to_string(),
        };
    };

    // Guard against reading an unflushed transcript whose tail still belongs to a prior tool turn.
    if last_resp
        .tool_calls
        .as_ref()
        .is_some_and(|calls| !calls.is_empty())
    {
        return Verdict::Allow {
            why: "transcript_last_step_has_tool_calls".to_string(),
        };
    }

    let last_text = last_resp.content.as_deref().unwrap_or("").trim();
    let extra_human = compile_custom_patterns(&config.extra_human_wait_patterns);
    let extra_forward = compile_custom_patterns(&config.extra_forward_patterns);
    let trailing_self_action =
        async_gate::has_trailing_immediate_self_action(last_text, &extra_forward);

    // Gate 4: genuine question or human-approval request -> allow stop.
    if is_waiting_for_human_with_trailing(last_text, &extra_human, trailing_self_action) {
        return Verdict::Allow {
            why: "waiting_for_human".to_string(),
        };
    }

    // Gate 5: verified external async handoff/reply (5a) or explicit external async wait (5b).
    let has_handoff_failure = async_gate::has_handoff_failure_signal(last_text);
    let has_active_handoff = async_gate::turn_has_active_external_handoff(&turn.planner_responses);
    let trailing_handoff_self_action =
        async_gate::has_trailing_explicit_self_action_after_handoff(last_text, &extra_forward);
    let has_async_wait_mention =
        async_gate::matches_external_async_wait(suffix_chars(last_text, ASYNC_WAIT_TAIL_CHARS));
    if !has_handoff_failure {
        if has_active_handoff && !last_text.is_empty() && !trailing_handoff_self_action {
            return Verdict::Allow {
                why: "external_async_handoff".to_string(),
            };
        }
        if !trailing_self_action && has_async_wait_mention {
            return Verdict::Allow {
                why: "waiting_for_async_result".to_string(),
            };
        }
    }

    // Signal A: unfinished `update_steps` items in current turn.
    let unfinished = extract_unfinished_steps(&turn.planner_responses);
    if !unfinished.is_empty() {
        let tail_line = last_text
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or(last_text);
        let is_long_summary = last_text.chars().count() >= config.completion_summary_min_chars
            && is_completion_summary(last_text)
            && !trailing_self_action
            && !line_has_forward_intent(tail_line, &extra_forward);
        if is_long_summary {
            return Verdict::Allow {
                why: "completed_summary_with_stale_steps".to_string(),
            };
        }
        let preview: Vec<&str> = unfinished.iter().take(4).map(String::as_str).collect();
        let reason = format!(
            "{DEFAULT_CONTINUE_REASON}\n当前仍有未完成步骤：{}",
            preview.join("、")
        );
        return Verdict::Continue {
            why: format!("unfinished_steps:{}", unfinished.len()),
            reason,
        };
    }

    // Mixed wait/handoff + trailing immediate self-action conflict (covers no-pending & >360 chars).
    let has_human_decl_wait =
        async_gate::matches_declarative_human_wait(suffix_chars(last_text, HUMAN_WAIT_TAIL_CHARS));
    if (trailing_self_action && (has_human_decl_wait || has_async_wait_mention))
        || (trailing_handoff_self_action && has_active_handoff && !last_text.is_empty())
    {
        return Verdict::Continue {
            why: "trailing_action_after_wait_or_handoff".to_string(),
            reason: DEFAULT_CONTINUE_REASON.to_string(),
        };
    }

    // Signal B: short forward-intent progress narration without tool call (or empty reply).
    if looks_like_progress_stall(last_text, config.max_progress_chars, &extra_forward) {
        let why = if last_text.is_empty() {
            "empty_planner_response"
        } else {
            "progress_narration_stall"
        };
        return Verdict::Continue {
            why: why.to_string(),
            reason: DEFAULT_CONTINUE_REASON.to_string(),
        };
    }

    Verdict::Allow {
        why: "normal_completion".to_string(),
    }
}

/// Build a bounded deterministic per-turn key from raw conversation/turn parts.
///
/// Unsafe or oversized `conversation_id` values are hashed to fixed length so `state.json`
/// can never exceed its size cap from crafted/long IDs.
#[must_use]
pub fn build_turn_key_parts(
    conversation_id: &str,
    last_user_input: &str,
    last_user_step: Option<i64>,
) -> String {
    let cid_part = if conversation_id.is_empty() {
        "unknown".to_string()
    } else if is_safe_session_id(conversation_id) {
        conversation_id.to_string()
    } else {
        format!("c{:016x}", fnv1a_64(conversation_id.as_bytes()))
    };

    if let Some(step) = last_user_step {
        format!("{cid_part}:u{step}")
    } else {
        let h = fnv1a_64(last_user_input.as_bytes());
        format!("{cid_part}:h{h:016x}")
    }
}

/// Build a bounded deterministic per-turn key for the local circuit-breaker counter.
#[must_use]
pub fn build_turn_key(payload: &StopPayload, turn: Option<&TurnTranscript>) -> String {
    build_turn_key_parts(
        &payload.conversation_id,
        &payload.last_user_input,
        turn.and_then(|t| t.last_user_step),
    )
}

/// Truncate a string slice to at most `max_chars` Unicode scalar values.
#[must_use]
pub fn prefix_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn suffix_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s;
    }
    let skip = count - max_chars;
    match s.char_indices().nth(skip) {
        Some((idx, _)) => &s[idx..],
        None => "",
    }
}

pub(crate) fn first_str<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| map.get(*k).and_then(Value::as_str).map(str::trim))
}

pub(crate) fn first_bool(map: &Map<String, Value>, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .find_map(|k| map.get(*k).and_then(Value::as_bool))
}

pub(crate) fn first_usize(map: &Map<String, Value>, keys: &[&str]) -> Option<usize> {
    keys.iter().find_map(|k| {
        map.get(*k)
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
    })
}

#[cfg(test)]
#[path = "detector_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "detector_review_fix_tests.rs"]
mod review_fix_tests;

#[cfg(test)]
#[path = "chx163_tests.rs"]
mod chx163_tests;

#[cfg(test)]
#[path = "chx163_review_fix_tests.rs"]
mod chx163_review_fix_tests;
