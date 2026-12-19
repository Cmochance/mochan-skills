//! CHX-155 integration tests covering bilingual Helium/model matching, per-round model switching
//! (including R1 override revert on R2), project-level pinned Tasks thread pre-slug reservation
//! and positive 5-way ownership proof, Safari zero-focus launch & native submit (`send_unconfirmed`
//! non-duplicate reentry), 11-template refusal classifier, 20-code exit-4 non-downgradable matrix,
//! cross-driver stale sweeper, bounded pipes, Unix live-PID >900s lock guard, and `--max-bundle-bytes`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ar_route::bundle::{
    BundleRequest, HARD_CAP_MAX_BUNDLE_BYTES, MIN_MAX_BUNDLE_BYTES, build_review_bundle,
    validate_max_bundle_bytes,
};
use ar_route::config::{
    ArchiveFallback, BrowserDriver, ChromeRuntimePaths, SafariDriverConfig, WebConfig,
    is_carbon_model, load_web_config_with_extras,
};
use ar_route::diff::DiffSource;
use ar_route::gemini_models::is_canned_safety_refusal_text;
use ar_route::orca_exec::{BrowserLockGuard, WebSessionState};
use ar_route::orca_poll::{PollStepOutcome, ResponseBaseline, TurnPollTracker, build_poll_turn_js};
use ar_route::orca_snapshot::{
    model_picker_keywords_excluding, normalize_model_keyword, picker_shows_model_and_thinking,
    text_matches_model_keyword,
};
use ar_route::project_thread::{
    PendingProjectTurn, ProjectThreadRecord, build_gemini_prompt_for_turn, format_turn_marker,
    normalize_composer_readback, read_project_thread, release_project_turn_if_owned,
    validate_project_thread_routing, verify_shared_turn_ownership, write_project_thread,
};
use ar_route::router::ReviewTier;
use ar_route::safari_jxa_script::SAFARI_JXA_DISPATCH_SCRIPT;
use ar_route::web_gemini::{
    WebReviewMode, WebReviewOverrides, WebReviewRequest, WebWaitRequest, archive_web_session,
    run_web_review_detailed, run_web_review_with_overrides, wait_web_review_detailed,
};
use ar_route::web_state::{
    SessionState, now_epoch_secs, read_session_state, state_file_path, sweep_stale_sessions,
    write_session_state,
};
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ar-chx155-{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.path.join(rel)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn safari_jxa_body_without_objc() -> String {
    SAFARI_JXA_DISPATCH_SCRIPT.replacen("ObjC.import(\"Foundation\");", "", 1)
}

fn run_js_harness(label: &str, script: &str) {
    match Command::new("node").args(["-e", script]).output() {
        Ok(out) => {
            assert!(
                out.status.success(),
                "{label} JS harness failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                "OK",
                "{label} JS harness did not output OK"
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if cfg!(target_os = "macos") || std::env::var_os("GITHUB_ACTIONS").is_some() {
                panic!("node is required on macOS / GITHUB_ACTIONS CI for {label}: {err}");
            }
            eprintln!("skipping {label} JS harness in non-macOS/non-CI sandbox without node");
        }
        Err(err) => panic!("failed running node for {label}: {err}"),
    }
}

#[cfg(unix)]
fn write_exec(path: &Path, body: &str) {
    use std::io::Write;
    use std::process::Stdio;
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    // Write in a short-lived child so no sibling thread's fork() in the test runner
    // can inherit a writable fd and trigger Linux ETXTBSY (os error 26).
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn /bin/sh to write mock script");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    assert!(
        child.wait().unwrap().success(),
        "failed writing mock script {}",
        path.display()
    );
}

#[cfg(unix)]
fn init_git_repo(repo: &Path) {
    fs::create_dir_all(repo.join("src")).unwrap();
    let git = |args: &[&str]| {
        let st = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            st.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&st.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Tester"]);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    git(&["checkout", "-q", "-b", "feat/test"]);
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn base() -> i32 { 2 }\npub fn added(x: i32) -> i32 { x + 1 }\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "feat"]);
}

#[cfg(unix)]
fn safari_u1_driver() -> BrowserDriver {
    BrowserDriver::Safari(SafariDriverConfig {
        app_url: "https://gemini.google.com/u/1/app".to_string(),
        account_selector: Some("reviewer-cn".to_string()),
    })
}

#[cfg(unix)]
fn make_cfg(
    tmp: &TempDir,
    driver: BrowserDriver,
    state_dir: PathBuf,
    orca_bin: PathBuf,
    osascript_bin: PathBuf,
    open_bin: PathBuf,
) -> WebConfig {
    let drive_root = tmp.join("drive");
    fs::create_dir_all(&drive_root).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    let ls = tmp.join("Local State");
    if !ls.exists() {
        fs::write(
            &ls,
            r#"{"profile":{"info_cache":{"Profile 1":{"name":"Reviewer","user_name":"reviewer-cn@example.com"}}}}"#,
        )
        .unwrap();
    }
    WebConfig {
        drive_root,
        state_dir,
        skill_src_dir: None,
        orca_bin,
        driver,
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths {
            osascript_bin,
            open_bin,
            local_state_path: Some(ls),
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
fn make_req(repo: &Path, task: &str, round: &str, tier: ReviewTier) -> WebReviewRequest {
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
fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ar-route"))
}

// ============================================================================
// Group 1: Bilingual Helium / Carbon / Neon normalization & JXA picker matching
// ============================================================================
#[test]
fn bilingual_helium_carbon_neon_normalization_and_picker_matching_in_rust_and_jxa() {
    for (raw, want) in [
        ("Carbon", "carbon"),
        ("Gemini 4 Carbon", "carbon"),
        ("碳", "carbon"),
        ("Gemini 碳", "carbon"),
        ("Neon", "neon"),
        ("氖", "neon"),
        ("Gemini Helium", "helium"),
        ("Helium", "helium"),
        ("氦", "helium"),
        ("Hydrogen", "hydrogen"),
        ("氢", "hydrogen"),
        ("Argon", "argon"),
        ("氩", "argon"),
    ] {
        assert_eq!(normalize_model_keyword(raw), want, "raw={raw}");
    }
    assert!(is_carbon_model("碳"));
    assert!(is_carbon_model("Gemini 4 Carbon"));
    assert!(!is_carbon_model("Helium"));
    assert!(!is_carbon_model("氦"));

    assert!(text_matches_model_keyword(
        "打开模式选择器，当前模式为“氦”",
        "Gemini Helium"
    ));
    assert!(text_matches_model_keyword(
        "Current mode: Carbon High",
        "碳"
    ));
    assert!(picker_shows_model_and_thinking(
        r#"- button "打开模式选择器，当前模式为“碳 高”" [ref=e1]"#,
        "Carbon",
        "high"
    ));
    let excl_helium = model_picker_keywords_excluding("氦");
    assert!(!excl_helium.contains(&"helium") && !excl_helium.contains(&"氦"));
    assert!(excl_helium.contains(&"carbon") && excl_helium.contains(&"碳"));

    // Verify JXA `selectModelInPicker` inlines bilingual aliases into page DOM execution context
    let js_script = safari_jxa_body_without_objc();
    run_js_harness(
        "bilingual_jxa_picker",
        &format!(
            r#"(() => {{
const delay = () => {{}};
const ObjC = {{ import() {{}}, unwrap: x => x }};
{js_script}
if (normalizeModelKw("Gemini Helium") !== "helium") throw new Error("helium_norm");
if (normalizeModelKw("氦") !== "helium") throw new Error("zh_helium_norm");
if (normalizeModelKw("碳") !== "carbon") throw new Error("zh_carbon_norm");
if (normalizeModelKw("氖") !== "neon") throw new Error("zh_neon_norm");

// Run selectModelInPicker against a simulated DOM page executed in isolated Function() (no outer JXA scope)
function runIsolatedPage(pickerLabel, menuItems, clickUpdatesLabelTo) {{
  let curLabel = pickerLabel;
  let pickerClicks = 0;
  let itemClicks = 0;
  let openAttempt = 0;
  const t = {{
    execute({{ javascript }}) {{
      const doc = {{
        querySelector(sel) {{
          if (String(sel).includes("模式选择器") || String(sel).includes("bard-mode-menu-button")) {{
            return {{
              getAttribute: (k) => k === "aria-label" ? curLabel : null,
              click: () => {{ pickerClicks++; openAttempt++; }},
            }};
          }}
          return null;
        }},
        querySelectorAll(sel) {{
          if (String(sel).includes("menuitemradio")) {{
            const list = typeof menuItems === "function" ? menuItems(openAttempt) : menuItems;
            return list.map(lbl => ({{
              innerText: lbl,
              getAttribute: () => lbl,
              click: () => {{ itemClicks++; if (clickUpdatesLabelTo) curLabel = clickUpdatesLabelTo; }},
            }}));
          }}
          return [];
        }},
        dispatchEvent() {{}},
      }};
      return new Function("document", "KeyboardEvent", "return (" + javascript + ")")(doc, function() {{}});
    }}
  }};
  return {{ t, getPickerClicks: () => pickerClicks, getItemClicks: () => itemClicks }};
}}

// 1) Already active ("氦" matches "helium") -> 0 clicks
let env1 = runIsolatedPage("打开模式选择器，当前模式为“氦”", [], null);
let r1 = selectModelInPicker(env1.t, PICKER_JS, "helium");
if (!r1.ok || !r1.alreadyActive || env1.getPickerClicks() !== 0 || env1.getItemClicks() !== 0) {{
  throw new Error("already_active_failed: " + JSON.stringify(r1));
}}

// 2) Needs 2nd expand retry (1st expand empty, 2nd expand shows "氦 快速")
let env2 = runIsolatedPage("打开模式选择器，当前模式为“碳”", (n) => n < 2 ? [] : ["碳", "氦 快速"], "打开模式选择器，当前模式为“氦”");
let r2 = selectModelInPicker(env2.t, PICKER_JS, "helium");
if (!r2.ok || env2.getPickerClicks() < 2 || env2.getItemClicks() !== 1) {{
  throw new Error("retry_expand_failed: " + JSON.stringify({{ r2, p: env2.getPickerClicks(), i: env2.getItemClicks() }}));
}}

// 3) Missing option includes `(seen: ...)` diagnostic
let env3 = runIsolatedPage("打开模式选择器，当前模式为“碳”", ["碳", "氖"], null);
let r3 = selectModelInPicker(env3.t, PICKER_JS, "helium");
if (r3.ok || !String(r3.error).includes("(seen:")) {{
  throw new Error("missing_seen_diag: " + JSON.stringify(r3));
}}

process.stdout.write("OK");
}})()"#
        ),
    );
}

// ============================================================================
// Group 2: Per-round model overrides & R1 override revert to default on R2 (all 3 drivers)
// ============================================================================
#[cfg(unix)]
#[test]
fn per_round_model_overrides_and_r1_override_reverts_to_default_on_r2_across_all_three_drivers() {
    let tmp = TempDir::new("per_round_models");
    let repo = tmp.join("repo");
    init_git_repo(&repo);
    let noop = tmp.join("noop.sh");
    write_exec(&noop, "#!/bin/sh\nexit 0\n");

    // Config extras parsing: gemini_r2_model, gemini_mode_by_tier, explicit none vs default
    let cfg_path = tmp.join("cfg-extras.json");
    fs::write(
        &cfg_path,
        json!({
            "drive_root": tmp.join("drive"),
            "state_dir": tmp.join("st-extras"),
            "gemini_model": "Carbon",
            "gemini_r2_model": "Neon",
            "gemini_mode_by_tier": { "standard": "Tasks", "thorough": "Chat" },
            "reuse_project_thread": true,
            "max_bundle_bytes": 1_048_576
        })
        .to_string(),
    )
    .unwrap();
    let (_cfg_ex, extras) = load_web_config_with_extras(Some(&cfg_path)).unwrap();
    assert_eq!(extras.gemini_r2_model.as_deref(), Some("Neon"));
    assert!(extras.reuse_project_thread);
    assert_eq!(extras.max_bundle_bytes, Some(1_048_576));
    assert!(!extras.gemini_thinking_explicit_none);

    // 1) Safari: Base Neon -> R1 --model Carbon (persists last_model=Carbon) -> R2 no override reverts to Neon!
    let saf_log = tmp.join("saf-model.log");
    let saf_osa = tmp.join("saf-osa.sh");
    write_exec(
        &saf_osa,
        &r###"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "SAF:$1|$2|$3|$4|$5" >> "__LOG__"
case "$1" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"71001","url":"https://gemini.google.com/u/1/app","email":"reviewer-cn@example.com"}' ;;
  prepare_chat) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/u/1/app"}' ;;
  goto_url) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/u/1/app/saf-m1","baselineCount":1,"lastText":"R1 body"}' ;;
  set_model|set_thinking) printf '%s\n' '{"ok":true}' ;;
  baseline) printf '%s\n' '{"ok":true,"baselineCount":0,"lastText":""}' ;;
  upload_datatransfer) printf '%s\n' '{"ok":true,"attached":true}' ;;
  prepare_composer) printf '%s\n' '{"ok":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_composer) printf '%s\n' '{"ok":true,"matched":true,"attached":true}' ;;
  insert_prompt) printf '%s\n' '{"ok":true,"hasChip":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_target) printf '%s\n' '{"ok":true,"winId":"71001","url":"https://gemini.google.com/u/1/app"}' ;;
  verify_sent) printf '%s\n' '{"ok":true,"submitted":true}' ;;
  poll_turn) printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":80,"thinkingLen":0,"progressLen":80,"modelResponseCount":2,"userQueryCount":2,"lastUserQueryText":"[Review:mochan-skills:M-SAF] [Turn:M-SAF:R2] adaptive-review","authBlocked":false,"url":"https://gemini.google.com/u/1/app/saf-m1","text":"OK\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"###
        .replace("__LOG__", &saf_log.display().to_string()),
    );
    let saf_orca = tmp.join("saf-orca.sh");
    write_exec(
        &saf_orca,
        r#"#!/bin/sh
case "$2" in
  get-app-state) printf '%s\n' '{"ok":true,"result":{"snapshot":{"disabledElementIndexes":[],"treeText":"42 button 发送"}}}' ;;
  click) printf '%s\n' '{"ok":true,"result":{"clicked":true}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"#,
    );
    let st_saf = tmp.join("st-saf");
    let mut cfg_saf = make_cfg(
        &tmp,
        safari_u1_driver(),
        st_saf.clone(),
        saf_orca,
        saf_osa,
        noop.clone(),
    );
    cfg_saf.gemini_model = "Neon".to_string();
    cfg_saf.gemini_thinking = None;

    let ov_r1 = WebReviewOverrides {
        model_override: Some("Carbon".to_string()),
        ..Default::default()
    };
    let out1 = run_web_review_with_overrides(
        &cfg_saf,
        &make_req(&repo, "M-SAF", "R1", ReviewTier::Standard),
        &ov_r1,
    )
    .expect("Safari R1 with --model Carbon");
    assert_eq!(out1.mode, WebReviewMode::WebCompleted);

    fs::write(&saf_log, "").unwrap();
    // R2 with NO overrides -> must revert from persisted last_model="Carbon" back to cfg.gemini_model="Neon"!
    let out2 = run_web_review_with_overrides(
        &cfg_saf,
        &make_req(&repo, "M-SAF", "R2", ReviewTier::Standard),
        &WebReviewOverrides::default(),
    )
    .expect("Safari R2 revert to Neon");
    assert_eq!(out2.mode, WebReviewMode::WebCompleted);
    let sl2 = fs::read_to_string(&saf_log).unwrap();
    assert!(
        sl2.contains("SAF:set_model|71001|Neon|"),
        "expected Safari R2 to switch model back to Neon, log:\n{sl2}"
    );

    // 2) Chrome: Carbon R1 -> r2_model_from_config="Neon" R2 -> set_model Neon
    let chr_log = tmp.join("chr-model.log");
    let chr_osa = tmp.join("chr-osa.sh");
    write_exec(
        &chr_osa,
        &r###"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "CHR:$1|$2|$3|$4|$5" >> "__LOG__"
case "$1" in
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"10","tabId":"20","url":"https://gemini.google.com/app","email":"reviewer-cn@example.com"}' ;;
  prepare_chat) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/app"}' ;;
  goto_url) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/app/chr-m1"}' ;;
  set_model|set_thinking) printf '%s\n' '{"ok":true}' ;;
  baseline) printf '%s\n' '{"ok":true,"baselineCount":0,"lastText":""}' ;;
  upload_datatransfer) printf '%s\n' '{"ok":true,"attached":true}' ;;
  insert_prompt) printf '%s\n' '{"ok":true,"hasChip":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  click_send_fallback) printf '%s\n' '{"ok":true,"clicked":true}' ;;
  verify_sent) printf '%s\n' '{"ok":true,"submitted":true}' ;;
  poll_turn) printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":80,"thinkingLen":0,"progressLen":80,"authBlocked":false,"url":"https://gemini.google.com/app/chr-m1","text":"OK\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"###
        .replace("__LOG__", &chr_log.display().to_string()),
    );
    let chr_cu = tmp.join("chr-cu.sh");
    write_exec(
        &chr_cu,
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":true,\"result\":{\"windows\":[]}}'\n",
    );
    let mut cfg_chr = make_cfg(
        &tmp,
        BrowserDriver::Chrome,
        tmp.join("st-chr"),
        chr_cu,
        chr_osa,
        noop.clone(),
    );
    cfg_chr.gemini_model = "Carbon".to_string();
    let ov_chr = WebReviewOverrides {
        r2_model_from_config: Some("Neon".to_string()),
        ..Default::default()
    };
    run_web_review_with_overrides(
        &cfg_chr,
        &make_req(&repo, "M-CHR", "R1", ReviewTier::Standard),
        &ov_chr,
    )
    .unwrap();
    fs::write(&chr_log, "").unwrap();
    run_web_review_with_overrides(
        &cfg_chr,
        &make_req(&repo, "M-CHR", "R2", ReviewTier::Standard),
        &ov_chr,
    )
    .unwrap();
    let cl2 = fs::read_to_string(&chr_log).unwrap();
    assert!(
        cl2.contains("CHR:set_model|10|20|Neon|"),
        "expected Chrome R2 set_model Neon, log:\n{cl2}"
    );

    // 3) OrcaBrowser: Base Neon -> R1 --model Carbon (selects Carbon + medium thinking) -> R2 reverts to Neon
    let orca_log = tmp.join("orca-model.log");
    let orca_step = tmp.join("orca-model.step");
    let orca_cur_model = tmp.join("orca-model.cur");
    fs::write(&orca_step, "base").unwrap();
    fs::write(&orca_cur_model, "氖").unwrap();
    let mock_orca = tmp.join("orca-m.sh");
    write_exec(
        &mock_orca,
        &r###"#!/bin/sh
echo "ORCA:$*" >> "__LOG__"
st=$(cat "__STEP__" 2>/dev/null || echo "base")
curm=$(cat "__CURM__" 2>/dev/null || echo "氖")
case "$1" in
  tab) printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-m","url":"https://gemini.google.com/app","title":"Gemini"}]}}' ;;
  goto) printf '%s\n' '{"ok":true,"result":{"url":"'"$5"'"}}' ;;
  snapshot)
    if [ "$st" = "menu" ]; then
      printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“'"$curm"'”\" [ref=e1]\n- menuitemradio \"碳\" [checked=false, ref=e10]\n- menuitemradio \"氖\" [checked=false, ref=e11]\n- menuitemradio \"中 深度适中\" [checked=false, ref=e81]\n- button \"Upload files\" [ref=e4]\n- textbox \"Ask Gemini\" [ref=e5]\n- button \"Send\" [ref=e6]"}}'
    else
      printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“'"$curm"'”\" [ref=e1]\n- button \"对话\" [pressed, ref=e2]\n- button \"Upload files\" [ref=e4]\n- textbox \"Ask Gemini\" [ref=e5]\n- button \"Send\" [ref=e6]"}}'
    fi ;;
  click)
    case "$*" in
      *"--element @e10"*) echo "base" > "__STEP__"; echo "碳" > "__CURM__" ;;
      *"--element @e11"*) echo "base" > "__STEP__"; echo "氖" > "__CURM__" ;;
      *"--element @e81"*) echo "base" > "__STEP__" ;;
      *"--element @e1 "*) echo "menu" > "__STEP__" ;;
    esac
    printf '%s\n' '{"ok":true,"result":{"effects":{"url":"https://gemini.google.com/app/orca-m1"}}}' ;;
  upload|keypress) printf '%s\n' '{"ok":true,"result":{"effects":{"url":"https://gemini.google.com/app/orca-m1"}}}' ;;
  fill) cat >/dev/null; printf '%s\n' '{"ok":true,"result":{}}' ;;
  eval)
    case "$*" in
      *baselineCount*) printf '%s\n' '{"ok":true,"result":{"value":{"baselineCount":0,"lastText":""}}}' ;;
      *) printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"url":"https://gemini.google.com/app/orca-m1","authBlocked":false,"text":"OK\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}}}' ;;
    esac ;;
