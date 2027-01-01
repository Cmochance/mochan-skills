//! L1 filesystem security primitives (`VerifiedDir` & `FlockGuard` with `O_NOFOLLOW` + `0700`/`0600`).

#[path = "fs_ops.rs"]
mod ops;

pub use ops::{
    read_regular_head, read_regular_owned_in_dir, read_regular_owned_private_in_dir,
    read_regular_owned_utf8, stat_entry_nofollow, stat_path_nofollow, try_list_verified_dir_names,
    unlink_if_exists, write_private_atomic, write_temp_file_in_dir,
};

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileStatInfo {
    pub exists: bool,
    pub is_regular: bool,
    pub len: u64,
    pub mtime_ns: i128,
    pub dev: u64,
    pub ino: u64,
}

pub struct VerifiedDir {
    fd: OwnedFd,
}

pub struct FlockGuard {
    fd: OwnedFd,
}

pub fn validate_clean_abs_path(raw: &str) -> Result<(), &'static str> {
    if raw.is_empty()
        || !raw.starts_with('/')
        || raw.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\')
    {
        return Err("invalid_path");
    }
    if raw != "/"
        && raw[1..]
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err("invalid_path");
    }
    for comp in Path::new(raw).components() {
        if !matches!(comp, Component::RootDir | Component::Normal(_)) {
            return Err("invalid_path");
        }
    }
    Ok(())
}

pub fn verify_strictly_under_home(path: &Path, home_dir: &Path) -> bool {
    let (Some(p_str), Some(h_str)) = (path.to_str(), home_dir.to_str()) else {
        return false;
    };
    if validate_clean_abs_path(p_str).is_err() || validate_clean_abs_path(h_str).is_err() {
        return false;
    }
    let Ok(home_canon) = std::fs::canonicalize(home_dir) else {
        return false;
    };
    if !path.starts_with(home_dir) || path == home_dir {
        return false;
    }
    let mut cur = path;
    loop {
        match std::fs::symlink_metadata(cur) {
            Ok(_) => {
                let Ok(cp) = std::fs::canonicalize(cur) else {
                    return false;
                };
                return if cur == home_dir {
                    cp == home_canon
                } else {
                    cp.starts_with(&home_canon) && cp != home_canon
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = cur.parent() else {
                    return false;
                };
                cur = parent;
            }
            Err(_) => return false,
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn current_euid() -> u32 {
    // SAFETY: `geteuid` never fails.
    unsafe { libc::geteuid() }
}

pub(crate) fn cstr_from_bytes(bytes: &[u8]) -> Result<CString, &'static str> {
    CString::new(bytes).map_err(|_| "invalid_path")
}

pub(crate) fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

pub(crate) fn fstat_fd(fd: RawFd) -> Result<libc::stat, i32> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `st` points to writable `libc::stat` storage.
    if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
        return Err(last_errno());
    }
    // SAFETY: `fstat` succeeded.
    Ok(unsafe { st.assume_init() })
}

pub(crate) fn open_root_dir() -> Result<OwnedFd, &'static str> {
    let root_c = cstr_from_bytes(b"/")?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `root_c` is `"/"`.
    let fd = unsafe { libc::open(root_c.as_ptr(), flags) };
    if fd < 0 {
        return Err("open_root_failed");
    }
    // SAFETY: `fd >= 0` is a freshly opened owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(crate) fn open_dir_step(parent_fd: RawFd, name: &CString) -> Result<OwnedFd, i32> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_fd` is an open directory fd and `name` is NUL-terminated.
    let fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(last_errno());
    }
    // SAFETY: `fd >= 0` is an owned fd.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(crate) fn validate_leaf_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\')
    {
        return Err("invalid_file_name");
    }
    Ok(())
}

fn enforce_private_owner(fd: RawFd) -> Result<(), String> {
    let st = fstat_fd(fd).map_err(|e| format!("fstat_failed:{e}"))?;
    if st.st_uid != current_euid() {
        return Err("owner_mismatch".to_string());
    }
    if (st.st_mode & 0o077) != 0 {
        // SAFETY: `fd` is owned by current euid.
        if unsafe { libc::fchmod(fd, 0o700) } != 0 {
            return Err("fchmod_dir_failed".to_string());
        }
    }
    Ok(())
}

