//! Configuration loading, deep merging, theme palettes, and numeric guards.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::fs_util::{default_data_dir, expand_tilde, skill_root};
use crate::text::{RESET, is_valid_sgr};

pub const VALID_THEMES: &[&str] = &["tokyo-night", "minimal", "plain"];

pub fn default_config() -> Value {
    json!({
        "theme": "tokyo-night",
        "no_color": false,
        "separator": " · ",
        "left_segments": ["path", "worktree"],
        "right_segments": ["permission", "model", "context", "cache", "quota"],
        "path": {
            "home_tilde": true,
            "abbreviate_parents": true,
        },
        "worktree": {
            "icon": "⎇",
            "show_dirty": true,
            "label": "branch",
            "auto_detect_from_transcript": true,
            "auto_prefix": "~",
        },
        "cache": {
            "icon": "⚡",
            "style": "percent",
            "hide_when_empty": false,
        },
        "permission": {
            "default_fallback": "default",
        },
        "thresholds": {
            "context_warn_pct": 60,
            "context_critical_pct": 85,
            "context_compact_hint_pct": 0,
            "cache_ok_pct": 70,
            "cache_warn_pct": 30,
            "quota_ok_pct": 50,
            "quota_warn_pct": 20,
            "quota_countdown_below_pct": 20,
        },
        "quota": {
            "filter_by_model": true,
            "write_snapshot": true,
        },
        "layout": {
            "right_margin": 2,
            "min_gap": 2,
        },
        "pet": {
            "enabled": true,
            "species": "gemini",
            "style": "pixel",
            "position": "above",
            "align": "right",
            "name": "",
            "show_bubble": true,
            "animate": true,
        },
        "colors": {},
    })
}

pub fn theme_palette(name: &str) -> HashMap<&'static str, String> {
    let entries: &[(&'static str, &'static str)] = match name {
        "minimal" => &[
            ("reset", RESET),
            ("path", "\x1b[38;5;250m"),
            ("wt_linked", "\x1b[38;5;110m"),
            ("wt_main", "\x1b[38;5;246m"),
            ("sep", "\x1b[38;5;239m"),
            ("model", "\x1b[38;5;248m"),
            ("muted", "\x1b[38;5;242m"),
            ("green", "\x1b[38;5;248m"),
            ("amber", "\x1b[38;5;215m"),
            ("red", "\x1b[38;5;203m"),
            ("sky", "\x1b[38;5;110m"),
            ("teal", "\x1b[38;5;248m"),
            ("yellow", "\x1b[38;5;221m"),
        ],
        "plain" => &[
            ("reset", ""),
            ("path", ""),
            ("wt_linked", ""),
            ("wt_main", ""),
            ("sep", ""),
            ("model", ""),
            ("muted", ""),
            ("green", ""),
            ("amber", ""),
            ("red", ""),
            ("sky", ""),
            ("teal", ""),
            ("yellow", ""),
        ],
        _ => &[
            ("reset", RESET),
            ("path", "\x1b[38;5;111m"),
            ("wt_linked", "\x1b[38;5;79m"),
            ("wt_main", "\x1b[38;5;114m"),
            ("sep", "\x1b[38;5;242m"),
            ("model", "\x1b[38;5;250m"),
            ("muted", "\x1b[38;5;244m"),
            ("green", "\x1b[38;5;114m"),
            ("amber", "\x1b[38;5;215m"),
            ("red", "\x1b[38;5;203m"),
            ("sky", "\x1b[38;5;117m"),
            ("teal", "\x1b[38;5;116m"),
            ("yellow", "\x1b[38;5;221m"),
        ],
    };
    entries
        .iter()
        .map(|(k, v)| (*k, (*v).to_string()))
        .collect()
}

