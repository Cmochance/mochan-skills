//! Local configuration loader, atomic writers, and path/slug validators for Web Gemini review.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::orca_poll::GEMINI_APP_URL;
use crate::orca_snapshot::{contains_keyword_bounded, normalize_thinking_level};
use crate::router::ReviewTier;
use crate::web_state::SessionState;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafariDriverConfig {
    pub app_url: String,
    pub account_selector: Option<String>,
}

impl Default for SafariDriverConfig {
    fn default() -> Self {
        Self {
            app_url: GEMINI_APP_URL.to_string(),
            account_selector: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserDriver {
    OrcaBrowser,
    Chrome,
    Safari(SafariDriverConfig),
}

impl BrowserDriver {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OrcaBrowser => "orca-browser",
            Self::Chrome => "chrome",
            Self::Safari(_) => "safari",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "orca-browser" | "orca" => Ok(Self::OrcaBrowser),
            "chrome" | "chrome-computer-use" => Ok(Self::Chrome),
            "safari" | "safari-computer-use" => Ok(Self::Safari(SafariDriverConfig::default())),
            _ => Err(format!(
                "invalid driver '{raw}' (expected 'orca-browser', 'chrome', or 'safari')"
            )),
        }
    }
}

/// Validate and normalize a Gemini base app URL (`https://gemini.google.com/app` or
/// `https://gemini.google.com/u/<ASCII digits>/app`), rejecting query/fragment/port/credentials.
pub fn normalize_gemini_app_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(GEMINI_APP_URL.to_string());
    }
    let bad = || {
        format!(
            "invalid gemini_app_url '{raw}' (expected 'https://gemini.google.com/app' or 'https://gemini.google.com/u/<N>/app')"
        )
    };
    if trimmed.contains(['?', '#', '@'])
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(bad());
    }
    let stripped = trimmed.trim_end_matches('/');
    let origin = "https://gemini.google.com";
    let Some(path) = stripped
        .len()
        .gt(&origin.len())
        .then(|| &stripped[..origin.len()])
        .filter(|p| p.eq_ignore_ascii_case(origin))
        .map(|_| &stripped[origin.len()..])
    else {
        return Err(bad());
    };
    if path.eq_ignore_ascii_case("/app") {
        return Ok(GEMINI_APP_URL.to_string());
    }
    if path.len() > 3
        && path[..3].eq_ignore_ascii_case("/u/")
        && let Some((slot, tail)) = path[3..].split_once('/')
        && !slot.is_empty()
        && slot.bytes().all(|b| b.is_ascii_digit())
        && tail.eq_ignore_ascii_case("app")
    {
        return Ok(format!("{origin}/u/{slot}/app"));
    }
    Err(bad())
}

