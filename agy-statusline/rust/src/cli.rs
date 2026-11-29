//! Management, preview, installation, pet customization, and diagnostics CLI for `agy-statusline`.

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::config::{
    VALID_THEMES, build_palette, deep_merge, default_config, inspect_config_for_cli,
};
use crate::fs_util::{
    atomic_symlink, atomic_write_bytes, atomic_write_json, collapse_home, default_data_dir,
    ensure_executable, expand_tilde, home_dir, is_executable_file, is_stdout_tty,
    local_timestamp_compact, next_unique_path, parse_iso8601_age_seconds, path_exists_no_follow,
    renderer_binary_path, safe_resolve, same_path, skill_root, terminal_columns,
};
use crate::pet::{
    ALIGNS_LIST, POSITIONS_LIST, SPECIES_LIST, STYLES_LIST, is_pet_enabled, render_inline_pet,
    render_pet_lines,
};
use crate::render::{
    DEFAULT_DEBUG_DUMP_PATH, MAX_TERMINAL_WIDTH, RenderOptions, parse_quota_buckets, render,
};
use crate::text::{display_width, sanitize_single_line};

pub const DEFAULT_SKILL_CMD: &str = "~/.gemini/config/skills/agy-statusline/bin/agy-statusline";
const SHELL_WRAPPERS: &[&str] = &["python", "python3", "sh", "bash", "zsh"];
const MAX_CLI_INPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_SMOKE_OUTPUT_BYTES: u64 = 1024 * 1024;
const MAX_DEMO_FRAMES: i64 = 10_000;
const DOCTOR_TIMEOUT_MS: u64 = 5_000;

static DEMO_INTERRUPTED: AtomicBool = AtomicBool::new(false);

pub const SCENARIO_NAMES: &[&str] = &[
    "default",
    "worktree",
    "high-context",
    "low-quota",
    "claude-3p",
    "credits",
    "credits-empty",
    "narrow",
    "cjk",
    "working",
    "tool-use",
    "confirm",
    "error",
];

pub fn scenario_payload(name: &str) -> Option<Map<String, Value>> {
    let home = home_dir();
    let j = |parts: &[&str]| -> String {
        let mut p = home.clone();
        for part in parts {
            p.push(part);
        }
        p.to_string_lossy().into_owned()
    };

    let val = match name {
        "default" => json!({
            "workspace": {"current_dir": j(&["projects", "mochan-skills"])},
            "vcs": {"type": "git", "branch": "main", "dirty": false},
            "cycle_mode": "auto",
            "model": {"id": "gemini-4-neon", "display_name": "Gemini 4 Neon (XHigh)", "effort": "xhigh"},
            "context_window": {
                "context_window_size": 1_048_576,
                "used_percentage": 10.4,
                "current_usage": {"input_tokens": 12_000, "cache_read_input_tokens": 97_000, "cache_creation_input_tokens": 0},
            },
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.94, "reset_in_seconds": 14_400},
                "gemini-weekly": {"remaining_fraction": 0.68, "reset_in_seconds": 432_000},
                "3p-5h": {"remaining_fraction": 1.0, "reset_in_seconds": 0},
            },
        }),
        "worktree" => json!({
            "workspace": {"current_dir": j(&["workspace", "worktrees", "feat-statusline-skill"])},
            "worktree": {"name": "feat/statusline-skill"},
            "vcs": {"type": "git", "branch": "feat/statusline-skill", "dirty": true},
            "cycle_mode": "accept-edits",
            "model": {"id": "gemini-4-carbon", "display_name": "Gemini 4 Carbon", "effort": "high"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 58_000, "cache_read_input_tokens": 187_000, "cache_creation_input_tokens": 0},
            },
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.72, "reset_in_seconds": 10_800},
                "gemini-weekly": {"remaining_fraction": 0.51, "reset_in_seconds": 259_200},
            },
        }),
        "high-context" => json!({
            "workspace": {"current_dir": j(&["projects", "deep", "nested", "service-core"])},
            "vcs": {"type": "git", "branch": "release/v2.4", "dirty": true},
            "cycle_mode": "plan",
            "model": {"display_name": "Gemini 4 Neon (XHigh)"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 70_000, "cache_read_input_tokens": 842_000, "cache_creation_input_tokens": 0},
            },
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.35, "reset_in_seconds": 7_200},
                "gemini-weekly": {"remaining_fraction": 0.42, "reset_in_seconds": 172_800},
            },
        }),
        "low-quota" => json!({
            "workspace": {"current_dir": j(&["projects", "mochan-skills"])},
            "vcs": {"type": "git", "branch": "main", "dirty": false},
            "sandbox": {"enabled": true},
            "model": {"display_name": "Gemini 4 Hydrogen (Medium)"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 374_000, "cache_read_input_tokens": 306_000, "cache_creation_input_tokens": 0},
            },
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.14, "reset_in_seconds": 4_800},
                "gemini-weekly": {"remaining_fraction": 0.19, "reset_in_seconds": 93_600},
                "gemini-disabled": {"remaining_fraction": 0.0, "disabled": true},
            },
        }),
        "claude-3p" => json!({
            "workspace": {"current_dir": j(&["projects", "mochan-skills"])},
            "vcs": {"type": "git", "branch": "main", "dirty": false},
            "model": {"display_name": "Claude Opus 4.6"},
            "context_window": {"current_usage": {"input_tokens": 42_000, "cache_read_input_tokens": 18_000}, "max_tokens": 200_000},
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.99, "reset_in_seconds": 15_000},
                "3p-5h": {"remaining_fraction": 0.45, "reset_in_seconds": 5_400},
                "3p-weekly": {"remaining_fraction": 0.18, "reset_in_seconds": 180_000},
            },
        }),
        "credits" => json!({
            "workspace": {"current_dir": j(&["projects", "mochan-skills"])},
            "vcs": {"type": "git", "branch": "main", "dirty": false},
            "cycle_mode": "auto",
            "model": {"display_name": "Gemini 4 Neon (XHigh)"},
            "context_window": {"used_percentage": 22.5, "context_window_size": 1_048_576},
            "g1_credits": {"remaining": 2_450},
        }),
        "credits-empty" => json!({
            "workspace": {"current_dir": j(&["projects", "mochan-skills"])},
            "vcs": {"type": "git", "branch": "main", "dirty": false},
            "cycle_mode": "auto",
            "model": {"display_name": "Gemini 4 Neon (XHigh)"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 12_000, "cache_read_input_tokens": 0},
            },
            "credits": 0,
        }),
        "narrow" => json!({
            "workspace": {"current_dir": j(&["alysechen", "github", "very-long-workspace-name", "mochan-skills"])},
            "worktree": {"name": "feature/very-long-worktree-branch-name"},
            "vcs": {"dirty": true},
            "cycle_mode": "auto",
            "model": {"display_name": "Gemini 4 Neon (XHigh)"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 21_600, "cache_read_input_tokens": 158_400},
            },
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.88, "reset_in_seconds": 12_000},
                "gemini-weekly": {"remaining_fraction": 0.61, "reset_in_seconds": 300_000},
            },
            "terminal_width": 64,
        }),
        "cjk" => json!({
            "workspace": {"current_dir": j(&["项目", "测试目录", "中文工程名"])},
            "vcs": {"branch": "功能/状态栏", "dirty": true},
            "cycle_mode": "plan",
            "model": {"display_name": "Gemini 4 Neon (XHigh)"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 52_000, "cache_read_input_tokens": 0},
            },
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.91, "reset_in_seconds": 10_000},
            },
            "terminal_width": 84,
        }),
        "working" => json!({
            "workspace": {"current_dir": j(&["projects", "mochan-skills"])},
            "vcs": {"type": "git", "branch": "feat/pixel-pet", "dirty": true},
            "cycle_mode": "auto",
            "agent_state": "working",
            "model": {"id": "gemini-4-neon", "display_name": "Gemini 4 Neon (XHigh)"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 18_000, "cache_read_input_tokens": 120_000},
            },
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.86, "reset_in_seconds": 12_000},
                "gemini-weekly": {"remaining_fraction": 0.65, "reset_in_seconds": 360_000},
            },
        }),
        "tool-use" => json!({
            "workspace": {"current_dir": j(&["projects", "mochan-skills"])},
            "vcs": {"type": "git", "branch": "feat/pixel-pet", "dirty": true},
            "cycle_mode": "auto",
            "agent_state": "tool_use",
            "subagents": [{"name": "research", "role": "Codebase Researcher", "status": "running"}],
            "model": {"id": "gemini-4-neon", "display_name": "Gemini 4 Neon (XHigh)"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 22_000, "cache_read_input_tokens": 148_000},
            },
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.84, "reset_in_seconds": 11_500},
            },
        }),
        "confirm" => json!({
            "workspace": {"current_dir": j(&["projects", "mochan-skills"])},
            "vcs": {"type": "git", "branch": "main", "dirty": false},
            "agent_state": "tool_use",
            "tool_confirmation_pending": true,
            "model": {"display_name": "Gemini 4 Carbon"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 15_000, "cache_read_input_tokens": 80_000},
            },
            "quota": {"gemini-5h": {"remaining_fraction": 0.90, "reset_in_seconds": 14_000}},
        }),
        "error" => json!({
            "workspace": {"current_dir": j(&["projects", "mochan-skills"])},
            "vcs": {"type": "git", "branch": "fix/bug", "dirty": true},
            "agent_state": "error",
            "model": {"display_name": "Gemini 4 Neon (XHigh)"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 30_000, "cache_read_input_tokens": 90_000},
            },
            "quota": {"gemini-5h": {"remaining_fraction": 0.82, "reset_in_seconds": 11_000}},
        }),
        _ => return None,
    };
    val.as_object().cloned()
}

pub fn resolve_data_dir(arg: Option<&str>) -> PathBuf {
    match arg {
        Some(s) if !s.is_empty() => expand_tilde(s),
        _ => default_data_dir(),
    }
}

fn is_shlex_safe_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
        )
}

pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    if s.bytes().all(is_shlex_safe_byte) {
        return s.to_string();
    }
    let escaped = s.replace('\'', "'\"'\"'");
    format!("'{escaped}'")
}

/// Format a filesystem path safely for POSIX `sh -c`, preserving `~` expansion.
pub fn shell_quote_path(path: &Path) -> String {
    let collapsed = collapse_home(path);
    if collapsed == "~" {
        return "~".to_string();
    }
    if let Some(rel) = collapsed.strip_prefix("~/") {
        let q = shlex_quote(rel);
        return format!("~/{q}");
    }
    shlex_quote(&collapsed)
}

pub fn default_command_value() -> String {
    let renderer = renderer_binary_path();
    let preferred = expand_tilde(DEFAULT_SKILL_CMD);
    if preferred.is_file()
        && let (Some(rp), Some(rr)) = (safe_resolve(&preferred), safe_resolve(&renderer))
        && rp == rr
    {
        return DEFAULT_SKILL_CMD.to_string();
    }
    shell_quote_path(&renderer)
}

