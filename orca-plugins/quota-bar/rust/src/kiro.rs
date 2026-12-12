use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension};
use serde_json::{Map, Value, json};

use crate::cache::PersistedKiroCacheV1;
use crate::http_curl::{
    Clock, CurlRequest, HttpClient, SubprocessRunner, has_control_byte, is_valid_aws_region_ascii,
};
use crate::model::{
    KiroAccountingMode, KiroSnapshot, ProbeErrorCode, ProbePaths, parse_iso8601_epoch_ms,
};

const CACHE_TTL_MS: i64 = 110_000;
const TOKEN_EXPIRY_MARGIN_MS: i64 = 30_000;
const MIN_BUDGET_FOR_CLI_REFRESH: Duration = Duration::from_secs(10);

fn map_sqlite_err(err: &rusqlite::Error) -> ProbeErrorCode {
    if let rusqlite::Error::SqliteFailure(ffi_err, _) = err
        && matches!(
            ffi_err.code,
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
        )
    {
        return ProbeErrorCode::SqliteBusy;
    }
    ProbeErrorCode::SqliteUnreadable
}

pub fn open_kiro_readonly_db(path: &Path) -> Result<Connection, ProbeErrorCode> {
    let meta = fs::symlink_metadata(path).map_err(|_| ProbeErrorCode::SqliteUnreadable)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(ProbeErrorCode::SqliteUnreadable);
    }

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(|e| map_sqlite_err(&e))?;
    conn.busy_timeout(Duration::from_millis(250))
        .map_err(|e| map_sqlite_err(&e))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|e| map_sqlite_err(&e))?;
    Ok(conn)
}

#[derive(Debug, Clone)]
pub struct KiroAuthRecord {
    pub access_token: String,
    pub expires_at_ms: Option<i64>,
    pub profile_arn: Option<String>,
}

