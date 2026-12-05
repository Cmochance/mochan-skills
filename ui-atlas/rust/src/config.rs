//! Atlas root resolution and config file loading.

use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillDirSource {
    EnvVar,
    Executable,
}

impl SkillDirSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::EnvVar => "UI_ATLAS_SKILL_ROOT",
            Self::Executable => "exe",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootSource {
    CliFlag,
    EnvVar,
    EnvConfig(PathBuf),
    SkillConfig {
        path: PathBuf,
        skill_source: SkillDirSource,
    },
    SkillResources(SkillDirSource),
}

impl RootSource {
    pub fn label(&self) -> String {
        match self {
            Self::CliFlag => "--root".to_string(),
            Self::EnvVar => "UI_ATLAS_ROOT".to_string(),
            Self::EnvConfig(path) => format!("UI_ATLAS_CONFIG ({})", path.display()),
            Self::SkillConfig { path, skill_source } => {
                format!(
                    "skill config via {} ({})",
                    skill_source.label(),
                    path.display()
                )
            }
            Self::SkillResources(SkillDirSource::EnvVar) => {
                "UI_ATLAS_SKILL_ROOT/resources".to_string()
            }
            Self::SkillResources(SkillDirSource::Executable) => {
                "default (<exe-skill>/resources)".to_string()
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedRoot {
    pub atlas_root: PathBuf,
    pub source: RootSource,
    pub config_path: Option<PathBuf>,
    pub skill_dir: Option<PathBuf>,
    pub skill_dir_source: Option<SkillDirSource>,
}

pub fn home_dir() -> PathBuf {
    if let Ok(h) = env::var("HOME")
        && !h.trim().is_empty()
    {
        return PathBuf::from(h);
    }
    if let Ok(h) = env::var("USERPROFILE")
        && !h.trim().is_empty()
    {
        return PathBuf::from(h);
    }
    env::temp_dir()
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

pub fn skill_dir_from_exe() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let real = fs::canonicalize(&exe).ok()?;
    let bin_dir = real.parent()?;
    let skill_root = bin_dir.parent()?;
    Some(skill_root.to_path_buf())
}

/// Validates `UI_ATLAS_SKILL_ROOT` if present.
/// Returns `Ok(Some(path))` if set to an existing directory, `Ok(None)` if unset/empty,
/// or `Err(...)` if set to a missing or non-directory path.
pub fn validate_skill_root_env() -> Result<Option<PathBuf>, String> {
    let Ok(raw) = env::var("UI_ATLAS_SKILL_ROOT") else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let expanded = expand_tilde(trimmed);
    if !expanded.is_dir() {
        return Err(format!(
            "UI_ATLAS_SKILL_ROOT '{}' does not exist or is not a directory",
            expanded.display()
        ));
    }
    Ok(Some(expanded))
}

fn resolve_skill_dir() -> Result<Option<(PathBuf, SkillDirSource)>, String> {
    if let Some(env_dir) = validate_skill_root_env()? {
        return Ok(Some((env_dir, SkillDirSource::EnvVar)));
    }
    Ok(skill_dir_from_exe().map(|dir| (dir, SkillDirSource::Executable)))
}

/// Parses a JSON config file, refusing symlinks (mirrors `ecc-ref`'s `parse_config_file`).
/// Returns `Ok(Some(path))` if `atlas_root` is set to a non-empty string, or `Ok(None)` if null/omitted.
pub fn parse_config_file(path: &Path) -> Result<Option<PathBuf>, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot stat config '{}': {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "refusing to load symlinked config file '{}'",
            path.display()
        ));
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("cannot read config '{}': {e}", path.display()))?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid JSON in config '{}': {e}", path.display()))?;
    let obj = val
        .as_object()
        .ok_or_else(|| format!("config '{}' must be a JSON object", path.display()))?;

    match obj.get("atlas_root") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let expanded = expand_tilde(trimmed);
            if expanded.is_absolute() {
                Ok(Some(expanded))
            } else if let Some(parent) = path.parent() {
                Ok(Some(parent.join(expanded)))
            } else {
                Ok(Some(expanded))
            }
        }
        Some(_) => Err(format!(
            "config '{}' field 'atlas_root' must be a string or null",
            path.display()
        )),
    }
}

