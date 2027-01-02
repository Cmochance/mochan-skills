use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};

use crate::config::PackagingConfig;
use crate::fs_guard::{
    TempDirGuard, TempFileGuard, anchor_to_cwd, check_ancestors_no_symlink,
    create_exclusive_temp_dir, create_exclusive_temp_file, ensure_dir_0700, hash_file_sha256,
    open_regular_nofollow, resolve_canonical_with_tail,
};
use crate::model::{
    ArchiveError, ExcludedTreeDigest, PreparedContent, PreparedFile, SourceFileStat, hex_encode,
    is_orca_conversation_db_rel_path, path_digest, sha256_hex,
};
use crate::redact::redact_structured_bytes;

use super::tree_scan::{
    LiveTreeScan, file_mtime_ms, file_mtime_ns, is_volatile_db_shm, push_skipped,
    record_excluded_file, record_excluded_symlink, walk_excluded_subtree,
};

const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const WAL_BACKUP_DEADLINE: Duration = Duration::from_secs(10);

pub(crate) struct OrcaResumeStagingCtx<'a> {
    pub staging_dir: Option<&'a Path>,
    pub forbidden_archive_roots: &'a [PathBuf],
}

pub(crate) fn build_companion_map(
    excluded_entries: &[ExcludedTreeDigest],
) -> HashMap<(String, String), ExcludedTreeDigest> {
    excluded_entries
        .iter()
        .map(|e| ((e.path_sha256.clone(), e.kind.clone()), e.clone()))
        .collect()
}

fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn record_excluded_any(
    rel: &str,
    child: &Path,
    meta: &fs::Metadata,
    scan: &mut LiveTreeScan,
    dummy_counts: &mut BTreeMap<String, (usize, u64)>,
) {
    let ft = meta.file_type();
    if ft.is_symlink() {
        record_excluded_symlink(
            rel,
            child,
            meta,
            &mut scan.excluded_entries,
            &mut scan.tree_unprunable,
        );
    } else if ft.is_dir() {
        walk_excluded_subtree(child, rel, scan, dummy_counts);
    } else if ft.is_file() {
        scan.max_mtime_ms = scan.max_mtime_ms.max(file_mtime_ms(meta));
        record_excluded_file(
            rel,
            child,
            meta,
            &mut scan.excluded_entries,
            &mut scan.tree_unprunable,
        );
    } else {
        scan.tree_unprunable = true;
    }
}

