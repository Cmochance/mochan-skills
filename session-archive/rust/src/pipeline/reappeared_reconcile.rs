use std::path::Path;

use crate::config::Config;
use crate::crypto_pack::{PassphraseCredential, verify_archive_and_manifest};
use crate::fs_guard::TempFileGuard;
use crate::model::{
    ArchiveError, ArchiveRecord, ArchiveStore, Completeness, ExpectedArchive,
    ExpectedRestoreIdentity, ExtractedSession, POLICY_VERSION, SearchBackend, SessionMeta,
    SourceFileStat, SourceKind, SourceSnapshot, is_orca_conversation_db_rel_path, path_digest,
};

use super::restore_in_place::{
    validate_in_place_manifest_and_layout, verify_files_and_excluded_bijection,
};
use super::{SyncItemResult, SyncOptions, SyncReport};

fn snapshot_files_content_eq(a: &[SourceFileStat], b: &[SourceFileStat]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut sa: Vec<(&str, u64, &str)> = a
        .iter()
        .map(|f| (f.rel_path.as_str(), f.size, f.raw_sha256.as_str()))
        .collect();
    let mut sb: Vec<(&str, u64, &str)> = b
        .iter()
        .map(|f| (f.rel_path.as_str(), f.size, f.raw_sha256.as_str()))
        .collect();
    sa.sort_unstable_by_key(|x| x.0);
    sb.sort_unstable_by_key(|x| x.0);
    sa == sb
}

fn has_non_empty_included_db_companion(snap: &SourceSnapshot) -> bool {
    for f in &snap.files {
        if !(is_orca_conversation_db_rel_path(&f.rel_path)
            || f.rel_path == "conversation_summaries.db")
        {
            continue;
        }
        let wal_digest = path_digest(&format!("{}-wal", f.rel_path));
        let jrn_digest = path_digest(&format!("{}-journal", f.rel_path));
        if snap.excluded_entries.iter().any(|e| {
            e.kind == "file"
                && e.size > 0
                && (e.path_sha256 == wal_digest || e.path_sha256 == jrn_digest)
        }) {
            return true;
        }
    }
    false
}

