//! Path resolution, bounded regular-file reading, and config parsing for `app-pitfalls`.

use std::env;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;

pub const MAX_CONFIG_BYTES: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillDirSource {
    EnvVar,
    Executable,
}

impl SkillDirSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::EnvVar => "APP_PITFALLS_SKILL_ROOT",
            Self::Executable => "exe",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedConfig {
    pub builtin_root: Option<PathBuf>,
    pub local_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
struct RawParsedConfig {
    builtin_root: Option<String>,
    local_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPaths {
    pub builtin_root: PathBuf,
    pub builtin_source: String,
    pub local_dir: PathBuf,
    pub local_source: String,
    pub config_path: Option<PathBuf>,
    pub skill_dir: Option<PathBuf>,
    pub skill_dir_source: Option<SkillDirSource>,
}

/// Reads a regular, non-symlink UTF-8 file with a strict byte cap and open-time identity check.
pub fn read_regular_file_bounded(path: &Path, max_bytes: usize) -> Result<String, String> {
    let pre = fs::symlink_metadata(path)
        .map_err(|e| format!("io_error: cannot stat '{}': {e}", path.display()))?;
    if pre.file_type().is_symlink() {
        return Err(format!(
            "symlink_rejected: refusing symlink '{}'",
            path.display()
        ));
    }
    if !pre.file_type().is_file() {
        return Err(format!(
            "not_regular_file: '{}' is not a regular file",
            path.display()
        ));
    }
    if pre.len() > max_bytes as u64 {
        return Err(format!(
            "file_too_large: '{}' ({} bytes > {} byte limit)",
            path.display(),
            pre.len(),
            max_bytes
        ));
    }

    let file =
        File::open(path).map_err(|e| format!("io_error: cannot open '{}': {e}", path.display()))?;
    let opened = file
        .metadata()
        .map_err(|e| format!("io_error: cannot stat open fd '{}': {e}", path.display()))?;
    if !opened.file_type().is_file() {
        return Err(format!(
            "not_regular_file: '{}' changed away from regular file",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.dev() != pre.dev() || opened.ino() != pre.ino() {
            return Err(format!(
                "symlink_rejected: '{}' changed identity during open",
                path.display()
            ));
        }
    }

    let mut buf = Vec::with_capacity(pre.len().min(max_bytes as u64) as usize);
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("io_error: cannot read '{}': {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "file_too_large: '{}' exceeded {} byte limit while reading",
            path.display(),
            max_bytes
        ));
    }
    String::from_utf8(buf)
        .map_err(|e| format!("invalid_utf8: '{}' is not valid UTF-8: {e}", path.display()))
}

/// Resolves the user home directory from `HOME` / `USERPROFILE` without falling back to shared `/tmp`.
pub fn resolve_home_dir_from_env(
    home_env: Option<&str>,
    userprofile_env: Option<&str>,
) -> Result<PathBuf, String> {
    for raw in [home_env, userprofile_env].into_iter().flatten() {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    Err(
        "cannot_resolve_home_dir: neither HOME nor USERPROFILE is set; pass --local-dir <dir> or set HOME"
            .to_string(),
    )
}

pub fn home_dir() -> Result<PathBuf, String> {
    let home_env = env::var("HOME").ok();
    let userprofile_env = env::var("USERPROFILE").ok();
    resolve_home_dir_from_env(home_env.as_deref(), userprofile_env.as_deref())
}

pub fn expand_tilde(raw: &str) -> Result<PathBuf, String> {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return Ok(home_dir()?.join(rest));
    }
    Ok(PathBuf::from(raw))
}

pub fn skill_dir_from_exe() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let real = fs::canonicalize(exe).ok()?;
    let bin_dir = real.parent()?;
    let skill_root = bin_dir.parent()?;
    Some(skill_root.to_path_buf())
}

/// Validates `APP_PITFALLS_SKILL_ROOT` if set; rejects missing paths, non-directories, and symlinks.
pub fn validate_skill_root_env() -> Result<Option<PathBuf>, String> {
    let Ok(raw) = env::var("APP_PITFALLS_SKILL_ROOT") else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let expanded = expand_tilde(trimmed)?;
    let meta = fs::symlink_metadata(&expanded).map_err(|e| {
        format!(
            "invalid_skill_root: APP_PITFALLS_SKILL_ROOT '{}' cannot be accessed: {e}",
            expanded.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "symlink_rejected: APP_PITFALLS_SKILL_ROOT '{}' must not be a symlink",
            expanded.display()
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(format!(
            "invalid_skill_root: APP_PITFALLS_SKILL_ROOT '{}' is not a directory",
            expanded.display()
        ));
    }
    Ok(Some(expanded))
}

fn parse_optional_raw_string_field(
    obj: &serde_json::Map<String, Value>,
    field: &str,
    config_path: &Path,
) -> Result<Option<String>, String> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(format!(
            "invalid_config: '{}' field '{field}' must be a string or null",
            config_path.display()
        )),
    }
}

fn parse_raw_config_file(path: &Path) -> Result<RawParsedConfig, String> {
    let raw = read_regular_file_bounded(path, MAX_CONFIG_BYTES)?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid_config: invalid JSON in '{}': {e}", path.display()))?;
    let obj = val
        .as_object()
        .ok_or_else(|| format!("invalid_config: '{}' must be a JSON object", path.display()))?;
    let builtin_root = parse_optional_raw_string_field(obj, "builtin_root", path)?;
    let local_dir = parse_optional_raw_string_field(obj, "local_dir", path)?;
    Ok(RawParsedConfig {
        builtin_root,
        local_dir,
    })
}

fn resolve_config_field_path(raw: &str, config_path: &Path) -> Result<PathBuf, String> {
    let expanded = expand_tilde(raw)?;
    if expanded.is_absolute() {
        Ok(expanded)
    } else if let Some(parent) = config_path.parent() {
        Ok(parent.join(expanded))
    } else {
        Ok(expanded)
    }
}

/// Parses a JSON config file via bounded non-symlink read and expands configured paths.
pub fn parse_config_file(path: &Path) -> Result<ParsedConfig, String> {
    let raw = parse_raw_config_file(path)?;
    let builtin_root = match raw.builtin_root.as_deref() {
        Some(s) => Some(resolve_config_field_path(s, path)?),
        None => None,
    };
    let local_dir = match raw.local_dir.as_deref() {
        Some(s) => Some(resolve_config_field_path(s, path)?),
        None => None,
    };
    Ok(ParsedConfig {
        builtin_root,
        local_dir,
    })
}

/// Pure OS-aware default local overlay directory resolver.
/// On Unix, ignores relative `XDG_DATA_HOME` per XDG Base Directory Specification (`starts_with('/')`).
pub fn resolve_default_local_dir_for_os(
    is_windows: bool,
    home: &Path,
    xdg_data_home: Option<&str>,
    local_app_data: Option<&str>,
) -> PathBuf {
    if is_windows {
        if let Some(val) = local_app_data.map(str::trim).filter(|s| !s.is_empty()) {
            return PathBuf::from(val)
                .join("mochan-skills")
                .join("app-pitfalls");
        }
        return home
            .join("AppData")
            .join("Local")
            .join("mochan-skills")
            .join("app-pitfalls");
    }

    if let Some(val) = xdg_data_home
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.starts_with('/'))
    {
        return PathBuf::from(val)
            .join("mochan-skills")
            .join("app-pitfalls");
    }
    home.join(".local")
        .join("share")
        .join("mochan-skills")
        .join("app-pitfalls")
}

