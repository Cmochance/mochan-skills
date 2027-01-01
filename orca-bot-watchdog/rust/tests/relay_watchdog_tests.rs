//! Core watchdog + relay integration tests (w01..w09): queued vs picked-up separation,
//! independent `relay_pickup:` lifecycle, conflict isolation, and open-turn sealing.

mod common;

use common::relay::{
    INST_1, INST_2, NoopLaunchctl, make_active_relay, open_row, relay_prompt, settled_row,
    write_relay,
};
use common::{
    CALLER_ID, CHAT_1, CHAT_2, MockInspector, MockObserver, MockOrca, TURN_AT, add_bot, make_agent,
    temp_home,
};
use orca_bot_watchdog::config::WatchdogConfig;
use orca_bot_watchdog::engine::{run_doctor, run_tick};
use orca_bot_watchdog::fs_guard::now_ms;
use orca_bot_watchdog::model::{
    BotChatRow, BotChatsResult, DeliveryRecord, OpenBotRequest, OpenRequestsSnapshot,
};
use orca_bot_watchdog::orca_cli::SendCallResult;
use orca_bot_watchdog::relay_model::{RelayStatus, relay_hop_key, relay_pickup_key};
use orca_bot_watchdog::state_store::load_state_readonly;
use std::fs;

#[test]
fn w01_queued_busy_chat_old_turn_running_and_failure_ignored_for_new_hop() {
    let home = temp_home("rw-w01");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let t_old = TURN_AT;
    let t_disp = t_old + 10_000;
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            2,
            "developer",
            CHAT_1,
            t_disp - 500,
            t_disp,
            Some(t_old),
            Some("open"),
        ),
    );

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let ws = home
        .join(".orca/bots/mochan-atlas-developer")
        .to_string_lossy()
        .to_string();
    *orca.agents.lock().unwrap() = vec![make_agent(CHAT_1, &ws, "working", t_disp + 1000)];
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![open_row(CHAT_1, t_old, None)],
            truncated: false,
        }),
    );
    let (insp, obs) = (MockInspector::default(), MockObserver);
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, t_disp + 5_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );

    orca.agents.lock().unwrap().clear();
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(CHAT_1, t_old, "failure", None)],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, t_disp + 10_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );
    let st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    let hk = relay_hop_key("R1", INST_1, 2);
    assert!(st.relay_hop_watches[&hk].observed_turn_at_ms.is_none());
    assert!(!st.alerted_request_ids.contains_key(&hk));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w02_pickup_confirmed_by_header_or_gt_baseline_alerts_once_and_binds_observed_turn() {
    let home = temp_home("rw-w02");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let t_old = TURN_AT;
    let t_disp = t_old + 10_000;
    let t_new = t_disp + 2_000;
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            2,
            "developer",
            CHAT_1,
            t_disp - 500,
            t_disp,
            Some(t_old),
            Some("settled"),
        ),
    );

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(CHAT_1, t_new, "failure", None)],
            truncated: false,
        }),
    );
    let r1 = run_tick(&cfg, &orca, &insp, &obs, t_new + 5_000, false, false).unwrap();
    assert_eq!((r1.alerts_triggered, r1.alerts_delivered), (1, 1));

    let t_bypass = t_new + 60_000;
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(CHAT_1, t_bypass, "failure", None)],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, t_bypass + 5_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w03_stale_or_foreign_relay_header_never_falls_back_to_timestamp() {
    let home = temp_home("rw-w03");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let t_disp = TURN_AT;
    let t_new = t_disp + 5_000;
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            2,
            "developer",
            CHAT_1,
            t_disp - 500,
            t_disp,
            Some(t_disp - 10_000),
            Some("settled"),
        ),
    );

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(
                CHAT_1,
                t_new,
                "failure",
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
        t_new + 10_000,
        false,
        false,
    )
    .unwrap();
    assert_eq!(r.alerts_triggered, 0);
    let st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(
        st.relay_hop_watches[&relay_hop_key("R1", INST_1, 2)]
            .observed_turn_at_ms
            .is_none()
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w04_pickup_unconfirmed_idle_180s_and_max_900s_from_dispatched_at_no_last_turn() {
    let home = temp_home("rw-w04");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let t_disp = TURN_AT;
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            1,
            "developer",
            CHAT_1,
            t_disp - 500,
            t_disp,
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
            chats: vec![BotChatRow {
                id: CHAT_1.to_string(),
                home: false,
                closed: false,
                last_asked: None,
                last_turn: None,
            }],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, t_disp + 10_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );
    let r2 = run_tick(
        &cfg,
        &orca,
        &insp,
        &obs,
        t_disp + 10_000 + 180_000,
        false,
        false,
    )
    .unwrap();
    assert_eq!((r2.alerts_triggered, r2.alerts_delivered), (1, 1));
    let pk_ekey = format!(
        "{}:relay_pickup_unconfirmed",
        relay_pickup_key("R1", INST_1, 1)
    );
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .deliveries
            .contains_key(&pk_ekey)
    );

    write_relay(
        &cfg,
        &make_active_relay(
            "R2",
            INST_1,
            1,
            "developer",
            CHAT_2,
            t_disp - 500,
            t_disp,
            None,
            None,
        ),
    );
    let ws = home
        .join(".orca/bots/mochan-atlas-developer")
        .to_string_lossy()
        .to_string();
    *orca.agents.lock().unwrap() = vec![make_agent(CHAT_2, &ws, "working", t_disp + 900_000)];
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![BotChatRow {
                id: CHAT_2.to_string(),
                home: false,
                closed: false,
                last_asked: None,
                last_turn: None,
            }],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, t_disp + 900_000, false, true)
            .unwrap()
            .alerts_triggered,
        1
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w05_pickup_unconfirmed_inflight_recovers_then_seals_on_actual_pickup() {
    let home = temp_home("rw-w05");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let t_disp = TURN_AT;
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            1,
            "developer",
            CHAT_1,
            t_disp - 500,
            t_disp,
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
            chats: vec![BotChatRow {
                id: CHAT_1.to_string(),
                home: false,
                closed: false,
                last_asked: None,
                last_turn: None,
            }],
            truncated: false,
        }),
    );
    for _ in 0..2 {
        orca.orch_res
            .lock()
            .unwrap()
            .push_back(SendCallResult::Ambiguous {
                code: "timeout".into(),
                summary: "to".into(),
                server_request_id: None,
            });
    }
    run_tick(&cfg, &orca, &insp, &obs, t_disp + 900_000, false, false).unwrap();
    let pk_ekey = format!(
        "{}:relay_pickup_unconfirmed",
        relay_pickup_key("R1", INST_1, 1)
    );
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .deliveries[&pk_ekey]
            .is_inflight()
    );

    run_tick(&cfg, &orca, &insp, &obs, t_disp + 960_000, false, false).unwrap();
    assert_eq!(orca.orch_sends.lock().unwrap().len(), 2);

    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![open_row(
                CHAT_1,
                t_disp + 970_000,
                Some(relay_prompt("R1", INST_1, 1, "developer")),
            )],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, t_disp + 980_000, false, false).unwrap();
    assert_eq!(orca.orch_sends.lock().unwrap().len(), 2);
    assert!(matches!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .deliveries
            .get(&pk_ekey),
        Some(DeliveryRecord::DeliveryUncertain { .. })
    ));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w06_automation_new_turn_between_send_started_and_dispatched_recognized() {
    let home = temp_home("rw-w06");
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
            TURN_AT + 1000,
            TURN_AT + 2500,
            None,
            None,
        ),
    );
    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(CHAT_1, TURN_AT + 1500, "failure", None)],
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
    assert_eq!((r.alerts_triggered, r.alerts_delivered), (1, 1));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w07_multi_relay_same_chat_conflict_isolated_and_doctor_exit_4() {
    let home = temp_home("rw-w07");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let now = now_ms();
    write_relay(
        &cfg,
        &make_active_relay(
            "R-A",
            INST_1,
            1,
            "developer",
            CHAT_1,
            now,
            now + 100,
            None,
            None,
        ),
    );
    write_relay(
        &cfg,
        &make_active_relay(
            "R-B",
            INST_2,
            1,
            "developer",
            CHAT_1,
            now,
            now + 100,
            None,
            None,
        ),
    );

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(CHAT_1, now + 200, "failure", None)],
            truncated: false,
        }),
    );
    let r = run_tick(
        &cfg,
        &orca,
        &MockInspector::default(),
        &MockObserver,
        now + 10_000,
        false,
        false,
    )
    .unwrap();
    assert_eq!(r.alerts_triggered, 0);
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d.starts_with("relay_chat_conflict:"))
    );
    let doc = run_doctor(&cfg, &NoopLaunchctl).unwrap();
    assert!(!doc.ok);
    assert!(doc.checks.iter().any(|c| c.name == "relay_state" && !c.ok));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w08_ordinary_open_req_inflight_invalidated_when_relay_hands_off() {
    let home = temp_home("rw-w08");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);

    *orca.open_requests.lock().unwrap() =
        OpenRequestsSnapshot::Authoritative(vec![OpenBotRequest {
            sequence: 1,
            caller_session_id: CALLER_ID.to_string(),
            message_id: "msg-old".to_string(),
            target_chat_id: CHAT_1.to_string(),
            created_at_ms: TURN_AT - 1000,
        }]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(CHAT_1, TURN_AT, "failure", None)],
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
    assert_eq!(orca.orch_sends.lock().unwrap().len(), 1);

    let mut done_rel = make_active_relay(
        "R1",
        INST_1,
        1,
        "developer",
        CHAT_1,
        TURN_AT,
        TURN_AT + 100,
        None,
        None,
    );
    done_rel.status = RelayStatus::Completed;
    done_rel.updated_at_ms = TURN_AT + 6_000;
    done_rel.hops[0].handed_off_at_ms = Some(TURN_AT + 6_000);
    write_relay(&cfg, &done_rel);

    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 15_000, false, false).unwrap();
    assert_eq!(
        orca.orch_sends.lock().unwrap().len(),
        1,
        "handed-off relay must seal ordinary InFlight"
    );
    let ekey = format!("{CHAT_1}:{TURN_AT}:turn_failed");
    assert!(matches!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .deliveries
            .get(&ekey),
        Some(DeliveryRecord::DeliveryUncertain { .. })
    ));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w09_open_turn_inflight_missing_last_asked_sealed_on_hop_change_or_complete() {
    let home = temp_home("rw-w09");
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
            chats: vec![open_row(CHAT_1, TURN_AT, None)],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 10_000, false, false).unwrap();
    orca.orch_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "timeout".into(),
            summary: "to".into(),
            server_request_id: None,
        });
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 70_000, false, false).unwrap();
    assert_eq!(orca.orch_sends.lock().unwrap().len(), 1);

    let mut done_rel = make_active_relay(
        "R1",
        INST_1,
        1,
        "developer",
        CHAT_1,
        TURN_AT - 1000,
        TURN_AT - 500,
        None,
        None,
    );
    done_rel.status = RelayStatus::Completed;
    done_rel.updated_at_ms = TURN_AT + 80_000;
    write_relay(&cfg, &done_rel);

    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 130_000, false, false).unwrap();
    assert_eq!(orca.orch_sends.lock().unwrap().len(), 1);
    let ekey = format!("{CHAT_1}:{TURN_AT}:session_dropped");
    assert!(matches!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .deliveries
            .get(&ekey),
        Some(DeliveryRecord::DeliveryUncertain { .. })
    ));
    let _ = fs::remove_dir_all(&home);
}
