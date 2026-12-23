//! Core orchestration for `agents-sync-probe`: request validation, state locking,
//! full active-unit reconciliation, fair round-robin active-only dispatch, and pruning.

pub mod config;
pub mod config_types;
pub mod diff;
#[cfg(unix)]
pub mod global_delivery;
#[cfg(unix)]
pub mod global_intent;
#[cfg(unix)]
pub mod global_sync;
pub mod hash;
pub mod lock;
pub mod orca_send;
pub mod path_guard;
pub mod path_ops;
#[cfg(unix)]
pub mod repo_sync;
pub mod state_store;

use config::{ProbeRequest, ProbeResponse};
use orca_send::CuratorSender;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeCommand {
    StartupSync,
    SyncNow,
    ManualSync,
}

impl ProbeCommand {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "startup-sync" => Some(Self::StartupSync),
            "sync-now" => Some(Self::SyncNow),
            "manual-sync" => Some(Self::ManualSync),
            _ => None,
        }
    }
}

#[cfg(not(unix))]
pub fn execute_request(
    _command: ProbeCommand,
    _req: &ProbeRequest,
    _sender: &dyn CuratorSender,
) -> ProbeResponse {
    ProbeResponse::error(
        "unsupported_platform",
        "agents-sync requires macOS or Linux",
        false,
    )
}

