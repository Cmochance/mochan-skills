mod chunk_dedup;
mod journal;
mod resume_state;
mod tree_scan;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::config::PackagingConfig;
use crate::model::{
    ArchiveError, Completeness, ExtractedSession, MAX_CHUNK_CHARS, MAX_SESSION_CHUNKS,
    SessionCandidate, SessionChunk, SessionMeta, SessionSource, SourceFilter, SourceKind,
    SourceSnapshot, canonical_session_id, orca_session_dir_hash,
};
use crate::redact::{chunk_text, redact_json_value, redact_text};

pub(crate) use chunk_dedup::{classify_redundant_log_chunks, is_redundant_log_chunk_path};
pub use journal::decode_orca_output_blob;
pub(crate) use journal::{
    append_brain_artifact_chunks, extract_journal_text, finalize_extracted_within_limits,
};
pub(crate) use resume_state::OrcaResumeStagingCtx;
pub use tree_scan::{LiveTreeScan, scan_orca_deletion_tree};
pub(crate) use tree_scan::{
    file_mtime_ms, file_mtime_ns, prepare_brain_files, prepare_orca_session_files,
    scan_orca_deletion_tree_with_options, walk_brain_tree_for_scan,
};

pub struct OrcaSource {
    pub db_path: PathBuf,
    pub agy_sessions_dir: PathBuf,
    pub staging_dir: Option<PathBuf>,
    pub forbidden_archive_roots: Vec<PathBuf>,
}

impl OrcaSource {
    pub fn new(db_path: PathBuf, agy_sessions_dir: PathBuf) -> Self {
        Self {
            db_path,
            agy_sessions_dir,
            staging_dir: None,
            forbidden_archive_roots: Vec::new(),
        }
    }

    pub fn with_staging(
        db_path: PathBuf,
        agy_sessions_dir: PathBuf,
        staging_dir: PathBuf,
        forbidden_archive_roots: Vec<PathBuf>,
    ) -> Self {
        Self {
            db_path,
            agy_sessions_dir,
            staging_dir: Some(staging_dir),
            forbidden_archive_roots,
        }
    }
}

pub(crate) fn open_orca_db_readonly(db_path: &Path) -> Result<Connection, ArchiveError> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(3000))?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    Ok(conn)
}

fn load_active_sets(conn: &Connection) -> Result<HashSet<String>, ArchiveError> {
    let mut active = HashSet::new();
    for sql in [
        "SELECT session_id FROM agent_session_tabs",
        "SELECT session_id FROM agent_session_background",
    ] {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for row in rows {
            active.insert(row?);
        }
    }
    Ok(active)
}

struct ParsedOrcaRecord {
    provider: String,
    title: String,
    workspace: String,
    workspace_path_known: bool,
    created_at_ms: i64,
    updated_at_ms: i64,
    claim_released: bool,
    redaction_count: usize,
    parse_failed: bool,
}

