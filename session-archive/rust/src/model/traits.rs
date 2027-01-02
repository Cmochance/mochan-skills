use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::config::PackagingConfig;
use crate::model::{
    ArchiveError, ArchiveRecord, ExcludedTreeDigest, ExpectedRestoreIdentity, ExtractedSession,
    IndexStats, PutReceipt, RemoteFileStatus, SearchHit, SearchQuery, SessionCandidate,
    SessionChunk, SessionDetail, SessionMeta, SourceFileStat, SourceFilter, SourceKind,
    StoreHealth, UploadPollState, UsageStatus,
};

pub trait SessionSource {
    fn source_kind(&self) -> SourceKind;
    fn scan_candidates(&self, filter: &SourceFilter)
    -> Result<Vec<SessionCandidate>, ArchiveError>;
    fn extract_session(
        &self,
        candidate: &SessionCandidate,
        limits: &PackagingConfig,
    ) -> Result<ExtractedSession, ArchiveError>;
}

pub trait ProcessChecker {
    fn check_paths_in_use(
        &self,
        target_dir: &Path,
        extra_files: &[PathBuf],
        match_tokens: &[String],
    ) -> UsageStatus;

    fn check_restore_target_in_use(
        &self,
        target_dir: &Path,
        extra_files: &[PathBuf],
        match_tokens: &[String],
    ) -> UsageStatus;
}

pub trait ArchiveStore {
    fn store_kind(&self) -> &'static str;
    fn archive_dir(&self) -> &Path;
    fn root_id(&self) -> Result<String, ArchiveError>;
    fn health_check(&self) -> Result<StoreHealth, ArchiveError>;
    fn put_staged(
        &self,
        staged_path: &Path,
        rel_key: &str,
        expected_sha256: &str,
    ) -> Result<PutReceipt, ArchiveError>;
    fn query_remote_status(&self, rel_key: &str) -> Result<RemoteFileStatus, ArchiveError>;
    fn fetch_to_temp(
        &self,
        rel_key: &str,
        expected_sha256: &str,
        staging_dir: &Path,
        re_evict: bool,
    ) -> Result<(PathBuf, bool), ArchiveError>;

    fn supports_batch_upload(&self) -> bool {
        false
    }

    fn upload_timeout_secs(&self) -> u64 {
        120
    }

    fn stage_to_store(
        &self,
        _staged_path: &Path,
        _rel_key: &str,
        _expected_sha256: &str,
    ) -> Result<bool, ArchiveError> {
        Err(ArchiveError::RuntimeIo(
            "batch upload not supported by this ArchiveStore".to_string(),
        ))
    }

    fn poll_staged_upload(&self, _rel_key: &str) -> Result<UploadPollState, ArchiveError> {
        Err(ArchiveError::RuntimeIo(
            "batch upload not supported by this ArchiveStore".to_string(),
        ))
    }

    fn finalize_staged_upload(
        &self,
        _rel_key: &str,
        _expected_sha256: &str,
        _reused_existing: bool,
    ) -> Result<PutReceipt, ArchiveError> {
        Err(ArchiveError::RuntimeIo(
            "batch upload not supported by this ArchiveStore".to_string(),
        ))
    }
}

pub trait SearchBackend {
    fn commit_synced_session(
        &mut self,
        meta: &SessionMeta,
        chunks: &[SessionChunk],
        record: &ArchiveRecord,
    ) -> Result<(), ArchiveError> {
        self.commit_synced_session_with_artifacts(meta, chunks, chunks.len(), record)
    }
    fn commit_synced_session_with_artifacts(
        &mut self,
        meta: &SessionMeta,
        chunks: &[SessionChunk],
        artifact_start_idx: usize,
        record: &ArchiveRecord,
    ) -> Result<(), ArchiveError>;
    fn reindex_session_preserving_archive(
        &mut self,
        meta: &SessionMeta,
        chunks: &[SessionChunk],
        artifact_start_idx: usize,
        index_version: u32,
        synced_at_ms: i64,
    ) -> Result<(), ArchiveError>;
    fn compact_if_needed(&mut self) -> Result<bool, ArchiveError>;
    fn update_summary_only_preserving_archive(
        &mut self,
        meta: &SessionMeta,
        chunks: &[SessionChunk],
        synced_at_ms: i64,
    ) -> Result<(), ArchiveError>;
    fn refresh_source_snapshot_preserving_archive(
        &mut self,
        session_id: &str,
        is_open_at_sync: bool,
        local_source_bytes: u64,
        snapshot: &crate::model::SourceSnapshot,
        synced_at_ms: i64,
    ) -> Result<(), ArchiveError>;
    fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, ArchiveError>;
    fn get_session(
        &self,
        id_or_raw: &str,
        kind_filter: Option<&str>,
        max_chunks: usize,
    ) -> Result<Option<SessionDetail>, ArchiveError>;
    fn get_record_exact(&self, session_id: &str) -> Result<Option<ArchiveRecord>, ArchiveError>;
    fn mark_prune_pending(&mut self, session_id: &str) -> Result<(), ArchiveError>;
    fn mark_pruned(
        &mut self,
        session_id: &str,
        pruned_at_ms: i64,
        reclaimed_bytes: u64,
    ) -> Result<(), ArchiveError>;
    fn mark_restored_in_place(
        &mut self,
        session_id: &str,
        expected: ExpectedRestoreIdentity<'_>,
        local_source_bytes: u64,
        snapshot: &crate::model::SourceSnapshot,
        restored_at_ms: i64,
    ) -> Result<(), ArchiveError>;
    fn list_prune_pending(&self) -> Result<Vec<ArchiveRecord>, ArchiveError>;
    fn list_prune_candidates(
        &self,
        cutoff_ms: i64,
        source_filter: Option<SourceKind>,
    ) -> Result<Vec<ArchiveRecord>, ArchiveError>;
    fn stats(&self) -> Result<IndexStats, ArchiveError>;
}

