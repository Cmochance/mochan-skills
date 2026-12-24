#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{Value, json};

use host_bridge_probe::ax_safety::{
    ComposerAxBackend, DraftStructure, FOCUS_SETTLE_TIMEOUT, PidIdentity, READBACK_POLL_TIMEOUT,
    RichPillAxOps, append_text_to_draft, classify_editor_children, encode_char_utf16_units,
    execute_rich_pill_append, extract_clean_plain_draft, poll_plain_readback,
    select_orca_pid_from_candidates, validate_composer_append_text,
};
use host_bridge_probe::bridge_client::call_daemon;
use host_bridge_probe::bridge_daemon::BridgeDaemon;
use host_bridge_probe::protocol::{AxChannelStatusV1, Clock, ComposerInspectionV1, SystemClock};
use host_bridge_probe::session_db::{
    read_session_topology, resolve_composer_target, verify_composer_target_unchanged,
};

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("hb-ax-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        Self(fs::canonicalize(&p).unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct FakeClock {
    origin: Instant,
    elapsed: Mutex<Duration>,
}
impl FakeClock {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            elapsed: Mutex::new(Duration::ZERO),
        }
    }
    fn advance(&self, d: Duration) {
        *self.elapsed.lock().unwrap() += d;
    }
}
impl Clock for FakeClock {
    fn now_instant(&self) -> Instant {
        self.origin + *self.elapsed.lock().unwrap()
    }
    fn now_epoch_ms(&self) -> u64 {
        1_700_000_000_000 + u64::try_from(self.elapsed.lock().unwrap().as_millis()).unwrap_or(0)
    }
    fn sleep(&self, d: Duration) {
        self.advance(d);
    }
}

fn setup_profile_db(user_data_dir: &Path, profile_id: &str) -> PathBuf {
    let dir = user_data_dir.join("profiles").join(profile_id);
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("profile-state.db");
    let _ = fs::remove_file(&db);
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE profile_state_documents (domain TEXT PRIMARY KEY, revision INTEGER NOT NULL, payload TEXT NOT NULL);
         CREATE TABLE profile_state_document_parts_meta (domain TEXT PRIMARY KEY, revision INTEGER NOT NULL, legacy_revision INTEGER);
         CREATE TABLE profile_state_document_parts (domain TEXT NOT NULL, part_key TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(domain, part_key));",
    )
    .unwrap();
    db
}

fn write_profile_index(user_data_dir: &Path, active_id: &str) {
    fs::write(
        user_data_dir.join("orca-profile-index.json"),
        serde_json::to_vec(&json!({ "activeProfileId": active_id })).unwrap(),
    )
    .unwrap();
}

fn put_part(conn: &Connection, keys: &[&str], val: &Value) {
    let key = serde_json::to_string(&json!(keys)).unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO profile_state_document_parts (domain, part_key, payload) VALUES ('workspaceSession', ?1, ?2)",
        [key, serde_json::to_string(val).unwrap()],
    )
    .unwrap();
}