fn path_entry_exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("io_error: cannot stat '{}': {e}", path.display())),
    }
}

fn resolve_skill_dir() -> Result<Option<(PathBuf, SkillDirSource)>, String> {
    if let Some(dir) = validate_skill_root_env()? {
        return Ok(Some((dir, SkillDirSource::EnvVar)));
    }
    Ok(skill_dir_from_exe().map(|dir| (dir, SkillDirSource::Executable)))
}

#[derive(Debug, Default)]
struct ActiveConfig {
    path: Option<PathBuf>,
    parsed: Option<RawParsedConfig>,
    label: Option<String>,
}

fn load_active_config(skill_dir: Option<&Path>) -> Result<ActiveConfig, String> {
    if let Ok(raw) = env::var("APP_PITFALLS_CONFIG") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let cfg_path = expand_tilde(trimmed)?;
            let parsed = parse_raw_config_file(&cfg_path)?;
            let label = format!("APP_PITFALLS_CONFIG ({})", cfg_path.display());
            return Ok(ActiveConfig {
                path: Some(cfg_path),
                parsed: Some(parsed),
                label: Some(label),
            });
        }
    }

    if let Some(dir) = skill_dir {
        let local_cfg = dir.join("config.local.json");
        if path_entry_exists(&local_cfg)? {
            let parsed = parse_raw_config_file(&local_cfg)?;
            let label = format!("skill config ({})", local_cfg.display());
            return Ok(ActiveConfig {
                path: Some(local_cfg),
                parsed: Some(parsed),
                label: Some(label),
            });
        }
        let example_cfg = dir.join("config.example.json");
        if path_entry_exists(&example_cfg)? {
            let parsed = parse_raw_config_file(&example_cfg)?;
            let label = format!("skill config ({})", example_cfg.display());
            return Ok(ActiveConfig {
                path: Some(example_cfg),
                parsed: Some(parsed),
                label: Some(label),
            });
        }
    }

    Ok(ActiveConfig::default())
}

