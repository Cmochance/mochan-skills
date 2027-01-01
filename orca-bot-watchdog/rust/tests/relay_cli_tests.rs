//! Core integration tests (t01..t13) for `orca-bot-relay`: dual-channel auto routing,
//! Home/closed/cross-relay gates, write-ahead `PendingRelayOp`, replay boundaries, and purge paths.

mod common;

use common::relay::{FailNthWrite, MockTransport, T0, base_dispatch, chat_row, env_at, setup_dirs};
use common::{CALLER_ID, CHAT_1, CHAT_2};
use orca_bot_watchdog::orca_cli::SendCallResult;
use orca_bot_watchdog::relay_ops::{
    ChatTarget, GcReq, ResolveOutcome, ResolvePendingReq, TerminalReq, run_complete, run_dispatch,
    run_dispatch_with_writer, run_gc, run_pause, run_resolve_pending,
};
use orca_bot_watchdog::relay_store::{RelaySnapshot, read_relay_snapshot_readonly};
use orca_bot_watchdog::relay_transport::{AutoCallResult, AutoRunRow};
use std::fs;
use std::sync::Mutex;

#[test]
fn t01_chat_auto_first_hop_automation_new_and_same_bot_reuse_agent_send() {
    let (home, sd, bots) = setup_dirs("rc-t01");
    let tr = MockTransport::default();
    tr.push_auto_ok("auto-1", "run-1", "dispatched", CHAT_1);

    let mut req1 = base_dispatch("CHX-217", "developer");
    req1.agent = Some("codex".to_string());
    let out1 = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req1, &tr).unwrap();
    assert_eq!(out1.json["channel"], "automation_new");
    assert_eq!(out1.json["hopSeq"], 1);
    assert_eq!(out1.json["chatSessionId"], CHAT_1);
    assert_eq!(out1.json["launchHintsApplied"], true);
    assert_eq!(out1.json["chainInstanceId"].as_str().unwrap().len(), 16);
    assert_eq!(tr.removed.lock().unwrap().as_slice(), &["auto-1"]);

    tr.set_chats(
        "developer",
        false,
        vec![chat_row(
            CHAT_1,
            false,
            false,
            Some("settled"),
            Some(T0 + 1000),
        )],
    );
    let mut req2 = base_dispatch("CHX-217", "developer");
    req2.issue = None;
    req2.root_session = None;
    req2.agent = Some("codex".to_string());
    let out2 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 5000),
        &req2,
        &tr,
    )
    .unwrap();
    assert_eq!(out2.json["channel"], "agent_send");
    assert_eq!(out2.json["hopSeq"], 2);
    assert_eq!(out2.json["launchHintsApplied"], false);
    assert_eq!(tr.sends.lock().unwrap().len(), 1);

    let RelaySnapshot::Authoritative { records, .. } = read_relay_snapshot_readonly(&sd) else {
        panic!("expected authoritative snapshot");
    };
    assert_eq!(records[0].hops.len(), 2);
    assert_eq!(records[0].hops[1].baseline_turn_at_ms, Some(T0 + 1000));
    assert_eq!(
        records[0].hops[1].baseline_turn_state.as_deref(),
        Some("settled")
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t02_automation_runs_skip_dispatched_straight_to_completed() {
    let (home, sd, bots) = setup_dirs("rc-t02");
    let tr = MockTransport::default();
    tr.push_auto_ok("auto-fast", "run-fast", "completed", CHAT_1);
    let req = base_dispatch("CHX-217", "plan-verifier");
    let out = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr).unwrap();
    assert_eq!(out.json["chatSessionId"], CHAT_1);
    assert_eq!(out.json["status"], "active");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t03_cross_role_handoff_pause_resume_and_terminal_immutability() {
    let (home, sd, bots) = setup_dirs("rc-t03");
    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let out1 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("CHX-217", "developer"),
        &tr,
    )
    .unwrap();
    let inst = out1.json["chainInstanceId"].as_str().unwrap().to_string();

    let pause_req = TerminalReq {
        relay_id: "CHX-217".to_string(),
        subject: Some("need decision".to_string()),
        reason: Some("blocked_on_owner".to_string()),
        body: Some("please choose".to_string()),
        silent: false,
        from_chat: None,
        expected_hop: Some(1),
        expected_inst: Some(inst.clone()),
        dry_run: false,
    };
    let p_out = run_pause(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 2000),
        &pause_req,
        &tr,
    )
    .unwrap();
    assert_eq!(p_out.json["status"], "paused_needs_human");

    tr.push_auto_ok("a2", "r2", "dispatched", CHAT_2);
    let mut req2 = base_dispatch("CHX-217", "reviewer");
    req2.issue = None;
    req2.root_session = None;
    let out2 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 4000),
        &req2,
        &tr,
    )
    .unwrap();
    assert_eq!(out2.json["hopSeq"], 2);
    assert_eq!(out2.json["status"], "active");

    let RelaySnapshot::Authoritative { records, .. } = read_relay_snapshot_readonly(&sd) else {
        panic!("expected snapshot");
    };
    assert!(records[0].hops[0].handed_off_at_ms.is_some());

    let comp_req = TerminalReq {
        relay_id: "CHX-217".to_string(),
        subject: None,
        reason: Some("done".to_string()),
        body: None,
        silent: true,
        from_chat: None,
        expected_hop: Some(2),
        expected_inst: Some(inst),
        dry_run: false,
    };
    run_complete(
        &env_at(&home, &sd, &bots, Some(CHAT_2), T0 + 6000),
        &comp_req,
        &tr,
    )
    .unwrap();
    let err = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 8000),
        &req2,
        &tr,
    )
    .unwrap_err();
    assert_eq!((err.exit_code, err.code), (4, "relay_terminal_immutable"));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t04_target_chat_closed_rejected_exit_2() {
    let (home, sd, bots) = setup_dirs("rc-t04");
    let tr = MockTransport::default();
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, false, true, None, None)],
    );
    let mut req = base_dispatch("CHX-217", "developer");
    req.chat = ChatTarget::Existing(CHAT_1.to_string());
    let err = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr).unwrap_err();
    assert_eq!((err.exit_code, err.code), (2, "target_chat_closed"));
    assert!(tr.sends.lock().unwrap().is_empty());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t05_target_chat_home_rejected_exit_2_explicit_and_cached() {
    let (home, sd, bots) = setup_dirs("rc-t05");
    let tr = MockTransport::default();
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, true, false, None, None)],
    );
    let mut req = base_dispatch("CHX-217", "developer");
    req.chat = ChatTarget::Existing(CHAT_1.to_string());
    let err = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr).unwrap_err();
    assert_eq!((err.exit_code, err.code), (2, "target_chat_is_home"));
    assert!(tr.sends.lock().unwrap().is_empty());

    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_2);
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("CHX-217-b", "developer"),
        &tr,
    )
    .unwrap();
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_2, true, false, None, None)],
    );
    let mut req2 = base_dispatch("CHX-217-b", "developer");
    req2.issue = None;
    req2.root_session = None;
    let err2 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1000),
        &req2,
        &tr,
    )
    .unwrap_err();
    assert_eq!((err2.exit_code, err2.code), (2, "target_chat_is_home"));
    assert!(tr.sends.lock().unwrap().is_empty());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t06_target_chat_active_in_other_relay_rejected_exit_2() {
    let (home, sd, bots) = setup_dirs("rc-t06");
    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("CHX-1", "developer"),
        &tr,
    )
    .unwrap();

    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, false, false, None, None)],
    );
    let mut req_other = base_dispatch("CHX-2", "developer");
    req_other.chat = ChatTarget::Existing(CHAT_1.to_string());
    let err = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1000),
        &req_other,
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (err.exit_code, err.code),
        (2, "target_chat_active_in_other_relay")
    );
    assert!(tr.sends.lock().unwrap().is_empty());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t07_agent_send_write_fail_after_deliver_blocks_blind_retry() {
    let (home, sd, bots) = setup_dirs("rc-t07");
    let tr = MockTransport::default();
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(
            CHAT_1,
            false,
            false,
            Some("settled"),
            Some(T0 - 500),
        )],
    );
    let mut req = base_dispatch("CHX-217", "developer");
    req.chat = ChatTarget::Existing(CHAT_1.to_string());

    let writer = FailNthWrite(2, Mutex::new(0));
    let err1 = run_dispatch_with_writer(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &req,
        &tr,
        &writer,
    )
    .unwrap_err();
    assert_eq!(err1.exit_code, 3);
    assert_eq!(
        err1.extra
            .get("deliveredChatSessionId")
            .and_then(|v| v.as_str()),
        Some(CHAT_1)
    );
    assert_eq!(tr.sends.lock().unwrap().len(), 1);

    let err2 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1000),
        &req,
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (err2.exit_code, err2.code),
        (4, "pending_delivery_unconfirmed")
    );
    assert_eq!(tr.sends.lock().unwrap().len(), 1, "must never blind resend");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t08_ambiguous_with_request_id_replays_original_baseline_and_target() {
    let (home, sd, bots) = setup_dirs("rc-t08");
    let tr = MockTransport::default();
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(
            CHAT_1,
            false,
            false,
            Some("open"),
            Some(T0 - 1000),
        )],
    );
    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "runtime_timeout".to_string(),
            summary: "timeout".to_string(),
            server_request_id: Some("srv-req-42".to_string()),
        });
    let mut req = base_dispatch("CHX-217", "developer");
    req.chat = ChatTarget::Existing(CHAT_1.to_string());
    let err1 =
        run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr).unwrap_err();
    assert_eq!(
        (err1.exit_code, err1.code),
        (4, "pending_delivery_unconfirmed")
    );

    tr.set_chats(
        "developer",
        false,
        vec![chat_row(
            CHAT_1,
            false,
            false,
            Some("settled"),
            Some(T0 + 9999),
        )],
    );
    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Delivered {
            receipt_id: Some("srv-req-42".to_string()),
        });
    let out = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 2000),
        &req,
        &tr,
    )
    .unwrap();
    assert_eq!(out.json["hopSeq"], 1);
    let sends = tr.sends.lock().unwrap().clone();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[1].2.as_deref(), Some("srv-req-42"));

    let RelaySnapshot::Authoritative { records, .. } = read_relay_snapshot_readonly(&sd) else {
        panic!("expected snapshot");
    };
    assert_eq!(records[0].hops[0].send_started_at_ms, T0);
    assert_eq!(records[0].hops[0].baseline_turn_at_ms, Some(T0 - 1000));
    assert_eq!(
        records[0].hops[0].baseline_turn_state.as_deref(),
        Some("open")
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t09_replay_rejected_preserves_pending_and_blocks_blind_resend() {
    let (home, sd, bots) = setup_dirs("rc-t09");
    let tr = MockTransport::default();
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, false, false, None, None)],
    );
    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "runtime_timeout".to_string(),
            summary: "to".to_string(),
            server_request_id: Some("srv-req-99".to_string()),
        });
    let mut req = base_dispatch("CHX-217", "developer");
    req.chat = ChatTarget::Existing(CHAT_1.to_string());
    assert_eq!(
        run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr)
            .unwrap_err()
            .exit_code,
        4
    );

    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::CompatibilityFallback {
            code: "invalid_argument".to_string(),
            summary: "retry_not_replayable".to_string(),
        });
    let err2 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1000),
        &req,
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (err2.exit_code, err2.code),
        (4, "pending_delivery_unconfirmed")
    );
    assert_eq!(
        err2.extra.get("replayable").and_then(|v| v.as_bool()),
        Some(false)
    );

    let err3 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 2000),
        &req,
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (err3.exit_code, err3.code),
        (4, "pending_delivery_unconfirmed")
    );
    assert_eq!(tr.sends.lock().unwrap().len(), 2);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t10_pending_op_conflict_on_target_or_body_change() {
    let (home, sd, bots) = setup_dirs("rc-t10");
    let tr = MockTransport::default();
    tr.set_chats(
        "developer",
        false,
        vec![
            chat_row(CHAT_1, false, false, None, None),
            chat_row(CHAT_2, false, false, None, None),
        ],
    );
    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "runtime_timeout".to_string(),
            summary: "to".to_string(),
            server_request_id: Some("req-1".to_string()),
        });
    let mut req = base_dispatch("CHX-217", "developer");
    req.chat = ChatTarget::Existing(CHAT_1.to_string());
    assert_eq!(
        run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr)
            .unwrap_err()
            .exit_code,
        4
    );

    let mut req_diff_chat = req.clone();
    req_diff_chat.chat = ChatTarget::Existing(CHAT_2.to_string());
    let e1 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1000),
        &req_diff_chat,
        &tr,
    )
    .unwrap_err();
    assert_eq!((e1.exit_code, e1.code), (4, "pending_op_conflict"));

    let mut req_diff_body = req.clone();
    req_diff_body.body = "modified body".to_string();
    let e2 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 2000),
        &req_diff_body,
        &tr,
    )
    .unwrap_err();
    assert_eq!((e2.exit_code, e2.code), (4, "pending_op_conflict"));
    assert_eq!(tr.sends.lock().unwrap().len(), 1);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t11_first_call_compat_fallback_aborts_without_locked_downgrade() {
    let (home, sd, bots) = setup_dirs("rc-t11");
    let tr = MockTransport::default();
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, false, false, None, None)],
    );
    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::CompatibilityFallback {
            code: "invalid_argument".to_string(),
            summary: "bad_arg".to_string(),
        });
    let mut req = base_dispatch("CHX-217", "developer");
    req.chat = ChatTarget::Existing(CHAT_1.to_string());
    let err = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr).unwrap_err();
    assert_eq!(err.exit_code, 4);
    assert_eq!(tr.sends.lock().unwrap().len(), 1);
    assert!(!sd.join("relays/CHX-217.json").exists());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t12_first_hop_initializing_purged_on_reject_dispatch_failed_resolve_and_gc() {
    let (home, sd, bots) = setup_dirs("rc-t12");
    let tr = MockTransport::default();

    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("a-rej".to_string()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Rejected {
            code: Some("err".into()),
            summary: "no".into(),
        });
    tr.remove_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(true));
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
            &base_dispatch("R-A", "developer"),
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );
    assert!(!sd.join("relays/R-A.json").exists());
    assert!(sd.join("locks/R-A.lock").exists());

    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("a-df".to_string()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("r-df".to_string()));
    tr.runs_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(vec![AutoRunRow {
            id: "r-df".to_string(),
            status: "dispatch_failed".to_string(),
            chat_session_id: None,
        }]));
    tr.remove_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(true));
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
            &base_dispatch("R-B", "developer"),
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );
    assert!(!sd.join("relays/R-B.json").exists());

    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("a-amb".to_string()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ambiguous {
            code: "timeout".into(),
            summary: "to".into(),
        });
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
            &base_dispatch("R-C", "developer"),
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );
    assert!(sd.join("relays/R-C.json").exists());
    let mut other = base_dispatch("R-C", "reviewer");
    other.body = "different".to_string();
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 500),
            &other,
            &tr
        )
        .unwrap_err()
        .code,
        "pending_op_conflict"
    );
    tr.remove_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(true));
    run_resolve_pending(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1000),
        &ResolvePendingReq {
            relay_id: "R-C".to_string(),
            outcome: ResolveOutcome::NotDelivered,
            chat: None,
            reason: Some("verified absent".to_string()),
        },
        &tr,
    )
    .unwrap();
    assert!(!sd.join("relays/R-C.json").exists());

    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("a-gc".to_string()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ambiguous {
            code: "timeout".into(),
            summary: "to".into(),
        });
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
            &base_dispatch("R-D", "developer"),
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );
    tr.runs_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(vec![]));
    tr.remove_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(true));
    run_gc(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 2000),
        &GcReq { dry_run: false },
        &tr,
    )
    .unwrap();
    assert!(!sd.join("relays/R-D.json").exists());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t13_pending_op_blocks_complete_silent_and_pause_silent() {
    let (home, sd, bots) = setup_dirs("rc-t13");
    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let out1 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("CHX-217", "developer"),
        &tr,
    )
    .unwrap();
    let inst = out1.json["chainInstanceId"].as_str().unwrap().to_string();

    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, false, false, None, None)],
    );
    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "timeout".into(),
            summary: "to".into(),
            server_request_id: None,
        });
    let mut req2 = base_dispatch("CHX-217", "developer");
    req2.issue = None;
    req2.root_session = None;
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1000),
            &req2,
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );

    let silent_req = TerminalReq {
        relay_id: "CHX-217".to_string(),
        subject: None,
        reason: None,
        body: None,
        silent: true,
        from_chat: None,
        expected_hop: Some(1),
        expected_inst: Some(inst),
        dry_run: false,
    };
    let ec = run_complete(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 2000),
        &silent_req,
        &tr,
    )
    .unwrap_err();
    assert_eq!((ec.exit_code, ec.code), (4, "pending_op_unresolved"));
    let ep = run_pause(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 2000),
        &silent_req,
        &tr,
    )
    .unwrap_err();
    assert_eq!((ep.exit_code, ep.code), (4, "pending_op_unresolved"));

    let RelaySnapshot::Authoritative { records, .. } = read_relay_snapshot_readonly(&sd) else {
        panic!("expected snapshot");
    };
    assert!(records[0].pending_op.is_some());
    let _ = fs::remove_dir_all(&home);
}
