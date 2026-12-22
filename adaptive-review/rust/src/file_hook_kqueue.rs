//! Cross-platform kernel directory event watcher (`kqueue` on macOS/BSD, `inotify` on Linux,
//! bounded backoff on Windows) and `O_NOFOLLOW | O_NONBLOCK` regular-file bounded reader.

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

/// Read a regular non-symlink file up to `max_bytes` using `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`
/// on Unix (rejecting symlinks, FIFOs, directories, and oversized files). Returns `Ok(None)` when
/// the file does not exist.
pub fn read_regular_file_bounded(path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    {
        match std::fs::symlink_metadata(path) {
            Ok(m) => {
                if m.file_type().is_symlink() {
                    return Err(format!("refusing symlink file '{}'", path.display()));
                }
                if !m.is_file() {
                    return Err(format!("refusing non-regular file '{}'", path.display()));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(format!("failed inspecting '{}': {e}", path.display()));
            }
        }
    }

    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "failed opening regular file '{}': {e}",
                path.display()
            ));
        }
    };

    let meta = file
        .metadata()
        .map_err(|e| format!("failed stat on '{}': {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("refusing non-regular file '{}'", path.display()));
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "file '{}' exceeds maximum allowed size ({} > {max_bytes} bytes)",
            path.display(),
            meta.len()
        ));
    }

    let limit = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed reading '{}': {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "file '{}' exceeded {max_bytes} bytes while reading",
            path.display()
        ));
    }
    Ok(Some(buf))
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
mod platform {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    pub struct DirEventWatcher {
        kq_fd: libc::c_int,
        dir_fd: libc::c_int,
    }

    impl DirEventWatcher {
        pub fn new(dir: &Path) -> Result<Self, String> {
            let c_path = CString::new(dir.as_os_str().as_bytes())
                .map_err(|_| format!("directory path '{}' contains NUL byte", dir.display()))?;

            #[cfg(target_os = "macos")]
            let open_flags = libc::O_RDONLY
                | libc::O_EVTONLY
                | libc::O_CLOEXEC
                | libc::O_DIRECTORY
                | libc::O_NOFOLLOW;
            #[cfg(not(target_os = "macos"))]
            let open_flags =
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW;

            // SAFETY: `c_path` is a valid NUL-terminated C string; `libc::open` returns a new fd
            // or -1 on error, which we check immediately.
            let dir_fd = unsafe { libc::open(c_path.as_ptr(), open_flags) };
            if dir_fd < 0 {
                return Err(format!(
                    "failed opening watch directory '{}': {}",
                    dir.display(),
                    io::Error::last_os_error()
                ));
            }

            // SAFETY: `libc::kqueue` takes no arguments and returns a new kqueue fd or -1.
            let kq_fd = unsafe { libc::kqueue() };
            if kq_fd < 0 {
                let err = io::Error::last_os_error();
                // SAFETY: `dir_fd` is a valid open file descriptor owned by this function.
                unsafe {
                    libc::close(dir_fd);
                }
                return Err(format!("failed creating kqueue: {err}"));
            }

            // SAFETY: Setting FD_CLOEXEC on `kq_fd` prevents fd leaks into child `orca` processes.
            let _ = unsafe { libc::fcntl(kq_fd, libc::F_SETFD, libc::FD_CLOEXEC) };

            let fflags = libc::NOTE_WRITE
                | libc::NOTE_EXTEND
                | libc::NOTE_ATTRIB
                | libc::NOTE_RENAME
                | libc::NOTE_DELETE
                | libc::NOTE_LINK
                | libc::NOTE_REVOKE;
            let change = libc::kevent {
                ident: dir_fd as libc::uintptr_t,
                filter: libc::EVFILT_VNODE,
                flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR,
                fflags,
                data: 0,
                udata: std::ptr::null_mut(),
            };

            // SAFETY: `kq_fd` is valid; `change` is a valid initialized `kevent` struct passed with
            // nchanges=1, nevents=0, and null timeout for non-blocking registration.
            let reg = unsafe {
                libc::kevent(
                    kq_fd,
                    &change as *const libc::kevent,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            if reg < 0 {
                let err = io::Error::last_os_error();
                // SAFETY: Both `kq_fd` and `dir_fd` are valid open descriptors owned exclusively here.
                unsafe {
                    libc::close(kq_fd);
                    libc::close(dir_fd);
                }
                return Err(format!(
                    "failed registering kqueue vnode watch on '{}': {err}",
                    dir.display()
                ));
            }

            Ok(Self { kq_fd, dir_fd })
        }

        pub fn wait_timeout(&mut self, timeout: Duration) -> Result<bool, String> {
            let deadline = Instant::now() + timeout;
            let mut event = libc::kevent {
                ident: 0,
                filter: 0,
                flags: 0,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };

            loop {
                let rem = deadline.saturating_duration_since(Instant::now());
                let ts = libc::timespec {
                    tv_sec: rem.as_secs().min(i64::MAX as u64) as libc::time_t,
                    tv_nsec: rem.subsec_nanos() as libc::c_long,
                };
                // SAFETY: `self.kq_fd` is valid; `event` is writable for nevents=1; `ts` is a valid
                // `timespec` pointer for the duration of this syscall.
                let n = unsafe {
                    libc::kevent(
                        self.kq_fd,
                        std::ptr::null(),
                        0,
                        &mut event as *mut libc::kevent,
                        1,
                        &ts as *const libc::timespec,
                    )
                };
                if n > 0 {
                    return Ok(true);
                }
                if n == 0 {
                    return Ok(false);
                }
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    if Instant::now() >= deadline {
                        return Ok(false);
                    }
                    continue;
                }
                return Err(format!("kevent wait failed: {err}"));
            }
        }
    }

