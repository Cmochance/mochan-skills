//! Per-repository delivery recovery (`SentReceipt`/`InFlight`), pending creation,
//! and decoupled `frozen_unknown` adjudication.

#![cfg(unix)]

use crate::budget_model::BudgetReport;
use crate::budget_sync::record_piggybacked_breach_if_current;
use crate::config::{EffectiveRepo, UnitOutcome};
use crate::hash::sha256_hex;
use crate::path_guard::{ObservedFile, VerifiedDir, now_ms};
use crate::state_store::{
    DispatchStatus, FrozenUnknownDelivery, PendingBuildParams, PendingDispatch, RepoSyncState,
    ensure_pending_snapshot_synced, load_pending, read_snapshot_optional,
    record_pending_artifact_names, remove_pending, save_repo_state, write_pending_dispatch,
    write_snapshot_atomic,
};
use std::collections::BTreeSet;
use std::path::Path;

pub(crate) fn repo_ok(repo: &EffectiveRepo, action: &str, migrated: bool) -> UnitOutcome {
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

pub(crate) fn repo_err(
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
    current_budget: Option<&BudgetReport>,
    just_committed_artifacts: &mut BTreeSet<String>,
) -> Result<Option<String>, String> {
    let snaps = state_root.open_or_create_private_child("snapshots")?;
    let pending_name = format!("{unit_id}.pending.md");
    let delivered_name = format!("{unit_id}.delivered.md");
    let pending_text = read_snapshot_optional(&snaps, &pending_name)?
        .ok_or_else(|| "missing_pending_snapshot".to_string())?;
    if sha256_hex(pending_text.as_bytes()) != pending.target_sha256 {
        return Err("pending_snapshot_hash_mismatch".to_string());
    }
    write_snapshot_atomic(&snaps, &delivered_name, pending_text.as_bytes())?;
    state.delivered_sha256 = Some(pending.target_sha256.clone());
    if let Some(seq) = pending.resolves_unknown_seq
        && state.frozen_unknown.as_ref().is_some_and(|u| u.seq == seq)
    {
        state.frozen_unknown = None;
    }
    save_repo_state(state_root, repo_id, state)?;
    let confirmed_fp = record_piggybacked_breach_if_current(
        state_root,
        pending.covered_breach_fingerprint.as_deref(),
        current_budget,
    )?;
    record_pending_artifact_names(pending, just_committed_artifacts);
    remove_pending(state_root, unit_id)?;
    Ok(confirmed_fp)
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
        covered_breach_fingerprint: pending.covered_breach_fingerprint.clone(),
    });
    save_repo_state(state_root, repo_id, state)?;
    remove_pending(state_root, unit_id)?;
    Ok(())
}

pub(crate) fn phase0_recover_repo(
    state_root: &VerifiedDir,
    repo: &EffectiveRepo,
    state: &mut RepoSyncState,
    current_budget: Option<&BudgetReport>,
    just_committed_artifacts: &mut BTreeSet<String>,
) -> Result<Option<String>, String> {
    let Some(pending) = load_pending(state_root, &repo.unit_id)? else {
        return Ok(None);
    };
    match &pending.status {
        DispatchStatus::SentReceipt { .. } => commit_repo_sent_receipt(
            state_root,
            &repo.id,
            &repo.unit_id,
            state,
            &pending,
            current_budget,
            just_committed_artifacts,
        ),
        DispatchStatus::InFlight => {
            freeze_repo_unknown(state_root, &repo.id, &repo.unit_id, state, &pending)?;
            Ok(None)
        }
        DispatchStatus::Prepared | DispatchStatus::DefiniteFailed => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn create_repo_pending(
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
    budget_report: Option<&BudgetReport>,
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
            configured_global_targets: &[],
            budget_report,
            focus_repo_id: Some(&repo.id),
        },
    )?;
    save_repo_state(state_root, &repo.id, state).map_err(|e| ("state_write_failed", e))?;
    Ok(pd)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn adjudicate_repo_frozen_unknown(
    state_root: &VerifiedDir,
    state_dir: &Path,
    snaps: &VerifiedDir,
    repo: &EffectiveRepo,
    recipient: &str,
    unit_manual: bool,
    state: &mut RepoSyncState,
    unknown: &FrozenUnknownDelivery,
    existing_pending: Option<PendingDispatch>,
    current: &ObservedFile,
    delivered_text: &str,
    delivered_sha: &str,
    budget_report: Option<&BudgetReport>,
) -> UnitOutcome {
    if !unit_manual {
        if let Some(p) = existing_pending
            && matches!(
                p.status,
                DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
            )
            && p.resolves_unknown_seq == Some(unknown.seq)
            && p.target_sha256 != current.sha256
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
        return repo_err(
            repo,
            "frozen_unknown",
            "orca_send_outcome_unknown",
            format!("previous handoff {} outcome unknown", unknown.handoff_id),
            state.migrated_from_legacy,
        );
    }

    let is_calibration = current.sha256 == delivered_sha;
    if let Some(p) = existing_pending
        && matches!(
            p.status,
            DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
        )
        && p.resolves_unknown_seq == Some(unknown.seq)
        && p.target_sha256 == current.sha256
        && p.is_calibration == is_calibration
    {
        if let Err((code, msg)) =
            ensure_pending_snapshot_synced(snaps, &repo.unit_id, &current.sha256, &current.bytes)
        {
            return repo_err(repo, "error", code, msg, state.migrated_from_legacy);
        }
        let mut o = repo_ok(repo, "queued", state.migrated_from_legacy);
        o.handoff_id = Some(p.handoff_id);
        return o;
    }

    let (base_text, base_sha) = if is_calibration {
        let unk_text = match read_snapshot_optional(snaps, &unknown.unknown_snapshot_file) {
            Ok(Some(t)) => t,
            Ok(None) => {
                return repo_err(
                    repo,
                    "error",
                    "state_corrupt",
                    format!("missing unknown snapshot {}", unknown.unknown_snapshot_file),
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
        (unk_text, unknown.unknown_target_sha256.clone())
    } else {
        (delivered_text.to_string(), delivered_sha.to_string())
    };

    match create_repo_pending(
        state_root,
        state_dir,
        repo,
        recipient,
        state,
        &base_text,
        &base_sha,
        &current.text,
        &current.sha256,
        Some((unknown.handoff_id.as_str(), unknown.seq, is_calibration)),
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
