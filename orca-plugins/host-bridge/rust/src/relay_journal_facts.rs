//! Disjoint turn attribution, fallback resolution, and single-instance read-only
//! journal enrichment for `workflow-relay-probe`.

#[path = "relay_journal_clean.rs"]
mod clean;
#[path = "relay_journal_db.rs"]
mod db;

use std::collections::{BTreeMap, BTreeSet};

use db::{
    DiffBlobKey, JournalRow, ReadonlyTxGuard, load_diff_records_for_keys,
    load_session_journal_metadata, open_readonly_sqlite, query_orchestration_reply,
};
use rusqlite::Connection;
use serde_json::Value;

pub use clean::{
    ProgressRoundV1, RoundInputItem, build_progress_rounds, clean_conclusion_text,
    enforce_snapshot_rounds_budget, node_text_bytes,
};

use crate::relay_journal_diff::{MAX_DIFF_ITEMS_PER_NODE, aggregate_diff_records};
use crate::relay_redact::{sanitize_single_line, truncate_tail_utf8_bytes};
use crate::relay_summary::extract_role_summary;
use crate::relay_topology::{SnapshotOptions, WorkflowDetailV1, WorkflowNodeV1};

pub const MAX_NODE_ROUNDS_BYTES: usize = 24_576;
pub const MAX_SNAPSHOT_ROUNDS_TOTAL_BYTES: usize = 163_840;
pub const MAX_TAIL_ROUNDS_BYTES: usize = 65_536;

#[doc(hidden)]
pub fn reset_diff_blob_lookup_count_for_test() {
    db::reset_diff_blob_lookup_count();
}

#[doc(hidden)]
pub fn diff_blob_lookup_count_for_test() -> usize {
    db::diff_blob_lookup_count()
}

/// Internal non-serializable enrichment metadata kept alongside `BuiltInstance`
/// and NEVER serialized into `WorkflowSnapshotV1`.
#[derive(Debug, Clone)]
pub(crate) struct NodeEnrichContext {
    pub node_id: String,
    pub session_id: Option<String>,
    pub subject: String,
    pub reason: Option<String>,
    pub outcome: Option<String>,
    pub request_message_id: Option<String>,
    pub send_started_at_ms: Option<u64>,
    pub baseline_turn_at_ms: Option<u64>,
    pub has_trusted_window: bool,
    pub persisted_summary: Vec<String>,
    pub is_active_live: bool,
    pub is_trans: bool,
}

/// Computes monotone lower bounds per normalized `session_id` across trusted-window nodes.
/// Shared by both `active_stream_target` baseline alignment and disjoint turn attribution.
pub(crate) fn compute_session_lower_bounds(
    nodes: &[WorkflowNodeV1],
    contexts: &[NodeEnrichContext],
) -> BTreeMap<String, Vec<(usize, u64)>> {
    let mut grouped: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, ctx) in contexts.iter().enumerate() {
        if !ctx.has_trusted_window {
            continue;
        }
        let Some(ref sid) = ctx.session_id else {
            continue;
        };
        if sid.is_empty() {
            continue;
        }
        grouped
            .entry(sid.to_ascii_lowercase())
            .or_default()
            .push(idx);
    }

    let mut out: BTreeMap<String, Vec<(usize, u64)>> = BTreeMap::new();
    for (sid, mut idxs) in grouped {
        idxs.sort_by_key(|&i| {
            let eff = contexts[i]
                .send_started_at_ms
                .unwrap_or(nodes[i].started_at_ms);
            (eff, nodes[i].step_number)
        });
        let mut bounds: Vec<(usize, u64)> = Vec::with_capacity(idxs.len());
        for (k, &idx) in idxs.iter().enumerate() {
            let eff = contexts[idx]
                .send_started_at_ms
                .unwrap_or(nodes[idx].started_at_ms);
            let mut lower = if nodes[idx].kind == "main_session" {
                let mut raw = eff;
                if k > 0 {
                    let prev_idx = idxs[k - 1];
                    raw = raw.max(nodes[prev_idx].ended_at_ms.unwrap_or(eff));
                }
                raw
            } else if k == 0 {
                eff.saturating_sub(5_000)
            } else {
                let prev_idx = idxs[k - 1];
                eff.saturating_sub(2_000)
                    .max(nodes[prev_idx].ended_at_ms.unwrap_or(eff))
            };
            if k > 0 {
                lower = lower.max(bounds[k - 1].1);
            }
            bounds.push((idx, lower));
        }
        out.insert(sid, bounds);
    }
    out
}

