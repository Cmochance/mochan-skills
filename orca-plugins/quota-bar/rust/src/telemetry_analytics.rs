//! Request-weighted statistics; absence is never rendered as a measured zero.
use crate::{
    model::ProviderTab as P, pricing, telemetry_kiro, telemetry_model::*,
    telemetry_orca_session::Member,
};
use std::collections::BTreeMap;
pub const RETENTION: i64 = 90 * 86400000;
pub fn outside_retention(t: i64, now: i64) -> bool {
    t < now.saturating_sub(RETENTION)
}

pub fn robust_peak_speed(mut speeds: Vec<f64>) -> Option<f64> {
    speeds.sort_by(f64::total_cmp);
    let n = speeds.len();
    if n < 4 {
        return speeds.last().copied();
    }
    let q1 = speeds[(n - 1) / 4];
    let q3 = speeds[3 * (n - 1) / 4];
    let ceiling = q3 + 1.5 * (q3 - q1);
    speeds.into_iter().rev().find(|n| *n <= ceiling)
}
pub fn stats(events: &[&CompactRequestEvent]) -> SessionStatsPage {
    let mut page = SessionStatsPage {
        requests: events.len(),
        ..Default::default()
    };
    let mut speeds = Vec::new();
    let mut ttft = Vec::new();
    let mut cost = 0.;
    let mut priced = false;
    for e in events {
        page.fresh += e.fresh;
        page.cached += e.cached;
        page.visible += e.visible;
        page.thinking += e.thinking;
        page.generated += e.generated;
        page.turns += u32::from(e.turn);
        page.errors += u32::from(e.error);
        page.tool_ms += e.tool_ms;
        page.tools += e.tools;
        page.estimated_cache |= e.provider == P::Kiro;
        if let Some(value) = pricing::cost(e, false) {
            cost += value;
            priced = true
        }
        if let Some(ms) = e.ttft {
            ttft.push(ms as f64)
        }
        if e.timed_ms >= 500 && e.timed_gen >= 20 {
            page.timed_gen += e.timed_gen;
            page.timed_ms += e.timed_ms;
            page.estimated_tps |= e.provider != P::Antigravity;
            speeds.push(round1(e.timed_gen as f64 * 1000. / e.timed_ms as f64));
        }
        if !e.error && e.fresh + e.cached > 0 {
            page.latest_at = Some(e.at);
            page.has_cache_window = e.provider == P::Kiro
                || e.model
                    .as_ref()
                    .is_some_and(|m| m.contains("gemini") || m.contains("claude"));
        }
    }
    if priced {
        page.direct_cost_usd = Some(cost)
    }
    if !ttft.is_empty() {
        page.average_ttft = Some(round1(ttft.iter().sum::<f64>() / ttft.len() as f64))
    }
    if page.timed_ms > 0 {
        page.average_tps = Some(round1(page.timed_gen as f64 * 1000. / page.timed_ms as f64))
    }
    if page.cached + page.fresh > 0 {
        page.cache_hit_pct = Some(round1(
            page.cached as f64 * 100. / (page.cached + page.fresh) as f64,
        ))
    }
    page.latest_tps = speeds.last().copied();
    page.peak_tps = robust_peak_speed(speeds);
    page
}
/// Deduplicate the overlapping part of parent delegated credits across the entire
/// retained history, not just those parent/child requests sharing a timestamp.
fn credits(rows: &mut [CompactRequestEvent]) {
    let mut paid = BTreeMap::new();
    for e in rows.iter() {
        if e.provider == P::Kiro
            && let Some(parent) = e.parent
        {
            *paid.entry(parent).or_insert(0.) += e.credits.unwrap_or(0.)
        }
    }
    for e in rows {
        if let Some(covered) = paid.get_mut(&e.session) {
            let keep = telemetry_kiro::dedupe_delegated_credits(e.delegated, *covered);
            *covered = (*covered - (e.delegated - keep)).max(0.);
            e.delegated = keep;
        }
    }
}
fn attach_carry(page: &mut SessionStatsPage, id: Id, cursors: &BTreeMap<Id, JsonlCursorV1>) {
    for f in cursors.values().filter(|f| f.sid == id) {
        let c = &f.carry_state;
        page.steps += c.steps;
        page.compactions += c.compactions;
        page.turns = page.turns.max(c.committed_turn_count);
        page.errors += c.errors;
        page.tool_ms += c.tool_ms;
    }
}
pub fn snapshot(
    rows: &mut [CompactRequestEvent],
    family: &[Member],
    files: &BTreeMap<Id, JsonlCursorV1>,
    now: i64,
) -> TelemetrySnapshotV1 {
    let mut out = TelemetrySnapshotV1 {
        updated_at_ms: now,
        ..Default::default()
    };
    credits(rows);
    let mut related: Vec<_> = family
        .iter()
        .map(|m| (m.sid, m.title.clone(), m.provider, m.model.clone()))
        .collect();
    for e in rows.iter() {
        let standard = pricing::cost(e, false);
        let promo = pricing::cost(e, true);
        out.providers
            .entry(e.provider.key().into())
            .or_default()
            .push((
                e.at,
                e.account_tag.map(|n| format!("{n:016x}")),
                e.model.clone().unwrap_or_else(|| "—".into()),
                e.tokens(),
                e.fresh,
                e.cached,
                standard,
                promo,
                e.error,
            ))
    }
    let Some(main) = family.first() else {
        return out;
    };
    for _ in 0..2 {
        let keys: std::collections::BTreeSet<_> = related.iter().map(|r| r.0).collect();
        let children: std::collections::BTreeSet<_> = files
            .values()
            .filter(|f| keys.contains(&f.sid))
            .flat_map(|f| &f.carry_state.children)
            .copied()
            .collect();
        for e in rows.iter() {
            if related.len() < 17
                && (e.parent.is_some_and(|p| keys.contains(&p)) || children.contains(&e.session))
                && !related.iter().any(|f| f.0 == e.session)
            {
                related.push((
                    e.session,
                    format!("{} #{:08x}", e.provider.key(), e.session as u32),
                    e.provider,
                    None,
                ))
            }
        }
    }
    let group: Vec<_> = rows
        .iter()
        .filter(|e| related.iter().any(|m| m.0 == e.session))
        .collect();
    let mut total = stats(&group);
    total.title = "总".into();
    total.turns = 0;
    total.errors = 0;
    total.tool_ms = 0;
    let mut active = ActiveSessionPayload {
        title: main.title.clone(),
        ..Default::default()
    };
    for (sid, title, provider, fallback) in related {
        let mine: Vec<_> = group.iter().copied().filter(|e| e.session == sid).collect();
        let mut page = stats(&mine);
        page.title = if sid == main.sid {
            "主会话".into()
        } else {
            title.clone()
        };
        attach_carry(&mut page, sid, files);
        total.turns += page.turns;
        total.errors += page.errors;
        total.tool_ms += page.tool_ms;
        total.steps += page.steps;
        total.compactions += page.compactions;
        let last = mine.last();
        let context = mine
            .iter()
            .rev()
            .filter_map(|e| e.context.as_ref())
            .find(|c| c.role.as_deref() != Some("planner"))
            .cloned();
        let orchestrator = mine
            .iter()
            .rev()
            .filter_map(|e| e.context.as_ref())
            .find(|c| c.role.as_deref() == Some("planner"))
            .cloned();
        let model = last.and_then(|e| e.model.clone()).or(fallback);
        if sid == main.sid {
            let c = context.as_ref().or(orchestrator.as_ref());
            out.session_badge = Some(SessionBadgeSummary {
                title: title.clone(),
                model: model.clone(),
                cache_hit_pct: page.cache_hit_pct,
                average_tps: page.average_tps,
                estimated_cache: page.estimated_cache,
                estimated_tps: page.estimated_tps,
                used: c.and_then(|c| c.used),
                window: c.and_then(|c| c.window),
            });
        }
        active.cards.push(SubagentCardPayload {
            title,
            provider,
            model,
            context,
            orchestrator,
            fresh: last.map(|e| e.fresh),
            cached: last.map(|e| e.cached),
        });
        active.pages.push(page);
    }
    active.pages.insert(0, total);
    out.active_session = Some(active);
    out
}
