//! Lexical absolute path validation, `config_mode.json` adoption enforcement,
//! order-independent per-host global target IDs, and read-only / read-write config loading.

pub use crate::config_types::*;

#[cfg(unix)]
use crate::hash::sha256_hex;
#[cfg(unix)]
use crate::path_guard::{
    LeafObservation, MAX_CONFIG_FILE_BYTES, VerifiedDir, observe_utf8_in_dir, observe_utf8_leaf,
    write_private_atomic,
};
#[cfg(unix)]
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::collections::BTreeSet;
#[cfg(unix)]
use std::path::PathBuf;
use std::path::{Component, Path};

#[cfg(unix)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigModeRecord {
    adopted_local_config: bool,
    #[serde(default)]
    config_path: String,
}

/// Validates that `raw` is a clean lexical absolute path with zero control chars, `.`, or `..`.
pub fn validate_clean_abs_path(raw: &str) -> Result<&Path, &'static str> {
    if raw.is_empty() || raw.bytes().any(|b| b < 0x20 || b == 0x7f) || raw.contains('\\') {
        return Err("config_invalid");
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err("config_invalid");
    }
    if raw.split('/').any(|seg| seg == "." || seg == "..") {
        return Err("config_invalid");
    }
    if path
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err("config_invalid");
    }
    Ok(path)
}

#[cfg(unix)]
pub(crate) fn expand_tilde(raw: &str, home_dir: &Path) -> Result<PathBuf, &'static str> {
    if raw.is_empty() || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("config_invalid");
    }
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        if rest.is_empty() {
            return Err("config_invalid");
        }
        let mut s = home_dir.to_string_lossy().to_string();
        if !s.ends_with('/') {
            s.push('/');
        }
        s.push_str(rest);
        s
    } else {
        raw.to_string()
    };
    Ok(validate_clean_abs_path(&expanded)?.to_path_buf())
}

#[cfg(unix)]
fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

#[cfg(unix)]
fn validate_recipient(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    let Some(name) = trimmed.strip_prefix("bot:") else {
        return Err("config_invalid");
    };
    if name.is_empty() || name.len() > 64 {
        return Err("config_invalid");
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err("config_invalid");
    };
    if !first.is_ascii_alphanumeric()
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err("config_invalid");
    }
    Ok(trimmed.to_string())
}

#[cfg(unix)]
fn validate_repo_id(id: &str) -> Result<(), &'static str> {
    if id.is_empty() || id.len() > 64 || id == "global" {
        return Err("config_invalid");
    }
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return Err("config_invalid");
    };
    if (!first.is_ascii_lowercase() && !first.is_ascii_digit())
        || !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
    {
        return Err("config_invalid");
    }
    Ok(())
}

#[cfg(unix)]
fn validate_global_target(
    target: &Path,
    home_dir: &Path,
    config_path: &Path,
    state_dir: &Path,
) -> Result<PathBuf, &'static str> {
    let rel = target
        .strip_prefix(home_dir)
        .map_err(|_| "config_invalid")?;
    if rel.components().count() < 2 {
        return Err("config_invalid");
    }
    let fname = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("config_invalid")?;
    if fname != "AGENTS.md" && fname != "CLAUDE.md" {
        return Err("config_invalid");
    }
    let parent = target.parent().ok_or("config_invalid")?;
    if paths_overlap(parent, config_path) || paths_overlap(parent, state_dir) {
        return Err("config_invalid");
    }
    Ok(parent.to_path_buf())
}

