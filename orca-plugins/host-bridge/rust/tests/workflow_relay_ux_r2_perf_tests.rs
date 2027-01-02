//! Adversarial TDD suite (`RF-3`, `RF-7`) for CHX-226 R2 two-phase diff BLOB bounds
//! and dual-source cleaned-text backfill bytes.
#![cfg(unix)]

mod common;

use std::sync::atomic::Ordering;

use common::ux_fx::{
    DEV_UUID, Fx, INST_1, ROOT_UUID, SHIP_UUID, T0, create_journal_db, hist_ev, ins_item,
    write_seg, zstd_json_diff_blob,
};
use common::{ok_resp, spawn_fake_upstream, write_json_line};
use host_bridge_probe::protocol::SystemClock;
use host_bridge_probe::relay_journal_facts::{
    diff_blob_lookup_count_for_test, reset_diff_blob_lookup_count_for_test,
};
use host_bridge_probe::relay_tail::{TailOptions, run_tail};
use host_bridge_probe::relay_topology::build_workflow_snapshot;
use serde_json::json;

#[test]
fn t_r2_03_rf3_two_phase_diff_blob_lookup_bounds() {
    let fx = Fx::new("r2-03");
    let conn = create_journal_db(&fx.orca_data);
    let code_blob = zstd_json_diff_blob(
        "diff --git a/src/m.rs b/src/m.rs\n--- a/src/m.rs\n+++ b/src/m.rs\n@@ -1,1 +1,2 @@\n fn a(){}\n+fn b(){}\n",
    );
    let docs_blob = zstd_json_diff_blob(
        "diff --git a/README.md b/README.md\n--- a/README.md\n+++ b/README.md\n@@ -1,1 +1,2 @@\n hi\n+more\n",
    );

    // Non-owned historical turn at T0 with 10 diff rows
    ins_item(
        &conn,
        DEV_UUID,
        "t-old",
        1,
        0,
        0,
        Some("t-old"),
        "turn",
        None,
        &json!({"observedAt": T0, "body": {"kind":"turn","state":"completed","startedAt": T0}}),
        None,
    );
    for i in 0..10i64 {
        ins_item(
            &conn,
            DEV_UUID,
            &format!("d-old-{i}"),
            2 + i,
            0,
            0,
            Some("t-old"),
            "diff",
            None,
            &json!({"observedAt": T0 + 100 + i as u64, "body": {"kind":"diff","path":"src/old.rs"}}),
            Some(&code_blob),
        );
    }

    // Owned turn at T0 + 21_000 (initially zero diff rows)
    ins_item(
        &conn,
        DEV_UUID,
        "t-hop1",
        20,
        0,
        0,
        Some("t-hop1"),
        "turn",
        None,
        &json!({"observedAt": T0 + 21_000, "body": {"kind":"turn","state":"completed","startedAt": T0 + 21_000}}),
        None,
    );
    ins_item(
        &conn,
        DEV_UUID,
        "m-hop1",
        21,
        0,
        0,
        Some("t-hop1"),
        "message",
        Some("assistant"),
        &json!({"observedAt": T0 + 21_100, "body": {"kind":"message","role":"assistant","blocks":[{"type":"text","text":"已完成本轮核心修改。"}]}}),
        None,
    );
    conn.execute(
        "INSERT INTO journal_chat_state VALUES (?1, 'w', 'ep1', 21, 't-hop1')",
        [DEV_UUID],
    )
    .unwrap();

    write_seg(
        &fx.relay_state,
        "mochan-skills-CHX-253",
        INST_1,
        &json!({
            "schemaVersion": 1, "relayId": "mochan-skills-CHX-253", "inst": INST_1, "segment": 1,
            "project": "mochan-skills", "issue": "CHX-253", "rootSessionId": ROOT_UUID,
            "outcome": "completed", "updatedAtMs": T0 + 25_000,
            "events": [hist_ev("CHX-253", INST_1, 1, "hop", "developer", DEV_UUID, T0 + 20_000, T0 + 25_000, None, "[CHX-253] 编码 r1", vec![])]
        }),
    );

    // Phase A: only non-owned diffs exist -> MUST do 0 Stage-2 BLOB point-lookups!
    reset_diff_blob_lookup_count_for_test();
    let v0 = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 26_000, "mochan-skills:CHX-253"),
    ))
    .unwrap();
    assert_eq!(
        diff_blob_lookup_count_for_test(),
        0,
        "RF-3: non-owned historical diffs must incur 0 BLOB lookups"
    );
    let dev0 = v0["activeWorkflow"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["role"] == "developer")
        .unwrap();
    assert!(dev0["diffStats"].is_null());

    // Phase B: insert 75 owned diff rows (first 64 Code +1, rows 65..=75 Docs +1) -> all 75 counted completely!
    for i in 0..75i64 {
        let (path, blob) = if i < 64 {
            ("src/m.rs", &code_blob)
        } else {
            ("README.md", &docs_blob)
        };
        ins_item(
            &conn,
            DEV_UUID,
            &format!("d-own-{i:03}"),
            30 + i,
            0,
            0,
            Some("t-hop1"),
            "diff",
            None,
            &json!({"observedAt": T0 + 21_200 + i as u64, "body": {"kind":"diff","path": path}}),
            Some(blob),
        );
    }
    conn.execute(
        "UPDATE journal_chat_state SET last_sequence = 110 WHERE session_id = ?1",
        [DEV_UUID],
    )
    .unwrap();

    reset_diff_blob_lookup_count_for_test();
    let v1 = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 26_000, "mochan-skills:CHX-253"),
    ))
    .unwrap();
    assert_eq!(
        diff_blob_lookup_count_for_test(),
        75,
        "RF-3/CHX-229: 75 owned diff rows must all be queried via Stage-2 BLOB point-lookups"
    );
    let ds = &v1["activeWorkflow"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["role"] == "developer")
        .unwrap()["diffStats"];
    assert_eq!(ds["category"].as_str(), Some("Code"));
    assert_eq!(ds["addedLines"].as_u64(), Some(64));
    assert_eq!(ds["deletedLines"].as_u64(), Some(0));
    assert!(!ds["partial"].as_bool().unwrap_or(false));
    assert!(ds.get("partial").is_none());
    assert_eq!(
        ds["breakdownTooltip"].as_str(),
        Some("Code +64 / -0 · Docs +11 / -0"),
        "all 64 Code + 11 Docs rows must be completely aggregated without partial truncation"
    );

    // Phase C: single-hop complete inline small patch (output_blob = NULL, truncated = false)
    // must incur 0 Stage-2 BLOB lookups and compute accurate line deltas with partial = false.
    ins_item(
        &conn,
        SHIP_UUID,
        "t-inline-c",
        1,
        0,
        0,
        Some("t-inline-c"),
        "turn",
        None,
        &json!({"observedAt": T0 + 30_000, "body": {"kind":"turn","state":"completed","startedAt": T0 + 30_000}}),
        None,
    );
    let inline_patch = "diff --git a/docs/note.md b/docs/note.md\n--- a/docs/note.md\n+++ b/docs/note.md\n@@ -1,2 +1,3 @@\n title\n-old\n+new 1\n+new 2\n";
    ins_item(
        &conn,
        SHIP_UUID,
        "d-inline-c",
        2,
        0,
        0,
        Some("t-inline-c"),
        "diff",
        None,
        &json!({
            "observedAt": T0 + 30_100,
            "body": {
                "kind": "diff",
                "path": "docs/note.md",
                "patch": { "head": inline_patch, "truncated": false }
            }
        }),
        None,
    );
    conn.execute(
        "INSERT INTO journal_chat_state VALUES (?1, 'w', 'ep1', 2, 't-inline-c')",
        [SHIP_UUID],
    )
    .unwrap();
    drop(conn);

    write_seg(
        &fx.relay_state,
        "mochan-skills-CHX-254",
        INST_1,
        &json!({
            "schemaVersion": 1, "relayId": "mochan-skills-CHX-254", "inst": INST_1, "segment": 1,
            "project": "mochan-skills", "issue": "CHX-254", "rootSessionId": ROOT_UUID,
            "outcome": "completed", "updatedAtMs": T0 + 35_000,
            "events": [hist_ev("CHX-254", INST_1, 1, "hop", "developer", SHIP_UUID, T0 + 30_000, T0 + 35_000, None, "[CHX-254] 内联补丁验证", vec![])]
        }),
    );

    reset_diff_blob_lookup_count_for_test();
    let v2 = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 36_000, "mochan-skills:CHX-254"),
    ))
    .unwrap();
    assert_eq!(
        diff_blob_lookup_count_for_test(),
        0,
        "Phase C: complete inline small patch (truncated=false) must perform 0 Stage-2 BLOB lookups"
    );
    let ds_c = &v2["activeWorkflow"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["role"] == "developer")
        .unwrap()["diffStats"];
    assert_eq!(ds_c["category"].as_str(), Some("Docs"));
    assert_eq!(ds_c["addedLines"].as_u64(), Some(2));
    assert_eq!(ds_c["deletedLines"].as_u64(), Some(1));
    assert!(!ds_c["partial"].as_bool().unwrap_or(false));
    assert!(ds_c.get("partial").is_none());
    assert!(ds_c["breakdownTooltip"].is_null());
}

