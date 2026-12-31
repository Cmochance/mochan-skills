//! Unix component-by-component `O_NOFOLLOW` directory verification, safe leaf observation,
//! fallible directory entry enumeration, and atomic private state file I/O.

#[cfg(unix)]
use crate::config::validate_clean_abs_path;
#[cfg(unix)]
use crate::hash::sha256_hex;
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::path::{Component, Path};
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_RULE_FILE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CONFIG_FILE_BYTES: usize = 65_536;

#[cfg(unix)]
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct ObservedFile {
    pub bytes: Vec<u8>,
    pub text: String,
    pub sha256: String,
    pub mode: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub size: usize,
}

#[derive(Debug, Clone)]
pub struct OversizeFileHead {
    pub size: usize,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub head_bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub enum LeafObservation {
    Valid(ObservedFile),
    Missing { parent_exists: bool },
    Rejected(&'static str),
}

#[cfg(unix)]
pub struct VerifiedDir {
    fd: OwnedFd,
}

#[cfg(not(unix))]
pub struct VerifiedDir;

#[cfg(unix)]
pub(crate) fn next_tmp_seq() -> u64 {
    TMP_SEQ.fetch_add(1, Ordering::Relaxed)
}

#[cfg(unix)]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(unix)]
pub(crate) fn cstr_from_bytes(bytes: &[u8]) -> Result<CString, &'static str> {
    CString::new(bytes).map_err(|_| "invalid_path")
}

#[cfg(unix)]
pub(crate) fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

#[cfg(unix)]
fn fstat_fd(fd: RawFd) -> Result<libc::stat, i32> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `st.as_mut_ptr()` points to valid writable storage for `libc::stat`.
    let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
    if rc != 0 {
        return Err(last_errno());
    }
    // SAFETY: `fstat` succeeded and initialized `st`.
    Ok(unsafe { st.assume_init() })
}

#[cfg(unix)]
fn current_euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

