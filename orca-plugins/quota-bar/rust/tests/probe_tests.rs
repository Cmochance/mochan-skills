use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use rusqlite::Connection;
use serde_json::json;

use quota_bar_probe::antigravity::{load_local_quota_snapshot, probe_antigravity};
use quota_bar_probe::cache::{
    PersistedAgCacheV1, PersistedCacheV1, PersistedCodexCacheV1, PersistedKiroCacheV1,
    PersistedWindowV1, load_cache, save_cache, save_cache_with_hook,
};
use quota_bar_probe::collect_all;
use quota_bar_probe::format::{format_antigravity_item, format_codex_item, format_kiro_item};
use quota_bar_probe::http_curl::{
    Clock, CurlHttpClient, CurlRequest, HttpClient, HttpResponse, OsSubprocessRunner,
    ProcessOutput, SubprocessRunner, encode_curl_config, is_valid_aws_region_ascii,
    validate_allowed_https_url,
};
use quota_bar_probe::kiro::{
    open_kiro_readonly_db, parse_kiro_usage_limits, probe_kiro, resolve_kiro_endpoint,
};
use quota_bar_probe::model::{
    CodexPlanTierCode, CollectConfig, DisplayMode, ICON_AGY, ICON_CODEX, ICON_KIRO,
    KiroAccountingMode, ProbeErrorCode, ProbePaths, StatusTone, parse_iso8601_epoch_ms,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "quota-bar-test-{prefix}-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test temp dir");
    dir
}

fn empty_paths(root: &Path) -> ProbePaths {
    ProbePaths {
        telemetry_snapshot_file: root.join("runtime/telemetry-snapshot-v1.json"),
        telemetry_cursors_file: root.join("runtime/telemetry-cursors-v1.json"),
        telemetry_archive_file: root.join("runtime/telemetry-archive-v1.json"),
        orca_profile_db: root.join("orca/profile-state.db"),
        orca_session_db: root.join("orca/agent-session-domain.db"),
        orca_orchestration_db: root.join("orca/orchestration.db"),
        orca_agy_sessions_dir: root.join("orca/agy-sessions"),
        agy_cli_dir: root.join("agy"),
        kiro_sessions_dir: root.join("kiro/sessions"),
        runtime_dir: root.join("runtime"),
        orca_bin: None,
        cache_file: root.join("cache").join("cache-v1.json"),
        agy_quota_snapshot: root.join("agy").join("cache").join("quota_snapshot.json"),
        orca_usage_readings: root.join("orca").join("orca-usage-readings.json"),
        codex_session_dirs: vec![root.join("codex").join("sessions")],
        codex_auth_files: vec![root.join("codex").join("auth.json")],
        kiro_db_path: root.join("kiro").join("data.sqlite3"),
        opencode_db_path: root.join("opencode").join("opencode.db"),
        opencode_config_path: root.join("opencode").join("opencode.json"),
        e2b_config_path: root.join("e2b").join("config.json"),
    }
}

struct FakeClock {
    base_instant: Instant,
    epoch_ms: i64,
    offset_ms: AtomicU64,
}

impl FakeClock {
    fn new(epoch_ms: i64) -> Self {
        Self {
            base_instant: Instant::now(),
            epoch_ms,
            offset_ms: AtomicU64::new(0),
        }
    }

