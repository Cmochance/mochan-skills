mod traits;

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::config::PackagingConfig;
use crate::fs_guard::TempFileGuard;

pub use traits::{
    ArchiveStore, ProcessChecker, SearchBackend, SessionSource, build_archive_rel_key,
    canonical_session_id, compute_content_fingerprint, compute_content_fingerprint_with_wal,
    format_utc_yyyy_mm, hex_encode, is_orca_conversation_db_rel_path,
    is_orca_resume_whitelist_rel_path, is_valid_lower_hex32, is_valid_lower_uuid, now_epoch_ms,
    orca_session_dir_hash, path_digest, sha256_hex,
};

pub const POLICY_VERSION: u32 = 4;
pub const INDEX_VERSION: u32 = 2;
pub const SCHEMA_VERSION: u32 = 1;
pub const TRUST_LABEL: &str = "untrusted_historical_data";
pub const MAX_CHUNK_CHARS: usize = 8_192;
pub const MAX_SESSION_CHUNKS: usize = 16_384;
pub const MAX_JSONL_LINE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SHOW_CHUNKS: usize = 500;
pub const DEFAULT_SHOW_CHUNKS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceKind {
    Orca,
    AgyCli,
    Codex,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Orca => "orca",
            Self::AgyCli => "agy-cli",
            Self::Codex => "codex",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Orca => "orca",
            Self::AgyCli => "agy_cli",
            Self::Codex => "codex",
        }
    }

    pub fn parse(s: &str) -> Result<Self, ArchiveError> {
        match s {
            "orca" => Ok(Self::Orca),
            "agy-cli" | "agy_cli" => Ok(Self::AgyCli),
            "codex" => Ok(Self::Codex),
            other => Err(ArchiveError::InvalidArgs(format!(
                "invalid source '{other}' (expected orca|agy-cli|codex)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Completeness {
    Full,
    SummaryOnly,
    IncompleteCapped,
}

impl Completeness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::SummaryOnly => "summary_only",
            Self::IncompleteCapped => "incomplete_capped",
        }
    }

    pub fn parse(s: &str) -> Result<Self, ArchiveError> {
        match s {
            "full" => Ok(Self::Full),
            "summary_only" => Ok(Self::SummaryOnly),
            "incomplete_capped" => Ok(Self::IncompleteCapped),
            other => Err(ArchiveError::Sqlite(format!(
                "unknown completeness value '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleState {
    Archived,
    PrunePending,
    Pruned,
}

impl LifecycleState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Archived => "archived",
            Self::PrunePending => "prune_pending",
            Self::Pruned => "pruned",
        }
    }

    pub fn parse(s: &str) -> Result<Self, ArchiveError> {
        match s {
            "archived" => Ok(Self::Archived),
            "prune_pending" => Ok(Self::PrunePending),
            "pruned" => Ok(Self::Pruned),
            other => Err(ArchiveError::Sqlite(format!(
                "unknown lifecycle_state value '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsageStatus {
    Free,
    InUse(String),
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadPollState {
    Pending,
    Confirmed,
    Failed(String),
}

#[derive(Debug)]
pub enum ArchiveError {
    RuntimeIo(String),
    Sqlite(String),
    UploadTimeout(String),
    SessionNotFound(String),
    InvalidArgs(String),
    InvalidConfig(String),
    PgHybridNotConfigured(String),
    LockBusy(String),
    SafetyRefused(String),
    IntegrityViolation(String),
}

impl ArchiveError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::RuntimeIo(_)
            | Self::Sqlite(_)
            | Self::UploadTimeout(_)
            | Self::SessionNotFound(_) => 1,
            Self::InvalidArgs(_) | Self::InvalidConfig(_) | Self::PgHybridNotConfigured(_) => 2,
            Self::LockBusy(_) => 3,
            Self::SafetyRefused(_) | Self::IntegrityViolation(_) => 4,
        }
    }

    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::RuntimeIo(_) => "runtime_io",
            Self::Sqlite(_) => "sqlite",
            Self::UploadTimeout(_) => "upload_timeout",
            Self::SessionNotFound(_) => "session_not_found",
            Self::InvalidArgs(_) => "invalid_args",
            Self::InvalidConfig(_) => "invalid_config",
            Self::PgHybridNotConfigured(_) => "pg_hybrid_not_configured",
            Self::LockBusy(_) => "lock_busy",
            Self::SafetyRefused(_) => "safety_refused",
            Self::IntegrityViolation(_) => "integrity_violation",
        }
    }

    pub fn with_context_note(self, note: &str) -> Self {
        let note = note.trim();
        if note.is_empty() {
            return self;
        }
        let append = |mut msg: String| {
            if msg.is_empty() {
                note.to_string()
            } else {
                msg.push_str("; ");
                msg.push_str(note);
                msg
            }
        };
        match self {
            Self::RuntimeIo(m) => Self::RuntimeIo(append(m)),
            Self::Sqlite(m) => Self::Sqlite(append(m)),
            Self::UploadTimeout(m) => Self::UploadTimeout(append(m)),
            Self::SessionNotFound(m) => Self::SessionNotFound(append(m)),
            Self::InvalidArgs(m) => Self::InvalidArgs(append(m)),
            Self::InvalidConfig(m) => Self::InvalidConfig(append(m)),
            Self::PgHybridNotConfigured(m) => Self::PgHybridNotConfigured(append(m)),
            Self::LockBusy(m) => Self::LockBusy(append(m)),
            Self::SafetyRefused(m) => Self::SafetyRefused(append(m)),
            Self::IntegrityViolation(m) => Self::IntegrityViolation(append(m)),
        }
    }
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RuntimeIo(m)
            | Self::Sqlite(m)
            | Self::UploadTimeout(m)
            | Self::SessionNotFound(m)
            | Self::InvalidArgs(m)
            | Self::InvalidConfig(m)
            | Self::PgHybridNotConfigured(m)
            | Self::LockBusy(m)
            | Self::SafetyRefused(m)
            | Self::IntegrityViolation(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for ArchiveError {}

impl From<std::io::Error> for ArchiveError {
    fn from(value: std::io::Error) -> Self {
        Self::RuntimeIo(value.to_string())
    }
}

impl From<rusqlite::Error> for ArchiveError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFileStat {
    pub rel_path: String,
    pub size: u64,
    pub mtime_ns: i128,
    pub raw_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedTreeDigest {
    pub path_sha256: String,
    pub kind: String,
    pub size: u64,
    pub mtime_ns: i128,
    pub raw_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SourceSnapshot {
    pub source_dir_exists: bool,
    pub tree_unprunable: bool,
    pub max_tree_mtime_ms: i64,
    pub updated_at_ms: i64,
    pub journal_row_count: u64,
    pub journal_max_seq: i64,
    pub agy_tail_settled: bool,
    pub files: Vec<SourceFileStat>,
    pub excluded_entries: Vec<ExcludedTreeDigest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub session_id: String,
    pub source: SourceKind,
    pub raw_id: String,
    pub provider: String,
    pub title: String,
    pub workspace: String,
    pub workspace_path_known: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub is_open_or_active: bool,
    pub content_fingerprint: String,
    pub completeness: Completeness,
    pub redaction_count: usize,
    pub local_source_bytes: u64,
    pub source_snapshot: SourceSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChunk {
    pub seq: i64,
    pub kind: String,
    pub role: String,
    pub created_at_ms: i64,
    pub text: String,
}

#[derive(Debug, Clone)]
pub enum PreparedContent {
    Bytes(Vec<u8>),
    MediaFile {
        path: PathBuf,
        size: u64,
        dev: u64,
        ino: u64,
    },
    TempBinaryFile {
        path: PathBuf,
        size: u64,
        dev: u64,
        ino: u64,
        _guard: Arc<TempFileGuard>,
    },
}

#[derive(Debug, Clone)]
pub struct PreparedFile {
    pub rel_path: String,
    pub bytes: u64,
    pub sha256: String,
    pub redacted: bool,
    pub is_media: bool,
    pub is_resume_state: bool,
    pub content: PreparedContent,
}

#[derive(Debug, Clone, Copy)]
pub struct ExpectedRestoreIdentity<'a> {
    pub archive_rel_key: &'a str,
    pub archive_sha256: &'a str,
    pub content_fingerprint: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionSummary {
    pub pattern: String,
    pub count: usize,
    pub skipped_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct ExtractedSession {
    pub meta: SessionMeta,
    pub chunks: Vec<SessionChunk>,
    pub index_extras: Vec<SessionChunk>,
    pub index_artifact_offset: usize,
    pub prepared_files: Vec<PreparedFile>,
    pub excluded_reasons: Vec<ExclusionSummary>,
    pub header_exceeds_limit: bool,
}

/// Merges archive `chunks` with local-index-only `index_extras` (CLI tool-call/error
/// first, then brain artifacts from `index_artifact_offset..`), enforcing `MAX_SESSION_CHUNKS`
/// without mutating archive chunks. Returns `(merged_chunks, artifact_start_idx)` where
/// `merged_chunks[artifact_start_idx..]` maps 1:1 to `is_index_artifact = 1`.
pub fn merge_chunks_for_index(
    chunks: &[SessionChunk],
    index_extras: &[SessionChunk],
    index_artifact_offset: usize,
) -> (Vec<SessionChunk>, usize) {
    let mut out = chunks.to_vec();
    let base_seq = out.last().map_or(0, |c| c.seq + 1);
    let offset = index_artifact_offset.min(index_extras.len());
    let mut artifact_start_idx: Option<usize> = None;

    for (next_seq, (idx, extra)) in (base_seq..).zip(index_extras.iter().enumerate()) {
        if out.len() >= MAX_SESSION_CHUNKS {
            break;
        }
        if idx >= offset && artifact_start_idx.is_none() {
            artifact_start_idx = Some(out.len());
        }
        let mut cloned = extra.clone();
        cloned.seq = next_seq;
        out.push(cloned);
    }

    let start = artifact_start_idx.unwrap_or(out.len());
    (out, start)
}

pub struct PackInput<'a> {
    pub meta: &'a SessionMeta,
    pub chunks: &'a [SessionChunk],
    pub prepared_files: &'a [PreparedFile],
    pub excluded_reasons: &'a [ExclusionSummary],
    pub policy_version: u32,
    pub packaging: &'a PackagingConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackArtifact {
    pub staged_path: PathBuf,
    pub archive_rel_key: String,
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub credential_id: String,
    pub policy_version: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct ExpectedArchive<'a> {
    pub session_id: &'a str,
    pub content_fingerprint: &'a str,
    pub expected_archive_sha256: &'a str,
    pub expected_archive_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyReport {
    pub session_id: String,
    pub content_fingerprint: String,
    pub archive_sha256: String,
    pub unpacked_bytes: u64,
    pub file_count: usize,
    pub media_count: usize,
}

fn default_index_version() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveRecord {
    pub session_id: String,
    pub source: SourceKind,
    pub raw_id: String,
    pub provider: String,
    pub title: String,
    pub workspace: String,
    pub workspace_path_known: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub summary_synced_updated_at_ms: i64,
    pub is_open_at_sync: bool,
    pub content_fingerprint: String,
    pub completeness: Completeness,
    pub lifecycle_state: LifecycleState,
    pub policy_version: u32,
    #[serde(default = "default_index_version")]
    pub index_version: u32,
    pub credential_id: String,
    pub chunk_count: usize,
    pub redaction_count: usize,
    pub archive_rel_key: String,
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub archive_store_kind: String,
    pub archive_root_id: String,
    pub cloud_uploaded: bool,
    pub cloud_evicted: bool,
    pub local_source_bytes: u64,
    pub local_pruned_at_ms: Option<i64>,
    pub synced_at_ms: i64,
    pub source_snapshot: SourceSnapshot,
}

#[derive(Debug, Clone, Default)]
pub struct SourceFilter {
    pub include_open: bool,
    pub older_than_days: Option<u64>,
    pub now_ms: i64,
}

#[derive(Debug, Clone)]
pub struct SessionCandidate {
    pub session_id: String,
    pub source: SourceKind,
    pub raw_id: String,
    pub updated_at_ms: i64,
    pub is_open_or_active: bool,
    pub local_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    pub query: String,
    pub provider: Option<String>,
    pub source: Option<SourceKind>,
    pub workspace: Option<String>,
    pub kind: Option<String>,
    pub since_ms: Option<i64>,
    pub limit: usize,
    pub substring: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub session_id: String,
    pub source: SourceKind,
    pub raw_id: String,
    pub provider: String,
    pub title: String,
    pub workspace: String,
    pub updated_at_ms: i64,
    pub chunk_seq: i64,
    pub kind: String,
    pub role: String,
    pub score: f64,
    pub snippet: String,
    pub completeness: Completeness,
    pub lifecycle_state: LifecycleState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDetail {
    pub record: ArchiveRecord,
    pub total_chunk_count: usize,
    pub returned_chunk_count: usize,
    pub truncated: bool,
    pub chunks: Vec<SessionChunk>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct IndexStats {
    pub total_sessions: usize,
    pub full_sessions: usize,
    pub summary_only_sessions: usize,
    pub incomplete_capped_sessions: usize,
    pub archived_sessions: usize,
    pub prune_pending_sessions: usize,
    pub pruned_sessions: usize,
    pub cloud_uploaded_sessions: usize,
    pub cloud_evicted_sessions: usize,
    pub total_chunks: usize,
    pub total_archive_bytes: u64,
    pub total_local_source_bytes: u64,
    pub reclaimed_local_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreHealth {
    pub store_kind: String,
    pub archive_dir: String,
    pub root_id: String,
    pub is_ubiquitous: bool,
    pub ok: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PutReceipt {
    pub rel_key: String,
    pub sha256: String,
    pub bytes: u64,
    pub cloud_uploaded: bool,
    pub cloud_evicted: bool,
    pub reused_existing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteFileStatus {
    pub exists: bool,
    pub is_ubiquitous: bool,
    pub is_uploaded: bool,
    pub is_uploading: bool,
    pub has_upload_error: bool,
    pub allocated_bytes: Option<u64>,
}
