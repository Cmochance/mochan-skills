//! CLI entrypoints, subcommand dispatching, wait loop, doctor probes, and bot SOUL rendering.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{BridgeConfig, LOCKED_SUBAGENT_MODEL, collect_doctor_report};
use crate::git_verify::{
    resolve_worktree_baseline, stateless_verify_snapshot, verify_round_commits,
};
use crate::linear_watch::{
    AttributionOutcome, evaluate_attribution, fetch_and_verify_mounted_doc, fetch_issue_docs,
    fetch_issue_snapshot, resolve_target_comment, snapshot_archive_dir,
    verify_archive_matches_mounted_doc,
};
use crate::orca_computer::{deliver_prompt_to_dot, read_settled_turn_reply, select_dot_window};
pub use crate::prompt::render_bot_soul_template;
use crate::prompt::{PromptInput, cli_help_text, render_short_prompt};
use crate::scanner::{
    ensure_archive_dir_under_root, redact_secrets, validate_path_segment, validate_path_under_root,
};
use crate::state::{
    PidLockGuard, TaskRecord, load_task_record, save_task_record, validate_task_id,
};
use crate::{BridgeError, ExternalRunner, SystemRunner, VERSION};

#[derive(Debug, Clone)]
pub struct CliOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CliOutcome {
    fn ok_json(val: Value) -> Self {
        let s = serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into());
        Self {
            exit_code: 0,
            stdout: format!("{s}\n"),
            stderr: String::new(),
        }
    }

    fn err(mut e: BridgeError) -> Self {
        e.message = redact_secrets(&e.message);
        let s =
            serde_json::to_string_pretty(&e.to_json()).unwrap_or_else(|_| r#"{"ok":false}"#.into());
        Self {
            exit_code: e.exit_code,
            stdout: format!("{s}\n"),
            stderr: String::new(),
        }
    }
}

pub fn run_from_env() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out = run_with_runner(&args, &SystemRunner, None);
    if !out.stdout.is_empty() {
        print!("{}", out.stdout);
    }
    if !out.stderr.is_empty() {
        eprint!("{}", out.stderr);
    }
    out.exit_code
}

fn flag_val(args: &[String], names: &[&str]) -> Option<String> {
    args.windows(2)
        .find(|w| names.contains(&w[0].as_str()))
        .map(|w| w[1].clone())
}

fn req_flag(args: &[String], names: &[&str], label: &str) -> Result<String, BridgeError> {
    flag_val(args, names)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| BridgeError::new("MISSING_ARGUMENT", 2, format!("missing option {label}")))
}

fn with_ok_true(mut v: Value) -> Value {
    if let Some(m) = v.as_object_mut() {
        m.insert("ok".into(), Value::Bool(true));
    }
    v
}

fn load_cfg(
    args: &[String],
    override_cfg: Option<BridgeConfig>,
) -> Result<BridgeConfig, BridgeError> {
    let mut cfg = match override_cfg {
        Some(c) => c,
        None => BridgeConfig::load(flag_val(args, &["--config"]).map(PathBuf::from).as_deref())?,
    };
    if let Some(r) = flag_val(args, &["--plan-docs-root"]) {
        cfg.plan_docs_root = Some(PathBuf::from(r));
    }
    if let Some(ws) = flag_val(args, &["--workspace"]) {
        cfg.linear_workspace_id = Some(ws);
    }
    if let Some(st) = flag_val(args, &["--state-dir"]) {
        cfg.state_dir = PathBuf::from(st);
    }
    cfg.validate()?;
    Ok(cfg)
}

pub fn run_with_runner(
    args: &[String],
    runner: &dyn ExternalRunner,
    override_cfg: Option<BridgeConfig>,
) -> CliOutcome {
    let Some(sub) = args.first().map(String::as_str) else {
        return CliOutcome {
            exit_code: 0,
            stdout: cli_help_text(VERSION),
            stderr: String::new(),
        };
    };
    let rest = &args[1..];
    match sub {
        "--version" | "-V" => CliOutcome {
            exit_code: 0,
            stdout: format!("dot-bridge {VERSION}\n"),
            stderr: String::new(),
        },
        "--help" | "-h" | "help" => CliOutcome {
            exit_code: 0,
            stdout: cli_help_text(VERSION),
            stderr: String::new(),
        },
        "render-bot-soul" => CliOutcome {
            exit_code: 0,
            stdout: render_bot_soul_template(),
            stderr: String::new(),
        },
        "prompt" => {
            cmd_prompt(rest, override_cfg).map_or_else(CliOutcome::err, CliOutcome::ok_json)
        }
        "dispatch" => cmd_dispatch(rest, runner, override_cfg)
            .map_or_else(CliOutcome::err, CliOutcome::ok_json),
        "wait" => {
            cmd_wait(rest, runner, override_cfg).map_or_else(CliOutcome::err, CliOutcome::ok_json)
        }
        "status" => {
            cmd_status(rest, override_cfg).map_or_else(CliOutcome::err, CliOutcome::ok_json)
        }
        "verify" => {
            cmd_verify(rest, runner, override_cfg).map_or_else(CliOutcome::err, CliOutcome::ok_json)
        }
        "doctor" => cmd_doctor(rest, runner, override_cfg),
        other => CliOutcome::err(BridgeError::new(
            "UNKNOWN_SUBCOMMAND",
            2,
            format!("unknown subcommand '{other}'"),
        )),
    }
}

