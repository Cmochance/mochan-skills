//! Zero-subprocess hot-path statusline renderer, debug dumper, and quota snapshot writer.

use std::collections::HashMap;
use std::env;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::config::{
    as_finite_f64, build_palette, load_config, load_settings, num_cfg, truthy_json,
};
use crate::fs_util::{
    atomic_write_private, collapse_home, default_data_dir, expand_tilde, terminal_columns,
    utc_now_iso,
};
use crate::pet::{is_pet_enabled, render_inline_pet, render_pet_lines};
use crate::text::{
    display_width, percent_decode, sanitize_single_line, shorten_path, strip_ansi_csi,
    truncate_left_ellipsis,
};
use crate::worktree::{detect_worktree_detail, extract_str};

pub const DEFAULT_DEBUG_DUMP_PATH: &str = "/tmp/agy-statusline-debug.json";
const MAX_STDIN_BYTES: usize = 8 * 1024 * 1024;

const PERMISSION_KEYS: &[&str] = &[
    "cycle_mode",
    "mode",
    "agent_mode",
    "agentMode",
    "permission_mode",
    "permissionMode",
    "approval_mode",
    "approvalMode",
    "execution_mode",
    "executionMode",
    "tool_permission",
    "toolPermission",
    "permissions",
];

const DEFAULT_STR_KEYS: &[&str] = &["display_name", "name", "mode", "level", "preset", "id"];

pub fn normalize_home(path_str: &str, enabled: bool) -> String {
    if !enabled {
        return path_str.to_string();
    }
    collapse_home(Path::new(path_str))
}

