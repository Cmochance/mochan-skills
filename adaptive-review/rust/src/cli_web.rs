//! Subcommand parser and runner for `bundle`, `web-review`, `web-wait`, and `web-archive`.

use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;

use crate::bundle::{
    BundleError, BundleRequest, DEFAULT_FILE_HOOK_SNAPSHOT_BYTES, DEFAULT_MAX_BUNDLE_BYTES,
    build_review_bundle, validate_max_bundle_bytes,
};
use crate::cli::{ParseOutcome, next_val, normalize_web_round, set_source};
use crate::config::{
    DEFAULT_SLOT_WAIT_TIMEOUT_SECS, ReviewDelivery, expand_home,
    load_web_config_with_cli_overrides, load_web_config_with_extras,
    read_slot_wait_timeout_from_config, validate_slot_wait_timeout_secs, validate_slug,
};
use crate::diff::{DiffSource, validate_git_range};
use crate::gemini_app_pool::GeminiAppPoolOptions;
use crate::orca_exec::WebSessionState;
use crate::project_lease::release_ticket_slot_reservation;
use crate::router::ReviewTier;
use crate::web_gemini::{
    WebFailureOutcome, WebReviewOutcome, WebReviewOverrides, WebReviewRequest, WebWaitRequest,
    archive_web_session, run_web_review_with_overrides_and_pool_options,
    wait_web_review_detailed_with_log_dir,
};
use crate::web_state::is_non_downgradable_web_error_code;

#[derive(Debug, Clone)]
pub(super) struct WebTaskArgs {
    pub(super) is_web_review: bool,
    pub(super) repo: PathBuf,
    pub(super) source: DiffSource,
    pub(super) project: String,
    pub(super) task: String,
    pub(super) round: String,
    pub(super) tier_override: Option<ReviewTier>,
    pub(super) contract_file: Option<PathBuf>,
    pub(super) force_web: bool,
    pub(super) allow_local_fallback: bool,
    pub(super) max_bundle_bytes: Option<usize>,
    pub(super) model_override: Option<String>,
    pub(super) gemini_mode_override: Option<String>,
    pub(super) driver_override: Option<String>,
    pub(super) delivery_override: Option<String>,
    pub(super) mount_root_override: Option<PathBuf>,
    pub(super) inbox_dir_override: Option<PathBuf>,
    pub(super) slot_wait_timeout_secs: Option<u64>,
    pub(super) reuse_project_thread: bool,
    pub(super) config_path: Option<PathBuf>,
    pub(super) json: bool,
}

#[derive(Debug, Clone)]
pub(super) struct WebReleaseArgs {
    pub(super) project: String,
    pub(super) task: String,
    pub(super) force: bool,
    pub(super) config_path: Option<PathBuf>,
    pub(super) json: bool,
}

#[derive(Debug, Clone)]
pub(super) struct WebWaitArgs {
    pub(super) project: String,
    pub(super) task: String,
    pub(super) round: Option<String>,
    pub(super) driver_override: Option<String>,
    pub(super) allow_local_fallback: bool,
    pub(super) config_path: Option<PathBuf>,
    pub(super) json: bool,
}

#[derive(Debug, Clone)]
pub(super) struct WebArchiveArgs {
    pub(super) project: String,
    pub(super) task: String,
    pub(super) driver_override: Option<String>,
    pub(super) config_path: Option<PathBuf>,
    pub(super) json: bool,
}

