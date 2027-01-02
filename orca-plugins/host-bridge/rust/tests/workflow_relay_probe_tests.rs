//! Adversarial TDD suite (`t01..t06`) for `workflow-relay-probe` (snapshot, tail, open-session).
#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use common::{TempDir, ok_resp, spawn_fake_upstream, write_0600, write_json_line};
use host_bridge_probe::protocol::SystemClock;
use host_bridge_probe::relay_tail::{OpenSessionOptions, TailOptions, run_open_session, run_tail};
use host_bridge_probe::relay_topology::{SnapshotOptions, build_workflow_snapshot};
use host_bridge_probe::runtime_rpc::{RPC_POLICY_TABLE, RpcAccessClass};
use host_bridge_probe::workflow_relay_cli::run_cli_args;
use rusqlite::Connection;
use serde_json::{Value, json};

const ROOT_UUID: &str = "d55dceb1-b2e8-4292-bb5c-445814036014";
const ARCH_UUID: &str = "a5b5865a-afdc-435f-a457-672927eabdab";
const PV_UUID: &str = "a0d39365-08be-4b1d-8a8d-efd760d9e11c";
const ALYSE_UUID: &str = "d85ae7c4-1f3e-4cce-b22e-f8f84955d146";
const DEV_UUID: &str = "11111111-1111-4111-8111-111111111111";
const REV_UUID: &str = "22222222-2222-4222-8222-222222222222";
const SHIP_UUID: &str = "33333333-3333-4333-8333-333333333333";
const OTHER_UUID: &str = "44444444-4444-4444-8444-444444444444";
const HOME_BOT_UUID: &str = "55555555-5555-4555-8555-555555555555";
const INST_1: &str = "54e0055cfc301d58";
const INST_2: &str = "abcdef0123456789";
const T0: u64 = 1_798_800_000_000;

struct FixtureDirs {
    _tmp: TempDir,
    orca_data: PathBuf,
    orca_bots: PathBuf,
    relay_state: PathBuf,
    watchdog_state: PathBuf,
    staging: PathBuf,
    cloud: PathBuf,
}

impl FixtureDirs {
    fn new(tag: &str) -> Self {
        let tmp = TempDir::new(tag);
        let r = tmp.path();
        let orca_data = r.join("orca");
        let orca_bots = r.join("bots");
        let relay_state = r.join("relay-state");
        let watchdog_state = r.join("watchdog-state");
        let staging = r.join("staging");
        let cloud = r.join("cloud");
        for d in [
            &orca_data,
            &orca_bots,
            &relay_state,
            &relay_state.join("relays"),
            &relay_state.join("history"),
            &watchdog_state,
            &staging,
            &cloud,
        ] {
            fs::create_dir_all(d).unwrap();
            fs::set_permissions(d, fs::Permissions::from_mode(0o700)).unwrap();
        }
        for (folder, name) in [
            ("architect", "architect"),
            ("plan-verifier", "plan-verifier"),
            ("alyse", "alyse"),
            ("mochan-atlas-developer", "developer"),
            ("reviewer", "reviewer"),
            ("shipper", "shipper"),
        ] {
            let bd = orca_bots.join(folder);
            fs::create_dir_all(&bd).unwrap();
            fs::write(bd.join("bot.json"), format!(r#"{{"name":"{name}"}}"#)).unwrap();
        }
        Self {
            _tmp: tmp,
            orca_data,
            orca_bots,
            relay_state,
            watchdog_state,
            staging,
            cloud,
        }
    }

    fn snap_opts(&self, now_ms: u64) -> SnapshotOptions {
        SnapshotOptions {
            selected_key: None,
            last_auto_key: None,
            orca_data_dir: self.orca_data.clone(),
            orca_bots_dir: self.orca_bots.clone(),
            relay_state_dir: self.relay_state.clone(),
            watchdog_state_dir: self.watchdog_state.clone(),
            staging_root: self.staging.clone(),
            cloud_root: self.cloud.clone(),
            now_ms,
        }
    }
}

fn setup_profile_db(
    orca_data: &Path,
    active_wk: &str,
    tabs_by_wk: &[(&str, Value)],
    bots_doc: Value,
    repos_doc: Value,
    folders_doc: Value,
) {
    let pdir = orca_data.join("profiles/local-default");
    fs::create_dir_all(&pdir).unwrap();
    fs::write(
        orca_data.join("orca-profile-index.json"),
        r#"{"activeProfileId":"local-default"}"#,
    )
    .unwrap();
    let db = pdir.join("profile-state.db");
    let _ = fs::remove_file(&db);
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE profile_state_documents (domain TEXT PRIMARY KEY, revision INTEGER NOT NULL, payload TEXT NOT NULL);
         CREATE TABLE profile_state_document_parts_meta (domain TEXT PRIMARY KEY, revision INTEGER NOT NULL, legacy_revision INTEGER);
         CREATE TABLE profile_state_document_parts (domain TEXT NOT NULL, part_key TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(domain, part_key));",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO profile_state_document_parts_meta (domain, revision, legacy_revision) VALUES ('workspaceSession', 10, NULL)",
        [],
    )
    .unwrap();
    let put = |k: Value, v: &Value| {
        conn.execute(
            "INSERT OR REPLACE INTO profile_state_document_parts (domain, part_key, payload) VALUES ('workspaceSession', ?1, ?2)",
            [k.to_string(), v.to_string()],
        )
        .unwrap();
    };
    put(json!(["activeWorktreeId"]), &json!(active_wk));
    for (wk, tabs) in tabs_by_wk {
        put(json!(["unifiedTabs", wk]), tabs);
        if let Some(first_id) = tabs
            .as_array()
            .and_then(|a| a.first())
            .and_then(|t| t.get("id"))
            .and_then(Value::as_str)
        {
            put(json!(["activeTabIdByWorktree", wk]), &json!(first_id));
            put(json!(["activeGroupIdByWorktree", wk]), &json!("g1"));
            put(
                json!(["tabGroups", wk]),
                &json!([{"id": "g1", "activeTabId": first_id, "recentTabIds": [first_id]}]),
            );
        }
    }
    for (dom, val) in [
        ("bots", bots_doc),
        ("repos", repos_doc),
        ("folderWorkspaces", folders_doc),
    ] {
        conn.execute(
            "INSERT OR REPLACE INTO profile_state_documents (domain, revision, payload) VALUES (?1, 1, ?2)",
            [dom, &val.to_string()],
        )
        .unwrap();
    }
}

fn setup_orchestration_db(orca_data: &Path) -> Connection {
    let db = orca_data.join("orchestration.db");
    let _ = fs::remove_file(&db);
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE messages (
           id TEXT PRIMARY KEY,
           sequence INTEGER NOT NULL,
           from_handle TEXT NOT NULL,
           to_handle TEXT NOT NULL,
           subject TEXT NOT NULL,
           created_at TEXT NOT NULL
         );
         CREATE TABLE bot_requests (
           message_id TEXT PRIMARY KEY,
           root_key TEXT NOT NULL,
           to_bot_id TEXT NOT NULL
         );
         CREATE TABLE open_bot_requests (
           message_id TEXT PRIMARY KEY
         );
         CREATE TABLE bot_request_outcomes (
           message_id TEXT PRIMARY KEY,
           outcome TEXT NOT NULL,
           ended_at TEXT,
           recorded_at TEXT
         );",
    )
    .unwrap();
    conn
}

fn write_relay_json(relay_state: &Path, relay_id: &str, val: &Value) {
    let path = relay_state.join("relays").join(format!("{relay_id}.json"));
    write_0600(&path, &serde_json::to_vec_pretty(val).unwrap());
}

fn write_history_seg(relay_state: &Path, relay_id: &str, inst: &str, seg: u32, val: &Value) {
    let path = relay_state
        .join("history")
        .join(format!("{relay_id}__{inst}__{seg:04}.json"));
    write_0600(&path, &serde_json::to_vec(val).unwrap());
}

