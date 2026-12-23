use std::collections::BTreeSet;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use linear_issues_probe::chat_ax_safety::{
    K_CG_WINDOW_LIST_OPTS, PidIdentity, RichPillAxOps, execute_rich_pill_append,
    select_orca_pid_from_candidates,
};
#[cfg(unix)]
use linear_issues_probe::chat_inject::{AddToChatInputV1, NativeChatInjector, execute_add_to_chat};
#[cfg(unix)]
use linear_issues_probe::chat_target::ResolvedTarget;
#[cfg(unix)]
use linear_issues_probe::model::ProbeErrorCode;
use linear_issues_probe::subprocess::Clock;
#[cfg(unix)]
use linear_issues_probe::subprocess::{ProcessOutput, SubprocessRunner};
#[cfg(unix)]
use rusqlite::Connection;
#[cfg(unix)]
use serde_json::json;

struct FakeClock {
    now: Mutex<Instant>,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            now: Mutex::new(Instant::now()),
        }
    }
    fn advance(&self, d: Duration) {
        *self.now.lock().unwrap() += d;
    }
}

impl Clock for FakeClock {
    fn now_instant(&self) -> Instant {
        *self.now.lock().unwrap()
    }
    fn now_epoch_ms(&self) -> i64 {
        1_700_000_000_000
    }
    fn sleep(&self, d: Duration) {
        self.advance(d);
    }
}

#[test]
fn f4_cg_window_list_opts_and_pid_selection_six_branches() {
    assert_eq!(K_CG_WINDOW_LIST_OPTS, (1 << 0) | (1 << 4));

    let vis = |xs: &[i32]| xs.iter().copied().collect::<BTreeSet<i32>>();

    // 1. expected_pid ConfirmedOrca & visible -> Ok(expected)
    assert_eq!(
        select_orca_pid_from_candidates(Some(10), &vis(&[10, 20]), |p| {
            if p == 10 || p == 20 {
                PidIdentity::ConfirmedOrca
            } else {
                PidIdentity::ConfirmedExitedOrOther
            }
        }),
        Ok(10)
    );

    // 2. expected_pid ConfirmedOrca & NOT visible -> orca_not_running (no fallback to 20)
    assert_eq!(
        select_orca_pid_from_candidates(Some(10), &vis(&[20]), |p| {
            if p == 10 || p == 20 {
                PidIdentity::ConfirmedOrca
            } else {
                PidIdentity::ConfirmedExitedOrOther
            }
        }),
        Err("orca_not_running")
    );

    // 3. expected_pid Unknown -> fail-closed orca_not_running (MUST NOT fall back to 20)
    assert_eq!(
        select_orca_pid_from_candidates(Some(10), &vis(&[20]), |p| {
            if p == 10 {
                PidIdentity::Unknown
            } else {
                PidIdentity::ConfirmedOrca
            }
        }),
        Err("orca_not_running")
    );

    // 4. expected_pid ConfirmedExitedOrOther -> falls back to sole visible ConfirmedOrca
    assert_eq!(
        select_orca_pid_from_candidates(Some(10), &vis(&[20, 30]), |p| match p {
            20 => PidIdentity::ConfirmedOrca,
            _ => PidIdentity::ConfirmedExitedOrOther,
        }),
        Ok(20)
    );

    // 5. No visible ConfirmedOrca -> orca_not_running
    assert_eq!(
        select_orca_pid_from_candidates(None, &vis(&[20]), |_| PidIdentity::ConfirmedExitedOrOther),
        Err("orca_not_running")
    );

    // 6. Multiple visible ConfirmedOrca without expected_pid -> ambiguous_orca_window
    assert_eq!(
        select_orca_pid_from_candidates(None, &vis(&[20, 30]), |_| PidIdentity::ConfirmedOrca),
        Err("ambiguous_orca_window")
    );
}

struct MockRichOps<'a> {
    clock: &'a FakeClock,
    focus_requests: usize,
    keystrokes_sent: Vec<String>,
    focus_checks: usize,
    ready_on_check: Option<usize>,
    stall_on_first_check: Option<Duration>,
    second_check_ready: bool,
    window_focused: bool,
    value: String,
}

