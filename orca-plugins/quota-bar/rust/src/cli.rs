use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::agy_models::{
    self, AgModelSelectionV1, PersistedModelStatsV1, load_cached_model_stats,
    resolve_effective_ag_tag, summarize_scope,
};
use crate::antigravity::probe_antigravity_since;
use crate::cache::{
    PersistedAgCacheV1, PersistedCacheV1, PersistedCodexCacheV1, PersistedE2bCacheV1,
    PersistedKiroCacheV1, load_cache, update_cache_locked_with_id,
};
use crate::codex::{probe_codex, probe_codex_since};
use crate::e2b::{
    commit_e2b_snapshot, default_is_display_asleep, matching_cached_e2b, probe_e2b_with_env,
};
use crate::format::{
    compose_antigravity_item, format_antigravity_item, format_codex_item, format_e2b_item,
    format_kiro_item, format_opencode_item,
};
use crate::http_curl::{
    Clock, CurlHttpClient, HttpClient, OsSubprocessRunner, SubprocessRunner, SystemClock,
};
use crate::kiro::probe_kiro;
use crate::model::{
    CollectConfig, CollectItems, CollectOutput, DisplayMode, E2bSnapshot, ProbePaths, ProviderTab,
};
use crate::orca_accounts::{Accounts, Host, list_accounts};
use crate::orca_readings::{extract_antigravity_by_tag, extract_codex_by_tag, load_orca_readings};
use crate::telemetry_cache as telemetry;

pub(crate) const GLOBAL_BUDGET: Duration = Duration::from_secs(28);

