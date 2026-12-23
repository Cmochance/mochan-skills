use std::fs;
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use linear_issues_probe::chat_inject::{
    AddToChatInputV1, NativeChatInjector, execute_add_to_chat, sanitized_chat_error_message,
};
use linear_issues_probe::chat_target::{
    DraftStructure, ResolvedTarget, append_identifier_to_draft, classify_editor_children,
    extract_clean_plain_draft, is_valid_leaf_uuid, make_pane_key, normalize_ax_label,
    resolve_active_profile_db, resolve_active_target_from_db, resolve_orca_user_data_dir,
    valid_profile_id, validate_issue_identifier, verify_plain_readback, verify_rich_readback,
    verify_target_unchanged,
};
use linear_issues_probe::model::ProbeErrorCode;
use linear_issues_probe::subprocess::{Clock, ProcessOutput, SubprocessRunner};
use rusqlite::Connection;
use serde_json::{Value, json};

const LEAF_CHAT: &str = "11111111-1111-4111-a111-abcdef123456";
const LEAF_TERM: &str = "22222222-2222-4222-b222-fedcba654321";

fn temp_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let p = std::env::temp_dir().join(format!(
        "linear-issues-add-chat-{prefix}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).expect("create temp dir");
    p
}

struct TestClock;
impl Clock for TestClock {
    fn now_instant(&self) -> Instant {
        Instant::now()
    }
    fn now_epoch_ms(&self) -> i64 {
        1_700_000_000_000
    }
    fn sleep(&self, _d: Duration) {}
}

type RunnerFn = Box<dyn Fn(&str, &[&str]) -> Result<ProcessOutput, ProbeErrorCode> + Send + Sync>;
type CallLog = Arc<Mutex<Vec<(String, Vec<String>)>>>;

struct MockRunner {
    calls: CallLog,
    handler: RunnerFn,
}

impl MockRunner {
    fn new(handler: RunnerFn) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            handler,
        }
    }
    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl SubprocessRunner for MockRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        _env_overrides: &[(&str, &str)],
        _stdin_bytes: Option<&[u8]>,
        _timeout: Duration,
    ) -> Result<ProcessOutput, ProbeErrorCode> {
        self.calls.lock().unwrap().push((
            program.to_string(),
            args.iter().map(|s| (*s).to_string()).collect(),
        ));
        (self.handler)(program, args)
    }
}

struct MockChatInjector {
    calls: AtomicUsize,
    result: Mutex<Result<(), &'static str>>,
}

impl MockChatInjector {
    fn new(res: Result<(), &'static str>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            result: Mutex::new(res),
        }
    }
    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl NativeChatInjector for MockChatInjector {
    fn inject_native_chat(
        &self,
        _profile_db: &Path,
        _target: &ResolvedTarget,
        _expected_pid: Option<i32>,
        _identifier: &str,
        _clock: &dyn Clock,
    ) -> Result<(), &'static str> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.result.lock().unwrap()
    }
}

fn create_profile_db_parts(
    user_data_dir: &Path,
    profile_id: &str,
    revision: u64,
    parts: &[(&[&str], Value)],
) -> PathBuf {
    let profile_dir = user_data_dir.join("profiles").join(profile_id);
    fs::create_dir_all(&profile_dir).expect("create profile dir");
    let db_path = profile_dir.join("profile-state.db");
    let conn = Connection::open(&db_path).expect("open sqlite db");
    conn.execute_batch(
        "CREATE TABLE profile_state_documents (domain TEXT PRIMARY KEY, revision INTEGER NOT NULL, payload TEXT NOT NULL);
         CREATE TABLE profile_state_document_parts_meta (domain TEXT PRIMARY KEY, revision INTEGER NOT NULL, legacy_revision INTEGER NOT NULL);
         CREATE TABLE profile_state_document_parts (domain TEXT NOT NULL, part_key TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY (domain, part_key));",
    )
    .expect("create tables");
    conn.execute(
        "INSERT INTO profile_state_documents (domain, revision, payload) VALUES ('workspaceSession', ?1, '{}')",
        [revision as i64],
    )
    .expect("insert doc");
    conn.execute(
        "INSERT INTO profile_state_document_parts_meta (domain, revision, legacy_revision) VALUES ('workspaceSession', ?1, ?1)",
        [revision as i64],
    )
    .expect("insert parts meta");
    for (key_path, val) in parts {
        let key_json = serde_json::to_string(key_path).unwrap();
        let val_json = serde_json::to_string(val).unwrap();
        conn.execute(
            "INSERT INTO profile_state_document_parts (domain, part_key, payload) VALUES ('workspaceSession', ?1, ?2)",
            rusqlite::params![key_json, val_json],
        )
        .expect("insert part");
    }
    db_path
}

