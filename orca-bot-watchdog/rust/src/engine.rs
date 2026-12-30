//! L3 watchdog orchestration engine (`run_tick`, `status`, `doctor`).

#[path = "engine_delivery.rs"]
mod delivery;
#[path = "engine_discovery.rs"]
mod discovery;
#[path = "engine_status.rs"]
mod status;

pub use status::{DoctorCheck, DoctorReport, StatusReport, build_status, run_doctor};

use crate::config::WatchdogConfig;
use crate::detector::{TurnObservation, evaluate_turn};
use crate::fs_guard::{FlockGuard, VerifiedDir, try_list_verified_dir_names, unlink_if_exists};
use crate::heartbeat_fs::{ObserverPaths, WorkspaceObserver};
use crate::model::{AgentRow, BotRosterCache, make_turn_key};
use crate::orca_cli::OrcaClient;
use crate::proc_inspect::{ProcessInspector, canonical_or_raw};
use crate::state_store::{
    DiskStatePersistence, LOCK_FILE_NAME, StatePersistence, gc_state, load_state_in_dir,
    load_state_readonly, sample_orca_db_stamp,
};
use delivery::{dispatch_new_alert, recover_inflight, save_state};
use discovery::{query_and_reconcile_bots, resolve_agent_bot_name, scan_bot_folders};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

const ROSTER_TTL_MS: u64 = 600_000;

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
    let full_period_ms = u64::from(cfg.thresholds.full_reconcile_every_ticks)
        * u64::from(cfg.thresholds.poll_interval_secs)
        * 1000;
    let db_changed = state.last_orca_db_stamp.as_ref() != Some(&db_stamp);

    if !force_poll
        && state.tracked_turns.is_empty()
        && !state.has_inflight_deliveries()
        && !state.pending_reconcile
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
        if !db_changed && now_ms.saturating_sub(state.last_full_reconcile_at_ms) < full_period_ms {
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
    let mut had_err = false;
    let folders = scan_bot_folders(&cfg.orca_bots_dir);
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

    let bots_dir_canon = canonical_or_raw(&cfg.orca_bots_dir);
    let mut bots_to_query: BTreeSet<String> = state
        .tracked_turns
        .values()
        .map(|t| t.bot_name.clone())
        .collect();
    let mut inc_bots = BTreeSet::new();
    let mut inc_session_ids = BTreeSet::new();
    let mut matched_bot_sessions: BTreeMap<String, (String, u64)> = BTreeMap::new();
    for row in agents_by_chat.values() {
        if row.kind != "chat" || row.host_id != "local" || !row.worktree_id.starts_with("folder:") {
            continue;
        }
        let Some(bn) = resolve_agent_bot_name(
            &row.workspace,
            &cfg.orca_bots_dir,
            &bots_dir_canon,
            &folders,
            &active_bots,
        ) else {
            continue;
        };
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
    let need_full = state.last_full_reconcile_at_ms == 0
        || force_poll
        || state.pending_reconcile
        || now_ms.saturating_sub(state.last_full_reconcile_at_ms) >= full_period_ms
        || (db_changed && inc_bots.is_empty());
    if need_full {
        bots_to_query.extend(active_bots.iter().cloned());
    }
    let mut did_full = need_full;
    let mut queried_bots = bots_to_query.clone();

    let (mut open_turns, mut known_chat_ids, bot_err) = query_and_reconcile_bots(
        &mut state,
        &bots_to_query,
        orca,
        now_ms,
        deadline,
        &mut report.diagnostics,
    );
    had_err |= bot_err;
    if !did_full
        && db_changed
        && !inc_session_ids.is_empty()
        && !inc_session_ids
            .iter()
            .all(|sid| known_chat_ids.contains(sid))
    {
        let rest: BTreeSet<String> = active_bots.difference(&queried_bots).cloned().collect();
        if !rest.is_empty() {
            let (more_turns, more_known, more_err) = query_and_reconcile_bots(
                &mut state,
                &rest,
                orca,
                now_ms,
                deadline,
                &mut report.diagnostics,
            );
            open_turns.extend(more_turns);
            known_chat_ids.extend(more_known);
            had_err |= more_err;
            queried_bots.extend(rest);
        }
        did_full = true;
    }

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
        let (upd, cand) = evaluate_turn(state.tracked_turns.get(&tkey), &obs, &cfg.thresholds);
        state.tracked_turns.insert(tkey, upd);
        if let Some(c) = cand {
            new_cands.push(c);
        }
    }

    if let Some(ref sdir) = sdir_opt {
        recover_inflight(
            &mut state,
            &verified_open_keys,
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
    state.pending_reconcile = had_err;
    if !had_err {
        state.last_orca_db_stamp = Some(db_stamp);
        if did_full {
            state.last_full_reconcile_at_ms = now_ms;
        }
    }
    gc_state(&mut state, now_ms);
    report.tracked_turns = state.tracked_turns.len();
    if let Some(ref sdir) = sdir_opt {
        save_state(persistence, sdir, &state)?;
    }
    Ok(report)
}
