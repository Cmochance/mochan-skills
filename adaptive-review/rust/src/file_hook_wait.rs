//! Lock-free `TriSourceWakeupWatcher` file-hook waiter with 5-clock monotonic scheduling,
//! in-lock anti-overwrite dual-waiter safety, in-lock failure progress guards, last-chance
//! harvest priority, approval banner/sidebar badge detection, and process-exit fast path.

#[path = "file_hook_scheduler.rs"]
mod scheduler;
#[path = "file_hook_unconfirmed.rs"]
mod unconfirmed;

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::{WebConfig, atomic_write_private};
use crate::file_hook::{
    DEFAULT_HANDOFF_REPORT_MAX_BYTES, ParsedHandoffReport, cleanup_turn_dir_idempotent,
    handoff_partial_progress_bytes, parse_strict_handoff_report, resolve_validated_turn_dir,
    try_harvest_verified_handoff_file,
};
use crate::file_hook_kqueue::DirEventWatcher;
use crate::gemini_app_ax::SidebarTaskState;
use crate::gemini_app_wakeup::TriSourceWakeupWatcher;
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState};
use crate::project_lease::release_gemini_app_slot_if_owned_with_token;
use crate::router::ReviewTier;
use crate::web_gemini::{WebReviewMode, WebReviewOutcome};
use crate::web_state::{
    SessionState, now_epoch_secs, read_persisted_last_model, read_session_state,
    write_session_state_with_handoff,
};
use crate::web_state_handoff::{
    HandoffMetaAction, HandoffPhase, HandoffStateMeta, extract_gemini_app_thread_slug,
    gemini_app_thread_url, read_handoff_meta_strict,
};

use scheduler::WaitScheduler;
pub use scheduler::WaitTimingPolicy;
use unconfirmed::{
    FailureCommitOutcome, FailureGuardMode, commit_failure_or_last_chance_success_locked,
    resolve_turn_bound_gemini_url,
};
pub(crate) use unconfirmed::{
    PromoteOutcome, UnconfirmedCheckOutcome, inspect_or_harvest_unconfirmed_locked,
    mark_approval_required_locked, promote_preclick_to_submitted_waiting_locked,
};

#[derive(Debug, Clone)]
pub struct FileHookWaitContext<'a> {
    pub project: &'a str,
    pub task: &'a str,
    pub round: &'a str,
    pub tier: ReviewTier,
    pub thread_tag: &'a str,
    pub bundle_path: Option<PathBuf>,
    pub last_model: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileHookWaitUiProbe {
    Active {
        has_stop: bool,
        approval_banner: Option<String>,
        on_target_thread: bool,
        cur_turns: Option<usize>,
    },
    ActiveWithSidebar {
        has_stop: bool,
        approval_banner: Option<String>,
        on_target_thread: bool,
        cur_turns: Option<usize>,
        target_task_state: Option<SidebarTaskState>,
    },
    WindowNotFound,
    TransientError(String),
}

enum NormalizedProbe {
    Active {
        has_stop: bool,
        approval_banner: Option<String>,
        on_target_thread: bool,
        cur_turns: Option<usize>,
        target_task_state: Option<SidebarTaskState>,
    },
    WindowNotFound,
    TransientError,
}

impl FileHookWaitUiProbe {
    fn normalize(self) -> NormalizedProbe {
        match self {
            Self::Active {
                has_stop,
                approval_banner,
                on_target_thread,
                cur_turns,
            } => NormalizedProbe::Active {
                has_stop,
                approval_banner,
                on_target_thread,
                cur_turns,
                target_task_state: None,
            },
            Self::ActiveWithSidebar {
                has_stop,
                approval_banner,
                on_target_thread,
                cur_turns,
                target_task_state,
            } => NormalizedProbe::Active {
                has_stop,
                approval_banner,
                on_target_thread,
                cur_turns,
                target_task_state,
            },
            Self::WindowNotFound => NormalizedProbe::WindowNotFound,
            Self::TransientError(_) => NormalizedProbe::TransientError,
        }
    }
}

