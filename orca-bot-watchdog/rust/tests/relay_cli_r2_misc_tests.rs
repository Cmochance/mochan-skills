//! R2 adversarial tests for `orca-bot-relay`: F9 (`Automation not found`), D1 (text/hop/self-ref),
//! hop-0 `Initializing` re-entry, and cross-hop reuse fencing on `pause`/`dispatch`.

mod common;

use common::relay::{INST_1, MockTransport, T0, base_dispatch, chat_row, env_at, setup_dirs};
use common::{CALLER_ID, CHAT_1, CHAT_2};
use orca_bot_watchdog::orca_cli::OrcaCliRunner;
use orca_bot_watchdog::relay_cli::parse_relay_cli_args;
use orca_bot_watchdog::relay_model::{
    RelayChannel, RelayHop, RelayStatus, validate_single_line_text,
};
use orca_bot_watchdog::relay_ops::{
    ClearReq, GcReq, TerminalReq, run_clear, run_dispatch, run_gc, run_pause,
};
use orca_bot_watchdog::relay_store::{AutomationCleanupMarker, CleanupStage, RelayStore};
use orca_bot_watchdog::relay_transport::{AutoCallResult, AutoRunRow, RelayOrcaTransport};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn write_fake_orca(dir: &Path, name: &str, script: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
    p
}

fn body_term(
    relay_id: &str,
    body: &str,
    exp_hop: Option<u32>,
    exp_inst: Option<&str>,
) -> TerminalReq {
    TerminalReq {
        relay_id: relay_id.to_string(),
        subject: Some("subj".to_string()),
        reason: Some("r".to_string()),
        body: Some(body.to_string()),
        silent: false,
        from_chat: None,
        expected_hop: exp_hop,
        expected_inst: exp_inst.map(str::to_string),
        dry_run: false,
    }
}