#[test]
fn t01_multi_round_ping_pong_and_zero_future_nodes() {
    let fx = FixtureDirs::new("wr-t01");
    let orch = setup_orchestration_db(&fx.orca_data);
    orch.execute(
        "INSERT INTO messages (id, sequence, from_handle, to_handle, subject, created_at) VALUES (?1, 1, ?2, ?3, ?4, ?5)",
        (
            "msg-arch-1",
            format!("orca_session_id:{ROOT_UUID}"),
            format!("orca_session_id:{ARCH_UUID}"),
            "[CHX-224] 深度技术调研 r1",
            "2027-01-01 10:00:00",
        ),
    )
    .unwrap();
    orch.execute(
        "INSERT INTO bot_requests (message_id, root_key, to_bot_id) VALUES ('msg-arch-1', ?1, 'bot-arch')",
        [format!("{ROOT_UUID}:orca:local:repo-1")],
    )
    .unwrap();
    orch.execute(
        "INSERT INTO bot_request_outcomes (message_id, outcome, ended_at, recorded_at) VALUES ('msg-arch-1', 'replied', '2027-01-01 10:05:00', '2027-01-01 10:05:01')",
        [],
    )
    .unwrap();
    drop(orch);

    setup_profile_db(
        &fx.orca_data,
        "repo-1::/tmp/mochan-skills",
        &[(
            "repo-1::/tmp/mochan-skills",
            json!([{"id": "tab-root", "entityId": ROOT_UUID, "contentType": "agent-session"}]),
        )],
        json!([{"id": "bot-arch", "name": "architect"}]),
        json!([{"id": "repo-1", "displayName": "mochan-skills", "path": "/tmp/mochan-skills"}]),
        json!([]),
    );

    // Relay with 4 hops: plan-verifier -> alyse -> plan-verifier -> alyse (still running)
    let relay = json!({
        "schema_version": 1,
        "relay_id": "mochan-skills-CHX-224",
        "chain_instance_id": INST_1,
        "issue": "CHX-224",
        "project": "mochan-skills",
        "root_coordinator_session_id": ROOT_UUID,
        "status": "active",
        "active_hop_seq": 4,
        "active_bot": "alyse",
        "active_chat_id": ALYSE_UUID,
        "active_dispatched_at_ms": T0 + 40_000,
        "monitor_ttl_secs": 21600,
        "bot_sessions": { "plan-verifier": PV_UUID, "alyse": ALYSE_UUID },
        "created_at_ms": T0 + 10_000,
        "updated_at_ms": T0 + 40_000,
        "hops": [
            { "hop_seq": 1, "from_role": "coordinator", "to_bot": "plan-verifier", "to_chat_id": PV_UUID, "channel": "automation_new", "send_started_at_ms": T0 + 10_000, "dispatched_at_ms": T0 + 10_500, "handed_off_at_ms": T0 + 19_000, "subject": "[CHX-224] 方案审校 r1" },
            { "hop_seq": 2, "from_role": "plan-verifier", "to_bot": "alyse", "to_chat_id": ALYSE_UUID, "channel": "automation_new", "send_started_at_ms": T0 + 20_000, "dispatched_at_ms": T0 + 20_500, "handed_off_at_ms": T0 + 29_000, "subject": "[CHX-224] 修订方案 r1" },
            { "hop_seq": 3, "from_role": "alyse", "to_bot": "plan-verifier", "to_chat_id": PV_UUID, "channel": "agent_send", "send_started_at_ms": T0 + 30_000, "dispatched_at_ms": T0 + 30_500, "handed_off_at_ms": T0 + 39_000, "subject": "[CHX-224] 方案复审 r2" },
            { "hop_seq": 4, "from_role": "plan-verifier", "to_bot": "alyse", "to_chat_id": ALYSE_UUID, "channel": "agent_send", "send_started_at_ms": T0 + 40_000, "dispatched_at_ms": T0 + 40_500, "baseline_turn_at_ms": T0 + 28_000, "subject": "[CHX-224] 局部定稿 r2" }
        ]
    });
    write_relay_json(&fx.relay_state, "mochan-skills-CHX-224", &relay);

    let snap = build_workflow_snapshot(&fx.snap_opts(T0 + 45_000));
    assert_eq!(snap.schema_version, 1);
    assert_eq!(snap.match_tier, "focused_root");
    let wf = snap.active_workflow.expect("must select CHX-224");
    assert_eq!(wf.issue, "CHX-224");
    assert_eq!(wf.overall_status, "active");

    // Expected real nodes only: main:kickoff -> architect -> main:post_research -> pv1 -> alyse2 -> pv3 -> alyse4
    // Zero future developer/reviewer/shipper nodes, zero skipped placeholders!
    let roles: Vec<&str> = wf.nodes.iter().map(|n| n.role.as_str()).collect();
    assert_eq!(
        roles,
        vec![
            "coordinator",
            "architect",
            "coordinator",
            "plan-verifier",
            "alyse",
            "plan-verifier",
            "alyse"
        ]
    );
    assert!(
        !wf.nodes
            .iter()
            .any(|n| matches!(n.role.as_str(), "developer" | "reviewer" | "shipper"))
    );
    assert!(
        !wf.nodes
            .iter()
            .any(|n| n.state == "skipped" || n.state == "pending_future")
    );

    for (idx, node) in wf.nodes.iter().enumerate() {
        assert_eq!(node.step_number, idx + 1);
        if idx + 1 < wf.nodes.len() {
            assert!(
                !node.default_expanded,
                "node {} must default collapsed",
                node.node_id
            );
        } else {
            assert!(
                node.default_expanded,
                "tail active node must default expanded"
            );
        }
    }
    let stream = wf.active_stream_target.expect("active bot stream target");
    assert_eq!(stream.session_id, ALYSE_UUID);
    assert_eq!(stream.bot, "alyse");
    assert_eq!(stream.baseline_turn_at_ms, Some(T0 + 37_999));
}

#[test]
fn t02_same_chain_shipper_pauses_resume_and_complete_precedence() {
    let fx = FixtureDirs::new("wr-t02");
    setup_profile_db(
        &fx.orca_data,
        "repo-1::/tmp/mochan-skills",
        &[(
            "repo-1::/tmp/mochan-skills",
            json!([{"id": "tab-root", "entityId": ROOT_UUID, "contentType": "agent-session"}]),
        )],
        json!([]),
        json!([{"id": "repo-1", "displayName": "mochan-skills", "path": "/tmp/mochan-skills"}]),
        json!([]),
    );
    // Write a stale static shipper report on disk that must NEVER hijack same-chain relay status!
    let ship_rep_dir = fx.orca_bots.join("shipper/reports");
    fs::create_dir_all(&ship_rep_dir).unwrap();
    fs::write(
        ship_rep_dir.join("CHX-224-stale.md"),
        "BLOCKED\n- old stale static report\n",
    )
    .unwrap();

    // Phase A: hop 6 shipper paused with pr_ready_for_merge
    let seg_a = json!({
        "schemaVersion": 1, "relayId": "mochan-skills-CHX-224", "inst": INST_1, "segment": 1,
        "project": "mochan-skills", "issue": "CHX-224", "rootSessionId": ROOT_UUID,
        "outcome": "paused", "updatedAtMs": T0 + 12_000,
        "events": [
            { "eventKey": format!("{INST_1}:6:hop"), "eventType": "hop", "project": "mochan-skills", "issue": "CHX-224", "relayId": "mochan-skills-CHX-224", "inst": INST_1, "hop": 6, "role": "shipper", "sessionId": SHIP_UUID, "startedAtMs": T0 + 10_000, "endedAtMs": T0 + 12_000, "sendStartedAtMs": T0 + 10_000, "reason": null, "rawReason": null, "outcome": "completed", "subject": "提审开 PR", "summary": ["PR #99 opened"] },
            { "eventKey": format!("{INST_1}:6:pause"), "eventType": "pause", "project": "mochan-skills", "issue": "CHX-224", "relayId": "mochan-skills-CHX-224", "inst": INST_1, "hop": 6, "role": "coordinator", "sessionId": ROOT_UUID, "startedAtMs": T0 + 12_000, "endedAtMs": null, "reason": "pr_ready_for_merge", "rawReason": "pr_ready_for_merge", "outcome": "paused", "subject": "PR ready", "summary": ["Checks green"] }
        ]
    });
    write_history_seg(&fx.relay_state, "mochan-skills-CHX-224", INST_1, 1, &seg_a);
    let relay_a = json!({
        "schema_version": 1, "relay_id": "mochan-skills-CHX-224", "chain_instance_id": INST_1,
        "issue": "CHX-224", "project": "mochan-skills", "root_coordinator_session_id": ROOT_UUID,
        "status": "paused_needs_human", "active_hop_seq": 6, "active_bot": "shipper",
        "active_chat_id": SHIP_UUID, "active_dispatched_at_ms": T0 + 10_000, "monitor_ttl_secs": 21600,
        "bot_sessions": { "shipper": SHIP_UUID }, "terminal_reason": "pr_ready_for_merge",
        "created_at_ms": T0 + 10_000, "updated_at_ms": T0 + 12_000,
        "hops": [{ "hop_seq": 6, "from_role": "coordinator", "to_bot": "shipper", "to_chat_id": SHIP_UUID, "channel": "automation_new", "send_started_at_ms": T0 + 10_000, "dispatched_at_ms": T0 + 10_000, "handed_off_at_ms": T0 + 12_000, "subject": "提审开 PR", "paused_reason": "pr_ready_for_merge" }]
    });
    write_relay_json(&fx.relay_state, "mochan-skills-CHX-224", &relay_a);

    let snap_a = build_workflow_snapshot(&fx.snap_opts(T0 + 13_000));
    let wf_a = snap_a.active_workflow.unwrap();
    assert_eq!(wf_a.overall_status, "waiting_human");
    let main_stream = wf_a
        .active_stream_target
        .expect("active main pause node exposes live stream target");
    assert_eq!(main_stream.session_id, ROOT_UUID);
    assert_eq!(main_stream.bot, "coordinator");
    let last_a = wf_a.nodes.last().unwrap();
    assert_eq!(last_a.title, "主会话 · 确认合并 PR");
    assert_eq!(last_a.subtitle, "");
    assert_eq!(last_a.status_color, "orange");
    assert!(last_a.is_current);
    assert_eq!(last_a.badge_text, "待确认合并");
    assert!(last_a.default_expanded);

    // Phase B: unresolved pending_op (DispatchAgentSend hop 7) overrides old paused_needs_human!
    let mut relay_b = relay_a.clone();
    relay_b["pending_op"] = json!({
        "op_kind": "dispatch_agent_send", "stage": "external_in_flight",
        "expected_hop_seq": 7, "from_role": "coordinator", "to_bot": "shipper",
        "target_chat_id": SHIP_UUID, "subject": "确认合并并重装",
        "envelope_sha256": "deadbeef", "started_at_ms": T0 + 15_000
    });
    write_relay_json(&fx.relay_state, "mochan-skills-CHX-224", &relay_b);
    let snap_b = build_workflow_snapshot(&fx.snap_opts(T0 + 16_000));
    let wf_b = snap_b.active_workflow.unwrap();
    assert_eq!(wf_b.overall_status, "active");
    let last_b = wf_b.nodes.last().unwrap();
    assert_eq!(last_b.state, "delivering");
    assert_eq!(last_b.role, "shipper");

    // Phase C: hop 7 resumed -> paused(installed_pending_acceptance) -> hop 8 resumed -> complete
    let seg_c = json!({
        "schemaVersion": 1, "relayId": "mochan-skills-CHX-224", "inst": INST_1, "segment": 1,
        "project": "mochan-skills", "issue": "CHX-224", "rootSessionId": ROOT_UUID,
        "outcome": "completed", "updatedAtMs": T0 + 35_000,
        "events": [
            { "eventKey": format!("{INST_1}:6:hop"), "eventType": "hop", "project": "mochan-skills", "issue": "CHX-224", "relayId": "mochan-skills-CHX-224", "inst": INST_1, "hop": 6, "role": "shipper", "sessionId": SHIP_UUID, "startedAtMs": T0 + 10_000, "endedAtMs": T0 + 12_000, "sendStartedAtMs": T0 + 10_000, "reason": null, "rawReason": null, "outcome": "completed", "subject": "提审开 PR", "summary": ["PR opened"] },
            { "eventKey": format!("{INST_1}:6:pause"), "eventType": "pause", "project": "mochan-skills", "issue": "CHX-224", "relayId": "mochan-skills-CHX-224", "inst": INST_1, "hop": 6, "role": "coordinator", "sessionId": ROOT_UUID, "startedAtMs": T0 + 12_000, "endedAtMs": T0 + 16_000, "reason": "pr_ready_for_merge", "rawReason": "pr_ready_for_merge", "outcome": "completed", "subject": "PR ready", "summary": ["Checks green"] },
            { "eventKey": format!("{INST_1}:7:hop"), "eventType": "hop", "project": "mochan-skills", "issue": "CHX-224", "relayId": "mochan-skills-CHX-224", "inst": INST_1, "hop": 7, "role": "shipper", "sessionId": SHIP_UUID, "startedAtMs": T0 + 16_000, "endedAtMs": T0 + 22_000, "sendStartedAtMs": T0 + 16_000, "reason": null, "rawReason": null, "outcome": "completed", "subject": "合并并重装", "summary": ["Reinstalled"] },
            { "eventKey": format!("{INST_1}:7:pause"), "eventType": "pause", "project": "mochan-skills", "issue": "CHX-224", "relayId": "mochan-skills-CHX-224", "inst": INST_1, "hop": 7, "role": "coordinator", "sessionId": ROOT_UUID, "startedAtMs": T0 + 22_000, "endedAtMs": T0 + 28_000, "reason": "installed_pending_acceptance", "rawReason": "installed_pending_acceptance", "outcome": "completed", "subject": "真机验收", "summary": ["Acceptance ok"] },
            { "eventKey": format!("{INST_1}:8:hop"), "eventType": "hop", "project": "mochan-skills", "issue": "CHX-224", "relayId": "mochan-skills-CHX-224", "inst": INST_1, "hop": 8, "role": "shipper", "sessionId": SHIP_UUID, "startedAtMs": T0 + 28_000, "endedAtMs": T0 + 35_000, "sendStartedAtMs": T0 + 28_000, "reason": null, "rawReason": null, "outcome": "completed", "subject": "最终归档", "summary": ["Closed out"] },
            { "eventKey": format!("{INST_1}:8:terminal"), "eventType": "terminal", "project": "mochan-skills", "issue": "CHX-224", "relayId": "mochan-skills-CHX-224", "inst": INST_1, "hop": 8, "role": "shipper", "sessionId": SHIP_UUID, "startedAtMs": T0 + 35_000, "endedAtMs": T0 + 35_000, "reason": null, "rawReason": "merged", "outcome": "completed", "subject": "最终归档", "summary": ["Completed"] }
        ]
    });
    write_history_seg(&fx.relay_state, "mochan-skills-CHX-224", INST_1, 1, &seg_c);
    let relay_c = json!({
        "schema_version": 1, "relay_id": "mochan-skills-CHX-224", "chain_instance_id": INST_1,
        "issue": "CHX-224", "project": "mochan-skills", "root_coordinator_session_id": ROOT_UUID,
        "status": "completed", "active_hop_seq": 8, "active_bot": "shipper",
        "active_chat_id": SHIP_UUID, "active_dispatched_at_ms": T0 + 28_000, "monitor_ttl_secs": 21600,
        "bot_sessions": { "shipper": SHIP_UUID }, "terminal_reason": "merged",
        "created_at_ms": T0 + 10_000, "updated_at_ms": T0 + 35_000,
        "hops": [
            { "hop_seq": 6, "from_role": "coordinator", "to_bot": "shipper", "to_chat_id": SHIP_UUID, "channel": "automation_new", "send_started_at_ms": T0 + 10_000, "dispatched_at_ms": T0 + 10_000, "handed_off_at_ms": T0 + 12_000, "subject": "提审开 PR", "paused_reason": "pr_ready_for_merge" },
            { "hop_seq": 7, "from_role": "coordinator", "to_bot": "shipper", "to_chat_id": SHIP_UUID, "channel": "agent_send", "send_started_at_ms": T0 + 16_000, "dispatched_at_ms": T0 + 16_000, "handed_off_at_ms": T0 + 22_000, "subject": "合并并重装", "paused_reason": "installed_pending_acceptance" },
            { "hop_seq": 8, "from_role": "coordinator", "to_bot": "shipper", "to_chat_id": SHIP_UUID, "channel": "agent_send", "send_started_at_ms": T0 + 28_000, "dispatched_at_ms": T0 + 28_000, "handed_off_at_ms": T0 + 35_000, "subject": "最终归档" }
        ]
    });
    write_relay_json(&fx.relay_state, "mochan-skills-CHX-224", &relay_c);

    let snap_c = build_workflow_snapshot(&fx.snap_opts(T0 + 36_000));
    let wf_c = snap_c.active_workflow.unwrap();
    assert_eq!(wf_c.overall_status, "completed");
    assert!(wf_c.active_stream_target.is_none());
    let titles: Vec<&str> = wf_c.nodes.iter().map(|n| n.title.as_str()).collect();
    assert!(titles.iter().any(|t| t.contains("确认合并 PR")));
    assert!(titles.iter().any(|t| t == &"主会话 · 线上真机验收"));
    assert!(!titles.iter().any(|t| t.contains("验收中")));
    assert!(
        !titles.iter().any(|t| t.contains("待派发版")),
        "shipper complete must NEVER render 待派发版: {titles:?}"
    );
    assert_eq!(
        wf_c.nodes.iter().filter(|n| n.role == "shipper").count(),
        3,
        "reused shipper session must spawn 3 distinct hop nodes"
    );
    assert!(wf_c.nodes.iter().all(|n| !n.default_expanded));
}

