use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::cache::PersistedCodexCacheV1;
use crate::http_curl::{Clock, CurlRequest, HttpClient};
use crate::model::{
    CodexPlanTierCode, CodexSnapshot, PoolWindow, ProbeErrorCode, ProbePaths,
    parse_iso8601_epoch_ms,
};
use crate::orca_readings::extract_codex_from_readings;

const MAX_AUTH_BYTES: u64 = 256 * 1024;
const MAX_ROLLOUT_TAIL_BYTES: u64 = 64 * 1024;
const LOCAL_FRESH_MS: i64 = 90_000;
const CACHE_TTL_MS: i64 = 110_000;
const CODEX_WHAM_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

fn collect_rollout_files(dir: &Path, depth: u8, out: &mut Vec<(SystemTime, PathBuf)>) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_rollout_files(&path, depth + 1, out);
        } else if meta.is_file()
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.starts_with("rollout-")
            && name.ends_with(".jsonl")
        {
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            out.push((mtime, path));
        }
    }
}

fn parse_window_obj(obj: &Map<String, Value>, now_ms: i64) -> Option<PoolWindow> {
    let used_pct = obj
        .get("used_percent")
        .or_else(|| obj.get("used_percentage"))
        .and_then(Value::as_f64)?;
    if !used_pct.is_finite() {
        return None;
    }
    let resets_at_ms = obj
        .get("resets_at")
        .or_else(|| obj.get("reset_at"))
        .and_then(|v| {
            if let Some(n) = v.as_i64() {
                Some(if n >= 1_000_000_000_000 {
                    n
                } else {
                    n.saturating_mul(1000)
                })
            } else {
                v.as_str().and_then(parse_iso8601_epoch_ms)
            }
        })
        .or_else(|| {
            obj.get("reset_after_seconds")
                .and_then(Value::as_i64)
                .map(|s| now_ms.saturating_add(s.saturating_mul(1000)))
        });
    Some(PoolWindow {
        used_pct: used_pct.clamp(0.0, 100.0),
        resets_at_ms,
    })
}

