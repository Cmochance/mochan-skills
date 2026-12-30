//! Pure state-machine & serde roundtrip tests (T3a, T4, T5, T6, T10).

use orca_bot_watchdog::detector::{TurnObservation, evaluate_turn};
use orca_bot_watchdog::model::{
    AgentRow, DeliveryChannel, DeliveryRecord, FrozenAlertPayload, IncidentKind, IncompleteReason,
    IoHeartbeatSample, LeafProcState, ObservationStatus, ProcessTreeSample, STATE_SCHEMA_VERSION,
    Thresholds, TrackedTurn, WatchdogState, classify_leaf_command, make_turn_key,
};

const BOT_CHAT: &str = "11111111-1111-4111-8111-111111111111";
const CALLER: &str = "22222222-2222-4222-8222-222222222222";
const TURN_AT: u64 = 1_700_000_000_000;

fn agent_row(state: &str) -> AgentRow {
    AgentRow {
        orca_session_id: BOT_CHAT.to_string(),
        kind: "chat".to_string(),
        agent: "antigravity".to_string(),
        state: state.to_string(),
        worktree_id: "folder:/Users/test/.orca/bots/mochan-atlas-developer".to_string(),
        workspace: "/Users/test/.orca/bots/mochan-atlas-developer".to_string(),
        host_id: "local".to_string(),
        updated_at: TURN_AT,
    }
}

fn leaf(pid: u32, start_us: u64, exe: &str, argv: &[&str], cpu_ns: u64) -> LeafProcState {
    let args: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
    let (summary, _, is_grace) = classify_leaf_command(exe, &args);
    LeafProcState {
        pid,
        start_time_us: start_us,
        command_summary: summary,
        cpu_total_ns: cpu_ns,
        spin_since_ms: None,
        is_external_wait_grace: is_grace,
        grace_started_at_ms: None,
    }
}

fn proc_sample(at_ms: u64, leaf_procs: Vec<LeafProcState>) -> ProcessTreeSample {
    ProcessTreeSample {
        at_ms,
        status: ObservationStatus::Complete,
        leaf_procs,
        writable_files: Vec::new(),
        open_lock_paths: Vec::new(),
        cwd_paths: Vec::new(),
    }
}

