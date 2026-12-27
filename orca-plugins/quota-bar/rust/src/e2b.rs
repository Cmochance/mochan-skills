use std::fs::{self, DirBuilder};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value};

use crate::cache::{
    PersistedCacheV1, PersistedE2bCacheV1, atomic_save, load_cache, update_cache_locked,
};
use crate::e2b_diag::{E2bDiagOutcome, E2bDiagRecord, E2bDiagStage, E2bTrigger, append_e2b_diag};
#[cfg(unix)]
use crate::e2b_parse::current_euid;
use crate::e2b_parse::{
    MAX_CONFIG_BYTES, WorkspaceResolution, error_snapshot, form_encode,
    parse_and_validate_e2b_config_bytes, parse_credit, parse_invoices, parse_usage,
    read_safe_e2b_config_bytes, resolve_workspace, same_config_identity,
};
pub use crate::e2b_parse::{
    ValidatedE2bConfig, read_and_validate_e2b_config, validate_e2b_project_domain,
    validate_e2b_project_id, validate_e2b_token_endpoint,
};
use crate::http_curl::{Clock, CurlRequest, HttpClient, has_control_byte};
use crate::model::{E2bSnapshot, ProbeErrorCode, ProbePaths};

pub const E2B_IDLE_CACHE_TTL_MS: i64 = 1_800_000;
pub const E2B_ACTIVE_CACHE_TTL_MS: i64 = 120_000;
const E2B_TOKEN_REFRESH_BUDGET: Duration = Duration::from_secs(15);
const E2B_OPTIONAL_MIN_REMAINING: Duration = Duration::from_millis(1500);
const LOCK_STALE_DURATION: Duration = Duration::from_secs(30);
const LOCK_RETRY_STEP: Duration = Duration::from_millis(100);

