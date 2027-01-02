mod migrate;
mod schema;
mod search;
mod tokenize;

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::config::Config;
use crate::fs_guard::{anchor_to_cwd, ensure_parent_dir_exists, parent_dir_or_cwd};
use crate::model::{
    ArchiveError, ArchiveRecord, ExpectedRestoreIdentity, INDEX_VERSION, IndexStats,
    MAX_SESSION_CHUNKS, SearchBackend, SearchHit, SearchQuery, SessionChunk, SessionDetail,
    SessionMeta, SourceKind, SourceSnapshot,
};
use schema::{SESSION_SELECT_COLS, UPSERT_SESSION_SQL, row_to_record};
use search::execute_search;

pub use schema::PgHybridStub;
pub use tokenize::{segment_cjk_for_fts, segment_for_fts};

pub struct SqliteFtsBackend {
    conn: Connection,
}

fn assert_regular_or_missing_db_path(path: &Path) -> Result<(), ArchiveError> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(ArchiveError::RuntimeIo(format!(
            "cannot inspect sqlite path '{}': {e}",
            path.display()
        ))),
        Ok(m) if m.file_type().is_symlink() || !m.file_type().is_file() => {
            Err(ArchiveError::SafetyRefused(format!(
                "sqlite path must not be a symlink or non-file: {}",
                path.display()
            )))
        }
        Ok(_) => Ok(()),
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn upsert_sessions_fts(
    tx: &Transaction<'_>,
    sess_rowid: i64,
    title: &str,
    workspace: &str,
) -> Result<(), ArchiveError> {
    tx.execute(
        "DELETE FROM sessions_fts WHERE rowid = ?1",
        params![sess_rowid],
    )?;
    let fts_title = segment_for_fts(title);
    let fts_workspace = segment_for_fts(workspace);
    tx.execute(
        "INSERT INTO sessions_fts(rowid, fts_title, fts_workspace) VALUES (?1, ?2, ?3)",
        params![sess_rowid, fts_title, fts_workspace],
    )?;
    Ok(())
}

