#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

#[cfg(unix)]
use crate::paths::{current_euid, is_clean_absolute_path};
#[cfg(unix)]
use crate::protocol::{
    BridgeRequestFrameV1, BridgeResponseFrameV1, MAX_BRIDGE_FRAME_BYTES,
    MAX_BRIDGE_RUNTIME_JSON_BYTES, MAX_KEEPALIVE_FRAMES, PROTOCOL_VERSION,
};
use crate::protocol::{BridgeRuntimeMetadataV1, Clock};
use crate::runtime_rpc::{RpcAccessClass, is_denied_rpc_method, lookup_rpc_policy};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonCallError {
    UnavailableBeforeWrite,
    TransportAfterWrite { mutating: bool },
    Protocol(&'static str, Option<String>),
}

/// Fail-closed classifier: returns `true` for any mutating or unknown bridge request.
pub fn is_mutating_bridge_request(method: &str, params: Option<&Value>) -> bool {
    if method == "ax.appendToComposer" {
        return true;
    }
    if method == "rpc.call" {
        let target = params
            .and_then(Value::as_object)
            .and_then(|m| m.get("method"))
            .and_then(Value::as_str);
        return !matches!(
            target,
            Some(m) if !is_denied_rpc_method(m) && lookup_rpc_policy(m) == Ok(RpcAccessClass::ReadOnly)
        );
    }
    !matches!(
        method,
        "bridge.health"
            | "rpc.allowlist"
            | "session.activeTarget"
            | "ax.status"
            | "ax.inspectComposer"
    )
}

#[cfg(unix)]
fn is_owner_private(meta: &fs::Metadata) -> bool {
    meta.uid() == current_euid() && (meta.mode() & 0o077) == 0
}

pub fn read_bridge_runtime_metadata(
    state_dir: &Path,
) -> Result<BridgeRuntimeMetadataV1, &'static str> {
    #[cfg(not(unix))]
    {
        let _ = state_dir;
        return Err("unsupported_platform");
    }

    #[cfg(unix)]
    {
        let meta_path = state_dir.join("bridge-runtime.json");
        let meta = fs::symlink_metadata(&meta_path).map_err(|_| "bridge_unavailable")?;
        if meta.file_type().is_symlink()
            || !meta.is_file()
            || meta.len() > MAX_BRIDGE_RUNTIME_JSON_BYTES
            || !is_owner_private(&meta)
        {
            return Err("bridge_unavailable");
        }
        let raw = fs::read_to_string(&meta_path).map_err(|_| "bridge_unavailable")?;
        let parsed: BridgeRuntimeMetadataV1 =
            serde_json::from_str(&raw).map_err(|_| "bridge_unavailable")?;
        if parsed.protocol_version != PROTOCOL_VERSION
            || parsed.bridge_id.is_empty()
            || parsed.auth_token.is_empty()
        {
            return Err("bridge_unavailable");
        }
        let sock = PathBuf::from(&parsed.socket_path);
        if !is_clean_absolute_path(&sock) {
            return Err("bridge_unavailable");
        }
        let parent = sock.parent().ok_or("bridge_unavailable")?;
        let pmeta = fs::symlink_metadata(parent).map_err(|_| "bridge_unavailable")?;
        if pmeta.file_type().is_symlink() || !pmeta.is_dir() || !is_owner_private(&pmeta) {
            return Err("bridge_unavailable");
        }
        let smeta = fs::symlink_metadata(&sock).map_err(|_| "bridge_unavailable")?;
        if smeta.file_type().is_symlink()
            || !smeta.file_type().is_socket()
            || !is_owner_private(&smeta)
        {
            return Err("bridge_unavailable");
        }
        Ok(parsed)
    }
}

