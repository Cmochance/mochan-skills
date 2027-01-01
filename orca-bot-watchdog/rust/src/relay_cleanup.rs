//! Non-blocking per-relay lock reconciliation and orphan automation cleanup sweep.

use super::{
    AutoCallResult, RelayOrcaTransport, abort_pending_or_purge_empty_init,
    commit_pending_automation_hop, is_automation_not_found, select_target_run,
    try_remove_with_grace,
};
use crate::relay_history::{HistorySyncKind, sync_relay_history_under_lock};
use crate::relay_model::normalize_session_uuid;
use crate::relay_ops::check_cross_relay_chat_conflict;
use crate::relay_store::{
    AutomationCleanupMarker, CleanupStage, DiskRelayRecordWriter, RelayStore,
};
use std::time::{Duration, Instant};

const STEP0_SWEEP_MAX_MS: u64 = 2_500;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupSweepReport {
    pub removed: usize,
    pub committed: usize,
    pub aborted: usize,
    pub kept: usize,
    pub skipped_busy: usize,
}

fn step0_sweep_deadline(deadline: Instant) -> Instant {
    let now = Instant::now();
    let rem = deadline.saturating_duration_since(now);
    now + (rem / 5).min(Duration::from_millis(STEP0_SWEEP_MAX_MS))
}

fn finish_abort_marker(
    store: &RelayStore,
    marker: &mut AutomationCleanupMarker,
    transport: &dyn RelayOrcaTransport,
    deadline: Instant,
    rep: &mut CleanupSweepReport,
) {
    rep.aborted += 1;
    if try_remove_with_grace(transport, &marker.automation_id, deadline) {
        let _ = store.delete_cleanup_marker(&marker.automation_id);
        rep.removed += 1;
    } else {
        marker.stage = CleanupStage::AbortedNotRunPendingRemove;
        let _ = store.write_cleanup_marker(marker);
    }
}

fn reconcile_unknown_marker_under_lock(
    store: &RelayStore,
    marker: &mut AutomationCleanupMarker,
    transport: &dyn RelayOrcaTransport,
    now_ms: u64,
    deadline: Instant,
    rep: &mut CleanupSweepReport,
) {
    let Ok(rec_opt) = store.read_relay(&marker.relay_id) else {
        rep.kept += 1;
        return;
    };
    if let Some(mut rec) = rec_opt
        && rec.chain_instance_id == marker.chain_instance_id
    {
        let pending_refs_this = rec
            .pending_op
            .as_ref()
            .and_then(|p| p.automation_id.as_deref())
            == Some(marker.automation_id.as_str());
        let already_committed =
            !pending_refs_this && rec.hops.iter().any(|h| h.hop_seq == marker.hop_seq);
        if already_committed {
            marker.stage = CleanupStage::DispatchedPendingRemove;
            let _ = store.write_cleanup_marker(marker);
            if try_remove_with_grace(transport, &marker.automation_id, deadline) {
                let _ = store.delete_cleanup_marker(&marker.automation_id);
                rep.removed += 1;
            } else {
                rep.kept += 1;
            }
            return;
        }
        if pending_refs_this {
            let expected_run = rec
                .pending_op
                .as_ref()
                .and_then(|p| p.automation_run_id.as_deref())
                .or(marker.run_id.as_deref());
            match transport.list_automation_runs(&marker.automation_id, deadline) {
                AutoCallResult::Ok(runs) => {
                    if let Some(row) = select_target_run(&runs, expected_run) {
                        if matches!(row.status.as_str(), "dispatched" | "completed")
                            && let Some(cid) = row
                                .chat_session_id
                                .as_deref()
                                .and_then(|s| normalize_session_uuid(s).ok())
                            && cid != rec.root_coordinator_session_id
                        {
                            let Ok(Some(_tguard)) = store.try_acquire_target_chat_lock(&cid) else {
                                rep.kept += 1;
                                return;
                            };
                            let Ok(all_records) = store.list_relay_records_strict() else {
                                rep.kept += 1;
                                return;
                            };
                            if check_cross_relay_chat_conflict(
                                &all_records,
                                &rec.relay_id,
                                &cid,
                                now_ms,
                            )
                            .is_err()
                            {
                                rep.kept += 1;
                                return;
                            }
                            if commit_pending_automation_hop(
                                &mut rec,
                                cid,
                                Some(row.id.clone()),
                                now_ms,
                            )
                            .is_ok()
                                && store.write_relay(&rec).is_ok()
                            {
                                drop(_tguard);
                                if let Err(e) = sync_relay_history_under_lock(
                                    store,
                                    &rec,
                                    HistorySyncKind::Recovery,
                                    now_ms,
                                ) {
                                    eprintln!(
                                        "[warn] orca-bot-relay cleanup history sync failed (non-fatal): {e}"
                                    );
                                }
                                rep.committed += 1;
                                marker.stage = CleanupStage::DispatchedPendingRemove;
                                let _ = store.write_cleanup_marker(marker);
                                if try_remove_with_grace(transport, &marker.automation_id, deadline)
                                {
                                    let _ = store.delete_cleanup_marker(&marker.automation_id);
                                    rep.removed += 1;
                                }
                            } else {
                                rep.kept += 1;
                            }
                            return;
                        }
                        if row.status == "dispatch_failed" && row.chat_session_id.is_none() {
                            if abort_pending_or_purge_empty_init(
                                store,
                                &DiskRelayRecordWriter,
                                &mut rec,
                                now_ms,
                            )
                            .is_ok()
                            {
                                finish_abort_marker(store, marker, transport, deadline, rep);
                            } else {
                                rep.kept += 1;
                            }
                            return;
                        }
                        rep.kept += 1;
                        return;
                    }
                    if runs.is_empty()
                        && abort_pending_or_purge_empty_init(
                            store,
                            &DiskRelayRecordWriter,
                            &mut rec,
                            now_ms,
                        )
                        .is_ok()
                    {
                        finish_abort_marker(store, marker, transport, deadline, rep);
                    } else {
                        rep.kept += 1;
                    }
                    return;
                }
                AutoCallResult::NotDispatched { .. }
                | AutoCallResult::Rejected { .. }
                | AutoCallResult::Ambiguous { .. } => {
                    rep.kept += 1;
                    return;
                }
            }
        }
    }

    match transport.list_automation_runs(&marker.automation_id, deadline) {
        AutoCallResult::Rejected {
            ref code,
            ref summary,
        } if is_automation_not_found(code.as_deref(), summary) => {
            let _ = store.delete_cleanup_marker(&marker.automation_id);
            rep.removed += 1;
        }
        AutoCallResult::Ok(runs)
            if runs
                .iter()
                .all(|r| !matches!(r.status.as_str(), "pending" | "dispatching")) =>
        {
            if try_remove_with_grace(transport, &marker.automation_id, deadline) {
                let _ = store.delete_cleanup_marker(&marker.automation_id);
                rep.removed += 1;
            } else {
                rep.kept += 1;
            }
        }
        _ => rep.kept += 1,
    }
}

