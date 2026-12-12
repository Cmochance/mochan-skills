use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::auth::{ActiveApiKey, normalize_personal_api_key, resolve_auth};
use crate::cache::{
    CATALOG_TTL_MS, CachedCatalogEntryV1, CachedProjectIssuesV1, PersistedCacheV1,
    default_cache_path, find_offline_snapshot, get_catalog, get_snapshot, is_safe_parent_dir,
    load_cache, put_catalog, put_snapshot, save_cache,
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
    ProbeErrorCode, ProjectIssuesSnapshotV1, QueryInputV1, ResolvedOrcaProjectV1, TestKeyInputV1,
    TestKeyOutputV1, env_nonempty_path, home_dir,
};
use crate::orca_cli::{fetch_cli_issue_detail, fetch_cli_project_issues, fetch_cli_projects};
use crate::subprocess::{
    Clock, CurlHttpClient, HttpClient, OsSubprocessRunner, SubprocessRunner, SystemClock,
    resolve_orca_cli,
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

fn data_source_from_kind(source_kind: &str) -> DataSourceMode {
    match source_kind {
        "graphql_secret" => DataSourceMode::GraphqlSecret,
        "graphql_linear_idx" => DataSourceMode::GraphqlLinearIdx,
        _ => DataSourceMode::None,
    }
}

fn try_graphql_query(
    input: &QueryInputV1,
    active_project: &ResolvedOrcaProjectV1,
    active_key: &ActiveApiKey,
    key_status: &KeyStatusV1,
    disk_cache: &mut PersistedCacheV1,
    env: &QueryRuntimeEnv<'_>,
) -> Result<ProjectIssuesSnapshotV1, ProbeErrorCode> {
    let now_ms = env.clock.now_epoch_ms();
    let ttl_ms = (input.ttl_secs.clamp(10, 3600) as i64) * 1000;
    let source_mode = data_source_from_kind(active_key.source_kind);
    let storage_binding = input.storage_bindings.get(&active_project.orca_project_key);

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
            let _ = save_cache(&env.cache_path, disk_cache);
            (entry, false)
        }
    };

    let outcome = resolve_project_binding(
        active_project,
        storage_binding,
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
            candidate_projects: outcome.candidate_projects,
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
        Some(s) if !env.force_refresh && (now_ms - s.fetched_at_ms) <= ttl_ms => (s, false),
        _ if env.cached_only => return Err(ProbeErrorCode::NotFound),
        _ => {
            let fetched_issues =
                fetch_project_open_issues(env.http, &active_key.key, &matched.id, REQUEST_TIMEOUT)?;
            let entry = CachedProjectIssuesV1 {
                fetched_at_ms: now_ms,
                organization_id: org_id.clone(),
                project: matched.clone(),
                issues: fetched_issues.issues,
                issues_truncated: fetched_issues.issues_truncated,
                milestones: fetched_issues.milestones,
            };
            let _ = put_snapshot(
                disk_cache,
                active_key.source_kind,
                &active_key.fingerprint,
                org_id,
                &matched.id,
                entry.clone(),
            );
            let _ = save_cache(&env.cache_path, disk_cache);
            (entry, false)
        }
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
        candidate_projects: outcome.candidate_projects,
        projects_truncated: outcome.projects_truncated,
        issues_truncated: issues_entry.issues_truncated,
        viewer_id: catalog_entry.viewer_id,
        viewer_display_name: catalog_entry.viewer_display_name,
        milestones: issues_entry.milestones,
        raw_issues: &issues_entry.issues,
        cli_memory_payload: None,
        diagnostic_code: None,
    }))
}

