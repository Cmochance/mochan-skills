use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

use crate::time_util::CivilDate;
use crate::usage::DayAgg;

pub fn metric_label(metric: &str) -> &str {
    match metric {
        "tokens" => "Tokens (In+Out)",
        "all-tokens" => "All Tokens (In+Cache+Out)",
        "messages" => "User Messages",
        "steps" => "Model Steps",
        "tools" => "Tool Calls",
        other => other,
    }
}

pub fn metric_value_for_day(rec: &DayAgg, metric: &str) -> u64 {
    match metric {
        "tokens" => rec.in_tok.saturating_add(rec.out_tok),
        "all-tokens" => rec
            .in_tok
            .saturating_add(rec.cache)
            .saturating_add(rec.out_tok),
        "messages" => rec.messages,
        "steps" => rec.steps,
        "tools" => rec.tools,
        _ => rec.in_tok.saturating_add(rec.out_tok),
    }
}

pub fn metric_value_for_model(vals: &[u64; 5], metric: &str) -> u64 {
    let [s, i, c, o, t] = *vals;
    match metric {
        "tokens" => i.saturating_add(o),
        "all-tokens" => i.saturating_add(c).saturating_add(o),
        "steps" => s,
        "tools" => t,
        _ => i.saturating_add(o),
    }
}

/// Compute `(current_streak, longest_streak, busiest_day, busiest_tokens)`.
pub fn compute_streaks(
    daily: &BTreeMap<String, DayAgg>,
    today: CivilDate,
) -> (u64, u64, String, u64) {
    let mut active_dates: Vec<CivilDate> = daily
        .iter()
        .filter(|(_, rec)| rec.in_tok > 0 || rec.out_tok > 0 || rec.steps > 0 || rec.messages > 0)
        .filter_map(|(d, _)| CivilDate::from_iso(d))
        .collect();
    active_dates.sort();
    active_dates.dedup();
    if active_dates.is_empty() {
        return (0, 0, "-".to_string(), 0);
    }

    let active_set: HashSet<CivilDate> = active_dates.iter().copied().collect();
    let mut cur: u64 = 0;
    let mut probe = if active_set.contains(&today) {
        today
    } else {
        today.add_days(-1)
    };
    while active_set.contains(&probe) {
        cur += 1;
        probe = probe.add_days(-1);
    }

    let mut longest: u64 = 0;
    let mut run: u64 = 0;
    let mut prev: Option<CivilDate> = None;
    for d in active_dates {
        if prev.is_some_and(|p| d.days_since(p) == 1) {
            run += 1;
        } else {
            run = 1;
        }
        if run > longest {
            longest = run;
        }
        prev = Some(d);
    }

    let mut busiest_day = String::from("-");
    let mut busiest_tok: u64 = 0;
    let mut has_busiest = false;
    for (day, rec) in daily {
        let tok = rec.in_tok.saturating_add(rec.out_tok);
        if !has_busiest || tok > busiest_tok {
            busiest_day = day.clone();
            busiest_tok = tok;
            has_busiest = true;
        }
    }

    (cur, longest, busiest_day, busiest_tok)
}

/// Compute 3 quantile cutpoints `[q25, q50, q75]` over positive values.
pub fn quantile_thresholds(values: &[u64]) -> [u64; 3] {
    let mut pos: Vec<u64> = values.iter().copied().filter(|&v| v > 0).collect();
    if pos.is_empty() {
        return [1, 2, 3];
    }
    pos.sort_unstable();
    let n = pos.len();
    let i25 = ((n as f64) * 0.25) as usize;
    let i50 = ((n as f64) * 0.50) as usize;
    let i75 = ((n as f64) * 0.75) as usize;
    [
        pos[i25.min(n - 1)],
        pos[i50.min(n - 1)],
        pos[i75.min(n - 1)],
    ]
}

/// Map a numeric value to heat level `0..=4`.
pub fn heat_level(val: u64, cuts: &[u64; 3]) -> usize {
    if val == 0 {
        return 0;
    }
    if val <= cuts[0] {
        return 1;
    }
    if val <= cuts[1] {
        return 2;
    }
    if val <= cuts[2] {
        return 3;
    }
    4
}

/// Load cached quota snapshot written by `agy-statusline` if present.
pub fn load_quota_snapshot(data_dir: &Path) -> Option<Map<String, Value>> {
    let snap_path = data_dir.join("cache").join("quota_snapshot.json");
    let bytes = fs::read(snap_path).ok()?;
    let parsed: Value = serde_json::from_slice(&bytes).ok()?;
    parsed.as_object().cloned()
}
