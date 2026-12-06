//! Symlink-safe bounded file I/O, advisory exclusive locking, and atomic writes.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Upper bound for config and timeline file reads and writes (1 MiB).
pub const MAX_FILE_BYTES: u64 = 1_048_576;
const MAX_TEMP_ATTEMPTS: u32 = 16;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns the parent directory of `path`, normalizing bare relative filenames (`Some("")`) to
/// `Path::new(".")`.
#[must_use]
pub fn parent_dir_of(path: &Path) -> Option<&Path> {
    path.parent().map(|p| {
        if p.as_os_str().is_empty() {
            Path::new(".")
        } else {
            p
        }
    })
}

/// Returns the advisory lockfile path `<target>.lock`.
///
/// # Errors
/// Returns an error if `target` has no parent directory or valid UTF-8 file name.
pub fn lock_path_for(target: &Path) -> Result<PathBuf, String> {
    let parent = parent_dir_of(target)
        .ok_or_else(|| format!("missing parent directory for {}", target.display()))?;
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid file name: {}", target.display()))?;
    Ok(parent.join(format!("{name}.lock")))
}

/// Rejects `path` if it exists and is a symbolic link.
///
/// # Errors
/// Returns an error if `path` is a symlink or if metadata cannot be inspected for a reason other
/// than `NotFound`.
pub fn ensure_not_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("refusing symbolic link: {}", path.display()))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("failed to inspect {}: {e}", path.display())),
    }
}

/// Returns `true` if `dir` exists and is world-writable (`mode & 0o002 != 0`) on Unix.
#[must_use]
pub fn is_world_writable_dir(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(dir)
            .map(|m| m.is_dir() && (m.permissions().mode() & 0o002) != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        false
    }
}

#[cfg(unix)]
fn ensure_owned_by_euid(meta: &Metadata, path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: `geteuid` is thread-safe and has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(format!(
            "refusing file not owned by current user (uid={}, euid={}): {}",
            meta.uid(),
            euid,
            path.display()
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_owned_by_euid(_meta: &Metadata, _path: &Path) -> Result<(), String> {
    Ok(())
}

/// Reads a UTF-8 regular file without following a trailing symbolic link, using `O_NONBLOCK` to
/// avoid blocking on FIFOs, verifying ownership (`uid == euid`), and capping at
/// [`MAX_FILE_BYTES`]. Returns `Ok(None)` when the file does not exist.
///
/// # Errors
/// Returns an error if the parent or file is a symlink, non-regular file, owned by another user,
/// exceeds [`MAX_FILE_BYTES`], or is not valid UTF-8.
pub fn read_regular_no_follow(path: &Path) -> Result<Option<String>, String> {
    if let Some(parent) = parent_dir_of(path) {
        ensure_not_symlink(parent)?;
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }

    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            #[cfg(unix)]
            if e.raw_os_error() == Some(libc::ELOOP) {
                return Err(format!("refusing symbolic link: {}", path.display()));
            }
            return Err(format!("failed to open {}: {e}", path.display()));
        }
    };

    let meta = file
        .metadata()
        .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("refusing non-regular file: {}", path.display()));
    }
    ensure_owned_by_euid(&meta, path)?;
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "file {} exceeds {} byte limit",
            path.display(),
            MAX_FILE_BYTES
        ));
    }

    let mut buf = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    if buf.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "file {} exceeds {} byte limit",
            path.display(),
            MAX_FILE_BYTES
        ));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| format!("invalid UTF-8 in {}: {e}", path.display()))
}

/// Atomically writes `content` to `path` via a sibling `O_CREAT | O_EXCL | O_NOFOLLOW` temp file,
/// fd-based `fchmod` (`file.set_permissions`), `sync_all`, and rename. Refuses symbolic links,
/// files owned by another user, and payloads larger than [`MAX_FILE_BYTES`].
///
/// # Errors
/// Returns an error if the payload exceeds [`MAX_FILE_BYTES`], parent directory is missing or a
/// symlink, `path` is a symlink or owned by another user, or write/sync/rename fails.
pub fn atomic_write_no_follow(path: &Path, content: &str, mode: u32) -> Result<(), String> {
    if content.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "refusing write to {}: {} bytes exceeds {} byte limit",
            path.display(),
            content.len(),
            MAX_FILE_BYTES
        ));
    }
    ensure_existing_regular_owned(path)?;
    let parent = parent_dir_of(path)
        .ok_or_else(|| format!("missing parent directory for {}", path.display()))?;
    ensure_not_symlink(parent)?;
    if !parent.is_dir() {
        return Err(format!(
            "parent directory does not exist: {}",
            parent.display()
        ));
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid file name: {}", path.display()))?;

    let (tmp_path, mut file) = create_unique_temp(parent, file_name, mode)?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(content.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to write temp file {}: {e}",
            tmp_path.display()
        ));
    }

    ensure_existing_regular_owned(path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp_path);
    })?;

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to atomically replace {}: {e}",
            path.display()
        ));
    }

    Ok(())
}

