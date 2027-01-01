//! Stage 2 bot folder scanning, chat polling, unified default/`--all` reconciliation,
//! Phase B unmapped `--all` early-stop backfill, and relay/settled-turn dispatch.

#[path = "engine_discovery_settled.rs"]
mod settled;

use super::delivery::seal_open_turn_inflight;
use super::relay::{
    RelayChatAction, RelayDiscoveryIndex, SourceValidity, evaluate_active_relay_chat,
    reconcile_closed_or_missing_relay_hop, reconcile_relay_settled_turn,
};
use crate::fs_guard::{VerifiedDir, read_regular_owned_in_dir, try_list_verified_dir_names};
use crate::model::{
    AgentRow, BotChatRow, DeliveryRecord, IncidentCandidate, OpenBotRequest, OpenRequestsSnapshot,
    Thresholds, WatchdogState, make_turn_key,
};
use crate::orca_cli::{OrcaClient, parse_leading_handoff_envelope};
use crate::relay_model::{has_leading_relay_prefix, is_relay_domain_key};
use settled::reconcile_settled_chat;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

const MAX_BOT_JSON_BYTES: usize = 65_536;
const SETTLED_CORRELATION_SLOP_MS: u64 = 5_000;

pub(crate) fn scan_bot_folders(orca_bots_dir: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Ok(dir) = VerifiedDir::open_existing(orca_bots_dir) else {
        return map;
    };
    for folder in try_list_verified_dir_names(&dir).unwrap_or_default() {
        let Ok(Some(sub)) = dir.open_child_dir_skip_regular(&folder) else {
            continue;
        };
        let Ok(Some(bytes)) = read_regular_owned_in_dir(&sub, "bot.json", MAX_BOT_JSON_BYTES)
        else {
            continue;
        };
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some(name) = v
                .get("name")
                .and_then(|n| n.as_str())
                .filter(|s| !s.is_empty())
        {
            map.insert(folder, name.to_string());
        }
    }
    map
}

pub(super) struct DiscoveredTurn {
    pub bot_name: String,
    pub chat_id: String,
    pub turn_at_ms: u64,
    pub caller_session_id: String,
    pub source_key: Option<String>,
}

#[derive(Default)]
pub(super) struct DiscoveryBatch {
    pub open_turns: Vec<DiscoveredTurn>,
    pub settled_candidates: Vec<IncidentCandidate>,
    pub verified_settled_keys: BTreeSet<String>,
    pub verified_relay_pickup_keys: BTreeSet<String>,
    pub known_chat_ids: BTreeSet<String>,
    pub reconciled_chat_ids: BTreeSet<String>,
    pub bots_queried_all: BTreeSet<String>,
    pub refuted_mapped_req_chats: BTreeSet<String>,
    pub keep_settled_recheck: bool,
    pub had_err: bool,
}

impl DiscoveryBatch {
    pub(super) fn merge(&mut self, other: Self) {
        self.open_turns.extend(other.open_turns);
        self.settled_candidates.extend(other.settled_candidates);
        self.verified_settled_keys
            .extend(other.verified_settled_keys);
        self.verified_relay_pickup_keys
            .extend(other.verified_relay_pickup_keys);
        self.known_chat_ids.extend(other.known_chat_ids);
        self.reconciled_chat_ids.extend(other.reconciled_chat_ids);
        self.bots_queried_all.extend(other.bots_queried_all);
        self.refuted_mapped_req_chats
            .extend(other.refuted_mapped_req_chats);
        self.keep_settled_recheck |= other.keep_settled_recheck;
        self.had_err |= other.had_err;
    }
}

pub(super) struct DiscoveryContext<'a> {
    pub agents_by_chat: &'a BTreeMap<String, AgentRow>,
    pub snap_complete: bool,
    pub open_reqs: &'a OpenRequestsSnapshot,
    pub reqs_by_chat: &'a BTreeMap<String, Vec<OpenBotRequest>>,
    pub mapped_req_bots: &'a BTreeMap<String, String>,
    pub relay_index: &'a RelayDiscoveryIndex,
    pub thresholds: &'a Thresholds,
    pub now_ms: u64,
}

impl DiscoveryContext<'_> {
    pub(super) fn has_tracked_source_for_chat(&self, cid: &str) -> bool {
        self.reqs_by_chat.contains_key(cid) || self.relay_index.active_by_chat.contains_key(cid)
    }
}

