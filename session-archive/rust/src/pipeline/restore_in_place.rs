use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::crypto_pack::{ArchiveManifest, PassphraseCredential, extract_archive_files_in_place};
use crate::fs_guard::{
    TempDirGuard, TempFileGuard, anchor_to_cwd, check_ancestors_no_symlink,
    create_exclusive_temp_dir, parent_dir_or_cwd, rename_dir_no_overwrite,
    resolve_canonical_with_tail,
};
use crate::model::{
    ArchiveError, ArchiveRecord, ArchiveStore, Completeness, ExcludedTreeDigest, ExpectedArchive,
    ExpectedRestoreIdentity, LifecycleState, ProcessChecker, SearchBackend, SourceFileStat,
    SourceKind, SourceSnapshot, TRUST_LABEL, UsageStatus, is_orca_conversation_db_rel_path,
    is_orca_resume_whitelist_rel_path, path_digest,
};
use crate::prune::{CHUNK_DEDUP_MIN_POLICY_VERSION, reconcile_prune_pending, rederive_target_dir};
use crate::source_local::{check_agy_cli_tail_settled, scan_agy_cli_deletion_tree_with_options};
use crate::source_orca::{
    LiveTreeScan, check_orca_db_live_status, is_redundant_log_chunk_path,
    scan_orca_deletion_tree_with_options,
};

use super::restore_doctor::RestoreReport;

#[derive(Debug, Clone)]
pub struct InPlaceRestoreOptions {
    pub session_id: String,
    pub passphrase_file: Option<PathBuf>,
    pub no_re_evict: bool,
    pub now_ms: i64,
}

fn verify_in_place_live_preconditions(
    cfg: &Config,
    rec: &ArchiveRecord,
    anchored_target: &Path,
    extra_files: &[PathBuf],
    tokens: &[String],
    checker: &dyn ProcessChecker,
) -> Result<(), ArchiveError> {
    match fs::symlink_metadata(anchored_target) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(ArchiveError::SafetyRefused(format!(
                "in-place restore target already exists (refusing overwrite): {}",
                anchored_target.display()
            )));
        }
        Err(e) => return Err(ArchiveError::RuntimeIo(e.to_string())),
    }

    if rec.source == SourceKind::Orca {
        let db_path = cfg.orca_db_path()?;
        let live = check_orca_db_live_status(&db_path, &rec.raw_id)?;
        if live.is_open_or_active {
            return Err(ArchiveError::SafetyRefused(format!(
                "orca session '{}' is currently open or active; close it before --in-place restore or use --out",
                rec.raw_id
            )));
        }
        if live.updated_at_ms != rec.source_snapshot.updated_at_ms
            || live.journal_row_count != rec.source_snapshot.journal_row_count
            || live.journal_max_seq != rec.source_snapshot.journal_max_seq
        {
            return Err(ArchiveError::SafetyRefused(format!(
                "orca main DB journal baseline drifted since archive for '{}'; run `sync` or use --out instead",
                rec.raw_id
            )));
        }
    }

    match checker.check_restore_target_in_use(anchored_target, extra_files, tokens) {
        UsageStatus::Free => Ok(()),
        UsageStatus::InUse(msg) => Err(ArchiveError::SafetyRefused(format!(
            "restore target is currently in use: {msg}"
        ))),
        UsageStatus::Unknown(msg) => Err(ArchiveError::SafetyRefused(format!(
            "cannot prove restore target is idle (fail-closed): {msg}"
        ))),
    }
}

pub(super) fn validate_in_place_manifest_and_layout(
    rec: &ArchiveRecord,
    manifest: &ArchiveManifest,
) -> Result<(), ArchiveError> {
    if manifest.completeness != Completeness::Full {
        return Err(ArchiveError::SafetyRefused(format!(
            "archive '{}' completeness is '{}' (expected full for --in-place)",
            rec.session_id,
            manifest.completeness.as_str()
        )));
    }
    if manifest.source != rec.source || manifest.raw_id != rec.raw_id {
        return Err(ArchiveError::IntegrityViolation(format!(
            "manifest source/raw_id mismatch for '{}'",
            rec.session_id
        )));
    }
    match rec.source {
        SourceKind::Orca => {
            if !manifest.has_orca_resume_state {
                return Err(ArchiveError::SafetyRefused(format!(
                    "archive '{}' does not include Orca conversations/*.db resume state; use --out instead",
                    rec.session_id
                )));
            }
            let mut has_conv_db = false;
            for item in &manifest.included_files {
                let is_brain = item.rel_path.starts_with("brain/") && !item.is_resume_state;
                let is_resume =
                    is_orca_resume_whitelist_rel_path(&item.rel_path) && item.is_resume_state;
                if !(is_brain || is_resume) {
                    return Err(ArchiveError::IntegrityViolation(format!(
                        "disallowed file in Orca in-place archive: '{}'",
                        item.rel_path
                    )));
                }
                if is_orca_conversation_db_rel_path(&item.rel_path) {
                    has_conv_db = true;
                }
            }
            if !has_conv_db {
                return Err(ArchiveError::SafetyRefused(format!(
                    "archive '{}' is missing conversations/<name>.db required for Orca --in-place restore",
                    rec.session_id
                )));
            }
        }
        SourceKind::AgyCli => {
            for item in &manifest.included_files {
                if item.is_resume_state || item.rel_path.starts_with("conversations/") {
                    return Err(ArchiveError::IntegrityViolation(format!(
                        "disallowed file in agy-cli in-place archive: '{}'",
                        item.rel_path
                    )));
                }
            }
        }
        SourceKind::Codex => {
            return Err(ArchiveError::InvalidArgs(
                "restore --in-place is not supported for codex sessions".to_string(),
            ));
        }
    }
    Ok(())
}

