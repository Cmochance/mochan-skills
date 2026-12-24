//! Protocol types, bounds, and sanitized error messages for `host-bridge-probe`.
//!
//! ## Same-OS-UID Trust Model
//!
//! The `0700` state directory, `0600` `bridge-runtime.json` and `bridge-v1.sock`,
//! kernel `peer_uid == geteuid()` verification, and per-instance random 32-byte
//! `authToken` enforce **cross-OS-user isolation** and block sandboxed frames or
//! cross-protocol blind requests. Because any non-sandboxed process running under
//! the same OS UID already has direct access to `$ORCA_USER_DATA_PATH`, the plugin
//! settings `enabled` and `allowMutatingRpc` act as centralized policy gates for
//! clients integrating via this bridge daemon and `host-bridge-probe call`, rather
//! than a multi-tenant cryptographic sandbox against arbitrary same-UID processes.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_BRIDGE_FRAME_BYTES: usize = 1_048_576;
pub const MAX_STDIN_JSON_BYTES: usize = 262_144;
pub const MAX_RUNTIME_JSON_BYTES: u64 = 65_536;
pub const MAX_BRIDGE_RUNTIME_JSON_BYTES: u64 = 16_384;
pub const MAX_COMPOSER_APPEND_BYTES: usize = 512;
pub const MAX_SCRUB_DEPTH: usize = 32;
pub const MAX_KEEPALIVE_FRAMES: usize = 64;

pub trait Clock: Send + Sync {
    fn now_instant(&self) -> Instant;
    fn now_epoch_ms(&self) -> u64;
    fn sleep(&self, d: Duration);
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_instant(&self) -> Instant {
        Instant::now()
    }

