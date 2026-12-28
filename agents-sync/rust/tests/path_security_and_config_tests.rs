#![cfg(unix)]

use agents_sync_probe::config::ProbeRequest;
use agents_sync_probe::orca_send::{CuratorSender, SendOutcome, SendRequest};
use agents_sync_probe::{ProbeCommand, execute_request};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct SecEnv {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    config_path: PathBuf,
}

impl SecEnv {
    fn new(tag: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonicalize tmp");
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("as-sec-{tag}-{}-{n}", std::process::id()));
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

    fn write_config(&self, json: &str) {
        if let Some(p) = self.config_path.parent() {
            fs::create_dir_all(p).expect("mkdir cfg parent");
        }
        fs::write(&self.config_path, json).expect("write cfg");
    }
}

impl Drop for SecEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[derive(Default)]
struct DummySender {
    calls: Mutex<Vec<String>>,
    on_send: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl CuratorSender for DummySender {
    fn send(&self, req: &SendRequest<'_>) -> SendOutcome {
        self.calls
            .lock()
            .expect("lock")
            .push(req.handoff_id.to_string());
        if let Some(cb) = self.on_send.lock().expect("lock").as_ref() {
            cb();
        }
        SendOutcome::Delivered {
            message_id: Some(format!("ok-{}", req.handoff_id)),
        }
    }
}

#[test]
fn symlinks_at_leaf_parent_ancestor_and_dangling_rejected_while_others_sync() {
    let env = SecEnv::new("symlinks");
    let sender = DummySender::default();

    // Legit target: .agents/AGENTS.md
    fs::create_dir_all(env.home.join(".agents")).expect("mkdir");
    fs::write(env.home.join(".agents/AGENTS.md"), "CLEAN_RULE\n").expect("write");

    // 1. Leaf symlink: .gemini/config/AGENTS.md -> outside.md
    let outside = env.root.join("outside.md");
    fs::write(&outside, "OUTSIDE_SECRET\n").expect("outside");
    fs::create_dir_all(env.home.join(".gemini/config")).expect("mkdir");
    symlink(&outside, env.home.join(".gemini/config/AGENTS.md")).expect("leaf symlink");

    // 2. Direct parent symlink: .codex -> outside_dir
    let outside_dir = env.root.join("outside_dir");
    fs::create_dir_all(&outside_dir).expect("mkdir");
    fs::write(outside_dir.join("AGENTS.md"), "PARENT_LINK_SECRET\n").expect("write");
    symlink(&outside_dir, env.home.join(".codex")).expect("parent symlink");

    // 3. Intermediate ancestor symlink: .config -> outside_config
    let outside_cfg = env.root.join("outside_config/opencode");
    fs::create_dir_all(&outside_cfg).expect("mkdir");
    fs::write(outside_cfg.join("AGENTS.md"), "ANCESTOR_SECRET\n").expect("write");
    symlink(env.root.join("outside_config"), env.home.join(".config")).expect("ancestor symlink");

    // 4. Dangling leaf symlink: .claude/CLAUDE.md -> nonexistent
    fs::create_dir_all(env.home.join(".claude")).expect("mkdir");
    symlink(
        env.root.join("does-not-exist.md"),
        env.home.join(".claude/CLAUDE.md"),
    )
    .expect("dangling symlink");

    // Also add one healthy extra target via explicit config outside symlinked .config.
    // Write .healthy-b BEFORE .agents (and rewrite .agents) so .agents is strictly newer/same mtime & lower index.
    let cfg_path = env.root.join("local.json");
    let healthy_b = env.home.join(".healthy-b/AGENTS.md");
    fs::create_dir_all(healthy_b.parent().expect("p")).expect("mkdir");
    fs::write(&healthy_b, "OLD_B\n").expect("write old b");
    fs::write(env.home.join(".agents/AGENTS.md"), "CLEAN_RULE\n").expect("refresh agents");
    let cfg = serde_json::json!({
        "curator_recipient": "bot:curator",
        "global_group": {
            "enabled": true,
            "subject": "sync",
            "project": "global",
            "targets": [
                "~/.agents/AGENTS.md",
                "~/.healthy-b/AGENTS.md",
                "~/.gemini/config/AGENTS.md",
                "~/.codex/AGENTS.md",
                "~/.claude/CLAUDE.md",
                "~/.config/opencode/AGENTS.md"
            ]
        },
        "repos": []
    });
    fs::write(&cfg_path, cfg.to_string()).expect("write cfg");
    let mut req = env.req(1);
    req.config_path = cfg_path.to_string_lossy().to_string();
    req.explicit_config_path = true;

    let resp = execute_request(ProbeCommand::StartupSync, &req, &sender);
    assert!(
        resp.failed_count >= 1,
        "symlinks must report failure: {resp:?}"
    );
    // All symlink targets must remain untouched.
    assert_eq!(fs::read_to_string(&outside).expect("r"), "OUTSIDE_SECRET\n");
    assert_eq!(
        fs::read_to_string(outside_dir.join("AGENTS.md")).expect("r"),
        "PARENT_LINK_SECRET\n"
    );
    assert_eq!(
        fs::read_to_string(outside_cfg.join("AGENTS.md")).expect("r"),
        "ANCESTOR_SECRET\n"
    );
    assert!(
        fs::symlink_metadata(env.home.join(".claude/CLAUDE.md"))
            .expect("lstat")
            .file_type()
            .is_symlink()
    );
    // Healthy targets .agents and .healthy-b must each seed independently without mirroring!
    assert_eq!(fs::read_to_string(&healthy_b).expect("r"), "OLD_B\n");
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/global-agents.delivered.md")).expect("s0"),
        "CLEAN_RULE\n"
    );
    let u_agents = resp
        .units
        .iter()
        .find(|u| u.unit_id == "global-agents")
        .expect("agents unit");
    assert!(u_agents.ok);
    let u_custom = resp
        .units
        .iter()
        .find(|u| u.unit_id.starts_with("global-custom-healthy-b-"))
        .expect("custom unit");
    assert!(u_custom.ok);
}

