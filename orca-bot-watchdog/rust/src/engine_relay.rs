//! Watchdog-side read-only relay discovery index, queued-vs-picked-up separation,
//! independent `relay_pickup:` timeout candidates, and three-state `SourceValidity` verification.

#[path = "engine_relay_settled.rs"]
mod settled;

pub(super) use settled::{
    has_prior_ambiguous_or_terminal_source, is_closed_relay_hop_alert_settled,
    reconcile_closed_or_missing_relay_hop, reconcile_global_settled_watches,
    reconcile_missing_relay_hops, reconcile_relay_settled_turn,
    retire_completed_closed_relay_watches,
};

use crate::model::{
    AgentRow, BotChatRow, DeliveryRecord, IncidentCandidate, IncidentKind, Thresholds,
    WatchdogState,
};
use crate::orca_cli::parse_leading_handoff_envelope;
use crate::relay_model::{
    RelayHopWatch, RelayStamp, RelayStatus, has_leading_relay_prefix, is_live_relay_record,
    parse_leading_relay_header, relay_hop_key, relay_pickup_key,
};
use crate::relay_store::RelaySnapshot;
use std::collections::{BTreeMap, BTreeSet};

const PICKUP_CORRELATION_SLOP_MS: u64 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceValidity {
    Valid,
    Invalidated,
    TemporarilyUnverifiable,
}

