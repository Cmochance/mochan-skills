use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::format::sanitize_text;
use crate::http_curl::{has_control_byte, is_valid_e2b_domain_ascii, is_valid_e2b_id_ascii};
use crate::model::{
    E2bDayBucket, E2bInvoiceSummary, E2bSnapshot, ProbeErrorCode, fnv1a64, format_utc_yyyy_mm_dd,
    parse_iso8601_epoch_ms,
};

pub(crate) const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const DEFAULT_TOKEN_ENDPOINT: &str = "https://auth.e2b.dev/oauth2/token";

#[derive(Debug, Clone)]
pub struct ValidatedE2bConfig {
    pub canonical_path: PathBuf,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub client_id: Option<String>,
    pub token_endpoint: String,
    pub project_id: Option<String>,
    pub project_domain: Option<String>,
    pub jwt_exp: Option<i64>,
    pub scope_tag: Option<u64>,
}

#[cfg(unix)]
pub(crate) fn current_euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

pub(crate) fn read_safe_e2b_config_bytes(path: &Path) -> Result<Vec<u8>, ProbeErrorCode> {
    let meta = fs::symlink_metadata(path).map_err(|_| ProbeErrorCode::AuthMissing)?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return Err(ProbeErrorCode::AuthMissing);
    }
    #[cfg(unix)]
    if meta.uid() != current_euid() {
        return Err(ProbeErrorCode::AuthMissing);
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = opts.open(path).map_err(|_| ProbeErrorCode::AuthMissing)?;
    let fmeta = file.metadata().map_err(|_| ProbeErrorCode::AuthMissing)?;
    if !fmeta.is_file() || fmeta.len() > MAX_CONFIG_BYTES {
        return Err(ProbeErrorCode::AuthMissing);
    }
    #[cfg(unix)]
    if fmeta.uid() != current_euid() {
        return Err(ProbeErrorCode::AuthMissing);
    }
    let mut bytes = Vec::with_capacity(fmeta.len() as usize);
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ProbeErrorCode::AuthMissing)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(ProbeErrorCode::AuthMissing);
    }
    Ok(bytes)
}

