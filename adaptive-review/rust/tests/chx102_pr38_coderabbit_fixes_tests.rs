use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use ar_route::chrome_jxa::{ChromeTabTarget, jxa_reload_tab};
use ar_route::chrome_jxa_script::JXA_DISPATCH_SCRIPT;
#[cfg(unix)]
use ar_route::config::{ArchiveFallback, BrowserDriver, ChromeRuntimePaths, WebConfig};
#[cfg(unix)]
use ar_route::diff::DiffSource;
#[cfg(unix)]
use ar_route::orca_browser::{detect_explicit_active_mode, select_gemini_mode};
#[cfg(unix)]
use ar_route::router::ReviewTier;
#[cfg(unix)]
use ar_route::web_gemini::{WebReviewRequest, archive_web_session, run_web_review_detailed};
#[cfg(unix)]
use ar_route::web_state::{read_session_state, state_file_path, sweep_stale_sessions};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "ar-route-chx102-r3-{}-{id}-{label}",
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
        )
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-m", "init"]);
    git(&["checkout", "-b", "feat/chx102-r3"]);
    let body: String = (0..55).fold("pub fn base() -> i32 { 1 }\n".to_string(), |mut s, i| {
        s.push_str(&format!("pub fn g_{i}() -> i32 {{ {i} }}\n"));
        s
    });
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
        fs::write(&p, r#"{"profile":{"info_cache":{"Profile 2":{"name":"WorkDev","user_name":"reviewer-cn@example.com"}}}}"#).unwrap();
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
        stale_archive_days: 3,
    }
}

#[cfg(unix)]
fn orca_cfg(tmp: &TempDir, state: &Path, orca: PathBuf) -> WebConfig {
    make_cfg(
        tmp,
        BrowserDriver::OrcaBrowser,
        state.to_path_buf(),
        orca,
        PathBuf::from("/usr/bin/osascript"),
    )
}

#[cfg(unix)]
fn chrome_cfg(tmp: &TempDir, state: &Path, osa: PathBuf) -> WebConfig {
    make_cfg(
        tmp,
        BrowserDriver::Chrome,
        state.to_path_buf(),
        tmp.join("noop"),
        osa,
    )
}

#[cfg(unix)]
fn is_archived(dir: &Path, task: &str) -> bool {
    read_session_state(&state_file_path(dir, "mochan-skills", task))
        .unwrap()
        .archived
}

#[cfg(unix)]
fn write_state(dir: &Path, task: &str, pid: &str, slug: &str, tag: &str, in_prog: bool) {
    let st = serde_json::json!({
        "project":"mochan-skills","task":task,"session_url":format!("https://gemini.google.com/app/{slug}"),
        "thread_tag":tag,"browser_page_id":pid,"last_round":"R1","updated_at_epoch_secs":1000,
        "archived":false,"in_progress":in_prog,"last_round_succeeded":!in_prog,
        "baseline_count":0,"baseline_last_text":"","tier":"standard","last_mode":"Chat"
    });
    fs::write(state_file_path(dir, "mochan-skills", task), st.to_string()).unwrap();
}

