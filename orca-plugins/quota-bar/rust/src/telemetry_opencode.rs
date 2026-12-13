//! Read-only incremental OpenCode SQLite telemetry scanner (V1 / early V2 / split V2).
//! Projects only scalar fields inside SQLite C layer; prompts, responses, and tool payloads never cross FFI.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Instant,
};

use rusqlite::{Connection, Row, types::ValueRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    model::{ProbePaths, ProviderTab, hash_account_tag},
    orca_accounts::valid_id,
    telemetry_model::{
        CompactRequestEvent, Context, Id, ToolIntervals, hash, model_id, session_id,
    },
    telemetry_orca_session::{self as orca, Member},
};

const MAX_TOKEN_CLAMP: u64 = 1_000_000_000_000;
const MAX_CONFIG_BYTES: u64 = 512 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenCodeSessionCarryV1 {
    pub turns: u32,
    pub steps: u32,
    pub compactions: u32,
    pub parent: Option<Id>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenCodeDbCursorV1 {
    pub dev: u64,
    pub ino: u64,
    pub cursor_epoch: u64,
    pub stamp: String,
    pub high_water_ms: i64,
    pub msg_count: u64,
    #[serde(default)]
    pub sessions: BTreeMap<Id, OpenCodeSessionCarryV1>,
    #[serde(default)]
    pub providers: BTreeMap<String, String>,
}

pub struct OpenCodeScan {
    pub basis_dev: u64,
    pub basis_ino: u64,
    pub basis_epoch: u64,
    pub full_rescan: bool,
    pub next: OpenCodeDbCursorV1,
    pub events: Vec<CompactRequestEvent>,
}

#[derive(Debug, Clone, Default)]
pub struct ConfigContextLimits {
    exact: BTreeMap<(String, String), u64>,
    unique_by_model: BTreeMap<String, Option<u64>>,
}

impl ConfigContextLimits {
    pub fn lookup(&self, provider: Option<&str>, model: &str) -> Option<u64> {
        let model_lower = model.to_ascii_lowercase();
        if let Some(p) = provider
            && let Some(&ctx) = self
                .exact
                .get(&(p.to_ascii_lowercase(), model_lower.clone()))
        {
            return Some(ctx);
        }
        self.unique_by_model.get(&model_lower).copied().flatten()
    }
}

pub fn sanitize_opencode_model(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let tail = trimmed.rsplit_once('/').map_or(trimmed, |(_, t)| t);
    model_id(tail)
}

pub fn sanitize_provider_slug(raw: &str) -> Option<String> {
    let s = raw.trim();
    (!s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
    .then(|| s.to_owned())
}

pub fn load_config_context_limits(config_path: &Path) -> ConfigContextLimits {
    let mut limits = ConfigContextLimits::default();
    let Ok(f) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(config_path)
    else {
        return limits;
    };
    let Ok(meta) = f.metadata() else {
        return limits;
    };
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return limits;
    }
    let mut buf = Vec::new();
    if f.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut buf).is_err()
        || buf.len() as u64 > MAX_CONFIG_BYTES
    {
        return limits;
    }
    let Ok(root) = serde_json::from_slice::<Value>(&buf) else {
        return limits;
    };
    for key in ["provider", "providers"] {
        let Some(providers) = root.get(key).and_then(Value::as_object) else {
            continue;
        };
        for (prov_name, prov_val) in providers {
            let Some(prov_slug) = sanitize_provider_slug(prov_name) else {
                continue;
            };
            let prov_lower = prov_slug.to_ascii_lowercase();
            let Some(models) = prov_val.get("models").and_then(Value::as_object) else {
                continue;
            };
            for (model_key, model_val) in models {
                let Some(ctx) = model_val
                    .pointer("/limit/context")
                    .and_then(Value::as_u64)
                    .filter(|&n| n > 0 && n <= MAX_TOKEN_CLAMP)
                else {
                    continue;
                };
                let Some(clean_model) = sanitize_opencode_model(model_key) else {
                    continue;
                };
                let model_lower = clean_model.to_ascii_lowercase();
                limits
                    .exact
                    .insert((prov_lower.clone(), model_lower.clone()), ctx);
                limits
                    .unique_by_model
                    .entry(model_lower)
                    .and_modify(|slot| {
                        if *slot != Some(ctx) {
                            *slot = None;
                        }
                    })
                    .or_insert(Some(ctx));
            }
        }
    }
    limits
}

