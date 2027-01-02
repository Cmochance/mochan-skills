use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::fs_guard::{
    TempFileGuard, check_ancestors_no_symlink, create_exclusive_temp_file, ensure_dir_0700,
    hash_file_sha256, open_regular_nofollow, validate_archive_rel_key,
};
use crate::model::{
    ArchiveError, ArchiveStore, PutReceipt, RemoteFileStatus, StoreHealth, UploadPollState,
    sha256_hex,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UbiquitousProbe {
    pub is_ubiquitous: Option<bool>,
    pub is_uploaded: Option<bool>,
    pub is_uploading: Option<bool>,
    pub uploading_error: Option<String>,
    pub allocated_bytes: Option<u64>,
    pub is_dataless: bool,
}

/// Assemble a `UbiquitousProbe` from the four core Foundation resource-value queries,
/// propagating any query failure strictly as `ArchiveError::RuntimeIo` instead of defaulting.
pub fn build_ubiquitous_probe_from_attrs(
    is_ubiquitous: Result<Option<bool>, String>,
    is_uploaded: Result<Option<bool>, String>,
    is_uploading: Result<Option<bool>, String>,
    uploading_error: Result<Option<String>, String>,
    allocated_bytes: Option<u64>,
    is_dataless: bool,
) -> Result<UbiquitousProbe, ArchiveError> {
    Ok(UbiquitousProbe {
        is_ubiquitous: is_ubiquitous.map_err(ArchiveError::RuntimeIo)?,
        is_uploaded: is_uploaded.map_err(ArchiveError::RuntimeIo)?,
        is_uploading: is_uploading.map_err(ArchiveError::RuntimeIo)?,
        uploading_error: uploading_error.map_err(ArchiveError::RuntimeIo)?,
        allocated_bytes,
        is_dataless,
    })
}

/// Directory-level health check: only requires `is_ubiquitous == Some(true)`.
pub fn is_ubiquitous_directory_ready(probe: &UbiquitousProbe) -> bool {
    probe.is_ubiquitous == Some(true)
}

/// File-level upload completion check: strictly requires all three booleans present and confirmed
/// (`is_uploading == None` is NEVER treated as `Some(false)`).
pub fn is_file_upload_confirmed(probe: &UbiquitousProbe) -> bool {
    probe.is_ubiquitous == Some(true)
        && probe.is_uploaded == Some(true)
        && probe.is_uploading == Some(false)
        && probe.uploading_error.is_none()
}

fn compute_root_id(root: &Path) -> Result<String, ArchiveError> {
    let canon = fs::canonicalize(root).unwrap_or_else(|_| crate::config::normalize_lexical(root));
    Ok(sha256_hex(canon.to_string_lossy().as_bytes())[..16].to_string())
}

fn ensure_archive_parent_dir(root: &Path, rel_key: &str) -> Result<PathBuf, ArchiveError> {
    validate_archive_rel_key(rel_key)?;
    check_ancestors_no_symlink(root)?;
    let dst = root.join(rel_key);
    if let Some(parent) = dst.parent() {
        check_ancestors_no_symlink(parent)?;
        fs::create_dir_all(parent)?;
    }
    Ok(dst)
}

fn copy_exclusive_no_overwrite(
    staged_path: &Path,
    dst: &Path,
    expected_sha256: &str,
) -> Result<(bool /* reused_existing */, u64), ArchiveError> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dst)
    {
        Ok(mut out) => {
            let created_meta = out.metadata()?;
            let created_dev = created_meta.dev();
            let created_ino = created_meta.ino();
            let copy_res: Result<u64, ArchiveError> = (|| {
                let (mut src, _) = open_regular_nofollow(staged_path)?;
                let copied = io::copy(&mut src, &mut out)?;
                out.sync_all()?;
                Ok(copied)
            })();
            drop(out);
            match copy_res {
                Ok(copied) => Ok((false, copied)),
                Err(err) => {
                    if let Ok(meta) = fs::symlink_metadata(dst)
                        && !meta.file_type().is_symlink()
                        && meta.file_type().is_file()
                        && meta.dev() == created_dev
                        && meta.ino() == created_ino
                    {
                        let _ = fs::remove_file(dst);
                    }
                    Err(err)
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let (existing_sha, existing_bytes) = hash_file_sha256(dst)?;
            if existing_sha != expected_sha256 {
                return Err(ArchiveError::IntegrityViolation(format!(
                    "existing archive at '{}' has mismatched sha256",
                    dst.display()
                )));
            }
            Ok((true, existing_bytes))
        }
        Err(e) => Err(ArchiveError::RuntimeIo(format!(
            "failed creating archive target '{}': {e}",
            dst.display()
        ))),
    }
}

pub struct LocalArchiveStore {
    root: PathBuf,
}

impl LocalArchiveStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

impl ArchiveStore for LocalArchiveStore {
    fn store_kind(&self) -> &'static str {
        "local"
    }

    fn archive_dir(&self) -> &Path {
        &self.root
    }

    fn root_id(&self) -> Result<String, ArchiveError> {
        compute_root_id(&self.root)
    }

    fn health_check(&self) -> Result<StoreHealth, ArchiveError> {
        if self
            .root
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            return Err(ArchiveError::InvalidConfig(
                "local_archive_dir final component must not start with '.'".to_string(),
            ));
        }
        ensure_dir_0700(&self.root)?;
        Ok(StoreHealth {
            store_kind: self.store_kind().to_string(),
            archive_dir: self.root.to_string_lossy().into_owned(),
            root_id: self.root_id()?,
            is_ubiquitous: false,
            ok: true,
            message: "local archive directory ready (not eligible for cloud prune)".to_string(),
        })
    }

    fn put_staged(
        &self,
        staged_path: &Path,
        rel_key: &str,
        expected_sha256: &str,
    ) -> Result<PutReceipt, ArchiveError> {
        ensure_dir_0700(&self.root)?;
        let dst = ensure_archive_parent_dir(&self.root, rel_key)?;
        let (reused, _) = copy_exclusive_no_overwrite(staged_path, &dst, expected_sha256)?;
        let (verified_sha, verified_bytes) = hash_file_sha256(&dst)?;
        if verified_sha != expected_sha256 {
            return Err(ArchiveError::IntegrityViolation(format!(
                "local archive post-write sha256 mismatch at '{}'",
                dst.display()
            )));
        }
        Ok(PutReceipt {
            rel_key: rel_key.to_string(),
            sha256: verified_sha,
            bytes: verified_bytes,
            cloud_uploaded: false,
            cloud_evicted: false,
            reused_existing: reused,
        })
    }

    fn query_remote_status(&self, rel_key: &str) -> Result<RemoteFileStatus, ArchiveError> {
        validate_archive_rel_key(rel_key)?;
        let dst = self.root.join(rel_key);
        let exists = fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_file());
        Ok(RemoteFileStatus {
            exists,
            is_ubiquitous: false,
            is_uploaded: false,
            is_uploading: false,
            has_upload_error: false,
            allocated_bytes: None,
        })
    }

    fn fetch_to_temp(
        &self,
        rel_key: &str,
        expected_sha256: &str,
        staging_dir: &Path,
        _re_evict: bool,
    ) -> Result<(PathBuf, bool), ArchiveError> {
        validate_archive_rel_key(rel_key)?;
        let src_path = self.root.join(rel_key);
        let (mut src, _) = open_regular_nofollow(&src_path)?;
        let (tmp_path, mut tmp_file) = create_exclusive_temp_file(staging_dir, "fetch")?;
        let mut guard = TempFileGuard::new(tmp_path.clone());
        io::copy(&mut src, &mut tmp_file)?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        let (sha, _) = hash_file_sha256(&tmp_path)?;
        if sha != expected_sha256 {
            return Err(ArchiveError::IntegrityViolation(
                "fetched local archive sha256 mismatch".to_string(),
            ));
        }
        guard.disarm();
        Ok((tmp_path, false))
    }
}