fn clean_persisted_lines(lines: &[String]) -> Option<String> {
    (!lines.is_empty())
        .then(|| clean_conclusion_text(&lines.join("\n")))
        .flatten()
}

fn is_non_placeholder(lines: &[String], subject: &str) -> bool {
    let cleaned: Vec<String> = lines
        .iter()
        .map(|s| sanitize_single_line(s, 160))
        .filter(|s| !s.is_empty())
        .collect();
    !(cleaned.is_empty()
        || (cleaned.len() == 1 && cleaned[0] == sanitize_single_line(subject, 160)))
}

fn fallback_node_conclusion(
    node: &WorkflowNodeV1,
    ctx: &NodeEnrichContext,
    detail: &WorkflowDetailV1,
    opts: &SnapshotOptions,
    orch_conn: Option<&Connection>,
) -> Option<String> {
    match node.kind.as_str() {
        "main_session" => {
            if node.node_id == "main:kickoff" {
                return clean_persisted_lines(&node.summary_bullets).or_else(|| {
                    Some(if node.state == "waiting_human" {
                        "正在主会话进行需求讨论与立项。".to_string()
                    } else {
                        "已建立工单上下文并启动工作流。".to_string()
                    })
                });
            }
            if node.node_id.starts_with("main:pause:") {
                let reason = ctx.reason.as_deref().unwrap_or("other");
                if matches!(ctx.outcome.as_deref(), Some("canceled" | "unconfirmed"))
                    || matches!(node.state.as_str(), "canceled" | "unconfirmed")
                {
                    return Some("本次暂停步骤已随工作流清理结束，未找到处理结论。".to_string());
                }
                if matches!(node.state.as_str(), "waiting_human" | "alert") {
                    let msg = match reason {
                        "installed_pending_acceptance" => "等待主会话完成线上真机验收与结果确认。",
                        "pr_ready_for_merge" => "PR 检查已就绪，等待主会话确认合并。",
                        "plan_finalized" => "方案已定稿，等待主会话拍板并派发编码。",
                        "r2_cap_reached" => "已达审查上限，等待主会话兜底收口。",
                        "blocked" => "工作流遇到阻塞，等待主会话排查并恢复。",
                        _ => "等待主会话完成人工拍板与确认。",
                    };
                    return Some(msg.to_string());
                }
                return Some(if reason == "installed_pending_acceptance" {
                    "本次验收步骤已结束，未找到验收结论。".to_string()
                } else {
                    "本次主会话确认步骤已结束，未找到会话记录结论。".to_string()
                });
            }
            clean_persisted_lines(&node.summary_bullets).or_else(|| {
                Some(match node.state.as_str() {
                    "completed" => format!("已完成 {}。", node.title),
                    "alert" => format!("{} 遇到阻塞，等待主会话处理。", node.title),
                    _ => format!("等待主会话处理 {}。", node.title),
                })
            })
        }
        "single_bot" => {
            if let (Some(conn), Some(mid)) = (orch_conn, &ctx.request_message_id)
                && let Some(rep) = query_orchestration_reply(conn, mid)
            {
                return Some(rep);
            }
            let disk = extract_role_summary(
                &opts.staging_root,
                &opts.cloud_root,
                &opts.orca_bots_dir,
                &detail.project_slug,
                &detail.issue,
                &node.role,
                &ctx.subject,
            );
            clean_persisted_lines(&disk).or_else(|| Some(default_bot_sentence(node)))
        }
        _ => {
            if node.role == "shipper" {
                return clean_persisted_lines(&ctx.persisted_summary)
                    .or_else(|| Some(default_bot_sentence(node)));
            }
            if !ctx.is_active_live
                && !ctx.is_trans
                && is_non_placeholder(&ctx.persisted_summary, &ctx.subject)
                && let Some(clean) = clean_persisted_lines(&ctx.persisted_summary)
            {
                return Some(clean);
            }
            let disk = extract_role_summary(
                &opts.staging_root,
                &opts.cloud_root,
                &opts.orca_bots_dir,
                &detail.project_slug,
                &detail.issue,
                &node.role,
                &ctx.subject,
            );
            clean_persisted_lines(&disk)
                .or_else(|| clean_persisted_lines(&ctx.persisted_summary))
                .or_else(|| Some(default_bot_sentence(node)))
        }
    }
}

