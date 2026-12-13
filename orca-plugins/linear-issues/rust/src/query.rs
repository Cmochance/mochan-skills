use crate::{
    auth::{ActiveApiKey, resolve_auth},
    cache::{
        CATALOG_TTL_MS, CachedCatalogEntryV1, CachedProjectIssuesV1, PersistedCacheV1,
        SnapshotPartitionRef, find_offline_snapshot, get_catalog, get_snapshot, load_cache,
        put_catalog, save_snapshot_if_unmutated, with_locked_cache_mut,
    },
    graphql::{
        fetch_catalog, fetch_project_by_id, fetch_project_open_issues, fetch_projects_by_name,
    },
    grouping::{
        MappedBuildParams, NonMappedBuildParams, build_mapped_snapshot, build_non_mapped_snapshot,
        with_metadata,
    },
    matcher::{candidate_project_names, resolve_active_orca_project, resolve_project_binding},
    metadata::Source,
    model::*,
    orca_cli::{fetch_cli_project_issues, fetch_cli_projects, fetch_cli_teams},
    subprocess::{Clock, HttpClient, SubprocessRunner, resolve_orca_cli},
    team_states::{
        QUERY_TOTAL_BUDGET_MS, compute_auth_state_token, data_source_from_kind,
        fetch_cli_inline_team_states, fetch_teams_states_graphql,
    },
};
use std::{path::PathBuf, time::Duration};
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
    let mut dirty = false;
    let (catalog_entry, catalog_stale) = match cached_cat {
        Some(c) if env.cached_only => {
            let stale = (now_ms - c.fetched_at_ms) > CATALOG_TTL_MS;
            (c, stale)
        }
        Some(c)
            if c.teams_indexed
                && !env.force_refresh
                && (now_ms - c.fetched_at_ms) <= CATALOG_TTL_MS =>
        {
            (c, false)
        }
        _ if env.cached_only => return Err(ProbeErrorCode::NotFound),
        _ => {
            let fetched = fetch_catalog(env.http, &active_key.key, REQUEST_TIMEOUT)?;
            let entry = CachedCatalogEntryV1 {
                teams_indexed: true,
                fetched_at_ms: now_ms,
                teams: fetched.teams,
                teams_truncated: fetched.teams_truncated,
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
            dirty = with_locked_cache_mut(&env.cache_path, |locked| {
                put_catalog(locked, sk, &fp, entry_for_disk)?;
                Ok(((), true))
            })
            .is_err();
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

    let token = compute_auth_state_token(Some(active_key));
    let mut directory = Metadata {
        teams: catalog_entry.teams.clone(),
        teams_truncated: catalog_entry.teams_truncated,
        projects: catalog_entry.projects.clone(),
        ..Default::default()
    };
    if outcome.mapping_status != MappingStatus::Mapped {
        return Ok(with_metadata(
            build_non_mapped_snapshot(NonMappedBuildParams {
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
            }),
            directory,
            token,
            Some(catalog_entry.organization_id),
            None,
        ));
    }

    let matched = outcome
        .matched_project
        .clone()
        .ok_or(ProbeErrorCode::NotFound)?;
    let org_id = &catalog_entry.organization_id;
    if !directory.projects.iter().any(|p| p.id == matched.id) {
        directory.projects.push(matched.clone())
    }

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
            let is_stale = catalog_stale
                || s.fetched_at_ms <= 0
                || now_ms.saturating_sub(s.fetched_at_ms) > ttl_ms
                || !s.metadata.fresh(now_ms);
            (s, is_stale)
        }
        Some(s)
            if !env.force_refresh
                && (now_ms - s.fetched_at_ms) <= ttl_ms
                && s.fetched_at_ms > 0
                && s.team_states_bootstrapped
                && s.metadata.fresh(now_ms) =>
        {
            (s, false)
        }
        _ if env.cached_only => return Err(ProbeErrorCode::NotFound),
        prev_opt => {
            let pre_fetch_seq = prev_opt.as_ref().map_or(0, |s| s.mutation_seq);
            let mut entry = if let Some(prev) = prev_opt.as_ref().filter(|e| {
                !env.force_refresh
                    && e.team_states_bootstrapped
                    && e.fetched_at_ms > 0
                    && now_ms.saturating_sub(e.fetched_at_ms) <= ttl_ms
            }) {
                prev.clone()
            } else {
                let fetched = fetch_project_open_issues(
                    env.http,
                    &active_key.key,
                    &matched.id,
                    REQUEST_TIMEOUT,
                )?;
                CachedProjectIssuesV1 {
                    fetched_at_ms: now_ms,
                    organization_id: org_id.clone(),
                    project: matched.clone(),
                    issues: fetched.issues,
                    issues_truncated: fetched.issues_truncated,
                    milestones: fetched.milestones,
                    team_states: Default::default(),
                    team_states_status: Default::default(),
                    team_states_bootstrapped: true,
                    mutation_seq: pre_fetch_seq,
                    metadata: Metadata::default(),
                }
            };
            entry.project = matched.clone();
            if let Some(prev) = prev_opt.as_ref().filter(|e| {
                !env.force_refresh
                    && e.metadata.fresh(now_ms)
                    && e.project.team_ids == matched.team_ids
                    && entry
                        .issues
                        .iter()
                        .all(|i| e.team_states.contains_key(&i.team_key))
            }) {
                entry.metadata = prev.metadata.clone();
                entry.team_states = prev.team_states.clone();
                entry.team_states_status = prev.team_states_status.clone();
                entry.milestones = prev.milestones.clone();
            } else {
                let states = fetch_teams_states_graphql(
                    env.http,
                    &active_key.key,
                    &entry.issues,
                    env.clock,
                    query_deadline_ms,
                );
                entry.team_states = states.states;
                entry.team_states_status = states.status;
                let src = Source {
                    env,
                    key: Some(&active_key.key),
                    bin: String::new(),
                    workspace: "",
                    deadline: query_deadline_ms,
                };
                let mut meta = directory;
                let loaded = src.fill(
                    &mut meta,
                    &matched,
                    &entry.issues,
                    &mut entry.team_states,
                    &mut entry.team_states_status,
                );
                if let Ok(miles) = src.milestones(&matched.id) {
                    entry.milestones = miles;
                    meta.metadata_complete = loaded;
                }
                if meta.metadata_complete {
                    meta.metadata_fetched_at_ms = now_ms
                }
                entry.metadata = meta;
            }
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
            .unwrap_or_else(|_| {
                dirty = true;
                entry
            });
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

    let mut snapshot = with_metadata(
        build_mapped_snapshot(MappedBuildParams {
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
        }),
        issues_entry.metadata,
        token,
        Some(org_id.clone()),
        None,
    );
    snapshot.cache_dirty = dirty;
    Ok(snapshot)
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
        && (env.cached_only
            || (!env.force_refresh
                && mem.metadata.fresh(now_ms)
                && (now_ms - mem.fetched_at_ms) <= ttl_ms))
    {
        let stale =
            now_ms.saturating_sub(mem.fetched_at_ms) > ttl_ms || !mem.metadata.fresh(now_ms);
        let ws_opt = mem
            .matched_project
            .workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('-') && !s.eq_ignore_ascii_case("all"));
        let mutation_context = if !stale
            && let Some(ws) = ws_opt
            && !mem.matched_project.id.trim().is_empty()
        {
            Some(MutationContextV1 {
                data_source: DataSourceMode::OrcaCli,
                auth_state_token: auth_state_token.clone(),
                organization_id: None,
                workspace_id: Some(ws.to_string()),
                project_id: mem.matched_project.id.clone(),
            })
        } else {
            None
        };
        return Ok(with_metadata(
            build_mapped_snapshot(MappedBuildParams {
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
            }),
            mem.metadata.clone(),
            auth_state_token,
            None,
            mem.matched_project.workspace_id.clone(),
        ));
    }

    if env.cached_only {
        return Err(ProbeErrorCode::NotFound);
    }

    let orca_bin = resolve_orca_cli(input.orca_bin.as_deref());
    let cached = input.in_memory_cached_metadata.as_ref().filter(|c| {
        !env.force_refresh
            && c.orca_project_key == active_project.orca_project_key
            && c.metadata.fresh(now_ms)
    });
    let initial = if let Some(c) = cached {
        crate::orca_cli::CliProjectListResult {
            projects: c.metadata.projects.clone(),
            truncated: c.projects_truncated,
        }
    } else {
        fetch_cli_projects(env.runner, &orca_bin, "all", None, REQUEST_TIMEOUT)?
    };

    let outcome = resolve_project_binding(
        active_project,
        input.settings_mappings_json.as_deref(),
        initial.projects.clone(),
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
        let mut teams =
            fetch_cli_teams(env.runner, &orca_bin, "all", REQUEST_TIMEOUT).unwrap_or_default();
        let ws = teams
            .first()
            .and_then(|t| t.workspace_id.clone())
            .filter(|w| teams.iter().all(|t| t.workspace_id.as_ref() == Some(w)));
        if ws.is_none() {
            teams.clear()
        }
        return Ok(with_metadata(
            build_non_mapped_snapshot(NonMappedBuildParams {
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
            }),
            Metadata {
                teams,
                projects: initial.projects,
                ..Default::default()
            },
            auth_state_token,
            None,
            ws,
        ));
    }

    let matched = outcome
        .matched_project
        .clone()
        .ok_or(ProbeErrorCode::NotFound)?;
    let ws_id = matched.workspace_id.as_deref().unwrap_or("").trim();
    let fetched =
        fetch_cli_project_issues(env.runner, &orca_bin, ws_id, &matched.id, REQUEST_TIMEOUT)?;
    let (ts_res, metadata) = if let Some(c) = cached.filter(|c| {
        c.matched_project.id == matched.id && c.matched_project.workspace_id == matched.workspace_id
    }) {
        (
            crate::team_states::TeamStatesFetchResult {
                states: c.team_states.clone(),
                status: c.team_states_status.clone(),
            },
            c.metadata.clone(),
        )
    } else {
        let mut ts_res = fetch_cli_inline_team_states(
            env.runner,
            &orca_bin,
            ws_id,
            &fetched.issues,
            env.clock,
            query_deadline_ms,
        );

        let src = Source {
            env,
            key: None,
            workspace: ws_id,
            bin: orca_bin.clone(),
            deadline: query_deadline_ms,
        };
        let teams = src
            .timeout()
            .and_then(|timeout| fetch_cli_teams(env.runner, &orca_bin, ws_id, timeout))
            .unwrap_or_default();
        let mut metadata = Metadata {
            teams,
            projects: initial
                .projects
                .into_iter()
                .filter(|p| p.workspace_id.as_deref() == Some(ws_id))
                .collect(),
            ..Default::default()
        };
        if !metadata.projects.iter().any(|p| p.id == matched.id) {
            metadata.projects.push(matched.clone())
        }
        metadata.metadata_complete = src.fill(
            &mut metadata,
            &matched,
            &fetched.issues,
            &mut ts_res.states,
            &mut ts_res.status,
        );
        if metadata.metadata_complete {
            metadata.metadata_fetched_at_ms = now_ms
        }
        (ts_res, metadata)
    };
    let mem_payload = InMemoryCliCacheV1 {
        metadata: metadata.clone(),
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

    let mutation_context = if !ws_id.is_empty()
        && !ws_id.starts_with('-')
        && !ws_id.eq_ignore_ascii_case("all")
        && !matched.id.trim().is_empty()
    {
        Some(MutationContextV1 {
            data_source: DataSourceMode::OrcaCli,
            auth_state_token: auth_state_token.clone(),
            organization_id: None,
            workspace_id: Some(ws_id.to_string()),
            project_id: matched.id.clone(),
        })
    } else {
        None
    };

    Ok(with_metadata(
        build_mapped_snapshot(MappedBuildParams {
            input,
            active_project,
            now_ms,
            stale: false,
            data_source: DataSourceMode::OrcaCli,
            fallback_reason,
            key_status: key_status.clone(),
            binding_source: outcome.binding_source,
            matched_project: matched.clone(),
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
        }),
        metadata,
        auth_state_token,
        None,
        Some(ws_id.into()),
    ))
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

    let mut disk_cache = resolved_auth
        .active_key
        .as_ref()
        .and_then(|_| load_cache(&env.cache_path))
        .unwrap_or_default();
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
            return with_metadata(
                build_mapped_snapshot(MappedBuildParams {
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
                }),
                offline_entry.metadata.clone(),
                String::new(),
                None,
                None,
            );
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
