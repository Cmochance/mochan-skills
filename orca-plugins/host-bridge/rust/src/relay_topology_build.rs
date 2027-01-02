//! Per-instance timeline synthesis orchestrating single-step, relay, and coordinator nodes.

#[path = "relay_topology_nodes.rs"]
mod nodes;

use std::collections::BTreeSet;

use nodes::{bot_jump, collect_relay_entries, main_jump, merge_inst_events, pause_reason_meta};

use super::sources::{
    LiveRelayRecord, PersistedHistorySegment, SingleStepRequest, WatchdogAlertIndex,
};
use super::{
    ActiveStreamTargetV1, SnapshotOptions, WorkflowDetailV1, WorkflowInstanceOptionV1,
    WorkflowNodeV1,
};
use crate::relay_focus::{FocusContext, normalize_name};
use crate::relay_journal_facts::{NodeEnrichContext, compute_session_lower_bounds};
use crate::relay_redact::sanitize_single_line;
use crate::relay_stage::{StageNodeInput, resolve_workflow_stage_titles};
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
    pub node_contexts: Vec<NodeEnrichContext>,
}

pub(super) struct TimelineEntry {
    pub sort_ts: u64,
    pub kind_rank: u8,
    pub hop_seq: u32,
    pub orch_seq: i64,
    pub ctx: NodeEnrichContext,
    pub node: WorkflowNodeV1,
}

