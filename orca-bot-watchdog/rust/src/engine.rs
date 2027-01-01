//! L3 watchdog orchestration engine (`run_tick`, `status`, `doctor`).

#[path = "engine_delivery.rs"]
mod delivery;
#[path = "engine_discovery.rs"]
mod discovery;
#[path = "engine_relay.rs"]
mod relay;
#[path = "engine_status.rs"]
mod status;

pub(crate) use discovery::{resolve_agent_bot_name_any, scan_bot_folders};
pub use status::{DoctorCheck, DoctorReport, StatusReport, build_status, run_doctor};

use crate::config::WatchdogConfig;
use crate::detector::{TurnObservation, evaluate_turn};
use crate::fs_guard::{FlockGuard, VerifiedDir, try_list_verified_dir_names, unlink_if_exists};
use crate::heartbeat_fs::{ObserverPaths, WorkspaceObserver};
use crate::model::{
    AgentRow, BotRosterCache, DeliveryRecord, OpenBotRequest, OpenRequestsSnapshot, ROSTER_TTL_MS,
    make_turn_key,
};
use crate::orca_cli::OrcaClient;
use crate::proc_inspect::{ProcessInspector, canonical_or_raw};
use crate::relay_store::{RelaySnapshot, read_relay_snapshot_readonly};
use crate::state_store::{
    DiskStatePersistence, LOCK_FILE_NAME, StatePersistence, gc_state_with_active_ids,
    load_state_in_dir, load_state_readonly, sample_orca_db_stamp,
};
use delivery::{dispatch_new_alert, recover_inflight, save_state};
use discovery::{DiscoveryContext, query_and_reconcile_bots, reconcile_unmapped_chats_via_all};
use relay::{
    RelayDiscoveryIndex, evaluate_unpicked_relay_hop, reconcile_global_settled_watches,
    relay_allows_stage1_idle,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineError {
    pub exit_code: i32,
    pub code: &'static str,
    pub message: String,
}

impl EngineError {
    pub(crate) fn state_err(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            exit_code: 3,
            code,
            message: msg.into(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunReport {
    pub ok: bool,
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    pub tracked_turns: usize,
    pub alerts_triggered: usize,
    pub alerts_delivered: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub would_send: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

pub fn run_tick(
    cfg: &WatchdogConfig,
    orca: &dyn OrcaClient,
    inspector: &dyn ProcessInspector,
    observer: &dyn WorkspaceObserver,
    now_ms: u64,
    dry_run: bool,
    force_poll: bool,
) -> Result<RunReport, EngineError> {
    run_tick_with_persistence(
        cfg,
        orca,
        inspector,
        observer,
        &DiskStatePersistence,
        now_ms,
        dry_run,
        force_poll,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_tick_with_persistence(
    cfg: &WatchdogConfig,
    orca: &dyn OrcaClient,
    inspector: &dyn ProcessInspector,
    observer: &dyn WorkspaceObserver,
    persistence: &dyn StatePersistence,
    now_ms: u64,
    dry_run: bool,
    force_poll: bool,
) -> Result<RunReport, EngineError> {
    let deadline = Instant::now() + Duration::from_millis(cfg.tick_budget_ms);
    let (_guard, sdir_opt, mut state) = if dry_run {
        let st = load_state_readonly(&cfg.state_dir)
            .map_err(|e| EngineError::state_err(e.code, e.message))?
            .unwrap_or_default();
        (None, None, st)
    } else {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir)
            .map_err(|e| EngineError::state_err("state_dir_unsafe", e))?;
        let Some(g) = FlockGuard::try_acquire_exclusive(&dir, LOCK_FILE_NAME)
            .map_err(|e| EngineError::state_err("lock_failed", e))?
        else {
            return Ok(RunReport {
                ok: true,
                skipped: Some("lock_busy".to_string()),
                ..Default::default()
            });
        };
        if let Ok(Some(ad)) = dir.open_child_dir_skip_regular("alerts") {
            for n in try_list_verified_dir_names(&ad).unwrap_or_default() {
                let _ = unlink_if_exists(&ad, &n);
            }
        }
        let st = load_state_in_dir(&dir).map_err(|e| EngineError::state_err(e.code, e.message))?;
        (Some(g), Some(dir), st)
    };

    let (orcad_ok, db_stamp) = sample_orca_db_stamp(&cfg.orca_app_support_dir);
    let relay_snap = read_relay_snapshot_readonly(&cfg.relay_state_dir);
    let full_period_ms = u64::from(cfg.thresholds.full_reconcile_every_ticks)
        * u64::from(cfg.thresholds.poll_interval_secs)
        * 1000;
    let db_changed = state.last_orca_db_stamp.as_ref() != Some(&db_stamp);
    let relay_idle_ok =
        relay_allows_stage1_idle(&relay_snap, state.last_relay_stamp.as_ref(), now_ms);

    if !force_poll
        && state.tracked_turns.is_empty()
        && !state.has_inflight_deliveries()
        && !state.pending_reconcile
        && !state.has_pending_settled_checks
        && state.last_full_reconcile_at_ms > 0
    {
        if !orcad_ok {
            return Ok(RunReport {
                ok: true,
                dry_run,
                skipped: Some("orca_not_running".to_string()),
                ..Default::default()
            });
        }
        if !db_changed
            && relay_idle_ok
            && now_ms.saturating_sub(state.last_full_reconcile_at_ms) < full_period_ms
        {
            return Ok(RunReport {
                ok: true,
                dry_run,
                skipped: Some("idle_unchanged".to_string()),
                ..Default::default()
            });
        }
    }

    let mut report = RunReport {
        ok: true,
        dry_run,
        ..Default::default()
    };
    if let RelaySnapshot::Unavailable(code) = &relay_snap {
        report
            .diagnostics
            .push(format!("relay_state_unavailable:{code}"));
    }
    let mut had_err = false;
    let folders = scan_bot_folders(&cfg.orca_bots_dir);
    let prev_active_bots: Option<BTreeSet<String>> = state.bot_roster_cache.as_ref().map(|c| {
        c.bots
            .iter()
            .filter(|(_, p)| !**p)
            .map(|(n, _)| n.clone())
            .collect()
    });
    let need_roster = state.bot_roster_cache.as_ref().is_none_or(|c| {
        now_ms.saturating_sub(c.refreshed_at_ms) >= ROSTER_TTL_MS
            || folders.values().any(|n| !c.bots.contains_key(n))
    });
    if need_roster {
        match orca.bot_list(deadline) {
            Ok(list) => {
                state.bot_roster_cache = Some(BotRosterCache {
                    refreshed_at_ms: now_ms,
                    bots: list.into_iter().map(|b| (b.name, b.paused)).collect(),
                });
            }
            Err(e) => {
                had_err = true;
                report
                    .diagnostics
                    .push(format!("bot_list_failed:{}", e.code));
            }
        }
    }
    let active_bots: BTreeSet<String> = match &state.bot_roster_cache {
        Some(c) => c
            .bots
            .iter()
            .filter(|(_, p)| !**p)
            .map(|(n, _)| n.clone())
            .collect(),
        None => folders.values().cloned().collect(),
    };
    let paused_bots: BTreeSet<String> = state
        .bot_roster_cache
        .as_ref()
        .map(|c| {
            c.bots
                .iter()
                .filter(|(_, p)| **p)
                .map(|(n, _)| n.clone())
                .collect()
        })
        .unwrap_or_default();
    let is_known_paused = |bn: &str| paused_bots.contains(bn);
    if force_poll
        || prev_active_bots
            .as_ref()
            .is_some_and(|prev| active_bots.iter().any(|b| !prev.contains(b)))
    {
        state.unresolvable_open_req_chats.clear();
    }
    let mut known_bots: BTreeSet<String> = folders.values().cloned().collect();
    if let Some(ref c) = state.bot_roster_cache {
        known_bots.extend(c.bots.keys().cloned());
    }
    let (agents_by_chat, snap_complete): (BTreeMap<String, AgentRow>, bool) =
        match orca.agent_list(deadline) {
            Ok(res) => {
                let ok = res.is_complete_local();
                if !ok {
                    had_err = true;
                }
                (
                    res.agents
                        .into_iter()
                        .map(|r| (r.orca_session_id.clone(), r))
                        .collect(),
                    ok,
                )
            }
            Err(e) => {
                had_err = true;
                report
                    .diagnostics
                    .push(format!("agent_list_failed:{}", e.code));
                (BTreeMap::new(), false)
            }
        };

    let open_reqs = orca.open_bot_requests(&cfg.orca_app_support_dir, deadline);
    let bots_dir_canon = canonical_or_raw(&cfg.orca_bots_dir);
    let mut bots_to_query: BTreeSet<String> = state
        .tracked_turns
        .values()
        .filter(|t| !is_known_paused(&t.bot_name) && active_bots.contains(&t.bot_name))
        .map(|t| t.bot_name.clone())
        .collect();
    for (ekey, watch) in &state.settled_watches {
        if !is_known_paused(&watch.bot_name)
            && active_bots.contains(&watch.bot_name)
            && (watch.active_condition
                || state
                    .deliveries
                    .get(ekey)
                    .is_some_and(DeliveryRecord::is_inflight))
        {
            bots_to_query.insert(watch.bot_name.clone());
        }
    }
    let mut inc_bots = BTreeSet::new();
    let mut inc_session_ids = BTreeSet::new();
    let mut matched_bot_sessions: BTreeMap<String, (String, u64)> = BTreeMap::new();
    for row in agents_by_chat.values() {
        if row.kind != "chat" || row.host_id != "local" || !row.worktree_id.starts_with("folder:") {
            continue;
        }
        let Some(bn) = resolve_agent_bot_name_any(
            &row.workspace,
            &cfg.orca_bots_dir,
            &bots_dir_canon,
            &folders,
            &known_bots,
        ) else {
            continue;
        };
        state
            .chat_bot_cache
            .insert(row.orca_session_id.clone(), bn.clone());
        if is_known_paused(&bn) || !active_bots.contains(&bn) {
            continue;
        }
        matched_bot_sessions.insert(row.orca_session_id.clone(), (bn.clone(), row.updated_at));
        let prev_u = state
            .last_seen_agent_updated_at
            .get(&row.orca_session_id)
            .copied()
            .unwrap_or(0);
        if matches!(row.state.as_str(), "working" | "blocked" | "waiting")
            || row.updated_at > prev_u
        {
            bots_to_query.insert(bn.clone());
            inc_bots.insert(bn);
            inc_session_ids.insert(row.orca_session_id.clone());
        }
    }

    // Raw authoritative open-request facts (never filtered by paused bots or negative cache).
    let mut all_open_reqs_by_chat: BTreeMap<String, Vec<OpenBotRequest>> = BTreeMap::new();
    let mut all_open_req_msg_ids: BTreeSet<String> = BTreeSet::new();
    let mut mapped_req_bots: BTreeMap<String, String> = BTreeMap::new();
    let mut unmapped_req_chat_ids: BTreeSet<String> = BTreeSet::new();
    let mut sched_req_chat_ids: BTreeSet<String> = BTreeSet::new();
    if let OpenRequestsSnapshot::Authoritative(ref reqs) = open_reqs {
        for r in reqs {
            all_open_req_msg_ids.insert(r.message_id.clone());
            all_open_reqs_by_chat
                .entry(r.target_chat_id.clone())
                .or_default()
                .push(r.clone());
        }
        state.unresolvable_open_req_chats.retain(|cid, ts| {
            all_open_reqs_by_chat.contains_key(cid) && now_ms.saturating_sub(*ts) < ROSTER_TTL_MS
        });
        for cid in all_open_reqs_by_chat.keys() {
            let resolved_bot = matched_bot_sessions
                .get(cid)
                .map(|(bn, _)| bn.clone())
                .or_else(|| {
                    state
                        .tracked_turns
                        .values()
                        .find(|t| t.chat_id == *cid)
                        .map(|t| t.bot_name.clone())
                })
                .or_else(|| {
                    state
                        .settled_watches
                        .values()
                        .find(|w| w.chat_id == *cid)
                        .map(|w| w.bot_name.clone())
                })
                .or_else(|| state.chat_bot_cache.get(cid).cloned());
            if let Some(ref bn) = resolved_bot
                && is_known_paused(bn)
            {
                // Paused bot: exclude from scheduling only; preserve raw fact in all_open_reqs_by_chat.
                continue;
            }
            if let Some(bn) = resolved_bot
                && active_bots.contains(&bn)
            {
                bots_to_query.insert(bn.clone());
                mapped_req_bots.insert(cid.clone(), bn);
                sched_req_chat_ids.insert(cid.clone());
            } else {
                if state
                    .chat_bot_cache
                    .get(cid)
                    .is_some_and(|bn| !active_bots.contains(bn) && !is_known_paused(bn))
                {
                    state.chat_bot_cache.remove(cid);
                }
                if !force_poll
                    && state
                        .unresolvable_open_req_chats
                        .get(cid)
                        .is_some_and(|ts| now_ms.saturating_sub(*ts) < ROSTER_TTL_MS)
                {
                    continue;
                }
                unmapped_req_chat_ids.insert(cid.clone());
                sched_req_chat_ids.insert(cid.clone());
            }
        }
    }
    let relay_index = RelayDiscoveryIndex::build(
        &relay_snap,
        &matched_bot_sessions,
        &state.chat_bot_cache,
        now_ms,
        &mut report.diagnostics,
    );
    for hop in relay_index.active_by_chat.values() {
        if !is_known_paused(&hop.bot_name) && active_bots.contains(&hop.bot_name) {
            bots_to_query.insert(hop.bot_name.clone());
            mapped_req_bots
                .entry(hop.chat_id.clone())
                .or_insert_with(|| hop.bot_name.clone());
            sched_req_chat_ids.insert(hop.chat_id.clone());
        }
    }
    let has_unmapped_open_req = !unmapped_req_chat_ids.is_empty();

    let immediate_full = state.last_full_reconcile_at_ms == 0
        || force_poll
        || state.pending_reconcile
        || has_unmapped_open_req
        || (db_changed
            && (!snap_complete
                || (matches!(open_reqs, OpenRequestsSnapshot::Unavailable)
                    && inc_bots.is_empty())));
    let mut scheduled_sweep_progress: Option<(usize, usize)> = None;
    if immediate_full {
        bots_to_query.extend(active_bots.iter().cloned());
    } else if now_ms.saturating_sub(state.last_full_reconcile_at_ms) >= full_period_ms
        && !active_bots.is_empty()
    {
        let active_vec: Vec<String> = active_bots.iter().cloned().collect();
        let start = if state.bot_scan_cursor >= active_vec.len() {
            0
        } else {
            state.bot_scan_cursor
        };
        let end = (start + cfg.thresholds.max_bots_per_scheduled_sweep).min(active_vec.len());
        bots_to_query.extend(active_vec[start..end].iter().cloned());
        scheduled_sweep_progress = Some((end, active_vec.len()));
    }
    bots_to_query.retain(|bn| !is_known_paused(bn) && active_bots.contains(bn));
    let mut did_full = immediate_full;
    let mut queried_bots = bots_to_query.clone();

    let disc_ctx = DiscoveryContext {
        agents_by_chat: &agents_by_chat,
        snap_complete,
        open_reqs: &open_reqs,
        reqs_by_chat: &all_open_reqs_by_chat,
        mapped_req_bots: &mapped_req_bots,
        relay_index: &relay_index,
        thresholds: &cfg.thresholds,
        now_ms,
    };
    let mut batch = query_and_reconcile_bots(
        &disc_ctx,
        &mut state,
        &bots_to_query,
        orca,
        deadline,
        &mut report.diagnostics,
    );
    had_err |= batch.had_err;

    if !did_full
        && (db_changed || has_unmapped_open_req || !batch.refuted_mapped_req_chats.is_empty())
    {
        let inc_missed = !inc_session_ids.is_empty()
            && !inc_session_ids
                .iter()
                .all(|sid| batch.known_chat_ids.contains(sid));
        let req_missed = !sched_req_chat_ids.is_empty()
            && !sched_req_chat_ids
                .iter()
                .all(|cid| batch.reconciled_chat_ids.contains(cid));
        if inc_missed || req_missed || !batch.refuted_mapped_req_chats.is_empty() {
            let rest: BTreeSet<String> = active_bots.difference(&queried_bots).cloned().collect();
            if !rest.is_empty() {
                let more = query_and_reconcile_bots(
                    &disc_ctx,
                    &mut state,
                    &rest,
                    orca,
                    deadline,
                    &mut report.diagnostics,
                );
                had_err |= more.had_err;
                batch.merge(more);
                queried_bots.extend(rest);
            }
            did_full = true;
        }
    }

    // Phase B: early-stop `--all` backfill for unmapped or refuted open-request targets.
    let mut still_unmapped: BTreeSet<String> = unmapped_req_chat_ids
        .union(&batch.refuted_mapped_req_chats)
        .filter(|cid| !batch.reconciled_chat_ids.contains(*cid))
        .cloned()
        .collect();
    if !still_unmapped.is_empty() {
        reconcile_unmapped_chats_via_all(
            &disc_ctx,
            &mut state,
            &active_bots,
            &mut still_unmapped,
            &mut batch,
            orca,
            deadline,
            &mut report.diagnostics,
        );
        had_err |= batch.had_err;
    }
    if did_full && !had_err {
        for cid in still_unmapped {
            if !batch.reconciled_chat_ids.contains(&cid) {
                state.unresolvable_open_req_chats.insert(cid, now_ms);
            }
        }
    }

    // Evaluate unpicked relays whose target chat was absent even after `--all` backfill.
    for hop in relay_index.active_by_chat.values() {
        if !batch.reconciled_chat_ids.contains(&hop.chat_id)
            && batch.bots_queried_all.contains(&hop.bot_name)
            && state
                .relay_hop_watches
                .get(&hop.hop_key)
                .and_then(|w| w.observed_turn_at_ms)
                .is_none()
        {
            evaluate_unpicked_relay_hop(
                hop,
                &mut state,
                &agents_by_chat,
                snap_complete,
                &cfg.thresholds,
                now_ms,
                &mut batch.verified_relay_pickup_keys,
                &mut batch.settled_candidates,
            );
        }
    }

    reconcile_global_settled_watches(
        &mut state,
        &open_reqs,
        &all_open_reqs_by_chat,
        &relay_index,
        &mut batch.verified_settled_keys,
        &mut batch.keep_settled_recheck,
    );
    for (ekey, watch) in &state.settled_watches {
        if watch.active_condition
            && !is_known_paused(&watch.bot_name)
            && !batch.verified_settled_keys.contains(ekey)
        {
            batch.keep_settled_recheck = true;
        }
    }

    let open_turns = batch.open_turns;
    let verified_settled_keys = batch.verified_settled_keys;
    let verified_relay_pickup_keys = batch.verified_relay_pickup_keys;
    let settled_candidates = batch.settled_candidates;
    let keep_settled_recheck = batch.keep_settled_recheck;

    let working_ids: Vec<String> = open_turns
        .iter()
        .filter(|t| {
            agents_by_chat
                .get(&t.chat_id)
                .is_some_and(|r| r.state == "working")
        })
        .map(|t| t.chat_id.clone())
        .collect();
    let proc_map = inspector.collect_snapshot(
        &working_ids,
        &cfg.codex_sessions_dir,
        &cfg.xdg_cache_home,
        now_ms,
    );
    let obs_paths = ObserverPaths {
        home_dir: cfg.home_dir.clone(),
        orca_app_support_dir: cfg.orca_app_support_dir.clone(),
        codex_sessions_dir: cfg.codex_sessions_dir.clone(),
        trusted_workspace_roots: cfg.trusted_workspace_roots.clone(),
    };
    let verified_open_keys: BTreeSet<String> = open_turns
        .iter()
        .filter(|t| !t.caller_session_id.is_empty())
        .map(|t| make_turn_key(&t.chat_id, t.turn_at_ms))
        .collect();
    let mut new_cands = Vec::new();
    for dt in open_turns {
        let tkey = make_turn_key(&dt.chat_id, dt.turn_at_ms);
        let row = agents_by_chat.get(&dt.chat_id);
        let ps = proc_map.get(&dt.chat_id);
        let io = ps.map(|p| {
            observer.observe(
                &dt.chat_id,
                row.map_or("", |r| r.agent.as_str()),
                p,
                &obs_paths,
            )
        });
        let obs = TurnObservation {
            bot_name: &dt.bot_name,
            chat_id: &dt.chat_id,
            turn_at_ms: dt.turn_at_ms,
            caller_session_id: &dt.caller_session_id,
            agent_row: row,
            snapshot_complete: snap_complete,
            proc_sample: ps,
            io_sample: io.as_ref(),
            now_ms,
        };
        let (mut upd, mut cand) =
            evaluate_turn(state.tracked_turns.get(&tkey), &obs, &cfg.thresholds);
        upd.source_key = dt.source_key.clone();
        if let Some(ref mut c) = cand {
            c.source_key = dt.source_key.clone();
        }
        state.tracked_turns.insert(tkey, upd);
        if let Some(c) = cand {
            new_cands.push(c);
        }
    }
    new_cands.extend(settled_candidates);

    if let Some(ref sdir) = sdir_opt {
        recover_inflight(
            &mut state,
            &verified_open_keys,
            &verified_settled_keys,
            &verified_relay_pickup_keys,
            &relay_index,
            &all_open_reqs_by_chat,
            sdir,
            &cfg.state_dir,
            orca,
            persistence,
            now_ms,
            deadline,
            &mut report,
        )?;
    }
    for cand in new_cands {
        let ekey = cand.event_key();
        if state.deliveries.contains_key(&ekey) {
            continue;
        }
        let eff_sk = cand.source_key.as_deref().or_else(|| {
            state
                .settled_watches
                .get(&ekey)
                .and_then(|w| w.request_message_id.as_deref())
        });
        if let Some(sk) = eff_sk {
            let already_alerted = state.alerted_request_ids.contains_key(sk);
            let already_inflight = state.deliveries.values().any(|d| match d {
                DeliveryRecord::InFlight {
                    source_key: Some(dsk),
                    ..
                } => dsk == sk,
                _ => false,
            });
            if already_alerted || already_inflight {
                state.settled_watches.remove(&ekey);
                continue;
            }
        }
        report.alerts_triggered += 1;
        if dry_run {
            report.would_send.push(ekey);
            continue;
        }
        let Some(ref sdir) = sdir_opt else { continue };
        dispatch_new_alert(
            &mut state,
            &ekey,
            &cand,
            sdir,
            &cfg.state_dir,
            orca,
            persistence,
            now_ms,
            deadline,
            &mut report,
        )?;
    }

    if !had_err && snap_complete {
        let prev_seen = std::mem::take(&mut state.last_seen_agent_updated_at);
        state.last_seen_agent_updated_at = matched_bot_sessions
            .into_iter()
            .filter(|(sid, (bn, _))| queried_bots.contains(bn) || prev_seen.contains_key(sid))
            .map(|(sid, (_, u))| (sid, u))
            .collect();
    }
    state.has_pending_settled_checks = keep_settled_recheck
        || (state.has_pending_settled_checks
            && (had_err
                || !snap_complete
                || matches!(open_reqs, OpenRequestsSnapshot::Unavailable)));
    state.pending_reconcile = had_err;
    if !had_err {
        state.last_orca_db_stamp = Some(db_stamp);
        if let RelaySnapshot::Authoritative { ref stamp, .. } = relay_snap {
            state.last_relay_stamp = Some(stamp.clone());
        }
        if did_full {
            state.bot_scan_cursor = 0;
            state.last_full_reconcile_at_ms = now_ms;
        } else if let Some((end, total)) = scheduled_sweep_progress {
            if end >= total {
                state.bot_scan_cursor = 0;
                state.last_full_reconcile_at_ms = now_ms;
            } else {
                state.bot_scan_cursor = end;
            }
        }
    }
    gc_state_with_active_ids(
        &mut state,
        now_ms,
        matches!(open_reqs, OpenRequestsSnapshot::Authoritative(_))
            .then_some(&all_open_req_msg_ids),
        relay_index
            .authoritative
            .then_some(&relay_index.active_domain_keys),
    );
    report.tracked_turns = state.tracked_turns.len();
    if let Some(ref sdir) = sdir_opt {
        save_state(persistence, sdir, &state)?;
    }
    Ok(report)
}
