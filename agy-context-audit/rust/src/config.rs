//! Configuration loading and path resolution for `agy-context-audit`.

use std::env;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fs_safe::{expand_tilde, is_world_writable_dir, read_regular_no_follow};

/// Default timeline filename stored at the workspace root.
pub const DEFAULT_TIMELINE_FILENAME: &str = ".context-audit-timeline.md";
/// Default audit interval in days.
pub const DEFAULT_INTERVAL_DAYS: u64 = 7;
/// Default maximum rows kept in the `## History` table.
pub const DEFAULT_MAX_HISTORY: usize = 200;

/// User configuration loaded from `~/.gemini/config/agy-context-audit.json` (or `--config` /
/// `AGY_AUDIT_CONFIG`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    /// Explicit path to the shared Markdown timeline file. Empty triggers fallback resolution.
    pub timeline_path: String,
    /// Filename used when `timeline_path` is empty.
    pub timeline_filename: String,
    /// Number of days before a scope is considered overdue (`1..=365`).
    pub interval_days: u64,
    /// Root directories whose Git repositories are tracked by the `SessionStart` hook.
    /// When empty, any Git repository is tracked using its parent directory (unless world-writable).
    pub workspace_roots: Vec<String>,
    /// Path component names (relative to the matched workspace root, or repo basename) skipped by
    /// the hook.
    pub ignore_dirs: Vec<String>,
    /// Maximum history entries kept under `## History` (`10..=2000`).
    pub max_history: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            timeline_path: String::new(),
            timeline_filename: DEFAULT_TIMELINE_FILENAME.to_string(),
            interval_days: DEFAULT_INTERVAL_DAYS,
            workspace_roots: Vec::new(),
            ignore_dirs: default_ignore_dirs(),
            max_history: DEFAULT_MAX_HISTORY,
        }
    }
}

fn default_ignore_dirs() -> Vec<String> {
    [
        "references",
        "node_modules",
        ".git",
        "target",
        ".build",
        "dist",
        "build",
        "archived",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

impl Config {
    /// Validates numeric ranges and filename safety.
    ///
    /// # Errors
    /// Returns an error if `interval_days`, `max_history`, or `timeline_filename` is invalid.
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=365).contains(&self.interval_days) {
            return Err(format!(
                "interval_days must be in 1..=365 (got {})",
                self.interval_days
            ));
        }
        if !(10..=2_000).contains(&self.max_history) {
            return Err(format!(
                "max_history must be in 10..=2000 (got {})",
                self.max_history
            ));
        }
        let name = self.timeline_filename.trim();
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
        {
            return Err(format!(
                "invalid timeline_filename (must be a single filename): {:?}",
                self.timeline_filename
            ));
        }
        Ok(())
    }

    /// Returns expanded canonicalized (best-effort) workspace roots.
    #[must_use]
    pub fn expanded_workspace_roots(&self) -> Vec<PathBuf> {
        self.workspace_roots
            .iter()
            .map(|r| r.trim())
            .filter(|r| !r.is_empty())
            .map(|r| {
                let p = expand_tilde(r);
                p.canonicalize().unwrap_or(p)
            })
            .collect()
    }

    /// Finds the deepest configured workspace root containing `repo_root`, returning
    /// `(matched_root, relative_path)`.
    #[must_use]
    pub fn match_workspace_root(&self, repo_root: &Path) -> Option<(PathBuf, PathBuf)> {
        let mut best: Option<(PathBuf, PathBuf)> = None;
        for root in self.expanded_workspace_roots() {
            if let Ok(rel) = repo_root.strip_prefix(&root) {
                if rel.as_os_str().is_empty() {
                    continue;
                }
                let replace = match &best {
                    None => true,
                    Some((prev, _)) => root.as_os_str().len() > prev.as_os_str().len(),
                };
                if replace {
                    best = Some((root, rel.to_path_buf()));
                }
            }
        }
        best
    }

    /// Returns `true` if `rel_path` contains any component matching `ignore_dirs`.
    #[must_use]
    pub fn is_ignored_relative(&self, rel_path: &Path) -> bool {
        rel_path.components().any(|comp| match comp {
            Component::Normal(os) => os
                .to_str()
                .is_some_and(|name| self.ignore_dirs.iter().any(|ig| ig == name)),
            _ => false,
        })
    }

    /// Resolves the timeline Markdown file path for an optional repository root and matched
    /// workspace root.
    ///
    /// Precedence:
    /// 1. `AGY_AUDIT_TIMELINE` environment variable
    /// 2. `config.timeline_path` (when non-empty)
    /// 3. `<matched_workspace_root>/<timeline_filename>`
    /// 4. First configured `workspace_roots` entry + `<timeline_filename>`
    /// 5. `<repo_root.parent()>/<timeline_filename>` (refused if parent is world-writable)
    ///
    /// # Errors
    /// Returns an error when no safe path can be derived.
    pub fn resolve_timeline_path(
        &self,
        repo_root: Option<&Path>,
        matched_root: Option<&Path>,
    ) -> Result<PathBuf, String> {
        if let Ok(env_val) = env::var("AGY_AUDIT_TIMELINE") {
            let trimmed = env_val.trim();
            if !trimmed.is_empty() {
                return Ok(expand_tilde(trimmed));
            }
        }
        let configured = self.timeline_path.trim();
        if !configured.is_empty() {
            return Ok(expand_tilde(configured));
        }
        let filename = self.timeline_filename.trim();
        if let Some(root) = matched_root {
            return Ok(root.join(filename));
        }
        if let Some(first) = self.expanded_workspace_roots().into_iter().next() {
            return Ok(first.join(filename));
        }
        if let Some(parent) = repo_root.and_then(Path::parent)
            && !parent.as_os_str().is_empty()
        {
            if is_world_writable_dir(parent) {
                return Err(format!(
                    "refusing implicit timeline in world-writable directory {}; run `agy-audit init` to configure timeline_path",
                    parent.display()
                ));
            }
            return Ok(parent.join(filename));
        }
        Err(
            "unable to determine timeline_path; run `agy-audit init` or set AGY_AUDIT_TIMELINE"
                .to_string(),
        )
    }
}

