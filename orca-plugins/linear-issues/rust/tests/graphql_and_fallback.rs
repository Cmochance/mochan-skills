use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use linear_issues_probe::auth::auth_fingerprint;
use linear_issues_probe::cache::{
    CachedProjectIssuesV1, PersistedCacheV1, load_cache, put_snapshot, save_cache,
};
use linear_issues_probe::cli::{QueryRuntimeEnv, execute_query};
use linear_issues_probe::graphql::fetch_project_open_issues;
use linear_issues_probe::model::{
    DataSourceMode, FallbackReason, IssueStateV1, LinearProjectSummaryV1, MappingStatus,
    OrcaFocusedContextV1, OrcaProjectEntryV1, OrcaWorkspaceEntryV1, ProbeErrorCode, QueryInputV1,
    RawLinearIssueV1,
};
use linear_issues_probe::orca_cli::fetch_cli_project_issues;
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

struct MockHttp {
    responses: Mutex<Vec<Result<HttpResponse, ProbeErrorCode>>>,
}

impl MockHttp {
    fn new(responses: Vec<Result<HttpResponse, ProbeErrorCode>>) -> Self {
        Self {
            responses: Mutex::new(responses),
        }
    }
}

impl HttpClient for MockHttp {
    fn send(&self, _req: &CurlRequest, _rem: Duration) -> Result<HttpResponse, ProbeErrorCode> {
        let mut guard = self.responses.lock().unwrap();
        if guard.is_empty() {
            Err(ProbeErrorCode::SubprocessFailed)
        } else {
            guard.remove(0)
        }
    }
}

type RecordingResponder =
    Box<dyn Fn(&[&str]) -> Result<ProcessOutput, ProbeErrorCode> + Send + Sync>;

struct RecordingRunner {
    recorded_args: Mutex<Vec<Vec<String>>>,
    responder: RecordingResponder,
}

