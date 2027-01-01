//! Per-instance timeline synthesis orchestrating single-step, relay, and coordinator nodes.

#[path = "relay_topology_nodes.rs"]
mod nodes;

use std::collections::{BTreeMap, BTreeSet};

use nodes::{
    bot_jump, collect_relay_entries, main_jump, merge_inst_events, pause_reason_meta,
    role_display_name,
};

use super::sources::{
    LiveRelayRecord, PersistedHistorySegment, SingleStepRequest, WatchdogAlertIndex,
};
use super::{
    ActiveStreamTargetV1, SnapshotOptions, WorkflowDetailV1, WorkflowInstanceOptionV1,
    WorkflowNodeV1,
};
use crate::relay_focus::{FocusContext, normalize_name};
use crate::relay_redact::sanitize_single_line;
use crate::relay_summary::{LedgerInfo, extract_role_summary, read_single_step_shipper_report};

#[derive(Debug, Default)]
pub(super) struct InstanceBucket {
    pub project_slug: String,
    pub issue: String,
    pub branch: Option<String>,
    pub root_session_id: Option<String>,
    pub live_relays: Vec<LiveRelayRecord>,
    pub history_segments: Vec<PersistedHistorySegment>,
    pub single_steps: Vec<SingleStepRequest>,
    pub ledger: Option<LedgerInfo>,
    pub member_sessions: BTreeSet<String>,
}

pub(super) struct BuiltInstance {
    pub option: WorkflowInstanceOptionV1,
    pub detail: WorkflowDetailV1,
    pub member_sessions: BTreeSet<String>,
}

pub(super) struct TimelineEntry {
    pub sort_ts: u64,
    pub kind_rank: u8,
    pub hop_seq: u32,
    pub orch_seq: i64,
    pub send_started_at_ms: Option<u64>,
    pub baseline_turn_at_ms: Option<u64>,
    pub node: WorkflowNodeV1,
}