#[cfg(unix)]
fn open_dir_step(parent_fd: RawFd, name: &CString) -> Result<OwnedFd, i32> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_fd` is a valid open directory fd and `name` is NUL-terminated.
    let fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(last_errno());
    }
    // SAFETY: `fd >= 0` is a freshly opened owned file descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
impl VerifiedDir {
    pub(crate) fn from_owned_fd(fd: OwnedFd) -> Self {
        Self { fd }
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn open_existing(abs_path: &Path) -> Result<Self, &'static str> {
        let s = abs_path.to_str().ok_or("invalid_path")?;
        validate_clean_abs_path(s)?;
        let root_c = cstr_from_bytes(b"/")?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `root_c` is a valid NUL-terminated string `"/"`.
        let root_fd = unsafe { libc::open(root_c.as_ptr(), flags) };
        if root_fd < 0 {
            return Err("open_root_failed");
        }
        // SAFETY: `root_fd >= 0` is a freshly opened owned fd.
        let mut cur = unsafe { OwnedFd::from_raw_fd(root_fd) };
        for comp in abs_path.components() {
            match comp {
                Component::RootDir => {}
                Component::Normal(seg) => {
                    let cname = cstr_from_bytes(seg.as_bytes())?;
                    cur = match open_dir_step(cur.as_raw_fd(), &cname) {
                        Ok(next) => next,
                        Err(e) if e == libc::ENOENT => return Err("not_found"),
                        Err(e) if e == libc::ELOOP || e == libc::ENOTDIR => {
                            return Err("symlink_or_not_dir");
                        }
                        Err(_) => return Err("permission_denied"),
                    };
                }
                _ => return Err("invalid_path"),
            }
        }
        Ok(Self { fd: cur })
    }

    /// Opens a direct child directory under `self` without following symlinks.
    /// Returns `Ok(None)` for regular files (`S_IFREG`) or missing entries (`ENOENT`);
    /// validates lexical cleanliness (`config_invalid`) before opening `S_IFDIR`, and
    /// returns `Err("symlink_or_not_dir")` for symlinks, special nodes, or TOCTOU swaps.
    pub fn open_child_dir_skip_regular(&self, name: &str) -> Result<Option<Self>, &'static str> {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err("invalid_path");
        }
        let cname = cstr_from_bytes(name.as_bytes())?;
        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `self.fd` is a valid open directory fd, `cname` is NUL-terminated, and `st` is writable.
        let rc = unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                cname.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return match last_errno() {
                libc::ENOENT => Ok(None),
                libc::EACCES | libc::EPERM => Err("permission_denied"),
                _ => Err("open_failed"),
            };
        }
        // SAFETY: `fstatat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => Ok(None),
            libc::S_IFDIR => {
                if name.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\') {
                    return Err("config_invalid");
                }
                match open_dir_step(self.fd.as_raw_fd(), &cname) {
                    Ok(fd) => Ok(Some(Self { fd })),
                    Err(e) if e == libc::ENOENT => Ok(None),
                    Err(e) if e == libc::ELOOP || e == libc::ENOTDIR => Err("symlink_or_not_dir"),
                    Err(e) if e == libc::EACCES || e == libc::EPERM => Err("permission_denied"),
                    Err(_) => Err("open_failed"),
                }
            }
            _ => Err("symlink_or_not_dir"),
        }
    }

    /// Opens an existing direct child directory without creating it or following symlinks.
    /// Returns `Ok(None)` when the directory does not exist (`ENOENT`).
    pub fn open_existing_private_child(&self, name: &str) -> Result<Option<Self>, String> {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err("invalid_child_dir".to_string());
        }
        let cname = cstr_from_bytes(name.as_bytes()).map_err(str::to_string)?;
        let child = match open_dir_step(self.fd.as_raw_fd(), &cname) {
            Ok(fd) => fd,
            Err(e) if e == libc::ENOENT => return Ok(None),
            Err(e) if e == libc::ELOOP || e == libc::ENOTDIR => {
                return Err("symlink_or_not_dir".to_string());
            }
            Err(e) => return Err(format!("open_child_dir_failed:{e}")),
        };
        let st = fstat_fd(child.as_raw_fd()).map_err(|e| format!("fstat_failed:{e}"))?;
        if st.st_uid != current_euid() {
            return Err("owner_mismatch".to_string());
        }
        if (st.st_mode & 0o077) != 0 {
            // SAFETY: `child` is owned by current euid and is an open directory fd.
            if unsafe { libc::fchmod(child.as_raw_fd(), 0o700) } != 0 {
                return Err("fchmod_dir_failed".to_string());
            }
        }
        Ok(Some(Self { fd: child }))
    }

    pub fn open_or_create_private_child(&self, name: &str) -> Result<Self, String> {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err("invalid_child_dir".to_string());
        }
        let cname = cstr_from_bytes(name.as_bytes()).map_err(str::to_string)?;
        // SAFETY: `self.fd` is an open directory fd and `cname` is NUL-terminated.
        let rc = unsafe { libc::mkdirat(self.fd.as_raw_fd(), cname.as_ptr(), 0o700) };
        if rc != 0 && last_errno() != libc::EEXIST {
            return Err(format!("mkdirat_failed:{}", last_errno()));
        }
        let child = open_dir_step(self.fd.as_raw_fd(), &cname)
            .map_err(|e| format!("open_child_dir_failed:{e}"))?;
        let st = fstat_fd(child.as_raw_fd()).map_err(|e| format!("fstat_failed:{e}"))?;
        if st.st_uid != current_euid() {
            return Err("owner_mismatch".to_string());
        }
        if (st.st_mode & 0o077) != 0 {
            // SAFETY: `child` is owned by current euid and is an open directory fd.
            if unsafe { libc::fchmod(child.as_raw_fd(), 0o700) } != 0 {
                return Err("fchmod_dir_failed".to_string());
            }
        }
        Ok(Self { fd: child })
    }

    pub fn ensure_private_dir(abs_path: &Path) -> Result<Self, String> {
        let s = abs_path
            .to_str()
            .ok_or_else(|| "invalid_path".to_string())?;
        validate_clean_abs_path(s).map_err(str::to_string)?;
        let segs: Vec<&std::ffi::OsStr> = abs_path
            .components()
            .filter_map(|c| match c {
                Component::Normal(seg) => Some(seg),
                _ => None,
            })
            .collect();
        if segs.is_empty() {
            return Err("invalid_state_dir".to_string());
        }
        let root_c = cstr_from_bytes(b"/").map_err(str::to_string)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `root_c` is `"/"`.
        let root_fd = unsafe { libc::open(root_c.as_ptr(), flags) };
        if root_fd < 0 {
            return Err("open_root_failed".to_string());
        }
        // SAFETY: `root_fd >= 0` is a freshly opened owned fd.
        let mut cur = unsafe { OwnedFd::from_raw_fd(root_fd) };
        for (idx, seg) in segs.iter().enumerate() {
            let cname = cstr_from_bytes(seg.as_bytes()).map_err(str::to_string)?;
            let is_leaf = idx + 1 == segs.len();
            let next = match open_dir_step(cur.as_raw_fd(), &cname) {
                Ok(fd) => fd,
                Err(e) if e == libc::ENOENT => {
                    let mode: libc::mode_t = if is_leaf { 0o700 } else { 0o755 };
                    // SAFETY: `cur` is a valid directory fd and `cname` is NUL-terminated.
                    let rc = unsafe { libc::mkdirat(cur.as_raw_fd(), cname.as_ptr(), mode) };
                    if rc != 0 && last_errno() != libc::EEXIST {
                        return Err(format!("mkdirat_failed:{}", last_errno()));
                    }
                    open_dir_step(cur.as_raw_fd(), &cname)
                        .map_err(|err| format!("open_dir_failed:{err}"))?
                }
                Err(e) if e == libc::ELOOP || e == libc::ENOTDIR => {
                    return Err("symlink_or_not_dir".to_string());
                }
                Err(e) => return Err(format!("open_dir_failed:{e}")),
            };
            if is_leaf {
                let st = fstat_fd(next.as_raw_fd()).map_err(|e| format!("fstat_failed:{e}"))?;
                if st.st_uid != current_euid() {
                    return Err("owner_mismatch".to_string());
                }
                if (st.st_mode & 0o077) != 0 {
                    // SAFETY: `next` is owned by current euid.
                    if unsafe { libc::fchmod(next.as_raw_fd(), 0o700) } != 0 {
                        return Err("fchmod_dir_failed".to_string());
                    }
                }
            }
            cur = next;
        }
        Ok(Self { fd: cur })
    }

    pub fn fsync(&self) {
        // SAFETY: `self.fd` is an open directory descriptor.
        let _ = unsafe { libc::fsync(self.fd.as_raw_fd()) };
    }
}