fn cmd_prompt(args: &[String], override_cfg: Option<BridgeConfig>) -> Result<Value, BridgeError> {
    let cfg = load_cfg(args, override_cfg)?;
    let root = cfg
        .plan_docs_root
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "<plan_docs_root>".into());
    let project = req_flag(args, &["--project"], "--project")?;
    let issue = req_flag(args, &["--issue"], "--issue")?;
    validate_path_segment("--project", &project)?;
    validate_path_segment("--issue", &issue)?;
    let rendered = render_short_prompt(
        &cfg,
        &PromptInput {
            task_id: req_flag(args, &["--task-id"], "--task-id")?,
            issue_identifier: issue,
            project,
            target_comment_id: req_flag(args, &["--comment-id"], "--comment-id")?,
            target_comment_url: req_flag(args, &["--comment-url"], "--comment-url")?,
            plan_doc_path: req_flag(args, &["--plan-doc"], "--plan-doc")?,
            plan_docs_root: root,
            worktree_path: req_flag(args, &["--worktree", "-C"], "--worktree")?,
            expected_branch: req_flag(args, &["--branch"], "--branch")?,
        },
    )?;
    Ok(with_ok_true(rendered.to_json()))
}

fn task_archive_dir(rec: &TaskRecord) -> Result<PathBuf, BridgeError> {
    validate_path_segment("project", &rec.project)?;
    validate_path_segment("issue_identifier", &rec.issue_identifier)?;
    let root = PathBuf::from(&rec.plan_docs_root);
    let arch = root.join(&rec.project).join(&rec.issue_identifier);
    ensure_archive_dir_under_root(&root, &arch)?;
    Ok(arch)
}

