mod common;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::json;

use session_archive::cli::run_cli;
use session_archive::cloud_drive::LocalArchiveStore;
use session_archive::config::PackagingConfig;
use session_archive::crypto_pack::{ArchiveManifest, verify_archive_file};
use session_archive::fs_guard::{ExclusiveLock, hash_file_sha256};
use session_archive::index_sqlite::SqliteFtsBackend;
use session_archive::model::{
    ArchiveError, ArchiveRecord, Completeness, ExpectedArchive, ExpectedRestoreIdentity,
    IndexStats, LifecycleState, POLICY_VERSION, ProcessChecker, SearchBackend, SearchHit,
    SearchQuery, SessionChunk, SessionDetail, SessionMeta, SourceKind, SourceSnapshot, UsageStatus,
    orca_session_dir_hash,
};
use session_archive::pipeline::{
    InPlaceRestoreOptions, RestoreOptions, SyncOptions,
    run_restore_in_place_with_after_publish_hook, run_restore_in_place_with_deps,
    run_restore_with_deps, run_sync_with_deps,
};
use session_archive::prune::{PruneOptions, RealProcessChecker, run_prune_with_deps};
use session_archive::source_orca::scan_orca_deletion_tree;

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn create_orca_db(
    db_path: &Path,
    raw_id: &str,
    updated_at_ms: i64,
    claim_status: &str,
) -> Connection {
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_session_records (
            session_id TEXT PRIMARY KEY,
            record_json TEXT NOT NULL,
            adopted_native_id TEXT
         );
         CREATE TABLE IF NOT EXISTS agent_session_tabs (session_id TEXT PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS agent_session_background (session_id TEXT PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS journal_items (
            session_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            sequence INTEGER NOT NULL,
            kind TEXT,
            message_role TEXT,
            payload_json TEXT NOT NULL,
            output_blob BLOB
         );",
    )
    .unwrap();
    let rec = json!({
        "provider": "antigravity",
        "createdAt": updated_at_ms - 5_000,
        "updatedAt": updated_at_ms,
        "conversationName": format!("Resume Session {raw_id}"),
        "lease": { "claimStatus": claim_status },
        "location": { "workspaceId": "local::/Users/dev/repo-resume" }
    });
    conn.execute(
        "INSERT OR REPLACE INTO agent_session_records(session_id, record_json, adopted_native_id)
         VALUES (?1, ?2, ?3)",
        rusqlite::params![raw_id, rec.to_string(), "conv-native-1"],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO journal_items(session_id, ordinal, sequence, kind, message_role, payload_json, output_blob)
         VALUES (?1, 1, 1, 'message', 'user', ?2, NULL)",
        rusqlite::params![
            raw_id,
            json!({"body": {"kind": "message", "role": "user", "text": "hello resume"}}).to_string()
        ],
    )
    .unwrap();
    conn
}

fn create_real_conversation_db(path: &Path, steps: &[(&str, &str)]) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE trajectory_meta (id TEXT PRIMARY KEY, title TEXT NOT NULL);
         CREATE TABLE steps (seq INTEGER PRIMARY KEY, role TEXT NOT NULL, content TEXT NOT NULL);
         INSERT INTO trajectory_meta(id, title) VALUES ('t1', 'Resume Trajectory');",
    )
    .unwrap();
    for (idx, (role, content)) in steps.iter().enumerate() {
        conn.execute(
            "INSERT INTO steps(seq, role, content) VALUES (?1, ?2, ?3)",
            rusqlite::params![idx as i64 + 1, role, content],
        )
        .unwrap();
    }
}

fn create_wal_conversation_db_without_shm(path: &Path) {
    create_real_conversation_db(path, &[("user", "base-row")]);
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         INSERT INTO steps(seq, role, content) VALUES (2, 'assistant', 'wal-only-uncheckpointed-row');",
    )
    .unwrap();
    // Copy DB and WAL while connection is open so the WAL stays non-empty and uncheckpointed!
    let wal_src = PathBuf::from(format!("{}-wal", path.display()));
    assert!(
        wal_src.is_file() && fs::metadata(&wal_src).unwrap().len() > 0,
        "WAL file must be non-empty"
    );
    let tmp_db = path.with_extension("db.snapcopy");
    let tmp_wal = PathBuf::from(format!("{}-wal.snapcopy", path.display()));
    fs::copy(path, &tmp_db).unwrap();
    fs::copy(&wal_src, &tmp_wal).unwrap();
    drop(conn);
    // Replace with the uncheckpointed snapshot and remove any -shm
    let shm_path = PathBuf::from(format!("{}-shm", path.display()));
    let _ = fs::remove_file(&shm_path);
    fs::rename(&tmp_db, path).unwrap();
    fs::rename(&tmp_wal, &wal_src).unwrap();
    assert!(!shm_path.exists(), "source dir must start with no -shm");
    assert!(
        fs::metadata(&wal_src).unwrap().len() > 0,
        "source WAL must remain non-empty"
    );
}

fn read_manifest_from_archive(
    archive_path: &Path,
    expected: ExpectedArchive<'_>,
    cred: &session_archive::crypto_pack::PassphraseCredential,
    limits: &PackagingConfig,
    tmp_out: &Path,
) -> ArchiveManifest {
    session_archive::crypto_pack::restore_archive_exclusive(
        archive_path,
        expected,
        cred,
        limits,
        tmp_out,
        &[],
    )
    .unwrap();
    let raw = fs::read_to_string(tmp_out.join("manifest.json")).unwrap();
    serde_json::from_str(&raw).unwrap()
}

struct FailingMarkRestoredBackend {
    inner: SqliteFtsBackend,
    fail_with_sqlite: bool,
}

impl SearchBackend for FailingMarkRestoredBackend {
    fn commit_synced_session_with_artifacts(
        &mut self,
        meta: &SessionMeta,
        chunks: &[SessionChunk],
        artifact_start_idx: usize,
        record: &ArchiveRecord,
    ) -> Result<(), ArchiveError> {
        self.inner
            .commit_synced_session_with_artifacts(meta, chunks, artifact_start_idx, record)
    }
    fn reindex_session_preserving_archive(
        &mut self,
        meta: &SessionMeta,
        chunks: &[SessionChunk],
        artifact_start_idx: usize,
        index_version: u32,
        synced_at_ms: i64,
    ) -> Result<(), ArchiveError> {
        self.inner.reindex_session_preserving_archive(
            meta,
            chunks,
            artifact_start_idx,
            index_version,
            synced_at_ms,
        )
    }
    fn compact_if_needed(&mut self) -> Result<bool, ArchiveError> {
        self.inner.compact_if_needed()
    }
    fn update_summary_only_preserving_archive(
        &mut self,
        meta: &SessionMeta,
        chunks: &[SessionChunk],
        synced_at_ms: i64,
    ) -> Result<(), ArchiveError> {
        self.inner
            .update_summary_only_preserving_archive(meta, chunks, synced_at_ms)
    }
    fn refresh_source_snapshot_preserving_archive(
        &mut self,
        session_id: &str,
        is_open_at_sync: bool,
        local_source_bytes: u64,
        snapshot: &SourceSnapshot,
        synced_at_ms: i64,
    ) -> Result<(), ArchiveError> {
        self.inner.refresh_source_snapshot_preserving_archive(
            session_id,
            is_open_at_sync,
            local_source_bytes,
            snapshot,
            synced_at_ms,
        )
    }
    fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, ArchiveError> {
        self.inner.search(query)
    }
    fn get_session(
        &self,
        id_or_raw: &str,
        kind_filter: Option<&str>,
        max_chunks: usize,
    ) -> Result<Option<SessionDetail>, ArchiveError> {
        self.inner.get_session(id_or_raw, kind_filter, max_chunks)
    }
    fn get_record_exact(&self, session_id: &str) -> Result<Option<ArchiveRecord>, ArchiveError> {
        self.inner.get_record_exact(session_id)
    }
    fn mark_prune_pending(&mut self, session_id: &str) -> Result<(), ArchiveError> {
        self.inner.mark_prune_pending(session_id)
    }
    fn mark_pruned(
        &mut self,
        session_id: &str,
        pruned_at_ms: i64,
        reclaimed_bytes: u64,
    ) -> Result<(), ArchiveError> {
        self.inner
            .mark_pruned(session_id, pruned_at_ms, reclaimed_bytes)
    }
    fn mark_restored_in_place(
        &mut self,
        session_id: &str,
        expected: ExpectedRestoreIdentity<'_>,
        local_source_bytes: u64,
        snapshot: &SourceSnapshot,
        restored_at_ms: i64,
    ) -> Result<(), ArchiveError> {
        if self.fail_with_sqlite {
            return Err(ArchiveError::Sqlite(
                "simulated sqlite failure on mark_restored_in_place".to_string(),
            ));
        }
        self.inner.mark_restored_in_place(
            session_id,
            expected,
            local_source_bytes,
            snapshot,
            restored_at_ms,
        )
    }
    fn list_prune_pending(&self) -> Result<Vec<ArchiveRecord>, ArchiveError> {
        self.inner.list_prune_pending()
    }
    fn list_prune_candidates(
        &self,
        cutoff_ms: i64,
        source_filter: Option<SourceKind>,
    ) -> Result<Vec<ArchiveRecord>, ArchiveError> {
        self.inner.list_prune_candidates(cutoff_ms, source_filter)
    }
    fn stats(&self) -> Result<IndexStats, ArchiveError> {
        self.inner.stats()
    }
}

