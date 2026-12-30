use std::ffi::CString;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::error::SearchError;
use crate::isolation::{atomic_write_private, ensure_private_dir};

const MAX_STATE_FILE_BYTES: u64 = 1_048_576;

const CIRCUIT_BREAKER_SAFE_CODES: &[&str] = &[
    "not_found",
    "invalid_input",
    "tier3_empty",
    "tier3_no_article",
];

fn circuit_breaker_msg_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:\bHTTP\s+(?:401|403|429)\b|(?:code|error|status)\s*[:=#]?\s*(?:88|226|326|429)\b|\b(?:rate[- ]limit(?:ed)?|temporarily locked|account.*locked)\b)",
        )
        .expect("valid circuit breaker regex")
    })
}

pub(crate) fn system_now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Advisory file lock (blocking/non-blocking exclusive or non-blocking shared) compatible with `x-post-reader/scripts/tiers.py`.
pub struct StateFileLock {
    fd: libc::c_int,
}

fn open_lock_fd(lock_path: &Path) -> Result<libc::c_int, SearchError> {
    let parent = lock_path.parent().ok_or_else(|| {
        SearchError::StateCorrupt(format!("Lock path has no parent: {}", lock_path.display()))
    })?;
    ensure_private_dir(parent)
        .map_err(|e| SearchError::StateCorrupt(format!("Failed preparing state directory: {e}")))?;

    let c_path = CString::new(lock_path.as_os_str().as_bytes())
        .map_err(|_| SearchError::StateCorrupt("Invalid NUL byte in lock path".to_string()))?;

    // SAFETY: `c_path` is NUL-terminated and flags/mode are valid POSIX constants.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(SearchError::StateCorrupt(format!(
            "Failed to open lock file {}: {err}",
            lock_path.display()
        )));
    }

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a valid open descriptor and `st` is valid writable memory.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(SearchError::StateCorrupt(format!(
            "Failed to fstat lock file {}: {err}",
            lock_path.display()
        )));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        unsafe { libc::close(fd) };
        return Err(SearchError::StateCorrupt(format!(
            "Lock path is not a regular file: {}",
            lock_path.display()
        )));
    }

    // Tighten permissions on pre-existing lock file to 0o600.
    // SAFETY: `fd` is a valid regular file descriptor.
    if unsafe { libc::fchmod(fd, 0o600) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(SearchError::StateCorrupt(format!(
            "Failed to fchmod 0600 lock file {}: {err}",
            lock_path.display()
        )));
    }
    Ok(fd)
}

impl StateFileLock {
    pub fn acquire(lock_path: &Path) -> Result<Self, SearchError> {
        let fd = open_lock_fd(lock_path)?;
        loop {
            // SAFETY: `fd` is open and `LOCK_EX` is a valid flock operation.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { fd });
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            unsafe { libc::close(fd) };
            return Err(SearchError::StateCorrupt(format!(
                "Failed to flock {}: {err}",
                lock_path.display()
            )));
        }
    }

    fn try_flock(lock_path: &Path, op: libc::c_int) -> Result<Option<Self>, SearchError> {
        let fd = open_lock_fd(lock_path)?;
        loop {
            // SAFETY: `fd` is open and `op` is a valid non-blocking flock operation.
            let rc = unsafe { libc::flock(fd, op) };
            if rc == 0 {
                return Ok(Some(Self { fd }));
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            unsafe { libc::close(fd) };
            if err.kind() == std::io::ErrorKind::WouldBlock
                || err.raw_os_error() == Some(libc::EWOULDBLOCK)
            {
                return Ok(None);
            }
            return Err(SearchError::StateCorrupt(format!(
                "Failed to flock {}: {err}",
                lock_path.display()
            )));
        }
    }

    pub fn try_acquire(lock_path: &Path) -> Result<Option<Self>, SearchError> {
        Self::try_flock(lock_path, libc::LOCK_EX | libc::LOCK_NB)
    }

    pub fn try_acquire_shared(lock_path: &Path) -> Result<Option<Self>, SearchError> {
        Self::try_flock(lock_path, libc::LOCK_SH | libc::LOCK_NB)
    }
}

impl AsRawFd for StateFileLock {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

impl Drop for StateFileLock {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is exclusively owned by this guard until dropped.
        unsafe {
            libc::flock(self.fd, libc::LOCK_UN);
            libc::close(self.fd);
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Tier3StateSnapshot {
    pub cooldown_until: f64,
    pub last_call_ts: f64,
    pub last_error: Option<String>,
}

fn parse_state_timestamp(
    state: &Map<String, Value>,
    key: &str,
    path: &Path,
) -> Result<f64, SearchError> {
    let Some(raw) = state.get(key) else {
        return Ok(0.0);
    };
    match raw {
        Value::Null => Ok(0.0),
        Value::Number(num) => {
            let Some(val) = num.as_f64() else {
                return Err(SearchError::StateCorrupt(format!(
                    "Invalid '{key}' in {}: value overflows f64",
                    path.display()
                )));
            };
            if !val.is_finite() || val < 0.0 {
                return Err(SearchError::StateCorrupt(format!(
                    "Invalid '{key}' in {}: must be a finite non-negative number",
                    path.display()
                )));
            }
            Ok(val)
        }
        _ => Err(SearchError::StateCorrupt(format!(
            "Invalid '{key}' in {}: expected number",
            path.display()
        ))),
    }
}

pub fn load_tier3_state_unlocked(state_dir: &Path) -> Result<Map<String, Value>, SearchError> {
    if let Ok(meta) = fs::symlink_metadata(state_dir)
        && meta.file_type().is_symlink()
    {
        return Err(SearchError::StateCorrupt(format!(
            "Refusing symlink state directory: {}",
            state_dir.display()
        )));
    }

    let path = state_dir.join("tier3_state.json");
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| SearchError::StateCorrupt("Invalid NUL byte in state path".to_string()))?;

    // SAFETY: `c_path` is NUL-terminated; O_NOFOLLOW catches symlinks (incl. dangling symlinks as ELOOP).
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(Map::new());
        }
        return Err(SearchError::StateCorrupt(format!(
            "Unreadable Tier 3 state file {}: {err}",
            path.display()
        )));
    }