#[derive(Debug, Clone)]
pub(super) struct ActiveRelayHop {
    pub relay_id: String,
    pub chain_instance_id: String,
    pub hop_seq: u32,
    pub hop_key: String,
    pub pickup_key: String,
    pub bot_name: String,
    pub chat_id: String,
    pub root_coordinator_session_id: String,
    pub send_started_at_ms: u64,
    pub dispatched_at_ms: u64,
    pub baseline_turn_at_ms: Option<u64>,
    pub baseline_turn_state: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct RelayDiscoveryIndex {
    pub authoritative: bool,
    pub active_by_chat: BTreeMap<String, ActiveRelayHop>,
    pub active_by_hop_key: BTreeMap<String, ActiveRelayHop>,
    pub active_by_pickup_key: BTreeMap<String, ActiveRelayHop>,
    pub active_domain_keys: BTreeSet<String>,
    pub conflicted_chats: BTreeSet<String>,
    pub handed_off_by_chat: BTreeMap<String, u64>,
}

pub(super) fn relay_allows_stage1_idle(
    snap: &RelaySnapshot,
    last_stamp: Option<&RelayStamp>,
    now_ms: u64,
) -> bool {
    let RelaySnapshot::Authoritative { records, stamp } = snap else {
        return false;
    };
    if records.iter().any(|r| is_live_relay_record(r, now_ms)) {
        return false;
    }
    last_stamp == Some(stamp)
}

/// Pure read-only health summary for `status` & `doctor` (checks snapshot validity and chat conflicts).
pub(super) fn check_relay_snapshot_health(
    snap: &RelaySnapshot,
    now_ms: u64,
) -> (bool, String, usize, usize) {
    let RelaySnapshot::Authoritative { records, stamp } = snap else {
        let code = match snap {
            RelaySnapshot::Unavailable(c) => *c,
            RelaySnapshot::Authoritative { .. } => unreachable!(),
        };
        return (false, format!("relay_state_unavailable:{code}"), 0, 0);
    };
    let mut active_by_chat: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut active_count = 0usize;
    let mut pending_count = 0usize;
    for rec in records {
        if rec.pending_op.is_some() || rec.status == RelayStatus::Initializing {
            pending_count += 1;
        }
        if rec.status == RelayStatus::Active && is_live_relay_record(rec, now_ms) {
            active_count += 1;
            active_by_chat
                .entry(rec.active_chat_id.clone())
                .or_default()
                .push(rec.relay_id.clone());
        }
    }
    let conflicts: Vec<String> = active_by_chat
        .into_iter()
        .filter_map(|(cid, mut ids)| {
            if ids.len() > 1 {
                ids.sort();
                Some(format!("{cid}:{}", ids.join(",")))
            } else {
                None
            }
        })
        .collect();
    if !conflicts.is_empty() {
        return (
            false,
            format!("relay_chat_conflict:{}", conflicts.join(";")),
            active_count,
            pending_count,
        );
    }
    if !stamp.dir_exists {
        return (true, "not initialized yet".to_string(), 0, 0);
    }
    (
        true,
        format!("healthy (active={active_count}, pending={pending_count})"),
        active_count,
        pending_count,
    )
}

impl RelayDiscoveryIndex {
    pub(super) fn build(
        snap: &RelaySnapshot,
        matched_bot_sessions: &BTreeMap<String, (String, u64)>,
        chat_bot_cache: &BTreeMap<String, String>,
        now_ms: u64,
        diagnostics: &mut Vec<String>,
    ) -> Self {
        let RelaySnapshot::Authoritative { records, .. } = snap else {
            return Self::default();
        };
        let mut idx = Self {
            authoritative: true,
            ..Default::default()
        };

        let mut grouped: BTreeMap<String, Vec<ActiveRelayHop>> = BTreeMap::new();
        for rec in records {
            for hop in &rec.hops {
                if let Some(ho) = hop.handed_off_at_ms {
                    idx.handed_off_by_chat
                        .entry(hop.to_chat_id.clone())
                        .and_modify(|prev| *prev = (*prev).max(ho))
                        .or_insert(ho);
                }
            }
            if !matches!(rec.status, RelayStatus::Active | RelayStatus::Initializing)
                && !rec.active_chat_id.is_empty()
            {
                idx.handed_off_by_chat
                    .entry(rec.active_chat_id.clone())
                    .and_modify(|prev| *prev = (*prev).max(rec.updated_at_ms))
                    .or_insert(rec.updated_at_ms);
            }

            if rec.status != RelayStatus::Active || !is_live_relay_record(rec, now_ms) {
                continue;
            }
            let root = &rec.root_coordinator_session_id;
            let invalid_root = root == &rec.active_chat_id
                || rec.hops.iter().any(|h| &h.to_chat_id == root)
                || matched_bot_sessions.contains_key(root)
                || chat_bot_cache.contains_key(root);
            if invalid_root {
                diagnostics.push(format!("relay_invalid_root:{}", rec.relay_id));
                continue;
            }
            let matched_hop = rec
                .hops
                .iter()
                .rev()
                .find(|h| h.hop_seq == rec.active_hop_seq);
            let hop_key = relay_hop_key(&rec.relay_id, &rec.chain_instance_id, rec.active_hop_seq);
            let pickup_key =
                relay_pickup_key(&rec.relay_id, &rec.chain_instance_id, rec.active_hop_seq);
            grouped
                .entry(rec.active_chat_id.clone())
                .or_default()
                .push(ActiveRelayHop {
                    relay_id: rec.relay_id.clone(),
                    chain_instance_id: rec.chain_instance_id.clone(),
                    hop_seq: rec.active_hop_seq,
                    hop_key,
                    pickup_key,
                    bot_name: rec.active_bot.clone(),
                    chat_id: rec.active_chat_id.clone(),
                    root_coordinator_session_id: root.clone(),
                    send_started_at_ms: matched_hop
                        .map(|h| h.send_started_at_ms)
                        .unwrap_or(rec.active_dispatched_at_ms),
                    dispatched_at_ms: matched_hop
                        .map(|h| h.dispatched_at_ms)
                        .unwrap_or(rec.active_dispatched_at_ms),
                    baseline_turn_at_ms: matched_hop.and_then(|h| h.baseline_turn_at_ms),
                    baseline_turn_state: matched_hop.and_then(|h| h.baseline_turn_state.clone()),
                });
        }

        for (chat_id, mut list) in grouped {
            if list.len() > 1 {
                list.sort_by(|a, b| a.relay_id.cmp(&b.relay_id));
                let ids: Vec<&str> = list.iter().map(|h| h.relay_id.as_str()).collect();
                diagnostics.push(format!("relay_chat_conflict:{chat_id}:{}", ids.join(",")));
                idx.conflicted_chats.insert(chat_id);
                continue;
            }
            let hop = list.remove(0);
            idx.active_domain_keys.insert(hop.hop_key.clone());
            idx.active_domain_keys.insert(hop.pickup_key.clone());
            idx.active_by_hop_key
                .insert(hop.hop_key.clone(), hop.clone());
            idx.active_by_pickup_key
                .insert(hop.pickup_key.clone(), hop.clone());
            idx.active_by_chat.insert(chat_id, hop);
        }
        idx
    }

    pub(super) fn verify_relay_hop_turn(
        &self,
        state: &WatchdogState,
        hop_key: &str,
        turn_at_ms: u64,
        expected_caller: &str,
    ) -> SourceValidity {
        if !self.authoritative {
            return SourceValidity::TemporarilyUnverifiable;
        }
        let Some(hop) = self.active_by_hop_key.get(hop_key) else {
            return SourceValidity::Invalidated;
        };
        if hop.root_coordinator_session_id != expected_caller {
            return SourceValidity::Invalidated;
        }
        let observed = state
            .relay_hop_watches
            .get(hop_key)
            .and_then(|w| w.observed_turn_at_ms);
        if observed == Some(turn_at_ms) {
            SourceValidity::Valid
        } else {
            SourceValidity::Invalidated
        }
    }

