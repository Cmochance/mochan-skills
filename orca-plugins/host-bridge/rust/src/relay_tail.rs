//! Live session tail (`orcad` `agentSession.history` primary + single-tx SQLite journal fallback)
//! and controlled `open-session` jump executor.

#[path = "relay_tail_backfill.rs"]
mod backfill;
#[path = "relay_tail_project.rs"]
mod project;

use std::path::PathBuf;
use std::time::Duration;

use backfill::{
    backfill_older_items_from_sqlite, query_verified_turn_scope, try_orcad_same_epoch_backfill,
};
use project::{
    AnchorTurnMeta, NormalizedItem, VerifiedTurnScope, item_from_orcad_value, project_items,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::paths::check_db_and_sidecars;
use crate::protocol::Clock;
use crate::relay_focus::{find_unified_tab_for_session, is_valid_uuid, scan_allowed_bots};
pub use crate::relay_journal_facts::ProgressRoundV1;
use crate::runtime_transport::send_direct_runtime_rpc;

const SQLITE_BUSY_MS: u64 = 1_500;
const RPC_TIMEOUT_MS: u64 = 2_000;

#[derive(Debug, Clone)]
pub struct TailOptions {
    pub session_id: String,
    pub cursor_source: Option<String>,
    pub cursor_epoch: Option<String>,
    pub cursor_seq: Option<u64>,
    pub last_working: Option<bool>,
    pub last_turn_state: Option<String>,
    pub hop_send_started_at_ms: Option<u64>,
    pub baseline_turn_at_ms: Option<u64>,
    pub limit: u32,
    pub orca_data_dir: PathBuf,
    pub force_sqlite: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TailCursorV1 {
    pub source: String,
    pub epoch: String,
    pub sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolPillV1 {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub state: String,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamBlockV1 {
    pub id: String,
    pub role: String,
    pub kind: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TailOutputV1 {
    pub schema_version: u32,
    pub ok: bool,
    pub mode: String,
    pub source: String,
    pub session_id: String,
    pub awaiting_new_turn: bool,
    pub cursor: Option<TailCursorV1>,
    pub working: bool,
    pub latest_turn_state: Option<String>,
    pub tool_pills: Vec<ToolPillV1>,
    pub stream_blocks: Vec<StreamBlockV1>,
    #[serde(default)]
    pub progress_rounds: Vec<ProgressRoundV1>,
}

#[derive(Debug, Clone)]
pub struct OpenSessionOptions {
    pub kind: String,
    pub session_id: String,
    pub bot: Option<String>,
    pub worktree: Option<String>,
    pub orca_data_dir: PathBuf,
    pub orca_bots_dir: PathBuf,
}

fn parse_cursor_obj(val: Option<&Value>, source: &str) -> Option<TailCursorV1> {
    let obj = val?.as_object()?;
    let epoch = obj.get("epoch")?.as_str()?.to_string();
    let sequence = obj.get("sequence")?.as_u64()?;
    if epoch.is_empty() {
        return None;
    }
    Some(TailCursorV1 {
        source: source.to_string(),
        epoch,
        sequence,
    })
}

fn extract_orcad_latest_turn(page: &Value) -> (Option<String>, Option<AnchorTurnMeta>) {
    let Some(lt) = page.get("latestTurn").filter(|v| v.is_object()) else {
        return (None, None);
    };
    let nested = lt.get("turn").filter(|v| v.is_object());
    let state = nested
        .and_then(|t| t.get("state"))
        .or_else(|| lt.get("state"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let item_id = lt
        .get("itemId")
        .or_else(|| lt.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let turn_at_ms = nested
        .and_then(|t| t.get("startedAt"))
        .or_else(|| lt.get("startedAt"))
        .or_else(|| lt.get("observedAt"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let anchor = item_id.map(|id| AnchorTurnMeta {
        item_id: id,
        turn_at_ms,
        pos: None,
    });
    (state, anchor)
}

fn try_tail_orcad(opts: &TailOptions, limit: u32, clock: &dyn Clock) -> Option<TailOutputV1> {
    let timeout = Duration::from_millis(RPC_TIMEOUT_MS);
    if opts.cursor_source.as_deref() == Some("orcad_history")
        && let (Some(ep), Some(seq)) = (&opts.cursor_epoch, opts.cursor_seq)
    {
        let after = send_direct_runtime_rpc(
            &opts.orca_data_dir,
            "agentSession.history",
            json!({
                "sessionId": opts.session_id,
                "direction": "after",
                "cursor": { "epoch": ep, "sequence": seq },
                "limit": 1
            }),
            timeout,
            clock,
        )
        .ok()?;
        let ok = after.get("ok").and_then(Value::as_bool) == Some(true);
        let page = after.get("page")?;
        let same_epoch = page.get("epoch").and_then(Value::as_str) == Some(ep.as_str());
        let no_items = page
            .get("items")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        let no_removed = page
            .get("removedItemIds")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty);
        let no_newer = page.get("hasNewer").and_then(Value::as_bool) != Some(true);
        let working = page
            .get("working")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (latest_turn_state, _) = extract_orcad_latest_turn(page);
        let state_same = opts.last_working.is_none_or(|w| w == working)
            && opts.last_turn_state.as_deref() == latest_turn_state.as_deref();
        if ok && same_epoch && no_items && no_removed && no_newer && state_same {
            let cursor = parse_cursor_obj(page.get("liveCursor"), "orcad_history")
                .or_else(|| {
                    parse_cursor_obj(
                        page.get("window").and_then(|w| w.get("nextCursor")),
                        "orcad_history",
                    )
                })
                .or_else(|| {
                    Some(TailCursorV1 {
                        source: "orcad_history".to_string(),
                        epoch: ep.clone(),
                        sequence: seq,
                    })
                });
            return Some(TailOutputV1 {
                schema_version: 1,
                ok: true,
                mode: "unchanged".to_string(),
                source: "orcad_history".to_string(),
                session_id: opts.session_id.clone(),
                awaiting_new_turn: false,
                cursor,
                working,
                latest_turn_state,
                tool_pills: Vec::new(),
                stream_blocks: Vec::new(),
                progress_rounds: Vec::new(),
            });
        }
    }

    let tail = send_direct_runtime_rpc(
        &opts.orca_data_dir,
        "agentSession.history",
        json!({
            "sessionId": opts.session_id,
            "direction": "tail",
            "limit": limit
        }),
        timeout,
        clock,
    )
    .ok()?;
    let page = tail.get("page")?;
    let working = page
        .get("working")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (latest_turn_state, anchor_turn) = extract_orcad_latest_turn(page);
    let cursor = parse_cursor_obj(page.get("liveCursor"), "orcad_history").or_else(|| {
        parse_cursor_obj(
            page.get("window").and_then(|w| w.get("nextCursor")),
            "orcad_history",
        )
    });
    let mut items: Vec<NormalizedItem> = page
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|it| {
            it.get("parentAgentId").is_none() || it.get("parentAgentId") == Some(&Value::Null)
        })
        .filter_map(item_from_orcad_value)
        .collect();

    let orcad_epoch = page
        .get("epoch")
        .and_then(Value::as_str)
        .or_else(|| cursor.as_ref().map(|c| c.epoch.as_str()));
    let mut verified_scope: Option<VerifiedTurnScope> = None;
    if let Some(ep) = orcad_epoch
        && !ep.is_empty()
        && let Some((backfilled, scope)) = try_orcad_same_epoch_backfill(opts, ep, &items)
    {
        items = backfilled;
        verified_scope = Some(scope);
    }

    let (awaiting_new_turn, tool_pills, stream_blocks, progress_rounds) =
        project_items(items, opts, anchor_turn.as_ref(), verified_scope.as_ref());
    Some(TailOutputV1 {
        schema_version: 1,
        ok: true,
        mode: "replace".to_string(),
        source: "orcad_history".to_string(),
        session_id: opts.session_id.clone(),
        awaiting_new_turn,
        cursor,
        working,
        latest_turn_state,
        tool_pills,
        stream_blocks,
        progress_rounds,
    })
}

fn tail_sqlite_journal(
    opts: &TailOptions,
    limit: u32,
) -> Result<TailOutputV1, (i32, &'static str)> {
    let db_path = opts.orca_data_dir.join("agent-session-domain.db");
    check_db_and_sidecars(&db_path).map_err(|_| (3, "journal_db_unavailable"))?;
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| (3, "journal_db_unavailable"))?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .map_err(|_| (3, "journal_db_unavailable"))?;
    conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_MS))
        .map_err(|_| (3, "journal_db_unavailable"))?;
    conn.execute_batch("BEGIN;")
        .map_err(|_| (3, "journal_db_unavailable"))?;

    let state_row: Option<(String, i64, Option<String>)> = conn
        .query_row(
            "SELECT epoch, last_sequence, derived_turn_item_id FROM journal_chat_state \
             WHERE session_id = ?1 AND epoch IS NOT NULL",
            [&opts.session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|_| (3, "journal_query_failed"))?;

    let Some((epoch, last_seq_i64, derived_turn_id)) = state_row else {
        return Ok(TailOutputV1 {
            schema_version: 1,
            ok: true,
            mode: "replace".to_string(),
            source: "sqlite_journal".to_string(),
            session_id: opts.session_id.clone(),
            awaiting_new_turn: opts.baseline_turn_at_ms.is_some()
                || opts.hop_send_started_at_ms.is_some(),
            cursor: None,
            working: false,
            latest_turn_state: None,
            tool_pills: Vec::new(),
            stream_blocks: Vec::new(),
            progress_rounds: Vec::new(),
        });
    };
    let last_seq = u64::try_from(last_seq_i64.max(0)).unwrap_or(0);
    let cursor = Some(TailCursorV1 {
        source: "sqlite_journal".to_string(),
        epoch: epoch.clone(),
        sequence: last_seq,
    });

    if opts.cursor_source.as_deref() == Some("sqlite_journal")
        && opts.cursor_epoch.as_deref() == Some(epoch.as_str())
        && opts.cursor_seq == Some(last_seq)
    {
        return Ok(TailOutputV1 {
            schema_version: 1,
            ok: true,
            mode: "unchanged".to_string(),
            source: "sqlite_journal".to_string(),
            session_id: opts.session_id.clone(),
            awaiting_new_turn: false,
            cursor,
            working: opts.last_working.unwrap_or(false),
            latest_turn_state: opts.last_turn_state.clone(),
            tool_pills: Vec::new(),
            stream_blocks: Vec::new(),
            progress_rounds: Vec::new(),
        });
    }

    const SQL: &str = "SELECT i.item_id, i.sequence, i.sequence_index, i.ordinal, i.revision, \
            i.kind, i.message_role, i.lifecycle_state, i.turn_id, i.turn_item_id, i.payload_json, \
            (SELECT group_concat(text, '') FROM ( \
               SELECT t.text AS text FROM journal_text_tail t \
               WHERE t.session_id = i.session_id AND t.epoch = i.epoch AND t.item_id = i.item_id \
                 AND t.seq > COALESCE(json_extract(i.payload_json, '$.revision'), 0) \
               ORDER BY t.seq ASC)) AS tail_delta \
        FROM journal_items i INDEXED BY journal_items_visible_position \
        WHERE i.session_id = ?1 AND i.epoch = ?2 AND i.hidden = 0 AND i.subagent_row = 0 \
        ORDER BY i.sequence DESC, i.sequence_index DESC, i.ordinal DESC LIMIT ?3";

    let mut stmt = conn.prepare(SQL).map_err(|_| (3, "journal_query_failed"))?;
    let rows = stmt
        .query_map(
            rusqlite::params![&opts.session_id, &epoch, i64::from(limit)],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, Option<String>>(11)?,
                ))
            },
        )
        .map_err(|_| (3, "journal_query_failed"))?;

    let mut items = Vec::new();
    for row in rows.flatten() {
        let (item_id, seq, seq_idx, ordinal, turn_item_id, payload_str, tail_delta) = row;
        let Ok(payload) = serde_json::from_str::<Value>(&payload_str) else {
            continue;
        };
        let observed_at = payload
            .get("observedAt")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let body = payload.get("body").cloned().unwrap_or(Value::Null);
        let eff_turn_id = turn_item_id.or_else(|| {
            payload
                .get("turnScope")
                .and_then(|ts| ts.get("turnItemId"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        items.push(NormalizedItem {
            item_id,
            sequence: u64::try_from(seq.max(0)).unwrap_or(0),
            sequence_index: seq_idx,
            ordinal,
            observed_at,
            turn_item_id: eff_turn_id,
            body,
            tail_delta,
        });
    }
    items.reverse();

    let anchor_row: Option<(String, i64, i64, i64, String)> = derived_turn_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .and_then(|dtid| {
            conn.query_row(
                "SELECT item_id, sequence, sequence_index, ordinal, payload_json \
                 FROM journal_items \
                 WHERE session_id = ?1 AND epoch = ?2 AND item_id = ?3 \
                   AND hidden = 0 AND subagent_row = 0 AND kind = 'turn'",
                rusqlite::params![&opts.session_id, &epoch, dtid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .ok()
            .flatten()
        })
        .or_else(|| {
            conn.query_row(
                "SELECT item_id, sequence, sequence_index, ordinal, payload_json \
                 FROM journal_items INDEXED BY journal_items_visible_position \
                 WHERE session_id = ?1 AND epoch = ?2 AND hidden = 0 AND subagent_row = 0 AND kind = 'turn' \
                 ORDER BY sequence DESC, sequence_index DESC, ordinal DESC LIMIT 1",
                rusqlite::params![&opts.session_id, &epoch],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .ok()
            .flatten()
        });

    let mut latest_turn_state: Option<String> = None;
    let mut working = false;
    let anchor_turn: Option<AnchorTurnMeta> = anchor_row.and_then(|(aid, seq, sidx, ord, pstr)| {
        let payload = serde_json::from_str::<Value>(&pstr).ok()?;
        let observed_at = payload
            .get("observedAt")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let body = payload.get("body")?;
        if let Some(st) = body.get("state").and_then(Value::as_str) {
            latest_turn_state = Some(st.to_string());
            working = matches!(st, "running" | "open" | "working");
        }
        let turn_at_ms = body
            .get("startedAt")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
            .unwrap_or(observed_at);
        Some(AnchorTurnMeta {
            item_id: aid,
            turn_at_ms,
            pos: Some((u64::try_from(seq.max(0)).unwrap_or(0), sidx, ord)),
        })
    });

    let has_floor = opts.baseline_turn_at_ms.is_some() || opts.hop_send_started_at_ms.is_some();
    let verified_scope = query_verified_turn_scope(&conn, &opts.session_id, &epoch, opts);
    if has_floor
        && verified_scope
            .as_ref()
            .is_some_and(|vs| vs.qualifying_turn_ids.is_empty())
    {
        return Ok(TailOutputV1 {
            schema_version: 1,
            ok: true,
            mode: "replace".to_string(),
            source: "sqlite_journal".to_string(),
            session_id: opts.session_id.clone(),
            awaiting_new_turn: true,
            cursor,
            working,
            latest_turn_state,
            tool_pills: Vec::new(),
            stream_blocks: Vec::new(),
            progress_rounds: Vec::new(),
        });
    }
    if let Some(min_pos) = verified_scope.as_ref().and_then(|vs| vs.earliest_pos) {
        items = backfill_older_items_from_sqlite(
            &conn,
            &opts.session_id,
            &epoch,
            items,
            min_pos,
            verified_scope.as_ref(),
        );
    }

    for it in &items {
        if it.body.get("kind").and_then(Value::as_str) == Some("turn")
            && let Some(st) = it.body.get("state").and_then(Value::as_str)
        {
            latest_turn_state = Some(st.to_string());
            working = matches!(st, "running" | "open" | "working");
        }
    }

    let (awaiting_new_turn, tool_pills, stream_blocks, progress_rounds) =
        project_items(items, opts, anchor_turn.as_ref(), verified_scope.as_ref());
    Ok(TailOutputV1 {
        schema_version: 1,
        ok: true,
        mode: "replace".to_string(),
        source: "sqlite_journal".to_string(),
        session_id: opts.session_id.clone(),
        awaiting_new_turn,
        cursor,
        working,
        latest_turn_state,
        tool_pills,
        stream_blocks,
        progress_rounds,
    })
}

pub fn run_tail(
    opts: &TailOptions,
    clock: &dyn Clock,
) -> Result<TailOutputV1, (i32, &'static str)> {
    if !is_valid_uuid(&opts.session_id) {
        return Err((2, "invalid_session_id"));
    }
    let mut norm_opts = opts.clone();
    norm_opts.session_id = opts.session_id.to_ascii_lowercase();
    let limit = norm_opts.limit.clamp(1, 320);
    if !norm_opts.force_sqlite
        && let Some(out) = try_tail_orcad(&norm_opts, limit, clock)
    {
        return Ok(out);
    }
    tail_sqlite_journal(&norm_opts, limit)
}

pub fn run_open_session(
    opts: &OpenSessionOptions,
    clock: &dyn Clock,
) -> Result<Value, (i32, &'static str)> {
    if !is_valid_uuid(&opts.session_id) {
        return Err((2, "invalid_session_id"));
    }
    let sid = opts.session_id.to_ascii_lowercase();
    let timeout = Duration::from_millis(RPC_TIMEOUT_MS);
    match opts.kind.as_str() {
        "bot" => {
            let bot = opts
                .bot
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or((2, "missing_bot"))?;
            let allowed = scan_allowed_bots(&opts.orca_bots_dir);
            if !allowed.contains(bot) {
                return Err((2, "unknown_bot"));
            }
            send_direct_runtime_rpc(
                &opts.orca_data_dir,
                "bots.chats.open",
                json!({ "bot": bot, "chatId": sid, "focus": true }),
                timeout,
                clock,
            )
            .map_err(|_| (4, "host_open_failed"))?;
            Ok(json!({ "ok": true, "kind": "bot", "bot": bot, "sessionId": sid }))
        }
        "main" => {
            let Some((worktree, tab_id)) =
                find_unified_tab_for_session(&opts.orca_data_dir, &sid, opts.worktree.as_deref())
            else {
                return Err((4, "target_tab_not_found"));
            };
            if !worktree.starts_with("folder:") {
                send_direct_runtime_rpc(
                    &opts.orca_data_dir,
                    "worktree.activate",
                    json!({ "worktree": worktree }),
                    timeout,
                    clock,
                )
                .map_err(|_| (4, "host_open_failed"))?;
            }
            send_direct_runtime_rpc(
                &opts.orca_data_dir,
                "session.tabs.activate",
                json!({ "worktree": worktree, "tabId": tab_id }),
                timeout,
                clock,
            )
            .map_err(|_| (4, "host_open_failed"))?;
            send_direct_runtime_rpc(
                &opts.orca_data_dir,
                "window.focus",
                json!({}),
                timeout,
                clock,
            )
            .map_err(|_| (4, "host_open_failed"))?;
            Ok(json!({
                "ok": true,
                "kind": "main",
                "sessionId": sid,
                "worktree": worktree,
                "tabId": tab_id
            }))
        }
        _ => Err((2, "invalid_kind")),
    }
}
