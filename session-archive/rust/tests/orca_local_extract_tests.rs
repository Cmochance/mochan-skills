mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::Path;

use rusqlite::Connection;
use serde_json::json;
use session_archive::config::PackagingConfig;
use session_archive::index_sqlite::SqliteFtsBackend;
use session_archive::model::{
    Completeness, LifecycleState, SearchBackend, SessionSource, SourceFilter, SourceKind,
    UsageStatus, build_archive_rel_key, orca_session_dir_hash,
};
use session_archive::pipeline::{
    RestoreOptions, SyncOptions, run_restore_with_deps, run_sync_with_deps,
};
use session_archive::prune::{PruneOptions, run_prune_with_deps};
use session_archive::source_local::{AgyCliSource, CodexSource};

fn init_mock_orca_db(db_path: &Path) -> Connection {
    if let Some(p) = db_path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE agent_session_records (
            session_id TEXT PRIMARY KEY,
            record_json TEXT NOT NULL,
            adopted_native_id TEXT GENERATED ALWAYS AS (
                CASE WHEN json_valid(record_json) THEN COALESCE(
                    json_extract(record_json,'$.providerHandleChain[#-1].handle.nativeId'),
                    json_extract(record_json,'$.providerHandleChain[#-1].handle.sessionId'),
                    json_extract(record_json,'$.providerHandleChain[#-1].handle.threadId')) END
            ) VIRTUAL
        );
        CREATE TABLE agent_session_tabs (
            tab_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            position INTEGER NOT NULL
        );
        CREATE TABLE agent_session_background (
            session_id TEXT PRIMARY KEY
        ) WITHOUT ROWID;
        CREATE TABLE journal_items (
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
    conn
}

fn zstd_orca_blob(text: &str) -> Vec<u8> {
    let json_str = serde_json::to_string(text).unwrap();
    let mut out = vec![0x01u8];
    let mut enc = zstd::stream::write::Encoder::new(&mut out, 3).unwrap();
    enc.write_all(json_str.as_bytes()).unwrap();
    enc.finish().unwrap();
    out
}

#[test]
fn orca_source_reads_generated_adopted_native_id_workspace_variants_and_nested_hidden_dirs() {
    let td = common::TempTestDir::new("orca-extract");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let (identity, recipient, pk) = common::setup_key(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let conn = init_mock_orca_db(&cfg.orca_db_path().unwrap());
    let old_ms: i64 = 1_700_000_000_000;
    let raw_id = "orca-raw-session-1";
    let native_id = "11111111-2222-3333-4444-555555555555";
    let rec1 = json!({
        "provider": "antigravity",
        "createdAt": old_ms,
        "updatedAt": old_ms,
        "conversationName": "Fix E0382 borrow checker",
        "lease": { "claimStatus": "released" },
        "location": { "workspaceId": "local::/Users/dev/repo-alpha" },
        "providerHandleChain": [{ "handle": { "nativeId": native_id } }]
    });
    conn.execute(
        "INSERT INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
        rusqlite::params![raw_id, rec1.to_string()],
    )
    .unwrap();

    // Second session without `::` in workspaceId, and active in tabs
    let raw_id_2 = "orca-raw-session-open";
    let rec2 = json!({
        "provider": "codex",
        "createdAt": old_ms,
        "updatedAt": old_ms,
        "providerConversationTitle": "Open tab session",
        "lease": { "claimStatus": "released" },
        "location": { "workspaceId": "ws-opaque-id" }
    });
    conn.execute(
        "INSERT INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
        rusqlite::params![raw_id_2, rec2.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO agent_session_tabs(tab_id, session_id, position) VALUES ('t1', ?1, 0)",
        rusqlite::params![raw_id_2],
    )
    .unwrap();

    // Journal item with 0x01 + zstd output_blob
    let blob = zstd_orca_blob("tool output containing CHX-169 and 中文测试");
    conn.execute(
        "INSERT INTO journal_items(session_id, epoch, item_id, ordinal, sequence, kind, message_role, payload_json, output_blob)
         VALUES (?1, 'e1', 'i1', 1, 1, 'tool-call', NULL, ?2, ?3)",
        rusqlite::params![
            raw_id,
            json!({"body": {"kind": "tool-call", "name": "run_command", "input": {"cmd": "cargo test"}}}).to_string(),
            blob
        ],
    )
    .unwrap();

    // Build agy-sessions/<sha256[:32]>/ tree
    let hash = orca_session_dir_hash(raw_id);
    let sess_dir = cfg.orca_agy_sessions_dir_path().unwrap().join(&hash);
    let conv_dir = sess_dir.join("brain").join(native_id);
    fs::create_dir_all(conv_dir.join(".system_generated/logs")).unwrap();
    fs::create_dir_all(conv_dir.join(".user_uploaded")).unwrap();
    fs::write(
        conv_dir.join(".system_generated/logs/transcript_full.jsonl"),
        "{\"type\":\"USER_INPUT\",\"content\":\"nested hidden log line\"}\n",
    )
    .unwrap();
    let png_bytes = vec![0x89, b'P', b'N', b'G', 9, 8, 7, 6];
    fs::write(conv_dir.join(".user_uploaded/shot.png"), &png_bytes).unwrap();
    fs::write(conv_dir.join(".DS_Store"), b"junk").unwrap();

    // Runtime files outside brain/ + root symlink `plugin_data` pointing outside!
    let ext_plugin_dir = td.path.join("external-gemini-plugin-data");
    fs::create_dir_all(&ext_plugin_dir).unwrap();
    fs::write(ext_plugin_dir.join("precious.txt"), "DO_NOT_DELETE").unwrap();
    fs::create_dir_all(sess_dir.join("conversations")).unwrap();
    fs::write(sess_dir.join("conversations/a.db"), b"sqlite-placeholder").unwrap();
    fs::write(
        sess_dir.join("conversation_summaries.db-shm"),
        b"shm-volatile",
    )
    .unwrap();
    fs::create_dir_all(sess_dir.join("builtin")).unwrap();
    fs::write(sess_dir.join("builtin/x.md"), b"builtin").unwrap();
    fs::write(sess_dir.join("antigravity-oauth-token.orca-empty"), b"").unwrap();
    symlink(&ext_plugin_dir, sess_dir.join("plugin_data")).unwrap();

    // Set old mtime (> 14d ago)
    let old_secs = old_ms / 1000;
    for p in [
        conv_dir.join(".system_generated/logs/transcript_full.jsonl"),
        conv_dir.join(".user_uploaded/shot.png"),
        conv_dir.join(".DS_Store"),
        sess_dir.join("conversations/a.db"),
        sess_dir.join("builtin/x.md"),
        sess_dir.join("antigravity-oauth-token.orca-empty"),
    ] {
        common::set_file_mtime_epoch_secs(&p, old_secs);
    }

    // First sync on EMPTY index using bare `--session <raw_id>` MUST resolve from candidate set!
    let rep = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_id.to_string()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            limit: None,
            dry_run: false,
            now_ms: old_ms + 20 * 86_400_000,
        },
        &mut backend,
        &store,
        &recipient,
        &pk,
    )
    .expect("first sync by bare raw_id");
    assert_eq!(rep.synced, 1);

    let rec = backend
        .get_record_exact(&format!("orca:{raw_id}"))
        .unwrap()
        .expect("record exists");
    assert_eq!(rec.completeness, Completeness::Full);
    assert_eq!(rec.workspace, "/Users/dev/repo-alpha");
    assert!(rec.workspace_path_known);
    assert!(rec.source_snapshot.files.iter().any(|f| {
        f.rel_path
            .ends_with(".system_generated/logs/transcript_full.jsonl")
    }));
    assert!(
        rec.source_snapshot
            .files
            .iter()
            .any(|f| f.rel_path.ends_with(".user_uploaded/shot.png"))
    );
    assert!(
        !rec.source_snapshot
            .files
            .iter()
            .any(|f| f.rel_path.ends_with(".DS_Store"))
    );
    assert!(
        rec.source_snapshot
            .excluded_entries
            .iter()
            .any(|e| e.kind == "symlink")
    );

    // Prune --apply must delete sess_dir while ONLY unlinking `plugin_data` symlink (external target untouched!)
    let prune_rep = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: Some(SourceKind::Orca),
            allow_recent: false,
            apply: true,
            now_ms: old_ms + 20 * 86_400_000,
        },
        &mut backend,
        &store,
        &identity,
        &pk,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .expect("prune apply");
    assert_eq!(prune_rep.pruned, 1);
    assert!(!sess_dir.exists());
    assert_eq!(
        fs::read_to_string(ext_plugin_dir.join("precious.txt")).unwrap(),
        "DO_NOT_DELETE",
        "external target of root symlink must remain completely untouched"
    );
}

