use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::auth::{ActiveApiKey, normalize_personal_api_key, resolve_auth};
use crate::cache::{
    CATALOG_TTL_MS, CachedCatalogEntryV1, CachedProjectIssuesV1, PersistedCacheV1,
    SnapshotPartitionRef, default_cache_path, find_offline_snapshot, get_catalog, get_snapshot,
    is_safe_parent_dir, load_cache, put_catalog, save_snapshot_if_unmutated, with_locked_cache_mut,
};
use crate::graphql::{
    fetch_catalog, fetch_issue_detail_graphql, fetch_project_by_id, fetch_project_open_issues,
    fetch_projects_by_name, test_api_key_graphql,
};
use crate::grouping::{
    MappedBuildParams, NonMappedBuildParams, build_mapped_snapshot, build_non_mapped_snapshot,
};
use crate::matcher::{
    candidate_project_names, resolve_active_orca_project, resolve_project_binding,
};
use crate::model::{
    BindingSource, DataSourceMode, DoctorOutputV1, FallbackReason, InMemoryCliCacheV1,
    IssueDetailInputV1, IssueDetailOutputV1, KeyStatusInputV1, KeyStatusV1, MappingStatus,
    MutationContextV1, ProbeErrorCode, ProjectIssuesSnapshotV1, QueryInputV1,
    ResolvedOrcaProjectV1, TestKeyInputV1, TestKeyOutputV1, env_nonempty_path, home_dir,
};
use crate::orca_cli::{fetch_cli_issue_detail, fetch_cli_project_issues, fetch_cli_projects};
use crate::state_update::{UpdateStateInputV1, execute_update_state};
use crate::subprocess::{
    Clock, CurlHttpClient, HttpClient, OsSubprocessRunner, SubprocessRunner, SystemClock,
    resolve_orca_cli,
};
use crate::team_states::{
    QUERY_TOTAL_BUDGET_MS, TeamStatesInputV1, compute_auth_state_token, data_source_from_kind,
    execute_team_states, fetch_cli_inline_team_states, fetch_teams_states_graphql,
};

pub const MAX_STDIN_BYTES: usize = 8 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone)]
pub struct QueryRuntimeEnv<'a> {
    pub http: &'a dyn HttpClient,
    pub runner: &'a dyn SubprocessRunner,
    pub clock: &'a dyn Clock,
    pub cache_path: PathBuf,
    pub idx_config_override: Option<PathBuf>,
    pub probe_exe_override: Option<PathBuf>,
    pub home_dir: PathBuf,
    pub cached_only: bool,
    pub force_refresh: bool,
}

fn map_graphql_error_to_fallback(code: ProbeErrorCode) -> FallbackReason {
    match code {
        ProbeErrorCode::HttpUnauthorized => FallbackReason::GraphqlUnauthorized,
        ProbeErrorCode::HttpForbidden => FallbackReason::GraphqlForbidden,
        ProbeErrorCode::HttpRateLimited => FallbackReason::GraphqlRateLimited,
        _ => FallbackReason::GraphqlIncompleteOrError,
    }
}

