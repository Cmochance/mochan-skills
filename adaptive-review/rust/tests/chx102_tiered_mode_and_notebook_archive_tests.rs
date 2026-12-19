use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use ar_route::chrome_jxa_script::JXA_DISPATCH_SCRIPT;
use ar_route::config::{
    ArchiveFallback, BrowserDriver, ChromeRuntimePaths, ResolvedGeminiProfile, TierThinkingConfig,
    WebConfig, load_web_config, normalize_gemini_mode,
};
#[cfg(unix)]
use ar_route::diff::DiffSource;
#[cfg(unix)]
use ar_route::orca_exec::WebSessionState;
use ar_route::router::ReviewTier;
#[cfg(unix)]
use ar_route::web_gemini::{
    WebReviewMode, WebReviewRequest, archive_web_session, run_web_review_detailed,
};
#[cfg(unix)]
use ar_route::web_state::{read_session_state, state_file_path, write_session_state};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "ar-route-chx102-mode-{}-{id}-{label}",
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
        let st = Command::new("git").args(a).current_dir(repo).output();
        assert!(st.unwrap().status.success());
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-m", "init"]);
    git(&["checkout", "-b", "feat/chx102"]);
    let mut body = String::from("pub fn base() -> i32 { 1 }\n");
    for i in 0..55 {
        body.push_str(&format!("pub fn f_{i}() -> i32 {{ {i} }}\n"));
    }
    fs::write(repo.join("src/lib.rs"), body).unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-m", "change"]);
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
    let ls = if driver == BrowserDriver::Chrome {
        let p = tmp.join("Local State");
        let j = r#"{"profile":{"info_cache":{"Profile 2":{"name":"WorkDev","user_name":"reviewer-cn@example.com"}}}}"#;
        fs::write(&p, j).unwrap();
        Some(p)
    } else {
        None
    };
    WebConfig {
        drive_root: tmp.join("drive"),
        state_dir: state,
        skill_src_dir: None,
        orca_bin: orca,
        driver,
        chrome_profile: ls.as_ref().map(|_| "reviewer-cn".to_string()),
        chrome_runtime: ChromeRuntimePaths {
            osascript_bin: osa,
            open_bin: open,
            local_state_path: ls,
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
    }
}

#[cfg(unix)]
fn req(repo: &Path, task: &str, round: &str, tier: ReviewTier) -> WebReviewRequest {
    WebReviewRequest {
        repo: repo.to_path_buf(),
        source: DiffSource::Range("main...HEAD".to_string()),
        project: "mochan-skills".to_string(),
        task: task.to_string(),
        round: round.to_string(),
        tier_override: Some(tier),
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    }
}

#[cfg(unix)]
fn state_mode(dir: &Path, task: &str) -> Option<String> {
    read_session_state(&state_file_path(dir, "mochan-skills", task))
        .unwrap()
        .last_mode
}

#[cfg(unix)]
fn is_archived(dir: &Path, proj: &str, task: &str) -> bool {
    read_session_state(&state_file_path(dir, proj, task))
        .unwrap()
        .archived
}

#[cfg(unix)]
fn write_done_state(dir: &Path, proj: &str, task: &str, pid: &str, slug: &str) {
    let body = format!(
        r#"{{"project":"{proj}","task":"{task}","session_url":"https://gemini.google.com/app/{slug}","thread_tag":"[Review:{proj}:{task}]","browser_page_id":"{pid}","last_round":"R1","updated_at_epoch_secs":1000,"archived":false,"in_progress":false,"last_round_succeeded":true,"baseline_count":0,"baseline_last_text":"","tier":"standard"}}"#
    );
    fs::write(state_file_path(dir, proj, task), body).unwrap();
}

