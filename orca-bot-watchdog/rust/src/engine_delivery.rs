//! Frozen-payload idempotent delivery state machine and crash recovery helpers.

use super::relay::{RelayDiscoveryIndex, SourceValidity};
use super::{EngineError, RunReport};
use crate::fs_guard::{VerifiedDir, unlink_if_exists, write_temp_file_in_dir};
use crate::hash::deterministic_uuid_v4;
use crate::model::{
    DeliveryChannel, DeliveryRecord, FrozenAlertPayload, IncidentCandidate, IncidentKind,
    OpenBotRequest, WatchdogState, make_turn_key,
};
use crate::orca_cli::{AgentSendReq, OrcaClient, OrchSendReq, SendCallResult};
use crate::relay_model::is_relay_domain_key;
use crate::state_store::StatePersistence;
use std::collections::{BTreeMap, BTreeSet};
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
    source_key: Option<&str>,
    new_rec: &DeliveryRecord,
    now_ms: u64,
) {
    let should_record = match new_rec {
        DeliveryRecord::Delivered { .. } | DeliveryRecord::TerminalRejected { .. } => true,
        DeliveryRecord::DeliveryUncertain { reason, .. } => {
            prev_ever_ambiguous
                || !matches!(
                    reason.as_str(),
                    "settled_condition_cleared_or_replaced"
                        | "turn_closed_or_replaced"
                        | "relay_pickup_cleared_or_observed"
                )
        }
        DeliveryRecord::InFlight { .. } => false,
    };
    if should_record
        && let Some(mid) = source_key.map(str::to_string).or_else(|| {
            state
                .settled_watches
                .get(ekey)
                .and_then(|w| w.request_message_id.clone())
        })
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
    let mut to_record = Vec::new();
    for (k, rec) in &mut state.deliveries {
        let Some(kind_str) = k.strip_prefix(&prefix) else {
            continue;
        };
        if IncidentKind::parse_kind(kind_str).is_some_and(IncidentKind::is_settled_kind)
            || state.settled_watches.contains_key(k)
        {
            continue;
        }
        if let DeliveryRecord::InFlight {
            channel,
            request_id,
            ever_ambiguous,
            source_key,
            ..
        } = rec
        {
            if *ever_ambiguous
                && let Some(sk) = source_key.clone().or_else(|| {
                    state
                        .settled_watches
                        .get(k)
                        .and_then(|w| w.request_message_id.clone())
                })
            {
                to_record.push(sk);
            }
            *rec = DeliveryRecord::uncertain(
                *channel,
                request_id.clone(),
                "turn_closed_or_replaced",
                now_ms,
            );
        }
    }
    for sk in to_record {
        state.alerted_request_ids.insert(sk, now_ms);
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
    verified_relay_pickup_keys: &BTreeSet<String>,
    relay_index: &RelayDiscoveryIndex,
    open_reqs_by_chat: &BTreeMap<String, Vec<OpenBotRequest>>,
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
            source_key,
            ..
        }) = state.deliveries.get(&key).cloned()
        else {
            continue;
        };

        // 1) Independent `relay_pickup:` in-flight recovery BEFORE generic `tkey` parsing.
        let is_pickup = key.ends_with(":relay_pickup_unconfirmed")
            || source_key
                .as_deref()
                .is_some_and(|s| s.starts_with("relay_pickup:"));
        if is_pickup {
            let pk = source_key
                .as_deref()
                .or_else(|| key.strip_suffix(":relay_pickup_unconfirmed"))
                .unwrap_or("")
                .to_string();
            match relay_index.verify_relay_pickup(state, &pk, &frozen.recipient) {
                SourceValidity::Invalidated => {
                    let rec = DeliveryRecord::uncertain(
                        channel,
                        request_id,
                        "relay_pickup_cleared_or_observed",
                        now_ms,
                    );
                    record_alerted_request_if_completed(
                        state,
                        &key,
                        prev_ever_ambiguous,
                        Some(&pk),
                        &rec,
                        now_ms,
                    );
                    state.deliveries.insert(key, rec);
                    save_state(persistence, sdir, state)?;
                    continue;
                }
                SourceValidity::TemporarilyUnverifiable => continue,
                SourceValidity::Valid => {
                    let Some(req_id) = request_id else {
                        let reason = match channel {
                            DeliveryChannel::AgentSend => {
                                "agent_send_crash_recovery_without_request_id"
                            }
                            DeliveryChannel::OrchestrationSend => "inflight_missing_request_id",
                        };
                        let rec = DeliveryRecord::uncertain(channel, None, reason, now_ms);
                        record_alerted_request_if_completed(
                            state,
                            &key,
                            prev_ever_ambiguous,
                            Some(&pk),
                            &rec,
                            now_ms,
                        );
                        state.deliveries.insert(key, rec);
                        save_state(persistence, sdir, state)?;
                        continue;
                    };
                    if !verified_relay_pickup_keys.contains(&pk) {
                        continue;
                    }
                    replay_inflight_entry(
                        state,
                        key,
                        channel,
                        req_id,
                        attempts,
                        prev_ever_ambiguous,
                        frozen,
                        Some(pk),
                        sdir,
                        state_path,
                        orca,
                        persistence,
                        now_ms,
                        deadline,
                        report,
                    )?;
                    continue;
                }
            }
        }

        let Some((tkey, kind_str)) = key.rfind(':').map(|i| (&key[..i], &key[i + 1..])) else {
            let rec = DeliveryRecord::uncertain(channel, request_id, "malformed_event_key", now_ms);
            record_alerted_request_if_completed(
                state,
                &key,
                prev_ever_ambiguous,
                source_key.as_deref(),
                &rec,
                now_ms,
            );
            state.deliveries.insert(key, rec);
            save_state(persistence, sdir, state)?;
            continue;
        };
        let is_settled = IncidentKind::parse_kind(kind_str)
            .is_some_and(IncidentKind::is_settled_kind)
            || state.settled_watches.contains_key(&key);
        let eff_sk = source_key.clone().or_else(|| {
            state
                .settled_watches
                .get(&key)
                .and_then(|w| w.request_message_id.clone())
        });
        let seal_reason = if is_settled {
            "settled_condition_cleared_or_replaced"
        } else {
            "turn_closed_or_replaced"
        };

        if let Some((chat_id, tat_s)) = tkey.rsplit_once(':')
            && let Ok(turn_at_ms) = tat_s.parse::<u64>()
        {
            let validity = if let Some(ref sk) = eff_sk
                && is_relay_domain_key(sk)
            {
                let caller = frozen
                    .recipient
                    .strip_prefix("orca_session_id:")
                    .unwrap_or("");
                relay_index.verify_relay_hop_turn(state, sk, turn_at_ms, caller)
            } else {
                let ref_ts = eff_sk
                    .as_deref()
                    .and_then(|mid| {
                        open_reqs_by_chat
                            .get(chat_id)
                            .and_then(|list| list.iter().find(|r| r.message_id == mid))
                            .map(|r| r.created_at_ms)
                    })
                    .unwrap_or(turn_at_ms);
                relay_index.verify_non_relay_source(state, chat_id, None, ref_ts)
            };
            match validity {
                SourceValidity::Invalidated => {
                    let rec = DeliveryRecord::uncertain(channel, request_id, seal_reason, now_ms);
                    record_alerted_request_if_completed(
                        state,
                        &key,
                        prev_ever_ambiguous,
                        eff_sk.as_deref(),
                        &rec,
                        now_ms,
                    );
                    state.deliveries.insert(key, rec);
                    save_state(persistence, sdir, state)?;
                    continue;
                }
                SourceValidity::TemporarilyUnverifiable => continue,
                SourceValidity::Valid => {}
            }
        }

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
                record_alerted_request_if_completed(
                    state,
                    &key,
                    prev_ever_ambiguous,
                    eff_sk.as_deref(),
                    &rec,
                    now_ms,
                );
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
            record_alerted_request_if_completed(
                state,
                &key,
                prev_ever_ambiguous,
                eff_sk.as_deref(),
                &rec,
                now_ms,
            );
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
            record_alerted_request_if_completed(
                state,
                &key,
                prev_ever_ambiguous,
                eff_sk.as_deref(),
                &rec,
                now_ms,
            );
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
        replay_inflight_entry(
            state,
            key,
            channel,
            req_id,
            attempts,
            prev_ever_ambiguous,
            frozen,
            eff_sk,
            sdir,
            state_path,
            orca,
            persistence,
            now_ms,
            deadline,
            report,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn replay_inflight_entry(
    state: &mut WatchdogState,
    key: String,
    channel: DeliveryChannel,
    req_id: String,
    attempts: u32,
    prev_ever_ambiguous: bool,
    frozen: FrozenAlertPayload,
    source_key: Option<String>,
    sdir: &VerifiedDir,
    state_path: &Path,
    orca: &dyn OrcaClient,
    persistence: &dyn StatePersistence,
    now_ms: u64,
    deadline: Instant,
    report: &mut RunReport,
) -> Result<(), EngineError> {
    if attempts >= MAX_DELIVERY_ATTEMPTS {
        let rec = DeliveryRecord::uncertain(channel, Some(req_id), "max_retries_exceeded", now_ms);
        record_alerted_request_if_completed(
            state,
            &key,
            prev_ever_ambiguous,
            source_key.as_deref(),
            &rec,
            now_ms,
        );
        state.deliveries.insert(key, rec);
        return save_state(persistence, sdir, state);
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
            source_key: source_key.clone(),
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
            record_alerted_request_if_completed(
                state,
                &key,
                true,
                source_key.as_deref(),
                &rec,
                now_ms,
            );
            state.deliveries.insert(key, rec);
        }
        SendCallResult::TerminalRejected { code, summary } => {
            let rec = DeliveryRecord::rejected(channel, code, summary, now_ms);
            record_alerted_request_if_completed(
                state,
                &key,
                true,
                source_key.as_deref(),
                &rec,
                now_ms,
            );
            state.deliveries.insert(key, rec);
        }
        SendCallResult::NotDispatched { .. } => {
            state.deliveries.insert(
                key,
                DeliveryRecord::InFlight {
                    channel,
                    request_id: Some(req_id),
                    attempts,
                    ever_ambiguous: prev_ever_ambiguous,
                    frozen,
                    source_key,
                    updated_at_ms: now_ms,
                },
            );
        }
        SendCallResult::Ambiguous { .. } | SendCallResult::CompatibilityFallback { .. }
            if next >= MAX_DELIVERY_ATTEMPTS =>
        {
            let rec =
                DeliveryRecord::uncertain(channel, Some(req_id), "max_retries_exceeded", now_ms);
            record_alerted_request_if_completed(
                state,
                &key,
                true,
                source_key.as_deref(),
                &rec,
                now_ms,
            );
            state.deliveries.insert(key, rec);
        }
        _ => {}
    }
    save_state(persistence, sdir, state)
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
    let eff_sk = cand.source_key.clone().or_else(|| {
        state
            .settled_watches
            .get(ekey)
            .and_then(|w| w.request_message_id.clone())
    });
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
            source_key: eff_sk.clone(),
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
            record_alerted_request_if_completed(state, ekey, true, eff_sk.as_deref(), &rec, now_ms);
            state.deliveries.insert(ekey.to_string(), rec);
        }
        SendCallResult::NotDispatched { .. } => {
            state.deliveries.remove(ekey);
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
                    source_key: eff_sk,
                    updated_at_ms: now_ms,
                },
            );
        }
        SendCallResult::TerminalRejected { code, summary } => {
            let rec =
                DeliveryRecord::rejected(DeliveryChannel::OrchestrationSend, code, summary, now_ms);
            record_alerted_request_if_completed(state, ekey, true, eff_sk.as_deref(), &rec, now_ms);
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
                    source_key: eff_sk.clone(),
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
                SendCallResult::NotDispatched { .. } => {
                    state.deliveries.remove(ekey);
                    return save_state(persistence, sdir, state);
                }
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
                    source_key: eff_sk.clone(),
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
            record_alerted_request_if_completed(state, ekey, true, eff_sk.as_deref(), &rec, now_ms);
            state.deliveries.insert(ekey.to_string(), rec);
        }
    }
    save_state(persistence, sdir, state)
}
