use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use linear_issues_probe::auth::{
    auth_fingerprint, normalize_personal_api_key, resolve_linear_idx_key_with_paths, sha256_hex,
};
use linear_issues_probe::cache::{
    CachedCatalogEntryV1, CachedProjectIssuesV1, PersistedCacheV1, find_offline_snapshot,
    load_cache, put_catalog, put_snapshot, save_cache,
};
use linear_issues_probe::cli::{QueryRuntimeEnv, execute_query};
use linear_issues_probe::model::{
    DataSourceMode, IssueStateV1, LinearProjectSummaryV1, MappingStatus, OrcaFocusedContextV1,
    OrcaProjectEntryV1, OrcaWorkspaceEntryV1, ProbeErrorCode, QueryInputV1, RawLinearIssueV1,
    TeamStatesLoadStatusV1,
};
use linear_issues_probe::subprocess::{
    Clock, CurlRequest, HttpClient, HttpResponse, ProcessOutput, SubprocessRunner,
};

struct FixedClock(i64);

impl Clock for FixedClock {
    fn now_instant(&self) -> Instant {
        Instant::now()
    }
    fn now_epoch_ms(&self) -> i64 {
        self.0
    }
    fn sleep(&self, _d: Duration) {}
}

type RunnerResponder =
    Box<dyn Fn(&str, &[&str]) -> Result<ProcessOutput, ProbeErrorCode> + Send + Sync>;

struct CountingSubprocessRunner {
    calls: AtomicUsize,
    responder: RunnerResponder,
}

impl SubprocessRunner for CountingSubprocessRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        _env: &[(&str, &str)],
        _stdin: Option<&[u8]>,
        _timeout: Duration,
    ) -> Result<ProcessOutput, ProbeErrorCode> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        (self.responder)(program, args)
    }
}

struct FailingHttp;

