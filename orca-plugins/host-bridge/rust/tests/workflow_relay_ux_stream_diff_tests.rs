//! Adversarial TDD suite (`t_ux03..t_ux05`) for CHX-226 reply_to isolation,
//! F16/A1, pause fallbacks, bounded zstd diff stats, and 321-tool tail backfill.
#![cfg(unix)]

mod common;

use std::fs;
use std::sync::atomic::Ordering;

use common::ux_fx::{
    ARCH_UUID, DEV_UUID, Fx, INST_1, ROOT_UUID, SHIP_UUID, T0, create_journal_db, hist_ev,
    ins_item, write_seg, zstd_json_diff_blob,
};
use common::{ok_resp, spawn_fake_upstream, write_json_line};
use host_bridge_probe::protocol::SystemClock;
use host_bridge_probe::relay_journal_facts::{
    diff_blob_lookup_count_for_test, reset_diff_blob_lookup_count_for_test,
};
use host_bridge_probe::relay_tail::{TailOptions, run_tail};
use host_bridge_probe::relay_topology::build_workflow_snapshot;
use rusqlite::Connection;
use serde_json::json;

#[test]
fn t_ux03_reply_to_isolation_f16_a1_and_truthful_pause_fallback() {
    let fx = Fx::new("ux03");
    let oconn = Connection::open(fx.orca_data.join("orchestration.db")).unwrap();
    oconn
        .execute_batch(
            "CREATE TABLE messages (id TEXT PRIMARY KEY, sequence INTEGER, from_handle TEXT, to_handle TEXT, subject TEXT, created_at TEXT, body TEXT, reply_to TEXT);
             CREATE TABLE bot_requests (message_id TEXT PRIMARY KEY, root_key TEXT, to_bot_id TEXT);
             CREATE TABLE open_bot_requests (message_id TEXT PRIMARY KEY);
             CREATE TABLE bot_request_outcomes (message_id TEXT PRIMARY KEY, outcome TEXT, ended_at TEXT, recorded_at TEXT);",
        )
        .unwrap();
    let root_h = format!("orca_session_id:{ROOT_UUID}");
    let arch_h = format!("orca_session_id:{ARCH_UUID}");
    for (id, seq, fh, th, subj, ts, body, rep) in [
        (
            "req-1",
            1,
            &root_h,
            &arch_h,
            "[CHX-241] 调研 1",
            "2027-01-01 10:00:00",
            "ask 1",
            None,
        ),
        (
            "rep-1",
            2,
            &arch_h,
            &root_h,
            "Re: 1",
            "2027-01-01 10:02:00",
            "READY\n\n第一轮架构调研已完成核心根因定位。\n---\n- 留痕：HEAD=abc1234",
            Some("req-1"),
        ),
        (
            "req-2",
            3,
            &root_h,
            &arch_h,
            "[CHX-241] 调研 2",
            "2027-01-01 10:05:00",
            "ask 2",
            None,
        ),
        (
            "rep-2-no",
            4,
            &arch_h,
            &root_h,
            "Re: 2",
            "2027-01-01 10:06:00",
            "NO_REPLY",
            Some("req-2"),
        ),
        (
            "rep-2-ok",
            5,
            &arch_h,
            &root_h,
            "Re: 2",
            "2027-01-01 10:07:00",
            "补充调研确认了二次边界结论。",
            Some("req-2"),
        ),
    ] {
        oconn
            .execute(
                "INSERT INTO messages VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                rusqlite::params![id, seq, fh, th, subj, ts, body, rep],
            )
            .unwrap();
    }
    for id in ["req-1", "req-2"] {
        oconn
            .execute(
                "INSERT INTO bot_requests VALUES (?1, 'rk', 'architect')",
                [id],
            )
            .unwrap();
        oconn.execute("INSERT INTO bot_request_outcomes VALUES (?1, 'replied', '2027-01-01 10:08:00', '2027-01-01 10:08:00')", [id]).unwrap();
    }
    drop(oconn);

    fs::create_dir_all(fx.orca_bots.join("shipper/reports")).unwrap();
    fs::write(
        fx.orca_bots.join("shipper/reports/CHX-241-ship.md"),
        "READY\n- F16_SHIPPER_STATIC_TRAP\n",
    )
    .unwrap();
    fs::create_dir_all(fx.staging.join("mochan-skills/CHX-241")).unwrap();
    fs::write(
        fx.staging.join("mochan-skills/CHX-241/dev-r1.md"),
        "DISK_DEV_REPORT_SHOULD_NOT_OVERRIDE_A1\n",
    )
    .unwrap();

    write_seg(
        &fx.relay_state,
        "mochan-skills-CHX-241",
        INST_1,
        &json!({
            "schemaVersion": 1, "relayId": "mochan-skills-CHX-241", "inst": INST_1, "segment": 1,
            "project": "mochan-skills", "issue": "CHX-241", "rootSessionId": ROOT_UUID,
            "outcome": "completed", "updatedAtMs": T0 + 30_000,
            "events": [
                hist_ev("CHX-241", INST_1, 1, "hop", "developer", DEV_UUID, T0 + 10_000, T0 + 15_000, None, "[CHX-241] 编码 r1", vec!["A1 持久化编码结论完整保留。"]),
                hist_ev("CHX-241", INST_1, 2, "hop", "shipper", SHIP_UUID, T0 + 16_000, T0 + 20_000, Some("installed_pending_acceptance"), "[CHX-241] 合并并重装", vec!["INSTALLED_PENDING_ACCEPTANCE", "Merge Commit: abc1234"]),
                hist_ev("CHX-241", INST_1, 2, "pause", "coordinator", ROOT_UUID, T0 + 20_000, T0 + 25_000, Some("installed_pending_acceptance"), "等待验收", vec!["INSTALLED_PENDING_ACCEPTANCE", "Merge Commit: abc1234", "Owner Confirmation: yes"]),
            ]
        }),
    );

    let v = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 35_000, "mochan-skills:CHX-241"),
    ))
    .unwrap();
    let nodes = v["activeWorkflow"]["nodes"].as_array().unwrap();
    assert_eq!(
        nodes.iter().find(|n| n["nodeId"] == "orch:req-1").unwrap()["conclusion"].as_str(),
        Some("第一轮架构调研已完成核心根因定位。")
    );
    assert_eq!(
        nodes.iter().find(|n| n["nodeId"] == "orch:req-2").unwrap()["conclusion"].as_str(),
        Some("补充调研确认了二次边界结论。")
    );
    assert_eq!(
        nodes.iter().find(|n| n["role"] == "developer").unwrap()["conclusion"].as_str(),
        Some("A1 持久化编码结论完整保留。")
    );
    let ship_c = nodes.iter().find(|n| n["role"] == "shipper").unwrap()["conclusion"]
        .as_str()
        .unwrap_or("");
    assert!(!ship_c.contains("F16_SHIPPER_STATIC_TRAP") && !ship_c.contains("Merge Commit"));
    let pause = nodes
        .iter()
        .find(|n| n["nodeId"].as_str().unwrap().starts_with("main:pause:"))
        .unwrap();
    assert_eq!(pause["title"].as_str(), Some("主会话 · 线上真机验收"));
    assert_eq!(
        pause["conclusion"].as_str(),
        Some("本次验收步骤已结束，未找到验收结论。")
    );
    assert!(
        !pause["summaryBullets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b.as_str().unwrap_or("").contains("Merge Commit"))
    );
}

