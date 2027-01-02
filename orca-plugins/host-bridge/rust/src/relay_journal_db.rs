//! Private two-phase read-only SQLite helpers for `relay_journal_facts`.
//! Stage 1 scans lightweight metadata + assistant text only (zero `output_blob` reads);
//! Stage 2 performs bounded (`<= 4096`) PK point-lookups for attributed `diff` rows
//! inside the same single-session read-only snapshot transaction.

use std::cell::Cell;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;

use super::clean_conclusion_text;
use crate::paths::check_db_and_sidecars;
use crate::relay_journal_diff::{MAX_RAW_DIFF_BLOB_BYTES, RawDiffRecord};

const SQLITE_BUSY_MS: u64 = 1_500;

thread_local! {
    static DIFF_BLOB_LOOKUP_COUNT: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn reset_diff_blob_lookup_count() {
    DIFF_BLOB_LOOKUP_COUNT.with(|c| c.set(0));
}

pub(super) fn diff_blob_lookup_count() -> usize {
    DIFF_BLOB_LOOKUP_COUNT.with(Cell::get)
}

pub(super) struct ReadonlyTxGuard<'a>(&'a Connection);

impl<'a> ReadonlyTxGuard<'a> {
    pub(super) fn begin(conn: &'a Connection) -> Option<Self> {
        conn.execute_batch("BEGIN;").ok()?;
        Some(Self(conn))
    }
}

impl Drop for ReadonlyTxGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("ROLLBACK;");
    }
}

pub(super) struct JournalRow {
    pub epoch: String,
    pub item_id: String,
    pub kind: String,
    pub observed_at: u64,
    pub turn_at_ms: u64,
    pub eff_turn_item_id: Option<String>,
    pub body: Value,
    pub tail_delta: Option<String>,
}

pub(super) struct DiffBlobKey {
    pub epoch: String,
    pub item_id: String,
    pub fallback_path: Option<String>,
    pub inline_patch: Option<String>,
    pub inline_truncated: bool,
}

pub(super) fn open_readonly_sqlite(path: &Path) -> Option<Connection> {
    check_db_and_sidecars(path).ok()?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .ok()?;
    conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_MS))
        .ok()?;
    Some(conn)
}

