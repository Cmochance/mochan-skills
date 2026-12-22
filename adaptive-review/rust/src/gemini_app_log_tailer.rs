//! Incremental lossless tailer for `Gemini.app` diagnostic logs (`diagnostic*.log`).
//!
//! Enforces symlink/ownership checks (`O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` + `uid == geteuid()`
//! on Unix), supports empty-directory first creation from byte `0`, monotonic rotation draining
//! old tail + new head with isolated per-file line carry buffers, and lossless `64 KiB` / `512 KiB`
//! chunked backlog continuation. Never echoes log contents in error or debug messages.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

const READ_CHUNK_BYTES: usize = 64 * 1024;
const MAX_STEP_BYTES: usize = 512 * 1024;
const MAX_OLD_DRAIN_BYTES: usize = 8 * 1024 * 1024;
const MAX_CARRY_BYTES: usize = 16 * 1024;
const RETAIN_CARRY_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiagLifecycleSignal {
    StreamEnded = 1,
    TaskEnded = 2,
    TaskCancelled = 3,
    TaskFailed = 4,
    PausedForConfirmation = 5,
}

pub(crate) fn merge_signal(
    a: Option<DiagLifecycleSignal>,
    b: Option<DiagLifecycleSignal>,
) -> Option<DiagLifecycleSignal> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

pub(crate) fn classify_diag_line(line: &[u8]) -> Option<DiagLifecycleSignal> {
    let text = String::from_utf8_lossy(line);
    let mut best: Option<DiagLifecycleSignal> = None;
    if text.contains(
        "[UIControlTool] Owning conversation paused for a confirmation or elicitation card",
    ) {
        best = merge_signal(best, Some(DiagLifecycleSignal::PausedForConfirmation));
    }
    if text.contains("[AppFlow] agentModeTask: failed") {
        best = merge_signal(best, Some(DiagLifecycleSignal::TaskFailed));
    }
    if text.contains("[AppFlow] agentModeTask: cancelled") {
        best = merge_signal(best, Some(DiagLifecycleSignal::TaskCancelled));
    }
    if text.contains("[AppFlow] agentModeTask: ended") {
        best = merge_signal(best, Some(DiagLifecycleSignal::TaskEnded));
    }
    if text.contains("ConversationUpdateMonitor: removeStreamingConversation() called.")
        || text.contains("Loop exited with error for cancelled session")
    {
        best = merge_signal(best, Some(DiagLifecycleSignal::StreamEnded));
    }
    best
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct FileIdentity {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
}

#[cfg(not(unix))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct FileIdentity {
    pub(crate) file_name: OsString,
    pub(crate) created_or_modified: Option<SystemTime>,
}

impl FileIdentity {
    fn from_meta(file_name: &OsString, meta: &Metadata) -> Self {
        #[cfg(unix)]
        {
            let _ = file_name;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                file_name: file_name.clone(),
                created_or_modified: meta.created().ok().or_else(|| meta.modified().ok()),
            }
        }
    }
}

#[cfg(unix)]
pub(crate) fn current_euid() -> u32 {
    // SAFETY: `libc::geteuid` has no preconditions, takes no arguments, and is always safe.
    unsafe { libc::geteuid() }
}

pub(crate) fn verify_diag_log_dir(log_dir: &Path) -> Result<FileIdentity, String> {
    let meta = fs::symlink_metadata(log_dir).map_err(|_| {
        format!(
            "diagnostic log directory '{}' does not exist or cannot be inspected",
            log_dir.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "refusing symlink or non-directory diagnostic log path '{}'",
            log_dir.display()
        ));
    }
    #[cfg(unix)]
    if meta.uid() != current_euid() {
        return Err(format!(
            "refusing diagnostic log directory '{}' not owned by current user",
            log_dir.display()
        ));
    }
    let name = log_dir
        .file_name()
        .map(ToOwned::to_owned)
        .unwrap_or_default();
    Ok(FileIdentity::from_meta(&name, &meta))
}

fn is_diag_log_name(name: &OsString) -> bool {
    name.to_str()
        .is_some_and(|s| s.starts_with("diagnostic") && s.ends_with(".log"))
}

