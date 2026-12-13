use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use ar_route::config::{ArchiveFallback, BrowserDriver, WebConfig, load_web_config};
use ar_route::diff::DiffSource;
use ar_route::router::ReviewTier;
use ar_route::web_gemini::{
    WebReviewMode, WebReviewRequest, WebWaitRequest, run_web_review, wait_web_review,
};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ar-route-chx96-test-{}-{}-{}",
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
    run(&["checkout", "-b", "feat/chx96"]);
    let mut body = String::from("pub fn base() -> i32 { 1 }\n");
    for i in 0..55 {
        body.push_str(&format!("pub fn item_{i}() -> i32 {{ {i} }}\n"));
    }
    fs::write(repo.join("src/lib.rs"), body).unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-m", "standard diff"]);
}

#[test]
fn defaults_use_carbon_medium_no_silent_fallback_and_tier_auto_mapping() {
    let tmp = TempDir::new("cfg96");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    let cfg_path = tmp.path.join("config.local.json");
    fs::write(
        &cfg_path,
        format!(
            r#"{{"drive_root":"{}","state_dir":"{}"}}"#,
            drive.display(),
            state.display()
        ),
    )
    .unwrap();

    let cfg = load_web_config(Some(&cfg_path)).expect("load default config");
    assert_eq!(cfg.gemini_model, "Carbon");
    assert_eq!(cfg.gemini_mode, "auto");
    assert_eq!(cfg.gemini_thinking.as_deref(), Some("auto"));
    assert!(!cfg.fallback_on_web_error);
    assert_eq!(cfg.task_timeout_secs, 3600);
    assert_eq!(cfg.poll_interval_ms, 1000);
    assert_eq!(
        cfg.resolve_thinking_for_tier(ReviewTier::Standard).unwrap(),
        Some("medium")
    );
    assert_eq!(
        cfg.resolve_thinking_for_tier(ReviewTier::Thorough).unwrap(),
        Some("high")
    );

    // Explicit "Chat" + "auto" maps Standard -> medium, Thorough -> high for Carbon
    let auto_path = tmp.path.join("auto.json");
    fs::write(
        &auto_path,
        format!(
            r#"{{"drive_root":"{}","gemini_model":"Gemini 4 Carbon","gemini_mode":"Chat","gemini_thinking":"auto","task_timeout_secs":0}}"#,
            drive.display()
        ),
    )
    .unwrap();
    let auto_cfg = load_web_config(Some(&auto_path)).expect("load auto config");
    assert_eq!(auto_cfg.task_timeout_secs, 0);
    assert_eq!(
        auto_cfg
            .resolve_thinking_for_tier(ReviewTier::Standard)
            .unwrap(),
        Some("medium")
    );
    assert_eq!(
        auto_cfg
            .resolve_thinking_for_tier(ReviewTier::Thorough)
            .unwrap(),
        Some("high")
    );

    // Explicit per-tier map overrides in Chat mode (R1 forbids low; auto mode also stays Chat)
    let by_tier_path = tmp.path.join("by_tier.json");
    fs::write(
        &by_tier_path,
        format!(
            r#"{{
                "drive_root":"{}",
                "gemini_mode":"Chat",
                "gemini_thinking":"auto",
                "gemini_thinking_by_tier":{{"standard":"high","thorough":"medium"}}
            }}"#,
            drive.display()
        ),
    )
    .unwrap();
    let by_tier_cfg = load_web_config(Some(&by_tier_path)).expect("load by_tier config");
    assert_eq!(
        by_tier_cfg
            .resolve_thinking_for_tier(ReviewTier::Standard)
            .unwrap(),
        Some("high")
    );
    assert_eq!(
        by_tier_cfg
            .resolve_thinking_for_tier(ReviewTier::Thorough)
            .unwrap(),
        Some("medium")
    );
    let mut auto_mode_cfg = by_tier_cfg.clone();
    auto_mode_cfg.gemini_mode = "auto".to_string();
    assert_eq!(
        auto_mode_cfg
            .resolve_profile_for_turn(ReviewTier::Thorough, "R1")
            .unwrap(),
        ar_route::config::ResolvedGeminiProfile {
            mode: "Chat",
            thinking: Some("medium"),
        }
    );

    // Invalid per-tier value rejected at load time
    let bad_tier_path = tmp.path.join("bad_tier.json");
    fs::write(
        &bad_tier_path,
        format!(
            r#"{{"drive_root":"{}","gemini_thinking_by_tier":{{"standard":"extreme"}}}}"#,
            drive.display()
        ),
    )
    .unwrap();
    assert!(load_web_config(Some(&bad_tier_path)).is_err());
}

