//! Data model, schema/secret/path validation, and deterministic `llms.txt` rendering.

use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: u32 = 1;
pub const LLMS_MAX_LINES: usize = 80;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PitfallIndexFile {
    #[serde(rename = "schemaVersion")]
    pub schema_version: u32,
    pub entries: Vec<PitfallEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PitfallEntry {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub apps: Vec<String>,
    pub tools: Vec<String>,
    pub symptoms: Vec<String>,
    pub error_signatures: Vec<String>,
    pub keywords: Vec<String>,
    pub root_cause: String,
    pub diagnosis: Vec<String>,
    pub fix_sop: Vec<String>,
    pub avoid: Vec<String>,
    pub verified_on: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_issue: Option<String>,
    #[serde(default = "default_true")]
    pub in_l0: bool,
}

fn is_valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() < 3 || bytes.len() > 64 {
        return false;
    }
    let mut prev_hyphen = true;
    for &b in bytes {
        if b.is_ascii_lowercase() || b.is_ascii_digit() {
            prev_hyphen = false;
        } else if b == b'-' {
            if prev_hyphen {
                return false;
            }
            prev_hyphen = true;
        } else {
            return false;
        }
    }
    !prev_hyphen
}

fn is_valid_date(date: &str) -> bool {
    let bytes = date.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let digits_ok = bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit);
    if !digits_ok {
        return false;
    }
    let month: u32 = date[5..7].parse().unwrap_or(0);
    let day: u32 = date[8..10].parse().unwrap_or(0);
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

fn is_valid_source_issue(issue: &str) -> bool {
    let Some((prefix, num)) = issue.split_once('-') else {
        return false;
    };
    let pb = prefix.as_bytes();
    let nb = num.as_bytes();
    if pb.len() < 2 || pb.len() > 10 || nb.is_empty() || nb.len() > 7 {
        return false;
    }
    if !pb[0].is_ascii_uppercase() {
        return false;
    }
    pb[1..]
        .iter()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && nb.iter().all(u8::is_ascii_digit)
}

fn has_forbidden_char(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{061C}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{FEFF}'
                    | '\u{FFF9}'..='\u{FFFB}'
            )
    })
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_b64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn has_prefixed_token(s: &str, prefix: &str, min_tail: usize) -> bool {
    let bytes = s.as_bytes();
    let mut start = 0;
    while let Some(pos) = s[start..].find(prefix) {
        let idx = start + pos;
        let tail_start = idx + prefix.len();
        let tail_len = bytes[tail_start..]
            .iter()
            .take_while(|&&b| is_token_byte(b))
            .count();
        if tail_len >= min_tail {
            return true;
        }
        start = tail_start;
    }
    false
}

fn has_akia_key(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut start = 0;
    while let Some(pos) = s[start..].find("AKIA") {
        let tail_start = start + pos + 4;
        if bytes.len() >= tail_start + 16
            && bytes[tail_start..tail_start + 16]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return true;
        }
        start = tail_start;
    }
    false
}

fn has_xox_token(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut start = 0;
    while let Some(pos) = s[start..].find("xox") {
        let idx = start + pos;
        if bytes.len() >= idx + 5
            && matches!(bytes[idx + 3], b'b' | b'a' | b'p' | b'r' | b's')
            && bytes[idx + 4] == b'-'
        {
            return true;
        }
        start = idx + 3;
    }
    false
}

fn has_long_jwt(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut start = 0;
    while let Some(pos) = s[start..].find("eyJ") {
        let idx = start + pos;
        let rest = &bytes[idx..];
        let seg1 = rest.iter().take_while(|&&b| is_b64url_byte(b)).count();
        if seg1 >= 16 && rest.get(seg1) == Some(&b'.') {
            let after1 = &rest[seg1 + 1..];
            let seg2 = after1.iter().take_while(|&&b| is_b64url_byte(b)).count();
            if seg2 >= 16 && after1.get(seg2) == Some(&b'.') {
                let after2 = &after1[seg2 + 1..];
                let seg3 = after2.iter().take_while(|&&b| is_b64url_byte(b)).count();
                if seg3 >= 16 {
                    return true;
                }
            }
        }
        start = idx + 3;
    }
    false
}

fn has_bearer_secret(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut start = 0;
    while let Some(pos) = s[start..].find("Bearer ") {
        let tail_start = start + pos + 7;
        let tail_len = bytes[tail_start..]
            .iter()
            .take_while(|&&b| !b.is_ascii_whitespace())
            .count();
        if tail_len >= 20 {
            return true;
        }
        start = tail_start;
    }
    false
}