/// Derives a deterministic, list-order-independent `(id, host_label)` pair for a global rule path.
///
/// The 5 standard host paths map to fixed semantic IDs (`agents`, `gemini`, `codex`, `claude`,
/// `opencode`). Any other whitelisted custom path maps to `custom-<stem>-<sha8>`.
#[cfg(unix)]
pub fn derive_global_target_id(
    abs_path: &Path,
    home_dir: &Path,
) -> Result<(String, String), &'static str> {
    let rel = abs_path
        .strip_prefix(home_dir)
        .map_err(|_| "config_invalid")?;
    if rel.components().count() < 2 {
        return Err("config_invalid");
    }

    let fixed = match rel.to_str() {
        Some(".agents/AGENTS.md") => Some("agents"),
        Some(".gemini/config/AGENTS.md") => Some("gemini"),
        Some(".codex/AGENTS.md") => Some("codex"),
        Some(".claude/CLAUDE.md") => Some("claude"),
        Some(".config/opencode/AGENTS.md") => Some("opencode"),
        _ => None,
    };
    if let Some(name) = fixed {
        return Ok((name.to_string(), name.to_string()));
    }

    let raw_parent = rel
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut normalized = String::with_capacity(raw_parent.len());
    let mut prev_dash = false;
    for ch in raw_parent.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '_' {
            normalized.push(lower);
            prev_dash = false;
        } else if !prev_dash {
            normalized.push('-');
            prev_dash = true;
        }
    }
    let trimmed = normalized.trim_matches(['-', '_']);
    let mut stem = if trimmed.is_empty()
        || !trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    {
        format!("g{trimmed}")
    } else {
        trimmed.to_string()
    };
    if stem.len() > 24 {
        stem.truncate(24);
        let cleaned = stem.trim_end_matches(['-', '_']).to_string();
        stem = if cleaned.is_empty() {
            "g".to_string()
        } else {
            cleaned
        };
    }

    let rel_str = rel.to_string_lossy();
    let digest = sha256_hex(rel_str.as_bytes());
    let sha8 = &digest[..8];
    let id = format!("custom-{stem}-{sha8}");
    Ok((id.clone(), id))
}

#[cfg(unix)]
fn check_adopted_local_config(state_root: &VerifiedDir) -> Result<bool, &'static str> {
    match observe_utf8_in_dir(state_root, b"config_mode.json", MAX_CONFIG_FILE_BYTES) {
        LeafObservation::Missing { .. } => Ok(false),
        LeafObservation::Rejected(_) => Err("config_invalid"),
        LeafObservation::Valid(f) => {
            let rec: ConfigModeRecord =
                serde_json::from_str(&f.text).map_err(|_| "config_invalid")?;
            Ok(rec.adopted_local_config)
        }
    }
}

#[cfg(unix)]
pub(crate) fn record_adopted_local_config(
    state_root: &VerifiedDir,
    config_path: &Path,
) -> Result<(), &'static str> {
    let rec = ConfigModeRecord {
        adopted_local_config: true,
        config_path: config_path.to_string_lossy().to_string(),
    };
    let bytes = serde_json::to_vec_pretty(&rec).map_err(|_| "state_write_failed")?;
    write_private_atomic(state_root, "config_mode.json", &bytes).map_err(|_| "state_write_failed")
}