fn parse_orca_record_json(raw_json: &str) -> ParsedOrcaRecord {
    let (val, parse_failed) = match serde_json::from_str::<Value>(raw_json) {
        Ok(v) if v.is_object() => (v, false),
        _ => (Value::Null, true),
    };
    let provider = val
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let created_at_ms = val.get("createdAt").and_then(Value::as_i64).unwrap_or(0);
    let updated_at_ms = val
        .get("updatedAt")
        .and_then(Value::as_i64)
        .unwrap_or(created_at_ms);

    let raw_title = val
        .get("conversationName")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            val.get("providerConversationTitle")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or("Untitled Session");
    let (title, r1) = redact_text(raw_title);

    let raw_ws = val
        .get("location")
        .and_then(|l| l.get("workspaceId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let (workspace, workspace_path_known, r2) = if let Some((_, suffix)) = raw_ws.rsplit_once("::")
        && suffix.starts_with('/')
    {
        let (clean, c) = redact_text(suffix);
        (clean, true, c)
    } else if !raw_ws.is_empty() {
        let (clean, c) = redact_text(raw_ws);
        (clean, false, c)
    } else {
        ("unknown".to_string(), false, 0)
    };

    let claim_released = val
        .get("lease")
        .and_then(|l| l.get("claimStatus"))
        .and_then(Value::as_str)
        == Some("released");

    ParsedOrcaRecord {
        provider,
        title,
        workspace,
        workspace_path_known,
        created_at_ms,
        updated_at_ms,
        claim_released,
        redaction_count: r1 + r2,
        parse_failed,
    }
}

impl SessionSource for OrcaSource {
    fn source_kind(&self) -> SourceKind {
        SourceKind::Orca
    }

    fn scan_candidates(
        &self,
        filter: &SourceFilter,
    ) -> Result<Vec<SessionCandidate>, ArchiveError> {
        if !self.db_path.exists() {
            return Ok(Vec::new());
        }
        let conn = open_orca_db_readonly(&self.db_path)?;
        let active_sets = load_active_sets(&conn)?;
        let mut stmt = conn.prepare(
            "SELECT session_id, record_json, adopted_native_id FROM agent_session_records",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (raw_id, record_json, _adopted_native_id) = row?;
            let parsed = parse_orca_record_json(&record_json);
            let is_open_or_active = active_sets.contains(&raw_id) || !parsed.claim_released;
            if is_open_or_active && !filter.include_open {
                continue;
            }
            if let Some(days) = filter.older_than_days {
                let cutoff = filter.now_ms - (days as i64) * 86_400_000;
                if parsed.updated_at_ms > cutoff {
                    continue;
                }
            }
            let dir_hash = orca_session_dir_hash(&raw_id);
            let local_dir = self.agy_sessions_dir.join(&dir_hash);
            out.push(SessionCandidate {
                session_id: canonical_session_id(SourceKind::Orca, &raw_id),
                source: SourceKind::Orca,
                raw_id,
                updated_at_ms: parsed.updated_at_ms,
                is_open_or_active,
                local_path: if local_dir.exists() {
                    Some(local_dir)
                } else {
                    None
                },
            });
        }
        out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        Ok(out)
    }

    fn extract_session(
        &self,
        candidate: &SessionCandidate,
        limits: &PackagingConfig,
    ) -> Result<ExtractedSession, ArchiveError> {
        let conn = open_orca_db_readonly(&self.db_path)?;
        let active_sets = load_active_sets(&conn)?;
        let (record_json, _adopted_native_id): (String, Option<String>) = conn
            .query_row(
                "SELECT record_json, adopted_native_id FROM agent_session_records WHERE session_id = ?1",
                rusqlite::params![&candidate.raw_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| {
                ArchiveError::SessionNotFound(format!(
                    "orca session '{}' not found in DB",
                    candidate.raw_id
                ))
            })?;
        let parsed = parse_orca_record_json(&record_json);
        let is_open_or_active = active_sets.contains(&candidate.raw_id) || !parsed.claim_released;

        let mut chunks = Vec::new();
        let mut total_redactions = parsed.redaction_count;
        let mut journal_row_count = 0u64;
        let mut journal_max_seq = 0i64;
        let mut seq_counter = 0i64;
        let mut journal_degraded = parsed.parse_failed;

        let mut jstmt = conn.prepare(
            "SELECT ordinal, sequence, kind, message_role, payload_json, output_blob
             FROM journal_items WHERE session_id = ?1 ORDER BY ordinal ASC, sequence ASC",
        )?;
        let jrows = jstmt.query_map(rusqlite::params![&candidate.raw_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<Vec<u8>>>(5)?,
            ))
        })?;

        for row in jrows {
            let (_ord, seq, col_kind, col_role, payload_raw, output_blob) = row?;
            journal_row_count += 1;
            journal_max_seq = journal_max_seq.max(seq);

            let mut payload_val: Value = match serde_json::from_str(&payload_raw) {
                Ok(v) => v,
                Err(_) => {
                    journal_degraded = true;
                    Value::Null
                }
            };
            total_redactions += redact_json_value(&mut payload_val);

            let (blob_text, blob_rc, blob_degraded) = output_blob
                .as_deref()
                .map(decode_orca_output_blob)
                .unwrap_or_default();
            total_redactions += blob_rc;
            if blob_degraded {
                journal_degraded = true;
            }

            let (kind, role, text) = extract_journal_text(
                &payload_val,
                col_kind.as_deref(),
                col_role.as_deref(),
                &blob_text,
            );
            if text.trim().is_empty() {
                continue;
            }
            let (clean_text, r_txt) = redact_text(&text);
            total_redactions += r_txt;
            for piece in chunk_text(&clean_text, MAX_CHUNK_CHARS) {
                if chunks.len() >= MAX_SESSION_CHUNKS {
                    journal_degraded = true;
                    break;
                }
                chunks.push(SessionChunk {
                    seq: seq_counter,
                    kind: kind.clone(),
                    role: role.clone(),
                    created_at_ms: parsed.updated_at_ms,
                    text: piece,
                });
                seq_counter += 1;
            }
        }

        let dir_hash = orca_session_dir_hash(&candidate.raw_id);
        let sess_dir = self.agy_sessions_dir.join(&dir_hash);
        let source_dir_exists = sess_dir.symlink_metadata().is_ok();

        let (completeness, prepared_files, excluded_reasons, snapshot, local_source_bytes) =
            if source_dir_exists {
                let scan = scan_orca_deletion_tree_with_options(
                    &sess_dir,
                    true,
                    limits.include_orca_resume_state,
                )?;
                let staging_ctx = OrcaResumeStagingCtx {
                    staging_dir: self.staging_dir.as_deref(),
                    forbidden_archive_roots: &self.forbidden_archive_roots,
                };
                let prep = prepare_orca_session_files(&sess_dir, limits, scan, &staging_ctx)?;
                total_redactions += prep.redaction_count;
                let comp = if prep.incomplete || journal_degraded {
                    Completeness::IncompleteCapped
                } else {
                    Completeness::Full
                };
                let snap = SourceSnapshot {
                    source_dir_exists: true,
                    tree_unprunable: prep.tree_unprunable,
                    max_tree_mtime_ms: prep.max_mtime_ms,
                    updated_at_ms: parsed.updated_at_ms,
                    journal_row_count,
                    journal_max_seq,
                    agy_tail_settled: false,
                    files: prep.snapshot_files,
                    excluded_entries: prep.excluded_entries,
                };
                (
                    comp,
                    prep.prepared_files,
                    prep.excluded_reasons,
                    snap,
                    prep.total_local_bytes,
                )
            } else {
                let snap = SourceSnapshot {
                    source_dir_exists: false,
                    tree_unprunable: false,
                    max_tree_mtime_ms: 0,
                    updated_at_ms: parsed.updated_at_ms,
                    journal_row_count,
                    journal_max_seq,
                    agy_tail_settled: false,
                    files: Vec::new(),
                    excluded_entries: Vec::new(),
                };
                (Completeness::SummaryOnly, Vec::new(), Vec::new(), snap, 0)
            };

        let meta = SessionMeta {
            session_id: candidate.session_id.clone(),
            source: SourceKind::Orca,
            raw_id: candidate.raw_id.clone(),
            provider: parsed.provider,
            title: parsed.title,
            workspace: parsed.workspace,
            workspace_path_known: parsed.workspace_path_known,
            created_at_ms: parsed.created_at_ms,
            updated_at_ms: parsed.updated_at_ms,
            is_open_or_active,
            content_fingerprint: String::new(),
            completeness,
            redaction_count: total_redactions,
            local_source_bytes,
            source_snapshot: snapshot,
        };

        let mut extracted = ExtractedSession {
            meta,
            chunks,
            index_extras: Vec::new(),
            index_artifact_offset: 0,
            prepared_files,
            excluded_reasons,
            header_exceeds_limit: false,
        };
        finalize_extracted_within_limits(&mut extracted, limits);
        extracted.index_artifact_offset = extracted.index_extras.len();
        append_brain_artifact_chunks(
            &extracted.prepared_files,
            extracted.meta.updated_at_ms,
            &mut extracted.index_extras,
            extracted.chunks.len(),
        );
        Ok(extracted)
    }
}

pub struct OrcaDbLiveCheck {
    pub is_open_or_active: bool,
    pub updated_at_ms: i64,
    pub journal_row_count: u64,
    pub journal_max_seq: i64,
}

pub fn check_orca_db_live_status(
    db_path: &Path,
    raw_id: &str,
) -> Result<OrcaDbLiveCheck, ArchiveError> {
    let conn = open_orca_db_readonly(db_path)?;
    let active_sets = load_active_sets(&conn)?;
    let record_json: String = conn.query_row(
        "SELECT record_json FROM agent_session_records WHERE session_id = ?1",
        rusqlite::params![raw_id],
        |r| r.get(0),
    )?;
    let parsed = parse_orca_record_json(&record_json);
    let is_open_or_active = active_sets.contains(raw_id) || !parsed.claim_released;

    let (count, max_seq): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(MAX(sequence), 0) FROM journal_items WHERE session_id = ?1",
        rusqlite::params![raw_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    Ok(OrcaDbLiveCheck {
        is_open_or_active,
        updated_at_ms: parsed.updated_at_ms,
        journal_row_count: count.max(0) as u64,
        journal_max_seq: max_seq,
    })
}