pub(super) fn parse_web_task_args(
    args: &[String],
    is_web_review: bool,
) -> Result<ParseOutcome, String> {
    let mut repo = PathBuf::from(".");
    let mut source: Option<DiffSource> = None;
    let mut project: Option<String> = None;
    let mut task: Option<String> = None;
    let mut round = "R1".to_string();
    let mut tier_override = None;
    let mut contract_file = None;
    let mut force_web = false;
    let mut allow_local_fallback = false;
    let mut max_bundle_bytes = None;
    let mut model_override = None;
    let mut gemini_mode_override = None;
    let mut driver_override = None;
    let mut delivery_override = None;
    let mut mount_root_override = None;
    let mut inbox_dir_override = None;
    let mut slot_wait_timeout_secs = None;
    let mut reuse_project_thread = false;
    let mut config_path = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--json" => json = true,
            "--force-web" if is_web_review => force_web = true,
            "--allow-local-fallback" if is_web_review => allow_local_fallback = true,
            "--reuse-project-thread" if is_web_review => reuse_project_thread = true,
            "--staged" => set_source(&mut source, DiffSource::Staged)?,
            "-C" | "--repo" => {
                let flag = args[i].as_str();
                repo = expand_home(next_val(args, &mut i, flag)?);
            }
            "--range" => {
                let val = next_val(args, &mut i, "--range")?;
                validate_git_range(val)?;
                set_source(&mut source, DiffSource::Range(val.to_string()))?;
            }
            "--diff-file" => {
                let val = next_val(args, &mut i, "--diff-file")?;
                let resolved = if val == "-" {
                    "-".to_string()
                } else {
                    expand_home(val).to_string_lossy().into_owned()
                };
                set_source(&mut source, DiffSource::File(resolved))?;
            }
            "--project" => {
                project = Some(next_val(args, &mut i, "--project")?.to_string());
            }
            "--task" => {
                task = Some(next_val(args, &mut i, "--task")?.to_string());
            }
            "--round" => {
                round = normalize_web_round(next_val(args, &mut i, "--round")?)?;
            }
            "--tier" => {
                let val = next_val(args, &mut i, "--tier")?;
                tier_override = Some(ReviewTier::parse_override(val).ok_or_else(|| {
                    format!("invalid --tier '{val}' (expected quick|standard|thorough)")
                })?);
            }
            "--contract-file" => {
                contract_file = Some(expand_home(next_val(args, &mut i, "--contract-file")?));
            }
            "--max-bundle-bytes" => {
                let raw = next_val(args, &mut i, "--max-bundle-bytes")?;
                let parsed: usize = raw.trim().parse().map_err(|_| {
                    format!("invalid --max-bundle-bytes '{raw}' (expected unsigned integer bytes)")
                })?;
                max_bundle_bytes = Some(validate_max_bundle_bytes(parsed)?);
            }
            "--model" if is_web_review => {
                let raw = next_val(args, &mut i, "--model")?.trim();
                if raw.is_empty() {
                    return Err("--model must not be empty".to_string());
                }
                model_override = Some(raw.to_string());
            }
            "--gemini-mode" if is_web_review => {
                let raw = next_val(args, &mut i, "--gemini-mode")?.trim();
                if raw.is_empty() {
                    return Err("--gemini-mode must not be empty".to_string());
                }
                gemini_mode_override = Some(raw.to_string());
            }
            "--driver" if is_web_review => {
                let raw = next_val(args, &mut i, "--driver")?.trim();
                if raw.is_empty() {
                    return Err("--driver must not be empty".to_string());
                }
                driver_override = Some(raw.to_string());
            }
            "--delivery" if is_web_review => {
                let raw = next_val(args, &mut i, "--delivery")?.trim();
                if raw.is_empty() {
                    return Err("--delivery must not be empty".to_string());
                }
                delivery_override = Some(raw.to_string());
            }
            "--mount-root" if is_web_review => {
                mount_root_override = Some(expand_home(next_val(args, &mut i, "--mount-root")?));
            }
            "--inbox-dir" if is_web_review => {
                inbox_dir_override = Some(expand_home(next_val(args, &mut i, "--inbox-dir")?));
            }
            "--slot-wait-timeout-secs" if is_web_review => {
                let raw = next_val(args, &mut i, "--slot-wait-timeout-secs")?;
                let parsed: u64 = raw.trim().parse().map_err(|_| {
                    format!("invalid --slot-wait-timeout-secs '{raw}' (expected unsigned integer seconds)")
                })?;
                slot_wait_timeout_secs = Some(validate_slot_wait_timeout_secs(parsed)?);
            }
            "--config" => {
                config_path = Some(expand_home(next_val(args, &mut i, "--config")?));
            }
            other => return Err(format!("unrecognized argument: {other}")),
        }
        i += 1;
    }

    let project = project.ok_or_else(|| "missing required --project <PROJ>".to_string())?;
    let task = task.ok_or_else(|| "missing required --task <TASK>".to_string())?;

    Ok(ParseOutcome::WebTask(Box::new(WebTaskArgs {
        is_web_review,
        repo,
        source: source.unwrap_or(DiffSource::WorkingTree),
        project,
        task,
        round,
        tier_override,
        contract_file,
        force_web,
        allow_local_fallback,
        max_bundle_bytes,
        model_override,
        gemini_mode_override,
        driver_override,
        delivery_override,
        mount_root_override,
        inbox_dir_override,
        slot_wait_timeout_secs,
        reuse_project_thread,
        config_path,
        json,
    })))
}

