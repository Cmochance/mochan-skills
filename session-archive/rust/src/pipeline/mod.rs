mod restore_doctor;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::crypto_pack::{PassphraseCredential, pack_session};
use crate::fs_guard::TempFileGuard;
use crate::model::{
    ArchiveError, ArchiveRecord, ArchiveStore, Completeness, LifecycleState, POLICY_VERSION,
    PackInput, SearchBackend, SessionCandidate, SessionSource, SourceFilter, SourceKind,
};
use crate::prune::reconcile_prune_pending;
use crate::source_local::{AgyCliSource, CodexSource};
use crate::source_orca::OrcaSource;

pub use restore_doctor::{
    DoctorCheck, DoctorReport, RestoreOptions, RestoreReport, run_doctor, run_restore_with_deps,
};

#[derive(Debug, Clone)]
pub struct SyncOptions {
    pub source: Option<SourceKind>,
    pub session: Option<String>,
    pub older_than_days: Option<u64>,
    pub include_open: bool,
    pub no_cloud: bool,
    pub no_evict: bool,
    pub upload_timeout_secs: Option<u64>,
    pub limit: Option<usize>,
    pub dry_run: bool,
    pub now_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncItemResult {
    pub session_id: String,
    pub source: SourceKind,
    pub status: String,
    pub completeness: Option<String>,
    pub archive_rel_key: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncReport {
    pub dry_run: bool,
    pub synced: usize,
    pub unchanged: usize,
    pub summary_refreshed: usize,
    pub skipped: usize,
    pub items: Vec<SyncItemResult>,
}

fn build_sources(
    cfg: &Config,
    source_filter: Option<SourceKind>,
) -> Result<Vec<Box<dyn SessionSource>>, ArchiveError> {
    let mut list: Vec<Box<dyn SessionSource>> = Vec::new();
    let want = |k: SourceKind| source_filter.is_none() || source_filter == Some(k);
    if want(SourceKind::Orca) {
        list.push(Box::new(OrcaSource::new(
            cfg.orca_db_path()?,
            cfg.orca_agy_sessions_dir_path()?,
        )));
    }
    if want(SourceKind::AgyCli) {
        list.push(Box::new(AgyCliSource::new(cfg.agy_cli_dir_path()?)));
    }
    if want(SourceKind::Codex) {
        list.push(Box::new(CodexSource::new(cfg.codex_sessions_dir_path()?)));
    }
    Ok(list)
}

pub fn run_sync_with_deps(
    cfg: &Config,
    opts: &SyncOptions,
    backend: &mut dyn SearchBackend,
    store: &dyn ArchiveStore,
    credential: &PassphraseCredential,
) -> Result<SyncReport, ArchiveError> {
    if !opts.dry_run {
        let _ = reconcile_prune_pending(cfg, backend, opts.now_ms)?;
    }

    let store_kind = store.store_kind();
    let root_id = store.root_id()?;
    let staging_dir = cfg.staging_dir_path()?;
    let sources = build_sources(cfg, opts.source)?;

    let filter = SourceFilter {
        include_open: opts.include_open || opts.session.is_some(),
        older_than_days: if opts.session.is_some() {
            None
        } else {
            opts.older_than_days
        },
        now_ms: opts.now_ms,
    };

    let mut all_candidates: Vec<(usize, SessionCandidate)> = Vec::new();
    for (idx, src) in sources.iter().enumerate() {
        for cand in src.scan_candidates(&filter)? {
            all_candidates.push((idx, cand));
        }
    }

    if let Some(target_id) = opts.session.as_deref() {
        let exact: Vec<_> = all_candidates
            .iter()
            .filter(|(_, c)| c.session_id == target_id)
            .cloned()
            .collect();
        if !exact.is_empty() {
            all_candidates = exact;
        } else {
            let by_raw: Vec<_> = all_candidates
                .iter()
                .filter(|(_, c)| c.raw_id == target_id)
                .cloned()
                .collect();
            match by_raw.len() {
                0 => {
                    return Err(ArchiveError::SessionNotFound(format!(
                        "session '{target_id}' not found in enabled sources"
                    )));
                }
                1 => all_candidates = by_raw,
                _ => {
                    let ids: Vec<_> = by_raw.iter().map(|(_, c)| c.session_id.as_str()).collect();
                    return Err(ArchiveError::InvalidArgs(format!(
                        "ambiguous --session '{target_id}' matches: {}",
                        ids.join(", ")
                    )));
                }
            }
        }
    }

    if let Some(limit) = opts.limit {
        all_candidates.truncate(limit);
    }

    let mut report = SyncReport {
        dry_run: opts.dry_run,
        synced: 0,
        unchanged: 0,
        summary_refreshed: 0,
        skipped: 0,
        items: Vec::new(),
    };

    for (src_idx, cand) in all_candidates {
        let existing = backend.get_record_exact(&cand.session_id)?;

        if let Some(ref ex) = existing
            && ex.lifecycle_state == LifecycleState::PrunePending
            && cand.local_path.as_ref().is_some_and(|p| p.exists())
        {
            report.skipped += 1;
            report.items.push(SyncItemResult {
                session_id: cand.session_id.clone(),
                source: cand.source,
                status: "skipped_prune_pending".to_string(),
                completeness: Some(ex.completeness.as_str().to_string()),
                archive_rel_key: Some(ex.archive_rel_key.clone()),
                message: Some(
                    "previous prune did not finish; re-run `prune --apply` or `restore` instead of repacking partial directory".to_string(),
                ),
            });
            continue;
        }

        if let Some(ref ex) = existing
            && opts.no_cloud
            && ex.archive_store_kind == "google_drive_stream"
        {
            report.skipped += 1;
            report.items.push(SyncItemResult {
                session_id: cand.session_id.clone(),
                source: cand.source,
                status: "skipped_preserve_cloud".to_string(),
                completeness: Some(ex.completeness.as_str().to_string()),
                archive_rel_key: Some(ex.archive_rel_key.clone()),
                message: Some(
                    "refusing --no-cloud overwrite of committed google_drive_stream record"
                        .to_string(),
                ),
            });
            continue;
        }

        let extracted = sources[src_idx].extract_session(&cand, &cfg.packaging)?;
        let meta = &extracted.meta;

        let pruned_dir_reappeared = existing.as_ref().is_some_and(|ex| {
            ex.lifecycle_state == LifecycleState::Pruned && meta.source_snapshot.source_dir_exists
        });

        if let Some(ref ex) = existing
            && ex.completeness == Completeness::Full
            && meta.completeness != Completeness::Full
        {
            if meta.completeness == Completeness::SummaryOnly {
                if !opts.dry_run
                    && (meta.title != ex.title
                        || meta.updated_at_ms != ex.summary_synced_updated_at_ms)
                {
                    backend.update_summary_only_preserving_archive(
                        meta,
                        &extracted.chunks,
                        opts.now_ms,
                    )?;
                    report.summary_refreshed += 1;
                    report.items.push(SyncItemResult {
                        session_id: meta.session_id.clone(),
                        source: meta.source,
                        status: "summary_refreshed".to_string(),
                        completeness: Some(ex.completeness.as_str().to_string()),
                        archive_rel_key: Some(ex.archive_rel_key.clone()),
                        message: Some(
                            "preserved existing full archive & content_fingerprint while refreshing summary index".to_string(),
                        ),
                    });
                } else {
                    report.unchanged += 1;
                    report.items.push(SyncItemResult {
                        session_id: meta.session_id.clone(),
                        source: meta.source,
                        status: "unchanged".to_string(),
                        completeness: Some(ex.completeness.as_str().to_string()),
                        archive_rel_key: Some(ex.archive_rel_key.clone()),
                        message: None,
                    });
                }
            } else {
                report.skipped += 1;
                report.items.push(SyncItemResult {
                    session_id: meta.session_id.clone(),
                    source: meta.source,
                    status: "skipped_refuse_downgrade".to_string(),
                    completeness: Some(ex.completeness.as_str().to_string()),
                    archive_rel_key: Some(ex.archive_rel_key.clone()),
                    message: Some(
                        "refusing to downgrade committed full archive to incomplete_capped"
                            .to_string(),
                    ),
                });
            }
            continue;
        }

        if extracted.header_exceeds_limit {
            report.skipped += 1;
            report.items.push(SyncItemResult {
                session_id: meta.session_id.clone(),
                source: meta.source,
                status: "skipped_oversized_header".to_string(),
                completeness: Some(meta.completeness.as_str().to_string()),
                archive_rel_key: existing.as_ref().map(|e| e.archive_rel_key.clone()),
                message: Some(
                    "empty manifest+ndjson header exceeds max_archive_unpacked_mib; skipped preserving existing record".to_string(),
                ),
            });
            continue;
        }

        if !pruned_dir_reappeared
            && let Some(ref ex) = existing
            && ex.lifecycle_state == LifecycleState::Archived
            && ex.completeness == meta.completeness
            && ex.content_fingerprint == meta.content_fingerprint
            && ex.policy_version == POLICY_VERSION
            && ex.credential_id == credential.credential_id
            && ex.archive_store_kind == store_kind
            && ex.archive_root_id == root_id
            && (store_kind != "google_drive_stream" || ex.cloud_uploaded)
        {
            let snap_changed = ex.source_snapshot != meta.source_snapshot
                || ex.is_open_at_sync != meta.is_open_or_active
                || ex.local_source_bytes != meta.local_source_bytes;
            if snap_changed {
                if !opts.dry_run {
                    backend.refresh_source_snapshot_preserving_archive(
                        &meta.session_id,
                        meta.is_open_or_active,
                        meta.local_source_bytes,
                        &meta.source_snapshot,
                        opts.now_ms,
                    )?;
                }
                report.summary_refreshed += 1;
                report.items.push(SyncItemResult {
                    session_id: meta.session_id.clone(),
                    source: meta.source,
                    status: if opts.dry_run {
                        "would_refresh_snapshot".to_string()
                    } else {
                        "snapshot_refreshed".to_string()
                    },
                    completeness: Some(ex.completeness.as_str().to_string()),
                    archive_rel_key: Some(ex.archive_rel_key.clone()),
                    message: Some(
                        "refreshed source_snapshot in-place while preserving existing encrypted archive".to_string(),
                    ),
                });
            } else {
                report.unchanged += 1;
                report.items.push(SyncItemResult {
                    session_id: meta.session_id.clone(),
                    source: meta.source,
                    status: "unchanged".to_string(),
                    completeness: Some(ex.completeness.as_str().to_string()),
                    archive_rel_key: Some(ex.archive_rel_key.clone()),
                    message: None,
                });
            }
            continue;
        }

        if opts.dry_run {
            report.synced += 1;
            report.items.push(SyncItemResult {
                session_id: meta.session_id.clone(),
                source: meta.source,
                status: "would_sync".to_string(),
                completeness: Some(meta.completeness.as_str().to_string()),
                archive_rel_key: None,
                message: None,
            });
            continue;
        }

        let artifact = pack_session(
            PackInput {
                meta,
                chunks: &extracted.chunks,
                prepared_files: &extracted.prepared_files,
                excluded_reasons: &extracted.excluded_reasons,
                policy_version: POLICY_VERSION,
                packaging: &cfg.packaging,
            },
            credential,
            &staging_dir,
        )?;
        let _staged_guard = TempFileGuard::new(artifact.staged_path.clone());

        let receipt = store.put_staged(
            &artifact.staged_path,
            &artifact.archive_rel_key,
            &artifact.archive_sha256,
        )?;

        let lifecycle = if pruned_dir_reappeared && meta.completeness != Completeness::Full {
            LifecycleState::Pruned
        } else {
            LifecycleState::Archived
        };

        let record = ArchiveRecord {
            session_id: meta.session_id.clone(),
            source: meta.source,
            raw_id: meta.raw_id.clone(),
            provider: meta.provider.clone(),
            title: meta.title.clone(),
            workspace: meta.workspace.clone(),
            workspace_path_known: meta.workspace_path_known,
            created_at_ms: meta.created_at_ms,
            updated_at_ms: meta.updated_at_ms,
            summary_synced_updated_at_ms: meta.updated_at_ms,
            is_open_at_sync: meta.is_open_or_active,
            content_fingerprint: meta.content_fingerprint.clone(),
            completeness: meta.completeness,
            lifecycle_state: lifecycle,
            policy_version: POLICY_VERSION,
            credential_id: credential.credential_id.clone(),
            chunk_count: extracted.chunks.len(),
            redaction_count: meta.redaction_count,
            archive_rel_key: receipt.rel_key.clone(),
            archive_sha256: receipt.sha256,
            archive_bytes: receipt.bytes,
            archive_store_kind: store_kind.to_string(),
            archive_root_id: root_id.clone(),
            cloud_uploaded: receipt.cloud_uploaded,
            cloud_evicted: receipt.cloud_evicted,
            local_source_bytes: meta.local_source_bytes,
            local_pruned_at_ms: None,
            synced_at_ms: opts.now_ms,
            source_snapshot: meta.source_snapshot.clone(),
        };

        backend.commit_synced_session(meta, &extracted.chunks, &record)?;
        report.synced += 1;
        report.items.push(SyncItemResult {
            session_id: meta.session_id.clone(),
            source: meta.source,
            status: "synced".to_string(),
            completeness: Some(meta.completeness.as_str().to_string()),
            archive_rel_key: Some(receipt.rel_key),
            message: None,
        });
    }

    Ok(report)
}