pub fn default_is_display_asleep() -> bool {
    #[cfg(target_os = "macos")]
    {
        objc2_core_graphics::CGDisplayIsAsleep(objc2_core_graphics::CGMainDisplayID())
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn e2b_effective_cache_ttl_ms(cached: &PersistedE2bCacheV1, has_project: bool) -> i64 {
    if !has_project || (cached.running_sandboxes == Some(0) && cached.paused_sandboxes == Some(0)) {
        E2B_IDLE_CACHE_TTL_MS
    } else {
        E2B_ACTIVE_CACHE_TTL_MS
    }
}

#[derive(Debug, Clone)]
pub struct E2bProbeResult {
    pub snapshot: E2bSnapshot,
    pub expected_epoch: u64,
    pub should_persist: bool,
    pub skipped_asleep: bool,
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

pub(crate) struct OwnedDirLock {
    path: PathBuf,
}

impl Drop for OwnedDirLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.path);
    }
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

pub(crate) fn acquire_dir_lock_with_budget(
    target_path: &Path,
    wait_budget: Duration,
    clock: &dyn Clock,
) -> Result<OwnedDirLock, ProbeErrorCode> {
    let mut lock_os = target_path.as_os_str().to_owned();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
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

fn acquire_dir_lock(
    config_path: &Path,
    deadline: Instant,
    clock: &dyn Clock,
) -> Result<OwnedDirLock, ProbeErrorCode> {
    let rem = deadline.saturating_duration_since(clock.now_instant());
    let wait_budget = Duration::from_secs(4).min(rem / 2);
    acquire_dir_lock_with_budget(config_path, wait_budget, clock)
}

#[allow(clippy::too_many_arguments)]
fn refresh_e2b_token_locked(
    paths: &ProbePaths,
    pre_lock_cfg: &ValidatedE2bConfig,
    rejected_token: Option<&str>,
    deadline: Instant,
    clock: &dyn Clock,
    http: &dyn HttpClient,
    before_rename_hook: &mut dyn FnMut(),
) -> Result<TokenRefreshOutcome, ProbeErrorCode> {
    let _lock = acquire_dir_lock(&paths.e2b_config_path, deadline, clock)?;
    let disk_cfg = read_and_validate_e2b_config(&paths.e2b_config_path)?;
    if !same_config_identity(&disk_cfg, pre_lock_cfg) {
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
        E2B_TOKEN_REFRESH_BUDGET.min(deadline.saturating_duration_since(clock.now_instant()));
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

    let raw_bytes = read_safe_e2b_config_bytes(&paths.e2b_config_path)?;
    let current_disk_cfg = parse_and_validate_e2b_config_bytes(&paths.e2b_config_path, &raw_bytes)?;
    if !same_config_identity(&current_disk_cfg, &disk_cfg) {
        return Ok(TokenRefreshOutcome::ScopeChanged(current_disk_cfg));
    }
    if current_disk_cfg.access_token != disk_cfg.access_token
        || current_disk_cfg.refresh_token != disk_cfg.refresh_token
    {
        return Ok(TokenRefreshOutcome::Fresh(current_disk_cfg));
    }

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
    let serialized =
        serde_json::to_vec(&Value::Object(doc)).map_err(|_| ProbeErrorCode::SubprocessFailed)?;
    if serialized.len() as u64 > MAX_CONFIG_BYTES {
        return Err(ProbeErrorCode::SubprocessFailed);
    }
    let updated = parse_and_validate_e2b_config_bytes(&paths.e2b_config_path, &serialized)
        .map_err(|_| ProbeErrorCode::SubprocessFailed)?;

    let mut abort_outcome: Option<Result<TokenRefreshOutcome, ProbeErrorCode>> = None;
    let save_res = atomic_save(&paths.e2b_config_path, &serialized, |_tmp_path| {
        before_rename_hook();
        let final_bytes = match read_safe_e2b_config_bytes(&paths.e2b_config_path) {
            Ok(b) => b,
            Err(code) => {
                abort_outcome = Some(Err(code));
                return Err("e2b config missing or unsafe before rename".to_owned());
            }
        };
        if final_bytes == raw_bytes {
            return Ok(());
        }
        match parse_and_validate_e2b_config_bytes(&paths.e2b_config_path, &final_bytes) {
            Ok(final_cfg) if !same_config_identity(&final_cfg, &disk_cfg) => {
                abort_outcome = Some(Ok(TokenRefreshOutcome::ScopeChanged(final_cfg)));
            }
            Ok(final_cfg)
                if final_cfg.access_token != disk_cfg.access_token
                    || final_cfg.refresh_token != disk_cfg.refresh_token =>
            {
                abort_outcome = Some(Ok(TokenRefreshOutcome::Fresh(final_cfg)));
            }
            Ok(_) => {
                abort_outcome = Some(Err(ProbeErrorCode::SubprocessFailed));
            }
            Err(code) => {
                abort_outcome = Some(Err(code));
            }
        }
        Err("e2b config changed during temp sync".to_owned())
    });
    if let Some(outcome) = abort_outcome {
        return outcome;
    }
    save_res.map_err(|_| ProbeErrorCode::SubprocessFailed)?;

    if updated.scope_tag != disk_cfg.scope_tag {
        return Ok(TokenRefreshOutcome::ScopeChanged(updated));
    }
    Ok(TokenRefreshOutcome::Fresh(updated))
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
) -> Result<u64, ProbeErrorCode> {
    let Some(pid) = cfg.project_id.as_deref() else {
        return Err(ProbeErrorCode::AuthMissing);
    };
    let domain = cfg.project_domain.as_deref().unwrap_or("e2b.dev");
    let url = format!("https://api.{domain}/v2/sandboxes?state={state}");
    let val = get_json(
        &url,
        &cfg.access_token,
        &[("X-Team-ID", pid)],
        deadline,
        clock,
        http,
    )?;
    val.as_array()
        .map(|a| a.len() as u64)
        .ok_or(ProbeErrorCode::MalformedResponse)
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
        skipped_asleep: false,
    }
}

fn empty_asleep_snapshot(scope_tag: Option<u64>, has_project: bool, now_ms: i64) -> E2bSnapshot {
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
        updated_at_ms: now_ms,
        stale: true,
        diag: None,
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
    probe_e2b_with_env(
        paths,
        initial,
        force_refresh,
        false,
        default_is_display_asleep(),
        deadline,
        clock,
        http,
        || {},
    )
}

pub fn probe_e2b_with_before_rename_hook<F: FnMut()>(
    paths: &ProbePaths,
    initial: &PersistedCacheV1,
    force_refresh: bool,
    deadline: Instant,
    clock: &dyn Clock,
    http: &dyn HttpClient,
    before_rename_hook: F,
) -> E2bProbeResult {
    probe_e2b_with_env(
        paths,
        initial,
        force_refresh,
        false,
        default_is_display_asleep(),
        deadline,
        clock,
        http,
        before_rename_hook,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn probe_e2b_with_env<F: FnMut()>(
    paths: &ProbePaths,
    initial: &PersistedCacheV1,
    force_refresh: bool,
    e2b_bypass_ttl: bool,
    is_display_asleep: bool,
    deadline: Instant,
    clock: &dyn Clock,
    http: &dyn HttpClient,
    mut before_rename_hook: F,
) -> E2bProbeResult {
    let now_ms = clock.now_epoch_ms();
    let trigger = E2bTrigger::from_flags(force_refresh, e2b_bypass_ttl);
    let log_diag = |stage: E2bDiagStage,
                    outcome: E2bDiagOutcome,
                    code: ProbeErrorCode,
                    stage_start: Instant| {
        let elapsed_ms = clock
            .now_instant()
            .saturating_duration_since(stage_start)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        append_e2b_diag(
            &paths.runtime_dir,
            &E2bDiagRecord {
                ts_ms: clock.now_epoch_ms(),
                stage,
                outcome,
                code,
                elapsed_ms,
                display_asleep: is_display_asleep,
                trigger,
            },
        );
    };

    let mut cfg = match read_and_validate_e2b_config(&paths.e2b_config_path) {
        Ok(c) => c,
        Err(code) => {
            return E2bProbeResult {
                snapshot: error_snapshot(None, false, now_ms, code),
                expected_epoch: initial.e2b_switch_epoch,
                should_persist: false,
                skipped_asleep: false,
            };
        }
    };

    if !force_refresh && is_display_asleep {
        let snap = match matching_cached_e2b(initial, paths) {
            Ok(Some(cached)) => cached.to_snapshot(false, None),
            Ok(None) => empty_asleep_snapshot(cfg.scope_tag, cfg.project_id.is_some(), now_ms),
            Err(code) => error_snapshot(cfg.scope_tag, cfg.project_id.is_some(), now_ms, code),
        };
        return E2bProbeResult {
            snapshot: snap,
            expected_epoch: initial.e2b_switch_epoch,
            should_persist: false,
            skipped_asleep: true,
        };
    }

    if !force_refresh
        && !e2b_bypass_ttl
        && let Ok(Some(cached)) = matching_cached_e2b(initial, paths)
        && now_ms.saturating_sub(cached.updated_at_ms)
            < e2b_effective_cache_ttl_ms(cached, cfg.project_id.is_some())
    {
        return E2bProbeResult {
            snapshot: cached.to_snapshot(false, None),
            expected_epoch: initial.e2b_switch_epoch,
            should_persist: false,
            skipped_asleep: false,
        };
    }

    let mut cur_initial = initial.clone();
    let mut refreshed = false;
    let mut restarts = 0_u8;

    loop {
        if restarts > 0
            && let Some(fresh) = load_cache(&paths.cache_file)
        {
            cur_initial = fresh;
        }
        let base_epoch = cur_initial.e2b_switch_epoch;
        let base_scope = cur_initial.e2b_scope_tag;
        let base_ws = cur_initial.e2b_workspace_tag;
        let matching_initial = cfg.scope_tag.and_then(|s| {
            if base_scope == Some(s) {
                base_ws.and_then(|w| {
                    cur_initial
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
            let refresh_start = clock.now_instant();
            match refresh_e2b_token_locked(
                paths,
                &cfg,
                None,
                deadline,
                clock,
                http,
                &mut before_rename_hook,
            ) {
                Ok(TokenRefreshOutcome::Fresh(new_cfg)) => cfg = new_cfg,
                Ok(TokenRefreshOutcome::ScopeChanged(new_cfg)) => {
                    if restarts < 1 {
                        restarts += 1;
                        refreshed = false;
                        cfg = new_cfg;
                        continue;
                    }
                    log_diag(
                        E2bDiagStage::TokenRefresh,
                        E2bDiagOutcome::Failed,
                        ProbeErrorCode::SubprocessFailed,
                        refresh_start,
                    );
                    return fallback_err(None, base_epoch, ProbeErrorCode::SubprocessFailed);
                }
                Err(code) => {
                    log_diag(
                        E2bDiagStage::TokenRefresh,
                        E2bDiagOutcome::Failed,
                        code,
                        refresh_start,
                    );
                    return fallback_err(matching_initial, base_epoch, code);
                }
            }
        }

        let fetch_or_refresh = |stage: E2bDiagStage,
                                url: &str,
                                cfg: &mut ValidatedE2bConfig,
                                refreshed: &mut bool,
                                hook: &mut dyn FnMut()|
         -> FetchOutcome {
            let stage_start = clock.now_instant();
            match get_json(url, &cfg.access_token, &[], deadline, clock, http) {
                Ok(v) => FetchOutcome::Ok(v),
                Err(ProbeErrorCode::HttpUnauthorized) if !*refreshed => {
                    *refreshed = true;
                    let refresh_start = clock.now_instant();
                    match refresh_e2b_token_locked(
                        paths,
                        cfg,
                        Some(&cfg.access_token),
                        deadline,
                        clock,
                        http,
                        hook,
                    ) {
                        Ok(TokenRefreshOutcome::Fresh(new_cfg)) => {
                            *cfg = new_cfg;
                            match get_json(url, &cfg.access_token, &[], deadline, clock, http) {
                                Ok(v) => {
                                    log_diag(
                                        stage,
                                        E2bDiagOutcome::Recovered401,
                                        ProbeErrorCode::HttpUnauthorized,
                                        stage_start,
                                    );
                                    FetchOutcome::Ok(v)
                                }
                                Err(code) => {
                                    log_diag(stage, E2bDiagOutcome::Failed, code, stage_start);
                                    FetchOutcome::Err(code)
                                }
                            }
                        }
                        Ok(TokenRefreshOutcome::ScopeChanged(new_cfg)) => {
                            FetchOutcome::ScopeChanged(Box::new(new_cfg))
                        }
                        Err(code) => {
                            log_diag(
                                E2bDiagStage::TokenRefresh,
                                E2bDiagOutcome::Failed,
                                code,
                                refresh_start,
                            );
                            FetchOutcome::Err(code)
                        }
                    }
                }
                Err(code) => {
                    log_diag(stage, E2bDiagOutcome::Failed, code, stage_start);
                    FetchOutcome::Err(code)
                }
            }
        };

        let me_val = match fetch_or_refresh(
            E2bDiagStage::FetchMe,
            "https://workspace-api.e2b.dev/v1/me",
            &mut cfg,
            &mut refreshed,
            &mut before_rename_hook,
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
                    let disk_ok = read_and_validate_e2b_config(&paths.e2b_config_path)
                        .ok()
                        .and_then(|d| d.scope_tag)
                        == cfg.scope_tag;
                    if !disk_ok {
                        return;
                    }
                    let unattributed_purge = cfg.scope_tag.is_none()
                        && (latest.e2b.is_some()
                            || latest.e2b_scope_tag.is_some()
                            || latest.e2b_workspace_tag.is_some());
                    let same_base = (
                        latest.e2b_switch_epoch,
                        latest.e2b_scope_tag,
                        latest.e2b_workspace_tag,
                    ) == (base_epoch, base_scope, base_ws);
                    if same_base || latest.e2b_scope_tag != cfg.scope_tag || unattributed_purge {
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
        if cfg.scope_tag.is_none() {
            let _ = update_cache_locked(&paths.cache_file, |latest| {
                let disk_unattributed = matches!(
                    read_and_validate_e2b_config(&paths.e2b_config_path),
                    Ok(d) if d.scope_tag.is_none()
                );
                if disk_unattributed
                    && (latest.e2b.is_some()
                        || latest.e2b_scope_tag.is_some()
                        || latest.e2b_workspace_tag.is_some())
                {
                    latest.e2b_scope_tag = None;
                    latest.e2b_workspace_tag = None;
                    latest.e2b = None;
                    latest.e2b_switch_epoch = latest.e2b_switch_epoch.wrapping_add(1);
                    expected_epoch = latest.e2b_switch_epoch;
                }
            });
        } else {
            let needs_slot_sync = base_scope != cfg.scope_tag
                || base_ws != Some(ws_tag)
                || cur_initial.e2b.as_ref().is_some_and(|old| {
                    Some(old.scope_tag) != cfg.scope_tag || old.workspace_tag != ws_tag
                });
            if needs_slot_sync {
                usable_stale = None;
                let _ = update_cache_locked(&paths.cache_file, |latest| {
                    let disk_ok = read_and_validate_e2b_config(&paths.e2b_config_path)
                        .ok()
                        .and_then(|d| d.scope_tag)
                        == cfg.scope_tag;
                    if !disk_ok {
                        return;
                    }
                    if latest.e2b_scope_tag == cfg.scope_tag
                        && latest.e2b_workspace_tag == Some(ws_tag)
                    {
                        expected_epoch = latest.e2b_switch_epoch;
                        if latest.e2b.as_ref().is_some_and(|old| {
                            Some(old.scope_tag) != cfg.scope_tag || old.workspace_tag != ws_tag
                        }) {
                            latest.e2b = None;
                        }
                    } else if latest.e2b_scope_tag != cfg.scope_tag
                        || latest.e2b_switch_epoch == base_epoch
                    {
                        latest.e2b_switch_epoch = latest.e2b_switch_epoch.wrapping_add(1);
                        latest.e2b_scope_tag = cfg.scope_tag;
                        latest.e2b_workspace_tag = Some(ws_tag);
                        latest.e2b = None;
                        expected_epoch = latest.e2b_switch_epoch;
                    }
                });
            }
        }

        let credit_url = format!("https://workspace-api.e2b.dev/v1/workspaces/{ws_id}/credit");
        let usage_url =
            format!("https://workspace-api.e2b.dev/v1/workspaces/{ws_id}/usage?grain=day");
        let invoices_url = format!("https://workspace-api.e2b.dev/v1/workspaces/{ws_id}/invoices");

        let credit_val = match fetch_or_refresh(
            E2bDiagStage::FetchCredit,
            &credit_url,
            &mut cfg,
            &mut refreshed,
            &mut before_rename_hook,
        ) {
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

        let usage_val = match fetch_or_refresh(
            E2bDiagStage::FetchUsage,
            &usage_url,
            &mut cfg,
            &mut refreshed,
            &mut before_rename_hook,
        ) {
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

        let invoices = if deadline.saturating_duration_since(clock.now_instant())
            >= E2B_OPTIONAL_MIN_REMAINING
        {
            match fetch_or_refresh(
                E2bDiagStage::FetchInvoices,
                &invoices_url,
                &mut cfg,
                &mut refreshed,
                &mut before_rename_hook,
            ) {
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
            }
        } else {
            Vec::new()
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

        let query_sandbox_optional = |state: &str| -> Option<u64> {
            if deadline.saturating_duration_since(clock.now_instant()) < E2B_OPTIONAL_MIN_REMAINING
            {
                return None;
            }
            let sb_start = clock.now_instant();
            match query_sandbox_count(&cfg, state, deadline, clock, http) {
                Ok(n) => Some(n),
                Err(code) => {
                    log_diag(
                        E2bDiagStage::FetchSandboxes,
                        E2bDiagOutcome::Failed,
                        code,
                        sb_start,
                    );
                    None
                }
            }
        };

        let (running_sandboxes, paused_sandboxes) = if cfg.project_id.is_some() {
            (
                query_sandbox_optional("running"),
                query_sandbox_optional("paused"),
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
            skipped_asleep: false,
        };
    }
}