    fn advance(&self, d: Duration) {
        self.offset_ms
            .fetch_add(d.as_millis() as u64, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now_instant(&self) -> Instant {
        self.base_instant + Duration::from_millis(self.offset_ms.load(Ordering::SeqCst))
    }

    fn now_epoch_ms(&self) -> i64 {
        self.epoch_ms + self.offset_ms.load(Ordering::SeqCst) as i64
    }

    fn sleep(&self, d: Duration) {
        self.advance(d);
    }
}

#[derive(Debug, Clone)]
struct RecordedCall {
    program: String,
    args: Vec<String>,
    stdin: Option<Vec<u8>>,
}

type RunnerHandler = Box<
    dyn Fn(
            &str,
            &[&str],
            &[(&str, &str)],
            Option<&[u8]>,
            Duration,
        ) -> Result<ProcessOutput, ProbeErrorCode>
        + Send
        + Sync,
>;

struct MockRunner {
    calls: Mutex<Vec<RecordedCall>>,
    handler: RunnerHandler,
}

impl MockRunner {
    fn new<F>(f: F) -> Self
    where
        F: Fn(
                &str,
                &[&str],
                &[(&str, &str)],
                Option<&[u8]>,
                Duration,
            ) -> Result<ProcessOutput, ProbeErrorCode>
            + Send
            + Sync
            + 'static,
    {
        Self {
            calls: Mutex::new(Vec::new()),
            handler: Box::new(f),
        }
    }

    fn recorded(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl SubprocessRunner for MockRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        env_overrides: &[(&str, &str)],
        stdin_bytes: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<ProcessOutput, ProbeErrorCode> {
        self.calls.lock().unwrap().push(RecordedCall {
            program: program.to_string(),
            args: args.iter().map(|s| s.to_string()).collect(),
            stdin: stdin_bytes.map(|b| b.to_vec()),
        });
        (self.handler)(program, args, env_overrides, stdin_bytes, timeout)
    }
}

type HttpHandler =
    Box<dyn Fn(&CurlRequest, Duration) -> Result<HttpResponse, ProbeErrorCode> + Send + Sync>;

struct MockHttp {
    calls: AtomicUsize,
    handler: HttpHandler,
}

impl MockHttp {
    fn new<F>(f: F) -> Self
    where
        F: Fn(&CurlRequest, Duration) -> Result<HttpResponse, ProbeErrorCode>
            + Send
            + Sync
            + 'static,
    {
        Self {
            calls: AtomicUsize::new(0),
            handler: Box::new(f),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl HttpClient for MockHttp {
    fn send(
        &self,
        req: &CurlRequest,
        deadline_remaining: Duration,
    ) -> Result<HttpResponse, ProbeErrorCode> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        (self.handler)(req, deadline_remaining)
    }
}

fn seed_kiro_sqlite(db_path: &Path, journal_mode: &str, token: &str, arn: Option<&str>) {
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = Connection::open(db_path).expect("open temp kiro db");
    let actual_mode: String = conn
        .query_row(&format!("PRAGMA journal_mode = {journal_mode};"), [], |r| {
            r.get(0)
        })
        .expect("set journal mode");
    assert_eq!(
        actual_mode.to_ascii_lowercase(),
        journal_mode.to_ascii_lowercase()
    );
    conn.execute_batch(
        "CREATE TABLE auth_kv (key TEXT PRIMARY KEY, value TEXT);
         CREATE TABLE state (key TEXT PRIMARY KEY, value TEXT);",
    )
    .unwrap();
    let token_json = json!({
        "access_token": token,
        "expires_at": "2099-01-01T00:00:00Z"
    })
    .to_string();
    conn.execute(
        "INSERT INTO auth_kv (key, value) VALUES ('kirocli:odic:token', ?1)",
        [token_json],
    )
    .unwrap();
    if let Some(arn_str) = arn {
        let profile_json = json!({ "arn": arn_str }).to_string();
        conn.execute(
            "INSERT INTO state (key, value) VALUES ('api.codewhisperer.profile', ?1)",
            [profile_json],
        )
        .unwrap();
    }
}

#[test]
fn test_parallel_deadline_slow_source_isolated_and_kiro_skips_retry_when_tight() {
    let dir = make_temp_dir("parallel-deadline");
    let paths = empty_paths(&dir);

    // 1. Real OsSubprocessRunner timeout kills + reaps hanging child promptly.
    let os_runner = OsSubprocessRunner;
    let t0 = Instant::now();
    let timeout_res = os_runner.run(
        "/bin/sh",
        &["-c", "sleep 5"],
        &[],
        None,
        Duration::from_millis(350),
    );
    assert_eq!(timeout_res.unwrap_err(), ProbeErrorCode::DeadlineExceeded);
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "timed-out child must be killed promptly, took {:?}",
        t0.elapsed()
    );

    // 2. Concurrent >1 MiB stdout+stderr draining does not deadlock and caps each pipe at 512 KiB.
    let big_res = os_runner
        .run(
            "python3",
            &[
                "-c",
                "import sys; b = b'A' * (1024 * 1024 + 4096); sys.stdout.buffer.write(b); sys.stderr.buffer.write(b)",
            ],
            &[],
            None,
            Duration::from_secs(5),
        )
        .expect("large output subprocess must complete without pipe deadlock");
    assert_eq!(big_res.status_code, Some(0));
    assert_eq!(big_res.stdout.len(), 512 * 1024);
    assert_eq!(big_res.stderr.len(), 512 * 1024);

    // 3. Parallel collect_all isolates a hanging/failing Antigravity source while Codex + Kiro succeed.
    fs::create_dir_all(paths.codex_auth_files[0].parent().unwrap()).unwrap();
    fs::write(
        &paths.codex_auth_files[0],
        json!({ "tokens": { "access_token": "tok-codex", "account_id": "acct-1" } }).to_string(),
    )
    .unwrap();
    seed_kiro_sqlite(&paths.kiro_db_path, "WAL", "tok-kiro", None);

    let clock = FakeClock::new(1_765_500_000_000);
    let runner = MockRunner::new(|program, _args, _env, _stdin, _timeout| {
        if program == "agy" {
            return Err(ProbeErrorCode::DeadlineExceeded);
        }
        Err(ProbeErrorCode::SubprocessFailed)
    });
    let http = MockHttp::new(|req, _rem| {
        if req.url.contains("chatgpt.com") {
            Ok(HttpResponse {
                status: 200,
                body: json!({
                    "plan_type": "plus",
                    "rate_limit": {
                        "primary_window": { "used_percent": 16.0, "reset_at": 1765518000 },
                        "secondary_window": { "used_percent": 6.0, "reset_at": 1766100000 }
                    }
                })
                .to_string()
                .into_bytes(),
            })
        } else {
            Ok(HttpResponse {
                status: 200,
                body: json!({
                    "usageBreakdownList": [{
                        "resourceType": "CREDIT",
                        "currentUsageWithPrecision": 20.0,
                        "usageLimitWithPrecision": 100.0
                    }]
                })
                .to_string()
                .into_bytes(),
            })
        }
    });

    let cfg = CollectConfig {
        force_refresh: true,
        ..CollectConfig::default()
    };
    let out = collect_all(&cfg, &paths, &clock, &runner, &http);
    assert!(
        out.items.codex.text.contains("84/94"),
        "codex text={}",
        out.items.codex.text
    );
    assert!(
        out.items.kiro.text.contains("80% 80/100"),
        "kiro text={}",
        out.items.kiro.text
    );
    assert!(
        out.items.antigravity.text.contains("--/--"),
        "agy text={}",
        out.items.antigravity.text
    );

    // 4. When global remaining budget < 10s, Kiro 401 skips kiro-cli refresh and degrades to cache.
    let cached_kiro = PersistedKiroCacheV1 {
        updated_at_ms: 1_765_499_000_000,
        resets_at_ms: None,
        mode: KiroAccountingMode::PlanPrimary,
        plan_used: 30.0,
        plan_limit: 100.0,
        bonus_used: 0.0,
        bonus_limit: 0.0,
        trial_used: 0.0,
        trial_limit: 0.0,
        addon_used: 0.0,
        addon_limit: 0.0,
        combined_total_known: true,
    };
    let tight_clock = FakeClock::new(1_765_500_000_000);
    let tight_deadline = tight_clock.now_instant() + Duration::from_secs(6);
    let cli_runner = MockRunner::new(|_p, _a, _e, _s, _t| {
        Ok(ProcessOutput {
            status_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    });
    let unauth_http = MockHttp::new(|_req, _rem| Err(ProbeErrorCode::HttpUnauthorized));
    let kiro_snap = probe_kiro(
        &paths,
        Some(&cached_kiro),
        true,
        tight_deadline,
        &tight_clock,
        &cli_runner,
        &unauth_http,
    )
    .expect("should degrade to cached kiro snapshot");
    assert!(kiro_snap.stale);
    assert_eq!(kiro_snap.plan_used, 30.0);
    assert_eq!(
        cli_runner.recorded().len(),
        0,
        "kiro-cli refresh must be skipped when global budget < 10s"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_curl_hardening_minus_q_no_redirect_control_chars_and_zero_leak_logs() {
    // 1. argv[0] == "-q", no --location/-L, secrets only via stdin --config -
    let recorder = MockRunner::new(|_prog, _args, _env, _stdin, _timeout| {
        Ok(ProcessOutput {
            status_code: Some(0),
            stdout: b"{\"ok\":true}\n__HTTP_STATUS__:200".to_vec(),
            stderr: b"CANARY_SECRET_XYZ curl debug stderr".to_vec(),
        })
    });
    let client = CurlHttpClient::new(&recorder);
    let req = CurlRequest {
        method: "GET".to_string(),
        url: "https://chatgpt.com/backend-api/wham/usage".to_string(),
        headers: vec![
            (
                "Authorization".to_string(),
                "Bearer CANARY_SECRET_XYZ".to_string(),
            ),
            ("Accept".to_string(), "application/json".to_string()),
        ],
        body: None,
        max_time: Duration::from_secs(8),
    };
    let resp = client.send(&req, Duration::from_secs(15)).expect("200 ok");
    assert_eq!(resp.status, 200);
    let calls = recorder.recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].program, "curl");
    assert_eq!(calls[0].args.first().map(String::as_str), Some("-q"));
    assert!(!calls[0].args.iter().any(|a| a == "--location" || a == "-L"));
    assert!(
        !calls[0]
            .args
            .iter()
            .any(|a| a.contains("CANARY_SECRET_XYZ")),
        "secret must never appear in curl argv"
    );
    let stdin_cfg = String::from_utf8(calls[0].stdin.clone().unwrap()).unwrap();
    assert!(stdin_cfg.contains("Authorization: Bearer CANARY_SECRET_XYZ"));

    // 2. HTTP 302 -> RedirectRefused without a second request
    let redirect_runner = MockRunner::new(|_p, _a, _e, _s, _t| {
        Ok(ProcessOutput {
            status_code: Some(0),
            stdout: b"redirecting CANARY_SECRET_XYZ\n__HTTP_STATUS__:302".to_vec(),
            stderr: b"CANARY_SECRET_XYZ".to_vec(),
        })
    });
    let redirect_client = CurlHttpClient::new(&redirect_runner);
    let redirect_err = redirect_client
        .send(&req, Duration::from_secs(10))
        .unwrap_err();
    assert_eq!(redirect_err, ProbeErrorCode::RedirectRefused);
    assert_eq!(redirect_runner.recorded().len(), 1);

    // 3. Control chars & non-whitelisted host rejected with 0 calls; quotes & backslashes escaped
    let zero_runner = MockRunner::new(|_p, _a, _e, _s, _t| panic!("runner must not be called"));
    let zero_client = CurlHttpClient::new(&zero_runner);

    for bad_header in ["Bearer abc\r\nX-Evil: 1", "Bearer abc\n", "Bearer abc\0def"] {
        let bad_req = CurlRequest {
            method: "GET".to_string(),
            url: "https://chatgpt.com/backend-api/wham/usage".to_string(),
            headers: vec![("Authorization".to_string(), bad_header.to_string())],
            body: None,
            max_time: Duration::from_secs(5),
        };
        assert_eq!(
            zero_client
                .send(&bad_req, Duration::from_secs(10))
                .unwrap_err(),
            ProbeErrorCode::UnsafeHeaderOrPayload
        );
    }

    assert!(validate_allowed_https_url("https://evil.example.com/wham/usage").is_err());
    assert!(
        validate_allowed_https_url("https://chatgpt.com@evil.com/backend-api/wham/usage").is_err()
    );
    assert!(validate_allowed_https_url("https://codewhisperer.us-east-1.amazonaws.com/").is_ok());
    assert!(validate_allowed_https_url("https://q.eu-central-1.amazonaws.com/").is_ok());
    assert!(is_valid_aws_region_ascii("us-east-1"));
    assert!(!is_valid_aws_region_ascii("us-east-1a"));
    assert!(!is_valid_aws_region_ascii("us-east-\u{0661}"));

    let escaped_req = CurlRequest {
        method: "POST".to_string(),
        url: "https://codewhisperer.us-east-1.amazonaws.com/".to_string(),
        headers: vec![("X-Test".to_string(), r#"a"b\c"#.to_string())],
        body: Some(
            r#"{"profileArn":"arn:aws:codewhisperer:us-east-1:123:profile/abc"}"#.to_string(),
        ),
        max_time: Duration::from_secs(5),
    };
    let encoded = String::from_utf8(encode_curl_config(&escaped_req).unwrap()).unwrap();
    assert!(encoded.contains(r#"header = "X-Test: a\"b\\c""#));
    assert!(encoded.contains(
        r#"data-raw = "{\"profileArn\":\"arn:aws:codewhisperer:us-east-1:123:profile/abc\"}""#
    ));

    // 4. ARN region validation: malformed ARN must error (never fallback to us-east-1); None defaults to us-east-1
    let (default_url, default_body) =
        resolve_kiro_endpoint(None).expect("None defaults to us-east-1");
    assert_eq!(
        default_url,
        "https://codewhisperer.us-east-1.amazonaws.com/"
    );
    assert_eq!(default_body, "{}");

    let (eu_url, eu_body) =
        resolve_kiro_endpoint(Some("arn:aws:codewhisperer:eu-central-1:123456:profile/p1"))
            .expect("eu-central-1 routes to q.eu-central-1");
    assert_eq!(eu_url, "https://q.eu-central-1.amazonaws.com/");
    assert!(eu_body.contains("eu-central-1"));

    for bad_arn in [
        "arn:aws:codewhisperer::123:profile/p",
        "arn:aws:codewhisperer:us-east-1a:123:profile/p",
        "arn:aws:codewhisperer:us-east-1\n:123:profile/p",
        "not-an-arn",
    ] {
        assert_eq!(
            resolve_kiro_endpoint(Some(bad_arn)).unwrap_err(),
            ProbeErrorCode::InvalidRegion,
            "bad ARN {bad_arn:?} must fail with InvalidRegion"
        );
    }

    // 5. Canary secret in stderr/response body never leaks into CollectOutput JSON
    let dir = make_temp_dir("zero-leak");
    let paths = empty_paths(&dir);
    fs::create_dir_all(paths.codex_auth_files[0].parent().unwrap()).unwrap();
    fs::write(
        &paths.codex_auth_files[0],
        json!({ "tokens": { "access_token": "CANARY_SECRET_XYZ" } }).to_string(),
    )
    .unwrap();
    let canary_runner = MockRunner::new(|_p, _a, _e, _s, _t| {
        Ok(ProcessOutput {
            status_code: Some(0),
            stdout: b"CANARY_SECRET_XYZ malformed\n__HTTP_STATUS__:500".to_vec(),
            stderr: b"CANARY_SECRET_XYZ stderr".to_vec(),
        })
    });
    let canary_http = CurlHttpClient::new(&canary_runner);
    let clock = FakeClock::new(1_765_500_000_000);
    let out = collect_all(
        &CollectConfig {
            force_refresh: true,
            ..CollectConfig::default()
        },
        &paths,
        &clock,
        &canary_runner,
        &canary_http,
    );
    let out_json = serde_json::to_string(&out).unwrap();
    assert!(
        !out_json.contains("CANARY_SECRET_XYZ"),
        "output leaked canary: {out_json}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_kiro_sqlite_wal_snapshot_readonly_and_delete_mode_busy_degrades() {
    // 3a: WAL mode snapshot read succeeds under exclusive uncommitted writer + read-only rejects writes
    let wal_dir = make_temp_dir("kiro-wal");
    let wal_db = wal_dir.join("data.sqlite3");
    seed_kiro_sqlite(&wal_db, "WAL", "committed-token", None);

    let writer = Connection::open(&wal_db).unwrap();
    writer.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    writer
        .execute(
            "UPDATE auth_kv SET value = '{\"access_token\":\"uncommitted\"}' WHERE key = 'kirocli:odic:token'",
            [],
        )
        .unwrap();

    let ro_conn = open_kiro_readonly_db(&wal_db).expect("open WAL db read-only");
    let val: String = ro_conn
        .query_row(
            "SELECT value FROM auth_kv WHERE key = 'kirocli:odic:token'",
            [],
            |r| r.get(0),
        )
        .expect("WAL mode allows reading committed snapshot while writer holds exclusive tx");
    assert!(val.contains("committed-token"));
    assert!(
        ro_conn
            .execute("CREATE TABLE evil (id INTEGER)", [])
            .is_err(),
        "read-only connection must reject CREATE TABLE"
    );
    assert!(
        ro_conn
            .execute("INSERT INTO auth_kv (key, value) VALUES ('k', 'v')", [])
            .is_err(),
        "read-only connection must reject INSERT"
    );
    drop(ro_conn);
    writer.execute_batch("ROLLBACK;").unwrap();
    drop(writer);

    // 3b: DELETE journal mode exclusive writer triggers SQLITE_BUSY -> SqliteBusy -> cache degrade
    let del_dir = make_temp_dir("kiro-delete");
    let mut del_paths = empty_paths(&del_dir);
    del_paths.kiro_db_path = del_dir.join("data.sqlite3");
    seed_kiro_sqlite(&del_paths.kiro_db_path, "DELETE", "del-token", None);

    let del_writer = Connection::open(&del_paths.kiro_db_path).unwrap();
    del_writer.execute_batch("BEGIN EXCLUSIVE;").unwrap();

    let cached_kiro = PersistedKiroCacheV1 {
        updated_at_ms: 1_765_499_500_000,
        resets_at_ms: None,
        mode: KiroAccountingMode::PlanPrimary,
        plan_used: 45.0,
        plan_limit: 100.0,
        bonus_used: 0.0,
        bonus_limit: 0.0,
        trial_used: 0.0,
        trial_limit: 0.0,
        addon_used: 0.0,
        addon_limit: 0.0,
        combined_total_known: true,
    };
    let clock = FakeClock::new(1_765_500_000_000);
    let noop_runner = MockRunner::new(|_p, _a, _e, _s, _t| panic!("no subprocess expected"));
    let noop_http = MockHttp::new(|_req, _rem| panic!("no http expected when sqlite busy"));

    let degraded = probe_kiro(
        &del_paths,
        Some(&cached_kiro),
        true,
        clock.now_instant() + Duration::from_secs(20),
        &clock,
        &noop_runner,
        &noop_http,
    )
    .expect("DELETE mode SQLITE_BUSY must degrade to cache");
    assert!(degraded.stale);
    assert_eq!(degraded.diag, Some(ProbeErrorCode::SqliteBusy));
    assert_eq!(degraded.plan_used, 45.0);

    del_writer.execute_batch("ROLLBACK;").unwrap();
    drop(del_writer);
    let _ = fs::remove_dir_all(&wal_dir);
    let _ = fs::remove_dir_all(&del_dir);
}

#[test]
fn test_persisted_cache_v1_file_0600_allows_0755_rejects_world_writable_and_collision_safety() {
    let dir = make_temp_dir("cache-security");
    let mut paths = empty_paths(&dir);
    let fresh_cache_dir = dir.join("app-private-cache");
    paths.cache_file = fresh_cache_dir.join("cache-v1.json");

    fs::create_dir_all(paths.codex_auth_files[0].parent().unwrap()).unwrap();
    fs::write(
        &paths.codex_auth_files[0],
        json!({ "tokens": { "access_token": "tok-1" } }).to_string(),
    )
    .unwrap();
    seed_kiro_sqlite(&paths.kiro_db_path, "WAL", "tok-kiro", None);

    let clock = FakeClock::new(1_765_500_000_000);
    let runner = MockRunner::new(|program, args, _e, _s, _t| {
        if program == "agy" && args.first() == Some(&"--version") {
            return Ok(ProcessOutput {
                status_code: Some(0),
                stdout: b"1.5.30\n".to_vec(),
                stderr: Vec::new(),
            });
        }
        Ok(ProcessOutput {
            status_code: Some(0),
            stdout: json!({
                "status": "SUCCESS",
                "command": {
                    "name": "usage",
                    "data": {
                        "groups": [{
                            "name": "SENSITIVE_PLACEHOLDER_999 Gemini Models",
                            "buckets": [
                                { "id": "gemini-5h", "label": "SENSITIVE_PLACEHOLDER_999", "remaining_fraction": 0.80 },
                                { "id": "gemini-weekly", "remaining_fraction": 0.75 }
                            ]
                        }]
                    }
                }
            })
            .to_string()
            .into_bytes(),
            stderr: b"SENSITIVE_PLACEHOLDER_999".to_vec(),
        })
    });
    let http = MockHttp::new(|req, _rem| {
        if req.url.contains("chatgpt.com") {
            Ok(HttpResponse {
                status: 200,
                body: json!({
                    "plan_type": "SENSITIVE_PLACEHOLDER_999",
                    "rate_limit": {
                        "primary_window": { "used_percent": 10.0 },
                        "secondary_window": { "used_percent": 5.0 }
                    }
                })
                .to_string()
                .into_bytes(),
            })
        } else {
            Ok(HttpResponse {
                status: 200,
                body: json!({
                    "subscriptionInfo": { "subscriptionTitle": "SENSITIVE_PLACEHOLDER_999" },
                    "usageBreakdownList": [{
                        "resourceType": "CREDIT",
                        "currentUsageWithPrecision": 12.5,
                        "usageLimitWithPrecision": 100.0
                    }]
                })
                .to_string()
                .into_bytes(),
            })
        }
    });

    let _out = collect_all(
        &CollectConfig {
            force_refresh: true,
            ..CollectConfig::default()
        },
        &paths,
        &clock,
        &runner,
        &http,
    );

    // 1. Zero sensitive strings on disk, 0600 file mode, 0700 newly created app dir
    let disk_raw = fs::read_to_string(&paths.cache_file).expect("cache written");
    assert!(
        !disk_raw.contains("SENSITIVE_PLACEHOLDER_999"),
        "cache must never persist free-text strings: {disk_raw}"
    );
    let file_mode = fs::symlink_metadata(&paths.cache_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let dir_mode = fs::symlink_metadata(&fresh_cache_dir)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600);
    assert_eq!(dir_mode, 0o700);

    // 2. Existing 0755 dir allowed without altering dir permissions; non-sticky 0777 dir rejected without altering permissions
    let dir_755 = dir.join("existing-755");
    fs::create_dir(&dir_755).unwrap();
    fs::set_permissions(&dir_755, fs::Permissions::from_mode(0o755)).unwrap();
    let cache_755 = dir_755.join("cache-v1.json");
    let sample = PersistedCacheV1 {
        schema_version: 1,
        antigravity: Some(PersistedAgCacheV1 {
            updated_at_ms: 1_765_500_000_000,
            gemini_5h: Some(PersistedWindowV1 {
                used_pct: 12.0,
                resets_at_ms: None,
            }),
            gemini_7d: None,
            third_party_5h: None,
            third_party_7d: None,
        }),
        codex: None,
        kiro: None,
        ..Default::default()
    };
    save_cache(&cache_755, &sample).expect("existing 0755 dir must allow writing 0600 cache file");
    assert_eq!(
        fs::symlink_metadata(&cache_755)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::symlink_metadata(&dir_755).unwrap().permissions().mode() & 0o777,
        0o755,
        "must never chmod existing 0755 parent directory"
    );

    let dir_777 = dir.join("world-writable-777");
    fs::create_dir(&dir_777).unwrap();
    fs::set_permissions(&dir_777, fs::Permissions::from_mode(0o777)).unwrap();
    let cache_777 = dir_777.join("cache-v1.json");
    assert!(
        save_cache(&cache_777, &sample).is_err(),
        "non-sticky 0777 directory must be rejected"
    );
    assert!(!cache_777.exists());
    assert_eq!(
        fs::symlink_metadata(&dir_777).unwrap().permissions().mode() & 0o777,
        0o777
    );

    // 3. Pre-existing .tmp collision preserved, pre-rename failure cleans only new tmp & keeps old cache intact, concurrent writes produce valid JSON
    let pre_tmp = dir_755.join(".cache-v1.preexisting.tmp");
    fs::write(&pre_tmp, "KEEP_ME").unwrap();
    let before_bytes = fs::read_to_string(&cache_755).unwrap();
    let mut updated_sample = sample.clone();
    updated_sample.codex = Some(PersistedCodexCacheV1 {
        updated_at_ms: 1_765_500_005_000,
        plan_tier: CodexPlanTierCode::Plus,
        session_5h: Some(PersistedWindowV1 {
            used_pct: 50.0,
            resets_at_ms: None,
        }),
        weekly_7d: None,
    });
    let created_tmp = Arc::new(Mutex::new(None::<PathBuf>));
    let created_tmp_clone = Arc::clone(&created_tmp);
    let fail_res = save_cache_with_hook(&cache_755, &updated_sample, move |tmp_path| {
        *created_tmp_clone.lock().unwrap() = Some(tmp_path.to_path_buf());
        Err("simulated failure before rename".to_string())
    });
    assert!(fail_res.is_err());
    let new_tmp_path = created_tmp.lock().unwrap().clone().expect("tmp created");
    assert!(
        !new_tmp_path.exists(),
        "failed new temp file must be cleaned up"
    );
    assert_eq!(
        fs::read_to_string(&pre_tmp).unwrap(),
        "KEEP_ME",
        "pre-existing tmp file must remain untouched"
    );
    assert_eq!(
        fs::read_to_string(&cache_755).unwrap(),
        before_bytes,
        "old cache-v1.json must remain intact after pre-rename failure"
    );

    // Concurrent writers
    std::thread::scope(|s| {
        for i in 0..6 {
            let p = cache_755.clone();
            let mut c = sample.clone();
            if let Some(ref mut ag) = c.antigravity {
                ag.updated_at_ms += i * 1000;
            }
            s.spawn(move || {
                save_cache(&p, &c).expect("concurrent save_cache succeeds");
            });
        }
    });
    let loaded = load_cache(&cache_755).expect("final cache must be valid JSON");
    assert_eq!(loaded.schema_version, 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_kiro_precision_and_four_mutually_exclusive_bonus_branches() {
    let now_ms = 1_765_500_000_000i64;
    let rem_cfg = CollectConfig {
        display_mode: DisplayMode::Remaining,
        ..CollectConfig::default()
    };
    let used_cfg = CollectConfig {
        display_mode: DisplayMode::Used,
        ..CollectConfig::default()
    };

    // 1. PlanPrimary with active consumed bonus: do NOT double count plan+bonus; +10 suffix; Total: uncombined
    let body_plan_bonus = json!({
        "nextDateReset": 1767225600,
        "usageBreakdownList": [{
            "resourceType": "CREDIT",
            "currentUsage": 999,
            "currentUsageWithPrecision": 30.0,
            "usageLimit": 999,
            "usageLimitWithPrecision": 100.0,
            "bonuses": [{
                "status": "ACTIVE",
                "currentUsage": 99,
                "currentUsageWithPrecision": 10.0,
                "usageLimit": 99,
                "usageLimitWithPrecision": 20.0
            }]
        }]
    })
    .to_string();
    let snap1 = parse_kiro_usage_limits(body_plan_bonus.as_bytes(), now_ms).unwrap();
    assert_eq!(snap1.mode, KiroAccountingMode::PlanPrimary);
    assert!(!snap1.combined_total_known);
    let item1_rem = format_kiro_item(Some(&snap1), true, &rem_cfg, 0);
    let item1_used = format_kiro_item(Some(&snap1), true, &used_cfg, 0);
    assert_eq!(item1_rem.text, format!("{ICON_KIRO} 70% 70/100 +10"));
    assert_eq!(item1_used.text, format!("{ICON_KIRO} 30% 30/100 +10"));
    assert!(item1_rem.tooltip.contains("Total: uncombined"));

    // 2. Plan exhausted (plan=50, raw=65, overages=15) but bonus has remaining 35 -> tone capped at Warning
    let body_exhausted_with_bonus = json!({
        "usageBreakdownList": [{
            "resourceType": "CREDIT",
            "currentUsageWithPrecision": 65.0,
            "currentOveragesWithPrecision": 15.0,
            "usageLimitWithPrecision": 50.0,
            "bonuses": [{
                "status": "ACTIVE",
                "currentUsageWithPrecision": 15.0,
                "usageLimitWithPrecision": 50.0
            }]
        }]
    })
    .to_string();
    let snap2 = parse_kiro_usage_limits(body_exhausted_with_bonus.as_bytes(), now_ms).unwrap();
    let item2 = format_kiro_item(Some(&snap2), true, &rem_cfg, 0);
    assert_eq!(item2.tone, StatusTone::Warning);
    assert_eq!(item2.text, format!("{ICON_KIRO} 0% 0/50 +35"));

    // 3. TrialPrimary: plan=0, freeTrial=500 (used 125)
    let body_trial = json!({
        "usageBreakdownList": [{
            "resourceType": "CREDIT",
            "currentUsageWithPrecision": 0.0,
            "usageLimitWithPrecision": 0.0,
            "freeTrialInfo": {
                "freeTrialStatus": "ACTIVE",
                "currentUsageWithPrecision": 125.0,
                "usageLimitWithPrecision": 500.0
            }
        }]
    })
    .to_string();
    let snap3 = parse_kiro_usage_limits(body_trial.as_bytes(), now_ms).unwrap();
    assert_eq!(snap3.mode, KiroAccountingMode::TrialPrimary);
    let item3 = format_kiro_item(Some(&snap3), true, &rem_cfg, 0);
    assert_eq!(item3.text, format!("{ICON_KIRO} 75% 375/500"));

    // 4. GrantsOnly: plan=0, trial=0, active bonus=100 (used 25)
    let body_grants = json!({
        "usageBreakdownList": [{
            "resourceType": "CREDIT",
            "currentUsageWithPrecision": 0.0,
            "usageLimitWithPrecision": 0.0,
            "bonuses": [{
                "status": "ACTIVE",
                "currentUsageWithPrecision": 25.0,
                "usageLimitWithPrecision": 100.0
            }]
        }]
    })
    .to_string();
    let snap4 = parse_kiro_usage_limits(body_grants.as_bytes(), now_ms).unwrap();
    assert_eq!(snap4.mode, KiroAccountingMode::GrantsOnly);
    assert!(snap4.combined_total_known);
    let item4 = format_kiro_item(Some(&snap4), true, &rem_cfg, 0);
    assert_eq!(item4.text, format!("{ICON_KIRO} 75% 75/100"));

    // 5. *WithPrecision priority & addOnMetadata.addOns strictly mutually exclusive with overageCredits
    let body_addons_mutex = json!({
        "usageBreakdownList": [{
            "resourceType": "CREDIT",
            "currentUsage": 10,
            "currentUsageWithPrecision": 10.5,
            "usageLimit": 100,
            "usageLimitWithPrecision": 100.0,
            "addOnMetadata": {
                "addOns": [{
                    "currentUsageWithPrecision": 5.0,
                    "usageLimitWithPrecision": 25.0
                }]
            },
            "overageCredits": {
                "currentUsageWithPrecision": 0.0,
                "usageLimitWithPrecision": 500.0
            }
        }]
    })
    .to_string();
    let snap5 = parse_kiro_usage_limits(body_addons_mutex.as_bytes(), now_ms).unwrap();
    assert!((snap5.plan_used - 10.5).abs() < 1e-6);
    assert!(
        (snap5.addon_limit - 25.0).abs() < 1e-6,
        "must not add overageCredits when addOnMetadata.addOns exists"
    );
    assert!((snap5.addon_used - 5.0).abs() < 1e-6);

    // 6. UnknownLimit: no positive limit -> "\u{E902} --" + Neutral
    let body_unknown = json!({
        "usageBreakdownList": [{
            "resourceType": "CREDIT",
            "currentUsageWithPrecision": 12.0,
            "usageLimitWithPrecision": 0.0
        }]
    })
    .to_string();
    let snap6 = parse_kiro_usage_limits(body_unknown.as_bytes(), now_ms).unwrap();
    assert_eq!(snap6.mode, KiroAccountingMode::UnknownLimit);
    let item6 = format_kiro_item(Some(&snap6), true, &rem_cfg, 0);
    assert_eq!(item6.text, format!("{ICON_KIRO} --"));
    assert_eq!(item6.tone, StatusTone::Neutral);
}

#[test]
fn test_wire_contract_local_session_fastpath_and_cached_only_zero_probes() {
    let dir = make_temp_dir("wire-fastpath");
    let paths = empty_paths(&dir);
    let now_ms = 1_765_500_000_000i64; // 2025-12-12T00:00:00Z approx
    let clock = FakeClock::new(now_ms);

    // 1. Fresh (< 90s) local quota_snapshot.json and Codex rollout-*.jsonl hit zero-subprocess fast path
    fs::create_dir_all(paths.agy_quota_snapshot.parent().unwrap()).unwrap();
    // 2025-12-12T00:00:00Z is 1765497600s; let's match exact epoch via helper timestamp
    let snap_epoch_sec = now_ms / 1000 - 30; // 30s ago (< 90s)
    fs::write(
        &paths.agy_quota_snapshot,
        json!({
            "updated_at": epoch_sec_to_iso(snap_epoch_sec),
            "quota": {
                "gemini-5h": { "remaining_fraction": 0.83 },
                "gemini-weekly": { "remaining_fraction": 0.81 },
                "3p-5h": { "remaining_fraction": 1.0 },
                "3p-weekly": { "remaining_fraction": 1.0 }
            }
        })
        .to_string(),
    )
    .unwrap();

    let codex_day_dir = paths.codex_session_dirs[0].join("2025/12/12");
    fs::create_dir_all(&codex_day_dir).unwrap();
    let rollout_file = codex_day_dir.join("rollout-2025-12-12T00-00-00-abc.jsonl");
    let rollout_line = json!({
        "timestamp": epoch_sec_to_iso(snap_epoch_sec),
        "payload": {
            "type": "token_count",
            "rate_limits": {
                "primary": { "used_percent": 16.0, "window_minutes": 300, "resets_at": snap_epoch_sec + 18000 },
                "secondary": { "used_percent": 6.0, "window_minutes": 10080, "resets_at": snap_epoch_sec + 604800 },
                "plan_type": "plus"
            }
        }
    })
    .to_string();
    fs::write(&rollout_file, format!("{rollout_line}\n")).unwrap();

    let zero_runner =
        MockRunner::new(|_p, _a, _e, _s, _t| panic!("fastpath must not spawn subprocess"));
    let zero_http = MockHttp::new(|_req, _rem| panic!("fastpath must not call HTTP"));

    let fast_cfg = CollectConfig {
        enable_agy: true,
        enable_codex: true,
        enable_kiro: false,
        force_refresh: false,
        e2b_bypass_ttl: false,
        cached_only: false,
        ..CollectConfig::default()
    };
    let fast_out = collect_all(&fast_cfg, &paths, &clock, &zero_runner, &zero_http);
    assert_eq!(
        fast_out.items.antigravity.text,
        format!("{ICON_AGY} 83/81 · 100/100")
    );
    assert_eq!(fast_out.items.codex.text, format!("{ICON_CODEX} 84/94"));
    assert!(!fast_out.items.kiro.visible);
    assert_eq!(zero_runner.recorded().len(), 0);
    assert_eq!(zero_http.call_count(), 0);

    // 2. Wire contract JSON structure, lowercase tone, length caps
    let wire_val: serde_json::Value = serde_json::to_value(&fast_out).unwrap();
    let items_obj = wire_val.get("items").and_then(|v| v.as_object()).unwrap();
    assert!(items_obj.contains_key("antigravity"));
    assert!(items_obj.contains_key("codex"));
    assert!(items_obj.contains_key("kiro"));
    for key in ["antigravity", "codex", "kiro"] {
        let item = items_obj.get(key).unwrap();
        let tone = item.get("tone").and_then(|v| v.as_str()).unwrap();
        assert!(matches!(tone, "neutral" | "warning" | "danger"));
        let text = item.get("text").and_then(|v| v.as_str()).unwrap();
        let tooltip = item.get("tooltip").and_then(|v| v.as_str()).unwrap();
        assert!(text.chars().count() <= 64);
        assert!(tooltip.chars().count() <= 256);
    }

    // 3. --cached-only strictly zero subprocess & zero HTTP calls
    let cached_cfg = CollectConfig {
        display_mode: DisplayMode::Used,
        cached_only: true,
        enable_agy: true,
        enable_codex: true,
        enable_kiro: true,
        ..CollectConfig::default()
    };
    let cached_out = collect_all(&cached_cfg, &paths, &clock, &zero_runner, &zero_http);
    assert_eq!(zero_runner.recorded().len(), 0);
    assert_eq!(zero_http.call_count(), 0);
    assert!(cached_out.items.antigravity.text.contains("17/19"));
    assert!(cached_out.items.codex.text.contains("16/6"));

    // 4. agy --version < 1.1.11 refuses to call `agy -p /usage`
    let old_agy_runner = MockRunner::new(|_prog, args, _e, _s, _t| {
        if args == ["--version"] {
            Ok(ProcessOutput {
                status_code: Some(0),
                stdout: b"1.1.10\n".to_vec(),
                stderr: Vec::new(),
            })
        } else {
            panic!("must not call agy -p /usage when version < 1.1.11, got args={args:?}");
        }
    });
    let old_snap = probe_antigravity(
        &empty_paths(&dir.join("isolated")),
        None,
        None,
        true,
        clock.now_instant() + Duration::from_secs(20),
        &clock,
        &old_agy_runner,
    );
    assert!(
        old_snap.is_none()
            || old_snap.as_ref().unwrap().diag == Some(ProbeErrorCode::CliVersionTooOld)
    );
    assert_eq!(old_agy_runner.recorded().len(), 1);

    // Silence unused imports in skeleton compile check while verifying formatters directly
    let _ = format_antigravity_item(None, true, &fast_cfg, 0);
    let _ = format_codex_item(None, true, &fast_cfg, 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_parse_iso8601_rejects_non_ascii_without_panic() {
    assert_eq!(parse_iso8601_epoch_ms("2025-12-12T00:00:0中"), None);
    assert_eq!(parse_iso8601_epoch_ms("2025-12-12T00:00:00中"), None);
    assert_eq!(parse_iso8601_epoch_ms("２025-12-12T00:00:00Z"), None);
    assert_eq!(
        parse_iso8601_epoch_ms("2025-12-12T00:00:00Z"),
        Some(1_765_497_600_000)
    );

    // End-to-end snapshot fallback assertion: corrupt non-ASCII `updated_at` must not panic
    // and must fall back precisely to file mtime (not `now_ms`).
    let dir = make_temp_dir("non-ascii-ts");
    let snap_path = dir.join("quota_snapshot.json");
    fs::write(
        &snap_path,
        json!({
            "updated_at": "2025-12-12T00:00:0中",
            "quota": {
                "gemini-5h": { "remaining_fraction": 0.83 }
            }
        })
        .to_string(),
    )
    .expect("write corrupt-timestamp quota_snapshot.json");

    let mtime_ms = fs::symlink_metadata(&snap_path)
        .expect("stat snapshot")
        .modified()
        .expect("read mtime")
        .duration_since(UNIX_EPOCH)
        .expect("mtime after epoch")
        .as_millis() as i64;
    let now_ms = mtime_ms + 5_000;

    let snap = load_local_quota_snapshot(&snap_path, now_ms)
        .expect("must fall back cleanly without panicking");
    assert_eq!(snap.updated_at_ms, mtime_ms);
    assert!(snap.gemini_5h.is_some());

    let _ = fs::remove_dir_all(&dir);
}

fn epoch_sec_to_iso(epoch_sec: i64) -> String {
    let days = epoch_sec.div_euclid(86_400);
    let sod = epoch_sec.rem_euclid(86_400);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

use quota_bar_probe::model::{
    AgSnapshot, KiroSnapshot, PoolWindow, ProviderTab as Tab, format_reset_clock_with_offset,
    format_reset_countdown, hash_account_tag,
};
use quota_bar_probe::{
    cache::update_cache_locked, orca_accounts::*, popover_geom::*, popover_html::*, popover_ipc::*,
};

#[test]
fn test_tooltip_prefix_stripped_countdowns_used_mode_and_extreme_timestamps() {
    let now = 1_767_225_600_000 - 19 * 86_400_000;
    for (time, label) in [
        (0, "now"),
        (1, "1m"),
        (59_999, "1m"),
        (287 * 60_000, "4h47m"),
        (107 * 3_600_000, "4d11h"),
        (146 * 3_600_000, "6d2h"),
    ] {
        assert_eq!(
            format_reset_countdown(now + time, now).as_deref(),
            Some(label)
        );
    }
    assert_eq!(format_reset_countdown(i64::MAX, i64::MIN), None);
    assert_eq!(
        format_reset_countdown(i64::MIN, i64::MAX).as_deref(),
        Some("now")
    );
    assert_eq!(format_reset_countdown(now + 367 * 86_400_000, now), None);
    assert_eq!(
        format_reset_clock_with_offset(now + 3_600_000, now, 28_800).as_deref(),
        Some("09:00")
    );
    assert_eq!(
        format_reset_clock_with_offset(now + 86_400_000, now, 28_800).as_deref(),
        Some("12-14 08:00")
    );
    assert_eq!(format_reset_clock_with_offset(i64::MAX, now, 28_800), None);
    let w = |p, t| {
        Some(PoolWindow {
            used_pct: p,
            resets_at_ms: t,
        })
    };
    let ag = AgSnapshot {
        gemini_5h: w(3., Some(now + 287 * 60_000)),
        gemini_7d: w(36., Some(now + 107 * 3_600_000)),
        third_party_5h: w(0., None),
        third_party_7d: w(0., Some(now + 59 * 3_600_000)),
        updated_at_ms: now,
        stale: false,
        diag: None,
    };
    let mut cfg = CollectConfig::default();
    assert_eq!(
        format_antigravity_item(Some(&ag), true, &cfg, now).tooltip,
        "Gemini 5h: 97% (4h47m) · 7d: 64% (4d11h) | Claude/3P 5h: 100% · 7d: 100% (2d11h)"
    );
    let mut k = KiroSnapshot {
        mode: KiroAccountingMode::PlanPrimary,
        plan_used: 320.8,
        plan_limit: 951.,
        bonus_used: 0.,
        bonus_limit: 10500.,
        trial_used: 0.,
        trial_limit: 0.,
        addon_used: 0.,
        addon_limit: 0.,
        combined_total_known: true,
        resets_at_ms: Some(now + 19 * 86_400_000),
        updated_at_ms: now,
        stale: false,
        diag: None,
    };
    assert_eq!(
        format_kiro_item(Some(&k), true, &cfg, now).tooltip,
        "Plan: 630.2/951 (66%) · Bonus: 10500/10500 · Resets 01-01 (19d)"
    );
    cfg.display_mode = DisplayMode::Used;
    assert!(
        format_antigravity_item(Some(&ag), true, &cfg, now)
            .tooltip
            .starts_with("Used | Gemini 5h: 3%")
    );
    assert_eq!(
        format_kiro_item(Some(&k), true, &cfg, now).tooltip,
        "Used | Plan: 320.8/951 (34%) · Bonus: 0/10500 · Resets 01-01 (19d)"
    );
    k.combined_total_known = false;
    assert!(
        format_kiro_item(Some(&k), true, &cfg, now)
            .tooltip
            .contains("Total: uncombined")
    );
}
#[test]
fn test_popover_geom_logical_points_hidpi_multiscreen_fallback_and_resize_reclamp() {
    let rect = |x, y, width, height| Rect {
        x,
        y,
        width,
        height,
    };
    let win = cg_rect_to_appkit(rect(30., 100., 800., 700.), 982.);
    assert_eq!(win.y, 182.);
    let screen = |r| Screen {
        frame: r,
        visible: r,
    };
    let screens = [
        screen(rect(0., 0., 1512., 982.)),
        screen(rect(-1000., -400., 1000., 1000.)),
    ];
    let frame = |w, m, h| compute_popover_frame(w, m, Tab::Codex, &screens, h, 440.);
    assert_eq!(
        frame(Some(win), (112., 191.), 320.),
        rect(84., 214., 440., 320.)
    );
    for (entry, x) in [
        (Tab::Antigravity, 40.),
        (Tab::Models, 122.),
        (Tab::Codex, 206.),
        (Tab::Kiro, 278.),
        (Tab::OpenCode, 360.),
    ] {
        assert_eq!(
            compute_popover_frame(Some(win), (300., 500.), entry, &screens, 320., 440.).x,
            x
        );
    }
    // Right-aligned Session tab: bottom-right click anchors near cursor, non-click falls back right-aligned beside Linear.
    let session_fallback =
        compute_popover_frame(Some(win), (300., 500.), Tab::Session, &screens, 320., 540.);
    assert_eq!(session_fallback.x, 194.);
    assert_eq!(session_fallback.y, 214.);
    let session_click =
        compute_popover_frame(Some(win), (740., 191.), Tab::Session, &screens, 320., 540.);
    assert_eq!(session_click.x, 248.);
    assert_eq!(session_click.y, 214.);
    assert_eq!(
        frame(None, (-800., -300.), 300.),
        rect(-828., -288., 440., 300.)
    );
    assert!(frame(Some(win), (112., 191.), 870.).y + 870. <= 982.);
}
#[test]
fn test_toggle_debounce_suppresses_only_same_provider_and_allows_adjacent_switch() {
    use quota_bar_probe::popover_html::{SubView, effective_entry, resolve_entry};
    use std::collections::HashMap;
    let saved = HashMap::from([(Antigravity, SubView::Analytics)]);
    let current = effective_entry(Antigravity, SubView::Models);
    assert_eq!(current, Models);
    assert_eq!(
        decide_toggle_action(true, current, None, Models, 0),
        ToggleDecision::Hide
    );
    assert_eq!(
        decide_toggle_action(true, current, None, Antigravity, 0),
        ToggleDecision::Show(Antigravity)
    );
    assert_eq!(
        resolve_entry(Antigravity, &saved),
        (Antigravity, SubView::Analytics)
    );
    assert_eq!(
        resolve_entry(Models, &saved),
        (Antigravity, SubView::Models)
    );
    assert_eq!(
        decide_toggle_action(false, current, Some((100, current)), Models, 399),
        ToggleDecision::SuppressSameItemReopen
    );
    assert_eq!(
        decide_toggle_action(false, current, Some((100, current)), Models, 400),
        ToggleDecision::Show(Models)
    );
    use Tab::*;
    let action =
        |tab, now| decide_toggle_action(false, Antigravity, Some((100, Antigravity)), tab, now);
    assert_eq!(
        action(Antigravity, 140),
        ToggleDecision::SuppressSameItemReopen
    );
    assert_eq!(action(Codex, 140), ToggleDecision::Show(Codex));
    assert_eq!(action(Antigravity, 400), ToggleDecision::Show(Antigravity));
    assert_eq!(
        decide_toggle_action(true, Codex, None, Codex, 0),
        ToggleDecision::Hide
    );
}
fn toggle_cfg(enable_agy: bool, enable_agy_model: bool) -> CollectConfig {
    CollectConfig {
        display_mode: DisplayMode::Remaining,
        warn_remaining_pct: 30,
        danger_remaining_pct: 10,
        enable_agy,
        enable_agy_model,
        models_only: false,
        enable_codex: true,
        enable_kiro: true,
        enable_opencode: true,
        enable_e2b: true,
        enable_session: true,
        force_refresh: false,
        e2b_bypass_ttl: false,
        cached_only: false,
    }
}
#[test]
fn test_entry_toggle_model_only_closes_every_antigravity_subview() {
    use Tab::*;
    use quota_bar_probe::popover_html::{SubView, effective_entry, resolve_entry};
    use quota_bar_probe::popover_ipc::decide_entry_toggle;
    use std::collections::HashMap;
    let cfg = toggle_cfg(false, true);
    for view in [SubView::Quota, SubView::Analytics, SubView::Models] {
        let entry = effective_entry(Antigravity, view);
        assert_eq!(
            decide_entry_toggle(true, entry, None, Antigravity, &cfg, 0),
            ToggleDecision::Hide,
            "visible {view:?} must hide on Antigravity click"
        );
        assert_eq!(
            decide_entry_toggle(false, entry, Some((100, entry)), Antigravity, &cfg, 399),
            ToggleDecision::SuppressSameItemReopen,
            "300ms debounce for {view:?} must suppress reopen"
        );
        assert_eq!(
            decide_entry_toggle(false, entry, Some((100, entry)), Antigravity, &cfg, 400),
            ToggleDecision::Show(Models),
            "after debounce {view:?} must reopen onto Models"
        );
        let expected_cmd = if view == SubView::Models {
            ToggleDecision::Hide
        } else {
            ToggleDecision::Show(Models)
        };
        assert_eq!(
            decide_entry_toggle(true, entry, None, Models, &cfg, 0),
            expected_cmd,
            "command palette Models on {view:?}"
        );
    }
    assert_eq!(
        decide_entry_toggle(false, Codex, None, Antigravity, &cfg, 0),
        ToggleDecision::Show(Models)
    );
    assert_eq!(
        resolve_entry(Models, &HashMap::new()),
        (Antigravity, SubView::Models)
    );
}
#[test]
fn test_entry_toggle_full_agy_closes_every_subview_and_keeps_adjacent_switch() {
    use Tab::*;
    use quota_bar_probe::popover_html::{SubView, effective_entry};
    use quota_bar_probe::popover_ipc::decide_entry_toggle;
    let cfg = toggle_cfg(true, true);
    for view in [SubView::Quota, SubView::Analytics, SubView::Models] {
        let entry = effective_entry(Antigravity, view);
        assert_eq!(
            decide_entry_toggle(true, entry, None, Antigravity, &cfg, 0),
            ToggleDecision::Hide
        );
        assert_eq!(
            decide_entry_toggle(false, entry, Some((100, entry)), Antigravity, &cfg, 399),
            ToggleDecision::SuppressSameItemReopen
        );
        assert_eq!(
            decide_entry_toggle(false, entry, Some((100, entry)), Antigravity, &cfg, 400),
            ToggleDecision::Show(Antigravity)
        );
        let expected_cmd = if view == SubView::Models {
            ToggleDecision::Hide
        } else {
            ToggleDecision::Show(Models)
        };
        assert_eq!(
            decide_entry_toggle(true, entry, None, Models, &cfg, 0),
            expected_cmd
        );
    }
    assert_eq!(
        decide_entry_toggle(true, Codex, None, Antigravity, &cfg, 0),
        ToggleDecision::Show(Antigravity)
    );
    assert_eq!(
        decide_entry_toggle(
            true,
            effective_entry(Antigravity, SubView::Models),
            None,
            Codex,
            &cfg,
            0
        ),
        ToggleDecision::Show(Codex)
    );
    let none_cfg = toggle_cfg(false, false);
    assert_eq!(
        decide_entry_toggle(false, Codex, None, Antigravity, &none_cfg, 0),
        ToggleDecision::Show(Antigravity)
    );
}
#[test]
fn test_popover_ipc_paired_long_path_namespaces_concurrent_cold_start_and_stale_socket() {
    let dir = make_temp_dir("long");
    let uid = unsafe { libc::geteuid() };
    let a = dir.join("a".repeat(120));
    let b = dir.join("b".repeat(120));
    let one = resolve_ipc_endpoints(&a, uid).unwrap();
    let two = resolve_ipc_endpoints(&b, uid).unwrap();
    assert_ne!(one.sock_path, two.sock_path);
    assert_ne!(one.lock_path, two.lock_path);
    assert!(one.sock_path.as_os_str().len() < 104);
    assert!(popover_close_client(&a).is_ok());
    let a_owner = Daemon::bind(&a).unwrap().unwrap();
    let b_owner = Daemon::bind(&b).unwrap().unwrap();
    assert!(Daemon::bind(&a).unwrap().is_none());
    assert!(one.sock_path.exists() && two.sock_path.exists());
    drop(a_owner);
    assert!(!one.sock_path.exists() && two.sock_path.exists());
    drop(b_owner);
    assert!(!two.sock_path.exists());
    fs::remove_dir_all(dir).unwrap();
}

fn mock_account_json(active: &str, has_ag: bool) -> serde_json::Value {
    let buckets = if has_ag {
        json!([{"accountId":"B","rateLimits":{"updatedAt":1770000000000_i64,"buckets":[{"id":"gemini-5h","usedPercent":23.,"windowMinutes":300}]}}])
    } else {
        json!([])
    };
    json!({"ok":true,"result":{
        "antigravity":{"selectedAccountId":active,"currentAccount":{"subject":"a"},"accounts":[{"id":"A","subject":"a"},{"id":"B","subject":"b"}]},
        "codex":{"activeAccountIdsByRuntime":{"host":active},"accounts":[{"id":"A"},{"id":"B"}],"systemDefault":{"hasAuth":true}},
        "rateLimits":{"antigravityAccounts":buckets,"inactiveCodexAccounts":[{"accountId":"A","rateLimits":{"session":{"usedPercent":87.},"updatedAt":1770000000000_i64}}]}
    }})
}
fn host_reply(v: serde_json::Value) -> Result<ProcessOutput, ProbeErrorCode> {
    Ok(ProcessOutput {
        status_code: Some(if v["ok"] == true { 0 } else { 1 }),
        stdout: v.to_string().into_bytes(),
        stderr: Vec::new(),
    })
}
#[test]
fn test_orca_accounts_real_nested_schema_strict_bin_refresh_and_error_codes() {
    assert!(resolve_orca_bin(Some("orca".into())).is_none());
    assert!(resolve_orca_bin(Some("/usr/bin/true".into())).is_some());
    let list = parse_accounts(&mock_account_json("B", true));
    assert!(list.rows.iter().any(|r| r.provider == Tab::Antigravity
        && r.active
        && !r.global_matches
        && r.ag.is_some()));
    assert!(list.rows.iter().any(|r| r.id == "A" && r.codex.is_some()));
    let mut gate = NavigationGate::default();
    assert!(!gate.allow_navigation(false, "about:blank"));
    assert!(gate.allow_navigation(true, "about:blank"));
    assert!(!gate.allow_navigation(true, "about:blank"));
    assert!(!gate.allow_navigation(true, "https://example.invalid"));
    let html = popover_html();
    assert!(html.contains("default-src 'none'") && !html.contains("innerHTML"));
    assert!(html.contains(quota_bar_probe::icon_font_data::PROVIDER_ICONS_WOFF_BASE64));
    assert!(!encode_js_state_call(&json!({"name":"</script>"})).contains("</script>"));
}
#[test]
fn test_account_switch_epoch_strict_provenance_and_post_switch_old_session_isolation() {
    let dir = make_temp_dir("post-switch");
    let mut paths = empty_paths(&dir);
    paths.orca_bin = Some("/usr/bin/true".into());
    let clock = FakeClock::new(1_770_000_000_000);
    let cfg = CollectConfig {
        enable_kiro: false,
        ..Default::default()
    };
    let run = MockRunner::new(|_, args, _, _, _| match args.get(1) {
        Some(&"select") => host_reply(json!({"ok":true,"result":{}})),
        Some(&"list") => host_reply(mock_account_json("B", true)),
        _ => panic!("old global source must never be read"),
    });
    let http = MockHttp::new(|_, _| panic!("wrong source"));
    let host = Host {
        paths: &paths,
        cfg: &cfg,
        runner: &run,
        clock: &clock,
        http: &http,
    };
    let list = parse_accounts(&mock_account_json("A", false));
    for (tab, id) in [
        (Tab::Kiro, "B"),
        (Tab::Antigravity, "system"),
        (Tab::Codex, "--help"),
    ] {
        assert_eq!(
            select_orca_account(&host, &list, tab, id),
            Err(AccountError::InvalidSelection)
        );
    }
    assert!(run.recorded().is_empty());
    assert_eq!(
        select_orca_account(&host, &list, Tab::Antigravity, "B"),
        Ok(SwitchOutcome::Switched)
    );
    let cache = load_cache(&paths.cache_file).unwrap();
    assert_eq!(
        cache.ag_account_tag,
        Some(hash_account_tag("antigravity", "B"))
    );
    assert_eq!(cache.antigravity.unwrap().gemini_5h.unwrap().used_pct, 23.);
    assert_eq!(
        select_orca_account(&host, &list, Tab::Codex, "B"),
        Ok(SwitchOutcome::Switched)
    );
    fs::create_dir_all(paths.orca_usage_readings.parent().unwrap()).unwrap();
    fs::write(&paths.orca_usage_readings,br#"{"series":{"local|codex|A|session":{"points":[[1775000000,87]]},"local|antigravity|A|gemini-5h":{"points":[[1775000000,87]]}}}"#).unwrap();
    fs::create_dir_all(&paths.codex_session_dirs[0]).unwrap();
    fs::write(paths.codex_session_dirs[0].join("rollout-old.jsonl"),br#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":87}}}}"#).unwrap();
    let no_data = MockRunner::new(|_, args, _, _, _| {
        assert_eq!(args[1], "list");
        host_reply(mock_account_json("B", false))
    });
    update_cache_locked(&paths.cache_file, |c| c.antigravity = None).unwrap();
    for cached_only in [false, true] {
        let out = collect_all(
            &CollectConfig {
                cached_only,
                ..cfg.clone()
            },
            &paths,
            &clock,
            &no_data,
            &http,
        );
        assert!(out.items.codex.text.contains("--/--"));
        assert!(out.items.antigravity.text.contains("--/-- · --/--"));
    }
    assert_eq!(no_data.recorded().len(), 1);
    let pending = MockRunner::new(|_, args, _, _, _| {
        if args[1] == "select" {
            host_reply(json!({"ok":true}))
        } else {
            Err(ProbeErrorCode::DeadlineExceeded)
        }
    });
    assert_eq!(
        select_orca_account(
            &Host {
                runner: &pending,
                ..host
            },
            &list,
            Tab::Codex,
            "system"
        ),
        Ok(SwitchOutcome::SwitchedPendingRefresh)
    );
    assert_eq!(
        pending
            .recorded()
            .iter()
            .filter(|c| c.args[1] == "select")
            .count(),
        1
    );
    assert_eq!(
        pending
            .recorded()
            .iter()
            .filter(|call| call.args[1] == "list")
            .count(),
        2
    );
    let newer = load_cache(&paths.cache_file).unwrap();
    assert!(newer.codex.is_none());
    assert_eq!(
        newer.codex_account_tag,
        Some(hash_account_tag("codex", "system"))
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn legacy_cache_migrates_and_write_lock_is_bounded() {
    use std::os::fd::AsRawFd;
    let old: PersistedCacheV1 =
        serde_json::from_str(r#"{"schema_version":1,"antigravity":null,"codex":null,"kiro":null}"#)
            .unwrap();
    assert_eq!(old.codex_switch_epoch, 0);
    let dir = make_temp_dir("flock");
    let file = fs::File::create(dir.join("cache-v1.json.lock")).unwrap();
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let start = Instant::now();
    assert!(update_cache_locked(&dir.join("cache-v1.json"), |_| {}).is_err());
    assert!((1.9..3.0).contains(&start.elapsed().as_secs_f64()));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn late_a_cannot_publish_to_stdout_or_cache_and_kiro_is_independent() {
    let dir = make_temp_dir("epoch-race");
    let mut paths = empty_paths(&dir);
    paths.orca_bin = Some("/usr/bin/true".into());
    seed_kiro_sqlite(&paths.kiro_db_path, "WAL", "mock-kiro", None);
    let clock = FakeClock::new(1_770_000_000_000);
    let cfg = CollectConfig {
        enable_agy: false,
        force_refresh: true,
        ..Default::default()
    };
    let file = paths.cache_file.clone();
    update_cache_locked(&file, |cache| {
        cache.switch(Tab::Codex, hash_account_tag("codex", "A"), 1)
    })
    .unwrap();
    // The Kiro response waits until A has already been chosen for this collection.
    // Commit B while that response is still in flight, then a late valid A result
    // must be discarded without also discarding the concurrent Kiro update.
    let http = MockHttp::new(move |_, _| {
        update_cache_locked(&file, |cache| {
            cache.switch(
                Tab::Codex,
                hash_account_tag("codex", "B"),
                1_770_000_000_001,
            );
            cache.codex = Some(PersistedCodexCacheV1 {
                updated_at_ms: 1_770_000_000_002,
                plan_tier: CodexPlanTierCode::Unknown,
                session_5h: Some(PersistedWindowV1 {
                    used_pct: 8.,
                    resets_at_ms: None,
                }),
                weekly_7d: None,
            });
        })
        .unwrap();
        Ok(HttpResponse{status:200,body:json!({"usageBreakdownList":[{"resourceType":"CREDIT","currentUsageWithPrecision":20.0,"usageLimitWithPrecision":100.0}]}).to_string().into_bytes()})
    });
    let run = MockRunner::new(|_, args, _, _, _| {
        assert_eq!(args[1], "list");
        let mut a = mock_account_json("A", false);
        a["result"]["rateLimits"]["codex"] =
            json!({"accountId":"A","session":{"usedPercent":87.},"updatedAt":1770000000003_i64});
        host_reply(a)
    });
    let out = collect_all(&cfg, &paths, &clock, &run, &http);
    let disk = load_cache(&paths.cache_file).unwrap();
    assert_eq!(disk.codex_account_tag, Some(hash_account_tag("codex", "B")));
    assert_eq!(disk.codex_switch_epoch, 2);
    assert_eq!(disk.codex.unwrap().session_5h.unwrap().used_pct, 8.);
    assert_eq!(disk.kiro.unwrap().plan_used, 20.);
    assert_eq!(out.items.codex.text, format!("{ICON_CODEX} 92/--"));
    assert!(
        !serde_json::to_string(&out.items.codex)
            .unwrap()
            .contains("13%")
    );
    assert!(out.items.kiro.text.contains("80% 80/100"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn managed_home_only_then_keep_verified_values_when_host_fails() {
    let dir = make_temp_dir("managed-home");
    let mut paths = empty_paths(&dir);
    paths.orca_bin = Some("/usr/bin/true".into());
    let now = 1_770_000_000_000;
    let clock = FakeClock::new(now);
    let cfg = CollectConfig {
        enable_agy: false,
        enable_kiro: false,
        ..Default::default()
    };
    let managed = dir.join("managed-b");
    for (sessions, usage) in [
        (managed.join("sessions"), 8.),
        (paths.codex_session_dirs[0].clone(), 87.),
    ] {
        let folder = sessions.join("2026/02/02");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("rollout-2026-02-02-abc.jsonl"),json!({"timestamp":epoch_sec_to_iso(now/1000),
            "payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":usage,"window_minutes":300}}}}).to_string()).unwrap()
    }
    let list = parse_accounts(&mock_account_json("A", false));
    let run = MockRunner::new(move |_, args, _, _, _| {
        if args[1] == "select" {
            return host_reply(json!({"ok":true}));
        }
        assert_eq!(args[1], "list");
        let mut b = mock_account_json("B", false);
        b["result"]["codex"]["accounts"][1]["managedHomePath"] = json!(managed);
        b["result"]["rateLimits"]["inactiveCodexAccounts"] = json!([]);
        b["result"]["rateLimits"]["codex"] =
            json!({"accountId":"A","session":{"usedPercent":87.},"updatedAt":1770000000003_i64});
        host_reply(b)
    });
    let http = MockHttp::new(|_, _| panic!("no credentials"));
    let host = Host {
        paths: &paths,
        cfg: &cfg,
        clock: &clock,
        runner: &run,
        http: &http,
    };
    assert_eq!(
        select_orca_account(&host, &list, Tab::Codex, "B"),
        Ok(SwitchOutcome::Switched)
    );
    assert_eq!(run.recorded().len(), 2);
    let cache = load_cache(&paths.cache_file).unwrap();
    assert_eq!(
        cache
            .codex
            .as_ref()
            .unwrap()
            .session_5h
            .as_ref()
            .unwrap()
            .used_pct,
        8.
    );
    let fail = MockRunner::new(|_, _, _, _, _| Err(ProbeErrorCode::DeadlineExceeded));
    assert!(matches!(
        list_accounts(&paths, &fail),
        Err(AccountError::Timeout)
    ));
    let out = collect_all(
        &CollectConfig {
            force_refresh: true,
            ..cfg.clone()
        },
        &paths,
        &clock,
        &fail,
        &http,
    );
    assert_eq!(out.items.codex.text, format!("{ICON_CODEX} 92/--"));
    assert_eq!(load_cache(&paths.cache_file).unwrap(), cache);
    let state = PopoverStateJson::new(Tab::Codex, &cfg, &cache, &Accounts::default(), now, false);
    assert!(!state.host_cli_available);
    assert_eq!(state.pools["codex"][0]["used"], 8.);
    assert_eq!(
        hash_account_tag("codex", "default"),
        hash_account_tag("codex", "system")
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn login_is_explicit_local_only_and_distinguishes_cli_codes() {
    let dir = make_temp_dir("terminal-errors");
    let mut paths = empty_paths(&dir);
    let cfg = CollectConfig::default();
    let clock = FakeClock::new(1_770_000_000_000);
    let http = MockHttp::new(|_, _| panic!("no http"));
    let not_called = MockRunner::new(|_, _, _, _, _| panic!("no cli"));
    assert!(matches!(
        list_accounts(&paths, &not_called),
        Err(AccountError::HostCliMissing)
    ));
    paths.orca_bin = Some("/usr/bin/true".into());
    for (code, expected) in [
        ("no_active_worktree", AccountError::NoActiveWorkspace),
        ("runtime_unavailable", AccountError::RuntimeUnavailable),
        ("invalid_argument", AccountError::TerminalCreateFailed),
        ("other", AccountError::TerminalCreateFailed),
    ] {
        let run = MockRunner::new(move |_, args, _, _, _| match args[0] {
            "worktree" => host_reply(
                json!({"ok":true,"result":{"worktree":{"id":"repo::/fixture","hostId":"local"}}}),
            ),
            "terminal" => {
                assert!(
                    args.windows(2)
                        .any(|pair| pair == ["--environment", "local"])
                );
                assert!(
                    args.windows(2)
                        .any(|pair| pair == ["--worktree", "id:repo::/fixture"])
                );
                assert!(
                    args.windows(2)
                        .any(|pair| pair == ["--command", "kiro-cli login"])
                );
                assert!(args.contains(&"--focus"));
                host_reply(json!({"ok":false,"error":{"code":code,"message":"REDACTED"}}))
            }
            _ => unreachable!(),
        });
        let host = Host {
            paths: &paths,
            cfg: &cfg,
            clock: &clock,
            runner: &run,
            http: &http,
        };
        assert_eq!(
            open_provider_login_terminal(&host, Tab::Antigravity),
            Err(AccountError::InvalidSelection)
        );
        assert_eq!(
            open_provider_login_terminal(&host, Tab::Kiro),
            Err(expected)
        );
        assert_eq!(run.recorded().len(), 2)
    }
    let ssh = MockRunner::new(|_, _, _, _, _| {
        host_reply(json!({"ok":true,"result":{"hostId":"ssh","id":"remote"}}))
    });
    assert_eq!(
        open_provider_login_terminal(
            &Host {
                paths: &paths,
                cfg: &cfg,
                clock: &clock,
                runner: &ssh,
                http: &http
            },
            Tab::Codex
        ),
        Err(AccountError::TerminalCreateFailed)
    );
    assert_eq!(ssh.recorded().len(), 1);
    fs::remove_dir_all(dir).unwrap()
}

#[test]
fn codex_tooltip_and_strict_host_default_scopes() {
    let now = 1_770_000_000_000;
    let mut v = mock_account_json("B", false);
    v["result"]["codex"]["activeAccountIdsByRuntime"]["host"] = json!(null);
    v["result"]["rateLimits"]["codex"] = json!({"accountId":"system",
        "session":{"usedPercent":3.,"resetsAt":now+298*60000_i64},"weekly":{"usedPercent":9.,"resetsAt":now+146*3600000_i64}});
    let list = parse_accounts(&v);
    let system = list.active(Tab::Codex).unwrap();
    assert_eq!(system.id, "system");
    let cfg = CollectConfig::default();
    assert_eq!(
        format_codex_item(system.codex.as_ref(), true, &cfg, now).tooltip,
        "5h: 97% (4h58m) · 7d: 91% (6d2h)"
    );
    assert_eq!(
        format_codex_item(
            system.codex.as_ref(),
            true,
            &CollectConfig {
                display_mode: DisplayMode::Used,
                ..cfg
            },
            now
        )
        .tooltip,
        "Used | 5h: 3% (4h58m) · 7d: 9% (6d2h)"
    );
    let readings = json!({"series":{"local|codex|default|session":{"points":[[1770000000,3]]},"local|codex|A|session":{"points":[[1770000200,87]]}}});
    let match_system = quota_bar_probe::orca_readings::extract_codex_by_tag(
        &readings,
        Some(hash_account_tag("codex", "system")),
    )
    .unwrap();
    assert_eq!(match_system.session_5h.unwrap().used_pct, 3.);
}

mod review_fix {
    use super::*;
    use serde_json::Value;

    const NOW: i64 = 1_770_000_000_000;
    const AG_EMPTY: &str = "\u{e900} --/-- · --/--";

    // Pass {} rather than {"selectedAccountId": null} to exercise an absent key.
    fn ag_list_json(selected: Value, extra: Value) -> Value {
        let mut ag = json!({"accounts":[{"id":"A"},{"id":"R","managedHomeRuntime":"ssh"}]});
        for fields in [selected, extra] {
            ag.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
        }
        json!({"ok":true,"result":{"antigravity":ag}})
    }

    fn ag_default() -> Value {
        ag_list_json(json!({"selectedAccountId":null}), json!({}))
    }

    struct Fixture {
        dir: PathBuf,
        paths: ProbePaths,
        cfg: CollectConfig,
        runner: MockRunner,
        http: MockHttp,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
    impl Fixture {
        fn new(tab: Tab, reply: Value, ag_live: bool) -> Self {
            let dir = make_temp_dir("account-scope");
            let mut paths = empty_paths(&dir);
            paths.orca_bin = Some("/usr/bin/true".into());
            let old = NOW - 30_000; // fresh by TTL, but belongs to the previous owner
            let window = PersistedWindowV1 {
                used_pct: 83.,
                resets_at_ms: None,
            };
            let cache = PersistedCacheV1 {
                ag_account_tag: Some(hash_account_tag("antigravity", "A")),
                ag_switch_epoch: 1,
                antigravity: Some(PersistedAgCacheV1 {
                    updated_at_ms: old,
                    gemini_5h: Some(window.clone()),
                    gemini_7d: None,
                    third_party_5h: None,
                    third_party_7d: None,
                }),
                codex_account_tag: Some(hash_account_tag("codex", "A")),
                codex_switch_epoch: 1,
                codex: Some(PersistedCodexCacheV1 {
                    updated_at_ms: old,
                    plan_tier: CodexPlanTierCode::Unknown,
                    session_5h: Some(window),
                    weekly_7d: None,
                }),
                ..Default::default()
            };
            save_cache(&paths.cache_file, &cache).unwrap();
            fs::create_dir_all(paths.orca_usage_readings.parent().unwrap()).unwrap();
            fs::write(
                &paths.orca_usage_readings,
                json!({"series":{
                    "local|antigravity|A|gemini-5h":{"points":[[old,83]]},
                    "local|codex|A|session":{"points":[[old,83]]}
                }})
                .to_string(),
            )
            .unwrap();
            fs::create_dir_all(paths.agy_quota_snapshot.parent().unwrap()).unwrap();
            fs::write(
                &paths.agy_quota_snapshot,
                json!({
                    "updated_at":epoch_sec_to_iso(old/1000),
                    "quota":{"gemini-5h":{"used_percent":83}}
                })
                .to_string(),
            )
            .unwrap();
            fs::create_dir_all(&paths.codex_session_dirs[0]).unwrap();
            fs::write(paths.codex_session_dirs[0].join("rollout-old.jsonl"), json!({
                "timestamp":epoch_sec_to_iso(old/1000),
                "payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":83,"window_minutes":300}}}
            }).to_string()).unwrap();

            let cfg = CollectConfig {
                enable_agy: tab == Tab::Antigravity,
                enable_codex: tab == Tab::Codex,
                enable_kiro: false,
                enable_e2b: false,
                display_mode: DisplayMode::Used,
                ..Default::default()
            };
            let runner = MockRunner::new(move |program, args, _, _, _| {
                let stdout = match (program, args) {
                    ("/usr/bin/true", ["account", "list", "--json"]) => {
                        return host_reply(reply.clone());
                    }
                    ("agy", ["--version"]) => b"agy 1.1.11".to_vec(),
                    ("agy", ["-p", "/usage", ..]) if ag_live => {
                        json!({"status":"SUCCESS","command":{
                            "name":"usage","data":{"groups":[{"name":"gemini","buckets":[
                                {"id":"gemini-5h","used_percent":41}
                            ]}]}
                        }})
                        .to_string()
                        .into_bytes()
                    }
                    ("agy", ["-p", "/usage", ..]) => return Err(ProbeErrorCode::CliUnavailable),
                    _ => panic!("unexpected probe"),
                };
                Ok(ProcessOutput {
                    status_code: Some(0),
                    stdout,
                    stderr: Vec::new(),
                })
            });
            let http = MockHttp::new(|_, _| panic!("unexpected HTTP"));
            Self {
                dir,
                paths,
                cfg,
                runner,
                http,
            }
        }

        fn collect(&self, cached_only: bool) -> quota_bar_probe::model::CollectOutput {
            let cfg = CollectConfig {
                cached_only,
                ..self.cfg.clone()
            };
            let output = collect_all(
                &cfg,
                &self.paths,
                &FakeClock::new(NOW),
                &self.runner,
                &self.http,
            );
            assert_eq!(self.http.call_count(), 0);
            output
        }

        fn cache(&self) -> PersistedCacheV1 {
            load_cache(&self.paths.cache_file).unwrap()
        }

        fn assert_calls(&self, live: usize) {
            let calls = self.runner.recorded();
            assert_eq!(
                calls
                    .iter()
                    .filter(|c| c.args == ["account", "list", "--json"])
                    .count(),
                1
            );
            for arg in ["--version", "/usage"] {
                assert_eq!(
                    calls
                        .iter()
                        .filter(|c| c.program == "agy" && c.args.iter().any(|a| a == arg))
                        .count(),
                    live,
                    "{arg}"
                );
            }
            assert_eq!(calls.len(), 1 + 2 * live);
        }
    }

    #[test]
    fn test_ag_unbind_blocks_old_readings_everywhere() {
        let f = Fixture::new(Tab::Antigravity, ag_default(), false);
        assert_eq!(f.collect(false).items.antigravity.text, AG_EMPTY);
        let c = f.cache();
        assert_eq!(
            (c.ag_account_tag, c.ag_switch_epoch, c.ag_switched_at_ms),
            (None, 2, NOW)
        );
        assert!(c.antigravity.is_none());
        assert_eq!(f.collect(true).items.antigravity.text, AG_EMPTY);
        f.assert_calls(1);
    }

    #[test]
    fn test_ag_unbind_then_live_global_success_is_shown() {
        let f = Fixture::new(Tab::Antigravity, ag_default(), true);
        assert!(f.collect(false).items.antigravity.text.contains("41"));
        let c = f.cache();
        assert_eq!(c.ag_account_tag, None);
        assert_eq!(c.antigravity.unwrap().gemini_5h.unwrap().used_pct, 41.);
        f.assert_calls(1);
    }

    #[test]
    fn test_ag_selection_null_beats_stale_active_account_id() {
        let extra = json!({"activeAccountId":"A"});
        let explicit = parse_accounts(&ag_list_json(
            json!({"selectedAccountId":null}),
            extra.clone(),
        ));
        assert!(explicit.active(Tab::Antigravity).is_none());
        assert_eq!(explicit.selected_tag(Tab::Antigravity), Some(None));
        let missing = parse_accounts(&ag_list_json(json!({}), extra));
        assert_eq!(missing.active(Tab::Antigravity).unwrap().id, "A");
        assert_eq!(
            missing.selected_tag(Tab::Antigravity),
            Some(Some(hash_account_tag("antigravity", "A")))
        );
        assert_eq!(
            parse_accounts(&ag_list_json(json!({}), json!({}))).selected_tag(Tab::Antigravity),
            Some(None)
        );
    }

    #[test]
    fn test_selection_tristate_unknown_keeps_binding() {
        for reply in [
            json!({"ok":true,"result":{}}),
            ag_list_json(
                json!({"selectedAccountId":42}),
                json!({"activeAccountId":"A"}),
            ),
            ag_list_json(json!({"selectedAccountId":"--x"}), json!({})),
            ag_list_json(json!({"selectedAccountId":""}), json!({})),
            json!({"ok":false}),
        ] {
            assert_eq!(parse_accounts(&reply).selected_tag(Tab::Antigravity), None);
            let f = Fixture::new(Tab::Antigravity, reply, false);
            let before = f.cache();
            assert!(f.collect(false).items.antigravity.text.contains("83"));
            assert_eq!(f.cache(), before);
            f.assert_calls(0);
        }
    }

    #[test]
    fn test_codex_selection_tristate() {
        let payload = |runtime: Value| json!({"ok":true,"result":{"codex":{"activeAccountIdsByRuntime":runtime}}});
        let empty = payload(json!({}));
        assert_eq!(parse_accounts(&empty).selected_tag(Tab::Codex), Some(None));
        let f = Fixture::new(Tab::Codex, empty, false);
        for cached in [false, true] {
            assert_eq!(
                f.collect(cached).items.codex.text,
                format!("{ICON_CODEX} --/--")
            );
        }
        let c = f.cache();
        assert_eq!(
            (
                c.codex_account_tag,
                c.codex_switch_epoch,
                c.codex_switched_at_ms
            ),
            (None, 2, NOW)
        );
        assert!(c.codex.is_none());
        f.assert_calls(0);
        for host in [json!(null), json!("default")] {
            let list = parse_accounts(&payload(json!({"host":host})));
            assert_eq!(list.active(Tab::Codex).unwrap().id, "system");
            assert_eq!(
                list.selected_tag(Tab::Codex),
                Some(Some(hash_account_tag("codex", "system")))
            );
        }
        let invalid = payload(json!({"host":7}));
        assert_eq!(parse_accounts(&invalid).selected_tag(Tab::Codex), None);
        let f = Fixture::new(Tab::Codex, invalid, false);
        let before = f.cache();
        assert!(f.collect(false).items.codex.text.contains("83"));
        assert_eq!(f.cache(), before);
    }

    #[test]
    fn test_ag_non_local_selection_r_shows_empty_not_old_or_global() {
        let remote = ag_list_json(json!({"selectedAccountId":"R"}), json!({}));
        let f = Fixture::new(Tab::Antigravity, remote, false);
        for cached in [false, true] {
            assert_eq!(f.collect(cached).items.antigravity.text, AG_EMPTY);
        }
        let c = f.cache();
        assert_eq!(c.ag_account_tag, Some(hash_account_tag("antigravity", "R")));
        assert!(c.antigravity.is_none());
        f.assert_calls(0);
    }

    #[test]
    fn test_popover_state_hides_mismatched_owner() {
        let f = Fixture::new(Tab::Antigravity, ag_default(), false);
        let mut reply = ag_default();
        reply["result"]["codex"] = json!({"activeAccountId":"A","accounts":[{"id":"A"}]});
        let state = PopoverStateJson::new(
            Tab::Antigravity,
            &f.cfg,
            &f.cache(),
            &parse_accounts(&reply),
            NOW,
            true,
        );
        let v = serde_json::to_value(state).unwrap();
        assert_eq!(v["pools"]["antigravity"], json!([]));
        assert_eq!(v["pools"]["codex"][0]["used"], 83.);
    }

    #[test]
    fn test_cache_write_id_matches_on_disk_identity_and_is_none_when_unchanged() {
        use std::os::unix::fs::MetadataExt;
        let f = Fixture::new(Tab::Antigravity, ag_default(), true);
        let first = f.collect(false);
        assert!(first.cache_write_id.is_some());
        assert_eq!(
            first.cache_write_id,
            quota_bar_probe::cache::cache_file_identity(&f.paths.cache_file)
        );
        let first = serde_json::to_value(first).unwrap();
        let m = fs::symlink_metadata(&f.paths.cache_file).unwrap();
        let id = format!(
            "{}:{}:{}:{}:{}",
            m.dev(),
            m.ino(),
            m.mtime(),
            m.mtime_nsec(),
            m.size()
        );
        assert_eq!(first["cache_write_id"], id);
        for cached in [false, true] {
            let output = f.collect(cached);
            assert_eq!(output.cache_write_id, None);
            let wire = serde_json::to_value(output).unwrap();
            assert!(wire.get("cache_write_id").is_none());
        }
        assert_eq!(f.cache().ag_switch_epoch, 2);
    }

    #[test]
    fn test_compact_token_formatting_pricing_table_and_opencode_badge() {
        use quota_bar_probe::{
            format::{format_compact_tokens, format_opencode_item, format_session_item},
            model::ICON_OPENCODE,
            pricing::{cost, resolve_event_pricing},
            telemetry_model::{
                CompactRequestEvent, Context, OpenCodeBadgeSummary, SessionBadgeSummary,
            },
        };
        for (n, expected) in [
            (0, "0"),
            (584, "584"),
            (999, "999"),
            (1_000, "1.0k"),
            (63_300, "63.3k"),
            (200_000, "200.0k"),
            (999_950, "1.00M"),
            (999_960, "1.00M"),
            (1_050_000, "1.05M"),
            (38_560_000, "38.56M"),
            (99_995_000, "100.0M"),
            (99_995_500, "100.0M"),
            (132_600_000, "132.6M"),
            (3_120_500_000, "3,120.5M"),
        ] {
            let s = format_compact_tokens(n);
            assert_eq!(s, expected, "n={n}");
            assert!(!s.contains('B'), "never emit B suffix: {s}");
        }

        let oc_badge = format_opencode_item(
            Some(&OpenCodeBadgeSummary {
                tokens_30d: 38_560_000,
                requests_30d: 42,
                cost_30d_usd: Some(33.41),
            }),
            true,
        );
        assert_eq!(oc_badge.text, format!("{ICON_OPENCODE} 38.56M"));
        assert!(oc_badge.tooltip.contains("38.56M") && oc_badge.tooltip.contains("42"));
        assert!(oc_badge.visible);
        assert_eq!(
            format_opencode_item(None, true).text,
            format!("{ICON_OPENCODE} --")
        );

        let sess = format_session_item(
            Some(&SessionBadgeSummary {
                title: "opencode #12345678".into(),
                model: Some("gpt-6.3-astra-ultra".into()),
                cache_hit_pct: Some(80.0),
                average_tps: Some(120.0),
                estimated_cache: false,
                estimated_tps: false,
                used: Some(63_300),
                window: Some(400_000),
            }),
            true,
        );
        assert!(sess.tooltip.contains("63.3k/400.0k"));

        let mk = |model: &str, fresh: u64, cached: u64, generated: u64| CompactRequestEvent {
            provider: Tab::OpenCode,
            model: Some(model.into()),
            fresh,
            cached,
            generated,
            ..Default::default()
        };
        // gpt-6.3-astra <= 272K vs > 272K vs -fast
        let astra_std =
            resolve_event_pricing(&mk("openai/gpt-6.3-astra-ultra", 100_000, 100_000, 50_000))
                .unwrap();
        assert_eq!(astra_std.rate_key, "gpt-6.3-astra");
        assert!(
            (astra_std.cost_usd - (100_000. * 8. + 100_000. * 0.4 + 50_000. * 40.) / 1e6).abs()
                < 1e-9
        );
        let astra_long =
            resolve_event_pricing(&mk("gpt-6.3-astra-high", 200_000, 100_000, 50_000)).unwrap();
        assert_eq!(astra_long.rate_key, "gpt-6.3-astra");
        assert!(
            (astra_long.cost_usd - (200_000. * 16. + 100_000. * 0.8 + 50_000. * 60.) / 1e6).abs()
                < 1e-9
        );
        let astra_fast =
            resolve_event_pricing(&mk("gpt-6.3-astra-fast", 100_000, 100_000, 50_000)).unwrap();
        assert_eq!(astra_fast.rate_key, "gpt-6.3-astra-fast");
        assert!(
            (astra_fast.cost_usd - (100_000. * 16. + 100_000. * 0.8 + 50_000. * 80.) / 1e6).abs()
                < 1e-9
        );

        // gpt-6.2-sol <= 272K vs > 272K vs -fast
        let sol_std = resolve_event_pricing(&mk("gpt-6.2-sol", 100_000, 100_000, 50_000)).unwrap();
        assert_eq!(sol_std.rate_key, "gpt-6.2-sol");
        assert!(
            (sol_std.cost_usd - (100_000. * 2. + 100_000. * 0.1 + 50_000. * 10.) / 1e6).abs()
                < 1e-9
        );
        let sol_long = resolve_event_pricing(&mk("gpt-6.2-sol", 200_000, 100_000, 50_000)).unwrap();
        assert!(
            (sol_long.cost_usd - (200_000. * 4. + 100_000. * 0.2 + 50_000. * 15.) / 1e6).abs()
                < 1e-9
        );
        let sol_fast =
            resolve_event_pricing(&mk("gpt-6.2-sol-fast", 100_000, 100_000, 50_000)).unwrap();
        assert_eq!(sol_fast.rate_key, "gpt-6.2-sol-fast");
        assert!(
            (sol_fast.cost_usd - (100_000. * 4. + 100_000. * 0.2 + 50_000. * 20.) / 1e6).abs()
                < 1e-9
        );

        // claude-opus-5-5-*, claude-sonnet-5-5-*, gemini-3.8-flash*, gemini-3.5-flash-lite*, subq-savant-1.4, *-free
        assert_eq!(
            resolve_event_pricing(&mk("qdev::claude-opus-5-5-medium", 1_000_000, 0, 0))
                .unwrap()
                .rate_key,
            "claude-opus-5-5"
        );
        assert!((cost(&mk("claude-opus-5-5-fast", 1_000_000, 0, 0)).unwrap() - 8.0).abs() < 1e-9);
        assert!((cost(&mk("claude-sonnet-5-5-high", 1_000_000, 0, 0)).unwrap() - 2.0).abs() < 1e-9);
        assert!((cost(&mk("gemini-3.8-flash-n", 1_000_000, 0, 0)).unwrap() - 0.75).abs() < 1e-9);
        assert!(
            (cost(&mk("gemini-3.5-flash-lite-preview", 1_000_000, 0, 0)).unwrap() - 0.30).abs()
                < 1e-9
        );
        assert!(
            (cost(&mk("subq-savant-1.4", 1_000_000, 1_000_000, 1_000_000)).unwrap() - 0.61).abs()
                < 1e-9
        );
        let free_r = resolve_event_pricing(&mk("some-model-free", 1000, 0, 1000)).unwrap();
        assert_eq!(free_r.rate_key, "free");
        assert_eq!(free_r.cost_usd, 0.0);
        assert_eq!(
            resolve_event_pricing(&mk("org/model:free", 1000, 0, 1000))
                .unwrap()
                .cost_usd,
            0.0
        );
        assert!(resolve_event_pricing(&mk("gemini-flash-worker-agy", 1000, 0, 1000)).is_none());

        // direct_cost override on unknown vs known model
        let mut custom = mk("custom-unlisted", 1000, 0, 1000);
        custom.direct_cost = Some(0.42);
        let custom_r = resolve_event_pricing(&custom).unwrap();
        assert_eq!(custom_r.rate_key, "provider-direct");
        assert!((custom_r.cost_usd - 0.42).abs() < 1e-9);

        let mut known_direct = mk("gpt-6.3-astra", 1000, 0, 1000);
        known_direct.direct_cost = Some(0.99);
        let known_r = resolve_event_pricing(&known_direct).unwrap();
        assert_eq!(known_r.rate_key, "gpt-6.3-astra");
        assert!((known_r.cost_usd - 0.99).abs() < 1e-9);

        // orchestrator role routing
        let mut exec = mk("gemini-pro-orchestrator", 1_000_000, 0, 0);
        exec.context = Some(Context {
            role: Some("execution".into()),
            ..Default::default()
        });
        assert_eq!(
            resolve_event_pricing(&exec).unwrap().rate_key,
            "gemini-4-hydrogen"
        );
        let plan = mk("gemini-pro-orchestrator", 1_000_000, 0, 0);
        assert_eq!(
            resolve_event_pricing(&plan).unwrap().rate_key,
            "gemini-4-carbon"
        );
    }
}
