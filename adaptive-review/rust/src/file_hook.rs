//! Directory-mount handoff inbox validation, exclusive `turn_dir` creation/cleanup, strict
//! handoff report parsing, and lock-free file-hook harvesting.

use std::fs::{self, DirBuilder};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::config::validate_slug;
use crate::file_hook_kqueue::read_regular_file_bounded;
use crate::orca_exec::{WebDriverError, WebSessionState};
use crate::orca_snapshot::{REVIEW_JSON_END, REVIEW_JSON_START};

pub use crate::file_hook_wait::{
    FileHookWaitContext, FileHookWaitUiProbe, WaitTimingPolicy, wait_for_file_hook_report,
    wait_for_file_hook_report_with_tri_wakeup,
};
pub use crate::mount_prompt::REVIEW_EOF_MARKER;

pub const DEFAULT_HANDOFF_REPORT_MAX_BYTES: usize = 8 * 1024 * 1024;

static TURN_NONCE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Return `true` only when `name` is a single safe directory/file segment (`^[A-Za-z0-9._-]+$`).
pub fn is_safe_single_segment_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 160
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn inbox_err(msg: impl Into<String>) -> WebDriverError {
    WebDriverError::new("WEB_HANDOFF_INBOX_INVALID", msg).with_session(
        WebSessionState::NotStarted,
        None,
        None,
    )
}