/// Resolves the Antigravity config directory (`AGY_CONFIG_DIR` or `$HOME/.gemini/config`).
#[must_use]
pub fn resolve_agy_config_dir() -> Option<PathBuf> {
    if let Ok(cfg_dir) = env::var("AGY_CONFIG_DIR") {
        let trimmed = cfg_dir.trim();
        if !trimmed.is_empty() {
            return Some(expand_tilde(trimmed));
        }
    }
    let home = env::var("HOME").ok()?;
    let trimmed = home.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(PathBuf::from(trimmed).join(".gemini").join("config"))
}

/// Resolves the config file location and whether it was explicitly specified (`--config` or
/// `AGY_AUDIT_CONFIG`). Applies `~/` expansion consistently across all sources.
///
/// # Errors
/// Returns an error if neither explicit/env path nor `HOME` is set.
pub fn resolve_config_path(explicit: Option<&str>) -> Result<(PathBuf, bool), String> {
    if let Some(raw) = explicit {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("--config path must not be empty".to_string());
        }
        return Ok((expand_tilde(trimmed), true));
    }
    if let Ok(env_p) = env::var("AGY_AUDIT_CONFIG") {
        let trimmed = env_p.trim();
        if !trimmed.is_empty() {
            return Ok((expand_tilde(trimmed), true));
        }
    }
    let cfg_dir = resolve_agy_config_dir()
        .ok_or_else(|| "HOME is not set; pass --config <path>".to_string())?;
    Ok((cfg_dir.join("agy-context-audit.json"), false))
}

/// Loads [`Config`] from `path`. When `require_exists` is `true` (explicit `--config` /
/// `AGY_AUDIT_CONFIG`), a missing file returns an error instead of silently falling back to
/// [`Config::default`].
///
/// # Errors
/// Returns an error if `require_exists` is true and the file is absent, or if the file cannot be
/// read, is a symlink, contains invalid JSON, or fails [`Config::validate`].
pub fn load_config(path: &Path, require_exists: bool) -> Result<(Config, bool), String> {
    let Some(raw) = read_regular_no_follow(path)? else {
        if require_exists {
            return Err(format!("config file not found: {}", path.display()));
        }
        return Ok((Config::default(), false));
    };
    let cfg: Config = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?;
    cfg.validate()?;
    Ok((cfg, true))
}
