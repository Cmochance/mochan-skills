//! CHX-171 tests: Gemini.app native AX driver & Tasks directory-mount `.tmp/mv` kqueue file-hook.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ar_route::bundle::{
    BundleError, BundleRequest, DEFAULT_FILE_HOOK_SNAPSHOT_BYTES, assemble_verified_bundle_markdown,
};
use ar_route::cli;
use ar_route::config::{
    BrowserDriver, ReviewDelivery, SafariDriverConfig, load_web_config_with_cli_overrides,
    load_web_config_with_extras,
};
use ar_route::diff::{DiffSource, load_diff_with_raw};
use ar_route::file_hook::{create_exclusive_turn_dir, validate_and_prepare_inbox_dir};
use ar_route::mount_prompt::{MountedPromptInput, build_mounted_file_hook_prompt};
use ar_route::router::ReviewTier;
use ar_route::scanner::scan_static_flags;
use serde_json::json;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ar-chx171-{prefix}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("create repo dir");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["config", "user.name", "Test User"]);
    run(&["config", "user.email", "test@example.com"]);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "init"]);
}

// ============================================================================
// Group 1: Config loading vs CLI override merging & FileHook exclusive GeminiApp
// ============================================================================

#[test]
fn group1_config_cli_overrides_and_file_hook_driver_matrix() {
    let tmp = make_temp_dir("g1");
    let drive = tmp.join("drive");
    let state = tmp.join("state");
    fs::create_dir_all(&drive).unwrap();
    fs::create_dir_all(&state).unwrap();

    // 1a) Static gemini-app + Chat without CLI override -> WEB_MODE_UNAVAILABLE
    let cfg_static_conflict = tmp.join("static_conflict.json");
    fs::write(
        &cfg_static_conflict,
        serde_json::to_string_pretty(&json!({
            "drive_root": drive,
            "state_dir": state,
            "driver": "gemini-app",
            "gemini_mode": "Chat",
            "gemini_model": "Carbon",
            "gemini_thinking": "medium"
        }))
        .unwrap(),
    )
    .unwrap();
    let err = load_web_config_with_extras(Some(&cfg_static_conflict)).unwrap_err();
    assert!(
        err.starts_with("WEB_MODE_UNAVAILABLE:"),
        "expected WEB_MODE_UNAVAILABLE, got: {err}"
    );

    // 1b) Static gemini-app + Chat WITH --gemini-mode Tasks CLI override -> succeeds!
    let (cfg_ok, extras_ok) =
        load_web_config_with_cli_overrides(Some(&cfg_static_conflict), None, Some("Tasks"), None)
            .expect("CLI --gemini-mode Tasks must override static Chat contradiction");
    assert_eq!(cfg_ok.driver, BrowserDriver::GeminiApp);
    assert_eq!(cfg_ok.gemini_mode, "Tasks");
    assert_eq!(extras_ok.delivery, ReviewDelivery::FileHook);

    // 1c) Production safari + Chat config + --driver gemini-app -> auto-promotes to Tasks + FileHook
    let cfg_safari = tmp.join("prod_safari.json");
    fs::write(
        &cfg_safari,
        serde_json::to_string_pretty(&json!({
            "drive_root": drive,
            "state_dir": state,
            "driver": "safari",
            "gemini_app_url": "https://gemini.google.com/u/1/app",
            "safari_account": "reviewer-cn",
            "gemini_mode": "Chat",
            "gemini_model": "Carbon",
            "gemini_thinking": "auto",
            "mount_root": tmp,
            "handoff_inbox_dir": tmp.join("inbox")
        }))
        .unwrap(),
    )
    .unwrap();
    let (cfg_ga, extras_ga) =
        load_web_config_with_cli_overrides(Some(&cfg_safari), Some("gemini-app"), None, None)
            .expect(
                "--driver gemini-app on safari+Chat config must auto-switch to Tasks + FileHook",
            );
    assert_eq!(cfg_ga.driver, BrowserDriver::GeminiApp);
    assert_eq!(cfg_ga.gemini_mode, "Tasks");
    assert_eq!(extras_ga.delivery, ReviewDelivery::FileHook);
    assert_eq!(
        extras_ga.configured_safari,
        SafariDriverConfig {
            app_url: "https://gemini.google.com/u/1/app".to_string(),
            account_selector: Some("reviewer-cn".to_string()),
        }
    );

    // 1d) Static gemini-app config with safari_account/gemini_app_url + --driver safari preserves configured_safari
    let cfg_ga_with_saf = tmp.join("ga_with_safari.json");
    fs::write(
        &cfg_ga_with_saf,
        serde_json::to_string_pretty(&json!({
            "drive_root": drive,
            "state_dir": state,
            "driver": "gemini-app",
            "gemini_app_url": "https://gemini.google.com/u/2/app",
            "safari_account": "corp-reviewer",
            "gemini_model": "Carbon"
        }))
        .unwrap(),
    )
    .unwrap();
    let (cfg_sw_saf, extras_sw_saf) =
        load_web_config_with_cli_overrides(Some(&cfg_ga_with_saf), Some("safari"), None, None)
            .expect("--driver safari must restore configured_safari");
    assert_eq!(
        cfg_sw_saf.driver,
        BrowserDriver::Safari(SafariDriverConfig {
            app_url: "https://gemini.google.com/u/2/app".to_string(),
            account_selector: Some("corp-reviewer".to_string()),
        })
    );
    assert_eq!(extras_sw_saf.delivery, ReviewDelivery::Bundle);

    // 1e) safari / chrome / orca-browser + --delivery file-hook -> WEB_PROJECT_THREAD_UNSUPPORTED_DRIVER
    for drv in ["safari", "chrome", "orca-browser"] {
        let e = load_web_config_with_cli_overrides(
            Some(&cfg_safari),
            Some(drv),
            Some("Tasks"),
            Some("file-hook"),
        )
        .unwrap_err();
        assert!(
            e.starts_with("WEB_PROJECT_THREAD_UNSUPPORTED_DRIVER:"),
            "driver={drv} + file-hook expected WEB_PROJECT_THREAD_UNSUPPORTED_DRIVER, got: {e}"
        );
    }

    // 1f) gemini-app + --delivery bundle -> WEB_MODE_UNAVAILABLE
    let e_bundle = load_web_config_with_cli_overrides(
        Some(&cfg_safari),
        Some("gemini-app"),
        Some("Tasks"),
        Some("bundle"),
    )
    .unwrap_err();
    assert!(
        e_bundle.starts_with("WEB_MODE_UNAVAILABLE:"),
        "gemini-app + bundle expected WEB_MODE_UNAVAILABLE, got: {e_bundle}"
    );

    // 1g) CLI invalid --driver / --delivery exits 4 even with --allow-local-fallback
    let repo = tmp.join("repo");
    init_git_repo(&repo);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 2 }\n").unwrap();

    for (flag, val) in [("--driver", "firefox"), ("--delivery", "carrier-pigeon")] {
        let code = cli::run([
            "web-review",
            "-C",
            repo.to_str().unwrap(),
            "--project",
            "demo",
            "--task",
            "T1",
            "--force-web",
            "--allow-local-fallback",
            flag,
            val,
            "--config",
            cfg_safari.to_str().unwrap(),
            "--json",
        ]);
        assert_eq!(
            code, 4,
            "invalid {flag}={val} must exit 4 even with --allow-local-fallback"
        );
    }

    // 1h) CLI safari + --delivery file-hook exits 4 even with --allow-local-fallback
    let code_fh = cli::run([
        "web-review",
        "-C",
        repo.to_str().unwrap(),
        "--project",
        "demo",
        "--task",
        "T1",
        "--force-web",
        "--allow-local-fallback",
        "--driver",
        "safari",
        "--delivery",
        "file-hook",
        "--config",
        cfg_safari.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code_fh, 4);

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 2: Unified sanitized read-only snapshot & zero-UI secret gate + mount prompt
// ============================================================================

#[test]
fn group2_sanitized_snapshot_secret_gate_truncation_and_mount_prompt() {
    let tmp = make_temp_dir("g2");
    let repo = tmp.join("repo");
    init_git_repo(&repo);

    // Normal change + sensitive .env file (must be stripped from snapshot)
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 42 }\n").unwrap();
    fs::write(repo.join(".env"), "DB_PASSWORD=super_plain_env_value\n").unwrap();
    let repo_canon = fs::canonicalize(&repo).unwrap();

    let (raw_diff, summary) = load_diff_with_raw(&repo_canon, &DiffSource::WorkingTree).unwrap();
    let scan = scan_static_flags(&summary);
    let req = BundleRequest {
        repo: repo_canon.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: "CHX-171".to_string(),
        round: "R1".to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        max_bundle_bytes: DEFAULT_FILE_HOOK_SNAPSHOT_BYTES,
    };
    let snap = assemble_verified_bundle_markdown(&req, &repo_canon, &raw_diff, &summary, &scan)
        .expect("clean diff + stripped .env must assemble");
    assert!(!snap.markdown.contains("super_plain_env_value"));
    assert!(snap.markdown.contains("Snapshot Truncated"));
    assert!(!snap.snapshot_truncated);

    // Truncated budget sets Snapshot Truncated: `true`
    let big_content = "pub fn line() -> i32 { 1 }\n".repeat(3000);
    fs::write(repo.join("src/big.rs"), &big_content).unwrap();
    let (raw_big, sum_big) = load_diff_with_raw(&repo_canon, &DiffSource::WorkingTree).unwrap();
    let scan_big = scan_static_flags(&sum_big);
    let small_req = BundleRequest {
        max_bundle_bytes: 32 * 1024,
        ..req.clone()
    };
    let snap_trunc =
        assemble_verified_bundle_markdown(&small_req, &repo_canon, &raw_big, &sum_big, &scan_big)
            .expect("truncated snapshot should still assemble");
    assert!(snap_trunc.snapshot_truncated);
    assert!(
        snap_trunc
            .markdown
            .contains("- **Snapshot Truncated**: `true`")
    );

    // Untracked file containing hardcoded secret must fail with SecretDetected
    let fake_key = format!("sk-proj-{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6");
    fs::write(
        repo.join("src/leak.rs"),
        format!("pub const API_KEY: &str = \"{fake_key}\";\n"),
    )
    .unwrap();
    let (raw_leak, sum_leak) = load_diff_with_raw(&repo_canon, &DiffSource::WorkingTree).unwrap();
    let scan_leak = scan_static_flags(&sum_leak);
    let err =
        assemble_verified_bundle_markdown(&req, &repo_canon, &raw_leak, &sum_leak, &scan_leak)
            .unwrap_err();
    assert!(
        matches!(err, BundleError::SecretDetected { .. }),
        "expected SecretDetected, got: {err:?}"
    );
    fs::remove_file(repo.join("src/leak.rs")).unwrap();

    // Contract file with hardcoded secret must fail with SecretDetected
    let contract_path = tmp.join("bad_contract.md");
    fs::write(&contract_path, format!("token = \"{fake_key}\"\n")).unwrap();
    let contract_req = BundleRequest {
        contract_file: Some(contract_path),
        ..req.clone()
    };
    let (raw_clean, sum_clean) = load_diff_with_raw(&repo_canon, &DiffSource::WorkingTree).unwrap();
    let scan_clean = scan_static_flags(&sum_clean);
    let err_c = assemble_verified_bundle_markdown(
        &contract_req,
        &repo_canon,
        &raw_clean,
        &sum_clean,
        &scan_clean,
    )
    .unwrap_err();
    assert!(matches!(err_c, BundleError::SecretDetected { .. }));

    // Mount prompt invariants: zero raw `git diff`, literal paths, `<scheme>://...`, Snapshot Truncated warning
    let prompt = build_mounted_file_hook_prompt(&MountedPromptInput {
        project: "mochan-skills",
        task: "CHX-171",
        round: "R1",
        tier: ReviewTier::Thorough,
        selected_lenses: &[
            "security-boundary".to_string(),
            "correctness-linescan".to_string(),
        ],
        turn_token: "TURN-TOKEN-1234",
        repo_canon: &repo_canon,
        snapshot_path: Path::new("/tmp/inbox/turn1/context-snapshot.md"),
        report_tmp_path: Path::new("/tmp/inbox/turn1/report.md.tmp"),
        report_final_path: Path::new("/tmp/inbox/turn1/report.md"),
        snapshot_truncated: true,
        skill_handle: "@adaptive-review",
    });
    assert!(!prompt.contains("git diff"));
    assert!(prompt.contains("/tmp/inbox/turn1/context-snapshot.md"));
    assert!(prompt.contains("/tmp/inbox/turn1/report.md.tmp"));
    assert!(prompt.contains("/tmp/inbox/turn1/report.md"));
    assert!(prompt.contains("<!-- TURN-TOKEN-1234 -->"));
    assert!(prompt.contains("<!-- REVIEW_EOF -->"));
    assert!(prompt.contains("<scheme>://..."));
    assert!(prompt.contains("Snapshot Truncated"));
    assert!(prompt.contains("write_to_file"));
    assert!(prompt.contains("严禁通过 `python3`"));
    assert!(
        !prompt.contains("http://") && !prompt.contains("https://") && !prompt.contains("file://")
    );

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 3: Zero-side-effect pre-create inbox validation & exclusive turn_dir
// ============================================================================

#[test]
fn group3_zero_side_effect_inbox_validation_and_exclusive_turn_dir() {
    let tmp = make_temp_dir("g3");
    let mount_root = tmp.join("workspace");
    let repo = mount_root.join("my-repo");
    let outside = tmp.join("outside");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let repo_canon = fs::canonicalize(&repo).unwrap();

    // 3a) mount_root does NOT contain repo -> WEB_MOUNT_ROOT_MISMATCH
    let err_m =
        validate_and_prepare_inbox_dir(&repo_canon, &outside, &outside.join("inbox")).unwrap_err();
    assert_eq!(err_m.code, "WEB_MOUNT_ROOT_MISMATCH");
    assert!(!outside.join("inbox").exists());

    // 3b) inbox inside repo -> WEB_HANDOFF_INBOX_INVALID, ZERO directories created
    let bad_in_repo = repo.join("nested/sub/inbox");
    let err_in =
        validate_and_prepare_inbox_dir(&repo_canon, &mount_root, &bad_in_repo).unwrap_err();
    assert_eq!(err_in.code, "WEB_HANDOFF_INBOX_INVALID");
    assert!(!repo.join("nested").exists());

    // 3c) inbox with `..` traversal -> WEB_HANDOFF_INBOX_INVALID, ZERO directories created
    let bad_dotdot = mount_root.join("ok/../escaped/inbox");
    let err_dd = validate_and_prepare_inbox_dir(&repo_canon, &mount_root, &bad_dotdot).unwrap_err();
    assert_eq!(err_dd.code, "WEB_HANDOFF_INBOX_INVALID");
    assert!(!mount_root.join("ok").exists());
    assert!(!mount_root.join("escaped").exists());

    // 3d) inbox equal to mount_root (overlaps repo!) -> WEB_HANDOFF_INBOX_INVALID
    let err_eq = validate_and_prepare_inbox_dir(&repo_canon, &mount_root, &mount_root).unwrap_err();
    assert_eq!(err_eq.code, "WEB_HANDOFF_INBOX_INVALID");

    // 3e) intermediate symlink -> WEB_HANDOFF_INBOX_INVALID, ZERO dirs created under target
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let sym = mount_root.join("sym-inbox");
        symlink(&outside, &sym).unwrap();
        let err_sym =
            validate_and_prepare_inbox_dir(&repo_canon, &mount_root, &sym.join("deep/dir"))
                .unwrap_err();
        assert_eq!(err_sym.code, "WEB_HANDOFF_INBOX_INVALID");
        assert!(!outside.join("deep").exists());
    }

    // 3f) Valid sibling inbox inside mount_root -> created with 0700 and exclusive turn_dir works
    let good_inbox = mount_root.join(".ar-handoff/inbox");
    let (mr_canon, inbox_canon) =
        validate_and_prepare_inbox_dir(&repo_canon, &mount_root, &good_inbox)
            .expect("valid sibling inbox must succeed");
    assert_eq!(mr_canon, fs::canonicalize(&mount_root).unwrap());
    assert_eq!(inbox_canon, fs::canonicalize(&good_inbox).unwrap());

    let (name1, dir1) = create_exclusive_turn_dir(&inbox_canon, "proj", "CHX-171", "R1").unwrap();
    let (name2, dir2) = create_exclusive_turn_dir(&inbox_canon, "proj", "CHX-171", "R1").unwrap();
    assert_ne!(name1, name2);
    assert_ne!(dir1, dir2);
    assert!(dir1.is_dir() && dir2.is_dir());

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 8: Kernel DirEventWatcher early wakeup (30s slice), storm throttling, safe read
// ============================================================================

#[test]
fn group8_kernel_dir_watcher_early_wakeup_and_regular_file_bounds() {
    use ar_route::file_hook::{ParsedHandoffReport, try_harvest_verified_handoff_file};
    use ar_route::file_hook_kqueue::{DirEventWatcher, read_regular_file_bounded};
    use std::time::{Duration, Instant};

    let tmp = make_temp_dir("g8");
    let turn_dir = tmp.join("turn-kqueue");
    fs::create_dir_all(&turn_dir).unwrap();

    // 8a) Long 30s slice wakes up in < 3s when `.tmp` is atomically renamed to `report.md` after 80ms
    let mut watcher = DirEventWatcher::new(&turn_dir).expect("create DirEventWatcher");
    let td_clone = turn_dir.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        let tmp_file = td_clone.join("report.md.tmp");
        let final_file = td_clone.join("report.md");
        let body = concat!(
            "<!-- TOK-KQUEUE -->\n",
            "All clear.\n",
            "<<<REVIEW_JSON_START>>>\n",
            "```json\n",
            "{\"decision\":\"PASS\",\"findings\":[]}\n",
            "```\n",
            "<<<REVIEW_JSON_END>>>\n",
            "<!-- REVIEW_EOF -->\n"
        );
        fs::write(&tmp_file, body).unwrap();
        let rename_at = Instant::now();
        fs::rename(&tmp_file, &final_file).unwrap();
        rename_at
    });

    let wait_started = Instant::now();
    let woke = watcher
        .wait_timeout(Duration::from_secs(30))
        .expect("watcher wait_timeout");
    let elapsed_total = wait_started.elapsed();
    let rename_at = writer.join().unwrap();
    let harvest = try_harvest_verified_handoff_file(&turn_dir, "TOK-KQUEUE", 4 * 1024 * 1024)
        .expect("harvest read")
        .expect("report present");
    let rename_to_harvest_ms = rename_at.elapsed().as_millis();
    assert!(
        matches!(harvest, ParsedHandoffReport::Complete { ref decision, .. } if decision == "PASS"),
        "expected Complete PASS, got: {harvest:?}"
    );
    #[cfg(unix)]
    {
        assert!(woke, "Unix kqueue/inotify watcher must report wakeup=true");
        assert!(
            elapsed_total < Duration::from_secs(3),
            "expected early wakeup < 3s for 30s slice, took {elapsed_total:?} (rename->harvest={rename_to_harvest_ms}ms)"
        );
    }

    // 8b) Symlink target refused by read_regular_file_bounded (O_NOFOLLOW)
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real = tmp.join("real.txt");
        fs::write(&real, "secret").unwrap();
        let link = turn_dir.join("sym.md");
        symlink(&real, &link).unwrap();
        let err = read_regular_file_bounded(&link, 1024).unwrap_err();
        assert!(!err.is_empty());
    }

    // 8c) Event storm (50 unrelated file touches) does not break watcher & monotonic throttle caps probes
    let mut storm_watcher = DirEventWatcher::new(&turn_dir).unwrap();
    let td_storm = turn_dir.clone();
    let storm_thread = std::thread::spawn(move || {
        for i in 0..50 {
            let p = td_storm.join(format!("noise-{i}.tmp"));
            let _ = fs::write(&p, "x");
            let _ = fs::remove_file(&p);
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    let mut ui_probe_count = 0usize;
    let probe_interval = Duration::from_millis(60);
    let mut last_probe = Instant::now();
    let storm_deadline = Instant::now() + Duration::from_millis(180);
    while Instant::now() < storm_deadline {
        let rem = storm_deadline.saturating_duration_since(Instant::now());
        let _ = storm_watcher.wait_timeout(rem.min(Duration::from_millis(50)));
        if last_probe.elapsed() >= probe_interval {
            ui_probe_count += 1;
            last_probe = Instant::now();
        }
    }
    storm_thread.join().unwrap();
    assert!(
        ui_probe_count <= 4,
        "monotonic throttle must cap UI probes under 50-event storm, got {ui_probe_count}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 10: Streaming first-line partial write, strict markers & strict JSON object
// ============================================================================

#[test]
fn group10_strict_handoff_report_parser_and_pre_renamed_harvest() {
    use ar_route::file_hook::{
        ParsedHandoffReport, parse_strict_handoff_report, try_harvest_verified_handoff_file,
    };

    let tok = "TURN-ABC-123";

    // 10a) Empty / whitespace -> Incomplete
    assert_eq!(
        parse_strict_handoff_report("   \n\t ", tok),
        ParsedHandoffReport::Incomplete
    );

    // 10b) First non-empty line streaming partial write (NO trailing newline yet) -> Incomplete, NOT WrongToken!
    assert_eq!(
        parse_strict_handoff_report("<!-- TURN-AB", tok),
        ParsedHandoffReport::Incomplete
    );
    assert_eq!(
        parse_strict_handoff_report("\n  <!-- TU", tok),
        ParsedHandoffReport::Incomplete
    );

    // 10c) First non-empty line finished with `\n` but wrong token -> WrongToken
    assert!(matches!(
        parse_strict_handoff_report("<!-- OTHER-TOKEN -->\nworking...", tok),
        ParsedHandoffReport::WrongToken { .. }
    ));

    // 10d) Mid-body quoted `<!-- REVIEW_EOF -->` before real end -> Incomplete (not harvested early)
    let mid_body_eof = format!(
        "<!-- {tok} -->\n\
         Example footer:\n\
         <!-- REVIEW_EOF -->\n\
         Still writing findings..."
    );
    assert_eq!(
        parse_strict_handoff_report(&mid_body_eof, tok),
        ParsedHandoffReport::Incomplete
    );

    // 10e) Complete report with mid-body inline mention of markers still succeeds cleanly
    let valid = format!(
        "<!-- {tok} -->\n\
         Reviewed `<<<REVIEW_JSON_START>>>` handling and `<!-- REVIEW_EOF -->` footer.\n\
         <<<REVIEW_JSON_START>>>\n\
         ```json\n\
         {{\"decision\": \"REQUEST_CHANGES\", \"findings\": [{{\"severity\": \"HIGH\"}}]}}\n\
         ```\n\
         <<<REVIEW_JSON_END>>>\n\
         <!-- REVIEW_EOF -->\n"
    );
    match parse_strict_handoff_report(&valid, tok) {
        ParsedHandoffReport::Complete {
            decision,
            parsed_json,
            ..
        } => {
            assert_eq!(decision, "REQUEST_CHANGES");
            assert!(parsed_json.is_object());
        }
        other => panic!("expected Complete, got {other:?}"),
    }

    // 10f) Wrong token with EOF -> WrongToken
    let wrong_eof = concat!(
        "<!-- WRONG-TOK -->\n",
        "<<<REVIEW_JSON_START>>>\n",
        "{\"decision\":\"PASS\"}\n",
        "<<<REVIEW_JSON_END>>>\n",
        "<!-- REVIEW_EOF -->\n"
    );
    assert!(matches!(
        parse_strict_handoff_report(wrong_eof, tok),
        ParsedHandoffReport::WrongToken { .. }
    ));

    // 10g) Malformed JSON, top-level scalar/array, or invalid decision -> InvalidReport
    for bad_json in [
        "{broken json",
        "\"PASS\"",
        "[\"PASS\"]",
        "{\"decision\":\"MAYBE\"}",
        "{\"findings\":[]}",
    ] {
        let rep = format!(
            "<!-- {tok} -->\n\
             <<<REVIEW_JSON_START>>>\n\
             {bad_json}\n\
             <<<REVIEW_JSON_END>>>\n\
             <!-- REVIEW_EOF -->\n"
        );
        assert!(
            matches!(
                parse_strict_handoff_report(&rep, tok),
                ParsedHandoffReport::InvalidReport { .. }
            ),
            "expected InvalidReport for payload {bad_json}"
        );
    }

    // 10h) Duplicate standalone REVIEW_JSON_START -> InvalidReport
    let dup = format!(
        "<!-- {tok} -->\n\
         <<<REVIEW_JSON_START>>>\n\
         <<<REVIEW_JSON_START>>>\n\
         {{\"decision\":\"PASS\"}}\n\
         <<<REVIEW_JSON_END>>>\n\
         <!-- REVIEW_EOF -->\n"
    );
    assert!(matches!(
        parse_strict_handoff_report(&dup, tok),
        ParsedHandoffReport::InvalidReport { .. }
    ));

    // 10i) Pre-renamed `report.md` already on disk before wait loop starts -> zero-race harvest
    let tmp = make_temp_dir("g10");
    fs::write(tmp.join("report.md"), &valid).unwrap();
    let harvested = try_harvest_verified_handoff_file(&tmp, tok, 1024 * 1024)
        .unwrap()
        .unwrap();
    assert!(matches!(
        harvested,
        ParsedHandoffReport::Complete { ref decision, .. } if decision == "REQUEST_CHANGES"
    ));
    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 4: Handoff v1 persistence, corrupt state detection & Bundle clears handoff_v1
// ============================================================================

#[test]
fn group4_handoff_v1_persistence_corrupt_state_and_bundle_clears_handoff() {
    use ar_route::config::{ChromeRuntimePaths, WebConfig};
    use ar_route::project_thread::PendingProjectTurn;
    use ar_route::web_state::{
        SessionState, now_epoch_secs, read_persisted_last_model, read_session_state,
        state_file_path, write_session_state, write_session_state_clearing_handoff,
        write_session_state_with_handoff,
    };
    use ar_route::web_state_handoff::{
        HandoffMetaAction, HandoffPhase, HandoffStateMeta, is_reusable_gemini_app_url,
        read_handoff_meta_strict,
    };

    let tmp = make_temp_dir("g4");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&st_dir).unwrap();
    let spath = state_file_path(&st_dir, "mochan-skills", "CHX-171");

    // 4a) Legacy JSON without handoff_v1 reads cleanly as Ok(None)
    let st = SessionState {
        project: "mochan-skills".to_string(),
        task: "CHX-171".to_string(),
        session_url: "gemini-app://thread/mochan-skills".to_string(),
        thread_tag: "[Review:mochan-skills:CHX-171]".to_string(),
        browser_page_id: Some("gemini-app:9001".to_string()),
        last_round: "R1".to_string(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: Some("send_unconfirmed".to_string()),
        in_progress: true,
        last_round_succeeded: false,
        baseline_count: 2,
        baseline_last_text: String::new(),
        tier: Some("standard".to_string()),
        bundle_path: None,
        last_mode: Some("Tasks".to_string()),
        safari_app_url: None,
        safari_account: None,
    };
    write_session_state(&spath, &st).unwrap();
    assert_eq!(read_handoff_meta_strict(&spath).unwrap(), None);
    assert!(is_reusable_gemini_app_url(&st.session_url));
    assert!(!is_reusable_gemini_app_url("gemini-app://thread/"));

    // 4b) Writing handoff_v1 + last_model is preserved by subsequent write_session_state calls
    let meta = HandoffStateMeta {
        turn_token: "TOK-G4-001".to_string(),
        phase: HandoffPhase::PreClick,
        mount_root: tmp.join("ws"),
        inbox_dir: tmp.join("ws/.inbox"),
        turn_dir_name: "mochan-skills-CHX-171-R1-abc".to_string(),
        baseline_turns: Some(2),
        driver: "gemini-app".to_string(),
        window_id: Some("9001".to_string()),
        snapshot_truncated: false,
    };
    write_session_state_with_handoff(
        &spath,
        &st,
        Some("Carbon"),
        HandoffMetaAction::Set(meta.clone()),
    )
    .unwrap();
    write_session_state(&spath, &st).unwrap();
    assert_eq!(read_handoff_meta_strict(&spath).unwrap(), Some(meta));
    assert_eq!(read_persisted_last_model(&spath).as_deref(), Some("Carbon"));

    // 4c) Starting a new Bundle turn clears stale handoff_v1 explicitly!
    write_session_state_clearing_handoff(&spath, &st, Some("Neon")).unwrap();
    assert_eq!(read_handoff_meta_strict(&spath).unwrap(), None);
    assert_eq!(read_persisted_last_model(&spath).as_deref(), Some("Neon"));

    // 4d) Corrupted handoff_v1 fails strictly with WEB_STATE_CORRUPT (never silently None)
    let raw_corrupt = json!({
        "project": "mochan-skills",
        "task": "CHX-171",
        "session_url": "gemini-app://thread/mochan-skills",
        "thread_tag": "[Review:mochan-skills:CHX-171]",
        "browser_page_id": "gemini-app:9001",
        "last_round": "R1",
        "in_progress": true,
        "handoff_v1": { "turn_token": "", "phase": "invalid_phase" }
    });
    fs::write(&spath, serde_json::to_string_pretty(&raw_corrupt).unwrap()).unwrap();
    let err = read_handoff_meta_strict(&spath).unwrap_err();
    assert_eq!(err.code, "WEB_STATE_CORRUPT");

    // Verify PendingProjectTurn 6-field struct literal still compiles untouched
    let _pt = PendingProjectTurn {
        task: "CHX-171".to_string(),
        round: "R1".to_string(),
        thread_tag: "[Review:mochan-skills:CHX-171]".to_string(),
        turn_marker: "[Turn:CHX-171:R1]".to_string(),
        baseline_count: 1,
        submitted_at_epoch_secs: now_epoch_secs(),
    };

    // Verify WebConfig unchanged struct literal compiles untouched
    let _cfg = WebConfig {
        drive_root: tmp.join("drive"),
        state_dir: st_dir.clone(),
        skill_src_dir: None,
        orca_bin: PathBuf::from("orca"),
        driver: BrowserDriver::GeminiApp,
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Tasks".to_string(),
        gemini_thinking: None,
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 60,
        poll_interval_ms: 50,
        fallback_on_web_error: false,
        archive_fallback: ar_route::config::ArchiveFallback::Notebook,
        stale_archive_days: 3,
    };
    let _ = read_session_state(&spath).unwrap();

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 5: Concurrent dual waiters in-lock anti-overwrite & last-chance harvest
// ============================================================================

#[test]
fn group5_dual_waiter_in_lock_anti_overwrite_and_last_chance_success() {
    use ar_route::config::{ArchiveFallback, ChromeRuntimePaths, WebConfig};
    use ar_route::file_hook::{
        FileHookWaitContext, FileHookWaitUiProbe, wait_for_file_hook_report,
    };
    use ar_route::project_lease::reserve_gemini_app_project_lease;
    use ar_route::project_thread::PendingProjectTurn;
    use ar_route::web_gemini::WebReviewMode;
    use ar_route::web_state::{
        SessionState, now_epoch_secs, read_session_state, state_file_path,
        write_session_state_with_handoff,
    };
    use ar_route::web_state_handoff::{
        HandoffMetaAction, HandoffPhase, HandoffStateMeta, read_handoff_meta_strict,
    };
    use std::sync::{Arc, Barrier};

    let tmp = make_temp_dir("g5");
    let st_dir = tmp.join("state");
    let ws = tmp.join("ws");
    let inbox = ws.join(".inbox");
    let turn_name = "mochan-skills-CHX-171-R1-dual";
    let turn_dir = inbox.join(turn_name);
    fs::create_dir_all(&st_dir).unwrap();
    fs::create_dir_all(&turn_dir).unwrap();

    let cfg = WebConfig {
        drive_root: tmp.join("drive"),
        state_dir: st_dir.clone(),
        skill_src_dir: None,
        orca_bin: PathBuf::from("orca"),
        driver: BrowserDriver::GeminiApp,
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Tasks".to_string(),
        gemini_thinking: None,
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 15,
        poll_interval_ms: 40,
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Notebook,
        stale_archive_days: 3,
    };

    let spath = state_file_path(&st_dir, "mochan-skills", "CHX-171");
    let meta = HandoffStateMeta {
        turn_token: "TOK-DUAL-1".to_string(),
        phase: HandoffPhase::SubmittedWaiting,
        mount_root: ws.clone(),
        inbox_dir: inbox.clone(),
        turn_dir_name: turn_name.to_string(),
        baseline_turns: Some(1),
        driver: "gemini-app".to_string(),
        window_id: Some("9010".to_string()),
        snapshot_truncated: false,
    };
    let inflight = SessionState {
        project: "mochan-skills".to_string(),
        task: "CHX-171".to_string(),
        session_url: "gemini-app://thread/mochan-skills".to_string(),
        thread_tag: "[Review:mochan-skills:CHX-171]".to_string(),
        browser_page_id: Some("gemini-app:9010".to_string()),
        last_round: "R1".to_string(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: None,
        in_progress: true,
        last_round_succeeded: false,
        baseline_count: 1,
        baseline_last_text: String::new(),
        tier: Some("standard".to_string()),
        bundle_path: None,
        last_mode: Some("Tasks".to_string()),
        safari_app_url: None,
        safari_account: None,
    };
    write_session_state_with_handoff(
        &spath,
        &inflight,
        Some("Carbon"),
        HandoffMetaAction::Set(meta.clone()),
    )
    .unwrap();
    reserve_gemini_app_project_lease(
        &st_dir,
        "mochan-skills",
        PendingProjectTurn {
            task: "CHX-171".to_string(),
            round: "R1".to_string(),
            thread_tag: "[Review:mochan-skills:CHX-171]".to_string(),
            turn_marker: "[Turn:CHX-171:R1]".to_string(),
            baseline_count: 1,
            submitted_at_epoch_secs: now_epoch_secs(),
        },
        &meta.turn_token,
        "gemini-app:9010",
    )
    .unwrap();

    // Write valid report right before Waiter A starts, then Waiter B enters after turn_dir is gone
    // and UI reports finished with no file -> B must detect completed disk state inside lock and
    // reuse stored report returning Ok(WebCompleted) instead of overwriting success with failure!
    let valid_report = concat!(
        "<!-- TOK-DUAL-1 -->\n",
        "Looks great.\n",
        "<<<REVIEW_JSON_START>>>\n",
        "{\"decision\":\"PASS\",\"findings\":[]}\n",
        "<<<REVIEW_JSON_END>>>\n",
        "<!-- REVIEW_EOF -->\n"
    );
    fs::write(turn_dir.join("report.md"), valid_report).unwrap();

    let barrier = Arc::new(Barrier::new(2));
    let cfg_a = cfg.clone();
    let spath_a = spath.clone();
    let meta_a = meta.clone();
    let b_a = Arc::clone(&barrier);
    let h_a = std::thread::spawn(move || {
        let ctx = FileHookWaitContext {
            project: "mochan-skills",
            task: "CHX-171",
            round: "R1",
            tier: ReviewTier::Standard,
            thread_tag: "[Review:mochan-skills:CHX-171]",
            bundle_path: None,
            last_model: Some("Carbon"),
        };
        let res = wait_for_file_hook_report(&cfg_a, &spath_a, &ctx, &meta_a, None, || {
            FileHookWaitUiProbe::Active {
                has_stop: false,
                approval_banner: None,
                on_target_thread: true,
                cur_turns: Some(2),
            }
        });
        b_a.wait();
        res
    });

    // Waiter B waits until A has harvested & deleted turn_dir, then runs with UI saying finished & missing file!
    barrier.wait();
    assert!(!turn_dir.exists(), "Waiter A must have cleaned up turn_dir");
    let ctx_b = FileHookWaitContext {
        project: "mochan-skills",
        task: "CHX-171",
        round: "R1",
        tier: ReviewTier::Standard,
        thread_tag: "[Review:mochan-skills:CHX-171]",
        bundle_path: None,
        last_model: Some("Carbon"),
    };
    let res_b = wait_for_file_hook_report(&cfg, &spath, &ctx_b, &meta, None, || {
        FileHookWaitUiProbe::Active {
            has_stop: false,
            approval_banner: None,
            on_target_thread: true,
            cur_turns: Some(2),
        }
    });

    let out_a = h_a.join().unwrap().expect("Waiter A must succeed");
    let out_b = res_b.expect("Waiter B must reuse completed state instead of failing");
    assert_eq!(out_a.mode, WebReviewMode::WebCompleted);
    assert_eq!(out_b.mode, WebReviewMode::WebCompleted);
    assert_eq!(out_b.review_decision.as_deref(), Some("PASS"));

    let st_final = read_session_state(&spath).unwrap();
    assert!(!st_final.in_progress);
    assert!(st_final.last_round_succeeded);
    let handoff_final = read_handoff_meta_strict(&spath).unwrap().unwrap();
    assert_eq!(handoff_final.phase, HandoffPhase::Completed);

    // 5b) Last-chance file arrival right when UI probe concludes missing -> success wins!
    let turn_name2 = "mochan-skills-CHX-171-R2-lastchance";
    let turn_dir2 = inbox.join(turn_name2);
    fs::create_dir_all(&turn_dir2).unwrap();
    let meta2 = HandoffStateMeta {
        turn_token: "TOK-LAST-2".to_string(),
        phase: HandoffPhase::SubmittedWaiting,
        mount_root: ws.clone(),
        inbox_dir: inbox.clone(),
        turn_dir_name: turn_name2.to_string(),
        baseline_turns: Some(2),
        driver: "gemini-app".to_string(),
        window_id: Some("9010".to_string()),
        snapshot_truncated: false,
    };
    let st2 = SessionState {
        last_round: "R2".to_string(),
        in_progress: true,
        last_round_succeeded: false,
        ..inflight.clone()
    };
    write_session_state_with_handoff(
        &spath,
        &st2,
        Some("Neon"),
        HandoffMetaAction::Set(meta2.clone()),
    )
    .unwrap();
    let probe_calls = std::cell::Cell::new(0usize);
    let td2 = turn_dir2.clone();
    let ctx2 = FileHookWaitContext {
        project: "mochan-skills",
        task: "CHX-171",
        round: "R2",
        tier: ReviewTier::Standard,
        thread_tag: "[Review:mochan-skills:CHX-171]",
        bundle_path: None,
        last_model: Some("Neon"),
    };
    let out2 = wait_for_file_hook_report(&cfg, &spath, &ctx2, &meta2, None, || {
        let c = probe_calls.get() + 1;
        probe_calls.set(c);
        if c == 3 {
            // Arrives on the 3rd "finished with no file" probe -> last-chance lock check must harvest!
            fs::write(
                td2.join("report.md"),
                concat!(
                    "<!-- TOK-LAST-2 -->\n",
                    "Late arrival.\n",
                    "<<<REVIEW_JSON_START>>>\n",
                    "{\"decision\":\"PASS\",\"findings\":[]}\n",
                    "<<<REVIEW_JSON_END>>>\n",
                    "<!-- REVIEW_EOF -->\n"
                ),
            )
            .unwrap();
        }
        FileHookWaitUiProbe::Active {
            has_stop: false,
            approval_banner: None,
            on_target_thread: true,
            cur_turns: Some(3),
        }
    })
    .expect("last-chance arrival must convert to WebCompleted");
    assert_eq!(out2.mode, WebReviewMode::WebCompleted);

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 7: Cross-driver shared project lease, lock-free concurrency & R2 guard
// ============================================================================

#[test]
fn group7_cross_driver_project_lease_token_release_and_r2_guard() {
    use ar_route::config::{ArchiveFallback, ChromeRuntimePaths, WebConfig};
    use ar_route::orca_exec::BrowserLockGuard;
    use ar_route::project_lease::{
        read_project_lease_side_fields, release_project_turn_if_owned_with_token,
        reserve_gemini_app_project_lease,
    };
    use ar_route::project_thread::{
        PendingProjectTurn, ProjectThreadRecord, check_project_thread_lease_before_submit,
        read_project_thread, write_project_thread,
    };
    use ar_route::web_gemini::{
        WebReviewOverrides, WebReviewRequest, run_web_review_with_overrides,
    };
    use ar_route::web_state::{SessionState, now_epoch_secs, state_file_path, write_session_state};
    use std::time::{Duration, Instant};

    let tmp = make_temp_dir("g7");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&st_dir).unwrap();

    // 7a) Gemini.app reserves lease on project with existing Safari routing -> Safari routing preserved!
    let saf_cfg = SafariDriverConfig {
        app_url: "https://gemini.google.com/u/1/app".to_string(),
        account_selector: Some("reviewer-cn".to_string()),
    };
    write_project_thread(
        &st_dir,
        &ProjectThreadRecord {
            project: "mochan-skills".to_string(),
            session_url: "https://gemini.google.com/u/1/app/slug123".to_string(),
            browser_page_id: Some("safari:77889".to_string()),
            mode: "Tasks".to_string(),
            pinned_title: "mochan-skills".to_string(),
            known_turn_count: 2,
            safari_app_url: saf_cfg.app_url.clone(),
            safari_account: saf_cfg.account_selector.clone(),
            pending_turn: None,
            updated_at_epoch_secs: now_epoch_secs(),
        },
    )
    .unwrap();

    let st_a = SessionState {
        project: "mochan-skills".to_string(),
        task: "TASK-A".to_string(),
        session_url: "gemini-app://thread/mochan-skills".to_string(),
        thread_tag: "[Review:mochan-skills:TASK-A]".to_string(),
        browser_page_id: Some("gemini-app:101".to_string()),
        last_round: "R1".to_string(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: None,
        in_progress: true,
        last_round_succeeded: false,
        baseline_count: 2,
        baseline_last_text: String::new(),
        tier: Some("standard".to_string()),
        bundle_path: None,
        last_mode: Some("Tasks".to_string()),
        safari_app_url: None,
        safari_account: None,
    };
    write_session_state(&state_file_path(&st_dir, "mochan-skills", "TASK-A"), &st_a).unwrap();

    reserve_gemini_app_project_lease(
        &st_dir,
        "mochan-skills",
        PendingProjectTurn {
            task: "TASK-A".to_string(),
            round: "R1".to_string(),
            thread_tag: "[Review:mochan-skills:TASK-A]".to_string(),
            turn_marker: "[Turn:TASK-A:R1]".to_string(),
            baseline_count: 2,
            submitted_at_epoch_secs: now_epoch_secs(),
        },
        "TOK-NEW-999",
        "gemini-app:101",
    )
    .unwrap();

    // Safari attempting TASK-B while Gemini.app holds lease -> WEB_PROJECT_THREAD_BUSY (even with mismatched Safari account!)
    let other_saf = SafariDriverConfig {
        app_url: "https://gemini.google.com/u/1/app".to_string(),
        account_selector: Some("different-account".to_string()),
    };
    let busy = check_project_thread_lease_before_submit(
        &st_dir,
        "mochan-skills",
        "TASK-B",
        "R1",
        &other_saf,
    )
    .unwrap_err();
    assert_eq!(busy.code, "WEB_PROJECT_THREAD_BUSY");

    // Wrong turn_token must NOT release lease!
    release_project_turn_if_owned_with_token(
        &st_dir,
        "mochan-skills",
        "TASK-A",
        "R1",
        Some("TOK-STALE-000"),
        Some(3),
    );
    assert!(
        read_project_thread(&st_dir, "mochan-skills")
            .unwrap()
            .unwrap()
            .pending_turn
            .is_some()
    );

    // Correct turn_token releases lease AND clears side fields while preserving Safari routing!
    let done_ga = SessionState {
        in_progress: false,
        last_round_succeeded: true,
        ..st_a.clone()
    };
    write_session_state(
        &state_file_path(&st_dir, "mochan-skills", "TASK-A"),
        &done_ga,
    )
    .unwrap();
    release_project_turn_if_owned_with_token(
        &st_dir,
        "mochan-skills",
        "TASK-A",
        "R1",
        Some("TOK-NEW-999"),
        Some(3),
    );
    let rec_after = read_project_thread(&st_dir, "mochan-skills")
        .unwrap()
        .unwrap();
    assert!(rec_after.pending_turn.is_none());
    assert_eq!(
        rec_after.session_url,
        "https://gemini.google.com/u/1/app/slug123"
    );
    assert_eq!(rec_after.safari_account.as_deref(), Some("reviewer-cn"));
    assert_eq!(
        read_project_lease_side_fields(&st_dir, "mochan-skills").unwrap(),
        (None, None)
    );

    // Idle Safari switch-back: matching account succeeds; wrong account -> SAFARI_ACCOUNT_MISMATCH
    assert!(
        check_project_thread_lease_before_submit(
            &st_dir,
            "mochan-skills",
            "TASK-B",
            "R1",
            &saf_cfg,
        )
        .unwrap()
        .is_some()
    );
    let acct_err = check_project_thread_lease_before_submit(
        &st_dir,
        "mochan-skills",
        "TASK-B",
        "R1",
        &other_saf,
    )
    .unwrap_err();
    assert_eq!(acct_err.code, "SAFARI_ACCOUNT_MISMATCH");

    // 7b) Pure Gemini.app record (empty Safari web routing) when idle -> Safari gets Ok(None) to discover sidebar!
    reserve_gemini_app_project_lease(
        &st_dir,
        "pure-ga-proj",
        PendingProjectTurn {
            task: "T1".to_string(),
            round: "R1".to_string(),
            thread_tag: "[Review:pure-ga-proj:T1]".to_string(),
            turn_marker: "[Turn:T1:R1]".to_string(),
            baseline_count: 0,
            submitted_at_epoch_secs: now_epoch_secs(),
        },
        "TOK-PURE",
        "gemini-app:202",
    )
    .unwrap();
    release_project_turn_if_owned_with_token(
        &st_dir,
        "pure-ga-proj",
        "T1",
        "R1",
        Some("TOK-PURE"),
        Some(1),
    );
    assert_eq!(
        check_project_thread_lease_before_submit(&st_dir, "pure-ga-proj", "T2", "R1", &saf_cfg)
            .unwrap(),
        None
    );

    // 7c) Bidirectional cross-driver R2 guard (GeminiApp -> Safari and Safari -> GeminiApp) -> WEB_DRIVER_MISMATCH
    let repo = tmp.join("repo");
    init_git_repo(&repo);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 99 }\n").unwrap();
    let done_ga = SessionState {
        in_progress: false,
        last_round_succeeded: true,
        ..st_a
    };
    write_session_state(
        &state_file_path(&st_dir, "mochan-skills", "TASK-A"),
        &done_ga,
    )
    .unwrap();
    let cfg_saf_r2 = WebConfig {
        drive_root: tmp.join("drive"),
        state_dir: st_dir.clone(),
        skill_src_dir: None,
        orca_bin: PathBuf::from("/nonexistent/orca"),
        driver: BrowserDriver::Safari(saf_cfg.clone()),
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: Some("auto".to_string()),
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 60,
        poll_interval_ms: 50,
        fallback_on_web_error: true,
        archive_fallback: ArchiveFallback::Notebook,
        stale_archive_days: 3,
    };
    let req_r2 = WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: "TASK-A".to_string(),
        round: "R2".to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: true,
    };
    let mismatch =
        run_web_review_with_overrides(&cfg_saf_r2, &req_r2, &WebReviewOverrides::default())
            .unwrap_err();
    assert_eq!(mismatch.exit_code, 4);
    assert_eq!(mismatch.error_code.as_deref(), Some("WEB_DRIVER_MISMATCH"));

    // 7d) Lock-free wait allows Project B to acquire BrowserLockGuard in < 200ms
    let lock_t0 = Instant::now();
    let _guard = BrowserLockGuard::acquire(&st_dir, Duration::from_secs(2)).unwrap();
    assert!(lock_t0.elapsed() < Duration::from_millis(200));

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 9: Stalled .tmp with switched thread or unknown turns preserves lease
// ============================================================================

#[test]
fn group9_stalled_tmp_with_switched_thread_or_unknown_turns_preserves_inflight() {
    use ar_route::config::{ArchiveFallback, ChromeRuntimePaths, WebConfig};
    use ar_route::file_hook::{
        FileHookWaitContext, FileHookWaitUiProbe, wait_for_file_hook_report,
    };
    use ar_route::project_lease::reserve_gemini_app_project_lease;
    use ar_route::project_thread::{PendingProjectTurn, read_project_thread};
    use ar_route::web_state::{
        SessionState, now_epoch_secs, read_session_state, state_file_path,
        write_session_state_with_handoff,
    };
    use ar_route::web_state_handoff::{HandoffMetaAction, HandoffPhase, HandoffStateMeta};

    for (case_name, baseline_turns, probe_outcome) in [
        (
            "switched-thread",
            Some(1usize),
            FileHookWaitUiProbe::Active {
                has_stop: false,
                approval_banner: None,
                on_target_thread: false,
                cur_turns: Some(2),
            },
        ),
        (
            "unknown-turns",
            Some(1usize),
            FileHookWaitUiProbe::Active {
                has_stop: false,
                approval_banner: None,
                on_target_thread: true,
                cur_turns: None,
            },
        ),
    ] {
        let tmp = make_temp_dir(case_name);
        let st_dir = tmp.join("state");
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let turn_name = format!("proj-T1-R1-{case_name}");
        let turn_dir = inbox.join(&turn_name);
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&turn_dir).unwrap();
        // Write a stalled .tmp file that never finishes
        fs::write(
            turn_dir.join("report.md.tmp"),
            "<!-- TOK-STALL -->\npartial",
        )
        .unwrap();

        let cfg = WebConfig {
            drive_root: tmp.join("drive"),
            state_dir: st_dir.clone(),
            skill_src_dir: None,
            orca_bin: PathBuf::from("orca"),
            driver: BrowserDriver::GeminiApp,
            chrome_profile: None,
            chrome_runtime: ChromeRuntimePaths::default(),
            gemini_model: "Carbon".to_string(),
            gemini_mode: "Tasks".to_string(),
            gemini_thinking: None,
            gemini_thinking_by_tier: None,
            skill_handle: "@adaptive-review".to_string(),
            task_timeout_secs: 1, // 1s > 600ms fast stall threshold
            poll_interval_ms: 40,
            fallback_on_web_error: false,
            archive_fallback: ArchiveFallback::Notebook,
            stale_archive_days: 3,
        };
        let spath = state_file_path(&st_dir, "proj", "T1");
        let meta = HandoffStateMeta {
            turn_token: "TOK-STALL".to_string(),
            phase: HandoffPhase::SubmittedWaiting,
            mount_root: ws.clone(),
            inbox_dir: inbox.clone(),
            turn_dir_name: turn_name.clone(),
            baseline_turns,
            driver: "gemini-app".to_string(),
            window_id: Some("9099".to_string()),
            snapshot_truncated: false,
        };
        let st = SessionState {
            project: "proj".to_string(),
            task: "T1".to_string(),
            session_url: "gemini-app://thread/proj".to_string(),
            thread_tag: "[Review:proj:T1]".to_string(),
            browser_page_id: Some("gemini-app:9099".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: now_epoch_secs(),
            archived: false,
            archive_action: None,
            in_progress: true,
            last_round_succeeded: false,
            baseline_count: 1,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Tasks".to_string()),
            safari_app_url: None,
            safari_account: None,
        };
        write_session_state_with_handoff(
            &spath,
            &st,
            Some("Carbon"),
            HandoffMetaAction::Set(meta.clone()),
        )
        .unwrap();
        reserve_gemini_app_project_lease(
            &st_dir,
            "proj",
            PendingProjectTurn {
                task: "T1".to_string(),
                round: "R1".to_string(),
                thread_tag: "[Review:proj:T1]".to_string(),
                turn_marker: "[Turn:T1:R1]".to_string(),
                baseline_count: 1,
                submitted_at_epoch_secs: now_epoch_secs(),
            },
            "TOK-STALL",
            "gemini-app:9099",
        )
        .unwrap();

        let ctx = FileHookWaitContext {
            project: "proj",
            task: "T1",
            round: "R1",
            tier: ReviewTier::Standard,
            thread_tag: "[Review:proj:T1]",
            bundle_path: None,
            last_model: Some("Carbon"),
        };
        let err =
            wait_for_file_hook_report(&cfg, &spath, &ctx, &meta, None, || probe_outcome.clone())
                .unwrap_err();
        assert_ne!(
            err.code, "WEB_HANDOFF_INCOMPLETE",
            "{case_name}: must NEVER close as WEB_HANDOFF_INCOMPLETE without verified thread+turn completion"
        );
        assert_eq!(err.code, "WEB_SESSION_STILL_RUNNING");
        let st_after = read_session_state(&spath).unwrap();
        assert!(st_after.in_progress, "{case_name}: must stay in_progress");
        assert!(
            read_project_thread(&st_dir, "proj")
                .unwrap()
                .unwrap()
                .pending_turn
                .is_some(),
            "{case_name}: must preserve project lease"
        );
        assert!(turn_dir.exists(), "{case_name}: must NOT delete turn_dir");

        let _ = fs::remove_dir_all(&tmp);
    }
}

// ============================================================================
// Group 11: gemini_app_ax 3-state sidebar, folder chip, blacklist & 5-way check
// ============================================================================

#[test]
fn group11_gemini_app_ax_sidebar_folder_chip_blacklist_and_popover() {
    use ar_route::gemini_app_ax::{
        SidebarThreadLookup, find_model_option_in_popover, is_forbidden_click_label,
        parse_gemini_app_frame,
    };

    // Real-format Gemini.app AX tree snapshot with Notebooks(30) vs All(46, Pinned)
    let tree_ok = "\
1 window Gemini — mochan-skills
  2 split group
    10 list Sidebar
      15 button Unclassified-Item
      20 static text Notebooks
      30 button mochan-skills
      31 button other-notebook
      40 static text All
      46 button mochan-skills, Pinned, Selected
      47 button other-project
    50 scroll area Messages
      51 group Model response
      52 button Copy response
      55 group Model response
      56 button Copy response
    70 group Composer
      80 button github
      85 button Carbon
      90 text area Ask Gemini (settable)
      95 button Submit
";
    let state_ok = json!({
        "ok": true,
        "result": {
            "snapshot": {
                "treeText": tree_ok,
                "disabledElementIndexes": []
            }
        }
    });

    let frame = parse_gemini_app_frame(&state_ok, "mochan-skills", "github", "Carbon");
    match &frame.sidebar_match {
        SidebarThreadLookup::Found(m) => {
            assert_eq!(
                m.index, 46,
                "must select index 46 in All, NOT 30 in Notebooks"
            );
            assert!(m.is_selected);
        }
        other => panic!("expected Found(46), got {other:?}"),
    }
    assert_eq!(frame.mounted_folder_idx, Some(80));
    assert!(frame.model_matches);
    assert_eq!(frame.composer_idx, Some(90));
    assert_eq!(frame.submit_idx, Some(95));
    assert!(!frame.has_stop);
    assert_eq!(frame.approval_banner, None);
    assert_eq!(frame.turn_count, Some(2));

    // Wrong mounted folder chip ("Desktop" instead of "github") -> None
    let wrong_folder_tree = tree_ok.replace("80 button github", "80 button Desktop");
    let state_wrong_folder = json!({
        "ok": true,
        "result": { "snapshot": { "treeText": wrong_folder_tree, "disabledElementIndexes": [] } }
    });
    let f_wf = parse_gemini_app_frame(&state_wrong_folder, "mochan-skills", "github", "Carbon");
    assert_eq!(f_wf.mounted_folder_idx, None);

    // No `All` section -> NotFound (must NOT match item 30 in Notebooks or 15 in Unknown)
    let no_all_tree = "\
1 window Gemini
  10 list Sidebar
    15 button mochan-skills
    20 static text Notebooks
    30 button mochan-skills
  70 group Composer
    80 button github
";
    let state_no_all = json!({
        "ok": true,
        "result": { "snapshot": { "treeText": no_all_tree, "disabledElementIndexes": [] } }
    });
    assert_eq!(
        parse_gemini_app_frame(&state_no_all, "mochan-skills", "github", "Carbon").sidebar_match,
        SidebarThreadLookup::NotFound
    );

    // Duplicate items in `All` -> Ambiguous
    let dup_all_tree = "\
1 window Gemini
  10 list Sidebar
    40 static text All
    46 button mochan-skills, Pinned
    48 button mochan-skills
";
    let state_dup = json!({
        "ok": true,
        "result": { "snapshot": { "treeText": dup_all_tree, "disabledElementIndexes": [] } }
    });
    assert!(matches!(
        parse_gemini_app_frame(&state_dup, "mochan-skills", "github", "Carbon").sidebar_match,
        SidebarThreadLookup::Ambiguous(ref ids) if ids == &[46, 48]
    ));

    // Popover model selection ONLY matches inside popover subtree, ignoring outer buttons
    let popover_tree = "\
1 window Gemini
  70 group Composer
    85 button Carbon
    86 button Neon
  100 popover
    101 button Carbon
    102 button Neon
";
    let state_pop = json!({
        "ok": true,
        "result": { "snapshot": { "treeText": popover_tree, "disabledElementIndexes": [] } }
    });
    assert_eq!(find_model_option_in_popover(&state_pop, "Neon"), Some(102));

    // Forbidden click target blacklist
    for bad in [
        "button Remove",
        "button Remove, Secondary Actions: Remove",
        "button 移除",
        "button Delete",
        "button 删除",
        "button Allow for this chat",
        "button Allow once",
        "button Always allow",
        "button Don’t allow",
        "button 在此对话中允许",
        "button Disconnect",
        "button Share screen",
        "button New chat",
    ] {
        assert!(
            is_forbidden_click_label(bad),
            "must forbid clicking '{bad}'"
        );
    }
    assert!(!is_forbidden_click_label("button Submit"));
    assert!(!is_forbidden_click_label(
        "button (selected) mochan-skills, Pinned"
    ));
    assert!(!is_forbidden_click_label(
        "button Carbon, Choose model, Secondary Actions: Carbon"
    ));

    // Verbatim macOS `com.google.GeminiMacOS` AX tree format from `orca computer get-app-state`:
    // - tab indentation, `, Value: expanded`, `, Secondary Actions: ...`
    // - leading `(selected)` prefix on sidebar & popover buttons
    // - `text entry area (settable)` multi-word role
    // - `container Chat turn navigation, 8 turns, Secondary Actions: increment, decrement`
    // - historical transcript `heading Allow for this chat` / `heading 允许` must NOT false-trigger approval_banner
    // - `button Stop task` (`GEMINI_SHARED_STOP_TASK`) sets `has_stop = true`
    // - `popover, Secondary Actions: cancel` matches `popover` role
    let tree_live = "\
0 standard window Gemini — mochan-skills
\t1 split group
\t\t6 button New chat
\t\t7 scroll area, Secondary Actions: scroll up, scroll down
\t\t\t8 list Sidebar
\t\t\t\t24 outline row
\t\t\t\t\t25 cell
\t\t\t\t\t\t26 button Notebooks, Value: expanded
\t\t\t\t28 outline row
\t\t\t\t\t29 cell
\t\t\t\t\t\t30 button mochan-skills
\t\t\t\t40 outline row
\t\t\t\t\t41 cell
\t\t\t\t\t\t42 button All, Value: expanded
\t\t\t\t44 outline row
\t\t\t\t\t45 cell
\t\t\t\t\t\t46 button (selected) mochan-skills, Pinned
\t\t\t89 scroll bar 0
\t\t97 container Chat turn navigation, 8 turns, Secondary Actions: increment, decrement
\t\t99 scroll area, Value: [chk], Secondary Actions: scroll up, scroll down
\t\t\t100 text entry area (settable) What’s next? [chk]
\t\t102 button Remove, Secondary Actions: Remove
\t\t103 button github
\t\t105 button Carbon, Choose model, Secondary Actions: Carbon
\t\t269 button Submit
\t\t270 button Stop task
\t\t107 scroll area, Secondary Actions: scroll up, scroll down
\t\t\t140 table row
\t\t\t\t141 cell
\t\t\t\t\t142 heading 允许
\t\t\t174 table row
\t\t\t\t175 cell
\t\t\t\t\t176 heading Allow for this chat
\t\t\t177 table row
\t\t\t\t178 cell
\t\t\t\t\t179 button Verified Carbon routing., Value: Collapsed
\t\t\t\t\t181 text entry area Historical read-only preview
\t\t\t\t\t185 button Copy response
\t\t289 popover, Secondary Actions: cancel
\t\t\t290 button Everyday help, Helium
\t\t\t291 button (selected) Deeper analysis, Neon
\t\t\t292 button Code & complex work, Carbon
";
    let state_live = json!({
        "ok": true,
        "result": { "snapshot": { "treeText": tree_live, "disabledElementIndexes": [] } }
    });
    let f_live = parse_gemini_app_frame(&state_live, "mochan-skills", "github", "Carbon");
    assert_eq!(
        f_live.sidebar_match,
        SidebarThreadLookup::Found(ar_route::gemini_app_ax::SidebarThreadMatch {
            index: 46,
            is_selected: true,
            raw_label: "button (selected) mochan-skills, Pinned".to_string(),
        })
    );
    assert_eq!(f_live.mounted_folder_idx, Some(103));
    assert_eq!(f_live.model_button.as_ref().map(|(i, _)| *i), Some(105));
    assert!(f_live.model_matches);
    assert_eq!(f_live.composer_idx, Some(100));
    assert_eq!(f_live.submit_idx, Some(269));
    assert!(f_live.has_stop);
    assert_eq!(
        f_live.approval_banner, None,
        "historical transcript headings must not trigger approval_banner"
    );
    assert_eq!(f_live.turn_count, Some(8));
    assert_eq!(find_model_option_in_popover(&state_live, "Neon"), Some(291));
    assert_eq!(
        find_model_option_in_popover(&state_live, "Carbon"),
        Some(292)
    );
}

// ============================================================================
// Helper: fake `orca` script for Groups 6 & 12 end-to-end Gemini.app tests
// ============================================================================

#[cfg(unix)]
fn write_fake_gemini_app_orca(script_path: &Path, state_dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let body = format!(
        r#"#!/usr/bin/env python3
import json, os, re, sys, time
from pathlib import Path

STATE_DIR = Path({state_dir:?})
LOG_FILE = STATE_DIR / "fake_orca.log"
MODE_FILE = STATE_DIR / "fake_mode.json"
ARGS = sys.argv[1:]

def load_state():
    if MODE_FILE.exists():
        return json.loads(MODE_FILE.read_text())
    return {{
        "selected": False,
        "model": "Carbon",
        "popover_open": False,
        "folder": "ws",
        "turns": 1,
        "has_stop": False,
        "approval_banner": None,
        "window_missing": False,
        "clicks": 0,
        "drop_folder_after_set_value": False,
        "auto_write_report": True,
        "unconfirmed_send": False,
        "last_prompt": ""
    }}

def save_state(st):
    MODE_FILE.write_text(json.dumps(st))

def log(msg):
    with open(LOG_FILE, "a") as f:
        f.write(msg + "\n")

def arg_val(flag):
    if flag in ARGS:
        i = ARGS.index(flag)
        if i + 1 < len(ARGS):
            return ARGS[i + 1]
    return ""

st = load_state()
cmd = ARGS[1] if len(ARGS) > 1 and ARGS[0] == "computer" else ""
log(f"CMD={{cmd}} ARGS={{' '.join(ARGS)}}")

if cmd == "list-windows":
    if st.get("window_missing"):
        print(json.dumps({{"ok": True, "result": {{"windows": []}}}}))
    else:
        print(json.dumps({{"ok": True, "result": {{"windows": [{{"id": 9101, "title": "Gemini — mochan-skills"}}]}}}}))
    sys.exit(0)

def render_tree(st):
    sel = ", Selected" if st.get("selected") else ""
    lines = [
        "1 window Gemini — mochan-skills",
        "  10 list Sidebar",
        "    20 static text Notebooks",
        "    30 button mochan-skills",
        "    40 static text All",
        f"    46 button mochan-skills, Pinned{{sel}}",
        "  50 scroll area Messages",
    ]
    for idx in range(int(st.get("turns", 1))):
        lines.append(f"    {{51 + idx * 2}} group Model response")
        lines.append(f"    {{52 + idx * 2}} button Copy response")
    if st.get("approval_banner"):
        lines.append(f"  65 button {{st['approval_banner']}}")
    lines.append("  70 group Composer")
    if st.get("folder"):
        lines.append(f"    80 button {{st['folder']}}")
    lines.append(f"    85 button {{st.get('model', 'Carbon')}}")
    lines.append("    90 text area Ask Gemini (settable)")
    if st.get("has_stop"):
        lines.append("    96 button Stop")
    else:
        lines.append("    95 button Submit")
    if st.get("popover_open"):
        lines.append("  100 popover")
        lines.append("    101 button Carbon")
        lines.append("    102 button Neon")
    return "\n".join(lines) + "\n"

if cmd == "get-app-state":
    if st.get("window_missing"):
        print(json.dumps({{"ok": False, "error": {{"code": "WINDOW_NOT_FOUND", "message": "missing"}}}}))
        sys.exit(1)
    print(json.dumps({{"ok": True, "result": {{"snapshot": {{"treeText": render_tree(st), "disabledElementIndexes": []}}}}}}))
    sys.exit(0)

if cmd == "set-value":
    prompt = sys.stdin.read()
    st["last_prompt"] = prompt
    if st.get("drop_folder_after_set_value"):
        st["folder"] = ""
    save_state(st)
    print(json.dumps({{"ok": True, "result": {{}}}}))
    sys.exit(0)

if cmd == "click":
    el = arg_val("--element-index")
    if el == "46":
        st["selected"] = True
    elif el == "85":
        st["popover_open"] = True
    elif el == "101":
        st["model"] = "Carbon"
        st["popover_open"] = False
    elif el == "102":
        st["model"] = "Neon"
        st["popover_open"] = False
    elif el == "95":
        st["clicks"] = int(st.get("clicks", 0)) + 1
        if not st.get("unconfirmed_send"):
            st["has_stop"] = True
            if st.get("auto_write_report"):
                # Parse token & report paths from prompt and atomically write .tmp -> mv report.md!
                prompt = st.get("last_prompt", "")
                m_tok = re.search(r"<!-- (AR-TURN-[^\s]+) -->", prompt)
                m_tmp = re.search(r"`([^`]+/report\.md\.tmp)`", prompt)
                m_fin = re.search(r"`([^`]+/report\.md)`", prompt)
                if m_tok and m_tmp and m_fin:
                    tok = m_tok.group(1)
                    tmp_p = Path(m_tmp.group(1))
                    fin_p = Path(m_fin.group(1))
                    body = (
                        f"<!-- {{tok}} -->\n"
                        f"Reviewed on model {{st.get('model')}}.\n"
                        "<<<REVIEW_JSON_START>>>\n"
                        "```json\n"
                        '{{"decision":"PASS","findings":[]}}\n'
                        "```\n"
                        "<<<REVIEW_JSON_END>>>\n"
                        "<!-- REVIEW_EOF -->\n"
                    )
                    tmp_p.write_text(body)
                    os.replace(tmp_p, fin_p)
                    st["has_stop"] = False
                    st["turns"] = int(st.get("turns", 1)) + 1
    save_state(st)
    print(json.dumps({{"ok": True, "result": {{}}}}))
    sys.exit(0)

print(json.dumps({{"ok": False, "error": {{"code": "UNKNOWN", "message": f"unexpected {{ARGS}}"}}}}))
sys.exit(1)
"#,
        state_dir = state_dir.to_string_lossy()
    );
    fs::write(script_path, body).unwrap();
    let mut perms = fs::metadata(script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(script_path, perms).unwrap();
}

// ============================================================================
// Group 6: Approval banner priority (even with Stop), config switch web-wait & web-archive
// ============================================================================

#[cfg(unix)]
#[test]
fn group6_approval_banner_priority_cross_config_web_wait_and_archive_skip() {
    use ar_route::config::{ArchiveFallback, ChromeRuntimePaths, WebConfig};
    use ar_route::project_thread::read_project_thread;
    use ar_route::web_gemini::{
        WebReviewMode, WebReviewOverrides, WebReviewRequest, WebWaitRequest, archive_web_session,
        run_web_review_with_overrides, wait_web_review_detailed,
    };
    use ar_route::web_state::{read_session_state, state_file_path};
    use ar_route::web_state_handoff::{HandoffPhase, read_handoff_meta_strict};

    let tmp = make_temp_dir("g6");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&st_dir).unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 77 }\n").unwrap();

    let fake_orca = tmp.join("fake-orca");
    write_fake_gemini_app_orca(&fake_orca, &st_dir);

    // Configure fake Gemini.app to show approval banner COEXISTING with Stop button (no auto report yet)
    let mode_file = st_dir.join("fake_mode.json");
    fs::write(
        &mode_file,
        serde_json::to_string_pretty(&json!({
            "selected": true,
            "model": "Carbon",
            "popover_open": false,
            "folder": "ws",
            "turns": 1,
            "has_stop": true,
            "approval_banner": "Allow for this chat",
            "window_missing": false,
            "clicks": 0,
            "drop_folder_after_set_value": false,
            "auto_write_report": false,
            "unconfirmed_send": false,
            "last_prompt": ""
        }))
        .unwrap(),
    )
    .unwrap();

    // First send without banner, then banner appears during wait -> WEB_INTERACTIVE_APPROVAL_REQUIRED
    let cfg_ga = WebConfig {
        drive_root: tmp.join("drive"),
        state_dir: st_dir.clone(),
        skill_src_dir: None,
        orca_bin: fake_orca.clone(),
        driver: BrowserDriver::GeminiApp,
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Tasks".to_string(),
        gemini_thinking: None,
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 5,
        poll_interval_ms: 40,
        fallback_on_web_error: true,
        archive_fallback: ArchiveFallback::Notebook,
        stale_archive_days: 3,
    };

    let req = WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: "CHX-171-G6".to_string(),
        round: "R1".to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: true,
    };
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        ..Default::default()
    };

    // Start with NO banner before click, then let banner block after click
    let mut pre_mode: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&mode_file).unwrap()).unwrap();
    pre_mode["approval_banner"] = json!(null);
    pre_mode["has_stop"] = json!(false);
    fs::write(&mode_file, serde_json::to_string_pretty(&pre_mode).unwrap()).unwrap();

    // Spawn background injector that shows approval banner + Stop right after click
    let mf_clone = mode_file.clone();
    let banner_thread = std::thread::spawn(move || {
        for _ in 0..450 {
            if let Ok(raw) = fs::read_to_string(&mf_clone)
                && let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&raw)
                && v["clicks"].as_u64().unwrap_or(0) >= 1
            {
                v["approval_banner"] = json!("Allow for this chat");
                v["has_stop"] = json!(true);
                let _ = fs::write(&mf_clone, serde_json::to_string_pretty(&v).unwrap());
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    });

    let err_app = run_web_review_with_overrides(&cfg_ga, &req, &ov).unwrap_err();
    banner_thread.join().unwrap();
    assert_eq!(err_app.exit_code, 4);
    assert_eq!(
        err_app.error_code.as_deref(),
        Some("WEB_INTERACTIVE_APPROVAL_REQUIRED")
    );

    let spath = state_file_path(&st_dir, "mochan-skills", "CHX-171-G6");
    let st_paused = read_session_state(&spath).unwrap();
    assert!(
        st_paused.in_progress,
        "approval pause must keep in_progress"
    );
    let hm_paused = read_handoff_meta_strict(&spath).unwrap().unwrap();
    assert_eq!(hm_paused.phase, HandoffPhase::ApprovalRequired);
    assert!(
        read_project_thread(&st_dir, "mochan-skills")
            .unwrap()
            .unwrap()
            .pending_turn
            .is_some()
    );

    // Now user approves & Gemini writes report.md, while config.local.json default driver changed to SAFARI!
    let turn_dir = hm_paused.inbox_dir.join(&hm_paused.turn_dir_name);
    let report = format!(
        "<!-- {} -->\nApproved and finished.\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"PASS\",\"findings\":[]}}\n<<<REVIEW_JSON_END>>>\n<!-- REVIEW_EOF -->\n",
        hm_paused.turn_token
    );
    fs::write(turn_dir.join("report.md"), report).unwrap();

    let mut cfg_switched_safari = cfg_ga.clone();
    cfg_switched_safari.driver = BrowserDriver::Safari(SafariDriverConfig::default());
    let wait_out = wait_web_review_detailed(
        &cfg_switched_safari,
        &WebWaitRequest {
            project: "mochan-skills".to_string(),
            task: "CHX-171-G6".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: false,
        },
    )
    .expect("web-wait must still harvest via gemini-app even when default config driver switched to safari");
    assert_eq!(wait_out.mode, WebReviewMode::WebCompleted);
    assert_eq!(wait_out.review_decision.as_deref(), Some("PASS"));

    // web-archive must return skipped_pinned_or_tasks_thread
    let arch = archive_web_session(&cfg_switched_safari, "mochan-skills", "CHX-171-G6").unwrap();
    assert_eq!(arch.action, "skipped_pinned_or_tasks_thread");

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 12: End-to-end Gemini.app R1 (Carbon) + R2 (Neon) with fake `orca`
// ============================================================================

#[cfg(unix)]
#[test]
fn group12_e2e_gemini_app_r1_carbon_and_r2_neon_and_preclick_drop_abort() {
    use ar_route::config::{ArchiveFallback, ChromeRuntimePaths, WebConfig};
    use ar_route::web_gemini::{
        WebReviewMode, WebReviewOverrides, WebReviewRequest, run_web_review_with_overrides,
    };
    use ar_route::web_state::{read_persisted_last_model, read_session_state, state_file_path};
    use ar_route::web_state_handoff::{HandoffPhase, read_handoff_meta_strict};

    let tmp = make_temp_dir("g12");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    let drive = tmp.join("drive");
    fs::create_dir_all(&st_dir).unwrap();
    fs::create_dir_all(&drive).unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 100 }\n").unwrap();

    let fake_orca = tmp.join("fake-orca");
    write_fake_gemini_app_orca(&fake_orca, &st_dir);

    let cfg = WebConfig {
        drive_root: drive.clone(),
        state_dir: st_dir.clone(),
        skill_src_dir: None,
        orca_bin: fake_orca,
        driver: BrowserDriver::GeminiApp,
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Tasks".to_string(),
        gemini_thinking: None,
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 10,
        poll_interval_ms: 40,
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Notebook,
        stale_archive_days: 3,
    };

    // 12a) R1 (Carbon): selects sidebar 46, verifies folder chip `ws`, writes snapshot (ZERO Drive writes!), clicks Submit, harvests kqueue `.tmp -> mv`!
    let ov_r1 = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        r2_model_from_config: Some("Neon".to_string()),
        ..Default::default()
    };
    let out_r1 = run_web_review_with_overrides(
        &cfg,
        &WebReviewRequest {
            repo: repo.clone(),
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "CHX-171-E2E".to_string(),
            round: "R1".to_string(),
            tier_override: Some(ReviewTier::Standard),
            contract_file: None,
            force_web: true,
            allow_local_fallback: false,
        },
        &ov_r1,
    )
    .expect("Gemini.app R1 must succeed");
    assert_eq!(out_r1.mode, WebReviewMode::WebCompleted);
    assert_eq!(out_r1.review_decision.as_deref(), Some("PASS"));
    assert_eq!(
        out_r1.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills")
    );
    assert!(
        !drive.join("OrcaSync").exists(),
        "FileHook must write ZERO bytes to drive_root"
    );
    let spath = state_file_path(&st_dir, "mochan-skills", "CHX-171-E2E");
    assert_eq!(read_persisted_last_model(&spath).as_deref(), Some("Carbon"));
    let hm_r1 = read_handoff_meta_strict(&spath).unwrap().unwrap();
    assert_eq!(hm_r1.phase, HandoffPhase::Completed);

    // 12b) R2 (Neon): switches model via popover (85 -> 102), submits, harvests!
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 101 }\n").unwrap();
    let out_r2 = run_web_review_with_overrides(
        &cfg,
        &WebReviewRequest {
            repo: repo.clone(),
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "CHX-171-E2E".to_string(),
            round: "R2".to_string(),
            tier_override: Some(ReviewTier::Standard),
            contract_file: None,
            force_web: true,
            allow_local_fallback: false,
        },
        &ov_r1,
    )
    .expect("Gemini.app R2 (Neon) must succeed");
    assert_eq!(out_r2.mode, WebReviewMode::WebCompleted);
    assert_eq!(read_persisted_last_model(&spath).as_deref(), Some("Neon"));
    let report_r2 = fs::read_to_string(out_r2.raw_report_path.unwrap()).unwrap();
    assert!(report_r2.contains("Reviewed on model Neon."));

    // 12c) Pre-click folder chip disappears after set-value -> aborts with GEMINI_APP_FOLDER_NOT_MOUNTED and ZERO Submit click!
    let mode_file = st_dir.join("fake_mode.json");
    let mut mode_v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&mode_file).unwrap()).unwrap();
    let clicks_before = mode_v["clicks"].as_u64().unwrap();
    mode_v["drop_folder_after_set_value"] = json!(true);
    fs::write(&mode_file, serde_json::to_string_pretty(&mode_v).unwrap()).unwrap();

    let err_drop = run_web_review_with_overrides(
        &cfg,
        &WebReviewRequest {
            repo: repo.clone(),
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "CHX-171-DROP".to_string(),
            round: "R1".to_string(),
            tier_override: Some(ReviewTier::Standard),
            contract_file: None,
            force_web: true,
            allow_local_fallback: false,
        },
        &ov_r1,
    )
    .unwrap_err();
    assert_eq!(err_drop.exit_code, 4);
    assert_eq!(
        err_drop.error_code.as_deref(),
        Some("GEMINI_APP_FOLDER_NOT_MOUNTED")
    );
    let mode_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&mode_file).unwrap()).unwrap();
    assert_eq!(
        mode_after["clicks"].as_u64().unwrap(),
        clicks_before,
        "must make ZERO Submit click when folder chip drops before click"
    );

    // 12d) Unconfirmed send re-entry does NOT click twice (total clicks stays +1!)
    let mut mode_uc = mode_after;
    mode_uc["drop_folder_after_set_value"] = json!(false);
    mode_uc["folder"] = json!("ws");
    mode_uc["unconfirmed_send"] = json!(true);
    mode_uc["has_stop"] = json!(false);
    let clicks_pre_uc = mode_uc["clicks"].as_u64().unwrap();
    fs::write(&mode_file, serde_json::to_string_pretty(&mode_uc).unwrap()).unwrap();

    let req_uc = WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: "CHX-171-UC".to_string(),
        round: "R1".to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    };
    let err_uc1 = run_web_review_with_overrides(&cfg, &req_uc, &ov_r1).unwrap_err();
    assert_eq!(err_uc1.exit_code, 4);
    assert_eq!(
        err_uc1.error_code.as_deref(),
        Some("GEMINI_APP_SEND_UNCONFIRMED")
    );
    let err_uc2 = run_web_review_with_overrides(&cfg, &req_uc, &ov_r1).unwrap_err();
    assert_eq!(err_uc2.exit_code, 4);
    assert_eq!(
        err_uc2.error_code.as_deref(),
        Some("GEMINI_APP_SEND_UNCONFIRMED")
    );
    let mode_uc_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&mode_file).unwrap()).unwrap();
    assert_eq!(
        mode_uc_after["clicks"].as_u64().unwrap(),
        clicks_pre_uc + 1,
        "re-entry after SendUnconfirmed must keep total Submit clicks == 1"
    );
    let st_uc =
        read_session_state(&state_file_path(&st_dir, "mochan-skills", "CHX-171-UC")).unwrap();
    assert!(st_uc.in_progress);

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// R1 Fix Regression Suite (§3 of CHX-171-r1-fix-plan-final.md)
// ============================================================================

