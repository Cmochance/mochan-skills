//! Relay write-transaction coordinator: public request/response types, shared fencing guards,
//! and re-exports for `dispatch`, `complete`, `pause`, `resolve-pending`, `clear`, `status`, `gc`.

#[path = "relay_ops_admin.rs"]
mod admin;
#[path = "relay_ops_dispatch.rs"]
mod dispatch;
#[path = "relay_ops_terminal.rs"]
mod terminal;

pub use admin::{run_clear, run_gc, run_resolve_pending, run_status};
pub use dispatch::{run_dispatch, run_dispatch_with_writer};
pub use terminal::{run_complete, run_complete_with_writer, run_pause, run_pause_with_writer};

use crate::engine::{resolve_agent_bot_name_any, scan_bot_folders};
use crate::fs_guard::FlockGuard;
use crate::model::BotChatRow;
use crate::proc_inspect::canonical_or_raw;
use crate::relay_model::{
    PendingOpKind, PendingRelayOp, RelayChannel, RelayHop, RelayRecord, RelayStatus,
    is_live_relay_record, normalize_session_uuid, push_hop_bounded, validate_chain_instance_id,
};
use crate::relay_store::RelayStore;
use crate::relay_transport::RelayOrcaTransport;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

pub(crate) const MAX_TEXT_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatTarget {
    Auto,
    New,
    Existing(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveOutcome {
    Delivered,
    NotDelivered,
}

#[derive(Debug, Clone)]
pub struct RelayOpEnv<'a> {
    pub home_dir: &'a Path,
    pub state_dir: &'a Path,
    pub orca_bots_dir: &'a Path,
    pub ambient_caller_chat_id: Option<String>,
    pub now_ms: u64,
    pub deadline: Instant,
}

#[derive(Debug, Clone)]
pub struct DispatchReq {
    pub relay_id: String,
    pub to_bot: String,
    pub subject: String,
    pub body: String,
    pub issue: Option<String>,
    pub root_session: Option<String>,
    pub chat: ChatTarget,
    pub from_role: Option<String>,
    pub from_chat: Option<String>,
    pub expected_hop: Option<u32>,
    pub expected_inst: Option<String>,
    pub project: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub ttl_secs: Option<u64>,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct TerminalReq {
    pub relay_id: String,
    pub subject: Option<String>,
    pub reason: Option<String>,
    pub body: Option<String>,
    pub silent: bool,
    pub from_chat: Option<String>,
    pub expected_hop: Option<u32>,
    pub expected_inst: Option<String>,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvePendingReq {
    pub relay_id: String,
    pub outcome: ResolveOutcome,
    pub chat: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ClearReq {
    pub relay_id: String,
    pub purge: bool,
    pub force: bool,
    pub reason: Option<String>,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct StatusReq {
    pub relay_id: Option<String>,
    pub active_only: bool,
}

#[derive(Debug, Clone)]
pub struct GcReq {
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayOpError {
    pub exit_code: i32,
    pub code: &'static str,
    pub detail: String,
    pub extra: Map<String, Value>,
}

impl RelayOpError {
    pub fn new(exit_code: i32, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            exit_code,
            code,
            detail: detail.into(),
            extra: Map::new(),
        }
    }

    pub(crate) fn with_field(mut self, key: &str, val: Value) -> Self {
        self.extra.insert(key.to_string(), val);
        self
    }

    pub fn to_json_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("ok".to_string(), Value::Bool(false));
        m.insert(
            "errorCode".to_string(),
            Value::String(self.code.to_string()),
        );
        for (k, v) in &self.extra {
            m.insert(k.clone(), v.clone());
        }
        m.insert("detail".to_string(), Value::String(self.detail.clone()));
        Value::Object(m)
    }
}

#[derive(Debug, Clone)]
pub struct RelayOpOutput {
    pub json: Value,
    pub text: String,
}

pub(crate) fn remaining_ms(deadline: Instant) -> u64 {
    deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .min(u64::MAX as u128) as u64
}

pub(crate) fn map_store_err(e: crate::relay_store::RelayStoreError) -> RelayOpError {
    RelayOpError::new(e.exit_code, e.code, e.message)
}

pub(crate) fn effective_caller(
    explicit: Option<&str>,
    ambient: Option<&str>,
) -> Result<Option<String>, RelayOpError> {
    if let Some(raw) = explicit {
        return normalize_session_uuid(raw)
            .map(Some)
            .map_err(|c| RelayOpError::new(2, c, "invalid --from-chat UUID"));
    }
    Ok(ambient.map(str::to_string))
}

pub(crate) fn acquire_target_lock(
    store: &RelayStore,
    target_uuid: &str,
    deadline: Instant,
) -> Result<FlockGuard, RelayOpError> {
    store
        .acquire_target_chat_lock(target_uuid, remaining_ms(deadline))
        .map_err(|c| RelayOpError::new(3, c, format!("target chat lock failed: {c}")))?
        .ok_or_else(|| {
            RelayOpError::new(
                75,
                "lock_busy",
                "target chat lock timed out while another relay held it",
            )
        })
}

pub(crate) fn enforce_hop_fencing(
    rec: &RelayRecord,
    caller: Option<&str>,
    expected_hop: Option<u32>,
    expected_inst: Option<&str>,
) -> Result<(), RelayOpError> {
    if let Some(inst) = expected_inst {
        validate_chain_instance_id(inst)
            .map_err(|c| RelayOpError::new(2, c, "invalid --expected-inst"))?;
    }
    if rec.active_hop_seq == 0 {
        let root_ok = caller == Some(rec.root_coordinator_session_id.as_str());
        let hop_ok = expected_hop.is_none();
        let inst_ok = expected_inst.is_none_or(|i| i == rec.chain_instance_id);
        if !root_ok || !hop_ok || !inst_ok {
            return Err(RelayOpError::new(
                4,
                "stale_hop_conflict",
                "hop-0 initializing relay requires root caller without stale hop/instance",
            ));
        }
        return Ok(());
    }
    let is_root = caller == Some(rec.root_coordinator_session_id.as_str());
    if is_root {
        if let Some(h) = expected_hop
            && h != rec.active_hop_seq
        {
            return Err(RelayOpError::new(
                4,
                "stale_hop_conflict",
                "expected hop does not match active hop",
            ));
        }
        if let Some(inst) = expected_inst
            && inst != rec.chain_instance_id
        {
            return Err(RelayOpError::new(
                4,
                "stale_hop_conflict",
                "expected chain instance does not match active relay",
            ));
        }
        return Ok(());
    }
    let (Some(h), Some(inst)) = (expected_hop, expected_inst) else {
        return Err(RelayOpError::new(
            2,
            "missing_expected_hop_or_inst",
            "downstream callers must pass both --expected-hop and --expected-inst",
        ));
    };
    if inst != rec.chain_instance_id
        || h != rec.active_hop_seq
        || caller != Some(rec.active_chat_id.as_str())
    {
        return Err(RelayOpError::new(
            4,
            "stale_hop_conflict",
            "caller chat, hop, or chain instance does not match current active hop",
        ));
    }
    Ok(())
}

pub(crate) fn verify_root_not_bot(
    env: &RelayOpEnv<'_>,
    root_uuid: &str,
    transport: &dyn RelayOrcaTransport,
) -> Result<(), RelayOpError> {
    let folders = scan_bot_folders(env.orca_bots_dir);
    let bots_canon = canonical_or_raw(env.orca_bots_dir);
    let known_bots: BTreeSet<String> = folders.values().cloned().collect();
    let res = transport.list_agents(env.deadline).map_err(|e| {
        RelayOpError::new(
            4,
            "orca_unavailable",
            format!("failed querying agents: {}", e.summary),
        )
    })?;
    for row in &res.agents {
        if row.orca_session_id == root_uuid
            && row.kind == "chat"
            && row.host_id == "local"
            && row.worktree_id.starts_with("folder:")
            && resolve_agent_bot_name_any(
                &row.workspace,
                env.orca_bots_dir,
                &bots_canon,
                &folders,
                &known_bots,
            )
            .is_some()
        {
            return Err(RelayOpError::new(
                2,
                "root_session_is_bot",
                "root session belongs to a local specialized bot",
            ));
        }
    }
    Ok(())
}

pub(crate) fn lookup_valid_target_chat(
    transport: &dyn RelayOrcaTransport,
    bot_name: &str,
    chat_uuid: &str,
    deadline: Instant,
) -> Result<BotChatRow, RelayOpError> {
    let default_res = transport
        .list_bot_chats(bot_name, false, deadline)
        .map_err(|e| {
            RelayOpError::new(
                4,
                "orca_unavailable",
                format!("failed querying bot chats: {}", e.summary),
            )
        })?;
    let found = if let Some(chat) = default_res.chats.into_iter().find(|c| c.id == chat_uuid) {
        Some(chat)
    } else {
        let all_res = transport
            .list_bot_chats(bot_name, true, deadline)
            .map_err(|e| {
                RelayOpError::new(
                    4,
                    "orca_unavailable",
                    format!("failed querying all bot chats: {}", e.summary),
                )
            })?;
        match all_res.chats.into_iter().find(|c| c.id == chat_uuid) {
            Some(chat) => Some(chat),
            None if all_res.truncated => {
                return Err(RelayOpError::new(
                    4,
                    "orca_unavailable",
                    "bot chats --all response truncated before locating target chat",
                ));
            }
            None => None,
        }
    };
    let Some(chat) = found else {
        return Err(RelayOpError::new(
            2,
            "target_chat_not_found",
            "target chat session not found for bot",
        ));
    };
    if chat.closed {
        return Err(RelayOpError::new(
            2,
            "target_chat_closed",
            "target chat session is closed",
        ));
    }
    if chat.home {
        return Err(RelayOpError::new(
            2,
            "target_chat_is_home",
            "refusing to dispatch into bot Home chat",
        ));
    }
    Ok(chat)
}

pub(crate) fn check_cross_relay_chat_conflict(
    records: &[RelayRecord],
    current_relay_id: &str,
    target_uuid: &str,
    now_ms: u64,
) -> Result<(), RelayOpError> {
    for other in records {
        if other.relay_id == current_relay_id {
            continue;
        }
        let active_hit = is_live_relay_record(other, now_ms)
            && other.status == RelayStatus::Active
            && other.active_chat_id == target_uuid;
        let pending_hit = other.pending_op.as_ref().is_some_and(|p| {
            p.op_kind == PendingOpKind::DispatchAgentSend
                && p.target_chat_id.as_deref() == Some(target_uuid)
                && now_ms.saturating_sub(p.started_at_ms.max(other.updated_at_ms))
                    <= other.monitor_ttl_secs.saturating_mul(1_000)
        });
        if active_hit || pending_hit {
            return Err(RelayOpError::new(
                2,
                "target_chat_active_in_other_relay",
                format!("target chat is already active in relay {}", other.relay_id),
            ));
        }
    }
    Ok(())
}

pub(crate) fn pending_unconfirmed_err(
    relay_id: &str,
    pend: &PendingRelayOp,
    detail: impl Into<String>,
) -> RelayOpError {
    let replayable = match pend.op_kind {
        PendingOpKind::DispatchAutomationNew => pend.automation_id.is_some(),
        PendingOpKind::DispatchAgentSend
        | PendingOpKind::CompleteNotice
        | PendingOpKind::PauseNotice => pend.server_request_id.is_some(),
    };
    RelayOpError::new(4, "pending_delivery_unconfirmed", detail)
        .with_field("relayId", json!(relay_id))
        .with_field("opKind", json!(pend.op_kind.as_str()))
        .with_field("expectedHopSeq", json!(pend.expected_hop_seq))
        .with_field("replayable", json!(replayable))
}

pub(crate) fn commit_agent_send_hop(
    rec: &mut RelayRecord,
    receipt_id: Option<String>,
    now_ms: u64,
) -> Result<String, &'static str> {
    let pend = rec.pending_op.as_ref().ok_or("no_pending_op")?;
    let to_bot = pend.to_bot.clone().ok_or("missing_to_bot")?;
    let chat_id = pend.target_chat_id.clone().ok_or("missing_target_chat")?;
    let hop_seq = pend.expected_hop_seq;
    if rec.active_hop_seq > 0
        && let Some(prev) = rec
            .hops
            .iter_mut()
            .find(|h| h.hop_seq == rec.active_hop_seq)
    {
        prev.handed_off_at_ms.get_or_insert(now_ms);
    }
    push_hop_bounded(
        &mut rec.hops,
        RelayHop {
            hop_seq,
            from_role: pend.from_role.clone(),
            from_chat_id: pend.from_chat_id.clone(),
            to_bot: to_bot.clone(),
            to_chat_id: chat_id.clone(),
            channel: RelayChannel::AgentSend,
            send_started_at_ms: pend.started_at_ms,
            dispatched_at_ms: now_ms,
            baseline_turn_at_ms: pend.baseline_turn_at_ms,
            baseline_turn_state: pend.baseline_turn_state.clone(),
            handed_off_at_ms: None,
            subject: pend.subject.clone(),
            delivery_receipt_id: receipt_id,
            paused_reason: None,
        },
    );
    rec.status = RelayStatus::Active;
    rec.active_hop_seq = hop_seq;
    rec.active_bot = to_bot.clone();
    rec.active_chat_id = chat_id.clone();
    rec.active_dispatched_at_ms = now_ms;
    rec.bot_sessions.insert(to_bot, chat_id.clone());
    rec.terminal_reason = None;
    rec.pending_op = None;
    rec.updated_at_ms = now_ms;
    Ok(chat_id)
}

pub(crate) fn commit_terminal_status(
    rec: &mut RelayRecord,
    target_status: RelayStatus,
    reason: Option<String>,
    now_ms: u64,
) {
    if rec.active_hop_seq > 0
        && let Some(active) = rec
            .hops
            .iter_mut()
            .find(|h| h.hop_seq == rec.active_hop_seq)
    {
        match target_status {
            RelayStatus::PausedNeedsHuman => {
                active.handed_off_at_ms.get_or_insert(now_ms);
                active.paused_reason = Some(
                    reason
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("other")
                        .to_string(),
                );
            }
            RelayStatus::Completed => {
                active.handed_off_at_ms.get_or_insert(now_ms);
            }
            RelayStatus::Cleared | RelayStatus::Active | RelayStatus::Initializing => {}
        }
    }
    rec.status = target_status;
    rec.terminal_reason = reason;
    rec.pending_op = None;
    rec.updated_at_ms = now_ms;
}