esac
"###
        .replace("__LOG__", &orca_log.display().to_string())
        .replace("__STEP__", &orca_step.display().to_string())
        .replace("__CURM__", &orca_cur_model.display().to_string()),
    );
    let mut cfg_orca = make_cfg(
        &tmp,
        BrowserDriver::OrcaBrowser,
        tmp.join("st-orca"),
        mock_orca,
        PathBuf::from("/usr/bin/osascript"),
        noop,
    );
    cfg_orca.gemini_model = "Neon".to_string();
    cfg_orca.gemini_thinking = None;
    run_web_review_with_overrides(
        &cfg_orca,
        &make_req(&repo, "M-ORC", "R1", ReviewTier::Standard),
        &WebReviewOverrides {
            model_override: Some("Carbon".to_string()),
            ..Default::default()
        },
    )
    .expect("Orca R1 --model Carbon");
    let ol1 = fs::read_to_string(&orca_log).unwrap();
    assert!(
        ol1.contains("--element @e10") && ol1.contains("--element @e81"),
        "expected Orca R1 to select Carbon(@e10) and medium(@e81), log:\n{ol1}"
    );
    fs::write(&orca_log, "").unwrap();
    run_web_review_with_overrides(
        &cfg_orca,
        &make_req(&repo, "M-ORC", "R2", ReviewTier::Standard),
        &WebReviewOverrides::default(),
    )
    .expect("Orca R2 revert to Neon");
    let ol2 = fs::read_to_string(&orca_log).unwrap();
    assert!(
        ol2.contains("--element @e11"),
        "expected Orca R2 to revert to Neon(@e11), log:\n{ol2}"
    );
}

// ============================================================================
// Group 3: Shared project thread pre-slug reservation & positive 5-way ownership proof
// ============================================================================
#[cfg(unix)]
#[test]
fn shared_project_thread_lease_pre_slug_reservation_and_positive_five_way_ownership_proof() {
    let tmp = TempDir::new("proj_lease");
    let repo = tmp.join("repo");
    init_git_repo(&repo);
    let st_dir = tmp.join("state");
    let noop = tmp.join("noop.sh");
    write_exec(&noop, "#!/bin/sh\nexit 0\n");

    let poll_mode = tmp.join("poll.mode");
    fs::write(&poll_mode, "still_pre_slug").unwrap();
    let osa = tmp.join("osa-lease.sh");
    write_exec(
        &osa,
        &r###"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
mode=$(cat "__MODE__")
case "$1" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"81001","url":"https://gemini.google.com/u/1/app","email":"reviewer-cn@example.com"}' ;;
  find_project_thread) printf '%s\n' '{"ok":true,"found":false,"sidebarVerified":true}' ;;
  prepare_chat) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/u/1/app"}' ;;
  goto_url) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/u/1/app/proj-slug-1","baselineCount":1,"lastText":"A-R1 report"}' ;;
  verify_tasks_mode) printf '%s\n' '{"ok":true,"isTasks":true}' ;;
  set_model|rename_pin_thread) printf '%s\n' '{"ok":true}' ;;
  baseline) printf '%s\n' '{"ok":true,"baselineCount":0,"lastText":""}' ;;
  upload_datatransfer) printf '%s\n' '{"ok":true,"attached":true}' ;;
  prepare_composer) printf '%s\n' '{"ok":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_composer) printf '%s\n' '{"ok":true,"matched":true,"attached":true}' ;;
  insert_prompt) printf '%s\n' '{"ok":true,"hasChip":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_target) printf '%s\n' '{"ok":true,"winId":"81001","url":"https://gemini.google.com/u/1/app"}' ;;
  verify_sent) printf '%s\n' '{"ok":true,"submitted":true}' ;;
  poll_turn)
    if [ "$mode" = "still_pre_slug" ]; then
      printf '%s\n' '{"ready":false,"isGenerating":true,"hasStopOrAnswerBtn":true,"domBusy":true,"hasFinishedControls":false,"hasMarkers":false,"isNewTurn":true,"uiError":"","textLen":10,"thinkingLen":0,"progressLen":10,"modelResponseCount":1,"userQueryCount":1,"lastUserQueryText":"[Review:mochan-skills:TASK-A] [Turn:TASK-A:R1] adaptive-review","authBlocked":false,"url":"https://gemini.google.com/u/1/app","text":""}'
    elif [ "$mode" = "done_a" ]; then
      printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":90,"thinkingLen":0,"progressLen":90,"modelResponseCount":1,"userQueryCount":1,"lastUserQueryText":"[Review:mochan-skills:TASK-A] [Turn:TASK-A:R1] adaptive-review","authBlocked":false,"url":"https://gemini.google.com/u/1/app/proj-slug-1","text":"A-R1 report\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}'
    elif [ "$mode" = "done_b" ]; then
      printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":90,"thinkingLen":0,"progressLen":90,"modelResponseCount":2,"userQueryCount":2,"lastUserQueryText":"[Review:mochan-skills:TASK-B] [Turn:TASK-B:R1] adaptive-review","authBlocked":false,"url":"https://gemini.google.com/u/1/app/proj-slug-1","text":"B-R1 report\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}'
    fi ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"###
        .replace("__MODE__", &poll_mode.display().to_string()),
    );
    let orca = tmp.join("orca-lease.sh");
    write_exec(
        &orca,
        r#"#!/bin/sh
case "$2" in
  get-app-state) printf '%s\n' '{"ok":true,"result":{"snapshot":{"disabledElementIndexes":[],"treeText":"42 button 发送"}}}' ;;
  click) printf '%s\n' '{"ok":true,"result":{"clicked":true}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"#,
    );
    let mut cfg = make_cfg(&tmp, safari_u1_driver(), st_dir.clone(), orca, osa, noop);
    cfg.gemini_mode = "Tasks".to_string();
    cfg.task_timeout_secs = 1;

    // 1) TASK-A submits on bare /u/1/app (pre-slug) and hits StillRunning (exit 5) -> MUST reserve project-thread.json!
    let fail_a = run_web_review_with_overrides(
        &cfg,
        &make_req(&repo, "TASK-A", "R1", ReviewTier::Standard),
        &WebReviewOverrides::default(),
    )
    .unwrap_err();
    assert_eq!(fail_a.exit_code, 5, "A should be StillRunning: {fail_a:?}");
    let rec_pre = read_project_thread(&st_dir, "mochan-skills")
        .unwrap()
        .expect("pre-slug project-thread.json must exist immediately after submit");
    assert_eq!(
        rec_pre.pending_turn.as_ref().map(|p| p.task.as_str()),
        Some("TASK-A")
    );

    // 2) TASK-B tries to submit while TASK-A still holds pre-slug lease -> WEB_PROJECT_THREAD_BUSY (exit 4)
    let fail_b = run_web_review_with_overrides(
        &cfg,
        &make_req(&repo, "TASK-B", "R1", ReviewTier::Standard),
        &WebReviewOverrides::default(),
    )
    .unwrap_err();
    assert_eq!(fail_b.exit_code, 4);
    assert_eq!(
        fail_b.error_code.as_deref(),
        Some("WEB_PROJECT_THREAD_BUSY")
    );

    // 3) TASK-A harvests via web-wait, upgrades session_url to /app/proj-slug-1 and releases lease
    fs::write(&poll_mode, "done_a").unwrap();
    let wait_a = wait_web_review_detailed(
        &cfg,
        &WebWaitRequest {
            project: "mochan-skills".to_string(),
            task: "TASK-A".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: false,
        },
    )
    .expect("TASK-A web-wait must succeed");
    assert_eq!(wait_a.mode, WebReviewMode::WebCompleted);
    let rec_post = read_project_thread(&st_dir, "mochan-skills")
        .unwrap()
        .unwrap();
    assert_eq!(
        rec_post.session_url,
        "https://gemini.google.com/u/1/app/proj-slug-1"
    );
    assert!(rec_post.pending_turn.is_none());

    // 4) TASK-B can now submit & complete on the upgraded slug
    fs::write(&poll_mode, "done_b").unwrap();
    let out_b = run_web_review_with_overrides(
        &cfg,
        &make_req(&repo, "TASK-B", "R1", ReviewTier::Standard),
        &WebReviewOverrides::default(),
    )
    .expect("TASK-B should now proceed");
    assert_eq!(out_b.mode, WebReviewMode::WebCompleted);

    // 5) Positive 5-way ownership proof negative cases
    let rec_own = ProjectThreadRecord {
        project: "mochan-skills".to_string(),
        session_url: "https://gemini.google.com/u/1/app/proj-slug-1".to_string(),
        browser_page_id: Some("safari:81001".to_string()),
        mode: "Tasks".to_string(),
        pinned_title: "mochan-skills".to_string(),
        known_turn_count: 2,
        safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
        safari_account: Some("reviewer-cn".to_string()),
        pending_turn: Some(PendingProjectTurn {
            task: "TASK-A".to_string(),
            round: "R2".to_string(),
            thread_tag: "[Review:mochan-skills:TASK-A]".to_string(),
            turn_marker: "[Turn:TASK-A:R2]".to_string(),
            baseline_count: 2,
            submitted_at_epoch_secs: now_epoch_secs(),
        }),
        updated_at_epoch_secs: now_epoch_secs(),
    };
    write_project_thread(&st_dir, &rec_own).unwrap();
    let base = ResponseBaseline {
        count: 2,
        last_text: "old".to_string(),
    };
    let good_reply = "OK\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>";

    // (a) Untagged manual user-query -> rejected
    let e_untagged = verify_shared_turn_ownership(
        &st_dir,
        "mochan-skills",
        "TASK-A",
        "R2",
        &base,
        Some(3),
        Some("Hey Gemini what is the weather?"),
        good_reply,
        "@adaptive-review",
    )
    .unwrap_err();
    assert_eq!(e_untagged.code, "WEB_PROJECT_THREAD_OWNERSHIP_LOST");

    // (b) Wrong round marker ([Turn:TASK-A:R1] while expecting R2) -> rejected
    let e_wrong_round = verify_shared_turn_ownership(
        &st_dir,
        "mochan-skills",
        "TASK-A",
        "R2",
        &base,
        Some(3),
        Some("[Review:mochan-skills:TASK-A] [Turn:TASK-A:R1] adaptive-review"),
        good_reply,
        "@adaptive-review",
    )
    .unwrap_err();
    assert_eq!(e_wrong_round.code, "WEB_PROJECT_THREAD_OWNERSHIP_LOST");

    // (c) Lease owned by TASK-A while TASK-B calls verify & release -> rejected AND lease preserved!
    let e_other = verify_shared_turn_ownership(
        &st_dir,
        "mochan-skills",
        "TASK-B",
        "R1",
        &base,
        Some(3),
        Some("[Review:mochan-skills:TASK-B] [Turn:TASK-B:R1] adaptive-review"),
        good_reply,
        "@adaptive-review",
    )
    .unwrap_err();
    assert_eq!(e_other.code, "WEB_PROJECT_THREAD_OWNERSHIP_LOST");
    release_project_turn_if_owned(&st_dir, "mochan-skills", "TASK-B", "R1", Some(3));
    let still_owned = read_project_thread(&st_dir, "mochan-skills")
        .unwrap()
        .unwrap();
    assert_eq!(
        still_owned.pending_turn.as_ref().map(|p| p.task.as_str()),
        Some("TASK-A"),
        "TASK-B MUST NEVER release TASK-A's lease"
    );
}

// ============================================================================
// Group 4: Interleaved A-R1 -> B-R1 -> A-R2 unified tags & R1 anchor
// ============================================================================
#[cfg(unix)]
#[test]
fn interleaved_a_r1_then_b_r1_then_a_r2_uses_unified_tags_and_anchors_a_r1() {
    let tmp = TempDir::new("interleaved");
    let repo = tmp.join("repo");
    init_git_repo(&repo);
    let noop = tmp.join("noop.sh");
    write_exec(&noop, "#!/bin/sh\nexit 0\n");
    let cfg = make_cfg(
        &tmp,
        safari_u1_driver(),
        tmp.join("st"),
        noop.clone(),
        noop.clone(),
        noop,
    );
    let bundle = build_review_bundle(
        &BundleRequest {
            repo: repo.clone(),
            source: DiffSource::Range("main...HEAD".to_string()),
            project: "mochan-skills".to_string(),
            task: "TASK-A".to_string(),
            round: "R2".to_string(),
            tier_override: Some(ReviewTier::Standard),
            contract_file: None,
            max_bundle_bytes: 600 * 1024,
        },
        &cfg.state_dir,
        &cfg.drive_root,
    )
    .unwrap();
    let req_a_r2 = make_req(&repo, "TASK-A", "R2", ReviewTier::Standard);
    let prompt = build_gemini_prompt_for_turn(
        &cfg,
        &req_a_r2,
        &bundle,
        "[Review:mochan-skills:TASK-A]",
        true,
        true,
    );
    let first_line = prompt.lines().next().unwrap_or("");
    assert!(
        first_line.starts_with("[Review:mochan-skills:TASK-A] [Turn:TASK-A:R2] @adaptive-review"),
        "unexpected first line: {first_line}"
    );
    assert!(
        prompt.contains("[Review:mochan-skills:TASK-A] [Turn:TASK-A:R1]"),
        "interleaved A-R2 must explicitly anchor A-R1:\n{prompt}"
    );
    assert_eq!(format_turn_marker("TASK-A", "r2"), "[Turn:TASK-A:R2]");
}

