//! CHX-175 TDD tests: Gemini.app `-1/-2/-3` parallel 3-slot session pool,
//! ticket-level cross-round exclusive slot reservation, R2 auto-release & `web-release`,
//! D1 fallback without single-session lockup, read-only pre-screening + locked reclaim,
//! approval fast-fail, and zero-power kqueue wakeup without `.orca-browser.lock` self-wakeup.

#![cfg(unix)]

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ar_route::cli::run as run_cli;
use ar_route::config::{
    ArchiveFallback, BrowserDriver, ChromeRuntimePaths, ReviewDelivery, WebConfig,
};
use ar_route::diff::DiffSource;
use ar_route::router::ReviewTier;
use ar_route::web_gemini::{
    WebReviewMode, WebReviewOverrides, WebReviewRequest, run_web_review_with_overrides,
};
use ar_route::web_state::{read_session_state, state_file_path};
use serde_json::{Value, json};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ar-chx175-{prefix}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn init_test_repo(repo: &Path) {
    fs::create_dir_all(repo.join("src")).expect("create src");
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").expect("write lib.rs");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "dev@example.com"][..],
        &["config", "user.name", "Dev"][..],
        &["add", "."][..],
        &["commit", "-q", "-m", "init"][..],
    ] {
        let out = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .expect("git init step");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn base() -> i32 { 42 }\npub fn extra(x: i32) -> i32 { x + 1 }\n",
    )
    .expect("modify lib.rs");
}

fn make_pool_web_cfg(
    tmp: &Path,
    state_dir: &Path,
    fake_orca: &Path,
    timeout_secs: u64,
    poll_ms: u64,
) -> WebConfig {
    WebConfig {
        drive_root: tmp.join("drive"),
        state_dir: state_dir.to_path_buf(),
        skill_src_dir: None,
        orca_bin: fake_orca.to_path_buf(),
        driver: BrowserDriver::GeminiApp,
        chrome_profile: None,
        chrome_runtime: ChromeRuntimePaths::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Tasks".to_string(),
        gemini_thinking: None,
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: timeout_secs,
        poll_interval_ms: poll_ms,
        fallback_on_web_error: true,
        archive_fallback: ArchiveFallback::Notebook,
        stale_archive_days: 3,
    }
}

fn write_config_file(
    cfg_path: &Path,
    state_dir: &Path,
    fake_orca: &Path,
    mount_root: &Path,
    inbox_dir: &Path,
    slot_wait_timeout_secs: Option<u64>,
    task_timeout_secs: u64,
) {
    let mut obj = json!({
        "state_dir": state_dir,
        "orca_bin": fake_orca,
        "driver": "gemini-app",
        "delivery": "file-hook",
        "mount_root": mount_root,
        "handoff_inbox_dir": inbox_dir,
        "gemini_model": "Carbon",
        "gemini_mode": "Tasks",
        "task_timeout_secs": task_timeout_secs,
        "poll_interval_ms": 40,
        "fallback_on_web_error": true
    });
    if let Some(secs) = slot_wait_timeout_secs {
        obj["slot_wait_timeout_secs"] = json!(secs);
    }
    fs::write(cfg_path, serde_json::to_string_pretty(&obj).unwrap()).unwrap();
}

/// Multi-slot concurrency-safe fake `orca` CLI backed by flock-guarded `fake_pool_state.json`.
fn write_fake_pool_orca(bin_path: &Path, state_dir: &Path) {
    let state_json = state_dir.join("fake_pool_state.json");
    let lock_file = state_dir.join("fake_pool_state.lock");
    let script = format!(
        r#"#!/usr/bin/env python3
import fcntl, json, os, re, subprocess, sys, time

STATE_PATH = {state_json:?}
LOCK_PATH = {lock_file:?}

def load_state():
    with open(STATE_PATH, "r", encoding="utf-8") as f:
        return json.load(f)

def save_state(st):
    tmp = STATE_PATH + f".tmp.{{os.getpid()}}"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(st, f, indent=2)
    os.replace(tmp, STATE_PATH)

def find_selected_slot(st):
    sel_idx = st.get("selected_index")
    for s in st.get("slots", []):
        if s["index"] == sel_idx:
            return s
    return None

def render_tree(st):
    lines = ["1 window Gemini", "  10 list Sidebar"]
    nb = st.get("notebooks", [])
    if nb:
        lines.append("    20 button Notebooks, Value: expanded")
        for item in nb:
            lines.append(f"      {{item['index']}} button {{item['label']}}")
    lines.append("    40 button All, Value: expanded")
    disabled = []
    sel_idx = st.get("selected_index")
    for s in st.get("slots", []):
        idx = s["index"]
        role = s.get("role", "button")
        sel = " (selected)" if idx == sel_idx else ""
        dis_tok = " (disabled)" if s.get("disabled") else ""
        if s.get("disabled"):
            disabled.append(idx)
        badge = s.get("badge")
        pin = ", Pinned" if s.get("pinned", True) else ""
        if badge:
            lines.append(f"      {{idx}} {{role}}{{sel}}{{dis_tok}} {{s['name']}}{{pin}}, {{badge}}")
        else:
            lines.append(f"      {{idx}} {{role}}{{sel}}{{dis_tok}} {{s['name']}}{{pin}}")
    for extra in st.get("extra_all_lines", []):
        lines.append("      " + extra)

    cur = find_selected_slot(st)
    if cur is not None:
        turns = cur.get("turns", 1)
        lines.append(f"  50 group Chat turn navigation, {{turns}} turns")
        if cur.get("approval_banner"):
            lines.append(f"  65 button {{cur['approval_banner']}}")
        lines.append("  70 group Composer")
        if cur.get("folder"):
            lines.append(f"    80 button {{cur['folder']}}")
        model = cur.get("model", "Carbon")
        lines.append(f"    85 button {{model}}")
        if st.get("popover_open"):
            lines.append("    90 popover Model menu")
            lines.append("      101 button Carbon")
            lines.append("      102 button Neon")
            lines.append("      103 button Helium")
        lines.append("    95 text entry area (settable) Ask Gemini")
        if cur.get("has_stop"):
            lines.append("    98 button Stop")
        else:
            lines.append("    98 button Submit")
    return "\n".join(lines) + "\n", disabled

def main():
    args = sys.argv[1:]
    if len(args) < 2 or args[0] != "computer":
        sys.exit(2)
    op = args[1]

    with open(LOCK_PATH, "w") as lf:
        fcntl.flock(lf.fileno(), fcntl.LOCK_EX)
        st = load_state()

        if op == "list-windows":
            if st.get("window_missing"):
                print(json.dumps({{"ok": False, "error": {{"code": "window_not_found", "message": "window_not_found"}}}}))
                sys.exit(1)
            win = {{"id": st.get("window_id", "9201"), "title": st.get("window_title", "Gemini")}}
            if st.get("app_pid"):
                win["app"] = {{"pid": st["app_pid"]}}
            print(json.dumps({{"ok": True, "result": {{"windows": [win]}}}}))
            return

        if op == "get-app-state":
            marker = st.get("get_app_state_started_marker")
            if marker and not os.path.exists(marker):
                with open(marker, "w", encoding="utf-8") as mf:
                    mf.write("started\n")
            delay_ms = int(st.get("get_app_state_delay_ms", 0))
            if delay_ms > 0:
                time.sleep(delay_ms / 1000.0)
            st["get_app_state_calls"] = st.get("get_app_state_calls", 0) + 1
            st.setdefault("get_app_state_timestamps", []).append(time.time())
            tree, disabled = render_tree(st)
            if st.get("disable_exec_after_preclick") and st.get("set_value_calls", 0) > 0:
                st["disable_exec_after_preclick"] = False
                os.chmod(sys.argv[0], 0o644)
            save_state(st)
            print(json.dumps({{"ok": True, "result": {{"snapshot": {{"treeText": tree, "disabledElementIndexes": disabled}}}}}}))
            return

        if op == "set-value":
            val = sys.stdin.read()
            st["set_value_calls"] = st.get("set_value_calls", 0) + 1
            st["last_prompt"] = val
            save_state(st)
            print(json.dumps({{"ok": True, "result": {{"set": True}}}}))
            return

        if op == "click":
            idx = int(args[args.index("--element-index") + 1])
            st["clicks"] = st.get("clicks", 0) + 1
            handled = False
            for s in st.get("slots", []):
                if s["index"] == idx:
                    st["selected_index"] = idx
                    st["popover_open"] = False
                    handled = True
                    break
            if not handled and idx == 85:
                st["popover_open"] = True
            elif not handled and idx in (101, 102, 103):
                cur = find_selected_slot(st)
                if cur is not None:
                    cur["model"] = {{101: "Carbon", 102: "Neon", 103: "Helium"}}[idx]
                st["popover_open"] = False
            elif not handled and idx == 98:
                if st.get("fail_submit_click"):
                    save_state(st)
                    sys.stderr.write("simulated submit click IPC error\n")
                    sys.exit(1)
                cur = find_selected_slot(st)
                if cur is not None:
                    prompt = st.get("last_prompt", "")
                    m_tok = re.search(r"(AR-TURN-[A-Za-z0-9._-]+)", prompt)
                    m_final = re.search(r"report\.md", prompt)
                    m_dir = re.search(r"(/[^ \n\"'`]+/report\.md\.tmp)", prompt)
                    tok = m_tok.group(1) if m_tok else "AR-TURN-UNKNOWN"
                    tmp_path = m_dir.group(1) if m_dir else ""
                    final_path = tmp_path[:-4] if tmp_path.endswith(".tmp") else ""
                    st.setdefault("submissions", []).append({{
                        "slot": cur["name"],
                        "model": cur.get("model", "Carbon"),
                        "token": tok,
                        "tmp_path": tmp_path,
                        "final_path": final_path,
                    }})
                    cur["has_stop"] = True
                    cur["badge"] = "In progress"
                    auto_write = cur.get("auto_write_report", st.get("auto_write_report", True))
                    delay_ms = int(cur.get("report_delay_ms", st.get("report_delay_ms", 0)))
                    if auto_write and tmp_path and final_path:
                        decision = cur.get("decision", "PASS")
                        body = (
                            f"<!-- {{tok}} -->\n"
                            f"Reviewed on slot {{cur['name']}} model {{cur.get('model', 'Carbon')}}.\n"
                            "<<<REVIEW_JSON_START>>>\n"
                            "```json\n"
                            f'{{{{"decision":"{{decision}}","findings":[]}}}}\n'
                            "```\n"
                            "<<<REVIEW_JSON_END>>>\n"
                            "<!-- REVIEW_EOF -->\n"
                        )
                        if delay_ms <= 0:
                            with open(tmp_path, "w", encoding="utf-8") as rf:
                                rf.write(body)
                            os.replace(tmp_path, final_path)
                            cur["has_stop"] = False
                            cur["badge"] = "Ready"
                            cur["turns"] = cur.get("turns", 1) + 1
                        else:
                            # Spawn detached writer so lock releases immediately
                            helper = (
                                "import fcntl, json, os, time\n"
                                f"time.sleep({{delay_ms}}/1000.0)\n"
                                f"with open({{tmp_path!r}}, 'w', encoding='utf-8') as rf: rf.write({{body!r}})\n"
                                f"os.replace({{tmp_path!r}}, {{final_path!r}})\n"
                                f"with open({{LOCK_PATH!r}}, 'w') as lf:\n"
                                "  fcntl.flock(lf.fileno(), fcntl.LOCK_EX)\n"
                                f"  st = json.load(open({{STATE_PATH!r}}, encoding='utf-8'))\n"
                                "  for s in st.get('slots', []):\n"
                                f"    if s['name'] == {{cur['name']!r}}:\n"
                                "      s['has_stop'] = False\n"
                                "      s['badge'] = 'Ready'\n"
                                "      s['turns'] = s.get('turns', 1) + 1\n"
                                f"  tmp = {{STATE_PATH!r}} + f'.tmp.{{{{os.getpid()}}}}'\n"
                                "  json.dump(st, open(tmp, 'w', encoding='utf-8'), indent=2)\n"
                                f"  os.replace(tmp, {{STATE_PATH!r}})\n"
                            )
                            subprocess.Popen(
                                [sys.executable, "-c", helper],
                                stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL,
                                start_new_session=True,
                            )
            save_state(st)
            print(json.dumps({{"ok": True, "result": {{"clicked": idx}}}}))
            return

    sys.exit(2)

if __name__ == "__main__":
    main()
"#,
        state_json = state_json.to_string_lossy(),
        lock_file = lock_file.to_string_lossy(),
    );
    fs::write(bin_path, script).expect("write fake pool orca");
    let mut perms = fs::metadata(bin_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(bin_path, perms).unwrap();
}

fn default_three_slots(project: &str) -> Value {
    json!({
        "window_id": "9201",
        "selected_index": 41,
        "popover_open": false,
        "auto_write_report": true,
        "report_delay_ms": 0,
        "slots": [
            {"name": format!("{project}-1"), "index": 41, "disabled": false, "badge": "Ready", "model": "Carbon", "folder": "ws", "turns": 1, "has_stop": false, "approval_banner": null},
            {"name": format!("{project}-2"), "index": 42, "disabled": false, "badge": "Ready", "model": "Carbon", "folder": "ws", "turns": 1, "has_stop": false, "approval_banner": null},
            {"name": format!("{project}-3"), "index": 43, "disabled": false, "badge": "Ready", "model": "Carbon", "folder": "ws", "turns": 1, "has_stop": false, "approval_banner": null}
        ]
    })
}

fn write_report_atomically(tmp_path: &Path, final_path: &Path, token: &str, decision: &str) {
    let body = format!(
        "<!-- {token} -->\nReviewed.\n<<<REVIEW_JSON_START>>>\n```json\n{{\"decision\":\"{decision}\",\"findings\":[]}}\n```\n<<<REVIEW_JSON_END>>>\n<!-- REVIEW_EOF -->\n"
    );
    fs::write(tmp_path, body).expect("write tmp report");
    fs::rename(tmp_path, final_path).expect("rename report");
}

// ============================================================================
// Group 1: 3-way concurrent dispatch across {-1,-2,-3}, model switch to Carbon
// with all 4 frame parse sites using slot_thread, and out-of-order harvesting
// ============================================================================

#[test]
fn group1_three_way_parallel_dispatch_model_switch_and_out_of_order_harvest() {
    let tmp = make_temp_dir("g1");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    init_test_repo(&repo);

    let fake_orca = tmp.join("fake-orca");
    write_fake_pool_orca(&fake_orca, &st_dir);

    // Start all 3 numbered slots on "Neon" (requires model switch to "Carbon" via popover!)
    // and auto_write_report=false so we can control out-of-order harvesting (slot 3 -> 1 -> 2).
    let mut pool_st = default_three_slots("mochan-skills");
    pool_st["auto_write_report"] = json!(false);
    for slot in pool_st["slots"].as_array_mut().unwrap() {
        slot["model"] = json!("Neon");
    }
    // Also add a decoy Notebooks entry and a non-interactive static text line in All
    pool_st["notebooks"] = json!([{"index": 25, "label": "mochan-skills-1, Needs attention"}]);
    pool_st["extra_all_lines"] = json!(["49 static text mochan-skills-1"]);
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&pool_st).unwrap(),
    )
    .unwrap();

    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for task in ["CHX-175-A", "CHX-175-B", "CHX-175-C"] {
        let b = barrier.clone();
        let cfg = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 10, 40);
        let repo_c = repo.clone();
        let ws_c = ws.clone();
        let inbox_c = inbox.clone();
        let task_s = task.to_string();
        handles.push(std::thread::spawn(move || {
            b.wait();
            let req = WebReviewRequest {
                repo: repo_c,
                source: DiffSource::WorkingTree,
                project: "mochan-skills".to_string(),
                task: task_s,
                round: "R1".to_string(),
                tier_override: Some(ReviewTier::Standard),
                contract_file: None,
                force_web: true,
                allow_local_fallback: false,
            };
            let ov = WebReviewOverrides {
                delivery_override: Some(ReviewDelivery::FileHook),
                mount_root_override: Some(ws_c),
                handoff_inbox_dir_override: Some(inbox_c),
                ..Default::default()
            };
            run_web_review_with_overrides(&cfg, &req, &ov)
        }));
    }

    // Wait until all 3 submissions are recorded in fake_pool_state.json, then harvest out of order: 3 -> 1 -> 2
    let deadline = Instant::now() + Duration::from_secs(6);
    let subs: Vec<Value> = loop {
        let cur: Value =
            serde_json::from_str(&fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap())
                .unwrap();
        let arr = cur
            .get("submissions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if arr.len() == 3 {
            break arr;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for 3 parallel submissions; got {} submissions: {arr:?}",
            arr.len()
        );
        std::thread::sleep(Duration::from_millis(30));
    };

    let mut seen_slots = HashSet::new();
    for s in &subs {
        seen_slots.insert(s["slot"].as_str().unwrap().to_string());
        assert_eq!(
            s["model"].as_str(),
            Some("Carbon"),
            "all 3 slots must switch model from Neon to Carbon before Submit"
        );
    }
    assert_eq!(
        seen_slots,
        HashSet::from([
            "mochan-skills-1".to_string(),
            "mochan-skills-2".to_string(),
            "mochan-skills-3".to_string(),
        ]),
        "3 concurrent R1 calls must land on 3 distinct numbered slots"
    );

    // Harvest out of order: -3, then -1, then -2
    for target_slot in ["mochan-skills-3", "mochan-skills-1", "mochan-skills-2"] {
        let sub = subs
            .iter()
            .find(|s| s["slot"].as_str() == Some(target_slot))
            .unwrap();
        write_report_atomically(
            Path::new(sub["tmp_path"].as_str().unwrap()),
            Path::new(sub["final_path"].as_str().unwrap()),
            sub["token"].as_str().unwrap(),
            "PASS",
        );
        std::thread::sleep(Duration::from_millis(40));
    }

    let mut urls = HashSet::new();
    for h in handles {
        let out = h
            .join()
            .expect("worker thread panicked")
            .expect("parallel R1 must complete");
        assert_eq!(out.mode, WebReviewMode::WebCompleted);
        urls.insert(out.session_url.unwrap());
    }
    assert_eq!(
        urls,
        HashSet::from([
            "gemini-app://thread/mochan-skills-1".to_string(),
            "gemini-app://thread/mochan-skills-2".to_string(),
            "gemini-app://thread/mochan-skills-3".to_string(),
        ])
    );

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 2: Cross-round exclusive reservation, R2 affinity + auto-release,
// `ar-route web-release` explicit & idempotent release, in-flight protection,
// and same-ticket R1 rerun reusing own reserved slot without double-booking
// ============================================================================

