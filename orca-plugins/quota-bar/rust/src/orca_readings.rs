use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::model::{AgSnapshot, CodexPlanTierCode, CodexSnapshot, PoolWindow};

const MAX_READINGS_BYTES: u64 = 4 * 1024 * 1024;

pub fn load_orca_readings(path: &Path) -> Option<Value> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_READINGS_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn latest_point(entry: &Value) -> Option<(i64, PoolWindow)> {
    let pts = entry.get("points")?.as_array()?;
    let mut best: Option<(i64, PoolWindow)> = None;
    for pt in pts {
        let arr = pt.as_array()?;
        let ts_sec = arr.first()?.as_i64()?;
        let used_pct = arr.get(1)?.as_f64()?;
        if !used_pct.is_finite() {
            continue;
        }
        let resets_at_ms = arr.get(2).and_then(Value::as_i64).map(|sec| {
            if sec >= 1_000_000_000_000 {
                sec
            } else {
                sec.saturating_mul(1000)
            }
        });
        let ts_ms = if ts_sec >= 1_000_000_000_000 {
            ts_sec
        } else {
            ts_sec.saturating_mul(1000)
        };
        let win = PoolWindow {
            used_pct: used_pct.clamp(0.0, 100.0),
            resets_at_ms,
        };
        if best.is_none_or(|(prev_ts, _)| ts_ms >= prev_ts) {
            best = Some((ts_ms, win));
        }
    }
    best
}

pub fn extract_antigravity_from_readings(val: &Value) -> Option<AgSnapshot> {
    extract_antigravity_by_tag(val, None)
}

pub fn extract_antigravity_by_tag(val: &Value, expected_tag: Option<u64>) -> Option<AgSnapshot> {
    let series = val.get("series")?.as_object()?;
    let mut by_account: HashMap<&str, (i64, AgSnapshot)> = HashMap::new();

    for (key, entry) in series {
        let mut parts = key.split('|');
        let Some(host) = parts.next() else { continue };
        let Some(provider) = parts.next() else {
            continue;
        };
        let Some(account) = parts.next() else {
            continue;
        };
        let Some(bucket) = parts.next() else { continue };
        if host != "local"
            || provider != "antigravity"
            || parts.next().is_some()
            || expected_tag
                .is_some_and(|tag| crate::model::hash_account_tag(provider, account) != tag)
        {
            continue;
        }
        let Some((ts_ms, win)) = latest_point(entry) else {
            continue;
        };
        let slot = by_account.entry(account).or_insert_with(|| {
            (
                ts_ms,
                AgSnapshot {
                    gemini_5h: None,
                    gemini_7d: None,
                    third_party_5h: None,
                    third_party_7d: None,
                    updated_at_ms: ts_ms,
                    stale: true,
                    diag: None,
                },
            )
        });
        if ts_ms > slot.0 {
            slot.0 = ts_ms;
            slot.1.updated_at_ms = ts_ms;
        }
        match bucket {
            "gemini-5h" => slot.1.gemini_5h = Some(win),
            "gemini-weekly" => slot.1.gemini_7d = Some(win),
            "3p-5h" => slot.1.third_party_5h = Some(win),
            "3p-weekly" => slot.1.third_party_7d = Some(win),
            _ => {}
        }
    }

    by_account
        .into_values()
        .filter(|(_, snap)| snap.has_any_pool())
        .max_by_key(|(ts, _)| *ts)
        .map(|(_, snap)| snap)
}

pub fn extract_codex_from_readings(val: &Value) -> Option<CodexSnapshot> {
    extract_codex_by_tag(val, None)
}

pub fn extract_codex_by_tag(val: &Value, expected_tag: Option<u64>) -> Option<CodexSnapshot> {
    let series = val.get("series")?.as_object()?;
    let mut by_account: HashMap<&str, (i64, CodexSnapshot)> = HashMap::new();

    for (key, entry) in series {
        let mut parts = key.split('|');
        let Some(host) = parts.next() else { continue };
        let Some(provider) = parts.next() else {
            continue;
        };
        let Some(account) = parts.next() else {
            continue;
        };
        let Some(bucket) = parts.next() else { continue };
        if host != "local"
            || provider != "codex"
            || parts.next().is_some()
            || expected_tag
                .is_some_and(|tag| crate::model::hash_account_tag(provider, account) != tag)
        {
            continue;
        }
        let Some((ts_ms, win)) = latest_point(entry) else {
            continue;
        };
        let slot = by_account.entry(account).or_insert_with(|| {
            (
                ts_ms,
                CodexSnapshot {
                    session_5h: None,
                    weekly_7d: None,
                    plan_tier: CodexPlanTierCode::Unknown,
                    updated_at_ms: ts_ms,
                    stale: true,
                    diag: None,
                },
            )
        });
        if ts_ms > slot.0 {
            slot.0 = ts_ms;
            slot.1.updated_at_ms = ts_ms;
        }
        match bucket {
            "session" => slot.1.session_5h = Some(win),
            "weekly" => slot.1.weekly_7d = Some(win),
            _ => {}
        }
    }

    by_account
        .into_values()
        .filter(|(_, snap)| snap.has_any_window())
        .max_by_key(|(ts, _)| *ts)
        .map(|(_, snap)| snap)
}