#[test]
fn defaults_and_e2e_orca_resume_sync_prune_inplace_restore_and_reprune() {
    let def_pkg = PackagingConfig::default();
    assert!(def_pkg.include_orca_resume_state);
    assert_eq!(def_pkg.max_single_file_mib, 256);
    assert_eq!(def_pkg.max_archive_unpacked_mib, 1024);
    assert_eq!(POLICY_VERSION, 4);

    let td = common::TempTestDir::new("orca-e2e-inplace");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let old_secs = old_ms / 1000;
    let now_ms = old_ms + 20 * 86_400_000;
    let raw_id = "orca-e2e-resume-1";
    let native_id = "11111111-2222-3333-4444-555555555555";
    let _conn = create_orca_db(&cfg.orca_db_path().unwrap(), raw_id, old_ms, "released");

    let hash = orca_session_dir_hash(raw_id);
    let sess_dir = cfg.orca_agy_sessions_dir_path().unwrap().join(&hash);
    let conv_dir = sess_dir.join("brain").join(native_id);
    fs::create_dir_all(conv_dir.join(".system_generated/logs")).unwrap();
    fs::create_dir_all(conv_dir.join(".user_uploaded")).unwrap();
    fs::create_dir_all(sess_dir.join("builtin")).unwrap();

    let fake_secret = format!("sk-proj-{}", "AbCdEf1234567890".repeat(2));
    fs::write(
        conv_dir.join(".system_generated/logs/transcript_full.jsonl"),
        format!("{{\"type\":\"USER_INPUT\",\"content\":\"token={fake_secret}\"}}\n"),
    )
    .unwrap();
    let png_bytes = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4, 5, 6, 7, 8];
    fs::write(conv_dir.join(".user_uploaded/shot.png"), &png_bytes).unwrap();

    let conv_db_path = sess_dir.join(format!("conversations/{native_id}.db"));
    create_real_conversation_db(
        &conv_db_path,
        &[
            ("user", "UNIQUE_SQLITE_ONLY_TOKEN_999"),
            ("assistant", "Restored step reply"),
        ],
    );
    let sum_db_path = sess_dir.join("conversation_summaries.db");
    create_real_conversation_db(&sum_db_path, &[("system", "summary-row")]);
    let pbtxt_path = sess_dir.join("jetski_state.pbtxt");
    fs::write(
        &pbtxt_path,
        format!("active_workspace: \"/tmp/ws\"\nauth_hint: \"{fake_secret}\"\n"),
    )
    .unwrap();

    fs::write(sess_dir.join("builtin/x.md"), "builtin-skip").unwrap();
    fs::write(sess_dir.join("antigravity-oauth-token.orca-empty"), "").unwrap();
    let ext_plugin_dir = td.path.join("ext-plugin-data");
    fs::create_dir_all(&ext_plugin_dir).unwrap();
    fs::write(ext_plugin_dir.join("keep.txt"), "precious").unwrap();
    symlink(&ext_plugin_dir, sess_dir.join("plugin_data")).unwrap();

    for p in [
        conv_dir.join(".system_generated/logs/transcript_full.jsonl"),
        conv_dir.join(".user_uploaded/shot.png"),
        conv_db_path.clone(),
        sum_db_path.clone(),
        pbtxt_path.clone(),
        sess_dir.join("builtin/x.md"),
        sess_dir.join("antigravity-oauth-token.orca-empty"),
    ] {
        common::set_file_mtime_epoch_secs(&p, old_secs);
    }

    // 1. Sync
    let sync_rep = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .expect("sync ok");
    assert_eq!(sync_rep.synced, 1);

    let sid = format!("orca:{raw_id}");
    let rec = backend.get_record_exact(&sid).unwrap().unwrap();
    assert_eq!(rec.completeness, Completeness::Full);
    assert_eq!(rec.policy_version, 4);

    // Inspect archive manifest: has_orca_resume_state=true, excluded files absent
    let manifest = read_manifest_from_archive(
        &store.root.join(&rec.archive_rel_key),
        ExpectedArchive {
            session_id: &rec.session_id,
            content_fingerprint: &rec.content_fingerprint,
            expected_archive_sha256: &rec.archive_sha256,
            expected_archive_bytes: rec.archive_bytes,
        },
        &cred,
        &cfg.packaging,
        &td.path.join("inspect-out"),
    );
    assert!(manifest.has_orca_resume_state);
    assert!(
        manifest
            .included_files
            .iter()
            .any(|f| f.rel_path == format!("conversations/{native_id}.db") && f.is_resume_state)
    );
    assert!(
        manifest
            .included_files
            .iter()
            .any(|f| f.rel_path == "conversation_summaries.db" && f.is_resume_state)
    );
    assert!(
        manifest
            .included_files
            .iter()
            .any(|f| f.rel_path == "jetski_state.pbtxt" && f.is_resume_state && f.redacted)
    );
    assert!(
        !manifest
            .included_files
            .iter()
            .any(|f| f.rel_path.contains("builtin")
                || f.rel_path.contains("antigravity-oauth-token")
                || f.rel_path.contains("plugin_data"))
    );

    // Binary SQLite DB must NOT leak into FTS5 text chunks
    let hits = backend
        .search(&SearchQuery {
            query: "UNIQUE_SQLITE_ONLY_TOKEN_999".to_string(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(
        hits.is_empty(),
        "SQLite resume DB must not enter FTS5 chunks"
    );

    // 2. Prune --apply
    let p_rep = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_rep.pruned, 1);
    assert!(p_rep.items[0].continuity_note.contains("--in-place"));
    assert!(!sess_dir.exists());
    assert!(ext_plugin_dir.join("keep.txt").is_file());
    let rec_pruned = backend.get_record_exact(&sid).unwrap().unwrap();
    assert_eq!(rec_pruned.lifecycle_state, LifecycleState::Pruned);

    // 3. Restore --in-place
    let restore_now = session_archive::model::now_epoch_ms();
    let r_rep = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms: restore_now,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .expect("in-place restore ok");
    assert!(r_rep.in_place);
    assert!(r_rep.re_evicted);
    assert!(sess_dir.is_dir());
    assert!(!sess_dir.join("manifest.json").exists());
    assert!(!sess_dir.join("transcript.ndjson").exists());
    assert_eq!(
        fs::read(conv_dir.join(".user_uploaded/shot.png")).unwrap(),
        png_bytes
    );
    let restored_pbtxt = fs::read_to_string(&pbtxt_path).unwrap();
    assert!(!restored_pbtxt.contains(&fake_secret));
    assert!(restored_pbtxt.contains("[REDACTED]"));

    let restored_conn = Connection::open(&conv_db_path).unwrap();
    let rows: Vec<(i64, String, String)> = restored_conn
        .prepare("SELECT seq, role, content FROM steps ORDER BY seq ASC")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (
                1,
                "user".to_string(),
                "UNIQUE_SQLITE_ONLY_TOKEN_999".to_string()
            ),
            (
                2,
                "assistant".to_string(),
                "Restored step reply".to_string()
            ),
        ]
    );
    drop(restored_conn);

    let rec_restored = backend.get_record_exact(&sid).unwrap().unwrap();
    assert_eq!(rec_restored.lifecycle_state, LifecycleState::Archived);
    assert_eq!(rec_restored.local_pruned_at_ms, None);

    // 4. Within 60s quiet window -> prune must refuse with recent_write_within_60s
    let p_quiet = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms: restore_now + 5_000,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_quiet.pruned, 0);
    assert_eq!(
        p_quiet.items[0].skip_reason.as_deref(),
        Some("recent_write_within_60s")
    );

    // 5. Advance past 60s -> prune passes all 6 gates again!
    let p_again = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms: restore_now + 120_000,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_again.pruned, 1);
    assert!(!sess_dir.exists());
}