#[cfg(unix)]
#[test]
fn r1_clean_blank_app_skips_goto_coalesces_snapshots_and_uses_md_file_input_fast_path() {
    let tmp = TempDir::new("fastpath96");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    let mock_orca = tmp.path.join("mock-fast.sh");
    let call_log = tmp.path.join("fast.log");
    init_repo_with_standard_diff(&repo);

    // Live-like Chinese Gemini Web in pure Chat view (no separate 对话/任务 toggle,
    // already on "Carbon 中", collapsed "上传和工具", empty composer before fill).
    let script = r###"#!/bin/sh
echo "$@" >> "__LOG__"
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-fast","url":"https://gemini.google.com/app","title":"Google Gemini"}]}}'
    ;;
  snapshot)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"主菜单\" [ref=e2]\n- button \"打开模式选择器，当前模式为“Carbon 中”\" [ref=e1]\n- heading \"与 Gemini 对话\" [level=1, ref=e3]\n- button \"上传和工具\" [expanded=false, ref=e10]\n- textbox \"为 Gemini 输入提示\" [ref=e13]\n- button \"发起新对话\" [ref=e4]"}}'
    ;;
  upload)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  fill)
    cat >/dev/null 2>&1 || true
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  eval)
    case "$*" in
      *baselineCount*)
        printf '%s\n' '{"ok":true,"result":{"value":{"baselineCount":0,"lastText":""}}}'
        ;;
      *attachmentAttached*)
        printf '%s\n' '{"ok":true,"result":{"value":{"attachmentAttached":true}}}'
        ;;
      *waitSendAndClick*)
        printf '%s\n' '{"ok":true,"result":{"value":{"clicked":true}}}'
        ;;
      *)
        printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"isGenerating":false,"authBlocked":false,"url":"https://gemini.google.com/app/fast-thread-1","text":"审查通过\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\",\"blocking_issues\":0,\"non_blocking_issues\":0,\"convergence_reason\":\"ok\",\"blocking_files\":[]}\n<<<REVIEW_JSON_END>>>"}}}'
        ;;
    esac
    ;;
  *)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
esac
"###
    .replace("__LOG__", &call_log.display().to_string());
    fs::write(&mock_orca, script).unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = WebConfig {
        drive_root: drive,
        state_dir: state,
        skill_src_dir: None,
        orca_bin: mock_orca,
        driver: BrowserDriver::OrcaBrowser,
        chrome_profile: None,
        chrome_runtime: Default::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: Some("medium".to_string()),
        gemini_thinking_by_tier: None,
        skill_handle: "adaptive-review".to_string(), // non-@ handle to isolate pure snapshot count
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
        task: "CHX-96A".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        force_web: false,
        allow_local_fallback: false,
    };

    let out = run_web_review(&cfg, &req).expect("fast-path web review");
    assert_eq!(out.mode, WebReviewMode::WebCompleted);
    assert_eq!(out.review_decision.as_deref(), Some("CONVERGED"));

    let log = fs::read_to_string(&call_log).unwrap();
    assert!(
        !log.lines().any(|l| l.starts_with("goto ")),
        "must skip cold SPA goto when already on clean /app; got:\n{log}"
    );
    let snap_count = log.lines().filter(|l| l.starts_with("snapshot ")).count();
    assert_eq!(
        snap_count, 1,
        "must coalesce all no-op picker/upload/send snapshots into 1 initial snapshot; got:\n{log}"
    );
    assert!(
        log.contains("input[type=\"file\"][accept*=\".md\"]"),
        "must upload directly to .md file input slot without expanding 上传和工具 menu; got:\n{log}"
    );
    assert!(
        !log.contains("--element @e10"),
        "must not click 上传和工具 (@e10) when direct file input fast path succeeds; got:\n{log}"
    );
}

