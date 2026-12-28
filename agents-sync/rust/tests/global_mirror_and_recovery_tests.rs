#![cfg(unix)]

use agents_sync_probe::config::ProbeRequest;
use agents_sync_probe::orca_send::{CuratorSender, SendOutcome, SendRequest};
use agents_sync_probe::state_store::GlobalTargetSyncState;
use agents_sync_probe::{ProbeCommand, execute_request};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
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
            manual_covered_fingerprints: Vec::new(),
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
fn per_host_cold_start_seeds_independently_without_mirroring_or_creating_dirs() {
    let env = TestEnv::new("cold");
    let sender = RecordingSender::default();

    let t0 = env.write_file(".agents/AGENTS.md", "# Agents Rule\n", Some(0o644));
    let t1 = env.write_file(".gemini/config/AGENTS.md", "# Gemini Rule\n", Some(0o644));
    let t2 = env.write_file(".codex/AGENTS.md", "# Codex Rule\n", Some(0o644));
    let t4 = env.write_file(
        ".config/opencode/AGENTS.md",
        "# OpenCode Private\n",
        Some(0o600),
    );

    let resp = execute_request(ProbeCommand::StartupSync, &env.req(1), &sender);
    assert!(resp.ok, "startup should succeed: {resp:?}");
    assert_eq!(resp.dispatched_count, 0, "cold seed must not dispatch");

    // ZERO byte-mirroring: each host keeps its own content and permissions untouched.
    assert_eq!(fs::read_to_string(&t0).expect("r"), "# Agents Rule\n");
    assert_eq!(fs::read_to_string(&t1).expect("r"), "# Gemini Rule\n");
    assert_eq!(fs::read_to_string(&t2).expect("r"), "# Codex Rule\n");
    assert_eq!(fs::read_to_string(&t4).expect("r"), "# OpenCode Private\n");
    assert_eq!(
        fs::metadata(&t4).expect("meta").permissions().mode() & 0o777,
        0o600
    );
    assert!(
        !env.home.join(".claude").exists(),
        ".claude directory must NOT be auto-created"
    );
    assert!(env.state.join("globals/agents.json").exists());
    assert!(env.state.join("globals/gemini.json").exists());
    assert!(env.state.join("globals/codex.json").exists());
    assert!(env.state.join("globals/opencode.json").exists());
    assert!(
        !env.state.join("globals/claude.json").exists()
            || fs::read_to_string(env.state.join("globals/claude.json"))
                .unwrap_or_default()
                .contains("\"delivered_sha256\": null")
    );

    // Editing Codex dispatches ONLY global-codex with [codex] subject and NEVER writes other hosts.
    fs::write(&t2, "# Codex Rule v2\n").expect("edit t2");
    let resp2 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(resp2.ok, "editing codex must succeed: {resp2:?}");
    assert_eq!(resp2.dispatched_count, 1);
    assert_eq!(fs::read_to_string(&t0).expect("r"), "# Agents Rule\n");
    assert_eq!(fs::read_to_string(&t1).expect("r"), "# Gemini Rule\n");
    assert_eq!(fs::read_to_string(&t4).expect("r"), "# OpenCode Private\n");

    let calls = sender.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].0.starts_with("as-global-codex-s1-"));
    assert!(
        calls[0].1.ends_with("[codex]"),
        "subject must tag host: {}",
        calls[0].1
    );
    assert!(calls[0].2.contains("- **project**: `global-rules`"));
    assert!(calls[0].2.contains("global_target"));
    assert!(calls[0].2.contains(".codex/AGENTS.md"));
    assert!(calls[0].2.contains(".agents/AGENTS.md"));
    assert!(calls[0].2.contains(".gemini/config/AGENTS.md"));
}

