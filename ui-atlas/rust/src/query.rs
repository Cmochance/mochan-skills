//! Read-only index loader, deterministic query engine, and output formatters
//! achieving byte-for-byte parity with `resources/tools/query.mjs`.
//!
//! ## Parity Contract
//! - Tie-breaking on equal scores and `status` summary map ordering use locale-independent
//!   code-unit ordering (`str::cmp` / UTF-16 code units, no ICU dependency).
//! - Byte-for-byte JSON parity is guaranteed for the built-in `index.json` schema (strings,
//!   safe integers, arrays, and non-numeric-key objects). Custom extension fields carrying
//!   non-integer floats (e.g. `0.000001`) or numeric-looking object keys (e.g. `"2"` / `"10"`),
//!   as well as `--limit` values above `Number.MAX_SAFE_INTEGER` (`9007199254740991`), are
//!   explicitly outside the byte-for-byte parity contract.

use std::fs;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::config::{ResolvedRoot, resolve_atlas_root, validate_skill_root_env};

pub const MAX_LLMS_LINES: usize = 80;
pub const EXPECTED_SCHEMA_VERSION: u64 = 1;
/// Maximum accepted `--limit` value (ECMAScript `Number.MAX_SAFE_INTEGER`).
/// Values above this safe integer cap are rejected to prevent overflow.
pub const MAX_LIMIT: u64 = 9_007_199_254_740_991;

pub const USAGE: &str = "\
ui-atlas — Progressive lookup CLI for Mochan UI Atlas

Usage:
  ui-atlas [--root <dir>] status [--json]
  ui-atlas [--root <dir>] find [keywords...] [options]
  ui-atlas [--root <dir>] show <id> [--json]
  ui-atlas [--root <dir>] doctor [--json]
  ui-atlas --help | --version

Global options:
  --root <dir>           Override atlas data directory (containing index.json and llms.txt)

Find options:
  --domain <d>           Filter by domain (controls|motion|graphics|data-viz|tokens-icons|asset-pipeline)
  --kind <k>             Filter by kind tag (comma-separated allowed)
  --slot <s>             Filter by functional slot (comma-separated allowed)
  --framework <f>        Filter by framework (e.g. react, vue, vanilla-js, web-component, desktop)
  --status <s1,s2>       Filter by status (core|approved|candidate|preferred|verified|inbox|stale|deprecated)
  --layer <l>            entries | catalog | all (default: all)
  --scope <s>            frontend-runtime | asset-pipeline | all (default: frontend-runtime)
  --include-pipeline     Include asset-pipeline tools (equivalent to --scope all)
  --limit <n>            Max results to display (default: 5, max: 9007199254740991)
  --json                 Output raw JSON";

#[derive(Debug, Clone)]
pub struct NormalizedItem {
    pub layer: String,
    pub id: String,
    pub name: String,
    pub scope: String,
    pub domain: String,
    pub slot: String,
    pub kinds: Vec<String>,
    pub frameworks: Vec<String>,
    pub status: String,
    pub maintenance: String,
    pub maintenance_note: Option<String>,
    pub license: String,
    pub pricing: String,
    pub install_mode: String,
    pub install_hint: String,
    pub url: String,
    pub summary: String,
    pub triggers: Vec<String>,
    pub use_when: Vec<String>,
    pub avoid_when: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct FindOptions {
    pub keywords: Vec<String>,
    pub domains: Vec<String>,
    pub kinds: Vec<String>,
    pub slots: Vec<String>,
    pub frameworks: Vec<String>,
    pub statuses: Vec<String>,
    pub layer: String,
    pub scope: String,
    pub explicit_scope: bool,
    pub include_pipeline: bool,
    pub limit: usize,
    pub json: bool,
}

impl Default for FindOptions {
    fn default() -> Self {
        Self {
            keywords: Vec::new(),
            domains: Vec::new(),
            kinds: Vec::new(),
            slots: Vec::new(),
            frameworks: Vec::new(),
            statuses: Vec::new(),
            layer: "all".to_string(),
            scope: "frontend-runtime".to_string(),
            explicit_scope: false,
            include_pipeline: false,
            limit: 5,
            json: false,
        }
    }
}

#[derive(Debug, Clone)]
struct Query {
    phrase: String,
    tokens: Vec<String>,
}

#[derive(Debug, Clone)]
struct ScoreResult {
    matched: bool,
    exact_id: bool,
    score: i64,
    matched_on: Vec<String>,
}

#[derive(Debug, Clone)]
struct RankedResult {
    item: NormalizedItem,
    exact_id: bool,
    tier: i64,
    score: i64,
    matched_on: Vec<String>,
    flags: Vec<String>,
}

#[derive(Debug, Clone)]
struct FindOutput {
    total: usize,
    results: Vec<RankedResult>,
    hidden_pipeline_count: usize,
}

pub fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    if trimmed.is_empty() {
        0
    } else {
        trimmed.split('\n').count()
    }
}

pub fn load_index(root: &Path) -> Result<Value, String> {
    let index_file = root.join("index.json");
    if !index_file.exists() {
        return Err(format!(
            "index.json not found at {}; run \"npm run build\" in {}",
            index_file.display(),
            root.display()
        ));
    }
    let raw = fs::read_to_string(&index_file)
        .map_err(|e| format!("failed to read {}: {e}", index_file.display()))?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid JSON in {}: {e}", index_file.display()))?;
    let obj = val
        .as_object()
        .ok_or_else(|| format!("{} root must be a JSON object", index_file.display()))?;

    let schema_ver = obj.get("schemaVersion").and_then(Value::as_u64);
    if schema_ver != Some(EXPECTED_SCHEMA_VERSION) {
        let got = obj
            .get("schemaVersion")
            .map(Value::to_string)
            .unwrap_or_else(|| "missing".to_string());
        return Err(format!(
            "unsupported schemaVersion {got} in {} (expected {EXPECTED_SCHEMA_VERSION})",
            index_file.display()
        ));
    }

    if let Some(entries_val) = obj.get("entries") {
        let entries = entries_val
            .as_array()
            .ok_or_else(|| format!("entries must be an array in {}", index_file.display()))?;
        for (i, entry) in entries.iter().enumerate() {
            let entry_obj = entry.as_object().ok_or_else(|| {
                format!(
                    "entries[{i}] must be a JSON object in {}",
                    index_file.display()
                )
            })?;
            let valid_name = entry_obj
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|s| !trim_es(s).is_empty());
            if !valid_name {
                return Err(format!(
                    "entries[{i}].name must be a non-empty string in {}",
                    index_file.display()
                ));
            }
        }
    }

    if let Some(sources_val) = obj.get("sources") {
        let sources = sources_val
            .as_array()
            .ok_or_else(|| format!("sources must be an array in {}", index_file.display()))?;
        for (i, source) in sources.iter().enumerate() {
            let source_obj = source.as_object().ok_or_else(|| {
                format!(
                    "sources[{i}] must be a JSON object in {}",
                    index_file.display()
                )
            })?;
            let valid_id = source_obj
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| !trim_es(s).is_empty());
            if !valid_id {
                return Err(format!(
                    "sources[{i}].id must be a non-empty string in {}",
                    index_file.display()
                ));
            }
        }
    }

    Ok(val)
}

fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn str_or_empty(val: Option<&Value>) -> String {
    val.and_then(Value::as_str).unwrap_or("").to_string()
}

fn string_vec(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn normalize_entry(entry: &Value) -> NormalizedItem {
    let name_id = str_or_empty(entry.get("name"));
    let title = non_empty_str(entry.get("title"))
        .map(str::to_string)
        .unwrap_or_else(|| name_id.clone());
    let kind = non_empty_str(entry.get("kind")).map(str::to_string);
    let framework = non_empty_str(entry.get("framework")).map(str::to_string);
    let domain = non_empty_str(entry.get("domain"))
        .unwrap_or("controls")
        .to_string();
    let slot = non_empty_str(entry.get("slot"))
        .map(str::to_string)
        .or_else(|| kind.clone())
        .unwrap_or_default();

    let install = entry.get("install");
    let install_cmd = install.and_then(|i| non_empty_str(i.get("command")));
    let install_manual = install.and_then(|i| non_empty_str(i.get("manual")));
    let install_mode = if install_cmd.is_some() {
        "shadcn-registry"
    } else {
        "copy-paste"
    }
    .to_string();
    let install_hint = install_cmd
        .or(install_manual)
        .map(str::to_string)
        .unwrap_or_else(|| format!("entries/{name_id}/"));

    let url = non_empty_str(entry.get("source"))
        .or_else(|| non_empty_str(entry.get("path")))
        .unwrap_or("")
        .to_string();

    NormalizedItem {
        layer: "entries".to_string(),
        id: name_id,
        name: title,
        scope: "frontend-runtime".to_string(),
        domain,
        slot,
        kinds: kind.into_iter().collect(),
        frameworks: framework.into_iter().collect(),
        status: str_or_empty(entry.get("status")),
        maintenance: "active".to_string(),
        maintenance_note: None,
        license: str_or_empty(entry.get("license")),
        pricing: "oss".to_string(),
        install_mode,
        install_hint,
        url,
        summary: str_or_empty(entry.get("summary")),
        triggers: string_vec(entry.get("triggers")),
        use_when: string_vec(entry.get("use_when")),
        avoid_when: string_vec(entry.get("avoid_when")),
    }
}

fn normalize_source(source: &Value) -> NormalizedItem {
    NormalizedItem {
        layer: "catalog".to_string(),
        id: str_or_empty(source.get("id")),
        name: str_or_empty(source.get("name")),
        scope: str_or_empty(source.get("scope")),
        domain: str_or_empty(source.get("domain")),
        slot: str_or_empty(source.get("slot")),
        kinds: string_vec(source.get("kinds")),
        frameworks: string_vec(source.get("frameworks")),
        status: str_or_empty(source.get("status")),
        maintenance: non_empty_str(source.get("maintenance"))
            .unwrap_or("active")
            .to_string(),
        maintenance_note: non_empty_str(source.get("maintenance_note")).map(str::to_string),
        license: str_or_empty(source.get("license")),
        pricing: non_empty_str(source.get("pricing"))
            .unwrap_or("oss")
            .to_string(),
        install_mode: str_or_empty(source.get("install_mode")),
        install_hint: str_or_empty(source.get("install_hint")),
        url: str_or_empty(source.get("url")),
        summary: str_or_empty(source.get("summary")),
        triggers: string_vec(source.get("triggers")),
        use_when: string_vec(source.get("use_when")),
        avoid_when: string_vec(source.get("avoid_when")),
    }
}

fn is_ascii_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Matches JS regex `/\bA?GPL\b/i`.
pub fn has_gpl_license(license: &str) -> bool {
    let lower = license.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for needle in ["agpl", "gpl"] {
        let nb = needle.as_bytes();
        let mut start = 0;
        while start + nb.len() <= bytes.len() {
            if let Some(rel) = lower[start..].find(needle) {
                let idx = start + rel;
                let end = idx + nb.len();
                let before_ok = idx == 0 || !is_ascii_word(bytes[idx - 1]);
                let after_ok = end == bytes.len() || !is_ascii_word(bytes[end]);
                if before_ok && after_ok {
                    return true;
                }
                start = idx + 1;
            } else {
                break;
            }
        }
    }
    false
}

pub fn risk_flags(item: &NormalizedItem) -> Vec<String> {
    let mut flags = Vec::new();
    if item.status == "stale" || item.maintenance == "stale" {
        flags.push("[STALE]".to_string());
    }
    if item.status == "deprecated" {
        flags.push("[DEPRECATED]".to_string());
    }
    if item.maintenance == "archived" {
        flags.push("[ARCHIVED]".to_string());
    }
    if item.status == "candidate" {
        flags.push("[CANDIDATE]".to_string());
    }
    if item.status == "inbox" {
        flags.push("[INBOX]".to_string());
    }
    if has_gpl_license(&item.license) {
        flags.push("[GPL]".to_string());
    }
    if item.scope == "asset-pipeline" {
        flags.push("[PIPELINE]".to_string());
    }
    flags
}

fn tier_rank(item: &NormalizedItem) -> i64 {
    if item.layer == "entries" {
        return match item.status.as_str() {
            "core" => 7,
            "approved" => 6,
            "candidate" => 3,
            "inbox" => 2,
            _ => 0,
        };
    }
    match item.status.as_str() {
        "preferred" => 5,
        "verified" => 4,
        "inbox" => 2,
        "stale" => 1,
        _ => 0,
    }
}

/// Matches the ECMAScript `WhiteSpace` + `LineTerminator` character set (`\s` and `.trim()`).
/// Intentionally excludes U+0085 (NEL), which Rust's `char::is_whitespace` includes.
pub fn is_es_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

pub fn trim_es(s: &str) -> &str {
    s.trim_matches(is_es_whitespace)
}

fn split_csv(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|p| trim_es(p).to_lowercase())
        .filter(|p| !p.is_empty())
        .collect()
}

