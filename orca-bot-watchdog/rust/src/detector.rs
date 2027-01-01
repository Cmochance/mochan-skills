//! L1 pure-function stall & incident state machine (zero I/O, depends only on `model`).

use crate::model::{
    AgentRow, IncidentCandidate, IncidentKind, IoHeartbeatSample, LeafProcState, ObservationStatus,
    ProcessTreeSample, Thresholds, TrackedTurn,
};

#[derive(Debug)]
pub struct TurnObservation<'a> {
    pub bot_name: &'a str,
    pub chat_id: &'a str,
    pub turn_at_ms: u64,
    pub caller_session_id: &'a str,
    pub agent_row: Option<&'a AgentRow>,
    pub snapshot_complete: bool,
    pub proc_sample: Option<&'a ProcessTreeSample>,
    pub io_sample: Option<&'a IoHeartbeatSample>,
    pub now_ms: u64,
}

fn new_tracked_turn(obs: &TurnObservation<'_>) -> TrackedTurn {
    TrackedTurn {
        bot_name: obs.bot_name.to_string(),
        chat_id: obs.chat_id.to_string(),
        turn_at_ms: obs.turn_at_ms,
        caller_session_id: obs.caller_session_id.to_string(),
        agent_kind: obs.agent_row.map(|r| r.agent.clone()).unwrap_or_default(),
        dropped_ticks: 0,
        human_wait_since_ms: None,
        last_io_fingerprint: String::new(),
        last_io_or_turnover_at_ms: obs.now_ms,
        zero_cpu_since_ms: None,
        prev_proc_sample_at_ms: None,
        leaf_procs: Vec::new(),
        lock_paths: Vec::new(),
        source_key: None,
        first_seen_at_ms: obs.now_ms,
        last_seen_at_ms: obs.now_ms,
    }
}

fn clear_working_cpu_baseline(turn: &mut TrackedTurn) {
    turn.zero_cpu_since_ms = None;
    turn.prev_proc_sample_at_ms = None;
    turn.leaf_procs.clear();
}

fn build_candidate(
    turn: &TrackedTurn,
    kind: IncidentKind,
    duration_secs: u64,
) -> IncidentCandidate {
    let leaf_summaries = turn
        .leaf_procs
        .iter()
        .map(|l| format!("pid={} ({})", l.pid, l.command_summary))
        .collect();
    IncidentCandidate {
        bot_name: turn.bot_name.clone(),
        chat_id: turn.chat_id.clone(),
        turn_at_ms: turn.turn_at_ms,
        caller_session_id: turn.caller_session_id.clone(),
        kind,
        duration_secs,
        leaf_summaries,
        lock_paths: turn.lock_paths.clone(),
        source_key: turn.source_key.clone(),
    }
}

fn sort_leaves(leaves: &[LeafProcState]) -> Vec<LeafProcState> {
    let mut out = leaves.to_vec();
    out.sort_by_key(|l| (l.pid, l.start_time_us));
    out
}

fn same_leaf_set(a: &[LeafProcState], b: &[LeafProcState]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| x.pid == y.pid && x.start_time_us == y.start_time_us)
}