#[cfg(unix)]
fn make_r1_fix_cfg(
    tmp: &Path,
    st_dir: &Path,
    orca_bin: &Path,
    timeout_secs: u64,
) -> ar_route::config::WebConfig {
    ar_route::config::WebConfig {
        drive_root: tmp.join("drive"),
        state_dir: st_dir.to_path_buf(),
        skill_src_dir: None,
        orca_bin: orca_bin.to_path_buf(),
        driver: BrowserDriver::GeminiApp,
        chrome_profile: None,
        chrome_runtime: ar_route::config::ChromeRuntimePaths::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Tasks".to_string(),
        gemini_thinking: None,
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: timeout_secs,
        poll_interval_ms: 35,
        fallback_on_web_error: true,
        archive_fallback: ar_route::config::ArchiveFallback::Notebook,
        stale_archive_days: 3,
    }
}

#[cfg(unix)]
fn write_r1_fix_fake_orca(script_path: &Path, state_dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let body = format!(
        r#"#!/usr/bin/env python3
import json, os, re, sys
from pathlib import Path

STATE_DIR = Path({state_dir:?})
LOG_FILE = STATE_DIR / "fake_orca.log"
MODE_FILE = STATE_DIR / "fake_mode.json"
ARGS = sys.argv[1:]

def load_state():
    return json.loads(MODE_FILE.read_text())

def save_state(st):
    MODE_FILE.write_text(json.dumps(st))

def log(msg):
    with open(LOG_FILE, "a") as f:
        f.write(msg + "\n")

def arg_val(flag):
    if flag in ARGS:
        i = ARGS.index(flag)
        if i + 1 < len(ARGS):
            return ARGS[i + 1]
    return ""

st = load_state()
cmd = ARGS[1] if len(ARGS) > 1 and ARGS[0] == "computer" else ""
log(f"CMD={{cmd}} ARGS={{' '.join(ARGS)}}")

if cmd == "list-windows":
    wins = st.get("windows", [{{"id": 9101, "title": "Gemini — mochan-skills"}}])
    print(json.dumps({{"ok": True, "result": {{"windows": wins}}}}))
    sys.exit(0)

if cmd == "get-app-state":
    # Optional hook: simulate Waiter A completing/advancing disk state DURING Waiter B's probe!
    hook = st.get("on_probe_hook")
    if hook:
        st["on_probe_hook"] = None
        action = hook.get("action")
        spath = Path(hook["spath"])
        if action == "complete_on_disk":
            rpath = Path(hook["report_path"])
            rpath.write_text(hook["report_body"])
            cur = json.loads(spath.read_text())
            cur["in_progress"] = False
            cur["last_round_succeeded"] = True
            cur["archive_action"] = None
            cur["handoff_v1"]["phase"] = "completed"
            spath.write_text(json.dumps(cur))
            td = Path(hook["turn_dir"])
            if td.exists():
                import shutil
                shutil.rmtree(td)
        elif action == "advance_to_submitted":
            cur = json.loads(spath.read_text())
            cur["in_progress"] = True
            cur["archive_action"] = None
            cur["handoff_v1"]["phase"] = "submitted_waiting"
            spath.write_text(json.dumps(cur))
            if hook.get("write_report_to"):
                rp = Path(hook["write_report_to"])
                rp.write_text(hook["report_body"])
        save_state(st)

    if st.get("probe_window_not_found"):
        print(json.dumps({{"ok": False, "error": {{"code": "WINDOW_NOT_FOUND", "message": "window_not_found"}}}}))
        sys.exit(1)

    seq = st.get("turns_seq")
    if isinstance(seq, list) and len(seq) > 0:
        turns = seq.pop(0)
        st["turns"] = turns
        save_state(st)
    else:
        turns = int(st.get("turns", 1))

    sel_target = ", Selected" if st.get("on_target_thread", True) else ""
    sel_other = ", Selected" if not st.get("on_target_thread", True) else ""
    lines = [
        "1 window Gemini — mochan-skills",
        "  10 list Sidebar",
        "    20 static text Notebooks",
        "    40 static text All",
        f"    46 button mochan-skills, Pinned{{sel_target}}",
        f"    47 button other-project{{sel_other}}",
        "  50 group Messages",
    ]
    for idx in range(turns):
        lines.append(f"    {{51 + idx * 2}} group Model response")
        lines.append(f"    {{52 + idx * 2}} button Copy response")
    if st.get("approval_banner"):
        lines.append(f"  65 button {{st['approval_banner']}}")
    lines.append("  70 group Composer")
    if st.get("folder"):
        lines.append(f"    80 button {{st['folder']}}")
    lines.append(f"    85 button {{st.get('model', 'Carbon')}}")
    lines.append("    90 text area Ask Gemini (settable)")
    if st.get("has_stop"):
        lines.append("    96 button Stop task")
    else:
        lines.append("    95 button Submit")
    print(json.dumps({{"ok": True, "result": {{"snapshot": {{"treeText": "\n".join(lines) + "\n", "disabledElementIndexes": []}}}}}}))
    sys.exit(0)

if cmd == "set-value":
    st["last_prompt"] = sys.stdin.read()
    save_state(st)
    print(json.dumps({{"ok": True, "result": {{}}}}))
    sys.exit(0)

if cmd == "click":
    el = arg_val("--element-index")
    if el == "46":
        st["on_target_thread"] = True
    elif el == "95":
        st["clicks"] = int(st.get("clicks", 0)) + 1
        if st.get("post_click_approval"):
            st["approval_banner"] = st["post_click_approval"]
        elif st.get("post_click_has_stop"):
            st["has_stop"] = True
    save_state(st)
    print(json.dumps({{"ok": True, "result": {{}}}}))
    sys.exit(0)

print(json.dumps({{"ok": False, "error": {{"code": "UNKNOWN", "message": f"unexpected {{ARGS}}"}}}}))
sys.exit(1)
"#,
        state_dir = state_dir.to_string_lossy()
    );
    fs::write(script_path, body).unwrap();
    let mut perms = fs::metadata(script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(script_path, perms).unwrap();
}

// ============================================================================
// R1-Fix Test 1: SendUnconfirmed concurrent completion anti-overwrite (F1)
// ============================================================================

#[cfg(unix)]
#[test]
fn r1fix_1_send_unconfirmed_concurrent_completion_reuses_success_never_overwrites() {
    use ar_route::gemini_app_driver::wait_gemini_app_review_session;
    use ar_route::web_gemini::WebReviewMode;
    use ar_route::web_state::{
        SessionState, now_epoch_secs, read_session_state, state_file_path,
        write_session_state_with_handoff,
    };
    use ar_route::web_state_handoff::{
        HandoffMetaAction, HandoffPhase, HandoffStateMeta, read_handoff_meta_strict,
    };

    for (case, probe_wnf) in [("turns-advanced-9", false), ("window-not-found", true)] {
        let tmp = make_temp_dir(&format!("r1f1-{case}"));
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let turn_name = "mochan-skills-F1-R1-race";
        let turn_dir = inbox.join(turn_name);
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&turn_dir).unwrap();

        let fake_orca = tmp.join("fake-orca");
        write_r1_fix_fake_orca(&fake_orca, &st_dir);
        let cfg = make_r1_fix_cfg(&tmp, &st_dir, &fake_orca, 5);

        let spath = state_file_path(&st_dir, "mochan-skills", "F1");
        let report_path = st_dir.join("mochan-skills-F1-R1-gemini.md");
        let tok = "AR-TURN-F1-RACE";
        let meta = HandoffStateMeta {
            turn_token: tok.to_string(),
            phase: HandoffPhase::SendUnconfirmed,
            mount_root: ws.clone(),
            inbox_dir: inbox.clone(),
            turn_dir_name: turn_name.to_string(),
            baseline_turns: Some(1),
            driver: "gemini-app".to_string(),
            window_id: Some("9101".to_string()),
            snapshot_truncated: false,
        };
        let mut st = SessionState {
            project: "mochan-skills".to_string(),
            task: "F1".to_string(),
            session_url: "gemini-app://thread/mochan-skills".to_string(),
            thread_tag: "[Review:mochan-skills:F1]".to_string(),
            browser_page_id: Some("gemini-app:9101".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: now_epoch_secs(),
            archived: false,
            archive_action: Some("send_unconfirmed".to_string()),
            in_progress: true,
            last_round_succeeded: false,
            baseline_count: 1,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Tasks".to_string()),
            safari_app_url: None,
            safari_account: None,
        };
        write_session_state_with_handoff(&spath, &st, Some("Carbon"), HandoffMetaAction::Set(meta))
            .unwrap();

        let valid_report = format!(
            "<!-- {tok} -->\nDone by Waiter A.\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"PASS\",\"findings\":[]}}\n<<<REVIEW_JSON_END>>>\n<!-- REVIEW_EOF -->\n"
        );
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "windows": [{"id": 9101, "title": "Gemini — mochan-skills"}],
                "on_target_thread": true,
                "turns": 9,
                "has_stop": false,
                "folder": "ws",
                "model": "Carbon",
                "probe_window_not_found": probe_wnf,
                "on_probe_hook": {
                    "action": "complete_on_disk",
                    "spath": spath,
                    "report_path": report_path,
                    "report_body": valid_report,
                    "turn_dir": turn_dir
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let out = wait_gemini_app_review_session(&cfg, &spath, &mut st, "R1", ReviewTier::Standard)
            .unwrap_or_else(|e| {
                panic!("{case}: Waiter B must reuse Waiter A's completed result, got {e:?}")
            });
        assert_eq!(out.mode, WebReviewMode::WebCompleted);
        assert_eq!(out.review_decision.as_deref(), Some("PASS"));

        let disk_st = read_session_state(&spath).unwrap();
        assert!(!disk_st.in_progress, "{case}: must stay completed");
        assert!(disk_st.last_round_succeeded, "{case}: must stay succeeded");
        let disk_hm = read_handoff_meta_strict(&spath).unwrap().unwrap();
        assert_eq!(disk_hm.phase, HandoffPhase::Completed);

        let _ = fs::remove_dir_all(&tmp);
    }
}

// ============================================================================
// R1-Fix Test 2: SendUnconfirmed concurrent promotion & on_target_thread guard
// ============================================================================

#[cfg(unix)]
#[test]
fn r1fix_2_concurrent_promotion_continues_wait_and_off_thread_ui_signals_ignored() {
    use ar_route::file_hook::{
        FileHookWaitContext, FileHookWaitUiProbe, wait_for_file_hook_report,
    };
    use ar_route::gemini_app_driver::wait_gemini_app_review_session;
    use ar_route::web_gemini::WebReviewMode;
    use ar_route::web_state::{
        SessionState, now_epoch_secs, state_file_path, write_session_state_with_handoff,
    };
    use ar_route::web_state_handoff::{HandoffMetaAction, HandoffPhase, HandoffStateMeta};

    // 2a) Waiter A promotes SendUnconfirmed -> SubmittedWaiting during Waiter B's probe (idle/WNF),
    // then report lands -> Waiter B must follow AlreadyAdvanced into wait loop and harvest PASS!
    for (case, probe_wnf) in [("idle-after-promote", false), ("wnf-after-promote", true)] {
        let tmp = make_temp_dir(&format!("r1f2a-{case}"));
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let turn_name = "mochan-skills-F2A-R1-prom";
        let turn_dir = inbox.join(turn_name);
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&turn_dir).unwrap();

        let fake_orca = tmp.join("fake-orca");
        write_r1_fix_fake_orca(&fake_orca, &st_dir);
        let cfg = make_r1_fix_cfg(&tmp, &st_dir, &fake_orca, 5);
        let spath = state_file_path(&st_dir, "mochan-skills", "F2A");
        let tok = "AR-TURN-F2A-PROM";
        let meta = HandoffStateMeta {
            turn_token: tok.to_string(),
            phase: HandoffPhase::SendUnconfirmed,
            mount_root: ws.clone(),
            inbox_dir: inbox.clone(),
            turn_dir_name: turn_name.to_string(),
            baseline_turns: Some(2),
            driver: "gemini-app".to_string(),
            window_id: Some("9101".to_string()),
            snapshot_truncated: false,
        };
        let mut st = SessionState {
            project: "mochan-skills".to_string(),
            task: "F2A".to_string(),
            session_url: "gemini-app://thread/mochan-skills".to_string(),
            thread_tag: "[Review:mochan-skills:F2A]".to_string(),
            browser_page_id: Some("gemini-app:9101".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: now_epoch_secs(),
            archived: false,
            archive_action: Some("send_unconfirmed".to_string()),
            in_progress: true,
            last_round_succeeded: false,
            baseline_count: 2,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Tasks".to_string()),
            safari_app_url: None,
            safari_account: None,
        };
        write_session_state_with_handoff(&spath, &st, Some("Carbon"), HandoffMetaAction::Set(meta))
            .unwrap();

        let valid_report = format!(
            "<!-- {tok} -->\nHarvested after promotion.\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"PASS\",\"findings\":[]}}\n<<<REVIEW_JSON_END>>>\n<!-- REVIEW_EOF -->\n"
        );
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "windows": [{"id": 9101, "title": "Gemini — mochan-skills"}],
                "on_target_thread": true,
                "turns": 2,
                "has_stop": false,
                "folder": "ws",
                "model": "Carbon",
                "probe_window_not_found": probe_wnf,
                "on_probe_hook": {
                    "action": "advance_to_submitted",
                    "spath": spath,
                    "write_report_to": turn_dir.join("report.md"),
                    "report_body": valid_report
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let out = wait_gemini_app_review_session(&cfg, &spath, &mut st, "R1", ReviewTier::Standard)
            .unwrap_or_else(|e| {
                panic!("{case}: must follow AlreadyAdvanced and harvest, got {e:?}")
            });
        assert_eq!(out.mode, WebReviewMode::WebCompleted);
        assert_eq!(out.review_decision.as_deref(), Some("PASS"));

        let _ = fs::remove_dir_all(&tmp);
    }

    // 2b) on_target_thread == false showing Allow for this chat + Stop task in another thread:
    // must NOT false-trigger WEB_INTERACTIVE_APPROVAL_REQUIRED, and exclusive report.md still harvests!
    let tmp = make_temp_dir("r1f2b-offthread");
    let ws = tmp.join("ws");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    let turn_name = "mochan-skills-F2B-R1-off";
    let turn_dir = inbox.join(turn_name);
    fs::create_dir_all(&st_dir).unwrap();
    fs::create_dir_all(&turn_dir).unwrap();

    let cfg = make_r1_fix_cfg(&tmp, &st_dir, Path::new("orca"), 5);
    let spath = state_file_path(&st_dir, "mochan-skills", "F2B");
    let tok = "AR-TURN-F2B-OFF";
    let meta = HandoffStateMeta {
        turn_token: tok.to_string(),
        phase: HandoffPhase::SubmittedWaiting,
        mount_root: ws.clone(),
        inbox_dir: inbox.clone(),
        turn_dir_name: turn_name.to_string(),
        baseline_turns: Some(1),
        driver: "gemini-app".to_string(),
        window_id: Some("9101".to_string()),
        snapshot_truncated: false,
    };
    let st = SessionState {
        project: "mochan-skills".to_string(),
        task: "F2B".to_string(),
        session_url: "gemini-app://thread/mochan-skills".to_string(),
        thread_tag: "[Review:mochan-skills:F2B]".to_string(),
        browser_page_id: Some("gemini-app:9101".to_string()),
        last_round: "R1".to_string(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: None,
        in_progress: true,
        last_round_succeeded: false,
        baseline_count: 1,
        baseline_last_text: String::new(),
        tier: Some("standard".to_string()),
        bundle_path: None,
        last_mode: Some("Tasks".to_string()),
        safari_app_url: None,
        safari_account: None,
    };
    write_session_state_with_handoff(
        &spath,
        &st,
        Some("Carbon"),
        HandoffMetaAction::Set(meta.clone()),
    )
    .unwrap();

    let td_clone = turn_dir.clone();
    let probes = std::cell::Cell::new(0usize);
    let ctx = FileHookWaitContext {
        project: "mochan-skills",
        task: "F2B",
        round: "R1",
        tier: ReviewTier::Standard,
        thread_tag: "[Review:mochan-skills:F2B]",
        bundle_path: None,
        last_model: Some("Carbon"),
    };
    let out = wait_for_file_hook_report(&cfg, &spath, &ctx, &meta, None, || {
        let n = probes.get() + 1;
        probes.set(n);
        if n == 2 {
            fs::write(
                td_clone.join("report.md"),
                format!(
                    "<!-- {tok} -->\nOff-thread report landed.\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"PASS\",\"findings\":[]}}\n<<<REVIEW_JSON_END>>>\n<!-- REVIEW_EOF -->\n"
                ),
            )
            .unwrap();
        }
        FileHookWaitUiProbe::Active {
            has_stop: true,
            approval_banner: Some("Allow for this chat".to_string()),
            on_target_thread: false,
            cur_turns: Some(9),
        }
    })
    .expect("off-thread approval banner must be ignored and exclusive turn_dir report must harvest");
    assert_eq!(out.mode, WebReviewMode::WebCompleted);

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// R1-Fix Test 3: Post-precheck recovery failure must NOT undo concurrent success
// ============================================================================

#[cfg(unix)]
#[test]
fn r1fix_3_recovery_failure_and_pre_submit_failure_never_undo_concurrent_success() {
    use ar_route::bundle::{BundleRequest, assemble_verified_bundle_markdown};
    use ar_route::gemini_app_driver::{
        GeminiAppDriveCall, drive_gemini_app_review_with_overrides,
        maybe_mark_gemini_app_pre_submit_r1_failed_locked,
    };
    use ar_route::project_lease::reserve_gemini_app_project_lease;
    use ar_route::project_thread::{PendingProjectTurn, read_project_thread};
    use ar_route::web_gemini::{WebReviewOverrides, WebReviewRequest};
    use ar_route::web_state::{
        SessionState, now_epoch_secs, read_session_state, state_file_path,
        write_session_state_with_handoff,
    };
    use ar_route::web_state_handoff::{
        HandoffMetaAction, HandoffPhase, HandoffStateMeta, read_handoff_meta_strict,
    };

    let tmp = make_temp_dir("r1f3");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&st_dir).unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 33 }\n").unwrap();
    let repo_canon = fs::canonicalize(&repo).unwrap();

    let fake_orca = tmp.join("fake-orca");
    write_r1_fix_fake_orca(&fake_orca, &st_dir);
    let cfg = make_r1_fix_cfg(&tmp, &st_dir, &fake_orca, 0);

    // Seed Process A's in-flight SubmittedWaiting R1 turn, window missing -> Process B enters
    // drive_gemini_app_review_with_overrides and MUST return InflightRecovery(Err(GEMINI_APP_WINDOW_NOT_FOUND))!
    let turn_name = "mochan-skills-F3-R1-a";
    let turn_dir = inbox.join(turn_name);
    fs::create_dir_all(&turn_dir).unwrap();
    let spath = state_file_path(&st_dir, "mochan-skills", "F3");
    let tok_r1 = "AR-TURN-F3-R1";
    let meta_r1 = HandoffStateMeta {
        turn_token: tok_r1.to_string(),
        phase: HandoffPhase::SubmittedWaiting,
        mount_root: ws.clone(),
        inbox_dir: inbox.clone(),
        turn_dir_name: turn_name.to_string(),
        baseline_turns: Some(1),
        driver: "gemini-app".to_string(),
        window_id: Some("9101".to_string()),
        snapshot_truncated: false,
    };
    let st_r1 = SessionState {
        project: "mochan-skills".to_string(),
        task: "F3".to_string(),
        session_url: "gemini-app://thread/mochan-skills".to_string(),
        thread_tag: "[Review:mochan-skills:F3]".to_string(),
        browser_page_id: Some("gemini-app:9101".to_string()),
        last_round: "R1".to_string(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: None,
        in_progress: true,
        last_round_succeeded: false,
        baseline_count: 1,
        baseline_last_text: String::new(),
        tier: Some("standard".to_string()),
        bundle_path: None,
        last_mode: Some("Tasks".to_string()),
        safari_app_url: None,
        safari_account: None,
    };
    write_session_state_with_handoff(
        &spath,
        &st_r1,
        Some("Carbon"),
        HandoffMetaAction::Set(meta_r1.clone()),
    )
    .unwrap();
    fs::write(
        st_dir.join("fake_mode.json"),
        serde_json::to_string_pretty(&json!({
            "windows": [],
            "probe_window_not_found": true
        }))
        .unwrap(),
    )
    .unwrap();

    let (raw_diff, summary) = load_diff_with_raw(&repo_canon, &DiffSource::WorkingTree).unwrap();
    let scan = scan_static_flags(&summary);
    let snap = assemble_verified_bundle_markdown(
        &BundleRequest {
            repo: repo_canon.clone(),
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "F3".to_string(),
            round: "R1".to_string(),
            tier_override: Some(ReviewTier::Standard),
            contract_file: None,
            max_bundle_bytes: DEFAULT_FILE_HOOK_SNAPSHOT_BYTES,
        },
        &repo_canon,
        &raw_diff,
        &summary,
        &scan,
    )
    .unwrap();
    let req = WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: "F3".to_string(),
        round: "R1".to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: true,
    };
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        ..Default::default()
    };

    let call =
        drive_gemini_app_review_with_overrides(&cfg, &req, &ov, &repo_canon, &snap, &ws, &inbox);
    match call {
        GeminiAppDriveCall::InflightRecovery(Err(err)) => {
            assert_eq!(err.code, "GEMINI_APP_WINDOW_NOT_FOUND");
        }
        other => {
            panic!("expected InflightRecovery(Err(GEMINI_APP_WINDOW_NOT_FOUND)), got {other:?}")
        }
    }

    // Now simulate Process A completing R1 AND reserving R2 lease before a stale NewSubmission
    // caller invokes maybe_mark_gemini_app_pre_submit_r1_failed_locked(pre_observed_token = None):
    let st_done = SessionState {
        in_progress: false,
        last_round_succeeded: true,
        ..st_r1.clone()
    };
    let meta_done = HandoffStateMeta {
        phase: HandoffPhase::Completed,
        ..meta_r1
    };
    write_session_state_with_handoff(
        &spath,
        &st_done,
        Some("Carbon"),
        HandoffMetaAction::Set(meta_done),
    )
    .unwrap();
    reserve_gemini_app_project_lease(
        &st_dir,
        "mochan-skills",
        PendingProjectTurn {
            task: "F3".to_string(),
            round: "R2".to_string(),
            thread_tag: "[Review:mochan-skills:F3]".to_string(),
            turn_marker: "[Turn:F3:R2]".to_string(),
            baseline_count: 2,
            submitted_at_epoch_secs: now_epoch_secs(),
        },
        "AR-TURN-F3-R2",
        "gemini-app:9101",
    )
    .unwrap();

    maybe_mark_gemini_app_pre_submit_r1_failed_locked(&st_dir, &spath, None);

    let after = read_session_state(&spath).unwrap();
    assert!(
        after.last_round_succeeded,
        "concurrently completed R1 must NOT be reverted to last_round_succeeded=false"
    );
    assert_eq!(
        read_handoff_meta_strict(&spath).unwrap().unwrap().phase,
        HandoffPhase::Completed
    );
    assert_eq!(
        read_project_thread(&st_dir, "mochan-skills")
            .unwrap()
            .unwrap()
            .pending_turn
            .unwrap()
            .round,
        "R2"
    );

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// R1-Fix Test 4: Targeted ApprovalRequired write fault injection & non-downgrade
// ============================================================================

#[cfg(unix)]
#[test]
fn r1fix_4_targeted_approval_write_fault_non_downgradable_and_retry_recovers() {
    use ar_route::project_lease::reserve_gemini_app_project_lease;
    use ar_route::project_thread::{PendingProjectTurn, read_project_thread};
    use ar_route::web_gemini::{
        WebReviewOverrides, WebReviewRequest, WebWaitRequest, run_web_review_with_overrides,
        wait_web_review_detailed,
    };
    use ar_route::web_state::{
        SessionState, now_epoch_secs, read_session_state, state_file_path,
        write_session_state_with_handoff,
    };
    use ar_route::web_state_handoff::{
        HandoffMetaAction, HandoffPhase, HandoffStateMeta, fail_next_approval_state_write_for_test,
        read_handoff_meta_strict,
    };

    // 4a) First-click post-click confirmation hits ApprovalRequired with injected write fault
    {
        let tmp = make_temp_dir("r1f4-click");
        let ws = tmp.join("ws");
        let repo = ws.join("mochan-skills");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        fs::create_dir_all(&st_dir).unwrap();
        init_git_repo(&repo);
        fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 44 }\n").unwrap();

        let fake_orca = tmp.join("fake-orca");
        write_r1_fix_fake_orca(&fake_orca, &st_dir);
        let cfg = make_r1_fix_cfg(&tmp, &st_dir, &fake_orca, 5);
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "windows": [{"id": 9101, "title": "Gemini — mochan-skills"}],
                "on_target_thread": true,
                "turns": 1,
                "has_stop": false,
                "folder": "ws",
                "model": "Carbon",
                "clicks": 0,
                "post_click_approval": "Allow for this chat"
            }))
            .unwrap(),
        )
        .unwrap();

        let spath = state_file_path(&st_dir, "mochan-skills", "F4-CLICK");
        fail_next_approval_state_write_for_test(&spath);

        let req = WebReviewRequest {
            repo: repo.clone(),
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "F4-CLICK".to_string(),
            round: "R1".to_string(),
            tier_override: Some(ReviewTier::Standard),
            contract_file: None,
            force_web: true,
            allow_local_fallback: true,
        };
        let ov = WebReviewOverrides {
            delivery_override: Some(ReviewDelivery::FileHook),
            mount_root_override: Some(ws.clone()),
            handoff_inbox_dir_override: Some(inbox.clone()),
            ..Default::default()
        };
        let err = run_web_review_with_overrides(&cfg, &req, &ov).unwrap_err();
        assert_eq!(err.exit_code, 4, "must NEVER downgrade to FallbackLocal");
        assert_eq!(
            err.error_code.as_deref(),
            Some("GEMINI_APP_STATE_WRITE_ERROR")
        );
        // Disk preserved PreClick + lease untouched!
        assert_eq!(
            read_handoff_meta_strict(&spath).unwrap().unwrap().phase,
            HandoffPhase::PreClick
        );
        assert!(
            read_project_thread(&st_dir, "mochan-skills")
                .unwrap()
                .unwrap()
                .pending_turn
                .is_some()
        );

        // Retry (single-shot fault cleared): zero duplicate click, transitions cleanly to ApprovalRequired!
        let err2 = run_web_review_with_overrides(&cfg, &req, &ov).unwrap_err();
        assert_eq!(err2.exit_code, 4);
        assert_eq!(
            err2.error_code.as_deref(),
            Some("WEB_INTERACTIVE_APPROVAL_REQUIRED")
        );
        let st2 = read_session_state(&spath).unwrap();
        assert!(st2.in_progress);
        assert_eq!(st2.archive_action, None);
        assert_eq!(
            read_handoff_meta_strict(&spath).unwrap().unwrap().phase,
            HandoffPhase::ApprovalRequired
        );
        let mode_after: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(st_dir.join("fake_mode.json")).unwrap())
                .unwrap();
        assert_eq!(mode_after["clicks"].as_u64(), Some(1));
        let _ = fs::remove_dir_all(&tmp);
    }

    // 4b) Both PreClick and SendUnconfirmed recovery hitting ApprovalRequired with injected fault
    for (tag, phase) in [
        ("preclick", HandoffPhase::PreClick),
        ("sendunconf", HandoffPhase::SendUnconfirmed),
    ] {
        let tmp = make_temp_dir(&format!("r1f4-{tag}"));
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let turn_name = format!("mochan-skills-F4-{tag}-R1");
        let turn_dir = inbox.join(&turn_name);
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&turn_dir).unwrap();

        let fake_orca = tmp.join("fake-orca");
        write_r1_fix_fake_orca(&fake_orca, &st_dir);
        let cfg = make_r1_fix_cfg(&tmp, &st_dir, &fake_orca, 5);
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "windows": [{"id": 9101, "title": "Gemini — mochan-skills"}],
                "on_target_thread": true,
                "turns": 1,
                "has_stop": true,
                "approval_banner": "Allow for this chat",
                "folder": "ws",
                "model": "Carbon"
            }))
            .unwrap(),
        )
        .unwrap();

        let task_id = format!("F4-{tag}");
        let spath = state_file_path(&st_dir, "mochan-skills", &task_id);
        let tok = format!("AR-TURN-{tag}");
        let meta = HandoffStateMeta {
            turn_token: tok.clone(),
            phase,
            mount_root: ws.clone(),
            inbox_dir: inbox.clone(),
            turn_dir_name: turn_name.clone(),
            baseline_turns: Some(1),
            driver: "gemini-app".to_string(),
            window_id: Some("9101".to_string()),
            snapshot_truncated: false,
        };
        let st = SessionState {
            project: "mochan-skills".to_string(),
            task: task_id.clone(),
            session_url: "gemini-app://thread/mochan-skills".to_string(),
            thread_tag: format!("[Review:mochan-skills:{task_id}]"),
            browser_page_id: Some("gemini-app:9101".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: now_epoch_secs(),
            archived: false,
            archive_action: Some("send_unconfirmed".to_string()),
            in_progress: true,
            last_round_succeeded: false,
            baseline_count: 1,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Tasks".to_string()),
            safari_app_url: None,
            safari_account: None,
        };
        write_session_state_with_handoff(&spath, &st, Some("Carbon"), HandoffMetaAction::Set(meta))
            .unwrap();
        reserve_gemini_app_project_lease(
            &st_dir,
            "mochan-skills",
            PendingProjectTurn {
                task: task_id.clone(),
                round: "R1".to_string(),
                thread_tag: format!("[Review:mochan-skills:{task_id}]"),
                turn_marker: format!("[Turn:{task_id}:R1]"),
                baseline_count: 1,
                submitted_at_epoch_secs: now_epoch_secs(),
            },
            &tok,
            "gemini-app:9101",
        )
        .unwrap();

        fail_next_approval_state_write_for_test(&spath);
        let wreq = WebWaitRequest {
            project: "mochan-skills".to_string(),
            task: task_id.clone(),
            round: Some("R1".to_string()),
            allow_local_fallback: true,
        };
        let err = wait_web_review_detailed(&cfg, &wreq).unwrap_err();
        assert_eq!(err.exit_code, 4, "{tag}: must exit 4, never FallbackLocal");
        assert_eq!(
            err.error_code.as_deref(),
            Some("GEMINI_APP_STATE_WRITE_ERROR")
        );
        assert_eq!(
            read_handoff_meta_strict(&spath).unwrap().unwrap().phase,
            phase
        );

        let err2 = wait_web_review_detailed(&cfg, &wreq).unwrap_err();
        assert_eq!(err2.exit_code, 4);
        assert_eq!(
            err2.error_code.as_deref(),
            Some("WEB_INTERACTIVE_APPROVAL_REQUIRED")
        );
        assert_eq!(read_session_state(&spath).unwrap().archive_action, None);
        assert_eq!(
            read_handoff_meta_strict(&spath).unwrap().unwrap().phase,
            HandoffPhase::ApprovalRequired
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}

// ============================================================================
// R1-Fix Test 5: Cross-round race (R1 finished, R2 in-flight -> late R1 rejected)
// ============================================================================

#[cfg(unix)]
#[test]
fn r1fix_5_cross_round_race_late_r1_never_pollutes_inflight_r2() {
    use ar_route::project_lease::reserve_gemini_app_project_lease;
    use ar_route::project_thread::{PendingProjectTurn, read_project_thread};
    use ar_route::web_gemini::{
        WebReviewOverrides, WebReviewRequest, WebWaitRequest, run_web_review_with_overrides,
        wait_web_review_detailed,
    };
    use ar_route::web_state::{
        SessionState, now_epoch_secs, read_session_state, state_file_path,
        write_session_state_with_handoff,
    };
    use ar_route::web_state_handoff::{
        HandoffMetaAction, HandoffPhase, HandoffStateMeta, read_handoff_meta_strict,
    };

    let tmp = make_temp_dir("r1f5");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    let r2_turn_name = "mochan-skills-F5R-R2-live";
    let r2_turn_dir = inbox.join(r2_turn_name);
    fs::create_dir_all(&st_dir).unwrap();
    fs::create_dir_all(&r2_turn_dir).unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 55 }\n").unwrap();

    let fake_orca = tmp.join("fake-orca");
    write_r1_fix_fake_orca(&fake_orca, &st_dir);
    let cfg = make_r1_fix_cfg(&tmp, &st_dir, &fake_orca, 5);
    let spath = state_file_path(&st_dir, "mochan-skills", "F5R");
    let r2_tok = "AR-TURN-F5R-R2";
    let r2_meta = HandoffStateMeta {
        turn_token: r2_tok.to_string(),
        phase: HandoffPhase::SubmittedWaiting,
        mount_root: ws.clone(),
        inbox_dir: inbox.clone(),
        turn_dir_name: r2_turn_name.to_string(),
        baseline_turns: Some(2),
        driver: "gemini-app".to_string(),
        window_id: Some("9101".to_string()),
        snapshot_truncated: false,
    };
    let r2_st = SessionState {
        project: "mochan-skills".to_string(),
        task: "F5R".to_string(),
        session_url: "gemini-app://thread/mochan-skills".to_string(),
        thread_tag: "[Review:mochan-skills:F5R]".to_string(),
        browser_page_id: Some("gemini-app:9101".to_string()),
        last_round: "R2".to_string(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: None,
        in_progress: true,
        last_round_succeeded: false,
        baseline_count: 2,
        baseline_last_text: String::new(),
        tier: Some("standard".to_string()),
        bundle_path: None,
        last_mode: Some("Tasks".to_string()),
        safari_app_url: None,
        safari_account: None,
    };
    write_session_state_with_handoff(
        &spath,
        &r2_st,
        Some("Neon"),
        HandoffMetaAction::Set(r2_meta.clone()),
    )
    .unwrap();
    reserve_gemini_app_project_lease(
        &st_dir,
        "mochan-skills",
        PendingProjectTurn {
            task: "F5R".to_string(),
            round: "R2".to_string(),
            thread_tag: "[Review:mochan-skills:F5R]".to_string(),
            turn_marker: "[Turn:F5R:R2]".to_string(),
            baseline_count: 2,
            submitted_at_epoch_secs: now_epoch_secs(),
        },
        r2_tok,
        "gemini-app:9101",
    )
    .unwrap();

    // Late R1 web-review -> rejected with WEB_INFLIGHT_UNCONFIRMED
    let err_rev = run_web_review_with_overrides(
        &cfg,
        &WebReviewRequest {
            repo: repo.clone(),
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "F5R".to_string(),
            round: "R1".to_string(),
            tier_override: Some(ReviewTier::Standard),
            contract_file: None,
            force_web: true,
            allow_local_fallback: true,
        },
        &WebReviewOverrides {
            delivery_override: Some(ReviewDelivery::FileHook),
            mount_root_override: Some(ws.clone()),
            handoff_inbox_dir_override: Some(inbox.clone()),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(err_rev.exit_code, 4);
    assert_eq!(
        err_rev.error_code.as_deref(),
        Some("WEB_INFLIGHT_UNCONFIRMED")
    );

    // Late R1 web-wait -> rejected
    let err_wait = wait_web_review_detailed(
        &cfg,
        &WebWaitRequest {
            project: "mochan-skills".to_string(),
            task: "F5R".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: true,
        },
    )
    .unwrap_err();
    assert_ne!(err_wait.exit_code, 0);

    // Verify R2 state, token, turn_dir, and lease are 100% untouched, and no R1 report was written!
    let st_after = read_session_state(&spath).unwrap();
    assert!(st_after.in_progress);
    assert_eq!(st_after.last_round, "R2");
    assert_eq!(read_handoff_meta_strict(&spath).unwrap(), Some(r2_meta));
    assert!(r2_turn_dir.is_dir());
    assert!(!st_dir.join("mochan-skills-F5R-R1-gemini.md").exists());
    assert_eq!(
        read_project_thread(&st_dir, "mochan-skills")
            .unwrap()
            .unwrap()
            .pending_turn
            .unwrap()
            .round,
        "R2"
    );

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// R1-Fix Test 6: Dedicated assertions for F5, F6, F2, F4, and F3b
// ============================================================================

#[cfg(unix)]
#[test]
fn r1fix_6_f5_f6_f2_f4_f3b_targeted_regressions() {
    use ar_route::bundle::{BundleRequest, build_review_bundle};
    use ar_route::file_hook_kqueue::DirEventWatcher;
    use ar_route::gemini_app_ax::parse_gemini_app_frame;
    use ar_route::web_gemini::{
        WebReviewMode, WebReviewOverrides, WebReviewRequest, WebWaitRequest,
        run_web_review_with_overrides, wait_web_review_detailed,
    };
    use ar_route::web_state::{
        SessionState, now_epoch_secs, state_file_path, write_session_state_with_handoff,
    };
    use ar_route::web_state_handoff::{
        HandoffMetaAction, HandoffPhase, HandoffStateMeta, read_handoff_meta_strict,
    };
    use std::os::unix::fs::symlink;

    // 6a) F5: Outer bare `scroll area` without transcript markers -> turn_count == None!
    let bare_scroll_tree = "\
1 window Gemini — mochan-skills
  10 list Sidebar
    40 static text All
    46 button mochan-skills, Pinned, Selected
  50 scroll area
  70 group Composer
    80 button ws
    85 button Carbon
    90 text area Ask Gemini (settable)
    95 button Submit
";
    let bare_val = json!({
        "ok": true,
        "result": { "snapshot": { "treeText": bare_scroll_tree, "disabledElementIndexes": [] } }
    });
    assert_eq!(
        parse_gemini_app_frame(&bare_val, "mochan-skills", "ws", "Carbon").turn_count,
        None,
        "F5: generic scroll area alone must NOT produce Some(0)"
    );

    // 6b) F5: Early frame turns=0 -> preclick frame turns=8 -> confirm frame turns=8 (no Stop)
    // must persist baseline_turns = Some(8) and return GEMINI_APP_SEND_UNCONFIRMED!
    {
        let tmp = make_temp_dir("r1f6-f5");
        let ws = tmp.join("ws");
        let repo = ws.join("mochan-skills");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        fs::create_dir_all(&st_dir).unwrap();
        init_git_repo(&repo);
        fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 65 }\n").unwrap();

        let fake_orca = tmp.join("fake-orca");
        write_r1_fix_fake_orca(&fake_orca, &st_dir);
        let cfg = make_r1_fix_cfg(&tmp, &st_dir, &fake_orca, 5);
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "windows": [{"id": 9101, "title": "Gemini — mochan-skills"}],
                "on_target_thread": true,
                "turns_seq": [0, 8, 8, 8, 8, 8, 8, 8, 8, 8],
                "turns": 8,
                "has_stop": false,
                "folder": "ws",
                "model": "Carbon",
                "clicks": 0
            }))
            .unwrap(),
        )
        .unwrap();

        let err = run_web_review_with_overrides(
            &cfg,
            &WebReviewRequest {
                repo: repo.clone(),
                source: DiffSource::WorkingTree,
                project: "mochan-skills".to_string(),
                task: "F5-BASE".to_string(),
                round: "R1".to_string(),
                tier_override: Some(ReviewTier::Standard),
                contract_file: None,
                force_web: true,
                allow_local_fallback: true,
            },
            &WebReviewOverrides {
                delivery_override: Some(ReviewDelivery::FileHook),
                mount_root_override: Some(ws.clone()),
                handoff_inbox_dir_override: Some(inbox.clone()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.exit_code, 4);
        assert_eq!(
            err.error_code.as_deref(),
            Some("GEMINI_APP_SEND_UNCONFIRMED")
        );
        let spath = state_file_path(&st_dir, "mochan-skills", "F5-BASE");
        assert_eq!(
            read_handoff_meta_strict(&spath)
                .unwrap()
                .unwrap()
                .baseline_turns,
            Some(8),
            "F5: must persist preclick_frame.turn_count (8), not early 0"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // 6c) F6: Empty drive_root on gemini-app config -> sync-skill & bundle both fail non-zero and write ZERO files in empty cwd!
    {
        let tmp = make_temp_dir("r1f6-f6");
        let repo = tmp.join("repo");
        let empty_cwd = tmp.join("empty-cwd");
        let st_dir = tmp.join("state");
        fs::create_dir_all(&empty_cwd).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        init_git_repo(&repo);
        fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 66 }\n").unwrap();

        let cfg_path = tmp.join("ga_no_drive.json");
        fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&json!({
                "state_dir": st_dir,
                "driver": "gemini-app",
                "gemini_model": "Carbon"
            }))
            .unwrap(),
        )
        .unwrap();

        let bin = env!("CARGO_BIN_EXE_ar-route");
        let out_sync = Command::new(bin)
            .current_dir(&empty_cwd)
            .args(["sync-skill", "--config", cfg_path.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            !out_sync.status.success(),
            "F6: sync-skill without drive_root must fail"
        );
        assert!(
            fs::read_dir(&empty_cwd).unwrap().next().is_none(),
            "F6: sync-skill must write ZERO files to cwd"
        );

        let out_bundle = Command::new(bin)
            .current_dir(&empty_cwd)
            .args([
                "bundle",
                "-C",
                repo.to_str().unwrap(),
                "--project",
                "demo",
                "--task",
                "F6",
                "--config",
                cfg_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            !out_bundle.status.success(),
            "F6: bundle without drive_root must fail"
        );
        assert!(
            fs::read_dir(&empty_cwd).unwrap().next().is_none(),
            "F6: bundle must write ZERO files to cwd"
        );

        let err_lib = build_review_bundle(
            &BundleRequest {
                repo: repo.clone(),
                source: DiffSource::WorkingTree,
                project: "demo".to_string(),
                task: "F6".to_string(),
                round: "R1".to_string(),
                tier_override: Some(ReviewTier::Standard),
                contract_file: None,
                max_bundle_bytes: 64 * 1024,
            },
            &st_dir,
            Path::new(""),
        )
        .unwrap_err();
        assert!(matches!(err_lib, BundleError::Other(_)));

        let _ = fs::remove_dir_all(&tmp);
    }

    // 6d) F2: Symlinked directory passed to DirEventWatcher::new -> Err
    {
        let tmp = make_temp_dir("r1f6-f2");
        let real_dir = tmp.join("real");
        let sym_dir = tmp.join("sym");
        fs::create_dir_all(&real_dir).unwrap();
        symlink(&real_dir, &sym_dir).unwrap();
        assert!(
            DirEventWatcher::new(&sym_dir).is_err(),
            "F2: DirEventWatcher::new must reject symlinked directory"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // 6e) F4: SubmittedWaiting bound to window 9101 when 9101 is gone and only 9999 exists
    // -> GEMINI_APP_WINDOW_NOT_FOUND and ZERO get-app-state calls on 9999!
    {
        let tmp = make_temp_dir("r1f6-f4");
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let turn_name = "mochan-skills-F4W-R1";
        let turn_dir = inbox.join(turn_name);
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&turn_dir).unwrap();

        let fake_orca = tmp.join("fake-orca");
        write_r1_fix_fake_orca(&fake_orca, &st_dir);
        let cfg = make_r1_fix_cfg(&tmp, &st_dir, &fake_orca, 0);
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "windows": [{"id": 9999, "title": "Gemini — mochan-skills"}],
                "on_target_thread": true,
                "turns": 5
            }))
            .unwrap(),
        )
        .unwrap();

        let spath = state_file_path(&st_dir, "mochan-skills", "F4W");
        let meta = HandoffStateMeta {
            turn_token: "AR-TURN-F4W".to_string(),
            phase: HandoffPhase::SubmittedWaiting,
            mount_root: ws.clone(),
            inbox_dir: inbox.clone(),
            turn_dir_name: turn_name.to_string(),
            baseline_turns: Some(1),
            driver: "gemini-app".to_string(),
            window_id: Some("9101".to_string()),
            snapshot_truncated: false,
        };
        let st = SessionState {
            project: "mochan-skills".to_string(),
            task: "F4W".to_string(),
            session_url: "gemini-app://thread/mochan-skills".to_string(),
            thread_tag: "[Review:mochan-skills:F4W]".to_string(),
            browser_page_id: Some("gemini-app:9101".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: now_epoch_secs(),
            archived: false,
            archive_action: None,
            in_progress: true,
            last_round_succeeded: false,
            baseline_count: 1,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Tasks".to_string()),
            safari_app_url: None,
            safari_account: None,
        };
        write_session_state_with_handoff(&spath, &st, Some("Carbon"), HandoffMetaAction::Set(meta))
            .unwrap();

        let err = wait_web_review_detailed(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: "F4W".to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: true,
            },
        )
        .unwrap_err();
        assert_eq!(err.exit_code, 4);
        assert_eq!(
            err.error_code.as_deref(),
            Some("GEMINI_APP_WINDOW_NOT_FOUND")
        );
        let log = fs::read_to_string(st_dir.join("fake_orca.log")).unwrap_or_default();
        assert!(
            !log.contains("--window-id 9999"),
            "F4: must NEVER call get-app-state on unrelated window 9999; log:\n{log}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // 6f) F3b: Re-calling web-review --driver gemini-app WITHOUT --mount-root recovers in-flight turn directly!
    {
        let tmp = make_temp_dir("r1f6-f3b");
        let ws = tmp.join("ws");
        let repo = ws.join("mochan-skills");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let turn_name = "mochan-skills-F3B-R1";
        let turn_dir = inbox.join(turn_name);
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&turn_dir).unwrap();
        init_git_repo(&repo);
        fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 68 }\n").unwrap();

        let fake_orca = tmp.join("fake-orca");
        write_r1_fix_fake_orca(&fake_orca, &st_dir);
        let cfg = make_r1_fix_cfg(&tmp, &st_dir, &fake_orca, 5);
        let tok = "AR-TURN-F3B";
        let spath = state_file_path(&st_dir, "mochan-skills", "F3B");
        let meta = HandoffStateMeta {
            turn_token: tok.to_string(),
            phase: HandoffPhase::SubmittedWaiting,
            mount_root: ws.clone(),
            inbox_dir: inbox.clone(),
            turn_dir_name: turn_name.to_string(),
            baseline_turns: Some(1),
            driver: "gemini-app".to_string(),
            window_id: Some("9101".to_string()),
            snapshot_truncated: false,
        };
        let st = SessionState {
            project: "mochan-skills".to_string(),
            task: "F3B".to_string(),
            session_url: "gemini-app://thread/mochan-skills".to_string(),
            thread_tag: "[Review:mochan-skills:F3B]".to_string(),
            browser_page_id: Some("gemini-app:9101".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: now_epoch_secs(),
            archived: false,
            archive_action: None,
            in_progress: true,
            last_round_succeeded: false,
            baseline_count: 1,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Tasks".to_string()),
            safari_app_url: None,
            safari_account: None,
        };
        write_session_state_with_handoff(&spath, &st, Some("Carbon"), HandoffMetaAction::Set(meta))
            .unwrap();
        fs::write(
            turn_dir.join("report.md"),
            format!(
                "<!-- {tok} -->\nRecovered without mount_root.\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"PASS\",\"findings\":[]}}\n<<<REVIEW_JSON_END>>>\n<!-- REVIEW_EOF -->\n"
            ),
        )
        .unwrap();

        let out = run_web_review_with_overrides(
            &cfg,
            &WebReviewRequest {
                repo: repo.clone(),
                source: DiffSource::WorkingTree,
                project: "mochan-skills".to_string(),
                task: "F3B".to_string(),
                round: "R1".to_string(),
                tier_override: Some(ReviewTier::Standard),
                contract_file: None,
                force_web: true,
                allow_local_fallback: false,
            },
            &WebReviewOverrides {
                delivery_override: Some(ReviewDelivery::FileHook),
                mount_root_override: None, // Omitted! Must recover via pre-flight guard!
                handoff_inbox_dir_override: None,
                ..Default::default()
            },
        )
        .expect("F3b: in-flight same-driver GeminiApp recovery must succeed without --mount-root");
        assert_eq!(out.mode, WebReviewMode::WebCompleted);
        assert_eq!(out.review_decision.as_deref(), Some("PASS"));

        let _ = fs::remove_dir_all(&tmp);
    }
}

