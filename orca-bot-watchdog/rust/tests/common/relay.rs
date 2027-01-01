//! Shared relay mocks & fixtures for `relay_cli_*` and `relay_watchdog_*` test suites.
#![allow(dead_code)]

use super::{CALLER_ID, temp_home};
use orca_bot_watchdog::config::WatchdogConfig;
use orca_bot_watchdog::fs_guard::{VerifiedDir, write_private_atomic};
use orca_bot_watchdog::launchd::{LaunchctlOutput, LaunchctlRunner};
use orca_bot_watchdog::model::{
    AgentListResult, AgentRow, BotChatRow, BotChatsResult, BotLastTurn, HostScope,
};
use orca_bot_watchdog::orca_cli::{AgentSendReq, CliCallError, SendCallResult};
use orca_bot_watchdog::relay_model::{
    RELAY_SCHEMA_VERSION, RelayChannel, RelayHop, RelayRecord, RelayStatus, format_dispatch_prompt,
};
use orca_bot_watchdog::relay_ops::{ChatTarget, DispatchReq, RelayOpEnv};
use orca_bot_watchdog::relay_store::{DiskRelayRecordWriter, RelayRecordWriter, RelayStore};
use orca_bot_watchdog::relay_transport::{
    AutoCallResult, AutoCreateReq, AutoRunRow, RelayOrcaTransport,
};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const CHAT_3: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
pub const T0: u64 = 1_700_000_000_000;
pub const INST_1: &str = "0123456789abcdef";
pub const INST_2: &str = "fedcba9876543210";

pub type CreatedAutomationCall = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

#[derive(Default)]
pub struct MockTransport {
    pub create_res: Mutex<VecDeque<AutoCallResult<String>>>,
    pub run_res: Mutex<VecDeque<AutoCallResult<String>>>,
    pub runs_res: Mutex<VecDeque<AutoCallResult<Vec<AutoRunRow>>>>,
    pub remove_res: Mutex<VecDeque<AutoCallResult<bool>>>,
    pub send_res: Mutex<VecDeque<SendCallResult>>,
    pub agents: Mutex<Vec<AgentRow>>,
    pub chats: Mutex<BTreeMap<(String, bool), Result<BotChatsResult, CliCallError>>>,
    pub created: Mutex<Vec<CreatedAutomationCall>>,
    pub removed: Mutex<Vec<String>>,
    pub sends: Mutex<Vec<(String, String, Option<String>)>>,
}

impl MockTransport {
    pub fn set_chats(&self, bot: &str, all: bool, rows: Vec<BotChatRow>) {
        self.chats.lock().unwrap().insert(
            (bot.to_string(), all),
            Ok(BotChatsResult {
                chats: rows,
                truncated: false,
            }),
        );
    }

    pub fn push_auto_ok(&self, auto_id: &str, run_id: &str, status: &str, chat_id: &str) {
        self.create_res
            .lock()
            .unwrap()
            .push_back(AutoCallResult::Ok(auto_id.to_string()));
        self.run_res
            .lock()
            .unwrap()
            .push_back(AutoCallResult::Ok(run_id.to_string()));
        self.runs_res
            .lock()
            .unwrap()
            .push_back(AutoCallResult::Ok(vec![AutoRunRow {
                id: run_id.to_string(),
                status: status.to_string(),
                chat_session_id: Some(chat_id.to_string()),
            }]));
        self.remove_res
            .lock()
            .unwrap()
            .push_back(AutoCallResult::Ok(true));
    }
}