#[test]
fn inplace_restore_protects_post_publish_writes_index_failure_and_reconciles_prune_pending() {
    let td = common::TempTestDir::new("orca-inplace-races");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let old_secs = old_ms / 1000;
    let now_ms = old_ms + 20 * 86_400_000;
    let raw_id = "orca-race-1";
    let sid = format!("orca:{raw_id}");
    let _conn = create_orca_db(&cfg.orca_db_path().unwrap(), raw_id, old_ms, "released");

    let hash = orca_session_dir_hash(raw_id);
    let sess_dir = cfg.orca_agy_sessions_dir_path().unwrap().join(&hash);
    fs::create_dir_all(sess_dir.join("brain/c1")).unwrap();
    fs::write(sess_dir.join("brain/c1/note.md"), "original").unwrap();
    let db_path = sess_dir.join("conversations/c1.db");
    create_real_conversation_db(&db_path, &[("user", "v1")]);
    common::set_file_mtime_epoch_secs(&sess_dir.join("brain/c1/note.md"), old_secs);
    common::set_file_mtime_epoch_secs(&db_path, old_secs);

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
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert!(!sess_dir.exists());

    // Case A: Concurrent write right after rename_dir_no_overwrite & before mark_restored_in_place
    let restore_now = session_archive::model::now_epoch_ms();
    let hook = |published_dir: &Path| {
        fs::write(
            published_dir.join("brain/c1/new_concurrent.md"),
            "new user reply",
        )
        .unwrap();
    };
    run_restore_in_place_with_after_publish_hook(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms: restore_now,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
        Some(&hook),
    )
    .expect("restore succeeds");

    // Advance past 60s -> prune MUST refuse with source_modified_since_sync so new write is NEVER lost!
    let p_guard = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms: restore_now + 120_000,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_guard.pruned, 0);
    assert_eq!(
        p_guard.items[0].skip_reason.as_deref(),
        Some("source_modified_since_sync")
    );
    assert!(sess_dir.join("brain/c1/new_concurrent.md").is_file());

    // Clean up extra file, re-prune, then test Case B: mark_restored_in_place fails -> keep restored dir!
    fs::remove_file(sess_dir.join("brain/c1/new_concurrent.md")).unwrap();
    let p_clean = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms: restore_now + 120_000,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_clean.pruned, 1);
    assert!(!sess_dir.exists());

    let mut fail_backend = FailingMarkRestoredBackend {
        inner: backend,
        fail_with_sqlite: true,
    };
    let err_idx = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms: restore_now + 120_000,
        },
        &mut fail_backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .expect_err("index failure must surface error");
    assert!(
        err_idx.to_string().contains("sync"),
        "error must instruct user to run sync: {err_idx}"
    );
    assert!(
        sess_dir.is_dir() && sess_dir.join("conversations/c1.db").is_file(),
        "restored directory MUST remain intact when index commit fails"
    );
    fail_backend.fail_with_sqlite = false;
    let mut backend = fail_backend.inner;

    // Repeat restore --in-place refuses overwrite (exit 4)
    let err_dup = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms: restore_now + 120_000,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .expect_err("existing dir must refuse overwrite");
    assert_eq!(err_dup.exit_code(), 4);

    // Prune does not delete while record is still Pruned
    let p_noop = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms: restore_now + 240_000,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_noop.pruned, 0);
    assert!(sess_dir.is_dir());

    // Sync recovers Archived state cleanly WITHOUT re-uploading an orphan archive!
    let rec_before_recover = backend.get_record_exact(&sid).unwrap().unwrap();
    let puts_before_recover = store.put_calls.load(Ordering::SeqCst);
    let rec_sync = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(sid.clone()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms: restore_now + 240_000,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(rec_sync.synced, 0, "reconcile must not re-upload");
    assert_eq!(rec_sync.summary_refreshed, 1);
    assert_eq!(store.put_calls.load(Ordering::SeqCst), puts_before_recover);
    let rec_after_recover = backend.get_record_exact(&sid).unwrap().unwrap();
    assert_eq!(rec_after_recover.lifecycle_state, LifecycleState::Archived);
    assert_eq!(
        rec_after_recover.archive_rel_key,
        rec_before_recover.archive_rel_key
    );
    assert_eq!(
        rec_after_recover.content_fingerprint,
        rec_before_recover.content_fingerprint
    );

    // Case C: PrunePending with existing dir -> exit 4; PrunePending with missing dir -> reconciles then restores!
    backend.mark_prune_pending(&sid).unwrap();
    let err_pp_exists = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms: restore_now + 240_000,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .expect_err("PrunePending with existing dir must fail");
    assert_eq!(err_pp_exists.exit_code(), 4);

    // Remove dir -> PrunePending with missing dir reconciles inside restore --in-place!
    fs::remove_dir_all(&sess_dir).unwrap();
    let rep_reconciled = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms: restore_now + 250_000,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .expect("PrunePending with missing dir should reconcile and restore");
    assert!(rep_reconciled.in_place);
    assert!(sess_dir.is_dir());
    assert_eq!(
        backend
            .get_record_exact(&sid)
            .unwrap()
            .unwrap()
            .lifecycle_state,
        LifecycleState::Archived
    );
}

#[test]
fn wal_snapshot_is_strictly_readonly_on_source_dir_and_tracks_wal_fingerprint() {
    let td = common::TempTestDir::new("orca-wal-ro");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let old_secs = old_ms / 1000;
    let now_ms = old_ms + 20 * 86_400_000;
    let raw_id = "orca-wal-1";
    let sid = format!("orca:{raw_id}");
    let _conn = create_orca_db(&cfg.orca_db_path().unwrap(), raw_id, old_ms, "released");

    let hash = orca_session_dir_hash(raw_id);
    let sess_dir = cfg.orca_agy_sessions_dir_path().unwrap().join(&hash);
    fs::create_dir_all(sess_dir.join("brain/c1")).unwrap();
    fs::write(sess_dir.join("brain/c1/note.md"), "wal test").unwrap();
    let conv_dir = sess_dir.join("conversations");
    let db_path = conv_dir.join("conv1.db");
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));
    create_wal_conversation_db_without_shm(&db_path);
    common::set_file_mtime_epoch_secs(&sess_dir.join("brain/c1/note.md"), old_secs);
    common::set_file_mtime_epoch_secs(&db_path, old_secs);
    common::set_file_mtime_epoch_secs(&wal_path, old_secs);

    let (db_sha_before, _) = hash_file_sha256(&db_path).unwrap();
    let (wal_sha_before, _) = hash_file_sha256(&wal_path).unwrap();

    // Physically lock source directory to 0500 read-only to prove zero writes/zero -shm creation!
    fs::set_permissions(&conv_dir, fs::Permissions::from_mode(0o500)).unwrap();
    fs::set_permissions(&sess_dir, fs::Permissions::from_mode(0o500)).unwrap();

    let sync_res = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    );

    // Restore write perms before asserting so TempTestDir cleanup always succeeds
    let _ = fs::set_permissions(&sess_dir, fs::Permissions::from_mode(0o700));
    let _ = fs::set_permissions(&conv_dir, fs::Permissions::from_mode(0o700));

    let sync_rep = sync_res.expect("sync on 0500 read-only WAL dir must succeed");
    assert_eq!(sync_rep.synced, 1);
    assert!(!shm_path.exists(), "source dir must never gain a -shm file");
    assert_eq!(hash_file_sha256(&db_path).unwrap().0, db_sha_before);
    assert_eq!(hash_file_sha256(&wal_path).unwrap().0, wal_sha_before);

    // Zero leftover temp dirs/files in staging_dir
    let staging_dir = cfg.staging_dir_path().unwrap();
    if staging_dir.exists() {
        assert_eq!(
            fs::read_dir(&staging_dir).unwrap().count(),
            0,
            "staging_dir must have zero leftover WAL work/snap files"
        );
    }

    let rec1 = backend.get_record_exact(&sid).unwrap().unwrap();
    assert_eq!(rec1.completeness, Completeness::Full);

    // Mutate ONLY -wal (keeping .db untouched) -> next sync must re-sync, NOT snapshot_refreshed!
    let wal_bytes = {
        let scratch = td.path.join("wal-mutate");
        fs::create_dir_all(&scratch).unwrap();
        let sc_db = scratch.join("conv1.db");
        let sc_wal = scratch.join("conv1.db-wal");
        fs::copy(&db_path, &sc_db).unwrap();
        fs::copy(&wal_path, &sc_wal).unwrap();
        let c = Connection::open(&sc_db).unwrap();
        c.execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             INSERT INTO steps(seq, role, content) VALUES (3, 'user', 'wal-second-mutation-row');",
        )
        .unwrap();
        let bytes = fs::read(&sc_wal).unwrap();
        drop(c);
        bytes
    };
    fs::write(&wal_path, &wal_bytes).unwrap();
    common::set_file_mtime_epoch_secs(&wal_path, old_secs);
    assert_eq!(hash_file_sha256(&db_path).unwrap().0, db_sha_before);
    assert_ne!(hash_file_sha256(&wal_path).unwrap().0, wal_sha_before);

    let sync_rep2 = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(
        sync_rep2.synced, 1,
        "WAL-only change must trigger real re-sync"
    );
    assert_eq!(sync_rep2.summary_refreshed, 0);
    let rec2 = backend.get_record_exact(&sid).unwrap().unwrap();
    assert_ne!(rec2.content_fingerprint, rec1.content_fingerprint);

    // Prune and restore --in-place -> restored .db has rows 1, 2, 3 and NO -wal / -shm!
    let p_rep = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_rep.pruned, 1);
    assert!(!sess_dir.exists());

    run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid,
            passphrase_file: None,
            no_re_evict: false,
            now_ms: session_archive::model::now_epoch_ms(),
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert!(db_path.is_file());
    assert!(!wal_path.exists(), "restored merged DB must have no -wal");
    assert!(!shm_path.exists(), "restored merged DB must have no -shm");

    let conn = Connection::open(&db_path).unwrap();
    let contents: Vec<String> = conn
        .prepare("SELECT content FROM steps ORDER BY seq ASC")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        contents,
        vec![
            "base-row",
            "wal-only-uncheckpointed-row",
            "wal-second-mutation-row"
        ]
    );
}

