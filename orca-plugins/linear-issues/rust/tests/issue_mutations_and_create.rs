use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Stdio};
fn run(name: &str, input: Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_linear-issues-probe"))
        .arg(name)
        .env("HOME", "/nonexistent/chx114-test")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(!result.stdout.is_empty(), "missing JSON response: {name}");
    serde_json::from_slice(&result.stdout).unwrap()
}
fn ctx() -> Value {
    json!({"authStateToken":"different","dataSource":"orca_cli","workspaceId":"ws","projectId":"p"})
}
#[test]
fn explicit_null_is_not_a_missing_key() {
    for (field, key) in [
        ("assignee", "assigneeId"),
        ("milestone", "milestoneId"),
        ("priority", "priority"),
    ] {
        let mut req =
            json!({"issueId":"id","useLinearIdxKey":false,"expectedContext":ctx(),"field":field});
        assert_eq!(
            run("update-issue", req.clone())["diagnosticCode"],
            "invalid_input"
        );
        req[key] = Value::Null;
        assert_eq!(
            run("update-issue", req.clone())["diagnosticCode"],
            if field == "priority" {
                "invalid_input"
            } else {
                "identity_mismatch"
            }
        );
        req[key] = json!("-x");
        assert_eq!(run("update-issue", req)["diagnosticCode"], "invalid_input");
    }
}
#[test]
fn create_attach_and_metadata_refuse_rotated_credentials() {
    let req = json!({"useLinearIdxKey":false,"expectedCreateContext":ctx(),"issueId":"i","teamId":"t","teamKey":"DEV","title":"Test","links":["https://example.org"]});
    for name in ["create-issue", "attach-issue", "team-metadata"] {
        assert_eq!(
            run(name, req.clone())["diagnosticCode"],
            "identity_mismatch"
        );
    }
}
#[test]
fn status_does_not_recheck_on_input_failure() {
    let req = json!({"useLinearIdxKey":false,"expectedContext":ctx(),"issueId":"i","stateId":"s"});
    let out = run("update-state", req);
    assert_eq!(out["rechecked"], false);
}