impl HttpClient for FailingHttp {
    fn send(&self, _req: &CurlRequest, _rem: Duration) -> Result<HttpResponse, ProbeErrorCode> {
        Err(ProbeErrorCode::SubprocessFailed)
    }
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "linear-issues-test-{}-{}-{}",
        prefix,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn base_query_input() -> QueryInputV1 {
    QueryInputV1 {
        context: Some(OrcaFocusedContextV1 {
            workspace_id: Some("ws-1".into()),
            branch: "feat/chx-108-demo".into(),
            display_name: "chx-108".into(),
        }),
        projects: vec![OrcaProjectEntryV1 {
            id: "proj-1".into(),
            name: "mochan-skills".into(),
            kind: "git".into(),
            host_id: Some("local".into()),
            path: "/tmp/mochan-skills".into(),
            hidden: false,
        }],
        workspaces: vec![OrcaWorkspaceEntryV1 {
            id: "ws-1".into(),
            kind: "worktree".into(),
            name: "feat/chx-108-demo".into(),
            project: Some("mochan-skills".into()),
            project_id: Some("proj-1".into()),
            path: "/tmp/wt-chx-108".into(),
            branch: Some("feat/chx-108-demo".into()),
            host_id: Some("local".into()),
            status_state: Some("working".into()),
        }],
        use_linear_idx_key: false,
        ttl_secs: 90,
        ..QueryInputV1::default()
    }
}

#[test]
fn personal_api_key_four_step_validation_and_nist_sha256() {
    // NIST FIPS 180-4 test vectors
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    // Control byte rejected first
    assert!(normalize_personal_api_key("lin_api_test12345678\n").is_err());
    assert!(normalize_personal_api_key("lin_api_test\x0012345678").is_err());
    assert!(normalize_personal_api_key("lin_api_test\x7f12345678").is_err());

    // Trim spaces/tabs and strip single case-insensitive Bearer prefix
    assert_eq!(
        normalize_personal_api_key("  bearer   lin_api_example_key_1234  ").unwrap(),
        "lin_api_example_key_1234"
    );
    assert_eq!(
        normalize_personal_api_key("\tBearer\tlin_api_example_key_5678\t").unwrap(),
        "lin_api_example_key_5678"
    );
    // Double Bearer must fail due to internal space after stripping once
    assert!(normalize_personal_api_key("Bearer Bearer lin_api_example_key_1234").is_err());
    // Reject too short, internal space, quote, backslash
    assert!(normalize_personal_api_key("short_key").is_err());
    assert!(normalize_personal_api_key("lin_api_with space_1234").is_err());
    assert!(normalize_personal_api_key("lin_api_with\"quote_1234").is_err());
    assert!(normalize_personal_api_key("lin_api_with\\slash_1234").is_err());

    let fp1 = auth_fingerprint("graphql_secret", "lin_api_example_key_1234");
    let fp2 = auth_fingerprint("graphql_linear_idx", "lin_api_example_key_1234");
    assert_eq!(fp1.len(), 16);
    assert_ne!(fp1, fp2);
}

#[cfg(unix)]
#[test]
fn linear_idx_symlink_resolution_nth4_and_nth2() {
    let tmp = make_temp_dir("symlinks");
    let home = tmp.join("home");
    let repo = tmp.join("repo");

    // 1. Test probe executable symlink -> canonicalize -> ancestors().nth(4) -> <repo>/linear-index/config.local.json
    let probe_real = repo.join("orca-plugins/linear-issues/bin/linear-issues-probe");
    fs::create_dir_all(probe_real.parent().unwrap()).unwrap();
    fs::write(&probe_real, b"#!/bin/sh\n").unwrap();
    let probe_link = home.join(".local/bin/linear-issues-probe");
    fs::create_dir_all(probe_link.parent().unwrap()).unwrap();
    symlink(&probe_real, &probe_link).unwrap();

    let key_file_1 = tmp.join("key1.txt");
    fs::write(&key_file_1, "lin_api_from_nth4_key_1111\n").unwrap();
    let idx_cfg_1 = repo.join("linear-index/config.local.json");
    fs::create_dir_all(idx_cfg_1.parent().unwrap()).unwrap();
    fs::write(
        &idx_cfg_1,
        serde_json::json!({ "api_key_path": key_file_1.to_string_lossy() }).to_string(),
    )
    .unwrap();

    let found_nth4 = resolve_linear_idx_key_with_paths(None, Some(&probe_link), &home);
    assert_eq!(
        found_nth4.api_key.as_deref(),
        Some("lin_api_from_nth4_key_1111")
    );

    // 2. Remove nth(4) config and verify ~/.local/bin/linear-idx symlink -> ancestors().nth(2)
    fs::remove_file(&idx_cfg_1).unwrap();
    let idx_bin_real = tmp.join("other-skill/linear-index/scripts/linear-idx");
    fs::create_dir_all(idx_bin_real.parent().unwrap()).unwrap();
    fs::write(&idx_bin_real, b"#!/bin/sh\n").unwrap();
    let idx_bin_link = home.join(".local/bin/linear-idx");
    symlink(&idx_bin_real, &idx_bin_link).unwrap();

    let key_file_2 = tmp.join("key2.txt");
    fs::write(&key_file_2, "\nlin_api_from_nth2_key_2222\r\n").unwrap();
    let idx_cfg_2 = tmp.join("other-skill/linear-index/config.local.json");
    fs::write(
        &idx_cfg_2,
        serde_json::json!({ "api_key_path": key_file_2.to_string_lossy() }).to_string(),
    )
    .unwrap();

    let found_nth2 = resolve_linear_idx_key_with_paths(None, Some(&probe_link), &home);
    assert_eq!(
        found_nth2.api_key.as_deref(),
        Some("lin_api_from_nth2_key_2222")
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
#[test]
fn cache_permissions_and_reject_symlinks_and_non_sticky_writable_parent() {
    let tmp = make_temp_dir("cache-sec");
    let cache_dir = tmp.join("secure-sub");
    let cache_path = cache_dir.join("cache-v1.json");

    let mut cache = PersistedCacheV1::default();
    let sample_entry = CachedProjectIssuesV1 {
        metadata: Default::default(),
        fetched_at_ms: 1_000_000,
        organization_id: "org-a".into(),
        project: LinearProjectSummaryV1 {
            team_ids: vec![],
            id: "lp-1".into(),
            name: "mochan-skills".into(),
            url: Some("https://linear.app/acme/project/mochan-skills-1".into()),
            workspace_id: Some("org-a".into()),
            workspace_name: Some("acme".into()),
            progress_pct: Some(50),
        },
        issues: vec![],
        issues_truncated: false,
        milestones: vec![],
        team_states: BTreeMap::new(),
        team_states_status: BTreeMap::new(),
        team_states_bootstrapped: true,
        mutation_seq: 0,
    };

    // Mode A CLI partition must be rejected on write
    assert!(
        put_snapshot(
            &mut cache,
            "orca_cli",
            "any",
            "org-a",
            "lp-1",
            sample_entry.clone()
        )
        .is_err()
    );

    // Mode B GraphQL partition allowed
    put_snapshot(
        &mut cache,
        "graphql_secret",
        "0123456789abcdef",
        "org-a",
        "lp-1",
        sample_entry,
    )
    .unwrap();
    save_cache(&cache_path, &cache).unwrap();

    let dir_mode = fs::metadata(&cache_dir).unwrap().permissions().mode() & 0o777;
    let file_mode = fs::metadata(&cache_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700, "cache parent dir must be 0700");
    assert_eq!(file_mode, 0o600, "cache file must be 0600");
    assert!(load_cache(&cache_path).is_some());

    // Symlink cache file must be rejected on save & load
    let symlink_cache = cache_dir.join("symlink-cache.json");
    symlink(&cache_path, &symlink_cache).unwrap();
    assert!(load_cache(&symlink_cache).is_none());
    assert!(save_cache(&symlink_cache, &cache).is_err());

    // Non-sticky group/world-writable parent must be rejected
    let unsafe_dir = tmp.join("unsafe-writable");
    fs::create_dir_all(&unsafe_dir).unwrap();
    fs::set_permissions(&unsafe_dir, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(save_cache(&unsafe_dir.join("cache-v1.json"), &cache).is_err());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn rule_1a_cli_never_persists_to_disk_and_key_change_or_clear_offline_returns_source_unavailable() {
    let tmp = make_temp_dir("rule-1a");
    let cache_path = tmp.join("cache/cache-v1.json");
    let clock = FixedClock(1_765_584_000_000);

    // Pre-populate disk cache with old GraphQL secret key F_old
    let old_key = "lin_api_old_secret_account_a_1111";
    let old_fp = auth_fingerprint("graphql_secret", old_key);
    let mut disk = PersistedCacheV1::default();
    put_snapshot(
        &mut disk,
        "graphql_secret",
        &old_fp,
        "org-1",
        "lin-proj-1",
        CachedProjectIssuesV1 {
            metadata: Default::default(),
            fetched_at_ms: 1_765_583_990_000,
            organization_id: "org-1".into(),
            project: LinearProjectSummaryV1 {
                team_ids: vec![],
                id: "lin-proj-1".into(),
                name: "mochan-skills".into(),
                url: None,
                workspace_id: Some("org-1".into()),
                workspace_name: Some("acme".into()),
                progress_pct: None,
            },
            issues: vec![RawLinearIssueV1 {
                id: "old-issue".into(),
                identifier: "CHX-1".into(),
                title: "Old Account A secret issue".into(),
                description: None,
                url: None,
                branch_name: None,
                priority: 2,
                priority_label: "High".into(),
                estimate: None,
                due_date: None,
                updated_at: "2026-12-12T00:00:00Z".into(),
                state: IssueStateV1 {
                    id: "st1".into(),
                    name: "In Progress".into(),
                    state_type: "started".into(),
                    color: "#f2c94c".into(),
                },
                team_id: Some("team-chx".into()),
                team_key: "CHX".into(),
                assignee: None,
                labels: vec![],
                milestone: None,
                parent: None,
                children_summary: None,
            }],
            issues_truncated: false,
            milestones: vec![],
            team_states: BTreeMap::new(),
            team_states_status: BTreeMap::new(),
            team_states_bootstrapped: true,
            mutation_seq: 0,
        },
    )
    .unwrap();
    save_cache(&cache_path, &disk).unwrap();

    // 1. Mode A CLI online query succeeds -> must NOT write any CLI partition to disk cache
    let cli_runner = CountingSubprocessRunner {
        calls: AtomicUsize::new(0),
        responder: Box::new(|_prog, args| {
            let joined = args.join(" ");
            let body = if joined.contains("project list") {
                serde_json::json!({
                    "ok": true,
                    "result": {
                        "projects": [{
                            "id": "lin-proj-1",
                            "name": "mochan-skills",
                            "workspaceId": "org-1",
                            "workspaceName": "acme"
                        }],
                        "truncated": false,
                        "meta": { "hasMore": false, "partial": false, "workspaceErrors": [] }
                    }
                })
            } else {
                serde_json::json!({
                    "ok": true,
                    "result": {
                        "issues": [{
                            "id": "cli-issue-a",
                            "identifier": "CHX-108",
                            "title": "CLI Account A visible issue",
                            "state": { "id": "s1", "name": "In Progress", "type": "started", "color": "#f2c94c" },
                            "team": { "key": "CHX" },
                            "priority": 2,
                            "priorityLabel": "High",
                            "updatedAt": "2026-12-12T10:00:00Z"
                        }],
                        "truncated": false,
                        "meta": { "hasMore": false, "partial": false, "workspaceErrors": [] }
                    }
                })
            };
            Ok(ProcessOutput {
                status_code: Some(0),
                stdout: body.to_string().into_bytes(),
                stderr: vec![],
            })
        }),
    };

    let input_no_key = base_query_input();
    let env_cli = QueryRuntimeEnv {
        http: &FailingHttp,
        runner: &cli_runner,
        clock: &clock,
        cache_path: cache_path.clone(),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("empty-home"),
        cached_only: false,
        force_refresh: false,
    };
    let snap_cli = execute_query(&input_no_key, &env_cli);
    assert_eq!(snap_cli.data_source, DataSourceMode::OrcaCli);
    assert_eq!(snap_cli.mapping_status, MappingStatus::Mapped);
    assert!(snap_cli.cli_memory_payload.is_some());

    // Verify disk cache still has ZERO orca_cli partitions
    let reloaded = load_cache(&cache_path).unwrap();
    assert!(
        reloaded
            .snapshots
            .keys()
            .all(|k| !k.starts_with("orca_cli:")),
        "Mode A CLI must never write to PersistedCacheV1"
    );

    // 2. Cleared API key + offline (CLI fails) -> must NEVER read old GraphQL disk cache!
    let offline_runner = CountingSubprocessRunner {
        calls: AtomicUsize::new(0),
        responder: Box::new(|_, _| Err(ProbeErrorCode::SubprocessFailed)),
    };
    let env_offline = QueryRuntimeEnv {
        http: &FailingHttp,
        runner: &offline_runner,
        clock: &clock,
        cache_path: cache_path.clone(),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("empty-home"),
        cached_only: false,
        force_refresh: false,
    };
    let snap_cleared_offline = execute_query(&input_no_key, &env_offline);
    assert_eq!(
        snap_cleared_offline.mapping_status,
        MappingStatus::SourceUnavailable
    );
    assert!(snap_cleared_offline.groups.is_empty());

    // 3. Replaced API key (F_new != F_old) + offline -> must NEVER read F_old disk cache!
    let mut input_new_key = base_query_input();
    input_new_key.secret_api_key = Some("lin_api_new_secret_account_b_2222".into());
    let snap_new_key_offline = execute_query(&input_new_key, &env_offline);
    assert_eq!(
        snap_new_key_offline.mapping_status,
        MappingStatus::SourceUnavailable
    );
    assert!(snap_new_key_offline.groups.is_empty());

    // 4. --cached-only must NEVER invoke SubprocessRunner (calls == 0)
    let zero_runner = CountingSubprocessRunner {
        calls: AtomicUsize::new(0),
        responder: Box::new(|_, _| {
            panic!("SubprocessRunner must not be invoked in --cached-only mode")
        }),
    };
    let mut input_old_key = base_query_input();
    input_old_key.secret_api_key = Some(old_key.into());
    let env_cached_only = QueryRuntimeEnv {
        http: &FailingHttp,
        runner: &zero_runner,
        clock: &clock,
        cache_path: cache_path.clone(),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("empty-home"),
        cached_only: true,
        force_refresh: false,
    };
    let snap_cached = execute_query(&input_old_key, &env_cached_only);
    assert_eq!(zero_runner.calls.load(Ordering::SeqCst), 0);
    assert_eq!(snap_cached.mapping_status, MappingStatus::Mapped);
    assert_eq!(snap_cached.counts.total_open, 1);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn offline_lookup_honors_settings_mappings_and_returns_none_on_same_name_ambiguity() {
    let mut cache = PersistedCacheV1::default();
    let fp = "0123456789abcdef";
    let make_entry = |id: &str, name: &str, ts: i64| CachedProjectIssuesV1 {
        metadata: Default::default(),
        fetched_at_ms: ts,
        organization_id: "org-1".into(),
        project: LinearProjectSummaryV1 {
            team_ids: vec![],
            id: id.into(),
            name: name.into(),
            url: None,
            workspace_id: Some("org-1".into()),
            workspace_name: Some("acme".into()),
            progress_pct: None,
        },
        issues: vec![],
        issues_truncated: false,
        milestones: vec![],
        team_states: BTreeMap::new(),
        team_states_status: BTreeMap::new(),
        team_states_bootstrapped: true,
        mutation_seq: 0,
    };

    put_snapshot(
        &mut cache,
        "graphql_secret",
        fp,
        "org-1",
        "lp-a",
        make_entry("lp-a", "dup-name", 100),
    )
    .unwrap();
    put_snapshot(
        &mut cache,
        "graphql_secret",
        fp,
        "org-1",
        "lp-b",
        make_entry("lp-b", "dup-name", 200),
    )
    .unwrap();
    put_snapshot(
        &mut cache,
        "graphql_secret",
        fp,
        "org-1",
        "lp-target",
        make_entry("lp-target", "custom-linear", 300),
    )
    .unwrap();

    // 1. Ambiguous same-name projects in same partition -> conservatively None
    let amb = find_offline_snapshot(&cache, "graphql_secret", fp, None, &["dup-name".into()]);
    assert!(
        amb.is_none(),
        "ambiguous same-name offline projects must return None"
    );

    // 2. Explicit settings mapping by ID disambiguates cleanly
    let mapped_id = find_offline_snapshot(
        &cache,
        "graphql_secret",
        fp,
        Some(r#"{"dup-name":"lp-a"}"#),
        &["dup-name".into()],
    );
    assert_eq!(mapped_id.map(|e| e.project.id.as_str()), Some("lp-a"));

    // 3. Explicit settings mapping pointing to missing project must NOT fall back to local folder name
    let mapped_miss = find_offline_snapshot(
        &cache,
        "graphql_secret",
        fp,
        Some(r#"{"custom-linear":"does-not-exist"}"#),
        &["custom-linear".into()],
    );
    assert!(
        mapped_miss.is_none(),
        "explicit mapping miss must never fall back to directory name"
    );

    // 4. Explicit settings mapping pointing to ambiguous name returns None
    let mapped_amb = find_offline_snapshot(
        &cache,
        "graphql_secret",
        fp,
        Some(r#"{"local-repo":"dup-name"}"#),
        &["local-repo".into()],
    );
    assert!(mapped_amb.is_none());
}

#[test]
fn legacy_v010_cache_triggers_single_team_states_bootstrap_without_looping() {
    let tmp = make_temp_dir("bootstrap");
    let cache_path = tmp.join("cache-v1.json");
    let key = "lin_api_bootstrap_key_1234";
    let fp = auth_fingerprint("graphql_secret", key);

    let mut cache = PersistedCacheV1::default();
    put_catalog(
        &mut cache,
        "graphql_secret",
        &fp,
        CachedCatalogEntryV1 {
            teams_indexed: true,
            teams: vec![],
            teams_truncated: false,
            fetched_at_ms: 1_000_000,
            viewer_id: Some("u1".into()),
            viewer_display_name: Some("alice".into()),
            organization_id: "org-1".into(),
            organization_name: Some("acme".into()),
            projects: vec![LinearProjectSummaryV1 {
                team_ids: vec![],
                id: "lp-1".into(),
                name: "mochan-skills".into(),
                url: None,
                workspace_id: Some("org-1".into()),
                workspace_name: Some("acme".into()),
                progress_pct: Some(50),
            }],
            projects_truncated: false,
        },
    )
    .unwrap();
    put_snapshot(
        &mut cache,
        "graphql_secret",
        &fp,
        "org-1",
        "lp-1",
        CachedProjectIssuesV1 {
            metadata: Default::default(),
            fetched_at_ms: 1_000_000,
            organization_id: "org-1".into(),
            project: LinearProjectSummaryV1 {
                team_ids: vec![],
                id: "lp-1".into(),
                name: "mochan-skills".into(),
                url: None,
                workspace_id: Some("org-1".into()),
                workspace_name: Some("acme".into()),
                progress_pct: Some(50),
            },
            issues: vec![],
            issues_truncated: false,
            milestones: vec![],
            team_states: BTreeMap::new(),
            team_states_status: BTreeMap::new(),
            team_states_bootstrapped: false,
            mutation_seq: 0,
        },
    )
    .unwrap();
    save_cache(&cache_path, &cache).unwrap();

    struct CountingHttp {
        calls: AtomicUsize,
    }
    impl HttpClient for CountingHttp {
        fn send(&self, req: &CurlRequest, _rem: Duration) -> Result<HttpResponse, ProbeErrorCode> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let body = req.body.as_deref().unwrap_or("");
            if body.contains("ProjectOpenIssues") {
                Ok(HttpResponse {
                    status: 200,
                    body: serde_json::json!({
                        "data": {
                            "issues": {
                                "pageInfo": { "hasNextPage": false, "endCursor": null },
                                "nodes": [{
                                    "id": "i1", "identifier": "CHX-1", "title": "Task",
                                    "priority": 2, "priorityLabel": "High", "updatedAt": "2026-12-13T00:00:00Z",
                                    "state": { "id": "s1", "name": "Todo", "type": "unstarted", "color": "#e2e2e2" },
                                    "team": { "id": "tid-1", "key": "CHX" }, "labels": { "nodes": [] }
                                }]
                            }
                        }
                    }).to_string().into_bytes(),
                })
            } else {
                Err(ProbeErrorCode::GraphqlError)
            }
        }
    }

    let http = CountingHttp {
        calls: AtomicUsize::new(0),
    };
    let runner = CountingSubprocessRunner {
        calls: AtomicUsize::new(0),
        responder: Box::new(|_, _| Err(ProbeErrorCode::SubprocessFailed)),
    };
    let clock = FixedClock(1_005_000);
    let mut input = base_query_input();
    input.secret_api_key = Some(key.into());
    let env = QueryRuntimeEnv {
        http: &http,
        runner: &runner,
        clock: &clock,
        cache_path: cache_path.clone(),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("empty-home"),
        cached_only: false,
        force_refresh: false,
    };

    let snap1 = execute_query(&input, &env);
    assert_eq!(snap1.mapping_status, MappingStatus::Mapped);
    assert_eq!(
        snap1.team_states_status.get("CHX"),
        Some(&TeamStatesLoadStatusV1::Failed)
    );
    let calls_after_first = http.calls.load(Ordering::SeqCst);
    assert_eq!(calls_after_first, 3); // Issues, states and independent milestone lookup.
    assert!(!snap1.metadata.metadata_complete);
    assert_eq!(snap1.metadata.metadata_fetched_at_ms, 0);

    let snap2 = execute_query(&input, &env);
    assert_eq!(snap2.mapping_status, MappingStatus::Mapped);
    assert_eq!(
        http.calls.load(Ordering::SeqCst),
        calls_after_first + 2,
        "retry only incomplete metadata, never loop issue bootstrap"
    );

    let _ = fs::remove_dir_all(&tmp);
}