fn cmd_dispatch(
    args: &[String],
    runner: &dyn ExternalRunner,
    override_cfg: Option<BridgeConfig>,
) -> Result<Value, BridgeError> {
    let cfg = load_cfg(args, override_cfg)?;
    let (issue_arg, project, raw_doc) = (
        req_flag(args, &["--issue"], "--issue")?,
        req_flag(args, &["--project"], "--project")?,
        req_flag(args, &["--plan-doc"], "--plan-doc")?,
    );
    validate_path_segment("--project", &project)?;
    let plan_docs_root = cfg
        .plan_docs_root
        .clone()
        .ok_or_else(|| BridgeError::new("PLAN_DOCS_ROOT_REQUIRED", 2, "plan_docs_root required"))?;
    let ws_id = cfg
        .linear_workspace_id
        .clone()
        .ok_or_else(|| BridgeError::new("LINEAR_WORKSPACE_REQUIRED", 2, "workspace_id required"))?;

    let canon_root = std::fs::canonicalize(&plan_docs_root)
        .map_err(|e| BridgeError::new("PLAN_DOCS_ROOT_INVALID", 2, format!("bad root: {e}")))?;
    let canon_doc = validate_path_under_root(&canon_root, Path::new(&raw_doc))?;
    let doc_name = canon_doc
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    let wt_arg = flag_val(args, &["-C", "--worktree"]).map(PathBuf::from);
    let repo_arg = flag_val(args, &["--repo"]).map(PathBuf::from);
    let branch_arg = flag_val(args, &["--branch"]);
    let base_ref = flag_val(args, &["--base"]).unwrap_or_else(|| "main".into());
    let wt = resolve_worktree_baseline(
        runner,
        wt_arg.as_deref(),
        repo_arg.as_deref(),
        branch_arg.as_deref(),
        &base_ref,
    )?;

    let now = runner.now_epoch_secs();
    let task_id = flag_val(args, &["--task-id"])
        .unwrap_or_else(|| format!("dot-{}-{now}", issue_arg.to_ascii_lowercase()));
    validate_task_id(&task_id)?;

    let snap = fetch_issue_snapshot(runner, &cfg, &issue_arg, &ws_id, true)?;
    validate_path_segment("issue_identifier", &snap.issue_identifier)?;
    let (cid, curl) = resolve_target_comment(&snap, flag_val(args, &["--comment-id"]).as_deref())?;
    let docs = fetch_issue_docs(runner, &cfg, &snap.issue_uuid, &snap.issue_identifier, true)?;
    let arch_dir = canon_root.join(&project).join(&snap.issue_identifier);
    ensure_archive_dir_under_root(&canon_root, &arch_dir)?;
    let baseline_archive_files = snapshot_archive_dir(&arch_dir)?;

    let rendered = render_short_prompt(
        &cfg,
        &PromptInput {
            task_id: task_id.clone(),
            issue_identifier: snap.issue_identifier.clone(),
            project: project.clone(),
            target_comment_id: cid.clone(),
            target_comment_url: curl.clone(),
            plan_doc_path: canon_doc.to_string_lossy().into_owned(),
            plan_docs_root: canon_root.to_string_lossy().into_owned(),
            worktree_path: wt.worktree_path.to_string_lossy().into_owned(),
            expected_branch: wt.expected_branch.clone(),
        },
    )?;

    let t_lock = cfg.state_dir.join("tasks").join(format!("{task_id}.lock"));
    let _task_guard = PidLockGuard::acquire(&cfg.state_dir, &t_lock, "TASK_LOCKED")?;
    let timeout_secs = flag_val(args, &["--timeout"])
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(cfg.default_timeout_secs);

    let mut rec = TaskRecord {
        task_id: task_id.clone(),
        status: "in_progress".into(),
        created_at_epoch: now,
        deadline_epoch: now.saturating_add(timeout_secs),
        updated_at_epoch: now,
        requested_subagent_model: LOCKED_SUBAGENT_MODEL.into(),
        self_reported_only: true,
        workspace_id: snap.workspace_id,
        issue_uuid: snap.issue_uuid,
        issue_identifier: snap.issue_identifier,
        issue_url: snap.issue_url,
        target_comment_id: cid,
        target_comment_url: curl,
        project,
        plan_docs_root: canon_root.to_string_lossy().into_owned(),
        plan_doc_path: canon_doc.to_string_lossy().into_owned(),
        plan_doc_filename: doc_name,
        worktree_path: wt.worktree_path.to_string_lossy().into_owned(),
        expected_branch: wt.expected_branch,
        baseline_head_sha: wt.baseline_head_sha,
        base_ref: wt.base_ref,
        resolved_base_sha: wt.resolved_base_sha,
        baseline_comment_ids: snap.comments.into_iter().map(|c| c.id).collect(),
        baseline_doc_slug_ids: docs.iter().map(|d| d.slug_id.clone()).collect(),
        baseline_doc_uuids: docs.into_iter().map(|d| d.id).collect(),
        baseline_archive_files,
        window_id: None,
        matched_comment_id: None,
        matched_doc_slug_id: None,
        matched_doc_uuid: None,
        matched_archive_file: None,
        dot_reply_excerpt: None,
        blocked_reason: None,
        round_commits: Vec::new(),
        round_diff_stat: None,
        base_diff_stat: None,
        archive_missing_polls: 0,
    };

    let ui_lock = cfg.state_dir.join("ui-dispatch.lock");
    let delivery_res = {
        let _ui_guard = PidLockGuard::acquire(&cfg.state_dir, &ui_lock, "UI_LOCK_BUSY")?;
        let wid = select_dot_window(runner, &cfg)?;
        rec.window_id = Some(wid.clone());
        save_task_record(&cfg.state_dir, &rec)?;
        deliver_prompt_to_dot(runner, &cfg, &wid, &task_id, &rendered.text)
    };
    if let Err(mut e) = delivery_res {
        if e.code == "DOT_DELIVERY_UNCERTAIN" {
            rec.status = "delivery_uncertain".into();
            rec.updated_at_epoch = runner.now_epoch_secs();
            match save_task_record(&cfg.state_dir, &rec) {
                Ok(_) => {
                    e = e.with_details(json!({"state_persisted": true}));
                }
                Err(se) => {
                    e.message.push_str(&format!(
                        "; state_save_failed: [{}] {}",
                        se.code, se.message
                    ));
                    e = e.with_details(json!({
                        "state_persisted": false,
                        "save_error_code": se.code,
                    }));
                }
            }
        }
        return Err(e);
    }
    if args.iter().any(|a| a == "--wait") {
        drop(_task_guard);
        return wait_on_task(&cfg, runner, &task_id, Some(timeout_secs));
    }
    Ok(json!({
        "ok": true,
        "task_id": rec.task_id,
        "status": rec.status,
        "window_id": rec.window_id,
        "target_comment_id": rec.target_comment_id,
        "target_comment_url": rec.target_comment_url,
        "requested_subagent_model": LOCKED_SUBAGENT_MODEL,
        "self_reported_only": true,
        "prompt_bytes": rendered.bytes,
    }))
}