impl<'a> MockRichOps<'a> {
    fn new(clock: &'a FakeClock, initial: &str) -> Self {
        Self {
            clock,
            focus_requests: 0,
            keystrokes_sent: Vec::new(),
            focus_checks: 0,
            ready_on_check: Some(1),
            stall_on_first_check: None,
            second_check_ready: true,
            window_focused: true,
            value: initial.to_string(),
        }
    }
}

impl RichPillAxOps for MockRichOps<'_> {
    fn request_focus_and_end(&mut self, _end_utf16: isize) {
        self.focus_requests += 1;
    }
    fn is_editor_focused_at_end(&mut self, _end_utf16: isize) -> bool {
        self.focus_checks += 1;
        if self.focus_checks == 1
            && let Some(d) = self.stall_on_first_check
        {
            self.clock.advance(d);
        }
        if let Some(target_check) = self.ready_on_check {
            if self.focus_checks < target_check {
                return false;
            }
            if self.focus_checks == target_check {
                return true;
            }
            return self.second_check_ready;
        }
        false
    }
    fn verify_db_and_unchanged_value(&mut self) -> Result<(), &'static str> {
        Ok(())
    }
    fn is_target_window_focused(&mut self) -> bool {
        self.window_focused
    }
    fn send_keystrokes(&mut self, suffix: &str) -> Result<(), &'static str> {
        self.keystrokes_sent.push(suffix.to_string());
        self.value.push_str(suffix);
        Ok(())
    }
    fn read_current_value(&mut self) -> Result<String, &'static str> {
        Ok(self.value.clone())
    }
}

#[test]
fn f2_f3_rich_pill_append_five_timing_and_guard_branches() {
    // 1. Delayed focus ready on 3rd readback within 150ms -> single request_focus_and_end, succeeds
    let clk1 = FakeClock::new();
    let mut ops1 = MockRichOps::new(&clk1, "@bot fix");
    ops1.ready_on_check = Some(3);
    assert_eq!(
        execute_rich_pill_append("@bot fix", "CHX-132", &clk1, &mut ops1),
        Ok(())
    );
    assert_eq!(ops1.focus_requests, 1);
    assert_eq!(ops1.keystrokes_sent, vec![" CHX-132 "]);

    // 2. Single AX stall exceeds 150ms deadline even though ready=true -> rejected, 0 keystrokes
    let clk2 = FakeClock::new();
    let mut ops2 = MockRichOps::new(&clk2, "@bot fix");
    ops2.stall_on_first_check = Some(Duration::from_millis(151));
    assert_eq!(
        execute_rich_pill_append("@bot fix", "CHX-132", &clk2, &mut ops2),
        Err("rich_draft_preserve_guard")
    );
    assert_eq!(ops2.focus_requests, 1);
    assert!(ops2.keystrokes_sent.is_empty());

    // 3. Focus never settles within 150ms -> rejected, 0 keystrokes
    let clk3 = FakeClock::new();
    let mut ops3 = MockRichOps::new(&clk3, "@bot fix");
    ops3.ready_on_check = None;
    assert_eq!(
        execute_rich_pill_append("@bot fix", "CHX-132", &clk3, &mut ops3),
        Err("rich_draft_preserve_guard")
    );
    assert_eq!(ops3.focus_requests, 1);
    assert!(ops3.keystrokes_sent.is_empty());

    // 4. Editor loses focus or caret moves after DB verify -> rejected, 0 keystrokes
    let clk4 = FakeClock::new();
    let mut ops4 = MockRichOps::new(&clk4, "@bot fix");
    ops4.second_check_ready = false;
    assert_eq!(
        execute_rich_pill_append("@bot fix", "CHX-132", &clk4, &mut ops4),
        Err("rich_draft_preserve_guard")
    );
    assert!(ops4.keystrokes_sent.is_empty());

    // 5. Target window is not focused before first keystroke -> rejected, 0 keystrokes
    let clk5 = FakeClock::new();
    let mut ops5 = MockRichOps::new(&clk5, "@bot fix");
    ops5.window_focused = false;
    assert_eq!(
        execute_rich_pill_append("@bot fix", "CHX-132", &clk5, &mut ops5),
        Err("rich_draft_preserve_guard")
    );
    assert!(ops5.keystrokes_sent.is_empty());
}

#[cfg(unix)]
const LEAF_R3: &str = "33333333-3333-4333-a333-123456abcdef";