#[test]
fn session_db_parts_legacy_corrupt_nulls_remote_terminal_leaf_and_profile_switch() {
    let tmp = TempDir::new("db");
    let db1 = setup_profile_db(tmp.path(), "local-default");
    write_profile_index(tmp.path(), "local-default");

    // 1. Parts-only (no legacy doc row) with valid native chat.
    {
        let conn = Connection::open(&db1).unwrap();
        conn.execute(
            "INSERT INTO profile_state_document_parts_meta (domain, revision, legacy_revision) VALUES ('workspaceSession', 7, NULL)",
            [],
        )
        .unwrap();
        put_part(&conn, &["activeWorktreeId"], &json!("wt-1"));
        put_part(&conn, &["activeGroupIdByWorktree", "wt-1"], &json!("g-1"));
        put_part(
            &conn,
            &["tabGroups", "wt-1"],
            &json!([{"id": "g-1", "activeTabId": "t-1"}]),
        );
        put_part(
            &conn,
            &["tabGroupLayouts", "wt-1"],
            &json!({"type": "leaf"}),
        );
        put_part(
            &conn,
            &["unifiedTabs", "wt-1"],
            &json!([{"id": "t-1", "entityId": "e-1", "contentType": "agent-session", "worktreeId": "wt-1"}]),
        );
    }
    let topo = read_session_topology(tmp.path()).unwrap();
    assert_eq!(topo.source_kind, "parts");
    assert_eq!(topo.revision, 7);
    assert_eq!(topo.execution_host_id, "local");
    assert!(topo.is_single_native_chat_group);
    assert_eq!(topo.active_tab.as_ref().unwrap().target_kind, "native_chat");
    let target = resolve_composer_target(tmp.path()).unwrap();
    assert_eq!(target.profile_id, "local-default");

    // 2. Switching activeProfileId dynamically before write triggers target_changed!
    let db2 = setup_profile_db(tmp.path(), "work-profile");
    {
        let conn = Connection::open(&db2).unwrap();
        conn.execute(
            "INSERT INTO profile_state_documents (domain, revision, payload) VALUES ('workspaceSession', 3, ?1)",
            [serde_json::to_string(&json!({
                "activeWorktreeId": "wt-1",
                "activeGroupIdByWorktree": {"wt-1": "g-1"},
                "tabGroups": {"wt-1": [{"id": "g-1", "activeTabId": "t-1"}]},
                "tabGroupLayouts": {"wt-1": {"type": "leaf"}},
                "unifiedTabs": {"wt-1": [{"id": "t-1", "entityId": "e-1", "contentType": "agent-session", "worktreeId": "wt-1"}]}
            })).unwrap()],
        ).unwrap();
    }
    write_profile_index(tmp.path(), "work-profile");
    assert_eq!(
        verify_composer_target_unchanged(tmp.path(), &target),
        Err("target_changed"),
        "switching activeProfileId must invalidate prior target even with identical IDs"
    );
    write_profile_index(tmp.path(), "local-default");

    // 3. legacy_revision IS NULL with pr >= dr still uses parts; corrupt parts fails WITHOUT falling back to legacy.
    {
        let conn = Connection::open(&db1).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO profile_state_documents (domain, revision, payload) VALUES ('workspaceSession', 5, '{}')",
            [],
        ).unwrap();
        conn.execute(
            "UPDATE profile_state_document_parts SET payload = '{broken' WHERE part_key = '[\"activeWorktreeId\"]'",
            [],
        ).unwrap();
    }
    assert_eq!(
        read_session_topology(tmp.path()),
        Err("session_state_unavailable")
    );

    // 4. Explicit null containers, dangling group, split <2 groups, unknown layout, remote workspace/tab.
    let reset_parts = |doc: Value| {
        let conn = Connection::open(&db1).unwrap();
        conn.execute("DELETE FROM profile_state_document_parts", [])
            .unwrap();
        conn.execute("DELETE FROM profile_state_document_parts_meta", [])
            .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO profile_state_documents (domain, revision, payload) VALUES ('workspaceSession', 10, ?1)",
            [serde_json::to_string(&doc).unwrap()],
        ).unwrap();
    };

    // Explicit null tabGroups -> session_state_unavailable.
    reset_parts(json!({"activeWorktreeId": "wt-1", "tabGroups": {"wt-1": null}}));
    assert_eq!(
        read_session_topology(tmp.path()),
        Err("session_state_unavailable")
    );

    // Explicit null tabGroupLayouts -> layout_kind == "unknown" & is_single_native_chat_group == false.
    reset_parts(json!({
        "activeWorktreeId": "wt-1",
        "tabGroups": {"wt-1": []},
        "tabGroupLayouts": {"wt-1": null},
        "activeTabIdByWorktree": {"wt-1": "t-1"},
        "unifiedTabs": {"wt-1": [{"id": "t-1", "entityId": "e-1", "contentType": "agent-session"}]}
    }));
    let unk = read_session_topology(tmp.path()).unwrap();
    assert_eq!(unk.layout_kind, "unknown");
    assert!(!unk.is_single_native_chat_group);
    assert_eq!(resolve_composer_target(tmp.path()), Err("no_active_chat"));

    // Split with <2 groups -> no_active_chat.
    reset_parts(json!({
        "activeWorktreeId": "wt-1",
        "activeGroupIdByWorktree": {"wt-1": "g-1"},
        "tabGroups": {"wt-1": [{"id": "g-1", "activeTabId": "t-1"}]},
        "tabGroupLayouts": {"wt-1": {"type": "split"}},
        "unifiedTabs": {"wt-1": [{"id": "t-1", "entityId": "e-1", "contentType": "agent-session"}]}
    }));
    assert_eq!(resolve_composer_target(tmp.path()), Err("no_active_chat"));

    // Dangling activeGroupId -> no_active_chat.
    reset_parts(json!({
        "activeWorktreeId": "wt-1",
        "activeGroupIdByWorktree": {"wt-1": "g-missing"},
        "tabGroups": {"wt-1": [{"id": "g-1", "activeTabId": "t-1"}]},
        "tabGroupLayouts": {"wt-1": {"type": "leaf"}},
        "unifiedTabs": {"wt-1": [{"id": "t-1", "entityId": "e-1", "contentType": "agent-session"}]}
    }));
    assert_eq!(resolve_composer_target(tmp.path()), Err("no_active_chat"));

    // Remote workspace AND remote tab both rejected.
    reset_parts(json!({
        "activeWorkspaceExecutionHostId": "remote-ssh-1",
        "activeWorktreeId": "wt-1",
        "activeGroupIdByWorktree": {"wt-1": "g-1"},
        "tabGroups": {"wt-1": [{"id": "g-1", "activeTabId": "t-1"}]},
        "tabGroupLayouts": {"wt-1": {"type": "leaf"}},
        "unifiedTabs": {"wt-1": [{"id": "t-1", "entityId": "e-1", "contentType": "agent-session"}]}
    }));
    assert_eq!(
        resolve_composer_target(tmp.path()),
        Err("remote_workspace_unsupported")
    );

    reset_parts(json!({
        "activeWorkspaceExecutionHostId": "local",
        "activeWorktreeId": "wt-1",
        "activeGroupIdByWorktree": {"wt-1": "g-1"},
        "tabGroups": {"wt-1": [{"id": "g-1", "activeTabId": "t-1"}]},
        "tabGroupLayouts": {"wt-1": {"type": "leaf"}},
        "unifiedTabs": {"wt-1": [{"id": "t-1", "entityId": "e-1", "contentType": "agent-session", "executionHostId": "remote-host"}]}
    }));
    assert_eq!(
        resolve_composer_target(tmp.path()),
        Err("remote_workspace_unsupported")
    );

    // Terminal chat tab: missing layout or equal invalid leaf UUIDs -> terminal_layout_unavailable; valid equal UUID -> accepted!
    let valid_uuid = "11111111-2222-4333-8444-555555555555";
    let other_uuid = "aaaaaaaa-bbbb-4ccc-9ddd-eeeeeeeeeeee";
    reset_parts(json!({
        "activeWorktreeId": "wt-1",
        "activeGroupIdByWorktree": {"wt-1": "g-1"},
        "tabGroups": {"wt-1": [{"id": "g-1", "activeTabId": "t-1"}]},
        "tabGroupLayouts": {"wt-1": {"type": "leaf"}},
        "unifiedTabs": {"wt-1": [{"id": "t-1", "entityId": "e-term", "contentType": "terminal", "viewMode": "chat"}]},
        "terminalLayoutsByTabId": {"e-term": {"activeLeafId": "not-a-uuid", "chatLeafId": "not-a-uuid"}}
    }));
    assert_eq!(
        resolve_composer_target(tmp.path()),
        Err("terminal_layout_unavailable")
    );

    reset_parts(json!({
        "activeWorktreeId": "wt-1",
        "activeGroupIdByWorktree": {"wt-1": "g-1"},
        "tabGroups": {"wt-1": [{"id": "g-1", "activeTabId": "t-1"}]},
        "tabGroupLayouts": {"wt-1": {"type": "leaf"}},
        "unifiedTabs": {"wt-1": [{"id": "t-1", "entityId": "e-term", "contentType": "terminal", "viewMode": "chat"}]},
        "terminalLayoutsByTabId": {"e-term": {"activeLeafId": other_uuid, "chatLeafId": valid_uuid}}
    }));
    assert_eq!(resolve_composer_target(tmp.path()), Err("no_active_chat"));

    reset_parts(json!({
        "activeWorktreeId": "wt-1",
        "activeGroupIdByWorktree": {"wt-1": "g-1"},
        "tabGroups": {"wt-1": [{"id": "g-1", "activeTabId": "t-1"}]},
        "tabGroupLayouts": {"wt-1": {"type": "leaf"}},
        "unifiedTabs": {"wt-1": [{"id": "t-1", "entityId": "e-term", "contentType": "terminal", "viewMode": "chat"}]},
        "terminalLayoutsByTabId": {"e-term": {"activeLeafId": valid_uuid, "chatLeafId": valid_uuid}}
    }));
    assert!(resolve_composer_target(tmp.path()).is_ok());
}

