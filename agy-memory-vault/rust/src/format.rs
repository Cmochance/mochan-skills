//! `ecc.memory.v1` schema, strict JSON-valued YAML frontmatter parser/serializer,
//! validation helpers, UTC timestamp formatting, and suspected-secret scanning.
//!
//! Reference: affaan-m/ECC@4adeee6 (scripts/lib/memory-vault-format.js, MIT)

use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{Value, json};

pub const MEMORY_SCHEMA_VERSION: &str = "ecc.memory.v1";

pub const MEMORY_KINDS: &[&str] = &[
    "context",
    "decision",
    "fact",
    "handoff",
    "lesson",
    "note",
    "preference",
    "runbook",
];

pub const MEMORY_SCOPES: &[&str] = &["project", "team", "user"];
pub const MEMORY_TRUST_STATES: &[&str] = &["unreviewed"];
pub const MEMORY_STATUSES: &[&str] = &["active", "rejected", "superseded"];

pub const MAX_BODY_BYTES: usize = 64 * 1024;
pub const MAX_DOCUMENT_BYTES: usize = 128 * 1024;
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_TAGS: usize = 32;
pub const MAX_LINKS: usize = 64;
pub const MAX_TARGETS: usize = 32;

const FRONTMATTER_KEYS: &[&str] = &[
    "schema",
    "id",
    "title",
    "kind",
    "scope",
    "trust",
    "status",
    "source_harness",
    "target_harnesses",
    "tags",
    "links",
    "created_at",
    "updated_at",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRecord {
    pub schema: String,
    pub id: String,
    pub title: String,
    pub kind: String,
    pub scope: String,
    pub trust: String,
    pub status: String,
    pub source_harness: String,
    pub target_harnesses: Vec<String>,
    pub tags: Vec<String>,
    pub links: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
    pub body: String,
}

impl MemoryRecord {
    pub fn to_summary_json(&self) -> Value {
        json!({
            "schema": self.schema,
            "id": self.id,
            "title": self.title,
            "kind": self.kind,
            "scope": self.scope,
            "trust": self.trust,
            "status": self.status,
            "sourceHarness": self.source_harness,
            "targetHarnesses": self.target_harnesses,
            "tags": self.tags,
            "links": self.links,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
        })
    }

    pub fn to_full_json(&self) -> Value {
        json!({
            "schema": self.schema,
            "id": self.id,
            "title": self.title,
            "kind": self.kind,
            "scope": self.scope,
            "trust": self.trust,
            "status": self.status,
            "sourceHarness": self.source_harness,
            "targetHarnesses": self.target_harnesses,
            "tags": self.tags,
            "links": self.links,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
            "body": self.body,
        })
    }
}

pub fn has_unsafe_control_chars(value: &str, allow_body_whitespace: bool) -> bool {
    value.chars().any(|ch| {
        let cp = ch as u32;
        let allowed_ws = allow_body_whitespace && matches!(cp, 0x09 | 0x0a | 0x0d);
        let is_ctrl = (cp <= 0x1f && !allowed_ws) || (0x7f..=0x9f).contains(&cp);
        let is_bidi = cp == 0x061c
            || cp == 0x200e
            || cp == 0x200f
            || (0x202a..=0x202e).contains(&cp)
            || (0x2066..=0x2069).contains(&cp);
        is_ctrl || is_bidi
    })
}

pub fn sanitize_terminal_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let chars: Vec<char> = value.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        let cp = ch as u32;
        if cp == 0x1b {
            i += 1;
            if i < chars.len() && chars[i] == '[' {
                i += 1;
                while i < chars.len() {
                    let c = chars[i] as u32;
                    i += 1;
                    if (0x40..=0x7e).contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        let unsafe_c0 = cp <= 0x1f && cp != 0x09 && cp != 0x0a;
        let is_c1 = (0x7f..=0x9f).contains(&cp);
        let is_bidi = cp == 0x061c
            || cp == 0x200e
            || cp == 0x200f
            || (0x202a..=0x202e).contains(&cp)
            || (0x2066..=0x2069).contains(&cp);
        if unsafe_c0 || is_c1 || is_bidi {
            i += 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

pub fn as_non_empty_string(value: &str, label: &str, max_chars: usize) -> Result<String, String> {
    if has_unsafe_control_chars(value, false) {
        return Err(format!(
            "{label} must not contain control or bidirectional formatting characters."
        ));
    }
    let normalized = value.trim();
    if normalized.is_empty() {
        return Err(format!("{label} must be a non-empty string."));
    }
    if normalized.chars().count() > max_chars {
        return Err(format!(
            "{label} is too long (maximum {max_chars} characters)."
        ));
    }
    Ok(normalized.to_string())
}

pub fn validate_enum(value: &str, allowed: &[&str], label: &str) -> Result<String, String> {
    let normalized = as_non_empty_string(value, label, 64)?;
    if !allowed.contains(&normalized.as_str()) {
        return Err(format!("{label} must be one of: {}.", allowed.join(", ")));
    }
    Ok(normalized)
}

fn slug_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,63}$").unwrap())
}

fn memory_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^mem_[a-z0-9][a-z0-9_-]{2,127}$").unwrap())
}

fn iso_ts_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3}Z$").unwrap()
    })
}

