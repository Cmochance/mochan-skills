//! Private relay settled-turn & global `settled_watches` reconciliation helpers.

use super::{ActiveRelayHop, RelayDiscoveryIndex, SourceValidity, evaluate_unpicked_relay_hop};
use crate::engine::delivery::seal_open_turn_inflight;
use crate::model::{
    AgentRow, BotChatRow, DeliveryRecord, IncidentCandidate, IncidentKind, OpenBotRequest,
    OpenRequestsSnapshot, SettledWatch, Thresholds, WatchdogState,
};
use crate::relay_model::is_relay_domain_key;
use std::collections::{BTreeMap, BTreeSet};

fn has_inflight_for_hop(state: &WatchdogState, hop_key: &str) -> bool {
    state.deliveries.iter().any(|(ekey, rec)| match rec {
        DeliveryRecord::InFlight { source_key, .. } => {
            source_key.as_deref() == Some(hop_key)
                || state
                    .settled_watches
                    .get(ekey)
                    .and_then(|w| w.request_message_id.as_deref())
                    == Some(hop_key)
        }
        _ => false,
    })
}

pub(crate) fn retire_completed_closed_relay_watches(
    state: &mut WatchdogState,
    dropped_confirm_ticks: u32,
) {
    let completed_hops: Vec<String> = state
        .relay_hop_watches
        .iter()
        .filter(|(hk, w)| {
            w.observed_turn_at_ms.is_some()
                && w.closed_or_missing_ticks >= dropped_confirm_ticks
                && state.alerted_request_ids.contains_key(*hk)
                && !has_inflight_for_hop(state, hk)
        })
        .map(|(hk, _)| hk.clone())
        .collect();
    if completed_hops.is_empty() {
        return;
    }
    let set: BTreeSet<String> = completed_hops.into_iter().collect();
    for w in state.settled_watches.values_mut() {
        if w.request_message_id
            .as_deref()
            .is_some_and(|sk| set.contains(sk))
        {
            w.active_condition = false;
        }
    }
}

pub(crate) fn is_closed_relay_hop_alert_settled(
    state: &WatchdogState,
    hop: &ActiveRelayHop,
    dropped_confirm_ticks: u32,
) -> bool {
    state.relay_hop_watches.get(&hop.hop_key).is_some_and(|w| {
        w.observed_turn_at_ms.is_some() && w.closed_or_missing_ticks >= dropped_confirm_ticks
    }) && state.alerted_request_ids.contains_key(&hop.hop_key)
        && !has_inflight_for_hop(state, &hop.hop_key)
}

