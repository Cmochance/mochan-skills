use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use ar_route::chrome_jxa::run_jxa_op;
use ar_route::chrome_jxa_script::JXA_DISPATCH_SCRIPT;
use ar_route::config::{ArchiveFallback, BrowserDriver, ChromeRuntimePaths, WebConfig};
#[cfg(unix)]
use ar_route::orca_exec::WebSessionState;
use ar_route::orca_snapshot::{extract_review_json, extract_url_slug, is_reusable_app_thread_url};
#[cfg(unix)]
use ar_route::web_gemini::{WebReviewMode, WebWaitRequest, wait_web_review_detailed};
#[cfg(unix)]
use ar_route::web_state::{read_session_state, state_file_path};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ar-route-chx102-reload-{}-{}-{}",
            std::process::id(),
            id,
            label
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(unix)]
fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn write_inflight_state(dir: &Path, task: &str, pid: &str, slug: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        state_file_path(dir, "mochan-skills", task),
        format!(
            r#"{{"project":"mochan-skills","task":"{task}","session_url":"https://gemini.google.com/app/{slug}","thread_tag":"[Review:mochan-skills:{task}]","browser_page_id":"{pid}","last_round":"R1","updated_at_epoch_secs":1000,"archived":false,"in_progress":true,"last_round_succeeded":false,"baseline_count":0,"baseline_last_text":"","tier":"thorough","last_mode":"Tasks"}}"#
        ),
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn chrome_and_orca_reload_recovery_and_zero_navigation_on_drift() {
    let tmp = TempDir::new("reload_drift");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    let ls = tmp.path.join("Local State");
    fs::write(
        &ls,
        r#"{"profile":{"info_cache":{"Profile 2":{"name":"WorkDev","user_name":"reviewer-cn@example.com"}}}}"#,
    )
    .unwrap();
    let mock_open = tmp.path.join("open.sh");
    write_exec(&mock_open, "#!/bin/sh\nexit 0\n");

    // URL validator checks
    assert!(is_reusable_app_thread_url(
        "https://gemini.google.com/app/abc_123-XYZ?hl=zh#top"
    ));
    assert!(is_reusable_app_thread_url(
        "https://gemini.google.com/u/2/app/thread99"
    ));
    assert!(!is_reusable_app_thread_url("https://gemini.google.com/app"));
    assert!(!is_reusable_app_thread_url(
        "https://gemini.google.com/settings"
    ));
    assert!(!is_reusable_app_thread_url(
        "https://gemini.google.com/app/a/b"
    ));
    assert_eq!(extract_url_slug("https://gemini.google.com/settings"), "");
    assert_eq!(
        extract_url_slug("https://gemini.google.com/u/1/app/Slug_1"),
        "slug_1"
    );

    // --- Chrome reload scenarios ---
    let c_scen = tmp.path.join("c-scen.txt");
    let c_cnt = tmp.path.join("c-cnt.txt");
    let c_reloaded = tmp.path.join("c-rel.txt");
    let c_log = tmp.path.join("c-log.txt");
    let mock_osa = tmp.path.join("osa-reload.sh");
    write_exec(
        &mock_osa,
        &r###"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
op="$1"
echo "$op|$2|$3|$4" >> "__LOG__"
scen=$(cat "__SCEN__")
case "$op" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"10","tabId":"40","url":"https://gemini.google.com/app/rel-slug-1","email":"reviewer-cn@example.com"}' ;;
  reload_tab)
    if [ "$scen" = "drift_before_reload" ]; then
      printf '%s\n' '{"ok":false,"error_code":"WEB_TAB_URL_DRIFTED","error":"tab_url_drifted_before_reload","url":"https://gemini.google.com/app/other-slug"}'
    elif [ "$scen" = "reload_auth" ]; then
      printf '%s\n' '{"ok":false,"error_code":"WEB_AUTH_OR_CAPTCHA","error":"auth_blocked_after_reload","url":"https://accounts.google.com/ServiceLogin"}'
    else
      echo "1" > "__REL__"
      printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/app/rel-slug-1"}'
    fi ;;
  poll_turn)
    n=$(cat "__CNT__" 2>/dev/null || echo 0)
    n=$((n + 1))
    echo "$n" > "__CNT__"
    if [ -f "__REL__" ]; then
      if [ "$scen" = "post_reload_idle" ]; then
        printf '%s\n' '{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":false,"isNewTurn":false,"uiError":"","textLen":0,"thinkingLen":0,"progressLen":0,"authBlocked":false,"url":"https://gemini.google.com/app/rel-slug-1","text":""}'
      else
        printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":90,"thinkingLen":0,"progressLen":90,"authBlocked":false,"url":"https://gemini.google.com/app/rel-slug-1","text":"Recovered\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}'
      fi
    else
      case "$scen" in
        zombie)
          printf '%s\n' '{"ready":false,"isGenerating":true,"hasStopOrAnswerBtn":false,"domBusy":true,"hasMarkers":false,"isNewTurn":true,"uiError":"","textLen":40,"thinkingLen":0,"progressLen":40,"authBlocked":false,"url":"https://gemini.google.com/app/rel-slug-1","text":""}' ;;
        stopped3|drift_before_reload|reload_auth|post_reload_idle)
          printf '%s\n' '{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":false,"isNewTurn":true,"uiError":"","textLen":40,"thinkingLen":0,"progressLen":40,"authBlocked":false,"url":"https://gemini.google.com/app/rel-slug-1","text":""}' ;;
        deadline_idle)
          printf '%s\n' '{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":false,"isNewTurn":false,"uiError":"","textLen":0,"thinkingLen":0,"progressLen":0,"authBlocked":false,"url":"https://gemini.google.com/app/rel-slug-1","text":""}' ;;
        drift_poll)
          printf '%s\n' '{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":false,"isNewTurn":false,"uiError":"","textLen":0,"thinkingLen":0,"progressLen":0,"authBlocked":false,"url":"https://gemini.google.com/settings","text":""}' ;;
        ui_error_deadline)
          printf '%s\n' '{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":false,"isNewTurn":true,"uiError":"Something went wrong","textLen":20,"thinkingLen":0,"progressLen":20,"authBlocked":false,"url":"https://gemini.google.com/app/rel-slug-1","text":""}' ;;
      esac
    fi ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"###
        .replace("__LOG__", &c_log.display().to_string())
        .replace("__SCEN__", &c_scen.display().to_string())
        .replace("__CNT__", &c_cnt.display().to_string())
        .replace("__REL__", &c_reloaded.display().to_string()),
    );
    let mock_orca_noop = tmp.path.join("orca-noop.sh");
    write_exec(
        &mock_orca_noop,
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"result\":{}}'\n",
    );

    let run_c = |task: &str, scen: &str, timeout_secs: u64| {
        let _ = fs::remove_file(&c_reloaded);
        let _ = fs::remove_file(&c_cnt);
        let _ = fs::write(&c_log, "");
        fs::write(&c_scen, scen).unwrap();
        write_inflight_state(&state, task, "chrome:10:40", "rel-slug-1");
        let cfg = WebConfig {
            drive_root: drive.clone(),
            state_dir: state.clone(),
            skill_src_dir: None,
            orca_bin: mock_orca_noop.clone(),
            driver: BrowserDriver::Chrome,
            chrome_profile: Some("reviewer-cn".to_string()),
            chrome_runtime: ChromeRuntimePaths {
                osascript_bin: mock_osa.clone(),
                open_bin: mock_open.clone(),
                local_state_path: Some(ls.clone()),
            },
            gemini_model: "Carbon".to_string(),
            gemini_mode: "auto".to_string(),
            gemini_thinking: Some("auto".to_string()),
            gemini_thinking_by_tier: None,
            skill_handle: "@adaptive-review".to_string(),
            task_timeout_secs: timeout_secs,
            poll_interval_ms: 20,
            fallback_on_web_error: false,
            archive_fallback: ArchiveFallback::Notebook,
            stale_archive_days: 0,
        };
        wait_web_review_detailed(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: task.to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: false,
            },
        )
    };

    // 1) Chrome recovers via single reload on zombie, stopped3, and deadline_idle
    for (task, scen, to) in [
        ("CZ", "zombie", 3),
        ("CS", "stopped3", 3),
        ("CD", "deadline_idle", 1),
    ] {
        let out =
            run_c(task, scen, to).unwrap_or_else(|e| panic!("Chrome {scen} failed: {}", e.message));
        assert_eq!(out.mode, WebReviewMode::WebCompleted);
        assert_eq!(out.review_decision.as_deref(), Some("PASS"));
        let log = fs::read_to_string(&c_log).unwrap();
        assert_eq!(
            log.lines().filter(|l| l.starts_with("reload_tab|")).count(),
            1,
            "must reload once for {scen}"
        );
    }

    // 2) Drift during poll -> zero reload_tab and zero goto_url, WEB_TAB_URL_DRIFTED (FailedVerified)
    let e_dp = run_c("CDP", "drift_poll", 3).expect_err("drift in poll");
    assert_eq!(e_dp.error_code.as_deref(), Some("WEB_TAB_URL_DRIFTED"));
    assert_eq!(e_dp.session_state, Some(WebSessionState::FailedVerified));
    let log_dp = fs::read_to_string(&c_log).unwrap();
    assert!(!log_dp.contains("reload_tab|") && !log_dp.contains("goto_url|"));

    // 3) Drift between poll and reload -> exactly 1 reload_tab error, zero goto_url, preserves saved URL
    let e_dr = run_c("CDR", "drift_before_reload", 3).expect_err("drift before reload");
    assert_eq!(e_dr.error_code.as_deref(), Some("WEB_TAB_URL_DRIFTED"));
    assert_eq!(e_dr.session_state, Some(WebSessionState::FailedVerified));
    assert_eq!(
        e_dr.session_url.as_deref(),
        Some("https://gemini.google.com/app/rel-slug-1")
    );
    let log_dr = fs::read_to_string(&c_log).unwrap();
    assert_eq!(
        log_dr
            .lines()
            .filter(|l| l.starts_with("reload_tab|"))
            .count(),
        1
    );
    assert!(!log_dr.contains("goto_url|"));
    let st_dr = read_session_state(&state_file_path(&state, "mochan-skills", "CDR")).unwrap();
    assert_eq!(
        st_dr.session_url,
        "https://gemini.google.com/app/rel-slug-1"
    );

    // 4) Auth blocked during reload propagates verbatim
    let e_ra = run_c("CRA", "reload_auth", 3).expect_err("reload auth");
    assert_eq!(e_ra.error_code.as_deref(), Some("WEB_AUTH_OR_CAPTCHA"));
    assert_eq!(e_ra.session_state, Some(WebSessionState::AuthBlocked));

    // 5) uiError + deadline -> WEB_SESSION_FAILED_VERIFIED without reload
    let e_ui = run_c("CUI", "ui_error_deadline", 1).expect_err("ui error");
    assert_eq!(
        e_ui.error_code.as_deref(),
        Some("WEB_SESSION_FAILED_VERIFIED")
    );
    assert!(!fs::read_to_string(&c_log).unwrap().contains("reload_tab|"));

    // 6) task_timeout_secs == 0 + persistent !isNewTurn after reload -> 3 polls -> WEB_SESSION_STOPPED_WITHOUT_OUTPUT
    let e_idle = run_c("CI0", "post_reload_idle", 0).expect_err("post-reload idle exit");
    assert_eq!(
        e_idle.error_code.as_deref(),
        Some("WEB_SESSION_STOPPED_WITHOUT_OUTPUT")
    );
    assert_eq!(e_idle.session_state, Some(WebSessionState::FailedVerified));

    // --- Orca reload + zero-navigation on pre-reload drift ---
    let o_scen = tmp.path.join("o-scen.txt");
    let o_cnt = tmp.path.join("o-cnt.txt");
    let o_rel = tmp.path.join("o-rel.txt");
    let o_log = tmp.path.join("o-log.txt");
    let mock_orca = tmp.path.join("orca-reload.sh");
    write_exec(
        &mock_orca,
        &r###"#!/bin/sh
echo "$@" >> "__LOG__"
scen=$(cat "__SCEN__")
case "$1" in
  tab) printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-rel","url":"https://gemini.google.com/app/orel-1","title":"Gemini"}]}}' ;;
  goto)
    echo "1" > "__REL__"
    printf '%s\n' '{"ok":true,"result":{"url":"'"$5"'"}}' ;;
  eval)
    n=$(cat "__CNT__" 2>/dev/null || echo 0)
    n=$((n + 1))
    echo "$n" > "__CNT__"
    if [ -f "__REL__" ]; then
      printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":90,"thinkingLen":0,"progressLen":90,"authBlocked":false,"url":"https://gemini.google.com/app/orel-1","text":"Orca recovered\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}}}'
    elif [ "$scen" = "drift_before_reload" ] && [ "$n" -ge 4 ]; then
      printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":false,"isNewTurn":false,"uiError":"","textLen":0,"thinkingLen":0,"progressLen":0,"authBlocked":false,"url":"https://gemini.google.com/app","text":""}}}'
    elif [ "$scen" = "zombie" ]; then
      printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":true,"hasStopOrAnswerBtn":false,"domBusy":true,"hasMarkers":false,"isNewTurn":true,"uiError":"","textLen":30,"thinkingLen":0,"progressLen":30,"authBlocked":false,"url":"https://gemini.google.com/app/orel-1","text":""}}}'
    elif [ "$scen" = "deadline_idle" ]; then
      printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":false,"isNewTurn":false,"uiError":"","textLen":0,"thinkingLen":0,"progressLen":0,"authBlocked":false,"url":"https://gemini.google.com/app/orel-1","text":""}}}'
    else
      printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":false,"isNewTurn":true,"uiError":"","textLen":30,"thinkingLen":0,"progressLen":30,"authBlocked":false,"url":"https://gemini.google.com/app/orel-1","text":""}}}'
    fi ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"###
        .replace("__LOG__", &o_log.display().to_string())
        .replace("__SCEN__", &o_scen.display().to_string())
        .replace("__CNT__", &o_cnt.display().to_string())
        .replace("__REL__", &o_rel.display().to_string()),
    );

    let run_o = |task: &str, scen: &str, timeout_secs: u64| {
        let _ = fs::remove_file(&o_rel);
        let _ = fs::remove_file(&o_cnt);
        let _ = fs::write(&o_log, "");
        fs::write(&o_scen, scen).unwrap();
        write_inflight_state(&state, task, "p-rel", "orel-1");
        let cfg = WebConfig {
            drive_root: drive.clone(),
            state_dir: state.clone(),
            skill_src_dir: None,
            orca_bin: mock_orca.clone(),
            driver: BrowserDriver::OrcaBrowser,
            chrome_profile: None,
            chrome_runtime: ChromeRuntimePaths::default(),
            gemini_model: "Carbon".to_string(),
            gemini_mode: "auto".to_string(),
            gemini_thinking: Some("auto".to_string()),
            gemini_thinking_by_tier: None,
            skill_handle: "@adaptive-review".to_string(),
            task_timeout_secs: timeout_secs,
            poll_interval_ms: 20,
            fallback_on_web_error: false,
            archive_fallback: ArchiveFallback::Notebook,
            stale_archive_days: 0,
        };
        wait_web_review_detailed(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: task.to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: false,
            },
        )
    };

    for (task, scen, to) in [
        ("OZ", "zombie", 3),
        ("OS", "stopped3", 3),
        ("OD", "deadline_idle", 1),
    ] {
        let out =
            run_o(task, scen, to).unwrap_or_else(|e| panic!("Orca {scen} failed: {}", e.message));
        assert_eq!(out.mode, WebReviewMode::WebCompleted);
        let log = fs::read_to_string(&o_log).unwrap();
        assert_eq!(
            log.lines().filter(|l| l.starts_with("goto ")).count(),
            1,
            "Orca must goto once for {scen}"
        );
    }

    // Orca pre-reload drift (4th eval returns /app) -> ZERO goto call, WEB_TAB_URL_DRIFTED!
    let e_odr = run_o("ODR", "drift_before_reload", 3).expect_err("Orca drift before reload");
    assert_eq!(e_odr.error_code.as_deref(), Some("WEB_TAB_URL_DRIFTED"));
    assert_eq!(e_odr.session_state, Some(WebSessionState::FailedVerified));
    assert!(
        !fs::read_to_string(&o_log).unwrap().contains("goto "),
        "Orca must perform ZERO navigation when tab drifted before reload"
    );
}

