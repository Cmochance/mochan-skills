//! L2 config file validation and effective `WatchdogConfig` resolution.

#[path = "config_cli.rs"]
mod cli;

pub use cli::{CliArgs, CliCommand, parse_cli_args};

use crate::fs_guard::{
    read_regular_owned_utf8, validate_clean_abs_path, verify_strictly_under_home,
};
use crate::model::Thresholds;
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const DEFAULT_LAUNCHD_LABEL: &str = "com.cmochance.orca-bot-watchdog";
pub const DEFAULT_ORCA_BIN: &str = "/Applications/Orca.app/Contents/Resources/bin/orca";
const MAX_CONFIG_BYTES: usize = 65_536;

#[derive(Debug, Clone)]
pub struct WatchdogConfig {
    pub label: String,
    pub home_dir: PathBuf,
    pub config_path: PathBuf,
    pub explicit_config_path: bool,
    pub plist_path: PathBuf,
    pub log_path: PathBuf,
    pub state_dir: PathBuf,
    pub explicit_state_dir: bool,
    pub relay_state_dir: PathBuf,
    pub explicit_relay_state_dir: bool,
    pub orca_app_support_dir: PathBuf,
    pub orca_bots_dir: PathBuf,
    pub codex_sessions_dir: PathBuf,
    pub xdg_cache_home: PathBuf,
    pub trusted_workspace_roots: Vec<PathBuf>,
    pub orca_bin: String,
    pub explicit_orca_bin: bool,
    pub explicit_interval: bool,
    pub cli_cmd_timeout_ms: u64,
    pub tick_budget_ms: u64,
    pub thresholds: Thresholds,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub code: &'static str,
    pub message: String,
}