#[test]
fn config_routing_matrix_archive_fallback_notebook_default_and_unknown_mode_rejection() {
    let tmp = TempDir::new("cfg_matrix");
    let (drive, state) = (tmp.join("drive"), tmp.join("state"));

    for (raw, exp) in [
        ("", Some("auto")),
        ("AUTO", Some("auto")),
        ("chat", Some("Chat")),
        ("对话", Some("Chat")),
        ("task", Some("Tasks")),
        ("Tasks", Some("Tasks")),
        ("任务", Some("Tasks")),
        ("deep-research", None),
    ] {
        assert_eq!(normalize_gemini_mode(raw), exp);
    }

    for (tok, want) in [
        ("notebook", ArchiveFallback::Notebook),
        ("notebooks", ArchiveFallback::Notebook),
        ("delete", ArchiveFallback::Delete),
        ("skip", ArchiveFallback::Skip),
    ] {
        assert_eq!(ArchiveFallback::parse(tok), Ok(want));
    }
    assert!(ArchiveFallback::parse("trash").is_err());

    let write_cfg = |name: &str, body: serde_json::Value| {
        let p = tmp.join(name);
        fs::write(&p, body.to_string()).unwrap();
        p
    };
    let d = drive.to_string_lossy().into_owned();
    let s = state.to_string_lossy().into_owned();
    let def = write_cfg(
        "default.json",
        serde_json::json!({"drive_root": d, "state_dir": s}),
    );
    let cfg = load_web_config(Some(&def)).unwrap();
    assert_eq!(cfg.gemini_mode, "auto");
    assert_eq!(cfg.gemini_thinking.as_deref(), Some("auto"));
    assert_eq!(cfg.archive_fallback, ArchiveFallback::Notebook);

    let matrix = [
        (ReviewTier::Thorough, "R1", "Chat", Some("high")),
        (ReviewTier::Standard, "R1", "Chat", Some("medium")),
        (ReviewTier::Quick, "R1", "Chat", Some("medium")),
        (ReviewTier::Thorough, "R2", "Chat", Some("low")),
        (ReviewTier::Standard, "R2", "Chat", Some("low")),
        (ReviewTier::Quick, "R2", "Chat", Some("low")),
    ];
    for (tier, round, mode, thinking) in matrix {
        let got = cfg.resolve_profile_for_turn(tier, round).unwrap();
        assert_eq!(got, ResolvedGeminiProfile { mode, thinking });
    }

    let r2_p = write_cfg(
        "r2.json",
        serde_json::json!({"drive_root": d, "gemini_thinking_by_tier": {"r2": "medium"}}),
    );
    let r2_cfg = load_web_config(Some(&r2_p)).unwrap();
    let r2_th = r2_cfg
        .resolve_chat_thinking_for_turn(ReviewTier::Standard, "R2")
        .unwrap();
    assert_eq!(r2_th, Some("medium"));

    let t_p = write_cfg(
        "tasks.json",
        serde_json::json!({"drive_root": d, "gemini_mode": "Tasks"}),
    );
    let t_cfg = load_web_config(Some(&t_p)).expect("Tasks mode is valid");
    assert_eq!(t_cfg.gemini_mode, "Tasks");
    assert_eq!(
        t_cfg
            .resolve_profile_for_turn(ReviewTier::Standard, "R1")
            .unwrap(),
        ResolvedGeminiProfile {
            mode: "Tasks",
            thinking: None
        }
    );

    let bm = write_cfg(
        "bm.json",
        serde_json::json!({"drive_root": d, "gemini_mode": "agent-x"}),
    );
    assert!(load_web_config(Some(&bm)).is_err());

    let bf = write_cfg(
        "bf.json",
        serde_json::json!({"drive_root": d, "archive_fallback": "erase"}),
    );
    assert!(load_web_config(Some(&bf)).is_err());

    let mut bad_s = cfg.clone();
    bad_s.gemini_mode = "bogus-mode".to_string();
    assert!(
        bad_s
            .resolve_profile_for_turn(ReviewTier::Standard, "R1")
            .is_err()
    );

    let mut no_th = cfg.clone();
    no_th.gemini_mode = "Chat".to_string();
    no_th.gemini_thinking = None;
    no_th.gemini_thinking_by_tier = Some(TierThinkingConfig::default());
    assert!(
        no_th
            .resolve_profile_for_turn(ReviewTier::Standard, "R1")
            .unwrap_err()
            .starts_with("WEB_THINKING_INVALID:")
    );

    let mut neon = cfg.clone();
    neon.gemini_model = "Neon".to_string();
    let neon_p = neon
        .resolve_profile_for_turn(ReviewTier::Standard, "R1")
        .unwrap();
    assert_eq!(neon_p.thinking, None);
    let gate = r#"["high", "medium", "low"].includes(thinkingLvl)"#;
    assert!(JXA_DISPATCH_SCRIPT.contains(gate));
}