pub(super) struct OwnedDiskState {
    pub(super) disk_state: SessionState,
    pub(super) disk_meta: HandoffStateMeta,
}

pub(super) enum LockGuardCheck {
    AlreadyCompleted(WebReviewOutcome),
    AlreadyClosed(WebDriverError),
    ActiveOwned(Box<OwnedDiskState>),
}

pub(super) fn check_disk_state_under_lock(
    cfg: &WebConfig,
    spath: &Path,
    ctx: &FileHookWaitContext<'_>,
    meta: &HandoffStateMeta,
) -> Result<LockGuardCheck, WebDriverError> {
    let disk_state = read_session_state(spath).map_err(|e| {
        WebDriverError::new("WEB_STATE_CORRUPT", e).with_session(
            WebSessionState::FailedVerified,
            Some(gemini_app_thread_url(ctx.project)),
            meta.window_id.as_ref().map(|w| format!("gemini-app:{w}")),
        )
    })?;
    if disk_state.project != ctx.project || disk_state.task != ctx.task {
        return Err(WebDriverError::new(
            "WEB_STATE_CORRUPT",
            format!(
                "state file identity '{}/{}' does not match expected '{}/{}'",
                disk_state.project, disk_state.task, ctx.project, ctx.task
            ),
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(disk_state.session_url),
            disk_state.browser_page_id,
        ));
    }
    let disk_meta_opt = read_handoff_meta_strict(spath)?;

    if !disk_state.in_progress
        && disk_state.last_round_succeeded
        && disk_state.last_round.eq_ignore_ascii_case(ctx.round)
    {
        let report_path = cfg.state_dir.join(format!(
            "{}-{}-{}-gemini.md",
            ctx.project, ctx.task, ctx.round
        ));
        if report_path.is_file() {
            cleanup_turn_dir_idempotent(&meta.inbox_dir, &meta.turn_dir_name);
            let decision = fs::read_to_string(&report_path).ok().and_then(|raw| {
                match parse_strict_handoff_report(&raw, &meta.turn_token) {
                    ParsedHandoffReport::Complete { decision, .. } => Some(decision),
                    _ => crate::orca_snapshot::extract_review_json(&raw).and_then(|v| {
                        v.get("decision")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                    }),
                }
            });
            return Ok(LockGuardCheck::AlreadyCompleted(WebReviewOutcome {
                mode: WebReviewMode::WebCompleted,
                tier: ctx.tier,
                session_url: Some(disk_state.session_url),
                raw_report_path: Some(report_path),
                bundle_path: disk_state.bundle_path.or_else(|| ctx.bundle_path.clone()),
                review_decision: decision,
                error_code: None,
                warning: None,
            }));
        }
    }

    if !disk_state.last_round.eq_ignore_ascii_case(ctx.round) {
        return Ok(LockGuardCheck::AlreadyClosed(
            WebDriverError::new(
                "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
                format!(
                    "session state moved to round '{}' while handling round '{}'",
                    disk_state.last_round, ctx.round
                ),
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(disk_state.session_url),
                disk_state.browser_page_id,
            ),
        ));
    }
    let Some(disk_meta) = disk_meta_opt else {
        return Ok(LockGuardCheck::AlreadyClosed(
            WebDriverError::new(
                "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
                "session state handoff metadata was cleared or superseded by another turn",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(disk_state.session_url),
                disk_state.browser_page_id,
            ),
        ));
    };
    if !disk_state.in_progress
        || disk_meta.turn_token != meta.turn_token
        || disk_meta.phase.is_terminal()
    {
        return Ok(LockGuardCheck::AlreadyClosed(
            WebDriverError::new(
                "WEB_HANDOFF_INCOMPLETE",
                format!(
                    "handoff turn '{}' is already closed or superseded (phase={})",
                    meta.turn_token,
                    disk_meta.phase.as_str()
                ),
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(disk_state.session_url),
                disk_state.browser_page_id,
            ),
        ));
    }

    Ok(LockGuardCheck::ActiveOwned(Box::new(OwnedDiskState {
        disk_state,
        disk_meta,
    })))
}

