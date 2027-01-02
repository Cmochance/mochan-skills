//! Private execution helpers for `dispatch`: `agent_send`, `automation_new`,
//! automation polling/cleanup, and pending-dispatch recovery.

use super::super::{
    DispatchReq, RelayOpEnv, RelayOpError, RelayOpOutput, acquire_target_lock,
    check_cross_relay_chat_conflict, commit_agent_send_hop, lookup_valid_target_chat,
    pending_unconfirmed_err,
};
use crate::orca_cli::{AgentSendReq, SendCallResult};
use crate::relay_history::{HistorySyncKind, sync_relay_history_under_lock};
use crate::relay_model::{
    PendingOpKind, PendingOpStage, PendingRelayOp, RelayChannel, RelayRecord,
};
use crate::relay_store::{AutomationCleanupMarker, CleanupStage, RelayRecordWriter, RelayStore};
use crate::relay_transport::{
    AutoCallResult, AutoCreateReq, RelayOrcaTransport, RunPollVerdict,
    abort_pending_or_purge_empty_init, commit_pending_automation_hop,
    poll_automation_until_settled, step0_sweep_other_relays, try_remove_with_grace,
};
use serde_json::json;

fn missing_write_ctx() -> RelayOpError {
    RelayOpError::new(
        3,
        "internal_invariant",
        "missing store or pending op in write path",
    )
}

fn rollback_write_err(e: String) -> RelayOpError {
    RelayOpError::new(
        3,
        "state_write_failed",
        format!("rollback or pending state write failed; inspect relay state: {e}"),
    )
}