#[cfg(unix)]
#[test]
fn chrome_and_orca_thorough_chat_high_r2_low_and_legacy_tasks_readonly_reuse() {
    let tmp = TempDir::new("thorough_reuse");
    let repo = tmp.join("repo");
    init_repo(&repo);
    let (sc, so) = (tmp.join("sc"), tmp.join("so"));

    let osa_log = tmp.join("chrome-osa.log");
    let osa_url = tmp.join("chrome-osa.url");
    fs::write(&osa_url, "https://gemini.google.com/app/thorough-slug-1").unwrap();
    let mock_osa = tmp.join("osa-chat-thorough.sh");
    let osa_body = r###"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "$1|$2|$3|$4|$5|$6" >> "__LOG__"
cur=$(cat "__URL__")
case "$1" in
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"10","tabId":"20","url":"https://gemini.google.com/app","email":"reviewer-cn@example.com"}' ;;
  prepare_chat) printf '%s' "https://gemini.google.com/app/thorough-slug-1" > "__URL__"; printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/app"}' ;;
  goto_url) printf '%s' "$4" > "__URL__"; printf '%s\n' '{"ok":true,"url":"'"$4"'"}' ;;
  set_thinking) printf '%s\n' '{"ok":true}' ;;
  baseline) printf '%s\n' '{"ok":true,"baselineCount":0,"lastText":""}' ;;
  upload_datatransfer) printf '%s\n' '{"ok":true,"attached":true}' ;;
  insert_prompt) printf '%s\n' '{"ok":true,"hasChip":true,"queryCountBefore":0}' ;;
  click_send_fallback) printf '%s\n' '{"ok":true,"clicked":true}' ;;
  verify_sent) printf '%s\n' '{"ok":true,"submitted":true}' ;;
  poll_turn) printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":80,"thinkingLen":0,"progressLen":80,"authBlocked":false,"url":"'"$cur"'","text":"OK\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"###
    .replace("__LOG__", &osa_log.display().to_string())
    .replace("__URL__", &osa_url.display().to_string());
    write_exec(&mock_osa, &osa_body);
    let mock_cu = tmp.join("orca-cu.sh");
    write_exec(
        &mock_cu,
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"result\":{\"windows\":[]}}'\n",
    );

    let cfg_c = make_cfg(&tmp, BrowserDriver::Chrome, sc.clone(), mock_cu, mock_osa);
    let (r1, r2) = (
        req(&repo, "CHX-102T", "R1", ReviewTier::Thorough),
        req(&repo, "CHX-102T", "R2", ReviewTier::Thorough),
    );
    assert_eq!(
        run_web_review_detailed(&cfg_c, &r1).unwrap().mode,
        WebReviewMode::WebCompleted
    );
    assert_eq!(state_mode(&sc, "CHX-102T").as_deref(), Some("Chat"));
    let o2 = run_web_review_detailed(&cfg_c, &r2).unwrap();
    assert_eq!(
        o2.session_url.as_deref(),
        Some("https://gemini.google.com/app/thorough-slug-1")
    );
    assert_eq!(state_mode(&sc, "CHX-102T").as_deref(), Some("Chat"));
    let clog = fs::read_to_string(&osa_log).unwrap();
    assert!(
        clog.contains("prepare_chat|10|20|Carbon|high|Chat")
            && clog
                .lines()
                .filter(|l| l.starts_with("prepare_chat|"))
                .count()
                == 1
    );
    assert!(
        clog.contains("goto_url|10|20|https://gemini.google.com/app/thorough-slug-1")
            && clog.contains("set_thinking|10|20|low")
    );

    // 2) Disk legacy last_mode="Tasks" read-only R2 reuse (no set_thinking, preserves Tasks)
    fs::write(&osa_log, "").unwrap();
    fs::write(
        state_file_path(&sc, "mochan-skills", "LEGACY-T"),
        r#"{"project":"mochan-skills","task":"LEGACY-T","session_url":"https://gemini.google.com/app/legacy-tasks-1","thread_tag":"[Review:mochan-skills:LEGACY-T]","browser_page_id":"chrome:10:20","last_round":"R1","updated_at_epoch_secs":1000,"archived":false,"in_progress":false,"last_round_succeeded":true,"baseline_count":0,"baseline_last_text":"","tier":"thorough","last_mode":"Tasks"}"#,
    ).unwrap();
    run_web_review_detailed(&cfg_c, &req(&repo, "LEGACY-T", "R2", ReviewTier::Thorough)).unwrap();
    assert_eq!(state_mode(&sc, "LEGACY-T").as_deref(), Some("Tasks"));
    let llog = fs::read_to_string(&osa_log).unwrap();
    assert!(
        llog.contains("goto_url|10|20|https://gemini.google.com/app/legacy-tasks-1")
            && !llog.contains("set_thinking|")
    );

    // 3) Orca: Thorough R1 -> Chat(high) -> R2 Chat(low) + legacy Tasks read-only reuse
    let (orca_log, orca_step, orca_url) = (
        tmp.join("orca-tasks.log"),
        tmp.join("orca-tasks.step"),
        tmp.join("orca-tasks.url"),
    );
    fs::write(&orca_step, "base").unwrap();
    fs::write(&orca_url, "https://gemini.google.com/app/orca-chat-t1").unwrap();
    let mock_orca = tmp.join("orca-tasks.sh");
    let orca_body = r###"#!/bin/sh
echo "$@" >> "__LOG__"
st=$(cat "__STEP__" 2>/dev/null || echo "base"); cur=$(cat "__URL__")
case "$1" in
  tab) printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-t","url":"https://gemini.google.com/app","title":"Gemini"}]}}' ;;
  goto) printf '%s' "$5" > "__URL__"; printf '%s\n' '{"ok":true,"result":{"url":"'"$5"'"}}' ;;
  snapshot) [ "$st" = "menu" ] && printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“Carbon 中”\" [ref=e1]\n- menuitemradio \"高 超级详尽\" [checked=false, ref=e82]\n- menuitemradio \"低 快速、高效\" [checked=false, ref=e80]\n- button \"Upload files\" [ref=e4]\n- textbox \"Ask Gemini\" [ref=e5]\n- button \"Send\" [ref=e6]"}}' || printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“Carbon 中”\" [ref=e1]\n- button \"对话\" [pressed, ref=e2]\n- button \"任务\" [ref=e3]\n- button \"Upload files\" [ref=e4]\n- textbox \"Ask Gemini\" [ref=e5]\n- button \"Send\" [ref=e6]"}}' ;;
  click) case "$*" in *"--element @e1"*) echo "menu" > "__STEP__" ;; *"--element @e80"*|*"--element @e82"*) echo "base" > "__STEP__" ;; esac; printf '%s\n' '{"ok":true,"result":{"effects":{"url":"'"$cur"'"}}}' ;;
  upload|keypress) printf '%s\n' '{"ok":true,"result":{"effects":{"url":"'"$cur"'"}}}' ;;
  fill) cat >/dev/null; printf '%s\n' '{"ok":true,"result":{}}' ;;
  eval) case "$*" in *baselineCount*) printf '%s\n' '{"ok":true,"result":{"value":{"baselineCount":0,"lastText":""}}}' ;; *) printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"url":"'"$cur"'","authBlocked":false,"text":"OK\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}}}' ;; esac ;;
