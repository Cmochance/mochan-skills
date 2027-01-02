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
    let cred = common::setup_passphrase(&cfg);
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
    {
        let c = Connection::open(sess_dir.join("conversations/a.db")).unwrap();
        c.execute_batch("CREATE TABLE t(x INT);").unwrap();
    }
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
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms: old_ms + 20 * 86_400_000,
        },
        &mut backend,
        &store,
        &cred,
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
        &cred,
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
    let cred = common::setup_passphrase(&cfg);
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
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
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
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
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
        &cred,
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
        &cred,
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
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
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
            passphrase_file: None,
            out_dir: Some(out_dir.clone()),
            no_re_evict: false,
            verify_only: false,
        },
        &backend,
        &store,
        &cred,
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
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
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
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &failing_store,
        &cred,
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
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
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
    let cred = common::setup_passphrase(&cfg);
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
    {
        let c = Connection::open(sess_dir.join("conversations/a.db")).unwrap();
        c.execute_batch("CREATE TABLE t(x INT);").unwrap();
    }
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
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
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
            upload_batch_size: None,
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
        r2.synced, 1,
        "removing unknown.bin must upgrade IncompleteCapped to Full"
    );
    let rec2 = backend
        .get_record_exact(&format!("orca:{raw_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(rec2.completeness, Completeness::Full);

    // F5 snapshot refresh: modify ONLY excluded builtin/x.md with old mtime (>60s) -> prune fails -> sync refreshes snapshot in-place -> prune succeeds!
    fs::create_dir_all(sess_dir.join("builtin")).unwrap();
    fs::write(sess_dir.join("builtin/x.md"), "builtin-v2-changed").unwrap();
    common::set_file_mtime_epoch_secs(&sess_dir.join("builtin/x.md"), old_secs);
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
        &cred,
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
            upload_batch_size: None,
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
        &cred,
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
    let cred = common::setup_passphrase(&cfg);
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
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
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

    // Simulate legacy policy_version=2 record with local dir present -> sync upgrades to POLICY_VERSION (3)
    let raw_conn = Connection::open(cfg.index_db_path().unwrap()).unwrap();
    raw_conn
        .execute(
            "UPDATE sessions SET policy_version = 2 WHERE session_id = ?1",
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
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(r_up.synced, 1);
    assert_eq!(
        backend
            .get_record_exact(&rec.session_id)
            .unwrap()
            .unwrap()
            .policy_version,
        session_archive::model::POLICY_VERSION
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
            upload_batch_size: None,
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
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
            passphrase_file: None,
            out_dir: None,
            no_re_evict: false,
            verify_only: true,
        },
        &backend,
        &store,
        &cred,
    )
    .expect("restore --verify-only must match recomputed content_fingerprint after trimming");
    assert!(vrep.file_count >= 1);
}

#[test]
fn chx225_redundant_log_chunks_equivalent_and_adversarial() {
    let td = common::TempTestDir::new("chx225-chunks");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let old_secs = old_ms / 1000;

    // 1. Positive Orca + agy-cli equivalent chunks split mid-JSON-string
    let conn = init_mock_orca_db(&cfg.orca_db_path().unwrap());
    let raw_id = "orca-chunk-eq";
    conn.execute(
        "INSERT INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
        rusqlite::params![
            raw_id,
            json!({
                "provider": "antigravity",
                "createdAt": old_ms,
                "updatedAt": old_ms,
                "conversationName": "Orca Chunk Dedup",
                "lease": { "claimStatus": "released" },
                "location": { "workspaceId": "local::/tmp/ws-chunk" }
            })
            .to_string()
        ],
    )
    .unwrap();
    let orca_full_log = "{\"source\":\"USER\",\"status\":\"DONE\",\"content\":\"hello world mid split test\"}\n{\"source\":\"MODEL\",\"status\":\"DONE\",\"content\":\"final answer\"}\n";
    let split_at = orca_full_log.find("mid split").unwrap() + 4;
    let chunk0 = &orca_full_log.as_bytes()[..split_at];
    let chunk1 = &orca_full_log.as_bytes()[split_at..];

    let orca_sess_dir = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash(raw_id));
    let orca_logs = orca_sess_dir.join("brain/c1/.system_generated/logs");
    let orca_chunks = orca_logs.join("chunks/transcript_full");
    fs::create_dir_all(&orca_chunks).unwrap();
    fs::write(orca_logs.join("transcript_full.jsonl"), orca_full_log).unwrap();
    fs::write(orca_chunks.join("00000000.jsonl"), chunk0).unwrap();
    fs::write(orca_chunks.join("00000001.jsonl"), chunk1).unwrap();
    for p in [
        orca_logs.join("transcript_full.jsonl"),
        orca_chunks.join("00000000.jsonl"),
        orca_chunks.join("00000001.jsonl"),
    ] {
        common::set_file_mtime_epoch_secs(&p, old_secs);
    }

    let agy_uuid = "55555555-5555-5555-5555-555555555555";
    let agy_conv = cfg.agy_cli_dir_path().unwrap().join("brain").join(agy_uuid);
    let agy_logs = agy_conv.join(".system_generated/logs");
    let agy_chunks = agy_logs.join("chunks/transcript_full");
    fs::create_dir_all(&agy_chunks).unwrap();
    fs::write(agy_logs.join("transcript_full.jsonl"), orca_full_log).unwrap();
    fs::write(agy_chunks.join("00000000.jsonl"), chunk0).unwrap();
    fs::write(agy_chunks.join("00000001.jsonl"), chunk1).unwrap();
    for p in [
        agy_logs.join("transcript_full.jsonl"),
        agy_chunks.join("00000000.jsonl"),
        agy_chunks.join("00000001.jsonl"),
    ] {
        common::set_file_mtime_epoch_secs(&p, old_secs);
    }

    let rep = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: None,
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
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(rep.synced, 2);

    for sid in [format!("orca:{raw_id}"), format!("agy-cli:{agy_uuid}")] {
        let rec = backend.get_record_exact(&sid).unwrap().unwrap();
        assert_eq!(
            rec.completeness,
            Completeness::Full,
            "{sid} must be Full when chunks equal original"
        );
        assert!(
            !rec.source_snapshot
                .files
                .iter()
                .any(|f| f.rel_path.contains("/chunks/")),
            "{sid} snapshot.files must not include redundant chunks"
        );
        assert!(
            rec.source_snapshot
                .excluded_entries
                .iter()
                .filter(|e| e.kind == "file")
                .count()
                >= 2,
            "{sid} snapshot.excluded_entries must record both chunk digests"
        );

        let rest_dir = td.path.join(format!("restored-{}", sid.replace(':', "_")));
        run_restore_with_deps(
            &cfg,
            &RestoreOptions {
                session_id: sid.clone(),
                passphrase_file: None,
                out_dir: Some(rest_dir.clone()),
                no_re_evict: false,
                verify_only: false,
            },
            &backend,
            &store,
            &cred,
        )
        .unwrap();
        let manifest_raw = fs::read_to_string(rest_dir.join("manifest.json")).unwrap();
        let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).unwrap();
        assert!(
            manifest["excluded_reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["pattern"] == "redundant_log_chunks"),
            "manifest must record redundant_log_chunks: {manifest_raw}"
        );
        assert!(
            !manifest["included_files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["rel_path"].as_str().unwrap().contains("/chunks/")),
            "archive must not pack redundant chunks"
        );
    }

    // Archived chunk tamper (>60s old) -> refused with source_modified_since_sync
    fs::write(orca_chunks.join("00000000.jsonl"), b"tampered-bytes").unwrap();
    common::set_file_mtime_epoch_secs(&orca_chunks.join("00000000.jsonl"), old_secs);
    let p_tamper = run_prune_with_deps(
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
    assert_eq!(p_tamper.pruned, 0);
    assert_eq!(
        p_tamper.items[0].skip_reason.as_deref(),
        Some("source_modified_since_sync")
    );

    // Restore original chunk bytes, set mtime within 60s -> refused with recent_write_within_60s
    fs::write(orca_chunks.join("00000000.jsonl"), chunk0).unwrap();
    common::set_file_mtime_epoch_secs(&orca_chunks.join("00000000.jsonl"), (now_ms / 1000) - 10);
    let p_recent = run_prune_with_deps(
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
    assert_eq!(p_recent.pruned, 0);
    assert_eq!(
        p_recent.items[0].skip_reason.as_deref(),
        Some("recent_write_within_60s")
    );

    // Reset mtime -> prune --apply cleanly removes both Orca and agy-cli dirs
    common::set_file_mtime_epoch_secs(&orca_chunks.join("00000000.jsonl"), old_secs);
    let p_ok = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days: Some(14),
            source_filter: None,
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
    assert_eq!(p_ok.pruned, 2);
    assert!(!orca_sess_dir.exists());
    assert!(!agy_conv.exists());

    // 2. Non-equivalent & adversarial cases must NEVER silently exclude chunks
    let make_adv_agy =
        |uuid: &str, orig: Option<&[u8]>, chunks: &[(&str, &[u8])], add_sym: bool| {
            let conv = cfg.agy_cli_dir_path().unwrap().join("brain").join(uuid);
            let logs = conv.join(".system_generated/logs");
            let ch_dir = logs.join("chunks/transcript_full");
            fs::create_dir_all(&ch_dir).unwrap();
            if let Some(bytes) = orig {
                fs::write(logs.join("transcript_full.jsonl"), bytes).unwrap();
            }
            for (name, bytes) in chunks {
                fs::write(ch_dir.join(name), bytes).unwrap();
            }
            if add_sym {
                symlink(
                    logs.join("transcript_full.jsonl"),
                    ch_dir.join("00000009.jsonl"),
                )
                .unwrap();
            }
            conv
        };

    let line1 = b"{\"source\":\"MODEL\",\"status\":\"DONE\",\"content\":\"line1\"}\n";
    let line2 = b"{\"source\":\"MODEL\",\"status\":\"DONE\",\"content\":\"line2\"}\n";
    let line1_alt = b"{\"source\":\"MODEL\",\"status\":\"DONE\",\"content\":\"linX1\"}\n";

    // (a) Original is only prefix; chunk 1 has unique line2 -> both chunks packed (valid JSONL)
    let u_prefix = "66666666-6666-6666-6666-666666666601";
    make_adv_agy(
        u_prefix,
        Some(line1),
        &[("00000000.jsonl", line1), ("00000001.jsonl", line2)],
        false,
    );
    // (b) Same length, different content -> NOT excluded
    let u_samelen = "66666666-6666-6666-6666-666666666602";
    make_adv_agy(
        u_samelen,
        Some(line1),
        &[("00000000.jsonl", line1_alt)],
        false,
    );
    // (c) Missing chunk (truncated single chunk) -> IncompleteCapped
    let u_missing = "66666666-6666-6666-6666-666666666603";
    make_adv_agy(
        u_missing,
        Some(orca_full_log.as_bytes()),
        &[("00000000.jsonl", chunk0)],
        false,
    );
    // (d) Duplicate numeric index (`0.jsonl` + `00.jsonl`) -> NOT excluded
    let u_dupnum = "66666666-6666-6666-6666-666666666604";
    make_adv_agy(
        u_dupnum,
        Some(line1),
        &[("0.jsonl", chunk0), ("00.jsonl", chunk1)],
        false,
    );
    // (e) Non-numeric filename (`notes.jsonl`) alongside equivalent group -> notes.jsonl kept in files
    let u_nonnum = "66666666-6666-6666-6666-666666666605";
    make_adv_agy(
        u_nonnum,
        Some(line1),
        &[("00000000.jsonl", line1), ("notes.jsonl", line2)],
        false,
    );
    // (f) Symlink inside chunks/ -> tree_unprunable & IncompleteCapped
    let u_sym = "66666666-6666-6666-6666-666666666606";
    make_adv_agy(u_sym, Some(line1), &[("00000000.jsonl", line1)], true);
    // (g) Orphan chunks with 0-byte original (include_open to extract)
    let u_zero = "66666666-6666-6666-6666-666666666607";
    make_adv_agy(
        u_zero,
        Some(b""),
        &[("00000000.jsonl", b"{\"broken\":")],
        false,
    );

    let agy_src = AgyCliSource::new(cfg.agy_cli_dir_path().unwrap());
    let limits = PackagingConfig::default();

    let extract_u = |u: &str| {
        let cand = session_archive::model::SessionCandidate {
            session_id: format!("agy-cli:{u}"),
            source: SourceKind::AgyCli,
            raw_id: u.to_string(),
            updated_at_ms: old_ms,
            is_open_or_active: false,
            local_path: Some(cfg.agy_cli_dir_path().unwrap().join("brain").join(u)),
        };
        agy_src.extract_session(&cand, &limits).unwrap()
    };

    let e_prefix = extract_u(u_prefix);
    assert!(
        e_prefix
            .prepared_files
            .iter()
            .any(|f| f.rel_path.ends_with("00000001.jsonl")),
        "prefix-only original must NOT exclude extra chunk"
    );
    let e_samelen = extract_u(u_samelen);
    assert!(
        e_samelen
            .prepared_files
            .iter()
            .any(|f| f.rel_path.ends_with("00000000.jsonl")),
        "same-length different content must NOT exclude chunk"
    );
    let e_missing = extract_u(u_missing);
    assert_eq!(e_missing.meta.completeness, Completeness::IncompleteCapped);
    let e_dupnum = extract_u(u_dupnum);
    assert_eq!(e_dupnum.meta.completeness, Completeness::IncompleteCapped);
    let e_nonnum = extract_u(u_nonnum);
    assert!(
        e_nonnum
            .prepared_files
            .iter()
            .any(|f| f.rel_path.ends_with("notes.jsonl")),
        "non-numeric filename must remain packed"
    );
    let e_sym = extract_u(u_sym);
    assert!(e_sym.meta.source_snapshot.tree_unprunable);
    assert_eq!(e_sym.meta.completeness, Completeness::IncompleteCapped);
    let e_zero = extract_u(u_zero);
    assert_eq!(e_zero.meta.completeness, Completeness::IncompleteCapped);
}

#[test]
fn chx225_prune_pending_intermediate_and_legacy_v2_snapshots() {
    let td = common::TempTestDir::new("chx225-pp-legacy");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let old_secs = old_ms / 1000;

    let full_log = "{\"source\":\"USER\",\"status\":\"DONE\",\"content\":\"alpha beta\"}\n{\"source\":\"MODEL\",\"status\":\"DONE\",\"content\":\"gamma delta\"}\n";
    let split = full_log.find("beta").unwrap() + 2;
    let c0 = &full_log.as_bytes()[..split];
    let c1 = &full_log.as_bytes()[split..];

    let seed_agy = |uuid: &str, orig: &[u8], chunks: &[(&str, &[u8])]| {
        let conv = cfg.agy_cli_dir_path().unwrap().join("brain").join(uuid);
        let logs = conv.join(".system_generated/logs");
        let ch_dir = logs.join("chunks/transcript_full");
        fs::create_dir_all(&ch_dir).unwrap();
        fs::write(logs.join("transcript_full.jsonl"), orig).unwrap();
        common::set_file_mtime_epoch_secs(&logs.join("transcript_full.jsonl"), old_secs);
        for (name, bytes) in chunks {
            let p = ch_dir.join(name);
            fs::write(&p, bytes).unwrap();
            common::set_file_mtime_epoch_secs(&p, old_secs);
        }
        conv
    };

    // Case A: delete original first during PrunePending
    let u_a = "77777777-7777-7777-7777-777777777701";
    let d_a = seed_agy(
        u_a,
        full_log.as_bytes(),
        &[("00000000.jsonl", c0), ("00000001.jsonl", c1)],
    );
    // Case B: delete first chunk first during PrunePending (orig + c1 remain)
    let u_b = "77777777-7777-7777-7777-777777777702";
    let d_b = seed_agy(
        u_b,
        full_log.as_bytes(),
        &[("00000000.jsonl", c0), ("00000001.jsonl", c1)],
    );
    // Case C: non-equivalent valid group, then delete extra chunk so remaining equals original!
    let line_one = b"{\"source\":\"MODEL\",\"status\":\"DONE\",\"content\":\"only-one\"}\n";
    let line_extra = b"{\"source\":\"MODEL\",\"status\":\"DONE\",\"content\":\"extra-two\"}\n";
    let u_c = "77777777-7777-7777-7777-777777777703";
    let d_c = seed_agy(
        u_c,
        line_one,
        &[("00000000.jsonl", line_one), ("00000001.jsonl", line_extra)],
    );
    // Case D: tamper remaining chunk during PrunePending -> must refuse!
    let u_d = "77777777-7777-7777-7777-777777777704";
    let d_d = seed_agy(
        u_d,
        full_log.as_bytes(),
        &[("00000000.jsonl", c0), ("00000001.jsonl", c1)],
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
        &store,
        &cred,
    )
    .unwrap();

    for u in [u_a, u_b, u_c, u_d] {
        backend.mark_prune_pending(&format!("agy-cli:{u}")).unwrap();
    }
    fs::remove_file(d_a.join(".system_generated/logs/transcript_full.jsonl")).unwrap();
    fs::remove_file(d_b.join(".system_generated/logs/chunks/transcript_full/00000000.jsonl"))
        .unwrap();
    fs::remove_file(d_c.join(".system_generated/logs/chunks/transcript_full/00000001.jsonl"))
        .unwrap();
    // Tamper u_d chunk 1 and backdate mtime > 60s
    let d_d_c1 = d_d.join(".system_generated/logs/chunks/transcript_full/00000001.jsonl");
    fs::write(&d_d_c1, b"tampered-in-prune-pending").unwrap();
    common::set_file_mtime_epoch_secs(&d_d_c1, old_secs);

    let p_res = run_prune_with_deps(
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
    assert_eq!(
        p_res.pruned, 3,
        "A, B, C must all resume-prune: {:?}",
        p_res.items
    );
    assert!(!d_a.exists());
    assert!(!d_b.exists());
    assert!(!d_c.exists());
    assert!(d_d.exists(), "tampered PrunePending chunk must be refused");
    assert!(
        p_res
            .items
            .iter()
            .any(|i| i.raw_id == u_d
                && i.skip_reason.as_deref() == Some("source_modified_since_sync"))
    );

    // Case E & F: Legacy policy_version=2 snapshots (chunks stored in snap.files) in Archived & PrunePending
    for (u_leg, make_pending) in [
        ("77777777-7777-7777-7777-777777777705", false),
        ("77777777-7777-7777-7777-777777777706", true),
    ] {
        let d_leg = seed_agy(u_leg, line_one, &[("00000000.jsonl", line_one)]);
        run_sync_with_deps(
            &cfg,
            &SyncOptions {
                source: Some(SourceKind::AgyCli),
                session: Some(u_leg.to_string()),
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
            &store,
            &cred,
        )
        .unwrap();
        let sid = format!("agy-cli:{u_leg}");
        let mut rec = backend.get_record_exact(&sid).unwrap().unwrap();
        // Rewrite stored snapshot to mimic legacy v2 layout (chunk in snap.files, policy_version=2)
        let ch_rel = ".system_generated/logs/chunks/transcript_full/00000000.jsonl";
        let ch_path = d_leg.join(ch_rel);
        let ch_meta = fs::symlink_metadata(&ch_path).unwrap();
        let ch_sha = session_archive::model::sha256_hex(line_one);
        let ch_pd = session_archive::model::path_digest(ch_rel);
        rec.source_snapshot
            .excluded_entries
            .retain(|e| e.path_sha256 != ch_pd);
        if !rec
            .source_snapshot
            .files
            .iter()
            .any(|f| f.rel_path == ch_rel)
        {
            use std::os::unix::fs::MetadataExt;
            rec.source_snapshot
                .files
                .push(session_archive::model::SourceFileStat {
                    rel_path: ch_rel.to_string(),
                    size: line_one.len() as u64,
                    mtime_ns: (ch_meta.mtime() as i128) * 1_000_000_000
                        + (ch_meta.mtime_nsec() as i128),
                    raw_sha256: ch_sha,
                });
            rec.source_snapshot
                .files
                .sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        }
        let raw_conn = Connection::open(cfg.index_db_path().unwrap()).unwrap();
        raw_conn
            .execute(
                "UPDATE sessions SET policy_version = 2, source_snapshot_json = ?1 WHERE session_id = ?2",
                rusqlite::params![
                    serde_json::to_string(&rec.source_snapshot).unwrap(),
                    sid
                ],
            )
            .unwrap();
        if make_pending {
            backend.mark_prune_pending(&sid).unwrap();
            fs::remove_file(d_leg.join(".system_generated/logs/transcript_full.jsonl")).unwrap();
        }
        let p_leg = run_prune_with_deps(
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
        assert!(
            !d_leg.exists(),
            "legacy v2 snapshot (pending={make_pending}) must prune without re-sync: {:?}",
            p_leg.items
        );
    }

    // Case G: Legacy policy_version=3 snapshot with redundant log chunks in excluded_entries
    // MUST remain prunable under POLICY_VERSION=4 (CHUNK_DEDUP_MIN_POLICY_VERSION = 3)!
    {
        let u_v3 = "77777777-7777-7777-7777-777777777707";
        let d_v3 = seed_agy(u_v3, line_one, &[("00000000.jsonl", line_one)]);
        run_sync_with_deps(
            &cfg,
            &SyncOptions {
                source: Some(SourceKind::AgyCli),
                session: Some(u_v3.to_string()),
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
            &store,
            &cred,
        )
        .unwrap();
        let sid_v3 = format!("agy-cli:{u_v3}");
        let raw_conn = Connection::open(cfg.index_db_path().unwrap()).unwrap();
        raw_conn
            .execute(
                "UPDATE sessions SET policy_version = 3 WHERE session_id = ?1",
                rusqlite::params![&sid_v3],
            )
            .unwrap();
        let p_v3 = run_prune_with_deps(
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
        assert!(
            !d_v3.exists(),
            "legacy v3 snapshot with redundant log chunks must prune cleanly: {:?}",
            p_v3.items
        );
    }
}

#[test]
fn chx225_orca_output_blob_hybrid_unclosed_quotes_and_truncation() {
    use session_archive::redact::redact_text;
    use session_archive::source_orca::decode_orca_output_blob;

    let pem_hdr = ["-----BEGIN ", "RSA PRIVATE KEY-----"].concat();
    let pem_ftr = ["-----END ", "RSA PRIVATE KEY-----"].concat();
    let samples = [
        "Running...\r\n{\"a\":1,\"secret\":\"ab\"}\r\n".to_string(),
        "[header +1504ms] build succeeded\n{\"token\":\"ok\"}".to_string(),
        "{ \"api_key\": \"quoted-secret-9999".to_string(),
        "{\"api_key\": \"abc\\".to_string(),
        "{\"api_key\": \"abc\\\\".to_string(),
        "{\"api_key\": \"\\".to_string(),
        "{\"api_key\": \"ab\\\"".to_string(),
        "{'secret': 'single-unclosed-val\\\r\nnext line".to_string(),
        format!("[log] start\n{pem_hdr}\nMIIEpAIBAAKCAQEAline1\n{pem_ftr}\nend"),
    ];

    for raw in &samples {
        let blob = zstd_orca_blob(raw);
        let (out1, rc1, deg1) = decode_orca_output_blob(&blob);
        assert!(
            !deg1,
            "non-truncated output must NOT degrade: {raw:?} -> {out1:?}"
        );
        assert!(
            !out1.contains("[TRUNCATED_STRUCTURED_OUTPUT_BLOB]")
                && !out1.contains("[TRUNCATED_OUTPUT_BLOB]"),
            "no truncation marker expected: {out1:?}"
        );
        assert!(
            rc1 > 0 || raw.contains("build succeeded"),
            "expected redaction on {raw:?} -> {out1:?}"
        );
        for forbidden in [
            "\"ab\"",
            "quoted-secret-9999",
            "\"abc",
            "single-unclosed-val",
            "MIIEpAIBAAKCAQEAline1",
        ] {
            assert!(!out1.contains(forbidden), "leaked {forbidden} in {out1:?}");
        }

        // Strict idempotence on both redact_text and decode_orca_output_blob
        let (r_again, r_cnt) = redact_text(&out1);
        assert_eq!(
            r_cnt, 0,
            "redact_text must be idempotent on {out1:?} -> {r_again:?}"
        );
        assert_eq!(r_again, out1);

        let blob2 = zstd_orca_blob(&out1);
        let (out2, rc2, deg2) = decode_orca_output_blob(&blob2);
        assert!(!deg2);
        assert_eq!(
            rc2, 0,
            "decode_orca_output_blob must be idempotent on {out1:?} -> {out2:?}"
        );
        assert_eq!(out2, out1);
    }

    // True > 2 MiB truncation MUST still degrade
    let huge = format!("[header] {}", "x".repeat(2 * 1024 * 1024 + 512));
    let mut raw_huge = vec![0x00u8];
    raw_huge.extend_from_slice(huge.as_bytes());
    let (h_out, _, h_deg) = decode_orca_output_blob(&raw_huge);
    assert!(h_deg, "true >2 MiB output must degrade");
    assert!(h_out.contains("[TRUNCATED_STRUCTURED_OUTPUT_BLOB]"));

    // End-to-end Orca sync with hybrid output_blob -> Full + zero raw secrets in FTS5 & archive
    let td = common::TempTestDir::new("chx225-blob-e2e");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let conn = init_mock_orca_db(&cfg.orca_db_path().unwrap());
    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let raw_id = "orca-blob-e2e";
    conn.execute(
        "INSERT INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
        rusqlite::params![
            raw_id,
            json!({
                "provider": "antigravity",
                "createdAt": old_ms,
                "updatedAt": old_ms,
                "conversationName": "Hybrid Blob E2E",
                "lease": { "claimStatus": "released" },
                "location": { "workspaceId": "local::/tmp/ws-blob" }
            })
            .to_string()
        ],
    )
    .unwrap();
    let hybrid_blob = zstd_orca_blob(
        "[header +1504ms] HYB_MARKER\r\n{\"a\":1,\"secret\":\"ab\"}\r\n{\"api_key\": \"unclosed-topsecret-77",
    );
    conn.execute(
        "INSERT INTO journal_items(session_id, epoch, item_id, ordinal, sequence, kind, message_role, payload_json, output_blob)
         VALUES (?1, 'e1', 'b1', 1, 1, 'tool-call', NULL, ?2, ?3)",
        rusqlite::params![
            raw_id,
            json!({"body": {"kind": "tool-call", "name": "run"}}).to_string(),
            hybrid_blob
        ],
    )
    .unwrap();
    let sess_dir = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash(raw_id));
    fs::create_dir_all(sess_dir.join("brain/c1")).unwrap();
    fs::write(sess_dir.join("brain/c1/note.md"), "ok").unwrap();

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
        &store,
        &cred,
    )
    .unwrap();
    let sid = format!("orca:{raw_id}");
    let rec = backend.get_record_exact(&sid).unwrap().unwrap();
    assert_eq!(rec.completeness, Completeness::Full);

    let hits = backend
        .search(&session_archive::model::SearchQuery {
            query: "HYB_MARKER".to_string(),
            limit: 5,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    let det = backend.get_session(&sid, None, 20).unwrap().unwrap();
    let joined: String = det
        .chunks
        .iter()
        .map(|c| c.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!joined.contains("unclosed-topsecret-77"));
    assert!(!joined.contains("\"ab\""));

    let rest_dir = td.path.join("restored-blob");
    run_restore_with_deps(
        &cfg,
        &RestoreOptions {
            session_id: sid,
            passphrase_file: None,
            out_dir: Some(rest_dir.clone()),
            no_re_evict: false,
            verify_only: false,
        },
        &backend,
        &store,
        &cred,
    )
    .unwrap();
    let ndjson = fs::read_to_string(rest_dir.join("transcript.ndjson")).unwrap();
    assert!(!ndjson.contains("unclosed-topsecret-77"));
    assert!(!ndjson.contains("\"ab\""));
}

#[test]
fn chx225_extended_text_license_media_whitelist_and_unknown_binaries() {
    let td = common::TempTestDir::new("chx225-whitelist");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let sk = ["sk-", "WhitelistPySecret12345678"].concat();
    let mp4_bytes: Vec<u8> = vec![
        0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', 0xFF, 0x01, 0x02,
    ];

    let good_uuid = "88888888-8888-8888-8888-888888888801";
    let good_conv = cfg
        .agy_cli_dir_path()
        .unwrap()
        .join("brain")
        .join(good_uuid);
    fs::create_dir_all(good_conv.join("scratch")).unwrap();
    fs::create_dir_all(good_conv.join(".system_generated/logs/media")).unwrap();
    fs::write(
        good_conv.join(".system_generated/logs/transcript_full.jsonl"),
        "{\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":1700000000000,\"content\":\"done\"}\n",
    )
    .unwrap();
    fs::write(
        good_conv.join("scratch/demo.py"),
        format!("KEY = '{sk}'\nprint('hi')\n"),
    )
    .unwrap();
    fs::write(good_conv.join("scratch/demo.mjs"), "export const x = 1;\n").unwrap();
    fs::write(good_conv.join("scratch/script.sh"), "#!/bin/sh\necho ok\n").unwrap();
    fs::write(good_conv.join("scratch/LICENSE"), "MIT License\n").unwrap();
    fs::write(
        good_conv.join(".system_generated/logs/media/clip.mp4"),
        &mp4_bytes,
    )
    .unwrap();

    run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: Some(good_uuid.to_string()),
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
        &store,
        &cred,
    )
    .unwrap();
    let good_sid = format!("agy-cli:{good_uuid}");
    let rec = backend.get_record_exact(&good_sid).unwrap().unwrap();
    assert_eq!(rec.completeness, Completeness::Full);

    let rest_dir = td.path.join("restored-wl");
    run_restore_with_deps(
        &cfg,
        &RestoreOptions {
            session_id: good_sid,
            passphrase_file: None,
            out_dir: Some(rest_dir.clone()),
            no_re_evict: false,
            verify_only: false,
        },
        &backend,
        &store,
        &cred,
    )
    .unwrap();
    let py_text = fs::read_to_string(rest_dir.join("files/scratch/demo.py")).unwrap();
    assert!(!py_text.contains(&sk));
    assert!(py_text.contains("[REDACTED]"));
    assert_eq!(
        fs::read(rest_dir.join("files/.system_generated/logs/media/clip.mp4")).unwrap(),
        mp4_bytes
    );

    // Adversarial fail-closed cases: fake non-UTF-8 .py, unknown.bin, probe.wasm, random extensionless file
    for (suffix, rel, bytes) in [
        ("02", "scratch/fake.py", vec![0xFF, 0xFE, 0x00, 0x80]),
        ("03", "scratch/unknown.bin", b"bin".to_vec()),
        ("04", "scratch/probe.wasm", b"\x00asm".to_vec()),
        ("05", "scratch/random_no_ext", b"hello".to_vec()),
    ] {
        let u = format!("88888888-8888-8888-8888-8888888888{suffix}");
        let conv = cfg.agy_cli_dir_path().unwrap().join("brain").join(&u);
        fs::create_dir_all(conv.join(".system_generated/logs")).unwrap();
        fs::create_dir_all(conv.join("scratch")).unwrap();
        fs::write(
            conv.join(".system_generated/logs/transcript_full.jsonl"),
            "{\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":1700000000000,\"content\":\"done\"}\n",
        )
        .unwrap();
        fs::write(conv.join(rel), bytes).unwrap();
        let agy_src = AgyCliSource::new(cfg.agy_cli_dir_path().unwrap());
        let cand = session_archive::model::SessionCandidate {
            session_id: format!("agy-cli:{u}"),
            source: SourceKind::AgyCli,
            raw_id: u,
            updated_at_ms: old_ms,
            is_open_or_active: false,
            local_path: Some(conv),
        };
        let ext = agy_src
            .extract_session(&cand, &PackagingConfig::default())
            .unwrap();
        assert_eq!(
            ext.meta.completeness,
            Completeness::IncompleteCapped,
            "{rel} must fail-closed as IncompleteCapped"
        );
    }
}

#[test]
fn chx225_r2_f2_truncated_ndjson_and_bare_cr_hybrid_redaction() {
    use session_archive::redact::redact_text;
    use session_archive::source_orca::decode_orca_output_blob;

    // 1. > 2 MiB truncated NDJSON output_blob with nested escaped JSON, object credentials, and numeric password
    let prefix = concat!(
        "{\"tool_input\":\"{\\\"api_key\\\":\\\"SuperSecretKey99999\\\"}\"}\n",
        "{\"credentials\":{\"user\":\"alice\",\"pin\":4829}}\n",
        "{\"password\":123456}\n",
    );
    let mut raw_trunc = vec![0x00u8];
    raw_trunc.extend_from_slice(prefix.as_bytes());
    raw_trunc.extend(std::iter::repeat_n(b'x', 2 * 1024 * 1024 + 512));

    let (clean_text, rc1, deg1) = decode_orca_output_blob(&raw_trunc);
    assert!(deg1, "truncated >2 MiB blob must report degraded=true");
    assert!(clean_text.contains("[TRUNCATED_STRUCTURED_OUTPUT_BLOB]"));
    assert!(rc1 >= 3, "expected >=3 redactions, got {rc1}");
    for secret in ["SuperSecretKey99999", "4829", "123456"] {
        assert!(
            !clean_text.contains(secret),
            "leaked {secret} in truncated clean_text"
        );
    }

    let (re_text, re_cnt) = redact_text(&clean_text);
    assert_eq!(re_cnt, 0, "redact_text on clean_text must be idempotent");
    assert_eq!(re_text, clean_text);

    let (dec2, rc2, _) = decode_orca_output_blob(clean_text.as_bytes());
    assert_eq!(
        rc2, 0,
        "second decode on clean_text must have 0 new redactions"
    );
    for secret in ["SuperSecretKey99999", "4829", "123456"] {
        assert!(!dec2.contains(secret), "second decode leaked {secret}");
    }

    // 2. Non-truncated bare `\r` progress overwrite output
    let bare_cr_raw =
        "Downloading 50%\r{\"credentials\":{\"pin\":4829},\"password\":123456}\rDone\n";
    let bare_cr_blob = zstd_orca_blob(bare_cr_raw);
    let (cr_out, cr_rc, cr_deg) = decode_orca_output_blob(&bare_cr_blob);
    assert!(!cr_deg, "non-truncated bare-CR output must NOT degrade");
    assert!(
        cr_rc >= 2,
        "expected >=2 redactions on bare-CR output, got {cr_rc}"
    );
    assert!(
        cr_out.contains('\r') && cr_out.contains('\n'),
        "must preserve \\r and \\n"
    );
    assert!(!cr_out.contains("4829") && !cr_out.contains("123456"));
    let (cr_out2, cr_rc2, cr_deg2) = decode_orca_output_blob(&zstd_orca_blob(&cr_out));
    assert!(!cr_deg2);
    assert_eq!(cr_rc2, 0);
    assert_eq!(cr_out2, cr_out);

    // 3. End-to-end Orca sync for both truncated (IncompleteCapped) and bare-CR (Full) sessions
    let td = common::TempTestDir::new("chx225-f2-e2e");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let conn = init_mock_orca_db(&cfg.orca_db_path().unwrap());
    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;

    for (raw_id, blob, expected_comp) in [
        ("orca-f2-trunc", raw_trunc, Completeness::IncompleteCapped),
        ("orca-f2-barecr", bare_cr_blob, Completeness::Full),
    ] {
        conn.execute(
            "INSERT INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
            rusqlite::params![
                raw_id,
                json!({
                    "provider": "antigravity",
                    "createdAt": old_ms,
                    "updatedAt": old_ms,
                    "conversationName": raw_id,
                    "lease": { "claimStatus": "released" },
                    "location": { "workspaceId": "local::/tmp/ws-f2" }
                })
                .to_string()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO journal_items(session_id, epoch, item_id, ordinal, sequence, kind, message_role, payload_json, output_blob)
             VALUES (?1, 'e1', 'j1', 1, 1, 'tool-call', NULL, ?2, ?3)",
            rusqlite::params![
                raw_id,
                json!({"body": {"kind": "tool-call", "name": "run"}}).to_string(),
                blob
            ],
        )
        .unwrap();
        let sess_dir = cfg
            .orca_agy_sessions_dir_path()
            .unwrap()
            .join(orca_session_dir_hash(raw_id));
        fs::create_dir_all(sess_dir.join("brain/c1")).unwrap();
        fs::write(sess_dir.join("brain/c1/note.md"), "ok").unwrap();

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
                upload_batch_size: None,
                limit: None,
                dry_run: false,
                now_ms,
            },
            &mut backend,
            &store,
            &cred,
        )
        .unwrap();

        let sid = format!("orca:{raw_id}");
        let rec = backend.get_record_exact(&sid).unwrap().unwrap();
        assert_eq!(
            rec.completeness, expected_comp,
            "unexpected completeness for {sid}"
        );

        let det = backend.get_session(&sid, None, 20).unwrap().unwrap();
        let joined: String = det
            .chunks
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for secret in ["SuperSecretKey99999", "4829", "123456"] {
            assert!(
                !joined.contains(secret),
                "FTS5 index leaked {secret} for {sid}"
            );
        }

        let rest_dir = td.path.join(format!("restored-{raw_id}"));
        run_restore_with_deps(
            &cfg,
            &RestoreOptions {
                session_id: sid,
                passphrase_file: None,
                out_dir: Some(rest_dir.clone()),
                no_re_evict: false,
                verify_only: false,
            },
            &backend,
            &store,
            &cred,
        )
        .unwrap();
        let ndjson = fs::read_to_string(rest_dir.join("transcript.ndjson")).unwrap();
        for secret in ["SuperSecretKey99999", "4829", "123456"] {
            assert!(
                !ndjson.contains(secret),
                "archive transcript.ndjson leaked {secret} for {raw_id}"
            );
        }
    }
}

fn zstd_raw_orca_wire(wire_bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![0x01u8];
    let mut enc = zstd::stream::write::Encoder::new(&mut out, 1).unwrap();
    enc.write_all(wire_bytes).unwrap();
    enc.finish().unwrap();
    out
}

#[test]
fn chx225_r2_f1_zstd_json_stringify_wire_decode_truncation_and_full_1_8_mib() {
    use session_archive::redact::redact_text;
    use session_archive::source_orca::decode_orca_output_blob;

    // 1. Logical > 2 MiB NDJSON wrapped in real `0x01 + zstd(JSON.stringify(...))`
    //    with nested escaped JSON, object credentials, numeric password, plain password,
    //    and multi-byte UTF-8 Chinese characters straddling the 2 MiB logical cut.
    let prefix_secrets = concat!(
        "{\"tool_input\":\"{\\\"api_key\\\":\\\"ZstdNestedSecret999\\\"}\"}\n",
        "{\"credentials\":{\"user\":\"bob\",\"pin\":7391}}\n",
        "{\"password\":654321}\n",
        "{\"password\":\"MyPlainPassword999\"}\n",
    );
    let mut logical_over_2m = String::with_capacity(2 * 1024 * 1024 + 4096);
    logical_over_2m.push_str(prefix_secrets);
    // Align multi-byte CJK chars right across the exact 2 MiB boundary
    while logical_over_2m.len() < 2 * 1024 * 1024 - 1 {
        logical_over_2m.push('a');
    }
    logical_over_2m.push_str("中文跨边界截断测试内容尾部填充\n");
    let blob_over_2m = zstd_orca_blob(&logical_over_2m);

    let (out_over, rc_over, deg_over) = decode_orca_output_blob(&blob_over_2m);
    assert!(deg_over, "logical >2 MiB zstd_orca_blob must degrade");
    assert!(
        !out_over.contains("[CORRUPT_OUTPUT_BLOB]"),
        "UTF-8 boundary cut must NOT produce CORRUPT_OUTPUT_BLOB"
    );
    assert!(
        out_over.contains("[TRUNCATED_STRUCTURED_OUTPUT_BLOB]"),
        "missing truncation marker"
    );
    assert!(rc_over >= 4, "expected >=4 redactions, got {rc_over}");
    for secret in [
        "ZstdNestedSecret999",
        "7391",
        "654321",
        "MyPlainPassword999",
    ] {
        assert!(
            !out_over.contains(secret),
            "decoded logical >2 MiB zstd blob leaked {secret}"
        );
    }
    let (re_over, re_cnt) = redact_text(&out_over);
    assert_eq!(re_cnt, 0, "idempotent redact_text after zstd decode");
    assert_eq!(re_over, out_over);

    // 2. Logical ~1.8 MiB NDJSON whose JSON.stringify wire length exceeds 2 MiB
    //    (heavy quotes/newlines expand >2 MiB on wire, but decoded logical text is <=2 MiB -> NOT degraded, Full!)
    let mut logical_1_8m = String::with_capacity(1_850_000);
    logical_1_8m.push_str(
        "{\"password\":\"PlainUnder2MibSecret888\",\"marker\":\"WIRE_EXPAND_FULL_MARKER\"}\n",
    );
    let line = "{\"k\":\"\\\"\\n\\\"\\n\\\"\\n\\\"\\n\\\"\\n\\\"\\n\\\"\\n\\\"\\n\"}\n";
    while logical_1_8m.len() + line.len() <= 1_850_000 {
        logical_1_8m.push_str(line);
    }
    let wire_1_8m = serde_json::to_string(&logical_1_8m).unwrap();
    assert!(
        logical_1_8m.len() <= 2 * 1024 * 1024 && wire_1_8m.len() > 2 * 1024 * 1024,
        "precondition: logical={} <= 2MiB, wire={} > 2MiB",
        logical_1_8m.len(),
        wire_1_8m.len()
    );
    let blob_1_8m = zstd_orca_blob(&logical_1_8m);
    let (out_1_8m, rc_1_8m, deg_1_8m) = decode_orca_output_blob(&blob_1_8m);
    assert!(
        !deg_1_8m,
        "logical <=2 MiB output whose JSON.stringify >2 MiB must NOT degrade"
    );
    assert!(
        !out_1_8m.contains("[TRUNCATED_STRUCTURED_OUTPUT_BLOB]")
            && !out_1_8m.contains("[TRUNCATED_OUTPUT_BLOB]"),
        "non-truncated logical output must not get truncation marker"
    );
    assert!(rc_1_8m >= 1);
    assert!(!out_1_8m.contains("PlainUnder2MibSecret888"));
    assert!(out_1_8m.contains("WIRE_EXPAND_FULL_MARKER"));

    // End-to-end sync for BOTH (1) >2 MiB zstd_orca_blob (IncompleteCapped, zero leaks)
    // and (2) ~1.8 MiB wire-expanded zstd_orca_blob (Full, zero leaks)
    let td = common::TempTestDir::new("chx225-r2f1-e2e");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());
    let conn = init_mock_orca_db(&cfg.orca_db_path().unwrap());
    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;

    for (raw_id, blob, expected_comp) in [
        (
            "orca-r2f1-over2m",
            blob_over_2m,
            Completeness::IncompleteCapped,
        ),
        ("orca-r2f1-full18m", blob_1_8m, Completeness::Full),
    ] {
        conn.execute(
            "INSERT INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
            rusqlite::params![
                raw_id,
                json!({
                    "provider": "antigravity",
                    "createdAt": old_ms,
                    "updatedAt": old_ms,
                    "conversationName": raw_id,
                    "lease": { "claimStatus": "released" },
                    "location": { "workspaceId": "local::/tmp/ws-r2f1" }
                })
                .to_string()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO journal_items(session_id, epoch, item_id, ordinal, sequence, kind, message_role, payload_json, output_blob)
             VALUES (?1, 'e1', 'j1', 1, 1, 'tool-call', NULL, ?2, ?3)",
            rusqlite::params![
                raw_id,
                json!({"body": {"kind": "tool-call", "name": "run"}}).to_string(),
                blob
            ],
        )
        .unwrap();
        let sess_dir = cfg
            .orca_agy_sessions_dir_path()
            .unwrap()
            .join(orca_session_dir_hash(raw_id));
        fs::create_dir_all(sess_dir.join("brain/c1")).unwrap();
        fs::write(sess_dir.join("brain/c1/note.md"), "ok").unwrap();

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
                upload_batch_size: None,
                limit: None,
                dry_run: false,
                now_ms,
            },
            &mut backend,
            &store,
            &cred,
        )
        .unwrap();

        let sid = format!("orca:{raw_id}");
        let rec = backend.get_record_exact(&sid).unwrap().unwrap();
        assert_eq!(
            rec.completeness, expected_comp,
            "unexpected completeness for {sid}"
        );
        let det = backend.get_session(&sid, None, 500).unwrap().unwrap();
        let joined: String = det
            .chunks
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for secret in [
            "ZstdNestedSecret999",
            "7391",
            "654321",
            "MyPlainPassword999",
            "PlainUnder2MibSecret888",
        ] {
            assert!(
                !joined.contains(secret),
                "FTS5 chunks leaked {secret} for {sid}"
            );
            let hits = backend
                .search(&session_archive::model::SearchQuery {
                    query: secret.to_string(),
                    limit: 5,
                    ..Default::default()
                })
                .unwrap();
            assert!(hits.is_empty(), "FTS5 search matched leaked {secret}");
        }

        let rest_dir = td.path.join(format!("restored-{raw_id}"));
        run_restore_with_deps(
            &cfg,
            &RestoreOptions {
                session_id: sid,
                passphrase_file: None,
                out_dir: Some(rest_dir.clone()),
                no_re_evict: false,
                verify_only: false,
            },
            &backend,
            &store,
            &cred,
        )
        .unwrap();
        let ndjson = fs::read_to_string(rest_dir.join("transcript.ndjson")).unwrap();
        for secret in [
            "ZstdNestedSecret999",
            "7391",
            "654321",
            "MyPlainPassword999",
            "PlainUnder2MibSecret888",
        ] {
            assert!(
                !ndjson.contains(secret),
                "archive transcript.ndjson leaked {secret} for {raw_id}"
            );
        }
    }

    // 3. Wire > MAX_ORCA_BLOB_WIRE_BYTES (12 MiB + 64 B) cut right at:
    //    (a) trailing `\`, (b) partial `\u12`, (c) unpaired high surrogate `\uD83D`,
    //    and (d) mid multi-byte UTF-8 character.
    let wire_cap = 2 * 1024 * 1024 * 6 + 64;
    let json_prefix =
        "\"{\\\"password\\\":\\\"MyPlainPassword999\\\",\\\"credentials\\\":{\\\"pin\\\":4829}}\\n";
    for (label, boundary_seq) in [
        ("trailing_backslash", b"\\n".as_slice()),
        ("partial_u_hex", b"\\u0041".as_slice()),
        ("unpaired_high_surrogate", b"\\uD83D\\uDE00".as_slice()),
        ("mid_utf8_cjk", "中".as_bytes()),
    ] {
        // Place boundary_seq so wire_cap cuts inside it (1 byte after its start, or 6 bytes for high surrogate)
        let cut_into = match label {
            "trailing_backslash" => 1,
            "partial_u_hex" => 4,
            "unpaired_high_surrogate" => 6,
            "mid_utf8_cjk" => 1,
            _ => unreachable!(),
        };
        let pad_len = wire_cap - json_prefix.len() - cut_into;
        let mut wire = Vec::with_capacity(wire_cap + 64);
        wire.extend_from_slice(json_prefix.as_bytes());
        wire.extend(std::iter::repeat_n(b'z', pad_len));
        wire.extend_from_slice(boundary_seq);
        wire.extend_from_slice(b"tail\"");
        assert!(wire.len() > wire_cap);

        let blob = zstd_raw_orca_wire(&wire);
        let (out, rc, deg) = decode_orca_output_blob(&blob);
        assert!(deg, "wire-truncated case {label} must degrade");
        assert!(
            !out.contains("[CORRUPT_OUTPUT_BLOB]"),
            "wire-truncated case {label} must not misreport CORRUPT_OUTPUT_BLOB"
        );
        assert!(
            out.contains("[TRUNCATED_STRUCTURED_OUTPUT_BLOB]"),
            "wire-truncated case {label} missing structured truncation marker"
        );
        assert!(
            rc >= 2,
            "wire-truncated case {label} expected >=2 redactions, got {rc}"
        );
        assert!(
            !out.contains("MyPlainPassword999") && !out.contains("4829"),
            "wire-truncated case {label} leaked secret"
        );
    }
}

#[test]
fn chx227_agy_cli_tool_calls_and_error_redacted_index_extras() {
    use session_archive::model::SearchQuery;

    let td = common::TempTestDir::new("chx227-agy-tools");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let uuid = "88888888-1111-2222-3333-444444444401";
    let old_ms: i64 = 1_700_000_000_000;
    let conv = cfg.agy_cli_dir_path().unwrap().join("brain").join(uuid);
    fs::create_dir_all(conv.join(".system_generated/logs")).unwrap();
    let sk = ["sk-", "ToolCallSecret9988776655443322"].concat();
    let transcript = format!(
        "{{\"source\":\"USER\",\"type\":\"USER_INPUT\",\"created_at\":{old_ms},\"content\":\"run diagnostics\"}}\n\
         {{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":{},\"content\":\"\",\"tool_calls\":[{{\"name\":\"run_command\",\"args\":{{\"CommandLine\":\"cargo test --custom-flag-xyz --key {sk}\"}}}}]}}\n\
         {{\"source\":\"SYSTEM\",\"type\":\"GENERIC\",\"created_at\":{},\"error\":\"ERR_CODE_9981 password=SuperSecretErrPass999\"}}\n\
         {{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":{},\"content\":\"all done\"}}\n",
        old_ms + 1000,
        old_ms + 2000,
        old_ms + 3000,
    );
    let tpath = conv.join(".system_generated/logs/transcript_full.jsonl");
    fs::write(&tpath, transcript).unwrap();
    common::set_file_mtime_epoch_secs(&tpath, old_ms / 1000);

    let rep = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: Some(uuid.to_string()),
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(1),
            limit: None,
            dry_run: false,
            now_ms: old_ms + 20 * 86_400_000,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(rep.synced, 1);

    let tool_hits = backend
        .search(&SearchQuery {
            query: "--custom-flag-xyz".to_string(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(tool_hits.len(), 1);
    assert_eq!(tool_hits[0].kind, "tool-call");

    let err_hits = backend
        .search(&SearchQuery {
            query: "ERR_CODE_9981".to_string(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(err_hits.len(), 1);
    assert_eq!(err_hits[0].kind, "error");

    // Secrets must never leak into index
    for secret in ["ToolCallSecret9988776655443322", "SuperSecretErrPass999"] {
        assert!(
            backend
                .search(&SearchQuery {
                    query: secret.to_string(),
                    substring: true,
                    limit: 5,
                    ..Default::default()
                })
                .unwrap()
                .is_empty(),
            "secret {secret} leaked into local index"
        );
    }

    // Restored archive transcript.ndjson contains only archive chunks (no index_extras duplicates)
    let out_dir = td.path.join("restore-agy-tools");
    run_restore_with_deps(
        &cfg,
        &RestoreOptions {
            session_id: format!("agy-cli:{uuid}"),
            passphrase_file: None,
            out_dir: Some(out_dir.clone()),
            no_re_evict: false,
            verify_only: false,
        },
        &backend,
        &store,
        &cred,
    )
    .unwrap();
    let ndjson = fs::read_to_string(out_dir.join("transcript.ndjson")).unwrap();
    assert_eq!(ndjson.lines().count(), 2);
    assert!(!ndjson.contains("--custom-flag-xyz"));
    assert!(!ndjson.contains("ERR_CODE_9981"));
}

#[test]
fn chx227_dual_source_brain_artifacts_utf8_and_512kib_budget_cap() {
    use session_archive::model::SearchQuery;

    let td = common::TempTestDir::new("chx227-brain-artifacts");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let mut backend = SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let old_secs = old_ms / 1000;

    // 1. Orca session with brain plan.md, scratch/helper.py, .system_generated step output, and >128KiB CJK + >512KiB total
    let conn = init_mock_orca_db(&cfg.orca_db_path().unwrap());
    let orca_id = "orca-brain-art-1";
    conn.execute(
        "INSERT INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
        rusqlite::params![
            orca_id,
            json!({
                "provider": "antigravity",
                "createdAt": old_ms,
                "updatedAt": old_ms,
                "conversationName": "Orca Brain Artifacts",
                "lease": { "claimStatus": "released" },
                "location": { "workspaceId": "local::/tmp/ws-art" }
            })
            .to_string()
        ],
    )
    .unwrap();
    let orca_dir = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash(orca_id));
    let orca_brain = orca_dir.join("brain/conv-art");
    fs::create_dir_all(orca_brain.join("scratch")).unwrap();
    fs::create_dir_all(orca_brain.join(".system_generated/steps/1")).unwrap();
    fs::write(orca_brain.join("01_plan.md"), "# Plan\nPLAN_UNIQUE_ORCA\n").unwrap();
    fs::write(
        orca_brain.join("scratch/02_helper.py"),
        "def f(): return 'SCRATCH_HELPER_ORCA'\n",
    )
    .unwrap();
    fs::write(
        orca_brain.join(".system_generated/steps/1/output.txt"),
        "SYSGEN_STEP_NOISE_ORCA",
    )
    .unwrap();
    // > 128 KiB multi-byte Chinese file (50,000 * 3 = 150,000 bytes)
    fs::write(orca_brain.join("03_big_cjk.md"), "中".repeat(50_000)).unwrap();
    // Additional large text files (z-prefixed so they sort after scratch/) pushing cumulative total well over 512 KiB
    for i in 4..=8 {
        fs::write(
            orca_brain.join(format!("z{i}_bulk.md")),
            format!("BULK_FILE_{i}\n{}", "a".repeat(120 * 1024)),
        )
        .unwrap();
    }

    // 2. agy-cli session with brain plan.md, scratch/helper.py, and .system_generated step output
    let agy_id = "88888888-1111-2222-3333-444444444402";
    let agy_conv = cfg.agy_cli_dir_path().unwrap().join("brain").join(agy_id);
    fs::create_dir_all(agy_conv.join(".system_generated/logs")).unwrap();
    fs::create_dir_all(agy_conv.join(".system_generated/steps/1")).unwrap();
    fs::create_dir_all(agy_conv.join("scratch")).unwrap();
    fs::write(
        agy_conv.join(".system_generated/logs/transcript_full.jsonl"),
        format!("{{\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":{old_ms},\"content\":\"cli body\"}}\n"),
    )
    .unwrap();
    fs::write(agy_conv.join("plan.md"), "# CLI Plan\nPLAN_UNIQUE_AGY\n").unwrap();
    fs::write(
        agy_conv.join("scratch/helper.py"),
        "print('SCRATCH_HELPER_AGY')\n",
    )
    .unwrap();
    fs::write(
        agy_conv.join(".system_generated/steps/1/output.txt"),
        "SYSGEN_STEP_NOISE_AGY",
    )
    .unwrap();

    for p in [
        orca_brain.join("01_plan.md"),
        orca_brain.join("scratch/02_helper.py"),
        orca_brain.join(".system_generated/steps/1/output.txt"),
        orca_brain.join("03_big_cjk.md"),
        agy_conv.join(".system_generated/logs/transcript_full.jsonl"),
        agy_conv.join("plan.md"),
        agy_conv.join("scratch/helper.py"),
    ] {
        common::set_file_mtime_epoch_secs(&p, old_secs);
    }

    // Check extracted artifact total bytes <= 512 KiB including headers & truncation markers
    let orca_src = session_archive::source_orca::OrcaSource::new(
        cfg.orca_db_path().unwrap(),
        cfg.orca_agy_sessions_dir_path().unwrap(),
    );
    let orca_cands = orca_src.scan_candidates(&SourceFilter::default()).unwrap();
    let orca_ext = orca_src
        .extract_session(&orca_cands[0], &cfg.packaging)
        .unwrap();
    assert_eq!(orca_ext.meta.completeness, Completeness::Full);
    let art_chunks = &orca_ext.index_extras[orca_ext.index_artifact_offset..];
    assert!(!art_chunks.is_empty());
    let total_art_bytes: usize = art_chunks.iter().map(|c| c.text.len()).sum();
    assert!(
        total_art_bytes <= 512 * 1024,
        "total artifact index bytes ({total_art_bytes}) exceeded 512 KiB cap"
    );
    assert!(
        art_chunks
            .iter()
            .any(|c| c.text.contains("[ARTIFACT_INDEX_TRUNCATED]")),
        "expected UTF-8 truncation marker on >128KiB Chinese file"
    );

    // Sync both sources and verify search coverage & .system_generated exclusion
    let rep = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: None,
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
    assert_eq!(rep.synced, 2);

    for needle in [
        "PLAN_UNIQUE_ORCA",
        "SCRATCH_HELPER_ORCA",
        "PLAN_UNIQUE_AGY",
        "SCRATCH_HELPER_AGY",
    ] {
        let hits = backend
            .search(&SearchQuery {
                query: needle.to_string(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1, "expected artifact hit for {needle}");
        assert_eq!(hits[0].kind, "artifact");
        assert_eq!(hits[0].role, "file");
    }

    for noise in ["SYSGEN_STEP_NOISE_ORCA", "SYSGEN_STEP_NOISE_AGY"] {
        assert!(
            backend
                .search(&SearchQuery {
                    query: noise.to_string(),
                    substring: true,
                    limit: 5,
                    ..Default::default()
                })
                .unwrap()
                .is_empty(),
            ".system_generated file {noise} must NOT be indexed"
        );
    }
}

#[test]
fn chx227_archive_cap_and_max_chunks_isolation_serial_path() {
    use session_archive::model::{INDEX_VERSION, MAX_SESSION_CHUNKS};

    let td = common::TempTestDir::new("chx227-serial-isolation");
    let mut cfg = common::make_test_config(&td.path, "google_drive_stream");
    cfg.packaging.max_archive_unpacked_mib = 3;
    let cred = common::setup_passphrase(&cfg);
    let db_path = cfg.index_db_path().unwrap();
    let mut backend = SqliteFtsBackend::open(&db_path).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let old_secs = old_ms / 1000;

    // Session 1: right below 3 MiB archive cap; adding ~500 KiB index_extras would exceed 3 MiB
    let u1 = "88888888-1111-2222-3333-444444444403";
    let conv1 = cfg.agy_cli_dir_path().unwrap().join("brain").join(u1);
    fs::create_dir_all(conv1.join(".system_generated/logs")).unwrap();
    fs::create_dir_all(conv1.join(".user_uploaded")).unwrap();
    fs::write(
        conv1.join(".system_generated/logs/transcript_full.jsonl"),
        format!(
            "{{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":{old_ms},\"content\":\"serial quota body\",\"tool_calls\":[{{\"name\":\"run\",\"args\":{{\"cmd\":\"--serial-tool-flag\"}}}}]}}\n"
        ),
    )
    .unwrap();
    for idx in 1..=5 {
        fs::write(
            conv1.join(format!("doc{idx}.md")),
            format!("SERIAL_ART_{idx}\n{}", "q".repeat(120 * 1024)),
        )
        .unwrap();
    }
    let mut png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png_bytes.resize(2_000_000, 0x33);
    fs::write(conv1.join(".user_uploaded/near_cap.png"), &png_bytes).unwrap();
    common::set_file_mtime_epoch_secs(
        &conv1.join(".system_generated/logs/transcript_full.jsonl"),
        old_secs,
    );

    // Session 2: 16,380 archive chunks + tool_calls + brain plan -> local index capped at 16,384
    let u2 = "88888888-1111-2222-3333-444444444404";
    let conv2 = cfg.agy_cli_dir_path().unwrap().join("brain").join(u2);
    fs::create_dir_all(conv2.join(".system_generated/logs")).unwrap();
    let mut lines = String::with_capacity(16_384 * 60);
    for i in 0..16_379 {
        lines.push_str(&format!(
            "{{\"source\":\"USER\",\"created_at\":{old_ms},\"content\":\"s{i}\"}}\n"
        ));
    }
    lines.push_str(&format!(
        "{{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":{old_ms},\"content\":\"end\",\"tool_calls\":[{{\"name\":\"tc1\",\"args\":{{\"a\":1}}}},{{\"name\":\"tc2\",\"args\":{{\"a\":2}}}}]}}\n"
    ));
    fs::write(
        conv2.join(".system_generated/logs/transcript_full.jsonl"),
        lines,
    )
    .unwrap();
    fs::write(conv2.join("plan.md"), "SERIAL_CAP_PLAN\n".repeat(1200)).unwrap();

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
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(rep.synced, 2);

    let sid1 = format!("agy-cli:{u1}");
    let sid2 = format!("agy-cli:{u2}");
    let rec1 = backend.get_record_exact(&sid1).unwrap().unwrap();
    let rec2 = backend.get_record_exact(&sid2).unwrap().unwrap();
    assert_eq!(rec1.completeness, Completeness::Full);
    assert_eq!(rec1.index_version, INDEX_VERSION);
    assert_eq!(rec2.completeness, Completeness::Full);
    assert_eq!(rec2.chunk_count, MAX_SESSION_CHUNKS);

    // Restore verifies transcript.ndjson has exact archive chunks only
    let rest1 = td.path.join("restore-serial-1");
    run_restore_with_deps(
        &cfg,
        &RestoreOptions {
            session_id: sid1,
            passphrase_file: None,
            out_dir: Some(rest1.clone()),
            no_re_evict: false,
            verify_only: false,
        },
        &backend,
        &store,
        &cred,
    )
    .unwrap();
    let nd1 = fs::read_to_string(rest1.join("transcript.ndjson")).unwrap();
    assert_eq!(nd1.lines().count(), 1);
    assert!(!nd1.contains("SERIAL_ART_1"));

    let rest2 = td.path.join("restore-serial-2");
    run_restore_with_deps(
        &cfg,
        &RestoreOptions {
            session_id: sid2,
            passphrase_file: None,
            out_dir: Some(rest2.clone()),
            no_re_evict: false,
            verify_only: false,
        },
        &backend,
        &store,
        &cred,
    )
    .unwrap();
    let nd2 = fs::read_to_string(rest2.join("transcript.ndjson")).unwrap();
    assert_eq!(nd2.lines().count(), 16_380);
}

#[test]
fn chx227_post_prune_summary_refresh_and_version_snapshot_single_sync_reindex() {
    use session_archive::model::{INDEX_VERSION, MAX_SESSION_CHUNKS, SearchQuery};

    let td = common::TempTestDir::new("chx227-post-prune-reindex");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let db_path = cfg.index_db_path().unwrap();
    let mut backend = SqliteFtsBackend::open(&db_path).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let conn = init_mock_orca_db(&cfg.orca_db_path().unwrap());
    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let old_secs = old_ms / 1000;

    // --- Part A: Post-prune summary refresh preserves is_index_artifact=1 even when journal hits MAX_SESSION_CHUNKS ---
    let raw_a = "orca-post-prune-art";
    let sid_a = format!("orca:{raw_a}");
    conn.execute(
        "INSERT INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
        rusqlite::params![
            raw_a,
            json!({
                "provider": "antigravity",
                "createdAt": old_ms,
                "updatedAt": old_ms,
                "conversationName": "InitialPruneTitle",
                "lease": { "claimStatus": "released" },
                "location": { "workspaceId": "local::/tmp/ws-prune-a" }
            })
            .to_string()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO journal_items VALUES (?1,'e1','j0',0,0,'message','user',?2,NULL)",
        rusqlite::params![
            raw_a,
            json!({"body":{"kind":"message","role":"user","text":"initial journal msg"}})
                .to_string()
        ],
    )
    .unwrap();

    let dir_a = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash(raw_a));
    fs::create_dir_all(dir_a.join("brain/c1")).unwrap();
    let plan_a = dir_a.join("brain/c1/plan.md");
    fs::write(&plan_a, "# Saved Plan\nPRUNED_ARTIFACT_UNIQUE_KEY\n").unwrap();
    common::set_file_mtime_epoch_secs(&plan_a, old_secs);

    let r_a1 = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_a.to_string()),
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
    assert_eq!(r_a1.synced, 1);
    let orig_a = backend.get_record_exact(&sid_a).unwrap().unwrap();

    // Prune deletes local directory
    let p_a = run_prune_with_deps(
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
    assert_eq!(p_a.pruned, 1);
    assert!(!dir_a.exists());

    // First test version-only lag on missing-dir session (no summary change): dry-run zero writes, real sync upgrades version without deleting chunks!
    {
        let raw_idx = Connection::open(&db_path).unwrap();
        raw_idx
            .execute(
                "UPDATE sessions SET index_version = 1 WHERE session_id = ?1",
                rusqlite::params![&sid_a],
            )
            .unwrap();
    }
    let r_lag_dry = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_a.to_string()),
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
    assert_eq!(r_lag_dry.summary_refreshed, 1);
    assert_eq!(r_lag_dry.items[0].status, "would_refresh_summary");
    assert_eq!(
        backend
            .get_record_exact(&sid_a)
            .unwrap()
            .unwrap()
            .index_version,
        1
    );

    let r_lag_real = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_a.to_string()),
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
    assert_eq!(r_lag_real.summary_refreshed, 1);
    assert_eq!(r_lag_real.items[0].status, "summary_refreshed");
    assert_eq!(
        backend
            .get_record_exact(&sid_a)
            .unwrap()
            .unwrap()
            .index_version,
        INDEX_VERSION
    );
    assert_eq!(
        backend
            .search(&SearchQuery {
                query: "PRUNED_ARTIFACT_UNIQUE_KEY".to_string(),
                limit: 5,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );

    // Now update title AND surge journal to MAX_SESSION_CHUNKS (16,384) -> preserved artifact MUST survive and seq stays 0..16384!
    conn.execute(
        "UPDATE agent_session_records SET record_json = ?1 WHERE session_id = ?2",
        rusqlite::params![
            json!({
                "provider": "antigravity",
                "createdAt": old_ms,
                "updatedAt": old_ms + 9000,
                "conversationName": "PostPruneSurgedTitle",
                "lease": { "claimStatus": "released" },
                "location": { "workspaceId": "local::/tmp/ws-prune-a" }
            })
            .to_string(),
            raw_a
        ],
    )
    .unwrap();
    {
        let tx = conn.unchecked_transaction().unwrap();
        let mut ins = tx
            .prepare("INSERT INTO journal_items VALUES (?1,'e1',?2,?3,?3,'message','user',?4,NULL)")
            .unwrap();
        for i in 1..=MAX_SESSION_CHUNKS {
            ins.execute(rusqlite::params![
                raw_a,
                format!("j{i}"),
                i as i64,
                format!(
                    "{{\"body\":{{\"kind\":\"message\",\"role\":\"user\",\"text\":\"jm{i}\"}}}}"
                )
            ])
            .unwrap();
        }
        drop(ins);
        tx.commit().unwrap();
    }

    let r_a_surge = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_a.to_string()),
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
    assert_eq!(r_a_surge.summary_refreshed, 1);
    let rec_a_after = backend.get_record_exact(&sid_a).unwrap().unwrap();
    assert_eq!(rec_a_after.title, "PostPruneSurgedTitle");
    assert_eq!(rec_a_after.archive_rel_key, orig_a.archive_rel_key);
    assert_eq!(rec_a_after.content_fingerprint, orig_a.content_fingerprint);
    assert_eq!(rec_a_after.chunk_count, MAX_SESSION_CHUNKS);
    assert_eq!(
        backend
            .search(&SearchQuery {
                query: "PRUNED_ARTIFACT_UNIQUE_KEY".to_string(),
                limit: 5,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1,
        "preserved brain artifact must remain searchable after full-quota summary refresh"
    );
    assert_eq!(
        backend
            .search(&SearchQuery {
                query: "PostPruneSurgedTitle".to_string(),
                limit: 5,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );
    {
        let raw_idx = Connection::open(&db_path).unwrap();
        let (cnt, min_seq, max_seq, distinct_seq): (i64, i64, i64, i64) = raw_idx
            .query_row(
                "SELECT COUNT(*), MIN(seq), MAX(seq), COUNT(DISTINCT seq) FROM chunks WHERE session_id = ?1",
                rusqlite::params![&sid_a],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(cnt as usize, MAX_SESSION_CHUNKS);
        assert_eq!(min_seq, 0);
        assert_eq!(max_seq, (MAX_SESSION_CHUNKS - 1) as i64);
        assert_eq!(distinct_seq, cnt);
    }

    // --- Part B: index_version=1 + source_snapshot change -> dry-run -> sync (index_refreshed, 0 upload) -> 2nd sync (unchanged) -> prune --apply ---
    let raw_b = "orca-reindex-snap-combo";
    let sid_b = format!("orca:{raw_b}");
    conn.execute(
        "INSERT INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
        rusqlite::params![
            raw_b,
            json!({
                "provider": "antigravity",
                "createdAt": old_ms,
                "updatedAt": old_ms,
                "conversationName": "ReindexSnapCombo",
                "lease": { "claimStatus": "released" },
                "location": { "workspaceId": "local::/tmp/ws-combo" }
            })
            .to_string()
        ],
    )
    .unwrap();
    let dir_b = cfg
        .orca_agy_sessions_dir_path()
        .unwrap()
        .join(orca_session_dir_hash(raw_b));
    fs::create_dir_all(dir_b.join("brain/c1")).unwrap();
    fs::create_dir_all(dir_b.join("conversations")).unwrap();
    fs::write(dir_b.join("brain/c1/design.md"), "REINDEX_DESIGN_UNIQUE\n").unwrap();
    {
        let c = Connection::open(dir_b.join("conversations/a.db")).unwrap();
        c.execute_batch("CREATE TABLE t(x INT);").unwrap();
    }
    for p in [
        dir_b.join("brain/c1/design.md"),
        dir_b.join("conversations/a.db"),
    ] {
        common::set_file_mtime_epoch_secs(&p, old_secs);
    }

    let r_b1 = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_b.to_string()),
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
    assert_eq!(r_b1.synced, 1);
    let orig_b = backend.get_record_exact(&sid_b).unwrap().unwrap();

    // Simulate v1 legacy record (index_version=1, no artifact chunks) AND concurrent non-fingerprinted companion file change
    {
        let raw_idx = Connection::open(&db_path).unwrap();
        raw_idx
            .execute(
                "UPDATE sessions SET index_version = 1 WHERE session_id = ?1",
                rusqlite::params![&sid_b],
            )
            .unwrap();
        raw_idx
            .execute(
                "DELETE FROM chunks WHERE session_id = ?1 AND is_index_artifact = 1",
                rusqlite::params![&sid_b],
            )
            .unwrap();
    }
    fs::create_dir_all(dir_b.join("builtin")).unwrap();
    fs::write(dir_b.join("builtin/x.md"), "builtin-v2-changed").unwrap();
    common::set_file_mtime_epoch_secs(&dir_b.join("builtin/x.md"), old_secs);

    // 1) dry-run -> zero writes, status == "would_refresh_index"
    let r_b_dry = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_b.to_string()),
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
    assert_eq!(r_b_dry.synced, 0);
    assert_eq!(r_b_dry.summary_refreshed, 1);
    assert_eq!(r_b_dry.items[0].status, "would_refresh_index");
    assert_eq!(
        backend
            .get_record_exact(&sid_b)
            .unwrap()
            .unwrap()
            .index_version,
        1
    );

    // 2) First real sync -> 0 cloud uploads, status == "index_refreshed", both version and snapshot updated atomically
    let mut store_no_upload = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());
    store_no_upload.fail_put = true; // Proves zero cloud upload occurs!
    let r_b_reindex = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_b.to_string()),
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
        &store_no_upload,
        &cred,
    )
    .unwrap();
    assert_eq!(r_b_reindex.synced, 0);
    assert_eq!(r_b_reindex.summary_refreshed, 1);
    assert_eq!(r_b_reindex.items[0].status, "index_refreshed");
    let rec_b2 = backend.get_record_exact(&sid_b).unwrap().unwrap();
    assert_eq!(rec_b2.index_version, INDEX_VERSION);
    assert_eq!(rec_b2.archive_rel_key, orig_b.archive_rel_key);
    assert_eq!(
        backend
            .search(&SearchQuery {
                query: "REINDEX_DESIGN_UNIQUE".to_string(),
                limit: 5,
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );

    // 3) Second sync BEFORE prune -> immediately "unchanged"!
    let r_b_second = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Orca),
            session: Some(raw_b.to_string()),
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
        &store_no_upload,
        &cred,
    )
    .unwrap();
    assert_eq!(r_b_second.unchanged, 1);
    assert_eq!(r_b_second.items[0].status, "unchanged");

    // 4) Prune --apply passes all 6 gates on the first try!
    let p_b = run_prune_with_deps(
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
    assert_eq!(p_b.pruned, 1);
    assert!(!dir_b.exists());
}

#[test]
fn chx227_r2_f1_double_encoded_tool_args_redaction_multiline_fts_and_archive_invariance() {
    use session_archive::model::{INDEX_VERSION, SearchQuery};

    let td = common::TempTestDir::new("chx227-r2-f1-tool-args");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let db_path = cfg.index_db_path().unwrap();
    let mut backend = SqliteFtsBackend::open(&db_path).unwrap();
    let store = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());

    let uuid = "99999999-1111-2222-3333-444444444401";
    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    let old_secs = old_ms / 1000;

    // Short transcript.jsonl ONLY (no transcript_full.jsonl!) simulating real agy-cli double-encoded tool_calls[].args
    let conv = cfg.agy_cli_dir_path().unwrap().join("brain").join(uuid);
    fs::create_dir_all(conv.join(".system_generated/logs")).unwrap();

    let layer1_cmd = serde_json::to_string(
        "passphrase=SynthWord1\ncargo test --flag-f1 --password=\"SynthPass2\"\nrg target_sym",
    )
    .unwrap();
    let layer2_inner =
        serde_json::to_string("passphrase=SynthWord2Layer\ncargo clippy --flag-f2\nrg nested_sym")
            .unwrap();
    let layer2_cmd = serde_json::to_string(&layer2_inner).unwrap();
    let short_kv_obj =
        serde_json::to_string("{\"api_key\":\"k7x\",\"note\":\"safe_short_sibling\"}").unwrap();
    let nested_proxy_obj = serde_json::to_string(
        "{\"Proxy-Authorization\":\"WrappedProxy WrappedLine1\\nWrappedLine2\"}",
    )
    .unwrap();
    // 4-layer encoded string (> MAX_TOOL_ARG_UNWRAP_LAYERS=3) -> must fail-closed to [REDACTED]
    let over_l1 = serde_json::to_string("OverLayerSecret4").unwrap();
    let over_l2 = serde_json::to_string(&over_l1).unwrap();
    let over_l3 = serde_json::to_string(&over_l2).unwrap();
    let over_l4 = serde_json::to_string(&over_l3).unwrap();
    // Over-depth (9 nested objects >= MAX_TOOL_ARG_TREE_DEPTH=8) -> must fail-closed while preserving sibling
    let mut deep_obj = json!({"leaf": "OverDepthSecret9"});
    for _ in 0..8 {
        deep_obj = json!({"nested": deep_obj});
    }

    let planner_line = json!({
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": old_ms + 1000,
        "content": "checked tool calls",
        "tool_calls": [
            {"name": "noop_missing_args"},
            {"name": "noop_null_args", "args": null},
            {
                "name": "run_command",
                "args": {
                    "CommandLine": layer1_cmd,
                    "DoubleNestedCmd": layer2_cmd,
                    "EncodedJsonObj": short_kv_obj,
                    "Proxy-Authorization": "CustomProxy Line1Secret\nLine2ProxySecret",
                    "WrappedProxy": nested_proxy_obj,
                    "OverLayer": over_l4,
                    "BrokenQuoted": "\"--password=\\\"BrokenFrag",
                    "DeepTree": deep_obj,
                    "SafePath": "/repo/keep_sibling.rs"
                }
            }
        ]
    });
    let user_line = json!({
        "source": "USER",
        "type": "USER_INPUT",
        "created_at": old_ms,
        "content": "F1 double encoded fixture"
    });
    let tpath = conv.join(".system_generated/logs/transcript.jsonl");
    fs::write(&tpath, format!("{user_line}\n{planner_line}\n")).unwrap();
    common::set_file_mtime_epoch_secs(&tpath, old_secs);

    // Extract directly first to verify archive-side zero side-effects (chunks, redaction_count, completeness, fingerprint)
    let src = AgyCliSource::new(cfg.agy_cli_dir_path().unwrap());
    let cands = src.scan_candidates(&SourceFilter::default()).unwrap();
    assert_eq!(cands.len(), 1);
    let ext = src.extract_session(&cands[0], &cfg.packaging).unwrap();
    assert_eq!(ext.meta.completeness, Completeness::Full);
    assert_eq!(
        ext.chunks.len(),
        2,
        "archive chunks must stay strictly content-only"
    );
    assert_eq!(ext.prepared_files.len(), 1);
    let expected_fp = ext.meta.content_fingerprint.clone();
    let expected_redactions = ext.meta.redaction_count;

    // Sync via pipeline
    let rep = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: Some(uuid.to_string()),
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
    assert_eq!(rep.synced, 1);
    let sid = format!("agy-cli:{uuid}");
    let rec1 = backend.get_record_exact(&sid).unwrap().unwrap();
    assert_eq!(rec1.completeness, Completeness::Full);
    assert_eq!(rec1.content_fingerprint, expected_fp);
    assert_eq!(rec1.redaction_count, expected_redactions);

    // 1) Zero residue of ALL synthetic secrets across --substring, raw chunks.text, and chunks_fts MATCH
    let raw = Connection::open(&db_path).unwrap();
    let all_chunk_texts: String = {
        let mut stmt = raw
            .prepare("SELECT text FROM chunks WHERE session_id = ?1")
            .unwrap();
        stmt.query_map(rusqlite::params![&sid], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    };
    for secret in [
        "SynthWord1",
        "SynthWord2Layer",
        "SynthPass2",
        "k7x",
        "Line1Secret",
        "Line2ProxySecret",
        "WrappedLine1",
        "WrappedLine2",
        "OverLayerSecret4",
        "BrokenFrag",
        "OverDepthSecret9",
    ] {
        assert!(
            !all_chunk_texts.contains(secret),
            "raw SQLite chunks.text leaked secret '{secret}'"
        );
        assert!(
            backend
                .search(&SearchQuery {
                    query: secret.to_string(),
                    substring: true,
                    limit: 5,
                    ..Default::default()
                })
                .unwrap()
                .is_empty(),
            "substring search leaked secret '{secret}'"
        );
        let fts_cnt: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH ?1",
                rusqlite::params![format!("\"{secret}\"")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_cnt, 0, "chunks_fts MATCH leaked secret '{secret}'");
    }

    // 2) Multiline next-line first words & safe siblings MUST hit FTS5 directly (score < 0.0, kind == "tool-call")
    for token in [
        "cargo",
        "rg",
        "--flag-f1",
        "target_sym",
        "--flag-f2",
        "nested_sym",
        "safe_short_sibling",
        "keep_sibling",
    ] {
        let hits = backend
            .search(&SearchQuery {
                query: token.to_string(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            hits.len(),
            1,
            "expected FTS5 hit for multiline/sibling token '{token}', got {hits:?}"
        );
        assert_eq!(hits[0].kind, "tool-call");
        assert!(
            hits[0].score < 0.0,
            "token '{token}' must hit FTS5 directly (score < 0.0), got {}",
            hits[0].score
        );
    }

    // 3) In-place index_version 1 -> 2 reindex triggers 0 cloud uploads and preserves archive_rel_key & archive_sha256
    raw.execute(
        "UPDATE sessions SET index_version = 1 WHERE session_id = ?1",
        rusqlite::params![&sid],
    )
    .unwrap();
    let mut store_no_upload = common::MockCloudStore::new(cfg.archive_dir_path().unwrap());
    store_no_upload.fail_put = true;
    let rep_reindex = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: Some(uuid.to_string()),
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
        &store_no_upload,
        &cred,
    )
    .unwrap();
    assert_eq!(rep_reindex.synced, 0);
    assert_eq!(rep_reindex.summary_refreshed, 1);
    assert_eq!(rep_reindex.items[0].status, "index_refreshed");
    let rec2 = backend.get_record_exact(&sid).unwrap().unwrap();
    assert_eq!(rec2.index_version, INDEX_VERSION);
    assert_eq!(rec2.archive_rel_key, rec1.archive_rel_key);
    assert_eq!(rec2.archive_sha256, rec1.archive_sha256);
    assert_eq!(rec2.content_fingerprint, expected_fp);
}
