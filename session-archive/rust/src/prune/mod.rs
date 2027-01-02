mod launcher_match;
mod process_check;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::crypto_pack::{PassphraseCredential, verify_archive_file};
use crate::fs_guard::{TempFileGuard, is_non_symlink_dir, remove_tree_nofollow};
use crate::model::{
    ArchiveError, ArchiveRecord, ArchiveStore, Completeness, ExpectedArchive, LifecycleState,
    ProcessChecker, SearchBackend, SourceKind, UsageStatus, is_orca_resume_whitelist_rel_path,
    path_digest,
};
use crate::source_local::{check_agy_cli_tail_settled, scan_agy_cli_deletion_tree_with_options};
use crate::source_orca::{
    LiveTreeScan, check_orca_db_live_status, is_redundant_log_chunk_path,
    scan_orca_deletion_tree_with_options,
};

pub use process_check::RealProcessChecker;
pub(crate) use process_check::{continuity_note_for_record, rederive_target_dir};

const RECENT_WRITE_GUARD_MS: i64 = 60_000;
pub(crate) const CHUNK_DEDUP_MIN_POLICY_VERSION: u32 = 3;

#[derive(Debug, Clone)]
pub struct PruneOptions {
    pub older_than_days: Option<u64>,
    pub source_filter: Option<SourceKind>,
    pub allow_recent: bool,
    pub apply: bool,
    pub now_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PruneItemReport {
    pub session_id: String,
    pub source: SourceKind,
    pub raw_id: String,
    pub action: String,
    pub skip_reason: Option<String>,
    pub continuity_note: String,
    pub reclaimed_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PruneReport {
    pub dry_run: bool,
    pub evaluated: usize,
    pub eligible: usize,
    pub pruned: usize,
    pub skipped: usize,
    pub reclaimed_bytes: u64,
    pub items: Vec<PruneItemReport>,
}

pub fn reconcile_prune_pending(
    cfg: &Config,
    backend: &mut dyn SearchBackend,
    now_ms: i64,
) -> Result<usize, ArchiveError> {
    let pending = backend.list_prune_pending()?;
    let mut reconciled = 0usize;
    for rec in pending {
        let Ok((target, _, _)) = rederive_target_dir(cfg, rec.source, &rec.raw_id) else {
            continue;
        };
        if let Err(e) = fs::symlink_metadata(&target)
            && e.kind() == io::ErrorKind::NotFound
        {
            backend.mark_pruned(&rec.session_id, now_ms, rec.local_source_bytes)?;
            reconciled += 1;
        }
    }
    Ok(reconciled)
}

fn snapshot_matches_live(rec: &ArchiveRecord, live: &LiveTreeScan) -> bool {
    let snap = &rec.source_snapshot;
    let is_archived = match rec.lifecycle_state {
        LifecycleState::Archived => true,
        LifecycleState::PrunePending => false,
        LifecycleState::Pruned => return false,
    };
    if is_archived
        && (live.files.len() != snap.files.len()
            || live.excluded_entries.len() != snap.excluded_entries.len())
    {
        return false;
    }
    let snap_files: HashMap<&str, (u64, &str)> = snap
        .files
        .iter()
        .map(|f| (f.rel_path.as_str(), (f.size, f.raw_sha256.as_str())))
        .collect();
    let snap_ex: HashMap<(&str, &str), (u64, &str)> = snap
        .excluded_entries
        .iter()
        .map(|e| {
            (
                (e.path_sha256.as_str(), e.kind.as_str()),
                (e.size, e.raw_sha256.as_str()),
            )
        })
        .collect();
    for lf in &live.files {
        if snap_files.get(lf.rel_path.as_str()) == Some(&(lf.size, lf.raw_sha256.as_str())) {
            continue;
        }
        if !is_archived && is_redundant_log_chunk_path(&lf.rel_path) {
            let digest = path_digest(&lf.rel_path);
            if snap_ex.get(&(digest.as_str(), "file")) == Some(&(lf.size, lf.raw_sha256.as_str())) {
                continue;
            }
        }
        return false;
    }
    for le in &live.excluded_entries {
        if snap_ex.get(&(le.path_sha256.as_str(), le.kind.as_str()))
            != Some(&(le.size, le.raw_sha256.as_str()))
        {
            return false;
        }
    }
    true
}

fn remote_confirmed(store: &dyn ArchiveStore, rel_key: &str) -> bool {
    let Ok(remote) = store.query_remote_status(rel_key) else {
        return false;
    };
    remote.exists
        && remote.is_ubiquitous
        && remote.is_uploaded
        && !remote.is_uploading
        && !remote.has_upload_error
}

fn evaluate_local_prune_gates(
    cfg: &Config,
    opts: &PruneOptions,
    rec: &ArchiveRecord,
    effective_days: u64,
    checker: &dyn ProcessChecker,
) -> Result<(PathBuf, u64, u64), &'static str> {
    let (target_dir, extra_files, tokens) =
        rederive_target_dir(cfg, rec.source, &rec.raw_id).map_err(|_| "path_fence_failed")?;
    let target_meta = fs::symlink_metadata(&target_dir).map_err(|_| "source_dir_missing")?;
    if target_meta.file_type().is_symlink() || !target_meta.file_type().is_dir() {
        return Err("path_fence_failed");
    }

    let classify_chunks = rec.policy_version >= CHUNK_DEDUP_MIN_POLICY_VERSION
        && rec.lifecycle_state == LifecycleState::Archived;
    let live = match rec.source {
        SourceKind::Orca => {
            let record_has_resume = rec.policy_version >= 4
                && rec
                    .source_snapshot
                    .files
                    .iter()
                    .any(|f| is_orca_resume_whitelist_rel_path(&f.rel_path));
            scan_orca_deletion_tree_with_options(&target_dir, classify_chunks, record_has_resume)
                .map_err(|_| "source_modified_since_sync")?
        }
        SourceKind::AgyCli => scan_agy_cli_deletion_tree_with_options(&target_dir, classify_chunks)
            .map_err(|_| "source_modified_since_sync")?,
        SourceKind::Codex => return Err("unsupported_source"),
    };
    if live.has_brain_symlinks || live.tree_unprunable {
        return Err("source_modified_since_sync");
    }
    if opts.now_ms - live.max_mtime_ms < RECENT_WRITE_GUARD_MS {
        return Err("recent_write_within_60s");
    }

    match rec.source {
        SourceKind::Orca => {
            let db_path = cfg.orca_db_path().map_err(|_| "orca_db_unavailable")?;
            let db_live = check_orca_db_live_status(&db_path, &rec.raw_id)
                .map_err(|_| "orca_db_unavailable")?;
            if db_live.is_open_or_active {
                return Err("active_tab_or_lease");
            }
            if db_live.updated_at_ms != rec.source_snapshot.updated_at_ms
                || db_live.journal_row_count != rec.source_snapshot.journal_row_count
                || db_live.journal_max_seq != rec.source_snapshot.journal_max_seq
            {
                return Err("source_modified_since_sync");
            }
        }
        SourceKind::AgyCli => {
            if rec.lifecycle_state == LifecycleState::Archived
                && !check_agy_cli_tail_settled(&target_dir)
            {
                return Err("closure_unproven");
            }
        }
        SourceKind::Codex => return Err("unsupported_source"),
    }

    if !snapshot_matches_live(rec, &live) {
        return Err("source_modified_since_sync");
    }

    let min_age_ms = (effective_days as i64).saturating_mul(86_400_000);
    match rec.source {
        SourceKind::Orca => {
            if !opts.allow_recent && opts.now_ms - rec.updated_at_ms < min_age_ms {
                return Err("too_recent");
            }
        }
        SourceKind::AgyCli => {
            let effective_ts = rec.updated_at_ms.max(live.max_mtime_ms);
            if opts.now_ms - effective_ts < min_age_ms {
                return Err("too_recent");
            }
        }
        SourceKind::Codex => return Err("unsupported_source"),
    }

    match checker.check_paths_in_use(&target_dir, &extra_files, &tokens) {
        UsageStatus::Free => {}
        UsageStatus::InUse(_) => return Err("path_in_use"),
        UsageStatus::Unknown(_) => return Err("usage_check_unknown"),
    }

    if rec.source == SourceKind::Orca {
        let brain_sub = target_dir.join("brain");
        if brain_sub.symlink_metadata().is_ok() && !is_non_symlink_dir(&brain_sub) {
            return Err("path_fence_failed");
        }
    }

    Ok((target_dir, target_meta.dev(), target_meta.ino()))
}

fn pre_pending_lightweight_recheck(
    cfg: &Config,
    rec: &ArchiveRecord,
    target_dir: &PathBuf,
    expected_dev: u64,
    expected_ino: u64,
) -> Result<(), &'static str> {
    match rec.source {
        SourceKind::Orca => {
            let db_path = cfg.orca_db_path().map_err(|_| "orca_db_unavailable")?;
            let db_live = check_orca_db_live_status(&db_path, &rec.raw_id)
                .map_err(|_| "orca_db_unavailable")?;
            if db_live.is_open_or_active {
                return Err("active_tab_or_lease");
            }
            if db_live.updated_at_ms != rec.source_snapshot.updated_at_ms
                || db_live.journal_row_count != rec.source_snapshot.journal_row_count
                || db_live.journal_max_seq != rec.source_snapshot.journal_max_seq
            {
                return Err("source_modified_since_sync");
            }
        }
        SourceKind::AgyCli => {
            if rec.lifecycle_state == LifecycleState::Archived
                && !check_agy_cli_tail_settled(target_dir)
            {
                return Err("closure_unproven");
            }
        }
        SourceKind::Codex => return Err("unsupported_source"),
    }
    let meta = fs::symlink_metadata(target_dir).map_err(|_| "source_dir_missing")?;
    if meta.file_type().is_symlink()
        || !meta.file_type().is_dir()
        || meta.dev() != expected_dev
        || meta.ino() != expected_ino
    {
        return Err("path_fence_failed");
    }
    Ok(())
}