#[test]
fn config_mode_prevents_default_fallback_after_deleting_config_and_inactive_pending_skipped() {
    let env = SecEnv::new("cfg-mode");
    let sender = DummySender::default();

    // 1. Fresh default path missing -> uses default 5 targets (per-host seeding, zero mirroring).
    fs::create_dir_all(env.home.join(".agents")).expect("mkdir");
    fs::create_dir_all(env.home.join(".codex")).expect("mkdir");
    fs::write(env.home.join(".agents/AGENTS.md"), "DEFAULT_SEED\n").expect("write");
    let r_def = execute_request(ProbeCommand::StartupSync, &env.req(1), &sender);
    assert!(r_def.ok, "{r_def:?}");
    assert!(
        !env.home.join(".codex/AGENTS.md").exists(),
        "per-host mode must NOT mirror into missing .codex/AGENTS.md"
    );
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/global-agents.delivered.md")).expect("snap"),
        "DEFAULT_SEED\n"
    );

    // 2. Adopt local config with global_group.enabled = false and one repo.
    let repo_dir = env.root.join("repo-alpha");
    fs::create_dir_all(&repo_dir).expect("mkdir repo");
    fs::write(repo_dir.join("AGENTS.md"), "REPO_V1\n").expect("repo v1");
    let cfg_disabled_global = serde_json::json!({
        "curator_recipient": "bot:curator",
        "global_group": {
            "enabled": false,
            "subject": "global",
            "project": "global",
            "targets": ["~/.agents/AGENTS.md", "~/.codex/AGENTS.md"]
        },
        "repos": [{
            "id": "alpha",
            "repo_label": "alpha",
            "project": "alpha",
            "repo_path": repo_dir.to_string_lossy(),
            "enabled": true,
            "subject": "sync alpha"
        }]
    });
    env.write_config(&cfg_disabled_global.to_string());
    assert!(execute_request(ProbeCommand::SyncNow, &env.req(1), &sender).ok);

    // Queue pending on repo alpha without dispatching (max_dispatches = 0).
    fs::write(repo_dir.join("AGENTS.md"), "REPO_V2\n").expect("repo v2");
    assert!(execute_request(ProbeCommand::SyncNow, &env.req(0), &sender).ok);
    assert!(env.state.join("pending/repo-alpha.json").exists());

    // Disable repo alpha -> its lingering pending must NOT be dispatched or set hasMorePending!
    let cfg_repo_disabled = serde_json::json!({
        "curator_recipient": "bot:curator",
        "global_group": {
            "enabled": false,
            "subject": "global",
            "project": "global",
            "targets": ["~/.agents/AGENTS.md", "~/.codex/AGENTS.md"]
        },
        "repos": [{
            "id": "alpha",
            "repo_label": "alpha",
            "project": "alpha",
            "repo_path": repo_dir.to_string_lossy(),
            "enabled": false,
            "subject": "sync alpha"
        }]
    });
    env.write_config(&cfg_repo_disabled.to_string());
    let r_dis = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r_dis.ok, "{r_dis:?}");
    assert_eq!(r_dis.dispatched_count, 0);
    assert!(!r_dis.has_more_pending);
    assert!(
        env.state.join("pending/repo-alpha.json").exists(),
        "pending preserved for audit"
    );

    // 3. Delete config.local.json -> MUST return config_invalid and ZERO dispatches!
    fs::remove_file(&env.config_path).expect("rm config");
    fs::write(env.home.join(".agents/AGENTS.md"), "EDITED_WHILE_DELETED\n").expect("edit");
    let r_del = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_del.ok);
    assert_eq!(r_del.error_code.as_deref(), Some("config_invalid"));
    assert_eq!(r_del.dispatched_count, 0);
    assert!(!env.home.join(".codex/AGENTS.md").exists());

    // 4. Restore config -> recovers cleanly.
    env.write_config(&cfg_repo_disabled.to_string());
    let r_rec = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r_rec.ok, "restored config must recover: {r_rec:?}");
}

