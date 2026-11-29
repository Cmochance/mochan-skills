//! RAII-protected `termios` cbreak interactive TUI loop with async-signal-safe
//! self-pipe `SIGINT`/`SIGTERM`/`SIGWINCH` handling, arrow/escape sequence draining,
//! and `EINTR`-resilient terminal restoration.

use std::io::{self, Write};
use std::os::unix::io::RawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use crate::render::{RenderOptions, render_report};
use crate::usage::{METRICS, collect_usage, load_quota_snapshot};

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    let fd = WAKE_WRITE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = *b"q";
        // SAFETY: `libc::write` is POSIX async-signal-safe; `fd` is non-blocking.
        unsafe {
            let _ = libc::write(fd, byte.as_ptr().cast::<libc::c_void>(), 1);
        }
    }
}

extern "C" fn handle_winch_signal(_sig: libc::c_int) {
    let fd = WAKE_WRITE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = *b"w";
        // SAFETY: `libc::write` is POSIX async-signal-safe; `fd` is non-blocking.
        unsafe {
            let _ = libc::write(fd, byte.as_ptr().cast::<libc::c_void>(), 1);
        }
    }
}

/// RAII guard for POSIX `termios` cbreak mode: unconditionally restores original terminal
/// attributes on drop with `EINTR` retries and `TCSANOW` fallback.
pub struct TermiosGuard {
    fd: RawFd,
    old_attrs: libc::termios,
}

impl TermiosGuard {
    pub fn enter_cbreak(fd: RawFd) -> io::Result<Self> {
        let mut old_attrs: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `tcgetattr` populates `old_attrs` for valid TTY file descriptor `fd`.
        if unsafe { libc::tcgetattr(fd, &mut old_attrs) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut new_attrs = old_attrs;
        // Match Python `tty.setcbreak`: disable ECHO and ICANON, keep ISIG active, VMIN=1, VTIME=0.
        new_attrs.c_lflag &= !(libc::ECHO | libc::ICANON);
        new_attrs.c_cc[libc::VMIN] = 1;
        new_attrs.c_cc[libc::VTIME] = 0;
        // SAFETY: `new_attrs` is derived from valid `old_attrs` on the same `fd`.
        if unsafe { libc::tcsetattr(fd, libc::TCSADRAIN, &new_attrs) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, old_attrs })
    }
}

impl Drop for TermiosGuard {
    fn drop(&mut self) {
        // Retry `TCSADRAIN` on `EINTR`, then fall back to `TCSANOW` so terminal state
        // cannot be left stuck in cbreak/no-echo mode if a signal interrupts drop.
        for _ in 0..8 {
            // SAFETY: Restoring saved `termios` attributes on valid owned TTY fd.
            let rc = unsafe { libc::tcsetattr(self.fd, libc::TCSADRAIN, &self.old_attrs) };
            if rc == 0 {
                return;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        for _ in 0..8 {
            // SAFETY: Fallback immediate restore on valid TTY fd.
            let rc = unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.old_attrs) };
            if rc == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }
}

fn set_fd_nonblock_cloexec(fd: RawFd) {
    // SAFETY: Standard POSIX `fcntl` on freshly created pipe fd.
    unsafe {
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
        let fl_flags = libc::fcntl(fd, libc::F_GETFL);
        if fl_flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, fl_flags | libc::O_NONBLOCK);
        }
    }
}

struct SignalGuard {
    wake_read_fd: RawFd,
    wake_write_fd: RawFd,
    old_int: Option<libc::sigaction>,
    old_term: Option<libc::sigaction>,
    old_winch: Option<libc::sigaction>,
}

impl SignalGuard {
    fn install() -> Self {
        STOP_REQUESTED.store(false, Ordering::SeqCst);

        let mut fds = [-1 as libc::c_int; 2];
        let (wake_read_fd, wake_write_fd) = if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
            set_fd_nonblock_cloexec(fds[0]);
            set_fd_nonblock_cloexec(fds[1]);
            WAKE_WRITE_FD.store(fds[1], Ordering::SeqCst);
            (fds[0], fds[1])
        } else {
            (-1, -1)
        };

        let mut sa_stop: libc::sigaction = unsafe { std::mem::zeroed() };
        sa_stop.sa_sigaction = handle_stop_signal as *const () as libc::sighandler_t;
        sa_stop.sa_flags = 0;
        unsafe {
            libc::sigemptyset(&mut sa_stop.sa_mask);
        }

        let mut sa_winch: libc::sigaction = unsafe { std::mem::zeroed() };
        sa_winch.sa_sigaction = handle_winch_signal as *const () as libc::sighandler_t;
        sa_winch.sa_flags = 0;
        unsafe {
            libc::sigemptyset(&mut sa_winch.sa_mask);
        }

        let mut old_int: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut old_term: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut old_winch: libc::sigaction = unsafe { std::mem::zeroed() };
        let int_ok = unsafe { libc::sigaction(libc::SIGINT, &sa_stop, &mut old_int) } == 0;
        let term_ok = unsafe { libc::sigaction(libc::SIGTERM, &sa_stop, &mut old_term) } == 0;
        let winch_ok = unsafe { libc::sigaction(libc::SIGWINCH, &sa_winch, &mut old_winch) } == 0;

