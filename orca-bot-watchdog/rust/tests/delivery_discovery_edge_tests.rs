//! Edge tests for lock-order, delivery state machine, discovery backfill & workspace observer (Fix A, C, H).

mod common;

use common::{
    CALLER_ID, CHAT_1, CHAT_2, MockInspector, MockObserver, MockOrca, TURN_AT, add_bot, handoff,
    make_agent, open_chat, temp_home,
};
use orca_bot_watchdog::config::WatchdogConfig;
use orca_bot_watchdog::engine::run_tick;
use orca_bot_watchdog::fs_guard::VerifiedDir;
use orca_bot_watchdog::hash::sha256_hex;
use orca_bot_watchdog::heartbeat_fs::{ObserverPaths, SystemWorkspaceObserver, WorkspaceObserver};
use orca_bot_watchdog::model::{
    BotChatRow, BotChatsResult, BotLastTurn, DeliveryChannel, DeliveryRecord, FrozenAlertPayload,
    ObservationStatus, ProcessTreeSample,
};
use orca_bot_watchdog::orca_cli::{CliCallError, SendCallResult};
use orca_bot_watchdog::state_store::{LOCK_FILE_NAME, load_state_readonly, save_state_atomic};
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;

#[test]
fn fix_a_lock_busy_preserves_inflight_alerts_until_lock_released() {
    let home = temp_home("fixa");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let _ = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
    let alerts_dir = cfg.state_dir.join("alerts");
    fs::create_dir_all(&alerts_dir).unwrap();
    let live_tmp = alerts_dir.join(".alert-live.tmp");
    fs::write(&live_tmp, "in-flight alert body").unwrap();

    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(cfg.state_dir.join(LOCK_FILE_NAME))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );

    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);
    let rep = run_tick(&cfg, &orca, &insp, &obs, 100_000, false, false).unwrap();
    assert_eq!(rep.skipped.as_deref(), Some("lock_busy"));
    assert!(
        live_tmp.exists(),
        "lock_busy must NOT delete active alerts temp file"
    );

    drop(lock_file);
    let rep2 = run_tick(&cfg, &orca, &insp, &obs, 160_000, false, false).unwrap();
    assert!(rep2.ok && rep2.skipped.is_none());
    assert!(
        !live_tmp.exists(),
        "stale alerts temp file must be swept once lock acquired"
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn fix_c_unverified_open_pauses_replay_and_missing_req_id_seals_immediately() {
    let home = temp_home("fixc");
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

    // Trigger tick 1 & tick 2 with Ambiguous -> InFlight(OrchestrationSend, Some(id), attempts=1).
    run_tick(&cfg, &orca, &insp, &obs, 100_000, false, false).unwrap();
    orca.orch_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "runtime_timeout".to_string(),
            summary: "timeout".to_string(),
            server_request_id: None,
        });
    run_tick(&cfg, &orca, &insp, &obs, 160_000, false, false).unwrap();
    assert_eq!(orca.orch_sends.lock().unwrap().len(), 1);

    // 3 ticks where bot_chats fails -> MUST NOT replay or increment attempts.
    orca.set_chats(
        "developer",
        false,
        Err(CliCallError {
            code: "runtime_unavailable".to_string(),
            summary: "down".to_string(),
            truncated: false,
        }),
    );
    for t in [220_000u64, 280_000, 340_000] {
        run_tick(&cfg, &orca, &insp, &obs, t, false, false).unwrap();
        assert_eq!(orca.orch_sends.lock().unwrap().len(), 1);
        let st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        let key = format!("{CHAT_1}:{TURN_AT}:session_dropped");
        assert!(matches!(
            st.deliveries.get(&key),
            Some(DeliveryRecord::InFlight { attempts: 1, .. })
        ));
    }

    // Tick 4: bot_chats returns closed:true -> sealed turn_closed_or_replaced with 0 sends.
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![open_chat(CHAT_1, true)],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, 400_000, false, false).unwrap();
    assert_eq!(orca.orch_sends.lock().unwrap().len(), 1);
    let st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    let key = format!("{CHAT_1}:{TURN_AT}:session_dropped");
    assert!(matches!(
        st.deliveries.get(&key),
        Some(DeliveryRecord::DeliveryUncertain { reason, .. }) if reason == "turn_closed_or_replaced"
    ));

    // Part 2: OrchestrationSend InFlight with request_id: None seals as inflight_missing_request_id.
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![open_chat(CHAT_2, false)],
            truncated: false,
        }),
    );
    let r_p2 = run_tick(&cfg, &orca, &insp, &obs, 460_000, false, true).unwrap();
    assert_eq!(r_p2.tracked_turns, 1);
    let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
    let mut st2 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    let k_bad = format!("{CHAT_2}:{TURN_AT}:needs_human_attention");
    st2.deliveries.insert(
        k_bad.clone(),
        DeliveryRecord::InFlight {
            channel: DeliveryChannel::OrchestrationSend,
            request_id: None,
            attempts: 1,
            ever_ambiguous: false,
            frozen: FrozenAlertPayload {
                recipient: format!("orca_session_id:{CALLER_ID}"),
                subject: "s".to_string(),
                body: "b".to_string(),
            },
            source_key: None,
            updated_at_ms: 460_000,
        },
    );
    save_state_atomic(&dir, &st2).unwrap();
    run_tick(&cfg, &orca, &insp, &obs, 520_000, false, false).unwrap();
    let st3 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(matches!(
        st3.deliveries.get(&k_bad),
        Some(DeliveryRecord::DeliveryUncertain { reason, .. }) if reason == "inflight_missing_request_id"
    ));
    // Close CHAT_2, then next tick restores idle_unchanged short-circuit!
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![open_chat(CHAT_2, true)],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, 580_000, false, false).unwrap();
    let _ = orca.take_calls();
    let idle = run_tick(&cfg, &orca, &insp, &obs, 640_000, false, false).unwrap();
    assert_eq!(idle.skipped.as_deref(), Some("idle_unchanged"));
    assert!(orca.take_calls().is_empty());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn fix_h_display_name_workspace_external_backfill_debounce_and_all_missing_ts() {
    let home = temp_home("fixh-disc");
    add_bot(&home, "mochan-atlas-developer", "developer");
    add_bot(&home, "reviewer", "reviewer");
    add_bot(&home, "shipper", "shipper");
    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&["developer", "reviewer", "shipper"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);

    // Warm up cold start.
    run_tick(&cfg, &orca, &insp, &obs, 100_000, false, false).unwrap();
    let _ = orca.take_calls();

    // 1) Pure display-name workspace "developer" hits only developer.
    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "db-disp",
    )
    .unwrap();
    *orca.agents.lock().unwrap() = vec![make_agent(CHAT_1, "developer", "working", 200_000)];
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![open_chat(CHAT_1, false)],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, 160_000, false, false).unwrap();
    let c1: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert_eq!(c1, vec!["bot_chats:developer:false"]);

    // 2) Same-name external non-bot folder (workspace: "reviewer", id "ext-1" absent from reviewer chats)
    // coexisting with active developer + db_changed triggers backfill of remaining shipper!
    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "db-ext",
    )
    .unwrap();
    *orca.agents.lock().unwrap() = vec![
        make_agent(CHAT_1, "developer", "working", 210_000),
        make_agent("ext-1", "reviewer", "done", 215_000),
    ];
    orca.set_chats(
        "shipper",
        false,
        Ok(BotChatsResult {
            chats: vec![open_chat(CHAT_2, false)],
            truncated: false,
        }),
    );
    let r_back = run_tick(&cfg, &orca, &insp, &obs, 220_000, false, false).unwrap();
    assert_eq!(r_back.tracked_turns, 2);
    let c2: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert!(c2.iter().any(|c| c == "bot_chats:shipper:false"));

    // Next tick: close shipper CHAT_2; ext-1 stays idle at same updatedAt=215_000;
    // subsequent unrelated db_changed with only developer advancing must NOT re-scan reviewer/shipper!
    orca.set_chats(
        "shipper",
        false,
        Ok(BotChatsResult {
            chats: vec![open_chat(CHAT_2, true)],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, 280_000, false, false).unwrap();
    let _ = orca.take_calls();
    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "db-dev-only",
    )
    .unwrap();
    *orca.agents.lock().unwrap() = vec![
        make_agent(CHAT_1, "developer", "working", 300_000),
        make_agent("ext-1", "reviewer", "done", 215_000),
    ];
    run_tick(&cfg, &orca, &insp, &obs, 340_000, false, false).unwrap();
    let c3: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert_eq!(c3, vec!["bot_chats:developer:false"]);

    // 3) Default chats drops CHAT_1, --all returns open with at: None -> preserve tracking + pending_reconcile.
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
            chats: vec![BotChatRow {
                id: CHAT_1.to_string(),
                home: false,
                closed: false,
                last_asked: None,
                last_turn: Some(BotLastTurn {
                    state: "open".to_string(),
                    at: None,
                    outcome: None,
                }),
            }],
            truncated: false,
        }),
    );
    let r_miss = run_tick(&cfg, &orca, &insp, &obs, 400_000, false, false).unwrap();
    assert_eq!(r_miss.tracked_turns, 1);
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .pending_reconcile
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn fix_i_compat_fallback_agent_send_cap_turn_replace_and_dry_run_zero_write() {
    let home = temp_home("fixi-deliv");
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

    // Tick 1: first dropped tick persisted; then dry-run on tick 2 triggers would_send without writing!
    run_tick(&cfg, &orca, &insp, &obs, 100_000, false, false).unwrap();
    let st_before = fs::read(cfg.state_dir.join("watchdog_state.json")).unwrap();
    let dry = run_tick(&cfg, &orca, &insp, &obs, 160_000, true, false).unwrap();
    assert_eq!(dry.alerts_triggered, 1);
    assert_eq!(
        dry.would_send,
        vec![format!("{CHAT_1}:{TURN_AT}:session_dropped")]
    );
    assert!(orca.orch_sends.lock().unwrap().is_empty());
    assert_eq!(
        fs::read(cfg.state_dir.join("watchdog_state.json")).unwrap(),
        st_before
    );

    // First-attempt CompatibilityFallback -> AgentSend Delivered.
    orca.orch_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::CompatibilityFallback {
            code: "no_active_sender_terminal".to_string(),
            summary: "compat".to_string(),
        });
    let r_fb = run_tick(&cfg, &orca, &insp, &obs, 160_000, false, false).unwrap();
    assert_eq!(r_fb.alerts_delivered, 1);
    assert_eq!(orca.agent_sends.lock().unwrap().len(), 1);
    let st_fb = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(matches!(
        st_fb
            .deliveries
            .get(&format!("{CHAT_1}:{TURN_AT}:session_dropped")),
        Some(DeliveryRecord::Delivered {
            channel: DeliveryChannel::AgentSend,
            ..
        })
    ));

    // New turn_at on CHAT_2: 3 Ambiguous attempts hit max_retries_exceeded cap;
    // then another new turn_at replaces and seals any pending InFlight.
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![open_chat(CHAT_2, false)],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, 220_000, false, false).unwrap();
    for _ in 0..3 {
        orca.orch_res
            .lock()
            .unwrap()
            .push_back(SendCallResult::Ambiguous {
                code: "runtime_timeout".to_string(),
                summary: "to".to_string(),
                server_request_id: None,
            });
    }
    for t in [280_000u64, 340_000, 400_000, 460_000] {
        run_tick(&cfg, &orca, &insp, &obs, t, false, false).unwrap();
    }
    let st_cap = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(matches!(
        st_cap.deliveries.get(&format!("{CHAT_2}:{TURN_AT}:session_dropped")),
        Some(DeliveryRecord::DeliveryUncertain { reason, .. }) if reason == "max_retries_exceeded"
    ));

    // Replace CHAT_2 with newer turn_at -> seals older InFlight immediately.
    let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
    let mut st_rep = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    let k_old = format!("{CHAT_2}:{TURN_AT}:zero_cpu_deadlock");
    st_rep.deliveries.insert(
        k_old.clone(),
        DeliveryRecord::InFlight {
            channel: DeliveryChannel::OrchestrationSend,
            request_id: Some("req-old".to_string()),
            attempts: 1,
            ever_ambiguous: false,
            frozen: FrozenAlertPayload {
                recipient: format!("orca_session_id:{CALLER_ID}"),
                subject: "s".to_string(),
                body: "b".to_string(),
            },
            source_key: None,
            updated_at_ms: 460_000,
        },
    );
    save_state_atomic(&dir, &st_rep).unwrap();
    let new_turn = TURN_AT + 9_000;
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![BotChatRow {
                id: CHAT_2.to_string(),
                home: false,
                closed: false,
                last_asked: Some(handoff(CALLER_ID, "handoff")),
                last_turn: Some(BotLastTurn {
                    state: "open".to_string(),
                    at: Some(new_turn),
                    outcome: None,
                }),
            }],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, 520_000, false, false).unwrap();
    let st_after = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(matches!(
        st_after.deliveries.get(&k_old),
        Some(DeliveryRecord::DeliveryUncertain { reason, .. }) if reason == "turn_closed_or_replaced"
    ));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn fix_i_system_workspace_observer_agy_logs_and_build_locks_vs_source_cargo_lock() {
    let home = temp_home("fixi-obs");
    let root = home.join("alysechen/github");
    let wt = root.join("demo-worktree/demo-feat");
    let main_repo = root.join("demo");
    fs::create_dir_all(wt.join(".build")).unwrap();
    fs::create_dir_all(main_repo.join(".cargo-target")).unwrap();
    fs::write(
        wt.join("Cargo.lock"),
        "source lock must NOT be treated as build lock",
    )
    .unwrap();
    fs::write(wt.join(".build/alyse-make.lock"), "1").unwrap();
    fs::write(main_repo.join(".cargo-target/cargo.lock"), "1").unwrap();

    let slot = &sha256_hex(CHAT_1.as_bytes())[..32];
    let logs_dir = home
        .join("Library/Application Support/orca/agy-sessions")
        .join(slot)
        .join("brain/conv-1/.system_generated/logs");
    let tasks_dir = home
        .join("Library/Application Support/orca/agy-sessions")
        .join(slot)
        .join("brain/conv-1/.system_generated/tasks");
    fs::create_dir_all(&logs_dir).unwrap();
    fs::create_dir_all(&tasks_dir).unwrap();
    let transcript = logs_dir.join("transcript.jsonl");
    fs::write(&transcript, format!("working in {}\n", wt.display())).unwrap();
    fs::write(tasks_dir.join("build.log"), "step 1\n").unwrap();

    let observer = SystemWorkspaceObserver;
    let paths = ObserverPaths {
        home_dir: home.clone(),
        orca_app_support_dir: home.join("Library/Application Support/orca"),
        codex_sessions_dir: home.join(".codex/sessions"),
        trusted_workspace_roots: vec![root],
    };
    let ps = ProcessTreeSample {
        at_ms: 1000,
        status: ObservationStatus::Complete,
        leaf_procs: Vec::new(),
        writable_files: Vec::new(),
        open_lock_paths: Vec::new(),
        cwd_paths: Vec::new(),
    };
    let s1 = observer.observe(CHAT_1, "antigravity", &ps, &paths);
    assert!(!s1.io_fingerprint.is_empty());
    assert!(
        s1.lock_paths
            .iter()
            .any(|l| l.ends_with(".build/alyse-make.lock"))
    );
    assert!(
        s1.lock_paths
            .iter()
            .any(|l| l.ends_with(".cargo-target/cargo.lock"))
    );
    assert!(
        !s1.lock_paths.iter().any(|l| l.ends_with("Cargo.lock")),
        "source Cargo.lock must be excluded"
    );

    fs::write(tasks_dir.join("build.log"), "step 1\nstep 2\n").unwrap();
    let s2 = observer.observe(CHAT_1, "antigravity", &ps, &paths);
    assert_ne!(s1.io_fingerprint, s2.io_fingerprint);
    let _ = fs::remove_dir_all(&home);
}