#[test]
fn invalid_paths_overlaps_and_bad_repo_id_rejected_upfront() {
    let env = SecEnv::new("invalid-paths");
    let sender = DummySender::default();

    // Relative state_dir rejected
    let mut bad_req = env.req(1);
    bad_req.state_dir = "relative/state".to_string();
    let r = execute_request(ProbeCommand::SyncNow, &bad_req, &sender);
    assert!(!r.ok);
    assert_eq!(r.error_code.as_deref(), Some("config_invalid"));

    // Dot-dot in config_path rejected
    let mut bad_req2 = env.req(1);
    bad_req2.config_path = format!("{}/../evil.json", env.home.display());
    bad_req2.explicit_config_path = true;
    let r2 = execute_request(ProbeCommand::SyncNow, &bad_req2, &sender);
    assert!(!r2.ok);
    assert_eq!(r2.error_code.as_deref(), Some("config_invalid"));

    // Invalid repo id rejected
    let repo_dir = env.root.join("repo-bad");
    fs::create_dir_all(&repo_dir).expect("mkdir");
    env.write_config(
        &serde_json::json!({
            "global_group": { "enabled": false, "targets": [] },
            "repos": [{
                "id": "../bad/id",
                "repo_path": repo_dir.to_string_lossy(),
                "enabled": true
            }]
        })
        .to_string(),
    );
    let r3 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r3.ok);
    assert_eq!(r3.error_code.as_deref(), Some("config_invalid"));

    // Overlapping global target parent and repo_path rejected
    env.write_config(
        &serde_json::json!({
            "global_group": {
                "enabled": true,
                "targets": ["~/.agents/AGENTS.md"]
            },
            "repos": [{
                "id": "overlap",
                "repo_path": env.home.join(".agents/subrepo").to_string_lossy(),
                "enabled": true
            }]
        })
        .to_string(),
    );
    let r4 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r4.ok);
    assert_eq!(r4.error_code.as_deref(), Some("config_invalid"));
}