fn mount_err(msg: impl Into<String>) -> WebDriverError {
    WebDriverError::new("WEB_MOUNT_ROOT_MISMATCH", msg).with_session(
        WebSessionState::NotStarted,
        None,
        None,
    )
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

/// Zero-side-effect pre-create validation and 0o700 directory preparation for `(mount_root, inbox_dir)`.
///
/// Rejects symlinks, `..` traversal, `mount_root` not strictly containing `repo_canon`, or any
/// overlap between `inbox_dir` and `repo_canon` BEFORE creating any directory or altering permissions.
pub fn validate_and_prepare_inbox_dir(
    repo_canon: &Path,
    mount_root: &Path,
    inbox_dir: &Path,
) -> Result<(PathBuf, PathBuf), WebDriverError> {
    if mount_root.as_os_str().is_empty() {
        return Err(mount_err("mount_root must not be empty"));
    }
    let mount_sym = fs::symlink_metadata(mount_root).map_err(|e| {
        mount_err(format!(
            "mount_root '{}' does not exist or cannot be inspected: {e}",
            mount_root.display()
        ))
    })?;
    if mount_sym.file_type().is_symlink() || !mount_sym.is_dir() {
        return Err(mount_err(format!(
            "mount_root '{}' must be an existing non-symlink directory",
            mount_root.display()
        )));
    }
    let mount_root_canon = fs::canonicalize(mount_root).map_err(|e| {
        mount_err(format!(
            "failed to canonicalize mount_root '{}': {e}",
            mount_root.display()
        ))
    })?;
    if !repo_canon.starts_with(&mount_root_canon) || repo_canon == mount_root_canon {
        return Err(mount_err(format!(
            "repository '{}' must be strictly inside mount_root '{}'",
            repo_canon.display(),
            mount_root_canon.display()
        )));
    }

    if inbox_dir.as_os_str().is_empty() {
        return Err(inbox_err("handoff_inbox_dir must not be empty"));
    }

    // Lexical pre-check: reject any `..` component before touching the filesystem.
    for comp in inbox_dir.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(inbox_err(format!(
                "handoff_inbox_dir '{}' must not contain '..'",
                inbox_dir.display()
            )));
        }
    }

    // Resolve the relative segments strictly beneath `mount_root_canon` without failing on OS
    // ancestor symlinks above `mount_root` (such as macOS `/tmp -> /private/tmp`).
    let rel_under_mount: Vec<std::ffi::OsString> = if !inbox_dir.is_absolute() {
        inbox_dir
            .components()
            .filter_map(|c| match c {
                Component::Normal(seg) => Some(seg.to_os_string()),
                _ => None,
            })
            .collect()
    } else {
        let norm_abs: PathBuf = inbox_dir
            .components()
            .filter(|c| !matches!(c, Component::CurDir))
            .collect();
        let mut matched_tail: Option<Vec<std::ffi::OsString>> = None;
        let comps: Vec<Component<'_>> = norm_abs.components().collect();
        let mut prefix = PathBuf::new();
        for (idx, comp) in comps.iter().enumerate() {
            prefix.push(comp.as_os_str());
            if let Ok(sym_meta) = fs::symlink_metadata(&prefix)
                && !sym_meta.file_type().is_symlink()
                && let Ok(p_canon) = fs::canonicalize(&prefix)
                && p_canon == mount_root_canon
            {
                let mut tail = Vec::new();
                for rem in &comps[idx + 1..] {
                    if let Component::Normal(seg) = rem {
                        tail.push(seg.to_os_string());
                    }
                }
                matched_tail = Some(tail);
                break;
            }
        }
        matched_tail.ok_or_else(|| {
            inbox_err(format!(
                "handoff_inbox_dir '{}' must be strictly inside mount_root '{}'",
                inbox_dir.display(),
                mount_root_canon.display()
            ))
        })?
    };

    if rel_under_mount.is_empty() {
        return Err(inbox_err(format!(
            "handoff_inbox_dir '{}' must be a subdirectory strictly inside mount_root '{}'",
            inbox_dir.display(),
            mount_root_canon.display()
        )));
    }

    // Walk every segment beneath `mount_root_canon` to reject symlinks / non-directories BEFORE
    // creating any directory or altering permissions.
    let mut cur = mount_root_canon.clone();
    let mut deepest_existing = mount_root_canon.clone();
    let mut missing_segments: Vec<std::ffi::OsString> = Vec::new();
    let mut hit_missing = false;

    for seg in &rel_under_mount {
        if hit_missing {
            missing_segments.push(seg.clone());
            continue;
        }
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(inbox_err(format!(
                        "refusing symlink component '{}' along handoff_inbox_dir '{}'",
                        cur.display(),
                        inbox_dir.display()
                    )));
                }
                if !meta.is_dir() {
                    return Err(inbox_err(format!(
                        "non-directory component '{}' along handoff_inbox_dir '{}'",
                        cur.display(),
                        inbox_dir.display()
                    )));
                }
                deepest_existing = cur.clone();
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                hit_missing = true;
                missing_segments.push(seg.clone());
            }
            Err(e) => {
                return Err(inbox_err(format!(
                    "failed inspecting component '{}': {e}",
                    cur.display()
                )));
            }
        }
    }

    let deepest_canon = fs::canonicalize(&deepest_existing).map_err(|e| {
        inbox_err(format!(
            "failed canonicalizing ancestor '{}': {e}",
            deepest_existing.display()
        ))
    })?;

    if deepest_canon.starts_with(repo_canon) {
        return Err(inbox_err(format!(
            "handoff_inbox_dir ancestor '{}' falls inside repository '{}'",
            deepest_canon.display(),
            repo_canon.display()
        )));
    }

    let mut projected = deepest_canon.clone();
    for seg in &missing_segments {
        projected.push(seg);
    }
    if !projected.starts_with(&mount_root_canon) || projected == mount_root_canon {
        return Err(inbox_err(format!(
            "handoff_inbox_dir '{}' must be strictly inside mount_root '{}'",
            projected.display(),
            mount_root_canon.display()
        )));
    }
    if paths_overlap(&projected, repo_canon) {
        return Err(inbox_err(format!(
            "handoff_inbox_dir '{}' must not overlap repository '{}'",
            projected.display(),
            repo_canon.display()
        )));
    }

    // All pre-create checks passed -> create missing segments one-by-one with mode 0o700.
    let mut build_cur = deepest_canon;
    for seg in &missing_segments {
        build_cur.push(seg);
        let mut builder = DirBuilder::new();
        builder.recursive(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&build_cur) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(inbox_err(format!(
                    "failed creating handoff inbox segment '{}': {e}",
                    build_cur.display()
                )));
            }
        }
        let meta = fs::symlink_metadata(&build_cur).map_err(|e| {
            inbox_err(format!(
                "failed verifying created segment '{}': {e}",
                build_cur.display()
            ))
        })?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(inbox_err(format!(
                "created segment '{}' is unexpectedly a symlink or non-directory",
                build_cur.display()
            )));
        }
    }

    let inbox_canon = fs::canonicalize(&build_cur).map_err(|e| {
        inbox_err(format!(
            "failed canonicalizing prepared handoff_inbox_dir '{}': {e}",
            build_cur.display()
        ))
    })?;
    if !inbox_canon.starts_with(&mount_root_canon)
        || inbox_canon == mount_root_canon
        || paths_overlap(&inbox_canon, repo_canon)
    {
        return Err(inbox_err(format!(
            "canonical handoff_inbox_dir '{}' violates mount_root/repo isolation boundary",
            inbox_canon.display()
        )));
    }

    Ok((mount_root_canon, inbox_canon))
}

/// Generate a unique per-turn nonce token (`<pid>-<nanos>-<seq>` hex).
pub fn generate_turn_nonce_hex() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = TURN_NONCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("{pid:x}{nanos:012x}{seq:04x}")
}

