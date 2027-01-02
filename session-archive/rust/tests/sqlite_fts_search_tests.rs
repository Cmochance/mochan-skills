mod common;

use std::fs;

use session_archive::index_sqlite::{SqliteFtsBackend, open_search_backend};
use session_archive::model::{
    ArchiveRecord, Completeness, INDEX_VERSION, LifecycleState, POLICY_VERSION, SearchBackend,
    SearchQuery, SessionChunk, SessionMeta, SourceKind, SourceSnapshot,
};

fn sample_meta_and_record(
    session_id: &str,
    raw_id: &str,
    provider: &str,
    workspace: &str,
    updated_at_ms: i64,
) -> (SessionMeta, ArchiveRecord) {
    let meta = SessionMeta {
        session_id: session_id.to_string(),
        source: SourceKind::Orca,
        raw_id: raw_id.to_string(),
        provider: provider.to_string(),
        title: format!("Title for {raw_id}"),
        workspace: workspace.to_string(),
        workspace_path_known: true,
        created_at_ms: updated_at_ms - 10_000,
        updated_at_ms,
        is_open_or_active: false,
        content_fingerprint: format!("fp-{raw_id}"),
        completeness: Completeness::Full,
        redaction_count: 0,
        local_source_bytes: 1234,
        source_snapshot: SourceSnapshot::default(),
    };
    let rec = ArchiveRecord {
        session_id: session_id.to_string(),
        source: SourceKind::Orca,
        raw_id: raw_id.to_string(),
        provider: provider.to_string(),
        title: meta.title.clone(),
        workspace: workspace.to_string(),
        workspace_path_known: true,
        created_at_ms: meta.created_at_ms,
        updated_at_ms,
        summary_synced_updated_at_ms: updated_at_ms,
        is_open_at_sync: false,
        content_fingerprint: meta.content_fingerprint.clone(),
        completeness: Completeness::Full,
        lifecycle_state: LifecycleState::Archived,
        policy_version: POLICY_VERSION,
        index_version: INDEX_VERSION,
        credential_id: "pp_v1:00000000000000000000000000000000".to_string(),
        chunk_count: 3,
        redaction_count: 0,
        archive_rel_key: format!("2026-10/orca-{raw_id}.tar.zst.age"),
        archive_sha256: "a".repeat(64),
        archive_bytes: 512,
        archive_store_kind: "google_drive_stream".to_string(),
        archive_root_id: "0123456789abcdef".to_string(),
        cloud_uploaded: true,
        cloud_evicted: true,
        local_source_bytes: 1234,
        local_pruned_at_ms: None,
        synced_at_ms: updated_at_ms,
        source_snapshot: SourceSnapshot::default(),
    };
    (meta, rec)
}