#[test]
fn t03_shared_root_attribution_utc_timestamps_focus_and_watchdog_alerts() {
    let fx = FixtureDirs::new("wr-t03");
    let orch = setup_orchestration_db(&fx.orca_data);
    let root_key = format!("{ROOT_UUID}:orca:local:repo-1");
    // Same root_uuid handles BOTH CHX-169 and CHX-224 + one subject-less ambiguous request
    for (id, seq, to_chat, subj, ts, is_open) in [
        (
            "m-169",
            1,
            ARCH_UUID,
            "[CHX-169] 调研",
            "2027-01-01 08:00:00",
            false,
        ),
        (
            "m-224",
            2,
            ARCH_UUID,
            "[CHX-224] 调研",
            "2027-01-01 09:00:00",
            false,
        ),
        (
            "m-ambig",
            3,
            OTHER_UUID,
            "无工单号临时任务",
            "2027-01-01 09:30:00",
            true,
        ),
    ] {
        orch.execute(
            "INSERT INTO messages (id, sequence, from_handle, to_handle, subject, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            (id, seq, format!("orca_session_id:{ROOT_UUID}"), format!("orca_session_id:{to_chat}"), subj, ts),
        )
        .unwrap();
        orch.execute(
            "INSERT INTO bot_requests (message_id, root_key, to_bot_id) VALUES (?1, ?2, 'bot-arch')",
            (id, &root_key),
        )
        .unwrap();
        if is_open {
            orch.execute(
                "INSERT INTO open_bot_requests (message_id) VALUES (?1)",
                [id],
            )
            .unwrap();
        } else {
            orch.execute(
                "INSERT INTO bot_request_outcomes (message_id, outcome, ended_at, recorded_at) VALUES (?1, 'replied', '2027-01-01 09:05:00', '2027-01-01 09:05:01')",
                [id],
            )
            .unwrap();
        }
    }
    drop(orch);

    let r169 = json!({
        "schema_version": 1, "relay_id": "mochan-skills-CHX-169", "chain_instance_id": INST_2,
        "issue": "CHX-169", "project": "mochan-skills", "root_coordinator_session_id": ROOT_UUID,
        "status": "completed", "active_hop_seq": 1, "active_bot": "shipper",
        "active_chat_id": SHIP_UUID, "active_dispatched_at_ms": T0, "monitor_ttl_secs": 21600,
        "created_at_ms": T0, "updated_at_ms": T0 + 1_000,
        "hops": [{ "hop_seq": 1, "from_role": "coordinator", "to_bot": "shipper", "to_chat_id": SHIP_UUID, "channel": "automation_new", "send_started_at_ms": T0, "dispatched_at_ms": T0, "handed_off_at_ms": T0 + 1_000, "subject": "CHX-169 ship" }]
    });
    let r224 = json!({
        "schema_version": 1, "relay_id": "mochan-skills-CHX-224", "chain_instance_id": INST_1,
        "issue": "CHX-224", "project": "mochan-skills", "root_coordinator_session_id": ROOT_UUID,
        "status": "active", "active_hop_seq": 10, "active_bot": "developer",
        "active_chat_id": DEV_UUID, "active_dispatched_at_ms": T0 + 20_000, "monitor_ttl_secs": 21600,
        "created_at_ms": T0 + 10_000, "updated_at_ms": T0 + 20_000,
        "hops": [
            { "hop_seq": 1, "from_role": "coordinator", "to_bot": "developer", "to_chat_id": DEV_UUID, "channel": "automation_new", "send_started_at_ms": T0 + 10_000, "dispatched_at_ms": T0 + 10_000, "handed_off_at_ms": T0 + 15_000, "subject": "hop 1" },
            { "hop_seq": 10, "from_role": "reviewer", "to_bot": "developer", "to_chat_id": DEV_UUID, "channel": "agent_send", "send_started_at_ms": T0 + 20_000, "dispatched_at_ms": T0 + 20_000, "subject": "hop 10" }
        ]
    });
    write_relay_json(&fx.relay_state, "mochan-skills-CHX-169", &r169);
    write_relay_json(&fx.relay_state, "mochan-skills-CHX-224", &r224);

    // Watchdog state:
    // - normal tracked_turns (NOT alert)
    // - hop=1 stale pickup alert (must NOT collide with hop=10!)
    // - hop=10 historical pickup Delivered BUT observed_turn_at_ms IS SET -> pickup alert IGNORED!
    let wd = json!({
        "schema_version": 1,
        "tracked_turns": { format!("{DEV_UUID}:{}", T0 + 21_000): { "bot_name": "developer", "chat_id": DEV_UUID, "turn_at_ms": T0 + 21_000 } },
        "relay_hop_watches": {
            format!("relay:mochan-skills-CHX-224:{INST_1}:10"): {
                "relay_id": "mochan-skills-CHX-224", "chain_instance_id": INST_1, "hop_seq": 10,
                "bot_name": "developer", "chat_id": DEV_UUID, "observed_turn_at_ms": T0 + 21_000
            }
        },
        "deliveries": {
            format!("relay_pickup:mochan-skills-CHX-224:{INST_1}:1:relay_pickup_unconfirmed"): { "state": "delivered", "updated_at_ms": T0 + 11_000 },
            format!("relay_pickup:mochan-skills-CHX-224:{INST_1}:10:relay_pickup_unconfirmed"): { "state": "delivered", "updated_at_ms": T0 + 20_500 }
        },
        "settled_watches": {},
        "alerted_request_ids": {}
    });
    write_0600(
        &fx.watchdog_state.join("watchdog_state.json"),
        &serde_json::to_vec(&wd).unwrap(),
    );

    // 1) Focus is Bot Home -> sticky_home uses lastAutoGoodKey!
    setup_profile_db(
        &fx.orca_data,
        "folder:fw-dev",
        &[(
            "folder:fw-dev",
            json!([{"id": "tab-home", "entityId": HOME_BOT_UUID, "contentType": "agent-session", "isHome": true}]),
        )],
        json!([{"id": "bot-arch", "name": "architect"}, {"id": "bot-dev", "name": "developer", "folderWorkspaceId": "fw-dev", "homeChatId": HOME_BOT_UUID}]),
        json!([{"id": "repo-1", "displayName": "mochan-skills", "path": "/tmp/mochan-skills"}]),
        json!([{"id": "fw-dev", "name": "developer", "folderPath": fx.orca_bots.join("mochan-atlas-developer")}]),
    );

    let mut opts = fx.snap_opts(T0 + 25_000);
    opts.last_auto_key = Some("mochan-skills:CHX-224".to_string());
    let snap_home = build_workflow_snapshot(&opts);
    assert!(snap_home.focus.is_focused_bot_home);
    assert_eq!(snap_home.match_tier, "sticky_home");
    let wf224 = snap_home.active_workflow.unwrap();
    // No cross-contamination from CHX-169 and no blind copy of subject-less m-ambig!
    assert!(!wf224.nodes.iter().any(|n| n.node_id.contains("m-169")));
    assert!(!wf224.nodes.iter().any(|n| n.node_id.contains("m-ambig")));
    let arch_node = wf224
        .nodes
        .iter()
        .find(|n| n.node_id == "orch:m-224")
        .expect("m-224 attached");
    assert_eq!(arch_node.started_at_ms, 1_798_794_000_000); // 2027-01-01 09:00:00 UTC exact!
    // Hop 10 has observed_turn_at_ms set, so historical pickup Delivered MUST NOT mark alert!
    let hop10 = wf224
        .nodes
        .iter()
        .find(|n| n.node_id == format!("relay:{INST_1}:hop:10"))
        .unwrap();
    assert_eq!(hop10.state, "in_progress");

    // 2) Add active turn alert for hop 10's exact (chat_id, observed_turn_at_ms) -> marks alert!
    let mut wd2 = wd.clone();
    wd2["deliveries"][format!("{DEV_UUID}:{}:zero_cpu_deadlock", T0 + 21_000)] =
        json!({ "state": "delivered", "updated_at_ms": T0 + 24_000 });
    write_0600(
        &fx.watchdog_state.join("watchdog_state.json"),
        &serde_json::to_vec(&wd2).unwrap(),
    );
    let snap_alert = build_workflow_snapshot(&opts);
    let hop10_alert = snap_alert
        .active_workflow
        .unwrap()
        .nodes
        .into_iter()
        .find(|n| n.node_id == format!("relay:{INST_1}:hop:10"))
        .unwrap();
    assert_eq!(hop10_alert.state, "alert");

    // 3) Return focus to real workspace -> immediately leaves sticky_home!
    setup_profile_db(
        &fx.orca_data,
        "repo-1::/tmp/mochan-skills",
        &[(
            "repo-1::/tmp/mochan-skills",
            json!([{"id": "tab-root", "entityId": ROOT_UUID, "contentType": "agent-session"}]),
        )],
        json!([{"id": "bot-arch", "name": "architect"}]),
        json!([{"id": "repo-1", "displayName": "mochan-skills", "path": "/tmp/mochan-skills"}]),
        json!([]),
    );
    let snap_back = build_workflow_snapshot(&opts);
    assert!(!snap_back.focus.is_focused_bot_home);
    assert_eq!(snap_back.match_tier, "focused_root");
}

