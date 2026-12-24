//! Numbered `-1/-2/-3` Gemini.app slot lease inspection, locked stale reclaim, cross-round
//! exclusive ticket reservation, and explicit `web-release` release helpers (submodule of
//! `project_lease`).

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use super::{
    GEMINI_SLOT_LEASE_PREFIX, ProjectLeaseSideFields, SlotReservationMeta, corrupt_lease_err,
    read_lease_file_strict, write_project_thread_with_full_lease_meta,
};
use crate::config::validate_slug;
use crate::gemini_app_wait::read_consistent_session_and_handoff_unlocked;
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState};
use crate::project_thread::{PendingProjectTurn, ProjectThreadRecord, read_project_thread};
use crate::web_state::{now_epoch_secs, read_session_state, state_file_path};
use crate::web_state_handoff::{
    HandoffPhase, extract_gemini_app_thread_slug, read_handoff_meta_strict,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotLeaseObservation {
    Free {
        owned_by_caller_reservation: bool,
    },
    ReclaimableStale {
        lease_key: String,
        holder_project: String,
        holder_task: String,
        holder_round: String,
        holder_token: Option<String>,
    },
    BusyRunning {
        holder_project: String,
        holder_task: String,
        holder_round: String,
    },
    ReservedByOtherTicket {
        holder_project: String,
        holder_task: String,
    },
    BlockedApproval {
        holder_project: String,
        holder_task: String,
        holder_round: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotLeaseStatus {
    Free {
        owned_by_caller_reservation: bool,
    },
    BusyRunning {
        holder_project: String,
        holder_task: String,
        holder_round: String,
    },
    ReservedByOtherTicket {
        holder_project: String,
        holder_task: String,
    },
    BlockedApproval {
        holder_project: String,
        holder_task: String,
        holder_round: String,
    },
}

/// Return `true` when `slot_thread` is a numbered pool slot (distinct from un-suffixed `base_project`).
pub fn is_numbered_pool_slot(base_project: &str, slot_thread: &str) -> bool {
    !slot_thread.trim().eq_ignore_ascii_case(base_project.trim())
}

/// Compute the canonical `.project-thread.json` key for `(base_project, slot_thread)`.
/// Un-suffixed single sessions keep `<base_project>`; numbered slots use `@gemini-slot--<lower_slot>`.
pub fn gemini_slot_lease_key(base_project: &str, slot_thread: &str) -> String {
    let base = base_project.trim();
    let slot = slot_thread.trim();
    if slot.eq_ignore_ascii_case(base) {
        base.to_string()
    } else {
        format!("{GEMINI_SLOT_LEASE_PREFIX}{}", slot.to_ascii_lowercase())
    }
}

/// Collect all lease keys in `state_dir` that correspond to `slot_thread` (bidirectional coverage of
/// `@gemini-slot--<lower_slot>.project-thread.json` and any case-matching `<slot>.project-thread.json`).
pub fn collect_matching_lease_keys_for_slot(
    state_dir: &Path,
    base_project: &str,
    slot_thread: &str,
) -> Vec<String> {
    let slot = slot_thread.trim();
    let numbered_key = format!("{GEMINI_SLOT_LEASE_PREFIX}{}", slot.to_ascii_lowercase());
    let mut keys = Vec::new();
    let mut seen = HashSet::new();
    let mut push_unique = |k: String| {
        if seen.insert(k.clone()) {
            keys.push(k);
        }
    };
    push_unique(numbered_key);
    if slot.eq_ignore_ascii_case(base_project.trim()) {
        push_unique(base_project.trim().to_string());
    }
    if let Ok(entries) = fs::read_dir(state_dir) {
        for ent in entries.flatten() {
            if let Some(name) = ent.file_name().to_str()
                && let Some(stem) = name.strip_suffix(".project-thread.json")
                && stem.eq_ignore_ascii_case(slot)
            {
                push_unique(stem.to_string());
            }
        }
    }
    keys
}

fn resolve_pending_holder_project(
    lease_key: &str,
    rec: &ProjectThreadRecord,
    side: &ProjectLeaseSideFields,
    base_project: &str,
) -> String {
    if let Some(ref hp) = side.pending_project {
        return hp.clone();
    }
    if !rec.project.trim().is_empty() && !rec.project.starts_with(GEMINI_SLOT_LEASE_PREFIX) {
        return rec.project.trim().to_string();
    }
    if !lease_key.starts_with(GEMINI_SLOT_LEASE_PREFIX) {
        return lease_key.to_string();
    }
    base_project.trim().to_string()
}

fn classify_pending_on_lease_file(
    state_dir: &Path,
    lease_key: &str,
    rec: &ProjectThreadRecord,
    side: &ProjectLeaseSideFields,
    base_project: &str,
) -> Result<Option<SlotLeaseObservation>, WebDriverError> {
    let Some(ref pending) = rec.pending_turn else {
        return Ok(None);
    };
    let holder_project = resolve_pending_holder_project(lease_key, rec, side, base_project);
    let other_path = state_file_path(state_dir, &holder_project, &pending.task);
    if !other_path.exists() {
        return Ok(Some(SlotLeaseObservation::BusyRunning {
            holder_project,
            holder_task: pending.task.clone(),
            holder_round: pending.round.clone(),
        }));
    }
    let Some((st, hm)) =
        read_consistent_session_and_handoff_unlocked(&other_path, &holder_project, &pending.task)?
    else {
        return Ok(Some(SlotLeaseObservation::BusyRunning {
            holder_project,
            holder_task: pending.task.clone(),
            holder_round: pending.round.clone(),
        }));
    };
    if side.pending_turn_token.is_some() && hm.is_none() {
        return Err(corrupt_lease_err(format!(
            "lease '{}' carries pending_turn_token but state file '{}' is missing handoff_v1",
            lease_key,
            other_path.display()
        )));
    }
    if st.in_progress && !st.archived {
        if hm
            .as_ref()
            .is_some_and(|m| m.phase == HandoffPhase::ApprovalRequired)
        {
            return Ok(Some(SlotLeaseObservation::BlockedApproval {
                holder_project,
                holder_task: pending.task.clone(),
                holder_round: pending.round.clone(),
            }));
        }
        return Ok(Some(SlotLeaseObservation::BusyRunning {
            holder_project,
            holder_task: pending.task.clone(),
            holder_round: pending.round.clone(),
        }));
    }
    let confirmed_terminal = match (&side.pending_turn_token, &hm) {
        (Some(tok), Some(m)) => m.turn_token != *tok || m.phase.is_terminal() || st.archived,
        (None, _) => true,
        (Some(_), None) => false,
    };
    if confirmed_terminal {
        Ok(Some(SlotLeaseObservation::ReclaimableStale {
            lease_key: lease_key.to_string(),
            holder_project,
            holder_task: pending.task.clone(),
            holder_round: pending.round.clone(),
            holder_token: side.pending_turn_token.clone(),
        }))
    } else {
        Ok(Some(SlotLeaseObservation::BusyRunning {
            holder_project,
            holder_task: pending.task.clone(),
            holder_round: pending.round.clone(),
        }))
    }
}

fn scan_state_dir_for_slot_activity(
    state_dir: &Path,
    base_project: &str,
    slot_thread: &str,
    caller_task: &str,
) -> Option<SlotLeaseObservation> {
    let slot = slot_thread.trim();
    let is_unsuffixed = slot.eq_ignore_ascii_case(base_project.trim());
    let Ok(entries) = fs::read_dir(state_dir) else {
        return None;
    };
    for ent in entries.flatten() {
        let p = ent.path();
        if !p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".state.json"))
        {
            continue;
        }
        let Ok(st) = read_session_state(&p) else {
            continue;
        };
        if !st.in_progress || st.archived {
            continue;
        }
        let bound_match = extract_gemini_app_thread_slug(&st.session_url)
            .is_some_and(|s| s.eq_ignore_ascii_case(slot));
        let safari_unsuffixed_match = is_unsuffixed
            && st.project.eq_ignore_ascii_case(base_project.trim())
            && st.task != caller_task
            && st
                .last_mode
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case("Tasks"));
        if !bound_match && !safari_unsuffixed_match {
            continue;
        }
        if bound_match
            && let Ok(Some(hm)) = read_handoff_meta_strict(&p)
            && hm.phase == HandoffPhase::ApprovalRequired
        {
            return Some(SlotLeaseObservation::BlockedApproval {
                holder_project: st.project,
                holder_task: st.task,
                holder_round: st.last_round,
            });
        }
        return Some(SlotLeaseObservation::BusyRunning {
            holder_project: st.project,
            holder_task: st.task,
            holder_round: st.last_round,
        });
    }
    None
}

