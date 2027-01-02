//! CLI entrypoint for `workflow-relay-probe` (`snapshot` | `tail` | `open-session`).
//!
//! Exit codes:
//! - `0`: success (single-line UTF-8 JSON to stdout)
//! - `2`: invalid arguments / unknown flag / unknown bot (never echoes raw unknown input)
//! - `3`: underlying environment or SQLite/state unavailable
//! - `4`: host open/jump rejected or target tab not found

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::{Value, json};

use crate::paths::{is_clean_absolute_path, resolve_orca_user_data_dir};
use crate::protocol::{Clock, SystemClock};
use crate::relay_tail::{OpenSessionOptions, TailOptions, run_open_session, run_tail};
use crate::relay_topology::{SnapshotOptions, build_workflow_snapshot};

fn err_json(code: &'static str) -> Value {
    json!({ "ok": false, "errorCode": code })
}

fn next_val<'a>(args: &'a [String], i: &mut usize) -> Result<&'a str, (i32, &'static str)> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or((2, "missing_flag_value"))
}

fn parse_abs_path(raw: &str) -> Result<PathBuf, (i32, &'static str)> {
    let p = PathBuf::from(raw);
    if !is_clean_absolute_path(&p) {
        return Err((2, "invalid_path"));
    }
    Ok(p)
}

fn default_cloud_root(home_dir: &Path) -> PathBuf {
    home_dir
        .join("alysechen")
        .join("google_drive")
        .join("GitHub")
        .join("plan-documents")
}

fn run_snapshot_cli(args: &[String], home_dir: &Path, clock: &dyn Clock) -> (i32, Value) {
    let mut selected_key = None;
    let mut last_auto_key = None;
    let mut orca_data_dir: Option<PathBuf> = None;
    let mut orca_bots_dir: Option<PathBuf> = None;
    let mut relay_state_dir: Option<PathBuf> = None;
    let mut watchdog_state_dir: Option<PathBuf> = None;
    let mut staging_root: Option<PathBuf> = None;
    let mut cloud_root: Option<PathBuf> = None;
    let mut now_ms: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        let res: Result<(), (i32, &'static str)> = match args[i].as_str() {
            "--json" => Ok(()),
            "--selected-key" => next_val(args, &mut i).map(|v| selected_key = Some(v.to_string())),
            "--last-auto-key" => {
                next_val(args, &mut i).map(|v| last_auto_key = Some(v.to_string()))
            }
            "--orca-data-dir" => next_val(args, &mut i)
                .and_then(parse_abs_path)
                .map(|p| orca_data_dir = Some(p)),
            "--orca-bots-dir" => next_val(args, &mut i)
                .and_then(parse_abs_path)
                .map(|p| orca_bots_dir = Some(p)),
            "--relay-state-dir" => next_val(args, &mut i)
                .and_then(parse_abs_path)
                .map(|p| relay_state_dir = Some(p)),
            "--watchdog-state-dir" => next_val(args, &mut i)
                .and_then(parse_abs_path)
                .map(|p| watchdog_state_dir = Some(p)),
            "--staging-root" => next_val(args, &mut i)
                .and_then(parse_abs_path)
                .map(|p| staging_root = Some(p)),
            "--cloud-root" => next_val(args, &mut i)
                .and_then(parse_abs_path)
                .map(|p| cloud_root = Some(p)),
            "--now-ms" => next_val(args, &mut i)
                .and_then(|s| s.parse::<u64>().map_err(|_| (2, "invalid_now_ms")))
                .map(|v| now_ms = Some(v)),
            _ => Err((2, "unknown_flag")),
        };
        if let Err((code, msg)) = res {
            return (code, err_json(msg));
        }
        i += 1;
    }

    let resolved_orca = match orca_data_dir {
        Some(p) => p,
        None => match resolve_orca_user_data_dir(None, home_dir) {
            Ok(p) => p,
            Err(_) => return (3, err_json("orca_data_dir_unavailable")),
        },
    };
    let resolved_relay_state = relay_state_dir.unwrap_or_else(|| {
        std::env::var("ORCA_BOT_RELAY_STATE_DIR")
            .ok()
            .map(PathBuf::from)
            .filter(|p| is_clean_absolute_path(p))
            .unwrap_or_else(|| home_dir.join(".local/state/orca-bot-relay"))
    });
    let opts = SnapshotOptions {
        selected_key,
        last_auto_key,
        orca_data_dir: resolved_orca,
        orca_bots_dir: orca_bots_dir.unwrap_or_else(|| home_dir.join(".orca").join("bots")),
        relay_state_dir: resolved_relay_state,
        watchdog_state_dir: watchdog_state_dir
            .unwrap_or_else(|| home_dir.join(".local/state/orca-bot-watchdog")),
        staging_root: staging_root.unwrap_or_else(|| home_dir.join(".cache/orca-workflow")),
        cloud_root: cloud_root.unwrap_or_else(|| default_cloud_root(home_dir)),
        now_ms: now_ms.unwrap_or_else(|| clock.now_epoch_ms()),
    };
    let snap = build_workflow_snapshot(&opts);
    match serde_json::to_value(&snap) {
        Ok(val) => (0, val),
        Err(_) => (3, err_json("serialize_failed")),
    }
}

