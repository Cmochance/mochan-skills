//! Multi-`appDataDir` transcript path resolution (`CHX-45` hardened) and
//! 64 KiB backward chunked scanner for `transcript_full.jsonl` / `transcript.jsonl`.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::config::safe_expanduser;

/// Default backward scan chunk size (64 KiB).
pub const DEFAULT_CHUNK_SIZE: usize = 64 * 1024;
/// Maximum bytes scanned backward from EOF (4 MiB) so extreme turns never stall or OOM.
pub const MAX_TAIL_SCAN_BYTES: usize = 4 * 1024 * 1024;
/// Maximum single JSONL line length retained while scanning (2 MiB).
pub const MAX_SINGLE_LINE_BYTES: usize = 2 * 1024 * 1024;
/// Head/tail bytes kept from skipped oversized lines to still detect `USER_INPUT` boundaries.
const OVERSIZED_SNIPPET_BYTES: usize = 512;

/// Parsed tool call inside a `PLANNER_RESPONSE` transcript line.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolCallRecord {
    /// Tool name (e.g. `"update_steps"`).
    pub name: Option<String>,
    /// Tool arguments map.
    pub args: Option<Value>,
}

/// Minimal fields needed from a transcript JSONL record.
#[derive(Debug, Clone, Deserialize)]
pub struct TranscriptEntry {
    /// Sequential step index.
    pub step_index: Option<i64>,
    /// Record type (e.g. `"USER_INPUT"`, `"PLANNER_RESPONSE"`, `"GENERIC"`).
    #[serde(rename = "type")]
    pub step_type: Option<String>,
    /// Visible text content emitted by the step.
    pub content: Option<String>,
    /// Tool calls invoked during a `PLANNER_RESPONSE`.
    pub tool_calls: Option<Vec<ToolCallRecord>>,
}

/// Extracted current-turn data from the tail of the transcript.
#[derive(Debug, Default)]
pub struct TurnTranscript {
    /// `step_index` of the latest `USER_INPUT` if located within the tail scan window.
    pub last_user_step: Option<i64>,
    /// Chronological `PLANNER_RESPONSE` entries belonging to the current turn.
    pub planner_responses: Vec<TranscriptEntry>,
}

