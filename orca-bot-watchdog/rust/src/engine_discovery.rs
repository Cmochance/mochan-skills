//! Stage 2 bot folder scanning, chat polling, unified default/`--all` reconciliation,
//! Phase B unmapped `--all` early-stop backfill, and settled-turn detection.

use super::delivery::seal_open_turn_inflight;
use crate::fs_guard::{VerifiedDir, read_regular_owned_in_dir, try_list_verified_dir_names};
use crate::model::{
    AgentRow, BotChatRow, DeliveryRecord, IncidentCandidate, IncidentKind, OpenBotRequest,
    OpenRequestsSnapshot, SettledWatch, Thresholds, WatchdogState, make_turn_key,
};
use crate::orca_cli::{OrcaClient, parse_leading_handoff_envelope};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

const MAX_BOT_JSON_BYTES: usize = 65_536;
const SETTLED_CORRELATION_SLOP_MS: u64 = 5_000;

pub(super) fn scan_bot_folders(orca_bots_dir: &Path) -> BTreeMap<String, String> {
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
}

#[derive(Default)]
pub(super) struct DiscoveryBatch {
    pub open_turns: Vec<DiscoveredTurn>,
    pub settled_candidates: Vec<IncidentCandidate>,
    pub verified_settled_keys: BTreeSet<String>,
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
    pub thresholds: &'a Thresholds,
    pub now_ms: u64,
}