fn framework_aliases(fw: &str) -> Vec<String> {
    let lower = fw.to_lowercase();
    if matches!(lower.as_str(), "vanilla" | "vanilla-js" | "js") {
        vec!["vanilla".to_string(), "vanilla-js".to_string()]
    } else {
        vec![lower]
    }
}

fn match_framework(item: &NormalizedItem, requested: &[String]) -> (bool, i64) {
    if requested.is_empty() {
        return (true, 0);
    }
    let item_fws: Vec<String> = item.frameworks.iter().map(|f| f.to_lowercase()).collect();
    let mut exact = false;
    let mut agnostic = false;
    for req in requested {
        for alias in framework_aliases(req) {
            if item_fws.iter().any(|f| f == &alias) {
                exact = true;
            }
        }
        if req != "desktop" && item_fws.iter().any(|f| f == "agnostic") {
            agnostic = true;
        }
    }
    if exact {
        (true, 25)
    } else if agnostic {
        (true, 0)
    } else {
        (false, 0)
    }
}

fn is_query_separator(c: char) -> bool {
    is_es_whitespace(c) || matches!(c, ',' | '，' | '、' | '/' | '|')
}

fn tokenize_query(keywords: &[String]) -> Query {
    let joined = keywords.join(" ");
    let phrase = trim_es(&joined).to_lowercase();
    if phrase.is_empty() {
        return Query {
            phrase,
            tokens: Vec::new(),
        };
    }
    let mut tokens = Vec::new();
    for part in phrase.split(is_query_separator) {
        let trimmed = trim_es(part);
        if !trimmed.is_empty() && !tokens.iter().any(|t| t == trimmed) {
            tokens.push(trimmed.to_string());
        }
    }
    Query { phrase, tokens }
}

fn is_ascii_slug_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Matches `containsToken` in `tools/query.mjs`:
/// for `/^[a-z0-9-]+$/`, requires `(?:^|[^a-z0-9])<token>` anywhere in `haystack`;
/// otherwise plain substring containment.
pub fn contains_token(haystack: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    if is_ascii_slug_token(token) {
        let mut search_from = 0;
        while search_from <= haystack.len() {
            let Some(rel) = haystack[search_from..].find(token) else {
                return false;
            };
            let idx = search_from + rel;
            if idx == 0 {
                return true;
            }
            if let Some(prev_ch) = haystack[..idx].chars().next_back()
                && !(prev_ch.is_ascii_lowercase() || prev_ch.is_ascii_digit())
            {
                return true;
            }
            // Advance by one character past idx.
            let step = haystack[idx..].chars().next().map_or(1, char::len_utf8);
            search_from = idx + step;
        }
        return false;
    }
    haystack.contains(token)
}

fn add_unique(vec: &mut Vec<String>, val: &str) {
    if !vec.iter().any(|s| s == val) {
        vec.push(val.to_string());
    }
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn score_item(item: &NormalizedItem, query: &Query) -> ScoreResult {
    if query.phrase.is_empty() {
        return ScoreResult {
            matched: true,
            exact_id: false,
            score: 0,
            matched_on: Vec::new(),
        };
    }

    let id = item.id.to_lowercase();
    let name = item.name.to_lowercase();
    let slot = item.slot.to_lowercase();
    let slot_spaces = slot.replace('-', " ");
    let kinds: Vec<String> = item.kinds.iter().map(|k| k.to_lowercase()).collect();
    let triggers: Vec<String> = item.triggers.iter().map(|t| t.to_lowercase()).collect();

    let mut text_parts: Vec<&str> = Vec::new();
    text_parts.push(&item.summary);
    for u in &item.use_when {
        text_parts.push(u);
    }
    for f in &item.frameworks {
        text_parts.push(f);
    }
    text_parts.push(&item.domain);
    let text_fields = text_parts.join(" ").to_lowercase();

    let mut score: i64 = 0;
    let mut exact_id = false;
    let mut matched_on: Vec<String> = Vec::new();

    if query.phrase == id || query.phrase == name {
        exact_id = true;
        score += 220;
        add_unique(&mut matched_on, "id");
    }
    if query.phrase == slot
        || query.phrase == slot_spaces
        || kinds.iter().any(|k| k == &query.phrase)
    {
        score += 130;
        add_unique(&mut matched_on, "slot/kind");
    }
    if triggers.iter().any(|t| t == &query.phrase) {
        score += 110;
        add_unique(&mut matched_on, "trigger");
    } else if triggers.iter().any(|t| {
        contains_token(t, &query.phrase) || (utf16_len(t) >= 2 && contains_token(&query.phrase, t))
    }) {
        score += 75;
        add_unique(&mut matched_on, "trigger");
    }

    let mut matched_token_count: usize = 0;
    for token in &query.tokens {
        let mut token_best: i64 = 0;
        if token == &id || token == &name {
            if query.tokens.len() == 1 {
                exact_id = true;
            }
            token_best = token_best.max(120);
            add_unique(&mut matched_on, "id");
        } else if contains_token(&id, token) || contains_token(&name, token) {
            token_best = token_best.max(65);
            add_unique(&mut matched_on, "id");
        }

        if token == &slot || kinds.iter().any(|k| k == token) {
            token_best = token_best.max(100);
            add_unique(&mut matched_on, "slot/kind");
        } else if contains_token(&slot, token) || kinds.iter().any(|k| contains_token(k, token)) {
            token_best = token_best.max(55);
            add_unique(&mut matched_on, "slot/kind");
        }

        if triggers.iter().any(|t| t == token) {
            token_best = token_best.max(90);
            add_unique(&mut matched_on, "trigger");
        } else if triggers
            .iter()
            .any(|t| contains_token(t, token) || (utf16_len(t) >= 2 && contains_token(token, t)))
        {
            token_best = token_best.max(55);
            add_unique(&mut matched_on, "trigger");
        }

        if token_best == 0 && contains_token(&text_fields, token) {
            token_best = 25;
            add_unique(&mut matched_on, "text");
        }

        if token_best > 0 {
            matched_token_count += 1;
            score += token_best;
        }
    }

    if query.tokens.len() > 1 && matched_token_count == query.tokens.len() {
        score += 35;
    }

    ScoreResult {
        matched: score > 0,
        exact_id,
        score,
        matched_on,
    }
}

fn parse_radix_digits_to_f64(digits: &str, radix: u32) -> f64 {
    if digits.is_empty() {
        return f64::NAN;
    }
    let mut acc = 0.0_f64;
    let base = radix as f64;
    for b in digits.bytes() {
        let Some(d) = (b as char).to_digit(radix) else {
            return f64::NAN;
        };
        acc = acc * base + (d as f64);
    }
    acc
}

fn is_valid_js_decimal(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
        i += 1;
    }
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let has_int = i > int_start;

    let mut has_frac = false;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        has_frac = i > frac_start;
    }

    if !has_int && !has_frac {
        return false;
    }

    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        i += 1;
        if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }

    i == bytes.len()
}

