mod common;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::Connection;
use serde_json::json;
use session_archive::cloud_drive::LocalArchiveStore;
use session_archive::fs_guard::hash_file_sha256;
use session_archive::index_sqlite::SqliteFtsBackend;
use session_archive::model::{
    ArchiveError, ArchiveRecord, ArchiveStore, IndexStats, PutReceipt, RemoteFileStatus,
    SearchBackend, SearchHit, SearchQuery, SessionChunk, SessionDetail, SessionMeta, SourceKind,
    SourceSnapshot, StoreHealth, UploadPollState, orca_session_dir_hash, sha256_hex,
};
use session_archive::pipeline::{SyncOptions, run_sync_with_deps};

fn seed_agy_session(cfg: &session_archive::config::Config, uuid: &str, content: &str, old_ms: i64) {
    let conv = cfg.agy_cli_dir_path().unwrap().join("brain").join(uuid);
    let logs = conv.join(".system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let p = logs.join("transcript_full.jsonl");
    fs::write(
        &p,
        format!(
            "{{\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":{old_ms},\"content\":\"{content}\"}}\n"
        ),
    )
    .unwrap();
    common::set_file_mtime_epoch_secs(&p, old_ms / 1000);
}

#[derive(Clone)]
enum PollBehavior {
    ConfirmAfter(usize),
    AlwaysPending,
    FailFinalizeIntegrity,
}

struct BatchMockStore {
    root: PathBuf,
    timeout_secs: u64,
    health_calls: AtomicUsize,
    put_calls: AtomicUsize,
    stage_calls: AtomicUsize,
    poll_calls: AtomicUsize,
    finalize_calls: AtomicUsize,
    fail_stage_on_call: Option<usize>,
    fail_finalize_with_secret: bool,
    poll_plan_by_order: Mutex<Vec<PollBehavior>>,
    key_behavior: Mutex<HashMap<String, PollBehavior>>,
    staged_order: Mutex<Vec<String>>,
    confirmed_order: Mutex<Vec<String>>,
}

impl BatchMockStore {
    fn new(root: PathBuf, timeout_secs: u64) -> Self {
        fs::create_dir_all(&root).unwrap();
        Self {
            root,
            timeout_secs,
            health_calls: AtomicUsize::new(0),
            put_calls: AtomicUsize::new(0),
            stage_calls: AtomicUsize::new(0),
            poll_calls: AtomicUsize::new(0),
            finalize_calls: AtomicUsize::new(0),
            fail_stage_on_call: None,
            fail_finalize_with_secret: false,
            poll_plan_by_order: Mutex::new(Vec::new()),
            key_behavior: Mutex::new(HashMap::new()),
            staged_order: Mutex::new(Vec::new()),
            confirmed_order: Mutex::new(Vec::new()),
        }
    }

    fn set_poll_plan(&self, plan: Vec<PollBehavior>) {
        *self.poll_plan_by_order.lock().unwrap() = plan;
    }
}

impl ArchiveStore for BatchMockStore {
    fn store_kind(&self) -> &'static str {
        "google_drive_stream"
    }
    fn archive_dir(&self) -> &Path {
        &self.root
    }
    fn root_id(&self) -> Result<String, ArchiveError> {
        let canon = fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        Ok(sha256_hex(canon.to_string_lossy().as_bytes())[..16].to_string())
    }
    fn health_check(&self) -> Result<StoreHealth, ArchiveError> {
        self.health_calls.fetch_add(1, Ordering::SeqCst);
        Ok(StoreHealth {
            store_kind: self.store_kind().to_string(),
            archive_dir: self.root.to_string_lossy().into_owned(),
            root_id: self.root_id()?,
            is_ubiquitous: true,
            ok: true,
            message: "batch mock ok".to_string(),
        })
    }
    fn put_staged(
        &self,
        staged_path: &Path,
        rel_key: &str,
        expected_sha256: &str,
    ) -> Result<PutReceipt, ArchiveError> {
        self.put_calls.fetch_add(1, Ordering::SeqCst);
        let dst = self.root.join(rel_key);
        if let Some(p) = dst.parent() {
            fs::create_dir_all(p)?;
        }
        fs::copy(staged_path, &dst)?;
        let (sha, bytes) = hash_file_sha256(&dst)?;
        assert_eq!(sha, expected_sha256);
        Ok(PutReceipt {
            rel_key: rel_key.to_string(),
            sha256: sha,
            bytes,
            cloud_uploaded: true,
            cloud_evicted: true,
            reused_existing: false,
        })
    }
    fn query_remote_status(&self, rel_key: &str) -> Result<RemoteFileStatus, ArchiveError> {
        let exists = self.root.join(rel_key).is_file();
        Ok(RemoteFileStatus {
            exists,
            is_ubiquitous: true,
            is_uploaded: exists,
            is_uploading: false,
            has_upload_error: false,
            allocated_bytes: Some(0),
        })
    }
    fn fetch_to_temp(
        &self,
        rel_key: &str,
        expected_sha256: &str,
        staging_dir: &Path,
        _re_evict: bool,
    ) -> Result<(PathBuf, bool), ArchiveError> {
        fs::create_dir_all(staging_dir)?;
        let dst = staging_dir.join("batch-fetch.age");
        fs::copy(self.root.join(rel_key), &dst)?;
        let (sha, _) = hash_file_sha256(&dst)?;
        assert_eq!(sha, expected_sha256);
        Ok((dst, true))
    }
    fn supports_batch_upload(&self) -> bool {
        true
    }
    fn upload_timeout_secs(&self) -> u64 {
        self.timeout_secs
    }
    fn stage_to_store(
        &self,
        staged_path: &Path,
        rel_key: &str,
        _expected_sha256: &str,
    ) -> Result<bool, ArchiveError> {
        let call_idx = self.stage_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail_stage_on_call == Some(call_idx) {
            return Err(ArchiveError::SafetyRefused(format!(
                "simulated stage failure on call #{call_idx}"
            )));
        }
        let dst = self.root.join(rel_key);
        if let Some(p) = dst.parent() {
            fs::create_dir_all(p)?;
        }
        fs::copy(staged_path, &dst)?;
        let mut order = self.staged_order.lock().unwrap();
        let idx = order.len();
        order.push(rel_key.to_string());
        let behavior = self
            .poll_plan_by_order
            .lock()
            .unwrap()
            .get(idx)
            .cloned()
            .unwrap_or(PollBehavior::ConfirmAfter(0));
        self.key_behavior
            .lock()
            .unwrap()
            .insert(rel_key.to_string(), behavior);
        Ok(false)
    }
    fn poll_staged_upload(&self, rel_key: &str) -> Result<UploadPollState, ArchiveError> {
        self.poll_calls.fetch_add(1, Ordering::SeqCst);
        let mut map = self.key_behavior.lock().unwrap();
        let entry = map
            .entry(rel_key.to_string())
            .or_insert(PollBehavior::ConfirmAfter(0));
        match entry {
            PollBehavior::ConfirmAfter(rem) => {
                if *rem > 0 {
                    *rem -= 1;
                    Ok(UploadPollState::Pending)
                } else {
                    self.confirmed_order
                        .lock()
                        .unwrap()
                        .push(rel_key.to_string());
                    Ok(UploadPollState::Confirmed)
                }
            }
            PollBehavior::AlwaysPending => Ok(UploadPollState::Pending),
            PollBehavior::FailFinalizeIntegrity => Ok(UploadPollState::Confirmed),
        }
    }
    fn finalize_staged_upload(
        &self,
        rel_key: &str,
        expected_sha256: &str,
        reused_existing: bool,
    ) -> Result<PutReceipt, ArchiveError> {
        self.finalize_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_finalize_with_secret {
            let sk = ["sk-", "FlushSecondarySecret999888"].concat();
            return Err(ArchiveError::RuntimeIo(format!(
                "secondary flush failed with {sk}"
            )));
        }
        let beh = self.key_behavior.lock().unwrap().get(rel_key).cloned();
        if matches!(beh, Some(PollBehavior::FailFinalizeIntegrity)) {
            return Err(ArchiveError::IntegrityViolation(format!(
                "pre-eviction digest mismatch on {rel_key}"
            )));
        }
        let (sha, bytes) = hash_file_sha256(&self.root.join(rel_key))?;
        assert_eq!(sha, expected_sha256);
        Ok(PutReceipt {
            rel_key: rel_key.to_string(),
            sha256: sha,
            bytes,
            cloud_uploaded: true,
            cloud_evicted: true,
            reused_existing,
        })
    }
}

