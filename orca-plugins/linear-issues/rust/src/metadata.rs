use crate::{
    auth::{ResolvedAuth, resolve_auth},
    cli::QueryRuntimeEnv,
    graphql::{MAX_PAGES, post_graphql, str_field},
    model::*,
    orca_cli::{cli_json, team_rows},
    subprocess::{HttpClient, resolve_orca_cli},
    team_states::{
        parse_workflow_state_node, remaining_call_timeout, sort_workflow_states,
        verify_create_identity,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
type Error = ProbeErrorCode;
type Result<T> = std::result::Result<T, Error>;
pub type TeamMemberOptionV1 = IssueAssigneeV1;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LinearTeamSummaryV1 {
    pub id: String,
    pub key: String,
    pub name: String,
    pub workspace_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CreateContextV1 {
    pub data_source: DataSourceMode,
    pub auth_state_token: String,
    pub organization_id: Option<String>,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TeamMetadataLoadStatusV1 {
    Loaded,
    Failed,
    Deferred,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Metadata {
    pub teams: Vec<LinearTeamSummaryV1>,
    pub teams_truncated: bool,
    pub projects: Vec<LinearProjectSummaryV1>,
    pub team_members: BTreeMap<String, Vec<TeamMemberOptionV1>>,
    pub team_labels: BTreeMap<String, Vec<IssueLabelV1>>,
    pub team_metadata_status: BTreeMap<String, TeamMetadataLoadStatusV1>,
    pub metadata_fetched_at_ms: i64,
    pub metadata_complete: bool,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataCache {
    pub orca_project_key: String,
    pub matched_project: LinearProjectSummaryV1,
    pub binding_source: BindingSource,
    #[serde(default)]
    pub projects_truncated: bool,
    #[serde(flatten)]
    pub metadata: Metadata,
    pub team_states: BTreeMap<String, Vec<WorkflowStateOptionV1>>,
    pub team_states_status: BTreeMap<String, TeamStatesLoadStatusV1>,
}
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct TeamRows {
    pub states: Vec<WorkflowStateOptionV1>,
    pub members: Vec<TeamMemberOptionV1>,
    pub labels: Vec<IssueLabelV1>,
}
impl Metadata {
    pub fn insert(&mut self, k: &str, rows: &TeamRows) {
        self.team_members.insert(k.into(), rows.members.clone());
        self.team_labels.insert(k.into(), rows.labels.clone());
        self.team_metadata_status
            .insert(k.into(), TeamMetadataLoadStatusV1::Loaded);
    }
    pub fn fresh(&self, now: i64) -> bool {
        self.metadata_complete
            && self.metadata_fetched_at_ms > 0
            && (0..=600_000).contains(&now.saturating_sub(self.metadata_fetched_at_ms))
    }
}
pub fn team_ids(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| str_field(n, "id"))
        .collect()
}
pub(crate) fn team(v: &Value, workspace_id: Option<String>) -> Option<LinearTeamSummaryV1> {
    Some(LinearTeamSummaryV1 {
        id: str_field(v, "id")?,
        key: str_field(v, "key")?,
        name: str_field(v, "name").or_else(|| str_field(v, "key"))?,
        workspace_id,
    })
}
pub(crate) fn catalog_teams(
    http: &dyn HttpClient,
    key: &str,
    first: &Value,
    timeout: Duration,
) -> (Vec<LinearTeamSummaryV1>, bool) {
    let mut conn = first.clone();
    let mut teams = vec![];
    for page in 0..MAX_PAGES {
        if let Some(nodes) = conn["nodes"].as_array() {
            teams.extend(nodes.iter().filter_map(|n| team(n, None)))
        } else {
            break;
        }
        if conn["pageInfo"]["hasNextPage"] != true {
            return (teams, false);
        }
        let Some(cursor) = str_field(&conn["pageInfo"], "endCursor") else {
            break;
        };
        if page + 1 == MAX_PAGES {
            break;
        }
        let Ok(v) = post_graphql(
            http,
            key,
            "query MoreTeams($after:String!){teams(first:100,after:$after){nodes{id key name} pageInfo{hasNextPage endCursor}}}",
            json!({"after":cursor}),
            timeout,
        ) else {
            break;
        };
        conn = v["teams"].clone();
    }
    (teams, true)
}
fn member(n: &Value) -> Option<TeamMemberOptionV1> {
    Some(TeamMemberOptionV1 {
        id: str_field(n, "id")?,
        name: str_field(n, "name").or_else(|| str_field(n, "displayName"))?,
        display_name: str_field(n, "displayName"),
    })
}
fn label(n: &Value) -> Option<IssueLabelV1> {
    Some(IssueLabelV1 {
        id: str_field(n, "id")?,
        name: str_field(n, "name")?,
        color: sanitize_hex_color(n["color"].as_str()),
    })
}

pub struct Source<'a> {
    pub env: &'a QueryRuntimeEnv<'a>,
    pub key: Option<&'a str>,
    pub bin: String,
    pub workspace: &'a str,
    pub deadline: i64,
}
impl<'a> Source<'a> {
    pub fn timeout(&self) -> Result<Duration> {
        remaining_call_timeout(self.env.clock, self.deadline, 5000).ok_or(Error::DeadlineExceeded)
    }
    fn pages(
        &self,
        id: &str,
        expected_key: Option<&str>,
        field: &str,
        fields: &str,
    ) -> Result<Vec<Value>> {
        let root = if expected_key.is_some() {
            "team"
        } else {
            "project"
        };
        let q = format!(
            "query Options($id:String!,$after:String){{ {root}(id:$id){{id {} {field}(first:100,after:$after){{nodes{{{fields}}} pageInfo{{hasNextPage endCursor}}}} }} }}",
            if root == "team" { "key" } else { "" }
        );
        let mut all = vec![];
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let data = post_graphql(
                self.env.http,
                self.key.ok_or(Error::InvalidInput)?,
                &q,
                json!({"id":id,"after":cursor}),
                self.timeout()?,
            )?;
            let row = &data[root];
            if row["id"] != id || expected_key.is_some_and(|k| row["key"] != k) {
                return Err(Error::IdentityMismatch);
            }
            let conn = &row[field];
            all.extend(
                conn["nodes"]
                    .as_array()
                    .ok_or(Error::MalformedResponse)?
                    .iter()
                    .cloned(),
            );
            if conn["pageInfo"]["hasNextPage"] == false {
                return Ok(all);
            }
            let next = str_field(&conn["pageInfo"], "endCursor").ok_or(Error::GraphqlError)?;
            if cursor.as_ref() == Some(&next) {
                break;
            }
            cursor = Some(next);
        }
        Err(Error::GraphqlError)
    }
    pub fn milestones(&self, id: &str) -> Result<Vec<MilestoneOptionV1>> {
        self.pages(id, None, "projectMilestones", "id name sortOrder")?
            .into_iter()
            .map(|n| serde_json::from_value(n).map_err(|_| Error::MalformedResponse))
            .collect()
    }
    fn fetch(&self, t: &LinearTeamSummaryV1, field: &str, cols: &str) -> Result<Vec<Value>> {
        if self.key.is_some() {
            self.pages(&t.id, Some(&t.key), field, cols)
        } else {
            let v = cli_json(
                self.env.runner,
                &self.bin,
                self.workspace,
                &["team", field, "--team", &t.id],
                self.timeout()?,
            )?;
            team_rows(&v, t, field)
        }
    }
    pub fn rows(
        &self,
        t: &LinearTeamSummaryV1,
        known: Option<&Vec<WorkflowStateOptionV1>>,
    ) -> Result<TeamRows> {
        let mut states = if let Some(rows) = known {
            rows.clone()
        } else {
            self.fetch(t, "states", "id name type position color")?
                .iter()
                .filter_map(parse_workflow_state_node)
                .collect()
        };
        sort_workflow_states(&mut states);
        let members = self
            .fetch(t, "members", "id name displayName")?
            .iter()
            .filter_map(member)
            .collect();
        let labels = self
            .fetch(t, "labels", "id name color")?
            .iter()
            .filter_map(label)
            .collect();
        Ok(TeamRows {
            states,
            members,
            labels,
        })
    }
    pub fn fill(
        &self,
        m: &mut Metadata,
        p: &LinearProjectSummaryV1,
        issues: &[RawLinearIssueV1],
        states: &mut BTreeMap<String, Vec<WorkflowStateOptionV1>>,
        status: &mut BTreeMap<String, TeamStatesLoadStatusV1>,
    ) -> bool {
        let mut complete = !m.teams_truncated && !m.teams.is_empty();
        let mut count = 0;
        for t in m.teams.clone() {
            if !p.team_ids.contains(&t.id) && !issues.iter().any(|i| i.team_key == t.key)
                || self.key.is_none() && count >= 3
            {
                m.team_metadata_status
                    .insert(t.key, TeamMetadataLoadStatusV1::Deferred);
                continue;
            }
            count += 1;
            match self.rows(&t, states.get(&t.key)) {
                Ok(rows) => {
                    m.insert(&t.key, &rows);
                    states.insert(t.key.clone(), rows.states);
                    status.insert(t.key, TeamStatesLoadStatusV1::Loaded);
                }
                Err(_) => {
                    m.team_metadata_status
                        .insert(t.key, TeamMetadataLoadStatusV1::Failed);
                    complete = false
                }
            }
        }
        complete
            && p.team_ids
                .iter()
                .all(|id| m.teams.iter().any(|t| t.id == *id))
            && issues
                .iter()
                .all(|i| m.teams.iter().any(|t| t.key == i.team_key))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub expected_create_context: CreateContextV1,
    pub secret_api_key: Option<String>,
    #[serde(default = "default_true")]
    pub use_linear_idx_key: bool,
    pub orca_bin: Option<String>,
}
pub(crate) fn default_true() -> bool {
    true
}
impl Connection {
    pub fn verify(&self, env: &QueryRuntimeEnv<'_>) -> Result<ResolvedAuth> {
        let auth = resolve_auth(
            self.secret_api_key.as_deref(),
            self.use_linear_idx_key,
            env.idx_config_override.as_deref(),
            env.probe_exe_override.as_deref(),
            &env.home_dir,
        );
        verify_create_identity(&self.expected_create_context, &auth)?;
        Ok(auth)
    }
    pub fn source<'a>(
        &'a self,
        auth: &'a ResolvedAuth,
        env: &'a QueryRuntimeEnv<'a>,
        budget: i64,
    ) -> Source<'a> {
        let ctx = &self.expected_create_context;
        Source {
            env,
            key: if ctx.data_source == DataSourceMode::OrcaCli {
                None
            } else {
                auth.active_key.as_ref().map(|a| a.key.as_str())
            },
            workspace: ctx.workspace_id.as_deref().unwrap_or_default(),
            bin: resolve_orca_cli(self.orca_bin.as_deref()),
            deadline: env.clock.now_epoch_ms() + budget,
        }
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamRequest {
    #[serde(flatten)]
    pub conn: Connection,
    pub team_id: String,
    pub team_key: String,
    pub project_id: Option<String>,
}
pub fn execute_team_metadata(req: TeamRequest, env: &QueryRuntimeEnv<'_>) -> Result<Value> {
    let auth = req.conn.verify(env)?;
    let src = req.conn.source(&auth, env, 20000);
    if !crate::issue_update::validate_safe_id(&req.team_id)
        || !crate::issue_update::validate_safe_id(&req.team_key)
    {
        return Err(Error::InvalidInput);
    }
    let t = LinearTeamSummaryV1 {
        id: req.team_id,
        key: req.team_key,
        name: String::new(),
        workspace_id: None,
    };
    let rows = src.rows(&t, None)?;
    let mut out = serde_json::to_value(&rows).map_err(|_| Error::MalformedResponse)?;
    let ctx = &req.conn.expected_create_context;
    if let Some(pid) = req.project_id.as_deref()
        && src.key.is_some()
    {
        out["milestones"] = json!(src.milestones(pid)?)
    }
    if src.key.is_some()
        && let (Some(key), Some(org), Some(pid)) = (
            auth.active_key,
            ctx.organization_id.as_deref(),
            ctx.project_id.as_deref(),
        )
    {
        crate::cache::apply_team_metadata_to_cache(
            &env.cache_path,
            crate::cache::SnapshotPartitionRef {
                source_kind: key.source_kind,
                auth_fingerprint: &key.fingerprint,
                organization_id: org,
                project_id: pid,
            },
            &t.key,
            &rows,
        );
    }
    out["ok"] = json!(true);
    Ok(out)
}
