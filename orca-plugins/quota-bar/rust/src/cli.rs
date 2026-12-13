use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;

use crate::agy_models::{
    self, AgModelSelectionV1, PersistedModelStatsV1, load_cached_model_stats,
    resolve_effective_ag_tag, summarize_scope,
};
use crate::antigravity::{is_supported_agy_version, parse_agy_version, probe_antigravity_since};
use crate::cache::{
    PersistedAgCacheV1, PersistedCacheV1, PersistedCodexCacheV1, PersistedKiroCacheV1, load_cache,
    update_cache_locked_with_id,
};
use crate::codex::{load_codex_auth, probe_codex, probe_codex_since};
use crate::format::{
    compose_antigravity_item, format_antigravity_item, format_codex_item, format_kiro_item,
    format_opencode_item,
};
use crate::http_curl::{
    Clock, CurlHttpClient, HttpClient, OsSubprocessRunner, SubprocessRunner, SystemClock,
};
use crate::kiro::{probe_kiro, read_kiro_auth};
use crate::model::{
    CollectConfig, CollectItems, CollectOutput, DisplayMode, ProbePaths, ProviderTab,
};
use crate::orca_accounts::{Accounts, Host, list_accounts};
use crate::orca_readings::{extract_antigravity_by_tag, extract_codex_by_tag, load_orca_readings};
use crate::telemetry_cache as telemetry;
use std::time::Instant;

pub(crate) const GLOBAL_BUDGET: Duration = Duration::from_secs(20);

type Diagnostic = (bool, Option<crate::model::ProbeErrorCode>);
#[derive(Default)]
struct Health {
    ag: Diagnostic,
    cx: Diagnostic,
    kiro: Diagnostic,
}

/// A cached-only refresh never starts the CLI, even when the account list is unavailable.
fn render(
    cache: &PersistedCacheV1,
    cfg: &CollectConfig,
    now: i64,
    readings: Option<&serde_json::Value>,
    health: Health,
    paths: &ProbePaths,
    stats: Option<&PersistedModelStatsV1>,
) -> CollectOutput {
    let ag = cache
        .antigravity
        .as_ref()
        .map(|c| c.to_snapshot(health.ag.0, health.ag.1))
        .filter(|s| s.has_any_pool())
        .or_else(|| {
            readings
                .filter(|_| !cache.ag_unbound())
                .and_then(|v| extract_antigravity_by_tag(v, cache.ag_account_tag))
        });
    let cx = cache
        .codex
        .as_ref()
        .map(|c| c.to_snapshot(health.cx.0, health.cx.1))
        .filter(|s| s.has_any_window())
        .or_else(|| {
            readings
                .filter(|_| !cache.codex_unbound())
                .and_then(|v| extract_codex_by_tag(v, cache.codex_account_tag))
        });
    let kiro = cache
        .kiro
        .as_ref()
        .map(|c| c.to_snapshot(health.kiro.0, health.kiro.1));
    let model = stats.map(|s| summarize_scope(s, resolve_effective_ag_tag(s, cache)));
    let mut raw_ag = format_antigravity_item(ag.as_ref(), cfg.enable_agy, cfg, now);
    let mut codex_item = format_codex_item(cx.as_ref(), cfg.enable_codex, cfg, now);
    let mut kiro_item = format_kiro_item(kiro.as_ref(), cfg.enable_kiro, cfg, now);
    for (item, h) in [
        (&mut raw_ag, health.ag),
        (&mut codex_item, health.cx),
        (&mut kiro_item, health.kiro),
    ] {
        if item.tooltip == "Unavailable"
            && let Some(code) = h.1
        {
            item.tooltip = format!("Unavailable ({})", code.as_code());
        }
    }
    let (ag_item, ag_quota_text, ag_model_badge, ag_model_tooltip) =
        compose_antigravity_item(&raw_ag, model.as_ref(), cfg);
    let ag_scope_key = Some(format!(
        "{}:{}",
        cache.ag_switch_epoch,
        cache
            .ag_account_tag
            .map_or_else(|| "none".to_owned(), |t| format!("{t:016x}"))
    ));
    let ag_ephemeral_degraded = cfg.enable_agy
        && (health.ag.0
            || health.ag.1.is_some()
            || ag.as_ref().is_some_and(|s| s.stale || s.diag.is_some()));
    CollectOutput {
        updated_at_ms: now,
        cache_write_id: None,
        telemetry_write_id: None,
        ag_scope_key,
        ag_ephemeral_degraded,
        ag_quota_text,
        ag_quota_tooltip: cfg.enable_agy.then_some(raw_ag.tooltip),
        ag_quota_tone: cfg.enable_agy.then_some(raw_ag.tone),
        ag_model_badge,
        ag_model_tooltip,
        items: CollectItems {
            antigravity: ag_item,
            codex: codex_item,
            kiro: kiro_item,
            opencode: format_opencode_item(
                telemetry::opencode_badge(paths).as_ref(),
                cfg.enable_opencode,
            ),
            session: crate::format::format_session_item(
                telemetry::badge(paths).as_ref(),
                cfg.enable_session,
            ),
        },
    }
}

