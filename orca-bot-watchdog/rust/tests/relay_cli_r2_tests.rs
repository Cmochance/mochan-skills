//! R2 adversarial tests for `orca-bot-relay`: F2 (atomic target locks, strict directory scans,
//! paused-pending conflict, `resolve-pending` / `gc` target checks) and strengthened T20.

mod common;

use common::relay::{
    CHAT_3, INST_1, MockTransport, T0, base_dispatch, chat_row, env_at, setup_dirs,
};
use common::{CALLER_ID, CHAT_1, CHAT_2};
use orca_bot_watchdog::fs_guard::VerifiedDir;
use orca_bot_watchdog::model::{AgentListResult, BotChatsResult};
use orca_bot_watchdog::orca_cli::{AgentSendReq, CliCallError, SendCallResult};
use orca_bot_watchdog::relay_model::{
    PendingOpKind, PendingOpStage, PendingRelayOp, RELAY_SCHEMA_VERSION, RelayRecord, RelayStatus,
};
use orca_bot_watchdog::relay_ops::{
    ChatTarget, GcReq, ResolveOutcome, ResolvePendingReq, TerminalReq, run_dispatch, run_gc,
    run_pause, run_resolve_pending,
};
use orca_bot_watchdog::relay_store::{AutomationCleanupMarker, CleanupStage, RelayStore};
use orca_bot_watchdog::relay_transport::{
    AutoCallResult, AutoCreateReq, AutoRunRow, RelayOrcaTransport,
};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

struct TimedBarrier {
    target: usize,
    state: Mutex<usize>,
    cv: Condvar,
}

impl TimedBarrier {
    fn new(target: usize) -> Self {
        Self {
            target,
            state: Mutex::new(0),
            cv: Condvar::new(),
        }
    }

    fn wait(&self) {
        let mut count = self.state.lock().unwrap();
        *count += 1;
        if *count >= self.target {
            self.cv.notify_all();
            return;
        }
        let dl = Instant::now() + Duration::from_secs(3);
        while *count < self.target {
            let rem = dl.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "TimedBarrier timed out");
            let (g, res) = self.cv.wait_timeout(count, rem).unwrap();
            count = g;
            assert!(
                !res.timed_out() || *count >= self.target,
                "TimedBarrier timeout"
            );
        }
    }
}

struct BarrierTransport {
    inner: MockTransport,
    chats_bar: Option<Arc<TimedBarrier>>,
    send_bar: Option<Arc<TimedBarrier>>,
}

impl RelayOrcaTransport for BarrierTransport {
    fn create_disabled_automation(
        &self,
        r: &AutoCreateReq<'_>,
        d: Instant,
    ) -> AutoCallResult<String> {
        self.inner.create_disabled_automation(r, d)
    }
    fn run_automation(&self, id: &str, d: Instant) -> AutoCallResult<String> {
        self.inner.run_automation(id, d)
    }
    fn list_automation_runs(&self, id: &str, d: Instant) -> AutoCallResult<Vec<AutoRunRow>> {
        self.inner.list_automation_runs(id, d)
    }
    fn remove_automation(&self, id: &str, d: Instant) -> AutoCallResult<bool> {
        self.inner.remove_automation(id, d)
    }
    fn list_bot_chats(&self, b: &str, a: bool, d: Instant) -> Result<BotChatsResult, CliCallError> {
        let res = self.inner.list_bot_chats(b, a, d);
        if let Some(ref bar) = self.chats_bar {
            bar.wait();
        }
        res
    }
    fn list_agents(&self, d: Instant) -> Result<AgentListResult, CliCallError> {
        self.inner.list_agents(d)
    }
    fn send_agent_message(&self, r: &AgentSendReq<'_>, d: Instant) -> SendCallResult {
        if let Some(ref bar) = self.send_bar {
            bar.wait();
        }
        self.inner.send_agent_message(r, d)
    }
}

