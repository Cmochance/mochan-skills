use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::cache::PersistedAgCacheV1;
use crate::http_curl::{Clock, SubprocessRunner};
use crate::model::{AgSnapshot, PoolWindow, ProbeErrorCode, ProbePaths, parse_iso8601_epoch_ms};
use crate::orca_readings::extract_antigravity_from_readings;

const MAX_SNAPSHOT_BYTES: u64 = 256 * 1024;
const LOCAL_FRESH_MS: i64 = 90_000;
const CACHE_TTL_MS: i64 = 110_000;

pub fn parse_agy_version(raw: &str) -> Option<(u64, u64, u64)> {
    for token in raw.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
        let mut parts = token.split('.');
        let (Some(a), Some(b), Some(c)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if let (Ok(maj), Ok(min), Ok(pat)) = (a.parse::<u64>(), b.parse::<u64>(), c.parse::<u64>())
        {
            return Some((maj, min, pat));
        }
    }
    None
}

pub fn is_supported_agy_version(ver: (u64, u64, u64)) -> bool {
    ver >= (1, 1, 11)
}

fn parse_bucket_window(obj: &Map<String, Value>, base_ms: i64) -> Option<PoolWindow> {
    let used_pct = if let Some(rf) = obj.get("remaining_fraction").and_then(Value::as_f64)
        && rf.is_finite()
    {
        ((1.0 - rf) * 100.0).clamp(0.0, 100.0)
    } else if let Some(rp) = obj
        .get("remaining_percentage")
        .or_else(|| obj.get("remaining_percent"))
        .and_then(Value::as_f64)
        && rp.is_finite()
    {
        (100.0 - rp).clamp(0.0, 100.0)
    } else if let Some(up) = obj
        .get("used_percentage")
        .or_else(|| obj.get("used_percent"))
        .and_then(Value::as_f64)
        && up.is_finite()
    {
        up.clamp(0.0, 100.0)
    } else {
        return None;
    };

    let resets_at_ms = obj
        .get("reset_time")
        .or_else(|| obj.get("resets_at"))
        .and_then(Value::as_str)
        .and_then(parse_iso8601_epoch_ms)
        .or_else(|| {
            obj.get("reset_in_seconds")
                .and_then(Value::as_i64)
                .map(|s| base_ms.saturating_add(s.saturating_mul(1000)))
        });

    Some(PoolWindow {
        used_pct,
        resets_at_ms,
    })
}

pub(crate) fn assign_bucket(
    snap: &mut AgSnapshot,
    id_hint: &str,
    group_hint: &str,
    window_hint: &str,
    win: PoolWindow,
) {
    let id_l = id_hint.to_ascii_lowercase();
    let grp_l = group_hint.to_ascii_lowercase();
    let win_l = window_hint.to_ascii_lowercase();

    let is_3p = id_l.contains("3p")
        || id_l.contains("claude")
        || id_l.contains("gpt")
        || grp_l.contains("3p")
        || grp_l.contains("claude")
        || grp_l.contains("gpt");
    let is_gemini = id_l.contains("gemini") || grp_l.contains("gemini");
    let is_weekly = id_l.contains("weekly")
        || id_l.contains("7d")
        || win_l.contains("weekly")
        || win_l.contains("7d");
    let is_5h = id_l.contains("5h") || win_l.contains("5h");

    if is_3p && is_5h {
        snap.third_party_5h = Some(win);
    } else if is_3p && is_weekly {
        snap.third_party_7d = Some(win);
    } else if is_gemini && is_5h {
        snap.gemini_5h = Some(win);
    } else if is_gemini && is_weekly {
        snap.gemini_7d = Some(win);
    }
}

