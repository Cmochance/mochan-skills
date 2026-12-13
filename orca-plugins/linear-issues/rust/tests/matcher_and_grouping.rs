use linear_issues_probe::grouping::{build_status_bar, group_and_normalize_issues};
use linear_issues_probe::matcher::{
    collect_project_workspaces, extract_issue_identifiers, match_workspaces_for_issue,
    resolve_project_binding, sort_projects_stable,
};
use linear_issues_probe::model::{
    DataSourceMode, IssueStateV1, LinearProjectSummaryV1, MappingStatus, OrcaWorkspaceEntryV1,
    ProjectIssuesSnapshotV1, RawLinearIssueV1, ResolvedOrcaProjectV1, sanitize_hex_color,
    sanitize_linear_url,
};

fn sample_active_project() -> ResolvedOrcaProjectV1 {
    ResolvedOrcaProjectV1 {
        orca_project_key: "project:orca-proj-1".into(),
        project_id: Some("orca-proj-1".into()),
        name: "mochan-skills".into(),
        kind: "git".into(),
        host_id: Some("local".into()),
        path: "/Users/dev/github/mochan-skills".into(),
        active_workspace_id: Some("ws-current".into()),
        active_branch: "feat/chx-108-orca-linear-issues".into(),
    }
}

fn sample_issue(
    id: &str,
    identifier: &str,
    state_type: &str,
    priority: u8,
    updated_at: &str,
) -> RawLinearIssueV1 {
    RawLinearIssueV1 {
        id: id.into(),
        identifier: identifier.into(),
        title: format!("Task {identifier}"),
        description: None,
        url: Some(format!("https://linear.app/acme/issue/{identifier}/task")),
        branch_name: None,
        priority,
        priority_label: format!("P{priority}"),
        estimate: None,
        due_date: None,
        updated_at: updated_at.into(),
        state: IssueStateV1 {
            id: format!("st-{state_type}"),
            name: state_type.into(),
            state_type: state_type.into(),
            color: "#f2c94c".into(),
        },
        team_id: Some("team-chx".into()),
        team_key: "CHX".into(),
        assignee: None,
        labels: vec![],
        milestone: None,
        parent: None,
        children_summary: None,
    }
}