/// Pure read-only configuration loader used by `launchd install --dry-run` and `launchd status`.
/// Never creates `state_dir` and never writes `config_mode.json`.
#[cfg(unix)]
pub fn load_effective_config_readonly(
    req: &ProbeRequest,
    state_root_opt: Option<&VerifiedDir>,
    home_dir: &Path,
    state_dir: &Path,
) -> Result<(EffectiveConfig, PathBuf, bool), (&'static str, String)> {
    let cfg_path_str = if req.config_path.trim().is_empty() {
        format!(
            "{}/.config/agents-sync/config.local.json",
            home_dir.to_string_lossy().trim_end_matches('/')
        )
    } else {
        req.config_path.trim().to_string()
    };
    let cfg_path = validate_clean_abs_path(&cfg_path_str)
        .map_err(|c| (c, "invalid configPath".to_string()))?
        .to_path_buf();
    if paths_overlap(&cfg_path, state_dir) {
        return Err(("config_invalid", "configPath overlaps stateDir".to_string()));
    }

    let adopted = if let Some(sr) = state_root_opt {
        check_adopted_local_config(sr).map_err(|c| (c, "corrupt config_mode.json".to_string()))?
    } else {
        match VerifiedDir::open_existing(state_dir) {
            Ok(sr) => check_adopted_local_config(&sr)
                .map_err(|c| (c, "corrupt config_mode.json".to_string()))?,
            Err("not_found") => false,
            Err(code) => {
                return Err(("state_dir_invalid", format!("stateDir rejected: {code}")));
            }
        }
    };

    let local_cfg = match observe_utf8_leaf(&cfg_path, MAX_CONFIG_FILE_BYTES) {
        LeafObservation::Missing { .. } => {
            if req.explicit_config_path || adopted {
                return Err((
                    "config_invalid",
                    "local config missing after adoption or explicit override".to_string(),
                ));
            }
            None
        }
        LeafObservation::Rejected(code) => {
            return Err(("config_invalid", format!("config file rejected: {code}")));
        }
        LeafObservation::Valid(file) => {
            let raw_val: serde_json::Value = serde_json::from_str(&file.text)
                .map_err(|e| ("config_invalid", format!("invalid config JSON: {e}")))?;
            let Some(obj) = raw_val.as_object() else {
                return Err((
                    "config_invalid",
                    "config root must be a JSON object".to_string(),
                ));
            };
            if let Some(gg) = obj.get("global_group")
                && !gg.is_null()
                && !gg.is_object()
            {
                return Err((
                    "config_invalid",
                    "global_group must be a JSON object".to_string(),
                ));
            }
            let parsed: LocalSyncConfig = serde_json::from_value(raw_val)
                .map_err(|e| ("config_invalid", format!("invalid config JSON: {e}")))?;
            Some(parsed)
        }
    };

    let eff = build_effective_config(req, local_cfg.as_ref(), home_dir, &cfg_path, state_dir)?;
    Ok((eff, cfg_path, local_cfg.is_some()))
}

#[cfg(unix)]
pub fn load_effective_config(
    req: &ProbeRequest,
    state_root: &VerifiedDir,
    home_dir: &Path,
    state_dir: &Path,
) -> Result<EffectiveConfig, (&'static str, String)> {
    let (eff, cfg_path, has_local_cfg) =
        load_effective_config_readonly(req, Some(state_root), home_dir, state_dir)?;
    if has_local_cfg {
        record_adopted_local_config(state_root, &cfg_path)
            .map_err(|c| (c, "failed to persist config_mode.json".to_string()))?;
    }
    Ok(eff)
}