use linear_issues_probe::{
    auth::sha256_hex,
    cli::{QueryRuntimeEnv, execute_query},
    issue_create::{execute_attach_issue, execute_create_issue},
    issue_update::execute_update_issue,
    model::{ProbeErrorCode as ErrCode, QueryInputV1},
    subprocess::{Clock, CurlRequest, HttpClient, HttpResponse, ProcessOutput, SubprocessRunner},
    upload::*,
};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};
#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<String>>,
    now: AtomicI64,
}
fn sample() -> Value {
    json!({"id":"new","identifier":"DEV-4","title":"New","priority":2,"team":{"id":"t","key":"DEV"},"state":{"id":"s","type":"started","name":"Doing"},"labels":{"nodes":(0..20).map(|i|json!({"id":format!("l{i}"),"name":"label","color":"#abcdef"})).collect::<Vec<_>>()}})
}
fn project() -> Value {
    json!({"id":"p","name":"Project","workspaceId":"ws","teams":{"nodes":[{"id":"t"}]}})
}
fn rows(field: &str) -> Value {
    match field {
        "members" => json!([{"id":"user","name":"User"}]),
        "labels" => sample()["labels"]["nodes"].clone(),
        "states" => json!([sample()["state"]]),
        "projectMilestones" => json!([{"id":"m","name":"Empty","sortOrder":1}]),
        _ => json!([]),
    }
}
impl Clock for Fake {
    fn now_instant(&self) -> Instant {
        Instant::now()
    }
    fn now_epoch_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
    fn sleep(&self, _: Duration) {}
}
impl HttpClient for Fake {
    fn send(&self, r: &CurlRequest, _: Duration) -> Result<HttpResponse, ErrCode> {
        let req: Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
        let q = req["query"].as_str().unwrap();
        self.calls.lock().unwrap().push(q.to_owned());
        let team = json!({"id":"t","key":"DEV","name":"Development"});
        let mut data = json!({"viewer":{"id":"u","organization":{"id":"org"}},"team":team,"project":project()});
        if q.contains("CatalogFirst") {
            data["teams"] = json!({"nodes":[team]});
            data["projects"] = json!({"nodes":[project()]})
        } else if q.contains("ProjectOpenIssues") {
            data["issues"] = json!({"nodes":[]})
        } else if q.contains("IssueDetail") {
            data["issue"] = sample()
        } else if q.contains("CreateIssue") {
            data["issueCreate"] = json!({"success":true,"issue":sample()})
        } else if q.contains("Options") {
            for field in ["members", "labels", "states", "projectMilestones"] {
                if q.contains(field) {
                    let parent = if field == "projectMilestones" {
                        "project"
                    } else {
                        "team"
                    };
                    data[parent][field] = json!({"nodes":rows(field),"pageInfo":{"hasNextPage":self.now_epoch_ms()==777,"endCursor":null}});
                }
            }
        } else if q.contains("ChangeField") {
            return Err(ErrCode::DeadlineExceeded);
        }
        Ok(HttpResponse {
            status: 200,
            body: json!({"data":data}).to_string().into_bytes(),
        })
    }
}
impl SubprocessRunner for Fake {
    fn run(
        &self,
        _: &str,
        a: &[&str],
        _: &[(&str, &str)],
        _: Option<&[u8]>,
        _: Duration,
    ) -> Result<ProcessOutput, ErrCode> {
        self.calls.lock().unwrap().push(a.join(" "));
        if a[0] == "-q" {
            assert!(!a.contains(&"--location"));
            return Ok(ProcessOutput {
                status_code: Some(0),
                stdout: b"302".to_vec(),
                stderr: vec![],
            });
        }
        let t = json!({"id":"t","key":"DEV","name":"Development","workspaceId":"ws"});
        let mut p = project();
        p["teams"] = json!([t]);
        let mut v = json!({"meta":{"workspaceId":"ws"},"team":t});
        match a[1] {
            "team" if a[2] == "list" => v["teams"] = json!([t]),
            "team" => v[a[2]] = rows(a[2]),
            "project" => v["projects"] = json!([p]),
            "list-issues" => v["issues"] = json!([]),
            "save-issue" | "issue" => {
                v["issue"] = sample();
                v["issue"]["labels"] = rows("labels")
            }
            "attach" => {}
            _ => return Err(ErrCode::SubprocessFailed),
        }
        Ok(ProcessOutput {
            status_code: Some(0),
            stdout: json!({"ok":true,"result":v}).to_string().into_bytes(),
            stderr: vec![],
        })
    }
}
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "linear-meta-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&p).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl Fake {
    fn env(&self, t: &Temp) -> QueryRuntimeEnv<'_> {
        QueryRuntimeEnv {
            http: self,
            runner: self,
            clock: self,
            cache_path: t.0.join("cache.json"),
            idx_config_override: None,
            probe_exe_override: None,
            home_dir: t.0.clone(),
            cached_only: false,
            force_refresh: false,
        }
    }
    fn count(&self, name: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.contains(name))
            .count()
    }
}
fn query(graph: bool) -> QueryInputV1 {
    serde_json::from_value(json!({"context":{"workspaceId":"a","branch":"main"},"projects":[{"id":"op","name":"Project","kind":"git"}],"workspaces":[{"id":"a","kind":"worktree","name":"main","projectId":"op","project":"Project","branch":"main"}],"secretApiKey":graph.then_some("synthetic_test_secret"),"useLinearIdxKey":false})).unwrap()
}
#[test]
fn dual_clocks_keep_empty_milestones_and_reject_broken_cursor() {
    let t = Temp::new();
    let f = Fake::default();
    let e = f.env(&t);
    let input = query(true);
    for (ts, lists, meta) in [
        (1_000, 1, 1),
        (85_000, 1, 1),
        (91_001, 2, 1),
        (601_001, 3, 2),
    ] {
        f.now.store(ts, Ordering::SeqCst);
        let snap = execute_query(&input, &e);
        assert!(snap.metadata.metadata_complete, "{:?}", snap.mapping_status);
        assert_eq!(snap.milestones[0].name, "Empty");
        assert_eq!(f.count("ProjectOpenIssues"), lists);
        assert_eq!(f.count("projectMilestones"), meta);
    }
    f.now.store(777, Ordering::SeqCst);
    let partial = execute_query(
        &input,
        &QueryRuntimeEnv {
            force_refresh: true,
            ..e.clone()
        },
    );
    assert!(!partial.metadata.metadata_complete);
    assert_eq!(partial.metadata.metadata_fetched_at_ms, 0);
    let mut changed = input.clone();
    changed.secret_api_key = Some("synthetic_other_key".into());
    assert!(
        execute_query(
            &changed,
            &QueryRuntimeEnv {
                cached_only: true,
                ..e
            }
        )
        .matched_linear_project
        .is_none()
    );
}
#[test]
fn verify_both_sources_before_creation_and_never_retry() {
    for graph in [true, false] {
        let t = Temp::new();
        let f = Fake::default();
        let e = f.env(&t);
        f.now.store(1000, Ordering::SeqCst);
        let input = query(graph);
        let snap = execute_query(&input, &e);
        let ctx = snap.create_context.unwrap();
        let mut request = json!({"expectedCreateContext":ctx,"secretApiKey":input.secret_api_key,"useLinearIdxKey":false,"teamId":"t","title":"New","assigneeId":"user","projectId":"p","stateId":"s","parentId":"new","labelIds":["l1"]});
        for k in [
            "teamId",
            "projectId",
            "stateId",
            "assigneeId",
            "parentId",
            "labelIds",
            "milestoneId",
        ] {
            let mut invalid = request.clone();
            invalid[k] = if k == "labelIds" {
                json!(["bad"])
            } else {
                json!("bad")
            };
            assert_eq!(
                execute_create_issue(serde_json::from_value(invalid).unwrap(), &e),
                Err(ErrCode::InvalidInput),
                "{k}"
            );
        }
        let writes = if graph {
            "mutation CreateIssue"
        } else {
            "save-issue"
        };
        assert_eq!(f.count(writes), 0);
        if graph {
            request["milestoneId"] = json!("m")
        }
        request["labelIds"] = json!((0..20).map(|i| format!("l{i}")).collect::<Vec<_>>());
        let count = f.count("linear issue ");
        let result =
            execute_create_issue(serde_json::from_value(request.clone()).unwrap(), &e).unwrap();
        assert_eq!(f.count("linear issue "), count + usize::from(!graph));
        assert_eq!(result["issue"]["labels"].as_array().unwrap().len(), 20);
        assert_eq!(f.count(writes), 1);
        assert_eq!(result["insertedIntoCurrentView"], true);
        request["projectId"] = Value::Null;
        request["milestoneId"] = Value::Null;
        request["expectedCreateContext"]["projectId"] = Value::Null;
        assert_eq!(
            execute_create_issue(serde_json::from_value(request.clone()).unwrap(), &e).unwrap()["insertedIntoCurrentView"],
            false
        );
        request["issueId"] = json!("new");
        request["links"] = json!(["https://example.org"]);
        if !graph {
            assert!(
                execute_attach_issue(serde_json::from_value(request.clone()).unwrap(), &e).is_ok()
            );
            assert!(!e.cache_path.exists())
        }
        request["secretApiKey"] = json!("synthetic_changed_key");
        assert_eq!(
            execute_attach_issue(serde_json::from_value(request).unwrap(), &e),
            Err(ErrCode::IdentityMismatch)
        );
    }
}
#[test]
fn priority_timeout_rechecks_once_and_cli_milestone_is_invalid() {
    let t = Temp::new();
    let f = Fake::default();
    let e = f.env(&t);
    for graph in [true, false] {
        let input = query(graph);
        let snap = execute_query(&input, &e);
        let mut req = json!({"expectedContext":snap.mutation_context,"secretApiKey":input.secret_api_key,"useLinearIdxKey":false,"issueId":"new","field":"priority","priority":1});
        if graph {
            let res = execute_update_issue(serde_json::from_value(req).unwrap(), &e).unwrap();
            assert_eq!(res["rechecked"], true);
            assert_eq!(res["unconfirmed"], true);
            assert_eq!(res["recheckedIssue"]["priority"], 2);
            assert_eq!(f.count("IssueDetail"), 1);
        } else {
            req["field"] = json!("milestone");
            req["milestoneId"] = Value::Null;
            assert_eq!(
                execute_update_issue(serde_json::from_value(req).unwrap(), &e),
                Err(ErrCode::InvalidInput)
            )
        }
    }
}
#[test]
fn upload_domain_headers_and_redirect_are_fail_closed() {
    let good = "https://uploads.linear.app/path";
    for host in [
        "http://uploads.linear.app/a",
        "https://uploads.linear.app.invalid/a",
        "https://user@uploads.linear.app/a",
        "https://127.0.0.1/a",
        "https://evil.invalid/a",
        "https://storage.googleapis.com:80/a",
    ] {
        assert!(config(host, &json!([])).is_err())
    }
    for key in [
        "Authorization",
        "Cookie",
        "Host",
        "Proxy-Authorization",
        "Content-Type\nX",
    ] {
        assert!(config(good, &json!([{"key":key,"value":"x"}])).is_err())
    }
    assert!(config(good, &json!([{"key":"X-Goog-test","value":"x\nval"}])).is_err());
    let t = Temp::new();
    let path = t.0.join("a.bin");
    let file = FileRef {
        staged_path: path.clone(),
        name: "one".into(),
        expected_size_bytes: 3,
        expected_sha256: sha256_hex(b"abc"),
    };
    let f = Fake::default();
    assert_eq!(
        put(
            &f,
            &Upload {
                file: &file,
                url: good,
                headers: &json!([]),
                bytes: b"abc"
            }
        ),
        Err(ErrCode::RedirectRefused)
    );
    fs::write(&path, b"abc").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let alias = t.0.join("alias");
        symlink(&path, &alias).unwrap();
        assert!(
            verified_bytes(&FileRef {
                staged_path: alias,
                name: "x".into(),
                expected_size_bytes: 3,
                expected_sha256: sha256_hex(b"abc")
            })
            .is_err()
        );
    }
    assert_eq!(verified_bytes(&file).unwrap(), b"abc");
    for data in ["abcd", "abd"] {
        fs::write(&path, data).unwrap();
        assert!(verified_bytes(&file).is_err())
    }
}