impl SubprocessRunner for RecordingRunner {
    fn run(
        &self,
        _program: &str,
        args: &[&str],
        _env: &[(&str, &str)],
        _stdin: Option<&[u8]>,
        _timeout: Duration,
    ) -> Result<ProcessOutput, ProbeErrorCode> {
        self.recorded_args
            .lock()
            .unwrap()
            .push(args.iter().map(|s| (*s).to_string()).collect());
        (self.responder)(args)
    }
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "linear-issues-gql-{}-{}-{}",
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

fn graphql_issue_node(idx: usize, children_has_next: bool) -> serde_json::Value {
    serde_json::json!({
        "id": format!("iss-{idx}"),
        "identifier": format!("CHX-{idx}"),
        "title": format!("Issue {idx}"),
        "description": null,
        "url": format!("https://linear.app/acme/issue/CHX-{idx}/title"),
        "branchName": null,
        "priority": 3,
        "priorityLabel": "Medium",
        "estimate": null,
        "dueDate": null,
        "updatedAt": "2026-12-12T10:00:00Z",
        "state": { "id": "st1", "name": "Todo", "type": "unstarted", "color": "#e2e2e2" },
        "team": { "id": "team-chx", "key": "CHX" },
        "assignee": null,
        "labels": { "nodes": [] },
        "projectMilestone": null,
        "parent": null,
        "children": {
            "pageInfo": { "hasNextPage": children_has_next },
            "nodes": if children_has_next {
                vec![serde_json::json!({
                    "id": "sub-1",
                    "identifier": "CHX-999",
                    "title": "Subtask",
                    "url": "https://linear.app/acme/issue/CHX-999/sub",
                    "state": { "name": "Done", "type": "completed" }
                })]
            } else {
                vec![]
            }
        }
    })
}

#[test]
fn graphql_500_plus_lower_bound_and_children_50_plus() {
    let mut responses = Vec::new();
    for page in 0..5 {
        let nodes: Vec<_> = (0..100)
            .map(|i| graphql_issue_node(page * 100 + i + 1, page == 0 && i == 0))
            .collect();
        let body = serde_json::json!({
            "data": {
                "issues": {
                    "pageInfo": {
                        "hasNextPage": true,
                        "endCursor": format!("cur-{}", page + 1)
                    },
                    "nodes": nodes
                }
            }
        });
        responses.push(Ok(HttpResponse {
            status: 200,
            body: body.to_string().into_bytes(),
        }));
    }
    let http = MockHttp::new(responses);
    let res = fetch_project_open_issues(
        &http,
        "lin_api_test_key_123456",
        "lp-1",
        Duration::from_secs(5),
    )
    .expect("5 pages should succeed");
    assert_eq!(res.issues.len(), 500);
    assert!(
        res.issues_truncated,
        "5th page hasNextPage=true must set issues_truncated"
    );
    let first_children = res.issues[0].children_summary.as_ref().unwrap();
    assert!(first_children.children_truncated);
    assert_eq!(first_children.completed_fetched, 1);
}

#[test]
fn graphql_page2_http200_errors_aborts_whole_round_preserves_cache_and_falls_back_to_cli() {
    let tmp = make_temp_dir("gql-fallback");
    let cache_path = tmp.join("cache-v1.json");
    let key = "lin_api_test_key_fallback_9999";
    let fp = auth_fingerprint("graphql_secret", key);

    // Seed an existing complete cache entry that MUST NOT be overwritten on partial GraphQL failure
    let mut disk = PersistedCacheV1::default();
    put_snapshot(
        &mut disk,
        "graphql_secret",
        &fp,
        "org-1",
        "lp-1",
        CachedProjectIssuesV1 {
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
            issues: vec![RawLinearIssueV1 {
                id: "preserved-1".into(),
                identifier: "CHX-77".into(),
                title: "Preserved complete cached issue".into(),
                description: None,
                url: None,
                branch_name: None,
                priority: 1,
                priority_label: "Urgent".into(),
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

    // GraphQL sequence:
    // 1. catalog succeeds
    // 2. issues page 1 succeeds with hasNextPage=true
    // 3. issues page 2 returns HTTP 200 with top-level `errors`
    let catalog_body = serde_json::json!({
        "data": {
            "viewer": {
                "id": "u1",
                "name": "Alice",
                "displayName": "alice",
                "organization": { "id": "org-1", "name": "acme", "urlKey": "acme" }
            },
            "projects": {
                "pageInfo": { "hasNextPage": false, "endCursor": null },
                "nodes": [{
                    "id": "lp-1",
                    "name": "mochan-skills",
                    "url": "https://linear.app/acme/project/mochan-skills-1",
                    "progress": 0.5
                }]
            }
        }
    });
    let page1_body = serde_json::json!({
        "data": {
            "issues": {
                "pageInfo": { "hasNextPage": true, "endCursor": "c1" },
                "nodes": [graphql_issue_node(1, false)]
            }
        }
    });
    let page2_err_body = serde_json::json!({
        "data": { "issues": null },
        "errors": [{ "message": "Internal error on page 2" }]
    });

    let http = MockHttp::new(vec![
        Ok(HttpResponse {
            status: 200,
            body: catalog_body.to_string().into_bytes(),
        }),
        Ok(HttpResponse {
            status: 200,
            body: page1_body.to_string().into_bytes(),
        }),
        Ok(HttpResponse {
            status: 200,
            body: page2_err_body.to_string().into_bytes(),
        }),
    ]);

    let cli_runner = RecordingRunner {
        recorded_args: Mutex::new(vec![]),
        responder: Box::new(|args| {
            let joined = args.join(" ");
            let body = if joined.contains("project list") {
                serde_json::json!({
                    "ok": true,
                    "result": {
                        "projects": [{
                            "id": "lp-1",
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
                            "id": "cli-fallback-1",
                            "identifier": "CHX-200",
                            "title": "Recovered via CLI fallback",
                            "state": { "id": "s1", "name": "In Progress", "type": "started", "color": "#f2c94c" },
                            "team": { "id": "team-chx", "key": "CHX" },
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

    let input = QueryInputV1 {
        context: Some(OrcaFocusedContextV1 {
            workspace_id: Some("ws-1".into()),
            branch: "main".into(),
            display_name: "main".into(),
        }),
        projects: vec![OrcaProjectEntryV1 {
            id: "p1".into(),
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
            project_id: Some("p1".into()),
            path: "/tmp/mochan-skills".into(),
            branch: Some("main".into()),
            host_id: Some("local".into()),
            status_state: None,
        }],
        secret_api_key: Some(key.into()),
        use_linear_idx_key: false,
        ttl_secs: 90,
        ..QueryInputV1::default()
    };

    let clock = FixedClock(1_765_584_000_000);
    let env = QueryRuntimeEnv {
        http: &http,
        runner: &cli_runner,
        clock: &clock,
        cache_path: cache_path.clone(),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("empty-home"),
        cached_only: false,
        force_refresh: true,
    };

    let snap = execute_query(&input, &env);
    assert_eq!(snap.data_source, DataSourceMode::OrcaCli);
    assert_eq!(
        snap.fallback_reason,
        Some(FallbackReason::GraphqlIncompleteOrError)
    );
    assert_eq!(snap.counts.total_open, 1);

    // Existing complete cache entry MUST be preserved intact!
    let after_cache = load_cache(&cache_path).unwrap();
    let preserved = after_cache
        .snapshots
        .get(&format!("graphql_secret:{fp}:org-1:lp-1"))
        .expect("complete cache entry must remain");
    assert_eq!(preserved.issues[0].identifier, "CHX-77");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn rule_2a_cli_project_list_never_uses_cursor_and_supplements_with_query_and_catalog_truncated() {
    let tmp = make_temp_dir("rule-2a");
    let clock = FixedClock(1_765_584_000_000);
    let http = MockHttp::new(vec![]);

    // Case 1: Initial 50 projects truncated without target -> --query finds exact projectId
    let runner_found = RecordingRunner {
        recorded_args: Mutex::new(vec![]),
        responder: Box::new(|args| {
            assert!(
                !args.contains(&"--cursor"),
                "orca linear project list must NEVER pass --cursor"
            );
            let has_query = args.contains(&"--query");
            let joined = args.join(" ");
            let body = if joined.contains("project list") && !has_query {
                serde_json::json!({
                    "ok": true,
                    "result": {
                        "projects": [{
                            "id": "lp-other",
                            "name": "other-repo",
                            "workspaceId": "ws-org",
                            "workspaceName": "acme"
                        }],
                        "truncated": true,
                        "meta": { "hasMore": true, "partial": false, "workspaceErrors": [] }
                    }
                })
            } else if joined.contains("project list") && has_query {
                serde_json::json!({
                    "ok": true,
                    "result": {
                        "projects": [{
                            "id": "lp-bound-51",
                            "name": "mochan-skills",
                            "workspaceId": "ws-org",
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
                        "issues": [],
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

    let input = QueryInputV1 {
        context: Some(OrcaFocusedContextV1 {
            workspace_id: Some("ws-1".into()),
            branch: "main".into(),
            display_name: "main".into(),
        }),
        projects: vec![OrcaProjectEntryV1 {
            id: "p1".into(),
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
            project_id: Some("p1".into()),
            path: "/tmp/mochan-skills".into(),
            branch: Some("main".into()),
            host_id: Some("local".into()),
            status_state: None,
        }],
        settings_mappings_json: Some(r#"{"mochan-skills":"lp-bound-51"}"#.into()),
        use_linear_idx_key: false,
        ..QueryInputV1::default()
    };

    let env1 = QueryRuntimeEnv {
        http: &http,
        runner: &runner_found,
        clock: &clock,
        cache_path: tmp.join("c1.json"),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("empty-home"),
        cached_only: false,
        force_refresh: false,
    };
    let snap1 = execute_query(&input, &env1);
    assert_eq!(snap1.mapping_status, MappingStatus::Mapped);
    assert_eq!(
        snap1.matched_linear_project.as_ref().map(|p| p.id.as_str()),
        Some("lp-bound-51")
    );
    let recorded = runner_found.recorded_args.lock().unwrap();
    assert!(
        recorded
            .iter()
            .any(|a| a.contains(&"--limit".to_string()) && a.contains(&"50".to_string()))
    );
    assert!(recorded.iter().any(|a| a.contains(&"--query".to_string())));

    // Case 2: Both initial and --query supplement remain truncated without target -> catalog_truncated & workspaceInferenceComplete=false
    let runner_still_truncated = RecordingRunner {
        recorded_args: Mutex::new(vec![]),
        responder: Box::new(|args| {
            assert!(!args.contains(&"--cursor"));
            let body = serde_json::json!({
                "ok": true,
                "result": {
                    "projects": [{
                        "id": "lp-same-name-different-id",
                        "name": "mochan-skills",
                        "workspaceId": "ws-org",
                        "workspaceName": "acme"
                    }],
                    "truncated": true,
                    "meta": { "hasMore": true, "partial": false, "workspaceErrors": [] }
                }
            });
            Ok(ProcessOutput {
                status_code: Some(0),
                stdout: body.to_string().into_bytes(),
                stderr: vec![],
            })
        }),
    };
    let env2 = QueryRuntimeEnv {
        http: &http,
        runner: &runner_still_truncated,
        clock: &clock,
        cache_path: tmp.join("c2.json"),
        idx_config_override: None,
        probe_exe_override: None,
        home_dir: tmp.join("empty-home"),
        cached_only: false,
        force_refresh: false,
    };
    let snap2 = execute_query(&input, &env2);
    assert_eq!(snap2.mapping_status, MappingStatus::CatalogTruncated);
    assert!(!snap2.workspace_inference_complete);
    assert!(snap2.matched_linear_project.is_none());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn cli_list_issues_supports_cursor_pagination() {
    let runner = RecordingRunner {
        recorded_args: Mutex::new(vec![]),
        responder: Box::new(|args| {
            let has_cursor = args.contains(&"--cursor");
            let body = if !has_cursor {
                serde_json::json!({
                    "ok": true,
                    "result": {
                        "issues": [{
                            "id": "i1",
                            "identifier": "CHX-1",
                            "title": "Page 1 issue",
                            "state": { "id": "s1", "name": "Todo", "type": "unstarted", "color": "#e2e2e2" },
                            "team": { "id": "team-chx", "key": "CHX" },
                            "priority": 3,
                            "priorityLabel": "Medium",
                            "updatedAt": "2026-12-12T00:00:00Z"
                        }],
                        "truncated": true,
                        "meta": {
                            "hasMore": true,
                            "nextCursor": "orca.linear.v1.page2",
                            "partial": false,
                            "workspaceErrors": []
                        }
                    }
                })
            } else {
                serde_json::json!({
                    "ok": true,
                    "result": {
                        "issues": [{
                            "id": "i2",
                            "identifier": "CHX-2",
                            "title": "Page 2 issue",
                            "state": { "id": "s1", "name": "Todo", "type": "unstarted", "color": "#e2e2e2" },
                            "team": { "id": "team-chx", "key": "CHX" },
                            "priority": 2,
                            "priorityLabel": "High",
                            "updatedAt": "2026-12-12T01:00:00Z"
                        }],
                        "truncated": false,
                        "meta": {
                            "hasMore": false,
                            "nextCursor": null,
                            "partial": false,
                            "workspaceErrors": []
                        }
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

    let res = fetch_cli_project_issues(&runner, "orca", "org-1", "lp-1", Duration::from_secs(5))
        .expect("paginated list-issues must succeed");
    assert_eq!(res.issues.len(), 2);
    assert!(!res.issues_truncated);
    let calls = runner.recorded_args.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].contains(&"--cursor".to_string()));
    assert!(calls[1].contains(&"orca.linear.v1.page2".to_string()));
}

#[test]
fn binary_handles_malformed_utf8_and_long_cjk_emoji_without_panic() {
    let bin = env!("CARGO_BIN_EXE_linear-issues-probe");

    // 1. Malformed truncated UTF-8 bytes
    let mut child = Command::new(bin)
        .args(["query", "--cached-only"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn probe binary");
    {
        let mut stdin = child.stdin.take().unwrap();
        let _ = stdin.write_all(&[0x7b, 0x22, 0xf0, 0x9f, 0x98]);
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.code().is_some(),
        "binary must not abort/signal on malformed UTF-8"
    );

    // 2. Long CJK + Emoji payload
    let long_emoji = "🚀中文测试任务标题".repeat(80);
    let payload = serde_json::json!({
        "context": {
            "workspaceId": "ws-1",
            "branch": format!("feat/chx-108-{}", long_emoji),
            "displayName": long_emoji
        },
        "projects": [{
            "id": "p1",
            "name": "中文项目🔥",
            "kind": "git",
            "path": "/tmp/中文路径"
        }],
        "workspaces": [{
            "id": "ws-1",
            "kind": "worktree",
            "name": "中文工作区🔥",
            "projectId": "p1",
            "path": "/tmp/中文工作区",
            "branch": "feat/chx-108-中文"
        }],
        "useLinearIdxKey": false
    });
    let mut child2 = Command::new(bin)
        .args(["query", "--cached-only"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn probe binary");
    {
        let mut stdin = child2.stdin.take().unwrap();
        stdin.write_all(payload.to_string().as_bytes()).unwrap();
    }
    let out2 = child2.wait_with_output().unwrap();
    assert_eq!(
        out2.status.code(),
        Some(0),
        "binary must exit cleanly with valid JSON"
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(parsed["schemaVersion"], 1);
}

#[test]
fn binary_accepts_stdin_up_to_8mib_and_rejects_8mib_plus_one() {
    assert_eq!(linear_issues_probe::cli::MAX_STDIN_BYTES, 8 * 1024 * 1024);

    let bin = env!("CARGO_BIN_EXE_linear-issues-probe");
    let base = r#"{"context":null,"useLinearIdxKey":false}"#;

    let run_with_size = |target_bytes: usize| -> (Option<i32>, serde_json::Value) {
        let mut buf = Vec::with_capacity(target_bytes);
        buf.extend_from_slice(base.as_bytes());
        buf.resize(target_bytes, b' ');
        let mut child = Command::new(bin)
            .args(["query", "--cached-only"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn probe binary");
        {
            let mut stdin = child.stdin.take().unwrap();
            let _ = stdin.write_all(&buf);
        }
        let out = child.wait_with_output().unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        (out.status.code(), parsed)
    };

    // 2 MiB accepted
    let (code_2m, json_2m) = run_with_size(2 * 1024 * 1024);
    assert_eq!(code_2m, Some(0));
    assert_eq!(json_2m["mappingStatus"], "no_orca_workspace");

    // 8 MiB exact boundary accepted
    let (code_8m, json_8m) = run_with_size(8 * 1024 * 1024);
    assert_eq!(code_8m, Some(0));
    assert_eq!(json_8m["mappingStatus"], "no_orca_workspace");

    // 8 MiB + 1 byte rejected with invalid_input
    let (_code_over, json_over) = run_with_size(8 * 1024 * 1024 + 1);
    assert_eq!(json_over["diagnosticCode"], "invalid_input");
}

#[test]
fn graphql_open_issues_excludes_duplicate_and_parses_team_id() {
    struct InspectHttp {
        captured_query: Mutex<String>,
    }
    impl HttpClient for InspectHttp {
        fn send(&self, req: &CurlRequest, _rem: Duration) -> Result<HttpResponse, ProbeErrorCode> {
            *self.captured_query.lock().unwrap() = req.body.clone().unwrap_or_default();
            let body = serde_json::json!({
                "data": {
                    "issues": {
                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                        "nodes": [graphql_issue_node(1, false)]
                    }
                }
            });
            Ok(HttpResponse {
                status: 200,
                body: body.to_string().into_bytes(),
            })
        }
    }
    let http = InspectHttp {
        captured_query: Mutex::new(String::new()),
    };
    let res = fetch_project_open_issues(
        &http,
        "lin_api_test_key_123456",
        "lp-1",
        Duration::from_secs(5),
    )
    .expect("query succeeds");
    let q = http.captured_query.lock().unwrap();
    assert!(
        q.contains("duplicate"),
        "GraphQL query must exclude duplicate state type"
    );
    assert!(
        q.contains("team { id key }"),
        "GraphQL query must request team id and key"
    );
    assert_eq!(res.issues[0].team_id.as_deref(), Some("team-chx"));
}