    pub(super) fn verify_relay_pickup(
        &self,
        state: &WatchdogState,
        pickup_key: &str,
        recipient: &str,
    ) -> SourceValidity {
        if !self.authoritative {
            return SourceValidity::TemporarilyUnverifiable;
        }
        let Some(hop) = self.active_by_pickup_key.get(pickup_key) else {
            return SourceValidity::Invalidated;
        };
        if recipient != format!("orca_session_id:{}", hop.root_coordinator_session_id) {
            return SourceValidity::Invalidated;
        }
        let observed = state
            .relay_hop_watches
            .get(&hop.hop_key)
            .and_then(|w| w.observed_turn_at_ms);
        if observed.is_some() {
            SourceValidity::Invalidated
        } else {
            SourceValidity::Valid
        }
    }

    /// Isolates ordinary non-relay sessions from broken relay JSON unless relay evidence exists.
    pub(super) fn verify_non_relay_source(
        &self,
        state: &WatchdogState,
        chat_id: &str,
        last_asked: Option<&str>,
        ref_ts_ms: u64,
    ) -> SourceValidity {
        if self.authoritative {
            if self.active_by_chat.contains_key(chat_id) || self.conflicted_chats.contains(chat_id)
            {
                return SourceValidity::Invalidated;
            }
            if self
                .handed_off_by_chat
                .get(chat_id)
                .is_some_and(|&ho| ho >= ref_ts_ms)
            {
                return SourceValidity::Invalidated;
            }
            SourceValidity::Valid
        } else {
            let has_evidence = last_asked.is_some_and(has_leading_relay_prefix)
                || state
                    .relay_hop_watches
                    .values()
                    .any(|w| w.chat_id == chat_id);
            if has_evidence {
                SourceValidity::TemporarilyUnverifiable
            } else {
                SourceValidity::Valid
            }
        }
    }
}

pub(super) enum RelayChatAction {
    NotActiveRelay,
    HandledNoTurn,
    ConfirmedTurn(Box<ActiveRelayHop>),
}

fn headerless_pickup_proven(hop: &ActiveRelayHop, tat: u64) -> bool {
    if let Some(base_at) = hop.baseline_turn_at_ms {
        tat > base_at && tat.saturating_add(PICKUP_CORRELATION_SLOP_MS) >= hop.send_started_at_ms
    } else if hop.baseline_turn_state.is_none() {
        tat.saturating_add(PICKUP_CORRELATION_SLOP_MS) >= hop.send_started_at_ms
    } else {
        false
    }
}

fn pickup_confirmed_for_chat(hop: &ActiveRelayHop, chat: &BotChatRow, tat: u64) -> bool {
    if let Some(la) = chat.last_asked.as_deref() {
        if has_leading_relay_prefix(la) {
            return parse_leading_relay_header(la).is_some_and(|h| {
                h.relay_id == hop.relay_id
                    && h.chain_instance_id == hop.chain_instance_id
                    && h.hop_seq == hop.hop_seq
            });
        }
        if parse_leading_handoff_envelope(la, &chat.id).is_some() {
            return false;
        }
    }
    headerless_pickup_proven(hop, tat)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_unpicked_relay_hop(
    hop: &ActiveRelayHop,
    state: &mut WatchdogState,
    agents_by_chat: &BTreeMap<String, AgentRow>,
    snap_complete: bool,
    thresholds: &Thresholds,
    now_ms: u64,
    verified_pickup_keys: &mut BTreeSet<String>,
    pickup_candidates: &mut Vec<IncidentCandidate>,
) {
    let watch = state
        .relay_hop_watches
        .entry(hop.hop_key.clone())
        .or_insert_with(|| RelayHopWatch {
            relay_id: hop.relay_id.clone(),
            chain_instance_id: hop.chain_instance_id.clone(),
            hop_seq: hop.hop_seq,
            bot_name: hop.bot_name.clone(),
            chat_id: hop.chat_id.clone(),
            root_coordinator_session_id: hop.root_coordinator_session_id.clone(),
            observed_turn_at_ms: None,
            idle_waiting_since_ms: None,
            closed_or_missing_ticks: 0,
        });
    verified_pickup_keys.insert(hop.pickup_key.clone());

    let is_working = agents_by_chat
        .get(&hop.chat_id)
        .is_some_and(|r| r.state == "working");
    let idle_elapsed_ms = if is_working {
        watch.idle_waiting_since_ms = None;
        0
    } else if snap_complete {
        let since = *watch.idle_waiting_since_ms.get_or_insert(now_ms);
        now_ms.saturating_sub(since)
    } else {
        0
    };
    let total_elapsed_ms = now_ms.saturating_sub(hop.dispatched_at_ms);
    let idle_due = snap_complete
        && !is_working
        && idle_elapsed_ms >= thresholds.relay_pickup_idle_secs.saturating_mul(1_000);
    let max_due = total_elapsed_ms >= thresholds.relay_pickup_max_secs.saturating_mul(1_000);

    let pickup_ekey = format!("{}:relay_pickup_unconfirmed", hop.pickup_key);
    let already_inflight = state.deliveries.values().any(|d| match d {
        DeliveryRecord::InFlight {
            source_key: Some(sk),
            ..
        } => sk == &hop.pickup_key,
        _ => false,
    });
    if (idle_due || max_due)
        && !state.deliveries.contains_key(&pickup_ekey)
        && !state.alerted_request_ids.contains_key(&hop.pickup_key)
        && !already_inflight
    {
        pickup_candidates.push(IncidentCandidate {
            bot_name: hop.bot_name.clone(),
            chat_id: hop.chat_id.clone(),
            turn_at_ms: 0,
            caller_session_id: hop.root_coordinator_session_id.clone(),
            kind: IncidentKind::RelayPickupUnconfirmed,
            duration_secs: (total_elapsed_ms / 1_000).max(idle_elapsed_ms / 1_000),
            leaf_summaries: Vec::new(),
            lock_paths: Vec::new(),
            source_key: Some(hop.pickup_key.clone()),
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_active_relay_chat(
    relay_index: &RelayDiscoveryIndex,
    state: &mut WatchdogState,
    chat: &BotChatRow,
    agents_by_chat: &BTreeMap<String, AgentRow>,
    snap_complete: bool,
    thresholds: &Thresholds,
    now_ms: u64,
    verified_pickup_keys: &mut BTreeSet<String>,
    pickup_candidates: &mut Vec<IncidentCandidate>,
    diagnostics: &mut Vec<String>,
) -> RelayChatAction {
    if relay_index.conflicted_chats.contains(&chat.id) {
        return RelayChatAction::HandledNoTurn;
    }
    let Some(hop) = relay_index.active_by_chat.get(&chat.id).cloned() else {
        return RelayChatAction::NotActiveRelay;
    };
    if chat.home {
        diagnostics.push(format!("relay_target_is_home:{}:{}", hop.relay_id, chat.id));
        return RelayChatAction::HandledNoTurn;
    }
    let watch = state
        .relay_hop_watches
        .entry(hop.hop_key.clone())
        .or_insert_with(|| RelayHopWatch {
            relay_id: hop.relay_id.clone(),
            chain_instance_id: hop.chain_instance_id.clone(),
            hop_seq: hop.hop_seq,
            bot_name: hop.bot_name.clone(),
            chat_id: hop.chat_id.clone(),
            root_coordinator_session_id: hop.root_coordinator_session_id.clone(),
            observed_turn_at_ms: None,
            idle_waiting_since_ms: None,
            closed_or_missing_ticks: 0,
        });
    if !chat.closed && !chat.home {
        watch.closed_or_missing_ticks = 0;
    }

    let turn_at = (!chat.closed)
        .then(|| {
            chat.last_turn
                .as_ref()
                .and_then(|lt| lt.at)
                .filter(|&a| a > 0)
        })
        .flatten();

    if watch.observed_turn_at_ms.is_none()
        && let Some(tat) = turn_at
        && pickup_confirmed_for_chat(&hop, chat, tat)
    {
        watch.observed_turn_at_ms = Some(tat);
        watch.idle_waiting_since_ms = None;
    }

    if state
        .relay_hop_watches
        .get(&hop.hop_key)
        .and_then(|w| w.observed_turn_at_ms)
        .is_some()
    {
        return RelayChatAction::ConfirmedTurn(Box::new(hop));
    }

    evaluate_unpicked_relay_hop(
        &hop,
        state,
        agents_by_chat,
        snap_complete,
        thresholds,
        now_ms,
        verified_pickup_keys,
        pickup_candidates,
    );
    RelayChatAction::HandledNoTurn
}
