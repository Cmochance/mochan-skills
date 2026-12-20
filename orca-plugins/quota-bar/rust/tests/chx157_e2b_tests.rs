use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{Value, json};

use quota_bar_probe::agy_models::{load_cached_model_stats, summarize_scope};
use quota_bar_probe::cache::{PersistedCacheV1, load_cache, update_cache_locked};
use quota_bar_probe::collect_all;
use quota_bar_probe::e2b::{
    commit_e2b_snapshot, matching_cached_e2b, probe_e2b, read_and_validate_e2b_config,
};
use quota_bar_probe::format::format_e2b_item;
use quota_bar_probe::http_curl::{
    Clock, CurlHttpClient, CurlRequest, HttpClient, HttpResponse, ProcessOutput, SubprocessRunner,
};
use quota_bar_probe::model::{
    CollectConfig, DisplayMode, ICON_E2B, ProbeErrorCode, ProbePaths, ProviderTab, StatusTone,
    format_utc_yyyy_mm_dd, parse_iso8601_epoch_ms,
};
use quota_bar_probe::orca_accounts::Accounts;
use quota_bar_probe::popover_html::{PopoverStateJson, SubView, UiAction};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "quota-bar-chx157-{prefix}-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test temp dir");
    dir
}

fn test_paths(root: &Path) -> ProbePaths {
    ProbePaths {
        telemetry_snapshot_file: root.join("runtime/telemetry-snapshot-v1.json"),
        telemetry_cursors_file: root.join("runtime/telemetry-cursors-v1.json"),
        telemetry_archive_file: root.join("runtime/telemetry-archive-v1.json"),
        orca_profile_db: root.join("orca/profile-state.db"),
        orca_session_db: root.join("orca/agent-session-domain.db"),
        orca_orchestration_db: root.join("orca/orchestration.db"),
        orca_agy_sessions_dir: root.join("orca/agy-sessions"),
        agy_cli_dir: root.join("antigravity-cli"),
        kiro_sessions_dir: root.join("kiro/sessions"),
        runtime_dir: root.join("runtime"),
        orca_bin: None,
        cache_file: root.join("cache/cache-v1.json"),
        agy_quota_snapshot: root.join("antigravity-cli/cache/quota_snapshot.json"),
        orca_usage_readings: root.join("orca/orca-usage-readings.json"),
        codex_session_dirs: vec![root.join("codex/sessions")],
        codex_auth_files: vec![root.join("codex/auth.json")],
        kiro_db_path: root.join("kiro/data.sqlite3"),
        opencode_db_path: root.join("opencode/opencode.db"),
        opencode_config_path: root.join("opencode/opencode.json"),
        e2b_config_path: root.join("e2b/config.json"),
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
}

impl Clock for FakeClock {
    fn now_instant(&self) -> Instant {
        self.base_instant + Duration::from_millis(self.offset_ms.load(Ordering::SeqCst))
    }

    fn now_epoch_ms(&self) -> i64 {
        self.epoch_ms + self.offset_ms.load(Ordering::SeqCst) as i64
    }

    fn sleep(&self, d: Duration) {
        self.offset_ms
            .fetch_add(d.as_millis() as u64, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn b64url(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let b1 = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
        let b2 = if i + 2 < bytes.len() { bytes[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < bytes.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if i + 2 < bytes.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        }
        i += 3;
    }
    out
}

fn make_jwt(payload: Value) -> String {
    let hdr = b64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    let body = b64url(payload.to_string().as_bytes());
    format!("{hdr}.{body}.sig")
}

fn write_e2b_config(path: &Path, value: Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
}

struct CountingRunner {
    calls: AtomicUsize,
}

impl CountingRunner {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }
}

impl SubprocessRunner for CountingRunner {
    fn run(
        &self,
        _program: &str,
        _args: &[&str],
        _env_overrides: &[(&str, &str)],
        _stdin_bytes: Option<&[u8]>,
        _timeout: Duration,
    ) -> Result<ProcessOutput, ProbeErrorCode> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ProcessOutput {
            status_code: Some(0),
            stdout: b"{}\n__HTTP_STATUS__:200".to_vec(),
            stderr: Vec::new(),
        })
    }
}

struct FnHttp<F>(F);
fn fn_http<F>(f: F) -> FnHttp<F>
where
    F: Fn(&CurlRequest) -> Result<HttpResponse, ProbeErrorCode> + Send + Sync,
{
    FnHttp(f)
}
impl<F> HttpClient for FnHttp<F>
where
    F: Fn(&CurlRequest) -> Result<HttpResponse, ProbeErrorCode> + Send + Sync,
{
    fn send(
        &self,
        req: &CurlRequest,
        _deadline_remaining: Duration,
    ) -> Result<HttpResponse, ProbeErrorCode> {
        (self.0)(req)
    }
}

fn ok_json(v: Value) -> Result<HttpResponse, ProbeErrorCode> {
    Ok(HttpResponse {
        status: 200,
        body: v.to_string().into_bytes(),
    })
}

fn sample_me(ws_id: &str, project_id: &str) -> Value {
    json!({
        "workspaces": [{
            "id": ws_id,
            "kind": "personal",
            "capabilities": ["workspace:billing", "workspace:read"],
            "projects": [{
                "id": project_id,
                "control_plane_domain": "foxtrot-3.e2b.dev"
            }]
        }]
    })
}

fn sample_credit_grants() -> Value {
    json!({
        "ledger_balance_usd": "99.93",
        "month_to_date_usage_usd": "0.43892017491",
        "remaining_usd": "99.49107982509",
        "credit_state": "ok",
        "credit_source": "e2b",
        "grants": [{
            "kind": "signup",
            "granted_usd": "100",
            "remaining_usd": "99.93",
            "status": "active",
            "expires_at": "2027-12-01T00:00:00Z"
        }]
    })
}

fn sample_usage(today_date: &str) -> Value {
    json!({
        "grain": "day",
        "projects": [{
            "meters": [
                {
                    "meter": "vcpu_seconds",
                    "buckets": [
                        {"period_start": "2026-11-29T00:00:00Z", "quantity": "3877.55", "amount_usd": "0.05428574368"},
                        {"period_start": format!("{today_date}T00:00:00Z"), "quantity": "23725.41", "amount_usd": "0.33215580804"}
                    ]
                },
                {
                    "meter": "ram_gib_seconds",
                    "buckets": [
                        {"period_start": "2026-11-29T00:00:00Z", "quantity": "3877.55", "amount_usd": "0.01744898904"},
                        {"period_start": format!("{today_date}T00:00:00Z"), "quantity": "23725.41", "amount_usd": "0.10676436687"}
                    ]
                },
                {
                    "meter": "sandbox_count",
                    "buckets": [
                        {"period_start": "2026-11-29T00:00:00Z", "quantity": "28", "amount_usd": "0"},
                        {"period_start": format!("{today_date}T00:00:00Z"), "quantity": "210", "amount_usd": "0"}
                    ]
                }
            ]
        }]
    })
}

fn sample_invoices() -> Value {
    json!([
        {
            "id": "inv_secret_id_001",
            "created": "2026-12-01T00:00:00Z",
            "status": "paid",
            "credits_used_usd_cents": 7,
            "total_usd_cents": 0,
            "remaining_usd_cents": 0,
            "hosted_url": "https://invoice.stripe.com/secret-token-xyz",
            "pdf_url": "https://pay.stripe.com/secret-pdf-xyz"
        },
        {
            "id": "inv_secret_id_002",
            "created": "2026-12-15T00:00:00Z",
            "status": "open",
            "credits_used_usd_cents": 50,
            "total_usd_cents": 120,
            "remaining_usd_cents": 120
        },
        {
            "id": "inv_missing_field",
            "created": "2026-12-16T00:00:00Z",
            "status": "open",
            "credits_used_usd_cents": 10,
            "total_usd_cents": 20
        }
    ])
}

#[test]
fn t1_e2b_real_schema_parsing_red_threshold_invoices_and_redacted_cache() {
    let dir = make_temp_dir("t1");
    let paths = test_paths(&dir);
    let now_ms = parse_iso8601_epoch_ms("2026-12-20T04:00:00Z").unwrap();
    let clock = FakeClock::new(now_ms);
    let token = make_jwt(json!({
        "sub": "user-sub-secret-123",
        "exp": now_ms / 1000 + 3600
    }));
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "identity": {"email": "private-user@example.invalid"},
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cli_secret"},
            "tokens": {"access_token": token, "refresh_token": "rt_secret_999"},
            "last_refresh": "2026-11-29T03:40:54.077Z",
            "projectId": "proj_123456789",
            "projectDomain": "foxtrot-3.e2b.dev"
        }),
    );

    // 1. Both grants AND lots present -> must read grants only, never double-count.
    let credit_both = json!({
        "ledger_balance_usd": "99.93",
        "month_to_date_usage_usd": "0.43892017491",
        "remaining_usd": "99.49107982509",
        "credit_state": "ok",
        "grants": [{"granted_usd": "100", "status": "active", "expires_at": "2027-12-01T00:00:00Z"}],
        "lots": [{"granted_usd": "100", "status": "active", "expires_at": "2027-12-01T00:00:00Z"}]
    });
    let http = fn_http(|req| match req.url.as_str() {
        "https://workspace-api.e2b.dev/v1/me" => {
            ok_json(sample_me("ws_alpha_999", "proj_123456789"))
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_alpha_999/credit" => {
            ok_json(credit_both.clone())
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_alpha_999/usage?grain=day" => {
            ok_json(sample_usage("2026-12-20"))
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_alpha_999/invoices" => {
            ok_json(sample_invoices())
        }
        "https://api.foxtrot-3.e2b.dev/v2/sandboxes?state=running" => {
            assert!(
                req.headers
                    .iter()
                    .any(|(k, v)| k == "X-Team-ID" && v == "proj_123456789")
            );
            ok_json(json!([{"sandboxID": "sb1"}, {"sandboxID": "sb2"}]))
        }
        "https://api.foxtrot-3.e2b.dev/v2/sandboxes?state=paused" => {
            Err(ProbeErrorCode::HttpStatusFailure)
        }
        other => panic!("unexpected url: {other}"),
    });

    let cfg = CollectConfig {
        enable_agy: false,
        enable_agy_model: false,
        enable_codex: false,
        enable_kiro: false,
        enable_opencode: false,
        enable_session: false,
        enable_e2b: true,
        ..Default::default()
    };
    let runner = CountingRunner::new();
    let out = collect_all(&cfg, &paths, &clock, &runner, &http);
    assert_eq!(out.items.e2b.text, format!("{ICON_E2B} E2B $99.49"));
    assert_eq!(out.items.e2b.tone, StatusTone::Neutral);
    assert!(out.items.e2b.visible);

    let persisted_raw = fs::read_to_string(&paths.cache_file).unwrap();
    for secret in [
        "private-user@example.invalid",
        "rt_secret_999",
        "user-sub-secret-123",
        "ws_alpha_999",
        "proj_123456789",
        "invoice.stripe.com",
        "inv_secret_id_001",
    ] {
        assert!(!persisted_raw.contains(secret), "cache leaked {secret}");
    }
    let persisted = load_cache(&paths.cache_file).unwrap();
    let e2b = persisted.e2b.as_ref().unwrap();
    assert_eq!(
        e2b.total_granted_usd,
        Some(100.0),
        "grants and lots must not be summed"
    );
    assert_eq!(e2b.running_sandboxes, Some(2));
    assert_eq!(
        e2b.paused_sandboxes, None,
        "failed sandbox query must be None, never 0"
    );
    assert_eq!(e2b.daily_30d.len(), 30);
    assert_eq!(
        e2b.invoices.len(),
        2,
        "invoice missing required cents must be dropped"
    );
    assert_eq!(
        (
            e2b.invoices[0].created_date.as_str(),
            e2b.invoices[0].credits_used_cents,
            e2b.invoices[0].total_cents,
            e2b.invoices[0].remaining_cents
        ),
        ("2026-12-15", 50, 120, 120)
    );
    assert_eq!(
        (
            e2b.invoices[1].created_date.as_str(),
            e2b.invoices[1].credits_used_cents,
            e2b.invoices[1].total_cents,
            e2b.invoices[1].remaining_cents
        ),
        ("2026-12-01", 7, 0, 0)
    );

    // 2. Single-tier < $0.50 red threshold: 15%, 5%, and $0.50 MUST remain Neutral; only < $0.50 or !credit_state_ok is Danger.
    let base_snap = e2b.to_snapshot(false, None);
    let check_tone = |rem: f64, granted: Option<f64>, ok: bool| {
        let mut s = base_snap.clone();
        s.remaining_usd = Some(rem);
        s.total_granted_usd = granted;
        s.credit_state_ok = ok;
        format_e2b_item(Some(&s), true, &cfg, now_ms).tone
    };
    assert_eq!(check_tone(15.0, Some(100.0), true), StatusTone::Neutral);
    assert_eq!(check_tone(5.0, Some(100.0), true), StatusTone::Neutral);
    assert_eq!(check_tone(0.50, Some(100.0), true), StatusTone::Neutral);
    assert_eq!(check_tone(0.49, Some(100.0), true), StatusTone::Danger);
    assert_eq!(check_tone(50.0, Some(100.0), false), StatusTone::Danger);
    // Pay-as-you-go without grants stays Neutral when credit_state_ok
    let mut payg = base_snap.clone();
    payg.total_granted_usd = Some(0.0);
    payg.remaining_usd = Some(0.0);
    payg.month_to_date_usd = 0.44;
    let payg_item = format_e2b_item(Some(&payg), true, &cfg, now_ms);
    assert_eq!(payg_item.text, format!("{ICON_E2B} E2B $0.44"));
    assert_eq!(payg_item.tone, StatusTone::Neutral);

    // Used mode displays lifetime used ($0.51)
    let used_cfg = CollectConfig {
        display_mode: DisplayMode::Used,
        ..cfg.clone()
    };
    assert_eq!(
        format_e2b_item(Some(&base_snap), true, &used_cfg, now_ms).text,
        format!("{ICON_E2B} E2B $0.51")
    );

    // 3. /credit 500 degrades to error rather than misclassifying as no-grant pay-as-you-go
    let fresh_dir = make_temp_dir("t1-credit-500");
    let fresh_paths = test_paths(&fresh_dir);
    write_e2b_config(
        &fresh_paths.e2b_config_path,
        json!({
            "version": 2,
            "tokens": {"access_token": token, "refresh_token": "rt_2"},
            "projectId": "proj_123456789"
        }),
    );
    let http_500 = fn_http(|req| match req.url.as_str() {
        "https://workspace-api.e2b.dev/v1/me" => {
            ok_json(sample_me("ws_alpha_999", "proj_123456789"))
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_alpha_999/credit" => {
            Err(ProbeErrorCode::HttpStatusFailure)
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_alpha_999/usage?grain=day" => {
            ok_json(sample_usage("2026-12-20"))
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_alpha_999/invoices" => ok_json(json!([])),
        _ => ok_json(json!([])),
    });
    let out_500 = collect_all(&cfg, &fresh_paths, &clock, &runner, &http_500);
    assert_eq!(out_500.items.e2b.text, format!("{ICON_E2B} E2B --"));
    assert!(out_500.items.e2b.tooltip.contains("http_error"));

    // 4. Malformed period_start in /usage rejects safely without panic
    let http_bad_date = fn_http(|req| match req.url.as_str() {
        "https://workspace-api.e2b.dev/v1/me" => {
            ok_json(sample_me("ws_alpha_999", "proj_123456789"))
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_alpha_999/credit" => {
            ok_json(sample_credit_grants())
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_alpha_999/usage?grain=day" => {
            ok_json(json!({
                "projects": [{"meters": [{"meter": "vcpu_seconds", "buckets": [
                    {"period_start": "2026年12月", "quantity": "1", "amount_usd": "0.1"}
                ]}]}]
            }))
        }
        _ => ok_json(json!([])),
    });
    let out_bad = collect_all(&cfg, &fresh_paths, &clock, &runner, &http_bad_date);
    assert_eq!(out_bad.items.e2b.text, format!("{ICON_E2B} E2B --"));
    assert!(out_bad.items.e2b.tooltip.contains("malformed_response"));

    // 5. Legacy cache-v1.json without e2b keys loads cleanly
    let legacy: PersistedCacheV1 =
        serde_json::from_str(r#"{"schema_version":1,"antigravity":null,"codex":null,"kiro":null}"#)
            .unwrap();
    assert!(legacy.e2b.is_none());
    assert!(legacy.e2b_scope_tag.is_none());
    assert!(legacy.e2b_workspace_tag.is_none());
    assert_eq!(legacy.e2b_switch_epoch, 0);

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&fresh_dir);
}

