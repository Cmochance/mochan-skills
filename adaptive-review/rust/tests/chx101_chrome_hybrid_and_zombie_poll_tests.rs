use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use ar_route::chrome_jxa::resolve_chrome_profile_dir;
use ar_route::chrome_jxa_script::JXA_DISPATCH_SCRIPT;
#[cfg(unix)]
use ar_route::config::{ArchiveFallback, ChromeRuntimePaths, WebConfig};
use ar_route::config::{BrowserDriver, load_web_config};
#[cfg(unix)]
use ar_route::diff::DiffSource;
#[cfg(unix)]
use ar_route::orca_exec::WebSessionState;
#[cfg(unix)]
use ar_route::router::ReviewTier;
#[cfg(unix)]
use ar_route::web_gemini::{
    WebReviewMode, WebReviewRequest, WebWaitRequest, archive_web_session, run_web_review_detailed,
    wait_web_review_detailed,
};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ar-route-chx101-test-{}-{}-{}",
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
fn init_repo_with_standard_diff(repo: &Path) {
    fs::create_dir_all(repo.join("src")).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-m", "init"]);
    run(&["checkout", "-b", "feat/chx101"]);
    let mut body = String::from("pub fn base() -> i32 { 1 }\n");
    for i in 0..55 {
        body.push_str(&format!("pub fn item_{i}() -> i32 {{ {i} }}\n"));
    }
    fs::write(repo.join("src/lib.rs"), body).unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-m", "standard diff"]);
}

fn write_sample_local_state(path: &Path) {
    fs::write(
        path,
        r#"{
  "profile": {
    "info_cache": {
      "Default": {
        "name": "Alpha",
        "user_name": "alpha-dev@example.com",
        "gaia_name": "Alpha Dev"
      },
      "Profile 1": {
        "name": "Beta",
        "user_name": "beta-team@example.com",
        "gaia_name": "Beta Team"
      },
      "Profile 2": {
        "name": "WorkDev",
        "user_name": "reviewer-cn@example.com",
        "gaia_name": "Work Reviewer"
      },
      "Profile 6": {
        "name": "reviewer",
        "user_name": "reviewer-other@example.com",
        "gaia_name": "reviewer"
      }
    }
  }
}"#,
    )
    .unwrap();
}

#[test]
fn chrome_profile_resolver_matches_email_prefix_display_name_and_dir_and_rejects_unknown() {
    let tmp = TempDir::new("profile_res");
    let local_state = tmp.path.join("Local State");
    write_sample_local_state(&local_state);

    // 1) "reviewer-cn" must match Profile 2 (reviewer-cn@example.com), never Profile 6 ("reviewer")
    let p_prefix =
        resolve_chrome_profile_dir(&local_state, "reviewer-cn").expect("resolve reviewer-cn");
    assert_eq!(p_prefix.directory, "Profile 2");
    assert_eq!(p_prefix.email.as_deref(), Some("reviewer-cn@example.com"));

    // 2) Exact directory name "Profile 2" and display name "WorkDev"
    let p_dir = resolve_chrome_profile_dir(&local_state, "Profile 2").expect("resolve Profile 2");
    assert_eq!(p_dir.directory, "Profile 2");
    let p_disp = resolve_chrome_profile_dir(&local_state, "workdev").expect("resolve WorkDev");
    assert_eq!(p_disp.directory, "Profile 2");

    // 3) Unknown profile rejected with clear error
    let err = resolve_chrome_profile_dir(&local_state, "ghost-profile").unwrap_err();
    assert!(
        err.contains("ghost-profile") && err.contains("Profile 2"),
        "unexpected error: {err}"
    );

    // 4) Config loader parses chrome_profile + driver=chrome
    let cfg_path = tmp.path.join("config.local.json");
    fs::write(
        &cfg_path,
        format!(
            r#"{{"drive_root":"{}","driver":"chrome","chrome_profile":"reviewer-cn"}}"#,
            tmp.path.join("drive").display()
        ),
    )
    .unwrap();
    let cfg = load_web_config(Some(&cfg_path)).expect("load chrome config");
    assert_eq!(cfg.driver, BrowserDriver::Chrome);
    assert_eq!(cfg.chrome_profile.as_deref(), Some("reviewer-cn"));

    // 5) Static JXA script hardening invariants (M1, M3, M4, M6):
    assert!(
        !JXA_DISPATCH_SCRIPT.contains("|| {}).getAttribute"),
        "M6: JXA script must never call .getAttribute on plain fallback object {{}}"
    );
    assert!(
        JXA_DISPATCH_SCRIPT.contains("hasHttpsHost(u, \"gemini.google.com\")")
            && !JXA_DISPATCH_SCRIPT.contains("u.startsWith(\"https://gemini.google.com\")"),
        "M3: JXA script must enforce strict HTTPS origin boundary"
    );
    assert!(
        JXA_DISPATCH_SCRIPT.contains("threadAnchors.length > 1"),
        "M1: archive_thread must stop climbing before shared multi-thread sidebar container"
    );
    assert!(
        !JXA_DISPATCH_SCRIPT.contains("document.body.innerText) || '').includes(pfx)"),
        "M4: upload_datatransfer must never scan document.body.innerText for 10-char prefix"
    );
    assert!(
        JXA_DISPATCH_SCRIPT.contains("preIdsCsv !== \"__LIST_FAILED__\" && !preSet.has(winIdStr)"),
        "R2-F1: 0-window cold launch (empty preIdsCsv) must still classify newly opened window as isNewWin"
    );
}

