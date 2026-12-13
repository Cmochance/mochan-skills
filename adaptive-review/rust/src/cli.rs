//! CLI parser and entry point for `ar-route` (routing, R2 gate, and Web Gemini subcommands).

use std::io::{self, Write};
use std::path::PathBuf;

use serde_json::json;

use crate::bundle::{BundleError, BundleRequest, DEFAULT_MAX_BUNDLE_BYTES, build_review_bundle};
use crate::config::{default_config_path, expand_home, load_web_config};
use crate::diff::{DiffSource, load_diff, validate_git_range};
use crate::orca_exec::WebSessionState;
use crate::report::{format_r2_json, format_r2_text, format_route_json, format_route_text};
use crate::router::{ReviewTier, evaluate_r2_gate, route_diff};
use crate::scanner::scan_static_flags;
use crate::sync_skill::sync_skill_to_drive;
use crate::web_gemini::{
    WebFailureOutcome, WebReviewOutcome, WebReviewRequest, WebWaitRequest, archive_web_session,
    run_web_review_detailed, wait_web_review_detailed,
};

const USAGE: &str = "\
usage:
  ar-route [-h] [-V] [--mode {route,r2-check}] [-C DIR]
           [--range REVSPEC | --staged | --diff-file PATH]
           [--tier {quick,standard,thorough}]
           [--round N] [--prev-had-high] [--json]
  ar-route sync-skill [--skill-dir DIR] [--drive-root DIR] [--config PATH] [--json]
  ar-route bundle [-C DIR] [--range REVSPEC | --staged | --diff-file PATH]
           --project PROJ --task TASK [--round R1|R2]
           [--tier {quick,standard,thorough}] [--contract-file PATH]
           [--config PATH] [--json]
  ar-route web-review [-C DIR] [--range REVSPEC | --staged | --diff-file PATH]
           --project PROJ --task TASK [--round R1|R2]
           [--tier {quick,standard,thorough}] [--contract-file PATH]
           [--force-web] [--allow-local-fallback] [--config PATH] [--json]
  ar-route web-wait --project PROJ --task TASK [--round R1|R2]
           [--allow-local-fallback] [--config PATH] [--json]
  ar-route web-archive --project PROJ --task TASK [--config PATH] [--json]

Deterministic anti-noise diff router, 0-token static gate scanner, R2 decider, and Web Gemini bridge.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Route,
    R2Check,
}

#[derive(Debug, Clone)]
struct CliArgs {
    mode: Mode,
    repo: PathBuf,
    source: DiffSource,
    tier_override: Option<ReviewTier>,
    round: u32,
    prev_had_high: bool,
    json: bool,
}

#[derive(Debug, Clone)]
struct SyncSkillArgs {
    skill_dir: Option<PathBuf>,
    drive_root: Option<PathBuf>,
    config_path: Option<PathBuf>,
    json: bool,
}

#[derive(Debug, Clone)]
struct WebTaskArgs {
    is_web_review: bool,
    repo: PathBuf,
    source: DiffSource,
    project: String,
    task: String,
    round: String,
    tier_override: Option<ReviewTier>,
    contract_file: Option<PathBuf>,
    force_web: bool,
    allow_local_fallback: bool,
    config_path: Option<PathBuf>,
    json: bool,
}

#[derive(Debug, Clone)]
struct WebWaitArgs {
    project: String,
    task: String,
    round: Option<String>,
    allow_local_fallback: bool,
    config_path: Option<PathBuf>,
    json: bool,
}

#[derive(Debug, Clone)]
struct WebArchiveArgs {
    project: String,
    task: String,
    config_path: Option<PathBuf>,
    json: bool,
}

enum ParseOutcome {
    Help,
    Version,
    Run(CliArgs),
    SyncSkill(SyncSkillArgs),
    WebTask(WebTaskArgs),
    WebWait(WebWaitArgs),
    WebArchive(WebArchiveArgs),
}

pub fn run<I, S>(args: I) -> u8
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let raw: Vec<String> = args.into_iter().map(Into::into).collect();
    let normalized = normalize_equals_flags(&raw);
    match parse_dispatch(&normalized) {
        Ok(ParseOutcome::Help) => {
            let _ = writeln!(io::stdout().lock(), "{USAGE}");
            0
        }
        Ok(ParseOutcome::Version) => {
            let _ = writeln!(
                io::stdout().lock(),
                "ar-route {}",
                env!("CARGO_PKG_VERSION")
            );
            0
        }
        Ok(ParseOutcome::Run(cfg)) => execute_legacy(&cfg),
        Ok(ParseOutcome::SyncSkill(cfg)) => execute_sync_skill(&cfg),
        Ok(ParseOutcome::WebTask(cfg)) => execute_web_task(&cfg),
        Ok(ParseOutcome::WebWait(cfg)) => execute_web_wait(&cfg),
        Ok(ParseOutcome::WebArchive(cfg)) => execute_web_archive(&cfg),
        Err(msg) => {
            let _ = writeln!(io::stderr().lock(), "ar-route: error: {msg}");
            2
        }
    }
}

