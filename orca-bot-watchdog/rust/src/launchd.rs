//! L2 macOS `launchd` LaunchAgent lifecycle management (`install`, `uninstall`, `status`).

#[path = "launchd_fs.rs"]
mod fs_ops;

pub use fs_ops::{escape_xml_strict, render_launchd_plist, validate_launchd_label};

use crate::config::WatchdogConfig;
use crate::fs_guard::{current_euid, unlink_if_exists};
use fs_ops::{
    ExistingPlist, inspect_existing_plist, verify_log_safe, verify_parent_dir, write_plist_atomic,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct LaunchdConfig {
    pub label: String,
    pub interval_secs: u32,
    pub bin_path: PathBuf,
    pub plist_path: PathBuf,
    pub log_path: PathBuf,
    pub home_dir: PathBuf,
    pub config_path: PathBuf,
    pub explicit_config_path: bool,
    pub state_dir: PathBuf,
    pub explicit_state_dir: bool,
    pub relay_state_dir: PathBuf,
    pub explicit_relay_state_dir: bool,
    pub explicit_interval: bool,
    pub orca_bin: Option<String>,
}

impl LaunchdConfig {
    pub fn from_watchdog(cfg: &WatchdogConfig) -> Self {
        let bin_path = std::env::current_exe()
            .ok()
            .and_then(|p| std::fs::canonicalize(&p).ok().or(Some(p)))
            .unwrap_or_else(|| cfg.home_dir.join(".local/bin/orca-bot-watchdog"));
        Self {
            label: cfg.label.clone(),
            interval_secs: cfg.thresholds.poll_interval_secs,
            bin_path,
            plist_path: cfg.plist_path.clone(),
            log_path: cfg.log_path.clone(),
            home_dir: cfg.home_dir.clone(),
            config_path: cfg.config_path.clone(),
            explicit_config_path: cfg.explicit_config_path,
            state_dir: cfg.state_dir.clone(),
            explicit_state_dir: cfg.explicit_state_dir,
            relay_state_dir: cfg.relay_state_dir.clone(),
            explicit_relay_state_dir: cfg.explicit_relay_state_dir,
            explicit_interval: cfg.explicit_interval,
            orca_bin: cfg.explicit_orca_bin.then(|| cfg.orca_bin.clone()),
        }
    }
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
    fn bootout(&self, _: u32, _: &str) -> Result<LaunchctlOutput, String> {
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
    fn bootstrap(&self, _: u32, _: &Path) -> Result<LaunchctlOutput, String> {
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
    fn print_loaded(&self, _: u32, _: &str) -> Result<bool, String> {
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plist_xml: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

fn is_not_loaded(out: &LaunchctlOutput) -> bool {
    out.status_code == Some(3)
        || out.stderr.contains("No such process")
        || out.stderr.contains("Could not find service")
}

fn make_resp(
    cfg: &LaunchdConfig,
    action: &str,
    ok: bool,
    dry_run: bool,
    installed: bool,
    loaded: bool,
) -> LaunchdResponse {
    LaunchdResponse {
        ok,
        action: action.to_string(),
        label: cfg.label.clone(),
        plist_path: cfg.plist_path.to_string_lossy().to_string(),
        log_path: Some(cfg.log_path.to_string_lossy().to_string()),
        dry_run,
        installed,
        loaded,
        plist_xml: None,
        error_code: None,
        detail: None,
    }
}

fn err_resp(
    cfg: &LaunchdConfig,
    action: &str,
    dry_run: bool,
    code: &str,
    detail: impl Into<String>,
) -> LaunchdResponse {
    let mut r = make_resp(cfg, action, false, dry_run, false, false);
    r.error_code = Some(code.to_string());
    r.detail = Some(detail.into());
    r
}

pub fn launchd_install(
    cfg: &LaunchdConfig,
    dry_run: bool,
    runner: &dyn LaunchctlRunner,
) -> LaunchdResponse {
    let xml = match render_launchd_plist(cfg) {
        Ok(x) => x,
        Err((c, m)) => return err_resp(cfg, "install", dry_run, c, m),
    };
    if let Err((c, m)) = verify_log_safe(&cfg.log_path, &cfg.home_dir, !dry_run) {
        return err_resp(cfg, "install", dry_run, c, m);
    }
    if dry_run {
        if let Ok(pdir) = verify_parent_dir(&cfg.plist_path, &cfg.home_dir, false)
            && let Some(leaf) = cfg.plist_path.file_name()
            && let Err((c, m)) = inspect_existing_plist(&pdir, leaf, &cfg.label)
        {
            return err_resp(cfg, "install", true, c, m);
        }
        let mut r = make_resp(cfg, "install", true, true, false, false);
        r.plist_xml = Some(xml);
        return r;
    }
    let parent = match verify_parent_dir(&cfg.plist_path, &cfg.home_dir, true) {
        Ok(d) => d,
        Err((c, m)) => return err_resp(cfg, "install", false, c, m),
    };
    let Some(leaf_os) = cfg.plist_path.file_name() else {
        return err_resp(cfg, "install", false, "invalid_path", "missing plist leaf");
    };
    let Some(leaf) = leaf_os.to_str() else {
        return err_resp(cfg, "install", false, "invalid_path", "non-UTF8 plist leaf");
    };
    let backup = match inspect_existing_plist(&parent, leaf_os, &cfg.label) {
        Ok(ExistingPlist::Absent) => None,
        Ok(ExistingPlist::Managed { bytes }) => Some(bytes),
        Err((c, m)) => return err_resp(cfg, "install", false, c, m),
    };
    let euid = current_euid();
    match runner.bootout(euid, &cfg.label) {
        Ok(o) if o.status_code == Some(0) || is_not_loaded(&o) => {}
        Ok(o) => {
            return err_resp(
                cfg,
                "install",
                false,
                "launchctl_bootout_failed",
                o.stderr.trim(),
            );
        }
        Err(e) => return err_resp(cfg, "install", false, "launchctl_bootout_failed", e),
    }
    if let Err(e) = write_plist_atomic(&parent, leaf, xml.as_bytes()) {
        return err_resp(cfg, "install", false, "plist_write_failed", e);
    }
    match runner.bootstrap(euid, &cfg.plist_path) {
        Ok(o) if o.status_code == Some(0) => make_resp(cfg, "install", true, false, true, true),
        res => {
            if let Some(prev) = backup {
                let _ = write_plist_atomic(&parent, leaf, &prev);
            } else {
                let _ = unlink_if_exists(&parent, leaf);
            }
            let msg = match res {
                Ok(o) => format!("bootstrap exited {:?}: {}", o.status_code, o.stderr.trim()),
                Err(e) => e,
            };
            err_resp(cfg, "install", false, "launchctl_bootstrap_failed", msg)
        }
    }
}

pub fn launchd_uninstall(
    cfg: &LaunchdConfig,
    dry_run: bool,
    runner: &dyn LaunchctlRunner,
) -> LaunchdResponse {
    if let Err(c) = validate_launchd_label(&cfg.label) {
        return err_resp(cfg, "uninstall", dry_run, c, "invalid label");
    }
    let parent = match verify_parent_dir(&cfg.plist_path, &cfg.home_dir, false) {
        Ok(d) => d,
        Err(("not_found", _)) => return make_resp(cfg, "uninstall", true, dry_run, false, false),
        Err((c, m)) => return err_resp(cfg, "uninstall", dry_run, c, m),
    };
    let Some(leaf_os) = cfg.plist_path.file_name() else {
        return err_resp(
            cfg,
            "uninstall",
            dry_run,
            "invalid_path",
            "missing plist leaf",
        );
    };
    let Some(leaf) = leaf_os.to_str() else {
        return err_resp(
            cfg,
            "uninstall",
            dry_run,
            "invalid_path",
            "non-UTF8 plist leaf",
        );
    };
    let was_installed = match inspect_existing_plist(&parent, leaf_os, &cfg.label) {
        Ok(ExistingPlist::Absent) => false,
        Ok(ExistingPlist::Managed { .. }) => true,
        Err((c, m)) => return err_resp(cfg, "uninstall", dry_run, c, m),
    };
    if dry_run {
        return make_resp(cfg, "uninstall", true, true, was_installed, false);
    }
    match runner.bootout(current_euid(), &cfg.label) {
        Ok(o) if o.status_code == Some(0) || is_not_loaded(&o) => {}
        Ok(o) => {
            return err_resp(
                cfg,
                "uninstall",
                false,
                "launchctl_bootout_failed",
                o.stderr.trim(),
            );
        }
        Err(e) => return err_resp(cfg, "uninstall", false, "launchctl_bootout_failed", e),
    }
    if was_installed && let Err(e) = unlink_if_exists(&parent, leaf) {
        return err_resp(cfg, "uninstall", false, "plist_remove_failed", e);
    }
    make_resp(cfg, "uninstall", true, false, false, false)
}

pub fn launchd_status(cfg: &LaunchdConfig, runner: &dyn LaunchctlRunner) -> LaunchdResponse {
    if let Err(c) = validate_launchd_label(&cfg.label) {
        return err_resp(cfg, "status", false, c, "invalid label");
    }
    let installed = match verify_parent_dir(&cfg.plist_path, &cfg.home_dir, false) {
        Ok(p) => match cfg.plist_path.file_name() {
            Some(l) => match inspect_existing_plist(&p, l, &cfg.label) {
                Ok(ExistingPlist::Absent) => false,
                Ok(ExistingPlist::Managed { .. }) => true,
                Err((c, m)) => return err_resp(cfg, "status", false, c, m),
            },
            None => return err_resp(cfg, "status", false, "invalid_path", "missing plist leaf"),
        },
        Err(("not_found", _)) => false,
        Err((c, m)) => return err_resp(cfg, "status", false, c, m),
    };
    let loaded = runner
        .print_loaded(current_euid(), &cfg.label)
        .unwrap_or(false);
    make_resp(cfg, "status", true, false, installed, loaded)
}