esac
"###
    .replace("__LOG__", &orca_log.display().to_string())
    .replace("__STEP__", &orca_step.display().to_string())
    .replace("__URL__", &orca_url.display().to_string());
    write_exec(&mock_orca, &orca_body);
    let cfg_o = make_cfg(
        &tmp,
        BrowserDriver::OrcaBrowser,
        so.clone(),
        mock_orca,
        PathBuf::from("/usr/bin/osascript"),
    );
    run_web_review_detailed(&cfg_o, &r1).unwrap();
    assert_eq!(state_mode(&so, "CHX-102T").as_deref(), Some("Chat"));
    let ol1 = fs::read_to_string(&orca_log).unwrap();
    assert!(ol1.contains("--element @e82") && !ol1.contains("--element @e3"));
    fs::write(&orca_log, "").unwrap();
    run_web_review_detailed(&cfg_o, &r2).unwrap();
    assert_eq!(state_mode(&so, "CHX-102T").as_deref(), Some("Chat"));
    let ol2 = fs::read_to_string(&orca_log).unwrap();
    assert!(
        ol2.contains("goto --page p-t --url https://gemini.google.com/app/orca-chat-t1")
            && ol2.contains("--element @e80")
            && !ol2.contains("--element @e3")
    );
    fs::write(&orca_log, "").unwrap();
    fs::write(
        state_file_path(&so, "mochan-skills", "LEGACY-O"),
        r#"{"project":"mochan-skills","task":"LEGACY-O","session_url":"https://gemini.google.com/app/orca-legacy-tasks","thread_tag":"[Review:mochan-skills:LEGACY-O]","browser_page_id":"p-t","last_round":"R1","updated_at_epoch_secs":1000,"archived":false,"in_progress":false,"last_round_succeeded":true,"baseline_count":0,"baseline_last_text":"","tier":"thorough","last_mode":"Tasks"}"#,
    ).unwrap();
    run_web_review_detailed(&cfg_o, &req(&repo, "LEGACY-O", "R2", ReviewTier::Thorough)).unwrap();
    assert_eq!(state_mode(&so, "LEGACY-O").as_deref(), Some("Tasks"));
    let ol3 = fs::read_to_string(&orca_log).unwrap();
    assert!(
        ol3.contains("goto --page p-t --url https://gemini.google.com/app/orca-legacy-tasks")
            && !ol3.contains("--element @e1")
            && !ol3.contains("--element @e80")
    );
}