#[test]
fn validate_issue_identifier_rejects_control_chars_whitespace_and_invalid_formats() {
    assert_eq!(validate_issue_identifier("CHX-132"), Ok("CHX-132".into()));
    assert_eq!(validate_issue_identifier("A1-1"), Ok("A1-1".into()));
    assert_eq!(
        validate_issue_identifier("ABCDEFGHIJKLMNOP-1234567890"),
        Ok("ABCDEFGHIJKLMNOP-1234567890".into())
    );

    for bad in [
        "",
        " CHX-132",
        "CHX-132 ",
        "\nCHX-128",
        "CHX-128\n",
        "CHX-\n128",
        "CHX-128\r",
        "CHX-128\t",
        "chx-128",
        "1HX-128",
        "CHX-128-2",
        "CHX-",
        "-128",
        "\x1b[31mCHX-128",
        "CHX-128\x7f",
        "ABCDEFGHIJKLMNOPQ-1",
        "CHX-12345678901",
    ] {
        assert_eq!(
            validate_issue_identifier(bad),
            Err("invalid_identifier"),
            "must reject {bad:?}"
        );
    }
}

#[test]
fn leaf_uuid_pane_key_and_profile_id_validation() {
    assert!(is_valid_leaf_uuid(LEAF_CHAT));
    assert!(!is_valid_leaf_uuid(&LEAF_CHAT.to_uppercase()));
    assert!(!is_valid_leaf_uuid("not-a-uuid"));
    assert!(!is_valid_leaf_uuid("11111111-1111-9111-8111-111111111111"));

    assert_eq!(
        make_pane_key("tab-1", LEAF_TERM),
        Some(format!("tab-1:{LEAF_TERM}"))
    );
    assert_eq!(make_pane_key("tab:1", LEAF_TERM), None);
    assert_eq!(make_pane_key("", LEAF_TERM), None);
    assert_eq!(make_pane_key("tab-1", "bad-leaf"), None);

    assert!(valid_profile_id("local-default"));
    assert!(!valid_profile_id("."));
    assert!(!valid_profile_id(".."));
    assert!(!valid_profile_id("../escape"));
    assert!(!valid_profile_id("a/b"));
}

