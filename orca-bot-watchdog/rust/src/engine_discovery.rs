//! Stage 2 bot folder scanning, chat polling, and `--all` closed-session reconciliation.

use super::delivery::seal_turn_inflight;
use crate::fs_guard::{VerifiedDir, read_regular_owned_in_dir, try_list_verified_dir_names};
use crate::model::{BotChatRow, WatchdogState, make_turn_key};
use crate::orca_cli::{OrcaClient, parse_leading_handoff_envelope};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

const MAX_BOT_JSON_BYTES: usize = 65_536;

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

pub(super) fn resolve_agent_bot_name(
    workspace: &str,
    orca_bots_dir: &Path,
    bots_dir_canon: &Path,
    folders: &BTreeMap<String, String>,
    active_bots: &BTreeSet<String>,
) -> Option<String> {
    if workspace.contains('/') {
        let p = Path::new(workspace);
        let parent = p.parent()?;
        if parent != orca_bots_dir && parent != bots_dir_canon {
            return None;
        }
        let fname = p.file_name()?.to_str()?;
        let bn = folders.get(fname)?;
        return active_bots.contains(bn).then(|| bn.clone());
    }
    if active_bots.contains(workspace) {
        return Some(workspace.to_string());
    }
    let bn = folders.get(workspace)?;
    active_bots.contains(bn).then(|| bn.clone())
}

fn is_open_missing_timestamp(c: &BotChatRow) -> bool {
    !c.closed
        && !c.home
        && c.last_turn
            .as_ref()
            .is_some_and(|lt| lt.state == "open" && lt.at.is_none_or(|at| at == 0))
}

pub(super) fn query_and_reconcile_bots(
    state: &mut WatchdogState,
    bots_to_query: &BTreeSet<String>,
    orca: &dyn OrcaClient,
    now_ms: u64,
    deadline: Instant,
    diagnostics: &mut Vec<String>,
) -> (Vec<DiscoveredTurn>, BTreeSet<String>, bool) {
    let mut open_turns = Vec::new();
    let mut known_chat_ids = BTreeSet::new();
    let mut had_err = false;

    for bot_name in bots_to_query {
        let res = match orca.bot_chats(bot_name, false, deadline) {
            Ok(r) if !r.truncated => r,
            _ => {
                had_err = true;
                diagnostics.push(format!("bot_chats_failed:{bot_name}"));
                continue;
            }
        };
        let visible: BTreeSet<String> = res.chats.iter().map(|c| c.id.clone()).collect();
        known_chat_ids.extend(visible.iter().cloned());
        let missing: Vec<_> = state
            .tracked_turns
            .iter()
            .filter(|(_, t)| t.bot_name == *bot_name && !visible.contains(&t.chat_id))
            .map(|(k, t)| (k.clone(), t.chat_id.clone(), t.turn_at_ms))
            .collect();
        if !missing.is_empty() {
            match orca.bot_chats(bot_name, true, deadline) {
                Ok(all_res) if !all_res.truncated => {
                    let all_map: BTreeMap<_, _> = all_res
                        .chats
                        .into_iter()
                        .map(|c| {
                            known_chat_ids.insert(c.id.clone());
                            (c.id.clone(), c)
                        })
                        .collect();
                    for (tkey, cid, tat) in missing {
                        if let Some(c) = all_map.get(&cid) {
                            if is_open_missing_timestamp(c) {
                                diagnostics.push(format!("missing_turn_timestamp:{cid}"));
                                had_err = true;
                                continue;
                            }
                            let still_open = !c.closed
                                && !c.home
                                && c.last_turn
                                    .as_ref()
                                    .is_some_and(|lt| lt.state == "open" && lt.at == Some(tat));
                            if still_open {
                                if let Some(t) = state.tracked_turns.get(&tkey) {
                                    open_turns.push(DiscoveredTurn {
                                        bot_name: bot_name.clone(),
                                        chat_id: cid,
                                        turn_at_ms: tat,
                                        caller_session_id: t.caller_session_id.clone(),
                                    });
                                }
                                continue;
                            }
                        }
                        state.tracked_turns.remove(&tkey);
                        seal_turn_inflight(state, &cid, tat, now_ms);
                    }
                }
                _ => {
                    had_err = true;
                    diagnostics.push(format!("bot_chats_all_failed:{bot_name}"));
                }
            }
        }
        for chat in res.chats {
            if is_open_missing_timestamp(&chat) {
                diagnostics.push(format!("missing_turn_timestamp:{}", chat.id));
                if state.tracked_turns.values().any(|t| t.chat_id == chat.id) {
                    had_err = true;
                }
                continue;
            }
            let open_at = chat
                .last_turn
                .as_ref()
                .filter(|lt| !chat.closed && !chat.home && lt.state == "open")
                .and_then(|lt| lt.at)
                .filter(|&at| at > 0);
            if let Some(tat) = open_at {
                let old: Vec<_> = state
                    .tracked_turns
                    .iter()
                    .filter(|(_, t)| t.chat_id == chat.id && t.turn_at_ms != tat)
                    .map(|(k, t)| (k.clone(), t.turn_at_ms))
                    .collect();
                for (ok, oat) in old {
                    state.tracked_turns.remove(&ok);
                    seal_turn_inflight(state, &chat.id, oat, now_ms);
                }
                let tkey = make_turn_key(&chat.id, tat);
                if let Some(env) = chat
                    .last_asked
                    .as_deref()
                    .and_then(|la| parse_leading_handoff_envelope(la, &chat.id))
                {
                    open_turns.push(DiscoveredTurn {
                        bot_name: bot_name.clone(),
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
                    open_turns.push(DiscoveredTurn {
                        bot_name: bot_name.clone(),
                        chat_id: chat.id,
                        turn_at_ms: tat,
                        caller_session_id: prev_caller,
                    });
                } else if chat.last_asked.is_some() && state.tracked_turns.remove(&tkey).is_some() {
                    seal_turn_inflight(state, &chat.id, tat, now_ms);
                }
            } else {
                let stale: Vec<_> = state
                    .tracked_turns
                    .iter()
                    .filter(|(_, t)| t.chat_id == chat.id)
                    .map(|(k, t)| (k.clone(), t.turn_at_ms))
                    .collect();
                for (sk, oat) in stale {
                    state.tracked_turns.remove(&sk);
                    seal_turn_inflight(state, &chat.id, oat, now_ms);
                }
            }
        }
    }
    (open_turns, known_chat_ids, had_err)
}