fn contains_secret_pattern(s: &str) -> bool {
    has_prefixed_token(s, "sk-", 20)
        || s.contains("lin_api_")
        || s.contains("ghp_")
        || s.contains("github_pat_")
        || s.contains("glpat-")
        || has_xox_token(s)
        || has_akia_key(s)
        || has_prefixed_token(s, "AIza", 35)
        || (s.contains("-----BEGIN ") && s.contains("PRIVATE KEY-----"))
        || has_long_jwt(s)
        || has_bearer_secret(s)
}

fn has_non_empty_segment_after(norm: &str, needle: &str) -> bool {
    let bytes = norm.as_bytes();
    let mut start = 0;
    while let Some(pos) = norm[start..].find(needle) {
        let after = start + pos + needle.len();
        if let Some(&next) = bytes.get(after)
            && next != b'/'
            && !next.is_ascii_whitespace()
        {
            return true;
        }
        start = after;
    }
    false
}

fn contains_personal_path(s: &str) -> bool {
    let norm = s.replace('\\', "/").to_ascii_lowercase();
    if has_non_empty_segment_after(&norm, "/users/") || has_non_empty_segment_after(&norm, "/home/")
    {
        return true;
    }
    let bytes = norm.as_bytes();
    for i in 0..bytes.len().saturating_sub(9) {
        if bytes[i].is_ascii_alphabetic()
            && norm[i + 1..].starts_with(":/users/")
            && let Some(&next) = bytes.get(i + 9)
            && next != b'/'
            && !next.is_ascii_whitespace()
        {
            return true;
        }
    }
    false
}

fn validate_text(
    field: &str,
    val: &str,
    max_chars: usize,
    public_repo_strict: bool,
) -> Result<(), String> {
    if val.trim().is_empty() {
        return Err(format!("invalid_entry: field '{field}' must not be empty"));
    }
    if has_forbidden_char(val) {
        return Err(format!(
            "invalid_entry: field '{field}' contains forbidden control, BiDi, or zero-width characters"
        ));
    }
    let count = val.chars().count();
    if count > max_chars {
        return Err(format!(
            "invalid_entry: field '{field}' length {count} exceeds limit {max_chars}"
        ));
    }
    if contains_secret_pattern(val) {
        return Err(format!(
            "secret_detected: field '{field}' matches a credential or private key pattern"
        ));
    }
    if public_repo_strict && contains_personal_path(val) {
        return Err(format!(
            "personal_path_detected: field '{field}' contains a machine-local home directory path; use '~/' instead"
        ));
    }
    Ok(())
}

fn validate_list(
    field: &str,
    items: &[String],
    min_items: usize,
    max_items: usize,
    max_item_chars: usize,
    public_repo_strict: bool,
) -> Result<(), String> {
    if items.len() < min_items || items.len() > max_items {
        return Err(format!(
            "invalid_entry: field '{field}' count {} must be in {min_items}..={max_items}",
            items.len()
        ));
    }
    for (idx, item) in items.iter().enumerate() {
        validate_text(
            &format!("{field}[{idx}]"),
            item,
            max_item_chars,
            public_repo_strict,
        )?;
    }
    Ok(())
}

/// Validates schema bounds, control/BiDi chars, credential patterns, and optional public-repo path hygiene.
pub fn validate_entry(entry: &PitfallEntry, public_repo_strict: bool) -> Result<(), String> {
    if !is_valid_id(&entry.id) {
        return Err(format!(
            "invalid_entry: id '{}' must be 3..=64 lowercase ASCII kebab-case",
            entry.id
        ));
    }
    validate_text("title", &entry.title, 140, public_repo_strict)?;
    validate_text("summary", &entry.summary, 220, public_repo_strict)?;
    validate_list("apps", &entry.apps, 1, 12, 80, public_repo_strict)?;
    validate_list("tools", &entry.tools, 1, 12, 80, public_repo_strict)?;
    validate_list("symptoms", &entry.symptoms, 1, 8, 240, public_repo_strict)?;
    validate_list(
        "error_signatures",
        &entry.error_signatures,
        0,
        12,
        200,
        public_repo_strict,
    )?;
    validate_list("keywords", &entry.keywords, 1, 20, 64, public_repo_strict)?;
    validate_text("root_cause", &entry.root_cause, 600, public_repo_strict)?;
    validate_list("diagnosis", &entry.diagnosis, 1, 8, 320, public_repo_strict)?;
    validate_list("fix_sop", &entry.fix_sop, 1, 10, 320, public_repo_strict)?;
    validate_list("avoid", &entry.avoid, 1, 8, 240, public_repo_strict)?;
    if !is_valid_date(&entry.verified_on) {
        return Err(format!(
            "invalid_entry: verified_on '{}' must be YYYY-MM-DD",
            entry.verified_on
        ));
    }
    if let Some(issue) = entry.source_issue.as_deref() {
        validate_text("source_issue", issue, 20, public_repo_strict)?;
        if !is_valid_source_issue(issue) {
            return Err(format!(
                "invalid_entry: source_issue '{issue}' must match ^[A-Z][A-Z0-9]{{1,9}}-[0-9]{{1,7}}$"
            ));
        }
    }
    Ok(())
}

