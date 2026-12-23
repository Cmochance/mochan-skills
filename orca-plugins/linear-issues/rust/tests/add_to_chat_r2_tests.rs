use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use linear_issues_probe::chat_ax_safety::{
    K_CG_WINDOW_LIST_OPTS, PidIdentity, RichPillAxOps, execute_rich_pill_append,
    select_orca_pid_from_candidates,
};
use linear_issues_probe::chat_inject::{AddToChatInputV1, NativeChatInjector, execute_add_to_chat};
use linear_issues_probe::chat_target::{
    ResolvedTarget, resolve_active_target_from_db, verify_target_unchanged,
};
use linear_issues_probe::model::ProbeErrorCode;
use linear_issues_probe::subprocess::{Clock, ProcessOutput, SubprocessRunner};
use rusqlite::Connection;
use serde_json::{Value, json};

const LEAF_CHAT: &str = "11111111-1111-4111-a111-abcdef123456";
const LEAF_TERM: &str = "22222222-2222-4222-b222-fedcba654321";

fn make_temp_user_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("linear-issues-r2-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("profiles/local-default")).expect("create profile dir");
    dir
}

struct FlexibleDbBuilder {
    dir: PathBuf,
    db_path: PathBuf,
    create_docs_table: bool,
    doc_row: Option<(i64, String)>,
    create_parts_tables: bool,
    parts_meta: Option<(i64, Option<i64>)>,
    raw_parts: Vec<(String, String)>,
    extra_sql: Vec<String>,
}

impl FlexibleDbBuilder {
    fn new(tag: &str) -> Self {
        let dir = make_temp_user_dir(tag);
        let db_path = dir.join("profiles/local-default/profile-state.db");
        Self {
            dir,
            db_path,
            create_docs_table: true,
            doc_row: None,
            create_parts_tables: true,
            parts_meta: None,
            raw_parts: Vec::new(),
            extra_sql: Vec::new(),
        }
    }

    fn without_docs_table(mut self) -> Self {
        self.create_docs_table = false;
        self
    }

    fn doc_row(mut self, revision: i64, payload: Value) -> Self {
        self.doc_row = Some((revision, payload.to_string()));
        self
    }

    fn parts_meta(mut self, revision: i64, legacy_revision: Option<i64>) -> Self {
        self.parts_meta = Some((revision, legacy_revision));
        self
    }

    fn part(mut self, key: &[&str], val: Value) -> Self {
        self.raw_parts
            .push((serde_json::to_string(&json!(key)).unwrap(), val.to_string()));
        self
    }

    fn part_raw(mut self, key: &[&str], raw_payload: &str) -> Self {
        self.raw_parts.push((
            serde_json::to_string(&json!(key)).unwrap(),
            raw_payload.to_string(),
        ));
        self
    }

    fn extra_sql(mut self, sql: &str) -> Self {
        self.extra_sql.push(sql.to_string());
        self
    }

    fn build(self) -> (PathBuf, PathBuf) {
        let conn = Connection::open(&self.db_path).expect("open sqlite db");
        if self.create_docs_table {
            conn.execute_batch(
                "CREATE TABLE profile_state_documents (domain TEXT PRIMARY KEY, revision INTEGER NOT NULL, payload TEXT NOT NULL);",
            )
            .expect("create docs table");
        }
        if let Some((rev, payload)) = self.doc_row {
            conn.execute(
                "INSERT INTO profile_state_documents (domain, revision, payload) VALUES ('workspaceSession', ?1, ?2)",
                rusqlite::params![rev, payload],
            )
            .expect("insert doc row");
        }
        if self.create_parts_tables {
            conn.execute_batch(
                "CREATE TABLE profile_state_document_parts_meta (domain TEXT PRIMARY KEY, revision INTEGER NOT NULL, legacy_revision INTEGER);
                 CREATE TABLE profile_state_document_parts (domain TEXT NOT NULL, part_key TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY (domain, part_key));",
            )
            .expect("create parts tables");
        }
        if let Some((rev, legacy)) = self.parts_meta {
            conn.execute(
                "INSERT INTO profile_state_document_parts_meta (domain, revision, legacy_revision) VALUES ('workspaceSession', ?1, ?2)",
                rusqlite::params![rev, legacy],
            )
            .expect("insert parts meta");
        }
        for (k, v) in self.raw_parts {
            conn.execute(
                "INSERT INTO profile_state_document_parts (domain, part_key, payload) VALUES ('workspaceSession', ?1, ?2)",
                rusqlite::params![k, v],
            )
            .expect("insert part");
        }
        for sql in self.extra_sql {
            conn.execute_batch(&sql).expect("run extra sql");
        }
        (self.dir, self.db_path)
    }
}