/// Minimal POSIX-compatible `shlex.split` matching Python's `shlex.split(posix=True)`.
pub fn shlex_split(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            if in_token {
                tokens.push(std::mem::take(&mut cur));
                in_token = false;
            }
            continue;
        }
        in_token = true;
        match ch {
            '\'' => {
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '\'' {
                        closed = true;
                        break;
                    }
                    cur.push(c);
                }
                if !closed {
                    return Err("No closing quotation".to_string());
                }
            }
            '"' => {
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        closed = true;
                        break;
                    }
                    if c == '\\' {
                        match chars.peek().copied() {
                            Some(n @ ('"' | '\\' | '$' | '`' | '\n')) => {
                                chars.next();
                                if n != '\n' {
                                    cur.push(n);
                                }
                            }
                            Some(_) => cur.push('\\'),
                            None => return Err("No escaped character".to_string()),
                        }
                    } else {
                        cur.push(c);
                    }
                }
                if !closed {
                    return Err("No closing quotation".to_string());
                }
            }
            '\\' => match chars.next() {
                Some('\n') => {}
                Some(escaped) => cur.push(escaped),
                None => return Err("No escaped character".to_string()),
            },
            _ => cur.push(ch),
        }
    }
    if in_token {
        tokens.push(cur);
    }
    Ok(tokens)
}

fn is_posix_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_env_assignment(tok: &str) -> bool {
    if tok.starts_with(['=', '/', '.', '~']) {
        return false;
    }
    tok.split_once('=')
        .is_some_and(|(name, _)| is_posix_identifier(name))
}

/// Resolve a parsed command path, searching `$PATH` for bare command names without `/`.
fn resolve_command_path(p: &Path, is_direct_exec: bool) -> PathBuf {
    let raw = p.as_os_str().to_string_lossy();
    if p.is_absolute() || raw.contains('/') {
        return p.to_path_buf();
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join(p);
            let ok = if is_direct_exec {
                is_executable_file(&cand)
            } else {
                cand.is_file()
            };
            if ok {
                return cand;
            }
        }
    }
    p.to_path_buf()
}

/// Parse a `statusLine.command` string as `sh -c` tokens.
/// Returns `(parse_error, target_file_path, is_direct_executable)`.
pub fn parse_shell_command(cmd_str: &str) -> (Option<String>, Option<PathBuf>, bool) {
    let raw = cmd_str.trim();
    if raw.is_empty() {
        return (Some("command is empty".to_string()), None, false);
    }
    let tokens = match shlex_split(raw) {
        Ok(t) => t,
        Err(exc) => return (Some(format!("invalid shell quoting: {exc}")), None, false),
    };
    if tokens.is_empty() {
        return (Some("command is empty".to_string()), None, false);
    }

    let mut idx = 0usize;
    loop {
        while idx < tokens.len() && is_env_assignment(&tokens[idx]) {
            idx += 1;
        }
        if idx >= tokens.len() {
            return (
                Some("command has only environment assignments".to_string()),
                None,
                false,
            );
        }

        let first = &tokens[idx];
        if first.is_empty() {
            return (Some("command is empty".to_string()), None, false);
        }
        let base = Path::new(first)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();

        if base == "env" {
            idx += 1;
            while idx < tokens.len() {
                let tok = &tokens[idx];
                if tok == "--" {
                    idx += 1;
                    break;
                }
                if matches!(tok.as_str(), "-u" | "-C" | "-P" | "-S") {
                    idx += 2;
                    continue;
                }
                if tok.starts_with('-') && tok.len() > 1 {
                    idx += 1;
                    continue;
                }
                break;
            }
            if idx >= tokens.len() {
                return (
                    Some("command has no target after env".to_string()),
                    None,
                    false,
                );
            }
            continue;
        }

        if SHELL_WRAPPERS.contains(&base.as_str()) {
            idx += 1;
            while idx < tokens.len() && tokens[idx].starts_with('-') && tokens[idx] != "-" {
                idx += 1;
            }
            if idx < tokens.len() {
                if tokens[idx].is_empty() {
                    return (Some("command target is empty".to_string()), None, false);
                }
                return (None, Some(expand_tilde(&tokens[idx])), false);
            }
            return (None, Some(expand_tilde(first)), true);
        }

        return (None, Some(expand_tilde(first)), true);
    }
}

#[derive(Debug)]
pub enum SettingsError {
    PermissionDenied(String),
    Io(String),
    Malformed(String),
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SettingsError::PermissionDenied(m)
            | SettingsError::Io(m)
            | SettingsError::Malformed(m) => f.write_str(m),
        }
    }
}

/// Strictly read `settings.json`, distinguishing missing, dangling symlink, permission denied,
/// I/O, and malformed JSON.
pub fn read_settings_strict(
    settings_path: &Path,
) -> Result<(Map<String, Value>, bool), SettingsError> {
    let raw = match fs::read_to_string(settings_path) {
        Ok(s) => s,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Ok(st) = fs::symlink_metadata(settings_path)
                && st.file_type().is_symlink()
            {
                return Err(SettingsError::Io(format!(
                    "{} is a dangling symlink",
                    settings_path.display()
                )));
            }
            return Ok((Map::new(), false));
        }
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            return Err(SettingsError::PermissionDenied(err.to_string()));
        }
        Err(err) => return Err(SettingsError::Io(err.to_string())),
    };
    if raw.trim().is_empty() {
        return Err(SettingsError::Malformed(format!(
            "{} is empty (expected JSON object)",
            settings_path.display()
        )));
    }
    let parsed: Value =
        serde_json::from_str(&raw).map_err(|exc| SettingsError::Malformed(exc.to_string()))?;
    match parsed {
        Value::Object(map) => Ok((map, true)),
        _ => Err(SettingsError::Malformed(format!(
            "{} top-level JSON must be an object",
            settings_path.display()
        ))),
    }
}

/// Move standalone legacy `statusline.py` to a non-destructive unique backup file without TOCTOU overwrite.
pub fn backup_legacy_file(legacy_path: &Path) -> io::Result<PathBuf> {
    let name = legacy_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "statusline.py".to_string());
    let base = legacy_path.with_file_name(format!("{name}.legacy.bak"));
    let stem = format!("{name}.legacy");
    let ts = local_timestamp_compact();

    for attempt in 0..=10_000u32 {
        let cand = match attempt {
            0 => base.clone(),
            1 => base.with_file_name(format!("{stem}.{ts}.bak")),
            n => base.with_file_name(format!("{stem}.{ts}.{}.bak", n - 1)),
        };
        match fs::hard_link(legacy_path, &cand) {
            Ok(()) => {
                if let Err(err) = fs::remove_file(legacy_path) {
                    let _ = fs::remove_file(&cand);
                    return Err(err);
                }
                return Ok(cand);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
                ) =>
            {
                let fallback = next_unique_path(&base, &stem);
                fs::rename(legacy_path, &fallback)?;
                return Ok(fallback);
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique legacy backup path",
    ))
}

fn quota_snapshot_info(data_dir: &Path) -> Map<String, Value> {
    let snap_path = data_dir.join("cache").join("quota_snapshot.json");
    let mut info = Map::new();
    info.insert(
        "path".to_string(),
        Value::String(snap_path.display().to_string()),
    );
    info.insert("exists".to_string(), Value::Bool(false));

    let raw = match fs::read_to_string(&snap_path) {
        Ok(s) => {
            info.insert("exists".to_string(), Value::Bool(true));
            s
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return info,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            info.insert("exists".to_string(), Value::Null);
            info.insert(
                "error".to_string(),
                Value::String(format!("permission denied: {err}")),
            );
            return info;
        }
        Err(err) => {
            info.insert("error".to_string(), Value::String(err.to_string()));
            return info;
        }
    };

    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            info.insert("error".to_string(), Value::String(err.to_string()));
            return info;
        }
    };
    let Some(obj) = parsed.as_object() else {
        info.insert(
            "error".to_string(),
            Value::String("snapshot JSON must be an object".to_string()),
        );
        return info;
    };

    let updated = obj.get("updated_at").cloned().unwrap_or(Value::Null);
    let quota = obj.get("quota");
    let bucket_count = parse_quota_buckets(quota).len();
    info.insert("updated_at".to_string(), updated.clone());
    info.insert("bucket_count".to_string(), json!(bucket_count));

    if let Some(ts_str) = updated.as_str()
        && !ts_str.is_empty()
    {
        match parse_iso8601_age_seconds(ts_str) {
            Ok(age) => {
                info.insert("age_seconds".to_string(), json!(age));
            }
            Err(err) => {
                info.insert("error".to_string(), Value::String(err));
            }
        }
    } else {
        info.insert(
            "error".to_string(),
            Value::String("missing updated_at timestamp".to_string()),
        );
    }
    info
}

fn legacy_file_state(legacy_path: &Path) -> String {
    let st = match fs::symlink_metadata(legacy_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return "absent".to_string(),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            return "unreadable (permission denied)".to_string();
        }
        Err(err) => return format!("error ({err})"),
    };

    if st.file_type().is_symlink() {
        let resolved = safe_resolve(legacy_path);
        if resolved.is_none() || !legacy_path.exists() {
            let raw_target = fs::read_link(legacy_path)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "?".to_string());
            return format!("broken_symlink -> {raw_target}");
        }
        if let Some(r) = resolved {
            return format!("symlink -> {}", r.display());
        }
    }
    if st.file_type().is_file() {
        return "standalone_file".to_string();
    }
    "non_regular".to_string()
}

fn resolve_writable_config_path(data_dir: &Path) -> PathBuf {
    if let Ok(env_cfg) = env::var("AGY_STATUSLINE_CONFIG") {
        let trimmed = env_cfg.trim();
        if !trimmed.is_empty() {
            return expand_tilde(trimmed);
        }
    }
    let local_cfg = skill_root().join("config.local.json");
    let global_cfg = data_dir.join("statusline.json");
    if path_exists_no_follow(&local_cfg) || !path_exists_no_follow(&global_cfg) {
        return local_cfg;
    }
    global_cfg
}

fn mutate_pet_config(
    data_dir: &Path,
    updates: Map<String, Value>,
) -> Result<(PathBuf, Value), String> {
    let target = resolve_writable_config_path(data_dir);
    let mut raw_cfg = Map::new();

    if path_exists_no_follow(&target) {
        let is_sym = fs::symlink_metadata(&target)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if is_sym && !target.exists() {
            return Err(format!(
                "Refusing to write through dangling symlink: {}",
                target.display()
            ));
        }
        let raw = fs::read_to_string(&target).map_err(|err| {
            if err.kind() == io::ErrorKind::PermissionDenied {
                format!("Permission denied reading {}: {err}", target.display())
            } else {
                format!(
                    "Refusing to modify malformed config {}: {err}",
                    target.display()
                )
            }
        })?;
        let parsed: Value = serde_json::from_str(&raw).map_err(|err| {
            format!(
                "Refusing to modify malformed config {}: {err}",
                target.display()
            )
        })?;
        match parsed {
            Value::Object(map) => raw_cfg = map,
            _ => {
                return Err(format!(
                    "Config must be a JSON object: {}",
                    target.display()
                ));
            }
        }
    }

    let mut pet_section = raw_cfg
        .get("pet")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (k, v) in updates {
        pet_section.insert(k, v);
    }
    raw_cfg.insert("pet".to_string(), Value::Object(pet_section));

    let raw_val = Value::Object(raw_cfg);
    atomic_write_json(&target, &raw_val, false, None).map_err(|err| {
        if err.kind() == io::ErrorKind::PermissionDenied {
            format!("Permission denied writing {}: {err}", target.display())
        } else {
            format!("Failed writing {}: {err}", target.display())
        }
    })?;

    let merged = deep_merge(&default_config(), &raw_val);
    Ok((target, merged))
}

