#![cfg(unix)]

use agents_sync_probe::cli_paths::{CliPathOverrides, resolve_cli_paths_with_env};
use agents_sync_probe::config::{
    ProbeRequest, ProbeResponse, derive_global_target_id, load_effective_config_readonly,
};
use agents_sync_probe::hash::sha256_hex;
use agents_sync_probe::lock::StateLock;
use agents_sync_probe::orca_send::{CuratorSender, OrcaCliSender, SendOutcome, SendRequest};
use agents_sync_probe::path_guard::{VerifiedDir, now_ms};
use agents_sync_probe::run_loop::{
    EXIT_TEMPFAIL, RunOptions, RunPolicy, execute_run_loop, execute_run_loop_with_hooks,
    wait_for_recent_writes_to_settle,
};
use agents_sync_probe::state_store::{
    DispatchStatus, FrozenUnknownDelivery, GlobalTargetSyncState, LegacyGlobalSyncState,
    MirrorIntent, MirrorIntentKind, PendingDispatch,
};
use agents_sync_probe::{ProbeCommand, execute_request};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct MigEnv {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    config_path: PathBuf,
}

impl MigEnv {
    fn new(tag: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonicalize tmp");
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("as-mig-{tag}-{}-{n}", std::process::id()));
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

    fn write_home(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.home.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(&p, content).expect("write");
        p
    }

    fn write_config(&self, val: &serde_json::Value) {
        if let Some(parent) = self.config_path.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(&self.config_path, val.to_string()).expect("write cfg");
    }

    fn ensure_state_subdirs(&self) {
        for sub in [
            "snapshots",
            "diffs",
            "handoffs",
            "pending",
            "globals",
            "repos",
        ] {
            fs::create_dir_all(self.state.join(sub)).expect("mkdir sub");
        }
        fs::set_permissions(&self.state, fs::Permissions::from_mode(0o700)).expect("chmod");
    }
}

impl Drop for MigEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct ScriptedSender {
    calls: Mutex<Vec<(String, String, String)>>,
    outcomes: Mutex<Vec<SendOutcome>>,
}

impl ScriptedSender {
    fn new(outcomes: Vec<SendOutcome>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            outcomes: Mutex::new(outcomes),
        }
    }

    fn calls(&self) -> Vec<(String, String, String)> {
        self.calls.lock().expect("lock").clone()
    }
}

impl CuratorSender for ScriptedSender {
    fn send(&self, req: &SendRequest<'_>) -> SendOutcome {
        let body = fs::read_to_string(req.body_file).unwrap_or_default();
        self.calls.lock().expect("lock").push((
            req.handoff_id.to_string(),
            req.subject.to_string(),
            body,
        ));
        let mut q = self.outcomes.lock().expect("lock");
        if q.is_empty() {
            SendOutcome::Delivered {
                message_id: Some(format!("chat-{}", req.handoff_id)),
            }
        } else {
            q.remove(0)
        }
    }
}

#[test]
fn derive_global_target_id_order_independent_and_preserves_custom_project() {
    let env = MigEnv::new("ids");
    let home = &env.home;

    // 5 standard paths
    assert_eq!(
        derive_global_target_id(&home.join(".agents/AGENTS.md"), home).unwrap(),
        ("agents".to_string(), "agents".to_string())
    );
    assert_eq!(
        derive_global_target_id(&home.join(".gemini/config/AGENTS.md"), home).unwrap(),
        ("gemini".to_string(), "gemini".to_string())
    );
    assert_eq!(
        derive_global_target_id(&home.join(".codex/AGENTS.md"), home).unwrap(),
        ("codex".to_string(), "codex".to_string())
    );
    assert_eq!(
        derive_global_target_id(&home.join(".claude/CLAUDE.md"), home).unwrap(),
        ("claude".to_string(), "claude".to_string())
    );
    assert_eq!(
        derive_global_target_id(&home.join(".config/opencode/AGENTS.md"), home).unwrap(),
        ("opencode".to_string(), "opencode".to_string())
    );

    // Custom paths: order-independent, deterministic, distinct even with identical parent leaf name
    let p_a = home.join("alpha/shared/AGENTS.md");
    let p_b = home.join("beta/shared/AGENTS.md");
    let (id_a1, _) = derive_global_target_id(&p_a, home).unwrap();
    let (id_b1, _) = derive_global_target_id(&p_b, home).unwrap();
    assert!(id_a1.starts_with("custom-shared-"));
    assert!(id_b1.starts_with("custom-shared-"));
    assert_ne!(id_a1, id_b1);
    assert!(id_a1.len() <= 40);

    // Reordering targets in config produces identical IDs and preserves custom project
    env.write_home("alpha/shared/AGENTS.md", "A1\n");
    env.write_home("beta/shared/AGENTS.md", "B1\n");
    env.write_config(&serde_json::json!({
        "global_group": {
            "enabled": true,
            "subject": "Custom Global Sync",
            "project": "my-custom-global-project",
            "targets": ["~/alpha/shared/AGENTS.md", "~/beta/shared/AGENTS.md"]
        },
        "repos": []
    }));
    let (eff1, _, _) =
        load_effective_config_readonly(&env.req(1), None, &env.home, &env.state).expect("eff1");
    assert!(
        !env.state.exists(),
        "readonly config loader must NEVER create state_dir or config_mode.json"
    );

    env.write_config(&serde_json::json!({
        "global_group": {
            "enabled": true,
            "subject": "Custom Global Sync",
            "project": "my-custom-global-project",
            "targets": ["~/beta/shared/AGENTS.md", "~/alpha/shared/AGENTS.md"]
        },
        "repos": []
    }));
    let (eff2, _, _) =
        load_effective_config_readonly(&env.req(1), None, &env.home, &env.state).expect("eff2");
    assert_eq!(eff1.global_targets[0].id, eff2.global_targets[1].id);
    assert_eq!(eff1.global_targets[1].id, eff2.global_targets[0].id);
    assert_eq!(eff2.global_targets[0].project, "my-custom-global-project");

    // Verify handoff markdown uses target.project!
    let sender = ScriptedSender::new(vec![]);
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);
    env.write_home("alpha/shared/AGENTS.md", "A2\n");
    let r = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r.ok, "{r:?}");
    let calls = sender.calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0]
            .2
            .contains("- **project**: `my-custom-global-project`"),
        "handoff must use target.project: {}",
        calls[0].2
    );
}

