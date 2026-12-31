//! CLI entry point for `agents-sync-probe`.
//!
//! Supports:
//! - Legacy stdin JSON mode: `startup-sync | sync-now | manual-sync`
//! - Standalone drain mode: `run [--startup] [--manual] [--json] [--config <p>] [--state-dir <p>] ...`
//! - macOS launchd service management: `launchd install | uninstall | status [--dry-run] [--json] ...`

use agents_sync_probe::config::ProbeResponse;

#[cfg(unix)]
use agents_sync_probe::budget_model::render_budget_human_summary;
#[cfg(unix)]
use agents_sync_probe::budget_sync::collect_readonly_budget;
#[cfg(unix)]
use agents_sync_probe::cli_paths::{CliPathOverrides, resolve_cli_paths};
#[cfg(unix)]
use agents_sync_probe::config::{ProbeRequest, validate_clean_abs_path};
#[cfg(unix)]
use agents_sync_probe::launchd::{
    DEFAULT_LAUNCHD_LABEL, LaunchdConfig, LaunchdResponse, SystemLaunchctlRunner, launchd_install,
    launchd_status, launchd_uninstall,
};
#[cfg(unix)]
use agents_sync_probe::orca_send::OrcaCliSender;
#[cfg(unix)]
use agents_sync_probe::run_loop::{
    EXIT_TEMPFAIL, RunOptions, RunPolicy, RunSummary, execute_run_loop,
};
#[cfg(unix)]
use agents_sync_probe::writeback::{WritebackRequest, WritebackResponse, execute_record_writeback};
#[cfg(unix)]
use agents_sync_probe::{ProbeCommand, execute_request};
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::path::PathBuf;

#[cfg(unix)]
const MAX_STDIN_BYTES: usize = 65_536;