#[cfg(unix)]
#[test]
fn r1_on_old_thread_uses_spa_new_chat_and_falls_back_to_goto_when_stuck() {
    let tmp = TempDir::new("softnew96");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    let mock_orca = tmp.path.join("mock-softnew.sh");
    let call_log = tmp.path.join("softnew.log");
    let url_file = tmp.path.join("cur.url");
    let stuck_flag = tmp.path.join("stuck.flag");
    init_repo_with_standard_diff(&repo);
    fs::write(&url_file, "https://gemini.google.com/app/old-thread-99").unwrap();

    let script = r###"#!/bin/sh
echo "$@" >> "__LOG__"
cur_url=$(cat "__URL__")
case "$1" in
  tab)
    printf '{"ok":true,"result":{"tabs":[{"browserPageId":"p-soft","url":"%s","title":"Gemini"}]}}\n' "$cur_url"
    ;;
  goto)
    echo "https://gemini.google.com/app" > "__URL__"
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app"}}'
    ;;
  click)
    case "$*" in
      *"--element @e4"*)
        if [ ! -f "__STUCK__" ]; then
          echo "https://gemini.google.com/app" > "__URL__"
        fi
        ;;
    esac
    printf '{"ok":true,"result":{"effects":{"url":"%s"}}}\n' "$(cat "__URL__")"
    ;;
  snapshot)
    snap='- button \"打开模式选择器，当前模式为“Carbon 中”\" [ref=e1]\n- button \"对话\" [pressed, ref=e2]\n- button \"Upload files\" [ref=e3]\n- button \"发起新对话\" [ref=e4]\n- textbox \"为 Gemini 输入提示\" [ref=e5]\n- button \"发送\" [ref=e6]'
    printf '%s\n' "{\"ok\":true,\"result\":{\"url\":\"$(cat "__URL__")\",\"snapshot\":\"$snap\"}}"
    ;;
  upload|keypress)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  fill)
    cat >/dev/null 2>&1 || true
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  eval)
    case "$*" in
      *baselineCount*)
        printf '%s\n' '{"ok":true,"result":{"value":{"baselineCount":0,"lastText":""}}}'
        ;;
      *)
        printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"isGenerating":false,"authBlocked":false,"url":"https://gemini.google.com/app/new-thread-1","text":"Done\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\"}\n<<<REVIEW_JSON_END>>>"}}}'
        ;;
    esac
    ;;
esac
"###
    .replace("__LOG__", &call_log.display().to_string())
    .replace("__URL__", &url_file.display().to_string())
    .replace("__STUCK__", &stuck_flag.display().to_string());
    fs::write(&mock_orca, script).unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = WebConfig {
        drive_root: drive,
        state_dir: state,
        skill_src_dir: None,
        orca_bin: mock_orca,
        driver: BrowserDriver::OrcaBrowser,
        chrome_profile: None,
        chrome_runtime: Default::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: Some("medium".to_string()),
        gemini_thinking_by_tier: None,
        skill_handle: "adaptive-review".to_string(),
        task_timeout_secs: 5,
        poll_interval_ms: 20,
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Delete,
        stale_archive_days: 3,
    };

    // Case A: SPA soft new chat succeeds -> clicks @e4, 0 goto calls
    let req1 = WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::Range("main...HEAD".to_string()),
        project: "mochan-skills".to_string(),
        task: "CHX-96B1".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        force_web: false,
        allow_local_fallback: false,
    };
    let out1 = run_web_review(&cfg, &req1).expect("SPA soft new chat");
    assert_eq!(out1.mode, WebReviewMode::WebCompleted);
    let log1 = fs::read_to_string(&call_log).unwrap();
    assert!(log1.contains("click --page p-soft --element @e4"));
    assert!(
        !log1.lines().any(|l| l.starts_with("goto ")),
        "soft new chat must avoid full goto reload; got:\n{log1}"
    );

    // Case B: SPA soft new chat fails to leave old slug -> falls back to goto
    fs::remove_file(&call_log).unwrap();
    fs::write(&url_file, "https://gemini.google.com/app/old-thread-stuck").unwrap();
    fs::write(&stuck_flag, "1").unwrap();
    let req2 = WebReviewRequest {
        task: "CHX-96B2".to_string(),
        ..req1
    };
    let out2 = run_web_review(&cfg, &req2).expect("fallback to goto when soft new chat stuck");
    assert_eq!(out2.mode, WebReviewMode::WebCompleted);
    let log2 = fs::read_to_string(&call_log).unwrap();
    assert!(
        log2.lines().any(|l| l.starts_with("goto ")),
        "must fall back to goto when soft new chat stays on old thread; got:\n{log2}"
    );
}