#[test]
fn adversarial_refusals_eviction_bad_sqlite_migrating_symlinks_drifts_v3_and_cli_flags() {
    let td = common::TempTestDir::new("orca-adv-refuse");
    let mut cfg = common::make_test_config(&td.path, "google_drive_stream");
    cfg.archive_store.re_evict_after_restore = false; // Must STILL force re-evict for --in-place!
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let mut store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let old_secs = old_ms / 1000;
    let now_ms = old_ms + 20 * 86_400_000;
    let raw_id = "orca-adv-1";
    let sid = format!("orca:{raw_id}");
    let orca_conn = create_orca_db(&cfg.orca_db_path().unwrap(), raw_id, old_ms, "released");

    let hash = orca_session_dir_hash(raw_id);
    let sess_dir = cfg.orca_agy_sessions_dir_path().unwrap().join(&hash);
    fs::create_dir_all(sess_dir.join("brain/c1")).unwrap();
    fs::write(sess_dir.join("brain/c1/note.md"), "adv").unwrap();
    let db_path = sess_dir.join("conversations/c1.db");
    create_real_conversation_db(&db_path, &[("user", "ok")]);
    common::set_file_mtime_epoch_secs(&sess_dir.join("brain/c1/note.md"), old_secs);
    common::set_file_mtime_epoch_secs(&db_path, old_secs);

    // 1. Corrupt SQLite header -> IncompleteCapped & tree_unprunable=true
    let bad_dir = td.path.join("bad-sqlite-case");
    fs::create_dir_all(bad_dir.join("conversations")).unwrap();
    fs::write(
        bad_dir.join("conversations/bad.db"),
        b"NOT_A_SQLITE_FILE_12345",
    )
    .unwrap();
    // Test via sync on a dedicated session
    let bad_raw = "orca-bad-hdr";
    let _ = create_orca_db(&cfg.orca_db_path().unwrap(), bad_raw, old_ms, "released");
    let bad_sess_dir = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash(bad_raw));
    fs::create_dir_all(bad_sess_dir.join("brain/c1")).unwrap();
    fs::create_dir_all(bad_sess_dir.join("conversations")).unwrap();
    fs::write(bad_sess_dir.join("brain/c1/a.md"), "ok").unwrap();
    fs::write(bad_sess_dir.join("conversations/bad.db"), b"NOT_SQLITE").unwrap();

    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(bad_raw.to_string()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    let bad_rec = backend
        .get_record_exact(&format!("orca:{bad_raw}"))
        .unwrap()
        .unwrap();
    assert_eq!(bad_rec.completeness, Completeness::IncompleteCapped);
    assert!(bad_rec.source_snapshot.tree_unprunable);

    // 2. .migrating & disguised evil.db-shm symlink in conversations/ -> tree_unprunable=true
    let mig_dir = td.path.join("mig-case");
    fs::create_dir_all(mig_dir.join("conversations")).unwrap();
    fs::write(mig_dir.join("conversations/x.db.migrating"), b"x").unwrap();
    assert!(scan_orca_deletion_tree(&mig_dir).unwrap().tree_unprunable);

    let sym_dir = td.path.join("sym-shm-case");
    fs::create_dir_all(sym_dir.join("conversations")).unwrap();
    symlink(&td.path, sym_dir.join("conversations/evil.db-shm")).unwrap();
    assert!(scan_orca_deletion_tree(&sym_dir).unwrap().tree_unprunable);

    // 3. Sync valid session & prune it
    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_id.to_string()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    let p1 = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p1.pruned, 1);

    // 4. Mandatory re-eviction failure -> exit 4, zero target dir, zero staging residue
    store.evict_succeeds = false;
    let err_evict = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .expect_err("re_evict=false must refuse in-place restore");
    assert_eq!(err_evict.exit_code(), 4);
    assert!(!sess_dir.exists());
    let staging = cfg.staging_dir_path().unwrap();
    if staging.exists() {
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
    }

    // Normal --verify-only still succeeds with re_evict_after_restore = false!
    let v_rep = run_restore_with_deps(
        &cfg,
        &RestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            out_dir: None,
            no_re_evict: false,
            verify_only: true,
        },
        &backend,
        &store,
        &cred,
    )
    .expect("normal verify-only preserves re_evict_after_restore=false");
    assert!(!v_rep.re_evicted);
    assert!(!v_rep.in_place);
    store.evict_succeeds = true;

    // 5. ProcessChecker InUse / Unknown -> exit 4, fetch_calls == 0
    store.fetch_calls.store(0, Ordering::SeqCst);
    for st in [
        UsageStatus::InUse("busy".to_string()),
        UsageStatus::Unknown("unknown".to_string()),
    ] {
        let err = run_restore_in_place_with_deps(
            &cfg,
            &InPlaceRestoreOptions {
                session_id: sid.clone(),
                passphrase_file: None,
                no_re_evict: false,
                now_ms,
            },
            &mut backend,
            &store,
            &cred,
            &common::StaticProcessChecker(st),
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 4);
        assert_eq!(store.fetch_calls.load(Ordering::SeqCst), 0);
    }

    // 6. Orca session open -> exit 4, fetch_calls == 0
    orca_conn
        .execute(
            "INSERT INTO agent_session_tabs(session_id) VALUES (?1)",
            rusqlite::params![raw_id],
        )
        .unwrap();
    let err_open = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap_err();
    assert_eq!(err_open.exit_code(), 4);
    assert_eq!(store.fetch_calls.load(Ordering::SeqCst), 0);
    orca_conn
        .execute(
            "DELETE FROM agent_session_tabs WHERE session_id = ?1",
            rusqlite::params![raw_id],
        )
        .unwrap();

    // 7. Orca DB journal drifted -> exit 4, fetch_calls == 0
    orca_conn
        .execute(
            "INSERT INTO journal_items(session_id, ordinal, sequence, kind, message_role, payload_json, output_blob)
             VALUES (?1, 2, 2, 'message', 'assistant', '{\"text\":\"drift\"}', NULL)",
            rusqlite::params![raw_id],
        )
        .unwrap();
    let err_drift = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap_err();
    assert_eq!(err_drift.exit_code(), 4);
    assert_eq!(store.fetch_calls.load(Ordering::SeqCst), 0);
    orca_conn
        .execute(
            "DELETE FROM journal_items WHERE session_id = ?1 AND sequence = 2",
            rusqlite::params![raw_id],
        )
        .unwrap();

    // 8. Orca opens session DURING fetch -> pre-publish recheck intercepts with exit 4 & zero .sa-inplace* residue!
    let db_path_for_hook = cfg.orca_db_path().unwrap();
    let raw_id_hook = raw_id.to_string();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_c = Arc::clone(&fired);
    store.on_fetch = Some(Box::new(move |_| {
        fired_c.store(true, Ordering::SeqCst);
        let c = Connection::open(&db_path_for_hook).unwrap();
        c.execute(
            "INSERT OR IGNORE INTO agent_session_tabs(session_id) VALUES (?1)",
            rusqlite::params![&raw_id_hook],
        )
        .unwrap();
    }));
    let err_pre_pub = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap_err();
    assert!(fired.load(Ordering::SeqCst));
    assert_eq!(err_pre_pub.exit_code(), 4);
    assert!(!sess_dir.exists());
    let leftovers: Vec<_> = fs::read_dir(cfg.orca_agy_sessions_dir_path().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(".sa-inplace"))
        .collect();
    assert!(leftovers.is_empty(), "zero .sa-inplace* residue allowed");
    store.on_fetch = None;
    orca_conn
        .execute(
            "DELETE FROM agent_session_tabs WHERE session_id = ?1",
            rusqlite::params![raw_id],
        )
        .unwrap();

    // 9. CLI flag mutual exclusion (exit 2) & archive.lock busy (exit 3)
    let cfg_file = td.path.join("cfg.json");
    fs::write(&cfg_file, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    let cfg_s = cfg_file.to_string_lossy().into_owned();
    for bad_args in [
        vec![
            "restore",
            &sid,
            "--in-place",
            "--out",
            "/tmp/x",
            "--config",
            &cfg_s,
        ],
        vec![
            "restore",
            &sid,
            "--in-place",
            "--verify-only",
            "--config",
            &cfg_s,
        ],
        vec![
            "restore",
            &sid,
            "--in-place",
            "--no-re-evict",
            "--config",
            &cfg_s,
        ],
    ] {
        let owned: Vec<String> = bad_args.into_iter().map(String::from).collect();
        let e = run_cli(&owned).unwrap_err();
        assert_eq!(e.exit_code(), 2);
    }
    let _held = ExclusiveLock::try_acquire(&cfg.lock_file_path().unwrap()).unwrap();
    let lock_err = run_cli(&[
        "restore".to_string(),
        sid.clone(),
        "--in-place".to_string(),
        "--config".to_string(),
        cfg_s,
    ])
    .unwrap_err();
    assert_eq!(lock_err.exit_code(), 3);
    drop(_held);

    // 10. Archive without conversations/*.db (e.g. only conversation_summaries.db or include_orca_resume_state=false) -> exit 4 + accurate prune note
    let no_conv_raw = "orca-only-summary-db";
    let no_conv_sid = format!("orca:{no_conv_raw}");
    let _ = create_orca_db(
        &cfg.orca_db_path().unwrap(),
        no_conv_raw,
        old_ms,
        "released",
    );
    let nc_dir = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash(no_conv_raw));
    fs::create_dir_all(nc_dir.join("brain/c1")).unwrap();
    fs::write(nc_dir.join("brain/c1/a.md"), "only summary db").unwrap();
    create_real_conversation_db(&nc_dir.join("conversation_summaries.db"), &[("s", "1")]);
    common::set_file_mtime_epoch_secs(&nc_dir.join("brain/c1/a.md"), old_secs);
    common::set_file_mtime_epoch_secs(&nc_dir.join("conversation_summaries.db"), old_secs);

    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(no_conv_raw.to_string()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    let p_nc = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    let nc_item = p_nc
        .items
        .iter()
        .find(|i| i.session_id == no_conv_sid)
        .unwrap();
    assert_eq!(nc_item.action, "pruned");
    assert!(
        !nc_item.continuity_note.contains("--in-place"),
        "archive lacking conversations/*.db must not claim --in-place resume"
    );

    let err_no_conv = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: no_conv_sid,
            passphrase_file: None,
            no_re_evict: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap_err();
    assert_eq!(err_no_conv.exit_code(), 4);
    assert!(!nc_dir.exists());

    // 11. Local store restore --in-place succeeds without cloud re-eviction; Codex rejected with exit 2
    let local_raw = "orca-local-store-1";
    let local_sid = format!("orca:{local_raw}");
    let _ = create_orca_db(&cfg.orca_db_path().unwrap(), local_raw, old_ms, "released");
    let local_dir = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash(local_raw));
    fs::create_dir_all(local_dir.join("brain/c1")).unwrap();
    fs::write(local_dir.join("brain/c1/a.md"), "local store test").unwrap();
    create_real_conversation_db(&local_dir.join("conversations/c1.db"), &[("u", "local")]);
    let local_store = LocalArchiveStore::new(cfg.local_archive_dir_path().unwrap());
    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(local_raw.to_string()),
            older_than_days: None,
            include_open: false,
            no_cloud: true,
            no_evict: true,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &local_store,
        &cred,
    )
    .unwrap();
    fs::remove_dir_all(&local_dir).unwrap();
    let local_rep = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: local_sid,
            passphrase_file: None,
            no_re_evict: false,
            now_ms,
        },
        &mut backend,
        &local_store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .expect("local store in-place restore must succeed without cloud re-eviction");
    assert!(local_rep.in_place);
    assert!(!local_rep.re_evicted);
    assert!(local_dir.join("conversations/c1.db").is_file());

    // Codex session refused with exit 2
    let codex_dir = cfg.codex_sessions_dir_path().unwrap();
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("c1.jsonl"),
        "{\"type\":\"session_meta\",\"timestamp\":1700000000,\"payload\":{\"id\":\"codex-1\",\"cwd\":\"/tmp\"}}\n{\"type\":\"message\",\"timestamp\":1700000001,\"payload\":{\"role\":\"user\",\"text\":\"hi\"}}\n",
    )
    .unwrap();
    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Codex),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    let codex_err = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: "codex:codex-1".to_string(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap_err();
    assert_eq!(codex_err.exit_code(), 2);
}

