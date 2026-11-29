//! Terminal report renderer: compact numbers, quota snapshot section, GitHub-like
//! activity heatmap, optional per-model weekly grid, and model breakdown bars.

use serde_json::{Map, Value};

use crate::ansi::{
    BOLD, C_AMBER, C_GREEN, C_MUTED, C_RED, C_TEXT, C_TITLE, HEAT_LEVELS, MODEL_COLORS, RESET,
    pad_text, render_bar, render_colored_cells, resolve_effective_width, truncate_ansi_line,
    truncate_text, visible_len, wrap_plain_line, wrap_segments,
};
use crate::time_util::{CivilDate, parse_iso8601_epoch_secs, today_local, unix_now_secs};
use crate::usage::{
    UsageStats, compute_streaks, heat_level, metric_label, metric_value_for_day,
    metric_value_for_model, quantile_thresholds,
};

pub const MAX_RENDER_WEEKS: usize = 520;

/// Format large counts compactly (e.g., `1.2K`, `34.5M`, `1.1B`), matching Python `format_num`.
pub fn format_num(n: u64) -> String {
    let val = n as f64;
    for &(unit, div) in &[("B", 1_000_000_000.0), ("M", 1_000_000.0), ("K", 1_000.0)] {
        if val >= div {
            let s = format!("{:.1}", val / div);
            let trimmed = s.strip_suffix(".0").unwrap_or(&s);
            return format!("{trimmed}{unit}");
        }
    }
    n.to_string()
}

fn round_ties_to_even_usize(val: f64) -> usize {
    if !val.is_finite() || val <= 0.0 {
        return 0;
    }
    val.round_ties_even() as usize
}

fn extract_pct(bucket: &Map<String, Value>) -> Option<u32> {
    if bucket.get("disabled") == Some(&Value::Bool(true)) {
        return None;
    }
    if let Some(frac) = bucket.get("remaining_fraction").and_then(Value::as_f64)
        && frac.is_finite()
    {
        let clamped = frac.clamp(0.0, 1.0) * 100.0;
        return Some(clamped.round_ties_even() as u32);
    }
    if let Some(pct) = bucket.get("remaining_percentage").and_then(Value::as_f64)
        && pct.is_finite()
    {
        let clamped = pct.clamp(0.0, 100.0);
        return Some(clamped.round_ties_even() as u32);
    }
    None
}

fn extract_amount(bucket: &Map<String, Value>) -> Option<f64> {
    if bucket.get("disabled") == Some(&Value::Bool(true)) {
        return None;
    }
    let amt = bucket.get("remaining_amount").and_then(Value::as_f64)?;
    if amt.is_finite() { Some(amt) } else { None }
}

fn format_countdown(val: Option<&Value>) -> String {
    let Some(secs) = val.and_then(Value::as_f64) else {
        return String::new();
    };
    if !secs.is_finite() || secs <= 0.0 {
        return String::new();
    }
    let mins = (secs / 60.0).floor() as u64;
    let days = mins / 1440;
    let rem_m = mins % 1440;
    let hours = rem_m / 60;
    let mins_only = rem_m % 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins_only}m")
    } else {
        format!("{mins_only}m")
    }
}

