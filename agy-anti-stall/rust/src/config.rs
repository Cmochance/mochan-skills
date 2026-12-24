//! Runtime configuration loading and environment overrides for `anti-stall-guard`.

use std::env;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use serde::Deserialize;

/// Maximum permitted value for `max_continues` to prevent runaway loops from misconfiguration.
pub const MAX_CONTINUES_HARD_CAP: usize = 10;
/// Maximum permitted value for `progress_remind_after_silent_steps`.
pub const MAX_SILENT_STEPS_HARD_CAP: usize = 32;
/// Maximum permitted value for `max_progress_reminders` per turn.
pub const MAX_PROGRESS_REMINDERS_HARD_CAP: usize = 20;
/// Maximum number of custom regex patterns loaded per list.
pub const MAX_CUSTOM_PATTERNS: usize = 32;
/// Maximum config file size (64 KiB) to avoid reading huge accidental files.
const MAX_CONFIG_BYTES: u64 = 64 * 1024;

/// Effective runtime configuration for the Stop hook guardrail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Master switch; when `false`, the hook immediately allows stop.
    pub enabled: bool,
    /// Maximum automatic continuations per user turn (clamped to `0..=10`).
    pub max_continues: usize,
    /// Whether to also auto-continue on `MAX_INVOCATIONS` (still bounded by `max_continues`).
    pub resume_max_invocations: bool,
    /// Maximum Unicode char count for Signal B (short forward-looking narration stall).
    pub max_progress_chars: usize,
    /// Minimum Unicode char count required (together with completion markers) to treat
    /// an unfinished `update_steps` list as a forgotten final check-off rather than a stall.
    pub completion_summary_min_chars: usize,
    /// Number of consecutive silent tool-calling steps in the current turn before
    /// `PreInvocation` injects a hidden progress-reporting reminder (`0` disables).
    pub progress_remind_after_silent_steps: usize,
    /// Maximum `PreInvocation` progress reminders injected per user turn (`0` disables).
    pub max_progress_reminders: usize,
    /// Optional user-supplied regex patterns indicating mid-work forward intent.
    pub extra_forward_patterns: Vec<String>,
    /// Optional user-supplied regex patterns indicating the model is waiting for user input.
    pub extra_human_wait_patterns: Vec<String>,
    /// Whether to append privacy-safe JSONL audit records to `<state_dir>/audit.jsonl`.
    pub audit_log: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            max_continues: 2,
            resume_max_invocations: false,
            max_progress_chars: 360,
            completion_summary_min_chars: 350,
            progress_remind_after_silent_steps: 4,
            max_progress_reminders: 6,
            extra_forward_patterns: Vec::new(),
            extra_human_wait_patterns: Vec::new(),
            audit_log: true,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct PartialConfig {
    enabled: Option<bool>,
    max_continues: Option<usize>,
    resume_max_invocations: Option<bool>,
    max_progress_chars: Option<usize>,
    completion_summary_min_chars: Option<usize>,
    progress_remind_after_silent_steps: Option<usize>,
    max_progress_reminders: Option<usize>,
    extra_forward_patterns: Option<Vec<String>>,
    extra_human_wait_patterns: Option<Vec<String>>,
    audit_log: Option<bool>,
}

enum ConfigLoad {
    Loaded(Config),
    NotFound,
    Invalid,
}

/// Runtime paths and environment context passed into evaluation (dependency-injected for tests).
#[derive(Debug, Clone)]
pub struct RuntimeEnv {
    /// Home directory (`$HOME`).
    pub home_dir: Option<PathBuf>,
    /// Optional explicit Antigravity data directory (`$AGY_DATA_DIR`).
    pub agy_data_dir: Option<PathBuf>,
    /// Persistent state & audit directory
    /// (`AGY_ANTI_STALL_STATE_DIR` > `PLUGIN_DATA` > `~/.cache/agy-anti-stall` > UID-scoped temp dir).
    pub state_dir: PathBuf,
    /// Resolved configuration.
    pub config: Config,
}

