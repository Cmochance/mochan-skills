//! Health check engine: KB validation, macOS sub-ms fake screen-lock diagnosis, and hidden-app inspection.

use std::fs;
use std::io::ErrorKind;
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::{ResolvedPaths, read_regular_file_bounded};
use crate::model::LLMS_MAX_LINES;
use crate::store::{
    MAX_BUILTIN_INDEX_BYTES, MAX_LLMS_BYTES, MAX_OVERLAY_BYTES, load_index_file,
    verify_existing_local_dir,
};

pub const GEMINI_BUNDLE_ID: &str = "com.google.GeminiMacOS";
pub const MAX_BENCH_ITERATIONS: usize = 1000;
const UNHIDE_MAX_POLLS: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScreenLockProbeResult {
    pub sac_shield_showing: Option<bool>,
    pub notify_shield_state: u64,
    pub notify_screen_lock_ui_state: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunningAppInfo {
    pub pid: i32,
    pub bundle_id: String,
    pub localized_name: Option<String>,
    pub is_hidden: bool,
    pub is_active: bool,
    pub onscreen_window_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GeminiLogEvidence {
    pub checked: bool,
    pub log_file: Option<String>,
    pub minichat_hide_signature: bool,
    pub detail: Option<String>,
}

pub trait HostProbe {
    fn is_macos(&self) -> bool;
    fn probe_screen_lock(&self) -> Result<ScreenLockProbeResult, String>;
    fn probe_running_apps(&self, bundle_id: &str) -> Result<Vec<RunningAppInfo>, String>;
    fn unhide_app(&self, pid: i32) -> Result<bool, String>;
    fn check_gemini_minichat_log(&self) -> GeminiLogEvidence;
}

pub struct UnsupportedHostProbe;

impl HostProbe for UnsupportedHostProbe {
    fn is_macos(&self) -> bool {
        false
    }

    fn probe_screen_lock(&self) -> Result<ScreenLockProbeResult, String> {
        Err("unsupported_platform: macOS only".to_string())
    }

    fn probe_running_apps(&self, _bundle_id: &str) -> Result<Vec<RunningAppInfo>, String> {
        Err("unsupported_platform: macOS only".to_string())
    }

    fn unhide_app(&self, _pid: i32) -> Result<bool, String> {
        Err("unsupported_platform: macOS only".to_string())
    }

    fn check_gemini_minichat_log(&self) -> GeminiLogEvidence {
        GeminiLogEvidence {
            checked: false,
            log_file: None,
            minichat_hide_signature: false,
            detail: Some("unsupported_platform".to_string()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub app: Option<String>,
    pub unhide: bool,
    pub bench_lock: Option<usize>,
    pub poll_delay_ms: u64,
}

impl Default for DoctorOptions {
    fn default() -> Self {
        Self {
            app: None,
            unhide: false,
            bench_lock: None,
            poll_delay_ms: 25,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct KbHealthReport {
    pub healthy: bool,
    pub builtin_entries: usize,
    pub local_entries: usize,
    pub llms_lines: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScreenLockReport {
    pub status: String,
    pub healthy: bool,
    pub probe_completed: bool,
    pub sac_shield_showing: Option<bool>,
    pub notify_shield_state: Option<u64>,
    pub notify_screen_lock_ui_state: Option<u64>,
    pub matched_pitfall_id: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchLockReport {
    pub iterations: usize,
    pub first_call_us: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub max_us: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppVisibilityReport {
    pub target_bundle_id: String,
    pub status: String,
    pub healthy: bool,
    pub pids: Vec<i32>,
    pub instances: Vec<RunningAppInfo>,
    pub unhide_attempted: bool,
    pub gemini_log: Option<GeminiLogEvidence>,
    pub matched_pitfall_id: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub healthy: bool,
    pub kb_health: KbHealthReport,
    pub screen_lock: ScreenLockReport,
    pub bench_lock: Option<BenchLockReport>,
    pub app_visibility: Option<AppVisibilityReport>,
}

fn is_valid_bundle_id(s: &str) -> bool {
    if s.len() < 3 || s.len() > 160 || !s.is_ascii() {
        return false;
    }
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() < 2 {
        return false;
    }
    parts
        .iter()
        .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// Resolves known short aliases or validates a reverse-DNS macOS bundle identifier.
pub fn resolve_app_target(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("invalid_bundle_id: empty --app target".to_string());
    }
    let mapped = match trimmed.to_ascii_lowercase().as_str() {
        "gemini" | "gemini.app" => GEMINI_BUNDLE_ID,
        "safari" | "safari.app" => "com.apple.Safari",
        "chatgpt" | "chatgpt.app" | "dot" => "com.openai.chat",
        "orca" | "orca.app" => "com.stablyai.orca",
        _ => {
            if is_valid_bundle_id(trimmed) {
                return Ok(trimmed.to_string());
            }
            return Err(format!(
                "invalid_bundle_id: '{trimmed}' is not a known alias or valid bundle identifier"
            ));
        }
    };
    Ok(mapped.to_string())
}

fn inspect_kb_health(paths_res: Result<&ResolvedPaths, &str>) -> KbHealthReport {
    let mut errors = Vec::new();
    let mut builtin_entries = 0usize;
    let mut local_entries = 0usize;
    let mut llms_lines = 0usize;

    let paths = match paths_res {
        Ok(p) => p,
        Err(e) => {
            errors.push(e.to_string());
            return KbHealthReport {
                healthy: false,
                builtin_entries,
                local_entries,
                llms_lines,
                errors,
            };
        }
    };

    let index_path = paths.builtin_root.join("index.json");
    match load_index_file(&index_path, MAX_BUILTIN_INDEX_BYTES, true) {
        Ok(entries) => builtin_entries = entries.len(),
        Err(e) => errors.push(e),
    }

    let llms_path = paths.builtin_root.join("llms.txt");
    match read_regular_file_bounded(&llms_path, MAX_LLMS_BYTES) {
        Ok(text) => {
            llms_lines = text.lines().count();
            if llms_lines == 0 || llms_lines > LLMS_MAX_LINES {
                errors.push(format!(
                    "llms_line_budget_violation: llms.txt has {llms_lines} lines (expected 1..={LLMS_MAX_LINES})"
                ));
            }
        }
        Err(e) => errors.push(e),
    }

    match fs::symlink_metadata(&paths.local_dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => errors.push(format!(
            "insecure_local_dir: cannot stat '{}': {e}",
            paths.local_dir.display()
        )),
        Ok(_) => match verify_existing_local_dir(&paths.local_dir) {
            Err(e) => errors.push(e),
            Ok(()) => {
                let overlay_path = paths.local_dir.join("overlay.json");
                match fs::symlink_metadata(&overlay_path) {
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => errors.push(format!(
                        "io_error: cannot stat '{}': {e}",
                        overlay_path.display()
                    )),
                    Ok(_) => match load_index_file(&overlay_path, MAX_OVERLAY_BYTES, false) {
                        Ok(entries) => local_entries = entries.len(),
                        Err(e) => errors.push(e),
                    },
                }
            }
        },
    }

    KbHealthReport {
        healthy: errors.is_empty(),
        builtin_entries,
        local_entries,
        llms_lines,
        errors,
    }
}

fn inspect_screen_lock(
    probe: &dyn HostProbe,
    bench_iters: Option<usize>,
) -> (ScreenLockReport, Option<BenchLockReport>) {
    if !probe.is_macos() {
        return (
            ScreenLockReport {
                status: "unsupported_platform".to_string(),
                healthy: true,
                probe_completed: false,
                sac_shield_showing: None,
                notify_shield_state: None,
                notify_screen_lock_ui_state: None,
                matched_pitfall_id: None,
                error: None,
            },
            None,
        );
    }

    let first_start = Instant::now();
    let probe_res = probe.probe_screen_lock();
    let first_us = first_start.elapsed().as_micros() as u64;

    let report = match probe_res {
        Err(code) => ScreenLockReport {
            status: "probe_error".to_string(),
            healthy: false,
            probe_completed: false,
            sac_shield_showing: None,
            notify_shield_state: None,
            notify_screen_lock_ui_state: None,
            matched_pitfall_id: None,
            error: Some(code),
        },
        Ok(res) => match res.sac_shield_showing {
            None => ScreenLockReport {
                status: "probe_unavailable".to_string(),
                healthy: true,
                probe_completed: false,
                sac_shield_showing: None,
                notify_shield_state: Some(res.notify_shield_state),
                notify_screen_lock_ui_state: Some(res.notify_screen_lock_ui_state),
                matched_pitfall_id: None,
                error: None,
            },
            Some(true) => ScreenLockReport {
                status: "screen_locked".to_string(),
                healthy: true,
                probe_completed: true,
                sac_shield_showing: Some(true),
                notify_shield_state: Some(res.notify_shield_state),
                notify_screen_lock_ui_state: Some(res.notify_screen_lock_ui_state),
                matched_pitfall_id: None,
                error: None,
            },
            Some(false) => {
                let stale = res.notify_shield_state != 0 || res.notify_screen_lock_ui_state != 0;
                if stale {
                    ScreenLockReport {
                        status: "stale_fake_screen_lock".to_string(),
                        healthy: false,
                        probe_completed: true,
                        sac_shield_showing: Some(false),
                        notify_shield_state: Some(res.notify_shield_state),
                        notify_screen_lock_ui_state: Some(res.notify_screen_lock_ui_state),
                        matched_pitfall_id: Some("macos-notifyd-fake-screen-lock".to_string()),
                        error: None,
                    }
                } else {
                    ScreenLockReport {
                        status: "unlocked_clean".to_string(),
                        healthy: true,
                        probe_completed: true,
                        sac_shield_showing: Some(false),
                        notify_shield_state: Some(res.notify_shield_state),
                        notify_screen_lock_ui_state: Some(res.notify_screen_lock_ui_state),
                        matched_pitfall_id: None,
                        error: None,
                    }
                }
            }
        },
    };

    let bench = bench_iters.map(|iters| {
        let mut samples = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = Instant::now();
            let _ = probe.probe_screen_lock();
            samples.push(t0.elapsed().as_micros() as u64);
        }
        samples.sort_unstable();
        let p50_idx = (samples.len().saturating_sub(1)) / 2;
        let p95_idx = ((samples.len().saturating_sub(1)) * 95) / 100;
        BenchLockReport {
            iterations: iters,
            first_call_us: first_us,
            p50_us: samples[p50_idx],
            p95_us: samples[p95_idx],
            max_us: *samples.last().unwrap_or(&0),
        }
    });

    (report, bench)
}

fn inspect_app_visibility(
    probe: &dyn HostProbe,
    bundle_id: &str,
    unhide: bool,
    poll_delay_ms: u64,
) -> AppVisibilityReport {
    let gemini_log = if bundle_id == GEMINI_BUNDLE_ID {
        Some(probe.check_gemini_minichat_log())
    } else {
        None
    };

    let apps = match probe.probe_running_apps(bundle_id) {
        Ok(list) => list,
        Err(code) => {
            return AppVisibilityReport {
                target_bundle_id: bundle_id.to_string(),
                status: "app_probe_error".to_string(),
                healthy: false,
                pids: Vec::new(),
                instances: Vec::new(),
                unhide_attempted: false,
                gemini_log,
                matched_pitfall_id: None,
                error: Some(code),
            };
        }
    };

    if apps.is_empty() {
        return AppVisibilityReport {
            target_bundle_id: bundle_id.to_string(),
            status: "app_not_running".to_string(),
            healthy: true,
            pids: Vec::new(),
            instances: Vec::new(),
            unhide_attempted: false,
            gemini_log,
            matched_pitfall_id: None,
            error: None,
        };
    }

    let pids: Vec<i32> = apps.iter().map(|a| a.pid).collect();
    if apps.len() > 1 {
        return AppVisibilityReport {
            target_bundle_id: bundle_id.to_string(),
            status: "multiple_instances".to_string(),
            healthy: false,
            pids,
            instances: apps,
            unhide_attempted: false,
            gemini_log,
            matched_pitfall_id: None,
            error: None,
        };
    }

    let inst = &apps[0];
    let target_pid = inst.pid;

    if !inst.is_hidden {
        let (status, healthy) = if inst.onscreen_window_count > 0 {
            ("running_visible", true)
        } else {
            ("app_running_no_windows", false)
        };
        return AppVisibilityReport {
            target_bundle_id: bundle_id.to_string(),
            status: status.to_string(),
            healthy,
            pids,
            instances: apps,
            unhide_attempted: false,
            gemini_log,
            matched_pitfall_id: None,
            error: None,
        };
    }

    let matched_pitfall = if bundle_id == GEMINI_BUNDLE_ID {
        Some("gemini-app-minichat-ishidden".to_string())
    } else {
        None
    };

    if !unhide {
        let status = if inst.onscreen_window_count == 0 {
            "app_hidden_no_windows"
        } else {
            "app_hidden"
        };
        return AppVisibilityReport {
            target_bundle_id: bundle_id.to_string(),
            status: status.to_string(),
            healthy: false,
            pids,
            instances: apps,
            unhide_attempted: false,
            gemini_log,
            matched_pitfall_id: matched_pitfall,
            error: None,
        };
    }

    match probe.unhide_app(target_pid) {
        Err(code) => AppVisibilityReport {
            target_bundle_id: bundle_id.to_string(),
            status: "unhide_failed".to_string(),
            healthy: false,
            pids,
            instances: apps,
            unhide_attempted: true,
            gemini_log,
            matched_pitfall_id: matched_pitfall,
            error: Some(code),
        },
        Ok(false) => AppVisibilityReport {
            target_bundle_id: bundle_id.to_string(),
            status: "unhide_rejected".to_string(),
            healthy: false,
            pids,
            instances: apps,
            unhide_attempted: true,
            gemini_log,
            matched_pitfall_id: matched_pitfall,
            error: None,
        },
        Ok(true) => {
            let mut latest_apps = apps;
            for _ in 0..UNHIDE_MAX_POLLS {
                if poll_delay_ms > 0 {
                    thread::sleep(Duration::from_millis(poll_delay_ms));
                }
                match probe.probe_running_apps(bundle_id) {
                    Err(code) => {
                        return AppVisibilityReport {
                            target_bundle_id: bundle_id.to_string(),
                            status: "app_probe_error".to_string(),
                            healthy: false,
                            pids,
                            instances: latest_apps,
                            unhide_attempted: true,
                            gemini_log,
                            matched_pitfall_id: matched_pitfall,
                            error: Some(code),
                        };
                    }
                    Ok(now_apps) => {
                        let target_now = now_apps.iter().find(|a| a.pid == target_pid).cloned();
                        let now_pids: Vec<i32> = now_apps.iter().map(|a| a.pid).collect();
                        latest_apps = now_apps;
                        match target_now {
                            None => {
                                return AppVisibilityReport {
                                    target_bundle_id: bundle_id.to_string(),
                                    status: "app_exited_during_unhide".to_string(),
                                    healthy: false,
                                    pids: now_pids,
                                    instances: latest_apps,
                                    unhide_attempted: true,
                                    gemini_log,
                                    matched_pitfall_id: matched_pitfall,
                                    error: None,
                                };
                            }
                            Some(cur) if !cur.is_hidden && cur.onscreen_window_count > 0 => {
                                return AppVisibilityReport {
                                    target_bundle_id: bundle_id.to_string(),
                                    status: "app_unhidden_recovered".to_string(),
                                    healthy: true,
                                    pids: now_pids,
                                    instances: latest_apps,
                                    unhide_attempted: true,
                                    gemini_log,
                                    matched_pitfall_id: matched_pitfall,
                                    error: None,
                                };
                            }
                            Some(_) => {}
                        }
                    }
                }
            }
            let final_pids: Vec<i32> = latest_apps.iter().map(|a| a.pid).collect();
            AppVisibilityReport {
                target_bundle_id: bundle_id.to_string(),
                status: "unhide_timeout".to_string(),
                healthy: false,
                pids: final_pids,
                instances: latest_apps,
                unhide_attempted: true,
                gemini_log,
                matched_pitfall_id: matched_pitfall,
                error: None,
            }
        }
    }
}

/// Runs the full doctor pipeline, validating CLI options first (exit `2` on invalid args).
pub fn run_doctor(
    paths: Result<&ResolvedPaths, &str>,
    opts: &DoctorOptions,
    probe: &dyn HostProbe,
) -> Result<(i32, DoctorReport), (i32, String)> {
    if opts.unhide && opts.app.is_none() {
        return Err((
            2,
            "unhide_requires_app: --unhide requires --app <target>".to_string(),
        ));
    }
    if !probe.is_macos() && (opts.app.is_some() || opts.unhide) {
        return Err((
            2,
            "unsupported_platform: --app and --unhide are only supported on macOS".to_string(),
        ));
    }
    if let Some(iters) = opts.bench_lock
        && (iters == 0 || iters > MAX_BENCH_ITERATIONS)
    {
        return Err((
            2,
            format!("invalid_bench_lock: --bench-lock must be in 1..={MAX_BENCH_ITERATIONS}"),
        ));
    }

    let resolved_bundle = match opts.app.as_deref() {
        Some(raw) => Some(resolve_app_target(raw).map_err(|e| (2, e))?),
        None => None,
    };

    let kb_health = inspect_kb_health(paths);
    let (screen_lock, bench_lock) = inspect_screen_lock(probe, opts.bench_lock);
    let app_visibility = resolved_bundle
        .as_deref()
        .map(|bundle| inspect_app_visibility(probe, bundle, opts.unhide, opts.poll_delay_ms));

    let healthy = kb_health.healthy
        && screen_lock.healthy
        && app_visibility.as_ref().is_none_or(|a| a.healthy);
    let code = if healthy { 0 } else { 1 };

    Ok((
        code,
        DoctorReport {
            healthy,
            kb_health,
            screen_lock,
            bench_lock,
            app_visibility,
        },
    ))
}