#[test]
fn r2_blocker1_legacy_definite_failed_pending_drains_single_message_preserving_backoff_before_splitting()
 {
    let env = MigEnv::new("legacy-pending-preserve");
    env.ensure_state_subdirs();

    // Legacy mirror had already propagated B to 3 hosts while global.delivered.md == A,
    // and pending/global.json is DefiniteFailed with attempt_count=2 and future backoff!
    let a_sha = sha256_hex(b"A\n");
    let b_sha = sha256_hex(b"B\n");
    env.write_home(".agents/AGENTS.md", "B\n");
    env.write_home(".gemini/config/AGENTS.md", "B\n");
    env.write_home(".codex/AGENTS.md", "B\n");

    fs::write(env.state.join("snapshots/global.delivered.md"), "A\n").expect("w deliv");
    fs::write(env.state.join("snapshots/global.pending.md"), "B\n").expect("w pend");
    fs::write(
        env.state.join("diffs/diff-as-global-s1.diff"),
        "--- a\n+++ b\n-A\n+B\n",
    )
    .expect("d");
    fs::write(
        env.state.join("handoffs/handoff-as-global-s1.md"),
        "# Legacy B\n",
    )
    .expect("h");

    let legacy_state = LegacyGlobalSyncState {
        delivered_sha256: Some(a_sha.clone()),
        local_desired_sha256: Some(b_sha.clone()),
        next_handoff_seq: 1,
        intent: None,
        frozen_unknown: None,
        targets: BTreeMap::new(),
        migrated_to_per_host: false,
    };
    fs::write(
        env.state.join("global_state.json"),
        serde_json::to_string_pretty(&legacy_state).unwrap(),
    )
    .expect("w gs");

    let future_retry = now_ms() + 60_000;
    let legacy_pending = PendingDispatch {
        unit_id: "global".to_string(),
        kind: "global".to_string(),
        recipient: "bot:curator".to_string(),
        subject: "[agents-sync] Sync global AGENTS.md rules".to_string(),
        handoff_id: "as-global-s1-aaa-bbb".to_string(),
        seq: 1,
        base_sha256: a_sha.clone(),
        target_sha256: b_sha.clone(),
        diff_file: "diff-as-global-s1.diff".to_string(),
        handoff_file: "handoff-as-global-s1.md".to_string(),
        status: DispatchStatus::DefiniteFailed,
        attempt_count: 2,
        next_retry_after_ms: future_retry,
        resolves_unknown_seq: None,
        is_calibration: false,
        covered_breach_fingerprint: None,
    };
    let pending_path = env.state.join("pending/global.json");
    fs::write(
        &pending_path,
        serde_json::to_string_pretty(&legacy_pending).unwrap(),
    )
    .expect("w pd");

    let sender = ScriptedSender::new(vec![]);

    // 1. Even if global_group is disabled, pending/global.json MUST NOT be deleted or reset!
    env.write_config(&serde_json::json!({
        "global_group": { "enabled": false, "targets": [] },
        "repos": []
    }));
    let r_dis = execute_request(ProbeCommand::SyncNow, &env.req(4), &sender);
    assert!(r_dis.ok, "disabled global should not error: {r_dis:?}");
    assert_eq!(sender.calls().len(), 0);
    assert!(
        pending_path.exists(),
        "must preserve pending/global.json when disabled"
    );
    let pd_after_dis: PendingDispatch =
        serde_json::from_str(&fs::read_to_string(&pending_path).unwrap()).unwrap();
    assert_eq!(pd_after_dis.attempt_count, 2);
    assert_eq!(pd_after_dis.next_retry_after_ms, future_retry);
    assert!(!env.state.join("globals/agents.json").exists());

    // 2. Re-enable global_group while backoff is still in future -> MUST NOT delete/reset/split/send yet!
    env.write_config(&serde_json::json!({
        "global_group": {
            "enabled": true,
            "targets": [
                "~/.agents/AGENTS.md",
                "~/.gemini/config/AGENTS.md",
                "~/.codex/AGENTS.md"
            ]
        },
        "repos": []
    }));
    let r_wait = execute_request(ProbeCommand::SyncNow, &env.req(4), &sender);
    assert!(!r_wait.ok);
    assert_eq!(r_wait.error_code.as_deref(), Some("delivery_retry_pending"));
    assert!(r_wait.retry_after_ms.is_some());
    assert_eq!(sender.calls().len(), 0, "must honor original backoff");
    assert!(pending_path.exists());
    let pd_after_wait: PendingDispatch =
        serde_json::from_str(&fs::read_to_string(&pending_path).unwrap()).unwrap();
    assert_eq!(pd_after_wait.attempt_count, 2);
    assert_eq!(pd_after_wait.next_retry_after_ms, future_retry);
    assert!(!env.state.join("globals/agents.json").exists());

    // 3. Backoff elapses -> dispatches EXACTLY ONE legacy "global" notification!
    let mut pd_due = pd_after_wait;
    pd_due.next_retry_after_ms = 0;
    fs::write(
        &pending_path,
        serde_json::to_string_pretty(&pd_due).unwrap(),
    )
    .unwrap();

    let r_drain = execute_request(ProbeCommand::SyncNow, &env.req(4), &sender);
    assert!(
        r_drain.ok,
        "legacy pending should drain cleanly: {r_drain:?}"
    );
    assert_eq!(r_drain.dispatched_count, 1);
    assert_eq!(
        sender.calls().len(),
        1,
        "MUST send only ONE legacy notification, never 3 duplicate host notifications!"
    );
    assert_eq!(sender.calls()[0].0, "as-global-s1-aaa-bbb");
    assert!(!pending_path.exists());
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/global.delivered.md")).unwrap(),
        "B\n"
    );

    // 4. Next run splits cleanly to per-host with baseline B -> ZERO duplicate notifications!
    let r_split = execute_request(ProbeCommand::SyncNow, &env.req(4), &sender);
    assert!(r_split.ok, "post-drain split must succeed: {r_split:?}");
    assert_eq!(r_split.dispatched_count, 0);
    assert_eq!(sender.calls().len(), 1, "zero duplicate sends after split");
    let gs_done: LegacyGlobalSyncState =
        serde_json::from_str(&fs::read_to_string(env.state.join("global_state.json")).unwrap())
            .unwrap();
    assert!(gs_done.migrated_to_per_host);
    assert!(gs_done.delivered_sha256.is_none());
    for id in ["agents", "gemini", "codex"] {
        assert_eq!(
            fs::read_to_string(
                env.state
                    .join(format!("snapshots/global-{id}.delivered.md"))
            )
            .unwrap(),
            "B\n"
        );
    }

    // 5. After migration completes, newly created ~/.claude/CLAUDE.md seeds from its own content (NOT old B)!
    env.write_home(".claude/CLAUDE.md", "CLAUDE_FRESH\n");
    env.write_config(&serde_json::json!({
        "global_group": {
            "enabled": true,
            "targets": [
                "~/.agents/AGENTS.md",
                "~/.gemini/config/AGENTS.md",
                "~/.codex/AGENTS.md",
                "~/.claude/CLAUDE.md"
            ]
        },
        "repos": []
    }));
    let r_new_host = execute_request(ProbeCommand::SyncNow, &env.req(4), &sender);
    assert!(r_new_host.ok, "{r_new_host:?}");
    assert_eq!(r_new_host.dispatched_count, 0);
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/global-claude.delivered.md")).unwrap(),
        "CLAUDE_FRESH\n"
    );
}

