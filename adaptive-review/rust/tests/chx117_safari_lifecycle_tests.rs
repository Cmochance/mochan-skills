#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use ar_route::config::{
    ArchiveFallback, BrowserDriver, ChromeRuntimePaths, SafariDriverConfig, WebConfig,
};
#[cfg(unix)]
use ar_route::diff::DiffSource;
#[cfg(unix)]
use ar_route::orca_exec::WebSessionState;
#[cfg(unix)]
use ar_route::router::ReviewTier;
#[cfg(unix)]
use ar_route::web_gemini::{
    WebReviewMode, WebReviewRequest, archive_web_session, run_web_review_detailed,
};
#[cfg(unix)]
use ar_route::web_state::{read_session_state, state_file_path, sweep_stale_sessions};

#[cfg(unix)]
static COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(unix)]
struct TempDir(PathBuf);

#[cfg(unix)]
impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "ar-route-chx117-life-{}-{id}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn join(&self, s: &str) -> PathBuf {
        self.0.join(s)
    }
}

#[cfg(unix)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn init_repo(repo: &Path) {
    fs::create_dir_all(repo.join("src")).unwrap();
    let git = |a: &[&str]| {
        assert!(
            Command::new("git")
                .args(a)
                .current_dir(repo)
                .output()
                .unwrap()
                .status
                .success()
        );
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-m", "init"]);
    git(&["checkout", "-b", "feat/chx117-life"]);
    let body: String = (0..55).fold("pub fn base() -> i32 { 1 }\n".to_string(), |mut s, i| {
        s.push_str(&format!("pub fn h_{i}() -> i32 {{ {i} }}\n"));
        s
    });
    fs::write(repo.join("src/lib.rs"), body).unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-m", "change"]);
}

#[cfg(unix)]
fn safari_u1_driver() -> BrowserDriver {
    BrowserDriver::Safari(SafariDriverConfig {
        app_url: "https://gemini.google.com/u/1/app".into(),
        account_selector: Some("reviewer-cn".into()),
    })
}

#[cfg(unix)]
fn make_cfg(
    tmp: &TempDir,
    driver: BrowserDriver,
    state: PathBuf,
    orca: PathBuf,
    osa: PathBuf,
) -> WebConfig {
    let open = tmp.join("open.sh");
    write_exec(&open, "#!/bin/sh\nexit 0\n");
    let ls = tmp.join("Local State");
    fs::write(
        &ls,
        r#"{"profile":{"info_cache":{"Profile 2":{"name":"Work","user_name":"reviewer-cn@example.com"}}}}"#,
    )
    .unwrap();
    WebConfig {
        drive_root: tmp.join("drive"),
        state_dir: state,
        skill_src_dir: None,
        orca_bin: orca,
        driver: driver.clone(),
        chrome_profile: (driver == BrowserDriver::Chrome).then(|| "reviewer-cn".to_string()),
        chrome_runtime: ChromeRuntimePaths {
            osascript_bin: osa,
            open_bin: open,
            local_state_path: Some(ls),
        },
        gemini_model: "Carbon".into(),
        gemini_mode: "auto".into(),
        gemini_thinking: Some("auto".into()),
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".into(),
        task_timeout_secs: 5,
        poll_interval_ms: 20,
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Notebook,
        stale_archive_days: 3,
    }
}

