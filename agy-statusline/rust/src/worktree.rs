//! Zero-subprocess Git branch & linked worktree detection (Layer 1 session state + Layer 2 transcript tail probe).

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Map, Value, json};

use crate::config::{as_finite_f64, truthy_json};
use crate::fs_util::{atomic_write_private, default_data_dir, expand_tilde};
use crate::text::sanitize_single_line;

const TRANSCRIPT_TAIL_SCAN_BYTES: u64 = 65_536;

const FILE_TOOL_NAMES: &[&str] = &[
    "write_file",
    "edit_file",
    "write_to_file",
    "replace_file_content",
    "multi_replace_file_content",
    "read_file",
    "view_file",
];

const FILE_TOOL_PATH_KEYS: &[&str] = &["Path", "TargetFile", "path", "file_path", "target_file"];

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
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn extract_str(val: Option<&Value>, keys: &[&str]) -> String {
    match val {
        Some(Value::String(s)) => sanitize_single_line(s, true),
        Some(Value::Object(map)) => {
            for k in keys {
                if let Some(Value::String(inner)) = map.get(*k) {
                    let cleaned = sanitize_single_line(inner, true);
                    if !cleaned.is_empty() {
                        return cleaned;
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

/// Read branch name or 7-char detached commit SHA from `<git_dir>/HEAD`.
pub fn read_git_head(git_dir: &Path) -> String {
    let Ok(head) = fs::read_to_string(git_dir.join("HEAD")) else {
        return String::new();
    };
    let first_line = head.lines().next().map(str::trim).unwrap_or("");
    if first_line.is_empty() {
        return String::new();
    }
    if let Some(rest) = first_line.strip_prefix("ref:") {
        let ref_str = rest.trim();
        let raw = ref_str.strip_prefix("refs/heads/").unwrap_or(ref_str);
        return sanitize_single_line(raw, true);
    }
    let clean_sha = sanitize_single_line(first_line, true);
    if clean_sha.chars().count() >= 7 {
        clean_sha.chars().take(7).collect()
    } else {
        clean_sha
    }
}

pub fn same_git_path(a: Option<&Path>, b: Option<&Path>) -> bool {
    let (Some(pa), Some(pb)) = (a, b) else {
        return false;
    };
    if let (Ok(ma), Ok(mb)) = (fs::metadata(pa), fs::metadata(pb))
        && ma.dev() == mb.dev()
        && ma.ino() == mb.ino()
    {
        return true;
    }
    let sa = pa.to_string_lossy();
    let sb = pb.to_string_lossy();
    if cfg!(target_os = "macos") {
        sa.eq_ignore_ascii_case(&sb)
    } else {
        sa == sb
    }
}

#[derive(Debug, Clone)]
pub struct GitPathInfo {
    pub branch: String,
    pub wt_name: String,
    pub common_dir: Option<PathBuf>,
    pub is_linked: bool,
    pub worktree_root: Option<PathBuf>,
}

/// Walk ancestors of `path` to inspect `.git` without spawning `git`.
pub fn inspect_git_path(path: &Path) -> Option<GitPathInfo> {
    let raw_str = path.to_string_lossy();
    if raw_str.is_empty() || raw_str.contains('\0') {
        return None;
    }
    let expanded = expand_tilde(&raw_str);
    let start = fs::canonicalize(&expanded).unwrap_or(expanded);

    let mut candidates: Vec<&Path> = Vec::new();
    if start.exists() && !start.is_file() {
        candidates.push(&start);
    }
    let mut cur = start.parent();
    while let Some(p) = cur {
        candidates.push(p);
        cur = p.parent();
    }

    for parent in candidates {
        let dot_git = parent.join(".git");
        let Ok(st) = fs::symlink_metadata(&dot_git) else {
            continue;
        };

        if st.file_type().is_dir() {
            let common = fs::canonicalize(&dot_git).unwrap_or(dot_git);
            let root = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            let branch = read_git_head(&common);
            return Some(GitPathInfo {
                branch,
                wt_name: String::new(),
                common_dir: Some(common),
                is_linked: false,
                worktree_root: Some(root),
            });
        }

        if st.file_type().is_file() {
            let Ok(content) = fs::read_to_string(&dot_git) else {
                return Some(GitPathInfo {
                    branch: String::new(),
                    wt_name: String::new(),
                    common_dir: None,
                    is_linked: false,
                    worktree_root: Some(parent.to_path_buf()),
                });
            };
            let mut gitdir_raw = "";
            for line in content.trim().lines() {
                if line
                    .as_bytes()
                    .get(..7)
                    .is_some_and(|p| p.eq_ignore_ascii_case(b"gitdir:"))
                {
                    gitdir_raw = line[7..].trim();
                    break;
                }
            }
            if gitdir_raw.is_empty() || gitdir_raw.contains('\0') {
                return Some(GitPathInfo {
                    branch: String::new(),
                    wt_name: String::new(),
                    common_dir: None,
                    is_linked: false,
                    worktree_root: Some(parent.to_path_buf()),
                });
            }
            let gd = expand_tilde(gitdir_raw);
            let joined = if gd.is_absolute() {
                gd
            } else {
                parent.join(gd)
            };
            let gitdir_path = fs::canonicalize(&joined).unwrap_or(joined);

            let parts: Vec<&str> = gitdir_path
                .iter()
                .map(|c| c.to_str().unwrap_or(""))
                .collect();

            let mut common_dir = gitdir_path.clone();
            if let Ok(cd_raw) = fs::read_to_string(gitdir_path.join("commondir")) {
                let cd_trim = cd_raw.trim();
                if !cd_trim.is_empty() && !cd_trim.contains('\0') {
                    let cd_path = expand_tilde(cd_trim);
                    let cd_joined = if cd_path.is_absolute() {
                        cd_path
                    } else {
                        gitdir_path.join(cd_path)
                    };
                    common_dir = fs::canonicalize(&cd_joined).unwrap_or(cd_joined);
                }
            } else if parts.len() >= 3
                && parts[parts.len() - 2] == "worktrees"
                && parts[parts.len() - 3] == ".git"
                && let Some(gp) = gitdir_path.parent().and_then(Path::parent)
            {
                common_dir = fs::canonicalize(gp).unwrap_or_else(|_| gp.to_path_buf());
            }

            let branch = read_git_head(&gitdir_path);
            let root = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            if parts.len() >= 2 && parts[parts.len() - 2] == "worktrees" {
                let wt_name = sanitize_single_line(parts[parts.len() - 1], true);
                return Some(GitPathInfo {
                    branch,
                    wt_name,
                    common_dir: Some(common_dir),
                    is_linked: true,
                    worktree_root: Some(root),
                });
            }
            return Some(GitPathInfo {
                branch,
                wt_name: String::new(),
                common_dir: Some(common_dir),
                is_linked: false,
                worktree_root: Some(root),
            });
        }
    }

    None
}

fn format_linked_label(branch: &str, wt_name: &str, label_mode: &str) -> String {
    if label_mode == "name" {
        sanitize_single_line(if !wt_name.is_empty() { wt_name } else { branch }, true)
    } else {
        sanitize_single_line(if !branch.is_empty() { branch } else { wt_name }, true)
    }
}

fn mtime_secs_f64(meta: &fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64())
}

fn select_preferred_transcript(logs_dir: &Path, fallback: Option<&Path>) -> PathBuf {
    let compact = logs_dir.join("transcript.jsonl");
    let full = logs_dir.join("transcript_full.jsonl");
    let st_c = fs::metadata(&compact).ok();
    let st_f = fs::metadata(&full).ok();

    if let Some(ref sc) = st_c
        && sc.len() > 0
    {
        match st_f {
            None => return compact,
            Some(ref sf) if mtime_secs_f64(sc) >= mtime_secs_f64(sf) - 5.0 => return compact,
            _ => {}
        }
    }
    if let Some(ref sf) = st_f
        && sf.len() > 0
    {
        return full;
    }
    if let Some(fb) = fallback {
        return fb.to_path_buf();
    }
    compact
}

fn extract_session_paths(
    data: &Map<String, Value>,
    data_dir: Option<&Path>,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let mut scratch_dir: Option<PathBuf> = None;
    let mut transcript_path: Option<PathBuf> = None;

    for k in ["artifactDirectoryPath", "artifact_directory_path"] {
        if let Some(Value::String(raw_art)) = data.get(k) {
            let trimmed = raw_art.trim();
            if !trimmed.is_empty() && !trimmed.contains('\0') {
                let art_p = expand_tilde(trimmed);
                if art_p.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new("brain")) {
                    scratch_dir = Some(art_p.join("scratch"));
                    transcript_path = Some(select_preferred_transcript(
                        &art_p.join(".system_generated").join("logs"),
                        None,
                    ));
                    break;
                }
                if art_p.file_name() == Some(std::ffi::OsStr::new("artifacts"))
                    && art_p
                        .parent()
                        .and_then(Path::parent)
                        .and_then(Path::file_name)
                        == Some(std::ffi::OsStr::new("brain"))
                    && let Some(conv_dir) = art_p.parent()
                {
                    scratch_dir = Some(conv_dir.join("scratch"));
                    transcript_path = Some(select_preferred_transcript(
                        &conv_dir.join(".system_generated").join("logs"),
                        None,
                    ));
                    break;
                }
            }
        }
    }

    let raw_tp = data
        .get("transcript_path")
        .or_else(|| data.get("transcriptPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('\0'));
    if let Some(tp_str) = raw_tp {
        let mut tp = expand_tilde(tp_str);
        if matches!(
            tp.file_name().and_then(|n| n.to_str()),
            Some("transcript_full.jsonl" | "transcript.jsonl")
        ) && let Some(parent) = tp.parent()
        {
            tp = select_preferred_transcript(parent, Some(&tp));
        }
        if scratch_dir.is_none()
            && tp.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new("logs"))
            && tp.parent().and_then(Path::parent).and_then(Path::file_name)
                == Some(std::ffi::OsStr::new(".system_generated"))
            && let Some(conv_dir) = tp.parent().and_then(Path::parent).and_then(Path::parent)
        {
            scratch_dir = Some(conv_dir.join("scratch"));
        }
        transcript_path = Some(tp);
    }

    let mut cid = "";
    for k in ["session_id", "conversation_id", "conversationId"] {
        if let Some(Value::String(v)) = data.get(k) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                cid = trimmed;
                break;
            }
        }
    }
    if !cid.is_empty() && is_safe_session_id(cid) {
        let d = data_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(default_data_dir);
        let brain_conv = d.join("brain").join(cid);
        if scratch_dir.is_none() {
            scratch_dir = Some(brain_conv.join("scratch"));
        }
        if transcript_path.is_none() {
            transcript_path = Some(select_preferred_transcript(
                &brain_conv.join(".system_generated").join("logs"),
                None,
            ));
        }
    }

    (scratch_dir, transcript_path)
}

fn resolve_exit_watermark(parsed: &Map<String, Value>, transcript_path: Option<&Path>) -> u64 {
    let tp_name = transcript_path
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if let Some(offsets_map) = parsed
        .get("exit_transcript_offsets")
        .and_then(Value::as_object)
        && !offsets_map.is_empty()
    {
        if !tp_name.is_empty()
            && let Some(val) = as_finite_f64(offsets_map.get(tp_name))
            && val >= 0.0
        {
            return val as u64;
        }
        return 0;
    }
    if let Some(raw_offset) = as_finite_f64(parsed.get("exit_transcript_offset"))
        && raw_offset >= 0.0
    {
        return raw_offset as u64;
    }
    0
}

fn load_session_worktree(
    scratch_dir: Option<&Path>,
    main_common: &Path,
    label_mode: &str,
    transcript_path: Option<&Path>,
) -> (Option<String>, u64) {
    let Some(sdir) = scratch_dir else {
        return (None, 0);
    };
    let state_path = sdir.join("worktree.json");
    let Ok(raw) = fs::read_to_string(&state_path) else {
        return (None, 0);
    };
    let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(&raw) else {
        return (None, 0);
    };

    let state = parsed
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if state != "active" {
        if let Some(Value::String(raw_cd)) = parsed.get("common_dir") {
            let trimmed = raw_cd.trim();
            if !trimmed.is_empty() && !trimmed.contains('\0') {
                let p = expand_tilde(trimmed);
                let st_common = fs::canonicalize(&p).unwrap_or(p);
                if !same_git_path(Some(&st_common), Some(main_common)) {
                    return (None, 0);
                }
            }
        }
        return (None, resolve_exit_watermark(&parsed, transcript_path));
    }

    let Some(Value::String(wt_raw)) = parsed.get("worktree_path") else {
        return (None, 0);
    };
    let wt_trim = wt_raw.trim();
    if wt_trim.is_empty() || wt_trim.contains('\0') {
        return (None, 0);
    }
    let wt_path = expand_tilde(wt_trim);
    if !wt_path.is_dir() {
        return (None, 0);
    }

    let Some(info) = inspect_git_path(&wt_path) else {
        return (None, 0);
    };
    if !info.is_linked || !same_git_path(info.common_dir.as_deref(), Some(main_common)) {
        return (None, 0);
    }

    let fallback_branch = parsed
        .get("branch")
        .and_then(Value::as_str)
        .map(|s| sanitize_single_line(s, true))
        .unwrap_or_default();
    let fallback_wt = parsed
        .get("worktree_name")
        .and_then(Value::as_str)
        .map(|s| sanitize_single_line(s, true))
        .unwrap_or_default();
    let branch = if !info.branch.is_empty() {
        info.branch
    } else {
        fallback_branch
    };
    let wt_name = if !info.wt_name.is_empty() {
        info.wt_name
    } else {
        fallback_wt
    };
    let label = format_linked_label(&branch, &wt_name, label_mode);
    (if label.is_empty() { None } else { Some(label) }, 0)
}

fn unwrap_transcript_arg(val: Option<&Value>) -> String {
    let Some(Value::String(raw)) = val else {
        return String::new();
    };
    let s = raw.trim();
    if s.len() >= 2
        && s.starts_with('"')
        && s.ends_with('"')
        && let Ok(Value::String(decoded)) = serde_json::from_str::<Value>(s)
    {
        return decoded.trim().to_string();
    }
    s.to_string()
}

fn unescape_shell_backslashes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.next()
        {
            out.push(next);
            continue;
        }
        out.push(ch);
    }
    out
}

fn is_unquoted_path_stop(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'\''
                | b'"'
                | b'`'
                | b'\\'
                | b';'
                | b'|'
                | b'<'
                | b'>'
                | b'('
                | b')'
                | b'&'
                | b':'
                | b','
                | b'{'
                | b'}'
                | b'['
                | b']'
        )
}

