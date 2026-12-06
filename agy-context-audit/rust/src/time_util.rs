//! Pure-std UTC RFC 3339 date/time parsing, formatting, and interval math.

use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds in one 24-hour day.
pub const SECS_PER_DAY: i64 = 86_400;
/// `0000-01-01T00:00:00Z` in Unix epoch seconds.
const MIN_UTC_EPOCH: i64 = -62_167_219_200;
/// `9999-12-31T23:59:59Z` in Unix epoch seconds.
const MAX_UTC_EPOCH: i64 = 253_402_300_799;

/// Returns the current Unix timestamp in whole seconds.
///
/// # Errors
/// Returns an error if the system clock is earlier than the Unix epoch.
pub fn now_epoch_secs() -> Result<i64, String> {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("system clock before unix epoch: {e}"))?;
    i64::try_from(dur.as_secs()).map_err(|_| "system clock timestamp overflow".to_string())
}

/// Formats a Unix timestamp (seconds) as canonical UTC RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
#[must_use]
pub fn format_rfc3339_utc(epoch_secs: i64) -> String {
    let clamped = epoch_secs.clamp(MIN_UTC_EPOCH, MAX_UTC_EPOCH);
    let days = clamped.div_euclid(SECS_PER_DAY);
    let secs_of_day = clamped.rem_euclid(SECS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Formats the `YYYY-MM-DD` UTC date portion of a Unix timestamp.
#[must_use]
pub fn format_date_utc(epoch_secs: i64) -> String {
    let clamped = epoch_secs.clamp(MIN_UTC_EPOCH, MAX_UTC_EPOCH);
    let days = clamped.div_euclid(SECS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Parses an RFC 3339 timestamp (`Z` or `±HH:MM`, optional fractional seconds) or a bare
/// `YYYY-MM-DD` date (interpreted as `00:00:00Z`) into Unix epoch seconds within
/// `0000-01-01T00:00:00Z..=9999-12-31T23:59:59Z`.
///
/// # Errors
/// Returns a descriptive error on non-ASCII input, syntax error, or out-of-range fields.
pub fn parse_timestamp(raw: &str) -> Result<i64, String> {
    let s = raw.trim();
    if !s.is_ascii() {
        return Err(format!("invalid RFC 3339 timestamp (non-ASCII): {raw}"));
    }
    if s.len() == 10 {
        let (year, month, day) = parse_date_part(s)?;
        let days = days_from_civil(year, month, day);
        let base = days
            .checked_mul(SECS_PER_DAY)
            .ok_or_else(|| format!("timestamp out of range: {raw}"))?;
        return check_utc_bounds(base, raw);
    }

    let bytes = s.as_bytes();
    if bytes.len() < 20 || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ') {
        return Err(format!("invalid RFC 3339 timestamp: {raw}"));
    }
    let (year, month, day) = parse_date_part(&s[..10])?;
    if bytes[13] != b':' || bytes[16] != b':' {
        return Err(format!("invalid time separator in timestamp: {raw}"));
    }
    let hour = parse_u32_exact(&s[11..13], "hour")?;
    let minute = parse_u32_exact(&s[14..16], "minute")?;
    let second = parse_u32_exact(&s[17..19], "second")?;
    if hour > 23 || minute > 59 || second > 59 {
        return Err(format!("time field out of range in timestamp: {raw}"));
    }

    let mut rest = &s[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return Err(format!("empty fractional seconds in timestamp: {raw}"));
        }
        rest = &after_dot[digits..];
    }

    let offset_secs: i64 = if rest == "Z" || rest == "z" {
        0
    } else if rest.len() == 6 && (rest.starts_with('+') || rest.starts_with('-')) {
        let rb = rest.as_bytes();
        if rb[3] != b':' {
            return Err(format!("invalid timezone offset in timestamp: {raw}"));
        }
        let sign: i64 = if rb[0] == b'+' { 1 } else { -1 };
        let off_h = parse_u32_exact(&rest[1..3], "offset hour")?;
        let off_m = parse_u32_exact(&rest[4..6], "offset minute")?;
        if off_h > 23 || off_m > 59 {
            return Err(format!("timezone offset out of range in timestamp: {raw}"));
        }
        sign * (i64::from(off_h) * 3_600 + i64::from(off_m) * 60)
    } else {
        return Err(format!("missing or invalid timezone in timestamp: {raw}"));
    };

    let days = days_from_civil(year, month, day);
    let base = days
        .checked_mul(SECS_PER_DAY)
        .and_then(|d| {
            d.checked_add(i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second))
        })
        .and_then(|t| t.checked_sub(offset_secs))
        .ok_or_else(|| format!("timestamp overflow: {raw}"))?;
    check_utc_bounds(base, raw)
}

fn check_utc_bounds(epoch: i64, raw: &str) -> Result<i64, String> {
    if !(MIN_UTC_EPOCH..=MAX_UTC_EPOCH).contains(&epoch) {
        return Err(format!(
            "UTC timestamp outside supported range 0000..=9999: {raw}"
        ));
    }
    Ok(epoch)
}

/// Returns `true` when `last_audited` is `None` (`never`) or at least `interval_days` full days
/// (`interval_days * 86_400` seconds) have elapsed before `now`.
///
/// Future timestamps (clock skew) return `false` rather than triggering spurious alerts.
#[must_use]
pub fn is_overdue(last_audited: Option<i64>, now: i64, interval_days: u64) -> bool {
    let Some(last) = last_audited else {
        return true;
    };
    let elapsed = now.saturating_sub(last);
    if elapsed < 0 {
        return false;
    }
    let threshold = i64::try_from(interval_days)
        .unwrap_or(i64::MAX)
        .saturating_mul(SECS_PER_DAY);
    elapsed >= threshold
}

/// Whole elapsed days since `last_audited` (clamped at `0` for future timestamps).
#[must_use]
pub fn age_days(last_audited: Option<i64>, now: i64) -> Option<i64> {
    last_audited.map(|last| now.saturating_sub(last).max(0) / SECS_PER_DAY)
}

fn parse_date_part(s: &str) -> Result<(i64, u32, u32), String> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return Err(format!("invalid date (expected YYYY-MM-DD): {s}"));
    }
    let year = i64::from(parse_u32_exact(&s[0..4], "year")?);
    let month = parse_u32_exact(&s[5..7], "month")?;
    let day = parse_u32_exact(&s[8..10], "day")?;
    if !(1..=12).contains(&month) {
        return Err(format!("month out of range in date: {s}"));
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day {
        return Err(format!("day out of range in date: {s}"));
    }
    Ok((year, month, day))
}

