use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;

use crate::antigravity::{is_supported_agy_version, parse_agy_version, probe_antigravity};
use crate::cache::{
    PersistedAgCacheV1, PersistedCodexCacheV1, PersistedKiroCacheV1, load_cache, save_cache,
};
use crate::codex::{load_codex_auth, probe_codex};
use crate::format::{format_antigravity_item, format_codex_item, format_kiro_item};
use crate::http_curl::{
    Clock, CurlHttpClient, HttpClient, OsSubprocessRunner, SubprocessRunner, SystemClock,
};
use crate::kiro::{probe_kiro, read_kiro_auth};
use crate::model::{CollectConfig, CollectItems, CollectOutput, DisplayMode, ProbePaths};
use crate::orca_readings::{
    extract_antigravity_from_readings, extract_codex_from_readings, load_orca_readings,
};

const GLOBAL_BUDGET: Duration = Duration::from_secs(20);

pub fn collect_all(
    cfg: &CollectConfig,
    paths: &ProbePaths,
    clock: &dyn Clock,
    runner: &dyn SubprocessRunner,
    http: &dyn HttpClient,
) -> CollectOutput {
    let initial_cache = load_cache(&paths.cache_file).unwrap_or_default();
    let readings = load_orca_readings(&paths.orca_usage_readings);

    if cfg.cached_only {
        let agy_snap = if cfg.enable_agy {
            initial_cache
                .antigravity
                .as_ref()
                .map(|c| c.to_snapshot(false, None))
                .filter(|s| s.has_any_pool())
                .or_else(|| {
                    readings
                        .as_ref()
                        .and_then(extract_antigravity_from_readings)
                })
        } else {
            None
        };
        let codex_snap = if cfg.enable_codex {
            initial_cache
                .codex
                .as_ref()
                .map(|c| c.to_snapshot(false, None))
                .filter(|s| s.has_any_window())
                .or_else(|| readings.as_ref().and_then(extract_codex_from_readings))
        } else {
            None
        };
        let kiro_snap = if cfg.enable_kiro {
            initial_cache
                .kiro
                .as_ref()
                .map(|c| c.to_snapshot(false, None))
        } else {
            None
        };

        return CollectOutput {
            updated_at_ms: clock.now_epoch_ms(),
            items: CollectItems {
                antigravity: format_antigravity_item(agy_snap.as_ref(), cfg.enable_agy, cfg),
                codex: format_codex_item(codex_snap.as_ref(), cfg.enable_codex, cfg),
                kiro: format_kiro_item(kiro_snap.as_ref(), cfg.enable_kiro, cfg),
            },
        };
    }

    let global_deadline = clock.now_instant() + GLOBAL_BUDGET;
    let cached_agy = initial_cache.antigravity.as_ref();
    let cached_codex = initial_cache.codex.as_ref();
    let cached_kiro = initial_cache.kiro.as_ref();
    let readings_ref = readings.as_ref();

    let (agy_snap, codex_snap, kiro_snap) = std::thread::scope(|scope| {
        let h_agy = scope.spawn(|| {
            if !cfg.enable_agy {
                return None;
            }
            probe_antigravity(
                paths,
                cached_agy,
                readings_ref,
                cfg.force_refresh,
                global_deadline,
                clock,
                runner,
            )
        });
        let h_codex = scope.spawn(|| {
            if !cfg.enable_codex {
                return None;
            }
            probe_codex(
                paths,
                cached_codex,
                readings_ref,
                cfg.force_refresh,
                global_deadline,
                clock,
                http,
            )
        });
        let h_kiro = scope.spawn(|| {
            if !cfg.enable_kiro {
                return None;
            }
            probe_kiro(
                paths,
                cached_kiro,
                cfg.force_refresh,
                global_deadline,
                clock,
                runner,
                http,
            )
        });
        (
            h_agy.join().ok().flatten(),
            h_codex.join().ok().flatten(),
            h_kiro.join().ok().flatten(),
        )
    });

    let mut next_cache = initial_cache;
    let mut dirty = false;

    if let Some(ref ag) = agy_snap
        && !ag.stale
        && ag.has_any_pool()
    {
        let next = PersistedAgCacheV1::from_snapshot(ag);
        if next_cache.antigravity.as_ref() != Some(&next) {
            next_cache.antigravity = Some(next);
            dirty = true;
        }
    }
    if let Some(ref cx) = codex_snap
        && !cx.stale
        && cx.has_any_window()
    {
        let next = PersistedCodexCacheV1::from_snapshot(cx);
        if next_cache.codex.as_ref() != Some(&next) {
            next_cache.codex = Some(next);
            dirty = true;
        }
    }
    if let Some(ref kr) = kiro_snap
        && !kr.stale
        && kr.diag.is_none()
    {
        let next = PersistedKiroCacheV1::from_snapshot(kr);
        if next_cache.kiro.as_ref() != Some(&next) {
            next_cache.kiro = Some(next);
            dirty = true;
        }
    }

    if dirty {
        let _ = save_cache(&paths.cache_file, &next_cache);
    }

    CollectOutput {
        updated_at_ms: clock.now_epoch_ms(),
        items: CollectItems {
            antigravity: format_antigravity_item(agy_snap.as_ref(), cfg.enable_agy, cfg),
            codex: format_codex_item(codex_snap.as_ref(), cfg.enable_codex, cfg),
            kiro: format_kiro_item(kiro_snap.as_ref(), cfg.enable_kiro, cfg),
        },
    }
}

