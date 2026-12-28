//! Receipt commit, Phase-0 recovery, `frozen_unknown` persistence, and acyclic
//! `budget-alert` pending handoff creation helpers.

use crate::budget_model::{BudgetReport, ZERO_FP_SHA, render_budget_alert_handoff_markdown};
use crate::config::EffectiveConfig;
use crate::hash::sha256_hex;
use crate::path_guard::{VerifiedDir, now_ms};
use crate::state_store::{
    BUDGET_ALERT_KIND, BUDGET_ALERT_UNIT_ID, BudgetAlertSyncState, DispatchStatus,
    FrozenUnknownDelivery, PendingDispatch, load_budget_state, load_pending, make_handoff_id,
    read_snapshot_optional, record_pending_artifact_names, remove_pending, save_budget_state,
    save_pending, write_json_atomic, write_snapshot_atomic,
};
use std::collections::BTreeSet;
use std::path::Path;

/// Records a piggybacked breach fingerprint ONLY when `current_budget.complete` is true
/// and its live `breach_fingerprint` exactly matches `covered_fp`. Zero exceptions.
pub fn record_piggybacked_breach_if_current(
    state_root: &VerifiedDir,
    covered_fp: Option<&str>,
    current_budget: Option<&BudgetReport>,
) -> Result<Option<String>, String> {
    let (Some(fp), Some(report)) = (covered_fp, current_budget) else {
        return Ok(None);
    };
    if !report.complete || report.breach_fingerprint.as_deref() != Some(fp) {
        return Ok(None);
    }
    let mut state = load_budget_state(state_root)?;
    if state.delivered_breach_fingerprint.as_deref() != Some(fp) {
        state.delivered_breach_fingerprint = Some(fp.to_string());
        save_budget_state(state_root, &state)?;
    }
    Ok(Some(fp.to_string()))
}

/// Commits a delivered `budget-alert` receipt after verifying snapshot SHA-256.
pub fn commit_budget_alert_sent_receipt(
    state_root: &VerifiedDir,
    pending: &PendingDispatch,
    current_budget: &BudgetReport,
    just_committed_artifacts: &mut BTreeSet<String>,
) -> Result<Option<String>, String> {
    let snaps = state_root.open_or_create_private_child("snapshots")?;
    let text = read_snapshot_optional(&snaps, "budget-alert.pending.md")?
        .ok_or_else(|| "pending_snapshot_hash_mismatch".to_string())?;
    if sha256_hex(text.as_bytes()) != pending.target_sha256 {
        return Err("pending_snapshot_hash_mismatch".to_string());
    }
    write_snapshot_atomic(&snaps, "budget-alert.delivered.md", text.as_bytes())?;

    let mut state = load_budget_state(state_root)?;
    let mut dirty = false;
    if let Some(seq) = pending.resolves_unknown_seq
        && state.frozen_unknown.as_ref().is_some_and(|u| u.seq == seq)
    {
        state.frozen_unknown = None;
        dirty = true;
    }

    let mut confirmed = None;
    if current_budget.complete {
        if pending.is_calibration
            && pending.covered_breach_fingerprint.is_none()
            && current_budget.breach_fingerprint.is_none()
        {
            if state.delivered_breach_fingerprint.is_some() {
                state.delivered_breach_fingerprint = None;
                dirty = true;
            }
        } else if let Some(ref fp) = pending.covered_breach_fingerprint
            && current_budget.breach_fingerprint.as_deref() == Some(fp.as_str())
        {
            if state.delivered_breach_fingerprint.as_deref() != Some(fp.as_str()) {
                state.delivered_breach_fingerprint = Some(fp.clone());
                dirty = true;
            }
            confirmed = Some(fp.clone());
        }
    }

    if dirty {
        save_budget_state(state_root, &state)?;
    }
    record_pending_artifact_names(pending, just_committed_artifacts);
    remove_pending(state_root, BUDGET_ALERT_UNIT_ID)?;
    Ok(confirmed)
}

/// Freezes an ambiguous/timed-out `budget-alert` delivery with forensic snapshot evidence.
pub fn freeze_budget_alert_unknown(
    state_root: &VerifiedDir,
    pending: &PendingDispatch,
) -> Result<(), String> {
    let snaps = state_root.open_or_create_private_child("snapshots")?;
    let unk_snap = format!("budget-alert.unknown-s{}.md", pending.seq);
    if let Some(text) = read_snapshot_optional(&snaps, "budget-alert.pending.md")? {
        write_snapshot_atomic(&snaps, &unk_snap, text.as_bytes())?;
    }
    let mut state = load_budget_state(state_root)?;
    state.frozen_unknown = Some(FrozenUnknownDelivery {
        handoff_id: pending.handoff_id.clone(),
        seq: pending.seq,
        base_sha256: pending.base_sha256.clone(),
        unknown_target_sha256: pending.target_sha256.clone(),
        diff_file: String::new(),
        handoff_file: pending.handoff_file.clone(),
        unknown_snapshot_file: unk_snap,
        created_at_ms: now_ms(),
        covered_breach_fingerprint: pending.covered_breach_fingerprint.clone(),
    });
    save_budget_state(state_root, &state)?;
    remove_pending(state_root, BUDGET_ALERT_UNIT_ID)?;
    Ok(())
}