fn try_cli_query(
    input: &QueryInputV1,
    active_project: &ResolvedOrcaProjectV1,
    key_status: &KeyStatusV1,
    fallback_reason: Option<FallbackReason>,
    env: &QueryRuntimeEnv<'_>,
) -> Result<ProjectIssuesSnapshotV1, ProbeErrorCode> {
    let now_ms = env.clock.now_epoch_ms();
    let ttl_ms = (input.ttl_secs.clamp(10, 3600) as i64) * 1000;

    if let Some(ref mem) = input.in_memory_raw_issues
        && mem.orca_project_key == active_project.orca_project_key
        && (env.cached_only || (!env.force_refresh && (now_ms - mem.fetched_at_ms) <= ttl_ms))
    {
        return Ok(build_mapped_snapshot(MappedBuildParams {
            input,
            active_project,
            now_ms,
            stale: (now_ms - mem.fetched_at_ms) > ttl_ms,
            data_source: DataSourceMode::OrcaCli,
            fallback_reason,
            key_status: key_status.clone(),
            binding_source: Some(mem.binding_source),
            matched_project: mem.matched_project.clone(),
            candidate_projects: mem.candidate_projects.clone(),
            projects_truncated: mem.projects_truncated,
            issues_truncated: mem.issues_truncated,
            viewer_id: None,
            viewer_display_name: None,
            milestones: mem.milestones.clone(),
            raw_issues: &mem.issues,
            cli_memory_payload: Some(mem.clone()),
            diagnostic_code: None,
        }));
    }

    if env.cached_only {
        return Err(ProbeErrorCode::NotFound);
    }

    let orca_bin = resolve_orca_cli(input.orca_bin.as_deref());
    let storage_binding = input.storage_bindings.get(&active_project.orca_project_key);
    let initial = fetch_cli_projects(env.runner, &orca_bin, "all", None, REQUEST_TIMEOUT)?;

    let outcome = resolve_project_binding(
        active_project,
        storage_binding,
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
            candidate_projects: outcome.candidate_projects,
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
    let ws_id = matched.workspace_id.as_deref().unwrap_or("");
    let fetched =
        fetch_cli_project_issues(env.runner, &orca_bin, ws_id, &matched.id, REQUEST_TIMEOUT)?;

    let mem_payload = InMemoryCliCacheV1 {
        orca_project_key: active_project.orca_project_key.clone(),
        fetched_at_ms: now_ms,
        matched_project: matched.clone(),
        candidate_projects: outcome.candidate_projects.clone(),
        projects_truncated: outcome.projects_truncated,
        issues_truncated: fetched.issues_truncated,
        issues: fetched.issues.clone(),
        milestones: Vec::new(),
        binding_source: outcome.binding_source.unwrap_or(BindingSource::Auto),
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
        candidate_projects: outcome.candidate_projects,
        projects_truncated: outcome.projects_truncated,
        issues_truncated: fetched.issues_truncated,
        viewer_id: None,
        viewer_display_name: None,
        milestones: Vec::new(),
        raw_issues: &fetched.issues,
        cli_memory_payload: Some(mem_payload),
        diagnostic_code: None,
    }))
}

pub fn execute_query(input: &QueryInputV1, env: &QueryRuntimeEnv<'_>) -> ProjectIssuesSnapshotV1 {
    let now_ms = env.clock.now_epoch_ms();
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
            candidate_projects: Vec::new(),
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
        &resolved_auth.key_status,
        fallback_reason,
        env,
    ) {
        Ok(snap) => return snap,
        Err(code) => Some(code),
    };
    let final_diag = cli_diag.or(graphql_diag);

    // Rule 1A: Strict offline cache fallback ONLY for current valid API key partition `{source_kind}:{F_cur}:`.
    if let Some(ref active_key) = resolved_auth.active_key {
        let storage_binding = input.storage_bindings.get(&active_project.orca_project_key);
        let cand_names = candidate_project_names(&active_project);
        if let Some(offline_entry) = find_offline_snapshot(
            &disk_cache,
            active_key.source_kind,
            &active_key.fingerprint,
            storage_binding,
            &cand_names,
        ) {
            let candidates =
                get_catalog(&disk_cache, active_key.source_kind, &active_key.fingerprint)
                    .map(|c| c.projects.clone())
                    .unwrap_or_else(|| vec![offline_entry.project.clone()]);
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
                candidate_projects: candidates,
                projects_truncated: false,
                issues_truncated: offline_entry.issues_truncated,
                viewer_id: None,
                viewer_display_name: None,
                milestones: offline_entry.milestones.clone(),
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
        candidate_projects: Vec::new(),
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

fn emit_json<T: serde::Serialize>(val: &T) -> i32 {
    println!("{}", serde_json::to_string(val).unwrap_or_default());
    0
}

pub fn run_cli_from_env() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(subcmd) = args.first().map(String::as_str) else {
        eprintln!("usage: linear-issues-probe <query|issue-detail|key-status|test-key|doctor>");
        return 2;
    };

    let home = home_dir();
    let cache_path = default_cache_path();
    let idx_override = env_nonempty_path("LINEAR_ISSUES_IDX_CONFIG");
    let runner = OsSubprocessRunner;
    let http = CurlHttpClient::new(&runner);
    let clock = SystemClock;

    match subcmd {
        "query" => {
            let cached_only = args.iter().any(|a| a == "--cached-only");
            let force_refresh = args.iter().any(|a| a == "--force-refresh");
            let Ok(input) = read_stdin_json::<QueryInputV1>() else {
                println!("{INVALID_QUERY_JSON}");
                return 1;
            };
            let env = QueryRuntimeEnv {
                http: &http,
                runner: &runner,
                clock: &clock,
                cache_path,
                idx_config_override: idx_override,
                probe_exe_override: None,
                home_dir: home,
                cached_only,
                force_refresh,
            };
            emit_json(&execute_query(&input, &env))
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
