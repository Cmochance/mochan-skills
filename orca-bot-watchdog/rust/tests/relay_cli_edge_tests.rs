//! Edge, concurrency, fencing, marker reconciliation, and binary E2E tests (t14..t24) for `orca-bot-relay`.

mod common;

use common::relay::{CHAT_3, MockTransport, T0, base_dispatch, chat_row, env_at, setup_dirs};
use common::{CALLER_ID, CHAT_1, CHAT_2, add_bot, make_agent};
use orca_bot_watchdog::fs_guard::{VerifiedDir, write_private_atomic};
use orca_bot_watchdog::relay_cli::{compute_effective_deadline, parse_relay_cli_args};
use orca_bot_watchdog::relay_model::{
    RelayStatus, format_dispatch_prompt, parse_leading_relay_header,
};
use orca_bot_watchdog::relay_ops::{
    ClearReq, GcReq, RelayOpEnv, ResolveOutcome, ResolvePendingReq, StatusReq, TerminalReq,
    run_clear, run_complete, run_dispatch, run_gc, run_pause, run_resolve_pending, run_status,
};
use orca_bot_watchdog::relay_store::{
    AutomationCleanupMarker, CleanupStage, RelaySnapshot, read_relay_snapshot_readonly,
};
use orca_bot_watchdog::relay_transport::{AutoCallResult, AutoRunRow};
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn relay_bin() -> &'static str {
    env!("CARGO_BIN_EXE_orca-bot-relay")
}

