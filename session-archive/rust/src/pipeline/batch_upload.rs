use std::path::Path;
use std::time::{Duration, Instant};

use crate::fs_guard::TempFileGuard;
use crate::model::{
    ArchiveError, ArchiveStore, LifecycleState, SearchBackend, SessionChunk, SessionMeta,
    UploadPollState,
};
use crate::redact::redact_text;

use super::{CommitContext, SyncReport, commit_packed_session};

pub(crate) const MAX_BATCH_PENDING_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(250);

pub(crate) struct PendingUploadItem {
    pub meta: SessionMeta,
    pub chunks: Vec<SessionChunk>,
    pub artifact_start_idx: usize,
    pub lifecycle: LifecycleState,
    pub archive_rel_key: String,
    pub expected_sha256: String,
    pub archive_bytes: u64,
    pub reused_existing: bool,
}

pub(crate) struct StageEnqueueInput {
    pub meta: SessionMeta,
    pub chunks: Vec<SessionChunk>,
    pub artifact_start_idx: usize,
    pub lifecycle: LifecycleState,
    pub archive_rel_key: String,
    pub expected_sha256: String,
    pub archive_bytes: u64,
}

pub(crate) struct BatchUploader {
    batch_size: usize,
    max_pending_bytes: u64,
    evict_enabled: bool,
    poll_interval: Duration,
    in_flight_bytes: u64,
    pinned_unevicted_bytes: u64,
    pending: Vec<PendingUploadItem>,
}

impl BatchUploader {
    pub(crate) fn new(batch_size: usize, evict_enabled: bool) -> Self {
        Self {
            batch_size,
            max_pending_bytes: MAX_BATCH_PENDING_BYTES,
            evict_enabled,
            poll_interval: DEFAULT_POLL_INTERVAL,
            in_flight_bytes: 0,
            pinned_unevicted_bytes: 0,
            pending: Vec::new(),
        }
    }

