//! Per-repository `<repo_path>/AGENTS.md` reconciliation: `.devin` legacy
//! snapshot migration gate and deterministic state transitions.

#![cfg(unix)]

pub use crate::repo_delivery::{commit_repo_sent_receipt, freeze_repo_unknown};

use crate::budget_model::BudgetReport;
use crate::config::{EffectiveRepo, UnitOutcome};
use crate::path_guard::{LeafObservation, MAX_RULE_FILE_BYTES, VerifiedDir, observe_utf8_leaf};
use crate::repo_delivery::{
    adjudicate_repo_frozen_unknown, create_repo_pending, phase0_recover_repo, repo_err, repo_ok,
};
use crate::state_store::{
    DispatchStatus, RepoSyncState, ensure_pending_snapshot_synced, load_pending, load_repo_state,
    read_snapshot_optional, remove_pending, save_repo_state, write_snapshot_atomic,
};
use std::collections::BTreeSet;
use std::path::Path;

#[allow(clippy::too_many_arguments)]
pub fn reconcile_repo(
    state_root: &VerifiedDir,
    state_dir: &Path,
    repo: &EffectiveRepo,
    recipient: &str,
    unit_manual: bool,
    budget_report: Option<&BudgetReport>,
    just_committed_artifacts: &mut BTreeSet<String>,
) -> (UnitOutcome, Option<String>) {
    if let Err(e) = crate::writeback::complete_writeback_intent(state_root, &repo.unit_id) {
        return (
            repo_err(repo, "error", "state_recovery_failed", e, false),
            None,
        );
    }
    let mut state = match load_repo_state(state_root, &repo.id) {
        Ok(s) => s,
        Err(e) => return (repo_err(repo, "error", "state_read_failed", e, false), None),
    };
    let phase0_fp = match phase0_recover_repo(
        state_root,
        repo,
        &mut state,
        budget_report,
        just_committed_artifacts,
    ) {
        Ok(fp) => fp,
        Err(e) => {
            return (
                repo_err(
                    repo,
                    "error",
                    "state_recovery_failed",
                    e,
                    state.migrated_from_legacy,
                ),
                None,
            );
        }
    };
    let out = reconcile_repo_after_phase0(
        state_root,
        state_dir,
        repo,
        recipient,
        unit_manual,
        budget_report,
        &mut state,
    );
    (out, phase0_fp)
}