pub(super) fn parse_web_wait_args(args: &[String]) -> Result<ParseOutcome, String> {
    let mut project: Option<String> = None;
    let mut task: Option<String> = None;
    let mut round: Option<String> = None;
    let mut driver_override: Option<String> = None;
    let mut allow_local_fallback = false;
    let mut config_path = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--json" => json = true,
            "--allow-local-fallback" => allow_local_fallback = true,
            "--project" => project = Some(next_val(args, &mut i, "--project")?.to_string()),
            "--task" => task = Some(next_val(args, &mut i, "--task")?.to_string()),
            "--round" => round = Some(normalize_web_round(next_val(args, &mut i, "--round")?)?),
            "--driver" => {
                let raw = next_val(args, &mut i, "--driver")?.trim();
                if raw.is_empty() {
                    return Err("--driver must not be empty".to_string());
                }
                driver_override = Some(raw.to_string());
            }
            "--config" => config_path = Some(expand_home(next_val(args, &mut i, "--config")?)),
            other => return Err(format!("unrecognized web-wait argument: {other}")),
        }
        i += 1;
    }
    let project = project.ok_or_else(|| "missing required --project <PROJ>".to_string())?;
    let task = task.ok_or_else(|| "missing required --task <TASK>".to_string())?;
    Ok(ParseOutcome::WebWait(WebWaitArgs {
        project,
        task,
        round,
        driver_override,
        allow_local_fallback,
        config_path,
        json,
    }))
}

pub(super) fn parse_web_release_args(args: &[String]) -> Result<ParseOutcome, String> {
    let mut project: Option<String> = None;
    let mut task: Option<String> = None;
    let mut force = false;
    let mut config_path = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--json" => json = true,
            "--force" => force = true,
            "--project" => project = Some(next_val(args, &mut i, "--project")?.to_string()),
            "--task" => task = Some(next_val(args, &mut i, "--task")?.to_string()),
            "--driver" => {
                let raw = next_val(args, &mut i, "--driver")?;
                if !raw.trim().eq_ignore_ascii_case("gemini-app") {
                    return Err(format!(
                        "web-release only supports --driver gemini-app (got '{raw}')"
                    ));
                }
            }
            "--config" => config_path = Some(expand_home(next_val(args, &mut i, "--config")?)),
            other => return Err(format!("unrecognized web-release argument: {other}")),
        }
        i += 1;
    }
    let project = project.ok_or_else(|| "missing required --project <PROJ>".to_string())?;
    let task = task.ok_or_else(|| "missing required --task <TASK>".to_string())?;
    Ok(ParseOutcome::WebRelease(WebReleaseArgs {
        project,
        task,
        force,
        config_path,
        json,
    }))
}

pub(super) fn parse_web_archive_args(args: &[String]) -> Result<ParseOutcome, String> {
    let mut project: Option<String> = None;
    let mut task: Option<String> = None;
    let mut driver_override: Option<String> = None;
    let mut config_path = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--json" => json = true,
            "--project" => project = Some(next_val(args, &mut i, "--project")?.to_string()),
            "--task" => task = Some(next_val(args, &mut i, "--task")?.to_string()),
            "--driver" => {
                let raw = next_val(args, &mut i, "--driver")?.trim();
                if raw.is_empty() {
                    return Err("--driver must not be empty".to_string());
                }
                driver_override = Some(raw.to_string());
            }
            "--config" => config_path = Some(expand_home(next_val(args, &mut i, "--config")?)),
            other => return Err(format!("unrecognized web-archive argument: {other}")),
        }
        i += 1;
    }
    let project = project.ok_or_else(|| "missing required --project <PROJ>".to_string())?;
    let task = task.ok_or_else(|| "missing required --task <TASK>".to_string())?;
    Ok(ParseOutcome::WebArchive(WebArchiveArgs {
        project,
        task,
        driver_override,
        config_path,
        json,
    }))
}

