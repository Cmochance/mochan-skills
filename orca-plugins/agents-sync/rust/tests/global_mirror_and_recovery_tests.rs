#![cfg(unix)]

use agents_sync_probe::config::ProbeRequest;
use agents_sync_probe::hash::sha256_hex;
use agents_sync_probe::orca_send::{CuratorSender, SendOutcome, SendRequest};
use agents_sync_probe::path_guard::{
    CreateResult, SwapResult, VerifiedDir, create_missing_mirror_no_clobber,
    swap_existing_mirror_preserve_mode,
};
use agents_sync_probe::state_store::{
    GlobalSyncState, MirrorIntent, MirrorIntentKind, TargetTrack,
};
use agents_sync_probe::{ProbeCommand, execute_request};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TestEnv {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    config_path: PathBuf,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonicalize tmp");
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("as-global-{tag}-{}-{n}", std::process::id()));
        let home = root.join("home");
        let state = root.join("state");
        let config_path = home.join(".config/agents-sync/config.local.json");
        fs::create_dir_all(&home).expect("mkdir home");
        Self {
            root,
            home,
            state,
            config_path,
        }
    }

    fn req(&self, max_dispatches: u32) -> ProbeRequest {
        ProbeRequest {
            state_dir: self.state.to_string_lossy().to_string(),
            config_path: self.config_path.to_string_lossy().to_string(),
            explicit_config_path: false,
            home_dir: self.home.to_string_lossy().to_string(),
            orca_bin: "/nonexistent/orca".to_string(),
            curator_recipient: "bot:curator".to_string(),
            enabled: true,
            max_dispatches_per_run: max_dispatches,
            exclude_unit_ids: Vec::new(),
        }
    }

    fn write_file(&self, rel: &str, content: &str, mode: Option<u32>) -> PathBuf {
        let p = self.home.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("mkdir parent");
        }
        fs::write(&p, content).expect("write file");
        if let Some(m) = mode {
            fs::set_permissions(&p, fs::Permissions::from_mode(m)).expect("chmod");
        }
        p
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn set_mtime_sec(path: &Path, sec: i64, nsec: i64) {
    use std::ffi::CString;
    let c = CString::new(path.to_string_lossy().as_bytes()).expect("cstr");
    let times = [
        libc::timespec {
            tv_sec: sec,
            tv_nsec: nsec,
        },
        libc::timespec {
            tv_sec: sec,
            tv_nsec: nsec,
        },
    ];
    // SAFETY: `c` is NUL-terminated and `times` points to two initialized `timespec` values.
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
    assert_eq!(rc, 0, "utimensat failed for {}", path.display());
}

#[derive(Default)]
struct RecordingSender {
    calls: Mutex<Vec<(String, String, String)>>,
    next_outcome: Mutex<Option<SendOutcome>>,
}

impl RecordingSender {
    fn set_outcome(&self, outcome: SendOutcome) {
        *self.next_outcome.lock().expect("lock") = Some(outcome);
    }

    fn calls(&self) -> Vec<(String, String, String)> {
        self.calls.lock().expect("lock").clone()
    }
}

impl CuratorSender for RecordingSender {
    fn send(&self, req: &SendRequest<'_>) -> SendOutcome {
        let body = fs::read_to_string(req.body_file).unwrap_or_default();
        self.calls.lock().expect("lock").push((
            req.handoff_id.to_string(),
            req.subject.to_string(),
            body,
        ));
        if let Some(out) = self.next_outcome.lock().expect("lock").clone() {
            return out;
        }
        SendOutcome::Delivered {
            message_id: Some(format!("msg-{}", req.handoff_id)),
        }
    }
}

