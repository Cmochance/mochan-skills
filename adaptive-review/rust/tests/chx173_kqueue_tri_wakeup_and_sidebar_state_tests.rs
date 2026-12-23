//! CHX-173 tests: single-kqueue tri-source active wakeup (`turn_dir` + `EVFILT_PROC` +
//! `diagnostic*.log`), structured 3-state sidebar badge parsing, 5-clock scheduler, and
//! Gemini.app driver integration.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ar_route::gemini_app_ax::{
    SidebarRowBadges, SidebarTaskState, SidebarThreadLookup, parse_gemini_app_frame,
    parse_sidebar_row_ax_rest, parse_sidebar_row_label,
};
use ar_route::gemini_app_wakeup::{
    DiagLifecycleSignal, DiagLogTailer, TriSourceWakeupWatcher, TriWakeOutcome,
};
use serde_json::json;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ar-chx173-{prefix}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn append_bytes(path: &Path, data: &[u8]) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open log for append");
    f.write_all(data).expect("write log bytes");
    f.flush().expect("flush log");
}

// ============================================================================
// Group 1: Bilingual 3-state sidebar badges, Chinese curly-quote single-layer
// unwrap, multi-word title prefix safety, and All-section / Ambiguous guards
// ============================================================================

#[test]
fn group1_sidebar_bilingual_three_state_badges_and_title_safety() {
    // 1a) English combined badges (Pinned + In progress / Needs attention / Ready / On this Mac / Unread)
    let b_in_prog =
        parse_sidebar_row_ax_rest("button (selected) mochan-skills, Pinned, In progress");
    assert_eq!(
        b_in_prog,
        SidebarRowBadges {
            clean_title: "mochan-skills".to_string(),
            is_selected: true,
            is_pinned: true,
            is_on_device: false,
            is_unread: false,
            task_state: Some(SidebarTaskState::InProgress),
        }
    );

    let b_needs = parse_sidebar_row_ax_rest("button mochan-skills, Pinned, Needs attention");
    assert_eq!(b_needs.clean_title, "mochan-skills");
    assert!(!b_needs.is_selected);
    assert!(b_needs.is_pinned);
    assert_eq!(b_needs.task_state, Some(SidebarTaskState::NeedsAttention));

    let b_ready = parse_sidebar_row_ax_rest(
        "button (pinned) mochan-skills, On this Mac, Unread, Ready, Secondary Actions: Open",
    );
    assert_eq!(b_ready.clean_title, "mochan-skills");
    assert!(b_ready.is_pinned);
    assert!(b_ready.is_on_device);
    assert!(b_ready.is_unread);
    assert_eq!(b_ready.task_state, Some(SidebarTaskState::Ready));

    let b_bracket_pin = parse_sidebar_row_label("[pinned] mochan-skills, In progress, Selected");
    assert_eq!(b_bracket_pin.clean_title, "mochan-skills");
    assert!(b_bracket_pin.is_pinned);
    assert!(b_bracket_pin.is_selected);
    assert_eq!(b_bracket_pin.task_state, Some(SidebarTaskState::InProgress));

    // 1b) Official Chinese nested curly-quote templates
    let zh_prog = parse_sidebar_row_ax_rest("button (selected) “mochan-skills，已固定”，进行中");
    assert_eq!(zh_prog.clean_title, "mochan-skills");
    assert!(zh_prog.is_selected);
    assert!(zh_prog.is_pinned);
    assert_eq!(zh_prog.task_state, Some(SidebarTaskState::InProgress));

    let zh_needs = parse_sidebar_row_ax_rest("button “mochan-skills”，需要注意");
    assert_eq!(zh_needs.clean_title, "mochan-skills");
    assert!(!zh_needs.is_pinned);
    assert_eq!(zh_needs.task_state, Some(SidebarTaskState::NeedsAttention));

    let zh_ready =
        parse_sidebar_row_ax_rest("button “mochan-skills，已固定，在此 Mac 上，未读”，准备就绪");
    assert_eq!(zh_ready.clean_title, "mochan-skills");
    assert!(zh_ready.is_pinned);
    assert!(zh_ready.is_on_device);
    assert!(zh_ready.is_unread);
    assert_eq!(zh_ready.task_state, Some(SidebarTaskState::Ready));

    // 1c) Multi-word title first word ("Chat") MUST NOT be eaten as a role prefix
    let mw_ax = parse_sidebar_row_ax_rest("button (selected) Chat review, Pinned, In progress");
    assert_eq!(mw_ax.clean_title, "Chat review");
    assert!(mw_ax.is_selected);
    assert!(mw_ax.is_pinned);
    assert_eq!(mw_ax.task_state, Some(SidebarTaskState::InProgress));

    let mw_bare = parse_sidebar_row_label("Chat review, Pinned, In progress");
    assert_eq!(mw_bare.clean_title, "Chat review");
    assert!(mw_bare.is_pinned);
    assert_eq!(mw_bare.task_state, Some(SidebarTaskState::InProgress));

    // 1d) Unknown comma suffix and plain curly-quoted title without Chinese task badge preserved
    let unknown_comma = parse_sidebar_row_label("mochan-skills, old");
    assert_eq!(unknown_comma.clean_title, "mochan-skills, old");
    assert_eq!(unknown_comma.task_state, None);

    let plain_curly = parse_sidebar_row_label("“mochan-skills”");
    assert_eq!(plain_curly.clean_title, "“mochan-skills”");
    assert_eq!(plain_curly.task_state, None);

    // 1e) Frame integration: All-section isolation, badges()/task_state()/is_pinned(), and Ambiguous
    let tree = "\
1 window Gemini
  10 list Sidebar
    20 button Notebooks, Value: expanded
      25 button mochan-skills, Needs attention
    40 button All, Value: expanded
      46 button (selected) “mochan-skills，已固定”，需要注意
  70 group Composer
    80 button github
    85 button Carbon
";
    let state_val = json!({
        "ok": true,
        "result": { "snapshot": { "treeText": tree, "disabledElementIndexes": [] } }
    });
    let frame = parse_gemini_app_frame(&state_val, "mochan-skills", "github", "Carbon");
    match &frame.sidebar_match {
        SidebarThreadLookup::Found(m) => {
            assert_eq!(m.index, 46);
            assert!(m.is_selected);
            assert!(m.is_pinned());
            assert_eq!(m.task_state(), Some(SidebarTaskState::NeedsAttention));
            assert_eq!(m.badges().clean_title, "mochan-skills");
        }
        other => panic!("expected Found(46), got {other:?}"),
    }

    // Ambiguous duplicates in All even with different state badges must still reject
    let dup_tree = "\
1 window Gemini
  10 list Sidebar
    40 button All, Value: expanded
      46 button mochan-skills, Pinned, In progress
      48 button “mochan-skills”，准备就绪
";
    let dup_val = json!({
        "ok": true,
        "result": { "snapshot": { "treeText": dup_tree, "disabledElementIndexes": [] } }
    });
    let dup_frame = parse_gemini_app_frame(&dup_val, "mochan-skills", "github", "Carbon");
    assert_eq!(
        dup_frame.sidebar_match,
        SidebarThreadLookup::Ambiguous(vec![46, 48])
    );
}

// ============================================================================
// Group 4a: Kernel-level EVFILT_PROC(NOTE_EXIT) and ESRCH handling
// ============================================================================

#[cfg(target_os = "macos")]
#[test]
fn group4a_kqueue_proc_exit_and_esrch_immediate_wakeup() {
    use std::process::Command;

    let tmp = make_temp_dir("g4a");
    let turn_dir = tmp.join("turn");
    fs::create_dir_all(&turn_dir).unwrap();

    // 1) Live child process killed shortly after mount -> process_exited < 500ms
    let mut child = Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .expect("spawn sleep");
    let pid = child.id();

    let mut watcher = TriSourceWakeupWatcher::new(&turn_dir, Some(pid), None)
        .expect("mount tri-source watcher with live pid");
    assert!(!watcher.has_pending_proc_exit());

    let killer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        let _ = child.kill();
        let _ = child.wait();
    });

    let t0 = Instant::now();
    let out: TriWakeOutcome = watcher
        .wait_next(Duration::from_secs(3))
        .expect("wait_next for proc exit");
    let elapsed = t0.elapsed();
    killer.join().unwrap();

    assert!(out.process_exited, "expected process_exited=true");
    assert!(
        elapsed < Duration::from_millis(500),
        "EVFILT_PROC wakeup took too long: {elapsed:?}"
    );

    // 2) Already reaped dead PID -> ESRCH captured at construction, immediate wakeup
    let mut dead_child = Command::new("/usr/bin/true").spawn().expect("spawn true");
    let dead_pid = dead_child.id();
    let _ = dead_child.wait();

    let mut dead_watcher = TriSourceWakeupWatcher::new(&turn_dir, Some(dead_pid), None)
        .expect("mount tri-source watcher with dead pid");
    assert!(
        dead_watcher.has_pending_proc_exit(),
        "ESRCH must set has_pending_proc_exit() == true"
    );
    let out2 = dead_watcher
        .wait_next(Duration::from_secs(2))
        .expect("immediate wait_next on ESRCH");
    assert!(out2.process_exited);

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 5: DiagLogTailer post-register catch-up, old-tail+new-head rotation,
// empty-dir first creation, 1 MiB+ lossless multi-chunk backlog, symlink & degrade
// ============================================================================