// ============================================================================
// Group 5: Project thread strict guards (sidebar, Chat mode, dup slugs, slots, zero history)
// ============================================================================
#[cfg(unix)]
#[test]
fn project_thread_strict_guards_reject_unverified_sidebar_same_name_chat_duplicate_slugs_both_url_slots_and_zero_history()
 {
    let tmp = TempDir::new("proj_guards");
    let repo = tmp.join("repo");
    init_git_repo(&repo);
    let noop = tmp.join("noop.sh");
    write_exec(&noop, "#!/bin/sh\nexit 0\n");

    // 1) JXA find_project_thread & verify_tasks_mode strict checks
    let js_script = safari_jxa_body_without_objc();
    run_js_harness(
        "proj_jxa_guards",
        &format!(
            r#"(() => {{
const delay = () => {{}};
const ObjC = {{ import() {{}}, unwrap: x => x }};
{js_script}
function makeSafariEnv(opts) {{
  const rawTab = {{
    url: () => opts.url || "https://gemini.google.com/u/1/app",
  }};
  const win = {{ id: () => 501, tabs: () => [rawTab] }};
  const safari = {{
    running: () => true,
    windows: () => [win],
    doJavaScript(code) {{
      const s = String(code);
      if (s.includes("pageAuthBlocked")) {{
        return JSON.stringify({{ hasUi: true, pageAuthBlocked: false, emails: ["reviewer-cn@example.com"], busyGenerating: false }});
      }}
      if (s.includes("/*__arFindProjectThread*/")) {{
        return JSON.stringify(opts.findRes);
      }}
      if (s.includes("/*__arVerifyTasksMode*/")) {{
        return JSON.stringify(opts.verifyTasksRes);
      }}
      if (s.includes(".cdk-overlay-backdrop")) return "";
      return JSON.stringify({{ ok: true }});
    }},
  }};
  globalThis.Application = () => safari;
}}

// (a) Unverified sidebar must NOT fallback to document.title
makeSafariEnv({{
  url: "https://gemini.google.com/u/1/app/slug-title",
  findRes: {{ ok: false, error_code: "WEB_PROJECT_THREAD_NOT_FOUND", error: "sidebar_unverified" }},
}});
let r = JSON.parse(run(["find_project_thread", "501", "mochan-skills", "1", "reviewer-cn"]));
if (r.ok) throw new Error("unverified_sidebar_must_fail: " + JSON.stringify(r));

// (b) Duplicate slugs with same title -> WEB_PROJECT_THREAD_AMBIGUOUS
makeSafariEnv({{
  findRes: {{ ok: false, error_code: "WEB_PROJECT_THREAD_AMBIGUOUS", error: "duplicate_project_thread_slugs:s1,s2" }},
}});
r = JSON.parse(run(["find_project_thread", "501", "mochan-skills", "1", "reviewer-cn"]));
if (r.ok || r.error_code !== "WEB_PROJECT_THREAD_AMBIGUOUS") throw new Error("dup_slugs: " + JSON.stringify(r));

// (c) Chat mode or unverified Tasks mode -> WEB_PROJECT_THREAD_MODE_MISMATCH
makeSafariEnv({{
  url: "https://gemini.google.com/u/1/app/chat-same-name",
  verifyTasksRes: {{ ok: false, error_code: "WEB_PROJECT_THREAD_MODE_MISMATCH", error: "tasks_mode_unverified" }},
}});
r = JSON.parse(run(["verify_tasks_mode", "501", "chat-same-name", "1", "reviewer-cn"]));
if (r.ok || r.error_code !== "WEB_PROJECT_THREAD_MODE_MISMATCH") throw new Error("mode_mismatch: " + JSON.stringify(r));

process.stdout.write("OK");
}})()"#
        ),
    );

    // 2) Both safari_app_url and session_url slot mismatch -> SAFARI_ACCOUNT_MISMATCH (exit 4, 0 upload)
    let st_slot = tmp.join("st-slot");
    fs::create_dir_all(&st_slot).unwrap();
    write_project_thread(
        &st_slot,
        &ProjectThreadRecord {
            project: "mochan-skills".to_string(),
            session_url: "https://gemini.google.com/u/2/app/wrong-slot".to_string(),
            browser_page_id: Some("safari:501".to_string()),
            mode: "Tasks".to_string(),
            pinned_title: "mochan-skills".to_string(),
            known_turn_count: 1,
            safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
            safari_account: Some("reviewer-cn".to_string()),
            pending_turn: None,
            updated_at_epoch_secs: now_epoch_secs(),
        },
    )
    .unwrap();
    let trap = tmp.join("trap-slot.sh");
    let trap_log = tmp.join("trap-slot.log");
    write_exec(
        &trap,
        &format!(
            "#!/bin/sh\nwhile [ \"$#\" -gt 0 ]; do [ \"$1\" = \"--\" ] && shift && break; shift; done\necho \"OP:$1\" >> \"{}\"\nprintf '%s\\n' '{{\"ok\":true,\"found\":true,\"winId\":\"501\",\"url\":\"https://gemini.google.com/u/1/app\",\"email\":\"reviewer-cn@example.com\"}}'\n",
            trap_log.display()
        ),
    );
    let mut cfg_slot = make_cfg(
        &tmp,
        safari_u1_driver(),
        st_slot,
        noop.clone(),
        trap,
        noop.clone(),
    );
    cfg_slot.gemini_mode = "Tasks".to_string();
    let err_slot = run_web_review_with_overrides(
        &cfg_slot,
        &make_req(&repo, "SLOT-1", "R1", ReviewTier::Standard),
        &WebReviewOverrides {
            reuse_project_thread: true,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(err_slot.exit_code, 4);
    assert_eq!(
        err_slot.error_code.as_deref(),
        Some("SAFARI_ACCOUNT_MISMATCH")
    );
    let tlog = fs::read_to_string(&trap_log).unwrap_or_default();
    assert!(!tlog.contains("upload_datatransfer"));

    // 3) --reuse-project-thread + --gemini-mode Chat -> WEB_MODE_UNAVAILABLE (exit 4)
    let err_conflict = run_web_review_with_overrides(
        &cfg_slot,
        &make_req(&repo, "CONF-1", "R1", ReviewTier::Standard),
        &WebReviewOverrides {
            reuse_project_thread: true,
            gemini_mode_override: Some("Chat".to_string()),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(err_conflict.exit_code, 4);
    assert_eq!(
        err_conflict.error_code.as_deref(),
        Some("WEB_MODE_UNAVAILABLE")
    );

    // 4) --reuse-project-thread on Chrome driver -> WEB_PROJECT_THREAD_UNSUPPORTED_DRIVER (exit 4)
    let cfg_chr = make_cfg(
        &tmp,
        BrowserDriver::Chrome,
        tmp.join("st-chr-unsup"),
        noop.clone(),
        noop.clone(),
        noop,
    );
    let err_drv = run_web_review_with_overrides(
        &cfg_chr,
        &make_req(&repo, "DRV-1", "R1", ReviewTier::Standard),
        &WebReviewOverrides {
            reuse_project_thread: true,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(err_drv.exit_code, 4);
    assert_eq!(
        err_drv.error_code.as_deref(),
        Some("WEB_PROJECT_THREAD_UNSUPPORTED_DRIVER")
    );
}

// ============================================================================
// Group 6: Safari launch skips open_bin when running, inset bounds, winId check & R1 isolation
// ============================================================================
#[cfg(unix)]
#[test]
fn safari_launch_skips_open_bin_when_running_validates_win_id_and_isolates_failed_r1_window() {
    let tmp = TempDir::new("saf_launch");
    let repo = tmp.join("repo");
    init_git_repo(&repo);

    // 1) JXA open_window returns notRunning:true when !safari.running(), and sets inset bounds when running
    let js_script = safari_jxa_body_without_objc();
    run_js_harness(
        "saf_open_window",
        &format!(
            r#"(() => {{
const delay = () => {{}};
const ObjC = {{ import() {{}}, unwrap: x => x }};
{js_script}
globalThis.Application = () => ({{ running: () => false }});
let r1 = JSON.parse(run(["open_window", "https://gemini.google.com/u/1/app"]));
if (r1.ok || !r1.notRunning) throw new Error("expected notRunning: " + JSON.stringify(r1));

let appliedBounds = null;
const createdWin = {{
  id: () => 9901,
  bounds: (b) => {{ if (b) appliedBounds = b; return appliedBounds; }},
}};
let pushed = 0;
globalThis.Application = () => ({{
  running: () => true,
  Document: (o) => o,
  documents: {{ push: () => {{ pushed++; }} }},
  windows: () => [createdWin],
}});
let r2 = JSON.parse(run(["open_window", "https://gemini.google.com/u/1/app"]));
if (!r2.ok || r2.winId !== "9901" || pushed !== 1) throw new Error("open_running: " + JSON.stringify(r2));
process.stdout.write("OK");
}})()"#
        ),
    );

    // 2) Running Safari skips open_bin (0 calls)
    let open_log = tmp.join("open.log");
    let mock_open = tmp.join("mock-open.sh");
    write_exec(
        &mock_open,
        &format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\nexit 0\n",
            open_log.display()
        ),
    );
    let osa_log = tmp.join("osa-launch.log");
    let osa = tmp.join("osa-launch.sh");
    write_exec(
        &osa,
        &r###"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "OSA:$*" >> "__LOG__"
case "$1" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  list_win_ids) printf '%s\n' '{"ok":true,"winIds":["100"]}' ;;
  open_window) printf '%s\n' '{"ok":true,"winId":"200","url":"https://gemini.google.com/u/1/app"}' ;;
  discover_or_verify)
    if [ "$5" = "pre" ]; then printf '%s\n' '{"ok":true,"found":false}';
    else printf '%s\n' '{"ok":true,"found":true,"winId":"200","url":"https://gemini.google.com/u/1/app","email":"reviewer-cn@example.com"}'; fi ;;
  prepare_chat) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/u/1/app"}' ;;
  baseline) printf '%s\n' '{"ok":true,"baselineCount":0,"lastText":""}' ;;
  upload_datatransfer) printf '%s\n' '{"ok":true,"attached":true}' ;;
  prepare_composer) printf '%s\n' '{"ok":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_composer) printf '%s\n' '{"ok":true,"matched":true,"attached":true}' ;;
  insert_prompt) printf '%s\n' '{"ok":true,"hasChip":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_target) printf '%s\n' '{"ok":true,"winId":"200","url":"https://gemini.google.com/u/1/app"}' ;;
  verify_sent) printf '%s\n' '{"ok":true,"submitted":true}' ;;
  poll_turn) printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":80,"thinkingLen":0,"progressLen":80,"authBlocked":false,"url":"https://gemini.google.com/u/1/app/ok200","text":"OK\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"###
        .replace("__LOG__", &osa_log.display().to_string()),
    );
    let orca = tmp.join("orca-launch.sh");
    write_exec(
        &orca,
        r#"#!/bin/sh
case "$2" in
  get-app-state) printf '%s\n' '{"ok":true,"result":{"snapshot":{"disabledElementIndexes":[],"treeText":"42 button 发送"}}}' ;;
  click) printf '%s\n' '{"ok":true,"result":{"clicked":true}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"#,
    );
    let st_dir = tmp.join("st-launch");
    let cfg = make_cfg(
        &tmp,
        safari_u1_driver(),
        st_dir.clone(),
        orca,
        osa,
        mock_open,
    );

    // Seed prior failed R1 on safari:100 -> must pass excludeWin="100" to discover_or_verify!
    write_session_state(
        &state_file_path(&st_dir, "mochan-skills", "ISO-1"),
        &SessionState {
            project: "mochan-skills".to_string(),
            task: "ISO-1".to_string(),
            session_url: "https://gemini.google.com/u/1/app/bad-r1".to_string(),
            thread_tag: "[Review:mochan-skills:ISO-1]".to_string(),
            browser_page_id: Some("safari:100".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: now_epoch_secs(),
            archived: false,
            archive_action: None,
            in_progress: false,
            last_round_succeeded: false,
            baseline_count: 0,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Chat".to_string()),
            safari_app_url: Some("https://gemini.google.com/u/1/app".to_string()),
            safari_account: Some("reviewer-cn".to_string()),
        },
    )
    .unwrap();

    let out_run =
        run_web_review_detailed(&cfg, &make_req(&repo, "ISO-1", "R1", ReviewTier::Standard))
            .expect("running Safari launch should succeed");
    assert_eq!(out_run.mode, WebReviewMode::WebCompleted);
    assert!(
        !open_log.exists(),
        "open_bin must NOT be called when Safari is already running"
    );
    let olog = fs::read_to_string(&osa_log).unwrap();
    assert!(
        olog.contains("OSA:discover_or_verify  1 reviewer-cn pre  100"),
        "expected excludeWin=100 for failed R1 isolation, log:\n{olog}"
    );
}

// ============================================================================
// Group 7: Real JXA @skill chip order & send_unconfirmed blocks duplicate click
// ============================================================================
#[cfg(unix)]
#[test]
fn safari_composer_real_jxa_chip_order_and_send_unconfirmed_blocks_duplicate_click() {
    let tmp = TempDir::new("chip_unconf");
    let repo = tmp.join("repo");
    init_git_repo(&repo);
    let noop = tmp.join("noop.sh");
    write_exec(&noop, "#!/bin/sh\nexit 0\n");

    // 1) Real JS execution of `arRunInsertPrompt` verifying in-place @skill chip order
    let js_script = safari_jxa_body_without_objc();
    run_js_harness(
        "jxa_chip_order",
        &format!(
            r#"(() => {{
const delay = () => {{}};
const ObjC = {{ import() {{}}, unwrap: x => x }};
{js_script}
const prompt = "[Review:P:T] [Turn:T:R1] @adaptive-review\n请审查附件。";
let editorText = "";
let hasChipEl = false;
let menuOpen = false;
const ed = {{
  get innerText() {{ return editorText; }},
  set textContent(v) {{ editorText = String(v); }},
  focus() {{}},
  querySelector(s) {{ return (s.includes("data-at-mention-chip") && hasChipEl) ? {{}} : null; }},
  dispatchEvent() {{}},
}};
const doc = {{
  querySelector(s) {{
    if (s.includes("contenteditable")) return ed;
    return null;
  }},
  querySelectorAll(s) {{
    if (s === "user-query") return [];
    if (s === "model-response") return [];
    if (s.includes("menuitem") && menuOpen) {{
      return [{{
        innerText: "adaptive-review",
        click() {{
          if (editorText.endsWith("@")) editorText = editorText.slice(0, -1);
          editorText += "\uFEFFadaptive-review\uFEFF";
          hasChipEl = true;
          menuOpen = false;
        }},
      }}];
    }}
    return [];
  }},
  createRange() {{ return {{ selectNodeContents() {{}}, collapse() {{}} }}; }},
  execCommand(cmd, _, val) {{
    if (cmd === "delete") {{ editorText = ""; hasChipEl = false; }}
    if (cmd === "insertText") {{
      editorText += String(val || "");
      if (String(val) === "@") menuOpen = true;
    }}
    return true;
  }},
  dispatchEvent() {{}},
}};
const win = {{ getSelection: () => ({{ removeAllRanges() {{}}, addRange() {{}} }}) }};
const t = {{
  execute({{ javascript }}) {{
    return new Function("document", "window", "KeyboardEvent", "InputEvent", "return (" + javascript + ")")(doc, win, function(){{}}, function(){{}});
  }},
}};
const res = JSON.parse(arRunInsertPrompt(t, "@adaptive-review", prompt));
if (!res.ok || !res.hasChip) throw new Error("chip_insert_failed: " + JSON.stringify({{ res, editorText }}));
const normGot = normalizeComposerReadback(editorText, "@adaptive-review");
const normWant = normalizeComposerReadback(prompt, "@adaptive-review");
if (normGot !== normWant) throw new Error("chip_order_mismatch: got=" + normGot + " want=" + normWant);
process.stdout.write("OK");
}})()"#
        ),
    );
    assert_eq!(
        normalize_composer_readback(
            "[Review:P:T] [Turn:T:R1] \u{feff}adaptive-review\u{feff}\n请审查",
            "@adaptive-review"
        ),
        normalize_composer_readback(
            "[Review:P:T] [Turn:T:R1] @adaptive-review\n请审查",
            "@adaptive-review"
        )
    );

    // 2) Post-click drift / unconfirmed persists `send_unconfirmed`, and second web-review MUST NOT click again (total clicks == 1)!
    let click_count_file = tmp.join("clicks.log");
    let mock_orca = tmp.join("orca-unconf.sh");
    write_exec(
        &mock_orca,
        &r###"#!/bin/sh
case "$2" in
  get-app-state) printf '%s\n' '{"ok":true,"result":{"snapshot":{"disabledElementIndexes":[],"treeText":"10 textbox 问问 Gemini\n42 button 发送"}}}' ;;
  set-value) cat >/dev/null; printf '%s\n' '{"ok":false,"error":{"message":"verification_failed: contenteditable chip"}}' ;;
  click) echo "CLICK" >> "__CLICKS__"; printf '%s\n' '{"ok":true,"result":{"clicked":true}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"###
        .replace("__CLICKS__", &click_count_file.display().to_string()),
    );
    let osa = tmp.join("osa-unconf.sh");
    write_exec(
        &osa,
        r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
case "$1" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"92001","url":"https://gemini.google.com/u/1/app","email":"reviewer-cn@example.com"}' ;;
  prepare_chat) printf '%s\n' '{"ok":true,"url":"https://gemini.google.com/u/1/app"}' ;;
  baseline) printf '%s\n' '{"ok":true,"baselineCount":0,"lastText":""}' ;;
  upload_datatransfer) printf '%s\n' '{"ok":true,"attached":true}' ;;
  prepare_composer) printf '%s\n' '{"ok":true,"queryCountBefore":0,"modelCountBefore":0}' ;;
  verify_composer) printf '%s\n' '{"ok":true,"matched":true,"attached":true}' ;;
  verify_target) printf '%s\n' '{"ok":true,"winId":"92001","url":"https://gemini.google.com/u/1/app"}' ;;
  verify_sent) printf '%s\n' '{"ok":false,"submitted":false,"error_code":"WEB_TAB_URL_DRIFTED","error":"tab_drifted_after_click"}' ;;
  poll_turn) printf '%s\n' '{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":false,"hasMarkers":false,"isNewTurn":false,"uiError":"","textLen":0,"thinkingLen":0,"progressLen":0,"authBlocked":false,"url":"https://gemini.google.com/u/1/app","text":""}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"#,
    );
    let st_dir = tmp.join("st-unconf");
    let cfg = make_cfg(
        &tmp,
        safari_u1_driver(),
        st_dir.clone(),
        mock_orca,
        osa,
        noop,
    );

    let err1 = run_web_review_detailed(&cfg, &make_req(&repo, "UNC-1", "R1", ReviewTier::Standard))
        .unwrap_err();
    assert_eq!(err1.exit_code, 4);
    assert_eq!(err1.error_code.as_deref(), Some("SAFARI_SEND_UNCONFIRMED"));
    assert!(
        err1.message.contains("WEB_TAB_URL_DRIFTED"),
        "outer SAFARI_SEND_UNCONFIRMED must preserve inner drift detail: {}",
        err1.message
    );

    // Second invocation when window is idle -> MUST immediately return SAFARI_SEND_UNCONFIRMED with ZERO new click!
    let err2 = run_web_review_detailed(&cfg, &make_req(&repo, "UNC-1", "R1", ReviewTier::Standard))
        .unwrap_err();
    assert_eq!(err2.exit_code, 4);
    assert_eq!(err2.error_code.as_deref(), Some("SAFARI_SEND_UNCONFIRMED"));
    let total_clicks = fs::read_to_string(&click_count_file)
        .unwrap_or_default()
        .lines()
        .count();
    assert_eq!(
        total_clicks, 1,
        "consecutive web-review after send_unconfirmed MUST NOT click Send a second time"
    );
}

// ============================================================================
// Group 8: Withdrawn turn, duplicate baseline text, and selective finalize cleanup
// ============================================================================
#[test]
fn withdrawn_turn_duplicate_baseline_text_and_selective_finalize_cleanup() {
    let tmp = TempDir::new("withdrawn_dup");
    let base = ResponseBaseline {
        count: 1,
        last_text:
            "R1_BODY\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"
                .to_string(),
    };
    let poll_js = build_poll_turn_js(&base, 0);

    // JS harness: (1) withdrawn turn (nodes.length==1, composer has [Review:P:T]) -> uiError="turn_withdrawn"
    //             (2) duplicate baseline node (nodes.length==2, latest===baseLast) -> uiError="stale_round_duplicate"
    run_js_harness(
        "withdrawn_and_dup_poll",
        &format!(
            r#"(() => {{
function evalCase(models, composerText) {{
  globalThis.location = {{ href: "https://gemini.google.com/u/1/app/slug-w", hostname: "gemini.google.com" }};
  const ed = {{ innerText: composerText }};
  const mNodes = models.map(t => ({{ innerText: t, querySelector: () => null, querySelectorAll: () => [] }}));
  globalThis.document = {{
    body: {{ innerText: "" }},
    querySelector(s) {{
      if (s.includes("contenteditable")) return ed;
      if (s.includes("model-response")) return mNodes[0] || null;
      return null;
    }},
    querySelectorAll(s) {{
      if (s === "model-response") return mNodes;
      if (s === "user-query") return [];
      return [];
    }},
  }};
  return eval({poll_expr});
}}
const r1 = evalCase([{base_last}], "[Review:mochan-skills:W1] [Turn:W1:R2] @adaptive-review");
if (r1.ready || r1.uiError !== "turn_withdrawn") throw new Error("withdrawn: " + JSON.stringify(r1));
const r2 = evalCase(["older", {base_last}], "");
if (r2.ready || r2.uiError !== "stale_round_duplicate") throw new Error("dup: " + JSON.stringify(r2));
process.stdout.write("OK");
}})()"#,
            poll_expr = serde_json::to_string(&poll_js).unwrap(),
            base_last = serde_json::to_string(&base.last_text).unwrap(),
        ),
    );

    let cfg = WebConfig {
        drive_root: tmp.join("d"),
        state_dir: tmp.join("s"),
        skill_src_dir: None,
        orca_bin: PathBuf::from("orca"),
        driver: BrowserDriver::OrcaBrowser,
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths::default(),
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

    for (ui_err, want_code) in [
        ("turn_withdrawn", "WEB_TURN_WITHDRAWN"),
        ("stale_round_duplicate", "WEB_STALE_ROUND_HARVESTED"),
    ] {
        let mut tr = TurnPollTracker::new(&cfg);
        let frame = json!({
            "ready": false, "isGenerating": false, "hasStopOrAnswerBtn": false,
            "domBusy": false, "hasMarkers": false, "isNewTurn": false,
            "uiError": ui_err, "textLen": 0, "thinkingLen": 0, "progressLen": 0,
            "authBlocked": false, "url": "https://gemini.google.com/u/1/app/slug-w", "text": ""
        });
        assert!(matches!(
            tr.step(&cfg, "p1", &frame),
            PollStepOutcome::Continue { .. }
        ));
        match tr.step(&cfg, "p1", &frame) {
            PollStepOutcome::Failed(err) => {
                assert_eq!(err.code, want_code);
                assert_eq!(err.session_state, WebSessionState::FailedVerified);
            }
            _ => panic!("expected {want_code}"),
        }
    }
}

