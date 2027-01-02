//! Internal Unix-socket NDJSON transport for `orcad` runtime RPC calls.
//!
//! Shared by `runtime_rpc` (external allowlisted bridge) and `relay_tail`
//! (internal read-only `agentSession.history` and controlled session jump).
//! Never widens external `RPC_POLICY_TABLE`.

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

use serde_json::{Value, json};

#[cfg(unix)]
use crate::paths::{current_euid, is_clean_absolute_path};
use crate::protocol::Clock;
#[cfg(unix)]
use crate::protocol::{MAX_BRIDGE_FRAME_BYTES, MAX_KEEPALIVE_FRAMES, MAX_RUNTIME_JSON_BYTES};
use crate::runtime_rpc::{RuntimeRpcCallError, sanitize_upstream_error_code};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSocketInfo {
    pub runtime_id: String,
    pub auth_token: String,
    pub endpoint: PathBuf,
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

#[cfg(unix)]
pub(crate) fn read_bounded_line(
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
pub(crate) fn read_runtime_rpc_response(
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

/// Internal crate-only direct single-frame RPC sender for `workflow-relay-probe`.
/// Always re-reads `orca-runtime.json` to survive host restarts, skips `_keepalive`
/// frames, enforces the 1 MiB frame bound, and verifies response `id` & `runtimeId`.
pub(crate) fn send_direct_runtime_rpc(
    user_data_dir: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
    clock: &dyn Clock,
) -> Result<Value, RuntimeRpcCallError> {
    send_runtime_rpc_raw(user_data_dir, method, params, false, timeout, clock)
}

pub(crate) fn send_runtime_rpc_raw(
    user_data_dir: &Path,
    method: &str,
    params: Value,
    is_mutating: bool,
    timeout: Duration,
    clock: &dyn Clock,
) -> Result<Value, RuntimeRpcCallError> {
    #[cfg(not(unix))]
    {
        let _ = (user_data_dir, method, params, is_mutating, timeout, clock);
        Err(RuntimeRpcCallError {
            code: "runtime_unavailable",
            upstream_code: None,
        })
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
            "params": params,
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

        let post_write_err = || RuntimeRpcCallError {
            code: if is_mutating {
                "rpc_transport_unconfirmed"
            } else {
                "runtime_unavailable"
            },
            upstream_code: None,
        };

        if stream.write_all(&payload).is_err() || stream.flush().is_err() {
            return Err(post_write_err());
        }
        let resp =
            read_runtime_rpc_response(&mut reader, &req_id, &info.runtime_id, deadline, clock)
                .map_err(|()| post_write_err())?;

        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(resp.get("result").cloned().unwrap_or(Value::Null))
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