struct InstrumentedBackend {
    inner: SqliteFtsBackend,
    commit_calls: usize,
    summary_update_calls: usize,
    snapshot_refresh_calls: usize,
    prune_pending_calls: usize,
    pruned_calls: usize,
    commit_counts_by_id: HashMap<String, usize>,
    get_record_saw_existing: Mutex<Vec<(String, bool)>>,
    fail_summary_update: bool,
    fail_snapshot_refresh: bool,
    fail_commit_on_call: Option<usize>,
}

impl InstrumentedBackend {
    fn new(inner: SqliteFtsBackend) -> Self {
        Self {
            inner,
            commit_calls: 0,
            summary_update_calls: 0,
            snapshot_refresh_calls: 0,
            prune_pending_calls: 0,
            pruned_calls: 0,
            commit_counts_by_id: HashMap::new(),
            get_record_saw_existing: Mutex::new(Vec::new()),
            fail_summary_update: false,
            fail_snapshot_refresh: false,
            fail_commit_on_call: None,
        }
    }
}

impl SearchBackend for InstrumentedBackend {
    fn commit_synced_session(
        &mut self,
        meta: &SessionMeta,
        chunks: &[SessionChunk],
        record: &ArchiveRecord,
    ) -> Result<(), ArchiveError> {
        self.commit_calls += 1;
        if self.fail_commit_on_call == Some(self.commit_calls) {
            return Err(ArchiveError::Sqlite(format!(
                "simulated commit failure on call #{}",
                self.commit_calls
            )));
        }
        *self
            .commit_counts_by_id
            .entry(meta.session_id.clone())
            .or_default() += 1;
        self.inner.commit_synced_session(meta, chunks, record)
    }
    fn update_summary_only_preserving_archive(
        &mut self,
        meta: &SessionMeta,
        chunks: &[SessionChunk],
        synced_at_ms: i64,
    ) -> Result<(), ArchiveError> {
        self.summary_update_calls += 1;
        if self.fail_summary_update {
            return Err(ArchiveError::Sqlite(
                "simulated summary update failure".to_string(),
            ));
        }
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
        self.snapshot_refresh_calls += 1;
        if self.fail_snapshot_refresh {
            return Err(ArchiveError::Sqlite(
                "simulated snapshot refresh failure".to_string(),
            ));
        }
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
        let res = self.inner.get_record_exact(session_id)?;
        self.get_record_saw_existing
            .lock()
            .unwrap()
            .push((session_id.to_string(), res.is_some()));
        Ok(res)
    }
    fn mark_prune_pending(&mut self, session_id: &str) -> Result<(), ArchiveError> {
        self.prune_pending_calls += 1;
        self.inner.mark_prune_pending(session_id)
    }
    fn mark_pruned(
        &mut self,
        session_id: &str,
        pruned_at_ms: i64,
        reclaimed_bytes: u64,
    ) -> Result<(), ArchiveError> {
        self.pruned_calls += 1;
        self.inner
            .mark_pruned(session_id, pruned_at_ms, reclaimed_bytes)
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
fn dry_run_performs_zero_store_and_db_writes_for_batch_1_and_16() {
    let td = common::TempTestDir::new("batch-dry-run");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let old_ms = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;
    seed_agy_session(&cfg, "11111111-1111-1111-1111-111111111101", "dry1", old_ms);
    seed_agy_session(&cfg, "11111111-1111-1111-1111-111111111102", "dry2", old_ms);

    for batch_sz in [1usize, 16usize] {
        let mut backend = InstrumentedBackend::new(
            SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap(),
        );
        let store = BatchMockStore::new(cfg.archive_dir_path().unwrap(), 5);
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
                upload_batch_size: Some(batch_sz),
                limit: None,
                dry_run: true,
                now_ms,
            },
            &mut backend,
            &store,
            &cred,
        )
        .unwrap();
        assert!(rep.dry_run);
        assert_eq!(rep.synced, 2);
        assert_eq!(store.health_calls.load(Ordering::SeqCst), 0);
        assert_eq!(store.put_calls.load(Ordering::SeqCst), 0);
        assert_eq!(store.stage_calls.load(Ordering::SeqCst), 0);
        assert_eq!(store.poll_calls.load(Ordering::SeqCst), 0);
        assert_eq!(store.finalize_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.commit_calls, 0);
        assert_eq!(backend.summary_update_calls, 0);
        assert_eq!(backend.snapshot_refresh_calls, 0);
        assert_eq!(backend.prune_pending_calls, 0);
        assert_eq!(backend.pruned_calls, 0);
    }
}