fn valid_unquoted_path_start(bytes: &[u8], i: usize) -> bool {
    let starts_abs = bytes[i] == b'/' || (bytes[i] == b'~' && bytes.get(i + 1) == Some(&b'/'));
    if !starts_abs {
        return false;
    }
    if i == 0 {
        return true;
    }
    let prev = bytes[i - 1];
    let normal_boundary =
        !(prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'.' | b'-' | b'/'));
    if normal_boundary {
        return true;
    }
    // Also allow `-C/path/to/wt` (short flag immediately attached to path)
    i >= 2 && bytes[i - 2] == b'-' && prev.is_ascii_alphabetic()
}

fn scan_unquoted_paths(text: &str, out: &mut Vec<String>) {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        if valid_unquoted_path_start(bytes, i) {
            let start = i;
            i += if bytes[i] == b'~' { 2 } else { 1 };
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    let next_len = text[i + 1..].chars().next().map_or(1, char::len_utf8);
                    i += 1 + next_len;
                    continue;
                }
                if is_unquoted_path_stop(bytes[i]) {
                    break;
                }
                let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
                i += ch_len;
            }
            let raw_tok = &text[start..i];
            let cand = unescape_shell_backslashes(raw_tok).trim().to_string();
            if cand.len() > 1 {
                out.push(cand);
            }
            continue;
        }
        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }
}