#[test]
fn legacy_migration_matrix_sent_receipt_inflight_blocked_corrupt_and_partial_reentry() {
    // Case A: SentReceipt recovery commits and splits cleanly
    {
        let env = MigEnv::new("leg-receipt");
        env.ensure_state_subdirs();
        env.write_home(".agents/AGENTS.md", "B\n");
        let a_sha = sha256_hex(b"A\n");
        let b_sha = sha256_hex(b"B\n");
        fs::write(env.state.join("snapshots/global.delivered.md"), "A\n").unwrap();
        fs::write(env.state.join("snapshots/global.pending.md"), "B\n").unwrap();
        let gs = LegacyGlobalSyncState {
            delivered_sha256: Some(a_sha.clone()),
            ..Default::default()
        };
        fs::write(
            env.state.join("global_state.json"),
            serde_json::to_string(&gs).unwrap(),
        )
        .unwrap();
        let pd = PendingDispatch {
            unit_id: "global".to_string(),
            kind: "global".to_string(),
            recipient: "bot:curator".to_string(),
            subject: "s".to_string(),
            handoff_id: "as-global-s1-a-b".to_string(),
            seq: 1,
            base_sha256: a_sha,
            target_sha256: b_sha,
            diff_file: "d".to_string(),
            handoff_file: "h".to_string(),
            status: DispatchStatus::SentReceipt {
                message_id: Some("m1".to_string()),
            },
            attempt_count: 1,
            next_retry_after_ms: 0,
            resolves_unknown_seq: None,
            is_calibration: false,
            covered_breach_fingerprint: None,
        };
        fs::write(
            env.state.join("pending/global.json"),
            serde_json::to_string(&pd).unwrap(),
        )
        .unwrap();
        let sender = ScriptedSender::new(vec![]);
        let r = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(r.ok, "{r:?}");
        assert_eq!(sender.calls().len(), 0);
        assert_eq!(
            fs::read_to_string(env.state.join("snapshots/global-agents.delivered.md")).unwrap(),
            "B\n"
        );
    }

    // Case B: InFlight freezes & blocks migration; intent also blocks migration
    for kind in ["inflight", "intent", "frozen"] {
        let env = MigEnv::new(&format!("leg-blk-{kind}"));
        env.ensure_state_subdirs();
        env.write_home(".agents/AGENTS.md", "A\n");
        let a_sha = sha256_hex(b"A\n");
        fs::write(env.state.join("snapshots/global.delivered.md"), "A\n").unwrap();
        let mut gs = LegacyGlobalSyncState {
            delivered_sha256: Some(a_sha.clone()),
            ..Default::default()
        };
        if kind == "intent" {
            gs.intent = Some(MirrorIntent {
                target_sha256: sha256_hex(b"B\n"),
                kind: MirrorIntentKind::Edit,
                planned_paths: BTreeMap::new(),
                completed_paths: Vec::new(),
            });
        } else if kind == "frozen" {
            gs.frozen_unknown = Some(FrozenUnknownDelivery {
                handoff_id: "as-global-s1-a-b".to_string(),
                seq: 1,
                base_sha256: a_sha.clone(),
                unknown_target_sha256: sha256_hex(b"B\n"),
                diff_file: "diff-old.diff".to_string(),
                handoff_file: "handoff-old.md".to_string(),
                unknown_snapshot_file: "global.unknown-s1.md".to_string(),
                created_at_ms: 1,
                covered_breach_fingerprint: None,
            });
        } else {
            fs::write(env.state.join("snapshots/global.pending.md"), "B\n").unwrap();
            let pd = PendingDispatch {
                unit_id: "global".to_string(),
                kind: "global".to_string(),
                recipient: "bot:curator".to_string(),
                subject: "s".to_string(),
                handoff_id: "as-global-s1-a-b".to_string(),
                seq: 1,
                base_sha256: a_sha,
                target_sha256: sha256_hex(b"B\n"),
                diff_file: "d".to_string(),
                handoff_file: "h".to_string(),
                status: DispatchStatus::InFlight,
                attempt_count: 1,
                next_retry_after_ms: 0,
                resolves_unknown_seq: None,
                is_calibration: false,
                covered_breach_fingerprint: None,
            };
            fs::write(
                env.state.join("pending/global.json"),
                serde_json::to_string(&pd).unwrap(),
            )
            .unwrap();
        }
        fs::write(
            env.state.join("global_state.json"),
            serde_json::to_string(&gs).unwrap(),
        )
        .unwrap();

        let sender = ScriptedSender::new(vec![]);
        let r = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(!r.ok, "{kind}: must block");
        assert_eq!(
            r.error_code.as_deref(),
            Some("legacy_global_state_blocked"),
            "{kind}: {r:?}"
        );
        assert_eq!(r.units[0].action, "legacy_migration_blocked");
        assert!(!env.state.join("globals/agents.json").exists());
        if kind == "inflight" {
            assert!(env.state.join("snapshots/global.unknown-s1.md").exists());
        }
    }

    // Case C: Corrupt/missing global.delivered.md fails closed with legacy_snapshot_invalid
    {
        let env = MigEnv::new("leg-corrupt");
        env.ensure_state_subdirs();
        env.write_home(".agents/AGENTS.md", "A\n");
        fs::write(
            env.state.join("snapshots/global.delivered.md"),
            "TAMPERED\n",
        )
        .unwrap();
        let gs = LegacyGlobalSyncState {
            delivered_sha256: Some(sha256_hex(b"A\n")),
            ..Default::default()
        };
        fs::write(
            env.state.join("global_state.json"),
            serde_json::to_string(&gs).unwrap(),
        )
        .unwrap();
        let sender = ScriptedSender::new(vec![]);
        let r = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(!r.ok);
        assert_eq!(r.error_code.as_deref(), Some("legacy_snapshot_invalid"));
        assert!(!env.state.join("globals/agents.json").exists());
    }

    // Case D: Partial split crash re-entry is idempotent
    {
        let env = MigEnv::new("leg-partial");
        env.ensure_state_subdirs();
        env.write_home(".agents/AGENTS.md", "A\n");
        env.write_home(".codex/AGENTS.md", "A\n");
        let a_sha = sha256_hex(b"A\n");
        fs::write(env.state.join("snapshots/global.delivered.md"), "A\n").unwrap();
        let gs = LegacyGlobalSyncState {
            delivered_sha256: Some(a_sha.clone()),
            ..Default::default()
        };
        fs::write(
            env.state.join("global_state.json"),
            serde_json::to_string(&gs).unwrap(),
        )
        .unwrap();
        // Pre-write globals/agents.json as if crashed mid-split
        fs::write(
            env.state.join("snapshots/global-agents.delivered.md"),
            "A\n",
        )
        .unwrap();
        let existing_agents = GlobalTargetSyncState {
            delivered_sha256: Some(a_sha),
            local_desired_sha256: None,
            next_handoff_seq: 5,
            frozen_unknown: None,
        };
        fs::write(
            env.state.join("globals/agents.json"),
            serde_json::to_string(&existing_agents).unwrap(),
        )
        .unwrap();
        let sender = ScriptedSender::new(vec![]);
        let r = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(r.ok, "{r:?}");
        assert_eq!(r.dispatched_count, 0);
        let after_agents: GlobalTargetSyncState = serde_json::from_str(
            &fs::read_to_string(env.state.join("globals/agents.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            after_agents.next_handoff_seq, 5,
            "already-written host must be preserved idempotently"
        );
        assert!(env.state.join("globals/codex.json").exists());
    }
}

#[test]
fn disabled_global_host_frozen_unknown_artifacts_and_automation_markers_survive_prune_and_step0() {
    let env = MigEnv::new("disabled-host-protect");
    env.ensure_state_subdirs();
    fs::create_dir_all(env.state.join("automation_cleanup")).unwrap();

    // Seed 25 old diffs & handoffs + 1 protected frozen_unknown for a removed/disabled host "claude".
    for i in 0..25 {
        fs::write(env.state.join(format!("diffs/diff-000-{i:02}.diff")), "old").unwrap();
        fs::write(
            env.state.join(format!("handoffs/handoff-000-{i:02}.md")),
            "old",
        )
        .unwrap();
    }
    fs::write(env.state.join("diffs/diff-000-keep-claude.diff"), "keep").unwrap();
    fs::write(
        env.state.join("handoffs/handoff-000-keep-claude.md"),
        "keep",
    )
    .unwrap();
    let frozen_id = "as-global-claude-s1-aaa-bbb".to_string();
    let claude_state = GlobalTargetSyncState {
        delivered_sha256: Some(sha256_hex(b"A\n")),
        local_desired_sha256: Some(sha256_hex(b"B\n")),
        next_handoff_seq: 1,
        frozen_unknown: Some(FrozenUnknownDelivery {
            handoff_id: frozen_id.clone(),
            seq: 1,
            base_sha256: sha256_hex(b"A\n"),
            unknown_target_sha256: sha256_hex(b"B\n"),
            diff_file: "diff-000-keep-claude.diff".to_string(),
            handoff_file: "handoff-000-keep-claude.md".to_string(),
            unknown_snapshot_file: "global-claude.unknown-s1.md".to_string(),
            created_at_ms: 1,
            covered_breach_fingerprint: None,
        }),
    };
    fs::write(
        env.state.join("globals/claude.json"),
        serde_json::to_string(&claude_state).unwrap(),
    )
    .unwrap();
    let marker_path = env.state.join("automation_cleanup/auto_claude_frozen.json");
    fs::write(
        &marker_path,
        serde_json::json!({
            "automationId": "auto_claude_frozen",
            "handoffId": frozen_id,
            "stage": "run_outcome_unknown",
            "createdAtMs": 1
        })
        .to_string(),
    )
    .unwrap();

    // Disable global_group completely and trigger a repo dispatch via fake Orca CLI to exercise BOTH prune & Step 0!
    let repo = env.root.join("repo-r1");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("AGENTS.md"), "R1\n").unwrap();
    env.write_config(&serde_json::json!({
        "global_group": { "enabled": false },
        "repos": [{ "id": "r1", "repo_path": repo.to_string_lossy(), "enabled": true }]
    }));

    let fake_orca = env.root.join("orca.sh");
    fs::write(
        &fake_orca,
        r#"#!/bin/sh
case "$1:$2" in
  automations:create) printf '{"id":"r1","ok":true,"result":{"automation":{"id":"auto_new_1"}}}' ;;
  automations:run) printf '{"id":"r2","ok":true,"result":{"runId":"run_new_1"}}' ;;
  automations:runs) printf '{"id":"r3","ok":true,"result":{"runs":[{"id":"run_new_1","status":"dispatched","chatSessionId":"chat_new_1"}]}}' ;;
  automations:remove) printf '{"id":"r4","ok":true,"result":{"removed":true}}' ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let mut req = env.req(1);
    req.orca_bin = fake_orca.to_string_lossy().to_string();
    let sender = OrcaCliSender { timeout_ms: 5_000 };
    assert!(execute_request(ProbeCommand::StartupSync, &req, &sender).ok);

    fs::write(repo.join("AGENTS.md"), "R2\n").unwrap();
    let r = execute_request(ProbeCommand::SyncNow, &req, &sender);
    assert!(r.ok, "{r:?}");
    assert_eq!(r.dispatched_count, 1);

    assert!(
        !env.state.join("diffs/diff-000-00.diff").exists(),
        "unprotected old diffs should be pruned"
    );
    assert!(
        env.state.join("diffs/diff-000-keep-claude.diff").exists(),
        "disabled host frozen_unknown diff MUST be protected"
    );
    assert!(
        env.state
            .join("handoffs/handoff-000-keep-claude.md")
            .exists(),
        "disabled host frozen_unknown handoff MUST be protected"
    );
    assert!(
        marker_path.exists(),
        "disabled host frozen_unknown automation marker MUST survive Step 0 sweep"
    );
}

