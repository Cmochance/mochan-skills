//! Frozen-payload idempotent delivery state machine and crash recovery helpers.

use super::{EngineError, RunReport};
use crate::fs_guard::{VerifiedDir, unlink_if_exists, write_temp_file_in_dir};
use crate::hash::deterministic_uuid_v4;
use crate::model::{
    DeliveryChannel, DeliveryRecord, FrozenAlertPayload, IncidentCandidate, IncidentKind,
    WatchdogState, make_turn_key,
};
use crate::orca_cli::{AgentSendReq, OrcaClient, OrchSendReq, SendCallResult};
use crate::state_store::StatePersistence;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

const MAX_DELIVERY_ATTEMPTS: u32 = 3;

pub(super) fn save_state(
    p: &dyn StatePersistence,
    dir: &VerifiedDir,
    st: &WatchdogState,
) -> Result<(), EngineError> {
    p.save_state(dir, st)
        .map_err(|e| EngineError::state_err(e.code, e.message))
}

fn record_alerted_request_if_completed(
    state: &mut WatchdogState,
    ekey: &str,
    prev_ever_ambiguous: bool,
    new_rec: &DeliveryRecord,
    now_ms: u64,
) {
    let should_record = match new_rec {
        DeliveryRecord::Delivered { .. } | DeliveryRecord::TerminalRejected { .. } => true,
        DeliveryRecord::DeliveryUncertain { reason, .. } => {
            !(!prev_ever_ambiguous && reason == "settled_condition_cleared_or_replaced")
        }
        DeliveryRecord::InFlight { .. } => false,
    };
    if should_record
        && let Some(mid) = state
            .settled_watches
            .get(ekey)
            .and_then(|w| w.request_message_id.clone())
    {
        state.alerted_request_ids.insert(mid, now_ms);
    }
}

pub(super) fn seal_open_turn_inflight(
    state: &mut WatchdogState,
    chat_id: &str,
    turn_at_ms: u64,
    now_ms: u64,
) {
    let prefix = format!("{}:", make_turn_key(chat_id, turn_at_ms));
    for (k, rec) in &mut state.deliveries {
        let Some(kind_str) = k.strip_prefix(&prefix) else {
            continue;
        };
        if IncidentKind::parse_kind(kind_str).is_some_and(IncidentKind::is_settled_kind) {
            continue;
        }
        if let DeliveryRecord::InFlight {
            channel,
            request_id,
            ..
        } = rec
        {
            *rec = DeliveryRecord::uncertain(
                *channel,
                request_id.clone(),
                "turn_closed_or_replaced",
                now_ms,
            );
        }
    }
}

fn build_frozen_payload(c: &IncidentCandidate) -> FrozenAlertPayload {
    let subject = format!(
        "[orca-bot-watchdog] {} ({})",
        c.bot_name,
        c.kind.headline_zh()
    );
    let mut body = format!(
        "专职 Bot `{}` 会话 `{}` 触发看门狗只读告警。\n\n- **异常类型**：{} (`{}`)\n- **持续时长**：约 {} 秒\n- **回合时间戳**：`{}`\n",
        c.bot_name,
        c.chat_id,
        c.kind.headline_zh(),
        c.kind.as_str(),
        c.duration_secs,
        c.turn_at_ms,
    );
    if !c.leaf_summaries.is_empty() {
        body.push_str(&format!(
            "- **可疑末端子进程**：{}\n",
            c.leaf_summaries.join(", ")
        ));
    }
    if !c.lock_paths.is_empty() {
        body.push_str(&format!("- **关联编译锁**：{}\n", c.lock_paths.join(", ")));
    }
    body.push_str(
        "\n看门狗采用纯只读模式，未终止任何业务子进程（纯后台单向告警，请勿向 orca:background-tasks 回复邮件，直接检查并处置上述 Bot 会话）。",
    );
    FrozenAlertPayload {
        recipient: format!("orca_session_id:{}", c.caller_session_id),
        subject,
        body,
    }
}

