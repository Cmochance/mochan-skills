use std::time::Duration;

use serde_json::Value;

use crate::graphql::MAX_PAGES;
use crate::model::{
    IssueAssigneeV1, IssueLabelV1, IssueStateV1, LinearProjectSummaryV1, ProbeErrorCode,
    RawLinearIssueV1, sanitize_hex_color, sanitize_linear_url,
};
use crate::subprocess::SubprocessRunner;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliProjectListResult {
    pub projects: Vec<LinearProjectSummaryV1>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CliIssuesResult {
    pub issues: Vec<RawLinearIssueV1>,
    pub issues_truncated: bool,
}

pub(crate) fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub(crate) fn parse_cli_envelope(stdout: &[u8]) -> Result<Value, ProbeErrorCode> {
    let parsed: Value =
        serde_json::from_slice(stdout).map_err(|_| ProbeErrorCode::MalformedResponse)?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(ProbeErrorCode::SubprocessFailed);
    }
    parsed
        .get("result")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or(ProbeErrorCode::MalformedResponse)
}

fn check_meta_integrity(
    result: &Value,
    target_workspace_id: Option<&str>,
) -> Result<(), ProbeErrorCode> {
    let Some(meta) = result.get("meta") else {
        return Ok(());
    };
    if meta.get("partial").and_then(Value::as_bool) == Some(true) {
        return Err(ProbeErrorCode::SubprocessFailed);
    }
    if let Some(ws_errors) = meta.get("workspaceErrors").and_then(Value::as_array)
        && !ws_errors.is_empty()
    {
        match target_workspace_id {
            None | Some("all") => return Err(ProbeErrorCode::SubprocessFailed),
            Some(ws) => {
                let target_errored = ws_errors.iter().any(|e| {
                    e.get("workspaceId").and_then(Value::as_str) == Some(ws)
                        || e.as_str() == Some(ws)
                });
                if target_errored {
                    return Err(ProbeErrorCode::SubprocessFailed);
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn parse_cli_issue(node: &Value) -> Option<RawLinearIssueV1> {
    let id = str_field(node, "id")?;
    let identifier = str_field(node, "identifier")?;
    let title = str_field(node, "title").unwrap_or_else(|| identifier.clone());

    let state_obj = node.get("state")?;
    let state = IssueStateV1 {
        id: str_field(state_obj, "id").unwrap_or_default(),
        name: str_field(state_obj, "name").unwrap_or_else(|| "Unknown".to_string()),
        state_type: str_field(state_obj, "type")
            .unwrap_or_else(|| "unstarted".to_string())
            .to_ascii_lowercase(),
        color: sanitize_hex_color(state_obj.get("color").and_then(Value::as_str)),
    };

    let team_id = node.get("team").and_then(|t| str_field(t, "id"));
    let team_key = node
        .get("team")
        .and_then(|t| str_field(t, "key"))
        .unwrap_or_else(|| identifier.split('-').next().unwrap_or("").to_string());

    let priority = node
        .get("priority")
        .and_then(Value::as_u64)
        .map_or(0, |p| p.min(4) as u8);
    let priority_label = str_field(node, "priorityLabel").unwrap_or_else(|| match priority {
        1 => "Urgent".to_string(),
        2 => "High".to_string(),
        3 => "Medium".to_string(),
        4 => "Low".to_string(),
        _ => "No priority".to_string(),
    });

    let assignee = node.get("assignee").and_then(|a| {
        if a.is_null() {
            return None;
        }
        let aid = str_field(a, "id").unwrap_or_default();
        let name = str_field(a, "name").or_else(|| str_field(a, "displayName"))?;
        Some(IssueAssigneeV1 {
            id: aid,
            name,
            display_name: str_field(a, "displayName"),
        })
    });

    let labels = node
        .get("labels")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|l| {
                    Some(IssueLabelV1 {
                        id: str_field(l, "id").unwrap_or_default(),
                        name: str_field(l, "name")?,
                        color: sanitize_hex_color(l.get("color").and_then(Value::as_str)),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Some(RawLinearIssueV1 {
        id,
        identifier,
        title,
        description: node
            .get("description")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        url: sanitize_linear_url(node.get("url").and_then(Value::as_str)),
        branch_name: str_field(node, "branchName"),
        priority,
        priority_label,
        estimate: node.get("estimate").and_then(Value::as_f64),
        due_date: str_field(node, "dueDate"),
        updated_at: str_field(node, "updatedAt").unwrap_or_default(),
        state,
        team_id,
        team_key,
        assignee,
        labels,
        milestone: None,
        parent: None,
        children_summary: None,
    })
}

/// Rule 2A: `orca linear project list` supports `--limit 50`, `--workspace`, `--query`, `--json`.
/// NEVER pass `--cursor`.
pub fn fetch_cli_projects(
    runner: &dyn SubprocessRunner,
    orca_bin: &str,
    workspace: &str,
    query: Option<&str>,
    timeout: Duration,
) -> Result<CliProjectListResult, ProbeErrorCode> {
    let ws_arg = if workspace.trim().is_empty() {
        "all"
    } else {
        workspace.trim()
    };
    let mut args = vec![
        "linear",
        "project",
        "list",
        "--limit",
        "50",
        "--workspace",
        ws_arg,
    ];
    if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--query");
        args.push(q);
    }
    args.push("--json");

    let out = runner.run(orca_bin, &args, &[], None, timeout)?;
    if out.status_code != Some(0) {
        return Err(ProbeErrorCode::SubprocessFailed);
    }

    let result = parse_cli_envelope(&out.stdout)?;
    check_meta_integrity(&result, Some(ws_arg))?;

    let arr = result
        .get("projects")
        .and_then(Value::as_array)
        .ok_or(ProbeErrorCode::MalformedResponse)?;

    let projects = arr
        .iter()
        .filter_map(|p| {
            Some(LinearProjectSummaryV1 {
                id: str_field(p, "id")?,
                name: str_field(p, "name")?,
                url: sanitize_linear_url(p.get("url").and_then(Value::as_str)),
                workspace_id: str_field(p, "workspaceId"),
                workspace_name: str_field(p, "workspaceName"),
                progress_pct: None,
            })
        })
        .collect();

    let truncated = result
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || result
            .get("meta")
            .and_then(|m| m.get("hasMore"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

    Ok(CliProjectListResult {
        projects,
        truncated,
    })
}

/// Mode A `orca linear list-issues` supports `--cursor` pagination up to 5 pages (500 issues).
pub fn fetch_cli_project_issues(
    runner: &dyn SubprocessRunner,
    orca_bin: &str,
    workspace_id: &str,
    project_id: &str,
    timeout: Duration,
) -> Result<CliIssuesResult, ProbeErrorCode> {
    let mut issues = Vec::new();
    let mut cursor: Option<String> = None;
    let mut issues_truncated = false;

    for page in 0..MAX_PAGES {
        let mut args = vec![
            "linear",
            "list-issues",
            "--project",
            project_id,
            "--state",
            "open",
            "--limit",
            "100",
        ];
        if !workspace_id.trim().is_empty() {
            args.push("--workspace");
            args.push(workspace_id.trim());
        }
        if let Some(ref cur) = cursor {
            args.push("--cursor");
            args.push(cur.as_str());
        }
        args.push("--json");

        let out = runner.run(orca_bin, &args, &[], None, timeout)?;
        if out.status_code != Some(0) {
            return Err(ProbeErrorCode::SubprocessFailed);
        }

        let result = parse_cli_envelope(&out.stdout)?;
        check_meta_integrity(
            &result,
            if workspace_id.trim().is_empty() {
                None
            } else {
                Some(workspace_id.trim())
            },
        )?;

        let arr = result
            .get("issues")
            .and_then(Value::as_array)
            .ok_or(ProbeErrorCode::MalformedResponse)?;
        for node in arr {
            if let Some(issue) = parse_cli_issue(node) {
                issues.push(issue);
            }
        }

        let has_more = result
            .get("meta")
            .and_then(|m| m.get("hasMore"))
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                result
                    .get("truncated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            });
        let next_cursor = result.get("meta").and_then(|m| str_field(m, "nextCursor"));

        if has_more {
            if page + 1 == MAX_PAGES || next_cursor.is_none() {
                issues_truncated = true;
                break;
            }
            cursor = next_cursor;
        } else {
            break;
        }
    }

    Ok(CliIssuesResult {
        issues,
        issues_truncated,
    })
}

pub fn fetch_cli_issue_detail(
    runner: &dyn SubprocessRunner,
    orca_bin: &str,
    issue_id: &str,
    workspace_id: Option<&str>,
    timeout: Duration,
) -> Result<RawLinearIssueV1, ProbeErrorCode> {
    let mut args = vec!["linear", "issue", issue_id];
    if let Some(ws) = workspace_id.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--workspace");
        args.push(ws);
    }
    args.push("--json");

    let out = runner.run(orca_bin, &args, &[], None, timeout)?;
    if out.status_code != Some(0) {
        return Err(ProbeErrorCode::SubprocessFailed);
    }
    let result = parse_cli_envelope(&out.stdout)?;
    let node = result.get("issue").ok_or(ProbeErrorCode::NotFound)?;
    parse_cli_issue(node).ok_or(ProbeErrorCode::NotFound)
}