#[test]
fn t_ux04_hunk_aware_zstd_diff_bounds_deletion_and_partial_flag() {
    let fx = Fx::new("ux04");
    let conn = create_journal_db(&fx.orca_data);
    conn.execute(
        "INSERT INTO journal_chat_state VALUES (?1, 'w', 'ep1', 90, 't-1')",
        [DEV_UUID],
    )
    .unwrap();
    ins_item(
        &conn,
        DEV_UUID,
        "t-1",
        1,
        0,
        0,
        Some("t-1"),
        "turn",
        None,
        &json!({"observedAt": T0 + 10_000, "body": {"kind":"turn","state":"completed","startedAt": T0 + 10_000}}),
        None,
    );

    let multi_diff = "Index: src/counter.rs\n--- a/src/counter.rs\n+++ b/src/counter.rs\n@@ -1,2 +1,3 @@\n fn step(mut i: i32) {\n-    ---\n+    +++i;\n+    i += 1;\n }\nIndex: docs/old-guide.md\n--- a/docs/old-guide.md\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-old doc line 1\n-old doc line 2\n";
    let multi_blob = zstd_json_diff_blob(multi_diff);
    ins_item(
        &conn,
        DEV_UUID,
        "d-multi",
        2,
        0,
        0,
        Some("t-1"),
        "diff",
        None,
        &json!({"observedAt": T0 + 10_100, "body": {"kind":"diff","path":"2 files"}}),
        Some(&multi_blob),
    );
    ins_item(
        &conn,
        DEV_UUID,
        "d-corrupt",
        3,
        0,
        0,
        Some("t-1"),
        "diff",
        None,
        &json!({"observedAt": T0 + 10_200, "body": {"kind":"diff","path":"src/bad.rs"}}),
        Some(&[0x01u8, 0x28, 0xB5, 0x2F, 0xFD, 0xFF, 0x00]),
    );
    ins_item(
        &conn,
        DEV_UUID,
        "d-trunc",
        4,
        0,
        0,
        Some("t-1"),
        "diff",
        None,
        &json!({"observedAt": T0 + 10_300, "body": {"kind":"diff","path":"src/trunc.rs"}}),
        Some(b"\"unterminated json diff"),
    );
    let huge = vec![b'a'; 1_048_600];
    ins_item(
        &conn,
        DEV_UUID,
        "d-huge",
        5,
        0,
        0,
        Some("t-1"),
        "diff",
        None,
        &json!({"observedAt": T0 + 10_400, "body": {"kind":"diff","path":"src/huge.rs"}}),
        Some(&huge),
    );

    let tmp_diff = zstd_json_diff_blob(
        "--- a/tmp/handoff-r1.md\n+++ /tmp/handoff-r1.md\n@@ -0,0 +1,1 @@\n+tmp line\n",
    );
    for idx in 6..=67i64 {
        ins_item(
            &conn,
            DEV_UUID,
            &format!("d-tmp-{idx}"),
            idx,
            0,
            0,
            Some("t-1"),
            "diff",
            None,
            &json!({"observedAt": T0 + 10_500, "body": {"kind":"diff","path":"/tmp/handoff-r1.md"}}),
            Some(&tmp_diff),
        );
    }
    drop(conn);

    write_seg(
        &fx.relay_state,
        "mochan-skills-CHX-242",
        INST_1,
        &json!({
            "schemaVersion": 1, "relayId": "mochan-skills-CHX-242", "inst": INST_1, "segment": 1,
            "project": "mochan-skills", "issue": "CHX-242", "rootSessionId": ROOT_UUID,
            "outcome": "completed", "updatedAtMs": T0 + 15_000,
            "events": [hist_ev("CHX-242", INST_1, 1, "hop", "developer", DEV_UUID, T0 + 10_000, T0 + 15_000, None, "[CHX-242] 编码 r1", vec![])]
        }),
    );

    let v = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 16_000, "mochan-skills:CHX-242"),
    ))
    .unwrap();
    let ds = &v["activeWorkflow"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["role"] == "developer")
        .unwrap()["diffStats"];
    assert_eq!(ds["category"].as_str(), Some("Code"));
    assert_eq!(ds["addedLines"].as_u64(), Some(2));
    assert_eq!(ds["deletedLines"].as_u64(), Some(1));
    assert_eq!(ds["partial"].as_bool(), Some(true));
    let tip = ds["breakdownTooltip"].as_str().unwrap();
    assert!(
        tip.contains("Code +2 / -1")
            && tip.contains("Docs +0 / -2")
            && tip.contains("Tmp +62 / -0")
            && tip.contains("部分统计：超限或损坏记录已略过")
            && !tip.contains("前 64 条"),
        "tip: {tip}"
    );

    // Inline small patch (output_blob = NULL, body.patch.truncated = false):
    // must count lines accurately, stay partial=false, and incur 0 Stage-2 BLOB lookups.
    let conn2 = Connection::open(fx.orca_data.join("agent-session-domain.db")).unwrap();
    conn2
        .execute(
            "INSERT INTO journal_chat_state VALUES (?1, 'w', 'ep1', 2, 't-inline')",
            [SHIP_UUID],
        )
        .unwrap();
    ins_item(
        &conn2,
        SHIP_UUID,
        "t-inline",
        1,
        0,
        0,
        Some("t-inline"),
        "turn",
        None,
        &json!({"observedAt": T0 + 20_000, "body": {"kind":"turn","state":"completed","startedAt": T0 + 20_000}}),
        None,
    );
    let inline_head = "diff --git a/src/inline_fix.rs b/src/inline_fix.rs\n--- a/src/inline_fix.rs\n+++ b/src/inline_fix.rs\n@@ -1,2 +1,4 @@\n fn a() {}\n-fn old() {}\n+fn new_one() {}\n+fn new_two() {}\n+fn new_three() {}\n";
    ins_item(
        &conn2,
        SHIP_UUID,
        "d-inline-small",
        2,
        0,
        0,
        Some("t-inline"),
        "diff",
        None,
        &json!({
            "observedAt": T0 + 20_100,
            "body": {
                "kind": "diff",
                "path": "src/inline_fix.rs",
                "patch": { "head": inline_head, "truncated": false }
            }
        }),
        None,
    );
    drop(conn2);

    write_seg(
        &fx.relay_state,
        "mochan-skills-CHX-243",
        INST_1,
        &json!({
            "schemaVersion": 1, "relayId": "mochan-skills-CHX-243", "inst": INST_1, "segment": 1,
            "project": "mochan-skills", "issue": "CHX-243", "rootSessionId": ROOT_UUID,
            "outcome": "completed", "updatedAtMs": T0 + 25_000,
            "events": [hist_ev("CHX-243", INST_1, 1, "hop", "developer", SHIP_UUID, T0 + 20_000, T0 + 25_000, None, "[CHX-243] 小补丁内联统计", vec![])]
        }),
    );

    reset_diff_blob_lookup_count_for_test();
    let v_inline = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 26_000, "mochan-skills:CHX-243"),
    ))
    .unwrap();
    assert_eq!(
        diff_blob_lookup_count_for_test(),
        0,
        "complete inline small patch (truncated=false) must incur 0 Stage-2 BLOB lookups"
    );
    let ds_inline = &v_inline["activeWorkflow"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["role"] == "developer")
        .unwrap()["diffStats"];
    assert_eq!(ds_inline["category"].as_str(), Some("Code"));
    assert_eq!(ds_inline["addedLines"].as_u64(), Some(3));
    assert_eq!(ds_inline["deletedLines"].as_u64(), Some(1));
    assert!(!ds_inline["partial"].as_bool().unwrap_or(false));
    assert!(ds_inline.get("partial").is_none());
    assert!(ds_inline["breakdownTooltip"].is_null());
}