fn classify_web_config_load_failure(
    err: &str,
    tier: Option<ReviewTier>,
) -> Option<Box<WebFailureOutcome>> {
    let code = if err.starts_with("WEB_MODE_UNAVAILABLE:") {
        "WEB_MODE_UNAVAILABLE"
    } else if err.starts_with("WEB_THINKING_INVALID:") {
        "WEB_THINKING_INVALID"
    } else if err.starts_with("WEB_DRIVER_INVALID:") {
        "WEB_DRIVER_INVALID"
    } else if err.starts_with("WEB_DELIVERY_INVALID:") {
        "WEB_DELIVERY_INVALID"
    } else if err.starts_with("WEB_PROJECT_THREAD_UNSUPPORTED_DRIVER:") {
        "WEB_PROJECT_THREAD_UNSUPPORTED_DRIVER"
    } else {
        return None;
    };
    Some(Box::new(WebFailureOutcome {
        exit_code: 4,
        mode: "web_failed_pending_confirmation",
        tier,
        error_code: Some(code.to_string()),
        session_state: Some(WebSessionState::NotStarted),
        session_url: None,
        browser_page_id: None,
        bundle_path: None,
        requires_main_session_confirmation: true,
        message: err.to_string(),
    }))
}

pub(super) fn execute_web_task(args: &WebTaskArgs) -> u8 {
    let load_res = if args.is_web_review {
        load_web_config_with_cli_overrides(
            args.config_path.as_deref(),
            args.driver_override.as_deref(),
            args.gemini_mode_override.as_deref(),
            args.delivery_override.as_deref(),
        )
    } else {
        load_web_config_with_extras(args.config_path.as_deref())
    };
    let (web_cfg, extras) = match load_res {
        Ok(pair) => pair,
        Err(e) => {
            if args.is_web_review
                && let Some(fail) = classify_web_config_load_failure(&e, args.tier_override)
            {
                return emit_web_result("web-review", args.json, Err(fail));
            }
            let _ = writeln!(io::stderr().lock(), "ar-route: {e}");
            return 1;
        }
    };

    let default_bytes = if args.is_web_review && extras.delivery == ReviewDelivery::FileHook {
        DEFAULT_FILE_HOOK_SNAPSHOT_BYTES
    } else {
        DEFAULT_MAX_BUNDLE_BYTES
    };
    let effective_max_bytes = args
        .max_bundle_bytes
        .or(extras.max_bundle_bytes)
        .unwrap_or(default_bytes);

    if !args.is_web_review {
        let req = BundleRequest {
            repo: args.repo.clone(),
            source: args.source.clone(),
            project: args.project.clone(),
            task: args.task.clone(),
            round: args.round.clone(),
            tier_override: args.tier_override,
            contract_file: args.contract_file.clone(),
            max_bundle_bytes: effective_max_bytes,
        };
        match build_review_bundle(&req, &web_cfg.state_dir, &web_cfg.drive_root) {
            Ok(out) => {
                if args.json {
                    let payload = json!({
                        "ok": true,
                        "tier": out.tier.as_str(),
                        "selected_lenses": out.selected_lenses,
                        "dropped_lenses": out.dropped_lenses,
                        "bundled_files": out.bundled_files,
                        "skipped_files": out.skipped_files,
                        "state_bundle_path": out.state_bundle_path,
                        "drive_bundle_path": out.drive_bundle_path,
                        "bytes_written": out.bytes_written,
                    });
                    let _ = writeln!(io::stdout().lock(), "{payload}");
                } else {
                    let _ = writeln!(
                        io::stdout().lock(),
                        "[bundle] tier={} bytes={} drive={}",
                        out.tier.as_str(),
                        out.bytes_written,
                        out.drive_bundle_path.display()
                    );
                }
                0
            }
            Err(BundleError::SecretDetected { details }) => {
                let _ = writeln!(
                    io::stderr().lock(),
                    "ar-route bundle: SECRET_DETECTED_ABORT: {}",
                    details.join("; ")
                );
                3
            }
            Err(BundleError::Other(msg)) => {
                let _ = writeln!(io::stderr().lock(), "ar-route bundle: {msg}");
                1
            }
        }
    } else {
        let req = WebReviewRequest {
            repo: args.repo.clone(),
            source: args.source.clone(),
            project: args.project.clone(),
            task: args.task.clone(),
            round: args.round.clone(),
            tier_override: args.tier_override,
            contract_file: args.contract_file.clone(),
            force_web: args.force_web,
            allow_local_fallback: args.allow_local_fallback,
        };
        let overrides = WebReviewOverrides {
            model_override: args.model_override.clone(),
            gemini_mode_override: args.gemini_mode_override.clone(),
            reuse_project_thread: args.reuse_project_thread || extras.reuse_project_thread,
            max_bundle_bytes: Some(effective_max_bytes),
            r2_model_from_config: extras.gemini_r2_model,
            gemini_mode_by_tier: extras.gemini_mode_by_tier,
            gemini_thinking_explicit_none: extras.gemini_thinking_explicit_none,
            pre_submit_timeout_ms_override: None,
            delivery_override: Some(extras.delivery),
            mount_root_override: args.mount_root_override.clone().or(extras.mount_root),
            handoff_inbox_dir_override: args
                .inbox_dir_override
                .clone()
                .or(extras.handoff_inbox_dir),
            gemini_app_log_dir_override: extras.gemini_app_log_dir,
        };
        let cfg_slot_wait_secs =
            read_slot_wait_timeout_from_config(args.config_path.as_deref()).unwrap_or(None);
        let eff_slot_wait_secs = args
            .slot_wait_timeout_secs
            .or(cfg_slot_wait_secs)
            .unwrap_or_else(|| {
                web_cfg
                    .task_timeout_secs
                    .min(DEFAULT_SLOT_WAIT_TIMEOUT_SECS)
            });
        let pool_opts = GeminiAppPoolOptions {
            slot_wait_timeout: Some(Duration::from_secs(eff_slot_wait_secs)),
            local_safety_net_interval: None,
        };
        emit_web_result(
            "web-review",
            args.json,
            run_web_review_with_overrides_and_pool_options(&web_cfg, &req, &overrides, pool_opts),
        )
    }
}