#[test]
fn cross_org_same_name_stable_sort_and_invalid_binding_refuses_name_substitution() {
    let mut projects = vec![
        LinearProjectSummaryV1 {
            team_ids: vec![],
            id: "lp-b".into(),
            name: "mochan-skills".into(),
            url: None,
            workspace_id: Some("org-z".into()),
            workspace_name: Some("Zeta".into()),
            progress_pct: None,
        },
        LinearProjectSummaryV1 {
            team_ids: vec![],
            id: "lp-a".into(),
            name: "mochan-skills".into(),
            url: None,
            workspace_id: Some("org-a".into()),
            workspace_name: Some("Alpha".into()),
            progress_pct: None,
        },
    ];
    sort_projects_stable(&mut projects);
    assert_eq!(projects[0].id, "lp-a");
    assert_eq!(projects[1].id, "lp-b");

    // Explicit settings mapping pointing to non-existent projectId must return BindingInvalid
    // and NEVER silently substitute a same-name project!
    let active = sample_active_project();
    let outcome = resolve_project_binding(
        &active,
        Some(r#"{"mochan-skills":"lp-deleted-id"}"#),
        projects,
        false,
        &mut |_| Ok(None),
        &mut |_, _| Ok((vec![], false)),
    );
    assert_eq!(outcome.mapping_status, MappingStatus::BindingInvalid);
    assert!(outcome.matched_project.is_none());
}

#[test]
fn identifier_word_boundary_prevents_chx10_matching_chx108_and_current_workspace_first() {
    let ids = extract_issue_identifiers("feat/chx-108-orca-linear-issues");
    assert_eq!(ids, vec!["CHX-108".to_string()]);
    assert!(!ids.contains(&"CHX-10".to_string()));

    let active = sample_active_project();
    let workspaces = vec![
        OrcaWorkspaceEntryV1 {
            id: "ws-other".into(),
            kind: "worktree".into(),
            name: "chx-108-backup".into(),
            project: Some("mochan-skills".into()),
            project_id: Some("orca-proj-1".into()),
            path: "/tmp/wt-other".into(),
            branch: Some("fix/chx-108-alt".into()),
            host_id: Some("local".into()),
            status_state: Some("active".into()),
        },
        OrcaWorkspaceEntryV1 {
            id: "ws-current".into(),
            kind: "worktree".into(),
            name: "chx-108-main".into(),
            project: Some("mochan-skills".into()),
            project_id: Some("orca-proj-1".into()),
            path: "/tmp/wt-cur".into(),
            branch: Some("feat/chx-108-orca-linear-issues".into()),
            host_id: Some("local".into()),
            status_state: Some("working".into()),
        },
    ];

    let issue_10 = sample_issue("i10", "CHX-10", "started", 1, "2026-12-12T10:00:00Z");
    let (is_cur_10, matched_10) = match_workspaces_for_issue(&issue_10, &active, &workspaces);
    assert!(!is_cur_10);
    assert!(
        matched_10.is_empty(),
        "CHX-10 must NOT match CHX-108 branch"
    );

    let issue_108 = sample_issue("i108", "CHX-108", "started", 2, "2026-12-12T09:00:00Z");
    let (is_cur_108, matched_108) = match_workspaces_for_issue(&issue_108, &active, &workspaces);
    assert!(is_cur_108);
    assert_eq!(matched_108.len(), 2);
    assert_eq!(matched_108[0].workspace_id, "ws-current");
    assert!(matched_108[0].is_current);
    assert!(!matched_108[1].is_current);

    // Grouping order: started -> unstarted -> backlog -> triage; priority 0 (none) after 4
    let raw = vec![
        sample_issue("i-p0", "CHX-5", "unstarted", 0, "2026-12-12T12:00:00Z"),
        sample_issue("i-p4", "CHX-4", "unstarted", 4, "2026-12-12T08:00:00Z"),
        issue_108,
    ];
    let grouped = group_and_normalize_issues(&raw, &active, &workspaces, false);
    assert_eq!(grouped.counts.total_open, 3);
    assert_eq!(grouped.counts.started, 1);
    assert_eq!(grouped.counts.unstarted, 2);
    assert_eq!(grouped.current_workspace_issue_id.as_deref(), Some("i108"));
    assert_eq!(grouped.groups[0].state_type, "started");
    assert_eq!(grouped.groups[1].state_type, "unstarted");
    assert_eq!(grouped.groups[1].issues[0].identifier, "CHX-4");
    assert_eq!(grouped.groups[1].issues[1].identifier, "CHX-5");

    let sb = build_status_bar(
        MappingStatus::Mapped,
        None,
        &grouped.counts,
        Some("CHX-108"),
        DataSourceMode::GraphqlSecret,
        false,
    );
    assert_eq!(sb.text, "Linear: 1/3");
    assert_eq!(sb.tone, "accent");
}

#[test]
fn shared_fixture_roundtrip_and_sanitizers() {
    let fixture_str = include_str!("fixtures/snapshot_v1_sample.json");
    let parsed: ProjectIssuesSnapshotV1 =
        serde_json::from_str(fixture_str).expect("shared fixture must deserialize cleanly");
    assert_eq!(parsed.schema_version, 1);
    assert_eq!(parsed.mapping_status, MappingStatus::Mapped);
    assert_eq!(parsed.counts.total_open, 2);
    assert!(parsed.groups[0].issues[0].matched_workspaces[0].is_current);

    let reserialized = serde_json::to_string(&parsed).unwrap();
    let reparsed: ProjectIssuesSnapshotV1 = serde_json::from_str(&reserialized).unwrap();
    assert_eq!(parsed, reparsed);

    // Sanitizers
    assert_eq!(sanitize_hex_color(Some("#F2C94C")), "#f2c94c");
    assert_eq!(sanitize_hex_color(Some("#fff")), "#8a8f98");
    assert_eq!(sanitize_hex_color(Some("javascript:alert(1)")), "#8a8f98");
    assert!(sanitize_linear_url(Some("https://linear.app/acme/issue/CHX-1")).is_some());
    assert!(sanitize_linear_url(Some("https://linear.app.evil.com/x")).is_none());
    assert!(sanitize_linear_url(Some("https://user@linear.app/x")).is_none());
    assert!(sanitize_linear_url(Some("javascript:alert(1)")).is_none());
}

#[test]
fn collect_project_workspaces_identifies_main_sorts_stably_and_grouping_filters_duplicate() {
    let active = sample_active_project();
    let workspaces = vec![
        OrcaWorkspaceEntryV1 {
            id: "ws-other-proj".into(),
            kind: "worktree".into(),
            name: "other".into(),
            project: Some("other".into()),
            project_id: Some("orca-proj-2".into()),
            path: "/Users/dev/github/other".into(),
            branch: Some("main".into()),
            host_id: Some("local".into()),
            status_state: None,
        },
        OrcaWorkspaceEntryV1 {
            id: "ws-zeta".into(),
            kind: "worktree".into(),
            name: "wt-zeta".into(),
            project: Some("mochan-skills".into()),
            project_id: Some("orca-proj-1".into()),
            path: "/Users/dev/worktrees/zeta".into(),
            branch: Some("feat/zeta".into()),
            host_id: Some("local".into()),
            status_state: None,
        },
        OrcaWorkspaceEntryV1 {
            id: "ws-current".into(),
            kind: "worktree".into(),
            name: "wt-current".into(),
            project: Some("mochan-skills".into()),
            project_id: Some("orca-proj-1".into()),
            path: "/Users/dev/worktrees/chx-108".into(),
            branch: Some("feat/chx-108-orca-linear-issues".into()),
            host_id: Some("local".into()),
            status_state: Some("working".into()),
        },
        OrcaWorkspaceEntryV1 {
            id: "ws-main".into(),
            kind: "worktree".into(),
            name: "renamed-primary".into(),
            project: Some("mochan-skills".into()),
            project_id: Some("orca-proj-1".into()),
            path: "/Users/dev/github/mochan-skills/".into(),
            branch: Some("main".into()),
            host_id: Some("local".into()),
            status_state: None,
        },
        OrcaWorkspaceEntryV1 {
            id: "ws-alpha".into(),
            kind: "worktree".into(),
            name: "wt-alpha".into(),
            project: Some("mochan-skills".into()),
            project_id: Some("orca-proj-1".into()),
            path: "/Users/dev/worktrees/alpha".into(),
            branch: Some("feat/alpha".into()),
            host_id: Some("local".into()),
            status_state: None,
        },
    ];

    let collected = collect_project_workspaces(&active, &workspaces);
    assert_eq!(
        collected.len(),
        4,
        "must exclude workspaces from other projects"
    );
    assert_eq!(collected[0].workspace_id, "ws-main");
    assert!(
        collected[0].is_main,
        "matching trimmed path identifies main even when renamed"
    );
    assert_eq!(collected[1].workspace_id, "ws-current");
    assert!(collected[1].is_current);
    assert_eq!(collected[2].workspace_id, "ws-alpha");
    assert_eq!(collected[3].workspace_id, "ws-zeta");

    // Duplicate state type must be excluded from open groups and counts
    let raw = vec![
        sample_issue("i-open", "CHX-1", "unstarted", 2, "2026-12-12T10:00:00Z"),
        sample_issue("i-dup", "CHX-2", "duplicate", 1, "2026-12-12T11:00:00Z"),
        sample_issue("i-done", "CHX-3", "completed", 1, "2026-12-12T12:00:00Z"),
    ];
    let grouped = group_and_normalize_issues(&raw, &active, &workspaces, false);
    assert_eq!(grouped.counts.total_open, 1);
    assert_eq!(grouped.groups.len(), 1);
    assert_eq!(grouped.groups[0].issues[0].identifier, "CHX-1");
}