#[test]
fn cli_paths_resolution_matches_macos_and_linux_conventions() {
    let mac = resolve_cli_paths_with_env(
        &CliPathOverrides::default(),
        Some("/Users/alice"),
        None,
        None,
        None,
        true,
        true,
    )
    .expect("mac paths");
    assert_eq!(
        mac.state_dir,
        PathBuf::from(
            "/Users/alice/Library/Application Support/orca/plugins-data/agents-sync/private"
        )
    );
    assert_eq!(
        mac.config_path,
        PathBuf::from("/Users/alice/.config/agents-sync/config.local.json")
    );
    assert!(!mac.explicit_config_path);
    assert_eq!(
        mac.orca_bin,
        "/Applications/Orca.app/Contents/Resources/bin/orca"
    );

    let linux_xdg = resolve_cli_paths_with_env(
        &CliPathOverrides::default(),
        Some("/home/bob"),
        None,
        Some("/home/bob/.xdg-data"),
        None,
        false,
        false,
    )
    .expect("linux xdg");
    assert_eq!(
        linux_xdg.state_dir,
        PathBuf::from("/home/bob/.xdg-data/orca/plugins-data/agents-sync/private")
    );
    assert_eq!(linux_xdg.orca_bin, "orca");

    let linux_default = resolve_cli_paths_with_env(
        &CliPathOverrides {
            config_path: Some("/home/bob/custom.json".to_string()),
            ..Default::default()
        },
        Some("/home/bob"),
        Some("/var/lib/orca-custom"),
        None,
        Some("/usr/local/bin/my-orca"),
        false,
        false,
    )
    .expect("linux override");
    assert_eq!(
        linux_default.state_dir,
        PathBuf::from("/var/lib/orca-custom/plugins-data/agents-sync/private")
    );
    assert!(linux_default.explicit_config_path);
    assert_eq!(linux_default.orca_bin, "/usr/local/bin/my-orca");
}