/// Validate conversation/session ID as a safe single path segment
/// (`^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`).
#[must_use]
pub fn is_safe_session_id(cid: &str) -> bool {
    let bytes = cid.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Build the deduplicated, priority-ordered list of candidate transcript paths from a hook payload.
///
/// Rejects paths containing `..` (`ParentDir`) and only synthesizes a sibling
/// `transcript_full.jsonl` when `transcriptPath` itself ends with `transcript.jsonl`.
#[must_use]
pub fn resolve_transcript_candidates(
    payload: &Map<String, Value>,
    home_dir: Option<&Path>,
    agy_data_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(12);

    // 1) Explicit transcriptPath (prefer sibling transcript_full.jsonl only when named transcript.jsonl).
    for key in ["transcriptPath", "transcript_path"] {
        if let Some(raw) = payload.get(key).and_then(Value::as_str).map(str::trim)
            && !raw.is_empty()
            && !raw.contains('\0')
        {
            let tp = safe_expanduser(raw, home_dir);
            if has_parent_dir_component(&tp) {
                continue;
            }
            if tp.file_name().is_some_and(|n| n == "transcript.jsonl") {
                push_unique(&mut candidates, tp.with_file_name("transcript_full.jsonl"));
            }
            push_unique(&mut candidates, tp);
        }
    }

    // 2) Derive from artifactDirectoryPath (<brain>/<cid>[/artifacts]).
    for key in ["artifactDirectoryPath", "artifact_directory_path"] {
        if let Some(raw) = payload.get(key).and_then(Value::as_str).map(str::trim)
            && !raw.is_empty()
            && !raw.contains('\0')
        {
            let art = safe_expanduser(raw, home_dir);
            if has_parent_dir_component(&art) {
                continue;
            }
            let brain_dir = normalize_brain_dir(&art);
            let logs = brain_dir.join(".system_generated").join("logs");
            push_unique(&mut candidates, logs.join("transcript_full.jsonl"));
            push_unique(&mut candidates, logs.join("transcript.jsonl"));
        }
    }

    // 3) Probe known Antigravity appDataDirs using validated conversationId (CHX-45).
    let cid = ["conversationId", "conversation_id", "session_id"]
        .into_iter()
        .find_map(|k| {
            payload
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .filter(|s| is_safe_session_id(s));

    if let Some(cid) = cid {
        let mut data_dirs: Vec<PathBuf> = Vec::with_capacity(4);
        if let Some(dir) = agy_data_dir {
            data_dirs.push(dir.to_path_buf());
        }
        if let Some(home) = home_dir {
            let gem = home.join(".gemini");
            data_dirs.push(gem.join("antigravity-cli"));
            data_dirs.push(gem.join("antigravity"));
            data_dirs.push(gem.join("antigravity-ide"));
        }
        for data_dir in data_dirs {
            let logs = data_dir
                .join("brain")
                .join(cid)
                .join(".system_generated")
                .join("logs");
            push_unique(&mut candidates, logs.join("transcript_full.jsonl"));
            push_unique(&mut candidates, logs.join("transcript.jsonl"));
        }
    }

    candidates
}

/// Resolve the first non-empty regular transcript file path from hook payload fields.
#[must_use]
pub fn resolve_transcript_path(
    payload: &Map<String, Value>,
    home_dir: Option<&Path>,
    agy_data_dir: Option<&Path>,
) -> Option<PathBuf> {
    resolve_transcript_candidates(payload, home_dir, agy_data_dir)
        .into_iter()
        .find(|p| open_regular_nonempty(p).is_ok())
}

/// Try all resolved transcript candidates in priority order until one loads non-empty turn data,
/// skipping 0-byte, symlink, FIFO, and unreadable files (logging non-`NotFound` errors to `stderr`).
#[must_use]
pub fn load_best_current_turn(
    payload: &Map<String, Value>,
    home_dir: Option<&Path>,
    agy_data_dir: Option<&Path>,
) -> Option<TurnTranscript> {
    for path in resolve_transcript_candidates(payload, home_dir, agy_data_dir) {
        let mut file = match open_regular_nonempty(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => continue, // 0-byte file
            Err(err) => {
                eprintln!(
                    "Warning: anti-stall-guard skipped unreadable transcript {}: {err}",
                    path.display()
                );
                continue;
            }
        };
        match load_current_turn_from_file(
            &mut file,
            DEFAULT_CHUNK_SIZE,
            MAX_TAIL_SCAN_BYTES,
            MAX_SINGLE_LINE_BYTES,
        ) {
            Ok(turn) if turn.last_user_step.is_some() || !turn.planner_responses.is_empty() => {
                return Some(turn);
            }
            Ok(_) => continue,
            Err(err) => {
                eprintln!(
                    "Warning: anti-stall-guard failed scanning {}: {err}",
                    path.display()
                );
            }
        }
    }
    None
}

fn open_regular_nonempty(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);

    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "not a regular file",
        ));
    }
    if meta.len() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "empty transcript file",
        ));
    }
    Ok(file)
}

fn has_parent_dir_component(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

fn push_unique(list: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !list.iter().any(|p| p == &candidate) {
        list.push(candidate);
    }
}

fn normalize_brain_dir(path: &Path) -> PathBuf {
    if path.file_name().is_some_and(|n| n == "artifacts")
        && let Some(parent) = path.parent()
        && parent
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "brain")
    {
        return parent.to_path_buf();
    }
    path.to_path_buf()
}

/// Scan `path` backward from EOF in 64 KiB chunks until the latest `USER_INPUT` step is reached.
///
/// # Errors
/// Returns an `io::Error` if opening or reading `path` fails.
pub fn load_current_turn(path: &Path) -> io::Result<TurnTranscript> {
    load_current_turn_with_limits(
        path,
        DEFAULT_CHUNK_SIZE,
        MAX_TAIL_SCAN_BYTES,
        MAX_SINGLE_LINE_BYTES,
    )
}