/// Phase-0 recovery for `pending/budget-alert.json`.
pub fn phase0_recover_budget_alert(
    state_root: &VerifiedDir,
    current_budget: &BudgetReport,
    just_committed_artifacts: &mut BTreeSet<String>,
) -> Result<Option<String>, String> {
    let Some(pending) = load_pending(state_root, BUDGET_ALERT_UNIT_ID)? else {
        return Ok(None);
    };
    match &pending.status {
        DispatchStatus::SentReceipt { .. } => commit_budget_alert_sent_receipt(
            state_root,
            &pending,
            current_budget,
            just_committed_artifacts,
        ),
        DispatchStatus::InFlight => {
            freeze_budget_alert_unknown(state_root, &pending)?;
            Ok(None)
        }
        DispatchStatus::Prepared | DispatchStatus::DefiniteFailed => Ok(None),
    }
}

pub(super) fn pending_snap_ok(
    state_root: &VerifiedDir,
    expected_sha: &str,
) -> Result<bool, (&'static str, String)> {
    let snaps = state_root
        .open_or_create_private_child("snapshots")
        .map_err(|e| ("state_read_failed", e))?;
    read_snapshot_optional(&snaps, "budget-alert.pending.md")
        .map(|opt| opt.is_some_and(|t| sha256_hex(t.as_bytes()) == expected_sha))
        .map_err(|e| ("state_read_failed", e))
}

pub(super) fn create_budget_alert_pending(
    state_root: &VerifiedDir,
    state_dir: &Path,
    eff: &EffectiveConfig,
    report: &BudgetReport,
    state: &mut BudgetAlertSyncState,
    base_breach_fp: Option<&str>,
    supersedes: Option<(&str, u64, bool)>,
) -> Result<PendingDispatch, (&'static str, String)> {
    state.next_handoff_seq = state.next_handoff_seq.saturating_add(1);
    let seq = state.next_handoff_seq;
    let base_fp = base_breach_fp.unwrap_or(ZERO_FP_SHA);
    let cur_fp = report.breach_fingerprint.as_deref().unwrap_or(ZERO_FP_SHA);
    let handoff_id = make_handoff_id(BUDGET_ALERT_UNIT_ID, seq, base_fp, cur_fp);
    let budget_file = format!("budget-{handoff_id}.json");
    let handoff_file = format!("handoff-{handoff_id}.md");

    let budgets = state_root
        .open_or_create_private_child("budgets")
        .map_err(|e| ("state_write_failed", e))?;
    let snaps = state_root
        .open_or_create_private_child("snapshots")
        .map_err(|e| ("state_write_failed", e))?;
    let handoffs = state_root
        .open_or_create_private_child("handoffs")
        .map_err(|e| ("state_write_failed", e))?;

    write_json_atomic(&budgets, &budget_file, report).map_err(|e| ("state_write_failed", e))?;
    let body = render_budget_alert_handoff_markdown(
        &handoff_id,
        "rule-byte-budget",
        report,
        &state_dir
            .join("budgets")
            .join(&budget_file)
            .to_string_lossy(),
        supersedes.map(|(id, _, cal)| (id, cal)),
    );
    let target_sha = sha256_hex(body.as_bytes());
    write_snapshot_atomic(&snaps, "budget-alert.pending.md", body.as_bytes())
        .map_err(|e| ("state_write_failed", e))?;
    write_snapshot_atomic(&handoffs, &handoff_file, body.as_bytes())
        .map_err(|e| ("state_write_failed", e))?;

    let is_calibration = supersedes.is_some_and(|(_, _, cal)| cal);
    let subject = if is_calibration {
        "[agents-sync] 规则体积超限告警校准"
    } else {
        "[agents-sync] 规则体积超限告警"
    };
    let pd = PendingDispatch {
        unit_id: BUDGET_ALERT_UNIT_ID.into(),
        kind: BUDGET_ALERT_KIND.into(),
        recipient: eff.curator_recipient.clone(),
        subject: subject.into(),
        handoff_id,
        seq,
        base_sha256: base_fp.into(),
        target_sha256: target_sha,
        diff_file: String::new(),
        handoff_file,
        status: DispatchStatus::Prepared,
        attempt_count: 0,
        next_retry_after_ms: 0,
        resolves_unknown_seq: supersedes.map(|(_, s, _)| s),
        is_calibration,
        covered_breach_fingerprint: report.breach_fingerprint.clone(),
    };
    save_pending(state_root, &pd).map_err(|e| ("state_write_failed", e))?;
    save_budget_state(state_root, state).map_err(|e| ("state_write_failed", e))?;
    Ok(pd)
}