#[test]
fn sync_after_prune_and_partial_delete_preserves_full_archive_and_fingerprint() {
    let td = common::TempTestDir::new("b1-preserve");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let (identity, recipient, pk) = common::setup_key(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let conn = init_mock_orca_db(&cfg.orca_db_path().unwrap());
    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let raw_id = "orca-b1-sess";
    let rec_json = json!({
        "provider": "antigravity",
        "createdAt": old_ms,
        "updatedAt": old_ms,
        "conversationName": "Initial Title",
        "lease": { "claimStatus": "released" },
        "location": { "workspaceId": "local::/tmp/ws" }
    });
    conn.execute(
        "INSERT INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
        rusqlite::params![raw_id, rec_json.to_string()],
    )
    .unwrap();

    let hash = orca_session_dir_hash(raw_id);
    let sess_dir = cfg.orca_agy_sessions_dir_path().unwrap().join(&hash);
    let brain_dir = sess_dir.join("brain/conv-1");
    fs::create_dir_all(brain_dir.join(".user_uploaded")).unwrap();
    let media_1 = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
    let media_2 = vec![0x89, b'P', b'N', b'G', 4, 5, 6];
    fs::write(brain_dir.join(".user_uploaded/m1.png"), &media_1).unwrap();
    fs::write(brain_dir.join(".user_uploaded/m2.png"), &media_2).unwrap();
    fs::write(brain_dir.join("notes.md"), "# Notes\nHello\n").unwrap();
    let old_secs = old_ms / 1000;
    for p in [
        brain_dir.join(".user_uploaded/m1.png"),
        brain_dir.join(".user_uploaded/m2.png"),
        brain_dir.join("notes.md"),
    ] {
        common::set_file_mtime_epoch_secs(&p, old_secs);
    }

    // 1. Initial sync -> Full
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
        &store,
        &recipient,
        &pk,
    )
    .expect("initial sync");
    let orig = backend
        .get_record_exact(&format!("orca:{raw_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(orig.completeness, Completeness::Full);

    // 2. Simulate partial delete crash: mark prune_pending + delete half of media
    backend.mark_prune_pending(&orig.session_id).unwrap();
    fs::remove_file(brain_dir.join(".user_uploaded/m2.png")).unwrap();

    // Sync during prune_pending MUST NOT repackage or overwrite archive!
    let r_pending = run_sync_with_deps(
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
        &store,
        &recipient,
        &pk,
    )
    .expect("sync during prune_pending");
    assert_eq!(r_pending.synced, 0);
    assert!(
        r_pending
            .items
            .iter()
            .any(|i| i.status == "skipped_prune_pending")
    );
    let still_orig = backend.get_record_exact(&orig.session_id).unwrap().unwrap();
    assert_eq!(still_orig.archive_rel_key, orig.archive_rel_key);
    assert_eq!(still_orig.lifecycle_state, LifecycleState::PrunePending);

    // If a new drifting file appears during prune_pending, prune --apply MUST refuse!
    let drift_file = brain_dir.join("unexpected-new.md");
    fs::write(&drift_file, "drift").unwrap();
    common::set_file_mtime_epoch_secs(&drift_file, old_secs);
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
        &store,
        &identity,
        &pk,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_drift.pruned, 0);
    assert!(
        p_drift
            .items
            .iter()
            .any(|i| i.skip_reason.as_deref() == Some("source_modified_since_sync"))
    );

    // Remove drift file -> now remaining files are strict unmodified subset -> prune --apply finishes!
    fs::remove_file(&drift_file).unwrap();
    let p_finish = run_prune_with_deps(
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
        &identity,
        &pk,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_finish.pruned, 1);
    assert!(!sess_dir.exists());

    // 3. Update title in Orca DB after prune and run sync again -> MUST preserve archive & fingerprint!
    let rec_json_updated = json!({
        "provider": "antigravity",
        "createdAt": old_ms,
        "updatedAt": old_ms + 5000,
        "conversationName": "Updated Title After Prune",
        "lease": { "claimStatus": "released" },
        "location": { "workspaceId": "local::/tmp/ws" }
    });
    conn.execute(
        "UPDATE agent_session_records SET record_json = ?1 WHERE session_id = ?2",
        rusqlite::params![rec_json_updated.to_string(), raw_id],
    )
    .unwrap();
    let r_after = run_sync_with_deps(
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
        &store,
        &recipient,
        &pk,
    )
    .unwrap();
    assert_eq!(r_after.summary_refreshed, 1);
    let after_rec = backend.get_record_exact(&orig.session_id).unwrap().unwrap();
    assert_eq!(after_rec.title, "Updated Title After Prune");
    assert_eq!(after_rec.completeness, Completeness::Full);
    assert_eq!(after_rec.archive_rel_key, orig.archive_rel_key);
    assert_eq!(after_rec.content_fingerprint, orig.content_fingerprint);

    // 4. Restore still recovers BOTH m1.png and m2.png byte-for-byte!
    let out_dir = td.path.join("restored-after-prune");
    let rest = run_restore_with_deps(
        &cfg,
        &RestoreOptions {
            session_id: orig.session_id.clone(),
            key_file: None,
            out_dir: Some(out_dir.clone()),
            no_re_evict: false,
            verify_only: false,
        },
        &backend,
        &store,
        &identity,
    )
    .expect("restore after prune");
    assert_eq!(rest.media_count, 2);
    assert_eq!(
        fs::read(out_dir.join("files/brain/conv-1/.user_uploaded/m1.png")).unwrap(),
        media_1
    );
    assert_eq!(
        fs::read(out_dir.join("files/brain/conv-1/.user_uploaded/m2.png")).unwrap(),
        media_2
    );

    // 5. Pruned directory reappearance MUST re-sync (not unchanged shortcut) and reject IncompleteCapped downgrade!
    fs::create_dir_all(&brain_dir).unwrap();
    fs::write(brain_dir.join("notes.md"), "# Notes\nReappeared\n").unwrap();
    common::set_file_mtime_epoch_secs(&brain_dir.join("notes.md"), old_secs);
    // Inject malformed JSONL to force IncompleteCapped -> MUST refuse downgrade of committed Full archive!
    fs::write(brain_dir.join("broken.jsonl"), "not-valid-json\n").unwrap();
    let r_cap = run_sync_with_deps(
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
        &store,
        &recipient,
        &pk,
    )
    .unwrap();
    assert!(
        r_cap
            .items
            .iter()
            .any(|i| i.status == "skipped_refuse_downgrade")
    );
    let preserved = backend.get_record_exact(&orig.session_id).unwrap().unwrap();
    assert_eq!(preserved.completeness, Completeness::Full);
    assert_eq!(preserved.archive_rel_key, orig.archive_rel_key);

    // Remove malformed file -> now Full again -> pruned directory reappearance re-syncs new version!
    fs::remove_file(brain_dir.join("broken.jsonl")).unwrap();
    // Simulate upload failure first -> index must remain intact
    let mut failing_store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());
    failing_store.fail_put = true;
    let err_up = run_sync_with_deps(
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
        &failing_store,
        &recipient,
        &pk,
    )
    .unwrap_err();
    assert_eq!(err_up.exit_code(), 1);
    assert_eq!(
        backend
            .get_record_exact(&orig.session_id)
            .unwrap()
            .unwrap()
            .archive_rel_key,
        orig.archive_rel_key
    );

    let r_reappear = run_sync_with_deps(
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
        &store,
        &recipient,
        &pk,
    )
    .unwrap();
    assert_eq!(r_reappear.synced, 1);
    let reappeared = backend.get_record_exact(&orig.session_id).unwrap().unwrap();
    assert_eq!(reappeared.lifecycle_state, LifecycleState::Archived);
    assert_ne!(reappeared.archive_rel_key, orig.archive_rel_key);

    // 6. Collision-free archive_rel_key for `a/b` vs `a_b`
    let k1 = build_archive_rel_key(old_ms, SourceKind::Codex, "a/b", &"a".repeat(64));
    let k2 = build_archive_rel_key(old_ms, SourceKind::Codex, "a_b", &"a".repeat(64));
    assert_ne!(k1, k2);
}

