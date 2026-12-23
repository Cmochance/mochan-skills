//! Per-repository `<repo_path>/AGENTS.md` reconciliation: Phase-0a recovery,
//! `.devin` legacy snapshot migration gate, and full deterministic state transitions.

#![cfg(unix)]

use crate::config::{EffectiveRepo, UnitOutcome};
use crate::path_guard::{
    LeafObservation, MAX_RULE_FILE_BYTES, VerifiedDir, now_ms, observe_utf8_leaf,
};
use crate::state_store::{
    DispatchStatus, FrozenUnknownDelivery, PendingBuildParams, PendingDispatch, RepoSyncState,
    load_pending, load_repo_state, read_snapshot_optional, remove_pending, save_repo_state,
    write_pending_dispatch, write_snapshot_atomic,
};
use std::path::Path;

fn repo_ok(repo: &EffectiveRepo, action: &str, migrated: bool) -> UnitOutcome {
    UnitOutcome {
        unit_id: repo.unit_id.clone(),
        kind: "repo".to_string(),
        action: action.to_string(),
        ok: true,
        error_code: None,
        detail: None,
        migrated_from_legacy: migrated,
        handoff_id: None,
        message_id: None,
    }
}

fn repo_err(
    repo: &EffectiveRepo,
    action: &str,
    code: &str,
    detail: impl Into<String>,
    migrated: bool,
) -> UnitOutcome {
    UnitOutcome {
        unit_id: repo.unit_id.clone(),
        kind: "repo".to_string(),
        action: action.to_string(),
        ok: false,
        error_code: Some(code.to_string()),
        detail: Some(detail.into()),
        migrated_from_legacy: migrated,
        handoff_id: None,
        message_id: None,
    }
}

pub fn commit_repo_sent_receipt(
    state_root: &VerifiedDir,
    repo_id: &str,
    unit_id: &str,
    state: &mut RepoSyncState,
    pending: &PendingDispatch,
) -> Result<(), String> {
    let snaps = state_root.open_or_create_private_child("snapshots")?;
    let pending_name = format!("{unit_id}.pending.md");
    let delivered_name = format!("{unit_id}.delivered.md");
    let pending_text = read_snapshot_optional(&snaps, &pending_name)?
        .ok_or_else(|| "missing_pending_snapshot".to_string())?;
    write_snapshot_atomic(&snaps, &delivered_name, pending_text.as_bytes())?;
    state.delivered_sha256 = Some(pending.target_sha256.clone());
    if let Some(seq) = pending.resolves_unknown_seq
        && state.frozen_unknown.as_ref().is_some_and(|u| u.seq == seq)
    {
        state.frozen_unknown = None;
    }
    save_repo_state(state_root, repo_id, state)?;
    remove_pending(state_root, unit_id)?;
    Ok(())
}

pub fn freeze_repo_unknown(
    state_root: &VerifiedDir,
    repo_id: &str,
    unit_id: &str,
    state: &mut RepoSyncState,
    pending: &PendingDispatch,
) -> Result<(), String> {
    let snaps = state_root.open_or_create_private_child("snapshots")?;
    let pending_name = format!("{unit_id}.pending.md");
    let unk_snap = format!("{unit_id}.unknown-s{}.md", pending.seq);
    if let Some(pending_text) = read_snapshot_optional(&snaps, &pending_name)? {
        write_snapshot_atomic(&snaps, &unk_snap, pending_text.as_bytes())?;
    }
    state.frozen_unknown = Some(FrozenUnknownDelivery {
        handoff_id: pending.handoff_id.clone(),
        seq: pending.seq,
        base_sha256: pending.base_sha256.clone(),
        unknown_target_sha256: pending.target_sha256.clone(),
        diff_file: pending.diff_file.clone(),
        handoff_file: pending.handoff_file.clone(),
        unknown_snapshot_file: unk_snap,
        created_at_ms: now_ms(),
    });
    save_repo_state(state_root, repo_id, state)?;
    remove_pending(state_root, unit_id)?;
    Ok(())
}