fn parse_u32_exact(s: &str, label: &str) -> Result<u32, String> {
    if !s.bytes().all(|c| c.is_ascii_digit()) {
        return Err(format!("invalid {label}: {s}"));
    }
    s.parse::<u32>()
        .map_err(|_| format!("invalid {label}: {s}"))
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(y) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's Gregorian calendar conversion: civil date -> days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let m = i64::from(month);
    let d = i64::from(day);
    let y = if m <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's Gregorian calendar conversion: days since 1970-01-01 -> civil date.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_epoch_and_modern_dates() {
        assert_eq!(format_rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z").ok(), Some(0));

        let ts = parse_timestamp("2026-12-06T14:53:09+08:00").expect("valid tz");
        assert_eq!(format_rfc3339_utc(ts), "2026-12-06T06:53:09Z");
        assert_eq!(format_date_utc(ts), "2026-12-06");

        let frac = parse_timestamp("2026-12-06T06:53:09.987Z").expect("valid frac");
        assert_eq!(frac, ts);

        let date_only = parse_timestamp("2026-12-06").expect("valid bare date");
        assert_eq!(format_rfc3339_utc(date_only), "2026-12-06T00:00:00Z");

        assert_eq!(
            parse_timestamp("0000-01-01T00:00:00Z").ok(),
            Some(MIN_UTC_EPOCH)
        );
        assert_eq!(
            parse_timestamp("9999-12-31T23:59:59Z").ok(),
            Some(MAX_UTC_EPOCH)
        );
    }

    #[test]
    fn rejects_invalid_calendar_non_ascii_and_out_of_range_tz_shifts() {
        assert!(parse_timestamp("2025-02-29").is_err());
        assert!(parse_timestamp("2024-02-29").is_ok());
        assert!(parse_timestamp("2026-13-01").is_err());
        assert!(parse_timestamp("2026-12-06T24:00:00Z").is_err());
        assert!(parse_timestamp("2026-12-06T12:00:00").is_err());
        assert!(parse_timestamp("2026-12-06T12:00:00.Z").is_err());
        // Regression for COR-1 / SEC-2: multi-byte UTF-8 straddling byte index 19 must not panic.
        assert!(parse_timestamp("2026-12-06T12:34:5é").is_err());
        assert!(parse_timestamp("2026-12-06 12:34:待定").is_err());
        assert!(parse_timestamp("2026-12-06T12:00:0éZ").is_err());
        // Regression for COR-8: timezone offset pushing UTC outside 0000..=9999.
        assert!(parse_timestamp("0000-01-01T00:00:00+08:00").is_err());
        assert!(parse_timestamp("9999-12-31T23:59:59-08:00").is_err());
    }

    #[test]
    fn overdue_boundary_checks() {
        let base = parse_timestamp("2026-12-01T00:00:00Z").expect("base");
        assert!(is_overdue(None, base, 7));
        assert!(!is_overdue(Some(base), base + 7 * SECS_PER_DAY - 1, 7));
        assert!(is_overdue(Some(base), base + 7 * SECS_PER_DAY, 7));
        assert!(is_overdue(Some(base), base + 8 * SECS_PER_DAY, 7));
        // Future clock skew is never overdue.
        assert!(!is_overdue(Some(base + 3_600), base, 7));
        assert_eq!(age_days(Some(base + 3_600), base), Some(0));
    }
}