fn silent_term(relay_id: &str, exp_hop: Option<u32>, exp_inst: Option<&str>) -> TerminalReq {
    TerminalReq {
        relay_id: relay_id.to_string(),
        subject: None,
        reason: Some("r".to_string()),
        body: None,
        silent: true,
        from_chat: None,
        expected_hop: exp_hop,
        expected_inst: exp_inst.map(str::to_string),
        dry_run: false,
    }
}

#[test]
fn r2_f2_barrier_concurrent_same_chat_allows_one_and_distinct_chats_parallel() {
    let (home, sd, bots) = setup_dirs("r2-f2-race");
    let tr = Arc::new(BarrierTransport {
        inner: MockTransport::default(),
        chats_bar: Some(Arc::new(TimedBarrier::new(2))),
        send_bar: None,
    });
    tr.inner.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, false, false, Some("settled"), Some(T0))],
    );
    let mut handles = Vec::new();
    for rid in ["R1", "R2"] {
        let (h, s, b, t) = (home.clone(), sd.clone(), bots.clone(), Arc::clone(&tr));
        handles.push(std::thread::spawn(move || {
            let mut req = base_dispatch(rid, "developer");
            req.chat = ChatTarget::Existing(CHAT_1.to_string());
            run_dispatch(
                &env_at(&h, &s, &b, Some(CALLER_ID), T0 + 100),
                &req,
                t.as_ref(),
            )
        }));
    }
    let res: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let ok_n = res.iter().filter(|r| r.is_ok()).count();
    let errs: Vec<_> = res.iter().filter_map(|r| r.as_ref().err()).collect();
    assert_eq!(ok_n, 1);
    assert_eq!(errs.len(), 1);
    assert_eq!(
        (errs[0].exit_code, errs[0].code),
        (2, "target_chat_active_in_other_relay")
    );
    assert_eq!(tr.inner.sends.lock().unwrap().len(), 1);

    // Distinct target chats proceed concurrently without blocking each other.
    let tr_par = Arc::new(BarrierTransport {
        inner: MockTransport::default(),
        chats_bar: None,
        send_bar: Some(Arc::new(TimedBarrier::new(2))),
    });
    tr_par.inner.set_chats(
        "developer",
        false,
        vec![
            chat_row(CHAT_2, false, false, Some("settled"), Some(T0)),
            chat_row(CHAT_3, false, false, Some("settled"), Some(T0)),
        ],
    );
    let mut par_handles = Vec::new();
    for (rid, cid) in [("R3", CHAT_2), ("R4", CHAT_3)] {
        let (h, s, b, t) = (home.clone(), sd.clone(), bots.clone(), Arc::clone(&tr_par));
        par_handles.push(std::thread::spawn(move || {
            let mut req = base_dispatch(rid, "developer");
            req.chat = ChatTarget::Existing(cid.to_string());
            run_dispatch(
                &env_at(&h, &s, &b, Some(CALLER_ID), T0 + 200),
                &req,
                t.as_ref(),
            )
        }));
    }
    for h in par_handles {
        assert!(h.join().unwrap().is_ok());
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_f2_strict_list_fail_closed_on_corrupt_record_write_and_gc() {
    let (home, sd, bots) = setup_dirs("r2-f2-strict");
    let store = RelayStore::open_writable(&sd, &home).unwrap();
    let bad_path = sd.join("relays/CORRUPT.json");
    fs::write(&bad_path, b"{broken").unwrap();
    fs::set_permissions(&bad_path, fs::Permissions::from_mode(0o600)).unwrap();

    let tr = MockTransport::default();
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, false, false, Some("settled"), Some(T0))],
    );
    let mut req = base_dispatch("R1", "developer");
    req.chat = ChatTarget::Existing(CHAT_1.to_string());
    let err = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr).unwrap_err();
    assert_eq!(err.exit_code, 3);
    assert_eq!(tr.sends.lock().unwrap().len(), 0);

    // GC reconciliation also refuses to commit when strict relay listing fails.
    let mut init_rec = RelayRecord {
        schema_version: RELAY_SCHEMA_VERSION,
        relay_id: "R2".to_string(),
        chain_instance_id: INST_1.to_string(),
        issue: "CHX-217".to_string(),
        project: None,
        root_coordinator_session_id: CALLER_ID.to_string(),
        status: RelayStatus::Initializing,
        active_hop_seq: 0,
        active_bot: String::new(),
        active_chat_id: String::new(),
        active_dispatched_at_ms: 0,
        monitor_ttl_secs: 3600,
        bot_sessions: BTreeMap::new(),
        terminal_reason: None,
        pending_op: Some(PendingRelayOp {
            op_kind: PendingOpKind::DispatchAutomationNew,
            stage: PendingOpStage::ExternalInFlight,
            expected_hop_seq: 1,
            from_role: "coordinator".to_string(),
            from_chat_id: Some(CALLER_ID.to_string()),
            to_bot: Some("developer".to_string()),
            target_chat_id: None,
            subject: "s".to_string(),
            terminal_reason: None,
            envelope_sha256: "00".repeat(32),
            baseline_turn_at_ms: None,
            baseline_turn_state: None,
            started_at_ms: T0,
            server_request_id: None,
            automation_id: Some("auto-gc".to_string()),
            automation_run_id: Some("run-gc".to_string()),
        }),
        created_at_ms: T0,
        updated_at_ms: T0,
        hops: Vec::new(),
    };
    store.write_relay(&init_rec).unwrap();
    store
        .write_cleanup_marker(&AutomationCleanupMarker {
            automation_id: "auto-gc".to_string(),
            relay_id: "R2".to_string(),
            chain_instance_id: INST_1.to_string(),
            hop_seq: 1,
            stage: CleanupStage::RunOutcomeUnknown,
            run_id: Some("run-gc".to_string()),
            created_at_ms: T0,
        })
        .unwrap();
    tr.runs_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(vec![AutoRunRow {
            id: "run-gc".to_string(),
            status: "dispatched".to_string(),
            chat_session_id: Some(CHAT_1.to_string()),
        }]));
    let gc = run_gc(
        &env_at(&home, &sd, &bots, None, T0 + 100),
        &GcReq { dry_run: false },
        &tr,
    )
    .unwrap();
    assert_eq!(gc.json["markersCommitted"], 0);
    assert_eq!(gc.json["markersKept"], 1);
    init_rec.pending_op = None;
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_f2_paused_pending_agent_send_blocks_other_and_complete_notice_does_not() {
    let (home, sd, bots) = setup_dirs("r2-f2-paused");
    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R1", "developer"),
        &tr,
    )
    .unwrap();
    run_pause(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 100),
        &silent_term("R1", None, None),
        &tr,
    )
    .unwrap();

    tr.set_chats(
        "developer",
        false,
        vec![chat_row(
            CHAT_1,
            false,
            false,
            Some("settled"),
            Some(T0 + 50),
        )],
    );
    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "runtime_timeout".into(),
            summary: "to".into(),
            server_request_id: Some("srv-r1".into()),
        });
    let mut resume = base_dispatch("R1", "developer");
    resume.issue = None;
    resume.root_session = None;
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 200),
            &resume,
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );

    // R1 is PausedNeedsHuman with pending DispatchAgentSend -> R2 must be blocked from CHAT_1!
    let mut r2 = base_dispatch("R2", "developer");
    r2.chat = ChatTarget::Existing(CHAT_1.to_string());
    let err = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 300),
        &r2,
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (err.exit_code, err.code),
        (2, "target_chat_active_in_other_relay")
    );
    assert_eq!(tr.sends.lock().unwrap().len(), 1);

    // CompleteNotice pending_op targets root_session, not a bot chat, and never blocks CHAT_2.
    let store = RelayStore::open_writable(&sd, &home).unwrap();
    let mut r1 = store.read_relay("R1").unwrap().unwrap();
    r1.pending_op.as_mut().unwrap().op_kind = PendingOpKind::CompleteNotice;
    r1.pending_op.as_mut().unwrap().target_chat_id = Some(CHAT_2.to_string());
    store.write_relay(&r1).unwrap();
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_2, false, false, Some("settled"), Some(T0))],
    );
    let mut r3 = base_dispatch("R3", "developer");
    r3.chat = ChatTarget::Existing(CHAT_2.to_string());
    assert!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 400),
            &r3,
            &tr
        )
        .is_ok()
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_f2_recover_resolve_pending_and_gc_reject_other_active_chat() {
    let (home, sd, bots) = setup_dirs("r2-f2-paths");
    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R1", "developer"),
        &tr,
    )
    .unwrap();
    run_pause(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 100),
        &silent_term("R1", None, None),
        &tr,
    )
    .unwrap();

    // R1 starts pending DispatchAgentSend on CHAT_1 (ambiguous with srv-id) at T0+200.
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(
            CHAT_1,
            false,
            false,
            Some("settled"),
            Some(T0 + 50),
        )],
    );
    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "runtime_timeout".into(),
            summary: "to".into(),
            server_request_id: Some("srv-1".into()),
        });
    let mut r1_resume = base_dispatch("R1", "developer");
    r1_resume.issue = None;
    r1_resume.root_session = None;
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 200),
            &r1_resume,
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );

    // After R1 pending expires past TTL, R2 legitimately takes CHAT_1.
    let later = T0 + 25_000_000;
    let mut r2 = base_dispatch("R2", "developer");
    r2.chat = ChatTarget::Existing(CHAT_1.to_string());
    run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), later), &r2, &tr).unwrap();

    // 1) R1 recover_pending_dispatch must reject with exit 2 and zero extra send.
    let sends_before = tr.sends.lock().unwrap().len();
    let e_rec = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), later + 10),
        &r1_resume,
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (e_rec.exit_code, e_rec.code),
        (2, "target_chat_active_in_other_relay")
    );
    assert_eq!(tr.sends.lock().unwrap().len(), sends_before);

    // 2) R1 resolve-pending --outcome delivered checks closed/home AND cross-relay conflict.
    let e_res = run_resolve_pending(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), later + 20),
        &ResolvePendingReq {
            relay_id: "R1".into(),
            outcome: ResolveOutcome::Delivered,
            chat: None,
            reason: None,
        },
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (e_res.exit_code, e_res.code),
        (2, "target_chat_active_in_other_relay")
    );

    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, false, true, Some("settled"), Some(T0))],
    );
    let e_closed = run_resolve_pending(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), later + 30),
        &ResolvePendingReq {
            relay_id: "R1".into(),
            outcome: ResolveOutcome::Delivered,
            chat: None,
            reason: None,
        },
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (e_closed.exit_code, e_closed.code),
        (2, "target_chat_closed")
    );

    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, true, false, Some("settled"), Some(T0))],
    );
    let e_home = run_resolve_pending(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), later + 40),
        &ResolvePendingReq {
            relay_id: "R1".into(),
            outcome: ResolveOutcome::Delivered,
            chat: None,
            reason: None,
        },
        &tr,
    )
    .unwrap_err();
    assert_eq!((e_home.exit_code, e_home.code), (2, "target_chat_is_home"));

    // 3) DispatchAutomationNew resolve-pending uses select_target_run, rejects pending run, preserves receipt, checks conflict.
    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("a3".into()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("run-target".into()));
    tr.runs_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ambiguous {
            code: "runtime_timeout".into(),
            summary: "to".into(),
        });
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), later + 50),
            &base_dispatch("R3", "developer"),
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );
    // Pending run with chatSessionId must NOT be accepted!
    tr.runs_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(vec![AutoRunRow {
            id: "run-target".into(),
            status: "pending".into(),
            chat_session_id: Some(CHAT_3.into()),
        }]));
    let e_pend = run_resolve_pending(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), later + 60),
        &ResolvePendingReq {
            relay_id: "R3".into(),
            outcome: ResolveOutcome::Delivered,
            chat: None,
            reason: None,
        },
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (e_pend.exit_code, e_pend.code),
        (2, "missing_chat_for_delivered_automation")
    );

    // GC reconciling a3 hitting CHAT_1 (occupied by R2) must refuse to commit dual-Active.
    tr.runs_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(vec![AutoRunRow {
            id: "run-target".into(),
            status: "dispatched".into(),
            chat_session_id: Some(CHAT_1.into()),
        }]));
    let gc = run_gc(
        &env_at(&home, &sd, &bots, None, later + 70),
        &GcReq { dry_run: false },
        &tr,
    )
    .unwrap();
    assert_eq!(gc.json["markersCommitted"], 0);
    assert_eq!(gc.json["markersKept"], 1);

    // Resolving R3 with dispatched run on free CHAT_3 succeeds and keeps delivery_receipt_id.
    tr.runs_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(vec![
            AutoRunRow {
                id: "run-other".into(),
                status: "completed".into(),
                chat_session_id: Some(CHAT_2.into()),
            },
            AutoRunRow {
                id: "run-target".into(),
                status: "dispatched".into(),
                chat_session_id: Some(CHAT_3.into()),
            },
        ]));
    run_resolve_pending(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), later + 80),
        &ResolvePendingReq {
            relay_id: "R3".into(),
            outcome: ResolveOutcome::Delivered,
            chat: None,
            reason: None,
        },
        &tr,
    )
    .unwrap();
    let r3_rec = RelayStore::open_writable(&sd, &home)
        .unwrap()
        .read_relay("R3")
        .unwrap()
        .unwrap();
    assert_eq!(r3_rec.active_chat_id, CHAT_3);
    assert_eq!(
        r3_rec.hops[0].delivery_receipt_id.as_deref(),
        Some("run-target")
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t20_concurrent_gc_purge_vs_paused_resume_keeps_stable_lock() {
    let (home, sd, bots) = setup_dirs("rc-t20");
    let tr = Arc::new(MockTransport::default());
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("CHX-217", "developer"),
        tr.as_ref(),
    )
    .unwrap();
    run_pause(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 100),
        &silent_term("CHX-217", None, None),
        tr.as_ref(),
    )
    .unwrap();
    let lock_path = sd.join("locks/CHX-217.lock");
    let before_meta = fs::metadata(&lock_path).unwrap();
    let before_id = (before_meta.dev(), before_meta.ino());

    tr.set_chats(
        "developer",
        false,
        vec![chat_row(
            CHAT_1,
            false,
            false,
            Some("settled"),
            Some(T0 + 50),
        )],
    );
    let bar = Arc::new(TimedBarrier::new(2));
    let (h1, sd1, b1, tr1, bar1) = (
        home.clone(),
        sd.clone(),
        bots.clone(),
        Arc::clone(&tr),
        Arc::clone(&bar),
    );
    let t_gc = std::thread::spawn(move || {
        bar1.wait();
        run_gc(
            &env_at(&h1, &sd1, &b1, Some(CALLER_ID), T0 + 80 * 3_600_000),
            &GcReq { dry_run: false },
            tr1.as_ref(),
        )
    });
    let (h2, sd2, b2, tr2, bar2) = (
        home.clone(),
        sd.clone(),
        bots.clone(),
        Arc::clone(&tr),
        Arc::clone(&bar),
    );
    let t_res = std::thread::spawn(move || {
        bar2.wait();
        let mut req = base_dispatch("CHX-217", "developer");
        req.issue = None;
        req.root_session = None;
        run_dispatch(
            &env_at(&h2, &sd2, &b2, Some(CALLER_ID), T0 + 80 * 3_600_000 + 10),
            &req,
            tr2.as_ref(),
        )
    });
    let gc_res = t_gc.join().unwrap();
    let res_out = t_res.join().unwrap();
    assert!(gc_res.is_ok());
    if let Err(err) = res_out {
        assert_eq!(err.code, "missing_issue");
    } else {
        let rec = RelayStore::open_writable(&sd, &home)
            .unwrap()
            .read_relay("CHX-217")
            .unwrap()
            .unwrap();
        assert_eq!(rec.status, RelayStatus::Active);
        assert_eq!(rec.active_hop_seq, 2);
    }
    let after_meta = fs::metadata(&lock_path).unwrap();
    assert_eq!((after_meta.dev(), after_meta.ino()), before_id);
    let _ = VerifiedDir::open_existing_private(&sd).unwrap();
    let _ = fs::remove_dir_all(&home);
}