#[test]
fn cold_start_tiebreak_backup_mode_preserve_same_content_tracked_and_no_claude_mkdir() {
    let env = TestEnv::new("cold");
    let sender = RecordingSender::default();

    // T0 (.agents) and T1 (.gemini/config) have identical mtime -> T0 wins by index.
    // T2 (.codex) has the SAME content as T0 already (must also be tracked as last_known).
    // T3 (.claude) directory does NOT exist (must NOT be auto-created).
    // T4 (.config/opencode) has different content and mode 0o600 (must keep 0o600 and be backed up).
    let t0 = env.write_file(".agents/AGENTS.md", "# Rule A\n", Some(0o644));
    let t1 = env.write_file(".gemini/config/AGENTS.md", "# Older Diff\n", Some(0o644));
    let t2 = env.write_file(".codex/AGENTS.md", "# Rule A\n", Some(0o644));
    let t4 = env.write_file(
        ".config/opencode/AGENTS.md",
        "# Private Diff\n",
        Some(0o600),
    );
    set_mtime_sec(&t0, 1_700_000_100, 0);
    set_mtime_sec(&t1, 1_700_000_100, 0);
    set_mtime_sec(&t2, 1_700_000_050, 0);
    set_mtime_sec(&t4, 1_700_000_050, 0);

    let resp = execute_request(ProbeCommand::StartupSync, &env.req(1), &sender);
    assert!(resp.ok, "startup should succeed: {resp:?}");
    assert_eq!(resp.dispatched_count, 0, "cold seed must not dispatch");
    assert_eq!(fs::read_to_string(&t0).expect("r"), "# Rule A\n");
    assert_eq!(fs::read_to_string(&t1).expect("r"), "# Rule A\n");
    assert_eq!(fs::read_to_string(&t2).expect("r"), "# Rule A\n");
    assert_eq!(fs::read_to_string(&t4).expect("r"), "# Rule A\n");
    assert!(
        !env.home.join(".claude").exists(),
        ".claude directory must NOT be auto-created"
    );

    // Mode 0o600 on t4 must be preserved (not relaxed to 0o644).
    let t4_mode = fs::metadata(&t4).expect("meta").permissions().mode() & 0o777;
    assert_eq!(t4_mode, 0o600, "0o600 mode must not be relaxed");

    // Backups of overridden heterogeneous originals must exist with 0o600.
    let backup_dir = env.state.join("backups");
    let backups: Vec<PathBuf> = fs::read_dir(&backup_dir)
        .expect("backups dir")
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
        .collect();
    assert!(backups.len() >= 2, "expected >=2 backups for t1 & t4");
    for b in &backups {
        let m = fs::metadata(b).expect("b meta").permissions().mode() & 0o777;
        assert_eq!(m, 0o600, "backup must be 0o600");
    }

    // Editing T2 (which originally matched winner content at cold start) must NOT trigger untracked_target_conflict!
    fs::write(&t2, "# Rule B from T2\n").expect("edit t2");
    let resp2 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(
        resp2.ok,
        "editing T2 must succeed without conflict: {resp2:?}"
    );
    assert_eq!(resp2.dispatched_count, 1);
    assert_eq!(fs::read_to_string(&t0).expect("r"), "# Rule B from T2\n");
    assert_eq!(fs::read_to_string(&t1).expect("r"), "# Rule B from T2\n");
    assert_eq!(fs::read_to_string(&t4).expect("r"), "# Rule B from T2\n");
}

#[test]
fn single_edit_zero_echo_and_new_claude_dir_catchup_zero_dispatch() {
    let env = TestEnv::new("echo");
    let sender = RecordingSender::default();
    let t0 = env.write_file(".agents/AGENTS.md", "v1\n", Some(0o644));
    let t1 = env.write_file(".gemini/config/AGENTS.md", "v1\n", Some(0o644));

    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);
    assert_eq!(sender.calls().len(), 0);

    // Edit T0 -> mirrors to T1 and dispatches once.
    fs::write(&t0, "v2\n").expect("write v2");
    let r1 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r1.ok, "{r1:?}");
    assert_eq!(r1.dispatched_count, 1);
    assert_eq!(fs::read_to_string(&t1).expect("t1"), "v2\n");

    // Two consecutive re-runs produce zero echo.
    for _ in 0..2 {
        let rr = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(rr.ok);
        assert_eq!(rr.dispatched_count, 0);
    }
    assert_eq!(sender.calls().len(), 1);

    // User creates empty ~/.claude/ directory -> auto-populates CLAUDE.md with zero dispatch.
    fs::create_dir_all(env.home.join(".claude")).expect("mkdir .claude");
    let r_claude = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r_claude.ok, "{r_claude:?}");
    assert_eq!(r_claude.dispatched_count, 0);
    assert_eq!(
        fs::read_to_string(env.home.join(".claude/CLAUDE.md")).expect("claude"),
        "v2\n"
    );
    assert_eq!(sender.calls().len(), 1);
}