/// Recursively merge `override_obj` onto a fresh clone of `base`.
pub fn deep_merge(base: &Value, override_val: &Value) -> Value {
    match (base, override_val) {
        (Value::Object(b_map), Value::Object(o_map)) => {
            let mut out = b_map.clone();
            for (k, v) in o_map {
                match (out.get(k), v) {
                    (Some(existing @ Value::Object(_)), Value::Object(_)) => {
                        let merged = deep_merge(existing, v);
                        out.insert(k.clone(), merged);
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

/// Resolve the highest-priority existing config file path:
/// `AGY_STATUSLINE_CONFIG` -> `<skill_root>/config.local.json` -> `<data_dir>/statusline.json`.
pub fn resolve_config_path(data_dir: Option<&Path>) -> Option<PathBuf> {
    if let Ok(env_cfg) = env::var("AGY_STATUSLINE_CONFIG") {
        let trimmed = env_cfg.trim();
        if !trimmed.is_empty() {
            let p = expand_tilde(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let local_cfg = skill_root().join("config.local.json");
    if local_cfg.is_file() {
        return Some(local_cfg);
    }
    let d_dir = data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_data_dir);
    let global_cfg = d_dir.join("statusline.json");
    if global_cfg.is_file() {
        return Some(global_cfg);
    }
    None
}

/// Load merged runtime config safely, falling back to built-in defaults on any error.
pub fn load_config(data_dir: Option<&Path>, config_path: Option<&Path>) -> Value {
    let resolved = match config_path {
        Some(p) => Some(p.to_path_buf()),
        None => resolve_config_path(data_dir),
    };
    let Some(target) = resolved else {
        return default_config();
    };
    if let Ok(raw) = fs::read_to_string(&target)
        && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
        && parsed.is_object()
    {
        return deep_merge(&default_config(), &parsed);
    }
    default_config()
}

/// Strictly inspect config for CLI commands: returns `(path, merged_cfg, error)`.
pub fn inspect_config_for_cli(
    data_dir: &Path,
    explicit_path: Option<&Path>,
) -> (Option<PathBuf>, Value, Option<String>) {
    if let Some(p) = explicit_path {
        match fs::read_to_string(p) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(parsed) if parsed.is_object() => (
                    Some(p.to_path_buf()),
                    deep_merge(&default_config(), &parsed),
                    None,
                ),
                Ok(_) => (
                    Some(p.to_path_buf()),
                    default_config(),
                    Some(format!("Config must be a JSON object: {}", p.display())),
                ),
                Err(exc) => (
                    Some(p.to_path_buf()),
                    default_config(),
                    Some(format!("Config malformed JSON ({}): {exc}", p.display())),
                ),
            },
            Err(exc) if exc.kind() == std::io::ErrorKind::NotFound => (
                Some(p.to_path_buf()),
                default_config(),
                Some(format!("Config file not found: {}", p.display())),
            ),
            Err(exc) if exc.kind() == std::io::ErrorKind::PermissionDenied => (
                Some(p.to_path_buf()),
                default_config(),
                Some(format!("Config unreadable (permissions): {exc}")),
            ),
            Err(exc) => (
                Some(p.to_path_buf()),
                default_config(),
                Some(format!("Config inaccessible ({}): {exc}", p.display())),
            ),
        }
    } else {
        if let Ok(env_cfg) = env::var("AGY_STATUSLINE_CONFIG") {
            let trimmed = env_cfg.trim();
            if !trimmed.is_empty() {
                let p = expand_tilde(trimmed);
                return inspect_config_for_cli(data_dir, Some(&p));
            }
        }
        for cand in [
            skill_root().join("config.local.json"),
            data_dir.join("statusline.json"),
        ] {
            match fs::symlink_metadata(&cand) {
                Ok(st) => {
                    if st.file_type().is_symlink() && !cand.exists() {
                        return (
                            Some(cand.clone()),
                            default_config(),
                            Some(format!("Config is a dangling symlink: {}", cand.display())),
                        );
                    }
                    return inspect_config_for_cli(data_dir, Some(&cand));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    return (
                        Some(cand),
                        default_config(),
                        Some(format!("Config unreadable (permissions): {e}")),
                    );
                }
                Err(e) => {
                    return (
                        Some(cand.clone()),
                        default_config(),
                        Some(format!("Config inaccessible ({}): {e}", cand.display())),
                    );
                }
            }
        }
        (None, default_config(), None)
    }
}

/// Convert an integer 256-color index (`0..=255`) or validated SGR escape string into a color code.
pub fn normalize_color(val: &Value) -> Option<String> {
    match val {
        Value::Number(n) => {
            // Match Python: only integer indices 0..=255 (not floats)
            if let Some(i) = n.as_i64()
                && (0..=255).contains(&i)
            {
                return Some(format!("\x1b[38;5;{i}m"));
            }
            None
        }
        Value::String(s) if is_valid_sgr(s) => Some(s.clone()),
        _ => None,
    }
}

pub fn build_palette(cfg: &Value, no_color: bool) -> HashMap<&'static str, String> {
    let env_no_color = env::var("NO_COLOR").is_ok_and(|v| !v.is_empty());
    let theme_name = cfg
        .get("theme")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "tokyo-night".to_string());
    let cfg_no_color = cfg
        .get("no_color")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if no_color || env_no_color || cfg_no_color || theme_name == "plain" {
        return theme_palette("plain");
    }

    let mut pal = theme_palette(&theme_name);
    if let Some(overrides) = cfg.get("colors").and_then(Value::as_object) {
        for (k, v) in overrides {
            if k != "reset"
                && let Some(slot) = pal.get_mut(k.as_str())
                && let Some(norm) = normalize_color(v)
            {
                *slot = norm;
            }
        }
    }
    pal
}

/// Safely read `<data_dir>/settings.json`, returning an empty object on any error.
pub fn load_settings(data_dir: Option<&Path>) -> Map<String, Value> {
    let d_dir = data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_data_dir);
    let settings_path = d_dir.join("settings.json");
    if let Ok(raw) = fs::read_to_string(settings_path)
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw)
    {
        return map;
    }
    Map::new()
}

/// Return finite f64 if `val` is a JSON number (never boolean).
pub fn as_finite_f64(val: Option<&Value>) -> Option<f64> {
    match val {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

pub fn num_cfg(mapping: Option<&Value>, key: &str, default: f64) -> f64 {
    mapping
        .and_then(Value::as_object)
        .and_then(|m| as_finite_f64(m.get(key)))
        .unwrap_or(default)
}

pub fn truthy_json(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}
