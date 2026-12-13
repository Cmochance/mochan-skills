use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};

use crate::model::{
    ChildIssueItemV1, ChildrenSummaryV1, IssueAssigneeV1, IssueLabelV1, IssueRefV1, IssueStateV1,
    LinearProjectSummaryV1, MilestoneOptionV1, ProbeErrorCode, RawLinearIssueV1, TestKeyOutputV1,
    sanitize_hex_color, sanitize_linear_url,
};
use crate::subprocess::{CurlRequest, HttpClient};

pub const LINEAR_GRAPHQL_URL: &str = "https://api.linear.app/graphql";
pub const MAX_PAGES: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphqlCatalog {
    pub teams: Vec<crate::model::LinearTeamSummaryV1>,
    pub teams_truncated: bool,
    pub viewer_id: Option<String>,
    pub viewer_display_name: Option<String>,
    pub organization_id: String,
    pub organization_name: Option<String>,
    pub projects: Vec<LinearProjectSummaryV1>,
    pub projects_truncated: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GraphqlIssuesPageResult {
    pub issues: Vec<RawLinearIssueV1>,
    pub milestones: Vec<MilestoneOptionV1>,
    pub issues_truncated: bool,
}

pub(crate) fn post_graphql(
    http: &dyn HttpClient,
    api_key: &str,
    query: &str,
    variables: Value,
    timeout: Duration,
) -> Result<Value, ProbeErrorCode> {
    let payload = json!({
        "query": query,
        "variables": variables,
    });
    let body =
        serde_json::to_string(&payload).map_err(|_| ProbeErrorCode::UnsafeHeaderOrPayload)?;

    let req = CurlRequest {
        method: "POST".to_string(),
        url: LINEAR_GRAPHQL_URL.to_string(),
        headers: vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Authorization".to_string(), api_key.to_string()),
        ],
        body: Some(body),
        max_time: timeout,
    };

    let resp = http.send(&req, timeout)?;
    let parsed: Value =
        serde_json::from_slice(&resp.body).map_err(|_| ProbeErrorCode::MalformedResponse)?;

    if let Some(errs) = parsed.get("errors").and_then(Value::as_array)
        && !errs.is_empty()
    {
        return Err(ProbeErrorCode::GraphqlError);
    }

    parsed
        .get("data")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or(ProbeErrorCode::GraphqlError)
}

pub(crate) fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn parse_project_node(
    node: &Value,
    org_id: Option<&str>,
    org_name: Option<&str>,
) -> Option<LinearProjectSummaryV1> {
    let id = str_field(node, "id")?;
    let name = str_field(node, "name")?;
    let progress_pct = node
        .get("progress")
        .and_then(Value::as_f64)
        .filter(|p| p.is_finite())
        .map(|p| {
            let scaled = if (0.0..=1.0).contains(&p) {
                (p * 100.0).round()
            } else {
                p.round()
            };
            scaled.clamp(0.0, 100.0) as u8
        });

    Some(LinearProjectSummaryV1 {
        team_ids: crate::metadata::team_ids(&node["teams"]["nodes"]),
        id,
        name,
        url: sanitize_linear_url(node.get("url").and_then(Value::as_str)),
        workspace_id: org_id.map(ToString::to_string),
        workspace_name: org_name.map(ToString::to_string),
        progress_pct,
    })
}