fn try_graphql_query(
    input: &QueryInputV1,
    active_project: &ResolvedOrcaProjectV1,
    active_key: &ActiveApiKey,
    key_status: &KeyStatusV1,
    disk_cache: &mut PersistedCacheV1,
    env: &QueryRuntimeEnv<'_>,
    query_deadline_ms: i64,
) -> Result<ProjectIssuesSnapshotV1, ProbeErrorCode> {
    let now_ms = env.clock.now_epoch_ms();
    let ttl_ms = (input.ttl_secs.clamp(10, 3600) as i64) * 1000;
    let source_mode = data_source_from_kind(active_key.source_kind);

    let cached_cat =
        get_catalog(disk_cache, active_key.source_kind, &active_key.fingerprint).cloned();
    let (catalog_entry, catalog_stale) = match cached_cat {
        Some(c) if env.cached_only => {
            let stale = (now_ms - c.fetched_at_ms) > CATALOG_TTL_MS;
            (c, stale)
        }
        Some(c) if !env.force_refresh && (now_ms - c.fetched_at_ms) <= CATALOG_TTL_MS => (c, false),
        _ if env.cached_only => return Err(ProbeErrorCode::NotFound),
        _ => {
            let fetched = fetch_catalog(env.http, &active_key.key, REQUEST_TIMEOUT)?;
            let entry = CachedCatalogEntryV1 {
                fetched_at_ms: now_ms,
                viewer_id: fetched.viewer_id,
                viewer_display_name: fetched.viewer_display_name,
                organization_id: fetched.organization_id,
                organization_name: fetched.organization_name,
                projects: fetched.projects,
                projects_truncated: fetched.projects_truncated,
            };
            let _ = put_catalog(
                disk_cache,
                active_key.source_kind,
                &active_key.fingerprint,
                entry.clone(),
            );
            let sk = active_key.source_kind;
            let fp = active_key.fingerprint.clone();
            let entry_for_disk = entry.clone();
            let _ = with_locked_cache_mut(&env.cache_path, |locked| {
                put_catalog(locked, sk, &fp, entry_for_disk)?;
                Ok(((), true))
            });
            (entry, false)
        }
    };

    let outcome = resolve_project_binding(
        active_project,
        input.settings_mappings_json.as_deref(),
        catalog_entry.projects.clone(),
        catalog_entry.projects_truncated,
        &mut |pid| {
            if env.cached_only {
                Ok(None)
            } else {
                fetch_project_by_id(env.http, &active_key.key, pid, REQUEST_TIMEOUT).map_err(|_| ())
            }
        },
        &mut |_ws, name| {
            if env.cached_only {
                Ok((vec![], false))
            } else {
                fetch_projects_by_name(env.http, &active_key.key, name, REQUEST_TIMEOUT)
                    .map(|list| (list, false))
                    .map_err(|_| ())
            }
        },
    );

    if outcome.mapping_status != MappingStatus::Mapped {
        return Ok(build_non_mapped_snapshot(NonMappedBuildParams {
            input,
            active_project: Some(active_project.clone()),
            now_ms,
            stale: catalog_stale,
            data_source: source_mode,
            fallback_reason: None,
            key_status: key_status.clone(),
            mapping_status: outcome.mapping_status,
            binding_source: outcome.binding_source,
            projects_truncated: outcome.projects_truncated,
            viewer_id: catalog_entry.viewer_id,
            viewer_display_name: catalog_entry.viewer_display_name,
            diagnostic_code: None,
        }));
    }

    let matched = outcome
        .matched_project
        .clone()
        .ok_or(ProbeErrorCode::NotFound)?;
    let org_id = &catalog_entry.organization_id;

    let cached_snap = get_snapshot(
        disk_cache,
        active_key.source_kind,
        &active_key.fingerprint,
        org_id,
        &matched.id,
    )
    .cloned();

    let (issues_entry, stale) = match cached_snap {
        Some(s) if env.cached_only => {
            let is_stale = (now_ms - s.fetched_at_ms) > ttl_ms;
            (s, is_stale)
        }
        Some(s)
            if !env.force_refresh
                && (now_ms - s.fetched_at_ms) <= ttl_ms
                && s.team_states_bootstrapped =>
        {
            (s, false)
        }
        _ if env.cached_only => return Err(ProbeErrorCode::NotFound),
        prev_opt => {
            let pre_fetch_seq = prev_opt.as_ref().map_or(0, |s| s.mutation_seq);
            let fetched_issues =
                fetch_project_open_issues(env.http, &active_key.key, &matched.id, REQUEST_TIMEOUT)?;
            let ts_res = fetch_teams_states_graphql(
                env.http,
                &active_key.key,
                &fetched_issues.issues,
                env.clock,
                query_deadline_ms,
            );
            let entry = CachedProjectIssuesV1 {
                fetched_at_ms: now_ms,
                organization_id: org_id.clone(),
                project: matched.clone(),
                issues: fetched_issues.issues,
                issues_truncated: fetched_issues.issues_truncated,
                milestones: fetched_issues.milestones,
                team_states: ts_res.states,
                team_states_status: ts_res.status,
                team_states_bootstrapped: true,
                mutation_seq: pre_fetch_seq,
            };
            let saved = save_snapshot_if_unmutated(
                &env.cache_path,
                SnapshotPartitionRef {
                    source_kind: active_key.source_kind,
                    auth_fingerprint: &active_key.fingerprint,
                    organization_id: org_id,
                    project_id: &matched.id,
                },
                pre_fetch_seq,
                entry.clone(),
            )
            .unwrap_or(entry);
            (saved, false)
        }
    };

    let mutation_context = if !stale && !org_id.trim().is_empty() && !matched.id.trim().is_empty() {
        Some(MutationContextV1 {
            data_source: source_mode,
            auth_state_token: compute_auth_state_token(Some(active_key)),
            organization_id: Some(org_id.clone()),
            workspace_id: None,
            project_id: matched.id.clone(),
        })
    } else {
        None
    };

    Ok(build_mapped_snapshot(MappedBuildParams {
        input,
        active_project,
        now_ms,
        stale,
        data_source: source_mode,
        fallback_reason: None,
        key_status: key_status.clone(),
        binding_source: outcome.binding_source,
        matched_project: matched,
        projects_truncated: outcome.projects_truncated,
        issues_truncated: issues_entry.issues_truncated,
        viewer_id: catalog_entry.viewer_id,
        viewer_display_name: catalog_entry.viewer_display_name,
        milestones: issues_entry.milestones,
        team_states: issues_entry.team_states,
        team_states_status: issues_entry.team_states_status,
        mutation_context,
        raw_issues: &issues_entry.issues,
        cli_memory_payload: None,
        diagnostic_code: None,
    }))
}

