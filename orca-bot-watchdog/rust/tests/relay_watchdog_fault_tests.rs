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