#[test]
fn five_sessions_batch_3_out_of_order_confirm_health_check_twice_and_empty_staging() {
    let td = common::TempTestDir::new("batch-5-of-3");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let old_ms = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;

    for i in 1..=5 {
        seed_agy_session(
            &cfg,
            &format!("22222222-2222-2222-2222-22222222220{i}"),
            &format!("msg-{i}"),
            old_ms,
        );
    }

    let mut backend =
        InstrumentedBackend::new(SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap());
    let store = BatchMockStore::new(cfg.archive_dir_path().unwrap(), 5);
    // Batch 1 (#1,#2,#3): confirm order #3 (0 waits), #1 (1 wait), #2 (2 waits)
    store.set_poll_plan(vec![
        PollBehavior::ConfirmAfter(1),
        PollBehavior::ConfirmAfter(2),
        PollBehavior::ConfirmAfter(0),
        PollBehavior::ConfirmAfter(0),
        PollBehavior::ConfirmAfter(0),
    ]);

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
            upload_batch_size: Some(3),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    assert_eq!(rep.synced, 5);
    assert_eq!(store.health_calls.load(Ordering::SeqCst), 2);
    assert_eq!(store.put_calls.load(Ordering::SeqCst), 0);
    assert_eq!(store.stage_calls.load(Ordering::SeqCst), 5);
    assert_eq!(backend.commit_calls, 5);
    assert_eq!(
        fs::read_dir(cfg.staging_dir_path().unwrap())
            .unwrap()
            .count(),
        0,
        "staging_dir must be empty after batch upload"
    );
    let staged = store.staged_order.lock().unwrap().clone();
    let confirmed = store.confirmed_order.lock().unwrap().clone();
    assert_eq!(confirmed[0], staged[2], "#3 must confirm first");
    assert_eq!(confirmed[1], staged[0], "#1 must confirm second");
    assert_eq!(confirmed[2], staged[1], "#2 must confirm third");
}