fn default_bot_sentence(node: &WorkflowNodeV1) -> String {
    match node.state.as_str() {
        "completed" => format!("已完成 {}。", node.title),
        "alert" => format!("{} 执行异常，等待排查。", node.title),
        "delivering" => format!("正在向 {} 投递任务。", node.role),
        _ => format!("正在执行 {}。", node.title),
    }
}

fn collect_row_into_node(
    row: &JournalRow,
    round_inputs: &mut Vec<RoundInputItem>,
    diff_keys: &mut Vec<DiffBlobKey>,
    total_diff_rows: &mut usize,
) {
    match row.kind.as_str() {
        "diff" => {
            *total_diff_rows += 1;
            if diff_keys.len() < MAX_DIFF_ITEMS_PER_NODE {
                let fallback_path = row
                    .body
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let patch = row.body.get("patch");
                let inline_patch = patch
                    .and_then(|p| p.get("head"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let inline_truncated = patch
                    .and_then(|p| p.get("truncated"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                diff_keys.push(DiffBlobKey {
                    epoch: row.epoch.clone(),
                    item_id: row.item_id.clone(),
                    fallback_path,
                    inline_patch,
                    inline_truncated,
                });
            }
        }
        "tool-call" => {
            let name = row
                .body
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string);
            round_inputs.push(RoundInputItem {
                item_id: row.item_id.clone(),
                kind: "tool-call".to_string(),
                role: None,
                text: String::new(),
                tool_name: name,
            });
        }
        "message" => {
            let role = row
                .body
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("assistant");
            if role != "assistant" {
                return;
            }
            let mut assembled = String::new();
            let mut nested_tools: Vec<String> = Vec::new();
            if let Some(blocks) = row.body.get("blocks").and_then(Value::as_array) {
                for b in blocks {
                    let bt = b.get("type").and_then(Value::as_str).unwrap_or("");
                    if bt == "text"
                        && let Some(t) = b.get("text").and_then(Value::as_str)
                    {
                        assembled.push_str(t);
                    } else if bt == "tool-call" {
                        let tn = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                        nested_tools.push(tn.to_string());
                    }
                }
            }
            if let Some(ref d) = row.tail_delta {
                assembled.push_str(d);
            }
            round_inputs.push(RoundInputItem {
                item_id: row.item_id.clone(),
                kind: "message".to_string(),
                role: Some("assistant".to_string()),
                text: assembled,
                tool_name: None,
            });
            for (ti, tn) in nested_tools.into_iter().enumerate() {
                round_inputs.push(RoundInputItem {
                    item_id: format!("{}-tb-{ti}", row.item_id),
                    kind: "tool-call".to_string(),
                    role: None,
                    text: String::new(),
                    tool_name: Some(tn),
                });
            }
        }
        _ => {}
    }
}

pub(crate) fn enrich_active_workflow_from_journals(
    detail: &mut WorkflowDetailV1,
    contexts: &[NodeEnrichContext],
    opts: &SnapshotOptions,
) {
    if detail.nodes.len() != contexts.len()
        || !detail
            .nodes
            .iter()
            .zip(contexts.iter())
            .all(|(n, c)| n.node_id == c.node_id)
    {
        return;
    }
    let session_bounds = compute_session_lower_bounds(&detail.nodes, contexts);
    let journal_conn = open_readonly_sqlite(&opts.orca_data_dir.join("agent-session-domain.db"));

    if let Some(ref conn) = journal_conn {
        for (sid, group) in &session_bounds {
            let Some(_tx) = ReadonlyTxGuard::begin(conn) else {
                continue;
            };
            let rows = load_session_journal_metadata(conn, sid);
            if rows.is_empty() {
                continue;
            }
            let mut claimed_turns: BTreeSet<(String, String)> = BTreeSet::new();
            let mut claimed_items: BTreeSet<(String, String)> = BTreeSet::new();

            for (k, &(node_idx, lower_ms)) in group.iter().enumerate() {
                let next_lower = group.get(k + 1).map(|&(_, nl)| nl);
                let own_end_excl = detail.nodes[node_idx]
                    .ended_at_ms
                    .map(|end| end.saturating_add(5_001));
                let turn_upper_excl = match (next_lower, own_end_excl) {
                    (Some(nl), Some(oe)) => Some(nl.min(oe)),
                    (Some(nl), None) => Some(nl),
                    (None, Some(oe)) => Some(oe),
                    (None, None) => None,
                };
                let base = contexts[node_idx].baseline_turn_at_ms;
                let mut node_turns: BTreeSet<(String, String)> = BTreeSet::new();

                for row in &rows {
                    if row.kind != "turn" {
                        continue;
                    }
                    let tk = (row.epoch.clone(), row.item_id.clone());
                    if !claimed_turns.contains(&tk)
                        && row.turn_at_ms >= lower_ms
                        && turn_upper_excl.is_none_or(|u| row.turn_at_ms < u)
                        && base.is_none_or(|b| row.turn_at_ms > b)
                    {
                        claimed_turns.insert(tk.clone());
                        node_turns.insert(tk);
                    }
                }

                let mut round_inputs = Vec::new();
                let mut diff_keys = Vec::new();
                let mut total_diff_rows = 0usize;

                for row in &rows {
                    if row.kind == "turn" {
                        continue;
                    }
                    let ik = (row.epoch.clone(), row.item_id.clone());
                    if claimed_items.contains(&ik) {
                        continue;
                    }
                    let owned = match row.eff_turn_item_id.as_deref() {
                        Some(tid) => node_turns.contains(&(row.epoch.clone(), tid.to_string())),
                        None => {
                            row.observed_at >= lower_ms
                                && next_lower.is_none_or(|nl| row.observed_at < nl)
                                && detail.nodes[node_idx]
                                    .ended_at_ms
                                    .is_none_or(|end| row.observed_at <= end.saturating_add(30_000))
                                && base.is_none_or(|b| row.observed_at > b)
                        }
                    };
                    if owned {
                        claimed_items.insert(ik);
                        collect_row_into_node(
                            row,
                            &mut round_inputs,
                            &mut diff_keys,
                            &mut total_diff_rows,
                        );
                    }
                }

                let rounds = build_progress_rounds(&round_inputs, MAX_NODE_ROUNDS_BYTES);
                if !rounds.is_empty() {
                    detail.nodes[node_idx].conclusion = rounds.last().map(|r| r.text.clone());
                    detail.nodes[node_idx].progress_rounds = rounds;
                }
                if !diff_keys.is_empty()
                    && let Some(diff_records) = load_diff_records_for_keys(conn, sid, &diff_keys)
                {
                    detail.nodes[node_idx].diff_stats =
                        aggregate_diff_records(&diff_records, total_diff_rows);
                }
            }
        }
    }

    let needs_orch = detail.nodes.iter().enumerate().any(|(i, n)| {
        n.kind == "single_bot"
            && n.progress_rounds.is_empty()
            && contexts[i].request_message_id.is_some()
    });
    let orch_conn = if needs_orch {
        open_readonly_sqlite(&opts.orca_data_dir.join("orchestration.db"))
    } else {
        None
    };

    for (idx, ctx) in contexts.iter().enumerate().take(detail.nodes.len()) {
        if !detail.nodes[idx].progress_rounds.is_empty() {
            continue;
        }
        if let Some(clean) =
            fallback_node_conclusion(&detail.nodes[idx], ctx, detail, opts, orch_conn.as_ref())
        {
            let bounded = truncate_tail_utf8_bytes(&clean, MAX_NODE_ROUNDS_BYTES);
            detail.nodes[idx].conclusion = (!bounded.is_empty()).then_some(bounded);
        }
    }

    // Converge compat summary_bullets uniformly across all nodes before budget trimming
    for node in &mut detail.nodes {
        if !node.progress_rounds.is_empty() || node.node_id.starts_with("main:pause:") {
            node.summary_bullets = node
                .conclusion
                .as_deref()
                .map(|c| sanitize_single_line(c, 160))
                .filter(|s| !s.is_empty())
                .into_iter()
                .collect();
        } else {
            let mut compact: Vec<String> = node
                .summary_bullets
                .iter()
                .map(|b| sanitize_single_line(b, 160))
                .filter(|s| !s.is_empty())
                .take(6)
                .collect();
            if compact.is_empty()
                && let Some(c) = node.conclusion.as_deref()
            {
                let one = sanitize_single_line(c, 160);
                if !one.is_empty() {
                    compact.push(one);
                }
            }
            node.summary_bullets = compact;
        }
    }

    enforce_snapshot_rounds_budget(&mut detail.nodes, MAX_SNAPSHOT_ROUNDS_TOTAL_BYTES);
}
