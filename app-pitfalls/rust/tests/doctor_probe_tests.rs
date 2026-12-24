use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use app_pitfalls::config::ResolvedPaths;
use app_pitfalls::doctor::{
    DoctorOptions, GeminiLogEvidence, HostProbe, RunningAppInfo, ScreenLockProbeResult,
    UnsupportedHostProbe, resolve_app_target, run_doctor,
};
use app_pitfalls::model::{PitfallEntry, render_llms_txt, serialize_index_pretty};

static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "app-pitfalls-doctor-{label}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn valid_paths(tmp: &Path) -> ResolvedPaths {
    let builtin_root = tmp.join("resources");
    fs::create_dir_all(&builtin_root).expect("create resources");
    let seed = PitfallEntry {
        id: "macos-notifyd-fake-screen-lock".to_string(),
        title: "Fake screen lock seed".to_string(),
        summary: "Seed entry for doctor KB health check".to_string(),
        apps: vec!["Gemini.app".to_string()],
        tools: vec!["orca computer".to_string()],
        symptoms: vec!["exposes no accessibility window".to_string()],
        error_signatures: vec!["exposes no accessibility window".to_string()],
        keywords: vec!["notifyd".to_string()],
        root_cause: "Stale notifyd flag".to_string(),
        diagnosis: vec!["Run doctor".to_string()],
        fix_sop: vec!["Lock and unlock".to_string()],
        avoid: vec!["Never activate".to_string()],
        verified_on: "2026-12-24".to_string(),
        source_issue: Some("CHX-174".to_string()),
        in_l0: true,
    };
    let entries = [seed];
    fs::write(
        builtin_root.join("index.json"),
        serialize_index_pretty(&entries).expect("serialize"),
    )
    .expect("write index.json");
    fs::write(
        builtin_root.join("llms.txt"),
        render_llms_txt(&entries).expect("render"),
    )
    .expect("write llms.txt");

    ResolvedPaths {
        builtin_root,
        builtin_source: "--root".to_string(),
        local_dir: tmp.join("missing-local"),
        local_source: "--local-dir".to_string(),
        config_path: None,
        skill_dir: None,
        skill_dir_source: None,
    }
}

struct MockHostProbe {
    screen_lock: Result<ScreenLockProbeResult, String>,
    app_sequence: Mutex<VecDeque<Result<Vec<RunningAppInfo>, String>>>,
    unhide_result: Result<bool, String>,
    unhide_calls: AtomicUsize,
    gemini_log_calls: AtomicUsize,
    gemini_log: GeminiLogEvidence,
}

impl MockHostProbe {
    fn clean() -> Self {
        Self {
            screen_lock: Ok(ScreenLockProbeResult {
                sac_shield_showing: Some(false),
                notify_shield_state: 0,
                notify_screen_lock_ui_state: 0,
            }),
            app_sequence: Mutex::new(VecDeque::new()),
            unhide_result: Ok(true),
            unhide_calls: AtomicUsize::new(0),
            gemini_log_calls: AtomicUsize::new(0),
            gemini_log: GeminiLogEvidence {
                checked: true,
                log_file: Some("diagnostic-2026.log".to_string()),
                minichat_hide_signature: true,
                detail: Some("MinichatState -> VisualState".to_string()),
            },
        }
    }

    fn with_apps(self, seq: Vec<Result<Vec<RunningAppInfo>, String>>) -> Self {
        *self.app_sequence.lock().expect("lock") = seq.into();
        self
    }
}

impl HostProbe for MockHostProbe {
    fn is_macos(&self) -> bool {
        true
    }

    fn probe_screen_lock(&self) -> Result<ScreenLockProbeResult, String> {
        self.screen_lock.clone()
    }

    fn probe_running_apps(&self, _bundle_id: &str) -> Result<Vec<RunningAppInfo>, String> {
        let mut guard = self.app_sequence.lock().expect("lock");
        if guard.len() > 1 {
            guard.pop_front().expect("front")
        } else if let Some(last) = guard.front() {
            last.clone()
        } else {
            Ok(Vec::new())
        }
    }