#[test]
fn multi_failure_in_single_batch_locates_all_failures_and_commits_survivor_once() {
    let td = common::TempTestDir::new("batch-multi-fail");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let old_ms = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;

    let u1 = "33333333-3333-3333-3333-333333333301";
    let u2 = "33333333-3333-3333-3333-333333333302";
    let u3 = "33333333-3333-3333-3333-333333333303";
    seed_agy_session(&cfg, u1, "fail-integrity", old_ms);
    seed_agy_session(&cfg, u2, "succeed-clean", old_ms);
    seed_agy_session(&cfg, u3, "fail-timeout", old_ms);

    let mut backend =
        InstrumentedBackend::new(SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap());
    // timeout_secs=0 makes AlwaysPending time out immediately after poll #1 without sleeping
    let store = BatchMockStore::new(cfg.archive_dir_path().unwrap(), 0);
    store.set_poll_plan(vec![
        PollBehavior::FailFinalizeIntegrity, // first failure -> IntegrityViolation (exit 4)
        PollBehavior::ConfirmAfter(0),       // survivor -> committed once
        PollBehavior::AlwaysPending,         // second failure -> UploadTimeout appended
    ]);

    let err = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(3),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap_err();
    assert_eq!(
        err.exit_code(),
        4,
        "first error exit code (4) must be preserved"
    );
    let msg = err.to_string();
    let staged = store.staged_order.lock().unwrap().clone();
    assert!(
        msg.contains(&format!("agy-cli:{u1}")),
        "missing first failing session_id: {msg}"
    );
    assert!(
        msg.contains(&staged[0]),
        "missing first failing rel_key: {msg}"
    );
    assert!(
        msg.contains(&format!("agy-cli:{u3}")),
        "missing second failing session_id: {msg}"
    );
    assert!(
        msg.contains(&staged[2]),
        "missing second failing rel_key: {msg}"
    );

    assert_eq!(backend.commit_calls, 1);
    assert_eq!(
        backend.commit_counts_by_id.get(&format!("agy-cli:{u2}")),
        Some(&1),
        "surviving item must be committed exactly once"
    );
    let rec2 = backend
        .get_record_exact(&format!("agy-cli:{u2}"))
        .unwrap()
        .unwrap();
    assert!(rec2.cloud_evicted);
}