#[test]
fn fts5_hybrid_search_cjk_english_error_codes_filters_and_show_bounds() {
    let td = common::TempTestDir::new("fts5");
    let db = td.path.join("index.sqlite");
    let mut backend = SqliteFtsBackend::open(&db).expect("open sqlite");

    let t1 = 1_750_000_000_000i64;
    let t2 = 1_760_000_000_000i64;
    let (m1, r1) =
        sample_meta_and_record("orca:s1", "s1", "antigravity", "/repo/mochan-skills", t1);
    let chunks1 = vec![
        SessionChunk {
            seq: 0,
            kind: "message".to_string(),
            role: "user".to_string(),
            created_at_ms: t1,
            text: "请帮我排查热分层归档引擎的借用检查器报错 error[E0382]".to_string(),
        },
        SessionChunk {
            seq: 1,
            kind: "tool-call".to_string(),
            role: "tool".to_string(),
            created_at_ms: t1 + 100,
            text: "path /Users/dev/src/crypto_pack.rs:42 CHX-169 failed".to_string(),
        },
        SessionChunk {
            seq: 2,
            kind: "message".to_string(),
            role: "assistant".to_string(),
            created_at_ms: t1 + 200,
            text: "已修复归档流程".to_string(),
        },
    ];
    backend.commit_synced_session(&m1, &chunks1, &r1).unwrap();

    let (m2, r2) = sample_meta_and_record("orca:s2", "s2", "codex", "/repo/other-app", t2);
    let chunks2 = vec![SessionChunk {
        seq: 0,
        kind: "message".to_string(),
        role: "user".to_string(),
        created_at_ms: t2,
        text: "unrelated frontend CSS topic CHX-169".to_string(),
    }];
    backend.commit_synced_session(&m2, &chunks2, &r2).unwrap();

    // CJK phrase search
    let hits_cjk = backend
        .search(&SearchQuery {
            query: "归档引擎".to_string(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits_cjk.len(), 1);
    assert_eq!(hits_cjk[0].session_id, "orca:s1");

    // Error code + punctuation path search (zero FTS syntax error!)
    let hits_err = backend
        .search(&SearchQuery {
            query: "E0382".to_string(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits_err.len(), 1);

    let hits_path = backend
        .search(&SearchQuery {
            query: "src/crypto_pack.rs:42".to_string(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits_path.len(), 1);
    assert_eq!(hits_path[0].kind, "tool-call");

    // Filters: provider, workspace, kind, since
    let hits_filtered = backend
        .search(&SearchQuery {
            query: "CHX-169".to_string(),
            provider: Some("codex".to_string()),
            workspace: Some("other-app".to_string()),
            kind: Some("message".to_string()),
            since_ms: Some(t1 + 1_000_000),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits_filtered.len(), 1);
    assert_eq!(hits_filtered[0].session_id, "orca:s2");

    // show bounds + kind filter
    let det = backend
        .get_session("s1", Some("message"), 1)
        .unwrap()
        .expect("found by bare raw_id");
    assert_eq!(det.total_chunk_count, 2);
    assert_eq!(det.returned_chunk_count, 1);
    assert!(det.truncated);

    // Out-of-bounds max-chunks via CLI -> exit code 2
    let cfg = common::make_test_config(&td.path, "local");
    let cfg_path = td.path.join("cfg.json");
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    let err_zero = session_archive::cli::run_cli(&[
        "show".to_string(),
        "orca:s1".to_string(),
        "--config".to_string(),
        cfg_path.to_string_lossy().into_owned(),
        "--max-chunks".to_string(),
        "0".to_string(),
    ])
    .unwrap_err();
    assert_eq!(err_zero.exit_code(), 2);

    let err_high = session_archive::cli::run_cli(&[
        "show".to_string(),
        "orca:s1".to_string(),
        "--config".to_string(),
        cfg_path.to_string_lossy().into_owned(),
        "--max-chunks".to_string(),
        "501".to_string(),
    ])
    .unwrap_err();
    assert_eq!(err_high.exit_code(), 2);
}

#[test]
fn pg_hybrid_stub_exits_2_with_pg_hybrid_not_configured() {
    let td = common::TempTestDir::new("pg-stub");
    let mut cfg = common::make_test_config(&td.path, "local");
    cfg.search_backend.kind = "pg_hybrid".to_string();
    let backend = open_search_backend(&cfg).expect("stub opens");
    let err = backend.stats().unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert_eq!(err.kind_str(), "pg_hybrid_not_configured");
}

#[test]
fn f4_f7_f9_unicode_case_snippet_symlink_db_and_corrupt_search_propagate_errors() {
    use std::os::unix::fs::symlink;
    let td = common::TempTestDir::new("f4-f7-f9");
    let db = td.path.join("index.sqlite");
    let mut backend = SqliteFtsBackend::open(&db).expect("open sqlite");

    let t = 1_760_000_000_000i64;
    let (m, r) = sample_meta_and_record("orca:uni", "uni", "antigravity", "/repo/u", t);
    let chunks = vec![SessionChunk {
        seq: 0,
        kind: "message".to_string(),
        role: "user".to_string(),
        created_at_ms: t,
        text: "İ中 and İİİİfoo and ẞ中 and K中".to_string(),
    }];
    backend.commit_synced_session(&m, &chunks, &r).unwrap();

    // Must not panic on lowercase length-expanding (İ) or length-shrinking (ẞ/K) chars!
    let h1 = backend
        .search(&SearchQuery {
            query: "foo".to_string(),
            limit: 5,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(h1.len(), 1);
    assert!(h1[0].snippet.contains("foo"));

    let h2 = backend
        .search(&SearchQuery {
            query: "中".to_string(),
            limit: 5,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(h2.len(), 1);
    assert!(h2[0].snippet.contains('中'));

    // F7: Symlink index_db_path or -wal/-shm must fail with exit code 4
    let real_target = td.path.join("real.sqlite");
    fs::write(&real_target, b"").unwrap();
    let sym_db = td.path.join("sym.sqlite");
    symlink(&real_target, &sym_db).unwrap();
    let err_sym = SqliteFtsBackend::open(&sym_db)
        .err()
        .expect("must reject symlink db");
    assert_eq!(err_sym.exit_code(), 4);

    let db_with_sym_wal = td.path.join("waltest.sqlite");
    let wal_link = td.path.join("waltest.sqlite-wal");
    symlink(&real_target, &wal_link).unwrap();
    let err_wal = SqliteFtsBackend::open(&db_with_sym_wal)
        .err()
        .expect("must reject symlink -wal");
    assert_eq!(err_wal.exit_code(), 4);

    // F9: Dropping chunks table -> search MUST propagate Sqlite error (exit 1), not Ok(vec![])!
    drop(backend);
    let raw_conn = rusqlite::Connection::open(&db).unwrap();
    raw_conn
        .execute_batch("DROP TABLE chunks_fts; DROP TABLE chunks;")
        .unwrap();
    drop(raw_conn);
    let broken_backend = SqliteFtsBackend::open(&db).unwrap();
    // Re-open recreates tables; so drop AFTER open:
    let raw_conn2 = rusqlite::Connection::open(&db).unwrap();
    raw_conn2
        .execute_batch("DROP TABLE chunks_fts; DROP TABLE chunks;")
        .unwrap();
    drop(raw_conn2);
    let err_search = broken_backend
        .search(&SearchQuery {
            query: "foo".to_string(),
            limit: 5,
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err_search.exit_code(), 1);
}

#[test]
fn f9_local_root_id_restore_and_re_evict_false_reporting() {
    use session_archive::pipeline::{
        RestoreOptions, SyncOptions, run_restore_with_deps, run_sync_with_deps,
    };

    let td = common::TempTestDir::new("f9-root-evict");
    let cfg = common::make_test_config(&td.path, "local");
    let cred = common::setup_passphrase(&cfg);
    let cfg_path = td.path.join("cfg.json");
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    // Create two agy-cli sessions: one synced normally (archive_dir), one synced `--no-cloud` (local_archive_dir)
    let u1 = "10101010-1010-1010-1010-101010101010";
    let u2 = "20202020-2020-2020-2020-202020202020";
    for u in [u1, u2] {
        let logs = cfg
            .agy_cli_dir_path()
            .unwrap()
            .join("brain")
            .join(u)
            .join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            logs.join("transcript_full.jsonl"),
            "{\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":1700000000000,\"content\":\"hi\"}\n",
        )
        .unwrap();
    }

    session_archive::cli::run_cli(&[
        "sync".to_string(),
        "--config".to_string(),
        cfg_path.to_string_lossy().into_owned(),
        "--session".to_string(),
        u1.to_string(),
    ])
    .expect("sync normal local archive_dir");
    session_archive::cli::run_cli(&[
        "sync".to_string(),
        "--config".to_string(),
        cfg_path.to_string_lossy().into_owned(),
        "--session".to_string(),
        u2.to_string(),
        "--no-cloud".to_string(),
    ])
    .expect("sync --no-cloud local_archive_dir");

    // Both MUST restore cleanly via CLI by matching archive_root_id!
    for u in [u1, u2] {
        let out = session_archive::cli::run_cli(&[
            "restore".to_string(),
            u.to_string(),
            "--config".to_string(),
            cfg_path.to_string_lossy().into_owned(),
            "--verify-only".to_string(),
            "--json".to_string(),
        ])
        .expect("restore verify-only by root_id");
        assert!(out.contains("\"verify_only\": true"));
    }

    // MockCloudStore with evict_succeeds=false -> BOTH verify_only and full restore report re_evicted == false!
    let cfg_cloud = common::make_test_config(&td.path, "google_drive_stream");
    let mut backend = SqliteFtsBackend::open(&td.path.join("cloud-idx.sqlite")).unwrap();
    let mut store = common::MockCloudStore::new(td.path.join("cloud-root-2"));
    store.evict_succeeds = false;
    run_sync_with_deps(
        &cfg_cloud,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: Some(u1.to_string()),
            older_than_days: None,
            include_open: true,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms: 1_700_100_000_000,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();

    let vrep = run_restore_with_deps(
        &cfg_cloud,
        &RestoreOptions {
            session_id: format!("agy-cli:{u1}"),
            passphrase_file: None,
            out_dir: None,
            no_re_evict: false,
            verify_only: true,
        },
        &backend,
        &store,
        &cred,
    )
    .unwrap();
    assert!(
        !vrep.re_evicted,
        "verify_only must report real re_evicted=false"
    );

    let rrep = run_restore_with_deps(
        &cfg_cloud,
        &RestoreOptions {
            session_id: format!("agy-cli:{u1}"),
            passphrase_file: None,
            out_dir: Some(td.path.join("out-evict-false")),
            no_re_evict: false,
            verify_only: false,
        },
        &backend,
        &store,
        &cred,
    )
    .unwrap();
    assert!(
        !rrep.re_evicted,
        "full restore must report real re_evicted=false"
    );
}

#[test]
fn chx227_v1_to_v2_migration_match_compact_reopen_and_tx_rollback() {
    let td = common::TempTestDir::new("chx227-v1-migrate");
    let db = td.path.join("index.sqlite");

    // Manually construct an authentic v1 database (chunks.fts_text + external-content chunks_fts + no index_version)
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO schema_meta(key, value) VALUES ('schema_version', '1');
             CREATE TABLE sessions (
                 session_id TEXT PRIMARY KEY,
                 source TEXT NOT NULL,
                 raw_id TEXT NOT NULL,
                 provider TEXT NOT NULL,
                 title TEXT NOT NULL,
                 workspace TEXT NOT NULL,
                 workspace_path_known INTEGER NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 updated_at_ms INTEGER NOT NULL,
                 summary_synced_updated_at_ms INTEGER NOT NULL,
                 is_open_at_sync INTEGER NOT NULL,
                 content_fingerprint TEXT NOT NULL,
                 completeness TEXT NOT NULL,
                 lifecycle_state TEXT NOT NULL,
                 policy_version INTEGER NOT NULL,
                 credential_id TEXT NOT NULL,
                 chunk_count INTEGER NOT NULL,
                 redaction_count INTEGER NOT NULL,
                 archive_rel_key TEXT NOT NULL,
                 archive_sha256 TEXT NOT NULL,
                 archive_bytes INTEGER NOT NULL,
                 archive_store_kind TEXT NOT NULL,
                 archive_root_id TEXT NOT NULL,
                 cloud_uploaded INTEGER NOT NULL,
                 cloud_evicted INTEGER NOT NULL,
                 local_source_bytes INTEGER NOT NULL,
                 local_pruned_at_ms INTEGER,
                 synced_at_ms INTEGER NOT NULL,
                 source_snapshot_json TEXT NOT NULL
             );
             CREATE TABLE chunks (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
                 seq INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 role TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 text TEXT NOT NULL,
                 fts_text TEXT NOT NULL
             );
             CREATE VIRTUAL TABLE chunks_fts USING fts5(
                 fts_text, content='chunks', content_rowid='id', tokenize='unicode61 remove_diacritics 2'
             );
             CREATE TRIGGER chunks_ai AFTER INSERT ON chunks BEGIN
                 INSERT INTO chunks_fts(rowid, fts_text) VALUES (new.id, new.fts_text);
             END;
             CREATE TRIGGER chunks_ad AFTER DELETE ON chunks BEGIN
                 INSERT INTO chunks_fts(chunks_fts, rowid, fts_text) VALUES ('delete', old.id, old.fts_text);
             END;
             CREATE TRIGGER chunks_au AFTER UPDATE ON chunks BEGIN
                 INSERT INTO chunks_fts(chunks_fts, rowid, fts_text) VALUES ('delete', old.id, old.fts_text);
                 INSERT INTO chunks_fts(rowid, fts_text) VALUES (new.id, new.fts_text);
             END;",
        )
        .unwrap();

        let snap = serde_json::to_string(&SourceSnapshot::default()).unwrap();
        for (sid, raw, title, ws, body) in [
            (
                "orca:v1-a",
                "v1-a",
                "V1MigrationTitle 归档",
                "/repo/v1-camel-ws",
                "调用 evictUbiquitousItemAtURL 完成中文归档迁移",
            ),
            (
                "orca:v1-b",
                "v1-b",
                "SecondLegacySession",
                "/repo/other-v1",
                "legacy decode_orca_output_blob payload",
            ),
        ] {
            conn.execute(
                "INSERT INTO sessions VALUES (
                    ?1,'orca',?2,'antigravity',?3,?4,1,1700000000000,1700000005000,1700000005000,
                    0,'fp-v1','full','archived',3,'cred',1,0,'k','a',10,'local','r',1,1,100,NULL,1700000005000,?5
                )",
                rusqlite::params![sid, raw, title, ws, snap],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO chunks(session_id, seq, kind, role, created_at_ms, text, fts_text)
                 VALUES (?1, 0, 'message', 'user', 1700000005000, ?2, ?2)",
                rusqlite::params![sid, body],
            )
            .unwrap();
        }
    }

    // Open with v2 backend -> runs idempotent v1->v2 migration
    let mut backend = SqliteFtsBackend::open(&db).expect("migrate v1->v2");

    // Verify schema columns, index_version == 1, needs_vacuum == '1', and direct MATCH counts > 0
    {
        let raw = rusqlite::Connection::open(&db).unwrap();
        let mut stmt = raw.prepare("PRAGMA table_info(chunks)").unwrap();
        let cols: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            !cols.iter().any(|c| c == "fts_text"),
            "chunks.fts_text must be dropped after v1->v2 migration: {cols:?}"
        );
        assert!(
            cols.iter().any(|c| c == "is_index_artifact"),
            "chunks.is_index_artifact must exist after migration: {cols:?}"
        );

        let mut s_stmt = raw.prepare("PRAGMA table_info(sessions)").unwrap();
        let s_cols: Vec<String> = s_stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            s_cols.iter().any(|c| c == "fts_rowid"),
            "sessions.fts_rowid must exist after v1->v2 migration: {s_cols:?}"
        );
        let mut idx_stmt = raw.prepare("PRAGMA index_list(sessions)").unwrap();
        let has_unique_fts_rowid_idx = idx_stmt
            .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .any(|(name, unique)| name == "idx_sessions_fts_rowid" && unique == 1);
        assert!(
            has_unique_fts_rowid_idx,
            "unique index idx_sessions_fts_rowid must exist on sessions(fts_rowid)"
        );
        let null_fts_rowids: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE fts_rowid IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(null_fts_rowids, 0);

        let needs_vac: String = raw
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'needs_vacuum'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(needs_vac, "1");

        let chunk_fts_cnt: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH '\"evict\" AND \"Ubiquitous\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            chunk_fts_cnt > 0,
            "chunks_fts must be backfilled with camelCase tokens"
        );

        let sess_fts_cnt: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM sessions_fts WHERE sessions_fts MATCH '\"Migration\" AND \"Title\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            sess_fts_cnt > 0,
            "sessions_fts must be backfilled with title/workspace tokens"
        );
    }

    let rec_a = backend.get_record_exact("orca:v1-a").unwrap().unwrap();
    assert_eq!(rec_a.index_version, 1);

    // Confirm backend.search uses real FTS5 (score < 0.0), NOT substring fallback!
    let camel_hits = backend
        .search(&SearchQuery {
            query: "evictUbiquitous".to_string(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(camel_hits.len(), 1);
    assert!(
        camel_hits[0].score < 0.0,
        "expected real FTS5 negative bm25 score, got {}",
        camel_hits[0].score
    );

    let title_hits = backend
        .search(&SearchQuery {
            query: "V1MigrationTitle".to_string(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(title_hits.len(), 1);
    assert_eq!(title_hits[0].kind, "meta");
    assert_eq!(title_hits[0].chunk_seq, -1);
    assert!(title_hits[0].score < 0.0);

    // Compact once -> Ok(true); close & reopen -> needs_vacuum=='0' and second compact -> Ok(false)
    assert!(backend.compact_if_needed().unwrap());
    drop(backend);
    let mut backend = SqliteFtsBackend::open(&db).expect("reopen after compact");
    {
        let raw = rusqlite::Connection::open(&db).unwrap();
        let needs_vac: String = raw
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'needs_vacuum'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(needs_vac, "0");
    }
    assert!(!backend.compact_if_needed().unwrap());

    // Transaction rollback atomicity: inject ABORT trigger mid-transaction -> reindex & update_summary rollback cleanly
    {
        let raw = rusqlite::Connection::open(&db).unwrap();
        raw.execute_batch(
            "CREATE TRIGGER test_abort_chunk_insert BEFORE INSERT ON chunks BEGIN
                 SELECT RAISE(ABORT, 'injected mid-tx failure');
             END;",
        )
        .unwrap();
    }
    let (mut m_fail, _) = sample_meta_and_record(
        "orca:v1-a",
        "v1-a",
        "antigravity",
        "/repo/changed-should-rollback",
        1_700_009_999_000,
    );
    m_fail.title = "ShouldRollbackTitle".to_string();
    let new_chunks = vec![SessionChunk {
        seq: 0,
        kind: "message".to_string(),
        role: "user".to_string(),
        created_at_ms: 1_700_009_999_000,
        text: "ShouldRollbackChunk".to_string(),
    }];
    assert!(
        backend
            .reindex_session_preserving_archive(
                &m_fail,
                &new_chunks,
                new_chunks.len(),
                INDEX_VERSION,
                1_700_010_000_000,
            )
            .is_err()
    );
    assert!(
        backend
            .update_summary_only_preserving_archive(&m_fail, &new_chunks, 1_700_010_000_000)
            .is_err()
    );
    {
        let raw = rusqlite::Connection::open(&db).unwrap();
        raw.execute_batch("DROP TRIGGER test_abort_chunk_insert;")
            .unwrap();
    }
    let after_rollback = backend.get_record_exact("orca:v1-a").unwrap().unwrap();
    assert_eq!(after_rollback.title, "V1MigrationTitle 归档");
    assert_eq!(after_rollback.index_version, 1);
    let det_after = backend.get_session("orca:v1-a", None, 20).unwrap().unwrap();
    assert_eq!(det_after.total_chunk_count, 1);
    assert!(
        det_after.chunks[0]
            .text
            .contains("evictUbiquitousItemAtURL")
    );
}

#[test]
fn chx227_contentless_delete_conflict_upsert_and_cascade_delete_zero_residue() {
    let td = common::TempTestDir::new("chx227-conflict-cascade");
    let db = td.path.join("index.sqlite");
    let mut backend = SqliteFtsBackend::open(&db).unwrap();

    let t = 1_760_000_000_000i64;
    let (mut m1, mut r1) =
        sample_meta_and_record("orca:c1", "c1", "antigravity", "/ws/team-red", t);
    m1.title = "AlphaTitleObsolete".to_string();
    r1.title = m1.title.clone();
    let (mut m2, mut r2) =
        sample_meta_and_record("orca:c2", "c2", "codex", "/ws/team-blue", t + 10);
    m2.title = "BetaTitleObsolete".to_string();
    r2.title = m2.title.clone();

    backend
        .commit_synced_session(
            &m1,
            &[SessionChunk {
                seq: 0,
                kind: "message".to_string(),
                role: "user".to_string(),
                created_at_ms: t,
                text: "alphaOldToken body".to_string(),
            }],
            &r1,
        )
        .unwrap();
    backend
        .commit_synced_session(
            &m2,
            &[SessionChunk {
                seq: 0,
                kind: "message".to_string(),
                role: "user".to_string(),
                created_at_ms: t + 10,
                text: "betaOldToken body".to_string(),
            }],
            &r2,
        )
        .unwrap();

    // Alternate ON CONFLICT DO UPDATE on c1 then c2 then c1 (verifying SELECT rowid prevents cross-session corruption)
    m1.title = "AlphaTitleUpdated".to_string();
    r1.title = m1.title.clone();
    backend
        .commit_synced_session(
            &m1,
            &[SessionChunk {
                seq: 0,
                kind: "message".to_string(),
                role: "user".to_string(),
                created_at_ms: t + 20,
                text: "alphaMidToken body".to_string(),
            }],
            &r1,
        )
        .unwrap();

    m2.title = "BetaTitleUpdated".to_string();
    r2.title = m2.title.clone();
    backend
        .commit_synced_session(
            &m2,
            &[SessionChunk {
                seq: 0,
                kind: "message".to_string(),
                role: "user".to_string(),
                created_at_ms: t + 30,
                text: "betaKeepToken body".to_string(),
            }],
            &r2,
        )
        .unwrap();

    m1.title = "AlphaTitleFinal".to_string();
    r1.title = m1.title.clone();
    backend
        .commit_synced_session(
            &m1,
            &[SessionChunk {
                seq: 0,
                kind: "message".to_string(),
                role: "user".to_string(),
                created_at_ms: t + 40,
                text: "alphaNewToken body".to_string(),
            }],
            &r1,
        )
        .unwrap();

    // Old titles/chunks gone; both updated sessions intact and distinct
    assert!(
        backend
            .search(&SearchQuery {
                query: "AlphaTitleObsolete".to_string(),
                limit: 5,
                ..Default::default()
            })
            .unwrap()
            .is_empty()
    );
    assert!(
        backend
            .search(&SearchQuery {
                query: "BetaTitleObsolete".to_string(),
                limit: 5,
                ..Default::default()
            })
            .unwrap()
            .is_empty()
    );
    let h_a = backend
        .search(&SearchQuery {
            query: "AlphaTitleFinal".to_string(),
            limit: 5,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(h_a.len(), 1);
    assert_eq!(h_a[0].session_id, "orca:c1");
    let h_b = backend
        .search(&SearchQuery {
            query: "BetaTitleUpdated".to_string(),
            limit: 5,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(h_b.len(), 1);
    assert_eq!(h_b[0].session_id, "orca:c2");

    // Independent connection with PRAGMA foreign_keys = ON -> DELETE FROM sessions cascades & leaves ZERO FTS residue!
    let raw = rusqlite::Connection::open(&db).unwrap();
    raw.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    raw.execute("DELETE FROM sessions WHERE session_id = 'orca:c1'", [])
        .unwrap();

    let c1_chunks: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM chunks WHERE session_id = 'orca:c1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let c1_chunks_fts: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH '\"alphaNewToken\"'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let c1_sessions_fts: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM sessions_fts WHERE sessions_fts MATCH '\"AlphaTitleFinal\"'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(c1_chunks, 0);
    assert_eq!(
        c1_chunks_fts, 0,
        "chunks_fts must have zero residue after cascade delete"
    );
    assert_eq!(
        c1_sessions_fts, 0,
        "sessions_fts must have zero residue after session delete"
    );

    // c2 remains searchable in FTS5
    let c2_sessions_fts: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM sessions_fts WHERE sessions_fts MATCH '\"BetaTitleUpdated\"'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let c2_chunks_fts: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH '\"betaKeepToken\"'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(c2_sessions_fts, 1);
    assert_eq!(c2_chunks_fts, 1);
}

#[test]
fn chx227_r2_f2_legacy_v2_without_fts_rowid_self_heals_idempotently() {
    let td = common::TempTestDir::new("chx227-r2-f2-heal");
    let db = td.path.join("index.sqlite");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO schema_meta VALUES ('schema_version', '1');
             INSERT INTO schema_meta VALUES ('fts_layout_version', '2');
             INSERT INTO schema_meta VALUES ('needs_vacuum', '0');
             CREATE TABLE sessions (
                 session_id TEXT PRIMARY KEY,
                 source TEXT NOT NULL,
                 raw_id TEXT NOT NULL,
                 provider TEXT NOT NULL,
                 title TEXT NOT NULL,
                 workspace TEXT NOT NULL,
                 workspace_path_known INTEGER NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 updated_at_ms INTEGER NOT NULL,
                 summary_synced_updated_at_ms INTEGER NOT NULL,
                 is_open_at_sync INTEGER NOT NULL,
                 content_fingerprint TEXT NOT NULL,
                 completeness TEXT NOT NULL,
                 lifecycle_state TEXT NOT NULL,
                 policy_version INTEGER NOT NULL,
                 credential_id TEXT NOT NULL,
                 chunk_count INTEGER NOT NULL,
                 redaction_count INTEGER NOT NULL,
                 archive_rel_key TEXT NOT NULL,
                 archive_sha256 TEXT NOT NULL,
                 archive_bytes INTEGER NOT NULL,
                 archive_store_kind TEXT NOT NULL,
                 archive_root_id TEXT NOT NULL,
                 cloud_uploaded INTEGER NOT NULL,
                 cloud_evicted INTEGER NOT NULL,
                 local_source_bytes INTEGER NOT NULL,
                 local_pruned_at_ms INTEGER,
                 synced_at_ms INTEGER NOT NULL,
                 source_snapshot_json TEXT NOT NULL,
                 index_version INTEGER NOT NULL DEFAULT 2
             );
             CREATE TABLE chunks (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
                 seq INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 role TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 text TEXT NOT NULL,
                 is_index_artifact INTEGER NOT NULL DEFAULT 0
             );
             CREATE VIRTUAL TABLE chunks_fts USING fts5(fts_text, content='', contentless_delete=1);
             CREATE VIRTUAL TABLE sessions_fts USING fts5(fts_title, fts_workspace, content='', contentless_delete=1);",
        )
        .unwrap();
        let snap = serde_json::to_string(&SourceSnapshot::default()).unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES (
                'orca:oldv2','orca','oldv2','antigravity','SelfHealOldV2Title','/ws/self-heal',1,
                1700000000000,1700000005000,1700000005000,0,'fp','full','archived',3,'cred',
                1,0,'k','a',10,'local','r',1,1,100,NULL,1700000005000,?1,2
            )",
            rusqlite::params![snap],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chunks(session_id, seq, kind, role, created_at_ms, text, is_index_artifact)
             VALUES ('orca:oldv2', 0, 'message', 'user', 1700000005000, 'SelfHealChunkBody', 0)",
            [],
        )
        .unwrap();
    }

    let backend = SqliteFtsBackend::open(&db).expect("self-heal old v2 lacking fts_rowid");
    let hits = backend
        .search(&SearchQuery {
            query: "SelfHealOldV2Title".to_string(),
            limit: 5,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, "orca:oldv2");
    assert!(hits[0].score < 0.0);

    let fts_rowid_1: i64 = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT fts_rowid FROM sessions WHERE session_id = 'orca:oldv2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    drop(backend);

    // Reopen must be idempotent and preserve exact fts_rowid
    let backend2 = SqliteFtsBackend::open(&db).expect("second open idempotent");
    let fts_rowid_2: i64 = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT fts_rowid FROM sessions WHERE session_id = 'orca:oldv2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts_rowid_1, fts_rowid_2);
    let hits2 = backend2
        .search(&SearchQuery {
            query: "SelfHealChunkBody".to_string(),
            limit: 5,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits2.len(), 1);
    assert!(hits2[0].score < 0.0);
}

#[test]
fn chx227_r2_f2_fts_rowid_survives_conflict_update_delete_and_vacuum() {
    let td = common::TempTestDir::new("chx227-r2-f2-vacuum");
    let db = td.path.join("index.sqlite");
    let mut backend = SqliteFtsBackend::open(&db).unwrap();
    let t = 1_760_000_000_000i64;

    let (mut m1, mut r1) =
        sample_meta_and_record("orca:vac1", "vac1", "antigravity", "/ws/vac-one", t);
    m1.title = "VacTitleOne".to_string();
    r1.title = m1.title.clone();
    let (mut m2, mut r2) =
        sample_meta_and_record("orca:vac2", "vac2", "codex", "/ws/vac-two", t + 10);
    m2.title = "VacTitleTwo".to_string();
    r2.title = m2.title.clone();
    let (mut m3, mut r3) =
        sample_meta_and_record("orca:vac3", "vac3", "antigravity", "/ws/vac-three", t + 20);
    m3.title = "VacTitleThree".to_string();
    r3.title = m3.title.clone();

    for (m, r) in [(&m1, &r1), (&m2, &r2), (&m3, &r3)] {
        backend
            .commit_synced_session(
                m,
                &[SessionChunk {
                    seq: 0,
                    kind: "message".to_string(),
                    role: "user".to_string(),
                    created_at_ms: m.updated_at_ms,
                    text: format!("body for {}", m.raw_id),
                }],
                r,
            )
            .unwrap();
    }

    let get_fts_rowid = |sid: &str| -> i64 {
        rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT fts_rowid FROM sessions WHERE session_id = ?1",
                rusqlite::params![sid],
                |r| r.get(0),
            )
            .unwrap()
    };
    let v2_id_before = get_fts_rowid("orca:vac2");
    let v3_id_before = get_fts_rowid("orca:vac3");

    // Conflict update v2 repeatedly -> fts_rowid MUST remain invariant
    for title in ["VacTitleTwoMid", "VacTitleTwoUpdated"] {
        m2.title = title.to_string();
        r2.title = title.to_string();
        backend
            .commit_synced_session(
                &m2,
                &[SessionChunk {
                    seq: 0,
                    kind: "message".to_string(),
                    role: "user".to_string(),
                    created_at_ms: t + 30,
                    text: "updated body vac2".to_string(),
                }],
                &r2,
            )
            .unwrap();
        assert_eq!(get_fts_rowid("orca:vac2"), v2_id_before);
    }

    // Delete first session vac1 and run VACUUM (which renumbers SQLite implicit rowids on TEXT PK tables!)
    drop(backend);
    {
        let raw = rusqlite::Connection::open(&db).unwrap();
        raw.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        raw.execute("DELETE FROM sessions WHERE session_id = 'orca:vac1'", [])
            .unwrap();
        raw.execute_batch("VACUUM;").unwrap();
    }

    let mut backend = SqliteFtsBackend::open(&db).expect("reopen after VACUUM");
    assert_eq!(
        get_fts_rowid("orca:vac2"),
        v2_id_before,
        "v2 fts_rowid must not change across VACUUM"
    );
    assert_eq!(
        get_fts_rowid("orca:vac3"),
        v3_id_before,
        "v3 fts_rowid must not change across VACUUM"
    );

    // Direct SQL join on fts_rowid AND backend.search MUST align 1:1 with zero drift and zero vac1 residue!
    {
        let raw = rusqlite::Connection::open(&db).unwrap();
        let matched_v2: Vec<String> = {
            let mut stmt = raw
                .prepare(
                    "SELECT s.session_id FROM sessions_fts
                     JOIN sessions s ON s.fts_rowid = sessions_fts.rowid
                     WHERE sessions_fts MATCH '\"Vac\" AND \"Title\" AND \"Two\" AND \"Updated\"'",
                )
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(matched_v2, vec!["orca:vac2"]);

        let matched_v3: Vec<String> = {
            let mut stmt = raw
                .prepare(
                    "SELECT s.session_id FROM sessions_fts
                     JOIN sessions s ON s.fts_rowid = sessions_fts.rowid
                     WHERE sessions_fts MATCH '\"Vac\" AND \"Title\" AND \"Three\"'",
                )
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(matched_v3, vec!["orca:vac3"]);

        let v1_fts_cnt: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM sessions_fts WHERE sessions_fts MATCH '\"Vac\" AND \"Title\" AND \"One\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            v1_fts_cnt, 0,
            "deleted vac1 title must have zero residue in sessions_fts"
        );
    }

    for (q, expected_sid) in [
        ("VacTitleTwoUpdated", "orca:vac2"),
        ("VacTitleThree", "orca:vac3"),
    ] {
        let hits = backend
            .search(&SearchQuery {
                query: q.to_string(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, expected_sid);
        assert!(hits[0].score < 0.0);
    }
    assert!(
        backend
            .search(&SearchQuery {
                query: "VacTitleOne".to_string(),
                limit: 5,
                ..Default::default()
            })
            .unwrap()
            .is_empty()
    );

    // Insert vac4 after VACUUM -> no UNIQUE constraint collision and immediately FTS5-searchable!
    let (mut m4, mut r4) =
        sample_meta_and_record("orca:vac4", "vac4", "antigravity", "/ws/vac-four", t + 40);
    m4.title = "VacTitleFour".to_string();
    r4.title = m4.title.clone();
    backend
        .commit_synced_session(
            &m4,
            &[SessionChunk {
                seq: 0,
                kind: "message".to_string(),
                role: "user".to_string(),
                created_at_ms: t + 40,
                text: "body for vac4".to_string(),
            }],
            &r4,
        )
        .unwrap();
    assert!(get_fts_rowid("orca:vac4") > v3_id_before);
    let h4 = backend
        .search(&SearchQuery {
            query: "VacTitleFour".to_string(),
            limit: 5,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(h4.len(), 1);
    assert_eq!(h4[0].session_id, "orca:vac4");
    assert!(h4[0].score < 0.0);
}

#[test]
fn chx227_smart_camel_snake_tokenization_and_e0382_preservation() {
    let td = common::TempTestDir::new("chx227-camel-snake");
    let db = td.path.join("index.sqlite");
    let mut backend = SqliteFtsBackend::open(&db).unwrap();
    let t = 1_760_000_000_000i64;
    let (m, r) = sample_meta_and_record("orca:tok", "tok", "antigravity", "/repo/tok", t);
    let chunks = vec![SessionChunk {
        seq: 0,
        kind: "message".to_string(),
        role: "assistant".to_string(),
        created_at_ms: t,
        text: "call evictUbiquitousItemAtURL and decode_orca_output_blob via HTTPStatusParser fixing error[E0382] in v2Sync CHX169".to_string(),
    }];
    backend.commit_synced_session(&m, &chunks, &r).unwrap();

    for q in [
        "evictUbiquitous",
        "ItemAtURL",
        "output_blob",
        "StatusParser",
        "E0382",
        "v2Sync",
        "CHX169",
    ] {
        let hits = backend
            .search(&SearchQuery {
                query: q.to_string(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1, "expected FTS5 hit for query '{q}'");
        assert!(
            hits[0].score < 0.0,
            "query '{q}' must hit FTS5 directly (score < 0.0), got {}",
            hits[0].score
        );
    }
}

#[test]
fn chx227_title_workspace_search_filters_and_unicode_case_substring() {
    let td = common::TempTestDir::new("chx227-meta-unicode");
    let db = td.path.join("index.sqlite");
    let mut backend = SqliteFtsBackend::open(&db).unwrap();
    let t1 = 1_760_000_000_000i64;
    let t2 = 1_760_100_000_000i64;

    let (mut m1, mut r1) =
        sample_meta_and_record("orca:u1", "u1", "antigravity", "/repo/Äpfel-Core", t1);
    m1.title = "TitleWithÄpfelMeta".to_string();
    r1.title = m1.title.clone();
    backend
        .commit_synced_session(
            &m1,
            &[SessionChunk {
                seq: 0,
                kind: "message".to_string(),
                role: "user".to_string(),
                created_at_ms: t1,
                text: "body discusses äpfel orchard and sharedTag".to_string(),
            }],
            &r1,
        )
        .unwrap();

    let (mut m2, mut r2) = sample_meta_and_record("orca:u2", "u2", "codex", "/repo/other-ws", t2);
    m2.title = "SharedTagMetaTitle".to_string();
    r2.title = m2.title.clone();
    backend
        .commit_synced_session(
            &m2,
            &[SessionChunk {
                seq: 0,
                kind: "tool-call".to_string(),
                role: "tool".to_string(),
                created_at_ms: t2,
                text: "unrelated body".to_string(),
            }],
            &r2,
        )
        .unwrap();

    // kind="meta" returns only sessions_fts meta hits
    let meta_only = backend
        .search(&SearchQuery {
            query: "SharedTagMetaTitle".to_string(),
            kind: Some("meta".to_string()),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(meta_only.len(), 1);
    assert_eq!(meta_only[0].session_id, "orca:u2");
    assert_eq!(meta_only[0].chunk_seq, -1);
    assert_eq!(meta_only[0].kind, "meta");

    // Provider + since_ms filters apply to meta hits too
    let meta_filtered_out = backend
        .search(&SearchQuery {
            query: "TitleWithÄpfelMeta".to_string(),
            provider: Some("codex".to_string()),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(meta_filtered_out.is_empty());

    let meta_since_out = backend
        .search(&SearchQuery {
            query: "TitleWithÄpfelMeta".to_string(),
            since_ms: Some(t2),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(meta_since_out.is_empty());

    // Unicode case-insensitive --workspace filter ("äpfel-core" matches "/repo/Äpfel-Core")
    let ws_unicode = backend
        .search(&SearchQuery {
            query: "sharedTag".to_string(),
            workspace: Some("äpfel-core".to_string()),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(ws_unicode.len(), 1);
    assert_eq!(ws_unicode[0].session_id, "orca:u1");

    // Substring mode: same-case and opposite Unicode case ("ÄPFEL" <-> "äpfel") match both meta and chunks!
    let sub_upper = backend
        .search(&SearchQuery {
            query: "ÄPFEL".to_string(),
            substring: true,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        sub_upper.len(),
        2,
        "expected both meta and chunk hits for Unicode case-folded ÄPFEL"
    );
    assert!(sub_upper.iter().all(|h| h.score == 0.0));
    assert!(sub_upper.iter().any(|h| h.chunk_seq == -1));
    assert!(sub_upper.iter().any(|h| h.chunk_seq == 0));

    let sub_lower = backend
        .search(&SearchQuery {
            query: "äpfel".to_string(),
            workspace: Some("ÄPFEL".to_string()),
            substring: true,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(sub_lower.len(), 2);
    assert!(sub_lower.iter().all(|h| h.score == 0.0));
}

#[test]
fn chx227_cli_search_double_dash_help_bypass_and_substring_literals() {
    let td = common::TempTestDir::new("chx227-cli-search");
    let cfg = common::make_test_config(&td.path, "local");
    let cfg_path = td.path.join("cfg.json");
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let t = 1_760_000_000_000i64;
    let (m, r) = sample_meta_and_record("orca:cli1", "cli1", "antigravity", "/repo/cli", t);
    let chunks = vec![
        SessionChunk {
            seq: 0,
            kind: "tool-call".to_string(),
            role: "tool".to_string(),
            created_at_ms: t,
            text: "session-archive sync --upload-batch-size 16 --help -h".to_string(),
        },
        SessionChunk {
            seq: 1,
            kind: "message".to_string(),
            role: "user".to_string(),
            created_at_ms: t + 10,
            text: "prune --allow-recent and evictUbiquitousItemAtURL plus std::vec::Vec"
                .to_string(),
        },
    ];
    backend.commit_synced_session(&m, &chunks, &r).unwrap();
    drop(backend);

    // `search --help` still prints HELP_TEXT
    let help_out =
        session_archive::cli::run_cli(&["search".to_string(), "--help".to_string()]).unwrap();
    assert!(help_out.contains("USAGE:"));

    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let run_json = |extra: &[&str]| -> serde_json::Value {
        let mut args = vec![
            "search".to_string(),
            "--config".to_string(),
            cfg_s.clone(),
            "--json".to_string(),
        ];
        args.extend(extra.iter().map(|s| (*s).to_string()));
        let out = session_archive::cli::run_cli(&args)
            .unwrap_or_else(|e| panic!("cli failed for {extra:?}: {e}"));
        serde_json::from_str(&out)
            .unwrap_or_else(|e| panic!("non-JSON output for {extra:?}: {e}\n{out}"))
    };

    for literal in ["--help", "-h", "--upload-batch-size"] {
        let v = run_json(&["--", literal]);
        assert!(
            v["count"].as_u64().unwrap_or(0) >= 1,
            "expected hit for `search -- {literal}`, got {v}"
        );
    }

    let v_allow = run_json(&["--substring", "--", "--allow-recent"]);
    assert_eq!(v_allow["count"].as_u64(), Some(1));
    assert_eq!(v_allow["hits"][0]["score"].as_f64(), Some(0.0));

    let v_sub = run_json(&["--substring", "biquitousItem"]);
    assert_eq!(v_sub["count"].as_u64(), Some(1));
    assert_eq!(v_sub["hits"][0]["score"].as_f64(), Some(0.0));

    let v_punct = run_json(&["--", "::"]);
    assert_eq!(v_punct["count"].as_u64(), Some(1));
    assert_eq!(v_punct["hits"][0]["score"].as_f64(), Some(0.0));

    // F3: Verify exact SKILL.md flag ordering (`--json` BEFORE `--`, without duplicate flags)
    let raw_upload_out = session_archive::cli::run_cli(&[
        "search".to_string(),
        "--config".to_string(),
        cfg_s.clone(),
        "--json".to_string(),
        "--".to_string(),
        "--upload-batch-size".to_string(),
    ])
    .expect("SKILL.md search --json -- --upload-batch-size");
    let raw_upload_json: serde_json::Value =
        serde_json::from_str(&raw_upload_out).expect("must emit valid JSON");
    assert!(raw_upload_json["count"].as_u64().unwrap_or(0) >= 1);

    let raw_allow_out = session_archive::cli::run_cli(&[
        "search".to_string(),
        "--config".to_string(),
        cfg_s.clone(),
        "--substring".to_string(),
        "--json".to_string(),
        "--".to_string(),
        "--allow-recent".to_string(),
    ])
    .expect("SKILL.md search --substring --json -- --allow-recent");
    let raw_allow_json: serde_json::Value =
        serde_json::from_str(&raw_allow_out).expect("must emit valid JSON");
    assert_eq!(raw_allow_json["count"].as_u64(), Some(1));

    // Negative check: `--json` placed AFTER `--` is treated as a literal query token, not a JSON flag
    let misplaced_json_out = session_archive::cli::run_cli(&[
        "search".to_string(),
        "--config".to_string(),
        cfg_s,
        "--".to_string(),
        "--upload-batch-size".to_string(),
        "--json".to_string(),
    ])
    .expect("search with --json after --");
    assert!(
        serde_json::from_str::<serde_json::Value>(&misplaced_json_out).is_err(),
        "`--json` after `--` must not activate JSON output mode"
    );

    // Guard repo SKILL.md when present (skipped in crate-only remote E2B tarballs)
    let skill_md_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../SKILL.md");
    if skill_md_path.is_file() {
        let skill_md = fs::read_to_string(&skill_md_path).expect("read session-archive/SKILL.md");
        for line in skill_md.lines() {
            if let Some((_, after_dd)) = line.split_once("search ")
                && let Some((_, tail)) = after_dd.split_once(" -- ")
            {
                assert!(
                    !tail.contains("--json"),
                    "SKILL.md search example places --json after `--`: {line}"
                );
            }
        }
    }
}