#[test]
fn group2_cross_round_reservation_r2_auto_release_and_web_release_cli() {
    let tmp = make_temp_dir("g2");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    init_test_repo(&repo);

    let fake_orca = tmp.join("fake-orca");
    write_fake_pool_orca(&fake_orca, &st_dir);
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&default_three_slots("mochan-skills")).unwrap(),
    )
    .unwrap();

    let cfg_path = tmp.join("config.local.json");
    write_config_file(&cfg_path, &st_dir, &fake_orca, &ws, &inbox, Some(0), 10);

    let cfg = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 10, 40);
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        ..Default::default()
    };
    let make_req = |task: &str, round: &str| WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: task.to_string(),
        round: round.to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    };

    // 2a) Task A R1 takes slot -1 and keeps cross-round reservation after R1 completes
    let out_a1 = run_web_review_with_overrides(&cfg, &make_req("CHX-201", "R1"), &ov)
        .expect("Task A R1 must succeed");
    assert_eq!(
        out_a1.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-1")
    );

    // 2b) Same ticket A rerunning R1 MUST reuse its own reserved slot -1 (NOT grab -2!)
    let out_a1_rerun = run_web_review_with_overrides(&cfg, &make_req("CHX-201", "R1"), &ov)
        .expect("Task A R1 rerun must reuse own slot -1");
    assert_eq!(
        out_a1_rerun.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-1")
    );

    // 2c) Even after backdating reserved_at_epoch_secs by 7 days, Task B R1 MUST NOT steal -1 -> picks -2!
    let slot1_lease = st_dir.join("@gemini-slot--mochan-skills-1.project-thread.json");
    assert!(slot1_lease.is_file(), "numbered slot lease file must exist");
    let mut s1_val: Value =
        serde_json::from_str(&fs::read_to_string(&slot1_lease).unwrap()).unwrap();
    assert_eq!(s1_val["reserved_task"].as_str(), Some("CHX-201"));
    s1_val["reserved_at_epoch_secs"] = json!(1_000_000u64);
    fs::write(&slot1_lease, serde_json::to_string_pretty(&s1_val).unwrap()).unwrap();

    let out_b1 = run_web_review_with_overrides(&cfg, &make_req("CHX-202", "R1"), &ov)
        .expect("Task B R1 must pick slot -2");
    assert_eq!(
        out_b1.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-2")
    );

    let out_c1 = run_web_review_with_overrides(&cfg, &make_req("CHX-203", "R1"), &ov)
        .expect("Task C R1 must pick slot -3");
    assert_eq!(
        out_c1.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-3")
    );

    // 2d) All 3 slots reserved -> Task D with slot_wait_timeout_secs=0 immediately fails BUSY listing all 3 tickets
    let fail_d = run_web_review_with_overrides(&cfg, &make_req("CHX-204", "R1"), &ov).unwrap_err();
    assert_eq!(fail_d.exit_code, 4);
    assert_eq!(
        fail_d.error_code.as_deref(),
        Some("WEB_PROJECT_THREAD_BUSY")
    );
    assert!(
        fail_d.message.contains("CHX-201")
            && fail_d.message.contains("CHX-202")
            && fail_d.message.contains("CHX-203"),
        "BUSY error must list holders of all 3 slots, got: {}",
        fail_d.message
    );

    // 2e) Task A R2 strongly binds back to -1 AND automatically clears reservation upon R2 completion!
    let out_a2 = run_web_review_with_overrides(&cfg, &make_req("CHX-201", "R2"), &ov)
        .expect("Task A R2 must return to slot -1");
    assert_eq!(
        out_a2.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-1")
    );
    let s1_after_r2: Value =
        serde_json::from_str(&fs::read_to_string(&slot1_lease).unwrap()).unwrap();
    assert!(
        s1_after_r2["reserved_task"].is_null(),
        "R2 completion must automatically clear reserved_task on slot -1"
    );

    // Task D can now take freed slot -1!
    let out_d1 = run_web_review_with_overrides(&cfg, &make_req("CHX-204", "R1"), &ov)
        .expect("Task D R1 must acquire auto-released slot -1");
    assert_eq!(
        out_d1.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-1")
    );

    // 2f) Task B passed on R1 -> explicit `ar-route web-release` releases slot -2 (and second call is idempotent)
    let code_rel1 = run_cli([
        "web-release",
        "--project",
        "mochan-skills",
        "--task",
        "CHX-202",
        "--config",
        cfg_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code_rel1, 0, "first web-release must exit 0");
    let slot2_lease = st_dir.join("@gemini-slot--mochan-skills-2.project-thread.json");
    let s2_after: Value = serde_json::from_str(&fs::read_to_string(&slot2_lease).unwrap()).unwrap();
    assert!(
        s2_after["reserved_task"].is_null(),
        "web-release must clear reserved_task on slot -2"
    );
    let code_rel2 = run_cli([
        "web-release",
        "--project",
        "mochan-skills",
        "--task",
        "CHX-202",
        "--config",
        cfg_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code_rel2, 0, "idempotent second web-release must exit 0");

    // Task E can now immediately take released slot -2!
    let out_e1 = run_web_review_with_overrides(&cfg, &make_req("CHX-205", "R1"), &ov)
        .expect("Task E R1 must acquire web-released slot -2");
    assert_eq!(
        out_e1.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-2")
    );

    // 2g) In-progress task cannot be released by `web-release` without `--force` -> exit 4!
    let spath_c = state_file_path(&st_dir, "mochan-skills", "CHX-203");
    let mut st_c_raw: Value = serde_json::from_str(&fs::read_to_string(&spath_c).unwrap()).unwrap();
    st_c_raw["in_progress"] = json!(true);
    fs::write(&spath_c, serde_json::to_string_pretty(&st_c_raw).unwrap()).unwrap();
    let code_blocked = run_cli([
        "web-release",
        "--project",
        "mochan-skills",
        "--task",
        "CHX-203",
        "--config",
        cfg_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        code_blocked, 4,
        "web-release on in-progress task without --force must exit 4 (WEB_INFLIGHT_UNCONFIRMED)"
    );
    let code_forced = run_cli([
        "web-release",
        "--project",
        "mochan-skills",
        "--task",
        "CHX-203",
        "--force",
        "--config",
        cfg_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code_forced, 0, "web-release with --force must exit 0");

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 3: D1 smooth fallback to un-suffixed single session (without cross-round
// reservation lockup) and strict isolation when any numbered slot exists
// ============================================================================

#[test]
fn group3_d1_fallback_single_session_no_lockup_and_disabled_numbered_blocks_fallback() {
    let tmp = make_temp_dir("g3");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    init_test_repo(&repo);

    let fake_orca = tmp.join("fake-orca");
    write_fake_pool_orca(&fake_orca, &st_dir);

    // 3a) Zero numbered slots -> falls back smoothly to un-suffixed `mochan-skills`
    // AND does NOT write cross-round ticket reservation so Task B can run immediately after Task A R1!
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&json!({
            "window_id": "9201",
            "selected_index": 41,
            "popover_open": false,
            "auto_write_report": true,
            "slots": [
                {"name": "mochan-skills", "index": 41, "disabled": false, "badge": "Ready", "model": "Carbon", "folder": "ws", "turns": 1, "has_stop": false, "approval_banner": null}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let cfg = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 10, 40);
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        ..Default::default()
    };
    let make_req = |task: &str| WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: task.to_string(),
        round: "R1".to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    };

    let out_a = run_web_review_with_overrides(&cfg, &make_req("SINGLE-A"), &ov)
        .expect("single-session fallback A must succeed");
    assert_eq!(
        out_a.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills")
    );
    let out_b = run_web_review_with_overrides(&cfg, &make_req("SINGLE-B"), &ov)
        .expect("single-session fallback must NOT lock out Task B after Task A R1");
    assert_eq!(
        out_b.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills")
    );
    assert!(read_session_state(&state_file_path(&st_dir, "mochan-skills", "SINGLE-B")).is_ok());

    // 3b) Disabled numbered slot `-1` exists alongside enabled un-suffixed `mochan-skills` ->
    // MUST NOT fall back to un-suffixed `mochan-skills`!
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&json!({
            "window_id": "9201",
            "selected_index": 41,
            "popover_open": false,
            "auto_write_report": true,
            "slots": [
                {"name": "mochan-skills", "index": 41, "disabled": false, "badge": "Ready", "model": "Carbon", "folder": "ws", "turns": 1, "has_stop": false, "approval_banner": null},
                {"name": "mochan-skills-1", "index": 42, "disabled": true, "badge": "Ready", "model": "Carbon", "folder": "ws", "turns": 1, "has_stop": false, "approval_banner": null}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let fail = run_web_review_with_overrides(&cfg, &make_req("NO-FALLBACK"), &ov).unwrap_err();
    assert_eq!(fail.exit_code, 4);
    assert_eq!(
        fail.error_code.as_deref(),
        Some("WEB_PROJECT_THREAD_NOT_FOUND")
    );

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 5: Approval fast-fail, slot 1 banner skips to slot 2, and CLI
// `--slot-wait-timeout-secs` / `web-release` wakeup
// ============================================================================

#[test]
fn group5_approval_fast_fail_skip_banner_slot_and_cli_queue_wakeup() {
    let tmp = make_temp_dir("g5");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    init_test_repo(&repo);

    let fake_orca = tmp.join("fake-orca");
    write_fake_pool_orca(&fake_orca, &st_dir);

    // 5a) Slot 1 is selected WITH an approval banner, Slot 2 is clean -> picks Slot 2!
    let mut pool_st = default_three_slots("mochan-skills");
    pool_st["slots"][0]["approval_banner"] = json!("Allow for this chat");
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&pool_st).unwrap(),
    )
    .unwrap();

    let cfg = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 10, 40);
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        ..Default::default()
    };
    let out_skip = run_web_review_with_overrides(
        &cfg,
        &WebReviewRequest {
            repo: repo.clone(),
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "SKIP-BANNER".to_string(),
            round: "R1".to_string(),
            tier_override: Some(ReviewTier::Standard),
            contract_file: None,
            force_web: true,
            allow_local_fallback: false,
        },
        &ov,
    )
    .expect("must skip slot 1 with approval banner and submit on slot 2");
    assert_eq!(
        out_skip.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-2")
    );

    // 5b) ALL 3 slots in Needs attention -> fast fail WEB_INTERACTIVE_APPROVAL_REQUIRED even with slot_wait_timeout_secs=30!
    let mut all_attn = default_three_slots("mochan-skills");
    for s in all_attn["slots"].as_array_mut().unwrap() {
        s["badge"] = json!("Needs attention");
    }
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&all_attn).unwrap(),
    )
    .unwrap();
    let cfg_path = tmp.join("config.local.json");
    write_config_file(&cfg_path, &st_dir, &fake_orca, &ws, &inbox, Some(30), 30);

    let t0 = Instant::now();
    let code_attn = run_cli([
        "web-review",
        "-C",
        repo.to_str().unwrap(),
        "--project",
        "mochan-skills",
        "--task",
        "ALL-ATTN",
        "--round",
        "R1",
        "--force-web",
        "--slot-wait-timeout-secs",
        "30",
        "--config",
        cfg_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code_attn, 4, "all Needs attention must exit 4 immediately");
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "all Needs attention must fast-fail without waiting 30s, elapsed={:?}",
        t0.elapsed()
    );

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 4: Read-only pre-screen vs locked reclaim safety, stale pending_turn
// reclaim preserving reserved_task, missing state file conservative busy,
// corrupt JSON / bad session_url / missing handoff_v1 -> WEB_STATE_CORRUPT,
// and bidirectional mutual exclusion between `foo` slot 1 & `foo-1` single session
// ============================================================================

#[test]
fn group4_readonly_prescreen_reclaim_corrupt_guards_and_bidirectional_slot_collision() {
    use ar_route::orca_exec::BrowserLockGuard;
    use ar_route::project_lease::{
        SlotLeaseObservation, SlotLeaseStatus, inspect_slot_lease_readonly,
        reclaim_and_classify_slot_lease_locked, reserve_gemini_app_slot_lease_locked,
    };
    use ar_route::project_thread::PendingProjectTurn;
    use ar_route::web_state::{SessionState, write_session_state_with_handoff};
    use ar_route::web_state_handoff::{
        HandoffMetaAction, HandoffPhase, HandoffStateMeta, is_allowed_project_slot_slug,
        validate_bound_gemini_thread_for_project,
    };

    // 4a) URL & slot slug validation
    assert!(is_allowed_project_slot_slug(
        "mochan-skills",
        "mochan-skills"
    ));
    assert!(is_allowed_project_slot_slug(
        "mochan-skills",
        "mochan-skills-1"
    ));
    assert!(is_allowed_project_slot_slug(
        "mochan-skills",
        "MOCHAN-SKILLS-3"
    ));
    assert!(!is_allowed_project_slot_slug(
        "mochan-skills",
        "mochan-skills-4"
    ));
    assert!(!is_allowed_project_slot_slug("mochan-skills", "other-1"));
    assert_eq!(
        validate_bound_gemini_thread_for_project("mochan-skills", "")
            .unwrap_err()
            .code,
        "WEB_STATE_CORRUPT"
    );
    assert_eq!(
        validate_bound_gemini_thread_for_project(
            "mochan-skills",
            "https://gemini.google.com/app/abc"
        )
        .unwrap_err()
        .code,
        "WEB_STATE_CORRUPT"
    );
    assert_eq!(
        validate_bound_gemini_thread_for_project("mochan-skills", "gemini-app://thread/other-1")
            .unwrap_err()
            .code,
        "WEB_STATE_CORRUPT"
    );

    let tmp = make_temp_dir("g4");
    let ws = tmp.join("ws");
    let repo = ws.join("foo");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    init_test_repo(&repo);

    let fake_orca = tmp.join("fake-orca");
    write_fake_pool_orca(&fake_orca, &st_dir);

    let make_state = |project: &str, task: &str, slot: &str, in_prog: bool| SessionState {
        project: project.to_string(),
        task: task.to_string(),
        session_url: format!("gemini-app://thread/{slot}"),
        thread_tag: format!("[Review:{project}:{task}]"),
        browser_page_id: Some("gemini-app:9201".to_string()),
        last_round: "R1".to_string(),
        updated_at_epoch_secs: 100,
        archived: false,
        archive_action: None,
        in_progress: in_prog,
        last_round_succeeded: !in_prog,
        baseline_count: 1,
        baseline_last_text: String::new(),
        tier: Some("standard".to_string()),
        bundle_path: None,
        last_mode: Some("Tasks".to_string()),
        safari_app_url: None,
        safari_account: None,
    };
    let make_meta = |tok: &str, phase: HandoffPhase| HandoffStateMeta {
        turn_token: tok.to_string(),
        phase,
        mount_root: ws.clone(),
        inbox_dir: inbox.clone(),
        turn_dir_name: "turn-1".to_string(),
        baseline_turns: Some(1),
        driver: "gemini-app".to_string(),
        window_id: Some("9201".to_string()),
        snapshot_truncated: false,
    };

    // 4b) Read-only pre-screen sees ReclaimableStale WITHOUT touching disk;
    // then another caller grabs the lock and reserves slot -> locked reclaim does NOT clear it!
    {
        let lock = BrowserLockGuard::acquire(&st_dir, Duration::from_secs(5)).unwrap();
        reserve_gemini_app_slot_lease_locked(
            &lock,
            &st_dir,
            "foo",
            "foo-1",
            PendingProjectTurn {
                task: "T-OLD".to_string(),
                round: "R1".to_string(),
                thread_tag: "[Review:foo:T-OLD]".to_string(),
                turn_marker: "[Turn:T-OLD:R1]".to_string(),
                baseline_count: 1,
                submitted_at_epoch_secs: 100,
            },
            "TOK-OLD",
            "gemini-app:9201",
        )
        .unwrap();
        // Write terminal state for T-OLD
        write_session_state_with_handoff(
            &state_file_path(&st_dir, "foo", "T-OLD"),
            &make_state("foo", "T-OLD", "foo-1", false),
            Some("Carbon"),
            HandoffMetaAction::Set(make_meta("TOK-OLD", HandoffPhase::Completed)),
        )
        .unwrap();
        drop(lock);

        let lease_file = st_dir.join("@gemini-slot--foo-1.project-thread.json");
        let before_raw = fs::read_to_string(&lease_file).unwrap();
        let obs = inspect_slot_lease_readonly(&st_dir, "foo", "foo-1", "T-CALLER").unwrap();
        assert!(
            matches!(obs, SlotLeaseObservation::ReclaimableStale { .. }),
            "expected ReclaimableStale, got {obs:?}"
        );
        assert_eq!(
            fs::read_to_string(&lease_file).unwrap(),
            before_raw,
            "inspect_slot_lease_readonly MUST NOT mutate disk"
        );

        // Interleaving: T-RACE acquires lock and actively reserves foo-1!
        let lock2 = BrowserLockGuard::acquire(&st_dir, Duration::from_secs(5)).unwrap();
        reserve_gemini_app_slot_lease_locked(
            &lock2,
            &st_dir,
            "foo",
            "foo-1",
            PendingProjectTurn {
                task: "T-RACE".to_string(),
                round: "R1".to_string(),
                thread_tag: "[Review:foo:T-RACE]".to_string(),
                turn_marker: "[Turn:T-RACE:R1]".to_string(),
                baseline_count: 1,
                submitted_at_epoch_secs: 101,
            },
            "TOK-RACE",
            "gemini-app:9201",
        )
        .unwrap();
        write_session_state_with_handoff(
            &state_file_path(&st_dir, "foo", "T-RACE"),
            &make_state("foo", "T-RACE", "foo-1", true),
            Some("Carbon"),
            HandoffMetaAction::Set(make_meta("TOK-RACE", HandoffPhase::SubmittedWaiting)),
        )
        .unwrap();
        drop(lock2);

        // Now T-CALLER acquires lock and calls reclaim -> MUST see T-RACE BusyRunning and NOT clear it!
        let lock3 = BrowserLockGuard::acquire(&st_dir, Duration::from_secs(5)).unwrap();
        let status =
            reclaim_and_classify_slot_lease_locked(&lock3, &st_dir, "foo", "foo-1", "T-CALLER")
                .unwrap();
        assert_eq!(
            status,
            SlotLeaseStatus::BusyRunning {
                holder_project: "foo".to_string(),
                holder_task: "T-RACE".to_string(),
                holder_round: "R1".to_string(),
            }
        );

        // Now finish T-RACE (terminal R1) -> reclaim clears pending_turn BUT preserves reserved_task=T-RACE!
        write_session_state_with_handoff(
            &state_file_path(&st_dir, "foo", "T-RACE"),
            &make_state("foo", "T-RACE", "foo-1", false),
            Some("Carbon"),
            HandoffMetaAction::Set(make_meta("TOK-RACE", HandoffPhase::Completed)),
        )
        .unwrap();
        let after_reclaim =
            reclaim_and_classify_slot_lease_locked(&lock3, &st_dir, "foo", "foo-1", "T-CALLER")
                .unwrap();
        assert_eq!(
            after_reclaim,
            SlotLeaseStatus::ReservedByOtherTicket {
                holder_project: "foo".to_string(),
                holder_task: "T-RACE".to_string(),
            },
            "reclaiming stale pending_turn must preserve reserved_task"
        );
        let disk_after: Value =
            serde_json::from_str(&fs::read_to_string(&lease_file).unwrap()).unwrap();
        assert!(disk_after["pending_turn"].is_null());
        assert_eq!(disk_after["reserved_task"].as_str(), Some("T-RACE"));
        drop(lock3);

        // 4c) Bidirectional collision: standalone project `foo-1` inspecting its own single session
        // `foo-1` MUST see ReservedByOtherTicket held by `foo/T-RACE`!
        let obs_standalone =
            inspect_slot_lease_readonly(&st_dir, "foo-1", "foo-1", "SINGLE-T").unwrap();
        assert_eq!(
            obs_standalone,
            SlotLeaseObservation::ReservedByOtherTicket {
                holder_project: "foo".to_string(),
                holder_task: "T-RACE".to_string(),
            }
        );

        // Reverse direction: clear foo's reservation, then standalone `foo-1` holds `foo-1.project-thread.json` ->
        // project `foo` inspecting slot `foo-1` MUST see BusyRunning held by `foo-1/SINGLE-ACTIVE`!
        let _ = ar_route::project_lease::release_ticket_slot_reservation(
            &st_dir, "foo", "T-RACE", true,
        )
        .unwrap();
        let lock4 = BrowserLockGuard::acquire(&st_dir, Duration::from_secs(5)).unwrap();
        reserve_gemini_app_slot_lease_locked(
            &lock4,
            &st_dir,
            "foo-1",
            "foo-1",
            PendingProjectTurn {
                task: "SINGLE-ACTIVE".to_string(),
                round: "R1".to_string(),
                thread_tag: "[Review:foo-1:SINGLE-ACTIVE]".to_string(),
                turn_marker: "[Turn:SINGLE-ACTIVE:R1]".to_string(),
                baseline_count: 1,
                submitted_at_epoch_secs: 102,
            },
            "TOK-SINGLE",
            "gemini-app:9201",
        )
        .unwrap();
        write_session_state_with_handoff(
            &state_file_path(&st_dir, "foo-1", "SINGLE-ACTIVE"),
            &make_state("foo-1", "SINGLE-ACTIVE", "foo-1", true),
            Some("Carbon"),
            HandoffMetaAction::Set(make_meta("TOK-SINGLE", HandoffPhase::SubmittedWaiting)),
        )
        .unwrap();
        drop(lock4);

        let obs_foo = inspect_slot_lease_readonly(&st_dir, "foo", "foo-1", "T-NEW").unwrap();
        assert_eq!(
            obs_foo,
            SlotLeaseObservation::BusyRunning {
                holder_project: "foo-1".to_string(),
                holder_task: "SINGLE-ACTIVE".to_string(),
                holder_round: "R1".to_string(),
            }
        );

        // 4d) Missing holder state file -> conservatively BusyRunning!
        fs::remove_file(state_file_path(&st_dir, "foo-1", "SINGLE-ACTIVE")).unwrap();
        let obs_missing = inspect_slot_lease_readonly(&st_dir, "foo", "foo-1", "T-NEW").unwrap();
        assert!(matches!(
            obs_missing,
            SlotLeaseObservation::BusyRunning { .. }
        ));

        // 4e) Lease with pending_turn_token whose state file lacks handoff_v1 -> WEB_STATE_CORRUPT!
        write_session_state_with_handoff(
            &state_file_path(&st_dir, "foo-1", "SINGLE-ACTIVE"),
            &make_state("foo-1", "SINGLE-ACTIVE", "foo-1", false),
            Some("Carbon"),
            HandoffMetaAction::Clear,
        )
        .unwrap();
        let err_no_hm = inspect_slot_lease_readonly(&st_dir, "foo", "foo-1", "T-NEW").unwrap_err();
        assert_eq!(err_no_hm.code, "WEB_STATE_CORRUPT");

        // 4f) Corrupt JSON in lease file -> WEB_STATE_CORRUPT (exit 4 via driver)!
        fs::write(&lease_file, "{not-valid-json").unwrap();
        let err_corrupt =
            inspect_slot_lease_readonly(&st_dir, "foo", "foo-1", "T-NEW").unwrap_err();
        assert_eq!(err_corrupt.code, "WEB_STATE_CORRUPT");
    }

    // 4g) End-to-end R2 with cross-project session_url -> exit 4 WEB_STATE_CORRUPT (never downgrades)
    let st_dir2 = tmp.join("state2");
    fs::create_dir_all(&st_dir2).unwrap();
    write_fake_pool_orca(&fake_orca, &st_dir2);
    fs::write(
        st_dir2.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&default_three_slots("foo")).unwrap(),
    )
    .unwrap();
    write_session_state_with_handoff(
        &state_file_path(&st_dir2, "foo", "BAD-R2"),
        &make_state("foo", "BAD-R2", "other-project-1", false),
        Some("Carbon"),
        HandoffMetaAction::Set(make_meta("TOK-BAD", HandoffPhase::Completed)),
    )
    .unwrap();
    let cfg = make_pool_web_cfg(&tmp, &st_dir2, &fake_orca, 10, 40);
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        ..Default::default()
    };
    let fail_corrupt = run_web_review_with_overrides(
        &cfg,
        &WebReviewRequest {
            repo,
            source: DiffSource::WorkingTree,
            project: "foo".to_string(),
            task: "BAD-R2".to_string(),
            round: "R2".to_string(),
            tier_override: Some(ReviewTier::Standard),
            contract_file: None,
            force_web: true,
            allow_local_fallback: true,
        },
        &ov,
    )
    .unwrap_err();
    assert_eq!(fail_corrupt.exit_code, 4);
    assert_eq!(
        fail_corrupt.error_code.as_deref(),
        Some("WEB_STATE_CORRUPT")
    );

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 5b: Zero-power kqueue wakeup (local_safety_net_interval = 10s) on
// background `web-release` and background R2 auto-release (< 600ms, zero
// `.orca-browser.lock` self-wakeup spin) + CLI `--slot-wait-timeout-secs 0`
// ============================================================================

#[test]
fn group5b_kqueue_instant_wakeup_on_web_release_and_r2_completion_without_lock_spin() {
    use ar_route::gemini_app_pool::GeminiAppPoolOptions;
    use ar_route::project_lease::release_ticket_slot_reservation;
    use ar_route::web_gemini::run_web_review_with_overrides_and_pool_options;

    let tmp = make_temp_dir("g5b");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    init_test_repo(&repo);

    let fake_orca = tmp.join("fake-orca");
    write_fake_pool_orca(&fake_orca, &st_dir);
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&default_three_slots("mochan-skills")).unwrap(),
    )
    .unwrap();

    let cfg = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 20, 40);
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        ..Default::default()
    };
    let make_req = |task: &str, round: &str| WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: task.to_string(),
        round: round.to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    };

    // Fill all 3 slots with R1 reservations (T1 -> -1, T2 -> -2, T3 -> -3)
    for (task, expected_slot) in [
        ("Q-T1", "gemini-app://thread/mochan-skills-1"),
        ("Q-T2", "gemini-app://thread/mochan-skills-2"),
        ("Q-T3", "gemini-app://thread/mochan-skills-3"),
    ] {
        let out = run_web_review_with_overrides(&cfg, &make_req(task, "R1"), &ov).unwrap();
        assert_eq!(out.session_url.as_deref(), Some(expected_slot));
    }

    // 1) Verify CLI `--slot-wait-timeout-secs 0` lists all 3 occupying ticket IDs and exits 4
    let cfg_path = tmp.join("config.local.json");
    write_config_file(&cfg_path, &st_dir, &fake_orca, &ws, &inbox, Some(60), 20);
    let bin = env!("CARGO_BIN_EXE_ar-route");
    let zero_out = Command::new(bin)
        .args([
            "web-review",
            "-C",
            repo.to_str().unwrap(),
            "--project",
            "mochan-skills",
            "--task",
            "Q-ZERO",
            "--round",
            "R1",
            "--force-web",
            "--slot-wait-timeout-secs",
            "0",
            "--config",
            cfg_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run ar-route web-review --slot-wait-timeout-secs 0");
    assert_eq!(zero_out.status.code(), Some(4));
    let zero_json: Value = serde_json::from_slice(&zero_out.stdout).expect("parse json stdout");
    assert_eq!(
        zero_json["error_code"].as_str(),
        Some("WEB_PROJECT_THREAD_BUSY")
    );
    let zero_msg = zero_json["message"].as_str().unwrap_or("");
    assert!(
        zero_msg.contains("Q-T1") && zero_msg.contains("Q-T2") && zero_msg.contains("Q-T3"),
        "zero-wait BUSY must list all 3 tickets, got: {zero_msg}"
    );

    // 2) Queue Q-WAKE1 with local_safety_net_interval = 10s; background thread calls
    // `web-release` for Q-T2 at 150ms -> must wake via kqueue and acquire slot -2 in < 600ms!
    let pre_calls: u64 = serde_json::from_str::<Value>(
        &fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap(),
    )
    .unwrap()["get_app_state_calls"]
        .as_u64()
        .unwrap_or(0);

    let st_bg = st_dir.clone();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        let rel = release_ticket_slot_reservation(&st_bg, "mochan-skills", "Q-T2", false).unwrap();
        assert_eq!(rel, vec!["mochan-skills-2".to_string()]);
    });

    let t0 = Instant::now();
    let out_w1 = run_web_review_with_overrides_and_pool_options(
        &cfg,
        &make_req("Q-WAKE1", "R1"),
        &ov,
        GeminiAppPoolOptions {
            slot_wait_timeout: Some(Duration::from_secs(10)),
            local_safety_net_interval: Some(Duration::from_secs(10)),
        },
    )
    .expect("queued waiter must wake immediately on web-release");
    let elapsed_w1 = t0.elapsed();
    releaser.join().unwrap();

    assert_eq!(
        out_w1.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-2")
    );
    assert!(
        elapsed_w1 < Duration::from_millis(900),
        "kqueue wakeup on web-release must complete well before 10s safety net, elapsed={elapsed_w1:?}"
    );
    let post_calls: u64 = serde_json::from_str::<Value>(
        &fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap(),
    )
    .unwrap()["get_app_state_calls"]
        .as_u64()
        .unwrap_or(0);
    // Initial check (1) + post-wakeup acquire & submit (<= 5) -> strictly proves no `.orca-browser.lock` spin!
    assert!(
        post_calls.saturating_sub(pre_calls) <= 8,
        "unexpected get-app-state spin during wait: delta={}",
        post_calls.saturating_sub(pre_calls)
    );

    // 3) All 3 slots full again (Q-T1 on -1, Q-WAKE1 on -2, Q-T3 on -3).
    // Queue Q-WAKE2 with local_safety_net_interval = 10s; background thread runs Q-T3 R2 at 150ms
    // (auto-releasing slot -3 upon R2 completion!) -> Q-WAKE2 wakes via kqueue and acquires -3!
    let cfg_bg = cfg.clone();
    let ov_bg = ov.clone();
    let req_r2 = make_req("Q-T3", "R2");
    let r2_finisher = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        let out_r2 = run_web_review_with_overrides(&cfg_bg, &req_r2, &ov_bg).unwrap();
        assert_eq!(
            out_r2.session_url.as_deref(),
            Some("gemini-app://thread/mochan-skills-3")
        );
    });

    let t1 = Instant::now();
    let out_w2 = run_web_review_with_overrides_and_pool_options(
        &cfg,
        &make_req("Q-WAKE2", "R1"),
        &ov,
        GeminiAppPoolOptions {
            slot_wait_timeout: Some(Duration::from_secs(10)),
            local_safety_net_interval: Some(Duration::from_secs(10)),
        },
    )
    .expect("queued waiter must wake immediately when Q-T3 R2 auto-releases slot -3");
    let elapsed_w2 = t1.elapsed();
    r2_finisher.join().unwrap();

    assert_eq!(
        out_w2.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-3")
    );
    assert!(
        elapsed_w2 < Duration::from_millis(1200),
        "kqueue wakeup on R2 auto-release must complete well before 10s safety net, elapsed={elapsed_w2:?}"
    );

    // 4) Verify `web-release` CLI binary JSON output schema directly
    let rel_out = Command::new(bin)
        .args([
            "web-release",
            "--project",
            "mochan-skills",
            "--task",
            "Q-WAKE2",
            "--config",
            cfg_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run ar-route web-release");
    assert_eq!(rel_out.status.code(), Some(0));
    let rel_json: Value = serde_json::from_slice(&rel_out.stdout).expect("parse web-release json");
    assert_eq!(rel_json["mode"].as_str(), Some("web_slot_released"));
    assert_eq!(rel_json["already_free"].as_bool(), Some(false));
    assert_eq!(rel_json["released_slots"], json!(["mochan-skills-3"]));

    let rel_out2 = Command::new(bin)
        .args([
            "web-release",
            "--project",
            "mochan-skills",
            "--task",
            "Q-WAKE2",
            "--config",
            cfg_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run idempotent ar-route web-release");
    assert_eq!(rel_out2.status.code(), Some(0));
    let rel_json2: Value =
        serde_json::from_slice(&rel_out2.stdout).expect("parse second web-release json");
    assert_eq!(rel_json2["already_free"].as_bool(), Some(true));
    assert_eq!(rel_json2["released_slots"], json!([]));

    // 5) Validate out-of-range `--slot-wait-timeout-secs 7201` rejected with exit code 2
    let bad_arg = Command::new(bin)
        .args([
            "web-review",
            "-C",
            repo.to_str().unwrap(),
            "--project",
            "mochan-skills",
            "--task",
            "Q-BAD",
            "--slot-wait-timeout-secs",
            "7201",
            "--config",
            cfg_path.to_str().unwrap(),
        ])
        .output()
        .expect("run bad slot-wait-timeout-secs");
    assert_eq!(bad_arg.status.code(), Some(2));

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 6: Same-round rerun does not falsely reuse prior completed token,
// while a genuinely new concurrent completion during queue wait IS reused
// ============================================================================

#[test]
fn group6_concurrent_completion_reuse_and_initial_token_rerun_safety() {
    use ar_route::gemini_app_pool::GeminiAppPoolOptions;
    use ar_route::web_gemini::run_web_review_with_overrides_and_pool_options;
    use ar_route::web_state::{SessionState, write_session_state_with_handoff};
    use ar_route::web_state_handoff::{
        HandoffMetaAction, HandoffPhase, HandoffStateMeta, read_handoff_meta_strict,
    };

    let tmp = make_temp_dir("g6");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    init_test_repo(&repo);

    let fake_orca = tmp.join("fake-orca");
    write_fake_pool_orca(&fake_orca, &st_dir);
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&default_three_slots("mochan-skills")).unwrap(),
    )
    .unwrap();

    let cfg = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 20, 40);
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        ..Default::default()
    };
    let make_req = |task: &str| WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: task.to_string(),
        round: "R1".to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    };

    // 6a) Task A completes R1 -> rerun R1 must produce a NEW turn token (never stale reuse)
    let _ = run_web_review_with_overrides(&cfg, &make_req("G6-A"), &ov).unwrap();
    let spath_a = state_file_path(&st_dir, "mochan-skills", "G6-A");
    let tok1 = read_handoff_meta_strict(&spath_a)
        .unwrap()
        .unwrap()
        .turn_token;

    let _ = run_web_review_with_overrides(&cfg, &make_req("G6-A"), &ov).unwrap();
    let tok2 = read_handoff_meta_strict(&spath_a)
        .unwrap()
        .unwrap()
        .turn_token;
    assert_ne!(
        tok1, tok2,
        "explicit R1 rerun must submit a fresh turn instead of reusing prior completed report"
    );

    // 6b) Fill slots -2 and -3 so all 3 slots are reserved; queue G6-CONC, and while queued,
    // simulate a concurrent worker completing G6-CONC R1 with a brand-new token!
    let _ = run_web_review_with_overrides(&cfg, &make_req("G6-B"), &ov).unwrap();
    let _ = run_web_review_with_overrides(&cfg, &make_req("G6-C"), &ov).unwrap();
    let subs_before = serde_json::from_str::<Value>(
        &fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap(),
    )
    .unwrap()["submissions"]
        .as_array()
        .map_or(0, Vec::len);

    let st_bg = st_dir.clone();
    let ws_bg = ws.clone();
    let inbox_bg = inbox.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        let tok_new = "AR-TURN-mochan-skills-G6-CONC-R1-concurrent999";
        let report_path = st_bg.join("mochan-skills-G6-CONC-R1-gemini.md");
        fs::write(
            &report_path,
            format!(
                "<!-- {tok_new} -->\nConcurrent report.\n<<<REVIEW_JSON_START>>>\n```json\n{{\"decision\":\"PASS\",\"findings\":[]}}\n```\n<<<REVIEW_JSON_END>>>\n<!-- REVIEW_EOF -->\n"
            ),
        )
        .unwrap();
        let st = SessionState {
            project: "mochan-skills".to_string(),
            task: "G6-CONC".to_string(),
            session_url: "gemini-app://thread/mochan-skills-2".to_string(),
            thread_tag: "[Review:mochan-skills:G6-CONC]".to_string(),
            browser_page_id: Some("gemini-app:9201".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: 200,
            archived: false,
            archive_action: None,
            in_progress: false,
            last_round_succeeded: true,
            baseline_count: 2,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Tasks".to_string()),
            safari_app_url: None,
            safari_account: None,
        };
        let hm = HandoffStateMeta {
            turn_token: tok_new.to_string(),
            phase: HandoffPhase::Completed,
            mount_root: ws_bg,
            inbox_dir: inbox_bg,
            turn_dir_name: "conc-turn".to_string(),
            baseline_turns: Some(1),
            driver: "gemini-app".to_string(),
            window_id: Some("9201".to_string()),
            snapshot_truncated: false,
        };
        write_session_state_with_handoff(
            &state_file_path(&st_bg, "mochan-skills", "G6-CONC"),
            &st,
            Some("Carbon"),
            HandoffMetaAction::Set(hm),
        )
        .unwrap();
    });

    let out_conc = run_web_review_with_overrides_and_pool_options(
        &cfg,
        &make_req("G6-CONC"),
        &ov,
        GeminiAppPoolOptions {
            slot_wait_timeout: Some(Duration::from_secs(10)),
            local_safety_net_interval: Some(Duration::from_secs(10)),
        },
    )
    .expect("queued caller must reuse newly completed concurrent R1 report");
    writer.join().unwrap();

    assert_eq!(out_conc.mode, WebReviewMode::WebCompleted);
    assert_eq!(out_conc.review_decision.as_deref(), Some("PASS"));
    let subs_after = serde_json::from_str::<Value>(
        &fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap(),
    )
    .unwrap()["submissions"]
        .as_array()
        .map_or(0, Vec::len);
    assert_eq!(
        subs_before, subs_after,
        "reusing concurrent completion must NOT submit a duplicate turn"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn group6_slow_probe_window_concurrent_completion_retries_immediately() {
    use ar_route::gemini_app_pool::GeminiAppPoolOptions;
    use ar_route::web_gemini::run_web_review_with_overrides_and_pool_options;
    use ar_route::web_state::{SessionState, write_session_state_with_handoff};
    use ar_route::web_state_handoff::{HandoffMetaAction, HandoffPhase, HandoffStateMeta};

    let tmp = make_temp_dir("g6-slow-race");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    init_test_repo(&repo);

    let fake_orca = tmp.join("fake-orca");
    write_fake_pool_orca(&fake_orca, &st_dir);
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&default_three_slots("mochan-skills")).unwrap(),
    )
    .unwrap();

    let cfg = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 20, 40);
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        ..Default::default()
    };
    let make_req = |task: &str| WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: task.to_string(),
        round: "R1".to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    };

    // Reserve all 3 slots so G6-SLOW-RACE must evaluate busy and prepare to wait
    for task in ["G6-SLOW-A", "G6-SLOW-B", "G6-SLOW-C"] {
        run_web_review_with_overrides(&cfg, &make_req(task), &ov).unwrap();
    }

    let marker_path = tmp.join("g6_get_app_state_started");
    let mut pool_st: Value =
        serde_json::from_str(&fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap())
            .unwrap();
    let subs_before = pool_st["submissions"].as_array().map_or(0, Vec::len);
    pool_st["get_app_state_delay_ms"] = json!(200);
    pool_st["get_app_state_started_marker"] = json!(marker_path.to_string_lossy().to_string());
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&pool_st).unwrap(),
    )
    .unwrap();

    // Wait until fake-orca enters the 200ms get-app-state window (strictly after initial spath read
    // and strictly before watcher mount / fp_before), then sleep 80ms and write Completed state.
    let st_bg = st_dir.clone();
    let ws_bg = ws.clone();
    let inbox_bg = inbox.clone();
    let marker_bg = marker_path.clone();
    let writer = std::thread::spawn(move || {
        let wait_limit = Instant::now() + Duration::from_secs(5);
        while !marker_bg.exists() {
            assert!(
                Instant::now() < wait_limit,
                "timed out waiting for fake-orca get-app-state to start"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(80));
        let tok_new = "AR-TURN-mochan-skills-G6-SLOW-RACE-R1-race777";
        let report_path = st_bg.join("mochan-skills-G6-SLOW-RACE-R1-gemini.md");
        fs::write(
            &report_path,
            format!(
                "<!-- {tok_new} -->\nConcurrent report during slow probe.\n<<<REVIEW_JSON_START>>>\n```json\n{{\"decision\":\"PASS\",\"findings\":[]}}\n```\n<<<REVIEW_JSON_END>>>\n<!-- REVIEW_EOF -->\n"
            ),
        )
        .unwrap();
        let st = SessionState {
            project: "mochan-skills".to_string(),
            task: "G6-SLOW-RACE".to_string(),
            session_url: "gemini-app://thread/mochan-skills-2".to_string(),
            thread_tag: "[Review:mochan-skills:G6-SLOW-RACE]".to_string(),
            browser_page_id: Some("gemini-app:9201".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: 201,
            archived: false,
            archive_action: None,
            in_progress: false,
            last_round_succeeded: true,
            baseline_count: 2,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Tasks".to_string()),
            safari_app_url: None,
            safari_account: None,
        };
        let hm = HandoffStateMeta {
            turn_token: tok_new.to_string(),
            phase: HandoffPhase::Completed,
            mount_root: ws_bg,
            inbox_dir: inbox_bg,
            turn_dir_name: "slow-race-turn".to_string(),
            baseline_turns: Some(1),
            driver: "gemini-app".to_string(),
            window_id: Some("9201".to_string()),
            snapshot_truncated: false,
        };
        write_session_state_with_handoff(
            &state_file_path(&st_bg, "mochan-skills", "G6-SLOW-RACE"),
            &st,
            Some("Carbon"),
            HandoffMetaAction::Set(hm),
        )
        .unwrap();
    });

    let t0 = Instant::now();
    let out = run_web_review_with_overrides_and_pool_options(
        &cfg,
        &make_req("G6-SLOW-RACE"),
        &ov,
        GeminiAppPoolOptions {
            slot_wait_timeout: Some(Duration::from_secs(10)),
            local_safety_net_interval: Some(Duration::from_secs(10)),
        },
    )
    .expect("concurrent completion written during slow get-app-state must retry immediately and reuse PASS");
    let elapsed = t0.elapsed();
    writer.join().unwrap();

    assert_eq!(out.mode, WebReviewMode::WebCompleted);
    assert_eq!(out.review_decision.as_deref(), Some("PASS"));
    assert!(
        elapsed < Duration::from_millis(1500),
        "must wake via RetryImmediately in < 1.5s without waiting for 10s safety net, elapsed={elapsed:?}"
    );
    let subs_after = serde_json::from_str::<Value>(
        &fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap(),
    )
    .unwrap()["submissions"]
        .as_array()
        .map_or(0, Vec::len);
    assert_eq!(
        subs_before, subs_after,
        "reusing concurrent completion during slow probe must NOT submit a duplicate turn"
    );

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// R1 Fix F1: Force release closes in-flight state + cleans turn_dir + allows
// new ticket to acquire slot; project-scoped filtering isolates unrelated /
// `--project foo-1` files; stale pending cleanup & unsuffixed routing safety
// ============================================================================

#[test]
fn r1fix_f1_force_release_recovery_isolation_and_unsuffixed_cleanup() {
    use ar_route::orca_exec::BrowserLockGuard;
    use ar_route::project_lease::{
        release_ticket_slot_reservation, reserve_gemini_app_slot_lease_locked,
    };
    use ar_route::project_thread::{
        PendingProjectTurn, ProjectThreadRecord, read_project_thread, write_project_thread,
    };
    use ar_route::web_state::{SessionState, write_session_state_with_handoff};
    use ar_route::web_state_handoff::{
        HandoffMetaAction, HandoffPhase, HandoffStateMeta, read_handoff_meta_strict,
    };

    let tmp = make_temp_dir("r1fix-f1");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    init_test_repo(&repo);

    let fake_orca = tmp.join("fake-orca");
    write_fake_pool_orca(&fake_orca, &st_dir);
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&default_three_slots("mochan-skills")).unwrap(),
    )
    .unwrap();

    let cfg = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 10, 40);
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        ..Default::default()
    };
    let make_req = |task: &str| WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: task.to_string(),
        round: "R1".to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    };

    // Reserve -1 (CHX-201) and -2 (CHX-202)
    assert_eq!(
        run_web_review_with_overrides(&cfg, &make_req("CHX-201"), &ov)
            .unwrap()
            .session_url
            .as_deref(),
        Some("gemini-app://thread/mochan-skills-1")
    );
    assert_eq!(
        run_web_review_with_overrides(&cfg, &make_req("CHX-202"), &ov)
            .unwrap()
            .session_url
            .as_deref(),
        Some("gemini-app://thread/mochan-skills-2")
    );

    // Seed CHX-203 stuck in SubmittedWaiting on -3 with an existing turn_dir (UI is Ready)
    let stuck_turn_dir = inbox.join("mochan-skills-CHX-203-R1-stuck");
    fs::create_dir_all(&stuck_turn_dir).unwrap();
    let spath_203 = state_file_path(&st_dir, "mochan-skills", "CHX-203");
    let st_203 = SessionState {
        project: "mochan-skills".to_string(),
        task: "CHX-203".to_string(),
        session_url: "gemini-app://thread/mochan-skills-3".to_string(),
        thread_tag: "[Review:mochan-skills:CHX-203]".to_string(),
        browser_page_id: Some("gemini-app:9201".to_string()),
        last_round: "R1".to_string(),
        updated_at_epoch_secs: 100,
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
    let hm_203 = HandoffStateMeta {
        turn_token: "AR-TURN-mochan-skills-CHX-203-R1-deadbeef".to_string(),
        phase: HandoffPhase::SubmittedWaiting,
        mount_root: ws.clone(),
        inbox_dir: inbox.clone(),
        turn_dir_name: "mochan-skills-CHX-203-R1-stuck".to_string(),
        baseline_turns: Some(1),
        driver: "gemini-app".to_string(),
        window_id: Some("9201".to_string()),
        snapshot_truncated: false,
    };
    write_session_state_with_handoff(
        &spath_203,
        &st_203,
        Some("Carbon"),
        HandoffMetaAction::Set(hm_203),
    )
    .unwrap();
    {
        let lock = BrowserLockGuard::acquire(&st_dir, Duration::from_secs(5)).unwrap();
        reserve_gemini_app_slot_lease_locked(
            &lock,
            &st_dir,
            "mochan-skills",
            "mochan-skills-3",
            PendingProjectTurn {
                task: "CHX-203".to_string(),
                round: "R1".to_string(),
                thread_tag: "[Review:mochan-skills:CHX-203]".to_string(),
                turn_marker: "[Turn:CHX-203:R1]".to_string(),
                baseline_count: 1,
                submitted_at_epoch_secs: 100,
            },
            "AR-TURN-mochan-skills-CHX-203-R1-deadbeef",
            "gemini-app:9201",
        )
        .unwrap();
    }

    // Plant corrupt unrelated slot files AND `@gemini-slot--foo-1` (belongs to `foo`, NOT `foo-1`)
    fs::write(
        st_dir.join("@gemini-slot--unrelated-repo-1.project-thread.json"),
        "{corrupt-json",
    )
    .unwrap();
    fs::write(
        st_dir.join("@gemini-slot--foo-1.project-thread.json"),
        "{corrupt-foo-slot",
    )
    .unwrap();

    // `web-release --project foo-1` MUST ignore `@gemini-slot--foo-1.project-thread.json`
    let rel_foo1 = release_ticket_slot_reservation(&st_dir, "foo-1", "ANY-T", false)
        .expect("foo-1 must not touch foo's @gemini-slot--foo-1 file");
    assert!(rel_foo1.is_empty());

    // Force-release CHX-203 MUST succeed (ignoring unrelated corrupt files), close state,
    // remove turn_dir, and free slot -3 for CHX-206!
    let rel_203 = release_ticket_slot_reservation(&st_dir, "mochan-skills", "CHX-203", true)
        .expect("force release CHX-203 must succeed despite unrelated corrupt files");
    assert_eq!(rel_203, vec!["mochan-skills-3".to_string()]);
    let st_after = read_session_state(&spath_203).unwrap();
    assert!(
        !st_after.in_progress && !st_after.last_round_succeeded,
        "force release must close CHX-203.state.json"
    );
    assert_eq!(
        read_handoff_meta_strict(&spath_203).unwrap().unwrap().phase,
        HandoffPhase::FailedClosed
    );
    assert!(
        !stuck_turn_dir.exists(),
        "force release must clean up stuck turn_dir"
    );

    // New ticket CHX-206 immediately acquires -3 and completes!
    let out_206 = run_web_review_with_overrides(&cfg, &make_req("CHX-206"), &ov)
        .expect("CHX-206 must immediately acquire force-released slot -3");
    assert_eq!(
        out_206.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-3")
    );

    // Clean stale pending_turn under force=false AND protect other ticket's reservation under force=true
    let s1_path = st_dir.join("@gemini-slot--mochan-skills-1.project-thread.json");
    let mut s1_val: Value = serde_json::from_str(&fs::read_to_string(&s1_path).unwrap()).unwrap();
    s1_val["pending_turn"] = json!({
        "task": "CHX-201",
        "round": "R1",
        "thread_tag": "[Review:mochan-skills:CHX-201]",
        "turn_marker": "[Turn:CHX-201:R1]",
        "baseline_count": 1,
        "submitted_at_epoch_secs": 100
    });
    s1_val["pending_project"] = json!("mochan-skills");
    fs::write(&s1_path, serde_json::to_string_pretty(&s1_val).unwrap()).unwrap();
    let rel_201 = release_ticket_slot_reservation(&st_dir, "mochan-skills", "CHX-201", false)
        .expect("non-force release must clean stale pending_turn of finished CHX-201");
    assert_eq!(rel_201, vec!["mochan-skills-1".to_string()]);
    let s1_clean: Value = serde_json::from_str(&fs::read_to_string(&s1_path).unwrap()).unwrap();
    assert!(s1_clean["pending_turn"].is_null());
    assert!(s1_clean["reserved_task"].is_null());

    // `!res_match && pending_match` under force=true MUST clear pending_turn without wiping CHX-202 reservation
    let s2_path = st_dir.join("@gemini-slot--mochan-skills-2.project-thread.json");
    let mut s2_val: Value = serde_json::from_str(&fs::read_to_string(&s2_path).unwrap()).unwrap();
    s2_val["pending_turn"] = json!({
        "task": "GHOST-T",
        "round": "R1",
        "thread_tag": "[Review:mochan-skills:GHOST-T]",
        "turn_marker": "[Turn:GHOST-T:R1]",
        "baseline_count": 1,
        "submitted_at_epoch_secs": 100
    });
    s2_val["pending_project"] = json!("mochan-skills");
    fs::write(&s2_path, serde_json::to_string_pretty(&s2_val).unwrap()).unwrap();
    let _ = release_ticket_slot_reservation(&st_dir, "mochan-skills", "GHOST-T", true).unwrap();
    let s2_after: Value = serde_json::from_str(&fs::read_to_string(&s2_path).unwrap()).unwrap();
    assert!(s2_after["pending_turn"].is_null());
    assert_eq!(
        s2_after["reserved_task"].as_str(),
        Some("CHX-202"),
        "force releasing GHOST-T pending_turn must preserve CHX-202 reservation"
    );

    // Un-suffixed `<project>.project-thread.json` with missing `.state.json`: force=true clears
    // pending_turn while preserving Safari web routing fields!
    write_project_thread(
        &st_dir,
        &ProjectThreadRecord {
            project: "mochan-skills".to_string(),
            session_url: "https://gemini.google.com/u/1/app/abc123".to_string(),
            browser_page_id: Some("safari:77".to_string()),
            mode: "Tasks".to_string(),
            pinned_title: "mochan-skills".to_string(),
            known_turn_count: 5,
            safari_app_url: "https://gemini.google.com/u/1/app".to_string(),
            safari_account: Some("acct-1".to_string()),
            pending_turn: Some(PendingProjectTurn {
                task: "ORPHAN-T".to_string(),
                round: "R1".to_string(),
                thread_tag: "[Review:mochan-skills:ORPHAN-T]".to_string(),
                turn_marker: "[Turn:ORPHAN-T:R1]".to_string(),
                baseline_count: 5,
                submitted_at_epoch_secs: 100,
            }),
            updated_at_epoch_secs: 100,
        },
    )
    .unwrap();
    let _ = release_ticket_slot_reservation(&st_dir, "mochan-skills", "ORPHAN-T", true).unwrap();
    let unsuf = read_project_thread(&st_dir, "mochan-skills")
        .unwrap()
        .unwrap();
    assert!(unsuf.pending_turn.is_none());
    assert_eq!(
        unsuf.session_url,
        "https://gemini.google.com/u/1/app/abc123"
    );
    assert_eq!(unsuf.safari_app_url, "https://gemini.google.com/u/1/app");

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// R1 Fix F2 + F6: Prod 60s/30s safety net (zero 5s poll), 200ms diag coalesce
// without delaying disk release, post-deadline lock acquisition zero submit,
// and UI InProgress + corrupt lease JSON -> WEB_STATE_CORRUPT
// ============================================================================

#[test]
fn r1fix_f2_prod_safety_net_diag_coalesce_deadline_guard_and_f6_corrupt_ui_busy() {
    use ar_route::gemini_app_pool::GeminiAppPoolOptions;
    use ar_route::orca_exec::BrowserLockGuard;
    use ar_route::project_lease::release_ticket_slot_reservation;
    use ar_route::web_gemini::run_web_review_with_overrides_and_pool_options;

    let tmp = make_temp_dir("r1fix-f2-f6");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    let logs = tmp.join("logs");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    fs::create_dir_all(&logs).unwrap();
    fs::write(logs.join("diagnostic-1.log"), "init\n").unwrap();
    init_test_repo(&repo);

    let fake_orca = tmp.join("fake-orca");
    write_fake_pool_orca(&fake_orca, &st_dir);
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&default_three_slots("mochan-skills")).unwrap(),
    )
    .unwrap();

    let cfg_fast = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 20, 40);
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        gemini_app_log_dir_override: Some(logs.clone()),
        ..Default::default()
    };
    let make_req = |task: &str| WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: task.to_string(),
        round: "R1".to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    };

    for t in ["F2-T1", "F2-T2", "F2-T3"] {
        run_web_review_with_overrides(&cfg_fast, &make_req(t), &ov).unwrap();
    }

    // F2a) Prod mode (`poll_interval_ms = 1000`, `local_safety_net_interval = None`) queued 6s ->
    // MUST NOT trigger a 5s safety-net get-app-state probe!
    let mut st_v: Value =
        serde_json::from_str(&fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap())
            .unwrap();
    st_v["get_app_state_timestamps"] = json!([]);
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&st_v).unwrap(),
    )
    .unwrap();

    let cfg_prod = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 30, 1000);
    let err_timeout = run_web_review_with_overrides_and_pool_options(
        &cfg_prod,
        &make_req("F2-NOPOLL5S"),
        &ov,
        GeminiAppPoolOptions {
            slot_wait_timeout: Some(Duration::from_secs(6)),
            local_safety_net_interval: None,
        },
    )
    .unwrap_err();
    assert_eq!(err_timeout.exit_code, 4);
    assert_eq!(
        err_timeout.error_code.as_deref(),
        Some("WEB_PROJECT_THREAD_BUSY")
    );
    let ts_after: Vec<f64> = serde_json::from_str::<Value>(
        &fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap(),
    )
    .unwrap()["get_app_state_timestamps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_f64)
        .collect();
    assert_eq!(
        ts_after.len(),
        1,
        "prod 6s wait must only perform initial probe (no 5s poll!), timestamps={ts_after:?}"
    );

    // F2b) Prod 200ms diag coalesce: diag signal at 100ms, real web-release on -2 at 150ms (50ms later) ->
    // disk release MUST wake immediately inside coalesce window without waiting for full 200ms or spinning!
    let mut st_v2: Value =
        serde_json::from_str(&fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap())
            .unwrap();
    st_v2["get_app_state_calls"] = json!(0);
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&st_v2).unwrap(),
    )
    .unwrap();

    let diag_file = logs.join("diagnostic-1.log");
    let st_bg = st_dir.clone();
    let trigger = std::thread::spawn(move || {
        use std::io::Write;
        std::thread::sleep(Duration::from_millis(100));
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&diag_file)
            .unwrap();
        writeln!(f, "2026-12-24 [AppFlow] agentModeTask: ended").unwrap();
        f.flush().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        release_ticket_slot_reservation(&st_bg, "mochan-skills", "F2-T2", false).unwrap();
    });

    let t0 = Instant::now();
    let out_coal = run_web_review_with_overrides_and_pool_options(
        &cfg_prod,
        &make_req("F2-COALESCE"),
        &ov,
        GeminiAppPoolOptions {
            slot_wait_timeout: Some(Duration::from_secs(10)),
            local_safety_net_interval: None,
        },
    )
    .expect("disk release during 200ms diag coalesce must immediately acquire -2");
    let elapsed_coal = t0.elapsed();
    trigger.join().unwrap();
    assert_eq!(
        out_coal.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-2")
    );
    assert!(
        elapsed_coal < Duration::from_millis(1200),
        "expected fast wakeup inside coalesce window, elapsed={elapsed_coal:?}"
    );
    let calls_coal = serde_json::from_str::<Value>(
        &fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap(),
    )
    .unwrap()["get_app_state_calls"]
        .as_u64()
        .unwrap_or(0);
    // 1 initial busy + post-release acquire/submit (no extra intermediate probe from diag_signal!)
    assert!(
        calls_coal <= 5,
        "diag coalesce must prevent intermediate probe spin before disk release, calls={calls_coal}"
    );

    // F2c) Deadline expires while test thread holds BrowserLockGuard, then slot -1 is freed right before unlock ->
    // waiter MUST return WEB_PROJECT_THREAD_BUSY with ZERO Submit click and ZERO turn_dir created!
    let subs_before = serde_json::from_str::<Value>(
        &fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap(),
    )
    .unwrap()["submissions"]
        .as_array()
        .map_or(0, Vec::len);
    let st_bg2 = st_dir.clone();
    let lock_holder = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        let _guard = BrowserLockGuard::acquire(&st_bg2, Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(420));
        // Free slot -1 while holding lock right after waiter's 350ms wait_deadline expires
        let s1 = st_bg2.join("@gemini-slot--mochan-skills-1.project-thread.json");
        let mut v: Value = serde_json::from_str(&fs::read_to_string(&s1).unwrap()).unwrap();
        v["reserved_project"] = Value::Null;
        v["reserved_task"] = Value::Null;
        v["reserved_at_epoch_secs"] = Value::Null;
        fs::write(&s1, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    });
    let err_late = run_web_review_with_overrides_and_pool_options(
        &cfg_fast,
        &make_req("F2-LATE"),
        &ov,
        GeminiAppPoolOptions {
            slot_wait_timeout: Some(Duration::from_millis(350)),
            local_safety_net_interval: Some(Duration::from_millis(150)),
        },
    )
    .unwrap_err();
    lock_holder.join().unwrap();
    assert_eq!(err_late.exit_code, 4);
    assert_eq!(
        err_late.error_code.as_deref(),
        Some("WEB_PROJECT_THREAD_BUSY")
    );
    let subs_after = serde_json::from_str::<Value>(
        &fs::read_to_string(st_dir.join("fake_pool_state.json")).unwrap(),
    )
    .unwrap()["submissions"]
        .as_array()
        .map_or(0, Vec::len);
    assert_eq!(
        subs_before, subs_after,
        "expired waiter must NOT click Submit even if slot became free after deadline"
    );
    let leaked_dirs: Vec<_> = fs::read_dir(&inbox)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("F2-LATE"))
        .collect();
    assert!(
        leaked_dirs.is_empty(),
        "expired waiter must not create turn_dir"
    );

    // F6) Sidebar shows `In progress` (no approval) + corrupt lease JSON -> WEB_STATE_CORRUPT (exit 4)!
    let mut ui_busy = default_three_slots("mochan-skills");
    ui_busy["slots"][0]["badge"] = json!("In progress");
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&ui_busy).unwrap(),
    )
    .unwrap();
    fs::write(
        st_dir.join("@gemini-slot--mochan-skills-1.project-thread.json"),
        "{corrupt-slot1",
    )
    .unwrap();
    let err_f6 =
        run_web_review_with_overrides(&cfg_fast, &make_req("F6-CORRUPT"), &ov).unwrap_err();
    assert_eq!(err_f6.exit_code, 4);
    assert_eq!(err_f6.error_code.as_deref(), Some("WEB_STATE_CORRUPT"));

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// R1 Fix F3: Failed R1 -> R2 selects free slot; pre-click ORCA_EXEC_FAILED
// precise rollback (`!had_prior_reservation`); LocalFastPath 4 scenarios
// ============================================================================