#[test]
fn group5_diag_log_tailer_race_rotation_empty_dir_backlog_and_degrade() {
    let tmp = make_temp_dir("g5");
    let turn_dir = tmp.join("turn");
    fs::create_dir_all(&turn_dir).unwrap();

    // 5a) Post-register catch-up: line appended AFTER initial EOF and BEFORE kqueue/inotify register
    let logs_5a = tmp.join("logs_5a");
    fs::create_dir_all(&logs_5a).unwrap();
    let log_5a = logs_5a.join("diagnostic-1.log");
    append_bytes(
        &log_5a,
        b"2026-12-22 [AppFlow] agentModeTask: failed (historical ignored)\n",
    );
    let log_5a_clone = log_5a.clone();
    let mut w_5a = TriSourceWakeupWatcher::new_with_pre_register_hook(
        &turn_dir,
        None,
        Some(&logs_5a),
        move || {
            append_bytes(
                &log_5a_clone,
                b"2026-12-22 [AppFlow] agentModeTask: ended\n",
            );
        },
    )
    .expect("mount watcher 5a");
    assert!(w_5a.has_diag_log_watch());
    let out_5a = w_5a
        .wait_next(Duration::from_millis(300))
        .expect("wait_next 5a");
    assert_eq!(out_5a.diag_signal, Some(DiagLifecycleSignal::TaskEnded));

    // 5b) Monotonic rotation: historical diagnostic-0.log never re-selected; old tail half-line
    // closed + new file head read in same batch with priority PausedForConfirmation > TaskEnded
    let logs_5b = tmp.join("logs_5b");
    fs::create_dir_all(&logs_5b).unwrap();
    let log_0 = logs_5b.join("diagnostic-0.log");
    let log_1 = logs_5b.join("diagnostic-1.log");
    append_bytes(&log_0, b"2026-12-22 [AppFlow] agentModeTask: failed\n");
    std::thread::sleep(Duration::from_millis(20));
    append_bytes(&log_1, b"2026-12-22 startup\n");

    let mut w_5b =
        TriSourceWakeupWatcher::new(&turn_dir, None, Some(&logs_5b)).expect("mount watcher 5b");
    // Write first half of a line to diagnostic-1.log (no newline yet)
    append_bytes(&log_1, b"2026-12-22 [AppFlow] agentMode");
    let mid = w_5b
        .wait_next(Duration::from_millis(80))
        .expect("mid poll 5b");
    assert_eq!(mid.diag_signal, None);

    // Same batch: finish old tail line + create diagnostic-2.log with PausedForConfirmation
    let log_2 = logs_5b.join("diagnostic-2.log");
    append_bytes(&log_1, b"Task: ended\n");
    append_bytes(
        &log_2,
        b"2026-12-22 [UIControlTool] Owning conversation paused for a confirmation or elicitation card\n",
    );
    let out_5b = w_5b
        .wait_next(Duration::from_secs(2))
        .expect("rotation wait_next 5b");
    assert_eq!(
        out_5b.diag_signal,
        Some(DiagLifecycleSignal::PausedForConfirmation)
    );
    // Remove log_1 and ensure diagnostic-0.log is NEVER re-selected
    let _ = fs::remove_file(&log_1);
    let out_5b_none = w_5b
        .wait_next(Duration::from_millis(80))
        .expect("no reselect of diagnostic-0");
    assert_eq!(out_5b_none.diag_signal, None);

    // 5c) Empty Logs/ at startup -> first created diagnostic*.log read from byte 0
    let logs_5c = tmp.join("logs_5c");
    fs::create_dir_all(&logs_5c).unwrap();
    let mut w_5c =
        TriSourceWakeupWatcher::new(&turn_dir, None, Some(&logs_5c)).expect("mount watcher 5c");
    assert!(w_5c.has_diag_log_watch());
    let logs_5c_bg = logs_5c.clone();
    let t_5c = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        append_bytes(
            &logs_5c_bg.join("diagnostic-first.log"),
            b"2026-12-22 [AppFlow] agentModeTask: cancelled\n",
        );
    });
    let out_5c = w_5c
        .wait_next(Duration::from_secs(2))
        .expect("wait_next 5c");
    t_5c.join().unwrap();
    assert_eq!(out_5c.diag_signal, Some(DiagLifecycleSignal::TaskCancelled));

    // 5d-1) 1 MiB single write with unique TaskFailed at very start (first 200 bytes)
    let logs_5d1 = tmp.join("logs_5d1");
    fs::create_dir_all(&logs_5d1).unwrap();
    let log_5d1 = logs_5d1.join("diagnostic-1.log");
    append_bytes(&log_5d1, b"init\n");
    let mut w_5d1 =
        TriSourceWakeupWatcher::new(&turn_dir, None, Some(&logs_5d1)).expect("mount watcher 5d1");
    let mut big1 = Vec::with_capacity(1_100_000);
    big1.extend_from_slice(b"2026-12-22 [AppFlow] agentModeTask: failed\n");
    let pad_line = b"2026-12-22 RECV#stream chunk payload padding 0123456789abcdef\n";
    while big1.len() < 1_050_000 {
        big1.extend_from_slice(pad_line);
    }
    append_bytes(&log_5d1, &big1);
    let out_5d1 = w_5d1
        .wait_next(Duration::from_secs(2))
        .expect("wait_next 5d1");
    assert_eq!(out_5d1.diag_signal, Some(DiagLifecycleSignal::TaskFailed));

    // 5d-2) 1.1 MiB single write: first 700 KiB non-terminal RECV#, unique TaskFailed in chunk 2 (> 512 KiB),
    // zero subsequent writes -> has_unread_backlog must auto-continue and catch TaskFailed!
    let logs_5d2 = tmp.join("logs_5d2");
    fs::create_dir_all(&logs_5d2).unwrap();
    let log_5d2 = logs_5d2.join("diagnostic-1.log");
    append_bytes(&log_5d2, b"init\n");
    let mut w_5d2 =
        TriSourceWakeupWatcher::new(&turn_dir, None, Some(&logs_5d2)).expect("mount watcher 5d2");
    let mut big2 = Vec::with_capacity(1_200_000);
    while big2.len() < 700 * 1024 {
        big2.extend_from_slice(pad_line);
    }
    big2.extend_from_slice(b"2026-12-22 [AppFlow] agentModeTask: failed\n");
    while big2.len() < 1_150_000 {
        big2.extend_from_slice(pad_line);
    }
    append_bytes(&log_5d2, &big2);
    let t0 = Instant::now();
    let out_5d2 = w_5d2
        .wait_next(Duration::from_secs(2))
        .expect("wait_next 5d2");
    assert_eq!(out_5d2.diag_signal, Some(DiagLifecycleSignal::TaskFailed));
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "backlog drain should not stall waiting for another write"
    );

    // 5e) Symlink rejection & runtime Logs/ deletion dynamic degrade while preserving turn_dir
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real_dir = tmp.join("real_logs");
        fs::create_dir_all(&real_dir).unwrap();
        let sym_dir = tmp.join("sym_logs");
        symlink(&real_dir, &sym_dir).unwrap();
        assert!(
            DiagLogTailer::open_in_verified_dir(&sym_dir).is_err(),
            "symlink log_dir must be rejected"
        );
        let w_sym = TriSourceWakeupWatcher::new(&turn_dir, None, Some(&sym_dir))
            .expect("watcher must still mount turn_dir when log_dir is symlink");
        assert!(!w_sym.has_diag_log_watch());

        // Symlinked diagnostic*.log file inside valid dir must be skipped/rejected
        let logs_symfile = tmp.join("logs_symfile");
        fs::create_dir_all(&logs_symfile).unwrap();
        let target_file = tmp.join("secret_target.log");
        append_bytes(
            &target_file,
            b"2026-12-22 [AppFlow] agentModeTask: failed\n",
        );
        symlink(&target_file, logs_symfile.join("diagnostic-evil.log")).unwrap();
        let mut tailer_sf =
            DiagLogTailer::open_in_verified_dir(&logs_symfile).expect("open dir with symlink file");
        assert!(
            tailer_sf.current_file().is_none(),
            "symlinked diagnostic log must be ignored"
        );
        assert_eq!(tailer_sf.drain_step().unwrap(), None);
    }

    // Runtime deletion of Logs/ -> dynamic degrade while turn_dir still wakes!
    let logs_del = tmp.join("logs_del");
    fs::create_dir_all(&logs_del).unwrap();
    append_bytes(&logs_del.join("diagnostic-1.log"), b"init\n");
    let turn_del = tmp.join("turn_del");
    fs::create_dir_all(&turn_del).unwrap();
    let mut w_del =
        TriSourceWakeupWatcher::new(&turn_del, None, Some(&logs_del)).expect("mount watcher del");
    assert!(w_del.has_diag_log_watch());
    fs::remove_dir_all(&logs_del).unwrap();
    let _ = w_del
        .wait_next(Duration::from_millis(500))
        .expect("degrade wait_next");
    assert!(
        !w_del.has_diag_log_watch(),
        "deleting Logs/ must dynamically degrade has_diag_log_watch() to false"
    );
    // turn_dir must still wake immediately after log degrade!
    let td_bg = turn_del.clone();
    let t_td = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        fs::write(td_bg.join("report.md"), "ok").unwrap();
    });
    let out_td = w_del
        .wait_next(Duration::from_secs(2))
        .expect("turn_dir still alive after log degrade");
    t_td.join().unwrap();
    assert!(out_td.turn_dir_event);

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Step 2 helpers for Groups 2, 3, 4b, 6, 7
// ============================================================================

#[cfg(unix)]
fn init_test_repo(dir: &Path) {
    use std::process::Command;
    fs::create_dir_all(dir).expect("create repo dir");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git cmd");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["config", "user.name", "Test"]);
    run(&["config", "user.email", "test@example.com"]);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "init"]);
    fs::write(
        dir.join("src/lib.rs"),
        "pub fn base() -> i32 { 2 }\npub fn next() -> i32 { 3 }\n",
    )
    .unwrap();
}

