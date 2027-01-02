mod common;

use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::json;
use session_archive::cloud_drive::LocalArchiveStore;
use session_archive::crypto_pack::{init_passphrase, load_passphrase};
use session_archive::fs_guard::ExclusiveLock;
use session_archive::index_sqlite::SqliteFtsBackend;
use session_archive::model::{
    ProcessChecker, SearchBackend, SourceKind, TRUST_LABEL, UsageStatus, orca_session_dir_hash,
};
use session_archive::pipeline::{
    RestoreOptions, SyncOptions, run_restore_with_deps, run_sync_with_deps,
};
use session_archive::prune::{PruneOptions, RealProcessChecker, run_prune_with_deps};

fn create_orca_db(db_path: &Path, raw_id: &str, updated_ms: i64, claim_status: &str) -> Connection {
    if let Some(p) = db_path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_session_records (
            session_id TEXT PRIMARY KEY,
            record_json TEXT NOT NULL,
            adopted_native_id TEXT GENERATED ALWAYS AS (NULL) VIRTUAL
        );
        CREATE TABLE IF NOT EXISTS agent_session_tabs (
            tab_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            position INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS agent_session_background (
            session_id TEXT PRIMARY KEY
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS journal_items (
            session_id TEXT NOT NULL,
            epoch TEXT NOT NULL,
            item_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            sequence INTEGER NOT NULL,
            kind TEXT,
            message_role TEXT,
            payload_json TEXT NOT NULL,
            output_blob BLOB,
            PRIMARY KEY(session_id, epoch, item_id)
        );",
    )
    .unwrap();
    let rec = json!({
        "provider": "antigravity",
        "createdAt": updated_ms,
        "updatedAt": updated_ms,
        "conversationName": "Cold Orca Session",
        "lease": { "claimStatus": claim_status },
        "location": { "workspaceId": "local::/tmp/repo" }
    });
    conn.execute(
        "INSERT OR REPLACE INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
        rusqlite::params![raw_id, rec.to_string()],
    )
    .unwrap();
    conn
}

#[test]
fn real_lsof_process_checker_allows_idle_dir_and_blocks_held_readonly_fd() {
    let td = common::TempTestDir::new("lsof-real");
    let target = td.path.join("session-target-dir");
    fs::create_dir_all(&target).unwrap();
    let file_path = target.join("data.txt");
    fs::write(&file_path, "hello world").unwrap();

    let checker = RealProcessChecker;
    let has_lsof = cfg!(target_os = "macos")
        || Command::new("lsof")
            .arg("-v")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
    if !has_lsof {
        // Minimal Linux container without `lsof`: verify fail-closed `Unknown` contract!
        let missing = checker.check_paths_in_use(&target, &[], &[]);
        assert!(
            matches!(missing, UsageStatus::Unknown(ref msg) if msg.contains("lsof")),
            "missing lsof must fail-closed as Unknown, got {missing:?}"
        );
        return;
    }

    // Idle directory MUST return UsageStatus::Free (proving no broken `-- +D`)
    let idle = checker.check_paths_in_use(&target, &[], &[]);
    assert_eq!(
        idle,
        UsageStatus::Free,
        "idle dir must be Free, got {idle:?}"
    );

    // Spawn a child process holding a read-only fd inside `target` (bounded <= 5s)
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg("exec 3<\"$1\"; echo READY; sleep 4")
        .arg("sh")
        .arg(&file_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn holder");

    // Wait up to 3s for child to print READY so fd 3 is guaranteed open
    let mut stdout = child.stdout.take().unwrap();
    let start = Instant::now();
    let mut buf = [0u8; 6];
    let mut ready = false;
    while start.elapsed() < Duration::from_secs(3) {
        if std::io::Read::read(&mut stdout, &mut buf).unwrap_or(0) > 0 {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ready, "holder child did not become ready in time");

    let held = checker.check_paths_in_use(&target, &[], &[]);
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        matches!(held, UsageStatus::InUse(_)),
        "held readonly fd must be detected as InUse, got {held:?}"
    );
}

#[test]
fn prune_enforces_cloud_verification_source_drift_usage_unknown_and_source_fences() {
    let td = common::TempTestDir::new("prune-matrix");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let mut cloud = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let old_secs = old_ms / 1000;

    let raw_id = "orca-prune-1";
    let conn = create_orca_db(&cfg.orca_db_path().unwrap(), raw_id, old_ms, "released");
    let hash = orca_session_dir_hash(raw_id);
    let sess_dir = cfg.orca_agy_sessions_dir_path().unwrap().join(&hash);
    let brain_dir = sess_dir.join("brain/c1");
    fs::create_dir_all(&brain_dir).unwrap();
    fs::create_dir_all(sess_dir.join("conversations")).unwrap();
    fs::write(brain_dir.join("log.md"), "cold session").unwrap();
    {
        let c = Connection::open(sess_dir.join("conversations/a.db")).unwrap();
        c.execute_batch("CREATE TABLE t(x INT);").unwrap();
    }
    fs::write(sess_dir.join("conversations/a.db-shm"), "volatile-shm").unwrap();
    for p in [
        brain_dir.join("log.md"),
        sess_dir.join("conversations/a.db"),
        sess_dir.join("conversations/a.db-shm"),
    ] {
        common::set_file_mtime_epoch_secs(&p, old_secs);
    }

    // 1. Offline `--no-cloud` writes ONLY to local_archive_dir and is REFUSED by prune (non_cloud_store)
    let local_store = LocalArchiveStore::new(cfg.local_archive_dir_path().unwrap());
    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: true,
            no_evict: true,
            upload_timeout_secs: None,
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &local_store,
        &cred,
    )
    .expect("offline sync");
    assert_eq!(fs::read_dir(&cloud.root).unwrap().count(), 0);
    let p_local = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_local.pruned, 0);
    assert_eq!(
        p_local.items[0].skip_reason.as_deref(),
        Some("non_cloud_store")
    );
    assert!(sess_dir.exists());

    // 2. Now sync to cloud store -> Full
    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
    )
    .expect("cloud sync");

    // 3. Dry-run does NOT delete and includes Orca continuity warning
    let p_dry = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: false,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert!(p_dry.dry_run);
    assert_eq!(p_dry.eligible, 1);
    assert_eq!(p_dry.pruned, 0);
    assert!(
        p_dry.items[0]
            .continuity_note
            .contains("conversations/*.db")
    );
    assert!(sess_dir.exists());

    // 4. Passphrase rotation rejected at Gate 1 (`store_or_key_mismatch`)
    let pp2_path = td.path.join("cfg/passphrase2.local.txt");
    init_passphrase(&pp2_path, Some("rotated-pass-2"), false).unwrap();
    let cred2 = load_passphrase(&pp2_path).unwrap();
    let p_key = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred2,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_key.pruned, 0);
    assert_eq!(
        p_key.items[0].skip_reason.as_deref(),
        Some("store_or_key_mismatch")
    );

    // 5. Remote ciphertext corruption rejected at Gate 2 (`remote_verify_failed`)
    cloud.corrupt_on_fetch = true;
    let p_corrupt = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_corrupt.pruned, 0);
    assert_eq!(
        p_corrupt.items[0].skip_reason.as_deref(),
        Some("remote_verify_failed")
    );
    cloud.corrupt_on_fetch = false;

    // 6. New file in excluded root area (even with backdated old mtime!) -> `source_modified_since_sync`
    let extra_excluded = sess_dir.join("conversations/new-unseen.db");
    fs::write(&extra_excluded, "new-data").unwrap();
    common::set_file_mtime_epoch_secs(&extra_excluded, old_secs);
    let p_drift = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_drift.pruned, 0);
    assert_eq!(
        p_drift.items[0].skip_reason.as_deref(),
        Some("source_modified_since_sync")
    );
    fs::remove_file(&extra_excluded).unwrap();

    // 7. Recent write within 60s -> `recent_write_within_60s`
    common::set_file_mtime_epoch_secs(&brain_dir.join("log.md"), (now_ms / 1000) - 10);
    let p_recent_w = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_recent_w.pruned, 0);
    assert_eq!(
        p_recent_w.items[0].skip_reason.as_deref(),
        Some("recent_write_within_60s")
    );
    common::set_file_mtime_epoch_secs(&brain_dir.join("log.md"), old_secs);

    // 8. Re-entering agent_session_tabs -> `active_tab_or_lease`
    conn.execute(
        "INSERT INTO agent_session_tabs(tab_id, session_id, position) VALUES ('t1', ?1, 0)",
        rusqlite::params![raw_id],
    )
    .unwrap();
    let p_tab = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_tab.pruned, 0);
    assert_eq!(
        p_tab.items[0].skip_reason.as_deref(),
        Some("active_tab_or_lease")
    );
    conn.execute("DELETE FROM agent_session_tabs", []).unwrap();

    // 9. ProcessChecker InUse & Unknown both refuse
    for (st, expected_reason) in [
        (UsageStatus::InUse("pid 99".into()), "path_in_use"),
        (
            UsageStatus::Unknown("lsof err".into()),
            "usage_check_unknown",
        ),
    ] {
        let p_u = run_prune_with_deps(
            &cfg,
            &PruneOptions {
                older_than_days: Some(14),
                source_filter: Some(SourceKind::Orca),
                allow_recent: false,
                apply: true,
                now_ms,
            },
            &mut backend,
            &cloud,
            &cred,
            &common::StaticProcessChecker(st),
        )
        .unwrap();
        assert_eq!(p_u.pruned, 0);
        assert_eq!(p_u.items[0].skip_reason.as_deref(), Some(expected_reason));
    }

    // 10. All 6 gates pass -> deletes target dir, keeps agent-session-domain.db untouched
    let p_ok = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_ok.pruned, 1);
    assert!(!sess_dir.exists());
    assert!(cfg.orca_db_path().unwrap().exists());

    // 11. agy-cli refuses `--allow-recent` when younger than 1 day, and refuses `prune --source codex` (exit 2)
    let agy_uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let agy_conv = cfg.agy_cli_dir_path().unwrap().join("brain").join(agy_uuid);
    fs::create_dir_all(agy_conv.join(".system_generated/logs")).unwrap();
    let recent_ms = now_ms - 3_600_000; // 1 hour ago
    fs::write(
        agy_conv.join(".system_generated/logs/transcript_full.jsonl"),
        format!("{{\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":{recent_ms},\"content\":\"ok\"}}\n"),
    )
    .unwrap();
    common::set_file_mtime_epoch_secs(
        &agy_conv.join(".system_generated/logs/transcript_full.jsonl"),
        recent_ms / 1000,
    );
    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
    )
    .unwrap();
    let p_agy = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(1),
            source_filter: Some(SourceKind::AgyCli),
            allow_recent: true, // MUST NOT bypass agy-cli cooldown!
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_agy.pruned, 0);
    assert_eq!(p_agy.items[0].skip_reason.as_deref(), Some("too_recent"));
    assert!(p_agy.items[0].continuity_note.contains("conversations/"));
    assert!(agy_conv.exists());

    // Symlink inside agy-cli brain dir -> refused
    let _ = symlink(td.path.join("cfg"), agy_conv.join("evil-link"));

    // CLI `prune --source codex` -> exit code 2
    let cfg_path = td.path.join("config.json");
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    let err_codex = session_archive::cli::run_cli(&[
        "prune".to_string(),
        "--config".to_string(),
        cfg_path.to_string_lossy().into_owned(),
        "--source".to_string(),
        "codex".to_string(),
    ])
    .unwrap_err();
    assert_eq!(err_codex.exit_code(), 2);
}