impl RelayOrcaTransport for MockTransport {
    fn create_disabled_automation(
        &self,
        req: &AutoCreateReq<'_>,
        _: Instant,
    ) -> AutoCallResult<String> {
        self.created.lock().unwrap().push((
            req.bot_name.to_string(),
            req.prompt.to_string(),
            req.agent.map(str::to_string),
            req.model.map(str::to_string),
            req.effort.map(str::to_string),
        ));
        self.create_res
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| AutoCallResult::Ok("auto-1".to_string()))
    }

    fn run_automation(&self, _: &str, _: Instant) -> AutoCallResult<String> {
        self.run_res
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| AutoCallResult::Ok("run-1".to_string()))
    }

    fn list_automation_runs(&self, _: &str, _: Instant) -> AutoCallResult<Vec<AutoRunRow>> {
        self.runs_res
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| AutoCallResult::Ok(Vec::new()))
    }

    fn remove_automation(&self, auto_id: &str, _: Instant) -> AutoCallResult<bool> {
        self.removed.lock().unwrap().push(auto_id.to_string());
        self.remove_res
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(AutoCallResult::Ok(true))
    }

    fn list_bot_chats(
        &self,
        bot_name: &str,
        include_all: bool,
        _: Instant,
    ) -> Result<BotChatsResult, CliCallError> {
        self.chats
            .lock()
            .unwrap()
            .get(&(bot_name.to_string(), include_all))
            .cloned()
            .unwrap_or_else(|| {
                Ok(BotChatsResult {
                    chats: Vec::new(),
                    truncated: false,
                })
            })
    }

    fn list_agents(&self, _: Instant) -> Result<AgentListResult, CliCallError> {
        Ok(AgentListResult {
            agents: self.agents.lock().unwrap().clone(),
            truncated: false,
            host_scope: HostScope {
                host_ids: vec!["local".to_string()],
                omitted_host_ids: Vec::new(),
            },
        })
    }

    fn send_agent_message(&self, req: &AgentSendReq<'_>, _: Instant) -> SendCallResult {
        self.sends.lock().unwrap().push((
            req.recipient.to_string(),
            req.body_text.to_string(),
            req.retry_request_id.map(str::to_string),
        ));
        self.send_res
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(SendCallResult::Delivered {
                receipt_id: Some("rcpt-1".to_string()),
            })
    }
}

pub struct FailNthWrite(pub u32, pub Mutex<u32>);

impl RelayRecordWriter for FailNthWrite {
    fn write_relay(&self, store: &RelayStore, rec: &RelayRecord) -> Result<(), String> {
        let mut c = self.1.lock().unwrap();
        *c += 1;
        if *c == self.0 {
            return Err("simulated_disk_fail".to_string());
        }
        DiskRelayRecordWriter.write_relay(store, rec)
    }

    fn delete_relay(&self, store: &RelayStore, relay_id: &str) -> Result<(), String> {
        DiskRelayRecordWriter.delete_relay(store, relay_id)
    }
}

pub fn env_at<'a>(
    home: &'a Path,
    sd: &'a Path,
    bots: &'a Path,
    ambient: Option<&str>,
    now: u64,
) -> RelayOpEnv<'a> {
    RelayOpEnv {
        home_dir: home,
        state_dir: sd,
        orca_bots_dir: bots,
        ambient_caller_chat_id: ambient.map(str::to_string),
        now_ms: now,
        deadline: Instant::now() + Duration::from_secs(5),
    }
}

pub fn base_dispatch(relay_id: &str, to_bot: &str) -> DispatchReq {
    DispatchReq {
        relay_id: relay_id.to_string(),
        to_bot: to_bot.to_string(),
        subject: "handoff r1".to_string(),
        body: "please proceed".to_string(),
        issue: Some("CHX-217".to_string()),
        root_session: Some(CALLER_ID.to_string()),
        chat: ChatTarget::Auto,
        from_role: None,
        from_chat: None,
        expected_hop: None,
        expected_inst: None,
        project: Some("mochan-skills".to_string()),
        agent: None,
        model: None,
        effort: None,
        ttl_secs: None,
        dry_run: false,
    }
}

pub fn chat_row(
    id: &str,
    home: bool,
    closed: bool,
    state: Option<&str>,
    at: Option<u64>,
) -> BotChatRow {
    BotChatRow {
        id: id.to_string(),
        home,
        closed,
        last_asked: None,
        last_turn: state.map(|s| BotLastTurn {
            state: s.to_string(),
            at,
            outcome: None,
        }),
    }
}