#[test]
fn t_r2_05_rf7_backfill_cleaned_qualified_bytes_dual_source() {
    let fx = Fx::new("r2-05");
    let conn = create_journal_db(&fx.orca_data);

    // Unqualified old turn (ts = T0 <= baseline T0)
    ins_item(
        &conn,
        DEV_UUID,
        "t-unrelated",
        1,
        0,
        0,
        Some("t-unrelated"),
        "turn",
        None,
        &json!({"observedAt": T0, "body": {"kind":"turn","state":"completed","startedAt": T0}}),
        None,
    );
    // Qualifying turn at seq = 2 (earliest_pos = (2, 0, 0))
    ins_item(
        &conn,
        DEV_UUID,
        "t-q1",
        2,
        0,
        0,
        Some("t-q1"),
        "turn",
        None,
        &json!({"observedAt": T0 + 10_000, "body": {"kind":"turn","state":"running","startedAt": T0 + 10_000}}),
        None,
    );
    // Target earliest qualifying conclusion in BACKFILL BATCH 2 (seq = 3)
    ins_item(
        &conn,
        DEV_UUID,
        "m-batch2-goal",
        3,
        0,
        0,
        Some("t-q1"),
        "message",
        Some("assistant"),
        &json!({"observedAt": T0 + 10_100, "body": {"kind":"message","role":"assistant","blocks":[{"type":"text","text":"批次二最早合格结论：必须跨过超大围栏与无关回合完整保留。"}]}}),
        None,
    );

    // Total items = 500; initial window limit = 200 -> seq 301..=500
    // Backfill batch 1 (256 items) -> seq 45..=300
    // Backfill batch 2 (<= 256 items) -> seq 1..=44 (contains m-batch2-goal at seq=3)
    let huge_fence = format!(
        "第一批短说明：已定位模块。\n```json\n{}\n```",
        "x".repeat(75_000)
    );
    let huge_tool_json = "y".repeat(75_000);
    let huge_unqual = "无关历史回合超长正文内容，不应计入回补字节上限。".repeat(2_000);
    for seq in 4..=500i64 {
        if seq == 120 {
            ins_item(
                &conn,
                DEV_UUID,
                "m-batch1-fenced",
                seq,
                0,
                0,
                Some("t-q1"),
                "message",
                Some("assistant"),
                &json!({
                    "observedAt": T0 + 10_000 + seq as u64,
                    "body": {
                        "kind": "message",
                        "role": "assistant",
                        "blocks": [
                            { "type": "text", "text": huge_fence },
                            { "type": "tool-call", "name": "run_command", "state": "completed", "input": { "blob": huge_tool_json } }
                        ]
                    }
                }),
                None,
            );
        } else if seq == 180 {
            ins_item(
                &conn,
                DEV_UUID,
                "m-batch1-unqual",
                seq,
                0,
                0,
                Some("t-unrelated"),
                "message",
                Some("assistant"),
                &json!({
                    "observedAt": T0 + 10_000 + seq as u64,
                    "body": { "kind": "message", "role": "assistant", "blocks": [{ "type": "text", "text": huge_unqual }] }
                }),
                None,
            );
        } else {
            ins_item(
                &conn,
                DEV_UUID,
                &format!("tc-{seq}"),
                seq,
                0,
                0,
                Some("t-q1"),
                "tool-call",
                None,
                &json!({"observedAt": T0 + 10_000 + seq as u64, "body": {"kind":"tool-call","name":"read_file","state":"completed","input":{"Path":"src/a.rs"}}}),
                None,
            );
        }
    }
    conn.execute(
        "INSERT INTO journal_chat_state VALUES (?1, 'w', 'ep1', 500, 't-q1')",
        [DEV_UUID],
    )
    .unwrap();
    drop(conn);

    let make_opts = |force_sqlite: bool| TailOptions {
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

    let sql_out = serde_json::to_value(run_tail(&make_opts(true), &SystemClock).unwrap()).unwrap();
    let sql_rounds = sql_out["progressRounds"].as_array().unwrap();
    assert!(
        sql_rounds.iter().any(|r| r["text"]
            .as_str()
            .unwrap_or("")
            .contains("批次二最早合格结论")),
        "RF-7 sqlite_journal must reach batch 2 and keep earliest qualifying round: {sql_rounds:?}"
    );
    assert!(
        sql_rounds
            .iter()
            .any(|r| r["text"].as_str().unwrap_or("").contains("第一批短说明")),
        "RF-7 sqlite_journal must keep cleaned batch 1 round: {sql_rounds:?}"
    );
    assert!(
        !sql_out.to_string().contains("无关历史回合超长正文"),
        "unqualified turn text must never leak"
    );

    let orcad_window: Vec<_> = (301..=500u64)
        .map(|s| {
            json!({
                "itemId": format!("tc-{s}"),
                "sequence": s,
                "sequenceIndex": 0,
                "ordinal": 0,
                "observedAt": T0 + 10_000 + s,
                "turnScope": { "turnItemId": "t-q1" },
                "body": { "kind": "tool-call", "name": "read_file", "state": "completed", "input": { "Path": "src/a.rs" } }
            })
        })
        .collect();
    let (_hits, stop, handle) = spawn_fake_upstream(
        &fx.orca_data,
        "rt-r2-05",
        "tok-r2-05",
        move |req, stream| {
            let id = req["id"].as_str().unwrap_or("1");
            let resp = json!({
                "ok": true,
                "page": {
                    "epoch": "ep1",
                    "working": true,
                    "liveCursor": { "epoch": "ep1", "sequence": 500 },
                    "latestTurn": { "itemId": "t-q1", "turn": { "state": "running", "startedAt": T0 + 10_000 } },
                    "items": orcad_window
                }
            });
            write_json_line(stream, &ok_resp(id, "rt-r2-05", resp));
        },
    );
    let orcad_out =
        serde_json::to_value(run_tail(&make_opts(false), &SystemClock).unwrap()).unwrap();
    stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();

    assert_eq!(orcad_out["source"].as_str(), Some("orcad_history"));
    assert_eq!(
        orcad_out["progressRounds"], sql_out["progressRounds"],
        "RF-7: orcad_history and sqlite_journal must produce identical progressRounds"
    );
}
