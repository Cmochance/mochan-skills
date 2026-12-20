use crate::model::{
    AgSnapshot, CodexSnapshot, CollectConfig, DisplayMode, E2bSnapshot, ICON_AGY, ICON_CODEX,
    ICON_E2B, ICON_KIRO, ICON_OPENCODE, KiroAccountingMode, KiroSnapshot, PoolWindow,
    StatusBarItemPayload, StatusTone, format_reset_countdown, format_utc_mm_dd,
    format_utc_yyyy_mm_dd,
};

const MAX_TEXT_CHARS: usize = 64;
const MAX_TOOLTIP_CHARS: usize = 256;

pub(crate) fn is_unsafe_display_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
        )
}

pub fn sanitize_text(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars * 4));
    let mut count = 0usize;
    let mut prev_space = false;

    for ch in s.chars() {
        if count >= max_chars {
            break;
        }
        if matches!(ch, '\r' | '\n' | '\t') {
            if !prev_space && count > 0 {
                out.push(' ');
                count += 1;
                prev_space = true;
            }
            continue;
        }
        if is_unsafe_display_char(ch) {
            continue;
        }
        out.push(ch);
        count += 1;
        prev_space = ch == ' ';
    }

    out.trim().to_string()
}

fn display_pct(win: PoolWindow, mode: DisplayMode) -> i64 {
    let used = win.used_pct.clamp(0.0, 100.0);
    match mode {
        DisplayMode::Remaining => (100.0 - used).round().clamp(0.0, 100.0) as i64,
        DisplayMode::Used => used.round().clamp(0.0, 100.0) as i64,
    }
}

fn remaining_pct(win: PoolWindow) -> f64 {
    (100.0 - win.used_pct.clamp(0.0, 100.0)).clamp(0.0, 100.0)
}

fn tone_for_remaining_pct(rem_pct: f64, cfg: &CollectConfig) -> StatusTone {
    let rounded = rem_pct.round();
    if rounded <= f64::from(cfg.danger_remaining_pct) {
        StatusTone::Danger
    } else if rounded <= f64::from(cfg.warn_remaining_pct) {
        StatusTone::Warning
    } else {
        StatusTone::Neutral
    }
}

fn prefix(mode: DisplayMode) -> &'static str {
    if mode == DisplayMode::Used {
        "Used | "
    } else {
        ""
    }
}
fn window_tooltip(win: Option<PoolWindow>, mode: DisplayMode, now_ms: i64) -> String {
    let Some(w) = win else { return "--".into() };
    let reset = w
        .resets_at_ms
        .and_then(|time| format_reset_countdown(time, now_ms))
        .map(|s| format!(" ({s})"))
        .unwrap_or_default();
    format!("{}%{reset}", display_pct(w, mode))
}

fn fmt_opt_pct(win: Option<PoolWindow>, mode: DisplayMode) -> String {
    match win {
        Some(w) => display_pct(w, mode).to_string(),
        None => "--".to_string(),
    }
}

