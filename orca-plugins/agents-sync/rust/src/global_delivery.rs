//! Global group delivery recovery (`SentReceipt`/`InFlight`) and decoupled
//! `pending`/`frozen_unknown` adjudication.

#![cfg(unix)]

use crate::config::{EffectiveGlobalGroup, UnitOutcome};
use crate::path_guard::{VerifiedDir, now_ms};
use crate::state_store::{
    DispatchStatus, FrozenUnknownDelivery, GlobalSyncState, PendingBuildParams, PendingDispatch,
    load_pending, read_snapshot_optional, remove_pending, save_global_state,
    write_pending_dispatch, write_snapshot_atomic,
};
use std::path::Path;

pub(crate) fn outcome_ok(action: &str) -> UnitOutcome {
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

pub(crate) fn outcome_err(action: &str, code: &str, detail: impl Into<String>) -> UnitOutcome {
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

pub fn commit_global_sent_receipt(
    state_root: &VerifiedDir,
    state: &mut GlobalSyncState,
    pending: &PendingDispatch,
) -> Result<(), String> {
    let snaps = state_root.open_or_create_private_child("snapshots")?;
    let pending_text = read_snapshot_optional(&snaps, "global.pending.md")?
        .ok_or_else(|| "missing_pending_snapshot".to_string())?;
    write_snapshot_atomic(&snaps, "global.delivered.md", pending_text.as_bytes())?;
    state.delivered_sha256 = Some(pending.target_sha256.clone());
    if let Some(seq) = pending.resolves_unknown_seq
        && state.frozen_unknown.as_ref().is_some_and(|u| u.seq == seq)
    {
        state.frozen_unknown = None;
    }
    save_global_state(state_root, state)?;
    remove_pending(state_root, "global")?;
    Ok(())
}

pub fn freeze_global_unknown(
    state_root: &VerifiedDir,
    state: &mut GlobalSyncState,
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
    });
    save_global_state(state_root, state)?;
    remove_pending(state_root, "global")?;
    Ok(())
}

pub(crate) fn phase0_recover_delivery(
    state_root: &VerifiedDir,
    state: &mut GlobalSyncState,
) -> Result<(), String> {
    let Some(pending) = load_pending(state_root, "global")? else {
        return Ok(());
    };
    match &pending.status {
        DispatchStatus::SentReceipt { .. } => {
            commit_global_sent_receipt(state_root, state, &pending)
        }
        DispatchStatus::InFlight => freeze_global_unknown(state_root, state, &pending),
        DispatchStatus::Prepared | DispatchStatus::DefiniteFailed => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn adjudicate_global_pending(
    state_root: &VerifiedDir,
    state_dir: &Path,
    group: &EffectiveGlobalGroup,
    recipient: &str,
    unit_manual: bool,
    state: &mut GlobalSyncState,
    desired_text: &str,
    desired_sha: &str,
) -> Result<UnitOutcome, (&'static str, String)> {
    let snaps = state_root
        .open_or_create_private_child("snapshots")
        .map_err(|e| ("state_write_failed", e))?;
    let delivered_sha = state.delivered_sha256.clone().unwrap_or_default();
    let existing = load_pending(state_root, "global").map_err(|e| ("state_read_failed", e))?;

    if let Some(unknown) = state.frozen_unknown.clone() {
        if !unit_manual {
            if let Some(p) = existing
                && matches!(
                    p.status,
                    DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
                )
                && p.resolves_unknown_seq == Some(unknown.seq)
                && p.target_sha256 != desired_sha
            {
                remove_pending(state_root, "global").map_err(|e| ("state_write_failed", e))?;
            }
            return Ok(outcome_err(
                "frozen_unknown",
                "orca_send_outcome_unknown",
                format!("previous handoff {} outcome unknown", unknown.handoff_id),
            ));
        }
        let is_calibration = desired_sha == delivered_sha;
        if let Some(p) = existing
            && matches!(
                p.status,
                DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
            )
            && p.resolves_unknown_seq == Some(unknown.seq)
            && p.target_sha256 == desired_sha
            && p.is_calibration == is_calibration
        {
            let mut o = outcome_ok("queued");
            o.handoff_id = Some(p.handoff_id);
            return Ok(o);
        }
        let (base_text, base_sha) = if is_calibration {
            let unk_text = read_snapshot_optional(&snaps, &unknown.unknown_snapshot_file)
                .map_err(|e| ("state_read_failed", e))?
                .ok_or((
                    "state_corrupt",
                    format!("missing unknown snapshot {}", unknown.unknown_snapshot_file),
                ))?;
            (unk_text, unknown.unknown_target_sha256.clone())
        } else {
            let deliv = read_snapshot_optional(&snaps, "global.delivered.md")
                .map_err(|e| ("state_read_failed", e))?
                .ok_or(("state_corrupt", "missing global.delivered.md".to_string()))?;
            (deliv, delivered_sha)
        };
        let pd = create_global_pending(
            state_root,
            state_dir,
            group,
            recipient,
            state,
            &base_text,
            &base_sha,
            desired_text,
            desired_sha,
            Some((unknown.handoff_id.as_str(), unknown.seq, is_calibration)),
        )?;
        let mut o = outcome_ok("queued");
        o.handoff_id = Some(pd.handoff_id);
        return Ok(o);
    }

    if desired_sha == delivered_sha {
        if let Some(p) = existing
            && matches!(
                p.status,
                DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
            )
        {
            remove_pending(state_root, "global").map_err(|e| ("state_write_failed", e))?;
            return Ok(outcome_ok("reverted_cancelled"));
        }
        return Ok(outcome_ok("unchanged"));
    }

    if let Some(p) = existing
        && p.target_sha256 == desired_sha
    {
        let mut o = outcome_ok("queued");
        o.handoff_id = Some(p.handoff_id);
        return Ok(o);
    }

    let deliv_text = read_snapshot_optional(&snaps, "global.delivered.md")
        .map_err(|e| ("state_read_failed", e))?
        .ok_or(("state_corrupt", "missing global.delivered.md".to_string()))?;
    let pd = create_global_pending(
        state_root,
        state_dir,
        group,
        recipient,
        state,
        &deliv_text,
        &delivered_sha,
        desired_text,
        desired_sha,
        None,
    )?;
    let mut o = outcome_ok("queued");
    o.handoff_id = Some(pd.handoff_id);
    Ok(o)
}

#[allow(clippy::too_many_arguments)]
fn create_global_pending(
    state_root: &VerifiedDir,
    state_dir: &Path,
    group: &EffectiveGlobalGroup,
    recipient: &str,
    state: &mut GlobalSyncState,
    base_text: &str,
    base_sha: &str,
    target_text: &str,
    target_sha: &str,
    supersedes: Option<(&str, u64, bool)>,
) -> Result<PendingDispatch, (&'static str, String)> {
    state.next_handoff_seq = state.next_handoff_seq.saturating_add(1);
    let pd = write_pending_dispatch(
        state_root,
        state_dir,
        &PendingBuildParams {
            unit_id: "global",
            kind: "global",
            project: &group.project,
            source_label: "global-rules-group",
            recipient,
            subject: &group.subject,
            old_label: "global/AGENTS.md (base)",
            new_label: "global/AGENTS.md (target)",
            base_text,
            base_sha,
            target_text,
            target_sha,
            seq: state.next_handoff_seq,
            supersedes,
        },
    )?;
    save_global_state(state_root, state).map_err(|e| ("state_write_failed", e))?;
    Ok(pd)
}