fn emit_probe(resp: &ProbeResponse) {
    match serde_json::to_string(resp) {
        Ok(line) => println!("{line}"),
        Err(_) => println!(r#"{{"ok":false,"errorCode":"serialize_failed","retryable":false}}"#),
    }
}

#[cfg(unix)]
fn emit_run(summary: &RunSummary, json_mode: bool) {
    if json_mode {
        match serde_json::to_string(summary) {
            Ok(line) => println!("{line}"),
            Err(_) => println!(r#"{{"ok":false,"status":"error","exitCode":1}}"#),
        }
    } else {
        println!(
            "agents-sync run: status={} ok={} steps={} dispatched={} failed={} watchPathsStale={}",
            summary.status,
            summary.ok,
            summary.steps_executed,
            summary.dispatched_count,
            summary.failed_count,
            summary.watch_paths_stale
        );
        if let Some(err) = &summary.last_error {
            eprintln!("error: {err}");
        }
    }
}

#[cfg(unix)]
fn emit_launchd(resp: &LaunchdResponse, json_mode: bool) {
    if json_mode {
        match serde_json::to_string(resp) {
            Ok(line) => println!("{line}"),
            Err(_) => println!(r#"{{"ok":false,"errorCode":"serialize_failed"}}"#),
        }
    } else {
        println!(
            "agents-sync launchd {}: ok={} label={} plist={} installed={} loaded={} watchPathsStale={}",
            resp.action,
            resp.ok,
            resp.label,
            resp.plist_path,
            resp.installed,
            resp.loaded,
            resp.watch_paths_stale
        );
        if let Some(detail) = &resp.detail {
            eprintln!("detail: {detail}");
        }
    }
}

#[cfg(unix)]
fn take_flag_value(
    args: &mut std::iter::Peekable<std::vec::IntoIter<String>>,
    flag: &str,
) -> Result<String, String> {
    args.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

#[cfg(unix)]
fn run_standalone(rest: Vec<String>) -> i32 {
    let mut overrides = CliPathOverrides::default();
    let mut opts = RunOptions {
        watch_hash_env: std::env::var("AGENTS_SYNC_WATCH_HASH").ok(),
        ..RunOptions::default()
    };
    let mut json_mode = false;
    let mut iter = rest.into_iter().peekable();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--startup" => opts.startup = true,
            "--manual" => opts.manual = true,
            "--json" => json_mode = true,
            "--config" => match take_flag_value(&mut iter, "--config") {
                Ok(v) => overrides.config_path = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--state-dir" => match take_flag_value(&mut iter, "--state-dir") {
                Ok(v) => overrides.state_dir = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--home-dir" => match take_flag_value(&mut iter, "--home-dir") {
                Ok(v) => overrides.home_dir = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--orca-bin" => match take_flag_value(&mut iter, "--orca-bin") {
                Ok(v) => overrides.orca_bin = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--curator-recipient" => match take_flag_value(&mut iter, "--curator-recipient") {
                Ok(v) => overrides.curator_recipient = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--max-steps" => match take_flag_value(&mut iter, "--max-steps").and_then(|v| {
                v.parse::<usize>()
                    .map_err(|_| "invalid --max-steps".to_string())
            }) {
                Ok(n) if n >= 1 => opts.max_steps = n,
                Ok(_) => {
                    eprintln!("--max-steps must be >= 1");
                    return 2;
                }
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            other => {
                eprintln!("unknown run flag: {other}");
                return 2;
            }
        }
    }

    opts.enforce_quiet_period = !opts.manual && !opts.startup;

    let resolved = match resolve_cli_paths(&overrides) {
        Ok(r) => r,
        Err((code, msg)) => {
            let err = RunSummary {
                ok: false,
                status: "error".to_string(),
                exit_code: 1,
                steps_executed: 0,
                dispatched_count: 0,
                failed_count: 1,
                retryable: false,
                has_more_pending: false,
                watch_paths_stale: false,
                error_code: Some(code.to_string()),
                last_error: Some(msg),
                retry_after_ms: None,
                units: Vec::new(),
            };
            emit_run(&err, json_mode);
            return 1;
        }
    };

    let req = ProbeRequest {
        state_dir: resolved.state_dir.to_string_lossy().to_string(),
        config_path: resolved.config_path.to_string_lossy().to_string(),
        explicit_config_path: resolved.explicit_config_path,
        home_dir: resolved.home_dir.to_string_lossy().to_string(),
        orca_bin: resolved.orca_bin,
        curator_recipient: resolved.curator_recipient,
        enabled: true,
        max_dispatches_per_run: 1,
        exclude_unit_ids: Vec::new(),
        manual_covered_fingerprints: Vec::new(),
    };

    let sender = OrcaCliSender::default();
    let summary = execute_run_loop(&req, &opts, &RunPolicy::default(), &sender);
    let code = summary.exit_code;
    emit_run(&summary, json_mode);
    code
}

#[cfg(unix)]
fn run_budget(rest: Vec<String>) -> i32 {
    let mut overrides = CliPathOverrides::default();
    let (mut json_mode, mut check_mode) = (false, false);
    let mut iter = rest.into_iter().peekable();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--json" => json_mode = true,
            "--check" => check_mode = true,
            "--config" | "--state-dir" | "--home-dir" => match take_flag_value(&mut iter, &arg) {
                Ok(val) => match arg.as_str() {
                    "--config" => overrides.config_path = Some(val),
                    "--state-dir" => overrides.state_dir = Some(val),
                    "--home-dir" => overrides.home_dir = Some(val),
                    _ => unreachable!(),
                },
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            other => {
                eprintln!("unknown budget flag: {other}");
                return 2;
            }
        }
    }
    let emit_err = |code: &str, msg: &str| {
        if json_mode {
            println!(
                "{}",
                serde_json::json!({ "ok": false, "errorCode": code, "lastError": msg })
            );
        } else {
            eprintln!("agents-sync budget error [{code}]: {msg}");
        }
    };
    let report = match collect_readonly_budget(&overrides) {
        Ok(r) => r,
        Err((code, msg)) => {
            emit_err(code, &msg);
            return 1;
        }
    };
    if json_mode {
        match serde_json::to_string(&report) {
            Ok(line) => println!("{line}"),
            Err(_) => {
                emit_err("serialize_failed", "failed serializing budget report");
                return 1;
            }
        }
    } else {
        print!("{}", render_budget_human_summary(&report));
    }
    if check_mode && !report.ok { 1 } else { 0 }
}

#[cfg(unix)]
fn run_launchd(rest: Vec<String>) -> i32 {
    let mut iter = rest.into_iter().peekable();
    let Some(sub) = iter.next() else {
        eprintln!("expected launchd subcommand: install | uninstall | status");
        return 2;
    };
    if !matches!(sub.as_str(), "install" | "uninstall" | "status") {
        eprintln!("unknown launchd subcommand: {sub}");
        return 2;
    }

    let mut overrides = CliPathOverrides::default();
    let mut label = DEFAULT_LAUNCHD_LABEL.to_string();
    let mut plist_override: Option<String> = None;
    let mut bin_override: Option<String> = None;
    let mut log_override: Option<String> = None;
    let mut dry_run = false;
    let mut json_mode = false;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--json" => json_mode = true,
            "--label" => match take_flag_value(&mut iter, "--label") {
                Ok(v) => label = v,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--plist-path" => match take_flag_value(&mut iter, "--plist-path") {
                Ok(v) => plist_override = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--bin" => match take_flag_value(&mut iter, "--bin") {
                Ok(v) => bin_override = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--log-path" => match take_flag_value(&mut iter, "--log-path") {
                Ok(v) => log_override = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--config" => match take_flag_value(&mut iter, "--config") {
                Ok(v) => overrides.config_path = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--state-dir" => match take_flag_value(&mut iter, "--state-dir") {
                Ok(v) => overrides.state_dir = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--home-dir" => match take_flag_value(&mut iter, "--home-dir") {
                Ok(v) => overrides.home_dir = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--orca-bin" => match take_flag_value(&mut iter, "--orca-bin") {
                Ok(v) => overrides.orca_bin = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--curator-recipient" => match take_flag_value(&mut iter, "--curator-recipient") {
                Ok(v) => overrides.curator_recipient = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            other => {
                eprintln!("unknown launchd flag: {other}");
                return 2;
            }
        }
    }

    let resolved = match resolve_cli_paths(&overrides) {
        Ok(r) => r,
        Err((code, msg)) => {
            let resp = LaunchdResponse {
                ok: false,
                action: sub,
                label,
                plist_path: String::new(),
                log_path: None,
                dry_run,
                installed: false,
                loaded: false,
                watch_paths_stale: false,
                watch_hash: None,
                watch_paths: Vec::new(),
                plist_xml: None,
                error_code: Some(code.to_string()),
                detail: Some(msg),
            };
            emit_launchd(&resp, json_mode);
            return 1;
        }
    };

    let default_bin = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(&p).ok().or(Some(p)))
        .unwrap_or_else(|| resolved.home_dir.join(".local/bin/agents-sync-probe"));
    let bin_path = match bin_override {
        Some(raw) => match validate_clean_abs_path(raw.trim()) {
            Ok(p) => p.to_path_buf(),
            Err(_) => {
                eprintln!("invalid --bin path");
                return 2;
            }
        },
        None => default_bin,
    };

    let plist_path = match plist_override {
        Some(raw) => PathBuf::from(raw.trim()),
        None => resolved
            .home_dir
            .join(format!("Library/LaunchAgents/{label}.plist")),
    };
    let log_path = match log_override {
        Some(raw) => PathBuf::from(raw.trim()),
        None => resolved.home_dir.join("Library/Logs/agents-sync.log"),
    };

    let cfg = LaunchdConfig {
        label,
        bin_path,
        plist_path,
        log_path,
        home_dir: resolved.home_dir,
        explicit_home_dir: resolved.explicit_home_dir,
        config_path: resolved.config_path,
        explicit_config_path: resolved.explicit_config_path,
        state_dir: resolved.state_dir,
        explicit_state_dir: resolved.explicit_state_dir,
        orca_bin: resolved.explicit_orca_bin.then_some(resolved.orca_bin),
        curator_recipient: (!resolved.curator_recipient.is_empty())
            .then_some(resolved.curator_recipient),
    };
    let runner = SystemLaunchctlRunner;
    let resp = match sub.as_str() {
        "install" => launchd_install(&cfg, dry_run, &runner),
        "uninstall" => launchd_uninstall(&cfg, dry_run, &runner),
        "status" => launchd_status(&cfg, &runner),
        _ => unreachable!(),
    };
    let ok = resp.ok;
    emit_launchd(&resp, json_mode);
    if ok { 0 } else { 1 }
}