#[cfg(unix)]
fn build_effective_config(
    req: &ProbeRequest,
    local_cfg: Option<&LocalSyncConfig>,
    home_dir: &Path,
    cfg_path: &Path,
    state_dir: &Path,
) -> Result<EffectiveConfig, (&'static str, String)> {
    let raw_recipient = if !req.curator_recipient.trim().is_empty() {
        req.curator_recipient.trim()
    } else {
        local_cfg
            .and_then(|c| c.curator_recipient.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("bot:curator")
    };
    let curator_recipient = validate_recipient(raw_recipient)
        .map_err(|c| (c, "invalid curator recipient".to_string()))?;

    let (g_enabled, g_subject, g_project, raw_targets) = match local_cfg {
        None => (
            true,
            "[agents-sync] Sync global AGENTS.md rules".to_string(),
            "global-rules".to_string(),
            DEFAULT_GLOBAL_TARGETS
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
        ),
        Some(cfg) => match &cfg.global_group {
            None => (false, String::new(), "global-rules".to_string(), Vec::new()),
            Some(g) => {
                let targets = match &g.targets {
                    Some(v) => v.clone(),
                    None if g.enabled => DEFAULT_GLOBAL_TARGETS
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    None => Vec::new(),
                };
                if g.enabled && targets.is_empty() {
                    return Err((
                        "config_invalid",
                        "enabled global_group requires non-empty targets".to_string(),
                    ));
                }
                let subj = if g.subject.trim().is_empty() {
                    "[agents-sync] Sync global AGENTS.md rules".to_string()
                } else {
                    g.subject.trim().to_string()
                };
                let proj = if g.project.trim().is_empty() {
                    "global-rules".to_string()
                } else {
                    g.project.trim().to_string()
                };
                (g.enabled, subj, proj, targets)
            }
        },
    };

    let mut targets = Vec::with_capacity(raw_targets.len());
    let mut target_parents = Vec::with_capacity(raw_targets.len());
    let mut seen_targets = BTreeSet::new();
    let mut seen_ids = BTreeSet::new();
    for raw in &raw_targets {
        let abs = expand_tilde(raw.trim(), home_dir)
            .map_err(|c| (c, format!("invalid global target path: {raw}")))?;
        let parent = validate_global_target(&abs, home_dir, cfg_path, state_dir)
            .map_err(|c| (c, format!("global target rejected by whitelist: {raw}")))?;
        if !seen_targets.insert(abs.clone()) {
            return Err(("config_invalid", format!("duplicate global target: {raw}")));
        }
        let (id, host_label) = derive_global_target_id(&abs, home_dir)
            .map_err(|c| (c, format!("failed deriving global target id: {raw}")))?;
        if !seen_ids.insert(id.clone()) {
            return Err((
                "config_invalid",
                format!("duplicate global target id '{id}' for: {raw}"),
            ));
        }
        targets.push(EffectiveGlobalTarget {
            unit_id: format!("global-{id}"),
            id,
            host_label,
            path: abs,
            subject: g_subject.clone(),
            project: g_project.clone(),
        });
        target_parents.push(parent);
    }

    let quiet_period_secs = local_cfg
        .and_then(|c| c.quiet_period_secs)
        .unwrap_or(DEFAULT_QUIET_PERIOD_SECS);
    if quiet_period_secs > MAX_QUIET_PERIOD_SECS {
        return Err((
            "config_invalid",
            "quiet_period_secs must be <= 600".to_string(),
        ));
    }

    let repos = parse_repos(local_cfg, home_dir, cfg_path, state_dir, &target_parents)?;
    Ok(EffectiveConfig {
        curator_recipient,
        quiet_period_secs,
        global_enabled: g_enabled,
        global_targets: targets,
        repos,
    })
}

#[cfg(unix)]
fn parse_repos(
    local_cfg: Option<&LocalSyncConfig>,
    home_dir: &Path,
    cfg_path: &Path,
    state_dir: &Path,
    target_parents: &[PathBuf],
) -> Result<Vec<EffectiveRepo>, (&'static str, String)> {
    let mut repos = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut repo_paths: Vec<PathBuf> = Vec::new();
    let Some(cfg) = local_cfg else {
        return Ok(repos);
    };
    for r in &cfg.repos {
        validate_repo_id(&r.id).map_err(|c| (c, format!("invalid repo id: {}", r.id)))?;
        if !seen_ids.insert(r.id.clone()) {
            return Err(("config_invalid", format!("duplicate repo id: {}", r.id)));
        }
        let rpath = expand_tilde(r.repo_path.trim(), home_dir)
            .map_err(|c| (c, format!("invalid repo_path for {}", r.id)))?;
        if paths_overlap(&rpath, cfg_path) || paths_overlap(&rpath, state_dir) {
            return Err((
                "config_invalid",
                format!("repo_path overlaps config or state dir: {}", r.id),
            ));
        }
        if target_parents.iter().any(|gp| paths_overlap(gp, &rpath)) {
            return Err((
                "config_invalid",
                format!("repo_path overlaps global target parent: {}", r.id),
            ));
        }
        if repo_paths.iter().any(|prev| paths_overlap(prev, &rpath)) {
            return Err((
                "config_invalid",
                format!("duplicate or nested repo_path: {}", r.id),
            ));
        }
        repo_paths.push(rpath.clone());
        let label = if r.repo_label.trim().is_empty() {
            r.id.clone()
        } else {
            r.repo_label.trim().to_string()
        };
        let proj = if r.project.trim().is_empty() {
            label.clone()
        } else {
            r.project.trim().to_string()
        };
        let subj = if r.subject.trim().is_empty() {
            format!("[agents-sync] Sync {label} AGENTS.md")
        } else {
            r.subject.trim().to_string()
        };
        repos.push(EffectiveRepo {
            unit_id: format!("repo-{}", r.id),
            id: r.id.clone(),
            repo_label: label,
            project: proj,
            repo_path: rpath,
            enabled: r.enabled,
            subject: subj,
        });
    }
    Ok(repos)
}
