use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use ar_route::chrome_jxa_script::JXA_DISPATCH_SCRIPT;
use ar_route::config::{
    ArchiveFallback, BrowserDriver, ChromeRuntimePaths, ResolvedGeminiProfile, TierThinkingConfig,
    WebConfig, load_web_config, normalize_gemini_mode,
};
use ar_route::diff::{DiffSource, parse_unified_diff};
use ar_route::orca_exec::WebSessionState;
use ar_route::orca_poll::{ResponseBaseline, build_poll_turn_js};
use ar_route::poll_tracker::{PollStepOutcome, TurnPollTracker};
use ar_route::router::{ReviewTier, evaluate_r2_gate, route_diff};
use ar_route::safari_jxa_script::SAFARI_JXA_DISPATCH_SCRIPT;
use ar_route::scanner::scan_static_flags;
#[cfg(unix)]
use ar_route::web_gemini::{
    WebReviewMode, WebReviewRequest, archive_web_session, run_web_review_detailed,
};
#[cfg(unix)]
use ar_route::web_state::{read_session_state, state_file_path};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "ar-route-chx121-{}-{id}-{label}",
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

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_ar-route")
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
        assert!(st.unwrap().status.success(), "git {a:?} failed");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "init"]);
    git(&["checkout", "-q", "-b", "feat/chx121"]);
    let mut body = String::from("pub fn base() -> i32 { 1 }\n");
    for i in 0..55 {
        body.push_str(&format!("pub fn f_{i}() -> i32 {{ {i} }}\n"));
    }
    fs::write(repo.join("src/lib.rs"), body).unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "change"]);
}

#[cfg(unix)]
fn run_node_harness(label: &str, expr: &str) -> String {
    match Command::new("node").args(["-e", expr]).output() {
        Ok(out) => {
            assert!(
                out.status.success(),
                "{label} failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if cfg!(target_os = "macos") || std::env::var_os("GITHUB_ACTIONS").is_some() {
                panic!("node is required for {label}: {err}");
            }
            String::new()
        }
        Err(err) => panic!("failed running node for {label}: {err}"),
    }
}

