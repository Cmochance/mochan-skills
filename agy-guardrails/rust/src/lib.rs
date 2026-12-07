pub mod commit_secrets;
pub mod config_protection;
pub(crate) mod diff_scanner;
pub(crate) mod git_scan;
pub(crate) mod shell;

use std::env;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

pub const MAX_STDIN_BYTES: usize = 1024 * 1024;

pub const WRITE_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "write_to_file",
    "replace_file_content",
    "multi_replace_file_content",
];

fn env_truthy(key: &str) -> bool {
    env::var(key).is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Core testable PreToolUse evaluator returning `(allowed, reason)`.
pub fn evaluate_payload(payload: &Map<String, Value>) -> (bool, String) {
    if env_truthy("AGY_GUARDRAILS_DISABLED") {
        return (true, String::new());
    }

    let Some(tc) = payload.get("toolCall").and_then(Value::as_object) else {
        return (true, String::new());
    };
    let tool_name = tc
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let args = tc.get("args").and_then(Value::as_object);
    let cwd = resolve_cwd(payload);

    if WRITE_TOOLS.contains(&tool_name) {
        if env_truthy("AGY_ALLOW_CONFIG_EDIT") {
            return (true, String::new());
        }
        if let Some(arg_map) = args {
            let paths = config_protection::extract_target_paths(arg_map, &cwd);
            for p in paths {
                let (ok, reason) = config_protection::check_protected_config_write(&p);
                if !ok {
                    return (false, reason);
                }
            }
        }
        return (true, String::new());
    }

    if tool_name == "run_command"
        && let Some(cmd) = args.and_then(|a| {
            a.get("CommandLine")
                .or_else(|| a.get("command"))
                .and_then(Value::as_str)
        })
    {
        if !env_truthy("AGY_ALLOW_CONFIG_EDIT") {
            let (ok_cfg, reason_cfg) = config_protection::check_shell_config_mutation(cmd, &cwd);
            if !ok_cfg {
                return (false, reason_cfg);
            }
        }
        if !env_truthy("AGY_ALLOW_COMMIT_SECRETS") {
            let (ok_sec, reason_sec) = commit_secrets::check_git_commit_command(cmd, &cwd);
            if !ok_sec {
                return (false, reason_sec);
            }
        }
    }

    (true, String::new())
}

fn resolve_cwd(payload: &Map<String, Value>) -> PathBuf {
    if let Some(s) = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(s);
    }
    if let Some(first) = payload
        .get("workspacePaths")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(first);
    }
    env::current_dir().unwrap_or_else(|_| Path::new("/").to_path_buf())
}