fn scan_command_paths(cmd: &str, out: &mut Vec<String>) {
    let bytes = cmd.as_bytes();
    let n = bytes.len();
    let mut i = 0;

    while i < n {
        // Double-quoted path token: "(/|~/)(?:\\.|[^"\\\r\n])+"
        if bytes[i] == b'"'
            && let Some(first) = bytes.get(i + 1).copied()
            && (first == b'/' || (first == b'~' && bytes.get(i + 2) == Some(&b'/')))
        {
            let start = i + 1;
            let mut pos = start;
            let mut closed = false;
            while pos < n {
                if bytes[pos] == b'\\' && pos + 1 < n {
                    let next_len = cmd[pos + 1..].chars().next().map_or(1, char::len_utf8);
                    pos += 1 + next_len;
                    continue;
                }
                if bytes[pos] == b'"' {
                    closed = true;
                    break;
                }
                if matches!(bytes[pos], b'\r' | b'\n') {
                    break;
                }
                let ch_len = cmd[pos..].chars().next().map_or(1, char::len_utf8);
                pos += ch_len;
            }
            if closed && pos > start {
                let inner = &cmd[start..pos];
                let cand = inner
                    .replace("\\\"", "\"")
                    .replace("\\\\", "\\")
                    .trim_end_matches('\\')
                    .trim()
                    .to_string();
                if cand.len() > 1 {
                    let has_interior =
                        cand.contains(' ') && (cand[1..].contains('/') || cand.contains("~/"));
                    out.push(cand.clone());
                    if has_interior {
                        scan_unquoted_paths(&cand, out);
                    }
                }
                i = pos + 1;
                continue;
            }
        }

        // Single-quoted path token: '(/|~/)[^'\r\n]+'
        if bytes[i] == b'\''
            && let Some(first) = bytes.get(i + 1).copied()
            && (first == b'/' || (first == b'~' && bytes.get(i + 2) == Some(&b'/')))
        {
            let start = i + 1;
            let mut pos = start;
            let mut closed = false;
            while pos < n {
                if bytes[pos] == b'\'' {
                    closed = true;
                    break;
                }
                if matches!(bytes[pos], b'\r' | b'\n') {
                    break;
                }
                let ch_len = cmd[pos..].chars().next().map_or(1, char::len_utf8);
                pos += ch_len;
            }
            if closed && pos > start {
                let cand = cmd[start..pos].trim().to_string();
                if cand.len() > 1 {
                    let has_interior =
                        cand.contains(' ') && (cand[1..].contains('/') || cand.contains("~/"));
                    out.push(cand.clone());
                    if has_interior {
                        scan_unquoted_paths(&cand, out);
                    }
                }
                i = pos + 1;
                continue;
            }
        }

        // Unquoted path token
        if valid_unquoted_path_start(bytes, i) {
            let start = i;
            i += if bytes[i] == b'~' { 2 } else { 1 };
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    let next_len = cmd[i + 1..].chars().next().map_or(1, char::len_utf8);
                    i += 1 + next_len;
                    continue;
                }
                if is_unquoted_path_stop(bytes[i]) {
                    break;
                }
                let ch_len = cmd[i..].chars().next().map_or(1, char::len_utf8);
                i += ch_len;
            }
            let raw_tok = &cmd[start..i];
            let cand = unescape_shell_backslashes(raw_tok).trim().to_string();
            if cand.len() > 1 {
                out.push(cand);
            }
            continue;
        }

        let ch_len = cmd[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }
}

