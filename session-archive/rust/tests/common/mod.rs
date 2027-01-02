#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use session_archive::config::{
    ArchiveStoreConfig, Config, PackagingConfig, PruneConfig, SearchBackendConfig, SourcesConfig,
};
use session_archive::crypto_pack::{PassphraseCredential, init_passphrase, load_passphrase};
use session_archive::fs_guard::hash_file_sha256;
use session_archive::model::{
    ArchiveError, ArchiveStore, ProcessChecker, PutReceipt, RemoteFileStatus, StoreHealth,
    UsageStatus, sha256_hex,
};

static COUNTER: AtomicU64 = AtomicU64::new(1);

pub struct TempTestDir {
    pub path: PathBuf,
}

impl TempTestDir {
    pub fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let base = std::env::temp_dir().join(format!("sa-test-{prefix}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("create temp test dir");
        Self { path: base }
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub fn make_test_config(root: &Path, store_kind: &str) -> Config {
    Config {
        schema_version: 1,
        index_db_path: root
            .join("share/index.sqlite")
            .to_string_lossy()
            .into_owned(),
        staging_dir: root.join("share/staging").to_string_lossy().into_owned(),
        restore_root_dir: root.join("cache/restored").to_string_lossy().into_owned(),
        passphrase_file: root
            .join("cfg/passphrase.local.txt")
            .to_string_lossy()
            .into_owned(),
        search_backend: SearchBackendConfig {
            kind: "sqlite_fts5".to_string(),
            pg_dsn_env: "SESSION_ARCHIVE_PG_DSN".to_string(),
        },
        archive_store: ArchiveStoreConfig {
            kind: store_kind.to_string(),
            archive_dir: root
                .join("cloud/session-archives")
                .to_string_lossy()
                .into_owned(),
            local_archive_dir: root
                .join("share/local-archives")
                .to_string_lossy()
                .into_owned(),
            evict_after_upload: true,
            re_evict_after_restore: true,
            upload_timeout_secs: 30,
            upload_batch_size: 16,
        },
        sources: SourcesConfig {
            orca_db_path: root
                .join("orca/agent-session-domain.db")
                .to_string_lossy()
                .into_owned(),
            orca_agy_sessions_dir: root
                .join("orca/agy-sessions")
                .to_string_lossy()
                .into_owned(),
            agy_cli_dir: root.join("agy-cli").to_string_lossy().into_owned(),
            codex_sessions_dir: root.join("codex/sessions").to_string_lossy().into_owned(),
        },
        packaging: PackagingConfig::default(),
        prune: PruneConfig::default(),
    }
}

pub fn setup_passphrase(cfg: &Config) -> PassphraseCredential {
    let pp_path = PathBuf::from(&cfg.passphrase_file);
    init_passphrase(&pp_path, Some("test-passphrase-1"), false).expect("init_passphrase");
    load_passphrase(&pp_path).expect("load_passphrase")
}

pub type FetchHook = Box<dyn Fn(&str) + Send + Sync>;

/// Simulated macOS File Provider cloud store for deterministic unit/integration tests.
pub struct MockCloudStore {
    pub root: PathBuf,
    pub uploaded: AtomicBool,
    pub fail_put: bool,
    pub corrupt_on_fetch: bool,
    pub evict_succeeds: bool,
    pub put_calls: AtomicUsize,
    pub query_remote_calls: AtomicUsize,
    pub fetch_calls: AtomicUsize,
    pub on_fetch: Option<FetchHook>,
}

impl MockCloudStore {
    pub fn new(root: PathBuf) -> Self {
        fs::create_dir_all(&root).expect("create mock cloud root");
        Self {
            root,
            uploaded: AtomicBool::new(true),
            fail_put: false,
            corrupt_on_fetch: false,
            evict_succeeds: true,
            put_calls: AtomicUsize::new(0),
            query_remote_calls: AtomicUsize::new(0),
            fetch_calls: AtomicUsize::new(0),
            on_fetch: None,
        }
    }
}

impl ArchiveStore for MockCloudStore {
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
        Ok(StoreHealth {
            store_kind: self.store_kind().to_string(),
            archive_dir: self.root.to_string_lossy().into_owned(),
            root_id: self.root_id()?,
            is_ubiquitous: true,
            ok: true,
            message: "mock cloud ok".to_string(),
        })
    }

    fn put_staged(
        &self,
        staged_path: &Path,
        rel_key: &str,
        expected_sha256: &str,
    ) -> Result<PutReceipt, ArchiveError> {
        self.put_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_put {
            return Err(ArchiveError::UploadTimeout(
                "simulated upload timeout".to_string(),
            ));
        }
        let dst = self.root.join(rel_key);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        let up = self.uploaded.load(Ordering::SeqCst);
        if dst.exists() {
            let (existing_sha, bytes) = hash_file_sha256(&dst)?;
            if existing_sha != expected_sha256 {
                return Err(ArchiveError::IntegrityViolation(
                    "existing key hash mismatch".to_string(),
                ));
            }
            return Ok(PutReceipt {
                rel_key: rel_key.to_string(),
                sha256: existing_sha,
                bytes,
                cloud_uploaded: up,
                cloud_evicted: up && self.evict_succeeds,
                reused_existing: true,
            });
        }
        fs::copy(staged_path, &dst)?;
        let (actual_sha, bytes) = hash_file_sha256(&dst)?;
        if actual_sha != expected_sha256 {
            return Err(ArchiveError::IntegrityViolation(
                "post-copy hash mismatch".to_string(),
            ));
        }
        Ok(PutReceipt {
            rel_key: rel_key.to_string(),
            sha256: actual_sha,
            bytes,
            cloud_uploaded: up,
            cloud_evicted: up && self.evict_succeeds,
            reused_existing: false,
        })
    }

    fn query_remote_status(&self, rel_key: &str) -> Result<RemoteFileStatus, ArchiveError> {
        self.query_remote_calls.fetch_add(1, Ordering::SeqCst);
        let dst = self.root.join(rel_key);
        let exists = dst.is_file();
        let up = self.uploaded.load(Ordering::SeqCst);
        Ok(RemoteFileStatus {
            exists,
            is_ubiquitous: true,
            is_uploaded: exists && up,
            is_uploading: false,
            has_upload_error: !up,
            allocated_bytes: Some(0),
        })
    }

    fn fetch_to_temp(
        &self,
        rel_key: &str,
        expected_sha256: &str,
        staging_dir: &Path,
        re_evict: bool,
    ) -> Result<(PathBuf, bool), ArchiveError> {
        self.fetch_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(ref hook) = self.on_fetch {
            hook(rel_key);
        }
        fs::create_dir_all(staging_dir)?;
        let src = self.root.join(rel_key);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = staging_dir.join(format!("mock-fetch-{id}.age"));
        let mut bytes = fs::read(&src)?;
        if self.corrupt_on_fetch && !bytes.is_empty() {
            let last = bytes.len() - 1;
            bytes[last] ^= 0xFF;
        }
        fs::write(&tmp, &bytes)?;
        let (actual_sha, _) = hash_file_sha256(&tmp)?;
        if actual_sha != expected_sha256 {
            let _ = fs::remove_file(&tmp);
            return Err(ArchiveError::IntegrityViolation(
                "fetched ciphertext sha256 mismatch".to_string(),
            ));
        }
        Ok((tmp, re_evict && self.evict_succeeds))
    }
}

pub struct StaticProcessChecker(pub UsageStatus);

impl ProcessChecker for StaticProcessChecker {
    fn check_paths_in_use(
        &self,
        _target_dir: &Path,
        _extra_files: &[PathBuf],
        _match_tokens: &[String],
    ) -> UsageStatus {
        self.0.clone()
    }

    fn check_restore_target_in_use(
        &self,
        _target_dir: &Path,
        _extra_files: &[PathBuf],
        _match_tokens: &[String],
    ) -> UsageStatus {
        self.0.clone()
    }
}

pub fn set_file_mtime_epoch_secs(path: &Path, secs: i64) {
    use std::ffi::CString;
    let c = CString::new(path.to_string_lossy().as_bytes()).expect("cstr path");
    let times = [
        libc::timespec {
            tv_sec: secs,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: secs,
            tv_nsec: 0,
        },
    ];
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
    assert_eq!(rc, 0, "utimensat failed for {}", path.display());
}