fn print_pet_env_notice() {
    if let Ok(flag) = env::var("AGY_STATUSLINE_PET") {
        let trimmed = flag.trim();
        if !trimmed.is_empty() {
            eprintln!(
                "Note: AGY_STATUSLINE_PET={trimmed:?} is set in this shell and overrides config.pet.enabled."
            );
        }
    }
}

fn pet_string_field(pet_cfg: Option<&Map<String, Value>>, key: &str, default: &str) -> String {
    pet_cfg
        .and_then(|m| m.get(key))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(default)
        .to_string()
}

fn pet_bool_field(pet_cfg: Option<&Map<String, Value>>, key: &str, default: bool) -> bool {
    pet_cfg
        .and_then(|m| m.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(default)
}

fn json_type_name(val: &Value) -> &'static str {
    match val {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Helper to read flag value from `--flag val` or `--flag=val`.
fn take_flag_value<'a>(
    args: &'a [String],
    idx: &mut usize,
    flag: &str,
    inline_val: Option<&'a str>,
) -> Result<&'a str, String> {
    if let Some(v) = inline_val {
        return Ok(v);
    }
    if *idx + 1 < args.len() {
        *idx += 1;
        Ok(args[*idx].as_str())
    } else {
        Err(format!("argument {flag}: expected one argument"))
    }
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if let Some(eq) = arg.find('=') {
        (&arg[..eq], Some(&arg[eq + 1..]))
    } else {
        (arg, None)
    }
}

fn reject_bool_inline(subcmd: &str, flag: &str, inline_val: Option<&str>) -> bool {
    if let Some(val) = inline_val {
        eprintln!(
            "agy-statusline {subcmd}: error: argument {flag}: ignored explicit argument {val:?}"
        );
        true
    } else {
        false
    }
}

fn parse_non_negative_usize(val: &str) -> Result<usize, String> {
    let n: i64 = val
        .parse()
        .map_err(|_| format!("invalid int value: {val:?}"))?;
    if n < 0 {
        return Err("width must be >= 0".to_string());
    }
    Ok((n as usize).min(MAX_TERMINAL_WIDTH))
}

fn parse_positive_terminal_width(val: Option<&Value>) -> Option<usize> {
    let raw = val?;
    let n: i64 = match raw {
        Value::Number(num) => {
            let f = num.as_f64()?;
            if !f.is_finite() {
                return None;
            }
            f as i64
        }
        Value::String(s) => s.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    if n > 0 {
        Some((n as usize).min(MAX_TERMINAL_WIDTH))
    } else {
        None
    }
}

fn read_bounded_stdin() -> io::Result<String> {
    let mut buf = Vec::new();
    io::stdin()
        .take((MAX_CLI_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_CLI_INPUT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "stdin input exceeds 8 MiB limit",
        ));
    }
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn cmd_preview(args: &[String]) -> i32 {
    let mut scenario = "all".to_string();
    let mut width_arg: usize = 0;
    let mut from_debug: Option<String> = None;
    let mut json_input = String::new();
    let mut config_arg = String::new();
    let mut no_color = false;
    let mut no_pet = false;
    let mut species: Option<String> = None;
    let mut pet_style: Option<String> = None;
    let mut pet_align: Option<String> = None;
    let mut data_dir_arg: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let raw = &args[i];
        let (flag, inline_val) = split_flag(raw);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("preview", flag, inline_val) {
                    return 2;
                }
                println!(
                    "usage: agy-statusline preview [--scenario NAME] [--width N] [--from-debug [PATH]]\n\
                     \x20                             [--json-input PATH|-] [--config PATH] [--no-color] [--no-pet]\n\
                     \x20                             [--species gemini|prism] [--pet-style pixel|inline|ascii]\n\
                     \x20                             [--pet-align right|left] [--data-dir DIR]"
                );
                return 0;
            }
            "--scenario" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) if v == "all" || SCENARIO_NAMES.contains(&v) => scenario = v.to_string(),
                Ok(v) => {
                    eprintln!(
                        "agy-statusline preview: error: invalid --scenario choice: {v:?} (choose from all, {})",
                        SCENARIO_NAMES.join(", ")
                    );
                    return 2;
                }
                Err(e) => {
                    eprintln!("agy-statusline preview: error: {e}");
                    return 2;
                }
            },
            "--width" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) => match parse_non_negative_usize(v) {
                    Ok(n) => width_arg = n,
                    Err(e) => {
                        eprintln!("agy-statusline preview: error: argument --width: {e}");
                        return 2;
                    }
                },
                Err(e) => {
                    eprintln!("agy-statusline preview: error: {e}");
                    return 2;
                }
            },
            "--from-debug" => {
                if let Some(v) = inline_val {
                    from_debug = Some(v.to_string());
                } else if i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    i += 1;
                    from_debug = Some(args[i].clone());
                } else {
                    from_debug = Some(String::new());
                }
            }
            "--json-input" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) => json_input = v.to_string(),
                Err(e) => {
                    eprintln!("agy-statusline preview: error: {e}");
                    return 2;
                }
            },
            "--config" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) => config_arg = v.to_string(),
                Err(e) => {
                    eprintln!("agy-statusline preview: error: {e}");
                    return 2;
                }
            },
            "--no-color" => {
                if reject_bool_inline("preview", flag, inline_val) {
                    return 2;
                }
                no_color = true;
            }
            "--no-pet" => {
                if reject_bool_inline("preview", flag, inline_val) {
                    return 2;
                }
                no_pet = true;
            }
            "--species" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) if SPECIES_LIST.contains(&v) => species = Some(v.to_string()),
                Ok(v) => {
                    eprintln!("agy-statusline preview: error: invalid --species choice: {v:?}");
                    return 2;
                }
                Err(e) => {
                    eprintln!("agy-statusline preview: error: {e}");
                    return 2;
                }
            },
            "--pet-style" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) if STYLES_LIST.contains(&v) => pet_style = Some(v.to_string()),
                Ok(v) => {
                    eprintln!("agy-statusline preview: error: invalid --pet-style choice: {v:?}");
                    return 2;
                }
                Err(e) => {
                    eprintln!("agy-statusline preview: error: {e}");
                    return 2;
                }
            },
            "--pet-align" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) if ALIGNS_LIST.contains(&v) => pet_align = Some(v.to_string()),
                Ok(v) => {
                    eprintln!("agy-statusline preview: error: invalid --pet-align choice: {v:?}");
                    return 2;
                }
                Err(e) => {
                    eprintln!("agy-statusline preview: error: {e}");
                    return 2;
                }
            },
            "--data-dir" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) => data_dir_arg = Some(v.to_string()),
                Err(e) => {
                    eprintln!("agy-statusline preview: error: {e}");
                    return 2;
                }
            },
            other => {
                eprintln!("agy-statusline preview: error: unrecognized argument: {other}");
                return 2;
            }
        }
        i += 1;
    }

    let data_dir = resolve_data_dir(data_dir_arg.as_deref());
    let mut cfg = if !config_arg.is_empty() {
        let cfg_path = expand_tilde(&config_arg);
        let (_, c, err) = inspect_config_for_cli(&data_dir, Some(&cfg_path));
        if let Some(msg) = err {
            eprintln!("{msg}");
            return 1;
        }
        c
    } else {
        let (_, c, err) = inspect_config_for_cli(&data_dir, None);
        if let Some(msg) = err {
            eprintln!("Warning: {msg} (using defaults)");
        }
        c
    };

    let mut payloads: Vec<(String, Map<String, Value>, bool)> = Vec::new();
    if let Some(dbg_arg) = from_debug {
        let debug_path = if dbg_arg.is_empty() {
            PathBuf::from(DEFAULT_DEBUG_DUMP_PATH)
        } else {
            expand_tilde(&dbg_arg)
        };
        if !debug_path.is_file() {
            eprintln!("Debug dump not found: {}", debug_path.display());
            return 1;
        }
        let raw = match fs::read_to_string(&debug_path) {
            Ok(s) => s,
            Err(exc) => {
                eprintln!("Failed to parse debug dump {}: {exc}", debug_path.display());
                return 1;
            }
        };
        let parsed: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(exc) => {
                eprintln!("Failed to parse debug dump {}: {exc}", debug_path.display());
                return 1;
            }
        };
        let Some(obj) = parsed.as_object().cloned() else {
            eprintln!("Debug dump is not a JSON object: {}", debug_path.display());
            return 1;
        };
        payloads.push((format!("debug:{}", debug_path.display()), obj, true));
    } else if !json_input.is_empty() {
        let raw = if json_input == "-" {
            match read_bounded_stdin() {
                Ok(s) => s,
                Err(exc) => {
                    eprintln!("Failed to read JSON input: {exc}");
                    return 1;
                }
            }
        } else {
            match fs::read_to_string(expand_tilde(&json_input)) {
                Ok(s) => s,
                Err(exc) => {
                    eprintln!("Failed to read JSON input: {exc}");
                    return 1;
                }
            }
        };
        let parsed: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(exc) => {
                eprintln!("Failed to read JSON input: {exc}");
                return 1;
            }
        };
        let Some(obj) = parsed.as_object().cloned() else {
            eprintln!("JSON input must be an object");
            return 1;
        };
        payloads.push(("custom-json".to_string(), obj, true));
    } else {
        let names: Vec<&str> = if scenario == "all" {
            SCENARIO_NAMES.to_vec()
        } else {
            vec![scenario.as_str()]
        };
        for name in names {
            if let Some(p) = scenario_payload(name) {
                payloads.push((name.to_string(), p, false));
            }
        }
    }

    if no_pet || species.is_some() || pet_style.is_some() || pet_align.is_some() {
        let mut pet_cfg = cfg
            .get("pet")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if no_pet {
            pet_cfg.insert("enabled".to_string(), Value::Bool(false));
        }
        if let Some(sp) = species {
            pet_cfg.insert("species".to_string(), Value::String(sp));
        }
        if let Some(st) = pet_style {
            pet_cfg.insert("style".to_string(), Value::String(st));
        }
        if let Some(al) = pet_align {
            pet_cfg.insert("align".to_string(), Value::String(al));
        }
        if let Some(obj) = cfg.as_object_mut() {
            obj.insert("pet".to_string(), Value::Object(pet_cfg));
        }
    }

    let tty_cols = terminal_columns().unwrap_or(100);
    let default_w = if width_arg > 0 {
        width_arg
    } else if tty_cols > 0 {
        tty_cols.min(100)
    } else {
        100
    };
    let empty_settings = Map::new();

    for (idx, (label, mut payload, use_live_settings)) in payloads.into_iter().enumerate() {
        let width = if width_arg > 0 {
            payload.insert("terminal_width".to_string(), json!(width_arg));
            width_arg
        } else if let Some(valid_tw) = parse_positive_terminal_width(payload.get("terminal_width"))
        {
            payload.insert("terminal_width".to_string(), json!(valid_tw));
            valid_tw
        } else {
            payload.insert("terminal_width".to_string(), json!(default_w));
            default_w
        };

        let line = render(
            &payload,
            RenderOptions {
                config: Some(&cfg),
                settings: if use_live_settings {
                    None
                } else {
                    Some(&empty_settings)
                },
                data_dir: Some(&data_dir),
                no_color,
                no_pet,
                now: None,
            },
        );
        let vis_w = line.lines().map(display_width).max().unwrap_or(0);
        let overflow = if vis_w > width { " OVERFLOW!" } else { "" };
        if idx > 0 {
            println!();
        }
        println!("[{label} | cols={vis_w}/{width}{overflow}]");
        println!("{line}");
    }
    0
}

