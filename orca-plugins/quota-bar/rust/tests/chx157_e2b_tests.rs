use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{Value, json};

use quota_bar_probe::agy_models::{
    AgModelSelectionV1, load_cached_model_stats, sha256_hex_32, summarize_scope,
};
use quota_bar_probe::cache::{PersistedCacheV1, load_cache, update_cache_locked};
use quota_bar_probe::cli::collect_all_with_display_asleep;
use quota_bar_probe::collect_all;
use quota_bar_probe::e2b::{
    E2B_ACTIVE_CACHE_TTL_MS, E2B_IDLE_CACHE_TTL_MS, commit_e2b_snapshot,
    e2b_effective_cache_ttl_ms, matching_cached_e2b, probe_e2b, probe_e2b_with_before_rename_hook,
    probe_e2b_with_env, read_and_validate_e2b_config,
};
use quota_bar_probe::format::format_e2b_item;
use quota_bar_probe::http_curl::{
    Clock, CurlHttpClient, CurlRequest, HttpClient, HttpResponse, ProcessOutput, SubprocessRunner,
};
use quota_bar_probe::model::{
    CollectConfig, DisplayMode, ICON_E2B, ProbeErrorCode, ProbePaths, ProviderTab, StatusTone,
    format_utc_yyyy_mm_dd, hash_account_tag, parse_iso8601_epoch_ms,
};
use quota_bar_probe::orca_accounts::{Accounts, Host, Row, select_orca_account};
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
    assert_eq!(out.items.e2b.text, format!("{ICON_E2B} $99.49"));
    assert!(out.items.e2b.tooltip.starts_with("E2B "));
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
    assert_eq!(payg_item.text, format!("{ICON_E2B} $0.44"));
    assert_eq!(payg_item.tone, StatusTone::Neutral);

    // Used mode displays lifetime used ($0.51)
    let used_cfg = CollectConfig {
        display_mode: DisplayMode::Used,
        ..cfg.clone()
    };
    assert_eq!(
        format_e2b_item(Some(&base_snap), true, &used_cfg, now_ms).text,
        format!("{ICON_E2B} $0.51")
    );

    // Stale badge appends exactly one `*` right after the USD amount
    let mut stale_snap = base_snap.clone();
    stale_snap.stale = true;
    assert_eq!(
        format_e2b_item(Some(&stale_snap), true, &cfg, now_ms).text,
        format!("{ICON_E2B} $99.49*")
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
    assert_eq!(out_500.items.e2b.text, format!("{ICON_E2B} --"));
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
    assert_eq!(out_bad.items.e2b.text, format!("{ICON_E2B} --"));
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
    assert_eq!(seeded.items.e2b.text, format!("{ICON_E2B} $99.49"));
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
    assert_eq!(migrated_out.items.e2b.text, format!("{ICON_E2B} --"));
    assert!(migrated_out.items.e2b.tooltip.contains("http_error"));

    // Subsequent --cached-only AND PopoverStateJson MUST still hide ws_A data!
    let cached_cfg = CollectConfig {
        force_refresh: false,
        cached_only: true,
        ..cfg.clone()
    };
    let cached_out = collect_all(&cached_cfg, &paths, &clock, &runner, &http_ws_b_500);
    assert_eq!(cached_out.items.e2b.text, format!("{ICON_E2B} --"));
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
    assert_eq!(ambig_out.items.e2b.text, format!("{ICON_E2B} --"));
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
    assert_eq!(anon_out.items.e2b.text, format!("{ICON_E2B} $99.49"));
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
    assert_eq!(switched_out.items.e2b.text, format!("{ICON_E2B} $99.49"));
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
    assert_eq!(logged_out.items.e2b.text, format!("{ICON_E2B} --"));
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
        ..cfg.clone()
    };
    let out_shown = collect_all(&cached_with_tag, &paths, &clock, &runner, &http);
    assert!(
        out_shown.items.antigravity.text.contains("neon-s"),
        "got: {}",
        out_shown.items.antigravity.text
    );

    // B4-1: --models-only with enable_agy=true, enable_agy_model=false MUST still scan newly appended records without badge suffix
    write_agy_model_db(
        &paths.agy_cli_dir.join("conversations/c1.db"),
        &["gemini-4-carbon"],
    );
    let models_only_cfg = CollectConfig {
        models_only: true,
        ..cfg.clone()
    };
    let out_models = collect_all(&models_only_cfg, &paths, &clock, &runner, &http);
    assert!(
        !out_models.items.antigravity.text.contains("carbon"),
        "status bar must hide suffix when enable_agy_model is false"
    );
    let stats_after = load_cached_model_stats(&paths).expect("stats after models_only");
    let summary_after = summarize_scope(
        &stats_after,
        quota_bar_probe::agy_models::LOCAL_CLI_ACCOUNT_TAG,
    );
    assert_eq!(summary_after.total, 3, "models_only must scan new record");

    // B4-2: select_orca_account with enable_agy=true, enable_agy_model=false MUST scan & attribute new session to new account
    let mut paths_sel = paths.clone();
    paths_sel.orca_bin = Some(PathBuf::from("/usr/bin/true"));
    let sid = "sess-acc-b";
    let slot_db = paths_sel
        .orca_agy_sessions_dir
        .join(sha256_hex_32(sid.as_bytes()))
        .join("conversations/s1.db");
    write_agy_model_db(&slot_db, &["gemini-4-neon-s"]);
    fs::create_dir_all(paths_sel.orca_session_db.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(&paths_sel.orca_session_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS agent_session_records(session_id TEXT PRIMARY KEY, record_json TEXT);",
        )
        .unwrap();
        let rec = json!({"provider":"antigravity","launchedAccount":{"accountId":"acct_B"}});
        conn.execute(
            "INSERT OR REPLACE INTO agent_session_records VALUES(?1, ?2)",
            (sid, rec.to_string()),
        )
        .unwrap();
    }
    struct SelectRunner;
    impl SubprocessRunner for SelectRunner {
        fn run(
            &self,
            _program: &str,
            args: &[&str],
            _: &[(&str, &str)],
            _: Option<&[u8]>,
            _: Duration,
        ) -> Result<ProcessOutput, ProbeErrorCode> {
            let out = if args.starts_with(&["account", "select"]) {
                json!({"ok": true})
            } else if args.starts_with(&["account", "list"]) {
                json!({
                    "ok": true,
                    "result": {
                        "antigravity": {
                            "selectedAccountId": "acct_B",
                            "accounts": [{"id": "acct_B", "displayName": "Account B"}]
                        },
                        "rateLimits": {}
                    }
                })
            } else {
                return Err(ProbeErrorCode::CliUnavailable);
            };
            Ok(ProcessOutput {
                status_code: Some(0),
                stdout: out.to_string().into_bytes(),
                stderr: Vec::new(),
            })
        }
    }
    let select_runner = SelectRunner;
    let host = Host {
        paths: &paths_sel,
        cfg: &cfg,
        clock: &clock,
        runner: &select_runner,
        http: &http,
    };
    let accounts = Accounts {
        rows: vec![Row {
            id: "acct_B".to_owned(),
            provider: ProviderTab::Antigravity,
            active: false,
            label: "Account B".to_owned(),
            global_matches: false,
            home: None,
            ag: None,
            codex: None,
        }],
        selection: vec![],
    };
    select_orca_account(&host, &accounts, ProviderTab::Antigravity, "acct_B")
        .expect("select_orca_account must succeed");
    let stats_sel = load_cached_model_stats(&paths_sel).expect("stats after select");
    let new_tag = hash_account_tag("antigravity", "acct_B");
    assert_eq!(stats_sel.selection, AgModelSelectionV1::Bound(new_tag));
    assert_eq!(summarize_scope(&stats_sel, new_tag).total, 1);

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