pub fn read_kiro_auth(db_path: &Path) -> Result<KiroAuthRecord, ProbeErrorCode> {
    let conn = open_kiro_readonly_db(db_path)?;

    let mut token_raw: Option<String> = None;
    for key in ["kirocli:odic:token", "kirocli:social:token"] {
        let row: Option<String> = conn
            .query_row("SELECT value FROM auth_kv WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| map_sqlite_err(&e))?;
        if let Some(val) = row
            && !val.trim().is_empty()
        {
            token_raw = Some(val);
            break;
        }
    }

    let token_str = token_raw.ok_or(ProbeErrorCode::AuthMissing)?;
    let token_val: Value =
        serde_json::from_str(&token_str).map_err(|_| ProbeErrorCode::AuthMissing)?;
    let access_token = token_val
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(ProbeErrorCode::AuthMissing)?
        .to_string();

    let expires_at_ms = token_val.get("expires_at").and_then(|v| {
        if let Some(s) = v.as_str() {
            parse_iso8601_epoch_ms(s)
        } else {
            v.as_i64()
                .map(|n| if n >= 1_000_000_000_000 { n } else { n * 1000 })
        }
    });

    let token_arn = token_val
        .get("profile_arn")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let state_arn: Option<String> = conn
        .query_row(
            "SELECT value FROM state WHERE key = 'api.codewhisperer.profile'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| map_sqlite_err(&e))?
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| {
            v.get("arn")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        });

    Ok(KiroAuthRecord {
        access_token,
        expires_at_ms,
        profile_arn: state_arn.or(token_arn),
    })
}

pub fn resolve_kiro_endpoint(arn: Option<&str>) -> Result<(String, String), ProbeErrorCode> {
    let Some(arn_str) = arn else {
        return Ok((
            "https://codewhisperer.us-east-1.amazonaws.com/".to_string(),
            "{}".to_string(),
        ));
    };

    if has_control_byte(arn_str) || !arn_str.starts_with("arn:aws:codewhisperer:") {
        return Err(ProbeErrorCode::InvalidRegion);
    }

    let parts: Vec<&str> = arn_str.split(':').collect();
    if parts.len() < 6 {
        return Err(ProbeErrorCode::InvalidRegion);
    }
    let region = parts[3];
    if region.is_empty() || !is_valid_aws_region_ascii(region) {
        return Err(ProbeErrorCode::InvalidRegion);
    }

    let url = if region == "eu-central-1" {
        "https://q.eu-central-1.amazonaws.com/".to_string()
    } else {
        format!("https://codewhisperer.{region}.amazonaws.com/")
    };
    let body = json!({ "profileArn": arn_str }).to_string();
    Ok((url, body))
}

fn precise_non_neg(obj: &Map<String, Value>, base: &str) -> Option<f64> {
    let prec_key = format!("{base}WithPrecision");
    let raw = match obj.get(&prec_key) {
        Some(v) if !v.is_null() => Some(v),
        _ => obj.get(base),
    }?;
    let num = raw.as_f64()?;
    if !num.is_finite() {
        return None;
    }
    Some(num.max(0.0))
}

fn parse_reset_epoch_ms(val: Option<&Value>) -> Option<i64> {
    let n = val?.as_f64()?;
    if !n.is_finite() {
        return None;
    }
    // Valid Unix epoch seconds range: ~2001..2100
    if (1_000_000_000.0..=4_102_444_800.0).contains(&n) {
        Some((n * 1000.0).round() as i64)
    } else {
        None
    }
}

pub fn parse_kiro_usage_limits(body: &[u8], now_ms: i64) -> Result<KiroSnapshot, ProbeErrorCode> {
    let root: Value =
        serde_json::from_slice(body).map_err(|_| ProbeErrorCode::MalformedResponse)?;
    let root_obj = root.as_object().ok_or(ProbeErrorCode::MalformedResponse)?;
    let now_sec = (now_ms as f64) / 1000.0;

    let credit = root_obj
        .get("usageBreakdownList")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find_map(|item| {
                let o = item.as_object()?;
                if o.get("resourceType").and_then(Value::as_str) == Some("CREDIT") {
                    Some(o)
                } else {
                    None
                }
            })
        });

    let Some(credit_obj) = credit else {
        return Ok(KiroSnapshot {
            mode: KiroAccountingMode::UnknownLimit,
            plan_used: 0.0,
            plan_limit: 0.0,
            bonus_used: 0.0,
            bonus_limit: 0.0,
            trial_used: 0.0,
            trial_limit: 0.0,
            addon_used: 0.0,
            addon_limit: 0.0,
            combined_total_known: false,
            resets_at_ms: parse_reset_epoch_ms(root_obj.get("nextDateReset")),
            updated_at_ms: now_ms,
            stale: false,
            diag: None,
        });
    };

    let resets_at_ms = parse_reset_epoch_ms(credit_obj.get("nextDateReset"))
        .or_else(|| parse_reset_epoch_ms(root_obj.get("nextDateReset")));

    // 1. Plan pool
    let raw_used = precise_non_neg(credit_obj, "currentUsage").unwrap_or(0.0);
    let overages = precise_non_neg(credit_obj, "currentOverages").unwrap_or(0.0);
    let plan_limit = precise_non_neg(credit_obj, "usageLimit").unwrap_or(0.0);
    let plan_used = (raw_used - overages).max(0.0);

    // 2. Free trial pool
    let (trial_used, trial_limit) =
        if let Some(ft) = credit_obj.get("freeTrialInfo").and_then(Value::as_object) {
            let expired_status = ft
                .get("freeTrialStatus")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("EXPIRED"));
            let expired_time = ft
                .get("freeTrialExpiry")
                .and_then(Value::as_f64)
                .is_some_and(|exp| exp.is_finite() && exp <= now_sec);
            if !expired_status && !expired_time {
                (
                    precise_non_neg(ft, "currentUsage").unwrap_or(0.0),
                    precise_non_neg(ft, "usageLimit").unwrap_or(0.0),
                )
            } else {
                (0.0, 0.0)
            }
        } else {
            (0.0, 0.0)
        };

    // 3. Active bonuses pool
    let mut bonus_used = 0.0;
    let mut bonus_limit = 0.0;
    if let Some(bonuses) = credit_obj.get("bonuses").and_then(Value::as_array) {
        for item in bonuses {
            let Some(bobj) = item.as_object() else {
                continue;
            };
            let status = bobj.get("status").and_then(Value::as_str);
            let is_active = match status {
                Some(s) => s.eq_ignore_ascii_case("ACTIVE"),
                None => bobj
                    .get("expiresAt")
                    .and_then(Value::as_f64)
                    .is_some_and(|exp| exp.is_finite() && exp > now_sec),
            };
            if !is_active {
                continue;
            }
            bonus_used += precise_non_neg(bobj, "currentUsage").unwrap_or(0.0);
            bonus_limit += precise_non_neg(bobj, "usageLimit").unwrap_or(0.0);
        }
    }

    // 4. Add-ons pool (strictly mutually exclusive: addOnMetadata.addOns vs overageCredits)
    let mut addon_used = 0.0;
    let mut addon_limit = 0.0;
    if let Some(addons) = credit_obj
        .get("addOnMetadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("addOns"))
        .and_then(Value::as_array)
    {
        for item in addons {
            if let Some(aobj) = item.as_object() {
                addon_used += precise_non_neg(aobj, "currentUsage").unwrap_or(0.0);
                addon_limit += precise_non_neg(aobj, "usageLimit").unwrap_or(0.0);
            }
        }
    } else if let Some(oc) = credit_obj.get("overageCredits").and_then(Value::as_object) {
        addon_used = precise_non_neg(oc, "currentUsage").unwrap_or(0.0);
        addon_limit = precise_non_neg(oc, "usageLimit").unwrap_or(0.0);
    }

    let (mode, combined_total_known) = if plan_limit > 0.0 {
        let known = !(bonus_limit > 0.0 && bonus_used > 0.0);
        (KiroAccountingMode::PlanPrimary, known)
    } else if trial_limit > 0.0 {
        let known = !(bonus_limit > 0.0 && bonus_used > 0.0);
        (KiroAccountingMode::TrialPrimary, known)
    } else if (bonus_limit + addon_limit) > 0.0 {
        (KiroAccountingMode::GrantsOnly, true)
    } else {
        (KiroAccountingMode::UnknownLimit, false)
    };

    Ok(KiroSnapshot {
        mode,
        plan_used,
        plan_limit,
        bonus_used,
        bonus_limit,
        trial_used,
        trial_limit,
        addon_used,
        addon_limit,
        combined_total_known,
        resets_at_ms,
        updated_at_ms: now_ms,
        stale: false,
        diag: None,
    })
}

