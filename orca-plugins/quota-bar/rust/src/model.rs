use std::env;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::cache::default_cache_path;

pub const ICON_AGY: char = '\u{E900}';
pub const ICON_CODEX: char = '\u{E901}';
pub const ICON_KIRO: char = '\u{E902}';

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StatusTone {
    Neutral,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectConfig {
    pub display_mode: DisplayMode,
    pub warn_remaining_pct: u8,
    pub danger_remaining_pct: u8,
    pub enable_agy: bool,
    pub enable_codex: bool,
    pub enable_kiro: bool,
    #[serde(default = "default_true")]
    pub enable_session: bool,
    pub force_refresh: bool,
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
            enable_codex: true,
            enable_kiro: true,
            enable_session: true,
            force_refresh: false,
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

/// Convert epoch milliseconds to UTC `MM-DD` for compact tooltips.
pub fn format_utc_mm_dd(epoch_ms: i64) -> String {
    let days = epoch_ms.div_euclid(86_400_000);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{m:02}-{d:02}")
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[derive(Default, Hash, PartialOrd, Ord)]
pub enum ProviderTab {
    #[default]
    Antigravity,
    Codex,
    Kiro,
    Session,
}
impl ProviderTab {
    pub fn from_arg(raw: &str) -> Option<Self> {
        [Self::Antigravity, Self::Codex, Self::Kiro, Self::Session]
            .into_iter()
            .find(|p| p.key() == raw)
    }
    pub fn key(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::Kiro => "kiro",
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

/// FIPS 180-4 SHA-256, first 128 bits as lowercase hex (Orca's per-session slot).
pub fn sha256_hex_prefix32(input: &str) -> String {
    let data = input.as_bytes();
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut padded = data.to_vec();
    padded.push(128);
    padded.resize((padded.len() + 8).next_multiple_of(64) - 8, 0);
    padded.extend_from_slice(&(data.len() as u64).wrapping_mul(8).to_be_bytes());
    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, b) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*b);
        }
        for t in 16..64 {
            let (x, y) = (w[t - 15], w[t - 2]);
            w[t] = w[t - 16]
                .wrapping_add(x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3))
                .wrapping_add(w[t - 7])
                .wrapping_add(y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10));
        }
        let mut v = h;
        for (k, m) in K.into_iter().zip(w) {
            let [a, b, c, d, e, f, g, z] = v;
            let s = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let t = z
                .wrapping_add(s)
                .wrapping_add((e & f) ^ (!e & g))
                .wrapping_add(k)
                .wrapping_add(m);
            let q = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let u = q.wrapping_add((a & b) ^ (a & c) ^ (b & c));
            v = [t.wrapping_add(u), a, b, c, d.wrapping_add(t), e, f, g];
        }
        for (sum, word) in h.iter_mut().zip(v) {
            *sum = sum.wrapping_add(word);
        }
    }
    format!("{:08x}{:08x}{:08x}{:08x}", h[0], h[1], h[2], h[3])
}