fn has_tmp_files(dir: &Path) -> bool {
    fs::read_dir(dir).ok().is_some_and(|it| {
        it.flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
    })
}

#[test]
fn t6_oauth_refresh_protects_post_and_temp_sync_windows_and_enforces_size_cap() {
    let dir = make_temp_dir("t6");
    let paths = test_paths(&dir);
    let now_ms = parse_iso8601_epoch_ms("2026-12-20T04:00:00Z").unwrap();
    let clock = FakeClock::new(now_ms);
    let exp_old = now_ms / 1000 - 120;
    let exp_fresh = now_ms / 1000 + 3600;
    let tok_a_old = make_jwt(json!({ "sub": "sub_A", "exp": exp_old }));
    let tok_a_rot = make_jwt(json!({ "sub": "sub_A", "exp": exp_fresh, "jti": "rot_a" }));
    let tok_a_peer = make_jwt(json!({ "sub": "sub_A", "exp": exp_fresh, "jti": "peer_a" }));
    let tok_b_new = make_jwt(json!({ "sub": "sub_B", "exp": exp_fresh, "jti": "acct_b" }));
    let tok_anon_1 = make_jwt(json!({ "exp": exp_old, "jti": "anon_1" }));
    let tok_anon_2 = make_jwt(json!({ "exp": exp_fresh, "jti": "anon_2" }));

    // 1a. POST window: account switch A -> B must NOT overwrite B and must re-probe as B
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
            "tokens": {"access_token": tok_a_old, "refresh_token": "rt_a"},
            "projectId": "proj_A"
        }),
    );
    let http_post_switch = fn_http(|req| {
        if req.method == "POST" {
            write_e2b_config(
                &paths.e2b_config_path,
                json!({
                    "version": 2,
                    "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_b"},
                    "tokens": {"access_token": tok_b_new, "refresh_token": "rt_b"},
                    "projectId": "proj_B"
                }),
            );
            return ok_json(json!({"access_token": tok_a_rot, "refresh_token": "rt_a2"}));
        }
        let is_b = req
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == &format!("Bearer {tok_b_new}"));
        assert!(is_b, "POST window switch: must query with account B token");
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_B", "proj_B")),
            "https://workspace-api.e2b.dev/v1/workspaces/ws_B/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_B/usage?grain=day" => {
                ok_json(sample_usage("2026-12-20"))
            }
            _ => ok_json(json!([])),
        }
    });
    let res = probe_e2b(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_post_switch,
    );
    assert!(
        res.snapshot.diag.is_none(),
        "POST window switch must succeed"
    );
    let cfg_disk = read_and_validate_e2b_config(&paths.e2b_config_path).unwrap();
    assert_eq!(cfg_disk.project_id.as_deref(), Some("proj_B"));
    assert!(
        cfg_disk.access_token == tok_b_new,
        "POST window switch must preserve B token"
    );

    // 1b. POST window: logout (delete file) -> AuthMissing, file NOT recreated
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
            "tokens": {"access_token": tok_a_old, "refresh_token": "rt_a"},
            "projectId": "proj_A"
        }),
    );
    let http_post_logout = fn_http(|req| {
        if req.method == "POST" {
            fs::remove_file(&paths.e2b_config_path).unwrap();
            return ok_json(json!({"access_token": tok_a_rot, "refresh_token": "rt_a2"}));
        }
        panic!("must not continue after POST logout");
    });
    let res_logout = probe_e2b(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_post_logout,
    );
    assert_eq!(res_logout.snapshot.diag, Some(ProbeErrorCode::AuthMissing));
    assert!(
        !paths.e2b_config_path.exists(),
        "POST logout must not recreate config"
    );

    // 1c. POST window: same-account concurrent rotation -> preserve peer token and use it
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
            "tokens": {"access_token": tok_a_old, "refresh_token": "rt_a"},
            "projectId": "proj_A"
        }),
    );
    let http_post_peer = fn_http(|req| {
        if req.method == "POST" {
            write_e2b_config(
                &paths.e2b_config_path,
                json!({
                    "version": 2,
                    "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
                    "tokens": {"access_token": tok_a_peer, "refresh_token": "rt_peer"},
                    "projectId": "proj_A"
                }),
            );
            return ok_json(json!({"access_token": tok_a_rot, "refresh_token": "rt_a2"}));
        }
        let is_peer = req
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == &format!("Bearer {tok_a_peer}"));
        assert!(is_peer, "POST peer rotation must use peer token");
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_A", "proj_A")),
            "https://workspace-api.e2b.dev/v1/workspaces/ws_A/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_A/usage?grain=day" => {
                ok_json(sample_usage("2026-12-20"))
            }
            _ => ok_json(json!([])),
        }
    });
    let res_peer = probe_e2b(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_post_peer,
    );
    assert!(res_peer.snapshot.diag.is_none());
    assert!(
        read_and_validate_e2b_config(&paths.e2b_config_path)
            .unwrap()
            .access_token
            == tok_a_peer
    );

    // 1d. POST window: unattributed (scope_tag == None) token swap -> ScopeChanged restart from /v1/me
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_anon"},
            "tokens": {"access_token": tok_anon_1, "refresh_token": "rt_anon_1"},
            "projectId": "proj_A"
        }),
    );
    let me_calls_anon = AtomicUsize::new(0);
    let http_post_anon = fn_http(|req| {
        if req.method == "POST" {
            write_e2b_config(
                &paths.e2b_config_path,
                json!({
                    "version": 2,
                    "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_anon"},
                    "tokens": {"access_token": tok_anon_2, "refresh_token": "rt_anon_2"},
                    "projectId": "proj_A"
                }),
            );
            return ok_json(json!({"access_token": tok_a_rot, "refresh_token": "rt_a2"}));
        }
        let is_anon2 = req
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == &format!("Bearer {tok_anon_2}"));
        assert!(
            is_anon2,
            "unattributed swap must restart with new anon token"
        );
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => {
                me_calls_anon.fetch_add(1, Ordering::SeqCst);
                ok_json(sample_me("ws_A", "proj_A"))
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_A/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_A/usage?grain=day" => {
                ok_json(sample_usage("2026-12-20"))
            }
            _ => ok_json(json!([])),
        }
    });
    let res_anon = probe_e2b(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_post_anon,
    );
    assert!(res_anon.snapshot.diag.is_none());
    assert_eq!(me_calls_anon.load(Ordering::SeqCst), 1);

    // 2. before_rename window (4 scenarios): delete, switch A->B, peer rotate, unknown field change
    let parent_dir = paths.e2b_config_path.parent().unwrap();
    let http_br_ok = fn_http(|req| {
        if req.method == "POST" {
            return ok_json(json!({"access_token": tok_a_rot, "refresh_token": "rt_a2"}));
        }
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => {
                let is_b = req
                    .headers
                    .iter()
                    .any(|(k, v)| k == "Authorization" && v == &format!("Bearer {tok_b_new}"));
                if is_b {
                    ok_json(sample_me("ws_B", "proj_B"))
                } else {
                    ok_json(sample_me("ws_A", "proj_A"))
                }
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_B/credit"
            | "https://workspace-api.e2b.dev/v1/workspaces/ws_A/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_B/usage?grain=day"
            | "https://workspace-api.e2b.dev/v1/workspaces/ws_A/usage?grain=day" => {
                ok_json(sample_usage("2026-12-20"))
            }
            _ => ok_json(json!([])),
        }
    });

    // 2a. Delete before rename
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
            "tokens": {"access_token": tok_a_old, "refresh_token": "rt_a"},
            "projectId": "proj_A"
        }),
    );
    let r_del = probe_e2b_with_before_rename_hook(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_br_ok,
        || {
            let _ = fs::remove_file(&paths.e2b_config_path);
        },
    );
    assert_eq!(r_del.snapshot.diag, Some(ProbeErrorCode::AuthMissing));
    assert!(!paths.e2b_config_path.exists());
    assert!(!has_tmp_files(parent_dir));

    // 2b. Switch A->B before rename
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
            "tokens": {"access_token": tok_a_old, "refresh_token": "rt_a"},
            "projectId": "proj_A"
        }),
    );
    let r_sw = probe_e2b_with_before_rename_hook(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_br_ok,
        || {
            write_e2b_config(
                &paths.e2b_config_path,
                json!({
                    "version": 2,
                    "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_b"},
                    "tokens": {"access_token": tok_b_new, "refresh_token": "rt_b"},
                    "projectId": "proj_B"
                }),
            );
        },
    );
    assert!(r_sw.snapshot.diag.is_none());
    let sw_cfg = read_and_validate_e2b_config(&paths.e2b_config_path).unwrap();
    assert_eq!(sw_cfg.project_id.as_deref(), Some("proj_B"));
    assert!(sw_cfg.access_token == tok_b_new);
    assert!(!has_tmp_files(parent_dir));

    // 2c. Same-account peer rotation before rename
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
            "tokens": {"access_token": tok_a_old, "refresh_token": "rt_a"},
            "projectId": "proj_A"
        }),
    );
    let r_pr = probe_e2b_with_before_rename_hook(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_br_ok,
        || {
            write_e2b_config(
                &paths.e2b_config_path,
                json!({
                    "version": 2,
                    "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
                    "tokens": {"access_token": tok_a_peer, "refresh_token": "rt_peer"},
                    "projectId": "proj_A"
                }),
            );
        },
    );
    assert!(r_pr.snapshot.diag.is_none());
    assert!(
        read_and_validate_e2b_config(&paths.e2b_config_path)
            .unwrap()
            .access_token
            == tok_a_peer
    );
    assert!(!has_tmp_files(parent_dir));

    // 2d. Unknown field mutated before rename -> SubprocessFailed, unknown field preserved, no .tmp left
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
            "tokens": {"access_token": tok_a_old, "refresh_token": "rt_a"},
            "projectId": "proj_A",
            "extraField": "v1"
        }),
    );
    let r_unk = probe_e2b_with_before_rename_hook(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_br_ok,
        || {
            write_e2b_config(
                &paths.e2b_config_path,
                json!({
                    "version": 2,
                    "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
                    "tokens": {"access_token": tok_a_old, "refresh_token": "rt_a"},
                    "projectId": "proj_A",
                    "extraField": "v2"
                }),
            );
        },
    );
    assert_eq!(r_unk.snapshot.diag, Some(ProbeErrorCode::SubprocessFailed));
    let unk_json: Value =
        serde_json::from_slice(&fs::read(&paths.e2b_config_path).unwrap()).unwrap();
    assert_eq!(unk_json["extraField"], "v2");
    assert!(!has_tmp_files(parent_dir));

    // 3. Compact encoding near 64 KiB + pre-write size-cap rejection
    let arr_padding: Vec<u64> = (0..6000).collect();
    let pretty_big = serde_json::to_vec_pretty(&json!({
        "version": 2,
        "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
        "tokens": {"access_token": tok_a_old, "refresh_token": "rt_a"},
        "projectId": "proj_A",
        "pad": arr_padding
    }))
    .unwrap();
    assert!(
        pretty_big.len() > 55_000 && pretty_big.len() <= 64 * 1024,
        "fixture must sit near 64 KiB when pretty-formatted"
    );
    fs::write(&paths.e2b_config_path, &pretty_big).unwrap();
    let big_new_tok =
        make_jwt(json!({ "sub": "sub_A", "exp": exp_fresh, "pad": "x".repeat(4000) }));
    let http_compact = fn_http(|req| {
        if req.method == "POST" {
            return ok_json(json!({"access_token": big_new_tok, "refresh_token": "rt_big"}));
        }
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_A", "proj_A")),
            "https://workspace-api.e2b.dev/v1/workspaces/ws_A/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_A/usage?grain=day" => {
                ok_json(sample_usage("2026-12-20"))
            }
            _ => ok_json(json!([])),
        }
    });
    let r_compact = probe_e2b(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_compact,
    );
    assert!(
        r_compact.snapshot.diag.is_none(),
        "compact encoding must fit under 64 KiB"
    );
    let written_compact = fs::read(&paths.e2b_config_path).unwrap();
    assert!(written_compact.len() <= 64 * 1024);
    assert!(read_and_validate_e2b_config(&paths.e2b_config_path).is_ok());

    // Pre-write > 64 KiB compact overflow rejected cleanly without mutating original file
    let near_compact = serde_json::to_vec(&json!({
        "version": 2,
        "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
        "tokens": {"access_token": tok_a_old, "refresh_token": "rt_a"},
        "projectId": "proj_A",
        "blob": "a".repeat(63_000)
    }))
    .unwrap();
    assert!(near_compact.len() <= 64 * 1024);
    fs::write(&paths.e2b_config_path, &near_compact).unwrap();
    let r_over = probe_e2b(
        &paths,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_compact,
    );
    assert_eq!(r_over.snapshot.diag, Some(ProbeErrorCode::SubprocessFailed));
    assert_eq!(fs::read(&paths.e2b_config_path).unwrap(), near_compact);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn t7_account_switch_failure_exposes_diag_and_unattributed_config_purges_old_cache() {
    let dir = make_temp_dir("t7");
    let paths = test_paths(&dir);
    let now_ms = parse_iso8601_epoch_ms("2026-12-20T04:00:00Z").unwrap();
    let clock = FakeClock::new(now_ms);
    let tok_a = make_jwt(json!({ "sub": "sub_t7_A", "exp": now_ms / 1000 + 3600 }));
    let tok_b = make_jwt(json!({ "sub": "sub_t7_B", "exp": now_ms / 1000 + 3600 }));
    let tok_anon = make_jwt(json!({ "exp": now_ms / 1000 + 3600 }));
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

    // Seed account A cache
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
            "tokens": {"access_token": tok_a, "refresh_token": "rt_a"},
            "projectId": "proj_A"
        }),
    );
    let http_a = fn_http(|req| match req.url.as_str() {
        "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_A", "proj_A")),
        "https://workspace-api.e2b.dev/v1/workspaces/ws_A/credit" => {
            ok_json(sample_credit_grants())
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_A/usage?grain=day" => {
            ok_json(sample_usage("2026-12-20"))
        }
        _ => ok_json(json!([])),
    });
    let seeded = collect_all(&cfg, &paths, &clock, &runner, &http_a);
    assert_eq!(seeded.items.e2b.text, format!("{ICON_E2B} $99.49"));

    // Switch to account B: both /v1/me and POST return 401 -> tooltip MUST include http_401
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_b"},
            "tokens": {"access_token": tok_b, "refresh_token": "rt_b"},
            "projectId": "proj_B"
        }),
    );
    let http_401 = fn_http(|_| Err(ProbeErrorCode::HttpUnauthorized));
    let out_401 = collect_all(&cfg, &paths, &clock, &runner, &http_401);
    assert_eq!(out_401.items.e2b.text, format!("{ICON_E2B} --"));
    assert!(
        out_401.items.e2b.tooltip.contains("http_401"),
        "expected http_401 in tooltip, got: {}",
        out_401.items.e2b.tooltip
    );

    // Account B returns 500 -> tooltip MUST include http_error
    let http_500 = fn_http(|_| Err(ProbeErrorCode::HttpStatusFailure));
    let out_500 = collect_all(&cfg, &paths, &clock, &runner, &http_500);
    assert_eq!(out_500.items.e2b.text, format!("{ICON_E2B} --"));
    assert!(
        out_500.items.e2b.tooltip.contains("http_error"),
        "expected http_error in tooltip, got: {}",
        out_500.items.e2b.tooltip
    );

    // Switch to unattributed config (scope_tag == None) -> renders live balance AND purges old persisted cache!
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "tokens": {"access_token": tok_anon, "refresh_token": "rt_anon"},
            "projectId": "proj_A"
        }),
    );
    let out_anon = collect_all(&cfg, &paths, &clock, &runner, &http_a);
    assert_eq!(out_anon.items.e2b.text, format!("{ICON_E2B} $99.49"));
    let purged = load_cache(&paths.cache_file).unwrap();
    assert!(purged.e2b.is_none());
    assert!(purged.e2b_scope_tag.is_none());
    assert!(purged.e2b_workspace_tag.is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn t8_concurrent_same_slot_migration_and_scope_changed_epoch_reload() {
    use std::sync::{Arc, Barrier};

    let dir = make_temp_dir("t8");
    let paths = test_paths(&dir);
    let now_ms = parse_iso8601_epoch_ms("2026-12-20T04:00:00Z").unwrap();
    let clock = FakeClock::new(now_ms);
    let tok_a = make_jwt(json!({ "sub": "sub_t8_A", "exp": now_ms / 1000 + 3600 }));
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "tokens": {"access_token": tok_a, "refresh_token": "rt_a"},
            "projectId": "proj_1"
        }),
    );

    // 1. Two probes start from same empty initial (epoch 0):
    //    Probe 1 finishes /v1/me & advances epoch 0->1, then fails /credit (500);
    //    Probe 2 enters slot sync after Probe 1, adopts epoch 1, and commits successfully.
    let initial = PersistedCacheV1::default();
    let sync1 = Arc::new(Barrier::new(2));
    let sync2 = Arc::new(Barrier::new(2));

    let s1_a = sync1.clone();
    let s2_a = sync2.clone();
    let http_p1 = fn_http(move |req| match req.url.as_str() {
        "https://workspace-api.e2b.dev/v1/me" => {
            s1_a.wait();
            ok_json(sample_me("ws_1", "proj_1"))
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_1/credit" => {
            s2_a.wait();
            Err(ProbeErrorCode::HttpStatusFailure)
        }
        _ => ok_json(json!([])),
    });

    let s1_b = sync1.clone();
    let s2_b = sync2.clone();
    let http_p2 = fn_http(move |req| match req.url.as_str() {
        "https://workspace-api.e2b.dev/v1/me" => {
            s1_b.wait();
            s2_b.wait();
            ok_json(sample_me("ws_1", "proj_1"))
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_1/credit" => {
            ok_json(sample_credit_grants())
        }
        "https://workspace-api.e2b.dev/v1/workspaces/ws_1/usage?grain=day" => {
            ok_json(sample_usage("2026-12-20"))
        }
        _ => ok_json(json!([])),
    });

    let (r1, r2) = std::thread::scope(|sc| {
        let p1 = sc.spawn(|| {
            probe_e2b(
                &paths,
                &initial,
                true,
                clock.now_instant() + Duration::from_secs(10),
                &clock,
                &http_p1,
            )
        });
        let p2 = sc.spawn(|| {
            probe_e2b(
                &paths,
                &initial,
                true,
                clock.now_instant() + Duration::from_secs(10),
                &clock,
                &http_p2,
            )
        });
        (p1.join().unwrap(), p2.join().unwrap())
    });
    assert_eq!(r1.snapshot.diag, Some(ProbeErrorCode::HttpStatusFailure));
    assert!(r2.snapshot.diag.is_none());
    let mut committed = false;
    let saved = update_cache_locked(&paths.cache_file, |latest| {
        committed = commit_e2b_snapshot(latest, &paths, &r2);
    })
    .unwrap();
    assert!(committed, "probe 2 must adopt companion epoch and commit");
    assert_eq!(
        saved
            .e2b
            .as_ref()
            .and_then(|e| e.remaining_usd)
            .map(|v| format!("{v:.2}")),
        Some("99.49".to_owned())
    );

    // 2. ScopeChanged restart reloads disk epoch (advanced from 0 -> 3) and commits at epoch 4
    let dir2 = make_temp_dir("t8-reload");
    let paths2 = test_paths(&dir2);
    let exp_old = now_ms / 1000 - 120;
    let tok_old_a = make_jwt(json!({ "sub": "sub_reload_A", "exp": exp_old }));
    let tok_new_b = make_jwt(json!({ "sub": "sub_reload_B", "exp": now_ms / 1000 + 3600 }));
    write_e2b_config(
        &paths2.e2b_config_path,
        json!({
            "version": 2,
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
            "tokens": {"access_token": tok_old_a, "refresh_token": "rt_a"},
            "projectId": "proj_A"
        }),
    );
    let http_reload = fn_http(|req| {
        if req.method == "POST" {
            write_e2b_config(
                &paths2.e2b_config_path,
                json!({
                    "version": 2,
                    "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_b"},
                    "tokens": {"access_token": tok_new_b, "refresh_token": "rt_b"},
                    "projectId": "proj_B"
                }),
            );
            update_cache_locked(&paths2.cache_file, |c| {
                c.e2b_switch_epoch = 3;
                c.e2b_scope_tag = Some(777);
                c.e2b_workspace_tag = Some(888);
                c.e2b = None;
            })
            .unwrap();
            return ok_json(json!({"access_token": tok_new_b, "refresh_token": "rt_unused"}));
        }
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_B", "proj_B")),
            "https://workspace-api.e2b.dev/v1/workspaces/ws_B/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_B/usage?grain=day" => {
                ok_json(sample_usage("2026-12-20"))
            }
            _ => ok_json(json!([])),
        }
    });
    let res_reload = probe_e2b(
        &paths2,
        &PersistedCacheV1::default(),
        true,
        clock.now_instant() + Duration::from_secs(10),
        &clock,
        &http_reload,
    );
    assert!(res_reload.snapshot.diag.is_none());
    assert_eq!(res_reload.expected_epoch, 4);
    let mut committed2 = false;
    let saved2 = update_cache_locked(&paths2.cache_file, |latest| {
        committed2 = commit_e2b_snapshot(latest, &paths2, &res_reload);
    })
    .unwrap();
    assert!(
        committed2,
        "ScopeChanged restart must commit using reloaded epoch 4"
    );
    assert_eq!(saved2.e2b_switch_epoch, 4);
    assert!(saved2.e2b.is_some());

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&dir2);
}

