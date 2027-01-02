mod codex;

use std::fs;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::config::PackagingConfig;
use crate::fs_guard::{is_non_symlink_dir, open_regular_nofollow};
use crate::model::{
    ArchiveError, Completeness, ExtractedSession, MAX_CHUNK_CHARS, MAX_JSONL_LINE_BYTES,
    MAX_SESSION_CHUNKS, SessionCandidate, SessionChunk, SessionMeta, SessionSource, SourceFilter,
    SourceKind, SourceSnapshot, canonical_session_id, is_valid_lower_uuid,
};
use crate::redact::{chunk_text, read_bounded_jsonl_line, redact_json_value, redact_text};
use crate::source_orca::{
    LiveTreeScan, append_brain_artifact_chunks, classify_redundant_log_chunks, file_mtime_ms,
    finalize_extracted_within_limits, prepare_brain_files, walk_brain_tree_for_scan,
};

pub use codex::CodexSource;

const MAX_TOOL_ARG_UNWRAP_LAYERS: usize = 3;
const MAX_TOOL_ARG_TREE_DEPTH: usize = 8;
const TOOL_ARG_REDACTED: &str = "[REDACTED]";

fn is_proxy_auth_key(k: &str) -> bool {
    k.chars()
        .filter(|&c| c != '_' && c != '-')
        .map(|c| c.to_ascii_lowercase())
        .eq("proxyauthorization".chars())
}

fn unwrap_tool_arg_json(val: &mut Value, tree_depth: usize) {
    if tree_depth >= MAX_TOOL_ARG_TREE_DEPTH {
        let should_redact = match val {
            Value::Object(m) => !m.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::String(s) => {
                let t = s.trim_start();
                t.starts_with('"')
                    || s.len() > MAX_JSONL_LINE_BYTES
                    || ((t.starts_with('{') || t.starts_with('['))
                        && serde_json::from_str::<Value>(s).is_ok())
            }
            _ => false,
        };
        if should_redact {
            *val = Value::String(TOOL_ARG_REDACTED.to_string());
        }
        return;
    }

    if matches!(val, Value::String(_)) {
        let mut unwrapped_layers = 0usize;
        while unwrapped_layers < MAX_TOOL_ARG_UNWRAP_LAYERS {
            let Value::String(s) = val else {
                break;
            };
            let trimmed = s.trim_start();
            let starts_quote = trimmed.starts_with('"');
            let starts_container = trimmed.starts_with('{') || trimmed.starts_with('[');
            if !starts_quote && !starts_container {
                break;
            }
            if s.len() > MAX_JSONL_LINE_BYTES {
                *val = Value::String(TOOL_ARG_REDACTED.to_string());
                return;
            }
            match serde_json::from_str::<Value>(s) {
                Ok(parsed) => {
                    if parsed == *val {
                        break;
                    }
                    *val = parsed;
                    unwrapped_layers += 1;
                    if !matches!(val, Value::String(_)) {
                        break;
                    }
                }
                Err(_) => {
                    if starts_quote {
                        *val = Value::String(TOOL_ARG_REDACTED.to_string());
                        return;
                    }
                    break;
                }
            }
        }
        if unwrapped_layers >= MAX_TOOL_ARG_UNWRAP_LAYERS
            && let Value::String(rem) = val
        {
            let trimmed = rem.trim_start();
            let starts_quote = trimmed.starts_with('"');
            if starts_quote || trimmed.starts_with('{') || trimmed.starts_with('[') {
                let should_redact = if rem.len() > MAX_JSONL_LINE_BYTES {
                    true
                } else {
                    match serde_json::from_str::<Value>(rem) {
                        Ok(Value::String(ps)) => ps != *rem,
                        Ok(_) => true,
                        Err(_) => starts_quote,
                    }
                };
                if should_redact {
                    *val = Value::String(TOOL_ARG_REDACTED.to_string());
                    return;
                }
            }
        }
    }

    if let Value::Object(map) = val {
        for (k, child) in map.iter_mut() {
            if is_proxy_auth_key(k) {
                let should_redact = match child {
                    Value::Null | Value::Bool(_) => false,
                    Value::String(s) => !s.is_empty() && s != TOOL_ARG_REDACTED,
                    _ => true,
                };
                if should_redact {
                    *child = Value::String(TOOL_ARG_REDACTED.to_string());
                    continue;
                }
            }
            unwrap_tool_arg_json(child, tree_depth + 1);
        }
    } else if let Value::Array(items) = val {
        for item in items.iter_mut() {
            unwrap_tool_arg_json(item, tree_depth + 1);
        }
    }
}