#[test]
fn repo_legacy_import_corrupt_legacy_mid_send_second_edit_and_zero_byte_pause() {
    let env = SecEnv::new("repo-lifecycle");
    let repo_ok = env.root.join("repo-ok");
    let repo_bad_legacy = env.root.join("repo-bad-legacy");
    fs::create_dir_all(repo_ok.join(".devin/agents-sync/state")).expect("mkdir");
    fs::create_dir_all(repo_bad_legacy.join(".devin/agents-sync/state")).expect("mkdir");

    fs::write(
        repo_ok.join(".devin/agents-sync/state/AGENTS.last.md"),
        "LEGACY_A\n",
    )
    .expect("w");
    fs::write(repo_ok.join("AGENTS.md"), "LEGACY_A\n").expect("w");

    // Empty 0-byte legacy snapshot must fail with legacy_snapshot_invalid (must NOT overwrite with current AGENTS.md).
    fs::write(
        repo_bad_legacy.join(".devin/agents-sync/state/AGENTS.last.md"),
        "",
    )
    .expect("w");
    fs::write(repo_bad_legacy.join("AGENTS.md"), "CURRENT_CONTENT\n").expect("w");

    env.write_config(
        &serde_json::json!({
            "global_group": { "enabled": false },
            "repos": [
                { "id": "okrepo", "repo_label": "okrepo", "project": "okrepo", "repo_path": repo_ok.to_string_lossy(), "enabled": true, "subject": "sync okrepo" },
                { "id": "badleg", "repo_label": "badleg", "project": "badleg", "repo_path": repo_bad_legacy.to_string_lossy(), "enabled": true, "subject": "sync badleg" }
            ]
        })
        .to_string(),
    );

    let sender = DummySender::default();
    let r_start = execute_request(ProbeCommand::StartupSync, &env.req(0), &sender);
    let u_ok = r_start
        .units
        .iter()
        .find(|u| u.unit_id == "repo-okrepo")
        .expect("okrepo");
    assert!(u_ok.ok);
    assert!(u_ok.migrated_from_legacy, "must set migrated_from_legacy");
    assert_ne!(u_ok.action, "seeded");
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/repo-okrepo.delivered.md")).expect("snap"),
        "LEGACY_A\n"
    );

    let u_bad = r_start
        .units
        .iter()
        .find(|u| u.unit_id == "repo-badleg")
        .expect("badleg");
    assert!(!u_bad.ok);
    assert_eq!(u_bad.error_code.as_deref(), Some("legacy_snapshot_invalid"));
    assert!(
        !env.state
            .join("snapshots/repo-badleg.delivered.md")
            .exists()
    );

    // Keep only okrepo for mid-send B -> C test.
    env.write_config(
        &serde_json::json!({
            "global_group": { "enabled": false },
            "repos": [
                { "id": "okrepo", "repo_label": "okrepo", "project": "okrepo", "repo_path": repo_ok.to_string_lossy(), "enabled": true, "subject": "sync okrepo" }
            ]
        })
        .to_string(),
    );

    // Edit to B, and during send(), mutate file on disk to C.
    fs::write(repo_ok.join("AGENTS.md"), "VER_B\n").expect("write B");
    let repo_ok_clone = repo_ok.clone();
    *sender.on_send.lock().expect("lock") = Some(Box::new(move || {
        fs::write(repo_ok_clone.join("AGENTS.md"), "VER_C\n").expect("write C during send");
    }));
    let r_b = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r_b.ok, "{r_b:?}");
    assert_eq!(r_b.dispatched_count, 1);
    // Delivered snapshot must be VER_B (frozen sending_bytes), NOT VER_C!
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/repo-okrepo.delivered.md")).expect("snap"),
        "VER_B\n"
    );

    // Next sync picks up B -> C cleanly.
    *sender.on_send.lock().expect("lock") = None;
    let r_c = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r_c.ok, "{r_c:?}");
    assert_eq!(r_c.dispatched_count, 1);
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/repo-okrepo.delivered.md")).expect("snap"),
        "VER_C\n"
    );

    // 0-byte truncation pauses with transient_empty_file without touching delivered snapshot.
    fs::write(repo_ok.join("AGENTS.md"), "").expect("truncate");
    let r_trunc = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_trunc.ok);
    assert_eq!(r_trunc.error_code.as_deref(), Some("transient_empty_file"));
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/repo-okrepo.delivered.md")).expect("snap"),
        "VER_C\n"
    );
}

