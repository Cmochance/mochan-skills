//! Parallel transcript parsing (`rayon`), incremental cache persistence (v1 compatible),
//! read-only SQLite metadata loading (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only=ON`),
//! usage aggregation, streaks, quantile heat levels, and quota snapshot loading.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rayon::prelude::*;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};

use crate::time_util::{CivilDate, parse_local_date, today_local};

pub const CACHE_VERSION: u64 = 1;
pub const METRICS: [&str; 5] = ["tokens", "all-tokens", "messages", "steps", "tools"];

static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn metric_label(metric: &str) -> &str {
    match metric {
        "tokens" => "Tokens (In+Out)",
        "all-tokens" => "All Tokens (In+Cache+Out)",
        "messages" => "User Messages",
        "steps" => "Model Steps",
        "tools" => "Tool Calls",
        other => other,
    }
}

/// Resolve the Antigravity CLI data directory (`AGY_DATA_DIR` or `~/.gemini/antigravity-cli`).
pub fn default_data_dir() -> PathBuf {
    if let Ok(raw) = env::var("AGY_DATA_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return expand_tilde(trimmed);
        }
    }
    home_dir().join(".gemini").join("antigravity-cli")
}

pub fn home_dir() -> PathBuf {
    if let Ok(h) = env::var("HOME")
        && !h.is_empty()
    {
        return PathBuf::from(h);
    }
    PathBuf::from("/")
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

/// Python-compatible `str.title()` fallback for unrecognized model IDs.
fn title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_cased = false;
    for ch in s.chars() {
        if ch.is_alphabetic() {
            if prev_cased {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            } else {
                for uc in ch.to_uppercase() {
                    out.push(uc);
                }
            }
            prev_cased = true;
        } else {
            out.push(ch);
            prev_cased = false;
        }
    }
    out
}