fn lazy_readings_for_missing_quotas(
    cache: &PersistedCacheV1,
    cfg: &CollectConfig,
    path: &Path,
) -> Option<serde_json::Value> {
    let missing = cfg.enable_agy && cache.antigravity.is_none() && !cache.ag_unbound()
        || cfg.enable_codex && cache.codex.is_none() && !cache.codex_unbound();
    missing.then(|| load_orca_readings(path)).flatten()
}

pub fn collect_all(
    cfg: &CollectConfig,
    paths: &ProbePaths,
    clock: &dyn Clock,
    runner: &dyn SubprocessRunner,
    http: &dyn HttpClient,
) -> CollectOutput {
    let initial = load_cache(&paths.cache_file).unwrap_or_default();
    if cfg.cached_only || cfg.models_only {
        let stats = cfg.enable_agy_model.then(|| {
            if cfg.cached_only {
                load_cached_model_stats(paths).unwrap_or_default()
            } else {
                agy_models::collect_model_stats(paths, clock, clock.now_instant() + GLOBAL_BUDGET)
            }
        });
        let initial = if cfg.cached_only {
            initial
        } else {
            load_cache(&paths.cache_file).unwrap_or(initial)
        };
        let readings = lazy_readings_for_missing_quotas(&initial, cfg, &paths.orca_usage_readings);
        return render(
            &initial,
            cfg,
            clock.now_epoch_ms(),
            readings.as_ref(),
            Health::default(),
            paths,
            stats.as_ref(),
        );
    }
    let deadline = clock.now_instant() + GLOBAL_BUDGET;
    let stats = cfg
        .enable_agy_model
        .then(|| load_cached_model_stats(paths).unwrap_or_default());
    let list = if cfg.enable_agy || cfg.enable_agy_model || cfg.enable_codex {
        list_accounts(paths, runner).ok()
    } else {
        None
    };
    collect_scoped(
        &Host {
            paths,
            cfg,
            clock,
            runner,
            http,
        },
        initial,
        stats,
        list.as_ref(),
        deadline,
    )
}