struct ZeroCallRunner(AtomicUsize);
impl ZeroCallRunner {
    fn new() -> Self {
        Self(AtomicUsize::new(0))
    }
    fn calls(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}
impl SubprocessRunner for ZeroCallRunner {
    fn run(
        &self,
        _program: &str,
        _args: &[&str],
        _env: &[(&str, &str)],
        _stdin: Option<&[u8]>,
        _timeout: Duration,
    ) -> Result<ProcessOutput, ProbeErrorCode> {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("subprocess must not be called on rejected target");
    }
}

struct ZeroCallInjector(AtomicUsize);
impl ZeroCallInjector {
    fn new() -> Self {
        Self(AtomicUsize::new(0))
    }
    fn calls(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}
impl NativeChatInjector for ZeroCallInjector {
    fn inject_native_chat(
        &self,
        _profile_db: &Path,
        _target: &ResolvedTarget,
        _expected_pid: Option<i32>,
        _identifier: &str,
        _clock: &dyn Clock,
    ) -> Result<(), &'static str> {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("AX injector must not be called on rejected target");
    }
}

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

fn assert_rejected_zero_writes(user_dir: &Path, expected_code: &str) {
    let runner = ZeroCallRunner::new();
    let injector = ZeroCallInjector::new();
    let clock = FakeClock::new();
    let out = execute_add_to_chat(
        &AddToChatInputV1 {
            identifier: "CHX-132".into(),
            orca_bin: Some("/fake/orca".into()),
            user_data_dir: Some(user_dir.to_string_lossy().into_owned()),
        },
        user_dir,
        &runner,
        &clock,
        &injector,
    );
    assert!(!out.ok);
    assert_eq!(out.diagnostic_code.as_deref(), Some(expected_code));
    assert_eq!(runner.calls(), 0);
    assert_eq!(injector.calls(), 0);
}

#[test]
fn f1_parts_metadata_versions_null_legacy_and_corrupted_db() {
    let wk = "wk-1";

    // 1a. No profile_state_documents table at all -> parts succeeds
    let (d1, db1) = FlexibleDbBuilder::new("parts-only-no-table")
        .without_docs_table()
        .parts_meta(12, None)
        .part(&["activeWorktreeId"], json!(wk))
        .part(&["activeTabIdByWorktree", wk], json!("tab-chat"))
        .part(
            &["unifiedTabs", wk],
            json!([{"id": "tab-chat", "contentType": "agent-session", "entityId": "sess-1"}]),
        )
        .build();
    let res1 = resolve_active_target_from_db(&db1).expect("parts-only without docs table");
    assert_eq!(
        res1,
        ResolvedTarget::NativeChat {
            revision: 12,
            worktree_id: wk.into(),
            group_id: "default".into(),
            tab_id: "tab-chat".into(),
            entity_id: "sess-1".into(),
            is_single_group: true,
        }
    );
    let _ = fs::remove_dir_all(&d1);

    // 1b. Docs table exists without workspaceSession row -> parts succeeds
    let (d2, db2) = FlexibleDbBuilder::new("parts-only-no-row")
        .parts_meta(9, None)
        .part(&["activeWorktreeId"], json!(wk))
        .part(&["activeTabIdByWorktree", wk], json!("tab-chat"))
        .part(
            &["unifiedTabs", wk],
            json!([{"id": "tab-chat", "contentType": "room", "entityId": "room-1"}]),
        )
        .build();
    assert!(matches!(
        resolve_active_target_from_db(&db2),
        Ok(ResolvedTarget::NativeChat { revision: 9, .. })
    ));
    let _ = fs::remove_dir_all(&d2);

    // 1c. legacy_revision IS NULL and parts_rev >= doc_rev -> parts chosen over stale doc
    let (d3, db3) = FlexibleDbBuilder::new("null-legacy-fresh-parts")
        .doc_row(
            10,
            json!({
                "activeWorktreeId": wk,
                "activeTabIdByWorktree": { wk: "tab-old" },
                "unifiedTabs": { wk: [{"id": "tab-old", "contentType": "agent-session", "entityId": "old-sess"}] }
            }),
        )
        .parts_meta(10, None)
        .part(&["activeWorktreeId"], json!(wk))
        .part(&["activeTabIdByWorktree", wk], json!("tab-new"))
        .part(
            &["unifiedTabs", wk],
            json!([{"id": "tab-new", "contentType": "agent-session", "entityId": "new-sess"}]),
        )
        .build();
    let res3 = resolve_active_target_from_db(&db3).expect("fresh parts with NULL legacy_revision");
    assert!(matches!(
        res3,
        ResolvedTarget::NativeChat { ref entity_id, .. } if entity_id == "new-sess"
    ));
    let _ = fs::remove_dir_all(&d3);

    // 1d. legacy_revision IS NULL and parts_rev < doc_rev -> falls back to newer legacy doc
    let (d4, db4) = FlexibleDbBuilder::new("null-legacy-stale-parts")
        .doc_row(
            20,
            json!({
                "activeWorktreeId": wk,
                "activeTabIdByWorktree": { wk: "tab-doc" },
                "unifiedTabs": { wk: [{"id": "tab-doc", "contentType": "agent-session", "entityId": "doc-sess"}] }
            }),
        )
        .parts_meta(15, None)
        .part(&["activeWorktreeId"], json!(wk))
        .part(&["activeTabIdByWorktree", wk], json!("tab-parts"))
        .part(
            &["unifiedTabs", wk],
            json!([{"id": "tab-parts", "contentType": "agent-session", "entityId": "parts-sess"}]),
        )
        .build();
    let res4 = resolve_active_target_from_db(&db4).expect("fallback to newer doc");
    assert!(matches!(
        res4,
        ResolvedTarget::NativeChat { revision: 20, ref entity_id, .. } if entity_id == "doc-sess"
    ));
    let _ = fs::remove_dir_all(&d4);

    // 1e. legacy_revision != doc_rev -> falls back to legacy doc
    let (d5, db5) = FlexibleDbBuilder::new("mismatched-legacy-rev")
        .doc_row(
            30,
            json!({
                "activeWorktreeId": wk,
                "activeTabIdByWorktree": { wk: "tab-doc" },
                "unifiedTabs": { wk: [{"id": "tab-doc", "contentType": "agent-session", "entityId": "doc-30"}] }
            }),
        )
        .parts_meta(30, Some(29))
        .part(&["activeWorktreeId"], json!(wk))
        .build();
    let res5 = resolve_active_target_from_db(&db5).expect("fallback when legacy_rev != doc_rev");
    assert!(matches!(
        res5,
        ResolvedTarget::NativeChat { revision: 30, ref entity_id, .. } if entity_id == "doc-30"
    ));
    let _ = fs::remove_dir_all(&d5);

    // 1f. Negative revision, broken part JSON, and missing column -> session_state_unavailable
    let (d6, db6) = FlexibleDbBuilder::new("neg-rev")
        .without_docs_table()
        .parts_meta(-1, None)
        .build();
    assert_eq!(
        resolve_active_target_from_db(&db6),
        Err("session_state_unavailable")
    );
    let _ = fs::remove_dir_all(&d6);

    let (d7, db7) = FlexibleDbBuilder::new("corrupt-part-json")
        .without_docs_table()
        .parts_meta(5, None)
        .part_raw(&["activeWorktreeId"], "{not-json")
        .build();
    assert_eq!(
        resolve_active_target_from_db(&db7),
        Err("session_state_unavailable")
    );
    let _ = fs::remove_dir_all(&d7);

    let (d8, db8) = FlexibleDbBuilder::new("missing-column")
        .without_docs_table()
        .extra_sql("DROP TABLE profile_state_document_parts_meta; CREATE TABLE profile_state_document_parts_meta (domain TEXT PRIMARY KEY, wrong_col INTEGER);")
        .build();
    assert_eq!(
        resolve_active_target_from_db(&db8),
        Err("session_state_unavailable")
    );
    let _ = fs::remove_dir_all(&d8);
}

#[test]
fn f1_explicit_json_null_non_object_and_worktree_id_validation_zero_writes() {
    let wk = "wk-sec";

    // 2a. Parts ["tabGroups", wk] == "null" (with activeTabIdByWorktree pointing to valid chat/terminal) -> session_state_unavailable & zero writes
    let (d1, _) = FlexibleDbBuilder::new("part-tabgroups-null")
        .without_docs_table()
        .parts_meta(5, None)
        .part(&["activeWorktreeId"], json!(wk))
        .part_raw(&["tabGroups", wk], "null")
        .part(&["activeTabIdByWorktree", wk], json!("tab-term"))
        .part(
            &["unifiedTabs", wk],
            json!([{"id": "tab-term", "worktreeId": wk, "contentType": "terminal", "entityId": "ent-t"}]),
        )
        .part(&["terminalLayoutsByTabId", "ent-t"], json!({"activeLeafId": LEAF_TERM}))
        .build();
    assert_rejected_zero_writes(&d1, "session_state_unavailable");
    let _ = fs::remove_dir_all(&d1);

    // 2b. Parts ["tabGroupLayouts", wk] == "null" with no tabGroups -> Unknown layout -> no_active_chat & zero writes
    let (d2, _) = FlexibleDbBuilder::new("part-layout-null")
        .without_docs_table()
        .parts_meta(5, None)
        .part(&["activeWorktreeId"], json!(wk))
        .part_raw(&["tabGroupLayouts", wk], "null")
        .part(&["activeTabIdByWorktree", wk], json!("tab-chat"))
        .part(
            &["unifiedTabs", wk],
            json!([{"id": "tab-chat", "worktreeId": wk, "contentType": "agent-session", "entityId": "sess-1"}]),
        )
        .build();
    assert_rejected_zero_writes(&d2, "no_active_chat");
    let _ = fs::remove_dir_all(&d2);

    // 2c. Legacy doc intermediate non-object "tabGroups": null -> session_state_unavailable & zero writes
    let (d3, _) = FlexibleDbBuilder::new("legacy-mid-null")
        .doc_row(
            5,
            json!({
                "activeWorktreeId": wk,
                "tabGroups": null,
                "activeTabIdByWorktree": { wk: "tab-chat" },
                "unifiedTabs": { wk: [{"id": "tab-chat", "worktreeId": wk, "contentType": "agent-session", "entityId": "sess-1"}] }
            }),
        )
        .build();
    assert_rejected_zero_writes(&d3, "session_state_unavailable");
    let _ = fs::remove_dir_all(&d3);

    // 2d. unifiedTabs element worktreeId: null or integer -> session_state_unavailable & zero writes
    for bad_wk in [json!(null), json!(42)] {
        let (d, _) = FlexibleDbBuilder::new("tab-bad-wk")
            .without_docs_table()
            .parts_meta(5, None)
            .part(&["activeWorktreeId"], json!(wk))
            .part(&["activeTabIdByWorktree", wk], json!("tab-chat"))
            .part(
                &["unifiedTabs", wk],
                json!([{"id": "tab-chat", "worktreeId": bad_wk, "contentType": "agent-session", "entityId": "sess-1"}]),
            )
            .build();
        assert_rejected_zero_writes(&d, "session_state_unavailable");
        let _ = fs::remove_dir_all(&d);
    }

    // 2e. worktreeId missing or empty "" succeeds; mismatched string -> no_active_chat
    let (d_empty, db_empty) = FlexibleDbBuilder::new("tab-empty-wk")
        .without_docs_table()
        .parts_meta(5, None)
        .part(&["activeWorktreeId"], json!(wk))
        .part(&["activeTabIdByWorktree", wk], json!("tab-chat"))
        .part(
            &["unifiedTabs", wk],
            json!([{"id": "tab-chat", "worktreeId": "", "contentType": "agent-session", "entityId": "sess-empty"}]),
        )
        .build();
    assert!(matches!(
        resolve_active_target_from_db(&db_empty),
        Ok(ResolvedTarget::NativeChat { ref entity_id, .. }) if entity_id == "sess-empty"
    ));
    let _ = fs::remove_dir_all(&d_empty);

    let (d_mismatch, db_mismatch) = FlexibleDbBuilder::new("tab-mismatch-wk")
        .without_docs_table()
        .parts_meta(5, None)
        .part(&["activeWorktreeId"], json!(wk))
        .part(&["activeTabIdByWorktree", wk], json!("tab-chat"))
        .part(
            &["unifiedTabs", wk],
            json!([{"id": "tab-chat", "worktreeId": "other-wk", "contentType": "agent-session", "entityId": "sess-other"}]),
        )
        .build();
    assert_eq!(
        resolve_active_target_from_db(&db_mismatch),
        Err("no_active_chat")
    );
    let _ = fs::remove_dir_all(&d_mismatch);
}

#[test]
fn f1_single_pane_fallback_and_split_or_dangling_group_rejection() {
    let wk = "wk-single";

    // Valid single-pane fallback with empty tabGroups + explicit leaf layout
    let (d_ok, db_ok) = FlexibleDbBuilder::new("single-leaf-fallback")
        .without_docs_table()
        .parts_meta(8, None)
        .part(&["activeWorktreeId"], json!(wk))
        .part(&["tabGroups", wk], json!([]))
        .part(&["tabGroupLayouts", wk], json!({"type": "leaf"}))
        .part(&["activeTabIdByWorktree", wk], json!("tab-1"))
        .part(
            &["unifiedTabs", wk],
            json!([{"id": "tab-1", "groupId": "g-main", "contentType": "agent-session", "entityId": "e-1"}]),
        )
        .build();
    let t_ok = resolve_active_target_from_db(&db_ok).expect("valid single-pane fallback");
    assert_eq!(
        t_ok,
        ResolvedTarget::NativeChat {
            revision: 8,
            worktree_id: wk.into(),
            group_id: "g-main".into(),
            tab_id: "tab-1".into(),
            entity_id: "e-1".into(),
            is_single_group: true,
        }
    );
    let _ = fs::remove_dir_all(&d_ok);

    // Split layout + empty tabGroups -> no_active_chat & zero writes
    let (d_split, _) = FlexibleDbBuilder::new("split-empty-groups")
        .without_docs_table()
        .parts_meta(8, None)
        .part(&["activeWorktreeId"], json!(wk))
        .part(&["tabGroups", wk], json!([]))
        .part(&["tabGroupLayouts", wk], json!({"type": "split"}))
        .part(&["activeTabIdByWorktree", wk], json!("tab-1"))
        .part(
            &["unifiedTabs", wk],
            json!([{"id": "tab-1", "contentType": "agent-session", "entityId": "e-1"}]),
        )
        .build();
    assert_rejected_zero_writes(&d_split, "no_active_chat");
    let _ = fs::remove_dir_all(&d_split);

    // Dangling activeGroupIdByWorktree + empty tabGroups -> no_active_chat & zero writes
    let (d_dangle, _) = FlexibleDbBuilder::new("dangling-group-empty")
        .without_docs_table()
        .parts_meta(8, None)
        .part(&["activeWorktreeId"], json!(wk))
        .part(&["activeGroupIdByWorktree", wk], json!("grp-gone"))
        .part(&["tabGroups", wk], json!([]))
        .part(&["activeTabIdByWorktree", wk], json!("tab-1"))
        .part(
            &["unifiedTabs", wk],
            json!([{"id": "tab-1", "contentType": "agent-session", "entityId": "e-1"}]),
        )
        .build();
    assert_rejected_zero_writes(&d_dangle, "no_active_chat");
    let _ = fs::remove_dir_all(&d_dangle);
}

#[test]
fn f2_split_uniqueness_whitelist_and_same_identity_drift() {
    let wk = "wk-split";
    let build_split = |tag: &str, right_tab: Value, extra_term_layout: Option<(&str, Value)>| {
        let mut b = FlexibleDbBuilder::new(tag)
            .without_docs_table()
            .parts_meta(10, None)
            .part(&["activeWorktreeId"], json!(wk))
            .part(&["activeGroupIdByWorktree", wk], json!("g1"))
            .part(&["tabGroupLayouts", wk], json!({"type": "split"}))
            .part(
                &["tabGroups", wk],
                json!([
                    {"id": "g1", "activeTabId": "t-chat"},
                    {"id": "g2", "activeTabId": "t-right"}
                ]),
            )
            .part(
                &["unifiedTabs", wk],
                json!([
                    {"id": "t-chat", "worktreeId": wk, "contentType": "agent-session", "entityId": "sess-1"},
                    right_tab
                ]),
            );
        if let Some((eid, layout)) = extra_term_layout {
            b = b.part(&["terminalLayoutsByTabId", eid], layout);
        }
        b.build()
    };

    // Confirmed non-native-chat right pane -> is_single_group == true
    for (tag, right_tab, extra) in [
        (
            "split-editor",
            json!({"id": "t-right", "worktreeId": wk, "contentType": "editor", "entityId": "ed-1"}),
            None,
        ),
        (
            "split-plain-term",
            json!({"id": "t-right", "worktreeId": wk, "contentType": "terminal", "entityId": "tm-1"}),
            None,
        ),
        (
            "split-chat-term-shell-leaf",
            json!({"id": "t-right", "worktreeId": wk, "contentType": "terminal", "viewMode": "chat", "entityId": "tm-2"}),
            Some((
                "tm-2",
                json!({"activeLeafId": LEAF_TERM, "chatLeafId": LEAF_CHAT}),
            )),
        ),
    ] {
        let (d, db) = build_split(tag, right_tab, extra);
        let target = resolve_active_target_from_db(&db).expect(tag);
        assert!(
            matches!(
                target,
                ResolvedTarget::NativeChat {
                    is_single_group: true,
                    ..
                }
            ),
            "{tag}: expected is_single_group=true, got {target:?}"
        );
        let _ = fs::remove_dir_all(&d);
    }

    // Possible native-chat right pane -> is_single_group == false
    for (tag, right_tab, extra) in [
        (
            "split-unknown-ct",
            json!({"id": "t-right", "worktreeId": wk, "entityId": "unk-1"}),
            None,
        ),
        (
            "split-two-chats",
            json!({"id": "t-right", "worktreeId": wk, "contentType": "agent-session", "entityId": "sess-2"}),
            None,
        ),
        (
            "split-chat-term-chat-leaf",
            json!({"id": "t-right", "worktreeId": wk, "contentType": "terminal", "viewMode": "chat", "entityId": "tm-3"}),
            Some((
                "tm-3",
                json!({"activeLeafId": LEAF_CHAT, "chatLeafId": LEAF_CHAT}),
            )),
        ),
    ] {
        let (d, db) = build_split(tag, right_tab, extra);
        let target = resolve_active_target_from_db(&db).expect(tag);
        assert!(
            matches!(
                target,
                ResolvedTarget::NativeChat {
                    is_single_group: false,
                    ..
                }
            ),
            "{tag}: expected is_single_group=false, got {target:?}"
        );
        let _ = fs::remove_dir_all(&d);
    }

    // Split with < 2 groups -> no_active_chat
    let (d_one, db_one) = FlexibleDbBuilder::new("split-one-group")
        .without_docs_table()
        .parts_meta(10, None)
        .part(&["activeWorktreeId"], json!(wk))
        .part(&["activeGroupIdByWorktree", wk], json!("g1"))
        .part(&["tabGroupLayouts", wk], json!({"type": "split"}))
        .part(&["tabGroups", wk], json!([{"id": "g1", "activeTabId": "t-chat"}]))
        .part(
            &["unifiedTabs", wk],
            json!([{"id": "t-chat", "worktreeId": wk, "contentType": "agent-session", "entityId": "sess-1"}]),
        )
        .build();
    assert_eq!(
        resolve_active_target_from_db(&db_one),
        Err("no_active_chat")
    );
    let _ = fs::remove_dir_all(&d_one);

    // Changing is_single_group triggers verify_target_unchanged -> target_changed
    let (d_drift, db_drift) = build_split(
        "split-drift",
        json!({"id": "t-right", "worktreeId": wk, "contentType": "editor", "entityId": "ed-1"}),
        None,
    );
    let initial = resolve_active_target_from_db(&db_drift).unwrap();
    assert!(matches!(
        initial,
        ResolvedTarget::NativeChat {
            is_single_group: true,
            ..
        }
    ));
    let conn = Connection::open(&db_drift).unwrap();
    conn.execute(
        "UPDATE profile_state_document_parts SET payload = ?1 WHERE part_key = ?2",
        rusqlite::params![
            json!([
                {"id": "t-chat", "worktreeId": wk, "contentType": "agent-session", "entityId": "sess-1"},
                {"id": "t-right", "worktreeId": wk, "contentType": "agent-session", "entityId": "sess-2"}
            ])
            .to_string(),
            json!(["unifiedTabs", wk]).to_string(),
        ],
    )
    .unwrap();
    assert_eq!(
        verify_target_unchanged(&db_drift, &initial),
        Err("target_changed")
    );
    let _ = fs::remove_dir_all(&d_drift);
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