pub(crate) fn parse_and_validate_e2b_config_bytes(
    path: &Path,
    bytes: &[u8],
) -> Result<ValidatedE2bConfig, ProbeErrorCode> {
    let root: Value = serde_json::from_slice(bytes).map_err(|_| ProbeErrorCode::AuthMissing)?;
    let obj = root.as_object().ok_or(ProbeErrorCode::AuthMissing)?;

    let tokens = obj.get("tokens").and_then(Value::as_object);
    let access_token = tokens
        .and_then(|t| t.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(ProbeErrorCode::AuthMissing)?;
    if has_control_byte(access_token) || access_token.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(ProbeErrorCode::UnsafeHeaderOrPayload);
    }

    let refresh_token = tokens
        .and_then(|t| t.get("refresh_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if refresh_token
        .as_deref()
        .is_some_and(|s| has_control_byte(s) || s.bytes().any(|b| b.is_ascii_whitespace()))
    {
        return Err(ProbeErrorCode::UnsafeHeaderOrPayload);
    }

    let oauth = obj.get("oauth").and_then(Value::as_object);
    let token_endpoint = validate_e2b_token_endpoint(
        oauth
            .and_then(|o| o.get("token_endpoint"))
            .and_then(Value::as_str),
    )?;
    let client_id = oauth
        .and_then(|o| o.get("client_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if client_id.as_deref().is_some_and(has_control_byte) {
        return Err(ProbeErrorCode::UnsafeHeaderOrPayload);
    }

    let project_id = validate_e2b_project_id(
        obj.get("projectId")
            .or_else(|| obj.get("teamId"))
            .and_then(Value::as_str),
    )?;
    let project_domain =
        validate_e2b_project_domain(obj.get("projectDomain").and_then(Value::as_str))?;

    let (jwt_sub, jwt_exp) = decode_jwt_claims(access_token);
    let acct_id = if let Some(sub) = jwt_sub {
        Some(format!("sub:{sub}"))
    } else {
        obj.get("identity")
            .and_then(|i| i.get("email"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .map(|email| format!("email:{email}"))
    };

    let canonical_path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let scope_tag = acct_id.map(|acct| {
        non_zero_hash(
            format!(
                "e2b-scope:v2:{}:{}:{}",
                canonical_path.to_string_lossy(),
                project_id.as_deref().unwrap_or(""),
                acct
            )
            .as_bytes(),
        )
    });

    Ok(ValidatedE2bConfig {
        canonical_path,
        access_token: access_token.to_owned(),
        refresh_token,
        client_id,
        token_endpoint,
        project_id,
        project_domain,
        jwt_exp,
        scope_tag,
    })
}

pub fn read_and_validate_e2b_config(path: &Path) -> Result<ValidatedE2bConfig, ProbeErrorCode> {
    let bytes = read_safe_e2b_config_bytes(path)?;
    parse_and_validate_e2b_config_bytes(path, &bytes)
}

pub(crate) fn same_config_identity(a: &ValidatedE2bConfig, b: &ValidatedE2bConfig) -> bool {
    a.scope_tag == b.scope_tag
        && a.project_id == b.project_id
        && a.project_domain == b.project_domain
        && a.token_endpoint == b.token_endpoint
        && a.client_id == b.client_id
        && (a.scope_tag.is_some()
            || (a.access_token == b.access_token && a.refresh_token == b.refresh_token))
}

pub(crate) fn error_snapshot(
    scope_tag: Option<u64>,
    has_project: bool,
    updated_at_ms: i64,
    diag: ProbeErrorCode,
) -> E2bSnapshot {
    E2bSnapshot {
        scope_tag,
        workspace_tag: 0,
        has_project,
        credit_state_ok: true,
        remaining_usd: None,
        ledger_balance_usd: None,
        total_granted_usd: None,
        month_to_date_usd: 0.0,
        today_utc_used_usd: 0.0,
        lifetime_used_usd: 0.0,
        lifetime_vcpu_usd: 0.0,
        lifetime_ram_usd: 0.0,
        lifetime_vcpu_secs: 0.0,
        lifetime_ram_gib_secs: 0.0,
        today_sandboxes: 0,
        month_sandboxes: 0,
        lifetime_sandboxes: 0,
        running_sandboxes: None,
        paused_sandboxes: None,
        nearest_expires_at_ms: None,
        daily_30d: Vec::new(),
        invoices: Vec::new(),
        updated_at_ms,
        stale: false,
        diag: Some(diag),
    }
}

pub fn validate_e2b_token_endpoint(raw: Option<&str>) -> Result<String, ProbeErrorCode> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(DEFAULT_TOKEN_ENDPOINT.to_owned());
    };
    if s == "https://auth.e2b.dev/oauth2/token" || s == "https://auth.e2b.app/oauth2/token" {
        Ok(s.to_owned())
    } else {
        Err(ProbeErrorCode::UnsafeHeaderOrPayload)
    }
}

pub fn validate_e2b_project_id(raw: Option<&str>) -> Result<Option<String>, ProbeErrorCode> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if is_valid_e2b_id_ascii(s) {
        Ok(Some(s.to_owned()))
    } else {
        Err(ProbeErrorCode::UnsafeHeaderOrPayload)
    }
}

pub fn validate_e2b_project_domain(raw: Option<&str>) -> Result<Option<String>, ProbeErrorCode> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if is_valid_e2b_domain_ascii(s) {
        Ok(Some(s.to_owned()))
    } else {
        Err(ProbeErrorCode::UnsafeHeaderOrPayload)
    }
}

fn decode_b64url(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

pub(crate) fn decode_jwt_claims(token: &str) -> (Option<String>, Option<i64>) {
    let mut parts = token.split('.');
    let _hdr = parts.next();
    let Some(payload) = parts.next() else {
        return (None, None);
    };
    if parts.next().is_none() || parts.next().is_some() {
        return (None, None);
    }
    let Some(bytes) = decode_b64url(payload) else {
        return (None, None);
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return (None, None);
    };
    let sub = val
        .get("sub")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let exp = val.get("exp").and_then(Value::as_i64);
    (sub, exp)
}

pub(crate) fn form_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(crate) enum WorkspaceResolution {
    Matched { ws_id: String, ws_tag: u64 },
    Invalid(ProbeErrorCode),
}

pub(crate) struct ParsedCredit {
    pub credit_state_ok: bool,
    pub remaining_usd: f64,
    pub ledger_balance_usd: f64,
    pub month_to_date_usd: f64,
    pub total_granted_usd: Option<f64>,
    pub nearest_expires_at_ms: Option<i64>,
}

pub(crate) struct ParsedUsage {
    pub today_utc_used_usd: f64,
    pub lifetime_used_usd: f64,
    pub lifetime_vcpu_usd: f64,
    pub lifetime_ram_usd: f64,
    pub lifetime_vcpu_secs: f64,
    pub lifetime_ram_gib_secs: f64,
    pub today_sandboxes: u64,
    pub month_sandboxes: u64,
    pub lifetime_sandboxes: u64,
    pub daily_30d: Vec<E2bDayBucket>,
}

pub(crate) fn non_zero_hash(bytes: &[u8]) -> u64 {
    let h = fnv1a64(bytes);
    if h == 0 { 1 } else { h }
}

fn has_billing_cap(ws: &Value) -> bool {
    ws.get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|caps| caps.iter().any(|c| c.as_str() == Some("workspace:billing")))
}

pub(crate) fn resolve_workspace(me: &Value, project_id: Option<&str>) -> WorkspaceResolution {
    let Some(workspaces) = me.get("workspaces").and_then(Value::as_array) else {
        return WorkspaceResolution::Invalid(ProbeErrorCode::MalformedResponse);
    };
    if let Some(pid) = project_id {
        let mut matched: Option<&Value> = None;
        for ws in workspaces {
            let has_proj = ws
                .get("projects")
                .and_then(Value::as_array)
                .is_some_and(|ps| {
                    ps.iter()
                        .any(|p| p.get("id").and_then(Value::as_str) == Some(pid))
                });
            if has_proj {
                if matched.is_some() {
                    return WorkspaceResolution::Invalid(ProbeErrorCode::HttpForbidden);
                }
                matched = Some(ws);
            }
        }
        let Some(ws) = matched else {
            return WorkspaceResolution::Invalid(ProbeErrorCode::HttpForbidden);
        };
        if !has_billing_cap(ws) {
            return WorkspaceResolution::Invalid(ProbeErrorCode::HttpForbidden);
        }
        let Some(ws_id) = ws
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| is_valid_e2b_id_ascii(id))
        else {
            return WorkspaceResolution::Invalid(ProbeErrorCode::MalformedResponse);
        };
        WorkspaceResolution::Matched {
            ws_id: ws_id.to_owned(),
            ws_tag: non_zero_hash(format!("e2b-ws:{ws_id}").as_bytes()),
        }
    } else {
        let billing: Vec<&str> = workspaces
            .iter()
            .filter(|ws| has_billing_cap(ws))
            .filter_map(|ws| {
                ws.get("id")
                    .and_then(Value::as_str)
                    .filter(|id| is_valid_e2b_id_ascii(id))
            })
            .collect();
        if billing.len() != 1 {
            return WorkspaceResolution::Invalid(ProbeErrorCode::HttpForbidden);
        }
        let ws_id = billing[0];
        WorkspaceResolution::Matched {
            ws_id: ws_id.to_owned(),
            ws_tag: non_zero_hash(format!("e2b-ws:{ws_id}").as_bytes()),
        }
    }
}

