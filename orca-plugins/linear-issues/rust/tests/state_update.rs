use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use linear_issues_probe::auth::auth_fingerprint;
use linear_issues_probe::cache::{
    CachedProjectIssuesV1, PersistedCacheV1, SnapshotPartitionRef, load_cache, put_snapshot,
    save_cache, save_snapshot_if_unmutated,
};
use linear_issues_probe::cli::{QueryRuntimeEnv, execute_query};
use linear_issues_probe::model::{
    DataSourceMode, IssueStateV1, LinearProjectSummaryV1, MappingStatus, MutationContextV1,
    OrcaFocusedContextV1, OrcaProjectEntryV1, OrcaWorkspaceEntryV1, ProbeErrorCode, QueryInputV1,
    RawLinearIssueV1, TeamStatesLoadStatusV1,
};
use linear_issues_probe::state_update::{
    UpdateStateInputV1, execute_update_state, sanitized_mutation_error_message,
};
use linear_issues_probe::subprocess::{
    Clock, CurlRequest, HttpClient, HttpResponse, ProcessOutput, SubprocessRunner,
};
use linear_issues_probe::team_states::{
    TeamStatesInputV1, compute_auth_state_token, execute_team_states,
};

struct StepClock {
    now_ms: AtomicI64,
}

impl StepClock {
    fn new(start_ms: i64) -> Self {
        Self {
            now_ms: AtomicI64::new(start_ms),
        }
    }
    fn advance(&self, delta_ms: i64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for StepClock {
    fn now_instant(&self) -> Instant {
        Instant::now()
    }
    fn now_epoch_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }
    fn sleep(&self, _d: Duration) {}
}

type HttpHandler =
    Box<dyn Fn(&CurlRequest, Duration) -> Result<HttpResponse, ProbeErrorCode> + Send + Sync>;

struct FnHttp {
    calls: AtomicUsize,
    handler: HttpHandler,
}

impl FnHttp {
    fn new(handler: HttpHandler) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            handler,
        }
    }
}

impl HttpClient for FnHttp {
    fn send(&self, req: &CurlRequest, rem: Duration) -> Result<HttpResponse, ProbeErrorCode> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        (self.handler)(req, rem)
    }
}

type CliHandler =
    Box<dyn Fn(&[&str], Duration) -> Result<ProcessOutput, ProbeErrorCode> + Send + Sync>;

struct FnRunner {
    calls: AtomicUsize,
    recorded: Mutex<Vec<Vec<String>>>,
    handler: CliHandler,
}

impl FnRunner {
    fn new(handler: CliHandler) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            recorded: Mutex::new(Vec::new()),
            handler,
        }
    }
}