pub fn parse_graphql_issue_node(node: &Value) -> Option<RawLinearIssueV1> {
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
        let aid = str_field(a, "id")?;
        let name = str_field(a, "name").unwrap_or_default();
        Some(IssueAssigneeV1 {
            id: aid,
            name,
            display_name: str_field(a, "displayName"),
        })
    });

    let labels = node
        .get("labels")
        .and_then(|l| l.get("nodes").or(Some(l)))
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

    let milestone = node.get("projectMilestone").and_then(|m| {
        Some(MilestoneOptionV1 {
            id: str_field(m, "id")?,
            name: str_field(m, "name")?,
            sort_order: m.get("sortOrder").and_then(Value::as_f64).unwrap_or(0.0),
        })
    });

    let parent = node.get("parent").and_then(|p| {
        Some(IssueRefV1 {
            id: str_field(p, "id")?,
            identifier: str_field(p, "identifier")?,
            title: str_field(p, "title").unwrap_or_default(),
            url: sanitize_linear_url(p.get("url").and_then(Value::as_str)),
        })
    });

    let children_summary = node.get("children").and_then(|c| {
        let nodes = c.get("nodes").and_then(Value::as_array)?;
        let truncated = c
            .get("pageInfo")
            .and_then(|pi| pi.get("hasNextPage"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if nodes.is_empty() && !truncated {
            return None;
        }
        let mut items = Vec::with_capacity(nodes.len());
        let mut completed = 0usize;
        for cn in nodes {
            let Some(cid) = str_field(cn, "id") else {
                continue;
            };
            let Some(cident) = str_field(cn, "identifier") else {
                continue;
            };
            let cstate = cn.get("state");
            let st_type = cstate
                .and_then(|s| str_field(s, "type"))
                .unwrap_or_else(|| "unstarted".to_string())
                .to_ascii_lowercase();
            let st_name = cstate
                .and_then(|s| str_field(s, "name"))
                .unwrap_or_default();
            if st_type == "completed" {
                completed += 1;
            }
            items.push(ChildIssueItemV1 {
                id: cid,
                identifier: cident,
                title: str_field(cn, "title").unwrap_or_default(),
                state_type: st_type,
                state_name: st_name,
                url: sanitize_linear_url(cn.get("url").and_then(Value::as_str)),
            });
        }
        Some(ChildrenSummaryV1 {
            total_fetched: items.len(),
            completed_fetched: completed,
            children_truncated: truncated,
            items,
        })
    });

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
        milestone,
        parent,
        children_summary,
    })
}

