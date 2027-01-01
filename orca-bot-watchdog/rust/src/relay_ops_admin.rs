//! Relay admin operations (`resolve-pending`, `clear`, `status`, `gc`).

use super::{
    ClearReq, GcReq, MAX_TEXT_CHARS, RelayOpEnv, RelayOpError, RelayOpOutput, ResolveOutcome,
    ResolvePendingReq, StatusReq, acquire_target_lock, check_cross_relay_chat_conflict,
    commit_agent_send_hop, commit_terminal_status, lookup_valid_target_chat, map_store_err,
    remaining_ms,
};
use crate::fs_guard::verify_strictly_under_home;
use crate::relay_history::{HistorySyncKind, gc_history_instances, sync_relay_history_under_lock};
use crate::relay_model::{
    PendingOpKind, RELAY_TERMINAL_GC_TTL_MS, RelayRecord, RelayStatus, is_live_relay_record,
    normalize_session_uuid, validate_relay_id, validate_single_line_text,
};
use crate::relay_store::{
    AutomationCleanupMarker, CleanupStage, DiskRelayRecordWriter, RelaySnapshot, RelayStore,
    read_cleanup_markers_readonly, read_relay_snapshot_readonly,
};
use crate::relay_transport::{
    AutoCallResult, RelayOrcaTransport, abort_pending_or_purge_empty_init,
    commit_pending_automation_hop, select_target_run, sweep_cleanup_markers, try_remove_with_grace,
};
use serde_json::{Value, json};