fn cmd_install(args: &[String]) -> i32 {
    let mut data_dir_arg: Option<String> = None;
    let mut command_arg = String::new();
    let mut link_legacy = false;
    let mut no_backup_legacy = false;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("install", flag, inline_val) {
                    return 2;
                }
                println!(
                    "usage: agy-statusline install [--data-dir DIR] [--command CMD] [--link-legacy]\n\
                     \x20                             [--no-backup-legacy] [--dry-run]"
                );
                return 0;
            }
            "--data-dir" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) => data_dir_arg = Some(v.to_string()),
                Err(e) => {
                    eprintln!("agy-statusline install: error: {e}");
                    return 2;
                }
            },
            "--command" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) => command_arg = v.to_string(),
                Err(e) => {
                    eprintln!("agy-statusline install: error: {e}");
                    return 2;
                }
            },
            "--link-legacy" => {
                if reject_bool_inline("install", flag, inline_val) {
                    return 2;
                }
                link_legacy = true;
            }
            "--no-backup-legacy" => {
                if reject_bool_inline("install", flag, inline_val) {
                    return 2;
                }
                no_backup_legacy = true;
            }
            "--dry-run" => {
                if reject_bool_inline("install", flag, inline_val) {
                    return 2;
                }
                dry_run = true;
            }
            other => {
                eprintln!("agy-statusline install: error: unrecognized argument: {other}");
                return 2;
            }
        }
        i += 1;
    }

    let data_dir = resolve_data_dir(data_dir_arg.as_deref());
    let settings_path = data_dir.join("settings.json");
    let legacy_path = data_dir.join("statusline.py");
    let renderer_path = renderer_binary_path();

    if !renderer_path.is_file() {
        eprintln!("Renderer not found: {}", renderer_path.display());
        return 1;
    }

    let (settings, existed) = match read_settings_strict(&settings_path) {
        Ok(res) => res,
        Err(SettingsError::PermissionDenied(exc)) => {
            eprintln!(
                "Permission denied reading {}: {exc}",
                settings_path.display()
            );
            return 1;
        }
        Err(SettingsError::Io(exc)) => {
            eprintln!("Unable to read {}: {exc}", settings_path.display());
            return 1;
        }
        Err(SettingsError::Malformed(exc)) => {
            eprintln!(
                "Refusing to modify malformed {}: {exc}",
                settings_path.display()
            );
            return 1;
        }
    };

    let command_val = if !command_arg.is_empty() {
        command_arg
    } else if link_legacy {
        shell_quote_path(&legacy_path)
    } else {
        default_command_value()
    };

    let (parse_err, cmd_target_raw, is_direct) = parse_shell_command(&command_val);
    if let Some(err) = parse_err {
        eprintln!("Invalid --command {command_val:?}: {err}");
        return 1;
    }
    let cmd_target = cmd_target_raw.map(|p| resolve_command_path(&p, is_direct));

    let mut new_settings = settings.clone();
    let mut sl = settings
        .get("statusLine")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    sl.insert("type".to_string(), Value::String("command".to_string()));
    sl.insert("command".to_string(), Value::String(command_val.clone()));
    sl.insert("enabled".to_string(), Value::Bool(true));
    let sl_val = Value::Object(sl);
    new_settings.insert("statusLine".to_string(), sl_val.clone());

    let legacy_is_symlink = fs::symlink_metadata(&legacy_path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let legacy_is_file = legacy_path.is_file();
    let should_backup_legacy = !link_legacy
        && !no_backup_legacy
        && legacy_is_file
        && !legacy_is_symlink
        && cmd_target
            .as_deref()
            .is_none_or(|ct| !same_path(ct, &legacy_path));

    let mut actions = Vec::new();
    if link_legacy {
        if legacy_is_symlink {
            if safe_resolve(&legacy_path).as_deref() != Some(renderer_path.as_path()) {
                actions.push(format!(
                    "Update symlink {} -> {}",
                    legacy_path.display(),
                    renderer_path.display()
                ));
            }
        } else if legacy_path.exists() {
            actions.push(format!(
                "Backup legacy {} -> statusline.py.legacy.bak and symlink -> {}",
                legacy_path.display(),
                renderer_path.display()
            ));
        } else {
            actions.push(format!(
                "Create symlink {} -> {}",
                legacy_path.display(),
                renderer_path.display()
            ));
        }
    }

    actions.push(format!(
        "{} {} statusLine.command = {command_val}",
        if existed { "Update" } else { "Create" },
        settings_path.display()
    ));
    if should_backup_legacy {
        actions.push(format!(
            "Backup standalone legacy {} -> statusline.py.legacy.bak",
            legacy_path.display()
        ));
    }

    if dry_run {
        println!("Dry run — planned actions:");
        for act in actions {
            println!("  - {act}");
        }
        return 0;
    }

    let _ = ensure_executable(&renderer_path);

    let mut legacy_bak: Option<PathBuf> = None;
    let mut prev_link_target: Option<PathBuf> = None;
    if link_legacy {
        if let Some(p) = legacy_path.parent()
            && let Err(e) = fs::create_dir_all(p)
        {
            eprintln!("Failed to create directory {}: {e}", p.display());
            return 1;
        }
        if legacy_is_symlink {
            prev_link_target = fs::read_link(&legacy_path).ok();
        } else if legacy_path.exists() {
            match backup_legacy_file(&legacy_path) {
                Ok(bak) => {
                    println!("Backed up legacy script: {}", bak.display());
                    legacy_bak = Some(bak);
                }
                Err(e) => {
                    eprintln!(
                        "Failed to back up legacy script {}: {e}",
                        legacy_path.display()
                    );
                    return 1;
                }
            }
        }
        if let Err(e) = atomic_symlink(&legacy_path, &renderer_path) {
            if let Some(bak) = legacy_bak
                && bak.exists()
            {
                let _ = fs::rename(&bak, &legacy_path);
            }
            eprintln!("Failed to create symlink {}: {e}", legacy_path.display());
            return 1;
        }
        println!(
            "Linked {} -> {}",
            legacy_path.display(),
            renderer_path.display()
        );
    }

    let bak_settings = match atomic_write_json(
        &settings_path,
        &Value::Object(new_settings),
        true,
        Some(0o600),
    ) {
        Ok(b) => b,
        Err(e) => {
            if link_legacy {
                if let Some(prev) = prev_link_target {
                    let _ = atomic_symlink(&legacy_path, &prev);
                } else if let Some(bak) = legacy_bak
                    && bak.exists()
                {
                    let _ = fs::rename(&bak, &legacy_path);
                } else {
                    let _ = fs::remove_file(&legacy_path);
                }
            }
            eprintln!("Failed writing {}: {e}", settings_path.display());
            return 1;
        }
    };

    if should_backup_legacy {
        match backup_legacy_file(&legacy_path) {
            Ok(bak) => println!("Backed up legacy standalone script: {}", bak.display()),
            Err(e) => eprintln!("Warning: failed to back up {}: {e}", legacy_path.display()),
        }
    }
    if let Some(bak) = bak_settings {
        println!("Backed up settings: {}", bak.display());
    }
    println!("Installed statusLine in {}:", settings_path.display());
    if let Ok(pretty) = serde_json::to_string_pretty(&sl_val) {
        println!("{pretty}");
    }
    0
}

fn cmd_uninstall(args: &[String]) -> i32 {
    let mut data_dir_arg: Option<String> = None;
    let mut remove = false;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("uninstall", flag, inline_val) {
                    return 2;
                }
                println!("usage: agy-statusline uninstall [--data-dir DIR] [--remove] [--dry-run]");
                return 0;
            }
            "--data-dir" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) => data_dir_arg = Some(v.to_string()),
                Err(e) => {
                    eprintln!("agy-statusline uninstall: error: {e}");
                    return 2;
                }
            },
            "--remove" => {
                if reject_bool_inline("uninstall", flag, inline_val) {
                    return 2;
                }
                remove = true;
            }
            "--dry-run" => {
                if reject_bool_inline("uninstall", flag, inline_val) {
                    return 2;
                }
                dry_run = true;
            }
            other => {
                eprintln!("agy-statusline uninstall: error: unrecognized argument: {other}");
                return 2;
            }
        }
        i += 1;
    }

    let data_dir = resolve_data_dir(data_dir_arg.as_deref());
    let settings_path = data_dir.join("settings.json");

    let (settings, existed) = match read_settings_strict(&settings_path) {
        Ok(res) => res,
        Err(SettingsError::PermissionDenied(exc)) => {
            eprintln!(
                "Permission denied reading {}: {exc}",
                settings_path.display()
            );
            return 1;
        }
        Err(SettingsError::Io(exc)) => {
            eprintln!("Unable to read {}: {exc}", settings_path.display());
            return 1;
        }
        Err(SettingsError::Malformed(exc)) => {
            eprintln!(
                "Refusing to modify malformed {}: {exc}",
                settings_path.display()
            );
            return 1;
        }
    };

    if !existed || !settings.contains_key("statusLine") {
        println!(
            "No statusLine configuration found in {}.",
            settings_path.display()
        );
        return 0;
    }

    let mut new_settings = settings.clone();
    let desc = if remove {
        new_settings.remove("statusLine");
        "remove statusLine block"
    } else {
        let mut sl = settings
            .get("statusLine")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        sl.insert("enabled".to_string(), Value::Bool(false));
        new_settings.insert("statusLine".to_string(), Value::Object(sl));
        "set statusLine.enabled = false"
    };

    if dry_run {
        println!("Dry run — would {desc} in {}", settings_path.display());
        return 0;
    }

    match atomic_write_json(
        &settings_path,
        &Value::Object(new_settings),
        true,
        Some(0o600),
    ) {
        Ok(bak) => {
            if let Some(b) = bak {
                println!("Backed up settings: {}", b.display());
            }
            println!("Updated {} ({desc}).", settings_path.display());
            0
        }
        Err(e) => {
            eprintln!("Failed writing {}: {e}", settings_path.display());
            1
        }
    }
}

