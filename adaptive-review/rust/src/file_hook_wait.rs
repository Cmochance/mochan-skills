//! Lock-free `DirEventWatcher` file-hook waiter with in-lock anti-overwrite dual-waiter safety,
//! last-chance harvest priority, approval banner detection, and strict stall/missing guards.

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
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState};
use crate::project_lease::release_project_turn_if_owned_with_token;
use crate::router::ReviewTier;
use crate::web_gemini::{WebReviewMode, WebReviewOutcome};
use crate::web_state::{
    SessionState, now_epoch_secs, read_persisted_last_model, read_session_state,
    write_session_state_with_handoff,
};
use crate::web_state_handoff::{
    HandoffMetaAction, HandoffPhase, HandoffStateMeta, gemini_app_thread_url,
    read_handoff_meta_strict,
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
    WindowNotFound,
    TransientError(String),
}

struct OwnedDiskState {
    disk_state: SessionState,
    disk_meta: HandoffStateMeta,
}

enum LockGuardCheck {
    AlreadyCompleted(WebReviewOutcome),
    AlreadyClosed(WebDriverError),
    ActiveOwned(Box<OwnedDiskState>),
}

fn check_disk_state_under_lock(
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

    // 1) Completed short-circuit reuse: another concurrent waiter already harvested this round!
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

    // 2) Round, token, and active-phase guard: never overwrite a superseded or cross-round turn!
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

fn gemini_state_write_err(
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

fn try_harvest_complete_report(turn_dir: &Path, turn_token: &str) -> Option<(String, String)> {
    match try_harvest_verified_handoff_file(turn_dir, turn_token, DEFAULT_HANDOFF_REPORT_MAX_BYTES)
    {
        Ok(Some(ParsedHandoffReport::Complete {
            raw_text, decision, ..
        })) => Some((raw_text, decision)),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_handoff_success_under_lock(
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

    release_project_turn_if_owned_with_token(
        &cfg.state_dir,
        ctx.project,
        ctx.task,
        ctx.round,
        Some(&meta.turn_token),
        known_turns.or_else(|| meta.baseline_turns.map(|b| b.saturating_add(1))),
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

fn try_harvest_and_commit_locked(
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

#[allow(clippy::too_many_arguments)]
fn commit_failure_or_last_chance_success_locked(
    cfg: &WebConfig,
    spath: &Path,
    ctx: &FileHookWaitContext<'_>,
    meta: &HandoffStateMeta,
    turn_dir: &Path,
    err_code: &'static str,
    err_msg: String,
    known_turns: Option<usize>,
) -> Result<WebReviewOutcome, WebDriverError> {
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    match check_disk_state_under_lock(cfg, spath, ctx, meta)? {
        LockGuardCheck::AlreadyCompleted(out) => Ok(out),
        LockGuardCheck::AlreadyClosed(err) => Err(err),
        LockGuardCheck::ActiveOwned(owned) => {
            if let Some((raw_text, decision)) =
                try_harvest_complete_report(turn_dir, &meta.turn_token)
            {
                return commit_handoff_success_under_lock(
                    cfg,
                    spath,
                    ctx,
                    meta,
                    *owned,
                    raw_text,
                    decision,
                    known_turns,
                );
            }
            let OwnedDiskState {
                mut disk_state,
                mut disk_meta,
            } = *owned;
            let eff_model = ctx
                .last_model
                .map(ToOwned::to_owned)
                .or_else(|| read_persisted_last_model(spath));
            let saved_url = disk_state.session_url.clone();
            let saved_pid = disk_state.browser_page_id.clone();
            disk_state.in_progress = false;
            disk_state.last_round_succeeded = false;
            disk_state.updated_at_epoch_secs = now_epoch_secs();
            disk_meta.phase = HandoffPhase::FailedClosed;
            let _ = write_session_state_with_handoff(
                spath,
                &disk_state,
                eff_model.as_deref(),
                HandoffMetaAction::Set(disk_meta),
            );
            release_project_turn_if_owned_with_token(
                &cfg.state_dir,
                ctx.project,
                ctx.task,
                ctx.round,
                Some(&meta.turn_token),
                known_turns,
            );
            cleanup_turn_dir_idempotent(&meta.inbox_dir, &meta.turn_dir_name);
            Err(WebDriverError::new(err_code, err_msg).with_session(
                WebSessionState::FailedVerified,
                Some(saved_url),
                saved_pid,
            ))
        }
    }
}

pub(crate) fn mark_approval_required_locked(
    cfg: &WebConfig,
    spath: &Path,
    ctx: &FileHookWaitContext<'_>,
    meta: &HandoffStateMeta,
    turn_dir: &Path,
    banner: &str,
) -> Result<WebReviewOutcome, WebDriverError> {
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    match check_disk_state_under_lock(cfg, spath, ctx, meta)? {
        LockGuardCheck::AlreadyCompleted(out) => Ok(out),
        LockGuardCheck::AlreadyClosed(err) => Err(err),
        LockGuardCheck::ActiveOwned(owned) => {
            if let Some((raw_text, decision)) =
                try_harvest_complete_report(turn_dir, &meta.turn_token)
            {
                return commit_handoff_success_under_lock(
                    cfg, spath, ctx, meta, *owned, raw_text, decision, None,
                );
            }
            let OwnedDiskState {
                mut disk_state,
                mut disk_meta,
            } = *owned;
            let eff_model = ctx
                .last_model
                .map(ToOwned::to_owned)
                .or_else(|| read_persisted_last_model(spath));
            let saved_url = disk_state.session_url.clone();
            let saved_pid = disk_state.browser_page_id.clone();
            disk_state.in_progress = true;
            disk_state.archive_action = None;
            disk_state.updated_at_epoch_secs = now_epoch_secs();
            disk_meta.phase = HandoffPhase::ApprovalRequired;
            write_session_state_with_handoff(
                spath,
                &disk_state,
                eff_model.as_deref(),
                HandoffMetaAction::Set(disk_meta),
            )
            .map_err(|e| gemini_state_write_err(e, Some(saved_url.clone()), saved_pid.clone()))?;
            Err(WebDriverError::new(
                "WEB_INTERACTIVE_APPROVAL_REQUIRED",
                format!(
                    "Gemini.app requires manual sandbox/folder approval ('{banner}'); approve in Gemini.app then run `ar-route web-wait --project {} --task {}`",
                    ctx.project, ctx.task
                ),
            )
            .with_session(WebSessionState::FailedVerified, Some(saved_url), saved_pid))
        }
    }
}

pub(crate) enum UnconfirmedCheckOutcome {
    Completed(WebReviewOutcome),
    StillUnconfirmed,
    AlreadyAdvanced(Box<(SessionState, HandoffStateMeta)>),
}

pub(crate) fn inspect_or_harvest_unconfirmed_locked(
    cfg: &WebConfig,
    spath: &Path,
    ctx: &FileHookWaitContext<'_>,
    meta: &HandoffStateMeta,
    turn_dir: &Path,
) -> Result<UnconfirmedCheckOutcome, WebDriverError> {
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    match check_disk_state_under_lock(cfg, spath, ctx, meta)? {
        LockGuardCheck::AlreadyCompleted(out) => Ok(UnconfirmedCheckOutcome::Completed(out)),
        LockGuardCheck::AlreadyClosed(err) => Err(err),
        LockGuardCheck::ActiveOwned(owned) => {
            if let Some((raw_text, decision)) =
                try_harvest_complete_report(turn_dir, &meta.turn_token)
            {
                let out = commit_handoff_success_under_lock(
                    cfg, spath, ctx, meta, *owned, raw_text, decision, None,
                )?;
                return Ok(UnconfirmedCheckOutcome::Completed(out));
            }
            if matches!(
                owned.disk_meta.phase,
                HandoffPhase::SubmittedWaiting | HandoffPhase::ApprovalRequired
            ) {
                return Ok(UnconfirmedCheckOutcome::AlreadyAdvanced(Box::new((
                    owned.disk_state,
                    owned.disk_meta,
                ))));
            }
            Ok(UnconfirmedCheckOutcome::StillUnconfirmed)
        }
    }
}

pub(crate) enum PromoteOutcome {
    Completed(WebReviewOutcome),
    Promoted(Box<(SessionState, HandoffStateMeta)>),
}

pub(crate) fn promote_preclick_to_submitted_waiting_locked(
    cfg: &WebConfig,
    spath: &Path,
    ctx: &FileHookWaitContext<'_>,
    meta: &HandoffStateMeta,
    turn_dir: &Path,
) -> Result<PromoteOutcome, WebDriverError> {
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    match check_disk_state_under_lock(cfg, spath, ctx, meta)? {
        LockGuardCheck::AlreadyCompleted(out) => Ok(PromoteOutcome::Completed(out)),
        LockGuardCheck::AlreadyClosed(err) => Err(err),
        LockGuardCheck::ActiveOwned(owned) => {
            if let Some((raw_text, decision)) =
                try_harvest_complete_report(turn_dir, &meta.turn_token)
            {
                let out = commit_handoff_success_under_lock(
                    cfg, spath, ctx, meta, *owned, raw_text, decision, None,
                )?;
                return Ok(PromoteOutcome::Completed(out));
            }
            let OwnedDiskState {
                mut disk_state,
                mut disk_meta,
            } = *owned;
            if matches!(
                disk_meta.phase,
                HandoffPhase::SubmittedWaiting | HandoffPhase::ApprovalRequired
            ) {
                return Ok(PromoteOutcome::Promoted(Box::new((disk_state, disk_meta))));
            }
            let eff_model = ctx
                .last_model
                .map(ToOwned::to_owned)
                .or_else(|| read_persisted_last_model(spath));
            let saved_url = disk_state.session_url.clone();
            let saved_pid = disk_state.browser_page_id.clone();
            disk_meta.phase = HandoffPhase::SubmittedWaiting;
            disk_state.archive_action = None;
            disk_state.updated_at_epoch_secs = now_epoch_secs();
            write_session_state_with_handoff(
                spath,
                &disk_state,
                eff_model.as_deref(),
                HandoffMetaAction::Set(disk_meta.clone()),
            )
            .map_err(|e| gemini_state_write_err(e, Some(saved_url), saved_pid))?;
            Ok(PromoteOutcome::Promoted(Box::new((disk_state, disk_meta))))
        }
    }
}

/// Lock-free file-hook wait loop. Releases `BrowserLockGuard` while waiting on `DirEventWatcher`
/// and re-acquires the lock ONLY for state reads/writes, enforcing anti-overwrite dual-waiter
/// safety, last-chance harvest priority, approval banner detection, and strict stall/missing rules.
pub fn wait_for_file_hook_report<F>(
    cfg: &WebConfig,
    spath: &Path,
    ctx: &FileHookWaitContext<'_>,
    meta: &HandoffStateMeta,
    pre_mounted_watcher: Option<DirEventWatcher>,
    mut probe_ui: F,
) -> Result<WebReviewOutcome, WebDriverError>
where
    F: FnMut() -> FileHookWaitUiProbe,
{
    let turn_dir = resolve_validated_turn_dir(&meta.inbox_dir, &meta.turn_dir_name)?;

    // Immediate entry check under lock: handles concurrent Waiter B arriving after Waiter A already
    // completed and cleaned up `turn_dir`, as well as zero-race pre-renamed `report.md`!
    if let Some(out) = try_harvest_and_commit_locked(cfg, spath, ctx, meta, &turn_dir, None)? {
        return Ok(out);
    }

    let mut watcher = match pre_mounted_watcher {
        Some(w) => Some(w),
        None if turn_dir.is_dir() => DirEventWatcher::new(&turn_dir).ok(),
        None => None,
    };

    let fast_mode = cfg.poll_interval_ms <= 200;
    let probe_interval = if fast_mode {
        Duration::from_millis(cfg.poll_interval_ms.clamp(25, 100))
    } else {
        Duration::from_secs(5)
    };
    let stall_threshold = if fast_mode {
        Duration::from_millis(600)
    } else {
        Duration::from_secs(45)
    };
    let deadline = Instant::now() + Duration::from_secs(cfg.task_timeout_secs);

    let mut last_probe_at: Option<Instant> = None;
    let mut last_partial_bytes: Option<u64> = None;
    let mut partial_stall_since: Option<Instant> = None;
    let mut missing_file_strikes: usize = 0;
    let mut last_probe_missing_window = false;
    let mut last_known_turns: Option<usize> = None;

    loop {
        // 1) Check `report.md` directly (zero-race on entry and every wakeup).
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
                return commit_failure_or_last_chance_success_locked(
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
                );
            }
            Ok(Some(ParsedHandoffReport::InvalidReport { reason })) => {
                return commit_failure_or_last_chance_success_locked(
                    cfg,
                    spath,
                    ctx,
                    meta,
                    &turn_dir,
                    "WEB_HANDOFF_INCOMPLETE",
                    format!("handoff report.md failed strict validation: {reason}"),
                    last_known_turns,
                );
            }
            Err(read_err) => {
                return commit_failure_or_last_chance_success_locked(
                    cfg,
                    spath,
                    ctx,
                    meta,
                    &turn_dir,
                    "WEB_HANDOFF_INCOMPLETE",
                    format!("refused unsafe or unreadable handoff report.md: {read_err}"),
                    last_known_turns,
                );
            }
            Ok(Some(ParsedHandoffReport::Incomplete)) | Ok(None) => {}
        }

        // 2) Update monotonic stall tracker for `.tmp` or partial `report.md`.
        let cur_partial = handoff_partial_progress_bytes(&turn_dir);
        match cur_partial {
            Some(sz) => {
                if last_partial_bytes != Some(sz) {
                    last_partial_bytes = Some(sz);
                    partial_stall_since = Some(Instant::now());
                }
            }
            None => {
                last_partial_bytes = None;
                partial_stall_since = None;
            }
        }

        // 3) Throttled monotonic UI probe (caps probes even under event storms).
        let should_probe = last_probe_at.is_none_or(|t| t.elapsed() >= probe_interval);
        if should_probe {
            last_probe_at = Some(Instant::now());
            match probe_ui() {
                FileHookWaitUiProbe::Active {
                    has_stop,
                    approval_banner,
                    on_target_thread,
                    cur_turns,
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
                    let turn_finished_definitively = !has_stop
                        && on_target_thread
                        && matches!((meta.baseline_turns, cur_turns), (Some(b), Some(c)) if c > b);
                    if turn_finished_definitively {
                        if last_partial_bytes.is_some() {
                            missing_file_strikes = 0;
                            if partial_stall_since.is_some_and(|t| t.elapsed() >= stall_threshold) {
                                return commit_failure_or_last_chance_success_locked(
                                    cfg,
                                    spath,
                                    ctx,
                                    meta,
                                    &turn_dir,
                                    "WEB_HANDOFF_INCOMPLETE",
                                    "partial handoff file stalled past threshold after confirmed turn completion"
                                        .to_string(),
                                    cur_turns,
                                );
                            }
                        } else {
                            missing_file_strikes += 1;
                            if missing_file_strikes >= 3 {
                                return commit_failure_or_last_chance_success_locked(
                                    cfg,
                                    spath,
                                    ctx,
                                    meta,
                                    &turn_dir,
                                    "WEB_HANDOFF_FILE_MISSING",
                                    "Gemini.app turn finished without producing report.md or report.md.tmp after 3 probe cycles"
                                        .to_string(),
                                    cur_turns,
                                );
                            }
                        }
                    } else {
                        missing_file_strikes = 0;
                    }
                }
                FileHookWaitUiProbe::WindowNotFound => {
                    missing_file_strikes = 0;
                    last_probe_missing_window = true;
                }
                FileHookWaitUiProbe::TransientError(_) => {
                    missing_file_strikes = 0;
                }
            }
        }

        // 4) Overall timeout check: keep in_progress, lease, and turn_dir untouched!
        let now = Instant::now();
        if now >= deadline {
            if let Some(out) =
                try_harvest_and_commit_locked(cfg, spath, ctx, meta, &turn_dir, last_known_turns)?
            {
                return Ok(out);
            }
            let page_id = meta.window_id.as_ref().map(|w| format!("gemini-app:{w}"));
            let url = Some(gemini_app_thread_url(ctx.project));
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

        // 5) Wait lock-free on kernel DirEventWatcher (bounded by remaining time and next UI probe).
        let rem = deadline.saturating_duration_since(now);
        let until_probe = last_probe_at
            .map(|t| probe_interval.saturating_sub(t.elapsed()))
            .unwrap_or(probe_interval);
        let slice = rem.min(until_probe.max(Duration::from_millis(10)));
        if let Some(ref mut w) = watcher {
            if w.wait_timeout(slice).is_err() {
                watcher = None;
                thread::sleep(slice.min(Duration::from_millis(100)));
            }
        } else {
            thread::sleep(slice.min(Duration::from_millis(100)));
        }
    }
}