#[test]
fn cli_metadata_clock_reuses_options_without_relisting_teams_or_projects() {
    let f = Fake::default();
    let temp = Temp::new();
    let env = f.env(&temp);
    f.now.store(10000, Ordering::SeqCst);
    let mut req = query(false);
    let snap = execute_query(&req, &env);
    assert!(snap.metadata.metadata_complete);
    let mut old = serde_json::to_value(snap.cli_memory_payload.unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("issues");
    req.in_memory_cached_metadata = Some(serde_json::from_value(old).unwrap());
    f.now.store(110000, Ordering::SeqCst);
    let updated = execute_query(&req, &env);
    assert_eq!(updated.metadata.metadata_fetched_at_ms, 10000);
    assert_eq!(f.count("project list"), 1);
    assert_eq!(f.count("team list"), 1);
    assert_eq!(f.count("list-issues"), 2);
    f.now.store(630000, Ordering::SeqCst);
    execute_query(&req, &env);
    assert_eq!(f.count("team list"), 2);
    assert!(!env.cache_path.exists());
}
#[test]
fn cached_only_partition_and_cross_project_invalidation() {
    use linear_issues_probe::cache::{self};
    let f = Fake::default();
    let temp = Temp::new();
    let env = f.env(&temp);
    f.now.store(1000, Ordering::SeqCst);
    let req = query(true);
    let first = execute_query(&req, &env);
    let n = f.calls.lock().unwrap().len();
    let cached = execute_query(
        &req,
        &QueryRuntimeEnv {
            cached_only: true,
            ..env.clone()
        },
    );
    assert_eq!(n, f.calls.lock().unwrap().len());
    assert_eq!(cached.metadata, first.metadata);
    assert!(!cached.stale);
    let fp = linear_issues_probe::auth::auth_fingerprint(
        "graphql_secret",
        req.secret_api_key.as_ref().unwrap(),
    );
    let mut ctx = first.create_context.unwrap();
    ctx.project_id = Some("different".into());
    let body = json!({"expectedCreateContext":ctx,"useLinearIdxKey":false,"secretApiKey":req.secret_api_key,"teamId":"t","projectId":"p","title":"New"});
    let result = execute_create_issue(serde_json::from_value(body).unwrap(), &env).unwrap();
    assert_eq!(result["insertedIntoCurrentView"], false);
    let disk = cache::load_cache(&env.cache_path).unwrap();
    let saved = cache::get_snapshot(&disk, "graphql_secret", &fp, "org", "p").unwrap();
    assert_eq!(saved.fetched_at_ms, 0);
    assert!(!saved.metadata.metadata_complete);
    assert!(
        execute_query(
            &req,
            &QueryRuntimeEnv {
                cached_only: true,
                ..env.clone()
            }
        )
        .stale
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(env.cache_path).unwrap().mode() & 0o777, 0o600);
    }
}
