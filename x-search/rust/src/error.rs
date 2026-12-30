use std::fmt;
use std::sync::OnceLock;

use regex::Regex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchError {
    Usage(String),
    Unavailable(String),
    IsolationViolation(String),
    StateCorrupt(String),
    CircuitBreakerOpen {
        remaining_secs: u64,
    },
    LeaseBusy {
        holder: Option<String>,
        remaining_secs: Option<u64>,
    },
    LeaseExpired,
    ProviderFailed {
        provider: String,
        code: String,
        message: String,
    },
    Io(String),
}

impl SearchError {
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => 2,
            Self::Unavailable(_)
            | Self::IsolationViolation(_)
            | Self::StateCorrupt(_)
            | Self::CircuitBreakerOpen { .. } => 3,
            Self::LeaseBusy { .. } | Self::LeaseExpired => 4,
            Self::ProviderFailed { .. } | Self::Io(_) => 1,
        }
    }

    #[must_use]
    pub fn error_code(&self) -> &'static str {
        match self {
            Self::Usage(_) => "usage",
            Self::Unavailable(_) => "unavailable",
            Self::IsolationViolation(_) => "isolation_violation",
            Self::StateCorrupt(_) => "state_corrupt",
            Self::CircuitBreakerOpen { .. } => "circuit_breaker_open",
            Self::LeaseBusy { .. } => "lease_busy",
            Self::LeaseExpired => "lease_expired",
            Self::ProviderFailed { .. } => "provider_failed",
            Self::Io(_) => "io_error",
        }
    }
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg)
            | Self::Unavailable(msg)
            | Self::IsolationViolation(msg)
            | Self::StateCorrupt(msg)
            | Self::Io(msg) => f.write_str(msg),
            Self::CircuitBreakerOpen { remaining_secs } => {
                write!(f, "circuit_breaker_open:{remaining_secs}s")
            }
            Self::LeaseBusy {
                holder: Some(holder),
                remaining_secs: Some(remaining_secs),
            } => write!(f, "lease_busy:held_by={holder},remaining={remaining_secs}s"),
            Self::LeaseBusy { .. } => f.write_str("lease_busy:lock_contended"),
            Self::LeaseExpired => f.write_str(
                "lease_expired:provided --lease-token is no longer active; re-acquire lease before searching",
            ),
            Self::ProviderFailed {
                provider,
                code,
                message,
            } => write!(f, "{provider} ({code}): {message}"),
        }
    }
}

impl std::error::Error for SearchError {}

fn proxy_creds_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)((?:https?|socks[45][ah]?)://)[^\s/?#]+@")
            .expect("valid proxy credential regex")
    })
}

/// Redact all known non-empty secrets and proxy userinfo credentials before returning errors or logs.
#[must_use]
pub fn redact_secrets(input: &str, secrets: &[String]) -> String {
    let mut out = input.to_string();
    let mut ordered: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    ordered.sort_by_key(|s| std::cmp::Reverse(s.len()));
    ordered.dedup();
    for secret in ordered {
        if out.contains(secret) {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    proxy_creds_re()
        .replace_all(&out, "${1}[REDACTED]@")
        .into_owned()
}
