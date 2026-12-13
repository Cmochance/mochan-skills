use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::resolve_auth;
use crate::cache::{SnapshotPartitionRef, apply_state_update_to_cache};
use crate::cli::QueryRuntimeEnv;
use crate::graphql::{fetch_issue_detail_graphql, post_graphql, str_field as gql_str};
use crate::model::{
    DataSourceMode, IssueStateV1, MutationContextV1, ProbeErrorCode, sanitize_hex_color,
};
use crate::orca_cli::{fetch_cli_issue_detail, str_field as cli_str};
use crate::subprocess::resolve_orca_cli;
use crate::team_states::verify_context_identity;

const GRAPHQL_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const GRAPHQL_RECHECK_TIMEOUT: Duration = Duration::from_secs(10);
const CLI_WRITE_TIMEOUT: Duration = Duration::from_secs(80);
const CLI_RECHECK_TIMEOUT: Duration = Duration::from_secs(12);

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStateInputV1 {
    pub issue_id: String,
    pub state_id: String,
    #[serde(default)]
    pub state_name: Option<String>,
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
pub struct UpdateStateOutputV1 {
    #[serde(default)]
    pub rechecked: bool,
    #[serde(default)]
    pub rechecked_issue: Option<crate::model::RawLinearIssueV1>,
    pub ok: bool,
    pub unconfirmed: bool,
    pub removed_from_open: bool,
    pub cache_synced: bool,
    pub state: Option<IssueStateV1>,
    pub diagnostic_code: Option<ProbeErrorCode>,
    pub message: Option<String>,
}

fn is_valid_id(raw: &str) -> bool {
    let s = raw.trim();
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && !s
            .bytes()
            .any(|b| b <= 0x1F || b == 0x7F || b.is_ascii_whitespace())
}

pub fn validate_mutation_ids(issue_id: &str, state_id: &str) -> Result<(), ProbeErrorCode> {
    if is_valid_id(issue_id) && is_valid_id(state_id) {
        Ok(())
    } else {
        Err(ProbeErrorCode::InvalidInput)
    }
}

/// Closed-set static error messages: NEVER leak upstream response bodies or tokens.
pub fn sanitized_mutation_error_message(code: ProbeErrorCode) -> &'static str {
    match code {
        ProbeErrorCode::InvalidInput => "Invalid issue or workflow state identifier.",
        ProbeErrorCode::IdentityMismatch => {
            "Linear credentials or project changed before update; refresh and try again."
        }
        ProbeErrorCode::WriteUnconfirmed => {
            "State update could not be confirmed; refreshing current issue state."
        }
        ProbeErrorCode::DeadlineExceeded => {
            "State update timed out before confirmation; refreshing current issue state."
        }
        ProbeErrorCode::HttpUnauthorized => "Linear authentication failed; check your API key.",
        ProbeErrorCode::HttpForbidden => "Insufficient permissions to update this Linear issue.",
        ProbeErrorCode::HttpRateLimited => "Linear API rate limit reached; try again shortly.",
        ProbeErrorCode::NotFound => "Issue or target workflow state was not found in Linear.",
        ProbeErrorCode::CliUnavailable => "Orca CLI is unavailable for Linear state update.",
        ProbeErrorCode::CacheIoError => "State saved, but local cache synchronization failed.",
        ProbeErrorCode::InvalidApiKey => "Configured Linear Personal API Key is invalid.",
        ProbeErrorCode::UnsafeHeaderOrPayload | ProbeErrorCode::RedirectRefused => {
            "Blocked unsafe Linear request while updating issue state."
        }
        ProbeErrorCode::HttpStatusFailure
        | ProbeErrorCode::MalformedResponse
        | ProbeErrorCode::GraphqlError
        | ProbeErrorCode::SubprocessFailed => {
            "Failed to update Linear issue state; try again shortly."
        }
    }
}

fn is_closed_state_type(state_type: &str) -> bool {
    matches!(
        state_type.trim().to_ascii_lowercase().as_str(),
        "completed" | "canceled" | "duplicate"
    )
}

fn fail_output(code: ProbeErrorCode, unconfirmed: bool) -> UpdateStateOutputV1 {
    UpdateStateOutputV1 {
        rechecked: false,
        rechecked_issue: None,
        ok: false,
        unconfirmed,
        removed_from_open: false,
        cache_synced: false,
        state: None,
        diagnostic_code: Some(code),
        message: Some(sanitized_mutation_error_message(code).to_string()),
    }
}

struct ConfirmedWrite {
    state: IssueStateV1,
    updated_at: Option<String>,
}