fn make_base_cfg(tmp: &TempDir, state: PathBuf, orca_bin: PathBuf) -> WebConfig {
    WebConfig {
        drive_root: tmp.join("drive"),
        state_dir: state,
        skill_src_dir: None,
        orca_bin,
        driver: BrowserDriver::OrcaBrowser,
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths {
            osascript_bin: tmp.join("noop-osa"),
            open_bin: tmp.join("noop-open"),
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
    }
}

#[test]
fn mode_and_thinking_cli_exit_code_matrix() {
    let tmp = TempDir::new("mode_cli");
    let (drive, state) = (tmp.join("drive"), tmp.join("state"));
    fs::create_dir_all(&drive).unwrap();
    fs::create_dir_all(&state).unwrap();

    for (raw, exp) in [
        ("", Some("auto")),
        ("auto", Some("auto")),
        ("AUTO", Some("auto")),
        ("chat", Some("Chat")),
        ("Chat", Some("Chat")),
        ("对话", Some("Chat")),
        ("task", Some("Tasks")),
        ("tasks", Some("Tasks")),
        ("Tasks", Some("Tasks")),
        ("任务", Some("Tasks")),
        ("deep-research", None),
    ] {
        assert_eq!(normalize_gemini_mode(raw), exp, "raw={raw:?}");
    }

    let write_cfg = |name: &str, body: Value| {
        let p = tmp.join(name);
        fs::write(&p, body.to_string()).unwrap();
        p
    };
    let (d, s) = (drive.display().to_string(), state.display().to_string());

    for (name, body) in [
        ("def.json", json!({"drive_root": d, "state_dir": s})),
        (
            "chat_def.json",
            json!({"drive_root": d, "state_dir": s, "gemini_mode": "Chat"}),
        ),
    ] {
        let cfg = load_web_config(Some(&write_cfg(name, body))).expect(name);
        assert_eq!(cfg.gemini_thinking.as_deref(), Some("auto"), "{name}");
        for (tier, round, thinking) in [
            (ReviewTier::Standard, "R1", Some("medium")),
            (ReviewTier::Quick, "R1", Some("medium")),
            (ReviewTier::Exempt, "R1", Some("medium")),
            (ReviewTier::Empty, "R1", Some("medium")),
            (ReviewTier::Thorough, "R1", Some("high")),
            (ReviewTier::Standard, "R2", Some("low")),
            (ReviewTier::Thorough, "R2", Some("low")),
            (ReviewTier::Quick, "R2", Some("low")),
        ] {
            let got = cfg.resolve_profile_for_turn(tier, round).unwrap();
            assert_eq!(
                got,
                ResolvedGeminiProfile {
                    mode: "Chat",
                    thinking
                }
            );
        }
    }

    let tasks_cfg = load_web_config(Some(&write_cfg(
        "tasks.json",
        json!({"drive_root": d, "state_dir": s, "gemini_mode": "Tasks"}),
    )))
    .expect("Carbon + Tasks mode is valid");
    assert_eq!(tasks_cfg.gemini_mode, "Tasks");
    assert_eq!(
        tasks_cfg
            .resolve_profile_for_turn(ReviewTier::Thorough, "R1")
            .unwrap(),
        ResolvedGeminiProfile {
            mode: "Tasks",
            thinking: None
        }
    );

    let bad_mode_err = load_web_config(Some(&write_cfg(
        "deep_research.json",
        json!({"drive_root": d, "state_dir": s, "gemini_mode": "DeepResearch"}),
    )))
    .unwrap_err();
    assert!(
        bad_mode_err.starts_with("WEB_MODE_UNAVAILABLE:") && bad_mode_err.contains("gemini_mode")
    );

    let invalid_cases = [
        ("r1_low", json!({"drive_root": d, "gemini_thinking": "low"})),
        (
            "neon_low",
            json!({"drive_root": d, "gemini_model": "Neon", "gemini_thinking": "low"}),
        ),
        (
            "tier_low",
            json!({"drive_root": d, "gemini_thinking_by_tier": {"standard": "low"}}),
        ),
        (
            "c_none",
            json!({"drive_root": d, "gemini_thinking": "none"}),
        ),
        ("c_null", json!({"drive_root": d, "gemini_thinking": null})),
        (
            "c_r2_none",
            json!({"drive_root": d, "gemini_thinking_by_tier": {"r2": "none"}}),
        ),
    ];
    for (name, body) in invalid_cases {
        let err = load_web_config(Some(&write_cfg(&format!("{name}.json"), body))).unwrap_err();
        assert!(err.starts_with("WEB_THINKING_INVALID:"), "{name}: {err}");
    }

    let mut neon = make_base_cfg(&tmp, state.clone(), tmp.join("noop"));
    neon.gemini_model = "Neon".to_string();
    let p_r1 = neon
        .resolve_profile_for_turn(ReviewTier::Thorough, "R1")
        .unwrap();
    assert_eq!(
        p_r1,
        ResolvedGeminiProfile {
            mode: "Chat",
            thinking: None
        }
    );
    neon.gemini_thinking_by_tier = Some(TierThinkingConfig {
        standard: None,
        thorough: None,
        r2: Some("low".to_string()),
    });
    let p_r2 = neon
        .resolve_profile_for_turn(ReviewTier::Standard, "R2")
        .unwrap();
    assert_eq!(
        p_r2,
        ResolvedGeminiProfile {
            mode: "Chat",
            thinking: Some("low")
        }
    );

    #[cfg(unix)]
    {
        let repo = tmp.join("repo");
        init_repo(&repo);
        let browser_called = tmp.join("browser.called");
        let mock_orca = tmp.join("mock-orca.sh");
        write_exec(
            &mock_orca,
            &format!(
                "#!/bin/sh\necho invoked >> '{}'\nexit 99\n",
                browser_called.display()
            ),
        );
        let skill_dir = tmp.join("skill");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "# Skill\n").unwrap();

        let bad_tasks = write_cfg(
            "cli_bad_mode.json",
            json!({"drive_root": d, "state_dir": s, "orca_bin": mock_orca, "gemini_mode": "DeepResearch"}),
        );
        let bad_low = write_cfg(
            "cli_low.json",
            json!({"drive_root": d, "state_dir": s, "orca_bin": mock_orca, "gemini_thinking": "low"}),
        );
        let no_drive = write_cfg("cli_nodrive.json", json!({"state_dir": s}));
        let (rp, sk) = (repo.to_str().unwrap(), skill_dir.to_str().unwrap());
        let run_cli = |cmd: &str| {
            Command::new(bin_path())
                .args(cmd.split_whitespace())
                .output()
                .unwrap()
        };

        for (cfg_p, want_code) in [
            (&bad_tasks, "WEB_MODE_UNAVAILABLE"),
            (&bad_low, "WEB_THINKING_INVALID"),
        ] {
            let cp = cfg_p.to_str().unwrap();
            let rev = run_cli(&format!(
                "web-review -C {rp} --range main...HEAD --project mochan-skills --task CHX-121 --round R1 --config {cp} --json"
            ));
            assert_eq!(rev.status.code(), Some(4), "{want_code} web-review");
            let j: Value = serde_json::from_slice(&rev.stdout).expect("web-review json");
            assert_eq!(
                (
                    &j["ok"],
                    &j["mode"],
                    &j["error_code"],
                    &j["session_state"],
                    &j["requires_main_session_confirmation"]
                ),
                (
                    &json!(false),
                    &json!("web_failed_pending_confirmation"),
                    &json!(want_code),
                    &json!("not_started"),
                    &json!(true)
                )
            );

            let wait = run_cli(&format!(
                "web-wait --project mochan-skills --task CHX-121 --config {cp} --json"
            ));
            assert_eq!(wait.status.code(), Some(4), "{want_code} web-wait");
            let jw: Value = serde_json::from_slice(&wait.stdout).expect("web-wait json");
            assert_eq!(
                (&jw["error_code"], &jw["session_state"]),
                (&json!(want_code), &json!("not_started"))
            );

            for sub in [
                format!("sync-skill --skill-dir {sk} --config {cp}"),
                format!(
                    "bundle -C {rp} --range main...HEAD --project mochan-skills --task CHX-121 --config {cp}"
                ),
                format!("web-archive --project mochan-skills --task CHX-121 --config {cp}"),
            ] {
                assert_eq!(run_cli(&sub).status.code(), Some(1), "sub={sub}");
            }
        }
        assert!(
            !browser_called.exists(),
            "0 browser calls on invalid profile"
        );

        let nd = no_drive.to_str().unwrap();
        for sub in [
            format!(
                "web-review -C {rp} --project mochan-skills --task CHX-121 --config {nd} --json"
            ),
            format!("web-wait --project mochan-skills --task CHX-121 --config {nd} --json"),
        ] {
            assert_eq!(run_cli(&sub).status.code(), Some(1), "no_drive={sub}");
        }
    }
}