fn parse_usd_str(v: Option<&Value>) -> Result<f64, ProbeErrorCode> {
    let raw = v
        .and_then(Value::as_str)
        .ok_or(ProbeErrorCode::MalformedResponse)?;
    let n: f64 = raw
        .trim()
        .parse()
        .map_err(|_| ProbeErrorCode::MalformedResponse)?;
    if n.is_finite() {
        Ok(n)
    } else {
        Err(ProbeErrorCode::MalformedResponse)
    }
}

fn parse_nonneg_usd_str(v: Option<&Value>) -> Result<f64, ProbeErrorCode> {
    let n = parse_usd_str(v)?;
    if n >= 0.0 {
        Ok(n)
    } else {
        Err(ProbeErrorCode::MalformedResponse)
    }
}

pub(crate) fn parse_credit(val: &Value, now_ms: i64) -> Result<ParsedCredit, ProbeErrorCode> {
    let obj = val.as_object().ok_or(ProbeErrorCode::MalformedResponse)?;
    let remaining_usd = parse_usd_str(obj.get("remaining_usd"))?;
    let ledger_balance_usd = parse_usd_str(obj.get("ledger_balance_usd"))?;
    let month_to_date_usd = parse_nonneg_usd_str(obj.get("month_to_date_usage_usd"))?;
    let credit_state_ok = obj
        .get("credit_state")
        .and_then(Value::as_str)
        .is_none_or(|s| s.eq_ignore_ascii_case("ok"));

    // Online API returns `grants`; fall back to OpenAPI spec `lots` ONLY when `grants` is absent.
    let grant_list = obj.get("grants").or_else(|| obj.get("lots"));

    let (total_granted_usd, nearest_expires_at_ms) = if let Some(list_val) = grant_list {
        let arr = list_val
            .as_array()
            .ok_or(ProbeErrorCode::MalformedResponse)?;
        let mut granted_sum = 0.0_f64;
        let mut nearest: Option<i64> = None;
        for item in arr {
            let status_active = item
                .get("status")
                .and_then(Value::as_str)
                .is_none_or(|s| s.eq_ignore_ascii_case("active"));
            if !status_active {
                continue;
            }
            if let Some(g_val) = item.get("granted_usd") {
                granted_sum += parse_nonneg_usd_str(Some(g_val))?;
            }
            if let Some(exp_ms) = item
                .get("expires_at")
                .and_then(Value::as_str)
                .and_then(parse_iso8601_epoch_ms)
                .filter(|&t| t > now_ms)
            {
                nearest = Some(nearest.map_or(exp_ms, |prev| prev.min(exp_ms)));
            }
        }
        (Some(granted_sum), nearest)
    } else {
        (None, None)
    };

    Ok(ParsedCredit {
        credit_state_ok,
        remaining_usd,
        ledger_balance_usd,
        month_to_date_usd,
        total_granted_usd,
        nearest_expires_at_ms,
    })
}

