//! Integration tests covering T1, T2, T3b/c, T7, T8, T9, T11, T12.

mod common;

use common::{
    CALLER_ID, CHAT_1, CHAT_2, FailNthSave, MockInspector, MockObserver, MockOrca, TURN_AT,
    add_bot, handoff, make_agent, open_chat, temp_home,
};
use orca_bot_watchdog::config::WatchdogConfig;
use orca_bot_watchdog::engine::{build_status, run_tick, run_tick_with_persistence};
use orca_bot_watchdog::fs_guard::{VerifiedDir, read_regular_owned_utf8};
use orca_bot_watchdog::heartbeat_fs::{ObserverPaths, SystemWorkspaceObserver, WorkspaceObserver};
use orca_bot_watchdog::model::{
    BotChatRow, BotChatsResult, DeliveryChannel, DeliveryRecord, FrozenAlertPayload, LeafProcState,
    ObservationStatus, ProcessTreeSample, TrackedTurn, WatchdogState, WritableOpenFile,
    classify_leaf_command,
};
use orca_bot_watchdog::orca_cli::{SendCallResult, parse_leading_handoff_envelope};
use orca_bot_watchdog::proc_inspect::filter_exclusive_writable_files;
use orca_bot_watchdog::state_store::{STATE_FILE_NAME, load_state_readonly, save_state_atomic};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::Mutex;

