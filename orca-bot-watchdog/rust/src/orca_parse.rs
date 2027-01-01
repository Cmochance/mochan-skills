//! Pure JSON response decoders, send-error classification, and leading handoff envelope parser.

use super::{CliCallError, RawJsonOutcome, SendCallResult};
use crate::model::{
    AgentListResult, AgentRow, BotChatRow, BotChatsResult, BotInfo, BotLastTurn, CallerEnvelope,
    HostScope,
};

const MAX_SUMMARY_CHARS: usize = 160;
const ENVELOPE_PREFIX: &str = "──── From: ORCA_SESSION_ID:";
const ENVELOPE_SUFFIX: &str = " ────";

pub(crate) fn sanitize_line(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_SUMMARY_CHARS)
        .collect()
}

fn truncate_before_sensitive_echo(raw: &str) -> &str {
    let cut = [raw.find("--prompt"), raw.find("[orca-bot-relay ")]
        .into_iter()
        .flatten()
        .min();
    match cut {
        Some(idx) => raw[..idx].trim_end(),
        None => raw,
    }
}

pub(super) fn extract_error_fields(
    obj: &serde_json::Map<String, serde_json::Value>,
    exit_code: i32,
) -> (Option<String>, String, Option<String>, Option<bool>) {
    let (code, msg, req_id, request_sent) = match obj.get("error") {
        Some(serde_json::Value::Object(eo)) => (
            eo.get("code")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            eo.get("message")
                .and_then(|v| v.as_str())
                .map(|s| sanitize_line(truncate_before_sensitive_echo(s))),
            eo.get("data")
                .and_then(|d| d.get("orchestrationRequestId"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            eo.get("data").and_then(|d| {
                if d.get("requestSent").and_then(|v| v.as_bool()) == Some(false)
                    || d.get("effectsApplied").and_then(|v| v.as_bool()) == Some(false)
                {
                    Some(false)
                } else {
                    d.get("requestSent").and_then(|v| v.as_bool())
                }
            }),
        ),
        Some(serde_json::Value::String(s)) => (
            None,
            Some(sanitize_line(truncate_before_sensitive_echo(s))),
            None,
            None,
        ),
        _ => (None, None, None, None),
    };
    let summary = match (&code, &msg) {
        (Some(c), Some(m)) if !m.is_empty() => sanitize_line(&format!("{c}: {m}")),
        (Some(c), _) => sanitize_line(c),
        (None, Some(m)) if !m.is_empty() => m.clone(),
        _ => format!("orca exited with code {exit_code}"),
    };
    (code, summary, req_id, request_sent)
}

pub(super) fn classify_send_err(
    code: Option<String>,
    summary: String,
    server_request_id: Option<String>,
    request_sent: Option<bool>,
) -> SendCallResult {
    let c = code.unwrap_or_else(|| "operation_unknown".to_string());
    match c.as_str() {
        "permission_denied" | "unauthorized" | "forbidden" | "consumer_fenced" => {
            SendCallResult::TerminalRejected { code: c, summary }
        }
        "invalid_argument"
        | "method_not_found"
        | "incompatible_runtime"
        | "no_active_sender_terminal"
        | "sender_not_assignee" => SendCallResult::CompatibilityFallback { code: c, summary },
        "runtime_unavailable" | "runtime_timeout" | "remote_runtime_unavailable" => {
            if request_sent == Some(false) {
                SendCallResult::NotDispatched { code: c, summary }
            } else {
                SendCallResult::Ambiguous {
                    code: c,
                    summary,
                    server_request_id,
                }
            }
        }
        "operation_unknown" => SendCallResult::Ambiguous {
            code: c,
            summary,
            server_request_id,
        },
        _ => SendCallResult::TerminalRejected { code: c, summary },
    }
}

fn schema_err(msg: &str) -> CliCallError {
    CliCallError {
        code: "schema_invalid".to_string(),
        summary: msg.to_string(),
        truncated: false,
    }
}

pub(super) fn parse_agent_list(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<AgentListResult, CliCallError> {
    let res = obj
        .get("result")
        .and_then(|v| v.as_object())
        .ok_or_else(|| schema_err("missing result object"))?;
    let arr = res
        .get("agents")
        .and_then(|v| v.as_array())
        .ok_or_else(|| schema_err("missing result.agents array"))?;
    let hs = res.get("hostScope").and_then(|v| v.as_object());
    let strs = |k: &str| {
        hs.and_then(|h| h.get(k))
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut agents = Vec::new();
    for item in arr {
        let Some(o) = item.as_object() else { continue };
        let s = |k: &str| o.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        agents.push(AgentRow {
            orca_session_id: s("orcaSessionId").to_lowercase(),
            kind: s("kind"),
            agent: s("agent"),
            state: s("state"),
            worktree_id: s("worktreeId"),
            workspace: s("workspace"),
            host_id: s("hostId"),
            updated_at: o.get("updatedAt").and_then(|v| v.as_u64()).unwrap_or(0),
        });
    }
    Ok(AgentListResult {
        agents,
        truncated: res
            .get("truncated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        host_scope: HostScope {
            host_ids: strs("hostIds"),
            omitted_host_ids: strs("omittedHostIds"),
        },
    })
}

pub(super) fn parse_bot_list(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<BotInfo>, CliCallError> {
    let r = obj
        .get("result")
        .ok_or_else(|| schema_err("missing result"))?;
    let arr = r
        .as_object()
        .and_then(|o| o.get("bots"))
        .unwrap_or(r)
        .as_array()
        .ok_or_else(|| schema_err("missing result.bots array"))?;
    Ok(arr
        .iter()
        .filter_map(|item| {
            let o = item.as_object()?;
            Some(BotInfo {
                name: o.get("name")?.as_str()?.to_string(),
                paused: o.get("paused").and_then(|v| v.as_bool()).unwrap_or(false),
            })
        })
        .collect())
}

pub(super) fn parse_bot_chats(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<BotChatsResult, CliCallError> {
    let res = obj
        .get("result")
        .and_then(|v| v.as_object())
        .ok_or_else(|| schema_err("missing result object"))?;
    let arr = res
        .get("chats")
        .and_then(|v| v.as_array())
        .ok_or_else(|| schema_err("missing result.chats array"))?;
    let chats = arr
        .iter()
        .filter_map(|item| {
            let o = item.as_object()?;
            let id = o.get("id")?.as_str()?.to_lowercase();
            let last_turn = o
                .get("lastTurn")
                .and_then(|v| v.as_object())
                .map(|lt| BotLastTurn {
                    state: lt
                        .get("state")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    at: lt.get("at").and_then(|v| v.as_u64()),
                    outcome: lt
                        .get("outcome")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(String::from),
                });
            Some(BotChatRow {
                id,
                home: o.get("home").and_then(|v| v.as_bool()).unwrap_or(false),
                closed: o.get("closed").and_then(|v| v.as_bool()).unwrap_or(false),
                last_asked: o
                    .get("lastAsked")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                last_turn,
            })
        })
        .collect();
    Ok(BotChatsResult {
        chats,
        truncated: res
            .get("truncated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    })
}

pub(super) fn decode_orch_send(out: RawJsonOutcome) -> SendCallResult {
    match out {
        RawJsonOutcome::Ok(o) => SendCallResult::Delivered {
            receipt_id: o
                .get("result")
                .and_then(|r| {
                    r.get("id")
                        .or_else(|| r.get("messageId"))
                        .or_else(|| r.get("requestId"))
                })
                .and_then(|v| v.as_str())
                .map(String::from),
        },
        RawJsonOutcome::NotDispatched { code, summary } => SendCallResult::NotDispatched {
            code: code.to_string(),
            summary,
        },
        RawJsonOutcome::Rejected {
            code,
            summary,
            server_request_id,
            request_sent,
        } => classify_send_err(code, summary, server_request_id, request_sent),
        RawJsonOutcome::Truncated => SendCallResult::Ambiguous {
            code: "operation_unknown".to_string(),
            summary: "stdout truncated".to_string(),
            server_request_id: None,
        },
        RawJsonOutcome::Ambiguous { code, summary } => SendCallResult::Ambiguous {
            code: code.to_string(),
            summary,
            server_request_id: None,
        },
    }
}

pub(super) fn decode_agent_send(out: RawJsonOutcome) -> SendCallResult {
    match out {
        RawJsonOutcome::Ok(o) => {
            let res = o.get("result").and_then(|v| v.as_object());
            let receipt_id = res
                .and_then(|r| r.get("receipt"))
                .and_then(|rc| rc.get("requestId"))
                .and_then(|v| v.as_str())
                .map(String::from);
            if res.and_then(|r| r.get("status")).and_then(|v| v.as_str()) == Some("accepted") {
                SendCallResult::Delivered { receipt_id }
            } else {
                SendCallResult::Ambiguous {
                    code: "operation_unknown".to_string(),
                    summary: "missing accepted status".to_string(),
                    server_request_id: receipt_id,
                }
            }
        }
        RawJsonOutcome::NotDispatched { code, summary } => SendCallResult::NotDispatched {
            code: code.to_string(),
            summary,
        },
        RawJsonOutcome::Rejected {
            code,
            summary,
            server_request_id,
            request_sent,
        } => classify_send_err(code, summary, server_request_id, request_sent),
        RawJsonOutcome::Truncated => SendCallResult::Ambiguous {
            code: "operation_unknown".to_string(),
            summary: "stdout truncated".to_string(),
            server_request_id: None,
        },
        RawJsonOutcome::Ambiguous { code, summary } => SendCallResult::Ambiguous {
            code: code.to_string(),
            summary,
            server_request_id: None,
        },
    }
}

pub(crate) fn is_valid_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// Strictly parses leading Orca handoff envelope from `lastAsked`.
pub fn parse_leading_handoff_envelope(
    last_asked: &str,
    self_chat_id: &str,
) -> Option<CallerEnvelope> {
    let rest = last_asked.trim_start().strip_prefix(ENVELOPE_PREFIX)?;
    let mut bound = rest.len().min(160);
    while bound > 0 && !rest.is_char_boundary(bound) {
        bound -= 1;
    }
    let suf_pos = rest[..bound].find(ENVELOPE_SUFFIX)?;
    let after = &rest[suf_pos + ENVELOPE_SUFFIX.len()..];
    if !after.is_empty() && !after.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let (u1, rem) = rest[..suf_pos].split_once(" (orca_session_id:")?;
    let (u2, rem2) = rem.split_once(") (")?;
    let kind = rem2.strip_suffix(')')?;
    if !is_valid_uuid(u1) || !is_valid_uuid(u2) || !matches!(kind, "handoff" | "question") {
        return None;
    }
    let low = u1.to_ascii_lowercase();
    if low != u2.to_ascii_lowercase() || low == self_chat_id.to_ascii_lowercase() {
        return None;
    }
    Some(CallerEnvelope {
        caller_session_id: low,
        kind: kind.to_string(),
    })
}
