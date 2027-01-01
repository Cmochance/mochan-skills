//! Pure detector edge-case & serde roundtrip tests (T6d, T10, Fix D).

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
fn t6d_abnormal_samples_never_produce_false_positives() {
    let th = Thresholds::default();
    let working = agent_row("working");
    let io = io_sample("fp-abn", &[]);

    let ps0 = proc_sample(
        0,
        vec![leaf(9100, 1, "/usr/bin/cargo", &["cargo", "test"], 10_000)],
    );
    let (t0, _) = step(None, Some(&working), true, Some(&ps0), Some(&io), 0, &th);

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
    assert!(inc1.is_none() && t1.zero_cpu_since_ms.is_none());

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
    assert!(inc2.is_none() && t2.prev_proc_sample_at_ms.is_none());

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
    assert!(inc4.is_none() && t4.prev_proc_sample_at_ms.is_none());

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
    assert!(inc6.is_none() && t6.prev_proc_sample_at_ms == Some(300_000));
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
            source_key: None,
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
            source_key: None,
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
        DeliveryRecord::uncertain(DeliveryChannel::AgentSend, None, "crash_no_req_id", 300),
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
    let json = serde_json::to_string_pretty(&state).unwrap();
    let decoded: WatchdogState = serde_json::from_str(&json).unwrap();
    assert_eq!(state, decoded);
}

