//! Strict CLI argument parser (zero unknown-flag echo) and deadline inheritance for `orca-bot-relay`.

use crate::fs_guard::{current_euid, fstat_fd, last_errno, validate_clean_abs_path};
use crate::relay_model::MAX_RELAY_BODY_BYTES;
use crate::relay_ops::{
    ChatTarget, ClearReq, DispatchReq, GcReq, RelayOpError, ResolveOutcome, ResolvePendingReq,
    StatusReq, TerminalReq,
};
use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const DEFAULT_RELAY_TIMEOUT_MS: u64 = 15_000;
pub const MIN_RELAY_TIMEOUT_MS: u64 = 2_000;
pub const MAX_RELAY_TIMEOUT_MS: u64 = 120_000;

#[derive(Debug, Clone)]
pub enum RelayCommand {
    Dispatch(Box<DispatchReq>),
    Complete(TerminalReq),
    Pause(TerminalReq),
    ResolvePending(ResolvePendingReq),
    Clear(ClearReq),
    Status(StatusReq),
    Gc(GcReq),
}

#[derive(Debug, Clone)]
pub struct RelayCliArgs {
    pub command: RelayCommand,
    pub state_dir: Option<PathBuf>,
    pub orca_bin: Option<String>,
    pub timeout_ms: u64,
    pub json: bool,
}

fn read_body_file_bounded(path: &Path) -> Result<String, RelayOpError> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| RelayOpError::new(2, "invalid_body_file", "invalid --body-file path"))?;
    let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW;
    // SAFETY: `cpath` is NUL-terminated.
    let raw_fd = unsafe { libc::open(cpath.as_ptr(), flags) };
    if raw_fd < 0 {
        if last_errno() == libc::ELOOP {
            return Err(RelayOpError::new(
                2,
                "body_file_symlink",
                "--body-file must not be a symlink",
            ));
        }
        return Err(RelayOpError::new(
            2,
            "body_file_open_failed",
            "cannot open --body-file",
        ));
    }
    // SAFETY: `raw_fd >= 0` is an owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let st = fstat_fd(owned.as_raw_fd())
        .map_err(|_| RelayOpError::new(2, "body_file_stat_failed", "cannot stat --body-file"))?;
    if st.st_uid != current_euid() {
        return Err(RelayOpError::new(
            2,
            "body_file_owner_mismatch",
            "--body-file owner does not match current user",
        ));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(RelayOpError::new(
            2,
            "body_file_not_regular",
            "--body-file must be a regular file",
        ));
    }
    if st.st_size < 0 || (st.st_size as usize) > MAX_RELAY_BODY_BYTES {
        return Err(RelayOpError::new(
            2,
            "body_file_too_large",
            "--body-file exceeds 256 KiB limit",
        ));
    }
    let mut buf = Vec::with_capacity((st.st_size as usize).min(65_536));
    (&mut File::from(owned))
        .take((MAX_RELAY_BODY_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| RelayOpError::new(2, "body_file_read_failed", "failed reading --body-file"))?;
    if buf.len() > MAX_RELAY_BODY_BYTES {
        return Err(RelayOpError::new(
            2,
            "body_file_too_large",
            "--body-file exceeds 256 KiB limit",
        ));
    }
    String::from_utf8(buf)
        .map_err(|_| RelayOpError::new(2, "body_file_invalid_utf8", "--body-file must be UTF-8"))
}

fn once(already: bool, flag: &str) -> Result<(), RelayOpError> {
    if already {
        Err(RelayOpError::new(
            2,
            "duplicate_flag",
            format!("duplicate flag {flag}"),
        ))
    } else {
        Ok(())
    }
}

fn next_val(args: &[String], i: &mut usize, flag: &str) -> Result<String, RelayOpError> {
    *i += 1;
    let v = args.get(*i).cloned().ok_or_else(|| {
        RelayOpError::new(2, "missing_flag_value", format!("missing value for {flag}"))
    })?;
    if v.is_empty() || (v.starts_with("--") && !matches!(flag, "--body" | "--subject" | "--reason"))
    {
        return Err(RelayOpError::new(
            2,
            "invalid_flag_value",
            format!("invalid value for {flag}"),
        ));
    }
    Ok(v)
}