#[cfg(unix)]
pub fn observe_utf8_leaf(abs_path: &Path, max_bytes: usize) -> LeafObservation {
    let Some(s) = abs_path.to_str() else {
        return LeafObservation::Rejected("invalid_path");
    };
    if validate_clean_abs_path(s).is_err() {
        return LeafObservation::Rejected("invalid_path");
    }
    let Some(parent) = abs_path.parent() else {
        return LeafObservation::Rejected("invalid_path");
    };
    let Some(leaf) = abs_path.file_name() else {
        return LeafObservation::Rejected("invalid_path");
    };
    let parent_dir = match VerifiedDir::open_existing(parent) {
        Ok(d) => d,
        Err("not_found") => {
            return LeafObservation::Missing {
                parent_exists: false,
            };
        }
        Err(code) => return LeafObservation::Rejected(code),
    };
    observe_utf8_in_dir(&parent_dir, leaf.as_bytes(), max_bytes)
}

#[cfg(unix)]
pub fn observe_utf8_in_dir(
    dir: &VerifiedDir,
    leaf_bytes: &[u8],
    max_bytes: usize,
) -> LeafObservation {
    let Ok(cleaf) = cstr_from_bytes(leaf_bytes) else {
        return LeafObservation::Rejected("invalid_path");
    };
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: `dir.as_raw_fd()` is an open directory fd and `cleaf` is NUL-terminated.
    let raw_fd = unsafe { libc::openat(dir.as_raw_fd(), cleaf.as_ptr(), flags) };
    if raw_fd < 0 {
        return match last_errno() {
            libc::ENOENT => LeafObservation::Missing {
                parent_exists: true,
            },
            libc::ELOOP => LeafObservation::Rejected("symlink_leaf"),
            libc::EACCES | libc::EPERM => LeafObservation::Rejected("permission_denied"),
            _ => LeafObservation::Rejected("open_failed"),
        };
    }
    // SAFETY: `raw_fd >= 0` is a freshly opened owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let Ok(st) = fstat_fd(owned.as_raw_fd()) else {
        return LeafObservation::Rejected("fstat_failed");
    };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return LeafObservation::Rejected("not_regular_file");
    }
    if st.st_uid != current_euid() {
        return LeafObservation::Rejected("owner_mismatch");
    }
    if st.st_size < 0 || (st.st_size as usize) > max_bytes {
        return LeafObservation::Rejected("file_too_large");
    }
    let mut file = File::from(owned);
    let mut bytes = Vec::with_capacity((st.st_size as usize).min(65_536));
    let mut limited = (&mut file).take((max_bytes as u64).saturating_add(1));
    if limited.read_to_end(&mut bytes).is_err() {
        return LeafObservation::Rejected("read_failed");
    }
    if bytes.len() > max_bytes {
        return LeafObservation::Rejected("file_too_large");
    }
    let Ok(text) = String::from_utf8(bytes.clone()) else {
        return LeafObservation::Rejected("invalid_utf8");
    };
    let sha256 = sha256_hex(&bytes);
    LeafObservation::Valid(ObservedFile {
        size: bytes.len(),
        bytes,
        text,
        sha256,
        #[allow(clippy::unnecessary_cast)]
        mode: (st.st_mode as u32) & 0o777,
        mtime_sec: st.st_mtime,
        mtime_nsec: st.st_mtime_nsec,
    })
}

