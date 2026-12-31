//! Per-host global rule tracking (`globals/<id>.json`) and lossless one-time migration
//! from legacy `global_state.json` / `pending/global.json`.
//!
//! Never writes back to any host global rule file.

#![cfg(unix)]

pub use crate::global_delivery::{
    commit_global_sent_receipt, commit_global_target_sent_receipt, freeze_global_target_unknown,
    freeze_global_unknown,
};

use crate::budget_model::BudgetReport;
use crate::config::{EffectiveConfig, EffectiveGlobalTarget, UnitOutcome};
use crate::global_delivery::{
    adjudicate_global_target_frozen_unknown, create_global_target_pending, legacy_outcome_err,
    legacy_outcome_ok, phase0_recover_global_target, target_err, target_ok,
};
use crate::hash::sha256_hex;
use crate::path_guard::{LeafObservation, MAX_RULE_FILE_BYTES, VerifiedDir, observe_utf8_leaf};
use crate::state_store::{
    DispatchStatus, GlobalTargetSyncState, ensure_pending_snapshot_synced,
    load_global_state_optional, load_global_target_state, load_global_target_state_optional,
    load_pending, read_snapshot_optional, remove_pending, save_global_state,
    save_global_target_state, write_snapshot_atomic,
};
use std::collections::BTreeSet;
use std::path::Path;

pub enum LegacyGlobalMigrationOutcome {
    ReadyForPerHost,
    LegacyPendingActive {
        outcome: Option<UnitOutcome>,
        dispatch_legacy_global: bool,
    },
    Blocked(UnitOutcome),
}