#[test]
fn t_chx189_asleep_short_circuit_and_bypass_ttl() {
    let dir = make_temp_dir("chx189-asleep");
    let paths = test_paths(&dir);
    let now_ms = parse_iso8601_epoch_ms("2026-12-26T10:00:00Z").unwrap();
    let clock = FakeClock::new(now_ms);
    let tok_a = make_jwt(json!({ "sub": "sub_asleep_a", "exp": now_ms / 1000 + 3600 }));
    let tok_b = make_jwt(json!({ "sub": "sub_asleep_b", "exp": now_ms / 1000 + 3600 }));
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "identity": {"email": "asleep-a@example.invalid"},
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_a"},
            "tokens": {"access_token": tok_a, "refresh_token": "rt_a"},
            "projectId": "proj_a"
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
        ..Default::default()
    };
    let runner = CountingRunner::new();
    let http_calls = AtomicUsize::new(0);
    let http = fn_http(|req| {
        http_calls.fetch_add(1, Ordering::SeqCst);
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_asleep", "proj_a")),
            "https://workspace-api.e2b.dev/v1/workspaces/ws_asleep/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_asleep/usage?grain=day" => {
                ok_json(sample_usage("2026-12-26"))
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_asleep/invoices" => ok_json(json!([])),
            "https://api.e2b.dev/v2/sandboxes?state=running"
            | "https://api.e2b.dev/v2/sandboxes?state=paused" => ok_json(json!([])),
            other => panic!("unexpected url: {other}"),
        }
    });

    // 1. Cold start while asleep -> 0 network, e2b_skipped_asleep = true
    let cold_asleep = collect_all_with_display_asleep(&cfg, &paths, &clock, &runner, &http, true);
    assert!(cold_asleep.e2b_skipped_asleep);
    assert_eq!(http_calls.load(Ordering::SeqCst), 0);
    assert_eq!(cold_asleep.items.e2b.text, format!("{ICON_E2B} --"));

    // 2. Seed cache while awake
    let seeded = collect_all_with_display_asleep(&cfg, &paths, &clock, &runner, &http, false);
    assert!(!seeded.e2b_skipped_asleep);
    assert_eq!(seeded.items.e2b.text, format!("{ICON_E2B} $99.49"));
    let seeded_updated_at = load_cache(&paths.cache_file)
        .unwrap()
        .e2b
        .unwrap()
        .updated_at_ms;
    let calls_after_seed = http_calls.load(Ordering::SeqCst);
    assert!(calls_after_seed >= 3);

    // Advance 40 minutes (past even 30m idle TTL)
    let later_clock = FakeClock::new(now_ms + 40 * 60 * 1000);

    // 3. Normal poll while asleep -> 0 network, returns cached snapshot, does NOT update updated_at_ms
    let poll_asleep =
        collect_all_with_display_asleep(&cfg, &paths, &later_clock, &runner, &http, true);
    assert!(poll_asleep.e2b_skipped_asleep);
    assert_eq!(http_calls.load(Ordering::SeqCst), calls_after_seed);
    assert_eq!(poll_asleep.items.e2b.text, format!("{ICON_E2B} $99.49"));
    assert_eq!(
        load_cache(&paths.cache_file)
            .unwrap()
            .e2b
            .unwrap()
            .updated_at_ms,
        seeded_updated_at
    );

    // 4. Signal (--e2b-bypass-ttl) while asleep -> STILL 0 network, e2b_skipped_asleep = true
    let signal_cfg = CollectConfig {
        e2b_bypass_ttl: true,
        ..cfg.clone()
    };
    let signal_asleep =
        collect_all_with_display_asleep(&signal_cfg, &paths, &later_clock, &runner, &http, true);
    assert!(signal_asleep.e2b_skipped_asleep);
    assert_eq!(http_calls.load(Ordering::SeqCst), calls_after_seed);
    assert_eq!(signal_asleep.items.e2b.text, format!("{ICON_E2B} $99.49"));

    // 5. Account switched to B while asleep -> must NOT leak Account A's cached balance, 0 network
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "identity": {"email": "asleep-b@example.invalid"},
            "tokens": {"access_token": tok_b, "refresh_token": "rt_b"},
            "projectId": "proj_b"
        }),
    );
    let switched_asleep =
        collect_all_with_display_asleep(&cfg, &paths, &later_clock, &runner, &http, true);
    assert!(switched_asleep.e2b_skipped_asleep);
    assert_eq!(http_calls.load(Ordering::SeqCst), calls_after_seed);
    assert_eq!(switched_asleep.items.e2b.text, format!("{ICON_E2B} --"));

    // Restore Account A
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "identity": {"email": "asleep-a@example.invalid"},
            "tokens": {"access_token": tok_a, "refresh_token": "rt_a"},
            "projectId": "proj_a"
        }),
    );

    // 6. Manual force_refresh while asleep -> DOES fetch normally, e2b_skipped_asleep = false
    let force_cfg = CollectConfig {
        force_refresh: true,
        ..cfg.clone()
    };
    let force_asleep =
        collect_all_with_display_asleep(&force_cfg, &paths, &later_clock, &runner, &http, true);
    assert!(!force_asleep.e2b_skipped_asleep);
    assert!(http_calls.load(Ordering::SeqCst) > calls_after_seed);

    // 7. Awake + e2b_bypass_ttl immediately after refresh (5s old cache) -> bypasses 30m TTL and fetches
    let calls_before_signal = http_calls.load(Ordering::SeqCst);
    let awake_soon_clock = FakeClock::new(later_clock.now_epoch_ms() + 5_000);
    let signal_awake = collect_all_with_display_asleep(
        &signal_cfg,
        &paths,
        &awake_soon_clock,
        &runner,
        &http,
        false,
    );
    assert!(!signal_awake.e2b_skipped_asleep);
    assert!(http_calls.load(Ordering::SeqCst) > calls_before_signal);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn t_chx189_adaptive_ttl_idle_active_none_and_boundaries() {
    let dir = make_temp_dir("chx189-ttl");
    let paths = test_paths(&dir);
    let now_ms = parse_iso8601_epoch_ms("2026-12-26T10:00:00Z").unwrap();
    let clock = FakeClock::new(now_ms);
    let tok = make_jwt(json!({ "sub": "sub_ttl", "exp": now_ms / 1000 + 7200 }));
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "tokens": {"access_token": tok, "refresh_token": "rt_ttl"},
            "projectId": "proj_ttl"
        }),
    );

    // Seed an idle cache (running=0, paused=0)
    let running_count = AtomicUsize::new(0);
    let paused_count = AtomicUsize::new(0);
    let calls = AtomicUsize::new(0);
    let http = fn_http(|req| {
        calls.fetch_add(1, Ordering::SeqCst);
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_ttl", "proj_ttl")),
            "https://workspace-api.e2b.dev/v1/workspaces/ws_ttl/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_ttl/usage?grain=day" => {
                ok_json(sample_usage("2026-12-26"))
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_ttl/invoices" => ok_json(json!([])),
            "https://api.e2b.dev/v2/sandboxes?state=running" => {
                let n = running_count.load(Ordering::SeqCst);
                ok_json(Value::Array(vec![json!({"sandboxID": "sb"}); n]))
            }
            "https://api.e2b.dev/v2/sandboxes?state=paused" => {
                let n = paused_count.load(Ordering::SeqCst);
                ok_json(Value::Array(vec![json!({"sandboxID": "sb"}); n]))
            }
            other => panic!("unexpected url: {other}"),
        }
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
    collect_all_with_display_asleep(&cfg, &paths, &clock, &runner, &http, false);
    let idle_cache = load_cache(&paths.cache_file).unwrap();
    let cached_e2b = idle_cache.e2b.as_ref().unwrap();
    assert_eq!(E2B_IDLE_CACHE_TTL_MS, 1_800_000);
    assert_eq!(E2B_ACTIVE_CACHE_TTL_MS, 120_000);
    assert_eq!(e2b_effective_cache_ttl_ms(cached_e2b, true), 1_800_000);
    assert_eq!(e2b_effective_cache_ttl_ms(cached_e2b, false), 1_800_000);

    let mut active_running = cached_e2b.clone();
    active_running.running_sandboxes = Some(1);
    assert_eq!(e2b_effective_cache_ttl_ms(&active_running, true), 120_000);
    assert_eq!(
        e2b_effective_cache_ttl_ms(&active_running, false),
        1_800_000
    );

    let mut active_paused = cached_e2b.clone();
    active_paused.paused_sandboxes = Some(1);
    assert_eq!(e2b_effective_cache_ttl_ms(&active_paused, true), 120_000);

    let mut missing_count = cached_e2b.clone();
    missing_count.running_sandboxes = None;
    assert_eq!(e2b_effective_cache_ttl_ms(&missing_count, true), 120_000);
    let mut missing_paused = cached_e2b.clone();
    missing_paused.paused_sandboxes = None;
    assert_eq!(e2b_effective_cache_ttl_ms(&missing_paused, true), 120_000);

    // Idle cache boundary: 1_799_999ms hits cache (0 HTTP), 1_800_000ms refreshes
    let base_calls = calls.load(Ordering::SeqCst);
    let before_idle = FakeClock::new(now_ms + 1_799_999);
    let hit = probe_e2b_with_env(
        &paths,
        &idle_cache,
        false,
        false,
        false,
        before_idle.now_instant() + Duration::from_secs(20),
        &before_idle,
        &http,
        || {},
    );
    assert!(!hit.should_persist);
    assert_eq!(calls.load(Ordering::SeqCst), base_calls);

    // Switch to active sandbox (running=1) at idle expiry
    running_count.store(1, Ordering::SeqCst);
    let at_idle = FakeClock::new(now_ms + 1_800_000);
    collect_all_with_display_asleep(&cfg, &paths, &at_idle, &runner, &http, false);
    assert!(calls.load(Ordering::SeqCst) > base_calls);
    let active_cache = load_cache(&paths.cache_file).unwrap();
    let calls_after_active = calls.load(Ordering::SeqCst);

    // Active cache boundary: 119_999ms hits cache (0 HTTP), 120_000ms refreshes
    let before_active = FakeClock::new(at_idle.now_epoch_ms() + 119_999);
    let hit_active = probe_e2b_with_env(
        &paths,
        &active_cache,
        false,
        false,
        false,
        before_active.now_instant() + Duration::from_secs(20),
        &before_active,
        &http,
        || {},
    );
    assert!(!hit_active.should_persist);
    assert_eq!(calls.load(Ordering::SeqCst), calls_after_active);

    let at_active = FakeClock::new(at_idle.now_epoch_ms() + 120_000);
    let miss_active = probe_e2b_with_env(
        &paths,
        &active_cache,
        false,
        false,
        false,
        at_active.now_instant() + Duration::from_secs(20),
        &at_active,
        &http,
        || {},
    );
    assert!(miss_active.should_persist);
    assert!(calls.load(Ordering::SeqCst) > calls_after_active);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn t_chx189_refresh_15s_budget_optional_skip_and_diag_log_safety() {
    let dir = make_temp_dir("chx189-budget-diag");
    let paths = test_paths(&dir);
    let now_ms = parse_iso8601_epoch_ms("2026-12-26T10:00:00Z").unwrap();
    let clock = FakeClock::new(now_ms);
    let expired_tok = make_jwt(json!({ "sub": "sub_diag", "exp": now_ms / 1000 - 10 }));
    let fresh_tok = make_jwt(json!({ "sub": "sub_diag", "exp": now_ms / 1000 + 7200 }));
    write_e2b_config(
        &paths.e2b_config_path,
        json!({
            "version": 2,
            "identity": {"email": "secret-diag@example.invalid"},
            "oauth": {"token_endpoint": "https://auth.e2b.dev/oauth2/token", "client_id": "cid_secret"},
            "tokens": {"access_token": expired_tok, "refresh_token": "rt_secret_diag"},
            "projectId": "proj_diag"
        }),
    );

    // 1. Verify OAuth refresh max_time == 15s and optional queries skipped when remaining < 1500ms
    let seen_post_max_time = Mutex::new(None::<Duration>);
    let optional_hit = AtomicUsize::new(0);
    let http = fn_http(|req| {
        if req.method == "POST" {
            *seen_post_max_time.lock().unwrap() = Some(req.max_time);
            return ok_json(json!({"access_token": fresh_tok, "refresh_token": "rt_new"}));
        }
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => ok_json(sample_me("ws_diag", "proj_diag")),
            "https://workspace-api.e2b.dev/v1/workspaces/ws_diag/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_diag/usage?grain=day" => {
                // Consume almost all remaining budget so < 1500ms remains for optional queries
                clock.offset_ms.store(27_000, Ordering::SeqCst);
                ok_json(sample_usage("2026-12-26"))
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_diag/invoices"
            | "https://api.e2b.dev/v2/sandboxes?state=running"
            | "https://api.e2b.dev/v2/sandboxes?state=paused" => {
                optional_hit.fetch_add(1, Ordering::SeqCst);
                ok_json(json!([]))
            }
            other => panic!("unexpected url: {other}"),
        }
    });

    let res = probe_e2b_with_env(
        &paths,
        &PersistedCacheV1::default(),
        true,
        false,
        false,
        clock.now_instant() + Duration::from_secs(28),
        &clock,
        &http,
        || {},
    );
    assert_eq!(
        *seen_post_max_time.lock().unwrap(),
        Some(Duration::from_secs(15))
    );
    assert_eq!(
        optional_hit.load(Ordering::SeqCst),
        0,
        "optional queries must be skipped when < 1500ms remain"
    );
    assert!(res.should_persist);
    assert!(res.snapshot.diag.is_none());
    assert!(res.snapshot.invoices.is_empty());
    assert_eq!(res.snapshot.running_sandboxes, None);
    assert_eq!(res.snapshot.paused_sandboxes, None);

    // 2. Verify e2b-diag.jsonl logs recovered_401 and optional failures without leaking secrets
    let clock2 = FakeClock::new(now_ms);
    let me_attempts = AtomicUsize::new(0);
    let http_401 = fn_http(|req| {
        if req.method == "POST" {
            return ok_json(json!({"access_token": fresh_tok, "refresh_token": "rt_new_2"}));
        }
        match req.url.as_str() {
            "https://workspace-api.e2b.dev/v1/me" => {
                if me_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(ProbeErrorCode::HttpUnauthorized)
                } else {
                    ok_json(sample_me("ws_diag", "proj_diag"))
                }
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_diag/credit" => {
                ok_json(sample_credit_grants())
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_diag/usage?grain=day" => {
                ok_json(sample_usage("2026-12-26"))
            }
            "https://workspace-api.e2b.dev/v1/workspaces/ws_diag/invoices" => {
                Err(ProbeErrorCode::HttpStatusFailure)
            }
            "https://api.e2b.dev/v2/sandboxes?state=running" => {
                Err(ProbeErrorCode::DeadlineExceeded)
            }
            "https://api.e2b.dev/v2/sandboxes?state=paused" => ok_json(json!([])),
            other => panic!("unexpected url: {other}"),
        }
    });
    let res401 = probe_e2b_with_env(
        &paths,
        &PersistedCacheV1::default(),
        false,
        true,
        false,
        clock2.now_instant() + Duration::from_secs(28),
        &clock2,
        &http_401,
        || {},
    );
    assert!(res401.should_persist);
    let diag_path = paths.runtime_dir.join("e2b-diag.jsonl");
    let diag_raw = fs::read_to_string(&diag_path).expect("e2b-diag.jsonl should be written");
    for secret in [
        "secret-diag@example.invalid",
        "rt_secret_diag",
        "ws_diag",
        "proj_diag",
        &fresh_tok,
    ] {
        assert!(!diag_raw.contains(secret), "diag leaked {secret}");
    }
    let records: Vec<Value> = diag_raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("valid jsonl line"))
        .collect();
    assert!(records.iter().any(|r| {
        r["stage"] == "fetch_me"
            && r["outcome"] == "recovered_401"
            && r["trigger"] == "signal"
            && r["display_asleep"] == false
    }));
    assert!(
        records
            .iter()
            .any(|r| { r["stage"] == "fetch_invoices" && r["outcome"] == "failed" })
    );
    assert!(
        records
            .iter()
            .any(|r| { r["stage"] == "fetch_sandboxes" && r["outcome"] == "failed" })
    );

    // 3. Oversized > 65536 bytes trims cleanly to <= 49152 bytes on complete line boundary
    let filler_line = "{\"ts_ms\":1,\"stage\":\"fetch_me\",\"outcome\":\"failed\",\"code\":\"HttpStatusFailure\",\"elapsed_ms\":10,\"display_asleep\":false,\"trigger\":\"poll\"}\n";
    let mut big = String::new();
    while big.len() <= 66_000 {
        big.push_str(filler_line);
    }
    fs::write(&diag_path, &big).unwrap();
    let http_fail = fn_http(|_| Err(ProbeErrorCode::HttpStatusFailure));
    let _ = probe_e2b_with_env(
        &paths,
        &PersistedCacheV1::default(),
        true,
        false,
        false,
        clock2.now_instant() + Duration::from_secs(28),
        &clock2,
        &http_fail,
        || {},
    );
    let trimmed = fs::read_to_string(&diag_path).unwrap();
    assert!(
        trimmed.len() <= 49_152,
        "trimmed diag len {} must be <= 49152",
        trimmed.len()
    );
    assert!(trimmed.lines().count() > 0);
    for line in trimmed.lines() {
        serde_json::from_str::<Value>(line).expect("every trimmed line must remain valid JSON");
    }

    // 4. Symlink e2b-diag.jsonl is silently refused without touching target or breaking probe_e2b
    #[cfg(unix)]
    {
        let outside = dir.join("outside-target.txt");
        fs::write(&outside, "UNTOUCHED").unwrap();
        fs::remove_file(&diag_path).unwrap();
        std::os::unix::fs::symlink(&outside, &diag_path).unwrap();
        let res_sym = probe_e2b_with_env(
            &paths,
            &PersistedCacheV1::default(),
            true,
            false,
            false,
            clock2.now_instant() + Duration::from_secs(28),
            &clock2,
            &http_fail,
            || {},
        );
        assert_eq!(
            res_sym.snapshot.diag,
            Some(ProbeErrorCode::HttpStatusFailure)
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "UNTOUCHED");
    }

    // 5. Concurrent writes from 4 threads produce valid JSONL lines
    let _ = fs::remove_file(&diag_path);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let p = paths.clone();
            scope.spawn(move || {
                let c = FakeClock::new(now_ms);
                let h = fn_http(|_| Err(ProbeErrorCode::HttpStatusFailure));
                for _ in 0..5 {
                    let _ = probe_e2b_with_env(
                        &p,
                        &PersistedCacheV1::default(),
                        true,
                        false,
                        false,
                        c.now_instant() + Duration::from_secs(28),
                        &c,
                        &h,
                        || {},
                    );
                }
            });
        }
    });
    let concurrent = fs::read_to_string(&diag_path).unwrap();
    let line_count = concurrent.lines().count();
    assert!(
        line_count >= 10,
        "expected concurrent diag lines, got {line_count}"
    );
    for line in concurrent.lines() {
        serde_json::from_str::<Value>(line).expect("concurrent JSONL line must be valid");
    }

    let _ = fs::remove_dir_all(&dir);
}