#[test]
fn t04_segmented_history_recovery_purge_cold_start_and_sticky_unconfirmed() {
    let fx = FixtureDirs::new("wr-t04");
    // No relays/<id>.json and empty staging (simulating rm -rf staging + clear --purge)!
    // Inst 1: 35 hops split across 2 segments + 5s sub-20s pause + outcome = unconfirmed
    let mut seg1_events = Vec::new();
    for h in 1..=20u32 {
        seg1_events.push(json!({
            "eventKey": format!("{INST_1}:{h}:hop"), "eventType": "hop", "project": "mochan-skills",
            "issue": "CHX-224", "relayId": "mochan-skills-CHX-224", "inst": INST_1, "hop": h,
            "role": "developer", "sessionId": DEV_UUID,
            "startedAtMs": T0 + u64::from(h) * 10_000, "endedAtMs": T0 + u64::from(h) * 10_000 + 4_000,
            "sendStartedAtMs": T0 + u64::from(h) * 10_000, "reason": null, "rawReason": null,
            "outcome": "completed", "subject": format!("第 {h} 跳实现"), "summary": [format!("完成第 {h} 跳")]
        }));
    }
    seg1_events.push(json!({
        "eventKey": format!("{INST_1}:20:pause"), "eventType": "pause", "project": "mochan-skills",
        "issue": "CHX-224", "relayId": "mochan-skills-CHX-224", "inst": INST_1, "hop": 20,
        "role": "coordinator", "sessionId": ROOT_UUID,
        "startedAtMs": T0 + 204_000, "endedAtMs": T0 + 209_000,
        "reason": "needs_human", "rawReason": "needs_human",
        "outcome": "completed", "subject": "5秒快速拍板", "summary": ["已拍板"]
    }));
    let mut seg2_events = Vec::new();
    for h in 21..=35u32 {
        seg2_events.push(json!({
            "eventKey": format!("{INST_1}:{h}:hop"), "eventType": "hop", "project": "mochan-skills",
            "issue": "CHX-224", "relayId": "mochan-skills-CHX-224", "inst": INST_1, "hop": h,
            "role": "reviewer", "sessionId": REV_UUID,
            "startedAtMs": T0 + u64::from(h) * 10_000, "endedAtMs": T0 + u64::from(h) * 10_000 + 4_000,
            "sendStartedAtMs": T0 + u64::from(h) * 10_000, "reason": null, "rawReason": null,
            "outcome": "completed", "subject": format!("第 {h} 跳复审"), "summary": [format!("完成第 {h} 跳")]
        }));
    }
    write_history_seg(
        &fx.relay_state,
        "mochan-skills-CHX-224",
        INST_1,
        1,
        &json!({
            "schemaVersion": 1, "relayId": "mochan-skills-CHX-224", "inst": INST_1, "segment": 1,
            "project": "mochan-skills", "issue": "CHX-224", "rootSessionId": ROOT_UUID,
            "outcome": "active", "updatedAtMs": T0 + 209_000, "events": seg1_events
        }),
    );
    write_history_seg(
        &fx.relay_state,
        "mochan-skills-CHX-224",
        INST_1,
        2,
        &json!({
            "schemaVersion": 1, "relayId": "mochan-skills-CHX-224", "inst": INST_1, "segment": 2,
            "project": "mochan-skills", "issue": "CHX-224", "rootSessionId": ROOT_UUID,
            "outcome": "unconfirmed", "updatedAtMs": T0 + 360_000, "events": seg2_events
        }),
    );

    let mut opts = fx.snap_opts(T0 + 400_000);
    opts.selected_key = Some("mochan-skills:CHX-224".to_string());
    let snap1 = build_workflow_snapshot(&opts);
    let wf1 = snap1
        .active_workflow
        .expect("restored from segmented history");
    assert_eq!(wf1.overall_status, "unconfirmed");
    assert_eq!(
        wf1.nodes.iter().filter(|n| n.kind == "relay_bot").count(),
        35,
        "all 35 hops across 2 segments must survive purge & >32 limit"
    );
    assert!(
        wf1.nodes
            .iter()
            .any(|n| n.node_id == format!("main:pause:{INST_1}:20")),
        "5s sub-20s pause node must survive purge"
    );

    // Add second newer inst2 (completed) on SAME relay_id -> terminal outcome isolated to latest inst2!
    write_history_seg(
        &fx.relay_state,
        "mochan-skills-CHX-224",
        INST_2,
        1,
        &json!({
            "schemaVersion": 1, "relayId": "mochan-skills-CHX-224", "inst": INST_2, "segment": 1,
            "project": "mochan-skills", "issue": "CHX-224", "rootSessionId": ROOT_UUID,
            "outcome": "completed", "updatedAtMs": T0 + 500_000,
            "events": [{
                "eventKey": format!("{INST_2}:1:hop"), "eventType": "hop", "project": "mochan-skills",
                "issue": "CHX-224", "relayId": "mochan-skills-CHX-224", "inst": INST_2, "hop": 1,
                "role": "shipper", "sessionId": SHIP_UUID, "startedAtMs": T0 + 450_000, "endedAtMs": T0 + 500_000,
                "sendStartedAtMs": T0 + 450_000, "reason": null, "rawReason": null,
                "outcome": "completed", "subject": "新链发版", "summary": ["done"]
            }]
        }),
    );
    let snap2 = build_workflow_snapshot(&opts);
    assert_eq!(snap2.active_workflow.unwrap().overall_status, "completed");
}

