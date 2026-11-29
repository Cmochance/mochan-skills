//! Zero-dependency civil date calendar math, ISO-8601 parsing, and thread-safe local
//! timezone date conversion via POSIX `localtime_r`.

use std::time::{SystemTime, UNIX_EPOCH};

const MONTH_ABBR: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Compact proleptic Gregorian calendar date represented as days since 1970-01-01.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CivilDate(i64);

impl CivilDate {
    pub fn from_ymd(year: i64, month: u32, day: u32) -> Option<Self> {
        if !(1..=12).contains(&month) {
            return None;
        }
        let max_d = days_in_month(year, month);
        if day < 1 || day > max_d {
            return None;
        }
        Some(Self(days_from_civil(year, month, day)))
    }

    pub fn from_iso(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
            return None;
        }
        let y = parse_ascii_u32(&b[0..4])? as i64;
        let m = parse_ascii_u32(&b[5..7])?;
        let d = parse_ascii_u32(&b[8..10])?;
        Self::from_ymd(y, m, d)
    }

    pub fn to_ymd(self) -> (i64, u32, u32) {
        civil_from_days(self.0)
    }

    pub fn to_iso(self) -> String {
        let (y, m, d) = self.to_ymd();
        format!("{y:04}-{m:02}-{d:02}")
    }

    pub fn add_days(self, delta: i64) -> Self {
        Self(self.0.saturating_add(delta))
    }

    pub fn days_since(self, earlier: Self) -> i64 {
        self.0.saturating_sub(earlier.0)
    }

    /// Monday = 0, Tuesday = 1, ..., Sunday = 6 (matches Python `date.weekday()`).
    pub fn weekday_mon0(self) -> u32 {
        // 1970-01-01 was Thursday (3 in Mon=0..Sun=6).
        (i128::from(self.0) + 3).rem_euclid(7) as u32
    }

    pub fn month(self) -> u32 {
        self.to_ymd().1
    }

    pub fn month_abbr(self) -> &'static str {
        let m = self.month();
        MONTH_ABBR
            .get(m.saturating_sub(1) as usize)
            .copied()
            .unwrap_or("Jan")
    }
}

pub fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

pub fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's algorithm: days since 1970-01-01 from civil `(y, m, d)` (overflow-safe).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y_i = i128::from(y);
    let y_adj = if m <= 2 { y_i - 1 } else { y_i };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400); // [0, 399]
    let m_i = i128::from(m);
    let d_i = i128::from(d);
    let doy = (153 * (if m_i > 2 { m_i - 3 } else { m_i + 9 }) + 2) / 5 + d_i - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    let days = era * 146_097 + doe - 719_468;
    days.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// Howard Hinnant's algorithm: civil `(y, m, d)` from days since 1970-01-01 (overflow-safe).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z_adj = i128::from(z) + 719_468;
    let era = z_adj.div_euclid(146_097);
    let doe = z_adj.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y_final = if m <= 2 { y + 1 } else { y };
    (
        y_final.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64,
        m as u32,
        d as u32,
    )
}

pub fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Convert Unix epoch seconds to local `(year, month, day)` using thread-safe `libc::localtime_r`.
pub fn epoch_secs_to_local_date(epoch_secs: i64) -> Option<CivilDate> {
    let t = libc::time_t::try_from(epoch_secs).ok()?;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: `t` and `tm` are valid pointers for POSIX reentrant `localtime_r`.
    let res = unsafe { libc::localtime_r(&t, tm.as_mut_ptr()) };
    if res.is_null() {
        return None;
    }
    // SAFETY: `localtime_r` returned non-null, so `tm` is initialized.
    let tm = unsafe { tm.assume_init() };
    let year = (tm.tm_year as i64) + 1900;
    let month = u32::try_from(tm.tm_mon + 1).ok()?;
    let day = u32::try_from(tm.tm_mday).ok()?;
    CivilDate::from_ymd(year, month, day)
}

pub fn today_local() -> CivilDate {
    epoch_secs_to_local_date(unix_now_secs()).unwrap_or_else(|| {
        let days = unix_now_secs().div_euclid(86_400);
        CivilDate(days)
    })
}

fn parse_ascii_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc: u32 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(acc)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedIso {
    /// Naive timestamp (no timezone suffix) — keeps its literal calendar date.
    NaiveDate {
        date: CivilDate,
        hour: u32,
        minute: u32,
        second: u32,
    },
    /// Timezone-aware timestamp normalized to UTC epoch seconds.
    UtcEpochSecs(i64),
}

