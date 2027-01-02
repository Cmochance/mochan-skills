use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::model::{ArchiveError, SCHEMA_VERSION};

use super::tokenize::segment_for_fts;

const V2_TABLES_SQL: &str = "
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
    credential_id TEXT NOT NULL,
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
    source_snapshot_json TEXT NOT NULL,
    index_version INTEGER NOT NULL DEFAULT 2,
    fts_rowid INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS chunks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    kind TEXT NOT NULL,
    role TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    text TEXT NOT NULL,
    is_index_artifact INTEGER NOT NULL DEFAULT 0
);
";

const V2_INDEXES_FTS_TRIGGERS_SQL: &str = "
CREATE INDEX IF NOT EXISTS idx_sessions_raw_id ON sessions(raw_id);
CREATE INDEX IF NOT EXISTS idx_sessions_lifecycle ON sessions(lifecycle_state, source, updated_at_ms);
CREATE UNIQUE INDEX IF NOT EXISTS idx_sessions_fts_rowid ON sessions(fts_rowid);
CREATE INDEX IF NOT EXISTS idx_chunks_session_seq ON chunks(session_id, seq);

CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
    fts_text,
    content='',
    contentless_delete=1,
    tokenize='unicode61 remove_diacritics 2'
);

CREATE VIRTUAL TABLE IF NOT EXISTS sessions_fts USING fts5(
    fts_title,
    fts_workspace,
    content='',
    contentless_delete=1,
    tokenize='unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks BEGIN
    DELETE FROM chunks_fts WHERE rowid = old.id;
END;

CREATE TRIGGER IF NOT EXISTS sessions_ad AFTER DELETE ON sessions BEGIN
    DELETE FROM sessions_fts WHERE rowid = old.fts_rowid;
END;
";

const DROP_LEGACY_FTS_SQL: &str = "
DROP TRIGGER IF EXISTS chunks_ai;
DROP TRIGGER IF EXISTS chunks_ad;
DROP TRIGGER IF EXISTS chunks_au;
DROP TRIGGER IF EXISTS sessions_ad;
DROP TABLE IF EXISTS chunks_fts;
DROP TABLE IF EXISTS sessions_fts;
";

fn table_exists(conn: &Connection, table: &str) -> Result<bool, ArchiveError> {
    let exists: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![table],
        |r| r.get(0),
    )?;
    Ok(exists != 0)
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, ArchiveError> {
    let sql = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_fts_layout_v2(conn: &Connection) -> Result<bool, ArchiveError> {
    let table_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type = 'table'
           AND name IN ('schema_meta', 'sessions', 'chunks', 'chunks_fts', 'sessions_fts')",
        [],
        |r| r.get(0),
    )?;
    if table_count != 5 {
        return Ok(false);
    }
    if !table_has_column(conn, "sessions", "fts_rowid")? {
        return Ok(false);
    }
    let layout: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'fts_layout_version'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(layout.as_deref() == Some("2"))
}

fn run_v2_migration_tx(conn: &mut Connection) -> Result<(), ArchiveError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if is_fts_layout_v2(&tx)? {
        tx.commit()?;
        return Ok(());
    }

    if !table_exists(&tx, "sessions")? {
        tx.execute_batch(V2_TABLES_SQL)?;
        tx.execute_batch(V2_INDEXES_FTS_TRIGGERS_SQL)?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_meta(key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION.to_string()],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('fts_layout_version', '2')",
            [],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('needs_vacuum', '0')",
            [],
        )?;
        tx.commit()?;
        return Ok(());
    }

    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    if !table_has_column(&tx, "sessions", "index_version")? {
        tx.execute_batch(
            "ALTER TABLE sessions ADD COLUMN index_version INTEGER NOT NULL DEFAULT 1;",
        )?;
    }
    if !table_has_column(&tx, "sessions", "fts_rowid")? {
        tx.execute_batch("ALTER TABLE sessions ADD COLUMN fts_rowid INTEGER;")?;
    }
    tx.execute_batch("UPDATE sessions SET fts_rowid = rowid WHERE fts_rowid IS NULL;")?;

    tx.execute_batch(DROP_LEGACY_FTS_SQL)?;

    if !table_exists(&tx, "chunks")? {
        tx.execute_batch(
            "CREATE TABLE chunks (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
                seq INTEGER NOT NULL,
                kind TEXT NOT NULL,
                role TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                text TEXT NOT NULL,
                is_index_artifact INTEGER NOT NULL DEFAULT 0
            );",
        )?;
    } else {
        if table_has_column(&tx, "chunks", "fts_text")? {
            tx.execute_batch("ALTER TABLE chunks DROP COLUMN fts_text;")?;
        }
        if !table_has_column(&tx, "chunks", "is_index_artifact")? {
            tx.execute_batch(
                "ALTER TABLE chunks ADD COLUMN is_index_artifact INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
    }

    tx.execute_batch(V2_INDEXES_FTS_TRIGGERS_SQL)?;

    {
        let mut sel = tx.prepare("SELECT id, text FROM chunks ORDER BY id ASC")?;
        let mut ins = tx.prepare("INSERT INTO chunks_fts(rowid, fts_text) VALUES (?1, ?2)")?;
        let mut rows = sel.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let text: String = row.get(1)?;
            let fts = segment_for_fts(&text);
            ins.execute(params![id, fts])?;
        }
    }

    {
        let mut sel =
            tx.prepare("SELECT fts_rowid, title, workspace FROM sessions ORDER BY fts_rowid ASC")?;
        let mut ins = tx.prepare(
            "INSERT INTO sessions_fts(rowid, fts_title, fts_workspace) VALUES (?1, ?2, ?3)",
        )?;
        let mut rows = sel.query([])?;
        while let Some(row) = rows.next()? {
            let fts_rowid: i64 = row.get(0)?;
            let title: String = row.get(1)?;
            let workspace: String = row.get(2)?;
            let fts_title = segment_for_fts(&title);
            let fts_workspace = segment_for_fts(&workspace);
            ins.execute(params![fts_rowid, fts_title, fts_workspace])?;
        }
    }

    tx.execute(
        "INSERT OR IGNORE INTO schema_meta(key, value) VALUES ('schema_version', ?1)",
        params![SCHEMA_VERSION.to_string()],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('fts_layout_version', '2')",
        [],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('needs_vacuum', '1')",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

/// Ensures the SQLite database is on v2 (`contentless_delete=1` dual FTS5 without `chunks.fts_text`).
/// Read-only fast path acquires zero write locks when already on v2.
pub(super) fn ensure_v2_schema(conn: &mut Connection) -> Result<(), ArchiveError> {
    if is_fts_layout_v2(conn)? {
        return Ok(());
    }
    conn.busy_timeout(Duration::from_millis(15_000))?;
    let res = run_v2_migration_tx(conn);
    let restore_res = conn.busy_timeout(Duration::from_millis(3_000));
    res?;
    restore_res?;
    Ok(())
}
