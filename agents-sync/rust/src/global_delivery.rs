//! Legacy `"global"` receipt/freeze helpers and per-host `global-<id>` delivery recovery,
//! pending creation, and decoupled `frozen_unknown` adjudication.

#![cfg(unix)]

use crate::budget_model::BudgetReport;
use crate::budget_sync::record_piggybacked_breach_if_current;
use crate::config::{EffectiveGlobalTarget, UnitOutcome};
use crate::hash::sha256_hex;
use crate::path_guard::{ObservedFile, VerifiedDir, now_ms};
use crate::state_store::{
    DispatchStatus, FrozenUnknownDelivery, GlobalTargetSyncState, LegacyGlobalSyncState,
    PendingBuildParams, PendingDispatch, ensure_pending_snapshot_synced, load_pending,
    read_snapshot_optional, record_pending_artifact_names, remove_pending, save_global_state,
    save_global_target_state, write_pending_dispatch, write_snapshot_atomic,
};
use std::collections::BTreeSet;
use std::path::Path;

pub(crate) fn legacy_outcome_ok(action: &str) -> UnitOutcome {
    UnitOutcome {
        unit_id: "global".to_string(),
        kind: "global".to_string(),
        action: action.to_string(),
        ok: true,
        error_code: None,
        detail: None,
        migrated_from_legacy: false,
        handoff_id: None,
        message_id: None,
    }
}

pub(crate) fn legacy_outcome_err(
    action: &str,
    code: &str,
    detail: impl Into<String>,
) -> UnitOutcome {
    UnitOutcome {
        unit_id: "global".to_string(),
        kind: "global".to_string(),
        action: action.to_string(),
        ok: false,
        error_code: Some(code.to_string()),
        detail: Some(detail.into()),
        migrated_from_legacy: false,
        handoff_id: None,
        message_id: None,
    }
}

pub(crate) fn target_ok(target: &EffectiveGlobalTarget, action: &str) -> UnitOutcome {
    UnitOutcome {
        unit_id: target.unit_id.clone(),
        kind: "global_target".to_string(),
        action: action.to_string(),
        ok: true,
        error_code: None,
        detail: None,
        migrated_from_legacy: false,
        handoff_id: None,
        message_id: None,
    }
}

pub(crate) fn target_err(
    target: &EffectiveGlobalTarget,
    action: &str,
    code: &str,
    detail: impl Into<String>,
) -> UnitOutcome {
    UnitOutcome {
        unit_id: target.unit_id.clone(),
        kind: "global_target".to_string(),
        action: action.to_string(),
        ok: false,
        error_code: Some(code.to_string()),
        detail: Some(detail.into()),
        migrated_from_legacy: false,
        handoff_id: None,
        message_id: None,
    }
}

pub fn commit_global_sent_receipt(
    state_root: &VerifiedDir,
    state: &mut LegacyGlobalSyncState,
    pending: &PendingDispatch,
    just_committed_artifacts: &mut BTreeSet<String>,
) -> Result<(), String> {
    let snaps = state_root.open_or_create_private_child("snapshots")?;
    let pending_text = read_snapshot_optional(&snaps, "global.pending.md")?
        .ok_or_else(|| "legacy_snapshot_invalid".to_string())?;
    if sha256_hex(pending_text.as_bytes()) != pending.target_sha256 {
        return Err("legacy_snapshot_invalid".to_string());
    }
    write_snapshot_atomic(&snaps, "global.delivered.md", pending_text.as_bytes())?;
    state.delivered_sha256 = Some(pending.target_sha256.clone());
    if let Some(seq) = pending.resolves_unknown_seq
        && state.frozen_unknown.as_ref().is_some_and(|u| u.seq == seq)
    {
        state.frozen_unknown = None;
    }
    save_global_state(state_root, state)?;
    record_pending_artifact_names(pending, just_committed_artifacts);
    remove_pending(state_root, "global")?;
    Ok(())
}