fn cmd_status(args: &[String]) -> i32 {
    let mut data_dir_arg: Option<String> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("status", flag, inline_val) {
                    return 2;
                }
                println!("usage: agy-statusline status [--data-dir DIR] [--json]");
                return 0;
            }
            "--data-dir" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) => data_dir_arg = Some(v.to_string()),
                Err(e) => {
                    eprintln!("agy-statusline status: error: {e}");
                    return 2;
                }
            },
            "--json" => {
                if reject_bool_inline("status", flag, inline_val) {
                    return 2;
                }
                as_json = true;
            }
            other => {
                eprintln!("agy-statusline status: error: unrecognized argument: {other}");
                return 2;
            }
        }
        i += 1;
    }

    let data_dir = resolve_data_dir(data_dir_arg.as_deref());
    let settings_path = data_dir.join("settings.json");
    let legacy_path = data_dir.join("statusline.py");
    let root_dir = skill_root();
    let renderer_path = renderer_binary_path();
    let renderer_resolved = safe_resolve(&renderer_path).unwrap_or_else(|| renderer_path.clone());
    let (cfg_path, cfg, cfg_err) = inspect_config_for_cli(&data_dir, None);

    let mut settings_err: Option<String> = None;
    let mut settings = Map::new();
    let settings_exists: Value = match read_settings_strict(&settings_path) {
        Ok((s, ex)) => {
            settings = s;
            Value::Bool(ex)
        }
        Err(SettingsError::PermissionDenied(exc)) => {
            settings_err = Some(format!("permission denied: {exc}"));
            Value::Null
        }
        Err(e) => {
            settings_err = Some(e.to_string());
            Value::Bool(path_exists_no_follow(&settings_path))
        }
    };

    let sl = settings
        .get("statusLine")
        .and_then(Value::as_object)
        .cloned();
    let cmd_str = sl
        .as_ref()
        .and_then(|m| m.get("command"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut cmd_parse_err: Option<String> = None;
    let mut cmd_path: Option<PathBuf> = None;
    let mut is_direct_exec = true;
    if let Some(ref c) = cmd_str
        && !c.trim().is_empty()
    {
        let (pe, cp, direct) = parse_shell_command(c);
        cmd_parse_err = pe;
        cmd_path = cp.map(|p| resolve_command_path(&p, direct));
        is_direct_exec = direct;
    }

    let cmd_is_file = cmd_path.as_deref().is_some_and(Path::is_file);
    let cmd_resolved = if cmd_is_file {
        cmd_path.as_deref().and_then(safe_resolve)
    } else {
        None
    };
    let cmd_exec = cmd_is_file
        && cmd_path
            .as_deref()
            .is_some_and(|p| !is_direct_exec || is_executable_file(p));
    let legacy_state = legacy_file_state(&legacy_path);

    let pet_cfg = cfg.get("pet").and_then(Value::as_object);
    let pet_env = env::var("AGY_STATUSLINE_PET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let pet_effective = is_pet_enabled(&cfg);
    let pet_report = json!({
        "enabled": pet_bool_field(pet_cfg, "enabled", true),
        "effective_enabled": pet_effective,
        "env_override": pet_env,
        "species": pet_string_field(pet_cfg, "species", "gemini"),
        "style": pet_string_field(pet_cfg, "style", "pixel"),
        "position": pet_string_field(pet_cfg, "position", "above"),
        "align": pet_string_field(pet_cfg, "align", "right"),
        "name": pet_cfg.and_then(|m| m.get("name")).and_then(Value::as_str).unwrap_or(""),
        "show_bubble": pet_bool_field(pet_cfg, "show_bubble", true),
        "animate": pet_bool_field(pet_cfg, "animate", true),
    });

    let quota_info = quota_snapshot_info(&data_dir);
    let points_to_skill = cmd_resolved
        .as_ref()
        .is_some_and(|r| r == &renderer_resolved);
    let config_source = cfg_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "built-in defaults".to_string());

    let report = json!({
        "skill_root": root_dir.display().to_string(),
        "renderer_path": renderer_path.display().to_string(),
        "data_dir": data_dir.display().to_string(),
        "settings_path": settings_path.display().to_string(),
        "settings_exists": settings_exists,
        "settings_error": settings_err,
        "statusLine": sl.as_ref().map(|m| Value::Object(m.clone())).unwrap_or(Value::Null),
        "command_parse_error": cmd_parse_err,
        "command_exists": cmd_is_file,
        "command_executable": cmd_exec,
        "command_resolved": cmd_resolved.as_ref().map(|p| p.display().to_string()),
        "points_to_skill_renderer": points_to_skill,
        "config_source": config_source,
        "config_error": cfg_err,
        "theme": cfg.get("theme").cloned().unwrap_or(Value::Null),
        "left_segments": cfg.get("left_segments").cloned().unwrap_or(Value::Null),
        "right_segments": cfg.get("right_segments").cloned().unwrap_or(Value::Null),
        "pet": pet_report,
        "legacy_file": legacy_state,
        "quota_snapshot": Value::Object(quota_info.clone()),
    });

    if as_json {
        if let Ok(s) = serde_json::to_string_pretty(&report) {
            println!("{s}");
        }
        return 0;
    }

    println!("Skill root       : {}", root_dir.display());
    println!("Renderer         : {}", renderer_path.display());
    println!("Settings         : {}", settings_path.display());
    if let Some(ref err) = settings_err {
        println!("  ERROR          : {err}");
    } else if let Some(ref sl_map) = sl {
        println!(
            "  enabled        : {}",
            sl_map.get("enabled").unwrap_or(&Value::Null)
        );
        println!(
            "  type           : {}",
            sl_map.get("type").unwrap_or(&Value::Null)
        );
        println!(
            "  command        : {}",
            cmd_str.as_deref().unwrap_or("None")
        );
        if let Some(ref pe) = cmd_parse_err {
            println!("  command error  : {pe}");
        }
        println!("  matches skill  : {points_to_skill}");
    } else {
        println!("  statusLine     : (not configured)");
    }
    println!("Config source    : {config_source}");
    if let Some(ref err) = cfg_err {
        println!("  config ERROR   : {err}");
    }
    println!(
        "Theme / Segments : {} | L={} R={}",
        cfg.get("theme")
            .and_then(Value::as_str)
            .unwrap_or("tokyo-night"),
        cfg.get("left_segments").unwrap_or(&Value::Null),
        cfg.get("right_segments").unwrap_or(&Value::Null)
    );
    let pet_state = if pet_effective { "enabled" } else { "disabled" };
    let pet_extra = pet_env
        .as_deref()
        .map(|e| format!(" [AGY_STATUSLINE_PET={e}]"))
        .unwrap_or_default();
    let pet_name = pet_report.get("name").and_then(Value::as_str).unwrap_or("");
    let pet_name_tag = if pet_name.is_empty() {
        String::new()
    } else {
        format!(" name={pet_name:?}")
    };
    println!(
        "Pet              : {pet_state} ({} · {} · {}/{}{pet_name_tag}){pet_extra}",
        pet_report["species"].as_str().unwrap_or("gemini"),
        pet_report["style"].as_str().unwrap_or("pixel"),
        pet_report["align"].as_str().unwrap_or("right"),
        pet_report["position"].as_str().unwrap_or("above"),
    );
    println!("Legacy file      : {legacy_state}");
    if let Some(err) = quota_info.get("error").and_then(Value::as_str) {
        println!("Quota snapshot   : ERROR ({err})");
    } else if quota_info.get("exists").and_then(Value::as_bool) == Some(true) {
        let age_m = quota_info
            .get("age_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            / 60;
        let cnt = quota_info
            .get("bucket_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let p = quota_info.get("path").and_then(Value::as_str).unwrap_or("");
        println!("Quota snapshot   : {p} ({cnt} buckets, {age_m}m ago)");
    } else {
        let p = quota_info.get("path").and_then(Value::as_str).unwrap_or("");
        println!("Quota snapshot   : absent ({p})");
    }
    0
}

struct SmokeOutput {
    code: i32,
    stdout: String,
    stderr: String,
    elapsed_ms: f64,
}

fn kill_process_group(child: &mut std::process::Child) {
    let pgid = child.id() as libc::pid_t;
    if pgid > 0 {
        // SAFETY: child was spawned with `process_group(0)` so `-pgid` targets only its process group.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_smoke_subprocess(
    prog: &str,
    args: &[&str],
    input: &str,
    data_dir: &Path,
    timeout_ms: u64,
) -> Result<SmokeOutput, String> {
    let t0 = Instant::now();
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("AGY_DATA_DIR", data_dir)
        .env("AGY_STATUSLINE_NO_SNAPSHOT", "1")
        .env_remove("AGY_STATUSLINE_DEBUG")
        .process_group(0);

    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let pgid = child.id() as libc::pid_t;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    let _ = thread::spawn(move || {
        let mut s = Vec::new();
        if let Some(p) = stdout_pipe {
            let _ = p.take(MAX_SMOKE_OUTPUT_BYTES).read_to_end(&mut s);
        }
        let _ = out_tx.send(String::from_utf8_lossy(&s).into_owned());
    });
    let _ = thread::spawn(move || {
        let mut s = Vec::new();
        if let Some(p) = stderr_pipe {
            let _ = p.take(MAX_SMOKE_OUTPUT_BYTES).read_to_end(&mut s);
        }
        let _ = err_tx.send(String::from_utf8_lossy(&s).into_owned());
    });

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_process_group(&mut child);
                    return Err(format!("timed out after {timeout_ms}ms"));
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                kill_process_group(&mut child);
                return Err(e.to_string());
            }
        }
    };
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let rem_out = deadline.saturating_duration_since(Instant::now());
    let stdout = match out_rx.recv_timeout(rem_out) {
        Ok(s) => s,
        Err(_) => {
            if pgid > 0 {
                // SAFETY: kill orphaned descendants keeping stdout open.
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
            return Err(format!(
                "timed out waiting for subprocess stdout after {timeout_ms}ms"
            ));
        }
    };
    let rem_err = deadline.saturating_duration_since(Instant::now());
    let stderr = match err_rx.recv_timeout(rem_err) {
        Ok(s) => s,
        Err(_) => {
            if pgid > 0 {
                // SAFETY: kill orphaned descendants keeping stderr open.
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
            return Err(format!(
                "timed out waiting for subprocess stderr after {timeout_ms}ms"
            ));
        }
    };
    Ok(SmokeOutput {
        code: status.code().unwrap_or(-1),
        stdout,
        stderr,
        elapsed_ms,
    })
}

fn cmd_doctor(args: &[String]) -> i32 {
    let mut data_dir_arg: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("doctor", flag, inline_val) {
                    return 2;
                }
                println!("usage: agy-statusline doctor [--data-dir DIR]");
                return 0;
            }
            "--data-dir" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) => data_dir_arg = Some(v.to_string()),
                Err(e) => {
                    eprintln!("agy-statusline doctor: error: {e}");
                    return 2;
                }
            },
            other => {
                eprintln!("agy-statusline doctor: error: unrecognized argument: {other}");
                return 2;
            }
        }
        i += 1;
    }

    let data_dir = resolve_data_dir(data_dir_arg.as_deref());
    let settings_path = data_dir.join("settings.json");
    let legacy_path = data_dir.join("statusline.py");
    let renderer_path = renderer_binary_path();
    let renderer_resolved = safe_resolve(&renderer_path).unwrap_or_else(|| renderer_path.clone());
    let mut failures = 0usize;

    let mut emit = |level: &str, msg: String| {
        if level == "FAIL" {
            failures += 1;
        }
        println!("[{level}] {msg}");
    };

    // 1. Settings JSON
    let mut settings = Map::new();
    let mut settings_loaded = false;
    match read_settings_strict(&settings_path) {
        Ok((s, false)) => {
            emit(
                "FAIL",
                format!(
                    "settings.json not found: {} (run: agy-statusline install)",
                    settings_path.display()
                ),
            );
            settings = s;
        }
        Ok((s, true)) => {
            settings = s;
            settings_loaded = true;
            emit(
                "OK",
                format!("settings.json valid JSON: {}", settings_path.display()),
            );
        }
        Err(SettingsError::PermissionDenied(exc)) => {
            emit(
                "FAIL",
                format!("settings.json unreadable (sandbox/permissions): {exc}"),
            );
        }
        Err(e) => {
            emit("FAIL", format!("settings.json malformed: {e}"));
        }
    }

    // 2. statusLine block & command resolution
    let mut cmd_str: Option<String> = None;
    let mut cmd_path: Option<PathBuf> = None;
    let mut cmd_runnable = false;
    if settings_loaded {
        let sl = settings.get("statusLine").and_then(Value::as_object);
        let Some(sl_map) = sl else {
            emit(
                "FAIL",
                "settings.json missing statusLine block (run: agy-statusline install)".to_string(),
            );
            // Fall through cleanly
            // Use empty block below
            cmd_runnable = false;
            // Continue to check 3
            return finalize_doctor_from_check3(
                &data_dir,
                &legacy_path,
                &renderer_path,
                None,
                None,
                cmd_runnable,
                failures,
            );
        };

        let enabled_ok = sl_map.get("enabled") == Some(&Value::Bool(true));
        let type_ok = sl_map.get("type").and_then(Value::as_str) == Some("command");
        if enabled_ok && type_ok {
            emit(
                "OK",
                format!(
                    "statusLine enabled (type=command, command={})",
                    sl_map.get("command").and_then(Value::as_str).unwrap_or("")
                ),
            );
        } else {
            emit(
                "WARN",
                format!(
                    "statusLine not active (enabled={}, type={})",
                    sl_map.get("enabled").unwrap_or(&Value::Null),
                    sl_map.get("type").unwrap_or(&Value::Null)
                ),
            );
        }

        if let Some(raw_cmd) = sl_map
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cmd_str = Some(raw_cmd.to_string());
            let (parse_err, parsed_path, is_direct) = parse_shell_command(raw_cmd);
            if let Some(err) = parse_err {
                emit("FAIL", format!("statusLine.command invalid: {err}"));
            } else if let Some(raw_p) = parsed_path {
                let p = resolve_command_path(&raw_p, is_direct);
                cmd_path = Some(p.clone());
                if !p.is_file() {
                    emit(
                        "FAIL",
                        format!("statusLine command target is not a file: {}", p.display()),
                    );
                } else if is_direct && !is_executable_file(&p) {
                    emit(
                        "FAIL",
                        format!("statusLine command is not executable: {}", p.display()),
                    );
                } else {
                    cmd_runnable = true;
                    let resolved = safe_resolve(&p);
                    if resolved.as_ref() == Some(&renderer_resolved) {
                        emit(
                            "OK",
                            format!(
                                "statusLine command resolves to skill renderer: {}",
                                renderer_resolved.display()
                            ),
                        );
                    } else {
                        emit(
                            "WARN",
                            format!(
                                "statusLine command resolves to {}, not skill renderer {}",
                                resolved
                                    .as_ref()
                                    .map(|r| r.display().to_string())
                                    .unwrap_or_else(|| "None".to_string()),
                                renderer_resolved.display()
                            ),
                        );
                    }
                }
            } else {
                emit(
                    "FAIL",
                    "statusLine.command invalid: empty target".to_string(),
                );
            }
        } else {
            emit("FAIL", "statusLine.command is empty".to_string());
        }
    }

    finalize_doctor_from_check3(
        &data_dir,
        &legacy_path,
        &renderer_path,
        cmd_str.as_deref(),
        cmd_path.as_deref(),
        cmd_runnable,
        failures,
    )
}