#[test]
fn option_b_thresholds_and_dual_side_rust_inline_test_tracking() {
    let make_added = |path: &str, count: usize| {
        let mut s = format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,1 +1,{} @@\n fn base() {{}}\n",
            count + 1
        );
        for i in 0..count {
            s.push_str(&format!("+fn line_{i}() -> usize {{ {i} }}\n"));
        }
        s
    };

    // 1. Exact prod line boundary: 799 -> Standard, 800 -> Thorough
    let s799 = parse_unified_diff(&make_added("src/core.rs", 799), false);
    assert_eq!(s799.effective_prod_added(), 799);
    assert_eq!(
        route_diff(&s799, &scan_static_flags(&s799), None).tier,
        ReviewTier::Standard
    );
    let s800 = parse_unified_diff(&make_added("src/core.rs", 800), false);
    assert_eq!(s800.effective_prod_added(), 800);
    assert_eq!(
        route_diff(&s800, &scan_static_flags(&s800), None).tier,
        ReviewTier::Thorough
    );

    // 2. Exact touched prod file boundary: 9 -> Standard, 10 -> Thorough
    let multi = |n: usize| {
        let d: String = (0..n)
            .map(|i| make_added(&format!("src/m_{i}.rs"), 5))
            .collect();
        parse_unified_diff(&d, false)
    };
    let s9 = multi(9);
    assert_eq!(s9.touched_prod_code_files(), 9);
    assert_eq!(
        route_diff(&s9, &scan_static_flags(&s9), None).tier,
        ReviewTier::Standard
    );
    let s10 = multi(10);
    assert_eq!(s10.touched_prod_code_files(), 10);
    assert_eq!(
        route_diff(&s10, &scan_static_flags(&s10), None).tier,
        ReviewTier::Thorough
    );

    // 3. 10 `.rs` prod files modifying ONLY inline `#[cfg(test)] mod tests` -> touched==0 & Standard
    let inline_diff: String = (0..10)
        .map(|i| {
            let p = format!("src/mod_{i}.rs");
            format!("diff --git a/{p} b/{p}\n--- a/{p}\n+++ b/{p}\n@@ -10,3 +10,9 @@\n fn prod() {{}}\n+#[cfg(test)]\n+mod tests {{\n+    #[test]\n+    fn t_{i}() {{\n+        assert_eq!(1, 1);\n+    }}\n+}}\n")
        })
        .collect();
    let s_in = parse_unified_diff(&inline_diff, false);
    assert_eq!(
        (s_in.touched_prod_code_files(), s_in.effective_prod_added()),
        (0, 0)
    );
    assert_eq!(
        route_diff(&s_in, &scan_static_flags(&s_in), None).tier,
        ReviewTier::Standard
    );

    // 4. Delete 850-line inline test block + replace + delete 15 real prod lines -> effective_prod_removed==15 & Standard
    let mut del_diff = String::from(
        "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,871 +1,11 @@\n fn keep_top() {}\n-#[cfg(test)]\n-mod tests {\n",
    );
    for i in 0..847 {
        del_diff.push_str(&format!(
            "-    fn old_test_{i}() {{ assert_eq!({i}, {i}); }}\n"
        ));
    }
    del_diff.push_str("-}\n+#[cfg(test)]\n+mod tests {\n+    #[test]\n+    fn replaced() {}\n+}\n fn mid_prod() {}\n");
    for i in 0..15 {
        del_diff.push_str(&format!("-pub fn deleted_prod_{i}() -> i32 {{ {i} }}\n"));
    }
    let s_del = parse_unified_diff(&del_diff, false);
    assert_eq!(
        (s_del.effective_prod_removed(), s_del.effective_prod_added()),
        (15, 0)
    );
    assert_eq!(
        route_diff(&s_del, &scan_static_flags(&s_del), None).tier,
        ReviewTier::Standard
    );

    // 5. Security denoising: Command::new + fs::canonicalize -> Standard + security-boundary lens
    let cmd_diff = "diff --git a/src/runner.rs b/src/runner.rs\n--- a/src/runner.rs\n+++ b/src/runner.rs\n@@ -1,2 +1,7 @@\n pub fn init() {}\n+pub fn inspect(p: &std::path::Path) -> std::io::Result<std::path::PathBuf> {\n+    let _ = std::process::Command::new(\"git\").arg(\"status\").status();\n+    std::fs::canonicalize(p)\n+}\n";
    let s_cmd = parse_unified_diff(cmd_diff, false);
    let r_cmd = route_diff(&s_cmd, &scan_static_flags(&s_cmd), None);
    assert_eq!(r_cmd.tier, ReviewTier::Standard);
    assert!(
        r_cmd
            .selected_lenses
            .iter()
            .any(|l| l.name == "security-boundary")
    );

    // 6. Untracked test path `tests/auth_guard_test.rs` must NOT trigger security-boundary/Thorough/R2 security reason
    let mut s_ut = parse_unified_diff(
        "diff --git a/tests/auth_guard_test.rs b/tests/auth_guard_test.rs\n--- a/tests/auth_guard_test.rs\n+++ b/tests/auth_guard_test.rs\n@@ -1,1 +1,2 @@\n fn t0() {}\n+fn t1() {}\n",
        false,
    );
    s_ut.untracked_files
        .push("tests/auth_guard_test.rs".to_string());
    let scan_ut = scan_static_flags(&s_ut);
    let r_ut = route_diff(&s_ut, &scan_ut, None);
    assert_ne!(r_ut.tier, ReviewTier::Thorough);
    assert!(
        !r_ut
            .selected_lenses
            .iter()
            .any(|l| l.name == "security-boundary")
    );
    let r2_ut = evaluate_r2_gate(&s_ut, &scan_ut, 1, false);
    assert!(
        !r2_ut
            .reasons
            .iter()
            .any(|r| r.contains("security-boundary"))
    );

    // 7. Touching `src/guard.rs` or `execSync(` / `eval(` in prod -> Thorough
    for (fname, snippet) in [
        ("src/guard.rs", "+pub fn check() -> bool { true }\n"),
        ("src/run.js", "+const out = execSync(cmd);\n"),
        ("src/eval.js", "+const v = eval(expr);\n"),
    ] {
        let d = format!(
            "diff --git a/{fname} b/{fname}\n--- a/{fname}\n+++ b/{fname}\n@@ -1,1 +1,2 @@\n const a = 1;\n{snippet}"
        );
        let sm = parse_unified_diff(&d, false);
        assert_eq!(
            route_diff(&sm, &scan_static_flags(&sm), None).tier,
            ReviewTier::Thorough
        );
    }
}

