//! Additional R2 watchdog adversarial tests: disappearance in-flight takeover (F5),
//! `NotDispatched` rollback & disk persistence (F4), and observed-turn binding isolation.

mod common;

use common::relay::{INST_1, make_active_relay, open_row, relay_prompt, settled_row, write_relay};
use common::{
    CHAT_1, MockInspector, MockObserver, MockOrca, TURN_AT, add_bot, make_agent, temp_home,
};
use orca_bot_watchdog::config::WatchdogConfig;
use orca_bot_watchdog::engine::run_tick;
use orca_bot_watchdog::fs_guard::VerifiedDir;
use orca_bot_watchdog::model::{BotChatsResult, DeliveryRecord};
use orca_bot_watchdog::orca_cli::SendCallResult;
use orca_bot_watchdog::state_store::{load_state_readonly, save_state_atomic};
use std::fs;

#[test]
fn r2_f5_inflight_open_session_dropped_taken_over_on_disappear_without_sealing() {
    let home = temp_home("rw-r2-f5-disappear-tk");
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
            chats: vec![open_row(
                CHAT_1,
                TURN_AT,
                Some(relay_prompt("R1", INST_1, 1, "developer")),
            )],
            truncated: false,
        }),
    );
    // Open turn missing from agent_list for 2 ticks -> Ambiguous in-flight SessionDropped.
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

    // Next tick: CHAT_1 vanishes completely from default AND --all -> MUST take over in-flight key and replay!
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
    let r = run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 125_000, false, false).unwrap();
    assert_eq!((r.alerts_triggered, r.alerts_delivered), (0, 1));
    let sends = orca.orch_sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[1].3, first_req_id);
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
fn r2_f4_watchdog_not_dispatched_rolls_back_and_persists_disk_state() {
    let home = temp_home("rw-r2-f4-wd");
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

    // 1) OrchestrationSend NotDispatched removes delivery on disk and leaves alerted_request_ids empty.
    orca.orch_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::NotDispatched {
            code: "runtime_unavailable".into(),
            summary: "spawn failed".into(),
        });
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 5_000, false, false).unwrap();
    let ekey = format!("{CHAT_1}:{TURN_AT}:turn_failed");
    let st1 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(!st1.deliveries.contains_key(&ekey));
    assert!(st1.alerted_request_ids.is_empty());

    // 2) CompatibilityFallback -> AgentSend NotDispatched also rolls back on disk.
    orca.orch_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::CompatibilityFallback {
            code: "method_not_found".into(),
            summary: "compat".into(),
        });
    orca.agent_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::NotDispatched {
            code: "runtime_unavailable".into(),
            summary: "spawn failed".into(),
        });
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 65_000, false, false).unwrap();
    let st2 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(!st2.deliveries.contains_key(&ekey));
    assert!(st2.alerted_request_ids.is_empty());

    // 3) Replay NotDispatched restores original attempts=1 & ever_ambiguous=false on disk!
    orca.orch_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "runtime_timeout".into(),
            summary: "to".into(),
            server_request_id: None,
        });
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 125_000, false, false).unwrap();
    let mut st3 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    if let Some(DeliveryRecord::InFlight { ever_ambiguous, .. }) = st3.deliveries.get_mut(&ekey) {
        *ever_ambiguous = false;
    }
    let sdir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
    save_state_atomic(&sdir, &st3).unwrap();

    orca.orch_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::NotDispatched {
            code: "runtime_timeout".into(),
            summary: "before spawn".into(),
        });
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 185_000, false, false).unwrap();
    let st4 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    match st4.deliveries.get(&ekey) {
        Some(DeliveryRecord::InFlight {
            attempts,
            ever_ambiguous,
            ..
        }) => {
            assert_eq!(*attempts, 1);
            assert!(!*ever_ambiguous);
        }
        other => panic!("expected rolled-back InFlight, got {other:?}"),
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_observed_turn_binding_rejects_unmatched_side_failure_turn() {
    let home = temp_home("rw-r2-obs-bind");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let t_new = TURN_AT;
    let t_other = TURN_AT + 50_000;
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            1,
            "developer",
            CHAT_1,
            t_new - 1000,
            t_new - 500,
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
    *orca.agents.lock().unwrap() = vec![make_agent(CHAT_1, &ws, "working", t_new + 1000)];
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![open_row(
                CHAT_1,
                t_new,
                Some(relay_prompt("R1", INST_1, 1, "developer")),
            )],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, t_new + 5_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );

    orca.agents.lock().unwrap().clear();
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(CHAT_1, t_other, "failure", None)],
            truncated: false,
        }),
    );
    let r = run_tick(&cfg, &orca, &insp, &obs, t_other + 5_000, false, false).unwrap();
    assert_eq!(r.alerts_triggered, 0);
    assert!(orca.orch_sends.lock().unwrap().is_empty());
    let _ = fs::remove_dir_all(&home);
}