pub fn canonical_session_id(source: SourceKind, raw_id: &str) -> String {
    format!("{}:{raw_id}", source.as_str())
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex_encode(&h.finalize())
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn orca_session_dir_hash(raw_id: &str) -> String {
    sha256_hex(raw_id.as_bytes())[..32].to_string()
}

pub fn path_digest(rel_path: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"path\0");
    h.update(rel_path.as_bytes());
    hex_encode(&h.finalize())
}

pub fn is_valid_lower_uuid(s: &str) -> bool {
    if s.len() != 36 {
        return false;
    }
    for (i, &c) in s.as_bytes().iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if c != b'-' {
                return false;
            }
        } else if !matches!(c, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

pub fn is_valid_lower_hex32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_orca_conversation_db_rel_path(rel: &str) -> bool {
    let Some(name) = rel.strip_prefix("conversations/") else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains('/')
        && name.ends_with(".db")
        && name.len() > 3
}

pub fn is_orca_resume_whitelist_rel_path(rel: &str) -> bool {
    is_orca_conversation_db_rel_path(rel)
        || rel == "conversation_summaries.db"
        || rel == "jetski_state.pbtxt"
}

pub fn compute_content_fingerprint(
    policy_version: u32,
    updated_at_ms: i64,
    journal_row_count: u64,
    journal_max_seq: i64,
    source_dir_exists: bool,
    files: &[SourceFileStat],
) -> String {
    compute_content_fingerprint_with_wal(
        policy_version,
        updated_at_ms,
        journal_row_count,
        journal_max_seq,
        source_dir_exists,
        files,
        &[],
    )
}

pub fn compute_content_fingerprint_with_wal(
    policy_version: u32,
    updated_at_ms: i64,
    journal_row_count: u64,
    journal_max_seq: i64,
    source_dir_exists: bool,
    files: &[SourceFileStat],
    wal_digests: &[ExcludedTreeDigest],
) -> String {
    let mut sorted = files.to_vec();
    sorted.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    let mut h = Sha256::new();
    h.update(format!(
        "v{policy_version}\0{updated_at_ms}\0{journal_row_count}\0{journal_max_seq}\0{}\0",
        u8::from(source_dir_exists)
    ));
    for f in &sorted {
        h.update(format!("{}\0{}\0{}\n", f.rel_path, f.size, f.raw_sha256));
    }
    if !wal_digests.is_empty() {
        let mut sorted_wal = wal_digests.to_vec();
        sorted_wal.sort_by(|a, b| {
            (&a.path_sha256, &a.kind, a.size, &a.raw_sha256).cmp(&(
                &b.path_sha256,
                &b.kind,
                b.size,
                &b.raw_sha256,
            ))
        });
        for w in &sorted_wal {
            h.update(format!(
                "wal\0{}\0{}\0{}\n",
                w.path_sha256, w.size, w.raw_sha256
            ));
        }
    }
    hex_encode(&h.finalize())
}

pub fn format_utc_yyyy_mm(epoch_ms: i64) -> String {
    let secs = epoch_ms.div_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}")
}

pub fn build_archive_rel_key(
    epoch_ms: i64,
    source: SourceKind,
    raw_id: &str,
    archive_sha256: &str,
) -> String {
    let ym = format_utc_yyyy_mm(if epoch_ms > 0 { epoch_ms } else { 0 });
    let mut id_h = Sha256::new();
    id_h.update(source.as_str().as_bytes());
    id_h.update(b"\0");
    id_h.update(raw_id.as_bytes());
    let id_hex = hex_encode(&id_h.finalize());
    let id_hash16 = &id_hex[..16];
    let sha_prefix16 = &archive_sha256[..archive_sha256.len().min(16)];
    format!(
        "{ym}/{}-{id_hash16}-{sha_prefix16}.tar.zst.age",
        source.slug()
    )
}

pub fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
