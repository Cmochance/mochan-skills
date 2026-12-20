use std::fs::{self, DirBuilder};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value};

use crate::cache::{PersistedCacheV1, PersistedE2bCacheV1, atomic_save, update_cache_locked};
use crate::e2b_parse::{
    WorkspaceResolution, decode_jwt_claims, form_encode, non_zero_hash, parse_credit,
    parse_invoices, parse_usage, resolve_workspace,
};
pub use crate::e2b_parse::{
    validate_e2b_project_domain, validate_e2b_project_id, validate_e2b_token_endpoint,
};
use crate::http_curl::{Clock, CurlRequest, HttpClient, has_control_byte};
use crate::model::{E2bSnapshot, ProbeErrorCode, ProbePaths};

pub const E2B_CACHE_TTL_MS: i64 = 110_000;
const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const LOCK_STALE_DURATION: Duration = Duration::from_secs(30);
const LOCK_RETRY_STEP: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub struct ValidatedE2bConfig {
    pub canonical_path: PathBuf,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub client_id: Option<String>,
    pub token_endpoint: String,
    pub project_id: Option<String>,
    pub project_domain: Option<String>,
    pub jwt_exp: Option<i64>,
    pub scope_tag: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct E2bProbeResult {
    pub snapshot: E2bSnapshot,
    pub expected_epoch: u64,
    pub should_persist: bool,
}

enum TokenRefreshOutcome {
    Fresh(ValidatedE2bConfig),
    ScopeChanged(ValidatedE2bConfig),
}

enum FetchOutcome {
    Ok(Value),
    Err(ProbeErrorCode),
    ScopeChanged(Box<ValidatedE2bConfig>),
}

struct OwnedDirLock {
    path: PathBuf,
}

impl Drop for OwnedDirLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.path);
    }
}

#[cfg(unix)]
fn current_euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