pub(crate) fn parse_usage(val: &Value, now_ms: i64) -> Result<ParsedUsage, ProbeErrorCode> {
    let projects = val
        .get("projects")
        .and_then(Value::as_array)
        .ok_or(ProbeErrorCode::MalformedResponse)?;
    let today_str = format_utc_yyyy_mm_dd(now_ms);
    let month_prefix = &today_str[..7];

    let mut day_map: BTreeMap<String, (f64, f64, f64, u64)> = BTreeMap::new();
    let mut lifetime_used_usd = 0.0_f64;
    let mut lifetime_vcpu_usd = 0.0_f64;
    let mut lifetime_ram_usd = 0.0_f64;
    let mut lifetime_vcpu_secs = 0.0_f64;
    let mut lifetime_ram_gib_secs = 0.0_f64;
    let mut today_sandboxes = 0_u64;
    let mut month_sandboxes = 0_u64;
    let mut lifetime_sandboxes = 0_u64;

    for proj in projects {
        let Some(meters) = proj.get("meters").and_then(Value::as_array) else {
            continue;
        };
        for meter_obj in meters {
            let Some(meter) = meter_obj.get("meter").and_then(Value::as_str) else {
                continue;
            };
            let Some(buckets) = meter_obj.get("buckets").and_then(Value::as_array) else {
                continue;
            };
            for bucket in buckets {
                let period_str = bucket
                    .get("period_start")
                    .and_then(Value::as_str)
                    .ok_or(ProbeErrorCode::MalformedResponse)?;
                let period_ms =
                    parse_iso8601_epoch_ms(period_str).ok_or(ProbeErrorCode::MalformedResponse)?;
                let day_key = format_utc_yyyy_mm_dd(period_ms);
                let amt = parse_nonneg_usd_str(bucket.get("amount_usd"))?;
                let qty = parse_nonneg_usd_str(bucket.get("quantity"))?;

                let entry = day_map.entry(day_key.clone()).or_insert((0.0, 0.0, 0.0, 0));
                entry.0 += amt;
                lifetime_used_usd += amt;

                match meter {
                    "vcpu_seconds" => {
                        entry.1 += amt;
                        lifetime_vcpu_usd += amt;
                        lifetime_vcpu_secs += qty;
                    }
                    "ram_gib_seconds" => {
                        entry.2 += amt;
                        lifetime_ram_usd += amt;
                        lifetime_ram_gib_secs += qty;
                    }
                    "sandbox_count" => {
                        let cnt = qty.round().max(0.0) as u64;
                        entry.3 = entry.3.saturating_add(cnt);
                        lifetime_sandboxes = lifetime_sandboxes.saturating_add(cnt);
                        if day_key == today_str {
                            today_sandboxes = today_sandboxes.saturating_add(cnt);
                        }
                        if day_key.starts_with(month_prefix) {
                            month_sandboxes = month_sandboxes.saturating_add(cnt);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let today_utc_used_usd = day_map.get(&today_str).map_or(0.0, |e| e.0);
    let today_days = now_ms.div_euclid(86_400_000);
    let mut daily_30d = Vec::with_capacity(30);
    for offset in (0..30).rev() {
        let day_ms = (today_days - offset) * 86_400_000;
        let date = format_utc_yyyy_mm_dd(day_ms);
        let (total_usd, vcpu_usd, ram_usd, sandboxes) =
            day_map.get(&date).copied().unwrap_or((0.0, 0.0, 0.0, 0));
        daily_30d.push(E2bDayBucket {
            date,
            total_usd,
            vcpu_usd,
            ram_usd,
            sandboxes,
        });
    }

    Ok(ParsedUsage {
        today_utc_used_usd,
        lifetime_used_usd,
        lifetime_vcpu_usd,
        lifetime_ram_usd,
        lifetime_vcpu_secs,
        lifetime_ram_gib_secs,
        today_sandboxes,
        month_sandboxes,
        lifetime_sandboxes,
        daily_30d,
    })
}

pub(crate) fn parse_invoices(val: &Value) -> Vec<E2bInvoiceSummary> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(created_ms) = item
            .get("created")
            .and_then(Value::as_str)
            .and_then(parse_iso8601_epoch_ms)
        else {
            continue;
        };
        let Some(status_raw) = item
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(credits_used_cents) = item.get("credits_used_usd_cents").and_then(Value::as_i64)
        else {
            continue;
        };
        let Some(total_cents) = item.get("total_usd_cents").and_then(Value::as_i64) else {
            continue;
        };
        let Some(remaining_cents) = item.get("remaining_usd_cents").and_then(Value::as_i64) else {
            continue;
        };
        out.push(E2bInvoiceSummary {
            created_date: format_utc_yyyy_mm_dd(created_ms),
            status: sanitize_text(status_raw, 32),
            credits_used_cents,
            total_cents,
            remaining_cents,
        });
    }
    out.sort_by(|a, b| b.created_date.cmp(&a.created_date));
    out.truncate(12);
    out
}