#[cfg(unix)]
fn write_chx173_fake_orca(script_path: &Path, state_dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let body = format!(
        r#"#!/usr/bin/env python3
import json, os, re, signal, sys, time
from pathlib import Path

STATE_DIR = Path({state_dir:?})
LOG_FILE = STATE_DIR / "fake_orca.log"
MODE_FILE = STATE_DIR / "fake_mode.json"
ARGS = sys.argv[1:]

def load_st():
    if MODE_FILE.exists():
        return json.loads(MODE_FILE.read_text())
    return {{}}

def save_st(st):
    MODE_FILE.write_text(json.dumps(st))

def log(msg):
    with open(LOG_FILE, "a") as f:
        f.write(msg + "\n")

def arg_val(flag):
    if flag in ARGS:
        i = ARGS.index(flag)
        if i + 1 < len(ARGS):
            return ARGS[i + 1]
    return ""

st = load_st()
cmd = ARGS[1] if len(ARGS) > 1 and ARGS[0] == "computer" else ""
log(f"CMD={{cmd}} ARGS={{' '.join(ARGS)}}")

if cmd == "list-windows":
    if st.get("list_error_once"):
        err = st.pop("list_error_once")
        save_st(st)
        print(json.dumps({{"ok": False, "error": err}}))
        sys.exit(1)
    if st.get("list_error"):
        print(json.dumps({{"ok": False, "error": st["list_error"]}}))
        sys.exit(1)
    if st.get("transient_list_error_once"):
        st["transient_list_error_once"] = False
        save_st(st)
        print(json.dumps({{"ok": False, "error": {{"code": "TRANSIENT", "message": "temporary ipc timeout"}}}}))
        sys.exit(1)
    if st.get("window_missing"):
        print(json.dumps({{"ok": True, "result": {{"windows": []}}}}))
        sys.exit(0)
    win = {{"id": 9101, "title": "Gemini — mochan-skills"}}
    res = {{"windows": [win]}}
    if st.get("app_pid") is not None:
        win["app"] = {{"bundleId": "com.google.GeminiMacOS", "pid": int(st["app_pid"]), "name": "Gemini"}}
        res["app"] = {{"bundleId": "com.google.GeminiMacOS", "pid": int(st["app_pid"]), "name": "Gemini", "isRunning": True}}
    print(json.dumps({{"ok": True, "result": res}}))
    sys.exit(0)

def render_tree(st):
    sel = "(selected) " if st.get("selected", True) else ""
    badge = st.get("sidebar_badge", "")
    badge_part = f", {{badge}}" if badge else ""
    lines = [
        "1 window Gemini — mochan-skills",
        "  10 list Sidebar",
        "    20 button Notebooks, Value: expanded",
        "      30 button mochan-skills",
        "    40 button All, Value: expanded",
        f"      46 button {{sel}}mochan-skills, Pinned{{badge_part}}",
        "  50 scroll area Messages",
    ]
    for idx in range(int(st.get("turns", 1))):
        lines.append(f"    {{51 + idx * 2}} group Model response")
        lines.append(f"    {{52 + idx * 2}} button Copy response")
    if st.get("approval_banner"):
        lines.append(f"  65 button {{st['approval_banner']}}")
    lines.append("  70 group Composer")
    if st.get("folder", "ws"):
        lines.append(f"    80 button {{st.get('folder', 'ws')}}")
    lines.append(f"    85 button {{st.get('model', 'Carbon')}}")
    lines.append("    90 text area Ask Gemini (settable)")
    if st.get("has_stop"):
        lines.append("    96 button Stop")
    else:
        lines.append("    95 button Submit")
    return "\n".join(lines) + "\n"

if cmd == "get-app-state":
    if st.get("get_state_error_once"):
        err = st.pop("get_state_error_once")
        save_st(st)
        print(json.dumps({{"ok": False, "error": err}}))
        sys.exit(1)
    if st.get("get_state_error"):
        print(json.dumps({{"ok": False, "error": st["get_state_error"]}}))
        sys.exit(1)
    if st.get("append_diag_on_first_get_state"):
        entry = st.pop("append_diag_on_first_get_state")
        save_st(st)
        p = Path(entry["path"])
        with open(p, "a") as f:
            f.write(entry["line"])
            f.flush()
    if st.get("window_missing"):
        print(json.dumps({{"ok": False, "error": {{"code": "WINDOW_NOT_FOUND", "message": "window_not_found"}}}}))
        sys.exit(1)
    if st.get("write_confirmed_marker_on_stop") and st.get("has_stop"):
        (STATE_DIR / "confirmed.marker").write_text("ok")
    print(json.dumps({{"ok": True, "result": {{"snapshot": {{"treeText": render_tree(st), "disabledElementIndexes": []}}}}}}))
    sys.exit(0)

if cmd == "set-value":
    st["last_prompt"] = sys.stdin.read()
    st["set_value_calls"] = int(st.get("set_value_calls", 0)) + 1
    save_st(st)
    print(json.dumps({{"ok": True, "result": {{}}}}))
    sys.exit(0)

if cmd == "click":
    el = arg_val("--element-index")
    if el == "46":
        st["selected"] = True
    elif el == "95":
        st["clicks"] = int(st.get("clicks", 0)) + 1
        if st.get("kill_pid_and_vanish_on_click"):
            pid_to_kill = int(st["kill_pid_and_vanish_on_click"])
            try:
                os.kill(pid_to_kill, signal.SIGKILL)
            except OSError:
                pass
            st["window_missing"] = True
        elif st.get("advance_turns_without_stop_on_click"):
            st["turns"] = int(st.get("turns", 1)) + 1
            st["has_stop"] = False
            st["sidebar_badge"] = ""
        elif not st.get("unconfirmed_send"):
            st["has_stop"] = True
            st["sidebar_badge"] = "In progress"
    save_st(st)
    print(json.dumps({{"ok": True, "result": {{}}}}))
    sys.exit(0)

print(json.dumps({{"ok": False, "error": {{"message": f"unsupported {{cmd}}"}}}}))
sys.exit(1)
"#
    );
    fs::write(script_path, body).expect("write fake orca");
    let mut perms = fs::metadata(script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(script_path, perms).unwrap();
}

#[cfg(unix)]
fn make_chx173_web_cfg(
    tmp: &Path,
    st_dir: &Path,
    fake_orca: &Path,
    timeout_secs: u64,
    poll_ms: u64,
) -> ar_route::config::WebConfig {
    ar_route::config::WebConfig {
        drive_root: tmp.join("drive"),
        state_dir: st_dir.to_path_buf(),
        skill_src_dir: None,
        orca_bin: fake_orca.to_path_buf(),
        driver: ar_route::config::BrowserDriver::GeminiApp,
        chrome_profile: None,
        chrome_runtime: Default::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Tasks".to_string(),
        gemini_thinking: None,
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: timeout_secs,
        poll_interval_ms: poll_ms,
        fallback_on_web_error: false,
        archive_fallback: ar_route::config::ArchiveFallback::Skip,
        stale_archive_days: 3,
    }
}

fn valid_handoff_report(turn_token: &str) -> String {
    format!(
        "<!-- {turn_token} -->\nReviewed.\n<<<REVIEW_JSON_START>>>\n```json\n{{\"decision\":\"PASS\",\"findings\":[]}}\n```\n<<<REVIEW_JSON_END>>>\n<!-- REVIEW_EOF -->\n"
    )
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn seed_handoff_state(
    st_dir: &Path,
    ws: &Path,
    inbox: &Path,
    project: &str,
    task: &str,
    round: &str,
    phase: ar_route::web_state_handoff::HandoffPhase,
    baseline_turns: Option<usize>,
) -> (
    PathBuf,
    PathBuf,
    String,
    ar_route::web_state_handoff::HandoffStateMeta,
) {
    use ar_route::project_lease::reserve_gemini_app_project_lease;
    use ar_route::project_thread::{PendingProjectTurn, format_turn_marker};
    use ar_route::web_state::{SessionState, state_file_path, write_session_state_with_handoff};
    use ar_route::web_state_handoff::{HandoffMetaAction, HandoffStateMeta, gemini_app_thread_url};

    let turn_name = format!("{project}-{task}-{round}-seed1");
    let turn_dir = inbox.join(&turn_name);
    fs::create_dir_all(&turn_dir).unwrap();
    let token = format!("AR-TURN-{project}-{task}-{round}-seed1");
    let spath = state_file_path(st_dir, project, task);
    let meta = HandoffStateMeta {
        turn_token: token.clone(),
        phase,
        mount_root: fs::canonicalize(ws).unwrap(),
        inbox_dir: fs::canonicalize(inbox).unwrap(),
        turn_dir_name: turn_name,
        baseline_turns,
        driver: "gemini-app".to_string(),
        window_id: Some("9101".to_string()),
        snapshot_truncated: false,
    };
    let st = SessionState {
        project: project.to_string(),
        task: task.to_string(),
        session_url: gemini_app_thread_url(project),
        thread_tag: format!("[Review:{project}:{task}]"),
        browser_page_id: Some("gemini-app:9101".to_string()),
        last_round: round.to_string(),
        updated_at_epoch_secs: 100,
        archived: false,
        archive_action: None,
        in_progress: true,
        last_round_succeeded: false,
        baseline_count: baseline_turns.unwrap_or(0),
        baseline_last_text: String::new(),
        tier: Some("standard".to_string()),
        bundle_path: None,
        last_mode: Some("Tasks".to_string()),
        safari_app_url: None,
        safari_account: None,
    };
    write_session_state_with_handoff(
        &spath,
        &st,
        Some("Carbon"),
        HandoffMetaAction::Set(meta.clone()),
    )
    .unwrap();
    reserve_gemini_app_project_lease(
        st_dir,
        project,
        PendingProjectTurn {
            task: task.to_string(),
            round: round.to_string(),
            thread_tag: st.thread_tag.clone(),
            turn_marker: format_turn_marker(task, round),
            baseline_count: baseline_turns.unwrap_or(0),
            submitted_at_epoch_secs: 100,
        },
        &token,
        "gemini-app:9101",
    )
    .unwrap();
    (spath, turn_dir, token, meta)
}

// ============================================================================
// Group 2: Zero `orca computer` polling during waiting after SubmittedWaiting
// ============================================================================

#[cfg(unix)]
#[test]
fn group2_zero_orca_polling_during_waiting_with_streaming_diag_logs() {
    use ar_route::config::ReviewDelivery;
    use ar_route::diff::DiffSource;
    use ar_route::web_gemini::{
        WebReviewMode, WebReviewOverrides, WebReviewRequest, run_web_review_with_overrides,
    };
    use ar_route::web_state::state_file_path;
    use ar_route::web_state_handoff::{HandoffPhase, read_handoff_meta_strict};

    let tmp = make_temp_dir("g2");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    let log_dir = tmp.join("logs");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    fs::create_dir_all(&log_dir).unwrap();
    init_test_repo(&repo);
    let diag_log = log_dir.join("diagnostic-1.log");
    append_bytes(&diag_log, b"2026-12-22 init\n");

    let fake_orca = tmp.join("fake-orca");
    write_chx173_fake_orca(&fake_orca, &st_dir);
    fs::write(
        st_dir.join("fake_mode.json"),
        serde_json::to_string_pretty(&json!({
            "selected": true,
            "folder": "ws",
            "model": "Carbon",
            "turns": 1,
            "has_stop": false,
            "write_confirmed_marker_on_stop": true
        }))
        .unwrap(),
    )
    .unwrap();

    let cfg = make_chx173_web_cfg(&tmp, &st_dir, &fake_orca, 10, 50);
    let spath = state_file_path(&st_dir, "mochan-skills", "G2");
    let st_dir_bg = st_dir.clone();
    let spath_bg = spath.clone();
    let diag_bg = diag_log.clone();
    let inbox_bg = inbox.clone();

    let driver_bg = std::thread::spawn(move || {
        // Wait until confirmation marker AND SubmittedWaiting are both persisted!
        let start = Instant::now();
        let meta = loop {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out waiting for SubmittedWaiting"
            );
            if st_dir_bg.join("confirmed.marker").exists()
                && let Ok(Some(m)) = read_handoff_meta_strict(&spath_bg)
                && m.phase == HandoffPhase::SubmittedWaiting
            {
                break m;
            }
            std::thread::sleep(Duration::from_millis(15));
        };
        // Record baseline fake_orca.log lines strictly AFTER SubmittedWaiting!
        let log_path = st_dir_bg.join("fake_orca.log");
        let base_lines = fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .count();

        // Stream 25 non-terminal RECV# lines over ~250ms
        for i in 0..25 {
            append_bytes(
                &diag_bg,
                format!("2026-12-22 RECV#chunk-{i} streaming payload\n").as_bytes(),
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Write .tmp and atomically rename to report.md
        let turn_dir = inbox_bg.join(&meta.turn_dir_name);
        let tmp_rep = turn_dir.join("report.md.tmp");
        let fin_rep = turn_dir.join("report.md");
        fs::write(&tmp_rep, valid_handoff_report(&meta.turn_token)).unwrap();
        fs::rename(&tmp_rep, &fin_rep).unwrap();
        base_lines
    });

    let req = WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "mochan-skills".to_string(),
        task: "G2".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    };
    let ov = WebReviewOverrides {
        delivery_override: Some(ReviewDelivery::FileHook),
        mount_root_override: Some(ws.clone()),
        handoff_inbox_dir_override: Some(inbox.clone()),
        gemini_app_log_dir_override: Some(log_dir.clone()),
        ..Default::default()
    };
    let out = run_web_review_with_overrides(&cfg, &req, &ov).expect("group 2 must complete");
    let base_lines = driver_bg.join().unwrap();

    assert_eq!(out.mode, WebReviewMode::WebCompleted);
    assert_eq!(out.review_decision.as_deref(), Some("PASS"));

    let all_lines: Vec<String> = fs::read_to_string(st_dir.join("fake_orca.log"))
        .unwrap_or_default()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    let during_wait: Vec<&String> = all_lines[base_lines..]
        .iter()
        .filter(|l| l.contains("CMD=list-windows") || l.contains("CMD=get-app-state"))
        .collect();
    assert_eq!(
        during_wait.len(),
        0,
        "expected ZERO orca computer polls during waiting, got: {during_wait:?}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Group 3: Scheduler coalesce, anti-compression, off-target turn isolation,
// 3rd-strike .tmp->mv race rescue, and stall recheck anti-spin
// ============================================================================

#[cfg(unix)]
#[test]
fn group3_scheduler_coalesce_anti_compression_isolation_rescue_and_anti_spin() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering as AOrd};

    use ar_route::file_hook::{
        FileHookWaitContext, FileHookWaitUiProbe, WaitTimingPolicy,
        wait_for_file_hook_report_with_tri_wakeup,
    };
    use ar_route::project_thread::read_project_thread;
    use ar_route::router::ReviewTier;
    use ar_route::web_gemini::WebReviewMode;
    use ar_route::web_state::read_session_state;
    use ar_route::web_state_handoff::HandoffPhase;

    // 3a) Off-target NeedsAttention wakes via PausedForConfirmation; on-target banner takes precedence
    {
        let tmp = make_temp_dir("g3a");
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let logs = tmp.join("logs");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&logs).unwrap();
        let diag = logs.join("diagnostic-1.log");
        append_bytes(&diag, b"init\n");

        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &tmp.join("unused"), 10, 50);
        let (spath, turn_dir, _tok, meta) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "G3A1",
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(2),
        );
        let watcher = TriSourceWakeupWatcher::new(&turn_dir, None, Some(&logs)).unwrap();
        let diag_bg = diag.clone();
        let bg = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            append_bytes(
                &diag_bg,
                b"2026-12-22 [UIControlTool] Owning conversation paused for a confirmation or elicitation card\n",
            );
        });
        let ctx = FileHookWaitContext {
            project: "mochan-skills",
            task: "G3A1",
            round: "R1",
            tier: ReviewTier::Standard,
            thread_tag: "[Review:mochan-skills:G3A1]",
            bundle_path: None,
            last_model: Some("Carbon"),
        };
        let t0 = Instant::now();
        let err = wait_for_file_hook_report_with_tri_wakeup(
            &cfg,
            &spath,
            &ctx,
            &meta,
            Some(watcher),
            Some(FileHookWaitUiProbe::ActiveWithSidebar {
                has_stop: true,
                approval_banner: None,
                on_target_thread: false,
                cur_turns: Some(9),
                target_task_state: Some(SidebarTaskState::InProgress),
            }),
            None,
            || FileHookWaitUiProbe::ActiveWithSidebar {
                has_stop: false,
                approval_banner: None,
                on_target_thread: false,
                cur_turns: Some(9),
                target_task_state: Some(SidebarTaskState::NeedsAttention),
            },
        )
        .unwrap_err();
        bg.join().unwrap();
        assert_eq!(err.code, "WEB_INTERACTIVE_APPROVAL_REQUIRED");
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert!(read_session_state(&spath).unwrap().in_progress);
        assert!(
            read_project_thread(&st_dir, "mochan-skills")
                .unwrap()
                .unwrap()
                .pending_turn
                .is_some()
        );

        // On-target specific banner must take precedence over generic sidebar badge message
        let (spath2, _turn_dir2, _tok2, meta2) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "G3A2",
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(2),
        );
        let ctx2 = FileHookWaitContext {
            task: "G3A2",
            thread_tag: "[Review:mochan-skills:G3A2]",
            ..ctx
        };
        let err2 = wait_for_file_hook_report_with_tri_wakeup(
            &cfg,
            &spath2,
            &ctx2,
            &meta2,
            None,
            Some(FileHookWaitUiProbe::ActiveWithSidebar {
                has_stop: false,
                approval_banner: Some("Allow for this chat".to_string()),
                on_target_thread: true,
                cur_turns: Some(2),
                target_task_state: Some(SidebarTaskState::NeedsAttention),
            }),
            None,
            || unreachable!("initial_probe handles banner immediately"),
        )
        .unwrap_err();
        assert_eq!(err2.code, "WEB_INTERACTIVE_APPROVAL_REQUIRED");
        assert!(
            err2.message.contains("Allow for this chat"),
            "expected specific banner in error message, got: {}",
            err2.message
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // 3b) First-signal 200ms coalesce + burst anti-compression >= 2 * strike_confirm_interval
    {
        let tmp = make_temp_dir("g3b");
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let logs = tmp.join("logs");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&logs).unwrap();
        let diag = logs.join("diagnostic-1.log");
        append_bytes(&diag, b"init\n");

        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &tmp.join("unused"), 10, 50);
        let (spath, turn_dir, _tok, meta) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "G3B",
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(2),
        );
        let watcher = TriSourceWakeupWatcher::new(&turn_dir, None, Some(&logs)).unwrap();
        let policy = WaitTimingPolicy {
            watchdog_with_diag: Duration::from_secs(30),
            watchdog_without_diag: Duration::from_secs(5),
            diag_coalesce_window: Duration::from_millis(200),
            strike_confirm_interval: Duration::from_millis(120),
            stall_threshold: Duration::from_millis(600),
            stall_recheck_interval: Duration::from_millis(120),
        };

        let diag_bg = diag.clone();
        let bg = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            append_bytes(&diag_bg, b"2026-12-22 [AppFlow] agentModeTask: failed\n");
            std::thread::sleep(Duration::from_millis(30));
            append_bytes(
                &diag_bg,
                b"2026-12-22 ConversationUpdateMonitor: removeStreamingConversation() called.\n",
            );
        });

        let calls = Arc::new(AtomicUsize::new(0));
        let first_probe_at = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let calls_c = calls.clone();
        let first_c = first_probe_at.clone();
        let diag_burst = diag.clone();

        let ctx = FileHookWaitContext {
            project: "mochan-skills",
            task: "G3B",
            round: "R1",
            tier: ReviewTier::Standard,
            thread_tag: "[Review:mochan-skills:G3B]",
            bundle_path: None,
            last_model: Some("Carbon"),
        };
        let err = wait_for_file_hook_report_with_tri_wakeup(
            &cfg,
            &spath,
            &ctx,
            &meta,
            Some(watcher),
            Some(FileHookWaitUiProbe::ActiveWithSidebar {
                has_stop: true,
                approval_banner: None,
                on_target_thread: true,
                cur_turns: Some(2),
                target_task_state: Some(SidebarTaskState::InProgress),
            }),
            Some(policy),
            move || {
                let n = calls_c.fetch_add(1, AOrd::SeqCst) + 1;
                if n == 1 {
                    *first_c.lock().unwrap() = Some(Instant::now());
                    // 5ms after 1st probe, fire a 3-line terminal burst during grace period!
                    let db = diag_burst.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(5));
                        append_bytes(
                            &db,
                            b"[AppFlow] agentModeTask: failed\n[AppFlow] agentModeTask: ended\nConversationUpdateMonitor: removeStreamingConversation() called.\n",
                        );
                    });
                }
                FileHookWaitUiProbe::ActiveWithSidebar {
                    has_stop: false,
                    approval_banner: None,
                    on_target_thread: true,
                    cur_turns: Some(3),
                    target_task_state: Some(SidebarTaskState::Ready),
                }
            },
        )
        .unwrap_err();
        bg.join().unwrap();

        let done_at = Instant::now();
        let t_first = first_probe_at.lock().unwrap().expect("probe 1 ran");
        let total_calls = calls.load(AOrd::SeqCst);

        assert_eq!(err.code, "WEB_HANDOFF_FILE_MISSING");
        assert!(
            done_at.saturating_duration_since(t_first) >= Duration::from_millis(220),
            "3 strikes must respect >= 2 * strike_confirm_interval (240ms nominal), elapsed={:?}",
            done_at.saturating_duration_since(t_first)
        );
        assert!(
            total_calls <= 4,
            "coalesced log trigger (1) + strike probes (2) must stay bounded, got {total_calls}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // 3c) Off-target Ready completion (missing file & stalled partial) MUST NOT pollute turns with 99
    for (task_id, write_stalled_tmp, want_code) in [
        ("G3C-MISS", false, "WEB_HANDOFF_FILE_MISSING"),
        ("G3C-STALL", true, "WEB_HANDOFF_INCOMPLETE"),
    ] {
        let tmp = make_temp_dir(task_id);
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &tmp.join("unused"), 10, 40);
        let (spath, turn_dir, _tok, meta) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            task_id,
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(3),
        );
        if write_stalled_tmp {
            fs::write(turn_dir.join("report.md.tmp"), "partial...").unwrap();
        }
        let policy = WaitTimingPolicy {
            watchdog_with_diag: Duration::from_secs(30),
            watchdog_without_diag: Duration::from_millis(40),
            diag_coalesce_window: Duration::from_millis(50),
            strike_confirm_interval: Duration::from_millis(30),
            stall_threshold: Duration::from_millis(120),
            stall_recheck_interval: Duration::from_millis(40),
        };
        let ctx = FileHookWaitContext {
            project: "mochan-skills",
            task: task_id,
            round: "R1",
            tier: ReviewTier::Standard,
            thread_tag: "[Review:mochan-skills:G3C]",
            bundle_path: None,
            last_model: Some("Carbon"),
        };
        let err = wait_for_file_hook_report_with_tri_wakeup(
            &cfg,
            &spath,
            &ctx,
            &meta,
            None,
            None,
            Some(policy),
            || FileHookWaitUiProbe::ActiveWithSidebar {
                has_stop: false,
                approval_banner: None,
                on_target_thread: false,
                cur_turns: Some(99),
                target_task_state: Some(SidebarTaskState::Ready),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, want_code);
        let st = read_session_state(&spath).unwrap();
        assert!(!st.in_progress);
        assert_ne!(st.baseline_count, 99, "state.json turns polluted with 99!");
        let rec = read_project_thread(&st_dir, "mochan-skills")
            .unwrap()
            .unwrap();
        assert!(rec.pending_turn.is_none(), "lease must be released");
        assert_ne!(
            rec.known_turn_count, 99,
            "project-thread.json turns polluted with 99!"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // 3d) 3rd strike race rescue: .tmp created inside 3rd probe_ui, then mv -> report.md 30ms later
    {
        let tmp = make_temp_dir("g3d");
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &tmp.join("unused"), 10, 40);
        let (spath, turn_dir, tok, meta) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "G3D",
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(2),
        );
        let policy = WaitTimingPolicy {
            watchdog_with_diag: Duration::from_secs(30),
            watchdog_without_diag: Duration::from_millis(40),
            diag_coalesce_window: Duration::from_millis(50),
            strike_confirm_interval: Duration::from_millis(30),
            stall_threshold: Duration::from_millis(600),
            stall_recheck_interval: Duration::from_millis(120),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = calls.clone();
        let td_c = turn_dir.clone();
        let tok_c = tok.clone();
        let ctx = FileHookWaitContext {
            project: "mochan-skills",
            task: "G3D",
            round: "R1",
            tier: ReviewTier::Standard,
            thread_tag: "[Review:mochan-skills:G3D]",
            bundle_path: None,
            last_model: Some("Carbon"),
        };
        let out = wait_for_file_hook_report_with_tri_wakeup(
            &cfg,
            &spath,
            &ctx,
            &meta,
            None,
            None,
            Some(policy),
            move || {
                let n = calls_c.fetch_add(1, AOrd::SeqCst) + 1;
                if n == 3 {
                    let tmp_p = td_c.join("report.md.tmp");
                    let fin_p = td_c.join("report.md");
                    fs::write(&tmp_p, valid_handoff_report(&tok_c)).unwrap();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(30));
                        let _ = fs::rename(&tmp_p, &fin_p);
                    });
                }
                FileHookWaitUiProbe::ActiveWithSidebar {
                    has_stop: false,
                    approval_banner: None,
                    on_target_thread: true,
                    cur_turns: Some(3),
                    target_task_state: Some(SidebarTaskState::Ready),
                }
            },
        )
        .expect("3rd-strike .tmp creation must abort FailedClosed and rescue turn!");
        assert_eq!(out.mode, WebReviewMode::WebCompleted);
        assert_eq!(out.review_decision.as_deref(), Some("PASS"));
        let _ = fs::remove_dir_all(&tmp);
    }

    // 3e) Stalled partial > 600ms while still InProgress with healthy diag log (30s watchdog):
    // must defer rechecks by stall_recheck_interval=120ms (<= 6 probes in 1s, zero 0ms spin), then harvest!
    {
        let tmp = make_temp_dir("g3e");
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let logs = tmp.join("logs");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&logs).unwrap();
        append_bytes(&logs.join("diagnostic-1.log"), b"init\n");

        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &tmp.join("unused"), 10, 50);
        let (spath, turn_dir, tok, meta) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "G3E",
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(2),
        );
        fs::write(turn_dir.join("report.md.tmp"), "initial partial").unwrap();

        let watcher = TriSourceWakeupWatcher::new(&turn_dir, None, Some(&logs)).unwrap();
        assert!(watcher.has_diag_log_watch());

        let td_bg = turn_dir.clone();
        let tok_bg = tok.clone();
        let bg = std::thread::spawn(move || {
            // Stay stalled for 1000ms (> 600ms stall_threshold, spanning ~3 recheck intervals of 120ms)
            std::thread::sleep(Duration::from_millis(1000));
            // Grow .tmp then atomically rename to report.md
            let tmp_p = td_bg.join("report.md.tmp");
            fs::write(&tmp_p, valid_handoff_report(&tok_bg)).unwrap();
            std::thread::sleep(Duration::from_millis(40));
            fs::rename(&tmp_p, td_bg.join("report.md")).unwrap();
        });

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = calls.clone();
        let ctx = FileHookWaitContext {
            project: "mochan-skills",
            task: "G3E",
            round: "R1",
            tier: ReviewTier::Standard,
            thread_tag: "[Review:mochan-skills:G3E]",
            bundle_path: None,
            last_model: Some("Carbon"),
        };
        let out = wait_for_file_hook_report_with_tri_wakeup(
            &cfg,
            &spath,
            &ctx,
            &meta,
            Some(watcher),
            Some(FileHookWaitUiProbe::ActiveWithSidebar {
                has_stop: true,
                approval_banner: None,
                on_target_thread: true,
                cur_turns: None,
                target_task_state: Some(SidebarTaskState::InProgress),
            }),
            None,
            move || {
                calls_c.fetch_add(1, AOrd::SeqCst);
                FileHookWaitUiProbe::ActiveWithSidebar {
                    has_stop: true,
                    approval_banner: None,
                    on_target_thread: true,
                    cur_turns: None,
                    target_task_state: Some(SidebarTaskState::InProgress),
                }
            },
        )
        .expect("stalled partial that resumes must harvest cleanly");
        bg.join().unwrap();
        let n = calls.load(AOrd::SeqCst);
        assert_eq!(out.mode, WebReviewMode::WebCompleted);
        assert!(
            (1..=6).contains(&n),
            "expected bounded stall rechecks (1..=6, zero 0ms spin), got {n}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}

// ============================================================================
// Group 4b: Driver-level EVFILT_PROC / ESRCH, report priority, legacy no-pid
// missing window, and transient list-windows error handling
// ============================================================================

#[cfg(target_os = "macos")]
#[test]
fn group4b_driver_proc_exit_esrch_report_priority_and_transient_error() {
    use std::process::Command;

    use ar_route::config::ReviewDelivery;
    use ar_route::diff::DiffSource;
    use ar_route::file_hook::{
        FileHookWaitContext, FileHookWaitUiProbe, wait_for_file_hook_report_with_tri_wakeup,
    };
    use ar_route::project_thread::read_project_thread;
    use ar_route::router::ReviewTier;
    use ar_route::web_gemini::{
        WebReviewMode, WebReviewOverrides, WebReviewRequest, WebWaitRequest,
        run_web_review_with_overrides, wait_web_review_detailed,
    };
    use ar_route::web_state::{read_session_state, state_file_path};
    use ar_route::web_state_handoff::{HandoffPhase, read_handoff_meta_strict};

    // 4b-1) Pre-click ESRCH: zero Submit click, zero lease, turn_dir cleaned up, GEMINI_APP_WINDOW_NOT_FOUND
    {
        let tmp = make_temp_dir("g4b-esrch");
        let ws = tmp.join("ws");
        let repo = ws.join("mochan-skills");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        init_test_repo(&repo);

        let mut dead = Command::new("/usr/bin/true").spawn().unwrap();
        let dead_pid = dead.id();
        let _ = dead.wait();

        let fake_orca = tmp.join("fake-orca");
        write_chx173_fake_orca(&fake_orca, &st_dir);
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "selected": true,
                "folder": "ws",
                "model": "Carbon",
                "turns": 1,
                "has_stop": false,
                "app_pid": dead_pid
            }))
            .unwrap(),
        )
        .unwrap();

        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &fake_orca, 5, 50);
        let req = WebReviewRequest {
            repo,
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "G4B1".to_string(),
            round: "R1".to_string(),
            tier_override: None,
            contract_file: None,
            force_web: true,
            allow_local_fallback: false,
        };
        let ov = WebReviewOverrides {
            delivery_override: Some(ReviewDelivery::FileHook),
            mount_root_override: Some(ws.clone()),
            handoff_inbox_dir_override: Some(inbox.clone()),
            ..Default::default()
        };
        let fail = run_web_review_with_overrides(&cfg, &req, &ov).unwrap_err();
        assert_eq!(fail.exit_code, 4);
        assert_eq!(
            fail.error_code.as_deref(),
            Some("GEMINI_APP_WINDOW_NOT_FOUND")
        );
        let mode_after: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(st_dir.join("fake_mode.json")).unwrap())
                .unwrap();
        assert_eq!(
            mode_after
                .get("clicks")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            0
        );
        assert!(
            read_project_thread(&st_dir, "mochan-skills")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fs::read_dir(&inbox).unwrap().count(),
            0,
            "turn_dir must be cleaned up"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // 4b-2) Post-click confirmation loop: child killed & window missing -> preserves SendUnconfirmed + lease + turn_dir
    {
        let tmp = make_temp_dir("g4b-confirm-exit");
        let ws = tmp.join("ws");
        let repo = ws.join("mochan-skills");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        init_test_repo(&repo);

        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id();

        let fake_orca = tmp.join("fake-orca");
        write_chx173_fake_orca(&fake_orca, &st_dir);
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "selected": true,
                "folder": "ws",
                "model": "Carbon",
                "turns": 1,
                "has_stop": false,
                "app_pid": pid,
                "kill_pid_and_vanish_on_click": pid
            }))
            .unwrap(),
        )
        .unwrap();

        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &fake_orca, 5, 50);
        let req = WebReviewRequest {
            repo,
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "G4B2".to_string(),
            round: "R1".to_string(),
            tier_override: None,
            contract_file: None,
            force_web: true,
            allow_local_fallback: false,
        };
        let ov = WebReviewOverrides {
            delivery_override: Some(ReviewDelivery::FileHook),
            mount_root_override: Some(ws.clone()),
            handoff_inbox_dir_override: Some(inbox.clone()),
            ..Default::default()
        };
        let fail = run_web_review_with_overrides(&cfg, &req, &ov).unwrap_err();
        let _ = child.wait();
        assert_eq!(fail.exit_code, 4);
        assert_eq!(
            fail.error_code.as_deref(),
            Some("GEMINI_APP_WINDOW_NOT_FOUND")
        );
        let spath = state_file_path(&st_dir, "mochan-skills", "G4B2");
        assert!(read_session_state(&spath).unwrap().in_progress);
        assert_eq!(
            read_handoff_meta_strict(&spath).unwrap().unwrap().phase,
            HandoffPhase::SendUnconfirmed
        );
        assert!(
            read_project_thread(&st_dir, "mochan-skills")
                .unwrap()
                .unwrap()
                .pending_turn
                .is_some()
        );
        assert_eq!(
            fs::read_dir(&inbox).unwrap().count(),
            1,
            "turn_dir must be preserved"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // 4b-3) Process exit + complete report.md arrive together -> WebCompleted wins!
    {
        let tmp = make_temp_dir("g4b-race-report");
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &tmp.join("unused"), 5, 50);
        let (spath, turn_dir, tok, meta) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "G4B3",
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(1),
        );
        let mut dead = Command::new("/usr/bin/true").spawn().unwrap();
        let dead_pid = dead.id();
        let _ = dead.wait();
        let watcher = TriSourceWakeupWatcher::new(&turn_dir, Some(dead_pid), None).unwrap();
        assert!(watcher.has_pending_proc_exit());
        fs::write(turn_dir.join("report.md"), valid_handoff_report(&tok)).unwrap();
        let ctx = FileHookWaitContext {
            project: "mochan-skills",
            task: "G4B3",
            round: "R1",
            tier: ReviewTier::Standard,
            thread_tag: "[Review:mochan-skills:G4B3]",
            bundle_path: None,
            last_model: Some("Carbon"),
        };
        let out = wait_for_file_hook_report_with_tri_wakeup(
            &cfg,
            &spath,
            &ctx,
            &meta,
            Some(watcher),
            None,
            None,
            || FileHookWaitUiProbe::WindowNotFound,
        )
        .expect("complete report.md must win over process exit");
        assert_eq!(out.mode, WebReviewMode::WebCompleted);
        assert_eq!(out.review_decision.as_deref(), Some("PASS"));
        let _ = fs::remove_dir_all(&tmp);
    }

    // 4b-4) Legacy no-PID fixture: SubmittedWaiting with missing window immediately returns GEMINI_APP_WINDOW_NOT_FOUND
    // 4b-5) Transient list-windows CLI error does NOT misclassify as WindowNotFound
    {
        let tmp = make_temp_dir("g4b-legacy-and-transient");
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        let fake_orca = tmp.join("fake-orca");
        write_chx173_fake_orca(&fake_orca, &st_dir);

        // 4b-4: missing window, long timeout=30s -> returns immediately!
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({ "window_missing": true })).unwrap(),
        )
        .unwrap();
        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &fake_orca, 30, 50);
        let (spath, _turn_dir, _tok, _meta) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "G4B4",
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(1),
        );
        let t0 = Instant::now();
        let fail = wait_web_review_detailed(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: "G4B4".to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: false,
            },
        )
        .unwrap_err();
        assert_eq!(fail.exit_code, 4);
        assert_eq!(
            fail.error_code.as_deref(),
            Some("GEMINI_APP_WINDOW_NOT_FOUND")
        );
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "must fail fast on confirmed missing window instead of sleeping 30s"
        );
        assert!(read_session_state(&spath).unwrap().in_progress);

        // 4b-5: transient list-windows error once -> must NOT abort as WindowNotFound; harvests report!
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "window_missing": false,
                "transient_list_error_once": true,
                "has_stop": true,
                "selected": true,
                "folder": "ws"
            }))
            .unwrap(),
        )
        .unwrap();
        let (_spath5, turn_dir5, tok5, _meta5) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "G4B5",
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(1),
        );
        let td5 = turn_dir5.clone();
        let tk5 = tok5.clone();
        let bg = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            fs::write(td5.join("report.md"), valid_handoff_report(&tk5)).unwrap();
        });
        let out5 = wait_web_review_detailed(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: "G4B5".to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: false,
            },
        )
        .expect("transient list-windows error must not misclassify as WindowNotFound");
        bg.join().unwrap();
        assert_eq!(out5.mode, WebReviewMode::WebCompleted);
        let _ = fs::remove_dir_all(&tmp);
    }
}

