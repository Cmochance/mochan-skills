//! CLI argument definitions and strict parser for `orca-bot-watchdog`.

use super::ConfigError;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Run {
        interval: Option<u32>,
        dry_run: bool,
        force_poll: bool,
    },
    Status,
    Doctor {
        label: Option<String>,
    },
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
    pub relay_state_dir: Option<PathBuf>,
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

    let (
        mut config_path,
        mut state_dir,
        mut relay_state_dir,
        mut orca_bin,
        mut label,
        mut interval,
    ) = (None, None, None, None, None, None);
    let (mut seen_dry, mut seen_force, mut seen_json) = (false, false, false);

    let once = |already: bool, f: &str| -> Result<(), ConfigError> {
        if already {
            Err(ConfigError::invalid(format!("duplicate flag {f}")))
        } else {
            Ok(())
        }
    };

    while i < args.len() {
        let next = |idx: &mut usize, f: &str| -> Result<String, ConfigError> {
            *idx += 1;
            let v = args
                .get(*idx)
                .cloned()
                .ok_or_else(|| ConfigError::invalid(format!("missing value for {f}")))?;
            if v.is_empty() || v.starts_with("--") {
                return Err(ConfigError::invalid(format!("invalid value for {f}")));
            }
            Ok(v)
        };
        match args[i].as_str() {
            "--config" => {
                once(config_path.is_some(), "--config")?;
                config_path = Some(PathBuf::from(next(&mut i, "--config")?));
            }
            "--state-dir" => {
                once(state_dir.is_some(), "--state-dir")?;
                state_dir = Some(PathBuf::from(next(&mut i, "--state-dir")?));
            }
            "--relay-state-dir" => {
                once(relay_state_dir.is_some(), "--relay-state-dir")?;
                relay_state_dir = Some(PathBuf::from(next(&mut i, "--relay-state-dir")?));
            }
            "--orca-bin" => {
                once(orca_bin.is_some(), "--orca-bin")?;
                orca_bin = Some(next(&mut i, "--orca-bin")?);
            }
            "--label" => {
                once(label.is_some(), "--label")?;
                label = Some(next(&mut i, "--label")?);
            }
            "--interval" => {
                once(interval.is_some(), "--interval")?;
                interval = Some(
                    next(&mut i, "--interval")?
                        .parse::<u32>()
                        .map_err(|_| ConfigError::invalid("invalid --interval integer"))?,
                );
            }
            "--dry-run" => {
                once(seen_dry, "--dry-run")?;
                seen_dry = true;
            }
            "--force-poll" => {
                once(seen_force, "--force-poll")?;
                seen_force = true;
            }
            "--json" => {
                once(seen_json, "--json")?;
                seen_json = true;
            }
            _ => return Err(ConfigError::invalid("unknown or unsupported CLI flag")),
        }
        i += 1;
    }

    let reject = |bad: bool| -> Result<(), ConfigError> {
        if bad {
            Err(ConfigError::invalid("unsupported flag for subcommand"))
        } else {
            Ok(())
        }
    };

    let command = match sub_kind {
        "run" => {
            reject(label.is_some())?;
            CliCommand::Run {
                interval,
                dry_run: seen_dry,
                force_poll: seen_force,
            }
        }
        "status" => {
            reject(
                orca_bin.is_some()
                    || label.is_some()
                    || interval.is_some()
                    || seen_dry
                    || seen_force,
            )?;
            CliCommand::Status
        }
        "doctor" => {
            reject(interval.is_some() || seen_dry || seen_force)?;
            CliCommand::Doctor { label }
        }
        "launchd_install" => {
            reject(seen_force)?;
            CliCommand::LaunchdInstall {
                label,
                interval,
                dry_run: seen_dry,
            }
        }
        "launchd_uninstall" => {
            reject(
                config_path.is_some()
                    || state_dir.is_some()
                    || relay_state_dir.is_some()
                    || orca_bin.is_some()
                    || interval.is_some()
                    || seen_force,
            )?;
            CliCommand::LaunchdUninstall {
                label,
                dry_run: seen_dry,
            }
        }
        _ => {
            reject(
                config_path.is_some()
                    || state_dir.is_some()
                    || relay_state_dir.is_some()
                    || orca_bin.is_some()
                    || interval.is_some()
                    || seen_dry
                    || seen_force,
            )?;
            CliCommand::LaunchdStatus { label }
        }
    };

    Ok(CliArgs {
        command,
        config_path,
        state_dir,
        relay_state_dir,
        orca_bin,
        json: seen_json,
    })
}