#[test]
fn agy_cli_inplace_restore_real_lsof_sibling_db_check_and_v4_toggle_off_compat() {
    let td = common::TempTestDir::new("agy-inplace-and-toggle");
    let mut cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let old_secs = old_ms / 1000;
    let now_ms = old_ms + 20 * 86_400_000;

    // 1. agy-cli end-to-end + real lsof sibling DB open-handle test
    let uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let agy_root = cfg.agy_cli_dir_path().unwrap();
    let brain_dir = agy_root.join("brain").join(uuid);
    let logs_dir = brain_dir.join(".system_generated/logs");
    fs::create_dir_all(&logs_dir).unwrap();
    fs::create_dir_all(agy_root.join("conversations")).unwrap();
    let sibling_db = agy_root.join("conversations").join(format!("{uuid}.db"));
    create_real_conversation_db(&sibling_db, &[("user", "sibling")]);

    fs::write(
        logs_dir.join("transcript_full.jsonl"),
        "{\"source\":\"USER\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2023-11-14T22:13:20Z\",\"content\":\"hello agy\"}\n{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2023-11-14T22:13:25Z\",\"content\":\"done\"}\n",
    )
    .unwrap();
    fs::write(brain_dir.join("notes.md"), "agy notes").unwrap();
    common::set_file_mtime_epoch_secs(&logs_dir.join("transcript_full.jsonl"), old_secs);
    common::set_file_mtime_epoch_secs(&brain_dir.join("notes.md"), old_secs);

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
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    let agy_sid = format!("agy-cli:{uuid}");
    let p_agy = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::AgyCli),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_agy.pruned, 1);
    assert!(!brain_dir.exists());
    assert!(sibling_db.is_file());

    // Spawn a short-lived child holding an open FD on sibling_db (bounded <= 4s; `exec sleep` avoids grandchild FD leak)
    let ready_marker = td.path.join("fd-ready");
    let script = format!(
        "exec 3< '{}' && touch '{}' && exec sleep 4",
        sibling_db.display(),
        ready_marker.display()
    );
    let child = Command::new("/bin/sh")
        .args(["-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn fd holder");
    let holder = ChildGuard(Some(child));
    let wait_start = Instant::now();
    while !ready_marker.exists() && wait_start.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ready_marker.exists(), "fd holder child became ready");

    // RealProcessChecker MUST detect open handle on sibling DB (or fail closed when lsof is absent on Linux)
    let has_lsof = cfg!(target_os = "macos")
        || Command::new("lsof")
            .arg("-v")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
    let checker = RealProcessChecker;
    let status_busy = checker.check_restore_target_in_use(
        &brain_dir,
        std::slice::from_ref(&sibling_db),
        &[uuid.to_string()],
    );
    if has_lsof {
        assert!(
            matches!(status_busy, UsageStatus::InUse(_)),
            "expected InUse while child holds sibling DB, got {status_busy:?}"
        );
    } else {
        assert!(
            matches!(status_busy, UsageStatus::Unknown(ref msg) if msg.contains("lsof")),
            "missing lsof must fail-closed as Unknown, got {status_busy:?}"
        );
    }
    let err_busy = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: agy_sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &checker,
    )
    .unwrap_err();
    assert_eq!(err_busy.exit_code(), 4);
    assert!(!brain_dir.exists());

    // Terminate holder child and wait cleanly -> sibling DB now free -> restore succeeds!
    drop(holder);
    let free_checker = common::StaticProcessChecker(UsageStatus::Free);
    let active_checker: &dyn ProcessChecker = if has_lsof { &checker } else { &free_checker };
    let rep_agy = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: agy_sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms: session_archive::model::now_epoch_ms(),
        },
        &mut backend,
        &store,
        &cred,
        active_checker,
    )
    .expect("agy-cli in-place restore must succeed once sibling DB is free");
    assert!(rep_agy.in_place);
    assert!(brain_dir.join("notes.md").is_file());
    assert!(!brain_dir.join("manifest.json").exists());

    // 2. v4 with include_orca_resume_state=false synced, then re-enabled -> prune still succeeds!
    cfg.packaging.include_orca_resume_state = false;
    let raw_off = "orca-v4-toggle-off";
    let sid_off = format!("orca:{raw_off}");
    let _ = create_orca_db(&cfg.orca_db_path().unwrap(), raw_off, old_ms, "released");
    let dir_off = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash(raw_off));
    fs::create_dir_all(dir_off.join("brain/c1")).unwrap();
    fs::write(dir_off.join("brain/c1/a.md"), "toggle off").unwrap();
    create_real_conversation_db(&dir_off.join("conversations/c1.db"), &[("u", "off")]);
    common::set_file_mtime_epoch_secs(&dir_off.join("brain/c1/a.md"), old_secs);
    common::set_file_mtime_epoch_secs(&dir_off.join("conversations/c1.db"), old_secs);

    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_off.to_string()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();

    // Now re-enable include_orca_resume_state = true -> prune must use legacy scan for that record!
    cfg.packaging.include_orca_resume_state = true;
    let p_off = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    let item_off = p_off
        .items
        .iter()
        .find(|i| i.session_id == sid_off)
        .unwrap();
    assert_eq!(item_off.action, "pruned");
    assert!(!dir_off.exists());

    // Attempting --in-place on the toggle-off archive must be refused with exit 4
    let err_off = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid_off.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap_err();
    assert_eq!(err_off.exit_code(), 4);

    // Also verify legacy v3 record (policy_version=3) is refused for --in-place (exit 4) with accurate continuity note
    {
        let raw_conn = Connection::open(cfg.index_db_path().unwrap()).unwrap();
        raw_conn
            .execute(
                "UPDATE sessions SET policy_version = 3 WHERE session_id = ?1",
                rusqlite::params![&sid_off],
            )
            .unwrap();
    }
    let err_v3 = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid_off,
            passphrase_file: None,
            no_re_evict: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap_err();
    assert_eq!(err_v3.exit_code(), 4);
    assert!(!dir_off.exists());

    // Silence unused import warning if verify_archive_file is used in future assertions
    let _ = verify_archive_file;
}

