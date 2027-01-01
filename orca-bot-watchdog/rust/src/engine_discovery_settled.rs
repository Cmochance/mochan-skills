//! Private settled-turn reconciliation helper for `engine_discovery`.

use super::super::relay::{SourceValidity, has_prior_ambiguous_or_terminal_source};
use super::{
    DiscoveryBatch, DiscoveryContext, SETTLED_CORRELATION_SLOP_MS,
    clear_all_tracked_turns_for_chat, deactivate_settled_watches_for_chat, envelope_matches_caller,
    inflight_recipient_matches,
};
use crate::model::{
    BotChatRow, IncidentCandidate, IncidentKind, OpenBotRequest, OpenRequestsSnapshot,
    SettledWatch, WatchdogState, make_turn_key,
};
use crate::relay_model::is_relay_domain_key;

pub(super) fn reconcile_settled_chat(
    ctx: &DiscoveryContext<'_>,
    state: &mut WatchdogState,
    bot_name: &str,
    chat: &BotChatRow,
    tat: u64,
    outcome: Option<&str>,
    batch: &mut DiscoveryBatch,
) {
    let tkey = make_turn_key(&chat.id, tat);
    let same_turn_prev = state.tracked_turns.get(&tkey).and_then(|t| {
        (!t.caller_session_id.is_empty())
            .then(|| (t.caller_session_id.clone(), t.source_key.clone()))
    });

    clear_all_tracked_turns_for_chat(state, &chat.id, ctx.now_ms);
    deactivate_settled_watches_for_chat(state, &chat.id, Some(tat));

    let is_authoritative = matches!(ctx.open_reqs, OpenRequestsSnapshot::Authoritative(_));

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
            if is_relay_domain_key(&bound_mid) {
                match ctx
                    .relay_index
                    .verify_relay_hop_turn(state, &bound_mid, tat, &w_caller)
                {
                    SourceValidity::Valid if recipient_ok => {
                        if let Some(w) = state.settled_watches.get_mut(&ekey) {
                            w.last_verified_at_ms = ctx.now_ms;
                        }
                        batch.verified_settled_keys.insert(ekey);
                    }
                    SourceValidity::TemporarilyUnverifiable => {
                        batch.keep_settled_recheck = true;
                    }
                    _ => {
                        if let Some(w) = state.settled_watches.get_mut(&ekey) {
                            w.active_condition = false;
                        }
                    }
                }
            } else if is_authoritative {
                let matched_open = ctx.reqs_by_chat.get(&chat.id).and_then(|list| {
                    list.iter()
                        .find(|r| r.message_id == bound_mid && r.caller_session_id == w_caller)
                });
                let ref_ts = matched_open.map(|r| r.created_at_ms).unwrap_or(tat);
                match ctx.relay_index.verify_non_relay_source(
                    state,
                    &chat.id,
                    chat.last_asked.as_deref(),
                    ref_ts,
                ) {
                    SourceValidity::Valid if matched_open.is_some() && recipient_ok => {
                        if let Some(w) = state.settled_watches.get_mut(&ekey) {
                            w.last_verified_at_ms = ctx.now_ms;
                        }
                        batch.verified_settled_keys.insert(ekey);
                    }
                    SourceValidity::TemporarilyUnverifiable => {
                        batch.keep_settled_recheck = true;
                    }
                    _ => {
                        if let Some(w) = state.settled_watches.get_mut(&ekey) {
                            w.active_condition = false;
                        }
                    }
                }
            } else {
                batch.keep_settled_recheck = true;
            }
        } else {
            let env_ok = envelope_matches_caller(chat.last_asked.as_deref(), &chat.id, &w_caller);
            match ctx.relay_index.verify_non_relay_source(
                state,
                &chat.id,
                chat.last_asked.as_deref(),
                tat,
            ) {
                SourceValidity::Valid
                    if w_kind == IncidentKind::TurnFailed && env_ok && recipient_ok =>
                {
                    if let Some(w) = state.settled_watches.get_mut(&ekey) {
                        w.last_verified_at_ms = ctx.now_ms;
                    }
                    batch.verified_settled_keys.insert(ekey);
                }
                SourceValidity::TemporarilyUnverifiable => {
                    batch.keep_settled_recheck = true;
                }
                _ => {
                    if let Some(w) = state.settled_watches.get_mut(&ekey) {
                        w.active_condition = false;
                    }
                }
            }
        }
    }

    let matched_req: Option<&OpenBotRequest> = if is_authoritative {
        ctx.reqs_by_chat.get(&chat.id).and_then(|list| {
            list.iter()
                .filter(|req| {
                    req.created_at_ms <= tat.saturating_add(SETTLED_CORRELATION_SLOP_MS)
                        && !state.alerted_request_ids.contains_key(&req.message_id)
                        && !has_prior_ambiguous_or_terminal_source(state, &req.message_id)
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

    let same_turn_non_relay_caller = same_turn_prev.and_then(|(caller, sk)| {
        sk.as_deref()
            .is_none_or(|k| !is_relay_domain_key(k))
            .then_some(caller)
    });

    if outcome == Some("failure") {
        let ekey = format!("{}:{}:{}", chat.id, tat, IncidentKind::TurnFailed.as_str());
        if !state.deliveries.contains_key(&ekey) {
            let resolved: Option<(String, Option<String>, u64)> = if let Some(req) = matched_req {
                Some((
                    req.caller_session_id.clone(),
                    Some(req.message_id.clone()),
                    req.created_at_ms,
                ))
            } else if let Some(prev_caller) = same_turn_non_relay_caller {
                envelope_matches_caller(chat.last_asked.as_deref(), &chat.id, &prev_caller)
                    .then_some((prev_caller, None, tat))
            } else {
                None
            };
            if let Some((caller, req_mid, ref_ts)) = resolved {
                match ctx.relay_index.verify_non_relay_source(
                    state,
                    &chat.id,
                    chat.last_asked.as_deref(),
                    ref_ts,
                ) {
                    SourceValidity::Valid => {
                        state.settled_watches.insert(
                            ekey.clone(),
                            SettledWatch {
                                bot_name: bot_name.to_string(),
                                chat_id: chat.id.clone(),
                                turn_at_ms: tat,
                                kind: IncidentKind::TurnFailed,
                                caller_session_id: caller.clone(),
                                request_message_id: req_mid.clone(),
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
                            source_key: req_mid,
                        });
                    }
                    SourceValidity::TemporarilyUnverifiable => batch.keep_settled_recheck = true,
                    SourceValidity::Invalidated => {}
                }
            } else if !is_authoritative {
                batch.keep_settled_recheck = true;
            }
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
            if !is_authoritative {
                batch.keep_settled_recheck = true;
            } else if let Some(req) = matched_req {
                match ctx.relay_index.verify_non_relay_source(
                    state,
                    &chat.id,
                    chat.last_asked.as_deref(),
                    req.created_at_ms,
                ) {
                    SourceValidity::Valid => {
                        let is_working = ctx
                            .agents_by_chat
                            .get(&chat.id)
                            .is_some_and(|r| r.state == "working");
                        let elapsed_ms = ctx.now_ms.saturating_sub(tat);
                        let threshold_ms =
                            ctx.thresholds.settled_unanswered_secs.saturating_mul(1_000);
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
                                source_key: Some(req.message_id.clone()),
                            });
                        } else {
                            batch.keep_settled_recheck = true;
                        }
                    }
                    SourceValidity::TemporarilyUnverifiable => batch.keep_settled_recheck = true,
                    SourceValidity::Invalidated => {}
                }
            }
        }
    }
}
