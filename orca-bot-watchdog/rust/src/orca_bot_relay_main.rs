//! Entry point for `orca-bot-relay` CLI with unified exit codes (0, 2, 3, 4, 75).

use orca_bot_watchdog::config::{DEFAULT_ORCA_BIN, expand_tilde};
use orca_bot_watchdog::fs_guard::now_ms;
use orca_bot_watchdog::orca_cli::OrcaCliRunner;
use orca_bot_watchdog::relay_cli::{
    RelayCommand, compute_effective_deadline, parse_relay_cli_args,
};
use orca_bot_watchdog::relay_model::normalize_session_uuid;
use orca_bot_watchdog::relay_ops::{
    RelayOpEnv, RelayOpError, RelayOpOutput, run_clear, run_complete, run_dispatch, run_gc,
    run_pause, run_resolve_pending, run_status,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn emit_err(err: &RelayOpError, json: bool) {
    if json {
        println!("{}", err.to_json_value());
    } else {
        eprintln!("error [{}]: {}", err.code, err.detail);
    }
}

fn emit_ok(out: &RelayOpOutput, json: bool) {
    if json {
        println!("{}", out.json);
    } else {
        println!("{}", out.text);
    }
}

fn resolve_state_dir(cli_sd: Option<&Path>, home_dir: &Path) -> Result<PathBuf, RelayOpError> {
    if let Some(sd) = cli_sd {
        let s = sd
            .to_str()
            .ok_or_else(|| RelayOpError::new(2, "invalid_state_dir", "non-UTF8 --state-dir"))?;
        return expand_tilde(s, home_dir)
            .map_err(|e| RelayOpError::new(2, "invalid_state_dir", e.message));
    }
    if let Ok(env_sd) = std::env::var("ORCA_BOT_RELAY_STATE_DIR")
        && !env_sd.trim().is_empty()
    {
        return expand_tilde(env_sd.trim(), home_dir)
            .map_err(|e| RelayOpError::new(2, "invalid_state_dir", e.message));
    }
    Ok(home_dir.join(".local/state/orca-bot-relay"))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let json_hint = args.iter().any(|a| a == "--json");
    let cli = match parse_relay_cli_args(&args) {
        Ok(c) => c,
        Err(e) => {
            emit_err(&e, json_hint);
            return ExitCode::from(e.exit_code as u8);
        }
    };

    let Some(home_raw) = std::env::var("HOME").ok().filter(|h| !h.is_empty()) else {
        emit_err(
            &RelayOpError::new(2, "config_invalid", "HOME missing"),
            cli.json,
        );
        return ExitCode::from(2);
    };
    let home_dir = PathBuf::from(&home_raw);
    let state_dir = match resolve_state_dir(cli.state_dir.as_deref(), &home_dir) {
        Ok(p) => p,
        Err(e) => {
            emit_err(&e, cli.json);
            return ExitCode::from(e.exit_code as u8);
        }
    };

    let ambient_caller_chat_id = std::env::var("ORCA_AGENT_SESSION_ID")
        .ok()
        .and_then(|s| normalize_session_uuid(s.trim()).ok());
    let env_deadline_ms = std::env::var("ORCA_RELAY_DEADLINE_UNIX_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    let now = now_ms();
    let deadline = compute_effective_deadline(cli.timeout_ms, now, env_deadline_ms);
    let orca_bots_dir = home_dir.join(".orca/bots");

    let env = RelayOpEnv {
        home_dir: &home_dir,
        state_dir: &state_dir,
        orca_bots_dir: &orca_bots_dir,
        ambient_caller_chat_id,
        now_ms: now,
        deadline,
    };
    let transport = OrcaCliRunner {
        orca_bin: cli.orca_bin.unwrap_or_else(|| DEFAULT_ORCA_BIN.to_string()),
        cmd_timeout_ms: cli.timeout_ms.min(15_000),
    };

    let res = match cli.command {
        RelayCommand::Dispatch(ref req) => run_dispatch(&env, req, &transport),
        RelayCommand::Complete(ref req) => run_complete(&env, req, &transport),
        RelayCommand::Pause(ref req) => run_pause(&env, req, &transport),
        RelayCommand::ResolvePending(ref req) => run_resolve_pending(&env, req, &transport),
        RelayCommand::Clear(ref req) => run_clear(&env, req, &transport),
        RelayCommand::Status(ref req) => run_status(&env, req),
        RelayCommand::Gc(ref req) => run_gc(&env, req, &transport),
    };

    match res {
        Ok(out) => {
            emit_ok(&out, cli.json);
            ExitCode::SUCCESS
        }
        Err(e) => {
            emit_err(&e, cli.json);
            ExitCode::from(e.exit_code as u8)
        }
    }
}
