//! Filesystem, private atomic write, terminal width, and zero-dependency ISO-8601 time helpers.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolve user home directory cleanly without external crates.
pub fn home_dir() -> PathBuf {
    if let Ok(h) = env::var("HOME")
        && !h.is_empty()
    {
        return PathBuf::from(h);
    }
    PathBuf::from("/")
}

/// Safely expand leading `~` or `~/...` without panicking on `~user` literals.
pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

/// Replace leading home directory prefix with `~`.
pub fn collapse_home(path: &Path) -> String {
    let home = home_dir();
    let home_str = home.to_string_lossy();
    let s = path.to_string_lossy();
    if s == home_str {
        return "~".to_string();
    }
    let with_sep = format!("{home_str}/");
    if let Some(rest) = s.strip_prefix(&with_sep) {
        return format!("~/{rest}");
    }
    s.into_owned()
}

/// Resolve the skill root directory (`<skill>/bin/agy-statusline` -> `<skill>`),
/// honoring symlinks and an optional `AGY_STATUSLINE_SKILL_ROOT` override for tests.
pub fn skill_root() -> PathBuf {
    if let Ok(ovr) = env::var("AGY_STATUSLINE_SKILL_ROOT")
        && !ovr.trim().is_empty()
    {
        return expand_tilde(ovr.trim());
    }
    if let Ok(exe) = env::current_exe() {
        let resolved = fs::canonicalize(&exe).unwrap_or(exe);
        // Binary lives at <skill>/bin/agy-statusline; during cargo test, fallback cleanly
        if let Some(parent) = resolved.parent()
            && let Some(grand) = parent.parent()
        {
            if parent.file_name().is_some_and(|n| n == "bin") {
                return grand.to_path_buf();
            }
            if grand.join("config.example.json").is_file() {
                return grand.to_path_buf();
            }
        }
    }
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Resolve the path to the skill's own renderer binary (`<skill_root>/bin/agy-statusline` or current exe).
pub fn renderer_binary_path() -> PathBuf {
    let candidate = skill_root().join("bin").join("agy-statusline");
    if candidate.is_file() {
        return fs::canonicalize(&candidate).unwrap_or(candidate);
    }
    if let Ok(exe) = env::current_exe() {
        return fs::canonicalize(&exe).unwrap_or(exe);
    }
    candidate
}

/// Resolve Antigravity CLI data directory honoring `AGY_DATA_DIR`.
pub fn default_data_dir() -> PathBuf {
    if let Ok(env_val) = env::var("AGY_DATA_DIR") {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            return expand_tilde(trimmed);
        }
    }
    home_dir().join(".gemini").join("antigravity-cli")
}

/// Query terminal column count directly via `TIOCGWINSZ` ioctl (zero subprocesses).
pub fn terminal_columns() -> Option<usize> {
    for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO, libc::STDIN_FILENO] {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: `ws` is a valid mutable `libc::winsize` pointer for `TIOCGWINSZ`.
        let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
        if rc == 0 && ws.ws_col > 0 {
            return Some(ws.ws_col as usize);
        }
    }
    None
}

pub fn is_stdout_tty() -> bool {
    // SAFETY: `isatty` is thread-safe and operates on a standard file descriptor.
    unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 }
}

pub fn current_uid() -> u32 {
    // SAFETY: `getuid` has no preconditions and never fails.
    unsafe { libc::getuid() }
}

pub fn path_exists_no_follow(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(err) => err.kind() != io::ErrorKind::NotFound,
    }
}

pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(cstr) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `cstr` is a valid NUL-terminated path string.
    unsafe { libc::access(cstr.as_ptr(), libc::X_OK) == 0 }
}

pub fn safe_resolve(path: &Path) -> Option<PathBuf> {
    fs::canonicalize(path).ok()
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    match (safe_resolve(a), safe_resolve(b)) {
        (Some(ra), Some(rb)) => ra == rb,
        _ => a == b,
    }
}

/// Generate a unique sibling temp path and open with `O_CREAT | O_EXCL | O_NOFOLLOW` and `mode`.
fn open_unique_temp(parent: &Path, base_name: &str, mode: u32) -> io::Result<(File, PathBuf)> {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());

    for attempt in 0..16u64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let cand = parent.join(format!(".{base_name}.{pid}.{nanos:x}.{seq}.{attempt}.tmp"));
        let res = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(mode)
            .open(&cand);
        match res {
            Ok(file) => {
                let _ = file.set_permissions(fs::Permissions::from_mode(mode));
                return Ok((file, cand));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique temp file",
    ))
}