#[test]
fn run_loop_retries_exact_state_lock_busy_enforces_22s_backoff_45s_cap_and_step_limit() {
    let env = MigEnv::new("run-loop");
    let req_base = env.req(1);
    let policy = RunPolicy::default();

    // 1. Exact state_lock_busy retries [300, 800, 1500] and succeeds on 3rd attempt
    {
        let mut sleeps = Vec::new();
        let mut calls = 0usize;
        let clock_ms = std::cell::Cell::new(0u64);
        let summary = execute_run_loop_with_hooks(
            &req_base,
            &RunOptions::default(),
            &policy,
            |_cmd, _req| {
                calls += 1;
                if calls <= 2 {
                    ProbeResponse::error("state_lock_busy", "busy", true)
                } else {
                    ProbeResponse {
                        ok: true,
                        retryable: false,
                        has_more_pending: false,
                        dispatched_count: 1,
                        failed_count: 0,
                        error_code: None,
                        last_error: None,
                        retry_after_ms: None,
                        attempted_unit_ids: vec!["global-agents".to_string()],
                        units: Vec::new(),
                        delivered_breach_fingerprint: None,
                    }
                }
            },
            |ms| {
                sleeps.push(ms);
                clock_ms.set(clock_ms.get() + ms);
            },
            || clock_ms.get(),
        );
        assert!(summary.ok, "{summary:?}");
        assert_eq!(summary.exit_code, 0);
        assert_eq!(sleeps, vec![300, 800]);
    }

    // 2. Backoff 5s + 15s (5100 + 15100 = 20200 <= 22000) succeeds; manual drops to SyncNow after sleep!
    {
        let mut sleeps = Vec::new();
        let mut cmds = Vec::new();
        let clock_ms = std::cell::Cell::new(0u64);
        let summary = execute_run_loop_with_hooks(
            &req_base,
            &RunOptions {
                manual: true,
                ..Default::default()
            },
            &policy,
            |cmd, _req| {
                cmds.push(cmd);
                match cmds.len() {
                    1 => ProbeResponse {
                        ok: false,
                        retryable: true,
                        has_more_pending: false,
                        dispatched_count: 0,
                        failed_count: 1,
                        error_code: Some("orca_rejected".to_string()),
                        last_error: Some("temp".to_string()),
                        retry_after_ms: Some(5_000),
                        attempted_unit_ids: vec!["global-agents".to_string()],
                        units: Vec::new(),
                        delivered_breach_fingerprint: None,
                    },
                    2 => ProbeResponse {
                        ok: false,
                        retryable: true,
                        has_more_pending: false,
                        dispatched_count: 0,
                        failed_count: 1,
                        error_code: Some("orca_rejected".to_string()),
                        last_error: Some("temp2".to_string()),
                        retry_after_ms: Some(15_000),
                        attempted_unit_ids: vec!["global-agents".to_string()],
                        units: Vec::new(),
                        delivered_breach_fingerprint: None,
                    },
                    _ => ProbeResponse {
                        ok: true,
                        retryable: false,
                        has_more_pending: false,
                        dispatched_count: 1,
                        failed_count: 0,
                        error_code: None,
                        last_error: None,
                        retry_after_ms: None,
                        attempted_unit_ids: vec!["global-agents".to_string()],
                        units: Vec::new(),
                        delivered_breach_fingerprint: None,
                    },
                }
            },
            |ms| {
                sleeps.push(ms);
                clock_ms.set(clock_ms.get() + ms);
            },
            || clock_ms.get(),
        );
        assert!(summary.ok, "{summary:?}");
        assert_eq!(sleeps, vec![5_100, 15_100]);
        assert_eq!(
            cmds,
            vec![
                ProbeCommand::ManualSync,
                ProbeCommand::SyncNow,
                ProbeCommand::SyncNow
            ]
        );
    }

    // 3. 60s backoff immediately exits EX_TEMPFAIL (75) with pending_retry
    {
        let mut sleeps = Vec::new();
        let summary = execute_run_loop_with_hooks(
            &req_base,
            &RunOptions::default(),
            &policy,
            |_cmd, _req| ProbeResponse {
                ok: false,
                retryable: true,
                has_more_pending: false,
                dispatched_count: 0,
                failed_count: 1,
                error_code: Some("orca_rejected".to_string()),
                last_error: Some("temp".to_string()),
                retry_after_ms: Some(60_000),
                attempted_unit_ids: vec!["global-agents".to_string()],
                units: Vec::new(),
                delivered_breach_fingerprint: None,
            },
            |ms| sleeps.push(ms),
            || 0,
        );
        assert!(!summary.ok);
        assert_eq!(summary.status, "pending_retry");
        assert_eq!(summary.exit_code, EXIT_TEMPFAIL);
        assert!(sleeps.is_empty());
    }

    // 4. 45s new-step start cap stops opening new steps without killing in-flight work
    {
        let clock_ms = std::cell::Cell::new(0u64);
        let mut step_calls = 0usize;
        let summary = execute_run_loop_with_hooks(
            &req_base,
            &RunOptions::default(),
            &policy,
            |_cmd, _req| {
                step_calls += 1;
                clock_ms.set(clock_ms.get() + 16_000); // simulates slow 15s send per step
                ProbeResponse {
                    ok: true,
                    retryable: false,
                    has_more_pending: true,
                    dispatched_count: 1,
                    failed_count: 0,
                    error_code: None,
                    last_error: None,
                    retry_after_ms: None,
                    attempted_unit_ids: vec![format!("repo-r{step_calls}")],
                    units: Vec::new(),
                    delivered_breach_fingerprint: None,
                }
            },
            |ms| clock_ms.set(clock_ms.get() + ms),
            || clock_ms.get(),
        );
        // Step 1 starts at 0ms -> ends 16s; Step 2 starts at 16s -> ends 32s; Step 3 starts at 32s -> ends 48s;
        // Before Step 4, elapsed 48s >= 45s -> stops safely with pending_retry (75)!
        assert_eq!(step_calls, 3);
        assert_eq!(summary.status, "pending_retry");
        assert_eq!(summary.exit_code, EXIT_TEMPFAIL);
    }

    // 4b. drain_step_limit when max_steps exhausted with has_more_pending=true -> EX_TEMPFAIL (75)
    {
        let mut step_calls = 0usize;
        let summary = execute_run_loop_with_hooks(
            &req_base,
            &RunOptions {
                max_steps: 2,
                ..Default::default()
            },
            &policy,
            |_cmd, _req| {
                step_calls += 1;
                ProbeResponse {
                    ok: true,
                    retryable: false,
                    has_more_pending: true,
                    dispatched_count: 1,
                    failed_count: 0,
                    error_code: None,
                    last_error: None,
                    retry_after_ms: None,
                    attempted_unit_ids: vec![format!("repo-lim-{step_calls}")],
                    units: Vec::new(),
                    delivered_breach_fingerprint: None,
                }
            },
            |_ms| {},
            || 0,
        );
        assert_eq!(step_calls, 2);
        assert_eq!(summary.status, "drain_step_limit");
        assert_eq!(summary.exit_code, EXIT_TEMPFAIL);
    }

    // 5. Real flock contention regression: holder releases lock after 200ms -> run_loop retries & succeeds!
    {
        let env_lock = MigEnv::new("real-flock-retry");
        env_lock.write_home(".agents/AGENTS.md", "LOCK_V1\n");
        let state_root = VerifiedDir::ensure_private_dir(&env_lock.state).unwrap();
        let holder = StateLock::acquire(&state_root, 500).unwrap();
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            drop(holder);
        });
        let sender = ScriptedSender::new(vec![]);
        let fast_policy = RunPolicy {
            lock_retry_delays_ms: [100, 200, 300],
            ..RunPolicy::default()
        };
        let summary = execute_run_loop(
            &env_lock.req(1),
            &RunOptions {
                startup: true,
                ..Default::default()
            },
            &fast_policy,
            &sender,
        );
        releaser.join().unwrap();
        assert!(summary.ok, "must recover after lock release: {summary:?}");
        assert_eq!(summary.exit_code, 0);
    }

    // 6. Write-settle helper waits when file mtime is < 300ms old and returns promptly once stable
    {
        let f = env.write_home(".agents/AGENTS.md", "fresh\n");
        let started = Instant::now();
        wait_for_recent_writes_to_settle(std::slice::from_ref(&f), 300, 50, 250);
        assert!(started.elapsed() >= Duration::from_millis(40));
        assert!(started.elapsed() < Duration::from_millis(1_000));
        let _ = Path::new("");
    }
}