#[cfg(unix)]
fn make_req(repo: &Path, task: &str, tier: ReviewTier) -> WebReviewRequest {
    WebReviewRequest {
        repo: repo.to_path_buf(),
        source: DiffSource::Range("main...HEAD".into()),
        project: "mochan-skills".into(),
        task: task.into(),
        round: "R1".into(),
        tier_override: Some(tier),
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    }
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

fn jxa_body_without_objc() -> String {
    JXA_DISPATCH_SCRIPT
        .strip_prefix("ObjC.import(\"Foundation\");")
        .expect("JXA script must start with ObjC.import")
        .to_string()
}

#[cfg(unix)]
#[test]
fn drift_and_inflight_reentry_preserve_saved_thread_url_across_both_drivers() {
    let tmp = TempDir::new("drift_reentry");
    let repo = tmp.join("repo");
    init_repo(&repo);
    let (sc, so) = (tmp.join("sc"), tmp.join("so"));
    fs::create_dir_all(&sc).unwrap();
    fs::create_dir_all(&so).unwrap();

    // 1) jxa_reload_tab preserves expected_url and strips query/fragment from diagnostic message
    let mock_osa_dr = tmp.join("osa-dr.sh");
    write_exec(
        &mock_osa_dr,
        r#"#!/bin/sh
printf '%s\n' '{"ok":false,"error_code":"WEB_TAB_URL_DRIFTED","error":"tab_url_drifted_before_reload","url":"https://example.com/x?token=secret#frag"}'
"#,
    );
    let cfg_dr = chrome_cfg(&tmp, &sc, mock_osa_dr);
    let target = ChromeTabTarget {
        win_id: "1".into(),
        tab_id: "2".into(),
        url: "https://gemini.google.com/app/slug-a".into(),
    };
    let e_rel =
        jxa_reload_tab(&cfg_dr, &target, "https://gemini.google.com/app/slug-a").unwrap_err();
    assert_eq!(e_rel.code, "WEB_TAB_URL_DRIFTED");
    assert_eq!(
        e_rel.session_url.as_deref(),
        Some("https://gemini.google.com/app/slug-a")
    );
    assert!(
        !e_rel.message.contains("secret")
            && !e_rel.message.contains("#frag")
            && e_rel.message.contains("https://example.com/x")
    );

    // 2) JS engine executes reload_tab drift branch directly -> t.reloadCalled === false
    let js_script = jxa_body_without_objc();
    run_js_harness(
        "reload_tab_zero_nav",
        &format!(
            r#"(() => {{
const delay = () => {{}};
let reloadCalled = false;
const tab = {{ id: () => "2", url: () => "https://example.com/x?token=secret#frag", reload: () => {{ reloadCalled = true; }}, loading: () => false, execute: () => "false" }};
const Application = () => ({{ running: () => true, windows: {{ byId: () => ({{ tabs: () => [tab] }}) }} }});
{js_script}
const res = JSON.parse(run(["reload_tab", "1", "2", "https://gemini.google.com/app/slug-a"]));
if (reloadCalled) throw new Error("reload must not be called on drift");
if (res.ok || res.error_code !== "WEB_TAB_URL_DRIFTED") throw new Error("unexpected res: " + JSON.stringify(res));
return "OK";
}})()"#
        ),
    );

    // 3) Chrome & Orca in-flight re-entry: find_existing_* returns slug-a, probe returns slug-b (Completed & ActiveGenerating)
    for probe_kind in ["completed", "active"] {
        let poll_json = if probe_kind == "completed" {
            r#"{"ready":true,"isGenerating":false,"authBlocked":false,"url":"https://gemini.google.com/app/slug-b","text":"OK\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>"}"#
        } else {
            r#"{"ready":false,"isGenerating":true,"authBlocked":false,"url":"https://gemini.google.com/app/slug-b","text":""}"#
        };

        let task_c = format!("C-{probe_kind}");
        let tag_c = format!("[Review:mochan-skills:{task_c}]");
        write_state(&sc, &task_c, "chrome:10:20", "slug-a", &tag_c, true);
        let osa_c = tmp.join(&format!("osa-{probe_kind}.sh"));
        write_exec(
            &osa_c,
            &format!(
                r#"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
case "$1" in
  preflight) printf '%s\n' '{{"ok":true}}' ;;
  discover_or_verify) printf '%s\n' '{{"ok":true,"found":true,"winId":"10","tabId":"20","url":"https://gemini.google.com/app/slug-a","email":"reviewer-cn@example.com"}}' ;;
  poll_turn) printf '%s\n' '{poll_json}' ;;
  *) printf '%s\n' '{{"ok":true}}' ;;
esac
"#
            ),
        );
        let cfg_c = chrome_cfg(&tmp, &sc, osa_c);
        let ec = run_web_review_detailed(&cfg_c, &make_req(&repo, &task_c, ReviewTier::Standard))
            .unwrap_err();
        assert_eq!(ec.error_code.as_deref(), Some("WEB_TAB_URL_DRIFTED"));
        assert_eq!(
            read_session_state(&state_file_path(&sc, "mochan-skills", &task_c))
                .unwrap()
                .session_url,
            "https://gemini.google.com/app/slug-a"
        );

        let task_o = format!("O-{probe_kind}");
        let tag_o = format!("[Review:mochan-skills:{task_o}]");
        write_state(&so, &task_o, "p-re", "slug-a", &tag_o, true);
        let orca_o = tmp.join(&format!("orca-{probe_kind}.sh"));
        write_exec(
            &orca_o,
            &format!(
                r#"#!/bin/sh
case "$1" in
  tab) printf '%s\n' '{{"ok":true,"result":{{"tabs":[{{"browserPageId":"p-re","url":"https://gemini.google.com/app/slug-a","title":"Gemini"}}]}}}}' ;;
  eval) printf '%s\n' '{{"ok":true,"result":{{"value":{poll_json}}}}}' ;;
  *) printf '%s\n' '{{"ok":true,"result":{{}}}}' ;;
