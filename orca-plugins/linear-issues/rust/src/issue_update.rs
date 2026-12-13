use crate::{
    auth::resolve_auth,
    cache::{SnapshotPartitionRef, apply_issue_fields_to_cache},
    cli::QueryRuntimeEnv,
    graphql::{fetch_issue_detail_graphql, parse_graphql_issue_node, post_graphql},
    model::*,
    orca_cli::{cli_json, fetch_cli_issue_detail, parse_cli_issue},
    subprocess::resolve_orca_cli,
    team_states::verify_context_identity,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
type Error = ProbeErrorCode;
pub(crate) const FIELDS: &str = "id identifier title description url branchName priority priorityLabel estimate dueDate updatedAt state{id name type color} team{id key} assignee{id name displayName} labels(first:20){nodes{id name color}} projectMilestone{id name sortOrder} parent{id identifier title url}";
pub(crate) const PRIORITIES: [&str; 5] = ["none", "urgent", "high", "medium", "low"];
pub fn validate_safe_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s != "null"
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
#[derive(Debug)]
pub enum IssueFieldMutationV1 {
    Priority(u8),
    Assignee(Option<String>),
    Milestone(Option<String>),
}
impl<'de> Deserialize<'de> for IssueFieldMutationV1 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        let parse = |k: &str| match v.get(k) {
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) if validate_safe_id(s) => Some(Some(s.clone())),
            _ => None,
        };
        match v["field"].as_str() {
            Some("priority") => v["priority"]
                .as_u64()
                .filter(|p| *p <= 4)
                .map(|p| Self::Priority(p as u8)),
            Some("assignee") => parse("assigneeId").map(Self::Assignee),
            Some("milestone") => parse("milestoneId").map(Self::Milestone),
            _ => None,
        }
        .ok_or_else(|| serde::de::Error::custom("Missing or invalid field value"))
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateIssueInputV1 {
    pub expected_context: MutationContextV1,
    pub issue_id: String,
    pub secret_api_key: Option<String>,
    #[serde(default = "crate::metadata::default_true")]
    pub use_linear_idx_key: bool,
    pub orca_bin: Option<String>,
    #[serde(flatten)]
    pub mutation: IssueFieldMutationV1,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateIssueOutputV1 {
    pub ok: bool,
    pub unconfirmed: bool,
    pub issue: Option<RawLinearIssueV1>,
    pub rechecked: bool,
    pub rechecked_issue: Option<RawLinearIssueV1>,
    pub cache_synced: bool,
    pub diagnostic_code: Option<ProbeErrorCode>,
}
impl IssueFieldMutationV1 {
    fn matches(&self, i: &RawLinearIssueV1) -> bool {
        match self {
            Self::Priority(p) => *p == i.priority,
            Self::Assignee(a) => a.as_ref() == i.assignee.as_ref().map(|x| &x.id),
            Self::Milestone(m) => m.as_ref() == i.milestone.as_ref().map(|x| &x.id),
        }
    }
    fn gql(&self) -> Value {
        match self {
            Self::Priority(p) => json!({"priority":p}),
            Self::Assignee(a) => json!({"assigneeId":a}),
            Self::Milestone(m) => json!({"projectMilestoneId":m}),
        }
    }
}
pub fn execute_update_issue(
    req: UpdateIssueInputV1,
    env: &QueryRuntimeEnv<'_>,
) -> Result<Value, Error> {
    let id = &req.issue_id;
    let ctx = &req.expected_context;
    if !validate_safe_id(id) {
        return Err(Error::InvalidInput);
    }
    let auth = resolve_auth(
        req.secret_api_key.as_deref(),
        req.use_linear_idx_key,
        env.idx_config_override.as_deref(),
        env.probe_exe_override.as_deref(),
        &env.home_dir,
    );
    verify_context_identity(ctx, &auth)?;
    let m = &req.mutation;
    let key = auth
        .active_key
        .as_ref()
        .filter(|_| ctx.data_source != DataSourceMode::OrcaCli);
    let bin = resolve_orca_cli(req.orca_bin.as_deref());
    let ws = ctx.workspace_id.as_deref().unwrap_or_default();
    let primary = if let Some(k) = key {
        let q = format!(
            "mutation ChangeField($id:String!,$input:IssueUpdateInput!){{issueUpdate(id:$id,input:$input){{success issue{{{FIELDS}}}}}}}"
        );
        post_graphql(
            env.http,
            &k.key,
            &q,
            json!({"id":id,"input":m.gql()}),
            Duration::from_secs(15),
        )
        .ok()
        .filter(|v| v["issueUpdate"]["success"] == true)
        .and_then(|v| parse_graphql_issue_node(&v["issueUpdate"]["issue"]))
    } else {
        let args = match m {
            IssueFieldMutationV1::Priority(p) => {
                vec!["priority", "set", id, "--to", PRIORITIES[*p as usize]]
            }
            IssueFieldMutationV1::Assignee(Some(a)) => vec!["assignee", "set", id, "--to-id", a],
            IssueFieldMutationV1::Assignee(None) => vec!["assignee", "clear", id],
            IssueFieldMutationV1::Milestone(_) => return Err(Error::InvalidInput),
        };
        cli_json(env.runner, &bin, ws, &args, Duration::from_secs(80))
            .ok()
            .and_then(|v| {
                let i = &v["issue"];
                if i.get("priority").is_none() || i.get("assignee").is_none() {
                    return None;
                }
                parse_cli_issue(i)
            })
    };
    let mut issue = primary.filter(|i| i.id == *id && m.matches(i));
    let rechecked = issue.is_none();
    if rechecked {
        issue = if let Some(k) = key {
            fetch_issue_detail_graphql(env.http, &k.key, id, Duration::from_secs(10))
        } else {
            fetch_cli_issue_detail(env.runner, &bin, id, Some(ws), Duration::from_secs(12))
        }
        .ok()
        .filter(|i| i.id == *id);
    }
    let confirmed = issue.as_ref().is_some_and(|i| m.matches(i));
    let synced = match (key, issue.as_ref()) {
        (Some(k), Some(i)) => apply_issue_fields_to_cache(
            &env.cache_path,
            SnapshotPartitionRef {
                source_kind: k.source_kind,
                auth_fingerprint: &k.fingerprint,
                organization_id: ctx.organization_id.as_deref().unwrap_or_default(),
                project_id: &ctx.project_id,
            },
            i,
        ),
        (None, Some(_)) => true,
        _ => false,
    };
    Ok(json!(UpdateIssueOutputV1 {
        ok: confirmed,
        unconfirmed: !confirmed,
        issue: issue.clone().filter(|_| confirmed),
        rechecked,
        rechecked_issue: issue.filter(|_| rechecked),
        cache_synced: synced,
        diagnostic_code: (!confirmed).then_some(Error::WriteUnconfirmed)
    }))
}