#[cfg(unix)]
fn emit_writeback(resp: &WritebackResponse, json_mode: bool) {
    if json_mode {
        match serde_json::to_string(resp) {
            Ok(line) => println!("{line}"),
            Err(_) => {
                println!(r#"{{"ok":false,"retryable":false,"errorCode":"serialize_failed"}}"#)
            }
        }
    } else if resp.ok {
        println!(
            "agents-sync record-writeback: ok=true unit={} kind={} sha256={} clearedPending={}",
            resp.unit_id.as_deref().unwrap_or("-"),
            resp.kind.as_deref().unwrap_or("-"),
            resp.recorded_sha256.as_deref().unwrap_or("-"),
            resp.cleared_pending,
        );
    } else {
        eprintln!(
            "agents-sync record-writeback error [{}]: {}",
            resp.error_code.as_deref().unwrap_or("unknown"),
            resp.detail.as_deref().unwrap_or(""),
        );
    }
}

#[cfg(unix)]
fn run_record_writeback(rest: Vec<String>) -> i32 {
    let mut overrides = CliPathOverrides::default();
    let mut target: Option<String> = None;
    let mut expected_sha256: Option<String> = None;
    let mut json_mode = false;
    let mut iter = rest.into_iter().peekable();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "Usage: agents-sync-probe record-writeback --target <path> --expected-sha256 <hex> [--config <p>] [--state-dir <p>] [--home-dir <p>] [--json]"
                );
                return 0;
            }
            "--json" => json_mode = true,
            "--target" => match take_flag_value(&mut iter, "--target") {
                Ok(v) => target = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--expected-sha256" => match take_flag_value(&mut iter, "--expected-sha256") {
                Ok(v) => expected_sha256 = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--config" => match take_flag_value(&mut iter, "--config") {
                Ok(v) => overrides.config_path = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--state-dir" => match take_flag_value(&mut iter, "--state-dir") {
                Ok(v) => overrides.state_dir = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            "--home-dir" => match take_flag_value(&mut iter, "--home-dir") {
                Ok(v) => overrides.home_dir = Some(v),
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            },
            other => {
                eprintln!("unknown record-writeback flag: {other}");
                return 2;
            }
        }
    }

    let Some(target_path) = target else {
        eprintln!("missing required flag: --target");
        return 2;
    };
    let Some(expected_sha256) = expected_sha256 else {
        eprintln!("missing required flag: --expected-sha256");
        return 2;
    };

    let resolved = match resolve_cli_paths(&overrides) {
        Ok(r) => r,
        Err((code, msg)) => {
            let resp = WritebackResponse {
                ok: false,
                retryable: false,
                unit_id: None,
                kind: None,
                target_path: Some(target_path),
                recorded_sha256: None,
                cleared_pending: false,
                error_code: Some(code.to_string()),
                detail: Some(msg),
            };
            emit_writeback(&resp, json_mode);
            return 1;
        }
    };

    let req = WritebackRequest {
        state_dir: resolved.state_dir.to_string_lossy().to_string(),
        config_path: resolved.config_path.to_string_lossy().to_string(),
        explicit_config_path: resolved.explicit_config_path,
        home_dir: resolved.home_dir.to_string_lossy().to_string(),
        target_path,
        expected_sha256,
    };
    let resp = execute_record_writeback(&req);
    emit_writeback(&resp, json_mode);
    if resp.ok {
        0
    } else if resp.error_code.as_deref() == Some("state_lock_busy") {
        EXIT_TEMPFAIL
    } else {
        1
    }
}

