//! Adversarial TDD tests for `orca-bot-relay` segmented persistent history store (`relay_history`).

mod common;

use common::relay::{MockTransport, T0, base_dispatch, chat_row, env_at, setup_dirs};
use common::{CALLER_ID, CHAT_1, CHAT_2};
use orca_bot_watchdog::orca_cli::SendCallResult;
use orca_bot_watchdog::relay_history::{
    HISTORY_GC_TTL_MS, MAX_HISTORY_SEGMENT_BYTES, MAX_HISTORY_SEGMENT_EVENTS, PauseReasonV1,
    RelayHistoryEventTypeV1, RelayHistoryEventV1, RelayOutcomeV1, SegmentOutcomeV1,
    gc_history_instances, read_history_segments_readonly,
};
use orca_bot_watchdog::relay_model::{PendingOpKind, PendingOpStage, PendingRelayOp, RelayStatus};
use orca_bot_watchdog::relay_ops::{
    ClearReq, GcReq, TerminalReq, run_clear, run_complete, run_dispatch, run_gc, run_pause,
};
use orca_bot_watchdog::relay_store::{
    AutomationCleanupMarker, CleanupStage, RelaySnapshot, RelayStore, read_relay_snapshot_readonly,
};
use orca_bot_watchdog::relay_transport::{AutoCallResult, AutoRunRow};
use std::collections::BTreeMap;
use std::fs;

fn merge_events_by_key(
    segments: &[orca_bot_watchdog::relay_history::RelayHistorySegmentV1],
    inst: &str,
) -> BTreeMap<String, RelayHistoryEventV1> {
    let mut sorted: Vec<_> = segments.iter().filter(|s| s.inst == inst).collect();
    sorted.sort_by_key(|s| (s.segment, s.updated_at_ms));
    let mut map = BTreeMap::new();
    for seg in sorted {
        for ev in &seg.events {
            map.insert(ev.event_key.clone(), ev.clone());
        }
    }
    map
}

