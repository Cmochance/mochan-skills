//! Atlas root resolution and config file loading.

use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootSource {
    CliFlag,
    EnvVar,
    ConfigFile(PathBuf),
    DefaultSkillResources,
}

impl RootSource {
    pub fn label(&self) -> String {
        match self {
            Self::CliFlag => "--root".to_string(),
            Self::EnvVar => "UI_ATLAS_ROOT".to_string(),
            Self::ConfigFile(path) => format!("config ({})", path.display()),
            Self::DefaultSkillResources => "default (<skill>/resources)".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedRoot {
    pub atlas_root: PathBuf,
    pub source: RootSource,
    pub config_path: Option<PathBuf>,
    pub skill_dir: Option<PathBuf>,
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
/// 3. `atlas_root` in config (`UI_ATLAS_CONFIG`, else `<skill_dir>/config.local.json`, else `<skill_dir>/config.example.json`)
/// 4. `<skill_dir>/resources`
pub fn resolve_atlas_root(explicit_root: Option<&str>) -> Result<ResolvedRoot, String> {
    let skill_dir = skill_dir_from_exe();

    if let Some(raw) = explicit_root {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("missing value for --root".to_string());
        }
        return Ok(ResolvedRoot {
            atlas_root: expand_tilde(trimmed),
            source: RootSource::CliFlag,
            config_path: None,
            skill_dir,
        });
    }

    if let Ok(env_root) = env::var("UI_ATLAS_ROOT")
        && !env_root.trim().is_empty()
    {
        return Ok(ResolvedRoot {
            atlas_root: expand_tilde(env_root.trim()),
            source: RootSource::EnvVar,
            config_path: None,
            skill_dir,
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
            return Ok(ResolvedRoot {
                atlas_root,
                source: RootSource::ConfigFile(cfg),
                config_path,
                skill_dir,
            });
        }
    } else if let Some(ref sdir) = skill_dir {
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
                    source: RootSource::ConfigFile(cfg),
                    config_path,
                    skill_dir,
                });
            }
        }
    }

    let default_root = skill_dir
        .as_ref()
        .map(|d| d.join("resources"))
        .ok_or_else(|| {
            "cannot resolve skill directory from current executable; pass --root <dir> or set UI_ATLAS_ROOT".to_string()
        })?;

    Ok(ResolvedRoot {
        atlas_root: default_root,
        source: RootSource::DefaultSkillResources,
        config_path,
        skill_dir,
    })
}