#[cfg(unix)]
fn make_req(repo: &Path, task: &str, round: &str, tier: ReviewTier) -> WebReviewRequest {
    WebReviewRequest {
        repo: repo.to_path_buf(),
        source: DiffSource::Range("main...HEAD".into()),
        project: "mochan-skills".into(),
        task: task.into(),
        round: round.into(),
        tier_override: Some(tier),
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn write_state(
    dir: &Path,
    task: &str,
    pid: &str,
    url: &str,
    in_prog: bool,
    updated_at: u64,
    saf_app: Option<&str>,
    saf_acct: Option<&str>,
) {
    fs::create_dir_all(dir).unwrap();
    let val = serde_json::json!({
        "project": "mochan-skills", "task": task, "session_url": url,
        "thread_tag": format!("[Review:mochan-skills:{task}]"),
        "browser_page_id": pid, "last_round": "R1", "updated_at_epoch_secs": updated_at,
        "archived": false, "in_progress": in_prog, "last_round_succeeded": !in_prog,
        "baseline_count": 0, "baseline_last_text": "", "tier": "standard", "last_mode": "Chat",
        "safari_app_url": saf_app, "safari_account": saf_acct,
    });
    fs::write(state_file_path(dir, "mochan-skills", task), val.to_string()).unwrap();
}

#[cfg(unix)]
#[test]
fn safari_hybrid_chat_r1_to_r2_sets_low_thinking_and_tasks_r1_to_r2_skips_thinking() {
    let tmp = TempDir::new("chat_tasks_r1_r2");
    let repo = tmp.join("repo");
    init_repo(&repo);
    let log_f = tmp.join("safari-ops.log");
    let orca_log = tmp.join("orca-cu.log");

    let mock_osa = tmp.join("mock-safari-osa.sh");
    write_exec(
        &mock_osa,
        &r###"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "OSA:$*" >> "__LOG__"
case "$1" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"91001","url":"https://gemini.google.com/u/1/app","email":"reviewer-cn@example.com"}' ;;
  prepare_chat) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/u/1/app"}' ;;
  goto_url) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/u/1/app/thread-s1","baselineCount":1,"lastText":"R1 old"}' ;;
  set_thinking) printf '%s\n' '{"ok":true}' ;;
  baseline) printf '%s\n' '{"ok":true,"baselineCount":0,"lastText":""}' ;;
  upload_datatransfer) printf '%s\n' '{"ok":true,"attached":true}' ;;
  prepare_composer) printf '%s\n' '{"ok":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_composer) printf '%s\n' '{"ok":true,"matched":true,"attached":true}' ;;
  insert_prompt) printf '%s\n' '{"ok":true,"hasChip":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_target) printf '%s\n' '{"ok":true,"winId":"91001","url":"https://gemini.google.com/u/1/app"}' ;;
  verify_sent) printf '%s\n' '{"ok":true,"submitted":true}' ;;
  poll_turn) printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":80,"thinkingLen":0,"progressLen":80,"authBlocked":false,"url":"https://gemini.google.com/u/1/app/thread-s1","text":"Done\n<<<REVIEW_JSON_START>>>\n```json\n{\"decision\":\"PASS\"}\n```\n<<<REVIEW_JSON_END>>>"}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"###
        .replace("__LOG__", &log_f.display().to_string()),
    );

    let mock_orca = tmp.join("mock-orca-cu.sh");
    write_exec(
        &mock_orca,
        &r###"#!/bin/sh
echo "ORCA:$*" >> "__OLOG__"
case "$2" in
  get-app-state) printf '%s\n' '{"ok":true,"result":{"snapshot":{"disabledElementIndexes":[],"treeText":"42 button 发送"}}}' ;;
  click) printf '%s\n' '{"ok":true,"result":{"clicked":true}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"###
        .replace("__OLOG__", &orca_log.display().to_string()),
    );

    let st_dir = tmp.join("state");
    let cfg = make_cfg(
        &tmp,
        safari_u1_driver(),
        st_dir.clone(),
        mock_orca.clone(),
        mock_osa,
    );

    // 1) Chat R1 (Standard) -> R2 (sets thinking to low + waits history hydration)
    let r1 = run_web_review_detailed(&cfg, &make_req(&repo, "CHAT1", "R1", ReviewTier::Standard))
        .unwrap();
    assert_eq!(r1.mode, WebReviewMode::WebCompleted);
    let saved_r1 = read_session_state(&state_file_path(&st_dir, "mochan-skills", "CHAT1")).unwrap();
    assert_eq!(saved_r1.browser_page_id.as_deref(), Some("safari:91001"));
    assert_eq!(
        saved_r1.safari_app_url.as_deref(),
        Some("https://gemini.google.com/u/1/app")
    );
    assert_eq!(saved_r1.safari_account.as_deref(), Some("reviewer-cn"));
    assert_eq!(saved_r1.last_mode.as_deref(), Some("Chat"));
    assert!(
        fs::read_to_string(&orca_log)
            .unwrap()
            .contains("--app com.apple.Safari --window-id 91001")
    );

    fs::write(&log_f, "").unwrap();
    let r2 = run_web_review_detailed(&cfg, &make_req(&repo, "CHAT1", "R2", ReviewTier::Standard))
        .unwrap();
    assert_eq!(r2.mode, WebReviewMode::WebCompleted);
    let chat_r2_log = fs::read_to_string(&log_f).unwrap();
    assert!(chat_r2_log.contains(
        "OSA:goto_url 91001 https://gemini.google.com/u/1/app/thread-s1 1 reviewer-cn 1"
    ));
    assert!(chat_r2_log.contains("OSA:set_thinking 91001 low"));

    // 2) Thorough R1 Chat(high) -> R2 reuses same Chat thread with set_thinking low
    fs::write(&log_f, "").unwrap();
    let t1 = run_web_review_detailed(&cfg, &make_req(&repo, "TASK1", "R1", ReviewTier::Thorough))
        .unwrap();
    assert_eq!(t1.mode, WebReviewMode::WebCompleted);
    let task_r1_log = fs::read_to_string(&log_f).unwrap();
    assert!(task_r1_log.contains("OSA:prepare_chat 91001 Carbon high Chat"));
    fs::write(&log_f, "").unwrap();
    let t2 = run_web_review_detailed(&cfg, &make_req(&repo, "TASK1", "R2", ReviewTier::Thorough))
        .unwrap();
    assert_eq!(t2.mode, WebReviewMode::WebCompleted);
    let task_r2_log = fs::read_to_string(&log_f).unwrap();
    assert!(task_r2_log.contains(
        "OSA:goto_url 91001 https://gemini.google.com/u/1/app/thread-s1 1 reviewer-cn 1"
    ));
    assert!(task_r2_log.contains("OSA:set_thinking 91001 low"));

    // 3a) Send button unavailable / disabled (never clicked) -> SAFARI_SEND_CLICK_FAILED + NotStarted
    let osa_nosend = tmp.join("osa-nosend.sh");
    write_exec(
        &osa_nosend,
        r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
case "$1" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"91001","url":"https://gemini.google.com/u/1/app","email":"reviewer-cn@example.com"}' ;;
  prepare_chat) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/u/1/app"}' ;;
  baseline) printf '%s\n' '{"ok":true,"baselineCount":0,"lastText":""}' ;;
  upload_datatransfer) printf '%s\n' '{"ok":true,"attached":true}' ;;
  prepare_composer) printf '%s\n' '{"ok":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_composer) printf '%s\n' '{"ok":true,"matched":true,"attached":true}' ;;
  insert_prompt) printf '%s\n' '{"ok":true,"hasChip":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_target) printf '%s\n' '{"ok":true,"winId":"91001","url":"https://gemini.google.com/u/1/app"}' ;;
  verify_sent) printf '%s\n' '{"ok":true,"submitted":false}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"#,
    );
    let mock_orca_disabled = tmp.join("mock-orca-disabled.sh");
    write_exec(
        &mock_orca_disabled,
        r#"#!/bin/sh
case "$2" in
  get-app-state) printf '%s\n' '{"ok":true,"result":{"snapshot":{"disabledElementIndexes":[42],"treeText":"42 button 发送"}}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"#,
    );
    let cfg_ns_not_clicked = make_cfg(
        &tmp,
        safari_u1_driver(),
        tmp.join("st-nosend-unclicked"),
        mock_orca_disabled,
        osa_nosend.clone(),
    );
    let err_nc = run_web_review_detailed(
        &cfg_ns_not_clicked,
        &make_req(&repo, "NS1-NC", "R1", ReviewTier::Standard),
    )
    .unwrap_err();
    assert_eq!(err_nc.exit_code, 4);
    assert_eq!(
        err_nc.error_code.as_deref(),
        Some("SAFARI_SEND_CLICK_FAILED")
    );
    assert_eq!(err_nc.session_state, Some(WebSessionState::NotStarted));

    // 3b) Native click succeeded but verify_sent remained false -> SAFARI_SEND_UNCONFIRMED + FailedVerified + persisted in_progress
    let st_unconf = tmp.join("st-nosend");
    let cfg_ns = make_cfg(
        &tmp,
        safari_u1_driver(),
        st_unconf.clone(),
        mock_orca,
        osa_nosend,
    );
    let err_ns =
        run_web_review_detailed(&cfg_ns, &make_req(&repo, "NS1", "R1", ReviewTier::Standard))
            .unwrap_err();
    assert_eq!(err_ns.exit_code, 4);
    assert_eq!(
        err_ns.error_code.as_deref(),
        Some("SAFARI_SEND_UNCONFIRMED")
    );
    assert_eq!(err_ns.session_state, Some(WebSessionState::FailedVerified));
    let saved_unconf =
        read_session_state(&state_file_path(&st_unconf, "mochan-skills", "NS1")).unwrap();
    assert!(saved_unconf.in_progress);
    assert_eq!(
        saved_unconf.archive_action.as_deref(),
        Some("send_unconfirmed")
    );
}

