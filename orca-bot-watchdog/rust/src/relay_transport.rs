//! Public domain transport trait for `orca-bot-relay`, `OrcaCliRunner` impl,
//! and 4-step automation run polling.

#[path = "relay_cleanup.rs"]
mod cleanup;

pub use cleanup::CleanupSweepReport;
pub(crate) use cleanup::{step0_sweep_other_relays, sweep_cleanup_markers};

use crate::model::{AgentListResult, BotChatsResult};
use crate::orca_cli::{
    AgentSendReq, CliCallError, DEFAULT_STDOUT_CAP, OrcaCliRunner, OrcaClient, RawJsonOutcome,
    SendCallResult,
};
use crate::relay_model::{
    PendingOpKind, RelayChannel, RelayHop, RelayRecord, RelayStatus, normalize_session_uuid,
    push_hop_bounded,
};
use crate::relay_store::{RelayRecordWriter, RelayStore, validate_automation_id};
use serde_json::{Map, Value};
use std::thread;
use std::time::{Duration, Instant};

const RUNS_POLL_INTERVAL_MS: u64 = 60;
const CLEANUP_REMOVE_GRACE_MS: u64 = 1_500;

#[derive(Debug, Clone)]
pub struct AutoCreateReq<'a> {
    pub bot_name: &'a str,
    pub name: &'a str,
    pub prompt: &'a str,
    pub agent: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoCallResult<T> {
    Ok(T),
    NotDispatched {
        code: String,
        summary: String,
    },
    Rejected {
        code: Option<String>,
        summary: String,
    },
    Ambiguous {
        code: String,
        summary: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoRunRow {
    pub id: String,
    pub status: String,
    pub chat_session_id: Option<String>,
}

pub trait RelayOrcaTransport {
    fn create_disabled_automation(
        &self,
        req: &AutoCreateReq<'_>,
        deadline: Instant,
    ) -> AutoCallResult<String>;
    fn run_automation(&self, auto_id: &str, deadline: Instant) -> AutoCallResult<String>;
    fn list_automation_runs(
        &self,
        auto_id: &str,
        deadline: Instant,
    ) -> AutoCallResult<Vec<AutoRunRow>>;
    fn remove_automation(&self, auto_id: &str, deadline: Instant) -> AutoCallResult<bool>;
    fn list_bot_chats(
        &self,
        bot_name: &str,
        include_all: bool,
        deadline: Instant,
    ) -> Result<BotChatsResult, CliCallError>;
    fn list_agents(&self, deadline: Instant) -> Result<AgentListResult, CliCallError>;
    fn send_agent_message(&self, req: &AgentSendReq<'_>, deadline: Instant) -> SendCallResult;
}

fn json_val<'a>(obj: &'a Map<String, Value>, path: &[&str]) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    let mut cur = obj.get(*first)?;
    for key in rest {
        cur = cur.as_object()?.get(*key)?;
    }
    Some(cur)
}

pub(crate) fn is_automation_not_found(code: Option<&str>, summary: &str) -> bool {
    code == Some("not_found")
        || (code == Some("runtime_error")
            && summary
                .to_ascii_lowercase()
                .contains("automation not found"))
}

fn map_raw_outcome<T, F>(out: RawJsonOutcome, decode: F) -> AutoCallResult<T>
where
    F: FnOnce(&Map<String, Value>) -> AutoCallResult<T>,
{
    match out {
        RawJsonOutcome::Ok(obj) => decode(&obj),
        RawJsonOutcome::NotDispatched { code, summary } => AutoCallResult::NotDispatched {
            code: code.to_string(),
            summary,
        },
        RawJsonOutcome::Rejected {
            code,
            summary,
            request_sent,
            ..
        } => {
            let c = code.as_deref().unwrap_or("");
            if matches!(
                c,
                "runtime_unavailable" | "runtime_timeout" | "remote_runtime_unavailable"
            ) {
                if request_sent == Some(false) {
                    AutoCallResult::NotDispatched {
                        code: c.to_string(),
                        summary,
                    }
                } else {
                    AutoCallResult::Ambiguous {
                        code: c.to_string(),
                        summary,
                    }
                }
            } else if c == "operation_unknown" {
                AutoCallResult::Ambiguous {
                    code: c.to_string(),
                    summary,
                }
            } else {
                AutoCallResult::Rejected { code, summary }
            }
        }
        RawJsonOutcome::Truncated => AutoCallResult::Ambiguous {
            code: "stdout_truncated".to_string(),
            summary: "orca stdout exceeded cap".to_string(),
        },
        RawJsonOutcome::Ambiguous { code, summary } => AutoCallResult::Ambiguous {
            code: code.to_string(),
            summary,
        },
    }
}

impl RelayOrcaTransport for OrcaCliRunner {
    fn create_disabled_automation(
        &self,
        req: &AutoCreateReq<'_>,
        deadline: Instant,
    ) -> AutoCallResult<String> {
        let mut args = vec![
            "automations",
            "create",
            "--environment",
            "local",
            "--bot",
            req.bot_name,
            "--runs-in",
            "new",
            "--results-to",
            "none",
            "--disabled",
            "--trigger",
            "weekly",
            "--name",
            req.name,
            "--prompt",
            req.prompt,
        ];
        if let Some(a) = req.agent {
            args.extend(["--agent", a]);
        }
        if let Some(m) = req.model {
            args.extend(["--model", m]);
        }
        if let Some(e) = req.effort {
            args.extend(["--effort", e]);
        }
        args.push("--json");
        map_raw_outcome(
            self.run_json(&args, DEFAULT_STDOUT_CAP, deadline),
            |obj| match json_val(obj, &["result", "automation", "id"])
                .and_then(Value::as_str)
                .filter(|s| validate_automation_id(s))
            {
                Some(id) => AutoCallResult::Ok(id.to_string()),
                None => AutoCallResult::Ambiguous {
                    code: "schema_invalid".to_string(),
                    summary: "automations create missing valid result.automation.id".to_string(),
                },
            },
        )
    }

    fn run_automation(&self, auto_id: &str, deadline: Instant) -> AutoCallResult<String> {
        let args = [
            "automations",
            "run",
            "--environment",
            "local",
            "--id",
            auto_id,
            "--json",
        ];
        map_raw_outcome(
            self.run_json(&args, DEFAULT_STDOUT_CAP, deadline),
            |obj| match json_val(obj, &["result", "runId"])
                .and_then(Value::as_str)
                .filter(|s| validate_automation_id(s))
            {
                Some(id) => AutoCallResult::Ok(id.to_string()),
                None => AutoCallResult::Ambiguous {
                    code: "schema_invalid".to_string(),
                    summary: "automations run missing valid result.runId".to_string(),
                },
            },
        )
    }

    fn list_automation_runs(
        &self,
        auto_id: &str,
        deadline: Instant,
    ) -> AutoCallResult<Vec<AutoRunRow>> {
        let args = [
            "automations",
            "runs",
            "--environment",
            "local",
            "--id",
            auto_id,
            "--json",
        ];
        map_raw_outcome(self.run_json(&args, DEFAULT_STDOUT_CAP, deadline), |obj| {
            let Some(arr) = json_val(obj, &["result", "runs"]).and_then(Value::as_array) else {
                return AutoCallResult::Ambiguous {
                    code: "schema_invalid".to_string(),
                    summary: "automations runs missing result.runs array".to_string(),
                };
            };
            let rows = arr
                .iter()
                .filter_map(|item| {
                    let o = item.as_object()?;
                    let id = o.get("id")?.as_str()?.to_string();
                    let status = o.get("status")?.as_str()?.to_string();
                    let chat_session_id = o
                        .get("chatSessionId")
                        .and_then(Value::as_str)
                        .and_then(|s| normalize_session_uuid(s).ok());
                    Some(AutoRunRow {
                        id,
                        status,
                        chat_session_id,
                    })
                })
                .collect();
            AutoCallResult::Ok(rows)
        })
    }

    fn remove_automation(&self, auto_id: &str, deadline: Instant) -> AutoCallResult<bool> {
        let args = [
            "automations",
            "remove",
            "--environment",
            "local",
            "--id",
            auto_id,
            "--json",
        ];
        match self.run_json(&args, DEFAULT_STDOUT_CAP, deadline) {
            RawJsonOutcome::Ok(obj) => {
                let removed = json_val(&obj, &["result", "removed"])
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                AutoCallResult::Ok(removed)
            }
            RawJsonOutcome::Rejected {
                ref code,
                ref summary,
                ..
            } if is_automation_not_found(code.as_deref(), summary) => AutoCallResult::Ok(true),
            other => map_raw_outcome(other, |_| AutoCallResult::Ok(false)),
        }
    }

    fn list_bot_chats(
        &self,
        bot_name: &str,
        include_all: bool,
        deadline: Instant,
    ) -> Result<BotChatsResult, CliCallError> {
        self.bot_chats(bot_name, include_all, deadline)
    }

    fn list_agents(&self, deadline: Instant) -> Result<AgentListResult, CliCallError> {
        self.agent_list(deadline)
    }

    fn send_agent_message(&self, req: &AgentSendReq<'_>, deadline: Instant) -> SendCallResult {
        self.agent_send(req, deadline)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunPollVerdict {
    Dispatched {
        chat_session_id: String,
        run_id: String,
    },
    FailedNoChat(String),
    Unknown(String),
}

pub(crate) fn remove_grace_deadline(deadline: Instant) -> Instant {
    deadline.max(Instant::now() + Duration::from_millis(CLEANUP_REMOVE_GRACE_MS))
}

pub(crate) fn try_remove_with_grace(
    transport: &dyn RelayOrcaTransport,
    auto_id: &str,
    deadline: Instant,
) -> bool {
    matches!(
        transport.remove_automation(auto_id, remove_grace_deadline(deadline)),
        AutoCallResult::Ok(true)
    )
}

pub(crate) fn select_target_run<'a>(
    runs: &'a [AutoRunRow],
    expected_run_id: Option<&str>,
) -> Option<&'a AutoRunRow> {
    if let Some(rid) = expected_run_id {
        runs.iter().find(|r| r.id == rid)
    } else if runs.len() == 1 {
        runs.first()
    } else {
        None
    }
}

pub(crate) fn poll_automation_until_settled(
    transport: &dyn RelayOrcaTransport,
    auto_id: &str,
    expected_run_id: Option<&str>,
    root_uuid: &str,
    deadline: Instant,
) -> RunPollVerdict {
    loop {
        match transport.list_automation_runs(auto_id, deadline) {
            AutoCallResult::Ok(runs) => {
                if let Some(row) = select_target_run(&runs, expected_run_id) {
                    if matches!(row.status.as_str(), "dispatched" | "completed") {
                        match row
                            .chat_session_id
                            .as_deref()
                            .and_then(|s| normalize_session_uuid(s).ok())
                        {
                            Some(cid) if cid != root_uuid => {
                                return RunPollVerdict::Dispatched {
                                    chat_session_id: cid,
                                    run_id: row.id.clone(),
                                };
                            }
                            _ => {
                                return RunPollVerdict::Unknown(
                                    "automation run settled without valid non-root chatSessionId"
                                        .to_string(),
                                );
                            }
                        }
                    }
                    if row.status == "dispatch_failed" && row.chat_session_id.is_none() {
                        return RunPollVerdict::FailedNoChat(
                            "automation run reported dispatch_failed".to_string(),
                        );
                    }
                    if !matches!(row.status.as_str(), "pending" | "dispatching") {
                        return RunPollVerdict::Unknown(format!(
                            "automation run entered status {}",
                            row.status
                        ));
                    }
                }
                if Instant::now() >= deadline {
                    return RunPollVerdict::Unknown(
                        "automation run did not reach dispatched before deadline".to_string(),
                    );
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                thread::sleep(rem.min(Duration::from_millis(RUNS_POLL_INTERVAL_MS)));
            }
            AutoCallResult::NotDispatched { summary, .. }
            | AutoCallResult::Rejected { summary, .. }
            | AutoCallResult::Ambiguous { summary, .. } => {
                return RunPollVerdict::Unknown(summary);
            }
        }
    }
}

pub(crate) fn abort_pending_or_purge_empty_init(
    store: &RelayStore,
    writer: &dyn RelayRecordWriter,
    rec: &mut RelayRecord,
    now_ms: u64,
) -> Result<(), String> {
    if rec.hops.is_empty() {
        writer.delete_relay(store, &rec.relay_id)
    } else {
        rec.pending_op = None;
        rec.updated_at_ms = now_ms;
        writer.write_relay(store, rec)
    }
}

pub(crate) fn commit_pending_automation_hop(
    rec: &mut RelayRecord,
    chat_session_id: String,
    receipt_id: Option<String>,
    now_ms: u64,
) -> Result<(), &'static str> {
    let pend = rec.pending_op.as_ref().ok_or("no_pending_op")?;
    if pend.op_kind != PendingOpKind::DispatchAutomationNew {
        return Err("pending_op_conflict");
    }
    let to_bot = pend.to_bot.clone().ok_or("missing_to_bot")?;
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
            to_chat_id: chat_session_id.clone(),
            channel: RelayChannel::AutomationNew,
            send_started_at_ms: pend.started_at_ms,
            dispatched_at_ms: now_ms,
            baseline_turn_at_ms: None,
            baseline_turn_state: None,
            handed_off_at_ms: None,
            subject: pend.subject.clone(),
            delivery_receipt_id: receipt_id,
            paused_reason: None,
        },
    );
    rec.status = RelayStatus::Active;
    rec.active_hop_seq = hop_seq;
    rec.active_bot = to_bot.clone();
    rec.active_chat_id = chat_session_id.clone();
    rec.active_dispatched_at_ms = now_ms;
    rec.bot_sessions.insert(to_bot, chat_session_id);
    rec.terminal_reason = None;
    rec.pending_op = None;
    rec.updated_at_ms = now_ms;
    Ok(())
}
