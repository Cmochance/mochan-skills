//! Relay terminal transitions (`complete` and `pause`) with unresolved-pending precedence.

use super::{
    MAX_TEXT_CHARS, RelayOpEnv, RelayOpError, RelayOpOutput, TerminalReq, commit_terminal_status,
    effective_caller, enforce_hop_fencing, map_store_err, pending_unconfirmed_err, remaining_ms,
};
use crate::fs_guard::verify_strictly_under_home;
use crate::hash::sha256_hex;
use crate::orca_cli::{AgentSendReq, SendCallResult};
use crate::relay_history::{HistorySyncKind, sync_relay_history_under_lock};
use crate::relay_model::{
    PendingOpKind, PendingOpStage, PendingRelayOp, RelayRecord, RelayStatus,
    format_terminal_prompt, validate_body_text, validate_chain_instance_id, validate_relay_id,
    validate_single_line_text,
};
use crate::relay_store::{
    DiskRelayRecordWriter, RelayRecordWriter, RelaySnapshot, RelayStore,
    read_relay_snapshot_readonly,
};
use crate::relay_transport::RelayOrcaTransport;
use serde_json::json;

fn terminal_ok_output(
    action: &str,
    rec: &RelayRecord,
    already: bool,
    dry_run: bool,
) -> RelayOpOutput {
    let mut obj = json!({
        "ok": true,
        "action": action,
        "relayId": rec.relay_id,
        "chainInstanceId": rec.chain_instance_id,
        "status": rec.status.as_str(),
        "hopSeq": rec.active_hop_seq,
        "alreadyInTargetStatus": already,
    });
    if dry_run {
        obj["dryRun"] = json!(true);
    }
    let text = format!(
        "ok=true action={action} relay={} status={} already={already}",
        rec.relay_id,
        rec.status.as_str()
    );
    RelayOpOutput { json: obj, text }
}

pub fn run_complete(
    env: &RelayOpEnv<'_>,
    req: &TerminalReq,
    transport: &dyn RelayOrcaTransport,
) -> Result<RelayOpOutput, RelayOpError> {
    run_complete_with_writer(env, req, transport, &DiskRelayRecordWriter)
}

pub fn run_complete_with_writer(
    env: &RelayOpEnv<'_>,
    req: &TerminalReq,
    transport: &dyn RelayOrcaTransport,
    writer: &dyn RelayRecordWriter,
) -> Result<RelayOpOutput, RelayOpError> {
    run_terminal_op(
        env,
        req,
        RelayStatus::Completed,
        PendingOpKind::CompleteNotice,
        "complete",
        transport,
        writer,
    )
}

pub fn run_pause(
    env: &RelayOpEnv<'_>,
    req: &TerminalReq,
    transport: &dyn RelayOrcaTransport,
) -> Result<RelayOpOutput, RelayOpError> {
    run_pause_with_writer(env, req, transport, &DiskRelayRecordWriter)
}

pub fn run_pause_with_writer(
    env: &RelayOpEnv<'_>,
    req: &TerminalReq,
    transport: &dyn RelayOrcaTransport,
    writer: &dyn RelayRecordWriter,
) -> Result<RelayOpOutput, RelayOpError> {
    run_terminal_op(
        env,
        req,
        RelayStatus::PausedNeedsHuman,
        PendingOpKind::PauseNotice,
        "pause",
        transport,
        writer,
    )
}