pub fn default_context_window(model: &str) -> Option<u64> {
    let m = model
        .trim()
        .rsplit_once('/')
        .map_or(model.trim(), |(_, t)| t)
        .to_ascii_lowercase();
    if m.starts_with("gemini-4-") || m.starts_with("gemini-3.") || m.starts_with("gemini-3-") {
        Some(1_048_576)
    } else if m.starts_with("subq-savant-1.4") {
        Some(4_194_304)
    } else if m.starts_with("claude-opus-5-5")
        || m.starts_with("claude-opus-5.5")
        || m.starts_with("claude-sonnet-5-5")
        || m.starts_with("claude-sonnet-5.5")
    {
        Some(1_000_000)
    } else if m.starts_with("gpt-6.3-astra")
        || m.starts_with("gpt-6.2-sol")
        || m.starts_with("gpt-5")
    {
        Some(400_000)
    } else {
        None
    }
}

fn val_u64(v: ValueRef<'_>) -> u64 {
    match v {
        ValueRef::Integer(i) if i > 0 => (i as u64).min(MAX_TOKEN_CLAMP),
        ValueRef::Real(f) if f.is_finite() && f > 0.0 => (f.round() as u64).min(MAX_TOKEN_CLAMP),
        _ => 0,
    }
}

fn val_i64(v: ValueRef<'_>) -> Option<i64> {
    match v {
        ValueRef::Integer(i) => Some(i),
        ValueRef::Real(f) if f.is_finite() => Some(f.round() as i64),
        _ => None,
    }
}

fn val_f64(v: ValueRef<'_>) -> Option<f64> {
    match v {
        ValueRef::Real(f) if f.is_finite() => Some(f),
        ValueRef::Integer(i) => Some(i as f64),
        _ => None,
    }
}

