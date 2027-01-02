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

#[test]
fn h06_mixed_phase_round_summary_attribution_and_pause_resume_preservation() {
    use orca_bot_watchdog::relay_history::format_history_segment_filename;
    let (home, sd, bots) = setup_dirs("rh-h06");
    let tr = MockTransport::default();
    let relay_id = "mochan-skills-CHX-224";

    // Prepare staging reports under $HOME/.cache/orca-workflow/mochan-skills/CHX-224/
    let stg = home.join(".cache/orca-workflow/mochan-skills/CHX-224");
    fs::create_dir_all(&stg).unwrap();
    fs::write(stg.join("plan-verify-r1.md"), "- PLAN_VERIFY_R1_EXACT\n").unwrap();
    fs::write(stg.join("alyse-note-r1.md"), "- ALYSE_PLAN_R1_EXACT\n").unwrap();
    fs::write(stg.join("plan-verify-r2.md"), "- PLAN_VERIFY_R2_EXACT\n").unwrap();
    fs::write(stg.join("alyse-note-r2.md"), "- ALYSE_PLAN_R2_EXACT\n").unwrap();
    fs::write(stg.join("dev-r1.md"), "- DEV_R1_EXACT\n").unwrap();
    fs::write(stg.join("review-r1.md"), "- REVIEW_R1_EXACT\n").unwrap();
    fs::write(
        stg.join("alyse-note-review-r1.md"),
        "- ALYSE_REVIEW_R1_EXACT\n",
    )
    .unwrap();
    fs::write(stg.join("fix-verify-r1.md"), "- FIX_VERIFY_R1_EXACT\n").unwrap();

    // Hop 1: coordinator -> plan-verifier (plan-r1)
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let mut r1 = base_dispatch(relay_id, "plan-verifier");
    r1.issue = Some("CHX-224".to_string());
    r1.subject = "[CHX-224] 方案审校 plan-r1".to_string();
    r1.body = "- coordinator kickoff pointer".to_string();
    let out1 = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &r1, &tr).unwrap();
    let inst = out1.json["chainInstanceId"].as_str().unwrap().to_string();

    // Hop 2: plan-verifier -> alyse (plan-r1) — closes hop 1 with plan-verify-r1.md
    tr.push_auto_ok("a2", "r2", "dispatched", CHAT_2);
    let mut r2 = base_dispatch(relay_id, "alyse");
    r2.issue = None;
    r2.root_session = None;
    r2.subject = "[CHX-224] 方案复核 plan-r1".to_string();
    r2.body = "- handoff to alyse".to_string();
    r2.expected_hop = Some(1);
    r2.expected_inst = Some(inst.clone());
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 1_000),
        &r2,
        &tr,
    )
    .unwrap();

    // Hop 3: alyse -> plan-verifier (plan-r2) — closes hop 2 with alyse-note-r1.md
    tr.set_chats(
        "plan-verifier",
        false,
        vec![chat_row(
            CHAT_1,
            false,
            false,
            Some("settled"),
            Some(T0 + 500),
        )],
    );
    let mut r3 = base_dispatch(relay_id, "plan-verifier");
    r3.issue = None;
    r3.root_session = None;
    r3.subject = "[CHX-224] 方案审校 plan-r2".to_string();
    r3.body = "- handoff plan-r2".to_string();
    r3.expected_hop = Some(2);
    r3.expected_inst = Some(inst.clone());
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CHAT_2), T0 + 2_000),
        &r3,
        &tr,
    )
    .unwrap();

    // Hop 4: plan-verifier -> alyse (plan-r2) — closes hop 3 with plan-verify-r2.md
    tr.set_chats(
        "alyse",
        false,
        vec![chat_row(
            CHAT_2,
            false,
            false,
            Some("settled"),
            Some(T0 + 1_500),
        )],
    );
    let mut r4 = base_dispatch(relay_id, "alyse");
    r4.issue = None;
    r4.root_session = None;
    r4.subject = "[CHX-224] 方案定稿 plan-r2".to_string();
    r4.body = "- handoff alyse plan-r2".to_string();
    r4.expected_hop = Some(3);
    r4.expected_inst = Some(inst.clone());
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 3_000),
        &r4,
        &tr,
    )
    .unwrap();

    // Hop 4 pauses WITHOUT --reason (F23 must persist "other") and records alyse-note-r2.md
    run_pause(
        &env_at(&home, &sd, &bots, Some(CHAT_2), T0 + 4_000),
        &TerminalReq {
            relay_id: relay_id.to_string(),
            subject: Some("paused".to_string()),
            reason: None,
            body: Some("- alyse pause body".to_string()),
            silent: false,
            from_chat: None,
            expected_hop: Some(4),
            expected_inst: Some(inst.clone()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();

    // Hop 5: coordinator resumes -> developer (r1) with coordinator body (MUST NOT overwrite hop 4 summary!)
    tr.push_auto_ok("a5", "r5", "dispatched", CHAT_1);
    let mut r5 = base_dispatch(relay_id, "developer");
    r5.issue = None;
    r5.root_session = None;
    r5.subject = "[CHX-224] 编码实施 r1".to_string();
    r5.body = "- COORDINATOR_RESUME_CARD_DO_NOT_OVERWRITE_HOP4".to_string();
    r5.expected_hop = Some(4);
    r5.expected_inst = Some(inst.clone());
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 5_000),
        &r5,
        &tr,
    )
    .unwrap();

    // Hop 6: developer -> reviewer (R1) — closes hop 5 with dev-r1.md
    tr.push_auto_ok("a6", "r6", "dispatched", CHAT_2);
    let mut r6 = base_dispatch(relay_id, "reviewer");
    r6.issue = None;
    r6.root_session = None;
    r6.subject = "[CHX-224] 代码审查交接 R1".to_string();
    r6.body = "- handoff reviewer R1".to_string();
    r6.expected_hop = Some(5);
    r6.expected_inst = Some(inst.clone());
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 6_000),
        &r6,
        &tr,
    )
    .unwrap();

    // Hop 7: reviewer -> alyse (review-R1) — closes hop 6 with review-r1.md
    let mut r7 = base_dispatch(relay_id, "alyse");
    r7.issue = None;
    r7.root_session = None;
    r7.subject = "[CHX-224] 三方核验 review-R1".to_string();
    r7.body = "- handoff alyse review-R1".to_string();
    r7.expected_hop = Some(6);
    r7.expected_inst = Some(inst.clone());
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CHAT_2), T0 + 7_000),
        &r7,
        &tr,
    )
    .unwrap();

    // Hop 8: alyse -> plan-verifier (fix-r1) — closes hop 7 with alyse-note-review-r1.md
    let mut r8 = base_dispatch(relay_id, "plan-verifier");
    r8.issue = None;
    r8.root_session = None;
    r8.subject = "[CHX-224] 修复方案审校 fix-r1".to_string();
    r8.body = "- handoff fix-r1".to_string();
    r8.expected_hop = Some(7);
    r8.expected_inst = Some(inst.clone());
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CHAT_2), T0 + 8_000),
        &r8,
        &tr,
    )
    .unwrap();

    // Complete hop 8 — closes 3rd appearance of plan-verifier with fix-verify-r1.md (NOT plan-verify-r1.md!)
    run_complete(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 9_000),
        &TerminalReq {
            relay_id: relay_id.to_string(),
            subject: Some("fix verified".to_string()),
            reason: Some("ok".to_string()),
            body: Some("- complete fallback".to_string()),
            silent: false,
            from_chat: None,
            expected_hop: Some(8),
            expected_inst: Some(inst.clone()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();

    // Delete staging dir and purge relay file -> verify all persisted summaries & omitted-reason pause survive!
    fs::remove_dir_all(&stg).unwrap();
    let _ = format_history_segment_filename(relay_id, &inst, 1);
    run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 10_000),
        &ClearReq {
            relay_id: relay_id.to_string(),
            purge: true,
            force: false,
            reason: None,
            dry_run: false,
        },
        &tr,
    )
    .unwrap();

    let segs = read_history_segments_readonly(&sd);
    let merged = merge_events_by_key(&segs, &inst);
    assert!(
        merged[&format!("{inst}:1:hop")]
            .summary
            .iter()
            .any(|s| s.contains("PLAN_VERIFY_R1_EXACT"))
    );
    assert!(
        merged[&format!("{inst}:2:hop")]
            .summary
            .iter()
            .any(|s| s.contains("ALYSE_PLAN_R1_EXACT"))
    );
    assert!(
        merged[&format!("{inst}:3:hop")]
            .summary
            .iter()
            .any(|s| s.contains("PLAN_VERIFY_R2_EXACT"))
    );
    let hop4 = &merged[&format!("{inst}:4:hop")];
    assert!(
        hop4.summary
            .iter()
            .any(|s| s.contains("ALYSE_PLAN_R2_EXACT"))
    );
    assert!(
        !hop4
            .summary
            .iter()
            .any(|s| s.contains("COORDINATOR_RESUME_CARD"))
    );
    assert_eq!(hop4.reason, Some(PauseReasonV1::Other));
    assert_eq!(
        merged[&format!("{inst}:4:pause")].reason,
        Some(PauseReasonV1::Other)
    );
    assert!(
        merged[&format!("{inst}:5:hop")]
            .summary
            .iter()
            .any(|s| s.contains("DEV_R1_EXACT"))
    );
    assert!(
        merged[&format!("{inst}:6:hop")]
            .summary
            .iter()
            .any(|s| s.contains("REVIEW_R1_EXACT"))
    );
    assert!(
        merged[&format!("{inst}:7:hop")]
            .summary
            .iter()
            .any(|s| s.contains("ALYSE_REVIEW_R1_EXACT"))
    );
    let hop8 = &merged[&format!("{inst}:8:hop")];
    assert!(
        hop8.summary
            .iter()
            .any(|s| s.contains("FIX_VERIFY_R1_EXACT"))
    );
    assert!(
        !hop8
            .summary
            .iter()
            .any(|s| s.contains("PLAN_VERIFY_R1_EXACT"))
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn h07_non_purge_clear_outcomes_marker_ordering_and_shared_redaction_vectors() {
    use orca_bot_watchdog::relay_history::{
        HistorySyncKind, redact_secrets, sanitize_truncated, sync_relay_history_under_lock,
    };
    let (home, sd, bots) = setup_dirs("rh-h07");
    let tr = MockTransport::default();

    // 1) Non-purge clear on active relay -> hop keeps Canceled (no handed_off_at_ms), Recovery preserves Canceled
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let out1 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R-CLR-CANCEL", "developer"),
        &tr,
    )
    .unwrap();
    let inst1 = out1.json["chainInstanceId"].as_str().unwrap().to_string();
    run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1_000),
        &ClearReq {
            relay_id: "R-CLR-CANCEL".to_string(),
            purge: false,
            force: false,
            reason: Some("aborted_by_user".to_string()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();
    let store = RelayStore::open_writable(&sd, &home).unwrap();
    let rec1 = store.read_relay("R-CLR-CANCEL").unwrap().unwrap();
    assert_eq!(
        rec1.hops[0].handed_off_at_ms, None,
        "Cleared must NOT stamp handed_off_at_ms"
    );
    // Second Recovery sync must preserve Canceled (NOT flip to Completed!)
    sync_relay_history_under_lock(&store, &rec1, HistorySyncKind::Recovery, T0 + 2_000).unwrap();
    let merged1 = merge_events_by_key(&read_history_segments_readonly(&sd), &inst1);
    assert_eq!(
        merged1[&format!("{inst1}:1:hop")].outcome,
        RelayOutcomeV1::Canceled
    );

    // 2) clear --force when history write fails -> must NOT create cleanup marker; when marker fails -> observable warning
    tr.push_auto_ok("a2", "r2", "dispatched", CHAT_2);
    let out2 = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 3_000),
        &base_dispatch("R-CLR-MARKER", "developer"),
        &tr,
    )
    .unwrap();
    let inst2 = out2.json["chainInstanceId"].as_str().unwrap().to_string();
    let mut rec2 = store.read_relay("R-CLR-MARKER").unwrap().unwrap();
    rec2.pending_op = Some(PendingRelayOp {
        op_kind: PendingOpKind::DispatchAutomationNew,
        expected_hop_seq: 2,
        from_role: "developer".to_string(),
        from_chat_id: Some(CHAT_2.to_string()),
        to_bot: Some("reviewer".to_string()),
        target_chat_id: None,
        subject: "pending".to_string(),
        terminal_reason: None,
        envelope_sha256: "a".repeat(64),
        started_at_ms: T0 + 3_500,
        baseline_turn_at_ms: None,
        baseline_turn_state: None,
        server_request_id: None,
        automation_id: Some("auto_f13_test".to_string()),
        automation_run_id: Some("run_f13_test".to_string()),
        stage: PendingOpStage::ExternalInFlight,
    });
    store.write_relay(&rec2).unwrap();

    // Corrupt existing history segment for R-CLR-MARKER so clear --force fails before writing marker
    let bad_seg = sd
        .join("history")
        .join(format!("R-CLR-MARKER__{inst2}__0001.json"));
    fs::write(&bad_seg, b"{not valid json").unwrap();
    let err = run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 4_000),
        &ClearReq {
            relay_id: "R-CLR-MARKER".to_string(),
            purge: true,
            force: true,
            reason: Some("force_fail".to_string()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap_err();
    assert_eq!(err.exit_code, 3);
    assert!(
        store.list_cleanup_marker_names().unwrap().is_empty(),
        "failed clear --force must NOT write cleanup marker"
    );
    // Remove corrupt file; replace cleanup marker path with a directory so marker write fails after commit
    fs::remove_file(&bad_seg).unwrap();
    fs::create_dir_all(sd.join("automation_cleanup/auto_f13_test.json")).unwrap();
    let ok_warn = run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 5_000),
        &ClearReq {
            relay_id: "R-CLR-MARKER".to_string(),
            purge: true,
            force: true,
            reason: Some("force_ok".to_string()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();
    assert_eq!(ok_warn.json["cleanupMarkerWarning"], true);

    // 3) Shared redaction vectors (F3 / B1)
    let r_short = redact_secrets(r#"password="1234" api_key='ab' DB_PASSWORD=xyz"#);
    assert!(!r_short.contains("1234") && !r_short.contains("'ab'") && !r_short.contains("xyz"));
    let r_quoted =
        redact_secrets(r#"token="my secret, with \"escaped\" quote" secret="unclosed tail value"#);
    assert!(
        !r_quoted.contains("my secret")
            && !r_quoted.contains("escaped")
            && !r_quoted.contains("unclosed tail")
    );
    let r_exempt = redact_secrets(r#"api_key=null password=true token=false secret=none"#);
    assert_eq!(
        r_exempt,
        r#"api_key=null password=true token=false secret=none"#
    );
    let r_quoted_lit = redact_secrets(r#"password="null" token="true""#);
    assert!(!r_quoted_lit.contains("\"null\"") && !r_quoted_lit.contains("\"true\""));
    let r_auth = redact_secrets("Authorization: Basic dXNlcjpwYXNz123 Bearer shorttok");
    assert!(!r_auth.contains("dXNlcjpwYXNz123") && !r_auth.contains("shorttok"));
    assert!(r_auth.contains("Basic [REDACTED]") && r_auth.contains("Bearer [REDACTED]"));
    // Idempotence
    let once = redact_secrets(r#"api_key="s3cr3t" Bearer tok123"#);
    assert_eq!(redact_secrets(&once), once);
    // Truncation must never cut mid-[REDACTED]
    let trunc = sanitize_truncated("prefix password=secretval", 14);
    assert!(!trunc.contains("[REDAC") || trunc.contains("[REDACTED]"));
    assert!(!trunc.contains("secretval"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn h08a_strict_segment_validation_and_corrupt_fail_closed() {
    use std::os::unix::fs::PermissionsExt;
    let (home, sd, bots) = setup_dirs("rh-h08a");
    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let out = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R-STRICT", "developer"),
        &tr,
    )
    .unwrap();
    let inst = out.json["chainInstanceId"].as_str().unwrap().to_string();
    let hdir = sd.join("history");
    let seg1_path = hdir.join(format!("R-STRICT__{inst}__0001.json"));
    let orig = fs::read(&seg1_path).unwrap();

    // Case 1: segment > 65,536 bytes
    fs::write(&seg1_path, vec![b' '; MAX_HISTORY_SEGMENT_BYTES + 10]).unwrap();
    let err = run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1_000),
        &ClearReq {
            relay_id: "R-STRICT".to_string(),
            purge: true,
            force: false,
            reason: None,
            dry_run: false,
        },
        &tr,
    )
    .unwrap_err();
    assert_eq!(err.exit_code, 3);
    assert!(sd.join("relays/R-STRICT.json").exists());

    // Case 2: mode != 0600 (0644)
    fs::write(&seg1_path, &orig).unwrap();
    fs::set_permissions(&seg1_path, fs::Permissions::from_mode(0o644)).unwrap();
    let err2 = run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1_000),
        &ClearReq {
            relay_id: "R-STRICT".to_string(),
            purge: true,
            force: false,
            reason: None,
            dry_run: false,
        },
        &tr,
    )
    .unwrap_err();
    assert_eq!(err2.exit_code, 3);
    fs::set_permissions(&seg1_path, fs::Permissions::from_mode(0o600)).unwrap();

    // Case 3: non-canonical filename with same prefix
    let bad_name = hdir.join(format!("R-STRICT__{inst}__extra.json"));
    fs::write(&bad_name, &orig).unwrap();
    fs::set_permissions(&bad_name, fs::Permissions::from_mode(0o600)).unwrap();
    let err3 = run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1_000),
        &ClearReq {
            relay_id: "R-STRICT".to_string(),
            purge: true,
            force: false,
            reason: None,
            dry_run: false,
        },
        &tr,
    )
    .unwrap_err();
    assert_eq!(err3.exit_code, 3);
    fs::remove_file(&bad_name).unwrap();

    // Case 4: segment gap (0001 + 0003 missing 0002)
    let mut seg3: orca_bot_watchdog::relay_history::RelayHistorySegmentV1 =
        serde_json::from_slice(&orig).unwrap();
    seg3.segment = 3;
    let seg3_path = hdir.join(format!("R-STRICT__{inst}__0003.json"));
    fs::write(&seg3_path, serde_json::to_vec(&seg3).unwrap()).unwrap();
    fs::set_permissions(&seg3_path, fs::Permissions::from_mode(0o600)).unwrap();
    let err4 = run_clear(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 1_000),
        &ClearReq {
            relay_id: "R-STRICT".to_string(),
            purge: true,
            force: false,
            reason: None,
            dry_run: false,
        },
        &tr,
    )
    .unwrap_err();
    assert_eq!(err4.exit_code, 3);
    assert!(sd.join("relays/R-STRICT.json").exists());

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn h08b_reverse_migration_write_failure_retry_and_eviction_progress() {
    use orca_bot_watchdog::relay_history::{
        HISTORY_SCHEMA_VERSION, HistorySyncKind, MAX_HISTORY_SEGMENTS_PER_INSTANCE,
        RelayHistorySegmentV1, format_history_segment_filename, sync_relay_history_under_lock,
        sync_relay_history_with_write_hook,
    };
    use std::os::unix::fs::PermissionsExt;

    let (home, sd, bots) = setup_dirs("rh-h08b");
    let tr = MockTransport::default();
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let out = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R-MIGRATE", "developer"),
        &tr,
    )
    .unwrap();
    let inst = out.json["chainInstanceId"].as_str().unwrap().to_string();
    let store = RelayStore::open_writable(&sd, &home).unwrap();
    let rec = store.read_relay("R-MIGRATE").unwrap().unwrap();

    // Craft seg1 right near 65,536 bytes (within 20 bytes) with 3 events so metadata growth forces migration to seg2
    let hdir = sd.join("history");
    let seg1_path = hdir.join(format_history_segment_filename("R-MIGRATE", &inst, 1));
    let mut seg1: RelayHistorySegmentV1 =
        serde_json::from_slice(&fs::read(&seg1_path).unwrap()).unwrap();
    seg1.project = String::new();
    let base_ev = seg1.events[0].clone();
    while serde_json::to_vec(&seg1).unwrap().len() + 2_200 < MAX_HISTORY_SEGMENT_BYTES {
        let mut e = base_ev.clone();
        let idx = seg1.events.len() as u32 + 100;
        e.event_key = format!("{inst}:{idx}:hop");
        e.hop = idx;
        e.summary = vec!["X".repeat(160); 6];
        seg1.events.push(e);
    }
    // Pad the last synthetic event so total size is within 15 bytes of 65,536
    let cur_len = serde_json::to_vec(&seg1).unwrap().len();
    let gap = MAX_HISTORY_SEGMENT_BYTES.saturating_sub(cur_len);
    if gap > 20 {
        let mut e = base_ev.clone();
        e.event_key = format!("{inst}:999:hop");
        e.hop = 999;
        e.summary = vec!["P".repeat(gap.saturating_sub(240).min(150))];
        seg1.events.push(e);
    }
    while serde_json::to_vec(&seg1).unwrap().len() + 12 < MAX_HISTORY_SEGMENT_BYTES {
        if let Some(last) = seg1.events.last_mut() {
            last.subject.push('a');
        }
    }
    let orig_bytes = serde_json::to_vec(&seg1).unwrap();
    assert!(orig_bytes.len() <= MAX_HISTORY_SEGMENT_BYTES);
    assert!(MAX_HISTORY_SEGMENT_BYTES - orig_bytes.len() <= 20);
    fs::write(&seg1_path, &orig_bytes).unwrap();
    fs::set_permissions(&seg1_path, fs::Permissions::from_mode(0o600)).unwrap();

    // Sync via Recovery with longer project name and no hop event deltas -> metadata growth alone
    // forces finalize_last_segment_metadata to migrate seg 1's tail event to seg 2 (dirty = {0, 1}).
    // Inject failure on 2nd write (source seg 1) and assert receiving seg 2 was written FIRST!
    let mut rec_meta = rec.clone();
    rec_meta.hops.clear();
    rec_meta.project = Some("very-long-project-name-triggering-overflow".to_string());
    rec_meta.status = RelayStatus::Completed;
    rec_meta.updated_at_ms = T0 + 5_000;
    let mut write_order = Vec::new();
    let res = sync_relay_history_with_write_hook(
        &store,
        &rec_meta,
        HistorySyncKind::Recovery,
        T0 + 5_000,
        |fname| {
            write_order.push(fname.to_string());
            if write_order.len() == 2 {
                return Err("injected_source_write_fail".to_string());
            }
            Ok(())
        },
    );
    assert!(res.is_err());
    assert_eq!(write_order.len(), 2);
    assert!(
        write_order[0].ends_with("__0002.json"),
        "receiving seg 2 must be written FIRST, got {write_order:?}"
    );
    assert!(
        write_order[1].ends_with("__0001.json"),
        "source seg 1 must be written SECOND, got {write_order:?}"
    );
    // On-disk seg 1 + seg 2 both exist and lose ZERO events; retry converges cleanly
    let after_fail = read_history_segments_readonly(&sd);
    assert_eq!(after_fail.iter().filter(|s| s.inst == inst).count(), 2);
    sync_relay_history_under_lock(&store, &rec_meta, HistorySyncKind::Recovery, T0 + 5_000)
        .unwrap();

    // Part 2: 16 segments full, all remaining items Terminal except protected pos==0 -> must return Err instead of evicting pos==0!
    let inst_full = "abcdef0123456789";
    for s in 1..=MAX_HISTORY_SEGMENTS_PER_INSTANCE {
        let mut seg = RelayHistorySegmentV1 {
            schema_version: HISTORY_SCHEMA_VERSION,
            relay_id: "R-CAP16".to_string(),
            inst: inst_full.to_string(),
            segment: s,
            project: "p".to_string(),
            issue: "CHX-9".to_string(),
            root_session_id: CALLER_ID.to_string(),
            outcome: SegmentOutcomeV1::Active,
            updated_at_ms: T0,
            events: Vec::new(),
        };
        if s == MAX_HISTORY_SEGMENTS_PER_INSTANCE {
            // Put pos==0 as the target hop event, and fill rest with Terminal events near 64 KiB
            let mut h0 = base_ev.clone();
            h0.relay_id = "R-CAP16".to_string();
            h0.inst = inst_full.to_string();
            h0.event_key = format!("{inst_full}:1:hop");
            h0.hop = 1;
            seg.events.push(h0);
            let mut idx = 10u32;
            while serde_json::to_vec(&seg).unwrap().len() + 1_400 < MAX_HISTORY_SEGMENT_BYTES {
                let mut t = base_ev.clone();
                t.relay_id = "R-CAP16".to_string();
                t.inst = inst_full.to_string();
                t.event_key = format!("{inst_full}:{idx}:terminal");
                t.event_type = RelayHistoryEventTypeV1::Terminal;
                t.hop = idx;
                t.summary = vec!["T".repeat(160); 6];
                seg.events.push(t);
                idx += 1;
            }
            // Pad last Terminal event so seg 16 is within 100 B of 65,536 B
            while serde_json::to_vec(&seg).unwrap().len() + 100 < MAX_HISTORY_SEGMENT_BYTES {
                if let Some(last) = seg.events.last_mut() {
                    last.summary.push("Q".repeat(80));
                }
            }
        }
        let p = hdir.join(format_history_segment_filename("R-CAP16", inst_full, s));
        fs::write(&p, serde_json::to_vec(&seg).unwrap()).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut rec_cap = rec.clone();
    rec_cap.relay_id = "R-CAP16".to_string();
    rec_cap.chain_instance_id = inst_full.to_string();
    rec_cap.issue = "CHX-9".to_string();
    let long_body = (1..=6)
        .map(|i| format!("- {i}: {}", "Z".repeat(150)))
        .collect::<Vec<_>>()
        .join("\n");
    let cap_err = sync_relay_history_under_lock(
        &store,
        &rec_cap,
        HistorySyncKind::Complete {
            reason: Some("done"),
            body: Some(&long_body),
        },
        T0 + 6_000,
    );
    assert!(
        cap_err.is_err(),
        "exhausted segment 16 with only Terminal + protected pos==0 must fail closed"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn h08c_two_phase_gc_preserves_business_ts_and_paused_over_500_cap() {
    use orca_bot_watchdog::relay_history::{
        HISTORY_SCHEMA_VERSION, MAX_HISTORY_INSTANCES, RelayHistorySegmentV1,
        format_history_segment_filename,
    };
    use orca_bot_watchdog::relay_model::RELAY_TERMINAL_GC_TTL_MS;
    use std::os::unix::fs::PermissionsExt;

    let (home, sd, bots) = setup_dirs("rh-h08c");
    let tr = MockTransport::default();
    let paused_ts = T0;
    let completed_ts = T0 + 10_000;
    let gc_now = T0 + RELAY_TERMINAL_GC_TTL_MS + 1_000_000; // > 72h, < 90d

    // 1) Create an older paused chain (72h+ old at gc_now)
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let out_p = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), paused_ts),
        &base_dispatch("R-OLD-PAUSE", "developer"),
        &tr,
    )
    .unwrap();
    let inst_p = out_p.json["chainInstanceId"].as_str().unwrap().to_string();
    run_pause(
        &env_at(&home, &sd, &bots, Some(CHAT_1), paused_ts + 500),
        &TerminalReq {
            relay_id: "R-OLD-PAUSE".to_string(),
            subject: Some("paused".to_string()),
            reason: Some("pr_ready_for_merge".to_string()),
            body: None,
            silent: true,
            from_chat: None,
            expected_hop: Some(1),
            expected_inst: Some(inst_p.clone()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();

    // 2) Create a newer completed chain (also > 72h old at gc_now, but newer than R-OLD-PAUSE!)
    tr.push_auto_ok("a2", "r2", "dispatched", CHAT_2);
    let out_c = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), completed_ts),
        &base_dispatch("R-NEW-COMP", "reviewer"),
        &tr,
    )
    .unwrap();
    let inst_c = out_c.json["chainInstanceId"].as_str().unwrap().to_string();
    run_complete(
        &env_at(&home, &sd, &bots, Some(CHAT_2), completed_ts + 500),
        &TerminalReq {
            relay_id: "R-NEW-COMP".to_string(),
            subject: Some("done".to_string()),
            reason: Some("ok".to_string()),
            body: None,
            silent: true,
            from_chat: None,
            expected_hop: Some(1),
            expected_inst: Some(inst_c.clone()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();

    // 3) Seed > 500 newer completed history instances + 1 corrupt instance + 1 locked instance
    let hdir = sd.join("history");
    for i in 0..(MAX_HISTORY_INSTANCES + 5) {
        let rid = format!("R-HIST-{i:04}");
        let inst = format!("{i:016x}");
        let seg = RelayHistorySegmentV1 {
            schema_version: HISTORY_SCHEMA_VERSION,
            relay_id: rid.clone(),
            inst: inst.clone(),
            segment: 1,
            project: "mochan-skills".to_string(),
            issue: format!("CHX-{i}"),
            root_session_id: CALLER_ID.to_string(),
            outcome: SegmentOutcomeV1::Completed,
            updated_at_ms: completed_ts + 100_000 + (i as u64) * 10,
            events: Vec::new(),
        };
        let p = hdir.join(format_history_segment_filename(&rid, &inst, 1));
        fs::write(&p, serde_json::to_vec(&seg).unwrap()).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
    }
    // Corrupt segment must NEVER be assigned updated_at_ms=0 and evicted
    let corrupt_path = hdir.join("R-CORRUPT__deadbeef01234567__0001.json");
    fs::write(&corrupt_path, b"not-json").unwrap();
    fs::set_permissions(&corrupt_path, fs::Permissions::from_mode(0o600)).unwrap();

    // Run real two-phase run_gc
    run_gc(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), gc_now),
        &GcReq { dry_run: false },
        &tr,
    )
    .unwrap();

    // Phase 1 removed both 72h relay files
    assert!(!sd.join("relays/R-OLD-PAUSE.json").exists());
    assert!(!sd.join("relays/R-NEW-COMP.json").exists());
    // Corrupt file survived untouched
    assert!(
        corrupt_path.exists(),
        "corrupt history segment must NOT be evicted"
    );

    let segs = read_history_segments_readonly(&sd);
    // Paused chain MUST survive > 500 cap AND keep its original business timestamp (NOT gc_now!)
    let p_seg = segs
        .iter()
        .find(|s| s.inst == inst_p)
        .expect("paused chain must be exempt from 500 cap");
    assert_eq!(p_seg.outcome, SegmentOutcomeV1::Paused);
    assert_eq!(
        p_seg.updated_at_ms,
        paused_ts + 500,
        "Recovery backfill must preserve original business timestamp"
    );
    // Older completed chain (R-NEW-COMP) had older business ts than R-HIST-*, so it gets evicted or stays older than R-HIST-*
    assert!(
        segs.iter().all(|s| s.updated_at_ms < gc_now),
        "no history segment timestamp may be polluted with gc_now"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn h09_pause_zero_receipt_leak_both_paths_and_status_kv_trace_filtering() {
    use orca_bot_watchdog::relay_history::extract_summary_bullets;

    // Part A: extract_summary_bullets strips standalone status codes, machine receipt KVs, and trailing --- trace
    let noisy_body = "\
INSTALLED_PENDING_ACCEPTANCE
- PR: https://github.com/org/repo/pull/99
- Merge Commit: abcdef1
- Merged At: 2027-01-02T01:00:00Z
- Owner Confirmation: yes
- 本机重装已完成，核心功能已就绪，请直接在右侧栏核验体验。
- 同步修复了状态圆点与增删行数统计展示。
---
- 留痕：HEAD=abcdef1 Local Checks PASS
- 工程留痕：Target Acceptance PENDING
";
    let bullets = extract_summary_bullets(Some(noisy_body), "[CHX-226] 发版重装");
    assert_eq!(
        bullets,
        vec![
            "本机重装已完成，核心功能已就绪，请直接在右侧栏核验体验。",
            "同步修复了状态圆点与增删行数统计展示。",
        ],
        "must keep only human-readable conclusion bullets and strip status/KV/trace: {bullets:?}"
    );

    // Part B: live HistorySyncKind::Pause MUST NOT write previous hop receipt into coordinator pause summary,
    // while preserving the hop's own cleaned summary!
    let (home, sd, bots) = setup_dirs("rh-h09-live");
    let tr = MockTransport::default();
    let relay_id = "mochan-skills-CHX-226";
    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_1);
    let mut req1 = base_dispatch(relay_id, "shipper");
    req1.issue = Some("CHX-226".to_string());
    req1.subject = "[CHX-226] 合并并重装".to_string();
    req1.body = "- 合并代码并执行本机重装".to_string();
    let out1 = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req1, &tr).unwrap();
    let inst = out1.json["chainInstanceId"].as_str().unwrap().to_string();

    run_pause(
        &env_at(&home, &sd, &bots, Some(CHAT_1), T0 + 1_000),
        &TerminalReq {
            relay_id: relay_id.to_string(),
            subject: Some("等待线上验收".to_string()),
            reason: Some("installed_pending_acceptance".to_string()),
            body: Some(noisy_body.to_string()),
            silent: false,
            from_chat: None,
            expected_hop: Some(1),
            expected_inst: Some(inst.clone()),
            dry_run: false,
        },
        &tr,
    )
    .unwrap();

    let merged = merge_events_by_key(&read_history_segments_readonly(&sd), &inst);
    let hop1 = &merged[&format!("{inst}:1:hop")];
    assert!(
        hop1.summary
            .iter()
            .any(|s| s.contains("本机重装已完成，核心功能已就绪")),
        "hop1 must retain cleaned human summary: {:?}",
        hop1.summary
    );
    assert!(
        !hop1
            .summary
            .iter()
            .any(|s| s.contains("INSTALLED_PENDING_ACCEPTANCE")
                || s.contains("Merge Commit")
                || s.contains("留痕")),
        "hop1 must strip status/KV/trace noise: {:?}",
        hop1.summary
    );
    let pause1 = &merged[&format!("{inst}:1:pause")];
    assert_eq!(pause1.role, "coordinator");
    assert!(
        pause1.summary.is_empty(),
        "live Pause event must have empty summary (zero receipt leak): {:?}",
        pause1.summary
    );
    let _ = fs::remove_dir_all(&home);

    // Part C: historical backfill from hop.paused_reason MUST also emit empty pause summary while keeping hop summary!
    let (home2, sd2, bots2) = setup_dirs("rh-h09-backfill");
    fs::create_dir_all(&sd2).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sd2, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(sd2.join("history"), b"blocker").unwrap();
    let tr2 = MockTransport::default();
    tr2.push_auto_ok("b1", "br1", "dispatched", CHAT_1);
    let mut r_b1 = base_dispatch("R-H09-BF", "shipper");
    r_b1.issue = Some("CHX-226".to_string());
    r_b1.subject = "[CHX-226] 历史补建重装".to_string();
    let out_b1 = run_dispatch(
        &env_at(&home2, &sd2, &bots2, Some(CALLER_ID), T0),
        &r_b1,
        &tr2,
    )
    .unwrap();
    let inst_b = out_b1.json["chainInstanceId"].as_str().unwrap().to_string();
    run_pause(
        &env_at(&home2, &sd2, &bots2, Some(CHAT_1), T0 + 1_000),
        &TerminalReq {
            relay_id: "R-H09-BF".to_string(),
            subject: Some("paused".to_string()),
            reason: Some("installed_pending_acceptance".to_string()),
            body: Some(noisy_body.to_string()),
            silent: false,
            from_chat: None,
            expected_hop: Some(1),
            expected_inst: Some(inst_b.clone()),
            dry_run: false,
        },
        &tr2,
    )
    .unwrap();
    fs::remove_file(sd2.join("history")).unwrap();
    tr2.set_chats(
        "shipper",
        false,
        vec![chat_row(
            CHAT_1,
            false,
            false,
            Some("settled"),
            Some(T0 + 500),
        )],
    );
    let mut r_b2 = base_dispatch("R-H09-BF", "shipper");
    r_b2.issue = None;
    r_b2.root_session = None;
    r_b2.subject = "[CHX-226] 归档收尾".to_string();
    run_dispatch(
        &env_at(&home2, &sd2, &bots2, Some(CALLER_ID), T0 + 5_000),
        &r_b2,
        &tr2,
    )
    .unwrap();

    let merged_b = merge_events_by_key(&read_history_segments_readonly(&sd2), &inst_b);
    let pause_b = &merged_b[&format!("{inst_b}:1:pause")];
    assert_eq!(pause_b.role, "coordinator");
    assert!(
        pause_b.summary.is_empty(),
        "backfilled pause event must have empty summary: {:?}",
        pause_b.summary
    );
    let hop_b = &merged_b[&format!("{inst_b}:1:hop")];
    assert!(
        !hop_b.summary.is_empty(),
        "backfilled hop event must retain its own summary"
    );
    let _ = fs::remove_dir_all(&home2);
}

#[test]
fn h10_leading_hr_md_headings_and_explicit_trace_cut() {
    use orca_bot_watchdog::relay_history::extract_summary_bullets;

    // Shared RF-4 sample matching host-bridge: heading + status + KV + leading --- + body + trailing --- trace
    let shared_sample = "\
# [CHX-226] 发版摘要
INSTALLED_PENDING_ACCEPTANCE
- PR: https://github.com/org/repo/pull/99
- Merge Commit: abcdef1
---
已完成本机重装并验证基础面板渲染正常。

补充核对：所有历史卡片展开与滚动均工作正常。
---
- 工程留痕：HEAD=abcdef1 Local Checks PASS
";
    let bullets = extract_summary_bullets(Some(shared_sample), "[CHX-226] fallback");
    assert_eq!(
        bullets,
        vec![
            "已完成本机重装并验证基础面板渲染正常。",
            "补充核对：所有历史卡片展开与滚动均工作正常。",
        ],
        "leading --- before valid content must be skipped, headings stripped, trailing --- cut: {bullets:?}"
    );

    // Explicit trace header on line 1 (with Markdown ## prefix) MUST immediately break -> fallback_subject
    let first_line_trace = "\
## 工程留痕
本行位于显式留痕标题之后，绝不能作为正文保留。
";
    let trace_bullets = extract_summary_bullets(Some(first_line_trace), "[CHX-226] fallback_trace");
    assert_eq!(
        trace_bullets,
        vec!["[CHX-226] fallback_trace"],
        "first-line explicit trace header must break immediately and fall back to subject: {trace_bullets:?}"
    );

    // Pure noise + headings + horizontal rule MUST fall back to fallback_subject
    let all_noise = "\
# 标题
## 子标题
READY
- HEAD: abcdef1
---
***
";
    let noise_bullets = extract_summary_bullets(Some(all_noise), "[CHX-226] fallback_noise");
    assert_eq!(
        noise_bullets,
        vec!["[CHX-226] fallback_noise"],
        "all-noise body must fall back to subject: {noise_bullets:?}"
    );
}