/// Parses a string using ECMAScript `Number()` (`StringToNumber`) semantics.
pub fn parse_js_number(raw: &str) -> f64 {
    let s = trim_es(raw);
    if s.is_empty() {
        return 0.0;
    }
    if s == "Infinity" || s == "+Infinity" {
        return f64::INFINITY;
    }
    if s == "-Infinity" {
        return f64::NEG_INFINITY;
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return parse_radix_digits_to_f64(hex, 16);
    }
    if let Some(oct) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
        return parse_radix_digits_to_f64(oct, 8);
    }
    if let Some(bin) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        return parse_radix_digits_to_f64(bin, 2);
    }
    if !is_valid_js_decimal(s) {
        return f64::NAN;
    }
    s.parse::<f64>().unwrap_or(f64::NAN)
}

fn format_js_number(val: f64) -> String {
    if val.is_nan() {
        return "NaN".to_string();
    }
    if val.is_infinite() {
        return if val.is_sign_negative() {
            "-Infinity".to_string()
        } else {
            "Infinity".to_string()
        };
    }
    if val == 0.0 {
        return "0".to_string();
    }
    if val.fract() == 0.0 && val.abs() <= MAX_LIMIT as f64 {
        return format!("{}", val as i64);
    }
    format!("{val}")
}

pub fn parse_find_args(args: &[String]) -> Result<FindOptions, String> {
    let mut opts = FindOptions::default();
    let mut i = 0;

    while i < args.len() {
        let raw = &args[i];
        if !raw.starts_with('-') {
            opts.keywords.push(raw.clone());
            i += 1;
            continue;
        }

        let (flag, inline_value) = match raw.find('=') {
            Some(eq) => (&raw[..eq], Some(raw[eq + 1..].to_string())),
            None => (raw.as_str(), None),
        };

        let mut take_value = || -> Result<String, String> {
            if let Some(v) = inline_value.clone() {
                return Ok(v);
            }
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("missing value for {flag}"))
        };

        match flag {
            "--domain" => opts.domains.extend(split_csv(&take_value()?)),
            "--kind" => opts.kinds.extend(split_csv(&take_value()?)),
            "--slot" => opts.slots.extend(split_csv(&take_value()?)),
            "--framework" => opts.frameworks.extend(split_csv(&take_value()?)),
            "--status" => opts.statuses.extend(split_csv(&take_value()?)),
            "--layer" => {
                let val = take_value()?.to_lowercase();
                if !matches!(val.as_str(), "entries" | "catalog" | "all") {
                    return Err(format!(
                        "invalid --layer \"{val}\" (expected entries|catalog|all)"
                    ));
                }
                opts.layer = val;
            }
            "--scope" => {
                let val = take_value()?.to_lowercase();
                if !matches!(val.as_str(), "frontend-runtime" | "asset-pipeline" | "all") {
                    return Err(format!(
                        "invalid --scope \"{val}\" (expected frontend-runtime|asset-pipeline|all)"
                    ));
                }
                opts.scope = val;
                opts.explicit_scope = true;
            }
            "--include-pipeline" => {
                opts.include_pipeline = true;
                if !opts.explicit_scope {
                    opts.scope = "all".to_string();
                }
            }
            "--limit" => {
                let raw_val = take_value()?;
                let val = parse_js_number(&raw_val);
                if !val.is_finite() || val.fract() != 0.0 || val < 1.0 {
                    let shown = format_js_number(val);
                    return Err(format!(
                        "invalid --limit \"{shown}\" (expected positive integer)"
                    ));
                }
                if val > MAX_LIMIT as f64 {
                    let shown = format_js_number(val);
                    return Err(format!(
                        "invalid --limit \"{shown}\" (exceeds maximum supported integer {MAX_LIMIT})"
                    ));
                }
                let limit_u64 = val as u64;
                opts.limit = usize::try_from(limit_u64).unwrap_or(usize::MAX);
            }
            "--json" => opts.json = true,
            _ => return Err(format!("unknown option \"{flag}\"")),
        }
        i += 1;
    }

    Ok(opts)
}

fn find_items(index: &Value, opts: &FindOptions) -> FindOutput {
    let mut all_items: Vec<NormalizedItem> = Vec::new();
    if let Some(entries) = index.get("entries").and_then(Value::as_array) {
        for e in entries {
            all_items.push(normalize_entry(e));
        }
    }
    if let Some(sources) = index.get("sources").and_then(Value::as_array) {
        for s in sources {
            all_items.push(normalize_source(s));
        }
    }

    let query = tokenize_query(&opts.keywords);

    let run_filter = |scope_override: &str| -> Vec<RankedResult> {
        let mut results: Vec<RankedResult> = Vec::new();
        for item in &all_items {
            if opts.layer != "all" && item.layer != opts.layer {
                continue;
            }
            if scope_override != "all" && item.scope != scope_override {
                continue;
            }
            if !opts.domains.is_empty()
                && !opts
                    .domains
                    .iter()
                    .any(|d| d == &item.domain.to_lowercase())
            {
                continue;
            }
            if !opts.kinds.is_empty()
                && !item
                    .kinds
                    .iter()
                    .any(|k| opts.kinds.iter().any(|req| req == &k.to_lowercase()))
            {
                continue;
            }
            if !opts.slots.is_empty() && !opts.slots.iter().any(|s| s == &item.slot.to_lowercase())
            {
                continue;
            }
            if !opts.statuses.is_empty()
                && !opts
                    .statuses
                    .iter()
                    .any(|s| s == &item.status.to_lowercase())
            {
                continue;
            }

            let (fw_matched, fw_bonus) = match_framework(item, &opts.frameworks);
            if !fw_matched {
                continue;
            }

            let m = score_item(item, &query);
            if !m.matched {
                continue;
            }

            results.push(RankedResult {
                tier: tier_rank(item),
                exact_id: m.exact_id,
                score: m.score + fw_bonus,
                matched_on: m.matched_on,
                flags: risk_flags(item),
                item: item.clone(),
            });
        }

        results.sort_by(|a, b| {
            b.exact_id
                .cmp(&a.exact_id)
                .then_with(|| b.tier.cmp(&a.tier))
                .then_with(|| b.score.cmp(&a.score))
                .then_with(|| a.item.id.cmp(&b.item.id))
        });
        results
    };

    let primary = run_filter(&opts.scope);
    let mut hidden_pipeline_count = 0;
    if opts.scope == "frontend-runtime" && primary.is_empty() && opts.layer != "entries" {
        hidden_pipeline_count = run_filter("asset-pipeline").len();
    }

    let total = primary.len();
    let results = primary.into_iter().take(opts.limit).collect();
    FindOutput {
        total,
        results,
        hidden_pipeline_count,
    }
}