fn send_orch_temp(
    sdir: &VerifiedDir,
    state_path: &Path,
    orca: &dyn OrcaClient,
    frozen: &FrozenAlertPayload,
    req_id: &str,
    deadline: Instant,
) -> Result<SendCallResult, EngineError> {
    let alerts_dir = sdir
        .open_or_create_private_child("alerts")
        .map_err(|e| EngineError::state_err("alerts_dir_failed", e))?;
    let tmp = write_temp_file_in_dir(&alerts_dir, "alert", frozen.body.as_bytes(), 0o600)
        .map_err(|e| EngineError::state_err("alert_file_failed", e))?;
    let body_file = state_path.join("alerts").join(&tmp);
    let req = OrchSendReq {
        recipient: &frozen.recipient,
        subject: &frozen.subject,
        body_file: &body_file,
        body_text: &frozen.body,
        retry_request_id: req_id,
    };
    let out = orca.orchestration_send(&req, deadline);
    let _ = unlink_if_exists(&alerts_dir, &tmp);
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn recover_inflight(
    state: &mut WatchdogState,
    verified_open_keys: &BTreeSet<String>,
    verified_settled_keys: &BTreeSet<String>,
    sdir: &VerifiedDir,
    state_path: &Path,
    orca: &dyn OrcaClient,
    persistence: &dyn StatePersistence,
    now_ms: u64,
    deadline: Instant,
    report: &mut RunReport,
) -> Result<(), EngineError> {
    let keys: Vec<String> = state
        .deliveries
        .iter()
        .filter(|(_, r)| r.is_inflight())
        .map(|(k, _)| k.clone())
        .collect();
    for key in keys {
        let Some(DeliveryRecord::InFlight {
            channel,
            request_id,
            attempts,
            ever_ambiguous: prev_ever_ambiguous,
            frozen,
            ..
        }) = state.deliveries.get(&key).cloned()
        else {
            continue;
        };
        let Some((tkey, kind_str)) = key.rfind(':').map(|i| (&key[..i], &key[i + 1..])) else {
            let rec = DeliveryRecord::uncertain(channel, request_id, "malformed_event_key", now_ms);
            record_alerted_request_if_completed(state, &key, prev_ever_ambiguous, &rec, now_ms);
            state.deliveries.insert(key, rec);
            save_state(persistence, sdir, state)?;
            continue;
        };
        let is_settled =
            IncidentKind::parse_kind(kind_str).is_some_and(IncidentKind::is_settled_kind);
        if is_settled {
            let watch_valid = state.settled_watches.get(&key).is_some_and(|w| {
                w.active_condition
                    && frozen.recipient == format!("orca_session_id:{}", w.caller_session_id)
            });
            if !watch_valid {
                let rec = DeliveryRecord::uncertain(
                    channel,
                    request_id,
                    "settled_condition_cleared_or_replaced",
                    now_ms,
                );
                record_alerted_request_if_completed(state, &key, prev_ever_ambiguous, &rec, now_ms);
                state.deliveries.insert(key, rec);
                save_state(persistence, sdir, state)?;
                continue;
            }
        } else if state
            .tracked_turns
            .get(tkey)
            .is_none_or(|t| t.caller_session_id.is_empty())
        {
            let rec =
                DeliveryRecord::uncertain(channel, request_id, "turn_closed_or_replaced", now_ms);
            record_alerted_request_if_completed(state, &key, prev_ever_ambiguous, &rec, now_ms);
            state.deliveries.insert(key, rec);
            save_state(persistence, sdir, state)?;
            continue;
        }
        let Some(req_id) = request_id else {
            let reason = match channel {
                DeliveryChannel::AgentSend => "agent_send_crash_recovery_without_request_id",
                DeliveryChannel::OrchestrationSend => "inflight_missing_request_id",
            };
            let rec = DeliveryRecord::uncertain(channel, None, reason, now_ms);
            record_alerted_request_if_completed(state, &key, prev_ever_ambiguous, &rec, now_ms);
            state.deliveries.insert(key, rec);
            save_state(persistence, sdir, state)?;
            continue;
        };
        if is_settled {
            if !verified_settled_keys.contains(&key) {
                continue;
            }
        } else if !verified_open_keys.contains(tkey) {
            continue;
        }
        if attempts >= MAX_DELIVERY_ATTEMPTS {
            let rec =
                DeliveryRecord::uncertain(channel, Some(req_id), "max_retries_exceeded", now_ms);
            record_alerted_request_if_completed(state, &key, prev_ever_ambiguous, &rec, now_ms);
            state.deliveries.insert(key, rec);
            save_state(persistence, sdir, state)?;
            continue;
        }
        let next = attempts.saturating_add(1);
        state.deliveries.insert(
            key.clone(),
            DeliveryRecord::InFlight {
                channel,
                request_id: Some(req_id.clone()),
                attempts: next,
                ever_ambiguous: true,
                frozen: frozen.clone(),
                updated_at_ms: now_ms,
            },
        );
        save_state(persistence, sdir, state)?;

        let out = match channel {
            DeliveryChannel::OrchestrationSend => {
                send_orch_temp(sdir, state_path, orca, &frozen, &req_id, deadline)?
            }
            DeliveryChannel::AgentSend => orca.agent_send(
                &AgentSendReq {
                    recipient: &frozen.recipient,
                    body_text: &frozen.body,
                    retry_request_id: Some(&req_id),
                },
                deadline,
            ),
        };
        match out {
            SendCallResult::Delivered { receipt_id } => {
                report.alerts_delivered += 1;
                let rec = DeliveryRecord::Delivered {
                    channel,
                    receipt_id,
                    updated_at_ms: now_ms,
                };
                record_alerted_request_if_completed(state, &key, true, &rec, now_ms);
                state.deliveries.insert(key, rec);
            }
            SendCallResult::TerminalRejected { code, summary } => {
                let rec = DeliveryRecord::rejected(channel, code, summary, now_ms);
                record_alerted_request_if_completed(state, &key, true, &rec, now_ms);
                state.deliveries.insert(key, rec);
            }
            SendCallResult::Ambiguous { .. } | SendCallResult::CompatibilityFallback { .. }
                if next >= MAX_DELIVERY_ATTEMPTS =>
            {
                let rec = DeliveryRecord::uncertain(
                    channel,
                    Some(req_id),
                    "max_retries_exceeded",
                    now_ms,
                );
                record_alerted_request_if_completed(state, &key, true, &rec, now_ms);
                state.deliveries.insert(key, rec);
            }
            _ => {}
        }
        save_state(persistence, sdir, state)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_new_alert(
    state: &mut WatchdogState,
    ekey: &str,
    cand: &IncidentCandidate,
    sdir: &VerifiedDir,
    state_path: &Path,
    orca: &dyn OrcaClient,
    persistence: &dyn StatePersistence,
    now_ms: u64,
    deadline: Instant,
    report: &mut RunReport,
) -> Result<(), EngineError> {
    if cand.caller_session_id.trim().is_empty() {
        return Ok(());
    }
    let frozen = build_frozen_payload(cand);
    let req_id = deterministic_uuid_v4("orca-bot-watchdog", ekey);
    state.deliveries.insert(
        ekey.to_string(),
        DeliveryRecord::InFlight {
            channel: DeliveryChannel::OrchestrationSend,
            request_id: Some(req_id.clone()),
            attempts: 1,
            ever_ambiguous: false,
            frozen: frozen.clone(),
            updated_at_ms: now_ms,
        },
    );
    save_state(persistence, sdir, state)?;
    match send_orch_temp(sdir, state_path, orca, &frozen, &req_id, deadline)? {
        SendCallResult::Delivered { receipt_id } => {
            report.alerts_delivered += 1;
            let rec = DeliveryRecord::Delivered {
                channel: DeliveryChannel::OrchestrationSend,
                receipt_id,
                updated_at_ms: now_ms,
            };
            record_alerted_request_if_completed(state, ekey, true, &rec, now_ms);
            state.deliveries.insert(ekey.to_string(), rec);
        }
        SendCallResult::Ambiguous { .. } => {
            state.deliveries.insert(
                ekey.to_string(),
                DeliveryRecord::InFlight {
                    channel: DeliveryChannel::OrchestrationSend,
                    request_id: Some(req_id),
                    attempts: 1,
                    ever_ambiguous: true,
                    frozen,
                    updated_at_ms: now_ms,
                },
            );
        }
        SendCallResult::TerminalRejected { code, summary } => {
            let rec =
                DeliveryRecord::rejected(DeliveryChannel::OrchestrationSend, code, summary, now_ms);
            record_alerted_request_if_completed(state, ekey, true, &rec, now_ms);
            state.deliveries.insert(ekey.to_string(), rec);
        }
        SendCallResult::CompatibilityFallback { .. } => {
            state.deliveries.insert(
                ekey.to_string(),
                DeliveryRecord::InFlight {
                    channel: DeliveryChannel::AgentSend,
                    request_id: None,
                    attempts: 1,
                    ever_ambiguous: false,
                    frozen: frozen.clone(),
                    updated_at_ms: now_ms,
                },
            );
            save_state(persistence, sdir, state)?;
            let rec = match orca.agent_send(
                &AgentSendReq {
                    recipient: &frozen.recipient,
                    body_text: &frozen.body,
                    retry_request_id: None,
                },
                deadline,
            ) {
                SendCallResult::Delivered { receipt_id } => {
                    report.alerts_delivered += 1;
                    DeliveryRecord::Delivered {
                        channel: DeliveryChannel::AgentSend,
                        receipt_id,
                        updated_at_ms: now_ms,
                    }
                }
                SendCallResult::Ambiguous {
                    server_request_id: Some(srv),
                    ..
                } => DeliveryRecord::InFlight {
                    channel: DeliveryChannel::AgentSend,
                    request_id: Some(srv),
                    attempts: 1,
                    ever_ambiguous: true,
                    frozen,
                    updated_at_ms: now_ms,
                },
                SendCallResult::Ambiguous {
                    server_request_id: None,
                    summary,
                    ..
                } => DeliveryRecord::uncertain(DeliveryChannel::AgentSend, None, summary, now_ms),
                SendCallResult::TerminalRejected { code, summary }
                | SendCallResult::CompatibilityFallback { code, summary } => {
                    DeliveryRecord::rejected(DeliveryChannel::AgentSend, code, summary, now_ms)
                }
            };
            record_alerted_request_if_completed(state, ekey, true, &rec, now_ms);
            state.deliveries.insert(ekey.to_string(), rec);
        }
    }
    save_state(persistence, sdir, state)
}