fn fetch_kiro_usage_once(
    auth: &KiroAuthRecord,
    max_time: Duration,
    global_deadline: Instant,
    clock: &dyn Clock,
    http: &dyn HttpClient,
) -> Result<KiroSnapshot, ProbeErrorCode> {
    let (url, body) = resolve_kiro_endpoint(auth.profile_arn.as_deref())?;
    let req = CurlRequest {
        method: "POST".to_string(),
        url,
        headers: vec![
            (
                "Content-Type".to_string(),
                "application/x-amz-json-1.0".to_string(),
            ),
            (
                "X-Amz-Target".to_string(),
                "AmazonCodeWhispererService.GetUsageLimits".to_string(),
            ),
            (
                "Authorization".to_string(),
                format!("Bearer {}", auth.access_token),
            ),
        ],
        body: Some(body),
        max_time,
    };
    let rem = global_deadline.saturating_duration_since(clock.now_instant());
    let resp = http.send(&req, rem)?;
    parse_kiro_usage_limits(&resp.body, clock.now_epoch_ms())
}

fn try_cli_refresh(
    global_deadline: Instant,
    clock: &dyn Clock,
    runner: &dyn SubprocessRunner,
) -> Result<(), ProbeErrorCode> {
    let rem = global_deadline.saturating_duration_since(clock.now_instant());
    if rem < MIN_BUDGET_FOR_CLI_REFRESH {
        return Err(ProbeErrorCode::DeadlineExceeded);
    }
    let timeout = Duration::from_secs(8).min(rem.saturating_sub(Duration::from_secs(2)));
    let out = runner.run(
        "kiro-cli",
        &["chat", "--no-interactive", "--v2", "/usage"],
        &[],
        None,
        timeout,
    )?;
    if out.status_code == Some(0) {
        Ok(())
    } else {
        Err(ProbeErrorCode::SubprocessFailed)
    }
}