#[test]
fn f4_legacy_migration_rejects_invalid_utf8_and_recovers_idempotently() {
    let env = MigEnv::new("f4-mig-reject");
    env.ensure_state_subdirs();
    let a_sha = sha256_hex(b"A\n");
    fs::write(env.state.join("snapshots/global.delivered.md"), "A\n").unwrap();
    let gs = LegacyGlobalSyncState {
        delivered_sha256: Some(a_sha),
        ..Default::default()
    };
    fs::write(
        env.state.join("global_state.json"),
        serde_json::to_string_pretty(&gs).unwrap(),
    )
    .unwrap();

    // Target 1 (agents) has valid edit A -> B; Target 2 (gemini) has invalid UTF-8 bytes!
    env.write_home(".agents/AGENTS.md", "B\n");
    let gemini_path = env.home.join(".gemini/config/AGENTS.md");
    fs::create_dir_all(gemini_path.parent().unwrap()).unwrap();
    fs::write(&gemini_path, [0xffu8, 0xfe, 0x00, 0x80]).unwrap();
    env.write_config(&serde_json::json!({
        "global_group": {
            "enabled": true,
            "targets": ["~/.agents/AGENTS.md", "~/.gemini/config/AGENTS.md"]
        },
        "repos": []
    }));

    let sender = ScriptedSender::new(vec![]);
    let r1 = execute_request(ProbeCommand::SyncNow, &env.req(4), &sender);
    assert!(
        !r1.ok,
        "invalid UTF-8 target must block legacy migration: {r1:?}"
    );
    assert_eq!(r1.error_code.as_deref(), Some("invalid_utf8"));
    let gs_mid: LegacyGlobalSyncState =
        serde_json::from_str(&fs::read_to_string(env.state.join("global_state.json")).unwrap())
            .unwrap();
    assert!(
        !gs_mid.migrated_to_per_host,
        "must NOT mark migrated_to_per_host when a target is Rejected"
    );
    assert_eq!(sender.calls().len(), 0);

    // Fix gemini to valid UTF-8 B2 -> rerun twice; each host dispatches EXACTLY once!
    fs::write(&gemini_path, "B2\n").unwrap();
    let r2 = execute_request(ProbeCommand::SyncNow, &env.req(4), &sender);
    assert!(r2.ok, "re-run after fixing UTF-8 must succeed: {r2:?}");
    assert_eq!(r2.dispatched_count, 2);
    let r3 = execute_request(ProbeCommand::SyncNow, &env.req(4), &sender);
    assert!(r3.ok);
    assert_eq!(r3.dispatched_count, 0);
    assert_eq!(
        sender.calls().len(),
        2,
        "must not duplicate dispatch on agents"
    );
    let gs_done: LegacyGlobalSyncState =
        serde_json::from_str(&fs::read_to_string(env.state.join("global_state.json")).unwrap())
            .unwrap();
    assert!(gs_done.migrated_to_per_host);
}

