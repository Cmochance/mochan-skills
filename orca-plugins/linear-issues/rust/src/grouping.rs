use std::collections::BTreeMap;

use crate::matcher::{collect_project_workspaces, match_workspaces_for_issue};
use crate::model::{
    BindingSource, DataSourceMode, FallbackReason, InMemoryCliCacheV1, IssueGroupV1, KeyStatusV1,
    LinearProjectSummaryV1, MappingStatus, MilestoneOptionV1, MutationContextV1, NormalizedIssueV1,
    OpenCountsV1, OrcaWorkspaceEntryV1, ProbeErrorCode, ProjectIssuesSnapshotV1, QueryInputV1,
    RawLinearIssueV1, ResolvedOrcaProjectV1, StatusBarPayloadV1, TeamStatesLoadStatusV1,
    WorkflowStateOptionV1, sanitize_hex_color, sanitize_linear_url, suggest_branch_name,
    truncate_utf8,
};

#[derive(Debug, Clone, PartialEq)]
pub struct GroupedIssuesResult {
    pub groups: Vec<IssueGroupV1>,
    pub counts: OpenCountsV1,
    pub current_workspace_issue_id: Option<String>,
}

pub struct NonMappedBuildParams<'a> {
    pub input: &'a QueryInputV1,
    pub active_project: Option<ResolvedOrcaProjectV1>,
    pub now_ms: i64,
    pub stale: bool,
    pub data_source: DataSourceMode,
    pub fallback_reason: Option<FallbackReason>,
    pub key_status: KeyStatusV1,
    pub mapping_status: MappingStatus,
    pub binding_source: Option<BindingSource>,
    pub projects_truncated: bool,
    pub viewer_id: Option<String>,
    pub viewer_display_name: Option<String>,
    pub diagnostic_code: Option<ProbeErrorCode>,
}

pub struct MappedBuildParams<'a> {
    pub input: &'a QueryInputV1,
    pub active_project: &'a ResolvedOrcaProjectV1,
    pub now_ms: i64,
    pub stale: bool,
    pub data_source: DataSourceMode,
    pub fallback_reason: Option<FallbackReason>,
    pub key_status: KeyStatusV1,
    pub binding_source: Option<BindingSource>,
    pub matched_project: LinearProjectSummaryV1,
    pub projects_truncated: bool,
    pub issues_truncated: bool,
    pub viewer_id: Option<String>,
    pub viewer_display_name: Option<String>,
    pub milestones: Vec<MilestoneOptionV1>,
    pub team_states: BTreeMap<String, Vec<WorkflowStateOptionV1>>,
    pub team_states_status: BTreeMap<String, TeamStatesLoadStatusV1>,
    pub mutation_context: Option<MutationContextV1>,
    pub raw_issues: &'a [RawLinearIssueV1],
    pub cli_memory_payload: Option<InMemoryCliCacheV1>,
    pub diagnostic_code: Option<ProbeErrorCode>,
}

fn canonical_state_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "started" => "started",
        "unstarted" => "unstarted",
        "backlog" => "backlog",
        "triage" => "triage",
        _ => "unstarted",
    }
}

fn state_group_label(state_type: &str) -> &'static str {
    match state_type {
        "started" => "In Progress",
        "unstarted" => "Todo",
        "backlog" => "Backlog",
        "triage" => "Triage",
        _ => "Todo",
    }
}

/// Priority sort key: 1 (Urgent) < 2 (High) < 3 (Medium) < 4 (Low) < 5 (0 = No priority).
fn priority_rank(priority: u8) -> u8 {
    match priority {
        1..=4 => priority,
        _ => 5,
    }
}

pub fn compute_inference_complete(
    input: &QueryInputV1,
    active_project: Option<&ResolvedOrcaProjectV1>,
    mapping_status: MappingStatus,
) -> bool {
    !input.projects_truncated
        && !input.workspaces_truncated
        && active_project
            .and_then(|p| p.active_workspace_id.as_ref())
            .is_some()
        && mapping_status != MappingStatus::CatalogTruncated
}