#[test]
fn definite_fail_revert_cancels_stale_catchup_and_untracked_conflict_vs_race() {
    let env = TestEnv::new("revert-conflict");
    let sender = RecordingSender::default();
    let t0 = env.write_file(".agents/AGENTS.md", "A\n", Some(0o644));
    let t1 = env.write_file(".gemini/config/AGENTS.md", "A\n", Some(0o644));

    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    // Simulate definite send failure on A -> B.
    sender.set_outcome(SendOutcome::DefiniteFailure {
        code: "orca_rejected",
        detail: "temp error".to_string(),
    });
    fs::write(&t0, "B\n").expect("write B");
    let r_fail = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_fail.ok);
    assert_eq!(fs::read_to_string(&t1).expect("t1"), "B\n");

    // User reverts T0 back to A -> mirrors A back to T1 and cancels pending with zero new send.
    let calls_before = sender.calls().len();
    fs::write(&t0, "A\n").expect("revert A");
    let r_rev = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r_rev.ok, "{r_rev:?}");
    assert_eq!(r_rev.dispatched_count, 0);
    assert_eq!(sender.calls().len(), calls_before);
    assert_eq!(fs::read_to_string(&t1).expect("t1"), "A\n");

    // Reset sender to succeed; edit T0 -> B so delivered=B, then simulate known stale copy T2 (recorded as A) coming back online with A -> catches up forward to B without reverting T0/T1!
    *sender.next_outcome.lock().expect("lock") = None;
    let t2 = env.write_file(".codex/AGENTS.md", "A\n", Some(0o644));
    assert!(execute_request(ProbeCommand::SyncNow, &env.req(1), &sender).ok);
    fs::write(&t0, "B\n").expect("write B");
    assert!(execute_request(ProbeCommand::SyncNow, &env.req(1), &sender).ok);
    // Simulate T2 had been offline at A while T0/T1 advanced to B by rolling back T2 file & track to A.
    fs::write(&t2, "A\n").expect("t2 stale A");
    let state_file = env.state.join("global_state.json");
    let mut st: GlobalSyncState =
        serde_json::from_str(&fs::read_to_string(&state_file).expect("read state")).expect("json");
    st.targets.insert(
        t2.to_string_lossy().to_string(),
        TargetTrack {
            last_known_sha256: sha256_hex(b"A\n"),
            last_mode: 0o644,
        },
    );
    fs::write(&state_file, serde_json::to_string_pretty(&st).expect("ser")).expect("write");

    let calls_before_catchup = sender.calls().len();
    let r_catchup = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r_catchup.ok, "{r_catchup:?}");
    assert_eq!(fs::read_to_string(&t2).expect("t2 caught up"), "B\n");
    assert_eq!(fs::read_to_string(&t0).expect("t0 kept B"), "B\n");
    assert_eq!(sender.calls().len(), calls_before_catchup);

    // Brand-new untracked heterogeneous non-empty file at ~/.claude/CLAUDE.md must be preserved untouched & report untracked_target_conflict.
    let claude = env.write_file(".claude/CLAUDE.md", "UNTRACKED USER CONTENT\n", Some(0o644));
    let r_conflict = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_conflict.ok);
    assert_eq!(
        r_conflict.error_code.as_deref(),
        Some("untracked_target_conflict")
    );
    assert_eq!(
        fs::read_to_string(&claude).expect("claude preserved"),
        "UNTRACKED USER CONTENT\n"
    );

    // Verify no-clobber create returns AlreadyExists when target already exists.
    assert_eq!(
        create_missing_mirror_no_clobber(&claude, b"B\n").expect("no clobber"),
        CreateResult::AlreadyExists
    );
    assert_eq!(
        fs::read_to_string(&claude).expect("claude still untouched"),
        "UNTRACKED USER CONTENT\n"
    );
}