#[test]
fn f1_orca_redacted_reordered_wal_restore_sync_unchanged_rebuilds_edits_and_journal_refusal() {
    let td = common::TempTestDir::new("f1-orca-sync-equiv");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let old_secs = old_ms / 1000;
    let now_ms = old_ms + 20 * 86_400_000;
    let raw_id = "orca-f1-equiv-1";
    let sid = format!("orca:{raw_id}");
    let _conn = create_orca_db(&cfg.orca_db_path().unwrap(), raw_id, old_ms, "released");

    let hash = orca_session_dir_hash(raw_id);
    let sess_dir = cfg.orca_agy_sessions_dir_path().unwrap().join(&hash);
    let conv_dir = sess_dir.join("brain/c1");
    fs::create_dir_all(conv_dir.join(".system_generated/logs")).unwrap();

    // Unsorted JSON keys + secret + redacted pbtxt + non-empty WAL
    let fake_secret = format!("sk-proj-{}", "ZzYyXx1234567890".repeat(2));
    fs::write(
        conv_dir.join(".system_generated/logs/transcript_full.jsonl"),
        format!("{{\"z_key\":1,\"a_key\":\"token={fake_secret}\",\"type\":\"USER_INPUT\"}}\n"),
    )
    .unwrap();
    fs::write(
        sess_dir.join("jetski_state.pbtxt"),
        format!("workspace: \"/tmp/ws\"\nsecret_hint: \"{fake_secret}\"\n"),
    )
    .unwrap();
    let db_path = sess_dir.join("conversations/c1.db");
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    create_wal_conversation_db_without_shm(&db_path);
    for p in [
        conv_dir.join(".system_generated/logs/transcript_full.jsonl"),
        sess_dir.join("jetski_state.pbtxt"),
        db_path.clone(),
        wal_path.clone(),
    ] {
        common::set_file_mtime_epoch_secs(&p, old_secs);
    }

    // 1. Sync -> Prune -> Restore --in-place
    let s1 = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(s1.synced, 1);
    let rec_orig = backend.get_record_exact(&sid).unwrap().unwrap();
    let puts_after_s1 = store.put_calls.load(Ordering::SeqCst);

    let p1 = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p1.pruned, 1);

    let restore_now = session_archive::model::now_epoch_ms();
    run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms: restore_now,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();

    // 2. Subsequent sync --dry-run and real sync MUST both be unchanged (0 uploads, same key/fp)
    for dry_run in [true, false] {
        let rep = run_sync_with_deps(
            &cfg,
            &SyncOptions {
                source: Some(SourceKind::Orca),
                session: None,
                older_than_days: None,
                include_open: false,
                no_cloud: false,
                no_evict: false,
                upload_timeout_secs: None,
                upload_batch_size: Some(1),
                limit: None,
                dry_run,
                now_ms: restore_now + 10_000,
            },
            &mut backend,
            &store,
            &cred,
        )
        .unwrap();
        assert_eq!(
            rep.unchanged, 1,
            "dry_run={dry_run} must be unchanged: {rep:?}"
        );
        assert_eq!(rep.synced, 0);
        assert_eq!(store.put_calls.load(Ordering::SeqCst), puts_after_s1);
    }
    let rec_after_unchanged = backend.get_record_exact(&sid).unwrap().unwrap();
    assert_eq!(
        rec_after_unchanged.archive_rel_key,
        rec_orig.archive_rel_key
    );
    assert_eq!(
        rec_after_unchanged.content_fingerprint,
        rec_orig.content_fingerprint
    );

    // 3. Simulate Orca rebuilding excluded builtin/x.md -> snapshot_refreshed (0 uploads) & prunable after quiet window
    fs::create_dir_all(sess_dir.join("builtin")).unwrap();
    fs::write(sess_dir.join("builtin/x.md"), "rebuilt").unwrap();
    let s_ref = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms: restore_now + 20_000,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(s_ref.summary_refreshed, 1);
    assert_eq!(s_ref.items[0].status, "snapshot_refreshed");
    assert_eq!(store.put_calls.load(Ordering::SeqCst), puts_after_s1);

    let p2 = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms: restore_now + 120_000,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p2.pruned, 1);

    // 4. Restore again, then test: (a) hot -journal refuses downgrade; (b) valid new SQLite WAL transaction triggers synced==1!
    run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms: restore_now + 130_000,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();

    // (a) Hot non-empty -journal -> skipped_refuse_downgrade, preserves Full archive
    let journal_path = PathBuf::from(format!("{}-journal", db_path.display()));
    fs::write(&journal_path, b"hot-rollback-journal-bytes").unwrap();
    let s_jrn = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms: restore_now + 140_000,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(s_jrn.skipped, 1);
    assert_eq!(s_jrn.items[0].status, "skipped_refuse_downgrade");
    assert_eq!(
        backend
            .get_record_exact(&sid)
            .unwrap()
            .unwrap()
            .archive_rel_key,
        rec_orig.archive_rel_key
    );
    fs::remove_file(&journal_path).unwrap();

    // (b) Real valid SQLite WAL transaction -> synced==1 uploads new archive
    {
        let scratch = td.path.join("wal-new-tx");
        fs::create_dir_all(&scratch).unwrap();
        let sc_db = scratch.join("c1.db");
        let sc_wal = scratch.join("c1.db-wal");
        fs::copy(&db_path, &sc_db).unwrap();
        let c = Connection::open(&sc_db).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             INSERT INTO steps(seq, role, content) VALUES (99, 'user', 'post-restore-wal-tx');",
        )
        .unwrap();
        let new_db_bytes = fs::read(&sc_db).unwrap();
        let new_wal_bytes = fs::read(&sc_wal).unwrap();
        drop(c);
        fs::write(&db_path, new_db_bytes).unwrap();
        fs::write(&wal_path, new_wal_bytes).unwrap();
    }
    let s_new_wal = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms: restore_now + 150_000,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(
        s_new_wal.synced, 1,
        "valid new WAL tx must upload new archive"
    );
    assert_ne!(
        backend
            .get_record_exact(&sid)
            .unwrap()
            .unwrap()
            .archive_rel_key,
        rec_orig.archive_rel_key
    );
}

#[test]
fn f1_agy_cli_restore_preserves_historical_updated_at_ms_and_quiet_window() {
    let td = common::TempTestDir::new("f1-agy-ts");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let old_secs = old_ms / 1000;
    let now_ms = old_ms + 20 * 86_400_000;
    let uuid = "22222222-3333-4444-5555-666666666666";
    let sid = format!("agy-cli:{uuid}");
    let agy_root = cfg.agy_cli_dir_path().unwrap();
    let brain_dir = agy_root.join("brain").join(uuid);
    let logs_dir = brain_dir.join(".system_generated/logs");
    fs::create_dir_all(&logs_dir).unwrap();
    fs::write(
        logs_dir.join("transcript_full.jsonl"),
        "{\"source\":\"USER\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2023-11-14T22:13:20Z\",\"content\":\"hi\"}\n{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2023-11-14T22:13:25Z\",\"content\":\"bye\"}\n",
    )
    .unwrap();
    fs::write(brain_dir.join("notes.md"), "historical agy note\n").unwrap();
    common::set_file_mtime_epoch_secs(&logs_dir.join("transcript_full.jsonl"), old_secs);
    common::set_file_mtime_epoch_secs(&brain_dir.join("notes.md"), old_secs);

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
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    let rec_orig = backend.get_record_exact(&sid).unwrap().unwrap();
    let orig_updated_at = rec_orig.updated_at_ms;
    assert_eq!(rec_orig.source_snapshot.updated_at_ms, orig_updated_at);
    let puts_after_s1 = store.put_calls.load(Ordering::SeqCst);

    let p1 = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::AgyCli),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p1.pruned, 1);

    let restore_now = session_archive::model::now_epoch_ms();
    assert!(restore_now > orig_updated_at + 86_400_000);
    run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms: restore_now,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();

    // Within 60s quiet window -> prune MUST still refuse with recent_write_within_60s (mtime untouched!)
    let p_quiet = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::AgyCli),
            allow_recent: false,
            apply: true,
            now_ms: restore_now + 5_000,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_quiet.pruned, 0);
    assert_eq!(
        p_quiet.items[0].skip_reason.as_deref(),
        Some("recent_write_within_60s")
    );

    // sync --dry-run and real sync MUST both be unchanged and preserve historical updated_at_ms!
    for dry_run in [true, false] {
        let rep = run_sync_with_deps(
            &cfg,
            &SyncOptions {
                source: Some(SourceKind::AgyCli),
                session: None,
                older_than_days: None,
                include_open: false,
                no_cloud: false,
                no_evict: false,
                upload_timeout_secs: None,
                upload_batch_size: Some(1),
                limit: None,
                dry_run,
                now_ms: restore_now + 10_000,
            },
            &mut backend,
            &store,
            &cred,
        )
        .unwrap();
        assert_eq!(rep.unchanged, 1, "dry_run={dry_run}: {rep:?}");
        assert_eq!(rep.synced, 0);
        assert_eq!(store.put_calls.load(Ordering::SeqCst), puts_after_s1);
    }
    let rec_preserved = backend.get_record_exact(&sid).unwrap().unwrap();
    assert_eq!(rec_preserved.updated_at_ms, orig_updated_at);
    assert_eq!(rec_preserved.source_snapshot.updated_at_ms, orig_updated_at);
    assert_eq!(rec_preserved.archive_rel_key, rec_orig.archive_rel_key);

    // Modify file inside brain/<uuid> -> sync MUST upload new archive & advance updated_at_ms!
    fs::write(brain_dir.join("notes.md"), "edited after restore\n").unwrap();
    let s_edit = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms: restore_now + 20_000,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(s_edit.synced, 1);
    let rec_edited = backend.get_record_exact(&sid).unwrap().unwrap();
    assert_ne!(rec_edited.archive_rel_key, rec_orig.archive_rel_key);
    assert!(rec_edited.updated_at_ms > orig_updated_at);
}