pub fn freeze_global_unknown(
    state_root: &VerifiedDir,
    state: &mut LegacyGlobalSyncState,
    pending: &PendingDispatch,
) -> Result<(), String> {
    let snaps = state_root.open_or_create_private_child("snapshots")?;
    let unk_snap = format!("global.unknown-s{}.md", pending.seq);
    if let Some(pending_text) = read_snapshot_optional(&snaps, "global.pending.md")? {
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
    save_global_state(state_root, state)?;
    remove_pending(state_root, "global")?;
    Ok(())
}

pub fn commit_global_target_sent_receipt(
    state_root: &VerifiedDir,
    target_id: &str,
    unit_id: &str,
    state: &mut GlobalTargetSyncState,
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
    save_global_target_state(state_root, target_id, state)?;
    let confirmed_fp = record_piggybacked_breach_if_current(
        state_root,
        pending.covered_breach_fingerprint.as_deref(),
        current_budget,
    )?;
    record_pending_artifact_names(pending, just_committed_artifacts);
    remove_pending(state_root, unit_id)?;
    Ok(confirmed_fp)
}

pub fn freeze_global_target_unknown(
    state_root: &VerifiedDir,
    target_id: &str,
    unit_id: &str,
    state: &mut GlobalTargetSyncState,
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
    save_global_target_state(state_root, target_id, state)?;
    remove_pending(state_root, unit_id)?;
    Ok(())
}

pub(crate) fn phase0_recover_global_target(
    state_root: &VerifiedDir,
    target: &EffectiveGlobalTarget,
    state: &mut GlobalTargetSyncState,
    current_budget: Option<&BudgetReport>,
    just_committed_artifacts: &mut BTreeSet<String>,
) -> Result<Option<String>, String> {
    let Some(pending) = load_pending(state_root, &target.unit_id)? else {
        return Ok(None);
    };
    match &pending.status {
        DispatchStatus::SentReceipt { .. } => commit_global_target_sent_receipt(
            state_root,
            &target.id,
            &target.unit_id,
            state,
            &pending,
            current_budget,
            just_committed_artifacts,
        ),
        DispatchStatus::InFlight => {
            freeze_global_target_unknown(state_root, &target.id, &target.unit_id, state, &pending)?;
            Ok(None)
        }
        DispatchStatus::Prepared | DispatchStatus::DefiniteFailed => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn create_global_target_pending(
    state_root: &VerifiedDir,
    state_dir: &Path,
    target: &EffectiveGlobalTarget,
    all_global_targets: &[EffectiveGlobalTarget],
    recipient: &str,
    state: &mut GlobalTargetSyncState,
    base_text: &str,
    base_sha: &str,
    target_text: &str,
    target_sha: &str,
    supersedes: Option<(&str, u64, bool)>,
    budget_report: Option<&BudgetReport>,
) -> Result<PendingDispatch, (&'static str, String)> {
    state.next_handoff_seq = state.next_handoff_seq.saturating_add(1);
    let old_label = format!("{}/{} (base)", target.host_label, leaf_name(&target.path));
    let new_label = format!("{}/{} (target)", target.host_label, leaf_name(&target.path));
    let source = target.path.to_string_lossy().to_string();
    let subject = format!("{} [{}]", target.subject, target.host_label);
    let configured_list: Vec<(String, String)> = all_global_targets
        .iter()
        .map(|t| (t.host_label.clone(), t.path.to_string_lossy().to_string()))
        .collect();
    let pd = write_pending_dispatch(
        state_root,
        state_dir,
        &PendingBuildParams {
            unit_id: &target.unit_id,
            kind: "global_target",
            project: &target.project,
            source_label: &source,
            recipient,
            subject: &subject,
            old_label: &old_label,
            new_label: &new_label,
            base_text,
            base_sha,
            target_text,
            target_sha,
            seq: state.next_handoff_seq,
            supersedes,
            configured_global_targets: &configured_list,
            budget_report,
            focus_repo_id: None,
        },
    )?;
    save_global_target_state(state_root, &target.id, state)
        .map_err(|e| ("state_write_failed", e))?;
    Ok(pd)
}

fn leaf_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("AGENTS.md")
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn adjudicate_global_target_frozen_unknown(
    state_root: &VerifiedDir,
    state_dir: &Path,
    snaps: &VerifiedDir,
    target: &EffectiveGlobalTarget,
    all_global_targets: &[EffectiveGlobalTarget],
    recipient: &str,
    unit_manual: bool,
    state: &mut GlobalTargetSyncState,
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
            && let Err(e) = remove_pending(state_root, &target.unit_id)
        {
            return target_err(target, "error", "state_write_failed", e);
        }
        return target_err(
            target,
            "frozen_unknown",
            "orca_send_outcome_unknown",
            format!("previous handoff {} outcome unknown", unknown.handoff_id),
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
            ensure_pending_snapshot_synced(snaps, &target.unit_id, &current.sha256, &current.bytes)
        {
            return target_err(target, "error", code, msg);
        }
        let mut o = target_ok(target, "queued");
        o.handoff_id = Some(p.handoff_id);
        return o;
    }

    let (base_text, base_sha) = if is_calibration {
        let unk_text = match read_snapshot_optional(snaps, &unknown.unknown_snapshot_file) {
            Ok(Some(t)) => t,
            Ok(None) => {
                return target_err(
                    target,
                    "error",
                    "state_corrupt",
                    format!("missing unknown snapshot {}", unknown.unknown_snapshot_file),
                );
            }
            Err(e) => return target_err(target, "error", "state_read_failed", e),
        };
        (unk_text, unknown.unknown_target_sha256.clone())
    } else {
        (delivered_text.to_string(), delivered_sha.to_string())
    };

    match create_global_target_pending(
        state_root,
        state_dir,
        target,
        all_global_targets,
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
            let mut o = target_ok(target, "queued");
            o.handoff_id = Some(pd.handoff_id);
            o
        }
        Err((c, d)) => target_err(target, "error", c, d),
    }
}
