use crate::model::{
    ArchiveError, ArchiveRecord, Completeness, ExpectedRestoreIdentity, IndexStats, LifecycleState,
    SearchBackend, SearchHit, SearchQuery, SessionChunk, SessionDetail, SessionMeta, SourceKind,
    SourceSnapshot,
};

use super::tokenize::make_snippet;

pub(super) const SESSION_SELECT_COLS: &str =
    "session_id, source, raw_id, provider, title, workspace,
    workspace_path_known, created_at_ms, updated_at_ms, summary_synced_updated_at_ms,
    is_open_at_sync, content_fingerprint, completeness, lifecycle_state, policy_version,
    credential_id, chunk_count, redaction_count, archive_rel_key, archive_sha256,
    archive_bytes, archive_store_kind, archive_root_id, cloud_uploaded, cloud_evicted,
    local_source_bytes, local_pruned_at_ms, synced_at_ms, source_snapshot_json, index_version";

pub(super) const UPSERT_SESSION_SQL: &str = "INSERT INTO sessions (
    session_id, source, raw_id, provider, title, workspace,
    workspace_path_known, created_at_ms, updated_at_ms, summary_synced_updated_at_ms,
    is_open_at_sync, content_fingerprint, completeness, lifecycle_state, policy_version,
    credential_id, chunk_count, redaction_count, archive_rel_key, archive_sha256,
    archive_bytes, archive_store_kind, archive_root_id, cloud_uploaded, cloud_evicted,
    local_source_bytes, local_pruned_at_ms, synced_at_ms, source_snapshot_json, index_version,
    fts_rowid
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6,
    ?7, ?8, ?9, ?10,
    ?11, ?12, ?13, ?14, ?15,
    ?16, ?17, ?18, ?19, ?20,
    ?21, ?22, ?23, ?24, ?25,
    ?26, ?27, ?28, ?29, ?30,
    COALESCE((SELECT MAX(fts_rowid) FROM sessions), 0) + 1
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
    credential_id=excluded.credential_id,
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
    source_snapshot_json=excluded.source_snapshot_json,
    index_version=excluded.index_version,
    fts_rowid=COALESCE(sessions.fts_rowid, excluded.fts_rowid)";

pub(super) const SEARCH_SESSIONS_FTS_SQL: &str =
    "SELECT s.session_id, s.source, s.raw_id, s.provider, s.title, s.workspace,
            s.updated_at_ms, bm25(sessions_fts) AS score,
            s.completeness, s.lifecycle_state
     FROM sessions_fts
     JOIN sessions s ON s.fts_rowid = sessions_fts.rowid
     WHERE sessions_fts MATCH ?1
       AND (?2 IS NULL OR s.provider = ?2)
       AND (?3 IS NULL OR s.source = ?3)
       AND (?4 IS NULL OR s.updated_at_ms >= ?4)
     ORDER BY score ASC, s.updated_at_ms DESC, s.session_id ASC";

pub(super) const SEARCH_CHUNKS_FTS_SQL: &str =
    "SELECT s.session_id, s.source, s.raw_id, s.provider, s.title, s.workspace,
            s.updated_at_ms, c.seq, c.kind, c.role, bm25(chunks_fts) AS score,
            c.text, s.completeness, s.lifecycle_state
     FROM chunks_fts
     JOIN chunks c ON c.id = chunks_fts.rowid
     JOIN sessions s ON s.session_id = c.session_id
     WHERE chunks_fts MATCH ?1
       AND (?2 IS NULL OR s.provider = ?2)
       AND (?3 IS NULL OR s.source = ?3)
       AND (?4 IS NULL OR c.kind = ?4)
       AND (?5 IS NULL OR s.updated_at_ms >= ?5)
     ORDER BY score ASC, s.updated_at_ms DESC, s.session_id ASC, c.seq ASC";

