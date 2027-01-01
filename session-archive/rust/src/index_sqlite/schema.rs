use crate::model::{
    ArchiveError, ArchiveRecord, Completeness, IndexStats, LifecycleState, SearchBackend,
    SearchHit, SearchQuery, SessionChunk, SessionDetail, SessionMeta, SourceKind, SourceSnapshot,
};
use crate::redact::redact_text;

pub(super) const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS schema_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    source TEXT NOT NULL,
    raw_id TEXT NOT NULL,
    provider TEXT NOT NULL,
    title TEXT NOT NULL,
    workspace TEXT NOT NULL,
    workspace_path_known INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    summary_synced_updated_at_ms INTEGER NOT NULL,
    is_open_at_sync INTEGER NOT NULL,
    content_fingerprint TEXT NOT NULL,
    completeness TEXT NOT NULL,
    lifecycle_state TEXT NOT NULL,
    policy_version INTEGER NOT NULL,
    recipient_pubkey TEXT NOT NULL,
    chunk_count INTEGER NOT NULL,
    redaction_count INTEGER NOT NULL,
    archive_rel_key TEXT NOT NULL,
    archive_sha256 TEXT NOT NULL,
    archive_bytes INTEGER NOT NULL,
    archive_store_kind TEXT NOT NULL,
    archive_root_id TEXT NOT NULL,
    cloud_uploaded INTEGER NOT NULL,
    cloud_evicted INTEGER NOT NULL,
    local_source_bytes INTEGER NOT NULL,
    local_pruned_at_ms INTEGER,
    synced_at_ms INTEGER NOT NULL,
    source_snapshot_json TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sessions_raw_id ON sessions(raw_id);
CREATE INDEX IF NOT EXISTS idx_sessions_lifecycle ON sessions(lifecycle_state, source, updated_at_ms);

CREATE TABLE IF NOT EXISTS chunks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    kind TEXT NOT NULL,
    role TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    text TEXT NOT NULL,
    fts_text TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_chunks_session_seq ON chunks(session_id, seq);

CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
    fts_text,
    content='chunks',
    content_rowid='id',
    tokenize='unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks BEGIN
    INSERT INTO chunks_fts(rowid, fts_text) VALUES (new.id, new.fts_text);
END;

CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks BEGIN
    INSERT INTO chunks_fts(chunks_fts, rowid, fts_text) VALUES ('delete', old.id, old.fts_text);
END;

CREATE TRIGGER IF NOT EXISTS chunks_au AFTER UPDATE ON chunks BEGIN
    INSERT INTO chunks_fts(chunks_fts, rowid, fts_text) VALUES ('delete', old.id, old.fts_text);
    INSERT INTO chunks_fts(rowid, fts_text) VALUES (new.id, new.fts_text);
END;
";

pub(super) const SESSION_SELECT_COLS: &str =
    "session_id, source, raw_id, provider, title, workspace,
    workspace_path_known, created_at_ms, updated_at_ms, summary_synced_updated_at_ms,
    is_open_at_sync, content_fingerprint, completeness, lifecycle_state, policy_version,
    recipient_pubkey, chunk_count, redaction_count, archive_rel_key, archive_sha256,
    archive_bytes, archive_store_kind, archive_root_id, cloud_uploaded, cloud_evicted,
    local_source_bytes, local_pruned_at_ms, synced_at_ms, source_snapshot_json";

pub(super) const UPSERT_SESSION_SQL: &str = "INSERT INTO sessions (
    session_id, source, raw_id, provider, title, workspace,
    workspace_path_known, created_at_ms, updated_at_ms, summary_synced_updated_at_ms,
    is_open_at_sync, content_fingerprint, completeness, lifecycle_state, policy_version,
    recipient_pubkey, chunk_count, redaction_count, archive_rel_key, archive_sha256,
    archive_bytes, archive_store_kind, archive_root_id, cloud_uploaded, cloud_evicted,
    local_source_bytes, local_pruned_at_ms, synced_at_ms, source_snapshot_json
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6,
    ?7, ?8, ?9, ?10,
    ?11, ?12, ?13, ?14, ?15,
    ?16, ?17, ?18, ?19, ?20,
    ?21, ?22, ?23, ?24, ?25,
    ?26, ?27, ?28, ?29
)
ON CONFLICT(session_id) DO UPDATE SET
    source=excluded.source,
    raw_id=excluded.raw_id,
    provider=excluded.provider,
    title=excluded.title,
    workspace=excluded.workspace,
    workspace_path_known=excluded.workspace_path_known,
    created_at_ms=excluded.created_at_ms,
    updated_at_ms=excluded.updated_at_ms,
    summary_synced_updated_at_ms=excluded.summary_synced_updated_at_ms,
    is_open_at_sync=excluded.is_open_at_sync,
    content_fingerprint=excluded.content_fingerprint,
    completeness=excluded.completeness,
    lifecycle_state=excluded.lifecycle_state,
    policy_version=excluded.policy_version,
    recipient_pubkey=excluded.recipient_pubkey,
    chunk_count=excluded.chunk_count,
    redaction_count=excluded.redaction_count,
    archive_rel_key=excluded.archive_rel_key,
    archive_sha256=excluded.archive_sha256,
    archive_bytes=excluded.archive_bytes,
    archive_store_kind=excluded.archive_store_kind,
    archive_root_id=excluded.archive_root_id,
    cloud_uploaded=excluded.cloud_uploaded,
    cloud_evicted=excluded.cloud_evicted,
    local_source_bytes=excluded.local_source_bytes,
    local_pruned_at_ms=excluded.local_pruned_at_ms,
    synced_at_ms=excluded.synced_at_ms,
    source_snapshot_json=excluded.source_snapshot_json";