fn run_tail_cli(args: &[String], home_dir: &Path, clock: &dyn Clock) -> (i32, Value) {
    let mut session_id: Option<String> = None;
    let mut cursor_source = None;
    let mut cursor_epoch = None;
    let mut cursor_seq = None;
    let mut last_working = None;
    let mut last_turn_state = None;
    let mut hop_send_started_at_ms = None;
    let mut baseline_turn_at_ms = None;
    let mut limit = 200u32;
    let mut orca_data_dir = None;
    let mut force_sqlite = false;

    let mut i = 0;
    while i < args.len() {
        let res: Result<(), (i32, &'static str)> = match args[i].as_str() {
            "--json" => Ok(()),
            "--force-sqlite" => {
                force_sqlite = true;
                Ok(())
            }
            "--session-id" => next_val(args, &mut i).map(|v| session_id = Some(v.to_string())),
            "--cursor-source" => next_val(args, &mut i).and_then(|v| match v {
                "orcad_history" | "sqlite_journal" => {
                    cursor_source = Some(v.to_string());
                    Ok(())
                }
                _ => Err((2, "invalid_cursor_source")),
            }),
            "--cursor-epoch" => next_val(args, &mut i).map(|v| cursor_epoch = Some(v.to_string())),
            "--cursor-seq" => next_val(args, &mut i)
                .and_then(|s| s.parse::<u64>().map_err(|_| (2, "invalid_cursor_seq")))
                .map(|v| cursor_seq = Some(v)),
            "--last-working" => next_val(args, &mut i)
                .and_then(|s| match s {
                    "true" => Ok(true),
                    "false" => Ok(false),
                    _ => Err((2, "invalid_last_working")),
                })
                .map(|v| last_working = Some(v)),
            "--last-turn-state" => {
                next_val(args, &mut i).map(|v| last_turn_state = Some(v.to_string()))
            }
            "--hop-send-started-at-ms" => next_val(args, &mut i)
                .and_then(|s| s.parse::<u64>().map_err(|_| (2, "invalid_timestamp")))
                .map(|v| hop_send_started_at_ms = Some(v)),
            "--baseline-turn-at-ms" => next_val(args, &mut i)
                .and_then(|s| s.parse::<u64>().map_err(|_| (2, "invalid_timestamp")))
                .map(|v| baseline_turn_at_ms = Some(v)),
            "--limit" => next_val(args, &mut i)
                .and_then(|s| s.parse::<u32>().map_err(|_| (2, "invalid_limit")))
                .map(|v| limit = v),
            "--orca-data-dir" => next_val(args, &mut i)
                .and_then(parse_abs_path)
                .map(|p| orca_data_dir = Some(p)),
            _ => Err((2, "unknown_flag")),
        };
        if let Err((code, msg)) = res {
            return (code, err_json(msg));
        }
        i += 1;
    }

    let Some(sid) = session_id else {
        return (2, err_json("missing_session_id"));
    };
    let resolved_orca = match orca_data_dir {
        Some(p) => p,
        None => match resolve_orca_user_data_dir(None, home_dir) {
            Ok(p) => p,
            Err(_) => return (3, err_json("orca_data_dir_unavailable")),
        },
    };
    let opts = TailOptions {
        session_id: sid,
        cursor_source,
        cursor_epoch,
        cursor_seq,
        last_working,
        last_turn_state,
        hop_send_started_at_ms,
        baseline_turn_at_ms,
        limit,
        orca_data_dir: resolved_orca,
        force_sqlite,
    };
    match run_tail(&opts, clock) {
        Ok(out) => match serde_json::to_value(&out) {
            Ok(v) => (0, v),
            Err(_) => (3, err_json("serialize_failed")),
        },
        Err((code, msg)) => (code, err_json(msg)),
    }
}