#[test]
fn fix_d_incomplete_snapshot_preserves_waiting_and_zero_cpu_timers() {
    let th = Thresholds::default();
    let waiting = agent_row("waiting");
    let (w0, _) = step(None, Some(&waiting), true, None, None, 0, &th);
    let (w1, inc1) = step(Some(&w0), Some(&waiting), true, None, None, 120_000, &th);
    assert!(inc1.is_none() && w1.human_wait_since_ms == Some(0));
    let (w_gap, inc_gap) = step(Some(&w1), None, false, None, None, 150_000, &th);
    assert!(inc_gap.is_none() && w_gap.human_wait_since_ms == Some(0));
    let (_, inc_fire) = step(Some(&w_gap), Some(&waiting), true, None, None, 180_000, &th);
    assert_eq!(
        inc_fire.expect("NeedsHumanAttention").kind,
        IncidentKind::NeedsHumanAttention
    );

    let working = agent_row("working");
    let io = io_sample("fp-steady", &[]);
    let mut cur: Option<TrackedTurn> = None;
    for sec in [0u64, 60, 120, 180, 240, 300, 360, 420, 480] {
        let ms = sec * 1000;
        let ps = proc_sample(
            ms,
            vec![leaf(4001, 10, "/usr/bin/cargo", &["cargo", "test"], 1_000)],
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
        assert!(inc.is_none());
        cur = Some(next);
    }
    let (t_inc, inc_mid) = step(cur.as_ref(), None, false, None, None, 540_000, &th);
    assert!(inc_mid.is_none() && t_inc.zero_cpu_since_ms == Some(0));
    let ps_end = proc_sample(
        600_000,
        vec![leaf(4001, 10, "/usr/bin/cargo", &["cargo", "test"], 1_000)],
    );
    let (_, inc_end) = step(
        Some(&t_inc),
        Some(&working),
        true,
        Some(&ps_end),
        Some(&io),
        600_000,
        &th,
    );
    assert_eq!(
        inc_end.expect("ZeroCpuDeadlock").kind,
        IncidentKind::ZeroCpuDeadlock
    );
}

#[test]
fn fix_d_unknown_agent_state_does_not_clear_dropped_ticks() {
    let th = Thresholds::default();
    let paused = agent_row("paused");
    let (t1, inc1) = step(None, None, true, None, None, 60_000, &th);
    assert!(inc1.is_none() && t1.dropped_ticks == 1);
    let (t2, inc2) = step(Some(&t1), Some(&paused), true, None, None, 120_000, &th);
    assert!(inc2.is_none());
    assert_eq!(
        t2.dropped_ticks, 1,
        "unknown state must not clear dropped_ticks"
    );
}

#[test]
fn fix_d_empty_to_first_nonempty_io_resets_zero_cpu_timer() {
    let th = Thresholds::default();
    let working = agent_row("working");
    let empty_io = io_sample("", &[]);
    let first_io = io_sample("fp-first", &[]);
    let mut cur: Option<TrackedTurn> = None;
    for sec in [0u64, 60, 120, 180, 240] {
        let ms = sec * 1000;
        let ps = proc_sample(
            ms,
            vec![leaf(4002, 10, "/usr/bin/cargo", &["cargo", "test"], 1_000)],
        );
        let (next, inc) = step(
            cur.as_ref(),
            Some(&working),
            true,
            Some(&ps),
            Some(&empty_io),
            ms,
            &th,
        );
        assert!(inc.is_none());
        cur = Some(next);
    }
    let ps300 = proc_sample(
        300_000,
        vec![leaf(4002, 10, "/usr/bin/cargo", &["cargo", "test"], 1_000)],
    );
    let (t300, inc300) = step(
        cur.as_ref(),
        Some(&working),
        true,
        Some(&ps300),
        Some(&first_io),
        300_000,
        &th,
    );
    assert!(inc300.is_none() && t300.zero_cpu_since_ms.is_none());
    assert_eq!(t300.last_io_or_turnover_at_ms, 300_000);
    cur = Some(t300);
    for sec in [360u64, 420, 480, 540, 600, 660, 720, 780, 840] {
        let ms = sec * 1000;
        let ps = proc_sample(
            ms,
            vec![leaf(4002, 10, "/usr/bin/cargo", &["cargo", "test"], 1_000)],
        );
        let (next, inc) = step(
            cur.as_ref(),
            Some(&working),
            true,
            Some(&ps),
            Some(&first_io),
            ms,
            &th,
        );
        assert!(inc.is_none(), "must not false alarm at {sec}s");
        cur = Some(next);
    }
    let ps900 = proc_sample(
        900_000,
        vec![leaf(4002, 10, "/usr/bin/cargo", &["cargo", "test"], 1_000)],
    );
    let (_, inc900) = step(
        cur.as_ref(),
        Some(&working),
        true,
        Some(&ps900),
        Some(&first_io),
        900_000,
        &th,
    );
    assert_eq!(
        inc900.expect("ZeroCpuDeadlock at 900s").kind,
        IncidentKind::ZeroCpuDeadlock
    );
}

#[test]
fn fix_d_sibling_turnover_preserves_original_grace_start_dual_sequences() {
    let th = Thresholds::default();
    let working = agent_row("working");
    let io = io_sample("fp-grace", &[]);
    let grace_leaf = || {
        leaf(
            5010,
            100,
            "/usr/local/bin/ar-route",
            &["ar-route", "web-review"],
            1_000,
        )
    };
    let sib_leaf = |pid: u32| leaf(pid, 200, "/usr/bin/sleep", &["sleep"], 100);

    // Sequence A: sibling exits at t=600s -> grace started at 0 stays Some(0),
    // silent at 1140s, fires at 1200s (grace 1200s expired & 600s idle since turnover).
    let mut cur_a: Option<TrackedTurn> = None;
    for sec in (0..=1140u64).step_by(60) {
        let ms = sec * 1000;
        let leaves = if sec < 600 {
            vec![grace_leaf(), sib_leaf(6000)]
        } else {
            vec![grace_leaf()]
        };
        let ps = proc_sample(ms, leaves);
        let (next, inc) = step(
            cur_a.as_ref(),
            Some(&working),
            true,
            Some(&ps),
            Some(&io),
            ms,
            &th,
        );
        assert!(inc.is_none(), "seq A must stay silent at {sec}s");
        assert_eq!(next.leaf_procs[0].grace_started_at_ms, Some(0));
        cur_a = Some(next);
    }
    let ps_a_end = proc_sample(1_200_000, vec![grace_leaf()]);
    let (_, inc_a) = step(
        cur_a.as_ref(),
        Some(&working),
        true,
        Some(&ps_a_end),
        Some(&io),
        1_200_000,
        &th,
    );
    assert_eq!(
        inc_a.expect("seq A must fire at 1200s").kind,
        IncidentKind::ZeroCpuDeadlock
    );

    // Sequence B: sibling exits at t=900s -> at 1200s grace expired but only 300s idle (< 600s),
    // remains silent through 1440s and fires at 1500s (900s + 600s).
    let mut cur_b: Option<TrackedTurn> = None;
    for sec in (0..=1440u64).step_by(60) {
        let ms = sec * 1000;
        let leaves = if sec < 900 {
            vec![grace_leaf(), sib_leaf(6001)]
        } else {
            vec![grace_leaf()]
        };
        let ps = proc_sample(ms, leaves);
        let (next, inc) = step(
            cur_b.as_ref(),
            Some(&working),
            true,
            Some(&ps),
            Some(&io),
            ms,
            &th,
        );
        assert!(inc.is_none(), "seq B must stay silent at {sec}s");
        assert_eq!(next.leaf_procs[0].grace_started_at_ms, Some(0));
        cur_b = Some(next);
    }
    let ps_b_end = proc_sample(1_500_000, vec![grace_leaf()]);
    let (_, inc_b) = step(
        cur_b.as_ref(),
        Some(&working),
        true,
        Some(&ps_b_end),
        Some(&io),
        1_500_000,
        &th,
    );
    assert_eq!(
        inc_b.expect("seq B must fire at 1500s").kind,
        IncidentKind::ZeroCpuDeadlock
    );
}
