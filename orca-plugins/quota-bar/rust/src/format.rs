use crate::model::{
    AgSnapshot, CodexSnapshot, CollectConfig, DisplayMode, ICON_AGY, ICON_CODEX, ICON_KIRO,
    KiroAccountingMode, KiroSnapshot, PoolWindow, StatusBarItemPayload, StatusTone,
    format_reset_countdown, format_utc_mm_dd,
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

pub fn format_session_item(
    snap: Option<&crate::telemetry_model::SessionBadgeSummary>,
    enabled: bool,
) -> StatusBarItemPayload {
    let mut item = StatusBarItemPayload {
        text: "◎ -- · --".into(),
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
        item.text = sanitize_text(&format!("◎ {hit} · {speed}"), MAX_TEXT_CHARS);
        let ctx = match (s.used, s.window) {
            (Some(u), Some(w)) => format!("{}{u}/{w}", if s.estimated_cache { "≈" } else { "" }),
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

pub fn format_agy_model_item(
    summary: Option<&crate::agy_models::ScopeModelSummary>,
    enabled: bool,
) -> StatusBarItemPayload {
    let mut item = StatusBarItemPayload {
        text: format!("{ICON_AGY} --"),
        tone: StatusTone::Neutral,
        tooltip: "当前账号暂无可核实的实际模型记录 · 点击查看模型统计".into(),
        visible: enabled,
    };
    if let Some(s) = summary
        && let Some(raw) = s.latest_model.as_deref()
        && let Some(route) = crate::agy_models::parse_model_route(raw)
    {
        item.text = format!("{ICON_AGY} {}", route.badge_label);
        if route.has_variant_suffix {
            item.tone = StatusTone::Success;
        }
        let scope = if s.incomplete {
            "（统计未完成）"
        } else {
            ""
        };
        item.tooltip = sanitize_text(
            &format!(
                "当前范围最近记录 · {raw} · {} 次请求{scope} · 点击查看模型统计",
                s.total
            ),
            MAX_TOOLTIP_CHARS,
        );
    }
    item
}
