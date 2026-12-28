//! Hardened macOS `launchd` LaunchAgent lifecycle management (`install`, `uninstall`, `status`).

#![cfg(unix)]

pub use crate::launchd_fs::{
    compute_watch_paths_and_hash, escape_xml_strict, render_launchd_plist, validate_launchd_label,
    verify_launchd_parent_dir,
};

use crate::config::ProbeRequest;
use crate::launchd_fs::{
    ExistingPlist, current_euid, extract_watch_hash_from_plist, inspect_existing_plist,
    verify_log_path_safe, write_plist_atomic,
};
use crate::path_guard::unlink_if_exists;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_LAUNCHD_LABEL: &str = "com.cmochance.agents-sync";

#[derive(Debug, Clone)]
pub struct LaunchdConfig {
    pub label: String,
    pub bin_path: PathBuf,
    pub plist_path: PathBuf,
    pub log_path: PathBuf,
    pub home_dir: PathBuf,
    pub explicit_home_dir: bool,
    pub config_path: PathBuf,
    pub explicit_config_path: bool,
    pub state_dir: PathBuf,
    pub explicit_state_dir: bool,
    pub orca_bin: Option<String>,
    pub curator_recipient: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LaunchctlOutput {
    pub status_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

pub trait LaunchctlRunner {
    fn bootout(&self, uid: u32, label: &str) -> Result<LaunchctlOutput, String>;
    fn bootstrap(&self, uid: u32, plist_path: &Path) -> Result<LaunchctlOutput, String>;
    fn print_loaded(&self, uid: u32, label: &str) -> Result<bool, String>;
}

#[derive(Debug, Clone, Default)]
pub struct SystemLaunchctlRunner;

impl LaunchctlRunner for SystemLaunchctlRunner {
    #[cfg(target_os = "macos")]
    fn bootout(&self, uid: u32, label: &str) -> Result<LaunchctlOutput, String> {
        let out = std::process::Command::new("/bin/launchctl")
            .args(["bootout", &format!("gui/{uid}/{label}")])
            .output()
            .map_err(|e| format!("launchctl_spawn_failed:{e}"))?;
        Ok(LaunchctlOutput {
            status_code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn bootout(&self, _uid: u32, _label: &str) -> Result<LaunchctlOutput, String> {
        Err("launchd_macos_only".to_string())
    }

    #[cfg(target_os = "macos")]
    fn bootstrap(&self, uid: u32, plist_path: &Path) -> Result<LaunchctlOutput, String> {
        let out = std::process::Command::new("/bin/launchctl")
            .args(["bootstrap", &format!("gui/{uid}")])
            .arg(plist_path)
            .output()
            .map_err(|e| format!("launchctl_spawn_failed:{e}"))?;
        Ok(LaunchctlOutput {
            status_code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn bootstrap(&self, _uid: u32, _plist_path: &Path) -> Result<LaunchctlOutput, String> {
        Err("launchd_macos_only".to_string())
    }

    #[cfg(target_os = "macos")]
    fn print_loaded(&self, uid: u32, label: &str) -> Result<bool, String> {
        let out = std::process::Command::new("/bin/launchctl")
            .args(["print", &format!("gui/{uid}/{label}")])
            .output()
            .map_err(|e| format!("launchctl_spawn_failed:{e}"))?;
        Ok(out.status.success())
    }

    #[cfg(not(target_os = "macos"))]
    fn print_loaded(&self, _uid: u32, _label: &str) -> Result<bool, String> {
        Ok(false)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchdResponse {
    pub ok: bool,
    pub action: String,
    pub label: String,
    pub plist_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub loaded: bool,
    #[serde(default)]
    pub watch_paths_stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watch_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plist_xml: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

fn err_resp(
    cfg: &LaunchdConfig,
    action: &str,
    dry_run: bool,
    code: &str,
    detail: impl Into<String>,
) -> LaunchdResponse {
    LaunchdResponse {
        ok: false,
        action: action.to_string(),
        label: cfg.label.clone(),
        plist_path: cfg.plist_path.to_string_lossy().to_string(),
        log_path: Some(cfg.log_path.to_string_lossy().to_string()),
        dry_run,
        installed: false,
        loaded: false,
        watch_paths_stale: false,
        watch_hash: None,
        watch_paths: Vec::new(),
        plist_xml: None,
        error_code: Some(code.to_string()),
        detail: Some(detail.into()),
    }
}

fn is_bootout_not_loaded(out: &LaunchctlOutput) -> bool {
    out.status_code == Some(3)
        || out.stderr.contains("No such process")
        || out.stderr.contains("Could not find service")
        || out.stdout.contains("No such process")
}

fn build_readonly_probe_req(cfg: &LaunchdConfig) -> ProbeRequest {
    ProbeRequest {
        state_dir: cfg.state_dir.to_string_lossy().to_string(),
        config_path: cfg.config_path.to_string_lossy().to_string(),
        explicit_config_path: cfg.explicit_config_path,
        home_dir: cfg.home_dir.to_string_lossy().to_string(),
        orca_bin: cfg.orca_bin.clone().unwrap_or_default(),
        curator_recipient: cfg.curator_recipient.clone().unwrap_or_default(),
        enabled: true,
        max_dispatches_per_run: 1,
        exclude_unit_ids: Vec::new(),
        manual_covered_fingerprints: Vec::new(),
    }
}

/// Installs (or previews with `dry_run = true`) the LaunchAgent plist and activates it via `runner`.
pub fn launchd_install(
    cfg: &LaunchdConfig,
    dry_run: bool,
    runner: &dyn LaunchctlRunner,
) -> LaunchdResponse {
    if let Err(c) = validate_launchd_label(&cfg.label) {
        return err_resp(cfg, "install", dry_run, c, "invalid launchd label");
    }
    let req = build_readonly_probe_req(cfg);
    let (watch_paths, watch_hash) =
        match compute_watch_paths_and_hash(&req, &cfg.home_dir, &cfg.state_dir) {
            Ok(v) => v,
            Err((c, m)) => return err_resp(cfg, "install", dry_run, c, m),
        };
    let xml = match render_launchd_plist(cfg, &watch_paths, &watch_hash) {
        Ok(x) => x,
        Err((c, m)) => return err_resp(cfg, "install", dry_run, c, m),
    };

    if dry_run {
        if let Err((c, m)) = verify_log_path_safe(&cfg.log_path, &cfg.home_dir, false) {
            return err_resp(cfg, "install", true, c, m);
        }
        match verify_launchd_parent_dir(&cfg.plist_path, &cfg.home_dir, false) {
            Ok(parent_dir) => {
                if let Some(leaf) = cfg.plist_path.file_name()
                    && let Err((c, m)) = inspect_existing_plist(&parent_dir, leaf, &cfg.label)
                {
                    return err_resp(cfg, "install", true, c, m);
                }
            }
            Err(("not_found", _)) => {}
            Err((c, m)) => return err_resp(cfg, "install", true, c, m),
        }
        return LaunchdResponse {
            ok: true,
            action: "install".to_string(),
            label: cfg.label.clone(),
            plist_path: cfg.plist_path.to_string_lossy().to_string(),
            log_path: Some(cfg.log_path.to_string_lossy().to_string()),
            dry_run: true,
            installed: false,
            loaded: false,
            watch_paths_stale: false,
            watch_hash: Some(watch_hash),
            watch_paths,
            plist_xml: Some(xml),
            error_code: None,
            detail: None,
        };
    }

    if let Err((c, m)) = verify_log_path_safe(&cfg.log_path, &cfg.home_dir, true) {
        return err_resp(cfg, "install", false, c, m);
    }
    let parent_dir = match verify_launchd_parent_dir(&cfg.plist_path, &cfg.home_dir, true) {
        Ok(d) => d,
        Err((c, m)) => return err_resp(cfg, "install", false, c, m),
    };
    let Some(leaf_os) = cfg.plist_path.file_name() else {
        return err_resp(
            cfg,
            "install",
            false,
            "invalid_path",
            "missing plist file name",
        );
    };
    let Some(leaf_name) = leaf_os.to_str() else {
        return err_resp(
            cfg,
            "install",
            false,
            "invalid_path",
            "non-UTF8 plist file name",
        );
    };
    let backup_bytes = match inspect_existing_plist(&parent_dir, leaf_os, &cfg.label) {
        Ok(ExistingPlist::Absent) => None,
        Ok(ExistingPlist::Managed { bytes, .. }) => Some(bytes),
        Err((c, m)) => return err_resp(cfg, "install", false, c, m),
    };

    let euid = current_euid();
    match runner.bootout(euid, &cfg.label) {
        Ok(out) if out.status_code == Some(0) || is_bootout_not_loaded(&out) => {}
        Ok(out) => {
            return err_resp(
                cfg,
                "install",
                false,
                "launchctl_bootout_failed",
                format!(
                    "launchctl bootout exited {:?}: {}",
                    out.status_code,
                    out.stderr.trim()
                ),
            );
        }
        Err(e) => return err_resp(cfg, "install", false, "launchctl_bootout_failed", e),
    }

    if let Err(e) = write_plist_atomic(&parent_dir, leaf_name, xml.as_bytes()) {
        return err_resp(cfg, "install", false, "plist_write_failed", e);
    }

    match runner.bootstrap(euid, &cfg.plist_path) {
        Ok(out) if out.status_code == Some(0) => LaunchdResponse {
            ok: true,
            action: "install".to_string(),
            label: cfg.label.clone(),
            plist_path: cfg.plist_path.to_string_lossy().to_string(),
            log_path: Some(cfg.log_path.to_string_lossy().to_string()),
            dry_run: false,
            installed: true,
            loaded: true,
            watch_paths_stale: false,
            watch_hash: Some(watch_hash),
            watch_paths,
            plist_xml: None,
            error_code: None,
            detail: None,
        },
        Ok(out) => {
            if let Some(prev) = backup_bytes {
                let _ = write_plist_atomic(&parent_dir, leaf_name, &prev);
            } else {
                let _ = unlink_if_exists(&parent_dir, leaf_name);
            }
            err_resp(
                cfg,
                "install",
                false,
                "launchctl_bootstrap_failed",
                format!(
                    "launchctl bootstrap exited {:?}: {}; rolled back plist. Re-run `agents-sync-probe launchd install` after fixing.",
                    out.status_code,
                    out.stderr.trim()
                ),
            )
        }
        Err(e) => {
            if let Some(prev) = backup_bytes {
                let _ = write_plist_atomic(&parent_dir, leaf_name, &prev);
            } else {
                let _ = unlink_if_exists(&parent_dir, leaf_name);
            }
            err_resp(cfg, "install", false, "launchctl_bootstrap_failed", e)
        }
    }
}

/// Safely uninstalls a managed LaunchAgent plist (refuses unmanaged plist deletion).
pub fn launchd_uninstall(
    cfg: &LaunchdConfig,
    dry_run: bool,
    runner: &dyn LaunchctlRunner,
) -> LaunchdResponse {
    if let Err(c) = validate_launchd_label(&cfg.label) {
        return err_resp(cfg, "uninstall", dry_run, c, "invalid launchd label");
    }
    let parent_dir = match verify_launchd_parent_dir(&cfg.plist_path, &cfg.home_dir, false) {
        Ok(d) => d,
        Err(("not_found", _)) => {
            return LaunchdResponse {
                ok: true,
                action: "uninstall".to_string(),
                label: cfg.label.clone(),
                plist_path: cfg.plist_path.to_string_lossy().to_string(),
                log_path: None,
                dry_run,
                installed: false,
                loaded: false,
                watch_paths_stale: false,
                watch_hash: None,
                watch_paths: Vec::new(),
                plist_xml: None,
                error_code: None,
                detail: None,
            };
        }
        Err((c, m)) => return err_resp(cfg, "uninstall", dry_run, c, m),
    };
    let Some(leaf_os) = cfg.plist_path.file_name() else {
        return err_resp(
            cfg,
            "uninstall",
            dry_run,
            "invalid_path",
            "missing plist file name",
        );
    };
    let Some(leaf_name) = leaf_os.to_str() else {
        return err_resp(
            cfg,
            "uninstall",
            dry_run,
            "invalid_path",
            "non-UTF8 plist file name",
        );
    };
    let existing = match inspect_existing_plist(&parent_dir, leaf_os, &cfg.label) {
        Ok(e) => e,
        Err((c, m)) => return err_resp(cfg, "uninstall", dry_run, c, m),
    };
    let was_installed = matches!(existing, ExistingPlist::Managed { .. });
    if dry_run {
        return LaunchdResponse {
            ok: true,
            action: "uninstall".to_string(),
            label: cfg.label.clone(),
            plist_path: cfg.plist_path.to_string_lossy().to_string(),
            log_path: None,
            dry_run: true,
            installed: was_installed,
            loaded: false,
            watch_paths_stale: false,
            watch_hash: None,
            watch_paths: Vec::new(),
            plist_xml: None,
            error_code: None,
            detail: None,
        };
    }

    let euid = current_euid();
    match runner.bootout(euid, &cfg.label) {
        Ok(out) if out.status_code == Some(0) || is_bootout_not_loaded(&out) => {}
        Ok(out) => {
            return err_resp(
                cfg,
                "uninstall",
                false,
                "launchctl_bootout_failed",
                format!(
                    "launchctl bootout exited {:?}: {}",
                    out.status_code,
                    out.stderr.trim()
                ),
            );
        }
        Err(e) => return err_resp(cfg, "uninstall", false, "launchctl_bootout_failed", e),
    }

    if was_installed && let Err(e) = unlink_if_exists(&parent_dir, leaf_name) {
        return err_resp(cfg, "uninstall", false, "plist_remove_failed", e);
    }

    LaunchdResponse {
        ok: true,
        action: "uninstall".to_string(),
        label: cfg.label.clone(),
        plist_path: cfg.plist_path.to_string_lossy().to_string(),
        log_path: None,
        dry_run: false,
        installed: false,
        loaded: false,
        watch_paths_stale: false,
        watch_hash: None,
        watch_paths: Vec::new(),
        plist_xml: None,
        error_code: None,
        detail: None,
    }
}

/// Pure read-only status inspection of the LaunchAgent plist, watch hash staleness, and load state.
pub fn launchd_status(cfg: &LaunchdConfig, runner: &dyn LaunchctlRunner) -> LaunchdResponse {
    if let Err(c) = validate_launchd_label(&cfg.label) {
        return err_resp(cfg, "status", false, c, "invalid launchd label");
    }
    let req = build_readonly_probe_req(cfg);
    let (watch_paths, current_hash) =
        match compute_watch_paths_and_hash(&req, &cfg.home_dir, &cfg.state_dir) {
            Ok(v) => v,
            Err((c, m)) => return err_resp(cfg, "status", false, c, m),
        };

    let (installed, plist_hash) =
        match verify_launchd_parent_dir(&cfg.plist_path, &cfg.home_dir, false) {
            Ok(parent_dir) => {
                let Some(leaf_os) = cfg.plist_path.file_name() else {
                    return err_resp(
                        cfg,
                        "status",
                        false,
                        "invalid_path",
                        "missing plist file name",
                    );
                };
                match inspect_existing_plist(&parent_dir, leaf_os, &cfg.label) {
                    Ok(ExistingPlist::Absent) => (false, None),
                    Ok(ExistingPlist::Managed { text, .. }) => {
                        (true, extract_watch_hash_from_plist(&text))
                    }
                    Err((c, m)) => return err_resp(cfg, "status", false, c, m),
                }
            }
            Err(("not_found", _)) => (false, None),
            Err((c, m)) => return err_resp(cfg, "status", false, c, m),
        };

    let loaded = runner
        .print_loaded(current_euid(), &cfg.label)
        .unwrap_or(false);
    let watch_paths_stale = installed && plist_hash.as_deref() != Some(current_hash.as_str());

    LaunchdResponse {
        ok: true,
        action: "status".to_string(),
        label: cfg.label.clone(),
        plist_path: cfg.plist_path.to_string_lossy().to_string(),
        log_path: Some(cfg.log_path.to_string_lossy().to_string()),
        dry_run: false,
        installed,
        loaded,
        watch_paths_stale,
        watch_hash: Some(current_hash),
        watch_paths,
        plist_xml: None,
        error_code: None,
        detail: None,
    }
}
