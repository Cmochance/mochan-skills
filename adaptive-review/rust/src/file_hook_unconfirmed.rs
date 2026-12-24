//! Lock-protected inspection and promotion helpers for unconfirmed (`PreClick` / `SendUnconfirmed`)
//! `Gemini.app` handoff turns (submodule of `file_hook_wait`).

use std::path::Path;
use std::time::Duration;

use super::{
    FileHookWaitContext, LockGuardCheck, OwnedDiskState, check_disk_state_under_lock,
    commit_handoff_success_under_lock, gemini_state_write_err, try_harvest_complete_report,
};
use crate::config::WebConfig;
use crate::file_hook::{cleanup_turn_dir_idempotent, handoff_partial_progress_bytes};
use crate::gemini_app_wait::read_consistent_session_and_handoff_unlocked;
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState};
use crate::project_lease::release_gemini_app_slot_if_owned_with_token;
use crate::web_gemini::WebReviewOutcome;
use crate::web_state::{
    SessionState, now_epoch_secs, read_persisted_last_model, write_session_state_with_handoff,
};
use crate::web_state_handoff::{
    HandoffMetaAction, HandoffPhase, HandoffStateMeta, extract_gemini_app_thread_slug,
    gemini_app_thread_url, validate_bound_gemini_thread_for_project,
};

/// Resolve the validated slot-specific `gemini-app://thread/<slot>` URL bound to this turn
/// once on wait-loop entry, falling back to `gemini-app://thread/<project>` when absent or invalid.
pub(crate) fn resolve_turn_bound_gemini_url(
    spath: &Path,
    ctx: &FileHookWaitContext<'_>,
    meta: &HandoffStateMeta,
) -> String {
    if let Ok(Some((st, Some(hm)))) =
        read_consistent_session_and_handoff_unlocked(spath, ctx.project, ctx.task)
        && st.last_round.eq_ignore_ascii_case(ctx.round)
        && hm.turn_token == meta.turn_token
        && let Ok(slug) = validate_bound_gemini_thread_for_project(ctx.project, &st.session_url)
    {
        return gemini_app_thread_url(&slug);
    }
    gemini_app_thread_url(ctx.project)
}

#[derive(Debug, Clone, Copy)]
pub(super) enum FailureGuardMode {
    Unconditional,
    MissingFileMustHaveNoPartial,
    StalledPartialMustEqual(u64),
}

pub(super) enum FailureCommitOutcome {
    Completed(WebReviewOutcome),
    AbortedByNewProgress(Option<u64>),
}

#[allow(clippy::too_many_arguments)]
pub(super) fn commit_failure_or_last_chance_success_locked(
    cfg: &WebConfig,
    spath: &Path,
    ctx: &FileHookWaitContext<'_>,
    meta: &HandoffStateMeta,
    turn_dir: &Path,
    err_code: &'static str,
    err_msg: String,
    known_turns: Option<usize>,
    guard: FailureGuardMode,
) -> Result<FailureCommitOutcome, WebDriverError> {
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    match check_disk_state_under_lock(cfg, spath, ctx, meta)? {
        LockGuardCheck::AlreadyCompleted(out) => Ok(FailureCommitOutcome::Completed(out)),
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
                return Ok(FailureCommitOutcome::Completed(out));
            }
            match guard {
                FailureGuardMode::Unconditional => {}
                FailureGuardMode::MissingFileMustHaveNoPartial => {
                    if let Some(cur_bytes) = handoff_partial_progress_bytes(turn_dir) {
                        return Ok(FailureCommitOutcome::AbortedByNewProgress(Some(cur_bytes)));
                    }
                }
                FailureGuardMode::StalledPartialMustEqual(stalled_sz) => {
                    let cur_bytes = handoff_partial_progress_bytes(turn_dir);
                    if cur_bytes != Some(stalled_sz) {
                        return Ok(FailureCommitOutcome::AbortedByNewProgress(cur_bytes));
                    }
                }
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
            let slot_thread = extract_gemini_app_thread_slug(&saved_url).unwrap_or(ctx.project);
            release_gemini_app_slot_if_owned_with_token(
                &cfg.state_dir,
                ctx.project,
                slot_thread,
                ctx.task,
                ctx.round,
                Some(&meta.turn_token),
                known_turns,
                ctx.round.eq_ignore_ascii_case("R1"),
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