#[test]
fn mirror_intent_crash_recovery_partial_write_pending_missing_and_concurrent_edit_c() {
    let env = TestEnv::new("intent");
    let sender = RecordingSender::default();
    let t0 = env.write_file(".agents/AGENTS.md", "A\n", Some(0o644));
    let t1 = env.write_file(".gemini/config/AGENTS.md", "A\n", Some(0o644));
    let t2 = env.write_file(".codex/AGENTS.md", "A\n", Some(0o644));

    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    // Case 1: Crash after writing T0=B and T1=B, before recording T1 last_known, before writing T2=B, before creating pending.
    fs::write(&t0, "B\n").expect("t0=B");
    fs::write(&t1, "B\n").expect("t1=B");
    fs::write(env.state.join("snapshots/global.intent.md"), "B\n").expect("intent snap");
    let state_file = env.state.join("global_state.json");
    let mut st: GlobalSyncState =
        serde_json::from_str(&fs::read_to_string(&state_file).expect("read")).expect("json");
    let mut planned = BTreeMap::new();
    planned.insert(t0.to_string_lossy().to_string(), Some(sha256_hex(b"A\n")));
    planned.insert(t1.to_string_lossy().to_string(), Some(sha256_hex(b"A\n")));
    planned.insert(t2.to_string_lossy().to_string(), Some(sha256_hex(b"A\n")));
    st.intent = Some(MirrorIntent {
        target_sha256: sha256_hex(b"B\n"),
        kind: MirrorIntentKind::Edit,
        planned_paths: planned.clone(),
        completed_paths: vec![t0.to_string_lossy().to_string()],
    });
    fs::write(&state_file, serde_json::to_string_pretty(&st).expect("ser")).expect("write");

    let r1 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r1.ok, "case 1 recovery should succeed: {r1:?}");
    assert_eq!(r1.dispatched_count, 1, "must dispatch A->B once");
    assert_eq!(fs::read_to_string(&t0).expect("t0"), "B\n");
    assert_eq!(fs::read_to_string(&t1).expect("t1"), "B\n");
    assert_eq!(fs::read_to_string(&t2).expect("t2"), "B\n");
    // Next two runs must produce zero echo.
    for _ in 0..2 {
        let rr = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(rr.ok);
        assert_eq!(rr.dispatched_count, 0);
    }

    // Case 2: All mirrors written to C and known=C, but crashed before pending/global.json was persisted (intent still present).
    for p in [&t0, &t1, &t2] {
        fs::write(p, "C\n").expect("write C");
    }
    fs::write(env.state.join("snapshots/global.intent.md"), "C\n").expect("intent C");
    let mut st2: GlobalSyncState =
        serde_json::from_str(&fs::read_to_string(&state_file).expect("read")).expect("json");
    let mut planned2 = BTreeMap::new();
    for p in [&t0, &t1, &t2] {
        let k = p.to_string_lossy().to_string();
        planned2.insert(k.clone(), Some(sha256_hex(b"B\n")));
        st2.targets.insert(
            k,
            TargetTrack {
                last_known_sha256: sha256_hex(b"C\n"),
                last_mode: 0o644,
            },
        );
    }
    st2.intent = Some(MirrorIntent {
        target_sha256: sha256_hex(b"C\n"),
        kind: MirrorIntentKind::Edit,
        planned_paths: planned2,
        completed_paths: vec![
            t0.to_string_lossy().to_string(),
            t1.to_string_lossy().to_string(),
            t2.to_string_lossy().to_string(),
        ],
    });
    fs::write(
        &state_file,
        serde_json::to_string_pretty(&st2).expect("ser"),
    )
    .expect("write");
    let calls_before_c2 = sender.calls().len();
    let r2 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r2.ok, "case 2 recovery should succeed: {r2:?}");
    assert_eq!(r2.dispatched_count, 1);
    assert_eq!(sender.calls().len(), calls_before_c2 + 1);

    // Case 3: Crash during C -> D after writing T0=D, T1=D; before restart user edits T2 to E!
    fs::write(&t0, "D\n").expect("t0=D");
    fs::write(&t1, "D\n").expect("t1=D");
    fs::write(&t2, "E\n").expect("t2=E");
    fs::write(env.state.join("snapshots/global.intent.md"), "D\n").expect("intent D");
    let mut st3: GlobalSyncState =
        serde_json::from_str(&fs::read_to_string(&state_file).expect("read")).expect("json");
    let mut planned3 = BTreeMap::new();
    for p in [&t0, &t1, &t2] {
        planned3.insert(p.to_string_lossy().to_string(), Some(sha256_hex(b"C\n")));
    }
    st3.intent = Some(MirrorIntent {
        target_sha256: sha256_hex(b"D\n"),
        kind: MirrorIntentKind::Edit,
        planned_paths: planned3,
        completed_paths: vec![t0.to_string_lossy().to_string()],
    });
    fs::write(
        &state_file,
        serde_json::to_string_pretty(&st3).expect("ser"),
    )
    .expect("write");

    let r3 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r3.ok, "case 3 recovery should converge to E: {r3:?}");
    assert_eq!(r3.dispatched_count, 1);
    assert_eq!(fs::read_to_string(&t0).expect("t0"), "E\n");
    assert_eq!(fs::read_to_string(&t1).expect("t1"), "E\n");
    assert_eq!(fs::read_to_string(&t2).expect("t2"), "E\n");
    let all_calls = sender.calls();
    let last_body = &all_calls.last().expect("call").2;
    assert!(last_body.contains("+E"), "diff must send C->E: {last_body}");
}