/// Atomically write `content` to `dest` with mode `0600`, refusing symlinks, non-regular files,
/// or files owned by another UID (defense against `/tmp` symlink/pre-creation attacks).
pub fn atomic_write_private(dest: &Path, content: &str) -> io::Result<()> {
    let Some(parent) = dest.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination has no parent",
        ));
    };
    fs::create_dir_all(parent)?;

    match fs::symlink_metadata(dest) {
        Ok(st) => {
            if !st.file_type().is_file() {
                return Ok(());
            }
            if st.uid() != current_uid() {
                return Ok(());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let base_name = dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".to_string());
    let (mut file, tmp_path) = open_unique_temp(parent, &base_name, 0o600)?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(content.as_bytes())?;
        file.flush()?;
        drop(file);
        fs::rename(&tmp_path, dest)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Atomically write raw bytes with the requested permission mode (for CLI settings/config updates).
pub fn atomic_write_bytes(dest: &Path, content: &[u8], mode: u32) -> io::Result<()> {
    let Some(parent) = dest.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination has no parent",
        ));
    };
    fs::create_dir_all(parent)?;

    let base_name = dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".to_string());
    let (mut file, tmp_path) = open_unique_temp(parent, &base_name, mode)?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(content)?;
        file.flush()?;
        drop(file);
        fs::rename(&tmp_path, dest)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Format local timestamp `YYYYMMDD-HHMMSS` for backup collision suffixes.
pub fn local_timestamp_compact() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `secs` and `tm` are valid pointers for `localtime_r`.
    let ptr = unsafe { libc::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return format!("{secs}");
    }
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Return `base_path` if free (including broken symlinks), else a unique timestamped `.bak` path.
pub fn next_unique_path(base_path: &Path, stem_suffix: &str) -> PathBuf {
    if !path_exists_no_follow(base_path) {
        return base_path.to_path_buf();
    }
    let ts = local_timestamp_compact();
    let mut cand = base_path.with_file_name(format!("{stem_suffix}.{ts}.bak"));
    let mut counter = 1u32;
    while path_exists_no_follow(&cand) {
        cand = base_path.with_file_name(format!("{stem_suffix}.{ts}.{counter}.bak"));
        counter += 1;
    }
    cand
}

/// Exclusively create and write a unique backup file (`O_CREAT | O_EXCL | O_NOFOLLOW`),
/// avoiding same-second TOCTOU races between concurrent CLI runs.
pub fn write_unique_backup(
    base_path: &Path,
    stem_suffix: &str,
    content: &[u8],
    mode: u32,
) -> io::Result<PathBuf> {
    let Some(parent) = base_path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup path has no parent",
        ));
    };
    fs::create_dir_all(parent)?;
    let ts = local_timestamp_compact();

    for attempt in 0..=10_000u32 {
        let cand = match attempt {
            0 => base_path.to_path_buf(),
            1 => base_path.with_file_name(format!("{stem_suffix}.{ts}.bak")),
            n => base_path.with_file_name(format!("{stem_suffix}.{ts}.{}.bak", n - 1)),
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(mode)
            .open(&cand)
        {
            Ok(mut file) => {
                let res = (|| -> io::Result<()> {
                    file.set_permissions(fs::Permissions::from_mode(mode))?;
                    file.write_all(content)?;
                    file.flush()?;
                    Ok(())
                })();
                if let Err(err) = res {
                    drop(file);
                    let _ = fs::remove_file(&cand);
                    return Err(err);
                }
                return Ok(cand);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique backup path",
    ))
}

/// Atomically write pretty-printed JSON preserving symlinks, private permissions, and prior backups.
pub fn atomic_write_json(
    target: &Path,
    data: &Value,
    backup: bool,
    force_mode: Option<u32>,
) -> io::Result<Option<PathBuf>> {
    let is_sym = fs::symlink_metadata(target)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let real_target = if is_sym {
        fs::canonicalize(target)?
    } else {
        target.to_path_buf()
    };
    if let Some(p) = real_target.parent() {
        fs::create_dir_all(p)?;
    }

    let mode = if let Some(m) = force_mode {
        m
    } else if let Ok(st) = fs::metadata(&real_target) {
        st.permissions().mode() & 0o7777
    } else {
        0o600
    };

    let mut backup_path = None;
    if backup && real_target.is_file() {
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        let bak_base = target.with_file_name(format!("{name}.bak"));
        let orig_bytes = fs::read(&real_target)?;
        let bp = write_unique_backup(&bak_base, &name, &orig_bytes, mode)?;
        backup_path = Some(bp);
    }

    let mut payload = serde_json::to_string_pretty(data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    payload.push('\n');
    atomic_write_bytes(&real_target, payload.as_bytes(), mode)?;
    Ok(backup_path)
}

/// Atomically create or replace a symlink at `link_path` pointing to `target`.
pub fn atomic_symlink(link_path: &Path, target: &Path) -> io::Result<()> {
    let Some(parent) = link_path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "symlink has no parent",
        ));
    };
    fs::create_dir_all(parent)?;
    let base_name = link_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "link".to_string());
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_link = parent.join(format!(".{base_name}.{pid}.{seq}.lnk"));
    let _ = fs::remove_file(&tmp_link);
    std::os::unix::fs::symlink(target, &tmp_link)?;
    if let Err(err) = fs::rename(&tmp_link, link_path) {
        let _ = fs::remove_file(&tmp_link);
        return Err(err);
    }
    Ok(())
}