fn normalize_equals_flags(raw: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(raw.len() + 4);
    for tok in raw {
        if tok.starts_with("--")
            && tok.len() > 3
            && let Some((flag, val)) = tok.split_once('=')
        {
            out.push(flag.to_string());
            out.push(val.to_string());
        } else {
            out.push(tok.clone());
        }
    }
    out
}

fn normalize_web_round(raw: &str) -> Result<String, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "1" | "R1" => Ok("R1".to_string()),
        "2" | "R2" => Ok("R2".to_string()),
        _ => Err(format!(
            "invalid --round '{raw}' for web/bundle command (expected R1|R2 or 1|2)"
        )),
    }
}

fn parse_dispatch(args: &[String]) -> Result<ParseOutcome, String> {
    match args.first().map(String::as_str) {
        Some("sync-skill") => parse_sync_skill_args(&args[1..]),
        Some("bundle") => parse_web_task_args(&args[1..], false),
        Some("web-review") => parse_web_task_args(&args[1..], true),
        Some("web-wait") => parse_web_wait_args(&args[1..]),
        Some("web-archive") => parse_web_archive_args(&args[1..]),
        _ => parse_legacy_args(args),
    }
}

fn parse_sync_skill_args(args: &[String]) -> Result<ParseOutcome, String> {
    let mut skill_dir = None;
    let mut drive_root = None;
    let mut config_path = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--json" => json = true,
            "--skill-dir" => {
                skill_dir = Some(expand_home(next_val(args, &mut i, "--skill-dir")?));
            }
            "--drive-root" => {
                drive_root = Some(expand_home(next_val(args, &mut i, "--drive-root")?));
            }
            "--config" => {
                config_path = Some(expand_home(next_val(args, &mut i, "--config")?));
            }
            other => return Err(format!("unrecognized sync-skill argument: {other}")),
        }
        i += 1;
    }
    Ok(ParseOutcome::SyncSkill(SyncSkillArgs {
        skill_dir,
        drive_root,
        config_path,
        json,
    }))
}

fn parse_web_task_args(args: &[String], is_web_review: bool) -> Result<ParseOutcome, String> {
    let mut repo = PathBuf::from(".");
    let mut source: Option<DiffSource> = None;
    let mut project: Option<String> = None;
    let mut task: Option<String> = None;
    let mut round = "R1".to_string();
    let mut tier_override = None;
    let mut contract_file = None;
    let mut force_web = false;
    let mut allow_local_fallback = false;
    let mut config_path = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--json" => json = true,
            "--force-web" if is_web_review => force_web = true,
            "--allow-local-fallback" if is_web_review => allow_local_fallback = true,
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
        config_path,
        json,
    }))
}

fn parse_web_wait_args(args: &[String]) -> Result<ParseOutcome, String> {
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

fn parse_web_archive_args(args: &[String]) -> Result<ParseOutcome, String> {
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

fn parse_legacy_args(args: &[String]) -> Result<ParseOutcome, String> {
    let mut mode = Mode::Route;
    let mut repo = PathBuf::from(".");
    let mut source: Option<DiffSource> = None;
    let mut tier_override: Option<ReviewTier> = None;
    let mut round: u32 = 1;
    let mut prev_had_high = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "-V" | "--version" => return Ok(ParseOutcome::Version),
            "--staged" => set_source(&mut source, DiffSource::Staged)?,
            "--prev-had-high" => prev_had_high = true,
            "--json" => json = true,
            "--mode" => {
                let val = next_val(args, &mut i, "--mode")?;
                mode = parse_mode(val)?;
            }
            "-C" | "--repo" => {
                let val = next_val(args, &mut i, arg)?;
                repo = expand_home(val);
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
            "--tier" => {
                let val = next_val(args, &mut i, "--tier")?;
                tier_override = Some(ReviewTier::parse_override(val).ok_or_else(|| {
                    format!("invalid --tier '{val}' (expected quick|standard|thorough)")
                })?);
            }
            "--round" => {
                let val = next_val(args, &mut i, "--round")?;
                let parsed: u32 = val
                    .parse()
                    .map_err(|_| format!("invalid --round '{val}' (expected positive integer)"))?;
                if parsed == 0 {
                    return Err("--round must be >= 1".to_string());
                }
                round = parsed;
            }
            other => return Err(format!("unrecognized argument: {other}")),
        }
        i += 1;
    }

    Ok(ParseOutcome::Run(CliArgs {
        mode,
        repo,
        source: source.unwrap_or(DiffSource::WorkingTree),
        tier_override,
        round,
        prev_had_high,
        json,
    }))
}

fn next_val<'a>(args: &'a [String], idx: &mut usize, flag: &str) -> Result<&'a str, String> {
    *idx += 1;
    args.get(*idx)
        .map(String::as_str)
        .ok_or_else(|| format!("argument {flag}: expected one value"))
}