/// Pure read-only slot lease pre-screen (never mutates disk).
/// Checks bidirectional matching lease files (`@gemini-slot--<lower>` & `<slot>`), never skips
/// `pending_turn` by matching task name, detects `WEB_STATE_CORRUPT`, checks cross-round
/// `reserved_task`, and supplements with active `state_dir/*.state.json` turns.
pub fn inspect_slot_lease_readonly(
    state_dir: &Path,
    base_project: &str,
    slot_thread: &str,
    caller_task: &str,
) -> Result<SlotLeaseObservation, WebDriverError> {
    let keys = collect_matching_lease_keys_for_slot(state_dir, base_project, slot_thread);
    let mut first_stale: Option<SlotLeaseObservation> = None;
    let mut reserved_other: Option<SlotLeaseObservation> = None;
    let mut owned_by_caller_reservation = false;

    for key in &keys {
        let Some((rec, side)) = read_lease_file_strict(state_dir, key)? else {
            continue;
        };
        if let Some(obs) =
            classify_pending_on_lease_file(state_dir, key, &rec, &side, base_project)?
        {
            match obs {
                SlotLeaseObservation::BlockedApproval { .. }
                | SlotLeaseObservation::BusyRunning { .. } => return Ok(obs),
                SlotLeaseObservation::ReclaimableStale { .. } if first_stale.is_none() => {
                    first_stale = Some(obs);
                }
                _ => {}
            }
        }
        if let Some(ref res_task) = side.reservation.reserved_task {
            let res_proj = side
                .reservation
                .reserved_project
                .clone()
                .unwrap_or_else(|| base_project.trim().to_string());
            if res_proj.eq_ignore_ascii_case(base_project.trim()) && res_task == caller_task {
                owned_by_caller_reservation = true;
            } else if reserved_other.is_none() {
                reserved_other = Some(SlotLeaseObservation::ReservedByOtherTicket {
                    holder_project: res_proj,
                    holder_task: res_task.clone(),
                });
            }
        }
    }

    if let Some(stale) = first_stale {
        return Ok(stale);
    }
    if let Some(active) =
        scan_state_dir_for_slot_activity(state_dir, base_project, slot_thread, caller_task)
    {
        return Ok(active);
    }
    if let Some(other) = reserved_other {
        return Ok(other);
    }
    Ok(SlotLeaseObservation::Free {
        owned_by_caller_reservation,
    })
}