#[cfg(unix)]
pub fn execute_request(
    command: ProbeCommand,
    req: &ProbeRequest,
    sender: &dyn CuratorSender,
) -> ProbeResponse {
    use config::{EffectiveConfig, UnitOutcome, load_effective_config, validate_clean_abs_path};
    use global_sync::{commit_global_sent_receipt, freeze_global_unknown, reconcile_global_group};
    use lock::StateLock;
    use orca_send::{SendOutcome, SendRequest};
    use path_guard::{VerifiedDir, now_ms};
    use repo_sync::{commit_repo_sent_receipt, freeze_repo_unknown, reconcile_repo};
    use state_store::{
        DispatchStatus, RETRY_BACKOFF_MS, load_global_state, load_pending, load_repo_state,
        load_scheduler, prune_archived_artifacts, save_pending, save_scheduler,
    };
    use std::path::Path;

    let state_dir = match validate_clean_abs_path(req.state_dir.trim()) {
        Ok(p) => p.to_path_buf(),
        Err(c) => return ProbeResponse::error(c, "invalid stateDir", false),
    };
    let home_dir = match validate_clean_abs_path(req.home_dir.trim()) {
        Ok(p) => p.to_path_buf(),
        Err(c) => return ProbeResponse::error(c, "invalid homeDir", false),
    };

    let state_root = match VerifiedDir::ensure_private_dir(&state_dir) {
        Ok(d) => d,
        Err(e) => return ProbeResponse::error("state_dir_invalid", e, false),
    };

    let _lock = match StateLock::acquire(&state_root, 2_000) {
        Ok(l) => l,
        Err(code) => return ProbeResponse::error(code, "failed to acquire state lock", true),
    };

    let eff: EffectiveConfig = match load_effective_config(req, &state_root, &home_dir, &state_dir)
    {
        Ok(c) => c,
        Err((code, msg)) => return ProbeResponse::error(code, msg, false),
    };

    if !req.enabled && command != ProbeCommand::ManualSync {
        return ProbeResponse {
            ok: true,
            retryable: false,
            has_more_pending: false,
            dispatched_count: 0,
            failed_count: 0,
            error_code: None,
            last_error: None,
            units: Vec::new(),
        };
    }

    let manual_sync = command == ProbeCommand::ManualSync;
    let mut outcomes: Vec<UnitOutcome> = Vec::new();
    if eff.global_group.enabled {
        outcomes.push(reconcile_global_group(
            &state_root,
            &state_dir,
            &eff.global_group,
            &eff.curator_recipient,
            manual_sync,
        ));
    }
    for repo in &eff.repos {
        if repo.enabled {
            outcomes.push(reconcile_repo(
                &state_root,
                &state_dir,
                repo,
                &eff.curator_recipient,
                manual_sync,
            ));
        }
    }

    // Fair round-robin dispatch strictly over currently active (enabled) unit IDs.
    let active_ids = eff.active_unit_ids();
    let max_budget = req.max_dispatches_per_run.min(16) as usize;
    let mut dispatched_count = 0usize;
    let mut dispatch_retryable: Option<bool> = None;

    if max_budget > 0 && !active_ids.is_empty() {
        let mut cursor = load_scheduler(&state_root).unwrap_or_default();
        let ordered = rotate_active_ids(&active_ids, cursor.last_dispatched_unit.as_deref());
        let now = now_ms();

        for uid in ordered {
            if dispatched_count >= max_budget {
                break;
            }
            let Ok(Some(mut pd)) = load_pending(&state_root, &uid) else {
                continue;
            };
            if !matches!(
                pd.status,
                DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
            ) {
                continue;
            }
            if !manual_sync && pd.next_retry_after_ms > now {
                continue;
            }

            // Persist InFlight before invoking external CLI.
            pd.status = DispatchStatus::InFlight;
            if save_pending(&state_root, &pd).is_err() {
                set_unit_error(
                    &mut outcomes,
                    &uid,
                    "state_write_failed",
                    "failed to mark InFlight",
                );
                continue;
            }

            let handoff_path = state_dir.join("handoffs").join(&pd.handoff_file);
            let send_outcome = sender.send(&SendRequest {
                orca_bin: &req.orca_bin,
                recipient: &pd.recipient,
                subject: &pd.subject,
                body_file: Path::new(&handoff_path),
                handoff_id: &pd.handoff_id,
            });

            match send_outcome {
                SendOutcome::Delivered { message_id } => {
                    pd.status = DispatchStatus::SentReceipt {
                        message_id: message_id.clone(),
                    };
                    let _ = save_pending(&state_root, &pd);
                    let commit_res = if uid == "global" {
                        load_global_state(&state_root)
                            .and_then(|mut s| commit_global_sent_receipt(&state_root, &mut s, &pd))
                    } else if let Some(repo_id) = uid.strip_prefix("repo-") {
                        load_repo_state(&state_root, repo_id).and_then(|mut s| {
                            commit_repo_sent_receipt(&state_root, repo_id, &uid, &mut s, &pd)
                        })
                    } else {
                        Err("unknown_unit".to_string())
                    };
                    if let Err(e) = commit_res {
                        set_unit_error(&mut outcomes, &uid, "state_commit_failed", &e);
                    } else {
                        dispatched_count += 1;
                        set_unit_dispatched(&mut outcomes, &uid, &pd.handoff_id, message_id);
                    }
                }
                SendOutcome::DefiniteFailure { code, detail } => {
                    pd.status = DispatchStatus::DefiniteFailed;
                    let idx = (pd.attempt_count as usize).min(RETRY_BACKOFF_MS.len() - 1);
                    pd.attempt_count = pd.attempt_count.saturating_add(1);
                    pd.next_retry_after_ms = now_ms().saturating_add(RETRY_BACKOFF_MS[idx]);
                    let _ = save_pending(&state_root, &pd);
                    set_unit_error(&mut outcomes, &uid, code, &detail);
                    dispatch_retryable = Some(dispatch_retryable.unwrap_or(true));
                }
                SendOutcome::UnknownOutcome { code: _, detail } => {
                    let freeze_res = if uid == "global" {
                        load_global_state(&state_root)
                            .and_then(|mut s| freeze_global_unknown(&state_root, &mut s, &pd))
                    } else if let Some(repo_id) = uid.strip_prefix("repo-") {
                        load_repo_state(&state_root, repo_id).and_then(|mut s| {
                            freeze_repo_unknown(&state_root, repo_id, &uid, &mut s, &pd)
                        })
                    } else {
                        Err("unknown_unit".to_string())
                    };
                    if let Err(e) = freeze_res {
                        set_unit_error(&mut outcomes, &uid, "state_write_failed", &e);
                    } else {
                        set_unit_error(&mut outcomes, &uid, "orca_send_outcome_unknown", &detail);
                    }
                    dispatch_retryable = Some(false);
                }
            }

            cursor.last_dispatched_unit = Some(uid);
            let _ = save_scheduler(&state_root, &cursor);
        }
    }

    // Check remaining ready pending strictly among active_ids.
    let now = now_ms();
    let has_more_pending = active_ids.iter().any(|uid| {
        load_pending(&state_root, uid)
            .ok()
            .flatten()
            .is_some_and(|pd| {
                matches!(
                    pd.status,
                    DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
                ) && (manual_sync || pd.next_retry_after_ms <= now)
            })
    });

    // Prune archived diffs/handoffs while protecting all active pending & frozen_unknown files.
    let protected = collect_protected_artifacts(&state_root, &eff);
    prune_archived_artifacts(&state_root, &protected, 20);

    let failed_count = outcomes.iter().filter(|u| !u.ok).count();
    let first_err = outcomes.iter().find(|u| !u.ok);
    let error_code = first_err.and_then(|u| u.error_code.clone());
    let last_error = first_err.and_then(|u| u.detail.clone());
    let retryable = if failed_count == 0 {
        false
    } else if let Some(r) = dispatch_retryable {
        r
    } else {
        !matches!(
            error_code.as_deref(),
            Some(
                "orca_send_outcome_unknown"
                    | "config_invalid"
                    | "untracked_target_conflict"
                    | "legacy_snapshot_invalid"
                    | "oversize_diff_rejected"
                    | "symlink_leaf"
                    | "symlink_or_not_dir"
            )
        )
    };

    ProbeResponse {
        ok: failed_count == 0,
        retryable,
        has_more_pending,
        dispatched_count,
        failed_count,
        error_code,
        last_error,
        units: outcomes,
    }
}