    fn unhide_app(&self, _pid: i32) -> Result<bool, String> {
        self.unhide_calls.fetch_add(1, Ordering::SeqCst);
        self.unhide_result.clone()
    }

    fn check_gemini_minichat_log(&self) -> GeminiLogEvidence {
        self.gemini_log_calls.fetch_add(1, Ordering::SeqCst);
        self.gemini_log.clone()
    }
}

fn app_info(pid: i32, bundle: &str, hidden: bool, windows: usize) -> RunningAppInfo {
    RunningAppInfo {
        pid,
        bundle_id: bundle.to_string(),
        localized_name: Some("App".to_string()),
        is_hidden: hidden,
        is_active: false,
        onscreen_window_count: windows,
    }
}

#[test]
fn app_alias_and_bundle_id_validation() {
    assert_eq!(
        resolve_app_target("gemini").expect("gemini"),
        "com.google.GeminiMacOS"
    );
    assert_eq!(
        resolve_app_target("Gemini.app").expect("gemini.app"),
        "com.google.GeminiMacOS"
    );
    assert_eq!(
        resolve_app_target("safari").expect("safari"),
        "com.apple.Safari"
    );
    assert_eq!(resolve_app_target("dot").expect("dot"), "com.openai.chat");
    assert_eq!(
        resolve_app_target("orca").expect("orca"),
        "com.stablyai.orca"
    );
    assert_eq!(
        resolve_app_target("com.example.My-App").expect("custom"),
        "com.example.My-App"
    );
    assert!(
        resolve_app_target("nodot")
            .expect_err("nodot")
            .contains("invalid_bundle_id")
    );
    assert!(
        resolve_app_target("bad..id")
            .expect_err("bad..id")
            .contains("invalid_bundle_id")
    );
    assert!(
        resolve_app_target("bad/id")
            .expect_err("bad/id")
            .contains("invalid_bundle_id")
    );
}