impl RuntimeEnv {
    /// Build runtime environment from process environment variables and optional JSON config.
    #[must_use]
    pub fn from_process_env() -> Self {
        let home_dir = env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let agy_data_dir = env::var("AGY_DATA_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.contains('\0'))
            .map(|s| safe_expanduser(&s, home_dir.as_deref()));

        let plugin_data = env::var("PLUGIN_DATA")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.contains('\0'))
            .map(|s| safe_expanduser(&s, home_dir.as_deref()));

        let explicit_state_dir = env::var("AGY_ANTI_STALL_STATE_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.contains('\0'))
            .map(|s| safe_expanduser(&s, home_dir.as_deref()));

        let state_dir = explicit_state_dir
            .or_else(|| plugin_data.clone())
            .or_else(|| {
                home_dir
                    .as_deref()
                    .map(|h| h.join(".cache").join("agy-anti-stall"))
            })
            .unwrap_or_else(uid_scoped_temp_state_dir);

        let explicit_config = env::var("AGY_ANTI_STALL_CONFIG")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.contains('\0'))
            .map(|s| safe_expanduser(&s, home_dir.as_deref()));

        let mut config = load_config_from_candidates(
            explicit_config.as_deref(),
            plugin_data.as_deref(),
            home_dir.as_deref(),
        );
        apply_env_overrides(&mut config);

        Self {
            home_dir,
            agy_data_dir,
            state_dir,
            config,
        }
    }
}

fn uid_scoped_temp_state_dir() -> PathBuf {
    #[cfg(unix)]
    {
        env::temp_dir().join(format!("agy-anti-stall-{}", crate::state::current_uid()))
    }
    #[cfg(not(unix))]
    {
        env::temp_dir().join("agy-anti-stall")
    }
}

/// Safely expand a leading `~` or `~/` using `home_dir`.
///
/// Strips any extra leading `/` after `~/` so inputs like `"~//etc/passwd"` stay under `home_dir`.
#[must_use]
pub fn safe_expanduser(raw: &str, home_dir: Option<&Path>) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.contains('\0') {
        return PathBuf::from(trimmed);
    }
    if trimmed == "~"
        && let Some(home) = home_dir
    {
        return home.to_path_buf();
    }
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = home_dir
    {
        let rel = rest.trim_start_matches('/');
        return if rel.is_empty() {
            home.to_path_buf()
        } else {
            home.join(rel)
        };
    }
    PathBuf::from(trimmed)
}

/// Load configuration from the highest-priority existing candidate file; fail-open to defaults.
///
/// If an explicit `AGY_ANTI_STALL_CONFIG` path is provided, or if an existing higher-priority
/// candidate fails validation / size cap / I/O, stops immediately and returns [`Config::default`]
/// rather than silently activating a stale lower-priority file.
#[must_use]
pub fn load_config_from_candidates(
    explicit_path: Option<&Path>,
    plugin_data: Option<&Path>,
    home_dir: Option<&Path>,
) -> Config {
    if let Some(p) = explicit_path {
        return match read_config_file(p) {
            ConfigLoad::Loaded(cfg) => cfg,
            ConfigLoad::NotFound => {
                eprintln!(
                    "Warning: anti-stall-guard explicit config not found: {}; using defaults",
                    p.display()
                );
                Config::default()
            }
            ConfigLoad::Invalid => Config::default(),
        };
    }

    let mut candidates: Vec<PathBuf> = Vec::with_capacity(2);
    if let Some(pd) = plugin_data {
        candidates.push(pd.join("config.json"));
    }
    if let Some(home) = home_dir {
        candidates.push(
            home.join(".gemini")
                .join("config")
                .join("agy-anti-stall.json"),
        );
    }

    for path in candidates {
        match read_config_file(&path) {
            ConfigLoad::Loaded(cfg) => return cfg,
            ConfigLoad::NotFound => continue,
            ConfigLoad::Invalid => return Config::default(),
        }
    }
    Config::default()
}

fn read_config_file(path: &Path) -> ConfigLoad {
    // Open with O_NONBLOCK (without O_NOFOLLOW so dotfile symlinks continue working),
    // verify regular file on the open fd, and read bounded bytes to eliminate TOCTOU.
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK);

    let file = match opts.open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return ConfigLoad::NotFound,
        Err(err) => {
            eprintln!(
                "Warning: anti-stall-guard could not open config {}: {err}",
                path.display()
            );
            return ConfigLoad::Invalid;
        }
    };

    let meta = match file.metadata() {
        Ok(m) => m,
        Err(err) => {
            eprintln!(
                "Warning: anti-stall-guard could not stat config {}: {err}",
                path.display()
            );
            return ConfigLoad::Invalid;
        }
    };
    if !meta.file_type().is_file() {
        eprintln!(
            "Warning: anti-stall-guard ignored non-regular config {}",
            path.display()
        );
        return ConfigLoad::Invalid;
    }

    let mut raw = Vec::new();
    if let Err(err) = file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut raw) {
        eprintln!(
            "Warning: anti-stall-guard could not read config {}: {err}",
            path.display()
        );
        return ConfigLoad::Invalid;
    }
    if raw.len() as u64 > MAX_CONFIG_BYTES {
        eprintln!(
            "Warning: anti-stall-guard ignored oversized config {} (> {} bytes)",
            path.display(),
            MAX_CONFIG_BYTES
        );
        return ConfigLoad::Invalid;
    }

    let content = match std::str::from_utf8(&raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!(
                "Warning: anti-stall-guard ignored non-UTF-8 config {}: {err}",
                path.display()
            );
            return ConfigLoad::Invalid;
        }
    };

    let partial: PartialConfig = match serde_json::from_str(content) {
        Ok(p) => p,
        Err(err) => {
            eprintln!(
                "Warning: anti-stall-guard ignored invalid config {}: {err}",
                path.display()
            );
            return ConfigLoad::Invalid;
        }
    };
    ConfigLoad::Loaded(merge_partial(Config::default(), partial))
}