pub fn setup_dirs(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let home = temp_home(tag);
    let sd = home.join(".local/state/orca-bot-relay");
    let bots = home.join(".orca/bots");
    (home, sd, bots)
}

#[derive(Default)]
pub struct NoopLaunchctl;

impl LaunchctlRunner for NoopLaunchctl {
    fn bootout(&self, _: u32, _: &str) -> Result<LaunchctlOutput, String> {
        Ok(LaunchctlOutput {
            status_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }
    fn bootstrap(&self, _: u32, _: &Path) -> Result<LaunchctlOutput, String> {
        Ok(LaunchctlOutput {
            status_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }
    fn print_loaded(&self, _: u32, _: &str) -> Result<bool, String> {
        Ok(true)
    }
}

pub fn write_relay(cfg: &WatchdogConfig, rec: &RelayRecord) {
    let root = VerifiedDir::ensure_private_dir(&cfg.relay_state_dir).unwrap();
    let rdir = root.open_or_create_private_child("relays").unwrap();
    let bytes = serde_json::to_vec_pretty(rec).unwrap();
    write_private_atomic(&rdir, &format!("{}.json", rec.relay_id), &bytes).unwrap();
}

#[allow(clippy::too_many_arguments)]
pub fn make_active_relay(
    relay_id: &str,
    inst: &str,
    hop_seq: u32,
    bot: &str,
    chat: &str,
    send_started_at: u64,
    dispatched_at: u64,
    base_at: Option<u64>,
    base_state: Option<&str>,
) -> RelayRecord {
    RelayRecord {
        schema_version: RELAY_SCHEMA_VERSION,
        relay_id: relay_id.to_string(),
        chain_instance_id: inst.to_string(),
        issue: "CHX-217".to_string(),
        project: Some("mochan-skills".to_string()),
        root_coordinator_session_id: CALLER_ID.to_string(),
        status: RelayStatus::Active,
        active_hop_seq: hop_seq,
        active_bot: bot.to_string(),
        active_chat_id: chat.to_string(),
        active_dispatched_at_ms: dispatched_at,
        monitor_ttl_secs: 21_600,
        bot_sessions: BTreeMap::from([(bot.to_string(), chat.to_string())]),
        terminal_reason: None,
        pending_op: None,
        created_at_ms: send_started_at,
        updated_at_ms: dispatched_at,
        hops: vec![RelayHop {
            hop_seq,
            from_role: "coordinator".to_string(),
            from_chat_id: Some(CALLER_ID.to_string()),
            to_bot: bot.to_string(),
            to_chat_id: chat.to_string(),
            channel: if base_at.is_some() {
                RelayChannel::AgentSend
            } else {
                RelayChannel::AutomationNew
            },
            send_started_at_ms: send_started_at,
            dispatched_at_ms: dispatched_at,
            baseline_turn_at_ms: base_at,
            baseline_turn_state: base_state.map(str::to_string),
            handed_off_at_ms: None,
            subject: "handoff".to_string(),
            delivery_receipt_id: Some("rcpt-1".to_string()),
            paused_reason: None,
        }],
    }
}

pub fn relay_prompt(relay_id: &str, inst: &str, hop: u32, bot: &str) -> String {
    format_dispatch_prompt(
        relay_id,
        inst,
        hop,
        "CHX-217",
        "coordinator",
        bot,
        CALLER_ID,
        "subj",
        "body",
    )
}

pub fn settled_row(id: &str, at: u64, outcome: &str, last_asked: Option<String>) -> BotChatRow {
    BotChatRow {
        id: id.to_string(),
        home: false,
        closed: false,
        last_asked,
        last_turn: Some(BotLastTurn {
            state: "settled".to_string(),
            at: Some(at),
            outcome: Some(outcome.to_string()),
        }),
    }
}

pub fn open_row(id: &str, at: u64, last_asked: Option<String>) -> BotChatRow {
    BotChatRow {
        id: id.to_string(),
        home: false,
        closed: false,
        last_asked,
        last_turn: Some(BotLastTurn {
            state: "open".to_string(),
            at: Some(at),
            outcome: None,
        }),
    }
}
