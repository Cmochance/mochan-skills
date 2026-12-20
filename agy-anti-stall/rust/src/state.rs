//! Synchronized atomic private state counter (`state.json`) and bounded audit log (`audit.jsonl`).

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(any(unix, test))]
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

use serde::{Deserialize, Serialize};

const MAX_STATE_ENTRIES: usize = 100;
const MAX_STATE_BYTES: u64 = 256 * 1024;
const MAX_AUDIT_BYTES: u64 = 2 * 1024 * 1024;
#[cfg(unix)]
const LOCK_WAIT_BUDGET: Duration = Duration::from_millis(500);
#[cfg(unix)]
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(5);
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default, Serialize, Deserialize)]
struct StateFile {
    version: u32,
    entries: Vec<CounterEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CounterEntry {
    key: String,
    count: usize,
    updated_ms: u64,
}

/// Outcome of an atomic locked continuation-budget check & increment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncrementOutcome {
    /// Budget allowed; counter atomically persisted to `new_count`.
    Incremented(usize),
    /// Existing count was already at or above `max_continues`.
    Capped(usize),
}

/// Privacy-safe structured audit event (never stores raw prompts or code content).
#[derive(Debug, Serialize)]
pub struct AuditRecord<'a> {
    /// Event timestamp in epoch milliseconds.
    pub ts_ms: u64,
    /// Conversation identifier (capped).
    pub cid: &'a str,
    /// Hook `terminationReason` (capped).
    pub termination_reason: &'a str,
    /// Whether `fullyIdle` was true.
    pub fully_idle: bool,
    /// Hook `executionNum`.
    pub execution_num: usize,
    /// Hook `continuationActive`.
    pub continuation_active: bool,
    /// Emitted decision (`"allow"` or `"continue"`).
    pub decision: &'a str,
    /// Short machine-readable classification reason (capped).
    pub why: &'a str,
}

/// Current process effective UID on Unix.
#[cfg(unix)]
#[must_use]
pub fn current_uid() -> u32 {
    // SAFETY: `libc::geteuid` has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

/// Current UNIX timestamp in milliseconds.
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Read the current local continuation count for `turn_key` (best-effort pre-check;
/// authoritative cap enforcement happens under lock in [`try_increment_turn_continue`]).
#[must_use]
pub fn get_turn_continue_count(state_dir: &Path, turn_key: &str) -> usize {
    let state = read_state_file(&state_dir.join("state.json"));
    state
        .entries
        .iter()
        .find(|e| e.key == turn_key)
        .map_or(0, |e| e.count)
}

/// Atomically check `max_continues` and increment the local counter for `turn_key`
/// under an exclusive advisory file lock (`<state_dir>/.state.lock`).
///
/// # Errors
/// Returns an `io::Error` if `state_dir` fails security validation, the lock cannot be
/// acquired within the timeout, or persisting `state.json` fails. Callers must fail open
/// to `Allow` on error so an unwritable state directory never causes an unbounded loop.
pub fn try_increment_turn_continue(
    state_dir: &Path,
    turn_key: &str,
    max_continues: usize,
) -> io::Result<IncrementOutcome> {
    ensure_private_dir(state_dir)?;
    with_file_lock(&state_dir.join(".state.lock"), || {
        let path = state_dir.join("state.json");
        let mut state = read_state_file(&path);
        state.version = 1;
        let ts = now_ms();

        if let Some(existing) = state.entries.iter_mut().find(|e| e.key == turn_key) {
            if existing.count >= max_continues {
                return Ok(IncrementOutcome::Capped(existing.count));
            }
            existing.count = existing.count.saturating_add(1);
            existing.updated_ms = ts;
            let new_count = existing.count;
            persist_state_file(&path, &mut state)?;
            return Ok(IncrementOutcome::Incremented(new_count));
        }

        if max_continues == 0 {
            return Ok(IncrementOutcome::Capped(0));
        }

        state.entries.push(CounterEntry {
            key: turn_key.to_string(),
            count: 1,
            updated_ms: ts,
        });
        persist_state_file(&path, &mut state)?;
        Ok(IncrementOutcome::Incremented(1))
    })
}

fn persist_state_file(path: &Path, state: &mut StateFile) -> io::Result<()> {
    if state.entries.len() > MAX_STATE_ENTRIES {
        state.entries.sort_by_key(|e| e.updated_ms);
        let drop_n = state.entries.len() - MAX_STATE_ENTRIES;
        state.entries.drain(0..drop_n);
    }

    let serialized = serde_json::to_vec(state)
        .map_err(|e| io::Error::other(format!("serialize state.json failed: {e}")))?;
    if serialized.len() as u64 > MAX_STATE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "state.json payload ({} bytes) exceeds {} byte cap",
                serialized.len(),
                MAX_STATE_BYTES
            ),
        ));
    }
    write_file_atomic_private(path, &serialized)
}