#[test]
fn duplicate_session_id_pre_flushes_and_serial_paths_bypass_batch_methods() {
    let td = common::TempTestDir::new("batch-dup-and-serial");
    let cfg = common::make_test_config(&td.path, "google_drive_stream");
    let cred = common::setup_passphrase(&cfg);
    let old_ms = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;

    // 1. Two Codex rollout files sharing payload.id -> duplicate session_id candidates!
    // rollout-a is Full; rollout-b has a malformed line (IncompleteCapped). Because pre-flush
    // commits rollout-a BEFORE rollout-b calls get_record_exact, rollout-b sees existing Full
    // and is skipped_refuse_downgrade instead of overwriting!
    let codex_dir = cfg.codex_sessions_dir_path().unwrap().join("2026/10/01");
    fs::create_dir_all(&codex_dir).unwrap();
    let body_full = "{\"type\":\"session_meta\",\"timestamp\":\"2026-10-01T10:00:00Z\",\"payload\":{\"id\":\"dup-codex-1\",\"cwd\":\"/tmp/p\"}}\n\
                     {\"type\":\"event_msg\",\"timestamp\":\"2026-10-01T10:01:00Z\",\"payload\":{\"message\":\"same\"}}\n";
    let body_broken = "{\"type\":\"session_meta\",\"timestamp\":\"2026-10-01T10:00:00Z\",\"payload\":{\"id\":\"dup-codex-1\",\"cwd\":\"/tmp/p\"}}\n\
                       not-valid-json-line\n";
    let f1 = codex_dir.join("rollout-a.jsonl");
    let f2 = codex_dir.join("rollout-b.jsonl");
    fs::write(&f1, body_full).unwrap();
    fs::write(&f2, body_broken).unwrap();
    common::set_file_mtime_epoch_secs(&f1, old_ms / 1000);
    common::set_file_mtime_epoch_secs(&f2, old_ms / 1000);

    let mut backend =
        InstrumentedBackend::new(SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap());
    let store = BatchMockStore::new(cfg.archive_dir_path().unwrap(), 5);
    let rep = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::Codex),
            session: None,
            older_than_days: None,
            include_open: false,
            no_cloud: false,
            no_evict: false,
            upload_timeout_secs: None,
            upload_batch_size: Some(16),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &store,
        &cred,
    )
    .unwrap();
    // Pre-flush before second candidate commits first Full record -> second sees existing Full & refuses downgrade!
    assert_eq!(rep.synced, 1);
    assert_eq!(rep.skipped, 1);
    assert!(
        rep.items
            .iter()
            .any(|i| i.status == "skipped_refuse_downgrade")
    );
    assert_eq!(backend.commit_calls, 1);
    assert_eq!(
        *backend.get_record_saw_existing.lock().unwrap(),
        vec![
            ("codex:dup-codex-1".to_string(), false),
            ("codex:dup-codex-1".to_string(), true),
        ]
    );

    // 2. batch_size=1 on BatchMockStore -> uses ONLY put_staged (zero batch methods)
    seed_agy_session(
        &cfg,
        "44444444-4444-4444-4444-444444444401",
        "serial1",
        old_ms,
    );
    let store_s1 = BatchMockStore::new(cfg.archive_dir_path().unwrap(), 5);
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
        &store_s1,
        &cred,
    )
    .unwrap();
    assert_eq!(store_s1.put_calls.load(Ordering::SeqCst), 1);
    assert_eq!(store_s1.stage_calls.load(Ordering::SeqCst), 0);
    assert_eq!(store_s1.poll_calls.load(Ordering::SeqCst), 0);
    assert_eq!(store_s1.finalize_calls.load(Ordering::SeqCst), 0);

    // 3. LocalArchiveStore takes sequential path even when batch_size=16
    seed_agy_session(
        &cfg,
        "44444444-4444-4444-4444-444444444402",
        "local1",
        old_ms,
    );
    let local_store = LocalArchiveStore::new(cfg.local_archive_dir_path().unwrap());
    let rep_loc = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source: Some(SourceKind::AgyCli),
            session: Some("44444444-4444-4444-4444-444444444402".to_string()),
            older_than_days: None,
            include_open: false,
            no_cloud: true,
            no_evict: true,
            upload_timeout_secs: None,
            upload_batch_size: Some(16),
            limit: None,
            dry_run: false,
            now_ms,
        },
        &mut backend,
        &local_store,
        &cred,
    )
    .unwrap();
    assert_eq!(rep_loc.synced, 1);
}