pub fn run_resolve_pending(
    env: &RelayOpEnv<'_>,
    req: &ResolvePendingReq,
    transport: &dyn RelayOrcaTransport,
) -> Result<RelayOpOutput, RelayOpError> {
    validate_relay_id(&req.relay_id).map_err(|c| RelayOpError::new(2, c, "invalid --relay-id"))?;
    if let Some(ref r) = req.reason {
        validate_single_line_text(r, MAX_TEXT_CHARS)
            .map_err(|c| RelayOpError::new(2, c, "invalid --reason"))?;
    }
    let norm_chat = req
        .chat
        .as_deref()
        .map(normalize_session_uuid)
        .transpose()
        .map_err(|c| RelayOpError::new(2, c, "invalid --chat UUID"))?;

    let store = RelayStore::open_writable(env.state_dir, env.home_dir).map_err(map_store_err)?;
    let Some(_guard) = store
        .acquire_relay_lock(&req.relay_id, remaining_ms(env.deadline))
        .map_err(|c| RelayOpError::new(3, c, format!("relay lock failed: {c}")))?
    else {
        return Err(RelayOpError::new(75, "lock_busy", "relay lock busy"));
    };
    let Some(mut rec) = store
        .read_relay(&req.relay_id)
        .map_err(|c| RelayOpError::new(3, c, format!("failed reading relay: {c}")))?
    else {
        return Err(RelayOpError::new(2, "relay_not_found", "relay not found"));
    };
    let Some(pend) = rec.pending_op.clone() else {
        return Err(RelayOpError::new(
            2,
            "no_pending_op",
            "relay has no pending_op to resolve",
        ));
    };

    match req.outcome {
        ResolveOutcome::NotDelivered => {
            if let Some(ref aid) = pend.automation_id {
                if try_remove_with_grace(transport, aid, env.deadline) {
                    let _ = store.delete_cleanup_marker(aid);
                } else {
                    let _ = store.write_cleanup_marker(&AutomationCleanupMarker {
                        automation_id: aid.clone(),
                        relay_id: rec.relay_id.clone(),
                        chain_instance_id: rec.chain_instance_id.clone(),
                        hop_seq: pend.expected_hop_seq,
                        stage: CleanupStage::AbortedNotRunPendingRemove,
                        run_id: pend.automation_run_id.clone(),
                        created_at_ms: pend.started_at_ms,
                    });
                }
            }
            let purged = rec.hops.is_empty();
            abort_pending_or_purge_empty_init(&store, &DiskRelayRecordWriter, &mut rec, env.now_ms)
                .map_err(|e| RelayOpError::new(3, "state_write_failed", e))?;
            Ok(RelayOpOutput {
                json: json!({
                    "ok": true,
                    "action": "resolve-pending",
                    "outcome": "not_delivered",
                    "relayId": rec.relay_id,
                    "purgedEmptyInit": purged,
                }),
                text: format!(
                    "ok=true action=resolve-pending outcome=not_delivered relay={} purged={purged}",
                    rec.relay_id
                ),
            })
        }
        ResolveOutcome::Delivered => match pend.op_kind {
            PendingOpKind::DispatchAutomationNew => {
                let to_bot = pend.to_bot.clone().ok_or_else(|| {
                    RelayOpError::new(3, "state_corrupt", "pending_op missing to_bot")
                })?;
                let (resolved_chat, receipt_id) = if let Some(cid) = norm_chat {
                    if cid == rec.root_coordinator_session_id {
                        return Err(RelayOpError::new(
                            2,
                            "root_session_conflict",
                            "resolved chat cannot equal root session",
                        ));
                    }
                    lookup_valid_target_chat(transport, &to_bot, &cid, env.deadline)?;
                    (cid, None)
                } else if let Some(ref aid) = pend.automation_id
                    && let AutoCallResult::Ok(runs) =
                        transport.list_automation_runs(aid, env.deadline)
                    && let Some(row) = select_target_run(&runs, pend.automation_run_id.as_deref())
                    && matches!(row.status.as_str(), "dispatched" | "completed")
                    && let Some(cid) = row
                        .chat_session_id
                        .as_deref()
                        .and_then(|s| normalize_session_uuid(s).ok())
                        .filter(|c| c != &rec.root_coordinator_session_id)
                {
                    (cid, Some(row.id.clone()))
                } else {
                    return Err(RelayOpError::new(
                        2,
                        "missing_chat_for_delivered_automation",
                        "provide --chat <UUID> when automation runs have no dispatched/completed chatSessionId",
                    ));
                };
                {
                    let _tguard = acquire_target_lock(&store, &resolved_chat, env.deadline)?;
                    let all = store.list_relay_records_strict().map_err(|c| {
                        RelayOpError::new(3, c, format!("failed listing relays: {c}"))
                    })?;
                    check_cross_relay_chat_conflict(
                        &all,
                        &rec.relay_id,
                        &resolved_chat,
                        env.now_ms,
                    )?;
                    commit_pending_automation_hop(
                        &mut rec,
                        resolved_chat.clone(),
                        receipt_id,
                        env.now_ms,
                    )
                    .map_err(|c| RelayOpError::new(3, c, "failed committing resolved hop"))?;
                    store
                        .write_relay(&rec)
                        .map_err(|e| RelayOpError::new(3, "state_write_failed", e))?;
                }
                if let Err(e) = sync_relay_history_under_lock(
                    &store,
                    &rec,
                    HistorySyncKind::Recovery,
                    env.now_ms,
                ) {
                    eprintln!("[warn] orca-bot-relay history sync failed (non-fatal): {e}");
                }
                if let Some(ref aid) = pend.automation_id {
                    if try_remove_with_grace(transport, aid, env.deadline) {
                        let _ = store.delete_cleanup_marker(aid);
                    } else {
                        let _ = store.write_cleanup_marker(&AutomationCleanupMarker {
                            automation_id: aid.clone(),
                            relay_id: rec.relay_id.clone(),
                            chain_instance_id: rec.chain_instance_id.clone(),
                            hop_seq: pend.expected_hop_seq,
                            stage: CleanupStage::DispatchedPendingRemove,
                            run_id: pend.automation_run_id.clone(),
                            created_at_ms: pend.started_at_ms,
                        });
                    }
                }
                Ok(RelayOpOutput {
                    json: json!({
                        "ok": true,
                        "action": "resolve-pending",
                        "outcome": "delivered",
                        "relayId": rec.relay_id,
                        "status": rec.status.as_str(),
                        "hopSeq": rec.active_hop_seq,
                        "chatSessionId": resolved_chat,
                    }),
                    text: format!(
                        "ok=true action=resolve-pending outcome=delivered relay={} hop={}",
                        rec.relay_id, rec.active_hop_seq
                    ),
                })
            }
            PendingOpKind::DispatchAgentSend => {
                let to_bot = pend.to_bot.clone().ok_or_else(|| {
                    RelayOpError::new(3, "state_corrupt", "pending_op missing to_bot")
                })?;
                let target_uuid = pend.target_chat_id.clone().ok_or_else(|| {
                    RelayOpError::new(3, "state_corrupt", "pending_op missing target_chat_id")
                })?;
                if let Some(ref c) = norm_chat
                    && c != &target_uuid
                {
                    return Err(RelayOpError::new(
                        2,
                        "chat_mismatch",
                        "--chat does not match pending target_chat_id",
                    ));
                }
                lookup_valid_target_chat(transport, &to_bot, &target_uuid, env.deadline)?;
                let cid = {
                    let _tguard = acquire_target_lock(&store, &target_uuid, env.deadline)?;
                    let all = store.list_relay_records_strict().map_err(|c| {
                        RelayOpError::new(3, c, format!("failed listing relays: {c}"))
                    })?;
                    check_cross_relay_chat_conflict(&all, &rec.relay_id, &target_uuid, env.now_ms)?;
                    let cid = commit_agent_send_hop(&mut rec, None, env.now_ms)
                        .map_err(|c| RelayOpError::new(3, c, "failed committing resolved hop"))?;
                    store
                        .write_relay(&rec)
                        .map_err(|e| RelayOpError::new(3, "state_write_failed", e))?;
                    cid
                };
                if let Err(e) = sync_relay_history_under_lock(
                    &store,
                    &rec,
                    HistorySyncKind::Recovery,
                    env.now_ms,
                ) {
                    eprintln!("[warn] orca-bot-relay history sync failed (non-fatal): {e}");
                }
                Ok(RelayOpOutput {
                    json: json!({
                        "ok": true,
                        "action": "resolve-pending",
                        "outcome": "delivered",
                        "relayId": rec.relay_id,
                        "status": rec.status.as_str(),
                        "hopSeq": rec.active_hop_seq,
                        "chatSessionId": cid,
                    }),
                    text: format!(
                        "ok=true action=resolve-pending outcome=delivered relay={} hop={}",
                        rec.relay_id, rec.active_hop_seq
                    ),
                })
            }
            PendingOpKind::CompleteNotice | PendingOpKind::PauseNotice => {
                let target = if pend.op_kind == PendingOpKind::CompleteNotice {
                    RelayStatus::Completed
                } else {
                    RelayStatus::PausedNeedsHuman
                };
                let reason = req.reason.clone().or(pend.terminal_reason);
                commit_terminal_status(&mut rec, target, reason.clone(), env.now_ms);
                store
                    .write_relay(&rec)
                    .map_err(|e| RelayOpError::new(3, "state_write_failed", e))?;
                let hkind = if target == RelayStatus::Completed {
                    HistorySyncKind::Complete {
                        reason: reason.as_deref(),
                        body: None,
                    }
                } else {
                    HistorySyncKind::Pause {
                        reason: reason.as_deref(),
                        body: None,
                    }
                };
                if let Err(e) = sync_relay_history_under_lock(&store, &rec, hkind, env.now_ms) {
                    eprintln!("[warn] orca-bot-relay history sync failed (non-fatal): {e}");
                }
                Ok(RelayOpOutput {
                    json: json!({
                        "ok": true,
                        "action": "resolve-pending",
                        "outcome": "delivered",
                        "relayId": rec.relay_id,
                        "status": rec.status.as_str(),
                    }),
                    text: format!(
                        "ok=true action=resolve-pending outcome=delivered relay={} status={}",
                        rec.relay_id,
                        rec.status.as_str()
                    ),
                })
            }
        },
    }
}