/// Append a single JSONL audit record to `<state_dir>/audit.jsonl` with locked 2 MiB rotation
/// and symlink/FIFO hardening. Best-effort: failures are logged to `stderr` and ignored.
pub fn append_audit_record(state_dir: &Path, record: &AuditRecord<'_>) {
    if let Err(err) = append_audit_record_inner(state_dir, record) {
        eprintln!(
            "Warning: anti-stall-guard audit write skipped ({}): {err}",
            state_dir.display()
        );
    }
}

fn append_audit_record_inner(state_dir: &Path, record: &AuditRecord<'_>) -> io::Result<()> {
    ensure_private_dir(state_dir)?;
    let mut line = serde_json::to_vec(record)
        .map_err(|e| io::Error::other(format!("serialize audit record failed: {e}")))?;
    line.push(b'\n');

    with_file_lock(&state_dir.join(".audit.lock"), || {
        let path = state_dir.join("audit.jsonl");

        if let Ok(meta) = fs::symlink_metadata(&path) {
            if !meta.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refusing to write audit log to non-regular file or symlink",
                ));
            }
            #[cfg(unix)]
            if meta.uid() != current_uid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refusing to write audit log owned by another user",
                ));
            }
            if meta.len() >= MAX_AUDIT_BYTES {
                let backup = state_dir.join("audit.jsonl.1");
                if let Ok(bmeta) = fs::symlink_metadata(&backup)
                    && !bmeta.file_type().is_file()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "refusing to rotate audit log over non-regular backup path",
                    ));
                }
                let _ = fs::rename(&path, &backup);
            }
        }

        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);

        let mut file = opts.open(&path)?;
        let fmeta = file.metadata()?;
        if !fmeta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "audit.jsonl fd is not a regular file",
            ));
        }
        #[cfg(unix)]
        {
            if fmeta.uid() != current_uid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "audit.jsonl fd owned by another user",
                ));
            }
            if (fmeta.permissions().mode() & 0o077) != 0 {
                let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            }
        }
        file.write_all(&line)
    })
}

fn read_state_file(path: &Path) -> StateFile {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);

    let file = match opts.open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return StateFile::default(),
        Err(err) => {
            eprintln!(
                "Warning: anti-stall-guard could not open {}: {err}",
                path.display()
            );
            return StateFile::default();
        }
    };

    let Ok(meta) = file.metadata() else {
        return StateFile::default();
    };
    if !meta.file_type().is_file() {
        eprintln!(
            "Warning: anti-stall-guard ignored non-regular state file {}",
            path.display()
        );
        return StateFile::default();
    }
    #[cfg(unix)]
    if meta.uid() != current_uid() {
        eprintln!(
            "Warning: anti-stall-guard ignored foreign-owned state file {}",
            path.display()
        );
        return StateFile::default();
    }

    let mut raw = Vec::new();
    if let Err(err) = file.take(MAX_STATE_BYTES + 1).read_to_end(&mut raw) {
        eprintln!(
            "Warning: anti-stall-guard could not read {}: {err}",
            path.display()
        );
        return StateFile::default();
    }
    if raw.len() as u64 > MAX_STATE_BYTES {
        eprintln!(
            "Warning: anti-stall-guard reset oversized state file {} (> {} bytes)",
            path.display(),
            MAX_STATE_BYTES
        );
        return StateFile::default();
    }

    match serde_json::from_slice(&raw) {
        Ok(state) => state,
        Err(err) => {
            eprintln!(
                "Warning: anti-stall-guard reset malformed state file {}: {err}",
                path.display()
            );
            StateFile::default()
        }
    }
}