fn main() {
    #[cfg(not(unix))]
    {
        let resp = ProbeResponse::error(
            "unsupported_platform",
            "agents-sync requires macOS or Linux",
            false,
        );
        emit_probe(&resp);
        return;
    }

    #[cfg(unix)]
    {
        let mut args = std::env::args().skip(1);
        let Some(cmd_raw) = args.next() else {
            emit_probe(&ProbeResponse::error(
                "invalid_command",
                "expected run | budget | launchd | record-writeback | startup-sync | sync-now | manual-sync",
                false,
            ));
            return;
        };

        if cmd_raw == "record-writeback" {
            let code = run_record_writeback(args.collect());
            if code != 0 {
                std::process::exit(code);
            }
            return;
        }

        if cmd_raw == "budget" {
            let code = run_budget(args.collect());
            if code != 0 {
                std::process::exit(code);
            }
            return;
        }

        if cmd_raw == "run" {
            let code = run_standalone(args.collect());
            if code != 0 {
                std::process::exit(code);
            }
            return;
        }

        if cmd_raw == "launchd" {
            let code = run_launchd(args.collect());
            if code != 0 {
                std::process::exit(code);
            }
            return;
        }

        let Some(cmd) = ProbeCommand::parse(&cmd_raw) else {
            emit_probe(&ProbeResponse::error(
                "invalid_command",
                format!("unknown command: {cmd_raw}"),
                false,
            ));
            return;
        };

        let mut buf = Vec::new();
        let mut limited = std::io::stdin().take((MAX_STDIN_BYTES as u64) + 1);
        if let Err(e) = limited.read_to_end(&mut buf) {
            emit_probe(&ProbeResponse::error(
                "stdin_read_failed",
                format!("failed reading stdin: {e}"),
                false,
            ));
            return;
        }
        if buf.len() > MAX_STDIN_BYTES {
            emit_probe(&ProbeResponse::error(
                "stdin_too_large",
                "stdin JSON exceeded 64 KiB limit",
                false,
            ));
            return;
        }

        let req: ProbeRequest = match serde_json::from_slice(&buf) {
            Ok(r) => r,
            Err(e) => {
                emit_probe(&ProbeResponse::error(
                    "invalid_request_json",
                    format!("invalid request JSON: {e}"),
                    false,
                ));
                return;
            }
        };

        let sender = OrcaCliSender::default();
        let resp = execute_request(cmd, &req, &sender);
        emit_probe(&resp);
    }
}