/// Evaluates one observation tick for a tracked open turn and optionally emits an incident.
pub fn evaluate_turn(
    prev: Option<&TrackedTurn>,
    obs: &TurnObservation<'_>,
    thresholds: &Thresholds,
) -> (TrackedTurn, Option<IncidentCandidate>) {
    let matched_prev = prev.filter(|p| p.chat_id == obs.chat_id && p.turn_at_ms == obs.turn_at_ms);
    let mut turn = match matched_prev {
        Some(p) => p.clone(),
        None => new_tracked_turn(obs),
    };
    turn.bot_name = obs.bot_name.to_string();
    turn.caller_session_id = obs.caller_session_id.to_string();
    turn.last_seen_at_ms = obs.now_ms;
    if let Some(row) = obs.agent_row
        && !row.agent.is_empty()
    {
        turn.agent_kind = row.agent.clone();
    }
    if let Some(io) = obs.io_sample {
        turn.lock_paths = io.lock_paths.clone();
    }

    let state_str = obs.agent_row.map(|r| r.state.as_str());
    match state_str {
        None if !obs.snapshot_complete => (turn, None),
        None | Some("done") => {
            turn.human_wait_since_ms = None;
            clear_working_cpu_baseline(&mut turn);
            if !obs.snapshot_complete {
                return (turn, None);
            }
            turn.dropped_ticks = turn.dropped_ticks.saturating_add(1);
            if turn.dropped_ticks >= thresholds.dropped_confirm_ticks {
                let dur = obs.now_ms.saturating_sub(turn.first_seen_at_ms) / 1000;
                let cand = build_candidate(&turn, IncidentKind::SessionDropped, dur);
                return (turn, Some(cand));
            }
            (turn, None)
        }
        Some("blocked") | Some("waiting") => {
            turn.dropped_ticks = 0;
            clear_working_cpu_baseline(&mut turn);
            let since = *turn.human_wait_since_ms.get_or_insert(obs.now_ms);
            let elapsed_ms = obs.now_ms.saturating_sub(since);
            if elapsed_ms >= thresholds.human_attention_secs.saturating_mul(1000) {
                let cand =
                    build_candidate(&turn, IncidentKind::NeedsHumanAttention, elapsed_ms / 1000);
                return (turn, Some(cand));
            }
            (turn, None)
        }
        Some("working") => evaluate_working_turn(turn, matched_prev.is_some(), obs, thresholds),
        Some(_) => {
            turn.human_wait_since_ms = None;
            clear_working_cpu_baseline(&mut turn);
            (turn, None)
        }
    }
}

