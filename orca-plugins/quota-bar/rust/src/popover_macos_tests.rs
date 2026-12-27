use super::*;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_paths() -> (std::path::PathBuf, ProbePaths) {
    let dir = std::env::temp_dir().join(format!(
        "qb-macos-state-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut p = ProbePaths::default_from_env();
    p.runtime_dir = dir.join("runtime");
    p.cache_file = dir.join("cache/cache-v1.json");
    p.e2b_config_path = dir.join("e2b/config.json");
    p.telemetry_snapshot_file = dir.join("runtime/telemetry.json");
    (dir, p)
}

#[test]
fn t5_busy_queues_e2b_in_next_open_and_preserves_500_error_until_committed_success() {
    let (dir, paths) = temp_paths();
    fs::create_dir_all(paths.e2b_config_path.parent().unwrap()).unwrap();
    fs::write(
        &paths.e2b_config_path,
        serde_json::json!({
            "version": 2,
            "identity": {"email": "tester@example.invalid"},
            "tokens": {"access_token": "tok_ok", "refresh_token": "rt_ok"},
            "projectId": "proj_1"
        })
        .to_string(),
    )
    .unwrap();
    let cfg = crate::e2b::read_and_validate_e2b_config(&paths.e2b_config_path).unwrap();
    let mut state = State::new(paths.clone());
    state.tab = ProviderTab::E2b;
    state.view = SubView::Quota;

    // 1. Busy (simulating Models scan in flight) -> start(Job::E2b) queues in next_open and launches on finish()
    let (tx, rx) = mpsc::channel();
    state.busy = Some(rx);
    state.start(Job::E2b);
    assert_eq!(state.next_open, Some(Job::E2b));
    tx.send(Snapshot::read(&paths)).unwrap();
    assert!(state.finish());
    assert!(state.next_open.is_none());
    assert!(state.busy.is_some());
    state.busy = None;

    // 2. HTTP 500 failure sets e2b_health; reopen retains diagnostic until a valid committed snapshot succeeds
    let fail_res = E2bProbeResult {
        snapshot: E2bSnapshot {
            scope_tag: cfg.scope_tag,
            workspace_tag: 0,
            has_project: true,
            credit_state_ok: true,
            remaining_usd: None,
            ledger_balance_usd: None,
            total_granted_usd: None,
            month_to_date_usd: 0.0,
            today_utc_used_usd: 0.0,
            lifetime_used_usd: 0.0,
            lifetime_vcpu_usd: 0.0,
            lifetime_ram_usd: 0.0,
            lifetime_vcpu_secs: 0.0,
            lifetime_ram_gib_secs: 0.0,
            today_sandboxes: 0,
            month_sandboxes: 0,
            lifetime_sandboxes: 0,
            running_sandboxes: None,
            paused_sandboxes: None,
            nearest_expires_at_ms: None,
            daily_30d: vec![],
            invoices: vec![],
            updated_at_ms: 1_766_200_000_000,
            stale: false,
            diag: Some(ProbeErrorCode::HttpStatusFailure),
        },
        expected_epoch: 0,
        should_persist: false,
        skipped_asleep: false,
    };
    state.snapshot.apply_e2b_probe_result(&paths, &fail_res);
    assert_eq!(
        state.snapshot.e2b_health,
        Some((
            cfg.scope_tag,
            false,
            ProbeErrorCode::HttpStatusFailure,
            fail_res.snapshot.updated_at_ms
        ))
    );
    // Simulate hide + reopen (clears transient message, keeps e2b_health)
    state.snapshot.message = "";
    let reopened = state.build_popover_state(1_766_200_000_000);
    assert_eq!(reopened.e2b["diag"], "http_error");
    assert!(!reopened.message.is_empty());

    let ok_res = E2bProbeResult {
        snapshot: E2bSnapshot {
            workspace_tag: 99,
            remaining_usd: Some(99.49),
            ledger_balance_usd: Some(99.93),
            total_granted_usd: Some(100.0),
            diag: None,
            ..fail_res.snapshot.clone()
        },
        expected_epoch: 0,
        should_persist: true,
        skipped_asleep: false,
    };

    // 2b. Closure runs (committed == true) but final save_cache rename fails (EISDIR on cache_file) -> MUST keep e2b_health!
    fs::create_dir_all(&paths.cache_file).unwrap();
    state.snapshot.apply_e2b_probe_result(&paths, &ok_res);
    fs::remove_dir(&paths.cache_file).unwrap();
    assert!(
        state.snapshot.e2b_health.is_some(),
        "save_cache rename failure must NOT clear e2b_health"
    );
    let after_save_fail = state.build_popover_state(1_766_200_000_000);
    assert_eq!(after_save_fail.e2b["diag"], "http_error");

    // 2c. Old expected_epoch rejected when disk epoch moved to 2 -> MUST keep e2b_health!
    update_cache_locked(&paths.cache_file, |c| {
        c.e2b_switch_epoch = 2;
        c.e2b_scope_tag = cfg.scope_tag;
        c.e2b_workspace_tag = Some(99);
        c.e2b = None;
    })
    .unwrap();
    state.snapshot.apply_e2b_probe_result(&paths, &ok_res);
    assert!(
        state.snapshot.e2b_health.is_some(),
        "stale expected_epoch reject must NOT clear e2b_health"
    );

    // 2d. Background commit at epoch 2 with newer timestamp + reload_cache -> MUST clear e2b_health!
    let bg_res = E2bProbeResult {
        snapshot: E2bSnapshot {
            updated_at_ms: fail_res.snapshot.updated_at_ms + 5_000,
            ..ok_res.snapshot.clone()
        },
        expected_epoch: 2,
        should_persist: true,
        skipped_asleep: false,
    };
    update_cache_locked(&paths.cache_file, |c| {
        assert!(commit_e2b_snapshot(c, &paths, &bg_res));
    })
    .unwrap();
    state.snapshot.reload_cache(&paths);
    assert!(
        state.snapshot.e2b_health.is_none(),
        "background recovery on disk must clear e2b_health on reload_cache"
    );
    let recovered = state.build_popover_state(1_766_200_010_000);
    assert!(recovered.e2b["diag"].is_null());
    assert!(recovered.message.is_empty());

    // 3. Login dispatch allows same-tab E2B and blocks cross-tab
    assert_eq!(
        dispatch_login_job(ProviderTab::E2b, ProviderTab::E2b),
        Some(Job::Login(ProviderTab::E2b))
    );
    assert_eq!(
        dispatch_login_job(ProviderTab::Codex, ProviderTab::E2b),
        None
    );

    // 4. CHX-189: Show(E2b) directly starts Job::E2b; Hide and SuppressSameItemReopen do not trigger requests
    assert_eq!(
        job_for_toggle_decision(ToggleDecision::Show(ProviderTab::E2b)),
        Some(Job::E2b)
    );
    assert_eq!(job_for_toggle_decision(ToggleDecision::Hide), None);
    assert_eq!(
        job_for_toggle_decision(ToggleDecision::SuppressSameItemReopen),
        None
    );

    let _ = fs::remove_dir_all(&dir);
}

fn isolated_telemetry_paths() -> (std::path::PathBuf, ProbePaths) {
    let dir = std::env::temp_dir().join(format!(
        "qb-macos-chx192-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let runtime = dir.join("runtime");
    let orca = dir.join("orca");
    let p = ProbePaths {
        runtime_dir: runtime.clone(),
        cache_file: runtime.join("cache-v1.json"),
        telemetry_snapshot_file: runtime.join("telemetry-snapshot-v1.json"),
        telemetry_cursors_file: runtime.join("telemetry-cursors-v1.json"),
        telemetry_archive_file: runtime.join("telemetry-archive-v1.json"),
        orca_profile_db: orca.join("profiles/local-default/profile-state.db"),
        orca_session_db: orca.join("agent-session-domain.db"),
        orca_orchestration_db: orca.join("orchestration.db"),
        orca_agy_sessions_dir: orca.join("agy-sessions"),
        agy_cli_dir: dir.join("agy"),
        agy_quota_snapshot: dir.join("agy/cache/quota_snapshot.json"),
        orca_usage_readings: orca.join("orca-usage-readings.json"),
        codex_session_dirs: vec![dir.join("codex/sessions")],
        codex_auth_files: vec![],
        kiro_sessions_dir: dir.join("kiro/sessions"),
        kiro_db_path: dir.join("kiro-cli/data.sqlite3"),
        opencode_db_path: dir.join("opencode/opencode.db"),
        opencode_config_path: dir.join("opencode/opencode.json"),
        e2b_config_path: dir.join("e2b/config.json"),
        orca_bin: None,
    };
    (dir, p)
}

fn write_kiro_fixture_lines(kiro_sessions_dir: &std::path::Path, session_id: &str, now_ms: i64) {
    use std::io::Write;
    let file = kiro_sessions_dir
        .join("ws")
        .join(session_id)
        .join("messages.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .unwrap();
    for (delta, payload) in [
        (
            -9_000,
            serde_json::json!({ "type": "turn_start", "turnId": "turn-pop" }),
        ),
        (
            -8_000,
            serde_json::json!({ "type": "assistant", "operationType": "Say", "content": "a".repeat(385) }),
        ),
        (
            -4_500,
            serde_json::json!({ "type": "session_metadata", "key": "creditSplit", "value": { "main": 1, "delegated": 0, "auxiliary": 0 } }),
        ),
        (
            -4_200,
            serde_json::json!({ "type": "session_metadata", "key": "contextUsage", "value": { "usagePercentage": 10.0 } }),
        ),
        (
            -4_000,
            serde_json::json!({ "type": "usage_summary", "elapsedTime": 5000, "contextBreakdown": { "window": { "sizeTokens": 200000 } } }),
        ),
        (-3_500, serde_json::json!({ "type": "turn_end" })),
    ] {
        writeln!(
            f,
            "{}",
            serde_json::json!({ "timestamp": now_ms + delta, "payload": payload })
        )
        .unwrap();
    }
}

fn seed_focused_kiro(p: &ProbePaths, orca_id: &str, rev: u64, native_id: &str) {
    fs::create_dir_all(p.orca_profile_db.parent().unwrap()).unwrap();
    let c = rusqlite::Connection::open(&p.orca_profile_db).unwrap();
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
        (
            serde_json::json!(["activeWorktreeId"]),
            serde_json::json!("w"),
        ),
        (
            serde_json::json!(["activeTabIdByWorktree", "w"]),
            serde_json::json!("tab"),
        ),
        (
            serde_json::json!(["unifiedTabs", "w"]),
            serde_json::json!([{"id":"tab","contentType":"agent-session","entityId":orca_id,"label":"kiro-tab"}]),
        ),
    ] {
        c.execute(
            "INSERT OR REPLACE INTO profile_state_document_parts VALUES('workspaceSession',?,?)",
            [k.to_string(), v.to_string()],
        )
        .unwrap();
    }
    fs::create_dir_all(p.orca_session_db.parent().unwrap()).unwrap();
    let c = rusqlite::Connection::open(&p.orca_session_db).unwrap();
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_session_records(session_id TEXT PRIMARY KEY,record_json TEXT, adopted_native_id TEXT);
        CREATE INDEX IF NOT EXISTS native_id ON agent_session_records(adopted_native_id);",
    )
    .unwrap();
    c.execute(
        "INSERT OR REPLACE INTO agent_session_records VALUES(?,?,?)",
        [
            orca_id,
            &serde_json::json!({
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
fn chx192_popover_telemetry_respects_enable_kiro_for_opencode_and_focused_session() {
    let (dir, paths) = isolated_telemetry_paths();
    let now = SystemClock.now_epoch_ms();
    let sid = "sess_abcdef01-2345-6789-abcd-ef0123456789";
    seed_focused_kiro(&paths, "orca-kiro-pop", 1, sid);
    write_kiro_fixture_lines(&paths.kiro_sessions_dir, sid, now);

    // State::new defaults enable_kiro = false as defense-in-depth
    let state = State::new(paths.clone());
    assert!(!state.cfg.enable_kiro);

    // 1. Job::Telemetry(false) (OpenCode click) & Job::Telemetry(true) (Session click) with enable_kiro = false -> 0 Kiro events & 0 cursors
    let mut snap = Snapshot::read(&paths);
    let dormant_cfg = CollectConfig {
        enable_kiro: false,
        ..CollectConfig::default()
    };
    snap.update(&paths, dormant_cfg.clone(), Job::Telemetry(false));
    snap.update(&paths, dormant_cfg, Job::Telemetry(true));

    let archive_off: serde_json::Value =
        serde_json::from_slice(&fs::read(&paths.telemetry_archive_file).unwrap()).unwrap();
    let cursors_off: serde_json::Value =
        serde_json::from_slice(&fs::read(&paths.telemetry_cursors_file).unwrap()).unwrap();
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

    // 2. When enable_kiro = true, Job::Telemetry(true) scans and records Kiro event & cursor
    let active_cfg = CollectConfig {
        enable_kiro: true,
        ..CollectConfig::default()
    };
    snap.update(&paths, active_cfg, Job::Telemetry(true));
    let archive_on: serde_json::Value =
        serde_json::from_slice(&fs::read(&paths.telemetry_archive_file).unwrap()).unwrap();
    let cursors_on: serde_json::Value =
        serde_json::from_slice(&fs::read(&paths.telemetry_cursors_file).unwrap()).unwrap();
    assert_eq!(
        archive_on["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["provider"] == "kiro")
            .count(),
        1
    );
    assert_eq!(cursors_on["files"].as_object().unwrap().len(), 1);

    let _ = fs::remove_dir_all(&dir);
}