pub(super) fn execute_web_wait(args: &WebWaitArgs) -> u8 {
    let (web_cfg, extras) = match load_web_config_with_cli_overrides(
        args.config_path.as_deref(),
        args.driver_override.as_deref(),
        None,
        None,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            if let Some(fail) = classify_web_config_load_failure(&e, None) {
                return emit_web_result("web-wait", args.json, Err(fail));
            }
            let _ = writeln!(io::stderr().lock(), "ar-route: {e}");
            return 1;
        }
    };
    let req = WebWaitRequest {
        project: args.project.clone(),
        task: args.task.clone(),
        round: args.round.clone(),
        allow_local_fallback: args.allow_local_fallback,
    };
    emit_web_result(
        "web-wait",
        args.json,
        wait_web_review_detailed_with_log_dir(&web_cfg, &req, extras.gemini_app_log_dir.as_deref()),
    )
}

fn emit_web_result(
    subcmd: &str,
    as_json: bool,
    res: Result<WebReviewOutcome, Box<WebFailureOutcome>>,
) -> u8 {
    match res {
        Ok(out) => {
            if as_json {
                let payload = json!({
                    "ok": true,
                    "mode": out.mode.as_str(),
                    "tier": out.tier.as_str(),
                    "session_url": out.session_url,
                    "raw_report_path": out.raw_report_path,
                    "bundle_path": out.bundle_path,
                    "review_decision": out.review_decision,
                    "error_code": out.error_code,
                    "warning": out.warning,
                });
                let _ = writeln!(io::stdout().lock(), "{payload}");
            } else {
                if let Some(w) = &out.warning {
                    let _ = writeln!(io::stdout().lock(), "{w}");
                }
                let _ = writeln!(
                    io::stdout().lock(),
                    "[{subcmd}] mode={} tier={} decision={} report={}",
                    out.mode.as_str(),
                    out.tier.as_str(),
                    out.review_decision.as_deref().unwrap_or("-"),
                    out.raw_report_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "-".to_string())
                );
            }
            0
        }
        Err(fail) => {
            if as_json && matches!(fail.exit_code, 4 | 5) {
                let payload = json!({
                    "ok": false,
                    "mode": fail.mode,
                    "tier": fail.tier.map(|t| t.as_str()),
                    "error_code": fail.error_code,
                    "session_state": fail.session_state.map(|s| s.as_str()),
                    "session_url": fail.session_url,
                    "browser_page_id": fail.browser_page_id,
                    "bundle_path": fail.bundle_path,
                    "requires_main_session_confirmation": fail.requires_main_session_confirmation,
                    "message": fail.message,
                });
                let _ = writeln!(io::stdout().lock(), "{payload}");
            }
            let _ = writeln!(io::stderr().lock(), "ar-route {subcmd}: {}", fail.message);
            fail.exit_code
        }
    }
}