#[cfg(unix)]
#[test]
fn chrome_and_orca_standard_r1_chat_medium_reuses_same_thread_in_r2_switching_to_low_on_same_and_cross_page()
 {
    let tmp = TempDir::new("standard_reuse");
    let repo = tmp.join("repo");
    init_repo(&repo);
    let (sc, so) = (tmp.join("sc"), tmp.join("so"));

    let (c_url, c_mode, c_log) = (tmp.join("cu"), tmp.join("cm"), tmp.join("cl"));
    fs::write(&c_url, "https://gemini.google.com/app").unwrap();
    fs::write(&c_mode, "ok").unwrap();
    let mock_osa = tmp.join("osa-std.sh");
    let osa_body = r###"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "$1|$2|$3|$4|$5|$6" >> "__LOG__"
cur=$(cat "__URL__"); mode=$(cat "__MODE__")
case "$1" in
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"10","tabId":"21","url":"'"$cur"'","email":"reviewer-cn@example.com"}' ;;
  prepare_chat) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/app"}' ;;
  goto_url) printf '%s' "$4" > "__URL__"; printf '%s\n' '{"ok":true,"url":"'"$4"'"}' ;;
  set_thinking) [ "$mode" = "fail_thinking" ] && printf '%s\n' '{"ok":false,"error_code":"WEB_THINKING_UNAVAILABLE","error":"missing"}' || printf '%s\n' '{"ok":true}' ;;
  baseline) printf '%s\n' '{"ok":true,"baselineCount":0,"lastText":""}' ;;
  upload_datatransfer) printf '%s\n' '{"ok":true,"attached":true}' ;;
  insert_prompt) printf '%s\n' '{"ok":true,"hasChip":true,"queryCountBefore":0}' ;;
  click_send_fallback) printf '%s\n' '{"ok":true,"clicked":true}' ;;
  verify_sent) printf '%s\n' '{"ok":true,"submitted":true}' ;;
  poll_turn) [ "$mode" = "auth" ] && printf '%s\n' '{"ready":false,"isGenerating":false,"authBlocked":true,"url":"https://accounts.google.com/ServiceLogin","text":""}' || printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":80,"thinkingLen":0,"progressLen":80,"authBlocked":false,"url":"https://gemini.google.com/app/chat-slug-2","text":"OK\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"###
    .replace("__LOG__", &c_log.display().to_string())
    .replace("__URL__", &c_url.display().to_string())
    .replace("__MODE__", &c_mode.display().to_string());
    write_exec(&mock_osa, &osa_body);
    let mock_cu = tmp.join("orca-cu2.sh");
    write_exec(
        &mock_cu,
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"result\":{\"windows\":[]}}'\n",
    );
    let cfg_c = make_cfg(&tmp, BrowserDriver::Chrome, sc.clone(), mock_cu, mock_osa);
    let r1 = req(&repo, "CHX-102S", "R1", ReviewTier::Standard);
    let r2 = req(&repo, "CHX-102S", "R2", ReviewTier::Standard);

    run_web_review_detailed(&cfg_c, &r1).unwrap();
    let l1 = fs::read_to_string(&c_log).unwrap();
    assert!(l1.contains("prepare_chat|10|21|Carbon|medium|Chat"));

    fs::write(&c_log, "").unwrap();
    fs::write(&c_url, "https://gemini.google.com/app").unwrap();
    run_web_review_detailed(&cfg_c, &r2).unwrap();
    let lc = fs::read_to_string(&c_log).unwrap();
    assert!(lc.contains("goto_url|10|21|https://gemini.google.com/app/chat-slug-2"));
    assert!(lc.contains("set_thinking|10|21|low"));

    fs::write(&c_log, "").unwrap();
    fs::write(&c_url, "https://gemini.google.com/app/chat-slug-2").unwrap();
    run_web_review_detailed(&cfg_c, &r2).unwrap();
    let ls_log = fs::read_to_string(&c_log).unwrap();
    assert!(!ls_log.contains("goto_url|") && ls_log.contains("set_thinking|10|21|low"));

    fs::write(&c_mode, "fail_thinking").unwrap();
    let eth = run_web_review_detailed(&cfg_c, &r2).unwrap_err();
    assert_eq!(eth.error_code.as_deref(), Some("WEB_THINKING_UNAVAILABLE"));
    assert_eq!(eth.session_state, Some(WebSessionState::NotStarted));

    fs::write(&c_mode, "auth").unwrap();
    let sp_c = state_file_path(&sc, "mochan-skills", "CHX-102S");
    let mut st_a = read_session_state(&sp_c).unwrap();
    st_a.in_progress = true;
    st_a.last_round = "R2".to_string();
    write_session_state(&sp_c, &st_a).unwrap();
    let eca = run_web_review_detailed(&cfg_c, &r2).unwrap_err();
    assert_eq!(eca.error_code.as_deref(), Some("WEB_AUTH_OR_CAPTCHA"));
    assert_eq!(eca.session_state, Some(WebSessionState::AuthBlocked));

    let (o_url, o_mode, o_log) = (tmp.join("ou"), tmp.join("om"), tmp.join("ol"));
    fs::write(&o_url, "https://gemini.google.com/app").unwrap();
    fs::write(&o_mode, "ok").unwrap();
    let mock_orca = tmp.join("orca-std.sh");
    let orca_body = r###"#!/bin/sh
echo "$@" >> "__LOG__"
cur=$(cat "__URL__"); mode=$(cat "__MODE__")
case "$1" in
  tab) printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-s","url":"'"$cur"'","title":"Gemini"}]}}' ;;
  goto) printf '%s' "$5" > "__URL__"; printf '%s\n' '{"ok":true,"result":{"url":"'"$5"'"}}' ;;
  snapshot)
    if [ "$mode" = "low_menu" ]; then
      printf '%s\n' '{"ok":true,"result":{"url":"'"$cur"'","snapshot":"- button \"打开模式选择器，当前模式为“Carbon 中”\" [ref=e1]\n- menuitemradio \"低 快速、高效\" [checked=false, ref=e80]\n- button \"Upload files\" [ref=e4]\n- textbox \"Ask Gemini\" [ref=e5]\n- button \"Send\" [ref=e6]"}}'
    else
      printf '%s\n' '{"ok":true,"result":{"url":"'"$cur"'","snapshot":"- button \"打开模式选择器，当前模式为“Carbon 中”\" [ref=e1]\n- button \"对话\" [pressed, ref=e2]\n- button \"Upload files\" [ref=e4]\n- textbox \"Ask Gemini\" [ref=e5]\n- button \"Send\" [ref=e6]"}}'
    fi ;;
  click)
    case "$*" in *"--element @e1"*) [ "$mode" = "ok" ] && echo "low_menu" > "__MODE__" ;; *"--element @e80"*) echo "ok" > "__MODE__" ;; esac
    printf '%s\n' '{"ok":true,"result":{"effects":{"url":"https://gemini.google.com/app/orca-chat-2"}}}' ;;
  upload|keypress) printf '%s\n' '{"ok":true,"result":{"effects":{"url":"https://gemini.google.com/app/orca-chat-2"}}}' ;;
  fill) cat >/dev/null; printf '%s\n' '{"ok":true,"result":{}}' ;;
  eval) case "$*" in *baselineCount*) printf '%s\n' '{"ok":true,"result":{"value":{"baselineCount":0,"lastText":""}}}' ;; *) [ "$mode" = "auth" ] && printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":false,"authBlocked":true,"url":"https://accounts.google.com/ServiceLogin","text":""}}}' || printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"url":"https://gemini.google.com/app/orca-chat-2","authBlocked":false,"text":"OK\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}}}' ;; esac ;;