/// Capture both epochs BEFORE querying the host. A delayed A result must not become B's,
/// including the A -> B -> A case. Other providers can still make independent progress.
pub(crate) fn collect_scoped(
    host: &Host<'_>,
    initial: PersistedCacheV1,
    initial_stats: Option<PersistedModelStatsV1>,
    list: Option<&Accounts>,
    deadline: Instant,
) -> CollectOutput {
    let Host {
        paths,
        cfg,
        clock,
        runner,
        http,
    } = *host;
    let readings = load_orca_readings(&paths.orca_usage_readings);
    let ag_row = list.and_then(|l| l.active(ProviderTab::Antigravity));
    let cx_row = list.and_then(|l| l.active(ProviderTab::Codex));
    let now = clock.now_epoch_ms();
    let mut scope = initial.clone();
    for (provider, enabled) in [
        (ProviderTab::Antigravity, cfg.enable_agy),
        (ProviderTab::Codex, cfg.enable_codex),
    ] {
        if !enabled {
            continue;
        }
        let current = match provider {
            ProviderTab::Antigravity => scope.ag_account_tag,
            _ => scope.codex_account_tag,
        };
        match list.and_then(|l| l.selected_tag(provider)) {
            Some(Some(tag)) if Some(tag) != current => scope.switch(provider, tag, now),
            Some(None) if current.is_some() => scope.unbind(provider, now),
            _ => {}
        }
    }
    let (ag, cx, kiro, telemetry_write_id, scan) = std::thread::scope(|threads| {
        let view = threads.spawn(|| {
            telemetry::refresh(
                paths,
                list,
                false,
                now,
                deadline.min(Instant::now() + Duration::from_secs(6)),
            )
        });
        let models = initial_stats.map(|base| {
            threads.spawn(move || agy_models::scan_sources(paths, base, clock, deadline))
        });
        let a = threads.spawn(|| {
            if !cfg.enable_agy {
                return None;
            }
            if scope.ag_account_tag.is_none() {
                let unbound = scope.ag_unbound();
                return probe_antigravity_since(
                    paths,
                    scope.antigravity.as_ref(),
                    readings.as_ref().filter(|_| !unbound),
                    cfg.force_refresh,
                    deadline,
                    clock,
                    runner,
                    if unbound { scope.ag_switched_at_ms } else { 0 },
                );
            }
            let row = ag_row?;
            let local = if row.global_matches {
                probe_antigravity_since(
                    paths,
                    scope.antigravity.as_ref(),
                    None,
                    cfg.force_refresh,
                    deadline,
                    clock,
                    runner,
                    scope.ag_switched_at_ms,
                )
                .filter(|s| s.has_any_pool())
            } else {
                None
            };
            local
                .into_iter()
                .chain(row.ag.clone())
                .chain(
                    readings
                        .as_ref()
                        .and_then(|v| extract_antigravity_by_tag(v, scope.ag_account_tag)),
                )
                .max_by_key(|s| s.updated_at_ms)
        });
        let c = threads.spawn(|| {
            if !cfg.enable_codex {
                return None;
            }
            if scope.codex_account_tag.is_none() {
                let unbound = scope.codex_unbound();
                return probe_codex_since(
                    paths,
                    scope.codex.as_ref(),
                    readings.as_ref().filter(|_| !unbound),
                    cfg.force_refresh,
                    deadline,
                    clock,
                    http,
                    if unbound {
                        scope.codex_switched_at_ms
                    } else {
                        0
                    },
                );
            }
            let row = cx_row?;
            let local = crate::codex::paths_for_account(paths, row).and_then(|scoped| {
                probe_codex(
                    &scoped,
                    scope.codex.as_ref(),
                    None,
                    cfg.force_refresh,
                    deadline,
                    clock,
                    http,
                )
                .filter(|s| s.has_any_window())
            });
            local
                .into_iter()
                .chain(row.codex.clone())
                .chain(
                    readings
                        .as_ref()
                        .and_then(|v| extract_codex_by_tag(v, scope.codex_account_tag)),
                )
                .max_by_key(|s| s.updated_at_ms)
        });
        let k = threads.spawn(|| {
            if !cfg.enable_kiro {
                return None;
            }
            probe_kiro(
                paths,
                initial.kiro.as_ref(),
                cfg.force_refresh,
                deadline,
                clock,
                runner,
                http,
            )
        });
        (
            a.join().ok().flatten(),
            c.join().ok().flatten(),
            k.join().ok().flatten(),
            view.join().ok().flatten(),
            models.and_then(|t| t.join().ok()),
        )
    });

    let (merged, cache_write_id) = update_cache_locked_with_id(&paths.cache_file, |latest| {
        if cfg.enable_agy
            && (latest.ag_switch_epoch, latest.ag_account_tag)
                == (initial.ag_switch_epoch, initial.ag_account_tag)
        {
            match scope.ag_account_tag {
                Some(tag) if Some(tag) != latest.ag_account_tag => {
                    latest.switch(ProviderTab::Antigravity, tag, now)
                }
                None if latest.ag_account_tag.is_some() => {
                    latest.unbind(ProviderTab::Antigravity, now)
                }
                _ => {}
            }
            if latest.antigravity.is_none()
                && !latest.ag_unbound()
                && latest.ag_account_tag.is_some()
                && let Some(s) = readings
                    .as_ref()
                    .and_then(|v| extract_antigravity_by_tag(v, latest.ag_account_tag))
            {
                latest.antigravity = Some(PersistedAgCacheV1::from_snapshot(&s));
            }
            if let Some(s) = &ag
                && s.has_any_pool()
                && (!s.stale || latest.ag_account_tag.is_some())
                && latest
                    .antigravity
                    .as_ref()
                    .is_none_or(|old| old.updated_at_ms <= s.updated_at_ms)
            {
                latest.antigravity = Some(PersistedAgCacheV1::from_snapshot(s));
            }
        }
        if cfg.enable_codex
            && (latest.codex_switch_epoch, latest.codex_account_tag)
                == (initial.codex_switch_epoch, initial.codex_account_tag)
        {
            match scope.codex_account_tag {
                Some(tag) if Some(tag) != latest.codex_account_tag => {
                    latest.switch(ProviderTab::Codex, tag, now)
                }
                None if latest.codex_account_tag.is_some() => {
                    latest.unbind(ProviderTab::Codex, now)
                }
                _ => {}
            }
            if latest.codex.is_none()
                && !latest.codex_unbound()
                && latest.codex_account_tag.is_some()
                && let Some(s) = readings
                    .as_ref()
                    .and_then(|v| extract_codex_by_tag(v, latest.codex_account_tag))
            {
                latest.codex = Some(PersistedCodexCacheV1::from_snapshot(&s));
            }
            if let Some(s) = &cx
                && s.has_any_window()
                && (!s.stale || latest.codex_account_tag.is_some())
                && latest
                    .codex
                    .as_ref()
                    .is_none_or(|old| old.updated_at_ms <= s.updated_at_ms)
            {
                latest.codex = Some(PersistedCodexCacheV1::from_snapshot(s));
            }
        }
        if let Some(s) = &kiro
            && !s.stale
            && s.diag.is_none()
            && latest
                .kiro
                .as_ref()
                .is_none_or(|old| old.updated_at_ms <= s.updated_at_ms)
        {
            latest.kiro = Some(PersistedKiroCacheV1::from_snapshot(s));
        }
    })
    .unwrap_or_else(|_| (load_cache(&paths.cache_file).unwrap_or_default(), None));
    let stats = scan.map(|scan| {
        let selected = match list.and_then(|l| l.selected_tag(ProviderTab::Antigravity)) {
            None => AgModelSelectionV1::Unknown,
            Some(None) => AgModelSelectionV1::Unbound,
            Some(Some(tag)) => AgModelSelectionV1::Bound(tag),
        };
        agy_models::commit_scan(paths, scan, &initial, selected, clock.now_epoch_ms())
    });
    let merged = if stats.is_some() {
        load_cache(&paths.cache_file).unwrap_or(merged)
    } else {
        merged
    };
    // Health is ephemeral. Only carry a stale/diagnostic flag across the lock if
    // both the scope and exact stored snapshot still match. Never render the
    // pre-lock probe's quota fields, even for a delayed A -> B -> A response.
    let mut health = Health::default();
    if (scope.ag_switch_epoch, scope.ag_account_tag)
        == (merged.ag_switch_epoch, merged.ag_account_tag)
        && let Some(s) = ag
        && (merged.antigravity.is_none() && !s.has_any_pool()
            || merged.antigravity.as_ref() == Some(&PersistedAgCacheV1::from_snapshot(&s)))
    {
        health.ag = (s.stale, s.diag);
    }
    if (scope.codex_switch_epoch, scope.codex_account_tag)
        == (merged.codex_switch_epoch, merged.codex_account_tag)
        && let Some(s) = cx
        && (merged.codex.is_none() && !s.has_any_window()
            || merged.codex.as_ref() == Some(&PersistedCodexCacheV1::from_snapshot(&s)))
    {
        health.cx = (s.stale, s.diag);
    }
    if let Some(s) = kiro
        && (merged.kiro.is_none()
            || merged.kiro.as_ref() == Some(&PersistedKiroCacheV1::from_snapshot(&s)))
    {
        health.kiro = (s.stale, s.diag);
    }
    let mut output = render(
        &merged,
        cfg,
        clock.now_epoch_ms(),
        readings.as_ref(),
        health,
        paths,
        stats.as_ref(),
    );
    output.telemetry_write_id = telemetry_write_id;
    output.cache_write_id = cache_write_id;
    output
}