#[cfg(unix)]
#[test]
fn run_jxa_op_exit_zero_stdout_keywords_safe_and_exit_one_detected() {
    let tmp = TempDir::new("jxa_exit");
    let mock_ok = tmp.path.join("osa-ok.sh");
    write_exec(
        &mock_ok,
        r#"#!/bin/sh
printf '%s\n' '{"ok":true,"text":"Review note: 查看 > 开发者 > 允许 Apple 事件中的 JavaScript (12) works"}'
exit 0
"#,
    );
    let mock_fail = tmp.path.join("osa-err12.sh");
    write_exec(
        &mock_fail,
        r#"#!/bin/sh
echo "execution error: 允许 Apple 事件中的 JavaScript (12)" >&2
exit 1
"#,
    );
    let base_cfg = |bin: PathBuf| WebConfig {
        drive_root: tmp.path.join("drive"),
        state_dir: tmp.path.join("state"),
        skill_src_dir: None,
        orca_bin: PathBuf::from("orca"),
        driver: BrowserDriver::Chrome,
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths {
            osascript_bin: bin,
            open_bin: PathBuf::from("/usr/bin/open"),
            local_state_path: None,
        },
        gemini_model: "Carbon".to_string(),
        gemini_mode: "auto".to_string(),
        gemini_thinking: Some("auto".to_string()),
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 5,
        poll_interval_ms: 20,
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Notebook,
        stale_archive_days: 0,
    };

    let ok_val = run_jxa_op(&base_cfg(mock_ok), &["poll_turn"])
        .expect("exit 0 with error-12 prose in stdout must succeed");
    assert_eq!(ok_val.get("ok").and_then(|v| v.as_bool()), Some(true));

    let err = run_jxa_op(&base_cfg(mock_fail), &["poll_turn"])
        .expect_err("exit 1 with error-12 must return CHROME_APPLE_EVENTS_JS_DISABLED");
    assert_eq!(err.code, "CHROME_APPLE_EVENTS_JS_DISABLED");
    assert_eq!(err.session_state, WebSessionState::NotStarted);
}