esac
"###
    .replace("__LOG__", &o_log.display().to_string())
    .replace("__URL__", &o_url.display().to_string())
    .replace("__MODE__", &o_mode.display().to_string());
    write_exec(&mock_orca, &orca_body);
    let cfg_o = make_cfg(
        &tmp,
        BrowserDriver::OrcaBrowser,
        so.clone(),
        mock_orca,
        PathBuf::from("/usr/bin/osascript"),
    );
    run_web_review_detailed(&cfg_o, &r1).unwrap();
    assert_eq!(state_mode(&so, "CHX-102S").as_deref(), Some("Chat"));

    fs::write(&o_log, "").unwrap();
    fs::write(&o_url, "https://gemini.google.com/app").unwrap();
    run_web_review_detailed(&cfg_o, &r2).unwrap();
    let olc = fs::read_to_string(&o_log).unwrap();
    assert!(olc.contains("goto --page p-s --url https://gemini.google.com/app/orca-chat-2"));
    assert!(olc.contains("--element @e80"));

    fs::write(&o_log, "").unwrap();
    fs::write(&o_url, "https://gemini.google.com/app/orca-chat-2").unwrap();
    run_web_review_detailed(&cfg_o, &r2).unwrap();
    let ols = fs::read_to_string(&o_log).unwrap();
    assert!(!ols.contains("goto --page p-s") && ols.contains("--element @e80"));

    fs::write(&o_mode, "fail_thinking").unwrap();
    let eoth = run_web_review_detailed(&cfg_o, &r2).unwrap_err();
    assert_eq!(eoth.error_code.as_deref(), Some("WEB_THINKING_UNAVAILABLE"));

    fs::write(&o_mode, "auth").unwrap();
    let sp_o = state_file_path(&so, "mochan-skills", "CHX-102S");
    let mut ost_a = read_session_state(&sp_o).unwrap();
    ost_a.in_progress = true;
    ost_a.last_round = "R2".to_string();
    write_session_state(&sp_o, &ost_a).unwrap();
    let eoa = run_web_review_detailed(&cfg_o, &r2).unwrap_err();
    assert_eq!(eoa.error_code.as_deref(), Some("WEB_AUTH_OR_CAPTCHA"));
    assert_eq!(eoa.session_state, Some(WebSessionState::AuthBlocked));
}

