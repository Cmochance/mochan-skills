//! `dispatch` transaction flow: input validation, fencing, pending-op matching,
//! and routing into dual-channel execution helpers (`relay_ops_dispatch_exec.rs`).

#[path = "relay_ops_dispatch_exec.rs"]
mod exec;

use super::{
    ChatTarget, DispatchReq, MAX_TEXT_CHARS, RelayOpEnv, RelayOpError, RelayOpOutput,
    effective_caller, enforce_hop_fencing, map_store_err, remaining_ms, verify_root_not_bot,
};
use crate::fs_guard::verify_strictly_under_home;
use crate::hash::sha256_hex;
use crate::relay_model::{
    DEFAULT_MONITOR_TTL_SECS, MAX_MONITOR_TTL_SECS, MIN_MONITOR_TTL_SECS, PendingOpKind,
    RELAY_SCHEMA_VERSION, RelayChannel, RelayRecord, RelayStatus, format_dispatch_prompt,
    generate_chain_instance_id, normalize_session_uuid, validate_body_text, validate_bot_or_role,
    validate_chain_instance_id, validate_issue_id, validate_relay_id, validate_single_line_text,
};
use crate::relay_store::{
    DiskRelayRecordWriter, RelayRecordWriter, RelaySnapshot, RelayStore,
    read_relay_snapshot_readonly,
};
use crate::relay_transport::RelayOrcaTransport;
use exec::{dispatch_agent_send, dispatch_automation_new, recover_pending_dispatch};
use serde_json::json;
use std::collections::BTreeMap;

pub fn run_dispatch(
    env: &RelayOpEnv<'_>,
    req: &DispatchReq,
    transport: &dyn RelayOrcaTransport,
) -> Result<RelayOpOutput, RelayOpError> {
    run_dispatch_with_writer(env, req, transport, &DiskRelayRecordWriter)
}