fn phase0_recover_repo(
    state_root: &VerifiedDir,
    repo: &EffectiveRepo,
    state: &mut RepoSyncState,
) -> Result<(), String> {
    let Some(pending) = load_pending(state_root, &repo.unit_id)? else {
        return Ok(());
    };
    match &pending.status {
        DispatchStatus::SentReceipt { .. } => {
            commit_repo_sent_receipt(state_root, &repo.id, &repo.unit_id, state, &pending)
        }
        DispatchStatus::InFlight => {
            freeze_repo_unknown(state_root, &repo.id, &repo.unit_id, state, &pending)
        }
        DispatchStatus::Prepared | DispatchStatus::DefiniteFailed => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
fn create_repo_pending(
    state_root: &VerifiedDir,
    state_dir: &Path,
    repo: &EffectiveRepo,
    recipient: &str,
    state: &mut RepoSyncState,
    base_text: &str,
    base_sha: &str,
    target_text: &str,
    target_sha: &str,
    supersedes: Option<(&str, u64, bool)>,
) -> Result<PendingDispatch, (&'static str, String)> {
    state.next_handoff_seq = state.next_handoff_seq.saturating_add(1);
    let old_label = format!("{}/AGENTS.md (base)", repo.repo_label);
    let new_label = format!("{}/AGENTS.md (target)", repo.repo_label);
    let source = repo
        .repo_path
        .join("AGENTS.md")
        .to_string_lossy()
        .to_string();
    let pd = write_pending_dispatch(
        state_root,
        state_dir,
        &PendingBuildParams {
            unit_id: &repo.unit_id,
            kind: "repo",
            project: &repo.project,
            source_label: &source,
            recipient,
            subject: &repo.subject,
            old_label: &old_label,
            new_label: &new_label,
            base_text,
            base_sha,
            target_text,
            target_sha,
            seq: state.next_handoff_seq,
            supersedes,
        },
    )?;
    save_repo_state(state_root, &repo.id, state).map_err(|e| ("state_write_failed", e))?;
    Ok(pd)
}

pub fn reconcile_repo(
    state_root: &VerifiedDir,
    state_dir: &Path,
    repo: &EffectiveRepo,
    recipient: &str,
    manual_sync: bool,
) -> UnitOutcome {
    let mut state = match load_repo_state(state_root, &repo.id) {
        Ok(s) => s,
        Err(e) => return repo_err(repo, "error", "state_read_failed", e, false),
    };
    if let Err(e) = phase0_recover_repo(state_root, repo, &mut state) {
        return repo_err(
            repo,
            "error",
            "state_recovery_failed",
            e,
            state.migrated_from_legacy,
        );
    }

    let agents_path = repo.repo_path.join("AGENTS.md");
    let current = match observe_utf8_leaf(&agents_path, MAX_RULE_FILE_BYTES) {
        LeafObservation::Missing { .. } => {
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

    // Cold start: no delivered, no pending, no frozen_unknown.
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
                if let Err(e) = save_repo_state(state_root, &repo.id, &state) {
                    return repo_err(repo, "error", "state_write_failed", e, true);
                }
                just_migrated = true;
                // Fall through to incremental comparison against current AGENTS.md in the same run!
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
                if let Err(e) = save_repo_state(state_root, &repo.id, &state) {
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
    if let Err(e) = save_repo_state(state_root, &repo.id, &state) {
        return repo_err(
            repo,
            "error",
            "state_write_failed",
            e,
            state.migrated_from_legacy,
        );
    }

    if let Some(unknown) = state.frozen_unknown.clone() {
        if !manual_sync {
            return repo_err(
                repo,
                "frozen_unknown",
                "orca_send_outcome_unknown",
                format!("previous handoff {} outcome unknown", unknown.handoff_id),
                state.migrated_from_legacy,
            );
        }
        let is_calibration = current.sha256 == delivered_sha;
        let (base_text, base_sha) = if is_calibration {
            let unk_text = match read_snapshot_optional(&snaps, &unknown.unknown_snapshot_file) {
                Ok(o) => o.unwrap_or_default(),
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
            (unk_text, unknown.unknown_target_sha256.clone())
        } else {
            (delivered_text, delivered_sha)
        };
        return match create_repo_pending(
            state_root,
            state_dir,
            repo,
            recipient,
            &mut state,
            &base_text,
            &base_sha,
            &current.text,
            &current.sha256,
            Some((unknown.handoff_id.as_str(), unknown.seq, is_calibration)),
        ) {
            Ok(pd) => {
                let mut o = repo_ok(repo, "queued", state.migrated_from_legacy);
                o.handoff_id = Some(pd.handoff_id);
                o
            }
            Err((c, d)) => repo_err(repo, "error", c, d, state.migrated_from_legacy),
        };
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
        let mut o = repo_ok(repo, "queued", state.migrated_from_legacy);
        o.handoff_id = Some(existing.handoff_id);
        return o;
    }

    match create_repo_pending(
        state_root,
        state_dir,
        repo,
        recipient,
        &mut state,
        &delivered_text,
        &delivered_sha,
        &current.text,
        &current.sha256,
        None,
    ) {
        Ok(pd) => {
            let mut o = repo_ok(repo, "queued", state.migrated_from_legacy);
            o.handoff_id = Some(pd.handoff_id);
            o
        }
        Err((c, d)) => repo_err(repo, "error", c, d, state.migrated_from_legacy),
    }
}
