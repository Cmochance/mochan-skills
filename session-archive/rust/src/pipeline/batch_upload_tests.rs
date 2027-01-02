use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::*;
use crate::model::{
    ArchiveRecord, Completeness, ExpectedRestoreIdentity, IndexStats, PutReceipt, RemoteFileStatus,
    SearchHit, SearchQuery, SessionDetail, SourceKind, SourceSnapshot, StoreHealth,
};

static UNIT_SEQ: AtomicU64 = AtomicU64::new(1);

fn dummy_meta(id: &str) -> SessionMeta {
    SessionMeta {
        session_id: format!("orca:{id}"),
        source: SourceKind::Orca,
        raw_id: id.to_string(),
        provider: "antigravity".to_string(),
        title: id.to_string(),
        workspace: "/tmp".to_string(),
        workspace_path_known: true,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
        is_open_or_active: false,
        content_fingerprint: "fp".to_string(),
        completeness: Completeness::Full,
        redaction_count: 0,
        local_source_bytes: 10,
        source_snapshot: SourceSnapshot::default(),
    }
}

fn make_temp_file(tag: &str, bytes: usize) -> (PathBuf, TempFileGuard) {
    let id = UNIT_SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "sa-batch-unit-{tag}-{}-{id}.tmp",
        std::process::id()
    ));
    fs::write(&p, vec![b'x'; bytes]).unwrap();
    let guard = TempFileGuard::new(p.clone());
    (p, guard)
}

struct CountingBackend {
    commits: Vec<String>,
}

impl SearchBackend for CountingBackend {
    fn commit_synced_session_with_artifacts(
        &mut self,
        meta: &SessionMeta,
        _chunks: &[SessionChunk],
        _artifact_start_idx: usize,
        _record: &ArchiveRecord,
    ) -> Result<(), ArchiveError> {
        self.commits.push(meta.session_id.clone());
        Ok(())
    }
    fn reindex_session_preserving_archive(
        &mut self,
        _: &SessionMeta,
        _: &[SessionChunk],
        _: usize,
        _: u32,
        _: i64,
    ) -> Result<(), ArchiveError> {
        Err(ArchiveError::Sqlite(
            "unexpected call in BatchUploader unit test".to_string(),
        ))
    }
    fn compact_if_needed(&mut self) -> Result<bool, ArchiveError> {
        Err(ArchiveError::Sqlite(
            "unexpected call in BatchUploader unit test".to_string(),
        ))
    }
    fn update_summary_only_preserving_archive(
        &mut self,
        _: &SessionMeta,
        _: &[SessionChunk],
        _: i64,
    ) -> Result<(), ArchiveError> {
        Ok(())
    }
    fn refresh_source_snapshot_preserving_archive(
        &mut self,
        _: &str,
        _: bool,
        _: u64,
        _: &SourceSnapshot,
        _: i64,
    ) -> Result<(), ArchiveError> {
        Ok(())
    }
    fn search(&self, _: &SearchQuery) -> Result<Vec<SearchHit>, ArchiveError> {
        Ok(Vec::new())
    }
    fn get_session(
        &self,
        _: &str,
        _: Option<&str>,
        _: usize,
    ) -> Result<Option<SessionDetail>, ArchiveError> {
        Ok(None)
    }
    fn get_record_exact(&self, _: &str) -> Result<Option<ArchiveRecord>, ArchiveError> {
        Ok(None)
    }
    fn mark_prune_pending(&mut self, _: &str) -> Result<(), ArchiveError> {
        Ok(())
    }
    fn mark_pruned(&mut self, _: &str, _: i64, _: u64) -> Result<(), ArchiveError> {
        Ok(())
    }
    fn mark_restored_in_place(
        &mut self,
        _: &str,
        _: ExpectedRestoreIdentity<'_>,
        _: u64,
        _: &SourceSnapshot,
        _: i64,
    ) -> Result<(), ArchiveError> {
        Ok(())
    }
    fn list_prune_pending(&self) -> Result<Vec<ArchiveRecord>, ArchiveError> {
        Ok(Vec::new())
    }
    fn list_prune_candidates(
        &self,
        _: i64,
        _: Option<SourceKind>,
    ) -> Result<Vec<ArchiveRecord>, ArchiveError> {
        Ok(Vec::new())
    }
    fn stats(&self) -> Result<IndexStats, ArchiveError> {
        Ok(IndexStats::default())
    }
}

