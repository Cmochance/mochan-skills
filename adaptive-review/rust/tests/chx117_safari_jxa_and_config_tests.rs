use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use ar_route::config::{
    ArchiveFallback, BrowserDriver, ChromeRuntimePaths, SafariDriverConfig, WebConfig,
    extract_gemini_user_slot, load_web_config, normalize_gemini_app_url,
};
#[cfg(unix)]
use ar_route::diff::DiffSource;
use ar_route::orca_exec::WebSessionState;
#[cfg(unix)]
use ar_route::router::ReviewTier;
#[cfg(unix)]
use ar_route::safari_jxa::run_safari_jxa_op;
use ar_route::safari_jxa_script::SAFARI_JXA_DISPATCH_SCRIPT;
#[cfg(unix)]
use ar_route::web_gemini::{WebReviewRequest, run_web_review_detailed};
use ar_route::web_state::SessionState;

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "ar-route-chx117-cfg-{}-{id}-{label}",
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
    git(&["checkout", "-b", "feat/chx117"]);
    let body: String = (0..55).fold("pub fn base() -> i32 { 1 }\n".to_string(), |mut s, i| {
        s.push_str(&format!("pub fn s_{i}() -> i32 {{ {i} }}\n"));
        s
    });
    fs::write(repo.join("src/lib.rs"), body).unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-m", "change"]);
}

fn run_js_harness(label: &str, iife_body: &str) {
    let node_runner = format!("console.log({iife_body});");
    let verify = |runner: &str, out: std::process::Output| {
        assert!(
            out.status.success(),
            "{label} ({runner}) failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("OK"),
            "{label} ({runner}) missing OK"
        );
    };
    match Command::new("node").args(["-e", &node_runner]).output() {
        Ok(out) => verify("node", out),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if cfg!(target_os = "macos") {
                let out = Command::new("/usr/bin/osascript")
                    .args(["-l", "JavaScript", "-e", iife_body])
                    .output()
                    .expect("osascript fallback on macOS");
                verify("osascript", out);
            } else if std::env::var_os("GITHUB_ACTIONS").is_some() {
                panic!("node is required in GITHUB_ACTIONS CI for {label}: {err}");
            } else {
                eprintln!("skipping {label} in non-macOS/non-CI sandbox without node");
            }
        }
        Err(err) => panic!("failed running node for {label}: {err}"),
    }
}

fn safari_jxa_body_without_objc() -> String {
    SAFARI_JXA_DISPATCH_SCRIPT
        .strip_prefix("ObjC.import(\"Foundation\");")
        .expect("SAFARI_JXA_DISPATCH_SCRIPT must start with ObjC.import")
        .to_string()
}

fn sample_safari_state(app_url: Option<&str>, account: Option<&str>) -> SessionState {
    SessionState {
        project: "mochan-skills".into(),
        task: "CHX-117".into(),
        session_url: "https://gemini.google.com/u/1/app/slug99".into(),
        thread_tag: "[Review:mochan-skills:CHX-117]".into(),
        browser_page_id: Some("safari:91001".into()),
        last_round: "R1".into(),
        updated_at_epoch_secs: 1000,
        archived: false,
        archive_action: None,
        in_progress: false,
        last_round_succeeded: true,
        baseline_count: 0,
        baseline_last_text: String::new(),
        tier: Some("standard".into()),
        bundle_path: None,
        last_mode: Some("Chat".into()),
        safari_app_url: app_url.map(ToOwned::to_owned),
        safari_account: account.map(ToOwned::to_owned),
    }
}