#[cfg(unix)]
#[test]
fn chat_safety_refusal_non_downgradable_and_poll_edge_cases() {
    let tmp = TempDir::new("safety_refusal");
    let poll_js = build_poll_turn_js(&ResponseBaseline::default(), 0);
    let js_probe = format!(
        r#"(() => {{
const evalSnap = ({{ text, hasStop, orphanBusy }}) => {{
  const mkBtn = (a) => ({{ disabled: false, getAttribute: (k) => k === 'aria-label' ? a : null, innerText: a, getClientRects: () => [{{ width: 10, height: 10 }}] }});
  const m = {{ innerText: text, querySelectorAll: () => [], querySelector: (s) => (orphanBusy && s.includes('processing-state-visible')) ? {{}} : null }};
  globalThis.location = {{ href: "https://gemini.google.com/app/slug-refusal", hostname: "gemini.google.com" }};
  globalThis.document = {{ body: {{ innerText: text }}, querySelector: (s) => s.includes('model-response') ? m : null, querySelectorAll: (s) => s === 'model-response' ? [m] : (s === 'button' && hasStop ? [mkBtn('停止回答')] : []) }};
  return eval({poll_expr});
}};
for (const t of ["我只是一个语言模型，理解不了这个问题，因此没法帮上忙。", "我是一个文本 AI，这超出了我的能力范围。"]) {{
  const r1 = evalSnap({{ text: t, hasStop: false, orphanBusy: true }}); if (r1.domBusy !== false || r1.isGenerating !== false || r1.uiError !== "chat_safety_refusal") throw new Error("canned: " + JSON.stringify(r1));
  const r2 = evalSnap({{ text: t, hasStop: true, orphanBusy: true }}); if (r2.isGenerating !== true || r2.uiError !== "") throw new Error("stop_btn: " + JSON.stringify(r2));
  const r3 = evalSnap({{ text: t + "\n<<<REVIEW_JSON_START>>>\n{{\"decision\":\"PASS\"}}\n<<<REVIEW_JSON_END>>>", hasStop: false, orphanBusy: false }}); if (r3.ready !== true || r3.uiError !== "") throw new Error("markers: " + JSON.stringify(r3));
}}
process.stdout.write("OK");
}})()"#,
        poll_expr = serde_json::to_string(&poll_js).unwrap()
    );
    let node_out = run_node_harness("poll_turn_safety_refusal", &js_probe);
    if !node_out.is_empty() {
        assert_eq!(node_out, "OK");
    }

    let cfg = make_base_cfg(&tmp, tmp.join("st"), tmp.join("noop"));
    let mut tr = TurnPollTracker::new(&cfg);
    let frame = |len: usize, ui_err: &str, stop: bool, ready: bool, text: &str| json!({"ready":ready,"isGenerating":stop,"hasStopOrAnswerBtn":stop,"domBusy":false,"hasMarkers":ready,"isNewTurn":true,"uiError":ui_err,"textLen":len,"thinkingLen":0,"progressLen":len,"authBlocked":false,"url":"https://gemini.google.com/app/slug-refusal","text":text});

    // Frame 1 seeds prev_progress (len=12), Frame 2 grows (len=46, progress_grew=true) -> Continue;
    // then settled refusal #1 -> idle resets -> different uiError -> refusal #1 -> all Continue
    for (len, err) in [
        (12, ""),
        (46, "chat_safety_refusal"),
        (46, "chat_safety_refusal"),
        (46, ""),
        (46, "something went wrong"),
        (46, "chat_safety_refusal"),
    ] {
        assert!(matches!(
            tr.step(&cfg, "p1", &frame(len, err, false, false, "")),
            PollStepOutcome::Continue { .. }
        ));
    }
    match tr.step(
        &cfg,
        "p1",
        &frame(46, "chat_safety_refusal", false, false, ""),
    ) {
        PollStepOutcome::Failed(err) => {
            assert_eq!(err.code, "WEB_CHAT_SAFETY_REFUSAL");
            assert_eq!(err.session_state, WebSessionState::FailedVerified);
            assert!(!err.message.contains("我只是一个语言模型"));
        }
        _ => panic!("expected WEB_CHAT_SAFETY_REFUSAL"),
    }

    let mut t_ready = TurnPollTracker::new(&cfg);
    let rtxt = "OK\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"PASS\"}\n<<<REVIEW_JSON_END>>>";
    assert!(matches!(
        t_ready.step(&cfg, "p1", &frame(rtxt.len(), "", false, true, rtxt)),
        PollStepOutcome::Ready { .. }
    ));

    // End-to-end non-downgradable iron law vs normal WEB_SESSION_STOPPED_WITHOUT_OUTPUT fallback
    let repo = tmp.join("repo");
    init_repo(&repo);
    let scen_f = tmp.join("scen");
    let mock_orca = tmp.join("orca-refusal.sh");
    write_exec(
        &mock_orca,
        &r###"#!/bin/sh
scen=$(cat "__SCEN__")
case "$1" in
  tab) printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-ref","url":"https://gemini.google.com/app","title":"Gemini"}]}}' ;;
  snapshot) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“Carbon 中”\" [ref=e1]\n- button \"对话\" [pressed, ref=e2]\n- button \"Upload files\" [ref=e4]\n- textbox \"Ask Gemini\" [ref=e5]\n- button \"Send\" [ref=e6]"}}' ;;
  fill) cat >/dev/null; printf '%s\n' '{"ok":true,"result":{}}' ;;
  eval) case "$*" in
    *baselineCount*) printf '%s\n' '{"ok":true,"result":{"value":{"baselineCount":0,"lastText":""}}}' ;;
    *) [ "$scen" = "refusal" ] && printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":false,"isNewTurn":true,"uiError":"chat_safety_refusal","textLen":42,"thinkingLen":0,"progressLen":42,"authBlocked":false,"url":"https://gemini.google.com/app/slug-ref-1","text":""}}}' || printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"isGenerating":false,"hasStopOrAnswerBtn":false,"domBusy":false,"hasMarkers":false,"isNewTurn":true,"uiError":"","textLen":10,"thinkingLen":0,"progressLen":10,"authBlocked":false,"url":"https://gemini.google.com/app/slug-stop-1","text":""}}}' ;;
  esac ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"###
        .replace("__SCEN__", &scen_f.display().to_string()),
    );
    let mut cfg_fb = make_base_cfg(&tmp, tmp.join("st_fb"), mock_orca);
    cfg_fb.fallback_on_web_error = true;
    let mk_req = |task: &str| WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::Range("main...HEAD".to_string()),
        project: "mochan-skills".to_string(),
        task: task.to_string(),
        round: "R1".to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: true,
    };

    fs::write(&scen_f, "refusal").unwrap();
    let fail = run_web_review_detailed(&cfg_fb, &mk_req("REF1")).unwrap_err();
    assert_eq!(fail.exit_code, 4);
    assert_eq!(fail.error_code.as_deref(), Some("WEB_CHAT_SAFETY_REFUSAL"));
    assert_eq!(fail.session_state, Some(WebSessionState::FailedVerified));
    assert!(fail.requires_main_session_confirmation);

    fs::write(&scen_f, "stopped").unwrap();
    let fb_ok = run_web_review_detailed(&cfg_fb, &mk_req("STOP1")).unwrap();
    assert_eq!(fb_ok.mode, WebReviewMode::FallbackLocal);
    assert_eq!(
        fb_ok.error_code.as_deref(),
        Some("WEB_SESSION_STOPPED_WITHOUT_OUTPUT")
    );
}