/// Serializes entries sorted by `id` into canonical pretty JSON with trailing newline.
pub fn serialize_index_pretty(entries: &[PitfallEntry]) -> Result<String, String> {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    let doc = PitfallIndexFile {
        schema_version: SCHEMA_VERSION,
        entries: sorted,
    };
    let mut out = serde_json::to_string_pretty(&doc)
        .map_err(|e| format!("serialize_error: failed to serialize index: {e}"))?;
    out.push('\n');
    Ok(out)
}

/// Deterministically renders `resources/llms.txt` and enforces the `<= 80` line budget.
pub fn render_llms_txt(entries: &[PitfallEntry]) -> Result<String, String> {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));

    let l0_entries: Vec<&PitfallEntry> = sorted.iter().filter(|e| e.in_l0).collect();

    let mut lines: Vec<String> = vec![
        "# Mochan App Pitfalls KB (L0 Routing Table)".to_string(),
        String::new(),
        "Three-tier background-app pitfalls index (L0 this file <=80 lines -> L1 `app-pitfalls find` -> L2 `app-pitfalls show <id>`).".to_string(),
        "Rule: Stay 100% background (never call `activate` or `screencapture` to debug); run `app-pitfalls doctor --json` first on empty accessibility/window errors.".to_string(),
        String::new(),
        "## Lookup Protocol".to_string(),
        "1. Check Built-in Pitfalls below; on empty window/AX errors, run `app-pitfalls doctor --json` or `app-pitfalls doctor --app gemini --json`.".to_string(),
        "2. Run `app-pitfalls find \"<error or symptom>\"` for Top-5 ranked matches across `builtin` + `local` overlay.".to_string(),
        "3. Before acting, run `app-pitfalls show <id>` to inspect verified `root_cause`, `diagnosis`, `fix_sop`, and `avoid`.".to_string(),
        String::new(),
        "## Built-in Pitfalls (`resources/index.json`)".to_string(),
    ];
    for entry in &l0_entries {
        let apps = entry.apps.join(", ");
        lines.push(format!("- `{}` [{}] — {}", entry.id, apps, entry.summary));
    }
    lines.push(String::new());
    lines.push("## CLI Quick Reference (`app-pitfalls`)".to_string());
    lines.push("- `app-pitfalls doctor --json` — macOS in-memory `< 1ms` fake screen-lock check (`SACShieldWindowShowing` vs `notifyd`) + KB health.".to_string());
    lines.push("- `app-pitfalls doctor --app gemini --json` — Read-only `isHidden`, onscreen window count & Mini Chat log check (add `--unhide` for single hidden instance).".to_string());
    lines.push("- `app-pitfalls find \"<query>\"` — Ranked Top-5 lookup (`--app`, `--tool`, `--layer builtin|local|all`, `--limit`, `--json`).".to_string());
    lines.push(
        "- `app-pitfalls show <id>` — Full L2 entry (`--layer builtin|local|all`, `--json`)."
            .to_string(),
    );
    lines.push("- `app-pitfalls add --from-json <file>` — Record new verified pitfall into local overlay (`--stdin`, `--overwrite`).".to_string());
    lines.push("- `app-pitfalls promote <id> --repo-root <wt>` — Export clean local entry back to repo `index.json` + `llms.txt` (`--dry-run`, `--in-l0`, `--prune-local`).".to_string());
    lines.push(String::new());
    lines.push("## Inventory".to_string());
    lines.push(format!(
        "- Entries: {} total ({} in L0)",
        sorted.len(),
        l0_entries.len()
    ));

    if lines.len() > LLMS_MAX_LINES {
        return Err(format!(
            "l0_budget_exceeded: rendered llms.txt has {} lines (limit {})",
            lines.len(),
            LLMS_MAX_LINES
        ));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}