pub fn group_and_normalize_issues(
    raw_issues: &[RawLinearIssueV1],
    active_project: &ResolvedOrcaProjectV1,
    workspaces: &[OrcaWorkspaceEntryV1],
    issues_truncated: bool,
) -> GroupedIssuesResult {
    let mut started_items = Vec::new();
    let mut unstarted_items = Vec::new();
    let mut backlog_items = Vec::new();
    let mut triage_items = Vec::new();
    let mut current_workspace_issue_id: Option<String> = None;

    for raw in raw_issues {
        let st_lower = raw.state.state_type.trim().to_ascii_lowercase();
        if matches!(st_lower.as_str(), "completed" | "canceled" | "duplicate") {
            continue;
        }
        let bucket = canonical_state_type(&st_lower);
        let (is_current_workspace, matched_workspaces) =
            match_workspaces_for_issue(raw, active_project, workspaces);

        if is_current_workspace && current_workspace_issue_id.is_none() {
            current_workspace_issue_id = Some(raw.id.clone());
        }

        let mut clean_state = raw.state.clone();
        clean_state.state_type = bucket.to_string();
        clean_state.color = sanitize_hex_color(Some(&raw.state.color));

        let normalized = NormalizedIssueV1 {
            id: raw.id.clone(),
            identifier: raw.identifier.clone(),
            title: raw.title.clone(),
            description: raw.description.clone(),
            url: sanitize_linear_url(raw.url.as_deref()),
            branch_name: raw.branch_name.clone(),
            suggested_branch_name: suggest_branch_name(
                &raw.identifier,
                &raw.title,
                raw.branch_name.as_deref(),
            ),
            priority: raw.priority.min(4),
            priority_label: raw.priority_label.clone(),
            estimate: raw.estimate,
            due_date: raw.due_date.clone(),
            updated_at: raw.updated_at.clone(),
            state: clean_state,
            team_id: raw.team_id.clone(),
            team_key: raw.team_key.clone(),
            assignee: raw.assignee.clone(),
            labels: raw
                .labels
                .iter()
                .map(|l| {
                    let mut c = l.clone();
                    c.color = sanitize_hex_color(Some(&l.color));
                    c
                })
                .collect(),
            milestone: raw.milestone.clone(),
            parent: raw.parent.clone(),
            children_summary: raw.children_summary.clone(),
            is_current_workspace,
            matched_workspaces,
        };

        match bucket {
            "started" => started_items.push(normalized),
            "unstarted" => unstarted_items.push(normalized),
            "backlog" => backlog_items.push(normalized),
            _ => triage_items.push(normalized),
        }
    }

    let sort_bucket = |items: &mut Vec<NormalizedIssueV1>| {
        items.sort_by(|a, b| {
            b.is_current_workspace
                .cmp(&a.is_current_workspace)
                .then_with(|| priority_rank(a.priority).cmp(&priority_rank(b.priority)))
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.identifier.cmp(&b.identifier))
        });
    };

    sort_bucket(&mut started_items);
    sort_bucket(&mut unstarted_items);
    sort_bucket(&mut backlog_items);
    sort_bucket(&mut triage_items);

    let counts = OpenCountsV1 {
        total_open: started_items.len()
            + unstarted_items.len()
            + backlog_items.len()
            + triage_items.len(),
        started: started_items.len(),
        unstarted: unstarted_items.len(),
        backlog: backlog_items.len(),
        triage: triage_items.len(),
        is_lower_bound: issues_truncated,
    };

    let mut groups = Vec::with_capacity(4);
    for (st, list) in [
        ("started", started_items),
        ("unstarted", unstarted_items),
        ("backlog", backlog_items),
        ("triage", triage_items),
    ] {
        if !list.is_empty() {
            groups.push(IssueGroupV1 {
                state_type: st.to_string(),
                label: state_group_label(st).to_string(),
                count: list.len(),
                is_lower_bound: issues_truncated,
                issues: list,
            });
        }
    }

    GroupedIssuesResult {
        groups,
        counts,
        current_workspace_issue_id,
    }
}

fn source_label(src: DataSourceMode) -> &'static str {
    match src {
        DataSourceMode::GraphqlSecret => "GraphQL Keyring",
        DataSourceMode::GraphqlLinearIdx => "GraphQL Linear-idx",
        DataSourceMode::OrcaCli => "Orca CLI",
        DataSourceMode::CacheOffline => "Offline Cache",
        DataSourceMode::None => "Unavailable",
    }
}

