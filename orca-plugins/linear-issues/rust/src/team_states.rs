use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::{ActiveApiKey, ResolvedAuth, resolve_auth};
use crate::cache::{SnapshotPartitionRef, apply_team_states_to_cache};
use crate::cli::QueryRuntimeEnv;
use crate::graphql::{post_graphql, str_field as gql_str};
use crate::model::{
    DataSourceMode, MutationContextV1, ProbeErrorCode, RawLinearIssueV1, TeamStatesLoadStatusV1,
    WorkflowStateOptionV1, sanitize_hex_color,
};
use crate::orca_cli::{parse_cli_envelope, str_field as cli_str};
use crate::subprocess::{Clock, HttpClient, SubprocessRunner, resolve_orca_cli};

pub const QUERY_TOTAL_BUDGET_MS: i64 = 21_000;
const MIN_SUBREQUEST_BUDGET_MS: i64 = 1_500;
const SUBREQUEST_RESERVE_MS: i64 = 500;
const GRAPHQL_PER_CALL_CAP_MS: u64 = 8_000;
const CLI_INLINE_PER_CALL_CAP_MS: u64 = 4_000;
const CLI_INLINE_MAX_TEAMS: usize = 3;
const ON_DEMAND_BUDGET_MS: i64 = 12_000;
const MAX_STATE_PAGES: usize = 5;
const MAX_TEAM_BATCH: usize = 25;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamStatesInputV1 {
    #[serde(default)]
    pub team_id: Option<String>,
    pub team_key: String,
    pub expected_context: MutationContextV1,
    #[serde(default)]
    pub secret_api_key: Option<String>,
    #[serde(default = "default_true")]
    pub use_linear_idx_key: bool,
    #[serde(default)]
    pub orca_bin: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamStatesOutputV1 {
    pub ok: bool,
    pub team_key: String,
    pub states: Vec<WorkflowStateOptionV1>,
    pub diagnostic_code: Option<ProbeErrorCode>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TeamStatesFetchResult {
    pub states: BTreeMap<String, Vec<WorkflowStateOptionV1>>,
    pub status: BTreeMap<String, TeamStatesLoadStatusV1>,
}

pub fn data_source_from_kind(source_kind: &str) -> DataSourceMode {
    match source_kind {
        "graphql_secret" => DataSourceMode::GraphqlSecret,
        "graphql_linear_idx" => DataSourceMode::GraphqlLinearIdx,
        _ => DataSourceMode::None,
    }
}

pub fn compute_auth_state_token(active_key: Option<&ActiveApiKey>) -> String {
    match active_key {
        Some(k) => format!("{}:{}", k.source_kind, k.fingerprint),
        None => "no_api_key".to_string(),
    }
}

/// Shared strict identity verification used by both `team-states` and `update-state`.
pub fn verify_context_identity(
    expected: &MutationContextV1,
    auth: &ResolvedAuth,
) -> Result<(), ProbeErrorCode> {
    if expected.project_id.trim().is_empty() {
        return Err(ProbeErrorCode::InvalidInput);
    }
    match expected.data_source {
        DataSourceMode::GraphqlSecret | DataSourceMode::GraphqlLinearIdx => {
            if expected
                .organization_id
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
            {
                return Err(ProbeErrorCode::InvalidInput);
            }
        }
        DataSourceMode::OrcaCli => {
            let ws = expected
                .workspace_id
                .as_deref()
                .map(str::trim)
                .unwrap_or("");
            if ws.is_empty() || ws.starts_with('-') || ws.eq_ignore_ascii_case("all") {
                return Err(ProbeErrorCode::InvalidInput);
            }
        }
        DataSourceMode::CacheOffline | DataSourceMode::None => {
            return Err(ProbeErrorCode::InvalidInput);
        }
    }

    let current_token = compute_auth_state_token(auth.active_key.as_ref());
    if current_token != expected.auth_state_token {
        return Err(ProbeErrorCode::IdentityMismatch);
    }

    if matches!(
        expected.data_source,
        DataSourceMode::GraphqlSecret | DataSourceMode::GraphqlLinearIdx
    ) {
        let Some(active) = auth.active_key.as_ref() else {
            return Err(ProbeErrorCode::IdentityMismatch);
        };
        if data_source_from_kind(active.source_kind) != expected.data_source {
            return Err(ProbeErrorCode::IdentityMismatch);
        }
    }

    Ok(())
}

fn state_type_rank(state_type: &str) -> u8 {
    match state_type.trim().to_ascii_lowercase().as_str() {
        "triage" => 0,
        "backlog" => 1,
        "unstarted" => 2,
        "started" => 3,
        "completed" => 4,
        "canceled" => 5,
        "duplicate" => 6,
        _ => 7,
    }
}

pub fn sort_workflow_states(states: &mut [WorkflowStateOptionV1]) {
    states.sort_by(|a, b| {
        state_type_rank(&a.state_type)
            .cmp(&state_type_rank(&b.state_type))
            .then_with(|| a.position.total_cmp(&b.position))
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.id.cmp(&b.id))
    });
}

pub(crate) fn parse_workflow_state_node(node: &Value) -> Option<WorkflowStateOptionV1> {
    let id = gql_str(node, "id")?;
    let name = gql_str(node, "name")?;
    let state_type = gql_str(node, "type")
        .unwrap_or_else(|| "unstarted".to_string())
        .to_ascii_lowercase();
    let color = sanitize_hex_color(node.get("color").and_then(Value::as_str));
    let position = node
        .get("position")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);
    Some(WorkflowStateOptionV1 {
        id,
        name,
        state_type,
        color,
        position,
    })
}