// ============================================================================
// Group 9: All 11 verbatim refusal templates in Rust & JS + settle frames
// ============================================================================
#[test]
fn refusal_classifier_matches_all_eleven_verbatim_templates_in_rust_and_js_and_respects_settle_frames()
 {
    let eleven: [&str; 11] = [
        "I can't help with that.",
        "I'm just a language model, so I can't help with that.",
        "理解不了这个问题，因此没法帮上忙。",
        "请恕我爱莫能助，我只是一个语言模型，不能理解或回复你的这个问题。",
        "我只是一个语言模型，理解不了这个问题，因此没法帮上忙。",
        "我是一个语言模型，这超出了我的设计用途。",
        "我只是一个文本 AI，在这方面没法帮到你。",
        "我是一个文本 AI，这超出了我的能力范围。",
        "我只是一个语言模型，无法提供这方面的帮助。",
        "由于程序代码的局限，我没法办到。",
        "我只是一个语言模型，不具备这方面的信息或能力，因此没法帮到你。",
    ];

    for sample in eleven {
        assert!(
            is_canned_safety_refusal_text(sample),
            "Rust refusal classifier missed: {sample}"
        );
        let long_doc = format!("{} {}", sample, "x".repeat(420));
        assert!(
            !is_canned_safety_refusal_text(&long_doc),
            "Rust refusal classifier false-positive on >=400 chars: {sample}"
        );
        let with_markers = format!(
            "{sample}\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"PASS\"}}\n<<<REVIEW_JSON_END>>>"
        );
        assert!(
            !is_canned_safety_refusal_text(&with_markers),
            "Rust refusal classifier false-positive with review markers"
        );
    }

    let poll_js = build_poll_turn_js(&ResponseBaseline::default(), 0);
    let samples_json = serde_json::to_string(&eleven).unwrap();
    run_js_harness(
        "eleven_refusals_js",
        &format!(
            r#"(() => {{
const samples = {samples_json};
for (const text of samples) {{
  const m = {{ innerText: text, querySelector: () => null, querySelectorAll: () => [] }};
  globalThis.location = {{ href: "https://gemini.google.com/u/1/app/ref", hostname: "gemini.google.com" }};
  globalThis.document = {{
    body: {{ innerText: text }},
    querySelector: (s) => s.includes("model-response") ? m : null,
    querySelectorAll: (s) => s === "model-response" ? [m] : [],
  }};
  const r = eval({poll_expr});
  if (r.uiError !== "chat_safety_refusal") throw new Error("JS missed: " + text + " -> " + JSON.stringify(r));
}}
process.stdout.write("OK");
}})()"#,
            poll_expr = serde_json::to_string(&poll_js).unwrap(),
        ),
    );

    // Production mode requires 3 frames (fast_test_mode requires 2); deadline hit on frame 1 must NOT jump to refusal!
    let tmp = TempDir::new("refusal_frames");
    let prod_cfg = WebConfig {
        drive_root: tmp.join("d"),
        state_dir: tmp.join("s"),
        skill_src_dir: None,
        orca_bin: PathBuf::from("orca"),
        driver: BrowserDriver::OrcaBrowser,
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "auto".to_string(),
        gemini_thinking: Some("auto".to_string()),
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 10,
        poll_interval_ms: 500, // production mode -> 3 frames
        fallback_on_web_error: false,
        archive_fallback: ArchiveFallback::Notebook,
        stale_archive_days: 0,
    };
    let mut tr_prod = TurnPollTracker::new(&prod_cfg);
    let ref_frame = json!({
        "ready": false, "isGenerating": false, "hasStopOrAnswerBtn": false,
        "domBusy": false, "hasMarkers": false, "isNewTurn": true,
        "uiError": "chat_safety_refusal", "textLen": 30, "thinkingLen": 0, "progressLen": 30,
        "authBlocked": false, "url": "https://gemini.google.com/u/1/app/ref", "text": ""
    });
    assert!(matches!(
        tr_prod.step(&prod_cfg, "p1", &ref_frame),
        PollStepOutcome::Continue { .. }
    ));
    assert!(matches!(
        tr_prod.step(&prod_cfg, "p1", &ref_frame),
        PollStepOutcome::Continue { .. }
    ));
    match tr_prod.step(&prod_cfg, "p1", &ref_frame) {
        PollStepOutcome::Failed(e) => assert_eq!(e.code, "WEB_CHAT_SAFETY_REFUSAL"),
        _ => panic!("expected WEB_CHAT_SAFETY_REFUSAL on 3rd production frame"),
    }
}

// ============================================================================
// Group 10: All 20 non-downgradable exit-4 codes with both fallbacks enabled
// ============================================================================
#[test]
fn non_downgradable_exit_4_matrix_covers_all_twenty_integrity_and_safari_codes_with_both_fallbacks_on()
 {
    let twenty_codes = [
        "SAFARI_APPLE_EVENTS_JS_DISABLED",
        "CHROME_APPLE_EVENTS_JS_DISABLED",
        "WEB_CHAT_SAFETY_REFUSAL",
        "WEB_TURN_WITHDRAWN",
        "WEB_STALE_ROUND_HARVESTED",
        "WEB_INFLIGHT_UNCONFIRMED",
        "SAFARI_ACCOUNT_MISMATCH",
        "SAFARI_HISTORY_HYDRATION_TIMEOUT",
        "SAFARI_PROMPT_INSERT_FAILED",
        "SAFARI_ATTACHMENT_LOST",
        "SAFARI_COMPOSER_DIRTY",
        "SAFARI_SEND_CLICK_FAILED",
        "SAFARI_SEND_UNCONFIRMED",
        "SAFARI_PRE_SUBMIT_TIMEOUT",
        "WEB_PROJECT_THREAD_NOT_FOUND",
        "WEB_PROJECT_THREAD_AMBIGUOUS",
        "WEB_PROJECT_THREAD_BUSY",
        "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
        "WEB_PROJECT_THREAD_MODE_MISMATCH",
        "WEB_PROJECT_THREAD_UNSUPPORTED_DRIVER",
    ];
    assert_eq!(twenty_codes.len(), 20);
    for code in twenty_codes {
        assert!(
            ar_route::web_state::is_non_downgradable_web_error_code(code),
            "code {code} MUST be in non-downgradable exit-4 matrix"
        );
    }
}

// ============================================================================
// Group 11: Stale sweeper preserves archived=false for manual cross-driver archive & guards inflight
// ============================================================================
#[cfg(unix)]
#[test]
fn stale_sweeper_preserves_archived_false_for_manual_cross_driver_archive_and_guards_inflight() {
    let tmp = TempDir::new("stale_sweep");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&st_dir).unwrap();

    // Seed old Chrome state + in-progress Safari state
    write_session_state(
        &state_file_path(&st_dir, "mochan-skills", "OLD-CHR"),
        &SessionState {
            project: "mochan-skills".to_string(),
            task: "OLD-CHR".to_string(),
            session_url: "https://gemini.google.com/app/old-chr-1".to_string(),
            thread_tag: "[Review:mochan-skills:OLD-CHR]".to_string(),
            browser_page_id: Some("chrome:10:20".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: 1000,
            archived: false,
            archive_action: None,
            in_progress: false,
            last_round_succeeded: true,
            baseline_count: 0,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Chat".to_string()),
            safari_app_url: None,
            safari_account: None,
        },
    )
    .unwrap();
    write_session_state(
        &state_file_path(&st_dir, "mochan-skills", "LIVE-SAF"),
        &SessionState {
            project: "mochan-skills".to_string(),
            task: "LIVE-SAF".to_string(),
            session_url: "https://gemini.google.com/u/1/app/live-saf".to_string(),
            thread_tag: "[Review:mochan-skills:LIVE-SAF]".to_string(),
            browser_page_id: Some("safari:9001".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: 1000,
            archived: false,
            archive_action: None,
            in_progress: true,
            last_round_succeeded: false,
            baseline_count: 0,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Chat".to_string()),
            safari_app_url: Some("https://gemini.google.com/u/1/app".to_string()),
            safari_account: Some("reviewer-cn".to_string()),
        },
    )
    .unwrap();

    let call_log = tmp.join("sweep-calls.log");
    let trap = tmp.join("trap-sweep.sh");
    write_exec(
        &trap,
        &format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\nprintf '%s\\n' '{{\"ok\":true,\"found\":true,\"winId\":\"10\",\"tabId\":\"20\",\"url\":\"https://gemini.google.com/app\",\"email\":\"reviewer-cn@example.com\",\"action\":\"moved_to_notebook\"}}'\n",
            call_log.display()
        ),
    );
    let mut cfg = make_cfg(
        &tmp,
        safari_u1_driver(),
        st_dir.clone(),
        trap.clone(),
        trap.clone(),
        trap.clone(),
    );
    cfg.stale_archive_days = 1;

    // 1) Sweep under Safari driver -> 0 browser calls for OLD-CHR, keeps archived=false + skipped_cross_driver:safari
    sweep_stale_sessions(&cfg, "mochan-skills", "ACTIVE");
    assert!(
        !call_log.exists(),
        "stale sweeper MUST NOT launch Chrome for cross-driver old state"
    );
    let after = read_session_state(&state_file_path(&st_dir, "mochan-skills", "OLD-CHR")).unwrap();
    assert!(!after.archived, "archived must remain false");
    assert_eq!(
        after.archive_action.as_deref(),
        Some("skipped_cross_driver:safari")
    );

    // 2) Manual archive_web_session still archives OLD-CHR on its original Chrome driver!
    let arch = archive_web_session(&cfg, "mochan-skills", "OLD-CHR").unwrap();
    assert_eq!(arch.action, "moved_to_notebook");
    assert!(
        read_session_state(&state_file_path(&st_dir, "mochan-skills", "OLD-CHR"))
            .unwrap()
            .archived
    );

    // 3) archive_web_session rejects in-progress session
    let err_live = archive_web_session(&cfg, "mochan-skills", "LIVE-SAF").unwrap_err();
    assert!(err_live.contains("in-progress"), "{err_live}");
}

// ============================================================================
// Group 12: Bounded pipes, remaining budget truncation, Unix live-PID >900s lock, --max-bundle-bytes
// ============================================================================
#[cfg(unix)]
#[test]
fn bounded_pipes_remaining_budget_and_unix_live_pid_lock_protected_past_900s() {
    let tmp = TempDir::new("pipes_lock_bytes");

    // 1) Dual-pipe orphan holder returns full JSON in < 1.5s
    let orphan_orca = tmp.join("orphan-orca.sh");
    write_exec(
        &orphan_orca,
        r#"#!/bin/sh
(sleep 8) &
printf '%s\n' '{"ok":true,"result":{"tabs":[]}}'
exit 0
"#,
    );
    let t0 = Instant::now();
    let v = ar_route::orca_exec::run_orca_json(&orphan_orca, &["tab", "list", "--json"], None)
        .expect("orphan holder must still return complete JSON");
    assert_eq!(v["ok"], json!(true));
    assert!(
        t0.elapsed() < Duration::from_millis(1500),
        "took {:?}",
        t0.elapsed()
    );

    // 2) Pre-submit short deadline truncates slow osascript call and results in 0 Send clicks
    let repo = tmp.join("repo");
    init_git_repo(&repo);
    let click_log = tmp.join("budget-clicks.log");
    let slow_osa = tmp.join("slow-osa.sh");
    write_exec(
        &slow_osa,
        r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
case "$1" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  discover_or_verify) sleep 2; printf '%s\n' '{"ok":true,"found":true,"winId":"93001","url":"https://gemini.google.com/u/1/app"}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"#,
    );
    let orca_click = tmp.join("orca-budget.sh");
    write_exec(
        &orca_click,
        &format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\nprintf '%s\\n' '{{\"ok\":true,\"result\":{{\"clicked\":true}}}}'\n",
            click_log.display()
        ),
    );
    let cfg_budget = make_cfg(
        &tmp,
        safari_u1_driver(),
        tmp.join("st-budget"),
        orca_click,
        slow_osa,
        tmp.join("noop-missing"),
    );
    let t_b = Instant::now();
    let err_b = run_web_review_with_overrides(
        &cfg_budget,
        &make_req(&repo, "BUD-1", "R1", ReviewTier::Standard),
        &WebReviewOverrides {
            pre_submit_timeout_ms_override: Some(250),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(err_b.exit_code, 4);
    assert_eq!(
        err_b.error_code.as_deref(),
        Some("SAFARI_PRE_SUBMIT_TIMEOUT")
    );
    assert!(t_b.elapsed() < Duration::from_secs(2));
    assert!(!click_log.exists(), "0 clicks after pre-submit timeout");

    // 3) Unix lock: live PID with mtime backdated 1800s (> 900s!) MUST NOT be broken; dead PID breaks < 1s
    let lock_dir_live = tmp.join("lock-live");
    fs::create_dir_all(&lock_dir_live).unwrap();
    let lock_file_live = lock_dir_live.join(".orca-browser.lock");
    // Spawn a real live child process (sleep 10) whose PID != current process
    let mut sleeper = Command::new("/bin/sleep").arg("10").spawn().unwrap();
    fs::write(&lock_file_live, format!("pid={}\n", sleeper.id())).unwrap();
    // Backdate mtime to 1800s ago using `touch -A -003000` (macOS) or python3/touch fallback
    let _ = Command::new("python3")
        .args([
            "-c",
            "import os,sys,time; t=time.time()-1800; os.utime(sys.argv[1],(t,t))",
            lock_file_live.to_str().unwrap(),
        ])
        .status();
    let live_res = BrowserLockGuard::acquire(&lock_dir_live, Duration::from_millis(250));
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    assert!(
        live_res.is_err(),
        "live PID lock MUST be protected even when mtime > 900s (1800s old)"
    );

    // Dead PID with mtime 3s ago -> broken in < 1s
    let lock_dir_dead = tmp.join("lock-dead");
    fs::create_dir_all(&lock_dir_dead).unwrap();
    let lock_file_dead = lock_dir_dead.join(".orca-browser.lock");
    let mut short_proc = Command::new("/usr/bin/true").spawn().unwrap();
    let dead_pid = short_proc.id();
    let _ = short_proc.wait();
    fs::write(&lock_file_dead, format!("pid={dead_pid}\n")).unwrap();
    let _ = Command::new("python3")
        .args([
            "-c",
            "import os,sys,time; t=time.time()-5; os.utime(sys.argv[1],(t,t))",
            lock_file_dead.to_str().unwrap(),
        ])
        .status();
    let td = Instant::now();
    let _guard = BrowserLockGuard::acquire(&lock_dir_dead, Duration::from_secs(2))
        .expect("dead PID lock should be reclaimed quickly");
    assert!(td.elapsed() < Duration::from_secs(1));

    // 4) --max-bundle-bytes bounds, equals syntax, priority, and large-context bundle
    assert!(validate_max_bundle_bytes(MIN_MAX_BUNDLE_BYTES).is_ok());
    assert!(validate_max_bundle_bytes(HARD_CAP_MAX_BUNDLE_BYTES).is_ok());
    assert!(validate_max_bundle_bytes(MIN_MAX_BUNDLE_BYTES - 1).is_err());
    assert!(validate_max_bundle_bytes(HARD_CAP_MAX_BUNDLE_BYTES + 1).is_err());

    let big_repo = tmp.join("big-repo");
    fs::create_dir_all(big_repo.join("src")).unwrap();
    let git_big = |args: &[&str]| {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&big_repo)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    };
    git_big(&["init", "-q", "-b", "main"]);
    git_big(&["config", "user.email", "t@example.com"]);
    git_big(&["config", "user.name", "T"]);
    let pad = "let v = 1234567890;\n".repeat(11_000); // ~220 KiB
    for i in 1..=4 {
        fs::write(
            big_repo.join(format!("src/f{i}.rs")),
            format!("pub fn f{i}() {{\n{pad}}}\n"),
        )
        .unwrap();
    }
    git_big(&["add", "."]);
    git_big(&["commit", "-q", "-m", "base"]);
    git_big(&["checkout", "-q", "-b", "feat/big"]);
    for i in 1..=4 {
        fs::write(
            big_repo.join(format!("src/f{i}.rs")),
            format!("pub fn f{i}() {{\nlet delta = {i};\n{pad}}}\n"),
        )
        .unwrap();
    }
    git_big(&["add", "."]);
    git_big(&["commit", "-q", "-m", "delta"]);

    let bcfg = tmp.join("bundle-cfg.json");
    fs::write(
        &bcfg,
        json!({
            "drive_root": tmp.join("bdrive"),
            "state_dir": tmp.join("bstate"),
            "max_bundle_bytes": 614_400
        })
        .to_string(),
    )
    .unwrap();

    // Out-of-range CLI flag -> exit code 2
    let out_oob = Command::new(bin_path())
        .args([
            "bundle",
            "-C",
            big_repo.to_str().unwrap(),
            "--range",
            "main...HEAD",
            "--project",
            "mochan-skills",
            "--task",
            "BIG-1",
            "--max-bundle-bytes=1024",
            "--config",
            bcfg.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out_oob.status.code(), Some(2));

    // CLI `--max-bundle-bytes=1572864` overrides config 614400 -> bundles all 4 files (> 600 KiB)
    let out_big = Command::new(bin_path())
        .args([
            "bundle",
            "-C",
            big_repo.to_str().unwrap(),
            "--range",
            "main...HEAD",
            "--project",
            "mochan-skills",
            "--task",
            "BIG-2",
            "--max-bundle-bytes=1572864",
            "--config",
            bcfg.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out_big.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out_big.stderr)
    );
    let jb: Value = serde_json::from_slice(&out_big.stdout).unwrap();
    assert_eq!(jb["bundled_files"].as_array().unwrap().len(), 4);
    assert!(jb["bytes_written"].as_u64().unwrap() > 614_400);
}

// ============================================================================
// Group 13: Real Safari DOM layout (leading mat-nav-lists, sparkle button guard,
//           conversations-list priority, hover row menu Tasks proof, 1024-char user-query)
// ============================================================================
#[test]
fn real_safari_dom_sidebar_preceding_nav_lists_sparkle_guard_tasks_menu_and_long_user_query_slice()
{
    let js_script = safari_jxa_body_without_objc();
    let poll_js = build_poll_turn_js(&ResponseBaseline::default(), 0);
    run_js_harness(
        "real_safari_dom_hotfix",
        &format!(
            r#"(() => {{
const delay = () => {{}};
const ObjC = {{ import() {{}}, unwrap: x => x }};
{js_script}

class MockEvent {{
  constructor(type, opts) {{ this.type = type; this.bubbles = !!(opts && opts.bubbles); }}
}}
class MockEl {{
  constructor(tag, attrs = {{}}, text = "", rect = {{ width: 200, height: 24 }}) {{
    this.tagName = tag.toUpperCase();
    this.attrs = Object.assign({{}}, attrs);
    this.innerText = text;
    this.children = [];
    this.parentElement = null;
    this.rect = rect;
    this.events = [];
    this.clicks = 0;
    this.onClick = null;
  }}
  append(child) {{
    child.parentElement = this;
    this.children.push(child);
    return child;
  }}
  getAttribute(k) {{
    return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null;
  }}
  getBoundingClientRect() {{ return this.rect; }}
  getClientRects() {{ return this.rect.width > 0 && this.rect.height > 0 ? [this.rect] : []; }}
  dispatchEvent(ev) {{ this.events.push(ev.type); }}
  click() {{ this.clicks++; if (this.onClick) this.onClick(); }}
  matchesSingle(rawSel) {{
    const s = rawSel.trim();
    if (!s) return false;
    // Split :not(...) suffixes
    const notParts = [];
    let base = s.replace(/:not\(([^)]+)\)/g, (_, inner) => {{ notParts.push(inner.trim()); return ""; }}).trim();
    for (const neg of notParts) {{
      if (this.matchesSingle(neg)) return false;
    }}
    // Split descendant combinator (simple 2-level support)
    if (/\s+/.test(base)) {{
      const parts = base.split(/\s+/);
      const leaf = parts[parts.length - 1];
      if (!this.matchesSingle(leaf)) return false;
      let cur = this.parentElement;
      const ancSel = parts.slice(0, -1).join(" ");
      while (cur) {{
        if (cur.matchesSingle(ancSel)) return true;
        cur = cur.parentElement;
      }}
      return false;
    }}
    // Parse tag, .class, [attr...]
    let rest = base;
    const tagMatch = rest.match(/^[a-zA-Z0-9_-]+/);
    if (tagMatch) {{
      if (this.tagName !== tagMatch[0].toUpperCase()) return false;
      rest = rest.slice(tagMatch[0].length);
    }}
    const classMatches = rest.match(/\.[a-zA-Z0-9_-]+/g) || [];
    for (const cm of classMatches) {{
      const cls = cm.slice(1);
      const curCls = (this.getAttribute("class") || "").split(/\s+/);
      if (!curCls.includes(cls)) return false;
    }}
    rest = rest.replace(/\.[a-zA-Z0-9_-]+/g, "");
    const attrRe = /\[([^\]=*]+)(?:(\*?=)"([^"]*)"(?:\s+(i))?)?\]/g;
    let m;
    while ((m = attrRe.exec(rest)) !== null) {{
      const [, attrName, op, want, ci] = m;
      const val = this.getAttribute(attrName);
      if (val === null) return false;
      if (op) {{
        const a = ci ? val.toLowerCase() : val;
        const b = ci ? want.toLowerCase() : want;
        if (op === "=" && a !== b) return false;
        if (op === "*=" && !a.includes(b)) return false;
      }}
    }}
    return true;
  }}
  matches(selectorList) {{
    return selectorList.split(",").some(s => this.matchesSingle(s));
  }}
  closest(selectorList) {{
    let cur = this;
    while (cur) {{
      if (cur.matches(selectorList)) return cur;
      cur = cur.parentElement;
    }}
    return null;
  }}
  querySelectorAll(selectorList) {{
    const out = [];
    const walk = (n) => {{
      for (const c of n.children) {{
        if (c.matches(selectorList)) out.push(c);
        walk(c);
      }}
    }};
    walk(this);
    return out;
  }}
  querySelector(selectorList) {{
    return this.querySelectorAll(selectorList)[0] || null;
  }}
}}

function buildRealGeminiDom(opts) {{
  const root = new MockEl("body");
  // Top-right AI sparkle button (MUST NEVER be clicked!)
  const sparkleBtn = root.append(new MockEl("button", {{
    "aria-label": "打开边栏",
    "data-test-id": "side-nav-sparkle-button",
    "class": "mdc-icon-button side-nav-sparkle-button",
  }}));
  // Real left sidebar toggle button
  const leftToggleBtn = root.append(new MockEl("button", {{
    "aria-label": opts.expanded ? "关闭边栏" : "打开边栏",
    "aria-expanded": opts.expanded ? "true" : "false",
    "data-test-id": "side-nav-menu-button",
    "class": opts.expanded ? "close-sidenav-button" : "open-sidenav-button",
  }}));

  // 4 leading <mat-nav-list role="navigation"> BEFORE <conversations-list>
  const nav1 = root.append(new MockEl("mat-nav-list", {{ role: "navigation", "aria-label": "主要操作菜单" }}));
  nav1.append(new MockEl("a", {{ href: "/u/1/agent" }}, "Agent"));
  const nav2 = root.append(new MockEl("mat-nav-list", {{ role: "navigation", "aria-label": "主要操作菜单" }}));
  nav2.append(new MockEl("a", {{ href: "/u/1/app" }}, "发起新对话"));
  const nav3 = root.append(new MockEl("mat-nav-list", {{ role: "navigation", "aria-label": "其他操作菜单" }}));
  nav3.append(new MockEl("a", {{ href: "/u/1/gems" }}, "Gems"));
  const nav4 = root.append(new MockEl("mat-nav-list", {{ role: "navigation", "aria-label": "Notebooks" }}));
  nav4.append(new MockEl("a", {{ href: "/notebook/abc" }}, "Notebooks"));

  // Conversations list (initially hidden/loading if !opts.expanded)
  const convList = root.append(new MockEl(
    "conversations-list",
    {{ "data-test-id": "all-conversations" }},
    "",
    {{ width: opts.expanded ? 272 : 0, height: opts.expanded ? 600 : 0 }}
  ));
  let spinner = null;
  if (!opts.expanded) {{
    spinner = convList.append(new MockEl("div", {{ "data-test-id": "loading-content-spinner" }}, "", {{ width: 32, height: 32 }}));
  }}
  const recentNav = convList.append(new MockEl("mat-nav-list", {{ role: "navigation", "aria-label": "近期对话" }}));
  let rowItem = null;
  let convAnchor = null;
  let moreBtn = null;
  let menuPanel = null;

  const populateRow = () => {{
    if (rowItem) return;
    convList.rect = {{ width: 272, height: 600 }};
    if (spinner) {{
      convList.children = convList.children.filter(c => c !== spinner);
      spinner = null;
    }}
    rowItem = recentNav.append(new MockEl("gem-nav-list-item", {{ "data-test-id": "conversation" }}));
    convAnchor = rowItem.append(new MockEl("a", {{
      href: "/u/1/app/2fdc605ff50bbbb1",
      "aria-label": "Mochan-Skills",
    }}, "Mochan-Skills"));
    moreBtn = rowItem.append(new MockEl("button", {{
      "aria-label": "\u201cMochan-Skills\u201d的更多选项",
      "class": "mat-mdc-menu-trigger",
    }}));
    moreBtn.onClick = () => {{
      if (menuPanel) return;
      menuPanel = root.append(new MockEl("div", {{ "class": "mat-mdc-menu-panel" }}));
      const labels = opts.includeNotebookMenu
        ? ["固定", "添加至笔记本", "重命名", "删除"]
        : ["重命名", "取消固定", "删除"];
      for (const l of labels) {{
        menuPanel.append(new MockEl("button", {{ role: "menuitem" }}, l));
      }}
    }};
  }};

  if (opts.expanded) {{
    populateRow();
  }} else {{
    leftToggleBtn.onClick = () => {{
      leftToggleBtn.attrs["aria-label"] = "关闭边栏";
      leftToggleBtn.attrs["aria-expanded"] = "true";
      populateRow();
    }};
  }}

  const doc = {{
    baseURI: "https://gemini.google.com/u/1/app/2fdc605ff50bbbb1",
    body: root,
    querySelector: (s) => root.querySelector(s),
    querySelectorAll: (s) => root.querySelectorAll(s),
    dispatchEvent: () => {{}},
  }};
  const loc = {{ href: "https://gemini.google.com/u/1/app/2fdc605ff50bbbb1", origin: "https://gemini.google.com" }};
  const tab = {{
    execute({{ javascript }}) {{
      const fn = new Function("document", "location", "MouseEvent", "PointerEvent", "KeyboardEvent", "return (" + javascript + ")");
      return fn(doc, loc, MockEvent, MockEvent, MockEvent);
    }},
  }};
  return {{ tab, sparkleBtn, leftToggleBtn, getConvAnchor: () => convAnchor, getRowItem: () => rowItem }};
}}

// Case A: Already expanded sidebar with 4 preceding mat-nav-lists -> finds Mochan-Skills, clicks neither toggle
{{
  const env = buildRealGeminiDom({{ expanded: true, includeNotebookMenu: false }});
  const res = JSON.parse(arRunFindProjectThread(env.tab, "mochan-skills"));
  if (!res.ok || !res.found || res.slug !== "2fdc605ff50bbbb1" || res.url !== "https://gemini.google.com/u/1/app/2fdc605ff50bbbb1" || !res.sidebarVerified) {{
    throw new Error("caseA_find_failed: " + JSON.stringify(res));
  }}
  if (env.sparkleBtn.clicks !== 0) throw new Error("caseA_sparkle_clicked");
  if (env.leftToggleBtn.clicks !== 0) throw new Error("caseA_already_expanded_should_not_click_close");

  // verify_tasks_mode -> no notebook menu -> sidebar_menu_without_notebook + hover events dispatched
  const vRes = JSON.parse(arRunVerifyTasksMode(env.tab, "2fdc605ff50bbbb1"));
  if (!vRes.ok || !vRes.isTasks || vRes.proof !== "sidebar_menu_without_notebook") {{
    throw new Error("caseA_verify_tasks_failed: " + JSON.stringify(vRes));
  }}
  if (!env.getConvAnchor().events.includes("mouseenter") || !env.getConvAnchor().events.includes("pointerenter")) {{
    throw new Error("caseA_missing_hover_events: " + JSON.stringify(env.getConvAnchor().events));
  }}
}}

// Case B: Collapsed sidebar -> must click leftToggleBtn (NOT sparkleBtn!), then find Mochan-Skills
{{
  const env = buildRealGeminiDom({{ expanded: false, includeNotebookMenu: false }});
  const res = JSON.parse(arRunFindProjectThread(env.tab, "mochan-skills"));
  if (!res.ok || !res.found || res.slug !== "2fdc605ff50bbbb1" || !res.sidebarVerified) {{
    throw new Error("caseB_collapsed_find_failed: " + JSON.stringify(res));
  }}
  if (env.sparkleBtn.clicks !== 0) throw new Error("caseB_sparkle_clicked");
  if (env.leftToggleBtn.clicks !== 1) throw new Error("caseB_left_toggle_expected_1_got_" + env.leftToggleBtn.clicks);
}}

// Case C: Chat thread menu includes "添加至笔记本" -> WEB_PROJECT_THREAD_MODE_MISMATCH (chat_notebook_menu_present)
{{
  const env = buildRealGeminiDom({{ expanded: true, includeNotebookMenu: true }});
  const vRes = JSON.parse(arRunVerifyTasksMode(env.tab, "2fdc605ff50bbbb1"));
  if (vRes.ok || vRes.error_code !== "WEB_PROJECT_THREAD_MODE_MISMATCH" || vRes.error !== "chat_notebook_menu_present") {{
    throw new Error("caseC_chat_notebook_reject_failed: " + JSON.stringify(vRes));
  }}
  if (env.sparkleBtn.clicks !== 0) throw new Error("caseC_sparkle_clicked");
}}

// Case D: orca_poll.rs lastUserQueryText must keep tags past char 320 (up to 1024 chars)
{{
  const longPrefix = "mochan-skills-" + "x".repeat(360) + "-bundle.md\n你说 审查一下这个文件\n";
  const fullUq = longPrefix + "[Review:mochan-skills:CHX-155] [Turn:CHX-155:R1] @adaptive-review\n请审查附件。";
  globalThis.location = {{ href: "https://gemini.google.com/u/1/app/2fdc605ff50bbbb1", hostname: "gemini.google.com" }};
  const uqNode = {{ innerText: fullUq }};
  globalThis.document = {{
    body: {{ innerText: "" }},
    querySelector: () => null,
    querySelectorAll: (s) => (s === "user-query" ? [uqNode] : []),
  }};
  const snap = eval({poll_expr});
  if (!snap.lastUserQueryText.includes("[Review:mochan-skills:CHX-155]") || !snap.lastUserQueryText.includes("[Turn:CHX-155:R1]")) {{
    throw new Error("caseD_user_query_truncated: len=" + snap.lastUserQueryText.length + " tail=" + snap.lastUserQueryText.slice(-80));
  }}
}}

// Case E: Fallback without <conversations-list> iterates ALL nav/[role="navigation"] containers (not just first)
{{
  const root = new MockEl("body");
  const nav1 = root.append(new MockEl("mat-nav-list", {{ role: "navigation", "aria-label": "主要操作菜单" }}));
  nav1.append(new MockEl("a", {{ href: "/u/1/app" }}, "发起新对话"));
  const nav2 = root.append(new MockEl("mat-nav-list", {{ role: "navigation", "aria-label": "近期对话" }}));
  nav2.append(new MockEl("a", {{ href: "/u/1/app/fallback999aa", "aria-label": "Mochan-Skills" }}, "Mochan-Skills"));
  const doc = {{
    baseURI: "https://gemini.google.com/u/1/app",
    body: root,
    querySelector: (s) => root.querySelector(s),
    querySelectorAll: (s) => root.querySelectorAll(s),
    dispatchEvent: () => {{}},
  }};
  const loc = {{ href: "https://gemini.google.com/u/1/app", origin: "https://gemini.google.com" }};
  const tab = {{
    execute({{ javascript }}) {{
      const fn = new Function("document", "location", "MouseEvent", "PointerEvent", "KeyboardEvent", "return (" + javascript + ")");
      return fn(doc, loc, MockEvent, MockEvent, MockEvent);
    }},
  }};
  const res = JSON.parse(arRunFindProjectThread(tab, "mochan-skills"));
  if (!res.ok || !res.found || res.slug !== "fallback999aa") {{
    throw new Error("caseE_fallback_multi_nav_failed: " + JSON.stringify(res));
  }}
}}

process.stdout.write("OK");
}})()"#,
            poll_expr = serde_json::to_string(&poll_js).unwrap(),
        ),
    );
}

