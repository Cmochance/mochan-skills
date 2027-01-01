//! Edge watchdog + relay integration tests (w13..w22): ambiguous sealing dedup,
//! exact 0700/0600 permissions, dual-domain GC, launchd passthrough, hot upgrade, and status/doctor.

mod common;

use common::relay::{
    CHAT_3, INST_1, INST_2, NoopLaunchctl, make_active_relay, open_row, relay_prompt, settled_row,
    write_relay,
};
use common::{
    CALLER_ID, CHAT_1, CHAT_2, MockInspector, MockObserver, MockOrca, TURN_AT, add_bot, temp_home,
};
use orca_bot_watchdog::config::{WatchdogConfig, load_effective_config, parse_cli_args};
use orca_bot_watchdog::engine::{build_status, run_doctor, run_tick};
use orca_bot_watchdog::fs_guard::{VerifiedDir, now_ms, write_private_atomic};
use orca_bot_watchdog::hash::deterministic_uuid_v4;
use orca_bot_watchdog::launchd::{LaunchdConfig, launchd_install};
use orca_bot_watchdog::model::{
    BotChatRow, BotChatsResult, BotLastTurn, DeliveryChannel, DeliveryRecord, FrozenAlertPayload,
    OpenRequestsSnapshot, WatchdogState, classify_leaf_command,
};
use orca_bot_watchdog::orca_cli::{CliCallError, SendCallResult};
use orca_bot_watchdog::relay_model::{
    PendingOpKind, PendingOpStage, PendingRelayOp, RelayStatus, relay_hop_key, relay_pickup_key,
};
use orca_bot_watchdog::relay_store::{RelaySnapshot, read_relay_snapshot_readonly};
use orca_bot_watchdog::state_store::{load_state_readonly, save_state_atomic};
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn w13_open_alert_ever_ambiguous_seals_and_records_source_key_blocking_turn_failed() {
    let home = temp_home("rw-w13");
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
    let r3 = run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 130_000, false, false).unwrap();
    assert_eq!(r3.alerts_triggered, 0);
    assert_eq!(orca.orch_sends.lock().unwrap().len(), 1);
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .alerted_request_ids
            .contains_key(&relay_hop_key("R1", INST_1, 1))
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w14_open_alert_never_sent_seals_without_consuming_hop_quota() {
    let home = temp_home("rw-w14");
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
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 10_000, false, false).unwrap();

    let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
    let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    let hk = relay_hop_key("R1", INST_1, 1);
    let open_ekey = format!("{CHAT_1}:{TURN_AT}:session_dropped");
    st.deliveries.insert(
        open_ekey,
        DeliveryRecord::InFlight {
            channel: DeliveryChannel::OrchestrationSend,
            request_id: Some(deterministic_uuid_v4("orca-bot-watchdog", "k")),
            attempts: 1,
            ever_ambiguous: false,
            frozen: FrozenAlertPayload {
                recipient: format!("orca_session_id:{CALLER_ID}"),
                subject: "s".into(),
                body: "b".into(),
            },
            source_key: Some(hk),
            updated_at_ms: TURN_AT + 20_000,
        },
    );
    save_state_atomic(&dir, &st).unwrap();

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
    let r = run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 80_000, false, false).unwrap();
    assert_eq!((r.alerts_triggered, r.alerts_delivered), (1, 1));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w15_clear_purge_rebuild_new_chain_instance_id_alerts_freshly() {
    let home = temp_home("rw-w15");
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
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 5_000, false, false)
            .unwrap()
            .alerts_delivered,
        1
    );

    let t2 = TURN_AT + 60_000;
    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_2,
            1,
            "developer",
            CHAT_2,
            t2 - 1000,
            t2 - 500,
            None,
            None,
        ),
    );
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(
                CHAT_2,
                t2,
                "failure",
                Some(relay_prompt("R1", INST_2, 1, "developer")),
            )],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, t2 + 5_000, false, false)
            .unwrap()
            .alerts_delivered,
        1
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w16_had_err_preserves_previous_last_relay_stamp() {
    let home = temp_home("rw-w16");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT, false, false).unwrap();
    let stamp1 = load_state_readonly(&cfg.state_dir)
        .unwrap()
        .unwrap()
        .last_relay_stamp;
    assert!(stamp1.is_some());

    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            1,
            "developer",
            CHAT_1,
            TURN_AT,
            TURN_AT + 100,
            None,
            None,
        ),
    );
    orca.set_chats(
        "developer",
        false,
        Err(CliCallError {
            code: "timeout".into(),
            summary: "to".into(),
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 60_000, false, false).unwrap();
    assert_eq!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .last_relay_stamp,
        stamp1
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w17_exact_0700_0600_mode_enforcement_0500_0700_0644_symlink_readonly() {
    let home = temp_home("rw-w17");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    fs::create_dir_all(cfg.relay_state_dir.join("relays")).unwrap();
    fs::set_permissions(&cfg.relay_state_dir, fs::Permissions::from_mode(0o500)).unwrap();

    assert!(matches!(
        read_relay_snapshot_readonly(&cfg.relay_state_dir),
        RelaySnapshot::Unavailable("relay_dir_insecure_mode")
    ));
    assert_eq!(
        fs::metadata(&cfg.relay_state_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o500,
        "must not fchmod 0500 dir"
    );
    assert!(!cfg.relay_state_dir.join("locks").exists());
    assert!(!run_doctor(&cfg, &NoopLaunchctl).unwrap().ok);

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let r = run_tick(
        &cfg,
        &orca,
        &MockInspector::default(),
        &MockObserver,
        TURN_AT,
        false,
        false,
    )
    .unwrap();
    assert!(
        r.ok && r
            .diagnostics
            .iter()
            .any(|d| d == "relay_state_unavailable:relay_dir_insecure_mode")
    );
    assert_eq!(
        fs::metadata(&cfg.relay_state_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o500
    );

    fs::set_permissions(&cfg.relay_state_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(
        cfg.relay_state_dir.join("relays"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let rec = make_active_relay(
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
    let f = cfg.relay_state_dir.join("relays/R1.json");
    fs::write(&f, serde_json::to_vec(&rec).unwrap()).unwrap();
    for bad_mode in [0o700u32, 0o644u32] {
        fs::set_permissions(&f, fs::Permissions::from_mode(bad_mode)).unwrap();
        assert!(matches!(
            read_relay_snapshot_readonly(&cfg.relay_state_dir),
            RelaySnapshot::Unavailable("insecure_file_permissions")
        ));
    }
    let ext = home.join("ext.json");
    fs::write(&ext, serde_json::to_vec(&rec).unwrap()).unwrap();
    fs::set_permissions(&ext, fs::Permissions::from_mode(0o600)).unwrap();
    fs::remove_file(&f).unwrap();
    std::os::unix::fs::symlink(&ext, &f).unwrap();
    assert!(matches!(
        read_relay_snapshot_readonly(&cfg.relay_state_dir),
        RelaySnapshot::Unavailable("symlink_leaf")
    ));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w18_dual_domain_gc_preserves_relay_keys_under_unavailable_capacity_flood() {
    let home = temp_home("rw-w18");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
    let mut st = WatchdogState::new();
    let rk1 = relay_hop_key("R1", INST_1, 1);
    let pk1 = relay_pickup_key("R1", INST_1, 1);
    st.alerted_request_ids.insert(rk1.clone(), 1);
    st.alerted_request_ids.insert(pk1.clone(), 2);
    for i in 0..215u64 {
        st.alerted_request_ids
            .insert(format!("msg-ord-{i}"), TURN_AT + i);
    }
    save_state_atomic(&dir, &st).unwrap();

    let rdir = VerifiedDir::ensure_private_dir(&cfg.relay_state_dir.join("relays")).unwrap();
    write_private_atomic(&rdir, "BAD.json", b"{bad").unwrap();
    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![]);
    run_tick(
        &cfg,
        &orca,
        &MockInspector::default(),
        &MockObserver,
        TURN_AT + 10_000,
        false,
        true,
    )
    .unwrap();

    let after = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(after.alerted_request_ids.contains_key(&rk1));
    assert!(after.alerted_request_ids.contains_key(&pk1));
    let ord_count = after
        .alerted_request_ids
        .keys()
        .filter(|k| k.starts_with("msg-ord-"))
        .count();
    assert!(ord_count <= 200);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w19_config_relay_state_dir_home_bound_keeps_legacy_state_dir_and_launchd_passthrough() {
    let home = temp_home("rw-w19");
    let outside = home
        .parent()
        .unwrap()
        .join(format!("obw-out-w19-{}", std::process::id()));
    let _ = fs::create_dir_all(&outside);

    let bad_cli = parse_cli_args(&[
        "run".into(),
        "--relay-state-dir".into(),
        outside.to_string_lossy().into(),
    ])
    .unwrap();
    assert!(load_effective_config(&bad_cli, &home).is_err());

    let legacy_cli = parse_cli_args(&[
        "run".into(),
        "--state-dir".into(),
        outside.to_string_lossy().into(),
    ])
    .unwrap();
    assert!(load_effective_config(&legacy_cli, &home).is_ok());

    let custom_relay = home.join(".cache/custom-relay");
    let lcli = parse_cli_args(&[
        "launchd".into(),
        "install".into(),
        "--relay-state-dir".into(),
        custom_relay.to_string_lossy().into(),
        "--dry-run".into(),
        "--json".into(),
    ])
    .unwrap();
    let cfg = load_effective_config(&lcli, &home).unwrap();
    let resp = launchd_install(&LaunchdConfig::from_watchdog(&cfg), true, &NoopLaunchctl);
    let xml = resp.plist_xml.as_deref().unwrap();
    assert!(xml.contains("<string>--relay-state-dir</string>"));
    assert!(xml.contains(&custom_relay.to_string_lossy().to_string()));
    let _ = fs::remove_dir_all(&outside);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w20_completed_relays_restore_stage1_idle_unchanged_and_v1_hot_upgrade() {
    let home = temp_home("rw-w20");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);

    let legacy_v1 = r#"{"schema_version":1,"last_full_reconcile_at_ms":1000,"pending_reconcile":false,"last_seen_agent_updated_at":{},"tracked_turns":{},"deliveries":{}}"#;
    let parsed: WatchdogState = serde_json::from_str(legacy_v1).unwrap();
    assert!(parsed.last_relay_stamp.is_none() && parsed.relay_hop_watches.is_empty());

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);

    write_relay(
        &cfg,
        &make_active_relay(
            "R1",
            INST_1,
            1,
            "developer",
            CHAT_1,
            TURN_AT,
            TURN_AT + 100,
            None,
            None,
        ),
    );
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 1000, false, false).unwrap();
    let r_awake = run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 61_000, false, false).unwrap();
    assert!(
        r_awake.skipped.is_none(),
        "active relay must prevent Stage 1 short-circuit"
    );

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
    done_rel.updated_at_ms = TURN_AT + 62_000;
    write_relay(&cfg, &done_rel);
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 120_000, false, false).unwrap();
    let _ = orca.take_calls();
    let r_idle = run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 180_000, false, false).unwrap();
    assert_eq!(r_idle.skipped.as_deref(), Some("idle_unchanged"));
    assert!(orca.take_calls().is_empty());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w21_relay_home_chat_target_rejected_and_settled_without_reply_waits_threshold() {
    let home = temp_home("rw-w21");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    write_relay(
        &cfg,
        &make_active_relay(
            "R-HOME",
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
            chats: vec![BotChatRow {
                id: CHAT_1.to_string(),
                home: true,
                closed: false,
                last_asked: Some(relay_prompt("R-HOME", INST_1, 1, "developer")),
                last_turn: Some(BotLastTurn {
                    state: "settled".into(),
                    at: Some(TURN_AT),
                    outcome: Some("failure".into()),
                }),
            }],
            truncated: false,
        }),
    );
    let r_home = run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 5_000, false, false).unwrap();
    assert_eq!(r_home.alerts_triggered, 0);
    assert!(
        r_home
            .diagnostics
            .iter()
            .any(|d| d.starts_with("relay_target_is_home:"))
    );

    write_relay(
        &cfg,
        &make_active_relay(
            "R-OK",
            INST_1,
            1,
            "developer",
            CHAT_3,
            TURN_AT - 1000,
            TURN_AT - 500,
            None,
            None,
        ),
    );
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_row(
                CHAT_3,
                TURN_AT,
                "success",
                Some(relay_prompt("R-OK", INST_1, 1, "developer")),
            )],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 60_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 125_000, false, false)
            .unwrap()
            .alerts_delivered,
        1
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, TURN_AT + 185_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn w22_status_doctor_and_known_tool_rule_for_orca_bot_relay() {
    let home = temp_home("rw-w22");
    let cfg = WatchdogConfig::default_for_home(&home);
    let now = now_ms();
    let mut rec = make_active_relay(
        "R1",
        INST_1,
        1,
        "developer",
        CHAT_1,
        now,
        now + 100,
        None,
        None,
    );
    rec.pending_op = Some(PendingRelayOp {
        op_kind: PendingOpKind::DispatchAgentSend,
        stage: PendingOpStage::ExternalInFlight,
        expected_hop_seq: 2,
        from_role: "developer".into(),
        from_chat_id: Some(CHAT_1.into()),
        to_bot: Some("reviewer".into()),
        target_chat_id: Some(CHAT_2.into()),
        subject: "s".into(),
        terminal_reason: None,
        envelope_sha256: "a".repeat(64),
        baseline_turn_at_ms: None,
        baseline_turn_state: None,
        started_at_ms: now + 200,
        server_request_id: None,
        automation_id: None,
        automation_run_id: None,
    });
    write_relay(&cfg, &rec);

    let st = build_status(&cfg).unwrap();
    assert!(st.relay_state_healthy);
    assert_eq!(st.active_relays, 1);
    assert_eq!(st.pending_relays, 1);

    let doc = run_doctor(&cfg, &NoopLaunchctl).unwrap();
    assert!(doc.checks.iter().any(|c| c.name == "relay_state" && c.ok));

    let (sum, _, _) = classify_leaf_command(
        "/Users/x/.local/bin/orca-bot-relay",
        &["orca-bot-relay".into(), "dispatch".into()],
    );
    assert_eq!(sum, "orca-bot-relay dispatch");
    let _ = fs::remove_dir_all(&home);
}
