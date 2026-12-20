use std::collections::BTreeMap;

use serde_json::Value;

use crate::format::sanitize_text;
use crate::http_curl::{is_valid_e2b_domain_ascii, is_valid_e2b_id_ascii};
use crate::model::{
    E2bDayBucket, E2bInvoiceSummary, ProbeErrorCode, fnv1a64, format_utc_yyyy_mm_dd,
    parse_iso8601_epoch_ms,
};

const DEFAULT_TOKEN_ENDPOINT: &str = "https://auth.e2b.dev/oauth2/token";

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