// ============================================================================
// Group 6: Pre-submit InProgress/NeedsAttention interception, confirm-frame
// handoff as strike 1, SendUnconfirmed Ready-vs-InProgress & dual-waiter reuse
// ============================================================================

#[cfg(unix)]
#[test]
fn group6_pre_submit_interception_confirm_strike_and_recovery_handoff() {
    use ar_route::config::ReviewDelivery;
    use ar_route::diff::DiffSource;
    use ar_route::web_gemini::{
        WebReviewMode, WebReviewOverrides, WebReviewRequest, WebWaitRequest,
        run_web_review_with_overrides, wait_web_review_detailed,
        wait_web_review_detailed_with_log_dir,
    };
    use ar_route::web_state_handoff::HandoffPhase;

    // 6a) Pre-submit sidebar Needs attention / In progress -> zero set-value, zero click
    for (badge, expected_code) in [
        ("Needs attention", "WEB_INTERACTIVE_APPROVAL_REQUIRED"),
        ("In progress", "WEB_PROJECT_THREAD_BUSY"),
    ] {
        let tmp = make_temp_dir("g6a");
        let ws = tmp.join("ws");
        let repo = ws.join("mochan-skills");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        init_test_repo(&repo);
        let fake_orca = tmp.join("fake-orca");
        write_chx173_fake_orca(&fake_orca, &st_dir);
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "selected": false,
                "sidebar_badge": badge,
                "folder": "ws",
                "model": "Carbon"
            }))
            .unwrap(),
        )
        .unwrap();
        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &fake_orca, 5, 50);
        let req = WebReviewRequest {
            repo,
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "G6A".to_string(),
            round: "R1".to_string(),
            tier_override: None,
            contract_file: None,
            force_web: true,
            allow_local_fallback: false,
        };
        let ov = WebReviewOverrides {
            delivery_override: Some(ReviewDelivery::FileHook),
            mount_root_override: Some(ws.clone()),
            handoff_inbox_dir_override: Some(inbox.clone()),
            ..Default::default()
        };
        let fail = run_web_review_with_overrides(&cfg, &req, &ov).unwrap_err();
        assert_eq!(fail.exit_code, 4);
        assert_eq!(fail.error_code.as_deref(), Some(expected_code));
        let mode_after: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(st_dir.join("fake_mode.json")).unwrap())
                .unwrap();
        assert_eq!(
            mode_after
                .get("set_value_calls")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            0,
            "must NOT set-value when sidebar is {badge}"
        );
        assert_eq!(
            mode_after
                .get("clicks")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            0,
            "must NOT click when sidebar is {badge}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // 6b) Confirm frame already turns_advanced && !has_stop (no report) -> handed as strike 1,
    // fails WEB_HANDOFF_FILE_MISSING in < 1s even with healthy diag log (30s watchdog)!
    {
        let tmp = make_temp_dir("g6b");
        let ws = tmp.join("ws");
        let repo = ws.join("mochan-skills");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let logs = tmp.join("logs");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&logs).unwrap();
        append_bytes(&logs.join("diagnostic-1.log"), b"init\n");
        init_test_repo(&repo);
        let fake_orca = tmp.join("fake-orca");
        write_chx173_fake_orca(&fake_orca, &st_dir);
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "selected": true,
                "folder": "ws",
                "model": "Carbon",
                "turns": 1,
                "has_stop": false,
                "advance_turns_without_stop_on_click": true
            }))
            .unwrap(),
        )
        .unwrap();
        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &fake_orca, 20, 50);
        let req = WebReviewRequest {
            repo,
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "G6B".to_string(),
            round: "R1".to_string(),
            tier_override: None,
            contract_file: None,
            force_web: true,
            allow_local_fallback: false,
        };
        let ov = WebReviewOverrides {
            delivery_override: Some(ReviewDelivery::FileHook),
            mount_root_override: Some(ws.clone()),
            handoff_inbox_dir_override: Some(inbox.clone()),
            gemini_app_log_dir_override: Some(logs.clone()),
            ..Default::default()
        };
        let t0 = Instant::now();
        let fail = run_web_review_with_overrides(&cfg, &req, &ov).unwrap_err();
        assert_eq!(fail.exit_code, 4);
        assert_eq!(fail.error_code.as_deref(), Some("WEB_HANDOFF_FILE_MISSING"));
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "confirm frame strike 1 must reach 3 strikes quickly instead of waiting 30s watchdog, elapsed={:?}",
            t0.elapsed()
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // 6c) SendUnconfirmed recovery: Ready MUST NOT promote; InProgress promotes & pre-mounted watcher
    // captures terminal log written DURING entry get-app-state; Waiter B reuses Waiter A completion!
    {
        let tmp = make_temp_dir("g6c");
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let logs = tmp.join("logs");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&logs).unwrap();
        let diag = logs.join("diagnostic-1.log");
        append_bytes(&diag, b"init\n");
        let fake_orca = tmp.join("fake-orca");
        write_chx173_fake_orca(&fake_orca, &st_dir);

        // 6c-1: Off-target Ready -> MUST NOT promote
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "selected": false,
                "sidebar_badge": "Ready",
                "folder": "ws"
            }))
            .unwrap(),
        )
        .unwrap();
        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &fake_orca, 5, 50);
        let _ = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "G6C-READY",
            "R1",
            HandoffPhase::SendUnconfirmed,
            Some(1),
        );
        let fail_r = wait_web_review_detailed(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: "G6C-READY".to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: false,
            },
        )
        .unwrap_err();
        assert_eq!(
            fail_r.error_code.as_deref(),
            Some("GEMINI_APP_SEND_UNCONFIRMED")
        );

        // 6c-2: Off-target In progress promotes AND captures log written during entry get-app-state!
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "selected": false,
                "sidebar_badge": "In progress",
                "folder": "ws",
                "append_diag_on_first_get_state": {
                    "path": diag,
                    "line": "2026-12-22 [UIControlTool] Owning conversation paused for a confirmation or elicitation card\n"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let _ = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "G6C-INPROG",
            "R1",
            HandoffPhase::SendUnconfirmed,
            Some(1),
        );
        // Flip sidebar_badge to Needs attention right after entry probe so the log-triggered probe sees it!
        let st_dir_bg = st_dir.clone();
        let bg = std::thread::spawn(move || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                let raw = fs::read_to_string(st_dir_bg.join("fake_mode.json")).unwrap_or_default();
                if !raw.contains("append_diag_on_first_get_state") {
                    let mut v: serde_json::Value = serde_json::from_str(&raw).unwrap();
                    v["sidebar_badge"] = json!("Needs attention");
                    fs::write(
                        st_dir_bg.join("fake_mode.json"),
                        serde_json::to_string_pretty(&v).unwrap(),
                    )
                    .unwrap();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let t0 = Instant::now();
        let fail_ip = wait_web_review_detailed_with_log_dir(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: "G6C-INPROG".to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: false,
            },
            Some(&logs),
        )
        .unwrap_err();
        bg.join().unwrap();
        assert_eq!(
            fail_ip.error_code.as_deref(),
            Some("WEB_INTERACTIVE_APPROVAL_REQUIRED")
        );
        assert!(t0.elapsed() < Duration::from_secs(2));

        // 6c-3: Dual concurrent waiter — Waiter A completes & cleans up turn_dir, Waiter B reuses WebCompleted
        let (_sp_b, turn_dir_b, tok_b, _meta_b) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "G6C-DUAL",
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(1),
        );
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "selected": true,
                "has_stop": true,
                "folder": "ws"
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(turn_dir_b.join("report.md"), valid_handoff_report(&tok_b)).unwrap();
        let out_a = wait_web_review_detailed(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: "G6C-DUAL".to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: false,
            },
        )
        .expect("Waiter A completes");
        assert_eq!(out_a.mode, WebReviewMode::WebCompleted);
        assert!(!turn_dir_b.exists(), "Waiter A cleaned up turn_dir");
        // Now Waiter B calls wait_gemini_app_review_session directly after turn_dir is gone
        let mut st_b = ar_route::web_state::read_session_state(&_sp_b).unwrap();
        let out_b = ar_route::gemini_app_driver::wait_gemini_app_review_session(
            &cfg,
            &_sp_b,
            &mut st_b,
            "R1",
            ar_route::router::ReviewTier::Standard,
        )
        .expect("Waiter B must reuse completed outcome even after turn_dir removal");
        assert_eq!(out_b.mode, WebReviewMode::WebCompleted);

        let _ = fs::remove_dir_all(&tmp);
    }
}