#[test]
fn safari_config_parses_driver_as_str_validates_app_url_and_account_fallback() {
    assert_eq!(
        BrowserDriver::parse("safari").unwrap(),
        BrowserDriver::Safari(SafariDriverConfig::default())
    );
    assert_eq!(
        BrowserDriver::parse("safari-computer-use").unwrap(),
        BrowserDriver::Safari(SafariDriverConfig::default())
    );
    assert_eq!(
        BrowserDriver::Safari(SafariDriverConfig::default()).as_str(),
        "safari"
    );
    assert_eq!(BrowserDriver::Chrome.as_str(), "chrome");
    assert_eq!(BrowserDriver::OrcaBrowser.as_str(), "orca-browser");
    let bad = BrowserDriver::parse("firefox").unwrap_err();
    assert!(
        bad.contains("'orca-browser', 'chrome', or 'safari'"),
        "{bad}"
    );

    assert_eq!(
        normalize_gemini_app_url("").unwrap(),
        "https://gemini.google.com/app"
    );
    assert_eq!(
        normalize_gemini_app_url(" https://gemini.google.com/app/ ").unwrap(),
        "https://gemini.google.com/app"
    );
    assert_eq!(
        normalize_gemini_app_url("https://gemini.google.com/u/1/app/").unwrap(),
        "https://gemini.google.com/u/1/app"
    );
    for invalid in [
        "https://gemini.google.com/app?hl=en",
        "https://gemini.google.com/app#frag",
        "https://gemini.google.com:443/app",
        "https://user:pass@gemini.google.com/app",
        "https://gemini.google.com/u/abc/app",
        "https://gemini.google.com/u/1/app/slug123",
        "https://evil.example/app",
        "http://gemini.google.com/app",
    ] {
        assert!(
            normalize_gemini_app_url(invalid).is_err(),
            "expected rejection for {invalid}"
        );
    }

    assert_eq!(
        extract_gemini_user_slot("https://gemini.google.com/u/1/app"),
        Some("1")
    );
    assert_eq!(
        extract_gemini_user_slot("https://gemini.google.com/u/12/app/thread-xyz"),
        Some("12")
    );
    assert_eq!(
        extract_gemini_user_slot("https://gemini.google.com/app"),
        None
    );

    let tmp = TempDir::new("load_cfg");
    let p_fb = tmp.join("cfg_fallback.json");
    fs::write(
        &p_fb,
        format!(
            r#"{{"drive_root":"{}","driver":"safari","chrome_profile":"reviewer-cn","gemini_app_url":"https://gemini.google.com/u/1/app/"}}"#,
            tmp.join("drive").display()
        ),
    )
    .unwrap();
    let cfg_fb = load_web_config(Some(&p_fb)).unwrap();
    assert_eq!(
        cfg_fb.driver,
        BrowserDriver::Safari(SafariDriverConfig {
            app_url: "https://gemini.google.com/u/1/app".into(),
            account_selector: Some("reviewer-cn".into()),
        })
    );

    let p_override = tmp.join("cfg_override.json");
    fs::write(
        &p_override,
        format!(
            r#"{{"drive_root":"{}","driver":"safari","chrome_profile":"old-acct","safari_account":"work-cn@example.com"}}"#,
            tmp.join("drive").display()
        ),
    )
    .unwrap();
    let cfg_ov = load_web_config(Some(&p_override)).unwrap();
    assert_eq!(
        cfg_ov.effective_safari_config(None).unwrap(),
        SafariDriverConfig {
            app_url: "https://gemini.google.com/app".into(),
            account_selector: Some("work-cn@example.com".into()),
        }
    );

    // effective_safari_config prefers saved state routing even after switching driver to Chrome
    let mut cfg_chrome = cfg_ov.clone();
    cfg_chrome.driver = BrowserDriver::Chrome;
    let saved = sample_safari_state(
        Some("https://gemini.google.com/u/2/app"),
        Some("saved-acct@example.com"),
    );
    assert_eq!(
        cfg_chrome.effective_safari_config(Some(&saved)).unwrap(),
        SafariDriverConfig {
            app_url: "https://gemini.google.com/u/2/app".into(),
            account_selector: Some("saved-acct@example.com".into()),
        }
    );

    // Unverified routing when neither state nor current driver provides Safari routing
    let missing_routing = sample_safari_state(None, None);
    let err = cfg_chrome
        .effective_safari_config(Some(&missing_routing))
        .unwrap_err();
    assert!(
        err.contains("SAFARI_STATE_ROUTING_UNVERIFIED"),
        "unexpected error: {err}"
    );
}