fn val_str(v: ValueRef<'_>) -> Option<String> {
    match v {
        ValueRef::Text(b) => std::str::from_utf8(b).ok().map(str::to_owned),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum Schema {
    V2 {
        has_part: bool,
    },
    V1 {
        has_part: bool,
        has_parent_id: bool,
        has_fork_id: bool,
    },
}

fn detect_schema(conn: &Connection) -> Option<Schema> {
    let mut tables = BTreeSet::new();
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table'")
        .ok()?;
    for name in stmt
        .query_map([], |r| r.get::<_, String>(0))
        .ok()?
        .flatten()
    {
        tables.insert(name);
    }
    if tables.contains("session_v2") && tables.contains("session_message") {
        return Some(Schema::V2 {
            has_part: tables.contains("session_part"),
        });
    }
    if tables.contains("session") && tables.contains("message") {
        let mut cols = BTreeSet::new();
        if let Ok(mut q) = conn.prepare("PRAGMA table_info(session)")
            && let Ok(col_rows) = q.query_map([], |r| r.get::<_, String>(1))
        {
            cols.extend(col_rows.flatten());
        }
        return Some(Schema::V1 {
            has_part: tables.contains("part"),
            has_parent_id: cols.contains("parent_id"),
            has_fork_id: cols.contains("fork_session_id"),
        });
    }
    None
}

#[derive(Default)]
struct ToolAcc {
    intervals: ToolIntervals,
    count: u32,
}

struct RawAssistantRow {
    msg_id: String,
    session_id: String,
    row_created: i64,
    parent_id: Option<String>,
    model_raw: Option<String>,
    provider_raw: Option<String>,
    cost_raw: Option<f64>,
    input: u64,
    output: u64,
    reasoning: u64,
    cache_read: u64,
    cache_write: u64,
    total: u64,
    time_created: Option<i64>,
    time_first_token: Option<i64>,
    time_streamed: Option<i64>,
    time_completed: Option<i64>,
    error_type: Option<String>,
}

fn record_tool_row(
    map: &mut HashMap<String, ToolAcc>,
    mid: String,
    r: &Row<'_>,
    col_offset: usize,
) -> rusqlite::Result<()> {
    let part_created = val_i64(r.get_ref(col_offset)?).unwrap_or(0);
    let fork_id = val_str(r.get_ref(col_offset + 1)?);
    let sess_created = val_i64(r.get_ref(col_offset + 2)?);
    if fork_id.is_some() && sess_created.is_some_and(|cut| part_created < cut) {
        return Ok(());
    }
    let start = val_i64(r.get_ref(col_offset + 3)?);
    let end = val_i64(r.get_ref(col_offset + 4)?);
    let acc = map.entry(mid).or_default();
    acc.count = acc.count.saturating_add(1);
    if let (Some(s), Some(e)) = (start, end)
        && e > s
        && s > 0
    {
        acc.intervals.add(s, e);
    }
    Ok(())
}

fn collect_tool_spans(
    conn: &Connection,
    schema: Schema,
    full_rescan: bool,
    msg_ids: &BTreeSet<String>,
    deadline: Instant,
) -> Option<HashMap<String, ToolAcc>> {
    let mut map: HashMap<String, ToolAcc> = HashMap::new();
    let (from_where, start_expr, end_expr) = match schema {
        Schema::V2 { has_part: false }
        | Schema::V1 {
            has_part: false, ..
        } => return Some(map),
        Schema::V2 { has_part: true } => (
            "FROM session_part p LEFT JOIN session_v2 s ON s.id = p.session_id \
             WHERE p.type = 'tool' AND json_valid(p.data) = 1",
            "COALESCE(json_extract(p.data, '$.time.ran'), json_extract(p.data, '$.time.created'))",
            "json_extract(p.data, '$.time.completed')",
        ),
        Schema::V1 { has_part: true, .. } => (
            "FROM part p LEFT JOIN session s ON s.id = p.session_id \
             WHERE json_valid(p.data) = 1 AND json_extract(p.data, '$.type') = 'tool'",
            "COALESCE(json_extract(p.data, '$.state.time.start'), json_extract(p.data, '$.time.ran'), json_extract(p.data, '$.time.created'))",
            "COALESCE(json_extract(p.data, '$.state.time.end'), json_extract(p.data, '$.time.completed'))",
        ),
    };
    let fork_expr = match schema {
        Schema::V2 { .. }
        | Schema::V1 {
            has_fork_id: true, ..
        } => "s.fork_session_id",
        Schema::V1 {
            has_fork_id: false, ..
        } => "NULL",
    };

    if full_rescan {
        let sql = format!(
            "SELECT p.message_id, p.time_created, {fork_expr}, s.time_created, {start_expr}, {end_expr} {from_where}"
        );
        let mut stmt = conn.prepare(&sql).ok()?;
        let mut rows = stmt.query([]).ok()?;
        while let Some(r) = rows.next().ok()? {
            if Instant::now() >= deadline {
                return None;
            }
            let Some(mid) = val_str(r.get_ref(0).ok()?) else {
                continue;
            };
            if msg_ids.contains(&mid) {
                record_tool_row(&mut map, mid, r, 1).ok()?;
            }
        }
    } else {
        let sql = format!(
            "SELECT p.time_created, {fork_expr}, s.time_created, {start_expr}, {end_expr} {from_where} AND p.message_id = ?1"
        );
        let mut stmt = conn.prepare(&sql).ok()?;
        for mid in msg_ids {
            if Instant::now() >= deadline {
                return None;
            }
            let mut rows = stmt.query([mid.as_str()]).ok()?;
            while let Some(r) = rows.next().ok()? {
                record_tool_row(&mut map, mid.clone(), r, 0).ok()?;
            }
        }
    }
    Some(map)
}

fn recompute_session_carries(
    conn: &Connection,
    schema: Schema,
    affected_sids: &BTreeSet<String>,
    sessions: &mut BTreeMap<Id, OpenCodeSessionCarryV1>,
    deadline: Instant,
) -> Option<()> {
    let (sql_sess, sql_msg, sql_part_comp) = match schema {
        Schema::V2 { has_part } => (
            "SELECT parent_id, fork_session_id, time_created FROM session_v2 WHERE id = ?1".into(),
            "SELECT \
                COALESCE(SUM(CASE WHEN type = 'user' THEN 1 ELSE 0 END), 0), \
                COALESCE(SUM(CASE WHEN type = 'assistant' THEN 1 ELSE 0 END), 0), \
                COALESCE(SUM(CASE WHEN type = 'compaction' THEN 1 ELSE 0 END), 0) \
             FROM session_message \
             WHERE session_id = ?1 AND json_valid(data) = 1 AND (?2 IS NULL OR time_created >= ?2)",
            has_part.then_some(
                "SELECT COUNT(*) FROM session_part \
                 WHERE session_id = ?1 AND type = 'compaction' AND (?2 IS NULL OR time_created >= ?2)",
            ),
        ),
        Schema::V1 {
            has_part,
            has_parent_id,
            has_fork_id,
        } => {
            let p_col = if has_parent_id { "parent_id" } else { "NULL" };
            let f_col = if has_fork_id { "fork_session_id" } else { "NULL" };
            (
                format!("SELECT {p_col}, {f_col}, time_created FROM session WHERE id = ?1"),
                "SELECT \
                    COALESCE(SUM(CASE WHEN json_extract(data, '$.role') = 'user' THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN json_extract(data, '$.role') = 'assistant' THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN json_extract(data, '$.role') = 'compaction' THEN 1 ELSE 0 END), 0) \
                 FROM message \
                 WHERE session_id = ?1 AND json_valid(data) = 1 AND (?2 IS NULL OR time_created >= ?2)",
                has_part.then_some(
                    "SELECT COUNT(*) FROM part \
                     WHERE session_id = ?1 AND json_valid(data) = 1 \
                       AND json_extract(data, '$.type') = 'compaction' \
                       AND (?2 IS NULL OR time_created >= ?2)",
                ),
            )
        }
    };

    let mut q_sess = conn.prepare(&sql_sess).ok()?;
    let mut q_msg = conn.prepare(sql_msg).ok()?;
    let mut q_part = sql_part_comp.map(|s| conn.prepare(s)).transpose().ok()?;

    for sid_str in affected_sids {
        if Instant::now() >= deadline {
            return None;
        }
        let sess_meta = q_sess
            .query_row([sid_str.as_str()], |r| {
                Ok((
                    val_str(r.get_ref(0)?),
                    val_str(r.get_ref(1)?),
                    val_i64(r.get_ref(2)?),
                ))
            })
            .ok();
        let (parent_raw, fork_cutoff) = match sess_meta {
            Some((p, fork, created)) => (p, fork.and(created)),
            None => (None, None),
        };
        let (turns, steps, msg_comp): (u32, u32, u32) = q_msg
            .query_row((sid_str.as_str(), fork_cutoff), |r| {
                Ok((
                    r.get::<_, i64>(0)?.max(0) as u32,
                    r.get::<_, i64>(1)?.max(0) as u32,
                    r.get::<_, i64>(2)?.max(0) as u32,
                ))
            })
            .ok()?;
        let part_comp: u32 = if let Some(ref mut qp) = q_part {
            qp.query_row((sid_str.as_str(), fork_cutoff), |r| {
                Ok(r.get::<_, i64>(0)?.max(0) as u32)
            })
            .ok()?
        } else {
            0
        };
        let parent = parent_raw
            .as_deref()
            .filter(|s| valid_id(s))
            .map(|s| session_id(ProviderTab::OpenCode, s));
        sessions.insert(
            session_id(ProviderTab::OpenCode, sid_str),
            OpenCodeSessionCarryV1 {
                turns,
                steps,
                compactions: msg_comp.saturating_add(part_comp),
                parent,
            },
        );
    }
    Some(())
}

fn scan_in_tx(
    conn: &Connection,
    paths: &ProbePaths,
    prior: Option<&OpenCodeDbCursorV1>,
    dev_before: u64,
    ino_before: u64,
    stamp_before: &str,
    deadline: Instant,
) -> Option<OpenCodeScan> {
    let schema = detect_schema(conn)?;
    let (msg_table, sess_table, part_table) = match schema {
        Schema::V2 { has_part } => (
            "session_message",
            "session_v2",
            has_part.then_some("session_part"),
        ),
        Schema::V1 { has_part, .. } => ("message", "session", has_part.then_some("part")),
    };

    let (row_count, msg_max_updated): (u64, i64) = conn
        .query_row(
            &format!("SELECT COUNT(*), COALESCE(MAX(time_updated), 0) FROM {msg_table}"),
            [],
            |r| Ok((r.get::<_, i64>(0)?.max(0) as u64, r.get::<_, i64>(1)?)),
        )
        .ok()?;
    let part_max_updated: i64 = if let Some(pt) = part_table {
        conn.query_row(
            &format!("SELECT COALESCE(MAX(time_updated), 0) FROM {pt}"),
            [],
            |r| r.get::<_, i64>(0),
        )
        .ok()?
    } else {
        0
    };
    let joint_max_updated = msg_max_updated.max(part_max_updated);

    let full_rescan = match prior {
        None => true,
        Some(p) => {
            (p.dev, p.ino) != (dev_before, ino_before)
                || row_count < p.msg_count
                || joint_max_updated < p.high_water_ms
        }
    };
    let since_ms = if full_rescan {
        0
    } else {
        prior.map_or(0, |p| p.high_water_ms)
    };

    let mut affected_sids = BTreeSet::<String>::new();
    let sid_sql = if full_rescan {
        format!("SELECT id FROM {sess_table} UNION SELECT DISTINCT session_id FROM {msg_table}")
    } else if let Some(pt) = part_table {
        format!(
            "SELECT id FROM {sess_table} WHERE time_updated >= ?1 \
             UNION SELECT DISTINCT session_id FROM {msg_table} WHERE time_updated >= ?1 \
             UNION SELECT DISTINCT session_id FROM {pt} WHERE time_updated >= ?1"
        )
    } else {
        format!(
            "SELECT id FROM {sess_table} WHERE time_updated >= ?1 \
             UNION SELECT DISTINCT session_id FROM {msg_table} WHERE time_updated >= ?1"
        )
    };
    {
        let mut q = conn.prepare(&sid_sql).ok()?;
        let mut rows = if full_rescan {
            q.query([]).ok()?
        } else {
            q.query([since_ms]).ok()?
        };
        while let Some(r) = rows.next().ok()? {
            if Instant::now() >= deadline {
                return None;
            }
            if let Some(s) = val_str(r.get_ref(0).ok()?) {
                affected_sids.insert(s);
            }
        }
    }

    let mut sessions = if full_rescan {
        BTreeMap::new()
    } else {
        prior.map_or_else(BTreeMap::new, |p| p.sessions.clone())
    };
    let mut providers = if full_rescan {
        BTreeMap::new()
    } else {
        prior.map_or_else(BTreeMap::new, |p| p.providers.clone())
    };
    recompute_session_carries(conn, schema, &affected_sids, &mut sessions, deadline)?;

    // Scalar projection of affected assistant messages (never SELECT data).
    let (parent_expr, fork_expr, model_expr, prov_expr, role_cond) = match schema {
        Schema::V2 { .. } => (
            "s.parent_id",
            "s.fork_session_id",
            "json_extract(m.data, '$.model.id')",
            "json_extract(m.data, '$.model.providerID')",
            "m.type = 'assistant' AND json_valid(m.data) = 1",
        ),
        Schema::V1 {
            has_parent_id,
            has_fork_id,
            ..
        } => (
            if has_parent_id { "s.parent_id" } else { "NULL" },
            if has_fork_id {
                "s.fork_session_id"
            } else {
                "NULL"
            },
            "COALESCE(json_extract(m.data, '$.model.id'), json_extract(m.data, '$.modelID'))",
            "COALESCE(json_extract(m.data, '$.model.providerID'), json_extract(m.data, '$.providerID'))",
            "json_valid(m.data) = 1 AND json_extract(m.data, '$.role') = 'assistant'",
        ),
    };
    let inc_filter = if full_rescan {
        String::new()
    } else if let Some(pt) = part_table {
        format!(
            " AND (m.time_updated >= ?1 OR EXISTS (SELECT 1 FROM {pt} p WHERE p.message_id = m.id AND p.time_updated >= ?1))"
        )
    } else {
        " AND m.time_updated >= ?1".to_owned()
    };
    let assistant_sql = format!(
        "SELECT m.id, m.session_id, m.time_created, \
                {parent_expr}, {fork_expr}, s.time_created, \
                {model_expr}, {prov_expr}, \
                json_extract(m.data, '$.cost'), \
                json_extract(m.data, '$.tokens.input'), \
                json_extract(m.data, '$.tokens.output'), \
                json_extract(m.data, '$.tokens.reasoning'), \
                json_extract(m.data, '$.tokens.cache.read'), \
                json_extract(m.data, '$.tokens.cache.write'), \
                json_extract(m.data, '$.tokens.total'), \
                json_extract(m.data, '$.time.created'), \
                json_extract(m.data, '$.time.firstToken'), \
                json_extract(m.data, '$.time.streamed'), \
                json_extract(m.data, '$.time.completed'), \
                json_type(m.data, '$.error') \
         FROM {msg_table} m \
         LEFT JOIN {sess_table} s ON s.id = m.session_id \
         WHERE {role_cond}{inc_filter}"
    );

    let mut raw_rows = Vec::new();
    let mut msg_ids = BTreeSet::new();
    {
        let mut stmt = conn.prepare(&assistant_sql).ok()?;
        let mut rows = if full_rescan {
            stmt.query([]).ok()?
        } else {
            stmt.query([since_ms]).ok()?
        };
        while let Some(r) = rows.next().ok()? {
            if Instant::now() >= deadline {
                return None;
            }
            let Some(msg_id) = val_str(r.get_ref(0).ok()?) else {
                continue;
            };
            let Some(sess_id) = val_str(r.get_ref(1).ok()?) else {
                continue;
            };
            let row_created = val_i64(r.get_ref(2).ok()?).unwrap_or(0);
            let fork_session_id = val_str(r.get_ref(4).ok()?);
            let sess_created = val_i64(r.get_ref(5).ok()?);
            if fork_session_id.is_some() && sess_created.is_some_and(|cut| row_created < cut) {
                continue;
            }
            msg_ids.insert(msg_id.clone());
            raw_rows.push(RawAssistantRow {
                msg_id,
                session_id: sess_id,
                row_created,
                parent_id: val_str(r.get_ref(3).ok()?),
                model_raw: val_str(r.get_ref(6).ok()?),
                provider_raw: val_str(r.get_ref(7).ok()?),
                cost_raw: val_f64(r.get_ref(8).ok()?),
                input: val_u64(r.get_ref(9).ok()?),
                output: val_u64(r.get_ref(10).ok()?),
                reasoning: val_u64(r.get_ref(11).ok()?),
                cache_read: val_u64(r.get_ref(12).ok()?),
                cache_write: val_u64(r.get_ref(13).ok()?),
                total: val_u64(r.get_ref(14).ok()?),
                time_created: val_i64(r.get_ref(15).ok()?),
                time_first_token: val_i64(r.get_ref(16).ok()?),
                time_streamed: val_i64(r.get_ref(17).ok()?),
                time_completed: val_i64(r.get_ref(18).ok()?),
                error_type: val_str(r.get_ref(19).ok()?),
            });
        }
    }

    let mut tool_map = collect_tool_spans(conn, schema, full_rescan, &msg_ids, deadline)?;
    let config_limits = load_config_context_limits(&paths.opencode_config_path);
    let source_id = hash("opencode:db");
    let mut events = Vec::with_capacity(raw_rows.len());

    for row in raw_rows {
        if Instant::now() >= deadline {
            return None;
        }
        let cached = row.cache_read.min(MAX_TOKEN_CLAMP);
        let fresh = row
            .input
            .saturating_add(row.cache_write)
            .min(MAX_TOKEN_CLAMP);
        let thinking = row.reasoning.min(MAX_TOKEN_CLAMP);
        let output = row.output.min(MAX_TOKEN_CLAMP);
        let (visible, generated) =
            if row.total > 0 && fresh.saturating_add(cached).saturating_add(output) == row.total {
                (output.saturating_sub(thinking), output)
            } else {
                (output, output.saturating_add(thinking).min(MAX_TOKEN_CLAMP))
            };

        let error = matches!(row.error_type.as_deref(), Some(t) if t != "null");
        if !error && fresh == 0 && cached == 0 && generated == 0 {
            continue;
        }

        let sid = session_id(ProviderTab::OpenCode, &row.session_id);
        let parent = row
            .parent_id
            .as_deref()
            .filter(|s| valid_id(s))
            .map(|s| session_id(ProviderTab::OpenCode, s));
        let at = row.time_created.unwrap_or(row.row_created);
        let pos = at.max(0) as u64;
        let model = row.model_raw.as_deref().and_then(sanitize_opencode_model);
        let provider_slug = row.provider_raw.as_deref().and_then(sanitize_provider_slug);
        let account_tag = provider_slug.as_deref().map(|slug| {
            let tag = hash_account_tag("opencode", slug);
            providers.insert(format!("{tag:016x}"), slug.to_owned());
            tag
        });
        let direct_cost = row.cost_raw.filter(|c| c.is_finite() && *c > 0.0);

        let (tools, tool_ms) = if let Some(mut acc) = tool_map.remove(&row.msg_id) {
            (acc.count, acc.intervals.elapsed())
        } else {
            (0, 0)
        };

        let created = row.time_created.unwrap_or(row.row_created);
        let ttft = row
            .time_first_token
            .filter(|&ft| created > 0 && ft > created)
            .map(|ft| (ft - created) as u64);

        let eff_ms = match (row.time_first_token, row.time_streamed, row.time_completed) {
            (Some(ft), Some(st), _) if ft > 0 && st > ft => (st - ft) as u64,
            (Some(ft), _, Some(comp)) if ft > 0 && comp > ft => {
                ((comp - ft) as u64).saturating_sub(tool_ms)
            }
            _ => 0,
        };
        let (timed_ms, timed_gen) = if eff_ms >= 500 && generated >= 20 {
            (eff_ms, generated)
        } else {
            (0, 0)
        };

        let used_in = fresh.saturating_add(cached);
        let context = (used_in > 0).then(|| {
            let window = model.as_deref().and_then(|m| {
                config_limits
                    .lookup(provider_slug.as_deref(), m)
                    .or_else(|| default_context_window(m))
            });
            Context {
                used: Some(used_in),
                window,
                categories: vec![],
                estimated: false,
                role: None,
            }
        });

        events.push(CompactRequestEvent {
            provider: ProviderTab::OpenCode,
            event_hash_u64: hash(&format!("{sid}:{}", row.msg_id)),
            source: source_id,
            session: sid,
            parent,
            account_tag,
            at,
            pos,
            model,
            fresh,
            cached,
            visible,
            thinking,
            generated,
            timed_gen,
            timed_ms,
            tool_ms,
            ttft,
            error,
            credits: None,
            delegated: 0.0,
            direct_cost,
            context,
            tools,
            turn: false,
            provisional: false,
            transcript: false,
        });
    }

    let basis_epoch = prior.map_or(0, |p| p.cursor_epoch);
    Some(OpenCodeScan {
        basis_dev: dev_before,
        basis_ino: ino_before,
        basis_epoch,
        full_rescan,
        next: OpenCodeDbCursorV1 {
            dev: dev_before,
            ino: ino_before,
            cursor_epoch: basis_epoch,
            stamp: stamp_before.to_owned(),
            high_water_ms: joint_max_updated.max(since_ms),
            msg_count: row_count,
            sessions,
            providers,
        },
        events,
    })
}

pub fn scan(
    paths: &ProbePaths,
    members: &[Member],
    prior: Option<&OpenCodeDbCursorV1>,
    focused: bool,
    deadline: Instant,
) -> Option<OpenCodeScan> {
    if Instant::now() >= deadline {
        return None;
    }
    if focused && !members.iter().any(|m| m.provider == ProviderTab::OpenCode) {
        return None;
    }
    let meta_before = fs::symlink_metadata(&paths.opencode_db_path).ok()?;
    if !meta_before.is_file() {
        return None;
    }
    let dev_before = meta_before.dev();
    let ino_before = meta_before.ino();
    let stamp_before = orca::database_stamp(&paths.opencode_db_path)?;
    if prior.is_some_and(|p| (p.dev, p.ino) == (dev_before, ino_before) && p.stamp == stamp_before)
    {
        return None;
    }

    let conn = orca::readonly(&paths.opencode_db_path)?;
    conn.execute_batch("BEGIN").ok()?;
    let result = scan_in_tx(
        &conn,
        paths,
        prior,
        dev_before,
        ino_before,
        &stamp_before,
        deadline,
    );
    let _ = conn.execute_batch("ROLLBACK");
    drop(conn);

    let scanned = result?;
    let meta_after = fs::symlink_metadata(&paths.opencode_db_path).ok()?;
    if !meta_after.is_file() || (meta_after.dev(), meta_after.ino()) != (dev_before, ino_before) {
        return None;
    }
    let stamp_after = orca::database_stamp(&paths.opencode_db_path)?;
    if stamp_after != stamp_before {
        return None;
    }
    Some(scanned)
}