fn extract_candidate_paths_from_tool_call(tc: &Value) -> Vec<String> {
    let Some(obj) = tc.as_object() else {
        return Vec::new();
    };
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let Some(args) = obj.get("args").and_then(Value::as_object) else {
        return Vec::new();
    };

    let mut paths = Vec::new();
    if FILE_TOOL_NAMES.contains(&name.as_str()) {
        for k in FILE_TOOL_PATH_KEYS {
            let p = unwrap_transcript_arg(args.get(*k));
            if !p.is_empty() && !p.contains('\0') && (p.starts_with('/') || p.starts_with("~/")) {
                paths.push(p);
                break;
            }
        }
        return paths;
    }

    if name == "run_command" {
        let raw_cmd = args.get("CommandLine").or_else(|| args.get("command"));
        let cmd = unwrap_transcript_arg(raw_cmd);
        if !cmd.is_empty() && !cmd.contains('\0') {
            if (cmd.starts_with('/') || cmd.starts_with("~/")) && cmd.contains(' ') {
                paths.push(cmd.clone());
            }
            scan_command_paths(&cmd, &mut paths);
        }
    }
    paths
}

fn match_same_repo_linked_worktree(
    cand_raw: &str,
    main_common: &Path,
) -> Option<(String, String, PathBuf)> {
    if cand_raw.is_empty() || cand_raw.contains('\0') {
        return None;
    }
    let cand = expand_tilde(cand_raw);
    if !cand.is_absolute() {
        return None;
    }
    let info = inspect_git_path(&cand)?;
    let wt_root = info.worktree_root?;
    if info.is_linked
        && same_git_path(info.common_dir.as_deref(), Some(main_common))
        && wt_root.is_dir()
    {
        return Some((info.branch, info.wt_name, wt_root));
    }
    None
}

