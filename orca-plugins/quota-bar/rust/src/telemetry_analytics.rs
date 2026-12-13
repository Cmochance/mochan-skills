//! Request-weighted statistics; absence is never rendered as a measured zero.
use crate::{
    model::{ProviderTab as P, local_30d_start_epoch_ms},
    pricing, telemetry_kiro,
    telemetry_model::*,
    telemetry_opencode::OpenCodeDbCursorV1,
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
    let mut est_cost = false;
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
        if let Some(value) = pricing::cost(e) {
            cost += value;
            est_cost |= e.provider != P::Kiro;
            priced = true
        }
        if let Some(ms) = e.ttft {
            ttft.push(ms as f64)
        }
        if e.timed_ms >= 500 && e.timed_gen >= 20 {
            page.timed_gen += e.timed_gen;
            page.timed_ms += e.timed_ms;
            page.estimated_tps |= !matches!(e.provider, P::Antigravity | P::OpenCode);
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
        page.direct_cost_usd = Some(cost);
        page.estimated_cost = Some(est_cost);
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
fn attach_carry(
    page: &mut SessionStatsPage,
    id: Id,
    cursors: &BTreeMap<Id, JsonlCursorV1>,
    opencode_cursor: Option<&OpenCodeDbCursorV1>,
) {
    for f in cursors.values().filter(|f| f.sid == id) {
        let c = &f.carry_state;
        page.steps += c.steps;
        page.compactions += c.compactions;
        page.turns = page.turns.max(c.committed_turn_count);
        page.errors += c.errors;
        page.tool_ms += c.tool_ms;
    }
    if let Some(oc) = opencode_cursor.and_then(|cursor| cursor.sessions.get(&id)) {
        page.turns = page.turns.max(oc.turns);
        page.steps += oc.steps;
        page.compactions += oc.compactions;
    }
}
pub fn snapshot(
    rows: &mut [CompactRequestEvent],
    family: &[Member],
    files: &BTreeMap<Id, JsonlCursorV1>,
    opencode_cursor: Option<&OpenCodeDbCursorV1>,
    now: i64,
) -> TelemetrySnapshotV1 {
    let mut out = TelemetrySnapshotV1 {
        updated_at_ms: now,
        opencode_providers: opencode_cursor
            .map(|c| c.providers.clone())
            .unwrap_or_default(),
        ..Default::default()
    };
    credits(rows);
    let local_30d_start = local_30d_start_epoch_ms(now);
    let mut oc_tokens_30d = 0u64;
    let mut oc_requests_30d = 0usize;
    let mut oc_cost_30d = 0.0f64;
    let mut oc_priced_30d = false;
    for e in rows.iter() {
        let resolved = pricing::resolve_event_pricing(e);
        let (cost_usd, rate_key) = match resolved {
            Some(r) => {
                out.model_rates
                    .entry(r.rate_key.to_owned())
                    .or_insert(r.display);
                (Some(r.cost_usd), Some(r.rate_key.to_owned()))
            }
            None => (None, None),
        };
        if e.provider == P::OpenCode && e.at >= local_30d_start && e.at <= now {
            oc_tokens_30d = oc_tokens_30d.saturating_add(e.tokens());
            oc_requests_30d += 1;
            if let Some(c) = cost_usd {
                oc_cost_30d += c;
                oc_priced_30d = true;
            }
        }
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
                cost_usd,
                rate_key,
                e.error,
            ))
    }
    if oc_requests_30d > 0 || oc_tokens_30d > 0 {
        out.opencode_badge = Some(OpenCodeBadgeSummary {
            tokens_30d: oc_tokens_30d,
            requests_30d: oc_requests_30d,
            cost_30d_usd: oc_priced_30d.then_some(oc_cost_30d),
        });
    }
    let Some(main) = family.first() else {
        return out;
    };

    let groups = merged_groups(family, rows, files, opencode_cursor);
    let mut index = BTreeMap::new();
    for (i, g) in groups.iter().enumerate() {
        for m in &g.members {
            index.insert(m.sid, i);
        }
    }
    let mut all = Vec::new();
    let mut grouped = vec![vec![]; groups.len()];
    for e in rows.iter() {
        if let Some(&i) = index.get(&e.session) {
            all.push(e);
            grouped[i].push(e);
        }
    }
    let mut total = aggregate(&all, "总", groups.iter().flat_map(|g| &g.members));
    let mut active = ActiveSessionPayload {
        title: main.title.clone(),
        ..Default::default()
    };
    for (g_idx, (group, events)) in groups.iter().zip(grouped).enumerate() {
        let mut page = aggregate(&events, &group.title, group.members.iter());
        for member in &group.members {
            let mine: Vec<_> = events
                .iter()
                .copied()
                .filter(|e| e.session == member.sid)
                .collect();
            let mut single = stats(&mine);
            attach_carry(&mut single, member.sid, files, opencode_cursor);
            for dest in [&mut page, &mut total] {
                dest.turns += single.turns;
                dest.steps += single.steps;
                dest.compactions += single.compactions;
                dest.errors += single.errors;
                dest.tool_ms += single.tool_ms;
            }
        }
        let representative = events
            .iter()
            .rev()
            .find(|e| e.context.is_some())
            .or_else(|| events.last());
        let m = representative
            .and_then(|e| group.members.iter().find(|m| m.sid == e.session))
            .unwrap_or(&group.members[0]);
        let mine = events.iter().rev().filter(|e| e.session == m.sid);
        let last = mine.clone().next();
        let pick = |planner| {
            mine.clone()
                .filter_map(|e| e.context.as_ref())
                .find(|c| (c.role.as_deref() == Some("planner")) == planner)
                .cloned()
        };
        let context = pick(false);
        let orchestrator = pick(true);
        let title = group.title.clone();
        let provider = m.provider;
        let model = last
            .and_then(|e| e.model.clone())
            .or_else(|| m.model.clone());
        if g_idx == 0 {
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
            session_count: group.members.len(),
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

struct RelatedMember {
    sid: Id,
    group_key: String,
    title: String,
    provider: P,
    model: Option<String>,
}
struct MergedGroup {
    key: String,
    title: String,
    members: Vec<RelatedMember>,
}

// Only request dimensions are additive across the whole group. Session carry
// must first be reconciled with its own events (e.g. max of completed turns).
fn aggregate<'a>(
    events: &[&CompactRequestEvent],
    title: &str,
    mut members: impl Iterator<Item = &'a RelatedMember>,
) -> SessionStatsPage {
    let mut page = stats(events);
    page.title = title.into();
    page.estimated_cost
        .get_or_insert_with(|| members.any(|m| m.provider != P::Kiro));
    page.turns = 0;
    page.steps = 0;
    page.compactions = 0;
    page.errors = 0;
    page.tool_ms = 0;
    page
}
fn merged_groups(
    family: &[Member],
    rows: &[CompactRequestEvent],
    files: &BTreeMap<Id, JsonlCursorV1>,
    oc: Option<&OpenCodeDbCursorV1>,
) -> Vec<MergedGroup> {
    let mut related = Vec::new();
    let mut sid_group = BTreeMap::new();
    for m in family.iter().take(MAX_RAW_FAMILY_SESSIONS) {
        if sid_group.contains_key(&m.sid) {
            continue;
        }
        sid_group.insert(m.sid, (m.group_key.clone(), m.title.clone(), m.provider));
        related.push(RelatedMember {
            sid: m.sid,
            group_key: m.group_key.clone(),
            title: m.title.clone(),
            provider: m.provider,
            model: m.model.clone(),
        });
    }
    for _ in 0..2 {
        if related.len() >= MAX_RAW_FAMILY_SESSIONS {
            break;
        }
        // A child discovered in this pass can only be a parent in the next pass.
        let parents = sid_group.clone();
        let mut inherit = |sid: Id, parent: Option<Id>, provider: P| {
            if related.len() >= MAX_RAW_FAMILY_SESSIONS || sid_group.contains_key(&sid) {
                return;
            }
            if let Some(pair) = parent.and_then(|id| parents.get(&id)) {
                sid_group.insert(sid, (pair.0.clone(), pair.1.clone(), provider));
                related.push(RelatedMember {
                    sid,
                    group_key: pair.0.clone(),
                    title: pair.1.clone(),
                    provider,
                    model: None,
                });
            }
        };
        if let Some(cursor) = oc {
            for (&sid, c) in &cursor.sessions {
                inherit(sid, c.parent, P::OpenCode);
            }
        }
        for file in files.values() {
            if let Some((_, _, provider)) = parents.get(&file.sid) {
                for &child in &file.carry_state.children {
                    inherit(child, Some(file.sid), *provider);
                }
            }
        }
        for e in rows {
            inherit(e.session, e.parent, e.provider);
        }
        if parents.len() == sid_group.len() {
            break;
        }
    }
    let mut groups: Vec<MergedGroup> = Vec::new();
    for member in related {
        if let Some(group) = groups.iter_mut().find(|g| g.key == member.group_key) {
            group.members.push(member);
        } else if groups.len() < MAX_MERGED_GROUPS {
            groups.push(MergedGroup {
                key: member.group_key.clone(),
                title: member.title.clone(),
                members: vec![member],
            });
        }
    }
    groups
}
