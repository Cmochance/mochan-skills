//! Bounded streaming pipe readers, timed stdin writers, and deadline-clamped timeout helpers.
//! Zero `unsafe` code; prevents deadlocks when orphan descendants inherit stdout/stderr pipes.

use std::io::{Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::orca_exec::WebDriverError;

pub const DEFAULT_PIPE_GRACE: Duration = Duration::from_millis(250);

type PipeBufState = Arc<(Mutex<(Vec<u8>, bool)>, Condvar)>;

pub struct BoundedPipeReader {
    state: PipeBufState,
}

pub struct BoundedStdinWriter {
    state: Arc<(Mutex<bool>, Condvar)>,
}

/// Spawn a background reader that streams chunks into a shared buffer capped at `max_bytes`.
pub fn spawn_bounded_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    max_bytes: u64,
) -> Option<BoundedPipeReader> {
    let mut reader = pipe?;
    let state = Arc::new((Mutex::new((Vec::new(), false)), Condvar::new()));
    let state_bg = Arc::clone(&state);
    let cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let (lock, _) = &*state_bg;
                    if let Ok(mut guard) = lock.lock()
                        && guard.0.len() < cap
                    {
                        let avail = cap - guard.0.len();
                        let take = n.min(avail);
                        guard.0.extend_from_slice(&chunk[..take]);
                    }
                }
            }
        }
        let (lock, cvar) = &*state_bg;
        if let Ok(mut guard) = lock.lock() {
            guard.1 = true;
            cvar.notify_all();
        }
    });
    Some(BoundedPipeReader { state })
}

/// Spawn a background stdin writer that drops the pipe once all bytes are written.
pub fn spawn_bounded_stdin<W: Write + Send + 'static>(
    pipe: Option<W>,
    bytes: Option<&[u8]>,
) -> Option<BoundedStdinWriter> {
    let mut sin = pipe?;
    let owned = bytes?.to_vec();
    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let state_bg = Arc::clone(&state);
    thread::spawn(move || {
        let _ = sin.write_all(&owned);
        drop(sin);
        let (lock, cvar) = &*state_bg;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_all();
        }
    });
    Some(BoundedStdinWriter { state })
}

impl BoundedPipeReader {
    fn collect_until(self, grace_deadline: Instant) -> Vec<u8> {
        let (lock, cvar) = &*self.state;
        let Ok(mut guard) = lock.lock() else {
            return Vec::new();
        };
        while !guard.1 {
            let rem = grace_deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            match cvar.wait_timeout(guard, rem) {
                Ok((g, res)) => {
                    guard = g;
                    if res.timed_out() {
                        break;
                    }
                }
                Err(_) => return Vec::new(),
            }
        }
        guard.0.clone()
    }
}

impl BoundedStdinWriter {
    fn wait_until(self, grace_deadline: Instant) {
        let (lock, cvar) = &*self.state;
        let Ok(mut done) = lock.lock() else {
            return;
        };
        while !*done {
            let rem = grace_deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            match cvar.wait_timeout(done, rem) {
                Ok((g, res)) => {
                    done = g;
                    if res.timed_out() {
                        break;
                    }
                }
                Err(_) => return,
            }
        }
    }
}

/// Collect stdout/stderr bytes (and finish stdin) within a single shared grace window.
/// Even if orphan child processes keep stdout/stderr pipes open forever, returns promptly
/// with all bytes already flushed by the exited child.
pub fn collect_pipes_with_shared_grace(
    stdout: Option<BoundedPipeReader>,
    stderr: Option<BoundedPipeReader>,
    stdin_done: Option<BoundedStdinWriter>,
    grace: Duration,
) -> (Vec<u8>, Vec<u8>) {
    let grace_deadline = Instant::now() + grace;
    if let Some(s) = stdin_done {
        s.wait_until(grace_deadline);
    }
    let out = stdout
        .map(|r| r.collect_until(grace_deadline))
        .unwrap_or_default();
    let err = stderr
        .map(|r| r.collect_until(grace_deadline))
        .unwrap_or_default();
    (out, err)
}

/// Clamp a per-call timeout to an optional shared deadline, failing immediately if expired.
pub fn clamp_timeout_to_deadline(
    per_call: Duration,
    deadline: Option<Instant>,
    timeout_code: &'static str,
    stage: &str,
) -> Result<Duration, WebDriverError> {
    let Some(dl) = deadline else {
        return Ok(per_call);
    };
    let rem = dl.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(WebDriverError::new(
            timeout_code,
            format!("deadline exceeded before {stage}"),
        ));
    }
    Ok(per_call.min(rem))
}

/// Clamp a sleep duration to an optional deadline; returns `None` when already expired.
pub fn clamp_sleep_to_deadline(step: Duration, deadline: Option<Instant>) -> Option<Duration> {
    let Some(dl) = deadline else {
        return Some(step);
    };
    let rem = dl.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        None
    } else {
        Some(step.min(rem))
    }
}
