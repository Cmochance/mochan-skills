//! Configuration defaults, type-safe deep merge, and per-repo override resolution for `agy-worktree`.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::path_util::{
    entry_matches_repo, home_dir, is_strict_main_repo_in_list, safe_expanduser,
};

pub const VALID_GUARD_MODES: &[&str] = &["active-and-strict", "active-only", "off"];
pub const DEFAULT_MAKE_INSTALL_PATTERN: &str = r"\bmake\s+(?:.*\s)?install\b";

pub fn default_config() -> Value {
    json!({
        "strict_main_repos": [],
        "path_template": "../{repo}-worktree/{repo}-{branch_slug}",
        "branch_slug_separator": "-",
        "default_base_branch": "auto",
        "protected_paths": [],
        "guard": {
            "enabled": true,
            "mode": "active-and-strict",
            "block_install_in_worktree": true,
            "block_no_verify": true,
            "install_command_patterns": [
                DEFAULT_MAKE_INSTALL_PATTERN,
            ],
            "allow_main_paths": [
                ".git/info/exclude",
            ],
        },
        "enter": {
            "auto_pull_main": true,
            "post_create_commands": [],
        },
        "exit": {
            "default_action": "keep",
            "ignored_safe_dirs": [
                "build",
                "dist",
                ".build",
                "target",
                "node_modules",
                ".pytest_cache",
                "__pycache__",
                ".venv",
            ],
            "cleanup_macos_app_bundles": "auto",
            "delete_remote_branch": true,
            "post_merge_commands": [],
        },
        "repos": {},
    })
}

/// Recursively merge `override_val` onto a fresh clone of `base`, preserving defaults
/// against `null` and type mismatches (matching `wt_common.deep_merge`).
pub fn deep_merge(base: &Value, override_val: &Value) -> Value {
    match (base, override_val) {
        (Value::Object(b_map), Value::Object(o_map)) => {
            let mut out = b_map.clone();
            for (k, v) in o_map {
                match out.get(k) {
                    Some(existing) if !existing.is_null() && v.is_null() => continue,
                    Some(existing @ Value::Object(_)) => {
                        if v.is_object() {
                            let merged = deep_merge(existing, v);
                            out.insert(k.clone(), merged);
                        }
                    }
                    Some(Value::Array(_)) => {
                        if v.is_array() {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                    Some(Value::Bool(_)) => {
                        if v.is_boolean() {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                    _ => {
                        out.insert(k.clone(), v.clone());
                    }
                }
            }
            Value::Object(out)
        }
        _ => override_val.clone(),
    }
}

/// Return Antigravity CLI data directory honoring `AGY_DATA_DIR`.
pub fn default_data_dir() -> PathBuf {
    if let Ok(env_val) = env::var("AGY_DATA_DIR") {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            return safe_expanduser(trimmed);
        }
    }
    home_dir().join(".gemini").join("antigravity-cli")
}

/// Return `agy-worktree` config file path honoring `AGY_WORKTREE_CONFIG`.
pub fn default_config_path() -> PathBuf {
    if let Ok(env_val) = env::var("AGY_WORKTREE_CONFIG") {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            return safe_expanduser(trimmed);
        }
    }
    home_dir()
        .join(".gemini")
        .join("config")
        .join("agy-worktree.json")
}

/// Return the root directory of the `agy-worktree` plugin (`<plugin>/bin/<exe>` -> `<plugin>`).
pub fn plugin_root() -> PathBuf {
    if let Ok(ovr) = env::var("AGY_WORKTREE_PLUGIN_ROOT") {
        let trimmed = ovr.trim();
        if !trimmed.is_empty() {
            return safe_expanduser(trimmed);
        }
    }
    if let Ok(exe) = env::current_exe() {
        let resolved = fs::canonicalize(&exe).unwrap_or(exe);
        if let Some(parent) = resolved.parent()
            && let Some(grand) = parent.parent()
        {
            if parent.file_name().is_some_and(|n| n == "bin") {
                return grand.to_path_buf();
            }
            if grand.join("plugin.json").is_file() || grand.join("hooks.json").is_file() {
                return grand.to_path_buf();
            }
        }
        // Fallback during `cargo test` inside `<plugin>/rust/target/...`
        for anc in resolved.ancestors() {
            if anc.join("plugin.json").is_file() && anc.join("hooks.json").is_file() {
                return anc.to_path_buf();
            }
        }
    }
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Strictly load raw user config JSON, returning `(map, existed)` or descriptive error.
pub fn load_raw_config_strict(
    config_path: Option<&Path>,
) -> Result<(Map<String, Value>, bool), String> {
    let target = config_path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_config_path);
    let raw = match fs::read_to_string(&target) {
        Ok(s) => s,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Ok(st) = fs::symlink_metadata(&target)
                && st.file_type().is_symlink()
            {
                return Err(format!(
                    "Config is a dangling symlink: {}",
                    target.display()
                ));
            }
            return Ok((Map::new(), false));
        }
        Err(err) => return Err(format!("{err}")),
    };
    if raw.trim().is_empty() {
        return Err(format!("Config file is empty: {}", target.display()));
    }
    let parsed: Value = serde_json::from_str(&raw).map_err(|exc| exc.to_string())?;
    match parsed {
        Value::Object(map) => Ok((map, true)),
        _ => Err(format!(
            "Config root must be a JSON object: {}",
            target.display()
        )),
    }
}

/// Load merged `agy-worktree` config, returning `(merged_cfg, error_message_or_none)`.
pub fn load_config_checked(config_path: Option<&Path>) -> (Value, Option<String>) {
    let target = config_path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_config_path);
    match load_raw_config_strict(Some(&target)) {
        Ok((raw_cfg, existed)) => {
            let def = default_config();
            if !existed {
                (def, None)
            } else {
                (deep_merge(&def, &Value::Object(raw_cfg)), None)
            }
        }
        Err(exc) => (
            default_config(),
            Some(format!(
                "Invalid or unreadable config {}: {exc}",
                target.display()
            )),
        ),
    }
}