pub(super) fn verify_files_and_excluded_bijection(
    manifest: &ArchiveManifest,
    files: &[SourceFileStat],
    excluded_entries: &[ExcludedTreeDigest],
) -> Result<(), ArchiveError> {
    if files.len().saturating_add(excluded_entries.len()) != manifest.included_files.len() {
        return Err(ArchiveError::IntegrityViolation(format!(
            "extracted file count mismatch: files={}, excluded={}, manifest={}",
            files.len(),
            excluded_entries.len(),
            manifest.included_files.len()
        )));
    }

    let mut manifest_map: HashMap<&str, (u64, &str)> =
        HashMap::with_capacity(manifest.included_files.len());
    for item in &manifest.included_files {
        if manifest_map
            .insert(item.rel_path.as_str(), (item.bytes, item.sha256.as_str()))
            .is_some()
        {
            return Err(ArchiveError::IntegrityViolation(format!(
                "duplicate rel_path in manifest: {}",
                item.rel_path
            )));
        }
    }

    let mut matched_paths: HashSet<&str> = HashSet::with_capacity(files.len());
    for sf in files {
        let Some(&(exp_bytes, exp_sha)) = manifest_map.get(sf.rel_path.as_str()) else {
            return Err(ArchiveError::IntegrityViolation(format!(
                "unexpected extracted file not in manifest: {}",
                sf.rel_path
            )));
        };
        if sf.size != exp_bytes || sf.raw_sha256 != exp_sha {
            return Err(ArchiveError::IntegrityViolation(format!(
                "extracted file digest mismatch for {}",
                sf.rel_path
            )));
        }
        matched_paths.insert(sf.rel_path.as_str());
    }

    let mut excluded_map: HashMap<&str, (u64, &str)> =
        HashMap::with_capacity(excluded_entries.len());
    for ex in excluded_entries {
        if ex.kind != "file" {
            return Err(ArchiveError::IntegrityViolation(format!(
                "unexpected non-file excluded entry in extracted dir: {}",
                ex.kind
            )));
        }
        if excluded_map
            .insert(ex.path_sha256.as_str(), (ex.size, ex.raw_sha256.as_str()))
            .is_some()
        {
            return Err(ArchiveError::IntegrityViolation(
                "duplicate excluded entry digest in extracted dir".to_string(),
            ));
        }
    }

    for item in &manifest.included_files {
        if matched_paths.contains(item.rel_path.as_str()) {
            continue;
        }
        if !is_redundant_log_chunk_path(&item.rel_path) {
            return Err(ArchiveError::IntegrityViolation(format!(
                "manifest file missing from extracted scan: {}",
                item.rel_path
            )));
        }
        let digest = path_digest(&item.rel_path);
        let Some((ex_size, ex_sha)) = excluded_map.remove(digest.as_str()) else {
            return Err(ArchiveError::IntegrityViolation(format!(
                "redundant chunk missing from extracted excluded_entries: {}",
                item.rel_path
            )));
        };
        if ex_size != item.bytes || ex_sha != item.sha256 {
            return Err(ArchiveError::IntegrityViolation(format!(
                "redundant chunk digest mismatch for {}",
                item.rel_path
            )));
        }
    }

    if !excluded_map.is_empty() {
        return Err(ArchiveError::IntegrityViolation(
            "unexpected extra excluded entries remained after bijection check".to_string(),
        ));
    }
    Ok(())
}