pub(super) const SEARCH_SESSIONS_SUBSTR_SQL: &str =
    "SELECT s.session_id, s.source, s.raw_id, s.provider, s.title, s.workspace,
            s.updated_at_ms, s.completeness, s.lifecycle_state
     FROM sessions s
     WHERE (?1 IS NULL OR s.provider = ?1)
       AND (?2 IS NULL OR s.source = ?2)
       AND (?3 IS NULL OR s.updated_at_ms >= ?3)
     ORDER BY s.updated_at_ms DESC, s.session_id ASC";

pub(super) const SEARCH_CHUNKS_SUBSTR_SQL: &str =
    "SELECT s.session_id, s.source, s.raw_id, s.provider, s.title, s.workspace,
            s.updated_at_ms, c.seq, c.kind, c.role, c.text,
            s.completeness, s.lifecycle_state
     FROM chunks c
     JOIN sessions s ON s.session_id = c.session_id
     WHERE (?1 IS NULL OR s.provider = ?1)
       AND (?2 IS NULL OR s.source = ?2)
       AND (?3 IS NULL OR c.kind = ?3)
       AND (?4 IS NULL OR s.updated_at_ms >= ?4)
     ORDER BY s.updated_at_ms DESC, s.session_id ASC, c.seq ASC";

pub(super) fn row_to_meta_hit(
    r: &rusqlite::Row<'_>,
    score: f64,
    comp_idx: usize,
    life_idx: usize,
    q_trim: &str,
) -> rusqlite::Result<SearchHit> {
    let title: String = r.get(4)?;
    let workspace: String = r.get(5)?;
    let combined = format!("{title} [{workspace}]");
    Ok(SearchHit {
        session_id: r.get(0)?,
        source: SourceKind::parse(&r.get::<_, String>(1)?).unwrap_or(SourceKind::Orca),
        raw_id: r.get(2)?,
        provider: r.get(3)?,
        title,
        workspace,
        updated_at_ms: r.get(6)?,
        chunk_seq: -1,
        kind: "meta".to_string(),
        role: "meta".to_string(),
        score,
        snippet: make_snippet(&combined, q_trim),
        completeness: Completeness::parse(&r.get::<_, String>(comp_idx)?)
            .unwrap_or(Completeness::SummaryOnly),
        lifecycle_state: LifecycleState::parse(&r.get::<_, String>(life_idx)?)
            .unwrap_or(LifecycleState::Archived),
    })
}

pub(super) fn row_to_chunk_hit(
    r: &rusqlite::Row<'_>,
    score: f64,
    text: &str,
    comp_idx: usize,
    life_idx: usize,
    q_trim: &str,
) -> rusqlite::Result<SearchHit> {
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
        score,
        snippet: make_snippet(text, q_trim),
        completeness: Completeness::parse(&r.get::<_, String>(comp_idx)?)
            .unwrap_or(Completeness::SummaryOnly),
        lifecycle_state: LifecycleState::parse(&r.get::<_, String>(life_idx)?)
            .unwrap_or(LifecycleState::Archived),
    })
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
        index_version: r.get::<_, i64>(29)? as u32,
        credential_id: r.get(15)?,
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
    fn commit_synced_session_with_artifacts(
        &mut self,
        _meta: &SessionMeta,
        _chunks: &[SessionChunk],
        _artifact_start_idx: usize,
        _record: &ArchiveRecord,
    ) -> Result<(), ArchiveError> {
        Err(self.err())
    }

    fn reindex_session_preserving_archive(
        &mut self,
        _meta: &SessionMeta,
        _chunks: &[SessionChunk],
        _artifact_start_idx: usize,
        _index_version: u32,
        _synced_at_ms: i64,
    ) -> Result<(), ArchiveError> {
        Err(self.err())
    }

    fn compact_if_needed(&mut self) -> Result<bool, ArchiveError> {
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

    fn mark_restored_in_place(
        &mut self,
        _session_id: &str,
        _expected: ExpectedRestoreIdentity<'_>,
        _local_source_bytes: u64,
        _snapshot: &SourceSnapshot,
        _restored_at_ms: i64,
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