fn merge_partial(mut base: Config, p: PartialConfig) -> Config {
    if let Some(v) = p.enabled {
        base.enabled = v;
    }
    if let Some(v) = p.max_continues {
        base.max_continues = v.min(MAX_CONTINUES_HARD_CAP);
    }
    if let Some(v) = p.resume_max_invocations {
        base.resume_max_invocations = v;
    }
    if let Some(v) = p.max_progress_chars {
        base.max_progress_chars = v.clamp(40, 4000);
    }
    if let Some(v) = p.completion_summary_min_chars {
        base.completion_summary_min_chars = v.clamp(50, 4000);
    }
    if let Some(v) = p.progress_remind_after_silent_steps {
        base.progress_remind_after_silent_steps = v.min(MAX_SILENT_STEPS_HARD_CAP);
    }
    if let Some(v) = p.max_progress_reminders {
        base.max_progress_reminders = v.min(MAX_PROGRESS_REMINDERS_HARD_CAP);
    }
    if let Some(v) = p.extra_forward_patterns {
        base.extra_forward_patterns = v
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .take(MAX_CUSTOM_PATTERNS)
            .collect();
    }
    if let Some(v) = p.extra_human_wait_patterns {
        base.extra_human_wait_patterns = v
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .take(MAX_CUSTOM_PATTERNS)
            .collect();
    }
    if let Some(v) = p.audit_log {
        base.audit_log = v;
    }
    base
}

fn apply_env_overrides(config: &mut Config) {
    if let Ok(v) = env::var("AGY_ANTI_STALL_ENABLED")
        && !v.trim().is_empty()
    {
        match parse_env_bool(&v) {
            Some(b) => config.enabled = b,
            None => eprintln!(
                "Warning: anti-stall-guard ignored invalid env AGY_ANTI_STALL_ENABLED='{v}'"
            ),
        }
    }
    if let Ok(v) = env::var("AGY_ANTI_STALL_MAX_CONTINUES")
        && !v.trim().is_empty()
    {
        match v.trim().parse::<usize>() {
            Ok(n) => config.max_continues = n.min(MAX_CONTINUES_HARD_CAP),
            Err(_) => eprintln!(
                "Warning: anti-stall-guard ignored invalid env AGY_ANTI_STALL_MAX_CONTINUES='{v}'"
            ),
        }
    }
    if let Ok(v) = env::var("AGY_ANTI_STALL_RESUME_MAX_INV")
        && !v.trim().is_empty()
    {
        match parse_env_bool(&v) {
            Some(b) => config.resume_max_invocations = b,
            None => eprintln!(
                "Warning: anti-stall-guard ignored invalid env AGY_ANTI_STALL_RESUME_MAX_INV='{v}'"
            ),
        }
    }
    if let Ok(v) = env::var("AGY_ANTI_STALL_AUDIT_LOG")
        && !v.trim().is_empty()
    {
        match parse_env_bool(&v) {
            Some(b) => config.audit_log = b,
            None => eprintln!(
                "Warning: anti-stall-guard ignored invalid env AGY_ANTI_STALL_AUDIT_LOG='{v}'"
            ),
        }
    }
    if let Ok(v) = env::var("AGY_ANTI_STALL_PROGRESS_STEPS")
        && !v.trim().is_empty()
    {
        match v.trim().parse::<usize>() {
            Ok(n) => config.progress_remind_after_silent_steps = n.min(MAX_SILENT_STEPS_HARD_CAP),
            Err(_) => eprintln!(
                "Warning: anti-stall-guard ignored invalid env AGY_ANTI_STALL_PROGRESS_STEPS='{v}'"
            ),
        }
    }
    if let Ok(v) = env::var("AGY_ANTI_STALL_MAX_REMINDERS")
        && !v.trim().is_empty()
    {
        match v.trim().parse::<usize>() {
            Ok(n) => config.max_progress_reminders = n.min(MAX_PROGRESS_REMINDERS_HARD_CAP),
            Err(_) => eprintln!(
                "Warning: anti-stall-guard ignored invalid env AGY_ANTI_STALL_MAX_REMINDERS='{v}'"
            ),
        }
    }
}

