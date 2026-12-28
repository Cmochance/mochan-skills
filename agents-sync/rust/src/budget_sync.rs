//! Locked budget-alert reconciliation, deduplication/freeze state machine,
//! piggybacked breach receipt confirmation, and pure read-only budget report loader.

#![cfg(unix)]

#[path = "budget_sync_receipt.rs"]
mod receipt;

pub use receipt::{
    commit_budget_alert_sent_receipt, freeze_budget_alert_unknown, phase0_recover_budget_alert,
    record_piggybacked_breach_if_current,
};

use crate::budget_collect::collect_budget_report;
use crate::budget_model::BudgetReport;
use crate::cli_paths::{CliPathOverrides, resolve_cli_paths};
use crate::config::{EffectiveConfig, ProbeRequest, UnitOutcome, load_effective_config_readonly};
use crate::path_guard::VerifiedDir;
use crate::state_store::{
    BUDGET_ALERT_KIND, BUDGET_ALERT_UNIT_ID, DispatchStatus, PendingDispatch, RETRY_BACKOFF_MS,
    load_budget_state, load_global_target_state_optional, load_pending, load_repo_state,
    remove_pending, save_budget_state,
};
use receipt::{create_budget_alert_pending, pending_snap_ok};
use std::collections::BTreeSet;
use std::path::Path;

fn make_outcome(
    action: &str,
    ok: bool,
    code: Option<&str>,
    detail: Option<String>,
    hid: Option<String>,
) -> UnitOutcome {
    UnitOutcome {
        unit_id: BUDGET_ALERT_UNIT_ID.to_string(),
        kind: BUDGET_ALERT_KIND.to_string(),
        action: action.to_string(),
        ok,
        error_code: code.map(str::to_string),
        detail,
        migrated_from_legacy: false,
        handoff_id: hid,
        message_id: None,
    }
}

pub(crate) fn budget_alert_err(action: &str, code: &str, detail: impl Into<String>) -> UnitOutcome {
    make_outcome(action, false, Some(code), Some(detail.into()), None)
}

fn incomplete_err(report: &BudgetReport) -> (&'static str, String) {
    let first = report
        .diagnostics
        .first()
        .map(|d| format!("{} ({})", d.code, d.path))
        .unwrap_or_else(|| "unknown_diagnostic".into());
    (
        "budget_sample_incomplete",
        format!(
            "budget sampling incomplete ({} diagnostic(s); first: {first})",
            report.diagnostics.len()
        ),
    )
}