#[cfg(unix)]
#[test]
fn chrome_driver_blocks_on_apple_events_js_disabled_error_12_without_silent_fallback() {
    let tmp = TempDir::new("err12");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    init_repo_with_standard_diff(&repo);
    let local_state = tmp.path.join("Local State");
    write_sample_local_state(&local_state);

    let mock_osa = tmp.path.join("mock-osa-err12.sh");
    fs::write(
        &mock_osa,
        r#"#!/bin/sh
echo "execution error: Google Chrome got an error: 通过 AppleScript 执行 JavaScript 的功能已关闭。要开启此功能，请在菜单栏中依次转到“查看”>“开发者”>“允许 Apple 事件中的 JavaScript”。 (12)" >&2
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_osa, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_open = tmp.path.join("mock-open.sh");
    fs::write(&mock_open, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&mock_open, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_orca = tmp.path.join("mock-orca.sh");
    fs::write(
        &mock_orca,
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"result\":{}}'\n",
    )
    .unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = WebConfig {
        drive_root: drive,
        state_dir: state,
        skill_src_dir: None,
        orca_bin: mock_orca,
        driver: BrowserDriver::Chrome,
        chrome_profile: Some("reviewer-cn".to_string()),
        chrome_runtime: ChromeRuntimePaths {
            osascript_bin: mock_osa,
            open_bin: mock_open,
            local_state_path: Some(local_state),
        },
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: Some("medium".to_string()),
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 5,
        poll_interval_ms: 20,
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Delete,
        stale_archive_days: 3,
    };

    let req = WebReviewRequest {
        repo,
        source: DiffSource::Range("main...HEAD".to_string()),
        project: "mochan-skills".to_string(),
        task: "CHX-101E12".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        force_web: false,
        allow_local_fallback: false,
    };

    let err = run_web_review_detailed(&cfg, &req).expect_err("must block on AppleEvents JS err 12");
    assert_eq!(err.exit_code, 4);
    assert_eq!(
        err.error_code.as_deref(),
        Some("CHROME_APPLE_EVENTS_JS_DISABLED")
    );
    assert_eq!(err.session_state, Some(WebSessionState::NotStarted));
    assert!(err.requires_main_session_confirmation);
}

#[cfg(unix)]
#[test]
fn chrome_hybrid_r1_opens_profile_window_uploads_datatransfer_clicks_send_via_orca_computer_and_reuses_r2_and_archives()
 {
    let tmp = TempDir::new("chrome_e2e");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    init_repo_with_standard_diff(&repo);
    let local_state = tmp.path.join("Local State");
    write_sample_local_state(&local_state);

    let open_log = tmp.path.join("open.log");
    let osa_log = tmp.path.join("osa.log");
    let orca_log = tmp.path.join("orca.log");
    let win_open_flag = tmp.path.join("win.opened");
    let title_tag_file = tmp.path.join("title.tag");
    let sent_count_file = tmp.path.join("sent.cnt");
    let list_win_cnt = tmp.path.join("listwin.cnt");

    let mock_open = tmp.path.join("mock-open.sh");
    fs::write(
        &mock_open,
        r#"#!/bin/sh
echo "$@" >> "__OPEN_LOG__"
echo "1" > "__WIN_OPEN__"
exit 0
"#
        .replace("__OPEN_LOG__", &open_log.display().to_string())
        .replace("__WIN_OPEN__", &win_open_flag.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&mock_open, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_osa = tmp.path.join("mock-osa.sh");
    fs::write(
        &mock_osa,
        r###"#!/bin/sh
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--" ]; then
    shift
    break
  fi
  shift
done
op="$1"
echo "$op|$2|$3|$4|$5" >> "__OSA_LOG__"
case "$op" in
  preflight)
    printf '%s\n' '{"ok":true}'
    ;;
  list_win_ids)
    printf '%s\n' '{"ok":true,"winIds":["43132"]}'
    ;;
  discover_or_verify)
    if [ -f "__WIN_OPEN__" ]; then
      printf '%s\n' '{"ok":true,"found":true,"winId":"666919229","tabId":"666919230","url":"https://gemini.google.com/app","email":"reviewer-cn@example.com"}'
    else
      printf '%s\n' '{"ok":true,"found":false}'
    fi
    ;;
  tag_title)
    printf '%s' "$4" > "__TAG_FILE__"
    printf '%s\n' '{"ok":true}'
    ;;
  untag_title)
    rm -f "__TAG_FILE__"
    printf '%s\n' '{"ok":true}'
    ;;
  goto_url)
    printf '%s\n' '{"ok":true,"url":"'"$4"'"}'
    ;;
  prepare_chat)
    printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/app","picker":"打开模式选择器，当前模式为“Carbon 中”"}'
    ;;
  baseline)
    sent=$(cat "__SENT_CNT__" 2>/dev/null || echo 0)
    printf '%s\n' '{"ok":true,"baselineCount":'"$sent"',"lastText":"prev"}'
    ;;
  upload_datatransfer)
    if [ ! -f "$4" ]; then
      printf '%s\n' '{"ok":false,"error":"missing_bundle"}'
      exit 1
    fi
    printf '%s\n' '{"ok":true,"attached":true}'
    ;;
  insert_prompt)
    printf '%s\n' '{"ok":true,"hasChip":true,"queryCountBefore":0}'
    ;;
  verify_sent)
    sent=$(cat "__SENT_CNT__" 2>/dev/null || echo 0)
    if [ "$sent" -gt 0 ]; then
      printf '%s\n' '{"ok":true,"submitted":true}'
    else
      printf '%s\n' '{"ok":true,"submitted":false}'
    fi
    ;;
  poll_turn)
    printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":160,"thinkingLen":0,"progressLen":160,"authBlocked":false,"url":"https://gemini.google.com/app/21418d350d0c123c","text":"Report ok\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}'
    ;;
  archive_thread)
    printf '%s\n' '{"ok":true,"action":"deleted"}'
    ;;
  *)
    printf '%s\n' '{"ok":true}'
    ;;