fn check_ancestor_safe(fd: RawFd) -> Result<(), &'static str> {
    let st = fstat_fd(fd).map_err(|_| "fstat_failed")?;
    let euid = current_euid();
    if st.st_uid != 0 && st.st_uid != euid {
        return Err("owner_mismatch");
    }
    if (st.st_mode & 0o002) != 0 && (st.st_mode & 0o1000) == 0 {
        return Err("world_writable_ancestor");
    }
    Ok(())
}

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
        let mut cur = open_root_dir()?;
        for comp in abs_path.components() {
            if let Component::Normal(seg) = comp {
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
        }
        Ok(Self { fd: cur })
    }

    pub fn open_existing_private(abs_path: &Path) -> Result<Self, &'static str> {
        let s = abs_path.to_str().ok_or("invalid_path")?;
        validate_clean_abs_path(s)?;
        let segs: Vec<&std::ffi::OsStr> = abs_path
            .components()
            .filter_map(|c| match c {
                Component::Normal(seg) => Some(seg),
                _ => None,
            })
            .collect();
        if segs.is_empty() {
            return Err("invalid_path");
        }
        let mut cur = open_root_dir()?;
        for (idx, seg) in segs.iter().enumerate() {
            let cname = cstr_from_bytes(seg.as_bytes())?;
            let is_leaf = idx + 1 == segs.len();
            let next = match open_dir_step(cur.as_raw_fd(), &cname) {
                Ok(fd) => fd,
                Err(e) if e == libc::ENOENT => return Err("not_found"),
                Err(e) if e == libc::ELOOP || e == libc::ENOTDIR => {
                    return Err("symlink_or_not_dir");
                }
                Err(_) => return Err("permission_denied"),
            };
            if is_leaf {
                let st = fstat_fd(next.as_raw_fd()).map_err(|_| "fstat_failed")?;
                if st.st_uid != current_euid() {
                    return Err("owner_mismatch");
                }
                if (st.st_mode & 0o077) != 0 {
                    return Err("state_dir_insecure_mode");
                }
            } else {
                check_ancestor_safe(next.as_raw_fd())?;
            }
            cur = next;
        }
        Ok(Self { fd: cur })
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
        let mut cur = open_root_dir().map_err(str::to_string)?;
        for (idx, seg) in segs.iter().enumerate() {
            let cname = cstr_from_bytes(seg.as_bytes()).map_err(str::to_string)?;
            let is_leaf = idx + 1 == segs.len();
            let next = match open_dir_step(cur.as_raw_fd(), &cname) {
                Ok(fd) => fd,
                Err(e) if e == libc::ENOENT => {
                    let mode: libc::mode_t = if is_leaf { 0o700 } else { 0o755 };
                    // SAFETY: `cur` is a verified directory fd.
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
                enforce_private_owner(next.as_raw_fd())?;
            } else {
                check_ancestor_safe(next.as_raw_fd()).map_err(str::to_string)?;
            }
            cur = next;
        }
        Ok(Self { fd: cur })
    }

    pub fn open_or_create_private_child(&self, name: &str) -> Result<Self, String> {
        validate_leaf_name(name).map_err(str::to_string)?;
        let cname = cstr_from_bytes(name.as_bytes()).map_err(str::to_string)?;
        // SAFETY: `self.fd` is open and `cname` is NUL-terminated.
        let rc = unsafe { libc::mkdirat(self.fd.as_raw_fd(), cname.as_ptr(), 0o700) };
        if rc != 0 && last_errno() != libc::EEXIST {
            return Err(format!("mkdirat_failed:{}", last_errno()));
        }
        let child = open_dir_step(self.fd.as_raw_fd(), &cname)
            .map_err(|e| format!("open_child_dir_failed:{e}"))?;
        enforce_private_owner(child.as_raw_fd())?;
        Ok(Self { fd: child })
    }

    pub fn open_child_dir_skip_regular(&self, name: &str) -> Result<Option<Self>, &'static str> {
        validate_leaf_name(name)?;
        let cname = cstr_from_bytes(name.as_bytes())?;
        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `self.fd` is valid and `cname` is NUL-terminated.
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
        // SAFETY: `fstatat` succeeded.
        let st = unsafe { st.assume_init() };
        match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => Ok(None),
            libc::S_IFDIR => match open_dir_step(self.fd.as_raw_fd(), &cname) {
                Ok(fd) => Ok(Some(Self { fd })),
                Err(e) if e == libc::ENOENT => Ok(None),
                Err(e) if e == libc::ELOOP || e == libc::ENOTDIR => Err("symlink_or_not_dir"),
                Err(_) => Err("permission_denied"),
            },
            _ => Err("symlink_or_not_dir"),
        }
    }

    pub fn fsync(&self) {
        // SAFETY: `self.fd` is an open directory fd.
        let _ = unsafe { libc::fsync(self.fd.as_raw_fd()) };
    }
}