pub(crate) fn scan_orca_non_brain_root_entry(
    name: &str,
    child: &Path,
    meta: &fs::Metadata,
    include_resume_state: bool,
    scan: &mut LiveTreeScan,
    dummy_counts: &mut BTreeMap<String, (usize, u64)>,
) {
    if !include_resume_state {
        record_excluded_any(name, child, meta, scan, dummy_counts);
        return;
    }

    if name.contains(".migrating") {
        scan.tree_unprunable = true;
        record_excluded_any(name, child, meta, scan, dummy_counts);
        return;
    }

    if name == "conversations" {
        let ft = meta.file_type();
        if ft.is_symlink() || !ft.is_dir() {
            scan.tree_unprunable = true;
            record_excluded_any(name, child, meta, scan, dummy_counts);
            return;
        }
        let Ok(rd) = fs::read_dir(child) else {
            scan.tree_unprunable = true;
            return;
        };
        let mut entries = Vec::new();
        for entry_res in rd {
            match entry_res {
                Ok(e) => entries.push(e),
                Err(_) => scan.tree_unprunable = true,
            }
        }
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let sub_name = entry.file_name().to_string_lossy().into_owned();
            let sub_path = entry.path();
            let rel = format!("conversations/{sub_name}");
            let Ok(sub_meta) = fs::symlink_metadata(&sub_path) else {
                scan.tree_unprunable = true;
                continue;
            };
            let sft = sub_meta.file_type();
            if sft.is_symlink() {
                scan.tree_unprunable = true;
                record_excluded_symlink(
                    &rel,
                    &sub_path,
                    &sub_meta,
                    &mut scan.excluded_entries,
                    &mut scan.tree_unprunable,
                );
                continue;
            }
            if sub_name.contains(".migrating") {
                scan.tree_unprunable = true;
                record_excluded_any(&rel, &sub_path, &sub_meta, scan, dummy_counts);
                continue;
            }
            if sft.is_file() && is_volatile_db_shm(&sub_name) {
                continue;
            }
            if sft.is_dir() {
                walk_excluded_subtree(&sub_path, &rel, scan, dummy_counts);
                continue;
            }
            if !sft.is_file() {
                scan.tree_unprunable = true;
                continue;
            }
            scan.max_mtime_ms = scan.max_mtime_ms.max(file_mtime_ms(&sub_meta));
            if is_orca_conversation_db_rel_path(&rel) {
                match hash_file_sha256(&sub_path) {
                    Ok((sha, size)) => scan.files.push(SourceFileStat {
                        rel_path: rel,
                        size,
                        mtime_ns: file_mtime_ns(&sub_meta),
                        raw_sha256: sha,
                    }),
                    Err(_) => scan.tree_unprunable = true,
                }
            } else {
                record_excluded_file(
                    &rel,
                    &sub_path,
                    &sub_meta,
                    &mut scan.excluded_entries,
                    &mut scan.tree_unprunable,
                );
            }
        }
        return;
    }

    if name == "conversation_summaries.db" || name == "jetski_state.pbtxt" {
        let ft = meta.file_type();
        if !ft.is_symlink() && ft.is_file() {
            scan.max_mtime_ms = scan.max_mtime_ms.max(file_mtime_ms(meta));
            match hash_file_sha256(child) {
                Ok((sha, size)) => scan.files.push(SourceFileStat {
                    rel_path: name.to_string(),
                    size,
                    mtime_ns: file_mtime_ns(meta),
                    raw_sha256: sha,
                }),
                Err(_) => scan.tree_unprunable = true,
            }
        } else {
            scan.tree_unprunable = true;
            record_excluded_any(name, child, meta, scan, dummy_counts);
        }
        return;
    }

    record_excluded_any(name, child, meta, scan, dummy_counts);
}

fn verify_companion_state(path: &Path, expected: Option<&ExcludedTreeDigest>) -> bool {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => expected.is_none(),
        Err(_) => false,
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return false;
            }
            let Some(exp) = expected else {
                return false;
            };
            match hash_file_sha256(path) {
                Ok((sha, size)) => size == exp.size && sha == exp.raw_sha256,
                Err(_) => false,
            }
        }
    }
}

fn verify_source_db_unchanged(path: &Path, stat: &SourceFileStat) -> bool {
    let Ok((mut file, meta)) = open_regular_nofollow(path) else {
        return false;
    };
    if meta.len() != stat.size || file_mtime_ns(&meta) != stat.mtime_ns {
        return false;
    }
    match hash_opened_file(&mut file) {
        Ok((sha, size)) => size == stat.size && sha == stat.raw_sha256,
        Err(_) => false,
    }
}

fn hash_opened_file(file: &mut File) -> io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hex_encode(&hasher.finalize()), total))
}

fn copy_nofollow_and_hash(src: &Path, dst: &Path) -> Result<(String, u64), ArchiveError> {
    let (mut src_f, _) = open_regular_nofollow(src)?;
    let mut dst_f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dst)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = src_f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst_f.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    dst_f.flush()?;
    Ok((hex_encode(&hasher.finalize()), total))
}

fn resolve_fenced_staging_dir(ctx: &OrcaResumeStagingCtx<'_>) -> Result<PathBuf, ArchiveError> {
    let base = match ctx.staging_dir {
        Some(p) => p.to_path_buf(),
        None => std::env::temp_dir().join(format!("sa-orca-resume-staging-{}", std::process::id())),
    };
    let anchored = anchor_to_cwd(&base)?;
    check_ancestors_no_symlink(&anchored)?;
    let resolved = resolve_canonical_with_tail(&anchored)?;
    for forbidden in ctx.forbidden_archive_roots {
        let resolved_forbidden = resolve_canonical_with_tail(forbidden)?;
        if resolved == resolved_forbidden || resolved.starts_with(&resolved_forbidden) {
            return Err(ArchiveError::SafetyRefused(format!(
                "staging_dir '{}' must not reside inside archive_dir or local_archive_dir",
                anchored.display()
            )));
        }
    }
    ensure_dir_0700(&anchored)?;
    Ok(anchored)
}