fn finalize_doctor_from_check3(
    data_dir: &Path,
    legacy_path: &Path,
    renderer_path: &Path,
    cmd_str: Option<&str>,
    cmd_path: Option<&Path>,
    cmd_runnable: bool,
    mut failures: usize,
) -> i32 {
    let mut emit = |level: &str, msg: String| {
        if level == "FAIL" {
            failures += 1;
        }
        println!("[{level}] {msg}");
    };

    // 3. Legacy file divergence / broken symlink check
    let legacy_state = legacy_file_state(legacy_path);
    if legacy_state.starts_with("broken_symlink") {
        emit(
            "WARN",
            format!(
                "Broken legacy symlink at {}: {legacy_state}",
                legacy_path.display()
            ),
        );
    } else if legacy_state == "standalone_file" {
        let same_as_cmd = cmd_path.is_some_and(|p| p.is_file() && same_path(p, legacy_path));
        if !same_as_cmd {
            emit(
                "WARN",
                format!(
                    "Unused standalone legacy file still exists: {}",
                    legacy_path.display()
                ),
            );
        }
    }

    // 4. Config file validation
    let (cfg_path, _, cfg_err) = inspect_config_for_cli(data_dir, None);
    if let Some(err) = cfg_err {
        emit("FAIL", err);
    } else if let Some(ref cp) = cfg_path {
        if let Ok(raw) = fs::read_to_string(cp)
            && let Ok(Value::Object(parsed_cfg)) = serde_json::from_str::<Value>(&raw)
        {
            match parsed_cfg.get("theme") {
                None => emit(
                    "OK",
                    format!("Config valid JSON: {} (theme=tokyo-night)", cp.display()),
                ),
                Some(Value::String(raw_theme)) => {
                    let norm_theme = raw_theme.trim().to_ascii_lowercase();
                    if !VALID_THEMES.contains(&norm_theme.as_str()) {
                        emit(
                            "WARN",
                            format!(
                                "Config {}: unknown theme {raw_theme:?}, will fall back to tokyo-night",
                                cp.display()
                            ),
                        );
                    } else {
                        emit(
                            "OK",
                            format!("Config valid JSON: {} (theme={norm_theme})", cp.display()),
                        );
                    }
                }
                Some(other) => {
                    emit(
                        "WARN",
                        format!(
                            "Config {}: theme must be a string (got {}), will fall back to tokyo-night",
                            cp.display(),
                            json_type_name(other)
                        ),
                    );
                }
            }

            if let Some(raw_pet) = parsed_cfg.get("pet")
                && !raw_pet.is_null()
            {
                if let Some(pet_obj) = raw_pet.as_object() {
                    let check_enum =
                        |key: &str, valid: &[&str], emit: &mut dyn FnMut(&str, String)| {
                            if let Some(v) = pet_obj.get(key)
                                && !v.is_null()
                            {
                                let ok = v.as_str().is_some_and(|s| {
                                    valid.contains(&s.trim().to_ascii_lowercase().as_str())
                                });
                                if !ok {
                                    emit(
                                        "WARN",
                                        format!(
                                            "Config {}: unknown pet.{key} {v}, valid: {}",
                                            cp.display(),
                                            valid.join(", ")
                                        ),
                                    );
                                }
                            }
                        };
                    check_enum("species", SPECIES_LIST, &mut emit);
                    check_enum("style", STYLES_LIST, &mut emit);
                    check_enum("position", POSITIONS_LIST, &mut emit);
                    check_enum("align", ALIGNS_LIST, &mut emit);
                } else {
                    emit(
                        "WARN",
                        format!(
                            "Config {}: pet must be an object (got {})",
                            cp.display(),
                            json_type_name(raw_pet)
                        ),
                    );
                }
            }
        }
    } else {
        emit(
            "OK",
            "Config: using built-in defaults (no local config)".to_string(),
        );
    }

    // 5. Live subprocess smoke & latency check (mirrors agy `sh -c` invocation)
    let (prog, smoke_args, smoke_label): (String, Vec<String>, &str) =
        if cmd_runnable && let Some(c) = cmd_str {
            (
                "/bin/sh".to_string(),
                vec!["-c".to_string(), c.to_string()],
                "Renderer smoke",
            )
        } else {
            (
                renderer_path.display().to_string(),
                Vec::new(),
                "Renderer smoke (fallback skill renderer)",
            )
        };
    let arg_refs: Vec<&str> = smoke_args.iter().map(String::as_str).collect();

    let mut sample = scenario_payload("default").unwrap_or_default();
    sample.insert("terminal_width".to_string(), json!(100));
    let payload_str = Value::Object(sample).to_string();

    match run_smoke_subprocess(&prog, &arg_refs, &payload_str, data_dir, DOCTOR_TIMEOUT_MS) {
        Ok(res) => {
            let lines: Vec<&str> = res.stdout.lines().collect();
            if res.code != 0 {
                emit(
                    "FAIL",
                    format!("{smoke_label} exited {}: {}", res.code, res.stderr.trim()),
                );
            } else if !(1..=6).contains(&lines.len()) || !lines.iter().any(|l| !l.trim().is_empty())
            {
                emit(
                    "FAIL",
                    format!(
                        "{smoke_label} expected 1..6 non-empty lines, got {}",
                        lines.len()
                    ),
                );
            } else {
                let mut vis_w = lines.iter().map(|l| display_width(l)).max().unwrap_or(0) as i64;
                let mut line_count = lines.len();
                let mut elapsed_ms = res.elapsed_ms;
                if vis_w > 100 {
                    emit(
                        "FAIL",
                        format!("{smoke_label} width {vis_w} exceeds terminal_width 100"),
                    );
                } else {
                    if elapsed_ms >= 100.0 {
                        match run_smoke_subprocess(
                            &prog,
                            &arg_refs,
                            &payload_str,
                            data_dir,
                            DOCTOR_TIMEOUT_MS,
                        ) {
                            Ok(res2) => {
                                elapsed_ms = res2.elapsed_ms;
                                let lines2: Vec<&str> = res2.stdout.lines().collect();
                                if res2.code != 0
                                    || !(1..=6).contains(&lines2.len())
                                    || !lines2.iter().any(|l| !l.trim().is_empty())
                                {
                                    emit(
                                        "FAIL",
                                        format!(
                                            "{smoke_label} retry failed (rc={}): {}",
                                            res2.code,
                                            res2.stderr.trim()
                                        ),
                                    );
                                    vis_w = -1;
                                } else {
                                    let vis_w2 =
                                        lines2.iter().map(|l| display_width(l)).max().unwrap_or(0)
                                            as i64;
                                    if vis_w2 > 100 {
                                        emit(
                                            "FAIL",
                                            format!(
                                                "{smoke_label} retry width {vis_w2} exceeds 100"
                                            ),
                                        );
                                        vis_w = -1;
                                    } else {
                                        vis_w = vis_w2;
                                        line_count = lines2.len();
                                    }
                                }
                            }
                            Err(err) => {
                                emit("FAIL", format!("{smoke_label} retry failed: {err}"));
                                vis_w = -1;
                            }
                        }
                    }
                    if vis_w >= 0 {
                        emit(
                            "OK",
                            format!(
                                "{smoke_label} passed in {elapsed_ms:.1}ms (width={vis_w}/100, lines={line_count})"
                            ),
                        );
                        if elapsed_ms >= 100.0 {
                            emit(
                                "WARN",
                                format!(
                                    "{smoke_label} steady-state latency high: {elapsed_ms:.1}ms (target < 100ms)"
                                ),
                            );
                        }
                    }
                }
            }
        }
        Err(exc) => {
            emit("FAIL", format!("{smoke_label} execution failed: {exc}"));
        }
    }

    // 6. Quota snapshot contract (agy-stats integration)
    let q = quota_snapshot_info(data_dir);
    if let Some(err) = q.get("error").and_then(Value::as_str) {
        emit(
            "WARN",
            format!("quota_snapshot.json unreadable/invalid: {err}"),
        );
    } else if q.get("exists").and_then(Value::as_bool) == Some(true) {
        let count = q.get("bucket_count").and_then(Value::as_u64).unwrap_or(0);
        let p = q.get("path").and_then(Value::as_str).unwrap_or("");
        if count == 0 {
            emit(
                "WARN",
                format!("quota_snapshot.json has 0 usable buckets ({p})"),
            );
        } else {
            let age_m = q.get("age_seconds").and_then(Value::as_u64).unwrap_or(0) / 60;
            emit(
                "OK",
                format!("quota_snapshot.json ready for agy-stats ({count} buckets, {age_m}m ago)"),
            );
        }
    } else {
        let p = q.get("path").and_then(Value::as_str).unwrap_or("");
        emit("WARN", format!("quota_snapshot.json not created yet ({p})"));
    }

    if failures > 0 { 1 } else { 0 }
}