#[allow(clippy::too_many_lines)]
pub fn run_dispatch_with_writer(
    env: &RelayOpEnv<'_>,
    req: &DispatchReq,
    transport: &dyn RelayOrcaTransport,
    writer: &dyn RelayRecordWriter,
) -> Result<RelayOpOutput, RelayOpError> {
    validate_relay_id(&req.relay_id).map_err(|c| RelayOpError::new(2, c, "invalid --relay-id"))?;
    validate_bot_or_role(&req.to_bot).map_err(|c| RelayOpError::new(2, c, "invalid --to-bot"))?;
    validate_single_line_text(&req.subject, MAX_TEXT_CHARS)
        .map_err(|c| RelayOpError::new(2, c, "invalid --subject"))?;
    validate_body_text(&req.body).map_err(|c| RelayOpError::new(2, c, "invalid --body"))?;
    if let Some(ref iss) = req.issue {
        validate_issue_id(iss).map_err(|c| RelayOpError::new(2, c, "invalid --issue"))?;
    }
    if let Some(ref inst) = req.expected_inst {
        validate_chain_instance_id(inst)
            .map_err(|c| RelayOpError::new(2, c, "invalid --expected-inst"))?;
    }
    let norm_root_arg = req
        .root_session
        .as_deref()
        .map(normalize_session_uuid)
        .transpose()
        .map_err(|c| RelayOpError::new(2, c, "invalid --root-session"))?;
    if let Some(ref fr) = req.from_role {
        validate_bot_or_role(fr).map_err(|c| RelayOpError::new(2, c, "invalid --from-role"))?;
    }
    let caller = effective_caller(
        req.from_chat.as_deref(),
        env.ambient_caller_chat_id.as_deref(),
    )?;
    if let Some(ref p) = req.project {
        validate_single_line_text(p, 128)
            .map_err(|c| RelayOpError::new(2, c, "invalid --project"))?;
    }
    if req.agent.as_deref() == Some("bot") {
        return Err(RelayOpError::new(
            2,
            "invalid_agent_hint",
            "--agent bot is forbidden",
        ));
    }
    for hint in [&req.agent, &req.model, &req.effort].into_iter().flatten() {
        validate_single_line_text(hint, 128)
            .map_err(|c| RelayOpError::new(2, c, "invalid launch hint"))?;
    }
    let has_launch_hints = req.agent.is_some() || req.model.is_some() || req.effort.is_some();
    let norm_chat = match &req.chat {
        ChatTarget::Auto => ChatTarget::Auto,
        ChatTarget::New => ChatTarget::New,
        ChatTarget::Existing(raw) => {
            if has_launch_hints {
                return Err(RelayOpError::new(
                    2,
                    "launch_flags_invalid_for_existing_chat",
                    "--agent/--model/--effort cannot be combined with explicit --chat <UUID>",
                ));
            }
            ChatTarget::Existing(
                normalize_session_uuid(raw)
                    .map_err(|c| RelayOpError::new(2, c, "invalid --chat UUID"))?,
            )
        }
    };
    let ttl_secs = req.ttl_secs.unwrap_or(DEFAULT_MONITOR_TTL_SECS);
    if !(MIN_MONITOR_TTL_SECS..=MAX_MONITOR_TTL_SECS).contains(&ttl_secs) {
        return Err(RelayOpError::new(
            2,
            "invalid_ttl_secs",
            "ttl_secs must be within 300..=86400",
        ));
    }
    if !verify_strictly_under_home(env.state_dir, env.home_dir) {
        return Err(RelayOpError::new(
            2,
            "invalid_state_dir",
            "relay state dir must be strictly under $HOME",
        ));
    }

    let (store_opt, _lock_guard, existing_opt, all_records) = if req.dry_run {
        match read_relay_snapshot_readonly(env.state_dir) {
            RelaySnapshot::Unavailable(c) => {
                return Err(RelayOpError::new(
                    3,
                    c,
                    format!("relay state unavailable: {c}"),
                ));
            }
            RelaySnapshot::Authoritative { records, .. } => {
                let ex = records.iter().find(|r| r.relay_id == req.relay_id).cloned();
                (None, None, ex, records)
            }
        }
    } else {
        let store =
            RelayStore::open_writable(env.state_dir, env.home_dir).map_err(map_store_err)?;
        let Some(guard) = store
            .acquire_relay_lock(&req.relay_id, remaining_ms(env.deadline))
            .map_err(|c| RelayOpError::new(3, c, format!("relay lock failed: {c}")))?
        else {
            return Err(RelayOpError::new(
                75,
                "lock_busy",
                "relay lock timed out while another writer held it",
            ));
        };
        let ex = store
            .read_relay(&req.relay_id)
            .map_err(|c| RelayOpError::new(3, c, format!("failed reading relay: {c}")))?;
        (Some(store), Some(guard), ex, Vec::new())
    };

    let (mut rec, is_new_chain) = match existing_opt {
        None => {
            if req.expected_hop.is_some() || req.expected_inst.is_some() {
                return Err(RelayOpError::new(
                    4,
                    "stale_hop_conflict",
                    "cannot specify --expected-hop/--expected-inst on a new relay",
                ));
            }
            let Some(issue) = req.issue.clone() else {
                return Err(RelayOpError::new(
                    2,
                    "missing_issue",
                    "--issue is required for the first hop",
                ));
            };
            let Some(root_uuid) = norm_root_arg else {
                return Err(RelayOpError::new(
                    2,
                    "missing_root_session",
                    "--root-session is required for the first hop",
                ));
            };
            if let ChatTarget::Existing(ref u) = norm_chat
                && u == &root_uuid
            {
                return Err(RelayOpError::new(
                    2,
                    "root_session_conflict",
                    "target chat cannot equal root session",
                ));
            }
            if req.from_role.as_deref().unwrap_or("coordinator") != "coordinator"
                && caller.as_deref() == Some(root_uuid.as_str())
            {
                return Err(RelayOpError::new(
                    2,
                    "root_session_conflict",
                    "non-coordinator from_chat cannot equal root session",
                ));
            }
            verify_root_not_bot(env, &root_uuid, transport)?;
            let inst = generate_chain_instance_id(&req.relay_id, env.now_ms);
            (
                RelayRecord {
                    schema_version: RELAY_SCHEMA_VERSION,
                    relay_id: req.relay_id.clone(),
                    chain_instance_id: inst,
                    issue,
                    project: req.project.clone(),
                    root_coordinator_session_id: root_uuid,
                    status: RelayStatus::Initializing,
                    active_hop_seq: 0,
                    active_bot: String::new(),
                    active_chat_id: String::new(),
                    active_dispatched_at_ms: 0,
                    monitor_ttl_secs: ttl_secs,
                    bot_sessions: BTreeMap::new(),
                    terminal_reason: None,
                    pending_op: None,
                    created_at_ms: env.now_ms,
                    updated_at_ms: env.now_ms,
                    hops: Vec::new(),
                },
                true,
            )
        }
        Some(r) => {
            if let Some(ref iss) = req.issue
                && iss != &r.issue
            {
                return Err(RelayOpError::new(
                    2,
                    "issue_mismatch",
                    "--issue does not match existing relay",
                ));
            }
            if let Some(ref ru) = norm_root_arg
                && ru != &r.root_coordinator_session_id
            {
                return Err(RelayOpError::new(
                    2,
                    "root_session_mismatch",
                    "--root-session does not match existing relay",
                ));
            }
            if matches!(r.status, RelayStatus::Completed | RelayStatus::Cleared)
                || (r.status == RelayStatus::Initializing && r.pending_op.is_none())
            {
                return Err(RelayOpError::new(
                    4,
                    "relay_terminal_immutable",
                    "relay is in an immutable terminal state",
                ));
            }
            if r.hops
                .iter()
                .any(|h| h.to_chat_id == r.root_coordinator_session_id)
                || r.bot_sessions
                    .values()
                    .any(|cid| cid == &r.root_coordinator_session_id)
            {
                return Err(RelayOpError::new(
                    2,
                    "self_referential_root",
                    "relay history or bot_sessions contains root session",
                ));
            }
            enforce_hop_fencing(
                &r,
                caller.as_deref(),
                req.expected_hop,
                req.expected_inst.as_deref(),
            )?;
            (r, false)
        }
    };

    let next_hop_seq = rec.active_hop_seq.saturating_add(1);
    let is_root_caller = caller.as_deref() == Some(rec.root_coordinator_session_id.as_str());
    let from_role = req.from_role.clone().unwrap_or_else(|| {
        if is_new_chain || is_root_caller || rec.active_bot.is_empty() {
            "coordinator".to_string()
        } else {
            rec.active_bot.clone()
        }
    });
    if from_role != "coordinator"
        && caller.as_deref() == Some(rec.root_coordinator_session_id.as_str())
    {
        return Err(RelayOpError::new(
            2,
            "root_session_conflict",
            "non-coordinator role cannot use root session as from_chat",
        ));
    }

    let prompt = format_dispatch_prompt(
        &rec.relay_id,
        &rec.chain_instance_id,
        next_hop_seq,
        &rec.issue,
        &from_role,
        &req.to_bot,
        &rec.root_coordinator_session_id,
        &req.subject,
        &req.body,
    );
    let env_sha = sha256_hex(prompt.as_bytes());

    if let Some(pend) = rec.pending_op.clone() {
        let same_op = matches!(
            pend.op_kind,
            PendingOpKind::DispatchAutomationNew | PendingOpKind::DispatchAgentSend
        ) && pend.expected_hop_seq == next_hop_seq
            && pend.to_bot.as_deref() == Some(req.to_bot.as_str())
            && pend.envelope_sha256 == env_sha
            && match (&pend.op_kind, &norm_chat) {
                (PendingOpKind::DispatchAgentSend, ChatTarget::New) => false,
                (PendingOpKind::DispatchAgentSend, ChatTarget::Existing(u)) => {
                    pend.target_chat_id.as_deref() == Some(u.as_str())
                }
                (PendingOpKind::DispatchAutomationNew, ChatTarget::Existing(_)) => false,
                _ => true,
            };
        if !same_op {
            return Err(RelayOpError::new(
                4,
                "pending_op_conflict",
                "existing unresolved pending_op conflicts with requested dispatch",
            ));
        }
        if req.dry_run {
            let ch = if pend.op_kind == PendingOpKind::DispatchAutomationNew {
                RelayChannel::AutomationNew
            } else {
                RelayChannel::AgentSend
            };
            return Ok(RelayOpOutput {
                json: json!({
                    "ok": true,
                    "action": "dispatch",
                    "dryRun": true,
                    "recovery": true,
                    "relayId": rec.relay_id,
                    "chainInstanceId": rec.chain_instance_id,
                    "hopSeq": next_hop_seq,
                    "toBot": req.to_bot,
                    "channel": ch.as_str(),
                }),
                text: format!(
                    "dry-run recovery dispatch relay={} hop={next_hop_seq}",
                    rec.relay_id
                ),
            });
        }
        let store = store_opt.as_ref().ok_or_else(|| {
            RelayOpError::new(
                3,
                "internal_invariant",
                "missing store or pending op in write path",
            )
        })?;
        return recover_pending_dispatch(
            store,
            writer,
            &mut rec,
            pend,
            &prompt,
            Some(&req.body),
            transport,
            env,
            has_launch_hints,
        );
    }

    let target_existing_uuid = match norm_chat {
        ChatTarget::New => None,
        ChatTarget::Existing(u) => Some(u),
        ChatTarget::Auto => rec.bot_sessions.get(&req.to_bot).cloned(),
    };

    if let Some(target_uuid) = target_existing_uuid {
        dispatch_agent_send(
            env,
            req,
            store_opt.as_ref(),
            writer,
            &mut rec,
            &all_records,
            &target_uuid,
            next_hop_seq,
            from_role,
            caller,
            &prompt,
            env_sha,
            transport,
        )
    } else {
        dispatch_automation_new(
            env,
            req,
            store_opt.as_ref(),
            writer,
            &mut rec,
            next_hop_seq,
            from_role,
            caller,
            &prompt,
            env_sha,
            has_launch_hints,
            transport,
        )
    }
}