impl FlockGuard {
    pub fn try_acquire_exclusive(dir: &VerifiedDir, name: &str) -> Result<Option<Self>, String> {
        validate_leaf_name(name).map_err(str::to_string)?;
        let cname = cstr_from_bytes(name.as_bytes()).map_err(str::to_string)?;
        let flags = libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let mut raw_fd = -1;
        for attempt in 0..4 {
            // SAFETY: `dir` is open and `cname` is NUL-terminated.
            raw_fd = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    cname.as_ptr(),
                    flags,
                    0o600 as libc::c_uint,
                )
            };
            if raw_fd >= 0 {
                break;
            }
            let err = last_errno();
            // Concurrent first-time `openat(..., O_CREAT | O_NOFOLLOW)` on macOS APFS can return
            // transient `ENOENT`/`EEXIST` to the losing thread; never retry `ELOOP` or permission errors.
            if !matches!(err, libc::ENOENT | libc::EEXIST | libc::EINTR) || attempt == 3 {
                return Err(format!("lock_open_failed:{err}"));
            }
        }
        // SAFETY: `raw_fd >= 0` is an owned fd.
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let st = fstat_fd(owned.as_raw_fd()).map_err(|e| format!("lock_fstat_failed:{e}"))?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_uid != current_euid() {
            return Err("lock_unsafe_target".to_string());
        }
        // SAFETY: Enforce `0o600` on owned lock file.
        let _ = unsafe { libc::fchmod(owned.as_raw_fd(), 0o600) };
        // SAFETY: Non-blocking advisory flock.
        if unsafe { libc::flock(owned.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(Self { fd: owned }));
        }
        let err = last_errno();
        if err == libc::EWOULDBLOCK || err == libc::EAGAIN {
            Ok(None)
        } else {
            Err(format!("flock_failed:{err}"))
        }
    }

    pub fn acquire_exclusive_blocking(
        dir: &VerifiedDir,
        name: &str,
        timeout_ms: u64,
    ) -> Result<Option<Self>, &'static str> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        loop {
            match Self::try_acquire_exclusive(dir, name) {
                Ok(Some(guard)) => return Ok(Some(guard)),
                Ok(None) => {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        return Ok(None);
                    }
                    let rem = deadline.saturating_duration_since(now);
                    std::thread::sleep(rem.min(std::time::Duration::from_millis(15)));
                }
                Err(e) => {
                    let code = if e == "invalid_file_name" {
                        "invalid_file_name"
                    } else if e == "invalid_path" {
                        "invalid_path"
                    } else if e.starts_with("lock_open_failed") {
                        "lock_open_failed"
                    } else if e.starts_with("lock_fstat_failed") {
                        "lock_fstat_failed"
                    } else if e == "lock_unsafe_target" {
                        "lock_unsafe_target"
                    } else {
                        "flock_failed"
                    };
                    return Err(code);
                }
            }
        }
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        // SAFETY: Release advisory flock before closing owned fd.
        let _ = unsafe { libc::flock(self.fd.as_raw_fd(), libc::LOCK_UN) };
    }
}