fn active_collect_kiro(
    paths: &ProbePaths,
    global_deadline: Instant,
    clock: &dyn Clock,
    runner: &dyn SubprocessRunner,
    http: &dyn HttpClient,
) -> Result<KiroSnapshot, ProbeErrorCode> {
    let mut auth = read_kiro_auth(&paths.kiro_db_path)?;
    let mut refreshed = false;

    let now_ms = clock.now_epoch_ms();
    if let Some(exp_ms) = auth.expires_at_ms
        && exp_ms - now_ms <= TOKEN_EXPIRY_MARGIN_MS
    {
        let rem = global_deadline.saturating_duration_since(clock.now_instant());
        if rem >= MIN_BUDGET_FOR_CLI_REFRESH {
            refreshed = true;
            if try_cli_refresh(global_deadline, clock, runner).is_ok()
                && let Ok(new_auth) = read_kiro_auth(&paths.kiro_db_path)
            {
                auth = new_auth;
            }
        }
    }

    match fetch_kiro_usage_once(&auth, Duration::from_secs(6), global_deadline, clock, http) {
        Ok(snap) => Ok(snap),
        Err(err @ (ProbeErrorCode::HttpUnauthorized | ProbeErrorCode::HttpForbidden))
            if !refreshed =>
        {
            let rem = global_deadline.saturating_duration_since(clock.now_instant());
            if rem < MIN_BUDGET_FOR_CLI_REFRESH {
                return Err(err);
            }
            try_cli_refresh(global_deadline, clock, runner)?;
            let new_auth = read_kiro_auth(&paths.kiro_db_path)?;
            fetch_kiro_usage_once(
                &new_auth,
                Duration::from_secs(4),
                global_deadline,
                clock,
                http,
            )
        }
        Err(err) => Err(err),
    }
}

pub fn probe_kiro(
    paths: &ProbePaths,
    cached: Option<&PersistedKiroCacheV1>,
    force_refresh: bool,
    global_deadline: Instant,
    clock: &dyn Clock,
    runner: &dyn SubprocessRunner,
    http: &dyn HttpClient,
) -> Option<KiroSnapshot> {
    let now_ms = clock.now_epoch_ms();

    if !force_refresh && let Some(c) = cached {
        let age_ms = now_ms - c.updated_at_ms;
        if (-60_000..CACHE_TTL_MS).contains(&age_ms) {
            return Some(c.to_snapshot(false, None));
        }
    }

    match active_collect_kiro(paths, global_deadline, clock, runner, http) {
        Ok(snap) => Some(snap),
        Err(err) => {
            if let Some(c) = cached {
                return Some(c.to_snapshot(true, Some(err)));
            }
            Some(KiroSnapshot {
                mode: KiroAccountingMode::UnknownLimit,
                plan_used: 0.0,
                plan_limit: 0.0,
                bonus_used: 0.0,
                bonus_limit: 0.0,
                trial_used: 0.0,
                trial_limit: 0.0,
                addon_used: 0.0,
                addon_limit: 0.0,
                combined_total_known: false,
                resets_at_ms: None,
                updated_at_ms: now_ms,
                stale: false,
                diag: Some(err),
            })
        }
    }
}