#[cfg(unix)]
#[test]
fn chrome_and_orca_notebook_archive_moves_to_project_or_other_reviews_and_stays_retryable_without_delete_on_failure()
 {
    let tmp = TempDir::new("notebook_arch");
    let repo = tmp.join("repo");
    init_repo(&repo);
    let (so, sc) = (tmp.join("so"), tmp.join("sc"));
    fs::create_dir_all(&so).unwrap();
    fs::create_dir_all(&sc).unwrap();

    let (o_scen, o_step, o_log) = (tmp.join("os"), tmp.join("ost"), tmp.join("ol"));
    let mock_orca = tmp.join("orca-nb.sh");
    let orca_body = r###"#!/bin/sh
echo "$@" >> "__LOG__"
scen=$(cat "__SCEN__"); step=$(cat "__STEP__" 2>/dev/null || echo "sidebar")
case "$1" in
  tab) printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-nb","url":"https://gemini.google.com/app","title":"Gemini"}]}}' ;;
  snapshot)
    case "$step" in
      sidebar)
        if [ "$scen" = "occluded_same_name" ]; then
          printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"mochan-skills\" [ref=e2]\n- link \"[Review:mochan-skills:T1]\" [url=https://gemini.google.com/app/nb-slug-1, ref=e10]\n- button \"更多选项\" [ref=e11]"}}'
        else
          printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- link \"[Review:mochan-skills:T1]\" [url=https://gemini.google.com/app/nb-slug-1, ref=e10]\n- button \"更多选项\" [ref=e11]\n- link \"[Review:unknown-proj:T2]\" [url=https://gemini.google.com/app/nb-slug-2, ref=e12]\n- button \"更多选项\" [ref=e13]"}}'
        fi ;;
      menu) [ "$scen" = "no_menu" ] && printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- menuitem \"删除\" [ref=e99]"}}' || printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- menuitem \"添加至笔记本\" [ref=e20]\n- menuitem \"删除\" [ref=e99]"}}' ;;
      dialog) case "$scen" in
        fallback_other) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- option \"mochan-skills\" [ref=e31]\n- option \"other-reviews\" [ref=e32]"}}' ;;
        substring_only) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- option \"mochan-skills-notes\" [ref=e30]\n- option \"personal-other-reviews-bak\" [ref=e33]"}}' ;;
        *) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- option \"mochan-skills-notes\" [ref=e30]\n- option \"mochan-skills\" [ref=e31]\n- option \"other-reviews\" [ref=e32]"}}' ;;
      esac ;;
      after_pick) case "$scen" in
        stuck_dialog) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- dialog \"移动对话\"\n- option \"mochan-skills\" [ref=e31]"}}' ;;
        delayed_confirm) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- option \"mochan-skills\" [ref=e31]\n- button \"完成\" [ref=e50]"}}' ;;
        confirm_only) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"完成\" [ref=e50]"}}' ;;
        occluded_same_name|button_only) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"mochan-skills\" [ref=e31]"}}' ;;
        empty_snapshot) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":""}}' ;;
        *) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- textbox \"Ask Gemini\" [ref=e5]"}}' ;;
      esac ;;
      *) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- textbox \"Ask Gemini\" [ref=e5]"}}' ;;
    esac ;;
  click)
    case "$*" in
      *"--element @e11"*|*"--element @e13"*) echo "menu" > "__STEP__" ;;
      *"--element @e20"*) echo "dialog" > "__STEP__" ;;
      *"--element @e31"*|*"--element @e32"*)
        if [ "$scen" = "click_fail" ]; then
          printf '%s\n' '{"ok":false,"error":{"message":"click_opt_failed"}}'; exit 0
        fi
        echo "after_pick" > "__STEP__" ;;
      *"--element @e50"*) echo "done" > "__STEP__" ;;
    esac
    printf '%s\n' '{"ok":true,"result":{}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"###
    .replace("__LOG__", &o_log.display().to_string())
    .replace("__SCEN__", &o_scen.display().to_string())
    .replace("__STEP__", &o_step.display().to_string());
    write_exec(&mock_orca, &orca_body);
    let cfg_o = make_cfg(
        &tmp,
        BrowserDriver::OrcaBrowser,
        so.clone(),
        mock_orca,
        PathBuf::from("/usr/bin/osascript"),
    );

    write_done_state(&so, "mochan-skills", "T1", "p-nb", "nb-slug-1");
    fs::write(&o_scen, "exact_proj").unwrap();
    fs::write(&o_step, "sidebar").unwrap();
    let a1 = archive_web_session(&cfg_o, "mochan-skills", "T1").unwrap();
    assert_eq!(a1.action, "moved_to_notebook");
    assert!(is_archived(&so, "mochan-skills", "T1"));
    let l1 = fs::read_to_string(&o_log).unwrap();
    assert!(l1.contains("--element @e31") && !l1.contains("@e30") && !l1.contains("@e99"));

    write_done_state(&so, "unknown-proj", "T2", "p-nb", "nb-slug-2");
    fs::write(&o_log, "").unwrap();
    fs::write(&o_scen, "fallback_other").unwrap();
    fs::write(&o_step, "sidebar").unwrap();
    let a2 = archive_web_session(&cfg_o, "unknown-proj", "T2").unwrap();
    assert_eq!(a2.action, "moved_to_notebook");
    assert!(
        fs::read_to_string(&o_log)
            .unwrap()
            .contains("--element @e32")
    );

    write_done_state(&so, "mochan-skills", "T3", "p-nb", "nb-slug-1");
    fs::write(&o_log, "").unwrap();
    fs::write(&o_scen, "substring_only").unwrap();
    fs::write(&o_step, "sidebar").unwrap();
    let err = archive_web_session(&cfg_o, "mochan-skills", "T3").unwrap_err();
    assert!(err.contains("target_notebook_not_found"));
    assert!(!is_archived(&so, "mochan-skills", "T3"));
    let lsub = fs::read_to_string(&o_log).unwrap();
    assert!(lsub.contains("keypress --page p-nb --key Escape"));
    assert!(!lsub.contains("@e99") && !lsub.contains("@e30"));

    fs::write(&o_scen, "fallback_other").unwrap();
    fs::write(&o_step, "sidebar").unwrap();
    let retry = archive_web_session(&cfg_o, "mochan-skills", "T3").unwrap();
    assert_eq!(retry.action, "moved_to_notebook");
    assert!(is_archived(&so, "mochan-skills", "T3"));

    // F3: T4 Orca dialog-close verification sub-scenarios
    let reset_t4 = |scen: &str| {
        write_done_state(&so, "mochan-skills", "T4", "p-nb", "nb-slug-1");
        fs::write(&o_log, "").unwrap();
        fs::write(&o_scen, scen).unwrap();
        fs::write(&o_step, "sidebar").unwrap();
    };
    for fail_scen in [
        "stuck_dialog",
        "occluded_same_name",
        "empty_snapshot",
        "button_only",
    ] {
        reset_t4(fail_scen);
        let e = archive_web_session(&cfg_o, "mochan-skills", "T4").unwrap_err();
        assert!(
            e.contains("notebook_move_dialog_did_not_close"),
            "{fail_scen}: {e}"
        );
        assert!(!is_archived(&so, "mochan-skills", "T4"), "{fail_scen}");
        let lg = fs::read_to_string(&o_log).unwrap();
        assert!(lg.contains("keypress --page p-nb --key Escape") && !lg.contains("@e99"));
    }
    for ok_scen in ["delayed_confirm", "confirm_only"] {
        reset_t4(ok_scen);
        let r = archive_web_session(&cfg_o, "mochan-skills", "T4").unwrap();
        assert_eq!(r.action, "moved_to_notebook", "{ok_scen}");
        assert!(is_archived(&so, "mochan-skills", "T4"), "{ok_scen}");
        assert!(
            fs::read_to_string(&o_log)
                .unwrap()
                .contains("--element @e50"),
            "{ok_scen}"
        );
    }
    reset_t4("click_fail");
    let ecf = archive_web_session(&cfg_o, "mochan-skills", "T4").unwrap_err();
    assert!(ecf.contains("click_opt_failed"));
    assert!(!is_archived(&so, "mochan-skills", "T4"));
    assert!(
        fs::read_to_string(&o_log)
            .unwrap()
            .contains("keypress --page p-nb --key Escape")
    );

    // Retry T4 on the SAME unarchived state file with exact_proj -> succeeds
    fs::write(&o_log, "").unwrap();
    fs::write(&o_scen, "exact_proj").unwrap();
    fs::write(&o_step, "sidebar").unwrap();
    let t4_retry = archive_web_session(&cfg_o, "mochan-skills", "T4").unwrap();
    assert_eq!(t4_retry.action, "moved_to_notebook");
    assert!(is_archived(&so, "mochan-skills", "T4"));

    let (c_mode, c_log) = (tmp.join("cm"), tmp.join("cl"));
    fs::write(&c_mode, "fail").unwrap();
    let mock_osa = tmp.join("osa-nb.sh");
    let osa_body = r###"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "$1|$2|$3|$4|$5|$6|$7" >> "__LOG__"