fn set_source(slot: &mut Option<DiffSource>, src: DiffSource) -> Result<(), String> {
    if slot.is_some() {
        return Err("only one of --range, --staged, or --diff-file may be specified".to_string());
    }
    *slot = Some(src);
    Ok(())
}

fn parse_mode(s: &str) -> Result<Mode, String> {
    match s {
        "route" => Ok(Mode::Route),
        "r2-check" => Ok(Mode::R2Check),
        _ => Err(format!("invalid --mode '{s}' (expected route|r2-check)")),
    }
}

fn execute_legacy(cfg: &CliArgs) -> u8 {
    let summary = match load_diff(&cfg.repo, &cfg.source) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "ar-route: {e}");
            return 1;
        }
    };
    let scan = scan_static_flags(&summary);
    let output = match cfg.mode {
        Mode::Route => {
            let decision = route_diff(&summary, &scan, cfg.tier_override);
            if cfg.json {
                format_route_json(&summary, &scan, &decision)
            } else {
                format_route_text(&summary, &scan, &decision)
            }
        }
        Mode::R2Check => {
            let decision = evaluate_r2_gate(&summary, &scan, cfg.round, cfg.prev_had_high);
            if cfg.json {
                format_r2_json(&summary, &scan, &decision)
            } else {
                format_r2_text(&summary, &scan, &decision)
            }
        }
    };
    let _ = write!(io::stdout().lock(), "{output}");
    if !output.ends_with('\n') {
        let _ = writeln!(io::stdout().lock());
    }
    0
}

fn execute_sync_skill(args: &SyncSkillArgs) -> u8 {
    let cfg_exists =
        args.config_path.is_some() || default_config_path().map(|p| p.exists()).unwrap_or(false);
    let loaded_cfg = if cfg_exists {
        match load_web_config(args.config_path.as_deref()) {
            Ok(c) => Some(c),
            Err(e) => {
                let _ = writeln!(io::stderr().lock(), "ar-route sync-skill: {e}");
                return 1;
            }
        }
    } else {
        None
    };

    let drive_root = match args
        .drive_root
        .clone()
        .or_else(|| loaded_cfg.as_ref().map(|c| c.drive_root.clone()))
    {
        Some(d) => d,
        None => {
            let _ = writeln!(
                io::stderr().lock(),
                "ar-route sync-skill: missing --drive-root or config.local.json drive_root"
            );
            return 2;
        }
    };
    let skill_dir = args
        .skill_dir
        .clone()
        .or_else(|| loaded_cfg.and_then(|c| c.skill_src_dir))
        .unwrap_or_else(|| expand_home("~/.agents/skills/adaptive-review"));

    match sync_skill_to_drive(&skill_dir, &drive_root) {
        Ok(out) => {
            if args.json {
                let payload = json!({
                    "ok": true,
                    "output_path": out.output_path,
                    "included_files": out.included_files,
                    "bytes_written": out.bytes_written,
                });
                let _ = writeln!(io::stdout().lock(), "{payload}");
            } else {
                let _ = writeln!(
                    io::stdout().lock(),
                    "[sync-skill] wrote {} bytes ({} files) -> {}",
                    out.bytes_written,
                    out.included_files.len(),
                    out.output_path.display()
                );
            }
            0
        }
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "ar-route sync-skill: {e}");
            1
        }
    }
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

fn execute_web_task(args: &WebTaskArgs) -> u8 {
    let web_cfg = match load_web_config(args.config_path.as_deref()) {
        Ok(c) => c,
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

    if !args.is_web_review {
        let req = BundleRequest {
            repo: args.repo.clone(),
            source: args.source.clone(),
            project: args.project.clone(),
            task: args.task.clone(),
            round: args.round.clone(),
            tier_override: args.tier_override,
            contract_file: args.contract_file.clone(),
            max_bundle_bytes: DEFAULT_MAX_BUNDLE_BYTES,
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
        emit_web_result(
            "web-review",
            args.json,
            run_web_review_detailed(&web_cfg, &req),
        )
    }
}

fn execute_web_wait(args: &WebWaitArgs) -> u8 {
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

fn execute_web_archive(args: &WebArchiveArgs) -> u8 {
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