/// Map raw model IDs to clean model families unless `exact` is true.
pub fn normalize_model_name(raw: &str, exact: bool) -> String {
    if exact || raw.is_empty() {
        return if raw.is_empty() {
            "unknown".to_string()
        } else {
            raw.to_string()
        };
    }
    let lower = raw.to_lowercase();
    const PREFIXES: &[(&str, &str)] = &[
        ("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
        ("gemini-4-carbon", "Gemini 4 Carbon"),
        ("gemini-4-neon", "Gemini 4 Neon"),
        ("gemini-4-argon", "Gemini 4 Argon"),
        ("gemini-3.8-flash", "Gemini 3.8 Flash"),
        ("gemini-pro-orchestrator", "Orchestrator"),
        ("gemini-flash-worker", "Worker Flash"),
    ];
    for &(prefix, label) in PREFIXES {
        if lower.starts_with(prefix) {
            return label.to_string();
        }
    }
    if lower.contains("claude-opus") {
        return "Claude Opus".to_string();
    }
    if lower.contains("claude-sonnet") {
        return "Claude Sonnet".to_string();
    }
    title_case(&raw.replace('-', " "))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelDayCounts {
    pub steps: u64,
    pub in_tok: u64,
    pub cache: u64,
    pub out_tok: u64,
    pub tools: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedDay {
    pub messages: u64,
    pub models: BTreeMap<String, ModelDayCounts>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedFile {
    pub mtime_ns: i128,
    pub size: u64,
    pub days: BTreeMap<String, ParsedDay>,
}

/// Aggregated per-day metrics (`models` maps model name -> `[steps, in, cache, out, tools]`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DayAgg {
    pub messages: u64,
    pub steps: u64,
    pub in_tok: u64,
    pub cache: u64,
    pub out_tok: u64,
    pub tools: u64,
    pub models: BTreeMap<String, [u64; 5]>,
}

/// Top-level aggregated usage stats (matches Python `collect_usage` dict & `--json` contract).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageStats {
    pub daily: BTreeMap<String, DayAgg>,
    pub models: BTreeMap<String, [u64; 5]>,
    pub sessions: u64,
}

impl UsageStats {
    pub fn to_json(&self) -> Value {
        let mut daily_map = Map::new();
        for (day, rec) in &self.daily {
            let mut m_map = Map::new();
            for (m_name, vals) in &rec.models {
                m_map.insert(m_name.clone(), json!(vals));
            }
            daily_map.insert(
                day.clone(),
                json!({
                    "messages": rec.messages,
                    "steps": rec.steps,
                    "in": rec.in_tok,
                    "cache": rec.cache,
                    "out": rec.out_tok,
                    "tools": rec.tools,
                    "models": Value::Object(m_map),
                }),
            );
        }
        let mut models_map = Map::new();
        for (m_name, vals) in &self.models {
            models_map.insert(m_name.clone(), json!(vals));
        }
        json!({
            "daily": Value::Object(daily_map),
            "models": Value::Object(models_map),
            "sessions": self.sessions,
        })
    }
}

fn json_u64(val: Option<&Value>) -> u64 {
    match val {
        Some(Value::Number(n)) => {
            if let Some(u) = n.as_u64() {
                u
            } else if let Some(i) = n.as_i64() {
                u64::try_from(i).unwrap_or(0)
            } else if let Some(f) = n.as_f64()
                && f.is_finite()
                && f >= 0.0
            {
                f as u64
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn line_may_be_relevant(line: &str) -> bool {
    line.contains("USER_INPUT") || line.contains("PLANNER_RESPONSE") || line.contains("\\u")
}

/// Stream-parse a single `transcript.jsonl` into per-date aggregated metrics.
pub fn parse_transcript_file(path: &Path) -> BTreeMap<String, ParsedDay> {
    let Ok(file) = File::open(path) else {
        return BTreeMap::new();
    };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut days: BTreeMap<String, ParsedDay> = BTreeMap::new();
    let mut raw_buf: Vec<u8> = Vec::with_capacity(4096);

    loop {
        raw_buf.clear();
        let n = match reader.read_until(b'\n', &mut raw_buf) {
            Ok(n) => n,
            Err(_) => return BTreeMap::new(),
        };
        if n == 0 {
            break;
        }
        let line_cow = String::from_utf8_lossy(&raw_buf);
        let line = line_cow.trim();
        if line.is_empty() || !line_may_be_relevant(line) {
            continue;
        }
        let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(created_at) = entry.get("created_at").and_then(Value::as_str) else {
            continue;
        };
        let Some(day) = parse_local_date(created_at) else {
            continue;
        };
        let etype = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if etype == "USER_INPUT" {
            let day_rec = days.entry(day).or_default();
            day_rec.messages = day_rec.messages.saturating_add(1);
        } else if etype == "PLANNER_RESPONSE" {
            let Some(model) = entry
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let day_rec = days.entry(day).or_default();
            let m_rec = day_rec.models.entry(model.to_string()).or_default();
            m_rec.steps = m_rec.steps.saturating_add(1);
            m_rec.in_tok = m_rec
                .in_tok
                .saturating_add(json_u64(entry.get("input_tokens")));
            m_rec.cache = m_rec
                .cache
                .saturating_add(json_u64(entry.get("cache_read_tokens")));
            m_rec.out_tok = m_rec
                .out_tok
                .saturating_add(json_u64(entry.get("output_tokens")));
            if let Some(tc) = entry.get("tool_calls").and_then(Value::as_array) {
                m_rec.tools = m_rec.tools.saturating_add(tc.len() as u64);
            }
        }
    }

    days
}

fn parse_cached_days(val: &Value) -> Option<BTreeMap<String, ParsedDay>> {
    let obj = val.as_object()?;
    let mut days = BTreeMap::new();
    for (d_str, d_val) in obj {
        let d_obj = d_val.as_object()?;
        let messages = json_u64(d_obj.get("__messages__"));
        let mut models = BTreeMap::new();
        if let Some(m_obj) = d_obj.get("models").and_then(Value::as_object) {
            for (m_name, m_val) in m_obj {
                let Some(mo) = m_val.as_object() else {
                    continue;
                };
                models.insert(
                    m_name.clone(),
                    ModelDayCounts {
                        steps: json_u64(mo.get("steps")),
                        in_tok: json_u64(mo.get("in")),
                        cache: json_u64(mo.get("cache")),
                        out_tok: json_u64(mo.get("out")),
                        tools: json_u64(mo.get("tools")),
                    },
                );
            }
        }
        days.insert(d_str.clone(), ParsedDay { messages, models });
    }
    Some(days)
}

fn serialize_cached_files(files: &BTreeMap<String, CachedFile>) -> Value {
    let mut files_map = Map::new();
    for (cid, entry) in files {
        let mut days_map = Map::new();
        for (d_str, d_rec) in &entry.days {
            let mut models_map = Map::new();
            for (m_name, m_rec) in &d_rec.models {
                models_map.insert(
                    m_name.clone(),
                    json!({
                        "steps": m_rec.steps,
                        "in": m_rec.in_tok,
                        "cache": m_rec.cache,
                        "out": m_rec.out_tok,
                        "tools": m_rec.tools,
                    }),
                );
            }
            days_map.insert(
                d_str.clone(),
                json!({
                    "__messages__": d_rec.messages,
                    "models": Value::Object(models_map),
                }),
            );
        }
        // `mtime_ns` fits in i64 for years 1677..2262 (matches Python `st_mtime_ns` JSON int).
        let mtime_val = if let Ok(v) = i64::try_from(entry.mtime_ns) {
            Value::from(v)
        } else {
            Value::from(entry.mtime_ns as f64)
        };
        files_map.insert(
            cid.clone(),
            json!({
                "mtime_ns": mtime_val,
                "size": entry.size,
                "days": Value::Object(days_map),
            }),
        );
    }
    json!({
        "version": CACHE_VERSION,
        "files": Value::Object(files_map),
    })
}

/// Load incremental transcript parse cache if valid (v1 schema compatible with Python).
pub fn load_cache(cache_path: &Path) -> BTreeMap<String, CachedFile> {
    let Ok(bytes) = fs::read(cache_path) else {
        return BTreeMap::new();
    };
    let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(&bytes) else {
        return BTreeMap::new();
    };
    if root.get("version").and_then(Value::as_u64) != Some(CACHE_VERSION) {
        return BTreeMap::new();
    }
    let Some(files_obj) = root.get("files").and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (cid, entry_val) in files_obj {
        let Some(eo) = entry_val.as_object() else {
            continue;
        };
        let Some(mtime_ns) = eo.get("mtime_ns").and_then(|v| {
            v.as_i64()
                .map(i128::from)
                .or_else(|| v.as_u64().map(i128::from))
        }) else {
            continue;
        };
        let Some(size) = eo.get("size").and_then(Value::as_u64) else {
            continue;
        };
        let Some(days) = eo.get("days").and_then(parse_cached_days) else {
            continue;
        };
        out.insert(
            cid.clone(),
            CachedFile {
                mtime_ns,
                size,
                days,
            },
        );
    }
    out
}

/// Atomically persist incremental transcript parse cache without following symlinks.
pub fn save_cache(cache_path: &Path, files: &BTreeMap<String, CachedFile>) {
    let Some(parent) = cache_path.parent() else {
        return;
    };
    if let Ok(meta) = fs::symlink_metadata(parent)
        && meta.file_type().is_symlink()
    {
        return;
    }
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    if let Ok(meta) = fs::symlink_metadata(cache_path)
        && meta.file_type().is_symlink()
    {
        return;
    }
    let Ok(payload) = serde_json::to_vec(&serialize_cached_files(files)) else {
        return;
    };
    let pid = std::process::id();
    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".usage_stats_cache.{pid}.{seq}.tmp"));
    let open_res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp_path);
    let Ok(mut file) = open_res else {
        return;
    };
    let ok = (|| -> std::io::Result<()> {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(&payload)?;
        file.flush()?;
        drop(file);
        fs::rename(&tmp_path, cache_path)?;
        Ok(())
    })();
    if ok.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
}

#[derive(Debug, Clone)]
pub struct ConvMeta {
    pub workspace_uris: String,
    pub is_subagent: bool,
}

fn sql_val_to_string(val: ValueRef<'_>) -> String {
    match val {
        ValueRef::Null => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(b) | ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

fn sql_val_to_i64(val: ValueRef<'_>) -> i64 {
    match val {
        ValueRef::Null => 0,
        ValueRef::Integer(i) => i,
        ValueRef::Real(f) if f.is_finite() => f as i64,
        ValueRef::Text(b) | ValueRef::Blob(b) => {
            let s = String::from_utf8_lossy(b);
            let t = s.trim();
            t.parse::<i64>()
                .or_else(|_| {
                    t.parse::<f64>()
                        .map(|f| if f.is_finite() { f as i64 } else { 0 })
                })
                .unwrap_or(0)
        }
        _ => 0,
    }
}

/// Read `workspace_uris` and parent info from `conversation_summaries.db` strictly read-only
/// (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON`).
pub fn load_conversation_metadata(data_dir: &Path) -> HashMap<String, ConvMeta> {
    let db_path = data_dir.join("conversation_summaries.db");
    if !db_path.is_file() {
        return HashMap::new();
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = Connection::open_with_flags(&db_path, flags) else {
        return HashMap::new();
    };
    let _ = conn.pragma_update(None, "query_only", true);
    let _ = conn.busy_timeout(Duration::from_millis(500));

    let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, workspace_uris, parent_conversation_id, nesting_depth \
         FROM conversation_summaries",
    ) else {
        return HashMap::new();
    };
    let mut meta = HashMap::new();
    let Ok(rows) = stmt.query_map([], |row| {
        let cid = sql_val_to_string(row.get_ref(0)?);
        let ws = sql_val_to_string(row.get_ref(1)?);
        let parent_id = sql_val_to_string(row.get_ref(2)?);
        let depth = sql_val_to_i64(row.get_ref(3)?);
        Ok((cid, ws, parent_id, depth))
    }) else {
        return HashMap::new();
    };
    for row in rows.flatten() {
        let (cid, ws, parent_id, depth) = row;
        if cid.is_empty() {
            continue;
        }
        meta.insert(
            cid,
            ConvMeta {
                workspace_uris: ws,
                is_subagent: !parent_id.is_empty() || depth > 0,
            },
        );
    }
    meta
}

struct TranscriptCandidate {
    cid: String,
    path: PathBuf,
    mtime_ns: i128,
    size: u64,
}

/// Collect and aggregate usage metrics across all local transcripts using `rayon` parallel parsing.
pub fn collect_usage(
    data_dir: &Path,
    exclude_subagents: bool,
    project_filter: &str,
    exact_models: bool,
    days_limit: Option<i64>,
) -> UsageStats {
    collect_usage_at(
        data_dir,
        exclude_subagents,
        project_filter,
        exact_models,
        days_limit,
        today_local(),
    )
}

pub fn collect_usage_at(
    data_dir: &Path,
    exclude_subagents: bool,
    project_filter: &str,
    exact_models: bool,
    days_limit: Option<i64>,
    today: CivilDate,
) -> UsageStats {
    let brain_dir = data_dir.join("brain");
    let cache_path = data_dir.join("cache").join("usage_stats_cache.json");
    let cached_files = load_cache(&cache_path);
    let conv_meta = load_conversation_metadata(data_dir);
    let proj_q = project_filter.trim().to_lowercase();
    let has_filter = exclude_subagents || !proj_q.is_empty();

    let cutoff_str: Option<String> = days_limit.filter(|&d| d > 0).and_then(|d| {
        let cutoff = today.add_days(-(d.saturating_sub(1)));
        let (y, _, _) = cutoff.to_ymd();
        if y >= 1 { Some(cutoff.to_iso()) } else { None }
    });

    let mut candidates: Vec<TranscriptCandidate> = Vec::new();
    if brain_dir.is_dir()
        && let Ok(rd) = fs::read_dir(&brain_dir)
    {
        let mut entries: Vec<(String, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.is_dir() {
                    return None;
                }
                let cid = e.file_name().to_string_lossy().into_owned();
                Some((cid, p))
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (cid, conv_dir) in entries {
            let meta = conv_meta.get(&cid);
            if exclude_subagents && meta.is_some_and(|m| m.is_subagent) {
                continue;
            }
            if !proj_q.is_empty()
                && !meta.is_some_and(|m| m.workspace_uris.to_lowercase().contains(&proj_q))
            {
                continue;
            }
            let t_path = conv_dir
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if !t_path.is_file() {
                continue;
            }
            let Ok(st) = fs::metadata(&t_path) else {
                continue;
            };
            let mtime_ns = (st.mtime() as i128) * 1_000_000_000 + (st.mtime_nsec() as i128);
            let size = st.len();
            candidates.push(TranscriptCandidate {
                cid,
                path: t_path,
                mtime_ns,
                size,
            });
        }
    }

    // Separate cache hits from cache misses; parse misses in parallel via rayon.
    let mut hits: BTreeMap<String, CachedFile> = BTreeMap::new();
    let mut misses: Vec<TranscriptCandidate> = Vec::new();
    for cand in candidates {
        if let Some(prev) = cached_files.get(&cand.cid)
            && prev.mtime_ns == cand.mtime_ns
            && prev.size == cand.size
        {
            hits.insert(cand.cid, prev.clone());
        } else {
            misses.push(cand);
        }
    }

    let cache_dirty = !misses.is_empty();
    let parsed_misses: Vec<(String, CachedFile)> = if misses.len() <= 1 {
        misses
            .into_iter()
            .map(|c| {
                let days = parse_transcript_file(&c.path);
                (
                    c.cid,
                    CachedFile {
                        mtime_ns: c.mtime_ns,
                        size: c.size,
                        days,
                    },
                )
            })
            .collect()
    } else {
        misses
            .into_par_iter()
            .map(|c| {
                let days = parse_transcript_file(&c.path);
                (
                    c.cid,
                    CachedFile {
                        mtime_ns: c.mtime_ns,
                        size: c.size,
                        days,
                    },
                )
            })
            .collect()
    };

    // Combine into deterministic BTreeMap for aggregation.
    let mut active_files = hits;
    for (cid, cf) in parsed_misses {
        active_files.insert(cid, cf);
    }

    let mut daily: BTreeMap<String, DayAgg> = BTreeMap::new();
    let mut model_totals: BTreeMap<String, [u64; 5]> = BTreeMap::new();
    let mut sessions_count: u64 = 0;

    for cf in active_files.values() {
        if cf.days.is_empty() {
            continue;
        }
        let mut matched_any = false;
        for (d_str, d_rec) in &cf.days {
            if let Some(ref cutoff) = cutoff_str
                && d_str.as_str() < cutoff.as_str()
            {
                continue;
            }
            matched_any = true;
            let target = daily.entry(d_str.clone()).or_default();
            target.messages = target.messages.saturating_add(d_rec.messages);
            for (raw_m, m_rec) in &d_rec.models {
                let m_name = normalize_model_name(raw_m, exact_models);
                target.steps = target.steps.saturating_add(m_rec.steps);
                target.in_tok = target.in_tok.saturating_add(m_rec.in_tok);
                target.cache = target.cache.saturating_add(m_rec.cache);
                target.out_tok = target.out_tok.saturating_add(m_rec.out_tok);
                target.tools = target.tools.saturating_add(m_rec.tools);

                let tm = target.models.entry(m_name.clone()).or_insert([0; 5]);
                tm[0] = tm[0].saturating_add(m_rec.steps);
                tm[1] = tm[1].saturating_add(m_rec.in_tok);
                tm[2] = tm[2].saturating_add(m_rec.cache);
                tm[3] = tm[3].saturating_add(m_rec.out_tok);
                tm[4] = tm[4].saturating_add(m_rec.tools);

                let gm = model_totals.entry(m_name).or_insert([0; 5]);
                gm[0] = gm[0].saturating_add(m_rec.steps);
                gm[1] = gm[1].saturating_add(m_rec.in_tok);
                gm[2] = gm[2].saturating_add(m_rec.cache);
                gm[3] = gm[3].saturating_add(m_rec.out_tok);
                gm[4] = gm[4].saturating_add(m_rec.tools);
            }
        }
        if matched_any {
            sessions_count = sessions_count.saturating_add(1);
        }
    }

    // Persist cache: when unfiltered, prune removed conversations; when filtered, merge new
    // entries into existing cache so filtered runs don't evict unrelated conversations.
    if has_filter {
        if cache_dirty {
            let mut merged = cached_files;
            for (cid, cf) in active_files {
                merged.insert(cid, cf);
            }
            save_cache(&cache_path, &merged);
        }
    } else if cache_dirty || active_files.len() != cached_files.len() {
        save_cache(&cache_path, &active_files);
    }

    UsageStats {
        daily,
        models: model_totals,
        sessions: sessions_count,
    }
}

pub fn metric_value_for_day(rec: &DayAgg, metric: &str) -> u64 {
    match metric {
        "tokens" => rec.in_tok.saturating_add(rec.out_tok),
        "all-tokens" => rec
            .in_tok
            .saturating_add(rec.cache)
            .saturating_add(rec.out_tok),
        "messages" => rec.messages,
        "steps" => rec.steps,
        "tools" => rec.tools,
        _ => rec.in_tok.saturating_add(rec.out_tok),
    }
}

pub fn metric_value_for_model(vals: &[u64; 5], metric: &str) -> u64 {
    let [s, i, c, o, t] = *vals;
    match metric {
        "tokens" => i.saturating_add(o),
        "all-tokens" => i.saturating_add(c).saturating_add(o),
        "steps" => s,
        "tools" => t,
        _ => i.saturating_add(o),
    }
}

/// Compute `(current_streak, longest_streak, busiest_day, busiest_tokens)`.
pub fn compute_streaks(
    daily: &BTreeMap<String, DayAgg>,
    today: CivilDate,
) -> (u64, u64, String, u64) {
    let mut active_dates: Vec<CivilDate> = daily
        .iter()
        .filter(|(_, rec)| rec.in_tok > 0 || rec.out_tok > 0 || rec.steps > 0 || rec.messages > 0)
        .filter_map(|(d, _)| CivilDate::from_iso(d))
        .collect();
    active_dates.sort();
    active_dates.dedup();
    if active_dates.is_empty() {
        return (0, 0, "-".to_string(), 0);
    }

    let active_set: HashSet<CivilDate> = active_dates.iter().copied().collect();
    let mut cur: u64 = 0;
    let mut probe = if active_set.contains(&today) {
        today
    } else {
        today.add_days(-1)
    };
    while active_set.contains(&probe) {
        cur += 1;
        probe = probe.add_days(-1);
    }

    let mut longest: u64 = 0;
    let mut run: u64 = 0;
    let mut prev: Option<CivilDate> = None;
    for d in active_dates {
        if prev.is_some_and(|p| d.days_since(p) == 1) {
            run += 1;
        } else {
            run = 1;
        }
        if run > longest {
            longest = run;
        }
        prev = Some(d);
    }

    let mut busiest_day = String::from("-");
    let mut busiest_tok: u64 = 0;
    let mut has_busiest = false;
    for (day, rec) in daily {
        let tok = rec.in_tok.saturating_add(rec.out_tok);
        if !has_busiest || tok > busiest_tok {
            busiest_day = day.clone();
            busiest_tok = tok;
            has_busiest = true;
        }
    }

    (cur, longest, busiest_day, busiest_tok)
}

/// Compute 3 quantile cutpoints `[q25, q50, q75]` over positive values.
pub fn quantile_thresholds(values: &[u64]) -> [u64; 3] {
    let mut pos: Vec<u64> = values.iter().copied().filter(|&v| v > 0).collect();
    if pos.is_empty() {
        return [1, 2, 3];
    }
    pos.sort_unstable();
    let n = pos.len();
    let i25 = ((n as f64) * 0.25) as usize;
    let i50 = ((n as f64) * 0.50) as usize;
    let i75 = ((n as f64) * 0.75) as usize;
    [
        pos[i25.min(n - 1)],
        pos[i50.min(n - 1)],
        pos[i75.min(n - 1)],
    ]
}

/// Map a numeric value to heat level `0..=4`.
pub fn heat_level(val: u64, cuts: &[u64; 3]) -> usize {
    if val == 0 {
        return 0;
    }
    if val <= cuts[0] {
        return 1;
    }
    if val <= cuts[1] {
        return 2;
    }
    if val <= cuts[2] {
        return 3;
    }
    4
}

/// Load cached quota snapshot written by `agy-statusline` if present.
pub fn load_quota_snapshot(data_dir: &Path) -> Option<Map<String, Value>> {
    let snap_path = data_dir.join("cache").join("quota_snapshot.json");
    let bytes = fs::read(snap_path).ok()?;
    let parsed: Value = serde_json::from_slice(&bytes).ok()?;
    parsed.as_object().cloned()
}