#[test]
fn h01_over_32_hops_64_events_multibyte_64kib_rolling_and_sub_20s_pause_survive_purge() {
    let (home, sd, bots) = setup_dirs("rh-h01");
    let tr = MockTransport::default();
    let relay_id = "mochan-skills-CHX-224";

    // Hop 1 via automation_new
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let mut req1 = base_dispatch(relay_id, "developer");
    req1.issue = Some("CHX-224".to_string());
    req1.subject = "hop 1 secret sk-testsecret1234567890".to_string();
    req1.body = "- 实施核心功能\n- 附带敏感词 lin_api_secretvalue12345678".to_string();
    let out1 = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req1, &tr).unwrap();
    let inst1 = out1.json["chainInstanceId"].as_str().unwrap().to_string();

    // Pause < 20s (only 5 seconds!) with pr_ready_for_merge
    let pause_req = TerminalReq {
        relay_id: relay_id.to_string(),
        subject: Some("PR ready".to_string()),
        reason: Some("pr_ready_for_merge".to_string()),
        body: Some("- PR 检查全绿待确认合并".to_string()),
        silent: false,
        from_chat: None,
        expected_hop: Some(1),
        expected_inst: Some(inst1.clone()),
        dry_run: false,
    };
    run_pause(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 1_000),
        &pause_req,
        &tr,
    )
    .unwrap();

    // Resume 5 seconds later (< 20s) + run 69 more hops (total 70 hops > 32 & > 64 events)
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
    for hop in 2..=70u32 {
        let mut req = base_dispatch(relay_id, "developer");
        req.issue = None;
        req.root_session = None;
        req.subject = format!("hop {hop} summary");
        req.body = format!("- 第 {hop} 跳工作项完成");
        let ts = T0 + 6_000 + u64::from(hop) * 1_000;
        let caller = if hop == 2 { CALLER_ID } else { CHAT_1 };
        if hop > 2 {
            req.expected_hop = Some(hop - 1);
            req.expected_inst = Some(inst1.clone());
        }
        run_dispatch(&env_at(&home, &sd, &bots, Some(caller), ts), &req, &tr).unwrap();
    }

    // Complete & clear --purge
    let comp = TerminalReq {
        relay_id: relay_id.to_string(),
        subject: Some("done".to_string()),
        reason: Some("merged".to_string()),
        body: Some("- 发版完成".to_string()),
        silent: false,
        from_chat: None,
        expected_hop: Some(70),
        expected_inst: Some(inst1.clone()),
        dry_run: false,
    };
    run_complete(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 100_000),
        &comp,
        &tr,
    )
    .unwrap();

    run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 101_000),
        &ClearReq {
            relay_id: relay_id.to_string(),
            purge: true,
            force: false,
            reason: Some("archived".to_string()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();

    // Relay file purged
    let RelaySnapshot::Authoritative { records, .. } = read_relay_snapshot_readonly(&sd) else {
        panic!("expected snapshot");
    };
    assert!(records.is_empty());

    // History segments rolled (>= 2 segments), all <= 64 events & <= 64 KiB
    let segs = read_history_segments_readonly(&sd);
    let inst1_segs: Vec<_> = segs.iter().filter(|s| s.inst == inst1).collect();
    assert!(
        inst1_segs.len() >= 2,
        "expected >= 2 segments for 70+ events, got {}",
        inst1_segs.len()
    );
    for seg in &inst1_segs {
        assert!(seg.events.len() <= MAX_HISTORY_SEGMENT_EVENTS);
        let bytes = serde_json::to_vec(seg).unwrap();
        assert!(bytes.len() <= MAX_HISTORY_SEGMENT_BYTES);
    }
    let latest_seg = inst1_segs.iter().max_by_key(|s| s.segment).unwrap();
    assert_eq!(latest_seg.outcome, SegmentOutcomeV1::Completed);

    // Every single hop 1..=70 + the 5s pause event survive purge and secrets are redacted
    let merged = merge_events_by_key(&segs, &inst1);
    for h in 1..=70u32 {
        let key = format!("{inst1}:{h}:hop");
        assert!(merged.contains_key(&key), "missing hop event {key}");
    }
    let hop1 = &merged[&format!("{inst1}:1:hop")];
    assert!(!hop1.subject.contains("sk-testsecret1234567890"));
    assert!(hop1.subject.contains("[REDACTED]"));
    assert!(
        !hop1
            .summary
            .iter()
            .any(|s| s.contains("lin_api_secretvalue12345678"))
    );

    let pause1 = merged
        .get(&format!("{inst1}:1:pause"))
        .expect("sub-20s pause event must be preserved");
    assert_eq!(pause1.event_type, RelayHistoryEventTypeV1::Pause);
    assert_eq!(pause1.reason, Some(PauseReasonV1::PrReadyForMerge));
    assert_eq!(pause1.ended_at_ms, Some(T0 + 8_000));

    // Part B: multi-byte Chinese summaries hitting 64 KiB BEFORE 64 events
    let relay_mb = "mochan-skills-CHX-225";
    tr.push_auto_ok("mb1", "mbr1", "dispatched", CHAT_2);
    tr.set_chats(
        "reviewer",
        false,
        vec![chat_row(CHAT_2, false, false, Some("settled"), Some(T0))],
    );
    let long_zh = "中文多字节摘要验证跨段落滚动边界数据完整性".repeat(5);
    let rich_body = (1..=6)
        .map(|i| format!("- 第{i}点：{long_zh}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut mb_req1 = base_dispatch(relay_mb, "reviewer");
    mb_req1.issue = Some("CHX-225".to_string());
    mb_req1.body = rich_body.clone();
    let mb_out1 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 200_000),
        &mb_req1,
        &tr,
    )
    .unwrap();
    let mb_inst = mb_out1.json["chainInstanceId"]
        .as_str()
        .unwrap()
        .to_string();
    for hop in 2..=35u32 {
        let mut r = base_dispatch(relay_mb, "reviewer");
        r.issue = None;
        r.root_session = None;
        r.body = rich_body.clone();
        r.expected_hop = Some(hop - 1);
        r.expected_inst = Some(mb_inst.clone());
        run_dispatch(
            &env_at(
                &home,
                &sd,
                &bots,
                Some(CHAT_2),
                T0 + 200_000 + u64::from(hop) * 1000,
            ),
            &r,
            &tr,
        )
        .unwrap();
    }
    let all_segs = read_history_segments_readonly(&sd);
    let mb_segs: Vec<_> = all_segs.iter().filter(|s| s.inst == mb_inst).collect();
    assert!(
        mb_segs.len() >= 2,
        "multibyte Chinese summaries must roll by 64 KiB before 64 events, got {} segs",
        mb_segs.len()
    );
    assert!(
        mb_segs[0].events.len() < MAX_HISTORY_SEGMENT_EVENTS,
        "segment 1 should have rolled due to 64 KiB byte cap before reaching 64 events"
    );
    for seg in &mb_segs {
        assert!(serde_json::to_vec(seg).unwrap().len() <= MAX_HISTORY_SEGMENT_BYTES);
    }

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn h02_write_failure_isolation_backfill_and_cleanup_recovery_persistence() {
    let (home, sd, bots) = setup_dirs("rh-h02");
    fs::create_dir_all(&sd).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sd, fs::Permissions::from_mode(0o700)).unwrap();
    }
    // Block `history` with a regular file to force history sync failure even under root
    fs::write(sd.join("history"), b"blocker").unwrap();

    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let out1 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R-FAIL", "developer"),
        &tr,
    )
    .expect("delivered dispatch must NOT fail when history write fails");
    let inst = out1.json["chainInstanceId"].as_str().unwrap().to_string();

    // Pause while history is still blocked -> succeeds and saves paused_reason on RelayHop
    run_pause(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 2_000),
        &TerminalReq {
            relay_id: "R-FAIL".to_string(),
            subject: Some("pause".to_string()),
            reason: Some("installed_pending_acceptance".to_string()),
            body: Some("- wait for live acceptance".to_string()),
            silent: false,
            from_chat: None,
            expected_hop: Some(1),
            expected_inst: Some(inst.clone()),
            dry_run: false,
        },
        &tr,
    )
    .expect("delivered pause must NOT fail when history write fails");

    // Unblock history and dispatch hop 2 -> auto-backfills hop 1 + pause 1 + hop 2!
    fs::remove_file(sd.join("history")).unwrap();
    tr.push_auto_ok("a2", "r2", "dispatched", CHAT_2);
    let mut req2 = base_dispatch("R-FAIL", "reviewer");
    req2.issue = None;
    req2.root_session = None;
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 5_000),
        &req2,
        &tr,
    )
    .unwrap();

    let segs = read_history_segments_readonly(&sd);
    let merged = merge_events_by_key(&segs, &inst);
    assert!(merged.contains_key(&format!("{inst}:1:hop")));
    let p1 = merged
        .get(&format!("{inst}:1:pause"))
        .expect("backfilled pause 1");
    assert_eq!(p1.reason, Some(PauseReasonV1::InstalledPendingAcceptance));
    assert!(merged.contains_key(&format!("{inst}:2:hop")));

    // Part B: relay_cleanup recovery via run_gc persists committed hop into history!
    let store = RelayStore::open_writable(&sd, &home).unwrap();
    let mut rec = store.read_relay("R-FAIL").unwrap().unwrap();
    rec.pending_op = Some(PendingRelayOp {
        op_kind: PendingOpKind::DispatchAutomationNew,
        stage: PendingOpStage::ExternalInFlight,
        expected_hop_seq: 3,
        from_role: "reviewer".to_string(),
        from_chat_id: Some(CHAT_2.to_string()),
        to_bot: Some("shipper".to_string()),
        target_chat_id: None,
        subject: "recovered hop 3".to_string(),
        terminal_reason: None,
        envelope_sha256: "abc".to_string(),
        baseline_turn_at_ms: None,
        baseline_turn_state: None,
        started_at_ms: T0 + 10_000,
        server_request_id: None,
        automation_id: Some("auto-rec-3".to_string()),
        automation_run_id: Some("run-rec-3".to_string()),
    });
    store.write_relay(&rec).unwrap();
    store
        .write_cleanup_marker(&AutomationCleanupMarker {
            automation_id: "auto-rec-3".to_string(),
            relay_id: "R-FAIL".to_string(),
            chain_instance_id: inst.clone(),
            hop_seq: 3,
            stage: CleanupStage::RunOutcomeUnknown,
            run_id: Some("run-rec-3".to_string()),
            created_at_ms: T0 + 10_000,
        })
        .unwrap();

    let gc_tr = MockTransport::default();
    gc_tr
        .runs_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(vec![AutoRunRow {
            id: "run-rec-3".to_string(),
            status: "dispatched".to_string(),
            chat_session_id: Some("dddddddd-dddd-4ddd-8ddd-dddddddddddd".to_string()),
        }]));
    gc_tr
        .remove_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok(true));

    let gc_out = run_gc(
        &env_at(&home, &sd, &bots, None, T0 + 12_000),
        &GcReq { dry_run: false },
        &gc_tr,
    )
    .unwrap();
    assert_eq!(gc_out.json["markersCommitted"], 1);

    let segs_after_gc = read_history_segments_readonly(&sd);
    let merged_after_gc = merge_events_by_key(&segs_after_gc, &inst);
    assert!(
        merged_after_gc.contains_key(&format!("{inst}:3:hop")),
        "cleanup-recovered hop 3 must be written to history"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn h03_clear_forbids_deleting_or_wiping_relay_on_history_failure() {
    let (home, sd, bots) = setup_dirs("rh-h03");
    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R-CLR-FAIL", "developer"),
        &tr,
    )
    .unwrap();

    // Replace history directory with a regular file to fail history sync on clear
    let hist_path = sd.join("history");
    let _ = fs::remove_dir_all(&hist_path);
    fs::write(&hist_path, b"blocker").unwrap();

    // Both normal clear and clear --purge MUST exit 3 state_write_failed and keep relay intact
    for purge in [false, true] {
        let err = run_clear(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 5_000),
            &ClearReq {
                relay_id: "R-CLR-FAIL".to_string(),
                purge,
                force: true,
                reason: Some("cancel".to_string()),
                dry_run: false,
            },
            &tr,
        )
        .unwrap_err();
        assert_eq!((err.exit_code, err.code), (3, "state_write_failed"));
        let RelaySnapshot::Authoritative { records, .. } = read_relay_snapshot_readonly(&sd) else {
            panic!("expected snapshot");
        };
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, RelayStatus::Active);
    }

    // Unblock history and retry clear --purge -> succeeds cleanly
    fs::remove_file(&hist_path).unwrap();
    run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 6_000),
        &ClearReq {
            relay_id: "R-CLR-FAIL".to_string(),
            purge: true,
            force: true,
            reason: Some("cancel".to_string()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();
    let segs = read_history_segments_readonly(&sd);
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0].outcome, SegmentOutcomeV1::Canceled);

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn h04_sticky_unconfirmed_double_clear_purge_compat_and_new_inst_isolation() {
    let (home, sd, bots) = setup_dirs("rh-h04");
    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let out1 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R-STICKY", "developer"),
        &tr,
    )
    .unwrap();
    let inst1 = out1.json["chainInstanceId"].as_str().unwrap().to_string();

    // Create unresolved pending_op via ambiguous send on hop 2
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, false, false, Some("settled"), Some(T0))],
    );
    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            server_request_id: None,
            code: "timeout".to_string(),
            summary: "ambiguous".to_string(),
        });
    let mut req2 = base_dispatch("R-STICKY", "developer");
    req2.issue = None;
    req2.root_session = None;
    let _ = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 2_000),
        &req2,
        &tr,
    )
    .unwrap_err();

    // 1st clear --force (no purge): marks unconfirmed, wipes pending_op in relays/<id>.json
    run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 3_000),
        &ClearReq {
            relay_id: "R-STICKY".to_string(),
            purge: false,
            force: true,
            reason: Some("force_clear".to_string()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();

    // 2nd clear (no force, no purge): MUST preserve unconfirmed, NEVER downgrade to canceled
    run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 4_000),
        &ClearReq {
            relay_id: "R-STICKY".to_string(),
            purge: false,
            force: false,
            reason: Some("second_clear".to_string()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();

    // 3rd clear --purge: deletes relay file, MUST STILL preserve unconfirmed
    run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 5_000),
        &ClearReq {
            relay_id: "R-STICKY".to_string(),
            purge: true,
            force: false,
            reason: None,
            dry_run: false,
        },
        &tr,
    )
    .unwrap();

    let segs_after_purge = read_history_segments_readonly(&sd);
    let inst1_seg = segs_after_purge
        .iter()
        .find(|s| s.inst == inst1)
        .expect("inst1 history must exist");
    assert_eq!(inst1_seg.outcome, SegmentOutcomeV1::Unconfirmed);
    assert!(
        inst1_seg
            .events
            .iter()
            .any(|e| e.event_type == RelayHistoryEventTypeV1::Terminal
                && e.outcome == RelayOutcomeV1::Unconfirmed)
    );

    // 4th clear after purge: keeps existing exit 2 relay_not_found & leaves history untouched
    let err4 = run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 6_000),
        &ClearReq {
            relay_id: "R-STICKY".to_string(),
            purge: false,
            force: false,
            reason: None,
            dry_run: false,
        },
        &tr,
    )
    .unwrap_err();
    assert_eq!((err4.exit_code, err4.code), (2, "relay_not_found"));

    // Create a brand new inst2 with the SAME relay_id and complete it -> outcomes stay isolated!
    tr.push_auto_ok("a2", "r2", "dispatched", CHAT_2);
    let out_new = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 7_000),
        &base_dispatch("R-STICKY", "reviewer"),
        &tr,
    )
    .unwrap();
    let inst2 = out_new.json["chainInstanceId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(inst1, inst2);
    run_complete(
        &env_at(&home, &sd, &bots, Some(CHAT_2), T0 + 8_000),
        &TerminalReq {
            relay_id: "R-STICKY".to_string(),
            subject: None,
            reason: Some("ok".to_string()),
            body: None,
            silent: true,
            from_chat: None,
            expected_hop: Some(1),
            expected_inst: Some(inst2.clone()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();

    let all_segs = read_history_segments_readonly(&sd);
    assert_eq!(
        all_segs.iter().find(|s| s.inst == inst1).unwrap().outcome,
        SegmentOutcomeV1::Unconfirmed
    );
    assert_eq!(
        all_segs.iter().find(|s| s.inst == inst2).unwrap().outcome,
        SegmentOutcomeV1::Completed
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn h05_gc_whole_instance_90d_ttl_keeps_active_and_removes_all_segments_together() {
    let (home, sd, bots) = setup_dirs("rh-h05");
    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let out = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R-GC", "developer"),
        &tr,
    )
    .unwrap();
    let inst = out.json["chainInstanceId"].as_str().unwrap().to_string();
    run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1_000),
        &ClearReq {
            relay_id: "R-GC".to_string(),
            purge: true,
            force: false,
            reason: Some("done".to_string()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();

    let store = RelayStore::open_writable(&sd, &home).unwrap();
    // Before 90d TTL: kept
    assert_eq!(gc_history_instances(&store, T0 + HISTORY_GC_TTL_MS), 0);
    assert!(!read_history_segments_readonly(&sd).is_empty());

    // After 90d TTL: removed as whole instance
    let removed = gc_history_instances(&store, T0 + HISTORY_GC_TTL_MS + 10_000);
    assert_eq!(removed, 1);
    assert!(
        read_history_segments_readonly(&sd)
            .iter()
            .all(|s| s.inst != inst)
    );

    let _ = fs::remove_dir_all(&home);
}