fn io_sample(fp: &str, locks: &[&str]) -> IoHeartbeatSample {
    IoHeartbeatSample {
        io_fingerprint: fp.to_string(),
        lock_paths: locks.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn step(
    prev: Option<&TrackedTurn>,
    row: Option<&AgentRow>,
    complete: bool,
    ps: Option<&ProcessTreeSample>,
    io: Option<&IoHeartbeatSample>,
    now_ms: u64,
    th: &Thresholds,
) -> (
    TrackedTurn,
    Option<orca_bot_watchdog::model::IncidentCandidate>,
) {
    let obs = TurnObservation {
        bot_name: "developer",
        chat_id: BOT_CHAT,
        turn_at_ms: TURN_AT,
        caller_session_id: CALLER,
        agent_row: row,
        snapshot_complete: complete,
        proc_sample: ps,
        io_sample: io,
        now_ms,
    };
    evaluate_turn(prev, &obs, th)
}

#[test]
fn t3a_session_dropped_confirm_and_incomplete_freeze() {
    let th = Thresholds::default();
    let done = agent_row("done");
    let working = agent_row("working");

    // Tick 1: absent -> dropped_ticks = 1, no incident yet.
    let (t1, inc1) = step(None, None, true, None, None, 100_000, &th);
    assert_eq!(t1.dropped_ticks, 1);
    assert!(inc1.is_none());

    // Incomplete snapshot freezes dropped_ticks at 1 without firing.
    let (t_inc, inc_mid) = step(Some(&t1), None, false, None, None, 160_000, &th);
    assert_eq!(t_inc.dropped_ticks, 1);
    assert!(inc_mid.is_none());

    // Tick 2 complete with state="done" -> triggers SessionDropped.
    let (t2, inc2) = step(Some(&t_inc), Some(&done), true, None, None, 220_000, &th);
    assert_eq!(t2.dropped_ticks, 2);
    assert_eq!(
        inc2.expect("expected SessionDropped").kind,
        IncidentKind::SessionDropped
    );

    // Returning to working resets dropped_ticks to 0.
    let (t3, inc3) = step(Some(&t2), Some(&working), true, None, None, 280_000, &th);
    assert_eq!(t3.dropped_ticks, 0);
    assert!(inc3.is_none());
}

#[test]
fn t4_needs_human_attention_merges_waiting_and_blocked() {
    let th = Thresholds::default();
    let waiting = agent_row("waiting");
    let blocked = agent_row("blocked");

    let (t0, inc0) = step(None, Some(&waiting), true, None, None, 10_000, &th);
    assert!(inc0.is_none());
    assert_eq!(t0.dropped_ticks, 0);

    // 100s in waiting -> switch to blocked -> total 100s < 180s.
    let (t1, inc1) = step(Some(&t0), Some(&blocked), true, None, None, 110_000, &th);
    assert!(inc1.is_none());
    assert_eq!(t1.dropped_ticks, 0);

    // 80s more in blocked -> total 180s == human_attention_secs -> triggers once.
    let (t2, inc2) = step(Some(&t1), Some(&blocked), true, None, None, 190_000, &th);
    let cand = inc2.expect("expected NeedsHumanAttention at 180s");
    assert_eq!(cand.kind, IncidentKind::NeedsHumanAttention);
    assert_eq!(cand.duration_secs, 180);
    assert_eq!(t2.dropped_ticks, 0);
}

#[test]
fn t5a_zero_cpu_deadlock_busy_then_independent_599s_and_600s_sequences() {
    let th = Thresholds::default();
    let working = agent_row("working");
    let locks = [
        "mochan-skills/.build/alyse-make.lock",
        "xdg-cache:e2b-rust/mochan-skills-abcdef123456/cargo-target/cargo.lock",
    ];
    let io = io_sample("fp-static", &locks);

    let run_busy_prefix = || -> TrackedTurn {
        let mut cur: Option<TrackedTurn> = None;
        for (i, sec) in [0u64, 60, 120, 180].iter().enumerate() {
            let ms = sec * 1000;
            let cpu = (i as u64) * 5_000_000_000;
            let ps = proc_sample(
                ms,
                vec![leaf(4001, 10, "/usr/bin/cargo", &["cargo", "test"], cpu)],
            );
            let (next, inc) = step(
                cur.as_ref(),
                Some(&working),
                true,
                Some(&ps),
                Some(&io),
                ms,
                &th,
            );
            assert!(inc.is_none(), "busy phase must stay silent at {sec}s");
            cur = Some(next);
        }
        cur.unwrap()
    };

    // Sequence 1: stalls from 180s up to 779s (stall = 599s, last gap = 59s >= 5s) -> silent.
    let mut seq1 = run_busy_prefix();
    for sec in [240u64, 300, 360, 420, 480, 540, 600, 660, 720, 779] {
        let ms = sec * 1000;
        let ps = proc_sample(
            ms,
            vec![leaf(
                4001,
                10,
                "/usr/bin/cargo",
                &["cargo", "test"],
                15_000_000_000,
            )],
        );
        let (next, inc) = step(
            Some(&seq1),
            Some(&working),
            true,
            Some(&ps),
            Some(&io),
            ms,
            &th,
        );
        assert!(inc.is_none(), "must remain silent at stall={}s", sec - 180);
        seq1 = next;
    }

    // Sequence 2: stalls from 180s up to 780s (stall = 600s, last gap = 60s >= 5s) -> triggers.
    let mut seq2 = run_busy_prefix();
    let mut fired = None;
    for sec in [240u64, 300, 360, 420, 480, 540, 600, 660, 720, 780] {
        let ms = sec * 1000;
        let ps = proc_sample(
            ms,
            vec![leaf(
                4001,
                10,
                "/usr/bin/cargo",
                &["cargo", "test"],
                15_000_000_000,
            )],
        );
        let (next, inc) = step(
            Some(&seq2),
            Some(&working),
            true,
            Some(&ps),
            Some(&io),
            ms,
            &th,
        );
        if sec < 780 {
            assert!(inc.is_none());
        } else {
            fired = inc;
        }
        seq2 = next;
    }
    let cand = fired.expect("expected ZeroCpuDeadlock at 600s");
    assert_eq!(cand.kind, IncidentKind::ZeroCpuDeadlock);
    assert!(
        cand.lock_paths
            .iter()
            .any(|p| p == "mochan-skills/.build/alyse-make.lock")
    );
    assert!(
        cand.lock_paths
            .iter()
            .any(|p| p == "xdg-cache:e2b-rust/mochan-skills-abcdef123456/cargo-target/cargo.lock")
    );
}

#[test]
fn t5b_external_wait_grace_independent_boundaries() {
    let th = Thresholds::default();
    let working = agent_row("working");
    let io = io_sample("fp-wait", &[]);

    let run_seq = |exe: &str, argv: &[&str], end_sec: u64| -> Option<IncidentKind> {
        let mut cur: Option<TrackedTurn> = None;
        let mut sec = 0u64;
        loop {
            let ms = sec * 1000;
            let ps = proc_sample(ms, vec![leaf(5001, 20, exe, argv, 1_000_000)]);
            let (next, inc) = step(
                cur.as_ref(),
                Some(&working),
                true,
                Some(&ps),
                Some(&io),
                ms,
                &th,
            );
            cur = Some(next);
            if sec == end_sec {
                return inc.map(|c| c.kind);
            }
            assert!(inc.is_none(), "unexpected early fire at {sec}s");
            sec = (sec + 60).min(end_sec);
        }
    };

    // ar-route web-review gets 1200s grace: 1199s silent, 1200s fires.
    assert_eq!(
        run_seq("/usr/local/bin/ar-route", &["ar-route", "web-review"], 1199),
        None
    );
    assert_eq!(
        run_seq("/usr/local/bin/ar-route", &["ar-route", "web-review"], 1200),
        Some(IncidentKind::ZeroCpuDeadlock)
    );

    // Non-grace ar-route route fires at standard 600s.
    assert_eq!(
        run_seq("/usr/local/bin/ar-route", &["ar-route", "route"], 599),
        None
    );
    assert_eq!(
        run_seq("/usr/local/bin/ar-route", &["ar-route", "route"], 600),
        Some(IncidentKind::ZeroCpuDeadlock)
    );
}

#[test]
fn t5c_sleep_long_gap_resets_baseline_without_false_alarm() {
    let th = Thresholds::default();
    let working = agent_row("working");
    let io = io_sample("fp-sleep", &[]);

    let ps0 = proc_sample(
        0,
        vec![leaf(6001, 30, "/usr/bin/cargo", &["cargo", "build"], 500)],
    );
    let (t0, inc0) = step(None, Some(&working), true, Some(&ps0), Some(&io), 0, &th);
    assert!(inc0.is_none());

    // Jump directly to 601s (> max_sample_gap_ms 150s) with 0 CPU delta & zero I/O.
    let ps1 = proc_sample(
        601_000,
        vec![leaf(6001, 30, "/usr/bin/cargo", &["cargo", "build"], 500)],
    );
    let (t1, inc1) = step(
        Some(&t0),
        Some(&working),
        true,
        Some(&ps1),
        Some(&io),
        601_000,
        &th,
    );
    assert!(inc1.is_none(), "sleep gap must reset baseline, not fire");
    assert_eq!(t1.last_io_or_turnover_at_ms, 601_000);
    assert!(t1.zero_cpu_since_ms.is_none());
}

#[test]
fn t6a_t6b_low_cpu_and_leaf_turnover_never_false_alarm() {
    let th = Thresholds::default();
    let working = agent_row("working");
    let io = io_sample("fp-steady", &[]);

    // T6a: 5ms CPU per 60s (0.008% < 80%) for 30 minutes -> silent.
    let mut cur: Option<TrackedTurn> = None;
    for tick in 0..=30u64 {
        let ms = tick * 60_000;
        let cpu = tick * 5_000_000; // 5ms in ns
        let ps = proc_sample(
            ms,
            vec![leaf(7001, 40, "/usr/bin/cargo", &["cargo", "test"], cpu)],
        );
        let (next, inc) = step(
            cur.as_ref(),
            Some(&working),
            true,
            Some(&ps),
            Some(&io),
            ms,
            &th,
        );
        assert!(inc.is_none(), "low cpu tick {tick} must stay silent");
        cur = Some(next);
    }

    // T6b: rustc leaf turnover every 2 min for 40 minutes at 95% CPU -> silent.
    let mut cur2: Option<TrackedTurn> = None;
    for tick in 0..=40u64 {
        let ms = tick * 60_000;
        let pid = 8000 + (tick / 2) as u32;
        let start_us = 100 + (tick / 2) * 1000;
        let cpu = (tick % 2) * 57_000_000_000;
        let ps = proc_sample(
            ms,
            vec![leaf(pid, start_us, "/usr/bin/rustc", &["rustc"], cpu)],
        );
        let (next, inc) = step(
            cur2.as_ref(),
            Some(&working),
            true,
            Some(&ps),
            Some(&io),
            ms,
            &th,
        );
        assert!(inc.is_none(), "rustc turnover tick {tick} must stay silent");
        cur2 = Some(next);
    }
}

#[test]
fn t6c_high_cpu_spin_independent_899s_and_900s_sequences() {
    let th = Thresholds::default();
    let working = agent_row("working");
    let io = io_sample("fp-spin", &[]);

    let run_spin = |end_sec: u64| -> Option<orca_bot_watchdog::model::IncidentCandidate> {
        let mut cur: Option<TrackedTurn> = None;
        let mut sec = 0u64;
        let mut cpu_ns = 1_000_000u64;
        loop {
            let ms = sec * 1000;
            let ps = proc_sample(
                ms,
                vec![leaf(9001, 50, "/usr/bin/python3", &["python3"], cpu_ns)],
            );
            let (next, inc) = step(
                cur.as_ref(),
                Some(&working),
                true,
                Some(&ps),
                Some(&io),
                ms,
                &th,
            );
            cur = Some(next);
            if sec == end_sec {
                return inc;
            }
            assert!(inc.is_none(), "unexpected early spin fire at {sec}s");
            let next_sec = (sec + 60).min(end_sec);
            let dt_s = next_sec - sec;
            // 92% duty ratio (>= 80% threshold).
            cpu_ns += dt_s * 920_000_000;
            sec = next_sec;
        }
    };

    assert!(run_spin(899).is_none(), "899s spin must stay silent");
    let cand = run_spin(900).expect("900s spin must fire HighCpuSpinLoop");
    assert_eq!(cand.kind, IncidentKind::HighCpuSpinLoop);
    assert!(
        cand.kind
            .headline_zh()
            .contains("疑似高 CPU 单进程无输出空转")
    );
}

#[test]
fn t6d_abnormal_samples_never_produce_false_positives() {
    let th = Thresholds::default();
    let working = agent_row("working");
    let io = io_sample("fp-abn", &[]);

    // Seed baseline at t=0.
    let ps0 = proc_sample(
        0,
        vec![leaf(9100, 1, "/usr/bin/cargo", &["cargo", "test"], 10_000)],
    );
    let (t0, _) = step(None, Some(&working), true, Some(&ps0), Some(&io), 0, &th);

    // 1) Incomplete observation clears timers.
    let inc_ps = ProcessTreeSample {
        at_ms: 60_000,
        status: ObservationStatus::Incomplete(IncompleteReason::KernelCallFailed),
        leaf_procs: Vec::new(),
        writable_files: Vec::new(),
        open_lock_paths: Vec::new(),
        cwd_paths: Vec::new(),
    };
    let (t1, inc1) = step(
        Some(&t0),
        Some(&working),
        true,
        Some(&inc_ps),
        Some(&io),
        60_000,
        &th,
    );
    assert!(inc1.is_none());
    assert!(t1.zero_cpu_since_ms.is_none());

    // 2) Empty leaf set clears timers.
    let empty_ps = proc_sample(120_000, Vec::new());
    let (t2, inc2) = step(
        Some(&t1),
        Some(&working),
        true,
        Some(&empty_ps),
        Some(&io),
        120_000,
        &th,
    );
    assert!(inc2.is_none());
    assert!(t2.prev_proc_sample_at_ms.is_none());

    // 3) Re-seed then regress CPU counter (curr < prev) -> clears timers.
    let ps_hi = proc_sample(
        180_000,
        vec![leaf(9100, 1, "/usr/bin/cargo", &["cargo", "test"], 50_000)],
    );
    let (t3, _) = step(
        Some(&t2),
        Some(&working),
        true,
        Some(&ps_hi),
        Some(&io),
        180_000,
        &th,
    );
    let ps_lo = proc_sample(
        240_000,
        vec![leaf(9100, 1, "/usr/bin/cargo", &["cargo", "test"], 10_000)],
    );
    let (t4, inc4) = step(
        Some(&t3),
        Some(&working),
        true,
        Some(&ps_lo),
        Some(&io),
        240_000,
        &th,
    );
    assert!(inc4.is_none());
    assert!(t4.prev_proc_sample_at_ms.is_none());

    // 4) Short interval (< 5s) preserves baseline without firing.
    let ps_a = proc_sample(
        300_000,
        vec![leaf(9100, 1, "/usr/bin/cargo", &["cargo", "test"], 10_000)],
    );
    let (t5, _) = step(
        Some(&t4),
        Some(&working),
        true,
        Some(&ps_a),
        Some(&io),
        300_000,
        &th,
    );
    let ps_short = proc_sample(
        302_000,
        vec![leaf(9100, 1, "/usr/bin/cargo", &["cargo", "test"], 10_000)],
    );
    let (t6, inc6) = step(
        Some(&t5),
        Some(&working),
        true,
        Some(&ps_short),
        Some(&io),
        302_000,
        &th,
    );
    assert!(inc6.is_none());
    assert_eq!(t6.prev_proc_sample_at_ms, Some(300_000));
}

#[test]
fn t10_watchdog_state_full_roundtrip_all_4_delivery_variants() {
    let mut state = WatchdogState::new();
    assert_eq!(state.schema_version, STATE_SCHEMA_VERSION);
    state.last_full_reconcile_at_ms = 1_700_000_010_000;
    state.pending_reconcile = true;
    state.tracked_turns.insert(
        make_turn_key(BOT_CHAT, TURN_AT),
        TrackedTurn {
            bot_name: "developer".to_string(),
            chat_id: BOT_CHAT.to_string(),
            turn_at_ms: TURN_AT,
            caller_session_id: CALLER.to_string(),
            agent_kind: "antigravity".to_string(),
            dropped_ticks: 0,
            human_wait_since_ms: None,
            last_io_fingerprint: "fp1".to_string(),
            last_io_or_turnover_at_ms: TURN_AT,
            zero_cpu_since_ms: Some(TURN_AT + 60_000),
            prev_proc_sample_at_ms: Some(TURN_AT + 120_000),
            leaf_procs: vec![leaf(
                1234,
                999,
                "/usr/bin/cargo",
                &["cargo", "test"],
                42_000,
            )],
            lock_paths: vec!["mochan-skills/.build/alyse-make.lock".to_string()],
            first_seen_at_ms: TURN_AT,
            last_seen_at_ms: TURN_AT + 120_000,
        },
    );
    state.deliveries.insert(
        "k1".to_string(),
        DeliveryRecord::InFlight {
            channel: DeliveryChannel::OrchestrationSend,
            request_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_string()),
            attempts: 1,
            ever_ambiguous: true,
            frozen: FrozenAlertPayload {
                recipient: format!("orca_session_id:{CALLER}"),
                subject: "[watchdog] alert".to_string(),
                body: "frozen body".to_string(),
            },
            updated_at_ms: 100,
        },
    );
    state.deliveries.insert(
        "k2".to_string(),
        DeliveryRecord::Delivered {
            channel: DeliveryChannel::AgentSend,
            receipt_id: Some("req-2".to_string()),
            updated_at_ms: 200,
        },
    );
    state.deliveries.insert(
        "k3".to_string(),
        DeliveryRecord::uncertain(
            DeliveryChannel::AgentSend,
            None,
            "agent_send_crash_recovery_without_request_id",
            300,
        ),
    );
    state.deliveries.insert(
        "k4".to_string(),
        DeliveryRecord::rejected(
            DeliveryChannel::OrchestrationSend,
            "permission_denied".to_string(),
            "denied".to_string(),
            400,
        ),
    );

    let json = serde_json::to_string_pretty(&state).expect("serialize state");
    let decoded: WatchdogState = serde_json::from_str(&json).expect("deserialize state");
    assert_eq!(state, decoded);
}