/// Safely reconciles or migrates legacy `global_state.json` / `pending/global.json` under `StateLock`.
///
/// Guarantees:
/// - `SentReceipt` verifies `global.pending.md` hash before committing `global.delivered.md`.
/// - `InFlight` freezes to `global.unknown-s<seq>.md` and blocks migration.
/// - `Prepared` / `DefiniteFailed` `pending/global.json` is NEVER deleted or reset and pauses
///   splitting regardless of `global_enabled` / `targets` until drained as a single legacy unit.
/// - `frozen_unknown` or `intent` blocks migration while preserving all forensic evidence.
/// - Missing or hash-mismatched `global.delivered.md` fails closed with `legacy_snapshot_invalid`.
/// - Idempotently splits baseline only to currently existing valid host files, then sets
///   `migrated_to_per_host = true` so future newly created hosts seed from their own content.
pub fn reconcile_or_migrate_legacy_global(
    state_root: &VerifiedDir,
    eff: &EffectiveConfig,
    just_committed_artifacts: &mut BTreeSet<String>,
) -> LegacyGlobalMigrationOutcome {
    let legacy_opt = match load_global_state_optional(state_root) {
        Ok(o) => o,
        Err(e) => {
            return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
                "error",
                "state_read_failed",
                e,
            ));
        }
    };
    let pending_opt = match load_pending(state_root, "global") {
        Ok(o) => o,
        Err(e) => {
            return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
                "error",
                "state_read_failed",
                e,
            ));
        }
    };

    if pending_opt.is_none()
        && match &legacy_opt {
            None => true,
            Some(l) => l.migrated_to_per_host,
        }
    {
        return LegacyGlobalMigrationOutcome::ReadyForPerHost;
    }

    let mut legacy = legacy_opt.unwrap_or_default();

    // Step 2: Recover deterministic SentReceipt / InFlight on legacy pending/global.json.
    let mut active_pending = None;
    if let Some(pending) = pending_opt {
        match &pending.status {
            DispatchStatus::SentReceipt { .. } => {
                if let Err(e) = commit_global_sent_receipt(
                    state_root,
                    &mut legacy,
                    &pending,
                    just_committed_artifacts,
                ) {
                    let code = if e == "legacy_snapshot_invalid" {
                        "legacy_snapshot_invalid"
                    } else {
                        "state_recovery_failed"
                    };
                    return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
                        "error", code, e,
                    ));
                }
            }
            DispatchStatus::InFlight => {
                if let Err(e) = freeze_global_unknown(state_root, &mut legacy, &pending) {
                    return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
                        "error",
                        "state_recovery_failed",
                        e,
                    ));
                }
            }
            DispatchStatus::Prepared | DispatchStatus::DefiniteFailed => {
                active_pending = Some(pending);
            }
        }
    }

    // Step 3a: Protect unresolved frozen_unknown or unfinished MirrorIntent (preserve all evidence).
    if legacy.frozen_unknown.is_some() || legacy.intent.is_some() {
        let reason = match (&legacy.frozen_unknown, &legacy.intent) {
            (Some(u), _) => format!(
                "legacy global_state.json has unresolved frozen_unknown ({}); verify delivery and clear before per-host migration",
                u.handoff_id
            ),
            (None, Some(_)) => {
                "legacy global_state.json has unfinished MirrorIntent; reconcile host files and clear intent before per-host migration"
                    .to_string()
            }
            (None, None) => unreachable!(),
        };
        return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
            "legacy_migration_blocked",
            "legacy_global_state_blocked",
            reason,
        ));
    }

    // Step 3b: Protect active Prepared / DefiniteFailed pending/global.json!
    // Never delete, never reset attempt_count / next_retry_after_ms, pause split into per-host.
    if let Some(pd) = active_pending {
        if eff.global_enabled && !eff.global_targets.is_empty() {
            let mut out = legacy_outcome_ok("queued");
            out.handoff_id = Some(pd.handoff_id);
            return LegacyGlobalMigrationOutcome::LegacyPendingActive {
                outcome: Some(out),
                dispatch_legacy_global: true,
            };
        }
        return LegacyGlobalMigrationOutcome::LegacyPendingActive {
            outcome: None,
            dispatch_legacy_global: false,
        };
    }

    // If global_group is currently disabled (or has no targets configured), defer splitting without
    // losing legacy baseline until global_group is enabled with targets.
    if !eff.global_enabled || eff.global_targets.is_empty() {
        return LegacyGlobalMigrationOutcome::ReadyForPerHost;
    }

    // Step 4: No pending, no frozen_unknown, no intent -> verify snapshot & split idempotently.
    if let Some(ref legacy_sha) = legacy.delivered_sha256 {
        let snaps = match state_root.open_or_create_private_child("snapshots") {
            Ok(d) => d,
            Err(e) => {
                return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
                    "error",
                    "state_read_failed",
                    e,
                ));
            }
        };
        let delivered_text = match read_snapshot_optional(&snaps, "global.delivered.md") {
            Ok(Some(t)) if sha256_hex(t.as_bytes()) == *legacy_sha => t,
            Ok(_) => {
                return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
                    "error",
                    "legacy_snapshot_invalid",
                    "legacy snapshots/global.delivered.md missing or SHA-256 mismatch",
                ));
            }
            Err(e) => {
                return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
                    "error",
                    "legacy_snapshot_invalid",
                    e,
                ));
            }
        };

        for target in &eff.global_targets {
            match observe_utf8_leaf(&target.path, MAX_RULE_FILE_BYTES) {
                LeafObservation::Valid(_) => {}
                LeafObservation::Missing { .. } => continue,
                LeafObservation::Rejected(code) => {
                    return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
                        "error",
                        code,
                        format!(
                            "legacy migration blocked by rejected target {}: {code}",
                            target.path.display()
                        ),
                    ));
                }
            }
            let already = match load_global_target_state_optional(state_root, &target.id) {
                Ok(v) => v,
                Err(e) => {
                    return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
                        "error",
                        "state_read_failed",
                        e,
                    ));
                }
            };
            if already.is_some() {
                continue;
            }
            let snap_name = format!("{}.delivered.md", target.unit_id);
            if let Err(e) = write_snapshot_atomic(&snaps, &snap_name, delivered_text.as_bytes()) {
                return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
                    "error",
                    "state_write_failed",
                    e,
                ));
            }
            let per_host = GlobalTargetSyncState {
                delivered_sha256: Some(legacy_sha.clone()),
                local_desired_sha256: Some(legacy_sha.clone()),
                next_handoff_seq: 0,
                frozen_unknown: None,
            };
            if let Err(e) = save_global_target_state(state_root, &target.id, &per_host) {
                return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
                    "error",
                    "state_write_failed",
                    e,
                ));
            }
        }
    }

    legacy.migrated_to_per_host = true;
    legacy.delivered_sha256 = None;
    if let Err(e) = save_global_state(state_root, &legacy) {
        return LegacyGlobalMigrationOutcome::Blocked(legacy_outcome_err(
            "error",
            "state_write_failed",
            e,
        ));
    }

    LegacyGlobalMigrationOutcome::ReadyForPerHost
}

/// Reconciles a single global rule host file without writing to the target file.
///
/// Order: Phase 0 delivery recovery FIRST, then `observe_utf8_leaf` on target path.
#[allow(clippy::too_many_arguments)]
pub fn reconcile_global_target(
    state_root: &VerifiedDir,
    state_dir: &Path,
    target: &EffectiveGlobalTarget,
    all_global_targets: &[EffectiveGlobalTarget],
    recipient: &str,
    unit_manual: bool,
    budget_report: Option<&BudgetReport>,
    just_committed_artifacts: &mut BTreeSet<String>,
) -> (UnitOutcome, Option<String>) {
    if let Err(e) = crate::writeback::complete_writeback_intent(state_root, &target.unit_id) {
        return (
            target_err(target, "error", "state_recovery_failed", e),
            None,
        );
    }
    let mut state = match load_global_target_state(state_root, &target.id) {
        Ok(s) => s,
        Err(e) => return (target_err(target, "error", "state_read_failed", e), None),
    };
    let phase0_fp = match phase0_recover_global_target(
        state_root,
        target,
        &mut state,
        budget_report,
        just_committed_artifacts,
    ) {
        Ok(fp) => fp,
        Err(e) => {
            return (
                target_err(target, "error", "state_recovery_failed", e),
                None,
            );
        }
    };
    let out = reconcile_global_target_after_phase0(
        state_root,
        state_dir,
        target,
        all_global_targets,
        recipient,
        unit_manual,
        budget_report,
        &mut state,
    );
    (out, phase0_fp)
}