esac
"###
        .replace("__OSA_LOG__", &osa_log.display().to_string())
        .replace("__WIN_OPEN__", &win_open_flag.display().to_string())
        .replace("__TAG_FILE__", &title_tag_file.display().to_string())
        .replace("__SENT_CNT__", &sent_count_file.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&mock_osa, fs::Permissions::from_mode(0o755)).unwrap();

    // M9: First `list-windows` simulates Blink -> WindowServer lag (stale title without tag),
    // second `list-windows` reflects the tagged title -> verifies retry succeeds!
    let mock_orca = tmp.path.join("mock-orca.sh");
    fs::write(
        &mock_orca,
        r###"#!/bin/sh
echo "$@" >> "__ORCA_LOG__"
if [ "$1" = "computer" ]; then
  sub="$2"
  case "$sub" in
    list-windows)
      lc=$(cat "__LW_CNT__" 2>/dev/null || echo 0)
      lc=$((lc + 1))
      echo "$lc" > "__LW_CNT__"
      tag=$(cat "__TAG_FILE__" 2>/dev/null || echo "")
      if [ "$lc" -eq 1 ]; then
        printf '%s\n' '{"ok":true,"result":{"windows":[{"id":60356,"title":"Google Gemini - Google Chrome","isMinimized":false,"isOffscreen":false}]}}'
      else
        printf '%s\n' '{"ok":true,"result":{"windows":[{"id":43132,"title":"Other Window","isMinimized":false,"isOffscreen":false},{"id":60356,"title":"'"$tag"' Google Gemini - Google Chrome - WorkDev","isMinimized":false,"isOffscreen":false}]}}'
      fi
      ;;
    get-app-state)
      printf '%s\n' '{"ok":true,"result":{"snapshot":{"disabledElementIndexes":[3,4],"treeText":"0 standard window Google Gemini\n\t201 text entry area 为 Gemini 输入提示\n\t225 button 发送"}}}'
      ;;
    click)
      n=$(cat "__SENT_CNT__" 2>/dev/null || echo 0)
      echo $((n + 1)) > "__SENT_CNT__"
      printf '%s\n' '{"ok":true,"result":{"action":{"delivery":"background","verification":"verified"}}}'
      ;;
    *)
      printf '%s\n' '{"ok":true,"result":{}}'
      ;;
  esac
else
  printf '%s\n' '{"ok":true,"result":{}}'