fn try_cli_query(
    input: &QueryInputV1,
    active_project: &ResolvedOrcaProjectV1,
    active_key: Option<&ActiveApiKey>,
    key_status: &KeyStatusV1,
    fallback_reason: Option<FallbackReason>,
    env: &QueryRuntimeEnv<'_>,
    query_deadline_ms: i64,
) -> Result<ProjectIssuesSnapshotV1, ProbeErrorCode> {
    let now_ms = env.clock.now_epoch_ms();
    let ttl_ms = (input.ttl_secs.clamp(10, 3600) as i64) * 1000;
    let auth_state_token = compute_auth_state_token(active_key);

    if let Some(ref mem) = input.in_memory_raw_issues
        && mem.orca_project_key == active_project.orca_project_key
        && (env.cached_only || (!env.force_refresh && (now_ms - mem.fetched_at_ms) <= ttl_ms))
    {
        let stale = (now_ms - mem.fetched_at_ms) > ttl_ms;
        let ws_opt = mem
            .matched_project
            .workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));
        let mutation_context = if !stale
            && let Some(ws) = ws_opt
            && !mem.matched_project.id.trim().is_empty()
        {
            Some(MutationContextV1 {
                data_source: DataSourceMode::OrcaCli,
                auth_state_token,
                organization_id: None,
                workspace_id: Some(ws.to_string()),
                project_id: mem.matched_project.id.clone(),
            })
        } else {
            None
        };
        return Ok(build_mapped_snapshot(MappedBuildParams {
            input,
            active_project,
            now_ms,
            stale,
            data_source: DataSourceMode::OrcaCli,
            fallback_reason,
            key_status: key_status.clone(),
            binding_source: Some(mem.binding_source),
            matched_project: mem.matched_project.clone(),
            projects_truncated: mem.projects_truncated,
            issues_truncated: mem.issues_truncated,
            viewer_id: None,
            viewer_display_name: None,
            milestones: mem.milestones.clone(),
            team_states: mem.team_states.clone(),
            team_states_status: mem.team_states_status.clone(),
            mutation_context,
            raw_issues: &mem.issues,
            cli_memory_payload: Some(mem.clone()),
            diagnostic_code: None,
        }));
    }

    if env.cached_only {
        return Err(ProbeErrorCode::NotFound);
    }

    let orca_bin = resolve_orca_cli(input.orca_bin.as_deref());
    let initial = fetch_cli_projects(env.runner, &orca_bin, "all", None, REQUEST_TIMEOUT)?;

    let outcome = resolve_project_binding(
        active_project,
        input.settings_mappings_json.as_deref(),
        initial.projects,
        initial.truncated,
        &mut |_pid| Ok(None),
        &mut |ws, query| {
            fetch_cli_projects(
                env.runner,
                &orca_bin,
                ws.unwrap_or("all"),
                Some(query),
                REQUEST_TIMEOUT,
            )
            .map(|r| (r.projects, r.truncated))
            .map_err(|_| ())
        },
    );

    if outcome.mapping_status != MappingStatus::Mapped {
        return Ok(build_non_mapped_snapshot(NonMappedBuildParams {
            input,
            active_project: Some(active_project.clone()),
            now_ms,
            stale: false,
            data_source: DataSourceMode::OrcaCli,
            fallback_reason,
            key_status: key_status.clone(),
            mapping_status: outcome.mapping_status,
            binding_source: outcome.binding_source,
            projects_truncated: outcome.projects_truncated,
            viewer_id: None,
            viewer_display_name: None,
            diagnostic_code: None,
        }));
    }

    let matched = outcome
        .matched_project
        .clone()
        .ok_or(ProbeErrorCode::NotFound)?;
    let ws_id = matched.workspace_id.as_deref().unwrap_or("").trim();
    let fetched =
        fetch_cli_project_issues(env.runner, &orca_bin, ws_id, &matched.id, REQUEST_TIMEOUT)?;
    let ts_res = fetch_cli_inline_team_states(
        env.runner,
        &orca_bin,
        ws_id,
        &fetched.issues,
        env.clock,
        query_deadline_ms,
    );

    let mem_payload = InMemoryCliCacheV1 {
        orca_project_key: active_project.orca_project_key.clone(),
        fetched_at_ms: now_ms,
        matched_project: matched.clone(),
        projects_truncated: outcome.projects_truncated,
        issues_truncated: fetched.issues_truncated,
        issues: fetched.issues.clone(),
        milestones: Vec::new(),
        team_states: ts_res.states.clone(),
        team_states_status: ts_res.status.clone(),
        binding_source: outcome.binding_source.unwrap_or(BindingSource::Auto),
    };

    let mutation_context =
        if !ws_id.is_empty() && !ws_id.eq_ignore_ascii_case("all") && !matched.id.trim().is_empty()
        {
            Some(MutationContextV1 {
                data_source: DataSourceMode::OrcaCli,
                auth_state_token,
                organization_id: None,
                workspace_id: Some(ws_id.to_string()),
                project_id: matched.id.clone(),
            })
        } else {
            None
        };

    Ok(build_mapped_snapshot(MappedBuildParams {
        input,
        active_project,
        now_ms,
        stale: false,
        data_source: DataSourceMode::OrcaCli,
        fallback_reason,
        key_status: key_status.clone(),
        binding_source: outcome.binding_source,
        matched_project: matched,
        projects_truncated: outcome.projects_truncated,
        issues_truncated: fetched.issues_truncated,
        viewer_id: None,
        viewer_display_name: None,
        milestones: Vec::new(),
        team_states: ts_res.states,
        team_states_status: ts_res.status,
        mutation_context,
        raw_issues: &fetched.issues,
        cli_memory_payload: Some(mem_payload),
        diagnostic_code: None,
    }))
}