#[cfg(unix)]
#[test]
fn cross_driver_inflight_reentry_handles_success_and_blocks_duplicate_submit_on_missing_drifted_or_idle_tabs()
 {
    let tmp = TempDir::new("cross_inflight");
    let repo = tmp.join("repo");
    init_repo(&repo);
    let noop = tmp.join("noop.sh");
    write_exec(&noop, "#!/bin/sh\nexit 0\n");

    // A) Original Safari in-progress -> cfg switched to Chrome -> readonly harvest succeeds with 0 new sends
    let st_a = tmp.join("st-a");
    write_state(
        &st_a,
        "INF-S2C",
        "safari:91001",
        "https://gemini.google.com/u/1/app/saf-live",
        true,
        9_999_999_999,
        Some("https://gemini.google.com/u/1/app"),
        Some("reviewer-cn"),
    );
    let log_a = tmp.join("log-a.txt");
    let osa_a = tmp.join("osa-a.sh");
    write_exec(
        &osa_a,
        &r###"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "OP:$1" >> "__LOG__"
case "$1" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"91001","url":"https://gemini.google.com/u/1/app/saf-live","email":"reviewer-cn@example.com"}' ;;
  poll_turn) printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":60,"thinkingLen":0,"progressLen":60,"authBlocked":false,"url":"https://gemini.google.com/u/1/app/saf-live","text":"Harvested\n<<<REVIEW_JSON_START>>>\n```json\n{\"decision\":\"PASS\"}\n```\n<<<REVIEW_JSON_END>>>"}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"###
        .replace("__LOG__", &log_a.display().to_string()),
    );
    let cfg_a = make_cfg(
        &tmp,
        BrowserDriver::Chrome,
        st_a.clone(),
        noop.clone(),
        osa_a,
    );
    let out_a = run_web_review_detailed(
        &cfg_a,
        &make_req(&repo, "INF-S2C", "R1", ReviewTier::Standard),
    )
    .unwrap();
    assert_eq!(out_a.mode, WebReviewMode::WebCompleted);
    let la = fs::read_to_string(&log_a).unwrap();
    assert!(!la.contains("upload_datatransfer") && !la.contains("insert_prompt"));
    assert_eq!(
        read_session_state(&state_file_path(&st_a, "mochan-skills", "INF-S2C"))
            .unwrap()
            .safari_app_url
            .as_deref(),
        Some("https://gemini.google.com/u/1/app")
    );

    // B/C/D) Chrome in-progress -> Safari -> missing / drifted / idle MUST fail exit 4, 0 sends, preserve prior state
    for (name, disc, poll, exp_err) in [
        (
            "missing",
            r#"{"ok":true,"found":false}"#,
            r#"{}"#,
            "WEB_TAB_NOT_FOUND",
        ),
        (
            "drifted",
            r#"{"ok":true,"found":true,"winId":"10","tabId":"20","url":"https://gemini.google.com/app/other-slug","email":"reviewer-cn@example.com"}"#,
            r#"{}"#,
            "WEB_TAB_URL_DRIFTED",
        ),
        (
            "idle",
            r#"{"ok":true,"found":true,"winId":"10","tabId":"20","url":"https://gemini.google.com/app/ch-live","email":"reviewer-cn@example.com"}"#,
            r#"{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":false,"hasMarkers":false,"isNewTurn":false,"uiError":"","textLen":0,"thinkingLen":0,"progressLen":0,"authBlocked":false,"url":"https://gemini.google.com/app/ch-live","text":""}"#,
            "WEB_INFLIGHT_UNCONFIRMED",
        ),
    ] {
        let st_dir = tmp.join(&format!("st-c2s-{name}"));
        let task = format!("C2S-{name}");
        write_state(
            &st_dir,
            &task,
            "chrome:10:20",
            "https://gemini.google.com/app/ch-live",
            true,
            9_999_999_999,
            None,
            None,
        );
        let log_c = tmp.join(&format!("log-c2s-{name}.txt"));
        let osa_c = tmp.join(&format!("osa-c2s-{name}.sh"));
        write_exec(
            &osa_c,
            &format!(
                r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "OP:$1" >> "{}"
case "$1" in
  preflight) printf '%s\n' '{{"ok":true}}' ;;
  discover_or_verify) printf '%s\n' '{}' ;;
  poll_turn) printf '%s\n' '{}' ;;
  *) printf '%s\n' '{{"ok":true}}' ;;