    #[cfg(test)]
    fn with_limits(
        batch_size: usize,
        max_pending_bytes: u64,
        evict_enabled: bool,
        poll_interval: Duration,
    ) -> Self {
        Self {
            batch_size,
            max_pending_bytes,
            evict_enabled,
            poll_interval,
            in_flight_bytes: 0,
            pinned_unevicted_bytes: 0,
            pending: Vec::new(),
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn contains_session(&self, session_id: &str) -> bool {
        self.pending
            .iter()
            .any(|item| item.meta.session_id == session_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stage_and_enqueue(
        &mut self,
        staged_path: &Path,
        staged_guard: TempFileGuard,
        input: StageEnqueueInput,
        store: &dyn ArchiveStore,
        backend: &mut dyn SearchBackend,
        ctx: &CommitContext<'_>,
        report: &mut SyncReport,
    ) -> Result<(), ArchiveError> {
        if input.archive_bytes > self.max_pending_bytes {
            if !self.pending.is_empty() {
                self.flush(store, backend, ctx, report)?;
            }
            return Err(ArchiveError::SafetyRefused(format!(
                "archive '{}' ({} bytes) exceeds batch pending limit ({} bytes); retry with --upload-batch-size 1 for explicit serial upload",
                input.archive_rel_key, input.archive_bytes, self.max_pending_bytes
            )));
        }

        let would_exceed = self
            .in_flight_bytes
            .checked_add(self.pinned_unevicted_bytes)
            .and_then(|sum| sum.checked_add(input.archive_bytes))
            .is_none_or(|total| total > self.max_pending_bytes);
        if !self.pending.is_empty() && would_exceed {
            self.flush(store, backend, ctx, report)?;
        }

        let pinned_would_exceed = self
            .pinned_unevicted_bytes
            .checked_add(input.archive_bytes)
            .is_none_or(|total| total > self.max_pending_bytes);
        if pinned_would_exceed {
            return Err(ArchiveError::SafetyRefused(format!(
                "unevicted cloud staging footprint ({} bytes) plus archive '{}' ({} bytes) exceeds batch limit ({} bytes); check File Provider eviction or retry with --upload-batch-size 1",
                self.pinned_unevicted_bytes,
                input.archive_rel_key,
                input.archive_bytes,
                self.max_pending_bytes
            )));
        }

        if self.pending.is_empty() {
            let _ = store.health_check()?;
        }

        let reused_existing =
            store.stage_to_store(staged_path, &input.archive_rel_key, &input.expected_sha256)?;
        drop(staged_guard);

        self.in_flight_bytes = self.in_flight_bytes.saturating_add(input.archive_bytes);
        self.pending.push(PendingUploadItem {
            meta: input.meta,
            chunks: input.chunks,
            artifact_start_idx: input.artifact_start_idx,
            lifecycle: input.lifecycle,
            archive_rel_key: input.archive_rel_key,
            expected_sha256: input.expected_sha256,
            archive_bytes: input.archive_bytes,
            reused_existing,
        });

        if self.pending.len() >= self.batch_size
            || self
                .in_flight_bytes
                .saturating_add(self.pinned_unevicted_bytes)
                >= self.max_pending_bytes
        {
            self.flush(store, backend, ctx, report)?;
        }
        Ok(())
    }

    pub(crate) fn flush(
        &mut self,
        store: &dyn ArchiveStore,
        backend: &mut dyn SearchBackend,
        ctx: &CommitContext<'_>,
        report: &mut SyncReport,
    ) -> Result<(), ArchiveError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let timeout_secs = store.upload_timeout_secs();
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let mut first_err: Option<ArchiveError> = None;

        let mut record_failure = |err: ArchiveError| match first_err.take() {
            None => first_err = Some(err),
            Some(primary) => {
                let (clean, _) = redact_text(&err.to_string());
                first_err = Some(primary.with_context_note(&clean));
            }
        };

        while !self.pending.is_empty() {
            let current = std::mem::take(&mut self.pending);
            let mut still_pending = Vec::new();

            for item in current {
                match store.poll_staged_upload(&item.archive_rel_key) {
                    Ok(UploadPollState::Pending) => {
                        if Instant::now() < deadline {
                            still_pending.push(item);
                        } else {
                            self.in_flight_bytes =
                                self.in_flight_bytes.saturating_sub(item.archive_bytes);
                            record_failure(ArchiveError::UploadTimeout(format!(
                                "batch upload timed out after {timeout_secs}s for session={} rel_key={} (stage=poll, staged cloud target retained)",
                                item.meta.session_id, item.archive_rel_key
                            )));
                        }
                    }
                    Ok(UploadPollState::Confirmed) => {
                        self.in_flight_bytes =
                            self.in_flight_bytes.saturating_sub(item.archive_bytes);
                        match store.finalize_staged_upload(
                            &item.archive_rel_key,
                            &item.expected_sha256,
                            item.reused_existing,
                        ) {
                            Ok(receipt) => {
                                let unevicted = if self.evict_enabled && !receipt.cloud_evicted {
                                    receipt.bytes
                                } else {
                                    0
                                };
                                match commit_packed_session(
                                    &item.meta,
                                    &item.chunks,
                                    item.artifact_start_idx,
                                    item.lifecycle,
                                    receipt,
                                    ctx,
                                    backend,
                                    report,
                                ) {
                                    Ok(()) => {
                                        if unevicted > 0 {
                                            self.pinned_unevicted_bytes = self
                                                .pinned_unevicted_bytes
                                                .saturating_add(unevicted);
                                        }
                                    }
                                    Err(err) => {
                                        record_failure(err.with_context_note(&format!(
                                            "session={} rel_key={} stage=commit (staged cloud target retained)",
                                            item.meta.session_id, item.archive_rel_key
                                        )));
                                    }
                                }
                            }
                            Err(err) => {
                                record_failure(err.with_context_note(&format!(
                                    "session={} rel_key={} stage=finalize (staged cloud target retained)",
                                    item.meta.session_id, item.archive_rel_key
                                )));
                            }
                        }
                    }
                    Ok(UploadPollState::Failed(msg)) => {
                        self.in_flight_bytes =
                            self.in_flight_bytes.saturating_sub(item.archive_bytes);
                        let (clean, _) = redact_text(&msg);
                        record_failure(ArchiveError::RuntimeIo(format!(
                            "batch upload failed for session={} rel_key={} (stage=poll, staged cloud target retained): {clean}",
                            item.meta.session_id, item.archive_rel_key
                        )));
                    }
                    Err(err) => {
                        self.in_flight_bytes =
                            self.in_flight_bytes.saturating_sub(item.archive_bytes);
                        record_failure(err.with_context_note(&format!(
                            "session={} rel_key={} stage=poll (staged cloud target retained)",
                            item.meta.session_id, item.archive_rel_key
                        )));
                    }
                }
            }

            self.pending = still_pending;
            if !self.pending.is_empty() {
                std::thread::sleep(self.poll_interval);
            }
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
#[path = "batch_upload_tests.rs"]
mod tests;