fn evaluate_working_turn(
    mut turn: TrackedTurn,
    had_prev: bool,
    obs: &TurnObservation<'_>,
    thresholds: &Thresholds,
) -> (TrackedTurn, Option<IncidentCandidate>) {
    turn.dropped_ticks = 0;
    turn.human_wait_since_ms = None;

    let mut io_changed = false;
    if let Some(io) = obs.io_sample
        && !io.io_fingerprint.is_empty()
    {
        if had_prev && io.io_fingerprint != turn.last_io_fingerprint {
            io_changed = true;
        }
        turn.last_io_fingerprint = io.io_fingerprint.clone();
    }

    let Some(ps) = obs.proc_sample else {
        if io_changed {
            turn.last_io_or_turnover_at_ms = obs.now_ms;
        }
        clear_working_cpu_baseline(&mut turn);
        return (turn, None);
    };

    if !matches!(ps.status, ObservationStatus::Complete) || ps.leaf_procs.is_empty() {
        if io_changed {
            turn.last_io_or_turnover_at_ms = obs.now_ms;
        }
        clear_working_cpu_baseline(&mut turn);
        return (turn, None);
    }

    let mut curr_leaves = sort_leaves(&ps.leaf_procs);
    let same_set =
        turn.prev_proc_sample_at_ms.is_some() && same_leaf_set(&turn.leaf_procs, &curr_leaves);

    if io_changed || !same_set {
        if had_prev {
            turn.last_io_or_turnover_at_ms = obs.now_ms;
        }
        turn.zero_cpu_since_ms = None;
        for l in &mut curr_leaves {
            l.spin_since_ms = None;
            let prev_grace = turn
                .leaf_procs
                .iter()
                .find(|p| p.pid == l.pid && p.start_time_us == l.start_time_us)
                .and_then(|p| p.grace_started_at_ms);
            l.grace_started_at_ms = if l.is_external_wait_grace {
                prev_grace.or(Some(obs.now_ms))
            } else {
                None
            };
        }
        turn.prev_proc_sample_at_ms = Some(obs.now_ms);
        turn.leaf_procs = curr_leaves;
        return (turn, None);
    }

    let prev_at_ms = turn.prev_proc_sample_at_ms.unwrap_or(obs.now_ms);
    let regressed = turn
        .leaf_procs
        .iter()
        .zip(curr_leaves.iter())
        .any(|(p, c)| c.cpu_total_ns < p.cpu_total_ns);
    if regressed {
        clear_working_cpu_baseline(&mut turn);
        return (turn, None);
    }

    let elapsed_wall_ms = obs.now_ms.saturating_sub(prev_at_ms);
    if elapsed_wall_ms < thresholds.min_sample_elapsed_ms {
        return (turn, None);
    }

    if elapsed_wall_ms > thresholds.max_sample_gap_ms {
        turn.last_io_or_turnover_at_ms = obs.now_ms;
        turn.zero_cpu_since_ms = None;
        for l in &mut curr_leaves {
            l.spin_since_ms = None;
            let prev_grace = turn
                .leaf_procs
                .iter()
                .find(|p| p.pid == l.pid && p.start_time_us == l.start_time_us)
                .and_then(|p| p.grace_started_at_ms);
            l.grace_started_at_ms = if l.is_external_wait_grace {
                prev_grace.or(Some(obs.now_ms))
            } else {
                None
            };
        }
        turn.prev_proc_sample_at_ms = Some(obs.now_ms);
        turn.leaf_procs = curr_leaves;
        return (turn, None);
    }

    let wall_ns = (elapsed_wall_ms as f64) * 1_000_000.0;
    let mut total_cpu_delta_ns: u128 = 0;
    for (prev_l, curr_l) in turn.leaf_procs.iter().zip(curr_leaves.iter_mut()) {
        let delta_ns = curr_l.cpu_total_ns.saturating_sub(prev_l.cpu_total_ns);
        total_cpu_delta_ns = total_cpu_delta_ns.saturating_add(delta_ns as u128);
        curr_l.grace_started_at_ms = prev_l
            .grace_started_at_ms
            .or_else(|| curr_l.is_external_wait_grace.then_some(prev_at_ms));
        let duty = (delta_ns as f64) / wall_ns;
        if duty >= thresholds.high_cpu_duty_ratio {
            curr_l.spin_since_ms = Some(prev_l.spin_since_ms.unwrap_or(prev_at_ms));
        } else {
            curr_l.spin_since_ms = None;
        }
    }

    let grace_ms = thresholds.external_wait_grace_secs.saturating_mul(1000);
    let has_active_grace = curr_leaves.iter().any(|l| {
        l.is_external_wait_grace
            && l.grace_started_at_ms
                .is_some_and(|start| obs.now_ms.saturating_sub(start) < grace_ms)
    });
    let eff_zero_ms = if has_active_grace {
        grace_ms
    } else {
        thresholds.zero_cpu_deadlock_secs.saturating_mul(1000)
    };

    if total_cpu_delta_ns == 0 {
        turn.zero_cpu_since_ms.get_or_insert(prev_at_ms);
    } else {
        turn.zero_cpu_since_ms = None;
    }

    turn.prev_proc_sample_at_ms = Some(obs.now_ms);
    turn.leaf_procs = curr_leaves;

    let io_dur = obs.now_ms.saturating_sub(turn.last_io_or_turnover_at_ms);
    if let Some(zs) = turn.zero_cpu_since_ms {
        let z_dur = obs.now_ms.saturating_sub(zs);
        if z_dur >= eff_zero_ms && io_dur >= eff_zero_ms {
            let cand = build_candidate(&turn, IncidentKind::ZeroCpuDeadlock, z_dur / 1000);
            return (turn, Some(cand));
        }
    }

    let spin_thr_ms = thresholds.high_cpu_spin_secs.saturating_mul(1000);
    if io_dur >= spin_thr_ms
        && let Some(max_spin_dur) = turn
            .leaf_procs
            .iter()
            .filter_map(|l| l.spin_since_ms.map(|s| obs.now_ms.saturating_sub(s)))
            .filter(|&d| d >= spin_thr_ms)
            .max()
    {
        let cand = build_candidate(&turn, IncidentKind::HighCpuSpinLoop, max_spin_dur / 1000);
        return (turn, Some(cand));
    }

    (turn, None)
}
