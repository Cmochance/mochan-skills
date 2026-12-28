//! Fair round-robin Phase-2 dispatch scheduling, attempt budget accounting,
//! `attempt_count <= 3` auto-retry cap, and post-dispatch retry-after summary.
//! Supports legacy `"global"` transition drain, per-host `"global_target"`, and `"repo"` units.

#![cfg(unix)]

use crate::budget_model::BudgetReport;
use crate::budget_sync::{commit_budget_alert_sent_receipt, freeze_budget_alert_unknown};
use crate::config::{EffectiveConfig, UnitOutcome};
use crate::global_sync::{
    commit_global_sent_receipt, commit_global_target_sent_receipt, freeze_global_target_unknown,
    freeze_global_unknown,
};
use crate::orca_send::{CuratorSender, SendOutcome, SendRequest};
use crate::path_guard::{VerifiedDir, now_ms};
use crate::repo_sync::{commit_repo_sent_receipt, freeze_repo_unknown};
use crate::state_store::{
    BUDGET_ALERT_UNIT_ID, DispatchStatus, PendingDispatch, RETRY_BACKOFF_MS, load_budget_state,
    load_global_state, load_global_target_state, load_pending, load_repo_state, load_scheduler,
    save_pending, save_scheduler,
};
use std::collections::BTreeSet;
use std::path::Path;

pub struct DispatchPhaseResult {
    pub dispatched_count: usize,
    pub attempted_unit_ids: Vec<String>,
    pub has_more_pending: bool,
    pub retry_after_ms: Option<u64>,
    pub has_retryable_delivery_failure: bool,
    pub delivered_breach_fingerprint: Option<String>,
}

pub fn is_pending_dispatch_ready(pd: &PendingDispatch, unit_manual: bool, now: u64) -> bool {
    if !matches!(
        pd.status,
        DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
    ) {
        return false;
    }
    if unit_manual {
        return true;
    }
    (pd.attempt_count as usize) <= RETRY_BACKOFF_MS.len() && pd.next_retry_after_ms <= now
}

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

fn set_unit_error(outcomes: &mut [UnitOutcome], uid: &str, code: &str, detail: &str) {
    if let Some(u) = outcomes.iter_mut().find(|o| o.unit_id == uid) {
        if u.ok {
            u.ok = false;
            u.error_code = Some(code.to_string());
            u.detail = Some(detail.to_string());
            u.action = if code == "orca_send_outcome_unknown" {
                "frozen_unknown".to_string()
            } else {
                "error".to_string()
            };
        } else {
            let combined = match &u.detail {
                Some(prev) if !prev.is_empty() => format!("{prev}; {code}: {detail}"),
                _ => format!("{code}: {detail}"),
            };
            u.detail = Some(combined);
            if code == "orca_send_outcome_unknown" {
                u.action = "frozen_unknown".to_string();
            }
        }
    }
}