pub fn validate_slug(value: &str, label: &str) -> Result<String, String> {
    let normalized = as_non_empty_string(value, label, 64)?;
    if !slug_regex().is_match(&normalized) {
        return Err(format!("{label} must be a lowercase letters/numbers slug."));
    }
    Ok(normalized)
}

pub fn validate_memory_id(value: &str) -> Result<String, String> {
    let normalized = as_non_empty_string(value, "memory id", 132)?;
    if !memory_id_regex().is_match(&normalized) {
        return Err(
            "memory id must match mem_<lowercase-id> and cannot contain a path.".to_string(),
        );
    }
    Ok(normalized)
}

pub fn validate_timestamp(value: &str, label: &str) -> Result<String, String> {
    let normalized = as_non_empty_string(value, label, 64)?;
    if !iso_ts_regex().is_match(&normalized) {
        return Err(format!(
            "{label} must be an ISO-8601 UTC millisecond timestamp."
        ));
    }
    // Validate calendar bounds.
    let y: i32 = normalized[0..4]
        .parse()
        .map_err(|_| format!("{label} invalid year"))?;
    let m: u32 = normalized[5..7]
        .parse()
        .map_err(|_| format!("{label} invalid month"))?;
    let d: u32 = normalized[8..10]
        .parse()
        .map_err(|_| format!("{label} invalid day"))?;
    let hh: u32 = normalized[11..13]
        .parse()
        .map_err(|_| format!("{label} invalid hour"))?;
    let mm: u32 = normalized[14..16]
        .parse()
        .map_err(|_| format!("{label} invalid minute"))?;
    let ss: u32 = normalized[17..19]
        .parse()
        .map_err(|_| format!("{label} invalid second"))?;
    let max_day = days_in_month(y, m).ok_or_else(|| format!("{label} invalid month"))?;
    if d == 0 || d > max_day || hh > 23 || mm > 59 || ss > 59 {
        return Err(format!("{label} must be a valid ISO-8601 timestamp."));
    }
    Ok(normalized)
}

fn days_in_month(year: i32, month: u32) -> Option<u32> {
    let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if leap { 29 } else { 28 }),
        _ => None,
    }
}

pub fn now_iso8601_utc() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();
    format_unix_utc(total_secs, millis)
}

