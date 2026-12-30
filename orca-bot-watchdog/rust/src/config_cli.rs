//! CLI argument definitions and parser for `orca-bot-watchdog`.

use super::ConfigError;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Run {
        dry_run: bool,
        force_poll: bool,
    },
    Status,
    Doctor,
    LaunchdInstall {
        label: Option<String>,
        interval: Option<u32>,
        dry_run: bool,
    },
    LaunchdUninstall {
        label: Option<String>,
        dry_run: bool,
    },
    LaunchdStatus {
        label: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct CliArgs {
    pub command: CliCommand,
    pub config_path: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub orca_bin: Option<String>,
    pub json: bool,
}

pub fn parse_cli_args(args: &[String]) -> Result<CliArgs, ConfigError> {
    let mut i = 1;
    let sub_kind = match args.first().map(String::as_str) {
        Some("run") => "run",
        Some("status") => "status",
        Some("doctor") => "doctor",
        Some("launchd") => {
            i = 2;
            match args.get(1).map(String::as_str) {
                Some("install") => "launchd_install",
                Some("uninstall") => "launchd_uninstall",
                Some("status") => "launchd_status",
                _ => {
                    return Err(ConfigError::invalid(
                        "expected launchd install|uninstall|status",
                    ));
                }
            }
        }
        _ => {
            return Err(ConfigError::invalid(
                "expected subcommand run|status|doctor|launchd",
            ));
        }
    };

    let (mut config_path, mut state_dir, mut orca_bin, mut label, mut interval) =
        (None, None, None, None, None);
    let (mut dry_run, mut force_poll, mut json) = (false, false, false);

    while i < args.len() {
        let next = |idx: &mut usize, f: &str| -> Result<String, ConfigError> {
            *idx += 1;
            args.get(*idx)
                .cloned()
                .ok_or_else(|| ConfigError::invalid(format!("missing value for {f}")))
        };
        match args[i].as_str() {
            "--config" => config_path = Some(PathBuf::from(next(&mut i, "--config")?)),
            "--state-dir" => state_dir = Some(PathBuf::from(next(&mut i, "--state-dir")?)),
            "--orca-bin" => orca_bin = Some(next(&mut i, "--orca-bin")?),
            "--label" => label = Some(next(&mut i, "--label")?),
            "--interval" => {
                interval = Some(
                    next(&mut i, "--interval")?
                        .parse::<u32>()
                        .map_err(|_| ConfigError::invalid("invalid --interval integer"))?,
                );
            }
            "--dry-run" => dry_run = true,
            "--force-poll" => force_poll = true,
            "--json" => json = true,
            other => return Err(ConfigError::invalid(format!("unknown flag: {other}"))),
        }
        i += 1;
    }

    let command = match sub_kind {
        "run" => CliCommand::Run {
            dry_run,
            force_poll,
        },
        "status" => CliCommand::Status,
        "doctor" => CliCommand::Doctor,
        "launchd_install" => CliCommand::LaunchdInstall {
            label,
            interval,
            dry_run,
        },
        "launchd_uninstall" => CliCommand::LaunchdUninstall { label, dry_run },
        _ => CliCommand::LaunchdStatus { label },
    };
    Ok(CliArgs {
        command,
        config_path,
        state_dir,
        orca_bin,
        json,
    })
}