#[test]
fn f4_desynced_pending_snapshot_restored_in_place_preserving_backoff_and_sent_receipt_hash_checked()
{
    // 1. DefiniteFailed (both backoff-pending and exhausted attempt_count=4) on BOTH global_target & repo
    for (unit_kind, exhausted) in [
        ("global", false),
        ("global", true),
        ("repo", false),
        ("repo", true),
    ] {
        let env = MigEnv::new(&format!("f4-df-{unit_kind}-{exhausted}"));
        let sender = ScriptedSender::new(vec![]);
        let (target_file, unit_id) = if unit_kind == "global" {
            let p = env.write_home(".agents/AGENTS.md", "A\n");
            env.write_config(&serde_json::json!({
                "global_group": { "enabled": true, "targets": ["~/.agents/AGENTS.md"] },
                "repos": []
            }));
            (p, "global-agents".to_string())
        } else {
            let repo = env.root.join("repo-f4");
            fs::create_dir_all(&repo).unwrap();
            let p = repo.join("AGENTS.md");
            fs::write(&p, "A\n").unwrap();
            env.write_config(&serde_json::json!({
                "global_group": { "enabled": false },
                "repos": [{ "id": "f4", "repo_path": repo.to_string_lossy(), "enabled": true }]
            }));
            (p, "repo-f4".to_string())
        };

        assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);
        fs::write(&target_file, "B\n").unwrap();
        assert!(execute_request(ProbeCommand::SyncNow, &env.req(0), &sender).ok);

        let pending_path = env.state.join(format!("pending/{unit_id}.json"));
        let mut pd: PendingDispatch =
            serde_json::from_str(&fs::read_to_string(&pending_path).unwrap()).unwrap();
        pd.status = DispatchStatus::DefiniteFailed;
        pd.attempt_count = if exhausted { 4 } else { 2 };
        let retry_ts = if exhausted { 0 } else { now_ms() + 60_000 };
        pd.next_retry_after_ms = retry_ts;
        let orig_handoff = pd.handoff_id.clone();
        let orig_seq = pd.seq;
        fs::write(&pending_path, serde_json::to_string_pretty(&pd).unwrap()).unwrap();

        // Corrupt/desync <unit>.pending.md to stale "C\n" while disk remains "B\n"
        let pend_snap = env.state.join(format!("snapshots/{unit_id}.pending.md"));
        fs::write(&pend_snap, "C\n").unwrap();

        let r_auto = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(!r_auto.ok);
        assert_eq!(
            sender.calls().len(),
            0,
            "{unit_kind}/{exhausted}: SyncNow must NOT bypass backoff or exhausted retries!"
        );
        assert_eq!(
            fs::read_to_string(&pend_snap).unwrap(),
            "B\n",
            "{unit_kind}/{exhausted}: .pending.md must be restored in-place to verified B"
        );
        let pd_after: PendingDispatch =
            serde_json::from_str(&fs::read_to_string(&pending_path).unwrap()).unwrap();
        assert_eq!(pd_after.handoff_id, orig_handoff);
        assert_eq!(pd_after.seq, orig_seq);
        assert_eq!(pd_after.status, DispatchStatus::DefiniteFailed);
        assert_eq!(pd_after.attempt_count, if exhausted { 4 } else { 2 });
        assert_eq!(pd_after.next_retry_after_ms, retry_ts);

        // ManualSync now dispatches exactly once and commits delivered == "B\n"
        let r_man = execute_request(ProbeCommand::ManualSync, &env.req(1), &sender);
        assert!(r_man.ok, "{unit_kind}/{exhausted} manual failed: {r_man:?}");
        assert_eq!(sender.calls().len(), 1);
        assert_eq!(
            fs::read_to_string(env.state.join(format!("snapshots/{unit_id}.delivered.md")))
                .unwrap(),
            "B\n"
        );
    }

    // 2. Prepared + frozen_unknown manual calibration reuse both repair desynced .pending.md
    {
        let env = MigEnv::new("f4-prep-cal");
        let p = env.write_home(".agents/AGENTS.md", "A\n");
        env.write_config(&serde_json::json!({
            "global_group": { "enabled": true, "targets": ["~/.agents/AGENTS.md"] },
            "repos": []
        }));
        let sender = ScriptedSender::new(vec![]);
        assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

        // Prepared desync
        fs::write(&p, "B\n").unwrap();
        assert!(execute_request(ProbeCommand::SyncNow, &env.req(0), &sender).ok);
        fs::write(
            env.state.join("snapshots/global-agents.pending.md"),
            "STALE_C\n",
        )
        .unwrap();
        let r_prep = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(r_prep.ok, "{r_prep:?}");
        assert_eq!(
            fs::read_to_string(env.state.join("snapshots/global-agents.delivered.md")).unwrap(),
            "B\n"
        );

        // frozen_unknown calibration reuse with desynced .pending.md
        sender
            .outcomes
            .lock()
            .unwrap()
            .push(SendOutcome::UnknownOutcome {
                code: "orca_ambiguous_or_timeout",
                detail: "timeout".to_string(),
            });
        fs::write(&p, "D\n").unwrap();
        assert!(!execute_request(ProbeCommand::SyncNow, &env.req(1), &sender).ok);

        // Revert to B and stage calibration with budget=0
        fs::write(&p, "B\n").unwrap();
        assert!(execute_request(ProbeCommand::ManualSync, &env.req(0), &sender).ok);
        let pd_path = env.state.join("pending/global-agents.json");
        let pd_before: PendingDispatch =
            serde_json::from_str(&fs::read_to_string(&pd_path).unwrap()).unwrap();
        assert!(pd_before.is_calibration);
        assert!(pd_before.resolves_unknown_seq.is_some());

        // Desync .pending.md then re-stage with budget=0 -> repairs in-place & preserves calibration metadata
        fs::write(
            env.state.join("snapshots/global-agents.pending.md"),
            "WRONG\n",
        )
        .unwrap();
        assert!(execute_request(ProbeCommand::ManualSync, &env.req(0), &sender).ok);
        assert_eq!(
            fs::read_to_string(env.state.join("snapshots/global-agents.pending.md")).unwrap(),
            "B\n"
        );
        let pd_after: PendingDispatch =
            serde_json::from_str(&fs::read_to_string(&pd_path).unwrap()).unwrap();
        assert_eq!(pd_after.handoff_id, pd_before.handoff_id);
        assert_eq!(
            pd_after.resolves_unknown_seq,
            pd_before.resolves_unknown_seq
        );
        assert_eq!(pd_after.is_calibration, pd_before.is_calibration);
    }

    // 3. SentReceipt with mismatched .pending.md hash fails closed (state_recovery_failed, zero resend)
    for unit_kind in ["global", "repo"] {
        let env = MigEnv::new(&format!("f4-receipt-corrupt-{unit_kind}"));
        let sender = ScriptedSender::new(vec![]);
        let (target_file, unit_id) = if unit_kind == "global" {
            let p = env.write_home(".agents/AGENTS.md", "A\n");
            env.write_config(&serde_json::json!({
                "global_group": { "enabled": true, "targets": ["~/.agents/AGENTS.md"] },
                "repos": []
            }));
            (p, "global-agents".to_string())
        } else {
            let repo = env.root.join("repo-rc");
            fs::create_dir_all(&repo).unwrap();
            let p = repo.join("AGENTS.md");
            fs::write(&p, "A\n").unwrap();
            env.write_config(&serde_json::json!({
                "global_group": { "enabled": false },
                "repos": [{ "id": "rc", "repo_path": repo.to_string_lossy(), "enabled": true }]
            }));
            (p, "repo-rc".to_string())
        };

        assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);
        fs::write(&target_file, "B\n").unwrap();
        assert!(execute_request(ProbeCommand::SyncNow, &env.req(0), &sender).ok);

        let pd_path = env.state.join(format!("pending/{unit_id}.json"));
        let mut pd: PendingDispatch =
            serde_json::from_str(&fs::read_to_string(&pd_path).unwrap()).unwrap();
        pd.status = DispatchStatus::SentReceipt {
            message_id: Some("chat-rc".to_string()),
        };
        fs::write(&pd_path, serde_json::to_string_pretty(&pd).unwrap()).unwrap();
        fs::write(
            env.state.join(format!("snapshots/{unit_id}.pending.md")),
            "CORRUPTED\n",
        )
        .unwrap();

        let r = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(!r.ok, "{unit_kind}: corrupted SentReceipt must fail closed");
        assert_eq!(r.error_code.as_deref(), Some("state_recovery_failed"));
        assert!(
            r.last_error
                .as_deref()
                .unwrap_or("")
                .contains("pending_snapshot_hash_mismatch"),
            "{r:?}"
        );
        assert_eq!(sender.calls().len(), 0, "must never resend on SentReceipt");
        assert!(
            pd_path.exists(),
            "pending must remain preserved on fail-closed"
        );
        assert_eq!(
            fs::read_to_string(env.state.join(format!("snapshots/{unit_id}.delivered.md")))
                .unwrap(),
            "A\n",
            "delivered baseline must stay A"
        );
    }
}

fn seed_legacy_pending_fixture(
    env: &MigEnv,
    agents_disk: &str,
    gemini_disk: &str,
    corrupt_pending: bool,
) {
    env.ensure_state_subdirs();
    let a_sha = sha256_hex(b"A\n");
    let b_sha = sha256_hex(b"B\n");
    env.write_home(".agents/AGENTS.md", agents_disk);
    env.write_home(".gemini/config/AGENTS.md", gemini_disk);
    env.write_config(&serde_json::json!({
        "global_group": {
            "enabled": true,
            "targets": ["~/.agents/AGENTS.md", "~/.gemini/config/AGENTS.md"]
        },
        "repos": []
    }));

    fs::write(env.state.join("snapshots/global.delivered.md"), "A\n").unwrap();
    fs::write(
        env.state.join("snapshots/global.pending.md"),
        if corrupt_pending { "TAMPERED\n" } else { "B\n" },
    )
    .unwrap();
    fs::write(env.state.join("diffs/diff-as-global-s1.diff"), "-A\n+B\n").unwrap();
    fs::write(
        env.state.join("handoffs/handoff-as-global-s1.md"),
        "# Legacy A->B\n",
    )
    .unwrap();
    let gs = LegacyGlobalSyncState {
        delivered_sha256: Some(a_sha.clone()),
        local_desired_sha256: Some(b_sha.clone()),
        next_handoff_seq: 1,
        ..Default::default()
    };
    fs::write(
        env.state.join("global_state.json"),
        serde_json::to_string_pretty(&gs).unwrap(),
    )
    .unwrap();
    let pd = PendingDispatch {
        unit_id: "global".to_string(),
        kind: "global".to_string(),
        recipient: "bot:curator".to_string(),
        subject: "[agents-sync] Legacy Global".to_string(),
        handoff_id: "as-global-s1-aaa-bbb".to_string(),
        seq: 1,
        base_sha256: a_sha,
        target_sha256: b_sha,
        diff_file: "diff-as-global-s1.diff".to_string(),
        handoff_file: "handoff-as-global-s1.md".to_string(),
        status: DispatchStatus::DefiniteFailed,
        attempt_count: 1,
        next_retry_after_ms: 0,
        resolves_unknown_seq: None,
        is_calibration: false,
        covered_breach_fingerprint: None,
    };
    fs::write(
        env.state.join("pending/global.json"),
        serde_json::to_string_pretty(&pd).unwrap(),
    )
    .unwrap();
}