struct UnitBatchStore {
    root: PathBuf,
    timeout_secs: u64,
    evict_ok: bool,
    fail_finalize: bool,
    polls_before_confirm: Mutex<HashMap<String, usize>>,
    live_staged_bytes: AtomicU64,
    peak_staged_bytes: AtomicU64,
    sizes: Mutex<HashMap<String, u64>>,
    health_calls: AtomicUsize,
}

impl UnitBatchStore {
    fn new(timeout_secs: u64, evict_ok: bool) -> Self {
        Self {
            root: PathBuf::from("/tmp/unit-batch"),
            timeout_secs,
            evict_ok,
            fail_finalize: false,
            polls_before_confirm: Mutex::new(HashMap::new()),
            live_staged_bytes: AtomicU64::new(0),
            peak_staged_bytes: AtomicU64::new(0),
            sizes: Mutex::new(HashMap::new()),
            health_calls: AtomicUsize::new(0),
        }
    }
}

impl ArchiveStore for UnitBatchStore {
    fn store_kind(&self) -> &'static str {
        "google_drive_stream"
    }
    fn archive_dir(&self) -> &Path {
        &self.root
    }
    fn root_id(&self) -> Result<String, ArchiveError> {
        Ok("root0000".to_string())
    }
    fn health_check(&self) -> Result<StoreHealth, ArchiveError> {
        self.health_calls.fetch_add(1, Ordering::SeqCst);
        Ok(StoreHealth {
            store_kind: self.store_kind().to_string(),
            archive_dir: "/tmp/unit-batch".to_string(),
            root_id: "root0000".to_string(),
            is_ubiquitous: true,
            ok: true,
            message: "ok".to_string(),
        })
    }
    fn put_staged(&self, _: &Path, _: &str, _: &str) -> Result<PutReceipt, ArchiveError> {
        unreachable!("batch tests should not call put_staged")
    }
    fn query_remote_status(&self, _: &str) -> Result<RemoteFileStatus, ArchiveError> {
        unreachable!()
    }
    fn fetch_to_temp(
        &self,
        _: &str,
        _: &str,
        _: &Path,
        _: bool,
    ) -> Result<(PathBuf, bool), ArchiveError> {
        unreachable!()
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
        _: &str,
    ) -> Result<bool, ArchiveError> {
        let sz = fs::metadata(staged_path)?.len();
        self.sizes.lock().unwrap().insert(rel_key.to_string(), sz);
        let cur = self.live_staged_bytes.fetch_add(sz, Ordering::SeqCst) + sz;
        self.peak_staged_bytes.fetch_max(cur, Ordering::SeqCst);
        Ok(false)
    }
    fn poll_staged_upload(&self, rel_key: &str) -> Result<UploadPollState, ArchiveError> {
        let mut map = self.polls_before_confirm.lock().unwrap();
        let rem = map.entry(rel_key.to_string()).or_insert(0);
        if *rem > 0 {
            *rem -= 1;
            return Ok(UploadPollState::Pending);
        }
        Ok(UploadPollState::Confirmed)
    }
    fn finalize_staged_upload(
        &self,
        rel_key: &str,
        expected_sha256: &str,
        reused_existing: bool,
    ) -> Result<PutReceipt, ArchiveError> {
        let sz = *self.sizes.lock().unwrap().get(rel_key).unwrap_or(&0);
        if self.fail_finalize {
            return Err(ArchiveError::IntegrityViolation(
                "simulated finalize error".to_string(),
            ));
        }
        if self.evict_ok {
            self.live_staged_bytes.fetch_sub(sz, Ordering::SeqCst);
        }
        Ok(PutReceipt {
            rel_key: rel_key.to_string(),
            sha256: expected_sha256.to_string(),
            bytes: sz,
            cloud_uploaded: true,
            cloud_evicted: self.evict_ok,
            reused_existing,
        })
    }
}