pub(super) fn build_instance(
    key: String,
    bucket: &InstanceBucket,
    opts: &SnapshotOptions,
    focus: &FocusContext,
    wd: &WatchdogAlertIndex,
) -> BuiltInstance {
    let worktree_hint = focus
        .project_worktrees
        .get(&normalize_name(&bucket.project_slug))
        .cloned();
    let root_ref = bucket.root_session_id.as_deref();
    let merged = merge_inst_events(bucket);

    let latest_inst: Option<String> = merged
        .inst_meta
        .iter()
        .max_by_key(|(inst, (out, ts, _))| {
            let live_pri = merged
                .live_by_inst
                .get(*inst)
                .map(|r| {
                    if r.pending_op.is_some() || r.status == "active" {
                        2u8
                    } else if r.status == "paused_needs_human" {
                        1u8
                    } else {
                        0u8
                    }
                })
                .unwrap_or(0);
            let active_pri = u8::from(matches!(out.as_str(), "active" | "paused"));
            (live_pri, active_pri, *ts)
        })
        .map(|(k, _)| k.clone());

    let mut entries: Vec<TimelineEntry> = Vec::new();
    let mut role_round_counts: BTreeMap<String, u32> = BTreeMap::new();
    let mut has_completed_architect_end: Option<u64> = None;
    let mut completed_single_shipper_end: Option<u64> = None;

    for req in &bucket.single_steps {
        let round = role_round_counts
            .entry(req.bot_name.clone())
            .and_modify(|c| *c += 1)
            .or_insert(1);
        let is_alert = req.is_open && wd.has_open_request_alert(&req.message_id);
        let (state, badge_text, badge_tone) = if is_alert {
            ("alert", "异常告警", "danger")
        } else if req.is_open {
            ("in_progress", "执行中", "accent")
        } else {
            ("completed", "已完成", "success")
        };
        if !req.is_open && req.bot_name == "architect" {
            has_completed_architect_end = Some(req.ended_at_ms.unwrap_or(req.created_at_ms));
        }
        if !req.is_open && req.bot_name == "shipper" {
            completed_single_shipper_end = Some(req.ended_at_ms.unwrap_or(req.created_at_ms));
        }
        let mut bullets = extract_role_summary(
            &opts.staging_root,
            &opts.cloud_root,
            &opts.orca_bots_dir,
            &bucket.project_slug,
            &bucket.issue,
            &req.bot_name,
            *round,
        );
        if bullets.is_empty() {
            bullets.push(sanitize_single_line(&req.subject, 160));
        }
        entries.push(TimelineEntry {
            sort_ts: req.created_at_ms,
            kind_rank: 0,
            hop_seq: 0,
            orch_seq: req.sequence,
            send_started_at_ms: Some(req.created_at_ms),
            baseline_turn_at_ms: None,
            node: WorkflowNodeV1 {
                node_id: format!("orch:{}", req.message_id),
                step_number: 0,
                kind: "single_bot".to_string(),
                role: req.bot_name.clone(),
                title: format!("{} · 单步任务", role_display_name(&req.bot_name)),
                subtitle: sanitize_single_line(&req.subject, 120),
                state: state.to_string(),
                badge_text: badge_text.to_string(),
                badge_tone: badge_tone.to_string(),
                default_expanded: false,
                started_at_ms: req.created_at_ms,
                ended_at_ms: req.ended_at_ms,
                duration_ms: req.ended_at_ms.map(|e| e.saturating_sub(req.created_at_ms)),
                summary_bullets: bullets,
                jump_target: req
                    .to_chat_id
                    .as_deref()
                    .and_then(|sid| bot_jump(&req.bot_name, sid)),
            },
        });
    }

    let (has_shipper_relay_hop, has_active_delivering) = collect_relay_entries(
        &merged,
        bucket,
        opts,
        wd,
        root_ref,
        worktree_hint.as_deref(),
        &mut role_round_counts,
        &mut entries,
    );

    if let Some(arch_end) = has_completed_architect_end {
        let next_start = entries
            .iter()
            .filter(|e| e.sort_ts > arch_end)
            .map(|e| e.sort_ts)
            .min();
        let is_open = next_start.is_none();
        let bullets = bucket
            .ledger
            .as_ref()
            .map(|l| l.stage1_bullets.clone())
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| vec!["方案讨论与实施路线确认".to_string()]);
        entries.push(TimelineEntry {
            sort_ts: arch_end,
            kind_rank: 1,
            hop_seq: 0,
            orch_seq: i64::MAX,
            send_started_at_ms: None,
            baseline_turn_at_ms: None,
            node: WorkflowNodeV1 {
                node_id: "main:post_research".to_string(),
                step_number: 0,
                kind: "main_session".to_string(),
                role: "coordinator".to_string(),
                title: "主会话 · 方案讨论与路线拍板".to_string(),
                subtitle: if is_open {
                    "等待你在主窗口确认方案"
                } else {
                    "已完成阶段拍板并派发下一环节"
                }
                .to_string(),
                state: if is_open {
                    "waiting_human"
                } else {
                    "completed"
                }
                .to_string(),
                badge_text: if is_open { "待拍板" } else { "已拍板" }.to_string(),
                badge_tone: if is_open { "warning" } else { "success" }.to_string(),
                default_expanded: false,
                started_at_ms: arch_end,
                ended_at_ms: next_start,
                duration_ms: next_start.map(|e| e.saturating_sub(arch_end)),
                summary_bullets: bullets,
                jump_target: main_jump(root_ref, worktree_hint.as_deref()),
            },
        });
    }

    let mut single_shipper_merged = false;
    if let Some(ship_end) = completed_single_shipper_end
        && !has_shipper_relay_hop
        && let Some(rep) = read_single_step_shipper_report(&opts.orca_bots_dir, &bucket.issue)
    {
        match rep.status_code.as_str() {
            "MERGED_AND_CLOSED" => single_shipper_merged = true,
            "READY" | "INSTALLED_PENDING_ACCEPTANCE" | "BLOCKED" => {
                let rk = match rep.status_code.as_str() {
                    "READY" => "pr_ready_for_merge",
                    "INSTALLED_PENDING_ACCEPTANCE" => "installed_pending_acceptance",
                    _ => "blocked",
                };
                let (title, state, badge_text, badge_tone) = pause_reason_meta(rk, true);
                entries.push(TimelineEntry {
                    sort_ts: ship_end + 1,
                    kind_rank: 1,
                    hop_seq: 0,
                    orch_seq: i64::MAX,
                    send_started_at_ms: None,
                    baseline_turn_at_ms: None,
                    node: WorkflowNodeV1 {
                        node_id: format!(
                            "main:shipper_single:{}",
                            rep.status_code.to_ascii_lowercase()
                        ),
                        step_number: 0,
                        kind: "main_session".to_string(),
                        role: "coordinator".to_string(),
                        title: title.to_string(),
                        subtitle: rep
                            .bullets
                            .first()
                            .cloned()
                            .unwrap_or_else(|| "单步发版回报等待确认".to_string()),
                        state: state.to_string(),
                        badge_text: badge_text.to_string(),
                        badge_tone: badge_tone.to_string(),
                        default_expanded: false,
                        started_at_ms: ship_end + 1,
                        ended_at_ms: None,
                        duration_ms: None,
                        summary_bullets: rep.bullets,
                        jump_target: main_jump(root_ref, worktree_hint.as_deref()),
                    },
                });
            }
            _ => {}
        }
    }

    let cloud_archived = bucket.ledger.as_ref().is_some_and(|l| l.from_cloud);
    if !has_shipper_relay_hop
        && completed_single_shipper_end.is_none()
        && !cloud_archived
        && let Some(ref li) = latest_inst
        && let Some(live) = merged.live_by_inst.get(li)
        && live.status == "completed"
        && live.active_bot != "shipper"
    {
        entries.push(TimelineEntry {
            sort_ts: live.updated_at_ms + 1,
            kind_rank: 1,
            hop_seq: live.active_hop_seq,
            orch_seq: 0,
            send_started_at_ms: None,
            baseline_turn_at_ms: None,
            node: WorkflowNodeV1 {
                node_id: "main:post_review".to_string(),
                step_number: 0,
                kind: "main_session".to_string(),
                role: "coordinator".to_string(),
                title: "主会话 · 审查通过待派发版".to_string(),
                subtitle: "可在主会话触发发版收尾".to_string(),
                state: "waiting_human".to_string(),
                badge_text: "待派发版".to_string(),
                badge_tone: "accent".to_string(),
                default_expanded: false,
                started_at_ms: live.updated_at_ms + 1,
                ended_at_ms: None,
                duration_ms: None,
                summary_bullets: vec!["审查闭环已完成，等待主会话派发 shipper".to_string()],
                jump_target: main_jump(root_ref, worktree_hint.as_deref()),
            },
        });
    }

    entries.sort_by_key(|e| (e.sort_ts, e.kind_rank, e.hop_seq, e.orch_seq));

    let earliest_ts = entries
        .first()
        .map(|e| e.sort_ts)
        .or_else(|| bucket.ledger.as_ref().and_then(|l| l.created_at_ms))
        .unwrap_or(opts.now_ms);
    let kickoff_open = entries.is_empty();
    let kickoff_bullets = bucket
        .ledger
        .as_ref()
        .map(|l| l.stage1_bullets.clone())
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| {
            vec![format!(
                "{} / {} 需求立项与上下文对齐",
                bucket.project_slug, bucket.issue
            )]
        });
    let mut nodes: Vec<WorkflowNodeV1> = Vec::with_capacity(entries.len() + 1);
    nodes.push(WorkflowNodeV1 {
        node_id: "main:kickoff".to_string(),
        step_number: 1,
        kind: "main_session".to_string(),
        role: "coordinator".to_string(),
        title: "主会话 · 需求讨论与立项".to_string(),
        subtitle: if kickoff_open {
            "主会话正在进行立项讨论"
        } else {
            "已启动工作流并派发任务"
        }
        .to_string(),
        state: if kickoff_open {
            "waiting_human"
        } else {
            "completed"
        }
        .to_string(),
        badge_text: if kickoff_open {
            "进行中"
        } else {
            "已立项"
        }
        .to_string(),
        badge_tone: if kickoff_open { "accent" } else { "success" }.to_string(),
        default_expanded: false,
        started_at_ms: earliest_ts,
        ended_at_ms: entries.first().map(|e| e.sort_ts),
        duration_ms: entries
            .first()
            .map(|e| e.sort_ts.saturating_sub(earliest_ts)),
        summary_bullets: kickoff_bullets,
        jump_target: main_jump(root_ref, worktree_hint.as_deref()),
    });

    let mut stream_meta: Vec<(Option<u64>, Option<u64>)> = vec![(None, None)];
    for e in entries {
        stream_meta.push((e.send_started_at_ms, e.baseline_turn_at_ms));
        nodes.push(e.node);
    }
    for (idx, n) in nodes.iter_mut().enumerate() {
        n.step_number = idx + 1;
    }

    let latest_outcome = latest_inst
        .as_deref()
        .and_then(|li| merged.inst_meta.get(li))
        .map(|(out, _, _)| out.as_str());
    let has_in_flight = has_active_delivering
        || nodes.iter().any(|n| {
            matches!(n.state.as_str(), "in_progress" | "delivering")
                || (n.kind != "main_session" && n.state == "alert")
        });
    let has_waiting_main = nodes.last().is_some_and(|n| {
        n.kind == "main_session" && matches!(n.state.as_str(), "waiting_human" | "alert")
    });

    let overall_status = if has_in_flight {
        "active"
    } else if has_waiting_main {
        "waiting_human"
    } else if single_shipper_merged || latest_outcome == Some("completed") {
        "completed"
    } else if latest_outcome == Some("unconfirmed") {
        "unconfirmed"
    } else if latest_outcome == Some("canceled") {
        "canceled"
    } else if cloud_archived {
        "completed"
    } else {
        "waiting_human"
    };

    let is_terminal = matches!(overall_status, "completed" | "canceled" | "unconfirmed");
    if !is_terminal
        && let Some(last) = nodes.last_mut()
        && !matches!(
            last.state.as_str(),
            "completed" | "canceled" | "unconfirmed"
        )
    {
        last.default_expanded = true;
    }

    let active_stream_target = if !is_terminal
        && let Some(last) = nodes.last()
        && last.kind != "main_session"
        && matches!(last.state.as_str(), "in_progress" | "alert")
        && let Some(ref jt) = last.jump_target
    {
        let (send_ms, base_ms) = stream_meta.last().copied().unwrap_or((None, None));
        Some(ActiveStreamTargetV1 {
            node_id: last.node_id.clone(),
            session_id: jt.session_id.clone(),
            bot: last.role.clone(),
            send_started_at_ms: send_ms,
            baseline_turn_at_ms: base_ms,
        })
    } else {
        None
    };

    let updated_at_ms = nodes
        .iter()
        .map(|n| n.ended_at_ms.unwrap_or(n.started_at_ms))
        .max()
        .max(
            latest_inst
                .as_deref()
                .and_then(|li| merged.inst_meta.get(li))
                .map(|(_, ts, _)| *ts),
        )
        .max(bucket.ledger.as_ref().map(|l| l.updated_at_ms))
        .unwrap_or(opts.now_ms);
    let hop_count = nodes.iter().filter(|n| n.kind != "main_session").count();
    let current_label = nodes
        .last()
        .map(|n| format!("{} · {}", n.title, n.badge_text))
        .unwrap_or_else(|| bucket.issue.clone());

    BuiltInstance {
        option: WorkflowInstanceOptionV1 {
            key: key.clone(),
            project_slug: bucket.project_slug.clone(),
            issue: bucket.issue.clone(),
            status: overall_status.to_string(),
            current_label: sanitize_single_line(&current_label, 80),
            hop_count,
            updated_at_ms,
        },
        detail: WorkflowDetailV1 {
            key,
            project_slug: bucket.project_slug.clone(),
            issue: bucket.issue.clone(),
            branch: bucket.branch.clone(),
            overall_status: overall_status.to_string(),
            root_session_id: bucket.root_session_id.clone(),
            active_stream_target,
            nodes,
        },
        member_sessions: bucket.member_sessions.clone(),
    }
}
