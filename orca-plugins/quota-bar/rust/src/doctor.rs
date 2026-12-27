use std::time::Duration;

use serde_json::json;

use crate::agy_models::load_cached_model_stats;
use crate::antigravity::{is_supported_agy_version, parse_agy_version};
use crate::cache::load_cache;
use crate::codex::load_codex_auth;
use crate::e2b::{matching_cached_e2b, read_and_validate_e2b_config};
use crate::http_curl::{OsSubprocessRunner, SubprocessRunner};
use crate::model::ProbePaths;
use crate::orca_readings::load_orca_readings;

pub(crate) const IDE_FONT_HINT: &str = "Geist, QuotaBarIcons (local.mochan-bar)";

pub(crate) fn collect_doctor_report(
    paths: &ProbePaths,
    runner: &dyn SubprocessRunner,
) -> serde_json::Value {
    let (agy_available, agy_version_supported) =
        match runner.run("agy", &["--version"], &[], None, Duration::from_secs(3)) {
            Ok(out) if out.status_code == Some(0) => {
                let ver = parse_agy_version(&String::from_utf8_lossy(&out.stdout));
                (true, ver.is_some_and(is_supported_agy_version))
            }
            _ => (false, false),
        };

    let codex_auth_readable = load_codex_auth(&paths.codex_auth_files).is_some();
    let orca_readings_readable = load_orca_readings(&paths.orca_usage_readings).is_some();
    let cache = load_cache(&paths.cache_file);
    let cache_present = cache.is_some();
    let opencode_db_readable =
        crate::telemetry_orca_session::readonly(&paths.opencode_db_path).is_some();
    let e2b_config_valid = read_and_validate_e2b_config(&paths.e2b_config_path).is_ok();
    let e2b_cache_attributed = cache
        .as_ref()
        .is_some_and(|c| matching_cached_e2b(c, paths).ok().flatten().is_some());
    let agy_model_stats_present = load_cached_model_stats(paths).is_some();

    json!({
        "orca_profile_db": paths.orca_profile_db.is_file(),
        "orca_session_db": paths.orca_session_db.is_file(),
        "kiro_dormant": true,
        "kiro_sessions_dir": false,
        "telemetry_snapshot": paths.telemetry_snapshot_file.is_file(),
        "agy_model_stats_present": agy_model_stats_present,
        "agy_cli_available": agy_available,
        "agy_version_supported": agy_version_supported,
        "codex_auth_readable": codex_auth_readable,
        "kiro_db_readable": false,
        "kiro_token_valid": false,
        "opencode_db_readable": opencode_db_readable,
        "e2b_config_valid": e2b_config_valid,
        "e2b_cache_attributed": e2b_cache_attributed,
        "orca_readings_readable": orca_readings_readable,
        "cache_present": cache_present,
        "ide_font_hint": IDE_FONT_HINT,
    })
}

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
    let runner = OsSubprocessRunner;
    let report = collect_doctor_report(&paths, &runner);

    if as_json {
        if let Ok(s) = serde_json::to_string_pretty(&report) {
            println!("{s}");
        }
        return 0;
    }

    let flag = |key: &str| report[key].as_bool().unwrap_or(false);
    println!("quota-bar-probe doctor (redacted diagnostics):");
    println!("  agy CLI available      : {}", flag("agy_cli_available"));
    println!(
        "  agy version >= 1.1.11  : {}",
        flag("agy_version_supported")
    );
    println!("  codex auth readable    : {}", flag("codex_auth_readable"));
    println!("  kiro status            : dormant (not checked; disabled in mochan-bar)");
    println!(
        "  opencode db readable   : {}",
        flag("opencode_db_readable")
    );
    println!("  e2b config valid       : {}", flag("e2b_config_valid"));
    println!(
        "  e2b cache attributed   : {}",
        flag("e2b_cache_attributed")
    );
    println!(
        "  orca readings readable : {}",
        flag("orca_readings_readable")
    );
    println!("  cache-v1 present       : {}", flag("cache_present"));
    println!(
        "  model stats present    : {}",
        flag("agy_model_stats_present")
    );
    println!("  Orca IDE font hint     : Settings -> Appearance -> IDE font -> {IDE_FONT_HINT}");
    0
}

#[cfg(test)]
mod tests {
    use super::{IDE_FONT_HINT, collect_doctor_report};
    use crate::http_curl::{ProcessOutput, SubprocessRunner};
    use crate::model::{ProbeErrorCode, ProbePaths};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    struct StubRunner;
    impl SubprocessRunner for StubRunner {
        fn run(
            &self,
            _program: &str,
            _args: &[&str],
            _env: &[(&str, &str)],
            _stdin: Option<&[u8]>,
            _timeout: Duration,
        ) -> Result<ProcessOutput, ProbeErrorCode> {
            Err(ProbeErrorCode::CliUnavailable)
        }
    }

    #[test]
    fn ide_font_hint_points_to_mochan_bar() {
        assert_eq!(IDE_FONT_HINT, "Geist, QuotaBarIcons (local.mochan-bar)");
    }

    #[test]
    fn doctor_report_marks_kiro_dormant_without_touching_existing_kiro_paths() {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "qb-doctor-chx192-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let runtime = root.join("runtime");
        let orca = root.join("orca");
        let paths = ProbePaths {
            runtime_dir: runtime.clone(),
            cache_file: runtime.join("cache-v1.json"),
            telemetry_snapshot_file: runtime.join("telemetry-snapshot-v1.json"),
            telemetry_cursors_file: runtime.join("telemetry-cursors-v1.json"),
            telemetry_archive_file: runtime.join("telemetry-archive-v1.json"),
            orca_profile_db: orca.join("profiles/local-default/profile-state.db"),
            orca_session_db: orca.join("agent-session-domain.db"),
            orca_orchestration_db: orca.join("orchestration.db"),
            orca_agy_sessions_dir: orca.join("agy-sessions"),
            agy_cli_dir: root.join("agy"),
            agy_quota_snapshot: root.join("agy/cache/quota_snapshot.json"),
            orca_usage_readings: orca.join("orca-usage-readings.json"),
            codex_session_dirs: vec![root.join("codex/sessions")],
            codex_auth_files: vec![],
            kiro_sessions_dir: root.join("kiro/sessions"),
            kiro_db_path: root.join("kiro-cli/data.sqlite3"),
            opencode_db_path: root.join("opencode/opencode.db"),
            opencode_config_path: root.join("opencode/opencode.json"),
            e2b_config_path: root.join("e2b/config.json"),
            orca_bin: None,
        };
        fs::create_dir_all(paths.kiro_db_path.parent().unwrap()).unwrap();
        fs::write(&paths.kiro_db_path, b"placeholder-db-must-not-be-probed").unwrap();
        fs::create_dir_all(&paths.kiro_sessions_dir).unwrap();

        let report = collect_doctor_report(&paths, &StubRunner);
        assert_eq!(report["kiro_dormant"], true);
        assert_eq!(report["kiro_sessions_dir"], false);
        assert_eq!(report["kiro_db_readable"], false);
        assert_eq!(report["kiro_token_valid"], false);

        let _ = fs::remove_dir_all(&root);
    }
}