pub fn load_local_quota_snapshot(path: &Path, now_ms: i64) -> Option<AgSnapshot> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_SNAPSHOT_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    let obj = val.as_object()?;

    let updated_at_ms = obj
        .get("updated_at")
        .and_then(Value::as_str)
        .and_then(parse_iso8601_epoch_ms)
        .or_else(|| {
            meta.modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|d| d.as_millis() as i64)
        })
        .unwrap_or(now_ms);

    let quota_map = obj.get("quota")?.as_object()?;
    let mut snap = AgSnapshot {
        gemini_5h: None,
        gemini_7d: None,
        third_party_5h: None,
        third_party_7d: None,
        updated_at_ms,
        stale: false,
        diag: None,
    };

    for (key, bval) in quota_map {
        if let Some(bobj) = bval.as_object()
            && let Some(win) = parse_bucket_window(bobj, updated_at_ms)
        {
            assign_bucket(&mut snap, key, "", "", win);
        }
    }

    if snap.has_any_pool() {
        Some(snap)
    } else {
        None
    }
}

pub fn parse_agy_usage_json(stdout: &[u8], now_ms: i64) -> Result<AgSnapshot, ProbeErrorCode> {
    let text = std::str::from_utf8(stdout).map_err(|_| ProbeErrorCode::MalformedResponse)?;
    let mut parsed_obj: Option<Value> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed)
            && v.get("status").and_then(Value::as_str) == Some("SUCCESS")
            && v.get("command")
                .and_then(|c| c.get("name"))
                .and_then(Value::as_str)
                == Some("usage")
        {
            parsed_obj = Some(v);
            break;
        }
    }

    if parsed_obj.is_none()
        && let Ok(v) = serde_json::from_str::<Value>(text.trim())
        && v.get("status").and_then(Value::as_str) == Some("SUCCESS")
        && v.get("command")
            .and_then(|c| c.get("name"))
            .and_then(Value::as_str)
            == Some("usage")
    {
        parsed_obj = Some(v);
    }

    let root = parsed_obj.ok_or(ProbeErrorCode::MalformedResponse)?;
    let groups = root
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(Value::as_array)
        .ok_or(ProbeErrorCode::MalformedResponse)?;

    let mut snap = AgSnapshot {
        gemini_5h: None,
        gemini_7d: None,
        third_party_5h: None,
        third_party_7d: None,
        updated_at_ms: now_ms,
        stale: false,
        diag: None,
    };

    for grp in groups {
        let group_name = grp.get("name").and_then(Value::as_str).unwrap_or("");
        let Some(buckets) = grp.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for bucket in buckets {
            let Some(bobj) = bucket.as_object() else {
                continue;
            };
            let id = bobj.get("id").and_then(Value::as_str).unwrap_or("");
            let window = bobj.get("window").and_then(Value::as_str).unwrap_or("");
            if let Some(win) = parse_bucket_window(bobj, now_ms) {
                assign_bucket(&mut snap, id, group_name, window, win);
            }
        }
    }

    if snap.has_any_pool() {
        Ok(snap)
    } else {
        Err(ProbeErrorCode::MalformedResponse)
    }
}

