//! Per-instance relay/history merging and timeline entry constructors for `relay_topology_build`.

use std::collections::BTreeMap;

use super::super::sources::{LiveRelayRecord, PersistedHistoryEvent, WatchdogAlertIndex};
use super::super::{JumpTargetV1, SnapshotOptions, WorkflowNodeV1};
use super::{InstanceBucket, TimelineEntry};
use crate::relay_focus::is_valid_uuid;
use crate::relay_journal_facts::NodeEnrichContext;
use crate::relay_redact::sanitize_single_line;
use crate::relay_summary::extract_role_summary;

pub(super) struct MergedInstData<'a> {
    pub events_by_inst: BTreeMap<String, BTreeMap<String, PersistedHistoryEvent>>,
    pub inst_meta: BTreeMap<String, (String, u64, String)>,
    pub live_by_inst: BTreeMap<String, &'a LiveRelayRecord>,
}

pub(super) fn pause_reason_meta(
    reason: &str,
    is_open: bool,
) -> (&'static str, &'static str, &'static str, &'static str) {
    match reason {
        "pr_ready_for_merge" => (
            "主会话 · 确认合并 PR",
            if is_open {
                "waiting_human"
            } else {
                "completed"
            },
            if is_open {
                "待确认合并"
            } else {
                "已确认合并"
            },
            if is_open { "warning" } else { "success" },
        ),
        "installed_pending_acceptance" => (
            "主会话 · 线上真机验收",
            if is_open {
                "waiting_human"
            } else {
                "completed"
            },
            if is_open { "待验收" } else { "已验收" },
            if is_open { "warning" } else { "success" },
        ),
        "plan_finalized" => (
            "主会话 · 方案确认与派发编码",
            if is_open {
                "waiting_human"
            } else {
                "completed"
            },
            if is_open {
                "待派编码"
            } else {
                "已派发编码"
            },
            if is_open { "warning" } else { "success" },
        ),
        "r2_cap_reached" => (
            "主会话 · 达审查上限兜底收口",
            if is_open {
                "waiting_human"
            } else {
                "completed"
            },
            if is_open { "待你拍板" } else { "已拍板" },
            if is_open { "warning" } else { "success" },
        ),
        "needs_human" => (
            "主会话 · 人工拍板与确认",
            if is_open {
                "waiting_human"
            } else {
                "completed"
            },
            if is_open { "待你拍板" } else { "已拍板" },
            if is_open { "warning" } else { "success" },
        ),
        "blocked" => (
            "主会话 · 阻塞排查与恢复",
            if is_open { "alert" } else { "completed" },
            if is_open {
                "阻塞待处理"
            } else {
                "已排障"
            },
            if is_open { "danger" } else { "success" },
        ),
        _ => (
            "主会话 · 人工拍板与确认",
            if is_open {
                "waiting_human"
            } else {
                "completed"
            },
            if is_open {
                "待人工处理"
            } else {
                "已处理"
            },
            if is_open { "warning" } else { "success" },
        ),
    }
}

pub(super) fn main_jump(root: Option<&str>, worktree: Option<&str>) -> Option<JumpTargetV1> {
    let sid = root.filter(|s| is_valid_uuid(s))?;
    Some(JumpTargetV1 {
        kind: "main".to_string(),
        session_id: sid.to_string(),
        bot: None,
        worktree_id: worktree.map(str::to_string),
        button_label: "切回主会话窗口".to_string(),
    })
}

pub(super) fn bot_jump(bot: &str, sid: &str) -> Option<JumpTargetV1> {
    is_valid_uuid(sid).then(|| JumpTargetV1 {
        kind: "bot".to_string(),
        session_id: sid.to_string(),
        bot: Some(bot.to_string()),
        worktree_id: None,
        button_label: format!("打开 {bot} 侧聊"),
    })
}

