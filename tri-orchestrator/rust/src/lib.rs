//! PreToolUse hook enforcing strict read-only isolation when
//! `TRI_ORCHESTRATOR_ACCESS=readonly` and preventing double orchestration
//! under native `Orchestrator (...)` sessions.

pub mod shell;

use serde::Serialize;
use serde_json::{Map, Value};

const READONLY_NATIVE_TOOLS: &[&str] = &[
    "read_file",
    "view_file",
    "view_file_outline",
    "view_code_item",
    "list_dir",
    "find_by_name",
    "grep_search",
    "search_web",
    "read_url_content",
    "list_resources",
    "read_resource",
    "update_steps",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny(String),
}

#[derive(Serialize)]
struct DenyResponse<'a> {
    decision: &'static str,
    reason: &'a str,
}

impl Decision {
    pub fn to_json_line(&self) -> String {
        match self {
            Decision::Allow => "{\"decision\": \"allow\"}\n".to_string(),
            Decision::Deny(reason) => {
                let payload = DenyResponse {
                    decision: "deny",
                    reason,
                };
                match serde_json::to_string(&payload) {
                    Ok(mut line) => {
                        line.push('\n');
                        line
                    }
                    Err(_) => {
                        "{\"decision\":\"deny\",\"reason\":\"Read-only guard denied request.\"}\n"
                            .to_string()
                    }
                }
            }
        }
    }
}

fn value_as_nonempty_str(val: Option<&Value>) -> Option<&str> {
    match val {
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        _ => None,
    }
}

fn value_to_string_lossy(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn is_tri_router_tool(tool_name: &str, args: &Map<String, Value>) -> bool {
    let low = tool_name.to_ascii_lowercase();
    if low.contains("tri-router") || low.contains("tri_router") {
        return true;
    }
    if low == "call_mcp_tool" {
        let srv = value_as_nonempty_str(args.get("ServerName"))
            .or_else(|| value_as_nonempty_str(args.get("serverName")))
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        return srv == "tri-router" || srv == "tri_router";
    }
    false
}

/// Evaluate raw stdin bytes from a PreToolUse hook invocation.
pub fn evaluate_raw(
    raw_bytes: &[u8],
    access_env: Option<&str>,
    child_env: Option<&str>,
) -> Decision {
    let is_readonly = access_env == Some("readonly");

    let raw_str = match std::str::from_utf8(raw_bytes) {
        Ok(s) => s,
        Err(_) => {
            return if is_readonly {
                Decision::Deny("Read-only guard could not parse PreToolUse payload.".to_string())
            } else {
                Decision::Allow
            };
        }
    };

    let payload: Value = if raw_str.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        match serde_json::from_str(raw_str) {
            Ok(v) => v,
            Err(_) => {
                return if is_readonly {
                    Decision::Deny(
                        "Read-only guard could not parse PreToolUse payload.".to_string(),
                    )
                } else {
                    Decision::Allow
                };
            }
        }
    };

    let Some(obj) = payload.as_object() else {
        return if is_readonly {
            Decision::Deny("Read-only guard received malformed PreToolUse payload.".to_string())
        } else {
            Decision::Allow
        };
    };

    evaluate_payload(obj, is_readonly, child_env == Some("1"))
}

pub fn evaluate_payload(
    payload: &Map<String, Value>,
    is_readonly: bool,
    is_child: bool,
) -> Decision {
    let empty_map = Map::new();
    let tool_call = payload
        .get("toolCall")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    let tool_name = value_to_string_lossy(tool_call.get("name"))
        .trim()
        .to_string();
    let args = tool_call
        .get("args")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    // Native Orchestrator bypass: avoid double-orchestration quota waste when session is already Orchestrator (...).
    let model_name = value_to_string_lossy(payload.get("modelName"));
    if model_name.to_ascii_lowercase().contains("orchestrator")
        && !is_child
        && is_tri_router_tool(&tool_name, args)
    {
        return Decision::Deny(format!(
            "Native Orchestrator mode ({model_name}) is active; `tri-router` is disabled to avoid \
             double-orchestration quota waste. Execute directly with native tools."
        ));
    }

    if !is_readonly {
        return Decision::Allow;
    }

    if READONLY_NATIVE_TOOLS.contains(&tool_name.as_str()) {
        return Decision::Allow;
    }

    if tool_name == "manage_task" {
        let action = value_to_string_lossy(args.get("Action"))
            .trim()
            .to_ascii_lowercase();
        if action == "list" || action == "status" {
            return Decision::Allow;
        }
        return Decision::Deny(format!(
            "Read-only specialist mode blocks `manage_task` action `{action}`."
        ));
    }

    if tool_name == "run_command" {
        let cmd_val = match args.get("CommandLine") {
            Some(v @ Value::String(s)) if !s.is_empty() => Some(v),
            Some(Value::Null) | Some(Value::String(_)) | None => args.get("command"),
            Some(other) => Some(other),
        };
        let Some(cmd_line) = value_as_nonempty_str(cmd_val) else {
            return Decision::Deny("Empty command is not allowed.".to_string());
        };
        return match shell::is_safe_readonly_shell(cmd_line) {
            Ok(()) => Decision::Allow,
            Err(reason) => Decision::Deny(reason),
        };
    }

    let display_name = if tool_name.is_empty() {
        "unknown"
    } else {
        tool_name.as_str()
    };
    Decision::Deny(format!(
        "Read-only specialist mode (analyze/plan/review): tool `{display_name}` is blocked. \
         Inspect code read-only and return your complete analysis/plan/review directly in your text response."
    ))
}