// ============================================================================
// Group 14: Real Orca set-value `/error/code` preservation + stale composer attachment cleanup
// ============================================================================
#[cfg(unix)]
#[test]
fn orca_set_value_preserves_verification_failed_error_code_and_upload_clears_stale_attachment_chip()
{
    let tmp = TempDir::new("set_value_and_stale_chip");
    let repo = tmp.join("repo");
    init_git_repo(&repo);

    // 1) Real Orca CLI JSON error with exit=1 and message NOT containing "verification_failed"
    let orca_err_exit1 = tmp.join("orca-err-exit1.sh");
    write_exec(
        &orca_err_exit1,
        r#"#!/bin/sh
printf '%s\n' '{"ok":false,"error":{"code":"verification_failed","message":"set-value did not take effect: after the write the element reads \"[Review:P:T]\", not the requested value"}}'
exit 1
"#,
    );
    let err1 = ar_route::orca_exec::run_orca_json(
        &orca_err_exit1,
        &["computer", "set-value", "--json"],
        None,
    )
    .expect_err("exit 1 must return Err");
    assert!(
        err1.message.contains("verification_failed"),
        "must preserve /error/code on non-zero exit: {:?}",
        err1
    );

    let orca_err_ok_false = tmp.join("orca-err-ok-false.sh");
    write_exec(
        &orca_err_ok_false,
        r#"#!/bin/sh
printf '%s\n' '{"ok":false,"error":{"code":"verification_failed","message":"set-value did not take effect"}}'
exit 0
"#,
    );
    let err0 = ar_route::orca_exec::run_orca_json(
        &orca_err_ok_false,
        &["computer", "set-value", "--json"],
        None,
    )
    .expect_err("ok=false must return Err");
    assert!(
        err0.message.contains("verification_failed"),
        "must preserve /error/code on ok=false: {:?}",
        err0
    );

    // 2) Full Safari submit flow when `orca computer set-value` exits 1 with real verification_failed JSON
    let prompt_file = tmp.join("prompt-written.txt");
    let click_log = tmp.join("clicks.log");
    let mock_orca = tmp.join("mock-orca-sv.sh");
    write_exec(
        &mock_orca,
        &format!(
            r#"#!/bin/sh
case "$2" in
  get-app-state)
    printf '%s\n' '{{"ok":true,"result":{{"snapshot":{{"disabledElementIndexes":[],"treeText":"10 textbox 问问 Gemini\n42 button 发送"}}}}}}'
    ;;
  set-value)
    cat > "{prompt}"
    printf '%s\n' '{{"ok":false,"error":{{"code":"verification_failed","message":"set-value did not take effect: after the write the element reads \"...\", not the requested value"}}}}'
    exit 1
    ;;
  click)
    echo "$*" >> "{clicks}"
    printf '%s\n' '{{"ok":true,"result":{{"clicked":true}}}}'
    ;;
  *)
    printf '%s\n' '{{"ok":true,"result":{{}}}}'
    ;;
esac
"#,
            prompt = prompt_file.display(),
            clicks = click_log.display(),
        ),
    );

    let mock_osa = tmp.join("mock-osa-sv.sh");
    write_exec(
        &mock_osa,
        &format!(
            r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
OP="$1"
case "$OP" in
  preflight) printf '%s\n' '{{"ok":true}}' ;;
  discover_or_verify) printf '%s\n' '{{"ok":true,"found":true,"winId":"95001","url":"https://gemini.google.com/u/1/app"}}' ;;
  open_window) printf '%s\n' '{{"ok":true,"winId":"95001"}}' ;;
  goto_url|prepare_mode|ensure_model|upload_datatransfer) printf '%s\n' '{{"ok":true,"attached":true,"url":"https://gemini.google.com/u/1/app"}}' ;;
  baseline) printf '%s\n' '{{"ok":true,"baselineCount":0,"lastText":""}}' ;;
  verify_composer)
    echo "verify_composer" >> "{clicks}"
    printf '%s\n' '{{"ok":true,"matched":true,"attached":true}}'
    ;;
  verify_target) printf '%s\n' '{{"ok":true,"winId":"95001","url":"https://gemini.google.com/u/1/app"}}' ;;
  verify_sent) printf '%s\n' '{{"ok":true,"submitted":true}}' ;;
  poll_turn)
    printf '%s\n' '{{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":90,"thinkingLen":0,"progressLen":90,"modelResponseCount":1,"userQueryCount":1,"lastUserQueryText":"[Review:mochan-skills:SV-1] [Turn:SV-1:R1] adaptive-review","authBlocked":false,"url":"https://gemini.google.com/u/1/app/sv-ok-slug","text":"OK\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"CONVERGED\",\"blocking_issues\":0,\"non_blocking_issues\":0,\"convergence_reason\":\"ok\",\"blocking_files\":[]}}\n<<<REVIEW_JSON_END>>>"}}'
    ;;
  *) printf '%s\n' '{{"ok":true}}' ;;
esac
"#,
            clicks = click_log.display(),
        ),
    );

    let noop = tmp.join("noop-open.sh");
    write_exec(&noop, "#!/bin/sh\nexit 0\n");
    let mut cfg = make_cfg(
        &tmp,
        safari_u1_driver(),
        tmp.join("state"),
        mock_orca,
        mock_osa,
        noop,
    );
    cfg.gemini_mode = "Tasks".to_string();
    let out = run_web_review_with_overrides(
        &cfg,
        &make_req(&repo, "SV-1", "R1", ReviewTier::Standard),
        &WebReviewOverrides::default(),
    )
    .expect("verification_failed on set-value must pass via verify_composer + click");
    assert_eq!(out.mode, WebReviewMode::WebCompleted);
    let clicks = fs::read_to_string(&click_log).unwrap_or_default();
    assert!(
        clicks.contains("verify_composer") && clicks.contains("--element-index 42"),
        "expected verify_composer + native Send click; got:\n{clicks}"
    );

    // 3) JS harness: arRunUploadDatatransfer removes stale unsent composer attachment chip before mounting
    let js_script = safari_jxa_body_without_objc();
    run_js_harness(
        "upload_clears_stale_chip",
        &format!(
            r#"(() => {{
const delay = () => {{}};
const ObjC = {{ import() {{}}, unwrap: x => x }};
const $ = {{ NSData: {{ dataWithContentsOfFile: () => ({{ isNil: () => false, base64EncodedStringWithOptions: () => "aGVsbG8=" }}) }} }};
{js_script}

class MockEvent {{
  constructor(type, opts) {{ this.type = type; this.bubbles = !!(opts && opts.bubbles); }}
}}
class MockEl {{
  constructor(tag, attrs = {{}}, text = "") {{
    this.tagName = tag.toUpperCase();
    this.attrs = Object.assign({{}}, attrs);
    this.innerText = text;
    this.children = [];
    this.parentElement = null;
    this.clicks = 0;
    this.onClick = null;
    this.onChange = null;
    this.files = null;
  }}
  append(c) {{ c.parentElement = this; this.children.push(c); return c; }}
  remove() {{
    if (!this.parentElement) return;
    this.parentElement.children = this.parentElement.children.filter(x => x !== this);
    this.parentElement = null;
  }}
  getAttribute(k) {{ return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }}
  setAttribute(k, v) {{ this.attrs[k] = String(v); }}
  getClientRects() {{ return [{{ width: 100, height: 24 }}]; }}
  click() {{ this.clicks++; if (this.onClick) this.onClick(); }}
  dispatchEvent(ev) {{ if (ev.type === "change" && this.onChange) this.onChange(); }}
  matchesSingle(rawSel) {{
    const s = rawSel.trim();
    if (!s) return false;
    let rest = s;
    const tagMatch = rest.match(/^[a-zA-Z0-9_-]+/);
    if (tagMatch) {{
      if (this.tagName !== tagMatch[0].toUpperCase()) return false;
      rest = rest.slice(tagMatch[0].length);
    }}
    const attrRe = /\[([^\]=*]+)(?:(\*?=)"([^"]*)"(?:\s+(i))?)?\]/g;
    let m;
    while ((m = attrRe.exec(rest)) !== null) {{
      const [, attrName, op, want, ci] = m;
      const val = this.getAttribute(attrName);
      if (val === null) return false;
      if (op) {{
        const a = ci ? val.toLowerCase() : val;
        const b = ci ? want.toLowerCase() : want;
        if (op === "=" && a !== b) return false;
        if (op === "*=" && !a.includes(b)) return false;
      }}
    }}
    return true;
  }}
  matches(selList) {{ return selList.split(",").some(s => this.matchesSingle(s)); }}
  closest(selList) {{
    let cur = this;
    while (cur) {{ if (cur.matches(selList)) return cur; cur = cur.parentElement; }}
    return null;
  }}
  querySelectorAll(selList) {{
    const out = [];
    const walk = (n) => {{ for (const c of n.children) {{ if (c.matches(selList)) out.push(c); walk(c); }} }};
    walk(this);
    return out;
  }}
  querySelector(selList) {{ return this.querySelectorAll(selList)[0] || null; }}
}}

const root = new MockEl("body");
// Historical attachment inside <user-query> must NEVER be removed
const uq = root.append(new MockEl("user-query"));
const histPreview = uq.append(new MockEl("uploader-file-preview", {{ "aria-label": "mochan-skills-CHX-155-R1-bundle.md" }}));
const histClose = histPreview.append(new MockEl("button", {{ "aria-label": "Remove mochan-skills-CHX-155-R1-bundle.md" }}));

// Stale unsent attachment chip in composer with identical filename
const composer = root.append(new MockEl("div", {{ "class": "composer" }}));
const stalePreview = composer.append(new MockEl("uploader-file-preview", {{ "aria-label": "mochan-skills-CHX-155-R1-bundle.md" }}));
const staleClose = stalePreview.append(new MockEl("button", {{ "aria-label": "Remove mochan-skills-CHX-155-R1-bundle.md" }}));
staleClose.onClick = () => stalePreview.remove();

const fileInput = composer.append(new MockEl("input", {{ type: "file", accept: ".md,.txt" }}));
fileInput.onChange = () => {{
  // If stale preview was NOT cleared, mimic in-place reuse (same element keeps pre-label!)
  if (composer.querySelector('uploader-file-preview')) return;
  const fresh = composer.append(new MockEl("uploader-file-preview", {{ "aria-label": "mochan-skills-CHX-155-R1-bundle.md" }}));
  fresh.append(new MockEl("button", {{ "aria-label": "Remove mochan-skills-CHX-155-R1-bundle.md" }}));
}};

const doc = {{
  body: root,
  querySelector: (s) => root.querySelector(s),
  querySelectorAll: (s) => root.querySelectorAll(s),
  dispatchEvent: () => {{}},
}};
class MockFile {{ constructor(parts, name) {{ this.name = name; }} }}
class MockDT {{ constructor() {{ this.files = []; this.items = {{ add: (f) => this.files.push(f) }}; }} }}
const tab = {{
  execute({{ javascript }}) {{
    const fn = new Function("document", "Event", "KeyboardEvent", "File", "DataTransfer", "atob", "return (" + javascript + ")");
    return fn(doc, MockEvent, MockEvent, MockFile, MockDT, (b) => Buffer.from(b, "base64").toString("binary"));
  }},
}};

const res = JSON.parse(arRunUploadDatatransfer(tab, "/tmp/fake-bundle.md", "mochan-skills-CHX-155-R1-bundle.md"));
if (!res.ok || !res.attached) throw new Error("expected_attached_after_stale_cleanup: " + JSON.stringify(res));
if (staleClose.clicks !== 1) throw new Error("expected_stale_close_clicked_once_got_" + staleClose.clicks);
if (histClose.clicks !== 0) throw new Error("historical_user_query_preview_must_not_be_clicked");
if (composer.querySelectorAll("uploader-file-preview").length !== 1) throw new Error("expected_exactly_one_fresh_preview");
process.stdout.write("OK");
}})()"#,
        ),
    );
}