#[test]
fn t2_scope_and_workspace_migration_isolation_and_lock_switch() {
    let dir = make_temp_dir("t2");
    let paths = test_paths(&dir);
    let now_ms = parse_iso8601_epoch_ms("2026-12-20T04:00:00Z").unwrap();
    let clock = FakeClock::new(now_ms);
    let token = make_jwt(json!({ "sub": "sub_user_a", "exp": now_ms / 1000 + 3600 }));
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "identity": {"email": "a@example.invalid"},
            "tokens": {"access_token": token, "refresh_token": "rt_a"},
            "projectId": "proj_shared"
        }),
    );

    let cfg = CollectConfig {
        enable_agy: false,
        enable_agy_model: false,
        enable_codex: false,
        enable_kiro: false,
        enable_opencode: false,
        enable_session: false,
        enable_e2b: true,
        force_refresh: true,
        ..Default::default()
    };
    let runner = CountingRunner::new();

    // Seed workspace A
    let http_ws_a = fn_http(|req| match req.url.as_str() {
        "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_A", "proj_shared")),
        "https://workspace-api.e2b.dev/v1/workspaces/ws_A/credit" => {
            ok_json(sample_credit_grants())
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_A/usage?grain=day" => {
            ok_json(sample_usage("2026-12-20"))
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_A/invoices" => ok_json(sample_invoices()),
        _ => ok_json(json!([])),
    });
    let seeded = collect_all(&cfg, &paths, &clock, &runner, &http_ws_a);
    assert_eq!(seeded.items.e2b.text, format!("{ICON_E2B} E2B $99.49"));
    let pre_migration_cache = load_cache(&paths.cache_file).unwrap();
    let ws_a_probe = probe_e2b(
        &paths,
        &pre_migration_cache,
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_ws_a,
    );

    // Migrate same account & same projectId from ws_A -> ws_B, where ws_B /usage returns 500
    let http_ws_b_500 = fn_http(|req| match req.url.as_str() {
        "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_B", "proj_shared")),
        "https://workspace-api.e2b.dev/v1/workspaces/ws_B/credit" => {
            ok_json(sample_credit_grants())
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_B/usage?grain=day" => {
            Err(ProbeErrorCode::HttpStatusFailure)
        }
        _ => ok_json(json!([])),
    });
    let migrated_out = collect_all(&cfg, &paths, &clock, &runner, &http_ws_b_500);
    assert_eq!(migrated_out.items.e2b.text, format!("{ICON_E2B} E2B --"));
    assert!(migrated_out.items.e2b.tooltip.contains("http_error"));

    // Subsequent --cached-only AND PopoverStateJson MUST still hide ws_A data!
    let cached_cfg = CollectConfig {
        force_refresh: false,
        cached_only: true,
        ..cfg.clone()
    };
    let cached_out = collect_all(&cached_cfg, &paths, &clock, &runner, &http_ws_b_500);
    assert_eq!(cached_out.items.e2b.text, format!("{ICON_E2B} E2B --"));
    let after_mig = load_cache(&paths.cache_file).unwrap();
    assert!(after_mig.e2b.is_none());
    assert!(matching_cached_e2b(&after_mig, &paths).unwrap().is_none());
    let pop = PopoverStateJson::new(
        ProviderTab::E2b,
        &cfg,
        &after_mig,
        &Accounts::default(),
        now_ms,
        true,
    )
    .with_e2b(&after_mig, &paths, None);
    assert!(pop.e2b["data"].is_null());

    // Late in-flight commit from ws_A MUST be rejected by epoch/workspace_tag!
    let late_committed = update_cache_locked(&paths.cache_file, |latest| {
        assert!(!commit_e2b_snapshot(latest, &paths, &ws_a_probe));
    })
    .unwrap();
    assert!(late_committed.e2b.is_none());

    // Multi-workspace ambiguity without projectId -> http_403 and clears cache
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "identity": {"email": "a@example.invalid"},
            "tokens": {"access_token": token, "refresh_token": "rt_a"}
        }),
    );
    let http_ambig = fn_http(|req| match req.url.as_str() {
        "https://workspace-api.e2b.dev/v1/me" => ok_json(json!({
            "workspaces": [
                {"id": "ws_1", "capabilities": ["workspace:billing"], "projects": []},
                {"id": "ws_2", "capabilities": ["workspace:billing"], "projects": []}
            ]
        })),
        _ => panic!("should stop after ambiguous /v1/me"),
    });
    let ambig_out = collect_all(&cfg, &paths, &clock, &runner, &http_ambig);
    assert_eq!(ambig_out.items.e2b.text, format!("{ICON_E2B} E2B --"));
    assert!(ambig_out.items.e2b.tooltip.contains("http_403"));

    // JWT without `sub` + identity.email -> stable scope_tag across access_token rotation
    let no_sub_t1 = make_jwt(json!({ "exp": now_ms / 1000 + 3600 }));
    let no_sub_t2 = make_jwt(json!({ "exp": now_ms / 1000 + 7200, "jti": "rotated" }));
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "identity": {"email": "  Stable@Example.INVALID "},
            "tokens": {"access_token": no_sub_t1, "refresh_token": "rt_1"},
            "projectId": "proj_1"
        }),
    );
    let tag1 = read_and_validate_e2b_config(&paths.e2b_config_path)
        .unwrap()
        .scope_tag;
    assert!(tag1.is_some());
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "identity": {"email": "stable@example.invalid"},
            "tokens": {"access_token": no_sub_t2, "refresh_token": "rt_2"},
            "projectId": "proj_1"
        }),
    );
    let tag2 = read_and_validate_e2b_config(&paths.e2b_config_path)
        .unwrap()
        .scope_tag;
    assert_eq!(tag1, tag2);

    // JWT without `sub` AND without identity.email -> scope_tag == None, renders in-memory only, never persists
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "tokens": {"access_token": no_sub_t1, "refresh_token": "rt_anon"},
            "projectId": "proj_shared"
        }),
    );
    assert!(
        read_and_validate_e2b_config(&paths.e2b_config_path)
            .unwrap()
            .scope_tag
            .is_none()
    );
    let anon_out = collect_all(&cfg, &paths, &clock, &runner, &http_ws_a);
    assert_eq!(anon_out.items.e2b.text, format!("{ICON_E2B} E2B $99.49"));
    assert!(load_cache(&paths.cache_file).unwrap().e2b.is_none());

    // Account switch while waiting on config.json.lock -> detects ScopeChanged and re-probes new account
    let expired_a = make_jwt(json!({ "sub": "sub_acct_A", "exp": now_ms / 1000 - 10 }));
    let fresh_b = make_jwt(json!({ "sub": "sub_acct_B", "exp": now_ms / 1000 + 3600 }));
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "tokens": {"access_token": expired_a, "refresh_token": "rt_A"},
            "projectId": "proj_A"
        }),
    );
    let lock_dir = PathBuf::from(format!("{}.lock", paths.e2b_config_path.display()));
    fs::create_dir(&lock_dir).unwrap();
    let cfg_path_clone = paths.e2b_config_path.clone();
    let lock_clone = lock_dir.clone();
    let fresh_b_clone = fresh_b.clone();
    let switcher = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        write_e2b_config(
            &cfg_path_clone,
            json!({
                "version": 2,
                "tokens": {"access_token": fresh_b_clone, "refresh_token": "rt_B"},
                "projectId": "proj_B"
            }),
        );
        let _ = fs::remove_dir(&lock_clone);
    });
    let seen_auth = Mutex::new(Vec::<String>::new());
    let http_switch = fn_http(|req| {
        if let Some((_, auth)) = req.headers.iter().find(|(k, _)| k == "Authorization") {
            seen_auth.lock().unwrap().push(auth.clone());
        }
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_B_new", "proj_B")),
            "https://workspace-api.e2b.dev/v1/workspaces/ws_B_new/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_B_new/usage?grain=day" => {
                ok_json(sample_usage("2026-12-20"))
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_B_new/invoices" => ok_json(json!([])),
            "https://api.e2b.dev/v2/sandboxes?state=running"
            | "https://api.e2b.dev/v2/sandboxes?state=paused" => ok_json(json!([])),
            other => panic!("unexpected url during lock switch: {other}"),
        }
    });
    let switched_out = collect_all(&cfg, &paths, &clock, &runner, &http_switch);
    switcher.join().unwrap();
    assert_eq!(
        switched_out.items.e2b.text,
        format!("{ICON_E2B} E2B $99.49")
    );
    let expected_bearer = format!("Bearer {fresh_b}");
    assert!(
        seen_auth
            .lock()
            .unwrap()
            .iter()
            .all(|h| h == &expected_bearer),
        "must only query workspace-api with Account B token after ScopeChanged"
    );

    // Logout hides cached data on --cached-only
    fs::remove_file(&paths.e2b_config_path).unwrap();
    let logged_out = collect_all(&cached_cfg, &paths, &clock, &runner, &http_switch);
    assert_eq!(logged_out.items.e2b.text, format!("{ICON_E2B} E2B --"));
    assert!(logged_out.items.e2b.tooltip.contains("auth_missing"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn t3_local_validation_zero_subprocess_401_rotation_lock_and_utc_dates() {
    let dir = make_temp_dir("t3");
    let paths = test_paths(&dir);
    let now_ms = parse_iso8601_epoch_ms("2026-12-20T04:00:00Z").unwrap();
    let clock = FakeClock::new(now_ms);
    let valid_token = make_jwt(json!({ "sub": "sub_v", "exp": now_ms / 1000 + 1800 }));

    // 1. Local dedicated validation with REAL CurlHttpClient + CountingRunner -> 0 subprocesses!
    let bad_configs = [
        json!({
            "oauth": {"token_endpoint": "https://chatgpt.com/backend-api/wham/usage"},
            "tokens": {"access_token": valid_token}
        }),
        json!({
            "oauth": {"token_endpoint": "https://evil.example/token"},
            "tokens": {"access_token": valid_token}
        }),
        json!({
            "tokens": {"access_token": valid_token},
            "projectId": "../bad"
        }),
        json!({
            "tokens": {"access_token": valid_token},
            "projectDomain": "bad..e2b.dev"
        }),
        json!({
            "tokens": {"access_token": valid_token},
            "projectDomain": "evil.com"
        }),
    ];
    for bad in bad_configs {
        write_e2b_config(&paths.e2b_config_path, bad);
        let runner = CountingRunner::new();
        let http = CurlHttpClient::new(&runner);
        let res = probe_e2b(
            &paths,
            &PersistedCacheV1::default(),
            true,
            clock.now_instant() + Duration::from_secs(10),
            &clock,
            &http,
        );
        assert_eq!(
            res.snapshot.diag,
            Some(ProbeErrorCode::UnsafeHeaderOrPayload)
        );
        assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
    }

    // 2. Unexpired token hits 401 -> forces 1 POST /oauth2/token rotation & preserves unknown keys + last_refresh
    let rotated_token = make_jwt(json!({ "sub": "sub_v", "exp": now_ms / 1000 + 7200 }));
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_1"},
            "tokens": {"access_token": valid_token, "refresh_token": "rt_old"},
            "last_refresh": "2026-11-29T03:40:54.077Z",
            "customUnknownField": {"keep": true},
            "projectId": "proj_1"
        }),
    );
    let post_count = AtomicUsize::new(0);
    let http_401 = fn_http(|req| {
        if req.method == "POST" && req.url == "https://auth.e2b.dev/oauth2/token" {
            post_count.fetch_add(1, Ordering::SeqCst);
            return ok_json(json!({
                "access_token": rotated_token,
                "refresh_token": "rt_new",
                "expires_in": 3600
            }));
        }
        let auth = req
            .headers
            .iter()
            .find(|(k, _)| k == "Authorization")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        if auth == format!("Bearer {valid_token}") {
            return Err(ProbeErrorCode::HttpUnauthorized);
        }
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_1", "proj_1")),
            "https://workspace-api.e2b.dev/v1/workspaces/ws_1/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_1/usage?grain=day" => {
                ok_json(sample_usage("2026-12-20"))
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_1/invoices" => ok_json(json!([])),
            _ => ok_json(json!([])),
        }
    });
    let res = probe_e2b(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_401,
    );
    assert_eq!(post_count.load(Ordering::SeqCst), 1);
    assert!(res.snapshot.diag.is_none());
    let written: Value =
        serde_json::from_slice(&fs::read(&paths.e2b_config_path).unwrap()).unwrap();
    assert_eq!(written["tokens"]["access_token"], rotated_token);
    assert_eq!(written["tokens"]["refresh_token"], "rt_new");
    assert_eq!(written["last_refresh"], "2026-11-29T03:40:54.077Z");
    assert_eq!(written["customUnknownField"]["keep"], true);

    // 3. Concurrent rotation before lock -> 0 POSTs, reuses new disk token
    let pre_rot = make_jwt(json!({ "sub": "sub_v", "exp": now_ms / 1000 + 1800 }));
    let peer_rot = make_jwt(json!({ "sub": "sub_v", "exp": now_ms / 1000 + 5400 }));
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_1"},
            "tokens": {"access_token": pre_rot, "refresh_token": "rt_peer_old"},
            "projectId": "proj_1"
        }),
    );
    let peer_posts = AtomicUsize::new(0);
    let http_peer = fn_http(|req| {
        if req.method == "POST" {
            peer_posts.fetch_add(1, Ordering::SeqCst);
            panic!("must not POST when disk token already rotated");
        }
        let auth = req
            .headers
            .iter()
            .find(|(k, _)| k == "Authorization")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        if auth == format!("Bearer {pre_rot}") {
            // Simulate peer process rotating config.json right as 401 returns
            write_e2b_config(
                &paths.e2b_config_path,
                json!({
                    "version": 2,
                    "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_1"},
                    "tokens": {"access_token": peer_rot, "refresh_token": "rt_peer_new"},
                    "projectId": "proj_1"
                }),
            );
            return Err(ProbeErrorCode::HttpUnauthorized);
        }
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_1", "proj_1")),
            "https://workspace-api.e2b.dev/v1/workspaces/ws_1/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_1/usage?grain=day" => {
                ok_json(sample_usage("2026-12-20"))
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_1/invoices" => ok_json(json!([])),
            _ => ok_json(json!([])),
        }
    });
    let res_peer = probe_e2b(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_peer,
    );
    assert_eq!(peer_posts.load(Ordering::SeqCst), 0);
    assert!(res_peer.snapshot.diag.is_none());

    // 4. invalid_grant (HTTP 400/401 on refresh) MUST NOT delete config.json
    let expired = make_jwt(json!({ "sub": "sub_v", "exp": now_ms / 1000 - 120 }));
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_1"},
            "tokens": {"access_token": expired, "refresh_token": "rt_bad"},
            "last_refresh": "2026-11-29T03:40:54.077Z",
            "preserveMe": 42
        }),
    );
    let http_invalid_grant = fn_http(|_| Err(ProbeErrorCode::HttpStatusFailure));
    let res_ig = probe_e2b(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_invalid_grant,
    );
    assert_eq!(res_ig.snapshot.diag, Some(ProbeErrorCode::HttpUnauthorized));
    assert!(
        paths.e2b_config_path.is_file(),
        "must never delete config.json"
    );
    let kept: Value = serde_json::from_slice(&fs::read(&paths.e2b_config_path).unwrap()).unwrap();
    assert_eq!(kept["preserveMe"], 42);
    assert_eq!(kept["last_refresh"], "2026-11-29T03:40:54.077Z");

    // 5. Live lock timeout MUST NOT remove live lock dir
    let lock_dir = PathBuf::from(format!("{}.lock", paths.e2b_config_path.display()));
    fs::create_dir(&lock_dir).unwrap();
    let res_lock = probe_e2b(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_invalid_grant,
    );
    assert_eq!(
        res_lock.snapshot.diag,
        Some(ProbeErrorCode::DeadlineExceeded)
    );
    assert!(
        lock_dir.is_dir(),
        "live lock must not be deleted on timeout"
    );
    fs::remove_dir(&lock_dir).unwrap();

    // 5b. Stale (> 30s) empty lock dir IS cleaned up automatically & acquired;
    //     read-only parent dir writeback failure returns SubprocessFailed cleanly
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let stale_dir = make_temp_dir("t3-stale-lock");
        let stale_paths = test_paths(&stale_dir);
        let expired2 = make_jwt(json!({ "sub": "sub_stale", "exp": now_ms / 1000 - 120 }));
        let fresh2 = make_jwt(json!({ "sub": "sub_stale", "exp": now_ms / 1000 + 3600 }));
        write_e2b_config(
            &stale_paths.e2b_config_path,
            json!({
                "version": 2,
                "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_s"},
                "tokens": {"access_token": expired2, "refresh_token": "rt_s"},
                "projectId": "proj_s"
            }),
        );
        let stale_lock = PathBuf::from(format!("{}.lock", stale_paths.e2b_config_path.display()));
        fs::create_dir(&stale_lock).unwrap();
        // Backdate lock mtime by 60s via libc::utimes
        let c_path = std::ffi::CString::new(stale_lock.to_str().unwrap()).unwrap();
        let old_sec = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 60) as libc::time_t;
        let times = [
            libc::timeval {
                tv_sec: old_sec,
                tv_usec: 0,
            },
            libc::timeval {
                tv_sec: old_sec,
                tv_usec: 0,
            },
        ];
        unsafe {
            assert_eq!(libc::utimes(c_path.as_ptr(), times.as_ptr()), 0);
        }
        let http_stale = fn_http(|req| {
            if req.method == "POST" {
                return ok_json(
                    json!({"access_token": fresh2, "refresh_token": "rt_s2", "expires_in": 3600}),
                );
            }
            match req.url.as_str() {
                "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_s", "proj_s")),
                "https://workspace-api.e2b.dev/v1/workspaces/ws_s/credit" => {
                    ok_json(sample_credit_grants())
                }
                "https://workspace-api.e2b.dev/v1/workspaces/ws_s/usage?grain=day" => {
                    ok_json(sample_usage("2026-12-20"))
                }
                _ => ok_json(json!([])),
            }
        });
        let res_stale = probe_e2b(
            &stale_paths,
            &PersistedCacheV1::default(),
            true,
            clock.now_instant() + Duration::from_secs(10),
            &clock,
            &http_stale,
        );
        assert!(res_stale.snapshot.diag.is_none());
        assert!(
            !stale_lock.exists(),
            "owned dir lock must be released on Drop"
        );

        // Read-only parent directory causes writeback failure without panic or leak
        write_e2b_config(
            &stale_paths.e2b_config_path,
            json!({
                "version": 2,
                "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_s"},
                "tokens": {"access_token": expired2, "refresh_token": "rt_s"},
                "projectId": "proj_s"
            }),
        );
        let parent = stale_paths.e2b_config_path.parent().unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o500)).unwrap();
        let res_ro = probe_e2b(
            &stale_paths,
            &PersistedCacheV1::default(),
            true,
            clock.now_instant() + Duration::from_secs(10),
            &clock,
            &http_stale,
        );
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(res_ro.snapshot.diag, Some(ProbeErrorCode::SubprocessFailed));
        let _ = fs::remove_dir_all(&stale_dir);
    }

    // 6. format_utc_yyyy_mm_dd leap day / common year / year boundary
    assert_eq!(
        format_utc_yyyy_mm_dd(parse_iso8601_epoch_ms("2024-02-29T12:34:56Z").unwrap()),
        "2024-02-29"
    );
    assert_eq!(
        format_utc_yyyy_mm_dd(parse_iso8601_epoch_ms("2025-02-28T23:59:59Z").unwrap()),
        "2025-02-28"
    );
    assert_eq!(
        format_utc_yyyy_mm_dd(parse_iso8601_epoch_ms("2025-03-01T00:00:00Z").unwrap()),
        "2025-03-01"
    );
    assert_eq!(
        format_utc_yyyy_mm_dd(parse_iso8601_epoch_ms("2026-12-31T23:59:59Z").unwrap()),
        "2026-12-31"
    );
    assert_eq!(
        format_utc_yyyy_mm_dd(parse_iso8601_epoch_ms("2027-01-01T00:00:00Z").unwrap()),
        "2027-01-01"
    );

    let _ = fs::remove_dir_all(&dir);
}

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn encode_len_field(field_num: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_varint((field_num << 3) | 2, &mut out);
    encode_varint(payload.len() as u64, &mut out);
    out.extend_from_slice(payload);
    out
}