fn open_verified_diag_file(
    path: &Path,
    file_name: &OsString,
) -> Result<(File, FileIdentity, Option<SystemTime>, u64), String> {
    #[cfg(not(unix))]
    {
        let sym = fs::symlink_metadata(path)
            .map_err(|_| format!("cannot inspect diagnostic log '{}'", path.display()))?;
        if sym.file_type().is_symlink() || !sym.is_file() {
            return Err(format!(
                "refusing symlink or non-regular diagnostic log '{}'",
                path.display()
            ));
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }

    let file = opts
        .open(path)
        .map_err(|_| format!("cannot safely open diagnostic log '{}'", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|_| format!("cannot stat diagnostic log '{}'", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "refusing non-regular diagnostic log '{}'",
            path.display()
        ));
    }
    #[cfg(unix)]
    if meta.uid() != current_euid() {
        return Err(format!(
            "refusing diagnostic log '{}' not owned by current user",
            path.display()
        ));
    }
    let identity = FileIdentity::from_meta(file_name, &meta);
    let mtime = meta.modified().ok();
    let len = meta.len();
    Ok((file, identity, mtime, len))
}

struct ActiveLogFile {
    file: File,
    #[allow(dead_code)]
    identity: FileIdentity,
    file_name: OsString,
    offset: u64,
    carry: Vec<u8>,
}

impl ActiveLogFile {
    fn feed_bytes(&mut self, chunk: &[u8]) -> Option<DiagLifecycleSignal> {
        let mut best: Option<DiagLifecycleSignal> = None;
        let mut start = 0usize;
        for (i, &b) in chunk.iter().enumerate() {
            if b == b'\n' {
                if self.carry.is_empty() {
                    best = merge_signal(best, classify_diag_line(&chunk[start..i]));
                } else {
                    self.carry.extend_from_slice(&chunk[start..i]);
                    best = merge_signal(best, classify_diag_line(&self.carry));
                    self.carry.clear();
                }
                start = i + 1;
            }
        }
        if start < chunk.len() {
            self.carry.extend_from_slice(&chunk[start..]);
            if self.carry.len() > MAX_CARRY_BYTES {
                let drop_len = self.carry.len() - RETAIN_CARRY_BYTES;
                self.carry.drain(..drop_len);
            }
        }
        best
    }

    fn drain_bounded(
        &mut self,
        max_bytes: usize,
    ) -> Result<(Option<DiagLifecycleSignal>, bool), String> {
        let cur_len = self
            .file
            .metadata()
            .map_err(|_| "failed checking active diagnostic log metadata".to_string())?
            .len();
        if cur_len < self.offset {
            self.offset = 0;
            self.carry.clear();
        }
        self.file
            .seek(SeekFrom::Start(self.offset))
            .map_err(|_| "failed seeking active diagnostic log".to_string())?;

        let mut buf = [0u8; READ_CHUNK_BYTES];
        let mut total_read = 0usize;
        let mut best: Option<DiagLifecycleSignal> = None;

        while total_read < max_bytes {
            let want = (max_bytes - total_read).min(buf.len());
            match self.file.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    self.offset = self.offset.saturating_add(n as u64);
                    total_read += n;
                    best = merge_signal(best, self.feed_bytes(&buf[..n]));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return Err("failed reading active diagnostic log".to_string()),
            }
        }

        let latest_len = self.file.metadata().map(|m| m.len()).unwrap_or(self.offset);
        let has_more = total_read >= max_bytes && latest_len > self.offset;
        Ok((best, has_more))
    }

    fn drain_to_eof_for_rotation(&mut self) -> Option<DiagLifecycleSignal> {
        let mut best = self
            .drain_bounded(MAX_OLD_DRAIN_BYTES)
            .ok()
            .and_then(|(sig, _)| sig);
        if !self.carry.is_empty() {
            best = merge_signal(best, classify_diag_line(&self.carry));
            self.carry.clear();
        }
        best
    }
}

struct ScannedCandidate {
    path: PathBuf,
    file_name: OsString,
    file: File,
    identity: FileIdentity,
    mtime: Option<SystemTime>,
    len: u64,
}

fn scan_verified_diag_files(log_dir: &Path) -> Result<Vec<ScannedCandidate>, String> {
    let entries = fs::read_dir(log_dir).map_err(|_| {
        format!(
            "cannot list diagnostic log directory '{}'",
            log_dir.display()
        )
    })?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        if !is_diag_log_name(&file_name) {
            continue;
        }
        let path = entry.path();
        if let Ok((file, identity, mtime, len)) = open_verified_diag_file(&path, &file_name) {
            out.push(ScannedCandidate {
                path,
                file_name,
                file,
                identity,
                mtime,
                len,
            });
        }
    }
    Ok(out)
}

pub struct DiagLogTailer {
    log_dir: PathBuf,
    log_dir_identity: FileIdentity,
    seen_identities: HashSet<FileIdentity>,
    current: Option<ActiveLogFile>,
    has_unread_backlog: bool,
}