fn parse_confirmed_state(state_obj: &Value, expected_state_id: &str) -> Option<IssueStateV1> {
    let id = gql_str(state_obj, "id")?;
    if id != expected_state_id {
        return None;
    }
    let name = gql_str(state_obj, "name").unwrap_or_else(|| "Unknown".to_string());
    let state_type = gql_str(state_obj, "type")
        .unwrap_or_else(|| "unstarted".to_string())
        .to_ascii_lowercase();
    let color = sanitize_hex_color(state_obj.get("color").and_then(Value::as_str));
    Some(IssueStateV1 {
        id,
        name,
        state_type,
        color,
    })
}

fn is_deterministic_graphql_reject(code: ProbeErrorCode) -> bool {
    matches!(
        code,
        ProbeErrorCode::HttpUnauthorized
            | ProbeErrorCode::HttpForbidden
            | ProbeErrorCode::HttpRateLimited
            | ProbeErrorCode::InvalidInput
            | ProbeErrorCode::UnsafeHeaderOrPayload
            | ProbeErrorCode::RedirectRefused
    )
}

fn execute_graphql_update(
    issue_id: &str,
    state_id: &str,
    api_key: &str,
    env: &QueryRuntimeEnv<'_>,
    check: &mut Option<Option<crate::model::RawLinearIssueV1>>,
) -> Result<ConfirmedWrite, (ProbeErrorCode, bool)> {
    const MUTATION: &str = "mutation IssueUpdateState($id: String!, $stateId: String!) { issueUpdate(id: $id, input: { stateId: $stateId }) { success issue { id identifier updatedAt state { id name type color } } } }";

    let primary = post_graphql(
        env.http,
        api_key,
        MUTATION,
        json!({ "id": issue_id, "stateId": state_id }),
        GRAPHQL_WRITE_TIMEOUT,
    );

    match primary {
        Ok(data) => {
            let upd = data.get("issueUpdate");
            let success = upd
                .and_then(|u| u.get("success"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if success
                && let Some(issue) = upd.and_then(|u| u.get("issue"))
                && gql_str(issue, "id").as_deref() == Some(issue_id)
                && let Some(st_obj) = issue.get("state")
                && let Some(confirmed) = parse_confirmed_state(st_obj, state_id)
            {
                return Ok(ConfirmedWrite {
                    state: confirmed,
                    updated_at: gql_str(issue, "updatedAt"),
                });
            }
        }
        Err(code) if is_deterministic_graphql_reject(code) => {
            return Err((code, false));
        }
        Err(_) => {}
    }

    // Single same-key read-only recheck (NEVER auto-retry write)
    *check = Some(
        fetch_issue_detail_graphql(env.http, api_key, issue_id, GRAPHQL_RECHECK_TIMEOUT)
            .ok()
            .filter(|i| i.id == issue_id),
    );
    if let Some(Some(issue)) = check.clone()
        && issue.state.id == state_id
    {
        return Ok(ConfirmedWrite {
            state: issue.state,
            updated_at: Some(issue.updated_at),
        });
    }

    Err((ProbeErrorCode::WriteUnconfirmed, true))
}

fn map_deterministic_cli_error(code_str: &str) -> Option<ProbeErrorCode> {
    match code_str {
        "invalid_argument"
        | "linear_issue_required"
        | "linear_invalid_workspace"
        | "linear_invalid_state" => Some(ProbeErrorCode::InvalidInput),
        "linear_not_connected" | "linear_auth_expired" => Some(ProbeErrorCode::HttpUnauthorized),
        "linear_permission_denied" => Some(ProbeErrorCode::HttpForbidden),
        "linear_rate_limited" => Some(ProbeErrorCode::HttpRateLimited),
        "linear_issue_not_found" => Some(ProbeErrorCode::NotFound),
        _ => None,
    }
}

fn execute_cli_update(
    issue_id: &str,
    state_id: &str,
    workspace_id: &str,
    orca_bin: &str,
    env: &QueryRuntimeEnv<'_>,
    check: &mut Option<Option<crate::model::RawLinearIssueV1>>,
) -> Result<ConfirmedWrite, (ProbeErrorCode, bool)> {
    let args = [
        "linear",
        "status",
        "set",
        issue_id,
        "--to",
        state_id,
        "--workspace",
        workspace_id,
        "--json",
    ];

    match env
        .runner
        .run(orca_bin, &args, &[], None, CLI_WRITE_TIMEOUT)
    {
        Ok(out) => {
            if let Ok(parsed) = serde_json::from_slice::<Value>(&out.stdout) {
                if out.status_code == Some(0)
                    && parsed.get("ok").and_then(Value::as_bool) == Some(true)
                    && let Some(result) = parsed.get("result")
                    && let Some(issue) = result.get("issue")
                    && cli_str(issue, "id").as_deref() == Some(issue_id)
                    && let Some(st_obj) = result.get("state")
                    && let Some(confirmed) = parse_confirmed_state(st_obj, state_id)
                {
                    return Ok(ConfirmedWrite {
                        state: confirmed,
                        updated_at: None,
                    });
                }
                if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
                    let err_code = parsed
                        .get("error")
                        .and_then(|e| cli_str(e, "code"))
                        .or_else(|| cli_str(&parsed, "code"));
                    if let Some(code_str) = err_code.as_deref()
                        && let Some(mapped) = map_deterministic_cli_error(code_str)
                    {
                        return Err((mapped, false));
                    }
                }
            }
        }
        Err(ProbeErrorCode::CliUnavailable) => {
            return Err((ProbeErrorCode::CliUnavailable, false));
        }
        Err(_) => {}
    }

    // Single same-workspace read-only recheck (NEVER auto-retry status set)
    *check = Some(
        fetch_cli_issue_detail(
            env.runner,
            orca_bin,
            issue_id,
            Some(workspace_id),
            CLI_RECHECK_TIMEOUT,
        )
        .ok()
        .filter(|i| i.id == issue_id),
    );
    if let Some(Some(issue)) = check.clone()
        && issue.state.id == state_id
    {
        return Ok(ConfirmedWrite {
            state: issue.state,
            updated_at: Some(issue.updated_at),
        });
    }

    Err((ProbeErrorCode::WriteUnconfirmed, true))
}

pub fn execute_update_state(
    input: &UpdateStateInputV1,
    env: &QueryRuntimeEnv<'_>,
) -> UpdateStateOutputV1 {
    if let Err(code) = validate_mutation_ids(&input.issue_id, &input.state_id) {
        return fail_output(code, false);
    }

    let auth = resolve_auth(
        input.secret_api_key.as_deref(),
        input.use_linear_idx_key,
        env.idx_config_override.as_deref(),
        env.probe_exe_override.as_deref(),
        &env.home_dir,
    );
    if let Err(code) = verify_context_identity(&input.expected_context, &auth) {
        return fail_output(code, false);
    }

    let issue_id = input.issue_id.trim();
    let state_id = input.state_id.trim();

    let mut check = None;
    let mut output = match input.expected_context.data_source {
        DataSourceMode::GraphqlSecret | DataSourceMode::GraphqlLinearIdx => {
            let Some(active_key) = auth.active_key.as_ref() else {
                return fail_output(ProbeErrorCode::IdentityMismatch, false);
            };
            let Some(org_id) = input
                .expected_context
                .organization_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return fail_output(ProbeErrorCode::InvalidInput, false);
            };
            match execute_graphql_update(issue_id, state_id, &active_key.key, env, &mut check) {
                Ok(confirmed) => {
                    let removed = is_closed_state_type(&confirmed.state.state_type);
                    let cache_synced = apply_state_update_to_cache(
                        &env.cache_path,
                        SnapshotPartitionRef {
                            source_kind: active_key.source_kind,
                            auth_fingerprint: &active_key.fingerprint,
                            organization_id: org_id,
                            project_id: &input.expected_context.project_id,
                        },
                        issue_id,
                        &confirmed.state,
                        confirmed.updated_at.as_deref(),
                    )
                    .is_ok();
                    UpdateStateOutputV1 {
                        rechecked: false,
                        rechecked_issue: None,
                        ok: true,
                        unconfirmed: false,
                        removed_from_open: removed,
                        cache_synced,
                        state: Some(confirmed.state),
                        diagnostic_code: None,
                        message: None,
                    }
                }
                Err((code, unconfirmed)) => fail_output(code, unconfirmed),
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
            match execute_cli_update(issue_id, state_id, ws_id, &orca_bin, env, &mut check) {
                Ok(confirmed) => UpdateStateOutputV1 {
                    rechecked: false,
                    rechecked_issue: None,
                    ok: true,
                    unconfirmed: false,
                    removed_from_open: is_closed_state_type(&confirmed.state.state_type),
                    cache_synced: true,
                    state: Some(confirmed.state),
                    diagnostic_code: None,
                    message: None,
                },
                Err((code, unconfirmed)) => fail_output(code, unconfirmed),
            }
        }
        _ => fail_output(ProbeErrorCode::InvalidInput, false),
    };
    output.rechecked = check.is_some();
    output.rechecked_issue = check.flatten();
    output
}
