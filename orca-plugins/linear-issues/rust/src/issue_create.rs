use crate::{
    cache::{
        SnapshotPartitionRef, insert_created_issue_to_cache, invalidate_project_cache_partitions,
    },
    cli::QueryRuntimeEnv,
    graphql::{
        fetch_issue_detail_graphql, fetch_project_by_id, parse_graphql_issue_node, post_graphql,
    },
    issue_update::{FIELDS, PRIORITIES, validate_safe_id as safe},
    metadata::{Connection, Source, team},
    model::*,
    orca_cli::{
        cli_json, fetch_cli_issue_detail, fetch_cli_projects, fetch_cli_teams, parse_cli_issue,
    },
    upload::{FileRef, create_file},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
type Error = ProbeErrorCode;
const INVALID: Error = Error::InvalidInput;
const UNKNOWN: Error = Error::WriteUnconfirmed;
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateInput {
    #[serde(flatten)]
    pub conn: Connection,
    pub title: String,
    pub description: Option<String>,
    pub team_id: String,
    pub project_id: Option<String>,
    pub state_id: Option<String>,
    pub assignee_id: Option<String>,
    pub milestone_id: Option<String>,
    pub parent_id: Option<String>,
    #[serde(default)]
    pub priority: u8,
    #[serde(default)]
    pub label_ids: Vec<String>,
    pub due_date: Option<String>,
}
fn valid_date(date: &str) -> bool {
    let Ok([year, month, day]) = <[u32; 3]>::try_from(
        date.split('-')
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_default(),
    ) else {
        return false;
    };
    let max = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(400) || year.is_multiple_of(4) && !year.is_multiple_of(100) => 29,
        2 => 28,
        _ => 0,
    };
    (1..=max).contains(&day)
        && date == format!("{year:04}-{month:02}-{day:02}")
        && (1..=9999).contains(&year)
}
fn check(req: &CreateInput, src: &Source<'_>) -> Result<(), Error> {
    let team_id = &req.team_id;
    if !safe(team_id)
        || req.title.trim().is_empty()
        || req.title.len() > 1024
        || req.title.chars().any(char::is_control)
        || req.priority > 4
        || req
            .description
            .as_ref()
            .is_some_and(|d| d.len() > 32768 || d.contains('\0'))
        || req.due_date.as_deref().is_some_and(|d| !valid_date(d))
        || req.label_ids.len() > 20
        || req.label_ids.iter().any(|s| !safe(s))
        || [
            &req.assignee_id,
            &req.state_id,
            &req.milestone_id,
            &req.parent_id,
            &req.project_id,
        ]
        .iter()
        .any(|id| id.as_deref().is_some_and(|s| !safe(s)))
        || req.milestone_id.is_some() && (src.key.is_none() || req.project_id.is_none())
    {
        return Err(INVALID);
    }
    let http = src.env.http;
    let runner = src.env.runner;
    let bin = &src.bin;
    let ws = src.workspace;
    let t = if let Some(key) = src.key {
        let v = post_graphql(
            http,
            key,
            "query VerifyTeam($id:String!){viewer{organization{id}} team(id:$id){id key name}}",
            json!({"id":team_id}),
            src.timeout()?,
        )?;
        if v["viewer"]["organization"]["id"].as_str()
            != req.conn.expected_create_context.organization_id.as_deref()
        {
            return Err(INVALID);
        }
        team(&v["team"], None).filter(|t| t.id == *team_id)
    } else {
        fetch_cli_teams(runner, bin, ws, src.timeout()?)?
            .into_iter()
            .find(|t| t.id == *team_id)
    }
    .ok_or(INVALID)?;
    if let Some(pid) = &req.project_id {
        let p = if let Some(key) = src.key {
            fetch_project_by_id(http, key, pid, src.timeout()?)?
                .filter(|p| p.workspace_id == req.conn.expected_create_context.organization_id)
        } else {
            fetch_cli_projects(runner, bin, ws, None, src.timeout()?)?
                .projects
                .into_iter()
                .find(|p| p.id == *pid && p.workspace_id.as_deref() == Some(ws))
        }
        .ok_or(INVALID)?;
        if p.id != *pid || !p.team_ids.contains(team_id) {
            return Err(INVALID);
        }
        if let Some(mid) = req.milestone_id.as_deref()
            && !src.milestones(pid)?.iter().any(|m| m.id == mid)
        {
            return Err(INVALID);
        }
    }
    if req.state_id.is_some() || req.assignee_id.is_some() || !req.label_ids.is_empty() {
        let rows = src.rows(&t, None)?;
        if req
            .state_id
            .as_ref()
            .is_some_and(|s| !rows.states.iter().any(|r| &r.id == s))
            || req
                .assignee_id
                .as_ref()
                .is_some_and(|s| !rows.members.iter().any(|r| &r.id == s))
            || req
                .label_ids
                .iter()
                .any(|s| !rows.labels.iter().any(|r| &r.id == s))
        {
            return Err(INVALID);
        }
    }
    if let Some(pid) = &req.parent_id {
        let p = if let Some(key) = src.key {
            fetch_issue_detail_graphql(http, key, pid, src.timeout()?)?
        } else {
            fetch_cli_issue_detail(runner, bin, pid, Some(ws), src.timeout()?)?
        };
        if p.id != *pid {
            return Err(INVALID);
        }
    }
    Ok(())
}
pub fn execute_create_issue(req: CreateInput, env: &QueryRuntimeEnv<'_>) -> Result<Value, Error> {
    let auth = req.conn.verify(env)?;
    let src = req.conn.source(&auth, env, 30000);
    check(&req, &src).map_err(|_| INVALID)?;
    req.conn.verify(env)?;
    let created = if let Some(key) = src.key {
        let mut input = json!({"teamId":req.team_id,"title":req.title,"priority":req.priority,"description":req.description,"stateId":req.state_id,"assigneeId":req.assignee_id,"projectId":req.project_id,"projectMilestoneId":req.milestone_id,"parentId":req.parent_id,"labelIds":req.label_ids,"dueDate":req.due_date});
        if let Some(o) = input.as_object_mut() {
            o.retain(|_, v| !v.is_null())
        }
        let q = format!(
            "mutation CreateIssue($input:IssueCreateInput!){{issueCreate(input:$input){{success issue{{{FIELDS}}}}}}}"
        );
        let v = post_graphql(
            env.http,
            key,
            &q,
            json!({"input":input}),
            Duration::from_secs(15),
        )
        .map_err(|_| UNKNOWN)?;
        if v["issueCreate"]["success"] != true {
            return Err(UNKNOWN);
        }
        parse_graphql_issue_node(&v["issueCreate"]["issue"])
    } else {
        let mut args = vec![
            "save-issue",
            "--team",
            &req.team_id,
            "--title",
            &req.title,
            "--priority",
            PRIORITIES[req.priority as usize],
        ];
        for (flag, value) in [
            ("--description", &req.description),
            ("--state", &req.state_id),
            ("--assignee", &req.assignee_id),
            ("--project", &req.project_id),
            ("--due-date", &req.due_date),
            ("--parent-id", &req.parent_id),
        ] {
            if let Some(s) = value {
                args.extend([flag, s.as_str()])
            }
        }
        for label in &req.label_ids {
            args.extend(["--label", label])
        }
        let data = cli_json(
            env.runner,
            &src.bin,
            src.workspace,
            &args,
            Duration::from_secs(80),
        )
        .map_err(|_| UNKNOWN)?;
        let node = data.get("issue").unwrap_or(&data);
        parse_cli_issue(node).or_else(|| {
            let mut partial = node.clone();
            if !partial.is_object() {
                return None;
            }
            partial["state"] = data.get("state").cloned().unwrap_or_else(
                || json!({"id":req.state_id,"name":"Pending sync","type":"unstarted"}),
            );
            partial["title"] = json!(req.title);
            partial["team"] = json!({"id":req.team_id});
            partial["priority"] = json!(req.priority);
            partial["description"] = json!(req.description);
            parse_cli_issue(&partial)
        })
    };
    let issue = created
        .filter(|i| safe(&i.id) && i.team_id.as_ref().is_none_or(|t| *t == req.team_id))
        .ok_or(UNKNOWN)?;
    let ctx = &req.conn.expected_create_context;
    let inserted = req.project_id.is_some()
        && req.project_id == ctx.project_id
        && !matches!(
            issue.state.state_type.as_str(),
            "completed" | "canceled" | "duplicate"
        );
    let mut synced = true;
    if src.key.is_some()
        && let (Some(key), Some(org), Some(pid)) = (
            auth.active_key.as_ref(),
            ctx.organization_id.as_deref(),
            req.project_id.as_deref(),
        )
    {
        let part = SnapshotPartitionRef {
            source_kind: key.source_kind,
            auth_fingerprint: &key.fingerprint,
            organization_id: org,
            project_id: pid,
        };
        synced = if inserted {
            insert_created_issue_to_cache(&env.cache_path, part, &issue)
        } else {
            invalidate_project_cache_partitions(&env.cache_path, part)
        };
    }
    Ok(json!({"ok":true,"issue":issue,"insertedIntoCurrentView":inserted,"cacheSynced":synced}))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachInput {
    #[serde(flatten)]
    pub conn: Connection,
    pub issue_id: String,
    pub file: Option<FileRef>,
    #[serde(default)]
    pub links: Vec<String>,
}
fn valid_link(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    url.len() <= 2048
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
        && rest
            .split(['/', '?', '#'])
            .next()
            .is_some_and(|h| !h.is_empty() && !h.contains('@'))
}
pub fn execute_attach_issue(req: AttachInput, env: &QueryRuntimeEnv<'_>) -> Result<Value, Error> {
    let auth = req.conn.verify(env)?;
    let src = req.conn.source(&auth, env, 39000);
    let id = &req.issue_id;
    if !safe(id)
        || req.links.len() > 10
        || req.links.iter().any(|l| !valid_link(l))
        || req.file.is_some() != req.links.is_empty()
    {
        return Err(INVALID);
    }
    if let Some(file) = &req.file {
        create_file(env.http, src.key.ok_or(INVALID)?, file, id)?
    }
    for link in &req.links {
        if let Some(key) = src.key {
            let v = post_graphql(
                env.http,
                key,
                "mutation Link($id:String!,$url:String!){attachmentLinkURL(issueId:$id,url:$url){success}}",
                json!({"id":id,"url":link}),
                src.timeout()?,
            )?;
            if v["attachmentLinkURL"]["success"] != true {
                return Err(UNKNOWN);
            }
        } else {
            cli_json(
                env.runner,
                &src.bin,
                src.workspace,
                &["attach", id, "--url", link],
                src.timeout()?,
            )?;
        }
    }
    Ok(json!({"ok":true}))
}