    fn now_epoch_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeMetaV1 {
    pub bridge_id: String,
    pub protocol_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeErrorPayloadV1 {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeRequestFrameV1 {
    pub id: String,
    pub auth_token: String,
    pub method: String,
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeResponseFrameV1 {
    pub id: Option<String>,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<BridgeErrorPayloadV1>,
    #[serde(rename = "_meta")]
    pub meta: BridgeMetaV1,
}

impl BridgeResponseFrameV1 {
    pub fn ok(id: Option<String>, bridge_id: String, result: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
            meta: BridgeMetaV1 {
                bridge_id,
                protocol_version: PROTOCOL_VERSION,
            },
        }
    }

    pub fn err(
        id: Option<String>,
        bridge_id: String,
        code: &str,
        upstream_code: Option<String>,
    ) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(BridgeErrorPayloadV1 {
                code: code.to_string(),
                message: sanitized_error_message(code).to_string(),
                upstream_code,
            }),
            meta: BridgeMetaV1 {
                bridge_id,
                protocol_version: PROTOCOL_VERSION,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeRuntimeMetadataV1 {
    pub protocol_version: u32,
    pub bridge_id: String,
    pub pid: u32,
    pub socket_path: String,
    pub auth_token: String,
    pub started_at_ms: u64,
    pub allow_mutating_rpc: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcAllowlistV1 {
    pub allow_mutating_rpc: bool,
    pub read_only_methods: Vec<String>,
    pub mutating_methods: Vec<String>,
    pub denied_prefixes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcCallResultV1 {
    pub method: String,
    pub access_class: String,
    pub data: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTopologyV1 {
    pub profile_id: String,
    pub revision: u64,
    pub source_kind: String,
    pub execution_host_id: String,
    pub active_worktree_id: Option<String>,
    pub active_group_id: Option<String>,
    pub layout_kind: String,
    pub group_count: usize,
    pub is_single_native_chat_group: bool,
    pub active_tab: Option<ActiveTabSummaryV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveTabSummaryV1 {
    pub tab_id: String,
    pub entity_id: String,
    pub content_type: String,
    pub execution_host_id: String,
    pub view_mode: Option<String>,
    pub target_kind: String,
    pub active_leaf_id: Option<String>,
    pub pane_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposerInspectionV1 {
    pub profile_id: String,
    pub target_worktree_id: String,
    pub target_tab_id: String,
    pub draft_kind: String,
    pub utf16_len: usize,
    pub has_pills: bool,
    pub focused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatusV1 {
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_mutating_rpc: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeChannelStatusV1 {
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    pub read_only_count: usize,
    pub mutating_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionChannelStatusV1 {
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topology: Option<SessionTopologyV1>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxChannelStatusV1 {
    pub supported: bool,
    pub trusted: bool,
    pub orca_running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeStatusReportV1 {
    pub ok: bool,
    pub protocol_version: u32,
    pub daemon: DaemonStatusV1,
    pub channel_a: RuntimeChannelStatusV1,
    pub channel_b: SessionChannelStatusV1,
    pub channel_c: AxChannelStatusV1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorOutputV1 {
    pub ok: bool,
    pub binary: &'static str,
    pub version: &'static str,
    pub platform: &'static str,
    pub status: BridgeStatusReportV1,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ServeInputV1 {
    pub user_data_dir: Option<String>,
    pub state_dir: Option<String>,
    #[serde(default)]
    pub allow_mutating_rpc: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct StatusInputV1 {
    pub user_data_dir: Option<String>,
    pub state_dir: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CallInputV1 {
    pub user_data_dir: Option<String>,
    pub state_dir: Option<String>,
    pub method: String,
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub direct_read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeCallOutputV1 {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<BridgeErrorPayloadV1>,
}

pub fn sanitized_error_message(code: &str) -> &'static str {
    match code {
        "invalid_input" => "Invalid bridge request payload.",
        "invalid_method" => "Invalid bridge or RPC method name.",
        "invalid_params" => "Invalid request parameters.",
        "forbidden_method" => "Requested method is forbidden by host-bridge security policy.",
        "forbidden_params" => "Requested parameters are forbidden by host-bridge security policy.",
        "method_not_allowlisted" => "Requested RPC method is not in the host-bridge allowlist.",
        "mutating_disabled" => "Mutating bridge methods are disabled by policy.",
        "unauthorized" => "Bridge authentication failed.",
        "bridge_unavailable" => "Host Bridge daemon is unavailable.",
        "bridge_busy" => "Host Bridge is busy with another composer write; retry shortly.",
        "bridge_transport_unconfirmed" => {
            "Bridge write was dispatched but confirmation was lost; verify state before retrying."
        }
        "daemon_already_running" => "Another Host Bridge daemon already holds the state lock.",
        "request_too_large" => "Bridge frame exceeds maximum allowed byte size.",
        "runtime_unavailable" => "Orca Desktop local runtime socket is unavailable.",
        "rpc_transport_unconfirmed" => {
            "Upstream mutating RPC was dispatched but confirmation was lost; verify state before retrying."
        }
        "rpc_upstream_error" => "Orca Desktop runtime returned an error.",
        "invalid_profile" => "Orca profile index configuration is invalid.",
        "session_state_unavailable" => "Could not read Orca workspace session state.",
        "remote_workspace_unsupported" => {
            "Composer operations are only supported for local Orca workspaces."
        }
        "no_focused_workspace" => "No focused local workspace found in Orca.",
        "no_active_chat" => "Focus a local Orca chat tab before inspecting or appending.",
        "terminal_layout_unavailable" => {
            "Could not determine the active terminal chat pane layout."
        }
        "target_changed" => "Active profile or chat target changed before completion; retry.",
        "ax_permission_denied" => "macOS Accessibility permission is required.",
        "ambiguous_orca_window" => {
            "Multiple Orca windows are open; focus the target window and retry."
        }
        "ambiguous_chat_composer" => {
            "Multiple chat composers are visible; click the target composer and retry."
        }
        "chat_composer_not_found" => "Could not locate an active Orca chat composer.",
        "ax_read_failed" => "Could not safely read the current chat draft.",
        "rich_draft_preserve_guard" => {
            "Focus the end of the rich chat draft with no text selected, then retry."
        }
        "write_unconfirmed" => {
            "Could not confirm text append; inspect the composer before retrying."
        }
        "orca_not_running" => "No visible Orca Desktop window was found.",
        "unsupported_platform" => "Accessibility composer channel is only supported on macOS.",
        _ => "Host Bridge operation failed.",
    }
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.is_empty() || a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