fn format_amount(amt: f64) -> String {
    if amt.fract() == 0.0 && amt.abs() < (i64::MAX as f64) {
        format!("{}", amt as i64)
    } else {
        let s = format!("{amt:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Render compact 5h/Weekly quota bars (or `remaining_amount` rows) if `quota_snapshot.json` is available.
pub fn render_quota_section(
    snapshot: Option<&Map<String, Value>>,
    effective_w: Option<usize>,
) -> Vec<String> {
    let Some(snap) = snapshot else {
        return Vec::new();
    };
    let Some(quota) = snap.get("quota") else {
        return Vec::new();
    };

    let mut buckets: Vec<(String, &Map<String, Value>)> = Vec::new();
    match quota {
        Value::Object(qobj) => {
            if extract_pct(qobj).is_some() || extract_amount(qobj).is_some() {
                buckets.push(("quota".to_string(), qobj));
            } else {
                for (k, v) in qobj {
                    if let Some(vo) = v.as_object()
                        && (extract_pct(vo).is_some() || extract_amount(vo).is_some())
                    {
                        buckets.push((k.clone(), vo));
                    }
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(io) = item.as_object()
                    && (extract_pct(io).is_some() || extract_amount(io).is_some())
                {
                    let name = ["name", "id", "bucket"]
                        .into_iter()
                        .find_map(|k| io.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()))
                        .unwrap_or("");
                    buckets.push((name.to_string(), io));
                }
            }
        }
        _ => {}
    }

    if buckets.is_empty() {
        return Vec::new();
    }

    let updated = snap.get("updated_at").and_then(Value::as_str).unwrap_or("");
    let age_str = if !updated.is_empty() {
        if let Some(ts) = parse_iso8601_epoch_secs(updated) {
            let diff = unix_now_secs().saturating_sub(ts).max(0);
            let mins = diff / 60;
            if mins < 60 {
                format!(" · {mins}m ago")
            } else {
                format!(" · {}h ago", mins / 60)
            }
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let header_title = format!("  {BOLD}{C_TEXT}Quota Snapshot{RESET}");
    let header_age = if age_str.is_empty() {
        String::new()
    } else {
        format!("{C_MUTED}{age_str}{RESET}")
    };
    let mut lines: Vec<String> = Vec::new();
    match effective_w {
        None => lines.push(format!("{header_title}{header_age}")),
        Some(ew) if visible_len(&header_title) + visible_len(&header_age) <= ew => {
            lines.push(format!("{header_title}{header_age}"));
        }
        Some(ew) => {
            lines.push(truncate_ansi_line(&header_title, ew));
            let age_clean = age_str.trim_start_matches([' ', '·']);
            if !age_clean.is_empty() {
                lines.push(truncate_ansi_line(
                    &format!("  {C_MUTED}{age_clean}{RESET}"),
                    ew,
                ));
            }
        }
    }

    buckets.sort_by_key(|a| a.0.to_lowercase());
    let mut prepared_pct: Vec<(String, u32, String)> = Vec::new();
    let mut prepared_amt: Vec<(String, f64, String)> = Vec::new();
    for (name, b) in buckets {
        let cd = format_countdown(b.get("reset_in_seconds"));
        if let Some(pct) = extract_pct(b) {
            prepared_pct.push((name, pct, cd));
        } else if let Some(amt) = extract_amount(b) {
            prepared_amt.push((name, amt, cd));
        }
    }

    let max_cd_len = prepared_pct
        .iter()
        .map(|(_, _, cd)| if cd.is_empty() { 0 } else { cd.len() + 3 })
        .max()
        .unwrap_or(0);

    let (one_line, name_w, bar_w) = match effective_w {
        None => (true, 22usize, 18usize),
        Some(ew) if ew >= 32 + max_cd_len => {
            let avail = ew.saturating_sub(10 + max_cd_len);
            let nw = avail.saturating_sub(18).clamp(14, 22);
            let bw = avail.saturating_sub(nw).clamp(8, 18);
            (true, nw, bw)
        }
        Some(ew) => (false, ew.saturating_sub(2).max(8), 18usize),
    };

    for (name, pct, cd) in prepared_pct {
        let color = if pct >= 50 {
            C_GREEN
        } else if pct >= 20 {
            C_AMBER
        } else {
            C_RED
        };
        let cd_txt = if cd.is_empty() {
            String::new()
        } else {
            format!(" {C_MUTED}({cd}){RESET}")
        };
        let cd_len = if cd.is_empty() { 0 } else { cd.len() + 3 };

        if one_line {
            let filled = round_ties_to_even_usize((pct as f64 / 100.0) * (bar_w as f64));
            let bar = render_bar(filled, bar_w, color);
            lines.push(format!(
                "  {C_TEXT}{}{RESET} [{bar}] {color}{pct:>3}%{RESET}{cd_txt}",
                pad_text(&name, name_w)
            ));
        } else {
            let ew = effective_w.unwrap_or(80);
            lines.push(format!("  {C_TEXT}{}{RESET}", truncate_text(&name, name_w)));
            let row_bar_w_signed = (ew as isize) - 9 - (cd_len as isize);
            if row_bar_w_signed >= 6 {
                let row_bar_w = (row_bar_w_signed as usize).min(18);
                let filled = round_ties_to_even_usize((pct as f64 / 100.0) * (row_bar_w as f64));
                let bar = render_bar(filled, row_bar_w, color);
                lines.push(format!("  [{bar}] {color}{pct:>3}%{RESET}{cd_txt}"));
            } else {
                let fallback_bar_w = ew.saturating_sub(9).clamp(4, 18);
                let filled =
                    round_ties_to_even_usize((pct as f64 / 100.0) * (fallback_bar_w as f64));
                let bar = render_bar(filled, fallback_bar_w, color);
                lines.push(format!("  [{bar}] {color}{pct:>3}%{RESET}"));
                if !cd.is_empty() {
                    lines.push(truncate_ansi_line(&format!("  {C_MUTED}({cd}){RESET}"), ew));
                }
            }
        }
    }

    for (name, amt, cd) in prepared_amt {
        let color = if amt > 0.0 { C_GREEN } else { C_RED };
        let amt_txt = format_amount(amt);
        let cd_txt = if cd.is_empty() {
            String::new()
        } else {
            format!(" {C_MUTED}({cd}){RESET}")
        };
        let row = format!(
            "  {C_TEXT}{}{RESET} {color}{amt_txt}{RESET}{cd_txt}",
            pad_text(&name, name_w)
        );
        lines.push(match effective_w {
            Some(ew) => truncate_ansi_line(&row, ew),
            None => row,
        });
    }

    lines
}

pub struct RenderOptions<'a> {
    pub metric: &'a str,
    pub weeks: usize,
    pub by_model: bool,
    pub exact_models: bool,
    pub exclude_subagents: bool,
    pub quota_snapshot: Option<&'a Map<String, Value>>,
    pub interactive_hint: bool,
    pub width: Option<usize>,
    pub today_override: Option<CivilDate>,
}

/// Render the full terminal stats report (parity-matched to Python `render_report`).
pub fn render_report(stats: &UsageStats, opts: &RenderOptions<'_>) -> String {
    let effective_w = resolve_effective_width(opts.width);
    let daily = &stats.daily;
    let models = &stats.models;
    let today = opts.today_override.unwrap_or_else(today_local);
    let metric = opts.metric;

    let mut tot_in: u64 = 0;
    let mut tot_cache: u64 = 0;
    let mut tot_out: u64 = 0;
    let mut tot_msgs: u64 = 0;
    let mut tot_steps: u64 = 0;
    let mut tot_tools: u64 = 0;
    let mut active_days: u64 = 0;
    for r in daily.values() {
        tot_in = tot_in.saturating_add(r.in_tok);
        tot_cache = tot_cache.saturating_add(r.cache);
        tot_out = tot_out.saturating_add(r.out_tok);
        tot_msgs = tot_msgs.saturating_add(r.messages);
        tot_steps = tot_steps.saturating_add(r.steps);
        tot_tools = tot_tools.saturating_add(r.tools);
        if r.in_tok > 0 || r.out_tok > 0 || r.steps > 0 {
            active_days += 1;
        }
    }
    let (cur_streak, max_streak, busiest_day, busiest_tok) = compute_streaks(daily, today);

    let mut lines: Vec<String> = Vec::new();
    let mut mode_tags: Vec<&str> = Vec::new();
    if opts.exact_models {
        mode_tags.push("Exact Models");
    }
    if opts.exclude_subagents {
        mode_tags.push("No Subagents");
    }
    let tag_suffix = if mode_tags.is_empty() {
        String::new()
    } else {
        format!(" · {}", mode_tags.join(" · "))
    };

    let title_plain = "ANTIGRAVITY USAGE & ACTIVITY";
    let meta_plain = format!("({}{tag_suffix})", metric_label(metric));
    if visible_len(title_plain) + 1 + visible_len(&meta_plain) <= effective_w {
        lines.push(format!(
            "{BOLD}{C_TITLE}{title_plain}{RESET} {C_MUTED}{meta_plain}{RESET}"
        ));
    } else {
        lines.push(format!(
            "{BOLD}{C_TITLE}{}{RESET}",
            truncate_text(title_plain, effective_w)
        ));
        lines.extend(wrap_plain_line(&meta_plain, effective_w, "", C_MUTED));
    }
    lines.push(String::new());

    let tok_main = format!(
        "{C_TEXT}Tokens:{RESET} {BOLD}{C_GREEN}{}{RESET}",
        format_num(tot_in.saturating_add(tot_out))
    );
    let tok_detail_plain = format!(
        "(In {} · Out {} · Cache {})",
        format_num(tot_in),
        format_num(tot_out),
        format_num(tot_cache)
    );
    let tok_detail = format!("{C_MUTED}{tok_detail_plain}{RESET}");
    let sess_seg = format!("{C_TEXT}Sessions:{RESET} {BOLD}{}{RESET}", stats.sessions);
    let active_seg = format!("{C_TEXT}Active:{RESET} {BOLD}{active_days}d{RESET}");
    let tok_combined = format!("{tok_main} {tok_detail}");
    if visible_len(&tok_combined) + 2 <= effective_w {
        lines.extend(wrap_segments(
            &[tok_combined, sess_seg, active_seg],
            effective_w,
            "  ",
            "   ",
        ));
    } else {
        lines.extend(wrap_segments(&[tok_main], effective_w, "  ", "   "));
        lines.extend(wrap_plain_line(
            &tok_detail_plain,
            effective_w,
            "  ",
            C_MUTED,
        ));
        lines.extend(wrap_segments(
            &[sess_seg, active_seg],
            effective_w,
            "  ",
            "   ",
        ));
    }

    let streak_seg = format!(
        "{C_TEXT}Streak:{RESET} {BOLD}{cur_streak}d{RESET} {C_MUTED}(Max {max_streak}d){RESET}"
    );
    let busiest_main = format!("{C_TEXT}Busiest:{RESET} {BOLD}{busiest_day}{RESET}");
    let busiest_detail_plain = format!("({} in/out)", format_num(busiest_tok));
    let busiest_combined = format!("{busiest_main} {C_MUTED}{busiest_detail_plain}{RESET}");
    let msgs_seg = format!("{C_TEXT}Msgs/Tools:{RESET} {tot_msgs}/{tot_tools}");
    let streak_segs = if visible_len(&busiest_combined) + 2 <= effective_w {
        vec![streak_seg, busiest_combined, msgs_seg]
    } else {
        vec![
            streak_seg,
            busiest_main,
            format!("{C_MUTED}{busiest_detail_plain}{RESET}"),
            msgs_seg,
        ]
    };
    lines.extend(wrap_segments(&streak_segs, effective_w, "  ", "   "));
    lines.push(String::new());

    // Fit week count to effective width: "  Mon  " (7) + vis_weeks*2 - 1 <= effective_w
    let max_fit_weeks = (effective_w.saturating_sub(6) / 2).clamp(4, MAX_RENDER_WEEKS);
    let vis_weeks = opts.weeks.min(max_fit_weeks).clamp(1, MAX_RENDER_WEEKS);
    let start_of_this_week = today.add_days(-(today.weekday_mon0() as i64));
    let grid_start =
        start_of_this_week.add_days(-((vis_weeks as i64).saturating_sub(1).saturating_mul(7)));

    let mut grid_vals: Vec<u64> = Vec::with_capacity(vis_weeks * 7);
    for w in 0..vis_weeks {
        for dow in 0..7usize {
            let d = grid_start.add_days((w * 7 + dow) as i64);
            if d <= today {
                let val = daily
                    .get(&d.to_iso())
                    .map_or(0, |rec| metric_value_for_day(rec, metric));
                grid_vals.push(val);
            }
        }
    }
    let cuts = quantile_thresholds(&grid_vals);

    let legend = format!(
        "{C_MUTED}Less {}▪ {}■ {}■ {}■ {}■ {C_MUTED}More{RESET}",
        HEAT_LEVELS[0], HEAT_LEVELS[1], HEAT_LEVELS[2], HEAT_LEVELS[3], HEAT_LEVELS[4]
    );
    let heatmap_title = format!("  {BOLD}{C_TEXT}Activity Heatmap{RESET}");
    let heatmap_range = format!("{C_MUTED}(Last {vis_weeks}w){RESET}");
    let heatmap_header = format!("{heatmap_title} {heatmap_range}");
    if visible_len(&heatmap_header) + 3 + visible_len(&legend) <= effective_w {
        lines.push(format!("{heatmap_header}   {legend}"));
    } else {
        if visible_len(&heatmap_header) <= effective_w {
            lines.push(heatmap_header);
        } else {
            lines.push(truncate_ansi_line(&heatmap_title, effective_w));
            lines.push(truncate_ansi_line(
                &format!("  {heatmap_range}"),
                effective_w,
            ));
        }
        if 2 + visible_len(&legend) <= effective_w {
            lines.push(format!("  {legend}"));
        } else if visible_len(&legend) <= effective_w {
            lines.push(legend);
        } else {
            let compact_legend = format!(
                "{}▪ {}■ {}■ {}■ {}■{RESET}",
                HEAT_LEVELS[0], HEAT_LEVELS[1], HEAT_LEVELS[2], HEAT_LEVELS[3], HEAT_LEVELS[4]
            );
            if 2 + visible_len(&compact_legend) <= effective_w {
                lines.push(format!("  {compact_legend}"));
            } else {
                lines.push(compact_legend);
            }
        }
    }

    const ROW_LABELS: [&str; 7] = ["Mon", "   ", "Wed", "   ", "Fri", "   ", "Sun"];
    for (dow, &lbl) in ROW_LABELS.iter().enumerate() {
        let mut cell_specs: Vec<(Option<&str>, &str)> = Vec::with_capacity(vis_weeks);
        for w in 0..vis_weeks {
            let d = grid_start.add_days((w * 7 + dow) as i64);
            if d > today {
                cell_specs.push((None, " "));
                continue;
            }
            let val = daily
                .get(&d.to_iso())
                .map_or(0, |rec| metric_value_for_day(rec, metric));
            let lvl = heat_level(val, &cuts);
            let ch = if lvl == 0 { "▪" } else { "■" };
            cell_specs.push((Some(HEAT_LEVELS[lvl]), ch));
        }
        let cells_str = render_colored_cells(&cell_specs);
        if !cells_str.is_empty() {
            let prefix = if !lbl.trim().is_empty() {
                format!("  {C_MUTED}{lbl}{RESET}  ")
            } else {
                "       ".to_string()
            };
            lines.push(format!("{prefix}{cells_str}"));
        } else if !lbl.trim().is_empty() {
            lines.push(format!("  {C_MUTED}{lbl}{RESET}"));
        } else {
            lines.push(String::new());
        }
    }

    // Month labels along bottom
    let max_month_cols = (vis_weeks * 2)
        .saturating_sub(1)
        .min(effective_w.saturating_sub(7));
    let mut month_row = vec![' '; max_month_cols];
    let mut last_month: i32 = -1;
    let mut last_written_w: isize = -1;
    let mut next_free: usize = 0;
    for w in 0..vis_weeks {
        let d = grid_start.add_days((w * 7) as i64);
        let m_num = d.month() as i32;
        if m_num != last_month {
            let m_lbl = d.month_abbr();
            let col = w * 2;
            if col + m_lbl.len() <= max_month_cols {
                if col < next_free && last_written_w == 0 {
                    for slot in month_row.iter_mut().take(3.min(max_month_cols)) {
                        *slot = ' ';
                    }
                }
                if col >= next_free || last_written_w == 0 {
                    for (idx, ch) in m_lbl.chars().enumerate() {
                        month_row[col + idx] = ch;
                    }
                    next_free = col + m_lbl.len() + 1;
                    last_written_w = w as isize;
                }
            }
            last_month = m_num;
        }
    }
    let month_str: String = month_row.into_iter().collect();
    let month_trimmed = month_str.trim_end();
    if !month_trimmed.is_empty() {
        lines.push(format!("       {C_MUTED}{month_trimmed}{RESET}"));
    }
    lines.push(String::new());

    // Sort models by selected metric descending, deterministic name tie-break
    let mut sorted_models: Vec<(&String, &[u64; 5])> = models.iter().collect();
    sorted_models.sort_by(|a, b| {
        metric_value_for_model(b.1, metric)
            .cmp(&metric_value_for_model(a.1, metric))
            .then_with(|| a.0.cmp(b.0))
    });

    if opts.by_model && !sorted_models.is_empty() {
        let (grid_name_w, two_line_grid, max_compact) = if effective_w >= 58 {
            let gnw = 21usize;
            (gnw, false, (effective_w.saturating_sub(2 + gnw) / 2).max(4))
        } else if effective_w >= 30 {
            let gnw = ((effective_w as f64 * 0.40) as usize).clamp(10, 21);
            (gnw, false, (effective_w.saturating_sub(2 + gnw) / 2).max(4))
        } else {
            let gnw = effective_w.saturating_sub(2).max(8);
            (gnw, true, (effective_w.saturating_sub(1) / 2).max(4))
        };
        let compact_weeks = vis_weeks.min(max_compact).clamp(1, MAX_RENDER_WEEKS);
        let compact_start = start_of_this_week
            .add_days(-((compact_weeks as i64).saturating_sub(1).saturating_mul(7)));
        let mwd_title = format!("  {BOLD}{C_TEXT}Model Weekly Distribution{RESET}");
        let mwd_range = format!("{C_MUTED}(Last {compact_weeks}w){RESET}");
        if visible_len(&mwd_title) + 1 + visible_len(&mwd_range) <= effective_w {
            lines.push(format!("{mwd_title} {mwd_range}"));
        } else {
            lines.push(truncate_ansi_line(&mwd_title, effective_w));
            lines.push(truncate_ansi_line(&format!("  {mwd_range}"), effective_w));
        }

        for (idx, &(m_name, _)) in sorted_models.iter().take(8).enumerate() {
            let m_color = MODEL_COLORS[idx % MODEL_COLORS.len()];
            let mut weekly_vals: Vec<u64> = Vec::with_capacity(compact_weeks);
            for w in 0..compact_weeks {
                let mut w_sum: u64 = 0;
                for dow in 0..7usize {
                    let d = compact_start.add_days((w * 7 + dow) as i64);
                    if let Some(rec) = daily.get(&d.to_iso())
                        && let Some(m_vals) = rec.models.get(m_name)
                    {
                        w_sum = w_sum.saturating_add(metric_value_for_model(m_vals, metric));
                    }
                }
                weekly_vals.push(w_sum);
            }
            let m_cuts = quantile_thresholds(&weekly_vals);
            let mut m_cells: Vec<(Option<&str>, &str)> = Vec::with_capacity(compact_weeks);
            for &v in &weekly_vals {
                let lvl = heat_level(v, &m_cuts);
                if lvl == 0 {
                    m_cells.push((Some(HEAT_LEVELS[0]), "▪"));
                } else if lvl <= 2 {
                    m_cells.push((Some(C_MUTED), "▫"));
                } else {
                    m_cells.push((Some(m_color), "■"));
                }
            }
            let cells_str = render_colored_cells(&m_cells);
            if two_line_grid {
                lines.push(format!(
                    "  {m_color}{}{RESET}",
                    truncate_text(m_name, grid_name_w)
                ));
                lines.push(format!("  {cells_str}"));
            } else {
                lines.push(format!(
                    "  {m_color}{}{RESET} {cells_str}",
                    pad_text(m_name, grid_name_w)
                ));
            }
        }
        lines.push(String::new());
    }

    // Model breakdown bars
    let mb_title = format!("  {BOLD}{C_TEXT}Model Breakdown{RESET}");
    let mb_sub = format!("{C_MUTED}({tot_steps} steps total){RESET}");
    if visible_len(&mb_title) + 1 + visible_len(&mb_sub) <= effective_w {
        lines.push(format!("{mb_title} {mb_sub}"));
    } else {
        lines.push(truncate_ansi_line(&mb_title, effective_w));
        lines.push(truncate_ansi_line(&format!("  {mb_sub}"), effective_w));
    }

    if sorted_models.is_empty() {
        lines.extend(wrap_plain_line(
            "No model usage records found.",
            effective_w,
            "  ",
            C_MUTED,
        ));
    } else {
        let top_models: Vec<(&String, &[u64; 5])> =
            sorted_models.iter().take(10).copied().collect();
        let total_metric_sum: u64 = sorted_models
            .iter()
            .map(|(_, v)| metric_value_for_model(v, metric))
            .fold(0u64, u64::saturating_add);
        let total_metric = total_metric_sum.max(1);

        let io_w = top_models
            .iter()
            .map(|(_, v)| format_num(v[1].saturating_add(v[3])).len())
            .max()
            .unwrap_or(0)
            .max(6);
        let cache_w = top_models
            .iter()
            .map(|(_, v)| format_num(v[2]).len())
            .max()
            .unwrap_or(0)
            .max(6);
        let steps_w = top_models
            .iter()
            .map(|(_, v)| v[0].to_string().len())
            .max()
            .unwrap_or(0)
            .max(4);
        let single_fixed = 58 + io_w + cache_w + steps_w;
        let single_line_mode = effective_w >= single_fixed + 8;

        let (mb_name_w, bar_w) = if single_line_mode {
            (21usize, (effective_w - single_fixed).min(26))
        } else if effective_w >= 26 {
            let mut nw = ((effective_w as f64 * 0.40) as usize).clamp(10, 21);
            let bw = effective_w.saturating_sub(10 + nw).clamp(6, 26);
            if 10 + nw + bw > effective_w {
                nw = effective_w.saturating_sub(10 + bw).max(8);
            }
            (nw, bw)
        } else {
            (
                effective_w.saturating_sub(2).max(8),
                effective_w.saturating_sub(9).max(4),
            )
        };

        for (idx, &(m_name, vals)) in top_models.iter().enumerate() {
            let [s, i, c, o, _t] = *vals;
            let m_val = metric_value_for_model(vals, metric);
            let pct = (m_val as f64 / total_metric as f64) * 100.0;
            let mut filled = round_ties_to_even_usize((pct / 100.0) * (bar_w as f64));
            if pct > 0.0 && filled == 0 {
                filled = 1;
            }
            let m_color = MODEL_COLORS[idx % MODEL_COLORS.len()];
            let bar = render_bar(filled, bar_w, m_color);

            if single_line_mode {
                let io_str = format_num(i.saturating_add(o));
                let cache_str = format_num(c);
                let steps_str = s.to_string();
                lines.push(format!(
                    "  {m_color}{}{RESET} {bar} {C_TEXT}{pct:5.1}%{RESET}  \
                     {C_TEXT}{io_str:>io_w$}{RESET} {C_MUTED}in/out{RESET} \
                     {C_MUTED}({cache_str:>cache_w$} cache · {steps_str:>steps_w$} steps){RESET}",
                    pad_text(m_name, 21)
                ));
            } else if effective_w >= 26 {
                lines.push(format!(
                    "  {m_color}{}{RESET} {bar} {C_TEXT}{pct:5.1}%{RESET}",
                    pad_text(m_name, mb_name_w)
                ));
                let detail_segs = vec![
                    format!(
                        "{C_TEXT}{}{RESET} {C_MUTED}in/out{RESET}",
                        format_num(i.saturating_add(o))
                    ),
                    format!("{C_MUTED}{} cache{RESET}", format_num(c)),
                    format!("{C_MUTED}{s} steps{RESET}"),
                ];
                lines.extend(wrap_segments(
                    &detail_segs,
                    effective_w,
                    "    ",
                    &format!(" {C_MUTED}·{RESET} "),
                ));
            } else {
                lines.push(format!(
                    "  {m_color}{}{RESET}",
                    truncate_text(m_name, mb_name_w)
                ));
                lines.push(format!("  {bar} {C_TEXT}{pct:5.1}%{RESET}"));
                let detail_segs = vec![
                    format!(
                        "{C_TEXT}{}{RESET} {C_MUTED}in/out{RESET}",
                        format_num(i.saturating_add(o))
                    ),
                    format!("{C_MUTED}{} cache{RESET}", format_num(c)),
                    format!("{C_MUTED}{s} steps{RESET}"),
                ];
                lines.extend(wrap_segments(
                    &detail_segs,
                    effective_w,
                    "  ",
                    &format!(" {C_MUTED}·{RESET} "),
                ));
            }
        }
    }

    let quota_lines = render_quota_section(opts.quota_snapshot, Some(effective_w));
    if !quota_lines.is_empty() {
        lines.push(String::new());
        lines.extend(quota_lines);
    }

    if opts.interactive_hint {
        lines.push(String::new());
        let hint_items: Vec<String> = [
            "[m] metric",
            "[b] by-model grid",
            "[e] exact models",
            "[s] toggle subagents",
            "[r] refresh",
            "[q] quit",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        for hint_line in wrap_segments(&hint_items, effective_w, "  ", "  ") {
            let body = hint_line.strip_prefix("  ").unwrap_or(&hint_line);
            lines.push(format!("  {C_MUTED}{body}{RESET}"));
        }
    }

    lines.join("\n")
}