#[cfg(unix)]
#[test]
fn still_running_session_never_downgrades_and_resumes_cleanly_via_web_wait_or_reentry() {
    let tmp = TempDir::new("liveness96");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    let mock_orca = tmp.path.join("mock-live.sh");
    let call_log = tmp.path.join("live.log");
    let phase_file = tmp.path.join("phase.txt");
    init_repo_with_standard_diff(&repo);
    fs::write(&phase_file, "thinking").unwrap();

    let script = r###"#!/bin/sh
echo "$@" >> "__LOG__"
phase=$(cat "__PHASE__")
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-live","url":"https://gemini.google.com/app/live-chx95","title":"Gemini"}]}}'
    ;;
  goto)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app"}}'
    ;;
  click)
    printf '%s\n' '{"ok":true,"result":{"effects":{"url":"https://gemini.google.com/app"}}}'
    ;;
  snapshot)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“Carbon 中”\" [ref=e1]\n- button \"对话\" [pressed, ref=e2]\n- button \"Upload files\" [ref=e3]\n- button \"发起新对话\" [ref=e4]\n- textbox \"为 Gemini 输入提示\" [ref=e5]\n- button \"发送\" [ref=e6]"}}'
    ;;
  upload|keypress)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  fill)
    cat >/dev/null 2>&1 || true
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  eval)
    case "$*" in
      *baselineCount*)
        printf '%s\n' '{"ok":true,"result":{"value":{"baselineCount":0,"lastText":""}}}'
        ;;
      *)
        if [ "$phase" = "thinking" ]; then
          printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":true,"activeSignal":"thinking-overlay+aria-busy+停止回答","isNewTurn":true,"progressLen":64,"authBlocked":false,"url":"https://gemini.google.com/app/live-chx95","text":""}}}'
        else
          printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"isGenerating":false,"isNewTurn":true,"progressLen":320,"authBlocked":false,"url":"https://gemini.google.com/app/live-chx95","text":"Finished after deep thinking\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\",\"blocking_issues\":0,\"non_blocking_issues\":0,\"convergence_reason\":\"all good\",\"blocking_files\":[]}\n<<<REVIEW_JSON_END>>>"}}}'
        fi
        ;;
    esac
    ;;