fn format_num(val: f64) -> String {
    let clamped = if val.is_finite() { val.max(0.0) } else { 0.0 };
    if (clamped - clamped.round()).abs() < 0.05 {
        format!("{}", clamped.round() as i64)
    } else {
        let s = format!("{clamped:.1}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub fn format_antigravity_item(
    snap: Option<&AgSnapshot>,
    enabled: bool,
    cfg: &CollectConfig,
    now_ms: i64,
) -> StatusBarItemPayload {
    let Some(s) = snap.filter(|s| s.has_any_pool()) else {
        let diag_suffix = snap
            .and_then(|s| s.diag)
            .map(|d| format!(" ({})", d.as_code()))
            .unwrap_or_default();
        return StatusBarItemPayload {
            text: sanitize_text(&format!("{ICON_AGY} --/-- · --/--"), MAX_TEXT_CHARS),
            tooltip: sanitize_text(&format!("Unavailable{diag_suffix}"), MAX_TOOLTIP_CHARS),
            tone: StatusTone::Neutral,
            visible: enabled,
        };
    };

    let g5 = fmt_opt_pct(s.gemini_5h, cfg.display_mode);
    let g7 = fmt_opt_pct(s.gemini_7d, cfg.display_mode);
    let p5 = fmt_opt_pct(s.third_party_5h, cfg.display_mode);
    let p7 = fmt_opt_pct(s.third_party_7d, cfg.display_mode);
    let stale_mark = if s.stale { "*" } else { "" };

    let min_rem = [s.gemini_5h, s.gemini_7d, s.third_party_5h, s.third_party_7d]
        .into_iter()
        .flatten()
        .map(remaining_pct)
        .fold(100.0_f64, f64::min);
    let tone = tone_for_remaining_pct(min_rem, cfg);

    let tip = |w| window_tooltip(w, cfg.display_mode, now_ms);
    let mut tooltip_parts = vec![
        format!(
            "{}Gemini 5h: {} · 7d: {}",
            prefix(cfg.display_mode),
            tip(s.gemini_5h),
            tip(s.gemini_7d)
        ),
        format!(
            "Claude/3P 5h: {} · 7d: {}",
            tip(s.third_party_5h),
            tip(s.third_party_7d)
        ),
    ];
    if s.stale {
        tooltip_parts.push("[cached]".to_string());
    }
    if let Some(d) = s.diag {
        tooltip_parts.push(format!("diag: {}", d.as_code()));
    }

    StatusBarItemPayload {
        text: sanitize_text(
            &format!("{ICON_AGY} {g5}/{g7} · {p5}/{p7}{stale_mark}"),
            MAX_TEXT_CHARS,
        ),
        tooltip: sanitize_text(&tooltip_parts.join(" | "), MAX_TOOLTIP_CHARS),
        tone,
        visible: enabled,
    }
}

pub fn format_codex_item(
    snap: Option<&CodexSnapshot>,
    enabled: bool,
    cfg: &CollectConfig,
    now_ms: i64,
) -> StatusBarItemPayload {
    let Some(s) = snap.filter(|s| s.has_any_window()) else {
        let diag_suffix = snap
            .and_then(|s| s.diag)
            .map(|d| format!(" ({})", d.as_code()))
            .unwrap_or_default();
        return StatusBarItemPayload {
            text: sanitize_text(&format!("{ICON_CODEX} --/--"), MAX_TEXT_CHARS),
            tooltip: sanitize_text(&format!("Unavailable{diag_suffix}"), MAX_TOOLTIP_CHARS),
            tone: StatusTone::Neutral,
            visible: enabled,
        };
    };

    let s5 = fmt_opt_pct(s.session_5h, cfg.display_mode);
    let s7 = fmt_opt_pct(s.weekly_7d, cfg.display_mode);
    let stale_mark = if s.stale { "*" } else { "" };

    let min_rem = [s.session_5h, s.weekly_7d]
        .into_iter()
        .flatten()
        .map(remaining_pct)
        .fold(100.0_f64, f64::min);
    let tone = tone_for_remaining_pct(min_rem, cfg);

    let mut tooltip_parts = vec![format!(
        "{}5h: {} · 7d: {}",
        prefix(cfg.display_mode),
        window_tooltip(s.session_5h, cfg.display_mode, now_ms),
        window_tooltip(s.weekly_7d, cfg.display_mode, now_ms)
    )];
    if s.stale {
        tooltip_parts.push("[cached]".to_string());
    }
    if let Some(d) = s.diag {
        tooltip_parts.push(format!("diag: {}", d.as_code()));
    }

    StatusBarItemPayload {
        text: sanitize_text(
            &format!("{ICON_CODEX} {s5}/{s7}{stale_mark}"),
            MAX_TEXT_CHARS,
        ),
        tooltip: sanitize_text(&tooltip_parts.join(" | "), MAX_TOOLTIP_CHARS),
        tone,
        visible: enabled,
    }
}

pub fn format_kiro_item(
    snap: Option<&KiroSnapshot>,
    enabled: bool,
    cfg: &CollectConfig,
    now_ms: i64,
) -> StatusBarItemPayload {
    let Some(s) = snap else {
        return StatusBarItemPayload {
            text: sanitize_text(&format!("{ICON_KIRO} --"), MAX_TEXT_CHARS),
            tooltip: sanitize_text("Unavailable", MAX_TOOLTIP_CHARS),
            tone: StatusTone::Neutral,
            visible: enabled,
        };
    };

    let stale_mark = if s.stale { "*" } else { "" };
    let plan_used_c = s.plan_used.min(s.plan_limit).max(0.0);
    let plan_rem = (s.plan_limit - plan_used_c).max(0.0);
    let trial_used_c = s.trial_used.min(s.trial_limit).max(0.0);
    let trial_rem = (s.trial_limit - trial_used_c).max(0.0);
    let bonus_used_c = s.bonus_used.min(s.bonus_limit).max(0.0);
    let bonus_rem = (s.bonus_limit - bonus_used_c).max(0.0);
    let addon_used_c = s.addon_used.min(s.addon_limit).max(0.0);
    let addon_rem = (s.addon_limit - addon_used_c).max(0.0);

    let (text, tone, mut detail_parts) = match s.mode {
        KiroAccountingMode::PlanPrimary => {
            let rem_pct = (plan_rem / s.plan_limit * 100.0).clamp(0.0, 100.0);
            let shown_pct = match cfg.display_mode {
                DisplayMode::Remaining => rem_pct.round() as i64,
                DisplayMode::Used => (plan_used_c / s.plan_limit * 100.0)
                    .round()
                    .clamp(0.0, 100.0) as i64,
            };
            let shown_val = match cfg.display_mode {
                DisplayMode::Remaining => plan_rem,
                DisplayMode::Used => plan_used_c,
            };
            let extra_rem = trial_rem + bonus_rem + addon_rem;
            let extra_suffix = if extra_rem > 0.0 {
                format!(" +{}", format_num(extra_rem))
            } else {
                String::new()
            };
            let text = format!(
                "{ICON_KIRO} {shown_pct}% {}/{}{extra_suffix}{stale_mark}",
                format_num(shown_val),
                format_num(s.plan_limit)
            );
            let mut tone = tone_for_remaining_pct(rem_pct, cfg);
            if plan_rem <= 0.0 && extra_rem > 0.0 && tone == StatusTone::Danger {
                tone = StatusTone::Warning;
            }
            let mut details = vec![format!(
                "Plan: {}/{} ({shown_pct}%)",
                format_num(shown_val),
                format_num(s.plan_limit)
            )];
            if s.trial_limit > 0.0 {
                details.push(format!(
                    "Trial: {}/{}",
                    format_num(if cfg.display_mode == DisplayMode::Used {
                        trial_used_c
                    } else {
                        trial_rem
                    }),
                    format_num(s.trial_limit)
                ));
            }
            if s.bonus_limit > 0.0 {
                details.push(format!(
                    "Bonus: {}/{}",
                    format_num(if cfg.display_mode == DisplayMode::Used {
                        bonus_used_c
                    } else {
                        bonus_rem
                    }),
                    format_num(s.bonus_limit)
                ));
            }
            if s.addon_limit > 0.0 {
                details.push(format!(
                    "Add-on: {}/{}",
                    format_num(if cfg.display_mode == DisplayMode::Used {
                        addon_used_c
                    } else {
                        addon_rem
                    }),
                    format_num(s.addon_limit)
                ));
            }
            if !s.combined_total_known {
                details.push("Total: uncombined".to_string());
            }
            (text, tone, details)
        }
        KiroAccountingMode::TrialPrimary => {
            let rem_pct = (trial_rem / s.trial_limit * 100.0).clamp(0.0, 100.0);
            let shown_pct = match cfg.display_mode {
                DisplayMode::Remaining => rem_pct.round() as i64,
                DisplayMode::Used => (trial_used_c / s.trial_limit * 100.0)
                    .round()
                    .clamp(0.0, 100.0) as i64,
            };
            let shown_val = match cfg.display_mode {
                DisplayMode::Remaining => trial_rem,
                DisplayMode::Used => trial_used_c,
            };
            let extra_rem = bonus_rem + addon_rem;
            let extra_suffix = if extra_rem > 0.0 {
                format!(" +{}", format_num(extra_rem))
            } else {
                String::new()
            };
            let text = format!(
                "{ICON_KIRO} {shown_pct}% {}/{}{extra_suffix}{stale_mark}",
                format_num(shown_val),
                format_num(s.trial_limit)
            );
            let mut tone = tone_for_remaining_pct(rem_pct, cfg);
            if trial_rem <= 0.0 && extra_rem > 0.0 && tone == StatusTone::Danger {
                tone = StatusTone::Warning;
            }
            let mut details = vec![format!(
                "Trial: {}/{} ({shown_pct}%)",
                format_num(shown_val),
                format_num(s.trial_limit)
            )];
            if s.bonus_limit > 0.0 {
                details.push(format!(
                    "Bonus: {}/{}",
                    format_num(if cfg.display_mode == DisplayMode::Used {
                        bonus_used_c
                    } else {
                        bonus_rem
                    }),
                    format_num(s.bonus_limit)
                ));
            }
            if s.addon_limit > 0.0 {
                details.push(format!(
                    "Add-on: {}/{}",
                    format_num(if cfg.display_mode == DisplayMode::Used {
                        addon_used_c
                    } else {
                        addon_rem
                    }),
                    format_num(s.addon_limit)
                ));
            }
            if !s.combined_total_known {
                details.push("Total: uncombined".to_string());
            }
            (text, tone, details)
        }
        KiroAccountingMode::GrantsOnly => {
            let grant_limit = s.bonus_limit + s.addon_limit;
            let grant_rem = bonus_rem + addon_rem;
            let grant_used = (grant_limit - grant_rem).max(0.0);
            let rem_pct = (grant_rem / grant_limit * 100.0).clamp(0.0, 100.0);
            let shown_pct = match cfg.display_mode {
                DisplayMode::Remaining => rem_pct.round() as i64,
                DisplayMode::Used => {
                    (grant_used / grant_limit * 100.0).round().clamp(0.0, 100.0) as i64
                }
            };
            let shown_val = match cfg.display_mode {
                DisplayMode::Remaining => grant_rem,
                DisplayMode::Used => grant_used,
            };
            let text = format!(
                "{ICON_KIRO} {shown_pct}% {}/{}{stale_mark}",
                format_num(shown_val),
                format_num(grant_limit)
            );
            let tone = tone_for_remaining_pct(rem_pct, cfg);
            let details = vec![format!(
                "Grants: {}/{} ({shown_pct}%)",
                format_num(shown_val),
                format_num(grant_limit)
            )];
            (text, tone, details)
        }
        KiroAccountingMode::UnknownLimit => {
            let text = format!("{ICON_KIRO} --");
            let mut details = Vec::new();
            if s.plan_used > 0.0 {
                details.push(format!("Used: {} (limit unknown)", format_num(s.plan_used)));
            } else if let Some(d) = s.diag {
                details.push(format!("Unavailable ({})", d.as_code()));
            } else {
                details.push("Limit unknown".to_string());
            }
            return StatusBarItemPayload {
                text: sanitize_text(&text, MAX_TEXT_CHARS),
                tooltip: sanitize_text(&details.join(" · "), MAX_TOOLTIP_CHARS),
                tone: StatusTone::Neutral,
                visible: enabled,
            };
        }
    };

    if let Some(reset_ms) = s.resets_at_ms {
        let c = format_reset_countdown(reset_ms, now_ms)
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        detail_parts.push(format!("Resets {}{c}", format_utc_mm_dd(reset_ms)));
    }
    if s.stale {
        detail_parts.push("[cached]".to_string());
    }
    if let Some(d) = s.diag {
        detail_parts.push(format!("diag: {}", d.as_code()));
    }

    let tooltip = format!("{}{}", prefix(cfg.display_mode), detail_parts.join(" · "));

    StatusBarItemPayload {
        text: sanitize_text(&text, MAX_TEXT_CHARS),
        tooltip: sanitize_text(&tooltip, MAX_TOOLTIP_CHARS),
        tone,
        visible: enabled,
    }
}

fn format_with_commas(n: u64) -> String {
    let s = n.to_string();
    let len = s.len();
    if len <= 3 {
        return s;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Compact token formatting capped at `M` (never `B`), matching frontend 2A rules.
pub fn format_compact_tokens(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    if n < 1_000_000 {
        let tenths = (n as f64 / 100.0).round() as u64;
        if tenths >= 10_000 {
            return "1.00M".to_owned();
        }
        return format!("{}.{}k", tenths / 10, tenths % 10);
    }
    if n < 100_000_000 {
        let hundredths = (n as f64 / 10_000.0).round() as u64;
        if hundredths >= 10_000 {
            return "100.0M".to_owned();
        }
        return format!("{}.{:02}M", hundredths / 100, hundredths % 100);
    }
    let tenths = (n as f64 / 100_000.0).round() as u64;
    format!("{}.{}M", format_with_commas(tenths / 10), tenths % 10)
}

pub fn format_session_item(
    snap: Option<&crate::telemetry_model::SessionBadgeSummary>,
    enabled: bool,
) -> StatusBarItemPayload {
    let mut item = StatusBarItemPayload {
        text: "-- · --".into(),
        tone: StatusTone::Neutral,
        tooltip: "Current Session: no active agent session".into(),
        visible: enabled,
    };
    if let Some(s) = snap {
        let value = |n: Option<f64>, approximate: bool, unit: &str| {
            n.map(|v| format!("{}{v:.1}{unit}", if approximate { "≈" } else { "" }))
                .unwrap_or_else(|| "--".into())
        };
        let hit = value(s.cache_hit_pct, s.estimated_cache, "%");
        let speed = value(s.average_tps, s.estimated_tps, "t/s");
        item.text = sanitize_text(&format!("{hit} · {speed}"), MAX_TEXT_CHARS);
        let ctx = match (s.used, s.window) {
            (Some(u), Some(w)) => format!(
                "{}{}/{}",
                if s.estimated_cache { "≈" } else { "" },
                format_compact_tokens(u),
                format_compact_tokens(w),
            ),
            _ => "—".into(),
        };
        item.tooltip = sanitize_text(
            &format!(
                "{} ({}) | 缓存命中: {hit} · 平均速度: {speed} · 上下文: {ctx}",
                s.title,
                s.model.as_deref().unwrap_or("—")
            ),
            MAX_TOOLTIP_CHARS,
        );
    }
    item
}

pub fn format_opencode_item(
    snap: Option<&crate::telemetry_model::OpenCodeBadgeSummary>,
    enabled: bool,
) -> StatusBarItemPayload {
    let Some(s) = snap.filter(|s| s.requests_30d > 0 || s.tokens_30d > 0) else {
        return StatusBarItemPayload {
            text: sanitize_text(&format!("{ICON_OPENCODE} --"), MAX_TEXT_CHARS),
            tooltip: sanitize_text(
                "OpenCode 近 30 天暂无可核实记录 · 点击查看统计",
                MAX_TOOLTIP_CHARS,
            ),
            tone: StatusTone::Neutral,
            visible: enabled,
        };
    };
    let tok = format_compact_tokens(s.tokens_30d);
    let cost_part = s
        .cost_30d_usd
        .filter(|c| c.is_finite() && *c >= 0.0)
        .map(|c| {
            if c > 0.0 && c < 0.01 {
                format!(" · 费用 ≈${c:.4}")
            } else {
                format!(" · 费用 ≈${c:.2}")
            }
        })
        .unwrap_or_default();
    StatusBarItemPayload {
        text: sanitize_text(&format!("{ICON_OPENCODE} {tok}"), MAX_TEXT_CHARS),
        tooltip: sanitize_text(
            &format!(
                "OpenCode 近 30 天 · {tok} Token · {} 次请求{cost_part}",
                s.requests_30d
            ),
            MAX_TOOLTIP_CHARS,
        ),
        tone: StatusTone::Neutral,
        visible: enabled,
    }
}

fn format_usd_2(val: f64) -> String {
    let clamped = if val.is_finite() { val } else { 0.0 };
    if clamped < 0.0 {
        format!("-${:.2}", clamped.abs())
    } else {
        format!("${clamped:.2}")
    }
}

pub fn format_e2b_item(
    snap: Option<&E2bSnapshot>,
    enabled: bool,
    cfg: &CollectConfig,
    _now_ms: i64,
) -> StatusBarItemPayload {
    let Some(s) = snap.filter(|s| s.has_data()) else {
        let diag_suffix = snap
            .and_then(|s| s.diag)
            .map(|d| format!(" ({})", d.as_code()))
            .unwrap_or_default();
        return StatusBarItemPayload {
            text: sanitize_text(&format!("{ICON_E2B} E2B --"), MAX_TEXT_CHARS),
            tooltip: sanitize_text(&format!("Unavailable{diag_suffix}"), MAX_TOOLTIP_CHARS),
            tone: StatusTone::Neutral,
            visible: enabled,
        };
    };

    let stale_mark = if s.stale { "*" } else { "" };
    let payg_no_grant = s.total_granted_usd == Some(0.0) && s.remaining_usd.unwrap_or(0.0) <= 0.0;
    let has_grant = s.total_granted_usd.is_some_and(|g| g > 0.0);

    // Owner-locked < $0.50 single-tier red rule: no Warning tier, no global % thresholds.
    let tone = if !s.credit_state_ok || (has_grant && s.remaining_usd.is_some_and(|r| r < 0.50)) {
        StatusTone::Danger
    } else {
        StatusTone::Neutral
    };

    let (badge_val, mode_label) = match cfg.display_mode {
        DisplayMode::Used => (s.lifetime_used_usd, "累计已用"),
        DisplayMode::Remaining if payg_no_grant && s.month_to_date_usd > 0.0 => {
            (s.month_to_date_usd, "当月已用")
        }
        DisplayMode::Remaining => (s.remaining_usd.unwrap_or(0.0), "剩余赠金"),
    };

    let text = format!("{ICON_E2B} E2B {}{stale_mark}", format_usd_2(badge_val));

    let mut parts = vec![format!(
        "E2B {mode_label} {} · 本月 {} · 累计 {}",
        format_usd_2(badge_val),
        format_usd_2(s.month_to_date_usd),
        format_usd_2(s.lifetime_used_usd),
    )];
    if let Some(exp) = s.nearest_expires_at_ms {
        parts.push(format!("到期 {}", format_utc_yyyy_mm_dd(exp)));
    }
    let run_str = s
        .running_sandboxes
        .map_or_else(|| "—".to_owned(), |n| n.to_string());
    let pause_str = s
        .paused_sandboxes
        .map_or_else(|| "—".to_owned(), |n| n.to_string());
    parts.push(format!("沙盒 {run_str} 运行 / {pause_str} 暂停"));
    if s.stale {
        parts.push("[cached]".to_owned());
    }
    if let Some(d) = s.diag {
        parts.push(format!("diag: {}", d.as_code()));
    }

    StatusBarItemPayload {
        text: sanitize_text(&text, MAX_TEXT_CHARS),
        tooltip: sanitize_text(&parts.join(" | "), MAX_TOOLTIP_CHARS),
        tone,
        visible: enabled,
    }
}

/// Merge Antigravity quota payload (after diagnostic injection) with optional actual model route.
pub fn compose_antigravity_item(
    quota_item: &StatusBarItemPayload,
    model: Option<&crate::agy_models::ScopeModelSummary>,
    cfg: &CollectConfig,
) -> (
    StatusBarItemPayload,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let icon_prefix = format!("{ICON_AGY} ");
    let quota_body = cfg.enable_agy.then(|| {
        quota_item
            .text
            .strip_prefix(&icon_prefix)
            .unwrap_or(&quota_item.text)
            .to_owned()
    });
    let (model_badge, model_tooltip, has_variant) = if cfg.enable_agy_model
        && let Some(s) = model
        && let Some(raw) = s.latest_model.as_deref()
        && let Some(route) = crate::agy_models::parse_model_route(raw)
    {
        let scope = if s.incomplete {
            "（统计未完成）"
        } else {
            ""
        };
        let tip = sanitize_text(
            &format!(
                "当前范围最近记录 · {raw} · {} 次请求{scope} · 点击查看模型统计",
                s.total
            ),
            MAX_TOOLTIP_CHARS,
        );
        (Some(route.badge_label), Some(tip), route.has_variant_suffix)
    } else {
        (None, None, false)
    };

    let composed = if cfg.enable_agy {
        if let (Some(badge), Some(mtip)) = (&model_badge, &model_tooltip) {
            let body = quota_body.as_deref().unwrap_or("--/-- · --/--");
            StatusBarItemPayload {
                text: sanitize_text(&format!("{ICON_AGY} {body} · {badge}"), MAX_TEXT_CHARS),
                tooltip: sanitize_text(
                    &format!("{} | {mtip}", quota_item.tooltip),
                    MAX_TOOLTIP_CHARS,
                ),
                tone: quota_item.tone,
                visible: true,
            }
        } else {
            StatusBarItemPayload {
                visible: true,
                ..quota_item.clone()
            }
        }
    } else if cfg.enable_agy_model {
        if let (Some(badge), Some(mtip)) = (&model_badge, &model_tooltip) {
            StatusBarItemPayload {
                text: sanitize_text(&format!("{ICON_AGY} {badge}"), MAX_TEXT_CHARS),
                tooltip: mtip.clone(),
                tone: if has_variant {
                    StatusTone::Success
                } else {
                    StatusTone::Neutral
                },
                visible: true,
            }
        } else {
            StatusBarItemPayload {
                text: format!("{ICON_AGY} --"),
                tooltip: "当前账号暂无可核实的实际模型记录 · 点击查看模型统计".into(),
                tone: StatusTone::Neutral,
                visible: true,
            }
        }
    } else {
        StatusBarItemPayload {
            visible: false,
            ..quota_item.clone()
        }
    };

    (composed, quota_body, model_badge, model_tooltip)
}