fn cmd_init_config(args: &[String]) -> i32 {
    let mut force = false;
    for arg in args {
        let (flag, inline_val) = split_flag(arg);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("init-config", flag, inline_val) {
                    return 2;
                }
                println!("usage: agy-statusline init-config [--force]");
                return 0;
            }
            "--force" => {
                if reject_bool_inline("init-config", flag, inline_val) {
                    return 2;
                }
                force = true;
            }
            other => {
                eprintln!("agy-statusline init-config: error: unrecognized argument: {other}");
                return 2;
            }
        }
    }

    let root_dir = skill_root();
    let example = root_dir.join("config.example.json");
    let local = root_dir.join("config.local.json");
    if !example.is_file() {
        eprintln!("Template not found: {}", example.display());
        return 1;
    }
    if path_exists_no_follow(&local) && !force {
        println!(
            "Config already exists: {} (pass --force to overwrite)",
            local.display()
        );
        return 0;
    }
    let content = match fs::read(&example) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("Failed to read template {}: {e}", example.display());
            return 1;
        }
    };
    let mode = fs::metadata(&example)
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o644);
    // `atomic_write_bytes` renames a sibling temp file over `local`, atomically replacing
    // any existing file or symlink (valid or dangling) without following it.
    if let Err(e) = atomic_write_bytes(&local, &content, mode) {
        eprintln!("Failed to write {}: {e}", local.display());
        return 1;
    }
    println!("Created local config: {}", local.display());
    0
}

extern "C" fn handle_demo_signal(_sig: libc::c_int) {
    DEMO_INTERRUPTED.store(true, Ordering::Relaxed);
}

struct DemoSignalGuard {
    prev_int: libc::sigaction,
    prev_term: libc::sigaction,
    installed_int: bool,
    installed_term: bool,
}

impl DemoSignalGuard {
    fn install() -> Self {
        DEMO_INTERRUPTED.store(false, Ordering::Relaxed);
        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        sa.sa_sigaction = handle_demo_signal as *const () as usize;
        sa.sa_flags = 0;
        // SAFETY: `sigemptyset` initializes `sa.sa_mask` to a valid empty signal set.
        unsafe {
            libc::sigemptyset(&mut sa.sa_mask);
        }
        let mut prev_int: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut prev_term: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: `handle_demo_signal` only performs an async-signal-safe atomic store.
        let installed_int = unsafe { libc::sigaction(libc::SIGINT, &sa, &mut prev_int) == 0 };
        let installed_term = unsafe { libc::sigaction(libc::SIGTERM, &sa, &mut prev_term) == 0 };
        Self {
            prev_int,
            prev_term,
            installed_int,
            installed_term,
        }
    }
}

impl Drop for DemoSignalGuard {
    fn drop(&mut self) {
        if self.installed_int {
            // SAFETY: restores previously saved `sigaction`.
            unsafe {
                libc::sigaction(libc::SIGINT, &self.prev_int, std::ptr::null_mut());
            }
        }
        if self.installed_term {
            // SAFETY: restores previously saved `sigaction`.
            unsafe {
                libc::sigaction(libc::SIGTERM, &self.prev_term, std::ptr::null_mut());
            }
        }
    }
}

struct CursorGuard;
impl Drop for CursorGuard {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[?25h");
        let _ = out.flush();
    }
}