#[cfg(unix)]
fn rotate_active_ids(active: &[String], last: Option<&str>) -> Vec<String> {
    if active.is_empty() {
        return Vec::new();
    }
    let start = match last.and_then(|l| active.iter().position(|x| x == l)) {
        Some(pos) => (pos + 1) % active.len(),
        None => 0,
    };
    let mut out = Vec::with_capacity(active.len());
    for i in 0..active.len() {
        out.push(active[(start + i) % active.len()].clone());
    }
    out
}

#[cfg(unix)]
fn set_unit_error(outcomes: &mut [config::UnitOutcome], uid: &str, code: &str, detail: &str) {
    if let Some(u) = outcomes.iter_mut().find(|o| o.unit_id == uid) {
        u.ok = false;
        u.error_code = Some(code.to_string());
        u.detail = Some(detail.to_string());
        if code == "orca_send_outcome_unknown" {
            u.action = "frozen_unknown".to_string();
        } else {
            u.action = "error".to_string();
        }
    }
}

#[cfg(unix)]
fn set_unit_dispatched(
    outcomes: &mut [config::UnitOutcome],
    uid: &str,
    handoff_id: &str,
    message_id: Option<String>,
) {
    if let Some(u) = outcomes.iter_mut().find(|o| o.unit_id == uid) {
        u.ok = true;
        u.action = "dispatched".to_string();
        u.error_code = None;
        u.detail = None;
        u.handoff_id = Some(handoff_id.to_string());
        u.message_id = message_id;
    }
}

#[cfg(unix)]
fn collect_protected_artifacts(
    state_root: &path_guard::VerifiedDir,
    eff: &config::EffectiveConfig,
) -> std::collections::BTreeSet<String> {
    let mut set = std::collections::BTreeSet::new();
    if let Ok(gs) = state_store::load_global_state(state_root)
        && let Some(u) = gs.frozen_unknown
    {
        set.insert(u.diff_file);
        set.insert(u.handoff_file);
    }
    if let Ok(Some(p)) = state_store::load_pending(state_root, "global") {
        set.insert(p.diff_file);
        set.insert(p.handoff_file);
    }
    for r in &eff.repos {
        if let Ok(rs) = state_store::load_repo_state(state_root, &r.id)
            && let Some(u) = rs.frozen_unknown
        {
            set.insert(u.diff_file);
            set.insert(u.handoff_file);
        }
        if let Ok(Some(p)) = state_store::load_pending(state_root, &r.unit_id) {
            set.insert(p.diff_file);
            set.insert(p.handoff_file);
        }
    }
    set
}