#[test]
fn f3_l2_repo_pending_not_sent_on_zero_byte_symlink_or_delete_and_frozen_unknown_rules() {
    let env = SecEnv::new("f3l2-repo");
    let repo = env.root.join("repo-guard");
    fs::create_dir_all(&repo).expect("mkdir");
    fs::write(repo.join("AGENTS.md"), "A\n").expect("A");
    env.write_config(
        &serde_json::json!({
            "global_group": { "enabled": false },
            "repos": [{
                "id": "guard",
                "repo_label": "guard",
                "project": "guard",
                "repo_path": repo.to_string_lossy(),
                "enabled": true,
                "subject": "sync guard"
            }]
        })
        .to_string(),
    );

    let sender = DummySender::default();
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    // Queue pending B with budget=0.
    fs::write(repo.join("AGENTS.md"), "B\n").expect("B");
    assert!(execute_request(ProbeCommand::SyncNow, &env.req(0), &sender).ok);
    assert!(env.state.join("pending/repo-guard.json").exists());

    // 1. Truncate to 0 bytes -> MUST NOT dispatch stale pending B; delivered stays A!
    fs::write(repo.join("AGENTS.md"), "").expect("0 byte");
    let r_zero = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_zero.ok);
    assert_eq!(r_zero.error_code.as_deref(), Some("transient_empty_file"));
    assert_eq!(r_zero.dispatched_count, 0);
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/repo-guard.delivered.md")).expect("s"),
        "A\n"
    );

    // 2. Replace with symlink -> MUST NOT dispatch stale pending B!
    fs::remove_file(repo.join("AGENTS.md")).expect("rm");
    let target = env.root.join("evil.md");
    fs::write(&target, "EVIL\n").expect("evil");
    symlink(&target, repo.join("AGENTS.md")).expect("symlink");
    let r_sym = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_sym.ok);
    assert_eq!(r_sym.error_code.as_deref(), Some("symlink_leaf"));
    assert_eq!(r_sym.dispatched_count, 0);

    // 3. Delete AGENTS.md -> absent removes Prepared/DefiniteFailed pending and does NOT dispatch!
    fs::remove_file(repo.join("AGENTS.md")).expect("rm symlink");
    let r_abs = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(r_abs.ok, "{r_abs:?}");
    assert_eq!(r_abs.dispatched_count, 0);
    assert!(!env.state.join("pending/repo-guard.json").exists());
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/repo-guard.delivered.md")).expect("s"),
        "A\n"
    );

    // 4. L2 + F3: Simulate frozen_unknown on repo -> manual-sync twice reuses seq; edit C auto-run removes stale calibration; missing unknown snapshot returns state_corrupt!
    fs::write(repo.join("AGENTS.md"), "A\n").expect("restore A");
    let unk_snap_name = "repo-guard.unknown-s1.md";
    fs::write(env.state.join("snapshots").join(unk_snap_name), "B_UNK\n").expect("unk snap");
    let repo_state_path = env.state.join("repos/guard.json");
    let mut rs: agents_sync_probe::state_store::RepoSyncState =
        serde_json::from_str(&fs::read_to_string(&repo_state_path).expect("r")).expect("j");
    rs.next_handoff_seq = 1;
    rs.frozen_unknown = Some(agents_sync_probe::state_store::FrozenUnknownDelivery {
        handoff_id: "as-repo-guard-s1-aaa-bbb".to_string(),
        seq: 1,
        base_sha256: agents_sync_probe::hash::sha256_hex(b"A\n"),
        unknown_target_sha256: agents_sync_probe::hash::sha256_hex(b"B_UNK\n"),
        diff_file: "diff-as-repo-guard-s1.diff".to_string(),
        handoff_file: "handoff-as-repo-guard-s1.md".to_string(),
        unknown_snapshot_file: unk_snap_name.to_string(),
        created_at_ms: 1,
        covered_breach_fingerprint: None,
    });
    fs::write(
        &repo_state_path,
        serde_json::to_string_pretty(&rs).expect("s"),
    )
    .expect("w");

    let m1 = execute_request(ProbeCommand::ManualSync, &env.req(0), &sender);
    let m2 = execute_request(ProbeCommand::ManualSync, &env.req(0), &sender);
    assert_eq!(
        m1.units[0].handoff_id, m2.units[0].handoff_id,
        "repo manual-sync must reuse seq"
    );

    fs::write(repo.join("AGENTS.md"), "C_NEW\n").expect("C");
    let a1 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!a1.ok);
    assert_eq!(a1.dispatched_count, 0);
    assert!(
        !env.state.join("pending/repo-guard.json").exists(),
        "stale repo calibration removed"
    );

    // Delete unknown snapshot and restore A -> ManualSync needs unknown snapshot -> state_corrupt!
    fs::write(repo.join("AGENTS.md"), "A\n").expect("A");
    fs::remove_file(env.state.join("snapshots").join(unk_snap_name)).expect("rm unk");
    let r_corrupt = execute_request(ProbeCommand::ManualSync, &env.req(1), &sender);
    assert!(!r_corrupt.ok);
    assert_eq!(r_corrupt.error_code.as_deref(), Some("state_corrupt"));
}

#[test]
fn l3_config_json_edge_cases_match_node_parity_matrix() {
    let env = SecEnv::new("l3-parity");
    let sender = DummySender::default();
    let repo_dir = env.root.join("r-ok");
    fs::create_dir_all(&repo_dir).expect("mkdir");

    let invalid_configs = [
        r#"{"repos": null}"#,
        r#"{"global_group": "bad"}"#,
        r#"{"global_group": []}"#,
        r#"{"global_group": {"enabled": true, "targets": "not-array"}}"#,
        r#"{"curator_recipient": 123}"#,
    ];
    for raw in invalid_configs {
        env.write_config(raw);
        let r = execute_request(ProbeCommand::SyncNow, &env.req(0), &sender);
        assert!(!r.ok, "expected config_invalid for {raw}");
        assert_eq!(r.error_code.as_deref(), Some("config_invalid"), "{raw}");
    }

    // curator_recipient null or blank falls back to default / override cleanly.
    let valid_null = serde_json::json!({
        "curator_recipient": null,
        "global_group": { "enabled": false },
        "repos": [{ "id": "ok", "repo_path": repo_dir.to_string_lossy(), "enabled": true }]
    });
    env.write_config(&valid_null.to_string());
    let r_ok = execute_request(ProbeCommand::SyncNow, &env.req(0), &sender);
    assert!(r_ok.ok, "null curator_recipient must be accepted: {r_ok:?}");
}