/// Lock-protected stale `pending_turn` reclaim + authoritative slot lease classification.
/// Preserves valid `reserved_*` ticket reservations when reclaiming a confirmed-terminal
/// `pending_turn`.
pub fn reclaim_and_classify_slot_lease_locked(
    _lock: &BrowserLockGuard,
    state_dir: &Path,
    base_project: &str,
    slot_thread: &str,
    caller_task: &str,
) -> Result<SlotLeaseStatus, WebDriverError> {
    let keys = collect_matching_lease_keys_for_slot(state_dir, base_project, slot_thread);
    for key in &keys {
        let Some((mut rec, mut side)) = read_lease_file_strict(state_dir, key)? else {
            continue;
        };
        if let Some(SlotLeaseObservation::ReclaimableStale { .. }) =
            classify_pending_on_lease_file(state_dir, key, &rec, &side, base_project)?
        {
            rec.pending_turn = None;
            rec.updated_at_epoch_secs = now_epoch_secs();
            side.pending_project = None;
            side.pending_turn_token = None;
            side.pending_driver = None;
            write_project_thread_with_full_lease_meta(state_dir, key, &rec, &side)
                .map_err(|e| WebDriverError::new("GEMINI_APP_STATE_WRITE_ERROR", e))?;
        }
    }

    match inspect_slot_lease_readonly(state_dir, base_project, slot_thread, caller_task)? {
        SlotLeaseObservation::Free {
            owned_by_caller_reservation,
        } => Ok(SlotLeaseStatus::Free {
            owned_by_caller_reservation,
        }),
        SlotLeaseObservation::BusyRunning {
            holder_project,
            holder_task,
            holder_round,
        }
        | SlotLeaseObservation::ReclaimableStale {
            holder_project,
            holder_task,
            holder_round,
            ..
        } => Ok(SlotLeaseStatus::BusyRunning {
            holder_project,
            holder_task,
            holder_round,
        }),
        SlotLeaseObservation::ReservedByOtherTicket {
            holder_project,
            holder_task,
        } => Ok(SlotLeaseStatus::ReservedByOtherTicket {
            holder_project,
            holder_task,
        }),
        SlotLeaseObservation::BlockedApproval {
            holder_project,
            holder_task,
            holder_round,
        } => Ok(SlotLeaseStatus::BlockedApproval {
            holder_project,
            holder_task,
            holder_round,
        }),
    }
}

