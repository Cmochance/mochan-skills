//! Dual-layer storage (`builtin` + `local` overlay), cross-process write locking, and atomic writes.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use serde::Serialize;

use crate::config::{ResolvedPaths, read_regular_file_bounded};
use crate::model::{
    PitfallEntry, PitfallIndexFile, SCHEMA_VERSION, serialize_index_pretty, validate_entry,
};

pub use crate::promote::{
    PromoteOptions, PromoteOutcome, PromotePlan, prepare_promote_plan,
    promote_local_entry_with_ops, verify_repo_checkout_root,
};

pub const MAX_BUILTIN_INDEX_BYTES: usize = 1_048_576;
pub const MAX_LLMS_BYTES: usize = 65_536;
pub const MAX_OVERLAY_BYTES: usize = 524_288;
pub const MAX_ADD_INPUT_BYTES: usize = 65_536;
pub const LOCK_FILE_NAME: &str = ".app-pitfalls.write.lock";
pub const DEFAULT_LOCK_ATTEMPTS: usize = 40;
pub const DEFAULT_LOCK_RETRY_MS: u64 = 25;

static TMP_FILE_SEQ: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    Builtin,
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerFilter {
    Builtin,
    Local,
    All,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedEntry {
    pub entry: PitfallEntry,
    pub layer: Layer,
    pub overrides_builtin: bool,
}

#[derive(Debug, Clone, Default)]
pub struct StoreSnapshot {
    pub builtin: Vec<PitfallEntry>,
    pub local: Vec<PitfallEntry>,
}

impl StoreSnapshot {
    pub fn entries_for_layer(&self, filter: LayerFilter) -> Vec<ResolvedEntry> {
        let builtin_ids: HashSet<&str> = self.builtin.iter().map(|e| e.id.as_str()).collect();
        match filter {
            LayerFilter::Builtin => {
                let mut out: Vec<ResolvedEntry> = self
                    .builtin
                    .iter()
                    .map(|e| ResolvedEntry {
                        entry: e.clone(),
                        layer: Layer::Builtin,
                        overrides_builtin: false,
                    })
                    .collect();
                out.sort_by(|a, b| a.entry.id.cmp(&b.entry.id));
                out
            }
            LayerFilter::Local => {
                let mut out: Vec<ResolvedEntry> = self
                    .local
                    .iter()
                    .map(|e| ResolvedEntry {
                        entry: e.clone(),
                        layer: Layer::Local,
                        overrides_builtin: builtin_ids.contains(e.id.as_str()),
                    })
                    .collect();
                out.sort_by(|a, b| a.entry.id.cmp(&b.entry.id));
                out
            }
            LayerFilter::All => {
                let mut map: BTreeMap<String, ResolvedEntry> = BTreeMap::new();
                for e in &self.builtin {
                    map.insert(
                        e.id.clone(),
                        ResolvedEntry {
                            entry: e.clone(),
                            layer: Layer::Builtin,
                            overrides_builtin: false,
                        },
                    );
                }
                for e in &self.local {
                    let overrides = builtin_ids.contains(e.id.as_str());
                    map.insert(
                        e.id.clone(),
                        ResolvedEntry {
                            entry: e.clone(),
                            layer: Layer::Local,
                            overrides_builtin: overrides,
                        },
                    );
                }
                map.into_values().collect()
            }
        }
    }
}

pub trait RenameOps {
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()>;
}

pub struct StdRenameOps;

impl RenameOps for StdRenameOps {
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        fs::rename(from, to)
    }
}

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: `geteuid` takes no arguments, never fails, and has no memory safety preconditions.
    unsafe { geteuid() }
}