fn verify_extracted_scan_bijection(
    manifest: &ArchiveManifest,
    scan: &LiveTreeScan,
) -> Result<(), ArchiveError> {
    if scan.tree_unprunable || scan.has_brain_symlinks || scan.has_unknown_brain_files {
        return Err(ArchiveError::IntegrityViolation(
            "extracted in-place directory failed tree safety scan".to_string(),
        ));
    }
    if scan.excluded_entries.len() != scan.redundant_chunk_count {
        return Err(ArchiveError::IntegrityViolation(format!(
            "extracted excluded count mismatch: redundant={}, excluded={}",
            scan.redundant_chunk_count,
            scan.excluded_entries.len()
        )));
    }
    verify_files_and_excluded_bijection(manifest, &scan.files, &scan.excluded_entries)
}

pub fn run_restore_in_place_with_deps(
    cfg: &Config,
    opts: &InPlaceRestoreOptions,
    backend: &mut dyn SearchBackend,
    store: &dyn ArchiveStore,
    credential: &PassphraseCredential,
    checker: &dyn ProcessChecker,
) -> Result<RestoreReport, ArchiveError> {
    run_restore_in_place_with_after_publish_hook(
        cfg, opts, backend, store, credential, checker, None,
    )
}

#[doc(hidden)]
pub fn run_restore_in_place_with_after_publish_hook(
    cfg: &Config,
    opts: &InPlaceRestoreOptions,
    backend: &mut dyn SearchBackend,
    store: &dyn ArchiveStore,
    credential: &PassphraseCredential,
    checker: &dyn ProcessChecker,
    on_after_publish_before_index: Option<&dyn Fn(&Path)>,
) -> Result<RestoreReport, ArchiveError> {
    if opts.no_re_evict {
        return Err(ArchiveError::InvalidArgs(
            "--no-re-evict cannot be combined with --in-place".to_string(),
        ));
    }

    // 1. Reconcile any missing-dir PrunePending inside exclusive lock before inspecting record
    let _ = reconcile_prune_pending(cfg, backend, opts.now_ms)?;

    let detail = backend
        .get_session(&opts.session_id, None, 1)?
        .ok_or_else(|| {
            ArchiveError::SessionNotFound(format!(
                "session '{}' not found in index",
                opts.session_id
            ))
        })?;
    let rec = detail.record;

    if rec.source == SourceKind::Codex {
        return Err(ArchiveError::InvalidArgs(
            "restore --in-place is not supported for codex sessions".to_string(),
        ));
    }
    if rec.lifecycle_state == LifecycleState::PrunePending {
        return Err(ArchiveError::SafetyRefused(format!(
            "session '{}' is still in prune_pending state with an existing directory; finish prune or inspect before --in-place restore",
            rec.session_id
        )));
    }
    if rec.completeness != Completeness::Full {
        return Err(ArchiveError::SafetyRefused(format!(
            "session '{}' completeness is '{}' (only full archives support --in-place restore)",
            rec.session_id,
            rec.completeness.as_str()
        )));
    }

    // 2. Re-derive and fence target path
    let (target_dir, extra_files, tokens) = rederive_target_dir(cfg, rec.source, &rec.raw_id)?;
    let anchored_target = anchor_to_cwd(&target_dir)?;
    check_ancestors_no_symlink(&anchored_target)?;
    let resolved_target = resolve_canonical_with_tail(&anchored_target)?;
    let forbidden_roots = [
        store.archive_dir().to_path_buf(),
        cfg.archive_dir_path()?,
        cfg.local_archive_dir_path()?,
    ];
    for forbidden in &forbidden_roots {
        let resolved_forbidden = resolve_canonical_with_tail(forbidden)?;
        if resolved_target == resolved_forbidden || resolved_target.starts_with(&resolved_forbidden)
        {
            return Err(ArchiveError::SafetyRefused(
                "in-place restore target must not point inside archive_dir or local_archive_dir"
                    .to_string(),
            ));
        }
    }

    // 3. Pre-download live check & Orca DB baseline gate (zero network traffic on refusal)
    verify_in_place_live_preconditions(
        cfg,
        &rec,
        &anchored_target,
        &extra_files,
        &tokens,
        checker,
    )?;

    // 4. Fetch ciphertext to local staging dir and enforce mandatory cloud re-eviction
    let staging_dir = cfg.staging_dir_path()?;
    let (temp_archive, actually_re_evicted) = if rec.archive_store_kind == "google_drive_stream" {
        if store.store_kind() != "google_drive_stream" {
            return Err(ArchiveError::SafetyRefused(format!(
                "cloud archive '{}' requires google_drive_stream store for --in-place restore (got '{}')",
                rec.session_id,
                store.store_kind()
            )));
        }
        let (tmp, re_evicted) = store.fetch_to_temp(
            &rec.archive_rel_key,
            &rec.archive_sha256,
            &staging_dir,
            true,
        )?;
        let mut temp_guard = TempFileGuard::new(tmp.clone());
        if !re_evicted {
            return Err(ArchiveError::SafetyRefused(format!(
                "cloud file re-eviction did not succeed for '{}'; refusing to decrypt or publish in-place",
                rec.session_id
            )));
        }
        temp_guard.disarm();
        (tmp, true)
    } else {
        let (tmp, _) = store.fetch_to_temp(
            &rec.archive_rel_key,
            &rec.archive_sha256,
            &staging_dir,
            false,
        )?;
        (tmp, false)
    };
    let _archive_guard = TempFileGuard::new(temp_archive.clone());

    let expected = ExpectedArchive {
        session_id: &rec.session_id,
        content_fingerprint: &rec.content_fingerprint,
        expected_archive_sha256: &rec.archive_sha256,
        expected_archive_bytes: rec.archive_bytes,
    };

    // 5. Extract files/* to private sibling temp dir, verify manifest/layout, precompute snapshot
    let parent = parent_dir_or_cwd(&anchored_target)?;
    let tmp_dir = create_exclusive_temp_dir(&parent, ".sa-inplace")?;
    let mut tmp_guard = TempDirGuard::new(tmp_dir.clone());

    let extracted = extract_archive_files_in_place(
        &temp_archive,
        expected,
        credential,
        &cfg.packaging,
        &tmp_dir,
    )?;
    validate_in_place_manifest_and_layout(&rec, &extracted.manifest)?;

    let scan = match rec.source {
        SourceKind::Orca => scan_orca_deletion_tree_with_options(&tmp_dir, true, true)?,
        SourceKind::AgyCli => {
            let classify_chunks = rec.policy_version >= CHUNK_DEDUP_MIN_POLICY_VERSION;
            let s = scan_agy_cli_deletion_tree_with_options(&tmp_dir, classify_chunks)?;
            if !check_agy_cli_tail_settled(&tmp_dir) {
                return Err(ArchiveError::SafetyRefused(format!(
                    "extracted agy-cli session '{}' failed settled-tail check",
                    rec.session_id
                )));
            }
            s
        }
        SourceKind::Codex => unreachable!(),
    };
    verify_extracted_scan_bijection(&extracted.manifest, &scan)?;

    let precomputed_bytes: u64 = extracted
        .manifest
        .included_files
        .iter()
        .map(|f| f.bytes)
        .fold(0u64, u64::saturating_add);
    let precomputed_snapshot = SourceSnapshot {
        source_dir_exists: true,
        tree_unprunable: false,
        max_tree_mtime_ms: scan.max_mtime_ms,
        updated_at_ms: rec.source_snapshot.updated_at_ms,
        journal_row_count: rec.source_snapshot.journal_row_count,
        journal_max_seq: rec.source_snapshot.journal_max_seq,
        agy_tail_settled: rec.source == SourceKind::AgyCli,
        files: scan.files,
        excluded_entries: scan.excluded_entries,
    };

    // 6. Mandatory second live check immediately before exclusive atomic rename
    let pre_publish_recheck = || -> Result<(), ArchiveError> {
        verify_in_place_live_preconditions(
            cfg,
            &rec,
            &anchored_target,
            &extra_files,
            &tokens,
            checker,
        )
    };
    pre_publish_recheck()?;

    // 7. Exclusive atomic publish + conditional index commit (NEVER delete published dir on DB err)
    rename_dir_no_overwrite(&tmp_dir, &anchored_target)?;
    tmp_guard.disarm();

    if let Some(hook) = on_after_publish_before_index {
        hook(&anchored_target);
    }

    if let Err(err) = backend.mark_restored_in_place(
        &rec.session_id,
        ExpectedRestoreIdentity {
            archive_rel_key: &rec.archive_rel_key,
            archive_sha256: &rec.archive_sha256,
            content_fingerprint: &rec.content_fingerprint,
        },
        precomputed_bytes,
        &precomputed_snapshot,
        opts.now_ms,
    ) {
        return Err(err.with_context_note(&format!(
            "directory was restored in-place to '{}' and preserved intact, but local index was not updated; run `session-archive sync --session {}` to reconcile index state",
            anchored_target.display(),
            rec.session_id
        )));
    }

    Ok(RestoreReport {
        trust: TRUST_LABEL.to_string(),
        session_id: rec.session_id,
        verify_only: false,
        in_place: true,
        out_dir: Some(anchored_target.to_string_lossy().into_owned()),
        archive_rel_key: rec.archive_rel_key,
        archive_sha256: extracted.verify.archive_sha256,
        unpacked_bytes: extracted.verify.unpacked_bytes,
        file_count: extracted.verify.file_count,
        media_count: extracted.verify.media_count,
        re_evicted: actually_re_evicted,
    })
}