impl ConfigError {
    pub(crate) fn invalid(msg: impl Into<String>) -> Self {
        Self {
            code: "config_invalid",
            message: msg.into(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFileConfig {
    label: Option<String>,
    plist_path: Option<String>,
    log_path: Option<String>,
    state_dir: Option<String>,
    relay_state_dir: Option<String>,
    orca_app_support_dir: Option<String>,
    orca_bots_dir: Option<String>,
    codex_sessions_dir: Option<String>,
    xdg_cache_home: Option<String>,
    trusted_workspace_roots: Option<Vec<String>>,
    orca_bin: Option<String>,
    poll_interval_secs: Option<u32>,
    full_reconcile_every_ticks: Option<u32>,
    dropped_confirm_ticks: Option<u32>,
    human_attention_secs: Option<u64>,
    zero_cpu_deadlock_secs: Option<u64>,
    external_wait_grace_secs: Option<u64>,
    high_cpu_spin_secs: Option<u64>,
    high_cpu_duty_ratio: Option<f64>,
    min_sample_elapsed_ms: Option<u64>,
    max_sample_gap_ms: Option<u64>,
    settled_unanswered_secs: Option<u64>,
    max_bots_per_scheduled_sweep: Option<usize>,
    relay_pickup_idle_secs: Option<u64>,
    relay_pickup_max_secs: Option<u64>,
    cli_cmd_timeout_ms: Option<u64>,
    tick_budget_ms: Option<u64>,
}

impl WatchdogConfig {
    pub fn default_for_home(home_dir: &Path) -> Self {
        let xdg_cache_home = std::env::var("XDG_CACHE_HOME")
            .ok()
            .filter(|v| validate_clean_abs_path(v).is_ok())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir.join(".cache"));
        Self {
            label: DEFAULT_LAUNCHD_LABEL.to_string(),
            home_dir: home_dir.to_path_buf(),
            config_path: home_dir.join(".config/orca-bot-watchdog/config.local.json"),
            explicit_config_path: false,
            plist_path: home_dir.join(format!(
                "Library/LaunchAgents/{DEFAULT_LAUNCHD_LABEL}.plist"
            )),
            log_path: home_dir.join("Library/Logs/orca-bot-watchdog.log"),
            state_dir: home_dir.join(".local/state/orca-bot-watchdog"),
            explicit_state_dir: false,
            relay_state_dir: home_dir.join(".local/state/orca-bot-relay"),
            explicit_relay_state_dir: false,
            orca_app_support_dir: home_dir.join("Library/Application Support/orca"),
            orca_bots_dir: home_dir.join(".orca/bots"),
            codex_sessions_dir: home_dir.join(".codex/sessions"),
            xdg_cache_home,
            trusted_workspace_roots: vec![home_dir.join("alysechen/github")],
            orca_bin: DEFAULT_ORCA_BIN.to_string(),
            explicit_orca_bin: false,
            explicit_interval: false,
            cli_cmd_timeout_ms: 8_000,
            tick_budget_ms: 25_000,
            thresholds: Thresholds::default(),
        }
    }
}

pub fn expand_tilde(raw: &str, home_dir: &Path) -> Result<PathBuf, ConfigError> {
    let expanded = if raw == "~" {
        home_dir.to_string_lossy().to_string()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home_dir.join(rest).to_string_lossy().to_string()
    } else {
        raw.to_string()
    };
    validate_clean_abs_path(&expanded).map_err(|_| ConfigError::invalid("invalid path format"))?;
    Ok(PathBuf::from(expanded))
}

fn validate_label(label: &str) -> Result<(), ConfigError> {
    let ok = !label.is_empty()
        && label.len() <= 128
        && label != "."
        && !label.contains("..")
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    ok.then_some(())
        .ok_or_else(|| ConfigError::invalid("invalid launchd label"))
}

pub fn load_effective_config(
    cli: &CliArgs,
    home_dir: &Path,
) -> Result<WatchdogConfig, ConfigError> {
    let home_s = home_dir
        .to_str()
        .ok_or_else(|| ConfigError::invalid("non-UTF8 home dir"))?;
    validate_clean_abs_path(home_s).map_err(|_| ConfigError::invalid("invalid home dir"))?;

    let mut cfg = WatchdogConfig::default_for_home(home_dir);
    let mut explicit_max_gap = false;

    if let Some(p) = &cli.config_path {
        let s = p
            .to_str()
            .ok_or_else(|| ConfigError::invalid("non-UTF8 --config"))?;
        cfg.config_path = expand_tilde(s, home_dir)?;
        cfg.explicit_config_path = true;
    }
    let raw_text = match read_regular_owned_utf8(&cfg.config_path, MAX_CONFIG_BYTES) {
        Ok(Some(t)) => Some(t),
        Ok(None) if !cfg.explicit_config_path => None,
        Ok(None) => return Err(ConfigError::invalid("explicit config file not found")),
        Err(code) => {
            return Err(ConfigError::invalid(format!(
                "config file rejected: {code}"
            )));
        }
    };
    if let Some(text) = raw_text {
        let file_cfg: RawFileConfig = serde_json::from_str(&text)
            .map_err(|e| ConfigError::invalid(format!("invalid config JSON: {e}")))?;
        apply_file_config(&mut cfg, file_cfg, home_dir, &mut explicit_max_gap)?;
    }

    if let Some(sd) = &cli.state_dir {
        let s = sd
            .to_str()
            .ok_or_else(|| ConfigError::invalid("non-UTF8 --state-dir"))?;
        cfg.state_dir = expand_tilde(s, home_dir)?;
        cfg.explicit_state_dir = true;
    }
    if let Some(rsd) = &cli.relay_state_dir {
        let s = rsd
            .to_str()
            .ok_or_else(|| ConfigError::invalid("non-UTF8 --relay-state-dir"))?;
        cfg.relay_state_dir = expand_tilde(s, home_dir)?;
        cfg.explicit_relay_state_dir = true;
    }
    if let Some(ob) = &cli.orca_bin {
        validate_clean_abs_path(ob).map_err(|_| ConfigError::invalid("invalid --orca-bin"))?;
        cfg.orca_bin = ob.clone();
        cfg.explicit_orca_bin = true;
    }
    match &cli.command {
        CliCommand::Run { interval, .. } => {
            if let Some(iv) = interval {
                cfg.thresholds.poll_interval_secs = *iv;
                cfg.explicit_interval = true;
            }
        }
        CliCommand::Doctor { label }
        | CliCommand::LaunchdUninstall { label, .. }
        | CliCommand::LaunchdStatus { label } => {
            if let Some(l) = label {
                validate_label(l)?;
                cfg.label = l.clone();
                cfg.plist_path = home_dir.join(format!("Library/LaunchAgents/{l}.plist"));
            }
        }
        CliCommand::LaunchdInstall {
            label, interval, ..
        } => {
            if let Some(l) = label {
                validate_label(l)?;
                cfg.label = l.clone();
                cfg.plist_path = home_dir.join(format!("Library/LaunchAgents/{l}.plist"));
            }
            if let Some(iv) = interval {
                cfg.thresholds.poll_interval_secs = *iv;
                cfg.explicit_interval = true;
            }
        }
        CliCommand::Status => {}
    }

    if !explicit_max_gap {
        cfg.thresholds.max_sample_gap_ms =
            ((2 * u64::from(cfg.thresholds.poll_interval_secs) + 30) * 1000).min(900_000);
    }
    validate_config(&cfg)?;
    Ok(cfg)
}

fn apply_file_config(
    cfg: &mut WatchdogConfig,
    f: RawFileConfig,
    home: &Path,
    explicit_max_gap: &mut bool,
) -> Result<(), ConfigError> {
    if let Some(l) = f.label {
        validate_label(&l)?;
        cfg.plist_path = home.join(format!("Library/LaunchAgents/{l}.plist"));
        cfg.label = l;
    }
    if let Some(p) = f.plist_path {
        cfg.plist_path = expand_tilde(&p, home)?;
    }
    if let Some(p) = f.log_path {
        cfg.log_path = expand_tilde(&p, home)?;
    }
    if let Some(p) = f.state_dir {
        cfg.state_dir = expand_tilde(&p, home)?;
    }
    if let Some(p) = f.relay_state_dir {
        cfg.relay_state_dir = expand_tilde(&p, home)?;
    }
    if let Some(p) = f.orca_app_support_dir {
        cfg.orca_app_support_dir = expand_tilde(&p, home)?;
    }
    if let Some(p) = f.orca_bots_dir {
        cfg.orca_bots_dir = expand_tilde(&p, home)?;
    }
    if let Some(p) = f.codex_sessions_dir {
        cfg.codex_sessions_dir = expand_tilde(&p, home)?;
    }
    if let Some(p) = f.xdg_cache_home {
        cfg.xdg_cache_home = expand_tilde(&p, home)?;
    }
    if let Some(roots) = f.trusted_workspace_roots {
        cfg.trusted_workspace_roots = roots
            .into_iter()
            .map(|r| expand_tilde(&r, home))
            .collect::<Result<Vec<_>, _>>()?;
    }
    if let Some(ob) = f.orca_bin {
        validate_clean_abs_path(&ob).map_err(|_| ConfigError::invalid("invalid orca_bin"))?;
        cfg.orca_bin = ob;
    }
    if let Some(v) = f.poll_interval_secs {
        cfg.thresholds.poll_interval_secs = v;
    }
    if let Some(v) = f.full_reconcile_every_ticks {
        cfg.thresholds.full_reconcile_every_ticks = v;
    }
    if let Some(v) = f.dropped_confirm_ticks {
        cfg.thresholds.dropped_confirm_ticks = v;
    }
    if let Some(v) = f.human_attention_secs {
        cfg.thresholds.human_attention_secs = v;
    }
    if let Some(v) = f.zero_cpu_deadlock_secs {
        cfg.thresholds.zero_cpu_deadlock_secs = v;
    }
    if let Some(v) = f.external_wait_grace_secs {
        cfg.thresholds.external_wait_grace_secs = v;
    }
    if let Some(v) = f.high_cpu_spin_secs {
        cfg.thresholds.high_cpu_spin_secs = v;
    }
    if let Some(v) = f.high_cpu_duty_ratio {
        cfg.thresholds.high_cpu_duty_ratio = v;
    }
    if let Some(v) = f.min_sample_elapsed_ms {
        cfg.thresholds.min_sample_elapsed_ms = v;
    }
    if let Some(v) = f.max_sample_gap_ms {
        cfg.thresholds.max_sample_gap_ms = v;
        *explicit_max_gap = true;
    }
    if let Some(v) = f.settled_unanswered_secs {
        cfg.thresholds.settled_unanswered_secs = v;
    }
    if let Some(v) = f.max_bots_per_scheduled_sweep {
        cfg.thresholds.max_bots_per_scheduled_sweep = v;
    }
    if let Some(v) = f.relay_pickup_idle_secs {
        cfg.thresholds.relay_pickup_idle_secs = v;
    }
    if let Some(v) = f.relay_pickup_max_secs {
        cfg.thresholds.relay_pickup_max_secs = v;
    }
    if let Some(v) = f.cli_cmd_timeout_ms {
        cfg.cli_cmd_timeout_ms = v;
    }
    if let Some(v) = f.tick_budget_ms {
        cfg.tick_budget_ms = v;
    }
    Ok(())
}

fn check(cond: bool, msg: &str) -> Result<(), ConfigError> {
    cond.then_some(()).ok_or_else(|| ConfigError::invalid(msg))
}

fn validate_config(cfg: &WatchdogConfig) -> Result<(), ConfigError> {
    validate_label(&cfg.label)?;
    let th = &cfg.thresholds;
    let min_gap = u64::from(th.poll_interval_secs) * 1000 + 15_000;
    check(
        (15..=600).contains(&th.poll_interval_secs),
        "poll_interval_secs out of range",
    )?;
    check(
        (1..=120).contains(&th.full_reconcile_every_ticks),
        "full_reconcile_every_ticks out of range",
    )?;
    check(
        (2..=10).contains(&th.dropped_confirm_ticks),
        "dropped_confirm_ticks out of range",
    )?;
    check(
        (60..=3_600).contains(&th.human_attention_secs),
        "human_attention_secs out of range",
    )?;
    check(
        (120..=7_200).contains(&th.zero_cpu_deadlock_secs),
        "zero_cpu_deadlock_secs out of range",
    )?;
    check(
        th.external_wait_grace_secs >= th.zero_cpu_deadlock_secs
            && th.external_wait_grace_secs <= 14_400,
        "external_wait_grace_secs out of range",
    )?;
    check(
        (180..=7_200).contains(&th.high_cpu_spin_secs),
        "high_cpu_spin_secs out of range",
    )?;
    check(
        th.high_cpu_duty_ratio.is_finite() && (0.20..=1.00).contains(&th.high_cpu_duty_ratio),
        "high_cpu_duty_ratio out of range",
    )?;
    check(
        (1_000..=60_000).contains(&th.min_sample_elapsed_ms),
        "min_sample_elapsed_ms out of range",
    )?;
    check(
        (min_gap..=900_000).contains(&th.max_sample_gap_ms),
        "max_sample_gap_ms out of range",
    )?;
    check(
        (30..=3_600).contains(&th.settled_unanswered_secs),
        "settled_unanswered_secs out of range",
    )?;
    check(
        (1..=32).contains(&th.max_bots_per_scheduled_sweep),
        "max_bots_per_scheduled_sweep out of range",
    )?;
    check(
        (60..=3_600).contains(&th.relay_pickup_idle_secs),
        "relay_pickup_idle_secs out of range",
    )?;
    check(
        th.relay_pickup_max_secs >= th.relay_pickup_idle_secs && th.relay_pickup_max_secs <= 7_200,
        "relay_pickup_max_secs out of range",
    )?;
    check(
        (2_000..=20_000).contains(&cfg.cli_cmd_timeout_ms),
        "cli_cmd_timeout_ms out of range",
    )?;
    check(
        (5_000..=55_000).contains(&cfg.tick_budget_ms),
        "tick_budget_ms out of range",
    )?;
    check(
        (1..=16).contains(&cfg.trusted_workspace_roots.len()),
        "trusted_workspace_roots must have 1..=16 entries",
    )?;
    let check_under_home = |p: &Path| verify_strictly_under_home(p, &cfg.home_dir);
    check(
        cfg.trusted_workspace_roots
            .iter()
            .all(|r| check_under_home(r)),
        "trusted_workspace_roots must be verified strict subdirectories under $HOME",
    )?;
    check(
        check_under_home(&cfg.log_path),
        "log_path must be verified under $HOME",
    )?;
    check(
        check_under_home(&cfg.plist_path),
        "plist_path must be verified under $HOME",
    )?;
    check(
        check_under_home(&cfg.relay_state_dir),
        "relay_state_dir must be verified strictly under $HOME",
    )
}