fn parse_env_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = env::temp_dir().join(format!(
            "agy-anti-stall-cfg-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn loads_partial_config_and_clamps_bounds() {
        let dir = unique_tmp_dir("clamp");
        let cfg_path = dir.join("config.json");
        fs::write(
            &cfg_path,
            r#"{"max_continues": 999, "max_progress_chars": 10, "extra_forward_patterns": ["foo", "  "]}"#,
        )
        .expect("write cfg");

        let cfg = load_config_from_candidates(Some(&cfg_path), None, None);
        assert_eq!(cfg.max_continues, MAX_CONTINUES_HARD_CAP);
        assert_eq!(cfg.max_progress_chars, 40);
        assert_eq!(cfg.progress_remind_after_silent_steps, 4);
        assert_eq!(cfg.max_progress_reminders, 6);
        assert_eq!(cfg.extra_forward_patterns, vec!["foo".to_string()]);
        assert!(cfg.enabled);

        let zero_path = dir.join("zero.json");
        fs::write(
            &zero_path,
            r#"{"progress_remind_after_silent_steps": 0, "max_progress_reminders": 0}"#,
        )
        .expect("write zero cfg");
        let zero_cfg = load_config_from_candidates(Some(&zero_path), None, None);
        assert_eq!(zero_cfg.progress_remind_after_silent_steps, 0);
        assert_eq!(zero_cfg.max_progress_reminders, 0);

        let huge_path = dir.join("huge.json");
        fs::write(
            &huge_path,
            r#"{"progress_remind_after_silent_steps": 999, "max_progress_reminders": 999}"#,
        )
        .expect("write huge cfg");
        let huge_cfg = load_config_from_candidates(Some(&huge_path), None, None);
        assert_eq!(
            huge_cfg.progress_remind_after_silent_steps,
            MAX_SILENT_STEPS_HARD_CAP
        );
        assert_eq!(
            huge_cfg.max_progress_reminders,
            MAX_PROGRESS_REMINDERS_HARD_CAP
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_higher_priority_config_does_not_fall_through() {
        let dir = unique_tmp_dir("no-fallthrough");
        let explicit = dir.join("explicit.json");
        let plugin_dir = dir.join("plugin");
        fs::create_dir_all(&plugin_dir).expect("mkdir plugin");
        fs::write(&explicit, "{ broken json").expect("write broken");
        fs::write(plugin_dir.join("config.json"), r#"{"max_continues": 9}"#).expect("write lower");

        let cfg = load_config_from_candidates(Some(&explicit), Some(&plugin_dir), None);
        assert_eq!(cfg, Config::default());

        // Also test missing explicit does not fall through to plugin_data
        let missing = dir.join("does-not-exist.json");
        let cfg2 = load_config_from_candidates(Some(&missing), Some(&plugin_dir), None);
        assert_eq!(cfg2, Config::default());

        // Also test invalid plugin_data config does not fall through to ~/.gemini/config
        let home = dir.join("home");
        let global_dir = home.join(".gemini").join("config");
        fs::create_dir_all(&global_dir).expect("mkdir global");
        fs::write(plugin_dir.join("config.json"), "{ invalid").expect("write bad plugin");
        fs::write(
            global_dir.join("agy-anti-stall.json"),
            r#"{"max_continues": 8}"#,
        )
        .expect("write global");
        let cfg3 = load_config_from_candidates(None, Some(&plugin_dir), Some(&home));
        assert_eq!(cfg3, Config::default());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe_expanduser_blocks_double_slash_escape() {
        let home = Path::new("/Users/alice");
        assert_eq!(
            safe_expanduser("~//etc/passwd", Some(home)),
            PathBuf::from("/Users/alice/etc/passwd")
        );
        assert_eq!(
            safe_expanduser("~///", Some(home)),
            PathBuf::from("/Users/alice")
        );
        assert_eq!(
            safe_expanduser("~/sub/file", Some(home)),
            PathBuf::from("/Users/alice/sub/file")
        );
    }
}
