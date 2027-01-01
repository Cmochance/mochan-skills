//! Integration tests for CHX-195 PR 1/2 (`orca-bot-watchdog`):
//! - `turn_failed` & `settled_without_reply` detection, crash/ambiguous idempotent replay,
//!   compare-before-update stale request sealing, active GC lifetime protection, v1/config compat
//! - Threshold wait + Stage 1 wakeup retention (`has_pending_settled_checks`) + working/incomplete/Unavailable guards
//! - Correlation guards (stale failure rejection, cross-caller envelope block, `--all`-only settled chat)
//! - Stage 2 scan storm suppression + tail-only chunked scheduled sweep & cursor invariants
//! - `sqlite3` keyset pagination (`sequence > after_seq`), `-init /dev/null` isolation, and fail-closed guards

mod common;

use common::{
    CALLER_ID, CHAT_1, CHAT_2, MockInspector, MockObserver, MockOrca, TURN_AT, add_bot, handoff,
    make_agent, temp_home,
};
use orca_bot_watchdog::config::{CliArgs, CliCommand, WatchdogConfig, load_effective_config};
use orca_bot_watchdog::engine::run_tick;
use orca_bot_watchdog::fs_guard::VerifiedDir;
use orca_bot_watchdog::hash::deterministic_uuid_v4;
use orca_bot_watchdog::model::{
    BotChatRow, BotChatsResult, BotLastTurn, DeliveryChannel, DeliveryRecord, FrozenAlertPayload,
    IncidentKind, OpenBotRequest, OpenRequestsSnapshot, SettledWatch, WatchdogState,
};
use orca_bot_watchdog::orca_cli::{
    CliCallError, OrcaCliRunner, OrcaClient, SendCallResult, query_open_bot_requests_with_bin,
};
use orca_bot_watchdog::state_store::{load_state_readonly, save_state_atomic};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const CALLER_2: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const CHAT_3: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";

fn settled_chat(
    id: &str,
    at: u64,
    outcome: Option<&str>,
    last_asked: Option<String>,
) -> BotChatRow {
    BotChatRow {
        id: id.to_string(),
        home: false,
        closed: false,
        last_asked,
        last_turn: Some(BotLastTurn {
            state: "settled".to_string(),
            at: Some(at),
            outcome: outcome.map(String::from),
        }),
    }
}

fn open_req(
    seq: i64,
    caller: &str,
    msg_id: &str,
    target_chat: &str,
    created_at_ms: u64,
) -> OpenBotRequest {
    OpenBotRequest {
        sequence: seq,
        caller_session_id: caller.to_string(),
        message_id: msg_id.to_string(),
        target_chat_id: target_chat.to_string(),
        created_at_ms,
    }
}

fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[test]
fn turn_failed_and_settled_delivery_crash_ambiguous_retry_and_gc_lifetime() {
    let home = temp_home("chx195-turn-failed");
    add_bot(&home, "mochan-atlas-developer", "developer");

    // 5a. Backward-compat legacy config (without settled_unanswered_secs / max_bots_per_scheduled_sweep)
    let legacy_cfg_path = home.join(".config/orca-bot-watchdog/config.local.json");
    fs::create_dir_all(legacy_cfg_path.parent().unwrap()).unwrap();
    fs::write(
        &legacy_cfg_path,
        r#"{"poll_interval_secs": 60, "trusted_workspace_roots": ["~/alysechen/github"]}"#,
    )
    .unwrap();
    let cli = CliArgs {
        config_path: Some(legacy_cfg_path),
        state_dir: None,
        relay_state_dir: None,
        orca_bin: None,
        json: true,
        command: CliCommand::Status,
    };
    let loaded_cfg = load_effective_config(&cli, &home).expect("legacy config loads");
    assert_eq!(loaded_cfg.thresholds.settled_unanswered_secs, 120);
    assert_eq!(loaded_cfg.thresholds.max_bots_per_scheduled_sweep, 4);

    // 5b. Backward-compat v1 watchdog_state.json missing all 4 new fields
    let v1_json = r#"{
        "schema_version": 1,
        "last_full_reconcile_at_ms": 1000,
        "pending_reconcile": false,
        "last_seen_agent_updated_at": {},
        "tracked_turns": {},
        "deliveries": {}
    }"#;
    let parsed_v1: WatchdogState = serde_json::from_str(v1_json).expect("v1 state deserializes");
    assert_eq!(parsed_v1.bot_scan_cursor, 0);
    assert!(parsed_v1.chat_bot_cache.is_empty());
    assert!(!parsed_v1.has_pending_settled_checks);
    assert!(parsed_v1.settled_watches.is_empty());

    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);

    // 1. Single tick on settled + outcome: "failure" immediately triggers turn_failed!
    let t1 = TURN_AT;
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        10,
        CALLER_ID,
        "msg-1",
        CHAT_1,
        t1 - 5_000,
    )]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_1, t1, Some("failure"), None)],
            truncated: false,
        }),
    );
    let r1 = run_tick(&cfg, &orca, &insp, &obs, t1 + 10_000, false, false).unwrap();
    assert_eq!(r1.alerts_triggered, 1);
    assert_eq!(r1.alerts_delivered, 1);
    assert_eq!(orca.orch_sends.lock().unwrap().len(), 1);
    assert!(orca.orch_sends.lock().unwrap()[0].2.contains("turn_failed"));

    // 4. GC lifetime protection: >24h (+90_000_000 ms) AND >205 inactive deliveries while open request persists ->
    //    active settled delivery stays protected and produces ZERO duplicate alerts!
    let ekey1 = format!("{CHAT_1}:{t1}:turn_failed");
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        for i in 0..210u64 {
            st.deliveries.insert(
                format!("hist-{i}:{}:session_dropped", t1 + i),
                DeliveryRecord::Delivered {
                    channel: DeliveryChannel::OrchestrationSend,
                    receipt_id: Some(format!("h-{i}")),
                    updated_at_ms: t1 + 10_000 + i,
                },
            );
        }
        save_state_atomic(&dir, &st).unwrap();
    }
    let after_24h = t1 + 90_000_000;
    let r_gc_keep = run_tick(&cfg, &orca, &insp, &obs, after_24h, false, true).unwrap();
    assert_eq!(r_gc_keep.alerts_triggered, 0);
    assert_eq!(r_gc_keep.alerts_delivered, 0);
    let st_keep = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(
        st_keep.deliveries.contains_key(&ekey1),
        "active settled delivery must be immune to 24h/200 GC"
    );
    assert!(st_keep.settled_watches.contains_key(&ekey1));

    // Once request is replied (disappears from open_bot_requests), watch clears & after another >24h delivery is GC'd
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![]);
    let after_replied = after_24h + 60_000;
    run_tick(&cfg, &orca, &insp, &obs, after_replied, false, true).unwrap();
    let st_cleared = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(!st_cleared.settled_watches.contains_key(&ekey1));
    run_tick(
        &cfg,
        &orca,
        &insp,
        &obs,
        after_replied + 90_000_000,
        false,
        true,
    )
    .unwrap();
    let st_evicted = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(
        !st_evicted.deliveries.contains_key(&ekey1),
        "inactive settled delivery should be evicted after >24h"
    );

    // 2a. Crash-after-persist / before-first-send replay (bound open request msg-20)
    orca.orch_sends.lock().unwrap().clear();
    let t2 = TURN_AT + 200_000;
    let ekey2 = format!("{CHAT_2}:{t2}:turn_failed");
    let req_id2 = deterministic_uuid_v4("orca-bot-watchdog", &ekey2);
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.deliveries.insert(
            ekey2.clone(),
            DeliveryRecord::InFlight {
                channel: DeliveryChannel::OrchestrationSend,
                request_id: Some(req_id2.clone()),
                attempts: 1,
                ever_ambiguous: false,
                frozen: FrozenAlertPayload {
                    recipient: format!("orca_session_id:{CALLER_ID}"),
                    subject: "frozen".to_string(),
                    body: "frozen-body".to_string(),
                },
                source_key: None,
                updated_at_ms: t2 + 1_000,
            },
        );
        st.settled_watches.insert(
            ekey2.clone(),
            SettledWatch {
                bot_name: "developer".to_string(),
                chat_id: CHAT_2.to_string(),
                turn_at_ms: t2,
                kind: IncidentKind::TurnFailed,
                caller_session_id: CALLER_ID.to_string(),
                request_message_id: Some("msg-20".to_string()),
                active_condition: true,
                last_verified_at_ms: t2 + 1_000,
            },
        );
        save_state_atomic(&dir, &st).unwrap();
    }
    assert!(orca.orch_sends.lock().unwrap().is_empty());
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        20,
        CALLER_ID,
        "msg-20",
        CHAT_2,
        t2 - 1_000,
    )]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_2, t2, Some("failure"), None)],
            truncated: false,
        }),
    );
    let r_crash_replay = run_tick(&cfg, &orca, &insp, &obs, t2 + 5_000, false, false).unwrap();
    assert_eq!(r_crash_replay.alerts_delivered, 1);
    let sends = orca.orch_sends.lock().unwrap().clone();
    assert_eq!(sends.len(), 1);
    assert_eq!(
        sends[0].3, req_id2,
        "must reuse exact deterministic request_id"
    );

    // 2b. Ambiguous replay on fallback TurnFailed (NO open request, created from tracked open turn):
    //     next tick tracked_turns is already empty, yet settled_watches verifies & replays with same request_id!
    orca.orch_sends.lock().unwrap().clear();
    let t3 = TURN_AT + 400_000;
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![BotChatRow {
                id: CHAT_3.to_string(),
                home: false,
                closed: false,
                last_asked: Some(handoff(CALLER_ID, "handoff")),
                last_turn: Some(BotLastTurn {
                    state: "open".to_string(),
                    at: Some(t3),
                    outcome: None,
                }),
            }],
            truncated: false,
        }),
    );
    // Tick A: track open turn
    run_tick(&cfg, &orca, &insp, &obs, t3 + 1_000, false, true).unwrap();
    // Tick B: transitions to settled+failure with no open_bot_requests, first send returns Ambiguous
    orca.orch_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "runtime_timeout".to_string(),
            summary: "timeout".to_string(),
            server_request_id: None,
        });
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(
                CHAT_3,
                t3,
                Some("failure"),
                Some(handoff(CALLER_ID, "handoff")),
            )],
            truncated: false,
        }),
    );
    let r_amb = run_tick(&cfg, &orca, &insp, &obs, t3 + 10_000, false, true).unwrap();
    assert_eq!(r_amb.alerts_triggered, 1);
    assert_eq!(r_amb.alerts_delivered, 0);
    let st_amb = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(st_amb.tracked_turns.is_empty());
    let ekey3 = format!("{CHAT_3}:{t3}:turn_failed");
    assert!(st_amb.deliveries.get(&ekey3).unwrap().is_inflight());
    // Tick C: replays via settled_watches even though tracked_turns is empty!
    let r_replay3 = run_tick(&cfg, &orca, &insp, &obs, t3 + 20_000, false, false).unwrap();
    assert_eq!(r_replay3.alerts_delivered, 1);
    let sends3 = orca.orch_sends.lock().unwrap().clone();
    assert_eq!(sends3.len(), 2);
    assert_eq!(sends3[0].3, sends3[1].3, "must replay with same request_id");

    // 3a. Compare-before-update防误重放:
    //     InFlight bound to msg-30 disappears, and SAME caller sends NEW msg-31 within tat + 5_000 ->
    //     MUST seal immediately as DeliveryUncertain("settled_condition_cleared_or_replaced"), ZERO replay!
    orca.orch_sends.lock().unwrap().clear();
    let t4 = TURN_AT + 600_000;
    let ekey4 = format!("{CHAT_1}:{t4}:settled_without_reply");
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.deliveries.insert(
            ekey4.clone(),
            DeliveryRecord::InFlight {
                channel: DeliveryChannel::OrchestrationSend,
                request_id: Some(deterministic_uuid_v4("orca-bot-watchdog", &ekey4)),
                attempts: 1,
                ever_ambiguous: true,
                frozen: FrozenAlertPayload {
                    recipient: format!("orca_session_id:{CALLER_ID}"),
                    subject: "s".to_string(),
                    body: "b".to_string(),
                },
                source_key: None,
                updated_at_ms: t4 + 130_000,
            },
        );
        st.settled_watches.insert(
            ekey4.clone(),
            SettledWatch {
                bot_name: "developer".to_string(),
                chat_id: CHAT_1.to_string(),
                turn_at_ms: t4,
                kind: IncidentKind::SettledWithoutReply,
                caller_session_id: CALLER_ID.to_string(),
                request_message_id: Some("msg-30".to_string()),
                active_condition: true,
                last_verified_at_ms: t4 + 130_000,
            },
        );
        save_state_atomic(&dir, &st).unwrap();
    }
    // Original msg-30 gone; same caller sent brand-new msg-31 within t4 + 2_000!
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        31,
        CALLER_ID,
        "msg-31",
        CHAT_1,
        t4 + 2_000,
    )]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_1, t4, Some("success"), None)],
            truncated: false,
        }),
    );
    let r_seal = run_tick(&cfg, &orca, &insp, &obs, t4 + 140_000, false, false).unwrap();
    assert_eq!(r_seal.alerts_delivered, 0);
    assert!(orca.orch_sends.lock().unwrap().is_empty());
    let st_seal = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(matches!(
        st_seal.deliveries.get(&ekey4),
        Some(DeliveryRecord::DeliveryUncertain { reason, .. })
            if reason == "settled_condition_cleared_or_replaced"
    ));

    // 3b. Fallback TurnFailed (request_message_id: None) with conflicting envelope -> seals immediately!
    let t5 = TURN_AT + 800_000;
    let ekey5 = format!("{CHAT_2}:{t5}:turn_failed");
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.deliveries.insert(
            ekey5.clone(),
            DeliveryRecord::InFlight {
                channel: DeliveryChannel::OrchestrationSend,
                request_id: Some(deterministic_uuid_v4("orca-bot-watchdog", &ekey5)),
                attempts: 1,
                ever_ambiguous: true,
                frozen: FrozenAlertPayload {
                    recipient: format!("orca_session_id:{CALLER_ID}"),
                    subject: "s".to_string(),
                    body: "b".to_string(),
                },
                source_key: None,
                updated_at_ms: t5 + 1_000,
            },
        );
        st.settled_watches.insert(
            ekey5.clone(),
            SettledWatch {
                bot_name: "developer".to_string(),
                chat_id: CHAT_2.to_string(),
                turn_at_ms: t5,
                kind: IncidentKind::TurnFailed,
                caller_session_id: CALLER_ID.to_string(),
                request_message_id: None,
                active_condition: true,
                last_verified_at_ms: t5 + 1_000,
            },
        );
        save_state_atomic(&dir, &st).unwrap();
    }
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(
                CHAT_2,
                t5,
                Some("failure"),
                Some(handoff(CALLER_2, "handoff")),
            )],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, t5 + 10_000, false, false).unwrap();
    assert!(orca.orch_sends.lock().unwrap().is_empty());
    let st_seal5 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(matches!(
        st_seal5.deliveries.get(&ekey5),
        Some(DeliveryRecord::DeliveryUncertain { reason, .. })
            if reason == "settled_condition_cleared_or_replaced"
    ));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn settled_without_reply_waits_threshold_keeps_stage1_awake_and_ignores_replied() {
    let home = temp_home("chx195-unanswered");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);
    let ws = home
        .join(".orca/bots/mochan-atlas-developer")
        .to_string_lossy()
        .to_string();

    let t0 = TURN_AT;
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        1,
        CALLER_ID,
        "msg-unans-1",
        CHAT_1,
        t0 - 2_000,
    )]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_1, t0, Some("success"), None)],
            truncated: false,
        }),
    );

    // 1. At T0 + 60s (< 120s threshold): 0 alerts, has_pending_settled_checks == true
    let r1 = run_tick(&cfg, &orca, &insp, &obs, t0 + 60_000, false, false).unwrap();
    assert_eq!(r1.alerts_triggered, 0);
    let st1 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(st1.has_pending_settled_checks);

    // 2a. At T0 + 125s with UNCHANGED DB but agent still "working":
    //     MUST NOT short-circuit Stage 1, 0 alerts, keeps has_pending_settled_checks == true
    *orca.agents.lock().unwrap() = vec![make_agent(CHAT_1, &ws, "working", t0 + 60_000)];
    let r_working = run_tick(&cfg, &orca, &insp, &obs, t0 + 125_000, false, false).unwrap();
    assert!(r_working.skipped.is_none(), "Stage 1 must stay awake");
    assert_eq!(r_working.alerts_triggered, 0);
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .has_pending_settled_checks
    );

    // 2b. Truncated agent_list (!snap_complete) while idle -> 0 alerts, keeps has_pending_settled_checks == true
    *orca.agents.lock().unwrap() = vec![make_agent(CHAT_1, &ws, "idle", t0 + 126_000)];
    *orca.agent_list_truncated.lock().unwrap() = true;
    let r_trunc = run_tick(&cfg, &orca, &insp, &obs, t0 + 130_000, false, false).unwrap();
    assert!(r_trunc.skipped.is_none());
    assert_eq!(r_trunc.alerts_triggered, 0);
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .has_pending_settled_checks
    );

    // 2c. open_bot_requests temporarily Unavailable -> 0 alerts, keeps has_pending_settled_checks == true
    *orca.agent_list_truncated.lock().unwrap() = false;
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Unavailable;
    let r_unavail = run_tick(&cfg, &orca, &insp, &obs, t0 + 135_000, false, false).unwrap();
    assert!(r_unavail.skipped.is_none());
    assert_eq!(r_unavail.alerts_triggered, 0);
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .has_pending_settled_checks
    );

    // 2d. Snapshot complete + Authoritative + idle (even with unchanged DB!) -> triggers 1 settled_without_reply!
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        1,
        CALLER_ID,
        "msg-unans-1",
        CHAT_1,
        t0 - 2_000,
    )]);
    let r_fire = run_tick(&cfg, &orca, &insp, &obs, t0 + 140_000, false, false).unwrap();
    assert!(r_fire.skipped.is_none());
    assert_eq!(r_fire.alerts_triggered, 1);
    assert_eq!(r_fire.alerts_delivered, 1);
    assert!(
        orca.orch_sends.lock().unwrap()[0]
            .2
            .contains("settled_without_reply")
    );

    // 3. Missing (None) or unknown outcome ("cancelled") must NEVER trigger settled_without_reply
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![
        open_req(2, CALLER_ID, "msg-none", CHAT_2, t0 - 2_000),
        open_req(3, CALLER_ID, "msg-unk", CHAT_3, t0 - 2_000),
    ]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![
                settled_chat(CHAT_2, t0, None, None),
                settled_chat(CHAT_3, t0, Some("cancelled"), None),
            ],
            truncated: false,
        }),
    );
    let r_ign = run_tick(&cfg, &orca, &insp, &obs, t0 + 200_000, false, true).unwrap();
    assert_eq!(r_ign.alerts_triggered, 0);

    // 4. Once replied (open_requests empty) -> 0 alerts, clears has_pending_settled_checks, next tick idle_unchanged!
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_1, t0, Some("success"), None)],
            truncated: false,
        }),
    );
    let r_clear = run_tick(&cfg, &orca, &insp, &obs, t0 + 260_000, false, true).unwrap();
    assert_eq!(r_clear.alerts_triggered, 0);
    let st_clear = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(!st_clear.has_pending_settled_checks);
    let _ = orca.take_calls();
    let r_idle = run_tick(&cfg, &orca, &insp, &obs, t0 + 320_000, false, false).unwrap();
    assert_eq!(r_idle.skipped.as_deref(), Some("idle_unchanged"));
    assert!(orca.take_calls().is_empty());

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn settled_correlation_rejects_stale_failure_cross_caller_and_catches_all_only_chat() {
    let home = temp_home("chx195-corr");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);

    let t_old = TURN_AT;
    // 1. Stale failure turn T_old followed by new caller request with created_at_ms > T_old + 5_000 -> ZERO false alerts!
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        1,
        CALLER_2,
        "msg-new-later",
        CHAT_1,
        t_old + 5_001,
    )]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_1, t_old, Some("failure"), None)],
            truncated: false,
        }),
    );
    let r_stale = run_tick(&cfg, &orca, &insp, &obs, t_old + 20_000, false, false).unwrap();
    assert_eq!(r_stale.alerts_triggered, 0);

    // 2. Tracked open turn transitions to settled + failure with NO open_bot_requests,
    //    while last_asked switched to CALLER_2 -> cross-caller fallback forbidden, ZERO alerts!
    let t2 = TURN_AT + 100_000;
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![]);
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
                    at: Some(t2),
                    outcome: None,
                }),
            }],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, t2 + 1_000, false, true).unwrap();
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(
                CHAT_2,
                t2,
                Some("failure"),
                Some(handoff(CALLER_2, "handoff")),
            )],
            truncated: false,
        }),
    );
    let r_cross = run_tick(&cfg, &orca, &insp, &obs, t2 + 10_000, false, true).unwrap();
    assert_eq!(r_cross.alerts_triggered, 0);

    // 3. Settled chat falls off default `bot chats` and is ONLY visible in `bot chats --all` -> caught & alerts!
    let t3 = TURN_AT + 200_000;
    // Warm cache/tracking so CHAT_3 is mapped to developer, then drop it from default `bot chats`
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        3,
        CALLER_ID,
        "msg-all-only",
        CHAT_3,
        t3 - 2_000,
    )]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![BotChatRow {
                id: CHAT_3.to_string(),
                home: false,
                closed: false,
                last_asked: Some(handoff(CALLER_ID, "handoff")),
                last_turn: Some(BotLastTurn {
                    state: "open".to_string(),
                    at: Some(t3),
                    outcome: None,
                }),
            }],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, t3 + 1_000, false, true).unwrap();

    // Now default bot chats returns empty, while `--all` has CHAT_3 settled+failure!
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![],
            truncated: false,
        }),
    );
    orca.set_chats(
        "developer",
        true,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_3, t3, Some("failure"), None)],
            truncated: false,
        }),
    );
    let r_all = run_tick(&cfg, &orca, &insp, &obs, t3 + 15_000, false, false).unwrap();
    assert_eq!(r_all.alerts_triggered, 1);
    assert_eq!(r_all.alerts_delivered, 1);
    assert!(orca.orch_sends.lock().unwrap()[0].2.contains("turn_failed"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn authoritative_empty_open_requests_suppresses_unrelated_db_change_and_sweeps_tail_chunks() {
    let home = temp_home("chx195-sweep");
    let bot_names = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
    ];
    for name in bot_names {
        add_bot(&home, name, name);
    }
    let mut cfg = WatchdogConfig::default_for_home(&home);
    cfg.thresholds.max_bots_per_scheduled_sweep = 3;
    cfg.thresholds.full_reconcile_every_ticks = 10;
    cfg.thresholds.poll_interval_secs = 60;

    let orca = MockOrca::default();
    orca.set_bots(&bot_names);
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![]);
    let (insp, obs) = (MockInspector::default(), MockObserver);

    // Warm up (cold start full reconcile -> all 8 bots, cursor = 0)
    run_tick(&cfg, &orca, &insp, &obs, 100_000, false, false).unwrap();
    let _ = orca.take_calls();
    assert_eq!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .bot_scan_cursor,
        0
    );

    // 1. Unrelated DB change with Authoritative(empty) and no active agents -> ZERO bot_chats calls!
    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "unrelated-main-chat-write",
    )
    .unwrap();
    run_tick(&cfg, &orca, &insp, &obs, 160_000, false, false).unwrap();
    let chat_calls_zero: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert!(
        chat_calls_zero.is_empty(),
        "Authoritative empty open_requests must suppress unrelated DB-change bot_chats storm, got {:?}",
        chat_calls_zero
    );

    // 2. Scheduled sweep with max_bots_per_scheduled_sweep = 3 over 8 sorted bots -> 3 + 3 + 2 tail slices!
    //    full_period_ms = 600_000 -> due at 700_000
    // Chunk 1: alpha, bravo, charlie (cursor -> 3)
    run_tick(&cfg, &orca, &insp, &obs, 700_000, false, false).unwrap();
    let c1: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert_eq!(
        c1,
        vec![
            "bot_chats:alpha:false",
            "bot_chats:bravo:false",
            "bot_chats:charlie:false"
        ]
    );
    let st_c1 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert_eq!(st_c1.bot_scan_cursor, 3);
    assert_eq!(st_c1.last_full_reconcile_at_ms, 100_000);

    // Mid-sweep error on delta -> cursor MUST NOT advance!
    orca.set_chats(
        "delta",
        false,
        Err(CliCallError {
            code: "runtime_timeout".to_string(),
            summary: "to".to_string(),
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, 760_000, false, false).unwrap();
    let _ = orca.take_calls();
    let st_err = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert_eq!(
        st_err.bot_scan_cursor, 3,
        "cursor must not advance on error"
    );
    // Clear delta error; note pending_reconcile became true so clear it to test chunk 2 & 3 tail slicing cleanly
    orca.set_chats(
        "delta",
        false,
        Ok(BotChatsResult {
            chats: vec![],
            truncated: false,
        }),
    );
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.pending_reconcile = false;
        save_state_atomic(&dir, &st).unwrap();
    }

    // Chunk 2: delta, echo, foxtrot + concurrent incremental active bot `hotel` MUST NOT be capped!
    let hotel_ws = home.join(".orca/bots/hotel").to_string_lossy().to_string();
    *orca.agents.lock().unwrap() = vec![make_agent(CHAT_1, &hotel_ws, "working", 820_000)];
    orca.set_chats(
        "hotel",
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
    run_tick(&cfg, &orca, &insp, &obs, 820_000, false, false).unwrap();
    let c2: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert_eq!(
        c2,
        vec![
            "bot_chats:delta:false",
            "bot_chats:echo:false",
            "bot_chats:foxtrot:false",
            "bot_chats:hotel:false"
        ]
    );
    let st_c2 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert_eq!(st_c2.bot_scan_cursor, 6);

    // Clear hotel open chat so chunk 3 only sweeps tail [6..8] = golf, hotel (2 bots, NO wraparound!)
    orca.agents.lock().unwrap().clear();
    orca.set_chats(
        "hotel",
        false,
        Ok(BotChatsResult {
            chats: vec![],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, 880_000, false, false).unwrap();
    let c3: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert_eq!(c3, vec!["bot_chats:golf:false", "bot_chats:hotel:false"]);
    let st_c3 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert_eq!(st_c3.bot_scan_cursor, 0);
    assert_eq!(st_c3.last_full_reconcile_at_ms, 880_000);

    // Verify full reconcile resets cursor to 0 even when cursor was mid-sweep
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.bot_scan_cursor = 5;
        save_state_atomic(&dir, &st).unwrap();
    }
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Unavailable;
    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "unavailable-db-change",
    )
    .unwrap();
    run_tick(&cfg, &orca, &insp, &obs, 940_000, false, false).unwrap();
    let c_full: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert_eq!(c_full.len(), 8);
    assert_eq!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .bot_scan_cursor,
        0
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn sqlite_open_bot_requests_pagination_isolation_and_fail_closed() {
    let home = temp_home("chx195-sqlite");
    let db_path = home.join("Library/Application Support/orca/orchestration.db");
    let _ = fs::remove_file(&db_path);

    let sqlite3_opt: Option<PathBuf> = if Path::new("/usr/bin/sqlite3").exists() {
        Some(PathBuf::from("/usr/bin/sqlite3"))
    } else {
        std::env::var_os("PATH").and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("sqlite3"))
                .find(|c| c.is_file())
        })
    };
    #[cfg(target_os = "macos")]
    assert!(
        sqlite3_opt.is_some(),
        "/usr/bin/sqlite3 is required on macOS for real SQLite pagination tests"
    );

    let empty_db = home.join("empty.db");
    if let Some(ref sqlite3_owned) = sqlite3_opt {
        let sqlite3 = sqlite3_owned.as_path();

        // 1. Build real SQLite DB with 5 stale 2026-12-24 rows + 300 valid 2026-12-31 rows (> 256 page size)
        let mut sql = String::from(
            "CREATE TABLE messages (id TEXT PRIMARY KEY, sequence INTEGER NOT NULL, to_handle TEXT NOT NULL, created_at TEXT NOT NULL);\n\
             CREATE TABLE open_bot_requests (message_id TEXT PRIMARY KEY, from_handle TEXT NOT NULL);\n\
             BEGIN;\n",
        );
        for i in 1..=5u32 {
            sql.push_str(&format!(
                "INSERT INTO messages VALUES ('old-{i}', {i}, 'orca_session_id:{CHAT_1}', '2026-12-24 10:00:00');\n\
                 INSERT INTO open_bot_requests VALUES ('old-{i}', 'orca_session_id:{CALLER_ID}');\n"
            ));
        }
        for i in 1..=300u32 {
            let seq = 100 + i;
            sql.push_str(&format!(
                "INSERT INTO messages VALUES ('msg-{i}', {seq}, 'orca_session_id:{CHAT_1}', '2026-12-31 12:00:00');\n\
                 INSERT INTO open_bot_requests VALUES ('msg-{i}', 'orca_session_id:{CALLER_ID}');\n"
            ));
        }
        sql.push_str("COMMIT;\n");
        let sql_file = home.join("seed.sql");
        fs::write(&sql_file, &sql).unwrap();
        let status = Command::new(sqlite3)
            .arg(&db_path)
            .arg(format!(".read {}", sql_file.display()))
            .status()
            .expect("seed sqlite db");
        assert!(status.success());

        let deadline = Instant::now() + Duration::from_secs(5);
        let snap = query_open_bot_requests_with_bin(sqlite3, &db_path, 4_000, deadline);
        match snap {
            OpenRequestsSnapshot::Authoritative(rows) => {
                assert_eq!(
                    rows.len(),
                    300,
                    "must paginate all 300 rows and exclude 2026-12-24 rows"
                );
                assert_eq!(rows.first().unwrap().sequence, 101);
                assert_eq!(rows.last().unwrap().sequence, 400);
                assert!(rows.iter().all(|r| r.caller_session_id == CALLER_ID));
                assert!(rows.iter().all(|r| r.target_chat_id == CHAT_1));
            }
            OpenRequestsSnapshot::Unavailable => panic!("expected Authoritative(300 rows)"),
        }

        // 2. Real 0-row query -> Authoritative(vec![])
        let st_empty = Command::new(sqlite3)
            .arg(&empty_db)
            .arg("CREATE TABLE messages (id TEXT PRIMARY KEY, sequence INTEGER NOT NULL, to_handle TEXT NOT NULL, created_at TEXT NOT NULL); CREATE TABLE open_bot_requests (message_id TEXT PRIMARY KEY, from_handle TEXT NOT NULL);")
            .status()
            .expect("create empty db");
        assert!(st_empty.success());
        let snap_empty = query_open_bot_requests_with_bin(
            sqlite3,
            &empty_db,
            4_000,
            Instant::now() + Duration::from_secs(5),
        );
        assert_eq!(snap_empty, OpenRequestsSnapshot::Authoritative(vec![]));

        // 3. `-init /dev/null` isolates toxic ~/.sqliterc
        let poisoned_home = home.join("poisoned_home");
        fs::create_dir_all(&poisoned_home).unwrap();
        fs::write(
            poisoned_home.join(".sqliterc"),
            ".bail on\n.this_command_does_not_exist\n",
        )
        .unwrap();
        let wrapped_sqlite = write_exec_script(
            &home,
            "sqlite3-poison-home.sh",
            &format!(
                "#!/bin/sh\nexport HOME='{}'\nexec '{}' \"$@\"\n",
                poisoned_home.display(),
                sqlite3.display()
            ),
        );
        let snap_iso = query_open_bot_requests_with_bin(
            &wrapped_sqlite,
            &empty_db,
            4_000,
            Instant::now() + Duration::from_secs(5),
        );
        assert_eq!(
            snap_iso,
            OpenRequestsSnapshot::Authoritative(vec![]),
            "-init /dev/null must isolate toxic ~/.sqliterc"
        );
    } else {
        // Container without sqlite3 CLI (e.g. minimal Linux E2B image):
        // validate SQLite magic check, `-init /dev/null -readonly -json` flags,
        // 2-page (256 + 44 = 300) keyset pagination, and 0-row authoritative empty response.
        fs::write(&empty_db, b"SQLite format 3\0padding-bytes-for-test").unwrap();
        let mut page1_rows = Vec::new();
        for i in 1..=256u32 {
            let seq = 100 + i;
            page1_rows.push(serde_json::json!({
                "seq": seq,
                "from_handle": format!("orca_session_id:{CALLER_ID}"),
                "message_id": format!("msg-{i}"),
                "to_handle": format!("orca_session_id:{CHAT_1}"),
                "created_at_ms": 1_798_718_400_000u64,
            }));
        }
        let mut page2_rows = Vec::new();
        for i in 257..=300u32 {
            let seq = 100 + i;
            page2_rows.push(serde_json::json!({
                "seq": seq,
                "from_handle": format!("orca_session_id:{CALLER_ID}"),
                "message_id": format!("msg-{i}"),
                "to_handle": format!("orca_session_id:{CHAT_1}"),
                "created_at_ms": 1_798_718_400_000u64,
            }));
        }
        let p1_file = home.join("page1.json");
        let p2_file = home.join("page2.json");
        fs::write(&p1_file, serde_json::to_string(&page1_rows).unwrap()).unwrap();
        fs::write(&p2_file, serde_json::to_string(&page2_rows).unwrap()).unwrap();
        let mock_sqlite = write_exec_script(
            &home,
            "mock-sqlite3-pages.sh",
            &format!(
                "#!/bin/sh\ncase \"$*\" in *\"-init /dev/null\"*) ;; *) exit 9;; esac\ncase \"$*\" in *\"-readonly\"*) ;; *) exit 9;; esac\ncase \"$*\" in *\"m.sequence > 0 \"*) cat '{}' ;; *\"m.sequence > 356 \"*) cat '{}' ;; *) ;; esac\n",
                p1_file.display(),
                p2_file.display()
            ),
        );
        let snap = query_open_bot_requests_with_bin(
            &mock_sqlite,
            &empty_db,
            4_000,
            Instant::now() + Duration::from_secs(5),
        );
        match snap {
            OpenRequestsSnapshot::Authoritative(rows) => {
                assert_eq!(rows.len(), 300);
                assert_eq!(rows.first().unwrap().sequence, 101);
                assert_eq!(rows.last().unwrap().sequence, 400);
            }
            OpenRequestsSnapshot::Unavailable => panic!("expected Authoritative(300 rows)"),
        }
        let mock_empty = write_exec_script(&home, "mock-sqlite3-empty.sh", "#!/bin/sh\nexit 0\n");
        assert_eq!(
            query_open_bot_requests_with_bin(
                &mock_empty,
                &empty_db,
                4_000,
                Instant::now() + Duration::from_secs(5)
            ),
            OpenRequestsSnapshot::Authoritative(vec![])
        );
    }

    // 4. Fail-closed fault-injection stubs: bad JSON, missing field, truncation, non-zero exit, timeout
    let bad_json = write_exec_script(&home, "bad-json.sh", "#!/bin/sh\nprintf '{not json'\n");
    assert_eq!(
        query_open_bot_requests_with_bin(
            &bad_json,
            &empty_db,
            2_000,
            Instant::now() + Duration::from_secs(5)
        ),
        OpenRequestsSnapshot::Unavailable
    );

    let missing_field = write_exec_script(
        &home,
        "missing-field.sh",
        &format!(
            "#!/bin/sh\nprintf '[{{\"seq\":1,\"from_handle\":\"orca_session_id:{CALLER_ID}\",\"to_handle\":\"orca_session_id:{CHAT_1}\",\"created_at_ms\":1700000000000}}]'\n"
        ),
    );
    assert_eq!(
        query_open_bot_requests_with_bin(
            &missing_field,
            &empty_db,
            2_000,
            Instant::now() + Duration::from_secs(5)
        ),
        OpenRequestsSnapshot::Unavailable
    );

    let nonzero = write_exec_script(&home, "nonzero.sh", "#!/bin/sh\nexit 1\n");
    assert_eq!(
        query_open_bot_requests_with_bin(
            &nonzero,
            &empty_db,
            2_000,
            Instant::now() + Duration::from_secs(5)
        ),
        OpenRequestsSnapshot::Unavailable
    );

    let trunc = write_exec_script(
        &home,
        "trunc.sh",
        "#!/bin/sh\ndd if=/dev/zero bs=4096 count=300 2>/dev/null | tr '\\0' 'a'\n",
    );
    assert_eq!(
        query_open_bot_requests_with_bin(
            &trunc,
            &empty_db,
            2_000,
            Instant::now() + Duration::from_secs(5)
        ),
        OpenRequestsSnapshot::Unavailable
    );

    let timeout_bin = write_exec_script(&home, "timeout.sh", "#!/bin/sh\nsleep 3\n");
    let t_start = Instant::now();
    assert_eq!(
        query_open_bot_requests_with_bin(
            &timeout_bin,
            &empty_db,
            200,
            Instant::now() + Duration::from_secs(2)
        ),
        OpenRequestsSnapshot::Unavailable
    );
    assert!(
        t_start.elapsed() < Duration::from_secs(2),
        "timeout stub must abort promptly"
    );

    // 5. Verify OrcaCliRunner::bot_chats parses lastTurn.outcome from real CLI JSON output
    let fake_orca = write_exec_script(
        &home,
        "fake-orca-chats.sh",
        &format!(
            "#!/bin/sh\nprintf '{{\"ok\":true,\"result\":{{\"chats\":[{{\"id\":\"{CHAT_1}\",\"home\":false,\"closed\":false,\"lastTurn\":{{\"state\":\"settled\",\"at\":1700000000000,\"outcome\":\"failure\"}}}},{{\"id\":\"{CHAT_2}\",\"home\":false,\"closed\":false,\"lastTurn\":{{\"state\":\"settled\",\"at\":1700000001000,\"outcome\":\"success\"}}}}],\"truncated\":false}}}}'\n"
        ),
    );
    let runner = OrcaCliRunner {
        orca_bin: fake_orca.to_string_lossy().to_string(),
        cmd_timeout_ms: 2_000,
    };
    let parsed_chats = runner
        .bot_chats("developer", false, Instant::now() + Duration::from_secs(3))
        .expect("parse bot_chats with outcome");
    assert_eq!(parsed_chats.chats.len(), 2);
    assert_eq!(
        parsed_chats.chats[0]
            .last_turn
            .as_ref()
            .and_then(|t| t.outcome.as_deref()),
        Some("failure")
    );
    assert_eq!(
        parsed_chats.chats[1]
            .last_turn
            .as_ref()
            .and_then(|t| t.outcome.as_deref()),
        Some("success")
    );

    let _ = fs::remove_dir_all(&home);
}