fi
"###
        .replace("__ORCA_LOG__", &orca_log.display().to_string())
        .replace("__TAG_FILE__", &title_tag_file.display().to_string())
        .replace("__SENT_CNT__", &sent_count_file.display().to_string())
        .replace("__LW_CNT__", &list_win_cnt.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = WebConfig {
        drive_root: drive,
        state_dir: state.clone(),
        skill_src_dir: None,
        orca_bin: mock_orca,
        driver: BrowserDriver::Chrome,
        chrome_profile: Some("reviewer-cn".to_string()),
        chrome_runtime: ChromeRuntimePaths {
            osascript_bin: mock_osa,
            open_bin: mock_open,
            local_state_path: Some(local_state),
        },
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: Some("medium".to_string()),
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 5,
        poll_interval_ms: 20,
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Delete,
        stale_archive_days: 3,
    };

    let r1_req = WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::Range("main...HEAD".to_string()),
        project: "mochan-skills".to_string(),
        task: "CHX-101R1".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        force_web: false,
        allow_local_fallback: false,
    };
    let r1_out = run_web_review_detailed(&cfg, &r1_req).expect("Chrome hybrid R1 must succeed");
    assert_eq!(r1_out.mode, WebReviewMode::WebCompleted);
    assert_eq!(r1_out.review_decision.as_deref(), Some("PASS"));
    assert_eq!(
        r1_out.session_url.as_deref(),
        Some("https://gemini.google.com/app/21418d350d0c123c")
    );

    let open_calls = fs::read_to_string(&open_log).unwrap();
    assert!(
        open_calls.contains("-g") && open_calls.contains("--profile-directory=Profile 2"),
        "must launch Profile 2 in background with -g; got:\n{open_calls}"
    );
    let orca_calls = fs::read_to_string(&orca_log).unwrap();
    assert!(
        orca_calls.contains("computer click")
            && orca_calls.contains("--window-id 60356")
            && orca_calls.contains("--element-index 225"),
        "must click Send via orca computer on correlated CGWindowID 60356 after retry; got:\n{orca_calls}"
    );
    assert!(
        !orca_calls.contains("--restore-window"),
        "must NEVER pass --restore-window and steal foreground focus; got:\n{orca_calls}"
    );

    let open_lines_after_r1 = open_calls.lines().count();
    let r2_req = WebReviewRequest {
        round: "R2".to_string(),
        ..r1_req.clone()
    };
    let r2_out = run_web_review_detailed(&cfg, &r2_req).expect("Chrome hybrid R2 must reuse tab");
    assert_eq!(r2_out.mode, WebReviewMode::WebCompleted);
    assert_eq!(
        fs::read_to_string(&open_log).unwrap().lines().count(),
        open_lines_after_r1,
        "R2 must reuse dedicated Chrome tab without spawning another window"
    );

    let arch =
        archive_web_session(&cfg, "mochan-skills", "CHX-101R1").expect("Chrome archive session");
    assert_eq!(arch.action, "deleted");
}

#[cfg(unix)]
#[test]
fn chrome_web_wait_reattaches_to_inflight_chrome_session_and_harvests() {
    let tmp = TempDir::new("chrome_wait");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    fs::create_dir_all(&state).unwrap();
    let local_state = tmp.path.join("Local State");
    write_sample_local_state(&local_state);

    fs::write(
        state.join("mochan-skills-CHX-101W.state.json"),
        r#"{
  "project": "mochan-skills",
  "task": "CHX-101W",
  "session_url": "https://gemini.google.com/app/chrome-inflight-99",
  "thread_tag": "[Review:mochan-skills:CHX-101W]",
  "browser_page_id": "chrome:666919229:666919230",
  "last_round": "R1",
  "updated_at_epoch_secs": 1000,
  "archived": false,
  "in_progress": true,
  "last_round_succeeded": false,
  "baseline_count": 0,
  "baseline_last_text": "",
  "tier": "thorough"
}"#,
    )
    .unwrap();

    let step_file = tmp.path.join("poll.step");
    let mock_osa = tmp.path.join("mock-osa-wait.sh");
    fs::write(
        &mock_osa,
        r###"#!/bin/sh
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--" ]; then shift; break; fi
  shift
done
op="$1"
case "$op" in
  preflight)
    printf '%s\n' '{"ok":true}'
    ;;
  discover_or_verify)
    printf '%s\n' '{"ok":true,"found":true,"winId":"666919229","tabId":"666919230","url":"https://gemini.google.com/app/chrome-inflight-99","email":"reviewer-cn@example.com"}'
    ;;
  poll_turn)
    n=$(cat "__STEP__" 2>/dev/null || echo 0)
    n=$((n + 1))
    echo "$n" > "__STEP__"
    if [ "$n" -lt 2 ]; then
      printf '%s\n' '{"ready":false,"isGenerating":true,"hasStopOrAnswerBtn":true,"domBusy":true,"isNewTurn":true,"uiError":"","textLen":0,"thinkingLen":180,"progressLen":180,"authBlocked":false,"url":"https://gemini.google.com/app/chrome-inflight-99","text":""}'
    else
      printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"isNewTurn":true,"uiError":"","textLen":320,"thinkingLen":180,"progressLen":500,"authBlocked":false,"url":"https://gemini.google.com/app/chrome-inflight-99","text":"Done\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\"}\n<<<REVIEW_JSON_END>>>"}'
    fi
    ;;
  *)
    printf '%s\n' '{"ok":true}'
    ;;