/// Parse an ISO-8601 date or datetime string (`YYYY-MM-DD[T| HH:MM[:SS][.frac][Z|±HH:MM|±HHMM|±HH]]`).
pub fn parse_iso8601(raw: &str) -> Option<ParsedIso> {
    let s = raw.trim();
    let b = s.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let year = parse_ascii_u32(&b[0..4])? as i64;
    let month = parse_ascii_u32(&b[5..7])?;
    let day = parse_ascii_u32(&b[8..10])?;
    let date = CivilDate::from_ymd(year, month, day)?;

    if b.len() == 10 {
        return Some(ParsedIso::NaiveDate {
            date,
            hour: 0,
            minute: 0,
            second: 0,
        });
    }
    if !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let mut pos = 11;
    if pos + 5 > b.len() || b[pos + 2] != b':' {
        return None;
    }
    let hour = parse_ascii_u32(&b[pos..pos + 2])?;
    let minute = parse_ascii_u32(&b[pos + 3..pos + 5])?;
    if hour > 23 || minute > 59 {
        return None;
    }
    pos += 5;

    let mut second = 0u32;
    if pos < b.len() && b[pos] == b':' {
        if pos + 3 > b.len() {
            return None;
        }
        second = parse_ascii_u32(&b[pos + 1..pos + 3])?;
        if second > 59 {
            return None;
        }
        pos += 3;
    }

    // Optional fractional seconds (`.` or `,` followed by 1+ ASCII digits)
    if pos < b.len() && matches!(b[pos], b'.' | b',') {
        pos += 1;
        let frac_start = pos;
        while pos < b.len() && b[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == frac_start {
            return None;
        }
    }

    // Optional timezone suffix
    if pos == b.len() {
        return Some(ParsedIso::NaiveDate {
            date,
            hour,
            minute,
            second,
        });
    }

    let tz_offset_secs: i64 = match b[pos] {
        b'Z' | b'z' => {
            if pos + 1 != b.len() {
                return None;
            }
            0
        }
        b'+' | b'-' => {
            let sign: i64 = if b[pos] == b'+' { 1 } else { -1 };
            let rest = &b[pos + 1..];
            let (tz_h, tz_m, tz_s) = match rest.len() {
                2 => (parse_ascii_u32(rest)?, 0, 0),
                4 => (
                    parse_ascii_u32(&rest[0..2])?,
                    parse_ascii_u32(&rest[2..4])?,
                    0,
                ),
                5 if rest[2] == b':' => (
                    parse_ascii_u32(&rest[0..2])?,
                    parse_ascii_u32(&rest[3..5])?,
                    0,
                ),
                8 if rest[2] == b':' && rest[5] == b':' => (
                    parse_ascii_u32(&rest[0..2])?,
                    parse_ascii_u32(&rest[3..5])?,
                    parse_ascii_u32(&rest[6..8])?,
                ),
                _ => return None,
            };
            if tz_h > 23 || tz_m > 59 || tz_s > 59 {
                return None;
            }
            sign * ((tz_h as i64) * 3600 + (tz_m as i64) * 60 + (tz_s as i64))
        }
        _ => return None,
    };

    let day_secs = date.0.checked_mul(86_400)?;
    let tod_secs = (hour as i64) * 3600 + (minute as i64) * 60 + (second as i64);
    let utc_secs = day_secs
        .checked_add(tod_secs)?
        .checked_sub(tz_offset_secs)?;
    Some(ParsedIso::UtcEpochSecs(utc_secs))
}

/// Convert an ISO-8601 timestamp string to local `YYYY-MM-DD` (matching Python `parse_local_date`).
pub fn parse_local_date(iso_ts: &str) -> Option<String> {
    match parse_iso8601(iso_ts)? {
        ParsedIso::NaiveDate { date, .. } => Some(date.to_iso()),
        ParsedIso::UtcEpochSecs(secs) => Some(epoch_secs_to_local_date(secs)?.to_iso()),
    }
}

/// Convert an ISO-8601 timestamp string to UTC epoch seconds (treating naive timestamps as local time).
pub fn parse_iso8601_epoch_secs(iso_ts: &str) -> Option<i64> {
    match parse_iso8601(iso_ts)? {
        ParsedIso::UtcEpochSecs(secs) => Some(secs),
        ParsedIso::NaiveDate {
            date,
            hour,
            minute,
            second,
        } => {
            let (y, m, d) = date.to_ymd();
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            tm.tm_year = i32::try_from(y - 1900).ok()?;
            tm.tm_mon = (m as i32) - 1;
            tm.tm_mday = d as i32;
            tm.tm_hour = hour as i32;
            tm.tm_min = minute as i32;
            tm.tm_sec = second as i32;
            tm.tm_isdst = -1;
            // SAFETY: `tm` is a valid zero-initialized `libc::tm` with calendar fields set.
            let t = unsafe { libc::mktime(&mut tm) };
            if t == -1 { None } else { Some(t as i64) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_date_roundtrip_and_weekday() {
        let epoch = CivilDate::from_ymd(1970, 1, 1).unwrap();
        assert_eq!(epoch.weekday_mon0(), 3); // Thursday
        assert_eq!(epoch.to_iso(), "1970-01-01");
        assert_eq!(CivilDate::from_iso("2026-11-29").unwrap().weekday_mon0(), 6); // Sunday
        assert!(CivilDate::from_ymd(2024, 2, 29).is_some());
        assert!(CivilDate::from_ymd(2025, 2, 29).is_none());
        assert_eq!(
            CivilDate::from_iso("2026-11-29").unwrap().month_abbr(),
            "Nov"
        );
    }

    #[test]
    fn parse_iso_naive_and_utc() {
        assert_eq!(
            parse_local_date("2026-03-15T10:20:30").as_deref(),
            Some("2026-03-15")
        );
        assert!(parse_local_date("2026-03-15T10:20:30.123456Z").is_some());
        assert!(parse_local_date("2026-03-15T10:20:30+08:00").is_some());
        assert!(parse_local_date("not-a-date").is_none());
        assert!(parse_local_date("2026-02-30T00:00:00Z").is_none());
    }
}
