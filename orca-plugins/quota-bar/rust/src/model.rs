use std::env;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::cache::default_cache_path;

pub const ICON_AGY: char = '\u{E900}';
pub const ICON_CODEX: char = '\u{E901}';
pub const ICON_KIRO: char = '\u{E902}';
pub const ICON_OPENCODE: char = '\u{E903}';
pub const ICON_E2B: char = '\u{E904}';

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StatusTone {
    Neutral,
    Success,
    Warning,
    Danger,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DisplayMode {
    Remaining,
    Used,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ProbeErrorCode {
    CliUnavailable,
    CliVersionTooOld,
    AuthMissing,
    InvalidRegion,
    UnsafeHeaderOrPayload,
    RedirectRefused,
    HttpUnauthorized,
    HttpForbidden,
    HttpRateLimited,
    HttpStatusFailure,
    MalformedResponse,
    SqliteBusy,
    SqliteUnreadable,
    DeadlineExceeded,
    SubprocessFailed,
}

impl ProbeErrorCode {
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::CliUnavailable => "cli_unavailable",
            Self::CliVersionTooOld => "cli_version_too_old",
            Self::AuthMissing => "auth_missing",
            Self::InvalidRegion => "invalid_region",
            Self::UnsafeHeaderOrPayload => "unsafe_header_or_payload",
            Self::RedirectRefused => "redirect_refused",
            Self::HttpUnauthorized => "http_401",
            Self::HttpForbidden => "http_403",
            Self::HttpRateLimited => "http_429",
            Self::HttpStatusFailure => "http_error",
            Self::MalformedResponse => "malformed_response",
            Self::SqliteBusy => "sqlite_busy",
            Self::SqliteUnreadable => "sqlite_unreadable",
            Self::DeadlineExceeded => "timeout",
            Self::SubprocessFailed => "subprocess_failed",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct PoolWindow {
    pub used_pct: f64,
    pub resets_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CodexPlanTierCode {
    #[default]
    Unknown,
    Free,
    Plus,
    Pro,
    Team,
    Enterprise,
}

impl CodexPlanTierCode {
    pub fn from_raw(raw: Option<&str>) -> Self {
        let Some(s) = raw else {
            return Self::Unknown;
        };
        match s.trim().to_ascii_lowercase().as_str() {
            "free" => Self::Free,
            "plus" => Self::Plus,
            "pro" => Self::Pro,
            "team" => Self::Team,
            "enterprise" => Self::Enterprise,
            _ => Self::Unknown,
        }
    }

    pub const fn display_name(self) -> Option<&'static str> {
        match self {
            Self::Unknown => None,
            Self::Free => Some("Free"),
            Self::Plus => Some("Plus"),
            Self::Pro => Some("Pro"),
            Self::Team => Some("Team"),
            Self::Enterprise => Some("Enterprise"),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum KiroAccountingMode {
    PlanPrimary,
    TrialPrimary,
    GrantsOnly,
    #[default]
    UnknownLimit,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgSnapshot {
    pub gemini_5h: Option<PoolWindow>,
    pub gemini_7d: Option<PoolWindow>,
    pub third_party_5h: Option<PoolWindow>,
    pub third_party_7d: Option<PoolWindow>,
    pub updated_at_ms: i64,
    pub stale: bool,
    pub diag: Option<ProbeErrorCode>,
}

impl AgSnapshot {
    pub fn has_any_pool(&self) -> bool {
        self.gemini_5h.is_some()
            || self.gemini_7d.is_some()
            || self.third_party_5h.is_some()
            || self.third_party_7d.is_some()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CodexSnapshot {
    pub session_5h: Option<PoolWindow>,
    pub weekly_7d: Option<PoolWindow>,
    pub plan_tier: CodexPlanTierCode,
    pub updated_at_ms: i64,
    pub stale: bool,
    pub diag: Option<ProbeErrorCode>,
}

impl CodexSnapshot {
    pub fn has_any_window(&self) -> bool {
        self.session_5h.is_some() || self.weekly_7d.is_some()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct KiroSnapshot {
    pub mode: KiroAccountingMode,
    pub plan_used: f64,
    pub plan_limit: f64,
    pub bonus_used: f64,
    pub bonus_limit: f64,
    pub trial_used: f64,
    pub trial_limit: f64,
    pub addon_used: f64,
    pub addon_limit: f64,
    pub combined_total_known: bool,
    pub resets_at_ms: Option<i64>,
    pub updated_at_ms: i64,
    pub stale: bool,
    pub diag: Option<ProbeErrorCode>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct E2bDayBucket {
    pub date: String,
    pub total_usd: f64,
    pub vcpu_usd: f64,
    pub ram_usd: f64,
    pub sandboxes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct E2bInvoiceSummary {
    pub created_date: String,
    pub status: String,
    pub credits_used_cents: i64,
    pub total_cents: i64,
    pub remaining_cents: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct E2bSnapshot {
    pub scope_tag: Option<u64>,
    pub workspace_tag: u64,
    pub has_project: bool,
    pub credit_state_ok: bool,
    pub remaining_usd: Option<f64>,
    pub ledger_balance_usd: Option<f64>,
    pub total_granted_usd: Option<f64>,
    pub month_to_date_usd: f64,
    pub today_utc_used_usd: f64,
    pub lifetime_used_usd: f64,
    pub lifetime_vcpu_usd: f64,
    pub lifetime_ram_usd: f64,
    pub lifetime_vcpu_secs: f64,
    pub lifetime_ram_gib_secs: f64,
    pub today_sandboxes: u64,
    pub month_sandboxes: u64,
    pub lifetime_sandboxes: u64,
    pub running_sandboxes: Option<u64>,
    pub paused_sandboxes: Option<u64>,
    pub nearest_expires_at_ms: Option<i64>,
    pub daily_30d: Vec<E2bDayBucket>,
    pub invoices: Vec<E2bInvoiceSummary>,
    pub updated_at_ms: i64,
    pub stale: bool,
    pub diag: Option<ProbeErrorCode>,
}

impl E2bSnapshot {
    pub fn has_data(&self) -> bool {
        self.remaining_usd.is_some()
            || self.ledger_balance_usd.is_some()
            || self.total_granted_usd.is_some()
            || self.month_to_date_usd > 0.0
            || self.lifetime_used_usd > 0.0
            || !self.daily_30d.is_empty()
            || !self.invoices.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusBarItemPayload {
    pub text: String,
    pub tooltip: String,
    pub tone: StatusTone,
    pub visible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CollectItems {
    pub antigravity: StatusBarItemPayload,
    pub codex: StatusBarItemPayload,
    pub kiro: StatusBarItemPayload,
    pub opencode: StatusBarItemPayload,
    pub e2b: StatusBarItemPayload,
    pub session: StatusBarItemPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CollectOutput {
    pub updated_at_ms: i64,
    pub items: CollectItems,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_write_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ag_scope_key: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ag_ephemeral_degraded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ag_quota_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ag_quota_tooltip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ag_quota_tone: Option<StatusTone>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ag_model_badge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ag_model_tooltip: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub e2b_skipped_asleep: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectConfig {
    pub display_mode: DisplayMode,
    pub warn_remaining_pct: u8,
    pub danger_remaining_pct: u8,
    pub enable_agy: bool,
    #[serde(default)]
    pub enable_agy_model: bool,
    #[serde(default)]
    pub models_only: bool,
    pub enable_codex: bool,
    pub enable_kiro: bool,
    #[serde(default = "default_true")]
    pub enable_opencode: bool,
    #[serde(default = "default_true")]
    pub enable_e2b: bool,
    #[serde(default = "default_true")]
    pub enable_session: bool,
    pub force_refresh: bool,
    #[serde(default)]
    pub e2b_bypass_ttl: bool,
    pub cached_only: bool,
}

fn default_true() -> bool {
    true
}
impl Default for CollectConfig {
    fn default() -> Self {
        Self {
            display_mode: DisplayMode::Remaining,
            warn_remaining_pct: 20,
            danger_remaining_pct: 5,
            enable_agy: true,
            enable_agy_model: false,
            models_only: false,
            enable_codex: true,
            enable_kiro: true,
            enable_opencode: true,
            enable_e2b: true,
            enable_session: true,
            force_refresh: false,
            e2b_bypass_ttl: false,
            cached_only: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProbePaths {
    pub runtime_dir: PathBuf,
    pub telemetry_snapshot_file: PathBuf,
    pub telemetry_cursors_file: PathBuf,
    pub telemetry_archive_file: PathBuf,
    pub orca_profile_db: PathBuf,
    pub orca_session_db: PathBuf,
    pub orca_orchestration_db: PathBuf,
    pub orca_agy_sessions_dir: PathBuf,
    pub agy_cli_dir: PathBuf,
    pub kiro_sessions_dir: PathBuf,
    pub orca_bin: Option<PathBuf>,
    pub cache_file: PathBuf,
    pub agy_quota_snapshot: PathBuf,
    pub orca_usage_readings: PathBuf,
    pub codex_session_dirs: Vec<PathBuf>,
    pub codex_auth_files: Vec<PathBuf>,
    pub kiro_db_path: PathBuf,
    pub opencode_db_path: PathBuf,
    pub opencode_config_path: PathBuf,
    pub e2b_config_path: PathBuf,
}

impl ProbePaths {
    pub fn default_from_env() -> Self {
        let home = home_dir();

        let agy_data_dir = env_nonempty_path("AGY_DATA_DIR")
            .unwrap_or_else(|| home.join(".gemini").join("antigravity-cli"));
        let agy_quota_snapshot = agy_data_dir.join("cache").join("quota_snapshot.json");

        let orca_base = if cfg!(target_os = "macos") {
            home.join("Library")
                .join("Application Support")
                .join("orca")
        } else {
            env_nonempty_path("XDG_DATA_HOME")
                .unwrap_or_else(|| home.join(".local").join("share"))
                .join("orca")
        };
        let orca_usage_readings = orca_base.join("orca-usage-readings.json");

        let codex_home = env_nonempty_path("CODEX_HOME").unwrap_or_else(|| home.join(".codex"));
        // The default scope is the system CLI home. Managed homes must come from Orca.
        let codex_session_dirs = vec![codex_home.join("sessions")];
        let codex_auth_files = vec![codex_home.join("auth.json")];

        let kiro_data_dir = env_nonempty_path("KIRO_DATA_DIR").unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                home.join("Library")
                    .join("Application Support")
                    .join("kiro-cli")
            } else {
                env_nonempty_path("XDG_DATA_HOME")
                    .unwrap_or_else(|| home.join(".local").join("share"))
                    .join("kiro-cli")
            }
        });
        let kiro_db_path = kiro_data_dir.join("data.sqlite3");
        let opencode_db_path = env_nonempty_path("XDG_DATA_HOME")
            .unwrap_or_else(|| home.join(".local").join("share"))
            .join("opencode")
            .join("opencode.db");
        let opencode_config_path = env_nonempty_path("XDG_CONFIG_HOME")
            .unwrap_or_else(|| home.join(".config"))
            .join("opencode")
            .join("opencode.json");
        let e2b_config_path = home.join(".e2b").join("config.json");

        Self {
            runtime_dir: default_cache_path().parent().unwrap().to_path_buf(),
            telemetry_snapshot_file: default_cache_path()
                .with_file_name("telemetry-snapshot-v1.json"),
            telemetry_cursors_file: default_cache_path()
                .with_file_name("telemetry-cursors-v1.json"),
            telemetry_archive_file: default_cache_path()
                .with_file_name("telemetry-archive-v1.json"),
            orca_profile_db: orca_base.join("profiles/local-default/profile-state.db"),
            orca_session_db: orca_base.join("agent-session-domain.db"),
            orca_orchestration_db: orca_base.join("orchestration.db"),
            orca_agy_sessions_dir: orca_base.join("agy-sessions"),
            agy_cli_dir: agy_data_dir,
            kiro_sessions_dir: home.join(".kiro/sessions"),
            orca_bin: crate::orca_accounts::resolve_orca_bin(
                env::var_os("ORCA_CLI_COMMAND").map(PathBuf::from),
            ),
            cache_file: default_cache_path(),
            agy_quota_snapshot,
            orca_usage_readings,
            codex_session_dirs,
            codex_auth_files,
            kiro_db_path,
            opencode_db_path,
            opencode_config_path,
            e2b_config_path,
        }
    }
}

pub fn home_dir() -> PathBuf {
    if let Ok(h) = env::var("HOME")
        && !h.trim().is_empty()
    {
        return PathBuf::from(h.trim());
    }
    PathBuf::from("/")
}

pub fn env_nonempty_path(name: &str) -> Option<PathBuf> {
    let raw = env::var(name).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" {
        return Some(home_dir());
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return Some(home_dir().join(rest));
    }
    Some(PathBuf::from(trimmed))
}

/// Zero-dependency RFC-3339 / ISO-8601 UTC timestamp parser returning epoch milliseconds.
pub fn parse_iso8601_epoch_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    // All byte-index slicing below requires every index to be a char boundary.
    // Valid RFC-3339 timestamps are pure ASCII, so reject anything else up front.
    if s.len() < 19 || !s.is_ascii() {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: i64 = s[5..7].parse().ok()?;
    let day: i64 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let min: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }

    let mut rest = &s[19..];
    let mut frac_ms: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        let digits = &after_dot[..digits_len];
        if !digits.is_empty() {
            let mut scaled = String::with_capacity(3);
            for ch in digits.chars().take(3) {
                scaled.push(ch);
            }
            while scaled.len() < 3 {
                scaled.push('0');
            }
            frac_ms = scaled.parse().ok()?;
        }
        rest = &after_dot[digits_len..];
    }

    let tz_offset_sec: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if rest.len() == 6 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign = if rest.starts_with('-') { -1 } else { 1 };
        if rest.as_bytes()[3] != b':' {
            return None;
        }
        let tz_h: i64 = rest[1..3].parse().ok()?;
        let tz_m: i64 = rest[4..6].parse().ok()?;
        sign * (tz_h * 3600 + tz_m * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let total_sec = days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset_sec;
    Some(total_sec * 1000 + frac_ms)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u64, u64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

/// Convert epoch milliseconds to UTC `MM-DD` for compact tooltips.
pub fn format_utc_mm_dd(epoch_ms: i64) -> String {
    let (_, m, d) = civil_from_days(epoch_ms.div_euclid(86_400_000));
    format!("{m:02}-{d:02}")
}

/// Convert epoch milliseconds to UTC `YYYY-MM-DD`.
pub fn format_utc_yyyy_mm_dd(epoch_ms: i64) -> String {
    let (y, m, d) = civil_from_days(epoch_ms.div_euclid(86_400_000));
    format!("{y:04}-{m:02}-{d:02}")
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[derive(Default, Hash, PartialOrd, Ord)]
pub enum ProviderTab {
    #[default]
    Antigravity,
    Models,
    Codex,
    Kiro,
    OpenCode,
    E2b,
    Session,
}
impl ProviderTab {
    pub fn from_arg(raw: &str) -> Option<Self> {
        [
            Self::Antigravity,
            Self::Models,
            Self::Codex,
            Self::Kiro,
            Self::OpenCode,
            Self::E2b,
            Self::Session,
        ]
        .into_iter()
        .find(|p| p.key() == raw)
    }
    pub fn key(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Models => "models",
            Self::Codex => "codex",
            Self::Kiro => "kiro",
            Self::OpenCode => "opencode",
            Self::E2b => "e2b",
            Self::Session => "session",
        }
    }
}
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325_u64, |v, &b| {
        (v ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

pub fn hash_account_tag(provider: &str, key: &str) -> u64 {
    let normalized = if provider == "codex" && key == "default" {
        "system"
    } else {
        key
    };
    fnv1a64(format!("{provider}:{normalized}").as_bytes())
}

pub fn format_reset_countdown(resets_at_ms: i64, now_ms: i64) -> Option<String> {
    let diff = resets_at_ms.saturating_sub(now_ms);
    if diff <= 0 {
        return Some("now".into());
    }
    if diff > 366 * 86_400_000 {
        return None;
    }
    let mins = diff.saturating_add(59_999) / 60_000;
    let hours = mins / 60;
    let (major, unit, minor, next) = if hours >= 24 {
        (hours / 24, "d", hours % 24, "h")
    } else if hours >= 1 {
        (hours, "h", mins % 60, "m")
    } else {
        return Some(format!("{mins}m"));
    };
    Some(if minor == 0 {
        format!("{major}{unit}")
    } else {
        format!("{major}{unit}{minor}{next}")
    })
}

fn clock_string(reset: i64, now: i64) -> String {
    let minutes = reset.rem_euclid(86_400_000) / 60_000;
    let hhmm = format!("{:02}:{:02}", minutes / 60, minutes % 60);
    if reset.div_euclid(86_400_000) == now.div_euclid(86_400_000) {
        hhmm
    } else {
        format!("{} {hhmm}", format_utc_mm_dd(reset))
    }
}

pub fn format_reset_clock_with_offset(reset: i64, now: i64, tz_offset_sec: i32) -> Option<String> {
    let offset = i64::from(tz_offset_sec) * 1000;
    Some(clock_string(
        reset.checked_add(offset)?,
        now.checked_add(offset)?,
    ))
}

pub fn format_local_reset_clock(reset: i64, now: i64) -> Option<String> {
    #[cfg(unix)]
    {
        fn local(ms: i64) -> Option<i64> {
            let secs = ms.div_euclid(1000) as libc::time_t;
            let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
            // SAFETY: localtime_r writes only to this stack-owned tm, read only on success.
            let result = unsafe { libc::localtime_r(&secs, tm.as_mut_ptr()).as_ref() }?;
            ms.checked_add((result.tm_gmtoff as i64).checked_mul(1000)?)
        }
        Some(clock_string(local(reset)?, local(now)?))
    }
    #[cfg(not(unix))]
    format_reset_clock_with_offset(reset, now, 0)
}

/// Local calendar-day start (`00:00:00.000`) minus 29 days, matching the frontend `'30d'` window.
pub fn local_30d_start_epoch_ms(now_ms: i64) -> i64 {
    const DAY_MS: i64 = 86_400_000;
    let utc_fallback = now_ms
        .div_euclid(DAY_MS)
        .saturating_mul(DAY_MS)
        .saturating_sub(29 * DAY_MS);
    #[cfg(unix)]
    {
        fn gmtoff_ms(epoch_ms: i64) -> Option<i64> {
            let secs = epoch_ms.div_euclid(1000) as libc::time_t;
            let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
            // SAFETY: localtime_r writes only into stack-owned `tm` and is read only on non-null return.
            let res = unsafe { libc::localtime_r(&secs, tm.as_mut_ptr()).as_ref() }?;
            (res.tm_gmtoff as i64).checked_mul(1000)
        }
        let Some(off_now) = gmtoff_ms(now_ms) else {
            return utc_fallback;
        };
        let Some(local_ms) = now_ms.checked_add(off_now) else {
            return utc_fallback;
        };
        let local_midnight = local_ms.div_euclid(DAY_MS).saturating_mul(DAY_MS);
        let approx_utc = local_midnight.saturating_sub(off_now);
        let off_midnight = gmtoff_ms(approx_utc).unwrap_or(off_now);
        local_midnight
            .saturating_sub(off_midnight)
            .saturating_sub(29 * DAY_MS)
    }
    #[cfg(not(unix))]
    {
        utc_fallback
    }
}

/// FIPS 180-4 SHA-256, first 128 bits as lowercase hex (Orca's per-session slot).
pub fn sha256_hex_prefix32(input: &str) -> String {
    crate::agy_models::sha256_hex_32(input.as_bytes())
}