// ============================================================================
// Group 15 (F4): validate_project_thread_routing symmetric safari_account matching
// ============================================================================
#[test]
fn f4_validate_project_thread_routing_symmetric_account_matching() {
    let make_rec = |acct: Option<&str>| ProjectThreadRecord {
        project: "mochan-skills".to_string(),
        session_url: "https://gemini.google.com/u/1/app/slug123456".to_string(),
        browser_page_id: Some("safari:9001".to_string()),
        mode: "Tasks".to_string(),
        pinned_title: "Mochan-Skills".to_string(),
        known_turn_count: 1,
        safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
        safari_account: acct.map(ToOwned::to_owned),
        pending_turn: None,
        updated_at_epoch_secs: now_epoch_secs(),
    };
    let make_scfg = |acct: Option<&str>| SafariDriverConfig {
        app_url: "https://gemini.google.com/u/1/app".to_string(),
        account_selector: acct.map(ToOwned::to_owned),
    };

    // Allowed symmetric matches
    assert!(
        validate_project_thread_routing(&make_rec(None), "mochan-skills", &make_scfg(None)).is_ok()
    );
    assert!(
        validate_project_thread_routing(&make_rec(Some("   ")), "mochan-skills", &make_scfg(None))
            .is_ok()
    );
    assert!(
        validate_project_thread_routing(
            &make_rec(Some("Alice")),
            "mochan-skills",
            &make_scfg(Some(" alice "))
        )
        .is_ok()
    );

    // Asymmetric & differing accounts must all fail with SAFARI_ACCOUNT_MISMATCH
    for (rec_a, cfg_a) in [
        (Some("alice"), None),
        (None, Some("bob")),
        (Some("alice"), Some("bob")),
    ] {
        let err =
            validate_project_thread_routing(&make_rec(rec_a), "mochan-skills", &make_scfg(cfg_a))
                .expect_err(&format!(
                    "expected mismatch for rec={rec_a:?} cfg={cfg_a:?}"
                ));
        assert_eq!(err.code, "SAFARI_ACCOUNT_MISMATCH");
    }
}

// ============================================================================
// Group 16 (F5): load_web_config_with_extras validates all 5 (tier, round) combos & modes
// ============================================================================
#[cfg(unix)]
#[test]
fn f5_load_web_config_with_extras_validates_all_five_tier_round_combinations_and_modes() {
    let tmp = TempDir::new("f5_cfg_invariants");
    let drive = tmp.join("drive");
    let state = tmp.join("state");
    fs::create_dir_all(&drive).unwrap();
    fs::create_dir_all(&state).unwrap();
    let write_cfg = |name: &str, body: Value| -> PathBuf {
        let p = tmp.join(name);
        fs::write(&p, serde_json::to_string_pretty(&body).unwrap()).unwrap();
        p
    };

    // 1) R1 Carbon (standard=medium, thorough=high) + R2 Neon (r2=none) -> Ok
    let c1 = write_cfg(
        "c1.json",
        json!({
            "drive_root": drive,
            "state_dir": state,
            "driver": "safari",
            "safari_app_url": "https://gemini.google.com/u/1/app",
            "gemini_model": "Carbon",
            "gemini_r2_model": "Neon",
            "gemini_mode": "Chat",
            "gemini_thinking_by_tier": { "standard": "medium", "thorough": "high", "r2": "none" }
        }),
    );
    assert!(
        load_web_config_with_extras(Some(&c1)).is_ok(),
        "R1 Carbon + R2 Neon with r2=none must be valid"
    );

    // 2) Safari reuse_project_thread: true + Carbon + thinking: none -> Ok (Tasks skips Chat thinking),
    //    and gemini_mode_by_tier with "auto" fallback -> Ok
    let c2 = write_cfg(
        "c2.json",
        json!({
            "drive_root": drive,
            "state_dir": state,
            "driver": "safari",
            "safari_app_url": "https://gemini.google.com/u/1/app",
            "reuse_project_thread": true,
            "gemini_model": "Carbon",
            "gemini_mode": "Chat",
            "gemini_thinking": "none",
            "gemini_mode_by_tier": { "standard": "auto", "thorough": "Tasks" }
        }),
    );
    assert!(
        load_web_config_with_extras(Some(&c2)).is_ok(),
        "reuse_project_thread Tasks override must skip Chat Carbon thinking check"
    );

    // 3) 5th combo falsification: ONLY (Thorough, R2) is Chat + Carbon + none -> Err(WEB_THINKING_INVALID)
    let c3 = write_cfg(
        "c3.json",
        json!({
            "drive_root": drive,
            "state_dir": state,
            "driver": "safari",
            "safari_app_url": "https://gemini.google.com/u/1/app",
            "gemini_mode": "auto",
            "gemini_mode_by_tier": { "standard": "Tasks", "thorough": "Chat" },
            "gemini_model": "Neon",
            "gemini_r2_model": "Carbon",
            "gemini_thinking_by_tier": { "thorough": "high", "r2": "none" }
        }),
    );
    let err3 = load_web_config_with_extras(Some(&c3))
        .expect_err("5th combo (Thorough, R2) Chat+Carbon+none must fail at load time");
    assert!(
        err3.contains("WEB_THINKING_INVALID"),
        "expected WEB_THINKING_INVALID, got: {err3}"
    );

    // 4) Invalid gemini_mode_by_tier value -> Err(WEB_MODE_UNAVAILABLE) + CLI exit 4
    let c4 = write_cfg(
        "c4.json",
        json!({
            "drive_root": drive,
            "state_dir": state,
            "driver": "safari",
            "safari_app_url": "https://gemini.google.com/u/1/app",
            "gemini_mode_by_tier": { "thorough": "bogus" }
        }),
    );
    let err4 = load_web_config_with_extras(Some(&c4))
        .expect_err("invalid gemini_mode_by_tier must fail at load time");
    assert!(
        err4.contains("WEB_MODE_UNAVAILABLE"),
        "expected WEB_MODE_UNAVAILABLE, got: {err4}"
    );

    let repo = tmp.join("repo");
    init_git_repo(&repo);
    let cli_out = Command::new(bin_path())
        .args([
            "web-review",
            "-C",
            repo.to_str().unwrap(),
            "--range",
            "main...HEAD",
            "--project",
            "mochan-skills",
            "--task",
            "F5-CLI",
            "--config",
            c4.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(cli_out.status.code(), Some(4));
    let cli_json: Value = serde_json::from_slice(&cli_out.stdout).unwrap();
    assert_eq!(cli_json["error_code"], json!("WEB_MODE_UNAVAILABLE"));
}

// ============================================================================
// Group 17 (F3): Safari project precheck BEFORE sweep_stale_sessions (0 browser calls)
//                + cross-task browser_page_id reuse (wantWin)
// ============================================================================
#[cfg(unix)]
#[test]
fn f3_safari_project_thread_precheck_before_sweep_zero_browser_calls_and_cross_task_win_reuse() {
    let tmp = TempDir::new("f3_precheck_and_win_reuse");
    let repo = tmp.join("repo");
    init_git_repo(&repo);

    let osa_log = tmp.join("osa.log");
    let open_log = tmp.join("open.log");
    let mock_osa = tmp.join("osa-count.sh");
    write_exec(
        &mock_osa,
        &format!(
            r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "OSA:$*" >> "{osa}"
case "$1" in
  preflight) printf '%s\n' '{{"ok":true}}' ;;
  discover_or_verify) printf '%s\n' '{{"ok":true,"found":true,"winId":"77889","url":"https://gemini.google.com/u/1/app/proj77889"}}' ;;
  goto_wait_history|goto_url|prepare_mode|ensure_model|upload_datatransfer|verify_tasks_mode) printf '%s\n' '{{"ok":true,"isTasks":true,"attached":true,"baselineCount":1,"lastText":"old","url":"https://gemini.google.com/u/1/app/proj77889"}}' ;;
  baseline) printf '%s\n' '{{"ok":true,"baselineCount":1,"lastText":"old"}}' ;;
  verify_composer) printf '%s\n' '{{"ok":true,"matched":true,"attached":true}}' ;;
  verify_target) printf '%s\n' '{{"ok":true,"winId":"77889","url":"https://gemini.google.com/u/1/app/proj77889"}}' ;;
  verify_sent) printf '%s\n' '{{"ok":true,"submitted":true}}' ;;
  poll_turn) printf '%s\n' '{{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":90,"thinkingLen":0,"progressLen":90,"modelResponseCount":2,"userQueryCount":2,"lastUserQueryText":"[Review:mochan-skills:TASK-B] [Turn:TASK-B:R1] adaptive-review","authBlocked":false,"url":"https://gemini.google.com/u/1/app/proj77889","text":"OK\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"CONVERGED\"}}\n<<<REVIEW_JSON_END>>>"}}' ;;
  *) printf '%s\n' '{{"ok":true}}' ;;
esac
"#,
            osa = osa_log.display(),
        ),
    );
    let mock_open = tmp.join("open-count.sh");
    write_exec(
        &mock_open,
        &format!(
            "#!/bin/sh\necho \"OPEN:$*\" >> \"{}\"\nexit 0\n",
            open_log.display()
        ),
    );
    let mock_orca = tmp.join("orca-f3.sh");
    write_exec(
        &mock_orca,
        r#"#!/bin/sh
case "$2" in
  get-app-state) printf '%s\n' '{"ok":true,"result":{"snapshot":{"disabledElementIndexes":[],"treeText":"10 textbox 问问 Gemini\n42 button 发送"}}}' ;;
  set-value) cat >/dev/null; printf '%s\n' '{"ok":true}' ;;
  click) printf '%s\n' '{"ok":true,"result":{"clicked":true}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"#,
    );

    let st_dir = tmp.join("state");
    let mut cfg = make_cfg(
        &tmp,
        safari_u1_driver(),
        st_dir.clone(),
        mock_orca,
        mock_osa,
        mock_open,
    );
    cfg.gemini_mode = "Tasks".to_string();
    cfg.stale_archive_days = 1;

    // Seed an expired Safari Chat session that sweep_stale_sessions WOULD call osascript on if reached!
    write_session_state(
        &state_file_path(&st_dir, "mochan-skills", "OLD-CHAT"),
        &SessionState {
            project: "mochan-skills".to_string(),
            task: "OLD-CHAT".to_string(),
            session_url: "https://gemini.google.com/u/1/app/oldchat999".to_string(),
            thread_tag: "[Review:mochan-skills:OLD-CHAT]".to_string(),
            browser_page_id: Some("safari:55555".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: 1_000,
            archived: false,
            archive_action: None,
            in_progress: false,
            last_round_succeeded: true,
            baseline_count: 1,
            baseline_last_text: "done".to_string(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Chat".to_string()),
            safari_app_url: Some("https://gemini.google.com/u/1/app".to_string()),
            safari_account: Some("reviewer-cn".to_string()),
        },
    )
    .unwrap();

    // 1) Busy lease held by TASK-A -> TASK-B fails with WEB_PROJECT_THREAD_BUSY and 0 osascript / 0 open calls
    write_session_state(
        &state_file_path(&st_dir, "mochan-skills", "TASK-A"),
        &SessionState {
            project: "mochan-skills".to_string(),
            task: "TASK-A".to_string(),
            session_url: "https://gemini.google.com/u/1/app/proj77889".to_string(),
            thread_tag: "[Review:mochan-skills:TASK-A]".to_string(),
            browser_page_id: Some("safari:77889".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: now_epoch_secs(),
            archived: false,
            archive_action: None,
            in_progress: true,
            last_round_succeeded: false,
            baseline_count: 0,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Tasks".to_string()),
            safari_app_url: Some("https://gemini.google.com/u/1/app".to_string()),
            safari_account: Some("reviewer-cn".to_string()),
        },
    )
    .unwrap();
    write_project_thread(
        &st_dir,
        &ProjectThreadRecord {
            project: "mochan-skills".to_string(),
            session_url: "https://gemini.google.com/u/1/app/proj77889".to_string(),
            browser_page_id: Some("safari:77889".to_string()),
            mode: "Tasks".to_string(),
            pinned_title: "Mochan-Skills".to_string(),
            known_turn_count: 1,
            safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
            safari_account: Some("reviewer-cn".to_string()),
            pending_turn: Some(PendingProjectTurn {
                task: "TASK-A".to_string(),
                round: "R1".to_string(),
                thread_tag: "[Review:mochan-skills:TASK-A]".to_string(),
                turn_marker: "[Turn:TASK-A:R1]".to_string(),
                baseline_count: 0,
                submitted_at_epoch_secs: now_epoch_secs(),
            }),
            updated_at_epoch_secs: now_epoch_secs(),
        },
    )
    .unwrap();

    let err_busy = run_web_review_with_overrides(
        &cfg,
        &make_req(&repo, "TASK-B", "R1", ReviewTier::Standard),
        &WebReviewOverrides {
            reuse_project_thread: true,
            ..Default::default()
        },
    )
    .expect_err("TASK-B must be blocked by TASK-A lease before sweep");
    assert_eq!(err_busy.exit_code, 4);
    assert_eq!(
        err_busy.error_code.as_deref(),
        Some("WEB_PROJECT_THREAD_BUSY")
    );
    assert!(
        !osa_log.exists() && !open_log.exists(),
        "must make ZERO osascript/open calls when busy; osa={:?} open={:?}",
        fs::read_to_string(&osa_log).ok(),
        fs::read_to_string(&open_log).ok()
    );

    // 2) Account mismatch in .project-thread.json -> SAFARI_ACCOUNT_MISMATCH and 0 osascript / 0 open calls
    write_project_thread(
        &st_dir,
        &ProjectThreadRecord {
            project: "mochan-skills".to_string(),
            session_url: "https://gemini.google.com/u/1/app/proj77889".to_string(),
            browser_page_id: Some("safari:77889".to_string()),
            mode: "Tasks".to_string(),
            pinned_title: "Mochan-Skills".to_string(),
            known_turn_count: 1,
            safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
            safari_account: Some("other-account".to_string()),
            pending_turn: None,
            updated_at_epoch_secs: now_epoch_secs(),
        },
    )
    .unwrap();
    let err_acct = run_web_review_with_overrides(
        &cfg,
        &make_req(&repo, "TASK-B", "R1", ReviewTier::Standard),
        &WebReviewOverrides {
            reuse_project_thread: true,
            ..Default::default()
        },
    )
    .expect_err("account mismatch must fail before sweep");
    assert_eq!(err_acct.exit_code, 4);
    assert_eq!(
        err_acct.error_code.as_deref(),
        Some("SAFARI_ACCOUNT_MISMATCH")
    );
    assert!(
        !osa_log.exists() && !open_log.exists(),
        "must make ZERO osascript/open calls on account mismatch"
    );

    // 3) Free valid project record with browser_page_id="safari:77889" -> fresh TASK-B passes wantWin=77889
    cfg.stale_archive_days = 0;
    write_project_thread(
        &st_dir,
        &ProjectThreadRecord {
            project: "mochan-skills".to_string(),
            session_url: "https://gemini.google.com/u/1/app/proj77889".to_string(),
            browser_page_id: Some("safari:77889".to_string()),
            mode: "Tasks".to_string(),
            pinned_title: "Mochan-Skills".to_string(),
            known_turn_count: 1,
            safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
            safari_account: Some("reviewer-cn".to_string()),
            pending_turn: None,
            updated_at_epoch_secs: now_epoch_secs(),
        },
    )
    .unwrap();
    let mut st_a =
        read_session_state(&state_file_path(&st_dir, "mochan-skills", "TASK-A")).unwrap();
    st_a.in_progress = false;
    st_a.last_round_succeeded = true;
    write_session_state(&state_file_path(&st_dir, "mochan-skills", "TASK-A"), &st_a).unwrap();

    let out_b = run_web_review_with_overrides(
        &cfg,
        &make_req(&repo, "TASK-B", "R1", ReviewTier::Standard),
        &WebReviewOverrides {
            reuse_project_thread: true,
            ..Default::default()
        },
    )
    .expect("TASK-B must succeed reusing safari:77889");
    assert_eq!(out_b.mode, WebReviewMode::WebCompleted);
    let log_str = fs::read_to_string(&osa_log).unwrap_or_default();
    assert!(
        log_str
            .lines()
            .any(|l| l.starts_with("OSA:discover_or_verify 77889")),
        "discover_or_verify must receive wantWin=77889; log:\n{log_str}"
    );
}

// ============================================================================
// Group 18 (F2): Three-driver in-flight reentry classifies uiError/isNewTurn,
//                propagates expected_tag, preserves send_unconfirmed, 0 resubmits
// ============================================================================
#[cfg(unix)]
#[test]
fn f2_three_driver_inflight_reentry_classifies_ui_error_and_new_turn_with_expected_tag_and_zero_resubmit()
 {
    let tmp = TempDir::new("f2_three_driver_inflight");
    let repo = tmp.join("repo");
    init_git_repo(&repo);
    let noop = tmp.join("noop.sh");
    write_exec(&noop, "#!/bin/sh\nexit 0\n");

    // 1) JS check: unrelated draft tag in composer does NOT falsely trigger turn_withdrawn
    let poll_js_x = ar_route::orca_poll::build_poll_turn_js_for_turn(
        &ResponseBaseline::default(),
        0,
        Some("[Review:mochan-skills:TASK-X]"),
    );
    run_js_harness(
        "f2_unrelated_draft_not_withdrawn",
        &format!(
            r#"(() => {{
globalThis.location = {{ href: "https://gemini.google.com/app/slug-x", hostname: "gemini.google.com" }};
const ed = {{ innerText: "[Review:mochan-skills:OTHER-TASK] unrelated draft" }};
globalThis.document = {{
  body: {{ innerText: "" }},
  querySelector: (s) => s.includes("contenteditable") ? ed : null,
  querySelectorAll: () => [],
}};
const r = eval({poll_expr});
if (r.uiError === "turn_withdrawn") throw new Error("unrelated_draft_false_positive: " + JSON.stringify(r));
process.stdout.write("OK");
}})()"#,
            poll_expr = serde_json::to_string(&poll_js_x).unwrap(),
        ),
    );

    // 2) OrcaBrowser in-flight reentry: checks expected_tag injection in probe JS,
    //    classifies chat_safety_refusal / turn_withdrawn / stale_round_duplicate / UI error /
    //    unmarked new turn (reload -> stopped vs reload -> recovered), with 0 uploads & 0 clicks.
    for (case_name, ui_err, is_new, reload_recovers, want_err) in [
        (
            "orca_refusal",
            "chat_safety_refusal",
            true,
            false,
            Some("WEB_CHAT_SAFETY_REFUSAL"),
        ),
        (
            "orca_withdrawn",
            "turn_withdrawn",
            false,
            false,
            Some("WEB_TURN_WITHDRAWN"),
        ),
        (
            "orca_stale",
            "stale_round_duplicate",
            false,
            false,
            Some("WEB_STALE_ROUND_HARVESTED"),
        ),
        (
            "orca_banner",
            "出错了，请稍后重试",
            false,
            false,
            Some("WEB_SESSION_FAILED_VERIFIED"),
        ),
        (
            "orca_unmarked_fail",
            "",
            true,
            false,
            Some("WEB_SESSION_STOPPED_WITHOUT_OUTPUT"),
        ),
        ("orca_unmarked_ok", "", true, true, None),
    ] {
        let st_dir = tmp.join(format!("st-{case_name}"));
        let call_log = tmp.join(format!("log-{case_name}.txt"));
        let reload_flag = tmp.join(format!("reloaded-{case_name}.flag"));
        let fake_orca = tmp.join(format!("orca-{case_name}.sh"));
        write_exec(
            &fake_orca,
            &format!(
                r#"#!/bin/sh
echo "CMD:$*" >> "{log}"
case "$1" in
  tab) printf '%s\n' '{{"ok":true,"result":{{"tabs":[{{"browserPageId":"p-f2","url":"https://gemini.google.com/app/f2slug","active":true}}]}}}}' ;;
  goto)
    touch "{rflag}"
    printf '%s\n' '{{"ok":true}}'
    ;;
  eval)
    if [ "{rec}" = "1" ] && [ -f "{rflag}" ]; then
      printf '%s\n' '{{"ok":true,"result":{{"value":{{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":90,"thinkingLen":0,"progressLen":90,"modelResponseCount":1,"userQueryCount":1,"lastUserQueryText":"[Review:mochan-skills:TASK-X]","authBlocked":false,"url":"https://gemini.google.com/app/f2slug","text":"OK\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"CONVERGED\"}}\n<<<REVIEW_JSON_END>>>"}}}}}}'
    else
      printf '%s\n' '{{"ok":true,"result":{{"value":{{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":false,"isNewTurn":{is_new},"uiError":"{ui_err}","textLen":20,"thinkingLen":0,"progressLen":20,"modelResponseCount":1,"userQueryCount":1,"lastUserQueryText":"[Review:mochan-skills:TASK-X]","authBlocked":false,"url":"https://gemini.google.com/app/f2slug","text":""}}}}}}'
    fi
    ;;
  upload|click|fill)
    echo "FORBIDDEN:$1" >> "{log}"
    printf '%s\n' '{{"ok":true}}'
    ;;
  *) printf '%s\n' '{{"ok":true}}' ;;