esac
"###
        .replace("__STEP__", &step_file.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&mock_osa, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_open = tmp.path.join("mock-open.sh");
    fs::write(&mock_open, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&mock_open, fs::Permissions::from_mode(0o755)).unwrap();
    let mock_orca = tmp.path.join("mock-orca.sh");
    fs::write(
        &mock_orca,
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"result\":{}}'\n",
    )
    .unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = WebConfig {
        drive_root: drive,
        state_dir: state,
        skill_src_dir: None,
        orca_bin: mock_orca,
        driver: BrowserDriver::Chrome,
        chrome_profile: Some("reviewer-cn".to_string()),
        chrome_runtime: ChromeRuntimePaths {
            osascript_bin: mock_osa,
            open_bin: mock_open,
            local_state_path: Some(local_state),
        },
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: Some("medium".to_string()),
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 5,
        poll_interval_ms: 20,
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Delete,
        stale_archive_days: 3,
    };

    let out = wait_web_review_detailed(
        &cfg,
        &WebWaitRequest {
            project: "mochan-skills".to_string(),
            task: "CHX-101W".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: false,
        },
    )
    .expect("web-wait must attach to Chrome session and harvest");
    assert_eq!(out.mode, WebReviewMode::WebCompleted);
    assert_eq!(out.review_decision.as_deref(), Some("CONVERGED"));
    assert_eq!(out.tier, ReviewTier::Thorough);
}

#[cfg(unix)]
#[test]
fn zombie_aria_busy_without_stop_button_breaks_out_with_failed_verified_while_active_stop_button_stays_running()
 {
    let tmp = TempDir::new("zombie_poll");
    let state = tmp.path.join("state");
    let drive = tmp.path.join("drive");
    fs::create_dir_all(&state).unwrap();

    let poll_js = ar_route::orca_poll::build_poll_turn_js(
        &ar_route::orca_poll::ResponseBaseline {
            count: 0,
            last_text: String::new(),
        },
        0,
    );
    assert!(
        poll_js.contains("hasFinishedControls")
            && poll_js.contains("hasStopOrAnswerBtn")
            && poll_js.contains("hasMarkers"),
        "build_poll_turn_js must expose hasFinishedControls, hasStopOrAnswerBtn & hasMarkers"
    );

    // Case 1: Orphan `domBusy: true` with `hasStopOrAnswerBtn: false` and 0 progress growth -> FailedVerified (exit 4)
    fs::write(
        state.join("mochan-agent-CHX-97Z.state.json"),
        r#"{
  "project": "mochan-agent",
  "task": "CHX-97Z",
  "session_url": "https://gemini.google.com/app/9ccffca8482fd895",
  "thread_tag": "[Review:mochan-agent:CHX-97Z]",
  "browser_page_id": "p-zombie",
  "last_round": "R1",
  "updated_at_epoch_secs": 1000,
  "archived": false,
  "in_progress": true,
  "last_round_succeeded": false,
  "baseline_count": 0,
  "baseline_last_text": "",
  "tier": "thorough"
}"#,
    )
    .unwrap();

    let mock_zombie = tmp.path.join("mock-zombie.sh");
    fs::write(
        &mock_zombie,
        r###"#!/bin/sh
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-zombie","url":"https://gemini.google.com/app/9ccffca8482fd895","title":"Gemini"}]}}'
    ;;
  eval)
    printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":true,"hasStopOrAnswerBtn":false,"domBusy":true,"hasMarkers":false,"isNewTurn":true,"uiError":"","textLen":95,"thinkingLen":0,"progressLen":95,"authBlocked":false,"url":"https://gemini.google.com/app/9ccffca8482fd895","text":""}}}'
    ;;
  *)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
