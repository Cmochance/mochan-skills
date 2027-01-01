//! Pure L0 domain models and value objects (zero internal dependencies).

#[path = "model_rules.rs"]
mod rules;

pub use rules::{
    KNOWN_TOOL_RULES, ToolRole, ToolRule, UNKNOWN_BIN_MASK, classify_leaf_command,
    summarize_leaf_command,
};

use crate::relay_model::{RelayHopWatch, RelayStamp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const STATE_SCHEMA_VERSION: u32 = 1;
pub const ROSTER_TTL_MS: u64 = 600_000;
pub const DEFAULT_RELAY_PICKUP_IDLE_SECS: u64 = 180;
pub const DEFAULT_RELAY_PICKUP_MAX_SECS: u64 = 900;

fn default_relay_pickup_idle_secs() -> u64 {
    DEFAULT_RELAY_PICKUP_IDLE_SECS
}

fn default_relay_pickup_max_secs() -> u64 {
    DEFAULT_RELAY_PICKUP_MAX_SECS
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Thresholds {
    pub poll_interval_secs: u32,
    pub full_reconcile_every_ticks: u32,
    pub dropped_confirm_ticks: u32,
    pub human_attention_secs: u64,
    pub zero_cpu_deadlock_secs: u64,
    pub external_wait_grace_secs: u64,
    pub high_cpu_spin_secs: u64,
    pub high_cpu_duty_ratio: f64,
    pub min_sample_elapsed_ms: u64,
    pub max_sample_gap_ms: u64,
    pub settled_unanswered_secs: u64,
    pub max_bots_per_scheduled_sweep: usize,
    #[serde(default = "default_relay_pickup_idle_secs")]
    pub relay_pickup_idle_secs: u64,
    #[serde(default = "default_relay_pickup_max_secs")]
    pub relay_pickup_max_secs: u64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            poll_interval_secs: 60,
            full_reconcile_every_ticks: 10,
            dropped_confirm_ticks: 2,
            human_attention_secs: 180,
            zero_cpu_deadlock_secs: 600,
            external_wait_grace_secs: 1_200,
            high_cpu_spin_secs: 900,
            high_cpu_duty_ratio: 0.80,
            min_sample_elapsed_ms: 5_000,
            max_sample_gap_ms: 150_000,
            settled_unanswered_secs: 120,
            max_bots_per_scheduled_sweep: 4,
            relay_pickup_idle_secs: DEFAULT_RELAY_PICKUP_IDLE_SECS,
            relay_pickup_max_secs: DEFAULT_RELAY_PICKUP_MAX_SECS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentKind {
    SessionDropped,
    NeedsHumanAttention,
    ZeroCpuDeadlock,
    HighCpuSpinLoop,
    TurnFailed,
    SettledWithoutReply,
    RelayPickupUnconfirmed,
}

impl IncidentKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionDropped => "session_dropped",
            Self::NeedsHumanAttention => "needs_human_attention",
            Self::ZeroCpuDeadlock => "zero_cpu_deadlock",
            Self::HighCpuSpinLoop => "high_cpu_spin_loop",
            Self::TurnFailed => "turn_failed",
            Self::SettledWithoutReply => "settled_without_reply",
            Self::RelayPickupUnconfirmed => "relay_pickup_unconfirmed",
        }
    }

    pub const fn headline_zh(self) -> &'static str {
        match self {
            Self::SessionDropped => "专职会话意外掉线或异常退出",
            Self::NeedsHumanAttention => "专职会话持续等待人工处理",
            Self::ZeroCpuDeadlock => "专职会话疑似零 CPU 静默死锁或占锁互等",
            Self::HighCpuSpinLoop => "专职会话疑似高 CPU 单进程无输出空转",
            Self::TurnFailed => "专职会话回合执行失败退出",
            Self::SettledWithoutReply => "专职会话已结束回合但未回传交接结果",
            Self::RelayPickupUnconfirmed => "接力投递已入队但目标会话超时未实际接手新回合",
        }
    }

    pub const fn is_settled_kind(self) -> bool {
        matches!(self, Self::TurnFailed | Self::SettledWithoutReply)
    }

    pub fn parse_kind(raw: &str) -> Option<Self> {
        match raw {
            "session_dropped" => Some(Self::SessionDropped),
            "needs_human_attention" => Some(Self::NeedsHumanAttention),
            "zero_cpu_deadlock" => Some(Self::ZeroCpuDeadlock),
            "high_cpu_spin_loop" => Some(Self::HighCpuSpinLoop),
            "turn_failed" => Some(Self::TurnFailed),
            "settled_without_reply" => Some(Self::SettledWithoutReply),
            "relay_pickup_unconfirmed" => Some(Self::RelayPickupUnconfirmed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncompleteReason {
    RootNotFound,
    KernelCallFailed,
    InvalidTimebase,
    CpuCounterRegressed,
    EmptyLeafSet,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "reason", rename_all = "snake_case")]
pub enum ObservationStatus {
    Complete,
    Incomplete(IncompleteReason),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WritableOpenFile {
    pub dev: u64,
    pub ino: u64,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeafProcState {
    pub pid: u32,
    pub start_time_us: u64,
    pub command_summary: String,
    pub cpu_total_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spin_since_ms: Option<u64>,
    #[serde(default)]
    pub is_external_wait_grace: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_started_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessTreeSample {
    pub at_ms: u64,
    pub status: ObservationStatus,
    pub leaf_procs: Vec<LeafProcState>,
    pub writable_files: Vec<WritableOpenFile>,
    pub open_lock_paths: Vec<String>,
    pub cwd_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IoHeartbeatSample {
    pub io_fingerprint: String,
    pub lock_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRow {
    pub orca_session_id: String,
    pub kind: String,
    pub agent: String,
    pub state: String,
    pub worktree_id: String,
    pub workspace: String,
    pub host_id: String,
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HostScope {
    pub host_ids: Vec<String>,
    pub omitted_host_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentListResult {
    pub agents: Vec<AgentRow>,
    pub truncated: bool,
    pub host_scope: HostScope,
}

impl AgentListResult {
    pub fn is_complete_local(&self) -> bool {
        !self.truncated
            && self.host_scope.omitted_host_ids.is_empty()
            && self.host_scope.host_ids.iter().any(|h| h == "local")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotInfo {
    pub name: String,
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotLastTurn {
    pub state: String,
    pub at: Option<u64>,
    pub outcome: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenBotRequest {
    pub sequence: i64,
    pub caller_session_id: String,
    pub message_id: String,
    pub target_chat_id: String,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenRequestsSnapshot {
    Authoritative(Vec<OpenBotRequest>),
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettledWatch {
    pub bot_name: String,
    pub chat_id: String,
    pub turn_at_ms: u64,
    pub kind: IncidentKind,
    pub caller_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_message_id: Option<String>,
    pub active_condition: bool,
    pub last_verified_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotChatRow {
    pub id: String,
    pub home: bool,
    pub closed: bool,
    pub last_asked: Option<String>,
    pub last_turn: Option<BotLastTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotChatsResult {
    pub chats: Vec<BotChatRow>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerEnvelope {
    pub caller_session_id: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedTurn {
    pub bot_name: String,
    pub chat_id: String,
    pub turn_at_ms: u64,
    pub caller_session_id: String,
    pub agent_kind: String,
    pub dropped_ticks: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_wait_since_ms: Option<u64>,
    #[serde(default)]
    pub last_io_fingerprint: String,
    pub last_io_or_turnover_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_cpu_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_proc_sample_at_ms: Option<u64>,
    #[serde(default)]
    pub leaf_procs: Vec<LeafProcState>,
    #[serde(default)]
    pub lock_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_key: Option<String>,
    pub first_seen_at_ms: u64,
    pub last_seen_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncidentCandidate {
    pub bot_name: String,
    pub chat_id: String,
    pub turn_at_ms: u64,
    pub caller_session_id: String,
    pub kind: IncidentKind,
    pub duration_secs: u64,
    pub leaf_summaries: Vec<String>,
    pub lock_paths: Vec<String>,
    pub source_key: Option<String>,
}

impl IncidentCandidate {
    pub fn event_key(&self) -> String {
        if self.kind == IncidentKind::RelayPickupUnconfirmed
            && let Some(ref pk) = self.source_key
        {
            return format!("{pk}:relay_pickup_unconfirmed");
        }
        format!(
            "{}:{}:{}",
            self.chat_id,
            self.turn_at_ms,
            self.kind.as_str()
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenAlertPayload {
    pub recipient: String,
    pub subject: String,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryChannel {
    OrchestrationSend,
    AgentSend,
}

/// Fixed 4-variant idempotent delivery record; every variant carries `updated_at_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DeliveryRecord {
    InFlight {
        channel: DeliveryChannel,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        attempts: u32,
        ever_ambiguous: bool,
        frozen: FrozenAlertPayload,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_key: Option<String>,
        updated_at_ms: u64,
    },
    Delivered {
        channel: DeliveryChannel,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt_id: Option<String>,
        updated_at_ms: u64,
    },
    DeliveryUncertain {
        channel: DeliveryChannel,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        reason: String,
        updated_at_ms: u64,
    },
    TerminalRejected {
        channel: DeliveryChannel,
        code: String,
        summary: String,
        updated_at_ms: u64,
    },
}

impl DeliveryRecord {
    pub fn updated_at_ms(&self) -> u64 {
        match self {
            Self::InFlight { updated_at_ms, .. }
            | Self::Delivered { updated_at_ms, .. }
            | Self::DeliveryUncertain { updated_at_ms, .. }
            | Self::TerminalRejected { updated_at_ms, .. } => *updated_at_ms,
        }
    }

    pub fn is_inflight(&self) -> bool {
        matches!(self, Self::InFlight { .. })
    }

    pub fn uncertain(
        channel: DeliveryChannel,
        request_id: Option<String>,
        reason: impl Into<String>,
        updated_at_ms: u64,
    ) -> Self {
        Self::DeliveryUncertain {
            channel,
            request_id,
            reason: reason.into(),
            updated_at_ms,
        }
    }

    pub fn rejected(
        ch: DeliveryChannel,
        code: String,
        summary: String,
        updated_at_ms: u64,
    ) -> Self {
        Self::TerminalRejected {
            channel: ch,
            code,
            summary,
            updated_at_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DbFileStamp {
    pub exists: bool,
    pub len: u64,
    pub mtime_ns: i128,
    #[serde(default)]
    pub ino: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OrcaDbStamp {
    pub files: [DbFileStamp; 4],
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BotRosterCache {
    pub refreshed_at_ms: u64,
    pub bots: BTreeMap<String, bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchdogState {
    pub schema_version: u32,
    pub last_full_reconcile_at_ms: u64,
    pub pending_reconcile: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_orca_db_stamp: Option<OrcaDbStamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_roster_cache: Option<BotRosterCache>,
    #[serde(default)]
    pub last_seen_agent_updated_at: BTreeMap<String, u64>,
    #[serde(default)]
    pub tracked_turns: BTreeMap<String, TrackedTurn>,
    #[serde(default)]
    pub deliveries: BTreeMap<String, DeliveryRecord>,
    #[serde(default)]
    pub bot_scan_cursor: usize,
    #[serde(default)]
    pub chat_bot_cache: BTreeMap<String, String>,
    #[serde(default)]
    pub has_pending_settled_checks: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settled_watches: BTreeMap<String, SettledWatch>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unresolvable_open_req_chats: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub alerted_request_ids: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_relay_stamp: Option<RelayStamp>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub relay_hop_watches: BTreeMap<String, RelayHopWatch>,
}

impl Default for WatchdogState {
    fn default() -> Self {
        Self::new()
    }
}

impl WatchdogState {
    pub fn new() -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            last_full_reconcile_at_ms: 0,
            pending_reconcile: false,
            last_orca_db_stamp: None,
            bot_roster_cache: None,
            last_seen_agent_updated_at: BTreeMap::new(),
            tracked_turns: BTreeMap::new(),
            deliveries: BTreeMap::new(),
            bot_scan_cursor: 0,
            chat_bot_cache: BTreeMap::new(),
            has_pending_settled_checks: false,
            settled_watches: BTreeMap::new(),
            unresolvable_open_req_chats: BTreeMap::new(),
            alerted_request_ids: BTreeMap::new(),
            last_relay_stamp: None,
            relay_hop_watches: BTreeMap::new(),
        }
    }

    pub fn has_inflight_deliveries(&self) -> bool {
        self.deliveries.values().any(DeliveryRecord::is_inflight)
    }
}

pub fn make_turn_key(chat_id: &str, turn_at_ms: u64) -> String {
    format!("{chat_id}:{turn_at_ms}")
}