/// Safely inspects an owned regular file in `dir` with `O_NOFOLLOW`, returning real byte size,
/// mtime, and up to `head_max_bytes` prefix bytes without reading the entire file.
#[cfg(unix)]
pub fn inspect_regular_owned_head_in_dir(
    dir: &VerifiedDir,
    leaf_bytes: &[u8],
    head_max_bytes: usize,
) -> Result<OversizeFileHead, &'static str> {
    let cleaf = cstr_from_bytes(leaf_bytes)?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: `dir.as_raw_fd()` is an open directory fd and `cleaf` is NUL-terminated.
    let raw_fd = unsafe { libc::openat(dir.as_raw_fd(), cleaf.as_ptr(), flags) };
    if raw_fd < 0 {
        return Err(match last_errno() {
            libc::ENOENT => "not_found",
            libc::ELOOP => "symlink_leaf",
            libc::EACCES | libc::EPERM => "permission_denied",
            _ => "open_failed",
        });
    }
    // SAFETY: `raw_fd >= 0` is a freshly opened owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let st = fstat_fd(owned.as_raw_fd()).map_err(|_| "fstat_failed")?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err("not_regular_file");
    }
    if st.st_uid != current_euid() {
        return Err("owner_mismatch");
    }
    if st.st_size < 0 {
        return Err("fstat_failed");
    }
    let size = usize::try_from(st.st_size).unwrap_or(usize::MAX);
    let mut file = File::from(owned);
    let mut head_bytes = Vec::with_capacity(size.min(head_max_bytes));
    let mut limited = (&mut file).take(head_max_bytes as u64);
    limited
        .read_to_end(&mut head_bytes)
        .map_err(|_| "read_failed")?;
    Ok(OversizeFileHead {
        size,
        mtime_sec: st.st_mtime,
        mtime_nsec: st.st_mtime_nsec,
        head_bytes,
    })
}

/// Reads `(st_mtime, st_mtime_nsec)` for a single-segment entry inside `dir` via `fstatat(AT_SYMLINK_NOFOLLOW)`.
#[cfg(unix)]
pub fn stat_entry_mtime_in_dir(dir: &VerifiedDir, name: &str) -> Result<(i64, i64), String> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err("invalid_file_name".to_string());
    }
    let cname = cstr_from_bytes(name.as_bytes()).map_err(str::to_string)?;
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `dir.as_raw_fd()` is open, `cname` is NUL-terminated, and `st` is writable.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            cname.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(format!("fstatat_failed:{}", last_errno()));
    }
    // SAFETY: `fstatat` succeeded and initialized `st`.
    let st = unsafe { st.assume_init() };
    Ok((st.st_mtime, st.st_mtime_nsec))
}

#[cfg(unix)]
pub(crate) fn write_temp_file_in_dir(
    dir: &VerifiedDir,
    prefix: &str,
    content: &[u8],
    mode: u32,
) -> Result<String, String> {
    let seq = next_tmp_seq();
    let name = format!(".{prefix}-{}-{seq}.tmp", std::process::id());
    let cname = cstr_from_bytes(name.as_bytes()).map_err(str::to_string)?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `dir` is a valid directory fd, `cname` is NUL-terminated.
    let raw_fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            cname.as_ptr(),
            flags,
            (mode & 0o777) as libc::c_uint,
        )
    };
    if raw_fd < 0 {
        return Err(format!("open_tmp_failed:{}", last_errno()));
    }
    // SAFETY: `raw_fd >= 0` is a freshly opened owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // SAFETY: `owned` is an open regular file created by us.
    let _ = unsafe { libc::fchmod(owned.as_raw_fd(), (mode & 0o777) as libc::mode_t) };
    let mut file = File::from(owned);
    if let Err(e) = file.write_all(content).and_then(|()| file.sync_all()) {
        // SAFETY: Best-effort cleanup of temp file in `dir`.
        let _ = unsafe { libc::unlinkat(dir.as_raw_fd(), cname.as_ptr(), 0) };
        return Err(format!("write_tmp_failed:{e}"));
    }
    Ok(name)
}