#[test]
fn t05_tail_real_sqlite_replace_contract_new_hop_floor_and_split_redaction() {
    let fx = FixtureDirs::new("wr-t05");
    // 1) Real SQLite agent-session-domain.db with journal_items_visible_position + journal_text_tail
    let db_path = fx.orca_data.join("agent-session-domain.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE journal_chat_state (
           session_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, epoch TEXT,
           last_sequence INTEGER NOT NULL DEFAULT 0, derived_turn_item_id TEXT
         );
         CREATE TABLE journal_items (
           session_id TEXT NOT NULL, epoch TEXT NOT NULL, item_id TEXT NOT NULL,
           ordinal INTEGER NOT NULL, revision INTEGER NOT NULL, sequence INTEGER NOT NULL,
           sequence_index INTEGER NOT NULL, hidden INTEGER NOT NULL DEFAULT 0,
           subagent_row INTEGER NOT NULL DEFAULT 0, turn_item_id TEXT, kind TEXT,
           message_role TEXT, lifecycle_state TEXT, turn_id TEXT, payload_json TEXT NOT NULL,
           PRIMARY KEY(session_id, epoch, item_id)
         );
         CREATE INDEX journal_items_visible_position ON journal_items(session_id, epoch, sequence, sequence_index, ordinal) WHERE hidden=0;
         CREATE TABLE journal_text_tail (
           session_id TEXT NOT NULL, epoch TEXT NOT NULL, item_id TEXT NOT NULL, seq INTEGER NOT NULL,
           text TEXT NOT NULL, PRIMARY KEY(session_id, epoch, item_id, seq)
         ) WITHOUT ROWID;",
    )
    .unwrap();

    // Old turn at T0 (<= baseline_turn_at_ms = T0)
    conn.execute(
        "INSERT INTO journal_chat_state (session_id, workspace_id, epoch, last_sequence, derived_turn_item_id) VALUES (?1, 'w', 'ep1', 2, 'turn-old')",
        [DEV_UUID],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO journal_items (session_id, epoch, item_id, ordinal, revision, sequence, sequence_index, hidden, subagent_row, turn_item_id, kind, message_role, lifecycle_state, turn_id, payload_json) VALUES (?1, 'ep1', 'turn-old', 1, 1, 1, 0, 0, 0, 'turn-old', 'turn', NULL, 'completed', 't1', ?2)",
        (DEV_UUID, json!({"revision": 1, "observedAt": T0, "body": {"kind": "turn", "turnId": "t1", "state": "completed", "startedAt": T0}}).to_string()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO journal_items (session_id, epoch, item_id, ordinal, revision, sequence, sequence_index, hidden, subagent_row, turn_item_id, kind, message_role, lifecycle_state, turn_id, payload_json) VALUES (?1, 'ep1', 'msg-old', 2, 1, 2, 0, 0, 0, 'turn-old', 'message', 'assistant', 'completed', 't1', ?2)",
        (DEV_UUID, json!({"revision": 1, "observedAt": T0 + 100, "body": {"kind": "message", "role": "assistant", "blocks": [{"type": "text", "text": "PREVIOUS ROUND OUTPUT"}]}}).to_string()),
    )
    .unwrap();

    // New hop sent at T0 + 10_000 with baseline_turn_at_ms = T0 -> MUST return awaitingNewTurn == true & empty stream!
    let opts_wait = TailOptions {
        session_id: DEV_UUID.to_string(),
        cursor_source: None,
        cursor_epoch: None,
        cursor_seq: None,
        last_working: None,
        last_turn_state: None,
        hop_send_started_at_ms: Some(T0 + 10_000),
        baseline_turn_at_ms: Some(T0),
        limit: 80,
        orca_data_dir: fx.orca_data.clone(),
        force_sqlite: true,
    };
    let out_wait = run_tail(&opts_wait, &SystemClock).unwrap();
    assert_eq!(out_wait.source, "sqlite_journal");
    assert!(out_wait.awaiting_new_turn);
    assert!(out_wait.stream_blocks.is_empty());
    assert!(out_wait.tool_pills.is_empty());

    // Now insert new turn at T0 + 11_000 with split secret across payload_json ("sk-abcd") + journal_text_tail ("ef1234567890") + multibyte Chinese tail > 24 KiB!
    conn.execute(
        "UPDATE journal_chat_state SET last_sequence = 5, derived_turn_item_id = 'turn-new' WHERE session_id = ?1",
        [DEV_UUID],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO journal_items (session_id, epoch, item_id, ordinal, revision, sequence, sequence_index, hidden, subagent_row, turn_item_id, kind, message_role, lifecycle_state, turn_id, payload_json) VALUES (?1, 'ep1', 'turn-new', 3, 1, 3, 0, 0, 0, 'turn-new', 'turn', NULL, 'running', 't2', ?2)",
        (DEV_UUID, json!({"revision": 1, "observedAt": T0 + 11_000, "body": {"kind": "turn", "turnId": "t2", "state": "running", "startedAt": T0 + 11_000}}).to_string()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO journal_items (session_id, epoch, item_id, ordinal, revision, sequence, sequence_index, hidden, subagent_row, turn_item_id, kind, message_role, lifecycle_state, turn_id, payload_json) VALUES (?1, 'ep1', 'tool-1', 4, 1, 4, 0, 0, 0, 'turn-new', 'tool-call', NULL, 'running', 't2', ?2)",
        (DEV_UUID, json!({"revision": 1, "observedAt": T0 + 11_200, "body": {"kind": "tool-call", "name": "run_command", "state": "running", "input": {"CommandLine": "cargo test"}}}).to_string()),
    )
    .unwrap();
    // Base payload has revision=1, table column revision=3 (testing Trap 1: seq > json_extract($.revision)!)
    conn.execute(
        "INSERT INTO journal_items (session_id, epoch, item_id, ordinal, revision, sequence, sequence_index, hidden, subagent_row, turn_item_id, kind, message_role, lifecycle_state, turn_id, payload_json) VALUES (?1, 'ep1', 'msg-new', 5, 3, 5, 0, 0, 0, 'turn-new', 'message', 'assistant', 'running', 't2', ?2)",
        (DEV_UUID, json!({"revision": 1, "observedAt": T0 + 11_500, "body": {"kind": "message", "role": "assistant", "blocks": [{"type": "text", "text": "前文：密钥前缀 sk-split"}]}}).to_string()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO journal_text_tail (session_id, epoch, item_id, seq, text) VALUES (?1, 'ep1', 'msg-new', 2, 'secret1234567890 后文：')",
        [DEV_UUID],
    )
    .unwrap();
    let big_zh = "汉".repeat(10_000); // 30,000 bytes > 24,576 B!
    conn.execute(
        "INSERT INTO journal_text_tail (session_id, epoch, item_id, seq, text) VALUES (?1, 'ep1', 'msg-new', 3, ?2)",
        (DEV_UUID, &big_zh),
    )
    .unwrap();
    drop(conn);

    let out_new = run_tail(&opts_wait, &SystemClock).unwrap();
    assert_eq!(out_new.mode, "replace");
    assert!(!out_new.awaiting_new_turn);
    assert!(out_new.working);
    assert_eq!(out_new.tool_pills.len(), 1);
    assert_eq!(out_new.tool_pills[0].name, "run_command");
    let joined: String = out_new
        .stream_blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect();
    assert!(
        !joined.contains("sk-splitsecret1234567890"),
        "split secret must be redacted after splice"
    );
    assert!(
        !joined.contains("PREVIOUS ROUND OUTPUT"),
        "old turn must stay filtered out"
    );
    assert!(
        joined.len() <= 24_576,
        "tail stream must respect 24 KiB UTF-8 byte bound"
    );
    assert!(joined.ends_with('汉'));

    // Unchanged check on SQLite cursor
    let cur = out_new.cursor.clone().unwrap();
    let mut opts_same = opts_wait.clone();
    opts_same.cursor_source = Some(cur.source);
    opts_same.cursor_epoch = Some(cur.epoch);
    opts_same.cursor_seq = Some(cur.sequence);
    let out_same = run_tail(&opts_same, &SystemClock).unwrap();
    assert_eq!(out_same.mode, "unchanged");

    // 2) Primary orcad Unix socket channel: empty after -> unchanged; removedItemIds / hasNewer / reset -> tail replace
    let step = Arc::new(Mutex::new(0usize));
    let step_c = Arc::clone(&step);
    let (_hits, stop, handle) = spawn_fake_upstream(
        &fx.orca_data,
        "rt-t05",
        "tok-t05",
        move |req, stream| {
            let id = req["id"].as_str().unwrap_or("");
            let dir = req["params"]["direction"].as_str().unwrap_or("");
            let mut s = step_c.lock().unwrap();
            let cur_step = *s;
            *s += 1;
            let res = if dir == "after" && cur_step == 0 {
                json!({
                    "ok": true,
                    "page": {
                        "sessionId": DEV_UUID, "epoch": "ep1", "direction": "after",
                        "items": [], "removedItemIds": [], "hasNewer": false,
                        "liveCursor": {"epoch": "ep1", "sequence": 5},
                        "window": {"nextCursor": {"epoch": "ep1", "sequence": 5}},
                        "working": true, "latestTurn": {"state": "running"}
                    }
                })
            } else if dir == "after" && cur_step == 1 {
                // Triggers replace because removedItemIds is non-empty!
                json!({
                    "ok": true,
                    "page": {
                        "sessionId": DEV_UUID, "epoch": "ep1", "direction": "after",
                        "items": [], "removedItemIds": ["old-1"], "hasNewer": false,
                        "liveCursor": {"epoch": "ep1", "sequence": 6},
                        "window": {"nextCursor": {"epoch": "ep1", "sequence": 6}},
                        "working": true, "latestTurn": {"state": "running"}
                    }
                })
            } else {
                json!({
                    "ok": true,
                    "page": {
                        "sessionId": DEV_UUID, "epoch": "ep1", "direction": "tail",
                        "items": [
                            {"itemId": "t2", "revision": 1, "sequence": 3, "observedAt": T0 + 11_000, "body": {"kind": "turn", "turnId": "t2", "state": "running", "startedAt": T0 + 11_000}},
                            {"itemId": "m2", "revision": 2, "sequence": 6, "observedAt": T0 + 12_000, "turnScope": {"kind": "turn", "turnItemId": "t2"}, "body": {"kind": "message", "role": "assistant", "blocks": [{"type": "text", "text": "orcad live text Bearer abcdef1234567890"}]}}
                        ],
                        "removedItemIds": [], "hasNewer": false,
                        "liveCursor": {"epoch": "ep1", "sequence": 6},
                        "window": {"nextCursor": {"epoch": "ep1", "sequence": 6}},
                        "working": true, "latestTurn": {"state": "running"}
                    }
                })
            };
            write_json_line(stream, &ok_resp(id, "rt-t05", res));
        },
    );

    let opts_unchanged = TailOptions {
        session_id: DEV_UUID.to_string(),
        cursor_source: Some("orcad_history".to_string()),
        cursor_epoch: Some("ep1".to_string()),
        cursor_seq: Some(5),
        last_working: Some(true),
        last_turn_state: Some("running".to_string()),
        hop_send_started_at_ms: Some(T0 + 10_000),
        baseline_turn_at_ms: Some(T0),
        limit: 80,
        orca_data_dir: fx.orca_data.clone(),
        force_sqlite: false,
    };
    let r_unch = run_tail(&opts_unchanged, &SystemClock).unwrap();
    assert_eq!(r_unch.source, "orcad_history");
    assert_eq!(r_unch.mode, "unchanged");

    let r_rep = run_tail(&opts_unchanged, &SystemClock).unwrap();
    assert_eq!(r_rep.source, "orcad_history");
    assert_eq!(r_rep.mode, "replace");
    assert_eq!(r_rep.cursor.as_ref().unwrap().sequence, 6);
    assert!(r_rep.stream_blocks[0].text.contains("[REDACTED]"));
    assert!(!r_rep.stream_blocks[0].text.contains("abcdef1234567890"));

    stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();
}

#[test]
fn t06_open_session_exact_params_and_dual_binary_policy_guard() {
    let fx = FixtureDirs::new("wr-t06");
    setup_profile_db(
        &fx.orca_data,
        "repo-1::/tmp/mochan-skills",
        &[(
            "repo-1::/tmp/mochan-skills",
            json!([{"id": "tab-main-42", "entityId": ROOT_UUID, "contentType": "agent-session"}]),
        )],
        json!([]),
        json!([{"id": "repo-1", "displayName": "mochan-skills", "path": "/tmp/mochan-skills"}]),
        json!([]),
    );

    let recorded: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let rec_c = Arc::clone(&recorded);
    let (_hits, stop, handle) =
        spawn_fake_upstream(&fx.orca_data, "rt-t06", "tok-t06", move |req, stream| {
            let id = req["id"].as_str().unwrap_or("");
            let method = req["method"].as_str().unwrap_or("").to_string();
            let params = req["params"].clone();
            rec_c.lock().unwrap().push((method, params));
            write_json_line(stream, &ok_resp(id, "rt-t06", json!({"ok": true})));
        });

    // 1) Unknown bot rejected with exit 2
    let err_bot = run_open_session(
        &OpenSessionOptions {
            kind: "bot".to_string(),
            session_id: DEV_UUID.to_string(),
            bot: Some("evil-unknown-bot".to_string()),
            worktree: None,
            orca_data_dir: fx.orca_data.clone(),
            orca_bots_dir: fx.orca_bots.clone(),
        },
        &SystemClock,
    )
    .unwrap_err();
    assert_eq!(err_bot.0, 2);

    // 2) Valid bot calls bots.chats.open({ bot, chatId, focus: true })
    let ok_bot = run_open_session(
        &OpenSessionOptions {
            kind: "bot".to_string(),
            session_id: DEV_UUID.to_string(),
            bot: Some("developer".to_string()),
            worktree: None,
            orca_data_dir: fx.orca_data.clone(),
            orca_bots_dir: fx.orca_bots.clone(),
        },
        &SystemClock,
    )
    .unwrap();
    assert_eq!(ok_bot["ok"], true);

    // 3) Main session calls worktree.activate({ worktree }) + session.tabs.activate({ worktree, tabId }) + window.focus({})
    let ok_main = run_open_session(
        &OpenSessionOptions {
            kind: "main".to_string(),
            session_id: ROOT_UUID.to_string(),
            bot: None,
            worktree: Some("repo-1::/tmp/mochan-skills".to_string()),
            orca_data_dir: fx.orca_data.clone(),
            orca_bots_dir: fx.orca_bots.clone(),
        },
        &SystemClock,
    )
    .unwrap();
    assert_eq!(ok_main["ok"], true);

    let calls = recorded.lock().unwrap().clone();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].0, "bots.chats.open");
    assert_eq!(
        calls[0].1,
        json!({"bot": "developer", "chatId": DEV_UUID, "focus": true})
    );
    assert_eq!(calls[1].0, "worktree.activate");
    assert_eq!(
        calls[1].1,
        json!({"worktree": "repo-1::/tmp/mochan-skills"})
    );
    assert_eq!(calls[2].0, "session.tabs.activate");
    assert_eq!(
        calls[2].1,
        json!({"worktree": "repo-1::/tmp/mochan-skills", "tabId": "tab-main-42"})
    );
    assert_eq!(calls[3].0, "window.focus");
    assert_eq!(calls[3].1, json!({}));

    // 4) Unknown CLI flag rejected exit 2 without echoing raw flag value
    let (exit_code, err_json) = run_cli_args(
        &[
            "snapshot".to_string(),
            "--secret-unknown-flag-xyz".to_string(),
            "--json".to_string(),
        ],
        fx._tmp.path(),
        &SystemClock,
    );
    assert_eq!(exit_code, 2);
    assert!(!err_json.to_string().contains("secret-unknown-flag-xyz"));

    // 5) External host-bridge-probe RPC_POLICY_TABLE stays strictly 32 RO + 20 RW = 52!
    let ro = RPC_POLICY_TABLE
        .iter()
        .filter(|s| s.access == RpcAccessClass::ReadOnly)
        .count();
    let rw = RPC_POLICY_TABLE
        .iter()
        .filter(|s| s.access == RpcAccessClass::Mutating)
        .count();
    assert_eq!((ro, rw, RPC_POLICY_TABLE.len()), (32, 20, 52));

    stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();
}

