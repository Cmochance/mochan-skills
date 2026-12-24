#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Map, Value, json};

#[cfg(unix)]
use crate::paths::{current_euid, is_clean_absolute_path};
use crate::protocol::{
    Clock, MAX_SCRUB_DEPTH, RpcAllowlistV1, RpcCallResultV1, RuntimeChannelStatusV1,
};
#[cfg(unix)]
use crate::protocol::{MAX_BRIDGE_FRAME_BYTES, MAX_KEEPALIVE_FRAMES, MAX_RUNTIME_JSON_BYTES};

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
    "unauthorized",
    "forbidden",
    "not_found",
    "runtime_busy",
    "runtime_unavailable",
    "terminal_busy",
    "selector_ambiguous",
    "selector_not_found",
    "retry_not_replayable",
];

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
/// 32 ReadOnly + 18 Mutating = 50 methods.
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
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSocketInfo {
    pub runtime_id: String,
    pub auth_token: String,
    pub endpoint: PathBuf,
}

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

fn valid_nullable_string(v: &Value, max_bytes: usize) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.len() <= max_bytes && !s.bytes().any(|b| b < 0x20 || b == 0x7f),
        _ => false,
    }
}

pub fn validate_ui_set_params(params: Option<&Value>) -> Result<(), &'static str> {
    let Some(Value::Object(map)) = params else {
        return Err("forbidden_params");
    };
    if map.is_empty() {
        return Err("forbidden_params");
    }
    for (key, val) in map {
        let valid = match key.as_str() {
            "uiZoomLevel" | "editorFontZoomLevel" => val
                .as_f64()
                .is_some_and(|n| n.is_finite() && (-3.0..=5.0).contains(&n)),
            "nativeChatFontSize" => val
                .as_f64()
                .is_some_and(|n| n.is_finite() && (10.0..=32.0).contains(&n)),
            "dismissedUpdateVersion" => valid_nullable_string(val, 64),
            "dismissedUpdateNudgeId" => valid_nullable_string(val, 128),
            "lastUpdateCheckAt" => {
                val.is_null() || val.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0)
            }
            "updateReassuranceSeen" | "petVisible" | "sidekickVisible" => val.is_boolean(),
            _ => false,
        };
        if !valid {
            return Err("forbidden_params");
        }
    }
    Ok(())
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
    if method == "ui.set" {
        validate_ui_set_params(params)?;
    } else if let Some(p) = params
        && !p.is_null()
        && !p.is_object()
    {
        return Err("invalid_params");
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
        _ => raw,
    };
    scrub_sensitive_rpc_value(projected, 0)
}

#[cfg(unix)]
fn is_owner_private_0600_or_0700(meta: &fs::Metadata) -> bool {
    meta.uid() == current_euid() && (meta.mode() & 0o077) == 0
}

pub fn read_runtime_json(user_data_dir: &Path) -> Option<Value> {
    #[cfg(unix)]
    {
        let path = user_data_dir.join("orca-runtime.json");
        let meta = fs::symlink_metadata(&path).ok()?;
        if meta.file_type().is_symlink()
            || !meta.is_file()
            || meta.len() > MAX_RUNTIME_JSON_BYTES
            || !is_owner_private_0600_or_0700(&meta)
        {
            return None;
        }
        let raw = fs::read_to_string(&path).ok()?;
        serde_json::from_str(&raw).ok()
    }
    #[cfg(not(unix))]
    {
        let _ = user_data_dir;
        None
    }
}

pub fn read_expected_orca_pid(user_data_dir: &Path) -> Option<i32> {
    read_runtime_json(user_data_dir)?
        .get("pid")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .filter(|&p| p > 0)
}

