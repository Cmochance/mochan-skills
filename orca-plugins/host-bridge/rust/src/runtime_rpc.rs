use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::protocol::{
    Clock, MAX_SCRUB_DEPTH, RpcAllowlistV1, RpcCallResultV1, RuntimeChannelStatusV1,
};
pub use crate::rpc_params::{
    validate_agent_session_close_params, validate_agent_session_rename_params,
    validate_ui_set_params,
};
use crate::runtime_transport::send_runtime_rpc_raw;
pub use crate::runtime_transport::{
    RuntimeSocketInfo, load_runtime_socket_info, read_expected_orca_pid, read_runtime_json,
};

pub const DENIED_RPC_PREFIXES: &[&str] = &[
    "secrets.",
    "passwords.",
    "pairing.",
    "pairedServerAsks.",
    "webhooks.",
    "google.",
    "orcaAccount.",
    "speech.",
    "bots.composio.",
    "bots.slack.",
    "bots.discord.",
    "bots.telegram.",
    "bots.lark.",
    "browser.",
    "files.",
    "clipboard.",
    "mcpServers.",
];

const DENIED_METHOD_SUBSTRINGS: &[&str] = &[
    "apikey",
    "api_key",
    "cookie",
    "signin",
    "signout",
    "secret",
    "password",
    "token",
    "credential",
    "hooktrust",
];

pub const SAFE_UPSTREAM_ERROR_CODES: &[&str] = &[
    "bad_request",
    "invalid_argument",
    "invalid_params",
    "unauthorized",
    "forbidden",
    "not_found",
    "runtime_busy",
    "runtime_unavailable",
    "terminal_busy",
    "selector_ambiguous",
    "selector_not_found",
    "retry_not_replayable",
    "agent_session_identity_required",
    "agent_session_operation_invalid",
    "structured_agent_session_unsupported",
];

const AGENT_SESSION_RENAME_ALLOW_FIELDS: &[&str] = &["name", "applied"];
const AGENT_SESSION_CLOSE_ALLOW_FIELDS: &[&str] = &["ok"];

const STATUS_GET_ALLOW_FIELDS: &[&str] =
    &["runtimeId", "appVersion", "graphStatus", "hostPlatform"];

const UI_PROJECTION_ALLOW_FIELDS: &[&str] = &[
    "uiZoomLevel",
    "editorFontZoomLevel",
    "nativeChatFontSize",
    "dismissedUpdateVersion",
    "dismissedUpdateNudgeId",
    "pendingUpdateNudgeId",
    "lastUpdateCheckAt",
    "releaseChannelOverride",
    "updateReassuranceSeen",
    "notificationsMutedByWorktree",
    "petVisible",
    "sidekickVisible",
];

const SCRUB_EXACT_KEYS: &[&str] = &[
    "env",
    "headers",
    "credentials",
    "trustedorcahooks",
    "hideworkspacesfromotherdevices",
    "preview",
    "scrollback",
    "rawoutput",
];