#[cfg(unix)]
#[test]
fn notebook_priority_across_safari_chrome_and_orca_drivers() {
    let tmp = TempDir::new("notebook_3drv");
    let chrome_body = JXA_DISPATCH_SCRIPT
        .strip_prefix("ObjC.import(\"Foundation\");")
        .unwrap();
    let safari_body = SAFARI_JXA_DISPATCH_SCRIPT
        .strip_prefix("ObjC.import(\"Foundation\");")
        .unwrap();

    for (drv, body, is_safari) in [
        ("chrome", chrome_body, false),
        ("safari", safari_body, true),
    ] {
        let harness = format!(
            r#"(() => {{
const delay = () => {{}}; globalThis.MouseEvent = function() {{}}; globalThis.PointerEvent = function() {{}}; globalThis.KeyboardEvent = function() {{}};
{body}
const runCase = ({{ anchors, menuItems, dlgOpts, confirmLabel, fallbackMode }}) => {{
  const log = []; let dlgOpen = false;
  const rows = anchors.map((a) => {{
    const btn = {{ click() {{ log.push("more:" + a.id); }} }};
    const row = {{ dispatchEvent() {{}}, querySelectorAll: (s) => s.includes('a[href*="/app/"]') ? (a.href && a.href.includes('/app/') ? [anc] : []) : [], querySelector: () => btn, parentElement: null }};
    const anc = {{ getAttribute: (k) => k === 'href' ? a.href : '', innerText: a.text || '', dispatchEvent() {{}}, parentElement: row }};
    return {{ anc, row, btn }};
  }});
  const menuEls = menuItems.map((m) => ({{ getAttribute: (k) => k === 'role' ? m.role : (k === 'aria-label' ? (m.aria || '') : null), innerText: m.text, click() {{ log.push("menu:" + m.id); if (m.opensDlg) dlgOpen = true; }} }}));
  const dlgBtnEls = (dlgOpts || []).map((o) => ({{ tagName: 'BUTTON', getAttribute: (k) => k === 'aria-label' ? (o.aria || '') : null, hasAttribute: (k) => k === 'mat-dialog-close' && !!o.isClose, innerText: o.text, click() {{ log.push("opt:" + o.id); }} }}));
  const confirmEl = confirmLabel ? {{ tagName: 'BUTTON', getAttribute: () => '', hasAttribute: () => false, innerText: confirmLabel, click() {{ log.push("confirm:" + confirmLabel); dlgOpen = false; }} }} : null;
  const dlgEl = {{ querySelectorAll: () => confirmEl ? [...dlgBtnEls, confirmEl] : dlgBtnEls }};
  globalThis.location = {{ origin: "https://gemini.google.com" }};
  globalThis.document = {{
    baseURI: "https://gemini.google.com/app", dispatchEvent() {{}},
    querySelectorAll: (s) => s === 'a[href*="/app/"]' ? rows.map(r => r.anc).filter(a => (a.getAttribute('href') || '').includes('/app/')) : (s === 'a' ? rows.map(r => r.anc) : (s.includes('menuitem') ? menuEls : [])),
    querySelector: (s) => (s.includes('move-to-project-dialog') || s.includes('mat-dialog-container') || s.includes('[role="dialog"]')) ? (dlgOpen ? dlgEl : null) : (s.includes('mat-dialog-close') && dlgOpen ? {{ click() {{ dlgOpen = false; }} }} : null)
  }};
  const execCode = (code) => String(code).includes("pageAuthBlocked") ? JSON.stringify({{ hasUi: true, pageAuthBlocked: false, emails: ["reviewer-cn@example.com"], busyGenerating: false }}) : eval(code);
  if ({is_safari}) {{
    const rawTab = {{ url: () => "https://gemini.google.com/app" }};
    globalThis.Application = () => ({{ running: () => true, windows: () => [{{ id: () => 91, tabs: () => [rawTab] }}], doJavaScript: (code) => execCode(code) }});
    return {{ res: JSON.parse(run(["archive_thread", "91", "[Review:mochan-skills:T1]", "nb-slug-1", fallbackMode, "mochan-skills", "", "reviewer-cn"])), log }};
  }}
  const tab = {{ id: () => "2", url: () => "https://gemini.google.com/app", loading: () => false, execute: ({{ javascript }}) => execCode(javascript) }};
  globalThis.Application = () => ({{ running: () => true, windows: {{ byId: () => ({{ tabs: () => [tab] }}) }} }});
  return {{ res: JSON.parse(run(["archive_thread", "1", "2", "[Review:mochan-skills:T1]", "nb-slug-1", fallbackMode, "mochan-skills"])), log }};
}};
let r = runCase({{ anchors: [{{ id: "t1", href: "/app/nb-slug-1", text: "[Review:mochan-skills:T1]" }}], menuItems: [{{ id: "arch", role: "menuitem", text: "归档" }}, {{ id: "nb", role: "menuitem", text: "添加至笔记本", opensDlg: true }}], dlgOpts: [{{ id: "close", text: "关闭", aria: "关闭对话框", isClose: true }}, {{ id: "proj", text: "mochan-skills" }}], confirmLabel: "完成", fallbackMode: "notebook" }});
if (!r.res.ok || r.res.action !== "moved_to_notebook" || !r.log.includes("menu:nb") || r.log.includes("menu:arch") || !r.log.includes("opt:proj") || !r.log.includes("confirm:完成")) throw new Error("{drv}_both: " + JSON.stringify(r));
r = runCase({{ anchors: [{{ id: "t1", href: "/app/nb-slug-1", text: "t1" }}], menuItems: [{{ id: "arch", role: "menuitem", text: "归档" }}], fallbackMode: "notebook" }});
if (r.res.ok || r.res.error !== "add_to_notebook_menuitem_not_found" || r.log.includes("menu:arch")) throw new Error("{drv}_no_nb: " + JSON.stringify(r));
r = runCase({{ anchors: [{{ id: "other", href: "/app/other-slug", text: "other" }}], menuItems: [], fallbackMode: "notebook" }});
if (r.res.ok || r.res.error !== "sidebar_thread_not_found_for_notebook" || r.log.length !== 0) throw new Error("{drv}_absent_nb: " + JSON.stringify(r));
for (const fb of ["skip", "delete"]) {{
  r = runCase({{ anchors: [{{ id: "other", href: "/app/other-slug", text: "other" }}], menuItems: [], fallbackMode: fb }});
  if (!r.res.ok || r.res.action !== "already_absent_from_sidebar") throw new Error("{drv}_abs_" + fb + ": " + JSON.stringify(r));
  r = runCase({{ anchors: [{{ id: "t1", href: "/app/nb-slug-1", text: "t1" }}], menuItems: [{{ id: "arch", role: "menuitem", text: "归档" }}], fallbackMode: fb }});
  if (!r.res.ok || r.res.action !== "archived") throw new Error("{drv}_arch_" + fb + ": " + JSON.stringify(r));
}}
process.stdout.write("OK");
}})()"#,
            is_safari = if is_safari { "true" } else { "false" }
        );
        let out = run_node_harness(&format!("{drv}_notebook_priority"), &harness);
        if !out.is_empty() {
            assert_eq!(out, "OK", "{drv}");
        }
    }

    let state_dir = tmp.join("orca_st");
    fs::create_dir_all(&state_dir).unwrap();
    let (scen_f, step_f, log_f) = (tmp.join("os"), tmp.join("ost"), tmp.join("ol"));
    let mock_orca = tmp.join("orca-nb3.sh");
    write_exec(
        &mock_orca,
        &r###"#!/bin/sh
echo "$@" >> "__LOG__"
scen=$(cat "__SCEN__"); step=$(cat "__STEP__" 2>/dev/null || echo "sidebar")
case "$1" in
  tab) printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-3","url":"https://gemini.google.com/app","title":"Gemini"}]}}' ;;
  snapshot) case "$step" in
    sidebar) [ "$scen" = "absent" ] && printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- link \"Other\" [url=https://gemini.google.com/app/other-slug, ref=e90]\n- button \"更多选项\" [ref=e91]"}}' || printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- link \"[Review:mochan-skills:T1]\" [url=https://gemini.google.com/app/nb-slug-1, ref=e10]\n- button \"更多选项\" [ref=e11]"}}' ;;
    menu) [ "$scen" = "only_arch" ] && printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- menuitem \"归档\" [ref=e21]"}}' || printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- menuitem \"归档\" [ref=e21]\n- menuitem \"添加至笔记本\" [ref=e20]"}}' ;;
    dialog) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- dialog \"移动对话\"\n- button \"mochan-skills\" [ref=e31]"}}' ;;
    after_pick) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"完成\" [ref=e50]"}}' ;;
    *) printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- textbox \"Ask Gemini\" [ref=e5]"}}' ;;
  esac ;;
  click)
    case "$*" in *"--element @e11"*) echo "menu" > "__STEP__" ;; *"--element @e20"*) echo "dialog" > "__STEP__" ;; *"--element @e31"*) echo "after_pick" > "__STEP__" ;; *"--element @e50"*) echo "done" > "__STEP__" ;; esac
    printf '%s\n' '{"ok":true,"result":{}}' ;;
  *) printf '%s\n' '{"ok":true,"result":{}}' ;;