fn run_open_session_cli(args: &[String], home_dir: &Path, clock: &dyn Clock) -> (i32, Value) {
    let mut kind: Option<String> = None;
    let mut session_id: Option<String> = None;
    let mut bot: Option<String> = None;
    let mut worktree: Option<String> = None;
    let mut orca_data_dir: Option<PathBuf> = None;
    let mut orca_bots_dir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let res: Result<(), (i32, &'static str)> = match args[i].as_str() {
            "--json" => Ok(()),
            "--kind" => next_val(args, &mut i).map(|v| kind = Some(v.to_string())),
            "--session-id" => next_val(args, &mut i).map(|v| session_id = Some(v.to_string())),
            "--bot" => next_val(args, &mut i).map(|v| bot = Some(v.to_string())),
            "--worktree" => next_val(args, &mut i).map(|v| worktree = Some(v.to_string())),
            "--orca-data-dir" => next_val(args, &mut i)
                .and_then(parse_abs_path)
                .map(|p| orca_data_dir = Some(p)),
            "--orca-bots-dir" => next_val(args, &mut i)
                .and_then(parse_abs_path)
                .map(|p| orca_bots_dir = Some(p)),
            _ => Err((2, "unknown_flag")),
        };
        if let Err((code, msg)) = res {
            return (code, err_json(msg));
        }
        i += 1;
    }

    let (Some(k), Some(sid)) = (kind, session_id) else {
        return (2, err_json("missing_required_args"));
    };
    let resolved_orca = match orca_data_dir {
        Some(p) => p,
        None => match resolve_orca_user_data_dir(None, home_dir) {
            Ok(p) => p,
            Err(_) => return (3, err_json("orca_data_dir_unavailable")),
        },
    };
    let opts = OpenSessionOptions {
        kind: k,
        session_id: sid,
        bot,
        worktree,
        orca_data_dir: resolved_orca,
        orca_bots_dir: orca_bots_dir.unwrap_or_else(|| home_dir.join(".orca").join("bots")),
    };
    match run_open_session(&opts, clock) {
        Ok(v) => (0, v),
        Err((code, msg)) => (code, err_json(msg)),
    }
}

pub fn run_cli_args(args: &[String], home_dir: &Path, clock: &dyn Clock) -> (i32, Value) {
    let Some((cmd, rest)) = args.split_first() else {
        return (2, err_json("missing_subcommand"));
    };
    match cmd.as_str() {
        "snapshot" => run_snapshot_cli(rest, home_dir, clock),
        "tail" => run_tail_cli(rest, home_dir, clock),
        "open-session" => run_open_session_cli(rest, home_dir, clock),
        _ => (2, err_json("unknown_subcommand")),
    }
}

pub fn run_from_env() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let (code, val) = run_cli_args(&args, &home, &SystemClock);
    if let Ok(line) = serde_json::to_string(&val) {
        println!("{line}");
    }
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
