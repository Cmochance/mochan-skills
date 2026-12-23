//! Non-BSD platform backends for `TriSourceWakeupWatcher`:
//! single-`inotify` multiplexer on Linux and bounded backoff polling on Windows/other platforms.

#[cfg(target_os = "linux")]
mod inner {
    use std::ffi::CString;
    use std::fs::File;
    use std::io;
    use std::mem::size_of;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::super::TriWakeOutcome;
    use super::super::log_tailer::{
        DiagLifecycleSignal, DiagLogTailer, merge_signal, verify_diag_log_dir,
    };

    fn add_inotify_watch(
        inotify_fd: libc::c_int,
        path: &Path,
        mask: u32,
    ) -> Result<libc::c_int, String> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("watch path '{}' contains NUL byte", path.display()))?;
        // SAFETY: `inotify_fd` is valid and `c_path` is a valid NUL-terminated string.
        let wd = unsafe { libc::inotify_add_watch(inotify_fd, c_path.as_ptr(), mask) };
        if wd < 0 {
            return Err(format!(
                "failed adding inotify watch on '{}': {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }
        Ok(wd)
    }

    pub struct TriSourceWakeupWatcher {
        inotify_fd: OwnedFd,
        turn_dir_wd: libc::c_int,
        log_dir_wd: Option<libc::c_int>,
        current_log_file_wd: Option<libc::c_int>,
        tailer: Option<DiagLogTailer>,
        diag_watch_healthy: bool,
        pending_proc_exit: bool,
        pending_diag_signal: Option<DiagLifecycleSignal>,
    }

    impl TriSourceWakeupWatcher {
        pub fn new(
            turn_dir: &Path,
            _gemini_pid: Option<u32>,
            diag_log_dir: Option<&Path>,
        ) -> Result<Self, String> {
            Self::new_with_pre_register_hook(turn_dir, _gemini_pid, diag_log_dir, || {})
        }

        pub fn from_turn_dir_only(turn_dir: &Path) -> Result<Self, String> {
            Self::new(turn_dir, None, None)
        }

        #[doc(hidden)]
        pub fn new_with_pre_register_hook<F>(
            turn_dir: &Path,
            _gemini_pid: Option<u32>,
            diag_log_dir: Option<&Path>,
            before_log_file_register: F,
        ) -> Result<Self, String>
        where
            F: FnOnce(),
        {
            // SAFETY: `inotify_init1` initializes a new non-blocking CLOEXEC fd or returns -1.
            let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if raw < 0 {
                return Err(format!(
                    "failed initializing inotify: {}",
                    io::Error::last_os_error()
                ));
            }
            // SAFETY: `raw >= 0` is uniquely owned by this struct.
            let inotify_fd = unsafe { OwnedFd::from_raw_fd(raw) };

            let dir_mask = libc::IN_MOVED_TO
                | libc::IN_CREATE
                | libc::IN_CLOSE_WRITE
                | libc::IN_MODIFY
                | libc::IN_DELETE_SELF
                | libc::IN_MOVE_SELF
                | libc::IN_DONT_FOLLOW
                | libc::IN_ONLYDIR;
            let turn_dir_wd = add_inotify_watch(inotify_fd.as_raw_fd(), turn_dir, dir_mask)?;

            let mut log_dir_wd = None;
            let mut current_log_file_wd = None;
            let mut tailer = None;
            let mut diag_watch_healthy = false;
            let mut pending_diag_signal = None;

            if let Some(dir) = diag_log_dir {
                let ino_raw = inotify_fd.as_raw_fd();
                let file_mask = libc::IN_MODIFY
                    | libc::IN_CLOSE_WRITE
                    | libc::IN_DELETE_SELF
                    | libc::IN_MOVE_SELF
                    | libc::IN_DONT_FOLLOW;
                let mut ld_wd_guard: Option<libc::c_int> = None;
                let mut lf_wd_guard: Option<libc::c_int> = None;
                let step_c =
                    (|| -> Result<(DiagLogTailer, Option<DiagLifecycleSignal>), String> {
                        let _ = verify_diag_log_dir(dir)?;
                        ld_wd_guard = Some(add_inotify_watch(ino_raw, dir, dir_mask)?);
                        let mut t = DiagLogTailer::open_in_verified_dir(dir)?;
                        before_log_file_register();
                        if let Some(p) = t.current_file_path() {
                            lf_wd_guard = Some(add_inotify_watch(ino_raw, &p, file_mask)?);
                        }
                        let mut sig = t.rotate_if_newer_with_registrar(|p: &Path, _: &File| {
                            let new_wd = add_inotify_watch(ino_raw, p, file_mask)?;
                            if let Some(old) = lf_wd_guard.replace(new_wd) {
                                // SAFETY: `ino_raw` and `old` are valid inotify watch descriptors.
                                unsafe {
                                    let _ = libc::inotify_rm_watch(ino_raw, old);
                                }
                            }
                            Ok(())
                        })?;
                        sig = merge_signal(sig, t.drain_step()?);
                        Ok((t, sig))
                    })();

                match step_c {
                    Ok((t, sig)) => {
                        log_dir_wd = ld_wd_guard;
                        current_log_file_wd = lf_wd_guard;
                        tailer = Some(t);
                        diag_watch_healthy = true;
                        pending_diag_signal = sig;
                    }
                    Err(_) => {
                        if let Some(wd) = lf_wd_guard {
                            // SAFETY: `ino_raw` and `wd` are valid inotify watch descriptors.
                            unsafe {
                                let _ = libc::inotify_rm_watch(ino_raw, wd);
                            }
                        }
                        if let Some(wd) = ld_wd_guard {
                            // SAFETY: `ino_raw` and `wd` are valid inotify watch descriptors.
                            unsafe {
                                let _ = libc::inotify_rm_watch(ino_raw, wd);
                            }
                        }
                    }
                }
            }

            Ok(Self {
                inotify_fd,
                turn_dir_wd,
                log_dir_wd,
                current_log_file_wd,
                tailer,
                diag_watch_healthy,
                pending_proc_exit: false,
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
            false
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
            let ino_raw = self.inotify_fd.as_raw_fd();
            if let Some(wd) = self.current_log_file_wd.take() {
                // SAFETY: `ino_raw` is valid and `wd` was registered on it.
                unsafe {
                    let _ = libc::inotify_rm_watch(ino_raw, wd);
                }
            }
            if let Some(wd) = self.log_dir_wd.take() {
                // SAFETY: `ino_raw` is valid and `wd` was registered on it.
                unsafe {
                    let _ = libc::inotify_rm_watch(ino_raw, wd);
                }
            }
            self.tailer = None;
            self.diag_watch_healthy = false;
        }

        fn process_log_updates(
            &mut self,
            check_dir: bool,
            drain_file: bool,
        ) -> (Option<DiagLifecycleSignal>, bool) {
            let ino_raw = self.inotify_fd.as_raw_fd();
            let file_mask = libc::IN_MODIFY
                | libc::IN_CLOSE_WRITE
                | libc::IN_DELETE_SELF
                | libc::IN_MOVE_SELF
                | libc::IN_DONT_FOLLOW;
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
                let mut cur_wd = self.current_log_file_wd;
                let rot_res = t.rotate_if_newer_with_registrar(|p: &Path, _: &File| {
                    let new_wd = add_inotify_watch(ino_raw, p, file_mask)?;
                    if let Some(old) = cur_wd.replace(new_wd) {
                        // SAFETY: `ino_raw` and `old` are valid inotify watch descriptors.
                        unsafe {
                            let _ = libc::inotify_rm_watch(ino_raw, old);
                        }
                    }
                    Ok(())
                });
                self.current_log_file_wd = cur_wd;
                match rot_res {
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
                let _ = self.drain_events(&mut outcome)?;
                return Ok(outcome);
            }

            loop {
                let has_backlog = self
                    .tailer
                    .as_ref()
                    .is_some_and(DiagLogTailer::has_unread_backlog);
                let rem = if has_backlog {
                    Duration::ZERO
                } else {
                    deadline.saturating_duration_since(Instant::now())
                };
                let wait_ms = rem.as_millis().min(i32::MAX as u128) as libc::c_int;
                let mut pfd = libc::pollfd {
                    fd: self.inotify_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `pfd` points to a single valid `pollfd` with an open `inotify_fd`.
                let n = unsafe { libc::poll(&mut pfd as *mut libc::pollfd, 1, wait_ms) };
                let mut degraded = false;
                if n > 0 {
                    degraded = self.drain_events(&mut outcome)?;
                } else if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::EINTR) {
                        return Err(format!("inotify poll failed: {err}"));
                    }
                }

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

        fn drain_events(&mut self, outcome: &mut TriWakeOutcome) -> Result<bool, String> {
            let mut buf = [0u8; 4096];
            let mut need_log_dir = false;
            let mut need_log_file = false;
            let mut need_degrade = false;

            loop {
                // SAFETY: `self.inotify_fd` is non-blocking; `buf` is valid writable stack storage.
                let n = unsafe {
                    libc::read(
                        self.inotify_fd.as_raw_fd(),
                        buf.as_mut_ptr().cast::<libc::c_void>(),
                        buf.len(),
                    )
                };
                if n > 0 {
                    let mut off = 0usize;
                    let total = n as usize;
                    let hdr_size = size_of::<libc::inotify_event>();
                    while off + hdr_size <= total {
                        // SAFETY: `off + hdr_size <= total <= buf.len()`; `read_unaligned` handles arbitrary alignment.
                        let ev = unsafe {
                            std::ptr::read_unaligned(
                                buf.as_ptr().add(off).cast::<libc::inotify_event>(),
                            )
                        };
                        let step = hdr_size.saturating_add(ev.len as usize);
                        off = off.saturating_add(step.max(hdr_size));

                        if (ev.mask & libc::IN_Q_OVERFLOW) != 0 {
                            outcome.turn_dir_event = true;
                            need_log_dir = true;
                            need_log_file = true;
                            continue;
                        }
                        if ev.wd == self.turn_dir_wd {
                            outcome.turn_dir_event = true;
                        } else if self.log_dir_wd == Some(ev.wd) {
                            if (ev.mask
                                & (libc::IN_IGNORED
                                    | libc::IN_DELETE_SELF
                                    | libc::IN_MOVE_SELF
                                    | libc::IN_UNMOUNT))
                                != 0
                            {
                                need_degrade = true;
                            } else {
                                need_log_dir = true;
                            }
                        } else if self.current_log_file_wd == Some(ev.wd) {
                            if (ev.mask & (libc::IN_IGNORED | libc::IN_UNMOUNT)) != 0 {
                                need_degrade = true;
                            } else {
                                need_log_file = true;
                                if (ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF)) != 0 {
                                    need_log_dir = true;
                                }
                            }
                        }
                    }
                    continue;
                }
                if n == 0 {
                    break;
                }
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => break,
                    Some(libc::EINTR) => continue,
                    _ => return Err(format!("inotify read drain failed: {err}")),
                }
            }

            if need_degrade {
                self.degrade_diag_watch();
                return Ok(true);
            }
            if need_log_dir || need_log_file {
                let (sig, degraded) = self.process_log_updates(need_log_dir, need_log_file);
                outcome.diag_signal = merge_signal(outcome.diag_signal, sig);
                return Ok(degraded);
            }
            Ok(false)
        }
    }

    impl Drop for TriSourceWakeupWatcher {
        fn drop(&mut self) {
            let ino_raw = self.inotify_fd.as_raw_fd();
            // SAFETY: `ino_raw` is still open until `OwnedFd` drops after `Drop::drop`.
            unsafe {
                if let Some(wd) = self.current_log_file_wd.take() {
                    let _ = libc::inotify_rm_watch(ino_raw, wd);
                }
                if let Some(wd) = self.log_dir_wd.take() {
                    let _ = libc::inotify_rm_watch(ino_raw, wd);
                }
                let _ = libc::inotify_rm_watch(ino_raw, self.turn_dir_wd);
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod inner {
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::super::TriWakeOutcome;
    use super::super::log_tailer::{DiagLifecycleSignal, DiagLogTailer, merge_signal};

    pub struct TriSourceWakeupWatcher {
        backoff_ms: u64,
        tailer: Option<DiagLogTailer>,
        diag_watch_healthy: bool,
        pending_proc_exit: bool,
        pending_diag_signal: Option<DiagLifecycleSignal>,
    }

    impl TriSourceWakeupWatcher {
        pub fn new(
            turn_dir: &Path,
            _gemini_pid: Option<u32>,
            diag_log_dir: Option<&Path>,
        ) -> Result<Self, String> {
            Self::new_with_pre_register_hook(turn_dir, _gemini_pid, diag_log_dir, || {})
        }

        pub fn from_turn_dir_only(turn_dir: &Path) -> Result<Self, String> {
            Self::new(turn_dir, None, None)
        }

        #[doc(hidden)]
        pub fn new_with_pre_register_hook<F>(
            turn_dir: &Path,
            _gemini_pid: Option<u32>,
            diag_log_dir: Option<&Path>,
            before_log_file_register: F,
        ) -> Result<Self, String>
        where
            F: FnOnce(),
        {
            if !turn_dir.is_dir() {
                return Err(format!(
                    "watch directory '{}' does not exist",
                    turn_dir.display()
                ));
            }
            let mut tailer = None;
            let mut diag_watch_healthy = false;
            let mut pending_diag_signal = None;
            if let Some(dir) = diag_log_dir
                && let Ok(mut t) = DiagLogTailer::open_in_verified_dir(dir)
            {
                before_log_file_register();
                let mut sig = t
                    .rotate_if_newer_with_registrar(|_, _| Ok(()))
                    .ok()
                    .flatten();
                sig = merge_signal(sig, t.drain_step().ok().flatten());
                tailer = Some(t);
                diag_watch_healthy = true;
                pending_diag_signal = sig;
            }
            Ok(Self {
                backoff_ms: 40,
                tailer,
                diag_watch_healthy,
                pending_proc_exit: false,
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
            false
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

        pub fn wait_next(&mut self, timeout: Duration) -> Result<TriWakeOutcome, String> {
            let deadline = Instant::now() + timeout;
            let mut outcome = TriWakeOutcome::default();
            if self.pending_proc_exit || self.pending_diag_signal.is_some() {
                outcome.process_exited = std::mem::take(&mut self.pending_proc_exit);
                outcome.diag_signal = self.pending_diag_signal.take();
                return Ok(outcome);
            }
            loop {
                if let Some(ref mut t) = self.tailer {
                    let mut sig = match t.drain_step() {
                        Ok(s) => s,
                        Err(_) => {
                            self.tailer = None;
                            self.diag_watch_healthy = false;
                            return Ok(outcome);
                        }
                    };
                    match t.rotate_if_newer_with_registrar(|_, _| Ok(())) {
                        Ok(s) => sig = merge_signal(sig, s),
                        Err(_) => {
                            self.tailer = None;
                            self.diag_watch_healthy = false;
                            return Ok(outcome);
                        }
                    }
                    if sig.is_some() {
                        outcome.diag_signal = sig;
                        return Ok(outcome);
                    }
                    if t.has_unread_backlog() {
                        continue;
                    }
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Ok(outcome);
                }
                let step = rem.min(Duration::from_millis(self.backoff_ms));
                thread::sleep(step);
                self.backoff_ms = (self.backoff_ms.saturating_mul(2)).min(250);
            }
        }
    }
}

pub use inner::TriSourceWakeupWatcher;