fn clear_tracked_turns_preserving_settled(state: &mut WatchdogState, chat_id: &str, now_ms: u64) {
    let stale: Vec<_> = state
        .tracked_turns
        .iter()
        .filter(|(_, t)| t.chat_id == chat_id)
        .map(|(k, t)| (k.clone(), t.turn_at_ms))
        .collect();
    for (sk, oat) in stale {
        state.tracked_turns.remove(&sk);
        seal_open_turn_inflight(state, chat_id, oat, now_ms);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reconcile_closed_or_missing_relay_hop(
    hop: &ActiveRelayHop,
    state: &mut WatchdogState,
    chat_opt: Option<&BotChatRow>,
    thresholds: &Thresholds,
    now_ms: u64,
    verified_settled_keys: &mut BTreeSet<String>,
    settled_candidates: &mut Vec<IncidentCandidate>,
) {
    let Some(obs_tat) = state
        .relay_hop_watches
        .get(&hop.hop_key)
        .and_then(|w| w.observed_turn_at_ms)
    else {
        clear_tracked_turns_preserving_settled(state, &hop.chat_id, now_ms);
        return;
    };
    let expected_recipient = format!("orca_session_id:{}", hop.root_coordinator_session_id);

    // 1) Take over any matching in-flight alert into `settled_watches` BEFORE clearing tracked turns.
    let existing_inflight = [IncidentKind::SessionDropped, IncidentKind::TurnFailed]
        .into_iter()
        .find_map(|kind| {
            let ekey = format!("{}:{}:{}", hop.chat_id, obs_tat, kind.as_str());
            let matched = matches!(
                state.deliveries.get(&ekey),
                Some(DeliveryRecord::InFlight { frozen, source_key, .. })
                if frozen.recipient == expected_recipient
                    && (source_key.as_deref() == Some(hop.hop_key.as_str())
                        || state
                            .settled_watches
                            .get(&ekey)
                            .and_then(|w| w.request_message_id.as_deref())
                            == Some(hop.hop_key.as_str()))
            );
            matched.then_some((ekey, kind))
        });

    if let Some((existing_ekey, existing_kind)) = existing_inflight {
        state.settled_watches.insert(
            existing_ekey.clone(),
            SettledWatch {
                bot_name: hop.bot_name.clone(),
                chat_id: hop.chat_id.clone(),
                turn_at_ms: obs_tat,
                kind: existing_kind,
                caller_session_id: hop.root_coordinator_session_id.clone(),
                request_message_id: Some(hop.hop_key.clone()),
                active_condition: true,
                last_verified_at_ms: now_ms,
            },
        );
        for (k, w) in &mut state.settled_watches {
            if w.chat_id == hop.chat_id && *k != existing_ekey {
                w.active_condition = false;
            }
        }
        verified_settled_keys.insert(existing_ekey);
        if let Some(w) = state.relay_hop_watches.get_mut(&hop.hop_key) {
            w.closed_or_missing_ticks = w
                .closed_or_missing_ticks
                .max(thresholds.dropped_confirm_ticks);
        }
        clear_tracked_turns_preserving_settled(state, &hop.chat_id, now_ms);
        return;
    }

    // 2) No matching in-flight alert: clear tracked turns, increment counter, and emit once at threshold.
    clear_tracked_turns_preserving_settled(state, &hop.chat_id, now_ms);
    for w in state.settled_watches.values_mut() {
        if w.chat_id == hop.chat_id {
            w.active_condition = false;
        }
    }
    let ticks = if let Some(w) = state.relay_hop_watches.get_mut(&hop.hop_key) {
        w.closed_or_missing_ticks = w.closed_or_missing_ticks.saturating_add(1);
        w.closed_or_missing_ticks
    } else {
        0
    };
    if ticks < thresholds.dropped_confirm_ticks {
        return;
    }
    if state.alerted_request_ids.contains_key(&hop.hop_key)
        || has_prior_ambiguous_or_terminal_source(state, &hop.hop_key)
    {
        return;
    }
    let kind = if chat_opt.is_some_and(|c| {
        c.closed
            && c.last_turn.as_ref().is_some_and(|lt| {
                lt.at == Some(obs_tat) && lt.outcome.as_deref() == Some("failure")
            })
    }) {
        IncidentKind::TurnFailed
    } else {
        IncidentKind::SessionDropped
    };
    let ekey = format!("{}:{}:{}", hop.chat_id, obs_tat, kind.as_str());
    if !state.deliveries.contains_key(&ekey) {
        state.settled_watches.insert(
            ekey.clone(),
            SettledWatch {
                bot_name: hop.bot_name.clone(),
                chat_id: hop.chat_id.clone(),
                turn_at_ms: obs_tat,
                kind,
                caller_session_id: hop.root_coordinator_session_id.clone(),
                request_message_id: Some(hop.hop_key.clone()),
                active_condition: true,
                last_verified_at_ms: now_ms,
            },
        );
        verified_settled_keys.insert(ekey);
        settled_candidates.push(IncidentCandidate {
            bot_name: hop.bot_name.clone(),
            chat_id: hop.chat_id.clone(),
            turn_at_ms: obs_tat,
            caller_session_id: hop.root_coordinator_session_id.clone(),
            kind,
            duration_secs: now_ms.saturating_sub(obs_tat) / 1_000,
            leaf_summaries: Vec::new(),
            lock_paths: Vec::new(),
            source_key: Some(hop.hop_key.clone()),
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reconcile_missing_relay_hops(
    relay_index: &RelayDiscoveryIndex,
    state: &mut WatchdogState,
    reconciled_chat_ids: &BTreeSet<String>,
    bots_queried_all: &BTreeSet<String>,
    agents_by_chat: &BTreeMap<String, AgentRow>,
    snap_complete: bool,
    thresholds: &Thresholds,
    now_ms: u64,
    verified_settled_keys: &mut BTreeSet<String>,
    verified_relay_pickup_keys: &mut BTreeSet<String>,
    settled_candidates: &mut Vec<IncidentCandidate>,
) {
    for hop in relay_index.active_by_chat.values() {
        if reconciled_chat_ids.contains(&hop.chat_id) || !bots_queried_all.contains(&hop.bot_name) {
            continue;
        }
        let observed = state
            .relay_hop_watches
            .get(&hop.hop_key)
            .and_then(|w| w.observed_turn_at_ms);
        if observed.is_none() {
            evaluate_unpicked_relay_hop(
                hop,
                state,
                agents_by_chat,
                snap_complete,
                thresholds,
                now_ms,
                verified_relay_pickup_keys,
                settled_candidates,
            );
        } else {
            reconcile_closed_or_missing_relay_hop(
                hop,
                state,
                None,
                thresholds,
                now_ms,
                verified_settled_keys,
                settled_candidates,
            );
        }
    }
}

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