esac
"###
        .replace("__LOG__", &log_f.display().to_string())
        .replace("__SCEN__", &scen_f.display().to_string())
        .replace("__STEP__", &step_f.display().to_string()),
    );

    let write_st = |task: &str| {
        let body = format!(
            r#"{{"project":"mochan-skills","task":"{task}","session_url":"https://gemini.google.com/app/nb-slug-1","thread_tag":"[Review:mochan-skills:T1]","browser_page_id":"p-3","last_round":"R1","updated_at_epoch_secs":1000,"archived":false,"in_progress":false,"last_round_succeeded":true,"baseline_count":0,"baseline_last_text":"","tier":"standard"}}"#
        );
        fs::write(state_file_path(&state_dir, "mochan-skills", task), body).unwrap();
    };
    let is_arch = |task: &str| {
        read_session_state(&state_file_path(&state_dir, "mochan-skills", task))
            .unwrap()
            .archived
    };
    let cfg_nb = make_base_cfg(&tmp, state_dir.clone(), mock_orca.clone());

    write_st("NB_HYD");
    fs::write(&log_f, "").unwrap();
    fs::write(&scen_f, "absent").unwrap();
    fs::write(&step_f, "sidebar").unwrap();
    assert!(
        archive_web_session(&cfg_nb, "mochan-skills", "NB_HYD")
            .unwrap_err()
            .contains("sidebar_thread_not_found_for_notebook")
    );
    assert!(!is_arch("NB_HYD") && !fs::read_to_string(&log_f).unwrap().contains("click "));

    // Hydrate sidebar & retry on SAME state file -> moved_to_notebook
    fs::write(&log_f, "").unwrap();
    fs::write(&scen_f, "both").unwrap();
    fs::write(&step_f, "sidebar").unwrap();
    assert_eq!(
        archive_web_session(&cfg_nb, "mochan-skills", "NB_HYD")
            .unwrap()
            .action,
        "moved_to_notebook"
    );
    assert!(is_arch("NB_HYD"));
    let lg = fs::read_to_string(&log_f).unwrap();
    assert!(
        lg.contains("--element @e20")
            && lg.contains("--element @e31")
            && lg.contains("--element @e50")
            && !lg.contains("--element @e21")
    );

    write_st("NB_ONLY_ARCH");
    fs::write(&log_f, "").unwrap();
    fs::write(&scen_f, "only_arch").unwrap();
    fs::write(&step_f, "sidebar").unwrap();
    assert!(
        archive_web_session(&cfg_nb, "mochan-skills", "NB_ONLY_ARCH")
            .unwrap_err()
            .contains("add_to_notebook_menuitem_not_found")
    );
    assert!(
        !is_arch("NB_ONLY_ARCH")
            && !fs::read_to_string(&log_f)
                .unwrap()
                .contains("--element @e21")
    );

    for fb in [ArchiveFallback::Skip, ArchiveFallback::Delete] {
        let mut cfg_fb = make_base_cfg(&tmp, state_dir.clone(), mock_orca.clone());
        cfg_fb.archive_fallback = fb.clone();
        let (ta, tb) = (
            format!("FB_ABS_{}", fb.as_str()),
            format!("FB_ARCH_{}", fb.as_str()),
        );
        write_st(&ta);
        fs::write(&scen_f, "absent").unwrap();
        fs::write(&step_f, "sidebar").unwrap();
        assert_eq!(
            archive_web_session(&cfg_fb, "mochan-skills", &ta)
                .unwrap()
                .action,
            "already_absent_from_sidebar"
        );
        write_st(&tb);
        fs::write(&scen_f, "only_arch").unwrap();
        fs::write(&step_f, "sidebar").unwrap();
        assert_eq!(
            archive_web_session(&cfg_fb, "mochan-skills", &tb)
                .unwrap()
                .action,
            "archived"
        );
    }
}