#[cfg(unix)]
fn temp_r3_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("linear-issues-r3-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("profiles/local-default")).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

#[cfg(unix)]
fn write_r3_db(dir: &Path, is_terminal: bool) {
    let db = dir.join("profiles/local-default/profile-state.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE profile_state_document_parts_meta (domain TEXT PRIMARY KEY, revision INTEGER NOT NULL, legacy_revision INTEGER);
         CREATE TABLE profile_state_document_parts (domain TEXT NOT NULL, part_key TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY (domain, part_key));",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO profile_state_document_parts_meta (domain, revision, legacy_revision) VALUES ('workspaceSession', 1, NULL)",
        [],
    )
    .unwrap();
    let wk = "wk-r3";
    let mut parts: Vec<(serde_json::Value, serde_json::Value)> = vec![
        (json!(["activeWorktreeId"]), json!(wk)),
        (json!(["activeTabIdByWorktree", wk]), json!("tab-r3")),
    ];
    if is_terminal {
        parts.push((
            json!(["unifiedTabs", wk]),
            json!([{"id": "tab-r3", "worktreeId": wk, "contentType": "terminal", "entityId": "ent-r3"}]),
        ));
        parts.push((
            json!(["terminalLayoutsByTabId", "ent-r3"]),
            json!({"activeLeafId": LEAF_R3}),
        ));
    } else {
        parts.push((
            json!(["unifiedTabs", wk]),
            json!([{"id": "tab-r3", "worktreeId": wk, "contentType": "agent-session", "entityId": "sess-r3"}]),
        ));
    }
    for (k, v) in parts {
        conn.execute(
            "INSERT INTO profile_state_document_parts (domain, part_key, payload) VALUES ('workspaceSession', ?1, ?2)",
            rusqlite::params![k.to_string(), v.to_string()],
        )
        .unwrap();
    }
}

#[cfg(unix)]
struct CliFallbackRunner(AtomicUsize);

#[cfg(unix)]
impl SubprocessRunner for CliFallbackRunner {
    fn run(
        &self,
        _program: &str,
        args: &[&str],
        _env: &[(&str, &str)],
        _stdin: Option<&[u8]>,
        _timeout: Duration,
    ) -> Result<ProcessOutput, ProbeErrorCode> {
        self.0.fetch_add(1, Ordering::SeqCst);
        if args.get(1) == Some(&"list") {
            Ok(ProcessOutput {
                status_code: Some(0),
                stdout: json!({
                    "ok": true,
                    "result": {
                        "terminals": [{
                            "handle": "cli-r3-term",
                            "tabId": "ent-r3",
                            "leafId": LEAF_R3,
                            "isActive": true
                        }]
                    }
                })
                .to_string()
                .into_bytes(),
                stderr: Vec::new(),
            })
        } else {
            Ok(ProcessOutput {
                status_code: Some(0),
                stdout: json!({"ok": true, "result": {"send": {"accepted": true}}})
                    .to_string()
                    .into_bytes(),
                stderr: Vec::new(),
            })
        }
    }
}

#[cfg(unix)]
struct CapturingChatInjector {
    seen_pid: Mutex<Option<Option<i32>>>,
}

#[cfg(unix)]
impl NativeChatInjector for CapturingChatInjector {
    fn inject_native_chat(
        &self,
        _profile_db: &Path,
        _target: &ResolvedTarget,
        expected_pid: Option<i32>,
        _identifier: &str,
        _clock: &dyn Clock,
    ) -> Result<(), &'static str> {
        *self.seen_pid.lock().unwrap() = Some(expected_pid);
        Ok(())
    }
}

