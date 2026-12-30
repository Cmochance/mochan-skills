//! Entry point for `orca-bot-watchdog` CLI with unified exit codes (0, 2, 3, 4).

use orca_bot_watchdog::config::{CliCommand, load_effective_config, parse_cli_args};
use orca_bot_watchdog::engine::{build_status, run_doctor, run_tick};
use orca_bot_watchdog::fs_guard::now_ms;
use orca_bot_watchdog::heartbeat_fs::SystemWorkspaceObserver;
use orca_bot_watchdog::launchd::{
    LaunchdConfig, SystemLaunchctlRunner, launchd_install, launchd_status, launchd_uninstall,
};
use orca_bot_watchdog::orca_cli::OrcaCliRunner;
use orca_bot_watchdog::proc_inspect::SystemProcessInspector;
use std::path::PathBuf;
use std::process::ExitCode;

fn emit_err(code: &str, message: &str, json: bool) {
    if json {
        let v = serde_json::json!({ "ok": false, "errorCode": code, "detail": message });
        println!("{v}");
    } else {
        eprintln!("error [{code}]: {message}");
    }
}

fn print_val<T: serde::Serialize>(val: &T, json: bool, text: &str) {
    if json {
        println!("{}", serde_json::to_string(val).unwrap_or_default());
    } else {
        println!("{text}");
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let json_hint = args.iter().any(|a| a == "--json");
    let cli = match parse_cli_args(&args) {
        Ok(c) => c,
        Err(e) => {
            emit_err(e.code, &e.message, json_hint);
            return ExitCode::from(2);
        }
    };
    let Some(home) = std::env::var("HOME").ok().filter(|h| !h.is_empty()) else {
        emit_err("config_invalid", "HOME missing", cli.json);
        return ExitCode::from(2);
    };
    let cfg = match load_effective_config(&cli, &PathBuf::from(home)) {
        Ok(c) => c,
        Err(e) => {
            emit_err(e.code, &e.message, cli.json);
            return ExitCode::from(2);
        }
    };

    match cli.command {
        CliCommand::Run {
            dry_run,
            force_poll,
            ..
        } => {
            let orca = OrcaCliRunner {
                orca_bin: cfg.orca_bin.clone(),
                cmd_timeout_ms: cfg.cli_cmd_timeout_ms,
            };
            match run_tick(
                &cfg,
                &orca,
                &SystemProcessInspector,
                &SystemWorkspaceObserver,
                now_ms(),
                dry_run,
                force_poll,
            ) {
                Ok(r) => {
                    let s = format!(
                        "ok={} skipped={:?} tracked={} triggered={} delivered={}",
                        r.ok, r.skipped, r.tracked_turns, r.alerts_triggered, r.alerts_delivered
                    );
                    print_val(&r, cli.json, &s);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    emit_err(e.code, &e.message, cli.json);
                    ExitCode::from(e.exit_code as u8)
                }
            }
        }
        CliCommand::Status => match build_status(&cfg) {
            Ok(r) => {
                let s = format!(
                    "state={} tracked={} inflight={} deliveries={}",
                    r.state_exists, r.tracked_turns, r.inflight_deliveries, r.total_deliveries
                );
                print_val(&r, cli.json, &s);
                ExitCode::SUCCESS
            }
            Err(e) => {
                emit_err(e.code, &e.message, cli.json);
                ExitCode::from(e.exit_code as u8)
            }
        },
        CliCommand::Doctor { .. } => match run_doctor(&cfg, &SystemLaunchctlRunner) {
            Ok(r) => {
                let s = r
                    .checks
                    .iter()
                    .map(|c| {
                        format!(
                            "[{}] {}: {}",
                            if c.ok { "OK" } else { "FAIL" },
                            c.name,
                            c.detail
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                print_val(&r, cli.json, &s);
                if r.ok {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(4)
                }
            }
            Err(e) => {
                emit_err(e.code, &e.message, cli.json);
                ExitCode::from(e.exit_code as u8)
            }
        },
        CliCommand::LaunchdInstall { dry_run, .. } => {
            let r = launchd_install(
                &LaunchdConfig::from_watchdog(&cfg),
                dry_run,
                &SystemLaunchctlRunner,
            );
            let s = format!(
                "action={} ok={} label={} installed={} loaded={}",
                r.action, r.ok, r.label, r.installed, r.loaded
            );
            print_val(&r, cli.json, &s);
            if r.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(4)
            }
        }
        CliCommand::LaunchdUninstall { dry_run, .. } => {
            let r = launchd_uninstall(
                &LaunchdConfig::from_watchdog(&cfg),
                dry_run,
                &SystemLaunchctlRunner,
            );
            let s = format!(
                "action={} ok={} label={} installed={} loaded={}",
                r.action, r.ok, r.label, r.installed, r.loaded
            );
            print_val(&r, cli.json, &s);
            if r.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(4)
            }
        }
        CliCommand::LaunchdStatus { .. } => {
            let r = launchd_status(&LaunchdConfig::from_watchdog(&cfg), &SystemLaunchctlRunner);
            let s = format!(
                "action={} ok={} label={} installed={} loaded={}",
                r.action, r.ok, r.label, r.installed, r.loaded
            );
            print_val(&r, cli.json, &s);
            if r.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(4)
            }
        }
    }
}
