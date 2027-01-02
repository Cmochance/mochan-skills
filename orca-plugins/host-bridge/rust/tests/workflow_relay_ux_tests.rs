//! Adversarial TDD suite (`t_ux01..t_ux02`) for CHX-226 stage naming
//! and disjoint turn attribution.
#![cfg(unix)]

mod common;

use common::ux_fx::{
    ALYSE_UUID, ARCH_UUID, DEV_UUID, Fx, INST_1, PV_UUID, REV_UUID, ROOT_UUID, SHIP_UUID, T0,
    create_journal_db, hist_ev, ins_item, write_relay, write_seg, zstd_json_diff_blob,
};
use host_bridge_probe::relay_topology::build_workflow_snapshot;
use rusqlite::Connection;
use serde_json::json;

#[test]
fn t_ux01_stage_titles_21_nodes_fix_branch_and_four_color_is_current() {
    let fx = Fx::new("ux01");
    let oconn = Connection::open(fx.orca_data.join("orchestration.db")).unwrap();
    oconn
        .execute_batch(
            "CREATE TABLE messages (id TEXT PRIMARY KEY, sequence INTEGER, from_handle TEXT, to_handle TEXT, subject TEXT, created_at TEXT, body TEXT, reply_to TEXT);
             CREATE TABLE bot_requests (message_id TEXT PRIMARY KEY, root_key TEXT, to_bot_id TEXT);
             CREATE TABLE open_bot_requests (message_id TEXT PRIMARY KEY);
             CREATE TABLE bot_request_outcomes (message_id TEXT PRIMARY KEY, outcome TEXT, ended_at TEXT, recorded_at TEXT);",
        )
        .unwrap();
    oconn
        .execute(
            "INSERT INTO messages VALUES ('m-arch', 1, ?1, ?2, '[CHX-230] 调研 fix/chx230-branch', '2027-01-01 10:00:00', 'req', NULL)",
            (format!("orca_session_id:{ROOT_UUID}"), format!("orca_session_id:{ARCH_UUID}")),
        )
        .unwrap();
    oconn
        .execute(
            "INSERT INTO bot_requests VALUES ('m-arch', 'rk', 'architect')",
            [],
        )
        .unwrap();
    oconn
        .execute("INSERT INTO bot_request_outcomes VALUES ('m-arch', 'replied', '2027-01-01 10:05:00', '2027-01-01 10:05:00')", [])
        .unwrap();
    drop(oconn);

    type HopSpec<'a> = (
        u32,
        &'a str,
        &'a str,
        &'a str,
        u64,
        u64,
        Option<&'a str>,
        &'a str,
    );
    let specs: &[HopSpec<'_>] = &[
        (
            1,
            "hop",
            "plan-verifier",
            PV_UUID,
            10_000,
            11_000,
            None,
            "[CHX-230] 方案审校 plan-r1 fix/chx230-hotfix",
        ),
        (
            2,
            "hop",
            "alyse",
            ALYSE_UUID,
            12_000,
            13_000,
            None,
            "[CHX-230] 方案核实 plan-r1",
        ),
        (
            3,
            "hop",
            "plan-verifier",
            PV_UUID,
            14_000,
            15_000,
            None,
            "[CHX-230] 方案审校 plan-r2",
        ),
        (
            4,
            "hop",
            "alyse",
            ALYSE_UUID,
            16_000,
            17_000,
            Some("plan_finalized"),
            "[CHX-230] 方案定稿 plan-r2",
        ),
        (
            4,
            "pause",
            "coordinator",
            ROOT_UUID,
            17_000,
            18_000,
            Some("plan_finalized"),
            "[CHX-230] 方案定稿",
        ),
        (
            5,
            "hop",
            "developer",
            DEV_UUID,
            18_000,
            20_000,
            None,
            "[CHX-230] 编码实现 r1 fix/chx230-hotfix",
        ),
        (
            6,
            "hop",
            "reviewer",
            REV_UUID,
            21_000,
            22_000,
            None,
            "[CHX-230] 代码审查 R1",
        ),
        (
            7,
            "hop",
            "alyse",
            ALYSE_UUID,
            23_000,
            24_000,
            None,
            "[CHX-230] 三方核验",
        ),
        (
            8,
            "hop",
            "plan-verifier",
            PV_UUID,
            25_000,
            26_000,
            None,
            "[CHX-230] 修复方案审校 fix-r1",
        ),
        (
            9,
            "hop",
            "alyse",
            ALYSE_UUID,
            27_000,
            28_000,
            None,
            "[CHX-230] 修复方案核实 fix-r1",
        ),
        (
            10,
            "hop",
            "developer",
            DEV_UUID,
            29_000,
            30_000,
            None,
            "[CHX-230] 审查问题返修 r2",
        ),
        (
            11,
            "hop",
            "reviewer",
            REV_UUID,
            31_000,
            32_000,
            None,
            "[CHX-230] 二轮代码审查 R2",
        ),
        (
            12,
            "hop",
            "alyse",
            ALYSE_UUID,
            33_000,
            34_000,
            None,
            "[CHX-230] 二轮终核 review-R2",
        ),
        (
            13,
            "hop",
            "shipper",
            SHIP_UUID,
            35_000,
            36_000,
            Some("pr_ready_for_merge"),
            "[CHX-230] 推送分支开 PR",
        ),
        (
            13,
            "pause",
            "coordinator",
            ROOT_UUID,
            36_000,
            37_000,
            Some("pr_ready_for_merge"),
            "PR ready",
        ),
        (
            14,
            "hop",
            "shipper",
            SHIP_UUID,
            37_000,
            38_000,
            Some("installed_pending_acceptance"),
            "[CHX-230] 合并代码与本机重装",
        ),
        (
            14,
            "pause",
            "coordinator",
            ROOT_UUID,
            38_000,
            39_000,
            Some("installed_pending_acceptance"),
            "等待真机验收",
        ),
        (
            15,
            "hop",
            "shipper",
            SHIP_UUID,
            39_000,
            40_000,
            None,
            "[CHX-230] 验收通过清理归档",
        ),
    ];
    let events: Vec<_> = specs
        .iter()
        .map(|&(h, et, r, s, a, b, rs, sj)| {
            hist_ev(
                "CHX-230",
                INST_1,
                h,
                et,
                r,
                s,
                T0 + a,
                T0 + b,
                rs,
                sj,
                vec![],
            )
        })
        .collect();
    write_seg(
        &fx.relay_state,
        "mochan-skills-CHX-230",
        INST_1,
        &json!({
            "schemaVersion": 1, "relayId": "mochan-skills-CHX-230", "inst": INST_1, "segment": 1,
            "project": "mochan-skills", "issue": "CHX-230", "rootSessionId": ROOT_UUID,
            "outcome": "completed", "updatedAtMs": T0 + 40_000, "events": events
        }),
    );

    let v = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 41_000, "mochan-skills:CHX-230"),
    ))
    .unwrap();
    let json_str = v.to_string();
    assert!(!json_str.contains("hasTrustedWindow") && !json_str.contains("requestMessageId"));
    let nodes = v["activeWorkflow"]["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 21);
    let titles: Vec<&str> = nodes.iter().map(|n| n["title"].as_str().unwrap()).collect();
    assert_eq!(
        titles,
        vec![
            "主会话 · 需求讨论与立项",
            "architect · 前置技术调研",
            "主会话 · 方向对齐与路线拍板",
            "plan-verifier · 初版方案审校",
            "alyse · 首轮审校核实与修补",
            "plan-verifier · 修改后二轮方案审校",
            "alyse · 二轮审校核实定稿",
            "主会话 · 方案确认与派发编码",
            "developer · 初版编码实现",
            "reviewer · 初版代码审查",
            "alyse · 首轮审查三方核验",
            "plan-verifier · 返修方案审校",
            "alyse · 返修方案核实定稿",
            "developer · 审查问题返修",
            "reviewer · 修改后二轮审查",
            "alyse · 二轮复审终核收口",
            "shipper · 推送分支与 CI 体检",
            "主会话 · 确认合并 PR",
            "shipper · 合并代码与本机重装",
            "主会话 · 线上真机验收",
            "shipper · 环境清理与工单归档",
        ]
    );
    assert!(nodes.iter().all(|n| n["subtitle"].as_str() == Some("")
        && n["isCurrent"].as_bool() == Some(false)
        && n["statusColor"].as_str() == Some("green")));
    assert_eq!(
        v["instances"][0]["currentLabel"].as_str(),
        Some("shipper · 环境清理与工单归档")
    );

    let mut u_ev = hist_ev(
        "CHX-231",
        "1111222233334444",
        1,
        "hop",
        "developer",
        DEV_UUID,
        T0 + 45_000,
        T0 + 50_000,
        None,
        "[CHX-231] 编码 r1",
        vec![],
    );
    u_ev["outcome"] = json!("unconfirmed");
    write_seg(
        &fx.relay_state,
        "mochan-skills-CHX-231",
        "1111222233334444",
        &json!({
            "schemaVersion": 1, "relayId": "mochan-skills-CHX-231", "inst": "1111222233334444", "segment": 1,
            "project": "mochan-skills", "issue": "CHX-231", "rootSessionId": ROOT_UUID,
            "outcome": "unconfirmed", "updatedAtMs": T0 + 50_000, "events": [u_ev]
        }),
    );
    let vu = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 51_000, "mochan-skills:CHX-231"),
    ))
    .unwrap();
    let unodes = vu["activeWorkflow"]["nodes"].as_array().unwrap();
    assert!(
        unodes
            .iter()
            .all(|n| n["isCurrent"].as_bool() == Some(false))
    );
    assert_eq!(
        unodes.last().unwrap()["statusColor"].as_str(),
        Some("orange")
    );

    write_relay(
        &fx.relay_state,
        "mochan-skills-CHX-232",
        &json!({
            "schema_version": 1, "relay_id": "mochan-skills-CHX-232", "chain_instance_id": "aaaa1111bbbb2222",
            "issue": "CHX-232", "project": "mochan-skills", "root_coordinator_session_id": ROOT_UUID,
            "status": "active", "active_hop_seq": 1, "active_bot": "developer", "active_chat_id": DEV_UUID,
            "updated_at_ms": T0 + 60_000,
            "hops": [{ "hop_seq": 1, "to_bot": "developer", "to_chat_id": DEV_UUID, "send_started_at_ms": T0 + 55_000, "dispatched_at_ms": T0 + 55_500, "subject": "[CHX-232] 编码 r1" }]
        }),
    );
    let va = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 61_000, "mochan-skills:CHX-232"),
    ))
    .unwrap();
    let anodes = va["activeWorkflow"]["nodes"].as_array().unwrap();
    assert_eq!(
        anodes
            .iter()
            .filter(|n| n["isCurrent"].as_bool() == Some(true))
            .count(),
        1
    );
    assert_eq!(anodes.last().unwrap()["statusColor"].as_str(), Some("blue"));
}

