//! R2 regression tests for CHX-195 PR 1/2 review findings F1..F3 (`orca-bot-watchdog`).

mod common;

use common::{
    CALLER_ID, CHAT_1, CHAT_2, MockInspector, MockObserver, MockOrca, TURN_AT, add_bot, handoff,
    make_agent, open_chat, temp_home,
};
use orca_bot_watchdog::config::WatchdogConfig;
use orca_bot_watchdog::engine::run_tick;
use orca_bot_watchdog::fs_guard::VerifiedDir;
use orca_bot_watchdog::hash::deterministic_uuid_v4;
use orca_bot_watchdog::model::{
    BotChatRow, BotChatsResult, BotInfo, BotLastTurn, DeliveryChannel, DeliveryRecord,
    FrozenAlertPayload, IncidentKind, OpenBotRequest, OpenRequestsSnapshot, ROSTER_TTL_MS,
    SettledWatch,
};
use orca_bot_watchdog::state_store::{load_state_readonly, save_state_atomic};
use std::fs;

const CALLER_2: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const CHAT_3: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
const CHAT_4: &str = "ffffffff-ffff-4fff-8fff-ffffffffffff";
const CHAT_ORPHAN: &str = "11111111-1111-4111-8111-111111111111";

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

#[test]
fn f1_unmapped_all_backfill_co_located_hit_refuted_mapping_and_truncation_retry() {
    let home = temp_home("r2-f1-all");
    let bot_names = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
    ];
    for name in bot_names {
        add_bot(&home, name, name);
    }
    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&bot_names);
    let (insp, obs) = (MockInspector::default(), MockObserver);

    // 1. Cold start: open_bot_requests targets CHAT_1 only visible in charlie's `--all`!
    //    Phase A scans default pages; Phase B queries `--all` in sorted order and stops early at charlie!
    let t1 = TURN_AT;
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        1,
        CALLER_ID,
        "msg-charlie-all",
        CHAT_1,
        t1 - 2_000,
    )]);
    orca.set_chats(
        "charlie",
        true,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_1, t1, Some("failure"), None)],
            truncated: false,
        }),
    );
    let r1 = run_tick(&cfg, &orca, &insp, &obs, t1 + 10_000, false, false).unwrap();
    assert_eq!(r1.alerts_triggered, 1);
    assert_eq!(r1.alerts_delivered, 1);
    let all_calls_1: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:") && c.ends_with(":true"))
        .collect();
    assert_eq!(
        all_calls_1,
        vec![
            "bot_chats:alpha:true",
            "bot_chats:bravo:true",
            "bot_chats:charlie:true"
        ],
        "must stop early once unmapped chat is resolved on charlie"
    );
    let st1 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert_eq!(
        st1.chat_bot_cache.get(CHAT_1).map(String::as_str),
        Some("charlie")
    );

    // 2. Co-located X + Y hit on charlie `--all`:
    //    CHAT_1 (mapped missing X) + CHAT_2 (unmapped pending Y) BOTH only visible in charlie `--all`.
    //    Phase A single `bot_chats:charlie:true` resolves BOTH X and Y with zero Phase B calls!
    let t2 = TURN_AT + 100_000;
    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "db-coloc-y",
    )
    .unwrap();
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![
        open_req(1, CALLER_ID, "msg-charlie-all", CHAT_1, t1 - 2_000),
        open_req(2, CALLER_ID, "msg-coloc-y", CHAT_2, t2 - 2_000),
    ]);
    orca.set_chats(
        "charlie",
        true,
        Ok(BotChatsResult {
            chats: vec![
                settled_chat(CHAT_1, t1, Some("failure"), None),
                settled_chat(CHAT_2, t2, Some("failure"), None),
            ],
            truncated: false,
        }),
    );
    let r2 = run_tick(&cfg, &orca, &insp, &obs, t2 + 10_000, false, false).unwrap();
    assert_eq!(r2.alerts_triggered, 1, "only new Y triggers alert once");
    assert_eq!(r2.alerts_delivered, 1);
    let all_calls_2: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:") && c.ends_with(":true"))
        .collect();
    assert_eq!(
        all_calls_2,
        vec!["bot_chats:charlie:true"],
        "co-located Y must be reconciled inside Phase A charlie --all without extra Phase B --all"
    );

    // 3a. Refuted stale chat_bot_cache mapping: CHAT_3 mis-cached under alpha, actually on charlie --all!
    let t3 = TURN_AT + 200_000;
    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "db-refuted-cache",
    )
    .unwrap();
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.chat_bot_cache
            .insert(CHAT_3.to_string(), "alpha".to_string());
        save_state_atomic(&dir, &st).unwrap();
    }
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        3,
        CALLER_ID,
        "msg-refuted",
        CHAT_3,
        t3 - 2_000,
    )]);
    orca.set_chats(
        "charlie",
        true,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_3, t3, Some("failure"), None)],
            truncated: false,
        }),
    );
    let r3 = run_tick(&cfg, &orca, &insp, &obs, t3 + 10_000, false, false).unwrap();
    assert_eq!(r3.alerts_triggered, 1);
    assert_eq!(r3.alerts_delivered, 1);
    let st3 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert_eq!(
        st3.chat_bot_cache.get(CHAT_3).map(String::as_str),
        Some("charlie")
    );

    // 3b. Phase B `--all` returns truncated: true on last bot (`hotel`) ->
    //     had_err == true, MUST NOT write unresolvable_open_req_chats, MUST NOT advance db_stamp/cursor;
    //     next tick when hotel recovers finds CHAT_4!
    let t4 = TURN_AT + 300_000;
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.bot_scan_cursor = 5;
        save_state_atomic(&dir, &st).unwrap();
    }
    let stamp_before = load_state_readonly(&cfg.state_dir)
        .unwrap()
        .unwrap()
        .last_orca_db_stamp;
    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "db-trunc-phase-b",
    )
    .unwrap();
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        4,
        CALLER_ID,
        "msg-trunc-hotel",
        CHAT_4,
        t4 - 2_000,
    )]);
    orca.set_chats(
        "hotel",
        true,
        Ok(BotChatsResult {
            chats: vec![],
            truncated: true,
        }),
    );
    let r4_err = run_tick(&cfg, &orca, &insp, &obs, t4 + 10_000, false, false).unwrap();
    assert_eq!(r4_err.alerts_triggered, 0);
    let st4_err = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(st4_err.pending_reconcile);
    assert!(
        !st4_err.unresolvable_open_req_chats.contains_key(CHAT_4),
        "truncated Phase B must NOT negative-cache CHAT_4"
    );
    assert_eq!(st4_err.last_orca_db_stamp, stamp_before);
    assert_eq!(st4_err.bot_scan_cursor, 5);

    // Next tick hotel `--all` succeeds with CHAT_4 -> detects immediately and resets cursor!
    orca.set_chats(
        "hotel",
        true,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_4, t4, Some("failure"), None)],
            truncated: false,
        }),
    );
    let r4_ok = run_tick(&cfg, &orca, &insp, &obs, t4 + 70_000, false, false).unwrap();
    assert_eq!(r4_ok.alerts_triggered, 1);
    assert_eq!(r4_ok.alerts_delivered, 1);
    let st4_ok = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert_eq!(st4_ok.bot_scan_cursor, 0);
    assert!(!st4_ok.pending_reconcile);

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn f1_paused_bot_state_preservation_and_negative_cache_ttl_vs_scheduled_sweep() {
    let home = temp_home("r2-f1-paused-neg");
    let active_names = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
    ];
    for name in active_names {
        add_bot(&home, name, name);
    }
    add_bot(&home, "snoozer", "snoozer");

    let mut cfg = WatchdogConfig::default_for_home(&home);
    cfg.thresholds.full_reconcile_every_ticks = 3;
    cfg.thresholds.poll_interval_secs = 60; // full_period_ms = 180_000 < ROSTER_TTL_MS = 600_000
    cfg.thresholds.max_bots_per_scheduled_sweep = 3;

    let orca = MockOrca::default();
    let set_roster = |snoozer_paused: bool| {
        let mut bots: Vec<BotInfo> = active_names
            .iter()
            .map(|n| BotInfo {
                name: (*n).to_string(),
                paused: false,
            })
            .collect();
        bots.push(BotInfo {
            name: "snoozer".to_string(),
            paused: snoozer_paused,
        });
        *orca.bots.lock().unwrap() = bots;
    };
    set_roster(false);
    let (insp, obs) = (MockInspector::default(), MockObserver);

    // 1. Snoozer starts active with open tracked_turn (CHAT_1) AND bound settled_watch + InFlight (CHAT_2, msg-p1).
    let t0 = TURN_AT;
    let ekey_p1 = format!("{CHAT_2}:{t0}:turn_failed");
    let req_id_p1 = deterministic_uuid_v4("orca-bot-watchdog", &ekey_p1);
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        10,
        CALLER_ID,
        "msg-p1",
        CHAT_2,
        t0 - 2_000,
    )]);
    let snoozer_ws = home
        .join(".orca/bots/snoozer")
        .to_string_lossy()
        .to_string();
    *orca.agents.lock().unwrap() = vec![make_agent(CHAT_1, &snoozer_ws, "working", t0)];
    orca.set_chats(
        "snoozer",
        false,
        Ok(BotChatsResult {
            chats: vec![
                open_chat(CHAT_1, false),
                settled_chat(CHAT_2, t0, Some("failure"), None),
            ],
            truncated: false,
        }),
    );
    // Warm up tick; force first send Ambiguous so CHAT_2 stays InFlight!
    orca.orch_res.lock().unwrap().push_back(
        orca_bot_watchdog::orca_cli::SendCallResult::Ambiguous {
            code: "runtime_timeout".to_string(),
            summary: "to".to_string(),
            server_request_id: None,
        },
    );
    run_tick(&cfg, &orca, &insp, &obs, t0 + 10_000, false, false).unwrap();
    let _ = orca.take_calls();
    orca.orch_sends.lock().unwrap().clear();

    // Pause snoozer (advance > ROSTER_TTL_MS so bot_list refreshes, or clear roster cache timestamp)
    set_roster(true);
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.bot_roster_cache.as_mut().unwrap().refreshed_at_ms = 0;
        save_state_atomic(&dir, &st).unwrap();
    }
    let t_paused = t0 + 70_000;
    run_tick(&cfg, &orca, &insp, &obs, t_paused, false, false).unwrap();
    let paused_calls = orca.take_calls();
    assert!(
        !paused_calls
            .iter()
            .any(|c| c.starts_with("bot_chats:snoozer:")),
        "paused bot must NOT be queried: {:?}",
        paused_calls
    );
    assert!(
        orca.orch_sends.lock().unwrap().is_empty(),
        "unverified paused InFlight must NOT replay"
    );
    let st_paused = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(
        st_paused.deliveries.get(&ekey_p1).unwrap().is_inflight(),
        "paused bot's InFlight must remain frozen, NOT sealed as cleared!"
    );
    assert!(
        st_paused
            .settled_watches
            .get(&ekey_p1)
            .is_some_and(|w| w.active_condition),
        "paused bot's watch must remain active while msg-p1 is still open"
    );
    assert!(
        !st_paused.has_pending_settled_checks,
        "paused bot must NOT hold has_pending_settled_checks awake"
    );

    // Unpause snoozer -> seamlessly resumes & replays InFlight with same request_id!
    set_roster(false);
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.bot_roster_cache.as_mut().unwrap().refreshed_at_ms = 0;
        save_state_atomic(&dir, &st).unwrap();
    }
    let r_resumed = run_tick(&cfg, &orca, &insp, &obs, t_paused + 60_000, false, false).unwrap();
    assert_eq!(r_resumed.alerts_delivered, 1);
    let sends = orca.orch_sends.lock().unwrap().clone();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].3, req_id_p1);

    // 2. Negative cache TTL (600s) vs scheduled sweep (180s, 3+3+2) + expiry + force_poll + unpause invalidation!
    // Clear snoozer active state and pause snoozer again; inject orphan open request CHAT_ORPHAN
    // (unknown to all 8 active bots) AND cached paused CHAT_2.
    set_roster(true);
    orca.agents.lock().unwrap().clear();
    orca.set_chats(
        "snoozer",
        false,
        Ok(BotChatsResult {
            chats: vec![],
            truncated: false,
        }),
    );
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.tracked_turns.clear();
        st.settled_watches.clear();
        st.deliveries.clear();
        st.bot_roster_cache.as_mut().unwrap().refreshed_at_ms = 0;
        st.bot_scan_cursor = 0;
        save_state_atomic(&dir, &st).unwrap();
    }
    let t_neg = t_paused + 120_000;
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![
        open_req(20, CALLER_ID, "msg-paused-cached", CHAT_2, t_neg - 2_000),
        open_req(21, CALLER_ID, "msg-orphan", CHAT_ORPHAN, t_neg - 2_000),
    ]);
    // First tick discovers orphan does not exist in any of the 8 active bots -> writes negative cache!
    run_tick(&cfg, &orca, &insp, &obs, t_neg, false, false).unwrap();
    let _ = orca.take_calls();
    let st_neg = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert_eq!(
        st_neg.unresolvable_open_req_chats.get(CHAT_ORPHAN).copied(),
        Some(t_neg)
    );
    assert!(
        !st_neg.unresolvable_open_req_chats.contains_key(CHAT_2),
        "cached paused chat should be filtered at scheduling without negative-caching"
    );

    // Within 600s TTL: db_changed triggers ZERO bot_chats scans!
    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "db-neg-cache-hit",
    )
    .unwrap();
    run_tick(&cfg, &orca, &insp, &obs, t_neg + 60_000, false, false).unwrap();
    let calls_hit: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert!(
        calls_hit.is_empty(),
        "negative-cached orphan + paused chat must trigger 0 scans on db_changed, got {:?}",
        calls_hit
    );

    // At full_period_ms (180_000) within 600s TTL: scheduled sweep runs strictly 3 + 3 + 2 tail chunks!
    run_tick(&cfg, &orca, &insp, &obs, t_neg + 180_000, false, false).unwrap();
    let s1: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert_eq!(s1.len(), 3);
    assert_eq!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .bot_scan_cursor,
        3
    );

    run_tick(&cfg, &orca, &insp, &obs, t_neg + 240_000, false, false).unwrap();
    let s2: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert_eq!(s2.len(), 3);
    assert_eq!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .bot_scan_cursor,
        6
    );

    run_tick(&cfg, &orca, &insp, &obs, t_neg + 300_000, false, false).unwrap();
    let s3: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.starts_with("bot_chats:"))
        .collect();
    assert_eq!(s3.len(), 2);
    assert_eq!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .bot_scan_cursor,
        0
    );

    // TTL expiry (>= ROSTER_TTL_MS = 600_000) re-probes orphan!
    let t_exp = t_neg + ROSTER_TTL_MS;
    run_tick(&cfg, &orca, &insp, &obs, t_exp, false, false).unwrap();
    let exp_all: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.ends_with(":true"))
        .collect();
    assert_eq!(
        exp_all.len(),
        8,
        "expired negative cache must re-probe all 8 active bots"
    );

    // force_poll = true immediately re-probes even inside TTL!
    run_tick(&cfg, &orca, &insp, &obs, t_exp + 60_000, false, true).unwrap();
    let fp_all: Vec<_> = orca
        .take_calls()
        .into_iter()
        .filter(|c| c.ends_with(":true"))
        .collect();
    assert_eq!(
        fp_all.len(),
        8,
        "force_poll must bypass negative cache and re-probe"
    );

    // Unpause snoozer (where CHAT_ORPHAN actually lives!) -> roster change clears negative cache & catches it!
    // Advance by full_period_ms (180_000 < ROSTER_TTL_MS 600_000) so Stage 1 wakes on normal schedule inside TTL.
    set_roster(false);
    orca.set_chats(
        "snoozer",
        true,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_ORPHAN, t_neg, Some("failure"), None)],
            truncated: false,
        }),
    );
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.bot_roster_cache.as_mut().unwrap().refreshed_at_ms = 0;
        save_state_atomic(&dir, &st).unwrap();
    }
    let r_unpause = run_tick(
        &cfg,
        &orca,
        &insp,
        &obs,
        t_exp + 60_000 + 180_000,
        false,
        false,
    )
    .unwrap();
    assert_eq!(r_unpause.alerts_triggered, 1);
    assert_eq!(r_unpause.alerts_delivered, 1);

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn f2_first_settled_tick_with_unavailable_open_requests_retains_wakeup_and_recovers_or_idles() {
    let home = temp_home("r2-f2-unavail");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);

    // Warm up cleanly first
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![]);
    run_tick(&cfg, &orca, &insp, &obs, TURN_AT - 60_000, false, false).unwrap();

    // 1. Fast failure (no prior open tracking) on first db_changed tick with open_requests == Unavailable ->
    //    must set has_pending_settled_checks == true; next tick (+60s, DB UNCHANGED) recovers Authoritative -> fires!
    let t1 = TURN_AT;
    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "db-f2-fast-fail",
    )
    .unwrap();
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Unavailable;
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_1, t1, Some("failure"), None)],
            truncated: false,
        }),
    );
    let r1 = run_tick(&cfg, &orca, &insp, &obs, t1 + 5_000, false, false).unwrap();
    assert_eq!(r1.alerts_triggered, 0);
    let st1 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(
        st1.has_pending_settled_checks,
        "first settled+failure under Unavailable must keep Stage 1 awake"
    );

    // DB UNCHANGED on next tick; open_requests recovers Authoritative -> wakes up & fires turn_failed!
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        1,
        CALLER_ID,
        "msg-f2-fail",
        CHAT_1,
        t1 - 1_000,
    )]);
    let r1_rec = run_tick(&cfg, &orca, &insp, &obs, t1 + 65_000, false, false).unwrap();
    assert!(r1_rec.skipped.is_none());
    assert_eq!(r1_rec.alerts_triggered, 1);
    assert_eq!(r1_rec.alerts_delivered, 1);

    // 2. Normal settled+success (threshold 120s) at tat+10s under Unavailable ->
    //    keeps has_pending_settled_checks == true; at tat+60s (DB unchanged) Authoritative still <120s ->
    //    alerts == 0 & keeps awake; at tat+125s (DB unchanged) -> fires settled_without_reply!
    let t2 = TURN_AT + 200_000;
    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "db-f2-success",
    )
    .unwrap();
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Unavailable;
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_2, t2, Some("success"), None)],
            truncated: false,
        }),
    );
    let r2_a = run_tick(&cfg, &orca, &insp, &obs, t2 + 10_000, false, false).unwrap();
    assert_eq!(r2_a.alerts_triggered, 0);
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .has_pending_settled_checks
    );

    // tat+60s, DB unchanged, recovers Authoritative -> still below 120s threshold, stays awake!
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        2,
        CALLER_ID,
        "msg-f2-succ",
        CHAT_2,
        t2 - 1_000,
    )]);
    let r2_b = run_tick(&cfg, &orca, &insp, &obs, t2 + 60_000, false, false).unwrap();
    assert!(r2_b.skipped.is_none());
    assert_eq!(r2_b.alerts_triggered, 0);
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .has_pending_settled_checks
    );

    // tat+125s, DB still unchanged -> fires 1 settled_without_reply!
    let r2_c = run_tick(&cfg, &orca, &insp, &obs, t2 + 125_000, false, false).unwrap();
    assert!(r2_c.skipped.is_none());
    assert_eq!(r2_c.alerts_triggered, 1);
    assert_eq!(r2_c.alerts_delivered, 1);

    // 3. First settled+success under Unavailable -> next tick recovers Authoritative(vec![]) (no open req) ->
    //    clears has_pending_settled_checks, subsequent tick returns idle_unchanged!
    let t3 = TURN_AT + 400_000;
    fs::write(
        home.join("Library/Application Support/orca/orchestration.db"),
        "db-f2-replied",
    )
    .unwrap();
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Unavailable;
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(CHAT_3, t3, Some("success"), None)],
            truncated: false,
        }),
    );
    run_tick(&cfg, &orca, &insp, &obs, t3 + 10_000, false, false).unwrap();
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .has_pending_settled_checks
    );
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![]);
    let r3_clear = run_tick(&cfg, &orca, &insp, &obs, t3 + 70_000, false, false).unwrap();
    assert_eq!(r3_clear.alerts_triggered, 0);
    assert!(
        !load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .has_pending_settled_checks
    );
    let _ = orca.take_calls();
    let r3_idle = run_tick(&cfg, &orca, &insp, &obs, t3 + 130_000, false, false).unwrap();
    assert_eq!(r3_idle.skipped.as_deref(), Some("idle_unchanged"));
    assert!(orca.take_calls().is_empty());

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn f3_reused_chat_dedup_same_tick_seal_ambiguous_boundary_and_multi_day_unavailable_gc() {
    let home = temp_home("r2-f3-dedup");
    add_bot(&home, "mochan-atlas-developer", "developer");
    let cfg = WatchdogConfig::default_for_home(&home);
    let orca = MockOrca::default();
    orca.set_bots(&["developer"]);
    let (insp, obs) = (MockInspector::default(), MockObserver);

    // 1. Independent envelope check with a brand-new never-alerted request `msg-fresh`:
    //    human plain text lastAsked OR CALLER_2 envelope both block CALLER_1's `msg-fresh`!
    let t0 = TURN_AT;
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        1,
        CALLER_ID,
        "msg-fresh",
        CHAT_1,
        t0 - 5_000,
    )]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(
                CHAT_1,
                t0,
                Some("failure"),
                Some("请帮我看看这个报错".to_string()),
            )],
            truncated: false,
        }),
    );
    let r_human = run_tick(&cfg, &orca, &insp, &obs, t0 + 10_000, false, false).unwrap();
    assert_eq!(
        r_human.alerts_triggered, 0,
        "human plain text must block old caller request"
    );

    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(
                CHAT_1,
                t0,
                Some("failure"),
                Some(handoff(CALLER_2, "handoff")),
            )],
            truncated: false,
        }),
    );
    let r_other = run_tick(&cfg, &orca, &insp, &obs, t0 + 20_000, false, true).unwrap();
    assert_eq!(
        r_other.alerts_triggered, 0,
        "CALLER_2 envelope must block CALLER_1 request"
    );

    // 2a. Same caller same msg-1 Delivered on tat_1 -> new turn tat_2 MUST NOT re-alert!
    let t1 = TURN_AT + 100_000;
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        10,
        CALLER_ID,
        "msg-1",
        CHAT_1,
        t1 - 2_000,
    )]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(
                CHAT_1,
                t1,
                Some("failure"),
                Some(handoff(CALLER_ID, "handoff")),
            )],
            truncated: false,
        }),
    );
    let r_t1 = run_tick(&cfg, &orca, &insp, &obs, t1 + 5_000, false, true).unwrap();
    assert_eq!(r_t1.alerts_triggered, 1);
    assert_eq!(r_t1.alerts_delivered, 1);
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .alerted_request_ids
            .contains_key("msg-1")
    );

    let t2 = t1 + 60_000;
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(
                CHAT_1,
                t2,
                Some("failure"),
                Some(handoff(CALLER_ID, "handoff")),
            )],
            truncated: false,
        }),
    );
    let r_t2 = run_tick(&cfg, &orca, &insp, &obs, t2 + 5_000, false, true).unwrap();
    assert_eq!(
        r_t2.alerts_triggered, 0,
        "delivered msg-1 must not re-alert on tat_2"
    );

    // 2b. Same-tick seal with ever_ambiguous == true:
    //     CHAT_2 has tat_a InFlight { ever_ambiguous: true } bound to msg-amb ->
    //     chat moves to new settled turn tat_b in same tick ->
    //     tat_a sealed & records msg-amb, tat_b suppressed (ZERO send)!
    orca.orch_sends.lock().unwrap().clear();
    let t_amb_a = TURN_AT + 300_000;
    let t_amb_b = t_amb_a + 30_000;
    let ekey_amb_a = format!("{CHAT_2}:{t_amb_a}:turn_failed");
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.deliveries.insert(
            ekey_amb_a.clone(),
            DeliveryRecord::InFlight {
                channel: DeliveryChannel::OrchestrationSend,
                request_id: Some(deterministic_uuid_v4("orca-bot-watchdog", &ekey_amb_a)),
                attempts: 1,
                ever_ambiguous: true,
                frozen: FrozenAlertPayload {
                    recipient: format!("orca_session_id:{CALLER_ID}"),
                    subject: "s".to_string(),
                    body: "b".to_string(),
                },
                source_key: None,
                updated_at_ms: t_amb_a + 1_000,
            },
        );
        st.settled_watches.insert(
            ekey_amb_a.clone(),
            SettledWatch {
                bot_name: "developer".to_string(),
                chat_id: CHAT_2.to_string(),
                turn_at_ms: t_amb_a,
                kind: IncidentKind::TurnFailed,
                caller_session_id: CALLER_ID.to_string(),
                request_message_id: Some("msg-amb".to_string()),
                active_condition: true,
                last_verified_at_ms: t_amb_a + 1_000,
            },
        );
        save_state_atomic(&dir, &st).unwrap();
    }
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![
        open_req(10, CALLER_ID, "msg-1", CHAT_1, t1 - 2_000),
        open_req(20, CALLER_ID, "msg-amb", CHAT_2, t_amb_a - 2_000),
    ]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![
                settled_chat(
                    CHAT_1,
                    t2,
                    Some("failure"),
                    Some(handoff(CALLER_ID, "handoff")),
                ),
                settled_chat(
                    CHAT_2,
                    t_amb_b,
                    Some("failure"),
                    Some(handoff(CALLER_ID, "handoff")),
                ),
            ],
            truncated: false,
        }),
    );
    let r_amb_seal = run_tick(&cfg, &orca, &insp, &obs, t_amb_b + 5_000, false, true).unwrap();
    assert_eq!(r_amb_seal.alerts_triggered, 0);
    assert!(orca.orch_sends.lock().unwrap().is_empty());
    let st_amb = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(matches!(
        st_amb.deliveries.get(&ekey_amb_a),
        Some(DeliveryRecord::DeliveryUncertain { reason, .. })
            if reason == "settled_condition_cleared_or_replaced"
    ));
    assert!(st_amb.alerted_request_ids.contains_key("msg-amb"));

    // 2c. Pre-send crash (ever_ambiguous == false) replaced by new turn tat_c for same CALLER_1:
    //     tat_pre sealed WITHOUT silencing msg-pre, so tat_c alerts once!
    let t_pre_a = TURN_AT + 500_000;
    let t_pre_b = t_pre_a + 30_000;
    let ekey_pre_a = format!("{CHAT_3}:{t_pre_a}:turn_failed");
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        st.deliveries.insert(
            ekey_pre_a.clone(),
            DeliveryRecord::InFlight {
                channel: DeliveryChannel::OrchestrationSend,
                request_id: Some(deterministic_uuid_v4("orca-bot-watchdog", &ekey_pre_a)),
                attempts: 1,
                ever_ambiguous: false,
                frozen: FrozenAlertPayload {
                    recipient: format!("orca_session_id:{CALLER_ID}"),
                    subject: "s".to_string(),
                    body: "b".to_string(),
                },
                source_key: None,
                updated_at_ms: t_pre_a + 1_000,
            },
        );
        st.settled_watches.insert(
            ekey_pre_a.clone(),
            SettledWatch {
                bot_name: "developer".to_string(),
                chat_id: CHAT_3.to_string(),
                turn_at_ms: t_pre_a,
                kind: IncidentKind::TurnFailed,
                caller_session_id: CALLER_ID.to_string(),
                request_message_id: Some("msg-pre".to_string()),
                active_condition: true,
                last_verified_at_ms: t_pre_a + 1_000,
            },
        );
        save_state_atomic(&dir, &st).unwrap();
    }
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![
        open_req(10, CALLER_ID, "msg-1", CHAT_1, t1 - 2_000),
        open_req(30, CALLER_ID, "msg-pre", CHAT_3, t_pre_a - 2_000),
    ]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![
                settled_chat(
                    CHAT_1,
                    t2,
                    Some("failure"),
                    Some(handoff(CALLER_ID, "handoff")),
                ),
                settled_chat(
                    CHAT_3,
                    t_pre_b,
                    Some("failure"),
                    Some(handoff(CALLER_ID, "handoff")),
                ),
            ],
            truncated: false,
        }),
    );
    let r_pre = run_tick(&cfg, &orca, &insp, &obs, t_pre_b + 5_000, false, true).unwrap();
    assert_eq!(r_pre.alerts_triggered, 1);
    assert_eq!(r_pre.alerts_delivered, 1);
    let st_pre = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(matches!(
        st_pre.deliveries.get(&ekey_pre_a),
        Some(DeliveryRecord::DeliveryUncertain { reason, .. })
            if reason == "settled_condition_cleared_or_replaced"
    ));
    assert!(st_pre.alerted_request_ids.contains_key("msg-pre"));

    // 3. Multi-day (>24h) open request + >205 inactive records + transient Unavailable tick ->
    //    alerted_request_ids MUST keep msg-1 protected -> ZERO duplicate on new turn tat_5;
    //    once msg-1 disappears from Authoritative open_bot_requests, evicted after >24h!
    {
        let dir = VerifiedDir::ensure_private_dir(&cfg.state_dir).unwrap();
        let mut st = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
        for i in 0..210u64 {
            st.alerted_request_ids
                .insert(format!("old-msg-{i}"), t1 + 5_000 + i);
        }
        save_state_atomic(&dir, &st).unwrap();
    }
    let plus_25h = t1 + 90_000_000;
    // Tick under Unavailable at +25h: must NOT drop msg-1!
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Unavailable;
    run_tick(&cfg, &orca, &insp, &obs, plus_25h, false, true).unwrap();
    assert!(
        load_state_readonly(&cfg.state_dir)
            .unwrap()
            .unwrap()
            .alerted_request_ids
            .contains_key("msg-1"),
        "Unavailable tick at +25h must NOT evict alerted_request_ids"
    );

    // Recover Authoritative at +25h+60s with new turn tat_5 on CHAT_1 -> still ZERO duplicate!
    let t5 = plus_25h + 50_000;
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![open_req(
        10,
        CALLER_ID,
        "msg-1",
        CHAT_1,
        t1 - 2_000,
    )]);
    orca.set_chats(
        "developer",
        false,
        Ok(BotChatsResult {
            chats: vec![settled_chat(
                CHAT_1,
                t5,
                Some("failure"),
                Some(handoff(CALLER_ID, "handoff")),
            )],
            truncated: false,
        }),
    );
    let r_t5 = run_tick(&cfg, &orca, &insp, &obs, plus_25h + 60_000, false, true).unwrap();
    assert_eq!(
        r_t5.alerts_triggered, 0,
        "msg-1 must stay deduplicated after +25h + Unavailable"
    );
    let st_t5 = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(st_t5.alerted_request_ids.contains_key("msg-1"));
    assert!(
        !st_t5.alerted_request_ids.contains_key("old-msg-0"),
        "expired closed old-msg-0 should be GC'd under Authoritative"
    );

    // Now msg-1 is replied (disappears from Authoritative open_bot_requests) -> evicted (already >24h old)!
    *orca.open_requests.lock().unwrap() = OpenRequestsSnapshot::Authoritative(vec![]);
    run_tick(&cfg, &orca, &insp, &obs, plus_25h + 120_000, false, true).unwrap();
    let st_done = load_state_readonly(&cfg.state_dir).unwrap().unwrap();
    assert!(
        !st_done.alerted_request_ids.contains_key("msg-1"),
        "closed >24h msg-1 should be evicted once absent from Authoritative open_bot_requests"
    );

    let _ = fs::remove_dir_all(&home);
}