#[cfg(unix)]
#[test]
fn run_safari_jxa_op_exit_zero_keywords_safe_exit_one_detected_and_errors_redacted() {
    let tmp = TempDir::new("jxa_pipe");
    let make_cfg = |osa: PathBuf| WebConfig {
        drive_root: tmp.join("drive"),
        state_dir: tmp.join("state"),
        skill_src_dir: None,
        orca_bin: tmp.join("noop"),
        driver: BrowserDriver::Safari(SafariDriverConfig::default()),
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths {
            osascript_bin: osa,
            open_bin: tmp.join("noop"),
            local_state_path: None,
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
    };

    // 1) Exit 0 containing Apple Events keywords in payload must NOT false-trigger disabled error
    let osa_ok = tmp.join("osa-ok.sh");
    write_exec(
        &osa_ok,
        r#"#!/bin/sh
printf '%s\n' '{"ok":true,"text":"Allow JavaScript from Apple Events / 允许来自 Apple 事件的 JavaScript"}'
"#,
    );
    let ok_val = run_safari_jxa_op(&make_cfg(osa_ok), &["poll_turn"]).unwrap();
    assert_eq!(ok_val["ok"], true);

    // 2) Exit 1 with Safari zh-CN / en disabled message -> SAFARI_APPLE_EVENTS_JS_DISABLED
    for (idx, msg) in [
        "execution error: Safari got an error: 允许来自 Apple 事件的 JavaScript 未开启",
        "execution error: You must enable the 'Allow JavaScript from Apple Events' option in Safari's Develop menu",
    ]
    .iter()
    .enumerate()
    {
        let osa_dis = tmp.join(&format!("osa-dis-{idx}.sh"));
        write_exec(&osa_dis, &format!("#!/bin/sh\necho \"{msg}\" >&2\nexit 1\n"));
        let err = run_safari_jxa_op(&make_cfg(osa_dis), &["preflight"]).unwrap_err();
        assert_eq!(err.code, "SAFARI_APPLE_EVENTS_JS_DISABLED");
        assert_eq!(err.session_state, WebSessionState::NotStarted);
    }

    // 3) Exit 1 generic error must redact raw stderr/stdout content
    let osa_fail = tmp.join("osa-fail.sh");
    write_exec(
        &osa_fail,
        "#!/bin/sh\necho 'SENSITIVE_STDERR_SECRET_TOKEN_991' >&2\nexit 1\n",
    );
    let fail_err = run_safari_jxa_op(&make_cfg(osa_fail), &["baseline"]).unwrap_err();
    assert_eq!(fail_err.code, "SAFARI_OSASCRIPT_FAILED");
    assert!(fail_err.message.contains("baseline"));
    assert!(
        !fail_err
            .message
            .contains("SENSITIVE_STDERR_SECRET_TOKEN_991")
    );

    // 4) Exit 0 invalid JSON must redact raw stdout payload
    let osa_bad = tmp.join("osa-bad-json.sh");
    write_exec(
        &osa_bad,
        "#!/bin/sh\nprintf '%s\\n' 'NOT_JSON_SENSITIVE_BODY_772'\n",
    );
    let json_err = run_safari_jxa_op(&make_cfg(osa_bad), &["poll_turn"]).unwrap_err();
    assert_eq!(json_err.code, "SAFARI_INVALID_JSON");
    assert!(json_err.message.contains("poll_turn"));
    assert!(!json_err.message.contains("NOT_JSON_SENSITIVE_BODY_772"));
}

#[cfg(unix)]
#[test]
fn apple_events_js_disabled_always_exits_4_even_when_fallback_flags_enabled() {
    let tmp = TempDir::new("exit4_matrix");
    let repo = tmp.join("repo");
    init_repo(&repo);
    let noop = tmp.join("noop.sh");
    write_exec(&noop, "#!/bin/sh\nexit 0\n");
    let local_state = tmp.join("Local State");
    fs::write(
        &local_state,
        r#"{"profile":{"info_cache":{"Profile 2":{"name":"Work","user_name":"reviewer-cn@example.com"}}}}"#,
    )
    .unwrap();

    let safari_dis = tmp.join("osa-safari-dis.sh");
    write_exec(
        &safari_dis,
        "#!/bin/sh\necho 'Safari got an error: 允许来自 Apple 事件的 JavaScript' >&2\nexit 1\n",
    );
    let chrome_dis = tmp.join("osa-chrome-dis.sh");
    write_exec(
        &chrome_dis,
        "#!/bin/sh\necho 'Google Chrome got an error: 允许 Apple 事件中的 JavaScript (12)' >&2\nexit 1\n",
    );

    let cases = [
        (
            "safari",
            BrowserDriver::Safari(SafariDriverConfig::default()),
            safari_dis,
            "SAFARI_APPLE_EVENTS_JS_DISABLED",
        ),
        (
            "chrome",
            BrowserDriver::Chrome,
            chrome_dis,
            "CHROME_APPLE_EVENTS_JS_DISABLED",
        ),
    ];

    for (label, drv, osa, expected_code) in cases {
        for cfg_fb in [false, true] {
            for req_fb in [false, true] {
                let state_dir = tmp.join(&format!("st-{label}-{cfg_fb}-{req_fb}"));
                let cfg = WebConfig {
                    drive_root: tmp.join("drive"),
                    state_dir,
                    skill_src_dir: None,
                    orca_bin: noop.clone(),
                    driver: drv.clone(),
                    chrome_profile: (label == "chrome").then(|| "reviewer-cn".to_string()),
                    chrome_runtime: ChromeRuntimePaths {
                        osascript_bin: osa.clone(),
                        open_bin: noop.clone(),
                        local_state_path: Some(local_state.clone()),
                    },
                    gemini_model: "Carbon".into(),
                    gemini_mode: "auto".into(),
                    gemini_thinking: Some("auto".into()),
                    gemini_thinking_by_tier: None,
                    skill_handle: "@adaptive-review".into(),
                    task_timeout_secs: 5,
                    poll_interval_ms: 20,
                    fallback_on_web_error: cfg_fb,
                    archive_fallback: ArchiveFallback::Notebook,
                    stale_archive_days: 3,
                };
                let req = WebReviewRequest {
                    repo: repo.clone(),
                    source: DiffSource::Range("main...HEAD".into()),
                    project: "mochan-skills".into(),
                    task: format!("T-{label}-{cfg_fb}-{req_fb}"),
                    round: "R1".into(),
                    tier_override: Some(ReviewTier::Standard),
                    contract_file: None,
                    force_web: true,
                    allow_local_fallback: req_fb,
                };
                let fail = run_web_review_detailed(&cfg, &req)
                    .expect_err("APPLE_EVENTS_JS_DISABLED must never silently fallback");
                assert_eq!(fail.exit_code, 4);
                assert_eq!(fail.error_code.as_deref(), Some(expected_code));
                assert!(fail.requires_main_session_confirmation);
            }
        }
    }

    // Verify StillRunning still exits 5 even with fallback flags enabled
    let osa_still = tmp.join("osa-still.sh");
    write_exec(
        &osa_still,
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
  verify_sent) printf '%s\n' '{"ok":true,"submitted":true}' ;;
  poll_turn) printf '%s\n' '{"ready":false,"isGenerating":true,"hasStopOrAnswerBtn":true,"domBusy":true,"hasFinishedControls":false,"hasMarkers":false,"isNewTurn":true,"uiError":"","textLen":10,"thinkingLen":0,"progressLen":10,"authBlocked":false,"url":"https://gemini.google.com/u/1/app/live5","text":""}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"#,
    );
    let mock_orca_still = tmp.join("orca-still.sh");
    write_exec(
        &mock_orca_still,
        r#"#!/bin/sh
case "$2" in
  get-app-state) printf '%s\n' '{"ok":true,"result":{"snapshot":{"disabledElementIndexes":[],"treeText":"42 button 发送"}}}' ;;
  click) printf '%s\n' '{"ok":true,"result":{"clicked":true}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"#,
    );
    let cfg_still = WebConfig {
        drive_root: tmp.join("drive"),
        state_dir: tmp.join("st-still"),
        skill_src_dir: None,
        orca_bin: mock_orca_still,
        driver: BrowserDriver::Safari(SafariDriverConfig {
            app_url: "https://gemini.google.com/u/1/app".into(),
            account_selector: Some("reviewer-cn".into()),
        }),
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths {
            osascript_bin: osa_still,
            open_bin: noop,
            local_state_path: None,
        },
        gemini_model: "Carbon".into(),
        gemini_mode: "auto".into(),
        gemini_thinking: Some("auto".into()),
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".into(),
        task_timeout_secs: 1,
        poll_interval_ms: 20,
        fallback_on_web_error: true,
        archive_fallback: ArchiveFallback::Notebook,
        stale_archive_days: 3,
    };
    let req_still = WebReviewRequest {
        repo,
        source: DiffSource::Range("main...HEAD".into()),
        project: "mochan-skills".into(),
        task: "T-STILL-5".into(),
        round: "R1".into(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: true,
    };
    let still_fail = run_web_review_detailed(&cfg_still, &req_still).unwrap_err();
    assert_eq!(still_fail.exit_code, 5);
    assert_eq!(
        still_fail.session_state,
        Some(WebSessionState::StillRunning)
    );
}