esac
"###
    .replace("__LOG__", &call_log.display().to_string())
    .replace("__PHASE__", &phase_file.display().to_string());
    fs::write(&mock_orca, script).unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    // Even if fallback_on_web_error were true, a STILL RUNNING browser session must NEVER downgrade!
    let cfg_path = tmp.path.join("cfg.json");
    fs::write(
        &cfg_path,
        format!(
            r#"{{
                "drive_root":"{}",
                "state_dir":"{}",
                "orca_bin":"{}",
                "gemini_model":"Carbon",
                "gemini_mode":"Chat",
                "gemini_thinking":"medium",
                "skill_handle":"adaptive-review",
                "task_timeout_secs":1,
                "poll_interval_ms":40,
                "fallback_on_web_error":true
            }}"#,
            drive.display(),
            state.display(),
            mock_orca.display()
        ),
    )
    .unwrap();

    // 1) CLI exits 5 (WEB_SESSION_STILL_RUNNING) instead of downgrading to fallback_local!
    let rc1 = ar_route::cli::run([
        "web-review",
        "-C",
        &repo.display().to_string(),
        "--range",
        "main...HEAD",
        "--project",
        "mochan-agent",
        "--task",
        "CHX-95",
        "--round",
        "R1",
        "--allow-local-fallback",
        "--config",
        &cfg_path.display().to_string(),
        "--json",
    ]);
    assert_eq!(
        rc1, 5,
        "actively generating Gemini session must return exit code 5 (still_running), NEVER fallback_local"
    );

    let saved_state = fs::read_to_string(state.join("mochan-agent-CHX-95.state.json"))
        .expect("in_progress state.json must be persisted before polling");
    assert!(saved_state.contains("\"in_progress\": true"));
    assert!(saved_state.contains("\"archived\": false"));

    // 2) Transition mock to finished, then harvest via `ar-route web-wait` with ZERO re-upload or goto!
    fs::remove_file(&call_log).unwrap();
    fs::write(&phase_file, "done").unwrap();

    let loaded_cfg = load_web_config(Some(&cfg_path)).unwrap();
    let wait_out = wait_web_review(
        &loaded_cfg,
        &WebWaitRequest {
            project: "mochan-agent".to_string(),
            task: "CHX-95".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: false,
        },
    )
    .expect("web-wait must harvest completed response");
    assert_eq!(wait_out.mode, WebReviewMode::WebCompleted);
    assert_eq!(wait_out.review_decision.as_deref(), Some("CONVERGED"));
    assert_eq!(
        wait_out.session_url.as_deref(),
        Some("https://gemini.google.com/app/live-chx95")
    );

    let wait_log = fs::read_to_string(&call_log).unwrap();
    assert!(
        !wait_log.contains("upload") && !wait_log.contains("fill") && !wait_log.contains("goto"),
        "web-wait must attach in-place without goto/upload/fill; got:\n{wait_log}"
    );

    let final_state = fs::read_to_string(state.join("mochan-agent-CHX-95.state.json")).unwrap();
    assert!(final_state.contains("\"in_progress\": false"));

    // 3) Seamless in-flight re-entry via `run_web_review`: when `in_progress: true` and tab is active/completed,
    // re-running `web-review` attaches without re-uploading or re-filling!
    let inflight_reentry = final_state.replace("\"in_progress\": false", "\"in_progress\": true");
    fs::write(
        state.join("mochan-agent-CHX-95.state.json"),
        inflight_reentry,
    )
    .unwrap();
    fs::remove_file(&call_log).unwrap();

    let reentry_out = run_web_review(
        &loaded_cfg,
        &WebReviewRequest {
            repo,
            source: DiffSource::Range("main...HEAD".to_string()),
            project: "mochan-agent".to_string(),
            task: "CHX-95".to_string(),
            round: "R1".to_string(),
            tier_override: None,
            contract_file: None,
            force_web: false,
            allow_local_fallback: false,
        },
    )
    .expect("in-flight re-entry must harvest existing turn");
    assert_eq!(reentry_out.mode, WebReviewMode::WebCompleted);
    let reentry_log = fs::read_to_string(&call_log).unwrap();
    assert!(
        !reentry_log.contains("upload")
            && !reentry_log.contains("fill")
            && !reentry_log.contains("goto"),
        "in-flight web-review re-entry must not re-upload or navigate away; got:\n{reentry_log}"
    );
}