#[test]
fn local_sources_parse_agy_cli_and_codex_jsonl_with_bounded_lines() {
    let td = common::TempTestDir::new("local-sources");
    let agy_dir = td.path.join("agy-cli");
    let uuid = "12345678-1234-1234-1234-123456789abc";
    let conv_dir = agy_dir.join("brain").join(uuid);
    fs::create_dir_all(conv_dir.join(".system_generated/logs")).unwrap();
    fs::write(
        conv_dir.join(".system_generated/logs/transcript_full.jsonl"),
        "{\"source\":\"USER\",\"status\":\"DONE\",\"created_at\":\"2026-10-01T10:00:00Z\",\"content\":\"hi\"}\n\
         {\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":\"2026-10-01T10:01:00Z\",\"content\":\"done\"}\n",
    )
    .unwrap();
    let agy_src = AgyCliSource::new(agy_dir.clone());
    let cands = agy_src
        .scan_candidates(&SourceFilter::default())
        .expect("scan agy");
    assert_eq!(cands.len(), 1);
    let ext = agy_src
        .extract_session(&cands[0], &PackagingConfig::default())
        .expect("extract agy");
    assert_eq!(ext.meta.completeness, Completeness::Full);
    assert!(ext.meta.source_snapshot.agy_tail_settled);

    // Codex source with an oversized >2 MiB line -> no OOM, flagged IncompleteCapped
    let codex_dir = td.path.join("codex/sessions/2026/10/01");
    fs::create_dir_all(&codex_dir).unwrap();
    let big = format!(
        "{{\"type\":\"session_meta\",\"timestamp\":\"2026-10-01T10:00:00Z\",\"payload\":{{\"id\":\"codex-sess-1\",\"cwd\":\"/tmp/proj\"}}}}\n\
         {{\"type\":\"event_msg\",\"timestamp\":\"2026-10-01T10:05:00Z\",\"payload\":{{\"message\":\"{}\"}}}}\n",
        "z".repeat(2 * 1024 * 1024 + 100)
    );
    fs::write(codex_dir.join("rollout-1.jsonl"), big).unwrap();
    let codex_src = CodexSource::new(td.path.join("codex/sessions"));
    let ccands = codex_src
        .scan_candidates(&SourceFilter::default())
        .expect("scan codex");
    assert_eq!(ccands.len(), 1);
    let cext = codex_src
        .extract_session(&ccands[0], &PackagingConfig::default())
        .expect("extract codex");
    assert_eq!(cext.meta.raw_id, "codex-sess-1");
    assert_eq!(cext.meta.completeness, Completeness::IncompleteCapped);
}

