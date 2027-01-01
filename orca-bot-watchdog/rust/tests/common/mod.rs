//! Shared test fixtures & mocks for integration test suites.
#![allow(dead_code)]

pub mod relay;

use orca_bot_watchdog::fs_guard::VerifiedDir;
use orca_bot_watchdog::heartbeat_fs::{ObserverPaths, WorkspaceObserver};
use orca_bot_watchdog::model::{
    AgentListResult, AgentRow, BotChatRow, BotChatsResult, BotInfo, BotLastTurn, HostScope,
    IoHeartbeatSample, OpenRequestsSnapshot, ProcessTreeSample, WatchdogState,
};
use orca_bot_watchdog::orca_cli::{
    AgentSendReq, CliCallError, OrcaClient, OrchSendReq, SendCallResult,
};
use orca_bot_watchdog::proc_inspect::ProcessInspector;
use orca_bot_watchdog::state_store::{StateError, StatePersistence, save_state_atomic};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

pub const CALLER_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
pub const CHAT_1: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
pub const CHAT_2: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
pub const TURN_AT: u64 = 1_700_000_000_000;
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn temp_home(tag: &str) -> PathBuf {
    let base = fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join(format!(
        "obw-{tag}-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    for sub in [
        "Library/Application Support/orca",
        ".orca/bots",
        ".codex/sessions",
        "alysechen/github",
    ] {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    fs::write(dir.join("Library/Application Support/orca/orcad.lock"), "1").unwrap();
    fs::write(
        dir.join("Library/Application Support/orca/orchestration.db"),
        "db",
    )
    .unwrap();
    dir
}

pub fn add_bot(home: &Path, folder: &str, name: &str) {
    let d = home.join(".orca/bots").join(folder);
    fs::create_dir_all(&d).unwrap();
    fs::write(d.join("bot.json"), format!(r#"{{"name":"{name}"}}"#)).unwrap();
}

pub fn handoff(caller: &str, kind: &str) -> String {
    format!(
        "──── From: ORCA_SESSION_ID:{} (orca_session_id:{}) ({kind}) ────\nBody",
        caller.to_uppercase(),
        caller.to_lowercase()
    )
}

pub fn open_chat(id: &str, closed: bool) -> BotChatRow {
    BotChatRow {
        id: id.to_string(),
        home: false,
        closed,
        last_asked: Some(handoff(CALLER_ID, "handoff")),
        last_turn: Some(BotLastTurn {
            state: "open".to_string(),
            at: Some(TURN_AT),
            outcome: None,
        }),
    }
}

pub fn make_agent(chat_id: &str, ws: &str, state: &str, updated_at: u64) -> AgentRow {
    AgentRow {
        orca_session_id: chat_id.to_string(),
        kind: "chat".to_string(),
        agent: "antigravity".to_string(),
        state: state.to_string(),
        worktree_id: format!("folder:{ws}"),
        workspace: ws.to_string(),
        host_id: "local".to_string(),
        updated_at,
    }
}

pub struct MockOrca {
    pub agents: Mutex<Vec<AgentRow>>,
    pub agent_list_truncated: Mutex<bool>,
    pub bots: Mutex<Vec<BotInfo>>,
    pub chats: Mutex<BTreeMap<(String, bool), Result<BotChatsResult, CliCallError>>>,
    pub open_requests: Mutex<OpenRequestsSnapshot>,
    pub orch_res: Mutex<VecDeque<SendCallResult>>,
    pub agent_res: Mutex<VecDeque<SendCallResult>>,
    pub calls: Mutex<Vec<String>>,
    pub orch_sends: Mutex<Vec<(String, String, String, String)>>,
    pub agent_sends: Mutex<Vec<(String, String, Option<String>)>>,
}

impl Default for MockOrca {
    fn default() -> Self {
        Self {
            agents: Mutex::new(Vec::new()),
            agent_list_truncated: Mutex::new(false),
            bots: Mutex::new(Vec::new()),
            chats: Mutex::new(BTreeMap::new()),
            open_requests: Mutex::new(OpenRequestsSnapshot::Unavailable),
            orch_res: Mutex::new(VecDeque::new()),
            agent_res: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
            orch_sends: Mutex::new(Vec::new()),
            agent_sends: Mutex::new(Vec::new()),
        }
    }
}

impl MockOrca {
    pub fn set_bots(&self, names: &[&str]) {
        *self.bots.lock().unwrap() = names
            .iter()
            .map(|n| BotInfo {
                name: (*n).to_string(),
                paused: false,
            })
            .collect();
    }
    pub fn set_chats(&self, bot: &str, all: bool, r: Result<BotChatsResult, CliCallError>) {
        self.chats.lock().unwrap().insert((bot.to_string(), all), r);
    }
    pub fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl OrcaClient for MockOrca {
    fn agent_list(&self, _: Instant) -> Result<AgentListResult, CliCallError> {
        self.calls.lock().unwrap().push("agent_list".to_string());
        Ok(AgentListResult {
            agents: self.agents.lock().unwrap().clone(),
            truncated: *self.agent_list_truncated.lock().unwrap(),
            host_scope: HostScope {
                host_ids: vec!["local".to_string()],
                omitted_host_ids: Vec::new(),
            },
        })
    }
    fn bot_list(&self, _: Instant) -> Result<Vec<BotInfo>, CliCallError> {
        self.calls.lock().unwrap().push("bot_list".to_string());
        Ok(self.bots.lock().unwrap().clone())
    }
    fn bot_chats(&self, bot: &str, all: bool, _: Instant) -> Result<BotChatsResult, CliCallError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("bot_chats:{bot}:{all}"));
        self.chats
            .lock()
            .unwrap()
            .get(&(bot.to_string(), all))
            .cloned()
            .unwrap_or_else(|| {
                Ok(BotChatsResult {
                    chats: Vec::new(),
                    truncated: false,
                })
            })
    }
    fn orchestration_send(&self, req: &OrchSendReq<'_>, _: Instant) -> SendCallResult {
        self.calls
            .lock()
            .unwrap()
            .push(format!("orch_send:{}", req.retry_request_id));
        self.orch_sends.lock().unwrap().push((
            req.recipient.to_string(),
            req.subject.to_string(),
            req.body_text.to_string(),
            req.retry_request_id.to_string(),
        ));
        self.orch_res
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(SendCallResult::Delivered {
                receipt_id: Some("rcpt-1".to_string()),
            })
    }
    fn agent_send(&self, req: &AgentSendReq<'_>, _: Instant) -> SendCallResult {
        self.calls.lock().unwrap().push("agent_send".to_string());
        self.agent_sends.lock().unwrap().push((
            req.recipient.to_string(),
            req.body_text.to_string(),
            req.retry_request_id.map(str::to_string),
        ));
        self.agent_res
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(SendCallResult::Delivered {
                receipt_id: Some("a-rcpt".to_string()),
            })
    }
    fn open_bot_requests(&self, _: &Path, _: Instant) -> OpenRequestsSnapshot {
        self.calls
            .lock()
            .unwrap()
            .push("open_bot_requests".to_string());
        self.open_requests.lock().unwrap().clone()
    }
}

#[derive(Default)]
pub struct MockInspector(pub Mutex<BTreeMap<String, ProcessTreeSample>>);

impl ProcessInspector for MockInspector {
    fn collect_snapshot(
        &self,
        ids: &[String],
        _: &Path,
        _: &Path,
        now_ms: u64,
    ) -> BTreeMap<String, ProcessTreeSample> {
        let m = self.0.lock().unwrap();
        ids.iter()
            .filter_map(|id| {
                m.get(id).cloned().map(|mut s| {
                    s.at_ms = now_ms;
                    (id.clone(), s)
                })
            })
            .collect()
    }
}

#[derive(Default)]
pub struct MockObserver;

impl WorkspaceObserver for MockObserver {
    fn observe(
        &self,
        _: &str,
        _: &str,
        _: &ProcessTreeSample,
        _: &ObserverPaths,
    ) -> IoHeartbeatSample {
        IoHeartbeatSample {
            io_fingerprint: "fp-const".to_string(),
            lock_paths: Vec::new(),
        }
    }
}

pub struct FailNthSave(pub u32, pub Mutex<u32>);

impl StatePersistence for FailNthSave {
    fn save_state(&self, dir: &VerifiedDir, state: &WatchdogState) -> Result<(), StateError> {
        let mut c = self.1.lock().unwrap();
        *c += 1;
        if *c == self.0 {
            return Err(StateError::new("state_write_failed", "simulated"));
        }
        save_state_atomic(dir, state)
    }
}