fn parse_bool_flag(val: &str) -> Option<bool> {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn run_collect_cmd(args: &[String], open: bool, session: bool) -> i32 {
    let mut provider = None;
    let mut cfg = CollectConfig::default();
    let mut paths = ProbePaths::default_from_env();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--provider" if open => {
                provider = args.get(i + 1).and_then(|raw| ProviderTab::from_arg(raw));
                if provider.is_none() {
                    return 2;
                }
                i += 2;
            }
            "--display" => {
                let Some(v) = args.get(i + 1) else { return 2 };
                cfg.display_mode = match v.as_str() {
                    "remaining" => DisplayMode::Remaining,
                    "used" => DisplayMode::Used,
                    _ => return 2,
                };
                i += 2;
            }
            "--warn-remaining-pct" => {
                let Some(v) = args.get(i + 1).and_then(|s| s.parse::<u8>().ok()) else {
                    return 2;
                };
                cfg.warn_remaining_pct = v.clamp(1, 99);
                i += 2;
            }
            "--danger-remaining-pct" => {
                let Some(v) = args.get(i + 1).and_then(|s| s.parse::<u8>().ok()) else {
                    return 2;
                };
                cfg.danger_remaining_pct = v.clamp(0, 99);
                i += 2;
            }
            "--models-only" if !open => {
                cfg.models_only = true;
                i += 1;
            }
            flag if flag.starts_with("--enable-") => {
                let Some(v) = args.get(i + 1).and_then(|s| parse_bool_flag(s)) else {
                    return 2;
                };
                match flag {
                    "--enable-agy" => cfg.enable_agy = v,
                    "--enable-agy-model" => cfg.enable_agy_model = v,
                    "--enable-codex" => cfg.enable_codex = v,
                    "--enable-kiro" => cfg.enable_kiro = v,
                    "--enable-opencode" => cfg.enable_opencode = v,
                    "--enable-session" => cfg.enable_session = v,
                    _ => return 2,
                }
                i += 2;
            }
            "--orca-profile-db"
            | "--orca-session-db"
            | "--orca-orchestration-db"
            | "--orca-agy-sessions-dir"
            | "--agy-cli-dir"
            | "--kiro-sessions-dir"
            | "--codex-sessions-dir"
            | "--opencode-db"
            | "--opencode-config"
                if !open =>
            {
                let Some(v) = args.get(i + 1).map(PathBuf::from) else {
                    return 2;
                };
                if !v.is_absolute() {
                    return 2;
                }
                match args[i].as_str() {
                    "--orca-profile-db" => paths.orca_profile_db = v,
                    "--orca-session-db" => paths.orca_session_db = v,
                    "--orca-orchestration-db" => paths.orca_orchestration_db = v,
                    "--orca-agy-sessions-dir" => paths.orca_agy_sessions_dir = v,
                    "--agy-cli-dir" => paths.agy_cli_dir = v,
                    "--kiro-sessions-dir" => paths.kiro_sessions_dir = v,
                    "--opencode-db" => paths.opencode_db_path = v,
                    "--opencode-config" => paths.opencode_config_path = v,
                    _ => paths.codex_session_dirs = vec![v],
                }
                i += 2;
            }
            "--force-refresh" => {
                cfg.force_refresh = true;
                i += 1;
            }
            "--cached-only" => {
                cfg.cached_only = true;
                i += 1;
            }
            "--cache-file" => {
                let Some(v) = args.get(i + 1) else { return 2 };
                paths.cache_file = PathBuf::from(v);
                i += 2;
            }
            "-h" | "--help" => {
                println!(
                    "usage: quota-bar-probe collect [--display remaining|used] [--warn-remaining-pct 1..99] [--danger-remaining-pct 0..99] [--enable-agy true|false] [--enable-codex true|false] [--enable-kiro true|false] [--enable-opencode true|false] [--enable-session true|false] [--enable-agy-model true|false] [--force-refresh|--cached-only|--models-only] [--cache-file PATH]"
                );
                return 0;
            }
            _ => return 2,
        }
    }

    let modes = u8::from(cfg.force_refresh) + u8::from(cfg.cached_only) + u8::from(cfg.models_only);
    if modes > 1 || (session && modes != 0) {
        return 2;
    }
    if cfg.danger_remaining_pct > cfg.warn_remaining_pct {
        cfg.danger_remaining_pct = cfg.warn_remaining_pct;
    }

    if open {
        let Some(tab) = provider else { return 2 };
        if !cfg!(target_os = "macos") {
            return 2;
        }
        return i32::from(
            crate::popover_ipc::popover_open_client(&paths.runtime_dir, tab, &cfg).is_err(),
        );
    }
    let clock = SystemClock;
    let runner = OsSubprocessRunner;
    let http = CurlHttpClient::new(&runner);
    let output = if session {
        let now = clock.now_epoch_ms();
        let id = telemetry::refresh(
            &paths,
            None,
            true,
            now,
            Instant::now() + Duration::from_secs(3),
        );
        let mut out = render(
            &load_cache(&paths.cache_file).unwrap_or_default(),
            &cfg,
            now,
            None,
            Health::default(),
            &paths,
            load_cached_model_stats(&paths).as_ref(),
        );
        out.telemetry_write_id = id;
        out
    } else {
        collect_all(&cfg, &paths, &clock, &runner, &http)
    };
    match serde_json::to_string(&output) {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(_) => 1,
    }
}