pub fn format_unix_utc(total_secs: i64, millis: u32) -> String {
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hh = secs_of_day / 3600;
    let mm = (secs_of_day % 3600) / 60;
    let ss = secs_of_day % 60;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{millis:03}Z")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

pub fn unique_strings<F>(
    values: &[String],
    label: &str,
    limit: usize,
    validator: F,
) -> Result<Vec<String>, String>
where
    F: Fn(&str) -> Result<String, String>,
{
    if values.len() > limit {
        return Err(format!("{label} has too many values (maximum {limit})."));
    }
    let mut out = Vec::with_capacity(values.len());
    let mut seen = HashSet::with_capacity(values.len());
    for raw in values {
        let normalized = validator(raw)?;
        if !seen.insert(normalized.clone()) {
            return Err(format!("{label} must not contain duplicate values."));
        }
        out.push(normalized);
    }
    Ok(out)
}

pub fn normalize_body(value: &str) -> Result<String, String> {
    if has_unsafe_control_chars(value, true) {
        return Err(
            "memory body must not contain unsafe control or bidirectional formatting characters."
                .to_string(),
        );
    }
    let normalized = value.trim();
    if normalized.is_empty() {
        return Err("memory body must contain non-whitespace context.".to_string());
    }
    if normalized.len() > MAX_BODY_BYTES {
        return Err(format!(
            "memory body is too large (maximum {MAX_BODY_BYTES} bytes)."
        ));
    }
    Ok(normalized.to_string())
}

pub fn normalize_memory(raw: MemoryRecord) -> Result<MemoryRecord, String> {
    if raw.schema != MEMORY_SCHEMA_VERSION {
        return Err("Unsupported memory schema.".to_string());
    }
    let target_harnesses = unique_strings(
        &raw.target_harnesses,
        "target harnesses",
        MAX_TARGETS,
        |v| validate_slug(v, "target harness"),
    )?;
    if target_harnesses.is_empty() {
        return Err("target harnesses must contain at least one harness or \"all\".".to_string());
    }
    Ok(MemoryRecord {
        schema: raw.schema,
        id: validate_memory_id(&raw.id)?,
        title: as_non_empty_string(&raw.title, "memory title", MAX_TITLE_CHARS)?,
        kind: validate_enum(&raw.kind, MEMORY_KINDS, "memory kind")?,
        scope: validate_enum(&raw.scope, MEMORY_SCOPES, "memory scope")?,
        trust: validate_enum(&raw.trust, MEMORY_TRUST_STATES, "memory trust")?,
        status: validate_enum(&raw.status, MEMORY_STATUSES, "memory status")?,
        source_harness: validate_slug(&raw.source_harness, "source harness")?,
        target_harnesses,
        tags: unique_strings(&raw.tags, "tags", MAX_TAGS, |v| validate_slug(v, "tag"))?,
        links: unique_strings(&raw.links, "links", MAX_LINKS, validate_memory_id)?,
        created_at: validate_timestamp(&raw.created_at, "created_at")?,
        updated_at: validate_timestamp(&raw.updated_at, "updated_at")?,
        body: normalize_body(&raw.body)?,
    })
}

pub fn serialize_memory_document(memory: &MemoryRecord) -> Result<String, String> {
    let m = normalize_memory(memory.clone())?;
    let lines = [
        format!("schema: {}", serde_json::to_string(&m.schema).unwrap()),
        format!("id: {}", serde_json::to_string(&m.id).unwrap()),
        format!("title: {}", serde_json::to_string(&m.title).unwrap()),
        format!("kind: {}", serde_json::to_string(&m.kind).unwrap()),
        format!("scope: {}", serde_json::to_string(&m.scope).unwrap()),
        format!("trust: {}", serde_json::to_string(&m.trust).unwrap()),
        format!("status: {}", serde_json::to_string(&m.status).unwrap()),
        format!(
            "source_harness: {}",
            serde_json::to_string(&m.source_harness).unwrap()
        ),
        format!(
            "target_harnesses: {}",
            serde_json::to_string(&m.target_harnesses).unwrap()
        ),
        format!("tags: {}", serde_json::to_string(&m.tags).unwrap()),
        format!("links: {}", serde_json::to_string(&m.links).unwrap()),
        format!(
            "created_at: {}",
            serde_json::to_string(&m.created_at).unwrap()
        ),
        format!(
            "updated_at: {}",
            serde_json::to_string(&m.updated_at).unwrap()
        ),
    ];
    let doc = format!("---\n{}\n---\n\n{}\n", lines.join("\n"), m.body);
    if doc.len() > MAX_DOCUMENT_BYTES {
        return Err(format!(
            "Serialized memory document exceeds {MAX_DOCUMENT_BYTES} bytes."
        ));
    }
    Ok(doc)
}

fn json_string_field(val: &Value, key: &str, source_path: &str) -> Result<String, String> {
    val.as_str().map(ToString::to_string).ok_or_else(|| {
        format!("Memory frontmatter field '{key}' in {source_path} must be a string.")
    })
}

fn json_string_array_field(
    val: &Value,
    key: &str,
    source_path: &str,
) -> Result<Vec<String>, String> {
    let arr = val.as_array().ok_or_else(|| {
        format!("Memory frontmatter field '{key}' in {source_path} must be an array.")
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str().ok_or_else(|| {
            format!("Memory frontmatter field '{key}' in {source_path} must contain strings.")
        })?;
        out.push(s.to_string());
    }
    Ok(out)
}

pub fn parse_memory_document(source: &str, source_path: &str) -> Result<MemoryRecord, String> {
    if source.len() > MAX_DOCUMENT_BYTES {
        return Err(format!("Memory document {source_path} is too large."));
    }
    let remainder = source
        .strip_prefix("---\r\n")
        .or_else(|| source.strip_prefix("---\n"))
        .ok_or_else(|| format!("Memory document {source_path} must start with --- frontmatter."))?;

    let mut fm_lines: Vec<&str> = Vec::new();
    let mut body_start_offset: Option<usize> = None;
    let mut offset = 0usize;
    for chunk in remainder.split_inclusive('\n') {
        let stripped = chunk.trim_end_matches(['\r', '\n']);
        offset += chunk.len();
        if stripped == "---" {
            body_start_offset = Some(offset);
            break;
        }
        fm_lines.push(stripped);
    }
    if body_start_offset.is_none() {
        // Handle closing `---` on final line without trailing newline.
        if let Some(last) = fm_lines.last()
            && *last == "---"
        {
            fm_lines.pop();
            body_start_offset = Some(remainder.len());
        }
    }
    let body_offset = body_start_offset.ok_or_else(|| {
        format!("Memory document {source_path} has no closing frontmatter marker.")
    })?;

    let mut map: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    for line in fm_lines {
        let Some(sep) = line.find(':') else {
            return Err(format!("Invalid memory frontmatter line in {source_path}."));
        };
        if sep == 0 {
            return Err(format!("Invalid memory frontmatter line in {source_path}."));
        }
        let key = line[..sep].trim();
        if !FRONTMATTER_KEYS.contains(&key) {
            return Err(format!(
                "Unknown memory frontmatter field '{key}' in {source_path}."
            ));
        }
        if map.contains_key(key) {
            return Err(format!(
                "Duplicate memory frontmatter field '{key}' in {source_path}."
            ));
        }
        let raw_val = line[sep + 1..].trim();
        let parsed: Value = serde_json::from_str(raw_val).map_err(|_| {
            format!("Memory frontmatter field '{key}' in {source_path} must use a JSON value.")
        })?;
        map.insert(key.to_string(), parsed);
    }

    let missing: Vec<&str> = FRONTMATTER_KEYS
        .iter()
        .copied()
        .filter(|k| !map.contains_key(*k))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "Memory document {source_path} is missing fields: {}.",
            missing.join(", ")
        ));
    }

    let raw_body = &remainder[body_offset..];
    let body = raw_body
        .strip_prefix("\r\n")
        .or_else(|| raw_body.strip_prefix('\n'))
        .unwrap_or(raw_body)
        .strip_suffix("\r\n")
        .or_else(|| raw_body.strip_suffix('\n'))
        .unwrap_or(raw_body)
        .to_string();

    normalize_memory(MemoryRecord {
        schema: json_string_field(&map["schema"], "schema", source_path)?,
        id: json_string_field(&map["id"], "id", source_path)?,
        title: json_string_field(&map["title"], "title", source_path)?,
        kind: json_string_field(&map["kind"], "kind", source_path)?,
        scope: json_string_field(&map["scope"], "scope", source_path)?,
        trust: json_string_field(&map["trust"], "trust", source_path)?,
        status: json_string_field(&map["status"], "status", source_path)?,
        source_harness: json_string_field(&map["source_harness"], "source_harness", source_path)?,
        target_harnesses: json_string_array_field(
            &map["target_harnesses"],
            "target_harnesses",
            source_path,
        )?,
        tags: json_string_array_field(&map["tags"], "tags", source_path)?,
        links: json_string_array_field(&map["links"], "links", source_path)?,
        created_at: json_string_field(&map["created_at"], "created_at", source_path)?,
        updated_at: json_string_field(&map["updated_at"], "updated_at", source_path)?,
        body,
    })
}