#[test]
fn concurrent_flock_exits_3_and_invalid_config_exits_2() {
    let td = common::TempTestDir::new("flock-and-cfg");
    let mut cfg = common::make_test_config(&td.path, "local");
    let _cred = common::setup_passphrase(&cfg);
    let cfg_path = td.path.join("valid-cfg.json");
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    // Hold archive.lock -> concurrent sync exits 3
    let lock_path = cfg.lock_file_path().unwrap();
    let _guard = ExclusiveLock::try_acquire(&lock_path).expect("acquire lock");
    let err = session_archive::cli::run_cli(&[
        "sync".to_string(),
        "--config".to_string(),
        cfg_path.to_string_lossy().into_owned(),
        "--no-cloud".to_string(),
    ])
    .unwrap_err();
    assert_eq!(err.exit_code(), 3);
    drop(_guard);

    // Dot-prefixed archive_dir -> exit 2
    cfg.archive_store.archive_dir = td
        .path
        .join("cloud/.hidden-archives")
        .to_string_lossy()
        .into_owned();
    let bad_cfg_path = td.path.join("bad-cfg.json");
    fs::write(&bad_cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    let err_dot = session_archive::cli::run_cli(&[
        "status".to_string(),
        "--config".to_string(),
        bad_cfg_path.to_string_lossy().into_owned(),
    ])
    .unwrap_err();
    assert_eq!(err_dot.exit_code(), 2);

    // Restore report carries trust: "untrusted_historical_data"
    let cfg2 = common::make_test_config(&td.path, "local");
    let cred2 = load_passphrase(&std::path::PathBuf::from(&cfg2.passphrase_file)).unwrap();
    let mut backend = SqliteFtsBackend::open(&cfg2.index_db_path().unwrap()).unwrap();
    let store = LocalArchiveStore::new(cfg2.local_archive_dir_path().unwrap());
    let agy_uuid = "99999999-8888-7777-6666-555555555555";
    let agy_conv = cfg2
        .agy_cli_dir_path()
        .unwrap()
        .join("brain")
        .join(agy_uuid);
    fs::create_dir_all(agy_conv.join(".system_generated/logs")).unwrap();
    File::create(agy_conv.join(".system_generated/logs/transcript_full.jsonl")).unwrap();
    fs::write(
        agy_conv.join(".system_generated/logs/transcript_full.jsonl"),
        "{\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":1700000000000,\"content\":\"hello\"}\n",
    )
    .unwrap();
    run_sync_with_deps(
        &cfg2,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: true,
            no_evict: true,
            upload_timeout_secs: None,
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms: 1_700_100_000_000,
        },
        &mut backend,
        &store,
        &cred2,
    )
    .unwrap();
    let rrep = run_restore_with_deps(
        &cfg2,
        &RestoreOptions {
            session_id: format!("agy-cli:{agy_uuid}"),
            passphrase_file: None,
            out_dir: None,
            no_re_evict: true,
            verify_only: true,
        },
        &backend,
        &store,
        &cred2,
    )
    .unwrap();
    assert_eq!(rrep.trust, TRUST_LABEL);
}

