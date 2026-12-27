use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::e2b::acquire_dir_lock_with_budget;
#[cfg(unix)]
use crate::e2b_parse::current_euid;
use crate::http_curl::SystemClock;
use crate::model::ProbeErrorCode;

const E2B_DIAG_FILENAME: &str = "e2b-diag.jsonl";
const E2B_DIAG_MAX_BYTES: usize = 65_536;
const E2B_DIAG_TRIM_TARGET_BYTES: usize = 49_152;
const E2B_DIAG_LOCK_WAIT: Duration = Duration::from_millis(500);
const E2B_DIAG_READ_CAP: u64 = 256 * 1024;
static DIAG_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum E2bDiagStage {
    TokenRefresh,
    FetchMe,
    FetchCredit,
    FetchUsage,
    FetchInvoices,
    FetchSandboxes,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum E2bDiagOutcome {
    Failed,
    #[serde(rename = "recovered_401")]
    Recovered401,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum E2bTrigger {
    Poll,
    Signal,
    Manual,
}

impl E2bTrigger {
    pub(crate) const fn from_flags(force_refresh: bool, e2b_bypass_ttl: bool) -> Self {
        if force_refresh {
            Self::Manual
        } else if e2b_bypass_ttl {
            Self::Signal
        } else {
            Self::Poll
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct E2bDiagRecord {
    pub ts_ms: i64,
    pub stage: E2bDiagStage,
    pub outcome: E2bDiagOutcome,
    pub code: ProbeErrorCode,
    pub elapsed_ms: u64,
    pub display_asleep: bool,
    pub trigger: E2bTrigger,
}

fn ensure_safe_runtime_dir(dir: &Path) -> Result<(), ()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(());
            }
            #[cfg(unix)]
            if meta.uid() != current_euid() {
                return Err(());
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(dir).map_err(|_| ())?;
            let meta = fs::symlink_metadata(dir).map_err(|_| ())?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(());
            }
            #[cfg(unix)]
            if meta.uid() != current_euid() {
                return Err(());
            }
            Ok(())
        }
        Err(_) => Err(()),
    }
}

fn read_existing_diag_safe(path: &Path) -> Result<Vec<u8>, ()> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    let meta = file.metadata().map_err(|_| ())?;
    if !meta.is_file() {
        return Err(());
    }
    #[cfg(unix)]
    if meta.uid() != current_euid() {
        return Err(());
    }
    let mut buf = Vec::new();
    file.take(E2B_DIAG_READ_CAP)
        .read_to_end(&mut buf)
        .map_err(|_| ())?;
    Ok(buf)
}

fn trim_to_complete_lines(buf: &[u8], max_bytes: usize, target_bytes: usize) -> &[u8] {
    if buf.len() <= max_bytes {
        return buf;
    }
    let min_drop = buf.len().saturating_sub(target_bytes);
    if let Some(rel_nl) = buf[min_drop..].iter().position(|&b| b == b'\n') {
        let start = min_drop + rel_nl + 1;
        if start < buf.len() {
            return &buf[start..];
        }
    }
    // Fallback if a single trailing line exceeds target_bytes: keep the last complete line.
    if buf.len() >= 2
        && let Some(prev_nl) = buf[..buf.len() - 1].iter().rposition(|&b| b == b'\n')
    {
        return &buf[prev_nl + 1..];
    }
    buf
}

fn write_diag_atomic(dir: &Path, diag_path: &Path, bytes: &[u8]) -> Result<(), ()> {
    // Re-verify existing destination is absent or a regular file owned by us before renaming.
    match fs::symlink_metadata(diag_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(());
            }
            #[cfg(unix)]
            if meta.uid() != current_euid() {
                return Err(());
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(()),
    }

    let pid = std::process::id();
    let seq = DIAG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp_path = dir.join(format!(".e2b-diag.{pid}.{seq}.{nanos}.tmp"));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);

    let mut file = opts.open(&tmp_path).map_err(|_| ())?;
    let write_res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Err(());
    }
    if fs::rename(&tmp_path, diag_path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Err(());
    }
    Ok(())
}

/// Append a redacted, fixed-enum diagnostic entry to `<runtime_dir>/e2b-diag.jsonl`.
/// All I/O or permission errors are swallowed so diagnostics never alter probe behavior.
pub(crate) fn append_e2b_diag(runtime_dir: &Path, record: &E2bDiagRecord) {
    let Ok(()) = ensure_safe_runtime_dir(runtime_dir) else {
        return;
    };
    let diag_path = runtime_dir.join(E2B_DIAG_FILENAME);
    let wall_clock = SystemClock;
    let Ok(_lock) = acquire_dir_lock_with_budget(&diag_path, E2B_DIAG_LOCK_WAIT, &wall_clock)
    else {
        return;
    };
    let Ok(mut buf) = read_existing_diag_safe(&diag_path) else {
        return;
    };
    let Ok(mut line) = serde_json::to_vec(record) else {
        return;
    };
    line.push(b'\n');
    if !buf.is_empty() && !buf.ends_with(b"\n") {
        buf.push(b'\n');
    }
    buf.extend_from_slice(&line);
    let final_slice = trim_to_complete_lines(&buf, E2B_DIAG_MAX_BYTES, E2B_DIAG_TRIM_TARGET_BYTES);
    let _ = write_diag_atomic(runtime_dir, &diag_path, final_slice);
}