fn count_by_map(items: &[Value], field: &str) -> Map<String, Value> {
    let mut counts: Map<String, Value> = Map::new();
    for item in items {
        let key = item
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or("undefined")
            .to_string();
        let next = counts.get(&key).and_then(Value::as_u64).unwrap_or(0) + 1;
        counts.insert(key, Value::from(next));
    }
    counts
}

fn fmt_sorted_map(map: &Map<String, Value>) -> String {
    if map.is_empty() {
        return "none".to_string();
    }
    let mut pairs: Vec<(&String, u64)> = map
        .iter()
        .map(|(k, v)| (k, v.as_u64().unwrap_or(0)))
        .collect();
    pairs.sort_by_key(|(a, _)| *a);
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn format_status(index: &Value, root: &Path, json_out: bool) -> Result<String, String> {
    let llms_file = root.join("llms.txt");
    let llms_lines = if llms_file.exists() {
        let raw = fs::read_to_string(&llms_file)
            .map_err(|e| format!("failed to read {}: {e}", llms_file.display()))?;
        count_lines(&raw)
    } else {
        0
    };

    let empty = Vec::new();
    let entries = index
        .get("entries")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let sources = index
        .get("sources")
        .and_then(Value::as_array)
        .unwrap_or(&empty);

    let entry_by_status = count_by_map(entries, "status");
    let source_by_scope = count_by_map(sources, "scope");
    let source_by_domain = count_by_map(sources, "domain");
    let source_by_status = count_by_map(sources, "status");
    let llms_ok = llms_lines <= MAX_LLMS_LINES;

    if json_out {
        let mut entries_obj = Map::new();
        entries_obj.insert("total".to_string(), Value::from(entries.len() as u64));
        entries_obj.insert("by_status".to_string(), Value::Object(entry_by_status));

        let mut catalog_obj = Map::new();
        catalog_obj.insert("total".to_string(), Value::from(sources.len() as u64));
        catalog_obj.insert("by_scope".to_string(), Value::Object(source_by_scope));
        catalog_obj.insert("by_domain".to_string(), Value::Object(source_by_domain));
        catalog_obj.insert("by_status".to_string(), Value::Object(source_by_status));

        let mut llms_obj = Map::new();
        llms_obj.insert("lines".to_string(), Value::from(llms_lines as u64));
        llms_obj.insert("budget".to_string(), Value::from(MAX_LLMS_LINES as u64));
        llms_obj.insert("ok".to_string(), Value::Bool(llms_ok));

        let mut root_obj = Map::new();
        root_obj.insert("entries".to_string(), Value::Object(entries_obj));
        root_obj.insert("catalog".to_string(), Value::Object(catalog_obj));
        root_obj.insert("llms".to_string(), Value::Object(llms_obj));

        serde_json::to_string_pretty(&Value::Object(root_obj))
            .map_err(|e| format!("failed to serialize status JSON: {e}"))
    } else {
        let lines = [
            "Mochan UI Atlas Status".to_string(),
            format!(
                "  entries:  {} ({})",
                entries.len(),
                fmt_sorted_map(&entry_by_status)
            ),
            format!("  catalog:  {}", sources.len()),
            format!("    scope:  {}", fmt_sorted_map(&source_by_scope)),
            format!("    domain: {}", fmt_sorted_map(&source_by_domain)),
            format!("    status: {}", fmt_sorted_map(&source_by_status)),
            format!(
                "  llms.txt: {llms_lines}/{MAX_LLMS_LINES} lines ({})",
                if llms_ok { "OK" } else { "OVER BUDGET" }
            ),
        ];
        Ok(lines.join("\n"))
    }
}

fn format_find_output(found: &FindOutput, opts: &FindOptions) -> Result<String, String> {
    if opts.json {
        let mut results_arr = Vec::with_capacity(found.results.len());
        for r in &found.results {
            let item = &r.item;
            let mut obj = Map::new();
            obj.insert("layer".to_string(), Value::String(item.layer.clone()));
            obj.insert("id".to_string(), Value::String(item.id.clone()));
            obj.insert("name".to_string(), Value::String(item.name.clone()));
            obj.insert("scope".to_string(), Value::String(item.scope.clone()));
            obj.insert("domain".to_string(), Value::String(item.domain.clone()));
            obj.insert("slot".to_string(), Value::String(item.slot.clone()));
            obj.insert("status".to_string(), Value::String(item.status.clone()));
            obj.insert(
                "maintenance".to_string(),
                Value::String(item.maintenance.clone()),
            );
            obj.insert("license".to_string(), Value::String(item.license.clone()));
            obj.insert(
                "frameworks".to_string(),
                Value::Array(
                    item.frameworks
                        .iter()
                        .map(|s| Value::String(s.clone()))
                        .collect(),
                ),
            );
            obj.insert(
                "install_hint".to_string(),
                Value::String(item.install_hint.clone()),
            );
            obj.insert("url".to_string(), Value::String(item.url.clone()));
            obj.insert("summary".to_string(), Value::String(item.summary.clone()));
            obj.insert(
                "flags".to_string(),
                Value::Array(r.flags.iter().map(|s| Value::String(s.clone())).collect()),
            );
            obj.insert(
                "matched_on".to_string(),
                Value::Array(
                    r.matched_on
                        .iter()
                        .map(|s| Value::String(s.clone()))
                        .collect(),
                ),
            );
            results_arr.push(Value::Object(obj));
        }

        let mut root_obj = Map::new();
        root_obj.insert("scope".to_string(), Value::String(opts.scope.clone()));
        root_obj.insert("layer".to_string(), Value::String(opts.layer.clone()));
        root_obj.insert("total".to_string(), Value::from(found.total as u64));
        root_obj.insert(
            "hidden_pipeline".to_string(),
            Value::from(found.hidden_pipeline_count as u64),
        );
        root_obj.insert("results".to_string(), Value::Array(results_arr));

        return serde_json::to_string_pretty(&Value::Object(root_obj))
            .map_err(|e| format!("failed to serialize find JSON: {e}"));
    }

    if found.results.is_empty() {
        if found.hidden_pipeline_count > 0 {
            return Ok(format!(
                "No matches in {} ({} hidden in asset-pipeline; re-run with --include-pipeline).",
                opts.scope, found.hidden_pipeline_count
            ));
        }
        return Ok(format!("No matches in {}.", opts.scope));
    }

    let mut lines = vec![format!(
        "Found {} match{} (showing {}, scope={}):",
        found.total,
        if found.total == 1 { "" } else { "es" },
        found.results.len(),
        opts.scope
    )];
    for (idx, r) in found.results.iter().enumerate() {
        let item = &r.item;
        let flag_str = if r.flags.is_empty() {
            String::new()
        } else {
            format!(" {}", r.flags.join(" "))
        };
        lines.push(format!(
            "{}. [{}/{}]{} {} ({}/{}) | {} | {} | {}",
            idx + 1,
            item.layer,
            item.status,
            flag_str,
            item.id,
            item.domain,
            item.slot,
            item.frameworks.join(", "),
            item.license,
            item.install_hint
        ));
        lines.push(format!("   {}", item.summary));
    }
    Ok(lines.join("\n"))
}

fn value_display_scalar(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn format_show_text(layer: &str, raw: &Value) -> String {
    let item = if layer == "entries" {
        normalize_entry(raw)
    } else {
        normalize_source(raw)
    };
    let flags = risk_flags(&item);
    let flag_suffix = if flags.is_empty() {
        String::new()
    } else {
        format!(" {}", flags.join(" "))
    };
    let pricing_suffix = if item.pricing.is_empty() {
        String::new()
    } else {
        format!(" ({})", item.pricing)
    };

    let mut lines = vec![
        format!(
            "{} — {} [{}/{}]{}",
            item.id, item.name, item.layer, item.status, flag_suffix
        ),
        format!(
            "Scope/Domain: {} | {}/{}",
            item.scope, item.domain, item.slot
        ),
        format!("Frameworks:   {}", item.frameworks.join(", ")),
        format!("License:      {}{}", item.license, pricing_suffix),
    ];

    if item.layer == "catalog" {
        let maint = str_or_empty(raw.get("maintenance"));
        let maint_note = non_empty_str(raw.get("maintenance_note"))
            .map(|n| format!(" — {n}"))
            .unwrap_or_default();
        lines.push(format!("Maintenance:  {maint}{maint_note}"));
        lines.push(format!("URL:          {}", str_or_empty(raw.get("url"))));
        lines.push(format!(
            "Install:      [{}] {}",
            str_or_empty(raw.get("install_mode")),
            str_or_empty(raw.get("install_hint"))
        ));
        if let Some(note) = non_empty_str(raw.get("install_note")) {
            lines.push(format!("Install note: {note}"));
        }
        lines.push(format!(
            "Styling:      {} | Kinds: {}",
            str_or_empty(raw.get("styling")),
            string_vec(raw.get("kinds")).join(", ")
        ));
        lines.push(format!(
            "Catalog file: {}",
            str_or_empty(raw.get("catalog_file"))
        ));
        lines.push(format!(
            "Summary:      {}",
            str_or_empty(raw.get("summary"))
        ));
        let triggers = string_vec(raw.get("triggers"));
        if !triggers.is_empty() {
            lines.push(format!("Triggers:     {}", triggers.join(", ")));
        }
        lines.push("Use when:".to_string());
        for u in string_vec(raw.get("use_when")) {
            lines.push(format!("  - {u}"));
        }
        lines.push("Avoid when:".to_string());
        for a in string_vec(raw.get("avoid_when")) {
            lines.push(format!("  - {a}"));
        }
        if let Some(df) = raw.get("discovered_from").and_then(Value::as_object) {
            lines.push(format!(
                "Source:       {} ({})",
                str_or_empty(df.get("url")),
                str_or_empty(df.get("date"))
            ));
        }
        let promoted = string_vec(raw.get("promoted_entries"));
        if !promoted.is_empty() {
            lines.push(format!("Promoted:     {}", promoted.join(", ")));
        }
    } else {
        lines.push(format!("Path:         {}/", str_or_empty(raw.get("path"))));
        if let Some(ce) = non_empty_str(raw.get("customElement")) {
            lines.push(format!("Element:      <{ce}>"));
        }
        let install_str = raw
            .get("install")
            .and_then(|i| {
                non_empty_str(i.get("command")).or_else(|| non_empty_str(i.get("manual")))
            })
            .unwrap_or("manual copy");
        lines.push(format!("Install:      {install_str}"));
        if let Some(src) = non_empty_str(raw.get("source")) {
            let commit_suffix = raw
                .get("upstream")
                .and_then(|u| non_empty_str(u.get("commit")))
                .map(|c| {
                    let short: String = c.chars().take(10).collect();
                    format!(" @ {short}")
                })
                .unwrap_or_default();
            lines.push(format!("Upstream:     {src}{commit_suffix}"));
        }
        lines.push(format!(
            "Summary:      {}",
            str_or_empty(raw.get("summary"))
        ));
        if let Some(browser) = raw.get("browser").and_then(Value::as_object) {
            let b_str = browser
                .iter()
                .map(|(k, v)| format!("{k}={}", value_display_scalar(v)))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("Browser:      {b_str}"));
        }
        if let Some(a11y) = raw.get("accessibility").and_then(Value::as_object) {
            let a_str = a11y
                .iter()
                .map(|(k, v)| format!("{k}={}", value_display_scalar(v)))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("A11y:         {a_str}"));
        }
        let use_when = string_vec(raw.get("use_when"));
        if !use_when.is_empty() {
            lines.push("Use when:".to_string());
            for u in use_when {
                lines.push(format!("  - {u}"));
            }
        }
        let avoid_when = string_vec(raw.get("avoid_when"));
        if !avoid_when.is_empty() {
            lines.push("Avoid when:".to_string());
            for a in avoid_when {
                lines.push(format!("  - {a}"));
            }
        }
        let notes = string_vec(raw.get("notes"));
        if !notes.is_empty() {
            lines.push("Notes:".to_string());
            for n in notes {
                lines.push(format!("  - {n}"));
            }
        }
    }

    lines.join("\n")
}

