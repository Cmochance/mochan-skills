//! Sync/reconciliation and dual-limit segment rolling helpers for `relay_history`.

use super::{
    HISTORY_SCHEMA_VERSION, HistorySyncKind, MAX_HISTORY_SEGMENT_BYTES, MAX_HISTORY_SEGMENT_EVENTS,
    MAX_HISTORY_SEGMENTS_PER_INSTANCE, MAX_RAW_REASON_CHARS, MAX_TEXT_FIELD_CHARS,
    RelayHistoryEventTypeV1, RelayHistoryEventV1, RelayHistorySegmentV1, RelayOutcomeV1,
    SegmentOutcomeV1, extract_summary_bullets, normalize_pause_reason, sanitize_truncated,
};
use crate::relay_model::{RelayRecord, RelayStatus};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn derive_project(rec: &RelayRecord, body: Option<&str>, existing: &str) -> String {
    if let Some(ref p) = rec.project {
        let t = p.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    if let Some(raw) = body
        && let Some(pos) = raw.find("/.cache/orca-workflow/")
    {
        let tail = &raw[pos + "/.cache/orca-workflow/".len()..];
        let mut parts = tail.split('/');
        if let (Some(proj), Some(iss)) = (parts.next(), parts.next())
            && !proj.is_empty()
            && iss.eq_ignore_ascii_case(&rec.issue)
        {
            return proj.to_string();
        }
    }
    if !existing.is_empty() {
        return existing.to_string();
    }
    let suffix = format!("-{}", rec.issue);
    if let Some(prefix) = rec.relay_id.strip_suffix(&suffix)
        && !prefix.is_empty()
    {
        return prefix.to_string();
    }
    String::new()
}

pub(super) fn new_empty_segment(
    rec: &RelayRecord,
    project: &str,
    segment: u32,
    outcome: SegmentOutcomeV1,
    now_ms: u64,
) -> RelayHistorySegmentV1 {
    RelayHistorySegmentV1 {
        schema_version: HISTORY_SCHEMA_VERSION,
        relay_id: rec.relay_id.clone(),
        inst: rec.chain_instance_id.clone(),
        segment,
        project: project.to_string(),
        issue: rec.issue.clone(),
        root_session_id: rec.root_coordinator_session_id.clone(),
        outcome,
        updated_at_ms: now_ms,
        events: Vec::new(),
    }
}

fn serialized_len_fits(seg: &RelayHistorySegmentV1) -> bool {
    serde_json::to_vec(seg).is_ok_and(|b| b.len() <= MAX_HISTORY_SEGMENT_BYTES)
}

fn evict_non_terminal(events: &mut Vec<RelayHistoryEventV1>) {
    let idx = events
        .iter()
        .position(|e| e.event_type != RelayHistoryEventTypeV1::Terminal)
        .unwrap_or(0);
    events.remove(idx);
}

pub(super) fn append_or_update_event(
    segments: &mut Vec<RelayHistorySegmentV1>,
    dirty: &mut BTreeSet<usize>,
    rec: &RelayRecord,
    project: &str,
    seg_outcome: SegmentOutcomeV1,
    now_ms: u64,
    ev: RelayHistoryEventV1,
) {
    if segments.is_empty() {
        segments.push(new_empty_segment(rec, project, 1, seg_outcome, now_ms));
        dirty.insert(0);
    }
    let cur_idx = segments.len() - 1;
    if let Some(pos) = segments[cur_idx]
        .events
        .iter()
        .position(|e| e.event_key == ev.event_key)
    {
        let prev = std::mem::replace(&mut segments[cur_idx].events[pos], ev.clone());
        if serialized_len_fits(&segments[cur_idx]) {
            dirty.insert(cur_idx);
            return;
        }
        segments[cur_idx].events[pos] = prev;
        if segments[cur_idx].segment < MAX_HISTORY_SEGMENTS_PER_INSTANCE {
            let next_seg_num = segments[cur_idx].segment + 1;
            let mut next = new_empty_segment(rec, project, next_seg_num, seg_outcome, now_ms);
            next.events.push(ev);
            segments.push(next);
            dirty.insert(segments.len() - 1);
            return;
        }
        segments[cur_idx].events[pos] = ev;
        while segments[cur_idx].events.len() > 1 && !serialized_len_fits(&segments[cur_idx]) {
            evict_non_terminal(&mut segments[cur_idx].events);
        }
        dirty.insert(cur_idx);
        return;
    }

    if segments[cur_idx].events.len() < MAX_HISTORY_SEGMENT_EVENTS {
        segments[cur_idx].events.push(ev.clone());
        if serialized_len_fits(&segments[cur_idx]) {
            dirty.insert(cur_idx);
            return;
        }
        segments[cur_idx].events.pop();
    }

    if segments[cur_idx].segment < MAX_HISTORY_SEGMENTS_PER_INSTANCE {
        let next_seg_num = segments[cur_idx].segment + 1;
        let mut next = new_empty_segment(rec, project, next_seg_num, seg_outcome, now_ms);
        next.events.push(ev);
        segments.push(next);
        dirty.insert(segments.len() - 1);
    } else {
        while !segments[cur_idx].events.is_empty()
            && (segments[cur_idx].events.len() >= MAX_HISTORY_SEGMENT_EVENTS
                || !serialized_len_fits(&segments[cur_idx]))
        {
            evict_non_terminal(&mut segments[cur_idx].events);
        }
        segments[cur_idx].events.push(ev);
        while segments[cur_idx].events.len() > 1 && !serialized_len_fits(&segments[cur_idx]) {
            segments[cur_idx].events.remove(0);
        }
        dirty.insert(cur_idx);
    }
}

pub(super) fn resolve_outcomes(
    rec: &RelayRecord,
    kind: HistorySyncKind<'_>,
    prev_seg_outcome: Option<SegmentOutcomeV1>,
) -> (SegmentOutcomeV1, RelayOutcomeV1) {
    match kind {
        HistorySyncKind::Pause { .. } => (SegmentOutcomeV1::Paused, RelayOutcomeV1::Paused),
        HistorySyncKind::Complete { .. } => {
            (SegmentOutcomeV1::Completed, RelayOutcomeV1::Completed)
        }
        HistorySyncKind::Clear { had_pending_op, .. } => {
            if (rec.status == RelayStatus::Completed && !had_pending_op)
                || prev_seg_outcome == Some(SegmentOutcomeV1::Completed)
            {
                (SegmentOutcomeV1::Completed, RelayOutcomeV1::Completed)
            } else if had_pending_op || prev_seg_outcome == Some(SegmentOutcomeV1::Unconfirmed) {
                (SegmentOutcomeV1::Unconfirmed, RelayOutcomeV1::Unconfirmed)
            } else {
                (SegmentOutcomeV1::Canceled, RelayOutcomeV1::Canceled)
            }
        }
        HistorySyncKind::Dispatch { .. } | HistorySyncKind::Recovery => match rec.status {
            RelayStatus::Active | RelayStatus::Initializing => {
                (SegmentOutcomeV1::Active, RelayOutcomeV1::InProgress)
            }
            RelayStatus::PausedNeedsHuman => (SegmentOutcomeV1::Paused, RelayOutcomeV1::Paused),
            RelayStatus::Completed => (SegmentOutcomeV1::Completed, RelayOutcomeV1::Completed),
            RelayStatus::Cleared => match prev_seg_outcome {
                Some(SegmentOutcomeV1::Completed) => {
                    (SegmentOutcomeV1::Completed, RelayOutcomeV1::Completed)
                }
                Some(SegmentOutcomeV1::Unconfirmed) => {
                    (SegmentOutcomeV1::Unconfirmed, RelayOutcomeV1::Unconfirmed)
                }
                _ => (SegmentOutcomeV1::Canceled, RelayOutcomeV1::Canceled),
            },
        },
    }
}

fn build_hop_updates(
    rec: &RelayRecord,
    project: &str,
    kind: HistorySyncKind<'_>,
    clear_ev_outcome: RelayOutcomeV1,
    now_ms: u64,
    existing_by_key: &mut BTreeMap<String, RelayHistoryEventV1>,
    updates: &mut Vec<RelayHistoryEventV1>,
) {
    let is_clear = matches!(kind, HistorySyncKind::Clear { .. });
    let is_pause_op = matches!(kind, HistorySyncKind::Pause { .. });

    for hop in &rec.hops {
        let hop_key = format!("{}:{}:hop", rec.chain_instance_id, hop.hop_seq);
        let prev = existing_by_key.get(&hop_key);
        let hop_body = match kind {
            HistorySyncKind::Dispatch { body } if hop.hop_seq == rec.active_hop_seq => body,
            _ => None,
        };
        let subject = sanitize_truncated(&hop.subject, MAX_TEXT_FIELD_CHARS);
        let summary = if hop_body.is_some() {
            extract_summary_bullets(hop_body, &hop.subject)
        } else if let Some(p) = prev
            && !p.summary.is_empty()
        {
            p.summary.clone()
        } else {
            extract_summary_bullets(None, &hop.subject)
        };
        let ended_at_ms = hop
            .handed_off_at_ms
            .or_else(|| (is_clear && hop.hop_seq == rec.active_hop_seq).then_some(now_ms));
        let outcome = if hop.handed_off_at_ms.is_some() {
            RelayOutcomeV1::Completed
        } else if is_clear {
            clear_ev_outcome
        } else if rec.status == RelayStatus::Active && rec.active_hop_seq == hop.hop_seq {
            RelayOutcomeV1::InProgress
        } else if rec.status == RelayStatus::Completed {
            RelayOutcomeV1::Completed
        } else if rec.status == RelayStatus::PausedNeedsHuman {
            RelayOutcomeV1::Paused
        } else {
            RelayOutcomeV1::Canceled
        };
        let candidate = RelayHistoryEventV1 {
            event_key: hop_key.clone(),
            event_type: RelayHistoryEventTypeV1::Hop,
            project: project.to_string(),
            issue: rec.issue.clone(),
            relay_id: rec.relay_id.clone(),
            inst: rec.chain_instance_id.clone(),
            hop: hop.hop_seq,
            role: hop.to_bot.clone(),
            session_id: hop.to_chat_id.clone(),
            started_at_ms: hop.dispatched_at_ms,
            ended_at_ms,
            send_started_at_ms: Some(hop.send_started_at_ms),
            baseline_turn_at_ms: hop.baseline_turn_at_ms,
            reason: None,
            raw_reason: None,
            outcome,
            subject: subject.clone(),
            summary,
        };
        if prev != Some(&candidate) {
            existing_by_key.insert(hop_key, candidate.clone());
            updates.push(candidate);
        }

        if let Some(ref raw_pr) = hop.paused_reason {
            let pause_key = format!("{}:{}:pause", rec.chain_instance_id, hop.hop_seq);
            let skip_for_current = is_pause_op && hop.hop_seq == rec.active_hop_seq;
            if !skip_for_current && !existing_by_key.contains_key(&pause_key) {
                let next_hop = rec
                    .hops
                    .iter()
                    .filter(|h| h.hop_seq > hop.hop_seq)
                    .min_by_key(|h| h.hop_seq);
                let pause_end = next_hop
                    .map(|n| n.send_started_at_ms.min(n.dispatched_at_ms))
                    .or_else(|| is_clear.then_some(now_ms));
                let pause_out = if next_hop.is_some() {
                    RelayOutcomeV1::Completed
                } else if is_clear {
                    clear_ev_outcome
                } else {
                    RelayOutcomeV1::Paused
                };
                let p_ev = RelayHistoryEventV1 {
                    event_key: pause_key.clone(),
                    event_type: RelayHistoryEventTypeV1::Pause,
                    project: project.to_string(),
                    issue: rec.issue.clone(),
                    relay_id: rec.relay_id.clone(),
                    inst: rec.chain_instance_id.clone(),
                    hop: hop.hop_seq,
                    role: "coordinator".to_string(),
                    session_id: rec.root_coordinator_session_id.clone(),
                    started_at_ms: hop.handed_off_at_ms.unwrap_or(hop.dispatched_at_ms),
                    ended_at_ms: pause_end,
                    send_started_at_ms: None,
                    baseline_turn_at_ms: None,
                    reason: Some(normalize_pause_reason(raw_pr)),
                    raw_reason: Some(sanitize_truncated(raw_pr, MAX_RAW_REASON_CHARS)),
                    outcome: pause_out,
                    subject,
                    summary: extract_summary_bullets(None, &hop.subject),
                };
                existing_by_key.insert(pause_key, p_ev.clone());
                updates.push(p_ev);
            }
        }
    }
}

pub(super) fn build_sync_updates(
    rec: &RelayRecord,
    project: &str,
    kind: HistorySyncKind<'_>,
    clear_ev_outcome: RelayOutcomeV1,
    now_ms: u64,
    existing_by_key: &mut BTreeMap<String, RelayHistoryEventV1>,
) -> Vec<RelayHistoryEventV1> {
    let mut updates = Vec::new();
    build_hop_updates(
        rec,
        project,
        kind,
        clear_ev_outcome,
        now_ms,
        existing_by_key,
        &mut updates,
    );

    let open_pauses: Vec<RelayHistoryEventV1> = existing_by_key
        .values()
        .filter(|e| e.event_type == RelayHistoryEventTypeV1::Pause && e.ended_at_ms.is_none())
        .cloned()
        .collect();
    for mut p_ev in open_pauses {
        if let Some(next_hop) = rec
            .hops
            .iter()
            .filter(|h| h.hop_seq > p_ev.hop)
            .min_by_key(|h| h.hop_seq)
        {
            p_ev.ended_at_ms = Some(next_hop.send_started_at_ms.min(next_hop.dispatched_at_ms));
            p_ev.outcome = RelayOutcomeV1::Completed;
            existing_by_key.insert(p_ev.event_key.clone(), p_ev.clone());
            updates.push(p_ev);
        } else if matches!(
            kind,
            HistorySyncKind::Complete { .. } | HistorySyncKind::Clear { .. }
        ) {
            p_ev.ended_at_ms = Some(now_ms);
            p_ev.outcome = if matches!(kind, HistorySyncKind::Complete { .. }) {
                RelayOutcomeV1::Completed
            } else {
                clear_ev_outcome
            };
            existing_by_key.insert(p_ev.event_key.clone(), p_ev.clone());
            updates.push(p_ev);
        }
    }

    let active_subject = rec
        .hops
        .iter()
        .rev()
        .find(|h| h.hop_seq == rec.active_hop_seq)
        .map(|h| h.subject.as_str())
        .unwrap_or(rec.issue.as_str());
    let term_role = || {
        if rec.active_bot.is_empty() {
            "coordinator".to_string()
        } else {
            rec.active_bot.clone()
        }
    };
    let term_sid = || {
        if rec.active_chat_id.is_empty() {
            rec.root_coordinator_session_id.clone()
        } else {
            rec.active_chat_id.clone()
        }
    };

    match kind {
        HistorySyncKind::Pause { reason, body } => {
            let eff_raw = reason.or(rec.terminal_reason.as_deref());
            let key = format!("{}:{}:pause", rec.chain_instance_id, rec.active_hop_seq);
            let prev = existing_by_key.get(&key);
            let ev = RelayHistoryEventV1 {
                event_key: key.clone(),
                event_type: RelayHistoryEventTypeV1::Pause,
                project: project.to_string(),
                issue: rec.issue.clone(),
                relay_id: rec.relay_id.clone(),
                inst: rec.chain_instance_id.clone(),
                hop: rec.active_hop_seq,
                role: "coordinator".to_string(),
                session_id: rec.root_coordinator_session_id.clone(),
                started_at_ms: prev.map(|e| e.started_at_ms).unwrap_or(now_ms),
                ended_at_ms: None,
                send_started_at_ms: None,
                baseline_turn_at_ms: None,
                reason: Some(normalize_pause_reason(eff_raw.unwrap_or(""))),
                raw_reason: eff_raw.map(|r| sanitize_truncated(r, MAX_RAW_REASON_CHARS)),
                outcome: RelayOutcomeV1::Paused,
                subject: sanitize_truncated(active_subject, MAX_TEXT_FIELD_CHARS),
                summary: extract_summary_bullets(body, active_subject),
            };
            if prev != Some(&ev) {
                updates.push(ev);
            }
        }
        HistorySyncKind::Complete { reason, body } => {
            let eff_raw = reason.or(rec.terminal_reason.as_deref());
            let key = format!("{}:{}:terminal", rec.chain_instance_id, rec.active_hop_seq);
            let ev = RelayHistoryEventV1 {
                event_key: key.clone(),
                event_type: RelayHistoryEventTypeV1::Terminal,
                project: project.to_string(),
                issue: rec.issue.clone(),
                relay_id: rec.relay_id.clone(),
                inst: rec.chain_instance_id.clone(),
                hop: rec.active_hop_seq,
                role: term_role(),
                session_id: term_sid(),
                started_at_ms: now_ms,
                ended_at_ms: Some(now_ms),
                send_started_at_ms: None,
                baseline_turn_at_ms: None,
                reason: None,
                raw_reason: eff_raw.map(|r| sanitize_truncated(r, MAX_RAW_REASON_CHARS)),
                outcome: RelayOutcomeV1::Completed,
                subject: sanitize_truncated(active_subject, MAX_TEXT_FIELD_CHARS),
                summary: extract_summary_bullets(body, active_subject),
            };
            if existing_by_key.get(&key) != Some(&ev) {
                updates.push(ev);
            }
        }
        HistorySyncKind::Clear { reason, .. } => {
            let key = format!("{}:{}:terminal", rec.chain_instance_id, rec.active_hop_seq);
            let prev = existing_by_key.get(&key);
            let eff_raw = reason
                .or(rec.terminal_reason.as_deref())
                .map(|r| sanitize_truncated(r, MAX_RAW_REASON_CHARS))
                .or_else(|| prev.and_then(|p| p.raw_reason.clone()));
            let summary = if let Some(p) = prev
                && !p.summary.is_empty()
                && p.outcome == clear_ev_outcome
            {
                p.summary.clone()
            } else {
                extract_summary_bullets(reason, active_subject)
            };
            let ev = RelayHistoryEventV1 {
                event_key: key.clone(),
                event_type: RelayHistoryEventTypeV1::Terminal,
                project: project.to_string(),
                issue: rec.issue.clone(),
                relay_id: rec.relay_id.clone(),
                inst: rec.chain_instance_id.clone(),
                hop: rec.active_hop_seq,
                role: term_role(),
                session_id: term_sid(),
                started_at_ms: prev.map(|p| p.started_at_ms).unwrap_or(now_ms),
                ended_at_ms: Some(now_ms),
                send_started_at_ms: None,
                baseline_turn_at_ms: None,
                reason: None,
                raw_reason: eff_raw,
                outcome: clear_ev_outcome,
                subject: sanitize_truncated(active_subject, MAX_TEXT_FIELD_CHARS),
                summary,
            };
            if prev != Some(&ev) {
                updates.push(ev);
            }
        }
        HistorySyncKind::Dispatch { .. } | HistorySyncKind::Recovery => {}
    }

    updates
}