const SCRUB_SUBSTRING_KEYS: &[&str] = &[
    "token",
    "secret",
    "password",
    "cookie",
    "apikey",
    "api_key",
    "privatekey",
    "private_key",
    "authorization",
    "sessionlink",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcAccessClass {
    ReadOnly,
    Mutating,
}

impl RpcAccessClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "readOnly",
            Self::Mutating => "mutating",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpcMethodSpec {
    pub method: &'static str,
    pub access: RpcAccessClass,
}

const fn ro(method: &'static str) -> RpcMethodSpec {
    RpcMethodSpec {
        method,
        access: RpcAccessClass::ReadOnly,
    }
}

const fn rw(method: &'static str) -> RpcMethodSpec {
    RpcMethodSpec {
        method,
        access: RpcAccessClass::Mutating,
    }
}

/// Single source of truth for Orca runtime RPC methods allowed through Host Bridge:
/// 32 ReadOnly + 20 Mutating = 52 methods.
pub const RPC_POLICY_TABLE: &[RpcMethodSpec] = &[
    // ReadOnly: runtime, updater & safe UI (4)
    ro("status.get"),
    ro("updater.getStatus"),
    ro("updater.restartImpact"),
    ro("ui.get"),
    // ReadOnly: accounts & quota snapshots (5)
    ro("accounts.list"),
    ro("accounts.listData"),
    ro("accounts.antigravityList"),
    ro("accounts.antigravityReadCurrent"),
    ro("accounts.usageLimitedAgents"),
    // ReadOnly: repos, projects, folder workspaces & worktrees (11)
    ro("repo.list"),
    ro("repo.show"),
    ro("repo.baseRefDefault"),
    ro("project.list"),
    ro("projectGroup.list"),
    ro("folderWorkspace.list"),
    ro("folderWorkspace.show"),
    ro("worktree.list"),
    ro("worktree.ps"),
    ro("worktree.show"),
    ro("worktree.lineageList"),
    // ReadOnly: tabs, windows & terminal handle/status resolution (9)
    ro("session.tabs.list"),
    ro("session.tabs.listAll"),
    ro("window.list"),
    ro("terminal.resolveActive"),
    ro("terminal.resolvePane"),
    ro("terminal.resolveIdentity"),
    ro("terminal.agentStatus"),
    ro("terminal.isRunningAgent"),
    ro("terminal.getDisplayMode"),
    // ReadOnly: bots roster & installed plugins (3)
    ro("bots.list"),
    ro("bots.roster"),
    ro("plugins.list"),
    // Mutating: account selection (5)
    rw("accounts.selectCodex"),
    rw("accounts.selectCodexForTarget"),
    rw("accounts.selectClaude"),
    rw("accounts.selectData"),
    rw("accounts.antigravitySelect"),
    // Mutating: controlled UI & updater check (3)
    rw("ui.set"),
    rw("ui.setWorkspaceNotificationMuted"),
    rw("updater.check"),
    // Mutating: worktrees, tabs, windows & terminals (10)
    rw("worktree.activate"),
    rw("worktree.create"),
    rw("session.tabs.activate"),
    rw("session.tabs.createTerminal"),
    rw("session.tabs.openFile"),
    rw("window.focus"),
    rw("terminal.create"),
    rw("terminal.send"),
    rw("terminal.focus"),
    rw("agent.launch"),
    // Mutating: session closeout lifecycle (2)
    rw("agentSession.rename"),
    rw("agentSession.close"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeRpcCallError {
    pub code: &'static str,
    pub upstream_code: Option<String>,
}

pub fn is_denied_rpc_method(method: &str) -> bool {
    if DENIED_RPC_PREFIXES.iter().any(|p| method.starts_with(p)) {
        return true;
    }
    let lower = method.to_ascii_lowercase();
    DENIED_METHOD_SUBSTRINGS
        .iter()
        .any(|sub| lower.contains(sub))
}

pub fn lookup_rpc_policy(method: &str) -> Result<RpcAccessClass, &'static str> {
    if method.is_empty()
        || method.len() > 128
        || !method
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("invalid_method");
    }
    if is_denied_rpc_method(method) {
        return Err("forbidden_method");
    }
    RPC_POLICY_TABLE
        .iter()
        .find(|spec| spec.method == method)
        .map(|spec| spec.access)
        .ok_or("method_not_allowlisted")
}

pub fn authorize_rpc_call(
    method: &str,
    params: Option<&Value>,
    allow_mutating_rpc: bool,
) -> Result<RpcAccessClass, &'static str> {
    let access = lookup_rpc_policy(method)?;
    if access == RpcAccessClass::Mutating && !allow_mutating_rpc {
        return Err("mutating_disabled");
    }
    match method {
        "ui.set" => validate_ui_set_params(params)?,
        "agentSession.rename" => validate_agent_session_rename_params(params)?,
        "agentSession.close" => validate_agent_session_close_params(params)?,
        _ => {
            if let Some(p) = params
                && !p.is_null()
                && !p.is_object()
            {
                return Err("invalid_params");
            }
        }
    }
    Ok(access)
}

pub fn rpc_allowlist_snapshot(allow_mutating_rpc: bool) -> RpcAllowlistV1 {
    let mut read_only_methods = Vec::new();
    let mut mutating_methods = Vec::new();
    for spec in RPC_POLICY_TABLE {
        match spec.access {
            RpcAccessClass::ReadOnly => read_only_methods.push(spec.method.to_string()),
            RpcAccessClass::Mutating => mutating_methods.push(spec.method.to_string()),
        }
    }
    RpcAllowlistV1 {
        allow_mutating_rpc,
        read_only_methods,
        mutating_methods,
        denied_prefixes: DENIED_RPC_PREFIXES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    }
}