pub struct MacOsFileProviderStore {
    root: PathBuf,
    #[cfg(target_os = "macos")]
    evict_after_upload: bool,
    #[cfg(target_os = "macos")]
    upload_timeout_secs: u64,
}

impl MacOsFileProviderStore {
    pub fn new(root: PathBuf, evict_after_upload: bool, upload_timeout_secs: u64) -> Self {
        #[cfg(not(target_os = "macos"))]
        let _ = (evict_after_upload, upload_timeout_secs);
        Self {
            root,
            #[cfg(target_os = "macos")]
            evict_after_upload,
            #[cfg(target_os = "macos")]
            upload_timeout_secs,
        }
    }

    #[cfg(target_os = "macos")]
    fn wait_until_uploaded(&self, dst: &Path) -> Result<(), ArchiveError> {
        let deadline = Instant::now() + Duration::from_secs(self.upload_timeout_secs);
        loop {
            let probe = crate::macos_fp::probe_ubiquitous_item(dst)?;
            if let Some(err) = probe.uploading_error {
                return Err(ArchiveError::RuntimeIo(format!(
                    "cloud drive upload error for '{}': {err}",
                    dst.display()
                )));
            }
            if is_file_upload_confirmed(&probe) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(ArchiveError::UploadTimeout(format!(
                    "timed out after {}s waiting for cloud upload of '{}' (ubiquitous={:?}, uploaded={:?}, uploading={:?})",
                    self.upload_timeout_secs,
                    dst.display(),
                    probe.is_ubiquitous,
                    probe.is_uploaded,
                    probe.is_uploading
                )));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

impl ArchiveStore for MacOsFileProviderStore {
    fn store_kind(&self) -> &'static str {
        "google_drive_stream"
    }

    fn archive_dir(&self) -> &Path {
        &self.root
    }

    fn root_id(&self) -> Result<String, ArchiveError> {
        compute_root_id(&self.root)
    }

    #[cfg(target_os = "macos")]
    fn health_check(&self) -> Result<StoreHealth, ArchiveError> {
        if self
            .root
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            return Err(ArchiveError::InvalidConfig(
                "archive_dir final component must not start with '.'".to_string(),
            ));
        }
        check_ancestors_no_symlink(&self.root)?;
        if !self.root.exists() {
            fs::create_dir_all(&self.root)?;
        }
        let probe = crate::macos_fp::probe_ubiquitous_item(&self.root)?;
        if !is_ubiquitous_directory_ready(&probe) {
            return Err(ArchiveError::SafetyRefused(format!(
                "archive_dir '{}' is not a macOS File Provider streaming directory (is_ubiquitous={:?}); \
                 point archive_dir to '~/Library/CloudStorage/GoogleDrive-<account>/My Drive/session-archives' \
                 (or '我的云端硬盘/session-archives') instead of a local mirror folder",
                self.root.display(),
                probe.is_ubiquitous
            )));
        }
        Ok(StoreHealth {
            store_kind: self.store_kind().to_string(),
            archive_dir: self.root.to_string_lossy().into_owned(),
            root_id: self.root_id()?,
            is_ubiquitous: true,
            ok: true,
            message: "macOS File Provider streaming mount verified".to_string(),
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn health_check(&self) -> Result<StoreHealth, ArchiveError> {
        Err(ArchiveError::SafetyRefused(
            "google_drive_stream requires macOS File Provider; use archive_store.kind='local' or --no-cloud on Linux"
                .to_string(),
        ))
    }

    #[cfg(target_os = "macos")]
    fn put_staged(
        &self,
        staged_path: &Path,
        rel_key: &str,
        expected_sha256: &str,
    ) -> Result<PutReceipt, ArchiveError> {
        let _ = self.health_check()?;
        let reused = self.stage_to_store(staged_path, rel_key, expected_sha256)?;
        let dst = self.root.join(rel_key);
        self.wait_until_uploaded(&dst)?;
        self.finalize_staged_upload(rel_key, expected_sha256, reused)
    }

    #[cfg(not(target_os = "macos"))]
    fn put_staged(
        &self,
        _staged_path: &Path,
        _rel_key: &str,
        _expected_sha256: &str,
    ) -> Result<PutReceipt, ArchiveError> {
        Err(ArchiveError::SafetyRefused(
            "google_drive_stream is only supported on macOS".to_string(),
        ))
    }

    fn supports_batch_upload(&self) -> bool {
        cfg!(target_os = "macos")
    }

    fn upload_timeout_secs(&self) -> u64 {
        #[cfg(target_os = "macos")]
        {
            self.upload_timeout_secs
        }
        #[cfg(not(target_os = "macos"))]
        {
            120
        }
    }

    #[cfg(target_os = "macos")]
    fn stage_to_store(
        &self,
        staged_path: &Path,
        rel_key: &str,
        expected_sha256: &str,
    ) -> Result<bool, ArchiveError> {
        let dst = ensure_archive_parent_dir(&self.root, rel_key)?;
        let (reused, _) = copy_exclusive_no_overwrite(staged_path, &dst, expected_sha256)?;
        Ok(reused)
    }

    #[cfg(not(target_os = "macos"))]
    fn stage_to_store(
        &self,
        _staged_path: &Path,
        _rel_key: &str,
        _expected_sha256: &str,
    ) -> Result<bool, ArchiveError> {
        Err(ArchiveError::RuntimeIo(
            "batch upload is only supported on macOS File Provider".to_string(),
        ))
    }

    #[cfg(target_os = "macos")]
    fn poll_staged_upload(&self, rel_key: &str) -> Result<UploadPollState, ArchiveError> {
        validate_archive_rel_key(rel_key)?;
        let dst = self.root.join(rel_key);
        let probe = crate::macos_fp::probe_ubiquitous_item(&dst)?;
        if let Some(err) = probe.uploading_error {
            return Ok(UploadPollState::Failed(err));
        }
        if is_file_upload_confirmed(&probe) {
            Ok(UploadPollState::Confirmed)
        } else {
            Ok(UploadPollState::Pending)
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn poll_staged_upload(&self, _rel_key: &str) -> Result<UploadPollState, ArchiveError> {
        Err(ArchiveError::RuntimeIo(
            "batch upload is only supported on macOS File Provider".to_string(),
        ))
    }

    #[cfg(target_os = "macos")]
    fn finalize_staged_upload(
        &self,
        rel_key: &str,
        expected_sha256: &str,
        reused_existing: bool,
    ) -> Result<PutReceipt, ArchiveError> {
        validate_archive_rel_key(rel_key)?;
        let dst = self.root.join(rel_key);
        let (verified_sha, verified_bytes) = hash_file_sha256(&dst)?;
        if verified_sha != expected_sha256 {
            return Err(ArchiveError::IntegrityViolation(format!(
                "cloud archive pre-eviction sha256 mismatch at '{}'",
                dst.display()
            )));
        }
        let evicted = if self.evict_after_upload {
            crate::macos_fp::evict_ubiquitous_item(&dst).unwrap_or(false)
        } else {
            false
        };
        Ok(PutReceipt {
            rel_key: rel_key.to_string(),
            sha256: verified_sha,
            bytes: verified_bytes,
            cloud_uploaded: true,
            cloud_evicted: evicted,
            reused_existing,
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn finalize_staged_upload(
        &self,
        _rel_key: &str,
        _expected_sha256: &str,
        _reused_existing: bool,
    ) -> Result<PutReceipt, ArchiveError> {
        Err(ArchiveError::RuntimeIo(
            "batch upload is only supported on macOS File Provider".to_string(),
        ))
    }

    #[cfg(target_os = "macos")]
    fn query_remote_status(&self, rel_key: &str) -> Result<RemoteFileStatus, ArchiveError> {
        validate_archive_rel_key(rel_key)?;
        let dst = self.root.join(rel_key);
        let Ok(meta) = fs::symlink_metadata(&dst) else {
            return Ok(RemoteFileStatus {
                exists: false,
                is_ubiquitous: false,
                is_uploaded: false,
                is_uploading: false,
                has_upload_error: false,
                allocated_bytes: None,
            });
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Ok(RemoteFileStatus {
                exists: false,
                is_ubiquitous: false,
                is_uploaded: false,
                is_uploading: false,
                has_upload_error: true,
                allocated_bytes: None,
            });
        }
        match crate::macos_fp::probe_ubiquitous_item(&dst) {
            Ok(p) => Ok(RemoteFileStatus {
                exists: true,
                is_ubiquitous: p.is_ubiquitous == Some(true),
                is_uploaded: is_file_upload_confirmed(&p),
                is_uploading: p.is_uploading != Some(false),
                has_upload_error: p.uploading_error.is_some(),
                allocated_bytes: p.allocated_bytes,
            }),
            Err(_) => Ok(RemoteFileStatus {
                exists: true,
                is_ubiquitous: false,
                is_uploaded: false,
                is_uploading: false,
                has_upload_error: true,
                allocated_bytes: None,
            }),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn query_remote_status(&self, _rel_key: &str) -> Result<RemoteFileStatus, ArchiveError> {
        Ok(RemoteFileStatus {
            exists: false,
            is_ubiquitous: false,
            is_uploaded: false,
            is_uploading: false,
            has_upload_error: true,
            allocated_bytes: None,
        })
    }

    #[cfg(target_os = "macos")]
    fn fetch_to_temp(
        &self,
        rel_key: &str,
        expected_sha256: &str,
        staging_dir: &Path,
        re_evict: bool,
    ) -> Result<(PathBuf, bool), ArchiveError> {
        validate_archive_rel_key(rel_key)?;
        let src_path = self.root.join(rel_key);
        let (mut src, _) = open_regular_nofollow(&src_path)?;
        let (tmp_path, mut tmp_file) = create_exclusive_temp_file(staging_dir, "fetch")?;
        let mut guard = TempFileGuard::new(tmp_path.clone());
        io::copy(&mut src, &mut tmp_file)?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        drop(src);

        let (sha, _) = hash_file_sha256(&tmp_path)?;
        if sha != expected_sha256 {
            return Err(ArchiveError::IntegrityViolation(
                "fetched cloud archive sha256 mismatch".to_string(),
            ));
        }
        let actually_re_evicted = if re_evict {
            crate::macos_fp::evict_ubiquitous_item(&src_path).unwrap_or(false)
        } else {
            false
        };
        guard.disarm();
        Ok((tmp_path, actually_re_evicted))
    }

    #[cfg(not(target_os = "macos"))]
    fn fetch_to_temp(
        &self,
        _rel_key: &str,
        _expected_sha256: &str,
        _staging_dir: &Path,
        _re_evict: bool,
    ) -> Result<(PathBuf, bool), ArchiveError> {
        Err(ArchiveError::SafetyRefused(
            "google_drive_stream is only supported on macOS".to_string(),
        ))
    }
}

pub fn build_archive_store(
    cfg: &Config,
    no_cloud: bool,
    no_evict: bool,
    upload_timeout_override: Option<u64>,
) -> Result<Box<dyn ArchiveStore>, ArchiveError> {
    if no_cloud || cfg.archive_store.kind == "local" {
        let dir = if no_cloud {
            cfg.local_archive_dir_path()?
        } else {
            cfg.archive_dir_path()?
        };
        return Ok(Box::new(LocalArchiveStore::new(dir)));
    }
    let timeout = upload_timeout_override.unwrap_or(cfg.archive_store.upload_timeout_secs);
    if !(5..=600).contains(&timeout) {
        return Err(ArchiveError::InvalidArgs(format!(
            "--upload-timeout-secs {timeout} out of range 5..=600"
        )));
    }
    Ok(Box::new(MacOsFileProviderStore::new(
        cfg.archive_dir_path()?,
        cfg.archive_store.evict_after_upload && !no_evict,
        timeout,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static CLOUD_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn copy_exclusive_cleans_partial_on_create_fail_and_preserves_existing_on_conflict() {
        let id = CLOUD_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sa-cloud-copy-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. Missing source after create_new -> partial dst must be cleaned up by (dev, ino)
        let missing_src = dir.join("missing.age");
        let dst_partial = dir.join("partial.age");
        let err = copy_exclusive_no_overwrite(&missing_src, &dst_partial, &"a".repeat(64))
            .expect_err("missing source must fail");
        assert_eq!(err.exit_code(), 1);
        assert!(
            !dst_partial.exists(),
            "half-written target must be removed on creation failure"
        );

        // 2. Existing dst with matching sha256 -> reused without deletion
        let existing_bytes = b"ciphertext-existing-v1";
        let existing_sha = sha256_hex(existing_bytes);
        let src_ok = dir.join("src-ok.age");
        let dst_existing = dir.join("existing.age");
        fs::write(&src_ok, existing_bytes).unwrap();
        fs::write(&dst_existing, existing_bytes).unwrap();
        let (reused, bytes) =
            copy_exclusive_no_overwrite(&src_ok, &dst_existing, &existing_sha).unwrap();
        assert!(reused);
        assert_eq!(bytes, existing_bytes.len() as u64);
        assert_eq!(fs::read(&dst_existing).unwrap(), existing_bytes);

        // 3. Existing dst with mismatched sha256 -> IntegrityViolation (exit 4), existing preserved!
        let err_mismatch = copy_exclusive_no_overwrite(&src_ok, &dst_existing, &"0".repeat(64))
            .expect_err("mismatched existing must fail");
        assert_eq!(err_mismatch.exit_code(), 4);
        assert_eq!(
            fs::read(&dst_existing).unwrap(),
            existing_bytes,
            "AlreadyExists conflict must NEVER delete existing target file"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