pub fn read_and_validate_e2b_config(path: &Path) -> Result<ValidatedE2bConfig, ProbeErrorCode> {
    let meta = fs::symlink_metadata(path).map_err(|_| ProbeErrorCode::AuthMissing)?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return Err(ProbeErrorCode::AuthMissing);
    }
    #[cfg(unix)]
    if meta.uid() != current_euid() {
        return Err(ProbeErrorCode::AuthMissing);
    }
    let bytes = fs::read(path).map_err(|_| ProbeErrorCode::AuthMissing)?;
    let root: Value = serde_json::from_slice(&bytes).map_err(|_| ProbeErrorCode::AuthMissing)?;
    let obj = root.as_object().ok_or(ProbeErrorCode::AuthMissing)?;

    let tokens = obj.get("tokens").and_then(Value::as_object);
    let access_token = tokens
        .and_then(|t| t.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(ProbeErrorCode::AuthMissing)?;
    if has_control_byte(access_token) || access_token.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(ProbeErrorCode::UnsafeHeaderOrPayload);
    }

    let refresh_token = tokens
        .and_then(|t| t.get("refresh_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if refresh_token
        .as_deref()
        .is_some_and(|s| has_control_byte(s) || s.bytes().any(|b| b.is_ascii_whitespace()))
    {
        return Err(ProbeErrorCode::UnsafeHeaderOrPayload);
    }

    let oauth = obj.get("oauth").and_then(Value::as_object);
    let token_endpoint = validate_e2b_token_endpoint(
        oauth
            .and_then(|o| o.get("token_endpoint"))
            .and_then(Value::as_str),
    )?;
    let client_id = oauth
        .and_then(|o| o.get("client_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if client_id.as_deref().is_some_and(has_control_byte) {
        return Err(ProbeErrorCode::UnsafeHeaderOrPayload);
    }

    let project_id = validate_e2b_project_id(
        obj.get("projectId")
            .or_else(|| obj.get("teamId"))
            .and_then(Value::as_str),
    )?;
    let project_domain =
        validate_e2b_project_domain(obj.get("projectDomain").and_then(Value::as_str))?;

    let (jwt_sub, jwt_exp) = decode_jwt_claims(access_token);
    let acct_id = if let Some(sub) = jwt_sub {
        Some(format!("sub:{sub}"))
    } else {
        obj.get("identity")
            .and_then(|i| i.get("email"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .map(|email| format!("email:{email}"))
    };

    let canonical_path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let scope_tag = acct_id.map(|acct| {
        non_zero_hash(
            format!(
                "e2b-scope:v2:{}:{}:{}",
                canonical_path.to_string_lossy(),
                project_id.as_deref().unwrap_or(""),
                acct
            )
            .as_bytes(),
        )
    });

    Ok(ValidatedE2bConfig {
        canonical_path,
        access_token: access_token.to_owned(),
        refresh_token,
        client_id,
        token_endpoint,
        project_id,
        project_domain,
        jwt_exp,
        scope_tag,
    })
}

pub fn matching_cached_e2b<'a>(
    cache: &'a PersistedCacheV1,
    paths: &ProbePaths,
) -> Result<Option<&'a PersistedE2bCacheV1>, ProbeErrorCode> {
    let cfg = read_and_validate_e2b_config(&paths.e2b_config_path)?;
    let Some(scope) = cfg.scope_tag else {
        return Ok(None);
    };
    if cache.e2b_scope_tag != Some(scope) {
        return Ok(None);
    }
    let Some(ws) = cache.e2b_workspace_tag else {
        return Ok(None);
    };
    Ok(cache
        .e2b
        .as_ref()
        .filter(|e| e.scope_tag == scope && e.workspace_tag == ws))
}

fn acquire_dir_lock(
    config_path: &Path,
    deadline: Instant,
    clock: &dyn Clock,
) -> Result<OwnedDirLock, ProbeErrorCode> {
    let mut lock_os = config_path.as_os_str().to_owned();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
    let rem = deadline.saturating_duration_since(clock.now_instant());
    let wait_budget = Duration::from_secs(4).min(rem / 2);
    let wait_until = clock.now_instant() + wait_budget;

    loop {
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(&lock_path) {
            Ok(()) => return Ok(OwnedDirLock { path: lock_path }),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Ok(meta) = fs::symlink_metadata(&lock_path)
                    && !meta.file_type().is_symlink()
                    && meta.is_dir()
                {
                    #[cfg(unix)]
                    let owned = meta.uid() == current_euid();
                    #[cfg(not(unix))]
                    let owned = true;
                    if owned
                        && meta
                            .modified()
                            .ok()
                            .and_then(|m| SystemTime::now().duration_since(m).ok())
                            .is_some_and(|age| age > LOCK_STALE_DURATION)
                        && fs::remove_dir(&lock_path).is_ok()
                    {
                        continue;
                    }
                }
                if clock.now_instant() >= wait_until {
                    return Err(ProbeErrorCode::DeadlineExceeded);
                }
                let step =
                    LOCK_RETRY_STEP.min(wait_until.saturating_duration_since(clock.now_instant()));
                clock.sleep(step);
            }
            Err(_) => return Err(ProbeErrorCode::SubprocessFailed),
        }
    }
}

fn refresh_e2b_token_locked(
    paths: &ProbePaths,
    pre_lock_cfg: &ValidatedE2bConfig,
    rejected_token: Option<&str>,
    deadline: Instant,
    clock: &dyn Clock,
    http: &dyn HttpClient,
) -> Result<TokenRefreshOutcome, ProbeErrorCode> {
    let _lock = acquire_dir_lock(&paths.e2b_config_path, deadline, clock)?;
    let disk_cfg = read_and_validate_e2b_config(&paths.e2b_config_path)?;
    if disk_cfg.scope_tag != pre_lock_cfg.scope_tag {
        return Ok(TokenRefreshOutcome::ScopeChanged(disk_cfg));
    }

    let now_sec = clock.now_epoch_ms().div_euclid(1000);
    if let Some(rejected) = rejected_token {
        if disk_cfg.access_token != rejected && !disk_cfg.access_token.is_empty() {
            return Ok(TokenRefreshOutcome::Fresh(disk_cfg));
        }
    } else if disk_cfg.jwt_exp.is_some_and(|exp| now_sec < exp - 60) {
        return Ok(TokenRefreshOutcome::Fresh(disk_cfg));
    }

    let refresh_token = disk_cfg
        .refresh_token
        .as_deref()
        .ok_or(ProbeErrorCode::HttpUnauthorized)?;
    let client_id = disk_cfg
        .client_id
        .as_deref()
        .ok_or(ProbeErrorCode::HttpUnauthorized)?;

    let post_budget =
        Duration::from_secs(6).min(deadline.saturating_duration_since(clock.now_instant()));
    let body = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}",
        form_encode(refresh_token),
        form_encode(client_id)
    );
    let req = CurlRequest {
        method: "POST".to_owned(),
        url: disk_cfg.token_endpoint.clone(),
        headers: vec![
            (
                "Content-Type".to_owned(),
                "application/x-www-form-urlencoded".to_owned(),
            ),
            ("Accept".to_owned(), "application/json".to_owned()),
        ],
        body: Some(body),
        max_time: post_budget,
    };

    let resp = match http.send(&req, post_budget) {
        Ok(r) => r,
        Err(
            ProbeErrorCode::HttpStatusFailure
            | ProbeErrorCode::HttpUnauthorized
            | ProbeErrorCode::HttpForbidden,
        ) => return Err(ProbeErrorCode::HttpUnauthorized),
        Err(other) => return Err(other),
    };

    let parsed: Value =
        serde_json::from_slice(&resp.body).map_err(|_| ProbeErrorCode::MalformedResponse)?;
    let new_access = parsed
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty() && !has_control_byte(s) && !s.bytes().any(|b| b.is_ascii_whitespace())
        })
        .ok_or(ProbeErrorCode::MalformedResponse)?;
    let new_refresh = parsed
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if new_refresh
        .is_some_and(|s| has_control_byte(s) || s.bytes().any(|b| b.is_ascii_whitespace()))
    {
        return Err(ProbeErrorCode::MalformedResponse);
    }

    let raw_bytes =
        fs::read(&paths.e2b_config_path).map_err(|_| ProbeErrorCode::SubprocessFailed)?;
    let mut doc: Map<String, Value> =
        serde_json::from_slice(&raw_bytes).map_err(|_| ProbeErrorCode::SubprocessFailed)?;
    let tokens_entry = doc
        .entry("tokens".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    let tokens_obj = tokens_entry
        .as_object_mut()
        .ok_or(ProbeErrorCode::SubprocessFailed)?;
    tokens_obj.insert(
        "access_token".to_owned(),
        Value::String(new_access.to_owned()),
    );
    if let Some(rt) = new_refresh {
        tokens_obj.insert("refresh_token".to_owned(), Value::String(rt.to_owned()));
    }
    let serialized = serde_json::to_vec_pretty(&Value::Object(doc))
        .map_err(|_| ProbeErrorCode::SubprocessFailed)?;
    atomic_save(&paths.e2b_config_path, &serialized, |_| Ok(()))
        .map_err(|_| ProbeErrorCode::SubprocessFailed)?;

    let updated = read_and_validate_e2b_config(&paths.e2b_config_path)?;
    Ok(TokenRefreshOutcome::Fresh(updated))
}