pub(super) fn is_restored_snapshot_archive_equivalent(
    ex: &ArchiveRecord,
    meta: &SessionMeta,
) -> bool {
    if ex.completeness != Completeness::Full
        || meta.completeness != Completeness::Full
        || !ex.source_snapshot.source_dir_exists
        || !meta.source_snapshot.source_dir_exists
        || ex.source_snapshot.tree_unprunable
        || meta.source_snapshot.tree_unprunable
        || !snapshot_files_content_eq(&ex.source_snapshot.files, &meta.source_snapshot.files)
    {
        return false;
    }
    match ex.source {
        SourceKind::Orca => {
            meta.title == ex.title
                && meta.workspace == ex.workspace
                && meta.workspace_path_known == ex.workspace_path_known
                && meta.updated_at_ms == ex.updated_at_ms
                && meta.source_snapshot.updated_at_ms == ex.source_snapshot.updated_at_ms
                && meta.source_snapshot.journal_row_count == ex.source_snapshot.journal_row_count
                && meta.source_snapshot.journal_max_seq == ex.source_snapshot.journal_max_seq
                && !has_non_empty_included_db_companion(&ex.source_snapshot)
                && !has_non_empty_included_db_companion(&meta.source_snapshot)
        }
        SourceKind::AgyCli => {
            ex.source_snapshot.agy_tail_settled
                && meta.source_snapshot.agy_tail_settled
                && meta.title == ex.title
        }
        SourceKind::Codex => false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_reconcile_reappeared_pruned_dir(
    cfg: &Config,
    opts: &SyncOptions,
    ex: &ArchiveRecord,
    extracted: &mut ExtractedSession,
    store: &dyn ArchiveStore,
    credential: &PassphraseCredential,
    backend: &mut dyn SearchBackend,
    staging_dir: &Path,
    store_kind: &str,
    root_id: &str,
    report: &mut SyncReport,
) -> Result<bool, ArchiveError> {
    if !matches!(ex.source, SourceKind::Orca | SourceKind::AgyCli)
        || extracted.meta.is_open_or_active
        || ex.completeness != Completeness::Full
        || extracted.meta.completeness != Completeness::Full
        || extracted.meta.source_snapshot.tree_unprunable
        || ex.policy_version != POLICY_VERSION
        || ex.credential_id != credential.credential_id
        || ex.archive_store_kind != store_kind
        || ex.archive_root_id != root_id
    {
        return Ok(false);
    }

    let source_meta_ok = match ex.source {
        SourceKind::Orca => {
            extracted.meta.title == ex.title
                && extracted.meta.workspace == ex.workspace
                && extracted.meta.workspace_path_known == ex.workspace_path_known
                && extracted.meta.updated_at_ms == ex.updated_at_ms
                && extracted.meta.source_snapshot.updated_at_ms == ex.source_snapshot.updated_at_ms
                && extracted.meta.source_snapshot.journal_row_count
                    == ex.source_snapshot.journal_row_count
                && extracted.meta.source_snapshot.journal_max_seq
                    == ex.source_snapshot.journal_max_seq
                && !has_non_empty_included_db_companion(&extracted.meta.source_snapshot)
        }
        SourceKind::AgyCli => {
            extracted.meta.source_snapshot.agy_tail_settled && extracted.meta.title == ex.title
        }
        SourceKind::Codex => false,
    };
    if !source_meta_ok {
        return Ok(false);
    }

    // Zero remote queries or downloads during cloud --dry-run (fall back conservatively to would_sync)
    if opts.dry_run && store_kind == "google_drive_stream" {
        return Ok(false);
    }

    if store_kind == "google_drive_stream" {
        if !ex.cloud_uploaded {
            return Ok(false);
        }
        let Ok(remote) = store.query_remote_status(&ex.archive_rel_key) else {
            return Ok(false);
        };
        if !(remote.exists
            && remote.is_ubiquitous
            && remote.is_uploaded
            && !remote.is_uploading
            && !remote.has_upload_error)
        {
            return Ok(false);
        }
    }

    let re_evict = store_kind == "google_drive_stream"
        && cfg.archive_store.evict_after_upload
        && !opts.no_evict;
    let Ok((temp_archive, _)) = store.fetch_to_temp(
        &ex.archive_rel_key,
        &ex.archive_sha256,
        staging_dir,
        re_evict,
    ) else {
        return Ok(false);
    };
    let _temp_guard = TempFileGuard::new(temp_archive.clone());

    let expected = ExpectedArchive {
        session_id: &ex.session_id,
        content_fingerprint: &ex.content_fingerprint,
        expected_archive_sha256: &ex.archive_sha256,
        expected_archive_bytes: ex.archive_bytes,
    };
    let Ok(verified) =
        verify_archive_and_manifest(&temp_archive, expected, credential, &cfg.packaging)
    else {
        return Ok(false);
    };
    if validate_in_place_manifest_and_layout(ex, &verified.manifest).is_err() {
        return Ok(false);
    }
    if verify_files_and_excluded_bijection(
        &verified.manifest,
        &extracted.meta.source_snapshot.files,
        &extracted.meta.source_snapshot.excluded_entries,
    )
    .is_err()
    {
        return Ok(false);
    }

    // All verifications succeeded: now align historical timestamps and commit conditional update
    extracted.meta.created_at_ms = ex.created_at_ms;
    extracted.meta.updated_at_ms = ex.updated_at_ms;
    extracted.meta.source_snapshot.updated_at_ms = ex.source_snapshot.updated_at_ms;

    if !opts.dry_run {
        backend.mark_restored_in_place(
            &ex.session_id,
            ExpectedRestoreIdentity {
                archive_rel_key: &ex.archive_rel_key,
                archive_sha256: &ex.archive_sha256,
                content_fingerprint: &ex.content_fingerprint,
            },
            extracted.meta.local_source_bytes,
            &extracted.meta.source_snapshot,
            opts.now_ms,
        )?;
    }

    report.summary_refreshed += 1;
    report.items.push(SyncItemResult {
        session_id: ex.session_id.clone(),
        source: ex.source,
        status: if opts.dry_run {
            "would_refresh_snapshot".to_string()
        } else {
            "snapshot_refreshed".to_string()
        },
        completeness: Some(ex.completeness.as_str().to_string()),
        archive_rel_key: Some(ex.archive_rel_key.clone()),
        message: Some(
            "reconciled reappeared pruned directory against verified existing archive without re-upload"
                .to_string(),
        ),
    });
    Ok(true)
}