#[test]
fn single_host_edit_zero_echo_and_new_claude_file_seeds_without_dispatch() {
    let env = TestEnv::new("echo");
    let sender = RecordingSender::default();
    let t0 = env.write_file(".agents/AGENTS.md", "v1\n", Some(0o644));
    let t1 = env.write_file(".gemini/config/AGENTS.md", "gemini-v1\n", Some(0o644));

    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);
    assert_eq!(sender.calls().len(), 0);

    // Edit T0 -> dispatches once for global-agents, never modifies T1.
    fs::write(&t0, "v2\n").expect("write v2");
    let r1 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r1.ok, "{r1:?}");
    assert_eq!(r1.dispatched_count, 1);
    assert_eq!(fs::read_to_string(&t1).expect("t1"), "gemini-v1\n");

    for _ in 0..2 {
        let rr = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(rr.ok);
        assert_eq!(rr.dispatched_count, 0);
    }
    assert_eq!(sender.calls().len(), 1);

    // User creates ~/.claude/ directory without file -> stays absent, does NOT auto-populate CLAUDE.md.
    fs::create_dir_all(env.home.join(".claude")).expect("mkdir .claude");
    let r_empty_dir = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r_empty_dir.ok, "{r_empty_dir:?}");
    assert!(!env.home.join(".claude/CLAUDE.md").exists());

    // User creates ~/.claude/CLAUDE.md -> seeds its own baseline with zero dispatch.
    env.write_file(".claude/CLAUDE.md", "CLAUDE OWN CONTENT\n", Some(0o644));
    let r_claude = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r_claude.ok, "{r_claude:?}");
    assert_eq!(r_claude.dispatched_count, 0);
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/global-claude.delivered.md")).expect("snap"),
        "CLAUDE OWN CONTENT\n"
    );
    assert_eq!(sender.calls().len(), 1);
}

#[test]
fn definite_fail_revert_cancels_and_transient_empty_pauses_single_host() {
    let env = TestEnv::new("revert-empty");
    let sender = RecordingSender::default();
    let t0 = env.write_file(".agents/AGENTS.md", "A\n", Some(0o644));
    let t1 = env.write_file(".gemini/config/AGENTS.md", "G1\n", Some(0o644));

    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    sender.set_outcome(SendOutcome::DefiniteFailure {
        code: "orca_rejected",
        detail: "temp error".to_string(),
    });
    fs::write(&t0, "B\n").expect("write B");
    let r_fail = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_fail.ok);
    assert!(env.state.join("pending/global-agents.json").exists());

    // Revert T0 back to A -> cancels pending with zero new send.
    let calls_before = sender.calls().len();
    fs::write(&t0, "A\n").expect("revert A");
    let r_rev = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r_rev.ok, "{r_rev:?}");
    assert_eq!(r_rev.dispatched_count, 0);
    assert_eq!(sender.calls().len(), calls_before);
    assert!(!env.state.join("pending/global-agents.json").exists());

    // Transient 0-byte truncation on T0 pauses global-agents without blocking T1.
    *sender.next_outcome.lock().expect("lock") = None;
    fs::write(&t0, "").expect("truncate 0");
    fs::write(&t1, "G2\n").expect("edit t1");
    let r_empty = execute_request(ProbeCommand::SyncNow, &env.req(2), &sender);
    assert!(!r_empty.ok);
    assert_eq!(r_empty.error_code.as_deref(), Some("transient_empty_file"));
    assert_eq!(
        r_empty.dispatched_count, 1,
        "healthy sibling host gemini must still dispatch"
    );
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/global-gemini.delivered.md")).expect("g2"),
        "G2\n"
    );
}

