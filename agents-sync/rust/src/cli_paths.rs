//! CLI path and `orca` binary resolution aligned with legacy `probe-runner.mjs`.

#![cfg(unix)]

use crate::config::validate_clean_abs_path;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const DARWIN_ORCA_APP_BIN: &str = "/Applications/Orca.app/Contents/Resources/bin/orca";

#[derive(Debug, Clone, Default)]
pub struct CliPathOverrides {
    pub config_path: Option<String>,
    pub state_dir: Option<String>,
    pub home_dir: Option<String>,
    pub orca_bin: Option<String>,
    pub curator_recipient: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCliPaths {
    pub state_dir: PathBuf,
    pub config_path: PathBuf,
    pub explicit_config_path: bool,
    pub explicit_home_dir: bool,
    pub explicit_state_dir: bool,
    pub explicit_orca_bin: bool,
    pub home_dir: PathBuf,
    pub orca_bin: String,
    pub curator_recipient: String,
}

/// Validates an `--orca-bin` value:
/// - Values containing `'/'` must be clean absolute paths (preserving legitimate internal spaces).
/// - Bare command names (no `'/'`) must be non-empty, have no control chars/whitespace/backslashes,
///   must not start with `'-'`, and must not be `"."` or `".."`.
pub fn validate_orca_bin_value(raw: &str) -> Result<&str, &'static str> {
    if raw.is_empty() || raw.bytes().any(|b| b < 0x20 || b == 0x7f) || raw.contains('\\') {
        return Err("config_invalid");
    }
    if raw.contains('/') {
        let _ = validate_clean_abs_path(raw)?;
        Ok(raw)
    } else {
        if raw.starts_with('-')
            || raw == "."
            || raw == ".."
            || raw.bytes().any(|b| b.is_ascii_whitespace())
        {
            return Err("config_invalid");
        }
        Ok(raw)
    }
}

fn is_executable_file(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111) != 0,
        Err(_) => false,
    }
}

/// Resolves default paths and `orca` binary using injected environment values for deterministic testing.
#[allow(clippy::too_many_arguments)]
pub fn resolve_cli_paths_with_env(
    overrides: &CliPathOverrides,
    env_home: Option<&str>,
    env_orca_user_data: Option<&str>,
    env_xdg_data: Option<&str>,
    env_orca_cli: Option<&str>,
    is_macos: bool,
    darwin_app_bin_exists: bool,
) -> Result<ResolvedCliPaths, (&'static str, String)> {
    let explicit_home_override = overrides
        .home_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let explicit_home_dir = explicit_home_override.is_some();
    let raw_home = explicit_home_override
        .or_else(|| env_home.map(str::trim).filter(|s| !s.is_empty()))
        .ok_or(("config_invalid", "HOME directory is not set".to_string()))?;
    let home_dir = validate_clean_abs_path(raw_home)
        .map_err(|c| (c, "invalid homeDir".to_string()))?
        .to_path_buf();

    let (state_dir, explicit_state_dir) = if let Some(raw_state) = overrides
        .state_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let p = validate_clean_abs_path(raw_state)
            .map_err(|c| (c, "invalid stateDir".to_string()))?
            .to_path_buf();
        (p, true)
    } else if let Some(orca_data) = env_orca_user_data
        .map(str::trim)
        .filter(|s| validate_clean_abs_path(s).is_ok())
    {
        (
            PathBuf::from(orca_data).join("plugins-data/agents-sync/private"),
            true,
        )
    } else if is_macos {
        (
            home_dir.join("Library/Application Support/orca/plugins-data/agents-sync/private"),
            false,
        )
    } else if let Some(xdg) = env_xdg_data
        .map(str::trim)
        .filter(|s| validate_clean_abs_path(s).is_ok())
    {
        (
            PathBuf::from(xdg).join("orca/plugins-data/agents-sync/private"),
            true,
        )
    } else {
        (
            home_dir.join(".local/share/orca/plugins-data/agents-sync/private"),
            false,
        )
    };

    let (config_path, explicit_config_path) = if let Some(raw_cfg) = overrides
        .config_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let p = validate_clean_abs_path(raw_cfg)
            .map_err(|c| (c, "invalid configPath".to_string()))?
            .to_path_buf();
        (p, true)
    } else {
        (
            home_dir.join(".config/agents-sync/config.local.json"),
            false,
        )
    };

    let (orca_bin, explicit_orca_bin) = if let Some(raw_bin) = overrides
        .orca_bin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let validated =
            validate_orca_bin_value(raw_bin).map_err(|c| (c, "invalid orcaBin".to_string()))?;
        (validated.to_string(), true)
    } else if let Some(env_bin) = env_orca_cli
        .map(str::trim)
        .filter(|s| validate_clean_abs_path(s).is_ok())
    {
        (env_bin.to_string(), true)
    } else if is_macos && darwin_app_bin_exists {
        (DARWIN_ORCA_APP_BIN.to_string(), false)
    } else {
        ("orca".to_string(), false)
    };

    let curator_recipient = overrides
        .curator_recipient
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    Ok(ResolvedCliPaths {
        state_dir,
        config_path,
        explicit_config_path,
        explicit_home_dir,
        explicit_state_dir,
        explicit_orca_bin,
        home_dir,
        orca_bin,
        curator_recipient,
    })
}

/// Resolves default paths and `orca` binary from the current process environment.
pub fn resolve_cli_paths(
    overrides: &CliPathOverrides,
) -> Result<ResolvedCliPaths, (&'static str, String)> {
    let env_home = std::env::var("HOME").ok();
    let env_orca_user_data = std::env::var("ORCA_USER_DATA_PATH").ok();
    let env_xdg_data = std::env::var("XDG_DATA_HOME").ok();
    let env_orca_cli = std::env::var("ORCA_CLI_COMMAND").ok();
    let is_macos = cfg!(target_os = "macos");
    let darwin_exists = is_macos && is_executable_file(Path::new(DARWIN_ORCA_APP_BIN));
    resolve_cli_paths_with_env(
        overrides,
        env_home.as_deref(),
        env_orca_user_data.as_deref(),
        env_xdg_data.as_deref(),
        env_orca_cli.as_deref(),
        is_macos,
        darwin_exists,
    )
}