fn run_doctor_cmd(args: &[String]) -> i32 {
    let mut as_json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            "-h" | "--help" => {
                println!("usage: quota-bar-probe doctor [--json]");
                return 0;
            }
            _ => return 2,
        }
    }

    let paths = ProbePaths::default_from_env();
    let clock = SystemClock;
    let runner = OsSubprocessRunner;

    let (agy_available, agy_version_supported) =
        match runner.run("agy", &["--version"], &[], None, Duration::from_secs(3)) {
            Ok(out) if out.status_code == Some(0) => {
                let ver = parse_agy_version(&String::from_utf8_lossy(&out.stdout));
                (true, ver.is_some_and(is_supported_agy_version))
            }
            _ => (false, false),
        };

    let codex_auth_readable = load_codex_auth(&paths.codex_auth_files).is_some();

    let (kiro_db_readable, kiro_token_valid) = match read_kiro_auth(&paths.kiro_db_path) {
        Ok(auth) => {
            let now_ms = clock.now_epoch_ms();
            let valid = auth
                .expires_at_ms
                .is_none_or(|exp| exp.saturating_sub(now_ms) > 30_000);
            (true, valid)
        }
        Err(_) => (
            fs::symlink_metadata(&paths.kiro_db_path).is_ok_and(|m| m.is_file()),
            false,
        ),
    };

    let orca_readings_readable = load_orca_readings(&paths.orca_usage_readings).is_some();
    let cache_present = load_cache(&paths.cache_file).is_some();
    let opencode_db_readable =
        crate::telemetry_orca_session::readonly(&paths.opencode_db_path).is_some();

    let agy_model_stats_present = load_cached_model_stats(&paths).is_some();
    let report = json!({
        "orca_profile_db":paths.orca_profile_db.is_file(),"orca_session_db":paths.orca_session_db.is_file(),"kiro_sessions_dir":paths.kiro_sessions_dir.is_dir(),"telemetry_snapshot":paths.telemetry_snapshot_file.is_file(),
        "agy_model_stats_present":agy_model_stats_present,
        "agy_cli_available": agy_available,
        "agy_version_supported": agy_version_supported,
        "codex_auth_readable": codex_auth_readable,
        "kiro_db_readable": kiro_db_readable,
        "kiro_token_valid": kiro_token_valid,
        "opencode_db_readable": opencode_db_readable,
        "orca_readings_readable": orca_readings_readable,
        "cache_present": cache_present,
        "ide_font_hint": "Geist, QuotaBarIcons (local.quota-bar)",
    });

    if as_json {
        if let Ok(s) = serde_json::to_string_pretty(&report) {
            println!("{s}");
        }
        return 0;
    }

    println!("quota-bar-probe doctor (redacted diagnostics):");
    println!("  agy CLI available      : {agy_available}");
    println!("  agy version >= 1.1.11  : {agy_version_supported}");
    println!("  codex auth readable    : {codex_auth_readable}");
    println!("  kiro sqlite readable   : {kiro_db_readable}");
    println!("  kiro token valid       : {kiro_token_valid}");
    println!("  opencode db readable   : {opencode_db_readable}");
    println!("  orca readings readable : {orca_readings_readable}");
    println!("  cache-v1 present       : {cache_present}");
    println!("  model stats present    : {agy_model_stats_present}");
    println!(
        "  Orca IDE font hint     : Settings -> Appearance -> IDE font -> Geist, QuotaBarIcons (local.quota-bar)"
    );
    0
}