#[test]
fn ax_validation_classification_placeholder_emoji_and_pid_selection() {
    // Text validation rejects control, newline, bidi, empty, >512 bytes.
    assert_eq!(
        validate_composer_append_text("hello world 😀"),
        Ok("hello world 😀")
    );
    for bad in [
        "",
        "a\nb",
        "a\rb",
        "a\tb",
        "a\x00b",
        "a\x7fb",
        "a\u{2028}b",
        "a\u{202e}b",
        "a\u{feff}b",
    ] {
        assert_eq!(
            validate_composer_append_text(bad),
            Err("invalid_params"),
            "should reject {bad:?}"
        );
    }
    let too_long = "x".repeat(513);
    assert_eq!(
        validate_composer_append_text(&too_long),
        Err("invalid_params")
    );

    // Non-BMP emoji UTF-16 surrogate pair length == 2.
    let (units, len) = encode_char_utf16_units('😀');
    assert_eq!(len, 2);
    assert_eq!(units, [0xD83D, 0xDE00]);

    // Confirmed empty placeholder stripped cleanly so append does not include placeholder text.
    let clean = extract_clean_plain_draft("Ask anything...", Some(0), Some("Ask anything…"), &[]);
    assert_eq!(clean, "");
    let (full, _) = append_text_to_draft(&clean, "CHX-133", false);
    assert_eq!(full, "CHX-133");

    // Strict 3-way classification: unknown role / truncated / read_error -> UnverifiedOrComplex.
    assert_eq!(
        classify_editor_children("plain", &["AXStaticText"], false, false),
        DraftStructure::PlainTextVerified
    );
    assert_eq!(
        classify_editor_children("hi \u{fffc}", &["AXStaticText", "AXButton"], false, false),
        DraftStructure::RichWithPills
    );
    assert_eq!(
        classify_editor_children("hi", &["AXStaticText", "AXTable"], false, false),
        DraftStructure::UnverifiedOrComplex
    );
    assert_eq!(
        classify_editor_children("hi", &["AXStaticText"], true, false),
        DraftStructure::UnverifiedOrComplex
    );
    assert_eq!(
        classify_editor_children("hi", &["AXStaticText"], false, true),
        DraftStructure::UnverifiedOrComplex
    );

    // PID selection safety.
    let visible = BTreeSet::from([10, 20]);
    assert_eq!(
        select_orca_pid_from_candidates(Some(99), &visible, |p| match p {
            99 => PidIdentity::ConfirmedOrca,
            10 => PidIdentity::ConfirmedOrca,
            _ => PidIdentity::ConfirmedExitedOrOther,
        }),
        Err("orca_not_running"),
        "confirmed expected Orca PID that is not visible must not fall through"
    );
    assert_eq!(
        select_orca_pid_from_candidates(None, &visible, |_| PidIdentity::ConfirmedOrca),
        Err("ambiguous_orca_window")
    );
}

