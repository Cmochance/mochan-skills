//! Advisory flock state lock (`sync.lock`, `O_NOFOLLOW`, `0o600`) with bounded wait timeout.

use crate::path_guard::VerifiedDir;

#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
pub struct StateLock {
    fd: OwnedFd,
}

#[cfg(not(unix))]
pub struct StateLock;

#[cfg(unix)]
impl StateLock {
    pub fn acquire(state_root: &VerifiedDir, timeout_ms: u64) -> Result<Self, &'static str> {
        let cname = CString::new("sync.lock").map_err(|_| "state_lock_failed")?;
        let flags = libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `state_root` is a verified open directory fd and `cname` is NUL-terminated.
        let raw_fd = unsafe {
            libc::openat(
                state_root.as_raw_fd(),
                cname.as_ptr(),
                flags,
                0o600 as libc::c_uint,
            )
        };
        if raw_fd < 0 {
            return Err("state_lock_failed");
        }
        // SAFETY: `raw_fd >= 0` is a freshly opened owned descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `st` points to writable `libc::stat` storage.
        if unsafe { libc::fstat(owned.as_raw_fd(), st.as_mut_ptr()) } != 0 {
            return Err("state_lock_failed");
        }
        // SAFETY: `fstat` succeeded.
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err("state_lock_failed");
        }
        // SAFETY: Enforce `0o600` mode on the lock file we opened.
        let _ = unsafe { libc::fchmod(owned.as_raw_fd(), 0o600) };

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            // SAFETY: `owned` is a valid open file descriptor.
            let rc = unsafe { libc::flock(owned.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Self { fd: owned });
            }
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err != libc::EWOULDBLOCK && err != libc::EAGAIN && err != libc::EINTR {
                return Err("state_lock_failed");
            }
            if Instant::now() >= deadline {
                return Err("state_lock_busy");
            }
            thread::sleep(Duration::from_millis(15));
        }
    }
}

#[cfg(unix)]
impl Drop for StateLock {
    fn drop(&mut self) {
        // SAFETY: Releasing advisory lock on valid owned fd before close.
        let _ = unsafe { libc::flock(self.fd.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(not(unix))]
impl StateLock {
    pub fn acquire(_state_root: &VerifiedDir, _timeout_ms: u64) -> Result<Self, &'static str> {
        Err("unsupported_platform")
    }
}