esac
"###,
    )
    .unwrap();
    fs::set_permissions(&mock_zombie, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_zombie = WebConfig {
        drive_root: drive,
        state_dir: state.clone(),
        skill_src_dir: None,
        orca_bin: mock_zombie,
        driver: BrowserDriver::OrcaBrowser,
        chrome_profile: None,
        chrome_runtime: Default::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: Some("medium".to_string()),
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 2,
        poll_interval_ms: 25,
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Delete,
        stale_archive_days: 3,
    };

    let z_err = wait_web_review_detailed(
        &cfg_zombie,
        &WebWaitRequest {
            project: "mochan-agent".to_string(),
            task: "CHX-97Z".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: false,
        },
    )
    .expect_err("stagnant zombie aria-busy without stop button must break out");
    assert_eq!(z_err.exit_code, 4);
    assert_eq!(
        z_err.error_code.as_deref(),
        Some("WEB_SESSION_STOPPED_WITHOUT_OUTPUT")
    );
    assert_eq!(z_err.session_state, Some(WebSessionState::FailedVerified));
    assert!(z_err.requires_main_session_confirmation);

    // Case 2 (M7): Orphan `domBusy: true` with `hasStopOrAnswerBtn: false` AFTER Gemini already output
    // `<<<REVIEW_JSON_START>>>...<<<REVIEW_JSON_END>>>` (`hasMarkers: true`) MUST rescue and harvest Ready!
    fs::write(
        state.join("mochan-agent-CHX-97RESCUE.state.json"),
        r#"{
  "project": "mochan-agent",
  "task": "CHX-97RESCUE",
  "session_url": "https://gemini.google.com/app/9ccffca8482fd895",
  "thread_tag": "[Review:mochan-agent:CHX-97RESCUE]",
  "browser_page_id": "p-rescue",
  "last_round": "R1",
  "updated_at_epoch_secs": 1000,
  "archived": false,
  "in_progress": true,
  "last_round_succeeded": false,
  "baseline_count": 0,
  "baseline_last_text": "",
  "tier": "standard"
}"#,
    )
    .unwrap();

    let mock_rescue = tmp.path.join("mock-rescue.sh");
    fs::write(
        &mock_rescue,
        r###"#!/bin/sh
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-rescue","url":"https://gemini.google.com/app/9ccffca8482fd895","title":"Gemini"}]}}'
    ;;
  eval)
    printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":true,"hasStopOrAnswerBtn":false,"domBusy":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":180,"thinkingLen":0,"progressLen":180,"authBlocked":false,"url":"https://gemini.google.com/app/9ccffca8482fd895","text":"Rescued review\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}}}'
    ;;
  *)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
esac
"###,
    )
    .unwrap();
    fs::set_permissions(&mock_rescue, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_rescue = WebConfig {
        orca_bin: mock_rescue,
        ..cfg_zombie.clone()
    };
    let rescued = wait_web_review_detailed(
        &cfg_rescue,
        &WebWaitRequest {
            project: "mochan-agent".to_string(),
            task: "CHX-97RESCUE".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: false,
        },
    )
    .expect("M7: completed review with orphan aria-busy must be rescued");
    assert_eq!(rescued.mode, WebReviewMode::WebCompleted);
    assert_eq!(rescued.review_decision.as_deref(), Some("PASS"));

    // Case 3: Counter-test — active `hasStopOrAnswerBtn: true` must stay `StillRunning` (exit 5)
    fs::write(
        state.join("mochan-agent-CHX-97LIVE.state.json"),
        r#"{
  "project": "mochan-agent",
  "task": "CHX-97LIVE",
  "session_url": "https://gemini.google.com/app/live-thinking-1",
  "thread_tag": "[Review:mochan-agent:CHX-97LIVE]",
  "browser_page_id": "p-live",
  "last_round": "R1",
  "updated_at_epoch_secs": 1000,
  "archived": false,
  "in_progress": true,
  "last_round_succeeded": false,
  "baseline_count": 0,
  "baseline_last_text": "",
  "tier": "thorough"
}"#,
    )
    .unwrap();

    let mock_live = tmp.path.join("mock-live.sh");
    fs::write(
        &mock_live,
        r###"#!/bin/sh
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-live","url":"https://gemini.google.com/app/live-thinking-1","title":"Gemini"}]}}'
    ;;
  eval)
    printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":true,"hasStopOrAnswerBtn":true,"domBusy":true,"hasMarkers":false,"isNewTurn":true,"uiError":"","textLen":0,"thinkingLen":80,"progressLen":80,"authBlocked":false,"url":"https://gemini.google.com/app/live-thinking-1","text":""}}}'
    ;;
  *)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
esac
"###,
    )
    .unwrap();
    fs::set_permissions(&mock_live, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_live = WebConfig {
        orca_bin: mock_live,
        task_timeout_secs: 1,
        ..cfg_zombie
    };

    let live_err = wait_web_review_detailed(
        &cfg_live,
        &WebWaitRequest {
            project: "mochan-agent".to_string(),
            task: "CHX-97LIVE".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: false,
        },
    )
    .expect_err("genuinely running turn must time out with StillRunning (exit 5)");
    assert_eq!(live_err.exit_code, 5);
    assert_eq!(
        live_err.error_code.as_deref(),
        Some("WEB_SESSION_STILL_RUNNING")
    );
    assert_eq!(live_err.session_state, Some(WebSessionState::StillRunning));
}