#[test]
fn rename_swap_race_restores_external_save_and_transient_empty_pauses() {
    let env = TestEnv::new("race-empty");
    let sender = RecordingSender::default();
    let t0 = env.write_file(".agents/AGENTS.md", "v1\n", Some(0o644));
    let t1 = env.write_file(".gemini/config/AGENTS.md", "v1\n", Some(0o644));
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    // Direct RENAME_SWAP / RENAME_EXCHANGE race verification:
    // File on disk was concurrently modified to "CONCURRENT USER SAVE\n", while caller still expects sha256("v1\n").
    fs::write(&t1, "CONCURRENT USER SAVE\n").expect("concurrent write");
    let state_root = VerifiedDir::ensure_private_dir(&env.state).expect("state root");
    let swap_res = swap_existing_mirror_preserve_mode(
        &t1,
        &sha256_hex(b"v1\n"),
        0o644,
        b"MIRROR_ATTEMPT\n",
        &state_root,
        "global",
    )
    .expect("swap call");
    assert_eq!(swap_res, SwapResult::RaceRestored);
    assert_eq!(
        fs::read_to_string(&t1).expect("t1 restored"),
        "CONCURRENT USER SAVE\n"
    );

    // Transient 0-byte truncation on T0 pauses the group without wiping T1.
    fs::write(&t0, "").expect("truncate 0");
    let r_empty = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_empty.ok);
    assert_eq!(r_empty.error_code.as_deref(), Some("transient_empty_file"));
    assert_eq!(
        fs::read_to_string(&t1).expect("t1 untouched"),
        "CONCURRENT USER SAVE\n"
    );
}

