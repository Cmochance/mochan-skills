//! Explicit `web-release` slot reservation cleanup and lock-free `LocalFastPath` pre-check
//! (submodule of `project_lease`).

use std::fs;
use std::path::Path;
use std::time::Duration;

use super::slots::{
    SlotLeaseObservation, classify_pending_on_lease_file, is_numbered_pool_slot,
    resolve_pending_holder_project,
};
use super::{
    GEMINI_SLOT_LEASE_PREFIX, SlotReservationMeta, read_lease_file_strict,
    write_project_thread_with_full_lease_meta,
};
use crate::config::validate_slug;
use crate::file_hook::cleanup_turn_dir_idempotent;
use crate::gemini_app_wait::read_consistent_session_and_handoff_unlocked;
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState};
use crate::web_state::{
    now_epoch_secs, read_persisted_last_model, state_file_path, write_session_state_with_handoff,
};
use crate::web_state_handoff::{
    HandoffMetaAction, HandoffPhase, extract_gemini_app_thread_slug, is_allowed_project_slot_slug,
};

fn push_unique_slot_ci(slots: &mut Vec<String>, candidate: String) {
    if !slots.iter().any(|s| s.eq_ignore_ascii_case(&candidate)) {
        slots.push(candidate);
    }
}

fn own_numbered_slot_keys(state_dir: &Path, project: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(state_dir) else {
        return Vec::new();
    };
    let mut keys: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let stem = name.strip_suffix(".project-thread.json")?;
            let slot_slug = stem.strip_prefix(GEMINI_SLOT_LEASE_PREFIX)?;
            (is_allowed_project_slot_slug(project, slot_slug)
                && is_numbered_pool_slot(project, slot_slug))
            .then(|| stem.to_string())
        })
        .collect();
    keys.sort();
    keys
}

/// Lock-free pre-check for `LocalFastPath`: returns `true` only when `state_dir` exists and
/// either `<project>-<task>.state.json` is corrupt / still in progress on `gemini-app`, or one of
/// `project`'s own `-1/-2/-3` numbered slot lease files is corrupt or holds a reservation /
/// `pending_turn` for `(project, task)`. Returns `false` with zero lock acquisition otherwise.
pub fn may_need_local_fast_path_slot_release(state_dir: &Path, project: &str, task: &str) -> bool {
    if !state_dir.is_dir() {
        return false;
    }
    let spath = state_file_path(state_dir, project, task);
    if spath.exists() {
        match read_consistent_session_and_handoff_unlocked(&spath, project, task) {
            Err(_) => return true,
            Ok(Some((st, hm)))
                if st.in_progress
                    && !st.archived
                    && (hm.is_some() || st.session_url.starts_with("gemini-app://")) =>
            {
                return true;
            }
            _ => {}
        }
    }
    for key in own_numbered_slot_keys(state_dir, project) {
        match read_lease_file_strict(state_dir, &key) {
            Err(_) => return true,
            Ok(Some((rec, side))) => {
                let res_match = side
                    .reservation
                    .reserved_project
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(project))
                    && side.reservation.reserved_task.as_deref() == Some(task);
                let pending_match = rec.pending_turn.as_ref().is_some_and(|p| p.task == task)
                    && resolve_pending_holder_project(&key, &rec, &side, project)
                        .eq_ignore_ascii_case(project);
                if res_match || pending_match {
                    return true;
                }
            }
            Ok(None) => {}
        }
    }
    false
}