fn error_snapshot(
    scope_tag: Option<u64>,
    has_project: bool,
    updated_at_ms: i64,
    diag: ProbeErrorCode,
) -> E2bSnapshot {
    E2bSnapshot {
        scope_tag,
        workspace_tag: 0,
        has_project,
        credit_state_ok: true,
        remaining_usd: None,
        ledger_balance_usd: None,
        total_granted_usd: None,
        month_to_date_usd: 0.0,
        today_utc_used_usd: 0.0,
        lifetime_used_usd: 0.0,
        lifetime_vcpu_usd: 0.0,
        lifetime_ram_usd: 0.0,
        lifetime_vcpu_secs: 0.0,
        lifetime_ram_gib_secs: 0.0,
        today_sandboxes: 0,
        month_sandboxes: 0,
        lifetime_sandboxes: 0,
        running_sandboxes: None,
        paused_sandboxes: None,
        nearest_expires_at_ms: None,
        daily_30d: Vec::new(),
        invoices: Vec::new(),
        updated_at_ms,
        stale: false,
        diag: Some(diag),
    }
}

fn get_json(
    url: &str,
    token: &str,
    extra_headers: &[(&str, &str)],
    deadline: Instant,
    clock: &dyn Clock,
    http: &dyn HttpClient,
) -> Result<Value, ProbeErrorCode> {
    let rem = deadline.saturating_duration_since(clock.now_instant());
    let mut headers = vec![
        ("Authorization".to_owned(), format!("Bearer {token}")),
        ("Accept".to_owned(), "application/json".to_owned()),
    ];
    for &(k, v) in extra_headers {
        headers.push((k.to_owned(), v.to_owned()));
    }
    let req = CurlRequest {
        method: "GET".to_owned(),
        url: url.to_owned(),
        headers,
        body: None,
        max_time: Duration::from_secs(6).min(rem),
    };
    let resp = http.send(&req, rem)?;
    serde_json::from_slice(&resp.body).map_err(|_| ProbeErrorCode::MalformedResponse)
}