pub(super) fn dispatch_success_output(
    rec: &RelayRecord,
    channel: RelayChannel,
    launch_hints_applied: bool,
    dry_run: bool,
) -> RelayOpOutput {
    let mut obj = json!({
        "ok": true,
        "action": "dispatch",
        "relayId": rec.relay_id,
        "chainInstanceId": rec.chain_instance_id,
        "status": rec.status.as_str(),
        "hopSeq": rec.active_hop_seq,
        "toBot": rec.active_bot,
        "chatSessionId": rec.active_chat_id,
        "channel": channel.as_str(),
        "launchHintsApplied": launch_hints_applied,
    });
    if dry_run {
        obj["dryRun"] = json!(true);
    }
    let text = format!(
        "ok=true action=dispatch relay={} hop={} to={} chat={} channel={}",
        rec.relay_id,
        rec.active_hop_seq,
        rec.active_bot,
        rec.active_chat_id,
        channel.as_str()
    );
    RelayOpOutput { json: obj, text }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_agent_send(
    env: &RelayOpEnv<'_>,
    req: &DispatchReq,
    store_opt: Option<&RelayStore>,
    writer: &dyn RelayRecordWriter,
    rec: &mut RelayRecord,
    dry_run_records: &[RelayRecord],
    target_uuid: &str,
    next_hop_seq: u32,
    from_role: String,
    caller: Option<String>,
    prompt: &str,
    env_sha: String,
    transport: &dyn RelayOrcaTransport,
) -> Result<RelayOpOutput, RelayOpError> {
    if target_uuid == rec.root_coordinator_session_id {
        return Err(RelayOpError::new(
            2,
            "root_session_conflict",
            "target chat cannot equal root session",
        ));
    }
    let chat_row = lookup_valid_target_chat(transport, &req.to_bot, target_uuid, env.deadline)?;
    if req.dry_run {
        check_cross_relay_chat_conflict(dry_run_records, &rec.relay_id, target_uuid, env.now_ms)?;
        return Ok(RelayOpOutput {
            json: json!({
                "ok": true,
                "action": "dispatch",
                "dryRun": true,
                "relayId": rec.relay_id,
                "chainInstanceId": rec.chain_instance_id,
                "hopSeq": next_hop_seq,
                "toBot": req.to_bot,
                "chatSessionId": target_uuid,
                "channel": RelayChannel::AgentSend.as_str(),
                "launchHintsApplied": false,
            }),
            text: format!(
                "dry-run dispatch relay={} hop={} to={} chat={} channel=agent_send",
                rec.relay_id, next_hop_seq, req.to_bot, target_uuid
            ),
        });
    }
    let store = store_opt.ok_or_else(missing_write_ctx)?;
    let baseline_at = chat_row
        .last_turn
        .as_ref()
        .and_then(|lt| lt.at)
        .filter(|&at| at > 0);
    let baseline_state = chat_row
        .last_turn
        .as_ref()
        .map(|lt| lt.state.clone())
        .filter(|s| !s.is_empty());
    let pend = PendingRelayOp {
        op_kind: PendingOpKind::DispatchAgentSend,
        stage: PendingOpStage::ExternalInFlight,
        expected_hop_seq: next_hop_seq,
        from_role,
        from_chat_id: caller,
        to_bot: Some(req.to_bot.clone()),
        target_chat_id: Some(target_uuid.to_string()),
        subject: req.subject.clone(),
        terminal_reason: None,
        envelope_sha256: env_sha,
        baseline_turn_at_ms: baseline_at,
        baseline_turn_state: baseline_state,
        started_at_ms: env.now_ms,
        server_request_id: None,
        automation_id: None,
        automation_run_id: None,
    };

    {
        let _tguard = acquire_target_lock(store, target_uuid, env.deadline)?;
        let all = store
            .list_relay_records_strict()
            .map_err(|c| RelayOpError::new(3, c, format!("failed listing relays: {c}")))?;
        check_cross_relay_chat_conflict(&all, &rec.relay_id, target_uuid, env.now_ms)?;
        rec.pending_op = Some(pend.clone());
        rec.updated_at_ms = env.now_ms;
        writer
            .write_relay(store, rec)
            .map_err(|e| RelayOpError::new(3, "state_write_failed", e))?;
    }

    let recipient = format!("orca_session_id:{target_uuid}");
    match transport.send_agent_message(
        &AgentSendReq {
            recipient: &recipient,
            body_text: prompt,
            retry_request_id: None,
        },
        env.deadline,
    ) {
        SendCallResult::Delivered { receipt_id } => {
            let cid = commit_agent_send_hop(rec, receipt_id, env.now_ms)
                .map_err(|c| RelayOpError::new(3, c, "commit state invariant failed"))?;
            if let Err(e) = writer.write_relay(store, rec) {
                return Err(RelayOpError::new(3, "state_write_failed", e)
                    .with_field("deliveredChatSessionId", json!(cid)));
            }
            if let Err(e) = sync_relay_history_under_lock(
                store,
                rec,
                HistorySyncKind::Dispatch {
                    body: Some(&req.body),
                },
                env.now_ms,
            ) {
                eprintln!("[warn] orca-bot-relay history sync failed (non-fatal): {e}");
            }
            Ok(dispatch_success_output(
                rec,
                RelayChannel::AgentSend,
                false,
                false,
            ))
        }
        SendCallResult::NotDispatched { summary, .. } => {
            abort_pending_or_purge_empty_init(store, writer, rec, env.now_ms)
                .map_err(rollback_write_err)?;
            Err(RelayOpError::new(4, "agent_send_not_dispatched", summary))
        }
        SendCallResult::TerminalRejected { summary, .. }
        | SendCallResult::CompatibilityFallback { summary, .. } => {
            abort_pending_or_purge_empty_init(store, writer, rec, env.now_ms)
                .map_err(rollback_write_err)?;
            Err(RelayOpError::new(4, "agent_send_rejected", summary))
        }
        SendCallResult::Ambiguous {
            server_request_id,
            summary,
            ..
        } => {
            if let Some(ref mut p) = rec.pending_op {
                p.server_request_id = server_request_id;
            }
            let saved = rec.pending_op.clone().unwrap_or(pend);
            writer.write_relay(store, rec).map_err(rollback_write_err)?;
            Err(pending_unconfirmed_err(&rec.relay_id, &saved, summary))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_automation_new(
    env: &RelayOpEnv<'_>,
    req: &DispatchReq,
    store_opt: Option<&RelayStore>,
    writer: &dyn RelayRecordWriter,
    rec: &mut RelayRecord,
    next_hop_seq: u32,
    from_role: String,
    caller: Option<String>,
    prompt: &str,
    env_sha: String,
    has_launch_hints: bool,
    transport: &dyn RelayOrcaTransport,
) -> Result<RelayOpOutput, RelayOpError> {
    if req.dry_run {
        return Ok(RelayOpOutput {
            json: json!({
                "ok": true,
                "action": "dispatch",
                "dryRun": true,
                "relayId": rec.relay_id,
                "chainInstanceId": rec.chain_instance_id,
                "hopSeq": next_hop_seq,
                "toBot": req.to_bot,
                "channel": RelayChannel::AutomationNew.as_str(),
                "launchHintsApplied": has_launch_hints,
            }),
            text: format!(
                "dry-run dispatch relay={} hop={} to={} channel=automation_new",
                rec.relay_id, next_hop_seq, req.to_bot
            ),
        });
    }
    let store = store_opt.ok_or_else(missing_write_ctx)?;
    step0_sweep_other_relays(store, &rec.relay_id, transport, env.now_ms, env.deadline);
    let auto_name = format!("relay-{}-h{next_hop_seq}", rec.relay_id);
    let auto_id = match transport.create_disabled_automation(
        &AutoCreateReq {
            bot_name: &req.to_bot,
            name: &auto_name,
            prompt,
            agent: req.agent.as_deref(),
            model: req.model.as_deref(),
            effort: req.effort.as_deref(),
        },
        env.deadline,
    ) {
        AutoCallResult::Ok(id) => id,
        AutoCallResult::NotDispatched { summary, .. } => {
            return Err(RelayOpError::new(
                4,
                "automation_create_not_dispatched",
                summary,
            ));
        }
        AutoCallResult::Rejected { summary, .. } => {
            return Err(RelayOpError::new(4, "automation_create_rejected", summary));
        }
        AutoCallResult::Ambiguous { summary, .. } => {
            return Err(RelayOpError::new(4, "automation_create_ambiguous", summary));
        }
    };

    let mut marker = AutomationCleanupMarker {
        automation_id: auto_id.clone(),
        relay_id: rec.relay_id.clone(),
        chain_instance_id: rec.chain_instance_id.clone(),
        hop_seq: next_hop_seq,
        stage: CleanupStage::RunOutcomeUnknown,
        run_id: None,
        created_at_ms: env.now_ms,
    };
    if let Err(e) = store.write_cleanup_marker(&marker) {
        let _ = try_remove_with_grace(transport, &auto_id, env.deadline);
        return Err(RelayOpError::new(3, "state_write_failed", e));
    }

    let pend = PendingRelayOp {
        op_kind: PendingOpKind::DispatchAutomationNew,
        stage: PendingOpStage::ExternalInFlight,
        expected_hop_seq: next_hop_seq,
        from_role,
        from_chat_id: caller,
        to_bot: Some(req.to_bot.clone()),
        target_chat_id: None,
        subject: req.subject.clone(),
        terminal_reason: None,
        envelope_sha256: env_sha,
        baseline_turn_at_ms: None,
        baseline_turn_state: None,
        started_at_ms: env.now_ms,
        server_request_id: None,
        automation_id: Some(auto_id.clone()),
        automation_run_id: None,
    };
    rec.pending_op = Some(pend.clone());
    rec.updated_at_ms = env.now_ms;
    if let Err(e) = writer.write_relay(store, rec) {
        if try_remove_with_grace(transport, &auto_id, env.deadline) {
            let _ = store.delete_cleanup_marker(&auto_id);
        } else {
            marker.stage = CleanupStage::AbortedNotRunPendingRemove;
            let _ = store.write_cleanup_marker(&marker);
        }
        return Err(RelayOpError::new(3, "state_write_failed", e));
    }

    let run_id = match transport.run_automation(&auto_id, env.deadline) {
        AutoCallResult::Ok(rid) => rid,
        AutoCallResult::NotDispatched { summary, .. }
        | AutoCallResult::Rejected { summary, .. } => {
            if try_remove_with_grace(transport, &auto_id, env.deadline) {
                let _ = store.delete_cleanup_marker(&auto_id);
            } else {
                marker.stage = CleanupStage::AbortedNotRunPendingRemove;
                let _ = store.write_cleanup_marker(&marker);
            }
            abort_pending_or_purge_empty_init(store, writer, rec, env.now_ms)
                .map_err(rollback_write_err)?;
            return Err(RelayOpError::new(4, "automation_run_rejected", summary));
        }
        AutoCallResult::Ambiguous { summary, .. } => {
            return Err(pending_unconfirmed_err(&rec.relay_id, &pend, summary));
        }
    };

    marker.run_id = Some(run_id.clone());
    let _ = store.write_cleanup_marker(&marker);
    if let Some(ref mut p) = rec.pending_op {
        p.automation_run_id = Some(run_id.clone());
    }
    let _ = writer.write_relay(store, rec);

    finish_automation_poll(
        store,
        writer,
        rec,
        &auto_id,
        Some(&run_id),
        Some(&mut marker),
        Some(&req.body),
        transport,
        env,
        has_launch_hints,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_automation_poll(
    store: &RelayStore,
    writer: &dyn RelayRecordWriter,
    rec: &mut RelayRecord,
    auto_id: &str,
    run_id: Option<&str>,
    marker_opt: Option<&mut AutomationCleanupMarker>,
    body: Option<&str>,
    transport: &dyn RelayOrcaTransport,
    env: &RelayOpEnv<'_>,
    has_launch_hints: bool,
) -> Result<RelayOpOutput, RelayOpError> {
    let pend_snapshot = rec.pending_op.clone().ok_or_else(missing_write_ctx)?;
    match poll_automation_until_settled(
        transport,
        auto_id,
        run_id,
        &rec.root_coordinator_session_id,
        env.deadline,
    ) {
        RunPollVerdict::Dispatched {
            chat_session_id,
            run_id: resolved_rid,
        } => {
            {
                let _tguard = acquire_target_lock(store, &chat_session_id, env.deadline)?;
                let all = store
                    .list_relay_records_strict()
                    .map_err(|c| RelayOpError::new(3, c, format!("failed listing relays: {c}")))?;
                check_cross_relay_chat_conflict(&all, &rec.relay_id, &chat_session_id, env.now_ms)?;
                commit_pending_automation_hop(
                    rec,
                    chat_session_id.clone(),
                    Some(resolved_rid),
                    env.now_ms,
                )
                .map_err(|c| RelayOpError::new(3, c, "failed committing automation hop"))?;
                if let Err(e) = writer.write_relay(store, rec) {
                    return Err(RelayOpError::new(3, "state_write_failed", e)
                        .with_field("deliveredChatSessionId", json!(chat_session_id)));
                }
            }
            if let Err(e) = sync_relay_history_under_lock(
                store,
                rec,
                HistorySyncKind::Dispatch { body },
                env.now_ms,
            ) {
                eprintln!("[warn] orca-bot-relay history sync failed (non-fatal): {e}");
            }
            if let Some(m) = marker_opt {
                m.stage = CleanupStage::DispatchedPendingRemove;
                let _ = store.write_cleanup_marker(m);
            } else if let Ok(Some(mut m)) = store.read_cleanup_marker(&format!("{auto_id}.json")) {
                m.stage = CleanupStage::DispatchedPendingRemove;
                let _ = store.write_cleanup_marker(&m);
            }
            if try_remove_with_grace(transport, auto_id, env.deadline) {
                let _ = store.delete_cleanup_marker(auto_id);
            }
            Ok(dispatch_success_output(
                rec,
                RelayChannel::AutomationNew,
                has_launch_hints,
                false,
            ))
        }
        RunPollVerdict::FailedNoChat(detail) => {
            if try_remove_with_grace(transport, auto_id, env.deadline) {
                let _ = store.delete_cleanup_marker(auto_id);
            } else if let Some(m) = marker_opt {
                m.stage = CleanupStage::AbortedNotRunPendingRemove;
                let _ = store.write_cleanup_marker(m);
            }
            abort_pending_or_purge_empty_init(store, writer, rec, env.now_ms)
                .map_err(rollback_write_err)?;
            Err(RelayOpError::new(4, "automation_dispatch_failed", detail))
        }
        RunPollVerdict::Unknown(detail) => Err(pending_unconfirmed_err(
            &rec.relay_id,
            &pend_snapshot,
            detail,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn recover_pending_dispatch(
    store: &RelayStore,
    writer: &dyn RelayRecordWriter,
    rec: &mut RelayRecord,
    mut pend: PendingRelayOp,
    prompt: &str,
    body: Option<&str>,
    transport: &dyn RelayOrcaTransport,
    env: &RelayOpEnv<'_>,
    has_launch_hints: bool,
) -> Result<RelayOpOutput, RelayOpError> {
    match pend.op_kind {
        PendingOpKind::DispatchAutomationNew => {
            let Some(auto_id) = pend.automation_id.clone() else {
                return Err(pending_unconfirmed_err(
                    &rec.relay_id,
                    &pend,
                    "missing automation_id on pending automation dispatch",
                ));
            };
            finish_automation_poll(
                store,
                writer,
                rec,
                &auto_id,
                pend.automation_run_id.as_deref(),
                None,
                body,
                transport,
                env,
                has_launch_hints,
            )
        }
        PendingOpKind::DispatchAgentSend => {
            let Some(rid) = pend.server_request_id.clone() else {
                return Err(pending_unconfirmed_err(
                    &rec.relay_id,
                    &pend,
                    "prior send outcome unknown without request id; verify target chat and run resolve-pending",
                ));
            };
            let Some(target_uuid) = pend.target_chat_id.clone() else {
                return Err(pending_unconfirmed_err(
                    &rec.relay_id,
                    &pend,
                    "missing target_chat_id on pending agent_send",
                ));
            };
            let _tguard = acquire_target_lock(store, &target_uuid, env.deadline)?;
            let all = store
                .list_relay_records_strict()
                .map_err(|c| RelayOpError::new(3, c, format!("failed listing relays: {c}")))?;
            check_cross_relay_chat_conflict(&all, &rec.relay_id, &target_uuid, env.now_ms)?;

            let recipient = format!("orca_session_id:{target_uuid}");
            match transport.send_agent_message(
                &AgentSendReq {
                    recipient: &recipient,
                    body_text: prompt,
                    retry_request_id: Some(&rid),
                },
                env.deadline,
            ) {
                SendCallResult::Delivered { receipt_id } => {
                    let cid = commit_agent_send_hop(rec, receipt_id, env.now_ms)
                        .map_err(|c| RelayOpError::new(3, c, "commit state invariant failed"))?;
                    if let Err(e) = writer.write_relay(store, rec) {
                        return Err(RelayOpError::new(3, "state_write_failed", e)
                            .with_field("deliveredChatSessionId", json!(cid)));
                    }
                    if let Err(e) = sync_relay_history_under_lock(
                        store,
                        rec,
                        HistorySyncKind::Dispatch { body },
                        env.now_ms,
                    ) {
                        eprintln!("[warn] orca-bot-relay history sync failed (non-fatal): {e}");
                    }
                    Ok(dispatch_success_output(
                        rec,
                        RelayChannel::AgentSend,
                        false,
                        false,
                    ))
                }
                SendCallResult::NotDispatched { summary, .. } => Err(pending_unconfirmed_err(
                    &rec.relay_id,
                    &pend,
                    format!(
                        "replay not dispatched ({summary}); retry with same command or run resolve-pending"
                    ),
                )),
                SendCallResult::TerminalRejected { summary, .. }
                | SendCallResult::CompatibilityFallback { summary, .. } => {
                    pend.server_request_id = None;
                    rec.pending_op = Some(pend.clone());
                    rec.updated_at_ms = env.now_ms;
                    writer.write_relay(store, rec).map_err(rollback_write_err)?;
                    Err(pending_unconfirmed_err(
                        &rec.relay_id,
                        &pend,
                        format!(
                            "replay rejected ({summary}); verify target chat and run resolve-pending"
                        ),
                    ))
                }
                SendCallResult::Ambiguous {
                    server_request_id,
                    summary,
                    ..
                } => {
                    if server_request_id.is_some() {
                        pend.server_request_id = server_request_id;
                        rec.pending_op = Some(pend.clone());
                        writer.write_relay(store, rec).map_err(rollback_write_err)?;
                    }
                    Err(pending_unconfirmed_err(&rec.relay_id, &pend, summary))
                }
            }
        }
        _ => Err(RelayOpError::new(
            4,
            "pending_op_conflict",
            "existing pending_op is not a dispatch",
        )),
    }
}