pub fn build_status_bar(
    mapping_status: MappingStatus,
    matched_project: Option<&LinearProjectSummaryV1>,
    counts: &OpenCountsV1,
    current_issue_identifier: Option<&str>,
    data_source: DataSourceMode,
    stale: bool,
) -> StatusBarPayloadV1 {
    let plus = if counts.is_lower_bound { "+" } else { "" };
    match mapping_status {
        MappingStatus::Mapped => {
            let text = format!("Linear: {}/{}{}", counts.started, counts.total_open, plus);
            let tone = if counts.started > 0 {
                "accent"
            } else if counts.total_open == 0 {
                "success"
            } else {
                "neutral"
            };
            let proj_name = matched_project
                .map(|p| truncate_utf8(&p.name, 40))
                .unwrap_or_else(|| "Linear Project".to_string());
            let mut parts = vec![
                proj_name,
                format!(
                    "{} In Progress / {}{} Open",
                    counts.started, counts.total_open, plus
                ),
            ];
            if let Some(cur_id) = current_issue_identifier {
                parts.push(format!("Current: {}", truncate_utf8(cur_id, 24)));
            }
            let src = if stale {
                format!("{} (stale)", source_label(data_source))
            } else {
                source_label(data_source).to_string()
            };
            parts.push(format!("Source: {src}"));
            StatusBarPayloadV1 {
                text,
                tone: tone.to_string(),
                tooltip: parts.join(" · "),
            }
        }
        MappingStatus::Unmapped => StatusBarPayloadV1 {
            text: "Linear: unmapped".to_string(),
            tone: "neutral".to_string(),
            tooltip: "No matching Linear project found. Match project name or configure projectMappingsJson in plugin settings."
                .to_string(),
        },
        MappingStatus::BindingInvalid => StatusBarPayloadV1 {
            text: "Linear: mapping".to_string(),
            tone: "warning".to_string(),
            tooltip: "Configured projectMappingsJson target is not visible in the active Linear account."
                .to_string(),
        },
        MappingStatus::CatalogTruncated => StatusBarPayloadV1 {
            text: "Linear: 50+ cap".to_string(),
            tone: "warning".to_string(),
            tooltip: "CLI project catalog exceeded 50 items. Configure a Linear API Key for full pagination."
                .to_string(),
        },
        MappingStatus::NoOrcaWorkspace => StatusBarPayloadV1 {
            text: "Linear: --".to_string(),
            tone: "neutral".to_string(),
            tooltip: "Focus a project workspace in Orca to view its open Linear issues.".to_string(),
        },
        MappingStatus::SourceUnavailable => StatusBarPayloadV1 {
            text: "Linear: offline".to_string(),
            tone: "warning".to_string(),
            tooltip: "Unable to reach Linear via GraphQL or Orca CLI.".to_string(),
        },
    }
}

pub fn build_non_mapped_snapshot(p: NonMappedBuildParams<'_>) -> ProjectIssuesSnapshotV1 {
    let counts = OpenCountsV1::default();
    let status_bar = build_status_bar(
        p.mapping_status,
        None,
        &counts,
        None,
        p.data_source,
        p.stale,
    );
    let inference_complete =
        compute_inference_complete(p.input, p.active_project.as_ref(), p.mapping_status);
    let project_workspaces = p
        .active_project
        .as_ref()
        .map(|ap| collect_project_workspaces(ap, &p.input.workspaces))
        .unwrap_or_default();
    ProjectIssuesSnapshotV1 {
        schema_version: 1,
        metadata: Default::default(),
        can_create_issues: false,
        supports_milestones: false,
        supports_file_upload: false,
        create_context: None,
        cache_dirty: false,
        generated_at_ms: p.now_ms,
        stale: p.stale,
        data_source: p.data_source,
        fallback_reason: p.fallback_reason,
        key_status: p.key_status,
        active_orca_project: p.active_project,
        workspace_inference_complete: inference_complete,
        mapping_status: p.mapping_status,
        binding_source: p.binding_source,
        matched_linear_project: None,
        projects_truncated: p.projects_truncated,
        issues_truncated: false,
        viewer_id: p.viewer_id,
        viewer_display_name: p.viewer_display_name,
        milestones: Vec::new(),
        project_workspaces,
        team_states: BTreeMap::new(),
        team_states_status: BTreeMap::new(),
        can_mutate_states: false,
        mutation_context: None,
        counts,
        current_workspace_issue_id: None,
        groups: Vec::new(),
        status_bar,
        cli_memory_payload: None,
        diagnostic_code: p.diagnostic_code,
    }
}