fn clear_other_slot_reservations_for_ticket_locked(
    state_dir: &Path,
    keep_lease_key: &str,
    base_project: &str,
    task: &str,
) {
    let Ok(entries) = fs::read_dir(state_dir) else {
        return;
    };
    for ent in entries.flatten() {
        let Some(name) = ent.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".project-thread.json") else {
            continue;
        };
        if !stem.starts_with(GEMINI_SLOT_LEASE_PREFIX) || stem == keep_lease_key {
            continue;
        }
        let Ok(Some((mut rec, mut side))) = read_lease_file_strict(state_dir, stem) else {
            continue;
        };
        if side
            .reservation
            .reserved_project
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case(base_project))
            && side.reservation.reserved_task.as_deref() == Some(task)
        {
            side.reservation = SlotReservationMeta::default();
            rec.updated_at_epoch_secs = now_epoch_secs();
            let _ = write_project_thread_with_full_lease_meta(state_dir, stem, &rec, &side);
        }
    }
}

/// Reserve a `Gemini.app` slot lease under `BrowserLockGuard`:
/// - For numbered slots (`-1/-2/-3`): writes both `pending_turn` and cross-round ticket
///   reservation (`reserved_project`, `reserved_task`, `reserved_at_epoch_secs`) and clears any
///   stale reservation for the same `(base_project, task)` on other slots.
/// - For legacy un-suffixed single sessions: preserves Safari routing and leaves `reserved_*` as `None`.
#[allow(clippy::too_many_arguments)]
pub fn reserve_gemini_app_slot_lease_locked(
    _lock: &BrowserLockGuard,
    state_dir: &Path,
    base_project: &str,
    slot_thread: &str,
    pending: PendingProjectTurn,
    turn_token: &str,
    page_id: &str,
) -> Result<(), WebDriverError> {
    let lease_key = gemini_slot_lease_key(base_project, slot_thread);
    let numbered = is_numbered_pool_slot(base_project, slot_thread);
    let now = now_epoch_secs();
    let task_name = pending.task.clone();

    if numbered {
        clear_other_slot_reservations_for_ticket_locked(
            state_dir,
            &lease_key,
            base_project,
            &task_name,
        );
    }

    let mut rec = read_project_thread(state_dir, &lease_key)
        .ok()
        .flatten()
        .unwrap_or_else(|| ProjectThreadRecord {
            project: lease_key.clone(),
            session_url: String::new(),
            browser_page_id: Some(page_id.to_string()),
            mode: "Tasks".to_string(),
            pinned_title: slot_thread.to_string(),
            known_turn_count: pending.baseline_count,
            safari_app_url: String::new(),
            safari_account: None,
            pending_turn: None,
            updated_at_epoch_secs: now,
        });
    if numbered && rec.pinned_title.trim().is_empty() {
        rec.pinned_title = slot_thread.to_string();
    }
    rec.known_turn_count = rec.known_turn_count.max(pending.baseline_count);
    rec.pending_turn = Some(pending);
    rec.updated_at_epoch_secs = now;

    let reservation = if numbered {
        SlotReservationMeta {
            reserved_project: Some(base_project.trim().to_string()),
            reserved_task: Some(task_name),
            reserved_at_epoch_secs: Some(now),
        }
    } else {
        SlotReservationMeta::default()
    };
    let side = ProjectLeaseSideFields {
        pending_project: Some(base_project.trim().to_string()),
        pending_turn_token: Some(turn_token.to_string()),
        pending_driver: Some("gemini-app".to_string()),
        reservation,
    };
    write_project_thread_with_full_lease_meta(state_dir, &lease_key, &rec, &side)
        .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))
}