#[test]
fn screen_lock_all_branches_and_bench_lock() {
    let tmp = make_temp_dir("screen-lock");
    let paths = valid_paths(&tmp);

    // 1. unlocked_clean + bench_lock 10
    let probe = MockHostProbe::clean();
    let (code, rep) = run_doctor(
        Ok(&paths),
        &DoctorOptions {
            bench_lock: Some(10),
            poll_delay_ms: 0,
            ..DoctorOptions::default()
        },
        &probe,
    )
    .expect("clean");
    assert_eq!(code, 0);
    assert!(rep.healthy);
    assert_eq!(rep.screen_lock.status, "unlocked_clean");
    let bench = rep.bench_lock.expect("bench_lock");
    assert_eq!(bench.iterations, 10);
    assert!(bench.p50_us <= bench.p95_us && bench.p95_us <= bench.max_us);
    assert_eq!(probe.unhide_calls.load(Ordering::SeqCst), 0);

    // 2. screen_locked
    let mut locked = MockHostProbe::clean();
    locked.screen_lock = Ok(ScreenLockProbeResult {
        sac_shield_showing: Some(true),
        notify_shield_state: 1,
        notify_screen_lock_ui_state: 1,
    });
    let (code, rep) = run_doctor(Ok(&paths), &DoctorOptions::default(), &locked).expect("locked");
    assert_eq!(code, 0);
    assert_eq!(rep.screen_lock.status, "screen_locked");

    // 3. stale_fake_screen_lock
    let mut stale = MockHostProbe::clean();
    stale.screen_lock = Ok(ScreenLockProbeResult {
        sac_shield_showing: Some(false),
        notify_shield_state: 1,
        notify_screen_lock_ui_state: 0,
    });
    let (code, rep) = run_doctor(Ok(&paths), &DoctorOptions::default(), &stale).expect("stale");
    assert_eq!(code, 1);
    assert!(!rep.healthy);
    assert_eq!(rep.screen_lock.status, "stale_fake_screen_lock");
    assert_eq!(
        rep.screen_lock.matched_pitfall_id.as_deref(),
        Some("macos-notifyd-fake-screen-lock")
    );

    // 4. probe_unavailable (SAC symbol absent)
    let mut unavail = MockHostProbe::clean();
    unavail.screen_lock = Ok(ScreenLockProbeResult {
        sac_shield_showing: None,
        notify_shield_state: 0,
        notify_screen_lock_ui_state: 0,
    });
    let (code, rep) = run_doctor(Ok(&paths), &DoctorOptions::default(), &unavail).expect("unavail");
    assert_eq!(code, 0);
    assert!(!rep.screen_lock.probe_completed);
    assert_eq!(rep.screen_lock.status, "probe_unavailable");

    // 5. probe_error
    let mut err_probe = MockHostProbe::clean();
    err_probe.screen_lock = Err("notify_register_failed".to_string());
    let (code, rep) = run_doctor(Ok(&paths), &DoctorOptions::default(), &err_probe).expect("err");
    assert_eq!(code, 1);
    assert_eq!(rep.screen_lock.status, "probe_error");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn app_visibility_readonly_multi_instance_and_unhide_state_machine() {
    let tmp = make_temp_dir("app-vis");
    let paths = valid_paths(&tmp);

    // 1. Non-Gemini never reads Gemini log
    let safari_probe = MockHostProbe::clean().with_apps(vec![Ok(vec![app_info(
        101,
        "com.apple.Safari",
        false,
        2,
    )])]);
    let (code, rep) = run_doctor(
        Ok(&paths),
        &DoctorOptions {
            app: Some("safari".to_string()),
            poll_delay_ms: 0,
            ..DoctorOptions::default()
        },
        &safari_probe,
    )
    .expect("safari");
    assert_eq!(code, 0);
    assert_eq!(safari_probe.gemini_log_calls.load(Ordering::SeqCst), 0);
    assert_eq!(safari_probe.unhide_calls.load(Ordering::SeqCst), 0);
    assert_eq!(rep.app_visibility.expect("vis").status, "running_visible");

    // 2. app_probe_error
    let err_app = MockHostProbe::clean().with_apps(vec![Err("appkit_unavailable".to_string())]);
    let (code, rep) = run_doctor(
        Ok(&paths),
        &DoctorOptions {
            app: Some("gemini".to_string()),
            poll_delay_ms: 0,
            ..DoctorOptions::default()
        },
        &err_app,
    )
    .expect("err_app");
    assert_eq!(code, 1);
    assert_eq!(rep.app_visibility.expect("vis").status, "app_probe_error");
    assert_eq!(err_app.gemini_log_calls.load(Ordering::SeqCst), 1);

    // 3. Multiple instances lists PIDs and refuses --unhide
    let multi = MockHostProbe::clean().with_apps(vec![Ok(vec![
        app_info(201, "com.google.GeminiMacOS", true, 0),
        app_info(202, "com.google.GeminiMacOS", true, 0),
    ])]);
    let (code, rep) = run_doctor(
        Ok(&paths),
        &DoctorOptions {
            app: Some("gemini".to_string()),
            unhide: true,
            poll_delay_ms: 0,
            ..DoctorOptions::default()
        },
        &multi,
    )
    .expect("multi");
    assert_eq!(code, 1);
    let vis = rep.app_visibility.expect("vis");
    assert_eq!(vis.status, "multiple_instances");
    assert_eq!(vis.pids, vec![201, 202]);
    assert!(!vis.unhide_attempted);
    assert_eq!(multi.unhide_calls.load(Ordering::SeqCst), 0);

    // 4. Hidden Gemini without --unhide: never calls unhide, matches pitfall 06
    let hidden_ro = MockHostProbe::clean().with_apps(vec![Ok(vec![app_info(
        301,
        "com.google.GeminiMacOS",
        true,
        0,
    )])]);
    let (code, rep) = run_doctor(
        Ok(&paths),
        &DoctorOptions {
            app: Some("gemini".to_string()),
            unhide: false,
            poll_delay_ms: 0,
            ..DoctorOptions::default()
        },
        &hidden_ro,
    )
    .expect("hidden_ro");
    assert_eq!(code, 1);
    let vis = rep.app_visibility.expect("vis");
    assert_eq!(vis.status, "app_hidden_no_windows");
    assert_eq!(
        vis.matched_pitfall_id.as_deref(),
        Some("gemini-app-minichat-ishidden")
    );
    assert_eq!(hidden_ro.unhide_calls.load(Ordering::SeqCst), 0);
    assert_eq!(hidden_ro.gemini_log_calls.load(Ordering::SeqCst), 1);

    // 5. Unhide recovered (same PID 401 becomes visible with 1 window)
    let recover = MockHostProbe::clean().with_apps(vec![
        Ok(vec![app_info(401, "com.google.GeminiMacOS", true, 0)]),
        Ok(vec![app_info(401, "com.google.GeminiMacOS", false, 0)]),
        Ok(vec![app_info(401, "com.google.GeminiMacOS", false, 1)]),
    ]);
    let (code, rep) = run_doctor(
        Ok(&paths),
        &DoctorOptions {
            app: Some("gemini".to_string()),
            unhide: true,
            poll_delay_ms: 0,
            ..DoctorOptions::default()
        },
        &recover,
    )
    .expect("recover");
    assert_eq!(code, 0);
    assert_eq!(
        rep.app_visibility.expect("vis").status,
        "app_unhidden_recovered"
    );
    assert_eq!(recover.unhide_calls.load(Ordering::SeqCst), 1);

    // 6. Unhide ignores new PID (502 visible while target 501 still hidden) -> timeout
    let wrong_pid = MockHostProbe::clean().with_apps(vec![
        Ok(vec![app_info(501, "com.google.GeminiMacOS", true, 0)]),
        Ok(vec![
            app_info(501, "com.google.GeminiMacOS", true, 0),
            app_info(502, "com.google.GeminiMacOS", false, 1),
        ]),
    ]);
    let (code, rep) = run_doctor(
        Ok(&paths),
        &DoctorOptions {
            app: Some("gemini".to_string()),
            unhide: true,
            poll_delay_ms: 0,
            ..DoctorOptions::default()
        },
        &wrong_pid,
    )
    .expect("wrong_pid");
    assert_eq!(code, 1);
    assert_eq!(rep.app_visibility.expect("vis").status, "unhide_timeout");

    // 7. Target PID exits during unhide -> app_exited_during_unhide
    let exited = MockHostProbe::clean().with_apps(vec![
        Ok(vec![app_info(601, "com.google.GeminiMacOS", true, 0)]),
        Ok(vec![app_info(602, "com.google.GeminiMacOS", false, 1)]),
    ]);
    let (code, rep) = run_doctor(
        Ok(&paths),
        &DoctorOptions {
            app: Some("gemini".to_string()),
            unhide: true,
            poll_delay_ms: 0,
            ..DoctorOptions::default()
        },
        &exited,
    )
    .expect("exited");
    assert_eq!(code, 1);
    assert_eq!(
        rep.app_visibility.expect("vis").status,
        "app_exited_during_unhide"
    );

    // 8. Unhide returns Ok(false) -> unhide_rejected
    let mut rejected = MockHostProbe::clean().with_apps(vec![Ok(vec![app_info(
        701,
        "com.google.GeminiMacOS",
        true,
        0,
    )])]);
    rejected.unhide_result = Ok(false);
    let (code, rep) = run_doctor(
        Ok(&paths),
        &DoctorOptions {
            app: Some("gemini".to_string()),
            unhide: true,
            poll_delay_ms: 0,
            ..DoctorOptions::default()
        },
        &rejected,
    )
    .expect("rejected");
    assert_eq!(code, 1);
    assert_eq!(rep.app_visibility.expect("vis").status, "unhide_rejected");

    // 9. Unhide returns Err -> unhide_failed
    let mut failed = MockHostProbe::clean().with_apps(vec![Ok(vec![app_info(
        801,
        "com.google.GeminiMacOS",
        true,
        0,
    )])]);
    failed.unhide_result = Err("objc_msg_failed".to_string());
    let (code, rep) = run_doctor(
        Ok(&paths),
        &DoctorOptions {
            app: Some("gemini".to_string()),
            unhide: true,
            poll_delay_ms: 0,
            ..DoctorOptions::default()
        },
        &failed,
    )
    .expect("failed");
    assert_eq!(code, 1);
    assert_eq!(rep.app_visibility.expect("vis").status, "unhide_failed");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn corrupt_index_still_emits_full_json_and_unsupported_host_rejects_app_flags() {
    let tmp = make_temp_dir("corrupt-and-unsup");
    let bad_root = tmp.join("bad-resources");
    fs::create_dir_all(&bad_root).expect("dir");
    fs::write(bad_root.join("index.json"), "{not-json").expect("bad index");
    fs::write(bad_root.join("llms.txt"), "# ok\n").expect("llms");

    let bad_paths = ResolvedPaths {
        builtin_root: bad_root,
        builtin_source: "--root".to_string(),
        local_dir: tmp.join("missing-local"),
        local_source: "--local-dir".to_string(),
        config_path: None,
        skill_dir: None,
        skill_dir_source: None,
    };
    let probe = MockHostProbe::clean();
    let (code, rep) = run_doctor(Ok(&bad_paths), &DoctorOptions::default(), &probe)
        .expect("corrupt index still yields report");
    assert_eq!(code, 1);
    assert!(!rep.kb_health.healthy);
    assert_eq!(rep.screen_lock.status, "unlocked_clean");
    let json = serde_json::to_string(&rep).expect("valid json");
    assert!(json.contains("unlocked_clean"));

    // UnsupportedHostProbe
    let good_paths = valid_paths(&tmp);
    let (code, rep) = run_doctor(
        Ok(&good_paths),
        &DoctorOptions::default(),
        &UnsupportedHostProbe,
    )
    .expect("non-macos plain doctor");
    assert_eq!(code, 0);
    assert_eq!(rep.screen_lock.status, "unsupported_platform");

    let (err_code, _) = run_doctor(
        Ok(&good_paths),
        &DoctorOptions {
            app: Some("gemini".to_string()),
            ..DoctorOptions::default()
        },
        &UnsupportedHostProbe,
    )
    .expect_err("non-macos --app exits 2");
    assert_eq!(err_code, 2);

    let (err_code, _) = run_doctor(
        Ok(&good_paths),
        &DoctorOptions {
            unhide: true,
            ..DoctorOptions::default()
        },
        &MockHostProbe::clean(),
    )
    .expect_err("--unhide without --app exits 2");
    assert_eq!(err_code, 2);

    let _ = fs::remove_dir_all(&tmp);
}

#[cfg(target_os = "macos")]
#[test]
fn live_macos_readonly_bench_and_finder_probe() {
    use app_pitfalls::macos_probe::MacOsHostProbe;

    let tmp = make_temp_dir("live-macos");
    let paths = valid_paths(&tmp);
    let probe = MacOsHostProbe;
    let (_code, rep) = run_doctor(
        Ok(&paths),
        &DoctorOptions {
            bench_lock: Some(100),
            poll_delay_ms: 25,
            ..DoctorOptions::default()
        },
        &probe,
    )
    .expect("live macos doctor");
    assert!(
        rep.kb_health.healthy,
        "kb errors: {:?}",
        rep.kb_health.errors
    );
    let bench = rep.bench_lock.expect("bench");
    assert_eq!(bench.iterations, 100);
    assert!(
        bench.p95_us < 10_000,
        "p95_us unexpectedly slow: {}",
        bench.p95_us
    );

    let finder = probe
        .probe_running_apps("com.apple.Finder")
        .expect("probe Finder");
    // Finder may or may not run in headless CI, but probing must never error
    for inst in &finder {
        assert_eq!(inst.bundle_id, "com.apple.Finder");
        assert!(inst.pid > 0);
    }

    assert!(!probe.unhide_app(0).expect("unhide pid 0"));
    assert!(!probe.unhide_app(-1).expect("unhide pid -1"));

    let _ = fs::remove_dir_all(&tmp);
}