#[test]
fn r2_f9_runtime_error_automation_not_found_removes_orphan_only() {
    let (home, sd, bots) = setup_dirs("r2-f9");
    let fake = write_fake_orca(
        &home,
        "orca-nf.sh",
        r#"echo '{"ok":false,"error":{"code":"runtime_error","message":"Automation not found."}}'; exit 1"#,
    );
    let runner = OrcaCliRunner {
        orca_bin: fake.to_string_lossy().to_string(),
        cmd_timeout_ms: 4_000,
    };
    assert_eq!(
        runner.remove_automation("auto-gone", Instant::now() + Duration::from_secs(5)),
        AutoCallResult::Ok(true)
    );

    let store = RelayStore::open_writable(&sd, &home).unwrap();
    store
        .write_cleanup_marker(&AutomationCleanupMarker {
            automation_id: "auto-orphan".into(),
            relay_id: "R-ORPHAN".into(),
            chain_instance_id: INST_1.into(),
            hop_seq: 1,
            stage: CleanupStage::RunOutcomeUnknown,
            run_id: None,
            created_at_ms: T0,
        })
        .unwrap();
    let gc = run_gc(
        &env_at(&home, &sd, &bots, None, T0 + 100),
        &GcReq { dry_run: false },
        &runner,
    )
    .unwrap();
    assert_eq!(gc.json["markersRemoved"], 1);
    assert!(!sd.join("automation_cleanup/auto-orphan.json").exists());

    let tr = MockTransport::default();
    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("auto-live".into()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ambiguous {
            code: "runtime_timeout".into(),
            summary: "to".into(),
        });
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
            &base_dispatch("R-LIVE", "developer"),
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );
    let gc2 = run_gc(
        &env_at(&home, &sd, &bots, None, T0 + 200),
        &GcReq { dry_run: false },
        &runner,
    )
    .unwrap();
    assert_eq!(gc2.json["markersKept"], 1);
    assert!(sd.join("automation_cleanup/auto-live.json").exists());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_d1_single_line_dash_reason_cleared_hop_seq_and_self_ref_root() {
    let (home, sd, bots) = setup_dirs("r2-d1");
    let padded = format!("{}abcdef", " ".repeat(196));
    assert!(validate_single_line_text(&padded, 200).is_err());

    let args: Vec<String> = [
        "pause",
        "--relay-id",
        "R1",
        "--silent",
        "--reason",
        "--waiting",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert!(parse_relay_cli_args(&args).is_ok());

    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R1", "developer"),
        &tr,
    )
    .unwrap();
    run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 100),
        &ClearReq {
            relay_id: "R1".into(),
            purge: false,
            force: false,
            reason: None,
            dry_run: false,
        },
        &tr,
    )
    .unwrap();
    let e_clr = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 200),
        &base_dispatch("R1", "developer"),
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (e_clr.exit_code, e_clr.code),
        (4, "relay_terminal_immutable")
    );

    let store = RelayStore::open_writable(&sd, &home).unwrap();
    let mut bad = store.read_relay("R1").unwrap().unwrap();
    bad.relay_id = "R-BAD-HOP".into();
    bad.status = RelayStatus::Active;
    bad.active_hop_seq = 0;
    store.write_relay(&bad).unwrap();
    assert_eq!(
        store.read_relay("R-BAD-HOP").unwrap_err(),
        "relay_invalid_hop_seq"
    );

    bad.relay_id = "R-CLR-0".into();
    bad.status = RelayStatus::Cleared;
    store.write_relay(&bad).unwrap();
    assert!(store.read_relay("R-CLR-0").unwrap().is_some());
    store.delete_relay_file("R-BAD-HOP").unwrap();

    let mut sr = store.read_relay("R1").unwrap().unwrap();
    sr.relay_id = "R-SELF".into();
    sr.status = RelayStatus::Active;
    sr.hops.push(RelayHop {
        hop_seq: 1,
        from_role: "coordinator".into(),
        from_chat_id: None,
        to_bot: "developer".into(),
        to_chat_id: CALLER_ID.into(),
        channel: RelayChannel::AutomationNew,
        send_started_at_ms: T0,
        dispatched_at_ms: T0,
        baseline_turn_at_ms: None,
        baseline_turn_state: None,
        handed_off_at_ms: None,
        subject: "s".into(),
        delivery_receipt_id: None,
        paused_reason: None,
    });
    store.write_relay(&sr).unwrap();
    let mut d_sr = base_dispatch("R-SELF", "reviewer");
    d_sr.issue = None;
    d_sr.root_session = None;
    let e_sr = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 300),
        &d_sr,
        &tr,
    )
    .unwrap_err();
    assert_eq!((e_sr.exit_code, e_sr.code), (2, "self_referential_root"));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_init_pending_reentry_and_stale_hop_blocks_pause_and_dispatch() {
    let (home, sd, bots) = setup_dirs("r2-reentry");
    let tr = MockTransport::default();
    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("a-init".into()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("r-init".into()));
    tr.runs_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ambiguous {
            code: "runtime_timeout".into(),
            summary: "to".into(),
        });
    let d1 = base_dispatch("R-INIT", "developer");
    assert_eq!(
        run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &d1, &tr)
            .unwrap_err()
            .exit_code,
        4
    );

    tr.runs_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(vec![AutoRunRow {
            id: "r-init".into(),
            status: "dispatched".into(),
            chat_session_id: Some(CHAT_1.into()),
        }]));
    let ok1 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 100),
        &d1,
        &tr,
    )
    .unwrap();
    let inst = ok1.json["chainInstanceId"].as_str().unwrap().to_string();
    assert_eq!(ok1.json["hopSeq"], 1);

    tr.push_auto_ok("a2", "r2", "dispatched", CHAT_2);
    let mut d2 = base_dispatch("R-INIT", "reviewer");
    d2.issue = None;
    d2.root_session = None;
    d2.expected_hop = Some(1);
    d2.expected_inst = Some(inst.clone());
    run_dispatch(&env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 200), &d2, &tr).unwrap();

    tr.set_chats(
        "developer",
        false,
        vec![chat_row(
            CHAT_1,
            false,
            false,
            Some("settled"),
            Some(T0 + 150),
        )],
    );
    let mut d3 = base_dispatch("R-INIT", "developer");
    d3.issue = None;
    d3.root_session = None;
    d3.expected_hop = Some(2);
    d3.expected_inst = Some(inst.clone());
    run_dispatch(&env_at(&home, &sd, &bots, Some(CHAT_2), T0 + 300), &d3, &tr).unwrap();

    let sends_before = tr.sends.lock().unwrap().len();
    let e_p = run_pause(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 400),
        &body_term("R-INIT", "p", Some(1), Some(&inst)),
        &tr,
    )
    .unwrap_err();
    assert_eq!((e_p.exit_code, e_p.code), (4, "stale_hop_conflict"));
    let mut d_late = base_dispatch("R-INIT", "reviewer");
    d_late.issue = None;
    d_late.root_session = None;
    d_late.expected_hop = Some(1);
    d_late.expected_inst = Some(inst);
    let e_d = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 410),
        &d_late,
        &tr,
    )
    .unwrap_err();
    assert_eq!((e_d.exit_code, e_d.code), (4, "stale_hop_conflict"));
    assert_eq!(tr.sends.lock().unwrap().len(), sends_before);
    let _ = fs::remove_dir_all(&home);
}