pub(super) const SEARCH_FTS_SQL: &str =
    "SELECT s.session_id, s.source, s.raw_id, s.provider, s.title, s.workspace,
            s.updated_at_ms, c.seq, c.kind, c.role, bm25(chunks_fts) AS score,
            c.text, s.completeness, s.lifecycle_state
     FROM chunks_fts
     JOIN chunks c ON c.id = chunks_fts.rowid
     JOIN sessions s ON s.session_id = c.session_id
     WHERE chunks_fts MATCH ?1
       AND (?2 IS NULL OR s.provider = ?2)
       AND (?3 IS NULL OR s.source = ?3)
       AND (?4 IS NULL OR INSTR(LOWER(s.workspace), ?4) > 0)
       AND (?5 IS NULL OR c.kind = ?5)
       AND (?6 IS NULL OR s.updated_at_ms >= ?6)
     ORDER BY score ASC, s.updated_at_ms DESC
     LIMIT ?7";

pub(super) const SEARCH_SUBSTR_SQL: &str =
    "SELECT s.session_id, s.source, s.raw_id, s.provider, s.title, s.workspace,
            s.updated_at_ms, c.seq, c.kind, c.role, 0.0 AS score,
            c.text, s.completeness, s.lifecycle_state
     FROM chunks c
     JOIN sessions s ON s.session_id = c.session_id
     WHERE INSTR(LOWER(c.text), ?1) > 0
       AND (?2 IS NULL OR s.provider = ?2)
       AND (?3 IS NULL OR s.source = ?3)
       AND (?4 IS NULL OR INSTR(LOWER(s.workspace), ?4) > 0)
       AND (?5 IS NULL OR c.kind = ?5)
       AND (?6 IS NULL OR s.updated_at_ms >= ?6)
     ORDER BY s.updated_at_ms DESC, c.seq ASC
     LIMIT ?7";

pub(super) fn row_to_hit(r: &rusqlite::Row<'_>, q_trim: &str) -> rusqlite::Result<SearchHit> {
    let text: String = r.get(11)?;
    Ok(SearchHit {
        session_id: r.get(0)?,
        source: SourceKind::parse(&r.get::<_, String>(1)?).unwrap_or(SourceKind::Orca),
        raw_id: r.get(2)?,
        provider: r.get(3)?,
        title: r.get(4)?,
        workspace: r.get(5)?,
        updated_at_ms: r.get(6)?,
        chunk_seq: r.get(7)?,
        kind: r.get(8)?,
        role: r.get(9)?,
        score: r.get(10)?,
        snippet: make_snippet(&text, q_trim),
        completeness: Completeness::parse(&r.get::<_, String>(12)?)
            .unwrap_or(Completeness::SummaryOnly),
        lifecycle_state: LifecycleState::parse(&r.get::<_, String>(13)?)
            .unwrap_or(LifecycleState::Archived),
    })
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF)
}