#[test]
fn t07_long_turn_over_80_items_unattributed_filter_and_uppercase_uuid() {
    let fx = FixtureDirs::new("wr-t07");
    let turn_start = T0 + 10_000;
    let send_ts = T0 + 9_500;
    let base_ts = T0 + 1_000;

    // 1) Mock orcad with nested `latestTurn.turn` where the 80-item window does NOT contain the `turn` item itself
    let (_hits, stop, handle) = spawn_fake_upstream(
        &fx.orca_data,
        "rt-t07",
        "tok-t07",
        move |req, stream| {
            let id = req["id"].as_str().unwrap_or("1");
            let resp = json!({
                "ok": true,
                "page": {
                    "epoch": "ep-long",
                    "working": true,
                    "liveCursor": { "epoch": "ep-long", "sequence": 120 },
                    "latestTurn": {
                        "itemId": "turn-new",
                        "turn": { "state": "running", "startedAt": turn_start }
                    },
                    "items": [
                        {
                            "itemId": "old-msg",
                            "sequence": 90, "sequenceIndex": 0, "ordinal": 0,
                            "observedAt": turn_start + 500,
                            "turnScope": { "turnItemId": "turn-old" },
                            "body": { "kind": "message", "role": "assistant", "blocks": [{ "type": "text", "text": "OLD_TURN_MUST_NOT_LEAK" }] }
                        },
                        {
                            "itemId": "unattr-old",
                            "sequence": 91, "sequenceIndex": 0, "ordinal": 0,
                            "observedAt": T0 - 50_000,
                            "body": { "kind": "message", "role": "assistant", "blocks": [{ "type": "text", "text": "UNATTR_OLD_MUST_NOT_LEAK" }] }
                        },
                        {
                            "itemId": "unattr-zero",
                            "sequence": 92, "sequenceIndex": 0, "ordinal": 0,
                            "observedAt": 0,
                            "body": { "kind": "message", "role": "assistant", "blocks": [{ "type": "text", "text": "UNATTR_ZERO_MUST_NOT_LEAK" }] }
                        },
                        {
                            "itemId": "new-msg",
                            "sequence": 95, "sequenceIndex": 0, "ordinal": 0,
                            "observedAt": turn_start + 1_000,
                            "turnScope": { "turnItemId": "turn-new" },
                            "body": { "kind": "message", "role": "assistant", "blocks": [{ "type": "text", "text": "NEW_LONG_TURN_OK" }] }
                        },
                        {
                            "itemId": "unattr-fresh",
                            "sequence": 96, "sequenceIndex": 0, "ordinal": 0,
                            "observedAt": turn_start + 2_000,
                            "body": { "kind": "status", "text": "UNATTR_FRESH_OK" }
                        }
                    ]
                }
            });
            write_json_line(stream, &ok_resp(id, "rt-t07", resp));
        },
    );

    let upper_sid = DEV_UUID.to_ascii_uppercase();
    let out_orcad = run_tail(
        &TailOptions {
            session_id: upper_sid.clone(),
            cursor_source: None,
            cursor_epoch: None,
            cursor_seq: None,
            last_working: None,
            last_turn_state: None,
            hop_send_started_at_ms: Some(send_ts),
            baseline_turn_at_ms: Some(base_ts),
            limit: 80,
            orca_data_dir: fx.orca_data.clone(),
            force_sqlite: false,
        },
        &SystemClock,
    )
    .unwrap();
    assert_eq!(out_orcad.schema_version, 1);
    assert!(!out_orcad.awaiting_new_turn);
    assert!(out_orcad.working);
    assert_eq!(out_orcad.latest_turn_state.as_deref(), Some("running"));
    assert_eq!(out_orcad.session_id, DEV_UUID);
    let joined_orcad: String = out_orcad
        .stream_blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined_orcad.contains("NEW_LONG_TURN_OK"));
    assert!(joined_orcad.contains("UNATTR_FRESH_OK"));
    assert!(!joined_orcad.contains("OLD_TURN_MUST_NOT_LEAK"));
    assert!(!joined_orcad.contains("UNATTR_OLD_MUST_NOT_LEAK"));
    assert!(!joined_orcad.contains("UNATTR_ZERO_MUST_NOT_LEAK"));

    stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();

    // 2) Real SQLite with 100 items pushing `turn-sql-new` (seq=5) outside the 80-item window
    let jdb = fx.orca_data.join("agent-session-domain.db");
    let conn = Connection::open(&jdb).unwrap();
    conn.execute_batch(
        "CREATE TABLE journal_chat_state (session_id TEXT PRIMARY KEY, epoch TEXT, last_sequence INTEGER, derived_turn_item_id TEXT);
         CREATE TABLE journal_items (
           session_id TEXT, epoch TEXT, item_id TEXT, sequence INTEGER, sequence_index INTEGER,
           ordinal INTEGER, revision INTEGER, kind TEXT, message_role TEXT, lifecycle_state TEXT,
           turn_id TEXT, turn_item_id TEXT, hidden INTEGER, subagent_row INTEGER, payload_json TEXT
         );
         CREATE INDEX journal_items_visible_position ON journal_items(session_id, epoch, hidden, subagent_row, sequence, sequence_index, ordinal);
         CREATE TABLE journal_text_tail (session_id TEXT, epoch TEXT, item_id TEXT, seq INTEGER, text TEXT);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO journal_chat_state VALUES (?1, 'ep-sql', 110, 'turn-sql-new')",
        [DEV_UUID],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO journal_items VALUES (?1,'ep-sql','turn-sql-old',1,0,0,1,'turn',NULL,'completed',NULL,NULL,0,0,?2)",
        rusqlite::params![DEV_UUID, json!({"observedAt": base_ts, "body": {"kind":"turn","state":"completed","startedAt": base_ts}}).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO journal_items VALUES (?1,'ep-sql','turn-sql-new',5,0,0,1,'turn',NULL,'running',NULL,NULL,0,0,?2)",
        rusqlite::params![DEV_UUID, json!({"observedAt": turn_start, "body": {"kind":"turn","state":"running","startedAt": turn_start}}).to_string()],
    )
    .unwrap();
    for seq in 10..=104i64 {
        let txt = if seq == 104 {
            "SQL_LONG_TURN_TAIL_OK"
        } else {
            "step"
        };
        let payload = json!({
            "observedAt": turn_start + (seq as u64) * 10,
            "turnScope": { "turnItemId": "turn-sql-new" },
            "body": { "kind": "message", "role": "assistant", "blocks": [{ "type": "text", "text": txt }] }
        })
        .to_string();
        conn.execute(
            "INSERT INTO journal_items VALUES (?1,'ep-sql',?2,?3,0,0,1,'message','assistant','completed',NULL,'turn-sql-new',0,0,?4)",
            rusqlite::params![DEV_UUID, format!("m-{seq}"), seq, payload],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO journal_items VALUES (?1,'ep-sql','m-old-late',105,0,0,1,'message','assistant','completed',NULL,'turn-sql-old',0,0,?2)",
        rusqlite::params![
            DEV_UUID,
            json!({
                "observedAt": turn_start + 5000,
                "turnScope": { "turnItemId": "turn-sql-old" },
                "body": { "kind": "message", "role": "assistant", "blocks": [{ "type": "text", "text": "SQL_OLD_ATTR_MUST_NOT_LEAK" }] }
            }).to_string()
        ],
    )
    .unwrap();
    drop(conn);

    let out_sql = run_tail(
        &TailOptions {
            session_id: upper_sid,
            cursor_source: None,
            cursor_epoch: None,
            cursor_seq: None,
            last_working: None,
            last_turn_state: None,
            hop_send_started_at_ms: Some(send_ts),
            baseline_turn_at_ms: Some(base_ts),
            limit: 80,
            orca_data_dir: fx.orca_data.clone(),
            force_sqlite: true,
        },
        &SystemClock,
    )
    .unwrap();
    assert_eq!(out_sql.schema_version, 1);
    assert!(!out_sql.awaiting_new_turn);
    assert!(out_sql.working);
    assert_eq!(out_sql.latest_turn_state.as_deref(), Some("running"));
    let joined_sql: String = out_sql
        .stream_blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined_sql.contains("SQL_LONG_TURN_TAIL_OK"));
    assert!(!joined_sql.contains("SQL_OLD_ATTR_MUST_NOT_LEAK"));
}