/// Configurable version of [`load_current_turn`] for deterministic chunk-boundary testing.
///
/// # Errors
/// Returns an `io::Error` if opening, seeking, or reading `path` fails.
pub fn load_current_turn_with_limits(
    path: &Path,
    chunk_size: usize,
    max_scan_bytes: usize,
    max_line_bytes: usize,
) -> io::Result<TurnTranscript> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let mut file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "transcript path is not a regular file",
        ));
    }
    load_current_turn_from_file(&mut file, chunk_size, max_scan_bytes, max_line_bytes)
}

enum ScannedLine<'a> {
    Full(&'a [u8]),
    Oversized { head: &'a [u8], tail: &'a [u8] },
}

fn load_current_turn_from_file(
    file: &mut File,
    chunk_size: usize,
    max_scan_bytes: usize,
    max_line_bytes: usize,
) -> io::Result<TurnTranscript> {
    let mut result = TurnTranscript::default();
    let mut rev_responses: Vec<TranscriptEntry> = Vec::new();

    for_each_line_reverse(
        file,
        chunk_size.max(1),
        max_scan_bytes,
        max_line_bytes,
        |scanned| match scanned {
            ScannedLine::Oversized { head, tail } => {
                // Still enforce turn boundary if an oversized USER_INPUT line (>2 MiB) is skipped.
                if let Some(step_idx) = detect_oversized_user_input(head, tail) {
                    result.last_user_step = step_idx;
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            }
            ScannedLine::Full(line) => {
                let trimmed = trim_ascii_whitespace(line);
                if trimmed.is_empty() || trimmed[0] != b'{' {
                    return ControlFlow::Continue(());
                }
                if !contains_subslice(trimmed, b"USER_INPUT")
                    && !contains_subslice(trimmed, b"PLANNER_RESPONSE")
                {
                    return ControlFlow::Continue(());
                }
                let Ok(entry) = serde_json::from_slice::<TranscriptEntry>(trimmed) else {
                    return ControlFlow::Continue(());
                };
                match entry.step_type.as_deref() {
                    Some("USER_INPUT") => {
                        result.last_user_step = entry.step_index;
                        ControlFlow::Break(())
                    }
                    Some("PLANNER_RESPONSE") => {
                        rev_responses.push(entry);
                        ControlFlow::Continue(())
                    }
                    _ => ControlFlow::Continue(()),
                }
            }
        },
    )?;

    rev_responses.reverse();
    result.planner_responses = rev_responses;
    Ok(result)
}

/// Detect whether an oversized JSONL line (> `max_line_bytes`) is a top-level `USER_INPUT` record
/// by inspecting only metadata outside `"content"` in its head/tail snippets.
fn detect_oversized_user_input(head: &[u8], tail: &[u8]) -> Option<Option<i64>> {
    let trimmed_head = trim_ascii_whitespace(head);
    if trimmed_head.first() != Some(&b'{') {
        return None;
    }
    let meta_head = match find_subslice(trimmed_head, b"\"content\"") {
        Some(pos) => &trimmed_head[..pos],
        None => trimmed_head,
    };

    // Never misclassify GENERIC / PLANNER_RESPONSE / SYSTEM_MESSAGE even if content quotes USER_INPUT.
    if has_type_value(meta_head, b"GENERIC")
        || has_type_value(meta_head, b"PLANNER_RESPONSE")
        || has_type_value(meta_head, b"SYSTEM_MESSAGE")
        || has_type_value(tail, b"GENERIC")
        || has_type_value(tail, b"PLANNER_RESPONSE")
        || has_type_value(tail, b"SYSTEM_MESSAGE")
    {
        return None;
    }

    let is_user_input = has_type_value(meta_head, b"USER_INPUT")
        || (!contains_subslice(tail, b"\"content\"") && has_type_value(tail, b"USER_INPUT"));
    if !is_user_input {
        return None;
    }

    let step_idx =
        parse_step_index_from_slice(meta_head).or_else(|| parse_step_index_from_slice(tail));
    Some(step_idx)
}

fn has_type_value(slice: &[u8], expected: &[u8]) -> bool {
    let mut compact = Vec::with_capacity(10 + expected.len());
    compact.extend_from_slice(b"\"type\":\"");
    compact.extend_from_slice(expected);
    compact.push(b'"');
    if contains_subslice(slice, &compact) {
        return true;
    }
    let mut spaced = Vec::with_capacity(11 + expected.len());
    spaced.extend_from_slice(b"\"type\": \"");
    spaced.extend_from_slice(expected);
    spaced.push(b'"');
    contains_subslice(slice, &spaced)
}

fn parse_step_index_from_slice(slice: &[u8]) -> Option<i64> {
    let key = b"\"step_index\"";
    let start = find_subslice(slice, key)? + key.len();
    let mut rest = &slice[start..];
    while let Some((&b, tail)) = rest.split_first() {
        if b.is_ascii_whitespace() || b == b':' {
            rest = tail;
        } else {
            break;
        }
    }
    let mut end = 0usize;
    if rest.first() == Some(&b'-') {
        end = 1;
    }
    while end < rest.len() && rest[end].is_ascii_digit() {
        end += 1;
    }
    if end == 0 || (end == 1 && rest[0] == b'-') {
        return None;
    }
    std::str::from_utf8(&rest[..end]).ok()?.parse::<i64>().ok()
}

/// Iterate complete lines from EOF backward toward BOF without loading the whole file.
fn for_each_line_reverse<F>(
    file: &mut File,
    chunk_size: usize,
    max_scan_bytes: usize,
    max_line_bytes: usize,
    mut on_line: F,
) -> io::Result<()>
where
    F: FnMut(ScannedLine<'_>) -> ControlFlow<()>,
{
    let file_len = file.metadata()?.len();
    if file_len == 0 || max_scan_bytes == 0 {
        return Ok(());
    }

    let mut pos = file_len;
    let mut scanned = 0usize;
    let mut tail_carry: Vec<u8> = Vec::new();
    let mut skip_oversized = false;
    let mut oversized_head: Vec<u8> = Vec::new();
    let mut oversized_tail: Vec<u8> = Vec::new();
    let mut chunk_buf: Vec<u8> = Vec::new();
    let mut scratch_line: Vec<u8> = Vec::new();

    while pos > 0 && scanned < max_scan_bytes {
        let remaining_budget = max_scan_bytes - scanned;
        let to_read = usize::try_from(pos)
            .unwrap_or(usize::MAX)
            .min(chunk_size)
            .min(remaining_budget);
        if to_read == 0 {
            break;
        }
        pos -= to_read as u64;
        scanned += to_read;

        file.seek(SeekFrom::Start(pos))?;
        chunk_buf.resize(to_read, 0);
        file.read_exact(&mut chunk_buf)?;

        let mut parts = chunk_buf.rsplit(|&b| b == b'\n');
        let Some(rightmost) = parts.next() else {
            continue;
        };

        let Some(next_part) = parts.next() else {
            // No newline in this entire chunk.
            if skip_oversized {
                prepend_capped_head(&mut oversized_head, rightmost);
            } else if rightmost.len().saturating_add(tail_carry.len()) > max_line_bytes {
                skip_oversized = true;
                capture_oversized_tail(&mut oversized_tail, rightmost, &tail_carry);
                oversized_head.clear();
                prepend_capped_head(&mut oversized_head, &tail_carry);
                prepend_capped_head(&mut oversized_head, rightmost);
                tail_carry.clear();
            } else {
                prepend_bytes(&mut tail_carry, rightmost);
            }
            continue;
        };

        // At least one '\n' existed in `chunk_buf`: `rightmost + tail_carry` completes a line.
        if skip_oversized {
            prepend_capped_head(&mut oversized_head, rightmost);
            let flow = on_line(ScannedLine::Oversized {
                head: strip_cr(&oversized_head),
                tail: strip_cr(&oversized_tail),
            });
            skip_oversized = false;
            oversized_head.clear();
            oversized_tail.clear();
            tail_carry.clear();
            if flow.is_break() {
                return Ok(());
            }
        } else if tail_carry.is_empty() {
            let line = strip_cr(rightmost);
            if line.len() > max_line_bytes {
                let flow = emit_single_chunk_oversized(line, &mut on_line);
                if flow.is_break() {
                    return Ok(());
                }
            } else if !line.is_empty() && on_line(ScannedLine::Full(line)).is_break() {
                return Ok(());
            }
        } else if rightmost.len().saturating_add(tail_carry.len()) <= max_line_bytes {
            scratch_line.clear();
            scratch_line.reserve(rightmost.len() + tail_carry.len());
            scratch_line.extend_from_slice(rightmost);
            scratch_line.extend_from_slice(&tail_carry);
            tail_carry.clear();
            let line = strip_cr(&scratch_line);
            if !line.is_empty() && on_line(ScannedLine::Full(line)).is_break() {
                return Ok(());
            }
        } else {
            capture_oversized_tail(&mut oversized_tail, rightmost, &tail_carry);
            oversized_head.clear();
            prepend_capped_head(&mut oversized_head, &tail_carry);
            prepend_capped_head(&mut oversized_head, rightmost);
            tail_carry.clear();
            let flow = on_line(ScannedLine::Oversized {
                head: strip_cr(&oversized_head),
                tail: strip_cr(&oversized_tail),
            });
            oversized_head.clear();
            oversized_tail.clear();
            if flow.is_break() {
                return Ok(());
            }
        }

        // Process middle complete lines and save the leftmost segment as the next `tail_carry`.
        let mut current = next_part;
        for earlier in parts {
            let line = strip_cr(current);
            if line.len() > max_line_bytes {
                if emit_single_chunk_oversized(line, &mut on_line).is_break() {
                    return Ok(());
                }
            } else if !line.is_empty() && on_line(ScannedLine::Full(line)).is_break() {
                return Ok(());
            }
            current = earlier;
        }

        // `current` is the leftmost fragment before the first '\n' in `chunk_buf`.
        if current.len() > max_line_bytes {
            skip_oversized = true;
            oversized_tail.clear();
            oversized_tail.extend_from_slice(suffix_bytes(current, OVERSIZED_SNIPPET_BYTES));
            oversized_head.clear();
            oversized_head.extend_from_slice(prefix_bytes(current, OVERSIZED_SNIPPET_BYTES));
            tail_carry.clear();
        } else {
            tail_carry.clear();
            tail_carry.extend_from_slice(current);
        }
    }

    // Reached true BOF (`pos == 0`): emit the very first line (full or oversized).
    if pos == 0 {
        if skip_oversized {
            let _ = on_line(ScannedLine::Oversized {
                head: strip_cr(&oversized_head),
                tail: strip_cr(&oversized_tail),
            });
        } else if !tail_carry.is_empty() {
            let line = strip_cr(&tail_carry);
            if !line.is_empty() {
                let _ = on_line(ScannedLine::Full(line));
            }
        }
    }

    Ok(())
}

fn emit_single_chunk_oversized<F>(line: &[u8], on_line: &mut F) -> ControlFlow<()>
where
    F: FnMut(ScannedLine<'_>) -> ControlFlow<()>,
{
    on_line(ScannedLine::Oversized {
        head: prefix_bytes(line, OVERSIZED_SNIPPET_BYTES),
        tail: suffix_bytes(line, OVERSIZED_SNIPPET_BYTES),
    })
}

fn capture_oversized_tail(dst: &mut Vec<u8>, left: &[u8], right: &[u8]) {
    dst.clear();
    if right.len() >= OVERSIZED_SNIPPET_BYTES {
        dst.extend_from_slice(suffix_bytes(right, OVERSIZED_SNIPPET_BYTES));
    } else {
        let need_left = OVERSIZED_SNIPPET_BYTES - right.len();
        dst.extend_from_slice(suffix_bytes(left, need_left));
        dst.extend_from_slice(right);
    }
}

fn prepend_capped_head(dst: &mut Vec<u8>, prefix: &[u8]) {
    if prefix.is_empty() {
        return;
    }
    if prefix.len() >= OVERSIZED_SNIPPET_BYTES {
        dst.clear();
        dst.extend_from_slice(&prefix[..OVERSIZED_SNIPPET_BYTES]);
        return;
    }
    let keep_old = dst.len().min(OVERSIZED_SNIPPET_BYTES - prefix.len());
    dst.truncate(keep_old);
    prepend_bytes(dst, prefix);
}

fn prefix_bytes(slice: &[u8], n: usize) -> &[u8] {
    &slice[..slice.len().min(n)]
}

fn suffix_bytes(slice: &[u8], n: usize) -> &[u8] {
    &slice[slice.len().saturating_sub(n)..]
}

fn prepend_bytes(dst: &mut Vec<u8>, prefix: &[u8]) {
    if prefix.is_empty() {
        return;
    }
    let old_len = dst.len();
    dst.resize(old_len + prefix.len(), 0);
    dst.copy_within(0..old_len, prefix.len());
    dst[..prefix.len()].copy_from_slice(prefix);
}

fn strip_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn trim_ascii_whitespace(mut s: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = s.split_first() {
        if first.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = s.split_last() {
        if last.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    find_subslice(haystack, needle).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "agy-anti-stall-tr-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn session_id_validation_blocks_traversal() {
        assert!(is_safe_session_id("394eb2c7-b973-4dda-9bf1-adcf8231d2ae"));
        assert!(is_safe_session_id("abc_123.def"));
        assert!(!is_safe_session_id(""));
        assert!(!is_safe_session_id("../etc/passwd"));
        assert!(!is_safe_session_id(".hidden"));
        assert!(!is_safe_session_id("a/b"));
    }

    #[test]
    fn resolves_wrong_app_data_dir_via_chx45_fallback() {
        let home = unique_tmp_dir("chx45");
        let cid = "394eb2c7-b973-4dda-9bf1-adcf8231d2ae";
        let real_logs = home
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(cid)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&real_logs).expect("mkdir");
        let full_file = real_logs.join("transcript_full.jsonl");
        fs::write(&full_file, "{}\n").expect("write");

        let wrong_path = home
            .join(".gemini")
            .join("antigravity")
            .join("brain")
            .join(cid)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");

        let payload = json!({
            "conversationId": cid,
            "transcriptPath": wrong_path.to_string_lossy(),
        });
        let resolved = resolve_transcript_path(payload.as_object().unwrap(), Some(&home), None);
        assert_eq!(resolved, Some(full_file));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn custom_filename_not_hijacked_and_empty_full_falls_back() {
        let dir = unique_tmp_dir("fallback");
        let custom = dir.join("custom.jsonl");
        let full = dir.join("transcript_full.jsonl");
        let regular = dir.join("transcript.jsonl");

        fs::write(&custom, r#"{"step_index":0,"type":"USER_INPUT"}"#).expect("custom");
        fs::write(&full, "").expect("empty full");
        fs::write(
            &regular,
            "{\"step_index\":7,\"type\":\"USER_INPUT\"}\n{\"step_index\":8,\"type\":\"PLANNER_RESPONSE\",\"content\":\"ok\"}\n",
        )
        .expect("regular");

        // Custom filename must NOT pick sibling transcript_full.jsonl
        let p_custom = json!({"transcriptPath": custom.to_string_lossy()});
        assert_eq!(
            resolve_transcript_path(p_custom.as_object().unwrap(), None, None),
            Some(custom)
        );

        // 0-byte transcript_full.jsonl must fall back to populated transcript.jsonl
        let p_reg = json!({"transcriptPath": regular.to_string_lossy()});
        let turn = load_best_current_turn(p_reg.as_object().unwrap(), None, None).expect("turn");
        assert_eq!(turn.last_user_step, Some(7));
        assert_eq!(turn.planner_responses.len(), 1);

        // ParentDir traversal rejected
        let p_trav = json!({"transcriptPath": "/tmp/../etc/passwd"});
        assert_eq!(
            resolve_transcript_path(p_trav.as_object().unwrap(), None, None),
            None
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn backward_scanner_ignores_user_input_inside_generic_output_across_tiny_chunks() {
        let dir = unique_tmp_dir("chunks");
        let tr = dir.join("transcript_full.jsonl");
        let lines = [
            r#"{"step_index":0,"type":"USER_INPUT","content":"turn 1"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"old reply"}"#,
            r#"{"step_index":2,"type":"USER_INPUT","content":"turn 2"}"#,
            r#"{"step_index":3,"type":"PLANNER_RESPONSE","tool_calls":[{"name":"read_file"}]}"#,
            r#"{"step_index":4,"type":"GENERIC","content":"quoted {\"type\":\"USER_INPUT\"} inside tool output"}"#,
            r#"{"step_index":5,"type":"PLANNER_RESPONSE","content":"接下来我先跑测试。"}"#,
        ];
        fs::write(&tr, lines.join("\r\n")).expect("write");

        for chunk_size in [1, 2, 7, 31, 64, 4096] {
            let turn =
                load_current_turn_with_limits(&tr, chunk_size, 1024 * 1024, 65536).expect("scan");
            assert_eq!(turn.last_user_step, Some(2), "chunk_size={chunk_size}");
            assert_eq!(turn.planner_responses.len(), 2, "chunk_size={chunk_size}");
            assert_eq!(
                turn.planner_responses[1].content.as_deref(),
                Some("接下来我先跑测试。"),
                "chunk_size={chunk_size}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn backward_scanner_skips_oversized_generic_and_stops_at_oversized_user_input() {
        let dir = unique_tmp_dir("oversized-user");
        let tr = dir.join("transcript_full.jsonl");
        let big = "x".repeat(4096);
        {
            let mut f = File::create(&tr).expect("create");
            writeln!(
                f,
                r#"{{"step_index":0,"type":"USER_INPUT","content":"old"}}"#
            )
            .unwrap();
            writeln!(
                f,
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","tool_calls":[{{"name":"update_steps","args":{{"steps":[{{"status":"in_progress","title":"stale"}}]}}}}]}}"#
            )
            .unwrap();
            writeln!(
                f,
                r#"{{"step_index":10,"type":"USER_INPUT","content":"{big}"}}"#
            )
            .unwrap();
            writeln!(
                f,
                r#"{{"step_index":11,"type":"GENERIC","content":"{big} {{\"type\":\"USER_INPUT\"}}"}}"#
            )
            .unwrap();
            writeln!(
                f,
                r#"{{"step_index":12,"type":"PLANNER_RESPONSE","content":"已完成。"}}"#
            )
            .unwrap();
        }

        for chunk_size in [16, 256, 4096, 16384] {
            let turn = load_current_turn_with_limits(&tr, chunk_size, 65536, 1024).expect("scan");
            assert_eq!(turn.last_user_step, Some(10), "chunk_size={chunk_size}");
            assert_eq!(turn.planner_responses.len(), 1, "chunk_size={chunk_size}");
            assert_eq!(
                turn.planner_responses[0].content.as_deref(),
                Some("已完成。"),
                "chunk_size={chunk_size}"
            );
        }

        // Also test oversized final line when chunk_size > max_line_bytes (F15a)
        let tr2 = dir.join("oversized_last.jsonl");
        let big_reply = "a".repeat(200);
        fs::write(
            &tr2,
            format!(
                "{{\"step_index\":0,\"type\":\"USER_INPUT\",\"content\":\"hi\"}}\n{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"content\":\"{big_reply}\"}}"
            ),
        )
        .expect("write tr2");
        let turn2 = load_current_turn_with_limits(&tr2, 4096, 65536, 64).expect("scan tr2");
        assert_eq!(turn2.last_user_step, Some(0));
        assert!(turn2.planner_responses.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