#[test]
fn r1fix_f3_failed_r1_r2_reselect_preclick_rollback_and_local_fast_path() {
    use ar_route::web_state::{SessionState, write_session_state_with_handoff};
    use ar_route::web_state_handoff::{HandoffMetaAction, HandoffPhase, HandoffStateMeta};

    let tmp = make_temp_dir("r1fix-f3");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    init_test_repo(&repo);

    let fake_orca = tmp.join("fake-orca");
    write_fake_pool_orca(&fake_orca, &st_dir);
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&default_three_slots("mochan-skills")).unwrap(),
    )
    .unwrap();

    let mut cfg = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 10, 40);
    cfg.fallback_on_web_error = false;
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        ..Default::default()
    };
    let make_req = |task: &str, round: &str, force_web: bool| WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: task.to_string(),
        round: round.to_string(),
        tier_override: if force_web {
            Some(ReviewTier::Standard)
        } else {
            None
        },
        contract_file: None,
        force_web,
        allow_local_fallback: false,
    };

    // F3a) T2 occupies -1; T1 has failed R1 pointing to -1 -> T1 R2 MUST pick free -2 & auto-release -2!
    assert_eq!(
        run_web_review_with_overrides(&cfg, &make_req("T2", "R1", true), &ov)
            .unwrap()
            .session_url
            .as_deref(),
        Some("gemini-app://thread/mochan-skills-1")
    );
    write_session_state_with_handoff(
        &state_file_path(&st_dir, "mochan-skills", "T1"),
        &SessionState {
            project: "mochan-skills".to_string(),
            task: "T1".to_string(),
            session_url: "gemini-app://thread/mochan-skills-1".to_string(),
            thread_tag: "[Review:mochan-skills:T1]".to_string(),
            browser_page_id: Some("gemini-app:9201".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: 100,
            archived: false,
            archive_action: None,
            in_progress: false,
            last_round_succeeded: false,
            baseline_count: 1,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Tasks".to_string()),
            safari_app_url: None,
            safari_account: None,
        },
        Some("Carbon"),
        HandoffMetaAction::Set(HandoffStateMeta {
            turn_token: "TOK-T1-FAIL".to_string(),
            phase: HandoffPhase::FailedClosed,
            mount_root: ws.clone(),
            inbox_dir: inbox.clone(),
            turn_dir_name: "t1-fail".to_string(),
            baseline_turns: Some(1),
            driver: "gemini-app".to_string(),
            window_id: Some("9201".to_string()),
            snapshot_truncated: false,
        }),
    )
    .unwrap();
    let out_t1_r2 = run_web_review_with_overrides(&cfg, &make_req("T1", "R2", true), &ov)
        .expect("failed R1 must allow R2 to pick free slot -2");
    assert_eq!(
        out_t1_r2.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-2")
    );
    let s2_path = st_dir.join("@gemini-slot--mochan-skills-2.project-thread.json");
    let s2_after: Value = serde_json::from_str(&fs::read_to_string(&s2_path).unwrap()).unwrap();
    assert!(s2_after["reserved_task"].is_null());

    // F3b) Pre-click ORCA_EXEC_FAILED rollback (genuine spawn EACCES right before Submit click):
    // ① Fresh R2 (no prior R1) acquires -2, fails click with ORCA_EXEC_FAILED -> -2 reservation MUST be cleared!
    let mut pool_fail_click = default_three_slots("mochan-skills");
    pool_fail_click["disable_exec_after_preclick"] = json!(true);
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&pool_fail_click).unwrap(),
    )
    .unwrap();
    let err_fresh_r2 =
        run_web_review_with_overrides(&cfg, &make_req("T-FRESH-R2", "R2", true), &ov).unwrap_err();
    assert_eq!(err_fresh_r2.error_code.as_deref(), Some("ORCA_EXEC_FAILED"));
    let s2_rolled: Value = serde_json::from_str(&fs::read_to_string(&s2_path).unwrap()).unwrap();
    assert!(
        s2_rolled["reserved_task"].is_null(),
        "fresh R2 pre-click ORCA_EXEC_FAILED must roll back newly acquired reservation on -2"
    );

    // ② Restore fake_orca exec bit; T2 ALREADY holds -1 reservation from completed R1;
    // T2 R1 rerun fails click with ORCA_EXEC_FAILED -> MUST preserve T2's prior reservation on -1!
    let mut perms = fs::metadata(&fake_orca).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_orca, perms).unwrap();
    let mut pool_fail_click2 = default_three_slots("mochan-skills");
    pool_fail_click2["disable_exec_after_preclick"] = json!(true);
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&pool_fail_click2).unwrap(),
    )
    .unwrap();
    let err_t2_rerun =
        run_web_review_with_overrides(&cfg, &make_req("T2", "R1", true), &ov).unwrap_err();
    assert_eq!(err_t2_rerun.error_code.as_deref(), Some("ORCA_EXEC_FAILED"));
    let mut perms2 = fs::metadata(&fake_orca).unwrap().permissions();
    perms2.set_mode(0o755);
    fs::set_permissions(&fake_orca, perms2).unwrap();
    let s1_path = st_dir.join("@gemini-slot--mochan-skills-1.project-thread.json");
    let s1_kept: Value = serde_json::from_str(&fs::read_to_string(&s1_path).unwrap()).unwrap();
    assert!(s1_kept["pending_turn"].is_null());
    assert_eq!(
        s1_kept["reserved_task"].as_str(),
        Some("T2"),
        "pre-click ORCA_EXEC_FAILED on already-reserved slot must preserve T2's reservation"
    );

    // F3c) LocalFastPath 4 scenarios (tiny 1-line comment change -> Exempt/Quick tier, force_web=false):
    fs::write(
        repo.join("src/lib.rs"),
        "// tiny comment\npub fn base() -> i32 { 1 }\n",
    )
    .unwrap();
    // ① T2 holds -1 (completed R1) -> LocalFastPath R2 releases -1!
    let lfp1 = run_web_review_with_overrides(&cfg, &make_req("T2", "R2", false), &ov)
        .expect("LocalFastPath must succeed and release T2 reservation");
    assert_eq!(lfp1.mode, WebReviewMode::LocalFastPath);
    let s1_lfp: Value = serde_json::from_str(&fs::read_to_string(&s1_path).unwrap()).unwrap();
    assert!(
        s1_lfp["reserved_task"].is_null(),
        "LocalFastPath must release T2's numbered slot reservation"
    );

    // ② In-progress task on -2 -> LocalFastPath MUST NOT swallow WEB_INFLIGHT_UNCONFIRMED!
    fs::write(
        st_dir.join("fake_pool_state.json"),
        serde_json::to_string_pretty(&default_three_slots("mochan-skills")).unwrap(),
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn base() -> i32 { 42 }\npub fn extra(x: i32) -> i32 { x + 1 }\n",
    )
    .unwrap();
    run_web_review_with_overrides(&cfg, &make_req("LFP-BUSY", "R1", true), &ov).unwrap();
    let spath_busy = state_file_path(&st_dir, "mochan-skills", "LFP-BUSY");
    let mut busy_v: Value =
        serde_json::from_str(&fs::read_to_string(&spath_busy).unwrap()).unwrap();
    busy_v["in_progress"] = json!(true);
    fs::write(&spath_busy, serde_json::to_string_pretty(&busy_v).unwrap()).unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "// tiny comment\npub fn base() -> i32 { 1 }\n",
    )
    .unwrap();
    let err_lfp_busy =
        run_web_review_with_overrides(&cfg, &make_req("LFP-BUSY", "R2", false), &ov).unwrap_err();
    assert_eq!(err_lfp_busy.exit_code, 4);
    assert_eq!(
        err_lfp_busy.error_code.as_deref(),
        Some("WEB_INFLIGHT_UNCONFIRMED")
    );

    // ③ Corrupt project slot file -> LocalFastPath MUST return WEB_STATE_CORRUPT (not silently succeed!)
    fs::write(
        st_dir.join("@gemini-slot--mochan-skills-3.project-thread.json"),
        "{bad-json",
    )
    .unwrap();
    let err_lfp_corrupt =
        run_web_review_with_overrides(&cfg, &make_req("LFP-CORR", "R1", false), &ov).unwrap_err();
    assert_eq!(err_lfp_corrupt.exit_code, 4);
    assert_eq!(
        err_lfp_corrupt.error_code.as_deref(),
        Some("WEB_STATE_CORRUPT")
    );

    // ④ Missing state_dir -> LocalFastPath succeeds without creating state_dir!
    let nonexistent_state = tmp.join("does-not-exist-state");
    let mut cfg_no_dir = cfg.clone();
    cfg_no_dir.state_dir = nonexistent_state.clone();
    let lfp4 = run_web_review_with_overrides(&cfg_no_dir, &make_req("LFP-NODIR", "R1", false), &ov)
        .expect("LocalFastPath with missing state_dir must succeed");
    assert_eq!(lfp4.mode, WebReviewMode::LocalFastPath);
    assert!(
        !nonexistent_state.exists(),
        "LocalFastPath must not create missing state_dir"
    );

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// R1 Fix F4 + F5: Wait-loop error URLs preserve `-2` slot suffix;
// `web-release` works without `drive_root` when config has `driver: safari`,
// accepts `--driver gemini-app`, and rejects `--driver safari` with exit 2
// ============================================================================

