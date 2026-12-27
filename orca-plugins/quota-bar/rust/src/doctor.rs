use std::fs;
use std::time::Duration;

use serde_json::json;

use crate::agy_models::load_cached_model_stats;
use crate::antigravity::{is_supported_agy_version, parse_agy_version};
use crate::cache::load_cache;
use crate::codex::load_codex_auth;
use crate::e2b::{matching_cached_e2b, read_and_validate_e2b_config};
use crate::http_curl::{Clock, OsSubprocessRunner, SubprocessRunner, SystemClock};
use crate::kiro::read_kiro_auth;
use crate::model::ProbePaths;
use crate::orca_readings::load_orca_readings;

pub(crate) const IDE_FONT_HINT: &str = "Geist, QuotaBarIcons (local.mochan-bar)";

pub(crate) fn run_doctor_cmd(args: &[String]) -> i32 {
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
    let cache = load_cache(&paths.cache_file);
    let cache_present = cache.is_some();
    let opencode_db_readable =
        crate::telemetry_orca_session::readonly(&paths.opencode_db_path).is_some();
    let e2b_config_valid = read_and_validate_e2b_config(&paths.e2b_config_path).is_ok();
    let e2b_cache_attributed = cache
        .as_ref()
        .is_some_and(|c| matching_cached_e2b(c, &paths).ok().flatten().is_some());
    let agy_model_stats_present = load_cached_model_stats(&paths).is_some();

    let report = json!({
        "orca_profile_db": paths.orca_profile_db.is_file(),
        "orca_session_db": paths.orca_session_db.is_file(),
        "kiro_sessions_dir": paths.kiro_sessions_dir.is_dir(),
        "telemetry_snapshot": paths.telemetry_snapshot_file.is_file(),
        "agy_model_stats_present": agy_model_stats_present,
        "agy_cli_available": agy_available,
        "agy_version_supported": agy_version_supported,
        "codex_auth_readable": codex_auth_readable,
        "kiro_db_readable": kiro_db_readable,
        "kiro_token_valid": kiro_token_valid,
        "opencode_db_readable": opencode_db_readable,
        "e2b_config_valid": e2b_config_valid,
        "e2b_cache_attributed": e2b_cache_attributed,
        "orca_readings_readable": orca_readings_readable,
        "cache_present": cache_present,
        "ide_font_hint": IDE_FONT_HINT,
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
    println!("  e2b config valid       : {e2b_config_valid}");
    println!("  e2b cache attributed   : {e2b_cache_attributed}");
    println!("  orca readings readable : {orca_readings_readable}");
    println!("  cache-v1 present       : {cache_present}");
    println!("  model stats present    : {agy_model_stats_present}");
    println!("  Orca IDE font hint     : Settings -> Appearance -> IDE font -> {IDE_FONT_HINT}");
    0
}

#[cfg(test)]
mod tests {
    use super::IDE_FONT_HINT;

    #[test]
    fn ide_font_hint_points_to_mochan_bar() {
        assert_eq!(IDE_FONT_HINT, "Geist, QuotaBarIcons (local.mochan-bar)");
    }
}
