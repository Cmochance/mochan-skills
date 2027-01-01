//! Fault-domain isolation integration tests (w10..w12): dual-source availability
//! decoupling and corrupt relay state preserving unrelated ordinary sessions.

mod common;

use common::relay::{INST_1, make_active_relay, relay_prompt, settled_row, write_relay};
use common::{
    CALLER_ID, CHAT_1, MockInspector, MockObserver, MockOrca, TURN_AT, add_bot, handoff, temp_home,
};
use orca_bot_watchdog::config::WatchdogConfig;
use orca_bot_watchdog::engine::run_tick;
use orca_bot_watchdog::fs_guard::{VerifiedDir, write_private_atomic};
use orca_bot_watchdog::model::{BotChatsResult, OpenBotRequest, OpenRequestsSnapshot};
use orca_bot_watchdog::orca_cli::SendCallResult;
use orca_bot_watchdog::state_store::load_state_readonly;
use std::fs;

#[test]
fn w10_relay_works_independently_when_open_reqs_unavailable() {
    let home = temp_home("rw-w10");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            1,
            "developer",
            CHAT_1,
            TURN_AT - 1000,
            TURN_AT - 500,
            None,
            None,
        ),
    );

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Unavailable;
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(
                CHAT_1,
                TURN_AT,
                "success",
                Some(relay_prompt("R1", INST_1, 1, "developer")),
            )],
            truncated: false,
        }),
    );
    let r = run_tick(
        &cfg,
        &orca,
        &MockInspector::default(),
        &MockObserver,
        TURN_AT + 130_000,
        false,
        false,
    )
    .unwrap();
    assert_eq!((r.alerts_triggered, r.alerts_delivered), (1, 1));
    assert!(
        orca.orch_sends.lock().unwrap()[0]
            .2
            .contains("settled_without_reply")
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w11_corrupt_relay_json_preserves_unrelated_ordinary_session_alerting() {
    let home = temp_home("rw-w11");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let root = VerifiedDir::ensure_private_dir(&cfg.relay_state_dir).unwrap();
    let rdir = root.open_or_create_private_child("relays").unwrap();
    write_private_atomic(&rdir, "BROKEN.json", b"{corrupt").unwrap();

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    *orca.open_requests.lock().unwrap() =
        OpenRequestsSnapshot::Authoritative(vec![OpenBotRequest {
            sequence: 1,
            caller_session_id: CALLER_ID.to_string(),
            message_id: "msg-ord".to_string(),
            target_chat_id: CHAT_1.to_string(),
            created_at_ms: TURN_AT - 1000,
        }]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(
                CHAT_1,
                TURN_AT,
                "failure",
                Some(handoff(CALLER_ID, "handoff")),
            )],
            truncated: false,
        }),
    );
    let r = run_tick(
        &cfg,
        &orca,
        &MockInspector::default(),
        &MockObserver,
        TURN_AT + 10_000,
        false,
        false,
    )
    .unwrap();
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d.starts_with("relay_state_unavailable:"))
    );
    assert_eq!((r.alerts_triggered, r.alerts_delivered), (1, 1));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w12_corrupt_relay_json_pauses_chat_with_relay_evidence_without_sealing() {
    let home = temp_home("rw-w12");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            1,
            "developer",
            CHAT_1,
            TURN_AT - 1000,
            TURN_AT - 500,
            None,
            None,
        ),
    );

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(
                CHAT_1,
                TURN_AT,
                "failure",
                Some(relay_prompt("R1", INST_1, 1, "developer")),
            )],
            truncated: false,
        }),
    );
    orca.orch_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "timeout".into(),
            summary: "to".into(),
            server_request_id: None,
        });
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 5_000, false, false).unwrap();

    let rdir = VerifiedDir::ensure_private_dir(&cfg.relay_state_dir.join("relays")).unwrap();
    write_private_atomic(&rdir, "R1.json", b"{bad").unwrap();
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 65_000, false, false).unwrap();
    assert_eq!(orca.orch_sends.lock().unwrap().len(), 1);
    let ekey = format!("{CHAT_1}:{TURN_AT}:turn_failed");
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .deliveries[&ekey]
            .is_inflight()
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_f5_closed_relay_confirms_after_2_ticks_resets_on_reopen_and_stops_polling() {
    let home = temp_home("rw-r2-f5-closed");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            1,
            "developer",
            CHAT_1,
            TURN_AT - 1000,
            TURN_AT - 500,
            None,
            None,
        ),
    );

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);
    let ws = home
        .join(".orca/bots/mochan-atlas-developer")
        .to_string_lossy()
        .to_string();
    *orca.agents.lock().unwrap() = vec![common::make_agent(CHAT_1, &ws, "working", TURN_AT + 1000)];
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![common::relay::open_row(
                CHAT_1,
                TURN_AT,
                Some(relay_prompt("R1", INST_1, 1, "developer")),
            )],
            truncated: false,
        }),
    );
    // Warm up & bind observed_turn_at_ms = Some(TURN_AT).
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 5_000, false, false).unwrap();

    // Closed tick 1 -> no alert yet.
    orca.agents.lock().unwrap().clear();
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: Vec::new(),
            truncated: false,
        }),
    );
    let mut closed_chat = common::relay::open_row(
        CHAT_1,
        TURN_AT,
        Some(relay_prompt("R1", INST_1, 1, "developer")),
    );
    closed_chat.closed = true;
    orca.set_chats(
        "developer",
        true,
        Ok(BotChatsResult {
            chats: vec![closed_chat.clone()],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 65_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );

    // Reopen before tick 2 -> resets closed_or_missing_ticks to 0.
    *orca.agents.lock().unwrap() = vec![common::make_agent(
        CHAT_1,
        &ws,
        "working",
        TURN_AT + 125_000,
    )];
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![common::relay::open_row(
                CHAT_1,
                TURN_AT,
                Some(relay_prompt("R1", INST_1, 1, "developer")),
            )],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 125_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );

    // Now closed for 2 consecutive ticks -> tick 1 silent, tick 2 delivers 1 SessionDropped.
    orca.agents.lock().unwrap().clear();
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: Vec::new(),
            truncated: false,
        }),
    );
    orca.set_chats(
        "developer",
        true,
        Ok(BotChatsResult {
            chats: vec![closed_chat],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 185_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );
    let r2 = run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 245_000, false, false).unwrap();
    assert_eq!((r2.alerts_triggered, r2.alerts_delivered), (1, 1));
    assert!(
        orca.orch_sends.lock().unwrap()[0]
            .2
            .contains("session_dropped")
    );

    // SettledWatch must be inactive immediately after delivery, and next tick makes 0 bot_chats calls.
    let st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    let ekey = format!("{CHAT_1}:{TURN_AT}:session_dropped");
    assert!(
        st.settled_watches
            .get(&ekey)
            .is_none_or(|w| !w.active_condition)
    );
    orca.take_calls();
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 305_000, false, false).unwrap();
    assert!(
        orca.take_calls()
            .iter()
            .all(|c| !c.starts_with("bot_chats"))
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_f5_closed_relay_failed_turn_emits_turn_failed_once() {
    let home = temp_home("rw-r2-f5-fail");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            1,
            "developer",
            CHAT_1,
            TURN_AT - 1000,
            TURN_AT - 500,
            None,
            None,
        ),
    );

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);
    let ws = home
        .join(".orca/bots/mochan-atlas-developer")
        .to_string_lossy()
        .to_string();
    *orca.agents.lock().unwrap() = vec![common::make_agent(CHAT_1, &ws, "working", TURN_AT + 1000)];
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![common::relay::open_row(
                CHAT_1,
                TURN_AT,
                Some(relay_prompt("R1", INST_1, 1, "developer")),
            )],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 5_000, false, false).unwrap();

    orca.agents.lock().unwrap().clear();
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: Vec::new(),
            truncated: false,
        }),
    );
    let mut closed_fail = settled_row(
        CHAT_1,
        TURN_AT,
        "failure",
        Some(relay_prompt("R1", INST_1, 1, "developer")),
    );
    closed_fail.closed = true;
    orca.set_chats(
        "developer",
        true,
        Ok(BotChatsResult {
            chats: vec![closed_fail],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 65_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );
    let r2 = run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 125_000, false, false).unwrap();
    assert_eq!((r2.alerts_triggered, r2.alerts_delivered), (1, 1));
    assert!(orca.orch_sends.lock().unwrap()[0].2.contains("turn_failed"));

    orca.take_calls();
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 185_000, false, false).unwrap();
    assert!(
        orca.take_calls()
            .iter()
            .all(|c| !c.starts_with("bot_chats"))
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_f5_inflight_open_session_dropped_taken_over_on_close_without_second_alert() {
    let home = temp_home("rw-r2-f5-takeover");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            1,
            "developer",
            CHAT_1,
            TURN_AT - 1000,
            TURN_AT - 500,
            None,
            None,
        ),
    );

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![common::relay::open_row(
                CHAT_1,
                TURN_AT,
                Some(relay_prompt("R1", INST_1, 1, "developer")),
            )],
            truncated: false,
        }),
    );
    // Open turn missing from agent_list for 2 ticks -> triggers SessionDropped with Ambiguous (in-flight).
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 5_000, false, false).unwrap();
    orca.orch_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "runtime_timeout".into(),
            summary: "to".into(),
            server_request_id: None,
        });
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 65_000, false, false).unwrap();
    assert_eq!(orca.orch_sends.lock().unwrap().len(), 1);
    let first_req_id = orca.orch_sends.lock().unwrap()[0].3.clone();

    // Next tick: chat closes with outcome="failure" -> MUST take over existing session_dropped key and replay SAME req_id!
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: Vec::new(),
            truncated: false,
        }),
    );
    let mut closed_fail = settled_row(
        CHAT_1,
        TURN_AT,
        "failure",
        Some(relay_prompt("R1", INST_1, 1, "developer")),
    );
    closed_fail.closed = true;
    orca.set_chats(
        "developer",
        true,
        Ok(BotChatsResult {
            chats: vec![closed_fail],
            truncated: false,
        }),
    );
    let r = run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 125_000, false, false).unwrap();
    assert_eq!((r.alerts_triggered, r.alerts_delivered), (0, 1));
    let sends = orca.orch_sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[1].3, first_req_id);
    assert!(sends[1].2.contains("session_dropped"));
    drop(sends);

    let st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    let ekey = format!("{CHAT_1}:{TURN_AT}:session_dropped");
    assert!(
        st.settled_watches
            .get(&ekey)
            .is_none_or(|w| !w.active_condition)
    );
    orca.take_calls();
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 185_000, false, false).unwrap();
    assert!(
        orca.take_calls()
            .iter()
            .all(|c| !c.starts_with("bot_chats"))
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_f5_missing_chat_counts_despite_other_bot_err_and_no_phase_b_storm() {
    let home = temp_home("rw-r2-f5-missing");
    add_bot(&home, "mochan-atlas-developer", "developer");
    add_bot(&home, "mochan-atlas-reviewer", "reviewer");
    let cfg = WatchdogConfig::default_for_home(&home);
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            1,
            "developer",
            CHAT_1,
            TURN_AT - 1000,
            TURN_AT - 500,
            None,
            None,
        ),
    );

    let orca = MockOrca::default();
    orca.set_bots(&["developer", "reviewer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);
    let ws = home
        .join(".orca/bots/mochan-atlas-developer")
        .to_string_lossy()
        .to_string();
    *orca.agents.lock().unwrap() = vec![common::make_agent(CHAT_1, &ws, "working", TURN_AT + 1000)];
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![common::relay::open_row(
                CHAT_1,
                TURN_AT,
                Some(relay_prompt("R1", INST_1, 1, "developer")),
            )],
            truncated: false,
        }),
    );
    orca.set_chats(
        "reviewer",
        false,
        Ok(BotChatsResult {
            chats: Vec::new(),
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 5_000, false, false).unwrap();

    // CHAT_1 disappears completely from developer default & --all, while reviewer fails (batch.had_err == true).
    orca.agents.lock().unwrap().clear();
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: Vec::new(),
            truncated: false,
        }),
    );
    orca.set_chats(
        "developer",
        true,
        Ok(BotChatsResult {
            chats: Vec::new(),
            truncated: false,
        }),
    );
    orca.set_chats(
        "reviewer",
        false,
        Err(orca_bot_watchdog::orca_cli::CliCallError {
            code: "runtime_timeout".into(),
            summary: "reviewer err".into(),
            truncated: false,
        }),
    );
    orca.take_calls();
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 65_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );
    // Reviewer must NOT receive Phase B --all backfill for a non-open_req relay chat!
    assert!(
        !orca
            .take_calls()
            .iter()
            .any(|c| c == "bot_chats:reviewer:all")
    );

    let r2 = run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 125_000, false, false).unwrap();
    assert_eq!((r2.alerts_triggered, r2.alerts_delivered), (1, 1));
    assert!(
        orca.orch_sends.lock().unwrap()[0]
            .2
            .contains("session_dropped")
    );
    let _ = fs::remove_dir_all(&home);
}