#[test]
fn real_safari_jxa_dispatch_enforces_single_tab_origin_slot_delayed_email_and_zero_foreign_js() {
    let js_script = safari_jxa_body_without_objc();
    run_js_harness(
        "safari_jxa_guard_invariants",
        &format!(
            r#"(() => {{
const delay = () => {{}};
const ObjC = {{ import() {{}}, unwrap: x => x }};
const $ = {{ NSData: {{ dataWithContentsOfFile: () => ({{ isNil: () => false, base64EncodedStringWithOptions: () => "IyB0ZXN0" }}) }} }};
{js_script}
function makeEnv(windowsSpec) {{
  const jsCallLog = [];
  let clickCount = 0;
  let uploadCount = 0;
  const wins = windowsSpec.map(ws => {{
    const tabs = ws.tabs.map(ts => {{
      let curUrl = ts.url;
      let calls = 0;
      const base = {{
        _spec: ts,
        _nextInfo() {{
          const seq = ts.infoSeq || [ts.info || {{ hasUi: true, pageAuthBlocked: false, emails: [], busyGenerating: false }}];
          const item = seq[Math.min(calls, seq.length - 1)];
          calls++;
          return item;
        }},
      }};
      return new Proxy(base, {{
        get(target, prop) {{
          if (prop === "url") return () => curUrl;
          return target[prop];
        }},
        set(target, prop, val) {{
          if (prop === "url") {{
            curUrl = ts.redirectTo !== undefined ? ts.redirectTo : val;
            return true;
          }}
          target[prop] = val;
          return true;
        }},
      }});
    }});
    return {{ id: () => ws.id, tabs: () => tabs }};
  }});
  const safari = {{
    running: () => true,
    windows: () => wins,
    doJavaScript(code, opts) {{
      const rawTab = opts && opts.in;
      jsCallLog.push({{ url: rawTab ? rawTab.url() : "", code: String(code).slice(0, 120) }});
      if (String(code).includes("new DataTransfer")) {{ uploadCount++; return JSON.stringify({{ ok: true, bytes: 6, prePreviews: 0 }}); }}
      if (String(code).includes("send message")) {{ clickCount++; return JSON.stringify({{ ok: true, clicked: true }}); }}
      if (String(code).includes("pageAuthBlocked")) {{ return JSON.stringify(rawTab._nextInfo()); }}
      if (String(code).includes("/*__arNavMark*/")) return "marked";
      if (String(code).includes("/*__arNavReady*/")) return JSON.stringify({{ stale: false, done: true, ui: true }});
      if (String(code).includes("readyState")) return false;
      if (String(code).includes("document.querySelector(")) return true;
      return JSON.stringify({{ ok: true }});
    }},
  }};
  globalThis.Application = () => safari;
  return {{ jsCallLog, getClicks: () => clickCount, getUploads: () => uploadCount }};
}}

// 1) Non-Gemini window -> 0 doJavaScript, 0 uploads, 0 clicks
let env = makeEnv([{{ id: 101, tabs: [{{ url: "https://example.com/bank" }}] }}]);
let r = JSON.parse(run(["verify_target", "101", "1", "reviewer-cn", "", "1"]));
if (r.ok || env.jsCallLog.length !== 0) throw new Error("non_gemini_verify: " + JSON.stringify({{ r, log: env.jsCallLog }}));
r = JSON.parse(run(["upload_datatransfer", "101", "/tmp/x.md", "x.md", "1", "reviewer-cn", ""]));
if (r.ok || env.jsCallLog.length !== 0 || env.getUploads() !== 0) throw new Error("non_gemini_upload: " + JSON.stringify(r));
r = JSON.parse(run(["insert_prompt", "101", "@adaptive-review", "hello", "1", "reviewer-cn", ""]));
if (r.ok || env.jsCallLog.length !== 0) throw new Error("non_gemini_insert: " + JSON.stringify(r));
r = JSON.parse(run(["click_send_fallback", "101", "1", "reviewer-cn", ""]));
if (r.ok || r.error !== "unknown_jxa_op:click_send_fallback" || env.jsCallLog.length !== 0 || env.getClicks() !== 0) throw new Error("click_send_fallback_removed: " + JSON.stringify(r));

// 2) accounts.google.com login origin -> authBlocked with 0 doJavaScript
env = makeEnv([{{ id: 102, tabs: [{{ url: "https://accounts.google.com/ServiceLogin" }}] }}]);
r = JSON.parse(run(["verify_target", "102", "1", "reviewer-cn", "", "1"]));
if (r.ok || r.error_code !== "WEB_AUTH_OR_CAPTCHA" || env.jsCallLog.length !== 0) throw new Error("login_origin: " + JSON.stringify(r));

// 3) Specified wantWin mutated to multi-tab -> rejected with 0 doJavaScript
env = makeEnv([{{ id: 103, tabs: [
  {{ url: "https://gemini.google.com/u/1/app", info: {{ hasUi: true, pageAuthBlocked: false, emails: ["reviewer-cn@example.com"], busyGenerating: false }} }},
  {{ url: "https://example.com/second" }}
] }}]);
r = JSON.parse(run(["verify_target", "103", "1", "reviewer-cn", "", "1"]));
if (r.ok || r.error_code !== "WEB_TAB_URL_DRIFTED" || env.jsCallLog.length !== 0) throw new Error("multi_tab: " + JSON.stringify(r));

// 4) Cross-origin drift after goto_url -> rejected with 0 JS on drifted origin
env = makeEnv([{{ id: 104, tabs: [{{
  url: "https://gemini.google.com/u/1/app",
  redirectTo: "https://evil.example/phish",
  info: {{ hasUi: true, pageAuthBlocked: false, emails: ["reviewer-cn@example.com"], busyGenerating: false }}
}}] }}]);
r = JSON.parse(run(["goto_url", "104", "https://gemini.google.com/u/1/app/slug1", "1", "reviewer-cn", "0"]));
const foreignJs = env.jsCallLog.filter(x => x.url.includes("evil.example"));
if (r.ok || foreignJs.length !== 0) throw new Error("goto_drift: " + JSON.stringify({{ r, foreignJs }}));

// 5) Delayed email hydration succeeds (empty x3 -> hydrated on 4th)
env = makeEnv([{{ id: 105, tabs: [{{
  url: "https://gemini.google.com/u/1/app",
  infoSeq: [
    {{ hasUi: true, pageAuthBlocked: false, emails: [], busyGenerating: false }},
    {{ hasUi: true, pageAuthBlocked: false, emails: [], busyGenerating: false }},
    {{ hasUi: true, pageAuthBlocked: false, emails: [], busyGenerating: false }},
    {{ hasUi: true, pageAuthBlocked: false, emails: ["Google 账号 reviewer-cn@example.com"], busyGenerating: false }},
  ]
}}] }}]);
r = JSON.parse(run(["verify_target", "105", "1", "reviewer-cn", "", "1"]));
if (!r.ok) throw new Error("delayed_email_ok: " + JSON.stringify(r));

// 6) Email hydration timeout -> MUST reject even though slot matches
env = makeEnv([{{ id: 106, tabs: [{{
  url: "https://gemini.google.com/u/1/app",
  info: {{ hasUi: true, pageAuthBlocked: false, emails: [], busyGenerating: false }}
}}] }}]);
r = JSON.parse(run(["verify_target", "106", "1", "reviewer-cn", "", "1"]));
if (r.ok || r.error_code !== "SAFARI_ACCOUNT_MISMATCH") throw new Error("email_timeout_reject: " + JSON.stringify(r));

// 7) Slot vs email conflict: wrong slot even with right email -> 0 JS & rejected; right slot + wrong email -> rejected
env = makeEnv([{{ id: 107, tabs: [{{
  url: "https://gemini.google.com/u/2/app",
  info: {{ hasUi: true, pageAuthBlocked: false, emails: ["reviewer-cn@example.com"], busyGenerating: false }}
}}] }}]);
r = JSON.parse(run(["verify_target", "107", "1", "reviewer-cn", "", "1"]));
if (r.ok || r.error !== "slot_mismatch" || env.jsCallLog.length !== 0) throw new Error("slot_conflict: " + JSON.stringify({{ r, log: env.jsCallLog }}));

env = makeEnv([{{ id: 108, tabs: [{{
  url: "https://gemini.google.com/u/1/app",
  info: {{ hasUi: true, pageAuthBlocked: false, emails: ["other-user@example.com"], busyGenerating: false }}
}}] }}]);
r = JSON.parse(run(["verify_target", "108", "1", "reviewer-cn", "", "1"]));
if (r.ok || r.error_code !== "SAFARI_ACCOUNT_MISMATCH") throw new Error("email_conflict: " + JSON.stringify(r));

// 8) Busy window rejected on write ops, allowed on read-only poll_turn
env = makeEnv([{{ id: 109, tabs: [{{
  url: "https://gemini.google.com/u/1/app/slug9",
  info: {{ hasUi: true, pageAuthBlocked: false, emails: ["reviewer-cn@example.com"], busyGenerating: true }}
}}] }}]);
r = JSON.parse(run(["verify_target", "109", "1", "reviewer-cn", "slug9", "1"]));
if (r.ok || r.error_code !== "SAFARI_WINDOW_BUSY") throw new Error("busy_write_reject: " + JSON.stringify(r));
r = JSON.parse(run(["poll_turn", "109", "({{ ready: false, isGenerating: true }})", "1", "reviewer-cn", "slug9"]));
if (r.ok === false) throw new Error("busy_poll_allow: " + JSON.stringify(r));

return "OK";
}})()"#
        ),
    );
}