/// Return true if `main_root` matches any entry in `cfg["strict_main_repos"]`.
pub fn is_strict_main_repo(cfg: &Value, main_root: &Path) -> bool {
    let Some(strict_list) = cfg.get("strict_main_repos").and_then(Value::as_array) else {
        return false;
    };
    is_strict_main_repo_in_list(strict_list, main_root)
}

/// Compute effective guard object merging `global_guard` with shorthand & nested repo overrides.
pub fn effective_guard_for_override(
    global_guard: &Value,
    repo_override: &Map<String, Value>,
) -> Value {
    let def_guard = default_config()
        .get("guard")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut eff = if global_guard.is_object() {
        deep_merge(&def_guard, global_guard)
    } else {
        def_guard
    };

    if let Some(eff_map) = eff.as_object_mut() {
        for k in [
            "enabled",
            "mode",
            "allow_main_paths",
            "block_install_in_worktree",
            "install_command_patterns",
        ] {
            if let Some(val) = repo_override.get(k)
                && !val.is_null()
            {
                if matches!(k, "enabled" | "block_install_in_worktree") && !val.is_boolean() {
                    continue;
                }
                if matches!(k, "allow_main_paths" | "install_command_patterns") && !val.is_array() {
                    continue;
                }
                eff_map.insert(k.to_string(), val.clone());
            }
        }
    }

    if let Some(nested_guard) = repo_override.get("guard")
        && nested_guard.is_object()
    {
        eff = deep_merge(&eff, nested_guard);
    }
    eff
}

/// Resolve effective config for a specific repo by merging matching `repos` overrides.
pub fn resolve_repo_config(cfg: &Value, main_root: &Path) -> Value {
    let mut eff = if cfg.is_object() {
        deep_merge(&default_config(), cfg)
    } else {
        default_config()
    };

    let matched_override: Option<Map<String, Value>> = {
        let Some(repos) = eff.get("repos").and_then(Value::as_object) else {
            return eff;
        };
        let mut found = None;
        for (key, val) in repos {
            let Some(ov) = val.as_object() else {
                continue;
            };
            if (key.contains('/') || key.starts_with('~')) && entry_matches_repo(key, main_root) {
                found = Some(ov.clone());
                break;
            }
        }
        if found.is_none() {
            for (key, val) in repos {
                let Some(ov) = val.as_object() else {
                    continue;
                };
                if entry_matches_repo(key, main_root) {
                    found = Some(ov.clone());
                    break;
                }
            }
        }
        found
    };

    let Some(ov) = matched_override else {
        return eff;
    };

    let global_guard = eff.get("guard").cloned().unwrap_or_else(|| json!({}));
    let eff_guard = effective_guard_for_override(&global_guard, &ov);

    if let Some(eff_map) = eff.as_object_mut() {
        for top_key in [
            "path_template",
            "branch_slug_separator",
            "default_base_branch",
            "protected_paths",
        ] {
            if let Some(val) = ov.get(top_key)
                && !val.is_null()
            {
                if top_key == "protected_paths" && !val.is_array() {
                    continue;
                }
                eff_map.insert(top_key.to_string(), val.clone());
            }
        }

        eff_map.insert("guard".to_string(), eff_guard);

        if let Some(enter_map) = eff_map.get_mut("enter").and_then(Value::as_object_mut) {
            for k in ["auto_pull_main", "post_create_commands"] {
                if let Some(val) = ov.get(k)
                    && !val.is_null()
                {
                    enter_map.insert(k.to_string(), val.clone());
                }
            }
        }
        if let Some(exit_map) = eff_map.get_mut("exit").and_then(Value::as_object_mut) {
            for k in [
                "default_action",
                "ignored_safe_dirs",
                "cleanup_macos_app_bundles",
                "delete_remote_branch",
                "post_merge_commands",
            ] {
                if let Some(val) = ov.get(k)
                    && !val.is_null()
                {
                    exit_map.insert(k.to_string(), val.clone());
                }
            }
        }

        for nested in ["enter", "exit"] {
            if let Some(ov_nested) = ov.get(nested)
                && ov_nested.is_object()
                && let Some(cur) = eff_map.get(nested)
            {
                let merged = deep_merge(cur, ov_nested);
                eff_map.insert(nested.to_string(), merged);
            }
        }
    }

    eff
}