#[cfg(unix)]
fn read_bridge_line(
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

fn known_error_code(raw: &str) -> &'static str {
    match raw {
        "invalid_input" => "invalid_input",
        "invalid_method" => "invalid_method",
        "invalid_params" => "invalid_params",
        "forbidden_method" => "forbidden_method",
        "forbidden_params" => "forbidden_params",
        "method_not_allowlisted" => "method_not_allowlisted",
        "mutating_disabled" => "mutating_disabled",
        "unauthorized" => "unauthorized",
        "bridge_unavailable" => "bridge_unavailable",
        "bridge_busy" => "bridge_busy",
        "bridge_transport_unconfirmed" => "bridge_transport_unconfirmed",
        "daemon_already_running" => "daemon_already_running",
        "request_too_large" => "request_too_large",
        "runtime_unavailable" => "runtime_unavailable",
        "rpc_transport_unconfirmed" => "rpc_transport_unconfirmed",
        "rpc_upstream_error" => "rpc_upstream_error",
        "invalid_profile" => "invalid_profile",
        "session_state_unavailable" => "session_state_unavailable",
        "remote_workspace_unsupported" => "remote_workspace_unsupported",
        "no_focused_workspace" => "no_focused_workspace",
        "no_active_chat" => "no_active_chat",
        "terminal_layout_unavailable" => "terminal_layout_unavailable",
        "target_changed" => "target_changed",
        "ax_permission_denied" => "ax_permission_denied",
        "ambiguous_orca_window" => "ambiguous_orca_window",
        "ambiguous_chat_composer" => "ambiguous_chat_composer",
        "chat_composer_not_found" => "chat_composer_not_found",
        "ax_read_failed" => "ax_read_failed",
        "rich_draft_preserve_guard" => "rich_draft_preserve_guard",
        "write_unconfirmed" => "write_unconfirmed",
        "orca_not_running" => "orca_not_running",
        "unsupported_platform" => "unsupported_platform",
        _ => "bridge_unavailable",
    }
}

pub fn call_daemon(
    state_dir: &Path,
    method: &str,
    params: Option<Value>,
    timeout: Duration,
    is_mutating: bool,
    clock: &dyn Clock,
) -> Result<Value, DaemonCallError> {
    #[cfg(not(unix))]
    {
        let _ = (state_dir, method, params, timeout, is_mutating, clock);
        return Err(DaemonCallError::UnavailableBeforeWrite);
    }

    #[cfg(unix)]
    {
        static CLI_SEQ: AtomicU64 = AtomicU64::new(1);
        let meta = read_bridge_runtime_metadata(state_dir)
            .map_err(|_| DaemonCallError::UnavailableBeforeWrite)?;
        let mut stream = UnixStream::connect(&meta.socket_path)
            .map_err(|_| DaemonCallError::UnavailableBeforeWrite)?;
        let read_clone = stream
            .try_clone()
            .map_err(|_| DaemonCallError::UnavailableBeforeWrite)?;
        let mut reader = BufReader::new(read_clone);

        let req_id = format!("hb-cli-{}", CLI_SEQ.fetch_add(1, Ordering::Relaxed));
        let frame = BridgeRequestFrameV1 {
            id: req_id.clone(),
            auth_token: meta.auth_token,
            method: method.to_string(),
            params,
            timeout_ms: Some(u64::try_from(timeout.as_millis()).unwrap_or(5_000)),
        };
        let mut payload = serde_json::to_vec(&frame)
            .map_err(|_| DaemonCallError::Protocol("invalid_input", None))?;
        payload.push(b'\n');
        if payload.len() > MAX_BRIDGE_FRAME_BYTES {
            return Err(DaemonCallError::Protocol("request_too_large", None));
        }

        let deadline = clock.now_instant() + timeout;
        let now = clock.now_instant();
        if now >= deadline {
            return Err(DaemonCallError::UnavailableBeforeWrite);
        }
        let _ = stream.set_write_timeout(Some(deadline.saturating_duration_since(now)));

        // Latch BEFORE write_all: once dispatched, never retry or fall back.
        let write_dispatched = true;
        let post_write = || {
            debug_assert!(write_dispatched);
            DaemonCallError::TransportAfterWrite {
                mutating: is_mutating,
            }
        };

        if stream.write_all(&payload).is_err() || stream.flush().is_err() {
            return Err(post_write());
        }

        let mut keepalives = 0usize;
        let resp: BridgeResponseFrameV1 = loop {
            let line = read_bridge_line(&mut reader, deadline, clock).map_err(|()| post_write())?;
            if let Ok(raw_val) = serde_json::from_slice::<Value>(&line)
                && raw_val.get("_keepalive").and_then(Value::as_bool) == Some(true)
            {
                keepalives += 1;
                if keepalives > MAX_KEEPALIVE_FRAMES {
                    return Err(post_write());
                }
                continue;
            }
            let parsed: BridgeResponseFrameV1 =
                serde_json::from_slice(&line).map_err(|_| post_write())?;
            break parsed;
        };

        if resp.id.as_deref() != Some(req_id.as_str())
            || resp.meta.bridge_id != meta.bridge_id
            || resp.meta.protocol_version != PROTOCOL_VERSION
        {
            return Err(post_write());
        }

        if resp.ok {
            Ok(resp.result.unwrap_or(Value::Null))
        } else {
            let err = resp.error.as_ref();
            let code = err
                .map(|e| known_error_code(&e.code))
                .unwrap_or("bridge_unavailable");
            let upstream = err.and_then(|e| e.upstream_code.clone());
            Err(DaemonCallError::Protocol(code, upstream))
        }
    }
}