/// Atomically create a fresh exclusive `<inbox_canon>/<project>-<task>-<ROUND>-<nonce>` directory
/// with mode `0o700` (never overwriting or deleting existing directories).
pub fn create_exclusive_turn_dir(
    inbox_canon: &Path,
    project: &str,
    task: &str,
    round: &str,
) -> Result<(String, PathBuf), WebDriverError> {
    validate_slug("project", project).map_err(inbox_err)?;
    validate_slug("task", task).map_err(inbox_err)?;
    validate_slug("round", round).map_err(inbox_err)?;

    let round_up = round.trim().to_ascii_uppercase();
    for _ in 0..8 {
        let nonce = generate_turn_nonce_hex();
        let name = format!("{project}-{task}-{round_up}-{nonce}");
        if !is_safe_single_segment_name(&name) {
            return Err(inbox_err(format!("unsafe turn_dir name '{name}'")));
        }
        let path = inbox_canon.join(&name);
        let mut builder = DirBuilder::new();
        builder.recursive(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&path) {
            Ok(()) => return Ok((name, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(inbox_err(format!(
                    "failed creating exclusive turn_dir '{}': {e}",
                    path.display()
                )));
            }
        }
    }
    Err(inbox_err(
        "failed allocating unique exclusive turn_dir after 8 attempts",
    ))
}

/// Safely resolve a persisted single-segment `turn_dir_name` inside `inbox_canon`, rejecting
/// path traversal and symlinks.
pub fn resolve_validated_turn_dir(
    inbox_canon: &Path,
    turn_dir_name: &str,
) -> Result<PathBuf, WebDriverError> {
    if !is_safe_single_segment_name(turn_dir_name) {
        return Err(inbox_err(format!(
            "invalid persisted turn_dir name '{turn_dir_name}'"
        )));
    }
    let path = inbox_canon.join(turn_dir_name);
    if let Ok(meta) = fs::symlink_metadata(&path)
        && meta.file_type().is_symlink()
    {
        return Err(inbox_err(format!(
            "refusing symlinked turn_dir '{}'",
            path.display()
        )));
    }
    Ok(path)
}

/// Idempotently remove a validated `turn_dir` inside `inbox_canon` (never follows symlinks).
pub fn cleanup_turn_dir_idempotent(inbox_canon: &Path, turn_dir_name: &str) {
    let Ok(path) = resolve_validated_turn_dir(inbox_canon, turn_dir_name) else {
        return;
    };
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    let _ = fs::remove_dir_all(&path);
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParsedHandoffReport {
    Complete {
        raw_text: String,
        parsed_json: Value,
        decision: String,
    },
    Incomplete,
    WrongToken {
        found: String,
    },
    InvalidReport {
        reason: String,
    },
}

fn is_valid_review_decision(dec: &str) -> bool {
    matches!(
        dec,
        "PASS" | "PASS_WITH_PLAUSIBLE" | "REQUEST_CHANGES" | "ESCALATE_NEEDS_HUMAN" | "BLOCK"
    )
}

/// Strictly parse a file-hook review report:
/// - First non-empty line MUST equal `<!-- <expected_turn_token> -->` (when `<!-- REVIEW_EOF -->`
///   has not appeared yet and the first non-empty line has not ended with `\n`, returns `Incomplete`
///   to tolerate streaming partial writes).
/// - Last non-empty line MUST equal `<!-- REVIEW_EOF -->` (mid-body occurrences do not trigger early
///   completion).
/// - Exactly one standalone `<<<REVIEW_JSON_START>>>` line followed by one standalone
///   `<<<REVIEW_JSON_END>>>` line containing a strict `serde_json` JSON object with a valid
///   `"decision"` field.
pub fn parse_strict_handoff_report(raw: &str, expected_turn_token: &str) -> ParsedHandoffReport {
    let want_first = format!("<!-- {expected_turn_token} -->");

    // Preserve line boundaries including whether each line is terminated by `\n`.
    let mut non_empty_lines: Vec<(&str, bool)> = Vec::new();
    for segment in raw.split_inclusive('\n') {
        let has_nl = segment.ends_with('\n');
        let trimmed = segment.trim();
        if !trimmed.is_empty() {
            non_empty_lines.push((trimmed, has_nl));
        }
    }

    let Some(&(first_line, first_has_nl)) = non_empty_lines.first() else {
        return ParsedHandoffReport::Incomplete;
    };
    let Some(&(last_line, _)) = non_empty_lines.last() else {
        return ParsedHandoffReport::Incomplete;
    };

    let has_eof = last_line == REVIEW_EOF_MARKER;
    if !has_eof {
        if !first_has_nl {
            return ParsedHandoffReport::Incomplete;
        }
        if first_line != want_first {
            return ParsedHandoffReport::WrongToken {
                found: first_line.to_string(),
            };
        }
        return ParsedHandoffReport::Incomplete;
    }

    if first_line != want_first {
        return ParsedHandoffReport::WrongToken {
            found: first_line.to_string(),
        };
    }

    if non_empty_lines.len() < 2 {
        return ParsedHandoffReport::InvalidReport {
            reason: "report contains no body between token header and REVIEW_EOF".to_string(),
        };
    }

    // Scan standalone marker lines strictly between the first non-empty line and the final EOF line.
    let raw_lines: Vec<&str> = raw.lines().collect();
    let first_raw_idx = raw_lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .unwrap_or(0);
    let last_raw_idx = raw_lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .unwrap_or(raw_lines.len().saturating_sub(1));
    if last_raw_idx <= first_raw_idx {
        return ParsedHandoffReport::InvalidReport {
            reason: "missing body lines between turn token and REVIEW_EOF".to_string(),
        };
    }

    let body_lines = &raw_lines[first_raw_idx + 1..last_raw_idx];
    let start_indices: Vec<usize> = body_lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| (l.trim() == REVIEW_JSON_START).then_some(i))
        .collect();
    let end_indices: Vec<usize> = body_lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| (l.trim() == REVIEW_JSON_END).then_some(i))
        .collect();

    if start_indices.len() != 1 || end_indices.len() != 1 {
        return ParsedHandoffReport::InvalidReport {
            reason: format!(
                "expected exactly one standalone REVIEW_JSON_START and REVIEW_JSON_END line (found start={}, end={})",
                start_indices.len(),
                end_indices.len()
            ),
        };
    }
    let s_idx = start_indices[0];
    let e_idx = end_indices[0];
    if s_idx >= e_idx {
        return ParsedHandoffReport::InvalidReport {
            reason: "REVIEW_JSON_START must precede REVIEW_JSON_END".to_string(),
        };
    }

    let mut inner_lines: Vec<&str> = body_lines[s_idx + 1..e_idx].to_vec();
    while inner_lines.first().is_some_and(|l| l.trim().is_empty()) {
        inner_lines.remove(0);
    }
    while inner_lines.last().is_some_and(|l| l.trim().is_empty()) {
        inner_lines.pop();
    }
    if let Some(first_inner) = inner_lines.first() {
        let t = first_inner.trim();
        if t.starts_with("```") {
            inner_lines.remove(0);
            if inner_lines.last().is_some_and(|l| l.trim() == "```") {
                inner_lines.pop();
            }
        }
    }

    let json_text = inner_lines.join("\n");
    let parsed_json: Value = match serde_json::from_str(json_text.trim()) {
        Ok(v) => v,
        Err(e) => {
            return ParsedHandoffReport::InvalidReport {
                reason: format!("invalid strict review JSON block: {e}"),
            };
        }
    };

    let Some(obj) = parsed_json.as_object() else {
        return ParsedHandoffReport::InvalidReport {
            reason: "review JSON block must be a JSON object".to_string(),
        };
    };
    let Some(decision) = obj
        .get("decision")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|d| is_valid_review_decision(d))
        .map(ToOwned::to_owned)
    else {
        return ParsedHandoffReport::InvalidReport {
            reason: "review JSON object missing valid 'decision' field".to_string(),
        };
    };

    ParsedHandoffReport::Complete {
        raw_text: raw.to_string(),
        parsed_json,
        decision,
    }
}