#[cfg(unix)]
#[test]
fn verified_stopped_session_blocks_for_main_session_confirmation_until_explicitly_approved() {
    let tmp = TempDir::new("gate96");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    let mock_orca = tmp.path.join("mock-stopped.sh");
    init_repo_with_standard_diff(&repo);

    // Simulates Gemini genuinely stopping (!isGenerating across all checks, explicit UI error, no markers)
    let script = r###"#!/bin/sh
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-err","url":"https://gemini.google.com/app","title":"Gemini"}]}}'
    ;;
  snapshot)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“Carbon 中”\" [ref=e1]\n- button \"对话\" [pressed, ref=e2]\n- button \"Upload files\" [ref=e3]\n- textbox \"为 Gemini 输入提示\" [ref=e5]\n- button \"发送\" [ref=e6]"}}'
    ;;
  eval)
    case "$*" in
      *baselineCount*)
        printf '%s\n' '{"ok":true,"result":{"value":{"baselineCount":0,"lastText":""}}}'
        ;;
      *)
        printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":false,"isNewTurn":true,"uiError":"出错了，请稍后重试","progressLen":12,"authBlocked":false,"url":"https://gemini.google.com/app/err-thread-7","text":"出错了，请稍后重试"}}}'
        ;;
    esac
    ;;
  fill)
    cat >/dev/null 2>&1 || true
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  *)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
esac
"###;
    fs::write(&mock_orca, script).unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_path = tmp.path.join("cfg.json");
    fs::write(
        &cfg_path,
        format!(
            r#"{{
                "drive_root":"{}",
                "state_dir":"{}",
                "orca_bin":"{}",
                "skill_handle":"adaptive-review",
                "task_timeout_secs":5,
                "poll_interval_ms":25
            }}"#,
            drive.display(),
            state.display(),
            mock_orca.display()
        ),
    )
    .unwrap();

    // 1) Without main-session confirmation, exits with code 4 (pending main-session decision) and prints JSON diagnostics
    let out1 = Command::new(env!("CARGO_BIN_EXE_ar-route"))
        .args([
            "web-review",
            "-C",
            &repo.display().to_string(),
            "--range",
            "main...HEAD",
            "--project",
            "mochan-skills",
            "--task",
            "CHX-96E",
            "--round",
            "R1",
            "--config",
            &cfg_path.display().to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out1.status.code(), Some(4));
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let json1: serde_json::Value =
        serde_json::from_str(stdout1.trim()).expect("exit 4 --json must emit structured JSON");
    assert_eq!(json1["ok"], false);
    assert_eq!(json1["mode"], "web_failed_pending_confirmation");
    assert_eq!(json1["session_state"], "failed_verified");
    assert_eq!(json1["requires_main_session_confirmation"], true);
    assert_eq!(
        json1["session_url"],
        "https://gemini.google.com/app/err-thread-7"
    );
    assert_eq!(json1["browser_page_id"], "p-err");

    // 2) Once main session confirms browser failure and passes `--allow-local-fallback`, returns exit 0 fallback_local
    let out2 = Command::new(env!("CARGO_BIN_EXE_ar-route"))
        .args([
            "web-review",
            "-C",
            &repo.display().to_string(),
            "--range",
            "main...HEAD",
            "--project",
            "mochan-skills",
            "--task",
            "CHX-96E",
            "--round",
            "R1",
            "--allow-local-fallback",
            "--config",
            &cfg_path.display().to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(0));
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let json2: serde_json::Value = serde_json::from_str(stdout2.trim()).unwrap();
    assert_eq!(json2["ok"], true);
    assert_eq!(json2["mode"], "fallback_local");

    // F6: Failed R1 keeps `archived: false` (so sidebar thread can still be cleaned up)
    // while setting `last_round_succeeded: false` (so R2 never reuses the broken R1 thread).
    let err_state = fs::read_to_string(state.join("mochan-skills-CHX-96E.state.json")).unwrap();
    assert!(err_state.contains("\"archived\": false"));
    assert!(err_state.contains("\"last_round_succeeded\": false"));
}

#[cfg(unix)]
#[test]
fn r1_review_findings_f1_f3_f4_f7_f8_regressions() {
    use ar_route::orca_snapshot::{
        find_prompt_textbox_ref, snapshot_has_active_stop_button,
        snapshot_is_pure_chat_without_mode_switcher,
    };

    // F7 + F5: Search chats excluded from prompt composer & pure-chat detection; exact "停止" stop detection
    let sidebar_search_only = "- textbox \"搜索对话\" [ref=e2]\n- button \"打开模式选择器，当前模式为“Carbon 中”\" [ref=e1]";
    assert!(
        !snapshot_is_pure_chat_without_mode_switcher(sidebar_search_only),
        "F7: sidebar Search chats textbox alone must not qualify as pure Chat composer"
    );
    let with_composer = format!("{sidebar_search_only}\n- textbox \"为 Gemini 输入提示\" [ref=e6]");
    assert!(snapshot_is_pure_chat_without_mode_switcher(&with_composer));
    assert_eq!(
        find_prompt_textbox_ref(&with_composer).map(|(r, _)| r),
        Some("@e6".to_string())
    );
    assert!(snapshot_has_active_stop_button(
        "- button \"停止\" [ref=e9]"
    ));
    assert!(!snapshot_has_active_stop_button(
        "- button \"停止\" [disabled, ref=e9]"
    ));

    // F8: Accurate expected values in resolve_thinking_for_tier error messages
    let tmp = TempDir::new("f1_f4_reg");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    init_repo_with_standard_diff(&repo);

    let mut bad_top = WebConfig {
        drive_root: drive.clone(),
        state_dir: state.clone(),
        skill_src_dir: None,
        orca_bin: PathBuf::from("orca"),
        driver: BrowserDriver::OrcaBrowser,
        chrome_profile: None,
        chrome_runtime: Default::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: Some("bogus".to_string()),
        gemini_thinking_by_tier: None,
        skill_handle: "adaptive-review".to_string(),
        task_timeout_secs: 5,
        poll_interval_ms: 20,
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Delete,
        stale_archive_days: 3,
    };
    let top_err = bad_top
        .resolve_thinking_for_tier(ReviewTier::Standard)
        .unwrap_err();
    assert!(top_err.contains("'auto'") && top_err.contains("'none'"));
    bad_top.gemini_thinking = Some("medium".to_string());
    bad_top.gemini_thinking_by_tier = Some(ar_route::config::TierThinkingConfig {
        standard: Some("auto".to_string()),
        thorough: None,
        r2: None,
    });
    let tier_err = bad_top
        .resolve_thinking_for_tier(ReviewTier::Standard)
        .unwrap_err();
    assert!(tier_err.contains("(expected 'high', 'medium', 'low', or 'none')"));

    // F1: Post-submission transient `orca eval` IPC error retries twice and classifies as StillRunning (exit 5),
    // preserving `in_progress: true` and refusing local downgrade even with `--allow-local-fallback`!
    let mock_ipc = tmp.path.join("mock-ipc-err.sh");
    fs::write(
        &mock_ipc,
        r###"#!/bin/sh
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-ipc","url":"https://gemini.google.com/app","title":"Gemini"}]}}'
    ;;
  snapshot)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“Carbon 中”\" [ref=e1]\n- button \"对话\" [pressed, ref=e2]\n- button \"Upload files\" [ref=e3]\n- textbox \"为 Gemini 输入提示\" [ref=e5]\n- button \"发送\" [ref=e6]"}}'
    ;;
  fill)
    cat >/dev/null 2>&1 || true
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  eval)
    case "$*" in
      *baselineCount*)
        printf '%s\n' '{"ok":true,"result":{"value":{"baselineCount":0,"lastText":""}}}'
        ;;
      *)
        printf '%s\n' '{"ok":false,"error":{"message":"runtime_unavailable transient"}}'
        exit 1
        ;;
    esac
    ;;
  *)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
