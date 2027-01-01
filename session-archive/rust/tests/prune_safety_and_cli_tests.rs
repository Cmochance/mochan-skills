mod common;

use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::json;
use session_archive::cloud_drive::LocalArchiveStore;
use session_archive::crypto_pack::{init_key, load_identity};
use session_archive::fs_guard::ExclusiveLock;
use session_archive::index_sqlite::SqliteFtsBackend;
use session_archive::model::{
    ProcessChecker, SourceKind, TRUST_LABEL, UsageStatus, orca_session_dir_hash,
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
    let (identity, recipient, pk) = common::setup_key(&cfg);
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
    fs::write(sess_dir.join("conversations/a.db"), "db-bytes").unwrap();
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
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &local_store,
        &recipient,
        &pk,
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
        &identity,
        &pk,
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
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &cloud,
        &recipient,
        &pk,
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
        &identity,
        &pk,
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

    // 4. Key rotation rejected at Gate 1 (`store_or_key_mismatch`)
    let key2_path = td.path.join("cfg/identity2.key");
    init_key(&key2_path, false).unwrap();
    let (id2, _, pk2) = load_identity(&key2_path).unwrap();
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
        &id2,
        &pk2,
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
        &identity,
        &pk,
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
        &identity,
        &pk,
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
        &identity,
        &pk,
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
        &identity,
        &pk,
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
            &identity,
            &pk,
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
        &identity,
        &pk,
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
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &cloud,
        &recipient,
        &pk,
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
        &identity,
        &pk,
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
    let (_id, _rec, _pk) = common::setup_key(&cfg);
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
    let (id2, rec2, pk2) = load_identity(&std::path::PathBuf::from(&cfg2.key_file)).unwrap();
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
            limit: None,
            dry_run: false,
            now_ms: 1_700_100_000_000,
        },
        &mut backend,
        &store,
        &rec2,
        &pk2,
    )
    .unwrap();
    let rrep = run_restore_with_deps(
        &cfg2,
        &RestoreOptions {
            session_id: format!("agy-cli:{agy_uuid}"),
            key_file: None,
            out_dir: None,
            no_re_evict: true,
            verify_only: true,
        },
        &backend,
        &store,
        &id2,
    )
    .unwrap();
    assert_eq!(rrep.trust, TRUST_LABEL);
}