fn empty_report() -> SyncReport {
    SyncReport {
        dry_run: false,
        synced: 0,
        unchanged: 0,
        summary_refreshed: 0,
        skipped: 0,
        items: Vec::new(),
    }
}

fn test_ctx() -> CommitContext<'static> {
    CommitContext {
        store_kind: "google_drive_stream",
        root_id: "root0000",
        credential_id: "cred1",
        now_ms: 1_700_000_000_000,
    }
}

#[test]
fn batch_uploader_enforces_pre_stage_cap_exact_equal_flush_and_pending_accounting() {
    let store = UnitBatchStore::new(5, true);
    store
        .polls_before_confirm
        .lock()
        .unwrap()
        .insert("2026-01/k1.tar.zst.age".to_string(), 3);
    let mut backend = CountingBackend {
        commits: Vec::new(),
    };
    let mut report = empty_report();
    let ctx = test_ctx();
    let mut up = BatchUploader::with_limits(8, 100, true, Duration::from_millis(1));

    // 60 bytes staged -> stays pending (in_flight=60)
    let (p1, g1) = make_temp_file("p1", 60);
    up.stage_and_enqueue(
        &p1,
        g1,
        StageEnqueueInput {
            meta: dummy_meta("s1"),
            chunks: Vec::new(),
            artifact_start_idx: 0,
            lifecycle: LifecycleState::Archived,
            archive_rel_key: "2026-01/k1.tar.zst.age".to_string(),
            expected_sha256: "a".repeat(64),
            archive_bytes: 60,
        },
        &store,
        &mut backend,
        &ctx,
        &mut report,
    )
    .unwrap();
    assert!(
        !p1.exists(),
        "staged temp file must be dropped right after copy"
    );
    assert!(up.has_pending());
    assert_eq!(up.in_flight_bytes, 60);

    // Next 60 bytes would exceed 100 -> MUST flush k1 BEFORE staging k2 so peak <= 100!
    let (p2, g2) = make_temp_file("p2", 60);
    up.stage_and_enqueue(
        &p2,
        g2,
        StageEnqueueInput {
            meta: dummy_meta("s2"),
            chunks: Vec::new(),
            artifact_start_idx: 0,
            lifecycle: LifecycleState::Archived,
            archive_rel_key: "2026-01/k2.tar.zst.age".to_string(),
            expected_sha256: "b".repeat(64),
            archive_bytes: 60,
        },
        &store,
        &mut backend,
        &ctx,
        &mut report,
    )
    .unwrap();
    assert!(
        store.peak_staged_bytes.load(Ordering::SeqCst) <= 100,
        "peak staged bytes exceeded cap: {}",
        store.peak_staged_bytes.load(Ordering::SeqCst)
    );
    assert_eq!(backend.commits, vec!["orca:s1"]);
    assert_eq!(up.in_flight_bytes, 60);

    // Add 40 bytes -> exact 60+40 == 100 -> MUST immediately flush!
    let (p3, g3) = make_temp_file("p3", 40);
    up.stage_and_enqueue(
        &p3,
        g3,
        StageEnqueueInput {
            meta: dummy_meta("s3"),
            chunks: Vec::new(),
            artifact_start_idx: 0,
            lifecycle: LifecycleState::Archived,
            archive_rel_key: "2026-01/k3.tar.zst.age".to_string(),
            expected_sha256: "c".repeat(64),
            archive_bytes: 40,
        },
        &store,
        &mut backend,
        &ctx,
        &mut report,
    )
    .unwrap();
    assert!(!up.has_pending(), "exact-equal cap must flush immediately");
    assert_eq!(up.in_flight_bytes, 0);
    assert_eq!(backend.commits, vec!["orca:s1", "orca:s2", "orca:s3"]);
    assert_eq!(store.peak_staged_bytes.load(Ordering::SeqCst), 100);
}