        Self {
            wake_read_fd,
            wake_write_fd,
            old_int: int_ok.then_some(old_int),
            old_term: term_ok.then_some(old_term),
            old_winch: winch_ok.then_some(old_winch),
        }
    }

    fn drain_wake_pipe(&self) {
        if self.wake_read_fd < 0 {
            return;
        }
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: Non-blocking read from owned pipe read end.
            let n = unsafe {
                libc::read(
                    self.wake_read_fd,
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        if let Some(old) = self.old_int {
            unsafe {
                libc::sigaction(libc::SIGINT, &old, std::ptr::null_mut());
            }
        }
        if let Some(old) = self.old_term {
            unsafe {
                libc::sigaction(libc::SIGTERM, &old, std::ptr::null_mut());
            }
        }
        if let Some(old) = self.old_winch {
            unsafe {
                libc::sigaction(libc::SIGWINCH, &old, std::ptr::null_mut());
            }
        }
        WAKE_WRITE_FD.store(-1, Ordering::SeqCst);
        if self.wake_read_fd >= 0 {
            unsafe {
                libc::close(self.wake_read_fd);
            }
        }
        if self.wake_write_fd >= 0 {
            unsafe {
                libc::close(self.wake_write_fd);
            }
        }
    }
}

/// Distinguish standalone `Esc` from multi-byte terminal escape sequences (arrow keys,
/// PageUp/Down, focus events). Returns `true` for standalone `Esc` (should quit),
/// `false` after draining buffered escape sequence bytes so they don't leak to the shell.
fn handle_escape_byte(stdin_fd: RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd: stdin_fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: Valid single `pollfd`.
    let rc = unsafe { libc::poll(&mut pfd, 1, 30) };
    if rc <= 0 || (pfd.revents & libc::POLLIN) == 0 {
        return true; // Standalone Esc key
    }
    // Drain immediately buffered follow-up sequence bytes (up to 32 bytes)
    let mut discard = [0u8; 1];
    for _ in 0..32 {
        let mut dpfd = libc::pollfd {
            fd: stdin_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let drc = unsafe { libc::poll(&mut dpfd, 1, 0) };
        if drc <= 0 || (dpfd.revents & libc::POLLIN) == 0 {
            break;
        }
        let n = unsafe { libc::read(stdin_fd, discard.as_mut_ptr().cast::<libc::c_void>(), 1) };
        if n <= 0 {
            break;
        }
    }
    false
}

pub fn is_tty_fd(fd: RawFd) -> bool {
    // SAFETY: `isatty` is safe for any file descriptor.
    unsafe { libc::isatty(fd) == 1 }
}

pub struct InteractiveConfig<'a> {
    pub data_dir: &'a Path,
    pub initial_metric: &'a str,
    pub weeks: usize,
    pub by_model: bool,
    pub exact_models: bool,
    pub exclude_subagents: bool,
    pub project: &'a str,
    pub days: Option<i64>,
    pub width: Option<usize>,
}

/// Run the single-key interactive TUI loop on stdin/stdout TTYs.
pub fn run_interactive(cfg: &InteractiveConfig<'_>) -> i32 {
    let stdin_fd: RawFd = libc::STDIN_FILENO;
    let sig_guard = SignalGuard::install();
    let _tty_guard = match TermiosGuard::enter_cbreak(stdin_fd) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("agy-stats: failed to enter cbreak terminal mode: {e}");
            return 1;
        }
    };

    let mut metric_idx = METRICS
        .iter()
        .position(|&m| m == cfg.initial_metric)
        .unwrap_or(0);
    let mut by_model = cfg.by_model;
    let mut exact_models = cfg.exact_models;
    let mut exclude_subagents = cfg.exclude_subagents;

    let mut stdout = io::stdout();

    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        let metric = METRICS[metric_idx];
        let stats = collect_usage(
            cfg.data_dir,
            exclude_subagents,
            cfg.project,
            exact_models,
            cfg.days,
        );
        let quota = load_quota_snapshot(cfg.data_dir);
        let out = render_report(
            &stats,
            &RenderOptions {
                metric,
                weeks: cfg.weeks,
                by_model,
                exact_models,
                exclude_subagents,
                quota_snapshot: quota.as_ref(),
                interactive_hint: true,
                width: cfg.width,
                today_override: None,
            },
        );
        if writeln!(stdout, "\x1b[2J\x1b[H{out}").is_err() || stdout.flush().is_err() {
            break;
        }
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }

        let mut pfds = [
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sig_guard.wake_read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if sig_guard.wake_read_fd >= 0 { 2 } else { 1 };
        // SAFETY: `pfds` contains `nfds` valid `pollfd` structs.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, 60_000) };
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if rc == 0 {
            continue;
        }
        if nfds == 2 && (pfds[1].revents & libc::POLLIN) != 0 {
            sig_guard.drain_wake_pipe();
            if STOP_REQUESTED.load(Ordering::SeqCst) {
                break;
            }
            // SIGWINCH resize or wake event -> redraw immediately
            if (pfds[0].revents & libc::POLLIN) == 0 {
                continue;
            }
        }
        if (pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
            && (pfds[0].revents & libc::POLLIN) == 0
        {
            break;
        }

        let mut byte = [0u8; 1];
        // SAFETY: Reading 1 byte from valid `stdin_fd` into valid stack buffer.
        let n = unsafe { libc::read(stdin_fd, byte.as_mut_ptr().cast::<libc::c_void>(), 1) };
        if n < 0 {
            let kind = io::Error::last_os_error().kind();
            if matches!(kind, io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                continue;
            }
            break;
        }
        if n == 0 {
            break;
        }
        match byte[0] {
            b'q' | b'Q' | 0x03 => break,
            0x1b => {
                if handle_escape_byte(stdin_fd) {
                    break;
                }
            }
            b'm' | b'M' => metric_idx = (metric_idx + 1) % METRICS.len(),
            b'b' | b'B' => by_model = !by_model,
            b'e' | b'E' => exact_models = !exact_models,
            b's' | b'S' => exclude_subagents = !exclude_subagents,
            b'r' | b'R' => {}
            _ => {}
        }
    }

    0
}
