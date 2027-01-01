mod tree_scan;

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::config::PackagingConfig;
use crate::model::{
    ArchiveError, Completeness, ExtractedSession, MAX_CHUNK_CHARS, MAX_JSONL_LINE_BYTES,
    MAX_SESSION_CHUNKS, POLICY_VERSION, SessionCandidate, SessionChunk, SessionMeta, SessionSource,
    SourceFilter, SourceKind, SourceSnapshot, canonical_session_id, compute_content_fingerprint,
    orca_session_dir_hash,
};
use crate::redact::{chunk_text, redact_json_value, redact_text};

pub use tree_scan::{LiveTreeScan, scan_orca_deletion_tree};
pub(crate) use tree_scan::{
    file_mtime_ms, file_mtime_ns, prepare_brain_files, walk_brain_tree_for_scan,
};

pub struct OrcaSource {
    pub db_path: PathBuf,
    pub agy_sessions_dir: PathBuf,
}

impl OrcaSource {
    pub fn new(db_path: PathBuf, agy_sessions_dir: PathBuf) -> Self {
        Self {
            db_path,
            agy_sessions_dir,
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
        if let Ok(mut stmt) = conn.prepare(sql)
            && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
        {
            for id in rows.flatten() {
                active.insert(id);
            }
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
}

fn parse_orca_record_json(raw_json: &str) -> ParsedOrcaRecord {
    let val: Value = serde_json::from_str(raw_json).unwrap_or(Value::Null);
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
    }
}

pub fn decode_orca_output_blob(blob: &[u8]) -> (String, usize) {
    if blob.is_empty() {
        return (String::new(), 0);
    }
    let max_decode = MAX_JSONL_LINE_BYTES as u64;
    let decoded_raw =
        if blob.len() >= 5 && blob[0] == 0x01 && blob[1..5] == [0x28, 0xB5, 0x2F, 0xFD] {
            match zstd::stream::read::Decoder::new(&blob[1..]) {
                Ok(dec) => {
                    let mut out = Vec::new();
                    let _ = dec.take(max_decode + 1).read_to_end(&mut out);
                    let truncated = out.len() as u64 > max_decode;
                    if truncated {
                        out.truncate(max_decode as usize);
                    }
                    let s = String::from_utf8_lossy(&out).into_owned();
                    let mut text = serde_json::from_str::<String>(&s).unwrap_or(s);
                    if truncated {
                        text.push_str("\n[TRUNCATED_OUTPUT_BLOB]");
                    }
                    text
                }
                Err(_) => "[UNDECODABLE_ZSTD_OUTPUT_BLOB]".to_string(),
            }
        } else {
            let slice = if blob[0] == 0x00 { &blob[1..] } else { blob };
            let capped = &slice[..slice.len().min(max_decode as usize)];
            String::from_utf8_lossy(capped).into_owned()
        };
    redact_text(&decoded_raw)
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

            let mut payload_val: Value = serde_json::from_str(&payload_raw).unwrap_or(Value::Null);
            total_redactions += redact_json_value(&mut payload_val);

            let (blob_text, blob_rc) = output_blob
                .as_deref()
                .map(decode_orca_output_blob)
                .unwrap_or_default();
            total_redactions += blob_rc;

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
                let scan = scan_orca_deletion_tree(&sess_dir)?;
                let prep = prepare_brain_files(&sess_dir, "brain", limits, scan);
                total_redactions += prep.redaction_count;
                let comp = if prep.incomplete {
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

        let fingerprint = compute_content_fingerprint(
            POLICY_VERSION,
            parsed.updated_at_ms,
            journal_row_count,
            journal_max_seq,
            source_dir_exists,
            &snapshot.files,
        );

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
            content_fingerprint: fingerprint,
            completeness,
            redaction_count: total_redactions,
            local_source_bytes,
            source_snapshot: snapshot,
        };

        Ok(ExtractedSession {
            meta,
            chunks,
            prepared_files,
            excluded_reasons,
        })
    }
}

fn extract_journal_text(
    payload: &Value,
    col_kind: Option<&str>,
    col_role: Option<&str>,
    blob_text: &str,
) -> (String, String, String) {
    let body = payload.get("body").unwrap_or(payload);
    let kind = body
        .get("kind")
        .and_then(Value::as_str)
        .or(col_kind)
        .unwrap_or("message")
        .to_string();
    let role = body
        .get("role")
        .and_then(Value::as_str)
        .or(col_role)
        .unwrap_or("assistant")
        .to_string();

    let mut parts = Vec::new();
    match kind.as_str() {
        "message" => {
            if let Some(blocks) = body.get("blocks").and_then(Value::as_array) {
                for blk in blocks {
                    if let Some(t) = blk.get("text").and_then(Value::as_str)
                        && !t.trim().is_empty()
                    {
                        parts.push(t.to_string());
                    }
                }
            } else if let Some(t) = body.get("text").and_then(Value::as_str) {
                parts.push(t.to_string());
            }
        }
        "tool-call" => {
            if let Some(name) = body.get("name").and_then(Value::as_str) {
                parts.push(format!("tool:{name}"));
            }
            if let Some(inp) = body.get("input")
                && !inp.is_null()
            {
                parts.push(inp.to_string());
            }
            if let Some(out) = body.get("output").and_then(Value::as_str)
                && !out.is_empty()
            {
                parts.push(out.to_string());
            }
            if !blob_text.is_empty() {
                parts.push(blob_text.to_string());
            }
        }
        "diff" => {
            if let Some(path) = body.get("path").and_then(Value::as_str) {
                parts.push(format!("diff:{path}"));
            }
            if !blob_text.is_empty() {
                parts.push(blob_text.to_string());
            }
        }
        "status" | "question" => {
            if let Some(t) = body
                .get("text")
                .or_else(|| body.get("message"))
                .or_else(|| body.get("prompt"))
                .and_then(Value::as_str)
            {
                parts.push(t.to_string());
            } else if !blob_text.is_empty() {
                parts.push(blob_text.to_string());
            }
        }
        _ => {
            if let Some(t) = body.get("text").and_then(Value::as_str) {
                parts.push(t.to_string());
            }
            if !blob_text.is_empty() {
                parts.push(blob_text.to_string());
            }
        }
    }
    (kind, role, parts.join("\n"))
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