/// Release `pending_turn` for `(base_project, slot_thread, task, round)` ONLY when owned and
/// matching `expected_token`; clears cross-round `reserved_*` iff `clear_ticket_reservation` is
/// `true` and the reservation belongs to `(base_project, task)`.
#[allow(clippy::too_many_arguments)]
pub fn release_gemini_app_slot_if_owned_with_token(
    state_dir: &Path,
    base_project: &str,
    slot_thread: &str,
    task: &str,
    round: &str,
    expected_token: Option<&str>,
    new_known_count: Option<usize>,
    clear_ticket_reservation: bool,
) {
    let lease_key = gemini_slot_lease_key(base_project, slot_thread);
    let Ok(Some((mut rec, mut side))) = read_lease_file_strict(state_dir, &lease_key) else {
        return;
    };
    let owned = rec
        .pending_turn
        .as_ref()
        .is_some_and(|p| p.task == task && p.round.eq_ignore_ascii_case(round))
        && side
            .pending_project
            .as_deref()
            .is_none_or(|hp| hp.eq_ignore_ascii_case(base_project));
    if !owned {
        return;
    }
    if let Some(ref stored) = side.pending_turn_token
        && expected_token != Some(stored.as_str())
    {
        return;
    }
    rec.pending_turn = None;
    side.pending_project = None;
    side.pending_turn_token = None;
    side.pending_driver = None;
    if clear_ticket_reservation
        && side.reservation.reserved_task.as_deref() == Some(task)
        && side
            .reservation
            .reserved_project
            .as_deref()
            .is_none_or(|rp| rp.eq_ignore_ascii_case(base_project))
    {
        side.reservation = SlotReservationMeta::default();
    }
    if let Some(cnt) = new_known_count {
        rec.known_turn_count = rec.known_turn_count.max(cnt);
    }
    rec.updated_at_epoch_secs = now_epoch_secs();
    let _ = write_project_thread_with_full_lease_meta(state_dir, &lease_key, &rec, &side);
}

/// Explicitly release cross-round numbered-slot reservations for `(project, task)`.
/// Refuses with `WEB_INFLIGHT_UNCONFIRMED` when the task is still in progress unless `force == true`.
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

    let spath = state_file_path(state_dir, project, task);
    if !force
        && spath.exists()
        && let Some((st, _)) = read_consistent_session_and_handoff_unlocked(&spath, project, task)?
        && st.in_progress
        && !st.archived
    {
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

    let mut released_slots = Vec::new();
    let Ok(entries) = fs::read_dir(state_dir) else {
        return Ok(released_slots);
    };
    let mut slot_keys: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let stem = name.strip_suffix(".project-thread.json")?;
            stem.starts_with(GEMINI_SLOT_LEASE_PREFIX)
                .then(|| stem.to_string())
        })
        .collect();
    slot_keys.sort();

    for key in slot_keys {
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
            && side
                .pending_project
                .as_deref()
                .is_none_or(|p| p.eq_ignore_ascii_case(project));
        if !force && res_match && pending_match {
            return Err(WebDriverError::new(
                "WEB_INFLIGHT_UNCONFIRMED",
                format!(
                    "slot '{key}' still holds active pending_turn for '{project}/{task}'; pass `--force` to override"
                ),
            )
            .with_session(WebSessionState::FailedVerified, None, None));
        }
        if res_match || (force && pending_match) {
            side.reservation = SlotReservationMeta::default();
            if force && pending_match {
                rec.pending_turn = None;
                side.pending_project = None;
                side.pending_turn_token = None;
                side.pending_driver = None;
            }
            rec.updated_at_epoch_secs = now_epoch_secs();
            write_project_thread_with_full_lease_meta(state_dir, &key, &rec, &side)
                .map_err(|e| WebDriverError::new("GEMINI_APP_STATE_WRITE_ERROR", e))?;
            let display_slot = if !rec.pinned_title.trim().is_empty() {
                rec.pinned_title.trim().to_string()
            } else {
                key.strip_prefix(GEMINI_SLOT_LEASE_PREFIX)
                    .unwrap_or(&key)
                    .to_string()
            };
            released_slots.push(display_slot);
        }
    }
    Ok(released_slots)
}
