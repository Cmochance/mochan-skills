//! Pure turn-floor filtering, message/tool projection, redaction, and UTF-8 tail bounding
//! for `relay_tail`.

use std::collections::BTreeSet;

use serde_json::Value;

use super::{ProgressRoundV1, StreamBlockV1, TailOptions, ToolPillV1};
use crate::relay_journal_facts::{MAX_TAIL_ROUNDS_BYTES, RoundInputItem, build_progress_rounds};
use crate::relay_redact::{redact_text, sanitize_single_line, truncate_tail_utf8_bytes};

const MAX_TOOL_PILLS: usize = 12;
const MAX_STREAM_TOTAL_BYTES: usize = 24_576;
const PICKUP_CORRELATION_SLOP_MS: u64 = 5_000;

#[derive(Debug, Clone)]
pub(super) struct VerifiedTurnScope {
    pub qualifying_turn_ids: BTreeSet<String>,
    pub earliest_pos: Option<(u64, i64, i64)>,
}

#[derive(Debug, Clone)]
pub(super) struct NormalizedItem {
    pub item_id: String,
    pub sequence: u64,
    pub sequence_index: i64,
    pub ordinal: i64,
    pub observed_at: u64,
    pub turn_item_id: Option<String>,
    pub body: Value,
    pub tail_delta: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct AnchorTurnMeta {
    pub item_id: String,
    pub turn_at_ms: u64,
    /// Real `(sequence, sequence_index, ordinal)` when fetched from SQLite;
    /// `None` for out-of-window `orcad` `latestTurn` anchors (NEVER a synthetic min sentinel!).
    pub pos: Option<(u64, i64, i64)>,
}

pub(super) fn item_from_orcad_value(v: &Value) -> Option<NormalizedItem> {
    let item_id = v.get("itemId")?.as_str()?.to_string();
    let sequence = v.get("sequence").and_then(Value::as_u64).unwrap_or(0);
    let sequence_index = v.get("sequenceIndex").and_then(Value::as_i64).unwrap_or(0);
    let ordinal = v.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
    let observed_at = v.get("observedAt").and_then(Value::as_u64).unwrap_or(0);
    let turn_item_id = v
        .get("turnScope")
        .and_then(|ts| ts.get("turnItemId"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let body = v.get("body").cloned().unwrap_or(Value::Null);
    Some(NormalizedItem {
        item_id,
        sequence,
        sequence_index,
        ordinal,
        observed_at,
        turn_item_id,
        body,
        tail_delta: None,
    })
}

pub(super) fn turn_qualifies(
    turn_at_ms: u64,
    baseline_turn_at_ms: Option<u64>,
    hop_send_started_at_ms: Option<u64>,
) -> bool {
    match (baseline_turn_at_ms, hop_send_started_at_ms) {
        (Some(base), Some(send)) => {
            turn_at_ms > base && turn_at_ms.saturating_add(PICKUP_CORRELATION_SLOP_MS) >= send
        }
        (Some(base), None) => turn_at_ms > base,
        (None, Some(send)) => turn_at_ms.saturating_add(PICKUP_CORRELATION_SLOP_MS) >= send,
        (None, None) => true,
    }
}

pub(super) fn item_in_verified_scope(
    kind: &str,
    item_id: &str,
    turn_item_id: Option<&str>,
    pos: (u64, i64, i64),
    scope: &VerifiedTurnScope,
) -> bool {
    match turn_item_id {
        Some(tid) => scope.qualifying_turn_ids.contains(tid),
        None => {
            if kind == "turn" {
                scope.qualifying_turn_ids.contains(item_id)
            } else {
                scope.earliest_pos.is_none_or(|ep| pos >= ep)
            }
        }
    }
}

pub(super) fn extract_assistant_message_text(body: &Value, tail_delta: Option<&str>) -> String {
    let mut assembled = String::new();
    if let Some(blocks) = body.get("blocks").and_then(Value::as_array) {
        for b in blocks {
            if b.get("type").and_then(Value::as_str) == Some("text")
                && let Some(t) = b.get("text").and_then(Value::as_str)
            {
                assembled.push_str(t);
            }
        }
    }
    if let Some(delta) = tail_delta {
        assembled.push_str(delta);
    }
    assembled
}

fn extract_tool_summary(body: &Value) -> String {
    if let Some(input) = body.get("input").and_then(Value::as_object) {
        for key in [
            "CommandLine",
            "command",
            "Path",
            "path",
            "TargetFile",
            "query",
            "toolSummary",
        ] {
            if let Some(s) = input.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return sanitize_single_line(s, 96);
            }
        }
    }
    if let Some(head) = body
        .get("output")
        .and_then(|o| o.get("head"))
        .and_then(Value::as_str)
        && !head.trim().is_empty()
    {
        return sanitize_single_line(head, 96);
    }
    String::new()
}

pub(super) fn project_items(
    items: Vec<NormalizedItem>,
    opts: &TailOptions,
    anchor_turn: Option<&AnchorTurnMeta>,
    verified_scope: Option<&VerifiedTurnScope>,
) -> (
    bool,
    Vec<ToolPillV1>,
    Vec<StreamBlockV1>,
    Vec<ProgressRoundV1>,
) {
    let has_floor = opts.baseline_turn_at_ms.is_some() || opts.hop_send_started_at_ms.is_some();
    let filtered: Vec<NormalizedItem> = if has_floor {
        let mut qualifying_turn_ids: BTreeSet<String> = BTreeSet::new();
        let mut earliest_pos: Option<(u64, i64, i64)> = None;
        if let Some(vs) = verified_scope {
            qualifying_turn_ids.extend(vs.qualifying_turn_ids.iter().cloned());
            if let Some(ep) = vs.earliest_pos {
                earliest_pos = Some(match earliest_pos {
                    Some(prev) => prev.min(ep),
                    None => ep,
                });
            }
        }
        for it in &items {
            if it.body.get("kind").and_then(Value::as_str) == Some("turn") {
                let turn_at = it
                    .body
                    .get("startedAt")
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0)
                    .unwrap_or(it.observed_at);
                if turn_qualifies(
                    turn_at,
                    opts.baseline_turn_at_ms,
                    opts.hop_send_started_at_ms,
                ) {
                    qualifying_turn_ids.insert(it.item_id.clone());
                    let pos = (it.sequence, it.sequence_index, it.ordinal);
                    earliest_pos = Some(match earliest_pos {
                        Some(prev) => prev.min(pos),
                        None => pos,
                    });
                }
            }
        }
        if let Some(anchor) = anchor_turn
            && anchor.turn_at_ms > 0
            && turn_qualifies(
                anchor.turn_at_ms,
                opts.baseline_turn_at_ms,
                opts.hop_send_started_at_ms,
            )
        {
            qualifying_turn_ids.insert(anchor.item_id.clone());
            if let Some(pos) = anchor.pos {
                earliest_pos = Some(match earliest_pos {
                    Some(prev) => prev.min(pos),
                    None => pos,
                });
            }
        }
        if qualifying_turn_ids.is_empty() {
            return (true, Vec::new(), Vec::new(), Vec::new());
        }
        items
            .into_iter()
            .filter(|it| match it.turn_item_id.as_deref() {
                // Attributed items MUST match qualifying_turn_ids (no position fallback!).
                Some(tid) => qualifying_turn_ids.contains(tid),
                // Unattributed items rely strictly on real position or qualifying observed_at.
                None => {
                    if it.body.get("kind").and_then(Value::as_str) == Some("turn") {
                        qualifying_turn_ids.contains(&it.item_id)
                    } else if let Some(ep) = earliest_pos {
                        (it.sequence, it.sequence_index, it.ordinal) >= ep
                    } else {
                        it.observed_at > 0
                            && turn_qualifies(
                                it.observed_at,
                                opts.baseline_turn_at_ms,
                                opts.hop_send_started_at_ms,
                            )
                    }
                }
            })
            .collect()
    } else {
        items
    };

    let mut tool_pills = Vec::new();
    let mut raw_blocks: Vec<StreamBlockV1> = Vec::new();
    let mut round_inputs: Vec<RoundInputItem> = Vec::new();

    for it in filtered {
        let kind = it.body.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "tool-call" => {
                let name = it
                    .body
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_single_line(s, 48))
                    .unwrap_or_else(|| "tool".to_string());
                let state = it
                    .body
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("running")
                    .to_string();
                let duration_ms = it.body.get("durationMs").and_then(Value::as_u64);
                let summary = extract_tool_summary(&it.body);
                round_inputs.push(RoundInputItem {
                    item_id: it.item_id.clone(),
                    kind: "tool-call".to_string(),
                    role: None,
                    text: String::new(),
                    tool_name: Some(name.clone()),
                });
                tool_pills.push(ToolPillV1 {
                    id: it.item_id,
                    name,
                    summary,
                    state,
                    duration_ms,
                });
            }
            "message" => {
                let role = it
                    .body
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("assistant");
                // Strictly block user & reasoning from both progress_rounds and stream_blocks
                if role != "assistant" {
                    continue;
                }
                let assembled = extract_assistant_message_text(&it.body, it.tail_delta.as_deref());
                let mut nested_tools: Vec<String> = Vec::new();
                if let Some(blocks) = it.body.get("blocks").and_then(Value::as_array) {
                    for b in blocks {
                        let btype = b.get("type").and_then(Value::as_str).unwrap_or("");
                        if btype == "tool-call" {
                            let name = b
                                .get("name")
                                .and_then(Value::as_str)
                                .map(|s| sanitize_single_line(s, 48))
                                .unwrap_or_else(|| "tool".to_string());
                            let st = b
                                .get("state")
                                .and_then(Value::as_str)
                                .unwrap_or("running")
                                .to_string();
                            nested_tools.push(name.clone());
                            tool_pills.push(ToolPillV1 {
                                id: format!("{}-tb-{}", it.item_id, tool_pills.len()),
                                name,
                                summary: extract_tool_summary(b),
                                state: st,
                                duration_ms: b.get("durationMs").and_then(Value::as_u64),
                            });
                        }
                    }
                }
                round_inputs.push(RoundInputItem {
                    item_id: it.item_id.clone(),
                    kind: "message".to_string(),
                    role: Some("assistant".to_string()),
                    text: assembled.clone(),
                    tool_name: None,
                });
                for (ti, tn) in nested_tools.into_iter().enumerate() {
                    round_inputs.push(RoundInputItem {
                        item_id: format!("{}-tb-{ti}", it.item_id),
                        kind: "tool-call".to_string(),
                        role: None,
                        text: String::new(),
                        tool_name: Some(tn),
                    });
                }
                let redacted = redact_text(&assembled);
                let trimmed = redacted.trim();
                if !trimmed.is_empty() {
                    raw_blocks.push(StreamBlockV1 {
                        id: it.item_id,
                        role: role.to_string(),
                        kind: "message".to_string(),
                        text: trimmed.to_string(),
                    });
                }
            }
            "status" => {
                if let Some(text) = it.body.get("text").and_then(Value::as_str) {
                    let redacted = sanitize_single_line(text, 240);
                    if !redacted.is_empty() {
                        raw_blocks.push(StreamBlockV1 {
                            id: it.item_id,
                            role: "system".to_string(),
                            kind: "status".to_string(),
                            text: redacted,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    let progress_rounds = build_progress_rounds(&round_inputs, MAX_TAIL_ROUNDS_BYTES);

    if tool_pills.len() > MAX_TOOL_PILLS {
        let start = tool_pills.len() - MAX_TOOL_PILLS;
        tool_pills = tool_pills.split_off(start);
    }

    let mut kept_rev: Vec<StreamBlockV1> = Vec::new();
    let mut remaining = MAX_STREAM_TOTAL_BYTES;
    for mut block in raw_blocks.into_iter().rev() {
        if remaining == 0 {
            break;
        }
        if block.text.len() <= remaining {
            remaining -= block.text.len();
            kept_rev.push(block);
        } else {
            block.text = truncate_tail_utf8_bytes(&block.text, remaining);
            if !block.text.is_empty() {
                kept_rev.push(block);
            }
            break;
        }
    }
    kept_rev.reverse();

    (false, tool_pills, kept_rev, progress_rounds)
}