pub fn run_clear(
    env: &RelayOpEnv<'_>,
    req: &ClearReq,
    _transport: &dyn RelayOrcaTransport,
) -> Result<RelayOpOutput, RelayOpError> {
    validate_relay_id(&req.relay_id).map_err(|c| RelayOpError::new(2, c, "invalid --relay-id"))?;
    if let Some(ref r) = req.reason {
        validate_single_line_text(r, MAX_TEXT_CHARS)
            .map_err(|c| RelayOpError::new(2, c, "invalid --reason"))?;
    }
    if !verify_strictly_under_home(env.state_dir, env.home_dir) {
        return Err(RelayOpError::new(
            2,
            "invalid_state_dir",
            "relay state dir must be strictly under $HOME",
        ));
    }
    if req.dry_run {
        let RelaySnapshot::Authoritative { records, .. } =
            read_relay_snapshot_readonly(env.state_dir)
        else {
            return Err(RelayOpError::new(
                3,
                "relay_state_unavailable",
                "relay state unavailable",
            ));
        };
        let Some(rec) = records.into_iter().find(|r| r.relay_id == req.relay_id) else {
            return Err(RelayOpError::new(2, "relay_not_found", "relay not found"));
        };
        if rec.pending_op.is_some() && !req.force {
            return Err(RelayOpError::new(
                4,
                "pending_op_unresolved",
                "unresolved pending_op; pass --force to clear",
            ));
        }
        return Ok(RelayOpOutput {
            json: json!({
                "ok": true,
                "action": "clear",
                "dryRun": true,
                "relayId": req.relay_id,
                "purge": req.purge,
            }),
            text: format!("dry-run clear relay={} purge={}", req.relay_id, req.purge),
        });
    }

    let store = RelayStore::open_writable(env.state_dir, env.home_dir).map_err(map_store_err)?;
    let Some(_guard) = store
        .acquire_relay_lock(&req.relay_id, remaining_ms(env.deadline))
        .map_err(|c| RelayOpError::new(3, c, format!("relay lock failed: {c}")))?
    else {
        return Err(RelayOpError::new(75, "lock_busy", "relay lock busy"));
    };
    let Some(mut rec) = store
        .read_relay(&req.relay_id)
        .map_err(|c| RelayOpError::new(3, c, format!("failed reading relay: {c}")))?
    else {
        return Err(RelayOpError::new(2, "relay_not_found", "relay not found"));
    };
    let had_pending_op = rec.pending_op.is_some();
    let mut pending_marker: Option<AutomationCleanupMarker> = None;
    if let Some(ref pend) = rec.pending_op {
        if !req.force {
            return Err(RelayOpError::new(
                4,
                "pending_op_unresolved",
                "unresolved pending_op; resolve first or pass --force",
            ));
        }
        if let Some(ref aid) = pend.automation_id {
            pending_marker = Some(AutomationCleanupMarker {
                automation_id: aid.clone(),
                relay_id: rec.relay_id.clone(),
                chain_instance_id: rec.chain_instance_id.clone(),
                hop_seq: pend.expected_hop_seq,
                stage: CleanupStage::AbortedNotRunPendingRemove,
                run_id: pend.automation_run_id.clone(),
                created_at_ms: pend.started_at_ms,
            });
        }
    }
    // Must succeed BEFORE clearing pending_op, unlinking relays/<relay_id>.json, or writing cleanup marker.
    sync_relay_history_under_lock(
        &store,
        &rec,
        HistorySyncKind::Clear {
            reason: req.reason.as_deref(),
            had_pending_op,
        },
        env.now_ms,
    )
    .map_err(|e| RelayOpError::new(3, "state_write_failed", e))?;
    if req.purge {
        store
            .delete_relay_file(&req.relay_id)
            .map_err(|e| RelayOpError::new(3, "state_write_failed", e))?;
    } else {
        commit_terminal_status(
            &mut rec,
            RelayStatus::Cleared,
            req.reason.clone(),
            env.now_ms,
        );
        store
            .write_relay(&rec)
            .map_err(|e| RelayOpError::new(3, "state_write_failed", e))?;
    }
    let mut cleanup_marker_warning = false;
    if let Some(marker) = pending_marker
        && let Err(e) = store.write_cleanup_marker(&marker)
    {
        eprintln!("[warn] orca-bot-relay clear cleanup marker write failed: {e}");
        cleanup_marker_warning = true;
    }
    let mut out_json = json!({
        "ok": true,
        "action": "clear",
        "relayId": req.relay_id,
        "purged": req.purge,
        "status": if req.purge { "purged" } else { "cleared" },
    });
    if cleanup_marker_warning && let Some(obj) = out_json.as_object_mut() {
        obj.insert("cleanupMarkerWarning".to_string(), json!(true));
    }
    Ok(RelayOpOutput {
        json: out_json,
        text: format!(
            "ok=true action=clear relay={} purged={}",
            req.relay_id, req.purge
        ),
    })
}