pub fn run_cli<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let list: Vec<String> = args.into_iter().map(Into::into).collect();
    let Some(cmd) = list.first().map(String::as_str) else {
        println!(
            "usage: quota-bar-probe <collect|refresh-session|doctor|popover-open|popover-close> [options]"
        );
        return 2;
    };
    match cmd {
        "collect" => run_collect_cmd(&list[1..], false, false),
        "refresh-session" => run_collect_cmd(&list[1..], false, true),
        "popover-open" => run_collect_cmd(&list[1..], true, false),
        "popover-close" if list.len() == 1 => i32::from(
            crate::popover_ipc::popover_close_client(&ProbePaths::default_from_env().runtime_dir)
                .is_err(),
        ),
        #[cfg(target_os = "macos")]
        "popover-daemon" if list.len() == 3 && list[1] == "--runtime-dir" => {
            let paths = ProbePaths::default_from_env();
            if paths.runtime_dir != std::path::Path::new(&list[2]) {
                return 2;
            }
            crate::popover_macos::run(paths)
        }
        "doctor" => run_doctor_cmd(&list[1..]),
        "-h" | "--help" => {
            println!(
                "usage: quota-bar-probe <collect|refresh-session|doctor|popover-open|popover-close> [options]"
            );
            0
        }
        _ => 2,
    }
}