#[test]
fn t_ux02_disjoint_turn_attribution_and_single_count_guarantee() {
    let fx = Fx::new("ux02");
    let conn = create_journal_db(&fx.orca_data);
    conn.execute(
        "INSERT INTO journal_chat_state VALUES (?1, 'w', 'ep1', 20, 't-19000')",
        [DEV_UUID],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO journal_chat_state VALUES (?1, 'w', 'ep1', 2, 't-kickoff')",
        [ROOT_UUID],
    )
    .unwrap();
    ins_item(
        &conn,
        ROOT_UUID,
        "t-kickoff",
        1,
        0,
        0,
        Some("t-kickoff"),
        "turn",
        None,
        &json!({"observedAt": T0 + 8_000, "body": {"kind":"turn","state":"completed","startedAt": T0 + 8_000}}),
        None,
    );
    ins_item(
        &conn,
        ROOT_UUID,
        "m-kickoff",
        2,
        0,
        0,
        Some("t-kickoff"),
        "message",
        Some("assistant"),
        &json!({"observedAt": T0 + 8_100, "body": {"kind":"message","role":"assistant","blocks":[{"type":"text","text":"KICKOFF_SHOULD_NOT_CLAIM"}]}}),
        None,
    );

    for (tid, seq, ts, msg) in [
        ("t-15000", 1i64, T0 + 15_000, "STEP1_TURN_15000"),
        ("t-15001", 3, T0 + 15_001, "GAP_TURN_15001_UNCLAIMED"),
        ("t-17999", 5, T0 + 17_999, "GAP_TURN_17999_UNCLAIMED"),
        ("t-18000", 7, T0 + 18_000, "STEP2_TURN_18000"),
        ("t-19000", 9, T0 + 19_000, "STEP2_TURN_19000"),
    ] {
        ins_item(
            &conn,
            DEV_UUID,
            tid,
            seq,
            0,
            0,
            Some(tid),
            "turn",
            None,
            &json!({"observedAt": ts, "body": {"kind":"turn","state":"completed","startedAt": ts}}),
            None,
        );
        let msg_ts = if tid == "t-15000" {
            T0 + 22_000
        } else {
            ts + 100
        };
        ins_item(
            &conn,
            DEV_UUID,
            &format!("m-{tid}"),
            seq + 1,
            0,
            0,
            Some(tid),
            "message",
            Some("assistant"),
            &json!({"observedAt": msg_ts, "body": {"kind":"message","role":"assistant","blocks":[{"type":"text","text": msg}]}}),
            None,
        );
    }
    let diff1 = zstd_json_diff_blob(
        "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,1 +1,2 @@\n fn a(){}\n+fn b(){}\n",
    );
    ins_item(
        &conn,
        DEV_UUID,
        "d-1",
        11,
        0,
        0,
        Some("t-15000"),
        "diff",
        None,
        &json!({"observedAt": T0 + 15_050, "body": {"kind":"diff","path":"src/a.rs"}}),
        Some(&diff1),
    );
    ins_item(
        &conn,
        DEV_UUID,
        "u-17500",
        12,
        0,
        0,
        None,
        "message",
        Some("assistant"),
        &json!({"observedAt": T0 + 17_500, "body": {"kind":"message","role":"assistant","blocks":[{"type":"text","text":"UNATTR_STEP1_OK"}]}}),
        None,
    );
    drop(conn);

    let make_r240 = |base: Option<u64>| {
        json!({
            "schema_version": 1, "relay_id": "mochan-skills-CHX-240", "chain_instance_id": INST_1,
            "issue": "CHX-240", "project": "mochan-skills", "root_coordinator_session_id": ROOT_UUID,
            "status": "active", "active_hop_seq": 2, "active_bot": "developer", "active_chat_id": DEV_UUID,
            "updated_at_ms": T0 + 25_000,
            "hops": [
                { "hop_seq": 1, "to_bot": "developer", "to_chat_id": DEV_UUID, "send_started_at_ms": T0 + 8_000, "dispatched_at_ms": T0 + 8_000, "handed_off_at_ms": T0 + 10_000, "subject": "[CHX-240] 编码 r1" },
                { "hop_seq": 2, "to_bot": "developer", "to_chat_id": DEV_UUID, "send_started_at_ms": T0 + 20_000, "dispatched_at_ms": T0 + 20_000, "baseline_turn_at_ms": base, "subject": "[CHX-240] 返修 r2" }
            ]
        })
    };
    write_relay(&fx.relay_state, "mochan-skills-CHX-240", &make_r240(None));
    let v = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 26_000, "mochan-skills:CHX-240"),
    ))
    .unwrap();
    let nodes = v["activeWorkflow"]["nodes"].as_array().unwrap();
    assert!(
        !nodes[0]["conclusion"]
            .as_str()
            .unwrap_or("")
            .contains("KICKOFF_SHOULD_NOT_CLAIM")
            && nodes[0]["diffStats"].is_null()
    );

    let s1: String = nodes[1]["progressRounds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["text"].as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        s1.contains("STEP1_TURN_15000")
            && s1.contains("UNATTR_STEP1_OK")
            && !s1.contains("GAP_TURN_15001")
            && !s1.contains("STEP2_TURN_18000")
    );
    assert_eq!(nodes[1]["diffStats"]["addedLines"].as_u64(), Some(1));

    let s2: String = nodes[2]["progressRounds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["text"].as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        s2.contains("STEP2_TURN_18000")
            && s2.contains("STEP2_TURN_19000")
            && !s2.contains("GAP_TURN_17999")
            && !s2.contains("STEP1_TURN_15000")
    );
    assert!(nodes[2]["diffStats"].is_null());
    assert_eq!(
        v["activeWorkflow"]["activeStreamTarget"]["baselineTurnAtMs"].as_u64(),
        Some(T0 + 17_999)
    );

    write_relay(
        &fx.relay_state,
        "mochan-skills-CHX-240",
        &make_r240(Some(T0 + 18_500)),
    );
    let v2 = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 26_000, "mochan-skills:CHX-240"),
    ))
    .unwrap();
    assert_eq!(
        v2["activeWorkflow"]["activeStreamTarget"]["baselineTurnAtMs"].as_u64(),
        Some(T0 + 18_500)
    );
}