fn cmd_wait(
    args: &[String],
    runner: &dyn ExternalRunner,
    override_cfg: Option<BridgeConfig>,
) -> Result<Value, BridgeError> {
    if flag_val(args, &["-C", "--worktree"]).is_some() {
        return Err(BridgeError::new(
            "WAIT_WORKTREE_OVERRIDE_FORBIDDEN",
            2,
            "wait forbids -C",
        ));
    }
    let cfg = load_cfg(args, override_cfg)?;
    let task_id = req_flag(args, &["--task-id"], "--task-id")?;
    let timeout = flag_val(args, &["--timeout"]).and_then(|s| s.parse::<u64>().ok());
    wait_on_task(&cfg, runner, &task_id, timeout)
}

fn finish_blocked(
    cfg: &BridgeConfig,
    runner: &dyn ExternalRunner,
    rec: &mut TaskRecord,
    comment_id: Option<String>,
    doc_slug_id: Option<String>,
    settled: Option<String>,
    reason: String,
) -> Result<Value, BridgeError> {
    if let Some(slug) = &doc_slug_id
        && let Ok(docs) =
            fetch_issue_docs(runner, cfg, &rec.issue_uuid, &rec.issue_identifier, false)
    {
        let _ = fetch_and_verify_mounted_doc(runner, cfg, rec, &docs, slug);
    }
    rec.status = "blocked".into();
    rec.matched_comment_id = comment_id;
    rec.matched_doc_slug_id = doc_slug_id;
    rec.dot_reply_excerpt = settled.map(|s| s.chars().take(400).collect());
    rec.blocked_reason = Some(reason.clone());
    rec.updated_at_epoch = runner.now_epoch_secs();
    save_task_record(&cfg.state_dir, rec)?;
    Err(BridgeError::new("DOT_TASK_BLOCKED", 1, reason).with_details(rec.to_json()))
}

