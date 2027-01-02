//! Bounded same-epoch reverse SQLite backfill helpers for `relay_tail`.

use std::collections::BTreeSet;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;

use super::TailOptions;
use super::project::{
    NormalizedItem, VerifiedTurnScope, extract_assistant_message_text, item_in_verified_scope,
    turn_qualifies,
};
use crate::paths::check_db_and_sidecars;
use crate::relay_journal_facts::{MAX_TAIL_ROUNDS_BYTES, clean_conclusion_text};

const SQLITE_BUSY_MS: u64 = 1_500;
const BACKFILL_BATCH_LIMIT: i64 = 256;
const BACKFILL_MAX_BATCHES: usize = 8;

pub(super) fn query_verified_turn_scope(
    conn: &Connection,
    session_id: &str,
    epoch: &str,
    opts: &TailOptions,
) -> Option<VerifiedTurnScope> {
    let mut stmt = conn
        .prepare(
            "SELECT item_id, sequence, sequence_index, ordinal, payload_json \
             FROM journal_items INDEXED BY journal_items_visible_position \
             WHERE session_id = ?1 AND epoch = ?2 AND hidden = 0 AND subagent_row = 0 AND kind = 'turn' \
             ORDER BY sequence ASC, sequence_index ASC, ordinal ASC",
        )
        .ok()?;
    let rows = stmt
        .query_map(rusqlite::params![session_id, epoch], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .ok()?;
    let mut qualifying_turn_ids = BTreeSet::new();
    let mut earliest_pos: Option<(u64, i64, i64)> = None;
    for row in rows.flatten() {
        let (item_id, seq, seq_idx, ordinal, pstr) = row;
        let Ok(payload) = serde_json::from_str::<Value>(&pstr) else {
            continue;
        };
        let observed_at = payload
            .get("observedAt")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let turn_at_ms = payload
            .get("body")
            .and_then(|b| b.get("startedAt"))
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
            .unwrap_or(observed_at);
        if turn_qualifies(
            turn_at_ms,
            opts.baseline_turn_at_ms,
            opts.hop_send_started_at_ms,
        ) {
            qualifying_turn_ids.insert(item_id);
            let pos = (u64::try_from(seq.max(0)).unwrap_or(0), seq_idx, ordinal);
            earliest_pos = Some(match earliest_pos {
                Some(prev) => prev.min(pos),
                None => pos,
            });
        }
    }
    Some(VerifiedTurnScope {
        qualifying_turn_ids,
        earliest_pos,
    })
}

pub(super) fn backfill_older_items_from_sqlite(
    conn: &Connection,
    session_id: &str,
    epoch: &str,
    initial_items: Vec<NormalizedItem>,
    min_pos: (u64, i64, i64),
    scope: Option<&VerifiedTurnScope>,
) -> Vec<NormalizedItem> {
    let oldest_pos = initial_items
        .iter()
        .map(|it| (it.sequence, it.sequence_index, it.ordinal))
        .min();
    let Some(mut cursor_pos) = oldest_pos else {
        return initial_items;
    };
    if cursor_pos <= min_pos {
        return initial_items;
    }

    let mut seen_ids: BTreeSet<String> = initial_items.iter().map(|i| i.item_id.clone()).collect();
    let mut older: Vec<NormalizedItem> = Vec::new();
    let mut text_bytes: usize = 0;

    const BACKFILL_SQL: &str = "SELECT i.item_id, i.sequence, i.sequence_index, i.ordinal, \
            i.turn_item_id, i.payload_json, \
            (SELECT group_concat(text, '') FROM ( \
               SELECT t.text AS text FROM journal_text_tail t \
               WHERE t.session_id = i.session_id AND t.epoch = i.epoch AND t.item_id = i.item_id \
                 AND t.seq > COALESCE(json_extract(i.payload_json, '$.revision'), 0) \
               ORDER BY t.seq ASC)) AS tail_delta \
        FROM journal_items i INDEXED BY journal_items_visible_position \
        WHERE i.session_id = ?1 AND i.epoch = ?2 AND i.hidden = 0 AND i.subagent_row = 0 \
          AND (i.sequence < ?3 \
               OR (i.sequence = ?3 AND (i.sequence_index < ?4 \
                   OR (i.sequence_index = ?4 AND i.ordinal < ?5)))) \
        ORDER BY i.sequence DESC, i.sequence_index DESC, i.ordinal DESC LIMIT ?6";

    let Ok(mut stmt) = conn.prepare(BACKFILL_SQL) else {
        return initial_items;
    };

    for _ in 0..BACKFILL_MAX_BATCHES {
        let Ok(rows) = stmt.query_map(
            rusqlite::params![
                session_id,
                epoch,
                cursor_pos.0 as i64,
                cursor_pos.1,
                cursor_pos.2,
                BACKFILL_BATCH_LIMIT
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            },
        ) else {
            break;
        };

        let mut batch_count = 0usize;
        let mut last_pos = cursor_pos;
        for row in rows.flatten() {
            batch_count += 1;
            let (item_id, seq, seq_idx, ordinal, turn_item_id, payload_str, tail_delta) = row;
            let pos = (u64::try_from(seq.max(0)).unwrap_or(0), seq_idx, ordinal);
            last_pos = pos;
            if !seen_ids.insert(item_id.clone()) {
                continue;
            }
            let Ok(payload) = serde_json::from_str::<Value>(&payload_str) else {
                continue;
            };
            let observed_at = payload
                .get("observedAt")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let body = payload.get("body").cloned().unwrap_or(Value::Null);
            let eff_turn_id = turn_item_id.filter(|s| !s.is_empty()).or_else(|| {
                payload
                    .get("turnScope")
                    .and_then(|ts| ts.get("turnItemId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
            let kind = body.get("kind").and_then(Value::as_str).unwrap_or("");
            let role = body
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("assistant");
            if kind == "message"
                && role == "assistant"
                && scope.is_none_or(|vs| {
                    item_in_verified_scope(kind, &item_id, eff_turn_id.as_deref(), pos, vs)
                })
            {
                let assembled = extract_assistant_message_text(&body, tail_delta.as_deref());
                if let Some(clean) = clean_conclusion_text(&assembled) {
                    text_bytes = text_bytes.saturating_add(clean.len());
                }
            }
            older.push(NormalizedItem {
                item_id,
                sequence: pos.0,
                sequence_index: seq_idx,
                ordinal,
                observed_at,
                turn_item_id: eff_turn_id,
                body,
                tail_delta,
            });
        }

        if batch_count == 0 || last_pos <= min_pos || text_bytes >= MAX_TAIL_ROUNDS_BYTES {
            break;
        }
        cursor_pos = last_pos;
    }

    if older.is_empty() {
        return initial_items;
    }
    older.extend(initial_items);
    older.sort_by_key(|it| (it.sequence, it.sequence_index, it.ordinal));
    older
}

pub(super) fn try_orcad_same_epoch_backfill(
    opts: &TailOptions,
    orcad_epoch: &str,
    initial_items: &[NormalizedItem],
) -> Option<(Vec<NormalizedItem>, VerifiedTurnScope)> {
    let db_path = opts.orca_data_dir.join("agent-session-domain.db");
    check_db_and_sidecars(&db_path).ok()?;
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .ok()?;
    conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_MS))
        .ok()?;
    conn.execute_batch("BEGIN;").ok()?;

    let sql_epoch: Option<String> = conn
        .query_row(
            "SELECT epoch FROM journal_chat_state WHERE session_id = ?1 AND epoch IS NOT NULL",
            [&opts.session_id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if sql_epoch.as_deref() != Some(orcad_epoch) {
        return None;
    }

    let scope = query_verified_turn_scope(&conn, &opts.session_id, orcad_epoch, opts)?;
    let min_pos = scope.earliest_pos?;
    let oldest_in_window = initial_items
        .iter()
        .map(|it| (it.sequence, it.sequence_index, it.ordinal))
        .min();
    if oldest_in_window.is_some_and(|op| op <= min_pos) {
        return None;
    }
    let merged = backfill_older_items_from_sqlite(
        &conn,
        &opts.session_id,
        orcad_epoch,
        initial_items.to_vec(),
        min_pos,
        Some(&scope),
    );
    let _ = conn.execute_batch("ROLLBACK;");
    Some((merged, scope))
}