#[test]
fn r1fix_f4_wait_error_preserves_slot_url_and_f5_web_release_cli_config() {
    use ar_route::orca_exec::BrowserLockGuard;
    use ar_route::project_lease::reserve_gemini_app_slot_lease_locked;
    use ar_route::project_thread::PendingProjectTurn;
    use ar_route::web_gemini::{WebWaitRequest, wait_web_review_detailed};
    use ar_route::web_state::{SessionState, write_session_state_with_handoff};
    use ar_route::web_state_handoff::{HandoffMetaAction, HandoffPhase, HandoffStateMeta};

    let tmp = make_temp_dir("r1fix-f4-f5");
    let ws = tmp.join("ws");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();

    let fake_orca = tmp.join("fake-orca");
    write_fake_pool_orca(&fake_orca, &st_dir);

    let seed_wait_slot2 = |task: &str, pid: u32| {
        let turn_name = format!("mochan-skills-{task}-R1-tdir");
        fs::create_dir_all(inbox.join(&turn_name)).unwrap();
        let mut pool = default_three_slots("mochan-skills");
        pool["selected_index"] = json!(42);
        pool["app_pid"] = json!(pid);
        pool["slots"][1]["has_stop"] = json!(true);
        pool["slots"][1]["badge"] = json!("In progress");
        fs::write(
            st_dir.join("fake_pool_state.json"),
            serde_json::to_string_pretty(&pool).unwrap(),
        )
        .unwrap();
        let spath = state_file_path(&st_dir, "mochan-skills", task);
        write_session_state_with_handoff(
            &spath,
            &SessionState {
                project: "mochan-skills".to_string(),
                task: task.to_string(),
                session_url: "gemini-app://thread/mochan-skills-2".to_string(),
                thread_tag: format!("[Review:mochan-skills:{task}]"),
                browser_page_id: Some("gemini-app:9201".to_string()),
                last_round: "R1".to_string(),
                updated_at_epoch_secs: 100,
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
            },
            Some("Carbon"),
            HandoffMetaAction::Set(HandoffStateMeta {
                turn_token: format!("AR-TURN-mochan-skills-{task}-R1-tok"),
                phase: HandoffPhase::SubmittedWaiting,
                mount_root: ws.clone(),
                inbox_dir: inbox.clone(),
                turn_dir_name: turn_name,
                baseline_turns: Some(1),
                driver: "gemini-app".to_string(),
                window_id: Some("9201".to_string()),
                snapshot_truncated: false,
            }),
        )
        .unwrap();
    };

    // F4a) Enter file_hook_wait on slot -2, then Gemini.app exits + window disappears ->
    // GEMINI_APP_WINDOW_NOT_FOUND must carry `gemini-app://thread/mochan-skills-2`!
    let mut sleeper = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    seed_wait_slot2("F4-WIN", sleeper.id());
    let st_bg = st_dir.clone();
    let killer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        let mut p: Value =
            serde_json::from_str(&fs::read_to_string(st_bg.join("fake_pool_state.json")).unwrap())
                .unwrap();
        p["window_missing"] = json!(true);
        fs::write(
            st_bg.join("fake_pool_state.json"),
            serde_json::to_string_pretty(&p).unwrap(),
        )
        .unwrap();
        let _ = sleeper.kill();
        let _ = sleeper.wait();
    });
    let cfg_win = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 15, 40);
    let fail_win = wait_web_review_detailed(
        &cfg_win,
        &WebWaitRequest {
            project: "mochan-skills".to_string(),
            task: "F4-WIN".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: false,
        },
    )
    .unwrap_err();
    killer.join().unwrap();
    assert_eq!(fail_win.exit_code, 4);
    assert_eq!(
        fail_win.error_code.as_deref(),
        Some("GEMINI_APP_WINDOW_NOT_FOUND")
    );
    assert_eq!(
        fail_win.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-2"),
        "wait-loop WindowNotFound must preserve slot -2 URL"
    );

    // F4b) Enter file_hook_wait on slot -2 and hit task_timeout_secs=1 ->
    // WEB_SESSION_STILL_RUNNING (exit 5) must carry `gemini-app://thread/mochan-skills-2`!
    let mut sleeper2 = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    seed_wait_slot2("F4-TIMEOUT", sleeper2.id());
    let cfg_to = make_pool_web_cfg(&tmp, &st_dir, &fake_orca, 1, 40);
    let fail_to = wait_web_review_detailed(
        &cfg_to,
        &WebWaitRequest {
            project: "mochan-skills".to_string(),
            task: "F4-TIMEOUT".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: false,
        },
    )
    .unwrap_err();
    let _ = sleeper2.kill();
    let _ = sleeper2.wait();
    assert_eq!(fail_to.exit_code, 5);
    assert_eq!(
        fail_to.error_code.as_deref(),
        Some("WEB_SESSION_STILL_RUNNING")
    );
    assert_eq!(
        fail_to.session_url.as_deref(),
        Some("gemini-app://thread/mochan-skills-2"),
        "wait-loop timeout must preserve slot -2 URL"
    );

    // F5) Config with `"driver": "safari"` and NO `"drive_root"`, with AR_DRIVE_ROOT removed:
    let cfg_safari_no_drive = tmp.join("safari-no-drive.json");
    fs::write(
        &cfg_safari_no_drive,
        serde_json::to_string_pretty(&json!({
            "state_dir": st_dir,
            "orca_bin": fake_orca,
            "driver": "safari",
            "gemini_model": "Carbon",
            "gemini_mode": "Chat",
            "gemini_thinking": "medium"
        }))
        .unwrap(),
    )
    .unwrap();

    // Seed reservations on -1, -2, -3 for F5-T1, F5-T2, F5-T3
    {
        let lock = BrowserLockGuard::acquire(&st_dir, Duration::from_secs(5)).unwrap();
        for (slot, task) in [
            ("mochan-skills-1", "F5-T1"),
            ("mochan-skills-2", "F5-T2"),
            ("mochan-skills-3", "F5-T3"),
        ] {
            reserve_gemini_app_slot_lease_locked(
                &lock,
                &st_dir,
                "mochan-skills",
                slot,
                PendingProjectTurn {
                    task: task.to_string(),
                    round: "R1".to_string(),
                    thread_tag: format!("[Review:mochan-skills:{task}]"),
                    turn_marker: format!("[Turn:{task}:R1]"),
                    baseline_count: 1,
                    submitted_at_epoch_secs: 100,
                },
                "TOK-F5",
                "gemini-app:9201",
            )
            .unwrap();
            ar_route::project_lease::release_gemini_app_slot_if_owned_with_token(
                &st_dir,
                "mochan-skills",
                slot,
                task,
                "R1",
                Some("TOK-F5"),
                None,
                false,
            );
        }
    }

    let bin = env!("CARGO_BIN_EXE_ar-route");
    // ① No `--driver` -> exit 0, releases -1
    let r1 = Command::new(bin)
        .env_remove("AR_DRIVE_ROOT")
        .args([
            "web-release",
            "--project",
            "mochan-skills",
            "--task",
            "F5-T1",
            "--config",
            cfg_safari_no_drive.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        r1.status.code(),
        Some(0),
        "web-release without --driver must succeed on safari-without-drive_root config: {}",
        String::from_utf8_lossy(&r1.stderr)
    );
    let j1: Value = serde_json::from_slice(&r1.stdout).unwrap();
    assert_eq!(j1["released_slots"], json!(["mochan-skills-1"]));

    // ② Explicit `--driver gemini-app` -> exit 0, releases -2
    let r2 = Command::new(bin)
        .env_remove("AR_DRIVE_ROOT")
        .args([
            "web-release",
            "--project",
            "mochan-skills",
            "--task",
            "F5-T2",
            "--driver",
            "gemini-app",
            "--config",
            cfg_safari_no_drive.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(r2.status.code(), Some(0));
    let j2: Value = serde_json::from_slice(&r2.stdout).unwrap();
    assert_eq!(j2["released_slots"], json!(["mochan-skills-2"]));

    // ③ Explicit `--driver safari` -> exit 2 parameter rejection & zero disk modification!
    let r3 = Command::new(bin)
        .env_remove("AR_DRIVE_ROOT")
        .args([
            "web-release",
            "--project",
            "mochan-skills",
            "--task",
            "F5-T3",
            "--driver",
            "safari",
            "--config",
            cfg_safari_no_drive.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        r3.status.code(),
        Some(2),
        "web-release --driver safari must reject with exit code 2"
    );
    let s3_val: Value = serde_json::from_str(
        &fs::read_to_string(st_dir.join("@gemini-slot--mochan-skills-3.project-thread.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        s3_val["reserved_task"].as_str(),
        Some("F5-T3"),
        "rejected --driver safari must not modify disk reservation"
    );

    let _ = fs::remove_dir_all(&tmp);
}