fn secret_patterns() -> &'static Vec<(&'static str, Regex)> {
    static PATS: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            (
                "provider API key",
                Regex::new(r"(?i)\bsk-[A-Za-z0-9_-]{16,}\b").unwrap(),
            ),
            (
                "Stripe key",
                Regex::new(r"\b(?:sk|rk)_live_[A-Za-z0-9]{16,}\b").unwrap(),
            ),
            (
                "npm token",
                Regex::new(r"\bnpm_[A-Za-z0-9]{20,}\b").unwrap(),
            ),
            (
                "Hugging Face token",
                Regex::new(r"\bhf_[A-Za-z0-9]{20,}\b").unwrap(),
            ),
            (
                "GitHub token",
                Regex::new(r"\bgh[oprsu]_[A-Za-z0-9]{16,}\b").unwrap(),
            ),
            (
                "GitHub token",
                Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{16,}\b").unwrap(),
            ),
            (
                "Google API key",
                Regex::new(r"\bAIza[A-Za-z0-9_-]{16,}\b").unwrap(),
            ),
            (
                "Slack token",
                Regex::new(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b").unwrap(),
            ),
            (
                "AWS access key",
                Regex::new(r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b").unwrap(),
            ),
            (
                "private key",
                Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").unwrap(),
            ),
        ]
    })
}

pub fn find_potential_secrets(memory: &MemoryRecord) -> Vec<&'static str> {
    let mut parts = vec![
        memory.title.as_str(),
        memory.body.as_str(),
        memory.id.as_str(),
        memory.source_harness.as_str(),
    ];
    for t in &memory.tags {
        parts.push(t.as_str());
    }
    for h in &memory.target_harnesses {
        parts.push(h.as_str());
    }
    let joined = parts.join("\n");
    let mut found = Vec::new();
    for (label, re) in secret_patterns() {
        if re.is_match(&joined) && !found.contains(label) {
            found.push(*label);
        }
    }
    found
}