    // SAFETY: `fd` is exclusively owned and wrapped in `File`.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(|e| {
        SearchError::StateCorrupt(format!(
            "Failed to stat Tier 3 state file {}: {e}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(SearchError::StateCorrupt(format!(
            "Tier 3 state path is not a regular file: {}",
            path.display()
        )));
    }
    if meta.len() > MAX_STATE_FILE_BYTES {
        return Err(SearchError::StateCorrupt(format!(
            "Tier 3 state file exceeds maximum size: {}",
            path.display()
        )));
    }

    let mut raw = String::new();
    file.read_to_string(&mut raw).map_err(|e| {
        SearchError::StateCorrupt(format!(
            "Unreadable Tier 3 state file {}: {e}",
            path.display()
        ))
    })?;

    let value: Value = serde_json::from_str(&raw).map_err(|e| {
        SearchError::StateCorrupt(format!(
            "Corrupt JSON in Tier 3 state file {}: {e}",
            path.display()
        ))
    })?;
    let Value::Object(map) = value else {
        return Err(SearchError::StateCorrupt(format!(
            "Invalid Tier 3 state file {}: root must be a JSON object",
            path.display()
        )));
    };

    let _ = parse_state_timestamp(&map, "cooldown_until", &path)?;
    let _ = parse_state_timestamp(&map, "last_call_ts", &path)?;
    Ok(map)
}

fn save_tier3_state_locked(
    state_dir: &Path,
    state: &Map<String, Value>,
) -> Result<(), SearchError> {
    let path = state_dir.join("tier3_state.json");
    let serialized = serde_json::to_string_pretty(&Value::Object(state.clone()))
        .map_err(|e| SearchError::StateCorrupt(format!("Failed serializing Tier 3 state: {e}")))?;
    atomic_write_private(&path, &serialized).map_err(|e| {
        SearchError::StateCorrupt(format!(
            "Failed to persist Tier 3 state {}: {e}",
            path.display()
        ))
    })
}

/// Pure read-only inspection of `tier3_state.json` (used by offline `doctor`; never creates files).
pub fn inspect_tier3_state_readonly(state_dir: &Path) -> Result<Tier3StateSnapshot, SearchError> {
    let path = state_dir.join("tier3_state.json");
    let map = load_tier3_state_unlocked(state_dir)?;
    let cooldown_until = parse_state_timestamp(&map, "cooldown_until", &path)?;
    let last_call_ts = parse_state_timestamp(&map, "last_call_ts", &path)?;
    let last_error = map
        .get("last_error")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    Ok(Tier3StateSnapshot {
        cooldown_until,
        last_call_ts,
        last_error,
    })
}

