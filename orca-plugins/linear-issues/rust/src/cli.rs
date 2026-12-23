pub use crate::query::{QueryRuntimeEnv, execute_query};
use crate::{
    auth::{normalize_personal_api_key, resolve_auth},
    cache::{default_cache_path, is_safe_parent_dir},
    graphql::{fetch_issue_detail_graphql, test_api_key_graphql},
    model::*,
    orca_cli::fetch_cli_issue_detail,
    state_update::{UpdateStateInputV1, execute_update_state},
    subprocess::{
        CurlHttpClient, OsSubprocessRunner, SubprocessRunner, SystemClock, resolve_orca_cli,
    },
    team_states::{TeamStatesInputV1, data_source_from_kind, execute_team_states},
};
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;
pub const MAX_STDIN_BYTES: usize = 8 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
fn mutation<T: serde::de::DeserializeOwned>(
    call: impl FnOnce(T) -> Result<serde_json::Value, ProbeErrorCode>,
) -> i32 {
    match read_stdin_json().and_then(call) {
        Ok(v) => emit_json(&v),
        Err(code) => emit_json(
            &serde_json::json!({"ok":false,"diagnosticCode":code,"unconfirmed":code==ProbeErrorCode::WriteUnconfirmed,"message":crate::state_update::sanitized_mutation_error_message(code)}),
        ),
    }
}
fn read_stdin_bounded() -> Result<Vec<u8>, ProbeErrorCode> {
    let mut buf = Vec::new();
    let mut limited = io::stdin().take((MAX_STDIN_BYTES + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|_| ProbeErrorCode::InvalidInput)?;
    if buf.len() > MAX_STDIN_BYTES {
        return Err(ProbeErrorCode::InvalidInput);
    }
    Ok(buf)
}

fn read_stdin_json<T: serde::de::DeserializeOwned>() -> Result<T, ProbeErrorCode> {
    let bytes = read_stdin_bounded()?;
    serde_json::from_slice(&bytes).map_err(|_| ProbeErrorCode::InvalidInput)
}

pub fn format_doctor_json(home: &Path, cache_path: &Path) -> String {
    let runner = OsSubprocessRunner;
    let curl_available = runner
        .run("curl", &["--version"], &[], None, Duration::from_secs(3))
        .is_ok_and(|o| o.status_code == Some(0));
    let orca_cli_path = resolve_orca_cli(None);
    let orca_cli_available = runner
        .run(
            &orca_cli_path,
            &["--version"],
            &[],
            None,
            Duration::from_secs(3),
        )
        .is_ok_and(|o| o.status_code == Some(0));
    let idx_override = env_nonempty_path("LINEAR_ISSUES_IDX_CONFIG");
    let auth = resolve_auth(None, true, idx_override.as_deref(), None, home);
    let cache_parent_safe = cache_path.parent().is_some_and(is_safe_parent_dir);

    let out = DoctorOutputV1 {
        ok: curl_available || orca_cli_available,
        version: env!("CARGO_PKG_VERSION").to_string(),
        curl_available,
        orca_cli_path,
        orca_cli_available,
        key_status: auth.key_status,
        cache_path: cache_path.to_string_lossy().to_string(),
        cache_parent_safe,
    };
    serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{\"ok\":false}".to_string())
}

const INVALID_QUERY_JSON: &str = "{\"schemaVersion\":1,\"mappingStatus\":\"source_unavailable\",\"diagnosticCode\":\"invalid_input\"}";
const INVALID_DETAIL_JSON: &str =
    "{\"ok\":false,\"dataSource\":\"none\",\"issue\":null,\"diagnosticCode\":\"invalid_input\"}";
const INVALID_TEST_JSON: &str = "{\"ok\":false,\"validFormat\":false,\"viewerDisplayName\":null,\"organizationName\":null,\"diagnosticCode\":\"invalid_input\"}";
const INVALID_UPDATE_JSON: &str = "{\"ok\":false,\"unconfirmed\":false,\"removedFromOpen\":false,\"cacheSynced\":false,\"state\":null,\"diagnosticCode\":\"invalid_input\",\"message\":\"Invalid issue or workflow state identifier.\"}";
const INVALID_TEAM_STATES_JSON: &str = "{\"ok\":false,\"teamKey\":\"\",\"states\":[],\"diagnosticCode\":\"invalid_input\",\"message\":\"Invalid team identifier or context.\"}";
const INVALID_ADD_TO_CHAT_JSON: &str = "{\"ok\":false,\"diagnosticCode\":\"invalid_input\",\"message\":\"Invalid add-to-chat request.\"}";

fn emit_json<T: serde::Serialize>(val: &T) -> i32 {
    println!("{}", serde_json::to_string(val).unwrap_or_default());
    0
}

pub fn run_cli_from_env() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(subcmd) = args.first().map(String::as_str) else {
        eprintln!(
            "usage: linear-issues-probe <query|add-to-chat|update-issue|create-issue|attach-issue|team-metadata|update-state|team-states|issue-detail|key-status|test-key|doctor>"
        );
        return 2;
    };

    let home = home_dir();
    let cache_path = default_cache_path();
    let idx_override = env_nonempty_path("LINEAR_ISSUES_IDX_CONFIG");
    let runner = OsSubprocessRunner;
    let http = CurlHttpClient::new(&runner);
    let clock = SystemClock;

    let make_env = |cached_only: bool, force_refresh: bool| QueryRuntimeEnv {
        http: &http,
        runner: &runner,
        clock: &clock,
        cache_path: cache_path.clone(),
        idx_config_override: idx_override.clone(),
        probe_exe_override: None,
        home_dir: home.clone(),
        cached_only,
        force_refresh,
    };

    match subcmd {
        "query" => {
            let cached_only = args.iter().any(|a| a == "--cached-only");
            let force_refresh = args.iter().any(|a| a == "--force-refresh");
            let Ok(input) = read_stdin_json::<QueryInputV1>() else {
                println!("{INVALID_QUERY_JSON}");
                return 1;
            };
            emit_json(&execute_query(
                &input,
                &make_env(cached_only, force_refresh),
            ))
        }
        "add-to-chat" => {
            let Ok(input) = read_stdin_json::<crate::chat_inject::AddToChatInputV1>() else {
                println!("{INVALID_ADD_TO_CHAT_JSON}");
                return 1;
            };
            #[cfg(target_os = "macos")]
            let injector = crate::macos_chat_ax::MacosAxChatInjector;
            #[cfg(not(target_os = "macos"))]
            let injector = crate::chat_inject::UnsupportedPlatformChatInjector;
            emit_json(&crate::chat_inject::execute_add_to_chat(
                &input, &home, &runner, &clock, &injector,
            ))
        }
        "update-issue" => {
            mutation(|req| crate::issue_update::execute_update_issue(req, &make_env(false, false)))
        }
        "create-issue" => {
            mutation(|req| crate::issue_create::execute_create_issue(req, &make_env(false, false)))
        }
        "attach-issue" => {
            mutation(|req| crate::issue_create::execute_attach_issue(req, &make_env(false, false)))
        }
        "team-metadata" => {
            mutation(|req| crate::metadata::execute_team_metadata(req, &make_env(false, false)))
        }
        "update-state" => {
            let Ok(input) = read_stdin_json::<UpdateStateInputV1>() else {
                println!("{INVALID_UPDATE_JSON}");
                return 1;
            };
            emit_json(&execute_update_state(&input, &make_env(false, false)))
        }
        "team-states" => {
            let Ok(input) = read_stdin_json::<TeamStatesInputV1>() else {
                println!("{INVALID_TEAM_STATES_JSON}");
                return 1;
            };
            emit_json(&execute_team_states(&input, &make_env(false, false)))
        }
        "issue-detail" => {
            let Ok(input) = read_stdin_json::<IssueDetailInputV1>() else {
                println!("{INVALID_DETAIL_JSON}");
                return 1;
            };
            let auth = resolve_auth(
                input.secret_api_key.as_deref(),
                input.use_linear_idx_key,
                idx_override.as_deref(),
                None,
                &home,
            );
            // A write calibration must stay on the exact same source as the original write.
            if let Some(ctx) = &input.expected_context {
                if let Err(code) = crate::team_states::verify_context_identity(ctx, &auth) {
                    return emit_json(&IssueDetailOutputV1 {
                        ok: false,
                        issue: None,
                        data_source: DataSourceMode::None,
                        diagnostic_code: Some(code),
                    });
                }
                if ctx.data_source == DataSourceMode::OrcaCli
                    && ctx.workspace_id != input.workspace_id
                {
                    println!("{INVALID_DETAIL_JSON}");
                    return 1;
                }
            }
            if let Some(active) = auth.active_key
                && input
                    .expected_context
                    .as_ref()
                    .is_none_or(|ctx| ctx.data_source != DataSourceMode::OrcaCli)
                && let Ok(issue) =
                    fetch_issue_detail_graphql(&http, &active.key, &input.issue_id, REQUEST_TIMEOUT)
            {
                return emit_json(&IssueDetailOutputV1 {
                    ok: true,
                    data_source: data_source_from_kind(active.source_kind),
                    issue: Some(issue),
                    diagnostic_code: None,
                });
            }
            if input
                .expected_context
                .is_some_and(|ctx| ctx.data_source != DataSourceMode::OrcaCli)
            {
                return emit_json(&IssueDetailOutputV1 {
                    ok: false,
                    issue: None,
                    data_source: DataSourceMode::None,
                    diagnostic_code: Some(ProbeErrorCode::NotFound),
                });
            }
            let orca_bin = resolve_orca_cli(input.orca_bin.as_deref());
            let out = match fetch_cli_issue_detail(
                &runner,
                &orca_bin,
                &input.issue_id,
                input.workspace_id.as_deref(),
                REQUEST_TIMEOUT,
            ) {
                Ok(issue) => IssueDetailOutputV1 {
                    ok: true,
                    data_source: DataSourceMode::OrcaCli,
                    issue: Some(issue),
                    diagnostic_code: None,
                },
                Err(code) => IssueDetailOutputV1 {
                    ok: false,
                    data_source: DataSourceMode::None,
                    issue: None,
                    diagnostic_code: Some(code),
                },
            };
            emit_json(&out)
        }
        "key-status" => {
            let input = read_stdin_json::<KeyStatusInputV1>().unwrap_or_default();
            let secret = input
                .has_plugin_secret
                .then_some("placeholder_plugin_secret_1234");
            let auth = resolve_auth(
                secret,
                input.use_linear_idx_key,
                idx_override.as_deref(),
                None,
                &home,
            );
            emit_json(&auth.key_status)
        }
        "test-key" => {
            let Ok(input) = read_stdin_json::<TestKeyInputV1>() else {
                println!("{INVALID_TEST_JSON}");
                return 1;
            };
            let out = match normalize_personal_api_key(&input.api_key) {
                Ok(norm) => test_api_key_graphql(&http, &norm, REQUEST_TIMEOUT),
                Err(code) => TestKeyOutputV1 {
                    ok: false,
                    valid_format: false,
                    viewer_display_name: None,
                    organization_name: None,
                    diagnostic_code: Some(code),
                },
            };
            emit_json(&out)
        }
        "doctor" => {
            println!("{}", format_doctor_json(&home, &cache_path));
            0
        }
        _ => {
            eprintln!("unknown subcommand: {subcmd}");
            2
        }
    }
}
