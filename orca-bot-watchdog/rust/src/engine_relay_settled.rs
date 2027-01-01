//! Private relay settled-turn & global `settled_watches` reconciliation helpers.

use super::{ActiveRelayHop, RelayDiscoveryIndex, SourceValidity};
use crate::model::{
    AgentRow, BotChatRow, DeliveryRecord, IncidentCandidate, IncidentKind, OpenBotRequest,
    OpenRequestsSnapshot, SettledWatch, Thresholds, WatchdogState,
};
use crate::relay_model::is_relay_domain_key;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn has_prior_ambiguous_or_terminal_source(state: &WatchdogState, key: &str) -> bool {
    let in_watches = state.settled_watches.iter().any(|(ekey, w)| {
        w.request_message_id.as_deref() == Some(key)
            && match state.deliveries.get(ekey) {
                Some(DeliveryRecord::InFlight { ever_ambiguous, .. }) => *ever_ambiguous,
                Some(
                    DeliveryRecord::Delivered { .. }
                    | DeliveryRecord::DeliveryUncertain { .. }
                    | DeliveryRecord::TerminalRejected { .. },
                ) => true,
                None => false,
            }
    });
    in_watches
        || state.deliveries.values().any(|rec| match rec {
            DeliveryRecord::InFlight {
                ever_ambiguous,
                source_key: Some(sk),
                ..
            } => sk == key && *ever_ambiguous,
            _ => false,
        })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reconcile_relay_settled_turn(
    hop: &ActiveRelayHop,
    state: &mut WatchdogState,
    chat: &BotChatRow,
    tat: u64,
    outcome: Option<&str>,
    agents_by_chat: &BTreeMap<String, AgentRow>,
    snap_complete: bool,
    thresholds: &Thresholds,
    now_ms: u64,
    verified_settled_keys: &mut BTreeSet<String>,
    settled_candidates: &mut Vec<IncidentCandidate>,
) {
    let observed = state
        .relay_hop_watches
        .get(&hop.hop_key)
        .and_then(|w| w.observed_turn_at_ms);
    if observed != Some(tat) {
        for w in state.settled_watches.values_mut() {
            if w.chat_id == chat.id {
                w.active_condition = false;
            }
        }
        return;
    }

    for kind in [IncidentKind::TurnFailed, IncidentKind::SettledWithoutReply] {
        let ekey = format!("{}:{}:{}", chat.id, tat, kind.as_str());
        let Some(existing) = state.settled_watches.get(&ekey).and_then(|w| {
            w.active_condition.then(|| {
                (
                    w.kind,
                    w.caller_session_id.clone(),
                    w.request_message_id.clone(),
                )
            })
        }) else {
            continue;
        };
        let (w_kind, w_caller, w_sk) = existing;
        let outcome_ok = match w_kind {
            IncidentKind::TurnFailed => outcome == Some("failure"),
            IncidentKind::SettledWithoutReply => outcome == Some("success"),
            _ => false,
        };
        let recipient_ok = match state.deliveries.get(&ekey) {
            Some(DeliveryRecord::InFlight { frozen, .. }) => {
                frozen.recipient == format!("orca_session_id:{w_caller}")
            }
            _ => true,
        };
        if outcome_ok
            && recipient_ok
            && w_sk.as_deref() == Some(hop.hop_key.as_str())
            && w_caller == hop.root_coordinator_session_id
        {
            if let Some(w) = state.settled_watches.get_mut(&ekey) {
                w.last_verified_at_ms = now_ms;
            }
            verified_settled_keys.insert(ekey);
        } else if let Some(w) = state.settled_watches.get_mut(&ekey) {
            w.active_condition = false;
        }
    }

    let hop_consumed = state.alerted_request_ids.contains_key(&hop.hop_key)
        || has_prior_ambiguous_or_terminal_source(state, &hop.hop_key);
    if hop_consumed {
        return;
    }

    if outcome == Some("failure") {
        let ekey = format!("{}:{}:{}", chat.id, tat, IncidentKind::TurnFailed.as_str());
        if !state.deliveries.contains_key(&ekey) {
            state.settled_watches.insert(
                ekey.clone(),
                SettledWatch {
                    bot_name: hop.bot_name.clone(),
                    chat_id: chat.id.clone(),
                    turn_at_ms: tat,
                    kind: IncidentKind::TurnFailed,
                    caller_session_id: hop.root_coordinator_session_id.clone(),
                    request_message_id: Some(hop.hop_key.clone()),
                    active_condition: true,
                    last_verified_at_ms: now_ms,
                },
            );
            verified_settled_keys.insert(ekey);
            settled_candidates.push(IncidentCandidate {
                bot_name: hop.bot_name.clone(),
                chat_id: chat.id.clone(),
                turn_at_ms: tat,
                caller_session_id: hop.root_coordinator_session_id.clone(),
                kind: IncidentKind::TurnFailed,
                duration_secs: now_ms.saturating_sub(tat) / 1_000,
                leaf_summaries: Vec::new(),
                lock_paths: Vec::new(),
                source_key: Some(hop.hop_key.clone()),
            });
        }
    }

    if outcome == Some("success") {
        let ekey = format!(
            "{}:{}:{}",
            chat.id,
            tat,
            IncidentKind::SettledWithoutReply.as_str()
        );
        if !state.deliveries.contains_key(&ekey) {
            let is_working = agents_by_chat
                .get(&chat.id)
                .is_some_and(|r| r.state == "working");
            let elapsed_ms = now_ms.saturating_sub(tat);
            let threshold_ms = thresholds.settled_unanswered_secs.saturating_mul(1_000);
            if elapsed_ms >= threshold_ms && snap_complete && !is_working {
                state.settled_watches.insert(
                    ekey.clone(),
                    SettledWatch {
                        bot_name: hop.bot_name.clone(),
                        chat_id: chat.id.clone(),
                        turn_at_ms: tat,
                        kind: IncidentKind::SettledWithoutReply,
                        caller_session_id: hop.root_coordinator_session_id.clone(),
                        request_message_id: Some(hop.hop_key.clone()),
                        active_condition: true,
                        last_verified_at_ms: now_ms,
                    },
                );
                verified_settled_keys.insert(ekey);
                settled_candidates.push(IncidentCandidate {
                    bot_name: hop.bot_name.clone(),
                    chat_id: chat.id.clone(),
                    turn_at_ms: tat,
                    caller_session_id: hop.root_coordinator_session_id.clone(),
                    kind: IncidentKind::SettledWithoutReply,
                    duration_secs: elapsed_ms / 1_000,
                    leaf_summaries: Vec::new(),
                    lock_paths: Vec::new(),
                    source_key: Some(hop.hop_key.clone()),
                });
            }
        }
    }
}

/// Site ③ global `settled_watches` post-recheck uniting `open_reqs` and `relay_index`.
pub(crate) fn reconcile_global_settled_watches(
    state: &mut WatchdogState,
    open_reqs: &OpenRequestsSnapshot,
    all_open_reqs_by_chat: &BTreeMap<String, Vec<OpenBotRequest>>,
    relay_index: &RelayDiscoveryIndex,
    verified_settled_keys: &mut BTreeSet<String>,
    keep_settled_recheck: &mut bool,
) {
    let open_auth = matches!(open_reqs, OpenRequestsSnapshot::Authoritative(_));
    let keys: Vec<String> = state.settled_watches.keys().cloned().collect();
    for ekey in keys {
        let Some(w) = state.settled_watches.get(&ekey).cloned() else {
            continue;
        };
        if !w.active_condition {
            continue;
        }
        if let Some(ref sk) = w.request_message_id
            && is_relay_domain_key(sk)
        {
            match relay_index.verify_relay_hop_turn(state, sk, w.turn_at_ms, &w.caller_session_id) {
                SourceValidity::Valid => {}
                SourceValidity::Invalidated => {
                    if let Some(wm) = state.settled_watches.get_mut(&ekey) {
                        wm.active_condition = false;
                    }
                    verified_settled_keys.remove(&ekey);
                }
                SourceValidity::TemporarilyUnverifiable => {
                    verified_settled_keys.remove(&ekey);
                    *keep_settled_recheck = true;
                }
            }
            continue;
        }

        let mut ref_ts = w.turn_at_ms;
        if open_auth && let Some(ref bound_mid) = w.request_message_id {
            let matched = all_open_reqs_by_chat.get(&w.chat_id).and_then(|list| {
                list.iter().find(|r| {
                    r.message_id == *bound_mid && r.caller_session_id == w.caller_session_id
                })
            });
            match matched {
                Some(r) => ref_ts = r.created_at_ms,
                None => {
                    if let Some(wm) = state.settled_watches.get_mut(&ekey) {
                        wm.active_condition = false;
                    }
                    verified_settled_keys.remove(&ekey);
                    continue;
                }
            }
        }
        match relay_index.verify_non_relay_source(state, &w.chat_id, None, ref_ts) {
            SourceValidity::Valid => {}
            SourceValidity::Invalidated => {
                if let Some(wm) = state.settled_watches.get_mut(&ekey) {
                    wm.active_condition = false;
                }
                verified_settled_keys.remove(&ekey);
            }
            SourceValidity::TemporarilyUnverifiable => {
                verified_settled_keys.remove(&ekey);
                *keep_settled_recheck = true;
            }
        }
    }
}