pub fn fetch_catalog(
    http: &dyn HttpClient,
    api_key: &str,
    timeout: Duration,
) -> Result<GraphqlCatalog, ProbeErrorCode> {
    const FIRST_PAGE_QUERY: &str = "query CatalogFirst($after: String) { teams(first:100){nodes{id key name} pageInfo{hasNextPage endCursor}} viewer { id name displayName organization { id name urlKey } } projects(first: 100, after: $after, includeArchived: false) { pageInfo { hasNextPage endCursor } nodes { id name url progress teams(first: 50) { nodes { id } } } } }";
    const NEXT_PAGE_QUERY: &str = "query CatalogNext($after: String) { projects(first: 100, after: $after, includeArchived: false) { pageInfo { hasNextPage endCursor } nodes { id name url progress teams(first: 50) { nodes { id } } } } }";

    let mut teams = Vec::new();
    let mut teams_truncated = false;
    let mut viewer_id = None;
    let mut viewer_display_name = None;
    let mut organization_id = String::new();
    let mut organization_name = None;
    let mut projects = Vec::new();
    let mut cursor: Option<String> = None;
    let mut projects_truncated = false;

    for page in 0..MAX_PAGES {
        let query = if page == 0 {
            FIRST_PAGE_QUERY
        } else {
            NEXT_PAGE_QUERY
        };
        let data = post_graphql(http, api_key, query, json!({ "after": cursor }), timeout)?;

        if page == 0 {
            let viewer = data.get("viewer").ok_or(ProbeErrorCode::GraphqlError)?;
            viewer_id = str_field(viewer, "id");
            viewer_display_name =
                str_field(viewer, "displayName").or_else(|| str_field(viewer, "name"));
            let org = viewer
                .get("organization")
                .ok_or(ProbeErrorCode::GraphqlError)?;
            organization_id = str_field(org, "id").ok_or(ProbeErrorCode::GraphqlError)?;
            organization_name = str_field(org, "name").or_else(|| str_field(org, "urlKey"));
        }

        if page == 0 && data["teams"].is_object() {
            (teams, teams_truncated) =
                crate::metadata::catalog_teams(http, api_key, &data["teams"], timeout);
        }
        let proj_conn = data.get("projects").ok_or(ProbeErrorCode::GraphqlError)?;
        let nodes = proj_conn
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or(ProbeErrorCode::GraphqlError)?;
        for node in nodes {
            if let Some(p) =
                parse_project_node(node, Some(&organization_id), organization_name.as_deref())
            {
                projects.push(p);
            }
        }

        let has_next = proj_conn
            .get("pageInfo")
            .and_then(|pi| pi.get("hasNextPage"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let next_cursor = proj_conn
            .get("pageInfo")
            .and_then(|pi| str_field(pi, "endCursor"));

        if has_next {
            if page + 1 == MAX_PAGES || next_cursor.is_none() {
                projects_truncated = true;
                break;
            }
            cursor = next_cursor;
        } else {
            break;
        }
    }

    Ok(GraphqlCatalog {
        teams,
        teams_truncated,
        viewer_id,
        viewer_display_name,
        organization_id,
        organization_name,
        projects,
        projects_truncated,
    })
}

pub fn fetch_project_by_id(
    http: &dyn HttpClient,
    api_key: &str,
    project_id: &str,
    timeout: Duration,
) -> Result<Option<LinearProjectSummaryV1>, ProbeErrorCode> {
    const QUERY: &str = "query ProjectById($id: String!) { viewer { organization { id name urlKey } } project(id: $id) { id name url progress teams(first: 50) { nodes { id } } } }";
    let data = post_graphql(http, api_key, QUERY, json!({ "id": project_id }), timeout)?;
    let org = data.get("viewer").and_then(|v| v.get("organization"));
    let org_id = org.and_then(|o| str_field(o, "id"));
    let org_name = org.and_then(|o| str_field(o, "name").or_else(|| str_field(o, "urlKey")));
    let Some(proj_val) = data.get("project").filter(|v| v.is_object()) else {
        return Ok(None);
    };
    Ok(parse_project_node(
        proj_val,
        org_id.as_deref(),
        org_name.as_deref(),
    ))
}

pub fn fetch_projects_by_name(
    http: &dyn HttpClient,
    api_key: &str,
    name: &str,
    timeout: Duration,
) -> Result<Vec<LinearProjectSummaryV1>, ProbeErrorCode> {
    const QUERY: &str = "query ProjectsByName($name: String!) { viewer { organization { id name urlKey } } projects(first: 20, includeArchived: false, filter: { name: { eqIgnoreCase: $name } }) { nodes { id name url progress teams(first: 50) { nodes { id } } } } }";
    let data = post_graphql(http, api_key, QUERY, json!({ "name": name }), timeout)?;
    let org = data.get("viewer").and_then(|v| v.get("organization"));
    let org_id = org.and_then(|o| str_field(o, "id"));
    let org_name = org.and_then(|o| str_field(o, "name").or_else(|| str_field(o, "urlKey")));
    let nodes = data
        .get("projects")
        .and_then(|p| p.get("nodes"))
        .and_then(Value::as_array)
        .ok_or(ProbeErrorCode::GraphqlError)?;
    Ok(nodes
        .iter()
        .filter_map(|n| parse_project_node(n, org_id.as_deref(), org_name.as_deref()))
        .collect())
}

pub fn fetch_project_open_issues(
    http: &dyn HttpClient,
    api_key: &str,
    project_id: &str,
    timeout: Duration,
) -> Result<GraphqlIssuesPageResult, ProbeErrorCode> {
    const QUERY: &str = "query ProjectOpenIssues($projectId: ID!, $after: String) { issues(first: 100, after: $after, filter: { project: { id: { eq: $projectId } }, state: { type: { nin: [\"completed\", \"canceled\", \"duplicate\"] } } }) { pageInfo { hasNextPage endCursor } nodes { id identifier title description url branchName priority priorityLabel estimate dueDate updatedAt state { id name type color } team { id key } assignee { id name displayName } labels(first: 20) { nodes { id name color } } projectMilestone { id name sortOrder } parent { id identifier title url } children(first: 50) { pageInfo { hasNextPage } nodes { id identifier title url state { name type } } } } } }";

    let mut issues = Vec::new();
    let mut milestones_by_id: BTreeMap<String, MilestoneOptionV1> = BTreeMap::new();
    let mut cursor: Option<String> = None;
    let mut issues_truncated = false;

    for page in 0..MAX_PAGES {
        let data = post_graphql(
            http,
            api_key,
            QUERY,
            json!({ "projectId": project_id, "after": cursor }),
            timeout,
        )?;
        let conn = data.get("issues").ok_or(ProbeErrorCode::GraphqlError)?;
        let nodes = conn
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or(ProbeErrorCode::GraphqlError)?;

        for node in nodes {
            if let Some(issue) = parse_graphql_issue_node(node) {
                if let Some(ref ms) = issue.milestone {
                    milestones_by_id
                        .entry(ms.id.clone())
                        .or_insert_with(|| ms.clone());
                }
                issues.push(issue);
            }
        }

        let has_next = conn
            .get("pageInfo")
            .and_then(|pi| pi.get("hasNextPage"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let next_cursor = conn
            .get("pageInfo")
            .and_then(|pi| str_field(pi, "endCursor"));

        if has_next {
            if page + 1 == MAX_PAGES || next_cursor.is_none() {
                issues_truncated = true;
                break;
            }
            cursor = next_cursor;
        } else {
            break;
        }
    }

    let mut milestones: Vec<MilestoneOptionV1> = milestones_by_id.into_values().collect();
    milestones.sort_by(|a, b| {
        a.sort_order
            .partial_cmp(&b.sort_order)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(GraphqlIssuesPageResult {
        issues,
        milestones,
        issues_truncated,
    })
}

pub fn fetch_issue_detail_graphql(
    http: &dyn HttpClient,
    api_key: &str,
    issue_id: &str,
    timeout: Duration,
) -> Result<RawLinearIssueV1, ProbeErrorCode> {
    const QUERY: &str = "query IssueDetail($id: String!) { issue(id: $id) { id identifier title description url branchName priority priorityLabel estimate dueDate updatedAt state { id name type color } team { id key } assignee { id name displayName } labels(first: 20) { nodes { id name color } } projectMilestone { id name sortOrder } parent { id identifier title url } children(first: 50) { pageInfo { hasNextPage } nodes { id identifier title url state { name type } } } } }";
    let data = post_graphql(http, api_key, QUERY, json!({ "id": issue_id }), timeout)?;
    let node = data.get("issue").ok_or(ProbeErrorCode::NotFound)?;
    parse_graphql_issue_node(node).ok_or(ProbeErrorCode::NotFound)
}

pub fn test_api_key_graphql(
    http: &dyn HttpClient,
    api_key: &str,
    timeout: Duration,
) -> TestKeyOutputV1 {
    const QUERY: &str =
        "query TestViewer { viewer { id name displayName organization { id name urlKey } } }";
    match post_graphql(http, api_key, QUERY, json!({}), timeout) {
        Ok(data) => {
            let viewer = data.get("viewer");
            let viewer_display_name =
                viewer.and_then(|v| str_field(v, "displayName").or_else(|| str_field(v, "name")));
            let organization_name = viewer
                .and_then(|v| v.get("organization"))
                .and_then(|o| str_field(o, "name").or_else(|| str_field(o, "urlKey")));
            TestKeyOutputV1 {
                ok: viewer_display_name.is_some() || organization_name.is_some(),
                valid_format: true,
                viewer_display_name,
                organization_name,
                diagnostic_code: None,
            }
        }
        Err(code) => TestKeyOutputV1 {
            ok: false,
            valid_format: true,
            viewer_display_name: None,
            organization_name: None,
            diagnostic_code: Some(code),
        },
    }
}