fn format_show_json(layer: &str, raw: &Value) -> Result<String, String> {
    let mut obj = Map::new();
    obj.insert("layer".to_string(), Value::String(layer.to_string()));
    if let Some(raw_map) = raw.as_object() {
        for (k, v) in raw_map {
            obj.insert(k.clone(), v.clone());
        }
    }
    serde_json::to_string_pretty(&Value::Object(obj))
        .map_err(|e| format!("failed to serialize show JSON: {e}"))
}

fn run_doctor(explicit_root: Option<&str>, json_out: bool) -> (i32, String) {
    let mut checks: Vec<Value> = Vec::new();
    let mut hints: Vec<String> = Vec::new();
    let mut all_ok = true;

    if let Err(err) = validate_skill_root_env() {
        all_ok = false;
        checks.push(json!({
            "name": "skill_root",
            "ok": false,
            "detail": err,
        }));
        hints.push(
            "Unset invalid UI_ATLAS_SKILL_ROOT or point it to an existing ui-atlas skill directory."
                .to_string(),
        );
    }

    let resolved: Option<ResolvedRoot> = match resolve_atlas_root(explicit_root) {
        Ok(r) => {
            checks.push(json!({
                "name": "config",
                "ok": true,
                "detail": format!("resolved via {}", r.source.label()),
            }));
            Some(r)
        }
        Err(err) => {
            all_ok = false;
            checks.push(json!({
                "name": "config",
                "ok": false,
                "detail": err,
            }));
            hints.push(
                "Fix or remove invalid/symlinked config file, check UI_ATLAS_SKILL_ROOT, or override via --root <dir> / UI_ATLAS_ROOT."
                    .to_string(),
            );
            None
        }
    };

    let mut atlas_root_str: Option<String> = None;
    let mut config_path_str: Option<String> = None;
    let mut source_str: Option<String> = None;
    let mut skill_dir_str: Option<String> = None;
    let mut skill_dir_source_str: Option<String> = None;

    if let Some(ref res) = resolved {
        atlas_root_str = Some(res.atlas_root.display().to_string());
        config_path_str = res.config_path.as_ref().map(|p| p.display().to_string());
        source_str = Some(res.source.label());
        skill_dir_str = res.skill_dir.as_ref().map(|p| p.display().to_string());
        skill_dir_source_str = res.skill_dir_source.map(|s| s.label().to_string());

        let root_ok = res.atlas_root.is_dir();
        if !root_ok {
            all_ok = false;
            hints.push(format!(
                "Atlas directory '{}' does not exist. Pass --root <dir>, set UI_ATLAS_ROOT, or reinstall ui-atlas.",
                res.atlas_root.display()
            ));
        }
        checks.push(json!({
            "name": "atlas_root",
            "ok": root_ok,
            "detail": if root_ok {
                res.atlas_root.display().to_string()
            } else {
                format!("directory not found: {}", res.atlas_root.display())
            },
        }));

        let index_path = res.atlas_root.join("index.json");
        match load_index(&res.atlas_root) {
            Ok(index) => {
                let entries_len = index
                    .get("entries")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let sources_len = index
                    .get("sources")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                checks.push(json!({
                    "name": "index_json",
                    "ok": true,
                    "detail": format!(
                        "schemaVersion={EXPECTED_SCHEMA_VERSION}, entries={entries_len}, catalog={sources_len}"
                    ),
                }));
            }
            Err(err) => {
                all_ok = false;
                checks.push(json!({
                    "name": "index_json",
                    "ok": false,
                    "detail": err,
                }));
                hints.push(format!(
                    "Regenerate '{}' by running 'npm run build' in ui-atlas/resources/.",
                    index_path.display()
                ));
            }
        }

        let llms_path = res.atlas_root.join("llms.txt");
        if !llms_path.is_file() {
            all_ok = false;
            checks.push(json!({
                "name": "llms_txt",
                "ok": false,
                "detail": format!("missing {}", llms_path.display()),
            }));
            hints.push(format!(
                "Regenerate '{}' by running 'npm run build' in ui-atlas/resources/.",
                llms_path.display()
            ));
        } else {
            match fs::read_to_string(&llms_path) {
                Ok(raw) => {
                    let lines = count_lines(&raw);
                    let ok = lines <= MAX_LLMS_LINES;
                    if !ok {
                        all_ok = false;
                        hints.push(format!(
                            "llms.txt has {lines} lines (budget <= {MAX_LLMS_LINES}); reduce preferred/L0 entries and run 'npm run build' in ui-atlas/resources/."
                        ));
                    }
                    checks.push(json!({
                        "name": "llms_txt",
                        "ok": ok,
                        "detail": format!(
                            "{lines}/{MAX_LLMS_LINES} lines ({})",
                            if ok { "OK" } else { "OVER BUDGET" }
                        ),
                    }));
                }
                Err(e) => {
                    all_ok = false;
                    checks.push(json!({
                        "name": "llms_txt",
                        "ok": false,
                        "detail": format!("cannot read {}: {e}", llms_path.display()),
                    }));
                }
            }
        }
    }

    let code = if all_ok { 0 } else { 1 };
    if json_out {
        let mut payload = Map::new();
        payload.insert("ok".to_string(), Value::Bool(all_ok));
        payload.insert(
            "version".to_string(),
            Value::String(env!("CARGO_PKG_VERSION").to_string()),
        );
        payload.insert(
            "atlas_root".to_string(),
            atlas_root_str.map_or(Value::Null, Value::String),
        );
        payload.insert(
            "source".to_string(),
            source_str.map_or(Value::Null, Value::String),
        );
        payload.insert(
            "skill_dir".to_string(),
            skill_dir_str.map_or(Value::Null, Value::String),
        );
        payload.insert(
            "skill_dir_source".to_string(),
            skill_dir_source_str.map_or(Value::Null, Value::String),
        );
        payload.insert(
            "config_path".to_string(),
            config_path_str.map_or(Value::Null, Value::String),
        );
        payload.insert("checks".to_string(), Value::Array(checks));
        payload.insert(
            "hints".to_string(),
            Value::Array(hints.into_iter().map(Value::String).collect()),
        );
        let out = serde_json::to_string_pretty(&Value::Object(payload))
            .unwrap_or_else(|_| "{\"ok\":false}".to_string());
        return (code, out);
    }

    let mut lines = vec![format!(
        "Mochan UI Atlas Doctor ({})",
        if all_ok { "OK" } else { "ISSUES FOUND" }
    )];
    if let Some(ref root) = atlas_root_str {
        lines.push(format!(
            "  atlas_root: {root} [{}]",
            source_str.as_deref().unwrap_or("unknown")
        ));
    }
    if let Some(ref sdir) = skill_dir_str {
        lines.push(format!(
            "  skill_dir:  {sdir} [{}]",
            skill_dir_source_str.as_deref().unwrap_or("unknown")
        ));
    }
    if let Some(ref cfg) = config_path_str {
        lines.push(format!("  config:     {cfg}"));
    }
    for chk in &checks {
        let mark = if chk.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            "OK  "
        } else {
            "FAIL"
        };
        let name = str_or_empty(chk.get("name"));
        let detail = str_or_empty(chk.get("detail"));
        lines.push(format!("  [{mark}] {name}: {detail}"));
    }
    if !hints.is_empty() {
        lines.push("Hints:".to_string());
        for h in hints {
            lines.push(format!("  - {h}"));
        }
    }
    (code, lines.join("\n"))
}

