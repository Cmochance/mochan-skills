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
        recipient_pubkey: "age1test".to_string(),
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