pub(super) fn execute_web_release(args: &WebReleaseArgs) -> u8 {
    if let Err(e) =
        validate_slug("project", &args.project).and_then(|()| validate_slug("task", &args.task))
    {
        let _ = writeln!(io::stderr().lock(), "ar-route web-release: {e}");
        return 2;
    }
    let (web_cfg, _extras) = match load_web_config_with_cli_overrides(
        args.config_path.as_deref(),
        Some("gemini-app"),
        Some("Tasks"),
        Some("file-hook"),
    ) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "ar-route: {e}");
            return 1;
        }
    };
    match release_ticket_slot_reservation(&web_cfg.state_dir, &args.project, &args.task, args.force)
    {
        Ok(released_slots) => {
            let already_free = released_slots.is_empty();
            if args.json {
                let payload = json!({
                    "ok": true,
                    "mode": "web_slot_released",
                    "project": args.project,
                    "task": args.task,
                    "released_slots": released_slots,
                    "already_free": already_free,
                });
                let _ = writeln!(io::stdout().lock(), "{payload}");
            } else {
                let _ = writeln!(
                    io::stdout().lock(),
                    "[web-release] {}/{} released={:?} already_free={already_free}",
                    args.project,
                    args.task,
                    released_slots
                );
            }
            0
        }
        Err(err) => {
            let exit_code = if is_non_downgradable_web_error_code(err.code) {
                4
            } else {
                1
            };
            if args.json && exit_code == 4 {
                let payload = json!({
                    "ok": false,
                    "mode": "web_failed_pending_confirmation",
                    "error_code": err.code,
                    "session_state": err.session_state.as_str(),
                    "session_url": err.session_url,
                    "browser_page_id": err.browser_page_id,
                    "requires_main_session_confirmation": true,
                    "message": err.message,
                });
                let _ = writeln!(io::stdout().lock(), "{payload}");
            }
            let _ = writeln!(
                io::stderr().lock(),
                "ar-route web-release: {}: {}",
                err.code,
                err.message
            );
            exit_code
        }
    }
}

pub(super) fn execute_web_archive(args: &WebArchiveArgs) -> u8 {
    let (web_cfg, _extras) = match load_web_config_with_cli_overrides(
        args.config_path.as_deref(),
        args.driver_override.as_deref(),
        None,
        None,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "ar-route: {e}");
            return 1;
        }
    };
    match archive_web_session(&web_cfg, &args.project, &args.task) {
        Ok(out) => {
            if args.json {
                let payload = json!({
                    "ok": true,
                    "project": out.project,
                    "task": out.task,
                    "action": out.action,
                    "session_url": out.session_url,
                });
                let _ = writeln!(io::stdout().lock(), "{payload}");
            } else {
                let _ = writeln!(
                    io::stdout().lock(),
                    "[web-archive] {}/{} -> {}",
                    out.project,
                    out.task,
                    out.action
                );
            }
            0
        }
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "ar-route web-archive: {e}");
            1
        }
    }
}