/// Resolves `builtin_root` and `local_dir` following the locked precedence rules.
pub fn resolve_paths(
    explicit_root: Option<&str>,
    explicit_local_dir: Option<&str>,
) -> Result<ResolvedPaths, String> {
    let explicit_root_trimmed = explicit_root.map(str::trim);
    if let Some("") = explicit_root_trimmed {
        return Err("missing value for --root".to_string());
    }
    let explicit_local_trimmed = explicit_local_dir.map(str::trim);
    if let Some("") = explicit_local_trimmed {
        return Err("missing value for --local-dir".to_string());
    }

    let env_root = env::var("APP_PITFALLS_ROOT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let env_local = env::var("APP_PITFALLS_LOCAL_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let env_cfg_set = env::var("APP_PITFALLS_CONFIG")
        .ok()
        .is_some_and(|s| !s.trim().is_empty());

    let needs_skill_dir = (explicit_root_trimmed.is_none() && env_root.is_none())
        || (!env_cfg_set && explicit_local_trimmed.is_none() && env_local.is_none());
    let needs_cfg = needs_skill_dir || env_cfg_set;

    let (skill_dir, skill_dir_source) = if needs_skill_dir {
        match resolve_skill_dir()? {
            Some((d, s)) => (Some(d), Some(s)),
            None => (None, None),
        }
    } else {
        match resolve_skill_dir().ok().flatten() {
            Some((d, s)) => (Some(d), Some(s)),
            None => (None, None),
        }
    };

    let active_cfg = if needs_cfg {
        load_active_config(if needs_skill_dir {
            skill_dir.as_deref()
        } else {
            None
        })?
    } else {
        ActiveConfig::default()
    };
    let (config_path, parsed_cfg, cfg_label) =
        (active_cfg.path, active_cfg.parsed, active_cfg.label);

    let (builtin_root, builtin_source) = if let Some(raw) = explicit_root_trimmed {
        (expand_tilde(raw)?, "--root".to_string())
    } else if let Some(raw) = env_root {
        (expand_tilde(&raw)?, "APP_PITFALLS_ROOT".to_string())
    } else if let (Some(raw), Some(cfg_p)) = (
        parsed_cfg.as_ref().and_then(|c| c.builtin_root.as_deref()),
        config_path.as_deref(),
    ) {
        (
            resolve_config_field_path(raw, cfg_p)?,
            cfg_label
                .clone()
                .unwrap_or_else(|| "config builtin_root".to_string()),
        )
    } else if let Some(dir) = skill_dir.as_ref() {
        let src = match skill_dir_source {
            Some(SkillDirSource::EnvVar) => "APP_PITFALLS_SKILL_ROOT/resources".to_string(),
            _ => "default (<exe-skill>/resources)".to_string(),
        };
        (dir.join("resources"), src)
    } else {
        return Err("cannot resolve builtin_root; pass --root <dir>".to_string());
    };

    let (local_dir, local_source) = if let Some(raw) = explicit_local_trimmed {
        (expand_tilde(raw)?, "--local-dir".to_string())
    } else if let Some(raw) = env_local {
        (expand_tilde(&raw)?, "APP_PITFALLS_LOCAL_DIR".to_string())
    } else if let (Some(raw), Some(cfg_p)) = (
        parsed_cfg.as_ref().and_then(|c| c.local_dir.as_deref()),
        config_path.as_deref(),
    ) {
        (
            resolve_config_field_path(raw, cfg_p)?,
            cfg_label.unwrap_or_else(|| "config local_dir".to_string()),
        )
    } else {
        let xdg_env = env::var("XDG_DATA_HOME").ok();
        let local_app_env = env::var("LOCALAPPDATA").ok();
        let has_platform_override = if cfg!(windows) {
            local_app_env
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
        } else {
            xdg_env
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty() && s.starts_with('/'))
        };
        let home_fallback = if has_platform_override {
            PathBuf::new()
        } else {
            home_dir()?
        };
        let default_dir = resolve_default_local_dir_for_os(
            cfg!(windows),
            &home_fallback,
            xdg_env.as_deref(),
            local_app_env.as_deref(),
        );
        (default_dir, "default user data dir".to_string())
    };

    Ok(ResolvedPaths {
        builtin_root,
        builtin_source,
        local_dir,
        local_source,
        config_path,
        skill_dir,
        skill_dir_source,
    })
}
