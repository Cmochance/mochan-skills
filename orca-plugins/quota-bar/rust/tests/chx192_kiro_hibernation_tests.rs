use quota_bar_probe::{
    cache::{PersistedCacheV1, PersistedKiroCacheV1, save_cache},
    http_curl::{Clock, SystemClock},
    model::{KiroAccountingMode, ProbePaths, ProviderTab},
    orca_accounts::{Accounts, Row},
    telemetry_cache,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

struct TempHome(PathBuf);

impl TempHome {
    fn new(tag: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "qb-chx192-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn paths(&self) -> ProbePaths {
        let root = &self.0;
        let runtime_dir = if cfg!(target_os = "macos") {
            root.join("Library/Application Support/orca/plugins-data/quota-bar")
        } else {
            root.join(".cache/orca-quota-bar")
        };
        let orca_base = if cfg!(target_os = "macos") {
            root.join("Library/Application Support/orca")
        } else {
            root.join(".local/share/orca")
        };
        let kiro_data_dir = if cfg!(target_os = "macos") {
            root.join("Library/Application Support/kiro-cli")
        } else {
            root.join(".local/share/kiro-cli")
        };
        ProbePaths {
            telemetry_snapshot_file: runtime_dir.join("telemetry-snapshot-v1.json"),
            telemetry_cursors_file: runtime_dir.join("telemetry-cursors-v1.json"),
            telemetry_archive_file: runtime_dir.join("telemetry-archive-v1.json"),
            orca_profile_db: orca_base.join("profiles/local-default/profile-state.db"),
            orca_session_db: orca_base.join("agent-session-domain.db"),
            orca_orchestration_db: orca_base.join("orchestration.db"),
            orca_agy_sessions_dir: orca_base.join("agy-sessions"),
            agy_cli_dir: root.join(".gemini/antigravity-cli"),
            kiro_sessions_dir: root.join(".kiro/sessions"),
            runtime_dir: runtime_dir.clone(),
            orca_bin: None,
            cache_file: runtime_dir.join("cache-v1.json"),
            agy_quota_snapshot: root.join(".gemini/antigravity-cli/cache/quota_snapshot.json"),
            orca_usage_readings: orca_base.join("orca-usage-readings.json"),
            codex_session_dirs: vec![root.join(".codex/sessions")],
            codex_auth_files: vec![],
            kiro_db_path: kiro_data_dir.join("data.sqlite3"),
            opencode_db_path: root.join(".local/share/opencode/opencode.db"),
            opencode_config_path: root.join(".config/opencode/opencode.json"),
            e2b_config_path: root.join(".e2b/config.json"),
        }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_jsonl_line(path: &Path, v: Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    writeln!(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap(),
        "{v}"
    )
    .unwrap();
}

fn write_valid_kiro_session_fixture(kiro_sessions_dir: &Path, session_id: &str, now_ms: i64) {
    let file = kiro_sessions_dir
        .join("ws")
        .join(session_id)
        .join("messages.jsonl");
    let send = |delta: i64, payload: Value| {
        write_jsonl_line(
            &file,
            json!({ "timestamp": now_ms + delta, "payload": payload }),
        )
    };
    send(
        -9_000,
        json!({ "type": "turn_start", "turnId": "turn-chx192" }),
    );
    send(
        -8_000,
        json!({ "type": "assistant", "operationType": "Say", "content": "a".repeat(385) }),
    );
    send(
        -7_500,
        json!({
            "type": "assistant",
            "operationType": "Reasoning",
            "content": "...",
            "reasoningSignature": "A".repeat(1448)
        }),
    );
    send(
        -7_000,
        json!({ "type": "tool_call", "toolCallId": "tool-1", "args": {} }),
    );
    send(
        -5_000,
        json!({ "type": "tool_result", "toolCallId": "tool-1", "content": "ok" }),
    );
    send(
        -4_500,
        json!({
            "type": "session_metadata",
            "key": "creditSplit",
            "value": { "main": 1, "delegated": 1, "auxiliary": 0.5 }
        }),
    );
    send(
        -4_200,
        json!({
            "type": "session_metadata",
            "key": "contextUsage",
            "value": { "usagePercentage": 10.0 }
        }),
    );
    send(
        -4_000,
        json!({
            "type": "usage_summary",
            "elapsedTime": 5000,
            "contextBreakdown": { "window": { "sizeTokens": 200000 } }
        }),
    );
    send(-3_500, json!({ "type": "turn_end" }));
}

fn seed_focused_kiro_session(p: &ProbePaths, orca_id: &str, rev: u64, native_id: &str) {
    fs::create_dir_all(p.orca_profile_db.parent().unwrap()).unwrap();
    let c = Connection::open(&p.orca_profile_db).unwrap();
    c.execute_batch(
        "PRAGMA journal_mode=WAL;
        CREATE TABLE IF NOT EXISTS profile_state_document_parts(domain TEXT,part_key TEXT,payload TEXT,PRIMARY KEY(domain,part_key));
        CREATE TABLE IF NOT EXISTS profile_state_document_parts_meta(domain TEXT PRIMARY KEY,revision INTEGER);",
    )
    .unwrap();
    c.execute(
        "INSERT OR REPLACE INTO profile_state_document_parts_meta VALUES('workspaceSession',?)",
        [rev],
    )
    .unwrap();
    for (k, v) in [
        (json!(["activeWorktreeId"]), json!("w")),
        (json!(["activeTabIdByWorktree", "w"]), json!("tab")),
        (
            json!(["unifiedTabs", "w"]),
            json!([{"id":"tab","contentType":"agent-session","entityId":orca_id,"label":"kiro-tab"}]),
        ),
    ] {
        c.execute(
            "INSERT OR REPLACE INTO profile_state_document_parts VALUES('workspaceSession',?,?)",
            [k.to_string(), v.to_string()],
        )
        .unwrap();
    }
    fs::create_dir_all(p.orca_session_db.parent().unwrap()).unwrap();
    let c = Connection::open(&p.orca_session_db).unwrap();
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_session_records(session_id TEXT PRIMARY KEY,record_json TEXT, adopted_native_id TEXT);
        CREATE INDEX IF NOT EXISTS native_id ON agent_session_records(adopted_native_id);",
    )
    .unwrap();
    c.execute(
        "INSERT OR REPLACE INTO agent_session_records VALUES(?,?,?)",
        [
            orca_id,
            &json!({
                "provider": "kiro",
                "conversationName": "test",
                "conversationNameSource": "prompt",
                "launchedAccount": { "accountId": "test-A", "email": "hidden@example.invalid" }
            })
            .to_string(),
            native_id,
        ],
    )
    .unwrap();
}

#[test]
fn cli_collect_cached_only_defaults_kiro_hidden_and_honors_explicit_enable() {
    let tmp = TempHome::new("collect-default");
    let p = tmp.paths();
    let now = SystemClock.now_epoch_ms();
    let cache = PersistedCacheV1 {
        kiro: Some(PersistedKiroCacheV1 {
            updated_at_ms: now,
            resets_at_ms: Some(now + 86_400_000),
            mode: KiroAccountingMode::PlanPrimary,
            plan_used: 30.0,
            plan_limit: 100.0,
            bonus_used: 0.0,
            bonus_limit: 0.0,
            trial_used: 0.0,
            trial_limit: 0.0,
            addon_used: 0.0,
            addon_limit: 0.0,
            combined_total_known: true,
        }),
        ..Default::default()
    };
    save_cache(&p.cache_file, &cache).unwrap();

    let default_out = Command::new(env!("CARGO_BIN_EXE_quota-bar-probe"))
        .env_clear()
        .env("HOME", &tmp.0)
        .args(["collect", "--cached-only"])
        .output()
        .unwrap();
    assert!(default_out.status.success());
    let default_json: Value = serde_json::from_slice(&default_out.stdout).unwrap();
    assert_eq!(default_json["items"]["kiro"]["visible"], false);

    let enabled_out = Command::new(env!("CARGO_BIN_EXE_quota-bar-probe"))
        .env_clear()
        .env("HOME", &tmp.0)
        .args(["collect", "--cached-only", "--enable-kiro", "true"])
        .output()
        .unwrap();
    assert!(enabled_out.status.success());
    let enabled_json: Value = serde_json::from_slice(&enabled_out.stdout).unwrap();
    assert_eq!(enabled_json["items"]["kiro"]["visible"], true);
}

#[test]
fn cli_refresh_session_skips_focused_kiro_by_default_and_scans_when_explicitly_enabled() {
    let tmp = TempHome::new("refresh-session");
    let p = tmp.paths();
    let now = SystemClock.now_epoch_ms();
    let sid = "sess_01234567-89ab-cdef-1234-0123456789ab";
    seed_focused_kiro_session(&p, "orca-kiro-1", 1, sid);
    write_valid_kiro_session_fixture(&p.kiro_sessions_dir, sid, now);

    // 1. Default `refresh-session` (no --enable-kiro) -> zero Kiro events & zero file cursors
    let default_out = Command::new(env!("CARGO_BIN_EXE_quota-bar-probe"))
        .env_clear()
        .env("HOME", &tmp.0)
        .args(["refresh-session"])
        .output()
        .unwrap();
    assert!(default_out.status.success());

    let archive_after_default: Value =
        serde_json::from_slice(&fs::read(&p.telemetry_archive_file).unwrap()).unwrap();
    let cursors_after_default: Value =
        serde_json::from_slice(&fs::read(&p.telemetry_cursors_file).unwrap()).unwrap();
    assert_eq!(
        archive_after_default["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["provider"] == "kiro")
            .count(),
        0
    );
    assert_eq!(cursors_after_default["files"].as_object().unwrap().len(), 0);

    // 2. Explicit `--enable-kiro true` -> scans Kiro session and records event + cursor
    let enabled_out = Command::new(env!("CARGO_BIN_EXE_quota-bar-probe"))
        .env_clear()
        .env("HOME", &tmp.0)
        .args(["refresh-session", "--enable-kiro", "true"])
        .output()
        .unwrap();
    assert!(enabled_out.status.success());

    let archive_after_enabled: Value =
        serde_json::from_slice(&fs::read(&p.telemetry_archive_file).unwrap()).unwrap();
    let cursors_after_enabled: Value =
        serde_json::from_slice(&fs::read(&p.telemetry_cursors_file).unwrap()).unwrap();
    assert_eq!(
        archive_after_enabled["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["provider"] == "kiro")
            .count(),
        1
    );
    assert_eq!(cursors_after_enabled["files"].as_object().unwrap().len(), 1);
}

#[test]
fn cli_doctor_json_reports_kiro_dormant_without_touching_existing_kiro_files() {
    let tmp = TempHome::new("doctor");
    let p = tmp.paths();
    fs::create_dir_all(p.kiro_db_path.parent().unwrap()).unwrap();
    fs::write(&p.kiro_db_path, b"not-even-sqlite-must-not-be-read").unwrap();
    fs::create_dir_all(&p.kiro_sessions_dir).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_quota-bar-probe"))
        .env_clear()
        .env("HOME", &tmp.0)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["kiro_dormant"], true);
    assert_eq!(report["kiro_sessions_dir"], false);
    assert_eq!(report["kiro_db_readable"], false);
    assert_eq!(report["kiro_token_valid"], false);

    // Also verify human-readable text output prints dormant status instead of broken credentials
    let text_out = Command::new(env!("CARGO_BIN_EXE_quota-bar-probe"))
        .env_clear()
        .env("HOME", &tmp.0)
        .args(["doctor"])
        .output()
        .unwrap();
    assert!(text_out.status.success());
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        text.contains("kiro status            : dormant (not checked; disabled in mochan-bar)")
    );
    assert!(!text.contains("kiro sqlite readable"));
    assert!(!text.contains("kiro token valid"));
}

#[test]
fn telemetry_refresh_with_kiro_skips_kiro_when_disabled_and_scans_when_enabled() {
    let tmp = TempHome::new("refresh-with-kiro");
    let p = tmp.paths();
    let now = SystemClock.now_epoch_ms();
    let sid = "sess_11111111-2222-3333-4444-555555555555";
    write_valid_kiro_session_fixture(&p.kiro_sessions_dir, sid, now);

    // Also provide an Accounts row with a managed Kiro home directory containing a second Kiro session
    let managed_kiro_home = tmp.0.join("managed-kiro-home");
    let managed_sid = "sess_66666666-7777-8888-9999-aaaaaaaaaaaa";
    write_valid_kiro_session_fixture(&managed_kiro_home, managed_sid, now);
    let accounts = Accounts {
        rows: vec![Row {
            id: "kiro-acct-1".into(),
            provider: ProviderTab::Kiro,
            active: true,
            label: "kiro".into(),
            global_matches: false,
            home: Some(managed_kiro_home),
            ag: None,
            codex: None,
        }],
        selection: vec![],
    };

    let deadline = Instant::now() + Duration::from_secs(5);
    assert!(
        telemetry_cache::refresh_with_kiro(&p, Some(&accounts), false, false, now, deadline)
            .is_some()
    );

    let archive_off: Value =
        serde_json::from_slice(&fs::read(&p.telemetry_archive_file).unwrap()).unwrap();
    let cursors_off: Value =
        serde_json::from_slice(&fs::read(&p.telemetry_cursors_file).unwrap()).unwrap();
    assert_eq!(
        archive_off["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["provider"] == "kiro")
            .count(),
        0
    );
    assert_eq!(cursors_off["files"].as_object().unwrap().len(), 0);

    let deadline2 = Instant::now() + Duration::from_secs(5);
    assert!(
        telemetry_cache::refresh_with_kiro(&p, Some(&accounts), false, true, now, deadline2)
            .is_some()
    );

    let archive_on: Value =
        serde_json::from_slice(&fs::read(&p.telemetry_archive_file).unwrap()).unwrap();
    let cursors_on: Value =
        serde_json::from_slice(&fs::read(&p.telemetry_cursors_file).unwrap()).unwrap();
    assert_eq!(
        archive_on["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["provider"] == "kiro")
            .count(),
        2
    );
    assert_eq!(cursors_on["files"].as_object().unwrap().len(), 2);
}