pub fn sanitize_upstream_error_code(raw: Option<&str>) -> &'static str {
    raw.and_then(|code| {
        SAFE_UPSTREAM_ERROR_CODES
            .iter()
            .copied()
            .find(|&c| c == code)
    })
    .unwrap_or("runtime_error")
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SCRUB_EXACT_KEYS.contains(&lower.as_str())
        || SCRUB_SUBSTRING_KEYS.iter().any(|sub| lower.contains(sub))
}

pub fn scrub_sensitive_rpc_value(val: Value, depth: usize) -> Value {
    if depth > MAX_SCRUB_DEPTH {
        return Value::Null;
    }
    match val {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if is_sensitive_key(&k) {
                    continue;
                }
                out.insert(k, scrub_sensitive_rpc_value(v, depth + 1));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| scrub_sensitive_rpc_value(v, depth + 1))
                .collect(),
        ),
        other => other,
    }
}

fn project_object_fields(src: &Map<String, Value>, allowed: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    for &key in allowed {
        if let Some(val) = src.get(key) {
            out.insert(key.to_string(), val.clone());
        }
    }
    out
}

pub fn project_and_scrub_rpc_result(method: &str, raw: Value) -> Value {
    let projected = match method {
        "status.get" => match raw.as_object() {
            Some(map) => Value::Object(project_object_fields(map, STATUS_GET_ALLOW_FIELDS)),
            None => Value::Object(Map::new()),
        },
        "ui.get" | "ui.set" | "ui.setWorkspaceNotificationMuted" => {
            let src = raw
                .get("ui")
                .and_then(Value::as_object)
                .or_else(|| raw.as_object());
            let ui_obj = src
                .map(|m| project_object_fields(m, UI_PROJECTION_ALLOW_FIELDS))
                .unwrap_or_default();
            json!({ "ui": ui_obj })
        }
        "agentSession.rename" => raw
            .as_object()
            .map(|m| Value::Object(project_object_fields(m, AGENT_SESSION_RENAME_ALLOW_FIELDS)))
            .unwrap_or_else(|| Value::Object(Map::new())),
        "agentSession.close" => raw
            .as_object()
            .map(|m| Value::Object(project_object_fields(m, AGENT_SESSION_CLOSE_ALLOW_FIELDS)))
            .unwrap_or_else(|| Value::Object(Map::new())),
        _ => raw,
    };
    scrub_sensitive_rpc_value(projected, 0)
}

pub fn probe_runtime_channel(user_data_dir: &Path) -> RuntimeChannelStatusV1 {
    let mut read_only_count = 0usize;
    let mut mutating_count = 0usize;
    for spec in RPC_POLICY_TABLE {
        match spec.access {
            RpcAccessClass::ReadOnly => read_only_count += 1,
            RpcAccessClass::Mutating => mutating_count += 1,
        }
    }
    match load_runtime_socket_info(user_data_dir) {
        Some(info) => RuntimeChannelStatusV1 {
            available: true,
            runtime_id: Some(info.runtime_id),
            read_only_count,
            mutating_count,
            error_code: None,
        },
        None => RuntimeChannelStatusV1 {
            available: false,
            runtime_id: None,
            read_only_count,
            mutating_count,
            error_code: Some("runtime_unavailable".to_string()),
        },
    }
}

pub fn call_runtime_rpc(
    user_data_dir: &Path,
    method: &str,
    params: Option<Value>,
    allow_mutating_rpc: bool,
    timeout: Duration,
    clock: &dyn Clock,
) -> Result<RpcCallResultV1, RuntimeRpcCallError> {
    let access =
        authorize_rpc_call(method, params.as_ref(), allow_mutating_rpc).map_err(|code| {
            RuntimeRpcCallError {
                code,
                upstream_code: None,
            }
        })?;
    let raw = send_runtime_rpc_raw(
        user_data_dir,
        method,
        params.unwrap_or_else(|| json!({})),
        access == RpcAccessClass::Mutating,
        timeout,
        clock,
    )?;
    let data = project_and_scrub_rpc_result(method, raw);
    Ok(RpcCallResultV1 {
        method: method.to_string(),
        access_class: access.as_str().to_string(),
        data,
    })
}