#[test]
fn batch_uploader_oversized_single_old_flush_fail_timeout_and_pinned_eviction_modes() {
    let ctx = test_ctx();

    // 1. Oversized single archive flushes previous pending first, refuses with exit 4, cleans temp
    let store = UnitBatchStore::new(5, true);
    let mut backend = CountingBackend {
        commits: Vec::new(),
    };
    let mut report = empty_report();
    let mut up = BatchUploader::with_limits(4, 100, true, Duration::from_millis(1));
    let (p1, g1) = make_temp_file("ov1", 50);
    up.stage_and_enqueue(
        &p1,
        g1,
        StageEnqueueInput {
            meta: dummy_meta("ov1"),
            chunks: Vec::new(),
            artifact_start_idx: 0,
            lifecycle: LifecycleState::Archived,
            archive_rel_key: "2026-01/ov1.tar.zst.age".to_string(),
            expected_sha256: "a".repeat(64),
            archive_bytes: 50,
        },
        &store,
        &mut backend,
        &ctx,
        &mut report,
    )
    .unwrap();
    let (p_big, g_big) = make_temp_file("ovbig", 120);
    let err = up
        .stage_and_enqueue(
            &p_big,
            g_big,
            StageEnqueueInput {
                meta: dummy_meta("ovbig"),
                chunks: Vec::new(),
                artifact_start_idx: 0,
                lifecycle: LifecycleState::Archived,
                archive_rel_key: "2026-01/ovbig.tar.zst.age".to_string(),
                expected_sha256: "b".repeat(64),
                archive_bytes: 120,
            },
            &store,
            &mut backend,
            &ctx,
            &mut report,
        )
        .unwrap_err();
    assert_eq!(err.exit_code(), 4);
    assert!(err.to_string().contains("--upload-batch-size 1"));
    assert!(!p_big.exists(), "oversized local temp file must be cleaned");
    assert_eq!(backend.commits, vec!["orca:ov1"]);

    // 2. Old batch flush fails when making room for new item -> new item's local temp file cleaned!
    let mut fail_store = UnitBatchStore::new(5, true);
    fail_store.fail_finalize = true;
    let mut backend2 = CountingBackend {
        commits: Vec::new(),
    };
    let mut report2 = empty_report();
    let mut up2 = BatchUploader::with_limits(4, 100, true, Duration::from_millis(1));
    let (q1, gq1) = make_temp_file("ff1", 60);
    up2.stage_and_enqueue(
        &q1,
        gq1,
        StageEnqueueInput {
            meta: dummy_meta("ff1"),
            chunks: Vec::new(),
            artifact_start_idx: 0,
            lifecycle: LifecycleState::Archived,
            archive_rel_key: "2026-01/ff1.tar.zst.age".to_string(),
            expected_sha256: "a".repeat(64),
            archive_bytes: 60,
        },
        &fail_store,
        &mut backend2,
        &ctx,
        &mut report2,
    )
    .unwrap();
    let (q2, gq2) = make_temp_file("ff2", 60);
    let err_ff = up2
        .stage_and_enqueue(
            &q2,
            gq2,
            StageEnqueueInput {
                meta: dummy_meta("ff2"),
                chunks: Vec::new(),
                artifact_start_idx: 0,
                lifecycle: LifecycleState::Archived,
                archive_rel_key: "2026-01/ff2.tar.zst.age".to_string(),
                expected_sha256: "b".repeat(64),
                archive_bytes: 60,
            },
            &fail_store,
            &mut backend2,
            &ctx,
            &mut report2,
        )
        .unwrap_err();
    assert_eq!(err_ff.exit_code(), 4);
    assert!(
        !q2.exists(),
        "new item temp file must be cleaned when old flush fails"
    );

    // 3. Non-default upload_timeout_secs triggers UploadTimeout cleanly
    let to_store = UnitBatchStore::new(1, true);
    to_store
        .polls_before_confirm
        .lock()
        .unwrap()
        .insert("2026-01/to1.tar.zst.age".to_string(), 10_000);
    let mut backend_to = CountingBackend {
        commits: Vec::new(),
    };
    let mut report_to = empty_report();
    let mut up_to = BatchUploader::with_limits(4, 100, true, Duration::from_millis(5));
    let (pt, gt) = make_temp_file("to1", 20);
    up_to
        .stage_and_enqueue(
            &pt,
            gt,
            StageEnqueueInput {
                meta: dummy_meta("to1"),
                chunks: Vec::new(),
                artifact_start_idx: 0,
                lifecycle: LifecycleState::Archived,
                archive_rel_key: "2026-01/to1.tar.zst.age".to_string(),
                expected_sha256: "a".repeat(64),
                archive_bytes: 20,
            },
            &to_store,
            &mut backend_to,
            &ctx,
            &mut report_to,
        )
        .unwrap();
    let err_to = up_to
        .flush(&to_store, &mut backend_to, &ctx, &mut report_to)
        .unwrap_err();
    assert!(matches!(err_to, ArchiveError::UploadTimeout(_)));
    assert_eq!(up_to.in_flight_bytes, 0);

    // 4. Evict enabled + cloud_evicted=false pins budget until next archive is refused (exit 4);
    //    Evict disabled releases budget after flush!
    let unev_store = UnitBatchStore::new(5, false);
    let mut backend_ev = CountingBackend {
        commits: Vec::new(),
    };
    let mut report_ev = empty_report();
    let mut up_ev = BatchUploader::with_limits(4, 100, true, Duration::from_millis(1));
    let (pe1, ge1) = make_temp_file("ev1", 70);
    up_ev
        .stage_and_enqueue(
            &pe1,
            ge1,
            StageEnqueueInput {
                meta: dummy_meta("ev1"),
                chunks: Vec::new(),
                artifact_start_idx: 0,
                lifecycle: LifecycleState::Archived,
                archive_rel_key: "2026-01/ev1.tar.zst.age".to_string(),
                expected_sha256: "a".repeat(64),
                archive_bytes: 70,
            },
            &unev_store,
            &mut backend_ev,
            &ctx,
            &mut report_ev,
        )
        .unwrap();
    let (pe2, ge2) = make_temp_file("ev2", 50);
    let err_pin = up_ev
        .stage_and_enqueue(
            &pe2,
            ge2,
            StageEnqueueInput {
                meta: dummy_meta("ev2"),
                chunks: Vec::new(),
                artifact_start_idx: 0,
                lifecycle: LifecycleState::Archived,
                archive_rel_key: "2026-01/ev2.tar.zst.age".to_string(),
                expected_sha256: "b".repeat(64),
                archive_bytes: 50,
            },
            &unev_store,
            &mut backend_ev,
            &ctx,
            &mut report_ev,
        )
        .unwrap_err();
    assert_eq!(err_pin.exit_code(), 4);
    assert_eq!(backend_ev.commits, vec!["orca:ev1"]);
    assert_eq!(up_ev.pinned_unevicted_bytes, 70);
    assert!(!pe2.exists());

    // Same sequence with evict_enabled = false (--no-evict) succeeds!
    let mut backend_noev = CountingBackend {
        commits: Vec::new(),
    };
    let mut report_noev = empty_report();
    let mut up_noev = BatchUploader::with_limits(4, 100, false, Duration::from_millis(1));
    for (tag, sz) in [("ne1", 70usize), ("ne2", 50usize)] {
        let (p, g) = make_temp_file(tag, sz);
        up_noev
            .stage_and_enqueue(
                &p,
                g,
                StageEnqueueInput {
                    meta: dummy_meta(tag),
                    chunks: Vec::new(),
                    artifact_start_idx: 0,
                    lifecycle: LifecycleState::Archived,
                    archive_rel_key: format!("2026-01/{tag}.tar.zst.age"),
                    expected_sha256: "a".repeat(64),
                    archive_bytes: sz as u64,
                },
                &unev_store,
                &mut backend_noev,
                &ctx,
                &mut report_noev,
            )
            .unwrap();
    }
    up_noev
        .flush(&unev_store, &mut backend_noev, &ctx, &mut report_noev)
        .unwrap();
    assert_eq!(up_noev.pinned_unevicted_bytes, 0);
    assert_eq!(backend_noev.commits, vec!["orca:ne1", "orca:ne2"]);
}