fn ensure_existing_regular_owned(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("refusing symbolic link: {}", path.display()))
        }
        Ok(meta) if !meta.file_type().is_file() => {
            Err(format!("refusing non-regular file: {}", path.display()))
        }
        Ok(meta) => ensure_owned_by_euid(&meta, path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("failed to inspect {}: {e}", path.display())),
    }
}

fn create_unique_temp(
    parent: &Path,
    file_name: &str,
    mode: u32,
) -> Result<(PathBuf, File), String> {
    let pid = std::process::id();
    for attempt in 0..MAX_TEMP_ATTEMPTS {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let tmp_path = parent.join(format!(".{file_name}.{pid}.{nanos:09}.{seq}.{attempt}.tmp"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode).custom_flags(libc::O_NOFOLLOW);
        }
        #[cfg(not(unix))]
        let _ = mode;

        match opts.open(&tmp_path) {
            Ok(file) => return Ok((tmp_path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "failed to create temp file {}: {e}",
                    tmp_path.display()
                ));
            }
        }
    }
    Err(format!(
        "exhausted {MAX_TEMP_ATTEMPTS} attempts creating temp file in {}",
        parent.display()
    ))
}

/// Advisory exclusive file lock guarding concurrent multi-window timeline mutations.
pub struct FileLock {
    _file: File,
}

impl FileLock {
    /// Acquires an exclusive lock on `<target>.lock` using non-blocking `flock` retries up to
    /// `timeout`, verifying regular-file type, ownership (`uid == euid`), and post-lock inode
    /// identity so an external unlink/recreate cannot split locks across two inodes.
    ///
    /// # Errors
    /// Returns an error if the parent or lockfile is a symlink, non-regular file, owned by another
    /// user, cannot be opened, or cannot be acquired within `timeout`.
    #[cfg(unix)]
    pub fn acquire_for(target: &Path, timeout: Duration) -> Result<Self, String> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        let parent = parent_dir_of(target)
            .ok_or_else(|| format!("missing parent directory for {}", target.display()))?;
        ensure_not_symlink(parent)?;
        let lock_path = lock_path_for(target)?;
        let deadline = Instant::now() + timeout;

        loop {
            ensure_not_symlink(&lock_path)?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&lock_path)
                .map_err(|e| format!("failed to open lockfile {}: {e}", lock_path.display()))?;

            let fd_meta = file
                .metadata()
                .map_err(|e| format!("failed to stat lockfile {}: {e}", lock_path.display()))?;
            if !fd_meta.file_type().is_file() {
                return Err(format!(
                    "refusing non-regular lockfile: {}",
                    lock_path.display()
                ));
            }
            ensure_owned_by_euid(&fd_meta, &lock_path)?;

            // SAFETY: `file` owns a valid open descriptor for the duration of this call.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                // Re-verify path still refers to the locked inode (prevents unlink/recreate split).
                if let Ok(path_meta) = fs::symlink_metadata(&lock_path)
                    && !path_meta.file_type().is_symlink()
                    && path_meta.dev() == fd_meta.dev()
                    && path_meta.ino() == fd_meta.ino()
                {
                    return Ok(Self { _file: file });
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "timed out acquiring stable lock inode on {}",
                        lock_path.display()
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }

            let err = io::Error::last_os_error();
            let raw = err.raw_os_error();
            if raw == Some(libc::EINTR)
                || raw == Some(libc::EWOULDBLOCK)
                || raw == Some(libc::EAGAIN)
            {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "timed out acquiring lock on {}",
                        lock_path.display()
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            return Err(format!("flock failed on {}: {err}", lock_path.display()));
        }
    }

    /// Fallback lock implementation on non-Unix targets.
    ///
    /// # Errors
    /// Always returns an error explaining POSIX locking is required.
    #[cfg(not(unix))]
    pub fn acquire_for(target: &Path, _timeout: Duration) -> Result<Self, String> {
        let _ = target;
        Err("file locking requires a Unix target (POSIX flock)".to_string())
    }
}

/// Expands a leading `~/` against `$HOME` (if set).
#[must_use]
pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~"
        && let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_and_read_round_trip() {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(format!("agy-audit-fs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join(".context-audit-timeline.md");

        atomic_write_no_follow(&file, "hello\n", 0o600).expect("write");
        assert_eq!(
            read_regular_no_follow(&file).expect("read").as_deref(),
            Some("hello\n")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&file).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            let link = dir.join("sym.md");
            std::os::unix::fs::symlink(&file, &link).expect("symlink");
            assert!(read_regular_no_follow(&link).is_err());
            assert!(atomic_write_no_follow(&link, "x", 0o600).is_err());
        }

        // Bare filename normalizes parent to `.`
        assert_eq!(parent_dir_of(Path::new("cfg.json")), Some(Path::new(".")));

        let _ = fs::remove_dir_all(&dir);
    }
}
