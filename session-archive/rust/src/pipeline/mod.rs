mod batch_upload;
mod reappeared_reconcile;
mod restore_doctor;
mod restore_in_place;

use serde::{Deserialize, Serialize};

use crate::config::{Config, MAX_UPLOAD_BATCH_SIZE};
use crate::crypto_pack::{PassphraseCredential, pack_session};
use crate::fs_guard::TempFileGuard;
use crate::model::{
    ArchiveError, ArchiveRecord, ArchiveStore, Completeness, ExtractedSession, INDEX_VERSION,
    LifecycleState, POLICY_VERSION, PackInput, PutReceipt, SearchBackend, SessionCandidate,
    SessionChunk, SessionMeta, SessionSource, SourceFilter, SourceKind, merge_chunks_for_index,
};
use crate::prune::reconcile_prune_pending;
use crate::redact::redact_text;
use crate::source_local::{AgyCliSource, CodexSource};
use crate::source_orca::OrcaSource;

use batch_upload::{BatchUploader, StageEnqueueInput};
use reappeared_reconcile::{
    is_restored_snapshot_archive_equivalent, try_reconcile_reappeared_pruned_dir,
};
pub use restore_doctor::{
    DoctorCheck, DoctorReport, RestoreOptions, RestoreReport, run_doctor, run_restore_with_deps,
};
pub use restore_in_place::{
    InPlaceRestoreOptions, run_restore_in_place_with_after_publish_hook,
    run_restore_in_place_with_deps,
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
    pub upload_batch_size: Option<usize>,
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
    store_archive_dir: &std::path::Path,
) -> Result<Vec<Box<dyn SessionSource>>, ArchiveError> {
    let mut list: Vec<Box<dyn SessionSource>> = Vec::new();
    let want = |k: SourceKind| source_filter.is_none() || source_filter == Some(k);
    if want(SourceKind::Orca) {
        let forbidden_roots = vec![
            store_archive_dir.to_path_buf(),
            cfg.archive_dir_path()?,
            cfg.local_archive_dir_path()?,
        ];
        list.push(Box::new(OrcaSource::with_staging(
            cfg.orca_db_path()?,
            cfg.orca_agy_sessions_dir_path()?,
            cfg.staging_dir_path()?,
            forbidden_roots,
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

pub(crate) struct CommitContext<'a> {
    pub store_kind: &'a str,
    pub root_id: &'a str,
    pub credential_id: &'a str,
    pub now_ms: i64,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_packed_session(
    meta: &SessionMeta,
    chunks: &[SessionChunk],
    artifact_start_idx: usize,
    lifecycle: LifecycleState,
    receipt: PutReceipt,
    ctx: &CommitContext<'_>,
    backend: &mut dyn SearchBackend,
    report: &mut SyncReport,
) -> Result<(), ArchiveError> {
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
        index_version: INDEX_VERSION,
        credential_id: ctx.credential_id.to_string(),
        chunk_count: chunks.len(),
        redaction_count: meta.redaction_count,
        archive_rel_key: receipt.rel_key.clone(),
        archive_sha256: receipt.sha256,
        archive_bytes: receipt.bytes,
        archive_store_kind: ctx.store_kind.to_string(),
        archive_root_id: ctx.root_id.to_string(),
        cloud_uploaded: receipt.cloud_uploaded,
        cloud_evicted: receipt.cloud_evicted,
        local_source_bytes: meta.local_source_bytes,
        local_pruned_at_ms: None,
        synced_at_ms: ctx.now_ms,
        source_snapshot: meta.source_snapshot.clone(),
    };
    backend.commit_synced_session_with_artifacts(meta, chunks, artifact_start_idx, &record)?;
    report.synced += 1;
    report.items.push(SyncItemResult {
        session_id: meta.session_id.clone(),
        source: meta.source,
        status: "synced".to_string(),
        completeness: Some(meta.completeness.as_str().to_string()),
        archive_rel_key: Some(receipt.rel_key),
        message: None,
    });
    Ok(())
}

pub fn run_sync_with_deps(
    cfg: &Config,
    opts: &SyncOptions,
    backend: &mut dyn SearchBackend,
    store: &dyn ArchiveStore,
    credential: &PassphraseCredential,
) -> Result<SyncReport, ArchiveError> {
    let effective_batch_size = opts
        .upload_batch_size
        .unwrap_or(cfg.archive_store.upload_batch_size);
    if !(1..=MAX_UPLOAD_BATCH_SIZE).contains(&effective_batch_size) {
        return Err(ArchiveError::InvalidArgs(format!(
            "--upload-batch-size {effective_batch_size} out of range 1..={MAX_UPLOAD_BATCH_SIZE}"
        )));
    }

    if !opts.dry_run {
        let _ = reconcile_prune_pending(cfg, backend, opts.now_ms)?;
    }

    let store_kind = store.store_kind();
    let root_id = store.root_id()?;
    let staging_dir = cfg.staging_dir_path()?;
    let sources = build_sources(cfg, opts.source, store.archive_dir())?;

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

    let commit_ctx = CommitContext {
        store_kind,
        root_id: &root_id,
        credential_id: &credential.credential_id,
        now_ms: opts.now_ms,
    };
    let use_batch = !opts.dry_run && effective_batch_size > 1 && store.supports_batch_upload();
    let mut uploader = BatchUploader::new(
        effective_batch_size,
        cfg.archive_store.evict_after_upload && !opts.no_evict,
    );

    let loop_res: Result<(), ArchiveError> = (|| {
        for (src_idx, cand) in all_candidates {
            if use_batch && uploader.contains_session(&cand.session_id) {
                uploader.flush(store, backend, &commit_ctx, &mut report)?;
            }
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

            let mut extracted = sources[src_idx].extract_session(&cand, &cfg.packaging)?;

            let pruned_dir_reappeared = existing.as_ref().is_some_and(|ex| {
                ex.lifecycle_state == LifecycleState::Pruned
                    && extracted.meta.source_snapshot.source_dir_exists
            });

            if let Some(ref ex) = existing
                && ex.completeness == Completeness::Full
                && extracted.meta.completeness != Completeness::Full
            {
                let meta = &extracted.meta;
                if meta.completeness == Completeness::SummaryOnly {
                    let summary_changed = meta.title != ex.title
                        || meta.workspace != ex.workspace
                        || meta.updated_at_ms != ex.summary_synced_updated_at_ms;
                    let version_lag = ex.index_version < INDEX_VERSION;
                    if summary_changed || version_lag {
                        if !opts.dry_run {
                            backend.update_summary_only_preserving_archive(
                                meta,
                                &extracted.chunks,
                                opts.now_ms,
                            )?;
                        }
                        report.summary_refreshed += 1;
                        let message = if summary_changed {
                            "preserved existing full archive & content_fingerprint while refreshing summary index".to_string()
                        } else {
                            "local source directory unavailable; upgraded index_version in-place without restoring unindexed artifacts".to_string()
                        };
                        report.items.push(SyncItemResult {
                            session_id: meta.session_id.clone(),
                            source: meta.source,
                            status: if opts.dry_run {
                                "would_refresh_summary".to_string()
                            } else {
                                "summary_refreshed".to_string()
                            },
                            completeness: Some(ex.completeness.as_str().to_string()),
                            archive_rel_key: Some(ex.archive_rel_key.clone()),
                            message: Some(message),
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
                    session_id: extracted.meta.session_id.clone(),
                    source: extracted.meta.source,
                    status: "skipped_oversized_header".to_string(),
                    completeness: Some(extracted.meta.completeness.as_str().to_string()),
                    archive_rel_key: existing.as_ref().map(|e| e.archive_rel_key.clone()),
                    message: Some(
                        "empty manifest+ndjson header exceeds max_archive_unpacked_mib; skipped preserving existing record".to_string(),
                    ),
                });
                continue;
            }

            if pruned_dir_reappeared
                && let Some(ref ex) = existing
                && try_reconcile_reappeared_pruned_dir(
                    cfg,
                    opts,
                    ex,
                    &mut extracted,
                    store,
                    credential,
                    backend,
                    &staging_dir,
                    store_kind,
                    &root_id,
                    &mut report,
                )?
            {
                continue;
            }

            if !pruned_dir_reappeared
                && let Some(ref ex) = existing
                && ex.lifecycle_state == LifecycleState::Archived
                && ex.completeness == extracted.meta.completeness
                && ex.policy_version == POLICY_VERSION
                && ex.credential_id == credential.credential_id
                && ex.archive_store_kind == store_kind
                && ex.archive_root_id == root_id
                && (store_kind != "google_drive_stream" || ex.cloud_uploaded)
            {
                let fp_exact = ex.content_fingerprint == extracted.meta.content_fingerprint;
                let snap_equiv =
                    !fp_exact && is_restored_snapshot_archive_equivalent(ex, &extracted.meta);
                if fp_exact || snap_equiv {
                    if snap_equiv {
                        extracted.meta.created_at_ms = ex.created_at_ms;
                        extracted.meta.updated_at_ms = ex.updated_at_ms;
                        extracted.meta.source_snapshot.updated_at_ms =
                            ex.source_snapshot.updated_at_ms;
                    }
                    let meta = &extracted.meta;
                    if ex.index_version < INDEX_VERSION {
                        if !opts.dry_run {
                            let (merged_chunks, artifact_start_idx) = merge_chunks_for_index(
                                &extracted.chunks,
                                &extracted.index_extras,
                                extracted.index_artifact_offset,
                            );
                            backend.reindex_session_preserving_archive(
                                meta,
                                &merged_chunks,
                                artifact_start_idx,
                                INDEX_VERSION,
                                opts.now_ms,
                            )?;
                        }
                        report.summary_refreshed += 1;
                        report.items.push(SyncItemResult {
                            session_id: meta.session_id.clone(),
                            source: meta.source,
                            status: if opts.dry_run {
                                "would_refresh_index".to_string()
                            } else {
                                "index_refreshed".to_string()
                            },
                            completeness: Some(ex.completeness.as_str().to_string()),
                            archive_rel_key: Some(ex.archive_rel_key.clone()),
                            message: Some(
                                "reindexed session locally (including source_snapshot) while preserving existing encrypted archive".to_string(),
                            ),
                        });
                        continue;
                    }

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
            }

            if opts.dry_run {
                report.synced += 1;
                report.items.push(SyncItemResult {
                    session_id: extracted.meta.session_id.clone(),
                    source: extracted.meta.source,
                    status: "would_sync".to_string(),
                    completeness: Some(extracted.meta.completeness.as_str().to_string()),
                    archive_rel_key: None,
                    message: None,
                });
                continue;
            }

            let ExtractedSession {
                meta,
                chunks,
                index_extras,
                index_artifact_offset,
                prepared_files,
                excluded_reasons,
                ..
            } = extracted;

            let artifact = pack_session(
                PackInput {
                    meta: &meta,
                    chunks: &chunks,
                    prepared_files: &prepared_files,
                    excluded_reasons: &excluded_reasons,
                    policy_version: POLICY_VERSION,
                    packaging: &cfg.packaging,
                },
                credential,
                &staging_dir,
            )?;
            drop(prepared_files);
            drop(excluded_reasons);
            let staged_guard = TempFileGuard::new(artifact.staged_path.clone());

            let (merged_chunks, artifact_start_idx) =
                merge_chunks_for_index(&chunks, &index_extras, index_artifact_offset);
            drop(chunks);
            drop(index_extras);

            let lifecycle = if pruned_dir_reappeared && meta.completeness != Completeness::Full {
                LifecycleState::Pruned
            } else {
                LifecycleState::Archived
            };

            if use_batch {
                uploader.stage_and_enqueue(
                    &artifact.staged_path,
                    staged_guard,
                    StageEnqueueInput {
                        meta,
                        chunks: merged_chunks,
                        artifact_start_idx,
                        lifecycle,
                        archive_rel_key: artifact.archive_rel_key,
                        expected_sha256: artifact.archive_sha256,
                        archive_bytes: artifact.archive_bytes,
                    },
                    store,
                    backend,
                    &commit_ctx,
                    &mut report,
                )?;
            } else {
                let receipt = store.put_staged(
                    &artifact.staged_path,
                    &artifact.archive_rel_key,
                    &artifact.archive_sha256,
                )?;
                drop(staged_guard);
                commit_packed_session(
                    &meta,
                    &merged_chunks,
                    artifact_start_idx,
                    lifecycle,
                    receipt,
                    &commit_ctx,
                    backend,
                    &mut report,
                )?;
            }
        }
        Ok(())
    })();

    let flush_res = if uploader.has_pending() {
        uploader.flush(store, backend, &commit_ctx, &mut report)
    } else {
        Ok(())
    };

    match (loop_res, flush_res) {
        (Ok(()), Ok(())) => {
            if !opts.dry_run {
                let _ = backend.compact_if_needed()?;
            }
            Ok(report)
        }
        (Err(primary), Ok(())) => Err(primary),
        (Ok(()), Err(flush_err)) => Err(flush_err),
        (Err(primary), Err(secondary)) => {
            let (clean, _) = redact_text(&secondary.to_string());
            Err(primary.with_context_note(&format!("flush error: {clean}")))
        }
    }
}