fn extract_global_root(argv: &[String]) -> Result<(Option<String>, Vec<String>), String> {
    let mut explicit_root: Option<String> = None;
    let mut remaining: Vec<String> = Vec::with_capacity(argv.len());
    let mut i = 0;

    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--root" {
            i += 1;
            let val = argv
                .get(i)
                .ok_or_else(|| "missing value for --root".to_string())?;
            explicit_root = Some(val.clone());
        } else if let Some(val) = arg.strip_prefix("--root=") {
            explicit_root = Some(val.to_string());
        } else {
            remaining.push(arg.clone());
        }
        i += 1;
    }

    Ok((explicit_root, remaining))
}

/// Runs the CLI logic and returns `(exit_code, stdout, stderr)`.
pub fn execute(argv: &[String]) -> (i32, String, String) {
    let (explicit_root, rest_all) = match extract_global_root(argv) {
        Ok(v) => v,
        Err(e) => return (1, String::new(), format!("ui-atlas: {e}\n")),
    };

    let Some(command) = rest_all.first().map(String::as_str) else {
        return (0, format!("{USAGE}\n"), String::new());
    };
    let rest = &rest_all[1..];

    if matches!(command, "-h" | "--help" | "help") {
        return (0, format!("{USAGE}\n"), String::new());
    }
    if matches!(command, "-V" | "--version") {
        return (
            0,
            format!("ui-atlas {}\n", env!("CARGO_PKG_VERSION")),
            String::new(),
        );
    }

    if command == "doctor" {
        let json_out = rest.iter().any(|a| a == "--json");
        let unknown: Vec<&str> = rest
            .iter()
            .map(String::as_str)
            .filter(|&a| a != "--json")
            .collect();
        if !unknown.is_empty() {
            return (
                1,
                String::new(),
                format!("ui-atlas: unknown doctor option: {}\n", unknown.join(" ")),
            );
        }
        let (code, out) = run_doctor(explicit_root.as_deref(), json_out);
        return (code, format!("{out}\n"), String::new());
    }

    let resolved = match resolve_atlas_root(explicit_root.as_deref()) {
        Ok(r) => r,
        Err(e) => return (1, String::new(), format!("ui-atlas: {e}\n")),
    };

    let index = match load_index(&resolved.atlas_root) {
        Ok(idx) => idx,
        Err(e) => return (1, String::new(), format!("ui-atlas: {e}\n")),
    };

    match command {
        "status" => {
            let json_out = rest.iter().any(|a| a == "--json");
            let unknown: Vec<&str> = rest
                .iter()
                .map(String::as_str)
                .filter(|&a| a != "--json")
                .collect();
            if !unknown.is_empty() {
                return (
                    1,
                    String::new(),
                    format!("ui-atlas: unknown status option: {}\n", unknown.join(" ")),
                );
            }
            match format_status(&index, &resolved.atlas_root, json_out) {
                Ok(out) => (0, format!("{out}\n"), String::new()),
                Err(e) => (1, String::new(), format!("ui-atlas: {e}\n")),
            }
        }
        "find" => {
            let opts = match parse_find_args(rest) {
                Ok(o) => o,
                Err(e) => return (1, String::new(), format!("ui-atlas: {e}\n")),
            };
            let found = find_items(&index, &opts);
            match format_find_output(&found, &opts) {
                Ok(out) => (0, format!("{out}\n"), String::new()),
                Err(e) => (1, String::new(), format!("ui-atlas: {e}\n")),
            }
        }
        "show" => {
            let json_out = rest.iter().any(|a| a == "--json");
            let unknown: Vec<&str> = rest
                .iter()
                .map(String::as_str)
                .filter(|a| a.starts_with('-') && *a != "--json")
                .collect();
            if !unknown.is_empty() {
                return (
                    1,
                    String::new(),
                    format!("ui-atlas: unknown show option: {}\n", unknown.join(" ")),
                );
            }
            let positional: Vec<&str> = rest
                .iter()
                .map(String::as_str)
                .filter(|a| !a.starts_with('-'))
                .collect();
            let Some(&id) = positional.first() else {
                return (
                    1,
                    String::new(),
                    "ui-atlas: usage: ui-atlas show <id> [--json]\n".to_string(),
                );
            };

            let entry = index
                .get("entries")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|e| e.get("name").and_then(Value::as_str) == Some(id))
                });
            let source = index
                .get("sources")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|s| s.get("id").and_then(Value::as_str) == Some(id))
                });

            let Some((layer, raw)) = entry
                .map(|e| ("entries", e))
                .or_else(|| source.map(|s| ("catalog", s)))
            else {
                return (1, String::new(), format!("Not found: {id}\n"));
            };

            let rendered = if json_out {
                format_show_json(layer, raw)
            } else {
                Ok(format_show_text(layer, raw))
            };
            match rendered {
                Ok(out) => (0, format!("{out}\n"), String::new()),
                Err(e) => (1, String::new(), format!("ui-atlas: {e}\n")),
            }
        }
        other => (
            1,
            String::new(),
            format!("ui-atlas: unknown command \"{other}\"\n"),
        ),
    }
}
