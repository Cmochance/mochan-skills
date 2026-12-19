//! Subcommand parser and runner for `bundle`, `web-review`, `web-wait`, and `web-archive`.

use std::io::{self, Write};
use std::path::PathBuf;

use serde_json::json;

use crate::bundle::{
    BundleError, BundleRequest, DEFAULT_MAX_BUNDLE_BYTES, build_review_bundle,
    validate_max_bundle_bytes,
};
use crate::cli::{ParseOutcome, next_val, normalize_web_round, set_source};
use crate::config::{expand_home, load_web_config, load_web_config_with_extras};
use crate::diff::{DiffSource, validate_git_range};
use crate::orca_exec::WebSessionState;
use crate::router::ReviewTier;
use crate::web_gemini::{
    WebFailureOutcome, WebReviewOutcome, WebReviewOverrides, WebReviewRequest, WebWaitRequest,
    archive_web_session, run_web_review_with_overrides, wait_web_review_detailed,
};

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
    pub(super) reuse_project_thread: bool,
    pub(super) config_path: Option<PathBuf>,
    pub(super) json: bool,
}

#[derive(Debug, Clone)]
pub(super) struct WebWaitArgs {
    pub(super) project: String,
    pub(super) task: String,
    pub(super) round: Option<String>,
    pub(super) allow_local_fallback: bool,
    pub(super) config_path: Option<PathBuf>,
    pub(super) json: bool,
}

#[derive(Debug, Clone)]
pub(super) struct WebArchiveArgs {
    pub(super) project: String,
    pub(super) task: String,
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
            "--config" => {
                config_path = Some(expand_home(next_val(args, &mut i, "--config")?));
            }
            other => return Err(format!("unrecognized argument: {other}")),
        }
        i += 1;
    }

    let project = project.ok_or_else(|| "missing required --project <PROJ>".to_string())?;
    let task = task.ok_or_else(|| "missing required --task <TASK>".to_string())?;

    Ok(ParseOutcome::WebTask(WebTaskArgs {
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
        reuse_project_thread,
        config_path,
        json,
    }))
}

pub(super) fn parse_web_wait_args(args: &[String]) -> Result<ParseOutcome, String> {
    let mut project: Option<String> = None;
    let mut task: Option<String> = None;
    let mut round: Option<String> = None;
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
        allow_local_fallback,
        config_path,
        json,
    }))
}

pub(super) fn parse_web_archive_args(args: &[String]) -> Result<ParseOutcome, String> {
    let mut project: Option<String> = None;
    let mut task: Option<String> = None;
    let mut config_path = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--json" => json = true,
            "--project" => project = Some(next_val(args, &mut i, "--project")?.to_string()),
            "--task" => task = Some(next_val(args, &mut i, "--task")?.to_string()),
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
    let (web_cfg, extras) = match load_web_config_with_extras(args.config_path.as_deref()) {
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

    let effective_max_bytes = args
        .max_bundle_bytes
        .or(extras.max_bundle_bytes)
        .unwrap_or(DEFAULT_MAX_BUNDLE_BYTES);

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
        };
        emit_web_result(
            "web-review",
            args.json,
            run_web_review_with_overrides(&web_cfg, &req, &overrides),
        )
    }
}

pub(super) fn execute_web_wait(args: &WebWaitArgs) -> u8 {
    let web_cfg = match load_web_config(args.config_path.as_deref()) {
        Ok(c) => c,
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
        wait_web_review_detailed(&web_cfg, &req),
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

pub(super) fn execute_web_archive(args: &WebArchiveArgs) -> u8 {
    let web_cfg = match load_web_config(args.config_path.as_deref()) {
        Ok(c) => c,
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
