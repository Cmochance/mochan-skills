mod schema;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::config::Config;
use crate::fs_guard::ensure_dir_0700;
use crate::model::{
    ArchiveError, ArchiveRecord, Completeness, IndexStats, LifecycleState, SCHEMA_VERSION,
    SearchBackend, SearchHit, SearchQuery, SessionChunk, SessionDetail, SessionMeta, SourceKind,
};
use schema::{SCHEMA_SQL, SESSION_SELECT_COLS, build_fts_match_expr, make_snippet, row_to_record};

pub use schema::{PgHybridStub, segment_cjk_for_fts};

pub struct SqliteFtsBackend {
    conn: Connection,
}

impl SqliteFtsBackend {
    pub fn open(db_path: &Path) -> Result<Self, ArchiveError> {
        if let Some(parent) = db_path.parent() {
            ensure_dir_0700(parent)?;
        }
        let conn = Connection::open(db_path)?;
        let _ = fs::set_permissions(db_path, fs::Permissions::from_mode(0o600));
        conn.busy_timeout(Duration::from_millis(3000))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
        conn.execute_batch(SCHEMA_SQL)?;
        conn.execute(
            "INSERT OR IGNORE INTO schema_meta(key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION.to_string()],
        )?;
        Ok(Self { conn })
    }