esac
"#,
                log = call_log.display(),
                rflag = reload_flag.display(),
                rec = if reload_recovers { "1" } else { "0" },
                is_new = if is_new { "true" } else { "false" },
                ui_err = ui_err,
            ),
        );
        let mut cfg = make_cfg(
            &tmp,
            BrowserDriver::OrcaBrowser,
            st_dir.clone(),
            fake_orca,
            noop.clone(),
            noop.clone(),
        );
        cfg.fallback_on_web_error = false;
        cfg.task_timeout_secs = 2;
        write_session_state(
            &state_file_path(&st_dir, "mochan-skills", "TASK-X"),
            &SessionState {
                project: "mochan-skills".to_string(),
                task: "TASK-X".to_string(),
                session_url: "https://gemini.google.com/app/f2slug".to_string(),
                thread_tag: "[Review:mochan-skills:TASK-X]".to_string(),
                browser_page_id: Some("p-f2".to_string()),
                last_round: "R1".to_string(),
                updated_at_epoch_secs: now_epoch_secs(),
                archived: false,
                archive_action: None,
                in_progress: true,
                last_round_succeeded: false,
                baseline_count: 0,
                baseline_last_text: String::new(),
                tier: Some("standard".to_string()),
                bundle_path: None,
                last_mode: Some("Chat".to_string()),
                safari_app_url: None,
                safari_account: None,
            },
        )
        .unwrap();
        let res = run_web_review_with_overrides(
            &cfg,
            &make_req(&repo, "TASK-X", "R1", ReviewTier::Standard),
            &WebReviewOverrides::default(),
        );
        let log = fs::read_to_string(&call_log).unwrap_or_default();
        assert!(
            log.contains("[Review:mochan-skills:TASK-X]"),
            "{case_name}: probe JS must include expected_tag"
        );
        assert!(
            !log.contains("FORBIDDEN:"),
            "{case_name}: must perform 0 uploads/clicks; log:\n{log}"
        );
        match want_err {
            Some(code) => {
                let f = res.expect_err(&format!("{case_name}: expected {code}"));
                assert_eq!(f.exit_code, 4, "{case_name}: {f:?}");
                assert_eq!(f.error_code.as_deref(), Some(code), "{case_name}: {f:?}");
            }
            None => {
                let ok = res.unwrap_or_else(|e| {
                    panic!("{case_name}: expected reload recovery Ok, got {e:?}")
                });
                assert_eq!(ok.mode, WebReviewMode::WebCompleted);
            }
        }
    }

    // 3) Chrome in-flight reentry: checks expected_tag injection + refusal/withdrawn/unmarked reload + 0 uploads/clicks
    for (case_name, ui_err, is_new, reload_recovers, want_err) in [
        (
            "chr_refusal",
            "chat_safety_refusal",
            true,
            false,
            Some("WEB_CHAT_SAFETY_REFUSAL"),
        ),
        (
            "chr_withdrawn",
            "turn_withdrawn",
            false,
            false,
            Some("WEB_TURN_WITHDRAWN"),
        ),
        ("chr_unmarked_ok", "", true, true, None),
    ] {
        let st_dir = tmp.join(format!("st-{case_name}"));
        let log_file = tmp.join(format!("log-{case_name}.txt"));
        let rflag = tmp.join(format!("reloaded-{case_name}.flag"));
        let fake_osa = tmp.join(format!("osa-{case_name}.sh"));
        write_exec(
            &fake_osa,
            &format!(
                r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "OP:$*" >> "{log}"
case "$1" in
  discover_or_verify) printf '%s\n' '{{"ok":true,"found":true,"winId":"501","tabId":"9","url":"https://gemini.google.com/app/f2chr"}}' ;;
  reload_tab)
    touch "{rflag}"
    printf '%s\n' '{{"ok":true,"url":"https://gemini.google.com/app/f2chr"}}'
    ;;
  poll_turn)
    if [ "{rec}" = "1" ] && [ -f "{rflag}" ]; then
      printf '%s\n' '{{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":90,"thinkingLen":0,"progressLen":90,"modelResponseCount":1,"userQueryCount":1,"lastUserQueryText":"[Review:mochan-skills:TASK-X]","authBlocked":false,"url":"https://gemini.google.com/app/f2chr","text":"OK\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"CONVERGED\"}}\n<<<REVIEW_JSON_END>>>"}}'
    else
      printf '%s\n' '{{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":false,"isNewTurn":{is_new},"uiError":"{ui_err}","textLen":20,"thinkingLen":0,"progressLen":20,"modelResponseCount":1,"userQueryCount":1,"lastUserQueryText":"[Review:mochan-skills:TASK-X]","authBlocked":false,"url":"https://gemini.google.com/app/f2chr","text":""}}'
    fi
    ;;
  upload_datatransfer|insert_prompt)
    echo "FORBIDDEN:$1" >> "{log}"
    printf '%s\n' '{{"ok":true}}'
    ;;
  *) printf '%s\n' '{{"ok":true}}' ;;
esac
"#,
                log = log_file.display(),
                rflag = rflag.display(),
                rec = if reload_recovers { "1" } else { "0" },
                is_new = if is_new { "true" } else { "false" },
                ui_err = ui_err,
            ),
        );
        let fake_orca = tmp.join(format!("orca-chr-{case_name}.sh"));
        write_exec(
            &fake_orca,
            &format!(
                "#!/bin/sh\necho \"FORBIDDEN_ORCA:$*\" >> \"{}\"\nprintf '{{\"ok\":true}}'\n",
                log_file.display()
            ),
        );
        let mut cfg = make_cfg(
            &tmp,
            BrowserDriver::Chrome,
            st_dir.clone(),
            fake_orca,
            fake_osa,
            noop.clone(),
        );
        cfg.chrome_profile = Some("reviewer-cn".to_string());
        cfg.fallback_on_web_error = false;
        cfg.task_timeout_secs = 2;
        write_session_state(
            &state_file_path(&st_dir, "mochan-skills", "TASK-X"),
            &SessionState {
                project: "mochan-skills".to_string(),
                task: "TASK-X".to_string(),
                session_url: "https://gemini.google.com/app/f2chr".to_string(),
                thread_tag: "[Review:mochan-skills:TASK-X]".to_string(),
                browser_page_id: Some("chrome:501:9".to_string()),
                last_round: "R1".to_string(),
                updated_at_epoch_secs: now_epoch_secs(),
                archived: false,
                archive_action: None,
                in_progress: true,
                last_round_succeeded: false,
                baseline_count: 0,
                baseline_last_text: String::new(),
                tier: Some("standard".to_string()),
                bundle_path: None,
                last_mode: Some("Chat".to_string()),
                safari_app_url: None,
                safari_account: None,
            },
        )
        .unwrap();
        let res = run_web_review_with_overrides(
            &cfg,
            &make_req(&repo, "TASK-X", "R1", ReviewTier::Standard),
            &WebReviewOverrides::default(),
        );
        let log = fs::read_to_string(&log_file).unwrap_or_default();
        assert!(
            log.contains("[Review:mochan-skills:TASK-X]"),
            "{case_name}: Chrome poll_turn must receive expected_tag; log:\n{log}"
        );
        assert!(
            !log.contains("FORBIDDEN"),
            "{case_name}: Chrome must perform 0 uploads/clicks; log:\n{log}"
        );
        match want_err {
            Some(code) => {
                let f = res.expect_err(&format!("{case_name}: expected {code}"));
                assert_eq!(f.exit_code, 4, "{case_name}: {f:?}");
                assert_eq!(f.error_code.as_deref(), Some(code), "{case_name}: {f:?}");
            }
            None => {
                let ok = res.unwrap_or_else(|e| {
                    panic!("{case_name}: expected reload recovery Ok, got {e:?}")
                });
                assert_eq!(ok.mode, WebReviewMode::WebCompleted);
            }
        }
    }

    // 4) Safari in-flight reentry: uiError -> classified without resubmit, AND send_unconfirmed
    //    hitting NeedsTrackerSettlement preserves archive_action="send_unconfirmed" + shared lease!
    let st_saf = tmp.join("st-saf-unconf-settle");
    let saf_log = tmp.join("log-saf-unconf.txt");
    let fake_osa_saf = tmp.join("osa-saf-unconf.sh");
    write_exec(
        &fake_osa_saf,
        &format!(
            r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "OP:$1" >> "{log}"
case "$1" in
  preflight) printf '%s\n' '{{"ok":true}}' ;;
  discover_or_verify) printf '%s\n' '{{"ok":true,"found":true,"winId":"88101","url":"https://gemini.google.com/u/1/app/safunconf"}}' ;;
  poll_turn) printf '%s\n' '{{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":false,"isNewTurn":true,"uiError":"chat_safety_refusal","textLen":20,"thinkingLen":0,"progressLen":20,"modelResponseCount":1,"userQueryCount":1,"lastUserQueryText":"[Review:mochan-skills:SU-1] [Turn:SU-1:R1]","authBlocked":false,"url":"https://gemini.google.com/u/1/app/safunconf","text":"I cannot help with that."}}' ;;
  upload_datatransfer) echo "FORBIDDEN:upload" >> "{log}"; printf '%s\n' '{{"ok":true}}' ;;
  *) printf '%s\n' '{{"ok":true}}' ;;
esac
"#,
            log = saf_log.display(),
        ),
    );
    let fake_orca_saf = tmp.join("orca-saf-unconf.sh");
    write_exec(
        &fake_orca_saf,
        &format!(
            "#!/bin/sh\necho \"FORBIDDEN:click\" >> \"{}\"\nprintf '{{\"ok\":true}}'\n",
            saf_log.display()
        ),
    );
    let mut cfg_saf = make_cfg(
        &tmp,
        safari_u1_driver(),
        st_saf.clone(),
        fake_orca_saf,
        fake_osa_saf,
        noop,
    );
    cfg_saf.gemini_mode = "Tasks".to_string();
    cfg_saf.fallback_on_web_error = false;
    write_session_state(
        &state_file_path(&st_saf, "mochan-skills", "SU-1"),
        &SessionState {
            project: "mochan-skills".to_string(),
            task: "SU-1".to_string(),
            session_url: "https://gemini.google.com/u/1/app/safunconf".to_string(),
            thread_tag: "[Review:mochan-skills:SU-1]".to_string(),
            browser_page_id: Some("safari:88101".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: now_epoch_secs(),
            archived: false,
            archive_action: Some("send_unconfirmed".to_string()),
            in_progress: true,
            last_round_succeeded: false,
            baseline_count: 0,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Tasks".to_string()),
            safari_app_url: Some("https://gemini.google.com/u/1/app".to_string()),
            safari_account: Some("reviewer-cn".to_string()),
        },
    )
    .unwrap();
    write_project_thread(
        &st_saf,
        &ProjectThreadRecord {
            project: "mochan-skills".to_string(),
            session_url: "https://gemini.google.com/u/1/app/safunconf".to_string(),
            browser_page_id: Some("safari:88101".to_string()),
            mode: "Tasks".to_string(),
            pinned_title: "Mochan-Skills".to_string(),
            known_turn_count: 0,
            safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
            safari_account: Some("reviewer-cn".to_string()),
            pending_turn: Some(PendingProjectTurn {
                task: "SU-1".to_string(),
                round: "R1".to_string(),
                thread_tag: "[Review:mochan-skills:SU-1]".to_string(),
                turn_marker: "[Turn:SU-1:R1]".to_string(),
                baseline_count: 0,
                submitted_at_epoch_secs: now_epoch_secs(),
            }),
            updated_at_epoch_secs: now_epoch_secs(),
        },
    )
    .unwrap();
    let f_su = run_web_review_with_overrides(
        &cfg_saf,
        &make_req(&repo, "SU-1", "R1", ReviewTier::Standard),
        &WebReviewOverrides {
            reuse_project_thread: true,
            ..Default::default()
        },
    )
    .expect_err(
        "send_unconfirmed hitting NeedsTrackerSettlement must return SAFARI_SEND_UNCONFIRMED",
    );
    assert_eq!(f_su.exit_code, 4);
    assert_eq!(f_su.error_code.as_deref(), Some("SAFARI_SEND_UNCONFIRMED"));
    let st_after = read_session_state(&state_file_path(&st_saf, "mochan-skills", "SU-1")).unwrap();
    assert_eq!(st_after.archive_action.as_deref(), Some("send_unconfirmed"));
    assert!(st_after.in_progress);
    let pt_after = read_project_thread(&st_saf, "mochan-skills")
        .unwrap()
        .unwrap();
    assert!(
        pt_after.pending_turn.is_some(),
        "shared lease must be preserved on send_unconfirmed"
    );
    let log_su = fs::read_to_string(&saf_log).unwrap_or_default();
    assert!(!log_su.contains("FORBIDDEN"), "log:\n{log_su}");
}