#[test]
fn f1_untracked_target_isolated_during_single_and_dual_edits_and_intent_backup_failure_preserves_intent()
 {
    let env = TestEnv::new("f1-untracked");
    let sender = RecordingSender::default();
    let t0 = env.write_file(".agents/AGENTS.md", "A\n", Some(0o644));
    let t1 = env.write_file(".gemini/config/AGENTS.md", "A\n", Some(0o644));
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    // Introduce untracked heterogeneous T3 (.claude/CLAUDE.md)
    let t3 = env.write_file(".claude/CLAUDE.md", "UNTRACKED_KEEP\n", Some(0o644));

    // 1. Single edit on T0 -> mirrors to T1, preserves T3, reports untracked_target_conflict without losing dispatch/handoff.
    fs::write(&t0, "B\n").expect("write B");
    let r1 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r1.ok);
    assert_eq!(r1.error_code.as_deref(), Some("untracked_target_conflict"));
    assert_eq!(fs::read_to_string(&t1).expect("t1=B"), "B\n");
    assert_eq!(
        fs::read_to_string(&t3).expect("t3 untouched"),
        "UNTRACKED_KEEP\n"
    );
    assert_eq!(r1.dispatched_count, 1, "healthy edit must still dispatch");

    // 2. Concurrent dual edit on T0 & T1 (T1 newer) while untracked T3 exists -> winner WIN_C propagates without race_detected_retry!
    fs::write(&t0, "LOSE_B\n").expect("t0");
    fs::write(&t1, "WIN_C\n").expect("t1");
    set_mtime_sec(&t0, 1_700_000_200, 0);
    set_mtime_sec(&t1, 1_700_000_300, 0);
    let r2 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r2.ok);
    assert_eq!(r2.error_code.as_deref(), Some("untracked_target_conflict"));
    assert_eq!(fs::read_to_string(&t0).expect("t0=WIN_C"), "WIN_C\n");
    assert_eq!(fs::read_to_string(&t1).expect("t1=WIN_C"), "WIN_C\n");
    assert_eq!(
        fs::read_to_string(&t3).expect("t3 untouched"),
        "UNTRACKED_KEEP\n"
    );

    // 3. Intent crash recovery where ALL tracked targets were overwritten with external C while backups/ is blocked -> MUST preserve intent!
    fs::remove_file(&t3).expect("rm t3");
    fs::write(&t0, "EXT_C\n").expect("t0=EXT_C");
    fs::write(&t1, "EXT_C\n").expect("t1=EXT_C");
    fs::write(env.state.join("snapshots/global.intent.md"), "INTENT_B\n").expect("intent B");
    let state_file = env.state.join("global_state.json");
    let mut st: GlobalSyncState =
        serde_json::from_str(&fs::read_to_string(&state_file).expect("read")).expect("json");
    let mut planned = BTreeMap::new();
    planned.insert(
        t0.to_string_lossy().to_string(),
        Some(sha256_hex(b"WIN_C\n")),
    );
    planned.insert(
        t1.to_string_lossy().to_string(),
        Some(sha256_hex(b"WIN_C\n")),
    );
    st.intent = Some(MirrorIntent {
        target_sha256: sha256_hex(b"INTENT_B\n"),
        kind: MirrorIntentKind::Edit,
        planned_paths: planned,
        completed_paths: Vec::new(),
    });
    fs::write(&state_file, serde_json::to_string_pretty(&st).expect("s")).expect("w");

    // Block backups by replacing backups dir with a regular file.
    let backups_path = env.state.join("backups");
    let _ = fs::remove_dir_all(&backups_path);
    fs::write(&backups_path, "blocker").expect("blocker");

    let r_blk = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_blk.ok);
    assert_eq!(r_blk.error_code.as_deref(), Some("backup_failed"));
    let st_after_blk: GlobalSyncState =
        serde_json::from_str(&fs::read_to_string(&state_file).expect("r")).expect("j");
    assert!(
        st_after_blk.intent.is_some(),
        "intent must be preserved when backup fails"
    );

    // Remove blocker -> next run backs up INTENT_B into backups/ and converges to EXT_C!
    fs::remove_file(&backups_path).expect("rm blocker");
    let r_ok = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r_ok.ok, "should recover once backups writable: {r_ok:?}");
    assert_eq!(fs::read_to_string(&t0).expect("t0"), "EXT_C\n");
    assert_eq!(fs::read_to_string(&t1).expect("t1"), "EXT_C\n");
    let has_intent_backup = fs::read_dir(&backups_path)
        .expect("backups")
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
        .any(|p| fs::read_to_string(p).unwrap_or_default() == "INTENT_B\n");
    assert!(has_intent_backup, "INTENT_B must be preserved in backups/");
}