fn set_unit_dispatched(
    outcomes: &mut [UnitOutcome],
    uid: &str,
    handoff_id: &str,
    message_id: Option<String>,
) {
    if let Some(u) = outcomes.iter_mut().find(|o| o.unit_id == uid) {
        u.action = "dispatched".to_string();
        u.handoff_id = Some(handoff_id.to_string());
        u.message_id = message_id;
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_dispatch_phase(
    state_root: &VerifiedDir,
    state_dir: &Path,
    eff: &EffectiveConfig,
    legacy_global_active: bool,
    orca_bin: &str,
    manual_sync: bool,
    max_budget: usize,
    excluded_set: &BTreeSet<&str>,
    outcomes: &mut [UnitOutcome],
    sender: &dyn CuratorSender,
    budget_ctx: Option<&BudgetReport>,
    effective_manual_covered: &BTreeSet<String>,
    just_committed_artifacts: &mut BTreeSet<String>,
) -> DispatchPhaseResult {
    let mut active_ids = eff.active_unit_ids_with_legacy_global(legacy_global_active);
    if outcomes.iter().any(|u| u.unit_id == BUDGET_ALERT_UNIT_ID)
        && !active_ids.iter().any(|id| id == BUDGET_ALERT_UNIT_ID)
    {
        active_ids.push(BUDGET_ALERT_UNIT_ID.to_string());
    }
    let queued_ids: BTreeSet<String> = outcomes
        .iter()
        .filter(|u| u.action == "queued")
        .map(|u| u.unit_id.clone())
        .collect();

    let mut dispatched_count = 0usize;
    let mut attempts_this_run = 0usize;
    let mut attempted_unit_ids: Vec<String> = Vec::new();
    let mut attempted_set: BTreeSet<String> = BTreeSet::new();
    let mut just_definite_failed: BTreeSet<String> = BTreeSet::new();
    let mut has_retryable_delivery_failure = false;
    let mut legacy_global_committed = false;
    let mut budget_fallback_needed = false;
    let mut delivered_breach_fingerprint: Option<String> = None;

    if max_budget > 0 && !active_ids.is_empty() {
        let mut cursor = load_scheduler(state_root).unwrap_or_default();
        let ordered = rotate_active_ids(&active_ids, cursor.last_dispatched_unit.as_deref());
        let now = now_ms();

        for uid in ordered {
            if attempts_this_run >= max_budget {
                break;
            }
            if excluded_set.contains(uid.as_str()) || !queued_ids.contains(&uid) {
                continue;
            }
            let Ok(Some(mut pd)) = load_pending(state_root, &uid) else {
                continue;
            };
            let unit_manual = manual_sync && !excluded_set.contains(uid.as_str());
            if !is_pending_dispatch_ready(&pd, unit_manual, now) {
                continue;
            }

            // Deduct attempt budget and record attempted unit BEFORE save_pending(InFlight).
            attempts_this_run += 1;
            attempted_unit_ids.push(uid.clone());
            attempted_set.insert(uid.clone());
            cursor.last_dispatched_unit = Some(uid.clone());
            let _ = save_scheduler(state_root, &cursor);

            pd.status = DispatchStatus::InFlight;
            if let Err(e) = save_pending(state_root, &pd) {
                set_unit_error(outcomes, &uid, "state_write_failed", &e);
                has_retryable_delivery_failure = true;
                continue;
            }

            let handoff_path = state_dir.join("handoffs").join(&pd.handoff_file);
            let send_outcome = sender.send(&SendRequest {
                orca_bin,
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
                    if let Err(e) = save_pending(state_root, &pd) {
                        set_unit_error(outcomes, &uid, "state_commit_failed", &e);
                        has_retryable_delivery_failure = true;
                        continue;
                    }
                    let commit_res: Result<Option<String>, String> = if uid == "global" {
                        load_global_state(state_root).and_then(|mut s| {
                            commit_global_sent_receipt(
                                state_root,
                                &mut s,
                                &pd,
                                just_committed_artifacts,
                            )?;
                            Ok(None)
                        })
                    } else if uid == BUDGET_ALERT_UNIT_ID {
                        match budget_ctx {
                            Some(report) => commit_budget_alert_sent_receipt(
                                state_root,
                                &pd,
                                report,
                                just_committed_artifacts,
                            ),
                            None => Err("missing_budget_context".to_string()),
                        }
                    } else if pd.kind == "global_target"
                        && let Some(target_id) = uid.strip_prefix("global-")
                    {
                        load_global_target_state(state_root, target_id).and_then(|mut s| {
                            commit_global_target_sent_receipt(
                                state_root,
                                target_id,
                                &uid,
                                &mut s,
                                &pd,
                                budget_ctx,
                                just_committed_artifacts,
                            )
                        })
                    } else if let Some(repo_id) = uid.strip_prefix("repo-") {
                        load_repo_state(state_root, repo_id).and_then(|mut s| {
                            commit_repo_sent_receipt(
                                state_root,
                                repo_id,
                                &uid,
                                &mut s,
                                &pd,
                                budget_ctx,
                                just_committed_artifacts,
                            )
                        })
                    } else {
                        Err("unknown_unit".to_string())
                    };
                    match commit_res {
                        Err(e) => {
                            set_unit_error(outcomes, &uid, "state_commit_failed", &e);
                            has_retryable_delivery_failure = true;
                        }
                        Ok(confirmed_fp) => {
                            if let Some(fp) = confirmed_fp {
                                delivered_breach_fingerprint = Some(fp);
                            }
                            dispatched_count += 1;
                            set_unit_dispatched(outcomes, &uid, &pd.handoff_id, message_id);
                            if uid == "global"
                                && eff.global_enabled
                                && !eff.global_targets.is_empty()
                            {
                                legacy_global_committed = true;
                            }
                        }
                    }
                }
                SendOutcome::DefiniteFailure { code, detail } => {
                    pd.status = DispatchStatus::DefiniteFailed;
                    let idx = (pd.attempt_count as usize).min(RETRY_BACKOFF_MS.len() - 1);
                    pd.attempt_count = pd.attempt_count.saturating_add(1);
                    pd.next_retry_after_ms = now_ms().saturating_add(RETRY_BACKOFF_MS[idx]);
                    if let Err(e) = save_pending(state_root, &pd) {
                        set_unit_error(outcomes, &uid, "state_write_failed", &e);
                        has_retryable_delivery_failure = true;
                    } else {
                        set_unit_error(outcomes, &uid, code, &detail);
                        just_definite_failed.insert(uid.clone());
                        if uid != BUDGET_ALERT_UNIT_ID
                            && !excluded_set.contains(BUDGET_ALERT_UNIT_ID)
                            && let Some(ref fp) = pd.covered_breach_fingerprint
                            && let Some(report) = budget_ctx
                            && report.complete
                            && report.breach_fingerprint.as_deref() == Some(fp.as_str())
                        {
                            let lost_coverage = if unit_manual {
                                !effective_manual_covered.contains(fp.as_str())
                            } else {
                                (pd.attempt_count as usize) > RETRY_BACKOFF_MS.len()
                                    && load_budget_state(state_root)
                                        .ok()
                                        .and_then(|s| s.delivered_breach_fingerprint)
                                        .as_deref()
                                        != Some(fp.as_str())
                            };
                            if lost_coverage {
                                budget_fallback_needed = true;
                            }
                        }
                    }
                }
                SendOutcome::UnknownOutcome { code: _, detail } => {
                    let freeze_res = if uid == "global" {
                        load_global_state(state_root)
                            .and_then(|mut s| freeze_global_unknown(state_root, &mut s, &pd))
                    } else if uid == BUDGET_ALERT_UNIT_ID {
                        freeze_budget_alert_unknown(state_root, &pd)
                    } else if pd.kind == "global_target"
                        && let Some(target_id) = uid.strip_prefix("global-")
                    {
                        load_global_target_state(state_root, target_id).and_then(|mut s| {
                            freeze_global_target_unknown(state_root, target_id, &uid, &mut s, &pd)
                        })
                    } else if let Some(repo_id) = uid.strip_prefix("repo-") {
                        load_repo_state(state_root, repo_id).and_then(|mut s| {
                            freeze_repo_unknown(state_root, repo_id, &uid, &mut s, &pd)
                        })
                    } else {
                        Err("unknown_unit".to_string())
                    };
                    if let Err(e) = freeze_res {
                        set_unit_error(outcomes, &uid, "state_write_failed", &e);
                        has_retryable_delivery_failure = true;
                    } else {
                        set_unit_error(outcomes, &uid, "orca_send_outcome_unknown", &detail);
                    }
                }
            }
        }
    }

    let post_now = now_ms();
    let mut has_more_pending = legacy_global_committed || budget_fallback_needed;
    let mut min_retry_after: Option<u64> = None;

    for uid in &active_ids {
        if !queued_ids.contains(uid) {
            continue;
        }
        let Ok(Some(pd)) = load_pending(state_root, uid) else {
            continue;
        };
        let excluded = excluded_set.contains(uid.as_str());
        let attempted = attempted_set.contains(uid);
        let unit_manual = manual_sync && !excluded;

        if !excluded && !attempted && is_pending_dispatch_ready(&pd, unit_manual, post_now) {
            has_more_pending = true;
        }

        if pd.status == DispatchStatus::DefiniteFailed {
            let exhausted = (pd.attempt_count as usize) > RETRY_BACKOFF_MS.len();
            if exhausted {
                if !just_definite_failed.contains(uid) {
                    set_unit_error(
                        outcomes,
                        uid,
                        "delivery_retries_exhausted",
                        "auto retries exhausted; run manual sync",
                    );
                }
            } else {
                let rem = pd.next_retry_after_ms.saturating_sub(post_now).max(50);
                min_retry_after = Some(match min_retry_after {
                    Some(prev) => prev.min(rem),
                    None => rem,
                });
                has_retryable_delivery_failure = true;
                if !just_definite_failed.contains(uid) && !attempted {
                    set_unit_error(
                        outcomes,
                        uid,
                        "delivery_retry_pending",
                        "waiting for delivery retry backoff",
                    );
                }
            }
        }
    }

    DispatchPhaseResult {
        dispatched_count,
        attempted_unit_ids,
        has_more_pending,
        retry_after_ms: min_retry_after,
        has_retryable_delivery_failure,
        delivered_breach_fingerprint,
    }
}