impl SubprocessRunner for FnRunner {
    fn run(
        &self,
        _program: &str,
        args: &[&str],
        _env: &[(&str, &str)],
        _stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<ProcessOutput, ProbeErrorCode> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.recorded
            .lock()
            .unwrap()
            .push(args.iter().map(|s| (*s).to_string()).collect());
        (self.handler)(args, timeout)
    }
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "linear-issues-state-upd-{}-{}-{}",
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

fn sample_raw_issue(id: &str, ident: &str, team_id: &str, team_key: &str) -> RawLinearIssueV1 {
    RawLinearIssueV1 {
        id: id.into(),
        identifier: ident.into(),
        title: format!("Task {ident}"),
        description: None,
        url: Some(format!("https://linear.app/acme/issue/{ident}/task")),
        branch_name: None,
        priority: 2,
        priority_label: "High".into(),
        estimate: None,
        due_date: None,
        updated_at: "2026-12-12T10:00:00Z".into(),
        state: IssueStateV1 {
            id: "st-todo".into(),
            name: "Todo".into(),
            state_type: "unstarted".into(),
            color: "#e2e2e2".into(),
        },
        team_id: Some(team_id.into()),
        team_key: team_key.into(),
        assignee: None,
        labels: vec![],
        milestone: None,
        parent: None,
        children_summary: None,
    }
}

fn sample_query_input(key: Option<&str>) -> QueryInputV1 {
    QueryInputV1 {
        context: Some(OrcaFocusedContextV1 {
            workspace_id: Some("ws-1".into()),
            branch: "main".into(),
            display_name: "main".into(),
        }),
        projects: vec![OrcaProjectEntryV1 {
            id: "orca-p1".into(),
            name: "mochan-skills".into(),
            kind: "git".into(),
            host_id: Some("local".into()),
            path: "/tmp/mochan-skills".into(),
            hidden: false,
        }],
        workspaces: vec![OrcaWorkspaceEntryV1 {
            id: "ws-1".into(),
            kind: "worktree".into(),
            name: "main".into(),
            project: Some("mochan-skills".into()),
            project_id: Some("orca-p1".into()),
            path: "/tmp/mochan-skills".into(),
            branch: Some("main".into()),
            host_id: Some("local".into()),
            status_state: None,
        }],
        secret_api_key: key.map(ToString::to_string),
        use_linear_idx_key: false,
        ttl_secs: 90,
        ..QueryInputV1::default()
    }
}

#[test]
fn t1_identity_gate_blocks_missing_key_swapped_key_offline_and_invalid_cli_workspace() {
    let tmp = make_temp_dir("t1-identity");
    let clock = StepClock::new(1_765_584_000_000);
    let http = FnHttp::new(Box::new(|_, _| panic!("HTTP must not be called")));
    let runner = FnRunner::new(Box::new(|_, _| panic!("CLI must not be called")));
    let env = QueryRuntimeEnv {
        http: &http,
        runner: &runner,
        clock: &clock,
        cache_path: tmp.join("cache-v1.json"),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("home"),
        cached_only: false,
        force_refresh: false,
    };

    let key_a = "lin_api_account_a_key_123456";
    let fp_a = auth_fingerprint("graphql_secret", key_a);
    let ctx_a = MutationContextV1 {
        data_source: DataSourceMode::GraphqlSecret,
        auth_state_token: format!("graphql_secret:{fp_a}"),
        organization_id: Some("org-1".into()),
        workspace_id: None,
        project_id: "lp-1".into(),
    };

    // 1. Key disappeared -> must fail IdentityMismatch, never fall back to CLI
    let out_missing = execute_update_state(
        &UpdateStateInputV1 {
            issue_id: "iss-1".into(),
            state_id: "st-started".into(),
            state_name: Some("In Progress".into()),
            expected_context: ctx_a.clone(),
            secret_api_key: None,
            use_linear_idx_key: false,
            orca_bin: None,
        },
        &env,
    );
    assert!(!out_missing.ok);
    assert_eq!(
        out_missing.diagnostic_code,
        Some(ProbeErrorCode::IdentityMismatch)
    );

    // 2. Swapped key in same source -> IdentityMismatch
    let out_swapped = execute_update_state(
        &UpdateStateInputV1 {
            issue_id: "iss-1".into(),
            state_id: "st-started".into(),
            state_name: None,
            expected_context: ctx_a,
            secret_api_key: Some("lin_api_account_b_key_999999".into()),
            use_linear_idx_key: false,
            orca_bin: None,
        },
        &env,
    );
    assert!(!out_swapped.ok);
    assert_eq!(
        out_swapped.diagnostic_code,
        Some(ProbeErrorCode::IdentityMismatch)
    );

    // 3. CacheOffline rejected as InvalidInput
    let out_offline = execute_update_state(
        &UpdateStateInputV1 {
            issue_id: "iss-1".into(),
            state_id: "st-started".into(),
            state_name: None,
            expected_context: MutationContextV1 {
                data_source: DataSourceMode::CacheOffline,
                auth_state_token: "no_api_key".into(),
                organization_id: Some("org-1".into()),
                workspace_id: None,
                project_id: "lp-1".into(),
            },
            secret_api_key: None,
            use_linear_idx_key: false,
            orca_bin: None,
        },
        &env,
    );
    assert!(!out_offline.ok);
    assert_eq!(
        out_offline.diagnostic_code,
        Some(ProbeErrorCode::InvalidInput)
    );

    // 4. CLI missing workspace_id or workspace_id == "all" rejected
    for bad_ws in [None, Some(String::new()), Some("all".to_string())] {
        let out_cli = execute_update_state(
            &UpdateStateInputV1 {
                issue_id: "iss-1".into(),
                state_id: "st-started".into(),
                state_name: None,
                expected_context: MutationContextV1 {
                    data_source: DataSourceMode::OrcaCli,
                    auth_state_token: "no_api_key".into(),
                    organization_id: None,
                    workspace_id: bad_ws,
                    project_id: "lp-1".into(),
                },
                secret_api_key: None,
                use_linear_idx_key: false,
                orca_bin: None,
            },
            &env,
        );
        assert!(!out_cli.ok);
        assert_eq!(out_cli.diagnostic_code, Some(ProbeErrorCode::InvalidInput));
    }

    assert_eq!(http.calls.load(Ordering::SeqCst), 0);
    assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t2_rejects_same_name_different_state_id_or_mismatched_issue_id() {
    let tmp = make_temp_dir("t2-exact-uuid");
    let clock = StepClock::new(1_765_584_000_000);
    let key = "lin_api_exact_uuid_key_1234";
    let fp = auth_fingerprint("graphql_secret", key);

    let http = FnHttp::new(Box::new(|req, _| {
        let body = req.body.as_deref().unwrap_or("");
        if body.contains("issueUpdate") {
            // Returns same state name "In Progress" but DIFFERENT state.id!
            let resp = serde_json::json!({
                "data": {
                    "issueUpdate": {
                        "success": true,
                        "issue": {
                            "id": "iss-1",
                            "identifier": "CHX-1",
                            "updatedAt": "2026-12-13T00:00:00Z",
                            "state": { "id": "st-WRONG-uuid", "name": "In Progress", "type": "started", "color": "#22c55e" }
                        }
                    }
                }
            });
            Ok(HttpResponse {
                status: 200,
                body: resp.to_string().into_bytes(),
            })
        } else {
            // Read-only recheck returns wrong issue.id
            let resp = serde_json::json!({
                "data": {
                    "issue": {
                        "id": "iss-OTHER",
                        "identifier": "CHX-2",
                        "title": "Other",
                        "updatedAt": "2026-12-13T00:00:00Z",
                        "state": { "id": "st-target-uuid", "name": "In Progress", "type": "started", "color": "#22c55e" },
                        "team": { "id": "team-1", "key": "CHX" }
                    }
                }
            });
            Ok(HttpResponse {
                status: 200,
                body: resp.to_string().into_bytes(),
            })
        }
    }));
    let runner = FnRunner::new(Box::new(|_, _| panic!("CLI must not be called")));
    let env = QueryRuntimeEnv {
        http: &http,
        runner: &runner,
        clock: &clock,
        cache_path: tmp.join("cache-v1.json"),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("home"),
        cached_only: false,
        force_refresh: false,
    };

    let out = execute_update_state(
        &UpdateStateInputV1 {
            issue_id: "iss-1".into(),
            state_id: "st-target-uuid".into(),
            state_name: Some("In Progress".into()),
            expected_context: MutationContextV1 {
                data_source: DataSourceMode::GraphqlSecret,
                auth_state_token: format!("graphql_secret:{fp}"),
                organization_id: Some("org-1".into()),
                workspace_id: None,
                project_id: "lp-1".into(),
            },
            secret_api_key: Some(key.into()),
            use_linear_idx_key: false,
            orca_bin: None,
        },
        &env,
    );
    assert!(!out.ok);
    assert!(out.unconfirmed);
    assert_eq!(out.diagnostic_code, Some(ProbeErrorCode::WriteUnconfirmed));
    assert_eq!(
        http.calls.load(Ordering::SeqCst),
        2,
        "1 write + 1 readonly recheck only"
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t3_static_sanitized_error_messages_never_leak_upstream_secrets() {
    let tmp = make_temp_dir("t3-sanitize");
    let clock = StepClock::new(1_765_584_000_000);
    let key = "lin_api_SECRET_LEAK_TOKEN_999";
    let fp = auth_fingerprint("graphql_secret", key);

    let http = FnHttp::new(Box::new(|_, _| {
        let resp = serde_json::json!({
            "errors": [{ "message": "Invalid token lin_api_SECRET_LEAK_TOKEN_999 from upstream" }]
        });
        Ok(HttpResponse {
            status: 200,
            body: resp.to_string().into_bytes(),
        })
    }));
    let runner = FnRunner::new(Box::new(|_, _| Err(ProbeErrorCode::SubprocessFailed)));
    let env = QueryRuntimeEnv {
        http: &http,
        runner: &runner,
        clock: &clock,
        cache_path: tmp.join("cache-v1.json"),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("home"),
        cached_only: false,
        force_refresh: false,
    };

    let out = execute_update_state(
        &UpdateStateInputV1 {
            issue_id: "iss-1".into(),
            state_id: "st-done".into(),
            state_name: None,
            expected_context: MutationContextV1 {
                data_source: DataSourceMode::GraphqlSecret,
                auth_state_token: format!("graphql_secret:{fp}"),
                organization_id: Some("org-1".into()),
                workspace_id: None,
                project_id: "lp-1".into(),
            },
            secret_api_key: Some(key.into()),
            use_linear_idx_key: false,
            orca_bin: None,
        },
        &env,
    );
    let serialized = serde_json::to_string(&out).unwrap();
    assert!(!serialized.contains("lin_api_SECRET_LEAK_TOKEN_999"));
    assert!(!sanitized_mutation_error_message(ProbeErrorCode::WriteUnconfirmed).is_empty());
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t4_cli_write_unconfirmed_rechecks_once_and_never_retries_write_on_recheck_timeout() {
    let tmp = make_temp_dir("t4-cli-recheck");
    let clock = StepClock::new(1_765_584_000_000);
    let http = FnHttp::new(Box::new(|_, _| panic!("HTTP must not be called in Mode A")));

    // Case A: linear_write_unconfirmed -> recheck confirms exact issue.id + state.id -> ok: true
    let runner_recover = FnRunner::new(Box::new(|args, timeout| {
        if args.contains(&"status") && args.contains(&"set") {
            assert!(
                timeout >= Duration::from_secs(75),
                "CLI write timeout must exceed 75s"
            );
            let err_body = serde_json::json!({
                "ok": false,
                "error": { "code": "linear_write_unconfirmed", "message": "unconfirmed" }
            });
            Ok(ProcessOutput {
                status_code: Some(1),
                stdout: err_body.to_string().into_bytes(),
                stderr: vec![],
            })
        } else {
            let issue_body = serde_json::json!({
                "ok": true,
                "result": {
                    "issue": {
                        "id": "iss-uuid-1",
                        "identifier": "CHX-111",
                        "title": "Recovered",
                        "state": { "id": "st-done-uuid", "name": "Done", "type": "completed", "color": "#5e6ad2" },
                        "team": { "id": "team-1", "key": "CHX" },
                        "updatedAt": "2026-12-13T00:00:00Z"
                    }
                }
            });
            Ok(ProcessOutput {
                status_code: Some(0),
                stdout: issue_body.to_string().into_bytes(),
                stderr: vec![],
            })
        }
    }));

    let env_recover = QueryRuntimeEnv {
        http: &http,
        runner: &runner_recover,
        clock: &clock,
        cache_path: tmp.join("cache-a.json"),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("home"),
        cached_only: false,
        force_refresh: false,
    };
    let input = UpdateStateInputV1 {
        issue_id: "iss-uuid-1".into(),
        state_id: "st-done-uuid".into(),
        state_name: Some("Done".into()),
        expected_context: MutationContextV1 {
            data_source: DataSourceMode::OrcaCli,
            auth_state_token: compute_auth_state_token(None),
            organization_id: None,
            workspace_id: Some("ws-org-1".into()),
            project_id: "lp-1".into(),
        },
        secret_api_key: None,
        use_linear_idx_key: false,
        orca_bin: Some("orca".into()),
    };
    let out_ok = execute_update_state(&input, &env_recover);
    assert!(out_ok.ok);
    assert!(out_ok.removed_from_open);
    assert_eq!(
        out_ok.state.as_ref().map(|s| s.id.as_str()),
        Some("st-done-uuid")
    );

    // Case B: write times out + recheck times out -> status set called ONLY ONCE, returns WriteUnconfirmed
    let status_set_calls = Arc::new(AtomicUsize::new(0));
    let ssc = Arc::clone(&status_set_calls);
    let runner_timeout = FnRunner::new(Box::new(move |args, _| {
        if args.contains(&"status") && args.contains(&"set") {
            ssc.fetch_add(1, Ordering::SeqCst);
        }
        Err(ProbeErrorCode::DeadlineExceeded)
    }));
    let env_timeout = QueryRuntimeEnv {
        http: &http,
        runner: &runner_timeout,
        clock: &clock,
        cache_path: tmp.join("cache-b.json"),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("home"),
        cached_only: false,
        force_refresh: false,
    };
    let out_unconf = execute_update_state(&input, &env_timeout);
    assert!(!out_unconf.ok);
    assert!(out_unconf.unconfirmed);
    assert_eq!(
        out_unconf.diagnostic_code,
        Some(ProbeErrorCode::WriteUnconfirmed)
    );
    assert_eq!(
        status_set_calls.load(Ordering::SeqCst),
        1,
        "must NEVER auto-retry write"
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t5_concurrent_writes_and_stale_query_cannot_overwrite_mutated_cache_partition() {
    let tmp = make_temp_dir("t5-cache-seq");
    let cache_path = tmp.join("cache-v1.json");
    let key = "lin_api_cache_seq_key_1234";
    let fp = auth_fingerprint("graphql_secret", key);

    let mut disk = PersistedCacheV1::default();
    let initial_entry = CachedProjectIssuesV1 {
        metadata: Default::default(),
        fetched_at_ms: 1_000,
        organization_id: "org-1".into(),
        project: LinearProjectSummaryV1 {
            team_ids: vec![],
            id: "lp-1".into(),
            name: "mochan-skills".into(),
            url: None,
            workspace_id: Some("org-1".into()),
            workspace_name: Some("acme".into()),
            progress_pct: None,
        },
        issues: vec![
            sample_raw_issue("iss-1", "CHX-1", "team-1", "CHX"),
            sample_raw_issue("iss-2", "CHX-2", "team-1", "CHX"),
        ],
        issues_truncated: false,
        milestones: vec![],
        team_states: BTreeMap::new(),
        team_states_status: BTreeMap::new(),
        team_states_bootstrapped: true,
        mutation_seq: 0,
    };
    put_snapshot(
        &mut disk,
        "graphql_secret",
        &fp,
        "org-1",
        "lp-1",
        initial_entry.clone(),
    )
    .unwrap();
    save_cache(&cache_path, &disk).unwrap();

    // Two concurrent update-state calls on iss-1 (In Progress) and iss-2 (Done -> removed)
    let http = FnHttp::new(Box::new(|req, _| {
        let body = req.body.as_deref().unwrap_or("");
        let resp = if body.contains("iss-1") {
            serde_json::json!({
                "data": { "issueUpdate": { "success": true, "issue": {
                    "id": "iss-1", "identifier": "CHX-1", "updatedAt": "2026-12-13T01:00:00Z",
                    "state": { "id": "st-started", "name": "In Progress", "type": "started", "color": "#22c55e" }
                }}}
            })
        } else {
            serde_json::json!({
                "data": { "issueUpdate": { "success": true, "issue": {
                    "id": "iss-2", "identifier": "CHX-2", "updatedAt": "2026-12-13T01:00:00Z",
                    "state": { "id": "st-done", "name": "Done", "type": "completed", "color": "#5e6ad2" }
                }}}
            })
        };
        Ok(HttpResponse {
            status: 200,
            body: resp.to_string().into_bytes(),
        })
    }));
    let runner = FnRunner::new(Box::new(|_, _| Err(ProbeErrorCode::SubprocessFailed)));
    let clock = StepClock::new(2_000);
    let env = QueryRuntimeEnv {
        http: &http,
        runner: &runner,
        clock: &clock,
        cache_path: cache_path.clone(),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("home"),
        cached_only: false,
        force_refresh: false,
    };

    let ctx = MutationContextV1 {
        data_source: DataSourceMode::GraphqlSecret,
        auth_state_token: format!("graphql_secret:{fp}"),
        organization_id: Some("org-1".into()),
        workspace_id: None,
        project_id: "lp-1".into(),
    };
    let r1 = execute_update_state(
        &UpdateStateInputV1 {
            issue_id: "iss-1".into(),
            state_id: "st-started".into(),
            state_name: None,
            expected_context: ctx.clone(),
            secret_api_key: Some(key.into()),
            use_linear_idx_key: false,
            orca_bin: None,
        },
        &env,
    );
    let r2 = execute_update_state(
        &UpdateStateInputV1 {
            issue_id: "iss-2".into(),
            state_id: "st-done".into(),
            state_name: None,
            expected_context: ctx,
            secret_api_key: Some(key.into()),
            use_linear_idx_key: false,
            orca_bin: None,
        },
        &env,
    );
    assert!(r1.ok && r1.cache_synced && !r1.removed_from_open);
    assert!(r2.ok && r2.cache_synced && r2.removed_from_open);

    // A stale query captured pre_fetch_seq = 0 tries to overwrite with stale initial_entry -> MUST BE REJECTED!
    let saved = save_snapshot_if_unmutated(
        &cache_path,
        SnapshotPartitionRef {
            source_kind: "graphql_secret",
            auth_fingerprint: &fp,
            organization_id: "org-1",
            project_id: "lp-1",
        },
        0,
        initial_entry,
    )
    .unwrap();
    assert_eq!(saved.mutation_seq, 2);
    assert_eq!(saved.issues.len(), 1);
    assert_eq!(saved.issues[0].id, "iss-1");
    assert_eq!(saved.issues[0].state.id, "st-started");

    let _ = fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
#[test]
fn t6_lock_failure_never_deletes_shared_cache_file_and_returns_cache_synced_false() {
    let tmp = make_temp_dir("t6-lock-fail");
    let cache_dir = tmp.join("cache");
    let cache_path = cache_dir.join("cache-v1.json");
    let key = "lin_api_lock_fail_key_1234";
    let fp = auth_fingerprint("graphql_secret", key);

    let mut disk = PersistedCacheV1::default();
    let other_entry = CachedProjectIssuesV1 {
        metadata: Default::default(),
        fetched_at_ms: 1_000,
        organization_id: "org-other".into(),
        project: LinearProjectSummaryV1 {
            team_ids: vec![],
            id: "lp-other".into(),
            name: "other-project".into(),
            url: None,
            workspace_id: Some("org-other".into()),
            workspace_name: Some("other".into()),
            progress_pct: None,
        },
        issues: vec![sample_raw_issue("iss-other", "OTH-1", "team-o", "OTH")],
        issues_truncated: false,
        milestones: vec![],
        team_states: BTreeMap::new(),
        team_states_status: BTreeMap::new(),
        team_states_bootstrapped: true,
        mutation_seq: 7,
    };
    put_snapshot(
        &mut disk,
        "graphql_secret",
        &fp,
        "org-other",
        "lp-other",
        other_entry,
    )
    .unwrap();
    save_cache(&cache_path, &disk).unwrap();

    // Sabotage lock file with a symlink so acquiring the lock fails cleanly
    let lock_path = cache_dir.join("cache-v1.lock");
    symlink(tmp.join("nonexistent-target"), &lock_path).unwrap();

    let http = FnHttp::new(Box::new(|_, _| {
        let resp = serde_json::json!({
            "data": { "issueUpdate": { "success": true, "issue": {
                "id": "iss-1", "identifier": "CHX-1", "updatedAt": "2026-12-13T01:00:00Z",
                "state": { "id": "st-started", "name": "In Progress", "type": "started", "color": "#22c55e" }
            }}}
        });
        Ok(HttpResponse {
            status: 200,
            body: resp.to_string().into_bytes(),
        })
    }));
    let runner = FnRunner::new(Box::new(|_, _| Err(ProbeErrorCode::SubprocessFailed)));
    let clock = StepClock::new(2_000);
    let env = QueryRuntimeEnv {
        http: &http,
        runner: &runner,
        clock: &clock,
        cache_path: cache_path.clone(),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("home"),
        cached_only: false,
        force_refresh: false,
    };

    let out = execute_update_state(
        &UpdateStateInputV1 {
            issue_id: "iss-1".into(),
            state_id: "st-started".into(),
            state_name: None,
            expected_context: MutationContextV1 {
                data_source: DataSourceMode::GraphqlSecret,
                auth_state_token: format!("graphql_secret:{fp}"),
                organization_id: Some("org-1".into()),
                workspace_id: None,
                project_id: "lp-1".into(),
            },
            secret_api_key: Some(key.into()),
            use_linear_idx_key: false,
            orca_bin: None,
        },
        &env,
    );
    assert!(out.ok);
    assert!(
        !out.cache_synced,
        "lock failure must report cache_synced=false"
    );

    // Shared cache file MUST STILL EXIST with other org/project partition & mutation_seq intact!
    assert!(
        cache_path.exists(),
        "must NEVER delete shared cache-v1.json on lock failure"
    );
    let intact = load_cache(&cache_path).expect("cache file must remain readable");
    let other = intact
        .snapshots
        .get(&format!("graphql_secret:{fp}:org-other:lp-other"))
        .expect("other partition must survive intact");
    assert_eq!(other.mutation_seq, 7);
    assert_eq!(other.issues[0].identifier, "OTH-1");
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t7_slow_main_query_18s_shared_budget_preserves_issues_and_marks_remaining_teams_missing() {
    let tmp = make_temp_dir("t7-budget");
    let key = "lin_api_budget_key_123456";
    let clock = Arc::new(StepClock::new(1_765_584_000_000));
    let clock_for_http = Arc::clone(&clock);

    let http = FnHttp::new(Box::new(move |req, _| {
        let body = req.body.as_deref().unwrap_or("");
        if body.contains("CatalogFirst") {
            let resp = serde_json::json!({
                "data": {
                    "viewer": { "id": "u1", "name": "Alice", "displayName": "alice", "organization": { "id": "org-1", "name": "acme", "urlKey": "acme" } },
                    "projects": { "pageInfo": { "hasNextPage": false, "endCursor": null }, "nodes": [{ "id": "lp-1", "name": "mochan-skills", "url": "https://linear.app/acme/project/ms", "progress": 0.5 }] }
                }
            });
            Ok(HttpResponse {
                status: 200,
                body: resp.to_string().into_bytes(),
            })
        } else if body.contains("ProjectOpenIssues") {
            // Simulate 18s spent in main catalog + open issues fetch
            clock_for_http.advance(18_000);
            let resp = serde_json::json!({
                "data": {
                    "issues": {
                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                        "nodes": [
                            { "id": "i1", "identifier": "T1-1", "title": "Issue 1", "priority": 2, "priorityLabel": "High", "updatedAt": "2026-12-13T00:00:00Z", "state": { "id": "s1", "name": "Todo", "type": "unstarted", "color": "#e2e2e2" }, "team": { "id": "tid-1", "key": "T1" }, "labels": { "nodes": [] } },
                            { "id": "i2", "identifier": "T2-1", "title": "Issue 2", "priority": 2, "priorityLabel": "High", "updatedAt": "2026-12-13T00:00:00Z", "state": { "id": "s2", "name": "Todo", "type": "unstarted", "color": "#e2e2e2" }, "team": { "id": "tid-2", "key": "T2" }, "labels": { "nodes": [] } }
                        ]
                    }
                }
            });
            Ok(HttpResponse {
                status: 200,
                body: resp.to_string().into_bytes(),
            })
        } else {
            // First team states batch takes 2.5s -> total 20.5s elapsed -> remaining 500ms < 1500ms -> stop!
            clock_for_http.advance(2_500);
            let resp = serde_json::json!({
                "data": {
                    "teams": {
                        "pageInfo": { "hasNextPage": true, "endCursor": "c2" },
                        "nodes": [{
                            "id": "tid-1",
                            "key": "T1",
                            "states": {
                                "pageInfo": { "hasNextPage": false, "endCursor": null },
                                "nodes": [{ "id": "s1", "name": "Todo", "type": "unstarted", "color": "#e2e2e2", "position": 1.0 }]
                            }
                        }]
                    }
                }
            });
            Ok(HttpResponse {
                status: 200,
                body: resp.to_string().into_bytes(),
            })
        }
    }));
    let runner = FnRunner::new(Box::new(|_, _| {
        panic!("CLI fallback must NOT be triggered")
    }));
    let env = QueryRuntimeEnv {
        http: &http,
        runner: &runner,
        clock: clock.as_ref(),
        cache_path: tmp.join("cache-v1.json"),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("home"),
        cached_only: false,
        force_refresh: true,
    };

    let snap = execute_query(&sample_query_input(Some(key)), &env);
    assert_eq!(snap.mapping_status, MappingStatus::Mapped);
    assert_eq!(
        snap.counts.total_open, 2,
        "full issue list must be preserved"
    );
    assert_eq!(
        snap.team_states_status.get("T1"),
        Some(&TeamStatesLoadStatusV1::Loaded)
    );
    assert_eq!(
        snap.team_states_status.get("T2"),
        Some(&TeamStatesLoadStatusV1::Missing)
    );
    assert_eq!(
        http.calls.load(Ordering::SeqCst),
        3,
        "must stop before exceeding 21s budget"
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t8_graphql_55_states_pagination_error_isolation_and_mode_a_11_teams_on_demand() {
    let tmp = make_temp_dir("t8-team-states");
    let key = "lin_api_states_page_key_1234";
    let fp = auth_fingerprint("graphql_secret", key);
    let clock = StepClock::new(1_765_584_000_000);

    // Part A: GraphQL team with 55 states across 2 pages + second team failing isolated, then recovered via execute_team_states
    let states_p1: Vec<_> = (0..50)
        .map(|i| serde_json::json!({ "id": format!("st-{i}"), "name": format!("State {i}"), "type": "unstarted", "color": "#e2e2e2", "position": i as f64 }))
        .collect();
    let states_p2: Vec<_> = (50..55)
        .map(|i| serde_json::json!({ "id": format!("st-{i}"), "name": format!("State {i}"), "type": "started", "color": "#22c55e", "position": i as f64 }))
        .collect();
    let fail_once = Arc::new(AtomicUsize::new(0));
    let fail_once_c = Arc::clone(&fail_once);

    let http = FnHttp::new(Box::new(move |req, _| {
        let body = req.body.as_deref().unwrap_or("");
        if body.contains("CatalogFirst") {
            Ok(HttpResponse {
                status: 200,
                body: serde_json::json!({
                    "data": {
                        "viewer": { "id": "u1", "name": "Alice", "displayName": "alice", "organization": { "id": "org-1", "name": "acme", "urlKey": "acme" } },
                        "projects": { "pageInfo": { "hasNextPage": false, "endCursor": null }, "nodes": [{ "id": "lp-1", "name": "mochan-skills", "url": null, "progress": 0.4 }] }
                    }
                }).to_string().into_bytes(),
            })
        } else if body.contains("ProjectOpenIssues") {
            Ok(HttpResponse {
                status: 200,
                body: serde_json::json!({
                    "data": {
                        "issues": {
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "id": "i1", "identifier": "BIG-1", "title": "Big team", "priority": 2, "priorityLabel": "High", "updatedAt": "2026-12-13T00:00:00Z", "state": { "id": "st-0", "name": "State 0", "type": "unstarted", "color": "#e2e2e2" }, "team": { "id": "tid-big", "key": "BIG" }, "labels": { "nodes": [] } },
                                { "id": "i2", "identifier": "ERR-1", "title": "Err team", "priority": 2, "priorityLabel": "High", "updatedAt": "2026-12-13T00:00:00Z", "state": { "id": "st-e", "name": "Todo", "type": "unstarted", "color": "#e2e2e2" }, "team": { "id": "tid-err", "key": "ERR" }, "labels": { "nodes": [] } }
                            ]
                        }
                    }
                }).to_string().into_bytes(),
            })
        } else if body.contains("TeamsStatesByIds") {
            Ok(HttpResponse {
                status: 200,
                body: serde_json::json!({
                    "data": {
                        "teams": {
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "id": "tid-big", "key": "BIG", "states": { "pageInfo": { "hasNextPage": true, "endCursor": "st-c1" }, "nodes": states_p1 } },
                                { "id": "tid-err", "key": "ERR", "states": { "pageInfo": { "hasNextPage": true, "endCursor": "err-c1" }, "nodes": [] } }
                            ]
                        }
                    }
                }).to_string().into_bytes(),
            })
        } else if body.contains("tid-big") {
            let vars_p2 = body.contains("st-c1");
            Ok(HttpResponse {
                status: 200,
                body: serde_json::json!({
                    "data": {
                        "team": {
                            "id": "tid-big",
                            "key": "BIG",
                            "states": {
                                "pageInfo": { "hasNextPage": !vars_p2, "endCursor": if vars_p2 { serde_json::Value::Null } else { serde_json::json!("st-c1") } },
                                "nodes": if vars_p2 { &states_p2 } else { &states_p1 }
                            }
                        }
                    }
                }).to_string().into_bytes(),
            })
        } else {
            // tid-err fails first time during inline query, succeeds on on-demand retry
            if fail_once_c.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(ProbeErrorCode::GraphqlError)
            } else {
                Ok(HttpResponse {
                    status: 200,
                    body: serde_json::json!({
                        "data": {
                            "team": {
                                "id": "tid-err",
                                "key": "ERR",
                                "states": {
                                    "pageInfo": { "hasNextPage": false, "endCursor": null },
                                    "nodes": [{ "id": "st-e", "name": "Todo", "type": "unstarted", "color": "#e2e2e2", "position": 1.0 }]
                                }
                            }
                        }
                    }).to_string().into_bytes(),
                })
            }
        }
    }));
    let runner_unused = FnRunner::new(Box::new(|_, _| Err(ProbeErrorCode::SubprocessFailed)));
    let cache_path = tmp.join("cache-v1.json");
    let env = QueryRuntimeEnv {
        http: &http,
        runner: &runner_unused,
        clock: &clock,
        cache_path: cache_path.clone(),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("home"),
        cached_only: false,
        force_refresh: true,
    };

    let snap = execute_query(&sample_query_input(Some(key)), &env);
    assert_eq!(
        snap.team_states_status.get("BIG"),
        Some(&TeamStatesLoadStatusV1::Loaded)
    );
    assert_eq!(snap.team_states.get("BIG").map(Vec::len), Some(55));
    assert_eq!(
        snap.team_states_status.get("ERR"),
        Some(&TeamStatesLoadStatusV1::Failed)
    );
    assert!(!snap.team_states.contains_key("ERR"));

    // On-demand retry recovers ERR and merges into disk cache
    let retry_out = execute_team_states(
        &TeamStatesInputV1 {
            team_id: Some("tid-err".into()),
            team_key: "ERR".into(),
            expected_context: MutationContextV1 {
                data_source: DataSourceMode::GraphqlSecret,
                auth_state_token: format!("graphql_secret:{fp}"),
                organization_id: Some("org-1".into()),
                workspace_id: None,
                project_id: "lp-1".into(),
            },
            secret_api_key: Some(key.into()),
            use_linear_idx_key: false,
            orca_bin: None,
        },
        &env,
    );
    assert!(retry_out.ok);
    assert_eq!(retry_out.states.len(), 1);
    let cached = load_cache(&cache_path).unwrap();
    let entry = cached
        .snapshots
        .get(&format!("graphql_secret:{fp}:org-1:lp-1"))
        .unwrap();
    assert_eq!(
        entry.team_states_status.get("ERR"),
        Some(&TeamStatesLoadStatusV1::Loaded)
    );

    // Part B: Mode A with 11 teams -> only first 2 fetched inline, 11th marked Missing & loaded on-demand
    let issues_11: Vec<_> = (1..=11)
        .map(|i| {
            let tk = format!("T{i:02}");
            serde_json::json!({
                "id": format!("cli-i-{i}"),
                "identifier": format!("{tk}-1"),
                "title": format!("Issue {i}"),
                "state": { "id": format!("s-{i}"), "name": "Todo", "type": "unstarted", "color": "#e2e2e2" },
                "team": { "id": format!("tid-{i}"), "key": tk },
                "priority": 3,
                "priorityLabel": "Medium",
                "updatedAt": "2026-12-13T00:00:00Z"
            })
        })
        .collect();

    let runner_cli = FnRunner::new(Box::new(move |args, _| {
        let joined = args.join(" ");
        let body = if joined.contains("project list") {
            serde_json::json!({
                "ok": true,
                "result": {
                    "projects": [{ "id": "lp-1", "name": "mochan-skills", "workspaceId": "ws-org-1", "workspaceName": "acme" }],
                    "truncated": false,
                    "meta": { "hasMore": false, "partial": false, "workspaceErrors": [] }
                }
            })
        } else if joined.contains("list-issues") {
            serde_json::json!({
                "ok": true,
                "result": {
                    "issues": issues_11,
                    "truncated": false,
                    "meta": { "hasMore": false, "partial": false, "workspaceErrors": [] }
                }
            })
        } else {
            if joined.contains("team list") {
                return Err(ProbeErrorCode::SubprocessFailed);
            }
            let idx = args.iter().position(|a| *a == "--team").unwrap();
            let tk = args[idx + 1];
            serde_json::json!({
                "ok": true,
                "result": {
                    "team": { "id": format!("tid-{tk}"), "key": tk, "name": tk },
                    "states": [{ "id": format!("st-{tk}"), "name": "Todo", "type": "unstarted", "color": "#e2e2e2", "position": 1.0 }]
                }
            })
        };
        Ok(ProcessOutput {
            status_code: Some(0),
            stdout: body.to_string().into_bytes(),
            stderr: vec![],
        })
    }));

    let env_cli = QueryRuntimeEnv {
        http: &http,
        runner: &runner_cli,
        clock: &clock,
        cache_path: tmp.join("cache-cli.json"),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("home"),
        cached_only: false,
        force_refresh: false,
    };
    let snap_cli = execute_query(&sample_query_input(None), &env_cli);
    assert_eq!(snap_cli.data_source, DataSourceMode::OrcaCli);
    assert_eq!(
        snap_cli.team_states_status.get("T01"),
        Some(&TeamStatesLoadStatusV1::Loaded)
    );
    assert_eq!(
        snap_cli.team_states_status.get("T02"),
        Some(&TeamStatesLoadStatusV1::Loaded)
    );
    assert_eq!(
        snap_cli.team_states_status.get("T11"),
        Some(&TeamStatesLoadStatusV1::Missing)
    );

    let on_demand_t11 = execute_team_states(
        &TeamStatesInputV1 {
            team_id: Some("tid-11".into()),
            team_key: "T11".into(),
            expected_context: snap_cli.mutation_context.clone().unwrap(),
            secret_api_key: None,
            use_linear_idx_key: false,
            orca_bin: Some("orca".into()),
        },
        &env_cli,
    );
    assert!(on_demand_t11.ok);
    assert_eq!(on_demand_t11.team_key, "T11");
    assert_eq!(on_demand_t11.states.len(), 1);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t9_leading_dash_and_empty_ids_rejected() {
    let tmp = make_temp_dir("t9-dash");
    let clock = StepClock::new(1_765_584_000_000);
    let http = FnHttp::new(Box::new(|_, _| panic!("HTTP must not be called")));
    let runner = FnRunner::new(Box::new(|_, _| panic!("CLI must not be called")));
    let env = QueryRuntimeEnv {
        http: &http,
        runner: &runner,
        clock: &clock,
        cache_path: tmp.join("cache.json"),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("home"),
        cached_only: false,
        force_refresh: false,
    };
    let ctx = MutationContextV1 {
        data_source: DataSourceMode::OrcaCli,
        auth_state_token: "no_api_key".into(),
        organization_id: None,
        workspace_id: Some("ws-1".into()),
        project_id: "lp-1".into(),
    };
    for (iss, st) in [
        ("-flag", "st-1"),
        ("iss-1", "--to"),
        ("", "st-1"),
        ("iss-1", "   "),
    ] {
        let out = execute_update_state(
            &UpdateStateInputV1 {
                issue_id: iss.into(),
                state_id: st.into(),
                state_name: None,
                expected_context: ctx.clone(),
                secret_api_key: None,
                use_linear_idx_key: false,
                orca_bin: None,
            },
            &env,
        );
        assert!(!out.ok);
        assert_eq!(out.diagnostic_code, Some(ProbeErrorCode::InvalidInput));
    }
    let _ = fs::remove_dir_all(&tmp);
}