#[allow(clippy::too_many_arguments)]
fn reconcile_global_target_after_phase0(
    state_root: &VerifiedDir,
    state_dir: &Path,
    target: &EffectiveGlobalTarget,
    all_global_targets: &[EffectiveGlobalTarget],
    recipient: &str,
    unit_manual: bool,
    budget_report: Option<&BudgetReport>,
    state: &mut GlobalTargetSyncState,
) -> UnitOutcome {
    let current = match observe_utf8_leaf(&target.path, MAX_RULE_FILE_BYTES) {
        LeafObservation::Missing { .. } => {
            if let Some(unknown) = &state.frozen_unknown {
                return target_err(
                    target,
                    "frozen_unknown",
                    "orca_send_outcome_unknown",
                    format!(
                        "previous handoff {} outcome unknown while {} is missing; restore file or reconcile manually",
                        unknown.handoff_id,
                        target.path.display()
                    ),
                );
            }
            if let Ok(Some(p)) = load_pending(state_root, &target.unit_id)
                && matches!(
                    p.status,
                    DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
                )
                && let Err(e) = remove_pending(state_root, &target.unit_id)
            {
                return target_err(target, "error", "state_write_failed", e);
            }
            return target_ok(target, "absent");
        }
        LeafObservation::Rejected(code) => {
            return target_err(
                target,
                "error",
                code,
                format!("rejected {}", target.path.display()),
            );
        }
        LeafObservation::Valid(f) => f,
    };

    let snaps = match state_root.open_or_create_private_child("snapshots") {
        Ok(d) => d,
        Err(e) => return target_err(target, "error", "state_write_failed", e),
    };
    let delivered_name = format!("{}.delivered.md", target.unit_id);

    let existing_pending = match load_pending(state_root, &target.unit_id) {
        Ok(p) => p,
        Err(e) => return target_err(target, "error", "state_read_failed", e),
    };

    if state.delivered_sha256.is_none()
        && existing_pending.is_none()
        && state.frozen_unknown.is_none()
    {
        if current.size == 0 {
            return target_ok(target, "empty_unseeded");
        }
        if let Err(e) = write_snapshot_atomic(&snaps, &delivered_name, &current.bytes) {
            return target_err(target, "error", "state_write_failed", e);
        }
        state.delivered_sha256 = Some(current.sha256.clone());
        state.local_desired_sha256 = Some(current.sha256);
        if let Err(e) = save_global_target_state(state_root, &target.id, state) {
            return target_err(target, "error", "state_write_failed", e);
        }
        return target_ok(target, "baseline_seeded");
    }

    let delivered_sha = state.delivered_sha256.clone().unwrap_or_default();
    let delivered_text = match read_snapshot_optional(&snaps, &delivered_name) {
        Ok(Some(t)) => t,
        Ok(None) => {
            return target_err(
                target,
                "error",
                "state_corrupt",
                "missing delivered snapshot",
            );
        }
        Err(e) => return target_err(target, "error", "state_read_failed", e),
    };

    if current.size == 0 && !delivered_text.is_empty() {
        return target_err(
            target,
            "error",
            "transient_empty_file",
            format!("0-byte rule file at {}", target.path.display()),
        );
    }

    state.local_desired_sha256 = Some(current.sha256.clone());
    if let Err(e) = save_global_target_state(state_root, &target.id, state) {
        return target_err(target, "error", "state_write_failed", e);
    }

    if let Some(unknown) = state.frozen_unknown.clone() {
        return adjudicate_global_target_frozen_unknown(
            state_root,
            state_dir,
            &snaps,
            target,
            all_global_targets,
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
            if let Err(e) = remove_pending(state_root, &target.unit_id) {
                return target_err(target, "error", "state_write_failed", e);
            }
            return target_ok(target, "reverted_cancelled");
        }
        return target_ok(target, "unchanged");
    }

    if let Some(existing) = existing_pending
        && existing.target_sha256 == current.sha256
    {
        if let Err((code, msg)) =
            ensure_pending_snapshot_synced(&snaps, &target.unit_id, &current.sha256, &current.bytes)
        {
            return target_err(target, "error", code, msg);
        }
        let mut o = target_ok(target, "queued");
        o.handoff_id = Some(existing.handoff_id);
        return o;
    }

    match create_global_target_pending(
        state_root,
        state_dir,
        target,
        all_global_targets,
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
            let mut o = target_ok(target, "queued");
            o.handoff_id = Some(pd.handoff_id);
            o
        }
        Err((c, d)) => target_err(target, "error", c, d),
    }
}