// ============================================================================
// Group 7: CLI `web-wait` & cross-driver `web-review` pass `gemini_app_log_dir`,
// and fast-mode isolates host macOS logs when unoverridden
// ============================================================================

#[cfg(unix)]
#[test]
fn group7_cli_web_wait_cross_driver_log_dir_and_fast_mode_isolation() {
    use ar_route::cli;
    use ar_route::config::{load_web_config_with_extras, resolve_effective_diag_log_dir};
    use ar_route::web_state_handoff::HandoffPhase;

    let tmp = make_temp_dir("g7");
    let ws = tmp.join("ws");
    let repo = ws.join("mochan-skills");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    let logs = tmp.join("logs");
    let drive = tmp.join("drive");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(&drive).unwrap();
    init_test_repo(&repo);
    let diag = logs.join("diagnostic-1.log");
    append_bytes(&diag, b"init\n");

    let fake_orca = tmp.join("fake-orca");
    write_chx173_fake_orca(&fake_orca, &st_dir);

    // 7a) Fast mode without explicit override MUST return None (host log isolation)
    let fast_cfg = make_chx173_web_cfg(&tmp, &st_dir, &fake_orca, 10, 50);
    assert_eq!(resolve_effective_diag_log_dir(&fast_cfg, None), None);
    assert_eq!(
        resolve_effective_diag_log_dir(&fast_cfg, Some(&logs)),
        Some(logs.clone())
    );

    // 7b) Config parses `gemini_app_log_dir` into WebConfigExtras
    let cfg_path = tmp.join("config.local.json");
    fs::write(
        &cfg_path,
        serde_json::to_string_pretty(&json!({
            "drive_root": drive,
            "state_dir": st_dir,
            "orca_bin": fake_orca,
            "driver": "gemini-app",
            "gemini_model": "Carbon",
            "gemini_mode": "Tasks",
            "poll_interval_ms": 50,
            "task_timeout_secs": 20,
            "mount_root": ws,
            "handoff_inbox_dir": inbox,
            "gemini_app_log_dir": logs
        }))
        .unwrap(),
    )
    .unwrap();
    let (_loaded_cfg, loaded_extras) = load_web_config_with_extras(Some(&cfg_path)).unwrap();
    assert_eq!(loaded_extras.gemini_app_log_dir, Some(logs.clone()));

    // 7c) CLI `ar-route web-wait` uses `gemini_app_log_dir` and wakes < 2s on pause log!
    let _ = seed_handoff_state(
        &st_dir,
        &ws,
        &inbox,
        "mochan-skills",
        "G7-WAIT",
        "R1",
        HandoffPhase::SubmittedWaiting,
        Some(1),
    );
    fs::write(
        st_dir.join("fake_mode.json"),
        serde_json::to_string_pretty(&json!({
            "selected": false,
            "sidebar_badge": "In progress",
            "folder": "ws"
        }))
        .unwrap(),
    )
    .unwrap();
    let diag_bg1 = diag.clone();
    let st_bg1 = st_dir.clone();
    let bg1 = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        fs::write(
            st_bg1.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "selected": false,
                "sidebar_badge": "Needs attention",
                "folder": "ws"
            }))
            .unwrap(),
        )
        .unwrap();
        append_bytes(
            &diag_bg1,
            b"2026-12-22 [UIControlTool] Owning conversation paused for a confirmation or elicitation card\n",
        );
    });
    let t0 = Instant::now();
    let code_wait = cli::run([
        "web-wait",
        "--project",
        "mochan-skills",
        "--task",
        "G7-WAIT",
        "--config",
        cfg_path.to_str().unwrap(),
        "--json",
    ]);
    bg1.join().unwrap();
    assert_eq!(code_wait, 4);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "CLI web-wait must wake via gemini_app_log_dir, elapsed={:?}",
        t0.elapsed()
    );

    // 7d) Cross-driver `ar-route web-review --driver safari` recovering in-flight GeminiApp session
    // also passes `gemini_app_log_dir` and wakes < 2s!
    let _ = seed_handoff_state(
        &st_dir,
        &ws,
        &inbox,
        "mochan-skills",
        "G7-XDRV",
        "R1",
        HandoffPhase::SubmittedWaiting,
        Some(1),
    );
    fs::write(
        st_dir.join("fake_mode.json"),
        serde_json::to_string_pretty(&json!({
            "selected": false,
            "sidebar_badge": "In progress",
            "folder": "ws"
        }))
        .unwrap(),
    )
    .unwrap();
    let diag_bg2 = diag.clone();
    let st_bg2 = st_dir.clone();
    let bg2 = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        fs::write(
            st_bg2.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "selected": false,
                "sidebar_badge": "Needs attention",
                "folder": "ws"
            }))
            .unwrap(),
        )
        .unwrap();
        append_bytes(
            &diag_bg2,
            b"2026-12-22 [UIControlTool] Owning conversation paused for a confirmation or elicitation card\n",
        );
    });
    let t1 = Instant::now();
    let code_xdrv = cli::run([
        "web-review",
        "-C",
        repo.to_str().unwrap(),
        "--project",
        "mochan-skills",
        "--task",
        "G7-XDRV",
        "--round",
        "R1",
        "--driver",
        "safari",
        "--force-web",
        "--config",
        cfg_path.to_str().unwrap(),
        "--json",
    ]);
    bg2.join().unwrap();
    assert_eq!(code_xdrv, 4);
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "cross-driver web-review recovery must wake via gemini_app_log_dir, elapsed={:?}",
        t1.elapsed()
    );

    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// R1 Fix Regressions (Fix-0, Fix-A, Fix-B): app_not_found / window_not_found,