pub(super) fn merge_inst_events(bucket: &InstanceBucket) -> MergedInstData<'_> {
    let mut events_by_inst: BTreeMap<String, BTreeMap<String, PersistedHistoryEvent>> =
        BTreeMap::new();
    let mut inst_meta: BTreeMap<String, (String, u64, String)> = BTreeMap::new();
    for seg in &bucket.history_segments {
        let map = events_by_inst.entry(seg.inst.clone()).or_default();
        for ev in &seg.events {
            map.insert(ev.event_key.clone(), ev.clone());
        }
        inst_meta
            .entry(seg.inst.clone())
            .and_modify(|(out, ts, rid)| {
                if seg.updated_at_ms >= *ts {
                    *out = seg.outcome.clone();
                    *ts = seg.updated_at_ms;
                    *rid = seg.relay_id.clone();
                }
            })
            .or_insert_with(|| (seg.outcome.clone(), seg.updated_at_ms, seg.relay_id.clone()));
    }

    let mut live_by_inst: BTreeMap<String, &LiveRelayRecord> = BTreeMap::new();
    for rec in &bucket.live_relays {
        live_by_inst.insert(rec.chain_instance_id.clone(), rec);
        let live_outcome = match rec.status.as_str() {
            "active" | "initializing" => "active",
            "paused_needs_human" => "paused",
            "completed" => "completed",
            _ => "canceled",
        };
        inst_meta
            .entry(rec.chain_instance_id.clone())
            .and_modify(|(out, ts, rid)| {
                if rec.updated_at_ms >= *ts && out != "unconfirmed" && out != "completed" {
                    *out = live_outcome.to_string();
                }
                *ts = (*ts).max(rec.updated_at_ms);
                *rid = rec.relay_id.clone();
            })
            .or_insert_with(|| {
                (
                    live_outcome.to_string(),
                    rec.updated_at_ms,
                    rec.relay_id.clone(),
                )
            });

        let map = events_by_inst
            .entry(rec.chain_instance_id.clone())
            .or_default();
        for hop in &rec.hops {
            let ek = format!("{}:{}:hop", rec.chain_instance_id, hop.hop_seq);
            let existing = map.get(&ek);
            let existing_summary = existing.map(|e| e.summary.clone()).unwrap_or_default();
            let existing_outcome = existing.map(|e| e.outcome.as_str());
            let has_later_hop = rec.hops.iter().any(|h| h.hop_seq > hop.hop_seq);
            let outcome = if matches!(existing_outcome, Some("unconfirmed" | "canceled"))
                && !has_later_hop
                && rec.status != "active"
            {
                existing_outcome.unwrap_or("canceled")
            } else if has_later_hop {
                "completed"
            } else if rec.status == "active" && rec.active_hop_seq == hop.hop_seq {
                "in_progress"
            } else if rec.status == "completed" {
                "completed"
            } else if rec.status == "paused_needs_human" {
                "paused"
            } else if rec.status == "cleared" {
                existing_outcome.unwrap_or("canceled")
            } else if hop.handed_off_at_ms.is_some() && hop.paused_reason.is_none() {
                "completed"
            } else {
                "canceled"
            };
            map.insert(
                ek.clone(),
                PersistedHistoryEvent {
                    event_key: ek,
                    event_type: "hop".to_string(),
                    relay_id: rec.relay_id.clone(),
                    hop: hop.hop_seq,
                    role: hop.to_bot.clone(),
                    session_id: hop.to_chat_id.clone(),
                    started_at_ms: hop.dispatched_at_ms,
                    ended_at_ms: hop
                        .handed_off_at_ms
                        .or_else(|| existing.and_then(|e| e.ended_at_ms)),
                    send_started_at_ms: Some(hop.send_started_at_ms),
                    baseline_turn_at_ms: hop.baseline_turn_at_ms,
                    reason: existing.and_then(|e| e.reason.clone()),
                    raw_reason: existing.and_then(|e| e.raw_reason.clone()),
                    outcome: outcome.to_string(),
                    subject: hop.subject.clone(),
                    summary: existing_summary,
                },
            );
            if let Some(ref pr) = hop.paused_reason {
                let pk = format!("{}:{}:pause", rec.chain_instance_id, hop.hop_seq);
                if !map.contains_key(&pk) {
                    let has_next = rec.hops.iter().any(|h| h.hop_seq > hop.hop_seq);
                    map.insert(
                        pk.clone(),
                        PersistedHistoryEvent {
                            event_key: pk,
                            event_type: "pause".to_string(),
                            relay_id: rec.relay_id.clone(),
                            hop: hop.hop_seq,
                            role: "coordinator".to_string(),
                            session_id: rec.root_coordinator_session_id.clone(),
                            started_at_ms: hop.handed_off_at_ms.unwrap_or(hop.dispatched_at_ms),
                            ended_at_ms: has_next.then_some(rec.updated_at_ms),
                            send_started_at_ms: None,
                            baseline_turn_at_ms: None,
                            reason: Some(pr.clone()),
                            raw_reason: Some(pr.clone()),
                            outcome: if has_next { "completed" } else { "paused" }.to_string(),
                            subject: hop.subject.clone(),
                            summary: Vec::new(),
                        },
                    );
                }
            }
        }
        if rec.status == "paused_needs_human" && rec.active_hop_seq > 0 {
            let pk = format!("{}:{}:pause", rec.chain_instance_id, rec.active_hop_seq);
            let reason = rec
                .terminal_reason
                .clone()
                .unwrap_or_else(|| "other".to_string());
            map.entry(pk.clone())
                .or_insert_with(|| PersistedHistoryEvent {
                    event_key: pk,
                    event_type: "pause".to_string(),
                    relay_id: rec.relay_id.clone(),
                    hop: rec.active_hop_seq,
                    role: "coordinator".to_string(),
                    session_id: rec.root_coordinator_session_id.clone(),
                    started_at_ms: rec.updated_at_ms,
                    ended_at_ms: None,
                    send_started_at_ms: None,
                    baseline_turn_at_ms: None,
                    reason: Some(reason.clone()),
                    raw_reason: Some(reason),
                    outcome: "paused".to_string(),
                    subject: rec.issue.clone(),
                    summary: Vec::new(),
                });
        }
    }
    MergedInstData {
        events_by_inst,
        inst_meta,
        live_by_inst,
    }
}