    fn resolve_session_id(&self, id_or_raw: &str) -> Result<Option<String>, ArchiveError> {
        let exact: Option<String> = self
            .conn
            .query_row(
                "SELECT session_id FROM sessions WHERE session_id = ?1",
                params![id_or_raw],
                |r| r.get(0),
            )
            .optional()?;
        if exact.is_some() {
            return Ok(exact);
        }
        let mut stmt = self
            .conn
            .prepare("SELECT session_id FROM sessions WHERE raw_id = ?1 ORDER BY session_id ASC")?;
        let matches: Vec<String> = stmt
            .query_map(params![id_or_raw], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        match matches.len() {
            0 => Ok(None),
            1 => Ok(Some(matches[0].clone())),
            _ => Err(ArchiveError::InvalidArgs(format!(
                "ambiguous raw session id '{id_or_raw}' matches multiple sources: {}",
                matches.join(", ")
            ))),
        }
    }
}

impl SearchBackend for SqliteFtsBackend {
    fn commit_synced_session(
        &mut self,
        _meta: &SessionMeta,
        chunks: &[SessionChunk],
        record: &ArchiveRecord,
    ) -> Result<(), ArchiveError> {
        let snap_json = serde_json::to_string(&record.source_snapshot)
            .map_err(|e| ArchiveError::RuntimeIo(e.to_string()))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO sessions (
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
                source_snapshot_json=excluded.source_snapshot_json",
            params![
                record.session_id,
                record.source.as_str(),
                record.raw_id,
                record.provider,
                record.title,
                record.workspace,
                i64::from(record.workspace_path_known),
                record.created_at_ms,
                record.updated_at_ms,
                record.summary_synced_updated_at_ms,
                i64::from(record.is_open_at_sync),
                record.content_fingerprint,
                record.completeness.as_str(),
                record.lifecycle_state.as_str(),
                i64::from(record.policy_version),
                record.recipient_pubkey,
                chunks.len() as i64,
                record.redaction_count as i64,
                record.archive_rel_key,
                record.archive_sha256,
                record.archive_bytes as i64,
                record.archive_store_kind,
                record.archive_root_id,
                i64::from(record.cloud_uploaded),
                i64::from(record.cloud_evicted),
                record.local_source_bytes as i64,
                record.local_pruned_at_ms,
                record.synced_at_ms,
                snap_json,
            ],
        )?;

        tx.execute(
            "DELETE FROM chunks WHERE session_id = ?1",
            params![record.session_id],
        )?;
        {
            let mut ins = tx.prepare(
                "INSERT INTO chunks(session_id, seq, kind, role, created_at_ms, text, fts_text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for ch in chunks {
                let fts = segment_cjk_for_fts(&ch.text);
                ins.execute(params![
                    record.session_id,
                    ch.seq,
                    ch.kind,
                    ch.role,
                    ch.created_at_ms,
                    ch.text,
                    fts,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn update_summary_only_preserving_archive(
        &mut self,
        meta: &SessionMeta,
        chunks: &[SessionChunk],
        synced_at_ms: i64,
    ) -> Result<(), ArchiveError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE sessions SET
                title = ?2,
                updated_at_ms = ?3,
                summary_synced_updated_at_ms = ?3,
                is_open_at_sync = ?4,
                chunk_count = ?5,
                synced_at_ms = ?6
             WHERE session_id = ?1",
            params![
                meta.session_id,
                meta.title,
                meta.updated_at_ms,
                i64::from(meta.is_open_or_active),
                chunks.len() as i64,
                synced_at_ms,
            ],
        )?;
        tx.execute(
            "DELETE FROM chunks WHERE session_id = ?1",
            params![meta.session_id],
        )?;
        {
            let mut ins = tx.prepare(
                "INSERT INTO chunks(session_id, seq, kind, role, created_at_ms, text, fts_text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for ch in chunks {
                let fts = segment_cjk_for_fts(&ch.text);
                ins.execute(params![
                    meta.session_id,
                    ch.seq,
                    ch.kind,
                    ch.role,
                    ch.created_at_ms,
                    ch.text,
                    fts,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, ArchiveError> {
        let limit = if query.limit == 0 {
            20
        } else {
            query.limit.min(500)
        } as i64;
        let q_trim = query.query.trim();
        if q_trim.is_empty() {
            return Err(ArchiveError::InvalidArgs(
                "search query cannot be empty".to_string(),
            ));
        }
        let source_filter = query.source.map(|s| s.as_str().to_string());
        let workspace_lower = query.workspace.as_deref().map(str::to_lowercase);

        let mut hits = Vec::new();
        if let Some(fts_expr) = build_fts_match_expr(q_trim) {
            let sql = "SELECT s.session_id, s.source, s.raw_id, s.provider, s.title, s.workspace,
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
            if let Ok(mut stmt) = self.conn.prepare(sql)
                && let Ok(rows) = stmt.query_map(
                    params![
                        fts_expr,
                        query.provider,
                        source_filter,
                        workspace_lower,
                        query.kind,
                        query.since_ms,
                        limit,
                    ],
                    |r| row_to_hit(r, q_trim),
                )
            {
                for h in rows.flatten() {
                    hits.push(h);
                }
            }
        }

        if hits.is_empty() {
            let needle_lower = q_trim.to_lowercase();
            let sql = "SELECT s.session_id, s.source, s.raw_id, s.provider, s.title, s.workspace,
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
            let mut stmt = self.conn.prepare(sql)?;
            let rows = stmt.query_map(
                params![
                    needle_lower,
                    query.provider,
                    source_filter,
                    workspace_lower,
                    query.kind,
                    query.since_ms,
                    limit,
                ],
                |r| row_to_hit(r, q_trim),
            )?;
            for h in rows.flatten() {
                hits.push(h);
            }
        }
        Ok(hits)
    }

    fn get_session(
        &self,
        id_or_raw: &str,
        kind_filter: Option<&str>,
        max_chunks: usize,
    ) -> Result<Option<SessionDetail>, ArchiveError> {
        let Some(sid) = self.resolve_session_id(id_or_raw)? else {
            return Ok(None);
        };
        let Some(record) = self.get_record_exact(&sid)? else {
            return Ok(None);
        };
        let total_chunk_count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE session_id = ?1 AND (?2 IS NULL OR kind = ?2)",
            params![sid, kind_filter],
            |r| r.get(0),
        )?;
        let mut stmt = self.conn.prepare(
            "SELECT seq, kind, role, created_at_ms, text
             FROM chunks
             WHERE session_id = ?1 AND (?2 IS NULL OR kind = ?2)
             ORDER BY seq ASC
             LIMIT ?3",
        )?;
        let chunks: Vec<SessionChunk> = stmt
            .query_map(params![sid, kind_filter, max_chunks as i64], |r| {
                Ok(SessionChunk {
                    seq: r.get(0)?,
                    kind: r.get(1)?,
                    role: r.get(2)?,
                    created_at_ms: r.get(3)?,
                    text: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let total = total_chunk_count.max(0) as usize;
        let returned = chunks.len();
        Ok(Some(SessionDetail {
            record,
            total_chunk_count: total,
            returned_chunk_count: returned,
            truncated: returned < total,
            chunks,
        }))
    }

    fn get_record_exact(&self, session_id: &str) -> Result<Option<ArchiveRecord>, ArchiveError> {
        let sql = format!("SELECT {SESSION_SELECT_COLS} FROM sessions WHERE session_id = ?1");
        self.conn
            .query_row(&sql, params![session_id], row_to_record)
            .optional()
            .map_err(Into::into)
    }

    fn mark_prune_pending(&mut self, session_id: &str) -> Result<(), ArchiveError> {
        self.conn.execute(
            "UPDATE sessions SET lifecycle_state = 'prune_pending' WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(())
    }

    fn mark_pruned(
        &mut self,
        session_id: &str,
        pruned_at_ms: i64,
        _reclaimed_bytes: u64,
    ) -> Result<(), ArchiveError> {
        self.conn.execute(
            "UPDATE sessions SET lifecycle_state = 'pruned', local_pruned_at_ms = ?2 WHERE session_id = ?1",
            params![session_id, pruned_at_ms],
        )?;
        Ok(())
    }

    fn list_prune_pending(&self) -> Result<Vec<ArchiveRecord>, ArchiveError> {
        let sql = format!(
            "SELECT {SESSION_SELECT_COLS} FROM sessions WHERE lifecycle_state = 'prune_pending' ORDER BY session_id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map([], row_to_record)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn list_prune_candidates(
        &self,
        cutoff_ms: i64,
        source_filter: Option<SourceKind>,
    ) -> Result<Vec<ArchiveRecord>, ArchiveError> {
        let src_str = source_filter.map(|s| s.as_str().to_string());
        let sql = format!(
            "SELECT {SESSION_SELECT_COLS} FROM sessions
             WHERE lifecycle_state IN ('archived', 'prune_pending')
               AND source != 'codex'
               AND updated_at_ms <= ?1
               AND (?2 IS NULL OR source = ?2)
             ORDER BY updated_at_ms ASC, session_id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![cutoff_ms, src_str], row_to_record)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn stats(&self) -> Result<IndexStats, ArchiveError> {
        let mut st = IndexStats::default();
        self.conn.query_row(
            "SELECT
                COUNT(*),
                SUM(CASE WHEN completeness = 'full' THEN 1 ELSE 0 END),
                SUM(CASE WHEN completeness = 'summary_only' THEN 1 ELSE 0 END),
                SUM(CASE WHEN completeness = 'incomplete_capped' THEN 1 ELSE 0 END),
                SUM(CASE WHEN lifecycle_state = 'archived' THEN 1 ELSE 0 END),
                SUM(CASE WHEN lifecycle_state = 'prune_pending' THEN 1 ELSE 0 END),
                SUM(CASE WHEN lifecycle_state = 'pruned' THEN 1 ELSE 0 END),
                SUM(CASE WHEN cloud_uploaded = 1 THEN 1 ELSE 0 END),
                SUM(CASE WHEN cloud_evicted = 1 THEN 1 ELSE 0 END),
                COALESCE(SUM(archive_bytes), 0),
                COALESCE(SUM(local_source_bytes), 0),
                COALESCE(SUM(CASE WHEN lifecycle_state = 'pruned' THEN local_source_bytes ELSE 0 END), 0)
             FROM sessions",
            [],
            |r| {
                st.total_sessions = r.get::<_, i64>(0).unwrap_or(0).max(0) as usize;
                st.full_sessions = r.get::<_, Option<i64>>(1)?.unwrap_or(0).max(0) as usize;
                st.summary_only_sessions = r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as usize;
                st.incomplete_capped_sessions =
                    r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as usize;
                st.archived_sessions = r.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as usize;
                st.prune_pending_sessions =
                    r.get::<_, Option<i64>>(5)?.unwrap_or(0).max(0) as usize;
                st.pruned_sessions = r.get::<_, Option<i64>>(6)?.unwrap_or(0).max(0) as usize;
                st.cloud_uploaded_sessions =
                    r.get::<_, Option<i64>>(7)?.unwrap_or(0).max(0) as usize;
                st.cloud_evicted_sessions =
                    r.get::<_, Option<i64>>(8)?.unwrap_or(0).max(0) as usize;
                st.total_archive_bytes = r.get::<_, i64>(9).unwrap_or(0).max(0) as u64;
                st.total_local_source_bytes = r.get::<_, i64>(10).unwrap_or(0).max(0) as u64;
                st.reclaimed_local_bytes = r.get::<_, i64>(11).unwrap_or(0).max(0) as u64;
                Ok(())
            },
        )?;
        let chunks: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
        st.total_chunks = chunks.max(0) as usize;
        Ok(st)
    }
}

fn row_to_hit(r: &rusqlite::Row<'_>, q_trim: &str) -> rusqlite::Result<SearchHit> {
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

pub fn open_search_backend(cfg: &Config) -> Result<Box<dyn SearchBackend>, ArchiveError> {
    match cfg.search_backend.kind.as_str() {
        "sqlite_fts5" => Ok(Box::new(SqliteFtsBackend::open(&cfg.index_db_path()?)?)),
        "pg_hybrid" => Ok(Box::new(PgHybridStub {
            dsn_env: cfg.search_backend.pg_dsn_env.clone(),
        })),
        other => Err(ArchiveError::InvalidConfig(format!(
            "unsupported search_backend.kind '{other}'"
        ))),
    }
}