esac
"###,
    )
    .unwrap();
    fs::set_permissions(&mock_ipc, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_ipc_path = tmp.path.join("cfg-ipc.json");
    fs::write(
        &cfg_ipc_path,
        format!(
            r#"{{"drive_root":"{}","state_dir":"{}","orca_bin":"{}","skill_handle":"adaptive-review","task_timeout_secs":5,"poll_interval_ms":20,"fallback_on_web_error":true}}"#,
            drive.display(),
            state.display(),
            mock_ipc.display()
        ),
    )
    .unwrap();

    let rc_ipc = ar_route::cli::run([
        "web-review",
        "-C",
        &repo.display().to_string(),
        "--range",
        "main...HEAD",
        "--project",
        "mochan-skills",
        "--task",
        "CHX-96F1",
        "--round",
        "R1",
        "--allow-local-fallback",
        "--config",
        &cfg_ipc_path.display().to_string(),
        "--json",
    ]);
    assert_eq!(
        rc_ipc, 5,
        "F1: post-submission transient IPC error must classify as StillRunning (exit 5), never downgrading"
    );
    let ipc_state = fs::read_to_string(state.join("mochan-skills-CHX-96F1.state.json")).unwrap();
    assert!(ipc_state.contains("\"in_progress\": true"));

    // F3 + F4:
    // - `web-wait --round R2` rejected when state.last_round == "R1"
    // - `web-wait --round R1` navigates back to saved `session_url` when tab wandered to `/app/other-task`
    // - Thinking accordion collapse (`thinkingLen: 12000 -> 0` while `textLen: 0 -> 100 -> 260 -> 420`)
    //   keeps `progress_grew == true` and never aborts prematurely!
    fs::write(
        state.join("mochan-skills-CHX-96F3.state.json"),
        r#"{
  "project": "mochan-skills",
  "task": "CHX-96F3",
  "session_url": "https://gemini.google.com/app/target-r1-slug",
  "thread_tag": "[Review:mochan-skills:CHX-96F3]",
  "browser_page_id": "p-wander",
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

    let mock_f34 = tmp.path.join("mock-f34.sh");
    let f34_log = tmp.path.join("f34.log");
    let step_cnt = tmp.path.join("step.cnt");
    fs::write(
        &mock_f34,
        r###"#!/bin/sh
echo "$@" >> "__LOG__"
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-wander","url":"https://gemini.google.com/app/other-unrelated-task","title":"Gemini"}]}}'
    ;;
  goto)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app/target-r1-slug"}}'
    ;;
  eval)
    n=$(cat "__STEP__" 2>/dev/null || echo 0)
    n=$((n + 1))
    echo "$n" > "__STEP__"
    case "$n" in
      1)
        printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":false,"isNewTurn":true,"textLen":0,"thinkingLen":12000,"authBlocked":false,"url":"https://gemini.google.com/app/target-r1-slug","text":""}}}'
        ;;
      2)
        printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":false,"isNewTurn":true,"textLen":100,"thinkingLen":0,"authBlocked":false,"url":"https://gemini.google.com/app/target-r1-slug","text":""}}}'
        ;;
      3)
        printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":false,"isNewTurn":true,"textLen":260,"thinkingLen":0,"authBlocked":false,"url":"https://gemini.google.com/app/target-r1-slug","text":""}}}'
        ;;
      4)
        printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":false,"isNewTurn":true,"textLen":420,"thinkingLen":0,"authBlocked":false,"url":"https://gemini.google.com/app/target-r1-slug","text":""}}}'
        ;;
      *)
        printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"isGenerating":false,"isNewTurn":true,"textLen":600,"thinkingLen":0,"authBlocked":false,"url":"https://gemini.google.com/app/target-r1-slug","text":"recaptcha check ok\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\"}\n<<<REVIEW_JSON_END>>>"}}}'
        ;;
    esac
    ;;
  *)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