fn wait_on_task(
    cfg: &BridgeConfig,
    runner: &dyn ExternalRunner,
    task_id: &str,
    timeout_override: Option<u64>,
) -> Result<Value, BridgeError> {
    validate_task_id(task_id)?;
    let wait_lock = cfg
        .state_dir
        .join("tasks")
        .join(format!("{task_id}.wait.lock"));
    let _wait_guard = PidLockGuard::acquire(&cfg.state_dir, &wait_lock, "WAIT_ALREADY_ACTIVE")?;

    let mut rec = load_task_record(&cfg.state_dir, task_id)?;
    task_archive_dir(&rec)?;
    let start_now = runner.now_epoch_secs();
    let deadline = timeout_override
        .map(|s| start_now.saturating_add(s))
        .unwrap_or_else(|| rec.deadline_epoch.max(start_now.saturating_add(1)));

    loop {
        let snap = fetch_issue_snapshot(runner, cfg, &rec.issue_uuid, &rec.workspace_id, false)?;
        if snap.workspace_id != rec.workspace_id
            || snap.issue_uuid != rec.issue_uuid
            || snap.issue_identifier != rec.issue_identifier
        {
            return Err(BridgeError::new(
                "LINEAR_IDENTITY_MISMATCH",
                1,
                "Linear identity drifted",
            ));
        }
        let new_comments: Vec<_> = snap
            .comments
            .into_iter()
            .filter(|c| !rec.baseline_comment_ids.iter().any(|b| b == &c.id))
            .collect();

        if !new_comments.is_empty() {
            let wid = match &rec.window_id {
                Some(w) => w.clone(),
                None => select_dot_window(runner, cfg)?,
            };
            let settled = read_settled_turn_reply(runner, cfg, &wid, &rec.task_id)?;
            match evaluate_attribution(&rec.task_id, &new_comments, settled.as_deref()) {
                AttributionOutcome::Blocked {
                    comment_id,
                    doc_slug_id,
                    reason,
                } => {
                    return finish_blocked(
                        cfg,
                        runner,
                        &mut rec,
                        comment_id,
                        doc_slug_id,
                        settled,
                        reason,
                    );
                }
                AttributionOutcome::Completed {
                    comment_id,
                    doc_slug_id,
                } => {
                    let docs = fetch_issue_docs(
                        runner,
                        cfg,
                        &rec.issue_uuid,
                        &rec.issue_identifier,
                        false,
                    )?;
                    match fetch_and_verify_mounted_doc(runner, cfg, &rec, &docs, &doc_slug_id) {
                        Ok((doc_uuid, body)) => {
                            let arch = task_archive_dir(&rec)?;
                            match verify_archive_matches_mounted_doc(&arch, &rec, &body)? {
                                Some(arch_file) => {
                                    let git_rep = verify_round_commits(runner, &rec)?;
                                    rec.status = "completed".into();
                                    rec.matched_comment_id = Some(comment_id);
                                    rec.matched_doc_slug_id = Some(doc_slug_id);
                                    rec.matched_doc_uuid = Some(doc_uuid);
                                    rec.matched_archive_file = Some(arch_file);
                                    rec.dot_reply_excerpt =
                                        settled.map(|s| s.chars().take(400).collect());
                                    rec.round_commits = git_rep.commits;
                                    rec.round_diff_stat = Some(git_rep.round_diff_stat);
                                    rec.base_diff_stat = Some(git_rep.base_diff_stat);
                                    rec.updated_at_epoch = runner.now_epoch_secs();
                                    save_task_record(&cfg.state_dir, &rec)?;
                                    return Ok(with_ok_true(rec.to_json()));
                                }
                                None => {
                                    rec.archive_missing_polls += 1;
                                    save_task_record(&cfg.state_dir, &rec)?;
                                    if rec.archive_missing_polls > cfg.archive_grace_polls {
                                        return Err(BridgeError::new(
                                            "ARCHIVE_FILE_MISSING",
                                            1,
                                            "archive missing",
                                        ));
                                    }
                                }
                            }
                        }
                        Err(e) if e.code == "MOUNTED_DOC_PENDING" => {}
                        Err(e) => return Err(e),
                    }
                }
                AttributionOutcome::Pending => {}
            }
        }
        if runner.now_epoch_secs() >= deadline {
            return Err(BridgeError::new(
                "WAIT_TIMEOUT",
                5,
                format!("task '{}' still in_progress", rec.task_id),
            ));
        }
        runner.sleep(Duration::from_millis(cfg.poll_interval_ms));
    }
}

fn cmd_status(args: &[String], override_cfg: Option<BridgeConfig>) -> Result<Value, BridgeError> {
    let cfg = load_cfg(args, override_cfg)?;
    let rec = load_task_record(
        &cfg.state_dir,
        &req_flag(args, &["--task-id"], "--task-id")?,
    )?;
    Ok(with_ok_true(rec.to_json()))
}

fn cmd_verify(
    args: &[String],
    runner: &dyn ExternalRunner,
    override_cfg: Option<BridgeConfig>,
) -> Result<Value, BridgeError> {
    let cfg = load_cfg(args, override_cfg)?;
    if let Some(task_id) = flag_val(args, &["--task-id"]) {
        let rec = load_task_record(&cfg.state_dir, &task_id)?;
        let rep = verify_round_commits(runner, &rec)?;
        return Ok(json!({
            "ok": true, "mode": "task_bound", "task_id": rec.task_id, "branch": rep.branch,
            "head_sha": rep.head_sha, "round_commits": rep.commits,
            "round_diff_stat": rep.round_diff_stat, "base_diff_stat": rep.base_diff_stat,
        }));
    }
    let wt = req_flag(args, &["-C", "--worktree"], "-C/--worktree")?;
    let base = flag_val(args, &["--base"]).unwrap_or_else(|| "main".into());
    stateless_verify_snapshot(runner, Path::new(&wt), &base)
}

fn cmd_doctor(
    args: &[String],
    runner: &dyn ExternalRunner,
    override_cfg: Option<BridgeConfig>,
) -> CliOutcome {
    let cfg = match load_cfg(args, override_cfg) {
        Ok(c) => c,
        Err(e) => return CliOutcome::err(e),
    };
    let (all_ok, payload) = collect_doctor_report(runner, &cfg);
    let s = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into());
    CliOutcome {
        exit_code: if all_ok { 0 } else { 1 },
        stdout: format!("{s}\n"),
        stderr: String::new(),
    }
}