// ============================================================================
// R2 Self-Fix N1: Live `, In progress` sidebar suffix during generation
// ============================================================================

#[cfg(unix)]
#[test]
fn r2fix_n1_sidebar_in_progress_suffix_submit_confirm_and_recovery() {
    use ar_route::config::{ArchiveFallback, ChromeRuntimePaths, WebConfig};
    use ar_route::gemini_app_ax::{
        SidebarThreadLookup, SidebarThreadMatch, parse_gemini_app_frame,
    };
    use ar_route::gemini_app_driver::wait_gemini_app_review_session;
    use ar_route::project_lease::reserve_gemini_app_project_lease;
    use ar_route::project_thread::PendingProjectTurn;
    use ar_route::web_gemini::{
        WebReviewMode, WebReviewOverrides, WebReviewRequest, run_web_review_with_overrides,
    };
    use ar_route::web_state::{
        SessionState, now_epoch_secs, read_session_state, state_file_path,
        write_session_state_with_handoff,
    };
    use ar_route::web_state_handoff::{
        HandoffMetaAction, HandoffPhase, HandoffStateMeta, read_handoff_meta_strict,
    };
    use std::os::unix::fs::PermissionsExt;

    // 1) Unit test: verbatim live AX tree with `, Pinned, In progress` (selected & unselected),
    //    while ensuring arbitrary comma titles like `mochan-skills, old` are NOT prefix-matched!
    let make_sidebar_snap = |row46: &str| {
        let tree = format!(
            "\
0 standard window Gemini — mochan-skills
\t1 split group
\t\t7 scroll area, Secondary Actions: scroll up, scroll down
\t\t\t8 list Sidebar
\t\t\t\t24 outline row
\t\t\t\t\t25 cell
\t\t\t\t\t\t26 button Notebooks, Value: expanded
\t\t\t\t28 outline row
\t\t\t\t\t29 cell
\t\t\t\t\t\t30 button mochan-skills
\t\t\t\t40 outline row
\t\t\t\t\t41 cell
\t\t\t\t\t\t42 button All, Value: expanded
\t\t\t\t44 outline row
\t\t\t\t\t45 cell
\t\t\t\t\t\t46 {row46}
\t\t\t\t47 outline row
\t\t\t\t\t48 cell
\t\t\t\t\t\t49 button mochan-skills, old
\t\t\t89 scroll bar 0
\t\t97 container Chat turn navigation, 10 turns, Secondary Actions: increment, decrement
\t\t99 scroll area, Value: What’s next?, Secondary Actions: scroll up, scroll down
\t\t\t100 text entry area (settable) What’s next?
\t\t103 button github
\t\t105 button Stop response
"
        );
        json!({
            "ok": true,
            "result": { "snapshot": { "treeText": tree, "disabledElementIndexes": [] } }
        })
    };

    let f_sel = parse_gemini_app_frame(
        &make_sidebar_snap("button (selected) mochan-skills, Pinned, In progress"),
        "mochan-skills",
        "github",
        "Carbon",
    );
    assert_eq!(
        f_sel.sidebar_match,
        SidebarThreadLookup::Found(SidebarThreadMatch {
            index: 46,
            is_selected: true,
            raw_label: "button (selected) mochan-skills, Pinned, In progress".to_string(),
        })
    );
    assert!(f_sel.has_stop);
    assert_eq!(f_sel.turn_count, Some(10));

    let f_unsel = parse_gemini_app_frame(
        &make_sidebar_snap("button mochan-skills, Pinned, In progress"),
        "mochan-skills",
        "github",
        "Carbon",
    );
    assert_eq!(
        f_unsel.sidebar_match,
        SidebarThreadLookup::Found(SidebarThreadMatch {
            index: 46,
            is_selected: false,
            raw_label: "button mochan-skills, Pinned, In progress".to_string(),
        })
    );

    // 2) End-to-end fake `orca`: clicking Submit adds `, In progress` to sidebar + `Stop response`
    //    WITHOUT writing `.tmp` during confirmation window -> must confirm `SubmittedWaiting` (NOT exit 4)!
    let tmp = make_temp_dir("r2fix-n1");
    let ws = tmp.join("github");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&st_dir).unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 2026 }\n").unwrap();

    let fake_orca = tmp.join("fake-orca-n1");
    let mode_file = st_dir.join("n1_mode.json");
    fs::write(
        &mode_file,
        serde_json::to_string_pretty(&json!({
            "in_progress": false,
            "clicks": 0,
            "last_prompt": ""
        }))
        .unwrap(),
    )
    .unwrap();
    let script = format!(
        r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path

MODE = Path({mode_file:?})
ARGS = sys.argv[1:]
st = json.loads(MODE.read_text())
cmd = ARGS[1] if len(ARGS) > 1 and ARGS[0] == "computer" else ""

if cmd == "list-windows":
    print(json.dumps({{"ok": True, "result": {{"windows": [{{"id": 21144, "title": "Gemini — mochan-skills"}}]}}}}))
    sys.exit(0)

if cmd == "get-app-state":
    if st["in_progress"]:
        row46 = "46 button (selected) mochan-skills, Pinned, In progress"
        action_btn = "105 button Stop response"
        turns = 10
    else:
        row46 = "46 button (selected) mochan-skills, Pinned"
        action_btn = "269 button Submit"
        turns = 9
    tree = (
        "0 standard window Gemini — mochan-skills\n"
        "\t1 split group\n"
        "\t\t\t8 list Sidebar\n"
        "\t\t\t\t\t\t26 button Notebooks, Value: expanded\n"
        "\t\t\t\t\t\t30 button mochan-skills\n"
        "\t\t\t\t\t\t42 button All, Value: expanded\n"
        f"\t\t\t\t\t\t{{row46}}\n"
        "\t\t\t89 scroll bar 0\n"
        f"\t\t97 container Chat turn navigation, {{turns}} turns, Secondary Actions: increment, decrement\n"
        "\t\t\t100 text entry area (settable) What’s next?\n"
        "\t\t103 button github\n"
        "\t\t104 button Carbon, Choose model, Secondary Actions: Carbon\n"
        f"\t\t{{action_btn}}\n"
    )
    print(json.dumps({{"ok": True, "result": {{"snapshot": {{"treeText": tree, "disabledElementIndexes": []}}}}}}))
    sys.exit(0)

if cmd == "set-value":
    st["last_prompt"] = sys.stdin.read()
    MODE.write_text(json.dumps(st))
    print(json.dumps({{"ok": True, "result": {{}}}}))
    sys.exit(0)

if cmd == "click":
    st["clicks"] = int(st["clicks"]) + 1
    st["in_progress"] = True
    MODE.write_text(json.dumps(st))
    print(json.dumps({{"ok": True, "result": {{}}}}))
    sys.exit(0)

sys.exit(1)
"#,
        mode_file = mode_file.to_string_lossy()
    );
    fs::write(&fake_orca, script).unwrap();
    let mut perms = fs::metadata(&fake_orca).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_orca, perms).unwrap();

    let cfg = WebConfig {
        drive_root: PathBuf::new(),
        state_dir: st_dir.clone(),
        skill_src_dir: None,
        orca_bin: fake_orca,
        driver: BrowserDriver::GeminiApp,
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Tasks".to_string(),
        gemini_thinking: None,
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 1,
        poll_interval_ms: 40,
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Notebook,
        stale_archive_days: 3,
    };

    let err_running = run_web_review_with_overrides(
        &cfg,
        &WebReviewRequest {
            repo: repo.clone(),
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "N1-E2E".to_string(),
            round: "R2".to_string(),
            tier_override: Some(ReviewTier::Standard),
            contract_file: None,
            force_web: true,
            allow_local_fallback: false,
        },
        &WebReviewOverrides {
            delivery_override: Some(ReviewDelivery::FileHook),
            mount_root_override: Some(ws.clone()),
            handoff_inbox_dir_override: Some(inbox.clone()),
            ..Default::default()
        },
    )
    .expect_err(
        "1s timeout without report should return exit 5 still_running, NOT exit 4 send_unconfirmed",
    );
    assert_eq!(
        err_running.exit_code, 5,
        "must confirm submission despite `, In progress` sidebar badge (got {:?})",
        err_running.error_code
    );
    assert_eq!(
        err_running.error_code.as_deref(),
        Some("WEB_SESSION_STILL_RUNNING")
    );
    let spath_e2e = state_file_path(&st_dir, "mochan-skills", "N1-E2E");
    let hm_e2e = read_handoff_meta_strict(&spath_e2e).unwrap().unwrap();
    assert_eq!(hm_e2e.phase, HandoffPhase::SubmittedWaiting);
    let saved_mode: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&mode_file).unwrap()).unwrap();
    assert_eq!(saved_mode["clicks"].as_u64(), Some(1));

    // 3) Recovery path: `phase = SendUnconfirmed` + no `.tmp` + sidebar has `, In progress` + `Stop response`
    //    -> `wait_gemini_app_review_session` must promote to `SubmittedWaiting` and harvest when report lands!
    let rec_turn_name = "mochan-skills-N1-REC-R2-0001";
    let rec_turn_dir = inbox.join(rec_turn_name);
    fs::create_dir_all(&rec_turn_dir).unwrap();
    let rec_tok = "AR-TURN-mochan-skills-N1-REC-R2-0001";
    let spath_rec = state_file_path(&st_dir, "mochan-skills", "N1-REC");
    let mut rec_st = SessionState {
        project: "mochan-skills".to_string(),
        task: "N1-REC".to_string(),
        session_url: "gemini-app://thread/mochan-skills".to_string(),
        thread_tag: "[Review:mochan-skills:N1-REC]".to_string(),
        browser_page_id: Some("gemini-app:21144".to_string()),
        last_round: "R2".to_string(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: Some("send_unconfirmed".to_string()),
        in_progress: true,
        last_round_succeeded: false,
        baseline_count: 9,
        baseline_last_text: String::new(),
        tier: Some("standard".to_string()),
        bundle_path: None,
        last_mode: Some("Tasks".to_string()),
        safari_app_url: None,
        safari_account: None,
    };
    let rec_meta = HandoffStateMeta {
        turn_token: rec_tok.to_string(),
        phase: HandoffPhase::SendUnconfirmed,
        mount_root: ws.clone(),
        inbox_dir: inbox.clone(),
        turn_dir_name: rec_turn_name.to_string(),
        baseline_turns: Some(9),
        driver: "gemini-app".to_string(),
        window_id: Some("21144".to_string()),
        snapshot_truncated: false,
    };
    write_session_state_with_handoff(
        &spath_rec,
        &rec_st,
        Some("Carbon"),
        HandoffMetaAction::Set(rec_meta),
    )
    .unwrap();
    reserve_gemini_app_project_lease(
        &st_dir,
        "mochan-skills",
        PendingProjectTurn {
            task: "N1-REC".to_string(),
            round: "R2".to_string(),
            thread_tag: "[Review:mochan-skills:N1-REC]".to_string(),
            turn_marker: "[Turn:N1-REC:R2]".to_string(),
            baseline_count: 9,
            submitted_at_epoch_secs: now_epoch_secs(),
        },
        rec_tok,
        "gemini-app:21144",
    )
    .unwrap();

    // Delayed writer lands report.md 180ms after `wait_gemini_app_review_session` starts (with zero .tmp initially)
    let td_writer = rec_turn_dir.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(180));
        let tmp_p = td_writer.join("report.md.tmp");
        let fin_p = td_writer.join("report.md");
        fs::write(
            &tmp_p,
            format!(
                "<!-- {rec_tok} -->\nR2 recovered while In progress.\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"PASS\",\"findings\":[]}}\n<<<REVIEW_JSON_END>>>\n<!-- REVIEW_EOF -->\n"
            ),
        )
        .unwrap();
        fs::rename(tmp_p, fin_p).unwrap();
    });

    let rec_out = wait_gemini_app_review_session(
        &cfg,
        &spath_rec,
        &mut rec_st,
        "R2",
        ReviewTier::Standard,
    )
    .expect(
        "SendUnconfirmed recovery must promote on `, In progress` + `Stop response` and harvest",
    );
    writer.join().unwrap();
    assert_eq!(rec_out.mode, WebReviewMode::WebCompleted);
    assert_eq!(rec_out.review_decision.as_deref(), Some("PASS"));
    let final_rec_st = read_session_state(&spath_rec).unwrap();
    assert!(!final_rec_st.in_progress);
    assert!(final_rec_st.last_round_succeeded);

    let _ = fs::remove_dir_all(&tmp);
}
