use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::error::SearchError;
use crate::isolation::expand_tilde;
use crate::query::{MAX_RESULTS_UPPER_BOUND, ProviderName};

const MAX_CONFIG_FILE_BYTES: u64 = 1_048_576;

pub const DEFAULT_STATE_DIR: &str = "~/.cache/x-post-reader/state";
pub const DEFAULT_OUTPUT_SPILL_DIR: &str = "~/.cache/x-search/out";
pub const DEFAULT_INLINE_MAX_CHARS: usize = 16_000;
pub const DEFAULT_MAX_RESULTS: usize = 15;
pub const DEFAULT_TWITTER_BIN: &str = "~/.local/bin/twitter";
pub const DEFAULT_MIN_INTERVAL_SECS: f64 = 2.5;
pub const DEFAULT_COOLDOWN_SECS: u64 = 900;
pub const DEFAULT_TIER3_TIMEOUT_SECS: u64 = 45;
pub const DEFAULT_XAI_MODEL: &str = "grok-4-1-fast";
pub const DEFAULT_CURL_BIN: &str = "curl";
pub const DEFAULT_XAI_TIMEOUT_SECS: u64 = 60;

fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RawTier3Config {
    pub enabled: Option<bool>,
    pub twitter_bin: Option<String>,
    pub cookie_source: Option<String>,
    pub auth_token: Option<String>,
    pub ct0: Option<String>,
    pub min_interval_seconds: Option<f64>,
    pub circuit_breaker_cooldown_seconds: Option<u64>,
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RawXaiConfig {
    pub enabled: Option<bool>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub curl_bin: Option<String>,
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RawSearchConfig {
    pub provider_order: Option<Vec<String>>,
    pub inherit_x_post_reader: Option<bool>,
    pub x_post_reader_config: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub proxy: Option<Option<String>>,
    pub state_dir: Option<String>,
    pub output_spill_dir: Option<String>,
    pub inline_max_chars: Option<usize>,
    pub default_max_results: Option<usize>,
    pub tier3: Option<RawTier3Config>,
    pub xai: Option<RawXaiConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RawReaderConfig {
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub proxy: Option<Option<String>>,
    pub state_dir: Option<String>,
    pub tier3: Option<RawTier3Config>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier3CookieSource {
    ConfigFile,
    Env,
}

impl Tier3CookieSource {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ConfigFile => "config_file",
            Self::Env => "env",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedTier3Config {
    pub enabled: bool,
    pub twitter_bin: String,
    pub cookie_source: Tier3CookieSource,
    pub auth_token: Option<String>,
    pub ct0: Option<String>,
    pub min_interval_seconds: f64,
    pub circuit_breaker_cooldown_seconds: u64,
    pub timeout_seconds: u64,
    pub credentials_source: Option<String>,
    pub credentials_issue: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ResolvedXaiConfig {
    pub enabled: bool,
    pub api_key: Option<String>,
    pub model: String,
    pub curl_bin: String,
    pub timeout_seconds: u64,
    pub key_source: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub provider_order: Vec<ProviderName>,
    pub inherit_x_post_reader: bool,
    pub user_config_used: Option<PathBuf>,
    pub x_post_reader_config_used: Option<PathBuf>,
    pub proxy: Option<String>,
    pub state_dir: PathBuf,
    pub output_spill_dir: PathBuf,
    pub inline_max_chars: usize,
    pub default_max_results: usize,
    pub tier3: ResolvedTier3Config,
    pub xai: ResolvedXaiConfig,
    pub known_secrets: Vec<String>,
}

/// Layer-3 default baseline matching `x-search/config.example.json` 1:1.
#[must_use]
pub fn default_config_template() -> RawSearchConfig {
    RawSearchConfig {
        provider_order: Some(vec!["twitter_cli".to_string(), "xai".to_string()]),
        inherit_x_post_reader: Some(true),
        x_post_reader_config: Some(String::new()),
        proxy: Some(None),
        state_dir: Some(DEFAULT_STATE_DIR.to_string()),
        output_spill_dir: Some(DEFAULT_OUTPUT_SPILL_DIR.to_string()),
        inline_max_chars: Some(DEFAULT_INLINE_MAX_CHARS),
        default_max_results: Some(DEFAULT_MAX_RESULTS),
        tier3: Some(RawTier3Config {
            enabled: Some(true),
            twitter_bin: Some(DEFAULT_TWITTER_BIN.to_string()),
            cookie_source: Some("config_file".to_string()),
            auth_token: Some(String::new()),
            ct0: Some(String::new()),
            min_interval_seconds: Some(DEFAULT_MIN_INTERVAL_SECS),
            circuit_breaker_cooldown_seconds: Some(DEFAULT_COOLDOWN_SECS),
            timeout_seconds: Some(DEFAULT_TIER3_TIMEOUT_SECS),
        }),
        xai: Some(RawXaiConfig {
            enabled: Some(true),
            api_key: Some(String::new()),
            model: Some(DEFAULT_XAI_MODEL.to_string()),
            curl_bin: Some(DEFAULT_CURL_BIN.to_string()),
            timeout_seconds: Some(DEFAULT_XAI_TIMEOUT_SECS),
        }),
    }
}

pub fn has_ascii_control(raw: &str) -> bool {
    raw.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn is_valid_secret_tok(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && !trimmed.starts_with('<')
}

fn push_secret_variants(secrets: &mut Vec<String>, raw: &str) {
    if !raw.is_empty() {
        secrets.push(raw.to_string());
    }
    let trimmed = raw.trim();
    if !trimmed.is_empty() && trimmed != raw {
        secrets.push(trimmed.to_string());
    }
}

fn push_proxy_secret_variants(secrets: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    let after_scheme = match trimmed.find("://") {
        Some(idx) => &trimmed[idx + 3..],
        None => trimmed,
    };
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if let Some(at_idx) = authority.rfind('@') {
        let userinfo = &authority[..at_idx];
        if !userinfo.is_empty() {
            push_secret_variants(secrets, userinfo);
            if let Some((_, pass)) = userinfo.split_once(':')
                && !pass.is_empty()
            {
                push_secret_variants(secrets, pass);
            }
        }
    }
}

fn has_allowed_proxy_scheme(val: &str) -> bool {
    let lower = val.to_ascii_lowercase();
    [
        "http://",
        "https://",
        "socks4://",
        "socks4a://",
        "socks5://",
        "socks5h://",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn derive_exe_skill_root(binary_path: Option<&Path>) -> Option<PathBuf> {
    let path = binary_path?;
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let bin_dir = canon.parent()?;
    if bin_dir.file_name() != Some(OsStr::new("bin")) {
        return None;
    }
    let skill_root = bin_dir.parent()?;
    let skill_md = skill_root.join("SKILL.md");
    match fs::metadata(&skill_md) {
        Ok(meta) if meta.is_file() => Some(skill_root.to_path_buf()),
        _ => None,
    }
}

fn read_json_config_file<T: for<'de> Deserialize<'de>>(
    path: &Path,
    label: &str,
) -> Result<T, SearchError> {
    let meta = fs::metadata(path).map_err(|e| {
        SearchError::Unavailable(format!("Cannot read {label} '{}': {e}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(SearchError::Unavailable(format!(
            "{label} '{}' is not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_CONFIG_FILE_BYTES {
        return Err(SearchError::Unavailable(format!(
            "{label} '{}' exceeds maximum size ({MAX_CONFIG_FILE_BYTES} bytes)",
            path.display()
        )));
    }
    let raw = fs::read_to_string(path).map_err(|e| {
        SearchError::Unavailable(format!("Failed reading {label} '{}': {e}", path.display()))
    })?;
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
        SearchError::Unavailable(format!("Invalid JSON in {label} '{}': {e}", path.display()))
    })?;
    if !value.is_object() {
        return Err(SearchError::Unavailable(format!(
            "{label} '{}' root must be a JSON object",
            path.display()
        )));
    }
    serde_json::from_value(value).map_err(|e| {
        SearchError::Unavailable(format!(
            "Invalid schema in {label} '{}': {e}",
            path.display()
        ))
    })
}

fn validate_cookie_source(raw: &str, source_label: &str) -> Result<Tier3CookieSource, SearchError> {
    if has_ascii_control(raw) {
        return Err(SearchError::IsolationViolation(format!(
            "Invalid control character in {source_label} tier3.cookie_source"
        )));
    }
    match raw.trim().to_ascii_lowercase().as_str() {
        "config_file" => Ok(Tier3CookieSource::ConfigFile),
        "env" => Ok(Tier3CookieSource::Env),
        other => Err(SearchError::IsolationViolation(format!(
            "Forbidden cookie_source '{other}' in {source_label} (only 'config_file' or 'env' allowed; 'browser' is strictly blocked)"
        ))),
    }
}

fn validate_provider_order(raw_list: &[String]) -> Result<Vec<ProviderName>, SearchError> {
    if raw_list.is_empty() {
        return Err(SearchError::Unavailable(
            "Invalid provider_order: must be a non-empty array".to_string(),
        ));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw_list.len());
    for item in raw_list {
        let provider = match item.trim().to_ascii_lowercase().as_str() {
            "twitter_cli" => ProviderName::TwitterCli,
            "xai" => ProviderName::Xai,
            other => {
                return Err(SearchError::Unavailable(format!(
                    "Invalid provider '{other}' in provider_order (expected 'twitter_cli' or 'xai')"
                )));
            }
        };
        if !seen.insert(provider) {
            return Err(SearchError::Unavailable(format!(
                "Duplicate provider '{}' in provider_order",
                provider.as_str()
            )));
        }
        out.push(provider);
    }
    Ok(out)
}

fn validate_proxy_field(
    proxy: &Option<Option<String>>,
    label: &str,
) -> Result<Option<Option<String>>, SearchError> {
    match proxy {
        None => Ok(None),
        Some(None) => Ok(Some(None)),
        Some(Some(raw)) => {
            if has_ascii_control(raw) {
                return Err(SearchError::Unavailable(format!(
                    "Invalid control character in {label} proxy"
                )));
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok(Some(None))
            } else if !has_allowed_proxy_scheme(trimmed) {
                Err(SearchError::Unavailable(format!(
                    "Invalid proxy scheme in {label} (expected http://, https://, socks4://, socks4a://, socks5://, or socks5h://)"
                )))
            } else {
                Ok(Some(Some(trimmed.to_string())))
            }
        }
    }
}

fn non_empty_trimmed(opt: &Option<String>) -> Option<String> {
    opt.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// Resolve configuration strictly across the 3 layers:
/// Layer 1 (`raw_user`) -> Layer 2 (`raw_reader` when inheritance enabled) -> Layer 3 built-in defaults.
pub fn resolve_config(
    explicit_config: Option<&Path>,
    env_map: &BTreeMap<String, String>,
    binary_path: Option<&Path>,
) -> Result<ResolvedConfig, SearchError> {
    let exe_skill_root = derive_exe_skill_root(binary_path);

    // Layer 1: explicit user config ONLY (never auto-discover config.example.json into Layer 1)
    let (raw_user, user_config_used): (Option<RawSearchConfig>, Option<PathBuf>) =
        if let Some(p) = explicit_config {
            let expanded = expand_tilde(&p.to_string_lossy(), env_map);
            let cfg = read_json_config_file(&expanded, "--config")?;
            (Some(cfg), Some(expanded))
        } else if let Some(env_cfg) = env_map.get("X_SEARCH_CONFIG").filter(|s| !s.is_empty()) {
            if has_ascii_control(env_cfg) {
                return Err(SearchError::Unavailable(
                    "Invalid control character in X_SEARCH_CONFIG".to_string(),
                ));
            }
            let trimmed = env_cfg.trim();
            if trimmed.is_empty() {
                (None, None)
            } else {
                let expanded = expand_tilde(trimmed, env_map);
                let cfg = read_json_config_file(&expanded, "X_SEARCH_CONFIG")?;
                (Some(cfg), Some(expanded))
            }
        } else {
            let mut found: Option<(RawSearchConfig, PathBuf)> = None;
            if let Some(root) = &exe_skill_root {
                let candidate = root.join("config.local.json");
                if candidate.exists() {
                    let cfg = read_json_config_file(&candidate, "x-search config.local.json")?;
                    found = Some((cfg, candidate));
                }
            }
            if found.is_none() {
                let candidate = expand_tilde("~/.config/x-search/config.local.json", env_map);
                if candidate.exists() {
                    let cfg =
                        read_json_config_file(&candidate, "~/.config/x-search/config.local.json")?;
                    found = Some((cfg, candidate));
                }
            }
            match found {
                Some((cfg, path)) => (Some(cfg), Some(path)),
                None => (None, None),
            }
        };

    // Layer 2: optional read-only inheritance from x-post-reader/config.local.json
    let inherit_x_post_reader = raw_user
        .as_ref()
        .and_then(|u| u.inherit_x_post_reader)
        .unwrap_or(true);

    let (raw_reader, x_post_reader_config_used): (Option<RawReaderConfig>, Option<PathBuf>) =
        if inherit_x_post_reader {
            if let Some(explicit_reader) = raw_user
                .as_ref()
                .and_then(|u| u.x_post_reader_config.as_deref())
                .filter(|s| !s.is_empty())
            {
                if has_ascii_control(explicit_reader) {
                    return Err(SearchError::Unavailable(
                        "Invalid control character in x_post_reader_config".to_string(),
                    ));
                }
                let trimmed = explicit_reader.trim();
                if trimmed.is_empty() {
                    (None, None)
                } else {
                    let expanded = expand_tilde(trimmed, env_map);
                    let cfg = read_json_config_file(&expanded, "x_post_reader_config")?;
                    (Some(cfg), Some(expanded))
                }
            } else {
                let mut candidates: Vec<PathBuf> = Vec::new();
                if let Some(root) = &exe_skill_root
                    && let Some(parent) = root.parent()
                {
                    candidates.push(parent.join("x-post-reader").join("config.local.json"));
                }
                candidates.push(expand_tilde(
                    "~/.gemini/config/skills/x-post-reader/config.local.json",
                    env_map,
                ));
                candidates.push(expand_tilde(
                    "~/.claude/skills/x-post-reader/config.local.json",
                    env_map,
                ));

                let mut found: Option<(RawReaderConfig, PathBuf)> = None;
                for cand in candidates {
                    if cand.exists() {
                        let cfg = read_json_config_file(&cand, "x-post-reader config.local.json")?;
                        found = Some((cfg, cand));
                        break;
                    }
                }
                match found {
                    Some((cfg, path)) => (Some(cfg), Some(path)),
                    None => (None, None),
                }
            }
        } else {
            (None, None)
        };

    // Collect known secrets across all loaded sources & env BEFORE further validation
    let mut known_secrets: Vec<String> = Vec::new();
    if let Some(u) = &raw_user {
        if let Some(t3) = &u.tier3 {
            if let Some(tok) = &t3.auth_token {
                push_secret_variants(&mut known_secrets, tok);
            }
            if let Some(ct0) = &t3.ct0 {
                push_secret_variants(&mut known_secrets, ct0);
            }
        }
        if let Some(xai) = &u.xai
            && let Some(k) = &xai.api_key
        {
            push_secret_variants(&mut known_secrets, k);
        }
        if let Some(Some(p)) = &u.proxy {
            push_proxy_secret_variants(&mut known_secrets, p);
        }
    }
    if let Some(r) = &raw_reader {
        if let Some(t3) = &r.tier3 {
            if let Some(tok) = &t3.auth_token {
                push_secret_variants(&mut known_secrets, tok);
            }
            if let Some(ct0) = &t3.ct0 {
                push_secret_variants(&mut known_secrets, ct0);
            }
        }
        if let Some(Some(p)) = &r.proxy {
            push_proxy_secret_variants(&mut known_secrets, p);
        }
    }
    for env_key in ["TWITTER_AUTH_TOKEN", "TWITTER_CT0", "XAI_API_KEY"] {
        if let Some(v) = env_map.get(env_key) {
            push_secret_variants(&mut known_secrets, v);
        }
    }
    if let Some(p) = env_map.get("TWITTER_PROXY") {
        push_proxy_secret_variants(&mut known_secrets, p);
    }

    // Per-source independent pre-validation (runs BEFORE any credential check or fallback)
    let provider_order = match raw_user.as_ref().and_then(|u| u.provider_order.as_ref()) {
        Some(list) => validate_provider_order(list)?,
        None => vec![ProviderName::TwitterCli, ProviderName::Xai],
    };

    let user_cookie_source = match raw_user
        .as_ref()
        .and_then(|u| u.tier3.as_ref())
        .and_then(|t3| t3.cookie_source.as_deref())
    {
        Some(raw_cs) => Some(validate_cookie_source(raw_cs, "user config")?),
        None => None,
    };
    let reader_cookie_source = match raw_reader
        .as_ref()
        .and_then(|r| r.tier3.as_ref())
        .and_then(|t3| t3.cookie_source.as_deref())
    {
        Some(raw_cs) => Some(validate_cookie_source(raw_cs, "x-post-reader config")?),
        None => None,
    };

    let user_proxy = match raw_user.as_ref() {
        Some(u) => validate_proxy_field(&u.proxy, "user config")?,
        None => None,
    };
    let reader_proxy = match raw_reader.as_ref() {
        Some(r) => validate_proxy_field(&r.proxy, "x-post-reader config")?,
        None => None,
    };

    // Merge non-credential fields: Layer 1 (raw_user) -> Layer 2 (raw_reader) -> Layer 3 (defaults)
    let proxy = match user_proxy {
        Some(p) => p,
        None => reader_proxy.flatten(),
    };

    let state_dir_raw = raw_user
        .as_ref()
        .and_then(|u| non_empty_trimmed(&u.state_dir))
        .or_else(|| {
            raw_reader
                .as_ref()
                .and_then(|r| non_empty_trimmed(&r.state_dir))
        })
        .unwrap_or_else(|| DEFAULT_STATE_DIR.to_string());
    if has_ascii_control(&state_dir_raw) {
        return Err(SearchError::Unavailable(
            "Invalid control character in state_dir".to_string(),
        ));
    }
    let state_dir = expand_tilde(&state_dir_raw, env_map);

    let output_spill_dir_raw = raw_user
        .as_ref()
        .and_then(|u| non_empty_trimmed(&u.output_spill_dir))
        .unwrap_or_else(|| DEFAULT_OUTPUT_SPILL_DIR.to_string());
    if has_ascii_control(&output_spill_dir_raw) {
        return Err(SearchError::Unavailable(
            "Invalid control character in output_spill_dir".to_string(),
        ));
    }
    let output_spill_dir = expand_tilde(&output_spill_dir_raw, env_map);

    let inline_max_chars = raw_user
        .as_ref()
        .and_then(|u| u.inline_max_chars)
        .unwrap_or(DEFAULT_INLINE_MAX_CHARS);
    if inline_max_chars == 0 {
        return Err(SearchError::Unavailable(
            "inline_max_chars must be > 0".to_string(),
        ));
    }

    let default_max_results = raw_user
        .as_ref()
        .and_then(|u| u.default_max_results)
        .unwrap_or(DEFAULT_MAX_RESULTS);
    if default_max_results == 0 || default_max_results > MAX_RESULTS_UPPER_BOUND {
        return Err(SearchError::Unavailable(format!(
            "default_max_results must be within 1..={MAX_RESULTS_UPPER_BOUND}"
        )));
    }

    let user_t3 = raw_user.as_ref().and_then(|u| u.tier3.as_ref());
    let reader_t3 = raw_reader.as_ref().and_then(|r| r.tier3.as_ref());

    let twitter_bin = user_t3
        .and_then(|t| non_empty_trimmed(&t.twitter_bin))
        .or_else(|| reader_t3.and_then(|t| non_empty_trimmed(&t.twitter_bin)))
        .unwrap_or_else(|| DEFAULT_TWITTER_BIN.to_string());
    if has_ascii_control(&twitter_bin) {
        return Err(SearchError::Unavailable(
            "Invalid control character in tier3.twitter_bin".to_string(),
        ));
    }

    let min_interval_seconds = user_t3
        .and_then(|t| t.min_interval_seconds)
        .or_else(|| reader_t3.and_then(|t| t.min_interval_seconds))
        .unwrap_or(DEFAULT_MIN_INTERVAL_SECS);
    if !min_interval_seconds.is_finite() || min_interval_seconds < 0.0 {
        return Err(SearchError::Unavailable(
            "tier3.min_interval_seconds must be a finite non-negative number".to_string(),
        ));
    }

    let circuit_breaker_cooldown_seconds = user_t3
        .and_then(|t| t.circuit_breaker_cooldown_seconds)
        .or_else(|| reader_t3.and_then(|t| t.circuit_breaker_cooldown_seconds))
        .unwrap_or(DEFAULT_COOLDOWN_SECS);

    let tier3_timeout_seconds = user_t3
        .and_then(|t| t.timeout_seconds)
        .or_else(|| reader_t3.and_then(|t| t.timeout_seconds))
        .unwrap_or(DEFAULT_TIER3_TIMEOUT_SECS);
    if tier3_timeout_seconds == 0 {
        return Err(SearchError::Unavailable(
            "tier3.timeout_seconds must be > 0".to_string(),
        ));
    }

    // Tier3 enabled switch & whole-pair credential ownership (NO cross-source mixing)
    let tier3_enabled: bool;
    let mut tier3_cookie_source = Tier3CookieSource::ConfigFile;
    let mut tier3_auth_token: Option<String> = None;
    let mut tier3_ct0: Option<String> = None;
    let mut tier3_cred_source: Option<String> = None;
    let mut tier3_cred_issue: Option<String> = None;

    if user_t3.and_then(|t| t.enabled) == Some(false) {
        tier3_enabled = false;
        tier3_cred_issue = Some("tier3_disabled".to_string());
    } else {
        let user_has_any_cred = user_t3.is_some_and(|t| {
            t.auth_token
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || t.ct0.as_deref().is_some_and(|s| !s.trim().is_empty())
        });
        let user_explicit_env = user_cookie_source == Some(Tier3CookieSource::Env);

        if user_has_any_cred || user_explicit_env || raw_reader.is_none() {
            // Branch A: user config takes ownership (or no reader config exists)
            tier3_enabled = true;
            tier3_cookie_source = user_cookie_source.unwrap_or(Tier3CookieSource::ConfigFile);
            if tier3_cookie_source == Tier3CookieSource::ConfigFile {
                let raw_tok = user_t3.and_then(|t| t.auth_token.as_deref());
                let raw_ct0 = user_t3.and_then(|t| t.ct0.as_deref());
                if raw_tok.is_some_and(has_ascii_control) || raw_ct0.is_some_and(has_ascii_control)
                {
                    return Err(SearchError::Unavailable(
                        "Invalid control character in user tier3 credentials".to_string(),
                    ));
                }
                match (raw_tok, raw_ct0) {
                    (Some(tok), Some(ct0))
                        if is_valid_secret_tok(tok) && is_valid_secret_tok(ct0) =>
                    {
                        tier3_auth_token = Some(tok.trim().to_string());
                        tier3_ct0 = Some(ct0.trim().to_string());
                        tier3_cred_source = Some("config_file".to_string());
                    }
                    _ => {
                        tier3_cred_issue = Some("alt_account_cookie_not_configured".to_string());
                    }
                }
            }
        } else {
            // Branch B: inherit from x-post-reader
            if reader_t3.and_then(|t| t.enabled) == Some(false) {
                tier3_enabled = false;
                tier3_cred_issue = Some("tier3_disabled".to_string());
            } else {
                tier3_enabled = true;
                tier3_cookie_source = reader_cookie_source.unwrap_or(Tier3CookieSource::ConfigFile);
                if tier3_cookie_source == Tier3CookieSource::ConfigFile {
                    let raw_tok = reader_t3.and_then(|t| t.auth_token.as_deref());
                    let raw_ct0 = reader_t3.and_then(|t| t.ct0.as_deref());
                    if raw_tok.is_some_and(has_ascii_control)
                        || raw_ct0.is_some_and(has_ascii_control)
                    {
                        return Err(SearchError::Unavailable(
                            "Invalid control character in x-post-reader tier3 credentials"
                                .to_string(),
                        ));
                    }
                    match (raw_tok, raw_ct0) {
                        (Some(tok), Some(ct0))
                            if is_valid_secret_tok(tok) && is_valid_secret_tok(ct0) =>
                        {
                            tier3_auth_token = Some(tok.trim().to_string());
                            tier3_ct0 = Some(ct0.trim().to_string());
                            tier3_cred_source = Some("inherited:x-post-reader".to_string());
                        }
                        _ => {
                            tier3_cred_issue =
                                Some("alt_account_cookie_not_configured".to_string());
                        }
                    }
                }
            }
        }

        if tier3_enabled && tier3_cookie_source == Tier3CookieSource::Env {
            let env_tok = env_map.get("TWITTER_AUTH_TOKEN").map(String::as_str);
            let env_ct0 = env_map.get("TWITTER_CT0").map(String::as_str);
            if env_tok.is_some_and(|s| !s.is_empty() && has_ascii_control(s))
                || env_ct0.is_some_and(|s| !s.is_empty() && has_ascii_control(s))
            {
                return Err(SearchError::Unavailable(
                    "Invalid control character in TWITTER_AUTH_TOKEN or TWITTER_CT0".to_string(),
                ));
            }
            match (env_tok, env_ct0) {
                (Some(tok), Some(ct0)) if is_valid_secret_tok(tok) && is_valid_secret_tok(ct0) => {
                    tier3_auth_token = Some(tok.trim().to_string());
                    tier3_ct0 = Some(ct0.trim().to_string());
                    tier3_cred_source = Some("env".to_string());
                }
                _ => {
                    tier3_cred_issue = Some("env_cookie_not_configured".to_string());
                }
            }
        }
    }

    // xai config: file key wins over XAI_API_KEY env; pre-trim control-char gate on selected raw value
    let user_xai = raw_user.as_ref().and_then(|u| u.xai.as_ref());
    let xai_enabled = user_xai.and_then(|x| x.enabled).unwrap_or(true);
    let xai_model = user_xai
        .and_then(|x| non_empty_trimmed(&x.model))
        .unwrap_or_else(|| DEFAULT_XAI_MODEL.to_string());
    let xai_curl_bin = user_xai
        .and_then(|x| non_empty_trimmed(&x.curl_bin))
        .unwrap_or_else(|| DEFAULT_CURL_BIN.to_string());
    if has_ascii_control(&xai_curl_bin) {
        return Err(SearchError::Unavailable(
            "Invalid control character in xai.curl_bin".to_string(),
        ));
    }
    let xai_timeout_seconds = user_xai
        .and_then(|x| x.timeout_seconds)
        .unwrap_or(DEFAULT_XAI_TIMEOUT_SECS);
    if xai_timeout_seconds == 0 {
        return Err(SearchError::Unavailable(
            "xai.timeout_seconds must be > 0".to_string(),
        ));
    }

    let mut xai_api_key: Option<String> = None;
    let mut xai_key_source: Option<String> = None;
    if xai_enabled {
        if let Some(file_raw) = user_xai.and_then(|x| x.api_key.as_deref()) {
            if has_ascii_control(file_raw) {
                return Err(SearchError::Unavailable(
                    "Invalid control character in xai.api_key".to_string(),
                ));
            }
            if is_valid_secret_tok(file_raw) {
                xai_api_key = Some(file_raw.trim().to_string());
                xai_key_source = Some("config_file".to_string());
            }
        }
        if xai_api_key.is_none()
            && let Some(env_raw) = env_map.get("XAI_API_KEY").map(String::as_str)
            && !env_raw.is_empty()
        {
            if has_ascii_control(env_raw) {
                return Err(SearchError::Unavailable(
                    "Invalid control character in XAI_API_KEY".to_string(),
                ));
            }
            if is_valid_secret_tok(env_raw) {
                xai_api_key = Some(env_raw.trim().to_string());
                xai_key_source = Some("env".to_string());
            }
        }
    }

    Ok(ResolvedConfig {
        provider_order,
        inherit_x_post_reader,
        user_config_used,
        x_post_reader_config_used,
        proxy,
        state_dir,
        output_spill_dir,
        inline_max_chars,
        default_max_results,
        tier3: ResolvedTier3Config {
            enabled: tier3_enabled,
            twitter_bin,
            cookie_source: tier3_cookie_source,
            auth_token: tier3_auth_token,
            ct0: tier3_ct0,
            min_interval_seconds,
            circuit_breaker_cooldown_seconds,
            timeout_seconds: tier3_timeout_seconds,
            credentials_source: tier3_cred_source,
            credentials_issue: tier3_cred_issue,
        },
        xai: ResolvedXaiConfig {
            enabled: xai_enabled,
            api_key: xai_api_key,
            model: xai_model,
            curl_bin: xai_curl_bin,
            timeout_seconds: xai_timeout_seconds,
            key_source: xai_key_source,
        },
        known_secrets,
    })
}