esac
"#,
                log_c.display(),
                disc,
                poll
            ),
        );
        let mut cfg_s = make_cfg(
            &tmp,
            safari_u1_driver(),
            st_dir.clone(),
            noop.clone(),
            osa_c,
        );
        cfg_s.chrome_profile = Some("reviewer-cn".into());
        let fail =
            run_web_review_detailed(&cfg_s, &make_req(&repo, &task, "R1", ReviewTier::Standard))
                .unwrap_err();
        assert_eq!(fail.exit_code, 4, "{name}: {fail:?}");
        assert_eq!(fail.error_code.as_deref(), Some(exp_err), "{name}");
        let ops = fs::read_to_string(&log_c).unwrap();
        assert!(
            !ops.contains("open_window")
                && !ops.contains("upload_datatransfer")
                && !ops.contains("insert_prompt")
                && !ops.contains("click_send_fallback"),
            "{name} leaked write op: {ops}"
        );
        let kept = read_session_state(&state_file_path(&st_dir, "mochan-skills", &task)).unwrap();
        assert!(kept.in_progress && kept.browser_page_id.as_deref() == Some("chrome:10:20"));
    }

    // Original OrcaBrowser in-progress -> switched to Safari -> missing tab blocks duplicate submit
    let st_o = tmp.join("st-o2s");
    write_state(
        &st_o,
        "O2S-MISS",
        "page-99",
        "https://gemini.google.com/app/orca-live",
        true,
        9_999_999_999,
        None,
        None,
    );
    let orca_miss = tmp.join("orca-miss.sh");
    write_exec(
        &orca_miss,
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"result\":{\"tabs\":[]}}'\n",
    );
    let osa_unused = tmp.join("osa-unused.sh");
    let osa_log = tmp.join("osa-unused.log");
    write_exec(
        &osa_unused,
        &format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\nexit 1\n",
            osa_log.display()
        ),
    );
    let cfg_o2s = make_cfg(
        &tmp,
        BrowserDriver::Safari(SafariDriverConfig::default()),
        st_o.clone(),
        orca_miss,
        osa_unused,
    );
    let fail_o = run_web_review_detailed(
        &cfg_o2s,
        &make_req(&repo, "O2S-MISS", "R1", ReviewTier::Standard),
    )
    .unwrap_err();
    assert_eq!(fail_o.exit_code, 4);
    assert_eq!(fail_o.error_code.as_deref(), Some("WEB_TAB_NOT_FOUND"));
    assert!(!osa_log.exists());
    assert!(
        read_session_state(&state_file_path(&st_o, "mochan-skills", "O2S-MISS"))
            .unwrap()
            .in_progress
    );
}