#[allow(clippy::too_many_lines)]
pub fn parse_relay_cli_args(args: &[String]) -> Result<RelayCliArgs, RelayOpError> {
    let sub = args.first().map(String::as_str).ok_or_else(|| {
        RelayOpError::new(
            2,
            "missing_subcommand",
            "expected dispatch|complete|pause|resolve-pending|clear|status|gc",
        )
    })?;
    if !matches!(
        sub,
        "dispatch" | "complete" | "pause" | "resolve-pending" | "clear" | "status" | "gc"
    ) {
        return Err(RelayOpError::new(
            2,
            "unknown_subcommand",
            "expected dispatch|complete|pause|resolve-pending|clear|status|gc",
        ));
    }

    let (mut relay_id, mut to_bot, mut subject, mut body, mut body_file) =
        (None, None, None, None, None);
    let (mut issue, mut root_session, mut chat_raw, mut from_role, mut from_chat) =
        (None, None, None, None, None);
    let (mut expected_hop, mut expected_inst, mut project, mut reason, mut outcome_raw) =
        (None, None, None, None, None);
    let (mut agent, mut model, mut effort, mut ttl_secs) = (None, None, None, None);
    let (mut state_dir, mut orca_bin, mut timeout_ms) = (None, None, None);
    let (mut silent, mut purge, mut force, mut active_only, mut dry_run, mut json) =
        (false, false, false, false, false, false);

    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--relay-id" => {
                once(relay_id.is_some(), "--relay-id")?;
                relay_id = Some(next_val(args, &mut i, "--relay-id")?);
            }
            "--to-bot" => {
                once(to_bot.is_some(), "--to-bot")?;
                to_bot = Some(next_val(args, &mut i, "--to-bot")?);
            }
            "--subject" => {
                once(subject.is_some(), "--subject")?;
                subject = Some(next_val(args, &mut i, "--subject")?);
            }
            "--body" => {
                once(body.is_some(), "--body")?;
                body = Some(next_val(args, &mut i, "--body")?);
            }
            "--body-file" => {
                once(body_file.is_some(), "--body-file")?;
                body_file = Some(PathBuf::from(next_val(args, &mut i, "--body-file")?));
            }
            "--issue" => {
                once(issue.is_some(), "--issue")?;
                issue = Some(next_val(args, &mut i, "--issue")?);
            }
            "--root-session" => {
                once(root_session.is_some(), "--root-session")?;
                root_session = Some(next_val(args, &mut i, "--root-session")?);
            }
            "--chat" => {
                once(chat_raw.is_some(), "--chat")?;
                chat_raw = Some(next_val(args, &mut i, "--chat")?);
            }
            "--from-role" => {
                once(from_role.is_some(), "--from-role")?;
                from_role = Some(next_val(args, &mut i, "--from-role")?);
            }
            "--from-chat" => {
                once(from_chat.is_some(), "--from-chat")?;
                from_chat = Some(next_val(args, &mut i, "--from-chat")?);
            }
            "--expected-hop" => {
                once(expected_hop.is_some(), "--expected-hop")?;
                let v = next_val(args, &mut i, "--expected-hop")?
                    .parse::<u32>()
                    .map_err(|_| {
                        RelayOpError::new(2, "invalid_expected_hop", "invalid --expected-hop")
                    })?;
                if v == 0 {
                    return Err(RelayOpError::new(
                        2,
                        "invalid_expected_hop",
                        "--expected-hop must be >= 1",
                    ));
                }
                expected_hop = Some(v);
            }
            "--expected-inst" => {
                once(expected_inst.is_some(), "--expected-inst")?;
                expected_inst = Some(next_val(args, &mut i, "--expected-inst")?);
            }
            "--project" => {
                once(project.is_some(), "--project")?;
                project = Some(next_val(args, &mut i, "--project")?);
            }
            "--reason" => {
                once(reason.is_some(), "--reason")?;
                reason = Some(next_val(args, &mut i, "--reason")?);
            }
            "--outcome" => {
                once(outcome_raw.is_some(), "--outcome")?;
                outcome_raw = Some(next_val(args, &mut i, "--outcome")?);
            }
            "--agent" => {
                once(agent.is_some(), "--agent")?;
                agent = Some(next_val(args, &mut i, "--agent")?);
            }
            "--model" => {
                once(model.is_some(), "--model")?;
                model = Some(next_val(args, &mut i, "--model")?);
            }
            "--effort" => {
                once(effort.is_some(), "--effort")?;
                effort = Some(next_val(args, &mut i, "--effort")?);
            }
            "--ttl-secs" => {
                once(ttl_secs.is_some(), "--ttl-secs")?;
                ttl_secs = Some(
                    next_val(args, &mut i, "--ttl-secs")?
                        .parse::<u64>()
                        .map_err(|_| {
                            RelayOpError::new(2, "invalid_ttl_secs", "invalid --ttl-secs")
                        })?,
                );
            }
            "--timeout-ms" => {
                once(timeout_ms.is_some(), "--timeout-ms")?;
                timeout_ms = Some(
                    next_val(args, &mut i, "--timeout-ms")?
                        .parse::<u64>()
                        .map_err(|_| {
                            RelayOpError::new(2, "invalid_timeout_ms", "invalid --timeout-ms")
                        })?,
                );
            }
            "--state-dir" => {
                once(state_dir.is_some(), "--state-dir")?;
                state_dir = Some(PathBuf::from(next_val(args, &mut i, "--state-dir")?));
            }
            "--orca-bin" => {
                once(orca_bin.is_some(), "--orca-bin")?;
                let ob = next_val(args, &mut i, "--orca-bin")?;
                validate_clean_abs_path(&ob)
                    .map_err(|_| RelayOpError::new(2, "invalid_orca_bin", "invalid --orca-bin"))?;
                orca_bin = Some(ob);
            }
            "--silent" => {
                once(silent, "--silent")?;
                silent = true;
            }
            "--purge" => {
                once(purge, "--purge")?;
                purge = true;
            }
            "--force" => {
                once(force, "--force")?;
                force = true;
            }
            "--active-only" => {
                once(active_only, "--active-only")?;
                active_only = true;
            }
            "--dry-run" => {
                once(dry_run, "--dry-run")?;
                dry_run = true;
            }
            "--json" => {
                once(json, "--json")?;
                json = true;
            }
            _ => {
                // NEVER echo unknown flag or its value!
                return Err(RelayOpError::new(
                    2,
                    "unknown_flag",
                    "unknown or unsupported CLI flag",
                ));
            }
        }
        i += 1;
    }

    let eff_timeout = timeout_ms.unwrap_or(DEFAULT_RELAY_TIMEOUT_MS);
    if !(MIN_RELAY_TIMEOUT_MS..=MAX_RELAY_TIMEOUT_MS).contains(&eff_timeout) {
        return Err(RelayOpError::new(
            2,
            "invalid_timeout_ms",
            "--timeout-ms must be within 2000..=120000",
        ));
    }

    let reject = |bad: bool| -> Result<(), RelayOpError> {
        if bad {
            Err(RelayOpError::new(
                2,
                "unsupported_flag",
                "unsupported flag for subcommand",
            ))
        } else {
            Ok(())
        }
    };

    let resolve_body =
        |b: Option<String>, bf: Option<PathBuf>| -> Result<Option<String>, RelayOpError> {
            match (b, bf) {
                (Some(_), Some(_)) => Err(RelayOpError::new(
                    2,
                    "conflicting_body_flags",
                    "pass either --body or --body-file, not both",
                )),
                (Some(text), None) => Ok(Some(text)),
                (None, Some(path)) => read_body_file_bounded(&path).map(Some),
                (None, None) => Ok(None),
            }
        };

    let command = match sub {
        "dispatch" => {
            reject(
                reason.is_some()
                    || outcome_raw.is_some()
                    || silent
                    || purge
                    || force
                    || active_only,
            )?;
            let rid = relay_id.ok_or_else(|| {
                RelayOpError::new(2, "missing_relay_id", "--relay-id is required")
            })?;
            let tb = to_bot
                .ok_or_else(|| RelayOpError::new(2, "missing_to_bot", "--to-bot is required"))?;
            let subj = subject
                .ok_or_else(|| RelayOpError::new(2, "missing_subject", "--subject is required"))?;
            let b = resolve_body(body, body_file)?.ok_or_else(|| {
                RelayOpError::new(
                    2,
                    "missing_body",
                    "either --body or --body-file is required",
                )
            })?;
            let chat = match chat_raw.as_deref() {
                None | Some("auto") => ChatTarget::Auto,
                Some("new") => ChatTarget::New,
                Some(other) => ChatTarget::Existing(other.to_string()),
            };
            RelayCommand::Dispatch(Box::new(DispatchReq {
                relay_id: rid,
                to_bot: tb,
                subject: subj,
                body: b,
                issue,
                root_session,
                chat,
                from_role,
                from_chat,
                expected_hop,
                expected_inst,
                project,
                agent,
                model,
                effort,
                ttl_secs,
                dry_run,
            }))
        }
        "complete" | "pause" => {
            reject(
                to_bot.is_some()
                    || issue.is_some()
                    || root_session.is_some()
                    || chat_raw.is_some()
                    || from_role.is_some()
                    || project.is_some()
                    || outcome_raw.is_some()
                    || agent.is_some()
                    || model.is_some()
                    || effort.is_some()
                    || ttl_secs.is_some()
                    || purge
                    || force
                    || active_only,
            )?;
            let rid = relay_id.ok_or_else(|| {
                RelayOpError::new(2, "missing_relay_id", "--relay-id is required")
            })?;
            let b = resolve_body(body, body_file)?;
            let treq = TerminalReq {
                relay_id: rid,
                subject,
                reason,
                body: b,
                silent,
                from_chat,
                expected_hop,
                expected_inst,
                dry_run,
            };
            if sub == "complete" {
                RelayCommand::Complete(treq)
            } else {
                RelayCommand::Pause(treq)
            }
        }
        "resolve-pending" => {
            reject(
                to_bot.is_some()
                    || subject.is_some()
                    || body.is_some()
                    || body_file.is_some()
                    || issue.is_some()
                    || root_session.is_some()
                    || from_role.is_some()
                    || from_chat.is_some()
                    || expected_hop.is_some()
                    || expected_inst.is_some()
                    || project.is_some()
                    || agent.is_some()
                    || model.is_some()
                    || effort.is_some()
                    || ttl_secs.is_some()
                    || silent
                    || purge
                    || force
                    || active_only
                    || dry_run,
            )?;
            let rid = relay_id.ok_or_else(|| {
                RelayOpError::new(2, "missing_relay_id", "--relay-id is required")
            })?;
            let outcome = match outcome_raw.as_deref() {
                Some("delivered") => ResolveOutcome::Delivered,
                Some("not-delivered") => ResolveOutcome::NotDelivered,
                _ => {
                    return Err(RelayOpError::new(
                        2,
                        "invalid_outcome",
                        "--outcome must be delivered or not-delivered",
                    ));
                }
            };
            RelayCommand::ResolvePending(ResolvePendingReq {
                relay_id: rid,
                outcome,
                chat: chat_raw,
                reason,
            })
        }
        "clear" => {
            reject(
                to_bot.is_some()
                    || subject.is_some()
                    || body.is_some()
                    || body_file.is_some()
                    || issue.is_some()
                    || root_session.is_some()
                    || chat_raw.is_some()
                    || from_role.is_some()
                    || from_chat.is_some()
                    || expected_hop.is_some()
                    || expected_inst.is_some()
                    || project.is_some()
                    || outcome_raw.is_some()
                    || agent.is_some()
                    || model.is_some()
                    || effort.is_some()
                    || ttl_secs.is_some()
                    || silent
                    || active_only,
            )?;
            let rid = relay_id.ok_or_else(|| {
                RelayOpError::new(2, "missing_relay_id", "--relay-id is required")
            })?;
            RelayCommand::Clear(ClearReq {
                relay_id: rid,
                purge,
                force,
                reason,
                dry_run,
            })
        }
        "status" => {
            reject(
                to_bot.is_some()
                    || subject.is_some()
                    || body.is_some()
                    || body_file.is_some()
                    || issue.is_some()
                    || root_session.is_some()
                    || chat_raw.is_some()
                    || from_role.is_some()
                    || from_chat.is_some()
                    || expected_hop.is_some()
                    || expected_inst.is_some()
                    || project.is_some()
                    || reason.is_some()
                    || outcome_raw.is_some()
                    || agent.is_some()
                    || model.is_some()
                    || effort.is_some()
                    || ttl_secs.is_some()
                    || orca_bin.is_some()
                    || silent
                    || purge
                    || force
                    || dry_run,
            )?;
            RelayCommand::Status(StatusReq {
                relay_id,
                active_only,
            })
        }
        _ => {
            reject(
                relay_id.is_some()
                    || to_bot.is_some()
                    || subject.is_some()
                    || body.is_some()
                    || body_file.is_some()
                    || issue.is_some()
                    || root_session.is_some()
                    || chat_raw.is_some()
                    || from_role.is_some()
                    || from_chat.is_some()
                    || expected_hop.is_some()
                    || expected_inst.is_some()
                    || project.is_some()
                    || reason.is_some()
                    || outcome_raw.is_some()
                    || agent.is_some()
                    || model.is_some()
                    || effort.is_some()
                    || ttl_secs.is_some()
                    || silent
                    || purge
                    || force
                    || active_only,
            )?;
            RelayCommand::Gc(GcReq { dry_run })
        }
    };

    Ok(RelayCliArgs {
        command,
        state_dir,
        orca_bin,
        timeout_ms: eff_timeout,
        json,
    })
}

pub fn compute_effective_deadline(
    timeout_ms: u64,
    now_ms: u64,
    env_deadline_ms: Option<u64>,
) -> Instant {
    let budget_ms = match env_deadline_ms {
        Some(dl) => timeout_ms.min(dl.saturating_sub(now_ms)),
        None => timeout_ms,
    };
    Instant::now() + Duration::from_millis(budget_ms)
}