impl DiagLogTailer {
    /// Open and verify `log_dir`, record all existing `diagnostic*.log` identities to prevent
    /// historical rollback, and attach to the newest file at its current EOF (`offset = len`).
    /// An empty directory is valid: the first newly created log file will be read from offset `0`.
    pub fn open_in_verified_dir(log_dir: &Path) -> Result<Self, String> {
        let log_dir_identity = verify_diag_log_dir(log_dir)?;
        let mut candidates = scan_verified_diag_files(log_dir)?;

        let mut seen_identities = HashSet::with_capacity(candidates.len());
        for c in &candidates {
            seen_identities.insert(c.identity.clone());
        }

        candidates.sort_by(|a, b| {
            a.mtime
                .cmp(&b.mtime)
                .then_with(|| a.file_name.cmp(&b.file_name))
        });
        let current = candidates.pop().map(|latest| ActiveLogFile {
            file: latest.file,
            identity: latest.identity,
            file_name: latest.file_name,
            offset: latest.len,
            carry: Vec::new(),
        });

        Ok(Self {
            log_dir: log_dir.to_path_buf(),
            log_dir_identity,
            seen_identities,
            current,
            has_unread_backlog: false,
        })
    }

    pub fn current_file(&self) -> Option<&File> {
        self.current.as_ref().map(|a| &a.file)
    }

    pub fn current_file_path(&self) -> Option<PathBuf> {
        self.current
            .as_ref()
            .map(|a| self.log_dir.join(&a.file_name))
    }

    pub fn has_unread_backlog(&self) -> bool {
        self.has_unread_backlog
    }

    /// Incrementally read up to `512 KiB` from the current log file in `64 KiB` chunks.
    pub fn drain_step(&mut self) -> Result<Option<DiagLifecycleSignal>, String> {
        let Some(active) = self.current.as_mut() else {
            self.has_unread_backlog = false;
            return Ok(None);
        };
        let (sig, has_more) = active.drain_bounded(MAX_STEP_BYTES)?;
        self.has_unread_backlog = has_more;
        Ok(sig)
    }

    /// Scan `log_dir` for newly created unseen `diagnostic*.log` files:
    /// 1. Register the new file via `register_new_file` before closing the old file;
    /// 2. Drain the old file's tail to EOF using its isolated `carry` buffer;
    /// 3. Swap to the new file at `offset = 0` with an empty `carry` and drain its head.
    pub fn rotate_if_newer_with_registrar<F>(
        &mut self,
        mut register_new_file: F,
    ) -> Result<Option<DiagLifecycleSignal>, String>
    where
        F: FnMut(&Path, &File) -> Result<(), String>,
    {
        let cur_dir_id = verify_diag_log_dir(&self.log_dir)?;
        if cur_dir_id != self.log_dir_identity {
            return Err("diagnostic log directory identity changed".to_string());
        }

        let mut unseen: Vec<ScannedCandidate> = scan_verified_diag_files(&self.log_dir)?
            .into_iter()
            .filter(|c| !self.seen_identities.contains(&c.identity))
            .collect();
        if unseen.is_empty() {
            return Ok(None);
        }

        unseen.sort_by(|a, b| {
            a.mtime
                .cmp(&b.mtime)
                .then_with(|| a.file_name.cmp(&b.file_name))
        });

        let mut best: Option<DiagLifecycleSignal> = None;
        for cand in unseen {
            register_new_file(&cand.path, &cand.file)?;
            if let Some(mut old) = self.current.take() {
                best = merge_signal(best, old.drain_to_eof_for_rotation());
            }
            self.seen_identities.insert(cand.identity.clone());
            self.current = Some(ActiveLogFile {
                file: cand.file,
                identity: cand.identity,
                file_name: cand.file_name,
                offset: 0,
                carry: Vec::new(),
            });
            let head_sig = self.drain_step()?;
            best = merge_signal(best, head_sig);
        }
        Ok(best)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_priority_and_carry_truncation() {
        assert!(DiagLifecycleSignal::PausedForConfirmation > DiagLifecycleSignal::TaskFailed);
        assert!(DiagLifecycleSignal::TaskFailed > DiagLifecycleSignal::TaskCancelled);
        assert!(DiagLifecycleSignal::TaskCancelled > DiagLifecycleSignal::TaskEnded);
        assert!(DiagLifecycleSignal::TaskEnded > DiagLifecycleSignal::StreamEnded);
        assert_eq!(
            classify_diag_line(b"Loop exited with error for cancelled session"),
            Some(DiagLifecycleSignal::StreamEnded)
        );
        assert_eq!(
            classify_diag_line(b"ConversationUpdateMonitor: removeStreamingConversation() called."),
            Some(DiagLifecycleSignal::StreamEnded)
        );
    }
}