pub fn run_prune_with_deps(
    cfg: &Config,
    opts: &PruneOptions,
    backend: &mut dyn SearchBackend,
    store: &dyn ArchiveStore,
    credential: &PassphraseCredential,
    checker: &dyn ProcessChecker,
) -> Result<PruneReport, ArchiveError> {
    if opts.source_filter == Some(SourceKind::Codex) {
        return Err(ArchiveError::InvalidArgs(
            "prune does not support --source codex (use all|orca|agy-cli)".to_string(),
        ));
    }
    let effective_days = opts
        .older_than_days
        .unwrap_or(cfg.prune.default_older_than_days)
        .max(cfg.prune.min_older_than_days)
        .max(1);

    if opts.apply {
        let _ = reconcile_prune_pending(cfg, backend, opts.now_ms)?;
    }

    let current_root_id = store.root_id()?;
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for rec in backend.list_prune_pending()? {
        if opts.source_filter.is_some_and(|s| s != rec.source) || rec.source == SourceKind::Codex {
            continue;
        }
        if seen.insert(rec.session_id.clone()) {
            candidates.push(rec);
        }
    }
    for rec in backend.list_prune_candidates(i64::MAX, opts.source_filter)? {
        if seen.insert(rec.session_id.clone()) {
            candidates.push(rec);
        }
    }

    let staging_dir = cfg.staging_dir_path()?;
    let mut report = PruneReport {
        dry_run: !opts.apply,
        evaluated: 0,
        eligible: 0,
        pruned: 0,
        skipped: 0,
        reclaimed_bytes: 0,
        items: Vec::new(),
    };

    for rec in candidates {
        report.evaluated += 1;
        let note = continuity_note_for_record(&rec);
        let skip = |reason: &str, rep: &mut PruneReport| {
            rep.skipped += 1;
            rep.items.push(PruneItemReport {
                session_id: rec.session_id.clone(),
                source: rec.source,
                raw_id: rec.raw_id.clone(),
                action: "skipped".to_string(),
                skip_reason: Some(reason.to_string()),
                continuity_note: note.clone(),
                reclaimed_bytes: 0,
            });
        };

        // 1. Gate 1: Full cloud archive + key & root binding
        if rec.completeness != Completeness::Full || rec.source_snapshot.tree_unprunable {
            skip("archive_incomplete", &mut report);
            continue;
        }
        if !matches!(
            rec.lifecycle_state,
            LifecycleState::Archived | LifecycleState::PrunePending
        ) {
            skip("invalid_lifecycle_state", &mut report);
            continue;
        }
        if rec.archive_store_kind != "google_drive_stream"
            || store.store_kind() != "google_drive_stream"
        {
            skip("non_cloud_store", &mut report);
            continue;
        }
        if rec.archive_root_id != current_root_id || rec.credential_id != credential.credential_id {
            skip("store_or_key_mismatch", &mut report);
            continue;
        }

        // 2. Gate 2a: Metadata-only remote upload status check (no download)
        if !remote_confirmed(store, &rec.archive_rel_key) {
            skip("cloud_not_confirmed", &mut report);
            continue;
        }

        // 3. First-pass local pre-screen (Gates 3-6): eliminates all non-eligible sessions with ZERO network downloads!
        let (target_dir_1, dev_1, ino_1) =
            match evaluate_local_prune_gates(cfg, opts, &rec, effective_days, checker) {
                Ok(v) => v,
                Err(reason) => {
                    skip(reason, &mut report);
                    continue;
                }
            };

        if !opts.apply {
            report.eligible += 1;
            report.reclaimed_bytes = report
                .reclaimed_bytes
                .saturating_add(rec.local_source_bytes);
            report.items.push(PruneItemReport {
                session_id: rec.session_id.clone(),
                source: rec.source,
                raw_id: rec.raw_id.clone(),
                action: "would_prune".to_string(),
                skip_reason: None,
                continuity_note: note,
                reclaimed_bytes: rec.local_source_bytes,
            });
            continue;
        }

        // 4. Gate 2b (--apply): Fetch + full streaming authenticated decryption verify (guard cleans temp on ANY skip!)
        let (fetched, _) = match store.fetch_to_temp(
            &rec.archive_rel_key,
            &rec.archive_sha256,
            &staging_dir,
            true,
        ) {
            Ok(v) => v,
            Err(_) => {
                skip("remote_verify_failed", &mut report);
                continue;
            }
        };
        let _temp_guard = TempFileGuard::new(fetched.clone());
        let expected = ExpectedArchive {
            session_id: &rec.session_id,
            content_fingerprint: &rec.content_fingerprint,
            expected_archive_sha256: &rec.archive_sha256,
            expected_archive_bytes: rec.archive_bytes,
        };
        if verify_archive_file(&fetched, expected, credential, &cfg.packaging).is_err() {
            skip("remote_verify_failed", &mut report);
            continue;
        }

        // 5. Post-download second verification: remote status FIRST, then full local re-check + exact (path, dev, ino) match!
        if !remote_confirmed(store, &rec.archive_rel_key) {
            skip("cloud_not_confirmed", &mut report);
            continue;
        }
        let (target_dir_2, dev_2, ino_2) =
            match evaluate_local_prune_gates(cfg, opts, &rec, effective_days, checker) {
                Ok(v) => v,
                Err(reason) => {
                    skip(reason, &mut report);
                    continue;
                }
            };
        if target_dir_1 != target_dir_2 || dev_1 != dev_2 || ino_1 != ino_2 {
            skip("path_fence_failed", &mut report);
            continue;
        }

        // 6. Lightweight re-check immediately before `mark_prune_pending` -> two-phase nofollow deletion
        if let Err(reason) = pre_pending_lightweight_recheck(cfg, &rec, &target_dir_1, dev_1, ino_1)
        {
            skip(reason, &mut report);
            continue;
        }
        backend.mark_prune_pending(&rec.session_id)?;
        remove_tree_nofollow(&target_dir_1, dev_1, ino_1)?;
        match fs::symlink_metadata(&target_dir_1) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                backend.mark_pruned(&rec.session_id, opts.now_ms, rec.local_source_bytes)?;
                report.eligible += 1;
                report.pruned += 1;
                report.reclaimed_bytes = report
                    .reclaimed_bytes
                    .saturating_add(rec.local_source_bytes);
                report.items.push(PruneItemReport {
                    session_id: rec.session_id.clone(),
                    source: rec.source,
                    raw_id: rec.raw_id.clone(),
                    action: "pruned".to_string(),
                    skip_reason: None,
                    continuity_note: note,
                    reclaimed_bytes: rec.local_source_bytes,
                });
            }
            _ => {
                skip("removal_incomplete", &mut report);
            }
        }
    }

    Ok(report)
}