fn query_sandbox_count(
    cfg: &ValidatedE2bConfig,
    state: &str,
    deadline: Instant,
    clock: &dyn Clock,
    http: &dyn HttpClient,
) -> Option<u64> {
    let pid = cfg.project_id.as_deref()?;
    let domain = cfg.project_domain.as_deref().unwrap_or("e2b.dev");
    let url = format!("https://api.{domain}/v2/sandboxes?state={state}");
    let val = get_json(
        &url,
        &cfg.access_token,
        &[("X-Team-ID", pid)],
        deadline,
        clock,
        http,
    )
    .ok()?;
    val.as_array().map(|a| a.len() as u64)
}

pub fn commit_e2b_snapshot(
    latest: &mut PersistedCacheV1,
    paths: &ProbePaths,
    result: &E2bProbeResult,
) -> bool {
    if !result.should_persist {
        return false;
    }
    let Some(scope) = result.snapshot.scope_tag else {
        return false;
    };
    let Ok(disk_cfg) = read_and_validate_e2b_config(&paths.e2b_config_path) else {
        return false;
    };
    if disk_cfg.scope_tag != Some(scope) {
        return false;
    }
    let ws = result.snapshot.workspace_tag;
    let same_slot = latest.e2b_switch_epoch == result.expected_epoch
        && latest.e2b_scope_tag == Some(scope)
        && latest.e2b_workspace_tag == Some(ws);
    let first_write = latest.e2b_switch_epoch == result.expected_epoch
        && latest.e2b_scope_tag.is_none()
        && latest.e2b_workspace_tag.is_none();
    if !same_slot && !first_write {
        return false;
    }
    if latest.e2b.as_ref().is_some_and(|old| {
        old.scope_tag == scope
            && old.workspace_tag == ws
            && old.updated_at_ms > result.snapshot.updated_at_ms
    }) {
        return false;
    }
    let Some(persisted) = PersistedE2bCacheV1::from_snapshot(&result.snapshot) else {
        return false;
    };
    latest.e2b_scope_tag = Some(scope);
    latest.e2b_workspace_tag = Some(ws);
    latest.e2b = Some(persisted);
    true
}