#[test]
fn real_safari_jxa_r2_history_hydration_waits_for_non_empty_stable_model_response_and_blocks_stale_r1()
 {
    let js_script = safari_jxa_body_without_objc();
    run_js_harness(
        "safari_jxa_r2_history_hydration",
        &format!(
            r#"(() => {{
const delay = () => {{}};
const ObjC = {{ import() {{}}, unwrap: x => x }};
{js_script}
const R1_JSON = "R1 review\n<<<REVIEW_JSON_START>>>\n```json\n{{\"decision\":\"REQUEST_CHANGES\"}}\n```\n<<<REVIEW_JSON_END>>>";
function runHydration(samples, tabUrl) {{
  let idx = 0;
  let curUrl = "https://gemini.google.com/u/1/app";
  const rawTab = new Proxy({{}}, {{
    get(_, prop) {{
      if (prop === "url") return () => curUrl;
      return undefined;
    }},
    set(_, prop, val) {{
      if (prop === "url") {{
        curUrl = tabUrl || val;
        return true;
      }}
      return true;
    }},
  }});
  const safari = {{
    running: () => true,
    windows: () => [{{ id: () => 201, tabs: () => [rawTab] }}],
    doJavaScript(code) {{
      if (String(code).includes("pageAuthBlocked") && !String(code).includes("__arHistorySample")) {{
        return JSON.stringify({{ hasUi: true, pageAuthBlocked: false, emails: ["reviewer-cn@example.com"], busyGenerating: false }});
      }}
      if (String(code).includes("__arHistorySample")) {{
        const s = samples[Math.min(idx, samples.length - 1)];
        idx++;
        return JSON.stringify(s);
      }}
      if (String(code).includes("/*__arNavMark*/")) return "marked";
      if (String(code).includes("/*__arNavReady*/")) return JSON.stringify({{ stale: false, done: true, ui: true }});
      if (String(code).includes("readyState")) return false;
      if (String(code).includes("document.querySelector(")) return true;
      return JSON.stringify({{ ok: true }});
    }},
  }};
  globalThis.Application = () => safari;
  return {{ res: JSON.parse(run(["goto_url", "201", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"])), samplesRead: idx }};
}}

// 1) user-query only -> empty model-response -> busy -> R1 first sight -> R1 second stable sample
const okRun = runHydration([
  {{ count: 0, lastText: "", domBusy: false, busyGenerating: false, pageAuthBlocked: false }},
  {{ count: 1, lastText: "", domBusy: false, busyGenerating: false, pageAuthBlocked: false }},
  {{ count: 1, lastText: "R1 partial", domBusy: true, busyGenerating: false, pageAuthBlocked: false }},
  {{ count: 1, lastText: R1_JSON, domBusy: false, busyGenerating: false, pageAuthBlocked: false }},
  {{ count: 1, lastText: R1_JSON, domBusy: false, busyGenerating: false, pageAuthBlocked: false }},
]);
if (!okRun.res.ok || okRun.res.baselineCount !== 1 || okRun.res.lastText !== R1_JSON || okRun.samplesRead < 5) {{
  throw new Error("r2_hydration_ok: " + JSON.stringify(okRun));
}}
// Ensure stale R1 text equals baseline (so poll_turn isNewTurn stays false until R2 appears)
const isNewTurnForStaleR1 = (1 > okRun.res.baselineCount) || (R1_JSON.length > 0 && R1_JSON !== okRun.res.lastText);
if (isNewTurnForStaleR1) throw new Error("stale_r1_must_not_be_new_turn");

// 2) Timeout when response remains empty -> SAFARI_HISTORY_HYDRATION_TIMEOUT
const toRun = runHydration([
  {{ count: 0, lastText: "", domBusy: false, busyGenerating: false, pageAuthBlocked: false }},
]);
if (toRun.res.ok || toRun.res.error_code !== "SAFARI_HISTORY_HYDRATION_TIMEOUT") {{
  throw new Error("r2_hydration_timeout: " + JSON.stringify(toRun));
}}

// 3) Slug drift during navigation -> WEB_TAB_URL_DRIFTED
const driftRun = runHydration(
  [{{ count: 1, lastText: R1_JSON, domBusy: false, busyGenerating: false, pageAuthBlocked: false }}],
  "https://gemini.google.com/u/1/app/other-slug"
);
if (driftRun.res.ok || driftRun.res.error_code !== "WEB_TAB_URL_DRIFTED") {{
  throw new Error("r2_hydration_drift: " + JSON.stringify(driftRun));
}}

return "OK";
}})()"#
        ),
    );
}

#[path = "support/chx117_navigation.rs"]
mod navigation;