fn is_breach_covered_by_sync_units(
    state_root: &VerifiedDir,
    eff: &EffectiveConfig,
    outcomes: &[UnitOutcome],
    excluded: &BTreeSet<&str>,
    unit_manual: bool,
    fp: &str,
) -> Result<bool, (&'static str, String)> {
    for u in outcomes
        .iter()
        .filter(|u| u.action == "queued" && u.unit_id != BUDGET_ALERT_UNIT_ID)
    {
        let Some(pd) =
            load_pending(state_root, &u.unit_id).map_err(|e| ("state_read_failed", e))?
        else {
            continue;
        };
        if pd.covered_breach_fingerprint.as_deref() != Some(fp) {
            continue;
        }
        let alive = if unit_manual {
            !excluded.contains(u.unit_id.as_str())
                && matches!(
                    pd.status,
                    DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
                )
        } else {
            (!excluded.contains(u.unit_id.as_str()) && pd.status == DispatchStatus::Prepared)
                || (pd.status == DispatchStatus::DefiniteFailed
                    && (pd.attempt_count as usize) <= RETRY_BACKOFF_MS.len())
        };
        if alive {
            return Ok(true);
        }
    }
    if !unit_manual {
        if eff.global_enabled {
            for t in &eff.global_targets {
                let st = load_global_target_state_optional(state_root, &t.id)
                    .map_err(|e| ("state_read_failed", e))?;
                if st
                    .and_then(|s| s.frozen_unknown)
                    .and_then(|u| u.covered_breach_fingerprint)
                    .as_deref()
                    == Some(fp)
                {
                    return Ok(true);
                }
            }
        }
        for r in eff.repos.iter().filter(|r| r.enabled) {
            let st = load_repo_state(state_root, &r.id).map_err(|e| ("state_read_failed", e))?;
            if st
                .frozen_unknown
                .and_then(|u| u.covered_breach_fingerprint)
                .as_deref()
                == Some(fp)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn clear_stale_pending(
    state_root: &VerifiedDir,
    existing: Option<&PendingDispatch>,
) -> Result<(), (&'static str, String)> {
    if existing.is_some_and(|p| {
        matches!(
            p.status,
            DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
        )
    }) {
        remove_pending(state_root, BUDGET_ALERT_UNIT_ID).map_err(|e| ("state_write_failed", e))?;
    }
    Ok(())
}

/// Six-step priority reconciliation for independent `budget-alert` handoffs.
#[allow(clippy::too_many_arguments)]
pub fn reconcile_budget_alert(
    state_root: &VerifiedDir,
    state_dir: &Path,
    eff: &EffectiveConfig,
    report: &BudgetReport,
    outcomes: &[UnitOutcome],
    excluded_set: &BTreeSet<&str>,
    unit_manual: bool,
    effective_manual_covered: &BTreeSet<String>,
) -> Result<Option<UnitOutcome>, (&'static str, String)> {
    let mut state = load_budget_state(state_root).map_err(|e| ("state_read_failed", e))?;
    let existing =
        load_pending(state_root, BUDGET_ALERT_UNIT_ID).map_err(|e| ("state_read_failed", e))?;

    // Step 1: Own `frozen_unknown` has highest priority.
    if let Some(unk) = state.frozen_unknown.clone() {
        if !unit_manual {
            if let Some(ref p) = existing
                && matches!(
                    p.status,
                    DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
                )
                && p.resolves_unknown_seq == Some(unk.seq)
                && report.complete
                && (p.covered_breach_fingerprint != report.breach_fingerprint
                    || p.is_calibration != report.breach_fingerprint.is_none())
            {
                remove_pending(state_root, BUDGET_ALERT_UNIT_ID)
                    .map_err(|e| ("state_write_failed", e))?;
            }
            return Ok(Some(budget_alert_err(
                "frozen_unknown",
                "orca_send_outcome_unknown",
                format!(
                    "previous budget-alert handoff {} outcome unknown",
                    unk.handoff_id
                ),
            )));
        }
        if !report.complete {
            return Err(incomplete_err(report));
        }
        let is_cal = report.breach_fingerprint.is_none();
        if let Some(ref p) = existing
            && matches!(
                p.status,
                DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
            )
            && p.resolves_unknown_seq == Some(unk.seq)
            && p.is_calibration == is_cal
            && p.covered_breach_fingerprint == report.breach_fingerprint
            && pending_snap_ok(state_root, &p.target_sha256)?
        {
            return Ok(Some(make_outcome(
                "queued",
                true,
                None,
                None,
                Some(p.handoff_id.clone()),
            )));
        }
        let base_fp = if is_cal {
            unk.covered_breach_fingerprint.clone()
        } else {
            state.delivered_breach_fingerprint.clone()
        };
        let pd = create_budget_alert_pending(
            state_root,
            state_dir,
            eff,
            report,
            &mut state,
            base_fp.as_deref(),
            Some((&unk.handoff_id, unk.seq, is_cal)),
        )?;
        return Ok(Some(make_outcome(
            "queued",
            true,
            None,
            None,
            Some(pd.handoff_id),
        )));
    }

    // Step 2: Incomplete sampling leaves state & pending untouched.
    if !report.complete {
        return Err(incomplete_err(report));
    }

    // Step 3: Pause if any sync unit hit state I/O, recovery, or corruption errors.
    if outcomes.iter().any(|u| {
        matches!(
            u.error_code.as_deref(),
            Some(
                "state_read_failed"
                    | "state_write_failed"
                    | "state_recovery_failed"
                    | "state_corrupt"
            )
        )
    }) {
        return Ok(None);
    }

    // Step 4: Complete & zero breaches.
    let Some(ref fp) = report.breach_fingerprint else {
        let had_pending = existing.as_ref().is_some_and(|p| {
            matches!(
                p.status,
                DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
            )
        });
        if had_pending {
            remove_pending(state_root, BUDGET_ALERT_UNIT_ID)
                .map_err(|e| ("state_write_failed", e))?;
        }
        if state.delivered_breach_fingerprint.is_some() {
            state.delivered_breach_fingerprint = None;
            save_budget_state(state_root, &state).map_err(|e| ("state_write_failed", e))?;
        }
        return Ok(had_pending.then(|| make_outcome("reverted_cancelled", true, None, None, None)));
    };

    // Step 5: Sync-unit coverage check.
    if is_breach_covered_by_sync_units(state_root, eff, outcomes, excluded_set, unit_manual, fp)? {
        clear_stale_pending(state_root, existing.as_ref())?;
        return Ok(None);
    }

    // Step 6: Deduplication, manual batch single-shot rate limit, and enqueue/reuse.
    let allow_manual_force = unit_manual && !effective_manual_covered.contains(fp.as_str());
    if !allow_manual_force && state.delivered_breach_fingerprint.as_deref() == Some(fp.as_str()) {
        clear_stale_pending(state_root, existing.as_ref())?;
        return Ok(None);
    }
    if let Some(ref p) = existing
        && matches!(
            p.status,
            DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
        )
        && p.resolves_unknown_seq.is_none()
        && !p.is_calibration
        && p.covered_breach_fingerprint.as_deref() == Some(fp.as_str())
        && pending_snap_ok(state_root, &p.target_sha256)?
    {
        return Ok(Some(make_outcome(
            "queued",
            true,
            None,
            None,
            Some(p.handoff_id.clone()),
        )));
    }

    let base_fp = state.delivered_breach_fingerprint.clone();
    let pd = create_budget_alert_pending(
        state_root,
        state_dir,
        eff,
        report,
        &mut state,
        base_fp.as_deref(),
        None,
    )?;
    Ok(Some(make_outcome(
        "queued",
        true,
        None,
        None,
        Some(pd.handoff_id),
    )))
}

/// Pure read-only budget collector invoked by `agents-sync-probe budget`.
pub fn collect_readonly_budget(
    overrides: &CliPathOverrides,
) -> Result<BudgetReport, (&'static str, String)> {
    let resolved = resolve_cli_paths(overrides)?;
    let req = ProbeRequest {
        state_dir: resolved.state_dir.to_string_lossy().to_string(),
        config_path: resolved.config_path.to_string_lossy().to_string(),
        explicit_config_path: resolved.explicit_config_path,
        home_dir: resolved.home_dir.to_string_lossy().to_string(),
        orca_bin: String::new(),
        curator_recipient: String::new(),
        enabled: true,
        max_dispatches_per_run: 1,
        exclude_unit_ids: Vec::new(),
        manual_covered_fingerprints: Vec::new(),
    };
    let (eff, _, _) =
        load_effective_config_readonly(&req, None, &resolved.home_dir, &resolved.state_dir)?;
    Ok(collect_budget_report(&resolved.home_dir, &eff))
}