esac
"#
            ),
        );
        let cfg_o = orca_cfg(&tmp, &so, orca_o);
        let eo = run_web_review_detailed(&cfg_o, &make_req(&repo, &task_o, ReviewTier::Standard))
            .unwrap_err();
        assert_eq!(eo.error_code.as_deref(), Some("WEB_TAB_URL_DRIFTED"));
        assert_eq!(
            read_session_state(&state_file_path(&so, "mochan-skills", &task_o))
                .unwrap()
                .session_url,
            "https://gemini.google.com/app/slug-a"
        );
    }
}

#[test]
fn chrome_jxa_thinking_and_model_switch_verify_post_click_state_with_retries() {
    let js_script = jxa_body_without_objc();
    run_js_harness(
        "thinking_and_model_verify",
        &format!(
            r#"(() => {{
const delay = () => {{}};
{js_script}
const REAL_CARBON_LBL = "打开模式选择器，当前模式为“Carbon”";
const makeMockTab = (cfg) => {{
  let readCount = 0, chkCount = 0;
  const st = {{ reopens: 0, dismissed: false }};
  const pickers = cfg.pickers || [REAL_CARBON_LBL];
  const checkedSeq = cfg.checked || ["unchecked"];
  return {{
    st, id: () => "2", url: () => "https://gemini.google.com/app", loading: () => false,
    execute: ({{ javascript }}) => {{
      if (javascript.includes(".cdk-overlay-backdrop")) {{ st.dismissed = true; return ""; }}
      if (javascript.includes("__arVerifyThinking")) {{
        const v = checkedSeq[Math.min(chkCount, checkedSeq.length - 1)];
        chkCount++;
        return v;
      }}
      if (javascript.includes("location.pathname")) return "no";
      if (javascript.includes("findBtn")) return "active";
      if (javascript.includes("getAttribute('aria-label')") && !javascript.includes("querySelectorAll")) {{
        const v = pickers[Math.min(readCount, pickers.length - 1)];
        readCount++;
        return v;
      }}
      if (javascript.includes("aria-expanded")) {{ st.reopens++; return "ok"; }}
      if (javascript.includes("思考等级|thinking level")) return "ok";
      if (javascript.includes("aria-checked")) return cfg.pickThinking ? cfg.pickThinking(javascript) : "ok";
      if (javascript.includes("menuitemradio") && javascript.includes("kw =")) return cfg.pickModel || "ok";
      return "";
    }}
  }};
}};
const runWithTab = (tab, argv) => {{
  tab.st.dismissed = false;
  const chrome = {{ running: () => true, windows: {{ byId: () => ({{ tabs: () => [tab] }}) }} }};
  globalThis.Application = () => chrome;
  return JSON.parse(run(argv));
}};
// 1) Real live Gemini 4 Carbon outer label (no level word) + submenu aria-checked="true" -> ok: true
const tLive = makeMockTab({{ pickers: [REAL_CARBON_LBL], checked: ["checked"] }});
const rLive = runWithTab(tLive, ["set_thinking", "1", "2", "low"]);
if (!rLive.ok || !tLive.st.dismissed) throw new Error("case_live: " + JSON.stringify(rLive));
// 2) Real outer label + submenu closed after click -> reopens once (total 2 aria-expanded opens) and sees checked -> ok: true
const tReopen = makeMockTab({{ pickers: [REAL_CARBON_LBL], checked: ["closed", "checked"] }});
const rReopen = runWithTab(tReopen, ["set_thinking", "1", "2", "low"]);
if (!rReopen.ok || tReopen.st.reopens !== 2 || !tReopen.st.dismissed) throw new Error("case_reopen: " + JSON.stringify({{ rReopen, st: tReopen.st }}));
// 3) Real outer label + submenu stays unchecked -> WEB_THINKING_UNAVAILABLE + dismissed
const tUnchk = makeMockTab({{ pickers: [REAL_CARBON_LBL], checked: ["unchecked"] }});
const rUnchk = runWithTab(tUnchk, ["set_thinking", "1", "2", "low"]);
if (rUnchk.ok || rUnchk.error_code !== "WEB_THINKING_UNAVAILABLE" || !tUnchk.st.dismissed) throw new Error("case_unchk: " + JSON.stringify(rUnchk));
// 4) Outer shows wrong level ("Carbon 中") + submenu unchecked -> WEB_THINKING_UNAVAILABLE + dismissed
const tStale = makeMockTab({{ pickers: ["打开模式选择器，当前模式为“Carbon 中”"], checked: ["unchecked"] }});
const r2 = runWithTab(tStale, ["set_thinking", "1", "2", "low"]);
if (r2.ok || r2.error_code !== "WEB_THINKING_UNAVAILABLE" || !tStale.st.dismissed) throw new Error("case_stale: " + JSON.stringify(r2));
// 5) Outer explicitly shows target ("Carbon 低") on retry -> passes directly
const tOuter = makeMockTab({{ pickers: ["Neon", "Neon", REAL_CARBON_LBL, "打开模式选择器，当前模式为“Carbon 中”", "打开模式选择器，当前模式为“Carbon 低”"], checked: ["closed"] }});
const rOuter = runWithTab(tOuter, ["prepare_chat", "1", "2", "Carbon", "low", "Chat"]);
if (!rOuter.ok || !tOuter.st.dismissed) throw new Error("case_outer: " + JSON.stringify(rOuter));
// 6) Disabled thinking item + empty model picker -> errors + dismissed
const tDis = makeMockTab({{ pickThinking: (js) => {{ if (!js.includes("disabled") || !js.includes("aria-disabled")) throw new Error("no disabled filter"); return "missing"; }} }});
const r1 = runWithTab(tDis, ["set_thinking", "1", "2", "low"]);
if (r1.ok || r1.error_code !== "WEB_THINKING_UNAVAILABLE" || !tDis.st.dismissed) throw new Error("case_dis: " + JSON.stringify(r1));
const tEmpty = makeMockTab({{ pickers: ["Neon", "", "", "", ""] }});
const r3 = runWithTab(tEmpty, ["prepare_chat", "1", "2", "Carbon", "", "Chat"]);
if (r3.ok || r3.error_code !== "WEB_MODEL_UNAVAILABLE" || !tEmpty.st.dismissed) throw new Error("case_empty_model: " + JSON.stringify(r3));
return "OK";
}})()"#
        ),
    );
}