pub(crate) fn sweep_cleanup_markers(
    store: &RelayStore,
    skip_relay_id: Option<&str>,
    transport: &dyn RelayOrcaTransport,
    now_ms: u64,
    deadline: Instant,
) -> CleanupSweepReport {
    let mut rep = CleanupSweepReport::default();
    let Ok(names) = store.list_cleanup_marker_names() else {
        return rep;
    };
    for name in names {
        if Instant::now() >= deadline {
            break;
        }
        let Ok(Some(mut marker)) = store.read_cleanup_marker(&name) else {
            continue;
        };
        if skip_relay_id.is_some_and(|s| s == marker.relay_id) {
            continue;
        }
        match marker.stage {
            CleanupStage::AbortedNotRunPendingRemove | CleanupStage::DispatchedPendingRemove => {
                if try_remove_with_grace(transport, &marker.automation_id, deadline) {
                    let _ = store.delete_cleanup_marker(&marker.automation_id);
                    rep.removed += 1;
                } else {
                    rep.kept += 1;
                }
            }
            CleanupStage::RunOutcomeUnknown => {
                let guard = match store.try_acquire_relay_lock(&marker.relay_id) {
                    Ok(Some(g)) => g,
                    Ok(None) => {
                        rep.skipped_busy += 1;
                        continue;
                    }
                    Err(_) => {
                        rep.kept += 1;
                        continue;
                    }
                };
                reconcile_unknown_marker_under_lock(
                    store,
                    &mut marker,
                    transport,
                    now_ms,
                    deadline,
                    &mut rep,
                );
                drop(guard);
            }
        }
    }
    rep
}

pub(crate) fn step0_sweep_other_relays(
    store: &RelayStore,
    current_relay_id: &str,
    transport: &dyn RelayOrcaTransport,
    now_ms: u64,
    deadline: Instant,
) {
    let Ok(Some(_guard)) = store.try_acquire_cleanup_lock() else {
        return;
    };
    let _ = sweep_cleanup_markers(
        store,
        Some(current_relay_id),
        transport,
        now_ms,
        step0_sweep_deadline(deadline),
    );
}