pub fn segment_cjk_for_fts(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    let mut prev_space = true;
    for ch in input.chars() {
        if is_cjk(ch) {
            if !prev_space {
                out.push(' ');
            }
            out.push(ch);
            out.push(' ');
            prev_space = true;
        } else if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

pub(super) fn build_fts_match_expr(raw_query: &str) -> Option<String> {
    let seg = segment_cjk_for_fts(raw_query);
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in seg.chars() {
        if ch.is_alphanumeric() || is_cjk(ch) || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    if tokens.is_empty() {
        return None;
    }
    let quoted: Vec<String> = tokens
        .into_iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    Some(quoted.join(" AND "))
}

pub(super) fn row_to_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<ArchiveRecord> {
    let source_str: String = r.get(1)?;
    let comp_str: String = r.get(12)?;
    let life_str: String = r.get(13)?;
    let snap_json: String = r.get(28)?;
    Ok(ArchiveRecord {
        session_id: r.get(0)?,
        source: SourceKind::parse(&source_str).unwrap_or(SourceKind::Orca),
        raw_id: r.get(2)?,
        provider: r.get(3)?,
        title: r.get(4)?,
        workspace: r.get(5)?,
        workspace_path_known: r.get::<_, i64>(6)? != 0,
        created_at_ms: r.get(7)?,
        updated_at_ms: r.get(8)?,
        summary_synced_updated_at_ms: r.get(9)?,
        is_open_at_sync: r.get::<_, i64>(10)? != 0,
        content_fingerprint: r.get(11)?,
        completeness: Completeness::parse(&comp_str).unwrap_or(Completeness::SummaryOnly),
        lifecycle_state: LifecycleState::parse(&life_str).unwrap_or(LifecycleState::Archived),
        policy_version: r.get::<_, i64>(14)? as u32,
        recipient_pubkey: r.get(15)?,
        chunk_count: r.get::<_, i64>(16)? as usize,
        redaction_count: r.get::<_, i64>(17)? as usize,
        archive_rel_key: r.get(18)?,
        archive_sha256: r.get(19)?,
        archive_bytes: r.get::<_, i64>(20)? as u64,
        archive_store_kind: r.get(21)?,
        archive_root_id: r.get(22)?,
        cloud_uploaded: r.get::<_, i64>(23)? != 0,
        cloud_evicted: r.get::<_, i64>(24)? != 0,
        local_source_bytes: r.get::<_, i64>(25)? as u64,
        local_pruned_at_ms: r.get(26)?,
        synced_at_ms: r.get(27)?,
        source_snapshot: serde_json::from_str::<SourceSnapshot>(&snap_json).unwrap_or_default(),
    })
}

pub(super) fn make_snippet(text: &str, needle: &str) -> String {
    let (clean, _) = redact_text(text);
    let compact: String = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let nlow = needle.trim().to_lowercase();
    if !nlow.is_empty() {
        let mut lower = String::with_capacity(compact.len());
        let mut byte_to_char_idx = Vec::with_capacity(compact.len());
        for (char_idx, ch) in compact.chars().enumerate() {
            for lc in ch.to_lowercase() {
                let len = lc.len_utf8();
                lower.push(lc);
                byte_to_char_idx.extend(std::iter::repeat_n(char_idx, len));
            }
        }
        if let Some(byte_pos) = lower.find(&nlow) {
            let match_char = byte_to_char_idx[byte_pos];
            let start_char = match_char.saturating_sub(40);
            return compact.chars().skip(start_char).take(220).collect();
        }
    }
    compact.chars().take(220).collect()
}

pub struct PgHybridStub {
    pub dsn_env: String,
}

impl PgHybridStub {
    fn err(&self) -> ArchiveError {
        ArchiveError::PgHybridNotConfigured(format!(
            "search_backend.kind='pg_hybrid' is reserved for phase 2 (dsn_env='{}'); use 'sqlite_fts5'",
            self.dsn_env
        ))
    }
}

impl SearchBackend for PgHybridStub {
    fn commit_synced_session(
        &mut self,
        _meta: &SessionMeta,
        _chunks: &[SessionChunk],
        _record: &ArchiveRecord,
    ) -> Result<(), ArchiveError> {
        Err(self.err())
    }

    fn update_summary_only_preserving_archive(
        &mut self,
        _meta: &SessionMeta,
        _chunks: &[SessionChunk],
        _synced_at_ms: i64,
    ) -> Result<(), ArchiveError> {
        Err(self.err())
    }

    fn refresh_source_snapshot_preserving_archive(
        &mut self,
        _session_id: &str,
        _is_open_at_sync: bool,
        _local_source_bytes: u64,
        _snapshot: &SourceSnapshot,
        _synced_at_ms: i64,
    ) -> Result<(), ArchiveError> {
        Err(self.err())
    }

    fn search(&self, _query: &SearchQuery) -> Result<Vec<SearchHit>, ArchiveError> {
        Err(self.err())
    }

    fn get_session(
        &self,
        _id_or_raw: &str,
        _kind_filter: Option<&str>,
        _max_chunks: usize,
    ) -> Result<Option<SessionDetail>, ArchiveError> {
        Err(self.err())
    }

    fn get_record_exact(&self, _session_id: &str) -> Result<Option<ArchiveRecord>, ArchiveError> {
        Err(self.err())
    }

    fn mark_prune_pending(&mut self, _session_id: &str) -> Result<(), ArchiveError> {
        Err(self.err())
    }

    fn mark_pruned(
        &mut self,
        _session_id: &str,
        _pruned_at_ms: i64,
        _reclaimed_bytes: u64,
    ) -> Result<(), ArchiveError> {
        Err(self.err())
    }

    fn list_prune_pending(&self) -> Result<Vec<ArchiveRecord>, ArchiveError> {
        Err(self.err())
    }

    fn list_prune_candidates(
        &self,
        _cutoff_ms: i64,
        _source_filter: Option<SourceKind>,
    ) -> Result<Vec<ArchiveRecord>, ArchiveError> {
        Err(self.err())
    }

    fn stats(&self) -> Result<IndexStats, ArchiveError> {
        Err(self.err())
    }
}