pub(crate) fn backup_sqlite_with_deadline(
    src_db_path: &Path,
    dst_db_path: &Path,
    timeout: Duration,
) -> Result<(), ArchiveError> {
    let deadline = Instant::now() + timeout;
    let src_conn = Connection::open_with_flags(
        src_db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    src_conn.busy_timeout(Duration::from_millis(1000))?;
    src_conn.execute_batch("PRAGMA query_only = ON;")?;

    let mut dst_conn = Connection::open(dst_db_path)?;
    dst_conn.busy_timeout(Duration::from_millis(1000))?;

    {
        let backup = Backup::new(&src_conn, &mut dst_conn)?;
        loop {
            if Instant::now() >= deadline {
                return Err(ArchiveError::RuntimeIo(
                    "sqlite WAL backup exceeded deadline".to_string(),
                ));
            }
            match backup.step(256)? {
                StepResult::Done => break,
                StepResult::More => {}
                StepResult::Busy | StepResult::Locked => {
                    if Instant::now() >= deadline {
                        return Err(ArchiveError::RuntimeIo(
                            "sqlite WAL backup busy/locked until deadline".to_string(),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => {
                    return Err(ArchiveError::RuntimeIo(
                        "unexpected sqlite backup step status".to_string(),
                    ));
                }
            }
        }
    }

    dst_conn.execute_batch("PRAGMA journal_mode = DELETE;")?;
    let qc: String = dst_conn.query_row("PRAGMA quick_check(1);", [], |r| r.get(0))?;
    if qc != "ok" {
        return Err(ArchiveError::IntegrityViolation(format!(
            "sqlite backup quick_check failed: {qc}"
        )));
    }
    drop(dst_conn);
    drop(src_conn);
    Ok(())
}

pub(crate) struct ResumePrepState<'a> {
    pub prepared_files: &'a mut Vec<PreparedFile>,
    pub snapshot_files: &'a mut Vec<SourceFileStat>,
    pub excluded_entries: &'a mut Vec<ExcludedTreeDigest>,
    pub exclusion_map: &'a mut BTreeMap<String, (usize, u64)>,
    pub total_unpacked: &'a mut u64,
    pub redaction_count: &'a mut usize,
    pub incomplete: &'a mut bool,
    pub tree_unprunable: &'a mut bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_orca_resume_file(
    base_dir: &Path,
    stat: SourceFileStat,
    limits: &PackagingConfig,
    ctx: &OrcaResumeStagingCtx<'_>,
    initial_companions: &HashMap<(String, String), ExcludedTreeDigest>,
    max_single: u64,
    max_total: u64,
    max_entries: usize,
    state: &mut ResumePrepState<'_>,
) -> Result<(), ArchiveError> {
    let full_path = base_dir.join(&stat.rel_path);

    if stat.rel_path == "jetski_state.pbtxt" {
        if stat.size > max_single {
            *state.incomplete = true;
            push_skipped(
                stat,
                "oversized_single_file",
                state.exclusion_map,
                state.excluded_entries,
            );
            return Ok(());
        }
        if state.prepared_files.len() >= max_entries
            || state.total_unpacked.saturating_add(stat.size) > max_total
        {
            *state.incomplete = true;
            push_skipped(
                stat,
                "archive_cap_exceeded",
                state.exclusion_map,
                state.excluded_entries,
            );
            return Ok(());
        }
        let Ok((mut f, _)) = open_regular_nofollow(&full_path) else {
            *state.incomplete = true;
            return Ok(());
        };
        let mut raw_bytes = Vec::new();
        if f.read_to_end(&mut raw_bytes).is_err()
            || raw_bytes.len() as u64 != stat.size
            || sha256_hex(&raw_bytes) != stat.raw_sha256
        {
            *state.incomplete = true;
            return Ok(());
        }
        let (clean_bytes, rcnt, had_bad) = redact_structured_bytes("pbtxt", &raw_bytes);
        *state.redaction_count += rcnt;
        if had_bad {
            *state.incomplete = true;
        }
        let clean_len = clean_bytes.len() as u64;
        if clean_len > max_single {
            *state.incomplete = true;
            push_skipped(
                stat,
                "oversized_single_file",
                state.exclusion_map,
                state.excluded_entries,
            );
            return Ok(());
        }
        if state.total_unpacked.saturating_add(clean_len) > max_total {
            *state.incomplete = true;
            push_skipped(
                stat,
                "archive_cap_exceeded",
                state.exclusion_map,
                state.excluded_entries,
            );
            return Ok(());
        }
        *state.total_unpacked = state.total_unpacked.saturating_add(clean_len);
        let clean_sha = sha256_hex(&clean_bytes);
        state.prepared_files.push(PreparedFile {
            rel_path: stat.rel_path.clone(),
            bytes: clean_len,
            sha256: clean_sha,
            redacted: true,
            is_media: false,
            is_resume_state: true,
            content: PreparedContent::Bytes(clean_bytes),
        });
        state.snapshot_files.push(stat);
        return Ok(());
    }

    // SQLite resume DB (`conversations/<name>.db` or `conversation_summaries.db`)
    let wal_key = (
        path_digest(&format!("{}-wal", stat.rel_path)),
        "file".to_string(),
    );
    let journal_key = (
        path_digest(&format!("{}-journal", stat.rel_path)),
        "file".to_string(),
    );
    let init_wal = initial_companions.get(&wal_key);
    let init_journal = initial_companions.get(&journal_key);

    if init_journal.is_some_and(|j| j.size > 0) {
        *state.incomplete = true;
        push_skipped(
            stat,
            "sqlite_active_journal",
            state.exclusion_map,
            state.excluded_entries,
        );
        return Ok(());
    }
    if stat.size > max_single {
        *state.incomplete = true;
        push_skipped(
            stat,
            "oversized_single_file",
            state.exclusion_map,
            state.excluded_entries,
        );
        return Ok(());
    }
    if state.prepared_files.len() >= max_entries {
        *state.incomplete = true;
        push_skipped(
            stat,
            "archive_cap_exceeded",
            state.exclusion_map,
            state.excluded_entries,
        );
        return Ok(());
    }

    // Verify regular nofollow + metadata + 16-byte SQLite header magic
    let (mut db_file, db_meta) = match open_regular_nofollow(&full_path) {
        Ok(v) => v,
        Err(_) => {
            *state.incomplete = true;
            return Ok(());
        }
    };
    if db_meta.len() != stat.size || file_mtime_ns(&db_meta) != stat.mtime_ns {
        *state.incomplete = true;
        return Ok(());
    }
    let mut header = [0u8; 16];
    let valid_magic = db_file.read_exact(&mut header).is_ok() && &header == SQLITE_HEADER_MAGIC;
    drop(db_file);
    if !valid_magic {
        *state.incomplete = true;
        *state.tree_unprunable = true;
        push_skipped(
            stat,
            "invalid_sqlite_header",
            state.exclusion_map,
            state.excluded_entries,
        );
        return Ok(());
    }

    let wal_path = append_path_suffix(&full_path, "-wal");
    let journal_path = append_path_suffix(&full_path, "-journal");

    let has_non_empty_wal = init_wal.is_some_and(|w| w.size > 0);
    if !has_non_empty_wal {
        // Branch 1: zero-copy, NEVER open source DB with SQLite
        if state.total_unpacked.saturating_add(stat.size) > max_total {
            *state.incomplete = true;
            push_skipped(
                stat,
                "archive_cap_exceeded",
                state.exclusion_map,
                state.excluded_entries,
            );
            return Ok(());
        }
        if !verify_source_db_unchanged(&full_path, &stat)
            || !verify_companion_state(&wal_path, init_wal)
            || !verify_companion_state(&journal_path, init_journal)
        {
            *state.incomplete = true;
            return Ok(());
        }
        let Ok((_, meta_now)) = open_regular_nofollow(&full_path) else {
            *state.incomplete = true;
            return Ok(());
        };
        if meta_now.len() != stat.size || file_mtime_ns(&meta_now) != stat.mtime_ns {
            *state.incomplete = true;
            return Ok(());
        }
        *state.total_unpacked = state.total_unpacked.saturating_add(stat.size);
        state.prepared_files.push(PreparedFile {
            rel_path: stat.rel_path.clone(),
            bytes: stat.size,
            sha256: stat.raw_sha256.clone(),
            redacted: false,
            is_media: false,
            is_resume_state: true,
            content: PreparedContent::MediaFile {
                path: full_path,
                size: stat.size,
                dev: meta_now.dev(),
                ino: meta_now.ino(),
            },
        });
        state.snapshot_files.push(stat);
        return Ok(());
    }

    // Branch 2: non-empty WAL -> copy main DB + WAL to fenced 0700 staging subdir, run Backup
    let wal_exp = init_wal.expect("has_non_empty_wal checked");
    if wal_exp.size > max_single {
        *state.incomplete = true;
        push_skipped(
            stat,
            "oversized_single_file",
            state.exclusion_map,
            state.excluded_entries,
        );
        return Ok(());
    }

    let _ = limits;
    let staging_dir = resolve_fenced_staging_dir(ctx)?;
    let work_dir = create_exclusive_temp_dir(&staging_dir, ".sa-wal-work")?;
    let work_guard = TempDirGuard::new(work_dir.clone());

    let copied_db = work_dir.join("src.db");
    let copied_wal = work_dir.join("src.db-wal");
    let merged_db = work_dir.join("merged.db");

    let Ok((db_sha, db_len)) = copy_nofollow_and_hash(&full_path, &copied_db) else {
        *state.incomplete = true;
        return Ok(());
    };
    if db_len != stat.size || db_sha != stat.raw_sha256 {
        *state.incomplete = true;
        return Ok(());
    }
    let Ok((wal_sha, wal_len)) = copy_nofollow_and_hash(&wal_path, &copied_wal) else {
        *state.incomplete = true;
        return Ok(());
    };
    if wal_len != wal_exp.size || wal_sha != wal_exp.raw_sha256 {
        *state.incomplete = true;
        return Ok(());
    }
    if !verify_source_db_unchanged(&full_path, &stat)
        || !verify_companion_state(&wal_path, Some(wal_exp))
        || !verify_companion_state(&journal_path, init_journal)
    {
        *state.incomplete = true;
        return Ok(());
    }

    if backup_sqlite_with_deadline(&copied_db, &merged_db, WAL_BACKUP_DEADLINE).is_err() {
        *state.incomplete = true;
        return Ok(());
    }

    fs::set_permissions(&merged_db, fs::Permissions::from_mode(0o600))?;
    let (snap_path, snap_placeholder) = create_exclusive_temp_file(&staging_dir, ".sa-wal-snap")?;
    drop(snap_placeholder);
    let snap_guard = TempFileGuard::new(snap_path.clone());
    fs::rename(&merged_db, &snap_path)?;
    drop(work_guard);

    let (mut snap_file, snap_meta) = open_regular_nofollow(&snap_path)?;
    let (snap_sha, snap_size) = hash_opened_file(&mut snap_file)?;
    drop(snap_file);

    if snap_size > max_single {
        *state.incomplete = true;
        push_skipped(
            stat,
            "oversized_single_file",
            state.exclusion_map,
            state.excluded_entries,
        );
        return Ok(());
    }
    if state.total_unpacked.saturating_add(snap_size) > max_total {
        *state.incomplete = true;
        push_skipped(
            stat,
            "archive_cap_exceeded",
            state.exclusion_map,
            state.excluded_entries,
        );
        return Ok(());
    }

    *state.total_unpacked = state.total_unpacked.saturating_add(snap_size);
    state.prepared_files.push(PreparedFile {
        rel_path: stat.rel_path.clone(),
        bytes: snap_size,
        sha256: snap_sha,
        redacted: false,
        is_media: false,
        is_resume_state: true,
        content: PreparedContent::TempBinaryFile {
            path: snap_path,
            size: snap_size,
            dev: snap_meta.dev(),
            ino: snap_meta.ino(),
            _guard: Arc::new(snap_guard),
        },
    });
    // Store ORIGINAL source stat in snapshot_files for prune comparison & fingerprint!
    state.snapshot_files.push(stat);
    Ok(())
}

#[cfg(test)]
#[path = "resume_state_tests.rs"]
mod tests;