#[test]
fn extract_review_json_isolates_latest_outer_block_against_stale_r1_and_inner_literals() {
    // (1) R1 complete PASS + R2 unclosed start -> None (never return stale R1 PASS)
    let r1_plus_unclosed_r2 = "\
R1 done
<<<REVIEW_JSON_START>>>
{\"decision\":\"PASS\",\"blocking_issues\":0}
<<<REVIEW_JSON_END>>>
R2 streaming...
<<<REVIEW_JSON_START>>>
{\"decision\":\"CHANGES_REQUESTED\"";
    assert_eq!(extract_review_json(r1_plus_unclosed_r2), None);

    // (2) R1 complete PASS + R2 malformed block missing `{` -> returns R2 CHANGES_REQUESTED
    let r1_plus_broken_r2 = "\
R1 done
<<<REVIEW_JSON_START>>>
{\"decision\":\"PASS\"}
<<<REVIEW_JSON_END>>>
R2 done
<<<REVIEW_JSON_START>>>
\"decision\": \"CHANGES_REQUESTED\" }
<<<REVIEW_JSON_END>>>";
    let v2 = extract_review_json(r1_plus_broken_r2).expect("R2 fallback decision");
    assert_eq!(
        v2.get("decision").and_then(|v| v.as_str()),
        Some("CHANGES_REQUESTED")
    );

    // (3) R1 + R2 both complete -> returns R2
    let both_complete = "\
<<<REVIEW_JSON_START>>>
{\"decision\":\"NEEDS_FIX\",\"round\":\"R1\"}
<<<REVIEW_JSON_END>>>
Next turn:
<<<REVIEW_JSON_START>>>
{\"decision\":\"CONVERGED\",\"round\":\"R2\"}
<<<REVIEW_JSON_END>>>";
    let v3 = extract_review_json(both_complete).expect("latest R2 block");
    assert_eq!(
        v3.get("decision").and_then(|v| v.as_str()),
        Some("CONVERGED")
    );
    assert_eq!(v3.get("round").and_then(|v| v.as_str()), Some("R2"));

    // (4) CHX-101 string literal containing <<<REVIEW_JSON_START>>>...<<<REVIEW_JSON_END>>>
    let inner_literals = r#"Review summary:
<<<REVIEW_JSON_START>>>
{
  "decision": "PASS",
  "summary": "Check markers <<<REVIEW_JSON_START>>> and <<<REVIEW_JSON_END>>> inside strings",
  "blocking_issues": 0
}
<<<REVIEW_JSON_END>>>"#;
    let v4 = extract_review_json(inner_literals).expect("outer JSON with inner literal markers");
    assert_eq!(v4.get("decision").and_then(|v| v.as_str()), Some("PASS"));
    assert_eq!(v4.get("blocking_issues").and_then(|v| v.as_u64()), Some(0));
}

#[test]
fn chrome_attachment_verdict_requires_new_named_preview_and_rejects_false_positives() {
    let begin = "// @@AR_ATTACH_VERDICT_BEGIN@@";
    let end = "// @@AR_ATTACH_VERDICT_END@@";
    assert_eq!(
        JXA_DISPATCH_SCRIPT.matches(begin).count(),
        1,
        "must have unique AR_ATTACH_VERDICT_BEGIN anchor"
    );
    assert_eq!(
        JXA_DISPATCH_SCRIPT.matches(end).count(),
        1,
        "must have unique AR_ATTACH_VERDICT_END anchor"
    );
    assert!(
        !JXA_DISPATCH_SCRIPT.contains("chips.length > pre && hasInputFiles")
            && !JXA_DISPATCH_SCRIPT.contains("window.__arPreUploadChips"),
        "legacy count/input.files fallback must be removed"
    );
    assert!(
        JXA_DISPATCH_SCRIPT.contains("arSampleAttachmentPreviews(true)")
            && JXA_DISPATCH_SCRIPT
                .contains("arAttachmentMountVerdict(arSampleAttachmentPreviews(false)"),
        "upload_datatransfer must use unified preview sampler and verdict helper"
    );

    let s = JXA_DISPATCH_SCRIPT.find(begin).unwrap() + begin.len();
    let e = JXA_DISPATCH_SCRIPT.find(end).unwrap();
    let fn_src = &JXA_DISPATCH_SCRIPT[s..e];
    let body = format!(
        r#"(() => {{
{fn_src}
const stdFn = "mochan-skills-CHX-102-R1-bundle.md";
const cases = [
  ["exact_full", stdFn, [{{ isNew: true, preLabel: "", label: "mochan-skills-CHX-102-R1-bundle.md\nMD" }}], false, "yes"],
  ["exact_stem", stdFn, [{{ isNew: true, preLabel: "", label: "close mochan-skills-CHX-102-R1-bundle" }}], false, "yes"],
  ["live_ellipsis", stdFn, [{{ isNew: true, preLabel: "", label: "close mochan-ski...-R1-bundle\nmochan-ski...-R1-bundle\nMD" }}], false, "yes"],
  ["unicode_ellipsis", stdFn, [{{ isNew: true, preLabel: "", label: "移除 mochan-ski…-R1-bundle" }}], false, "yes"],
  ["spinner_blocks", stdFn, [{{ isNew: true, preLabel: "", label: "close mochan-ski...-R1-bundle" }}], true, "uploading"],
  ["old_unchanged", stdFn, [{{ isNew: false, preLabel: "close mochan-ski...-R1-bundle", label: "close mochan-ski...-R1-bundle" }}], false, "no"],
  ["old_renamed", stdFn, [{{ isNew: false, preLabel: "old-task-R1-bundle.md", label: "close mochan-ski...-R1-bundle" }}], false, "yes"],
  ["other_file", stdFn, [{{ isNew: true, preLabel: "", label: "other-proj-CHX-99-R2-bundle.md" }}], false, "no"],
  ["short_head", stdFn, [{{ isNew: true, preLabel: "", label: "moc...-R1-bundle" }}], false, "no"],
  ["short_tail", stdFn, [{{ isNew: true, preLabel: "", label: "mochan-ski...dle" }}], false, "no"],
  ["foreign_full_other_line", stdFn, [{{ isNew: true, preLabel: "", label: "other-file.md\nclose mochan-ski...-R1-bundle" }}], false, "no"],
  ["r2_foreign_full_with_size", stdFn, [{{ isNew: true, preLabel: "", label: "mochan-skills-CHX-999-R1-bundle.md 12 KB\nclose mochan-ski...-R1-bundle" }}], false, "no"],
  ["r2_old_size_change_only", stdFn, [{{ isNew: false, preLabel: "close mochan-ski...-R1-bundle\n11 KB", label: "close mochan-ski...-R1-bundle\n12 KB" }}], false, "no"],
  ["literal_ellipsis_match", "a...b-T1-R1-bundle.md", [{{ isNew: true, preLabel: "", label: "close a...b-T1-R1-bundle" }}], false, "yes"],
  ["literal_ellipsis_mismatch", "a...b-T1-R1-bundle.md", [{{ isNew: true, preLabel: "", label: "a...c-T1-R1-bundle.md" }}], false, "no"]
];
for (const [name, fname, items, spinner, want] of cases) {{
  const got = arAttachmentMountVerdict(items, fname, spinner);
  if (got !== want) throw new Error("FAIL " + name + " got=" + got + " want=" + want);
}}
return "OK:" + cases.length;
}})()"#
    );
    let node_runner = format!("console.log({body});");
    let verify_out = |runner_name: &str, out: std::process::Output| {
        assert!(
            out.status.success(),
            "{runner_name} verdict cases failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("OK:15"),
            "{runner_name} did not emit OK:15; stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    };
    match Command::new("node").args(["-e", &node_runner]).output() {
        Ok(out) => verify_out("node", out),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if cfg!(target_os = "macos") {
                let out = Command::new("/usr/bin/osascript")
                    .args(["-l", "JavaScript", "-e", &body])
                    .output()
                    .expect("execute osascript fallback on macOS");
                verify_out("osascript", out);
            } else if std::env::var_os("GITHUB_ACTIONS").is_some() {
                panic!("node is required in GITHUB_ACTIONS CI for arAttachmentMountVerdict: {err}");
            } else {
                eprintln!(
                    "skipping 15 cases of JS arAttachmentMountVerdict in non-macOS/non-CI sandbox without node"
                );
            }
        }
        Err(err) => panic!("failed to execute node for arAttachmentMountVerdict: {err}"),
    }
}