/// Explicitly release cross-round numbered-slot reservations for `(project, task)`.
/// Refuses with `WEB_INFLIGHT_UNCONFIRMED` when the task is still in progress unless `force == true`.
/// Under `force == true`, also closes the task's local in-progress `.state.json` (`FailedClosed`)
/// and cleans up its local `turn_dir` so the slot can accept a new ticket immediately.
/// Atomic disk writes wake any queued `kqueue` waiters watching `state_dir`.
pub fn release_ticket_slot_reservation(
    state_dir: &Path,
    project: &str,
    task: &str,
    force: bool,
) -> Result<Vec<String>, WebDriverError> {
    validate_slug("project", project).map_err(|e| WebDriverError::new("INVALID_ARGUMENT", e))?;
    validate_slug("task", task).map_err(|e| WebDriverError::new("INVALID_ARGUMENT", e))?;
    let _lock = BrowserLockGuard::acquire(state_dir, Duration::from_secs(60))?;
    let mut released_slots = Vec::new();

    // Step A: intercept or close this task's `.state.json` (and clean up local turn_dir on --force).
    let spath = state_file_path(state_dir, project, task);
    if spath.exists()
        && let Some((mut st, mut hm_opt)) =
            read_consistent_session_and_handoff_unlocked(&spath, project, task)?
        && st.in_progress
        && !st.archived
    {
        if !force {
            return Err(WebDriverError::new(
                "WEB_INFLIGHT_UNCONFIRMED",
                format!(
                    "task '{project}/{task}' is still in progress; harvest via `web-wait` first or pass `--force`"
                ),
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(st.session_url),
                st.browser_page_id,
            ));
        }
        let eff_model = read_persisted_last_model(&spath);
        st.in_progress = false;
        st.last_round_succeeded = false;
        st.archive_action = None;
        st.updated_at_epoch_secs = now_epoch_secs();
        let cleanup_pair = hm_opt.as_mut().map(|hm| {
            hm.phase = HandoffPhase::FailedClosed;
            (hm.inbox_dir.clone(), hm.turn_dir_name.clone())
        });
        let action = match hm_opt {
            Some(hm) => HandoffMetaAction::Set(hm),
            None => HandoffMetaAction::Preserve,
        };
        write_session_state_with_handoff(&spath, &st, eff_model.as_deref(), action)
            .map_err(|e| WebDriverError::new("GEMINI_APP_STATE_WRITE_ERROR", e))?;
        if let Some((inbox, turn_dir_name)) = cleanup_pair {
            cleanup_turn_dir_idempotent(&inbox, &turn_dir_name);
        }
        if let Some(slug) = extract_gemini_app_thread_slug(&st.session_url)
            && is_allowed_project_slot_slug(project, slug)
            && is_numbered_pool_slot(project, slug)
        {
            push_unique_slot_ci(&mut released_slots, slug.to_string());
        }
    }

    // Step B: independently clean this task's `pending_turn` on un-suffixed `<project>.project-thread.json`
    // (preserving all web/Safari routing fields and other tasks).
    if let Some((mut rec, mut side)) = read_lease_file_strict(state_dir, project)?
        && rec.pending_turn.as_ref().is_some_and(|p| p.task == task)
        && resolve_pending_holder_project(project, &rec, &side, project)
            .eq_ignore_ascii_case(project)
    {
        let should_clear = if force {
            true
        } else {
            match classify_pending_on_lease_file(state_dir, project, &rec, &side, project)? {
                Some(
                    SlotLeaseObservation::BusyRunning { .. }
                    | SlotLeaseObservation::BlockedApproval { .. },
                ) => {
                    return Err(WebDriverError::new(
                        "WEB_INFLIGHT_UNCONFIRMED",
                        format!(
                            "project thread '{project}' still holds active pending_turn for '{project}/{task}'; pass `--force` to override"
                        ),
                    )
                    .with_session(WebSessionState::FailedVerified, None, None));
                }
                Some(SlotLeaseObservation::ReclaimableStale { .. }) => true,
                _ => false,
            }
        };
        if should_clear {
            rec.pending_turn = None;
            side.pending_project = None;
            side.pending_turn_token = None;
            side.pending_driver = None;
            rec.updated_at_epoch_secs = now_epoch_secs();
            write_project_thread_with_full_lease_meta(state_dir, project, &rec, &side)
                .map_err(|e| WebDriverError::new("GEMINI_APP_STATE_WRITE_ERROR", e))?;
        }
    }

    // Step C: scan strictly this project's own `-1/-2/-3` numbered slot lease files.
    for key in own_numbered_slot_keys(state_dir, project) {
        let Some((mut rec, mut side)) = read_lease_file_strict(state_dir, &key)? else {
            continue;
        };
        let res_match = side
            .reservation
            .reserved_project
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case(project))
            && side.reservation.reserved_task.as_deref() == Some(task);
        let pending_match = rec.pending_turn.as_ref().is_some_and(|p| p.task == task)
            && resolve_pending_holder_project(&key, &rec, &side, project)
                .eq_ignore_ascii_case(project);

        let mut clear_stale_pending = false;
        if pending_match && !force {
            match classify_pending_on_lease_file(state_dir, &key, &rec, &side, project)? {
                Some(
                    SlotLeaseObservation::BusyRunning { .. }
                    | SlotLeaseObservation::BlockedApproval { .. },
                ) => {
                    return Err(WebDriverError::new(
                        "WEB_INFLIGHT_UNCONFIRMED",
                        format!(
                            "slot '{key}' still holds active pending_turn for '{project}/{task}'; pass `--force` to override"
                        ),
                    )
                    .with_session(WebSessionState::FailedVerified, None, None));
                }
                Some(SlotLeaseObservation::ReclaimableStale { .. }) => {
                    clear_stale_pending = true;
                }
                _ => {}
            }
        }

        if res_match || (force && pending_match) || clear_stale_pending {
            if res_match {
                side.reservation = SlotReservationMeta::default();
            }
            if (force && pending_match) || clear_stale_pending {
                rec.pending_turn = None;
                side.pending_project = None;
                side.pending_turn_token = None;
                side.pending_driver = None;
            }
            rec.updated_at_epoch_secs = now_epoch_secs();
            write_project_thread_with_full_lease_meta(state_dir, &key, &rec, &side)
                .map_err(|e| WebDriverError::new("GEMINI_APP_STATE_WRITE_ERROR", e))?;
            if res_match || (force && pending_match) {
                let display_slot = if !rec.pinned_title.trim().is_empty() {
                    rec.pinned_title.trim().to_string()
                } else {
                    key.strip_prefix(GEMINI_SLOT_LEASE_PREFIX)
                        .unwrap_or(&key)
                        .to_string()
                };
                push_unique_slot_ci(&mut released_slots, display_slot);
            }
        }
    }

    released_slots.sort();
    Ok(released_slots)
}