pub(super) fn resolve_agent_bot_name_any(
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

fn has_prior_ambiguous_or_terminal_watch(state: &WatchdogState, msg_id: &str) -> bool {
    state.settled_watches.iter().any(|(ekey, w)| {
        w.request_message_id.as_deref() == Some(msg_id)
            && match state.deliveries.get(ekey) {
                Some(DeliveryRecord::InFlight { ever_ambiguous, .. }) => *ever_ambiguous,
                Some(
                    DeliveryRecord::Delivered { .. }
                    | DeliveryRecord::DeliveryUncertain { .. }
                    | DeliveryRecord::TerminalRejected { .. },
                ) => true,
                None => false,
            }
    })
}

fn reconcile_settled_chat(
    ctx: &DiscoveryContext<'_>,
    state: &mut WatchdogState,
    bot_name: &str,
    chat: &BotChatRow,
    tat: u64,
    outcome: Option<&str>,
    batch: &mut DiscoveryBatch,
) {
    let tkey = make_turn_key(&chat.id, tat);
    let same_turn_prev_caller = state
        .tracked_turns
        .get(&tkey)
        .map(|t| t.caller_session_id.clone())
        .filter(|s| !s.is_empty());

    // Remove open-turn tracking and seal ONLY open-turn in-flight alerts.
    clear_all_tracked_turns_for_chat(state, &chat.id, ctx.now_ms);
    deactivate_settled_watches_for_chat(state, &chat.id, Some(tat));

    let is_authoritative = matches!(ctx.open_reqs, OpenRequestsSnapshot::Authoritative(_));

    // Compare-before-update on existing active settled watches for (chat.id, tat) using raw authoritative requests.
    for kind in [IncidentKind::TurnFailed, IncidentKind::SettledWithoutReply] {
        let ekey = format!("{}:{}:{}", chat.id, tat, kind.as_str());
        let Some(existing_active) = state.settled_watches.get(&ekey).and_then(|w| {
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
        let (w_kind, w_caller, w_req_mid) = existing_active;
        let outcome_ok = match w_kind {
            IncidentKind::TurnFailed => outcome == Some("failure"),
            IncidentKind::SettledWithoutReply => outcome == Some("success"),
            _ => false,
        };
        if !outcome_ok {
            if let Some(w) = state.settled_watches.get_mut(&ekey) {
                w.active_condition = false;
            }
            continue;
        }
        let recipient_ok = inflight_recipient_matches(state, &ekey, &w_caller);
        if let Some(bound_mid) = w_req_mid {
            if is_authoritative {
                let bound_still_open = ctx.reqs_by_chat.get(&chat.id).is_some_and(|list| {
                    list.iter()
                        .any(|r| r.message_id == bound_mid && r.caller_session_id == w_caller)
                });
                if bound_still_open && recipient_ok {
                    if let Some(w) = state.settled_watches.get_mut(&ekey) {
                        w.last_verified_at_ms = ctx.now_ms;
                    }
                    batch.verified_settled_keys.insert(ekey);
                } else if let Some(w) = state.settled_watches.get_mut(&ekey) {
                    w.active_condition = false;
                }
            } else {
                batch.keep_settled_recheck = true;
            }
        } else {
            let env_ok = envelope_matches_caller(chat.last_asked.as_deref(), &chat.id, &w_caller);
            if w_kind == IncidentKind::TurnFailed && env_ok && recipient_ok {
                if let Some(w) = state.settled_watches.get_mut(&ekey) {
                    w.last_verified_at_ms = ctx.now_ms;
                }
                batch.verified_settled_keys.insert(ekey);
            } else if let Some(w) = state.settled_watches.get_mut(&ekey) {
                w.active_condition = false;
            }
        }
    }

    // Filtered candidate request matching (F3): time bound + alerted_request_ids dedup +
    // prior ambiguous/terminal watch guard + envelope caller match.
    let matched_req: Option<&OpenBotRequest> = if is_authoritative {
        ctx.reqs_by_chat.get(&chat.id).and_then(|list| {
            list.iter()
                .filter(|req| {
                    req.created_at_ms <= tat.saturating_add(SETTLED_CORRELATION_SLOP_MS)
                        && !state.alerted_request_ids.contains_key(&req.message_id)
                        && !has_prior_ambiguous_or_terminal_watch(state, &req.message_id)
                        && envelope_matches_caller(
                            chat.last_asked.as_deref(),
                            &chat.id,
                            &req.caller_session_id,
                        )
                })
                .max_by_key(|req| req.sequence)
        })
    } else {
        None
    };

    // New TurnFailed candidate (outcome == Some("failure")).
    if outcome == Some("failure") {
        let ekey = format!("{}:{}:{}", chat.id, tat, IncidentKind::TurnFailed.as_str());
        if !state.deliveries.contains_key(&ekey) {
            let resolved: Option<(String, Option<String>)> = if let Some(req) = matched_req {
                Some((req.caller_session_id.clone(), Some(req.message_id.clone())))
            } else if let Some(prev_caller) = same_turn_prev_caller {
                envelope_matches_caller(chat.last_asked.as_deref(), &chat.id, &prev_caller)
                    .then_some((prev_caller, None))
            } else {
                None
            };
            if let Some((caller, req_mid)) = resolved {
                state.settled_watches.insert(
                    ekey.clone(),
                    SettledWatch {
                        bot_name: bot_name.to_string(),
                        chat_id: chat.id.clone(),
                        turn_at_ms: tat,
                        kind: IncidentKind::TurnFailed,
                        caller_session_id: caller.clone(),
                        request_message_id: req_mid,
                        active_condition: true,
                        last_verified_at_ms: ctx.now_ms,
                    },
                );
                batch.verified_settled_keys.insert(ekey);
                batch.settled_candidates.push(IncidentCandidate {
                    bot_name: bot_name.to_string(),
                    chat_id: chat.id.clone(),
                    turn_at_ms: tat,
                    caller_session_id: caller,
                    kind: IncidentKind::TurnFailed,
                    duration_secs: ctx.now_ms.saturating_sub(tat) / 1_000,
                    leaf_summaries: Vec::new(),
                    lock_paths: Vec::new(),
                });
            } else if !is_authoritative {
                // F2: retain Stage 1 wakeup when first settled failure hits Unavailable open_requests.
                batch.keep_settled_recheck = true;
            }
        }
    }

    // New SettledWithoutReply candidate & wakeup retention (outcome == Some("success")).
    if outcome == Some("success") {
        let ekey = format!(
            "{}:{}:{}",
            chat.id,
            tat,
            IncidentKind::SettledWithoutReply.as_str()
        );
        if !state.deliveries.contains_key(&ekey) {
            if !is_authoritative {
                // F2: retain Stage 1 wakeup until authoritative open_requests verifies whether a request is open.
                batch.keep_settled_recheck = true;
            } else if let Some(req) = matched_req {
                let is_working = ctx
                    .agents_by_chat
                    .get(&chat.id)
                    .is_some_and(|r| r.state == "working");
                let elapsed_ms = ctx.now_ms.saturating_sub(tat);
                let threshold_ms = ctx.thresholds.settled_unanswered_secs.saturating_mul(1_000);
                if elapsed_ms >= threshold_ms && ctx.snap_complete && !is_working {
                    state.settled_watches.insert(
                        ekey.clone(),
                        SettledWatch {
                            bot_name: bot_name.to_string(),
                            chat_id: chat.id.clone(),
                            turn_at_ms: tat,
                            kind: IncidentKind::SettledWithoutReply,
                            caller_session_id: req.caller_session_id.clone(),
                            request_message_id: Some(req.message_id.clone()),
                            active_condition: true,
                            last_verified_at_ms: ctx.now_ms,
                        },
                    );
                    batch.verified_settled_keys.insert(ekey);
                    batch.settled_candidates.push(IncidentCandidate {
                        bot_name: bot_name.to_string(),
                        chat_id: chat.id.clone(),
                        turn_at_ms: tat,
                        caller_session_id: req.caller_session_id.clone(),
                        kind: IncidentKind::SettledWithoutReply,
                        duration_secs: elapsed_ms / 1_000,
                        leaf_summaries: Vec::new(),
                        lock_paths: Vec::new(),
                    });
                } else {
                    batch.keep_settled_recheck = true;
                }
            }
        }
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
            batch.open_turns.push(DiscoveredTurn {
                bot_name: bot_name.to_string(),
                chat_id: chat.id,
                turn_at_ms: tat,
                caller_session_id: env.caller_session_id,
            });
        } else if chat.last_asked.is_none()
            && let Some(prev_caller) = state
                .tracked_turns
                .get(&tkey)
                .map(|t| t.caller_session_id.clone())
                .filter(|s| !s.is_empty())
        {
            batch.open_turns.push(DiscoveredTurn {
                bot_name: bot_name.to_string(),
                chat_id: chat.id,
                turn_at_ms: tat,
                caller_session_id: prev_caller,
            });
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
                            // Only clear states owned by THIS bot_name; refute stale cache mapping for Phase B fallback.
                            clear_tracked_turns_for_bot_chat(state, bot_name, &cid, ctx.now_ms);
                            deactivate_settled_watches_for_bot_chat(state, bot_name, &cid);
                            if state.chat_bot_cache.get(&cid).map(String::as_str)
                                == Some(bot_name.as_str())
                            {
                                state.chat_bot_cache.remove(&cid);
                            }
                            if ctx.mapped_req_bots.get(&cid).map(String::as_str)
                                == Some(bot_name.as_str())
                            {
                                batch.refuted_mapped_req_chats.insert(cid);
                            }
                        }
                    }
                    // Co-located hit: reconcile any other pending open-request target returned on this `--all` page.
                    let co_located: Vec<BotChatRow> = all_map
                        .into_values()
                        .filter(|c| {
                            !visible.contains(&c.id)
                                && ctx.reqs_by_chat.contains_key(&c.id)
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
                        ctx.reqs_by_chat.contains_key(cid)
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

/// Phase B: scans `bot_chats(bot, true)` across remaining active bots (skipping bots already
/// queried with `--all` in Phase A) with early-stop as soon as `still_unmapped` becomes empty.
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
                    let hit_other_req = ctx.reqs_by_chat.contains_key(&chat.id)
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