pub fn execute_query(input: &QueryInputV1, env: &QueryRuntimeEnv<'_>) -> ProjectIssuesSnapshotV1 {
    let now_ms = env.clock.now_epoch_ms();
    let query_deadline_ms = now_ms.saturating_add(QUERY_TOTAL_BUDGET_MS);
    let resolved_auth = resolve_auth(
        input.secret_api_key.as_deref(),
        input.use_linear_idx_key,
        env.idx_config_override.as_deref(),
        env.probe_exe_override.as_deref(),
        &env.home_dir,
    );

    let Some(active_project) = resolve_active_orca_project(input) else {
        return build_non_mapped_snapshot(NonMappedBuildParams {
            input,
            active_project: None,
            now_ms,
            stale: false,
            data_source: DataSourceMode::None,
            fallback_reason: resolved_auth.fallback_reason,
            key_status: resolved_auth.key_status,
            mapping_status: MappingStatus::NoOrcaWorkspace,
            binding_source: None,
            projects_truncated: false,
            viewer_id: None,
            viewer_display_name: None,
            diagnostic_code: None,
        });
    };

    let mut disk_cache = load_cache(&env.cache_path).unwrap_or_default();
    let mut fallback_reason = resolved_auth.fallback_reason;
    let mut graphql_diag: Option<ProbeErrorCode> = None;

    if let Some(ref active_key) = resolved_auth.active_key {
        match try_graphql_query(
            input,
            &active_project,
            active_key,
            &resolved_auth.key_status,
            &mut disk_cache,
            env,
            query_deadline_ms,
        ) {
            Ok(snap) => return snap,
            Err(code) => {
                graphql_diag = Some(code);
                if !env.cached_only {
                    fallback_reason = Some(map_graphql_error_to_fallback(code));
                }
            }
        }
    }

    let cli_diag = match try_cli_query(
        input,
        &active_project,
        resolved_auth.active_key.as_ref(),
        &resolved_auth.key_status,
        fallback_reason,
        env,
        query_deadline_ms,
    ) {
        Ok(snap) => return snap,
        Err(code) => Some(code),
    };
    let final_diag = cli_diag.or(graphql_diag);

    // Rule 1A: Strict offline cache fallback ONLY for current valid API key partition `{source_kind}:{F_cur}:`.
    if let Some(ref active_key) = resolved_auth.active_key {
        let cand_names = candidate_project_names(&active_project);
        if let Some(offline_entry) = find_offline_snapshot(
            &disk_cache,
            active_key.source_kind,
            &active_key.fingerprint,
            input.settings_mappings_json.as_deref(),
            &cand_names,
        ) {
            return build_mapped_snapshot(MappedBuildParams {
                input,
                active_project: &active_project,
                now_ms,
                stale: true,
                data_source: DataSourceMode::CacheOffline,
                fallback_reason: Some(FallbackReason::BothSourcesFailed),
                key_status: resolved_auth.key_status,
                binding_source: None,
                matched_project: offline_entry.project.clone(),
                projects_truncated: false,
                issues_truncated: offline_entry.issues_truncated,
                viewer_id: None,
                viewer_display_name: None,
                milestones: offline_entry.milestones.clone(),
                team_states: offline_entry.team_states.clone(),
                team_states_status: offline_entry.team_states_status.clone(),
                mutation_context: None,
                raw_issues: &offline_entry.issues,
                cli_memory_payload: None,
                diagnostic_code: final_diag,
            });
        }
    }

    build_non_mapped_snapshot(NonMappedBuildParams {
        input,
        active_project: Some(active_project),
        now_ms,
        stale: false,
        data_source: DataSourceMode::None,
        fallback_reason: if resolved_auth.active_key.is_some() {
            Some(FallbackReason::BothSourcesFailed)
        } else {
            fallback_reason
        },
        key_status: resolved_auth.key_status,
        mapping_status: MappingStatus::SourceUnavailable,
        binding_source: None,
        projects_truncated: false,
        viewer_id: None,
        viewer_display_name: None,
        diagnostic_code: final_diag,
    })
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

fn emit_json<T: serde::Serialize>(val: &T) -> i32 {
    println!("{}", serde_json::to_string(val).unwrap_or_default());
    0
}

pub fn run_cli_from_env() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(subcmd) = args.first().map(String::as_str) else {
        eprintln!(
            "usage: linear-issues-probe <query|update-state|team-states|issue-detail|key-status|test-key|doctor>"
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
            if let Some(active) = auth.active_key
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
