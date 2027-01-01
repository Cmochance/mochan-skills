use std::ffi::CString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use crate::model::{ArchiveError, hex_encode};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub struct ExclusiveLock {
    file: File,
}

impl ExclusiveLock {
    pub fn try_acquire(lock_path: &Path) -> Result<Self, ArchiveError> {
        let parent = lock_path.parent().ok_or_else(|| {
            ArchiveError::InvalidConfig("lock path must have a parent directory".to_string())
        })?;
        ensure_dir_0700(parent)?;
        if let Ok(meta) = fs::symlink_metadata(lock_path)
            && (meta.file_type().is_symlink() || !meta.file_type().is_file())
        {
            return Err(ArchiveError::SafetyRefused(format!(
                "lock file path is not a regular file: {}",
                lock_path.display()
            )));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(lock_path)
            .map_err(|e| {
                ArchiveError::RuntimeIo(format!(
                    "failed opening lock file '{}': {e}",
                    lock_path.display()
                ))
            })?;
        let _ = fs::set_permissions(lock_path, fs::Permissions::from_mode(0o600));
        // SAFETY: `file.as_raw_fd()` is a valid open file descriptor owned by `file`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK)
                || err.raw_os_error() == Some(libc::EAGAIN)
            {
                return Err(ArchiveError::LockBusy(format!(
                    "another session-archive write operation holds '{}'",
                    lock_path.display()
                )));
            }
            return Err(ArchiveError::RuntimeIo(format!(
                "flock failed on '{}': {err}",
                lock_path.display()
            )));
        }
        Ok(Self { file })
    }
}

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        // SAFETY: `self.file.as_raw_fd()` is valid until `self.file` is dropped.
        unsafe {
            let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_file(p);
        }
    }
}

pub struct TempDirGuard {
    path: Option<PathBuf>,
}

impl TempDirGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_dir_all(p);
        }
    }
}

pub fn is_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
}

#[cfg(target_os = "macos")]
fn is_macos_system_root_symlink(path: &Path) -> bool {
    matches!(path.to_str(), Some("/var") | Some("/tmp") | Some("/etc"))
}

#[cfg(not(target_os = "macos"))]
fn is_macos_system_root_symlink(_path: &Path) -> bool {
    false
}

/// Checks every existing ancestor of `path` to ensure no symlink is traversed
/// (allowing only macOS system root links `/var`, `/tmp`, `/etc`).
pub fn check_ancestors_no_symlink(path: &Path) -> Result<(), ArchiveError> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut cur = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::RootDir => cur.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(ArchiveError::SafetyRefused(format!(
                    "parent traversal '..' forbidden in path: {}",
                    path.display()
                )));
            }
            Component::Normal(seg) => {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() && !is_macos_system_root_symlink(&cur) {
                            return Err(ArchiveError::SafetyRefused(format!(
                                "symlink forbidden in path ancestor: {}",
                                cur.display()
                            )));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) => return Err(ArchiveError::RuntimeIo(e.to_string())),
                }
            }
            Component::Prefix(_) => {}
        }
    }
    Ok(())
}

pub fn ensure_dir_0700(dir: &Path) -> Result<(), ArchiveError> {
    check_ancestors_no_symlink(dir)?;
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(ArchiveError::SafetyRefused(format!(
                "expected non-symlink directory: {}",
                dir.display()
            )));
        }
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    if !is_non_symlink_dir(dir) {
        return Err(ArchiveError::SafetyRefused(format!(
            "directory changed to non-dir or symlink: {}",
            dir.display()
        )));
    }
    Ok(())
}

pub fn open_regular_nofollow(path: &Path) -> Result<(File, Metadata), ArchiveError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                ArchiveError::SafetyRefused(format!(
                    "refusing to follow symlink: {}",
                    path.display()
                ))
            } else {
                ArchiveError::RuntimeIo(format!("cannot open '{}': {e}", path.display()))
            }
        })?;
    let opened = file.metadata()?;
    if !opened.file_type().is_file() {
        return Err(ArchiveError::SafetyRefused(format!(
            "not a regular file: {}",
            path.display()
        )));
    }
    let after = fs::symlink_metadata(path)?;
    if after.file_type().is_symlink()
        || !after.file_type().is_file()
        || after.dev() != opened.dev()
        || after.ino() != opened.ino()
    {
        return Err(ArchiveError::SafetyRefused(format!(
            "file identity changed while opening: {}",
            path.display()
        )));
    }
    Ok((file, opened))
}