#[test]
fn rich_pill_timing_pre_keystroke_selection_guard_and_mid_typing_focus_loss() {
    struct MockRichOps<'a> {
        clock: &'a FakeClock,
        settle_delay: Duration,
        window_focused_checks: Vec<bool>,
        end_focus_checks: Vec<bool>,
        editor_focus_checks: Vec<bool>,
        readback_delay: Duration,
        readback_val: String,
        sent_chars: Vec<char>,
    }
    impl RichPillAxOps for MockRichOps<'_> {
        fn request_focus_and_end(&mut self, _end_utf16: isize) {}
        fn is_editor_focused_at_end(&mut self, _end_utf16: isize) -> bool {
            if !self.settle_delay.is_zero() {
                let d = self.settle_delay;
                self.settle_delay = Duration::ZERO;
                self.clock.advance(d);
            }
            if !self.end_focus_checks.is_empty() {
                self.end_focus_checks.remove(0)
            } else {
                true
            }
        }
        fn verify_db_and_unchanged_value(&mut self) -> Result<(), &'static str> {
            Ok(())
        }
        fn is_target_window_focused(&mut self) -> bool {
            if !self.window_focused_checks.is_empty() {
                self.window_focused_checks.remove(0)
            } else {
                true
            }
        }
        fn is_editor_focused(&mut self) -> bool {
            if !self.editor_focus_checks.is_empty() {
                self.editor_focus_checks.remove(0)
            } else {
                true
            }
        }
        fn send_char_keystroke(&mut self, ch: char) -> Result<(), &'static str> {
            self.sent_chars.push(ch);
            Ok(())
        }
        fn read_current_value(&mut self) -> Result<String, &'static str> {
            if !self.readback_delay.is_zero() {
                let d = self.readback_delay;
                self.readback_delay = Duration::ZERO;
                self.clock.advance(d);
            }
            Ok(self.readback_val.clone())
        }
    }

    // 1. Late settle success (> 150ms) rejected with 0 keystrokes.
    let c1 = FakeClock::new();
    let mut ops1 = MockRichOps {
        clock: &c1,
        settle_delay: FOCUS_SETTLE_TIMEOUT + Duration::from_millis(5),
        window_focused_checks: vec![true],
        end_focus_checks: vec![true, true],
        editor_focus_checks: vec![true],
        readback_delay: Duration::ZERO,
        readback_val: "a\u{fffc}bc".to_string(),
        sent_chars: Vec::new(),
    };
    assert_eq!(
        execute_rich_pill_append("a\u{fffc}", "bc", &c1, &mut ops1),
        Err("rich_draft_preserve_guard")
    );
    assert!(ops1.sent_chars.is_empty());

    // 2. Cursor moved / non-empty selection after DB check -> rejected BEFORE first char (0 keystrokes).
    let c2 = FakeClock::new();
    let mut ops2 = MockRichOps {
        clock: &c2,
        settle_delay: Duration::ZERO,
        window_focused_checks: vec![true],
        end_focus_checks: vec![true, false], // settled, then moved before first char!
        editor_focus_checks: vec![true],
        readback_delay: Duration::ZERO,
        readback_val: "a\u{fffc}bc".to_string(),
        sent_chars: Vec::new(),
    };
    assert_eq!(
        execute_rich_pill_append("a\u{fffc}", "bc", &c2, &mut ops2),
        Err("rich_draft_preserve_guard")
    );
    assert!(
        ops2.sent_chars.is_empty(),
        "must send 0 keystrokes when caret moved before first char"
    );

    // 3. Focus lost before 2nd char -> stops immediately after 1st char with write_unconfirmed.
    let c3 = FakeClock::new();
    let mut ops3 = MockRichOps {
        clock: &c3,
        settle_delay: Duration::ZERO,
        window_focused_checks: vec![true, false],
        end_focus_checks: vec![true, true],
        editor_focus_checks: vec![true],
        readback_delay: Duration::ZERO,
        readback_val: "a\u{fffc}abc".to_string(),
        sent_chars: Vec::new(),
    };
    assert_eq!(
        execute_rich_pill_append("a\u{fffc}", "abc", &c3, &mut ops3),
        Err("write_unconfirmed")
    );
    assert_eq!(
        ops3.sent_chars,
        vec!['a'],
        "must stop before 2nd char on mid-typing focus loss"
    );

    // 4. Late readback success (> 300ms) rejected for both rich and plain readback.
    let c4 = FakeClock::new();
    let mut ops4 = MockRichOps {
        clock: &c4,
        settle_delay: Duration::ZERO,
        window_focused_checks: vec![true, true],
        end_focus_checks: vec![true, true],
        editor_focus_checks: vec![true],
        readback_delay: READBACK_POLL_TIMEOUT + Duration::from_millis(10),
        readback_val: "a\u{fffc}x".to_string(),
        sent_chars: Vec::new(),
    };
    assert_eq!(
        execute_rich_pill_append("a\u{fffc}", "x", &c4, &mut ops4),
        Err("write_unconfirmed")
    );

    let c5 = FakeClock::new();
    let mut delayed = true;
    let plain_res = poll_plain_readback(&c5, "ok", || {
        if delayed {
            delayed = false;
            c5.advance(READBACK_POLL_TIMEOUT + Duration::from_millis(10));
        }
        Ok("ok".to_string())
    });
    assert_eq!(plain_res, Err("write_unconfirmed"));
}