fn render_tool_arg_value(val: &Value) -> Option<String> {
    match val {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { "true" } else { "false" }.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().filter_map(render_tool_arg_value).collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        Value::Object(map) => {
            let mut lines = Vec::new();
            for (k, v) in map {
                let Some(rendered_v) = render_tool_arg_value(v) else {
                    continue;
                };
                let is_single_line_scalar =
                    matches!(v, Value::Bool(_) | Value::Number(_) | Value::String(_))
                        && !rendered_v.contains('\n')
                        && !rendered_v.contains('\r');
                if is_single_line_scalar {
                    lines.push(format!("{k}: {rendered_v}"));
                } else {
                    lines.push(format!("{k}:\n{rendered_v}"));
                }
            }
            if lines.is_empty() {
                None
            } else {
                Some(lines.join("\n"))
            }
        }
    }
}

fn format_tool_call_for_index(name: &str, raw_args_opt: Option<Value>) -> String {
    let Some(mut args) = raw_args_opt else {
        return format!("tool:{name}");
    };
    unwrap_tool_arg_json(&mut args, 0);
    let _ = redact_json_value(&mut args);
    match render_tool_arg_value(&args) {
        Some(rendered) if !rendered.trim().is_empty() => format!("tool:{name}\n{rendered}"),
        _ => format!("tool:{name}"),
    }
}

pub fn parse_timestamp_ms(val: &Value) -> Option<i64> {
    if let Some(n) = val.as_i64() {
        return Some(if n < 10_000_000_000 { n * 1000 } else { n });
    }
    let s = val.as_str()?.trim();
    if let Ok(n) = s.parse::<i64>() {
        return Some(if n < 10_000_000_000 { n * 1000 } else { n });
    }
    parse_iso8601_utc_ms(s)
}

pub fn parse_iso8601_utc_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let mut rest = s.get(19..).unwrap_or("");
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits: String = after_dot
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        rest = &after_dot[digits.len()..];
        if !digits.is_empty() {
            let ms_str = format!("{digits:0<3}");
            millis = ms_str.get(0..3)?.parse().ok()?;
        }
    }
    let tz_offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if (rest.starts_with('+') || rest.starts_with('-')) && rest.len() >= 6 {
        let sign = if rest.starts_with('+') { 1 } else { -1 };
        let th: i64 = rest.get(1..3)?.parse().ok()?;
        let tm: i64 = rest.get(4..6)?.parse().ok()?;
        sign * (th * 3600 + tm * 60)
    } else {
        0
    };
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset_secs;
    Some(secs * 1000 + millis)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

pub struct AgyCliSource {
    pub agy_cli_dir: PathBuf,
}

impl AgyCliSource {
    pub fn new(agy_cli_dir: PathBuf) -> Self {
        Self { agy_cli_dir }
    }
}

pub fn scan_agy_cli_deletion_tree(conv_dir: &Path) -> Result<LiveTreeScan, ArchiveError> {
    scan_agy_cli_deletion_tree_with_options(conv_dir, true)
}

pub(crate) fn scan_agy_cli_deletion_tree_with_options(
    conv_dir: &Path,
    classify_chunks: bool,
) -> Result<LiveTreeScan, ArchiveError> {
    if !is_non_symlink_dir(conv_dir) {
        return Err(ArchiveError::SafetyRefused(format!(
            "agy-cli conversation directory is missing or symlink: {}",
            conv_dir.display()
        )));
    }
    let mut scan = LiveTreeScan {
        files: Vec::new(),
        excluded_entries: Vec::new(),
        max_mtime_ms: 0,
        tree_unprunable: false,
        has_brain_symlinks: false,
        has_unknown_brain_files: false,
        redundant_chunk_count: 0,
        redundant_chunk_bytes: 0,
    };
    walk_brain_tree_for_scan(conv_dir, "", &mut scan);
    if classify_chunks {
        classify_redundant_log_chunks(conv_dir, &mut scan);
    }
    scan.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    scan.excluded_entries
        .sort_by(|a, b| (&a.path_sha256, &a.kind).cmp(&(&b.path_sha256, &b.kind)));
    Ok(scan)
}