fn sanitized_persisted_summary(raw: &[String]) -> Vec<String> {
    raw.iter()
        .map(|b| sanitize_single_line(b, 160))
        .filter(|b| !b.is_empty())
        .collect()
}

fn is_non_placeholder_summary(cleaned: &[String], subject: &str) -> bool {
    if cleaned.is_empty() {
        return false;
    }
    let subj = sanitize_single_line(subject, 160);
    !(cleaned.len() == 1 && cleaned[0] == subj)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect_relay_entries(
    merged: &MergedInstData<'_>,
    bucket: &InstanceBucket,
    opts: &SnapshotOptions,
    wd: &WatchdogAlertIndex,
    root_ref: Option<&str>,
    worktree_hint: Option<&str>,
    entries: &mut Vec<TimelineEntry>,
) -> (bool, bool) {
    let mut has_shipper_relay_hop = false;
    let mut has_active_delivering = false;
    for (inst, ev_map) in &merged.events_by_inst {
        let live_opt = merged.live_by_inst.get(inst).copied();
        let pending_dispatch = live_opt.and_then(|r| {
            r.pending_op.as_ref().filter(|p| {
                matches!(
                    p.op_kind.as_str(),
                    "dispatch_automation_new" | "dispatch_agent_send"
                )
            })
        });
        let pending_terminal_notice = live_opt.is_some_and(|r| {
            r.pending_op
                .as_ref()
                .is_some_and(|p| matches!(p.op_kind.as_str(), "pause_notice" | "complete_notice"))
        });
        let mut sorted_evs: Vec<&PersistedHistoryEvent> = ev_map.values().collect();
        sorted_evs.sort_by_key(|e| {
            let rk = match e.event_type.as_str() {
                "hop" => 0u8,
                "pause" => 1u8,
                _ => 2u8,
            };
            (e.hop, rk, e.started_at_ms)
        });
        for ev in sorted_evs {
            if ev.event_type == "hop" {
                if ev.role == "shipper" {
                    has_shipper_relay_hop = true;
                }
                let is_active_live = live_opt.is_some_and(|r| {
                    r.status == "active" && r.active_hop_seq == ev.hop && pending_dispatch.is_none()
                });
                let is_alert = is_active_live
                    && wd.has_active_relay_hop_alert(&ev.relay_id, inst, ev.hop, &ev.session_id);
                let is_trans =
                    pending_terminal_notice && live_opt.is_some_and(|r| r.active_hop_seq == ev.hop);
                let (state, badge_text, badge_tone) = if is_alert {
                    ("alert", "异常告警", "danger")
                } else if is_active_live || is_trans {
                    ("in_progress", "执行中", "accent")
                } else if ev.outcome == "unconfirmed" {
                    ("unconfirmed", "未确认", "warning")
                } else if ev.outcome == "canceled" {
                    ("canceled", "已取消", "neutral")
                } else {
                    ("completed", "已完成", "success")
                };
                let persisted = sanitized_persisted_summary(&ev.summary);
                let mut bullets = if ev.role == "shipper" {
                    // F16: same-chain shipper relay hops NEVER read single-step bots/shipper/reports/
                    persisted
                } else if !is_active_live
                    && !is_trans
                    && is_non_placeholder_summary(&persisted, &ev.subject)
                {
                    // A1: prefer persisted non-empty non-placeholder summary on closed relay hops
                    persisted
                } else {
                    let from_disk = extract_role_summary(
                        &opts.staging_root,
                        &opts.cloud_root,
                        &opts.orca_bots_dir,
                        &bucket.project_slug,
                        &bucket.issue,
                        &ev.role,
                        &ev.subject,
                    );
                    if !from_disk.is_empty() {
                        from_disk
                    } else {
                        persisted
                    }
                };
                if bullets.is_empty() {
                    bullets.push(sanitize_single_line(&ev.subject, 160));
                }
                let hop_node_id = format!("relay:{inst}:hop:{}", ev.hop);
                let eff_hop_reason = ev.reason.clone().or_else(|| ev.raw_reason.clone());
                let hop_sid =
                    is_valid_uuid(&ev.session_id).then(|| ev.session_id.to_ascii_lowercase());
                entries.push(TimelineEntry {
                    sort_ts: ev.started_at_ms,
                    kind_rank: 0,
                    hop_seq: ev.hop,
                    orch_seq: 0,
                    ctx: NodeEnrichContext {
                        node_id: hop_node_id.clone(),
                        session_id: hop_sid,
                        subject: ev.subject.clone(),
                        reason: eff_hop_reason,
                        outcome: Some(ev.outcome.clone()),
                        request_message_id: None,
                        send_started_at_ms: ev.send_started_at_ms.or(Some(ev.started_at_ms)),
                        baseline_turn_at_ms: ev.baseline_turn_at_ms,
                        has_trusted_window: true,
                        persisted_summary: ev.summary.clone(),
                        is_active_live,
                        is_trans,
                    },
                    node: WorkflowNodeV1 {
                        node_id: hop_node_id,
                        step_number: 0,
                        kind: "relay_bot".to_string(),
                        role: ev.role.clone(),
                        title: String::new(),
                        subtitle: String::new(),
                        state: state.to_string(),
                        status_color: String::new(),
                        is_current: false,
                        badge_text: badge_text.to_string(),
                        badge_tone: badge_tone.to_string(),
                        default_expanded: false,
                        started_at_ms: ev.started_at_ms,
                        ended_at_ms: ev.ended_at_ms,
                        duration_ms: ev.ended_at_ms.map(|e| e.saturating_sub(ev.started_at_ms)),
                        progress_rounds: Vec::new(),
                        conclusion: None,
                        diff_stats: None,
                        summary_bullets: bullets,
                        jump_target: bot_jump(&ev.role, &ev.session_id),
                    },
                });
            } else if ev.event_type == "pause" {
                let superseded = pending_dispatch.is_some();
                let is_open = ev.ended_at_ms.is_none()
                    && !superseded
                    && live_opt.is_some_and(|r| {
                        r.status == "paused_needs_human" && r.active_hop_seq == ev.hop
                    });
                let eff_reason = ev
                    .reason
                    .as_deref()
                    .or(ev.raw_reason.as_deref())
                    .unwrap_or("other");
                let (title, state, badge_text, badge_tone) = pause_reason_meta(eff_reason, is_open);
                let ended = ev.ended_at_ms.or_else(|| {
                    superseded
                        .then(|| pending_dispatch.map(|p| p.started_at_ms))
                        .flatten()
                });
                let pause_node_id = format!("main:pause:{inst}:{}", ev.hop);
                let eff_state =
                    if !is_open && matches!(ev.outcome.as_str(), "canceled" | "unconfirmed") {
                        ev.outcome.as_str()
                    } else {
                        state
                    };
                entries.push(TimelineEntry {
                    sort_ts: ev.started_at_ms,
                    kind_rank: 1,
                    hop_seq: ev.hop,
                    orch_seq: 0,
                    ctx: NodeEnrichContext {
                        node_id: pause_node_id.clone(),
                        session_id: root_ref.map(str::to_string),
                        subject: ev.subject.clone(),
                        reason: Some(eff_reason.to_string()),
                        outcome: Some(ev.outcome.clone()),
                        request_message_id: None,
                        send_started_at_ms: Some(ev.started_at_ms),
                        baseline_turn_at_ms: None,
                        has_trusted_window: true,
                        persisted_summary: Vec::new(),
                        is_active_live: is_open,
                        is_trans: false,
                    },
                    node: WorkflowNodeV1 {
                        node_id: pause_node_id,
                        step_number: 0,
                        kind: "main_session".to_string(),
                        role: "coordinator".to_string(),
                        title: title.to_string(),
                        subtitle: String::new(),
                        state: eff_state.to_string(),
                        status_color: String::new(),
                        is_current: false,
                        badge_text: badge_text.to_string(),
                        badge_tone: badge_tone.to_string(),
                        default_expanded: false,
                        started_at_ms: ev.started_at_ms,
                        ended_at_ms: ended,
                        duration_ms: ended.map(|e| e.saturating_sub(ev.started_at_ms)),
                        progress_rounds: Vec::new(),
                        conclusion: None,
                        diff_stats: None,
                        // Isolate legacy history pause summaries so old receipts never bleed to panel
                        summary_bullets: Vec::new(),
                        jump_target: main_jump(root_ref, worktree_hint),
                    },
                });
            }
        }
        if let Some(pend) = pending_dispatch {
            has_active_delivering = true;
            let to_bot = pend.to_bot.as_deref().unwrap_or("bot");
            let pend_node_id = format!("relay:{inst}:pending:{}", pend.expected_hop_seq);
            let pend_sid = pend
                .target_chat_id
                .as_deref()
                .filter(|s| is_valid_uuid(s))
                .map(str::to_ascii_lowercase);
            entries.push(TimelineEntry {
                sort_ts: pend.started_at_ms,
                kind_rank: 2,
                hop_seq: pend.expected_hop_seq,
                orch_seq: 0,
                ctx: NodeEnrichContext {
                    node_id: pend_node_id.clone(),
                    session_id: pend_sid,
                    subject: pend.subject.clone(),
                    reason: None,
                    outcome: None,
                    request_message_id: None,
                    send_started_at_ms: Some(pend.started_at_ms),
                    baseline_turn_at_ms: None,
                    has_trusted_window: true,
                    persisted_summary: Vec::new(),
                    is_active_live: true,
                    is_trans: false,
                },
                node: WorkflowNodeV1 {
                    node_id: pend_node_id,
                    step_number: 0,
                    kind: "relay_bot".to_string(),
                    role: to_bot.to_string(),
                    title: String::new(),
                    subtitle: String::new(),
                    state: "delivering".to_string(),
                    status_color: String::new(),
                    is_current: false,
                    badge_text: "投递中".to_string(),
                    badge_tone: "accent".to_string(),
                    default_expanded: false,
                    started_at_ms: pend.started_at_ms,
                    ended_at_ms: None,
                    duration_ms: None,
                    progress_rounds: Vec::new(),
                    conclusion: None,
                    diff_stats: None,
                    summary_bullets: vec![sanitize_single_line(&pend.subject, 160)],
                    jump_target: pend
                        .target_chat_id
                        .as_deref()
                        .and_then(|sid| bot_jump(to_bot, sid)),
                },
            });
        }
    }
    (has_shipper_relay_hop, has_active_delivering)
}
