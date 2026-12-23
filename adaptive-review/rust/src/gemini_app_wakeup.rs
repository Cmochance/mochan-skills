//! Single-kqueue (macOS/BSD) / single-inotify (Linux) / bounded-backoff (Windows) tri-source
//! active wakeup multiplexer combining `turn_dir` file creation, `Gemini.app` process exit
//! (`EVFILT_PROC(NOTE_EXIT)` + `ESRCH`), and `diagnostic*.log` incremental lifecycle signals.

#[path = "gemini_app_log_tailer.rs"]
mod log_tailer;

pub use log_tailer::{DiagLifecycleSignal, DiagLogTailer};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TriWakeOutcome {
    pub turn_dir_event: bool,
    pub process_exited: bool,
    pub diag_signal: Option<DiagLifecycleSignal>,
}

impl TriWakeOutcome {
    pub fn has_any(&self) -> bool {
        self.turn_dir_event || self.process_exited || self.diag_signal.is_some()
    }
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
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::TriWakeOutcome;
    use super::log_tailer::{
        DiagLifecycleSignal, DiagLogTailer, current_euid, merge_signal, verify_diag_log_dir,
    };

    const TAG_TURN_DIR: usize = 1;
    const TAG_PROC: usize = 2;
    const TAG_LOG_DIR: usize = 3;
    const TAG_LOG_FILE: usize = 4;