pub fn create_exclusive_temp_file(
    dir: &Path,
    prefix: &str,
) -> Result<(PathBuf, File), ArchiveError> {
    ensure_dir_0700(dir)?;
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = dir.join(format!("{prefix}-{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&p)
        {
            Ok(f) => return Ok((p, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(ArchiveError::RuntimeIo(e.to_string())),
        }
    }
    Err(ArchiveError::RuntimeIo(
        "failed to allocate unique temp file".to_string(),
    ))
}

pub fn create_exclusive_temp_dir(parent: &Path, prefix: &str) -> Result<PathBuf, ArchiveError> {
    ensure_dir_0700(parent)?;
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = parent.join(format!("{prefix}-{pid}-{seq}"));
        match fs::create_dir(&p) {
            Ok(()) => {
                fs::set_permissions(&p, fs::Permissions::from_mode(0o700))?;
                return Ok(p);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(ArchiveError::RuntimeIo(e.to_string())),
        }
    }
    Err(ArchiveError::RuntimeIo(
        "failed to allocate unique temp dir".to_string(),
    ))
}

pub fn write_private_file_atomic(
    path: &Path,
    bytes: &[u8],
    overwrite: bool,
) -> Result<(), ArchiveError> {
    check_ancestors_no_symlink(path)?;
    if !overwrite && fs::symlink_metadata(path).is_ok() {
        return Err(ArchiveError::SafetyRefused(format!(
            "destination already exists: {}",
            path.display()
        )));
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(ArchiveError::SafetyRefused(format!(
            "refusing to write through symlink: {}",
            path.display()
        )));
    }
    let parent = path.parent().ok_or_else(|| {
        ArchiveError::InvalidConfig("target file must have a parent directory".to_string())
    })?;
    let (tmp_path, mut tmp_file) = create_exclusive_temp_file(parent, ".sa-atomic")?;
    let mut guard = TempFileGuard::new(tmp_path.clone());
    tmp_file.write_all(bytes)?;
    tmp_file.sync_all()?;
    drop(tmp_file);
    if overwrite {
        fs::rename(&tmp_path, path)?;
        guard.disarm();
    } else {
        fs::hard_link(&tmp_path, path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                ArchiveError::SafetyRefused(format!(
                    "destination already exists: {}",
                    path.display()
                ))
            } else {
                ArchiveError::RuntimeIo(e.to_string())
            }
        })?;
        // Temp file is cleaned up by `guard` drop.
    }
    Ok(())
}

pub fn rename_dir_no_overwrite(src: &Path, dst: &Path) -> Result<(), ArchiveError> {
    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| ArchiveError::SafetyRefused("NUL in source path".to_string()))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| ArchiveError::SafetyRefused("NUL in destination path".to_string()))?;

    #[cfg(target_os = "macos")]
    let rc = {
        // SAFETY: `src_c` and `dst_c` are valid NUL-terminated C strings.
        unsafe { libc::renamex_np(src_c.as_ptr(), dst_c.as_ptr(), libc::RENAME_EXCL) }
    };

    #[cfg(target_os = "linux")]
    let rc = {
        // SAFETY: `src_c` and `dst_c` are valid NUL-terminated C strings.
        unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                src_c.as_ptr(),
                libc::AT_FDCWD,
                dst_c.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        }
    };

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let rc = {
        if fs::symlink_metadata(dst).is_ok() {
            return Err(ArchiveError::SafetyRefused(format!(
                "destination already exists: {}",
                dst.display()
            )));
        }
        // SAFETY: fallback on other unix platforms.
        unsafe { libc::rename(src_c.as_ptr(), dst_c.as_ptr()) }
    };

    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EEXIST) {
            return Err(ArchiveError::SafetyRefused(format!(
                "destination already exists (atomic rename refused): {}",
                dst.display()
            )));
        }
        return Err(ArchiveError::RuntimeIo(format!(
            "exclusive directory rename failed: {err}"
        )));
    }
    Ok(())
}

pub fn remove_tree_nofollow(
    target_dir: &Path,
    expected_dev: u64,
    expected_ino: u64,
) -> Result<(), ArchiveError> {
    let meta = fs::symlink_metadata(target_dir).map_err(|e| {
        ArchiveError::SafetyRefused(format!(
            "cannot lstat target directory '{}': {e}",
            target_dir.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(ArchiveError::SafetyRefused(format!(
            "target is not a real directory: {}",
            target_dir.display()
        )));
    }
    if meta.dev() != expected_dev || meta.ino() != expected_ino {
        return Err(ArchiveError::SafetyRefused(format!(
            "target directory identity changed before removal: {}",
            target_dir.display()
        )));
    }
    remove_dir_contents_nofollow(target_dir)?;
    fs::remove_dir(target_dir)?;
    Ok(())
}

fn remove_dir_contents_nofollow(dir: &Path) -> Result<(), ArchiveError> {
    for entry_res in fs::read_dir(dir)? {
        let entry = entry_res?;
        let child = entry.path();
        let meta = fs::symlink_metadata(&child)?;
        let ft = meta.file_type();
        if ft.is_symlink() || ft.is_file() {
            fs::remove_file(&child)?;
        } else if ft.is_dir() {
            remove_dir_contents_nofollow(&child)?;
            fs::remove_dir(&child)?;
        } else {
            fs::remove_file(&child)?;
        }
    }
    Ok(())
}

pub fn hash_file_sha256(path: &Path) -> Result<(String, u64), ArchiveError> {
    let (mut file, _) = open_regular_nofollow(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex_encode(&hasher.finalize()), total))
}

pub fn validate_archive_rel_key(rel_key: &str) -> Result<(), ArchiveError> {
    if rel_key.is_empty() || rel_key.contains('\0') || rel_key.starts_with('/') {
        return Err(ArchiveError::SafetyRefused(format!(
            "invalid archive_rel_key: '{rel_key}'"
        )));
    }
    for seg in rel_key.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.starts_with('.')
            || !seg
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
        {
            return Err(ArchiveError::SafetyRefused(format!(
                "unsafe segment '{seg}' in archive_rel_key '{rel_key}'"
            )));
        }
    }
    Ok(())
}

pub fn validate_tar_rel_path(rel_path: &str) -> Result<(), ArchiveError> {
    if rel_path.is_empty() || rel_path.contains('\0') || rel_path.starts_with('/') {
        return Err(ArchiveError::IntegrityViolation(format!(
            "invalid tar entry path: '{rel_path}'"
        )));
    }
    for seg in rel_path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(ArchiveError::IntegrityViolation(format!(
                "path traversal or empty segment in tar entry: '{rel_path}'"
            )));
        }
    }
    Ok(())
}