/// Verifies an existing local overlay directory is non-symlink, directory, owned by euid, and not group/world writable.
pub fn verify_existing_local_dir(dir: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("insecure_local_dir: cannot stat '{}': {e}", dir.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "insecure_local_dir: local dir '{}' must not be a symlink",
            dir.display()
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(format!(
            "insecure_local_dir: '{}' is not a directory",
            dir.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = current_euid();
        if meta.uid() != euid {
            return Err(format!(
                "insecure_local_dir: '{}' owner uid {} != current euid {}",
                dir.display(),
                meta.uid(),
                euid
            ));
        }
        if (meta.mode() & 0o022) != 0 {
            return Err(format!(
                "insecure_local_dir: '{}' mode {:o} is group/world writable (expected <= 0755/0700)",
                dir.display(),
                meta.mode() & 0o777
            ));
        }
    }
    Ok(())
}

/// Ensures `dir` exists without traversing symlinks from the nearest existing ancestor, then verifies security invariants.
pub fn ensure_secure_local_dir(dir: &Path) -> Result<(), String> {
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cursor = dir.to_path_buf();
    loop {
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "insecure_local_dir: ancestor '{}' must not be a symlink",
                        cursor.display()
                    ));
                }
                if !meta.file_type().is_dir() {
                    return Err(format!(
                        "insecure_local_dir: ancestor '{}' is not a directory",
                        cursor.display()
                    ));
                }
                break;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                missing.push(cursor.clone());
                let Some(parent) = cursor.parent() else {
                    return Err(format!(
                        "insecure_local_dir: cannot determine existing ancestor for '{}'",
                        dir.display()
                    ));
                };
                if parent == cursor {
                    return Err(format!(
                        "insecure_local_dir: root does not exist for '{}'",
                        dir.display()
                    ));
                }
                cursor = parent.to_path_buf();
            }
            Err(e) => {
                return Err(format!(
                    "insecure_local_dir: cannot stat '{}': {e}",
                    cursor.display()
                ));
            }
        }
    }

    for sub in missing.iter().rev() {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(sub) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(sub).map_err(|se| {
                    format!("insecure_local_dir: cannot stat '{}': {se}", sub.display())
                })?;
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(format!(
                        "insecure_local_dir: '{}' is not a real directory",
                        sub.display()
                    ));
                }
            }
            Err(e) => {
                return Err(format!(
                    "io_error: cannot create directory '{}': {e}",
                    sub.display()
                ));
            }
        }
    }

    verify_existing_local_dir(dir)
}

/// Loads and validates an `index.json` / `overlay.json` via bounded regular-file read.
pub fn load_index_file(
    path: &Path,
    max_bytes: usize,
    public_repo_strict: bool,
) -> Result<Vec<PitfallEntry>, String> {
    let raw = read_regular_file_bounded(path, max_bytes)?;
    let parsed: PitfallIndexFile = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid_index: failed to parse '{}': {e}", path.display()))?;
    if parsed.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "invalid_schema_version: '{}' has schemaVersion {}, expected {}",
            path.display(),
            parsed.schema_version,
            SCHEMA_VERSION
        ));
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(parsed.entries.len());
    for entry in &parsed.entries {
        if !seen.insert(entry.id.as_str()) {
            return Err(format!(
                "duplicate_id: '{}' appears multiple times in '{}'",
                entry.id,
                path.display()
            ));
        }
        validate_entry(entry, public_repo_strict)?;
    }
    Ok(parsed.entries)
}

fn load_optional_local_entries(local_dir: &Path) -> Result<Vec<PitfallEntry>, String> {
    match fs::symlink_metadata(local_dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(format!(
                "insecure_local_dir: cannot stat '{}': {e}",
                local_dir.display()
            ));
        }
        Ok(_) => verify_existing_local_dir(local_dir)?,
    }
    let overlay_path = local_dir.join("overlay.json");
    match fs::symlink_metadata(&overlay_path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!(
            "io_error: cannot stat '{}': {e}",
            overlay_path.display()
        )),
        Ok(_) => load_index_file(&overlay_path, MAX_OVERLAY_BYTES, false),
    }
}

/// Read-only snapshot load with zero directory or lock side effects.
pub fn load_store_snapshot(paths: &ResolvedPaths) -> Result<StoreSnapshot, String> {
    let builtin_path = paths.builtin_root.join("index.json");
    let builtin = load_index_file(&builtin_path, MAX_BUILTIN_INDEX_BYTES, true)?;
    let local = load_optional_local_entries(&paths.local_dir)?;
    Ok(StoreSnapshot { builtin, local })
}

/// Reads a bounded UTF-8 stream (used for `add --stdin`).
pub fn read_bounded_reader<R: Read>(reader: R, max_bytes: usize) -> Result<String, String> {
    let mut buf = Vec::new();
    reader
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("io_error: failed to read input: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "input_too_large: input exceeded {max_bytes} byte limit"
        ));
    }
    String::from_utf8(buf).map_err(|e| format!("invalid_utf8: input is not valid UTF-8: {e}"))
}

pub struct WriteLockGuard {
    lock_path: PathBuf,
}

