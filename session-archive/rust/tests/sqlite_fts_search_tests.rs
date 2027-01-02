mod common;

use std::fs;

use session_archive::index_sqlite::{SqliteFtsBackend, open_search_backend};
use session_archive::model::{
    ArchiveRecord, Completeness, LifecycleState, POLICY_VERSION, SearchBackend, SearchQuery,
    SessionChunk, SessionMeta, SourceKind, SourceSnapshot,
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