type Diagnostic = (bool, Option<crate::model::ProbeErrorCode>);
#[derive(Default)]
struct Health {
    ag: Diagnostic,
    cx: Diagnostic,
    kiro: Diagnostic,
    e2b: Diagnostic,
    e2b_ephemeral: Option<E2bSnapshot>,
    e2b_skipped_asleep: bool,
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
    let (e2b_snap, e2b_diag) = if let Some(ephem) = health.e2b_ephemeral {
        let diag = ephem.diag.or(health.e2b.1);
        (Some(ephem), (health.e2b.0, diag))
    } else if cfg.enable_e2b {
        match matching_cached_e2b(cache, paths) {
            Ok(Some(c)) => (Some(c.to_snapshot(health.e2b.0, health.e2b.1)), health.e2b),
            Ok(None) => (None, health.e2b),
            Err(code) => (None, (health.e2b.0, health.e2b.1.or(Some(code)))),
        }
    } else {
        (None, health.e2b)
    };
    let model = stats.map(|s| summarize_scope(s, resolve_effective_ag_tag(s, cache)));
    let mut raw_ag = format_antigravity_item(ag.as_ref(), cfg.enable_agy, cfg, now);
    let mut codex_item = format_codex_item(cx.as_ref(), cfg.enable_codex, cfg, now);
    let mut kiro_item = format_kiro_item(kiro.as_ref(), cfg.enable_kiro, cfg, now);
    let mut e2b_item = format_e2b_item(e2b_snap.as_ref(), cfg.enable_e2b, cfg, now);
    for (item, h) in [
        (&mut raw_ag, health.ag),
        (&mut codex_item, health.cx),
        (&mut kiro_item, health.kiro),
        (&mut e2b_item, e2b_diag),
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
        e2b_skipped_asleep: health.e2b_skipped_asleep,
        items: CollectItems {
            antigravity: ag_item,
            codex: codex_item,
            kiro: kiro_item,
            opencode: format_opencode_item(
                telemetry::opencode_badge(paths).as_ref(),
                cfg.enable_opencode,
            ),
            e2b: e2b_item,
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
    collect_all_with_display_asleep(cfg, paths, clock, runner, http, default_is_display_asleep())
}

pub fn collect_all_with_display_asleep(
    cfg: &CollectConfig,
    paths: &ProbePaths,
    clock: &dyn Clock,
    runner: &dyn SubprocessRunner,
    http: &dyn HttpClient,
    is_display_asleep: bool,
) -> CollectOutput {
    let initial = load_cache(&paths.cache_file).unwrap_or_default();
    if cfg.cached_only || cfg.models_only {
        let stats = if cfg.cached_only {
            cfg.enable_agy_model
                .then(|| load_cached_model_stats(paths).unwrap_or_default())
        } else {
            (cfg.enable_agy || cfg.enable_agy_model).then(|| {
                agy_models::collect_model_stats(paths, clock, clock.now_instant() + GLOBAL_BUDGET)
            })
        };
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
    let stats = (cfg.enable_agy || cfg.enable_agy_model)
        .then(|| load_cached_model_stats(paths).unwrap_or_default());
    let list = if cfg.enable_agy || cfg.enable_agy_model || cfg.enable_codex {
        list_accounts(paths, runner).ok()
    } else {
        None
    };
    collect_scoped_with_display_asleep(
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
        is_display_asleep,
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
    collect_scoped_with_display_asleep(
        host,
        initial,
        initial_stats,
        list,
        deadline,
        default_is_display_asleep(),
    )
}

fn collect_scoped_with_display_asleep(
    host: &Host<'_>,
    initial: PersistedCacheV1,
    initial_stats: Option<PersistedModelStatsV1>,
    list: Option<&Accounts>,
    deadline: Instant,
    is_display_asleep: bool,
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
    let (ag, cx, kiro, e2b_res, telemetry_write_id, scan) = std::thread::scope(|threads| {
        let view = threads.spawn(|| {
            telemetry::refresh_with_kiro(
                paths,
                list,
                false,
                cfg.enable_kiro,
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
        let k = cfg.enable_kiro.then(|| {
            threads.spawn(|| {
                probe_kiro(
                    paths,
                    initial.kiro.as_ref(),
                    cfg.force_refresh,
                    deadline,
                    clock,
                    runner,
                    http,
                )
            })
        });
        let e = threads.spawn(|| {
            if !cfg.enable_e2b {
                return None;
            }
            Some(probe_e2b_with_env(
                paths,
                &initial,
                cfg.force_refresh,
                cfg.e2b_bypass_ttl,
                is_display_asleep,
                deadline,
                clock,
                http,
                || {},
            ))
        });
        (
            a.join().ok().flatten(),
            c.join().ok().flatten(),
            k.and_then(|h| h.join().ok().flatten()),
            e.join().ok().flatten(),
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
        if let Some(ref res) = e2b_res {
            commit_e2b_snapshot(latest, paths, res);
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
    if let Some(res) = e2b_res {
        health.e2b_skipped_asleep = res.skipped_asleep;
        if res.snapshot.scope_tag.is_none() && res.snapshot.has_data() {
            health.e2b = (res.snapshot.stale, res.snapshot.diag);
            health.e2b_ephemeral = Some(res.snapshot);
        } else {
            let matched_persisted = PersistedE2bCacheV1::from_snapshot(&res.snapshot)
                .as_ref()
                .is_some_and(|p| merged.e2b.as_ref() == Some(p));
            let no_matching_renderable_cache = !res.snapshot.has_data()
                && matching_cached_e2b(&merged, paths).ok().flatten().is_none()
                && match crate::e2b::read_and_validate_e2b_config(&paths.e2b_config_path) {
                    Ok(cur) => cur.scope_tag == res.snapshot.scope_tag,
                    Err(_) => res.snapshot.scope_tag.is_none(),
                };
            if matched_persisted || no_matching_renderable_cache {
                health.e2b = (res.snapshot.stale, res.snapshot.diag);
            }
        }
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
    let mut cfg = CollectConfig {
        enable_kiro: false,
        ..CollectConfig::default()
    };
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
                    "--enable-e2b" => cfg.enable_e2b = v,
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
            | "--e2b-config"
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
                    "--e2b-config" => paths.e2b_config_path = v,
                    _ => paths.codex_session_dirs = vec![v],
                }
                i += 2;
            }
            "--force-refresh" => {
                cfg.force_refresh = true;
                i += 1;
            }
            "--e2b-bypass-ttl" if !open => {
                cfg.e2b_bypass_ttl = true;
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
                    "usage: quota-bar-probe collect [--display remaining|used] [--warn-remaining-pct 1..99] [--danger-remaining-pct 0..99] [--enable-agy true|false] [--enable-codex true|false] [--enable-kiro true|false] [--enable-opencode true|false] [--enable-e2b true|false] [--enable-session true|false] [--enable-agy-model true|false] [--force-refresh|--cached-only|--models-only] [--e2b-bypass-ttl] [--cache-file PATH]"
                );
                return 0;
            }
            _ => return 2,
        }
    }

    let modes = u8::from(cfg.force_refresh) + u8::from(cfg.cached_only) + u8::from(cfg.models_only);
    if modes > 1
        || (session && (modes != 0 || cfg.e2b_bypass_ttl))
        || (cfg.e2b_bypass_ttl && (cfg.cached_only || cfg.models_only))
    {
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
        let id = telemetry::refresh_with_kiro(
            &paths,
            None,
            true,
            cfg.enable_kiro,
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
        "doctor" => crate::doctor::run_doctor_cmd(&list[1..]),
        "-h" | "--help" => {
            println!(
                "usage: quota-bar-probe <collect|refresh-session|doctor|popover-open|popover-close> [options]"
            );
            0
        }
        _ => 2,
    }
}