#[cfg(unix)]
#[test]
fn cross_driver_reverse_r2_from_safari_to_chrome_or_orca_is_rejected_with_zero_upload_or_send() {
    let tmp = TempDir::new("reverse_r2");
    let repo = tmp.join("repo");
    init_repo(&repo);

    for (label, target_drv) in [
        ("to-chrome", BrowserDriver::Chrome),
        ("to-orca", BrowserDriver::OrcaBrowser),
    ] {
        let st_dir = tmp.join(&format!("st-{label}"));
        let task = format!("REV-{label}");
        write_state(
            &st_dir,
            &task,
            "safari:91001",
            "https://gemini.google.com/u/1/app/saf-r1",
            false,
            9_999_999_999,
            Some("https://gemini.google.com/u/1/app"),
            Some("reviewer-cn"),
        );
        let call_log = tmp.join(&format!("calls-{label}.log"));
        let trap_bin = tmp.join(&format!("trap-{label}.sh"));
        write_exec(
            &trap_bin,
            &format!(
                "#!/bin/sh\necho \"$*\" >> \"{}\"\nexit 1\n",
                call_log.display()
            ),
        );
        let cfg = make_cfg(&tmp, target_drv, st_dir.clone(), trap_bin.clone(), trap_bin);
        let fail =
            run_web_review_detailed(&cfg, &make_req(&repo, &task, "R2", ReviewTier::Standard))
                .unwrap_err();
        assert_eq!(fail.exit_code, 4);
        assert_eq!(fail.error_code.as_deref(), Some("WEB_DRIVER_MISMATCH"));
        assert_eq!(fail.session_state, Some(WebSessionState::NotStarted));
        assert!(!call_log.exists());
        let kept = read_session_state(&state_file_path(&st_dir, "mochan-skills", &task)).unwrap();
        assert!(kept.last_round_succeeded && !kept.archived);
    }
}