#[test]
fn depth2_sqlite_parts_resolution_and_security_boundaries() {
    let dir = temp_dir("sqlite-parts");
    let wk = "wk-local-1";
    let db = create_profile_db_parts(
        &dir,
        "local-default",
        10,
        &[
            (&["activeWorkspaceExecutionHostId"], json!("local")),
            (&["activeWorktreeId"], json!(wk)),
            (&["activeGroupIdByWorktree", wk], json!("grp-1")),
            (
                &["tabGroups", wk],
                json!([{"id": "grp-1", "activeTabId": "tab-term-1", "recentTabIds": ["tab-term-1"]}]),
            ),
            (&["tabGroupLayouts", wk], json!({"type": "leaf"})),
            (
                &["unifiedTabs", wk],
                json!([{
                    "id": "tab-term-1",
                    "worktreeId": wk,
                    "contentType": "terminal",
                    "viewMode": "chat",
                    "entityId": "ent-term-1"
                }]),
            ),
            (
                &["terminalLayoutsByTabId", "ent-term-1"],
                json!({
                    "activeLeafId": LEAF_TERM,
                    "chatLeafId": LEAF_CHAT
                }),
            ),
        ],
    );

    // Split terminal with viewMode=chat but activeLeafId != chatLeafId -> PlainTerminal
    let resolved = resolve_active_target_from_db(&db).expect("resolve plain terminal");
    assert_eq!(
        resolved,
        ResolvedTarget::PlainTerminal {
            revision: 10,
            worktree_id: wk.to_string(),
            group_id: "grp-1".to_string(),
            tab_id: "tab-term-1".to_string(),
            entity_id: "ent-term-1".to_string(),
            active_leaf_id: LEAF_TERM.to_string(),
            pane_key: format!("ent-term-1:{LEAF_TERM}"),
        }
    );
    assert_eq!(verify_target_unchanged(&db, &resolved), Ok(()));

    // Switch activeLeafId to chatLeafId -> NativeChat and verify_target_unchanged detects drift!
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE profile_state_document_parts SET payload = ?1 WHERE part_key = ?2",
        rusqlite::params![
            json!({"activeLeafId": LEAF_CHAT, "chatLeafId": LEAF_CHAT}).to_string(),
            json!(["terminalLayoutsByTabId", "ent-term-1"]).to_string(),
        ],
    )
    .unwrap();
    assert_eq!(
        verify_target_unchanged(&db, &resolved),
        Err("target_changed")
    );
    let chat_resolved = resolve_active_target_from_db(&db).expect("resolve terminal chat");
    assert!(matches!(chat_resolved, ResolvedTarget::NativeChat { .. }));

    // Illegal leaf UUID -> terminal_layout_unavailable
    conn.execute(
        "UPDATE profile_state_document_parts SET payload = ?1 WHERE part_key = ?2",
        rusqlite::params![
            json!({"activeLeafId": "not-uuid", "chatLeafId": LEAF_CHAT}).to_string(),
            json!(["terminalLayoutsByTabId", "ent-term-1"]).to_string(),
        ],
    )
    .unwrap();
    assert_eq!(
        resolve_active_target_from_db(&db),
        Err("terminal_layout_unavailable")
    );

    // Remote execution host -> remote_workspace_unsupported
    conn.execute(
        "UPDATE profile_state_document_parts SET payload = ?1 WHERE part_key = ?2",
        rusqlite::params![
            json!("remote-ssh-1").to_string(),
            json!(["activeWorkspaceExecutionHostId"]).to_string(),
        ],
    )
    .unwrap();
    assert_eq!(
        resolve_active_target_from_db(&db),
        Err("remote_workspace_unsupported")
    );

    // Non-chat tab (editor) -> no_active_chat
    conn.execute(
        "UPDATE profile_state_document_parts SET payload = ?1 WHERE part_key = ?2",
        rusqlite::params![
            json!("local").to_string(),
            json!(["activeWorkspaceExecutionHostId"]).to_string(),
        ],
    )
    .unwrap();
    conn.execute(
        "UPDATE profile_state_document_parts SET payload = ?1 WHERE part_key = ?2",
        rusqlite::params![
            json!([{"id": "tab-term-1", "worktreeId": wk, "contentType": "editor", "entityId": "ed-1"}]).to_string(),
            json!(["unifiedTabs", wk]).to_string(),
        ],
    )
    .unwrap();
    assert_eq!(resolve_active_target_from_db(&db), Err("no_active_chat"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn profile_resolution_rejects_traversal_and_symlinks_and_missing_db_does_zero_writes() {
    let dir = temp_dir("profile-sec");
    fs::create_dir_all(dir.join("profiles/local-default")).unwrap();

    // ParentDir in explicit user_data_dir rejected
    assert_eq!(
        resolve_orca_user_data_dir(Some("/tmp/a/../b"), Path::new("/tmp")),
        Err("session_state_unavailable")
    );

    // Invalid activeProfileId ("..") rejected
    fs::write(
        dir.join("orca-profile-index.json"),
        r#"{"activeProfileId":".."}"#,
    )
    .unwrap();
    assert_eq!(resolve_active_profile_db(&dir), Err("invalid_profile"));

    // Symlinked profiles dir rejected on unix
    #[cfg(unix)]
    {
        let sym_root = temp_dir("profile-symlink");
        let outside = temp_dir("profile-outside");
        fs::create_dir_all(outside.join("local-default")).unwrap();
        fs::write(outside.join("local-default/profile-state.db"), b"").unwrap();
        symlink(&outside, sym_root.join("profiles")).unwrap();
        assert_eq!(
            resolve_active_profile_db(&sym_root),
            Err("session_state_unavailable")
        );
        let _ = fs::remove_dir_all(&sym_root);
        let _ = fs::remove_dir_all(&outside);
    }

    // Missing DB -> execute_add_to_chat fails with zero runner/injector calls
    let empty_dir = temp_dir("missing-db");
    let runner = MockRunner::new(Box::new(|_, _| panic!("must not spawn subprocess")));
    let injector = MockChatInjector::new(Ok(()));
    let out = execute_add_to_chat(
        &AddToChatInputV1 {
            identifier: "CHX-132".into(),
            orca_bin: Some("/fake/orca".into()),
            user_data_dir: Some(empty_dir.to_string_lossy().into_owned()),
        },
        &empty_dir,
        &runner,
        &TestClock,
        &injector,
    );
    assert!(!out.ok);
    assert_eq!(
        out.diagnostic_code.as_deref(),
        Some("session_state_unavailable")
    );
    assert_eq!(runner.call_count(), 0);
    assert_eq!(injector.count(), 0);

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&empty_dir);
}

#[cfg(unix)]
fn write_runtime_json(user_data_dir: &Path, socket_path: &Path, runtime_id: &str, token: &str) {
    let runtime_path = user_data_dir.join("orca-runtime.json");
    let body = json!({
        "runtimeId": runtime_id,
        "pid": std::process::id(),
        "authToken": token,
        "transports": [{"kind": "unix", "endpoint": socket_path.to_string_lossy()}]
    });
    fs::write(&runtime_path, serde_json::to_string(&body).unwrap()).unwrap();
    fs::set_permissions(&runtime_path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(unix)]
fn setup_terminal_fixture(prefix: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = temp_dir(prefix);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let wk = "wk-term-1";
    let db = create_profile_db_parts(
        &dir,
        "local-default",
        7,
        &[
            (&["activeWorkspaceExecutionHostId"], json!("local")),
            (&["activeWorktreeId"], json!(wk)),
            (&["activeGroupIdByWorktree", wk], json!("grp-1")),
            (
                &["tabGroups", wk],
                json!([{"id": "grp-1", "activeTabId": "tab-1", "recentTabIds": ["tab-1"]}]),
            ),
            (&["tabGroupLayouts", wk], json!({"type": "leaf"})),
            (
                &["unifiedTabs", wk],
                json!([{
                    "id": "tab-1",
                    "worktreeId": wk,
                    "contentType": "terminal",
                    "entityId": "ent-1"
                }]),
            ),
            (
                &["terminalLayoutsByTabId", "ent-1"],
                json!({"activeLeafId": LEAF_TERM}),
            ),
        ],
    );
    let sock_path = dir.join("orca.sock");
    (dir, db, sock_path)
}

#[cfg(unix)]
#[test]
fn terminal_socket_three_frames_with_keepalive_and_enter_false() {
    let (dir, _db, sock_path) = setup_terminal_fixture("sock-ok");
    let runtime_id = "rt-123";
    let token = "secret-test-tok";
    write_runtime_json(&dir, &sock_path, runtime_id, token);

    let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
    let received_frames = Arc::new(Mutex::new(Vec::<Value>::new()));
    let frames_clone = Arc::clone(&received_frames);
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();

        // Frame 1: terminal.resolvePane
        reader.read_line(&mut line).unwrap();
        let f1: Value = serde_json::from_str(&line).unwrap();
        frames_clone.lock().unwrap().push(f1.clone());
        writeln!(stream, "{{\"_keepalive\":true}}").unwrap();
        writeln!(
            stream,
            "{}",
            json!({
                "id": "resolve-pane-1",
                "ok": true,
                "_meta": {"runtimeId": runtime_id},
                "result": {
                    "terminal": {
                        "handle": "term-handle-42",
                        "connected": true,
                        "tabId": "ent-1",
                        "leafId": LEAF_TERM,
                        "executionHostId": "local"
                    }
                }
            })
        )
        .unwrap();

        // Frame 2: terminal.resolveActive
        line.clear();
        reader.read_line(&mut line).unwrap();
        let f2: Value = serde_json::from_str(&line).unwrap();
        frames_clone.lock().unwrap().push(f2.clone());
        writeln!(
            stream,
            "{}",
            json!({
                "id": "resolve-active-2",
                "ok": true,
                "_meta": {"runtimeId": runtime_id},
                "result": {"handle": "term-handle-42"}
            })
        )
        .unwrap();

        // Frame 3: terminal.send
        line.clear();
        reader.read_line(&mut line).unwrap();
        let f3: Value = serde_json::from_str(&line).unwrap();
        frames_clone.lock().unwrap().push(f3.clone());
        writeln!(
            stream,
            "{}",
            json!({
                "id": "send-3",
                "ok": true,
                "_meta": {"runtimeId": runtime_id},
                "result": {"send": {"accepted": true}}
            })
        )
        .unwrap();
    });

    let runner = MockRunner::new(Box::new(|_, _| panic!("CLI fallback must not run")));
    let injector = MockChatInjector::new(Ok(()));
    let out = execute_add_to_chat(
        &AddToChatInputV1 {
            identifier: "CHX-132".into(),
            orca_bin: Some("/fake/orca".into()),
            user_data_dir: Some(dir.to_string_lossy().into_owned()),
        },
        &dir,
        &runner,
        &TestClock,
        &injector,
    );
    server.join().unwrap();

    assert!(out.ok, "expected ok, got {out:?}");
    assert_eq!(out.target_kind.as_deref(), Some("terminal"));
    assert_eq!(runner.call_count(), 0);
    let frames = received_frames.lock().unwrap();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["id"], "resolve-pane-1");
    assert_eq!(frames[0]["method"], "terminal.resolvePane");
    assert_eq!(frames[1]["id"], "resolve-active-2");
    assert_eq!(frames[1]["method"], "terminal.resolveActive");
    assert_eq!(frames[2]["id"], "send-3");
    assert_eq!(frames[2]["method"], "terminal.send");
    assert_eq!(frames[2]["params"]["text"], "CHX-132 ");
    assert_eq!(frames[2]["params"]["enter"], false);
    assert_eq!(frames[2]["params"]["interrupt"], false);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn terminal_socket_disconnect_after_send3_returns_write_unconfirmed_with_zero_cli_fallback() {
    let (dir, _db, sock_path) = setup_terminal_fixture("sock-drop");
    let runtime_id = "rt-drop";
    write_runtime_json(&dir, &sock_path, runtime_id, "tok-drop");

    let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        writeln!(
            stream,
            "{}",
            json!({
                "id": "resolve-pane-1",
                "ok": true,
                "_meta": {"runtimeId": runtime_id},
                "result": {
                    "terminal": {
                        "handle": "term-handle-99",
                        "connected": true,
                        "tabId": "ent-1",
                        "leafId": LEAF_TERM
                    }
                }
            })
        )
        .unwrap();

        line.clear();
        reader.read_line(&mut line).unwrap();
        writeln!(
            stream,
            "{}",
            json!({
                "id": "resolve-active-2",
                "ok": true,
                "_meta": {"runtimeId": runtime_id},
                "result": {"handle": "term-handle-99"}
            })
        )
        .unwrap();

        // Receive send-3 and immediately drop socket without replying!
        line.clear();
        reader.read_line(&mut line).unwrap();
        drop(reader);
        drop(stream);
    });

    let runner = MockRunner::new(Box::new(|_, _| {
        panic!("must NOT fall back to CLI after send-3 was dispatched")
    }));
    let injector = MockChatInjector::new(Ok(()));
    let out = execute_add_to_chat(
        &AddToChatInputV1 {
            identifier: "CHX-132".into(),
            orca_bin: Some("/fake/orca".into()),
            user_data_dir: Some(dir.to_string_lossy().into_owned()),
        },
        &dir,
        &runner,
        &TestClock,
        &injector,
    );
    server.join().unwrap();

    assert!(!out.ok);
    assert_eq!(out.diagnostic_code.as_deref(), Some("write_unconfirmed"));
    assert_eq!(runner.call_count(), 0);
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn terminal_cli_fallback_runs_only_when_socket_unavailable_before_write() {
    let (dir, _db, _sock_path) = setup_terminal_fixture("cli-fallback");
    // No orca-runtime.json -> socket unavailable before write -> CLI fallback permitted
    let runner = MockRunner::new(Box::new(|_prog, args| {
        if args.get(1) == Some(&"list") {
            assert!(args.contains(&"--include-visual-layouts"));
            Ok(ProcessOutput {
                status_code: Some(0),
                stdout: json!({
                    "ok": true,
                    "result": {
                        "terminals": [{
                            "handle": "cli-term-7",
                            "tabId": "ent-1",
                            "leafId": LEAF_TERM,
                            "isActive": true
                        }]
                    }
                })
                .to_string()
                .into_bytes(),
                stderr: Vec::new(),
            })
        } else if args.get(1) == Some(&"send") {
            assert!(args.contains(&"--terminal"));
            assert!(args.contains(&"cli-term-7"));
            assert!(args.contains(&"CHX-132 "));
            assert!(!args.contains(&"--enter"));
            Ok(ProcessOutput {
                status_code: Some(0),
                stdout: json!({"ok": true, "result": {"send": {"accepted": true}}})
                    .to_string()
                    .into_bytes(),
                stderr: Vec::new(),
            })
        } else {
            panic!("unexpected args {args:?}");
        }
    }));
    let injector = MockChatInjector::new(Ok(()));
    let out = execute_add_to_chat(
        &AddToChatInputV1 {
            identifier: "CHX-132".into(),
            orca_bin: Some("/fake/orca".into()),
            user_data_dir: Some(dir.to_string_lossy().into_owned()),
        },
        &dir,
        &runner,
        &TestClock,
        &injector,
    );
    assert!(out.ok, "expected CLI fallback ok, got {out:?}");
    assert_eq!(out.target_kind.as_deref(), Some("terminal"));
    assert_eq!(runner.call_count(), 2);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn draft_protection_placeholder_pill_whitelist_and_exact_readback() {
    assert_eq!(normalize_ax_label("  Ask anything...  "), "Ask anything");
    assert_eq!(normalize_ax_label("Ask anything…"), "Ask anything");

    // Empty editor with placeholder when AXNumberOfCharacters == 0 -> treated as empty
    assert_eq!(
        extract_clean_plain_draft("Ask anything…", Some(0), Some("Ask anything..."), &[]),
        ""
    );
    assert_eq!(extract_clean_plain_draft("\n", Some(0), None, &[]), "");

    // User literally typed the placeholder text (AXNumberOfCharacters > 0) -> MUST NOT clear!
    assert_eq!(
        extract_clean_plain_draft(
            "Ask anything...",
            Some(15),
            Some("Ask anything..."),
            &["Ask anything...".into()]
        ),
        "Ask anything..."
    );

    // Append spacing rules
    assert_eq!(
        append_identifier_to_draft("", "CHX-132"),
        ("CHX-132 ".into(), "CHX-132 ".into())
    );
    assert_eq!(
        append_identifier_to_draft("Fix ", "CHX-132"),
        ("Fix CHX-132 ".into(), "CHX-132 ".into())
    );
    assert_eq!(
        append_identifier_to_draft("Fix", "CHX-132"),
        ("Fix CHX-132 ".into(), " CHX-132 ".into())
    );

    // Exact readback rejects false positive when existing draft already contained CHX-128 / CHX-1280
    assert!(!verify_plain_readback(
        "See CHX-1280",
        "See CHX-1280 CHX-128 "
    ));
    assert!(verify_plain_readback(
        "See CHX-1280 CHX-128 ",
        "See CHX-1280 CHX-128 "
    ));
    assert!(!verify_rich_readback(
        "See CHX-128",
        "See CHX-128",
        " CHX-128 "
    ));
    assert!(verify_rich_readback(
        "See CHX-128",
        "See CHX-128 CHX-128 ",
        " CHX-128 "
    ));

    // Four pill classes (non-AXStaticText nested inside paragraph) classify as RichWithPills;
    // truncated or read-error classifies as UnverifiedOrComplex; plain AXStaticText -> PlainTextVerified
    assert_eq!(
        classify_editor_children("hello", &["AXStaticText"], false, false),
        DraftStructure::PlainTextVerified
    );
    assert_eq!(
        classify_editor_children("hello", &["AXStaticText", "AXGroup"], false, false),
        DraftStructure::RichWithPills
    );
    assert_eq!(
        classify_editor_children("hello", &["AXImage"], false, false),
        DraftStructure::RichWithPills
    );
    assert_eq!(
        classify_editor_children("hello", &["AXButton"], false, false),
        DraftStructure::RichWithPills
    );
    assert_eq!(
        classify_editor_children("hello \u{fffc}", &["AXStaticText"], false, false),
        DraftStructure::RichWithPills
    );
    assert_eq!(
        classify_editor_children("hello", &["AXStaticText"], true, false),
        DraftStructure::UnverifiedOrComplex
    );
    assert_eq!(
        classify_editor_children("hello", &["AXStaticText"], false, true),
        DraftStructure::UnverifiedOrComplex
    );

    // Sanitized error messages never echo unknown tokens
    assert!(!sanitized_chat_error_message("rich_draft_preserve_guard").is_empty());
    assert_eq!(
        sanitized_chat_error_message("leaked_secret_token"),
        sanitized_chat_error_message("probe_failed")
    );
}