fn push_parsed_row(
    out: &mut Vec<JournalRow>,
    epoch: String,
    item_id: String,
    kind: String,
    turn_item_id: Option<String>,
    payload_str: String,
    tail_delta: Option<String>,
) {
    let Ok(payload) = serde_json::from_str::<Value>(&payload_str) else {
        return;
    };
    let observed_at = payload
        .get("observedAt")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let body = payload.get("body").cloned().unwrap_or(Value::Null);
    let turn_at_ms = body
        .get("startedAt")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .unwrap_or(observed_at);
    let eff_turn_item_id = turn_item_id.filter(|s| !s.is_empty()).or_else(|| {
        payload
            .get("turnScope")
            .and_then(|ts| ts.get("turnItemId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    out.push(JournalRow {
        epoch,
        item_id,
        kind,
        observed_at,
        turn_at_ms,
        eff_turn_item_id,
        body,
        tail_delta,
    });
}

/// Stage 1: scans lightweight metadata and assistant message text only (zero `output_blob` access).
/// Caller MUST already hold a `ReadonlyTxGuard` on `conn`.
pub(super) fn load_session_journal_metadata(conn: &Connection, sid: &str) -> Vec<JournalRow> {
    let active_epoch: Option<String> = conn
        .query_row(
            "SELECT epoch FROM journal_chat_state WHERE session_id = ?1 AND epoch IS NOT NULL",
            [sid],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();

    const STAGE1_SQL: &str = "SELECT i.epoch, i.item_id, i.kind, i.turn_item_id, i.payload_json, \
            CASE WHEN i.kind = 'message' AND (i.message_role IS NULL OR i.message_role = 'assistant') \
                 THEN (SELECT group_concat(text, '') FROM ( \
                    SELECT t.text AS text FROM journal_text_tail t \
                    WHERE t.session_id = i.session_id AND t.epoch = i.epoch AND t.item_id = i.item_id \
                      AND t.seq > COALESCE(json_extract(i.payload_json, '$.revision'), 0) \
                    ORDER BY t.seq ASC)) \
                 ELSE NULL END AS tail_delta \
        FROM journal_items i \
        WHERE i.session_id = ?1 AND (?2 IS NULL OR i.epoch = ?2) \
          AND i.hidden = 0 AND i.subagent_row = 0 \
          AND i.kind IN ('turn', 'message', 'tool-call', 'diff') \
          AND (i.kind != 'message' OR i.message_role IS NULL OR i.message_role = 'assistant') \
        ORDER BY i.sequence ASC, i.sequence_index ASC, i.ordinal ASC";

    let mut out = Vec::new();
    let Ok(mut stmt) = conn.prepare(STAGE1_SQL) else {
        return out;
    };
    let Ok(rows) = stmt.query_map(rusqlite::params![sid, active_epoch.as_deref()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<String>>(5)?,
        ))
    }) else {
        return out;
    };
    for r in rows.flatten() {
        push_parsed_row(&mut out, r.0, r.1, r.2, r.3, r.4, r.5);
    }
    out
}

/// Stage 2: bounded PK point-lookup for attributed `diff` rows within the same read-only tx.
/// Returns `None` only when `prepare` fails (e.g. minimal legacy test schema without `output_blob`).
pub(super) fn load_diff_records_for_keys(
    conn: &Connection,
    sid: &str,
    keys: &[DiffBlobKey],
) -> Option<Vec<RawDiffRecord>> {
    if keys.is_empty() {
        return Some(Vec::new());
    }
    const STAGE2_SQL: &str = "SELECT COALESCE(LENGTH(output_blob), 0), \
            CASE WHEN LENGTH(output_blob) <= ?4 THEN output_blob ELSE NULL END \
        FROM journal_items \
        WHERE session_id = ?1 AND epoch = ?2 AND item_id = ?3 \
          AND hidden = 0 AND subagent_row = 0";

    let mut stmt: Option<rusqlite::Statement<'_>> = None;
    let mut records = Vec::with_capacity(keys.len());
    for key in keys {
        if key.inline_patch.is_some() && !key.inline_truncated {
            records.push(RawDiffRecord {
                fallback_path: key.fallback_path.clone(),
                blob_len: 0,
                blob: None,
                inline_patch: key.inline_patch.clone(),
                inline_truncated: false,
            });
            continue;
        }
        let prepared = match stmt.as_mut() {
            Some(s) => s,
            None => stmt.insert(conn.prepare(STAGE2_SQL).ok()?),
        };
        DIFF_BLOB_LOOKUP_COUNT.with(|c| c.set(c.get().saturating_add(1)));
        let res = prepared
            .query_row(
                rusqlite::params![
                    sid,
                    &key.epoch,
                    &key.item_id,
                    MAX_RAW_DIFF_BLOB_BYTES as i64
                ],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<Vec<u8>>>(1)?)),
            )
            .optional();
        match res {
            Ok(Some((blen_i64, blob))) => {
                let blob_len = usize::try_from(blen_i64.max(0)).unwrap_or(0);
                records.push(RawDiffRecord {
                    fallback_path: key.fallback_path.clone(),
                    blob_len,
                    blob,
                    inline_patch: key.inline_patch.clone(),
                    inline_truncated: key.inline_truncated,
                });
            }
            Ok(None) | Err(_) => {
                records.push(RawDiffRecord {
                    fallback_path: key.fallback_path.clone(),
                    blob_len: 0,
                    blob: None,
                    inline_patch: key.inline_patch.clone(),
                    inline_truncated: key.inline_truncated,
                });
            }
        }
    }
    Some(records)
}

pub(super) fn query_orchestration_reply(conn: &Connection, req_msg_id: &str) -> Option<String> {
    let mut stmt = conn
        .prepare("SELECT body FROM messages WHERE reply_to = ?1 ORDER BY sequence DESC LIMIT 8")
        .ok()?;
    let rows = stmt
        .query_map([req_msg_id], |r| r.get::<_, Option<String>>(0))
        .ok()?;
    for body in rows.flatten().flatten() {
        if let Some(clean) = clean_conclusion_text(&body) {
            return Some(clean);
        }
    }
    None
}