pub(super) fn gemini_state_write_err(
    err: String,
    session_url: Option<String>,
    page_id: Option<String>,
) -> WebDriverError {
    WebDriverError::new("GEMINI_APP_STATE_WRITE_ERROR", err).with_session(
        WebSessionState::FailedVerified,
        session_url,
        page_id,
    )
}

pub(super) fn try_harvest_complete_report(
    turn_dir: &Path,
    turn_token: &str,
) -> Option<(String, String)> {
    match try_harvest_verified_handoff_file(turn_dir, turn_token, DEFAULT_HANDOFF_REPORT_MAX_BYTES)
    {
        Ok(Some(ParsedHandoffReport::Complete {
            raw_text, decision, ..
        })) => Some((raw_text, decision)),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn commit_handoff_success_under_lock(
    cfg: &WebConfig,
    spath: &Path,
    ctx: &FileHookWaitContext<'_>,
    meta: &HandoffStateMeta,
    owned: OwnedDiskState,
    raw_text: String,
    decision: String,
    known_turns: Option<usize>,
) -> Result<WebReviewOutcome, WebDriverError> {
    let OwnedDiskState {
        disk_state,
        mut disk_meta,
    } = owned;
    let report_path = cfg.state_dir.join(format!(
        "{}-{}-{}-gemini.md",
        ctx.project, ctx.task, ctx.round
    ));
    atomic_write_private(&report_path, raw_text.as_bytes()).map_err(|e| {
        gemini_state_write_err(
            e,
            Some(disk_state.session_url.clone()),
            disk_state.browser_page_id.clone(),
        )
    })?;

    let saved_url = if disk_state.session_url.starts_with("gemini-app://thread/") {
        disk_state.session_url.clone()
    } else {
        gemini_app_thread_url(ctx.project)
    };
    let page_id = disk_state
        .browser_page_id
        .clone()
        .or_else(|| meta.window_id.as_ref().map(|w| format!("gemini-app:{w}")));
    let eff_model = ctx
        .last_model
        .map(ToOwned::to_owned)
        .or_else(|| read_persisted_last_model(spath));

    disk_meta.phase = HandoffPhase::Completed;
    let completed = SessionState {
        project: ctx.project.to_string(),
        task: ctx.task.to_string(),
        session_url: saved_url.clone(),
        thread_tag: ctx.thread_tag.to_string(),
        browser_page_id: page_id,
        last_round: ctx.round.to_string(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: None,
        in_progress: false,
        last_round_succeeded: true,
        baseline_count: known_turns.unwrap_or_else(|| disk_state.baseline_count.saturating_add(1)),
        baseline_last_text: String::new(),
        tier: Some(ctx.tier.as_str().to_string()),
        bundle_path: ctx.bundle_path.clone().or(disk_state.bundle_path),
        last_mode: Some("Tasks".to_string()),
        safari_app_url: None,
        safari_account: None,
    };
    write_session_state_with_handoff(
        spath,
        &completed,
        eff_model.as_deref(),
        HandoffMetaAction::Set(disk_meta),
    )
    .map_err(|e| {
        gemini_state_write_err(
            e,
            Some(saved_url.clone()),
            completed.browser_page_id.clone(),
        )
    })?;

    let slot_thread = extract_gemini_app_thread_slug(&saved_url).unwrap_or(ctx.project);
    release_gemini_app_slot_if_owned_with_token(
        &cfg.state_dir,
        ctx.project,
        slot_thread,
        ctx.task,
        ctx.round,
        Some(&meta.turn_token),
        known_turns.or_else(|| meta.baseline_turns.map(|b| b.saturating_add(1))),
        !ctx.round.eq_ignore_ascii_case("R1"),
    );
    cleanup_turn_dir_idempotent(&meta.inbox_dir, &meta.turn_dir_name);

    Ok(WebReviewOutcome {
        mode: WebReviewMode::WebCompleted,
        tier: ctx.tier,
        session_url: Some(saved_url),
        raw_report_path: Some(report_path),
        bundle_path: completed.bundle_path,
        review_decision: Some(decision),
        error_code: None,
        warning: None,
    })
}

pub(crate) fn try_harvest_and_commit_locked(
    cfg: &WebConfig,
    spath: &Path,
    ctx: &FileHookWaitContext<'_>,
    meta: &HandoffStateMeta,
    turn_dir: &Path,
    known_turns: Option<usize>,
) -> Result<Option<WebReviewOutcome>, WebDriverError> {
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    match check_disk_state_under_lock(cfg, spath, ctx, meta)? {
        LockGuardCheck::AlreadyCompleted(out) => Ok(Some(out)),
        LockGuardCheck::AlreadyClosed(err) => Err(err),
        LockGuardCheck::ActiveOwned(owned) => {
            if let Some((raw_text, decision)) =
                try_harvest_complete_report(turn_dir, &meta.turn_token)
            {
                let out = commit_handoff_success_under_lock(
                    cfg,
                    spath,
                    ctx,
                    meta,
                    *owned,
                    raw_text,
                    decision,
                    known_turns,
                )?;
                return Ok(Some(out));
            }
            Ok(None)
        }
    }
}

/// Backward-compatible wrapper around `wait_for_file_hook_report_with_tri_wakeup` preserving the
/// `CHX-171` signature for existing callers and tests.
pub fn wait_for_file_hook_report<F>(
    cfg: &WebConfig,
    spath: &Path,
    ctx: &FileHookWaitContext<'_>,
    meta: &HandoffStateMeta,
    pre_mounted_watcher: Option<DirEventWatcher>,
    probe_ui: F,
) -> Result<WebReviewOutcome, WebDriverError>
where
    F: FnMut() -> FileHookWaitUiProbe,
{
    drop(pre_mounted_watcher);
    wait_for_file_hook_report_with_tri_wakeup(cfg, spath, ctx, meta, None, None, None, probe_ui)
}

/// Lock-free tri-source file-hook wait loop driven by `TriSourceWakeupWatcher` and the 6-clock
/// `WaitScheduler`. Isolates `last_known_turns` to target-thread frames and guards `FailedClosed`
/// transitions under lock against concurrent partial-file creation/growth.
#[allow(clippy::too_many_arguments)]
pub fn wait_for_file_hook_report_with_tri_wakeup<F>(
    cfg: &WebConfig,
    spath: &Path,
    ctx: &FileHookWaitContext<'_>,
    meta: &HandoffStateMeta,
    pre_mounted_watcher: Option<TriSourceWakeupWatcher>,
    initial_probe: Option<FileHookWaitUiProbe>,
    timing_override: Option<WaitTimingPolicy>,
    mut probe_ui: F,
) -> Result<WebReviewOutcome, WebDriverError>
where
    F: FnMut() -> FileHookWaitUiProbe,
{
    let turn_dir = resolve_validated_turn_dir(&meta.inbox_dir, &meta.turn_dir_name)?;
    let bound_url = resolve_turn_bound_gemini_url(spath, ctx, meta);

    if let Some(out) = try_harvest_and_commit_locked(cfg, spath, ctx, meta, &turn_dir, None)? {
        return Ok(out);
    }

    let mut watcher = match pre_mounted_watcher {
        Some(w) => Some(w),
        None if turn_dir.is_dir() => TriSourceWakeupWatcher::from_turn_dir_only(&turn_dir).ok(),
        None => None,
    };

    let policy = timing_override.unwrap_or_else(|| WaitTimingPolicy::from_config(cfg));
    let now0 = Instant::now();
    let overall_deadline = now0 + Duration::from_secs(cfg.task_timeout_secs);
    let diag_healthy = watcher
        .as_ref()
        .is_some_and(TriSourceWakeupWatcher::has_diag_log_watch);
    let mut sched = WaitScheduler::new(
        now0,
        overall_deadline,
        policy,
        diag_healthy,
        initial_probe.is_some(),
    );

    let mut pending_initial_probe = initial_probe;
    let mut pending_proc_exit = false;
    let mut saw_proc_exit = watcher
        .as_ref()
        .is_some_and(TriSourceWakeupWatcher::has_pending_proc_exit);
    let mut proc_exit_rechecks: u8 = 0;
    let mut last_probe_missing_window = false;
    let mut last_known_turns: Option<usize> = None;

    loop {
        // 1) Zero-race direct harvest check on `report.md`.
        match try_harvest_verified_handoff_file(
            &turn_dir,
            &meta.turn_token,
            DEFAULT_HANDOFF_REPORT_MAX_BYTES,
        ) {
            Ok(Some(ParsedHandoffReport::Complete { .. })) => {
                if let Some(out) = try_harvest_and_commit_locked(
                    cfg,
                    spath,
                    ctx,
                    meta,
                    &turn_dir,
                    last_known_turns,
                )? {
                    return Ok(out);
                }
            }
            Ok(Some(ParsedHandoffReport::WrongToken { found })) => {
                if let FailureCommitOutcome::Completed(out) =
                    commit_failure_or_last_chance_success_locked(
                        cfg,
                        spath,
                        ctx,
                        meta,
                        &turn_dir,
                        "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
                        format!(
                            "handoff report.md first line '{found}' does not match expected turn token '{}'",
                            meta.turn_token
                        ),
                        last_known_turns,
                        FailureGuardMode::Unconditional,
                    )?
                {
                    return Ok(out);
                }
            }
            Ok(Some(ParsedHandoffReport::InvalidReport { reason })) => {
                if let FailureCommitOutcome::Completed(out) =
                    commit_failure_or_last_chance_success_locked(
                        cfg,
                        spath,
                        ctx,
                        meta,
                        &turn_dir,
                        "WEB_HANDOFF_INCOMPLETE",
                        format!("handoff report.md failed strict validation: {reason}"),
                        last_known_turns,
                        FailureGuardMode::Unconditional,
                    )?
                {
                    return Ok(out);
                }
            }
            Err(read_err) => {
                if let FailureCommitOutcome::Completed(out) =
                    commit_failure_or_last_chance_success_locked(
                        cfg,
                        spath,
                        ctx,
                        meta,
                        &turn_dir,
                        "WEB_HANDOFF_INCOMPLETE",
                        format!("refused unsafe or unreadable handoff report.md: {read_err}"),
                        last_known_turns,
                        FailureGuardMode::Unconditional,
                    )?
                {
                    return Ok(out);
                }
            }
            Ok(Some(ParsedHandoffReport::Incomplete)) | Ok(None) => {}
        }

        // 2) Monotonic partial-file progress update (before stall/probe checks).
        let now_pre = Instant::now();
        sched.on_partial_bytes(now_pre, handoff_partial_progress_bytes(&turn_dir));

        // 3) Evaluate either the confirmation-handed initial probe or a scheduled/event-triggered UI probe.
        let triggered_by_proc_exit = std::mem::take(&mut pending_proc_exit);
        let probe_eval = if let Some(init) = pending_initial_probe.take() {
            Some((now_pre, now_pre, init, true, false))
        } else if triggered_by_proc_exit || sched.should_probe_now(now_pre) {
            let probe_start = Instant::now();
            let proc_exit_recheck_due = sched.is_proc_exit_recheck_due(probe_start);
            let p = probe_ui();
            let after = Instant::now();
            sched.mark_probe_executed(probe_start, after);
            Some((probe_start, after, p, false, proc_exit_recheck_due))
        } else {
            None
        };

        if let Some((
            probe_start,
            after_probe,
            raw_probe,
            is_initial_probe,
            proc_exit_recheck_due,
        )) = probe_eval
        {
            let mut schedule_proc_recheck_if_needed = |sched: &mut WaitScheduler| {
                if !is_initial_probe && saw_proc_exit {
                    if proc_exit_recheck_due {
                        proc_exit_rechecks = proc_exit_rechecks.saturating_add(1);
                        if proc_exit_rechecks < 3 {
                            sched.schedule_proc_exit_recheck(after_probe);
                        }
                    } else if triggered_by_proc_exit
                        && proc_exit_rechecks < 3
                        && !sched.has_pending_proc_exit_recheck()
                    {
                        sched.schedule_proc_exit_recheck(after_probe);
                    }
                }
            };
            match raw_probe.normalize() {
                NormalizedProbe::Active {
                    has_stop,
                    approval_banner,
                    on_target_thread,
                    cur_turns,
                    target_task_state,
                } => {
                    last_probe_missing_window = false;
                    if on_target_thread && let Some(c) = cur_turns {
                        last_known_turns = Some(c);
                    }
                    if on_target_thread && let Some(banner) = approval_banner {
                        return mark_approval_required_locked(
                            cfg, spath, ctx, meta, &turn_dir, &banner,
                        );
                    }
                    if target_task_state == Some(SidebarTaskState::NeedsAttention) {
                        return mark_approval_required_locked(
                            cfg,
                            spath,
                            ctx,
                            meta,
                            &turn_dir,
                            "Gemini.app sidebar badge: Needs attention",
                        );
                    }
                    let turn_finished_definitively = !matches!(
                        target_task_state,
                        Some(SidebarTaskState::InProgress | SidebarTaskState::NeedsAttention)
                    ) && ((on_target_thread
                        && !has_stop
                        && matches!((meta.baseline_turns, cur_turns), (Some(b), Some(c)) if c > b))
                        || (!on_target_thread
                            && target_task_state == Some(SidebarTaskState::Ready)));

                    if turn_finished_definitively {
                        if sched.has_partial() {
                            sched.reset_strikes();
                            if let Some(stalled_sz) = sched.stalled_partial_bytes(after_probe) {
                                match commit_failure_or_last_chance_success_locked(
                                    cfg,
                                    spath,
                                    ctx,
                                    meta,
                                    &turn_dir,
                                    "WEB_HANDOFF_INCOMPLETE",
                                    "partial handoff file stalled past threshold after confirmed turn completion"
                                        .to_string(),
                                    last_known_turns,
                                    FailureGuardMode::StalledPartialMustEqual(stalled_sz),
                                )? {
                                    FailureCommitOutcome::Completed(out) => return Ok(out),
                                    FailureCommitOutcome::AbortedByNewProgress(cur_bytes) => {
                                        sched.on_lock_aborted_new_progress(
                                            Instant::now(),
                                            cur_bytes,
                                        );
                                    }
                                }
                            } else {
                                sched.defer_stall_recheck_if_due(after_probe);
                            }
                        } else {
                            let strikes =
                                sched.record_definitive_missing_file(probe_start, after_probe);
                            if strikes >= 3 {
                                match commit_failure_or_last_chance_success_locked(
                                    cfg,
                                    spath,
                                    ctx,
                                    meta,
                                    &turn_dir,
                                    "WEB_HANDOFF_FILE_MISSING",
                                    "Gemini.app turn finished without producing report.md or report.md.tmp after 3 probe cycles"
                                        .to_string(),
                                    last_known_turns,
                                    FailureGuardMode::MissingFileMustHaveNoPartial,
                                )? {
                                    FailureCommitOutcome::Completed(out) => return Ok(out),
                                    FailureCommitOutcome::AbortedByNewProgress(cur_bytes) => {
                                        sched.on_lock_aborted_new_progress(
                                            Instant::now(),
                                            cur_bytes,
                                        );
                                    }
                                }
                            }
                        }
                    } else {
                        sched.reset_strikes();
                        sched.defer_stall_recheck_if_due(after_probe);
                    }
                    schedule_proc_recheck_if_needed(&mut sched);
                }
                NormalizedProbe::WindowNotFound => {
                    sched.reset_strikes();
                    last_probe_missing_window = true;
                    sched.defer_stall_recheck_if_due(after_probe);
                    if saw_proc_exit || is_initial_probe {
                        if let Some(out) = try_harvest_and_commit_locked(
                            cfg,
                            spath,
                            ctx,
                            meta,
                            &turn_dir,
                            last_known_turns,
                        )? {
                            return Ok(out);
                        }
                        let page_id = meta.window_id.as_ref().map(|w| format!("gemini-app:{w}"));
                        let url = Some(bound_url.clone());
                        let msg = if saw_proc_exit {
                            "Gemini.app process exited and bound window is gone; preserving in-progress state and project lease"
                        } else {
                            "bound Gemini.app window is not open; preserving in-progress state and project lease"
                        };
                        return Err(WebDriverError::new("GEMINI_APP_WINDOW_NOT_FOUND", msg)
                            .with_session(WebSessionState::FailedVerified, url, page_id));
                    }
                }
                NormalizedProbe::TransientError => {
                    sched.reset_strikes();
                    sched.defer_stall_recheck_if_due(after_probe);
                    schedule_proc_recheck_if_needed(&mut sched);
                }
            }
        }

        // 4) Overall deadline check: keep in_progress, lease, and turn_dir untouched!
        let now = Instant::now();
        if sched.is_past_deadline(now) {
            if let Some(out) =
                try_harvest_and_commit_locked(cfg, spath, ctx, meta, &turn_dir, last_known_turns)?
            {
                return Ok(out);
            }
            let page_id = meta.window_id.as_ref().map(|w| format!("gemini-app:{w}"));
            let url = Some(bound_url);
            if last_probe_missing_window {
                return Err(WebDriverError::new(
                    "GEMINI_APP_WINDOW_NOT_FOUND",
                    "Gemini.app window not found while waiting for handoff report; preserving in-progress state and project lease",
                )
                .with_session(WebSessionState::FailedVerified, url, page_id));
            }
            return Err(WebDriverError::new(
                "WEB_SESSION_STILL_RUNNING",
                format!(
                    "Gemini.app handoff turn '{}' did not finish within {}s; run `ar-route web-wait --project {} --task {}` to continue waiting",
                    meta.turn_token, cfg.task_timeout_secs, ctx.project, ctx.task
                ),
            )
            .with_session(WebSessionState::StillRunning, url, page_id));
        }

        // 5) Lock-free kernel wait on single-kqueue tri-source watcher.
        let slice = sched.next_sleep_duration(now);
        if let Some(ref mut w) = watcher {
            match w.wait_next(slice) {
                Ok(wake) => {
                    let wake_now = Instant::now();
                    sched.on_diag_health_changed(wake_now, w.has_diag_log_watch());
                    if wake.process_exited {
                        pending_proc_exit = true;
                        saw_proc_exit = true;
                    }
                    if wake.diag_signal.is_some() {
                        sched.on_diag_signal(wake_now);
                    }
                }
                Err(_) => {
                    watcher = None;
                    sched.on_diag_health_changed(Instant::now(), false);
                    thread::sleep(slice.min(Duration::from_millis(100)));
                }
            }
        } else {
            thread::sleep(slice.min(Duration::from_millis(100)));
        }
    }
}