/// Inspect `<turn_dir>/report.md` with `O_NOFOLLOW | O_NONBLOCK` regular-file bounded read and run
/// strict handoff report validation. Returns `Ok(None)` when `report.md` does not exist yet.
pub fn try_harvest_verified_handoff_file(
    turn_dir: &Path,
    expected_turn_token: &str,
    max_bytes: usize,
) -> Result<Option<ParsedHandoffReport>, String> {
    let report_path = turn_dir.join("report.md");
    let Some(bytes) = read_regular_file_bounded(&report_path, max_bytes)? else {
        return Ok(None);
    };
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(e) => {
            return Ok(Some(ParsedHandoffReport::InvalidReport {
                reason: format!("report.md is not valid UTF-8: {e}"),
            }));
        }
    };
    Ok(Some(parse_strict_handoff_report(
        &text,
        expected_turn_token,
    )))
}

/// Inspect `<turn_dir>/report.md.tmp` or partial `<turn_dir>/report.md` byte length without
/// following symlinks (used for monotonic stall tracking).
pub fn handoff_partial_progress_bytes(turn_dir: &Path) -> Option<u64> {
    let mut total: Option<u64> = None;
    for name in ["report.md.tmp", "report.md"] {
        let p = turn_dir.join(name);
        if let Ok(meta) = fs::symlink_metadata(&p)
            && !meta.file_type().is_symlink()
            && meta.is_file()
        {
            total = Some(total.unwrap_or(0).saturating_add(meta.len()));
        }
    }
    total
}
