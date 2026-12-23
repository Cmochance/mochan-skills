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
use std::path::{Component, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::chat_target::{
    ResolvedTarget, resolve_active_profile_db, resolve_active_target_from_db,
    resolve_orca_user_data_dir, validate_issue_identifier, verify_target_unchanged,
};
use crate::subprocess::{Clock, SubprocessRunner, resolve_orca_cli};

const TOTAL_TERMINAL_BUDGET: Duration = Duration::from_millis(3500);
#[cfg(unix)]
const MAX_RPC_FRAME_BYTES: usize = 1_048_576;
#[cfg(unix)]
const MAX_RUNTIME_JSON_BYTES: u64 = 65_536;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AddToChatInputV1 {
    pub identifier: String,
    pub orca_bin: Option<String>,
    pub user_data_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddToChatOutputV1 {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

pub fn sanitized_chat_error_message(code: &str) -> &'static str {
    match code {
        "invalid_input" => "Invalid add-to-chat request.",
        "invalid_identifier" => "Invalid Linear issue identifier.",
        "invalid_profile" => "Orca profile configuration is invalid.",
        "session_state_unavailable" => "Could not read the active Orca workspace session.",
        "remote_workspace_unsupported" => {
            "Add to Chat is only supported for local Orca workspaces."
        }
        "no_focused_workspace" => "No focused local workspace found in Orca.",
        "no_active_chat" => "Focus a local Orca chat or terminal tab before using Add to Chat.",
        "terminal_layout_unavailable" => "Could not determine the active terminal pane layout.",
        "target_changed" => "Active chat or terminal changed before insertion; try again.",
        "terminal_not_found" => "Active local terminal could not be found.",
        "terminal_not_writable" => "Active terminal rejected text input.",
        "write_unconfirmed" => "Could not confirm text insertion; check the input before retrying.",
        "ax_permission_denied" => "macOS Accessibility permission is required for Add to Chat.",
        "ambiguous_orca_window" => {
            "Multiple Orca windows are open; focus the target window and try again."
        }
        "ambiguous_chat_composer" => {
            "Multiple chat inputs are visible; click the target chat input and try again."
        }
        "chat_composer_not_found" => "Could not locate the active Orca chat input.",
        "ax_read_failed" => "Could not safely read the current chat draft.",
        "rich_draft_preserve_guard" => {
            "Focus the end of the chat draft with mentions or attachments, then retry."
        }
        "orca_not_running" => "Orca Desktop window was not found.",
        "unsupported_platform" => "Add to Chat for native chat is only supported on macOS.",
        _ => "Could not insert issue identifier into chat input.",
    }
}

pub trait NativeChatInjector: Send + Sync {
    fn inject_native_chat(
        &self,
        profile_db: &Path,
        target: &ResolvedTarget,
        expected_pid: Option<i32>,
        identifier: &str,
        clock: &dyn Clock,
    ) -> Result<(), &'static str>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedPlatformChatInjector;

impl NativeChatInjector for UnsupportedPlatformChatInjector {
    fn inject_native_chat(
        &self,
        _profile_db: &Path,
        _target: &ResolvedTarget,
        _expected_pid: Option<i32>,
        _identifier: &str,
        _clock: &dyn Clock,
    ) -> Result<(), &'static str> {
        Err("unsupported_platform")
    }
}

#[cfg(unix)]
struct RuntimeSocketInfo {
    runtime_id: String,
    auth_token: String,
    endpoint: PathBuf,
}

#[cfg(unix)]
fn is_owner_private(meta: &fs::Metadata) -> bool {
    // SAFETY: `geteuid` is an always-safe POSIX syscall with no preconditions.
    let euid = unsafe { libc::geteuid() };
    meta.uid() == euid && (meta.mode() & 0o077) == 0
}

#[cfg(unix)]
fn read_runtime_json(user_data_dir: &Path) -> Option<Value> {
    let path = user_data_dir.join("orca-runtime.json");
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() > MAX_RUNTIME_JSON_BYTES
        || !is_owner_private(&meta)
    {
        return None;
    }
    let raw = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&raw).ok()
}

#[cfg(unix)]
fn load_runtime_info(user_data_dir: &Path) -> Option<RuntimeSocketInfo> {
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
    if !endpoint.is_absolute()
        || endpoint
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    let parent = endpoint.parent()?;
    let pmeta = fs::symlink_metadata(parent).ok()?;
    if pmeta.file_type().is_symlink() || !pmeta.is_dir() || !is_owner_private(&pmeta) {
        return None;
    }
    let emeta = fs::symlink_metadata(&endpoint).ok()?;
    // SAFETY: `geteuid` is an always-safe POSIX syscall with no preconditions.
    let euid = unsafe { libc::geteuid() };
    if emeta.file_type().is_symlink()
        || !emeta.file_type().is_socket()
        || emeta.uid() != euid
        || (emeta.mode() & 0o022) != 0
    {
        return None;
    }
    Some(RuntimeSocketInfo {
        runtime_id,
        auth_token,
        endpoint,
    })
}

fn read_expected_pid(user_data_dir: &Path) -> Option<i32> {
    #[cfg(unix)]
    {
        read_runtime_json(user_data_dir)?
            .get("pid")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .filter(|&p| p > 0)
    }
    #[cfg(not(unix))]
    {
        let _ = user_data_dir;
        None
    }
}

#[cfg(unix)]
enum SocketPhaseOutcome {
    SentOk,
    TerminalError(&'static str),
    UnavailableBeforeWrite,
}

#[cfg(unix)]
fn read_rpc_frame(
    reader: &mut BufReader<UnixStream>,
    expected_id: &str,
    expected_runtime_id: &str,
    deadline: std::time::Instant,
    clock: &dyn Clock,
) -> Result<Value, ()> {
    loop {
        let now = clock.now_instant();
        if now >= deadline {
            return Err(());
        }
        let rem = deadline.saturating_duration_since(now);
        let _ = reader.get_ref().set_read_timeout(Some(rem));

        let mut buf = Vec::new();
        loop {
            let chunk = reader.fill_buf().map_err(|_| ())?;
            if chunk.is_empty() {
                return Err(());
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                if buf.len() + pos > MAX_RPC_FRAME_BYTES {
                    return Err(());
                }
                buf.extend_from_slice(&chunk[..pos]);
                reader.consume(pos + 1);
                break;
            }
            let take = chunk.len();
            if buf.len() + take > MAX_RPC_FRAME_BYTES {
                return Err(());
            }
            buf.extend_from_slice(chunk);
            reader.consume(take);
        }

        let val: Value = serde_json::from_slice(&buf).map_err(|_| ())?;
        if val.get("_keepalive").and_then(Value::as_bool) == Some(true) {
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

#[cfg(unix)]
fn try_send_via_socket(
    user_data_dir: &Path,
    profile_db: &Path,
    target: &ResolvedTarget,
    identifier: &str,
    deadline: std::time::Instant,
    clock: &dyn Clock,
) -> SocketPhaseOutcome {
    let ResolvedTarget::PlainTerminal {
        worktree_id,
        entity_id,
        active_leaf_id,
        pane_key,
        ..
    } = target
    else {
        return SocketPhaseOutcome::TerminalError("no_active_chat");
    };

    let Some(info) = load_runtime_info(user_data_dir) else {
        return SocketPhaseOutcome::UnavailableBeforeWrite;
    };
    let Ok(mut stream) = UnixStream::connect(&info.endpoint) else {
        return SocketPhaseOutcome::UnavailableBeforeWrite;
    };
    let Ok(read_clone) = stream.try_clone() else {
        return SocketPhaseOutcome::UnavailableBeforeWrite;
    };
    let mut reader = BufReader::new(read_clone);

    let send_frame = |s: &mut UnixStream, frame: &Value| -> Result<(), ()> {
        let now = clock.now_instant();
        if now >= deadline {
            return Err(());
        }
        let _ = s.set_write_timeout(Some(deadline.saturating_duration_since(now)));
        let mut bytes = serde_json::to_vec(frame).map_err(|_| ())?;
        bytes.push(b'\n');
        s.write_all(&bytes).map_err(|_| ())?;
        s.flush().map_err(|_| ())
    };

    // Phase 1, Frame 1: terminal.resolvePane (read-only)
    let f1 = json!({
        "id": "resolve-pane-1",
        "authToken": info.auth_token,
        "method": "terminal.resolvePane",
        "params": {
            "paneKey": pane_key,
            "worktreeId": worktree_id,
        }
    });
    if send_frame(&mut stream, &f1).is_err() {
        return SocketPhaseOutcome::UnavailableBeforeWrite;
    }
    let Ok(r1) = read_rpc_frame(
        &mut reader,
        "resolve-pane-1",
        &info.runtime_id,
        deadline,
        clock,
    ) else {
        return SocketPhaseOutcome::UnavailableBeforeWrite;
    };
    if r1.get("ok").and_then(Value::as_bool) != Some(true) {
        let err_code = r1
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .or_else(|| r1.get("code").and_then(Value::as_str));
        if err_code == Some("terminal_not_found") {
            return SocketPhaseOutcome::TerminalError("terminal_not_found");
        }
        return SocketPhaseOutcome::TerminalError("terminal_not_found");
    }
    let Some(term) = r1.get("result").and_then(|r| r.get("terminal")) else {
        return SocketPhaseOutcome::TerminalError("terminal_not_found");
    };
    let connected = term.get("connected").and_then(Value::as_bool) == Some(true);
    let tab_ok = term.get("tabId").and_then(Value::as_str) == Some(entity_id.as_str());
    let leaf_ok = term.get("leafId").and_then(Value::as_str) == Some(active_leaf_id.as_str());
    let host_ok = term
        .get("executionHostId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .is_none_or(|h| h == "local");
    let Some(handle) = term
        .get("handle")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
    else {
        return SocketPhaseOutcome::TerminalError("terminal_not_found");
    };
    if !connected || !tab_ok || !leaf_ok || !host_ok {
        return SocketPhaseOutcome::TerminalError("target_changed");
    }

    // Phase 1, Frame 2: terminal.resolveActive (read-only)
    let f2 = json!({
        "id": "resolve-active-2",
        "authToken": info.auth_token,
        "method": "terminal.resolveActive",
        "params": {
            "worktree": format!("id:{worktree_id}"),
        }
    });
    if send_frame(&mut stream, &f2).is_err() {
        return SocketPhaseOutcome::TerminalError("terminal_not_found");
    }
    let Ok(r2) = read_rpc_frame(
        &mut reader,
        "resolve-active-2",
        &info.runtime_id,
        deadline,
        clock,
    ) else {
        return SocketPhaseOutcome::TerminalError("terminal_not_found");
    };
    let active_handle_ok = r2.get("ok").and_then(Value::as_bool) == Some(true)
        && r2
            .get("result")
            .and_then(|r| r.get("handle"))
            .and_then(Value::as_str)
            == Some(handle.as_str());
    if !active_handle_ok {
        return SocketPhaseOutcome::TerminalError("target_changed");
    }

    // Phase 2: pre-write verify + single latched write_dispatched send-3
    if let Err(code) = verify_target_unchanged(profile_db, target) {
        return SocketPhaseOutcome::TerminalError(code);
    }

    let f3 = json!({
        "id": "send-3",
        "authToken": info.auth_token,
        "method": "terminal.send",
        "params": {
            "terminal": handle,
            "text": format!("{identifier} "),
            "enter": false,
            "interrupt": false,
            "client": {
                "id": "linear-issues-probe",
                "type": "desktop"
            }
        }
    });

    // Latch BEFORE write_all: once dispatched, NEVER retry or fall back to CLI.
    let write_dispatched = true;
    if send_frame(&mut stream, &f3).is_err() {
        debug_assert!(write_dispatched);
        return SocketPhaseOutcome::TerminalError("write_unconfirmed");
    }
    let Ok(r3) = read_rpc_frame(&mut reader, "send-3", &info.runtime_id, deadline, clock) else {
        debug_assert!(write_dispatched);
        return SocketPhaseOutcome::TerminalError("write_unconfirmed");
    };
    let accepted = r3.get("ok").and_then(Value::as_bool) == Some(true)
        && r3
            .get("result")
            .and_then(|r| r.get("send"))
            .and_then(|s| s.get("accepted"))
            .and_then(Value::as_bool)
            == Some(true);
    if accepted {
        SocketPhaseOutcome::SentOk
    } else {
        SocketPhaseOutcome::TerminalError("terminal_not_writable")
    }
}

fn send_via_cli_fallback(
    profile_db: &Path,
    target: &ResolvedTarget,
    identifier: &str,
    orca_bin: Option<&str>,
    runner: &dyn SubprocessRunner,
    deadline: std::time::Instant,
    clock: &dyn Clock,
) -> Result<(), &'static str> {
    let ResolvedTarget::PlainTerminal {
        worktree_id,
        entity_id,
        active_leaf_id,
        ..
    } = target
    else {
        return Err("no_active_chat");
    };

    let orca_cmd = resolve_orca_cli(orca_bin);
    let wk_selector = format!("id:{worktree_id}");
    let rem1 = deadline.saturating_duration_since(clock.now_instant());
    if rem1 < Duration::from_millis(250) {
        return Err("terminal_not_found");
    }
    let list_out = runner
        .run(
            &orca_cmd,
            &[
                "terminal",
                "list",
                "--environment",
                "local",
                "--worktree",
                &wk_selector,
                "--include-visual-layouts",
                "--json",
            ],
            &[],
            None,
            rem1,
        )
        .map_err(|_| "terminal_not_found")?;
    if list_out.status_code != Some(0) {
        return Err("terminal_not_found");
    }
    let parsed: Value =
        serde_json::from_slice(&list_out.stdout).map_err(|_| "terminal_not_found")?;
    let terms = parsed
        .get("result")
        .and_then(|r| r.get("terminals"))
        .or_else(|| parsed.get("terminals"))
        .and_then(Value::as_array)
        .ok_or("terminal_not_found")?;
    let handle = terms
        .iter()
        .find(|t| {
            t.get("tabId").and_then(Value::as_str) == Some(entity_id.as_str())
                && t.get("leafId").and_then(Value::as_str) == Some(active_leaf_id.as_str())
                && t.get("isActive").and_then(Value::as_bool) == Some(true)
        })
        .and_then(|t| t.get("handle"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("terminal_not_found")?
        .to_string();

    verify_target_unchanged(profile_db, target)?;

    let rem2 = deadline.saturating_duration_since(clock.now_instant());
    if rem2 < Duration::from_millis(250) {
        return Err("write_unconfirmed");
    }
    let text = format!("{identifier} ");
    let send_out = runner
        .run(
            &orca_cmd,
            &[
                "terminal",
                "send",
                "--environment",
                "local",
                "--terminal",
                &handle,
                "--text",
                &text,
                "--json",
            ],
            &[],
            None,
            rem2,
        )
        .map_err(|_| "write_unconfirmed")?;
    let Ok(resp) = serde_json::from_slice::<Value>(&send_out.stdout) else {
        return Err("write_unconfirmed");
    };
    if send_out.status_code == Some(0) && resp.get("ok").and_then(Value::as_bool) == Some(true) {
        let rejected = resp
            .get("result")
            .and_then(|r| r.get("send"))
            .and_then(|s| s.get("accepted"))
            .and_then(Value::as_bool)
            == Some(false);
        if rejected {
            Err("terminal_not_writable")
        } else {
            Ok(())
        }
    } else if resp.get("ok").and_then(Value::as_bool) == Some(false) {
        Err("terminal_not_writable")
    } else {
        Err("write_unconfirmed")
    }
}

pub fn send_to_bound_terminal(
    user_data_dir: &Path,
    profile_db: &Path,
    target: &ResolvedTarget,
    identifier: &str,
    orca_bin: Option<&str>,
    runner: &dyn SubprocessRunner,
    clock: &dyn Clock,
) -> Result<(), &'static str> {
    let deadline = clock.now_instant() + TOTAL_TERMINAL_BUDGET;
    #[cfg(unix)]
    {
        match try_send_via_socket(
            user_data_dir,
            profile_db,
            target,
            identifier,
            deadline,
            clock,
        ) {
            SocketPhaseOutcome::SentOk => return Ok(()),
            SocketPhaseOutcome::TerminalError(code) => return Err(code),
            SocketPhaseOutcome::UnavailableBeforeWrite => {}
        }
    }
    #[cfg(not(unix))]
    let _ = user_data_dir;

    send_via_cli_fallback(
        profile_db, target, identifier, orca_bin, runner, deadline, clock,
    )
}

fn err_output(code: &'static str) -> AddToChatOutputV1 {
    AddToChatOutputV1 {
        ok: false,
        target_kind: None,
        diagnostic_code: Some(code.to_string()),
        message: Some(sanitized_chat_error_message(code).to_string()),
    }
}

pub fn execute_add_to_chat(
    input: &AddToChatInputV1,
    home: &Path,
    runner: &dyn SubprocessRunner,
    clock: &dyn Clock,
    chat_injector: &dyn NativeChatInjector,
) -> AddToChatOutputV1 {
    let identifier = match validate_issue_identifier(&input.identifier) {
        Ok(id) => id,
        Err(code) => return err_output(code),
    };
    let user_data_dir = match resolve_orca_user_data_dir(input.user_data_dir.as_deref(), home) {
        Ok(dir) => dir,
        Err(code) => return err_output(code),
    };
    let profile_db = match resolve_active_profile_db(&user_data_dir) {
        Ok(db) => db,
        Err(code) => return err_output(code),
    };
    let target = match resolve_active_target_from_db(&profile_db) {
        Ok(t) => t,
        Err(code) => return err_output(code),
    };

    match target {
        ResolvedTarget::NativeChat { .. } => {
            let expected_pid = read_expected_pid(&user_data_dir);
            match chat_injector.inject_native_chat(
                &profile_db,
                &target,
                expected_pid,
                &identifier,
                clock,
            ) {
                Ok(()) => AddToChatOutputV1 {
                    ok: true,
                    target_kind: Some("native_chat".to_string()),
                    diagnostic_code: None,
                    message: None,
                },
                Err(code) => err_output(code),
            }
        }
        ResolvedTarget::PlainTerminal { .. } => {
            match send_to_bound_terminal(
                &user_data_dir,
                &profile_db,
                &target,
                &identifier,
                input.orca_bin.as_deref(),
                runner,
                clock,
            ) {
                Ok(()) => AddToChatOutputV1 {
                    ok: true,
                    target_kind: Some("terminal".to_string()),
                    diagnostic_code: None,
                    message: None,
                },
                Err(code) => err_output(code),
            }
        }
    }
}