#[allow(clippy::too_many_lines)]
fn run_terminal_op(
    env: &RelayOpEnv<'_>,
    req: &TerminalReq,
    target_status: RelayStatus,
    pending_kind: PendingOpKind,
    action: &str,
    transport: &dyn RelayOrcaTransport,
    writer: &dyn RelayRecordWriter,
) -> Result<RelayOpOutput, RelayOpError> {
    validate_relay_id(&req.relay_id).map_err(|c| RelayOpError::new(2, c, "invalid --relay-id"))?;
    if let Some(ref inst) = req.expected_inst {
        validate_chain_instance_id(inst)
            .map_err(|c| RelayOpError::new(2, c, "invalid --expected-inst"))?;
    }
    if let Some(ref s) = req.subject {
        validate_single_line_text(s, MAX_TEXT_CHARS)
            .map_err(|c| RelayOpError::new(2, c, "invalid --subject"))?;
    }
    if let Some(ref r) = req.reason {
        validate_single_line_text(r, MAX_TEXT_CHARS)
            .map_err(|c| RelayOpError::new(2, c, "invalid --reason"))?;
    }
    if req.silent && req.body.is_some() {
        return Err(RelayOpError::new(
            2,
            "invalid_body_mode",
            "--silent cannot be combined with --body/--body-file",
        ));
    }
    if !req.silent {
        let Some(ref b) = req.body else {
            return Err(RelayOpError::new(
                2,
                "missing_body_or_silent",
                "must pass --body, --body-file, or --silent",
            ));
        };
        validate_body_text(b).map_err(|c| RelayOpError::new(2, c, "invalid --body"))?;
    }
    let caller = effective_caller(
        req.from_chat.as_deref(),
        env.ambient_caller_chat_id.as_deref(),
    )?;
    if !verify_strictly_under_home(env.state_dir, env.home_dir) {
        return Err(RelayOpError::new(
            2,
            "invalid_state_dir",
            "relay state dir must be strictly under $HOME",
        ));
    }

    let (store_opt, _guard, rec_opt) = if req.dry_run {
        match read_relay_snapshot_readonly(env.state_dir) {
            RelaySnapshot::Unavailable(c) => {
                return Err(RelayOpError::new(
                    3,
                    c,
                    format!("relay state unavailable: {c}"),
                ));
            }
            RelaySnapshot::Authoritative { records, .. } => (
                None,
                None,
                records.into_iter().find(|r| r.relay_id == req.relay_id),
            ),
        }
    } else {
        let store =
            RelayStore::open_writable(env.state_dir, env.home_dir).map_err(map_store_err)?;
        let Some(g) = store
            .acquire_relay_lock(&req.relay_id, remaining_ms(env.deadline))
            .map_err(|c| RelayOpError::new(3, c, format!("relay lock failed: {c}")))?
        else {
            return Err(RelayOpError::new(75, "lock_busy", "relay lock busy"));
        };
        let r = store
            .read_relay(&req.relay_id)
            .map_err(|c| RelayOpError::new(3, c, format!("failed reading relay: {c}")))?;
        (Some(store), Some(g), r)
    };

    let Some(mut rec) = rec_opt else {
        return Err(RelayOpError::new(2, "relay_not_found", "relay not found"));
    };

    enforce_hop_fencing(
        &rec,
        caller.as_deref(),
        req.expected_hop,
        req.expected_inst.as_deref(),
    )?;

    let subject = req
        .subject
        .clone()
        .unwrap_or_else(|| format!("[{}] {}", rec.issue, target_status.as_str()));

    // Unresolved pending_op blocks --silent AND idempotency after hop fencing!
    if let Some(mut pend) = rec.pending_op.clone() {
        if req.silent {
            return Err(RelayOpError::new(
                4,
                "pending_op_unresolved",
                "cannot run --silent terminal update while pending_op is unresolved",
            ));
        }
        let prompt = format_terminal_prompt(
            &rec.relay_id,
            &rec.chain_instance_id,
            rec.active_hop_seq,
            target_status,
            &rec.issue,
            &rec.active_bot,
            &rec.active_chat_id,
            &subject,
            req.body.as_deref().unwrap_or(""),
        );
        let env_sha = sha256_hex(prompt.as_bytes());
        if pend.op_kind != pending_kind
            || pend.expected_hop_seq != rec.active_hop_seq
            || pend.envelope_sha256 != env_sha
        {
            return Err(RelayOpError::new(
                4,
                "pending_op_conflict",
                "existing unresolved pending_op conflicts with terminal request",
            ));
        }
        if req.dry_run {
            return Ok(terminal_ok_output(action, &rec, false, true));
        }
        let store = store_opt.as_ref().ok_or_else(|| {
            RelayOpError::new(
                3,
                "internal_invariant",
                "missing store or pending op in write path",
            )
        })?;
        let Some(rid) = pend.server_request_id.clone() else {
            return Err(pending_unconfirmed_err(
                &rec.relay_id,
                &pend,
                "prior notice outcome unknown without request id; run resolve-pending",
            ));
        };
        let recipient = format!("orca_session_id:{}", rec.root_coordinator_session_id);
        return match transport.send_agent_message(
            &AgentSendReq {
                recipient: &recipient,
                body_text: &prompt,
                retry_request_id: Some(&rid),
            },
            env.deadline,
        ) {
            SendCallResult::Delivered { .. } => {
                let term_reason = pend.terminal_reason.clone();
                commit_terminal_status(&mut rec, target_status, pend.terminal_reason, env.now_ms);
                writer
                    .write_relay(store, &rec)
                    .map_err(|e| RelayOpError::new(3, "state_write_failed", e))?;
                let hkind = if target_status == RelayStatus::Completed {
                    HistorySyncKind::Complete {
                        reason: term_reason.as_deref(),
                        body: req.body.as_deref(),
                    }
                } else {
                    HistorySyncKind::Pause {
                        reason: term_reason.as_deref(),
                        body: req.body.as_deref(),
                    }
                };
                if let Err(e) = sync_relay_history_under_lock(store, &rec, hkind, env.now_ms) {
                    eprintln!("[warn] orca-bot-relay history sync failed (non-fatal): {e}");
                }
                Ok(terminal_ok_output(action, &rec, false, false))
            }
            SendCallResult::NotDispatched { summary, .. } => Err(pending_unconfirmed_err(
                &rec.relay_id,
                &pend,
                format!("replay not dispatched ({summary}); retry or run resolve-pending"),
            )),
            SendCallResult::TerminalRejected { summary, .. }
            | SendCallResult::CompatibilityFallback { summary, .. } => {
                pend.server_request_id = None;
                rec.pending_op = Some(pend.clone());
                rec.updated_at_ms = env.now_ms;
                writer.write_relay(store, &rec).map_err(|e| {
                    RelayOpError::new(
                        3,
                        "state_write_failed",
                        format!("failed persisting pending_op update; inspect relay state: {e}"),
                    )
                })?;
                Err(pending_unconfirmed_err(
                    &rec.relay_id,
                    &pend,
                    format!("replay rejected ({summary}); run resolve-pending"),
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
                    writer.write_relay(store, &rec).map_err(|e| {
                        RelayOpError::new(
                            3,
                            "state_write_failed",
                            format!(
                                "failed persisting ambiguous pending_op; inspect relay state: {e}"
                            ),
                        )
                    })?;
                }
                Err(pending_unconfirmed_err(&rec.relay_id, &pend, summary))
            }
        };
    }

    if rec.status == target_status {
        return Ok(terminal_ok_output(action, &rec, true, req.dry_run));
    }
    if matches!(rec.status, RelayStatus::Initializing | RelayStatus::Cleared)
        || (rec.status == RelayStatus::Completed && target_status == RelayStatus::PausedNeedsHuman)
    {
        return Err(RelayOpError::new(
            4,
            "relay_terminal_immutable",
            "cannot transition relay from its current status",
        ));
    }

    if req.dry_run {
        return Ok(terminal_ok_output(action, &rec, false, true));
    }
    let store = store_opt.as_ref().ok_or_else(|| {
        RelayOpError::new(
            3,
            "internal_invariant",
            "missing store or pending op in write path",
        )
    })?;
    if req.silent {
        commit_terminal_status(&mut rec, target_status, req.reason.clone(), env.now_ms);
        writer
            .write_relay(store, &rec)
            .map_err(|e| RelayOpError::new(3, "state_write_failed", e))?;
        let hkind = if target_status == RelayStatus::Completed {
            HistorySyncKind::Complete {
                reason: req.reason.as_deref(),
                body: None,
            }
        } else {
            HistorySyncKind::Pause {
                reason: req.reason.as_deref(),
                body: None,
            }
        };
        if let Err(e) = sync_relay_history_under_lock(store, &rec, hkind, env.now_ms) {
            eprintln!("[warn] orca-bot-relay history sync failed (non-fatal): {e}");
        }
        return Ok(terminal_ok_output(action, &rec, false, false));
    }

    let prompt = format_terminal_prompt(
        &rec.relay_id,
        &rec.chain_instance_id,
        rec.active_hop_seq,
        target_status,
        &rec.issue,
        &rec.active_bot,
        &rec.active_chat_id,
        &subject,
        req.body.as_deref().unwrap_or(""),
    );
    let pend = PendingRelayOp {
        op_kind: pending_kind,
        stage: PendingOpStage::ExternalInFlight,
        expected_hop_seq: rec.active_hop_seq,
        from_role: rec.active_bot.clone(),
        from_chat_id: caller,
        to_bot: None,
        target_chat_id: Some(rec.root_coordinator_session_id.clone()),
        subject,
        terminal_reason: req.reason.clone(),
        envelope_sha256: sha256_hex(prompt.as_bytes()),
        baseline_turn_at_ms: None,
        baseline_turn_state: None,
        started_at_ms: env.now_ms,
        server_request_id: None,
        automation_id: None,
        automation_run_id: None,
    };
    rec.pending_op = Some(pend.clone());
    rec.updated_at_ms = env.now_ms;
    writer
        .write_relay(store, &rec)
        .map_err(|e| RelayOpError::new(3, "state_write_failed", e))?;

    let recipient = format!("orca_session_id:{}", rec.root_coordinator_session_id);
    match transport.send_agent_message(
        &AgentSendReq {
            recipient: &recipient,
            body_text: &prompt,
            retry_request_id: None,
        },
        env.deadline,
    ) {
        SendCallResult::Delivered { .. } => {
            commit_terminal_status(&mut rec, target_status, req.reason.clone(), env.now_ms);
            writer
                .write_relay(store, &rec)
                .map_err(|e| RelayOpError::new(3, "state_write_failed", e))?;
            let hkind = if target_status == RelayStatus::Completed {
                HistorySyncKind::Complete {
                    reason: req.reason.as_deref(),
                    body: req.body.as_deref(),
                }
            } else {
                HistorySyncKind::Pause {
                    reason: req.reason.as_deref(),
                    body: req.body.as_deref(),
                }
            };
            if let Err(e) = sync_relay_history_under_lock(store, &rec, hkind, env.now_ms) {
                eprintln!("[warn] orca-bot-relay history sync failed (non-fatal): {e}");
            }
            Ok(terminal_ok_output(action, &rec, false, false))
        }
        SendCallResult::NotDispatched { summary, .. } => {
            rec.pending_op = None;
            rec.updated_at_ms = env.now_ms;
            writer.write_relay(store, &rec).map_err(|e| {
                RelayOpError::new(
                    3,
                    "state_write_failed",
                    format!("rollback write failed; inspect relay state: {e}"),
                )
            })?;
            Err(RelayOpError::new(4, "agent_send_not_dispatched", summary))
        }
        SendCallResult::TerminalRejected { summary, .. }
        | SendCallResult::CompatibilityFallback { summary, .. } => {
            rec.pending_op = None;
            rec.updated_at_ms = env.now_ms;
            writer.write_relay(store, &rec).map_err(|e| {
                RelayOpError::new(
                    3,
                    "state_write_failed",
                    format!("rollback write failed; inspect relay state: {e}"),
                )
            })?;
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
            writer.write_relay(store, &rec).map_err(|e| {
                RelayOpError::new(
                    3,
                    "state_write_failed",
                    format!("failed persisting ambiguous pending_op; inspect relay state: {e}"),
                )
            })?;
            Err(pending_unconfirmed_err(&rec.relay_id, &saved, summary))
        }
    }
}