#[cfg(unix)]
#[test]
fn r1_review_regressions_empty_insert_send_verify_auth_reentry_and_cross_driver_routing() {
    let tmp = TempDir::new("r1_m3_m5_m8");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    fs::create_dir_all(&state).unwrap();
    init_repo_with_standard_diff(&repo);
    let local_state = tmp.path.join("Local State");
    write_sample_local_state(&local_state);

    let mode_file = tmp.path.join("osa.mode");
    let goto_log = tmp.path.join("goto.log");
    let mock_osa = tmp.path.join("mock-osa-reg.sh");
    fs::write(
        &mock_osa,
        r###"#!/bin/sh
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--" ]; then shift; break; fi
  shift
done
op="$1"
mode=$(cat "__MODE__" 2>/dev/null || echo "empty_insert")
case "$op" in
  preflight|list_win_ids)
    printf '%s\n' '{"ok":true,"winIds":[]}'
    ;;
  discover_or_verify)
    printf '%s\n' '{"ok":true,"found":true,"winId":"777","tabId":"888","url":"https://gemini.google.com/app/r1-keep-slug","email":"reviewer-cn@example.com"}'
    ;;
  goto_url)
    echo "$4" >> "__GOTO_LOG__"
    printf '%s\n' '{"ok":true,"url":"'"$4"'"}'
    ;;
  prepare_chat|baseline|tag_title|untag_title)
    printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/app","baselineCount":0,"lastText":""}'
    ;;
  upload_datatransfer)
    printf '%s\n' '{"ok":true,"attached":true}'
    ;;
  insert_prompt)
    if [ "$mode" = "empty_insert" ]; then
      printf '%s\n' '{"ok":false,"error":"composer_empty_after_insert"}'
    else
      printf '%s\n' '{"ok":true,"hasChip":true,"queryCountBefore":0}'
    fi
    ;;
  click_send_fallback)
    printf '%s\n' '{"ok":true,"clicked":true}'
    ;;
  verify_sent)
    if [ "$mode" = "send_ignored" ]; then
      printf '%s\n' '{"ok":true,"submitted":false}'
    else
      printf '%s\n' '{"ok":true,"submitted":true}'
    fi
    ;;
  poll_turn)
    cur_url=$(tail -n 1 "__GOTO_LOG__" 2>/dev/null | grep . || echo "https://gemini.google.com/app/r1-keep-slug")
    if [ "$mode" = "inflight_auth" ]; then
      printf '%s\n' '{"ready":false,"isGenerating":false,"authBlocked":true,"url":"'"$cur_url"'","text":""}'
    else
      printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":120,"thinkingLen":0,"progressLen":120,"authBlocked":false,"url":"'"$cur_url"'","text":"ok\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}'
    fi
    ;;
  *)
    printf '%s\n' '{"ok":true}'
    ;;
esac
"###
        .replace("__MODE__", &mode_file.display().to_string())
        .replace("__GOTO_LOG__", &goto_log.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&mock_osa, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_open = tmp.path.join("mock-open.sh");
    fs::write(&mock_open, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&mock_open, fs::Permissions::from_mode(0o755)).unwrap();

    // Orca mock: handles `orca tab` + `orca eval` for legacy OrcaBrowser session (M8) while returning empty windows for `computer`
    let mock_orca = tmp.path.join("mock-orca-reg.sh");
    fs::write(
        &mock_orca,
        r###"#!/bin/sh
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-orca-legacy","url":"https://gemini.google.com/app/legacy-orca-thread","title":"Gemini"}]}}'
    ;;
  eval)
    printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"isGenerating":false,"isNewTurn":true,"textLen":150,"thinkingLen":0,"authBlocked":false,"url":"https://gemini.google.com/app/legacy-orca-thread","text":"orca ok\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\"}\n<<<REVIEW_JSON_END>>>"}}}'
    ;;
  computer)
    printf '%s\n' '{"ok":true,"result":{"windows":[]}}'
    ;;
  *)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