#[allow(clippy::too_many_arguments)]
fn reconcile_repo_after_phase0(
    state_root: &VerifiedDir,
    state_dir: &Path,
    repo: &EffectiveRepo,
    recipient: &str,
    unit_manual: bool,
    budget_report: Option<&BudgetReport>,
    state: &mut RepoSyncState,
) -> UnitOutcome {
    let agents_path = repo.repo_path.join("AGENTS.md");
    let current = match observe_utf8_leaf(&agents_path, MAX_RULE_FILE_BYTES) {
        LeafObservation::Missing { .. } => {
            if let Ok(Some(p)) = load_pending(state_root, &repo.unit_id)
                && matches!(
                    p.status,
                    DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
                )
                && let Err(e) = remove_pending(state_root, &repo.unit_id)
            {
                return repo_err(
                    repo,
                    "error",
                    "state_write_failed",
                    e,
                    state.migrated_from_legacy,
                );
            }
            return repo_ok(repo, "absent", state.migrated_from_legacy);
        }
        LeafObservation::Rejected(code) => {
            return repo_err(
                repo,
                "error",
                code,
                format!("rejected {}", agents_path.display()),
                state.migrated_from_legacy,
            );
        }
        LeafObservation::Valid(f) => f,
    };

    let snaps = match state_root.open_or_create_private_child("snapshots") {
        Ok(d) => d,
        Err(e) => {
            return repo_err(
                repo,
                "error",
                "state_write_failed",
                e,
                state.migrated_from_legacy,
            );
        }
    };
    let delivered_name = format!("{}.delivered.md", repo.unit_id);

    let existing_pending = match load_pending(state_root, &repo.unit_id) {
        Ok(p) => p,
        Err(e) => {
            return repo_err(
                repo,
                "error",
                "state_read_failed",
                e,
                state.migrated_from_legacy,
            );
        }
    };
    let mut just_migrated = false;

    if state.delivered_sha256.is_none()
        && existing_pending.is_none()
        && state.frozen_unknown.is_none()
    {
        let legacy_path = repo
            .repo_path
            .join(".devin/agents-sync/state/AGENTS.last.md");
        match observe_utf8_leaf(&legacy_path, MAX_RULE_FILE_BYTES) {
            LeafObservation::Valid(legacy) if legacy.size > 0 => {
                if let Err(e) = write_snapshot_atomic(&snaps, &delivered_name, &legacy.bytes) {
                    return repo_err(repo, "error", "state_write_failed", e, false);
                }
                state.delivered_sha256 = Some(legacy.sha256);
                state.local_desired_sha256 = Some(current.sha256.clone());
                state.migrated_from_legacy = true;
                if let Err(e) = save_repo_state(state_root, &repo.id, state) {
                    return repo_err(repo, "error", "state_write_failed", e, true);
                }
                just_migrated = true;
            }
            LeafObservation::Valid(_) | LeafObservation::Rejected(_) => {
                return repo_err(
                    repo,
                    "error",
                    "legacy_snapshot_invalid",
                    format!(
                        "invalid or empty legacy snapshot at {}",
                        legacy_path.display()
                    ),
                    false,
                );
            }
            LeafObservation::Missing { .. } => {
                if current.size == 0 {
                    return repo_ok(repo, "empty_unseeded", false);
                }
                if let Err(e) = write_snapshot_atomic(&snaps, &delivered_name, &current.bytes) {
                    return repo_err(repo, "error", "state_write_failed", e, false);
                }
                state.delivered_sha256 = Some(current.sha256.clone());
                state.local_desired_sha256 = Some(current.sha256);
                state.migrated_from_legacy = false;
                if let Err(e) = save_repo_state(state_root, &repo.id, state) {
                    return repo_err(repo, "error", "state_write_failed", e, false);
                }
                return repo_ok(repo, "seeded", false);
            }
        }
    }

    let delivered_sha = state.delivered_sha256.clone().unwrap_or_default();
    let delivered_text = match read_snapshot_optional(&snaps, &delivered_name) {
        Ok(Some(t)) => t,
        Ok(None) => {
            return repo_err(
                repo,
                "error",
                "state_corrupt",
                "missing delivered snapshot",
                state.migrated_from_legacy,
            );
        }
        Err(e) => {
            return repo_err(
                repo,
                "error",
                "state_read_failed",
                e,
                state.migrated_from_legacy,
            );
        }
    };

    if current.size == 0 && !delivered_text.is_empty() {
        return repo_err(
            repo,
            "error",
            "transient_empty_file",
            format!("0-byte AGENTS.md in {}", repo.repo_label),
            state.migrated_from_legacy,
        );
    }

    state.local_desired_sha256 = Some(current.sha256.clone());
    if let Err(e) = save_repo_state(state_root, &repo.id, state) {
        return repo_err(
            repo,
            "error",
            "state_write_failed",
            e,
            state.migrated_from_legacy,
        );
    }

    if let Some(unknown) = state.frozen_unknown.clone() {
        return adjudicate_repo_frozen_unknown(
            state_root,
            state_dir,
            &snaps,
            repo,
            recipient,
            unit_manual,
            state,
            &unknown,
            existing_pending,
            &current,
            &delivered_text,
            &delivered_sha,
            budget_report,
        );
    }

    if current.sha256 == delivered_sha {
        if let Some(existing) = existing_pending
            && matches!(
                existing.status,
                DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
            )
        {
            if let Err(e) = remove_pending(state_root, &repo.unit_id) {
                return repo_err(
                    repo,
                    "error",
                    "state_write_failed",
                    e,
                    state.migrated_from_legacy,
                );
            }
            return repo_ok(repo, "reverted_cancelled", state.migrated_from_legacy);
        }
        let action = if just_migrated {
            "migrated"
        } else {
            "unchanged"
        };
        return repo_ok(repo, action, state.migrated_from_legacy);
    }

    if let Some(existing) = existing_pending
        && existing.target_sha256 == current.sha256
    {
        if let Err((code, msg)) =
            ensure_pending_snapshot_synced(&snaps, &repo.unit_id, &current.sha256, &current.bytes)
        {
            return repo_err(repo, "error", code, msg, state.migrated_from_legacy);
        }
        let mut o = repo_ok(repo, "queued", state.migrated_from_legacy);
        o.handoff_id = Some(existing.handoff_id);
        return o;
    }

    match create_repo_pending(
        state_root,
        state_dir,
        repo,
        recipient,
        state,
        &delivered_text,
        &delivered_sha,
        &current.text,
        &current.sha256,
        None,
        budget_report,
    ) {
        Ok(pd) => {
            let mut o = repo_ok(repo, "queued", state.migrated_from_legacy);
            o.handoff_id = Some(pd.handoff_id);
            o
        }
        Err((c, d)) => repo_err(repo, "error", c, d, state.migrated_from_legacy),
    }
}