#[cfg(unix)]
#[test]
fn f5_socket_endpoint_rejects_symlink_and_regular_file_then_falls_back_to_cli() {
    // 1. Symlink pointing to a real listening Unix socket MUST NOT be connected; falls back to CLI.
    let dir_sym = temp_r3_dir("sock-symlink");
    write_r3_db(&dir_sym, true);
    let real_sock = dir_sym.join("real.sock");
    let link_sock = dir_sym.join("link.sock");
    let listener = UnixListener::bind(&real_sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    symlink(&real_sock, &link_sock).unwrap();
    let rt_path = dir_sym.join("orca-runtime.json");
    fs::write(
        &rt_path,
        json!({
            "runtimeId": "rt-sym",
            "pid": std::process::id(),
            "authToken": "tok-sym",
            "transports": [{"kind": "unix", "endpoint": link_sock.to_string_lossy()}]
        })
        .to_string(),
    )
    .unwrap();
    fs::set_permissions(&rt_path, fs::Permissions::from_mode(0o600)).unwrap();

    let accepted = std::sync::Arc::new(AtomicBool::new(false));
    let accepted_bg = std::sync::Arc::clone(&accepted);
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let stop_bg = std::sync::Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::SeqCst) {
            if listener.accept().is_ok() {
                accepted_bg.store(true, Ordering::SeqCst);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });

    let runner1 = CliFallbackRunner(AtomicUsize::new(0));
    let inj1 = CapturingChatInjector {
        seen_pid: Mutex::new(None),
    };
    let clk1 = FakeClock::new();
    let out1 = execute_add_to_chat(
        &AddToChatInputV1 {
            identifier: "CHX-132".into(),
            orca_bin: Some("/fake/orca".into()),
            user_data_dir: Some(dir_sym.to_string_lossy().into_owned()),
        },
        &dir_sym,
        &runner1,
        &clk1,
        &inj1,
    );
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
    assert!(
        !accepted.load(Ordering::SeqCst),
        "must not connect through symlinked socket"
    );
    assert!(out1.ok, "expected pre-write CLI fallback ok, got {out1:?}");
    assert_eq!(runner1.0.load(Ordering::SeqCst), 2);
    let _ = fs::remove_dir_all(&dir_sym);

    // 2. Regular non-socket file at endpoint MUST be rejected and fall back to CLI.
    let dir_file = temp_r3_dir("sock-regular-file");
    write_r3_db(&dir_file, true);
    let reg_file = dir_file.join("not-a-socket");
    fs::write(&reg_file, b"plain").unwrap();
    fs::set_permissions(&reg_file, fs::Permissions::from_mode(0o600)).unwrap();
    let rt_file = dir_file.join("orca-runtime.json");
    fs::write(
        &rt_file,
        json!({
            "runtimeId": "rt-file",
            "pid": std::process::id(),
            "authToken": "tok-file",
            "transports": [{"kind": "unix", "endpoint": reg_file.to_string_lossy()}]
        })
        .to_string(),
    )
    .unwrap();
    fs::set_permissions(&rt_file, fs::Permissions::from_mode(0o600)).unwrap();

    let runner2 = CliFallbackRunner(AtomicUsize::new(0));
    let inj2 = CapturingChatInjector {
        seen_pid: Mutex::new(None),
    };
    let clk2 = FakeClock::new();
    let out2 = execute_add_to_chat(
        &AddToChatInputV1 {
            identifier: "CHX-132".into(),
            orca_bin: Some("/fake/orca".into()),
            user_data_dir: Some(dir_file.to_string_lossy().into_owned()),
        },
        &dir_file,
        &runner2,
        &clk2,
        &inj2,
    );
    assert!(
        out2.ok,
        "expected CLI fallback ok for regular file endpoint, got {out2:?}"
    );
    assert_eq!(runner2.0.load(Ordering::SeqCst), 2);
    let _ = fs::remove_dir_all(&dir_file);
}

#[cfg(unix)]
#[test]
fn f5_read_expected_pid_works_without_transports_field() {
    let dir = temp_r3_dir("pid-no-transports");
    write_r3_db(&dir, false);
    let rt_path = dir.join("orca-runtime.json");
    fs::write(
        &rt_path,
        json!({"runtimeId": "rt-only-pid", "pid": 42424}).to_string(),
    )
    .unwrap();
    fs::set_permissions(&rt_path, fs::Permissions::from_mode(0o600)).unwrap();

    let runner = CliFallbackRunner(AtomicUsize::new(0));
    let inj = CapturingChatInjector {
        seen_pid: Mutex::new(None),
    };
    let clk = FakeClock::new();
    let out = execute_add_to_chat(
        &AddToChatInputV1 {
            identifier: "CHX-132".into(),
            orca_bin: Some("/fake/orca".into()),
            user_data_dir: Some(dir.to_string_lossy().into_owned()),
        },
        &dir,
        &runner,
        &clk,
        &inj,
    );
    assert!(out.ok);
    assert_eq!(*inj.seen_pid.lock().unwrap(), Some(Some(42424)));
    let _ = fs::remove_dir_all(&dir);
}