fn insert_chunks_with_fts(
    tx: &Transaction<'_>,
    session_id: &str,
    chunks: &[SessionChunk],
    artifact_start_idx: usize,
    contiguous_seq: bool,
) -> Result<(), ArchiveError> {
    let mut ins_chunk = tx.prepare(
        "INSERT INTO chunks(session_id, seq, kind, role, created_at_ms, text, is_index_artifact)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    let mut ins_fts = tx.prepare("INSERT INTO chunks_fts(rowid, fts_text) VALUES (?1, ?2)")?;
    for (idx, ch) in chunks.iter().enumerate() {
        let seq = if contiguous_seq { idx as i64 } else { ch.seq };
        let is_artifact = i64::from(idx >= artifact_start_idx);
        ins_chunk.execute(params![
            session_id,
            seq,
            ch.kind,
            ch.role,
            ch.created_at_ms,
            ch.text,
            is_artifact,
        ])?;
        let row_id = tx.last_insert_rowid();
        let fts = segment_for_fts(&ch.text);
        ins_fts.execute(params![row_id, fts])?;
    }
    Ok(())
}

impl SqliteFtsBackend {
    pub fn open(db_path: &Path) -> Result<Self, ArchiveError> {
        let anchored = anchor_to_cwd(db_path)?;
        let parent = parent_dir_or_cwd(&anchored)?;
        ensure_parent_dir_exists(&parent)?;
        assert_regular_or_missing_db_path(&anchored)?;
        assert_regular_or_missing_db_path(&append_suffix(&anchored, "-wal"))?;
        assert_regular_or_missing_db_path(&append_suffix(&anchored, "-shm"))?;
        let mut conn = Connection::open(&anchored)?;
        fs::set_permissions(&anchored, fs::Permissions::from_mode(0o600))?;
        conn.busy_timeout(Duration::from_millis(3000))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
        migrate::ensure_v2_schema(&mut conn)?;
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
    fn commit_synced_session_with_artifacts(
        &mut self,
        _meta: &SessionMeta,
        chunks: &[SessionChunk],
        artifact_start_idx: usize,
        record: &ArchiveRecord,
    ) -> Result<(), ArchiveError> {
        let snap_json = serde_json::to_string(&record.source_snapshot)
            .map_err(|e| ArchiveError::RuntimeIo(e.to_string()))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            UPSERT_SESSION_SQL,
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
                record.credential_id,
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
                i64::from(record.index_version),
            ],
        )?;
        let sess_rowid: i64 = tx.query_row(
            "SELECT fts_rowid FROM sessions WHERE session_id = ?1",
            params![record.session_id],
            |r| r.get(0),
        )?;
        upsert_sessions_fts(&tx, sess_rowid, &record.title, &record.workspace)?;

        tx.execute(
            "DELETE FROM chunks WHERE session_id = ?1",
            params![record.session_id],
        )?;
        insert_chunks_with_fts(&tx, &record.session_id, chunks, artifact_start_idx, false)?;
        tx.commit()?;
        Ok(())
    }

    fn reindex_session_preserving_archive(
        &mut self,
        meta: &SessionMeta,
        chunks: &[SessionChunk],
        artifact_start_idx: usize,
        index_version: u32,
        synced_at_ms: i64,
    ) -> Result<(), ArchiveError> {
        let snap_json = serde_json::to_string(&meta.source_snapshot)
            .map_err(|e| ArchiveError::RuntimeIo(e.to_string()))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE sessions SET
                title = ?2,
                workspace = ?3,
                workspace_path_known = ?4,
                summary_synced_updated_at_ms = ?5,
                is_open_at_sync = ?6,
                chunk_count = ?7,
                local_source_bytes = ?8,
                source_snapshot_json = ?9,
                index_version = ?10,
                synced_at_ms = ?11
             WHERE session_id = ?1",
            params![
                meta.session_id,
                meta.title,
                meta.workspace,
                i64::from(meta.workspace_path_known),
                meta.updated_at_ms,
                i64::from(meta.is_open_or_active),
                chunks.len() as i64,
                meta.local_source_bytes as i64,
                snap_json,
                i64::from(index_version),
                synced_at_ms,
            ],
        )?;
        if updated == 0 {
            return Err(ArchiveError::SessionNotFound(format!(
                "session '{}' not found for reindex",
                meta.session_id
            )));
        }
        let sess_rowid: i64 = tx.query_row(
            "SELECT fts_rowid FROM sessions WHERE session_id = ?1",
            params![meta.session_id],
            |r| r.get(0),
        )?;
        upsert_sessions_fts(&tx, sess_rowid, &meta.title, &meta.workspace)?;
        tx.execute(
            "DELETE FROM chunks WHERE session_id = ?1",
            params![meta.session_id],
        )?;
        insert_chunks_with_fts(&tx, &meta.session_id, chunks, artifact_start_idx, false)?;
        tx.commit()?;
        Ok(())
    }

    fn compact_if_needed(&mut self) -> Result<bool, ArchiveError> {
        let needs: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'needs_vacuum'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if needs.as_deref() == Some("1") {
            self.conn.execute_batch("VACUUM;")?;
            self.conn.execute(
                "INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('needs_vacuum', '0')",
                [],
            )?;
            return Ok(true);
        }
        Ok(false)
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
        let (sess_rowid, cur_title, cur_workspace, cur_summary_updated): (
            i64,
            String,
            String,
            i64,
        ) = tx
            .query_row(
                "SELECT fts_rowid, title, workspace, summary_synced_updated_at_ms
                 FROM sessions WHERE session_id = ?1",
                params![meta.session_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .ok_or_else(|| {
                ArchiveError::SessionNotFound(format!(
                    "session '{}' not found for summary update",
                    meta.session_id
                ))
            })?;

        let summary_changed = meta.title != cur_title
            || meta.workspace != cur_workspace
            || meta.updated_at_ms != cur_summary_updated;
        if !summary_changed {
            tx.execute(
                "UPDATE sessions SET
                    index_version = ?2,
                    is_open_at_sync = ?3,
                    synced_at_ms = ?4
                 WHERE session_id = ?1",
                params![
                    meta.session_id,
                    i64::from(INDEX_VERSION),
                    i64::from(meta.is_open_or_active),
                    synced_at_ms,
                ],
            )?;
            upsert_sessions_fts(&tx, sess_rowid, &cur_title, &cur_workspace)?;
            tx.commit()?;
            return Ok(());
        }

        let preserved_ids: Vec<i64> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM chunks
                 WHERE session_id = ?1 AND is_index_artifact = 1
                 ORDER BY seq ASC, id ASC",
            )?;
            stmt.query_map(params![meta.session_id], |r| r.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?
        };

        tx.execute(
            "DELETE FROM chunks WHERE session_id = ?1 AND is_index_artifact = 0",
            params![meta.session_id],
        )?;

        let journal_budget = MAX_SESSION_CHUNKS.saturating_sub(preserved_ids.len());
        let kept_journal = &chunks[..chunks.len().min(journal_budget)];
        insert_chunks_with_fts(
            &tx,
            &meta.session_id,
            kept_journal,
            kept_journal.len(),
            true,
        )?;

        {
            let mut upd = tx.prepare("UPDATE chunks SET seq = ?1 WHERE id = ?2")?;
            for (offset, chunk_id) in preserved_ids.iter().enumerate() {
                upd.execute(params![(kept_journal.len() + offset) as i64, chunk_id])?;
            }
        }

        let total_chunks = kept_journal.len() + preserved_ids.len();
        tx.execute(
            "UPDATE sessions SET
                title = ?2,
                workspace = ?3,
                workspace_path_known = ?4,
                updated_at_ms = ?5,
                summary_synced_updated_at_ms = ?5,
                is_open_at_sync = ?6,
                chunk_count = ?7,
                index_version = ?8,
                synced_at_ms = ?9
             WHERE session_id = ?1",
            params![
                meta.session_id,
                meta.title,
                meta.workspace,
                i64::from(meta.workspace_path_known),
                meta.updated_at_ms,
                i64::from(meta.is_open_or_active),
                total_chunks as i64,
                i64::from(INDEX_VERSION),
                synced_at_ms,
            ],
        )?;
        upsert_sessions_fts(&tx, sess_rowid, &meta.title, &meta.workspace)?;
        tx.commit()?;
        Ok(())
    }

    fn refresh_source_snapshot_preserving_archive(
        &mut self,
        session_id: &str,
        is_open_at_sync: bool,
        local_source_bytes: u64,
        snapshot: &SourceSnapshot,
        synced_at_ms: i64,
    ) -> Result<(), ArchiveError> {
        let snap_json =
            serde_json::to_string(snapshot).map_err(|e| ArchiveError::RuntimeIo(e.to_string()))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE sessions SET
                is_open_at_sync = ?2,
                local_source_bytes = ?3,
                source_snapshot_json = ?4,
                synced_at_ms = ?5
             WHERE session_id = ?1",
            params![
                session_id,
                i64::from(is_open_at_sync),
                local_source_bytes as i64,
                snap_json,
                synced_at_ms,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, ArchiveError> {
        execute_search(&self.conn, query)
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

    fn mark_restored_in_place(
        &mut self,
        session_id: &str,
        expected: ExpectedRestoreIdentity<'_>,
        local_source_bytes: u64,
        snapshot: &SourceSnapshot,
        restored_at_ms: i64,
    ) -> Result<(), ArchiveError> {
        let snap_json =
            serde_json::to_string(snapshot).map_err(|e| ArchiveError::RuntimeIo(e.to_string()))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE sessions SET
                lifecycle_state = 'archived',
                is_open_at_sync = 0,
                local_pruned_at_ms = NULL,
                local_source_bytes = ?2,
                source_snapshot_json = ?3,
                synced_at_ms = ?4
             WHERE session_id = ?1
               AND archive_rel_key = ?5
               AND archive_sha256 = ?6
               AND content_fingerprint = ?7
               AND lifecycle_state IN ('pruned', 'archived')",
            params![
                session_id,
                local_source_bytes as i64,
                snap_json,
                restored_at_ms,
                expected.archive_rel_key,
                expected.archive_sha256,
                expected.content_fingerprint,
            ],
        )?;
        if updated != 1 {
            return Err(ArchiveError::SafetyRefused(format!(
                "conditional index update for in-place restore of '{session_id}' matched {updated} row(s) (expected 1)"
            )));
        }
        tx.commit()?;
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