#[test]
fn t14_automation_unknown_marker_retry_and_gc_reconcile_commit() {
    let (home, sd, bots) = setup_dirs("rc-t14");
    let tr = MockTransport::default();
    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("a-unk".to_string()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ambiguous {
            code: "timeout".into(),
            summary: "to".into(),
        });
    let req = base_dispatch("CHX-217", "developer");
    assert_eq!(
        run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr)
            .unwrap_err()
            .code,
        "pending_delivery_unconfirmed"
    );
    assert!(sd.join("automation_cleanup/a-unk.json").exists());

    tr.runs_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(vec![AutoRunRow {
            id: "r-unk".to_string(),
            status: "dispatched".to_string(),
            chat_session_id: Some(CHAT_1.to_string()),
        }]));
    tr.remove_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(true));
    run_gc(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 3000),
        &GcReq { dry_run: false },
        &tr,
    )
    .unwrap();

    let RelaySnapshot::Authoritative { records, .. } = read_relay_snapshot_readonly(&sd) else {
        panic!("expected snapshot");
    };
    assert_eq!(records[0].status, RelayStatus::Active);
    assert_eq!(records[0].active_hop_seq, 1);
    assert_eq!(records[0].active_chat_id, CHAT_1);
    assert!(records[0].pending_op.is_none());
    assert!(!sd.join("automation_cleanup/a-unk.json").exists());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t15_gc_committed_window_crash_does_not_double_commit_hop() {
    let (home, sd, bots) = setup_dirs("rc-t15");
    let tr = MockTransport::default();
    tr.push_auto_ok("a-win", "r-win", "dispatched", CHAT_1);
    let out = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("CHX-217", "developer"),
        &tr,
    )
    .unwrap();
    let inst = out.json["chainInstanceId"].as_str().unwrap().to_string();

    let marker = AutomationCleanupMarker {
        automation_id: "a-win".to_string(),
        relay_id: "CHX-217".to_string(),
        chain_instance_id: inst,
        hop_seq: 1,
        stage: CleanupStage::RunOutcomeUnknown,
        run_id: Some("r-win".to_string()),
        created_at_ms: T0,
    };
    let cdir = VerifiedDir::ensure_private_dir(&sd.join("automation_cleanup")).unwrap();
    write_private_atomic(&cdir, "a-win.json", &serde_json::to_vec(&marker).unwrap()).unwrap();

    tr.remove_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(true));
    run_gc(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 5000),
        &GcReq { dry_run: false },
        &tr,
    )
    .unwrap();

    let RelaySnapshot::Authoritative { records, .. } = read_relay_snapshot_readonly(&sd) else {
        panic!("expected snapshot");
    };
    assert_eq!(records[0].hops.len(), 1, "must not double-commit hop");
    assert!(!sd.join("automation_cleanup/a-win.json").exists());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t16_zero_body_or_secret_flag_leak_in_state_markers_and_cli_output() {
    let (home, sd, bots) = setup_dirs("rc-t16");
    let tr = MockTransport::default();
    let secret_body = "TOP_SECRET_PAYLOAD_DO_NOT_PERSIST_987654";
    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("a-sec".to_string()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ambiguous {
            code: "to".into(),
            summary: "to".into(),
        });
    let mut req = base_dispatch("CHX-217", "developer");
    req.body = secret_body.to_string();
    let err = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr).unwrap_err();
    assert!(!err.to_json_value().to_string().contains(secret_body));

    let relay_disk = fs::read_to_string(sd.join("relays/CHX-217.json")).unwrap();
    let marker_disk = fs::read_to_string(sd.join("automation_cleanup/a-sec.json")).unwrap();
    assert!(!relay_disk.contains(secret_body));
    assert!(!marker_disk.contains(secret_body));

    let st = run_status(
        &env_at(&home, &sd, &bots, None, T0 + 100),
        &StatusReq {
            relay_id: Some("CHX-217".to_string()),
            active_only: false,
        },
    )
    .unwrap();
    assert!(!st.json.to_string().contains(secret_body));
    assert_eq!(st.json["hasPendingOp"], true);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t17_reused_chat_across_hops_blocks_stale_hop_and_missing_expected() {
    let (home, sd, bots) = setup_dirs("rc-t17");
    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let out1 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("CHX-217", "developer"),
        &tr,
    )
    .unwrap();
    let inst = out1.json["chainInstanceId"].as_str().unwrap().to_string();

    tr.push_auto_ok("a2", "r2", "dispatched", CHAT_2);
    let mut r2 = base_dispatch("CHX-217", "reviewer");
    r2.issue = None;
    r2.root_session = None;
    r2.expected_hop = Some(1);
    r2.expected_inst = Some(inst.clone());
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 1000),
        &r2,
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
            Some(T0 + 500),
        )],
    );
    let mut r3 = base_dispatch("CHX-217", "developer");
    r3.issue = None;
    r3.root_session = None;
    r3.expected_hop = Some(2);
    r3.expected_inst = Some(inst.clone());
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CHAT_2), T0 + 2000),
        &r3,
        &tr,
    )
    .unwrap();

    let stale_comp = TerminalReq {
        relay_id: "CHX-217".to_string(),
        subject: None,
        reason: None,
        body: Some("late hop 1".to_string()),
        silent: false,
        from_chat: None,
        expected_hop: Some(1),
        expected_inst: Some(inst),
        dry_run: false,
    };
    let e_stale = run_complete(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 3000),
        &stale_comp,
        &tr,
    )
    .unwrap_err();
    assert_eq!((e_stale.exit_code, e_stale.code), (4, "stale_hop_conflict"));

    let mut missing = stale_comp;
    missing.expected_hop = None;
    let e_miss = run_complete(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 3000),
        &missing,
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (e_miss.exit_code, e_miss.code),
        (2, "missing_expected_hop_or_inst")
    );

    let root_comp = TerminalReq {
        relay_id: "CHX-217".to_string(),
        subject: None,
        reason: Some("admin close".to_string()),
        body: None,
        silent: true,
        from_chat: None,
        expected_hop: None,
        expected_inst: None,
        dry_run: false,
    };
    run_complete(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 4000),
        &root_comp,
        &tr,
    )
    .unwrap();
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t18_resolve_pending_delivered_and_clear_force_semantics() {
    let (home, sd, bots) = setup_dirs("rc-t18");
    let tr = MockTransport::default();
    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("a-res".to_string()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ambiguous {
            code: "to".into(),
            summary: "to".into(),
        });
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
            &base_dispatch("CHX-217", "developer"),
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );

    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, true, false, None, None)],
    );
    let err_h = run_resolve_pending(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 500),
        &ResolvePendingReq {
            relay_id: "CHX-217".to_string(),
            outcome: ResolveOutcome::Delivered,
            chat: Some(CHAT_1.to_string()),
            reason: None,
        },
        &tr,
    )
    .unwrap_err();
    assert_eq!((err_h.exit_code, err_h.code), (2, "target_chat_is_home"));

    let err_c = run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 600),
        &ClearReq {
            relay_id: "CHX-217".to_string(),
            purge: false,
            force: false,
            reason: None,
            dry_run: false,
        },
        &tr,
    )
    .unwrap_err();
    assert_eq!((err_c.exit_code, err_c.code), (4, "pending_op_unresolved"));

    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, false, false, None, None)],
    );
    tr.remove_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(true));
    let out = run_resolve_pending(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 700),
        &ResolvePendingReq {
            relay_id: "CHX-217".to_string(),
            outcome: ResolveOutcome::Delivered,
            chat: Some(CHAT_1.to_string()),
            reason: None,
        },
        &tr,
    )
    .unwrap();
    assert_eq!(out.json["status"], "active");
    assert_eq!(out.json["chatSessionId"], CHAT_1);

    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("a-frc".to_string()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ambiguous {
            code: "to".into(),
            summary: "to".into(),
        });
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 800),
            &base_dispatch("CHX-FRC", "developer"),
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );
    run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 900),
        &ClearReq {
            relay_id: "CHX-FRC".to_string(),
            purge: false,
            force: true,
            reason: Some("forced".to_string()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();
    let m: AutomationCleanupMarker =
        serde_json::from_slice(&fs::read(sd.join("automation_cleanup/a-frc.json")).unwrap())
            .unwrap();
    assert_eq!(m.stage, CleanupStage::AbortedNotRunPendingRemove);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t19_complete_and_pause_idempotent_and_non_silent_notice() {
    let (home, sd, bots) = setup_dirs("rc-t19");
    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let out1 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("CHX-217", "developer"),
        &tr,
    )
    .unwrap();
    let inst = out1.json["chainInstanceId"].as_str().unwrap().to_string();

    let comp = TerminalReq {
        relay_id: "CHX-217".to_string(),
        subject: Some("all done".to_string()),
        reason: Some("ok".to_string()),
        body: Some("finished".to_string()),
        silent: false,
        from_chat: None,
        expected_hop: Some(1),
        expected_inst: Some(inst),
        dry_run: false,
    };
    let c1 = run_complete(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 1000),
        &comp,
        &tr,
    )
    .unwrap();
    assert_eq!(c1.json["status"], "completed");
    assert_eq!(tr.sends.lock().unwrap().len(), 1);
    assert!(
        tr.sends.lock().unwrap()[0]
            .1
            .starts_with("[orca-bot-relay ")
    );

    let c2 = run_complete(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 2000),
        &comp,
        &tr,
    )
    .unwrap();
    assert_eq!(c2.json["alreadyInTargetStatus"], true);
    assert_eq!(tr.sends.lock().unwrap().len(), 1);

    let ep = run_pause(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 3000),
        &comp,
        &tr,
    )
    .unwrap_err();
    assert_eq!(ep.exit_code, 4);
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
        &TerminalReq {
            relay_id: "CHX-217".to_string(),
            subject: None,
            reason: Some("wait".to_string()),
            body: None,
            silent: true,
            from_chat: None,
            expected_hop: None,
            expected_inst: None,
            dry_run: false,
        },
        tr.as_ref(),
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
    let bar = Arc::new(Barrier::new(2));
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
    let _ = t_gc.join().unwrap();
    let _ = t_res.join().unwrap();
    assert!(sd.join("locks/CHX-217.lock").exists());

    if sd.join("relays/CHX-217.json").exists() {
        run_clear(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 90 * 3_600_000),
            &ClearReq {
                relay_id: "CHX-217".to_string(),
                purge: true,
                force: true,
                reason: None,
                dry_run: false,
            },
            tr.as_ref(),
        )
        .unwrap();
    }
    assert!(!sd.join("relays/CHX-217.json").exists());
    assert!(sd.join("locks/CHX-217.lock").exists());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t21_lock_contention_returns_exit_75_while_distinct_relays_parallel() {
    let (home, sd, bots) = setup_dirs("rc-t21");
    let locks_dir = sd.join("locks");
    fs::create_dir_all(&locks_dir).unwrap();
    fs::set_permissions(&sd, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&locks_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let lock_path = locks_dir.join("R-LOCKED.lock");
    let lf = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        unsafe { libc::flock(lf.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );

    let tr = MockTransport::default();
    let env_short = RelayOpEnv {
        home_dir: &home,
        state_dir: &sd,
        orca_bots_dir: &bots,
        ambient_caller_chat_id: Some(CALLER_ID.to_string()),
        now_ms: T0,
        deadline: Instant::now() + Duration::from_millis(80),
    };
    let err = run_dispatch(&env_short, &base_dispatch("R-LOCKED", "developer"), &tr).unwrap_err();
    assert_eq!((err.exit_code, err.code), (75, "lock_busy"));

    tr.push_auto_ok("a-free", "r-free", "dispatched", CHAT_3);
    let out = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R-FREE", "developer"),
        &tr,
    )
    .unwrap();
    assert_eq!(out.json["relayId"], "R-FREE");
    drop(lf);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t22_readonly_status_and_dry_run_create_zero_dirs_or_locks() {
    let (home, sd, bots) = setup_dirs("rc-t22");
    assert!(!sd.exists());
    let st = run_status(
        &env_at(&home, &sd, &bots, None, T0),
        &StatusReq {
            relay_id: None,
            active_only: false,
        },
    )
    .unwrap();
    assert_eq!(st.json["relays"].as_array().unwrap().len(), 0);
    assert!(!sd.exists());

    let tr = MockTransport::default();
    let mut dry = base_dispatch("CHX-DRY", "developer");
    dry.dry_run = true;
    let out = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &dry, &tr).unwrap();
    assert_eq!(out.json["dryRun"], true);
    assert_eq!(out.json["channel"], "automation_new");
    assert!(!sd.exists(), "dry-run must never create state dir or locks");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t23_dynamic_root_session_is_bot_rejected_by_scan_bot_folders() {
    let (home, sd, bots) = setup_dirs("rc-t23");
    add_bot(&home, "my-custom-x", "custom-x");
    let ws = home
        .join(".orca/bots/my-custom-x")
        .to_string_lossy()
        .to_string();
    let tr = MockTransport::default();
    *tr.agents.lock().unwrap() = vec![make_agent(CALLER_ID, &ws, "working", T0)];

    let err = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("CHX-217", "developer"),
        &tr,
    )
    .unwrap_err();
    assert_eq!((err.exit_code, err.code), (2, "root_session_is_bot"));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t24_cli_binary_e2e_flags_envelope_header_and_home_boundary() {
    let (home, sd, _bots) = setup_dirs("rc-t24");
    let prompt = format_dispatch_prompt(
        "CHX-217-long-relay-id-0123456789",
        "0123456789abcdef",
        12,
        "CHX-217",
        "coordinator",
        "developer",
        CALLER_ID,
        "subj",
        "body text here",
    );
    assert!(prompt.starts_with('['));
    assert!(!prompt.contains("ORCA_SESSION_ID:"));
    let collapsed: String = prompt.replace('\n', " ").chars().take(200).collect();
    let hdr = parse_leading_relay_header(&collapsed).expect("header must survive 200-char cap");
    assert_eq!(hdr.relay_id, "CHX-217-long-relay-id-0123456789");
    assert_eq!(hdr.chain_instance_id, "0123456789abcdef");
    assert_eq!(hdr.hop_seq, 12);

    let clamped = compute_effective_deadline(15_000, T0, Some(T0 + 500));
    assert!(clamped <= Instant::now() + Duration::from_millis(600));

    let chat_handle = format!("chat:{CALLER_ID}");
    for bad in [
        vec!["status", "--secret=sk-leak-999", "--json"],
        vec![
            "dispatch",
            "--relay-id",
            "R1",
            "--issue",
            "CHX-1",
            "--root-session",
            CALLER_ID,
            "--to-bot",
            "dev",
            "--subject",
            "s",
            "--body",
            "b",
            "--agent",
            "bot",
            "--json",
        ],
        vec![
            "dispatch",
            "--relay-id",
            "R1",
            "--issue",
            "CHX-1",
            "--root-session",
            CALLER_ID,
            "--to-bot",
            "dev",
            "--subject",
            "s",
            "--body",
            "b",
            "--chat",
            CHAT_1,
            "--agent",
            "codex",
            "--json",
        ],
        vec![
            "dispatch",
            "--relay-id",
            "R1",
            "--issue",
            "CHX-1",
            "--root-session",
            &chat_handle,
            "--to-bot",
            "dev",
            "--subject",
            "s",
            "--body",
            "b",
            "--json",
        ],
        vec!["status", "--state-dir", "/tmp/outside-home-relay", "--json"],
    ] {
        let out = Command::new(relay_bin())
            .args(&bad)
            .env("HOME", &home)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {bad:?}");
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!all.contains("sk-leak-999"), "secret flag leaked: {all}");
    }

    let ok = Command::new(relay_bin())
        .args(["status", "--state-dir", &sd.to_string_lossy(), "--json"])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(ok.status.code(), Some(0));
    assert!(!sd.exists());
    assert!(parse_relay_cli_args(&["status".into(), "--json".into()]).is_ok());
    let _ = fs::remove_dir_all(&home);
}