/// Create (if needed) and validate a private `0700`, self-owned, non-symlink state directory.
///
/// # Errors
/// Returns an `io::Error` if creation fails, the path is a symlink/non-directory,
/// owned by another UID, or cannot be tightened to `0700`.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    if let Err(err) = builder.create(dir)
        && err.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(err);
    }

    let trimmed_str = dir.to_string_lossy();
    let check_path: PathBuf = if trimmed_str.len() > 1 && trimmed_str.ends_with('/') {
        PathBuf::from(trimmed_str.trim_end_matches('/'))
    } else {
        dir.to_path_buf()
    };
    let meta = fs::symlink_metadata(&check_path)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "state_dir is not a real directory (symlink or file rejected): {}",
                dir.display()
            ),
        ));
    }
    #[cfg(unix)]
    {
        if meta.uid() != current_uid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("state_dir owned by another user: {}", dir.display()),
            ));
        }
        if (meta.permissions().mode() & 0o077) != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

fn write_file_atomic_private(dst: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dst) {
        if !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to overwrite non-regular file or symlink: {}",
                    dst.display()
                ),
            ));
        }
        #[cfg(unix)]
        if meta.uid() != current_uid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to overwrite foreign-owned file: {}",
                    dst.display()
                ),
            ));
        }
    }

    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());

    let mut opened: Option<(File, PathBuf)> = None;
    for attempt in 0..16u64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".state.{pid}.{nanos:x}.{seq}.{attempt}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);

        match opts.open(&tmp_path) {
            Ok(file) => {
                opened = Some((file, tmp_path));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    let Some((mut file, tmp_path)) = opened else {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("failed to allocate temp file next to {}", dst.display()),
        ));
    };

    let write_res = (|| -> io::Result<()> {
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, dst) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(unix)]
struct FlockGuard(File);

#[cfg(unix)]
impl Drop for FlockGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an open file descriptor owned by this guard.
        unsafe {
            let _ = libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(unix)]
fn with_file_lock<T, F>(lock_path: &Path, action: F) -> io::Result<T>
where
    F: FnOnce() -> io::Result<T>,
{
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(lock_path)?;

    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.uid() != current_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("invalid lock file: {}", lock_path.display()),
        ));
    }

    let deadline = Instant::now() + LOCK_WAIT_BUDGET;
    loop {
        // SAFETY: `file` is a valid open file descriptor; `LOCK_EX | LOCK_NB` is non-blocking.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            let _guard = FlockGuard(file);
            return action();
        }
        let err = io::Error::last_os_error();
        let errno = err.raw_os_error();
        if errno == Some(libc::EINTR) {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out waiting for lock {}", lock_path.display()),
                ));
            }
            continue;
        }
        if errno == Some(libc::EWOULDBLOCK) || errno == Some(libc::EAGAIN) {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out waiting for lock {}", lock_path.display()),
                ));
            }
            thread::sleep(LOCK_POLL_INTERVAL);
            continue;
        }
        return Err(err);
    }
}