pub(crate) fn resolve_agent_bot_name_any(
    workspace: &str,
    orca_bots_dir: &Path,
    bots_dir_canon: &Path,
    folders: &BTreeMap<String, String>,
    known_bots: &BTreeSet<String>,
) -> Option<String> {
    if workspace.contains('/') {
        let p = Path::new(workspace);
        let parent = p.parent()?;
        if parent != orca_bots_dir && parent != bots_dir_canon {
            return None;
        }
        let fname = p.file_name()?.to_str()?;
        let bn = folders.get(fname)?;
        return known_bots.contains(bn).then(|| bn.clone());
    }
    if known_bots.contains(workspace) {
        return Some(workspace.to_string());
    }
    let bn = folders.get(workspace)?;
    known_bots.contains(bn).then(|| bn.clone())
}

fn is_open_missing_timestamp(c: &BotChatRow) -> bool {
    !c.closed
        && !c.home
        && c.last_turn
            .as_ref()
            .is_some_and(|lt| lt.state == "open" && lt.at.is_none_or(|at| at == 0))
}

fn clear_all_tracked_turns_for_chat(state: &mut WatchdogState, chat_id: &str, now_ms: u64) {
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

fn clear_tracked_turns_for_bot_chat(
    state: &mut WatchdogState,
    bot_name: &str,
    chat_id: &str,
    now_ms: u64,
) {
    let stale: Vec<_> = state
        .tracked_turns
        .iter()
        .filter(|(_, t)| t.bot_name == bot_name && t.chat_id == chat_id)
        .map(|(k, t)| (k.clone(), t.turn_at_ms))
        .collect();
    for (sk, oat) in stale {
        state.tracked_turns.remove(&sk);
        seal_open_turn_inflight(state, chat_id, oat, now_ms);
    }
}

fn deactivate_settled_watches_for_chat(
    state: &mut WatchdogState,
    chat_id: &str,
    keep_turn_at_ms: Option<u64>,
) {
    for watch in state.settled_watches.values_mut() {
        if watch.chat_id == chat_id && keep_turn_at_ms != Some(watch.turn_at_ms) {
            watch.active_condition = false;
        }
    }
}

fn deactivate_settled_watches_for_bot_chat(
    state: &mut WatchdogState,
    bot_name: &str,
    chat_id: &str,
) {
    for watch in state.settled_watches.values_mut() {
        if watch.bot_name == bot_name && watch.chat_id == chat_id {
            watch.active_condition = false;
        }
    }
}

fn inflight_recipient_matches(state: &WatchdogState, ekey: &str, caller: &str) -> bool {
    match state.deliveries.get(ekey) {
        Some(DeliveryRecord::InFlight { frozen, .. }) => {
            frozen.recipient == format!("orca_session_id:{caller}")
        }
        _ => true,
    }
}

fn envelope_matches_caller(last_asked: Option<&str>, chat_id: &str, caller: &str) -> bool {
    match last_asked {
        None => true,
        Some(la) => parse_leading_handoff_envelope(la, chat_id)
            .is_some_and(|env| env.caller_session_id == caller),
    }
}

fn reconcile_observed_chat(
    ctx: &DiscoveryContext<'_>,
    state: &mut WatchdogState,
    bot_name: &str,
    chat: BotChatRow,
    batch: &mut DiscoveryBatch,
    diagnostics: &mut Vec<String>,
) {
    if !batch.reconciled_chat_ids.insert(chat.id.clone()) {
        return;
    }
    if is_open_missing_timestamp(&chat) {
        diagnostics.push(format!("missing_turn_timestamp:{}", chat.id));
        if state.tracked_turns.values().any(|t| t.chat_id == chat.id) {
            batch.had_err = true;
        }
        return;
    }

    match evaluate_active_relay_chat(
        ctx.relay_index,
        state,
        &chat,
        ctx.agents_by_chat,
        ctx.snap_complete,
        ctx.thresholds,
        ctx.now_ms,
        &mut batch.verified_relay_pickup_keys,
        &mut batch.settled_candidates,
        diagnostics,
    ) {
        RelayChatAction::HandledNoTurn => {
            clear_all_tracked_turns_for_chat(state, &chat.id, ctx.now_ms);
            deactivate_settled_watches_for_chat(state, &chat.id, None);
            return;
        }
        RelayChatAction::ConfirmedTurn(hop) => {
            let observed = state
                .relay_hop_watches
                .get(&hop.hop_key)
                .and_then(|w| w.observed_turn_at_ms);
            let open_at = chat
                .last_turn
                .as_ref()
                .filter(|lt| !chat.closed && !chat.home && lt.state == "open")
                .and_then(|lt| lt.at)
                .filter(|&at| at > 0);
            if let Some(tat) = open_at {
                if observed == Some(tat) {
                    deactivate_settled_watches_for_chat(state, &chat.id, None);
                    let old: Vec<_> = state
                        .tracked_turns
                        .iter()
                        .filter(|(_, t)| t.chat_id == chat.id && t.turn_at_ms != tat)
                        .map(|(k, t)| (k.clone(), t.turn_at_ms))
                        .collect();
                    for (ok, oat) in old {
                        state.tracked_turns.remove(&ok);
                        seal_open_turn_inflight(state, &chat.id, oat, ctx.now_ms);
                    }
                    batch.open_turns.push(DiscoveredTurn {
                        bot_name: bot_name.to_string(),
                        chat_id: chat.id,
                        turn_at_ms: tat,
                        caller_session_id: hop.root_coordinator_session_id,
                        source_key: Some(hop.hop_key),
                    });
                } else {
                    clear_all_tracked_turns_for_chat(state, &chat.id, ctx.now_ms);
                    deactivate_settled_watches_for_chat(state, &chat.id, None);
                }
                return;
            }
            let settled = chat
                .last_turn
                .as_ref()
                .filter(|lt| !chat.closed && !chat.home && lt.state == "settled")
                .and_then(|lt| {
                    lt.at
                        .filter(|&at| at > 0)
                        .map(|at| (at, lt.outcome.as_deref()))
                });
            if let Some((tat, outcome)) = settled {
                clear_all_tracked_turns_for_chat(state, &chat.id, ctx.now_ms);
                deactivate_settled_watches_for_chat(state, &chat.id, Some(tat));
                reconcile_relay_settled_turn(
                    &hop,
                    state,
                    &chat,
                    tat,
                    outcome,
                    ctx.agents_by_chat,
                    ctx.snap_complete,
                    ctx.thresholds,
                    ctx.now_ms,
                    &mut batch.verified_settled_keys,
                    &mut batch.settled_candidates,
                );
                return;
            }
            if chat.closed && !chat.home {
                reconcile_closed_or_missing_relay_hop(
                    &hop,
                    state,
                    Some(&chat),
                    ctx.thresholds,
                    ctx.now_ms,
                    &mut batch.verified_settled_keys,
                    &mut batch.settled_candidates,
                );
                return;
            }
            clear_all_tracked_turns_for_chat(state, &chat.id, ctx.now_ms);
            deactivate_settled_watches_for_chat(state, &chat.id, None);
            return;
        }
        RelayChatAction::NotActiveRelay => {}
    }

    let open_at = chat
        .last_turn
        .as_ref()
        .filter(|lt| !chat.closed && !chat.home && lt.state == "open")
        .and_then(|lt| lt.at)
        .filter(|&at| at > 0);
    if let Some(tat) = open_at {
        deactivate_settled_watches_for_chat(state, &chat.id, None);
        let old: Vec<_> = state
            .tracked_turns
            .iter()
            .filter(|(_, t)| t.chat_id == chat.id && t.turn_at_ms != tat)
            .map(|(k, t)| (k.clone(), t.turn_at_ms))
            .collect();
        for (ok, oat) in old {
            state.tracked_turns.remove(&ok);
            seal_open_turn_inflight(state, &chat.id, oat, ctx.now_ms);
        }
        let tkey = make_turn_key(&chat.id, tat);
        if let Some(env) = chat
            .last_asked
            .as_deref()
            .and_then(|la| parse_leading_handoff_envelope(la, &chat.id))
        {
            match ctx.relay_index.verify_non_relay_source(
                state,
                &chat.id,
                chat.last_asked.as_deref(),
                tat,
            ) {
                SourceValidity::Valid => batch.open_turns.push(DiscoveredTurn {
                    bot_name: bot_name.to_string(),
                    chat_id: chat.id,
                    turn_at_ms: tat,
                    caller_session_id: env.caller_session_id,
                    source_key: None,
                }),
                SourceValidity::Invalidated => {
                    if state.tracked_turns.remove(&tkey).is_some() {
                        seal_open_turn_inflight(state, &chat.id, tat, ctx.now_ms);
                    }
                }
                SourceValidity::TemporarilyUnverifiable => batch.keep_settled_recheck = true,
            }
        } else if chat.last_asked.is_none()
            && let Some(prev) = state.tracked_turns.get(&tkey).cloned()
            && !prev.caller_session_id.is_empty()
        {
            let validity = match prev.source_key.as_deref() {
                Some(sk) if is_relay_domain_key(sk) => {
                    ctx.relay_index
                        .verify_relay_hop_turn(state, sk, tat, &prev.caller_session_id)
                }
                _ => ctx
                    .relay_index
                    .verify_non_relay_source(state, &chat.id, None, tat),
            };
            match validity {
                SourceValidity::Valid => batch.open_turns.push(DiscoveredTurn {
                    bot_name: bot_name.to_string(),
                    chat_id: chat.id,
                    turn_at_ms: tat,
                    caller_session_id: prev.caller_session_id,
                    source_key: prev.source_key,
                }),
                SourceValidity::Invalidated => {
                    state.tracked_turns.remove(&tkey);
                    seal_open_turn_inflight(state, &chat.id, tat, ctx.now_ms);
                }
                SourceValidity::TemporarilyUnverifiable => batch.keep_settled_recheck = true,
            }
        } else if chat
            .last_asked
            .as_deref()
            .is_some_and(has_leading_relay_prefix)
            && !ctx.relay_index.authoritative
        {
            batch.keep_settled_recheck = true;
        } else if chat.last_asked.is_some() && state.tracked_turns.remove(&tkey).is_some() {
            seal_open_turn_inflight(state, &chat.id, tat, ctx.now_ms);
        }
        return;
    }

    let settled = chat
        .last_turn
        .as_ref()
        .filter(|lt| !chat.closed && !chat.home && lt.state == "settled")
        .and_then(|lt| {
            lt.at
                .filter(|&at| at > 0)
                .map(|at| (at, lt.outcome.as_deref()))
        });
    if let Some((tat, outcome)) = settled {
        reconcile_settled_chat(ctx, state, bot_name, &chat, tat, outcome, batch);
        return;
    }

    clear_all_tracked_turns_for_chat(state, &chat.id, ctx.now_ms);
    deactivate_settled_watches_for_chat(state, &chat.id, None);
}

pub(super) fn query_and_reconcile_bots(
    ctx: &DiscoveryContext<'_>,
    state: &mut WatchdogState,
    bots_to_query: &BTreeSet<String>,
    orca: &dyn OrcaClient,
    deadline: Instant,
    diagnostics: &mut Vec<String>,
) -> DiscoveryBatch {
    let mut batch = DiscoveryBatch::default();

    for bot_name in bots_to_query {
        let res = match orca.bot_chats(bot_name, false, deadline) {
            Ok(r) if !r.truncated => r,
            _ => {
                batch.had_err = true;
                diagnostics.push(format!("bot_chats_failed:{bot_name}"));
                continue;
            }
        };
        let mut visible = BTreeSet::new();
        for c in &res.chats {
            visible.insert(c.id.clone());
            batch.known_chat_ids.insert(c.id.clone());
            state.chat_bot_cache.insert(c.id.clone(), bot_name.clone());
        }

        let mut missing_chat_ids: BTreeSet<String> = state
            .tracked_turns
            .values()
            .filter(|t| t.bot_name == *bot_name && !visible.contains(&t.chat_id))
            .map(|t| t.chat_id.clone())
            .collect();
        for (ekey, w) in &state.settled_watches {
            if w.bot_name == *bot_name
                && (w.active_condition
                    || state
                        .deliveries
                        .get(ekey)
                        .is_some_and(DeliveryRecord::is_inflight))
                && !visible.contains(&w.chat_id)
            {
                missing_chat_ids.insert(w.chat_id.clone());
            }
        }
        for (cid, bn) in ctx.mapped_req_bots {
            if bn == bot_name && !visible.contains(cid) {
                missing_chat_ids.insert(cid.clone());
            }
        }

        if !missing_chat_ids.is_empty() {
            match orca.bot_chats(bot_name, true, deadline) {
                Ok(all_res) if !all_res.truncated => {
                    batch.bots_queried_all.insert(bot_name.clone());
                    let mut all_map = BTreeMap::new();
                    for c in all_res.chats {
                        batch.known_chat_ids.insert(c.id.clone());
                        state.chat_bot_cache.insert(c.id.clone(), bot_name.clone());
                        all_map.insert(c.id.clone(), c);
                    }
                    for cid in missing_chat_ids {
                        if let Some(chat) = all_map.remove(&cid) {
                            reconcile_observed_chat(
                                ctx,
                                state,
                                bot_name,
                                chat,
                                &mut batch,
                                diagnostics,
                            );
                        } else {
                            let confirmed_relay_for_bot =
                                ctx.relay_index.active_by_chat.get(&cid).is_some_and(|hop| {
                                    hop.bot_name == *bot_name
                                        && state
                                            .relay_hop_watches
                                            .get(&hop.hop_key)
                                            .and_then(|w| w.observed_turn_at_ms)
                                            .is_some()
                                });
                            if !confirmed_relay_for_bot {
                                clear_tracked_turns_for_bot_chat(state, bot_name, &cid, ctx.now_ms);
                                deactivate_settled_watches_for_bot_chat(state, bot_name, &cid);
                            }
                            if state.chat_bot_cache.get(&cid).map(String::as_str)
                                == Some(bot_name.as_str())
                            {
                                state.chat_bot_cache.remove(&cid);
                            }
                            if ctx.reqs_by_chat.contains_key(&cid)
                                && ctx.mapped_req_bots.get(&cid).map(String::as_str)
                                    == Some(bot_name.as_str())
                            {
                                batch.refuted_mapped_req_chats.insert(cid);
                            }
                        }
                    }
                    let co_located: Vec<BotChatRow> = all_map
                        .into_values()
                        .filter(|c| {
                            !visible.contains(&c.id)
                                && ctx.has_tracked_source_for_chat(&c.id)
                                && !batch.reconciled_chat_ids.contains(&c.id)
                        })
                        .collect();
                    for chat in co_located {
                        reconcile_observed_chat(
                            ctx,
                            state,
                            bot_name,
                            chat,
                            &mut batch,
                            diagnostics,
                        );
                    }
                }
                _ => {
                    batch.had_err = true;
                    diagnostics.push(format!("bot_chats_all_failed:{bot_name}"));
                    if missing_chat_ids.iter().any(|cid| {
                        ctx.has_tracked_source_for_chat(cid)
                            || state
                                .settled_watches
                                .values()
                                .any(|w| w.chat_id == *cid && w.active_condition)
                    }) {
                        batch.keep_settled_recheck = true;
                    }
                }
            }
        }

        for chat in res.chats {
            reconcile_observed_chat(ctx, state, bot_name, chat, &mut batch, diagnostics);
        }
    }

    batch
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reconcile_unmapped_chats_via_all(
    ctx: &DiscoveryContext<'_>,
    state: &mut WatchdogState,
    active_bots: &BTreeSet<String>,
    still_unmapped: &mut BTreeSet<String>,
    batch: &mut DiscoveryBatch,
    orca: &dyn OrcaClient,
    deadline: Instant,
    diagnostics: &mut Vec<String>,
) {
    for bot_name in active_bots {
        if still_unmapped.is_empty() {
            break;
        }
        if batch.bots_queried_all.contains(bot_name) {
            continue;
        }
        match orca.bot_chats(bot_name, true, deadline) {
            Ok(all_res) if !all_res.truncated => {
                batch.bots_queried_all.insert(bot_name.clone());
                for chat in all_res.chats {
                    batch.known_chat_ids.insert(chat.id.clone());
                    state
                        .chat_bot_cache
                        .insert(chat.id.clone(), bot_name.clone());
                    let hit_unmapped = still_unmapped.remove(&chat.id);
                    let hit_other_req = ctx.has_tracked_source_for_chat(&chat.id)
                        && !batch.reconciled_chat_ids.contains(&chat.id);
                    if hit_unmapped || hit_other_req {
                        reconcile_observed_chat(ctx, state, bot_name, chat, batch, diagnostics);
                    }
                }
            }
            _ => {
                batch.had_err = true;
                batch.keep_settled_recheck = true;
                diagnostics.push(format!("bot_chats_all_failed:{bot_name}"));
            }
        }
    }
}