#[cfg(unix)]
#[test]
fn sidebar_archive_strict_url_matching_and_no_cross_url_tag_collision() {
    let tmp = TempDir::new("strict_sidebar");
    let so = tmp.join("so");
    fs::create_dir_all(&so).unwrap();

    // 1) Chrome JXA archive_thread DOM-level verification via JS engine
    let js_script = jxa_body_without_objc();
    run_js_harness(
        "chrome_archive_strict_href",
        &format!(
            r#"(() => {{
const delay = () => {{}};
globalThis.MouseEvent = function() {{}};
globalThis.PointerEvent = function() {{}};
{js_script}
const evalArchive = (anchors, slug, tag) => {{
  let clickedBtn = null;
  const rows = anchors.map((a, idx) => {{
    const btn = {{ clicked: false, click() {{ this.clicked = true; clickedBtn = a.id; }} }};
    const row = {{
      dispatchEvent() {{}},
      querySelectorAll: (sel) => sel.includes('a[href*="/app/"]') ? (a.href && a.href.includes('/app/') ? [anchorObj] : []) : [],
      querySelector: () => btn,
      parentElement: null
    }};
    const anchorObj = {{
      getAttribute: (k) => k === 'href' ? a.href : '',
      innerText: a.text || '',
      dispatchEvent() {{}},
      parentElement: row
    }};
    return {{ anchorObj, row, btn }};
  }});
  const origDoc = globalThis.document;
  const origLoc = globalThis.location;
  globalThis.location = {{ origin: "https://gemini.google.com" }};
  globalThis.document = {{
    baseURI: "https://gemini.google.com/app",
    querySelectorAll: (sel) => {{
      if (sel === 'a[href*="/app/"]') return rows.map(r => r.anchorObj).filter(a => (a.getAttribute('href') || '').includes('/app/'));
      if (sel === 'a') return rows.map(r => r.anchorObj);
      if (sel.includes('menuitem')) return [{{ getAttribute: () => 'menuitem', innerText: '归档', click() {{}} }}];
      return [];
    }},
    querySelector: () => null
  }};
  const tab = {{
    id: () => "2", url: () => "https://gemini.google.com/app", loading: () => false,
    execute: ({{ javascript }}) => {{
      if (javascript.includes("pageAuthBlocked")) return JSON.stringify({{ hasUi: true, pageAuthBlocked: false, emails: [], busyGenerating: false }});
      return eval(javascript);
    }}
  }};
  globalThis.Application = () => ({{ running: () => true, windows: {{ byId: () => ({{ tabs: () => [tab] }}) }} }});
  try {{
    return {{ res: JSON.parse(run(["archive_thread", "1", "2", tag, slug, "skip", "mochan-skills"])), clickedBtn }};
  }} finally {{
    globalThis.document = origDoc;
    globalThis.location = origLoc;
  }}
}};
// (a) Relative /app/nb-slug-1 and /u/1/app/nb-slug-1 match & click target row
let r = evalArchive([{{ id: "rel1", href: "/app/nb-slug-1", text: "t" }}], "nb-slug-1", "[Review:mochan-skills:T1]");
if (!r.res.ok || r.clickedBtn !== "rel1") throw new Error("rel1: " + JSON.stringify(r));
r = evalArchive([{{ id: "rel2", href: "/u/1/app/nb-slug-1", text: "t" }}], "nb-slug-1", "[Review:mochan-skills:T1]");
if (!r.res.ok || r.clickedBtn !== "rel2") throw new Error("rel2: " + JSON.stringify(r));
// (b) Title containing URL string for different href must NOT match decoy row
r = evalArchive([
  {{ id: "decoy", href: "/app/other-99", text: "Notes on https://gemini.google.com/app/nb-slug-1" }},
  {{ id: "real", href: "/app/nb-slug-1", text: "Real thread" }}
], "nb-slug-1", "");
if (!r.res.ok || r.clickedBtn !== "real") throw new Error("decoy: " + JSON.stringify(r));
// (c) Target slug absent while another /app/nb-slug-2 + unlinked same-tag item exist -> already_absent, zero click
r = evalArchive([
  {{ id: "other", href: "/app/nb-slug-2", text: "[Review:mochan-skills:T1]" }},
  {{ id: "unlinked", href: "", text: "[Review:mochan-skills:T1]" }}
], "nb-slug-1", "[Review:mochan-skills:T1]");
if (!r.res.ok || r.res.action !== "already_absent_from_sidebar" || r.clickedBtn !== null) throw new Error("no_fallback: " + JSON.stringify(r));
// (d) No app URLs at all + 2 duplicate tag rows -> ambiguous_sidebar_thread_tag, zero click
r = evalArchive([
  {{ id: "d1", href: "", text: "[Review:mochan-skills:T1]" }},
  {{ id: "d2", href: "", text: "[Review:mochan-skills:T1]" }}
], "nb-slug-1", "[Review:mochan-skills:T1]");
if (r.res.ok || !String(r.res.error).includes("ambiguous_sidebar_thread_tag") || r.clickedBtn !== null) throw new Error("ambig: " + JSON.stringify(r));
// (e) No app URLs + unique tag -> matches & archives
r = evalArchive([{{ id: "u1", href: "", text: "[Review:mochan-skills:T1]" }}], "nb-slug-1", "[Review:mochan-skills:T1]");
if (!r.res.ok || r.clickedBtn !== "u1") throw new Error("unique: " + JSON.stringify(r));
return "OK";
}})()"#
        ),
    );

    // 2) Orca archive_web_session strict [url=...] matching & ambiguity guard
    let (o_scen, o_log) = (tmp.join("os"), tmp.join("ol"));
    let mock_orca = tmp.join("orca-strict.sh");
    write_exec(
        &mock_orca,
        &r###"#!/bin/sh
echo "$@" >> "__LOG__"
scen=$(cat "__SCEN__")
case "$1" in
  tab) printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-st","url":"https://gemini.google.com/app","title":"Gemini"}]}}' ;;
  snapshot)
    case "$*" in
      *--urls*)
        case "$scen" in
          decoy_title) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- link \"Notes on https://gemini.google.com/app/nb-slug-1\" [url=https://gemini.google.com/app/other-99, ref=e1]\n- button \"更多选项\" [ref=e2]\n- link \"Real\" [url=https://gemini.google.com/app/nb-slug-1, ref=e3]\n- button \"更多选项\" [ref=e4]"}}' ;;
          other_url_same_tag) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- link \"[Review:mochan-skills:T1]\" [url=https://gemini.google.com/app/nb-slug-2, ref=e1]\n- button \"更多选项\" [ref=e2]"}}' ;;
          dup_tag_no_url) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- link \"[Review:mochan-skills:T1]\" [ref=e1]\n- button \"更多选项\" [ref=e2]\n- link \"[Review:mochan-skills:T1]\" [ref=e3]\n- button \"更多选项\" [ref=e4]"}}' ;;
          unique_tag_no_url) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- link \"[Review:mochan-skills:T1]\" [ref=e1]\n- button \"更多选项\" [ref=e2]"}}' ;;
        esac ;;
      *) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- menuitem \"归档\" [ref=e9]"}}' ;;
    esac ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"###
        .replace("__LOG__", &o_log.display().to_string())
        .replace("__SCEN__", &o_scen.display().to_string()),
    );
    let mut cfg_o = orca_cfg(&tmp, &so, mock_orca);
    cfg_o.archive_fallback = ArchiveFallback::Skip;
    let run_s = |task: &str, scen: &str| {
        write_state(
            &so,
            task,
            "p-st",
            "nb-slug-1",
            "[Review:mochan-skills:T1]",
            false,
        );
        fs::write(&o_log, "").unwrap();
        fs::write(&o_scen, scen).unwrap();
        archive_web_session(&cfg_o, "mochan-skills", task)
    };
    assert_eq!(run_s("S1", "decoy_title").unwrap().action, "archived");
    let l1 = fs::read_to_string(&o_log).unwrap();
    assert!(l1.contains("--element @e4") && !l1.contains("--element @e2 "));
    assert_eq!(
        run_s("S2", "other_url_same_tag").unwrap().action,
        "already_absent_from_sidebar"
    );
    assert!(!fs::read_to_string(&o_log).unwrap().contains("click "));
    assert!(
        run_s("S3", "dup_tag_no_url")
            .unwrap_err()
            .contains("ambiguous_sidebar_thread_tag")
    );
    assert!(!is_archived(&so, "S3") && !fs::read_to_string(&o_log).unwrap().contains("click "));
    assert_eq!(run_s("S4", "unique_tag_no_url").unwrap().action, "archived");
}

