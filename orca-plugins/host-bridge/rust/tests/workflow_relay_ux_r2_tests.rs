//! Adversarial TDD suite (`RF-1`, `RF-2`, `RF-4`, `RF-5`) for CHX-226 R2 review fixes.
#![cfg(unix)]

mod common;

use std::fs;

use common::ux_fx::{ARCH_UUID, DEV_UUID, Fx, INST_1, ROOT_UUID, T0, hist_ev, write_seg};
use host_bridge_probe::relay_journal_facts::{
    MAX_SNAPSHOT_ROUNDS_TOTAL_BYTES, MAX_TAIL_ROUNDS_BYTES, ProgressRoundV1, clean_conclusion_text,
};
use host_bridge_probe::relay_tail::{StreamBlockV1, TailCursorV1, TailOutputV1, ToolPillV1};
use host_bridge_probe::relay_topology::{WorkflowNodeV1, build_workflow_snapshot};
use rusqlite::Connection;
use serde_json::json;

fn node_text_bytes_from_json(n: &serde_json::Value) -> usize {
    let rounds: usize = n
        .get("progressRounds")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|r| {
                    r.get("text").and_then(|v| v.as_str()).map_or(0, str::len)
                        + r.get("toolSummary")
                            .and_then(|v| v.as_str())
                            .map_or(0, str::len)
                })
                .sum()
        })
        .unwrap_or(0);
    let concl = n
        .get("conclusion")
        .and_then(|v| v.as_str())
        .map_or(0, str::len);
    let bullets: usize = n
        .get("summaryBullets")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().map(|b| b.as_str().map_or(0, str::len)).sum())
        .unwrap_or(0);
    rounds + concl + bullets
}

#[test]
fn t_r2_01_rf1_rf5_no_fallback_rounds_and_kickoff_no_stream_target() {
    let fx = Fx::new("r2-01");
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
    oconn
        .execute(
            "INSERT INTO messages VALUES ('req-arch',1,?1,?2,'[CHX-250] 调研','2027-01-01 10:00:00','ask',NULL)",
            (&root_h, &arch_h),
        )
        .unwrap();
    oconn
        .execute(
            "INSERT INTO messages VALUES ('rep-arch',2,?1,?2,'Re: 调研','2027-01-01 10:02:00','已完成架构摸底并输出三套选型权衡。','req-arch')",
            (&arch_h, &root_h),
        )
        .unwrap();
    oconn
        .execute(
            "INSERT INTO bot_requests VALUES ('req-arch','rk','architect')",
            [],
        )
        .unwrap();
    oconn
        .execute(
            "INSERT INTO bot_request_outcomes VALUES ('req-arch','replied','2027-01-01 10:02:00','2027-01-01 10:02:00')",
            [],
        )
        .unwrap();
    drop(oconn);

    // Instance A: arch single-step + post_research + active pause (all fallback without journal DB)
    let mut pause_ev = hist_ev(
        "CHX-250",
        INST_1,
        1,
        "pause",
        "coordinator",
        ROOT_UUID,
        T0 + 20_000,
        0,
        Some("installed_pending_acceptance"),
        "等待线上验收",
        vec![],
    );
    pause_ev["endedAtMs"] = json!(null);
    pause_ev["outcome"] = json!("paused");
    write_seg(
        &fx.relay_state,
        "mochan-skills-CHX-250",
        INST_1,
        &json!({
            "schemaVersion": 1, "relayId": "mochan-skills-CHX-250", "inst": INST_1, "segment": 1,
            "project": "mochan-skills", "issue": "CHX-250", "rootSessionId": ROOT_UUID,
            "outcome": "paused", "updatedAtMs": T0 + 20_000,
            "events": [
                hist_ev("CHX-250", INST_1, 1, "hop", "developer", DEV_UUID, T0 + 10_000, T0 + 19_000, Some("installed_pending_acceptance"), "[CHX-250] 编码 r1", vec!["完成开发并提交。"]),
                pause_ev,
            ]
        }),
    );

    let v = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 30_000, "mochan-skills:CHX-250"),
    ))
    .unwrap();
    let nodes = v["activeWorkflow"]["nodes"].as_array().unwrap();
    for target_prefix in ["orch:req-arch", "main:post_research", "main:pause:"] {
        let node = nodes
            .iter()
            .find(|n| {
                n["nodeId"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with(target_prefix)
            })
            .unwrap_or_else(|| panic!("missing node {target_prefix}"));
        assert!(
            node.get("progressRounds").is_none(),
            "RF-1: fallback node {} must omit progressRounds, got {:?}",
            node["nodeId"],
            node.get("progressRounds")
        );
        assert!(
            node["conclusion"].as_str().is_some_and(|s| !s.is_empty()),
            "RF-1: fallback node {} must retain conclusion",
            node["nodeId"]
        );
        assert!(
            !node["summaryBullets"].as_array().unwrap().is_empty(),
            "RF-1: fallback node {} must retain compact summaryBullets",
            node["nodeId"]
        );
    }

    // Instance B (RF-5): ledger-only open main:kickoff -> frontier defaultExpanded=true, activeStreamTarget null
    let kickoff_dir = fx.staging.join("mochan-skills/CHX-251");
    fs::create_dir_all(&kickoff_dir).unwrap();
    fs::write(
        kickoff_dir.join("CHX-251-pr-ledger.md"),
        format!(
            "# CHX-251（feat/chx251-kickoff）\n- 发起主会话：`orca_session_id:{ROOT_UUID}`\n## 阶段 1\n- 需求讨论与立项中\n"
        ),
    )
    .unwrap();
    let vk = serde_json::to_value(build_workflow_snapshot(
        &fx.snap_opts(T0 + 40_000, "mochan-skills:CHX-251"),
    ))
    .unwrap();
    let knodes = vk["activeWorkflow"]["nodes"].as_array().unwrap();
    assert_eq!(knodes.len(), 1);
    assert_eq!(knodes[0]["nodeId"].as_str(), Some("main:kickoff"));
    assert_eq!(knodes[0]["isCurrent"].as_bool(), Some(true));
    assert_eq!(knodes[0]["defaultExpanded"].as_bool(), Some(true));
    assert!(
        vk["activeWorkflow"]["activeStreamTarget"].is_null(),
        "RF-5: open main:kickoff without trusted window MUST NOT emit activeStreamTarget: {:?}",
        vk["activeWorkflow"]["activeStreamTarget"]
    );
}

