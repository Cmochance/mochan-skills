//! Full-chain workflow topology synthesis (`WorkflowSnapshotV1`).

#[path = "relay_topology_build.rs"]
mod build;
#[path = "relay_topology_sources.rs"]
mod sources;

use std::collections::BTreeMap;
use std::path::PathBuf;

use build::{BuiltInstance, InstanceBucket, build_instance};
use serde::{Deserialize, Serialize};
pub use sources::parse_utc_timestamp_ms;
use sources::{
    LiveRelayRecord, load_history_segments, load_live_relays, load_single_step_requests,
    load_watchdog_alerts,
};

use crate::relay_focus::{FocusContext, is_valid_uuid, normalize_name, read_focus_context};
use crate::relay_journal_facts::{ProgressRoundV1, enrich_active_workflow_from_journals};
use crate::relay_redact::sanitize_single_line;
use crate::relay_summary::discover_ledgers;

const MAX_INSTANCES: usize = 25;

#[derive(Debug, Clone)]
pub struct SnapshotOptions {
    pub selected_key: Option<String>,
    pub last_auto_key: Option<String>,
    pub orca_data_dir: PathBuf,
    pub orca_bots_dir: PathBuf,
    pub relay_state_dir: PathBuf,
    pub watchdog_state_dir: PathBuf,
    pub staging_root: PathBuf,
    pub cloud_root: PathBuf,
    pub now_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSnapshotV1 {
    pub schema_version: u32,
    pub generated_at_ms: u64,
    pub focus: FocusSummaryV1,
    pub selected_key: Option<String>,
    pub match_tier: String,
    pub instances: Vec<WorkflowInstanceOptionV1>,
    pub active_workflow: Option<WorkflowDetailV1>,
    pub status_bar: StatusBarSummaryV1,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FocusSummaryV1 {
    pub focused_session_id: Option<String>,
    pub active_worktree_id: Option<String>,
    pub project_slug: Option<String>,
    pub is_focused_main_coordinator: bool,
    pub is_focused_bot_home: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowInstanceOptionV1 {
    pub key: String,
    pub project_slug: String,
    pub issue: String,
    pub status: String,
    pub current_label: String,
    pub hop_count: usize,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveStreamTargetV1 {
    pub node_id: String,
    pub session_id: String,
    pub bot: String,
    pub send_started_at_ms: Option<u64>,
    pub baseline_turn_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JumpTargetV1 {
    pub kind: String,
    pub session_id: String,
    pub bot: Option<String>,
    pub worktree_id: Option<String>,
    pub button_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeDiffStatsV1 {
    /// Primary bucket label: "Code" | "Docs" | "Tmp"
    pub category: String,
    pub added_lines: u64,
    pub deleted_lines: u64,
    /// True when diff rows exceeded the 64-item cap or any oversized/corrupt blob was skipped
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breakdown_tooltip: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowNodeV1 {
    pub node_id: String,
    pub step_number: usize,
    pub kind: String,
    pub role: String,
    pub title: String,
    pub subtitle: String,
    pub state: String,
    /// Four-color dot semantics: "green" | "blue" | "orange" | "red" | "neutral"
    pub status_color: String,
    /// True strictly on the single current frontier node while workflow overall_status is non-terminal
    pub is_current: bool,
    pub badge_text: String,
    pub badge_tone: String,
    pub default_expanded: bool,
    pub started_at_ms: u64,
    pub ended_at_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    /// Chronological full-text intermediate & final conclusion rounds for this node (active & completed unified)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub progress_rounds: Vec<ProgressRoundV1>,
    /// Clean final/latest plain-Chinese conclusion text (matches last entry of progress_rounds when non-empty)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_stats: Option<NodeDiffStatsV1>,
    pub summary_bullets: Vec<String>,
    pub jump_target: Option<JumpTargetV1>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowDetailV1 {
    pub key: String,
    pub project_slug: String,
    pub issue: String,
    pub branch: Option<String>,
    pub overall_status: String,
    pub root_session_id: Option<String>,
    pub active_stream_target: Option<ActiveStreamTargetV1>,
    pub nodes: Vec<WorkflowNodeV1>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusBarSummaryV1 {
    pub visible: bool,
    pub text: String,
    pub tone: String,
    pub tooltip: String,
}

fn infer_project_from_relay(rec: &LiveRelayRecord) -> String {
    if let Some(ref p) = rec.project
        && !p.trim().is_empty()
    {
        return p.trim().to_string();
    }
    let suffix = format!("-{}", rec.issue);
    rec.relay_id
        .strip_suffix(&suffix)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

fn build_status_bar(wf: Option<&WorkflowDetailV1>) -> StatusBarSummaryV1 {
    let Some(wf) = wf else {
        return StatusBarSummaryV1 {
            visible: false,
            text: "Relay: --".to_string(),
            tone: "neutral".to_string(),
            tooltip: "No active workflow relay".to_string(),
        };
    };
    let last = wf.nodes.last();
    let has_alert = last.is_some_and(|n| n.state == "alert");
    let tone = if has_alert {
        "danger"
    } else if wf.overall_status == "waiting_human" || wf.overall_status == "unconfirmed" {
        "warning"
    } else if wf.overall_status == "active" {
        "accent"
    } else {
        "neutral"
    };
    let visible = matches!(
        wf.overall_status.as_str(),
        "active" | "waiting_human" | "unconfirmed"
    );
    let stage_part = last.map(|n| n.title.as_str()).unwrap_or("--");
    let text = sanitize_single_line(
        &format!(
            "{} · {} ({}/{})",
            wf.issue,
            stage_part,
            wf.nodes.len(),
            wf.nodes.len()
        ),
        64,
    );
    let tooltip = sanitize_single_line(
        &format!(
            "{} ({}) — {}",
            wf.issue,
            wf.project_slug,
            last.map(|n| n.title.as_str()).unwrap_or("Workflow Relay")
        ),
        256,
    );
    StatusBarSummaryV1 {
        visible,
        text,
        tone: tone.to_string(),
        tooltip,
    }
}

fn select_instance(
    built: &[BuiltInstance],
    opts: &SnapshotOptions,
    focus: &FocusContext,
    effective_bot_home: bool,
) -> (Option<usize>, &'static str) {
    if let Some(ref sel) = opts.selected_key
        && let Some(idx) = built.iter().position(|b| &b.option.key == sel)
    {
        return (Some(idx), "explicit");
    }
    if let Some(ref sid) = focus.focused_session_id {
        if let Some(idx) = built
            .iter()
            .position(|b| b.detail.root_session_id.as_deref() == Some(sid.as_str()))
        {
            return (Some(idx), "focused_root");
        }
        if let Some(idx) = built.iter().position(|b| b.member_sessions.contains(sid)) {
            return (Some(idx), "focused_member");
        }
    }
    if !focus.focused_worktree_issues.is_empty()
        && let Some(idx) = built
            .iter()
            .position(|b| focus.focused_worktree_issues.contains(&b.option.issue))
    {
        return (Some(idx), "worktree_issue");
    }
    if let Some(ref proj) = focus.project_slug {
        let norm = normalize_name(proj);
        if !norm.is_empty()
            && let Some(idx) = built
                .iter()
                .position(|b| normalize_name(&b.option.project_slug) == norm)
        {
            return (Some(idx), "project_recent");
        }
    }
    if effective_bot_home
        && let Some(ref last) = opts.last_auto_key
        && let Some(idx) = built.iter().position(|b| &b.option.key == last)
    {
        return (Some(idx), "sticky_home");
    }
    (None, "none")
}

pub fn build_workflow_snapshot(opts: &SnapshotOptions) -> WorkflowSnapshotV1 {
    let focus = read_focus_context(&opts.orca_data_dir, &opts.orca_bots_dir);
    let live_relays = load_live_relays(&opts.relay_state_dir);
    let history_segs = load_history_segments(&opts.relay_state_dir);
    let ledgers = discover_ledgers(&opts.staging_root, &opts.cloud_root);
    let single_steps = load_single_step_requests(&opts.orca_data_dir, &focus.bot_id_to_name);
    let wd = load_watchdog_alerts(&opts.watchdog_state_dir);

    let mut buckets: BTreeMap<String, InstanceBucket> = BTreeMap::new();
    let mut issue_to_key: BTreeMap<String, String> = BTreeMap::new();

    let ensure_bucket = |buckets: &mut BTreeMap<String, InstanceBucket>,
                         issue_to_key: &mut BTreeMap<String, String>,
                         project: &str,
                         issue: &str|
     -> String {
        let iss_up = issue.trim().to_ascii_uppercase();
        if let Some(existing) = issue_to_key.get(&iss_up) {
            return existing.clone();
        }
        let proj = if project.trim().is_empty() {
            "unknown"
        } else {
            project.trim()
        };
        let key = format!("{proj}:{iss_up}");
        issue_to_key.insert(iss_up.clone(), key.clone());
        buckets
            .entry(key.clone())
            .or_insert_with(|| InstanceBucket {
                project_slug: proj.to_string(),
                issue: iss_up,
                ..Default::default()
            });
        key
    };

    for l in ledgers {
        let key = ensure_bucket(&mut buckets, &mut issue_to_key, &l.project, &l.issue);
        if let Some(b) = buckets.get_mut(&key) {
            if b.branch.is_none() {
                b.branch = l.branch.clone();
            }
            if b.root_session_id.is_none() {
                b.root_session_id = l.root_session_id.clone();
            }
            for (_, sid, _) in &l.role_sessions {
                b.member_sessions.insert(sid.clone());
            }
            if b.ledger.is_none() || !l.from_cloud {
                b.ledger = Some(l);
            }
        }
    }

    for rec in live_relays {
        let proj = infer_project_from_relay(&rec);
        let key = ensure_bucket(&mut buckets, &mut issue_to_key, &proj, &rec.issue);
        if let Some(b) = buckets.get_mut(&key) {
            if b.project_slug == "unknown" && proj != "unknown" {
                b.project_slug = proj;
            }
            b.root_session_id = Some(rec.root_coordinator_session_id.to_ascii_lowercase());
            for sid in rec.bot_sessions.values() {
                b.member_sessions.insert(sid.to_ascii_lowercase());
            }
            for h in &rec.hops {
                b.member_sessions.insert(h.to_chat_id.to_ascii_lowercase());
            }
            if is_valid_uuid(&rec.active_chat_id) {
                b.member_sessions
                    .insert(rec.active_chat_id.to_ascii_lowercase());
            }
            b.live_relays.push(rec);
        }
    }

    for seg in history_segs {
        let key = ensure_bucket(&mut buckets, &mut issue_to_key, &seg.project, &seg.issue);
        if let Some(b) = buckets.get_mut(&key) {
            if b.project_slug == "unknown" && !seg.project.is_empty() {
                b.project_slug = seg.project.clone();
            }
            if b.root_session_id.is_none() && is_valid_uuid(&seg.root_session_id) {
                b.root_session_id = Some(seg.root_session_id.to_ascii_lowercase());
            }
            for ev in &seg.events {
                if ev.role != "coordinator" && is_valid_uuid(&ev.session_id) {
                    b.member_sessions.insert(ev.session_id.to_ascii_lowercase());
                }
            }
            b.history_segments.push(seg);
        }
    }

    let mut root_to_keys: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, b) in &buckets {
        if let Some(ref root) = b.root_session_id {
            root_to_keys
                .entry(root.clone())
                .or_default()
                .push(k.clone());
        }
    }

    for req in single_steps {
        if !req.subject_issues.is_empty() {
            for iss in &req.subject_issues {
                if let Some(target_key) = issue_to_key.get(iss).cloned()
                    && let Some(b) = buckets.get_mut(&target_key)
                {
                    if let Some(ref cid) = req.to_chat_id {
                        b.member_sessions.insert(cid.clone());
                    }
                    b.single_steps.push(req.clone());
                }
            }
        } else if let Some(ref from_sid) = req.from_session_id
            && let Some(keys) = root_to_keys.get(from_sid)
            && keys.len() == 1
            && let Some(b) = buckets.get_mut(&keys[0])
        {
            if let Some(ref cid) = req.to_chat_id {
                b.member_sessions.insert(cid.clone());
            }
            b.single_steps.push(req);
        }
    }

    let mut built: Vec<BuiltInstance> = buckets
        .into_iter()
        .map(|(k, b)| build_instance(k, &b, opts, &focus, &wd))
        .collect();

    built.sort_by(|a, b| {
        let rank = |st: &str| match st {
            "active" => 3u8,
            "waiting_human" => 2u8,
            "unconfirmed" => 1u8,
            _ => 0u8,
        };
        rank(&b.option.status)
            .cmp(&rank(&a.option.status))
            .then_with(|| b.option.updated_at_ms.cmp(&a.option.updated_at_ms))
            .then_with(|| a.option.key.cmp(&b.option.key))
    });
    let focused_sid = focus.focused_session_id.as_deref();
    let is_focused_member_any =
        focused_sid.is_some_and(|sid| built.iter().any(|bi| bi.member_sessions.contains(sid)));
    let effective_bot_home =
        focus.is_focused_bot_home || (focus.is_focused_bot_folder && !is_focused_member_any);

    let (mut selected_idx, match_tier) = select_instance(&built, opts, &focus, effective_bot_home);

    if built.len() > MAX_INSTANCES {
        if let Some(idx) = selected_idx
            && idx >= MAX_INSTANCES
        {
            built.swap(MAX_INSTANCES - 1, idx);
            selected_idx = Some(MAX_INSTANCES - 1);
        }
        built.truncate(MAX_INSTANCES);
    }

    if let Some(idx) = selected_idx {
        let bi = &mut built[idx];
        enrich_active_workflow_from_journals(&mut bi.detail, &bi.node_contexts, opts);
    }

    let is_focused_main = selected_idx.is_some_and(|idx| {
        focused_sid.is_some() && built[idx].detail.root_session_id.as_deref() == focused_sid
    });
    let selected_key = selected_idx.map(|idx| built[idx].option.key.clone());
    let active_workflow = selected_idx.map(|idx| built[idx].detail.clone());
    let status_bar = build_status_bar(active_workflow.as_ref());
    let instances = built.into_iter().map(|bi| bi.option).collect();

    WorkflowSnapshotV1 {
        schema_version: 1,
        generated_at_ms: opts.now_ms,
        focus: FocusSummaryV1 {
            focused_session_id: focus.focused_session_id,
            active_worktree_id: focus.active_worktree_id,
            project_slug: focus.project_slug,
            is_focused_main_coordinator: is_focused_main,
            is_focused_bot_home: effective_bot_home,
        },
        selected_key,
        match_tier: match_tier.to_string(),
        instances,
        active_workflow,
        status_bar,
    }
}