#[test]
fn f2_f3_l2_global_warning_preserved_stale_calibration_cleaned_seq_reused_and_missing_snapshot_corrupt()
 {
    let env = TestEnv::new("f23l2-global");
    let sender = RecordingSender::default();
    let t0 = env.write_file(".agents/AGENTS.md", "A\n", Some(0o644));
    let t1 = env.write_file(".gemini/config/AGENTS.md", "A\n", Some(0o644));
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    // 1. untracked_target_conflict + DefiniteFailure preserves conflict error_code AND sets retryable=true + retry_after_ms!
    let t3 = env.write_file(".claude/CLAUDE.md", "UNTRACKED\n", Some(0o644));
    sender.set_outcome(SendOutcome::DefiniteFailure {
        code: "orca_rejected",
        detail: "busy".to_string(),
    });
    fs::write(&t0, "B\n").expect("B");
    let r_combo = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_combo.ok);
    assert_eq!(
        r_combo.error_code.as_deref(),
        Some("untracked_target_conflict"),
        "must preserve Phase-1 conflict code"
    );
    assert!(r_combo.retryable, "delivery failure must stay retryable");
    assert!(r_combo.retry_after_ms.is_some());
    fs::remove_file(&t3).expect("rm t3");

    // 2. UnknownOutcome -> manual-sync queues calibration (max_dispatches=0) -> edit C auto-run removes stale calibration pending!
    sender.set_outcome(SendOutcome::UnknownOutcome {
        code: "orca_ambiguous_or_timeout",
        detail: "timeout".to_string(),
    });
    let r_unk = execute_request(ProbeCommand::ManualSync, &env.req(1), &sender);
    assert!(!r_unk.ok);
    assert_eq!(
        r_unk.error_code.as_deref(),
        Some("orca_send_outcome_unknown")
    );

    // Revert to A and run ManualSync with budget=0 twice -> MUST reuse same handoff_id & seq!
    fs::write(&t0, "A\n").expect("revert A");
    let rm1 = execute_request(ProbeCommand::ManualSync, &env.req(0), &sender);
    let id1 = rm1.units[0].handoff_id.clone().expect("id1");
    let rm2 = execute_request(ProbeCommand::ManualSync, &env.req(0), &sender);
    let id2 = rm2.units[0].handoff_id.clone().expect("id2");
    assert_eq!(
        id1, id2,
        "manual-sync on identical content must reuse seq/handoff_id"
    );

    // Now edit to C and run automatic SyncNow -> stale calibration pending MUST be removed and NOT sent!
    *sender.next_outcome.lock().expect("lock") = None;
    let calls_before = sender.calls().len();
    fs::write(&t0, "C\n").expect("edit C");
    let ra = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!ra.ok);
    assert_eq!(
        sender.calls().len(),
        calls_before,
        "stale calibration must not auto-send"
    );
    assert!(
        !env.state.join("pending/global.json").exists(),
        "stale calibration pending must be deleted"
    );
    assert_eq!(fs::read_to_string(&t1).expect("t1=C"), "C\n");

    // 3. L2: missing delivered snapshot during manual-sync returns state_corrupt!
    fs::remove_file(env.state.join("snapshots/global.delivered.md")).expect("rm deliv");
    let r_corrupt = execute_request(ProbeCommand::ManualSync, &env.req(1), &sender);
    assert!(!r_corrupt.ok);
    assert_eq!(r_corrupt.error_code.as_deref(), Some("state_corrupt"));
}