esac
"###,
    )
    .unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = WebConfig {
        drive_root: drive,
        state_dir: state.clone(),
        skill_src_dir: None,
        orca_bin: mock_orca,
        driver: BrowserDriver::Chrome,
        chrome_profile: Some("reviewer-cn".to_string()),
        chrome_runtime: ChromeRuntimePaths {
            osascript_bin: mock_osa,
            open_bin: mock_open,
            local_state_path: Some(local_state),
        },
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: Some("medium".to_string()),
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 2,
        poll_interval_ms: 20,
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Delete,
        stale_archive_days: 3,
    };

    // 1) M5a: Empty composer after insert must fail fast with CHROME_PROMPT_INSERT_FAILED + session metadata
    fs::write(&mode_file, "empty_insert").unwrap();
    let req1 = WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::Range("main...HEAD".to_string()),
        project: "mochan-skills".to_string(),
        task: "CHX-101M5A".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        force_web: false,
        allow_local_fallback: false,
    };
    let e_ins = run_web_review_detailed(&cfg, &req1).expect_err("empty insert must fail fast");
    assert_eq!(
        e_ins.error_code.as_deref(),
        Some("CHROME_PROMPT_INSERT_FAILED")
    );
    assert_eq!(e_ins.browser_page_id.as_deref(), Some("chrome:777:888"));

    // 2) M5b: `click_send_fallback` returning `clicked: true` while `verify_sent` stays `false`
    // must NOT short-circuit `||`; must fail with CHROME_SEND_CLICK_FAILED!
    fs::write(&mode_file, "send_ignored").unwrap();
    let req2 = WebReviewRequest {
        task: "CHX-101M5B".to_string(),
        ..req1.clone()
    };
    let e_send =
        run_web_review_detailed(&cfg, &req2).expect_err("unverified fallback send must fail");
    assert_eq!(
        e_send.error_code.as_deref(),
        Some("CHROME_SEND_CLICK_FAILED")
    );
    assert_eq!(e_send.session_state, Some(WebSessionState::FailedVerified));

    // 3) M3: In-flight re-entry encountering `AuthBlocked` (in-page captcha) must immediately return WEB_AUTH_OR_CAPTCHA!
    fs::write(
        state.join("mochan-skills-CHX-101AUTH.state.json"),
        r#"{
  "project": "mochan-skills",
  "task": "CHX-101AUTH",
  "session_url": "https://gemini.google.com/app/r1-keep-slug",
  "thread_tag": "[Review:mochan-skills:CHX-101AUTH]",
  "browser_page_id": "chrome:777:888",
  "last_round": "R1",
  "updated_at_epoch_secs": 1000,
  "archived": false,
  "in_progress": true,
  "last_round_succeeded": false,
  "baseline_count": 0,
  "baseline_last_text": "",
  "tier": "standard"
}"#,
    )
    .unwrap();
    fs::write(&mode_file, "inflight_auth").unwrap();
    let req_auth = WebReviewRequest {
        task: "CHX-101AUTH".to_string(),
        ..req1.clone()
    };
    let e_auth =
        run_web_review_detailed(&cfg, &req_auth).expect_err("in-flight captcha must abort");
    assert_eq!(e_auth.error_code.as_deref(), Some("WEB_AUTH_OR_CAPTCHA"));
    assert_eq!(e_auth.session_state, Some(WebSessionState::AuthBlocked));

    // 4) M8a: Legacy OrcaBrowser session (`browser_page_id: "p-orca-legacy"`) routes `web-wait`
    // to OrcaBrowser even after `cfg.driver` switched to `BrowserDriver::Chrome`!
    fs::write(
        state.join("mochan-skills-CHX-101LEGACY.state.json"),
        r#"{
  "project": "mochan-skills",
  "task": "CHX-101LEGACY",
  "session_url": "https://gemini.google.com/app/legacy-orca-thread",
  "thread_tag": "[Review:mochan-skills:CHX-101LEGACY]",
  "browser_page_id": "p-orca-legacy",
  "last_round": "R1",
  "updated_at_epoch_secs": 1000,
  "archived": false,
  "in_progress": true,
  "last_round_succeeded": false,
  "baseline_count": 0,
  "baseline_last_text": "",
  "tier": "standard"
}"#,
    )
    .unwrap();
    let legacy_out = wait_web_review_detailed(
        &cfg,
        &WebWaitRequest {
            project: "mochan-skills".to_string(),
            task: "CHX-101LEGACY".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: false,
        },
    )
    .expect("M8a: legacy OrcaBrowser session must still harvest via OrcaBrowser");
    assert_eq!(legacy_out.review_decision.as_deref(), Some("CONVERGED"));

    // 5) M8b: Retrying R2 after a failed R2 attempt (`last_round: "R2", last_round_succeeded: false`)
    // preserves R1's `session_url` (`https://gemini.google.com/app/preserved-r1-slug`)!
    fs::write(
        state.join("mochan-skills-CHX-101R2RETRY.state.json"),
        r#"{
  "project": "mochan-skills",
  "task": "CHX-101R2RETRY",
  "session_url": "https://gemini.google.com/app/preserved-r1-slug",
  "thread_tag": "[Review:mochan-skills:CHX-101R2RETRY]",
  "browser_page_id": "chrome:777:888",
  "last_round": "R2",
  "updated_at_epoch_secs": 1000,
  "archived": false,
  "in_progress": false,
  "last_round_succeeded": false,
  "baseline_count": 1,
  "baseline_last_text": "r1",
  "tier": "standard"
}"#,
    )
    .unwrap();
    fs::write(&mode_file, "ok").unwrap();
    let r2_retry_req = WebReviewRequest {
        task: "CHX-101R2RETRY".to_string(),
        round: "R2".to_string(),
        ..req1
    };
    let r2_retry_out =
        run_web_review_detailed(&cfg, &r2_retry_req).expect("M8b: R2 retry must succeed");
    assert_eq!(r2_retry_out.mode, WebReviewMode::WebCompleted);
    let goto_logged = fs::read_to_string(&goto_log).unwrap();
    assert!(
        goto_logged.contains("https://gemini.google.com/app/preserved-r1-slug"),
        "M8b: R2 retry must navigate to preserved R1 session_url; got:\n{goto_logged}"
    );
}