#[test]
fn concurrent_composer_append_enforces_mutex_bridge_busy() {
    struct BlockingAxBackend {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }
    impl ComposerAxBackend for BlockingAxBackend {
        fn status(&self, _expected_pid: Option<i32>) -> AxChannelStatusV1 {
            AxChannelStatusV1 {
                supported: true,
                trusted: true,
                orca_running: true,
                error_code: None,
            }
        }
        fn inspect_composer(
            &self,
            _user_data_dir: &Path,
            _expected_pid: Option<i32>,
            _clock: &dyn Clock,
        ) -> Result<ComposerInspectionV1, &'static str> {
            Ok(ComposerInspectionV1 {
                profile_id: "local-default".into(),
                target_worktree_id: "wt-1".into(),
                target_tab_id: "t-1".into(),
                draft_kind: "empty".into(),
                utf16_len: 0,
                has_pills: false,
                focused: true,
            })
        }
        fn append_to_composer(
            &self,
            _user_data_dir: &Path,
            _expected_pid: Option<i32>,
            text: &str,
            _ensure_leading_space: bool,
            _clock: &dyn Clock,
        ) -> Result<ComposerInspectionV1, &'static str> {
            self.entered.wait();
            self.release.wait();
            Ok(ComposerInspectionV1 {
                profile_id: "local-default".into(),
                target_worktree_id: "wt-1".into(),
                target_tab_id: "t-1".into(),
                draft_kind: "plain_text".into(),
                utf16_len: text.encode_utf16().count(),
                has_pills: false,
                focused: true,
            })
        }
    }

    let tmp = TempDir::new("mutex");
    let state_dir = tmp.path().join("state");
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let backend = Arc::new(BlockingAxBackend {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });

    let mut daemon = BridgeDaemon::bind_with_backend(
        tmp.path().to_path_buf(),
        &state_dir,
        true,
        backend,
        Arc::new(SystemClock),
    )
    .unwrap();
    let shutdown = daemon.shutdown_handle();
    let d_th = thread::spawn(move || daemon.serve_until_shutdown());

    let sd1 = state_dir.clone();
    let t1 = thread::spawn(move || {
        call_daemon(
            &sd1,
            "ax.appendToComposer",
            Some(json!({"text": "first"})),
            Duration::from_secs(3),
            true,
            &SystemClock,
        )
    });

    // Wait until t1 is inside append_to_composer holding composer_write_lock.
    entered.wait();
    let r2 = call_daemon(
        &state_dir,
        "ax.appendToComposer",
        Some(json!({"text": "second"})),
        Duration::from_secs(2),
        true,
        &SystemClock,
    );
    release.wait();
    let r1 = t1.join().unwrap();

    assert!(r1.is_ok(), "first append must succeed: {r1:?}");
    assert_eq!(
        r2,
        Err(host_bridge_probe::bridge_client::DaemonCallError::Protocol(
            "bridge_busy",
            None
        )),
        "concurrent second append must immediately get bridge_busy"
    );

    shutdown.store(true, Ordering::SeqCst);
    let _ = d_th.join();
}