impl WriteLockGuard {
    pub fn acquire(dir: &Path, max_attempts: usize, retry_delay: Duration) -> Result<Self, String> {
        let lock_path = dir.join(LOCK_FILE_NAME);
        let attempts = max_attempts.max(1);
        for attempt in 0..attempts {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&lock_path) {
                Ok(mut file) => {
                    let _ = writeln!(file, "{}", std::process::id());
                    let _ = file.sync_all();
                    return Ok(Self { lock_path });
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    if attempt + 1 < attempts {
                        thread::sleep(retry_delay);
                    }
                }
                Err(e) => {
                    return Err(format!(
                        "io_error: failed to acquire write lock '{}': {e}",
                        lock_path.display()
                    ));
                }
            }
        }
        Err(format!(
            "store_busy: write lock '{}' is held; verify no other write process is active before removing it",
            lock_path.display()
        ))
    }
}

impl Drop for WriteLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

pub(crate) fn assert_target_not_symlink_or_dir(dst: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dst) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("io_error: cannot stat '{}': {e}", dst.display())),
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "symlink_rejected: refusing to overwrite symlink '{}'",
                    dst.display()
                ));
            }
            if !meta.file_type().is_file() {
                return Err(format!(
                    "not_regular_file: refusing to overwrite non-file '{}'",
                    dst.display()
                ));
            }
            Ok(())
        }
    }
}

#[cfg_attr(not(unix), allow(unused_variables))]
pub(crate) fn stage_temp_file(dst: &Path, bytes: &[u8], unix_mode: u32) -> Result<PathBuf, String> {
    let parent = dst
        .parent()
        .ok_or_else(|| format!("io_error: target '{}' has no parent dir", dst.display()))?;
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".tmp.{name}.{pid}.{seq}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(unix_mode);
        }
        match opts.open(&tmp) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
                    let _ = fs::remove_file(&tmp);
                    return Err(format!(
                        "io_error: failed to write temp file '{}': {e}",
                        tmp.display()
                    ));
                }
                return Ok(tmp);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "io_error: failed to create temp file '{}': {e}",
                    tmp.display()
                ));
            }
        }
    }
    Err(format!(
        "io_error: exhausted unique temp file names for '{}'",
        dst.display()
    ))
}

/// Atomically writes `bytes` to `dst` via sibling temp file + `sync_all` + `ops.rename`.
pub fn atomic_write_bytes_with_limit(
    dst: &Path,
    bytes: &[u8],
    max_bytes: usize,
    unix_mode: u32,
    ops: &dyn RenameOps,
) -> Result<(), String> {
    if bytes.len() > max_bytes {
        return Err(format!(
            "size_limit_exceeded: payload {} bytes exceeds {} byte limit for '{}'",
            bytes.len(),
            max_bytes,
            dst.display()
        ));
    }
    assert_target_not_symlink_or_dir(dst)?;
    let tmp = stage_temp_file(dst, bytes, unix_mode)?;
    if let Err(e) = ops.rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "io_error: atomic rename failed for '{}': {e}",
            dst.display()
        ));
    }
    Ok(())
}

/// Appends or overwrites an entry in `<local_dir>/overlay.json` under an exclusive write lock.
pub fn append_local_entry_with_limits(
    paths: &ResolvedPaths,
    entry: PitfallEntry,
    overwrite: bool,
    max_overlay_bytes: usize,
    lock_attempts: usize,
    lock_retry_delay: Duration,
) -> Result<bool, String> {
    validate_entry(&entry, false)?;
    ensure_secure_local_dir(&paths.local_dir)?;
    let _lock = WriteLockGuard::acquire(&paths.local_dir, lock_attempts, lock_retry_delay)?;

    let builtin = load_index_file(
        &paths.builtin_root.join("index.json"),
        MAX_BUILTIN_INDEX_BYTES,
        true,
    )?;
    let overlay_path = paths.local_dir.join("overlay.json");
    let mut local = match fs::symlink_metadata(&overlay_path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            return Err(format!(
                "io_error: cannot stat '{}': {e}",
                overlay_path.display()
            ));
        }
        Ok(_) => load_index_file(&overlay_path, max_overlay_bytes, false)?,
    };

    let in_builtin = builtin.iter().any(|e| e.id == entry.id);
    let existing_local_pos = local.iter().position(|e| e.id == entry.id);
    if !overwrite && (in_builtin || existing_local_pos.is_some()) {
        return Err(format!(
            "duplicate_id: '{}' already exists (pass --overwrite to override in local overlay)",
            entry.id
        ));
    }

    let replaced_local = if let Some(pos) = existing_local_pos {
        local[pos] = entry;
        true
    } else {
        local.push(entry);
        false
    };

    let serialized = serialize_index_pretty(&local)?;
    atomic_write_bytes_with_limit(
        &overlay_path,
        serialized.as_bytes(),
        max_overlay_bytes,
        0o600,
        &StdRenameOps,
    )?;
    Ok(replaced_local)
}
