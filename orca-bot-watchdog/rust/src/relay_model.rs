//! Pure L0 relay domain models, validators, compact envelopes, and key constructors (zero I/O).

use crate::hash::sha256_hex;
use crate::orca_cli::is_valid_uuid;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};

pub const RELAY_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_MONITOR_TTL_SECS: u64 = 21_600;
pub const MIN_MONITOR_TTL_SECS: u64 = 300;
pub const MAX_MONITOR_TTL_SECS: u64 = 86_400;
pub const MAX_RELAY_HOPS: usize = 32;
pub const MAX_RELAY_BODY_BYTES: usize = 262_144;
pub const MAX_RELAY_JSON_BYTES: usize = 262_144;
pub const RELAY_TERMINAL_GC_TTL_MS: u64 = 72 * 3_600_000;

const RELAY_HEADER_PREFIX: &str = "[orca-bot-relay ";
static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayStatus {
    Initializing,
    Active,
    Completed,
    PausedNeedsHuman,
    Cleared,
}

impl RelayStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initializing => "initializing",
            Self::Active => "active",
            Self::Completed => "completed",
            Self::PausedNeedsHuman => "paused_needs_human",
            Self::Cleared => "cleared",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayChannel {
    AutomationNew,
    AgentSend,
}

impl RelayChannel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AutomationNew => "automation_new",
            Self::AgentSend => "agent_send",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingOpKind {
    DispatchAutomationNew,
    DispatchAgentSend,
    CompleteNotice,
    PauseNotice,
}

impl PendingOpKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DispatchAutomationNew => "dispatch_automation_new",
            Self::DispatchAgentSend => "dispatch_agent_send",
            Self::CompleteNotice => "complete_notice",
            Self::PauseNotice => "pause_notice",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingOpStage {
    ExternalInFlight,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayHop {
    pub hop_seq: u32,
    pub from_role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_chat_id: Option<String>,
    pub to_bot: String,
    pub to_chat_id: String,
    pub channel: RelayChannel,
    pub send_started_at_ms: u64,
    pub dispatched_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_turn_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_turn_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_off_at_ms: Option<u64>,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRelayOp {
    pub op_kind: PendingOpKind,
    pub stage: PendingOpStage,
    pub expected_hop_seq: u32,
    pub from_role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_bot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_chat_id: Option<String>,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_reason: Option<String>,
    pub envelope_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_turn_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_turn_state: Option<String>,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_run_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayRecord {
    pub schema_version: u32,
    pub relay_id: String,
    pub chain_instance_id: String,
    pub issue: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub root_coordinator_session_id: String,
    pub status: RelayStatus,
    pub active_hop_seq: u32,
    pub active_bot: String,
    pub active_chat_id: String,
    pub active_dispatched_at_ms: u64,
    pub monitor_ttl_secs: u64,
    #[serde(default)]
    pub bot_sessions: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_op: Option<PendingRelayOp>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub hops: Vec<RelayHop>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeadingRelayHeader {
    pub relay_id: String,
    pub chain_instance_id: String,
    pub hop_seq: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RelayFileStamp {
    pub name: String,
    pub len: u64,
    pub mtime_ns: i128,
    pub ino: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RelayStamp {
    pub dir_exists: bool,
    #[serde(default)]
    pub files: Vec<RelayFileStamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RelayHopWatch {
    pub relay_id: String,
    pub chain_instance_id: String,
    pub hop_seq: u32,
    pub bot_name: String,
    pub chat_id: String,
    pub root_coordinator_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_turn_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_waiting_since_ms: Option<u64>,
    #[serde(default)]
    pub closed_or_missing_ticks: u32,
}

pub fn normalize_session_uuid(raw: &str) -> Result<String, &'static str> {
    if raw.starts_with("chat:") {
        return Err("chat_handle_not_allowed");
    }
    let uuid = raw.strip_prefix("orca_session_id:").unwrap_or(raw);
    if !is_valid_uuid(uuid) {
        return Err("invalid_session_uuid");
    }
    Ok(uuid.to_ascii_lowercase())
}

pub fn validate_relay_id(s: &str) -> Result<(), &'static str> {
    let b = s.as_bytes();
    if b.is_empty()
        || b.len() > 64
        || s == "."
        || s == ".."
        || s.contains("..")
        || !b[0].is_ascii_alphanumeric()
        || !b
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    {
        return Err("invalid_relay_id");
    }
    Ok(())
}

pub fn validate_chain_instance_id(s: &str) -> Result<(), &'static str> {
    if s.len() != 16 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err("invalid_chain_instance_id");
    }
    Ok(())
}

pub fn validate_bot_or_role(s: &str) -> Result<(), &'static str> {
    let b = s.as_bytes();
    if b.is_empty()
        || b.len() > 64
        || !b[0].is_ascii_alphanumeric()
        || !b
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return Err("invalid_bot_or_role");
    }
    Ok(())
}

pub fn validate_issue_id(s: &str) -> Result<(), &'static str> {
    let b = s.as_bytes();
    if b.is_empty()
        || b.len() > 64
        || s == "."
        || s == ".."
        || !b
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    {
        return Err("invalid_issue_id");
    }
    Ok(())
}

pub fn validate_single_line_text(s: &str, max_chars: usize) -> Result<(), &'static str> {
    let trimmed = s.trim();
    if trimmed.is_empty() || s.chars().any(char::is_control) || s.chars().count() > max_chars {
        return Err("invalid_single_line_text");
    }
    Ok(())
}