#[test]
fn f1a_missing_orca_tabs_table_fails_closed_as_orca_db_unavailable() {
    let td = common::TempTestDir::new("f1a-tabs");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let cloud = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let old_secs = old_ms / 1000;
    let raw_id = "orca-f1a-1";
    let conn = create_orca_db(&cfg.orca_db_path().unwrap(), raw_id, old_ms, "released");
    let hash = orca_session_dir_hash(raw_id);
    let sess_dir = cfg.orca_agy_sessions_dir_path().unwrap().join(&hash);
    fs::create_dir_all(sess_dir.join("brain/c1")).unwrap();
    fs::write(sess_dir.join("brain/c1/a.md"), "hello").unwrap();
    common::set_file_mtime_epoch_secs(&sess_dir.join("brain/c1/a.md"), old_secs);

    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
    )
    .unwrap();

    // Drop agent_session_tabs -> prune MUST fail-closed with orca_db_unavailable!
    conn.execute("DROP TABLE agent_session_tabs", []).unwrap();
    let p = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: true,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p.pruned, 0);
    assert_eq!(
        p.items[0].skip_reason.as_deref(),
        Some("orca_db_unavailable")
    );
    assert!(sess_dir.exists());
}

#[test]
fn f6_prescreen_zero_downloads_and_five_download_window_mutations() {
    use session_archive::model::{LifecycleState, SearchBackend};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let td = common::TempTestDir::new("f6-window");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let cloud = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let old_secs = old_ms / 1000;

    // Seed 3 sessions: recent (too_recent), open-tab (active), eligible old
    let conn = create_orca_db(
        &cfg.orca_db_path().unwrap(),
        "orca-eligible",
        old_ms,
        "released",
    );
    let _ = create_orca_db(
        &cfg.orca_db_path().unwrap(),
        "orca-recent",
        now_ms - 3_600_000,
        "released",
    );
    let _ = create_orca_db(
        &cfg.orca_db_path().unwrap(),
        "orca-open",
        old_ms,
        "released",
    );
    conn.execute(
        "INSERT INTO agent_session_tabs(tab_id, session_id, position) VALUES ('t-open', 'orca-open', 0)",
        [],
    )
    .unwrap();
    for (id, secs) in [
        ("orca-eligible", old_secs),
        ("orca-recent", (now_ms - 3_600_000) / 1000),
        ("orca-open", old_secs),
    ] {
        let d = cfg
            .orca_agy_sessions_dir_path()
            .unwrap()
            .join(orca_session_dir_hash(id))
            .join("brain/c1");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("a.md"), format!("body {id}")).unwrap();
        common::set_file_mtime_epoch_secs(&d.join("a.md"), secs);
    }

    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: true,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred,
    )
    .unwrap();

    // 1. Pre-screen MUST fetch ONLY `orca-eligible` (1 fetch, NOT 3)!
    // Inject mutation #1: during fetch, `orca-eligible` re-enters agent_session_tabs!
    let db_p = cfg.orca_db_path().unwrap();
    let mut cloud1 = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());
    cloud1.on_fetch = Some(Box::new(move |_| {
        let c = Connection::open(&db_p).unwrap();
        let _ = c.execute(
            "INSERT OR IGNORE INTO agent_session_tabs(tab_id, session_id, position) VALUES ('t-race', 'orca-eligible', 1)",
            [],
        );
    }));
    let rep1 = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud1,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(
        cloud1.fetch_calls.load(Ordering::SeqCst),
        1,
        "only eligible session may fetch"
    );
    assert_eq!(rep1.pruned, 0);
    assert_eq!(
        backend
            .get_record_exact("orca:orca-eligible")
            .unwrap()
            .unwrap()
            .lifecycle_state,
        LifecycleState::Archived,
        "must NOT mark prune_pending on post-fetch race"
    );
    assert_eq!(
        fs::read_dir(cfg.staging_dir_path().unwrap())
            .unwrap()
            .count(),
        0
    );
    conn.execute("DELETE FROM agent_session_tabs WHERE tab_id = 't-race'", [])
        .unwrap();

    // Mutation #2: new file appears during fetch -> source_modified_since_sync
    let sess_dir = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash("orca-eligible"));
    let extra_f = sess_dir.join("brain/c1/race.md");
    let extra_f_c = extra_f.clone();
    let mut cloud2 = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());
    cloud2.on_fetch = Some(Box::new(move |_| {
        fs::write(&extra_f_c, "race").unwrap();
        common::set_file_mtime_epoch_secs(&extra_f_c, old_secs);
    }));
    let rep2 = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud2,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(rep2.pruned, 0);
    assert!(sess_dir.exists());
    assert_eq!(
        fs::read_dir(cfg.staging_dir_path().unwrap())
            .unwrap()
            .count(),
        0
    );
    fs::remove_file(&extra_f).unwrap();

    // Mutation #3: replace directory with IDENTICAL-CONTENT new-inode directory -> path_fence_failed!
    let sess_dir_c = sess_dir.clone();
    let swap_tmp = td.path.join("swap-clone");
    let mut cloud3 = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());
    cloud3.on_fetch = Some(Box::new(move |_| {
        fs::create_dir_all(swap_tmp.join("brain/c1")).unwrap();
        fs::write(swap_tmp.join("brain/c1/a.md"), "body orca-eligible").unwrap();
        common::set_file_mtime_epoch_secs(&swap_tmp.join("brain/c1/a.md"), old_secs);
        let backup = sess_dir_c.with_extension("old");
        fs::rename(&sess_dir_c, &backup).unwrap();
        fs::rename(&swap_tmp, &sess_dir_c).unwrap();
        let _ = fs::remove_dir_all(&backup);
    }));
    let rep3 = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud3,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(rep3.pruned, 0);
    assert!(
        rep3.items
            .iter()
            .any(|i| i.session_id == "orca:orca-eligible"
                && i.skip_reason.as_deref() == Some("path_fence_failed")),
        "inode swap must fail with path_fence_failed: {:?}",
        rep3.items
    );
    assert_eq!(
        backend
            .get_record_exact("orca:orca-eligible")
            .unwrap()
            .unwrap()
            .lifecycle_state,
        LifecycleState::Archived
    );

    // Mutation #4: second remote status check returns unconfirmed after fetch -> cloud_not_confirmed!
    let cloud4 = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());
    let flag = Arc::new(AtomicBool::new(true));
    // Flip `cloud4.uploaded` via a small wrapper store
    struct FlipRemoteStore {
        inner: common::MockCloudStore,
        flip: Arc<AtomicBool>,
    }
    impl session_archive::model::ArchiveStore for FlipRemoteStore {
        fn store_kind(&self) -> &'static str {
            self.inner.store_kind()
        }
        fn archive_dir(&self) -> &Path {
            self.inner.archive_dir()
        }
        fn root_id(&self) -> Result<String, session_archive::model::ArchiveError> {
            self.inner.root_id()
        }
        fn health_check(
            &self,
        ) -> Result<session_archive::model::StoreHealth, session_archive::model::ArchiveError>
        {
            self.inner.health_check()
        }
        fn put_staged(
            &self,
            s: &Path,
            k: &str,
            h: &str,
        ) -> Result<session_archive::model::PutReceipt, session_archive::model::ArchiveError>
        {
            self.inner.put_staged(s, k, h)
        }
        fn query_remote_status(
            &self,
            k: &str,
        ) -> Result<session_archive::model::RemoteFileStatus, session_archive::model::ArchiveError>
        {
            self.inner
                .uploaded
                .store(self.flip.load(Ordering::SeqCst), Ordering::SeqCst);
            self.inner.query_remote_status(k)
        }
        fn fetch_to_temp(
            &self,
            k: &str,
            h: &str,
            st: &Path,
            r: bool,
        ) -> Result<(std::path::PathBuf, bool), session_archive::model::ArchiveError> {
            self.flip.store(false, Ordering::SeqCst);
            self.inner.fetch_to_temp(k, h, st, r)
        }
    }
    cloud4.uploaded.store(true, Ordering::SeqCst);
    let flip_store = FlipRemoteStore {
        inner: cloud4,
        flip: flag,
    };
    let rep4 = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &flip_store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(rep4.pruned, 0);
    assert!(
        rep4.items
            .iter()
            .any(|i| i.session_id == "orca:orca-eligible"
                && i.skip_reason.as_deref() == Some("cloud_not_confirmed"))
    );

    // Mutation #5: second ProcessChecker call returns InUse -> path_in_use!
    struct SecondCallBusy(AtomicUsize);
    impl ProcessChecker for SecondCallBusy {
        fn check_paths_in_use(
            &self,
            _: &Path,
            _: &[std::path::PathBuf],
            _: &[String],
        ) -> UsageStatus {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                UsageStatus::Free
            } else {
                UsageStatus::InUse("appeared during download".to_string())
            }
        }

        fn check_restore_target_in_use(
            &self,
            _: &Path,
            _: &[std::path::PathBuf],
            _: &[String],
        ) -> UsageStatus {
            UsageStatus::Free
        }
    }
    let cloud5 = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());
    let rep5 = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud5,
        &cred,
        &SecondCallBusy(AtomicUsize::new(0)),
    )
    .unwrap();
    assert_eq!(rep5.pruned, 0);
    assert!(
        rep5.items
            .iter()
            .any(|i| i.session_id == "orca:orca-eligible"
                && i.skip_reason.as_deref() == Some("path_in_use"))
    );
    assert_eq!(
        fs::read_dir(cfg.staging_dir_path().unwrap())
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn f10_file_provider_probe_confirmation_and_dir_separation() {
    use session_archive::cloud_drive::{
        UbiquitousProbe, build_ubiquitous_probe_from_attrs, is_file_upload_confirmed,
        is_ubiquitous_directory_ready,
    };

    // All 4 core attribute queries must propagate errors strictly as RuntimeIo (never default)
    for err_case in [
        build_ubiquitous_probe_from_attrs(
            Err("ubiq err".into()),
            Ok(Some(true)),
            Ok(Some(false)),
            Ok(None),
            Some(0),
            true,
        ),
        build_ubiquitous_probe_from_attrs(
            Ok(Some(true)),
            Err("uploaded err".into()),
            Ok(Some(false)),
            Ok(None),
            Some(0),
            true,
        ),
        build_ubiquitous_probe_from_attrs(
            Ok(Some(true)),
            Ok(Some(true)),
            Err("uploading err".into()),
            Ok(None),
            Some(0),
            true,
        ),
        build_ubiquitous_probe_from_attrs(
            Ok(Some(true)),
            Ok(Some(true)),
            Ok(Some(false)),
            Err("err-attr err".into()),
            Some(0),
            true,
        ),
    ] {
        let err = err_case.expect_err("core File Provider attr failure must propagate");
        assert_eq!(err.exit_code(), 1);
    }

    let dir_ok = build_ubiquitous_probe_from_attrs(
        Ok(Some(true)),
        Ok(None),
        Ok(None),
        Ok(None),
        None,
        false,
    )
    .unwrap();
    assert!(is_ubiquitous_directory_ready(&dir_ok));
    // File check MUST reject when is_uploading is None (unknown) or is_uploaded is None!
    assert!(!is_file_upload_confirmed(&dir_ok));

    let uploading_none = UbiquitousProbe {
        is_ubiquitous: Some(true),
        is_uploaded: Some(true),
        is_uploading: None,
        uploading_error: None,
        allocated_bytes: Some(0),
        is_dataless: true,
    };
    assert!(
        !is_file_upload_confirmed(&uploading_none),
        "is_uploading=None must NOT be treated as Some(false)"
    );

    let with_err = UbiquitousProbe {
        is_ubiquitous: Some(true),
        is_uploaded: Some(true),
        is_uploading: Some(false),
        uploading_error: Some("network fail".to_string()),
        allocated_bytes: Some(0),
        is_dataless: true,
    };
    assert!(!is_file_upload_confirmed(&with_err));

    let confirmed = build_ubiquitous_probe_from_attrs(
        Ok(Some(true)),
        Ok(Some(true)),
        Ok(Some(false)),
        Ok(None),
        Some(0),
        true,
    )
    .unwrap();
    assert!(is_file_upload_confirmed(&confirmed));
}

#[test]
fn r3_passphrase_rotation_sync_upgrades_and_prune_rejects_old_credential() {
    let td = common::TempTestDir::new("r3-pp-rotate");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred1 = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let cloud = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let raw_id = "orca-rotate-1";
    let _conn = create_orca_db(&cfg.orca_db_path().unwrap(), raw_id, old_ms, "released");
    let hash = orca_session_dir_hash(raw_id);
    let sess_dir = cfg.orca_agy_sessions_dir_path().unwrap().join(&hash);
    fs::create_dir_all(sess_dir.join("brain/c1")).unwrap();
    let log_file = sess_dir.join("brain/c1/note.md");
    fs::write(&log_file, "rotation test content").unwrap();
    common::set_file_mtime_epoch_secs(&log_file, old_ms / 1000);

    // 1. Sync with passphrase #1
    let r1 = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred1,
    )
    .unwrap();
    assert_eq!(r1.synced, 1);
    let rec1 = backend
        .get_record_exact(&format!("orca:{raw_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(rec1.credential_id, cred1.credential_id);

    // 2. Rotate to passphrase #2 -> prune refuses old-passphrase archive at Gate 1
    let pp2_path = td.path.join("cfg/passphrase-v2.local.txt");
    init_passphrase(&pp2_path, Some("new-short"), false).unwrap();
    let cred2 = load_passphrase(&pp2_path).unwrap();
    assert_ne!(cred2.credential_id, cred1.credential_id);

    let p_refused = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred2,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_refused.pruned, 0);
    assert_eq!(
        p_refused.items[0].skip_reason.as_deref(),
        Some("store_or_key_mismatch")
    );
    assert!(sess_dir.exists());

    // 3. Re-sync with passphrase #2 -> upgrades credential_id & re-encrypts
    let r2 = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred2,
    )
    .unwrap();
    assert_eq!(r2.synced, 1);
    let rec2 = backend
        .get_record_exact(&format!("orca:{raw_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(rec2.credential_id, cred2.credential_id);
    assert_ne!(rec2.archive_rel_key, rec1.archive_rel_key);

    // 4. Now prune --apply with passphrase #2 succeeds after decrypting the upgraded archive
    let p_ok = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &cloud,
        &cred2,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_ok.pruned, 1);
    assert!(!sess_dir.exists());
}

#[test]
fn chx225_upload_batch_size_cli_and_config_validation_and_legacy_default() {
    let td = common::TempTestDir::new("chx225-batch-cfg");
    let cfg = common::make_test_config(&td.path, "local");
    let _cred = common::setup_passphrase(&cfg);
    let cfg_path = td.path.join("cfg.json");
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    // CLI --upload-batch-size 0 and 65 -> exit 2
    for bad in ["0", "65"] {
        let err = session_archive::cli::run_cli(&[
            "sync".to_string(),
            "--config".to_string(),
            cfg_path.to_string_lossy().into_owned(),
            "--upload-batch-size".to_string(),
            bad.to_string(),
        ])
        .unwrap_err();
        assert_eq!(
            err.exit_code(),
            2,
            "CLI --upload-batch-size {bad} must exit 2"
        );
    }

    // Config upload_batch_size 0 and 65 -> exit 2
    for bad in [0usize, 65usize] {
        let mut bad_cfg = cfg.clone();
        bad_cfg.archive_store.upload_batch_size = bad;
        let bad_path = td.path.join(format!("bad-{bad}.json"));
        fs::write(&bad_path, serde_json::to_string_pretty(&bad_cfg).unwrap()).unwrap();
        let err = session_archive::config::load_config(&bad_path).unwrap_err();
        assert_eq!(
            err.exit_code(),
            2,
            "config upload_batch_size={bad} must exit 2"
        );
    }

    // Legacy config without `upload_batch_size` deserializes with default 16 and validates
    let mut legacy_val = serde_json::to_value(&cfg).unwrap();
    legacy_val["archive_store"]
        .as_object_mut()
        .unwrap()
        .remove("upload_batch_size");
    let legacy_path = td.path.join("legacy-cfg.json");
    fs::write(
        &legacy_path,
        serde_json::to_string_pretty(&legacy_val).unwrap(),
    )
    .unwrap();
    let loaded = session_archive::config::load_config(&legacy_path).expect("legacy config loads");
    assert_eq!(
        loaded.archive_store.upload_batch_size,
        session_archive::config::DEFAULT_UPLOAD_BATCH_SIZE
    );
}