fn read_tail_lines(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let len = meta.len();
    if len > MAX_ROLLOUT_TAIL_BYTES {
        file.seek(SeekFrom::Start(len - MAX_ROLLOUT_TAIL_BYTES))
            .ok()?;
    }
    let mut buf = Vec::new();
    file.take(MAX_ROLLOUT_TAIL_BYTES)
        .read_to_end(&mut buf)
        .ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

pub fn load_local_codex_rollout(session_dirs: &[PathBuf], now_ms: i64) -> Option<CodexSnapshot> {
    let mut files = Vec::new();
    for dir in session_dirs {
        collect_rollout_files(dir, 0, &mut files);
    }
    files.sort_by_key(|b| std::cmp::Reverse(b.0));

    let mut best: Option<CodexSnapshot> = None;
    for (_, path) in files.into_iter().take(4) {
        let Some(tail) = read_tail_lines(&path) else {
            continue;
        };
        for line in tail.lines().rev() {
            let trimmed = line.trim();
            if !trimmed.starts_with('{') {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let Some(payload) = val.get("payload").and_then(Value::as_object) else {
                continue;
            };
            if payload.get("type").and_then(Value::as_str) != Some("token_count") {
                continue;
            }
            let Some(rl) = payload.get("rate_limits").and_then(Value::as_object) else {
                continue;
            };
            let ts_ms = val
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_iso8601_epoch_ms)
                .unwrap_or(now_ms);
            let session_5h = rl
                .get("primary")
                .or_else(|| rl.get("primary_window"))
                .and_then(Value::as_object)
                .and_then(|o| parse_window_obj(o, ts_ms));
            let weekly_7d = rl
                .get("secondary")
                .or_else(|| rl.get("secondary_window"))
                .and_then(Value::as_object)
                .and_then(|o| parse_window_obj(o, ts_ms));
            let plan_tier =
                CodexPlanTierCode::from_raw(rl.get("plan_type").and_then(Value::as_str));
            let snap = CodexSnapshot {
                session_5h,
                weekly_7d,
                plan_tier,
                updated_at_ms: ts_ms,
                stale: false,
                diag: None,
            };
            if snap.has_any_window() {
                if best
                    .as_ref()
                    .is_none_or(|b| snap.updated_at_ms > b.updated_at_ms)
                {
                    best = Some(snap);
                }
                break;
            }
        }
    }
    best
}

pub struct CodexAuth {
    pub access_token: String,
    pub account_id: Option<String>,
}

pub fn load_codex_auth(auth_files: &[PathBuf]) -> Option<CodexAuth> {
    for path in auth_files {
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_AUTH_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let tokens = val.get("tokens").and_then(Value::as_object);
        let access_token = tokens
            .and_then(|t| t.get("access_token"))
            .or_else(|| val.get("access_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(token) = access_token else {
            continue;
        };
        let account_id = tokens
            .and_then(|t| t.get("account_id"))
            .or_else(|| val.get("account_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        return Some(CodexAuth {
            access_token: token.to_string(),
            account_id,
        });
    }
    None
}

pub fn parse_codex_wham_usage(body: &[u8], now_ms: i64) -> Result<CodexSnapshot, ProbeErrorCode> {
    let val: Value = serde_json::from_slice(body).map_err(|_| ProbeErrorCode::MalformedResponse)?;
    let obj = val.as_object().ok_or(ProbeErrorCode::MalformedResponse)?;
    let plan_tier = CodexPlanTierCode::from_raw(obj.get("plan_type").and_then(Value::as_str));
    let rl = obj
        .get("rate_limit")
        .or_else(|| obj.get("rate_limits"))
        .and_then(Value::as_object)
        .ok_or(ProbeErrorCode::MalformedResponse)?;

    let session_5h = rl
        .get("primary_window")
        .or_else(|| rl.get("primary"))
        .and_then(Value::as_object)
        .and_then(|o| parse_window_obj(o, now_ms));
    let weekly_7d = rl
        .get("secondary_window")
        .or_else(|| rl.get("secondary"))
        .and_then(Value::as_object)
        .and_then(|o| parse_window_obj(o, now_ms));

    let snap = CodexSnapshot {
        session_5h,
        weekly_7d,
        plan_tier,
        updated_at_ms: now_ms,
        stale: false,
        diag: None,
    };
    if snap.has_any_window() {
        Ok(snap)
    } else {
        Err(ProbeErrorCode::MalformedResponse)
    }
}

fn active_collect_codex(
    paths: &ProbePaths,
    global_deadline: Instant,
    clock: &dyn Clock,
    http: &dyn HttpClient,
) -> Result<CodexSnapshot, ProbeErrorCode> {
    let auth = load_codex_auth(&paths.codex_auth_files).ok_or(ProbeErrorCode::AuthMissing)?;
    let mut headers = vec![
        (
            "Authorization".to_string(),
            format!("Bearer {}", auth.access_token),
        ),
        ("Accept".to_string(), "application/json".to_string()),
    ];
    if let Some(acct) = auth.account_id {
        headers.push(("ChatGPT-Account-Id".to_string(), acct));
    }
    let req = CurlRequest {
        method: "GET".to_string(),
        url: CODEX_WHAM_URL.to_string(),
        headers,
        body: None,
        max_time: Duration::from_secs(8),
    };
    let rem = global_deadline.saturating_duration_since(clock.now_instant());
    let resp = http.send(&req, rem)?;
    parse_codex_wham_usage(&resp.body, clock.now_epoch_ms())
}

pub fn probe_codex(
    paths: &ProbePaths,
    cached: Option<&PersistedCodexCacheV1>,
    readings: Option<&Value>,
    force_refresh: bool,
    global_deadline: Instant,
    clock: &dyn Clock,
    http: &dyn HttpClient,
) -> Option<CodexSnapshot> {
    probe_codex_since(
        paths,
        cached,
        readings,
        force_refresh,
        global_deadline,
        clock,
        http,
        0,
    )
}

/// Exclude pre-switch snapshots before they can short-circuit the live probe.
#[allow(clippy::too_many_arguments)]
pub fn probe_codex_since(
    paths: &ProbePaths,
    cached: Option<&PersistedCodexCacheV1>,
    readings: Option<&Value>,
    force_refresh: bool,
    global_deadline: Instant,
    clock: &dyn Clock,
    http: &dyn HttpClient,
    min_updated_at_ms: i64,
) -> Option<CodexSnapshot> {
    let now_ms = clock.now_epoch_ms();
    let eligible = |s: &CodexSnapshot| s.updated_at_ms >= min_updated_at_ms;
    let local_rollout =
        load_local_codex_rollout(&paths.codex_session_dirs, now_ms).filter(eligible);
    let cached = cached.filter(|c| c.updated_at_ms >= min_updated_at_ms);

    if !force_refresh {
        if let Some(ref snap) = local_rollout {
            let age_ms = now_ms.saturating_sub(snap.updated_at_ms);
            if (-60_000..LOCAL_FRESH_MS).contains(&age_ms) {
                return Some(snap.clone());
            }
        }
        if let Some(c) = cached {
            let age_ms = now_ms.saturating_sub(c.updated_at_ms);
            if (-60_000..CACHE_TTL_MS).contains(&age_ms) {
                let s = c.to_snapshot(false, None);
                if s.has_any_window() {
                    return Some(s);
                }
            }
        }
    }

    match active_collect_codex(paths, global_deadline, clock, http) {
        Ok(snap) => Some(snap),
        Err(err) => {
            if let Some(mut from_readings) = readings
                .and_then(extract_codex_from_readings)
                .filter(eligible)
            {
                from_readings.stale = true;
                from_readings.diag = Some(err);
                return Some(from_readings);
            }
            if let Some(c) = cached {
                let s = c.to_snapshot(true, Some(err));
                if s.has_any_window() {
                    return Some(s);
                }
            }
            if let Some(mut stale_local) = local_rollout {
                stale_local.stale = true;
                stale_local.diag = Some(err);
                return Some(stale_local);
            }
            Some(CodexSnapshot {
                session_5h: None,
                weekly_7d: None,
                plan_tier: CodexPlanTierCode::Unknown,
                updated_at_ms: now_ms,
                stale: false,
                diag: Some(err),
            })
        }
    }
}

/// No path supplied by the host for a managed account means no filesystem probe.
/// Never fall back to system sessions for that account.
pub fn paths_for_account(base: &ProbePaths, row: &crate::orca_accounts::Row) -> Option<ProbePaths> {
    if row.id == "system" {
        return Some(base.clone());
    }
    let home = row.home.as_ref()?.canonicalize().ok()?;
    if !home.is_dir()
        || base
            .codex_session_dirs
            .iter()
            .filter_map(|dir| dir.parent()?.canonicalize().ok())
            .any(|system| system == home)
    {
        return None;
    }
    let sessions = home.join("sessions");
    let auth = home.join("auth.json");
    if sessions.is_symlink() || auth.is_symlink() {
        return None;
    }
    Some(ProbePaths {
        codex_session_dirs: vec![sessions],
        codex_auth_files: vec![auth],
        ..base.clone()
    })
}