fn state_to_status_color(state: &str) -> &'static str {
    match state {
        "completed" => "green",
        "in_progress" | "delivering" => "blue",
        "waiting_human" | "unconfirmed" => "orange",
        "alert" => "red",
        _ => "neutral",
    }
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
        .max_by_key(|(inst, (_out, ts, _))| {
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
            (live_pri, *ts)
        })
        .map(|(k, _)| k.clone());

    let mut entries: Vec<TimelineEntry> = Vec::new();
    let mut completed_architect: Option<(String, u64)> = None;
    let mut completed_single_shipper_end: Option<u64> = None;
    let mut has_any_single_shipper = false;

    for req in &bucket.single_steps {
        let is_alert = req.is_open && wd.has_open_request_alert(&req.message_id);
        let (state, badge_text, badge_tone) = if is_alert {
            ("alert", "异常告警", "danger")
        } else if req.is_open {
            ("in_progress", "执行中", "accent")
        } else {
            ("completed", "已完成", "success")
        };
        let node_id = format!("orch:{}", req.message_id);
        if !req.is_open && req.bot_name == "architect" {
            completed_architect = Some((
                node_id.clone(),
                req.ended_at_ms.unwrap_or(req.created_at_ms),
            ));
        }
        if req.bot_name == "shipper" {
            has_any_single_shipper = true;
            if !req.is_open {
                completed_single_shipper_end = Some(req.ended_at_ms.unwrap_or(req.created_at_ms));
            }
        }
        let mut bullets = extract_role_summary(
            &opts.staging_root,
            &opts.cloud_root,
            &opts.orca_bots_dir,
            &bucket.project_slug,
            &bucket.issue,
            &req.bot_name,
            &req.subject,
        );
        if bullets.is_empty() {
            bullets.push(sanitize_single_line(&req.subject, 160));
        }
        entries.push(TimelineEntry {
            sort_ts: req.created_at_ms,
            kind_rank: 0,
            hop_seq: 0,
            orch_seq: req.sequence,
            ctx: NodeEnrichContext {
                node_id: node_id.clone(),
                session_id: req.to_chat_id.clone(),
                subject: req.subject.clone(),
                reason: None,
                outcome: None,
                request_message_id: Some(req.message_id.clone()),
                send_started_at_ms: Some(req.created_at_ms),
                baseline_turn_at_ms: None,
                has_trusted_window: true,
                persisted_summary: Vec::new(),
                is_active_live: req.is_open,
                is_trans: false,
            },
            node: WorkflowNodeV1 {
                node_id,
                step_number: 0,
                kind: "single_bot".to_string(),
                role: req.bot_name.clone(),
                title: String::new(),
                subtitle: String::new(),
                state: state.to_string(),
                status_color: state_to_status_color(state).to_string(),
                is_current: false,
                badge_text: badge_text.to_string(),
                badge_tone: badge_tone.to_string(),
                default_expanded: false,
                started_at_ms: req.created_at_ms,
                ended_at_ms: req.ended_at_ms,
                duration_ms: req.ended_at_ms.map(|e| e.saturating_sub(req.created_at_ms)),
                progress_rounds: Vec::new(),
                conclusion: None,
                diff_stats: None,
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
        &mut entries,
    );

    if let Some((ref arch_node_id, arch_end)) = completed_architect {
        let next_start = entries
            .iter()
            .filter(|e| e.node.node_id != *arch_node_id && e.sort_ts >= arch_end)
            .map(|e| e.sort_ts)
            .min();
        let is_open = next_start.is_none();
        let bullets = bucket
            .ledger
            .as_ref()
            .map(|l| l.stage1_bullets.clone())
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| vec!["方案讨论与实施路线确认".to_string()]);
        let pr_state = if is_open {
            "waiting_human"
        } else {
            "completed"
        };
        entries.push(TimelineEntry {
            sort_ts: arch_end,
            kind_rank: 1,
            hop_seq: 0,
            orch_seq: i64::MAX,
            ctx: NodeEnrichContext {
                node_id: "main:post_research".to_string(),
                session_id: root_ref.map(str::to_string),
                subject: String::new(),
                reason: None,
                outcome: None,
                request_message_id: None,
                send_started_at_ms: Some(arch_end),
                baseline_turn_at_ms: None,
                has_trusted_window: true,
                persisted_summary: Vec::new(),
                is_active_live: is_open,
                is_trans: false,
            },
            node: WorkflowNodeV1 {
                node_id: "main:post_research".to_string(),
                step_number: 0,
                kind: "main_session".to_string(),
                role: "coordinator".to_string(),
                title: String::new(),
                subtitle: String::new(),
                state: pr_state.to_string(),
                status_color: state_to_status_color(pr_state).to_string(),
                is_current: false,
                badge_text: if is_open { "待拍板" } else { "已拍板" }.to_string(),
                badge_tone: if is_open { "warning" } else { "success" }.to_string(),
                default_expanded: false,
                started_at_ms: arch_end,
                ended_at_ms: next_start,
                duration_ms: next_start.map(|e| e.saturating_sub(arch_end)),
                progress_rounds: Vec::new(),
                conclusion: None,
                diff_stats: None,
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
                let ss_node_id = format!(
                    "main:shipper_single:{}",
                    rep.status_code.to_ascii_lowercase()
                );
                entries.push(TimelineEntry {
                    sort_ts: ship_end + 1,
                    kind_rank: 1,
                    hop_seq: 0,
                    orch_seq: i64::MAX,
                    ctx: NodeEnrichContext {
                        node_id: ss_node_id.clone(),
                        session_id: root_ref.map(str::to_string),
                        subject: String::new(),
                        reason: Some(rk.to_string()),
                        outcome: None,
                        request_message_id: None,
                        send_started_at_ms: Some(ship_end + 1),
                        baseline_turn_at_ms: None,
                        has_trusted_window: true,
                        persisted_summary: Vec::new(),
                        is_active_live: true,
                        is_trans: false,
                    },
                    node: WorkflowNodeV1 {
                        node_id: ss_node_id,
                        step_number: 0,
                        kind: "main_session".to_string(),
                        role: "coordinator".to_string(),
                        title: title.to_string(),
                        subtitle: String::new(),
                        state: state.to_string(),
                        status_color: state_to_status_color(state).to_string(),
                        is_current: false,
                        badge_text: badge_text.to_string(),
                        badge_tone: badge_tone.to_string(),
                        default_expanded: false,
                        started_at_ms: ship_end + 1,
                        ended_at_ms: None,
                        duration_ms: None,
                        progress_rounds: Vec::new(),
                        conclusion: None,
                        diff_stats: None,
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
        && !has_any_single_shipper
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
            ctx: NodeEnrichContext {
                node_id: "main:post_review".to_string(),
                session_id: root_ref.map(str::to_string),
                subject: String::new(),
                reason: None,
                outcome: None,
                request_message_id: None,
                send_started_at_ms: Some(live.updated_at_ms + 1),
                baseline_turn_at_ms: None,
                has_trusted_window: true,
                persisted_summary: Vec::new(),
                is_active_live: true,
                is_trans: false,
            },
            node: WorkflowNodeV1 {
                node_id: "main:post_review".to_string(),
                step_number: 0,
                kind: "main_session".to_string(),
                role: "coordinator".to_string(),
                title: String::new(),
                subtitle: String::new(),
                state: "waiting_human".to_string(),
                status_color: state_to_status_color("waiting_human").to_string(),
                is_current: false,
                badge_text: "待派发版".to_string(),
                badge_tone: "accent".to_string(),
                default_expanded: false,
                started_at_ms: live.updated_at_ms + 1,
                ended_at_ms: None,
                duration_ms: None,
                progress_rounds: Vec::new(),
                conclusion: None,
                diff_stats: None,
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
    let kickoff_state = if kickoff_open {
        "waiting_human"
    } else {
        "completed"
    };
    let mut nodes: Vec<WorkflowNodeV1> = Vec::with_capacity(entries.len() + 1);
    let mut node_contexts: Vec<NodeEnrichContext> = Vec::with_capacity(entries.len() + 1);
    nodes.push(WorkflowNodeV1 {
        node_id: "main:kickoff".to_string(),
        step_number: 1,
        kind: "main_session".to_string(),
        role: "coordinator".to_string(),
        title: String::new(),
        subtitle: String::new(),
        state: kickoff_state.to_string(),
        status_color: state_to_status_color(kickoff_state).to_string(),
        is_current: false,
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
        progress_rounds: Vec::new(),
        conclusion: None,
        diff_stats: None,
        summary_bullets: kickoff_bullets,
        jump_target: main_jump(root_ref, worktree_hint.as_deref()),
    });
    node_contexts.push(NodeEnrichContext {
        node_id: "main:kickoff".to_string(),
        session_id: root_ref.map(str::to_string),
        subject: String::new(),
        reason: None,
        outcome: None,
        request_message_id: None,
        send_started_at_ms: None,
        baseline_turn_at_ms: None,
        has_trusted_window: false,
        persisted_summary: Vec::new(),
        is_active_live: kickoff_open,
        is_trans: false,
    });

    for e in entries {
        node_contexts.push(e.ctx);
        nodes.push(e.node);
    }
    for (idx, n) in nodes.iter_mut().enumerate() {
        n.step_number = idx + 1;
        n.subtitle.clear();
        n.status_color = state_to_status_color(&n.state).to_string();
    }

    // Resolve deterministic "<Bot/主会话> · <具体流程名>" titles before instance selection.
    let stage_inputs: Vec<StageNodeInput<'_>> = nodes
        .iter()
        .zip(node_contexts.iter())
        .map(|(n, c)| StageNodeInput {
            node_id: &n.node_id,
            kind: &n.kind,
            role: &n.role,
            subject: &c.subject,
            reason: c.reason.as_deref(),
        })
        .collect();
    let resolved_titles = resolve_workflow_stage_titles(&stage_inputs);
    for (n, title) in nodes.iter_mut().zip(resolved_titles) {
        n.title = title;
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
    let frontier_idx = if !is_terminal {
        nodes
            .iter()
            .rposition(|n| !matches!(n.state.as_str(), "completed" | "canceled" | "unconfirmed"))
    } else {
        None
    };
    if let Some(fidx) = frontier_idx {
        nodes[fidx].is_current = true;
        nodes[fidx].default_expanded = true;
    }

    let active_stream_target = if let Some(fidx) = frontier_idx {
        let fnode = &nodes[fidx];
        let fctx = &node_contexts[fidx];
        let eligible = fctx.has_trusted_window
            && ((fnode.kind != "main_session"
                && matches!(fnode.state.as_str(), "in_progress" | "alert"))
                || (fnode.kind == "main_session"
                    && matches!(
                        fnode.state.as_str(),
                        "waiting_human" | "in_progress" | "alert"
                    )));
        if eligible && let Some(ref jt) = fnode.jump_target {
            let session_bounds = compute_session_lower_bounds(&nodes, &node_contexts);
            let lower_ms = fctx
                .has_trusted_window
                .then(|| {
                    session_bounds
                        .get(&jt.session_id.to_ascii_lowercase())
                        .and_then(|grp| grp.iter().find(|&&(i, _)| i == fidx).map(|&(_, l)| l))
                })
                .flatten()
                .unwrap_or(0);
            let baseline_turn_at_ms = if fctx.has_trusted_window && lower_ms > 0 {
                let floor_base = lower_ms.saturating_sub(1);
                Some(
                    fctx.baseline_turn_at_ms
                        .map_or(floor_base, |b| b.max(floor_base)),
                )
            } else {
                fctx.baseline_turn_at_ms
            };
            Some(ActiveStreamTargetV1 {
                node_id: fnode.node_id.clone(),
                session_id: jt.session_id.clone(),
                bot: fnode.role.clone(),
                send_started_at_ms: fctx.send_started_at_ms.or(Some(fnode.started_at_ms)),
                baseline_turn_at_ms,
            })
        } else {
            None
        }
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
        .map(|n| n.title.clone())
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
        node_contexts,
    }
}