#[test]
fn f5_single_run_drains_legacy_global_and_chains_per_host_split_in_same_process() {
    // 1. Single-step execute_request sets has_more_pending=true on commit ok, false on commit fail
    {
        let env_ok = MigEnv::new("f5-step-ok");
        seed_legacy_pending_fixture(&env_ok, "B\n", "B\n", false);
        let sender = ScriptedSender::new(vec![]);
        let r_ok = execute_request(ProbeCommand::SyncNow, &env_ok.req(1), &sender);
        assert!(r_ok.ok, "{r_ok:?}");
        assert!(
            r_ok.has_more_pending,
            "committed legacy global must signal has_more_pending=true for per-host split"
        );

        let env_fail = MigEnv::new("f5-step-fail");
        seed_legacy_pending_fixture(&env_fail, "B\n", "B\n", true);
        let sender_f = ScriptedSender::new(vec![]);
        let r_fail = execute_request(ProbeCommand::SyncNow, &env_fail.req(1), &sender_f);
        assert!(!r_fail.ok);
        assert_eq!(r_fail.error_code.as_deref(), Some("state_commit_failed"));
        assert!(
            !r_fail.has_more_pending,
            "failed legacy global commit must NOT set has_more_pending=true"
        );
    }

    // 2. With incremental delta (agents=B, gemini=C): single execute_run_loop does 2 steps, 2 dispatches
    {
        let env = MigEnv::new("f5-run-delta");
        seed_legacy_pending_fixture(&env, "B\n", "C\n", false);
        let sender = ScriptedSender::new(vec![]);
        let sum = execute_run_loop(
            &env.req(1),
            &RunOptions {
                startup: true,
                ..Default::default()
            },
            &RunPolicy::default(),
            &sender,
        );
        assert!(sum.ok, "{sum:?}");
        assert_eq!(sum.exit_code, 0);
        assert_eq!(sum.steps_executed, 2);
        assert_eq!(sum.dispatched_count, 2);
        let calls = sender.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "as-global-s1-aaa-bbb");
        assert!(calls[0].2.contains("# Legacy A->B"));
        assert!(calls[1].0.starts_with("as-global-gemini-s1-"));
        assert!(calls[1].2.contains("-B") && calls[1].2.contains("+C"));
        let gs: LegacyGlobalSyncState =
            serde_json::from_str(&fs::read_to_string(env.state.join("global_state.json")).unwrap())
                .unwrap();
        assert!(gs.migrated_to_per_host);
    }

    // 3. No extra delta (agents=B, gemini=B): Step 1 sends 1, Step 2 splits with 0 new sends
    {
        let env = MigEnv::new("f5-run-clean");
        seed_legacy_pending_fixture(&env, "B\n", "B\n", false);
        let sender = ScriptedSender::new(vec![]);
        let sum = execute_run_loop(
            &env.req(1),
            &RunOptions {
                startup: true,
                ..Default::default()
            },
            &RunPolicy::default(),
            &sender,
        );
        assert!(sum.ok, "{sum:?}");
        assert_eq!(sum.exit_code, 0);
        assert_eq!(sum.steps_executed, 2);
        assert_eq!(sum.dispatched_count, 1);
        assert_eq!(sender.calls().len(), 1);
        let gs: LegacyGlobalSyncState =
            serde_json::from_str(&fs::read_to_string(env.state.join("global_state.json")).unwrap())
                .unwrap();
        assert!(gs.migrated_to_per_host);
    }

    // 4. max_steps=1 truncation & 45s cap -> EX_TEMPFAIL (75), next run splits with ZERO duplicate send
    {
        let env = MigEnv::new("f5-run-trunc");
        seed_legacy_pending_fixture(&env, "B\n", "B\n", false);
        let sender = ScriptedSender::new(vec![]);
        let sum1 = execute_run_loop(
            &env.req(1),
            &RunOptions {
                max_steps: 1,
                ..Default::default()
            },
            &RunPolicy::default(),
            &sender,
        );
        assert_eq!(sum1.status, "drain_step_limit");
        assert_eq!(sum1.exit_code, EXIT_TEMPFAIL);
        assert_eq!(sender.calls().len(), 1);

        // Next run finishes split cleanly with ZERO duplicate send!
        let sum2 = execute_run_loop(
            &env.req(1),
            &RunOptions::default(),
            &RunPolicy::default(),
            &sender,
        );
        assert!(sum2.ok, "{sum2:?}");
        assert_eq!(sum2.exit_code, 0);
        assert_eq!(sum2.dispatched_count, 0);
        assert_eq!(sender.calls().len(), 1, "must never duplicate legacy send");
        let gs: LegacyGlobalSyncState =
            serde_json::from_str(&fs::read_to_string(env.state.join("global_state.json")).unwrap())
                .unwrap();
        assert!(gs.migrated_to_per_host);
    }

    // 4b. 45s hook cap right after legacy global commit -> EX_TEMPFAIL (75), next run splits cleanly
    {
        let env = MigEnv::new("f5-run-45s");
        seed_legacy_pending_fixture(&env, "B\n", "B\n", false);
        let sender = ScriptedSender::new(vec![]);
        let clock_ms = std::cell::Cell::new(0u64);
        let sum1 = execute_run_loop_with_hooks(
            &env.req(1),
            &RunOptions::default(),
            &RunPolicy::default(),
            |cmd, req| {
                let r = execute_request(cmd, req, &sender);
                clock_ms.set(clock_ms.get() + 46_000);
                r
            },
            |ms| clock_ms.set(clock_ms.get() + ms),
            || clock_ms.get(),
        );
        assert_eq!(sum1.status, "pending_retry");
        assert_eq!(sum1.exit_code, EXIT_TEMPFAIL);
        assert_eq!(sender.calls().len(), 1);

        let sum2 = execute_run_loop(
            &env.req(1),
            &RunOptions::default(),
            &RunPolicy::default(),
            &sender,
        );
        assert!(sum2.ok, "{sum2:?}");
        assert_eq!(sender.calls().len(), 1);
    }
}