// ============================================================================
// Group 19 (F1): Per-frame metadata refresh, delayed hydration, canonical lease tags,
//                pre-slug upgrade + drift zero-nav/zero-resubmit, fast probe cleanup,
//                and pre-window-discovery zero-osascript guard
// ============================================================================
#[cfg(unix)]
#[test]
fn f1_shared_project_thread_metadata_refresh_hydration_canonical_tags_precheck_drift_and_fast_probe_cleanup()
 {
    let tmp = TempDir::new("f1_shared_ownership");
    let repo = tmp.join("repo");
    init_git_repo(&repo);
    let noop = tmp.join("noop.sh");
    write_exec(&noop, "#!/bin/sh\nexit 0\n");

    // 1) TurnPollTracker::step unconditionally clears cached metadata on missing fields
    {
        let cfg_t = make_cfg(
            &tmp,
            safari_u1_driver(),
            tmp.join("st-trk"),
            noop.clone(),
            noop.clone(),
            noop.clone(),
        );
        let mut trk = TurnPollTracker::new(&cfg_t);
        let _ = trk.step(
            &cfg_t,
            "safari:1",
            &json!({
                "ready": false,
                "isGenerating": true,
                "hasStopOrAnswerBtn": true,
                "modelResponseCount": 1,
                "lastUserQueryText": "[Review:mochan-skills:T1] [Turn:T1:R1]",
                "url": "https://gemini.google.com/u/1/app/trk1"
            }),
        );
        assert_eq!(trk.last_model_response_count, Some(1));
        assert!(trk.last_user_query_text.is_some());
        let out2 = trk.step(
            &cfg_t,
            "safari:1",
            &json!({
                "ready": true,
                "isGenerating": false,
                "hasStopOrAnswerBtn": false,
                "hasMarkers": true,
                "isNewTurn": true,
                "url": "https://gemini.google.com/u/1/app/trk1",
                "text": "<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\"}\n<<<REVIEW_JSON_END>>>"
            }),
        );
        assert!(matches!(out2, PollStepOutcome::Ready { .. }));
        assert_eq!(
            trk.last_model_response_count, None,
            "must NOT reuse stale frame-1 modelResponseCount"
        );
        assert_eq!(
            trk.last_user_query_text, None,
            "must NOT reuse stale frame-1 lastUserQueryText"
        );
    }

    // 2) verify_shared_turn_ownership rejects empty/tampered pending_turn tags (no contains("") bypass)
    //    AND rejects model_response_count == None
    {
        let st_dir = tmp.join("st-empty-tag");
        fs::create_dir_all(&st_dir).unwrap();
        write_project_thread(
            &st_dir,
            &ProjectThreadRecord {
                project: "mochan-skills".to_string(),
                session_url: "https://gemini.google.com/u/1/app/emptytag1".to_string(),
                browser_page_id: Some("safari:1".to_string()),
                mode: "Tasks".to_string(),
                pinned_title: "Mochan-Skills".to_string(),
                known_turn_count: 0,
                safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
                safari_account: Some("reviewer-cn".to_string()),
                pending_turn: Some(PendingProjectTurn {
                    task: "ET-1".to_string(),
                    round: "R1".to_string(),
                    thread_tag: "".to_string(),
                    turn_marker: "".to_string(),
                    baseline_count: 0,
                    submitted_at_epoch_secs: now_epoch_secs(),
                }),
                updated_at_epoch_secs: now_epoch_secs(),
            },
        )
        .unwrap();
        let err_empty = verify_shared_turn_ownership(
            &st_dir,
            "mochan-skills",
            "ET-1",
            "R1",
            &ResponseBaseline::default(),
            Some(1),
            Some("[Review:mochan-skills:ET-1] [Turn:ET-1:R1]"),
            "<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\"}\n<<<REVIEW_JSON_END>>>",
            "@adaptive-review",
        )
        .expect_err("empty lease tags must be rejected");
        assert_eq!(err_empty.code, "WEB_PROJECT_THREAD_OWNERSHIP_LOST");
        assert!(
            err_empty.message.contains("lease_turn_tags_invalid"),
            "{:?}",
            err_empty
        );

        // Fix tags, test model_response_count == None -> must be rejected!
        let mut rec = read_project_thread(&st_dir, "mochan-skills")
            .unwrap()
            .unwrap();
        rec.pending_turn.as_mut().unwrap().thread_tag = "[Review:mochan-skills:ET-1]".to_string();
        rec.pending_turn.as_mut().unwrap().turn_marker = "[Turn:ET-1:R1]".to_string();
        write_project_thread(&st_dir, &rec).unwrap();
        let err_none_cnt = verify_shared_turn_ownership(
            &st_dir,
            "mochan-skills",
            "ET-1",
            "R1",
            &ResponseBaseline::default(),
            None,
            Some("[Review:mochan-skills:ET-1] [Turn:ET-1:R1]"),
            "<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\"}\n<<<REVIEW_JSON_END>>>",
            "@adaptive-review",
        )
        .expect_err("None model_response_count must be rejected");
        assert_eq!(err_none_cnt.code, "WEB_PROJECT_THREAD_OWNERSHIP_LOST");
    }

    // 3) Delayed hydration via web-wait: frame 1 ready=true & lastUserQueryText="", frame 2 hydrated -> succeeds!
    {
        let st_dir = tmp.join("st-hydrate");
        let counter = tmp.join("hyd-cnt.txt");
        let osa = tmp.join("osa-hyd.sh");
        write_exec(
            &osa,
            &format!(
                r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
case "$1" in
  preflight) printf '%s\n' '{{"ok":true}}' ;;
  discover_or_verify) printf '%s\n' '{{"ok":true,"found":true,"winId":"61001","url":"https://gemini.google.com/u/1/app/hydslug"}}' ;;
  poll_turn)
    N=$(cat "{cnt}" 2>/dev/null || echo 0)
    N=$((N + 1))
    echo "$N" > "{cnt}"
    if [ "$N" -eq 1 ]; then
      printf '%s\n' '{{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":90,"thinkingLen":0,"progressLen":90,"modelResponseCount":1,"userQueryCount":0,"lastUserQueryText":"","authBlocked":false,"url":"https://gemini.google.com/u/1/app/hydslug","text":"OK\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"CONVERGED\"}}\n<<<REVIEW_JSON_END>>>"}}'
    else
      printf '%s\n' '{{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":90,"thinkingLen":0,"progressLen":90,"modelResponseCount":1,"userQueryCount":1,"lastUserQueryText":"[Review:mochan-skills:HYD-1] [Turn:HYD-1:R1] adaptive-review","authBlocked":false,"url":"https://gemini.google.com/u/1/app/hydslug","text":"OK\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"CONVERGED\"}}\n<<<REVIEW_JSON_END>>>"}}'
    fi
    ;;
  *) printf '%s\n' '{{"ok":true}}' ;;
esac
"#,
                cnt = counter.display(),
            ),
        );
        let cfg = make_cfg(
            &tmp,
            safari_u1_driver(),
            st_dir.clone(),
            noop.clone(),
            osa,
            noop.clone(),
        );
        write_session_state(
            &state_file_path(&st_dir, "mochan-skills", "HYD-1"),
            &SessionState {
                project: "mochan-skills".to_string(),
                task: "HYD-1".to_string(),
                session_url: "https://gemini.google.com/u/1/app/hydslug".to_string(),
                thread_tag: "[Review:mochan-skills:HYD-1]".to_string(),
                browser_page_id: Some("safari:61001".to_string()),
                last_round: "R1".to_string(),
                updated_at_epoch_secs: now_epoch_secs(),
                archived: false,
                archive_action: None,
                in_progress: true,
                last_round_succeeded: false,
                baseline_count: 0,
                baseline_last_text: String::new(),
                tier: Some("standard".to_string()),
                bundle_path: None,
                last_mode: Some("Tasks".to_string()),
                safari_app_url: Some("https://gemini.google.com/u/1/app".to_string()),
                safari_account: Some("reviewer-cn".to_string()),
            },
        )
        .unwrap();
        write_project_thread(
            &st_dir,
            &ProjectThreadRecord {
                project: "mochan-skills".to_string(),
                session_url: "https://gemini.google.com/u/1/app/hydslug".to_string(),
                browser_page_id: Some("safari:61001".to_string()),
                mode: "Tasks".to_string(),
                pinned_title: "Mochan-Skills".to_string(),
                known_turn_count: 0,
                safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
                safari_account: Some("reviewer-cn".to_string()),
                pending_turn: Some(PendingProjectTurn {
                    task: "HYD-1".to_string(),
                    round: "R1".to_string(),
                    thread_tag: "[Review:mochan-skills:HYD-1]".to_string(),
                    turn_marker: "[Turn:HYD-1:R1]".to_string(),
                    baseline_count: 0,
                    submitted_at_epoch_secs: now_epoch_secs(),
                }),
                updated_at_epoch_secs: now_epoch_secs(),
            },
        )
        .unwrap();
        let out = wait_web_review_detailed(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: "HYD-1".to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: false,
            },
        )
        .expect("delayed hydration must settle on frame 2 and succeed");
        assert_eq!(out.mode, WebReviewMode::WebCompleted);
        let rec = read_project_thread(&st_dir, "mochan-skills")
            .unwrap()
            .unwrap();
        assert!(rec.pending_turn.is_none());
    }

    // 4) Split pre-slug upgrade (.state.json=/u/1/app, .project-thread.json=/u/1/app/new-slug-1)
    //    (a) On /u/1/app/new-slug-1 -> web-wait writes back upgraded URL, harvests & clears lease (known_turn_count=1)
    //    (b) On /u/1/app/drifted-slug -> BOTH web-wait and reentry web-review fail with WEB_TAB_URL_DRIFTED,
    //        goto_wait_history == 0, uploads == 0, clicks == 0, in_progress == false
    for (sub, live_url, expect_ok) in [
        (
            "upgrade_ok",
            "https://gemini.google.com/u/1/app/new-slug-1",
            true,
        ),
        (
            "drift_wait",
            "https://gemini.google.com/u/1/app/drifted-slug",
            false,
        ),
        (
            "drift_reentry",
            "https://gemini.google.com/u/1/app/drifted-slug",
            false,
        ),
    ] {
        let st_dir = tmp.join(format!("st-{sub}"));
        let log_f = tmp.join(format!("log-{sub}.txt"));
        let osa = tmp.join(format!("osa-{sub}.sh"));
        write_exec(
            &osa,
            &format!(
                r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "OP:$1" >> "{log}"
case "$1" in
  preflight) printf '%s\n' '{{"ok":true}}' ;;
  discover_or_verify) printf '%s\n' '{{"ok":true,"found":true,"winId":"62001","url":"{url}"}}' ;;
  poll_turn) printf '%s\n' '{{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":90,"thinkingLen":0,"progressLen":90,"modelResponseCount":1,"userQueryCount":1,"lastUserQueryText":"[Review:mochan-skills:UP-A] [Turn:UP-A:R1] adaptive-review","authBlocked":false,"url":"{url}","text":"OK\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"CONVERGED\"}}\n<<<REVIEW_JSON_END>>>"}}' ;;
  goto_wait_history|upload_datatransfer) echo "FORBIDDEN:$1" >> "{log}"; printf '%s\n' '{{"ok":true}}' ;;
  *) printf '%s\n' '{{"ok":true}}' ;;
esac
"#,
                log = log_f.display(),
                url = live_url,
            ),
        );
        let orca = tmp.join(format!("orca-{sub}.sh"));
        write_exec(
            &orca,
            &format!(
                "#!/bin/sh\necho \"FORBIDDEN:click\" >> \"{}\"\nprintf '{{\"ok\":true}}'\n",
                log_f.display()
            ),
        );
        let mut cfg = make_cfg(
            &tmp,
            safari_u1_driver(),
            st_dir.clone(),
            orca,
            osa,
            noop.clone(),
        );
        cfg.gemini_mode = "Tasks".to_string();
        write_session_state(
            &state_file_path(&st_dir, "mochan-skills", "UP-A"),
            &SessionState {
                project: "mochan-skills".to_string(),
                task: "UP-A".to_string(),
                session_url: "https://gemini.google.com/u/1/app".to_string(),
                thread_tag: "[Review:mochan-skills:UP-A]".to_string(),
                browser_page_id: Some("safari:62001".to_string()),
                last_round: "R1".to_string(),
                updated_at_epoch_secs: now_epoch_secs(),
                archived: false,
                archive_action: None,
                in_progress: true,
                last_round_succeeded: false,
                baseline_count: 0,
                baseline_last_text: String::new(),
                tier: Some("standard".to_string()),
                bundle_path: None,
                last_mode: Some("Tasks".to_string()),
                safari_app_url: Some("https://gemini.google.com/u/1/app".to_string()),
                safari_account: Some("reviewer-cn".to_string()),
            },
        )
        .unwrap();
        write_project_thread(
            &st_dir,
            &ProjectThreadRecord {
                project: "mochan-skills".to_string(),
                session_url: "https://gemini.google.com/u/1/app/new-slug-1".to_string(),
                browser_page_id: Some("safari:62001".to_string()),
                mode: "Tasks".to_string(),
                pinned_title: "Mochan-Skills".to_string(),
                known_turn_count: 0,
                safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
                safari_account: Some("reviewer-cn".to_string()),
                pending_turn: Some(PendingProjectTurn {
                    task: "UP-A".to_string(),
                    round: "R1".to_string(),
                    thread_tag: "[Review:mochan-skills:UP-A]".to_string(),
                    turn_marker: "[Turn:UP-A:R1]".to_string(),
                    baseline_count: 0,
                    submitted_at_epoch_secs: now_epoch_secs(),
                }),
                updated_at_epoch_secs: now_epoch_secs(),
            },
        )
        .unwrap();

        if sub == "drift_reentry" {
            let err = run_web_review_with_overrides(
                &cfg,
                &make_req(&repo, "UP-A", "R1", ReviewTier::Standard),
                &WebReviewOverrides {
                    reuse_project_thread: true,
                    ..Default::default()
                },
            )
            .expect_err("drifted reentry must fail with WEB_TAB_URL_DRIFTED");
            assert_eq!(err.exit_code, 4);
            assert_eq!(err.error_code.as_deref(), Some("WEB_TAB_URL_DRIFTED"));
            let st_after =
                read_session_state(&state_file_path(&st_dir, "mochan-skills", "UP-A")).unwrap();
            assert!(!st_after.in_progress);
        } else {
            let res = wait_web_review_detailed(
                &cfg,
                &WebWaitRequest {
                    project: "mochan-skills".to_string(),
                    task: "UP-A".to_string(),
                    round: Some("R1".to_string()),
                    allow_local_fallback: false,
                },
            );
            if expect_ok {
                let ok = res.expect("pre-slug upgrade web-wait must harvest");
                assert_eq!(ok.mode, WebReviewMode::WebCompleted);
                let st_after =
                    read_session_state(&state_file_path(&st_dir, "mochan-skills", "UP-A")).unwrap();
                assert_eq!(
                    st_after.session_url,
                    "https://gemini.google.com/u/1/app/new-slug-1"
                );
                let rec = read_project_thread(&st_dir, "mochan-skills")
                    .unwrap()
                    .unwrap();
                assert!(rec.pending_turn.is_none());
                assert_eq!(rec.known_turn_count, 1);
            } else {
                let err = res.expect_err("drifted web-wait must fail with WEB_TAB_URL_DRIFTED");
                assert_eq!(err.exit_code, 4);
                assert_eq!(err.error_code.as_deref(), Some("WEB_TAB_URL_DRIFTED"));
                let st_after =
                    read_session_state(&state_file_path(&st_dir, "mochan-skills", "UP-A")).unwrap();
                assert!(!st_after.in_progress);
            }
        }
        let log = fs::read_to_string(&log_f).unwrap_or_default();
        assert!(!log.contains("FORBIDDEN:"), "{sub}: log:\n{log}");
    }

    // 5) Same-driver fast probe Completed ownership rejection closes TASK-A in_progress=false
    //    AND leaves TASK-B's pending_turn lease intact!
    {
        let st_dir = tmp.join("st-fast-reject");
        let osa = tmp.join("osa-fast-reject.sh");
        write_exec(
            &osa,
            r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
case "$1" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"63001","url":"https://gemini.google.com/u/1/app/shared63"}' ;;
  poll_turn) printf '%s\n' '{"ready":true,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasFinishedControls":true,"hasMarkers":true,"isNewTurn":true,"uiError":"","textLen":90,"thinkingLen":0,"progressLen":90,"modelResponseCount":1,"userQueryCount":1,"lastUserQueryText":"[Review:mochan-skills:TASK-B] [Turn:TASK-B:R1]","authBlocked":false,"url":"https://gemini.google.com/u/1/app/shared63","text":"OTHER\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\"}\n<<<REVIEW_JSON_END>>>"}' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"#,
        );
        let mut cfg = make_cfg(
            &tmp,
            safari_u1_driver(),
            st_dir.clone(),
            noop.clone(),
            osa,
            noop.clone(),
        );
        cfg.gemini_mode = "Tasks".to_string();
        write_session_state(
            &state_file_path(&st_dir, "mochan-skills", "TASK-A"),
            &SessionState {
                project: "mochan-skills".to_string(),
                task: "TASK-A".to_string(),
                session_url: "https://gemini.google.com/u/1/app/shared63".to_string(),
                thread_tag: "[Review:mochan-skills:TASK-A]".to_string(),
                browser_page_id: Some("safari:63001".to_string()),
                last_round: "R1".to_string(),
                updated_at_epoch_secs: now_epoch_secs(),
                archived: false,
                archive_action: None,
                in_progress: true,
                last_round_succeeded: false,
                baseline_count: 0,
                baseline_last_text: String::new(),
                tier: Some("standard".to_string()),
                bundle_path: None,
                last_mode: Some("Tasks".to_string()),
                safari_app_url: Some("https://gemini.google.com/u/1/app".to_string()),
                safari_account: Some("reviewer-cn".to_string()),
            },
        )
        .unwrap();
        write_project_thread(
            &st_dir,
            &ProjectThreadRecord {
                project: "mochan-skills".to_string(),
                session_url: "https://gemini.google.com/u/1/app/shared63".to_string(),
                browser_page_id: Some("safari:63001".to_string()),
                mode: "Tasks".to_string(),
                pinned_title: "Mochan-Skills".to_string(),
                known_turn_count: 0,
                safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
                safari_account: Some("reviewer-cn".to_string()),
                pending_turn: Some(PendingProjectTurn {
                    task: "TASK-B".to_string(),
                    round: "R1".to_string(),
                    thread_tag: "[Review:mochan-skills:TASK-B]".to_string(),
                    turn_marker: "[Turn:TASK-B:R1]".to_string(),
                    baseline_count: 0,
                    submitted_at_epoch_secs: now_epoch_secs(),
                }),
                updated_at_epoch_secs: now_epoch_secs(),
            },
        )
        .unwrap();
        let err = run_web_review_with_overrides(
            &cfg,
            &make_req(&repo, "TASK-A", "R1", ReviewTier::Standard),
            &WebReviewOverrides {
                reuse_project_thread: true,
                ..Default::default()
            },
        )
        .expect_err("TASK-A fast probe must reject TASK-B reply");
        assert_eq!(err.exit_code, 4);
        assert_eq!(
            err.error_code.as_deref(),
            Some("WEB_PROJECT_THREAD_OWNERSHIP_LOST")
        );
        let st_a =
            read_session_state(&state_file_path(&st_dir, "mochan-skills", "TASK-A")).unwrap();
        assert!(
            !st_a.in_progress,
            "TASK-A must be closed on fast probe rejection"
        );
        let rec = read_project_thread(&st_dir, "mochan-skills")
            .unwrap()
            .unwrap();
        assert_eq!(
            rec.pending_turn.as_ref().map(|p| p.task.as_str()),
            Some("TASK-B"),
            "TASK-B lease must remain untouched!"
        );
    }

    // 6) Missing .project-thread.json or routing mismatch blocks BEFORE window discovery (osascript == 0)
    for (case_name, seed_mismatch_rec) in [("missing_rec", false), ("mismatch_rec", true)] {
        let st_dir = tmp.join(format!("st-prewin-{case_name}"));
        let osa_log = tmp.join(format!("osa-prewin-{case_name}.log"));
        let osa = tmp.join(format!("osa-prewin-{case_name}.sh"));
        write_exec(
            &osa,
            &format!(
                "#!/bin/sh\necho \"CALLED:$*\" >> \"{}\"\nprintf '{{\"ok\":true}}'\n",
                osa_log.display()
            ),
        );
        let mut cfg = make_cfg(
            &tmp,
            safari_u1_driver(),
            st_dir.clone(),
            noop.clone(),
            osa,
            noop.clone(),
        );
        cfg.gemini_mode = "Tasks".to_string();
        write_session_state(
            &state_file_path(&st_dir, "mochan-skills", "PRE-1"),
            &SessionState {
                project: "mochan-skills".to_string(),
                task: "PRE-1".to_string(),
                session_url: "https://gemini.google.com/u/1/app/pre1slug".to_string(),
                thread_tag: "[Review:mochan-skills:PRE-1]".to_string(),
                browser_page_id: Some("safari:64001".to_string()),
                last_round: "R1".to_string(),
                updated_at_epoch_secs: now_epoch_secs(),
                archived: false,
                archive_action: None,
                in_progress: true,
                last_round_succeeded: false,
                baseline_count: 0,
                baseline_last_text: String::new(),
                tier: Some("standard".to_string()),
                bundle_path: None,
                last_mode: Some("Tasks".to_string()),
                safari_app_url: Some("https://gemini.google.com/u/1/app".to_string()),
                safari_account: Some("reviewer-cn".to_string()),
            },
        )
        .unwrap();
        if seed_mismatch_rec {
            write_project_thread(
                &st_dir,
                &ProjectThreadRecord {
                    project: "mochan-skills".to_string(),
                    session_url: "https://gemini.google.com/u/1/app/pre1slug".to_string(),
                    browser_page_id: Some("safari:64001".to_string()),
                    mode: "Tasks".to_string(),
                    pinned_title: "Mochan-Skills".to_string(),
                    known_turn_count: 0,
                    safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
                    safari_account: Some("wrong-acct".to_string()),
                    pending_turn: None,
                    updated_at_epoch_secs: now_epoch_secs(),
                },
            )
            .unwrap();
        }
        let err = wait_web_review_detailed(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: "PRE-1".to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: false,
            },
        )
        .expect_err("must block before window discovery");
        assert_eq!(err.exit_code, 4);
        assert_eq!(
            err.error_code.as_deref(),
            Some(if seed_mismatch_rec {
                "SAFARI_ACCOUNT_MISMATCH"
            } else {
                "WEB_PROJECT_THREAD_OWNERSHIP_LOST"
            })
        );
        assert!(
            !osa_log.exists(),
            "{case_name}: osascript must NOT be called (got: {:?})",
            fs::read_to_string(&osa_log).ok()
        );
    }
}