pub fn resolve_project_dir(data: &Map<String, Value>) -> String {
    let ws = data.get("workspace").and_then(Value::as_object);
    let candidates = [
        ws.and_then(|w| w.get("current_dir")),
        ws.and_then(|w| w.get("project_dir")),
        data.get("cwd"),
        data.get("folder"),
    ];
    for cand in candidates.into_iter().flatten() {
        if let Value::String(s) = cand {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                if let Some(after_scheme) = trimmed.strip_prefix("file://") {
                    let stripped = if let Some(rest) = after_scheme.strip_prefix("localhost/") {
                        format!("/{rest}")
                    } else {
                        after_scheme.to_string()
                    };
                    return percent_decode(&stripped);
                }
                return trimmed.to_string();
            }
        }
    }
    env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn format_permission(
    data: &Map<String, Value>,
    settings: &Map<String, Value>,
    cfg: &Value,
    pal: &HashMap<&'static str, String>,
) -> String {
    let mut perm = String::new();
    for key in PERMISSION_KEYS {
        if let Some(val) = data.get(*key)
            && !val.is_null()
        {
            perm = extract_str(Some(val), DEFAULT_STR_KEYS);
            if !perm.is_empty() {
                break;
            }
        }
    }

    if perm.is_empty() {
        perm = extract_str(settings.get("agentMode"), DEFAULT_STR_KEYS);
        if perm.is_empty() {
            perm = extract_str(settings.get("toolPermission"), DEFAULT_STR_KEYS);
        }
    }

    if perm.is_empty() {
        let sandbox_on = match data.get("sandbox") {
            Some(Value::Bool(true)) => true,
            Some(Value::Object(m)) => truthy_json(m.get("enabled")),
            _ => false,
        };
        if sandbox_on {
            perm = "sandbox".to_string();
        } else {
            let fallback = cfg
                .get("permission")
                .and_then(Value::as_object)
                .and_then(|m| m.get("default_fallback"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|s| sanitize_single_line(s, true))
                .unwrap_or_else(|| "default".to_string());
            perm = if fallback.is_empty() {
                "default".to_string()
            } else {
                fallback
            };
        }
    }

    let lower = perm.to_ascii_lowercase();
    let color =
        if lower.contains("auto") || lower.contains("always-proceed") || lower.contains("bypass") {
            &pal["amber"]
        } else if lower.contains("plan") || lower.contains("best-of-n") {
            &pal["sky"]
        } else if lower.contains("accept-edits") {
            &pal["yellow"]
        } else {
            &pal["green"]
        };
    format!("{color}{perm}{}", pal["reset"])
}

pub fn resolve_model_name(data: &Map<String, Value>, settings: &Map<String, Value>) -> String {
    let raw_model = data.get("model");
    let mut name = extract_str(raw_model, &["display_name", "name", "id"]);
    if !name.is_empty() {
        if let Some(Value::Object(m)) = raw_model {
            let effort = extract_str(m.get("effort"), DEFAULT_STR_KEYS);
            if !effort.is_empty()
                && !name
                    .to_ascii_lowercase()
                    .contains(&effort.to_ascii_lowercase())
            {
                name = format!("{name} ({effort})");
            }
        }
        return name;
    }
    let fallback = extract_str(settings.get("model"), DEFAULT_STR_KEYS);
    if fallback.is_empty() {
        "--".to_string()
    } else {
        fallback
    }
}

pub fn format_countdown(seconds: Option<&Value>) -> String {
    let Some(val) = as_finite_f64(seconds) else {
        return String::new();
    };
    let secs = val as i64;
    if secs <= 0 {
        return String::new();
    }
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hours = rem / 3600;
    let mins = (rem % 3600) / 60;
    if days > 0 {
        if hours > 0 {
            format!("{days}d{hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("{hours}h{mins}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{}m", mins.max(1))
    }
}

pub fn format_tokens(val: f64) -> String {
    if !val.is_finite() || val <= 0.0 {
        return "0".to_string();
    }
    if val >= 1_000_000.0 {
        if val.fract() == 0.0 && val <= (i64::MAX as f64) {
            let n_int = val as i64;
            if n_int % 1_048_576 == 0 {
                return format!("{}M", n_int / 1_048_576);
            }
            if n_int % 1_000_000 == 0 {
                return format!("{}M", n_int / 1_000_000);
            }
        }
        let s = format!("{:.1}M", val / 1_000_000.0);
        return s.replace(".0M", "M");
    }
    if val >= 999_500.0 {
        return "1M".to_string();
    }
    if val >= 100_000.0 {
        return format!("{}k", (val / 1_000.0).round_ties_even() as i64);
    }
    if val >= 1_000.0 {
        let s = format!("{:.1}k", val / 1_000.0);
        return s.replace(".0k", "k");
    }
    format!("{}", val.round_ties_even() as i64)
}

pub fn format_context_window(
    data: &Map<String, Value>,
    cfg: &Value,
    pal: &HashMap<&'static str, String>,
) -> String {
    let Some(cw) = data.get("context_window").and_then(Value::as_object) else {
        return format!("{}--{}", pal["muted"], pal["reset"]);
    };

    let mut total = 0.0f64;
    for key in ["context_window_size", "max_tokens", "limit", "window_size"] {
        if let Some(val) = as_finite_f64(cw.get(key))
            && val > 0.0
        {
            total = val;
            break;
        }
    }
    if total <= 0.0 {
        return format!("{}--{}", pal["muted"], pal["reset"]);
    }

    let mut used: Option<f64> = None;
    for key in ["used_tokens", "current_tokens"] {
        if let Some(val) = as_finite_f64(cw.get(key)) {
            used = Some(val.max(0.0));
            break;
        }
    }

    let used_pct_opt = as_finite_f64(cw.get("used_percentage"));
    if used.is_none()
        && let Some(cu) = cw.get("current_usage").and_then(Value::as_object)
    {
        if let Some(tt) = as_finite_f64(cu.get("total_tokens")) {
            used = Some(tt.max(0.0));
        } else {
            let raw_in = as_finite_f64(cu.get("input_tokens"));
            let raw_create = as_finite_f64(cu.get("cache_creation_input_tokens"))
                .or_else(|| as_finite_f64(cu.get("cache_creation_tokens")));
            let raw_read = as_finite_f64(cu.get("cache_read_input_tokens"))
                .or_else(|| as_finite_f64(cu.get("cache_read_tokens")));

            let mut part_sum = 0.0;
            let mut has_part = false;
            for v in [raw_in, raw_create, raw_read].into_iter().flatten() {
                part_sum += v.max(0.0);
                has_part = true;
            }
            if has_part && (part_sum > 0.0 || used_pct_opt.is_none_or(|p| p <= 0.0)) {
                used = Some(part_sum);
            }
        }
    }

    if used.is_none()
        && let Some(up) = used_pct_opt
    {
        used = Some((total * up.max(0.0) / 100.0).round_ties_even());
    }
    if used.is_none()
        && let Some(rp) = as_finite_f64(cw.get("remaining_percentage"))
    {
        used = Some((total * (100.0 - rp).max(0.0) / 100.0).round_ties_even());
    }

    let Some(used_val) = used else {
        return format!("{}--{}", pal["muted"], pal["reset"]);
    };
    let used_val = used_val.max(0.0);

    let thresholds = cfg.get("thresholds");
    let warn_pct = num_cfg(thresholds, "context_warn_pct", 60.0);
    let crit_pct = num_cfg(thresholds, "context_critical_pct", 85.0);
    let compact_hint_pct = num_cfg(thresholds, "context_compact_hint_pct", 0.0);
    let pct = used_pct_opt.unwrap_or_else(|| (used_val / total) * 100.0);
    let color = if pct >= crit_pct {
        &pal["red"]
    } else if pct >= warn_pct {
        &pal["amber"]
    } else {
        &pal["teal"]
    };
    let compact_hint = if compact_hint_pct > 0.0 && pct >= compact_hint_pct {
        " ✂"
    } else {
        ""
    };
    format!(
        "{color}{}/{}{compact_hint}{}",
        format_tokens(used_val),
        format_tokens(total),
        pal["reset"]
    )
}

pub fn extract_cache_usage(data: &Map<String, Value>) -> Option<(i64, Option<f64>, Option<f64>)> {
    let cw = data.get("context_window").and_then(Value::as_object)?;
    if let Some(cu) = cw.get("current_usage").and_then(Value::as_object) {
        let raw_read = as_finite_f64(cu.get("cache_read_input_tokens"))
            .or_else(|| as_finite_f64(cu.get("cache_read_tokens")));
        let raw_create = as_finite_f64(cu.get("cache_creation_input_tokens"))
            .or_else(|| as_finite_f64(cu.get("cache_creation_tokens")));
        let raw_in = as_finite_f64(cu.get("input_tokens"));

        if raw_read.is_some() || raw_in.is_some() || raw_create.is_some() {
            let read_val = raw_read.map_or(0.0, |v| v.max(0.0));
            let create_val = raw_create.map_or(0.0, |v| v.max(0.0));
            let in_val = raw_in.map_or(0.0, |v| v.max(0.0));
            let total_in = in_val + create_val + read_val;
            if total_in > 0.0 {
                let pct = ((read_val / total_in) * 100.0)
                    .clamp(0.0, 100.0)
                    .round_ties_even() as i64;
                return Some((pct, Some(read_val), Some(total_in)));
            }
        }
    }

    if let Some(direct_pct) = as_finite_f64(cw.get("cache_hit_percentage")) {
        let pct = direct_pct.clamp(0.0, 100.0).round_ties_even() as i64;
        return Some((pct, None, None));
    }
    None
}

pub fn format_cache_hit(
    data: &Map<String, Value>,
    cfg: &Value,
    pal: &HashMap<&'static str, String>,
) -> String {
    let cache_cfg = cfg.get("cache").and_then(Value::as_object);
    let icon = match cache_cfg.and_then(|m| m.get("icon")) {
        Some(Value::String(s)) => sanitize_single_line(s, false),
        _ => "⚡".to_string(),
    };
    let style = cache_cfg
        .and_then(|m| m.get("style"))
        .and_then(Value::as_str)
        .unwrap_or("percent")
        .trim()
        .to_ascii_lowercase();
    let hide_empty = cache_cfg
        .and_then(|m| m.get("hide_when_empty"))
        .map(|v| truthy_json(Some(v)))
        .unwrap_or(false);

    let Some((pct, read_val, _)) = extract_cache_usage(data) else {
        if hide_empty {
            return String::new();
        }
        return format!("{}{icon}--{}", pal["muted"], pal["reset"]);
    };

    let thresholds = cfg.get("thresholds");
    let ok_pct = num_cfg(thresholds, "cache_ok_pct", 70.0);
    let warn_pct = num_cfg(thresholds, "cache_warn_pct", 30.0);
    let color = if (pct as f64) >= ok_pct {
        &pal["green"]
    } else if (pct as f64) >= warn_pct {
        &pal["amber"]
    } else {
        &pal["muted"]
    };

    let body = if style == "tokens"
        && let Some(rv) = read_val
    {
        format!("{icon}{}", format_tokens(rv))
    } else if style == "both"
        && let Some(rv) = read_val
    {
        format!("{icon}{pct}%({})", format_tokens(rv))
    } else {
        format!("{icon}{pct}%")
    };
    format!("{color}{body}{}", pal["reset"])
}

pub fn extract_pct(bucket: &Map<String, Value>) -> Option<i64> {
    if let Some(frac) = as_finite_f64(bucket.get("remaining_fraction")) {
        return Some((frac.clamp(0.0, 1.0) * 100.0).round_ties_even() as i64);
    }
    if let Some(pct) = as_finite_f64(bucket.get("remaining_percentage")) {
        return Some(pct.clamp(0.0, 100.0).round_ties_even() as i64);
    }
    None
}

pub fn extract_amount(bucket: &Map<String, Value>) -> Option<f64> {
    as_finite_f64(bucket.get("remaining_amount"))
}

fn is_usable_bucket(val: &Value) -> bool {
    let Some(map) = val.as_object() else {
        return false;
    };
    if map.get("disabled") == Some(&Value::Bool(true)) {
        return false;
    }
    extract_pct(map).is_some() || extract_amount(map).is_some()
}

pub fn parse_quota_buckets(quota: Option<&Value>) -> Vec<(String, &Map<String, Value>)> {
    let mut buckets = Vec::new();
    match quota {
        Some(v @ Value::Object(map)) => {
            if is_usable_bucket(v) {
                return vec![(String::new(), map)];
            }
            for (k, val) in map {
                if is_usable_bucket(val)
                    && let Some(inner) = val.as_object()
                {
                    buckets.push((sanitize_single_line(k, true), inner));
                }
            }
        }
        Some(Value::Array(arr)) => {
            for item in arr {
                if is_usable_bucket(item)
                    && let Some(inner) = item.as_object()
                {
                    let name = extract_str(Some(item), &["name", "id", "bucket"]);
                    buckets.push((name, inner));
                }
            }
        }
        _ => {}
    }
    buckets
}

fn bucket_label(name: &str) -> String {
    let clean = sanitize_single_line(name, true);
    let lower = clean.to_ascii_lowercase();
    if lower.contains("argon") {
        return "argon".to_string();
    }
    if lower.contains("5h") {
        return "5h".to_string();
    }
    if lower.contains("weekly") || lower.contains("7d") {
        return "7d".to_string();
    }
    clean
}

fn bucket_sort_key(name: &str) -> (u8, String) {
    let lower = name.to_ascii_lowercase();
    let rank = if lower.contains("argon") {
        2
    } else if lower.contains("5h") {
        0
    } else if lower.contains("weekly") || lower.contains("7d") {
        1
    } else {
        3
    };
    (rank, lower)
}

fn color_for_pct<'a>(pct: i64, cfg: &Value, pal: &'a HashMap<&'static str, String>) -> &'a str {
    let thresholds = cfg.get("thresholds");
    let ok_pct = num_cfg(thresholds, "quota_ok_pct", 50.0);
    let warn_pct = num_cfg(thresholds, "quota_warn_pct", 20.0);
    if (pct as f64) >= ok_pct {
        &pal["green"]
    } else if (pct as f64) >= warn_pct {
        &pal["amber"]
    } else {
        &pal["red"]
    }
}

fn format_amount_value(val: f64) -> String {
    if val.fract() == 0.0 && val <= (i64::MAX as f64) && val >= (i64::MIN as f64) {
        return format!("{}", val as i64);
    }
    let s = format!("{val:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

pub fn format_quota_or_credits(
    data: &Map<String, Value>,
    model_name: &str,
    cfg: &Value,
    pal: &HashMap<&'static str, String>,
) -> String {
    let quota_cfg = cfg.get("quota").and_then(Value::as_object);
    let filter_by_model = quota_cfg
        .and_then(|m| m.get("filter_by_model"))
        .map(|v| truthy_json(Some(v)))
        .unwrap_or(true);
    let countdown_below = num_cfg(cfg.get("thresholds"), "quota_countdown_below_pct", 20.0);
    let sep_text = match cfg.get("separator") {
        Some(Value::String(s)) => sanitize_single_line(s, false),
        _ => " · ".to_string(),
    };

    let mut buckets = parse_quota_buckets(data.get("quota"));
    if !buckets.is_empty() {
        if filter_by_model && buckets.len() > 1 && !model_name.is_empty() && model_name != "--" {
            let m_lower = model_name.to_ascii_lowercase();
            let is_3p = ["claude", "opus", "sonnet", "gpt", "3p"]
                .iter()
                .any(|tok| m_lower.contains(tok));
            let target = if is_3p { "3p" } else { "gemini" };
            let filtered: Vec<_> = buckets
                .iter()
                .filter(|(n, _)| n.to_ascii_lowercase().contains(target))
                .cloned()
                .collect();
            if !filtered.is_empty() {
                buckets = filtered;
            }
        }
        buckets.sort_by_key(|a| bucket_sort_key(&a.0));

        let mut pcts: Vec<i64> = Vec::new();
        let mut amount_exhausted = false;
        let mut parts: Vec<String> = Vec::new();
        let single = buckets.len() == 1;

        for (name, bucket) in buckets {
            if let Some(pct) = extract_pct(bucket) {
                pcts.push(pct);
                let countdown = if (pct as f64) <= countdown_below {
                    format_countdown(bucket.get("reset_in_seconds"))
                } else {
                    String::new()
                };
                let cd_suffix = if countdown.is_empty() {
                    String::new()
                } else {
                    format!("({countdown})")
                };
                if single {
                    parts.push(format!("{pct}%{cd_suffix}"));
                } else {
                    let lbl = bucket_label(&name);
                    let prefix = if lbl.is_empty() {
                        String::new()
                    } else {
                        format!("{lbl} ")
                    };
                    parts.push(format!("{prefix}{pct}%{cd_suffix}"));
                }
                continue;
            }

            if let Some(amt) = extract_amount(bucket) {
                if amt <= 0.0 {
                    amount_exhausted = true;
                }
                let amt_str = format_amount_value(amt.max(0.0));
                let countdown = if amt <= 0.0 {
                    format_countdown(bucket.get("reset_in_seconds"))
                } else {
                    String::new()
                };
                let cd_suffix = if countdown.is_empty() {
                    String::new()
                } else {
                    format!("({countdown})")
                };
                let lbl = bucket_label(&name);
                if single && lbl.is_empty() {
                    parts.push(format!("{amt_str}{cd_suffix}"));
                } else {
                    let prefix = if lbl.is_empty() {
                        String::new()
                    } else {
                        format!("{lbl} ")
                    };
                    parts.push(format!("{prefix}{amt_str}{cd_suffix}"));
                }
            }
        }

        if !parts.is_empty() {
            let color: &str = if amount_exhausted {
                &pal["red"]
            } else if let Some(&min_p) = pcts.iter().min() {
                color_for_pct(min_p, cfg, pal)
            } else {
                &pal["green"]
            };
            let inner_sep = format!("{}{sep_text}{color}", pal["sep"]);
            return format!("{color}{}{}", parts.join(&inner_sep), pal["reset"]);
        }
    }

    for key in ["credits", "ai_credits", "g1_credits"] {
        let Some(mut val) = data.get(key) else {
            continue;
        };
        if val.is_null() {
            continue;
        }
        if let Some(obj) = val.as_object() {
            for inner_k in ["remaining", "available", "balance", "amount", "value"] {
                if let Some(inner_v) = obj.get(inner_k)
                    && !inner_v.is_null()
                {
                    val = inner_v;
                    break;
                }
            }
        }
        if let Some(num_val) = as_finite_f64(Some(val)) {
            if num_val <= 0.0 {
                return format!("{}AI: Out of credits{}", pal["red"], pal["reset"]);
            }
            return format!(
                "{}AI: {}{}",
                pal["green"],
                format_amount_value(num_val),
                pal["reset"]
            );
        }
        if let Value::String(s_raw) = val {
            let s = sanitize_single_line(s_raw, true);
            if !s.is_empty() {
                if s == "0" || s.to_ascii_lowercase().contains("out of credits") {
                    return format!("{}AI: Out of credits{}", pal["red"], pal["reset"]);
                }
                return format!("{}AI: {s}{}", pal["green"], pal["reset"]);
            }
        }
    }

    format!("{}--{}", pal["muted"], pal["reset"])
}

fn style_separator(raw_sep: Option<&Value>, pal: &HashMap<&'static str, String>) -> String {
    let text = match raw_sep {
        Some(Value::String(s)) => sanitize_single_line(s, false),
        _ => " · ".to_string(),
    };
    let core = text.trim_matches(' ');
    if core.is_empty() {
        return text;
    }
    let lead_len = text.len() - text.trim_start_matches(' ').len();
    let trail_len = text.len() - text.trim_end_matches(' ').len();
    let lead = &text[..lead_len];
    let trail = if trail_len > 0 {
        &text[text.len() - trail_len..]
    } else {
        ""
    };
    format!("{lead}{}{core}{}{trail}", pal["sep"], pal["reset"])
}

fn parse_segment_order(raw: Option<&Value>, default: &[&str]) -> Vec<String> {
    if let Some(Value::Array(arr)) = raw {
        return arr
            .iter()
            .map(|v| match v {
                Value::String(s) => s.trim().to_ascii_lowercase(),
                other => other.to_string().trim().to_ascii_lowercase(),
            })
            .collect();
    }
    default.iter().map(|s| (*s).to_string()).collect()
}

fn build_left(
    data: &Map<String, Value>,
    cfg: &Value,
    pal: &HashMap<&'static str, String>,
    avail_left: usize,
    data_dir: Option<&Path>,
) -> String {
    if avail_left == 0 {
        return String::new();
    }
    let order = parse_segment_order(cfg.get("left_segments"), &["path", "worktree"]);
    let show_path = order.iter().any(|s| s == "path");
    let show_wt = order.iter().any(|s| s == "worktree");
    if !show_path && !show_wt {
        return String::new();
    }

    let raw_dir = resolve_project_dir(data);
    let path_cfg = cfg.get("path").and_then(Value::as_object);
    let wt_cfg = cfg.get("worktree").and_then(Value::as_object);

    let home_tilde = path_cfg
        .and_then(|m| m.get("home_tilde"))
        .map(|v| truthy_json(Some(v)))
        .unwrap_or(true);
    let abbreviate_parents = path_cfg
        .and_then(|m| m.get("abbreviate_parents"))
        .map(|v| truthy_json(Some(v)))
        .unwrap_or(true);
    let path_display = sanitize_single_line(&normalize_home(&raw_dir, home_tilde), true);

    let wt_icon = match wt_cfg.and_then(|m| m.get("icon")) {
        Some(Value::String(s)) => sanitize_single_line(s, false),
        _ => "⎇".to_string(),
    };
    let wt_prefix = if wt_icon.is_empty() {
        String::new()
    } else {
        format!("{wt_icon} ")
    };
    let wt_prefix_w = display_width(&wt_prefix);

    let mut wt_name = String::new();
    let mut dirty_suffix = "";
    let mut wt_color = pal["wt_main"].as_str();

    if show_wt {
        let detail = detect_worktree_detail(data, &raw_dir, cfg, data_dir);
        wt_name = detail.label;
        if !wt_name.is_empty() && detail.is_auto_detected {
            let auto_pfx = match wt_cfg.and_then(|m| m.get("auto_prefix")) {
                Some(Value::String(s)) => sanitize_single_line(s, false),
                _ => "~".to_string(),
            };
            wt_name = format!("{auto_pfx}{wt_name}");
        }
        let show_dirty = wt_cfg
            .and_then(|m| m.get("show_dirty"))
            .map(|v| truthy_json(Some(v)))
            .unwrap_or(true);
        let vcs_dirty = data
            .get("vcs")
            .and_then(Value::as_object)
            .is_some_and(|v| truthy_json(v.get("dirty")));
        if show_dirty && !detail.is_session_override && vcs_dirty {
            dirty_suffix = "*";
        }
        wt_color = if detail.is_linked {
            pal["wt_linked"].as_str()
        } else {
            pal["wt_main"].as_str()
        };
    }

    if show_path && !show_wt {
        if path_display.is_empty() {
            return String::new();
        }
        let short_path = shorten_path(&path_display, avail_left, abbreviate_parents);
        return format!("{}{short_path}{}", pal["path"], pal["reset"]);
    }

    if show_wt && !show_path {
        if wt_name.is_empty() {
            return String::new();
        }
        let wt_full = format!("{wt_prefix}{wt_name}{dirty_suffix}");
        if display_width(&wt_full) <= avail_left {
            return format!("{wt_color}{wt_full}{}", pal["reset"]);
        }
        let overhead = wt_prefix_w + dirty_suffix.len();
        if avail_left > overhead {
            let wt_short = truncate_left_ellipsis(&wt_name, avail_left - overhead);
            return format!(
                "{wt_color}{wt_prefix}{wt_short}{dirty_suffix}{}",
                pal["reset"]
            );
        }
        let clipped = truncate_left_ellipsis(&wt_full, avail_left);
        return format!("{wt_color}{clipped}{}", pal["reset"]);
    }

    // Both path and worktree enabled
    let mut wt_segment = if !wt_name.is_empty() {
        format!(
            " {wt_color}{wt_prefix}{wt_name}{dirty_suffix}{}",
            pal["reset"]
        )
    } else {
        String::new()
    };
    let wt_w = display_width(&wt_segment);

    let short_path = if !wt_name.is_empty() && avail_left < wt_w + 3 {
        let overhead = 1 + wt_prefix_w + dirty_suffix.len();
        if avail_left >= overhead + 3 {
            let max_path_w = (avail_left / 2).max(2).min(avail_left - overhead - 1);
            let sp = shorten_path(&path_display, max_path_w, abbreviate_parents);
            let sp_w = display_width(&sp);
            if avail_left > sp_w + overhead {
                let wt_short = truncate_left_ellipsis(&wt_name, avail_left - sp_w - overhead);
                wt_segment = format!(
                    " {wt_color}{wt_prefix}{wt_short}{dirty_suffix}{}",
                    pal["reset"]
                );
                sp
            } else {
                wt_segment.clear();
                shorten_path(&path_display, avail_left, abbreviate_parents)
            }
        } else {
            wt_segment.clear();
            shorten_path(&path_display, avail_left, abbreviate_parents)
        }
    } else {
        let max_path_w = avail_left.saturating_sub(wt_w).max(1);
        shorten_path(&path_display, max_path_w, abbreviate_parents)
    };

    let path_segment = if short_path.is_empty() {
        String::new()
    } else {
        format!("{}{short_path}{}", pal["path"], pal["reset"])
    };
    if path_segment.is_empty() {
        return wt_segment.trim_start().to_string();
    }
    let wt_idx = order.iter().position(|s| s == "worktree").unwrap_or(1);
    let path_idx = order.iter().position(|s| s == "path").unwrap_or(0);
    if wt_idx < path_idx && !wt_segment.is_empty() {
        format!("{} {path_segment}", wt_segment.trim_start())
    } else {
        format!("{path_segment}{wt_segment}")
    }
}

fn build_right(
    data: &Map<String, Value>,
    settings: &Map<String, Value>,
    cfg: &Value,
    pal: &HashMap<&'static str, String>,
) -> String {
    let order = parse_segment_order(
        cfg.get("right_segments"),
        &["permission", "model", "context", "cache", "quota"],
    );
    if order.is_empty() {
        return String::new();
    }
    let model_name = resolve_model_name(data, settings);
    let mut parts = Vec::with_capacity(order.len());
    for seg in &order {
        match seg.as_str() {
            "permission" => parts.push(format_permission(data, settings, cfg, pal)),
            "model" => parts.push(format!("{}{model_name}{}", pal["model"], pal["reset"])),
            "context" => parts.push(format_context_window(data, cfg, pal)),
            "cache" => {
                let s = format_cache_hit(data, cfg, pal);
                if !s.is_empty() {
                    parts.push(s);
                }
            }
            "quota" => parts.push(format_quota_or_credits(data, &model_name, cfg, pal)),
            _ => {}
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    let sep = style_separator(cfg.get("separator"), pal);
    parts.join(&sep)
}

pub const MAX_TERMINAL_WIDTH: usize = 4096;
const MAX_LAYOUT_SPACING: usize = 1000;

pub fn resolve_terminal_width(data: &Map<String, Value>) -> usize {
    let mut term_width: i64 = 0;
    if let Some(raw_w) = data.get("terminal_width") {
        if let Some(n) = as_finite_f64(Some(raw_w)) {
            term_width = n as i64;
        } else if let Value::String(s) = raw_w
            && let Ok(n) = s.trim().parse::<i64>()
        {
            term_width = n;
        }
    }
    if term_width <= 0
        && let Ok(cols_env) = env::var("COLUMNS")
        && let Ok(n) = cols_env.trim().parse::<i64>()
    {
        term_width = n;
    }
    if term_width <= 0
        && let Some(cols) = terminal_columns()
    {
        term_width = cols as i64;
    }
    if term_width > 0 {
        (term_width as usize).min(MAX_TERMINAL_WIDTH)
    } else {
        100
    }
}

fn compose_status_bar(
    left: &str,
    mut right: String,
    pal: &HashMap<&'static str, String>,
    term_width: usize,
    target_width: usize,
    min_gap: usize,
) -> String {
    let mut right_w = display_width(&right);
    if left.is_empty() && right.is_empty() {
        return String::new();
    }
    if right.is_empty() {
        let left_w = display_width(left);
        if left_w > term_width {
            let plain_left = truncate_left_ellipsis(&strip_ansi_csi(left), term_width);
            return format!("{}{plain_left}{}", pal["path"], pal["reset"]);
        }
        return format!("{left}{}", pal["reset"]);
    }
    if left.is_empty() {
        if right_w > term_width {
            let plain_right = truncate_left_ellipsis(&strip_ansi_csi(&right), term_width);
            return format!("{}{plain_right}{}", pal["model"], pal["reset"]);
        }
        let pad = " ".repeat(target_width.saturating_sub(right_w));
        return format!("{pad}{right}{}", pal["reset"]);
    }

    let left_w = display_width(left);
    if left_w.saturating_add(2) > term_width {
        let plain_left = truncate_left_ellipsis(&strip_ansi_csi(left), term_width);
        return format!("{}{plain_left}{}", pal["path"], pal["reset"]);
    }

    if left_w.saturating_add(min_gap).saturating_add(right_w) > term_width {
        let eff_gap = if term_width > left_w.saturating_add(min_gap) {
            min_gap
        } else {
            1
        };
        let max_right = term_width.saturating_sub(left_w.saturating_add(eff_gap));
        let clipped = truncate_left_ellipsis(&strip_ansi_csi(&right), max_right);
        right = format!("{}{clipped}{}", pal["model"], pal["reset"]);
        right_w = display_width(&right);
    }

    let mut gap_len = min_gap.max(target_width.saturating_sub(left_w.saturating_add(right_w)));
    if left_w.saturating_add(gap_len).saturating_add(right_w) > term_width {
        gap_len = term_width
            .saturating_sub(left_w.saturating_add(right_w))
            .max(1);
    }
    format!("{left}{}{right}{}", " ".repeat(gap_len), pal["reset"])
}

#[derive(Default)]
pub struct RenderOptions<'a> {
    pub config: Option<&'a Value>,
    pub settings: Option<&'a Map<String, Value>>,
    pub data_dir: Option<&'a Path>,
    pub no_color: bool,
    pub no_pet: bool,
    pub now: Option<f64>,
}

/// Render the statusline (and optional multi-line/inline pixel pet).
pub fn render(data: &Map<String, Value>, opts: RenderOptions<'_>) -> String {
    let owned_cfg;
    let cfg = match opts.config {
        Some(c) => c,
        None => {
            owned_cfg = load_config(opts.data_dir, None);
            &owned_cfg
        }
    };
    let owned_settings;
    let active_settings = match opts.settings {
        Some(s) => s,
        None => {
            owned_settings = load_settings(opts.data_dir);
            &owned_settings
        }
    };
    let pal = build_palette(cfg, opts.no_color);

    let mut right = build_right(data, active_settings, cfg, &pal);
    let term_width = resolve_terminal_width(data);

    let layout_cfg = cfg.get("layout");
    let right_margin =
        (num_cfg(layout_cfg, "right_margin", 2.0).max(0.0) as usize).min(MAX_LAYOUT_SPACING);
    let min_gap =
        ((num_cfg(layout_cfg, "min_gap", 2.0) as i64).clamp(1, MAX_LAYOUT_SPACING as i64)) as usize;
    let target_width = if term_width >= 20 {
        term_width.min(term_width.saturating_sub(right_margin).max(20))
    } else {
        term_width.max(1)
    };

    let pet_on = !opts.no_pet && is_pet_enabled(cfg);
    let pet_cfg = cfg.get("pet").and_then(Value::as_object);
    let pet_style = pet_cfg
        .and_then(|m| m.get("style"))
        .and_then(Value::as_str)
        .unwrap_or("pixel")
        .trim()
        .to_ascii_lowercase();
    let pet_pos = pet_cfg
        .and_then(|m| m.get("position"))
        .and_then(Value::as_str)
        .unwrap_or("above")
        .trim()
        .to_ascii_lowercase();
    let pet_align = pet_cfg
        .and_then(|m| m.get("align"))
        .and_then(Value::as_str)
        .unwrap_or("right")
        .trim()
        .to_ascii_lowercase();

    let mut inline_pet = String::new();
    if pet_on && pet_style == "inline" && term_width >= 16 {
        let cand_pet = render_inline_pet(data, cfg, &pal, opts.now);
        let cand_w = display_width(&cand_pet);
        if pet_align == "right" {
            if !right.is_empty() {
                if display_width(&right) + 2 + cand_w <= target_width {
                    right = format!("{right}  {cand_pet}");
                }
            } else if cand_w <= target_width {
                right = cand_pet;
            }
        } else {
            inline_pet = cand_pet;
        }
    }

    let right_w = display_width(&right);
    let raw_avail_left = if !right.is_empty() {
        let rem = target_width.saturating_sub(min_gap.saturating_add(right_w));
        if rem == 0 && term_width >= 3 { 1 } else { rem }
    } else {
        target_width
    };

    let mut avail_left = raw_avail_left;
    let mut attach_left_pet = String::new();
    if !inline_pet.is_empty() {
        let cand_w = display_width(&inline_pet);
        let has_left_segs = match cfg.get("left_segments") {
            Some(Value::Array(arr)) => !arr.is_empty(),
            _ => true,
        };
        if has_left_segs && raw_avail_left >= cand_w + 3 {
            attach_left_pet = inline_pet;
            avail_left = raw_avail_left - cand_w - 1;
        } else if !has_left_segs && cand_w <= raw_avail_left {
            attach_left_pet = inline_pet;
        }
    }

    let mut left = build_left(data, cfg, &pal, avail_left, opts.data_dir);
    if !attach_left_pet.is_empty() {
        left = if left.is_empty() {
            attach_left_pet
        } else {
            format!("{attach_left_pet} {left}")
        };
    }

    let bar_line = compose_status_bar(&left, right, &pal, term_width, target_width, min_gap);

    if pet_on && pet_style != "inline" {
        let pet_lines = render_pet_lines(data, cfg, &pal, term_width, Some(target_width), opts.now);
        if !pet_lines.is_empty() {
            if bar_line.is_empty() {
                return pet_lines.join("\n");
            }
            if pet_pos == "below" {
                let mut all = Vec::with_capacity(1 + pet_lines.len());
                all.push(bar_line);
                all.extend(pet_lines);
                return all.join("\n");
            }
            let mut all = Vec::with_capacity(1 + pet_lines.len());
            all.extend(pet_lines);
            all.push(bar_line);
            return all.join("\n");
        }
    }

    bar_line
}

pub fn write_debug_dump(raw: &str) {
    let Ok(flag_raw) = env::var("AGY_STATUSLINE_DEBUG") else {
        return;
    };
    let flag = flag_raw.trim();
    if flag.is_empty() || matches!(flag.to_ascii_lowercase().as_str(), "0" | "false" | "no") {
        return;
    }
    let dest = if matches!(flag.to_ascii_lowercase().as_str(), "1" | "true" | "yes") {
        PathBuf::from(DEFAULT_DEBUG_DUMP_PATH)
    } else {
        expand_tilde(flag)
    };
    let _ = atomic_write_private(&dest, raw);
}

pub fn write_quota_snapshot(data: &Map<String, Value>, data_dir: Option<&Path>, cfg: &Value) {
    let Some(raw_quota) = data.get("quota") else {
        return;
    };
    if parse_quota_buckets(Some(raw_quota)).is_empty() {
        return;
    }
    if let Ok(no_snap) = env::var("AGY_STATUSLINE_NO_SNAPSHOT")
        && matches!(
            no_snap.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    {
        return;
    }
    if cfg
        .get("quota")
        .and_then(Value::as_object)
        .and_then(|q| q.get("write_snapshot"))
        == Some(&Value::Bool(false))
    {
        return;
    }
    let d_dir = data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_data_dir);
    let snap_path = d_dir.join("cache").join("quota_snapshot.json");
    let payload = json!({
        "updated_at": utc_now_iso(),
        "quota": raw_quota,
    });
    let _ = atomic_write_private(&snap_path, &payload.to_string());
}

/// Hot-path entrypoint invoked directly by `agy` (zero args or `render`).
pub fn run_hot_path() -> i32 {
    let mut raw_bytes = Vec::new();
    let _ = io::stdin()
        .take((MAX_STDIN_BYTES + 1) as u64)
        .read_to_end(&mut raw_bytes);
    let raw = if raw_bytes.len() <= MAX_STDIN_BYTES {
        String::from_utf8_lossy(&raw_bytes).into_owned()
    } else {
        String::new()
    };

    write_debug_dump(&raw);

    let data = if raw.trim().is_empty() {
        Map::new()
    } else {
        match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        }
    };

    let d_dir = default_data_dir();
    let cfg = load_config(Some(&d_dir), None);
    write_quota_snapshot(&data, Some(&d_dir), &cfg);
    let rendered = render(
        &data,
        RenderOptions {
            config: Some(&cfg),
            settings: None,
            data_dir: Some(&d_dir),
            no_color: false,
            no_pet: false,
            now: None,
        },
    );

    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{rendered}");
    let _ = out.flush();
    0
}