mode=$(cat "__MODE__")
case "$1" in
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"10","tabId":"30","url":"https://gemini.google.com/app","email":"reviewer-cn@example.com"}' ;;
  archive_thread) [ "$mode" = "fail" ] && printf '%s\n' '{"ok":false,"error":"target_notebook_not_found:mochan-skills"}' || printf '%s\n' '{"ok":true,"action":"moved_to_notebook"}' ;;
  prepare_chat) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/app"}' ;;
  baseline) printf '%s\n' '{"ok":true,"baselineCount":0,"lastText":""}' ;;
  upload_datatransfer) printf '%s\n' '{"ok":true,"attached":true}' ;;
  insert_prompt) printf '%s\n' '{"ok":true,"hasChip":true,"queryCountBefore":0}' ;;
  click_send_fallback) printf '%s\n' '{"ok":true,"clicked":true}' ;;
  verify_sent) printf '%s\n' '{"ok":true,"submitted":true}' ;;
  poll_turn) printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":80,"thinkingLen":0,"progressLen":80,"authBlocked":false,"url":"https://gemini.google.com/app/new-r1-slug","text":"OK\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"###
    .replace("__LOG__", &c_log.display().to_string())
    .replace("__MODE__", &c_mode.display().to_string());
    write_exec(&mock_osa, &osa_body);
    let mock_cu = tmp.join("orca-cu-nb.sh");
    write_exec(
        &mock_cu,
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"result\":{\"windows\":[]}}'\n",
    );
    let cfg_c = make_cfg(&tmp, BrowserDriver::Chrome, sc.clone(), mock_cu, mock_osa);

    write_done_state(&sc, "mochan-skills", "C1", "chrome:10:30", "old-c-slug");
    assert!(archive_web_session(&cfg_c, "mochan-skills", "C1").is_err());
    assert!(!is_archived(&sc, "mochan-skills", "C1"));

    fs::write(&c_mode, "ok").unwrap();
    let ca = archive_web_session(&cfg_c, "mochan-skills", "C1").unwrap();
    assert_eq!(ca.action, "moved_to_notebook");
    assert!(is_archived(&sc, "mochan-skills", "C1"));
    let cl = fs::read_to_string(&c_log).unwrap();
    assert!(cl.contains(
        "archive_thread|10|30|[Review:mochan-skills:C1]|old-c-slug|notebook|mochan-skills"
    ));

    write_done_state(&sc, "mochan-skills", "C2", "chrome:10:30", "prior-r1-slug");
    fs::write(&c_log, "").unwrap();
    let req_r1 = req(&repo, "C2", "R1", ReviewTier::Standard);
    let out = run_web_review_detailed(&cfg_c, &req_r1).unwrap();
    assert_eq!(
        out.session_url.as_deref(),
        Some("https://gemini.google.com/app/new-r1-slug")
    );
    let pre = fs::read_to_string(&c_log).unwrap();
    let ap = pre.find(
        "archive_thread|10|30|[Review:mochan-skills:C2]|prior-r1-slug|notebook|mochan-skills",
    );
    let pp = pre.find("prepare_chat|");
    assert!(ap.is_some() && pp.is_some() && ap < pp);
}