fn find_agy_transcript(conv_dir: &Path) -> Option<PathBuf> {
    let logs = conv_dir.join(".system_generated").join("logs");
    let full = logs.join("transcript_full.jsonl");
    if full.is_file() {
        return Some(full);
    }
    let short = logs.join("transcript.jsonl");
    if short.is_file() {
        return Some(short);
    }
    None
}

pub fn check_agy_cli_tail_settled(conv_dir: &Path) -> bool {
    let undelivered = conv_dir
        .join(".system_generated")
        .join("messages")
        .join("undelivered");
    if let Ok(meta) = fs::symlink_metadata(&undelivered) {
        if meta.file_type().is_symlink() {
            return false;
        }
        if meta.file_type().is_dir()
            && fs::read_dir(&undelivered)
                .map(|mut rd| rd.next().is_some())
                .unwrap_or(true)
        {
            return false;
        }
    }
    let Some(tpath) = find_agy_transcript(conv_dir) else {
        return false;
    };
    let Ok((file, _)) = open_regular_nofollow(&tpath) else {
        return false;
    };
    let mut reader = BufReader::new(file);
    let mut last_valid: Option<Value> = None;
    let mut saw_non_empty = false;
    let mut last_was_bad = false;
    loop {
        match read_bounded_jsonl_line(&mut reader, MAX_JSONL_LINE_BYTES) {
            Ok((0, _, _)) => break,
            Ok((_, _, None)) => {
                saw_non_empty = true;
                last_was_bad = true;
            }
            Ok((_, _, Some(raw))) => {
                let Ok(s) = std::str::from_utf8(&raw) else {
                    saw_non_empty = true;
                    last_was_bad = true;
                    continue;
                };
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    continue;
                }
                saw_non_empty = true;
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(v) => {
                        last_valid = Some(v);
                        last_was_bad = false;
                    }
                    Err(_) => last_was_bad = true,
                }
            }
            Err(_) => return false,
        }
    }
    if !saw_non_empty || last_was_bad {
        return false;
    }
    let Some(last) = last_valid else {
        return false;
    };
    last.get("source").and_then(Value::as_str) == Some("MODEL")
        && last.get("status").and_then(Value::as_str) == Some("DONE")
}

fn extract_redacted_user_title(redacted_clean: &str) -> Option<String> {
    let body = if let Some(start) = redacted_clean.find("<USER_REQUEST>") {
        let after = &redacted_clean[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after.find("</USER_REQUEST>") {
            &after[..end]
        } else {
            after
        }
    } else {
        redacted_clean
    };
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(80).collect())
}

impl SessionSource for AgyCliSource {
    fn source_kind(&self) -> SourceKind {
        SourceKind::AgyCli
    }