#[test]
fn f5_f7_f8_d1_d2_snapshot_refresh_completeness_upgrade_and_orca_question_redaction() {
    let td = common::TempTestDir::new("r2-f5-f8");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let (identity, recipient, pk) = common::setup_key(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let conn = init_mock_orca_db(&cfg.orca_db_path().unwrap());
    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let old_secs = old_ms / 1000;
    let raw_id = "orca-f5-sess";
    let rec_json = json!({
        "provider": "antigravity",
        "createdAt": old_ms,
        "updatedAt": old_ms,
        "conversationName": "F5 Snapshot Test",
        "lease": { "claimStatus": "released" },
        "location": { "workspaceId": "local::/tmp/ws-f5" }
    });
    conn.execute(
        "INSERT INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
        rusqlite::params![raw_id, rec_json.to_string()],
    )
    .unwrap();

    // D1: question item + F7: JSON output_blob with cookie/x-api-key + F8: corrupt zstd blob
    conn.execute(
        "INSERT INTO journal_items(session_id, epoch, item_id, ordinal, sequence, kind, message_role, payload_json, output_blob)
         VALUES (?1, 'e1', 'q1', 1, 1, 'question', NULL, ?2, NULL)",
        rusqlite::params![
            raw_id,
            json!({
                "body": {
                    "kind": "question",
                    "question": "Should we deploy Q_UNIQUE_MARKER?",
                    "questions": [{"header": "Deploy", "question": "Pick tier", "options": [{"label": "TierAlpha"}]}],
                    "resolution": "TierAlpha selected"
                }
            })
            .to_string()
        ],
    )
    .unwrap();
    let blob_json = zstd_orca_blob(
        r#"{"cookie":"sid=supersecret1234","x-api-key":"headersecret999","ok":"visible_val"}"#,
    );
    conn.execute(
        "INSERT INTO journal_items(session_id, epoch, item_id, ordinal, sequence, kind, message_role, payload_json, output_blob)
         VALUES (?1, 'e1', 't1', 2, 2, 'tool-call', NULL, ?2, ?3)",
        rusqlite::params![
            raw_id,
            json!({"body": {"kind": "tool-call", "name": "fetch"}}).to_string(),
            blob_json
        ],
    )
    .unwrap();

    let hash = orca_session_dir_hash(raw_id);
    let sess_dir = cfg.orca_agy_sessions_dir_path().unwrap().join(&hash);
    let brain_dir = sess_dir.join("brain/c1");
    fs::create_dir_all(&brain_dir).unwrap();
    fs::create_dir_all(sess_dir.join("conversations")).unwrap();
    fs::write(brain_dir.join("notes.md"), "hello f5").unwrap();
    fs::write(sess_dir.join("conversations/a.db"), "db-v1").unwrap();
    // Inject unknown non-dot file first -> IncompleteCapped
    fs::write(brain_dir.join("unknown.bin"), b"rawbin").unwrap();
    for p in [
        brain_dir.join("notes.md"),
        brain_dir.join("unknown.bin"),
        sess_dir.join("conversations/a.db"),
    ] {
        common::set_file_mtime_epoch_secs(&p, old_secs);
    }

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
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &recipient,
        &pk,
    )
    .unwrap();
    assert_eq!(r1.synced, 1);
    let rec1 = backend
        .get_record_exact(&format!("orca:{raw_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(rec1.completeness, Completeness::IncompleteCapped);

    // Verify D1 question searchable & F7 output_blob structured redaction!
    let q_hits = backend
        .search(&session_archive::model::SearchQuery {
            query: "Q_UNIQUE_MARKER".to_string(),
            limit: 5,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        q_hits.len(),
        1,
        "D1 question text must be indexed and searchable"
    );
    let detail = backend
        .get_session(&rec1.session_id, None, 50)
        .unwrap()
        .unwrap();
    let all_text: String = detail
        .chunks
        .iter()
        .map(|c| c.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!all_text.contains("supersecret1234"));
    assert!(!all_text.contains("headersecret999"));
    assert!(all_text.contains("visible_val"));

    // F5 completeness upgrade: remove unknown.bin -> re-sync MUST upgrade IncompleteCapped -> Full!
    fs::remove_file(brain_dir.join("unknown.bin")).unwrap();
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
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &recipient,
        &pk,
    )
    .unwrap();
    assert_eq!(
        r2.synced, 1,
        "removing unknown.bin must upgrade IncompleteCapped to Full"
    );
    let rec2 = backend
        .get_record_exact(&format!("orca:{raw_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(rec2.completeness, Completeness::Full);

    // F5 snapshot refresh: modify ONLY conversations/a.db with old mtime (>60s) -> prune fails -> sync refreshes snapshot in-place -> prune succeeds!
    fs::write(sess_dir.join("conversations/a.db"), "db-v2-checkpointed").unwrap();
    common::set_file_mtime_epoch_secs(&sess_dir.join("conversations/a.db"), old_secs);
    let p_before = run_prune_with_deps(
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
        &identity,
        &pk,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(p_before.pruned, 0);
    assert_eq!(
        p_before.items[0].skip_reason.as_deref(),
        Some("source_modified_since_sync")
    );

    let r3 = run_sync_with_deps(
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
        &store,
        &recipient,
        &pk,
    )
    .unwrap();
    assert_eq!(
        r3.summary_refreshed, 1,
        "sync must refresh source_snapshot in-place"
    );
    assert_eq!(r3.items[0].status, "snapshot_refreshed");
    let rec3 = backend
        .get_record_exact(&format!("orca:{raw_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(rec3.archive_rel_key, rec2.archive_rel_key);
    assert_eq!(rec3.content_fingerprint, rec2.content_fingerprint);

    let p_after = run_prune_with_deps(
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
        &identity,
        &pk,
        &common::StaticProcessChecker(UsageStatus::Free),
    )
    .unwrap();
    assert_eq!(
        p_after.pruned, 1,
        "prune must succeed after snapshot refresh"
    );
}

#[test]
fn f5_policy_version_upgrade_f8_d2_agy_title_and_exact_limit_trimming() {
    let td = common::TempTestDir::new("r2-policy-limits");
    let mut cfg = common::make_test_config(&td.path, "google_drive_stream");
    let (identity, recipient, pk) = common::setup_key(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let conn = init_mock_orca_db(&cfg.orca_db_path().unwrap());
    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let raw_id = "orca-pol-1";
    conn.execute(
        "INSERT INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
        rusqlite::params![
            raw_id,
            json!({
                "provider": "antigravity",
                "createdAt": old_ms,
                "updatedAt": old_ms,
                "conversationName": "Policy v1 -> v2",
                "lease": { "claimStatus": "released" },
                "location": { "workspaceId": "local::/tmp/ws" }
            })
            .to_string()
        ],
    )
    .unwrap();
    // Corrupt zstd output_blob -> fixed placeholder + IncompleteCapped
    let bad_zstd = vec![0x01u8, 0x28, 0xB5, 0x2F, 0xFD, 0xFF, 0xFF, 0x00];
    conn.execute(
        "INSERT INTO journal_items(session_id, epoch, item_id, ordinal, sequence, kind, message_role, payload_json, output_blob)
         VALUES (?1, 'e1', 'badz', 1, 1, 'tool-call', NULL, ?2, ?3)",
        rusqlite::params![
            raw_id,
            json!({"body": {"kind": "tool-call", "name": "cmd"}}).to_string(),
            bad_zstd
        ],
    )
    .unwrap();

    let hash = orca_session_dir_hash(raw_id);
    let sess_dir = cfg.orca_agy_sessions_dir_path().unwrap().join(&hash);
    fs::create_dir_all(sess_dir.join("brain/c1")).unwrap();
    fs::write(sess_dir.join("brain/c1/a.md"), "hello").unwrap();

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
        &store,
        &recipient,
        &pk,
    )
    .unwrap();
    let rec = backend
        .get_record_exact(&format!("orca:{raw_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(rec.completeness, Completeness::IncompleteCapped);
    let det = backend
        .get_session(&rec.session_id, None, 10)
        .unwrap()
        .unwrap();
    assert!(
        det.chunks[0]
            .text
            .contains("[UNDECODABLE_ZSTD_OUTPUT_BLOB]")
    );

    // Simulate legacy policy_version=1 record with local dir present -> sync upgrades to POLICY_VERSION=2
    let raw_conn = Connection::open(cfg.index_db_path().unwrap()).unwrap();
    raw_conn
        .execute(
            "UPDATE sessions SET policy_version = 1 WHERE session_id = ?1",
            rusqlite::params![rec.session_id],
        )
        .unwrap();
    let r_up = run_sync_with_deps(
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
        &store,
        &recipient,
        &pk,
    )
    .unwrap();
    assert_eq!(r_up.synced, 1);
    assert_eq!(
        backend
            .get_record_exact(&rec.session_id)
            .unwrap()
            .unwrap()
            .policy_version,
        2
    );

    // D2: AgyCliSource skips unsettled sessions by default & redacts USER_EXPLICIT title BEFORE extracting!
    let agy_dir = cfg.agy_cli_dir_path().unwrap();
    let unsettled_uuid = "22222222-2222-2222-2222-222222222222";
    let settled_uuid = "33333333-3333-3333-3333-333333333333";
    let sk = ["sk-", "AgyTitleSecretValue999888"].concat();
    let u_dir = agy_dir
        .join("brain")
        .join(unsettled_uuid)
        .join(".system_generated/logs");
    fs::create_dir_all(&u_dir).unwrap();
    fs::write(
        u_dir.join("transcript_full.jsonl"),
        "{\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"RUNNING\",\"content\":\"running\"}\n",
    )
    .unwrap();
    let s_dir = agy_dir
        .join("brain")
        .join(settled_uuid)
        .join(".system_generated/logs");
    fs::create_dir_all(&s_dir).unwrap();
    fs::write(
        s_dir.join("transcript_full.jsonl"),
        format!(
            "{{\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":1700000000000,\"content\":\"<USER_REQUEST>\\nFix auth using {sk}\\n</USER_REQUEST>\"}}\n\
             {{\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":1700000001000,\"content\":\"fixed\"}}\n"
        ),
    )
    .unwrap();

    let agy_src = AgyCliSource::new(agy_dir.clone());
    let cands_default = agy_src.scan_candidates(&SourceFilter::default()).unwrap();
    assert_eq!(
        cands_default.len(),
        1,
        "unsettled agy-cli session must be skipped by default"
    );
    assert_eq!(cands_default[0].raw_id, settled_uuid);
    let ext = agy_src
        .extract_session(&cands_default[0], &PackagingConfig::default())
        .unwrap();
    assert!(
        ext.meta.title.contains("Fix auth using [REDACTED]"),
        "title={}",
        ext.meta.title
    );
    assert!(!ext.meta.title.contains(&sk));

    // Exact serialized limit trimming: pack files totaling ~1 MiB so files + pretty manifest + ndjson exceed 1 MiB
    // -> tail file trimmed, fingerprint recomputed, restore --verify-only passes 100%!
    let trim_uuid = "44444444-4444-4444-4444-444444444444";
    let t_conv = agy_dir.join("brain").join(trim_uuid);
    fs::create_dir_all(t_conv.join(".system_generated/logs")).unwrap();
    fs::write(
        t_conv.join(".system_generated/logs/transcript_full.jsonl"),
        "{\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":1700000000000,\"content\":\"ok\"}\n",
    )
    .unwrap();
    // Two 520 KiB text files -> together > 1 MiB!
    fs::write(t_conv.join("part1.txt"), "a".repeat(520 * 1024)).unwrap();
    fs::write(t_conv.join("part2.txt"), "b".repeat(520 * 1024)).unwrap();
    cfg.packaging.max_archive_unpacked_mib = 1;
    let r_trim = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: Some(trim_uuid.to_string()),
            older_than_days: None,
            include_open: true,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &recipient,
        &pk,
    )
    .unwrap();
    assert_eq!(r_trim.synced, 1);
    let trimmed_rec = backend
        .get_record_exact(&format!("agy-cli:{trim_uuid}"))
        .unwrap()
        .unwrap();
    assert_eq!(trimmed_rec.completeness, Completeness::IncompleteCapped);
    let vrep = run_restore_with_deps(
        &cfg,
        &RestoreOptions {
            session_id: trimmed_rec.session_id.clone(),
            key_file: None,
            out_dir: None,
            no_re_evict: false,
            verify_only: true,
        },
        &backend,
        &store,
        &identity,
    )
    .expect("restore --verify-only must match recomputed content_fingerprint after trimming");
    assert!(vrep.file_count >= 1);
}