/// Extract the `<N>` multi-account slot from `https://gemini.google.com/u/<N>/app[/*]`.
pub fn extract_gemini_user_slot(app_url: &str) -> Option<&str> {
    let clean = app_url
        .trim()
        .split(['#', '?'])
        .next()?
        .trim_end_matches('/');
    let prefix = "https://gemini.google.com/u/";
    if clean.len() <= prefix.len() || !clean[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    let (slot, tail) = clean[prefix.len()..].split_once('/')?;
    if !slot.is_empty()
        && slot.bytes().all(|b| b.is_ascii_digit())
        && (tail.eq_ignore_ascii_case("app")
            || (tail.len() > 4 && tail[..4].eq_ignore_ascii_case("app/")))
    {
        Some(slot)
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveFallback {
    Notebook,
    Delete,
    Skip,
}

impl ArchiveFallback {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Notebook => "notebook",
            Self::Delete => "delete",
            Self::Skip => "skip",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "notebook" | "notebooks" => Ok(Self::Notebook),
            "delete" => Ok(Self::Delete),
            "skip" => Ok(Self::Skip),
            _ => Err(format!(
                "invalid archive_fallback '{raw}' (expected 'notebook', 'delete', or 'skip')"
            )),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TierThinkingConfig {
    pub standard: Option<String>,
    pub thorough: Option<String>,
    pub r2: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGeminiProfile {
    pub mode: &'static str,
    pub thinking: Option<&'static str>,
}

/// Normalize a Gemini mode token into `"auto"`, `"Chat"`, or `"Tasks"`.
pub fn normalize_gemini_mode(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Some("auto"),
        "chat" | "对话" => Some("Chat"),
        "task" | "tasks" | "任务" => Some("Tasks"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeRuntimePaths {
    pub osascript_bin: PathBuf,
    pub open_bin: PathBuf,
    pub local_state_path: Option<PathBuf>,
}

impl Default for ChromeRuntimePaths {
    fn default() -> Self {
        let local_state_path = user_home_dir()
            .map(|h| h.join("Library/Application Support/Google/Chrome/Local State"));
        Self {
            osascript_bin: PathBuf::from("/usr/bin/osascript"),
            open_bin: PathBuf::from("/usr/bin/open"),
            local_state_path,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebConfig {
    pub drive_root: PathBuf,
    pub state_dir: PathBuf,
    pub skill_src_dir: Option<PathBuf>,
    pub orca_bin: PathBuf,
    pub driver: BrowserDriver,
    pub chrome_profile: Option<String>,
    pub chrome_runtime: ChromeRuntimePaths,
    pub gemini_model: String,
    pub gemini_mode: String,
    pub gemini_thinking: Option<String>,
    pub gemini_thinking_by_tier: Option<TierThinkingConfig>,
    pub skill_handle: String,
    pub task_timeout_secs: u64,
    pub poll_interval_ms: u64,
    pub fallback_on_web_error: bool,
    pub archive_fallback: ArchiveFallback,
    pub stale_archive_days: u64,
}

fn parse_tier_thinking_override(raw: &str) -> Result<Option<&'static str>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("default")
    {
        return Ok(None);
    }
    normalize_thinking_level(trimmed).map(Some).ok_or_else(|| {
        format!(
            "invalid gemini_thinking_by_tier value '{trimmed}' (expected 'high', 'medium', 'low', or 'none')"
        )
    })
}

impl WebConfig {
    /// Resolve the canonical `Chat`-mode thinking level (`"high"`, `"medium"`, `"low"`, or `None`)
    /// for `(tier, round)`, validating both `gemini_thinking` and `gemini_thinking_by_tier`.
    ///
    /// # Errors
    /// Returns an error string when any configured thinking level token is unrecognized.
    pub fn resolve_chat_thinking_for_turn(
        &self,
        tier: ReviewTier,
        round: &str,
    ) -> Result<Option<&'static str>, String> {
        let mut tier_standard = None;
        let mut tier_thorough = None;
        let mut tier_r2 = None;
        if let Some(by_tier) = &self.gemini_thinking_by_tier {
            if let Some(raw) = by_tier.standard.as_deref() {
                tier_standard = Some(parse_tier_thinking_override(raw)?);
            }
            if let Some(raw) = by_tier.thorough.as_deref() {
                tier_thorough = Some(parse_tier_thinking_override(raw)?);
            }
            if let Some(raw) = by_tier.r2.as_deref() {
                tier_r2 = Some(parse_tier_thinking_override(raw)?);
            }
        }

        enum TopThinking {
            None,
            Auto,
            Fixed(&'static str),
        }
        let top = match self.gemini_thinking.as_deref() {
            None => TopThinking::None,
            Some(raw_level) => {
                let trimmed = raw_level.trim();
                if trimmed.is_empty()
                    || trimmed.eq_ignore_ascii_case("none")
                    || trimmed.eq_ignore_ascii_case("default")
                {
                    TopThinking::None
                } else if trimmed.eq_ignore_ascii_case("auto") {
                    TopThinking::Auto
                } else {
                    let canon = normalize_thinking_level(trimmed).ok_or_else(|| {
                        format!(
                            "invalid gemini_thinking '{raw_level}' (expected 'high', 'medium', 'low', 'auto', or 'none')"
                        )
                    })?;
                    TopThinking::Fixed(canon)
                }
            }
        };

        let is_r1 = round.trim().is_empty() || round.trim().eq_ignore_ascii_case("R1");
        if !is_r1 {
            if let Some(r2_val) = tier_r2 {
                return Ok(r2_val);
            }
        } else {
            let r1_override = match tier {
                ReviewTier::Thorough => tier_thorough,
                _ => tier_standard,
            };
            if let Some(val) = r1_override {
                return Ok(val);
            }
        }

        match top {
            TopThinking::None => Ok(None),
            TopThinking::Fixed(lvl) => Ok(Some(lvl)),
            TopThinking::Auto => {
                let is_carbon =
                    contains_keyword_bounded(&self.gemini_model.to_ascii_lowercase(), "carbon");
                if !is_carbon {
                    return Ok(None);
                }
                if !is_r1 {
                    return Ok(Some("low"));
                }
                Ok(Some(match tier {
                    ReviewTier::Thorough => "high",
                    ReviewTier::Standard => "medium",
                    ReviewTier::Quick | ReviewTier::Exempt | ReviewTier::Empty => "low",
                }))
            }
        }
    }

    /// Resolve the concrete Gemini `(mode, thinking)` profile for `(tier, round)`.
    ///
    /// # Errors
    /// Returns an error string when `gemini_thinking`, `gemini_thinking_by_tier`, or `gemini_mode` is invalid.
    pub fn resolve_profile_for_turn(
        &self,
        tier: ReviewTier,
        round: &str,
    ) -> Result<ResolvedGeminiProfile, String> {
        let chat_thinking = self.resolve_chat_thinking_for_turn(tier, round)?;
        let norm_mode = normalize_gemini_mode(&self.gemini_mode).ok_or_else(|| {
            format!(
                "invalid gemini_mode '{}' (expected 'auto', 'Chat', or 'Tasks')",
                self.gemini_mode.trim()
            )
        })?;
        let is_r1 = round.trim().is_empty() || round.trim().eq_ignore_ascii_case("R1");
        match norm_mode {
            "Tasks" => Ok(ResolvedGeminiProfile {
                mode: "Tasks",
                thinking: None,
            }),
            "Chat" => Ok(ResolvedGeminiProfile {
                mode: "Chat",
                thinking: chat_thinking,
            }),
            "auto" => {
                if is_r1 && tier == ReviewTier::Thorough {
                    Ok(ResolvedGeminiProfile {
                        mode: "Tasks",
                        thinking: None,
                    })
                } else {
                    Ok(ResolvedGeminiProfile {
                        mode: "Chat",
                        thinking: chat_thinking,
                    })
                }
            }
            _ => unreachable!("normalize_gemini_mode returns only auto, Chat, or Tasks"),
        }
    }

    /// Resolve the canonical thinking level (`"high"`, `"medium"`, `"low"`, or `None`) for `tier` on R1.
    ///
    /// # Errors
    /// Returns an error string when a configured thinking level or mode token is unrecognized.
    pub fn resolve_thinking_for_tier(
        &self,
        tier: ReviewTier,
    ) -> Result<Option<&'static str>, String> {
        self.resolve_profile_for_turn(tier, "R1")
            .map(|p| p.thinking)
    }

    /// Resolve effective Safari routing (`app_url` + optional `account_selector`), preferring
    /// persisted session state over the active `BrowserDriver::Safari` config, and refusing blind
    /// window selection when neither provides verified Safari routing.
    pub fn effective_safari_config(
        &self,
        state: Option<&SessionState>,
    ) -> Result<SafariDriverConfig, String> {
        let trim_opt = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        };
        if let Some(st) = state
            && (st.safari_app_url.is_some() || st.safari_account.is_some())
        {
            let app_url = match st.safari_app_url.as_deref() {
                Some(raw) => normalize_gemini_app_url(raw)?,
                None => match extract_gemini_user_slot(&st.session_url) {
                    Some(slot) => format!("https://gemini.google.com/u/{slot}/app"),
                    None => match &self.driver {
                        BrowserDriver::Safari(scfg) => normalize_gemini_app_url(&scfg.app_url)?,
                        _ => GEMINI_APP_URL.to_string(),
                    },
                },
            };
            return Ok(SafariDriverConfig {
                app_url,
                account_selector: trim_opt(&st.safari_account),
            });
        }
        if let BrowserDriver::Safari(scfg) = &self.driver {
            return Ok(SafariDriverConfig {
                app_url: normalize_gemini_app_url(&scfg.app_url)?,
                account_selector: trim_opt(&scfg.account_selector),
            });
        }
        Err("SAFARI_STATE_ROUTING_UNVERIFIED: cannot verify Safari app_url/account routing without saved safari_app_url/safari_account when current driver is not 'safari'".to_string())
    }
}

/// Validate a project, task, or round identifier against path traversal and shell/UI injection.
pub fn validate_slug(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if value.len() > 128 {
        return Err(format!("{label} exceeds 128 characters"));
    }
    if value == "." || value == ".." {
        return Err(format!("{label} must not be '.' or '..'"));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "{label} '{value}' contains invalid characters (allowed: ASCII alphanumeric, '.', '_', '-')"
        ));
    }
    Ok(())
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

pub fn expand_home(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = user_home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

pub fn default_config_path() -> Result<PathBuf, String> {
    if let Some(env_path) = std::env::var_os("AR_CONFIG_PATH")
        && !env_path.is_empty()
    {
        return Ok(PathBuf::from(env_path));
    }
    let home = user_home_dir()
        .ok_or_else(|| "HOME (or USERPROFILE) environment variable is not set".to_string())?;
    Ok(home.join(".config/adaptive-review/config.local.json"))
}

pub fn resolve_default_orca_bin(cfg_orca: Option<&str>) -> PathBuf {
    if let Some(raw) = cfg_orca
        && !raw.trim().is_empty()
    {
        return expand_home(raw.trim());
    }
    if let Some(env_orca) = std::env::var_os("ORCA_CLI_COMMAND")
        && !env_orca.is_empty()
    {
        return PathBuf::from(env_orca);
    }
    let mac_orca = PathBuf::from("/Applications/Orca.app/Contents/Resources/bin/orca");
    if mac_orca.exists() {
        return mac_orca;
    }
    PathBuf::from("orca")
}

/// Load `WebConfig` from an explicit JSON file or `~/.config/adaptive-review/config.local.json`.
pub fn load_web_config(explicit_path: Option<&Path>) -> Result<WebConfig, String> {
    let path = match explicit_path {
        Some(p) => p.to_path_buf(),
        None => default_config_path()?,
    };
    let raw = fs::read_to_string(&path).map_err(|e| {
        format!(
            "failed to read adaptive-review config '{}': {e}",
            path.display()
        )
    })?;
    let val: Value = serde_json::from_str(&raw).map_err(|e| {
        format!(
            "invalid JSON in adaptive-review config '{}': {e}",
            path.display()
        )
    })?;
    let obj = val
        .as_object()
        .ok_or_else(|| format!("config '{}' must be a JSON object", path.display()))?;

    let opt_str = |k: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let opt_typed_str = |k: &str| -> Result<Option<&str>, String> {
        match obj.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_str()
                .map(|s| {
                    let t = s.trim();
                    (!t.is_empty()).then_some(t)
                })
                .ok_or_else(|| format!("'{k}' in '{}' must be a string or null", path.display())),
        }
    };

    let drive_str = std::env::var("AR_DRIVE_ROOT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| opt_str("drive_root").map(ToOwned::to_owned))
        .ok_or_else(|| format!("missing required 'drive_root' in '{}'", path.display()))?;
    let drive_root = expand_home(drive_str.trim());
    let state_dir = opt_str("state_dir")
        .map(expand_home)
        .unwrap_or_else(|| expand_home("~/.orca/bots/reviewer/runs"));
    let skill_src_dir = opt_str("skill_src_dir").map(expand_home);
    let orca_bin = resolve_default_orca_bin(obj.get("orca_bin").and_then(Value::as_str));
    let chrome_profile = opt_str("chrome_profile").map(ToOwned::to_owned);
    let gemini_app_url = match opt_typed_str("gemini_app_url")? {
        Some(s) => normalize_gemini_app_url(s)?,
        None => GEMINI_APP_URL.to_string(),
    };
    let safari_account = opt_typed_str("safari_account")?
        .map(ToOwned::to_owned)
        .or_else(|| chrome_profile.clone());

    let driver = match obj.get("driver").and_then(Value::as_str) {
        Some(s) => match BrowserDriver::parse(s.trim())? {
            BrowserDriver::Safari(_) => BrowserDriver::Safari(SafariDriverConfig {
                app_url: gemini_app_url,
                account_selector: safari_account,
            }),
            other => other,
        },
        None => BrowserDriver::OrcaBrowser,
    };

    let mut chrome_runtime = ChromeRuntimePaths::default();
    if let Some(s) = opt_str("osascript_bin") {
        chrome_runtime.osascript_bin = expand_home(s);
    }
    if let Some(s) = opt_str("open_bin") {
        chrome_runtime.open_bin = expand_home(s);
    }
    if let Some(s) = opt_str("chrome_local_state") {
        chrome_runtime.local_state_path = Some(expand_home(s));
    }

    let gemini_model = opt_str("gemini_model").unwrap_or("Carbon").to_string();

    let gemini_mode = match obj.get("gemini_mode") {
        None | Some(Value::Null) => "auto".to_string(),
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                format!(
                    "'gemini_mode' in '{}' must be a string or null",
                    path.display()
                )
            })?;
            normalize_gemini_mode(s)
                .ok_or_else(|| {
                    format!(
                        "invalid 'gemini_mode' value '{}' in '{}' (expected 'auto', 'Chat', or 'Tasks')",
                        s.trim(),
                        path.display()
                    )
                })?
                .to_string()
        }
    };

    let gemini_thinking = match obj.get("gemini_thinking") {
        Some(Value::Null) => None,
        Some(v) => match v.as_str() {
            Some(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty()
                    || trimmed.eq_ignore_ascii_case("none")
                    || trimmed.eq_ignore_ascii_case("default")
                {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            None => {
                return Err(format!(
                    "'gemini_thinking' in '{}' must be a string or null",
                    path.display()
                ));
            }
        },
        None => {
            if contains_keyword_bounded(&gemini_model.to_ascii_lowercase(), "carbon") {
                match gemini_mode.as_str() {
                    "auto" => Some("auto".to_string()),
                    "Tasks" => None,
                    "Chat" => Some("medium".to_string()),
                    _ => None,
                }
            } else {
                None
            }
        }
    };

    let gemini_thinking_by_tier = match obj.get("gemini_thinking_by_tier") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let map_obj = v.as_object().ok_or_else(|| {
                format!(
                    "'gemini_thinking_by_tier' in '{}' must be a JSON object",
                    path.display()
                )
            })?;
            let parse_tier_entry = |key: &str| -> Result<Option<String>, String> {
                match map_obj.get(key) {
                    None | Some(Value::Null) => Ok(None),
                    Some(val) => {
                        let s = val.as_str().ok_or_else(|| {
                            format!(
                                "'gemini_thinking_by_tier.{key}' in '{}' must be a string or null",
                                path.display()
                            )
                        })?;
                        let t = s.trim();
                        if t.is_empty()
                            || t.eq_ignore_ascii_case("none")
                            || t.eq_ignore_ascii_case("default")
                        {
                            Ok(Some("none".to_string()))
                        } else if let Some(canon) = normalize_thinking_level(t) {
                            Ok(Some(canon.to_string()))
                        } else {
                            Err(format!(
                                "invalid 'gemini_thinking_by_tier.{key}' value '{t}' in '{}' (expected 'high', 'medium', 'low', or 'none')",
                                path.display()
                            ))
                        }
                    }
                }
            };
            Some(TierThinkingConfig {
                standard: parse_tier_entry("standard")?,
                thorough: parse_tier_entry("thorough")?,
                r2: parse_tier_entry("r2")?,
            })
        }
    };

    let skill_handle = obj
        .get("skill_handle")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("@adaptive-review")
        .to_string();

    let task_timeout_secs = match obj.get("task_timeout_secs").and_then(Value::as_u64) {
        Some(0) => 0,
        Some(secs) => secs.clamp(1, 14_400),
        None => 3600,
    };

    let poll_interval_ms = obj
        .get("poll_interval_ms")
        .and_then(Value::as_u64)
        .unwrap_or(1000)
        .clamp(20, 30_000);

    let fallback_on_web_error = obj
        .get("fallback_on_web_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let archive_fallback = match obj.get("archive_fallback") {
        None | Some(Value::Null) => ArchiveFallback::Notebook,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                format!(
                    "'archive_fallback' in '{}' must be a string or null",
                    path.display()
                )
            })?;
            ArchiveFallback::parse(s.trim())?
        }
    };

    let stale_archive_days = obj
        .get("stale_archive_days")
        .and_then(Value::as_u64)
        .unwrap_or(3);

    Ok(WebConfig {
        drive_root,
        state_dir,
        skill_src_dir,
        orca_bin,
        driver,
        chrome_profile,
        chrome_runtime,
        gemini_model,
        gemini_mode,
        gemini_thinking,
        gemini_thinking_by_tier,
        skill_handle,
        task_timeout_secs,
        poll_interval_ms,
        fallback_on_web_error,
        archive_fallback,
        stale_archive_days,
    })
}

pub fn atomic_write_private(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    atomic_write_with_mode(dest, bytes, 0o600)
}

pub fn atomic_write_shared_md(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    atomic_write_with_mode(dest, bytes, 0o644)
}

fn atomic_write_with_mode(dest: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let parent = dest
        .parent()
        .ok_or_else(|| format!("destination '{}' has no parent directory", dest.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create directory '{}': {e}", parent.display()))?;

    let base = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{base}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }

    let write_res = (|| -> Result<(), String> {
        let mut f = opts
            .open(&tmp_path)
            .map_err(|e| format!("failed to create temp file '{}': {e}", tmp_path.display()))?;
        f.write_all(bytes)
            .map_err(|e| format!("failed to write temp file '{}': {e}", tmp_path.display()))?;
        f.sync_all()
            .map_err(|e| format!("failed to fsync temp file '{}': {e}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(e) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to atomically replace '{}' from '{}': {e}",
            dest.display(),
            tmp_path.display()
        ));
    }
    Ok(())
}