#[cfg(unix)]
#[test]
fn cross_driver_r1_cleanup_archive_and_sweep_respect_locks_and_saved_safari_routing() {
    let tmp = TempDir::new("archive_sweep");
    let repo = tmp.join("repo");
    init_repo(&repo);
    let noop = tmp.join("noop.sh");
    write_exec(&noop, "#!/bin/sh\nexit 0\n");

    // 1) Switched back to Chrome -> archive old Safari session using persisted safari_app_url & safari_account
    let st_arch = tmp.join("st-arch");
    write_state(
        &st_arch,
        "ARCH-SAF",
        "safari:91002",
        "https://gemini.google.com/u/2/app/old-saf",
        false,
        1000,
        Some("https://gemini.google.com/u/2/app"),
        Some("saved-acct"),
    );
    let arch_log = tmp.join("arch.log");
    let osa_arch = tmp.join("osa-arch.sh");
    write_exec(
        &osa_arch,
        &r###"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "OSA:$*" >> "__LOG__"
case "$1" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"91002","url":"https://gemini.google.com/u/2/app","email":"saved-acct@example.com"}' ;;
  archive_thread) printf '%s\n' '{"ok":true,"action":"moved_to_notebook"}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"###
        .replace("__LOG__", &arch_log.display().to_string()),
    );
    let cfg_chrome = make_cfg(
        &tmp,
        BrowserDriver::Chrome,
        st_arch.clone(),
        noop.clone(),
        osa_arch,
    );
    let out = archive_web_session(&cfg_chrome, "mochan-skills", "ARCH-SAF").unwrap();
    assert_eq!(out.action, "moved_to_notebook");
    assert!(
        read_session_state(&state_file_path(&st_arch, "mochan-skills", "ARCH-SAF"))
            .unwrap()
            .archived
    );
    let alog = fs::read_to_string(&arch_log).unwrap();
    assert!(
        alog.contains("discover_or_verify 91002 2 saved-acct")
            && alog.contains("archive_thread 91002")
    );

    // 2) R1 cleanup inside lock archives old Safari / Chrome / Orca states without deadlocking
    for (task, pid, url) in [
        (
            "CLN-SAF",
            "safari:91002",
            "https://gemini.google.com/u/1/app/old1",
        ),
        (
            "CLN-CHR",
            "chrome:10:20",
            "https://gemini.google.com/app/old2",
        ),
        ("CLN-ORC", "page-7", "https://gemini.google.com/app/old3"),
    ] {
        let st_cln = tmp.join(&format!("st-{task}"));
        let is_saf = pid.starts_with("safari:");
        write_state(
            &st_cln,
            task,
            pid,
            url,
            false,
            9_999_999_999,
            is_saf.then_some("https://gemini.google.com/u/1/app"),
            is_saf.then_some("reviewer-cn"),
        );
        let osa_cln = tmp.join(&format!("osa-{task}.sh"));
        write_exec(
            &osa_cln,
            r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
case "$1" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"91002","tabId":"20","url":"https://gemini.google.com/u/1/app","email":"reviewer-cn@example.com"}' ;;
  archive_thread) printf '%s\n' '{"ok":true,"action":"archived"}' ;;
  prepare_chat) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/u/1/app"}' ;;
  baseline) printf '%s\n' '{"ok":true,"baselineCount":0,"lastText":""}' ;;
  upload_datatransfer) printf '%s\n' '{"ok":true,"attached":true}' ;;
  prepare_composer) printf '%s\n' '{"ok":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_composer) printf '%s\n' '{"ok":true,"matched":true,"attached":true}' ;;
  insert_prompt) printf '%s\n' '{"ok":true,"hasChip":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_target) printf '%s\n' '{"ok":true,"winId":"91002","url":"https://gemini.google.com/u/1/app"}' ;;
  verify_sent) printf '%s\n' '{"ok":true,"submitted":true}' ;;
  poll_turn) printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":60,"thinkingLen":0,"progressLen":60,"authBlocked":false,"url":"https://gemini.google.com/u/1/app/new-r1","text":"OK\n<<<REVIEW_JSON_START>>>\n```json\n{\"decision\":\"PASS\"}\n```\n<<<REVIEW_JSON_END>>>"}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"#,
        );
        let orca_cln = tmp.join(&format!("orca-{task}.sh"));
        write_exec(
            &orca_cln,
            r#"#!/bin/sh
case "$1" in
  tab) printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"page-7","url":"https://gemini.google.com/app/old3","title":"Gemini"}]}}' ;;
  snapshot) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app/old3","snapshot":"- textbox \"Ask Gemini\" [ref=e1]"}}' ;;
  computer)
    if [ "$2" = "get-app-state" ]; then printf '%s\n' '{"ok":true,"result":{"snapshot":{"disabledElementIndexes":[],"treeText":"5 button 发送"}}}';
    else printf '%s\n' '{"ok":true,"result":{"clicked":true}}'; fi ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"#,
        );
        let mut cfg_cln = make_cfg(&tmp, safari_u1_driver(), st_cln, orca_cln, osa_cln);
        cfg_cln.chrome_profile = Some("reviewer-cn".into());
        let res =
            run_web_review_detailed(&cfg_cln, &make_req(&repo, task, "R1", ReviewTier::Standard))
                .unwrap();
        assert_eq!(res.mode, WebReviewMode::WebCompleted, "{task}");
    }

    // 3) sweep_stale_sessions breaks immediately on SAFARI_APPLE_EVENTS_JS_DISABLED
    let st_sw = tmp.join("st-sweep");
    for t in ["SW1", "SW2"] {
        write_state(
            &st_sw,
            t,
            "safari:91009",
            &format!("https://gemini.google.com/u/1/app/{t}"),
            false,
            1000,
            Some("https://gemini.google.com/u/1/app"),
            Some("reviewer-cn"),
        );
    }
    let sw_cnt = tmp.join("sw-cnt.txt");
    let osa_sw = tmp.join("osa-sw.sh");
    write_exec(
        &osa_sw,
        &format!(
            "#!/bin/sh\necho 1 >> \"{}\"\necho 'Safari got an error: 允许来自 Apple 事件的 JavaScript' >&2\nexit 1\n",
            sw_cnt.display()
        ),
    );
    let cfg_sw = make_cfg(&tmp, safari_u1_driver(), st_sw, noop, osa_sw);
    sweep_stale_sessions(&cfg_sw, "other", "active");
    assert_eq!(fs::read_to_string(&sw_cnt).unwrap().lines().count(), 1);
}

#[path = "support/chx117_navigation_lifecycle.rs"]
mod navigation_lifecycle;