fn write_agy_model_db(db_path: &Path, models: &[&str]) {
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS gen_metadata(idx INTEGER PRIMARY KEY AUTOINCREMENT, data BLOB);",
    )
    .unwrap();
    for m in models {
        let chat = encode_len_field(19, m.as_bytes());
        let gen_msg = encode_len_field(1, &chat);
        conn.execute("INSERT INTO gen_metadata(data) VALUES(?1)", [gen_msg])
            .unwrap();
    }
}

#[test]
fn t4_default_hides_ag_model_tag_while_scanning_models_and_login_action_gate() {
    let default_cfg = CollectConfig::default();
    assert!(
        !default_cfg.enable_agy_model,
        "showAntigravityModelTag default must be false"
    );
    assert!(default_cfg.enable_e2b, "showE2b default must be true");

    let dir = make_temp_dir("t4");
    let paths = test_paths(&dir);
    let now_ms = parse_iso8601_epoch_ms("2026-12-20T04:00:00Z").unwrap();
    let clock = FakeClock::new(now_ms);
    write_agy_model_db(
        &paths.agy_cli_dir.join("conversations/c1.db"),
        &["gemini-4-neon", "gemini-4-neon-s"],
    );

    let cfg = CollectConfig {
        enable_agy: true,
        enable_agy_model: false,
        enable_codex: false,
        enable_kiro: false,
        enable_opencode: false,
        enable_session: false,
        enable_e2b: false,
        ..Default::default()
    };
    let runner = CountingRunner::new();
    let http = fn_http(|_| Err(ProbeErrorCode::HttpStatusFailure));
    let out = collect_all(&cfg, &paths, &clock, &runner, &http);
    assert!(!out.items.antigravity.text.contains("neon"));
    assert!(out.ag_model_badge.is_none());

    let stats = load_cached_model_stats(&paths).expect("model stats must still be scanned");
    let summary = summarize_scope(&stats, quota_bar_probe::agy_models::LOCAL_CLI_ACCOUNT_TAG);
    assert_eq!(summary.total, 2);

    // Turning enable_agy_model back on in --cached-only restores the badge immediately
    let cached_with_tag = CollectConfig {
        enable_agy_model: true,
        cached_only: true,
        ..cfg
    };
    let out_shown = collect_all(&cached_with_tag, &paths, &clock, &runner, &http);
    assert!(
        out_shown.items.antigravity.text.contains("neon-s"),
        "got: {}",
        out_shown.items.antigravity.text
    );

    // UiAction::Login gate for E2B
    let login_e2b = UiAction::Login {
        provider: ProviderTab::E2b,
    };
    assert!(login_e2b.allowed(ProviderTab::E2b, SubView::Quota));
    assert!(!login_e2b.allowed(ProviderTab::Codex, SubView::Quota));
    assert!(!login_e2b.allowed(ProviderTab::Antigravity, SubView::Quota));
    assert!(!login_e2b.allowed(ProviderTab::E2b, SubView::Analytics));
    let select_e2b = UiAction::Select {
        provider: ProviderTab::E2b,
        id: "any".into(),
    };
    assert!(!select_e2b.allowed(ProviderTab::E2b, SubView::Quota));

    let _ = fs::remove_dir_all(&dir);
}
