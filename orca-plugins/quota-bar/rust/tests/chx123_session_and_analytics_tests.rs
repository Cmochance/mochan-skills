//! Synthetic databases only; no host account, network or GUI access.
use quota_bar_probe::{
    format::format_session_item,
    model::{ProbePaths, ProviderTab as P},
    telemetry_analytics as analytics, telemetry_cache as tc,
    telemetry_model::*,
    telemetry_opencode::{OpenCodeDbCursorV1, OpenCodeSessionCarryV1},
    telemetry_orca_session as orca,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};
const NOW: i64 = 1_800_000_000_000;
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "qb-123-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("orca")).unwrap();
        Self(root)
    }
    fn paths(&self) -> ProbePaths {
        let root = &self.0;
        ProbePaths {
            telemetry_snapshot_file: root.join("runtime/telemetry-snapshot-v1.json"),
            telemetry_cursors_file: root.join("runtime/telemetry-cursors-v1.json"),
            telemetry_archive_file: root.join("runtime/telemetry-archive-v1.json"),
            orca_profile_db: root.join("orca/profile-state.db"),
            orca_session_db: root.join("orca/agent-session-domain.db"),
            orca_orchestration_db: root.join("orca/orchestration.db"),
            orca_agy_sessions_dir: root.join("orca/agy-sessions"),
            agy_cli_dir: root.join("agy"),
            kiro_sessions_dir: root.join("kiro/sessions"),
            runtime_dir: root.join("runtime"),
            orca_bin: None,
            cache_file: root.join("runtime/cache-v1.json"),
            agy_quota_snapshot: root.join("agy/cache/quota_snapshot.json"),
            orca_usage_readings: root.join("orca/readings.json"),
            codex_session_dirs: vec![root.join("codex/sessions")],
            codex_auth_files: vec![],
            kiro_db_path: root.join("none"),
            opencode_db_path: root.join("opencode/opencode.db"),
            opencode_config_path: root.join("opencode/opencode.json"),
            e2b_config_path: root.join("e2b/config.json"),
        }
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}
fn set_focus(p: &ProbePaths, rev: u64, selected: Value, active: Value) {
    let c = Connection::open(&p.orca_profile_db).unwrap();
    c.execute_batch("CREATE TABLE IF NOT EXISTS profile_state_document_parts(domain TEXT,part_key TEXT PRIMARY KEY,payload TEXT);
  CREATE TABLE IF NOT EXISTS profile_state_document_parts_meta(domain TEXT PRIMARY KEY,revision INTEGER);
  CREATE TABLE IF NOT EXISTS profile_state_documents(domain TEXT PRIMARY KEY,payload TEXT);
  DELETE FROM profile_state_document_parts;").unwrap();
    c.execute(
        "INSERT OR REPLACE INTO profile_state_document_parts_meta VALUES('workspaceSession',?)",
        [rev],
    )
    .unwrap();
    for (k, v) in [
        (
            json!(["activeWorktreeId"]),
            if selected.is_null() {
                Value::Null
            } else {
                json!("w")
            },
        ),
        (
            json!(["unifiedTabs", "w"]),
            json!([{"id":"agent","entityId":selected,"contentType":"agent-session","worktreeId":"w","lastFocusedAt":1720000000000_i64},
      {"id":"other","entityId":"wrong","contentType":"agent-session","lastFocusedAt":1720000000001_i64},
      {"id":"foreign","entityId":"bad","contentType":"agent-session","worktreeId":"another"}]),
        ),
        (json!(["activeGroupIdByWorktree", "w"]), json!("g")),
        (
            json!(["tabGroups", "w"]),
            json!([{"id":"other","activeTabId":"other"},{"id":"g","activeTabId":active,"recentTabIds":["other","agent","foreign","terminal"]}]),
        ),
    ] {
        c.execute(
            "INSERT INTO profile_state_document_parts VALUES('workspaceSession',?,?)",
            [k.to_string(), v.to_string()],
        )
        .unwrap();
    }
}
fn doc(p: &ProbePaths, domain: &str, v: Value) {
    Connection::open(&p.orca_profile_db)
        .unwrap()
        .execute(
            "INSERT OR REPLACE INTO profile_state_documents VALUES(?,?)",
            [domain, &v.to_string()],
        )
        .unwrap();
}
fn add(p: &ProbePaths, id: &str, provider: &str, wk: &str, dir: Value) {
    let c = Connection::open(&p.orca_session_db).unwrap();
    c.execute_batch("CREATE TABLE IF NOT EXISTS agent_session_records(session_id TEXT PRIMARY KEY,record_json TEXT,adopted_native_id TEXT);").unwrap();
    let v = json!({"provider":provider,"location":{"workspaceId":wk},"launchDirectory":dir,"conversationName":"SECRET","providerConversationTitle":"SECRET"});
    c.execute(
        "INSERT INTO agent_session_records VALUES(?,?,?)",
        [id, &v.to_string(), id],
    )
    .unwrap();
}
fn family(p: &ProbePaths) -> Vec<orca::Member> {
    orca::family(p, &orca::read_orca_focus(p).unwrap())
}
fn scan(p: &ProbePaths) -> tc::Scan {
    tc::scan(p, None, true, NOW, deadline()).unwrap()
}
fn save(p: &ProbePaths, s: tc::Scan) -> Value {
    tc::commit(p, s, NOW).unwrap();
    tc::view(p, false)
}
fn event(sid: Id, provider: P) -> CompactRequestEvent {
    CompactRequestEvent {
        session: sid,
        provider,
        at: NOW,
        ..Default::default()
    }
}
#[test]
fn test_session_badge_format_no_concentric_ring() {
    assert_eq!(format_session_item(None, true).text, "-- · --");
    let b = SessionBadgeSummary {
        cache_hit_pct: Some(97.6),
        average_tps: Some(122.7),
        ..Default::default()
    };
    assert_eq!(format_session_item(Some(&b), true).text, "97.6% · 122.7t/s");
}

#[test]
fn test_128_raw_budget_dedup_edges_late_bot_and_focused_file_subagent() {
    let t = Temp::new();
    let p = t.paths();
    set_focus(&p, 1, json!("root"), json!("agent"));
    // Legacy active-tab key allows testing the family independently of tab groups.
    let c = Connection::open(&p.orca_profile_db).unwrap();
    c.execute(
        "INSERT INTO profile_state_document_parts VALUES('workspaceSession',?,?)",
        [
            json!(["activeTabIdByWorktree", "w"]).to_string(),
            json!("agent").to_string(),
        ],
    )
    .unwrap();
    let db = Connection::open(&p.orca_orchestration_db).unwrap();
    db.execute_batch("CREATE TABLE worker_dock_delegations(source TEXT,target TEXT,last_at INTEGER,message_id TEXT);
 CREATE TABLE bot_requests(message_id TEXT,to_bot_id TEXT);
 CREATE TABLE dispatch_contexts(creator_orca_session_id TEXT,assignee_orca_session_id TEXT,id TEXT);
 CREATE TABLE worker_dispatches(dispatch_id TEXT,worktree_id TEXT);").unwrap();
    doc(&p, "repos", json!([{"id":"repo","displayName":"Project"}]));
    doc(
        &p,
        "bots",
        json!([{"id":"bot-sh","name":"shipper","folderWorkspaceId":"folder:sh"}]),
    );
    add(&p, "root", "codex", "repo::/repo", Value::Null);
    for i in 1..=40 {
        let id = format!("c{i}");
        add(
            &p,
            &id,
            "codex",
            if i > 20 { "" } else { "repo::/linked" },
            Value::Null,
        );
        for _ in 0..3 {
            if i <= 20 {
                db.execute(
                    "INSERT INTO worker_dock_delegations VALUES('root',?1,?2,?1)",
                    (&id, i),
                )
                .unwrap();
            } else {
                db.execute("INSERT INTO dispatch_contexts VALUES('root',?1,?1)", [&id])
                    .unwrap();
            }
        }
        db.execute(
            "INSERT INTO worker_dispatches VALUES(?1,'repo::/worktree')",
            [&id],
        )
        .unwrap();
    }
    db.execute_batch("INSERT INTO worker_dock_delegations VALUES('c37','c38',1,'msg');INSERT INTO bot_requests VALUES('msg','bot-sh')").unwrap();
    let members = family(&p);
    assert_eq!(members.len(), 41);
    let dir = &p.codex_session_dirs[0];
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("rollout-child.jsonl"),
        json!({"payload":{"id":"child","parent_thread_id":"c38"}}).to_string(),
    )
    .unwrap();
    let sources = orca::discover(&p, None, &members, true, deadline());
    assert_eq!(sources.len(), 1);
    let mut rows: Vec<_> = members.iter().map(|m| event(m.sid, m.provider)).collect();
    rows.push(CompactRequestEvent::new(&sources[0], 0, NOW, "req"));
    rows.push(event(5, P::OpenCode));
    let view = analytics::snapshot(&mut rows, &members, &BTreeMap::new(), None, NOW);
    assert_eq!(view.providers["codex"].len(), 42);
    assert_eq!(view.opencode_badge.unwrap().requests_30d, 1);
    let s = serde_json::to_value(view.active_session.unwrap()).unwrap();
    assert_eq!(s["pages"][0]["requests"], 42);
    assert_eq!(s["cards"][0]["session_count"], 40);
    assert_eq!(s["cards"][1]["title"], "shipper");
    assert_eq!(s["cards"][1]["session_count"], 2);
}

#[test]
fn test_same_bot_and_same_project_multi_session_weighted_merge() {
    let t = Temp::new();
    let p = t.paths();
    set_focus(&p, 1, json!("root"), json!("agent"));
    let db = Connection::open(&p.orca_orchestration_db).unwrap();
    db.execute_batch("CREATE TABLE worker_dock_delegations(source TEXT,target TEXT);INSERT INTO worker_dock_delegations VALUES ('root','a'),('root','b'),('root','empty'),('root','x'),('root','y')").unwrap();
    doc(
        &p,
        "repos",
        json!([{"id":"repo","displayName":"mochan-skills"}]),
    );
    doc(
        &p,
        "bots",
        json!([{"id":"arch","folderWorkspaceId":"folder:a","name":"architect"},{"id":"rev","folderWorkspaceId":"folder:r","name":"reviewer"}]),
    );
    add(&p, "root", "codex", "repo::/repo", Value::Null);
    for id in ["a", "b", "empty"] {
        add(&p, id, "opencode", "folder:a", Value::Null);
    }
    for id in ["x", "y"] {
        add(&p, id, "kiro", "folder:r", Value::Null);
    }
    let members = family(&p);
    assert_eq!(members.len(), 6);
    let mut oc = OpenCodeDbCursorV1::default();
    let mut rows = vec![];
    for (id, fresh, cached, ms, used) in
        [("a", 90, 10, 1000, 200_000), ("b", 100, 800, 3000, 450_000)]
    {
        let sid = session_id(P::OpenCode, id);
        oc.sessions.insert(
            sid,
            OpenCodeSessionCarryV1 {
                turns: 2,
                steps: 3,
                ..Default::default()
            },
        );
        rows.push(CompactRequestEvent {
            fresh,
            cached,
            timed_gen: 100,
            timed_ms: ms,
            generated: 100,
            direct_cost: Some(0.5),
            context: Some(Context {
                used: Some(used),
                window: Some(1_000_000),
                ..Default::default()
            }),
            ..event(sid, P::OpenCode)
        });
    }
    oc.sessions.insert(
        42,
        OpenCodeSessionCarryV1 {
            parent: Some(session_id(P::OpenCode, "a")),
            ..Default::default()
        },
    );
    rows.push(event(42, P::OpenCode));
    for id in ["x", "y"] {
        rows.push(CompactRequestEvent {
            credits: Some(1.),
            ..event(session_id(P::Kiro, id), P::Kiro)
        });
    }
    let s = serde_json::to_value(
        analytics::snapshot(&mut rows, &members, &BTreeMap::new(), Some(&oc), NOW)
            .active_session
            .unwrap(),
    )
    .unwrap();
    let names = |k: &str| {
        s[k].as_array()
            .unwrap()
            .iter()
            .map(|v| v["title"].as_str().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(names("cards"), ["mochan-skills", "architect", "reviewer"]);
    assert_eq!(
        names("pages"),
        ["总", "mochan-skills", "architect", "reviewer"]
    );
    assert_eq!(s["cards"][1]["session_count"], 4);
    assert_eq!(s["cards"][1]["context"]["used"], 450_000);
    let a = &s["pages"][2];
    assert_eq!(a["requests"], 3);
    assert_eq!(a["turns"], 4);
    assert_eq!(a["steps"], 6);
    assert_eq!(a["average_tps"], 50.);
    assert_eq!(a["cache_hit_pct"], 81.);
    assert_eq!(a["fresh"], 190);
    assert_eq!(a["generated"], 200);
    assert_eq!(a["direct_cost_usd"], 1.);
    assert_eq!(a["estimated_cost"], true);
    assert_eq!(s["pages"][3]["estimated_cost"], false);
    assert_eq!(s["pages"][0]["turns"], 4);
    assert_eq!(s["pages"][0]["requests"], 5);
    assert_eq!(s["pages"][0]["direct_cost_usd"], 1.08);
}

#[test]
fn test_snapshot_retention_unfocused_in_flight_switch_busy_late_scan_and_profile_recreate() {
    let t = Temp::new();
    let p = t.paths();
    for id in ["A", "B", "C"] {
        add(&p, id, "codex", "", Value::Null);
    }
    let active = |id: &str, r: u64| set_focus(&p, r, json!(id), json!("agent"));
    let check = |v: Value, id: &str, r: u64, retained: bool| {
        assert_eq!(v["committed_focus_rev"], r);
        assert_eq!(v["active_session"]["retained"], retained);
        assert_eq!(v["session_badge"]["title"], public_title(P::Codex, id));
    };
    active("A", 4);
    let older = scan(&p);
    active("A", 5);
    check(save(&p, older), "A", 5, false);
    set_focus(&p, 6, json!("A"), json!("terminal"));
    check(save(&p, scan(&p)), "A", 6, false);
    set_focus(&p, 7, Value::Null, Value::Null);
    check(save(&p, scan(&p)), "A", 7, true);
    active("A", 8);
    check(save(&p, scan(&p)), "A", 8, false);
    let late = scan(&p);
    let racing = scan(&p);
    active("B", 9);
    check(save(&p, racing), "A", 8, true);
    let busy = scan(&p);
    let c = Connection::open(&p.orca_profile_db).unwrap();
    c.execute_batch("BEGIN EXCLUSIVE").unwrap();
    check(save(&p, busy), "A", 8, true);
    c.execute_batch("ROLLBACK").unwrap();
    drop(c);
    check(save(&p, scan(&p)), "B", 9, false);
    check(save(&p, late), "B", 9, false);
    fs::remove_file(&p.orca_profile_db).unwrap();
    let s = save(&p, scan(&p));
    assert!(s["session_badge"].is_null() && s["active_session"].is_null());
    assert_eq!(s["committed_focus_rev"], 0);
    active("C", 1);
    check(save(&p, scan(&p)), "C", 1, false);
    active("B", 9);
    check(save(&p, scan(&p)), "B", 9, false);
    fs::remove_file(&p.orca_profile_db).unwrap();
    active("C", 1);
    check(save(&p, scan(&p)), "C", 1, false);
}

#[test]
fn test_trusted_bot_roots_entity_key_separation_and_malicious_name_rejection() {
    let t = Temp::new();
    let p = t.paths();
    set_focus(&p, 1, json!("root"), json!("agent"));
    let bots = t.0.join("orca/bots");
    let safe = bots.join("real");
    let repo = t.0.join("repo");
    for dir in [&safe, &repo] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(safe.join("bot.json"), r#"{"id":"bot1","name":"Dot"}"#).unwrap();
    fs::write(repo.join("bot.json"), r#"{"id":"bot1","name":"SECRET"}"#).unwrap();
    std::os::unix::fs::symlink(&repo, bots.join("escape")).unwrap();
    let bad = bots.join("bad");
    fs::create_dir(&bad).unwrap();
    std::os::unix::fs::symlink(repo.join("bot.json"), bad.join("bot.json")).unwrap();
    doc(
        &p,
        "bots",
        json!([{"id":"bot1","folderWorkspaceId":"folder:b","name":"old"}]),
    );
    doc(
        &p,
        "folderWorkspaces",
        json!([{"id":"folder:b","folderPath":safe,"name":"other"},{"id":"folder:f","folderPath":repo,"name":"ordinary"}]),
    );
    doc(
        &p,
        "repos",
        json!([{"id":"aa","displayName":"same","path":repo},{"id":"bb","displayName":"same"},{"id":"cc","displayName":"SECRET:/path"},{"id":"dd","displayName":"SECRET@example.invalid"}]),
    );
    let db = Connection::open(&p.orca_orchestration_db).unwrap();
    db.execute_batch("CREATE TABLE worker_dock_delegations(source TEXT,target TEXT);")
        .unwrap();
    for (id, wk, path) in [
        ("root", "aa::/repo", json!(repo)),
        ("linked", "aa::/linked", Value::Null),
        ("anon", "", json!(repo)),
        ("other", "bb::/other", Value::Null),
        ("real", "folder:b", Value::Null),
        ("directory", "", json!(safe)),
        ("forged", "folder:f", json!(repo)),
        ("outside", "", json!(bots.join("escape"))),
        ("linked-file", "", json!(bad)),
        ("traversal", "", json!(safe.join("../real"))),
        ("unsafe", "cc::/safe", Value::Null),
        ("mail", "dd::/end", Value::Null),
    ] {
        add(&p, id, "codex", wk, path);
        db.execute("INSERT INTO worker_dock_delegations VALUES('root',?)", [id])
            .unwrap();
    }
    let s = save(&p, scan(&p));
    let cards = s["active_session"]["cards"].as_array().unwrap();
    assert_eq!(cards[0]["session_count"], 3);
    assert_eq!(cards.iter().filter(|v| v["title"] == "same").count(), 2);
    assert!(
        cards
            .iter()
            .any(|v| v["title"] == "Dot" && v["session_count"] == 2)
    );
    assert!(cards.iter().any(|v| v["title"] == "ordinary"));
    for file in [
        &p.telemetry_snapshot_file,
        &p.telemetry_archive_file,
        &p.telemetry_cursors_file,
    ] {
        let text = fs::read_to_string(file).unwrap();
        for denied in [
            "SECRET",
            "@",
            "group_key",
            "repo-id:",
            "bot-id:",
            "bot-dir:",
            "folder-id:",
            t.0.to_str().unwrap(),
        ] {
            assert!(!text.contains(denied), "{denied} leaked");
        }
    }
}

#[test]
fn test_group_budget_includes_later_members_of_selected_groups() {
    let t = Temp::new();
    let p = t.paths();
    set_focus(&p, 1, json!("root"), json!("agent"));
    add(&p, "root", "codex", "", Value::Null);
    let root = family(&p).pop().unwrap();
    let mut members = vec![];
    let mut events = vec![];
    for i in 0..132 {
        let mut m = root.clone();
        m.sid = i;
        if i < 120 {
            m.group_key = format!("g{i}");
        } else {
            m.group_key = "g0".into();
        }
        members.push(m);
        events.push(event(i, P::Codex));
    }
    let out = analytics::snapshot(&mut events, &members, &BTreeMap::new(), None, NOW);
    assert_eq!(out.providers["codex"].len(), 132);
    let a = serde_json::to_value(out.active_session.unwrap()).unwrap();
    assert_eq!(a["cards"].as_array().unwrap().len(), 17);
    assert_eq!(a["cards"][0]["session_count"], 9);
    assert_eq!(a["pages"][0]["requests"], 25);

    // A delegated session can be known before its first request arrives.
    let mut parent = root;
    parent.sid = 7;
    parent.provider = P::Antigravity;
    let mut files = BTreeMap::new();
    for sid in 7..10 {
        let mut file = JsonlCursorV1 {
            sid,
            ..Default::default()
        };
        file.carry_state.children = vec![sid + 1, sid + 1];
        files.insert(sid, file);
    }
    let out = analytics::snapshot(&mut [], &[parent], &files, None, NOW);
    let a = serde_json::to_value(out.active_session.unwrap()).unwrap();
    assert_eq!(a["cards"][0]["session_count"], 3);
    assert_eq!(a["pages"][0]["requests"], 0);
}

#[test]
fn test_focus_legacy_then_single_group_then_latest_and_old_cost_compatibility() {
    let t = Temp::new();
    let p = t.paths();
    set_focus(&p, 1, json!("root"), json!("agent"));
    let c = Connection::open(&p.orca_profile_db).unwrap();
    let tab = |key: &str, v: Value| {
        c.execute(
            "INSERT OR REPLACE INTO profile_state_document_parts VALUES('workspaceSession',?,?)",
            [json!([key, "w"]).to_string(), v.to_string()],
        )
        .unwrap();
    };
    let selected = || orca::read_orca_focus(&p).unwrap().orca_id.unwrap();
    tab("activeGroupIdByWorktree", json!("missing"));
    tab("activeTabIdByWorktree", json!("agent"));
    assert_eq!(selected(), "root");
    tab("activeTabIdByWorktree", Value::Null);
    assert_eq!(selected(), "wrong");
    tab("tabGroups", json!([{"activeTabId":"agent"}]));
    assert_eq!(selected(), "root");
    let page = serde_json::to_value(SessionStatsPage::default()).unwrap();
    let decoded: SessionStatsPage = serde_json::from_value(page).unwrap();
    assert!(
        serde_json::to_value(decoded)
            .unwrap()
            .get("estimated_cost")
            .is_none()
    );
}