#[test]
fn unified_error_exit_drains_prior_batch_on_summary_snapshot_stage_and_commit_failures() {
    let old_ms: i64 = 1_700_000_000_000;
    let now_ms = old_ms + 20 * 86_400_000;

    // Helper to create Orca DB with two sessions where #1 is new and #2 triggers a specific error
    let setup_orca = |prefix: &str| {
        let td = common::TempTestDir::new(prefix);
        let cfg = common::make_test_config(&td.path, "google_drive_stream");
        let cred = common::setup_passphrase(&cfg);
        let db_path = cfg.orca_db_path().unwrap();
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_session_records (
                session_id TEXT PRIMARY KEY,
                record_json TEXT NOT NULL,
                adopted_native_id TEXT GENERATED ALWAYS AS (NULL) VIRTUAL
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
        (td, cfg, cred, conn)
    };

    let insert_orca = |conn: &Connection,
                       cfg: &session_archive::config::Config,
                       raw_id: &str,
                       title: &str,
                       with_dir: bool| {
        conn.execute(
            "INSERT OR REPLACE INTO agent_session_records(session_id, record_json) VALUES (?1, ?2)",
            rusqlite::params![
                raw_id,
                json!({
                    "provider": "antigravity",
                    "createdAt": old_ms,
                    "updatedAt": old_ms,
                    "conversationName": title,
                    "lease": { "claimStatus": "released" },
                    "location": { "workspaceId": "local::/tmp/ws" }
                })
                .to_string()
            ],
        )
        .unwrap();
        if with_dir {
            let d = cfg
                .orca_agy_sessions_dir_path()
                .unwrap()
                .join(orca_session_dir_hash(raw_id));
            fs::create_dir_all(d.join("brain/c1")).unwrap();
            fs::write(d.join("brain/c1/a.md"), format!("body {raw_id}")).unwrap();
        }
    };

    // Case 1: update_summary_only_preserving_archive fails on item #2 -> item #1 drained & committed once!
    {
        let (_td, cfg, cred, conn) = setup_orca("err-summary");
        insert_orca(&conn, &cfg, "orca-b-second", "Original Title", true);
        let mut backend = InstrumentedBackend::new(
            SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap(),
        );
        let store = BatchMockStore::new(cfg.archive_dir_path().unwrap(), 5);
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
                upload_batch_size: Some(4),
                limit: None,
                dry_run: false,
                now_ms,
            },
            &mut backend,
            &store,
            &cred,
        )
        .unwrap();
        // Remove dir of orca-b-second & update title so it hits update_summary_only_preserving_archive,
        // and add new orca-a-first that sorts BEFORE orca-b-second!
        fs::remove_dir_all(
            cfg.orca_agy_sessions_dir_path()
                .unwrap()
                .join(orca_session_dir_hash("orca-b-second")),
        )
        .unwrap();
        insert_orca(&conn, &cfg, "orca-b-second", "Updated Title", false);
        insert_orca(&conn, &cfg, "orca-a-first", "New First", true);
        backend.fail_summary_update = true;
        let err = run_sync_with_deps(
            &cfg,
            &SyncOptions {
                source: Some(SourceKind::Orca),
                session: None,
                older_than_days: None,
                include_open: false,
                no_cloud: false,
                no_evict: false,
                upload_timeout_secs: None,
                upload_batch_size: Some(4),
                limit: None,
                dry_run: false,
                now_ms,
            },
            &mut backend,
            &store,
            &cred,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert_eq!(
            backend.commit_counts_by_id.get("orca:orca-a-first"),
            Some(&1)
        );
    }

    // Case 2: refresh_source_snapshot_preserving_archive fails on item #2 -> item #1 drained & committed once!
    {
        let (_td, cfg, cred, conn) = setup_orca("err-snap");
        insert_orca(&conn, &cfg, "orca-b-second", "Snap Test", true);
        let mut backend = InstrumentedBackend::new(
            SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap(),
        );
        let store = BatchMockStore::new(cfg.archive_dir_path().unwrap(), 5);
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
                upload_batch_size: Some(4),
                limit: None,
                dry_run: false,
                now_ms,
            },
            &mut backend,
            &store,
            &cred,
        )
        .unwrap();
        // Add excluded runtime file in orca-b-second so it triggers refresh_source_snapshot_preserving_archive
        let d2 = cfg
            .orca_agy_sessions_dir_path()
            .unwrap()
            .join(orca_session_dir_hash("orca-b-second"));
        fs::create_dir_all(d2.join("conversations")).unwrap();
        fs::write(d2.join("conversations/x.db"), "changed").unwrap();
        insert_orca(&conn, &cfg, "orca-a-first", "New First", true);
        backend.fail_snapshot_refresh = true;
        let err = run_sync_with_deps(
            &cfg,
            &SyncOptions {
                source: Some(SourceKind::Orca),
                session: None,
                older_than_days: None,
                include_open: false,
                no_cloud: false,
                no_evict: false,
                upload_timeout_secs: None,
                upload_batch_size: Some(4),
                limit: None,
                dry_run: false,
                now_ms,
            },
            &mut backend,
            &store,
            &cred,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert_eq!(
            backend.commit_counts_by_id.get("orca:orca-a-first"),
            Some(&1)
        );
    }

    // Case 3: stage_to_store fails on item #2 (exit 4) AND secondary flush fails with secret ->
    // primary exit code (4) preserved + secondary error redacted!
    {
        let (_td, cfg, cred, _conn) = setup_orca("err-stage-and-secondary");
        seed_agy_session(&cfg, "55555555-5555-5555-5555-555555555501", "s1", old_ms);
        seed_agy_session(&cfg, "55555555-5555-5555-5555-555555555502", "s2", old_ms);
        let mut backend = InstrumentedBackend::new(
            SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap(),
        );
        let mut store = BatchMockStore::new(cfg.archive_dir_path().unwrap(), 5);
        store.fail_stage_on_call = Some(2);
        store.fail_finalize_with_secret = true;
        let err = run_sync_with_deps(
            &cfg,
            &SyncOptions {
                source: Some(SourceKind::AgyCli),
                session: None,
                older_than_days: None,
                include_open: false,
                no_cloud: false,
                no_evict: false,
                upload_timeout_secs: None,
                upload_batch_size: Some(4),
                limit: None,
                dry_run: false,
                now_ms,
            },
            &mut backend,
            &store,
            &cred,
        )
        .unwrap_err();
        assert_eq!(
            err.exit_code(),
            4,
            "primary SafetyRefused exit 4 must be preserved"
        );
        let msg = err.to_string();
        assert!(msg.contains("flush error:"));
        assert!(msg.contains("[REDACTED]"));
        assert!(!msg.contains("FlushSecondarySecret999888"));
    }

    // Case 4: commit_synced_session fails on item #1 inside flush -> item #2 still commits cleanly once!
    {
        let (_td, cfg, cred, _conn) = setup_orca("err-commit");
        let u1 = "66666666-6666-6666-6666-666666666611";
        let u2 = "66666666-6666-6666-6666-666666666612";
        seed_agy_session(&cfg, u1, "c1", old_ms);
        seed_agy_session(&cfg, u2, "c2", old_ms);
        let mut backend = InstrumentedBackend::new(
            SqliteFtsBackend::open(&cfg.index_db_path().unwrap()).unwrap(),
        );
        backend.fail_commit_on_call = Some(1);
        let store = BatchMockStore::new(cfg.archive_dir_path().unwrap(), 5);
        let err = run_sync_with_deps(
            &cfg,
            &SyncOptions {
                source: Some(SourceKind::AgyCli),
                session: None,
                older_than_days: None,
                include_open: false,
                no_cloud: false,
                no_evict: false,
                upload_timeout_secs: None,
                upload_batch_size: Some(4),
                limit: None,
                dry_run: false,
                now_ms,
            },
            &mut backend,
            &store,
            &cred,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(err.to_string().contains(&format!("agy-cli:{u1}")));
        assert_eq!(
            backend.commit_counts_by_id.get(&format!("agy-cli:{u2}")),
            Some(&1)
        );
    }
}