fn parse_bool_flag(val: &str) -> Option<bool> {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn run_collect_cmd(args: &[String]) -> i32 {
    let mut cfg = CollectConfig::default();
    let mut paths = ProbePaths::default_from_env();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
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
            "--enable-agy" => {
                let Some(v) = args.get(i + 1).and_then(|s| parse_bool_flag(s)) else {
                    return 2;
                };
                cfg.enable_agy = v;
                i += 2;
            }
            "--enable-codex" => {
                let Some(v) = args.get(i + 1).and_then(|s| parse_bool_flag(s)) else {
                    return 2;
                };
                cfg.enable_codex = v;
                i += 2;
            }
            "--enable-kiro" => {
                let Some(v) = args.get(i + 1).and_then(|s| parse_bool_flag(s)) else {
                    return 2;
                };
                cfg.enable_kiro = v;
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
                    "usage: quota-bar-probe collect [--display remaining|used] [--warn-remaining-pct 1..99] [--danger-remaining-pct 0..99] [--enable-agy true|false] [--enable-codex true|false] [--enable-kiro true|false] [--force-refresh] [--cached-only] [--cache-file PATH]"
                );
                return 0;
            }
            _ => return 2,
        }
    }

    if cfg.danger_remaining_pct > cfg.warn_remaining_pct {
        cfg.danger_remaining_pct = cfg.warn_remaining_pct;
    }

    let clock = SystemClock;
    let runner = OsSubprocessRunner;
    let http = CurlHttpClient::new(&runner);
    let output = collect_all(&cfg, &paths, &clock, &runner, &http);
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
            let valid = auth.expires_at_ms.is_none_or(|exp| exp - now_ms > 30_000);
            (true, valid)
        }
        Err(_) => (
            fs::symlink_metadata(&paths.kiro_db_path).is_ok_and(|m| m.is_file()),
            false,
        ),
    };

    let orca_readings_readable = load_orca_readings(&paths.orca_usage_readings).is_some();
    let cache_present = load_cache(&paths.cache_file).is_some();

    let report = json!({
        "agy_cli_available": agy_available,
        "agy_version_supported": agy_version_supported,
        "codex_auth_readable": codex_auth_readable,
        "kiro_db_readable": kiro_db_readable,
        "kiro_token_valid": kiro_token_valid,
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
    println!("  orca readings readable : {orca_readings_readable}");
    println!("  cache-v1 present       : {cache_present}");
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
        println!("usage: quota-bar-probe <collect|doctor> [options]");
        return 2;
    };
    match cmd {
        "collect" => run_collect_cmd(&list[1..]),
        "doctor" => run_doctor_cmd(&list[1..]),
        "-h" | "--help" => {
            println!("usage: quota-bar-probe <collect|doctor> [options]");
            0
        }
        _ => 2,
    }
}