#[test]
fn frozen_unknown_calibration_seq_reuse_missing_snapshot_and_absent_stays_blocked_even_manual() {
    let env = TestEnv::new("frozen-host");
    let sender = RecordingSender::default();
    let t0 = env.write_file(".agents/AGENTS.md", "A\n", Some(0o644));
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    sender.set_outcome(SendOutcome::UnknownOutcome {
        code: "orca_ambiguous_or_timeout",
        detail: "timeout".to_string(),
    });
    fs::write(&t0, "B\n").expect("B");
    let r_unk = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_unk.ok);
    assert_eq!(
        r_unk.error_code.as_deref(),
        Some("orca_send_outcome_unknown")
    );

    // Deleting file while frozen_unknown MUST stay blocked on BOTH automatic and ManualSync!
    fs::remove_file(&t0).expect("remove t0");
    let r_abs_auto = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_abs_auto.ok);
    assert_eq!(
        r_abs_auto.error_code.as_deref(),
        Some("orca_send_outcome_unknown")
    );
    let r_abs_man = execute_request(ProbeCommand::ManualSync, &env.req(1), &sender);
    assert!(!r_abs_man.ok);
    assert_eq!(
        r_abs_man.error_code.as_deref(),
        Some("orca_send_outcome_unknown")
    );
    let st_abs: GlobalTargetSyncState = serde_json::from_str(
        &fs::read_to_string(env.state.join("globals/agents.json")).expect("read"),
    )
    .expect("json");
    assert!(
        st_abs.frozen_unknown.is_some(),
        "absent must not clear frozen_unknown"
    );

    // Restore A and run ManualSync with budget=0 twice -> MUST reuse same handoff_id & seq!
    fs::write(&t0, "A\n").expect("restore A");
    let rm1 = execute_request(ProbeCommand::ManualSync, &env.req(0), &sender);
    let u1 = rm1
        .units
        .iter()
        .find(|u| u.unit_id == "global-agents")
        .expect("u1");
    let rm2 = execute_request(ProbeCommand::ManualSync, &env.req(0), &sender);
    let u2 = rm2
        .units
        .iter()
        .find(|u| u.unit_id == "global-agents")
        .expect("u2");
    assert_eq!(
        u1.handoff_id, u2.handoff_id,
        "manual-sync on identical content must reuse seq/handoff_id"
    );

    // Edit to C and run automatic SyncNow -> stale calibration pending MUST be removed and NOT sent!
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
        !env.state.join("pending/global-agents.json").exists(),
        "stale calibration pending must be deleted"
    );

    // Missing delivered snapshot during manual-sync returns state_corrupt!
    fs::remove_file(env.state.join("snapshots/global-agents.delivered.md")).expect("rm deliv");
    let r_corrupt = execute_request(ProbeCommand::ManualSync, &env.req(1), &sender);
    assert!(!r_corrupt.ok);
    assert_eq!(r_corrupt.error_code.as_deref(), Some("state_corrupt"));
}

#[test]
fn phase0_sent_receipt_commits_before_absent_check_on_global_target() {
    let env = TestEnv::new("phase0-before-absent");
    let sender = RecordingSender::default();
    let t0 = env.write_file(".agents/AGENTS.md", "A\n", Some(0o644));
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    // Queue B with budget=0, then simulate SentReceipt crash followed by file deletion.
    fs::write(&t0, "B\n").expect("B");
    assert!(execute_request(ProbeCommand::SyncNow, &env.req(0), &sender).ok);
    let pending_path = env.state.join("pending/global-agents.json");
    let mut pd: agents_sync_probe::state_store::PendingDispatch =
        serde_json::from_str(&fs::read_to_string(&pending_path).expect("r")).expect("j");
    pd.status = agents_sync_probe::state_store::DispatchStatus::SentReceipt {
        message_id: Some("chat-99".to_string()),
    };
    fs::write(&pending_path, serde_json::to_string_pretty(&pd).expect("s")).expect("w");
    fs::remove_file(&t0).expect("delete target after send");

    let r = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r.ok, "phase0 receipt must commit before absent: {r:?}");
    assert_eq!(sender.calls().len(), 0, "must not resend SentReceipt");
    assert!(!pending_path.exists());
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/global-agents.delivered.md")).expect("snap"),
        "B\n"
    );
}