#[cfg(unix)]
pub fn write_private_atomic(dir: &VerifiedDir, name: &str, content: &[u8]) -> Result<(), String> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err("invalid_file_name".to_string());
    }
    let tmp = write_temp_file_in_dir(dir, "agents-sync-state", content, 0o600)?;
    let ctmp = cstr_from_bytes(tmp.as_bytes()).map_err(str::to_string)?;
    let cdst = cstr_from_bytes(name.as_bytes()).map_err(str::to_string)?;
    // SAFETY: Both `ctmp` and `cdst` are NUL-terminated names in `dir`.
    let rc = unsafe {
        libc::renameat(
            dir.as_raw_fd(),
            ctmp.as_ptr(),
            dir.as_raw_fd(),
            cdst.as_ptr(),
        )
    };
    if rc != 0 {
        let err = last_errno();
        // SAFETY: Cleanup temp file on rename failure.
        let _ = unsafe { libc::unlinkat(dir.as_raw_fd(), ctmp.as_ptr(), 0) };
        return Err(format!("renameat_failed:{err}"));
    }
    dir.fsync();
    Ok(())
}

#[cfg(unix)]
pub fn unlink_if_exists(dir: &VerifiedDir, name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err("invalid_file_name".to_string());
    }
    let cname = cstr_from_bytes(name.as_bytes()).map_err(str::to_string)?;
    // SAFETY: `dir` is open and `cname` is NUL-terminated.
    let rc = unsafe { libc::unlinkat(dir.as_raw_fd(), cname.as_ptr(), 0) };
    if rc != 0 && last_errno() != libc::ENOENT {
        return Err(format!("unlinkat_failed:{}", last_errno()));
    }
    dir.fsync();
    Ok(())
}

#[cfg(target_os = "macos")]
fn clear_errno() {
    // SAFETY: `__error` returns the thread-local errno pointer on macOS.
    unsafe {
        *libc::__error() = 0;
    }
}

#[cfg(target_os = "linux")]
fn clear_errno() {
    // SAFETY: `__errno_location` returns the thread-local errno pointer on Linux.
    unsafe {
        *libc::__errno_location() = 0;
    }
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn clear_errno() {}

#[cfg(unix)]
pub fn try_list_verified_dir_names(dir: &VerifiedDir) -> Result<Vec<String>, String> {
    // SAFETY: `dup` creates an independent fd for `fdopendir` so `dir` stays valid.
    let dup_fd = unsafe { libc::dup(dir.as_raw_fd()) };
    if dup_fd < 0 {
        return Err(format!("dup_failed:{}", last_errno()));
    }
    // SAFETY: `dup_fd` is a valid directory fd; rewind to start before reading.
    unsafe {
        libc::lseek(dup_fd, 0, libc::SEEK_SET);
    }
    // SAFETY: `dup_fd` ownership transfers to `fdopendir`.
    let dptr = unsafe { libc::fdopendir(dup_fd) };
    if dptr.is_null() {
        let err = last_errno();
        // SAFETY: Close `dup_fd` if `fdopendir` failed.
        unsafe {
            libc::close(dup_fd);
        }
        return Err(format!("fdopendir_failed:{err}"));
    }
    let mut names = Vec::new();
    let mut read_err: Option<i32> = None;
    loop {
        clear_errno();
        // SAFETY: `dptr` is a valid `DIR*` stream.
        let ent = unsafe { libc::readdir(dptr) };
        if ent.is_null() {
            let err = last_errno();
            if err != 0 {
                read_err = Some(err);
            }
            break;
        }
        // SAFETY: `d_name` in `dirent` is NUL-terminated.
        let cname = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
        if let Ok(s) = cname.to_str()
            && s != "."
            && s != ".."
        {
            names.push(s.to_string());
        }
    }
    // SAFETY: Closes `dptr` and its owned `dup_fd`.
    unsafe {
        libc::closedir(dptr);
    }
    if let Some(err) = read_err {
        return Err(format!("readdir_failed:{err}"));
    }
    names.sort();
    Ok(names)
}

#[cfg(unix)]
pub fn list_verified_dir_names(dir: &VerifiedDir) -> Vec<String> {
    try_list_verified_dir_names(dir).unwrap_or_default()
}