#[cfg(unix)]
#[test]
fn orca_notebook_dialog_scoping_auth_propagation_off_origin_and_sweep_resilience() {
    let tmp = TempDir::new("orca_resilience");
    let repo = tmp.join("repo");
    init_repo(&repo);
    let so = tmp.join("so");
    fs::create_dir_all(&so).unwrap();

    let (scen_f, step_f, cnt_f, log_f) = (
        tmp.join("sc"),
        tmp.join("st"),
        tmp.join("cn"),
        tmp.join("lg"),
    );
    let mock_orca = tmp.join("orca-res.sh");
    write_exec(
        &mock_orca,
        &r###"#!/bin/sh
echo "$@" >> "__LOG__"
scen=$(cat "__SCEN__"); step=$(cat "__STEP__" 2>/dev/null || echo "sidebar")
case "$1" in
  tab) printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-r","url":"https://gemini.google.com/app","title":"Gemini"}]}}' ;;
  snapshot)
    case "$step" in
      sidebar) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"mochan-skills\" [ref=e2]\n- link \"[Review:mochan-skills:R1]\" [url=https://gemini.google.com/app/nb-1, ref=e10]\n- button \"更多选项\" [ref=e11]\n- link \"[Review:mochan-skills:R2]\" [url=https://gemini.google.com/app/nb-2, ref=e12]\n- button \"更多选项\" [ref=e13]"}}' ;;
      menu) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- menuitem \"添加至笔记本\" [ref=e20]\n- menuitem \"删除\" [ref=e99]"}}' ;;
      dialog) case "$scen" in
        sidebar_collision) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"mochan-skills\" [ref=e2]\n- option \"other-proj\" [ref=e30]"}}' ;;
        proj_over_fallback) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"mochan-skills\" [ref=e2]\n- button \"mochan-skills\" [ref=e31]\n- option \"other-reviews\" [ref=e32]"}}' ;;
        *) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- option \"mochan-skills\" [ref=e31]"}}' ;;
      esac ;;
      after_pick) case "$scen" in
        auth_empty_url) printf '%s\n' '{"ok":true,"result":{"url":"","snapshot":"Sign in to continue"}}' ;;
        auth_snap_err) printf '%s\n' '{"ok":true,"result":{"effects":{"url":"https://accounts.google.com/ServiceLogin"}}}' ;;
        missing_url) printf '%s\n' '{"ok":true,"result":{"url":"","snapshot":"- textbox \"Ask Gemini\" [ref=e5]"}}' ;;
        off_origin) printf '%s\n' '{"ok":true,"result":{"url":"https://example.com/landing","snapshot":"- textbox \"Search\" [ref=e5]"}}' ;;
        *) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- textbox \"Ask Gemini\" [ref=e5]"}}' ;;
      esac ;;
    esac ;;
  click)
    case "$*" in
      *"--element @e11"*|*"--element @e13"*) echo "menu" > "__STEP__" ;;
      *"--element @e20"*) echo "dialog" > "__STEP__" ;;
      *"--element @e31"*) echo "after_pick" > "__STEP__" ;;
    esac
    printf '%s\n' '{"ok":true,"result":{}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"###
        .replace("__LOG__", &log_f.display().to_string())
        .replace("__SCEN__", &scen_f.display().to_string())
        .replace("__STEP__", &step_f.display().to_string()),
    );
    let cfg_o = orca_cfg(&tmp, &so, mock_orca);
    let reset = |scen: &str| {
        write_state(&so, "R1", "p-r", "nb-1", "[Review:mochan-skills:R1]", false);
        fs::write(&log_f, "").unwrap();
        fs::write(&scen_f, scen).unwrap();
        fs::write(&step_f, "sidebar").unwrap();
    };

    // #13a: sidebar button "mochan-skills" (@e2), dialog lacks it -> target_notebook_not_found, never click @e2/@e99
    reset("sidebar_collision");
    assert!(
        archive_web_session(&cfg_o, "mochan-skills", "R1")
            .unwrap_err()
            .contains("target_notebook_not_found")
    );
    let lg = fs::read_to_string(&log_f).unwrap();
    assert!(
        lg.contains("Escape")
            && !lg.contains("--element @e2 ")
            && !lg.contains("--element @e2\n")
            && !lg.contains("@e99")
    );

    // #13b: dialog adds button "mochan-skills" (@e31) + option "other-reviews" (@e32) -> prefers @e31 over @e32 and @e2
    reset("proj_over_fallback");
    assert_eq!(
        archive_web_session(&cfg_o, "mochan-skills", "R1")
            .unwrap()
            .action,
        "moved_to_notebook"
    );
    let lg = fs::read_to_string(&log_f).unwrap();
    assert!(
        lg.contains("--element @e31")
            && !lg.contains("--element @e32")
            && !lg.contains("--element @e2 ")
            && !lg.contains("--element @e2\n")
    );

    // #15a-d: auth with empty URL, auth snapshot Err, missing URL plain text, off-origin stop without Escape
    for (sc_name, want_err, no_esc) in [
        ("auth_empty_url", "WEB_AUTH_OR_CAPTCHA", false),
        ("auth_snap_err", "WEB_AUTH_OR_CAPTCHA", false),
        ("missing_url", "notebook_move_dialog_did_not_close", false),
        ("off_origin", "tab_left_gemini_during_notebook_move", true),
    ] {
        reset(sc_name);
        let err = archive_web_session(&cfg_o, "mochan-skills", "R1").unwrap_err();
        assert!(
            err.contains(want_err) && !is_archived(&so, "R1"),
            "{sc_name}: {err}"
        );
        if no_esc {
            assert!(!fs::read_to_string(&log_f).unwrap().contains("Escape"));
        }
    }

    // #8a & #8b: sweep continues past per-session error, breaks immediately on WEB_AUTH_OR_CAPTCHA
    let (sw1, sw2) = (tmp.join("sw1"), tmp.join("sw2"));
    fs::create_dir_all(&sw1).unwrap();
    fs::create_dir_all(&sw2).unwrap();
    for dir in [&sw1, &sw2] {
        write_state(dir, "R1", "p-r", "nb-1", "[Review:mochan-skills:R1]", false);
        write_state(dir, "R2", "p-r", "nb-2", "[Review:mochan-skills:R2]", false);
    }
    let mock_sw = tmp.join("orca-sw.sh");
    write_exec(
        &mock_sw,
        &r###"#!/bin/sh
scen=$(cat "__SCEN__"); step=$(cat "__STEP__" 2>/dev/null || echo "sidebar")
case "$1" in
  tab)
    echo "sidebar" > "__STEP__"
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-r","url":"https://gemini.google.com/app","title":"Gemini"}]}}' ;;
  snapshot)
    case "$step" in
      sidebar)
        if [ "$scen" = "sweep_auth" ]; then
          n=$(cat "__CNT__" 2>/dev/null || echo 0); echo $((n + 1)) > "__CNT__"
          printf '%s\n' '{"ok":true,"result":{"url":"https://accounts.google.com/ServiceLogin","snapshot":"Sign in to continue"}}'
        else
          printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- link \"[Review:mochan-skills:R1]\" [url=https://gemini.google.com/app/nb-1, ref=e10]\n- button \"更多选项\" [ref=e11]\n- link \"[Review:mochan-skills:R2]\" [url=https://gemini.google.com/app/nb-2, ref=e12]\n- button \"更多选项\" [ref=e13]"}}'
        fi ;;
      menu) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- menuitem \"添加至笔记本\" [ref=e20]"}}' ;;
      dialog)
        n=$(cat "__CNT__" 2>/dev/null || echo 0); n=$((n + 1)); echo "$n" > "__CNT__"
        [ "$n" -eq 1 ] && printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- option \"unrelated\" [ref=e30]"}}' || printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- option \"mochan-skills\" [ref=e31]"}}' ;;
      *) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- textbox \"Ask Gemini\" [ref=e5]"}}' ;;
    esac ;;
  click)
    case "$*" in *"--element @e11"*|*"--element @e13"*) echo "menu" > "__STEP__" ;; *"--element @e20"*) echo "dialog" > "__STEP__" ;; *"--element @e31"*) echo "done" > "__STEP__" ;; esac
    printf '%s\n' '{"ok":true,"result":{}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"###
        .replace("__SCEN__", &scen_f.display().to_string())
        .replace("__STEP__", &step_f.display().to_string())
        .replace("__CNT__", &cnt_f.display().to_string()),
    );
    fs::write(&cnt_f, "0").unwrap();
    fs::write(&scen_f, "sweep_per_item").unwrap();
    sweep_stale_sessions(&orca_cfg(&tmp, &sw1, mock_sw.clone()), "other", "active");
    assert_eq!(
        (is_archived(&sw1, "R1") as u8) + (is_archived(&sw1, "R2") as u8),
        1
    );

    fs::write(&cnt_f, "0").unwrap();
    fs::write(&scen_f, "sweep_auth").unwrap();
    sweep_stale_sessions(&orca_cfg(&tmp, &sw2, mock_sw), "other", "active");
    assert_eq!(fs::read_to_string(&cnt_f).unwrap().trim(), "1");

    // #9 & #11: "auto" maps to "Chat", stateless snapshot stays None, stuck mode aborts with WEB_MODE_UNAVAILABLE
    assert!(
        !select_gemini_mode(
            &cfg_o,
            "p-r",
            "- button \"对话\" [pressed, ref=e2]\n- button \"任务\" [ref=e3]"
        )
        .unwrap()
    );
    assert_eq!(
        detect_explicit_active_mode("- button \"Task\" [ref=e2]"),
        None
    );
    let m_log = tmp.join("mode-stuck.log");
    let mock_stuck = tmp.join("orca-stuck-mode.sh");
    write_exec(
        &mock_stuck,
        &r###"#!/bin/sh
echo "$@" >> "__LOG__"
case "$1" in
  tab) printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-m","url":"https://gemini.google.com/app","title":"Gemini"}]}}' ;;
  snapshot) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“Gemini Carbon”\" [ref=e1]\n- button \"对话\" [ref=e2]\n- button \"任务\" [pressed, ref=e3]\n- button \"Upload files\" [ref=e4]\n- textbox \"Ask Gemini\" [ref=e5]\n- button \"Send\" [ref=e6]"}}' ;;
  eval) printf '%s\n' '{"ok":true,"result":{"value":{"baselineCount":0,"lastText":""}}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"###
        .replace("__LOG__", &m_log.display().to_string()),
    );
    let sm = tmp.join("sm");
    fs::create_dir_all(&sm).unwrap();
    let cfg_m = orca_cfg(&tmp, &sm, mock_stuck);
    let em =
        run_web_review_detailed(&cfg_m, &make_req(&repo, "M11", ReviewTier::Thorough)).unwrap_err();
    assert_eq!(em.error_code.as_deref(), Some("WEB_MODE_UNAVAILABLE"));
    let mlog = fs::read_to_string(&m_log).unwrap();
    assert!(!mlog.contains("upload ") && !mlog.contains("fill "));
    assert!(!state_file_path(&sm, "mochan-skills", "M11").exists());
}