    fn scan_candidates(
        &self,
        filter: &SourceFilter,
    ) -> Result<Vec<SessionCandidate>, ArchiveError> {
        let brain_dir = self.agy_cli_dir.join("brain");
        match fs::symlink_metadata(&brain_dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(ArchiveError::RuntimeIo(e.to_string())),
            Ok(m) if m.file_type().is_symlink() || !m.file_type().is_dir() => {
                return Err(ArchiveError::SafetyRefused(format!(
                    "agy-cli brain root is symlink or non-dir: {}",
                    brain_dir.display()
                )));
            }
            Ok(_) => {}
        }
        let mut out = Vec::new();
        for entry_res in fs::read_dir(&brain_dir)? {
            let entry = entry_res?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_valid_lower_uuid(&name) {
                continue;
            }
            let conv_dir = entry.path();
            let meta = fs::symlink_metadata(&conv_dir)?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                continue;
            }
            let settled = check_agy_cli_tail_settled(&conv_dir);
            if !settled && !filter.include_open {
                continue;
            }
            let updated_ms = compute_agy_quick_mtime_ms(&conv_dir)?;
            if let Some(days) = filter.older_than_days {
                let cutoff = filter.now_ms - (days as i64) * 86_400_000;
                if updated_ms > cutoff {
                    continue;
                }
            }
            out.push(SessionCandidate {
                session_id: canonical_session_id(SourceKind::AgyCli, &name),
                source: SourceKind::AgyCli,
                raw_id: name,
                updated_at_ms: updated_ms,
                is_open_or_active: !settled,
                local_path: Some(conv_dir),
            });
        }
        out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        Ok(out)
    }

    fn extract_session(
        &self,
        candidate: &SessionCandidate,
        limits: &PackagingConfig,
    ) -> Result<ExtractedSession, ArchiveError> {
        if !is_valid_lower_uuid(&candidate.raw_id) {
            return Err(ArchiveError::SafetyRefused(format!(
                "invalid agy-cli raw_id '{}'",
                candidate.raw_id
            )));
        }
        let conv_dir = self.agy_cli_dir.join("brain").join(&candidate.raw_id);
        if !is_non_symlink_dir(&conv_dir) {
            return Err(ArchiveError::SessionNotFound(format!(
                "agy-cli conversation dir '{}' not found",
                conv_dir.display()
            )));
        }
        let scan = scan_agy_cli_deletion_tree(&conv_dir)?;
        let prep = prepare_brain_files(&conv_dir, "", limits, scan)?;
        let settled = check_agy_cli_tail_settled(&conv_dir);

        let mut chunks = Vec::new();
        let mut index_extras = Vec::new();
        let mut total_redactions = prep.redaction_count;
        let mut first_ts: Option<i64> = None;
        let mut last_ts: Option<i64> = None;
        let mut title = format!("Antigravity CLI {}", &candidate.raw_id[..8]);
        let mut seq_counter = 0i64;
        let mut had_bad_line = false;

        if let Some(tpath) = find_agy_transcript(&conv_dir)
            && let Ok((file, _)) = open_regular_nofollow(&tpath)
        {
            let mut reader = BufReader::new(file);
            loop {
                match read_bounded_jsonl_line(&mut reader, MAX_JSONL_LINE_BYTES) {
                    Ok((0, _, _)) => break,
                    Ok((_, _, None)) => had_bad_line = true,
                    Ok((_, _, Some(raw))) => {
                        let Ok(s) = std::str::from_utf8(&raw) else {
                            had_bad_line = true;
                            continue;
                        };
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(mut val) = serde_json::from_str::<Value>(trimmed) else {
                            had_bad_line = true;
                            continue;
                        };
                        let mut raw_tool_args: Vec<Option<Value>> =
                            if index_extras.len() < MAX_SESSION_CHUNKS {
                                let cap = MAX_SESSION_CHUNKS.saturating_sub(index_extras.len());
                                val.get("tool_calls")
                                    .and_then(Value::as_array)
                                    .map(|calls| {
                                        calls
                                            .iter()
                                            .take(cap)
                                            .map(|call| {
                                                call.get("args").filter(|v| !v.is_null()).cloned()
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default()
                            } else {
                                Vec::new()
                            };
                        total_redactions += redact_json_value(&mut val);
                        let ts = val
                            .get("created_at")
                            .or_else(|| val.get("timestamp"))
                            .and_then(parse_timestamp_ms);
                        if let Some(t) = ts {
                            if first_ts.is_none() {
                                first_ts = Some(t);
                            }
                            last_ts = Some(last_ts.map_or(t, |cur| cur.max(t)));
                        }
                        let role = val
                            .get("source")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .to_ascii_lowercase();
                        let kind = val
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("message")
                            .to_ascii_lowercase();
                        if let Some(content) = val.get("content").and_then(Value::as_str)
                            && !content.trim().is_empty()
                        {
                            let (clean, rcnt) = redact_text(content);
                            total_redactions += rcnt;
                            let is_user_msg =
                                kind == "user_input" || role == "user" || role.starts_with("user_");
                            if title.starts_with("Antigravity CLI ")
                                && is_user_msg
                                && let Some(t) = extract_redacted_user_title(&clean)
                            {
                                title = t;
                            }
                            for piece in chunk_text(&clean, MAX_CHUNK_CHARS) {
                                if chunks.len() >= MAX_SESSION_CHUNKS {
                                    had_bad_line = true;
                                    break;
                                }
                                chunks.push(SessionChunk {
                                    seq: seq_counter,
                                    kind: kind.clone(),
                                    role: role.clone(),
                                    created_at_ms: ts.unwrap_or(prep.max_mtime_ms),
                                    text: piece,
                                });
                                seq_counter += 1;
                            }
                        }
                        let extra_ts = ts.unwrap_or(prep.max_mtime_ms);
                        if let Some(calls) = val.get("tool_calls").and_then(Value::as_array) {
                            for (call_idx, call) in calls.iter().enumerate() {
                                if index_extras.len() >= MAX_SESSION_CHUNKS {
                                    break;
                                }
                                let name = call
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown");
                                let raw_args_opt =
                                    raw_tool_args.get_mut(call_idx).and_then(Option::take);
                                let raw_extra = format_tool_call_for_index(name, raw_args_opt);
                                let (clean_extra, _) = redact_text(&raw_extra);
                                for piece in chunk_text(&clean_extra, MAX_CHUNK_CHARS) {
                                    if index_extras.len() >= MAX_SESSION_CHUNKS {
                                        break;
                                    }
                                    index_extras.push(SessionChunk {
                                        seq: 0,
                                        kind: "tool-call".to_string(),
                                        role: role.clone(),
                                        created_at_ms: extra_ts,
                                        text: piece,
                                    });
                                }
                            }
                        }
                        if let Some(err_str) = val.get("error").and_then(Value::as_str)
                            && !err_str.trim().is_empty()
                            && index_extras.len() < MAX_SESSION_CHUNKS
                        {
                            let (clean_extra, _) = redact_text(err_str);
                            for piece in chunk_text(&clean_extra, MAX_CHUNK_CHARS) {
                                if index_extras.len() >= MAX_SESSION_CHUNKS {
                                    break;
                                }
                                index_extras.push(SessionChunk {
                                    seq: 0,
                                    kind: "error".to_string(),
                                    role: role.clone(),
                                    created_at_ms: extra_ts,
                                    text: piece,
                                });
                            }
                        }
                    }
                    Err(_) => {
                        had_bad_line = true;
                        break;
                    }
                }
            }
        }

        let created_at_ms = first_ts.unwrap_or(prep.max_mtime_ms);
        let updated_at_ms = last_ts.unwrap_or(0).max(prep.max_mtime_ms);
        let completeness = if prep.incomplete || had_bad_line {
            Completeness::IncompleteCapped
        } else {
            Completeness::Full
        };

        let snapshot = SourceSnapshot {
            source_dir_exists: true,
            tree_unprunable: prep.tree_unprunable,
            max_tree_mtime_ms: prep.max_mtime_ms,
            updated_at_ms,
            journal_row_count: 0,
            journal_max_seq: 0,
            agy_tail_settled: settled,
            files: prep.snapshot_files,
            excluded_entries: prep.excluded_entries,
        };
        let meta = SessionMeta {
            session_id: candidate.session_id.clone(),
            source: SourceKind::AgyCli,
            raw_id: candidate.raw_id.clone(),
            provider: "antigravity-cli".to_string(),
            title,
            workspace: "unknown".to_string(),
            workspace_path_known: false,
            created_at_ms,
            updated_at_ms,
            is_open_or_active: !settled,
            content_fingerprint: String::new(),
            completeness,
            redaction_count: total_redactions,
            local_source_bytes: prep.total_local_bytes,
            source_snapshot: snapshot,
        };

        let mut extracted = ExtractedSession {
            meta,
            chunks,
            index_extras,
            index_artifact_offset: 0,
            prepared_files: prep.prepared_files,
            excluded_reasons: prep.excluded_reasons,
            header_exceeds_limit: false,
        };
        finalize_extracted_within_limits(&mut extracted, limits);
        extracted.index_artifact_offset = extracted.index_extras.len();
        append_brain_artifact_chunks(
            &extracted.prepared_files,
            extracted.meta.updated_at_ms,
            &mut extracted.index_extras,
            extracted.chunks.len(),
        );
        Ok(extracted)
    }
}

fn compute_agy_quick_mtime_ms(dir: &Path) -> Result<i64, ArchiveError> {
    let mut max_ms = file_mtime_ms(&fs::symlink_metadata(dir)?);
    for entry_res in fs::read_dir(dir)? {
        let entry = entry_res?;
        let p = entry.path();
        let m = fs::symlink_metadata(&p)?;
        if m.file_type().is_symlink() {
            continue;
        }
        if m.file_type().is_dir() {
            max_ms = max_ms.max(compute_agy_quick_mtime_ms(&p)?);
        } else if m.file_type().is_file() {
            max_ms = max_ms.max(file_mtime_ms(&m));
        }
    }
    Ok(max_ms)
}