fn fallback_result(
    usable: Option<&PersistedE2bCacheV1>,
    scope_tag: Option<u64>,
    has_project: bool,
    now_ms: i64,
    epoch: u64,
    code: ProbeErrorCode,
) -> E2bProbeResult {
    let snap = if let Some(cached) = usable {
        cached.to_snapshot(true, Some(code))
    } else {
        error_snapshot(scope_tag, has_project, now_ms, code)
    };
    E2bProbeResult {
        snapshot: snap,
        expected_epoch: epoch,
        should_persist: false,
    }
}

pub fn probe_e2b(
    paths: &ProbePaths,
    initial: &PersistedCacheV1,
    force_refresh: bool,
    deadline: Instant,
    clock: &dyn Clock,
    http: &dyn HttpClient,
) -> E2bProbeResult {
    let now_ms = clock.now_epoch_ms();
    let mut cfg = match read_and_validate_e2b_config(&paths.e2b_config_path) {
        Ok(c) => c,
        Err(code) => {
            return E2bProbeResult {
                snapshot: error_snapshot(None, false, now_ms, code),
                expected_epoch: initial.e2b_switch_epoch,
                should_persist: false,
            };
        }
    };

    if !force_refresh
        && let Ok(Some(cached)) = matching_cached_e2b(initial, paths)
        && now_ms.saturating_sub(cached.updated_at_ms) < E2B_CACHE_TTL_MS
    {
        return E2bProbeResult {
            snapshot: cached.to_snapshot(false, None),
            expected_epoch: initial.e2b_switch_epoch,
            should_persist: false,
        };
    }

    let mut refreshed = false;
    let mut restarts = 0_u8;

    loop {
        let base_epoch = initial.e2b_switch_epoch;
        let base_scope = initial.e2b_scope_tag;
        let base_ws = initial.e2b_workspace_tag;
        let matching_initial = cfg.scope_tag.and_then(|s| {
            if base_scope == Some(s) {
                base_ws.and_then(|w| {
                    initial
                        .e2b
                        .as_ref()
                        .filter(|e| e.scope_tag == s && e.workspace_tag == w)
                })
            } else {
                None
            }
        });

        let scope_tag = cfg.scope_tag;
        let has_project = cfg.project_id.is_some();
        let fallback_err =
            |usable: Option<&PersistedE2bCacheV1>, epoch: u64, code: ProbeErrorCode| {
                fallback_result(
                    usable,
                    scope_tag,
                    has_project,
                    clock.now_epoch_ms(),
                    epoch,
                    code,
                )
            };

        let now_sec = clock.now_epoch_ms().div_euclid(1000);
        if !refreshed && cfg.jwt_exp.is_none_or(|exp| now_sec >= exp - 60) {
            refreshed = true;
            match refresh_e2b_token_locked(paths, &cfg, None, deadline, clock, http) {
                Ok(TokenRefreshOutcome::Fresh(new_cfg)) => cfg = new_cfg,
                Ok(TokenRefreshOutcome::ScopeChanged(new_cfg)) => {
                    if restarts < 1 {
                        restarts += 1;
                        refreshed = false;
                        cfg = new_cfg;
                        continue;
                    }
                    return fallback_err(None, base_epoch, ProbeErrorCode::SubprocessFailed);
                }
                Err(code) => return fallback_err(matching_initial, base_epoch, code),
            }
        }

        let fetch_or_refresh =
            |url: &str, cfg: &mut ValidatedE2bConfig, refreshed: &mut bool| -> FetchOutcome {
                match get_json(url, &cfg.access_token, &[], deadline, clock, http) {
                    Ok(v) => FetchOutcome::Ok(v),
                    Err(ProbeErrorCode::HttpUnauthorized) if !*refreshed => {
                        *refreshed = true;
                        match refresh_e2b_token_locked(
                            paths,
                            cfg,
                            Some(&cfg.access_token),
                            deadline,
                            clock,
                            http,
                        ) {
                            Ok(TokenRefreshOutcome::Fresh(new_cfg)) => {
                                *cfg = new_cfg;
                                match get_json(url, &cfg.access_token, &[], deadline, clock, http) {
                                    Ok(v) => FetchOutcome::Ok(v),
                                    Err(code) => FetchOutcome::Err(code),
                                }
                            }
                            Ok(TokenRefreshOutcome::ScopeChanged(new_cfg)) => {
                                FetchOutcome::ScopeChanged(Box::new(new_cfg))
                            }
                            Err(code) => FetchOutcome::Err(code),
                        }
                    }
                    Err(code) => FetchOutcome::Err(code),
                }
            };

        let me_val = match fetch_or_refresh(
            "https://workspace-api.e2b.dev/v1/me",
            &mut cfg,
            &mut refreshed,
        ) {
            FetchOutcome::Ok(v) => v,
            FetchOutcome::Err(code) => return fallback_err(matching_initial, base_epoch, code),
            FetchOutcome::ScopeChanged(new_cfg) => {
                if restarts < 1 {
                    restarts += 1;
                    refreshed = false;
                    cfg = *new_cfg;
                    continue;
                }
                return fallback_err(None, base_epoch, ProbeErrorCode::SubprocessFailed);
            }
        };

        let (ws_id, ws_tag) = match resolve_workspace(&me_val, cfg.project_id.as_deref()) {
            WorkspaceResolution::Matched { ws_id, ws_tag } => (ws_id, ws_tag),
            WorkspaceResolution::Invalid(err) => {
                let mut next_epoch = base_epoch;
                let _ = update_cache_locked(&paths.cache_file, |latest| {
                    if (
                        latest.e2b_switch_epoch,
                        latest.e2b_scope_tag,
                        latest.e2b_workspace_tag,
                    ) == (base_epoch, base_scope, base_ws)
                    {
                        latest.e2b_scope_tag = cfg.scope_tag;
                        latest.e2b_workspace_tag = None;
                        latest.e2b_switch_epoch = latest.e2b_switch_epoch.wrapping_add(1);
                        latest.e2b = None;
                        next_epoch = latest.e2b_switch_epoch;
                    }
                });
                return fallback_err(None, next_epoch, err);
            }
        };

        let mut expected_epoch = base_epoch;
        let mut usable_stale = matching_initial.filter(|e| e.workspace_tag == ws_tag);
        let migrated = cfg.scope_tag.is_some()
            && (base_scope != cfg.scope_tag
                || base_ws != Some(ws_tag)
                || initial.e2b.as_ref().is_some_and(|old| {
                    Some(old.scope_tag) != cfg.scope_tag || old.workspace_tag != ws_tag
                }));
        if migrated {
            usable_stale = None;
            let _ = update_cache_locked(&paths.cache_file, |latest| {
                let disk_ok = read_and_validate_e2b_config(&paths.e2b_config_path)
                    .ok()
                    .and_then(|d| d.scope_tag)
                    == cfg.scope_tag;
                if disk_ok && latest.e2b_switch_epoch == base_epoch {
                    latest.e2b_switch_epoch = latest.e2b_switch_epoch.wrapping_add(1);
                    latest.e2b_scope_tag = cfg.scope_tag;
                    latest.e2b_workspace_tag = Some(ws_tag);
                    latest.e2b = None;
                    expected_epoch = latest.e2b_switch_epoch;
                }
            });
        }

        let credit_url = format!("https://workspace-api.e2b.dev/v1/workspaces/{ws_id}/credit");
        let usage_url =
            format!("https://workspace-api.e2b.dev/v1/workspaces/{ws_id}/usage?grain=day");
        let invoices_url = format!("https://workspace-api.e2b.dev/v1/workspaces/{ws_id}/invoices");

        let credit_val = match fetch_or_refresh(&credit_url, &mut cfg, &mut refreshed) {
            FetchOutcome::Ok(v) => v,
            FetchOutcome::Err(code) => return fallback_err(usable_stale, expected_epoch, code),
            FetchOutcome::ScopeChanged(new_cfg) if restarts < 1 => {
                restarts += 1;
                refreshed = false;
                cfg = *new_cfg;
                continue;
            }
            FetchOutcome::ScopeChanged(_) => {
                return fallback_err(None, expected_epoch, ProbeErrorCode::SubprocessFailed);
            }
        };

        let usage_val = match fetch_or_refresh(&usage_url, &mut cfg, &mut refreshed) {
            FetchOutcome::Ok(v) => v,
            FetchOutcome::Err(code) => return fallback_err(usable_stale, expected_epoch, code),
            FetchOutcome::ScopeChanged(new_cfg) if restarts < 1 => {
                restarts += 1;
                refreshed = false;
                cfg = *new_cfg;
                continue;
            }
            FetchOutcome::ScopeChanged(_) => {
                return fallback_err(None, expected_epoch, ProbeErrorCode::SubprocessFailed);
            }
        };

        let invoices = match fetch_or_refresh(&invoices_url, &mut cfg, &mut refreshed) {
            FetchOutcome::Ok(v) => parse_invoices(&v),
            FetchOutcome::Err(_) => Vec::new(),
            FetchOutcome::ScopeChanged(new_cfg) if restarts < 1 => {
                restarts += 1;
                refreshed = false;
                cfg = *new_cfg;
                continue;
            }
            FetchOutcome::ScopeChanged(_) => {
                return fallback_err(None, expected_epoch, ProbeErrorCode::SubprocessFailed);
            }
        };

        let fetched_at = clock.now_epoch_ms();
        let credit = match parse_credit(&credit_val, fetched_at) {
            Ok(c) => c,
            Err(code) => return fallback_err(usable_stale, expected_epoch, code),
        };
        let usage = match parse_usage(&usage_val, fetched_at) {
            Ok(u) => u,
            Err(code) => return fallback_err(usable_stale, expected_epoch, code),
        };

        let (running_sandboxes, paused_sandboxes) = if cfg.project_id.is_some() {
            (
                query_sandbox_count(&cfg, "running", deadline, clock, http),
                query_sandbox_count(&cfg, "paused", deadline, clock, http),
            )
        } else {
            (None, None)
        };

        let snap = E2bSnapshot {
            scope_tag: cfg.scope_tag,
            workspace_tag: ws_tag,
            has_project: cfg.project_id.is_some(),
            credit_state_ok: credit.credit_state_ok,
            remaining_usd: Some(credit.remaining_usd),
            ledger_balance_usd: Some(credit.ledger_balance_usd),
            total_granted_usd: credit.total_granted_usd,
            month_to_date_usd: credit.month_to_date_usd,
            today_utc_used_usd: usage.today_utc_used_usd,
            lifetime_used_usd: usage.lifetime_used_usd,
            lifetime_vcpu_usd: usage.lifetime_vcpu_usd,
            lifetime_ram_usd: usage.lifetime_ram_usd,
            lifetime_vcpu_secs: usage.lifetime_vcpu_secs,
            lifetime_ram_gib_secs: usage.lifetime_ram_gib_secs,
            today_sandboxes: usage.today_sandboxes,
            month_sandboxes: usage.month_sandboxes,
            lifetime_sandboxes: usage.lifetime_sandboxes,
            running_sandboxes,
            paused_sandboxes,
            nearest_expires_at_ms: credit.nearest_expires_at_ms,
            daily_30d: usage.daily_30d,
            invoices,
            updated_at_ms: fetched_at,
            stale: false,
            diag: None,
        };

        return E2bProbeResult {
            should_persist: snap.scope_tag.is_some(),
            snapshot: snap,
            expected_epoch,
        };
    }
}