pub fn acquire_tier3_slot_gated<C, J, S, G>(
    state_dir: &Path,
    min_interval_secs: f64,
    now_fn: C,
    jitter_fn: J,
    sleep_fn: S,
    mut gate_fn: G,
) -> Result<(), SearchError>
where
    C: Fn() -> f64,
    J: Fn() -> f64,
    S: Fn(f64),
    G: FnMut() -> Result<(), SearchError>,
{
    let lock_path = state_dir.join("tier3_state.lock");
    let state_path = state_dir.join("tier3_state.json");

    let wait_s = {
        let _lock = StateFileLock::acquire(&lock_path)?;
        let mut state = load_tier3_state_unlocked(state_dir)?;
        gate_fn()?;
        let now = now_fn();
        let cooldown_until = parse_state_timestamp(&state, "cooldown_until", &state_path)?;
        if cooldown_until > now {
            let remaining = (cooldown_until - now).max(0.0) as u64;
            return Err(SearchError::CircuitBreakerOpen {
                remaining_secs: remaining,
            });
        }

        let last_call = parse_state_timestamp(&state, "last_call_ts", &state_path)?;
        let elapsed = now - last_call;
        let wait = if last_call > 0.0 && min_interval_secs > 0.0 && elapsed < min_interval_secs {
            (min_interval_secs - elapsed) + jitter_fn().max(0.0)
        } else {
            0.0
        };
        state.insert("last_call_ts".to_string(), serde_json::json!(now + wait));
        save_tier3_state_locked(state_dir, &state)?;
        wait
    };

    if wait_s > 0.0 {
        sleep_fn(wait_s);
        let _recheck_lock = StateFileLock::acquire(&lock_path)?;
        let post_state = load_tier3_state_unlocked(state_dir)?;
        gate_fn()?;
        let now2 = now_fn();
        let cooldown_until = parse_state_timestamp(&post_state, "cooldown_until", &state_path)?;
        if cooldown_until > now2 {
            let remaining = (cooldown_until - now2).max(0.0) as u64;
            return Err(SearchError::CircuitBreakerOpen {
                remaining_secs: remaining,
            });
        }
    }

    Ok(())
}

/// Acquire a rate-limited Tier 3 execution slot compatible with `x-post-reader/scripts/tiers.py`.
///
/// Re-acquires the lock after sleeping for a read-only recheck of `cooldown_until` without writing `last_call_ts` twice.
pub fn acquire_tier3_slot<C, J, S>(
    state_dir: &Path,
    min_interval_secs: f64,
    now_fn: C,
    jitter_fn: J,
    sleep_fn: S,
) -> Result<(), SearchError>
where
    C: Fn() -> f64,
    J: Fn() -> f64,
    S: Fn(f64),
{
    acquire_tier3_slot_gated(
        state_dir,
        min_interval_secs,
        now_fn,
        jitter_fn,
        sleep_fn,
        || Ok(()),
    )
}

#[must_use]
pub fn should_trip_circuit_breaker(err_code: &str, err_msg: &str) -> bool {
    if CIRCUIT_BREAKER_SAFE_CODES.contains(&err_code) {
        return false;
    }
    if err_code == "rate_limited" || err_code == "not_authenticated" {
        return true;
    }
    circuit_breaker_msg_re().is_match(err_msg)
}

pub(crate) fn persist_tier3_trip(
    state_dir: &Path,
    cooldown_secs: u64,
    safe_code: &str,
    redacted_msg: &str,
    now: f64,
) -> Result<(), SearchError> {
    let lock_path = state_dir.join("tier3_state.lock");
    let state_path = state_dir.join("tier3_state.json");
    let _lock = StateFileLock::acquire(&lock_path)?;

    let (mut fresh, was_corrupt) = match load_tier3_state_unlocked(state_dir) {
        Ok(map) => (map, false),
        Err(SearchError::StateCorrupt(_)) => (Map::new(), true),
        Err(other) => return Err(other),
    };

    if !was_corrupt || cooldown_secs > 0 {
        let prev = parse_state_timestamp(&fresh, "cooldown_until", &state_path).unwrap_or(0.0);
        let next_until = prev.max(now + cooldown_secs as f64);
        fresh.insert("cooldown_until".to_string(), serde_json::json!(next_until));
        fresh.insert(
            "last_error".to_string(),
            serde_json::json!(format!("{safe_code}: {redacted_msg}")),
        );
        save_tier3_state_locked(state_dir, &fresh)?;
    }

    Ok(())
}

/// Record a Tier 3 failure and trip the shared circuit breaker when warranted.
///
/// Fails closed with `SearchError::StateCorrupt` (exit code 3) if the circuit breaker state cannot be persisted.
pub fn record_tier3_failure(
    state_dir: &Path,
    cooldown_secs: u64,
    err_code: &str,
    redacted_msg: &str,
    now: f64,
) -> Result<bool, SearchError> {
    if !should_trip_circuit_breaker(err_code, redacted_msg) {
        return Ok(false);
    }

    persist_tier3_trip(state_dir, cooldown_secs, err_code, redacted_msg, now)?;
    Ok(true)
}