fn active_collect_agy(
    global_deadline: Instant,
    clock: &dyn Clock,
    runner: &dyn SubprocessRunner,
) -> Result<AgSnapshot, ProbeErrorCode> {
    let rem_ver = global_deadline.saturating_duration_since(clock.now_instant());
    let ver_timeout = Duration::from_secs(3).min(rem_ver);
    if ver_timeout < Duration::from_millis(200) {
        return Err(ProbeErrorCode::DeadlineExceeded);
    }
    let ver_out = runner.run("agy", &["--version"], &[], None, ver_timeout)?;
    if ver_out.status_code != Some(0) {
        return Err(ProbeErrorCode::CliUnavailable);
    }
    let ver_str = String::from_utf8_lossy(&ver_out.stdout);
    let ver = parse_agy_version(&ver_str).ok_or(ProbeErrorCode::CliVersionTooOld)?;
    if !is_supported_agy_version(ver) {
        return Err(ProbeErrorCode::CliVersionTooOld);
    }

    let rem_usage = global_deadline.saturating_duration_since(clock.now_instant());
    let usage_timeout = Duration::from_secs(12).min(rem_usage);
    if usage_timeout < Duration::from_millis(200) {
        return Err(ProbeErrorCode::DeadlineExceeded);
    }
    let print_timeout_secs = usage_timeout.as_secs().clamp(1, 10);
    let print_timeout_arg = format!("{print_timeout_secs}s");
    let usage_out = runner.run(
        "agy",
        &[
            "-p",
            "/usage",
            "--output-format",
            "json",
            "--print-timeout",
            print_timeout_arg.as_str(),
        ],
        &[("AGY_CLI_DISABLE_AUTO_UPDATE", "true")],
        None,
        usage_timeout,
    )?;
    if usage_out.status_code != Some(0) {
        return Err(ProbeErrorCode::SubprocessFailed);
    }
    parse_agy_usage_json(&usage_out.stdout, clock.now_epoch_ms())
}

pub fn probe_antigravity(
    paths: &ProbePaths,
    cached: Option<&PersistedAgCacheV1>,
    readings: Option<&Value>,
    force_refresh: bool,
    global_deadline: Instant,
    clock: &dyn Clock,
    runner: &dyn SubprocessRunner,
) -> Option<AgSnapshot> {
    probe_antigravity_since(
        paths,
        cached,
        readings,
        force_refresh,
        global_deadline,
        clock,
        runner,
        0,
    )
}

/// Exclude pre-switch snapshots before they can short-circuit the live probe.
#[allow(clippy::too_many_arguments)]
pub fn probe_antigravity_since(
    paths: &ProbePaths,
    cached: Option<&PersistedAgCacheV1>,
    readings: Option<&Value>,
    force_refresh: bool,
    global_deadline: Instant,
    clock: &dyn Clock,
    runner: &dyn SubprocessRunner,
    min_updated_at_ms: i64,
) -> Option<AgSnapshot> {
    let now_ms = clock.now_epoch_ms();
    let eligible = |s: &AgSnapshot| s.updated_at_ms >= min_updated_at_ms;
    let local_snap = load_local_quota_snapshot(&paths.agy_quota_snapshot, now_ms).filter(eligible);
    let cached = cached.filter(|c| c.updated_at_ms >= min_updated_at_ms);

    if !force_refresh {
        if let Some(ref snap) = local_snap {
            let age_ms = now_ms.saturating_sub(snap.updated_at_ms);
            if (-60_000..LOCAL_FRESH_MS).contains(&age_ms) {
                return Some(snap.clone());
            }
        }
        if let Some(c) = cached {
            let age_ms = now_ms.saturating_sub(c.updated_at_ms);
            if (-60_000..CACHE_TTL_MS).contains(&age_ms) {
                let s = c.to_snapshot(false, None);
                if s.has_any_pool() {
                    return Some(s);
                }
            }
        }
    }

    match active_collect_agy(global_deadline, clock, runner) {
        Ok(snap) => Some(snap),
        Err(err) => {
            if let Some(mut from_readings) = readings
                .and_then(extract_antigravity_from_readings)
                .filter(eligible)
            {
                from_readings.stale = true;
                from_readings.diag = Some(err);
                return Some(from_readings);
            }
            if let Some(mut stale_local) = local_snap {
                stale_local.stale = true;
                stale_local.diag = Some(err);
                return Some(stale_local);
            }
            if let Some(c) = cached {
                let s = c.to_snapshot(true, Some(err));
                if s.has_any_pool() {
                    return Some(s);
                }
            }
            Some(AgSnapshot {
                gemini_5h: None,
                gemini_7d: None,
                third_party_5h: None,
                third_party_7d: None,
                updated_at_ms: now_ms,
                stale: false,
                diag: Some(err),
            })
        }
    }
}