#[cfg(not(unix))]
fn with_file_lock<T, F>(_lock_path: &Path, action: F) -> io::Result<T>
where
    F: FnOnce() -> io::Result<T>,
{
    action()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "agy-anti-stall-state-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn counter_persists_caps_and_prunes_oldest() {
        let dir = unique_tmp_dir("prune");
        assert_eq!(get_turn_continue_count(&dir, "cid:1"), 0);
        assert_eq!(
            try_increment_turn_continue(&dir, "cid:1", 2).expect("inc 1"),
            IncrementOutcome::Incremented(1)
        );
        assert_eq!(
            try_increment_turn_continue(&dir, "cid:1", 2).expect("inc 2"),
            IncrementOutcome::Incremented(2)
        );
        assert_eq!(
            try_increment_turn_continue(&dir, "cid:1", 2).expect("cap 3"),
            IncrementOutcome::Capped(2)
        );

        for i in 0..110 {
            let _ = try_increment_turn_continue(&dir, &format!("bulk:{i}"), 2).expect("bulk");
        }
        let state = read_state_file(&dir.join("state.json"));
        assert!(state.entries.len() <= MAX_STATE_ENTRIES);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_increments_never_lose_updates_or_exceed_cap() {
        let dir = unique_tmp_dir("concurrent");
        let n = 8usize;
        let barrier = Arc::new(Barrier::new(n));
        let mut handles = Vec::new();
        for i in 0..n {
            let b = Arc::clone(&barrier);
            let d = dir.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                let distinct =
                    try_increment_turn_continue(&d, &format!("sess-{i}:u0"), 2).expect("distinct");
                let shared = try_increment_turn_continue(&d, "shared:u0", 2).expect("shared");
                (distinct, shared)
            }));
        }

        let mut shared_incremented = 0usize;
        for h in handles {
            let (distinct, shared) = h.join().expect("join");
            assert_eq!(distinct, IncrementOutcome::Incremented(1));
            if matches!(shared, IncrementOutcome::Incremented(_)) {
                shared_incremented += 1;
            }
        }
        assert_eq!(shared_incremented, 2);
        assert_eq!(get_turn_continue_count(&dir, "shared:u0"), 2);
        for i in 0..n {
            assert_eq!(get_turn_continue_count(&dir, &format!("sess-{i}:u0")), 1);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_log_writes_jsonl_and_rotates_safely_under_concurrency() {
        let dir = unique_tmp_dir("audit-rot");
        let audit_path = dir.join("audit.jsonl");
        // Pre-fill right at rotation threshold
        let big = format!("{}\n", "x".repeat(MAX_AUDIT_BYTES as usize));
        fs::write(&audit_path, big).expect("seed audit");

        let n = 8usize;
        let barrier = Arc::new(Barrier::new(n));
        let mut handles = Vec::new();
        for i in 0..n {
            let b = Arc::clone(&barrier);
            let d = dir.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                append_audit_record(
                    &d,
                    &AuditRecord {
                        ts_ms: now_ms(),
                        cid: &format!("conv-{i}"),
                        termination_reason: "NO_TOOL_CALL",
                        fully_idle: true,
                        execution_num: 0,
                        continuation_active: false,
                        decision: "continue",
                        why: "progress_narration_stall",
                    },
                );
            }));
        }
        for h in handles {
            h.join().expect("join");
        }

        let backup_len = fs::metadata(dir.join("audit.jsonl.1"))
            .expect("rotated backup exists")
            .len();
        assert!(
            backup_len >= MAX_AUDIT_BYTES,
            "rotated backup should not be clobbered, len={backup_len}"
        );
        let cur_lines = fs::read_to_string(&audit_path)
            .expect("current audit")
            .lines()
            .count();
        assert_eq!(cur_lines, n);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_state_dir_and_audit_target() {
        use std::os::unix::fs::symlink;

        let dir = unique_tmp_dir("symlink");
        let real_dir = dir.join("real");
        fs::create_dir_all(&real_dir).expect("mkdir real");
        let link_dir = dir.join("link_dir");
        symlink(&real_dir, &link_dir).expect("symlink dir");
        assert!(ensure_private_dir(&link_dir).is_err());

        let victim = dir.join("victim.txt");
        fs::write(&victim, "untouched").expect("write victim");
        let audit_link = real_dir.join("audit.jsonl");
        symlink(&victim, &audit_link).expect("symlink audit");

        append_audit_record(
            &real_dir,
            &AuditRecord {
                ts_ms: now_ms(),
                cid: "c",
                termination_reason: "NO_TOOL_CALL",
                fully_idle: true,
                execution_num: 0,
                continuation_active: false,
                decision: "allow",
                why: "test",
            },
        );
        assert_eq!(fs::read_to_string(&victim).expect("victim"), "untouched");
        let _ = fs::remove_dir_all(&dir);
    }
}