fn run_pet_demo(
    species_opt: Option<&str>,
    style_opt: Option<&str>,
    static_mode: bool,
    frames: i64,
    no_color: bool,
    cfg: &Value,
) -> i32 {
    let pet_cfg = cfg.get("pet").and_then(Value::as_object);
    let species_arg = species_opt
        .map(str::to_string)
        .unwrap_or_else(|| pet_string_field(pet_cfg, "species", "gemini"));
    let style_arg = style_opt
        .map(str::to_string)
        .unwrap_or_else(|| pet_string_field(pet_cfg, "style", "pixel"));
    let align_str = pet_string_field(pet_cfg, "align", "right");
    let pal = build_palette(cfg, no_color);
    let term_w = terminal_columns().unwrap_or(80).min(80);

    let mut demo_cfg = cfg.clone();
    let mut demo_pet = pet_cfg.cloned().unwrap_or_default();
    demo_pet.insert("enabled".to_string(), Value::Bool(true));
    demo_pet.insert("style".to_string(), Value::String(style_arg.clone()));
    demo_pet.insert("animate".to_string(), Value::Bool(true));
    if let Some(obj) = demo_cfg.as_object_mut() {
        obj.insert("pet".to_string(), Value::Object(demo_pet));
    }

    if species_arg == "all" {
        let sample = scenario_payload("working").unwrap_or_default();
        for (idx, sp) in SPECIES_LIST.iter().enumerate() {
            if let Some(p) = demo_cfg.get_mut("pet").and_then(Value::as_object_mut) {
                p.insert("species".to_string(), Value::String((*sp).to_string()));
            }
            if idx > 0 {
                println!();
            }
            if style_arg == "inline" {
                println!(
                    "[{sp}]  {}",
                    render_inline_pet(&sample, &demo_cfg, &pal, Some(0.0))
                );
            } else {
                let lines = render_pet_lines(
                    &sample,
                    &demo_cfg,
                    &pal,
                    term_w,
                    Some(term_w.saturating_sub(2)),
                    Some(0.0),
                );
                println!("[{sp} | {style_arg} | {align_str}]");
                println!("{}", lines.join("\n"));
            }
        }
        return 0;
    }

    if let Some(p) = demo_cfg.get_mut("pet").and_then(Value::as_object_mut) {
        p.insert("species".to_string(), Value::String(species_arg.clone()));
    }

    let sleep_payload = json!({"agent_state": "idle", "context_window": {}})
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mood_samples: Vec<(&str, Map<String, Value>)> = vec![
        ("idle", scenario_payload("default").unwrap_or_default()),
        ("working", scenario_payload("working").unwrap_or_default()),
        ("tool_use", scenario_payload("tool-use").unwrap_or_default()),
        ("confirm", scenario_payload("confirm").unwrap_or_default()),
        ("error", scenario_payload("error").unwrap_or_default()),
        ("sleep", sleep_payload),
    ];

    if static_mode || !is_stdout_tty() {
        for (idx, (label, payload)) in mood_samples.iter().enumerate() {
            if idx > 0 {
                println!();
            }
            if style_arg == "inline" {
                let f0 = render_inline_pet(payload, &demo_cfg, &pal, Some(0.0));
                let f1 = render_inline_pet(payload, &demo_cfg, &pal, Some(2.4));
                println!("[{species_arg} · {label}]  {f0}   {f1}");
            } else {
                let lines = render_pet_lines(
                    payload,
                    &demo_cfg,
                    &pal,
                    term_w,
                    Some(term_w.saturating_sub(2)),
                    Some(0.0),
                );
                println!("[{species_arg} · {label}]");
                println!("{}", lines.join("\n"));
            }
        }
        return 0;
    }

    let total_frames = frames.clamp(2, MAX_DEMO_FRAMES) as usize;
    let mut painted_lines = 0usize;
    let _sig_guard = DemoSignalGuard::install();
    let _guard = CursorGuard;
    {
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[?25l");
        let _ = out.flush();
    }

    for step in 0..total_frames {
        if DEMO_INTERRUPTED.load(Ordering::Relaxed) {
            break;
        }
        let (_, payload) = &mood_samples[(step / 4) % mood_samples.len()];
        let now_ts = (step as f64) * 0.45;
        let out_lines = if style_arg == "inline" {
            vec![format!(
                " {}  ({species_arg} · frame {}/{total_frames})",
                render_inline_pet(payload, &demo_cfg, &pal, Some(now_ts)),
                step + 1
            )]
        } else {
            render_pet_lines(
                payload,
                &demo_cfg,
                &pal,
                term_w,
                Some(term_w.saturating_sub(2)),
                Some(now_ts),
            )
        };
        {
            let mut out = io::stdout().lock();
            if painted_lines > 0 {
                let _ = write!(out, "\x1b[{painted_lines}A");
            }
            for ln in &out_lines {
                let _ = writeln!(out, "\r\x1b[2K{ln}");
            }
            let _ = out.flush();
        }
        painted_lines = out_lines.len();
        for _ in 0..10 {
            if DEMO_INTERRUPTED.load(Ordering::Relaxed) {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
    0
}

fn cmd_pet(args: &[String]) -> i32 {
    let mut data_dir_arg: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();

    // Parse leading flags before optional pet sub-action (supports `pet --data-dir DIR toggle`)
    let mut i = 0;
    while i < args.len() {
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "--data-dir" => match take_flag_value(args, &mut i, flag, inline_val) {
                Ok(v) => data_dir_arg = Some(v.to_string()),
                Err(e) => {
                    eprintln!("agy-statusline pet: error: {e}");
                    return 2;
                }
            },
            "-h" | "--help" if rest.is_empty() => {
                if reject_bool_inline("pet", flag, inline_val) {
                    return 2;
                }
                println!(
                    "usage: agy-statusline pet [--data-dir DIR]\n\
                     \x20                         {{on,off,toggle,status,species,style,position,align,name,bubble,animate,demo}} ..."
                );
                return 0;
            }
            _ => {
                rest.extend_from_slice(&args[i..]);
                break;
            }
        }
        i += 1;
    }

    let action = rest.first().map(String::as_str).unwrap_or("status");
    let sub_args = if rest.is_empty() { &[][..] } else { &rest[1..] };

    // Extract shared `--data-dir` from sub_args while keeping subcommand flags
    let mut filtered_sub: Vec<String> = Vec::new();
    let mut j = 0;
    while j < sub_args.len() {
        let (flag, inline_val) = split_flag(&sub_args[j]);
        if flag == "--data-dir" {
            match take_flag_value(sub_args, &mut j, flag, inline_val) {
                Ok(v) => data_dir_arg = Some(v.to_string()),
                Err(e) => {
                    eprintln!("agy-statusline pet {action}: error: {e}");
                    return 2;
                }
            }
        } else {
            filtered_sub.push(sub_args[j].clone());
        }
        j += 1;
    }

    let data_dir = resolve_data_dir(data_dir_arg.as_deref());
    let (cfg_path, cfg, cfg_err) = inspect_config_for_cli(&data_dir, None);
    let pet_cfg = cfg.get("pet").and_then(Value::as_object);

    if action == "status" {
        let mut as_json = false;
        for a in &filtered_sub {
            match a.as_str() {
                "--json" => as_json = true,
                "-h" | "--help" => {
                    println!("usage: agy-statusline pet status [--json] [--data-dir DIR]");
                    return 0;
                }
                other => {
                    eprintln!("agy-statusline pet status: error: unrecognized argument: {other}");
                    return 2;
                }
            }
        }
        if let Some(ref err) = cfg_err {
            eprintln!("Warning: {err} (using defaults)");
        }
        let env_flag = env::var("AGY_STATUSLINE_PET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let effective = is_pet_enabled(&cfg);
        let species = pet_string_field(pet_cfg, "species", "gemini");
        let style = pet_string_field(pet_cfg, "style", "pixel");
        let position = pet_string_field(pet_cfg, "position", "above");
        let align = pet_string_field(pet_cfg, "align", "right");
        let name = pet_cfg
            .and_then(|m| m.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let show_bubble = pet_bool_field(pet_cfg, "show_bubble", true);
        let animate = pet_bool_field(pet_cfg, "animate", true);
        let cfg_source = cfg_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "built-in defaults".to_string());

        let info = json!({
            "enabled": pet_bool_field(pet_cfg, "enabled", true),
            "effective_enabled": effective,
            "env_override": env_flag,
            "species": species,
            "style": style,
            "position": position,
            "align": align,
            "name": name,
            "show_bubble": show_bubble,
            "animate": animate,
            "config_source": cfg_source,
        });

        if as_json {
            if let Ok(s) = serde_json::to_string_pretty(&info) {
                println!("{s}");
            }
            return 0;
        }
        let state_str = if effective { "ON" } else { "OFF" };
        let env_suffix = env_flag
            .as_deref()
            .map(|e| format!(" (AGY_STATUSLINE_PET={e})"))
            .unwrap_or_default();
        let display_name = sanitize_single_line(&name, true);
        println!("Pet status   : {state_str}{env_suffix}");
        println!("Species      : {species}  (choices: gemini, prism)");
        println!("Style        : {style}  (choices: pixel, inline, ascii)");
        println!("Align / Pos  : {align} / {position}  (align: right|left, position: above|below)");
        println!(
            "Name         : {}",
            if display_name.is_empty() {
                "(species default)"
            } else {
                &display_name
            }
        );
        println!("Bubble/Anim  : bubble={show_bubble}  animate={animate}");
        println!("Config       : {cfg_source}");
        return 0;
    }

    if action == "demo" {
        let mut species_opt: Option<String> = None;
        let mut style_opt: Option<String> = None;
        let mut static_mode = false;
        let mut frames = 16i64;
        let mut no_color = false;
        let mut k = 0;
        while k < filtered_sub.len() {
            let (flag, inline_val) = split_flag(&filtered_sub[k]);
            match flag {
                "-h" | "--help" => {
                    if reject_bool_inline("pet demo", flag, inline_val) {
                        return 2;
                    }
                    println!(
                        "usage: agy-statusline pet demo [--species all|gemini|prism] [--style pixel|inline|ascii]\n\
                         \x20                              [--static] [--frames N] [--no-color] [--data-dir DIR]"
                    );
                    return 0;
                }
                "--species" => match take_flag_value(&filtered_sub, &mut k, flag, inline_val) {
                    Ok(v) if v == "all" || SPECIES_LIST.contains(&v) => {
                        species_opt = Some(v.to_string())
                    }
                    Ok(v) => {
                        eprintln!(
                            "agy-statusline pet demo: error: invalid --species choice: {v:?}"
                        );
                        return 2;
                    }
                    Err(e) => {
                        eprintln!("agy-statusline pet demo: error: {e}");
                        return 2;
                    }
                },
                "--style" => match take_flag_value(&filtered_sub, &mut k, flag, inline_val) {
                    Ok(v) if STYLES_LIST.contains(&v) => style_opt = Some(v.to_string()),
                    Ok(v) => {
                        eprintln!("agy-statusline pet demo: error: invalid --style choice: {v:?}");
                        return 2;
                    }
                    Err(e) => {
                        eprintln!("agy-statusline pet demo: error: {e}");
                        return 2;
                    }
                },
                "--static" => {
                    if reject_bool_inline("pet demo", flag, inline_val) {
                        return 2;
                    }
                    static_mode = true;
                }
                "--frames" => match take_flag_value(&filtered_sub, &mut k, flag, inline_val) {
                    Ok(v) => match v.parse::<i64>() {
                        Ok(n) => frames = n,
                        Err(_) => {
                            eprintln!("agy-statusline pet demo: error: invalid int value: {v:?}");
                            return 2;
                        }
                    },
                    Err(e) => {
                        eprintln!("agy-statusline pet demo: error: {e}");
                        return 2;
                    }
                },
                "--no-color" => {
                    if reject_bool_inline("pet demo", flag, inline_val) {
                        return 2;
                    }
                    no_color = true;
                }
                other => {
                    eprintln!("agy-statusline pet demo: error: unrecognized argument: {other}");
                    return 2;
                }
            }
            k += 1;
        }
        return run_pet_demo(
            species_opt.as_deref(),
            style_opt.as_deref(),
            static_mode,
            frames,
            no_color,
            &cfg,
        );
    }

    let mut updates = Map::new();
    match action {
        "on" => {
            if !filtered_sub.is_empty() {
                eprintln!(
                    "agy-statusline pet on: error: unrecognized argument: {}",
                    filtered_sub[0]
                );
                return 2;
            }
            updates.insert("enabled".to_string(), Value::Bool(true));
        }
        "off" => {
            if !filtered_sub.is_empty() {
                eprintln!(
                    "agy-statusline pet off: error: unrecognized argument: {}",
                    filtered_sub[0]
                );
                return 2;
            }
            updates.insert("enabled".to_string(), Value::Bool(false));
        }
        "toggle" => {
            if !filtered_sub.is_empty() {
                eprintln!(
                    "agy-statusline pet toggle: error: unrecognized argument: {}",
                    filtered_sub[0]
                );
                return 2;
            }
            let current = pet_bool_field(pet_cfg, "enabled", true);
            updates.insert("enabled".to_string(), Value::Bool(!current));
        }
        "species" => {
            let Some(v) = filtered_sub.first().map(String::as_str) else {
                eprintln!("agy-statusline pet species: error: missing value (gemini|prism)");
                return 2;
            };
            if filtered_sub.len() > 1 || !SPECIES_LIST.contains(&v) {
                eprintln!("agy-statusline pet species: error: invalid choice: {v:?}");
                return 2;
            }
            updates.insert("species".to_string(), Value::String(v.to_string()));
        }
        "style" => {
            let Some(v) = filtered_sub.first().map(String::as_str) else {
                eprintln!("agy-statusline pet style: error: missing value (pixel|inline|ascii)");
                return 2;
            };
            if filtered_sub.len() > 1 || !STYLES_LIST.contains(&v) {
                eprintln!("agy-statusline pet style: error: invalid choice: {v:?}");
                return 2;
            }
            updates.insert("style".to_string(), Value::String(v.to_string()));
        }
        "position" => {
            let Some(v) = filtered_sub.first().map(String::as_str) else {
                eprintln!("agy-statusline pet position: error: missing value (above|below)");
                return 2;
            };
            if filtered_sub.len() > 1 || !POSITIONS_LIST.contains(&v) {
                eprintln!("agy-statusline pet position: error: invalid choice: {v:?}");
                return 2;
            }
            updates.insert("position".to_string(), Value::String(v.to_string()));
        }
        "align" => {
            let Some(v) = filtered_sub.first().map(String::as_str) else {
                eprintln!("agy-statusline pet align: error: missing value (right|left)");
                return 2;
            };
            if filtered_sub.len() > 1 || !ALIGNS_LIST.contains(&v) {
                eprintln!("agy-statusline pet align: error: invalid choice: {v:?}");
                return 2;
            }
            updates.insert("align".to_string(), Value::String(v.to_string()));
        }
        "name" => {
            let mut clear = false;
            let mut val: Option<String> = None;
            for a in &filtered_sub {
                if a == "--clear" {
                    clear = true;
                } else if a == "-h" || a == "--help" {
                    println!("usage: agy-statusline pet name [VALUE] [--clear] [--data-dir DIR]");
                    return 0;
                } else if a.starts_with('-') {
                    eprintln!("agy-statusline pet name: error: unrecognized argument: {a}");
                    return 2;
                } else if val.is_none() {
                    val = Some(a.clone());
                } else {
                    eprintln!("agy-statusline pet name: error: extra positional argument: {a}");
                    return 2;
                }
            }
            let new_name = if clear {
                String::new()
            } else {
                sanitize_single_line(val.as_deref().unwrap_or(""), true)
            };
            updates.insert("name".to_string(), Value::String(new_name));
        }
        "bubble" => {
            let Some(v) = filtered_sub.first().map(String::as_str) else {
                eprintln!("agy-statusline pet bubble: error: missing value (on|off)");
                return 2;
            };
            if filtered_sub.len() > 1 || !matches!(v, "on" | "off") {
                eprintln!("agy-statusline pet bubble: error: invalid choice: {v:?}");
                return 2;
            }
            updates.insert("show_bubble".to_string(), Value::Bool(v == "on"));
        }
        "animate" => {
            let Some(v) = filtered_sub.first().map(String::as_str) else {
                eprintln!("agy-statusline pet animate: error: missing value (on|off)");
                return 2;
            };
            if filtered_sub.len() > 1 || !matches!(v, "on" | "off") {
                eprintln!("agy-statusline pet animate: error: invalid choice: {v:?}");
                return 2;
            }
            updates.insert("animate".to_string(), Value::Bool(v == "on"));
        }
        other => {
            eprintln!("Unknown pet action: {other}");
            return 2;
        }
    }

    let (target, merged) = match mutate_pet_config(&data_dir, updates) {
        Ok(res) => res,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };

    let new_pet = merged.get("pet").and_then(Value::as_object);
    let state_label = if pet_bool_field(new_pet, "enabled", true) {
        "ON"
    } else {
        "OFF"
    };
    println!(
        "Pet updated: {state_label} ({} · {} · {}/{}) -> {}",
        pet_string_field(new_pet, "species", "gemini"),
        pet_string_field(new_pet, "style", "pixel"),
        pet_string_field(new_pet, "align", "right"),
        pet_string_field(new_pet, "position", "above"),
        target.display()
    );
    if matches!(action, "on" | "off" | "toggle") {
        print_pet_env_notice();
    }
    0
}

fn print_root_help() {
    println!(
        "usage: agy-statusline [render | preview | install | uninstall | status | doctor | init-config | pet]\n\n\
         Fast Rust statusline renderer, animated pixel pet, and management CLI for Antigravity CLI.\n\n\
         When invoked with no arguments (or `render`), reads a JSON payload from stdin and writes\n\
         the rendered statusline to stdout.\n\n\
         Subcommands:\n\
         \x20 render        Hot-path stdin JSON -> ANSI statusline renderer (default when no args)\n\
         \x20 preview       Render mock or debug payloads for visual inspection\n\
         \x20 install       Configure settings.json to use this skill's statusline\n\
         \x20 uninstall     Disable or remove statusLine in settings.json\n\
         \x20 status        Show current installation, config source, and snapshot state\n\
         \x20 doctor        Run health, latency, and integration diagnostics\n\
         \x20 init-config   Create config.local.json from config.example.json\n\
         \x20 pet           Enable, disable, customize, or preview the pixel pet companion"
    );
}

pub fn run_cli(args: &[String]) -> i32 {
    let Some((first, rest)) = args.split_first() else {
        return crate::render::run_hot_path();
    };
    match first.as_str() {
        "-h" | "--help" => {
            print_root_help();
            0
        }
        "render" => {
            if !rest.is_empty() {
                if rest.len() == 1 && matches!(rest[0].as_str(), "-h" | "--help") {
                    println!("usage: agy-statusline render (reads payload JSON from stdin)");
                    return 0;
                }
                eprintln!(
                    "agy-statusline render: error: unexpected argument: {}",
                    rest[0]
                );
                return 2;
            }
            crate::render::run_hot_path()
        }
        "preview" => cmd_preview(rest),
        "install" => cmd_install(rest),
        "uninstall" => cmd_uninstall(rest),
        "status" => cmd_status(rest),
        "doctor" => cmd_doctor(rest),
        "init-config" => cmd_init_config(rest),
        "pet" => cmd_pet(rest),
        other => {
            eprintln!("agy-statusline: error: invalid subcommand: {other:?}");
            eprintln!("Run `agy-statusline --help` for available subcommands.");
            2
        }
    }
}