#[test]
fn t08_ancestor_symlink_fd_checks_and_shared_redaction_vectors() {
    use host_bridge_probe::relay_redact::{
        redact_text, sanitize_single_line, truncate_tail_utf8_bytes,
    };
    use host_bridge_probe::relay_summary::{read_overlay_file, read_single_step_shipper_report};
    use std::os::unix::fs::symlink;

    let fx = FixtureDirs::new("wr-t08");
    let decoy = fx._tmp.path().join("decoy");
    fs::create_dir_all(decoy.join("CHX-1")).unwrap();
    fs::write(decoy.join("CHX-1/dev-r1.md"), "SECRET_DECOY").unwrap();
    fs::write(decoy.join("CHX-1-ship.md"), "READY\n- DECOY_SHIP").unwrap();

    symlink(&decoy, fx.staging.join("sym-proj")).unwrap();
    assert!(read_overlay_file(&fx.staging, &fx.cloud, "sym-proj", "CHX-1", "dev-r1.md").is_none());

    fs::create_dir_all(fx.staging.join("real-proj")).unwrap();
    symlink(decoy.join("CHX-1"), fx.staging.join("real-proj/CHX-1")).unwrap();
    assert!(read_overlay_file(&fx.staging, &fx.cloud, "real-proj", "CHX-1", "dev-r1.md").is_none());

    assert!(read_overlay_file(&fx.staging, &fx.cloud, "..", "CHX-1", "dev-r1.md").is_none());
    assert!(
        read_overlay_file(&fx.staging, &fx.cloud, "real-proj", "../etc", "dev-r1.md").is_none()
    );

    let bots_sym_shipper = fx._tmp.path().join("bots-sym-1");
    fs::create_dir_all(&bots_sym_shipper).unwrap();
    symlink(&decoy, bots_sym_shipper.join("shipper")).unwrap();
    assert!(read_single_step_shipper_report(&bots_sym_shipper, "CHX-1").is_none());

    let bots_sym_reports = fx._tmp.path().join("bots-sym-2");
    fs::create_dir_all(bots_sym_reports.join("shipper")).unwrap();
    symlink(&decoy, bots_sym_reports.join("shipper/reports")).unwrap();
    assert!(read_single_step_shipper_report(&bots_sym_reports, "CHX-1").is_none());

    write_0600(
        &fx.relay_state.join("relays/wrong-name.json"),
        json!({
            "schema_version": 1,
            "relay_id": "mochan-skills-CHX-999",
            "chain_instance_id": "1111222233334444",
            "project": "mochan-skills",
            "issue": "CHX-999",
            "root_coordinator_session_id": ROOT_UUID,
            "status": "active",
            "active_hop_seq": 1,
            "active_bot": "developer",
            "active_chat_id": DEV_UUID,
            "updated_at_ms": T0,
            "hops": []
        })
        .to_string()
        .as_bytes(),
    );
    write_0600(
        &fx.relay_state
            .join("history/mochan-skills-CHX-888__aaaa1111bbbb2222__0001.json"),
        json!({
            "schemaVersion": 1,
            "relayId": "mochan-skills-CHX-888",
            "inst": "cccc3333dddd4444",
            "segment": 1,
            "project": "mochan-skills",
            "issue": "CHX-888",
            "rootSessionId": ROOT_UUID,
            "outcome": "completed",
            "updatedAtMs": T0,
            "events": []
        })
        .to_string()
        .as_bytes(),
    );
    let snap = build_workflow_snapshot(&fx.snap_opts(T0));
    assert!(
        snap.instances
            .iter()
            .all(|i| i.issue != "CHX-999" && i.issue != "CHX-888")
    );

    let r_short = redact_text(r#"password="1234" api_key='ab' DB_PASSWORD=xyz"#);
    assert!(!r_short.contains("1234") && !r_short.contains("'ab'") && !r_short.contains("xyz"));
    let r_quoted =
        redact_text(r#"token="my secret, with \"escaped\" quote" secret="unclosed tail value"#);
    assert!(
        !r_quoted.contains("my secret")
            && !r_quoted.contains("escaped")
            && !r_quoted.contains("unclosed tail")
    );
    assert_eq!(
        redact_text("api_key=null password=true token=false secret=none"),
        "api_key=null password=true token=false secret=none"
    );
    let r_qlit = redact_text(r#"password="null" token="true""#);
    assert!(!r_qlit.contains("\"null\"") && !r_qlit.contains("\"true\""));
    let r_auth = redact_text("Authorization: Basic dXNlcjpwYXNz123 Bearer shorttok");
    assert!(!r_auth.contains("dXNlcjpwYXNz123") && !r_auth.contains("shorttok"));
    assert!(r_auth.contains("Basic [REDACTED]") && r_auth.contains("Bearer [REDACTED]"));
    let once = redact_text(r#"api_key="s3cr3t" Bearer tok123"#);
    assert_eq!(redact_text(&once), once);
    let trunc_s = sanitize_single_line("prefix password=secretval", 14);
    assert!(!trunc_s.contains("[REDAC") || trunc_s.contains("[REDACTED]"));
    let trunc_tail = truncate_tail_utf8_bytes("hello [REDACTED] world", 12);
    assert!(!trunc_tail.starts_with("ACTED]") && !trunc_tail.starts_with("EDACTED]"));
}

#[test]
fn t09_ledger_uuid_mixed_round_read_26_instances_and_subcommand_cli_flags() {
    use host_bridge_probe::relay_summary::{extract_role_summary, parse_pr_ledger};
    let fx = FixtureDirs::new("wr-t09");

    // 1) F8: real ledger backtick root UUID line
    let ledger_md = format!(
        "# CHX-224 PR 总账单（feat/chx224）\n- 发起主会话 `orca_session_id`：`{ROOT_UUID}`\n## 阶段 1\n- 路线拍板完成\n"
    );
    let parsed = parse_pr_ledger("mochan-skills", "CHX-224", &ledger_md, T0, false);
    assert_eq!(parsed.root_session_id.as_deref(), Some(ROOT_UUID));

    // 2) F24 + A1: `### 审校修订留痕` extracted, and mixed-round `fix-r1` NEVER falls back to `plan-verify-r1.md`
    let stg = fx.staging.join("mochan-skills/CHX-224");
    fs::create_dir_all(&stg).unwrap();
    fs::write(
        stg.join("CHX-224-plan.md"),
        "## 交接\n### 审校修订留痕\n- `2027-01-02 fix-r1`：完成高危闭环\n### 下节\n- SHOULD_NOT_APPEAR\n",
    )
    .unwrap();
    fs::write(
        stg.join("plan-verify-r1.md"),
        "- OLD_PLAN_R1_MUST_NOT_BLEED\n",
    )
    .unwrap();
    let alyse_bullets = extract_role_summary(
        &fx.staging,
        &fx.cloud,
        &fx.orca_bots,
        "mochan-skills",
        "CHX-224",
        "alyse",
        "无轮号主题",
    );
    assert!(alyse_bullets.iter().any(|b| b.contains("完成高危闭环")));
    assert!(
        !alyse_bullets
            .iter()
            .any(|b| b.contains("SHOULD_NOT_APPEAR"))
    );

    let pv_fix_missing = extract_role_summary(
        &fx.staging,
        &fx.cloud,
        &fx.orca_bots,
        "mochan-skills",
        "CHX-224",
        "plan-verifier",
        "[CHX-224] 修复审校 fix-r1",
    );
    assert!(
        pv_fix_missing.is_empty(),
        "missing fix-verify-r1.md must NOT fall back to plan-verify-r1.md, got {pv_fix_missing:?}"
    );

    // 3) F9 + F16 + F17: 27 instances (select #26), old paused loses to newer completed,
    //    same-chain shipper never reads single-step shipper report, same-second architect closes post_research
    let ship_dir = fx.orca_bots.join("shipper/reports");
    fs::create_dir_all(&ship_dir).unwrap();
    fs::write(
        ship_dir.join("CHX-26-ship.md"),
        "READY\n- SINGLE_STEP_SHIPPER_MUST_NOT_LEAK\n",
    )
    .unwrap();

    for i in 1..=27u32 {
        let iss = format!("CHX-{i}");
        let inst_old = format!("000000000000{i:04x}");
        let inst_new = format!("ffff00000000{i:04x}");
        write_0600(
            &fx.relay_state.join(format!(
                "history/mochan-skills-{iss}__{inst_old}__0001.json"
            )),
            json!({
                "schemaVersion": 1,
                "relayId": format!("mochan-skills-{iss}"),
                "inst": inst_old,
                "segment": 1,
                "project": "mochan-skills",
                "issue": iss,
                "rootSessionId": ROOT_UUID,
                "outcome": "paused",
                "updatedAtMs": T0 + u64::from(i) * 100,
                "events": [{
                    "eventKey": format!("{inst_old}:1:hop"),
                    "eventType": "hop",
                    "relayId": format!("mochan-skills-{iss}"),
                    "hop": 1,
                    "role": "developer",
                    "sessionId": DEV_UUID,
                    "startedAtMs": T0 + u64::from(i) * 100,
                    "endedAtMs": T0 + u64::from(i) * 100 + 10,
                    "outcome": "paused",
                    "subject": "old paused",
                    "summary": ["OLD_PAUSED"]
                }]
            })
            .to_string()
            .as_bytes(),
        );
        let new_ts = if i == 26 {
            T0 + 5_000
        } else {
            T0 + 50_000 + u64::from(i) * 1_000
        };
        write_0600(
            &fx.relay_state.join(format!(
                "history/mochan-skills-{iss}__{inst_new}__0001.json"
            )),
            json!({
                "schemaVersion": 1,
                "relayId": format!("mochan-skills-{iss}"),
                "inst": inst_new,
                "segment": 1,
                "project": "mochan-skills",
                "issue": iss,
                "rootSessionId": ROOT_UUID,
                "outcome": "completed",
                "updatedAtMs": new_ts,
                "events": [{
                    "eventKey": format!("{inst_new}:1:hop"),
                    "eventType": "hop",
                    "relayId": format!("mochan-skills-{iss}"),
                    "hop": 1,
                    "role": "shipper",
                    "sessionId": SHIP_UUID,
                    "startedAtMs": new_ts - 500,
                    "endedAtMs": new_ts,
                    "outcome": "completed",
                    "subject": "[CHX-26] 发布收尾",
                    "summary": ["PERSISTED_SHIPPER_SUMMARY"]
                }]
            })
            .to_string()
            .as_bytes(),
        );
    }

    let odb = fx.orca_data.join("orchestration.db");
    let oconn = Connection::open(&odb).unwrap();
    oconn
        .execute_batch(
            "CREATE TABLE messages (id TEXT PRIMARY KEY, from_handle TEXT, to_handle TEXT, subject TEXT, created_at TEXT, sequence INTEGER);
             CREATE TABLE bot_requests (message_id TEXT PRIMARY KEY, to_bot_id TEXT, root_key TEXT);
             CREATE TABLE open_bot_requests (message_id TEXT PRIMARY KEY);
             CREATE TABLE bot_request_outcomes (message_id TEXT PRIMARY KEY, outcome TEXT, ended_at TEXT, recorded_at TEXT);",
        )
        .unwrap();
    // 2027-01-01T18:00:00+08:00 == 2027-01-01T10:00:00Z; ended_at == T0 + 4_500 (same ms as CHX-26 shipper start!)
    oconn
        .execute(
            "INSERT INTO messages VALUES ('m-arch', ?1, ?2, 'CHX-26 调研', '2027-01-01T18:00:00+08:00', 1)",
            rusqlite::params![
                format!("orca_session_id:{ROOT_UUID}"),
                format!("orca_session_id:{ARCH_UUID}")
            ],
        )
        .unwrap();
    oconn
        .execute(
            "INSERT INTO bot_requests VALUES ('m-arch', 'architect', 'rk')",
            [],
        )
        .unwrap();
    oconn
        .execute(
            "INSERT INTO bot_request_outcomes VALUES ('m-arch', 'replied', '2027-01-01 10:40:04.500', '2027-01-01 10:40:04.500')",
            [],
        )
        .unwrap();
    // Invalid calendar date row must parse as 0 (not panic or overflow)
    oconn
        .execute(
            "INSERT INTO messages VALUES ('m-bad-date', ?1, ?2, 'CHX-26 bad', '2027-02-30 10:00:00', 2)",
            rusqlite::params![
                format!("orca_session_id:{ROOT_UUID}"),
                format!("orca_session_id:{OTHER_UUID}")
            ],
        )
        .unwrap();
    oconn
        .execute(
            "INSERT INTO bot_requests VALUES ('m-bad-date', 'curator', 'rk')",
            [],
        )
        .unwrap();
    oconn
        .execute(
            "INSERT INTO bot_request_outcomes VALUES ('m-bad-date', 'replied', '2027-02-30 10:00:00', '2027-02-30 10:00:00')",
            [],
        )
        .unwrap();
    drop(oconn);

    let mut opts26 = fx.snap_opts(T0 + 200_000);
    opts26.selected_key = Some("mochan-skills:CHX-26".to_string());
    let snap26 = build_workflow_snapshot(&opts26);
    assert_eq!(snap26.instances.len(), 25);
    assert_eq!(snap26.selected_key.as_deref(), Some("mochan-skills:CHX-26"));
    let wf26 = snap26
        .active_workflow
        .expect("26th instance must be selectable");
    assert_eq!(wf26.overall_status, "completed");
    let ship_node = wf26.nodes.iter().find(|n| n.role == "shipper").unwrap();
    assert!(
        ship_node
            .summary_bullets
            .iter()
            .any(|b| b.contains("PERSISTED_SHIPPER_SUMMARY"))
    );
    assert!(
        !ship_node
            .summary_bullets
            .iter()
            .any(|b| b.contains("SINGLE_STEP_SHIPPER_MUST_NOT_LEAK"))
    );
    let post_res = wf26
        .nodes
        .iter()
        .find(|n| n.node_id == "main:post_research")
        .unwrap();
    assert_eq!(post_res.state, "completed");
    let bad_node = wf26
        .nodes
        .iter()
        .find(|n| n.node_id == "orch:m-bad-date")
        .unwrap();
    assert_eq!(
        bad_node.started_at_ms, 0,
        "invalid calendar date 2027-02-30 must be rejected"
    );
    let arch_node = wf26
        .nodes
        .iter()
        .find(|n| n.node_id == "orch:m-arch")
        .unwrap();
    assert_eq!(
        arch_node.started_at_ms, 1_798_797_600_000,
        "+08:00 must convert to exact UTC ms"
    );

    // 4) F14: parts wins arbitration -> stale legacy activeWorktreeId must NOT bleed
    let pid = "p-f14";
    fs::write(
        fx.orca_data.join("orca-profile-index.json"),
        json!({"activeProfileId": pid}).to_string(),
    )
    .unwrap();
    let pdir = fx.orca_data.join("profiles").join(pid);
    fs::create_dir_all(&pdir).unwrap();
    let pconn = Connection::open(pdir.join("profile-state.db")).unwrap();
    pconn
        .execute_batch(
            "CREATE TABLE profile_state_documents (domain TEXT PRIMARY KEY, revision INTEGER, payload TEXT);
             CREATE TABLE profile_state_document_parts_meta (domain TEXT PRIMARY KEY, revision INTEGER, legacy_revision INTEGER);
             CREATE TABLE profile_state_document_parts (domain TEXT, part_key TEXT, payload TEXT);",
        )
        .unwrap();
    pconn
        .execute(
            "INSERT INTO profile_state_documents VALUES ('workspaceSession', 2, ?1)",
            [json!({"activeWorktreeId": "repo-stale::/tmp/stale-project"}).to_string()],
        )
        .unwrap();
    pconn
        .execute(
            "INSERT INTO profile_state_document_parts_meta VALUES ('workspaceSession', 5, 2)",
            [],
        )
        .unwrap();
    drop(pconn);
    let snap_f14 = build_workflow_snapshot(&fx.snap_opts(T0 + 200_000));
    assert_eq!(
        snap_f14.focus.active_worktree_id, None,
        "when parts wins arbitration, stale legacy activeWorktreeId must NOT bleed"
    );

    // 5) F15 + B2: tail accepts --orca-data-dir without exit 2
    let (tail_rc, _) = run_cli_args(
        &[
            "tail".to_string(),
            "--session-id".to_string(),
            DEV_UUID.to_string(),
            "--orca-data-dir".to_string(),
            fx.orca_data.to_string_lossy().to_string(),
            "--force-sqlite".to_string(),
            "--json".to_string(),
        ],
        fx._tmp.path(),
        &SystemClock,
    );
    assert_ne!(tail_rc, 2);

    // 6) R2-B-L1: multi-byte UTF-8 straddling timestamp byte index 19 must return None without panicking
    assert_eq!(
        host_bridge_probe::relay_topology::parse_utc_timestamp_ms("2027-01-02T10:00:中"),
        None
    );
}