fn path_entry_exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot stat '{}': {e}", path.display())),
    }
}

/// Resolution precedence:
/// 1. `--root <dir>`
/// 2. `UI_ATLAS_ROOT`
/// 3. `UI_ATLAS_CONFIG`
/// 4. `<skill_dir>/config.local.json`, then `<skill_dir>/config.example.json`
///    (where `<skill_dir>` is a valid `UI_ATLAS_SKILL_ROOT`, else derived from `current_exe()`)
/// 5. `<skill_dir>/resources`
pub fn resolve_atlas_root(explicit_root: Option<&str>) -> Result<ResolvedRoot, String> {
    let maybe_skill_dir = resolve_skill_dir().ok().flatten();

    if let Some(raw) = explicit_root {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("missing value for --root".to_string());
        }
        let (skill_dir, skill_dir_source) = match maybe_skill_dir {
            Some((d, s)) => (Some(d), Some(s)),
            None => (None, None),
        };
        return Ok(ResolvedRoot {
            atlas_root: expand_tilde(trimmed),
            source: RootSource::CliFlag,
            config_path: None,
            skill_dir,
            skill_dir_source,
        });
    }

    if let Ok(env_root) = env::var("UI_ATLAS_ROOT")
        && !env_root.trim().is_empty()
    {
        let (skill_dir, skill_dir_source) = match maybe_skill_dir {
            Some((d, s)) => (Some(d), Some(s)),
            None => (None, None),
        };
        return Ok(ResolvedRoot {
            atlas_root: expand_tilde(env_root.trim()),
            source: RootSource::EnvVar,
            config_path: None,
            skill_dir,
            skill_dir_source,
        });
    }

    let mut config_path: Option<PathBuf> = None;
    if let Ok(env_cfg) = env::var("UI_ATLAS_CONFIG")
        && !env_cfg.trim().is_empty()
    {
        let cfg = expand_tilde(env_cfg.trim());
        let configured_root = parse_config_file(&cfg)?;
        config_path = Some(cfg.clone());
        if let Some(atlas_root) = configured_root {
            let (skill_dir, skill_dir_source) = match maybe_skill_dir {
                Some((d, s)) => (Some(d), Some(s)),
                None => (None, None),
            };
            return Ok(ResolvedRoot {
                atlas_root,
                source: RootSource::EnvConfig(cfg),
                config_path,
                skill_dir,
                skill_dir_source,
            });
        }
    }

    // Steps 4 & 5 depend on skill_dir; fail explicitly if UI_ATLAS_SKILL_ROOT is invalid.
    let skill = resolve_skill_dir()?;

    if config_path.is_none()
        && let Some((ref sdir, ssrc)) = skill
    {
        let local = sdir.join("config.local.json");
        let example = sdir.join("config.example.json");
        let chosen = if path_entry_exists(&local)? {
            Some(local)
        } else if path_entry_exists(&example)? {
            Some(example)
        } else {
            None
        };
        if let Some(cfg) = chosen {
            let configured_root = parse_config_file(&cfg)?;
            config_path = Some(cfg.clone());
            if let Some(atlas_root) = configured_root {
                return Ok(ResolvedRoot {
                    atlas_root,
                    source: RootSource::SkillConfig {
                        path: cfg,
                        skill_source: ssrc,
                    },
                    config_path,
                    skill_dir: Some(sdir.clone()),
                    skill_dir_source: Some(ssrc),
                });
            }
        }
    }

    let (sdir, ssrc) = skill.ok_or_else(|| {
        "cannot resolve skill directory from UI_ATLAS_SKILL_ROOT or current executable; pass --root <dir> or set UI_ATLAS_ROOT".to_string()
    })?;

    Ok(ResolvedRoot {
        atlas_root: sdir.join("resources"),
        source: RootSource::SkillResources(ssrc),
        config_path,
        skill_dir: Some(sdir),
        skill_dir_source: Some(ssrc),
    })
}