fn summarize_record(rec: &RelayRecord) -> Value {
    let pending = rec.pending_op.as_ref().map(|p| {
        json!({
            "opKind": p.op_kind.as_str(),
            "expectedHopSeq": p.expected_hop_seq,
            "toBot": p.to_bot,
            "targetChatId": p.target_chat_id,
            "startedAtMs": p.started_at_ms,
            "hasServerRequestId": p.server_request_id.is_some(),
            "hasAutomationId": p.automation_id.is_some(),
        })
    });
    json!({
        "relayId": rec.relay_id,
        "chainInstanceId": rec.chain_instance_id,
        "issue": rec.issue,
        "project": rec.project,
        "status": rec.status.as_str(),
        "activeHopSeq": rec.active_hop_seq,
        "activeBot": rec.active_bot,
        "activeChatId": rec.active_chat_id,
        "hasPendingOp": rec.pending_op.is_some(),
        "pendingOp": pending,
        "hopCount": rec.hops.len(),
        "updatedAtMs": rec.updated_at_ms,
    })
}

pub fn run_status(env: &RelayOpEnv<'_>, req: &StatusReq) -> Result<RelayOpOutput, RelayOpError> {
    if let Some(ref rid) = req.relay_id {
        validate_relay_id(rid).map_err(|c| RelayOpError::new(2, c, "invalid --relay-id"))?;
    }
    if !verify_strictly_under_home(env.state_dir, env.home_dir) {
        return Err(RelayOpError::new(
            2,
            "invalid_state_dir",
            "relay state dir must be strictly under $HOME",
        ));
    }
    let records = match read_relay_snapshot_readonly(env.state_dir) {
        RelaySnapshot::Authoritative { records, .. } => records,
        RelaySnapshot::Unavailable(code) => {
            return Err(RelayOpError::new(
                3,
                code,
                format!("relay state unavailable: {code}"),
            ));
        }
    };
    if let Some(ref rid) = req.relay_id {
        let Some(rec) = records.into_iter().find(|r| &r.relay_id == rid) else {
            return Err(RelayOpError::new(2, "relay_not_found", "relay not found"));
        };
        let mut obj = summarize_record(&rec);
        obj["ok"] = json!(true);
        let text = format!(
            "relay={} inst={} status={} hop={} bot={} pending={}",
            rec.relay_id,
            rec.chain_instance_id,
            rec.status.as_str(),
            rec.active_hop_seq,
            rec.active_bot,
            rec.pending_op.is_some()
        );
        return Ok(RelayOpOutput { json: obj, text });
    }
    let filtered: Vec<Value> = records
        .iter()
        .filter(|r| !req.active_only || is_live_relay_record(r, env.now_ms))
        .map(summarize_record)
        .collect();
    let count = filtered.len();
    Ok(RelayOpOutput {
        json: json!({
            "ok": true,
            "action": "status",
            "count": count,
            "relays": filtered,
        }),
        text: format!("ok=true relays={count}"),
    })
}