pub fn build_mapped_snapshot(p: MappedBuildParams<'_>) -> ProjectIssuesSnapshotV1 {
    let grouped = group_and_normalize_issues(
        p.raw_issues,
        p.active_project,
        &p.input.workspaces,
        p.issues_truncated,
    );
    let cur_ident = grouped
        .current_workspace_issue_id
        .as_deref()
        .and_then(|id| {
            grouped
                .groups
                .iter()
                .flat_map(|g| g.issues.iter())
                .find(|i| i.id == id)
                .map(|i| i.identifier.as_str())
        });
    let status_bar = build_status_bar(
        MappingStatus::Mapped,
        Some(&p.matched_project),
        &grouped.counts,
        cur_ident,
        p.data_source,
        p.stale,
    );
    let project_workspaces = collect_project_workspaces(p.active_project, &p.input.workspaces);
    let can_mutate_states = p.mutation_context.is_some();
    ProjectIssuesSnapshotV1 {
        schema_version: 1,
        metadata: Default::default(),
        can_create_issues: false,
        supports_milestones: false,
        supports_file_upload: false,
        create_context: None,
        cache_dirty: false,
        generated_at_ms: p.now_ms,
        stale: p.stale,
        data_source: p.data_source,
        fallback_reason: p.fallback_reason,
        key_status: p.key_status,
        active_orca_project: Some(p.active_project.clone()),
        workspace_inference_complete: compute_inference_complete(
            p.input,
            Some(p.active_project),
            MappingStatus::Mapped,
        ),
        mapping_status: MappingStatus::Mapped,
        binding_source: p.binding_source,
        matched_linear_project: Some(p.matched_project),
        projects_truncated: p.projects_truncated,
        issues_truncated: p.issues_truncated,
        viewer_id: p.viewer_id,
        viewer_display_name: p.viewer_display_name,
        milestones: p.milestones,
        project_workspaces,
        team_states: p.team_states,
        team_states_status: p.team_states_status,
        can_mutate_states,
        mutation_context: p.mutation_context,
        counts: grouped.counts,
        current_workspace_issue_id: grouped.current_workspace_issue_id,
        groups: grouped.groups,
        status_bar,
        cli_memory_payload: p.cli_memory_payload,
        diagnostic_code: p.diagnostic_code,
    }
}

pub(crate) fn with_metadata(
    mut snap: ProjectIssuesSnapshotV1,
    meta: crate::model::Metadata,
    token: String,
    org: Option<String>,
    ws: Option<String>,
) -> ProjectIssuesSnapshotV1 {
    use crate::model::{CreateContextV1, DataSourceMode};
    let graph = matches!(
        snap.data_source,
        DataSourceMode::GraphqlSecret | DataSourceMode::GraphqlLinearIdx
    );
    snap.supports_milestones = graph;
    let valid = if graph {
        org.as_deref().is_some_and(|id| !id.is_empty())
    } else {
        snap.data_source == DataSourceMode::OrcaCli
            && ws.as_deref().is_some_and(|id| {
                !id.is_empty() && !id.starts_with('-') && !id.eq_ignore_ascii_case("all")
            })
    };
    if !snap.stale
        && valid
        && matches!(
            snap.mapping_status,
            MappingStatus::Mapped | MappingStatus::Unmapped
        )
    {
        snap.can_create_issues = !meta.teams.is_empty();
        snap.supports_file_upload = graph && snap.can_create_issues;
        snap.create_context = Some(CreateContextV1 {
            data_source: snap.data_source,
            auth_state_token: token,
            organization_id: org,
            workspace_id: ws,
            project_id: snap.matched_linear_project.as_ref().map(|p| p.id.clone()),
        });
    }
    snap.metadata = meta;
    snap
}