#[test]
fn t_ux05_tail_backfill_321_tools_multi_turn_scope_and_no_reasoning_leak() {
    let fx = Fx::new("ux05");
    let conn = create_journal_db(&fx.orca_data);
    let mut seq = 1i64;
    let mut next_seq = || {
        let s = seq;
        seq += 1;
        s
    };

    let s = next_seq();
    ins_item(
        &conn,
        DEV_UUID,
        "t-old",
        s,
        0,
        0,
        Some("t-old"),
        "turn",
        None,
        &json!({"observedAt": T0, "body": {"kind":"turn","state":"completed","startedAt": T0}}),
        None,
    );
    let s = next_seq();
    ins_item(
        &conn,
        DEV_UUID,
        "m-old",
        s,
        0,
        0,
        Some("t-old"),
        "message",
        Some("assistant"),
        &json!({"observedAt": T0 + 100, "body": {"kind":"message","role":"assistant","blocks":[{"type":"text","text":"UNRELATED_OLD_TURN_LEAK"}]}}),
        None,
    );

    let s = next_seq();
    ins_item(
        &conn,
        DEV_UUID,
        "t-q1",
        s,
        0,
        0,
        Some("t-q1"),
        "turn",
        None,
        &json!({"observedAt": T0 + 10_000, "body": {"kind":"turn","state":"completed","startedAt": T0 + 10_000}}),
        None,
    );
    for r in 1..=3u32 {
        let s = next_seq();
        ins_item(
            &conn,
            DEV_UUID,
            &format!("m-r{r}"),
            s,
            0,
            0,
            Some("t-q1"),
            "message",
            Some("assistant"),
            &json!({"observedAt": T0 + 10_000 + u64::from(r) * 100, "body": {"kind":"message","role":"assistant","blocks":[{"type":"text","text": format!("第 {r} 轮中间结论：已完成子任务 {r} 的完整校验。")}]}}),
            None,
        );
    }
    for (id, hid, sub, role, txt) in [
        ("m-reason", 0, 0, "reasoning", "SECRET_REASONING_THOUGHT"),
        ("m-hidden", 1, 0, "assistant", "HIDDEN_MUST_SKIP"),
        ("m-sub", 0, 1, "assistant", "SUBAGENT_MUST_SKIP"),
        ("m-noreply", 0, 0, "assistant", "NO_REPLY"),
    ] {
        let s = next_seq();
        ins_item(
            &conn,
            DEV_UUID,
            id,
            s,
            hid,
            sub,
            Some("t-q1"),
            "message",
            Some(role),
            &json!({"observedAt": T0 + 10_400 + s as u64, "body": {"kind":"message","role":role,"blocks":[{"type":"text","text":txt}]}}),
            None,
        );
    }

    let s = next_seq();
    ins_item(
        &conn,
        DEV_UUID,
        "t-q2",
        s,
        0,
        0,
        Some("t-q2"),
        "turn",
        None,
        &json!({"observedAt": T0 + 11_000, "body": {"kind":"turn","state":"running","startedAt": T0 + 11_000}}),
        None,
    );
    for r in 4..=7u32 {
        let txt = if r == 7 {
            format!(
                "第 7 轮长结论：{}",
                "完整保留全部自然段不被三百六十字截断的验收内容。".repeat(20)
            )
        } else {
            format!("第 {r} 轮中间结论：推进实现与单测验证。")
        };
        let s = next_seq();
        ins_item(
            &conn,
            DEV_UUID,
            &format!("m-r{r}"),
            s,
            0,
            0,
            Some("t-q2"),
            "message",
            Some("assistant"),
            &json!({"observedAt": T0 + 11_000 + u64::from(r) * 100, "body": {"kind":"message","role":"assistant","blocks":[{"type":"text","text": txt}]}}),
            None,
        );
    }
    for t in 1..=321i64 {
        let s = next_seq();
        ins_item(
            &conn,
            DEV_UUID,
            &format!("tc-{t}"),
            s,
            0,
            0,
            Some("t-q2"),
            "tool-call",
            None,
            &json!({"observedAt": T0 + 12_000 + t as u64, "body": {"kind":"tool-call","name":"read_file","state":"completed","input":{"Path":"src/a.rs"}}}),
            None,
        );
    }
    let last_seq = seq - 1;
    conn.execute(
        "INSERT INTO journal_chat_state VALUES (?1, 'w', 'ep1', ?2, 't-q2')",
        rusqlite::params![DEV_UUID, last_seq],
    )
    .unwrap();
    drop(conn);

    let base_opts = |force_sqlite: bool| TailOptions {
        session_id: DEV_UUID.to_string(),
        cursor_source: None,
        cursor_epoch: None,
        cursor_seq: None,
        last_working: None,
        last_turn_state: None,
        hop_send_started_at_ms: Some(T0 + 9_500),
        baseline_turn_at_ms: Some(T0),
        limit: 200,
        orca_data_dir: fx.orca_data.clone(),
        force_sqlite,
    };
    let tv = serde_json::to_value(run_tail(&base_opts(true), &SystemClock).unwrap()).unwrap();
    let rounds = tv["progressRounds"].as_array().unwrap();
    assert_eq!(rounds.len(), 7);
    assert!(
        rounds[0]["text"]
            .as_str()
            .unwrap()
            .contains("第 1 轮中间结论")
    );
    assert!(
        rounds[6]["text"].as_str().unwrap().chars().count() > 400
            && rounds[6]["isLatest"].as_bool() == Some(true)
    );
    assert!(
        rounds[6]["toolSummary"]
            .as_str()
            .unwrap_or("")
            .contains("321")
    );
    let t_str = tv.to_string();
    assert!(
        !t_str.contains("SECRET_REASONING_THOUGHT")
            && !t_str.contains("UNRELATED_OLD_TURN_LEAK")
            && !t_str.contains("HIDDEN_MUST_SKIP")
            && !t_str.contains("SUBAGENT_MUST_SKIP")
    );

    let tail_seq = last_seq as u64;
    let (_hits, stop, handle) = spawn_fake_upstream(
        &fx.orca_data,
        "rt-ux05",
        "tok-ux05",
        move |req, stream| {
            let id = req["id"].as_str().unwrap_or("1");
            let resp = json!({
                "ok": true,
                "page": {
                    "epoch": "ep1", "working": true, "liveCursor": { "epoch": "ep1", "sequence": tail_seq },
                    "latestTurn": { "itemId": "t-q2", "turn": { "state": "running", "startedAt": T0 + 11_000 } },
                    "items": [
                        { "itemId": "m-reason-live", "sequence": tail_seq - 1, "sequenceIndex": 0, "ordinal": 0, "observedAt": T0 + 13_000, "turnScope": { "turnItemId": "t-q2" }, "body": { "kind": "message", "role": "reasoning", "blocks": [{ "type": "text", "text": "LIVE_REASONING_LEAK" }] } },
                        { "itemId": "tc-321", "sequence": tail_seq, "sequenceIndex": 0, "ordinal": 0, "observedAt": T0 + 13_100, "turnScope": { "turnItemId": "t-q2" }, "body": { "kind": "tool-call", "name": "read_file", "state": "completed" } }
                    ]
                }
            });
            write_json_line(stream, &ok_resp(id, "rt-ux05", resp));
        },
    );
    let tov = serde_json::to_value(run_tail(&base_opts(false), &SystemClock).unwrap()).unwrap();
    stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();

    assert_eq!(tov["source"].as_str(), Some("orcad_history"));
    assert_eq!(tov["cursor"]["source"].as_str(), Some("orcad_history"));
    assert_eq!(tov["progressRounds"].as_array().unwrap().len(), 7);
    assert!(
        !tov.to_string().contains("LIVE_REASONING_LEAK")
            && !tov.to_string().contains("UNRELATED_OLD_TURN_LEAK")
    );
}