fn probe_worktree_from_transcript(
    scratch_dir: Option<&Path>,
    transcript_path: Option<&Path>,
    main_common: &Path,
    exit_watermark: u64,
    label_mode: &str,
) -> Option<String> {
    let tp = transcript_path?;
    if tp.to_string_lossy().contains('\0') {
        return None;
    }
    let st = fs::metadata(tp).ok()?;
    let size = st.len();
    let inode = st.ino();
    if size <= exit_watermark {
        return None;
    }

    let cache_path = scratch_dir.map(|d| d.join("wt_probe_cache.json"));
    let cached: Option<Map<String, Value>> = cache_path.as_ref().and_then(|cp| {
        fs::read_to_string(cp)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.as_object().cloned())
    });

    let main_common_str = main_common.to_string_lossy().into_owned();
    let cached_offset = cached
        .as_ref()
        .and_then(|c| c.get("offset"))
        .and_then(Value::as_u64);
    let same_stream = cached.as_ref().is_some_and(|c| {
        c.get("inode").and_then(Value::as_u64) == Some(inode)
            && c.get("main_common").and_then(Value::as_str) == Some(main_common_str.as_str())
            && c.get("exit_watermark").and_then(Value::as_u64) == Some(exit_watermark)
            && cached_offset.is_some_and(|off| off <= size)
    });

    if same_stream && cached_offset == Some(size) {
        let cached_wt = cached
            .as_ref()
            .and_then(|c| c.get("worktree_path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if cached_wt.is_empty() {
            return None;
        }
        match match_same_repo_linked_worktree(cached_wt, main_common) {
            None => {
                if let Some(ref cp) = cache_path {
                    let payload = json!({
                        "inode": inode,
                        "offset": size,
                        "main_common": main_common_str,
                        "exit_watermark": exit_watermark,
                        "worktree_path": "",
                    });
                    let _ = atomic_write_private(cp, &payload.to_string());
                }
                return None;
            }
            Some((branch, wt_name, _)) => {
                let lbl = format_linked_label(&branch, &wt_name, label_mode);
                return if lbl.is_empty() { None } else { Some(lbl) };
            }
        }
    }

    let prev_offset = if same_stream {
        cached_offset.unwrap_or(exit_watermark)
    } else {
        exit_watermark
    };
    let tail_floor = size.saturating_sub(TRANSCRIPT_TAIL_SCAN_BYTES);
    let seek_start = exit_watermark.max(prev_offset).max(tail_floor);

    let mut file = File::open(tp).ok()?;
    let mut mid_line = false;
    if seek_start > 0 {
        file.seek(SeekFrom::Start(seek_start - 1)).ok()?;
        let mut prev_b = [0u8; 1];
        if file.read_exact(&mut prev_b).is_ok() {
            mid_line = prev_b[0] != b'\n';
        }
    }
    let read_len = (size - seek_start) as usize;
    let mut raw_chunk = Vec::with_capacity(read_len);
    file.take(read_len as u64)
        .read_to_end(&mut raw_chunk)
        .ok()?;

    // Only advance cached offset through last complete newline so mid-write lines aren't skipped
    let (next_offset, mut chunk): (u64, &[u8]) =
        if let Some(last_nl) = raw_chunk.iter().rposition(|&b| b == b'\n') {
            (seek_start + (last_nl as u64) + 1, &raw_chunk[..last_nl])
        } else {
            let next_off = if size.saturating_sub(prev_offset) <= TRANSCRIPT_TAIL_SCAN_BYTES {
                prev_offset
            } else {
                size
            };
            (next_off, &[])
        };

    if mid_line && !chunk.is_empty() {
        if let Some(first_nl) = chunk.iter().position(|&b| b == b'\n') {
            chunk = &chunk[first_nl + 1..];
        } else {
            chunk = &[];
        }
    }

    let mut detected: Option<(String, String, PathBuf)> = None;
    if !chunk.is_empty() {
        for raw_line in chunk.split(|&b| b == b'\n').rev() {
            let line_trim = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            if !line_trim.windows(10).any(|w| w == b"tool_calls") {
                continue;
            }
            let text = String::from_utf8_lossy(line_trim);
            let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let Some(Value::Array(tool_calls)) = entry.get("tool_calls") else {
                continue;
            };
            for tc in tool_calls.iter().rev() {
                for cand in extract_candidate_paths_from_tool_call(tc).into_iter().rev() {
                    if let Some(matched) = match_same_repo_linked_worktree(&cand, main_common) {
                        detected = Some(matched);
                        break;
                    }
                }
                if detected.is_some() {
                    break;
                }
            }
            if detected.is_some() {
                break;
            }
        }
    }

    if detected.is_none()
        && same_stream
        && let Some(prev_wt) = cached
            .as_ref()
            .and_then(|c| c.get("worktree_path"))
            .and_then(Value::as_str)
        && !prev_wt.is_empty()
    {
        detected = match_same_repo_linked_worktree(prev_wt, main_common);
    }

    if let Some(ref cp) = cache_path {
        let wt_str = detected
            .as_ref()
            .map(|d| d.2.to_string_lossy().into_owned())
            .unwrap_or_default();
        let payload = json!({
            "inode": inode,
            "offset": next_offset,
            "main_common": main_common_str,
            "exit_watermark": exit_watermark,
            "worktree_path": wt_str,
        });
        let _ = atomic_write_private(cp, &payload.to_string());
    }

    let (branch, wt_name, _) = detected?;
    let lbl = format_linked_label(&branch, &wt_name, label_mode);
    if lbl.is_empty() { None } else { Some(lbl) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeDetail {
    pub label: String,
    pub is_linked: bool,
    pub is_auto_detected: bool,
    pub is_session_override: bool,
}

/// Detect active Git branch or linked worktree without spawning `git`.
pub fn detect_worktree_detail(
    data: &Map<String, Value>,
    current_dir: &str,
    cfg: &Value,
    data_dir: Option<&Path>,
) -> WorktreeDetail {
    let wt_cfg = cfg.get("worktree").and_then(Value::as_object);
    let label_mode = wt_cfg
        .and_then(|m| m.get("label"))
        .and_then(Value::as_str)
        .unwrap_or("branch")
        .trim()
        .to_ascii_lowercase();
    let auto_detect = wt_cfg
        .and_then(|m| m.get("auto_detect_from_transcript"))
        .map(|v| truthy_json(Some(v)))
        .unwrap_or(true);

    let keys: &[&str] = if label_mode == "name" {
        &["name", "branch", "display_name"]
    } else {
        &["branch", "name", "display_name"]
    };

    let mut explicit = extract_str(data.get("worktree"), keys);
    if explicit.is_empty()
        && let Some(ws) = data.get("workspace").and_then(Value::as_object)
    {
        explicit = extract_str(ws.get("worktree"), keys);
    }
    if !explicit.is_empty() {
        return WorktreeDetail {
            label: explicit,
            is_linked: true,
            is_auto_detected: false,
            is_session_override: false,
        };
    }

    let vcs_branch = data
        .get("vcs")
        .and_then(Value::as_object)
        .map(|v| {
            extract_str(
                v.get("branch"),
                &["display_name", "name", "mode", "level", "preset", "id"],
            )
        })
        .unwrap_or_default();

    if !current_dir.is_empty()
        && !current_dir.contains('\0')
        && let Some(info) = inspect_git_path(Path::new(current_dir))
    {
        if info.is_linked {
            return WorktreeDetail {
                label: format_linked_label(&info.branch, &info.wt_name, &label_mode),
                is_linked: true,
                is_auto_detected: false,
                is_session_override: false,
            };
        }

        if let Some(ref common_dir) = info.common_dir {
            let (scratch_dir, transcript_path) = extract_session_paths(data, data_dir);
            let (layer1_label, exit_watermark) = load_session_worktree(
                scratch_dir.as_deref(),
                common_dir,
                &label_mode,
                transcript_path.as_deref(),
            );
            if let Some(lbl) = layer1_label {
                return WorktreeDetail {
                    label: lbl,
                    is_linked: true,
                    is_auto_detected: false,
                    is_session_override: true,
                };
            }
            if auto_detect
                && let Some(lbl) = probe_worktree_from_transcript(
                    scratch_dir.as_deref(),
                    transcript_path.as_deref(),
                    common_dir,
                    exit_watermark,
                    &label_mode,
                )
            {
                return WorktreeDetail {
                    label: lbl,
                    is_linked: true,
                    is_auto_detected: true,
                    is_session_override: true,
                };
            }
        }

        if !info.branch.is_empty() {
            return WorktreeDetail {
                label: info.branch,
                is_linked: false,
                is_auto_detected: false,
                is_session_override: false,
            };
        }
        if !vcs_branch.is_empty() {
            return WorktreeDetail {
                label: vcs_branch,
                is_linked: false,
                is_auto_detected: false,
                is_session_override: false,
            };
        }
        if info.common_dir.is_none()
            && let Some(root) = info.worktree_root
            && let Some(name) = root.file_name().and_then(|n| n.to_str())
        {
            return WorktreeDetail {
                label: sanitize_single_line(name, true),
                is_linked: false,
                is_auto_detected: false,
                is_session_override: false,
            };
        }
    }

    if !vcs_branch.is_empty() {
        return WorktreeDetail {
            label: vcs_branch,
            is_linked: false,
            is_auto_detected: false,
            is_session_override: false,
        };
    }

    WorktreeDetail {
        label: String::new(),
        is_linked: false,
        is_auto_detected: false,
        is_session_override: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    static WT_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new(tag: &str) -> Self {
            let n = WT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "agy-sl-wt-unit-{}-{}-{n}",
                tag,
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("create tmp dir");
            Self(p)
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn watermark_non_leakage_and_empty_compact_fallback() {
        let tmp = TmpDir::new("wm");
        let transcript = tmp.0.join("transcript.jsonl");
        fs::write(&transcript, "{\"step_index\":0}\n").expect("write transcript");

        let parsed = json!({
            "exit_transcript_offset": 50_000,
            "exit_transcript_offsets": { "transcript_full.jsonl": 50_000 }
        });
        let map = parsed.as_object().expect("obj");
        assert_eq!(resolve_exit_watermark(map, Some(&transcript)), 0);

        let empty_logs = tmp.0.join("empty-logs");
        fs::create_dir_all(&empty_logs).expect("mkdir");
        fs::write(empty_logs.join("transcript.jsonl"), "").expect("write empty");
        fs::write(
            empty_logs.join("transcript_full.jsonl"),
            "{\"step_index\":0}\n",
        )
        .expect("write full");
        assert_eq!(
            select_preferred_transcript(&empty_logs, None)
                .file_name()
                .and_then(|s| s.to_str()),
            Some("transcript_full.jsonl")
        );
    }

    #[test]
    fn cross_repo_exited_watermark_isolated() {
        let tmp = TmpDir::new("xrepo");
        let main_a = tmp.0.join("repoA");
        fs::create_dir_all(main_a.join(".git")).expect("mkdir");
        let other = tmp.0.join("repoB");
        fs::create_dir_all(other.join(".git")).expect("mkdir");

        let scratch = tmp.0.join("scratch");
        fs::create_dir_all(&scratch).expect("mkdir");
        let transcript = tmp.0.join("transcript.jsonl");
        fs::write(&transcript, "{}\n").expect("write");
        fs::write(
            scratch.join("worktree.json"),
            json!({
                "version": 1,
                "state": "exited",
                "common_dir": main_a.join(".git").display().to_string(),
                "exit_transcript_offset": 100
            })
            .to_string(),
        )
        .expect("write state");

        let (lbl, wm) = load_session_worktree(
            Some(&scratch),
            &other.join(".git"),
            "branch",
            Some(&transcript),
        );
        assert!(lbl.is_none());
        assert_eq!(wm, 0);
    }

    #[test]
    fn extract_candidate_paths_shell_edge_cases() {
        let wt_a = "/tmp/bigrepo-worktree/wt-a";
        let wt_b = "/tmp/bigrepo-worktree/it's wt-b";

        let c1 = extract_candidate_paths_from_tool_call(&json!({
            "name": "run_command",
            "args": { "CommandLine": format!("git -C \"{wt_b}\" status") }
        }));
        assert!(c1.contains(&wt_b.to_string()), "c1={c1:?}");

        let c2 = extract_candidate_paths_from_tool_call(&json!({
            "name": "run_command",
            "args": { "CommandLine": format!("cd {wt_a}&& make") }
        }));
        assert!(c2.contains(&wt_a.to_string()), "c2={c2:?}");

        let c3 = extract_candidate_paths_from_tool_call(&json!({
            "name": "run_command",
            "args": { "CommandLine": format!("git -C{wt_a} status") }
        }));
        assert!(c3.contains(&wt_a.to_string()), "c3={c3:?}");

        let c4 = extract_candidate_paths_from_tool_call(&json!({
            "name": "run_command",
            "args": { "CommandLine": format!("PATH={wt_a}:/usr/bin make") }
        }));
        assert!(c4.contains(&wt_a.to_string()), "c4={c4:?}");

        let c5 = extract_candidate_paths_from_tool_call(&json!({
            "name": "run_command",
            "args": { "CommandLine": format!("\"{wt_b}/run.sh\"") }
        }));
        assert!(c5.contains(&format!("{wt_b}/run.sh")), "c5={c5:?}");

        let c6 = extract_candidate_paths_from_tool_call(&json!({
            "name": "run_command",
            "args": { "CommandLine": format!("sh -c \"git -C \\\"{wt_a}\\\" status\"") }
        }));
        assert!(c6.contains(&wt_a.to_string()), "c6={c6:?}");

        let c7 = extract_candidate_paths_from_tool_call(&json!({
            "name": "run_command",
            "args": { "CommandLine": format!("bash -c \"/bin/echo hi && cd {wt_a} && make\"") }
        }));
        assert!(c7.contains(&wt_a.to_string()), "c7={c7:?}");

        let escaped_wt_b = wt_b.replace('\'', "\\'").replace(' ', "\\ ");
        let c8 = extract_candidate_paths_from_tool_call(&json!({
            "name": "run_command",
            "args": { "CommandLine": format!("cd {escaped_wt_b} && make") }
        }));
        assert!(c8.contains(&wt_b.to_string()), "c8={c8:?}");
    }
}