/// Ensure executable bits match read bits (`u+x`, `g+x` if `g+r`, `o+x` if `o+r`).
pub fn ensure_executable(path: &Path) -> io::Result<bool> {
    let Ok(meta) = fs::metadata(path) else {
        return Ok(false);
    };
    if !meta.is_file() {
        return Ok(false);
    }
    let mode = meta.permissions().mode() & 0o7777;
    let mut desired = mode | 0o100;
    if (mode & 0o040) != 0 {
        desired |= 0o010;
    }
    if (mode & 0o004) != 0 {
        desired |= 0o001;
    }
    if desired != mode {
        fs::set_permissions(path, fs::Permissions::from_mode(desired))?;
        return Ok(true);
    }
    Ok(false)
}

/// Convert Unix days since 1970-01-01 to proleptic Gregorian `(year, month, day)`.
/// Algorithm by Howard Hinnant.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// Convert proleptic Gregorian `(year, month, day)` to days since 1970-01-01.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Return current UTC timestamp formatted as `YYYY-MM-DDTHH:MM:SS.ffffff+00:00` (matching Python `datetime.now(timezone.utc).isoformat()`).
pub fn utc_now_iso() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let micros = dur.subsec_micros();
    let days = total_secs.div_euclid(86_400);
    let sec_of_day = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = sec_of_day / 3600;
    let min = (sec_of_day % 3600) / 60;
    let sec = sec_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{micros:06}+00:00")
}

fn parse_ascii_digits(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut acc: u32 = 0;
    for &b in bytes {
        acc = acc.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(acc)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Parse an ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SS[.fff][Z|±HH:MM]`) and return age in seconds (>= 0).
pub fn parse_iso8601_age_seconds(raw: &str) -> Result<u64, String> {
    let b = raw.trim().as_bytes();
    if b.len() < 19 {
        return Err(format!("invalid ISO timestamp: {raw:?}"));
    }
    if b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return Err(format!("invalid ISO timestamp format: {raw:?}"));
    }
    let year = parse_ascii_digits(&b[0..4])
        .map(i64::from)
        .ok_or_else(|| format!("invalid year: {raw:?}"))?;
    let month = parse_ascii_digits(&b[5..7]).ok_or_else(|| format!("invalid month: {raw:?}"))?;
    let day = parse_ascii_digits(&b[8..10]).ok_or_else(|| format!("invalid day: {raw:?}"))?;
    let hour = parse_ascii_digits(&b[11..13])
        .map(i64::from)
        .ok_or_else(|| format!("invalid hour: {raw:?}"))?;
    let min = parse_ascii_digits(&b[14..16])
        .map(i64::from)
        .ok_or_else(|| format!("invalid min: {raw:?}"))?;
    let sec = parse_ascii_digits(&b[17..19])
        .map(i64::from)
        .ok_or_else(|| format!("invalid sec: {raw:?}"))?;

    let max_day = days_in_month(year, month);
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || day < 1
        || day > max_day
        || hour > 23
        || min > 59
        || sec > 60
    {
        return Err(format!("out-of-range ISO timestamp: {raw:?}"));
    }

    let mut rest = &b[19..];
    if let Some(after_dot) = rest.strip_prefix(b".") {
        let digits_len = after_dot.iter().take_while(|c| c.is_ascii_digit()).count();
        if digits_len == 0 {
            return Err(format!("invalid fractional seconds: {raw:?}"));
        }
        rest = &after_dot[digits_len..];
    }

    let offset_secs: i64 = if rest.is_empty() || rest.eq_ignore_ascii_case(b"z") {
        0
    } else {
        let sign = match rest.first() {
            Some(b'+') => 1i64,
            Some(b'-') => -1i64,
            _ => return Err(format!("invalid timezone offset: {raw:?}")),
        };
        let tz = &rest[1..];
        let (oh, om) = if tz.len() == 5 && tz[2] == b':' {
            (
                parse_ascii_digits(&tz[0..2])
                    .map(i64::from)
                    .ok_or_else(|| format!("invalid tz hour: {raw:?}"))?,
                parse_ascii_digits(&tz[3..5])
                    .map(i64::from)
                    .ok_or_else(|| format!("invalid tz min: {raw:?}"))?,
            )
        } else if tz.len() == 4 {
            (
                parse_ascii_digits(&tz[0..2])
                    .map(i64::from)
                    .ok_or_else(|| format!("invalid tz hour: {raw:?}"))?,
                parse_ascii_digits(&tz[2..4])
                    .map(i64::from)
                    .ok_or_else(|| format!("invalid tz min: {raw:?}"))?,
            )
        } else {
            return Err(format!("invalid timezone format: {raw:?}"));
        };
        if oh > 23 || om > 59 {
            return Err(format!("out-of-range timezone offset: {raw:?}"));
        }
        sign * (oh * 3600 + om * 60)
    };

    let days = days_from_civil(year, month, day);
    let ts_utc = days
        .checked_mul(86_400)
        .and_then(|d| d.checked_add(hour * 3600 + min * 60 + sec))
        .and_then(|t| t.checked_sub(offset_secs))
        .ok_or_else(|| format!("timestamp overflow: {raw:?}"))?;
    let now_utc = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    Ok(now_utc.saturating_sub(ts_utc).max(0) as u64)
}