pub fn load_runtime_socket_info(user_data_dir: &Path) -> Option<RuntimeSocketInfo> {
    #[cfg(unix)]
    {
        let parsed = read_runtime_json(user_data_dir)?;
        let runtime_id = parsed
            .get("runtimeId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?
            .to_string();
        let auth_token = parsed
            .get("authToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?
            .to_string();
        let endpoint_str = parsed
            .get("transports")
            .and_then(Value::as_array)?
            .iter()
            .find(|t| t.get("kind").and_then(Value::as_str) == Some("unix"))
            .and_then(|t| t.get("endpoint"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        let endpoint = PathBuf::from(endpoint_str);
        if !is_clean_absolute_path(&endpoint) {
            return None;
        }
        let parent = endpoint.parent()?;
        let pmeta = fs::symlink_metadata(parent).ok()?;
        if pmeta.file_type().is_symlink()
            || !pmeta.is_dir()
            || !is_owner_private_0600_or_0700(&pmeta)
        {
            return None;
        }
        let emeta = fs::symlink_metadata(&endpoint).ok()?;
        if emeta.file_type().is_symlink()
            || !emeta.file_type().is_socket()
            || !is_owner_private_0600_or_0700(&emeta)
        {
            return None;
        }
        Some(RuntimeSocketInfo {
            runtime_id,
            auth_token,
            endpoint,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = user_data_dir;
        None
    }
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

#[cfg(unix)]
fn read_bounded_line(
    reader: &mut BufReader<UnixStream>,
    deadline: std::time::Instant,
    clock: &dyn Clock,
) -> Result<Vec<u8>, ()> {
    let mut buf = Vec::new();
    loop {
        let now = clock.now_instant();
        if now >= deadline {
            return Err(());
        }
        let _ = reader
            .get_ref()
            .set_read_timeout(Some(deadline.saturating_duration_since(now)));
        let chunk = match reader.fill_buf() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(()),
        };
        if chunk.is_empty() {
            return Err(());
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            if buf.len() + pos > MAX_BRIDGE_FRAME_BYTES {
                return Err(());
            }
            buf.extend_from_slice(&chunk[..pos]);
            reader.consume(pos + 1);
            return Ok(buf);
        }
        let take = chunk.len();
        if buf.len() + take > MAX_BRIDGE_FRAME_BYTES {
            return Err(());
        }
        buf.extend_from_slice(chunk);
        reader.consume(take);
    }
}

#[cfg(unix)]
fn read_runtime_rpc_response(
    reader: &mut BufReader<UnixStream>,
    expected_id: &str,
    expected_runtime_id: &str,
    deadline: std::time::Instant,
    clock: &dyn Clock,
) -> Result<Value, ()> {
    let mut keepalives = 0usize;
    loop {
        let line = read_bounded_line(reader, deadline, clock)?;
        let val: Value = serde_json::from_slice(&line).map_err(|_| ())?;
        if val.get("_keepalive").and_then(Value::as_bool) == Some(true) {
            keepalives += 1;
            if keepalives > MAX_KEEPALIVE_FRAMES {
                return Err(());
            }
            continue;
        }
        if val.get("id").and_then(Value::as_str) != Some(expected_id) {
            return Err(());
        }
        if val
            .get("_meta")
            .and_then(|m| m.get("runtimeId"))
            .and_then(Value::as_str)
            != Some(expected_runtime_id)
        {
            return Err(());
        }
        return Ok(val);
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

    #[cfg(not(unix))]
    {
        let _ = (user_data_dir, timeout, clock, access);
        return Err(RuntimeRpcCallError {
            code: "runtime_unavailable",
            upstream_code: None,
        });
    }

    #[cfg(unix)]
    {
        static REQ_SEQ: AtomicU64 = AtomicU64::new(1);
        let info = load_runtime_socket_info(user_data_dir).ok_or(RuntimeRpcCallError {
            code: "runtime_unavailable",
            upstream_code: None,
        })?;
        let deadline = clock.now_instant() + timeout;
        let mut stream = UnixStream::connect(&info.endpoint).map_err(|_| RuntimeRpcCallError {
            code: "runtime_unavailable",
            upstream_code: None,
        })?;
        let read_clone = stream.try_clone().map_err(|_| RuntimeRpcCallError {
            code: "runtime_unavailable",
            upstream_code: None,
        })?;
        let mut reader = BufReader::new(read_clone);

        let req_id = format!("hb-rpc-{}", REQ_SEQ.fetch_add(1, Ordering::Relaxed));
        let frame = json!({
            "id": req_id,
            "authToken": info.auth_token,
            "method": method,
            "params": params.unwrap_or_else(|| json!({})),
        });
        let mut payload = serde_json::to_vec(&frame).map_err(|_| RuntimeRpcCallError {
            code: "invalid_params",
            upstream_code: None,
        })?;
        payload.push(b'\n');
        if payload.len() > MAX_BRIDGE_FRAME_BYTES {
            return Err(RuntimeRpcCallError {
                code: "request_too_large",
                upstream_code: None,
            });
        }

        let now = clock.now_instant();
        if now >= deadline {
            return Err(RuntimeRpcCallError {
                code: "runtime_unavailable",
                upstream_code: None,
            });
        }
        let _ = stream.set_write_timeout(Some(deadline.saturating_duration_since(now)));

        // Latch BEFORE write_all: once dispatched, never retry on any transport failure.
        let write_dispatched = true;
        let post_write_err = || {
            debug_assert!(write_dispatched);
            RuntimeRpcCallError {
                code: match access {
                    RpcAccessClass::Mutating => "rpc_transport_unconfirmed",
                    RpcAccessClass::ReadOnly => "runtime_unavailable",
                },
                upstream_code: None,
            }
        };

        if stream.write_all(&payload).is_err() || stream.flush().is_err() {
            return Err(post_write_err());
        }
        let resp =
            read_runtime_rpc_response(&mut reader, &req_id, &info.runtime_id, deadline, clock)
                .map_err(|()| post_write_err())?;

        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            let raw = resp.get("result").cloned().unwrap_or(Value::Null);
            let data = project_and_scrub_rpc_result(method, raw);
            Ok(RpcCallResultV1 {
                method: method.to_string(),
                access_class: access.as_str().to_string(),
                data,
            })
        } else {
            let raw_code = resp
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str)
                .or_else(|| resp.get("code").and_then(Value::as_str));
            Err(RuntimeRpcCallError {
                code: "rpc_upstream_error",
                upstream_code: Some(sanitize_upstream_error_code(raw_code).to_string()),
            })
        }
    }
}