pub fn validate_body_text(s: &str) -> Result<(), &'static str> {
    if s.trim().is_empty() || s.bytes().any(|b| b == 0) || s.len() > MAX_RELAY_BODY_BYTES {
        return Err("invalid_body_text");
    }
    Ok(())
}

pub fn generate_chain_instance_id(relay_id: &str, created_at_ms: u64) -> String {
    let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut entropy = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut entropy);
    }
    let mut seed = Vec::with_capacity(relay_id.len() + 32);
    seed.extend_from_slice(relay_id.as_bytes());
    seed.push(0);
    seed.extend_from_slice(&created_at_ms.to_le_bytes());
    seed.extend_from_slice(&pid.to_le_bytes());
    seed.extend_from_slice(&seq.to_le_bytes());
    seed.extend_from_slice(&entropy);
    sha256_hex(&seed)[..16].to_string()
}

#[allow(clippy::too_many_arguments)]
pub fn format_dispatch_prompt(
    relay_id: &str,
    chain_instance_id: &str,
    hop_seq: u32,
    issue: &str,
    from_role: &str,
    to_bot: &str,
    root_uuid: &str,
    subject: &str,
    body: &str,
) -> String {
    format!(
        "[orca-bot-relay relay_id={relay_id} inst={chain_instance_id} hop={hop_seq}]\n\
         Issue: {issue} | From: {from_role} -> {to_bot} | Root: orca_session_id:{root_uuid}\n\
         Subject: {subject}\n\n\
         {body}"
    )
}

#[allow(clippy::too_many_arguments)]
pub fn format_terminal_prompt(
    relay_id: &str,
    chain_instance_id: &str,
    hop_seq: u32,
    status: RelayStatus,
    issue: &str,
    active_bot: &str,
    active_chat_id: &str,
    subject: &str,
    body: &str,
) -> String {
    format!(
        "[orca-bot-relay relay_id={relay_id} inst={chain_instance_id} hop={hop_seq} status={}]\n\
         Issue: {issue} | From: {active_bot} (orca_session_id:{active_chat_id})\n\
         Subject: {subject}\n\n\
         {body}",
        status.as_str()
    )
}

pub fn has_leading_relay_prefix(last_asked: &str) -> bool {
    last_asked.trim_start().starts_with(RELAY_HEADER_PREFIX)
}

pub fn parse_leading_relay_header(last_asked: &str) -> Option<LeadingRelayHeader> {
    let trimmed = last_asked.trim_start();
    if !trimmed.starts_with(RELAY_HEADER_PREFIX) {
        return None;
    }
    let mut bound = trimmed.len().min(160);
    while bound > 0 && !trimmed.is_char_boundary(bound) {
        bound -= 1;
    }
    let close_pos = trimmed[..bound].find(']')?;
    let after = &trimmed[close_pos + 1..];
    if !after.is_empty() && !after.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let inner = &trimmed[RELAY_HEADER_PREFIX.len()..close_pos];
    let (mut relay_id, mut inst, mut hop) = (None, None, None);
    let mut seen_status = false;
    for tok in inner.split_ascii_whitespace() {
        let (k, v) = tok.split_once('=')?;
        match k {
            "relay_id" if relay_id.is_none() => {
                validate_relay_id(v).ok()?;
                relay_id = Some(v.to_string());
            }
            "inst" if inst.is_none() => {
                validate_chain_instance_id(v).ok()?;
                inst = Some(v.to_string());
            }
            "hop" if hop.is_none() => {
                let h = v.parse::<u32>().ok()?;
                if h == 0 {
                    return None;
                }
                hop = Some(h);
            }
            "status" if !seen_status && matches!(v, "completed" | "paused_needs_human") => {
                seen_status = true;
            }
            _ => return None,
        }
    }
    Some(LeadingRelayHeader {
        relay_id: relay_id?,
        chain_instance_id: inst?,
        hop_seq: hop?,
    })
}

pub fn relay_hop_key(relay_id: &str, chain_instance_id: &str, hop_seq: u32) -> String {
    format!("relay:{relay_id}:{chain_instance_id}:{hop_seq}")
}

pub fn relay_pickup_key(relay_id: &str, chain_instance_id: &str, hop_seq: u32) -> String {
    format!("relay_pickup:{relay_id}:{chain_instance_id}:{hop_seq}")
}

pub fn is_relay_domain_key(key: &str) -> bool {
    key.starts_with("relay:") || key.starts_with("relay_pickup:")
}

pub fn push_hop_bounded(hops: &mut Vec<RelayHop>, hop: RelayHop) {
    hops.push(hop);
    if hops.len() > MAX_RELAY_HOPS {
        let first = hops[0].clone();
        let tail_start = hops.len() - (MAX_RELAY_HOPS - 1);
        let mut trimmed = Vec::with_capacity(MAX_RELAY_HOPS);
        trimmed.push(first);
        trimmed.extend_from_slice(&hops[tail_start..]);
        *hops = trimmed;
    }
}

pub fn is_live_relay_record(rec: &RelayRecord, now_ms: u64) -> bool {
    let ttl_ms = rec.monitor_ttl_secs.saturating_mul(1_000);
    match rec.status {
        RelayStatus::Active => {
            rec.active_hop_seq >= 1
                && now_ms.saturating_sub(rec.active_dispatched_at_ms.max(rec.updated_at_ms))
                    <= ttl_ms
        }
        RelayStatus::Initializing => now_ms.saturating_sub(rec.updated_at_ms) <= ttl_ms,
        RelayStatus::Completed | RelayStatus::PausedNeedsHuman | RelayStatus::Cleared => false,
    }
}