pub fn run_gc(
    env: &RelayOpEnv<'_>,
    req: &GcReq,
    transport: &dyn RelayOrcaTransport,
) -> Result<RelayOpOutput, RelayOpError> {
    if !verify_strictly_under_home(env.state_dir, env.home_dir) {
        return Err(RelayOpError::new(
            2,
            "invalid_state_dir",
            "relay state dir must be strictly under $HOME",
        ));
    }
    if req.dry_run {
        let RelaySnapshot::Authoritative { records, .. } =
            read_relay_snapshot_readonly(env.state_dir)
        else {
            return Err(RelayOpError::new(
                3,
                "relay_state_unavailable",
                "relay state unavailable",
            ));
        };
        let exp_relays = records
            .iter()
            .filter(|r| {
                r.pending_op.is_none()
                    && matches!(
                        r.status,
                        RelayStatus::Completed
                            | RelayStatus::PausedNeedsHuman
                            | RelayStatus::Cleared
                    )
                    && env.now_ms.saturating_sub(r.updated_at_ms) > RELAY_TERMINAL_GC_TTL_MS
            })
            .count();
        let markers = read_cleanup_markers_readonly(env.state_dir).len();
        return Ok(RelayOpOutput {
            json: json!({
                "ok": true,
                "action": "gc",
                "dryRun": true,
                "candidateTerminalRelays": exp_relays,
                "candidateCleanupMarkers": markers,
            }),
            text: format!("dry-run gc terminal={exp_relays} markers={markers}"),
        });
    }
    let store = RelayStore::open_writable(env.state_dir, env.home_dir).map_err(map_store_err)?;
    let Some(_cguard) = store
        .acquire_cleanup_lock(remaining_ms(env.deadline))
        .map_err(|c| RelayOpError::new(3, c, format!("cleanup lock failed: {c}")))?
    else {
        return Err(RelayOpError::new(75, "lock_busy", "cleanup lock busy"));
    };
    let sweep = sweep_cleanup_markers(&store, None, transport, env.now_ms, env.deadline);
    let term = store.gc_terminal_relays(env.now_ms);
    let _history_removed = gc_history_instances(&store, env.now_ms);
    Ok(RelayOpOutput {
        json: json!({
            "ok": true,
            "action": "gc",
            "markersRemoved": sweep.removed,
            "markersCommitted": sweep.committed,
            "markersAborted": sweep.aborted,
            "markersKept": sweep.kept,
            "markersSkippedBusy": sweep.skipped_busy,
            "terminalChecked": term.checked,
            "terminalRemoved": term.removed,
            "terminalSkippedBusy": term.skipped_busy,
        }),
        text: format!(
            "ok=true action=gc markers_removed={} terminal_removed={}",
            sweep.removed, term.removed
        ),
    })
}