#[test]
fn t1_cold_start_and_stable_idle_zero_calls_zero_write() {
    let home = temp_home("t1");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);

    let r1 = run_tick(&cfg, &orca, &insp, &obs, 100_000, false, false).unwrap();
    assert!(r1.ok && r1.skipped.is_none());
    assert_eq!(
        fs::metadata(&cfg.state_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(cfg.state_dir.join("watchdog.lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let st_path = cfg.state_dir.join(STATE_FILE_NAME);
    let m1 = fs::metadata(&st_path).unwrap();
    let _ = orca.take_calls();

    let r2 = run_tick(&cfg, &orca, &insp, &obs, 160_000, false, false).unwrap();
    assert_eq!(r2.skipped.as_deref(), Some("idle_unchanged"));
    assert!(orca.take_calls().is_empty());
    let m2 = fs::metadata(&st_path).unwrap();
    assert_eq!((m1.ino(), m1.mtime_nsec()), (m2.ino(), m2.mtime_nsec()));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t2_incremental_discovery_and_unknown_db_change_full_reconcile() {
    let home = temp_home("t2");
    for (f, n) in [
        ("mochan-atlas-developer", "developer"),
        ("reviewer", "reviewer"),
        ("alyse", "alyse"),
        ("plan-verifier", "plan-verifier"),
        ("architect", "architect"),
        ("shipper", "shipper"),
        ("curator", "curator"),
        ("dot", "Dot"),
    ] {
        add_bot(&home, f, n);
    }
    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&[
        "developer",
        "reviewer",
        "alyse",
        "plan-verifier",
        "architect",
        "shipper",
        "curator",
        "Dot",
    ]);
    let (insp, obs) = (MockInspector::default(), MockObserver);

    run_tick(&cfg, &orca, &insp, &obs, 100_000, false, false).unwrap();
    let _ = orca.take_calls();

    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "db-v2",
    )
    .unwrap();
    let ws = home
        .join(".orca/bots/mochan-atlas-developer")
        .to_string_lossy()
        .to_string();
    *orca.agents.lock().unwrap() = vec![make_agent(CHAT_1, &ws, "working", 200_000)];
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
    run_tick(&cfg, &orca, &insp, &obs, 160_000, false, false).unwrap();
    let chat_calls: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert_eq!(chat_calls, vec!["bot_chats:developer:false"]);

    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "db-v3-crash",
    )
    .unwrap();
    orca.agents.lock().unwrap().clear();
    orca.set_chats(
        "reviewer",
        false,
        Ok(BotChatsResult {
            chats: vec![open_chat(CHAT_2, false)],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, 220_000, false, false)
            .unwrap()
            .alerts_triggered,
        0
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, 280_000, false, false)
            .unwrap()
            .alerts_delivered,
        1
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t3b_t3c_closed_session_all_reconcile_and_failure_guard() {
    let home = temp_home("t3");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let ws = home
        .join(".orca/bots/mochan-atlas-developer")
        .to_string_lossy()
        .to_string();
    *orca.agents.lock().unwrap() = vec![make_agent(CHAT_1, &ws, "working", 100_000)];
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![open_chat(CHAT_1, false)],
            truncated: false,
        }),
    );
    let (insp, obs) = (MockInspector::default(), MockObserver);
    run_tick(&cfg, &orca, &insp, &obs, 100_000, false, false).unwrap();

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
            truncated: true,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, 160_000, false, false)
            .unwrap()
            .tracked_turns,
        1
    );
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .pending_reconcile
    );

    orca.agents.lock().unwrap().clear();
    orca.set_chats(
        "developer",
        true,
        Ok(BotChatsResult {
            chats: vec![open_chat(CHAT_1, true)],
            truncated: false,
        }),
    );
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, 220_000, false, false)
            .unwrap()
            .tracked_turns,
        0
    );
    let _ = orca.take_calls();
    assert_eq!(
        run_tick(&cfg, &orca, &insp, &obs, 280_000, false, false)
            .unwrap()
            .skipped
            .as_deref(),
        Some("idle_unchanged")
    );
    assert!(orca.take_calls().is_empty());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t7_parallel_sessions_isolation_and_shared_fd_dedup() {
    let home = temp_home("t7");
    let codex_dir = home.join(".codex/sessions");
    let (r1, r2, shared) = (
        codex_dir.join("rollout-1.jsonl"),
        codex_dir.join("rollout-2.jsonl"),
        codex_dir.join("shared.jsonl"),
    );
    for (p, s) in [(&r1, "a"), (&r2, "b"), (&shared, "s")] {
        fs::write(p, s).unwrap();
    }
    let (m1, m2, ms) = (
        fs::metadata(&r1).unwrap(),
        fs::metadata(&r2).unwrap(),
        fs::metadata(&shared).unwrap(),
    );

    let mut by_sess = BTreeMap::from([
        (
            CHAT_1.to_string(),
            vec![
                WritableOpenFile {
                    dev: m1.dev(),
                    ino: m1.ino(),
                    path: r1.clone(),
                },
                WritableOpenFile {
                    dev: ms.dev(),
                    ino: ms.ino(),
                    path: shared.clone(),
                },
            ],
        ),
        (
            CHAT_2.to_string(),
            vec![
                WritableOpenFile {
                    dev: m2.dev(),
                    ino: m2.ino(),
                    path: r2.clone(),
                },
                WritableOpenFile {
                    dev: ms.dev(),
                    ino: ms.ino(),
                    path: shared.clone(),
                },
            ],
        ),
    ]);
    filter_exclusive_writable_files(&mut by_sess);
    assert_eq!((by_sess[CHAT_1].len(), by_sess[CHAT_2].len()), (1, 1));

    let observer = SystemWorkspaceObserver;
    let paths = ObserverPaths {
        home_dir: home.clone(),
        orca_app_support_dir: home.join("Library/Application Support/orca"),
        codex_sessions_dir: codex_dir,
        trusted_workspace_roots: vec![home.join("alysechen/github")],
    };
    let mk = |wf| ProcessTreeSample {
        at_ms: 0,
        status: ObservationStatus::Complete,
        leaf_procs: Vec::new(),
        writable_files: wf,
        open_lock_paths: Vec::new(),
        cwd_paths: Vec::new(),
    };
    let (ps1, ps2) = (mk(by_sess[CHAT_1].clone()), mk(by_sess[CHAT_2].clone()));
    let (fp1, fp2) = (
        observer
            .observe(CHAT_1, "codex", &ps1, &paths)
            .io_fingerprint,
        observer
            .observe(CHAT_2, "codex", &ps2, &paths)
            .io_fingerprint,
    );
    fs::write(&r1, "a-advanced").unwrap();
    fs::write(&shared, "shared-modified").unwrap();
    assert_ne!(
        fp1,
        observer
            .observe(CHAT_1, "codex", &ps1, &paths)
            .io_fingerprint
    );
    assert_eq!(
        fp2,
        observer
            .observe(CHAT_2, "codex", &ps2, &paths)
            .io_fingerprint
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t8_frozen_replay_crash_recovery_fallback_and_dry_run() {
    let home = temp_home("t8");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![open_chat(CHAT_1, false)],
            truncated: false,
        }),
    );
    let (insp, obs) = (MockInspector::default(), MockObserver);

    assert!(
        run_tick(&cfg, &orca, &insp, &obs, 100_000, true, false)
            .unwrap()
            .dry_run
    );
    assert!(!cfg.state_dir.exists());

    run_tick(&cfg, &orca, &insp, &obs, 100_000, false, false).unwrap();
    assert_eq!(
        run_tick_with_persistence(
            &cfg,
            &orca,
            &insp,
            &obs,
            &FailNthSave(2, Mutex::new(0)),
            160_000,
            false,
            false
        )
        .unwrap_err()
        .exit_code,
        3
    );
    let first = orca.orch_sends.lock().unwrap()[0].clone();

    orca.orch_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::CompatibilityFallback {
            code: "method_not_found".to_string(),
            summary: "compat".to_string(),
        });
    run_tick(&cfg, &orca, &insp, &obs, 220_000, false, false).unwrap();
    assert!(orca.agent_sends.lock().unwrap().is_empty());
    assert_eq!(first, orca.orch_sends.lock().unwrap()[1]);

    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![open_chat(CHAT_1, false), open_chat(CHAT_2, false)],
            truncated: false,
        }),
    );
    orca.orch_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::TerminalRejected {
            code: "permission_denied".to_string(),
            summary: "denied".to_string(),
        });
    run_tick(&cfg, &orca, &insp, &obs, 280_000, false, false).unwrap();
    run_tick(&cfg, &orca, &insp, &obs, 340_000, false, false).unwrap();
    assert!(orca.agent_sends.lock().unwrap().is_empty());
    assert_eq!(
        fs::read_dir(cfg.state_dir.join("alerts")).unwrap().count(),
        0
    );

    let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
    let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    let k_agent = format!("{CHAT_1}:{TURN_AT}:needs_human_attention");
    st.deliveries.insert(
        k_agent.clone(),
        DeliveryRecord::InFlight {
            channel: DeliveryChannel::AgentSend,
            request_id: None,
            attempts: 1,
            ever_ambiguous: false,
            frozen: FrozenAlertPayload {
                recipient: format!("orca_session_id:{CALLER_ID}"),
                subject: "s".to_string(),
                body: "b".to_string(),
            },
            source_key: None,
            updated_at_ms: 340_000,
        },
    );
    let active_key = format!("{CHAT_1}:{TURN_AT}:zero_cpu_deadlock");
    st.deliveries.insert(
        active_key.clone(),
        DeliveryRecord::Delivered {
            channel: DeliveryChannel::OrchestrationSend,
            receipt_id: Some("keep".to_string()),
            updated_at_ms: 1,
        },
    );
    for i in 0..250u64 {
        st.deliveries.insert(
            format!("old-{i}:1:session_dropped"),
            DeliveryRecord::Delivered {
                channel: DeliveryChannel::OrchestrationSend,
                receipt_id: None,
                updated_at_ms: i,
            },
        );
    }
    save_state_atomic(&dir, &st).unwrap();
    run_tick(&cfg, &orca, &insp, &obs, 90_000_000, false, false).unwrap();
    assert!(orca.agent_sends.lock().unwrap().is_empty());
    let after = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(matches!(
        after.deliveries.get(&k_agent),
        Some(DeliveryRecord::DeliveryUncertain {
            request_id: None,
            ..
        })
    ));
    assert!(after.deliveries.contains_key(&active_key) && after.deliveries.len() < 10);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn t9_envelope_security_unknown_bin_mask_and_corrupt_state() {
    let valid = format!(
        "  ──── From: ORCA_SESSION_ID:{} (orca_session_id:{CALLER_ID}) (handoff) ────\n{}",
        CALLER_ID.to_uppercase(),
        "x".repeat(200)
    );
    assert_eq!(
        parse_leading_handoff_envelope(&valid, CHAT_1)
            .unwrap()
            .caller_session_id,
        CALLER_ID
    );
    assert!(parse_leading_handoff_envelope(&format!("body\n{valid}"), CHAT_1).is_none());
    assert!(parse_leading_handoff_envelope(&handoff(CHAT_1, "handoff"), CHAT_1).is_none());
    assert!(parse_leading_handoff_envelope(&handoff(CALLER_ID, "status"), CHAT_1).is_none());
    assert!(parse_leading_handoff_envelope(&format!("──── From: ORCA_SESSION_ID:{CALLER_ID} (orca_session_id:{CHAT_2}) (question) ────\n"), CHAT_1).is_none());

    let (sum, _, _) = classify_leaf_command(
        "/tmp/runner_sk-secret-999_token",
        &[
            "/tmp/runner_sk-secret-999_token".to_string(),
            "--key=abc".to_string(),
            "/Users/x/private.md".to_string(),
        ],
    );
    assert_eq!(sum, "unknown_bin");

    let home = temp_home("t9");
    let cfg = WatchdogConfig::default_for_home(&home);
    let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
    let mut st = WatchdogState::new();
    st.tracked_turns.insert(
        format!("{CHAT_1}:{TURN_AT}"),
        TrackedTurn {
            bot_name: "developer".to_string(),
            chat_id: CHAT_1.to_string(),
            turn_at_ms: TURN_AT,
            caller_session_id: CALLER_ID.to_string(),
            agent_kind: "codex".to_string(),
            dropped_ticks: 0,
            human_wait_since_ms: None,
            last_io_fingerprint: String::new(),
            last_io_or_turnover_at_ms: TURN_AT,
            zero_cpu_since_ms: None,
            prev_proc_sample_at_ms: None,
            leaf_procs: vec![LeafProcState {
                pid: 10,
                start_time_us: 1,
                command_summary: sum,
                cpu_total_ns: 0,
                spin_since_ms: None,
                is_external_wait_grace: false,
                grace_started_at_ms: None,
            }],
            lock_paths: Vec::new(),
            source_key: None,
            first_seen_at_ms: TURN_AT,
            last_seen_at_ms: TURN_AT,
        },
    );
    save_state_atomic(&dir, &st).unwrap();
    let status_json = serde_json::to_string(&build_status(&cfg).unwrap()).unwrap();
    assert!(
        status_json.contains("unknown_bin")
            && !status_json.contains("sk-secret")
            && !status_json.contains("private.md")
    );

    let st_file = cfg.state_dir.join(STATE_FILE_NAME);
    fs::write(&st_file, "{corrupt").unwrap();
    assert_eq!(build_status(&cfg).unwrap_err().exit_code, 3);
    assert_eq!(fs::read_to_string(&st_file).unwrap(), "{corrupt");

    let (real, link, fifo) = (home.join("r.txt"), home.join("l.txt"), home.join("p.fifo"));
    fs::write(&real, "x").unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(read_regular_owned_utf8(&link, 1024).is_err());
    let cfifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);
    assert_eq!(
        read_regular_owned_utf8(&fifo, 1024),
        Err("not_regular_file")
    );
    let _ = fs::remove_dir_all(&home);
}
