use std::path::PathBuf;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::SearchError;

pub const MAX_RESULTS_UPPER_BOUND: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchTab {
    Top,
    Latest,
    Photos,
    Videos,
}

impl SearchTab {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Latest => "latest",
            Self::Photos => "photos",
            Self::Videos => "videos",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, SearchError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "top" => Ok(Self::Top),
            "latest" => Ok(Self::Latest),
            "photos" => Ok(Self::Photos),
            "videos" => Ok(Self::Videos),
            other => Err(SearchError::Usage(format!(
                "Invalid tab '{other}'; expected one of: top, latest, photos, videos"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderName {
    TwitterCli,
    Xai,
}

impl ProviderName {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TwitterCli => "twitter_cli",
            Self::Xai => "xai",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, SearchError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "twitter_cli" => Ok(Self::TwitterCli),
            "xai" => Ok(Self::Xai),
            other => Err(SearchError::Usage(format!(
                "Invalid provider '{other}'; expected one of: auto, twitter_cli, xai"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderChoice {
    Auto,
    Explicit(ProviderName),
}

impl ProviderChoice {
    pub fn parse(raw: &str) -> Result<Self, SearchError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "twitter_cli" => Ok(Self::Explicit(ProviderName::TwitterCli)),
            "xai" => Ok(Self::Explicit(ProviderName::Xai)),
            other => Err(SearchError::Usage(format!(
                "Invalid provider '{other}'; expected one of: auto, twitter_cli, xai"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRequest {
    pub query: String,
    pub tab: SearchTab,
    pub from: Option<String>,
    pub to: Option<String>,
    pub lang: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub has: Vec<String>,
    pub exclude: Vec<String>,
    pub min_likes: Option<u64>,
    pub min_retweets: Option<u64>,
    pub max: Option<usize>,
    pub provider: ProviderChoice,
    pub config_path: Option<PathBuf>,
    pub lease_token: Option<String>,
    pub json: bool,
    pub dry_run: bool,
}

fn handle_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_]{1,15}$").expect("valid handle regex"))
}

fn lang_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z-]{1,14}$").expect("valid lang regex"))
}

fn validate_handle(raw: &str, flag: &str) -> Result<String, SearchError> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix('@').unwrap_or(trimmed);
    if !handle_re().is_match(stripped) {
        return Err(SearchError::Usage(format!(
            "Invalid handle for {flag}: '{raw}' (expected 1-15 ASCII letters, digits, or '_')"
        )));
    }
    Ok(stripped.to_string())
}

fn validate_lang(raw: &str) -> Result<String, SearchError> {
    let lower = raw.trim().to_ascii_lowercase();
    if !lang_re().is_match(&lower) {
        return Err(SearchError::Usage(format!("Invalid --lang value '{raw}'")));
    }
    Ok(lower)
}

fn is_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn validate_date(raw: &str, flag: &str) -> Result<String, SearchError> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return Err(SearchError::Usage(format!(
            "Invalid date for {flag}: '{raw}' (expected YYYY-MM-DD)"
        )));
    }
    let year: u32 = s[0..4]
        .parse()
        .map_err(|_| SearchError::Usage(format!("Invalid year for {flag}: '{raw}'")))?;
    let month: u32 = s[5..7]
        .parse()
        .map_err(|_| SearchError::Usage(format!("Invalid month for {flag}: '{raw}'")))?;
    let day: u32 = s[8..10]
        .parse()
        .map_err(|_| SearchError::Usage(format!("Invalid day for {flag}: '{raw}'")))?;

    if !(1..=12).contains(&month) {
        return Err(SearchError::Usage(format!(
            "Invalid month for {flag}: '{raw}'"
        )));
    }
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    };
    if day < 1 || day > max_day {
        return Err(SearchError::Usage(format!(
            "Invalid calendar date for {flag}: '{raw}'"
        )));
    }
    Ok(s.to_string())
}

/// Validate filters and compose the X search query in the exact order of `twitter_cli/search.py:96-128`.
pub fn compose_x_query(req: &SearchRequest) -> Result<String, SearchError> {
    if let Some(m) = req.max
        && (m == 0 || m > MAX_RESULTS_UPPER_BOUND)
    {
        return Err(SearchError::Usage(format!(
            "Invalid --max value {m}; expected 1..={MAX_RESULTS_UPPER_BOUND}"
        )));
    }

    let mut parts: Vec<String> = Vec::new();
    let base = req.query.trim();
    if !base.is_empty() {
        parts.push(base.to_string());
    }

    if let Some(from) = &req.from {
        parts.push(format!("from:{}", validate_handle(from, "--from")?));
    }
    if let Some(to) = &req.to {
        parts.push(format!("to:{}", validate_handle(to, "--to")?));
    }
    if let Some(lang) = &req.lang {
        parts.push(format!("lang:{}", validate_lang(lang)?));
    }

    let valid_since = match &req.since {
        Some(s) => Some(validate_date(s, "--since")?),
        None => None,
    };
    let valid_until = match &req.until {
        Some(u) => Some(validate_date(u, "--until")?),
        None => None,
    };
    if let (Some(s), Some(u)) = (&valid_since, &valid_until)
        && s > u
    {
        return Err(SearchError::Usage(format!(
            "Invalid date range: --since ({s}) must be <= --until ({u})"
        )));
    }
    if let Some(s) = valid_since {
        parts.push(format!("since:{s}"));
    }
    if let Some(u) = valid_until {
        parts.push(format!("until:{u}"));
    }

    for item in &req.has {
        let norm = item.trim().to_ascii_lowercase();
        match norm.as_str() {
            "links" | "images" | "videos" | "media" => parts.push(format!("filter:{norm}")),
            _ => {
                return Err(SearchError::Usage(format!(
                    "Invalid --has value '{item}'; expected one of: links, images, videos, media"
                )));
            }
        }
    }

    for item in &req.exclude {
        let norm = item.trim().to_ascii_lowercase();
        match norm.as_str() {
            "retweets" | "replies" | "links" => parts.push(format!("-filter:{norm}")),
            _ => {
                return Err(SearchError::Usage(format!(
                    "Invalid --exclude value '{item}'; expected one of: retweets, replies, links"
                )));
            }
        }
    }

    if let Some(min_likes) = req.min_likes {
        parts.push(format!("min_faves:{min_likes}"));
    }
    if let Some(min_retweets) = req.min_retweets {
        parts.push(format!("min_retweets:{min_retweets}"));
    }

    if parts.is_empty() {
        return Err(SearchError::Usage(
            "Empty search query: provide a keyword or at least one filter".to_string(),
        ));
    }

    Ok(parts.join(" "))
}
