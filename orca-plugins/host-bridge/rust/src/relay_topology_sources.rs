//! Read-only multi-source fact loaders for `relay_topology`:
//! live `relays/*.json`, segmented `history/*.json`, `orchestration.db`, and `watchdog_state.json`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::Value;

use crate::paths::check_db_and_sidecars;
use crate::relay_focus::{extract_issue_identifiers, is_valid_uuid};
use crate::relay_summary::{is_safe_single_segment, read_regular_utf8_nofollow};

const MAX_RELAY_JSON_BYTES: usize = 262_144;
const MAX_HISTORY_SEG_BYTES: usize = 131_072;
const MAX_WATCHDOG_JSON_BYTES: usize = 4 * 1024 * 1024;
const SQLITE_BUSY_MS: u64 = 1_500;

#[derive(Debug, Clone, Deserialize)]
pub struct LiveRelayHop {
    pub hop_seq: u32,
    pub to_bot: String,
    pub to_chat_id: String,
    pub send_started_at_ms: u64,
    pub dispatched_at_ms: u64,
    #[serde(default)]
    pub baseline_turn_at_ms: Option<u64>,
    #[serde(default)]
    pub handed_off_at_ms: Option<u64>,
    pub subject: String,
    #[serde(default)]
    pub paused_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LivePendingOp {
    pub op_kind: String,
    pub expected_hop_seq: u32,
    #[serde(default)]
    pub to_bot: Option<String>,
    #[serde(default)]
    pub target_chat_id: Option<String>,
    pub subject: String,
    pub started_at_ms: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LiveRelayRecord {
    pub schema_version: u32,
    pub relay_id: String,
    pub chain_instance_id: String,
    pub issue: String,
    #[serde(default)]
    pub project: Option<String>,
    pub root_coordinator_session_id: String,
    pub status: String,
    pub active_hop_seq: u32,
    pub active_bot: String,
    pub active_chat_id: String,
    #[serde(default)]
    pub bot_sessions: BTreeMap<String, String>,
    #[serde(default)]
    pub terminal_reason: Option<String>,
    #[serde(default)]
    pub pending_op: Option<LivePendingOp>,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub hops: Vec<LiveRelayHop>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedHistoryEvent {
    pub event_key: String,
    pub event_type: String,
    pub relay_id: String,
    pub hop: u32,
    pub role: String,
    pub session_id: String,
    pub started_at_ms: u64,
    pub ended_at_ms: Option<u64>,
    #[serde(default)]
    pub send_started_at_ms: Option<u64>,
    #[serde(default)]
    pub baseline_turn_at_ms: Option<u64>,
    pub reason: Option<String>,
    pub raw_reason: Option<String>,
    pub outcome: String,
    pub subject: String,
    #[serde(default)]
    pub summary: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedHistorySegment {
    pub schema_version: u32,
    pub relay_id: String,
    pub inst: String,
    pub segment: u32,
    pub project: String,
    pub issue: String,
    pub root_session_id: String,
    pub outcome: String,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub events: Vec<PersistedHistoryEvent>,
}

#[derive(Debug, Clone)]
pub struct SingleStepRequest {
    pub message_id: String,
    pub sequence: i64,
    pub bot_name: String,
    pub from_session_id: Option<String>,
    pub to_chat_id: Option<String>,
    pub subject: String,
    pub subject_issues: Vec<String>,
    pub created_at_ms: u64,
    pub ended_at_ms: Option<u64>,
    pub is_open: bool,
}

#[derive(Debug, Clone, Default)]
pub struct WatchdogAlertIndex {
    deliveries: BTreeMap<String, Value>,
    settled_watches: BTreeMap<String, Value>,
    relay_hop_watches: BTreeMap<String, Value>,
    alerted_request_ids: BTreeSet<String>,
}

impl WatchdogAlertIndex {
    fn is_cleared_delivery(val: &Value) -> bool {
        if val.get("state").and_then(Value::as_str) != Some("delivery_uncertain") {
            return false;
        }
        matches!(
            val.get("reason").and_then(Value::as_str),
            Some(
                "settled_condition_cleared_or_replaced"
                    | "turn_closed_or_replaced"
                    | "relay_pickup_cleared_or_observed"
            )
        )
    }

    fn is_active_delivery(val: &Value) -> bool {
        !Self::is_cleared_delivery(val)
    }

    /// Exact full-key alert matcher for the currently active relay hop.
    /// Never uses bare hop prefix matching (prevents `hop=1` vs `hop=10` collision)
    /// and ignores stale pickup alerts once `observed_turn_at_ms` is present.
    pub fn has_active_relay_hop_alert(
        &self,
        relay_id: &str,
        inst: &str,
        hop: u32,
        chat_id: &str,
    ) -> bool {
        let hop_key = format!("relay:{relay_id}:{inst}:{hop}");
        let pickup_key = format!("relay_pickup:{relay_id}:{inst}:{hop}");
        let observed = self
            .relay_hop_watches
            .get(&hop_key)
            .and_then(|w| w.get("observed_turn_at_ms"))
            .and_then(Value::as_u64);

        match observed {
            None => {
                let exact_pickup = format!("{pickup_key}:relay_pickup_unconfirmed");
                if self
                    .deliveries
                    .get(&exact_pickup)
                    .is_some_and(Self::is_active_delivery)
                {
                    return true;
                }
                self.deliveries.values().any(|v| {
                    v.get("state").and_then(Value::as_str) == Some("in_flight")
                        && v.get("source_key").and_then(Value::as_str) == Some(pickup_key.as_str())
                })
            }
            Some(tat) => {
                let turn_prefix = format!("{chat_id}:{tat}:");
                let delivery_hit = self.deliveries.iter().any(|(k, v)| {
                    if !Self::is_active_delivery(v) {
                        return false;
                    }
                    if k.starts_with(&turn_prefix) {
                        return true;
                    }
                    v.get("state").and_then(Value::as_str) == Some("in_flight")
                        && v.get("source_key").and_then(Value::as_str) == Some(hop_key.as_str())
                });
                if delivery_hit {
                    return true;
                }
                self.settled_watches.iter().any(|(k, w)| {
                    w.get("active_condition").and_then(Value::as_bool) == Some(true)
                        && (k.starts_with(&turn_prefix)
                            || (w.get("chat_id").and_then(Value::as_str) == Some(chat_id)
                                && w.get("turn_at_ms").and_then(Value::as_u64) == Some(tat)))
                })
            }
        }
    }

    /// Exact alert matcher for still-open single-step requests.
    pub fn has_open_request_alert(&self, message_id: &str) -> bool {
        if self.alerted_request_ids.contains(message_id) {
            return true;
        }
        if self.settled_watches.values().any(|w| {
            w.get("active_condition").and_then(Value::as_bool) == Some(true)
                && w.get("request_message_id").and_then(Value::as_str) == Some(message_id)
        }) {
            return true;
        }
        self.deliveries.values().any(|v| {
            Self::is_active_delivery(v)
                && v.get("source_key").and_then(Value::as_str) == Some(message_id)
        })
    }
}

fn parse_history_filename(name: &str) -> Option<(&str, &str, u32)> {
    let stem = name.strip_suffix(".json")?;
    let (prefix, seg_str) = stem.rsplit_once("__")?;
    if seg_str.len() != 4 || !seg_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seg_num = seg_str.parse::<u32>().ok()?;
    if !(1..=16).contains(&seg_num) {
        return None;
    }
    let (rid, inst) = prefix.rsplit_once("__")?;
    if !is_safe_single_segment(rid)
        || inst.len() != 16
        || !inst.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some((rid, inst, seg_num))
}

pub fn load_live_relays(relay_state_dir: &Path) -> Vec<LiveRelayRecord> {
    let Ok(rm) = fs::symlink_metadata(relay_state_dir) else {
        return Vec::new();
    };
    if rm.file_type().is_symlink() || !rm.is_dir() {
        return Vec::new();
    }
    let dir = relay_state_dir.join("relays");
    let Ok(m) = fs::symlink_metadata(&dir) else {
        return Vec::new();
    };
    if m.file_type().is_symlink() || !m.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in entries.flatten() {
        let p = ent.path();
        let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(stem) = fname.strip_suffix(".json") else {
            continue;
        };
        if !is_safe_single_segment(stem) {
            continue;
        }
        let Some((raw, _)) = read_regular_utf8_nofollow(&p, MAX_RELAY_JSON_BYTES) else {
            continue;
        };
        if let Ok(rec) = serde_json::from_str::<LiveRelayRecord>(&raw)
            && rec.schema_version == 1
            && rec.relay_id == stem
            && is_valid_uuid(&rec.root_coordinator_session_id)
        {
            out.push(rec);
        }
    }
    out
}

pub fn load_history_segments(relay_state_dir: &Path) -> Vec<PersistedHistorySegment> {
    let Ok(rm) = fs::symlink_metadata(relay_state_dir) else {
        return Vec::new();
    };
    if rm.file_type().is_symlink() || !rm.is_dir() {
        return Vec::new();
    }
    let dir = relay_state_dir.join("history");
    let Ok(m) = fs::symlink_metadata(&dir) else {
        return Vec::new();
    };
    if m.file_type().is_symlink() || !m.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in entries.flatten() {
        let p = ent.path();
        let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some((expected_rid, expected_inst, expected_seg)) = parse_history_filename(fname)
        else {
            continue;
        };
        let Some((raw, _)) = read_regular_utf8_nofollow(&p, MAX_HISTORY_SEG_BYTES) else {
            continue;
        };
        if let Ok(seg) = serde_json::from_str::<PersistedHistorySegment>(&raw)
            && seg.schema_version == 1
            && seg.relay_id == expected_rid
            && seg.inst == expected_inst
            && seg.segment == expected_seg
        {
            out.push(seg);
        }
    }
    out.sort_by(|a, b| {
        a.relay_id
            .cmp(&b.relay_id)
            .then_with(|| a.inst.cmp(&b.inst))
            .then_with(|| a.segment.cmp(&b.segment))
            .then_with(|| a.updated_at_ms.cmp(&b.updated_at_ms))
    });
    out
}

pub fn load_watchdog_alerts(watchdog_state_dir: &Path) -> WatchdogAlertIndex {
    let path = watchdog_state_dir.join("watchdog_state.json");
    let Some((raw, _)) = read_regular_utf8_nofollow(&path, MAX_WATCHDOG_JSON_BYTES) else {
        return WatchdogAlertIndex::default();
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return WatchdogAlertIndex::default();
    };
    let mut idx = WatchdogAlertIndex::default();
    if let Some(m) = v.get("deliveries").and_then(Value::as_object) {
        for (k, val) in m {
            idx.deliveries.insert(k.clone(), val.clone());
        }
    }
    if let Some(m) = v.get("settled_watches").and_then(Value::as_object) {
        for (k, val) in m {
            idx.settled_watches.insert(k.clone(), val.clone());
        }
    }
    if let Some(m) = v.get("relay_hop_watches").and_then(Value::as_object) {
        for (k, val) in m {
            idx.relay_hop_watches.insert(k.clone(), val.clone());
        }
    }
    if let Some(m) = v.get("alerted_request_ids").and_then(Value::as_object) {
        for k in m.keys() {
            idx.alerted_request_ids.insert(k.clone());
        }
    }
    idx
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Pure Howard Hinnant Gregorian civil date -> days since 1970-01-01 (strict calendar check).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe as i64 - 719_468)
}

fn parse_tz_offset_ms(tz: &str) -> Option<i64> {
    if tz.is_empty() || tz.eq_ignore_ascii_case("z") {
        return Some(0);
    }
    let b = tz.as_bytes();
    let sign: i64 = match *b.first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (hh_s, mm_s) = if b.len() == 6 && b[3] == b':' {
        (&tz[1..3], &tz[4..6])
    } else if b.len() == 5 {
        (&tz[1..3], &tz[3..5])
    } else {
        return None;
    };
    if !hh_s.bytes().all(|c| c.is_ascii_digit()) || !mm_s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let hh = hh_s.parse::<u64>().ok()?;
    let mm = mm_s.parse::<u64>().ok()?;
    if hh > 23 || mm > 59 {
        return None;
    }
    let offset_ms = i64::try_from((hh * 3_600 + mm * 60) * 1_000).ok()?;
    Some(sign * offset_ms)
}

/// Parses SQLite UTC text (`YYYY-MM-DD HH:MM:SS(.fff)?` / RFC3339 with offset) or numeric epoch into UTC ms.
pub fn parse_utc_timestamp_ms(raw: &str) -> Option<u64> {
    let t = raw.trim();
    if t.is_empty() || !t.is_ascii() {
        return None;
    }
    if let Ok(num) = t.parse::<u64>() {
        return Some(if num > 100_000_000_000 {
            num
        } else {
            num.saturating_mul(1_000)
        });
    }
    // Format: YYYY-MM-DD[T ]HH:MM:SS(.fff)?(Z|(+|-)HH:?MM)?
    let b = t.as_bytes();
    if b.len() < 19
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b' ' | b'T')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year = t[0..4].parse::<i64>().ok()?;
    let month = t[5..7].parse::<u32>().ok()?;
    let day = t[8..10].parse::<u32>().ok()?;
    let hour = t[11..13].parse::<u64>().ok()?;
    let min = t[14..16].parse::<u64>().ok()?;
    let sec = t[17..19].parse::<u64>().ok()?;
    if hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let mut frac_ms = 0u64;
    let mut rest = &t[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if frac_len == 0 {
            return None;
        }
        let take = frac_len.min(3);
        let mut val = after_dot[..take].parse::<u64>().ok()?;
        for _ in take..3 {
            val *= 10;
        }
        frac_ms = val;
        rest = &after_dot[frac_len..];
    }
    let tz_offset_ms = parse_tz_offset_ms(rest)?;
    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?;
    let local_ms = i64::try_from(secs.checked_mul(1_000)?.checked_add(frac_ms)?).ok()?;
    let utc_ms = local_ms.checked_sub(tz_offset_ms)?;
    u64::try_from(utc_ms).ok()
}

fn strip_session_handle(handle: &str) -> Option<String> {
    let raw = handle
        .trim()
        .strip_prefix("orca_session_id:")
        .unwrap_or(handle.trim());
    is_valid_uuid(raw).then(|| raw.to_ascii_lowercase())
}

pub fn load_single_step_requests(
    orca_data_dir: &Path,
    bot_id_to_name: &BTreeMap<String, String>,
) -> Vec<SingleStepRequest> {
    let db_path = orca_data_dir.join("orchestration.db");
    if check_db_and_sidecars(&db_path).is_err() {
        return Vec::new();
    }
    let Ok(conn) = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    if conn
        .execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .is_err()
        || conn
            .busy_timeout(Duration::from_millis(SQLITE_BUSY_MS))
            .is_err()
    {
        return Vec::new();
    }
    const SQL: &str = "SELECT b.message_id, b.to_bot_id, m.from_handle, m.to_handle, m.subject, \
            m.created_at, m.sequence, \
            CASE WHEN obr.message_id IS NOT NULL THEN 1 ELSE 0 END AS is_open, \
            o.outcome, o.ended_at, o.recorded_at \
        FROM bot_requests b \
        JOIN messages m ON m.id = b.message_id \
        LEFT JOIN open_bot_requests obr ON obr.message_id = b.message_id \
        LEFT JOIN bot_request_outcomes o ON o.message_id = b.message_id \
        ORDER BY m.sequence ASC";

    let Ok(mut stmt) = conn.prepare(SQL) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, Option<String>>(8)?,
            r.get::<_, Option<String>>(9)?,
            r.get::<_, Option<String>>(10)?,
        ))
    }) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for row in rows.flatten() {
        let (
            message_id,
            to_bot_id,
            from_handle,
            to_handle,
            subject,
            created_at,
            sequence,
            is_open_int,
            outcome,
            ended_at,
            recorded_at,
        ) = row;
        let created_at_ms = parse_utc_timestamp_ms(&created_at).unwrap_or(0);
        let ended_at_ms = ended_at
            .as_deref()
            .and_then(parse_utc_timestamp_ms)
            .or_else(|| recorded_at.as_deref().and_then(parse_utc_timestamp_ms));
        let bot_name = bot_id_to_name.get(&to_bot_id).cloned().unwrap_or(to_bot_id);
        let subject_issues = extract_issue_identifiers(&subject);
        out.push(SingleStepRequest {
            message_id,
            sequence,
            bot_name,
            from_session_id: strip_session_handle(&from_handle),
            to_chat_id: strip_session_handle(&to_handle),
            subject,
            subject_issues,
            created_at_ms,
            ended_at_ms,
            is_open: is_open_int != 0 && outcome.is_none(),
        });
    }
    out
}