pub(crate) fn remaining_call_timeout(
    clock: &dyn Clock,
    deadline_ms: i64,
    per_call_cap_ms: u64,
) -> Option<Duration> {
    let rem_ms = deadline_ms.saturating_sub(clock.now_epoch_ms());
    if rem_ms < MIN_SUBREQUEST_BUDGET_MS {
        return None;
    }
    let usable = rem_ms.saturating_sub(SUBREQUEST_RESERVE_MS).max(200) as u64;
    Some(Duration::from_millis(usable.min(per_call_cap_ms)))
}

enum SingleTeamFetchOutcome {
    Loaded(Vec<WorkflowStateOptionV1>),
    BudgetExhausted,
    Failed(ProbeErrorCode),
}

struct TeamPageSeed {
    states: Vec<WorkflowStateOptionV1>,
    start_cursor: Option<String>,
    start_page: usize,
}

fn fetch_single_team_states_graphql(
    http: &dyn HttpClient,
    api_key: &str,
    team_id: &str,
    expected_team_key: &str,
    seed: TeamPageSeed,
    clock: &dyn Clock,
    deadline_ms: i64,
) -> SingleTeamFetchOutcome {
    const QUERY: &str = "query TeamStatesPage($id: String!, $after: String) { team(id: $id) { id key states(first: 100, after: $after) { pageInfo { hasNextPage endCursor } nodes { id name type color position } } } }";

    let mut states = seed.states;
    let mut cursor = seed.start_cursor;

    for page in seed.start_page..MAX_STATE_PAGES {
        let Some(timeout) = remaining_call_timeout(clock, deadline_ms, GRAPHQL_PER_CALL_CAP_MS)
        else {
            return SingleTeamFetchOutcome::BudgetExhausted;
        };
        let data = match post_graphql(
            http,
            api_key,
            QUERY,
            json!({ "id": team_id, "after": cursor }),
            timeout,
        ) {
            Ok(d) => d,
            Err(code) => return SingleTeamFetchOutcome::Failed(code),
        };
        let Some(team) = data.get("team").filter(|v| v.is_object()) else {
            return SingleTeamFetchOutcome::Failed(ProbeErrorCode::NotFound);
        };
        let Some(returned_key) = gql_str(team, "key") else {
            return SingleTeamFetchOutcome::Failed(ProbeErrorCode::MalformedResponse);
        };
        if !returned_key.eq_ignore_ascii_case(expected_team_key) {
            return SingleTeamFetchOutcome::Failed(ProbeErrorCode::IdentityMismatch);
        }
        let Some(conn) = team.get("states") else {
            return SingleTeamFetchOutcome::Failed(ProbeErrorCode::MalformedResponse);
        };
        let Some(nodes) = conn.get("nodes").and_then(Value::as_array) else {
            return SingleTeamFetchOutcome::Failed(ProbeErrorCode::MalformedResponse);
        };
        for node in nodes {
            if let Some(st) = parse_workflow_state_node(node) {
                states.push(st);
            }
        }
        let has_next = conn
            .get("pageInfo")
            .and_then(|p| p.get("hasNextPage"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let next_cursor = conn.get("pageInfo").and_then(|p| gql_str(p, "endCursor"));
        if has_next {
            if page + 1 == MAX_STATE_PAGES || next_cursor.is_none() {
                return SingleTeamFetchOutcome::Failed(ProbeErrorCode::GraphqlError);
            }
            cursor = next_cursor;
        } else {
            sort_workflow_states(&mut states);
            return SingleTeamFetchOutcome::Loaded(states);
        }
    }

    SingleTeamFetchOutcome::Failed(ProbeErrorCode::GraphqlError)
}

pub fn fetch_teams_states_graphql(
    http: &dyn HttpClient,
    api_key: &str,
    issues: &[RawLinearIssueV1],
    clock: &dyn Clock,
    deadline_ms: i64,
) -> TeamStatesFetchResult {
    const BATCH_QUERY: &str = "query TeamsStatesByIds($ids: [ID!], $after: String) { teams(first: 25, after: $after, filter: { id: { in: $ids } }) { pageInfo { hasNextPage endCursor } nodes { id key states(first: 100) { pageInfo { hasNextPage endCursor } nodes { id name type color position } } } } }";

    let mut result = TeamStatesFetchResult::default();
    let mut team_ids_by_key: BTreeMap<String, Option<String>> = BTreeMap::new();
    for iss in issues {
        let tk = iss.team_key.trim();
        if tk.is_empty() {
            continue;
        }
        let entry = team_ids_by_key.entry(tk.to_string()).or_insert(None);
        if entry.is_none() && iss.team_id.is_some() {
            *entry = iss.team_id.clone();
        }
    }

    let id_pairs: Vec<(String, String)> = team_ids_by_key
        .iter()
        .filter_map(|(k, id_opt)| id_opt.as_ref().map(|id| (id.clone(), k.clone())))
        .collect();

    let mut budget_hit = false;
    for chunk in id_pairs.chunks(MAX_TEAM_BATCH) {
        if budget_hit {
            break;
        }
        let ids: Vec<String> = chunk.iter().map(|(id, _)| id.clone()).collect();
        let mut cursor: Option<String> = None;

        for page in 0..MAX_STATE_PAGES {
            let Some(timeout) = remaining_call_timeout(clock, deadline_ms, GRAPHQL_PER_CALL_CAP_MS)
            else {
                budget_hit = true;
                break;
            };
            let data = match post_graphql(
                http,
                api_key,
                BATCH_QUERY,
                json!({ "ids": ids, "after": cursor }),
                timeout,
            ) {
                Ok(d) => d,
                Err(_) => {
                    for (_, tk) in chunk {
                        result
                            .status
                            .entry(tk.clone())
                            .or_insert(TeamStatesLoadStatusV1::Failed);
                    }
                    break;
                }
            };
            let Some(conn) = data.get("teams") else {
                break;
            };
            let Some(nodes) = conn.get("nodes").and_then(Value::as_array) else {
                break;
            };

            for team in nodes {
                let Some(tid) = gql_str(team, "id") else {
                    continue;
                };
                let Some(tkey) = gql_str(team, "key") else {
                    continue;
                };
                let Some(st_conn) = team.get("states") else {
                    continue;
                };
                let mut first_states: Vec<WorkflowStateOptionV1> = st_conn
                    .get("nodes")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(parse_workflow_state_node).collect())
                    .unwrap_or_default();
                let st_has_next = st_conn
                    .get("pageInfo")
                    .and_then(|p| p.get("hasNextPage"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let st_cursor = st_conn
                    .get("pageInfo")
                    .and_then(|p| gql_str(p, "endCursor"));

                if st_has_next && st_cursor.is_none() {
                    result.status.insert(tkey, TeamStatesLoadStatusV1::Failed);
                    continue;
                }
                if !st_has_next {
                    sort_workflow_states(&mut first_states);
                    result.states.insert(tkey.clone(), first_states);
                    result.status.insert(tkey, TeamStatesLoadStatusV1::Loaded);
                } else {
                    match fetch_single_team_states_graphql(
                        http,
                        api_key,
                        &tid,
                        &tkey,
                        TeamPageSeed {
                            states: first_states,
                            start_cursor: st_cursor,
                            start_page: 1,
                        },
                        clock,
                        deadline_ms,
                    ) {
                        SingleTeamFetchOutcome::Loaded(all_states) => {
                            result.states.insert(tkey.clone(), all_states);
                            result.status.insert(tkey, TeamStatesLoadStatusV1::Loaded);
                        }
                        SingleTeamFetchOutcome::BudgetExhausted => {
                            result.status.insert(tkey, TeamStatesLoadStatusV1::Missing);
                            budget_hit = true;
                        }
                        SingleTeamFetchOutcome::Failed(_) => {
                            result.status.insert(tkey, TeamStatesLoadStatusV1::Failed);
                        }
                    }
                }
            }

            let has_next = conn
                .get("pageInfo")
                .and_then(|p| p.get("hasNextPage"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let next_cursor = conn.get("pageInfo").and_then(|p| gql_str(p, "endCursor"));
            if has_next && page + 1 < MAX_STATE_PAGES && next_cursor.is_some() {
                cursor = next_cursor;
            } else {
                break;
            }
        }
    }

    for tk in team_ids_by_key.keys() {
        result
            .status
            .entry(tk.clone())
            .or_insert(TeamStatesLoadStatusV1::Missing);
    }
    result
}

fn fetch_single_team_states_cli(
    runner: &dyn SubprocessRunner,
    orca_bin: &str,
    workspace_id: &str,
    team_key: &str,
    timeout: Duration,
) -> Result<Vec<WorkflowStateOptionV1>, ProbeErrorCode> {
    let args = [
        "linear",
        "team",
        "states",
        "--team",
        team_key,
        "--workspace",
        workspace_id,
        "--json",
    ];
    let out = runner.run(orca_bin, &args, &[], None, timeout)?;
    if out.status_code != Some(0) {
        return Err(ProbeErrorCode::SubprocessFailed);
    }
    let result = parse_cli_envelope(&out.stdout)?;
    let returned_key = result
        .get("team")
        .and_then(|t| cli_str(t, "key"))
        .ok_or(ProbeErrorCode::MalformedResponse)?;
    if !returned_key.eq_ignore_ascii_case(team_key) {
        return Err(ProbeErrorCode::IdentityMismatch);
    }
    let arr = result
        .get("states")
        .and_then(Value::as_array)
        .ok_or(ProbeErrorCode::MalformedResponse)?;
    let mut states: Vec<WorkflowStateOptionV1> =
        arr.iter().filter_map(parse_workflow_state_node).collect();
    sort_workflow_states(&mut states);
    Ok(states)
}

pub fn fetch_cli_inline_team_states(
    runner: &dyn SubprocessRunner,
    orca_bin: &str,
    workspace_id: &str,
    issues: &[RawLinearIssueV1],
    clock: &dyn Clock,
    deadline_ms: i64,
) -> TeamStatesFetchResult {
    let mut result = TeamStatesFetchResult::default();
    let team_keys: BTreeSet<String> = issues
        .iter()
        .map(|i| i.team_key.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect();
    let ws = workspace_id.trim();
    if ws.is_empty() || ws.eq_ignore_ascii_case("all") {
        for tk in team_keys {
            result.status.insert(tk, TeamStatesLoadStatusV1::Missing);
        }
        return result;
    }

    for (idx, tk) in team_keys.into_iter().enumerate() {
        if idx >= CLI_INLINE_MAX_TEAMS {
            result.status.insert(tk, TeamStatesLoadStatusV1::Missing);
            continue;
        }
        let Some(timeout) = remaining_call_timeout(clock, deadline_ms, CLI_INLINE_PER_CALL_CAP_MS)
        else {
            result.status.insert(tk, TeamStatesLoadStatusV1::Missing);
            continue;
        };
        match fetch_single_team_states_cli(runner, orca_bin, ws, &tk, timeout) {
            Ok(states) => {
                result.states.insert(tk.clone(), states);
                result.status.insert(tk, TeamStatesLoadStatusV1::Loaded);
            }
            Err(_) => {
                result.status.insert(tk, TeamStatesLoadStatusV1::Failed);
            }
        }
    }
    result
}

fn validate_safe_token(raw: &str, max_len: usize) -> bool {
    let s = raw.trim();
    !s.is_empty()
        && s.len() <= max_len
        && !s.starts_with('-')
        && !s
            .bytes()
            .any(|b| b <= 0x1F || b == 0x7F || b.is_ascii_whitespace())
}

pub fn sanitized_team_states_error_message(code: ProbeErrorCode) -> &'static str {
    match code {
        ProbeErrorCode::InvalidInput => "Invalid team identifier or context.",
        ProbeErrorCode::IdentityMismatch => {
            "Linear credentials or project changed; refreshing state list."
        }
        ProbeErrorCode::DeadlineExceeded => "Timed out loading workflow states.",
        ProbeErrorCode::HttpUnauthorized => "Linear authentication failed while loading states.",
        ProbeErrorCode::HttpForbidden => "Insufficient permissions to read team workflow states.",
        ProbeErrorCode::HttpRateLimited => "Linear API rate limit reached; try again shortly.",
        ProbeErrorCode::NotFound => "Linear team was not found in the active account.",
        _ => "Failed to load workflow states for this team.",
    }
}

fn resolve_team_id_by_key_graphql(
    http: &dyn HttpClient,
    api_key: &str,
    team_key: &str,
    timeout: Duration,
) -> Result<String, ProbeErrorCode> {
    const QUERY: &str = "query TeamByKey($key: String!) { teams(first: 5, filter: { key: { eq: $key } }) { nodes { id key } } }";
    let data = post_graphql(http, api_key, QUERY, json!({ "key": team_key }), timeout)?;
    let nodes = data
        .get("teams")
        .and_then(|t| t.get("nodes"))
        .and_then(Value::as_array)
        .ok_or(ProbeErrorCode::MalformedResponse)?;
    nodes
        .iter()
        .find_map(|n| {
            let k = gql_str(n, "key")?;
            if k.eq_ignore_ascii_case(team_key) {
                gql_str(n, "id")
            } else {
                None
            }
        })
        .ok_or(ProbeErrorCode::NotFound)
}

pub fn execute_team_states(
    input: &TeamStatesInputV1,
    env: &QueryRuntimeEnv<'_>,
) -> TeamStatesOutputV1 {
    let err_out = |code: ProbeErrorCode| TeamStatesOutputV1 {
        ok: false,
        team_key: input.team_key.trim().to_string(),
        states: Vec::new(),
        diagnostic_code: Some(code),
        message: Some(sanitized_team_states_error_message(code).to_string()),
    };

    if !validate_safe_token(&input.team_key, 32) {
        return err_out(ProbeErrorCode::InvalidInput);
    }
    if let Some(ref tid) = input.team_id
        && !validate_safe_token(tid, 128)
    {
        return err_out(ProbeErrorCode::InvalidInput);
    }

    let auth = resolve_auth(
        input.secret_api_key.as_deref(),
        input.use_linear_idx_key,
        env.idx_config_override.as_deref(),
        env.probe_exe_override.as_deref(),
        &env.home_dir,
    );
    if let Err(code) = verify_context_identity(&input.expected_context, &auth) {
        return err_out(code);
    }

    let team_key = input.team_key.trim();
    let deadline_ms = env.clock.now_epoch_ms().saturating_add(ON_DEMAND_BUDGET_MS);

    match input.expected_context.data_source {
        DataSourceMode::GraphqlSecret | DataSourceMode::GraphqlLinearIdx => {
            let Some(active_key) = auth.active_key.as_ref() else {
                return err_out(ProbeErrorCode::IdentityMismatch);
            };
            let team_id = match input
                .team_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(id) => id.to_string(),
                None => {
                    let Some(timeout) =
                        remaining_call_timeout(env.clock, deadline_ms, GRAPHQL_PER_CALL_CAP_MS)
                    else {
                        return err_out(ProbeErrorCode::DeadlineExceeded);
                    };
                    match resolve_team_id_by_key_graphql(
                        env.http,
                        &active_key.key,
                        team_key,
                        timeout,
                    ) {
                        Ok(id) => id,
                        Err(code) => return err_out(code),
                    }
                }
            };
            match fetch_single_team_states_graphql(
                env.http,
                &active_key.key,
                &team_id,
                team_key,
                TeamPageSeed {
                    states: Vec::new(),
                    start_cursor: None,
                    start_page: 0,
                },
                env.clock,
                deadline_ms,
            ) {
                SingleTeamFetchOutcome::Loaded(states) => {
                    if let Some(org_id) = input.expected_context.organization_id.as_deref() {
                        let _ = apply_team_states_to_cache(
                            &env.cache_path,
                            SnapshotPartitionRef {
                                source_kind: active_key.source_kind,
                                auth_fingerprint: &active_key.fingerprint,
                                organization_id: org_id,
                                project_id: &input.expected_context.project_id,
                            },
                            team_key,
                            states.clone(),
                        );
                    }
                    TeamStatesOutputV1 {
                        ok: true,
                        team_key: team_key.to_string(),
                        states,
                        diagnostic_code: None,
                        message: None,
                    }
                }
                SingleTeamFetchOutcome::BudgetExhausted => {
                    err_out(ProbeErrorCode::DeadlineExceeded)
                }
                SingleTeamFetchOutcome::Failed(code) => err_out(code),
            }
        }
        DataSourceMode::OrcaCli => {
            let ws_id = input
                .expected_context
                .workspace_id
                .as_deref()
                .unwrap_or("")
                .trim();
            let orca_bin = resolve_orca_cli(input.orca_bin.as_deref());
            match fetch_single_team_states_cli(
                env.runner,
                &orca_bin,
                ws_id,
                team_key,
                Duration::from_millis(ON_DEMAND_BUDGET_MS as u64),
            ) {
                Ok(states) => TeamStatesOutputV1 {
                    ok: true,
                    team_key: team_key.to_string(),
                    states,
                    diagnostic_code: None,
                    message: None,
                },
                Err(code) => err_out(code),
            }
        }
        _ => err_out(ProbeErrorCode::InvalidInput),
    }
}

pub fn verify_create_identity(
    ctx: &crate::model::CreateContextV1,
    auth: &ResolvedAuth,
) -> Result<(), ProbeErrorCode> {
    verify_context_identity(
        &MutationContextV1 {
            data_source: ctx.data_source,
            auth_state_token: ctx.auth_state_token.clone(),
            organization_id: ctx.organization_id.clone(),
            workspace_id: ctx.workspace_id.clone(),
            project_id: ctx.project_id.clone().unwrap_or_else(|| "unmapped".into()),
        },
        auth,
    )
}