    fn zeroed_kevent() -> libc::kevent {
        libc::kevent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        }
    }

    fn open_dir_fd(dir: &Path) -> Result<OwnedFd, String> {
        let c_path = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| format!("directory path '{}' contains NUL byte", dir.display()))?;
        #[cfg(target_os = "macos")]
        let open_flags = libc::O_RDONLY
            | libc::O_EVTONLY
            | libc::O_CLOEXEC
            | libc::O_DIRECTORY
            | libc::O_NOFOLLOW;
        #[cfg(not(target_os = "macos"))]
        let open_flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW;

        // SAFETY: `c_path` is a valid NUL-terminated C string; `libc::open` returns a new fd or -1.
        let raw = unsafe { libc::open(c_path.as_ptr(), open_flags) };
        if raw < 0 {
            return Err(format!(
                "failed opening watch directory '{}': {}",
                dir.display(),
                io::Error::last_os_error()
            ));
        }
        // SAFETY: `raw >= 0` is a freshly created file descriptor owned exclusively by this scope.
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    fn open_verified_log_dir_fd(log_dir: &Path) -> Result<OwnedFd, String> {
        let expected = verify_diag_log_dir(log_dir)?;
        let fd = open_dir_fd(log_dir)?;
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fd` is a valid open descriptor and `st` points to writable `libc::stat` storage.
        let rc = unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) };
        if rc < 0 {
            return Err(format!(
                "failed fstat on diagnostic log directory '{}'",
                log_dir.display()
            ));
        }
        // SAFETY: `libc::fstat` returned 0, so `st` is fully initialized.
        let st = unsafe { st.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        let dev_match = st.st_dev as u64 == expected.dev;
        #[allow(clippy::unnecessary_cast)]
        let ino_match = st.st_ino as u64 == expected.ino;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
            || st.st_uid != current_euid()
            || !dev_match
            || !ino_match
        {
            return Err(format!(
                "diagnostic log directory '{}' failed fstat identity/ownership verification",
                log_dir.display()
            ));
        }
        Ok(fd)
    }

    fn register_vnode(kq_fd: libc::c_int, fd: libc::c_int, tag: usize) -> Result<(), String> {
        let fflags = libc::NOTE_WRITE
            | libc::NOTE_EXTEND
            | libc::NOTE_ATTRIB
            | libc::NOTE_RENAME
            | libc::NOTE_DELETE
            | libc::NOTE_LINK
            | libc::NOTE_REVOKE;
        let change = libc::kevent {
            ident: fd as libc::uintptr_t,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR,
            fflags,
            data: 0,
            udata: tag as *mut libc::c_void,
        };
        // SAFETY: `kq_fd` is valid; `change` is initialized with `nchanges=1, nevents=0, timeout=null`.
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
            return Err(format!(
                "failed registering kqueue vnode watch: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    pub struct TriSourceWakeupWatcher {
        kq_fd: OwnedFd,
        _turn_dir_fd: OwnedFd,
        log_dir_fd: Option<OwnedFd>,
        tailer: Option<DiagLogTailer>,
        proc_watched: bool,
        diag_watch_healthy: bool,
        pending_proc_exit: bool,
        pending_diag_signal: Option<DiagLifecycleSignal>,
    }

    impl TriSourceWakeupWatcher {
        pub fn new(
            turn_dir: &Path,
            gemini_pid: Option<u32>,
            diag_log_dir: Option<&Path>,
        ) -> Result<Self, String> {
            Self::new_with_pre_register_hook(turn_dir, gemini_pid, diag_log_dir, || {})
        }

        pub fn from_turn_dir_only(turn_dir: &Path) -> Result<Self, String> {
            Self::new(turn_dir, None, None)
        }

        #[doc(hidden)]
        pub fn new_with_pre_register_hook<F>(
            turn_dir: &Path,
            gemini_pid: Option<u32>,
            diag_log_dir: Option<&Path>,
            before_log_file_register: F,
        ) -> Result<Self, String>
        where
            F: FnOnce(),
        {
            // Step A: hard prerequisite `turn_dir` + `kq_fd`
            let turn_dir_fd = open_dir_fd(turn_dir)?;
            // SAFETY: `libc::kqueue` takes no arguments and returns a new fd or -1.
            let raw_kq = unsafe { libc::kqueue() };
            if raw_kq < 0 {
                return Err(format!(
                    "failed creating kqueue: {}",
                    io::Error::last_os_error()
                ));
            }
            // SAFETY: `raw_kq >= 0` is a newly created kqueue descriptor uniquely owned here.
            let kq_fd = unsafe { OwnedFd::from_raw_fd(raw_kq) };
            // SAFETY: Setting `FD_CLOEXEC` on our valid `kq_fd` prevents descriptor leaks to child processes.
            let _ = unsafe { libc::fcntl(kq_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
            register_vnode(kq_fd.as_raw_fd(), turn_dir_fd.as_raw_fd(), TAG_TURN_DIR)?;

            // Step B: optional `EVFILT_PROC(NOTE_EXIT)` + `ESRCH` capture
            let mut proc_watched = false;
            let mut pending_proc_exit = false;
            if let Some(pid) = gemini_pid.filter(|&p| p > 0) {
                let change = libc::kevent {
                    ident: pid as libc::uintptr_t,
                    filter: libc::EVFILT_PROC,
                    flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
                    fflags: libc::NOTE_EXIT,
                    data: 0,
                    udata: TAG_PROC as *mut libc::c_void,
                };
                // SAFETY: `kq_fd` is valid; `change` registers `EVFILT_PROC` without blocking (`nevents=0`).
                let rc = unsafe {
                    libc::kevent(
                        kq_fd.as_raw_fd(),
                        &change as *const libc::kevent,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                };
                if rc == 0 {
                    proc_watched = true;
                } else if io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    proc_watched = true;
                    pending_proc_exit = true;
                }
            }

            // Step C: optional `diag_log_dir` (dir watch -> open tailer -> file watch -> post-register catch-up)
            let mut log_dir_fd = None;
            let mut tailer = None;
            let mut diag_watch_healthy = false;
            let mut pending_diag_signal = None;

            if let Some(dir) = diag_log_dir {
                let kq_raw = kq_fd.as_raw_fd();
                let step_c = (|| -> Result<
                    (OwnedFd, DiagLogTailer, Option<DiagLifecycleSignal>),
                    String,
                > {
                    let ld_fd = open_verified_log_dir_fd(dir)?;
                    register_vnode(kq_raw, ld_fd.as_raw_fd(), TAG_LOG_DIR)?;
                    let mut t = DiagLogTailer::open_in_verified_dir(dir)?;
                    before_log_file_register();
                    if let Some(cur_file) = t.current_file() {
                        register_vnode(kq_raw, cur_file.as_raw_fd(), TAG_LOG_FILE)?;
                    }
                    let mut sig = t.rotate_if_newer_with_registrar(|_, f: &File| {
                        register_vnode(kq_raw, f.as_raw_fd(), TAG_LOG_FILE)
                    })?;
                    sig = merge_signal(sig, t.drain_step()?);
                    Ok((ld_fd, t, sig))
                })();

                if let Ok((ld_fd, t, sig)) = step_c {
                    log_dir_fd = Some(ld_fd);
                    tailer = Some(t);
                    diag_watch_healthy = true;
                    pending_diag_signal = sig;
                }
            }

            Ok(Self {
                kq_fd,
                _turn_dir_fd: turn_dir_fd,
                log_dir_fd,
                tailer,
                proc_watched,
                diag_watch_healthy,
                pending_proc_exit,
                pending_diag_signal,
            })
        }

        pub fn has_pending_proc_exit(&self) -> bool {
            self.pending_proc_exit
        }

        pub fn has_diag_log_watch(&self) -> bool {
            self.diag_watch_healthy
        }

        pub fn is_proc_watched(&self) -> bool {
            self.proc_watched
        }

        pub fn restore_buffered_events(
            &mut self,
            proc_exited: bool,
            sig: Option<DiagLifecycleSignal>,
        ) {
            self.pending_proc_exit |= proc_exited;
            self.pending_diag_signal = merge_signal(self.pending_diag_signal, sig);
        }

        pub fn poll_nonblocking(&mut self) -> Result<TriWakeOutcome, String> {
            self.wait_next(Duration::ZERO)
        }

        fn degrade_diag_watch(&mut self) {
            self.tailer = None;
            self.log_dir_fd = None;
            self.diag_watch_healthy = false;
        }

        fn process_log_updates(
            &mut self,
            check_dir: bool,
            drain_file: bool,
        ) -> (Option<DiagLifecycleSignal>, bool) {
            let kq_raw = self.kq_fd.as_raw_fd();
            let Some(ref mut t) = self.tailer else {
                return (None, false);
            };
            let mut best = None;
            if drain_file {
                match t.drain_step() {
                    Ok(sig) => best = merge_signal(best, sig),
                    Err(_) => {
                        self.degrade_diag_watch();
                        return (best, true);
                    }
                }
            }
            if check_dir {
                match t.rotate_if_newer_with_registrar(|_, f: &File| {
                    register_vnode(kq_raw, f.as_raw_fd(), TAG_LOG_FILE)
                }) {
                    Ok(sig) => best = merge_signal(best, sig),
                    Err(_) => {
                        self.degrade_diag_watch();
                        return (best, true);
                    }
                }
            }
            (best, false)
        }

        pub fn wait_next(&mut self, timeout: Duration) -> Result<TriWakeOutcome, String> {
            let deadline = Instant::now() + timeout;
            let mut outcome = TriWakeOutcome::default();

            if self.pending_proc_exit || self.pending_diag_signal.is_some() {
                outcome.process_exited = std::mem::take(&mut self.pending_proc_exit);
                outcome.diag_signal = self.pending_diag_signal.take();
                let _ = self.drain_kqueue_once(Duration::ZERO, &mut outcome)?;
                return Ok(outcome);
            }

            loop {
                let has_backlog = self
                    .tailer
                    .as_ref()
                    .is_some_and(DiagLogTailer::has_unread_backlog);
                let wait_slice = if has_backlog {
                    Duration::ZERO
                } else {
                    deadline.saturating_duration_since(Instant::now())
                };

                let degraded = self.drain_kqueue_once(wait_slice, &mut outcome)?;
                if has_backlog && self.diag_watch_healthy {
                    let (sig, deg2) = self.process_log_updates(false, true);
                    outcome.diag_signal = merge_signal(outcome.diag_signal, sig);
                    if deg2 {
                        return Ok(outcome);
                    }
                }

                if outcome.has_any() || degraded {
                    return Ok(outcome);
                }

                let still_backlog = self
                    .tailer
                    .as_ref()
                    .is_some_and(DiagLogTailer::has_unread_backlog);
                if !still_backlog && Instant::now() >= deadline {
                    return Ok(outcome);
                }
                if timeout.is_zero() && !still_backlog {
                    return Ok(outcome);
                }
            }
        }

        fn drain_kqueue_once(
            &mut self,
            wait_slice: Duration,
            outcome: &mut TriWakeOutcome,
        ) -> Result<bool, String> {
            let mut events = [zeroed_kevent(); 16];
            let ts = libc::timespec {
                tv_sec: wait_slice.as_secs().min(i64::MAX as u64) as libc::time_t,
                tv_nsec: wait_slice.subsec_nanos() as libc::c_long,
            };
            // SAFETY: `self.kq_fd` is valid; `events` is a writable array of 16 `kevent` structs;
            // `ts` is a valid `timespec` for the syscall duration.
            let n = unsafe {
                libc::kevent(
                    self.kq_fd.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    &ts as *const libc::timespec,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    return Ok(false);
                }
                return Err(format!("kevent wait failed: {err}"));
            }
            if n == 0 {
                return Ok(false);
            }

            let active_log_file_fd = self
                .tailer
                .as_ref()
                .and_then(DiagLogTailer::current_file)
                .map(AsRawFd::as_raw_fd);
            let active_log_dir_fd = self.log_dir_fd.as_ref().map(AsRawFd::as_raw_fd);

            let mut need_log_dir_check = false;
            let mut need_log_file_drain = false;
            let mut need_degrade = false;

            for ev in &events[..n as usize] {
                let tag = ev.udata as usize;
                let has_err = (ev.flags & libc::EV_ERROR) != 0;
                match tag {
                    TAG_TURN_DIR => {
                        outcome.turn_dir_event = true;
                    }
                    TAG_PROC => {
                        if has_err {
                            if ev.data == libc::ESRCH as isize {
                                outcome.process_exited = true;
                            }
                        } else if (ev.fflags & libc::NOTE_EXIT) != 0 {
                            outcome.process_exited = true;
                        }
                    }
                    TAG_LOG_DIR if active_log_dir_fd == Some(ev.ident as libc::c_int) => {
                        if has_err
                            || (ev.fflags
                                & (libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE))
                                != 0
                        {
                            need_degrade = true;
                        } else {
                            need_log_dir_check = true;
                        }
                    }
                    TAG_LOG_FILE if active_log_file_fd == Some(ev.ident as libc::c_int) => {
                        if has_err || (ev.fflags & libc::NOTE_REVOKE) != 0 {
                            need_degrade = true;
                        } else {
                            need_log_file_drain = true;
                            if (ev.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME)) != 0 {
                                need_log_dir_check = true;
                            }
                        }
                    }
                    _ => {}
                }
            }

            if need_degrade {
                self.degrade_diag_watch();
                return Ok(true);
            }

            if need_log_dir_check || need_log_file_drain {
                let (sig, degraded) =
                    self.process_log_updates(need_log_dir_check, need_log_file_drain);
                outcome.diag_signal = merge_signal(outcome.diag_signal, sig);
                return Ok(degraded);
            }

            Ok(false)
        }
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
#[path = "gemini_app_wakeup_fallback.rs"]
mod platform;

pub use platform::TriSourceWakeupWatcher;