#[test]
fn f1_pruned_reappeared_bijection_and_index_failure_reconcile() {
    let td = common::TempTestDir::new("f1-pruned-reconcile");
    let mut cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let old_secs = old_ms / 1000;
    let now_ms = old_ms + 20 * 86_400_000;

    // Case 1: Orca redacted + merged WAL + mark_restored_in_place fails -> dry_run=would_sync (0 remote), real sync=snapshot_refreshed (0 puts)
    let raw_wal = "orca-f1-reconcile-wal";
    let sid_wal = format!("orca:{raw_wal}");
    let _c1 = create_orca_db(&cfg.orca_db_path().unwrap(), raw_wal, old_ms, "released");
    let dir_wal = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash(raw_wal));
    fs::create_dir_all(dir_wal.join("brain/c1")).unwrap();
    let secret = format!("sk-proj-{}", "AaBbCc1234567890".repeat(2));
    fs::write(dir_wal.join("brain/c1/note.md"), format!("key={secret}\n")).unwrap();
    create_wal_conversation_db_without_shm(&dir_wal.join("conversations/c1.db"));
    for p in [
        dir_wal.join("brain/c1/note.md"),
        dir_wal.join("conversations/c1.db"),
        dir_wal.join("conversations/c1.db-wal"),
    ] {
        common::set_file_mtime_epoch_secs(&p, old_secs);
    }
    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_wal.to_string()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    let orig_wal = backend.get_record_exact(&sid_wal).unwrap().unwrap();
    run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();

    let mut fail_be = FailingMarkRestoredBackend {
        inner: backend,
        fail_with_sqlite: true,
    };
    let _ = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid_wal.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms,
        },
        &mut fail_be,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap_err();
    backend = fail_be.inner;
    assert_eq!(
        backend
            .get_record_exact(&sid_wal)
            .unwrap()
            .unwrap()
            .lifecycle_state,
        LifecycleState::Pruned
    );

    // Cloud dry-run: zero query_remote_status & zero fetch_to_temp -> "would_sync"
    let q_before = store.query_remote_calls.load(Ordering::SeqCst);
    let f_before = store.fetch_calls.load(Ordering::SeqCst);
    let p_before = store.put_calls.load(Ordering::SeqCst);
    let dry_rep = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(sid_wal.clone()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(dry_rep.items[0].status, "would_sync");
    assert_eq!(store.query_remote_calls.load(Ordering::SeqCst), q_before);
    assert_eq!(store.fetch_calls.load(Ordering::SeqCst), f_before);

    // Real sync: reconciles via manifest bijection, 0 put_staged, preserves key & fp!
    let real_rep = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(sid_wal.clone()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(real_rep.synced, 0);
    assert_eq!(real_rep.summary_refreshed, 1);
    assert_eq!(real_rep.items[0].status, "snapshot_refreshed");
    assert_eq!(store.put_calls.load(Ordering::SeqCst), p_before);
    let rec_wal_after = backend.get_record_exact(&sid_wal).unwrap().unwrap();
    assert_eq!(rec_wal_after.lifecycle_state, LifecycleState::Archived);
    assert_eq!(rec_wal_after.archive_rel_key, orig_wal.archive_rel_key);
    assert_eq!(
        rec_wal_after.content_fingerprint,
        orig_wal.content_fingerprint
    );

    // Case 2: AgyCli mark_restored_in_place fails -> sync reconciles preserving historical updated_at_ms & 0 puts
    let agy_uuid = "33333333-4444-5555-6666-777777777777";
    let agy_sid = format!("agy-cli:{agy_uuid}");
    let agy_dir = cfg.agy_cli_dir_path().unwrap().join("brain").join(agy_uuid);
    fs::create_dir_all(agy_dir.join(".system_generated/logs")).unwrap();
    fs::write(
        agy_dir.join(".system_generated/logs/transcript_full.jsonl"),
        "{\"source\":\"USER\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2023-11-14T22:13:20Z\",\"content\":\"hi\"}\n{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2023-11-14T22:13:25Z\",\"content\":\"ok\"}\n",
    )
    .unwrap();
    common::set_file_mtime_epoch_secs(
        &agy_dir.join(".system_generated/logs/transcript_full.jsonl"),
        old_secs,
    );
    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: Some(agy_uuid.to_string()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    let orig_agy = backend.get_record_exact(&agy_sid).unwrap().unwrap();
    run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::AgyCli),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    let mut fail_be2 = FailingMarkRestoredBackend {
        inner: backend,
        fail_with_sqlite: true,
    };
    let _ = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: agy_sid.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms: session_archive::model::now_epoch_ms(),
        },
        &mut fail_be2,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap_err();
    backend = fail_be2.inner;
    let p_agy_before = store.put_calls.load(Ordering::SeqCst);
    let agy_sync = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: Some(agy_sid.clone()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms: session_archive::model::now_epoch_ms(),
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(agy_sync.synced, 0);
    assert_eq!(agy_sync.summary_refreshed, 1);
    assert_eq!(store.put_calls.load(Ordering::SeqCst), p_agy_before);
    let rec_agy_after = backend.get_record_exact(&agy_sid).unwrap().unwrap();
    assert_eq!(rec_agy_after.lifecycle_state, LifecycleState::Archived);
    assert_eq!(rec_agy_after.updated_at_ms, orig_agy.updated_at_ms);
    assert_eq!(rec_agy_after.archive_rel_key, orig_agy.archive_rel_key);

    // Case 3: Same fingerprint + extra excluded builtin/x.md on Pruned dir -> bijection rejects shortcut -> synced==1!
    let raw_ex = "orca-f1-extra-excluded";
    let sid_ex = format!("orca:{raw_ex}");
    let _c2 = create_orca_db(&cfg.orca_db_path().unwrap(), raw_ex, old_ms, "released");
    let dir_ex = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash(raw_ex));
    fs::create_dir_all(dir_ex.join("brain/c1")).unwrap();
    fs::write(dir_ex.join("brain/c1/a.md"), "plain").unwrap();
    create_real_conversation_db(&dir_ex.join("conversations/c1.db"), &[("u", "1")]);
    common::set_file_mtime_epoch_secs(&dir_ex.join("brain/c1/a.md"), old_secs);
    common::set_file_mtime_epoch_secs(&dir_ex.join("conversations/c1.db"), old_secs);
    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_ex.to_string()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    let mut fail_be3 = FailingMarkRestoredBackend {
        inner: backend,
        fail_with_sqlite: true,
    };
    let _ = run_restore_in_place_with_deps(
        &cfg,
        &InPlaceRestoreOptions {
            session_id: sid_ex.clone(),
            passphrase_file: None,
            no_re_evict: false,
            now_ms,
        },
        &mut fail_be3,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap_err();
    backend = fail_be3.inner;
    // Inject extra excluded file (same fingerprint!) -> bijection must reject shortcut -> synced == 1
    fs::create_dir_all(dir_ex.join("builtin")).unwrap();
    fs::write(dir_ex.join("builtin/x.md"), "extra-excluded").unwrap();
    let ex_sync = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(sid_ex.clone()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(
        ex_sync.synced, 1,
        "extra excluded file on Pruned reappeared dir must bypass shortcut and re-sync"
    );

    // Case 4: Same fingerprint Orca archive WITHOUT conversations/*.db (include_orca_resume_state=false) -> layout check rejects shortcut -> synced==1!
    cfg.packaging.include_orca_resume_state = false;
    let raw_nodb = "orca-f1-no-conv-db";
    let sid_nodb = format!("orca:{raw_nodb}");
    let _c3 = create_orca_db(&cfg.orca_db_path().unwrap(), raw_nodb, old_ms, "released");
    let dir_nodb = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash(raw_nodb));
    fs::create_dir_all(dir_nodb.join("brain/c1")).unwrap();
    fs::write(dir_nodb.join("brain/c1/a.md"), "brain-only").unwrap();
    common::set_file_mtime_epoch_secs(&dir_nodb.join("brain/c1/a.md"), old_secs);
    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_nodb.to_string()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    // Recreate exact brain/ (same fingerprint) on disk while record is Pruned
    fs::create_dir_all(dir_nodb.join("brain/c1")).unwrap();
    fs::write(dir_nodb.join("brain/c1/a.md"), "brain-only").unwrap();
    common::set_file_mtime_epoch_secs(&dir_nodb.join("brain/c1/a.md"), old_secs);
    let nodb_sync = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(sid_nodb),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(
        nodb_sync.synced, 1,
        "Orca Pruned reappeared archive without conversations/*.db must reject shortcut and re-sync"
    );
}

#[test]
fn f2_real_cli_subprocess_shell_pipe_node_shim_and_non_ancestor_busy_refusal() {
    use std::io::Read;

    let has_lsof = cfg!(target_os = "macos")
        || Command::new("lsof")
            .arg("-v")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
    if !has_lsof {
        // Minimal Linux container without lsof cannot pass RealProcessChecker; unit tests cover ps parsing.
        return;
    }

    let bin = env!("CARGO_BIN_EXE_session-archive");
    let td = common::TempTestDir::new("f2-cli-subproc");
    let cfg = common::make_test_config(&td.path, "local");
    let cred = common::setup_passphrase(&cfg);
    let cfg_path = td.path.join("cfg.json");
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    let local_store = LocalArchiveStore::new(cfg.local_archive_dir_path().unwrap());
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();

    let old_ms: i64 = 1_700_000_000_000;
    let old_secs = old_ms / 1000;
    let now_ms = old_ms + 20 * 86_400_000;

    let u1 = "44444444-5555-6666-7777-888888888881";
    let u2 = "44444444-5555-6666-7777-888888888882";
    let u3 = "44444444-5555-6666-7777-888888888883";

    for u in [u1, u2, u3] {
        let bdir = cfg.agy_cli_dir_path().unwrap().join("brain").join(u);
        fs::create_dir_all(bdir.join(".system_generated/logs")).unwrap();
        fs::write(
            bdir.join(".system_generated/logs/transcript_full.jsonl"),
            "{\"source\":\"USER\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2023-11-14T22:13:20Z\",\"content\":\"cli f2\"}\n{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2023-11-14T22:13:25Z\",\"content\":\"done\"}\n",
        )
        .unwrap();
        fs::write(bdir.join("notes.md"), format!("notes for {u}\n")).unwrap();
        common::set_file_mtime_epoch_secs(
            &bdir.join(".system_generated/logs/transcript_full.jsonl"),
            old_secs,
        );
        common::set_file_mtime_epoch_secs(&bdir.join("notes.md"), old_secs);
    }

    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: true,
            no_evict: true,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &local_store,
        &cred,
    )
    .unwrap();
    for u in [u1, u2, u3] {
        let sid = format!("agy-cli:{u}");
        backend.mark_pruned(&sid, now_ms, 100).unwrap();
        fs::remove_dir_all(cfg.agy_cli_dir_path().unwrap().join("brain").join(u)).unwrap();
    }
    drop(backend);

    // Verify with ps probe that `/bin/sh -o pipefail -c "... | /bin/cat"` keeps parent /bin/sh alive in process table
    let probe = Command::new("/bin/sh")
        .args([
            "-o",
            "pipefail",
            "-c",
            "ps -axo pid=,ppid=,args= | grep -F 'pipefail' | /bin/cat",
        ])
        .output()
        .expect("ps probe");
    assert!(
        probe.status.success() && String::from_utf8_lossy(&probe.stdout).contains("pipefail"),
        "parent /bin/sh must remain alive when trailing pipe is present"
    );

    // 1. Live parent `/bin/sh -o pipefail -c "'<bin>' restore '<sid1>' --in-place ... | /bin/cat"` -> exit 0!
    let sid1 = format!("agy-cli:{u1}");
    let shell_cmd1 = format!(
        "'{}' restore '{}' --in-place --config '{}' --json | /bin/cat",
        bin,
        sid1,
        cfg_path.display()
    );
    let out1 = Command::new("/bin/sh")
        .args(["-o", "pipefail", "-c", &shell_cmd1])
        .output()
        .expect("run sh pipe restore");
    assert!(
        out1.status.success(),
        "shell-wrapped restore --in-place must succeed: status={:?} stdout={} stderr={}",
        out1.status.code(),
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(
        cfg.agy_cli_dir_path()
            .unwrap()
            .join("brain")
            .join(u1)
            .join("notes.md")
            .is_file()
    );

    // 2. Real Node shim path (when node is installed): lock MOCHAN_SKILLS_BIN_DIR to compiled bin parent dir!
    let has_node = Command::new("node")
        .arg("-v")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if has_node {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let bin_dir = Path::new(bin).parent().unwrap();
        let manifest_mjs = repo_root.join("cli/lib/manifest.mjs");
        let platform_mjs = repo_root.join("cli/lib/platform.mjs");
        let shim_mjs = repo_root.join("cli/shims/session-archive.mjs");

        // Assert resolveBinaryPath('session-archive', ...) resolves via env-override to this compiled bin
        let check_js = format!(
            "import {{ DEFAULT_PKG_ROOT, loadManifest, loadPackageMeta }} from '{}'; \
             import {{ getPlatformKey, resolveBinaryPath }} from '{}'; \
             const manifest = loadManifest(DEFAULT_PKG_ROOT); \
             const pkg = loadPackageMeta(DEFAULT_PKG_ROOT); \
             const r = resolveBinaryPath('session-archive', {{ pkgRoot: DEFAULT_PKG_ROOT, pkgVersion: pkg.version, manifest, platformKey: getPlatformKey(process.env, process), env: process.env, requireExec: true }}); \
             console.log(JSON.stringify(r));",
            manifest_mjs.display(),
            platform_mjs.display()
        );
        let check_out = Command::new("node")
            .args(["--input-type=module", "-e", &check_js])
            .env("MOCHAN_SKILLS_BIN_DIR", bin_dir)
            .output()
            .expect("check resolveBinaryPath");
        assert!(
            check_out.status.success(),
            "resolveBinaryPath probe failed: stderr={}",
            String::from_utf8_lossy(&check_out.stderr)
        );
        let resolved: serde_json::Value =
            serde_json::from_slice(&check_out.stdout).expect("json from resolveBinaryPath");
        assert_eq!(resolved["ok"], true, "resolved={resolved}");
        assert_eq!(resolved["source"], "env-override", "resolved={resolved}");
        assert_eq!(
            fs::canonicalize(resolved["path"].as_str().unwrap()).unwrap(),
            fs::canonicalize(bin).unwrap()
        );

        let sid3 = format!("agy-cli:{u3}");
        let shim_out = Command::new("node")
            .args([
                shim_mjs.to_str().unwrap(),
                "restore",
                &sid3,
                "--in-place",
                "--config",
                cfg_path.to_str().unwrap(),
                "--json",
            ])
            .env("MOCHAN_SKILLS_BIN_DIR", bin_dir)
            .output()
            .expect("run node shim restore");
        assert!(
            shim_out.status.success(),
            "node shim restore --in-place must succeed: status={:?} stdout={} stderr={}",
            shim_out.status.code(),
            String::from_utf8_lossy(&shim_out.stdout),
            String::from_utf8_lossy(&shim_out.stderr)
        );
        assert!(
            cfg.agy_cli_dir_path()
                .unwrap()
                .join("brain")
                .join(u3)
                .join("notes.md")
                .is_file()
        );
    }

    // 3. Non-ancestor resident process holding <u2> in argv (`read _` is a shell builtin -> zero grandchild)
    let mut blocker = Command::new("/bin/sh")
        .args(["-c", "printf 'R'; read _", "--", u2])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn non-ancestor blocker");
    let mut stdout = blocker.stdout.take().unwrap();
    let mut ready = [0u8; 1];
    stdout.read_exact(&mut ready).expect("blocker ready byte");
    let _blocker_guard = ChildGuard(Some(blocker));

    let sid2 = format!("agy-cli:{u2}");
    let shell_cmd2 = format!(
        "'{}' restore '{}' --in-place --config '{}' | /bin/cat",
        bin,
        sid2,
        cfg_path.display()
    );
    let out2 = Command::new("/bin/sh")
        .args(["-o", "pipefail", "-c", &shell_cmd2])
        .output()
        .expect("run sh pipe restore with non-ancestor blocker");
    drop(_blocker_guard);

    assert_eq!(
        out2.status.code(),
        Some(4),
        "non-ancestor process referencing {u2} must refuse restore with exit 4: stdout={} stderr={}",
        String::from_utf8_lossy(&out2.stdout),
        String::from_utf8_lossy(&out2.stderr)
    );
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        stderr2.contains("in use") || stderr2.contains("session token"),
        "stderr must explain process-in-use refusal: {stderr2}"
    );
    assert!(
        !cfg.agy_cli_dir_path()
            .unwrap()
            .join("brain")
            .join(u2)
            .exists()
    );
}