#[test]
fn t_r2_02_rf2_budget_convergence_hard_cap_and_combined_ipc_size() {
    let fx = Fx::new("r2-02");
    let bullet_unit =
        "中文摘要验证\"引号\"与<尖括号>内容：确保多节点长文本收敛在安全预算上限以内。";
    let long_bullet: String = bullet_unit.repeat(4).chars().take(160).collect();
    let mut events = Vec::new();
    for h in 1..=60u32 {
        let mut ev = hist_ev(
            "CHX-252",
            INST_1,
            h,
            "hop",
            "developer",
            DEV_UUID,
            T0 + u64::from(h) * 2_000,
            T0 + u64::from(h) * 2_000 + 1_000,
            None,
            &format!("[CHX-252] 编码 r{h}"),
            vec![],
        );
        ev["summary"] = json!([
            format!("跳次{h}-1：{long_bullet}"),
            format!("跳次{h}-2：{long_bullet}"),
            format!("跳次{h}-3：{long_bullet}"),
            format!("跳次{h}-4：{long_bullet}"),
            format!("跳次{h}-5：{long_bullet}"),
            format!("跳次{h}-6：{long_bullet}"),
        ]);
        events.push(ev);
    }
    for seg_idx in 0..4usize {
        let chunk = &events[seg_idx * 15..(seg_idx + 1) * 15];
        let seg_num = seg_idx + 1;
        let path = fx.relay_state.join("history").join(format!(
            "mochan-skills-CHX-252__{INST_1}__{seg_num:04}.json"
        ));
        let val = json!({
            "schemaVersion": 1, "relayId": "mochan-skills-CHX-252", "inst": INST_1, "segment": seg_num,
            "project": "mochan-skills", "issue": "CHX-252", "rootSessionId": ROOT_UUID,
            "outcome": "completed", "updatedAtMs": T0 + 200_000,
            "events": chunk
        });
        common::write_0600(&path, &serde_json::to_vec(&val).unwrap());
    }

    let snap = build_workflow_snapshot(&fx.snap_opts(T0 + 210_000, "mochan-skills:CHX-252"));
    let snap_val = serde_json::to_value(&snap).unwrap();
    let nodes = snap_val["activeWorkflow"]["nodes"].as_array().unwrap();
    assert_eq!(
        nodes.len(),
        61,
        "skeleton of all 61 nodes must be preserved"
    );
    let total_text_bytes: usize = nodes.iter().map(node_text_bytes_from_json).sum();
    assert!(
        total_text_bytes <= MAX_SNAPSHOT_ROUNDS_TOTAL_BYTES,
        "RF-2: node_text_bytes total {total_text_bytes} must be <= {MAX_SNAPSHOT_ROUNDS_TOTAL_BYTES}"
    );
    assert!(
        nodes
            .last()
            .unwrap()
            .get("conclusion")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.contains("跳次60")),
        "newest frontier node conclusion should be preserved"
    );

    let snap_json_bytes = serde_json::to_vec(&snap).unwrap().len();
    assert!(
        snap_json_bytes < 524_288,
        "RF-2: pure snapshot UTF-8 JSON ({snap_json_bytes}) must be < 524288"
    );

    let escaped_chunk = "实时\"输出\"测试\n<tag>验证边界转义与换行收敛。";
    let mut round_txt = String::new();
    while round_txt.len() + escaped_chunk.len() <= MAX_TAIL_ROUNDS_BYTES {
        round_txt.push_str(escaped_chunk);
    }
    let mut block_txt = String::new();
    while block_txt.len() + escaped_chunk.len() <= 24_576 {
        block_txt.push_str(escaped_chunk);
    }
    let full_tail = TailOutputV1 {
        schema_version: 1,
        ok: true,
        mode: "replace".to_string(),
        source: "orcad_history".to_string(),
        session_id: DEV_UUID.to_string(),
        awaiting_new_turn: false,
        cursor: Some(TailCursorV1 {
            source: "orcad_history".to_string(),
            epoch: "ep1".to_string(),
            sequence: 999,
        }),
        working: true,
        latest_turn_state: Some("running".to_string()),
        tool_pills: (0..12)
            .map(|i| ToolPillV1 {
                id: format!("tp-{i}"),
                name: "run_command".to_string(),
                summary: format!("cargo test \"case-{i}\""),
                state: "completed".to_string(),
                duration_ms: Some(120),
            })
            .collect(),
        stream_blocks: vec![StreamBlockV1 {
            id: "sb-1".to_string(),
            role: "assistant".to_string(),
            kind: "message".to_string(),
            text: block_txt,
        }],
        progress_rounds: vec![ProgressRoundV1 {
            id: "pr-1".to_string(),
            text: round_txt,
            tool_summary: Some("已运行 12 条命令".to_string()),
            is_latest: true,
        }],
    };
    let combined = json!({
        "kind": "snapshot",
        "contextEpoch": 1,
        "snapshotSeq": 1,
        "streamGeneration": 1,
        "explicitSelectedKey": null,
        "snapshot": snap,
        "tail": full_tail,
        "nodeExpansionOverrides": {}
    });
    let combined_bytes = serde_json::to_vec(&combined).unwrap().len();
    assert!(
        combined_bytes < 491_520,
        "RF-2: combined buildPanelStatePayload ({combined_bytes}) must be < 491520 (480 KiB)"
    );
    let _keep_type: Option<WorkflowNodeV1> = None;
}

#[test]
fn t_r2_04_rf4_leading_hr_and_explicit_trace_alignment() {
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
    let cleaned = clean_conclusion_text(shared_sample);
    assert_eq!(
        cleaned.as_deref(),
        Some(
            "已完成本机重装并验证基础面板渲染正常。\n\n补充核对：所有历史卡片展开与滚动均工作正常。"
        ),
        "RF-4: leading --- before valid content must be skipped, headings stripped, trailing --- cut"
    );

    let first_line_trace = "\
## 工程留痕
本行位于显式留痕标题之后，绝不能作为正文保留。
";
    assert_eq!(
        clean_conclusion_text(first_line_trace),
        None,
        "RF-4: first-line explicit trace header must break immediately"
    );
}