// sticky proc_exit + capped 3 rechecks, PreClick+tmp fast exit, lockscreen guard
// ============================================================================

#[cfg(unix)]
#[test]
fn r1fix_app_not_found_and_window_not_found_vs_runtime_unavailable() {
    use ar_route::project_thread::read_project_thread;
    use ar_route::web_gemini::{WebReviewMode, WebWaitRequest, wait_web_review_detailed};
    use ar_route::web_state::read_session_state;
    use ar_route::web_state_handoff::HandoffPhase;

    // 1) list-windows returning app_not_found & get-app-state returning app_not_found / window_not_found
    //    must immediately classify as WindowNotFound -> GEMINI_APP_WINDOW_NOT_FOUND (< 2s vs 30s timeout)
    for (label, mode_json) in [
        (
            "list-app-not-found",
            json!({
                "list_error": {"code": "app_not_found", "message": "app 'com.google.GeminiMacOS' not found"}
            }),
        ),
        (
            "list-window-not-found",
            json!({
                "list_error": {"code": "window_not_found", "message": "window_not_found"}
            }),
        ),
        (
            "state-app-not-found",
            json!({
                "get_state_error": {"code": "app_not_found", "message": "app 'com.google.GeminiMacOS' not found"}
            }),
        ),
        (
            "state-window-not-found",
            json!({
                "get_state_error": {"code": "window_not_found", "message": "window not found"}
            }),
        ),
    ] {
        let tmp = make_temp_dir(label);
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        let fake_orca = tmp.join("fake-orca");
        write_chx173_fake_orca(&fake_orca, &st_dir);
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&mode_json).unwrap(),
        )
        .unwrap();
        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &fake_orca, 30, 50);
        let (spath, turn_dir, _tok, _meta) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            label,
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(1),
        );
        let t0 = Instant::now();
        let fail = wait_web_review_detailed(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: label.to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: false,
            },
        )
        .unwrap_err();
        assert_eq!(fail.exit_code, 4, "{label}");
        assert_eq!(
            fail.error_code.as_deref(),
            Some("GEMINI_APP_WINDOW_NOT_FOUND"),
            "{label}: expected GEMINI_APP_WINDOW_NOT_FOUND, got {:?}",
            fail.error_code
        );
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "{label}: must fail fast instead of waiting 30s, elapsed={:?}",
            t0.elapsed()
        );
        assert!(read_session_state(&spath).unwrap().in_progress);
        assert!(turn_dir.exists());
        assert!(
            read_project_thread(&st_dir, "mochan-skills")
                .unwrap()
                .unwrap()
                .pending_turn
                .is_some()
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // 2) runtime_unavailable (both list-windows and get-app-state) MUST stay TransientError and NOT abort!
    for (label, mode_json) in [
        (
            "list-runtime-unavail",
            json!({
                "list_error_once": {"code": "runtime_unavailable", "message": "runtime_unavailable: app_not_found transient"},
                "has_stop": true,
                "selected": true,
                "folder": "ws"
            }),
        ),
        (
            "state-runtime-unavail",
            json!({
                "get_state_error_once": {"code": "runtime_unavailable", "message": "runtime_unavailable: window_not_found transient"},
                "has_stop": true,
                "selected": true,
                "folder": "ws"
            }),
        ),
    ] {
        let tmp = make_temp_dir(label);
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        let fake_orca = tmp.join("fake-orca");
        write_chx173_fake_orca(&fake_orca, &st_dir);
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&mode_json).unwrap(),
        )
        .unwrap();
        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &fake_orca, 10, 50);
        let (_spath, turn_dir, tok, _meta) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            label,
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(1),
        );
        let td = turn_dir.clone();
        let tk = tok.clone();
        let bg = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            fs::write(td.join("report.md"), valid_handoff_report(&tk)).unwrap();
        });
        let out = wait_web_review_detailed(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: label.to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: false,
            },
        )
        .unwrap_or_else(|e| panic!("{label}: runtime_unavailable must not abort: {}", e.message));
        bg.join().unwrap();
        assert_eq!(out.mode, WebReviewMode::WebCompleted);
        let _ = fs::remove_dir_all(&tmp);
    }

    // 3) macOS live child exit -> list-windows returns exit 1 + app_not_found JSON -> < 3s fast exit!
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;

        let tmp = make_temp_dir("mac-exit-app-not-found");
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let logs = tmp.join("logs");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&logs).unwrap();
        append_bytes(&logs.join("diagnostic-1.log"), b"init\n");

        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id();

        let fake_orca = tmp.join("fake-orca");
        write_chx173_fake_orca(&fake_orca, &st_dir);
        fs::write(
            st_dir.join("fake_mode.json"),
            serde_json::to_string_pretty(&json!({
                "selected": true,
                "has_stop": true,
                "folder": "ws",
                "app_pid": pid
            }))
            .unwrap(),
        )
        .unwrap();

        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &fake_orca, 30, 50);
        let (spath, turn_dir, _tok, _meta) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "MAC-EXIT-ANF",
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(1),
        );

        let st_bg = st_dir.clone();
        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            fs::write(
                st_bg.join("fake_mode.json"),
                serde_json::to_string_pretty(&json!({
                    "list_error": {"code": "app_not_found", "message": "app 'com.google.GeminiMacOS' not found"}
                }))
                .unwrap(),
            )
            .unwrap();
            let _ = child.kill();
            let _ = child.wait();
        });

        let t0 = Instant::now();
        let fail = ar_route::web_gemini::wait_web_review_detailed_with_log_dir(
            &cfg,
            &WebWaitRequest {
                project: "mochan-skills".to_string(),
                task: "MAC-EXIT-ANF".to_string(),
                round: Some("R1".to_string()),
                allow_local_fallback: false,
            },
            Some(&logs),
        )
        .unwrap_err();
        killer.join().unwrap();

        assert_eq!(fail.exit_code, 4);
        assert_eq!(
            fail.error_code.as_deref(),
            Some("GEMINI_APP_WINDOW_NOT_FOUND")
        );
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "EVFILT_PROC + app_not_found must exit < 3s, elapsed={:?}",
            t0.elapsed()
        );
        assert!(read_session_state(&spath).unwrap().in_progress);
        assert!(turn_dir.exists());
        assert!(
            read_project_thread(&st_dir, "mochan-skills")
                .unwrap()
                .unwrap()
                .pending_turn
                .is_some()
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn r1fix_proc_exit_recheck_third_attempt_succeeds_and_caps_at_three() {
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering as AOrd};

    use ar_route::file_hook::{
        FileHookWaitContext, FileHookWaitUiProbe, WaitTimingPolicy,
        wait_for_file_hook_report_with_tri_wakeup,
    };
    use ar_route::project_thread::read_project_thread;
    use ar_route::router::ReviewTier;
    use ar_route::web_state::read_session_state;
    use ar_route::web_state_handoff::HandoffPhase;

    // Part 1: Initial Active + cached ESRCH proc exit + early diag probe interference ->
    // immediate post-exit probe (TransientError) + early diag probe (Active) +
    // rechecks #1 & #2 (TransientError) + recheck #3 (WindowNotFound) => exits < 3s with GEMINI_APP_WINDOW_NOT_FOUND!
    {
        let tmp = make_temp_dir("r1fix-recheck-3rd");
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let logs = tmp.join("logs");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&logs).unwrap();
        let diag = logs.join("diagnostic-1.log");
        append_bytes(&diag, b"init\n");

        let mut dead = Command::new("/usr/bin/true").spawn().unwrap();
        let dead_pid = dead.id();
        let _ = dead.wait();

        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &tmp.join("unused"), 20, 50);
        let (spath, turn_dir, _tok, meta) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "RECHECK3",
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(1),
        );
        let watcher = TriSourceWakeupWatcher::new(&turn_dir, Some(dead_pid), Some(&logs)).unwrap();
        assert!(watcher.has_pending_proc_exit());

        let policy = WaitTimingPolicy {
            watchdog_with_diag: Duration::from_secs(30),
            watchdog_without_diag: Duration::from_secs(10),
            diag_coalesce_window: Duration::from_millis(20),
            strike_confirm_interval: Duration::from_millis(80),
            stall_threshold: Duration::from_secs(5),
            stall_recheck_interval: Duration::from_secs(1),
        };

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = calls.clone();
        let diag_c = diag.clone();
        let ctx = FileHookWaitContext {
            project: "mochan-skills",
            task: "RECHECK3",
            round: "R1",
            tier: ReviewTier::Standard,
            thread_tag: "[Review:mochan-skills:RECHECK3]",
            bundle_path: None,
            last_model: Some("Carbon"),
        };

        let t0 = Instant::now();
        let err = wait_for_file_hook_report_with_tri_wakeup(
            &cfg,
            &spath,
            &ctx,
            &meta,
            Some(watcher),
            Some(FileHookWaitUiProbe::ActiveWithSidebar {
                has_stop: true,
                approval_banner: None,
                on_target_thread: true,
                cur_turns: Some(1),
                target_task_state: Some(SidebarTaskState::InProgress),
            }),
            Some(policy),
            move || {
                let n = calls_c.fetch_add(1, AOrd::SeqCst) + 1;
                if n == 1 {
                    // Immediate post-exit probe: fire an early diag signal 5ms later (due at +25ms, well before 80ms recheck #1)
                    let d = diag_c.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(5));
                        append_bytes(&d, b"2026-12-23 [AppFlow] agentModeTask: ended\n");
                    });
                    FileHookWaitUiProbe::TransientError("ipc race 0".to_string())
                } else if n == 2 {
                    // Early diag probe at ~25ms: must NOT consume recheck #1 quota or overwrite due!
                    FileHookWaitUiProbe::ActiveWithSidebar {
                        has_stop: true,
                        approval_banner: None,
                        on_target_thread: true,
                        cur_turns: Some(1),
                        target_task_state: Some(SidebarTaskState::InProgress),
                    }
                } else if n <= 4 {
                    // Recheck #1 (n=3) and Recheck #2 (n=4): still transient
                    FileHookWaitUiProbe::TransientError(format!("ipc race {n}"))
                } else {
                    // Recheck #3 (n=5): window is now gone!
                    FileHookWaitUiProbe::WindowNotFound
                }
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "GEMINI_APP_WINDOW_NOT_FOUND");
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "3rd recheck must close fast, elapsed={:?}",
            t0.elapsed()
        );
        assert_eq!(
            calls.load(AOrd::SeqCst),
            5,
            "expected 1 immediate + 1 early diag + 3 scheduled rechecks = 5 probes"
        );
        assert!(read_session_state(&spath).unwrap().in_progress);
        assert!(turn_dir.exists());
        assert!(
            read_project_thread(&st_dir, "mochan-skills")
                .unwrap()
                .unwrap()
                .pending_turn
                .is_some()
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // Part 2: All 3 scheduled rechecks return TransientError -> must cap at 3 (no 4th short recheck),
    // yet sticky `saw_proc_exit` remains true so a later watchdog probe returning WindowNotFound closes immediately!
    {
        let tmp = make_temp_dir("r1fix-recheck-cap");
        let ws = tmp.join("ws");
        let inbox = ws.join(".inbox");
        let st_dir = tmp.join("state");
        let logs = tmp.join("logs");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&st_dir).unwrap();
        fs::create_dir_all(&logs).unwrap();
        append_bytes(&logs.join("diagnostic-1.log"), b"init\n");

        let mut dead = Command::new("/usr/bin/true").spawn().unwrap();
        let dead_pid = dead.id();
        let _ = dead.wait();

        let cfg = make_chx173_web_cfg(&tmp, &st_dir, &tmp.join("unused"), 1, 50);
        let (spath, turn_dir, _tok, meta) = seed_handoff_state(
            &st_dir,
            &ws,
            &inbox,
            "mochan-skills",
            "RECHECK-CAP",
            "R1",
            HandoffPhase::SubmittedWaiting,
            Some(1),
        );
        let watcher = TriSourceWakeupWatcher::new(&turn_dir, Some(dead_pid), Some(&logs)).unwrap();
        let policy = WaitTimingPolicy {
            watchdog_with_diag: Duration::from_millis(600),
            watchdog_without_diag: Duration::from_secs(10),
            diag_coalesce_window: Duration::from_millis(20),
            strike_confirm_interval: Duration::from_millis(40),
            stall_threshold: Duration::from_secs(5),
            stall_recheck_interval: Duration::from_secs(1),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = calls.clone();
        let ctx = FileHookWaitContext {
            project: "mochan-skills",
            task: "RECHECK-CAP",
            round: "R1",
            tier: ReviewTier::Standard,
            thread_tag: "[Review:mochan-skills:RECHECK-CAP]",
            bundle_path: None,
            last_model: Some("Carbon"),
        };
        let err = wait_for_file_hook_report_with_tri_wakeup(
            &cfg,
            &spath,
            &ctx,
            &meta,
            Some(watcher),
            Some(FileHookWaitUiProbe::ActiveWithSidebar {
                has_stop: true,
                approval_banner: None,
                on_target_thread: true,
                cur_turns: Some(1),
                target_task_state: Some(SidebarTaskState::InProgress),
            }),
            Some(policy),
            move || {
                let n = calls_c.fetch_add(1, AOrd::SeqCst) + 1;
                if n <= 4 {
                    // 1 immediate + 3 scheduled rechecks = 4 TransientError probes
                    FileHookWaitUiProbe::TransientError(format!("transient {n}"))
                } else {
                    // 5th probe only arrives at watchdog (600ms later), proving cap at 3!
                    // Sticky `saw_proc_exit` closes immediately on WindowNotFound!
                    FileHookWaitUiProbe::WindowNotFound
                }
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "GEMINI_APP_WINDOW_NOT_FOUND");
        assert_eq!(
            calls.load(AOrd::SeqCst),
            5,
            "must cap short rechecks at 3 (4 probes) before watchdog probe #5"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}

#[cfg(unix)]
#[test]
fn r1fix_recovery_preclick_with_tmp_and_missing_window_returns_fast() {
    use ar_route::project_thread::read_project_thread;
    use ar_route::web_gemini::{WebWaitRequest, wait_web_review_detailed};
    use ar_route::web_state::read_session_state;
    use ar_route::web_state_handoff::{HandoffPhase, read_handoff_meta_strict};

    let tmp = make_temp_dir("r1fix-preclick-tmp");
    let ws = tmp.join("ws");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();

    let fake_orca = tmp.join("fake-orca");
    write_chx173_fake_orca(&fake_orca, &st_dir);
    fs::write(
        st_dir.join("fake_mode.json"),
        serde_json::to_string_pretty(&json!({
            "list_error": {"code": "app_not_found", "message": "app 'com.google.GeminiMacOS' not found"}
        }))
        .unwrap(),
    )
    .unwrap();

    let cfg = make_chx173_web_cfg(&tmp, &st_dir, &fake_orca, 30, 50);
    let (spath, turn_dir, _tok, _meta) = seed_handoff_state(
        &st_dir,
        &ws,
        &inbox,
        "mochan-skills",
        "PRECLICK-TMP",
        "R1",
        HandoffPhase::PreClick,
        Some(1),
    );
    fs::write(turn_dir.join("report.md.tmp"), "partial draft").unwrap();

    let t0 = Instant::now();
    let fail = wait_web_review_detailed(
        &cfg,
        &WebWaitRequest {
            project: "mochan-skills".to_string(),
            task: "PRECLICK-TMP".to_string(),
            round: Some("R1".to_string()),
            allow_local_fallback: false,
        },
    )
    .unwrap_err();
    assert_eq!(fail.exit_code, 4);
    assert_eq!(
        fail.error_code.as_deref(),
        Some("GEMINI_APP_WINDOW_NOT_FOUND")
    );
    assert!(
        fail.message.contains("bound Gemini.app window is not open"),
        "expected neutral missing-window message without claiming process exit, got: {}",
        fail.message
    );
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "PreClick+tmp+missing window must return fast (< 3s vs 30s timeout), elapsed={:?}",
        t0.elapsed()
    );
    assert!(read_session_state(&spath).unwrap().in_progress);
    assert_eq!(
        read_handoff_meta_strict(&spath).unwrap().unwrap().phase,
        HandoffPhase::SubmittedWaiting
    );
    assert!(turn_dir.exists());
    assert!(
        read_project_thread(&st_dir, "mochan-skills")
            .unwrap()
            .unwrap()
            .pending_turn
            .is_some()
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
#[test]
fn r1fix_window_missing_without_proc_exit_mid_wait_keeps_waiting() {
    use ar_route::file_hook::{
        FileHookWaitContext, FileHookWaitUiProbe, WaitTimingPolicy,
        wait_for_file_hook_report_with_tri_wakeup,
    };
    use ar_route::router::ReviewTier;
    use ar_route::web_state_handoff::HandoffPhase;

    let tmp = make_temp_dir("r1fix-lockscreen");
    let ws = tmp.join("ws");
    let inbox = ws.join(".inbox");
    let st_dir = tmp.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&st_dir).unwrap();

    let cfg = make_chx173_web_cfg(&tmp, &st_dir, &tmp.join("unused"), 1, 50);
    let (spath, _turn_dir, _tok, meta) = seed_handoff_state(
        &st_dir,
        &ws,
        &inbox,
        "mochan-skills",
        "LOCKSCREEN",
        "R1",
        HandoffPhase::SubmittedWaiting,
        Some(1),
    );
    let policy = WaitTimingPolicy {
        watchdog_with_diag: Duration::from_secs(30),
        watchdog_without_diag: Duration::from_millis(80),
        diag_coalesce_window: Duration::from_millis(40),
        strike_confirm_interval: Duration::from_millis(40),
        stall_threshold: Duration::from_secs(5),
        stall_recheck_interval: Duration::from_secs(1),
    };
    let ctx = FileHookWaitContext {
        project: "mochan-skills",
        task: "LOCKSCREEN",
        round: "R1",
        tier: ReviewTier::Standard,
        thread_tag: "[Review:mochan-skills:LOCKSCREEN]",
        bundle_path: None,
        last_model: Some("Carbon"),
    };

    let t0 = Instant::now();
    let err = wait_for_file_hook_report_with_tri_wakeup(
        &cfg,
        &spath,
        &ctx,
        &meta,
        None,
        Some(FileHookWaitUiProbe::ActiveWithSidebar {
            has_stop: true,
            approval_banner: None,
            on_target_thread: true,
            cur_turns: Some(1),
            target_task_state: Some(SidebarTaskState::InProgress),
        }),
        Some(policy),
        || FileHookWaitUiProbe::WindowNotFound,
    )
    .unwrap_err();
    assert_eq!(err.code, "GEMINI_APP_WINDOW_NOT_FOUND");
    assert!(
        t0.elapsed() >= Duration::from_millis(900),
        "mid-wait WindowNotFound without proc_exit must wait until overall_deadline (1s), elapsed={:?}",
        t0.elapsed()
    );
    let _ = fs::remove_dir_all(&tmp);
}