    impl Drop for DirEventWatcher {
        fn drop(&mut self) {
            // SAFETY: Both descriptors are uniquely owned by `self` and closed exactly once on drop.
            unsafe {
                libc::close(self.kq_fd);
                libc::close(self.dir_fd);
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    pub struct DirEventWatcher {
        inotify_fd: libc::c_int,
        watch_fd: libc::c_int,
    }

    impl DirEventWatcher {
        pub fn new(dir: &Path) -> Result<Self, String> {
            let c_path = CString::new(dir.as_os_str().as_bytes())
                .map_err(|_| format!("directory path '{}' contains NUL byte", dir.display()))?;

            // SAFETY: `inotify_init1` initializes a new non-blocking CLOEXEC inotify fd or returns -1.
            let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if inotify_fd < 0 {
                return Err(format!(
                    "failed initializing inotify: {}",
                    io::Error::last_os_error()
                ));
            }

            let mask = libc::IN_MOVED_TO
                | libc::IN_CREATE
                | libc::IN_CLOSE_WRITE
                | libc::IN_MODIFY
                | libc::IN_DELETE_SELF
                | libc::IN_MOVE_SELF
                | libc::IN_DONT_FOLLOW
                | libc::IN_ONLYDIR;
            // SAFETY: `inotify_fd` is valid and `c_path` is a valid NUL-terminated path.
            let watch_fd = unsafe { libc::inotify_add_watch(inotify_fd, c_path.as_ptr(), mask) };
            if watch_fd < 0 {
                let err = io::Error::last_os_error();
                // SAFETY: `inotify_fd` is owned exclusively here.
                unsafe {
                    libc::close(inotify_fd);
                }
                return Err(format!(
                    "failed adding inotify watch on '{}': {err}",
                    dir.display()
                ));
            }

            Ok(Self {
                inotify_fd,
                watch_fd,
            })
        }

        pub fn wait_timeout(&mut self, timeout: Duration) -> Result<bool, String> {
            let deadline = Instant::now() + timeout;
            let mut pfd = libc::pollfd {
                fd: self.inotify_fd,
                events: libc::POLLIN,
                revents: 0,
            };

            loop {
                let rem = deadline.saturating_duration_since(Instant::now());
                let wait_ms = rem.as_millis().min(i32::MAX as u128) as libc::c_int;
                // SAFETY: `pfd` points to a single valid `pollfd` struct with an open `inotify_fd`.
                let n = unsafe { libc::poll(&mut pfd as *mut libc::pollfd, 1, wait_ms) };
                if n > 0 {
                    self.drain_events()?;
                    return Ok(true);
                }
                if n == 0 {
                    return Ok(false);
                }
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    if Instant::now() >= deadline {
                        return Ok(false);
                    }
                    continue;
                }
                return Err(format!("inotify poll failed: {err}"));
            }
        }

        fn drain_events(&mut self) -> Result<(), String> {
            let mut buf = [0u8; 4096];
            loop {
                // SAFETY: `self.inotify_fd` is non-blocking; `buf` is a valid writable stack buffer.
                let n = unsafe {
                    libc::read(
                        self.inotify_fd,
                        buf.as_mut_ptr().cast::<libc::c_void>(),
                        buf.len(),
                    )
                };
                if n > 0 {
                    continue;
                }
                if n == 0 {
                    return Ok(());
                }
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => {
                        return Ok(());
                    }
                    Some(libc::EINTR) => continue,
                    _ => return Err(format!("inotify read drain failed: {err}")),
                }
            }
        }
    }

    impl Drop for DirEventWatcher {
        fn drop(&mut self) {
            // SAFETY: Both descriptors are uniquely owned by `self` and cleaned up once on drop.
            unsafe {
                let _ = libc::inotify_rm_watch(self.inotify_fd, self.watch_fd);
                libc::close(self.inotify_fd);
            }
        }
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    target_os = "linux"
)))]
mod platform {
    use std::path::Path;
    use std::thread;
    use std::time::Duration;

    pub struct DirEventWatcher {
        backoff_ms: u64,
    }

    impl DirEventWatcher {
        pub fn new(dir: &Path) -> Result<Self, String> {
            if !dir.is_dir() {
                return Err(format!(
                    "watch directory '{}' does not exist",
                    dir.display()
                ));
            }
            Ok(Self { backoff_ms: 40 })
        }

        pub fn wait_timeout(&mut self, timeout: Duration) -> Result<bool, String> {
            let step = timeout.min(Duration::from_millis(self.backoff_ms));
            thread::sleep(step);
            self.backoff_ms = (self.backoff_ms.saturating_mul(2)).min(250);
            Ok(false)
        }
    }
}

pub use platform::DirEventWatcher;

/// Helper returning remaining timeout clamped against a monotonic deadline.
pub fn remaining_until(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}