esac
"###
        .replace("__LOG__", &f34_log.display().to_string())
        .replace("__STEP__", &step_cnt.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&mock_f34, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_f34 = WebConfig {
        orca_bin: mock_f34,
        gemini_thinking_by_tier: None,
        ..bad_top
    };

    // F3: Mismatched round R2 must error out with exit code 1 instead of re-harvesting R1
    let r2_mismatch = wait_web_review(
        &cfg_f34,
        &WebWaitRequest {
            project: "mochan-skills".to_string(),
            task: "CHX-96F3".to_string(),
            round: Some("R2".to_string()),
            allow_local_fallback: false,
        },
    );
    assert!(r2_mismatch.is_err() && r2_mismatch.unwrap_err().0 == 1);

    // F3 + F4: Valid R1 `web-wait` navigates back from `/app/other-unrelated-task` to `target-r1-slug`
    // and survives thinking-overlay collapse across 5 polls without premature abort!
    let ok_f34 = wait_web_review(
        &cfg_f34,
        &WebWaitRequest {
            project: "mochan-skills".to_string(),
            task: "CHX-96F3".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: false,
        },
    )
    .expect("F3+F4 web-wait must navigate back and survive thinking collapse");
    assert_eq!(ok_f34.mode, WebReviewMode::WebCompleted);
    let logged_f34 = fs::read_to_string(&f34_log).unwrap();
    assert!(
        logged_f34
            .contains("goto --page p-wander --url https://gemini.google.com/app/target-r1-slug"),
        "F3: web-wait must navigate back when tab wandered to a different Gemini thread; got:\n{logged_f34}"
    );
}
