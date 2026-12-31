//! Integration tests for CHX-195 PR 1/2 (`agents-sync`):
//! - Atomic `record-writeback` baseline update and echo suppression
//! - Zero-business-write rejection order, `frozen_unknown` guard, and `sync.lock` retry
//! - Two-phase `WritebackIntent` crash recovery, `handoff_id`-bound pending cleanup, and interleaved edits
//! - Quiet-period debounce with mixed queues, retry pending, standalone `budget-alert`, and bypasses

#![cfg(unix)]

use agents_sync_probe::config::{
    DEFAULT_QUIET_PERIOD_SECS, ProbeRequest, load_effective_config_readonly,
};
use agents_sync_probe::hash::sha256_hex;
use agents_sync_probe::lock::StateLock;
use agents_sync_probe::orca_send::{CuratorSender, SendOutcome, SendRequest};
use agents_sync_probe::path_guard::VerifiedDir;
use agents_sync_probe::run_loop::{EXIT_TEMPFAIL, RunOptions, RunPolicy, execute_run_loop};
use agents_sync_probe::state_store::{
    BUDGET_ALERT_UNIT_ID, DispatchStatus, LegacyGlobalSyncState, PendingDispatch, load_pending,
    load_repo_state, save_global_state, save_pending, save_repo_state, write_json_atomic,
    write_snapshot_atomic,
};
use agents_sync_probe::writeback::{
    WritebackIntent, WritebackRequest, WritebackResponse, complete_writeback_intent,
    execute_record_writeback,
};
use agents_sync_probe::{ProbeCommand, execute_request, execute_request_with_options};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct WbEnv {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    config_path: PathBuf,
    repo_a: PathBuf,
    repo_b: PathBuf,
}

impl WbEnv {
    fn new(tag: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonicalize tmp");
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("as-chx195-{tag}-{}-{n}", std::process::id()));
        let home = root.join("home");
        let state = root.join("state");
        let config_path = home.join(".config/agents-sync/config.local.json");
        let repo_a = root.join("repos/alpha");
        let repo_b = root.join("repos/beta");
        fs::create_dir_all(&home).expect("mkdir home");
        fs::create_dir_all(&repo_a).expect("mkdir repo_a");
        fs::create_dir_all(&repo_b).expect("mkdir repo_b");
        Self {
            root,
            home,
            state,
            config_path,
            repo_a,
            repo_b,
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

    fn wb_req(&self, target: &Path, expected_sha256: &str) -> WritebackRequest {
        WritebackRequest {
            state_dir: self.state.to_string_lossy().to_string(),
            config_path: self.config_path.to_string_lossy().to_string(),
            explicit_config_path: false,
            home_dir: self.home.to_string_lossy().to_string(),
            target_path: target.to_string_lossy().to_string(),
            expected_sha256: expected_sha256.to_string(),
        }
    }

    fn write_file(&self, path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir parent");
        }
        fs::write(path, content).expect("write file");
    }

    fn write_config(&self, val: &serde_json::Value) {
        if let Some(parent) = self.config_path.parent() {
            fs::create_dir_all(parent).expect("mkdir cfg parent");
        }
        fs::write(&self.config_path, val.to_string()).expect("write cfg");
    }

    fn set_mtime_secs_ago(path: &Path, secs_ago: u64) {
        let ts = SystemTime::now()
            .checked_sub(Duration::from_secs(secs_ago))
            .expect("time sub");
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open for mtime")
            .set_modified(ts)
            .expect("set_modified");
    }

    fn snapshot_state_tree(&self) -> BTreeMap<String, Vec<u8>> {
        fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            let Ok(entries) = fs::read_dir(cur) else {
                return;
            };
            for ent in entries.flatten() {
                let p = ent.path();
                let rel = p
                    .strip_prefix(base)
                    .expect("strip prefix")
                    .to_string_lossy()
                    .to_string();
                if rel == "sync.lock" {
                    continue;
                }
                if p.is_dir() {
                    walk(base, &p, out);
                } else if p.is_file() {
                    out.insert(rel, fs::read(&p).expect("read snapshot file"));
                }
            }
        }
        let mut map = BTreeMap::new();
        walk(&self.state, &self.state, &mut map);
        map
    }
}

impl Drop for WbEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct RecordingSender {
    calls: Mutex<Vec<(String, String, String)>>,
    outcomes: Mutex<Vec<SendOutcome>>,
}

impl RecordingSender {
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

impl CuratorSender for RecordingSender {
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
                message_id: Some(format!("msg-{}", req.handoff_id)),
            }
        } else {
            q.remove(0)
        }
    }
}

fn fast_policy() -> RunPolicy {
    RunPolicy {
        lock_retry_delays_ms: [10, 20, 30],
        max_backoff_sleeps: 0,
        max_backoff_wait_ms: 0,
        max_cumulative_backoff_sleep_ms: 0,
        max_new_step_elapsed_ms: 30_000,
        write_settle_recent_ms: 0,
        write_settle_poll_ms: 0,
        write_settle_cap_ms: 0,
    }
}

#[test]
fn record_writeback_updates_repo_and_global_baseline_and_suppresses_echo() {
    let env = WbEnv::new("echo");
    let gemini = env.home.join(".gemini/config/AGENTS.md");
    let repo_agents = env.repo_a.join("AGENTS.md");
    env.write_file(&gemini, "# Global v1\n");
    env.write_file(&repo_agents, "# Repo v1\n");
    env.write_config(&serde_json::json!({
        "curator_recipient": "bot:curator",
        "global_group": {
            "enabled": true,
            "targets": ["~/.gemini/config/AGENTS.md"]
        },
        "repos": [{
            "id": "alpha",
            "repo_path": env.repo_a.to_string_lossy(),
            "enabled": true
        }]
    }));

    let sender = RecordingSender::new(vec![]);
    let seed = execute_request(ProbeCommand::StartupSync, &env.req(4), &sender);
    assert!(seed.ok, "seed failed: {:?}", seed);
    assert_eq!(seed.dispatched_count, 0);

    // Curator writes new synced versions and records writeback
    let repo_v2 = "# Repo v2 (curator synced)\n";
    let gemini_v2 = "# Global v2 (curator synced)\n";
    env.write_file(&repo_agents, repo_v2);
    env.write_file(&gemini, gemini_v2);
    let repo_sha = sha256_hex(repo_v2.as_bytes());
    let gemini_sha = sha256_hex(gemini_v2.as_bytes());

    let wb_repo = execute_record_writeback(&env.wb_req(&repo_agents, &repo_sha));
    assert!(wb_repo.ok, "repo writeback failed: {:?}", wb_repo);
    assert_eq!(wb_repo.unit_id.as_deref(), Some("repo-alpha"));
    assert_eq!(wb_repo.kind.as_deref(), Some("repo"));
    assert_eq!(wb_repo.recorded_sha256.as_deref(), Some(repo_sha.as_str()));

    // Verify tilde path works for global target
    let mut wb_global_req = env.wb_req(&gemini, &gemini_sha);
    wb_global_req.target_path = "~/.gemini/config/AGENTS.md".to_string();
    let wb_global = execute_record_writeback(&wb_global_req);
    assert!(wb_global.ok, "global writeback failed: {:?}", wb_global);
    assert_eq!(wb_global.unit_id.as_deref(), Some("global-gemini"));
    assert_eq!(wb_global.kind.as_deref(), Some("global_target"));
    assert_eq!(
        wb_global.recorded_sha256.as_deref(),
        Some(gemini_sha.as_str())
    );

    // Subsequent scheduled runs (quiet period on & off, aged mtime) must suppress echo completely
    WbEnv::set_mtime_secs_ago(&repo_agents, 120);
    WbEnv::set_mtime_secs_ago(&gemini, 120);
    for enforce_quiet in [true, false] {
        let opts = RunOptions {
            enforce_quiet_period: enforce_quiet,
            ..RunOptions::default()
        };
        let summary = execute_run_loop(&env.req(4), &opts, &fast_policy(), &sender);
        assert!(summary.ok, "run failed: {:?}", summary);
        assert_eq!(summary.dispatched_count, 0);
        for uid in ["repo-alpha", "global-gemini"] {
            let unit = summary
                .units
                .iter()
                .find(|u| u.unit_id == uid)
                .expect("unit present");
            assert_eq!(unit.action, "unchanged", "unit {uid} echoed: {:?}", unit);
        }
    }
    assert!(sender.calls().is_empty());
}

#[test]
fn record_writeback_zero_write_rejection_and_lock_busy_retry() {
    let env = WbEnv::new("reject-lock");
    let gemini = env.home.join(".gemini/config/AGENTS.md");
    let repo_agents = env.repo_a.join("AGENTS.md");
    env.write_file(&gemini, "# Global v1\n");
    env.write_file(&repo_agents, "# Repo v1\n");
    env.write_config(&serde_json::json!({
        "curator_recipient": "bot:curator",
        "global_group": {
            "enabled": true,
            "targets": ["~/.gemini/config/AGENTS.md"]
        },
        "repos": [{
            "id": "alpha",
            "repo_path": env.repo_a.to_string_lossy(),
            "enabled": true
        }]
    }));

    // Pre-populate unrecovered SentReceipt on repo-alpha, unmigrated legacy global_state.json,
    // and NO config_mode.json yet.
    let sr = VerifiedDir::ensure_private_dir(&env.state).expect("state dir");
    let snaps = sr.open_or_create_private_child("snapshots").expect("snaps");
    let v1_sha = sha256_hex(b"# Repo v1\n");
    let v2_sha = sha256_hex(b"# Repo v2 pending\n");
    write_snapshot_atomic(&snaps, "repo-alpha.delivered.md", b"# Repo v1\n").expect("snap");
    write_snapshot_atomic(&snaps, "repo-alpha.pending.md", b"# Repo v2 pending\n").expect("snap");
    let mut repo_st = load_repo_state(&sr, "alpha").expect("repo st");
    repo_st.delivered_sha256 = Some(v1_sha.clone());
    save_repo_state(&sr, "alpha", &repo_st).expect("save repo");
    let sent_pd = PendingDispatch {
        unit_id: "repo-alpha".to_string(),
        kind: "repo".to_string(),
        recipient: "bot:curator".to_string(),
        subject: "s".to_string(),
        handoff_id: "as-repo-alpha-s1-aaa-bbb".to_string(),
        seq: 1,
        base_sha256: v1_sha.clone(),
        target_sha256: v2_sha.clone(),
        diff_file: "d.diff".to_string(),
        handoff_file: "h.md".to_string(),
        status: DispatchStatus::SentReceipt {
            message_id: Some("m1".to_string()),
        },
        attempt_count: 1,
        next_retry_after_ms: 0,
        resolves_unknown_seq: None,
        is_calibration: false,
        covered_breach_fingerprint: None,
    };
    save_pending(&sr, &sent_pd).expect("save sent receipt");
    let legacy_global = LegacyGlobalSyncState {
        delivered_sha256: Some(sha256_hex(b"# Global v1\n")),
        local_desired_sha256: Some(sha256_hex(b"# Global v1\n")),
        next_handoff_seq: 1,
        intent: None,
        frozen_unknown: None,
        targets: Default::default(),
        migrated_to_per_host: false,
    };
    save_global_state(&sr, &legacy_global).expect("save legacy global");
    write_snapshot_atomic(&snaps, "global.delivered.md", b"# Global v1\n").expect("snap global");

    let before = env.snapshot_state_tree();
    assert!(!before.contains_key("config_mode.json"));

    // 1a. sha256_mismatch must NOT write config_mode.json, recover SentReceipt, or migrate legacy global
    let wrong_sha = "0".repeat(64);
    let r_mismatch = execute_record_writeback(&env.wb_req(&repo_agents, &wrong_sha));
    assert!(!r_mismatch.ok);
    assert!(!r_mismatch.retryable);
    assert_eq!(r_mismatch.error_code.as_deref(), Some("sha256_mismatch"));
    assert_eq!(env.snapshot_state_tree(), before);

    let r_global_mismatch = execute_record_writeback(&env.wb_req(&gemini, &wrong_sha));
    assert!(!r_global_mismatch.ok);
    assert!(!r_global_mismatch.retryable);
    assert_eq!(
        r_global_mismatch.error_code.as_deref(),
        Some("sha256_mismatch")
    );
    assert_eq!(env.snapshot_state_tree(), before);

    // 1b. Untracked target -> untracked_target, zero writes
    let untracked = env.root.join("repos/other/AGENTS.md");
    env.write_file(&untracked, "# Untracked\n");
    let r_untracked =
        execute_record_writeback(&env.wb_req(&untracked, &sha256_hex(b"# Untracked\n")));
    assert!(!r_untracked.ok);
    assert!(!r_untracked.retryable);
    assert_eq!(r_untracked.error_code.as_deref(), Some("untracked_target"));
    assert_eq!(env.snapshot_state_tree(), before);

    // 1c. 0-byte empty file -> empty_target_file, zero writes
    env.write_file(&repo_agents, "");
    let r_empty = execute_record_writeback(&env.wb_req(&repo_agents, &sha256_hex(b"")));
    assert!(!r_empty.ok);
    assert!(!r_empty.retryable);
    assert_eq!(r_empty.error_code.as_deref(), Some("empty_target_file"));
    assert_eq!(env.snapshot_state_tree(), before);

    // 1d. Real symlink target -> symlink_leaf, zero writes
    let real_file = env.root.join("real.md");
    env.write_file(&real_file, "# Real\n");
    fs::remove_file(&repo_agents).expect("rm repo_agents");
    symlink(&real_file, &repo_agents).expect("symlink");
    let r_sym = execute_record_writeback(&env.wb_req(&repo_agents, &sha256_hex(b"# Real\n")));
    assert!(!r_sym.ok);
    assert!(!r_sym.retryable);
    assert_eq!(r_sym.error_code.as_deref(), Some("symlink_leaf"));
    assert_eq!(env.snapshot_state_tree(), before);

    // Restore regular file and test InFlight -> frozen_unknown rejection
    fs::remove_file(&repo_agents).expect("rm symlink");
    env.write_file(&repo_agents, "# Repo v3\n");
    let v3_sha = sha256_hex(b"# Repo v3\n");
    let mut inflight_pd = sent_pd.clone();
    inflight_pd.status = DispatchStatus::InFlight;
    save_pending(&sr, &inflight_pd).expect("save inflight");
    let r_frozen = execute_record_writeback(&env.wb_req(&repo_agents, &v3_sha));
    assert!(!r_frozen.ok);
    assert!(!r_frozen.retryable);
    assert_eq!(r_frozen.error_code.as_deref(), Some("unit_frozen_unknown"));
    let st_after_freeze = load_repo_state(&sr, "alpha").expect("load repo");
    assert!(st_after_freeze.frozen_unknown.is_some());

    // Clear frozen_unknown to test lock busy retry (transient release -> succeeds)
    let mut st_clean = st_after_freeze;
    st_clean.frozen_unknown = None;
    save_repo_state(&sr, "alpha", &st_clean).expect("clear frozen");

    let lock_state_path = env.state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let holder = thread::spawn(move || {
        let dir = VerifiedDir::open_existing(&lock_state_path).expect("open state");
        let _guard = StateLock::acquire(&dir, 1_000).expect("hold lock");
        tx.send(()).expect("signal locked");
        thread::sleep(Duration::from_millis(2_200));
    });
    rx.recv_timeout(Duration::from_secs(3))
        .expect("holder acquired lock");
    let r_retry_ok = execute_record_writeback(&env.wb_req(&repo_agents, &v3_sha));
    holder.join().expect("join holder");
    assert!(
        r_retry_ok.ok,
        "expected retry after transient lock to succeed: {:?}",
        r_retry_ok
    );

    // Continuous lock held on same thread (flock is per open-file-description) -> CLI exit code 75
    let _held = StateLock::acquire(&sr, 1_000).expect("acquire persistent lock");
    let out = Command::new(env!("CARGO_BIN_EXE_agents-sync-probe"))
        .args([
            "record-writeback",
            "--target",
            &repo_agents.to_string_lossy(),
            "--expected-sha256",
            &v3_sha,
            "--config",
            &env.config_path.to_string_lossy(),
            "--state-dir",
            &env.state.to_string_lossy(),
            "--home-dir",
            &env.home.to_string_lossy(),
            "--json",
        ])
        .output()
        .expect("run cli record-writeback");
    assert_eq!(out.status.code(), Some(EXIT_TEMPFAIL));
    let parsed: WritebackResponse =
        serde_json::from_slice(&out.stdout).expect("parse cli json response");
    assert!(!parsed.ok);
    assert!(parsed.retryable);
    assert_eq!(parsed.error_code.as_deref(), Some("state_lock_busy"));
}

#[test]
fn record_writeback_intent_crash_recovery_and_interleaved_user_edit() {
    let env = WbEnv::new("crash-recovery");
    let repo_agents = env.repo_a.join("AGENTS.md");
    let b0 = "# Base B0\nline-keep\n";
    let b1 = "# Curator B1\nline-keep\nline-curator\n";
    let b2 = "# Curator B1 + User B2\nline-keep\nline-curator\nline-user\n";
    env.write_file(&repo_agents, b0);
    env.write_config(&serde_json::json!({
        "curator_recipient": "bot:curator",
        "global_group": { "enabled": false },
        "repos": [{
            "id": "alpha",
            "repo_path": env.repo_a.to_string_lossy(),
            "enabled": true
        }]
    }));

    let sender = RecordingSender::new(vec![]);
    let seed = execute_request(ProbeCommand::StartupSync, &env.req(4), &sender);
    assert!(seed.ok);

    // Interleaved edit B2 before curator's delayed record-writeback(sha_B1):
    // must return sha256_mismatch, preserve B2 on disk, and next sync dispatches B0 -> B2.
    env.write_file(&repo_agents, b2);
    let sha_b1 = sha256_hex(b1.as_bytes());
    let late = execute_record_writeback(&env.wb_req(&repo_agents, &sha_b1));
    assert!(!late.ok);
    assert!(!late.retryable);
    assert_eq!(late.error_code.as_deref(), Some("sha256_mismatch"));
    assert_eq!(fs::read_to_string(&repo_agents).expect("read b2"), b2);
    let sync_full = execute_request(ProbeCommand::SyncNow, &env.req(4), &sender);
    assert!(sync_full.ok);
    assert_eq!(sync_full.dispatched_count, 1);
    let first_call = sender.calls().pop().expect("sent call");
    assert!(first_call.2.contains("-# Base B0"));
    assert!(first_call.2.contains("+# Curator B1 + User B2"));

    // Reset baseline to B0, create Prepared pending h1, then simulate crash after writing
    // writebacks/repo-alpha.json & snapshots/repo-alpha.writeback.md + delivered.md (before state JSON & pending delete).
    let sr = VerifiedDir::open_existing(&env.state).expect("open state");
    let snaps = sr.open_or_create_private_child("snapshots").expect("snaps");
    let wb_dir = sr
        .open_or_create_private_child("writebacks")
        .expect("writebacks");
    write_snapshot_atomic(&snaps, "repo-alpha.delivered.md", b0.as_bytes()).expect("snap b0");
    let mut st = load_repo_state(&sr, "alpha").expect("repo st");
    st.delivered_sha256 = Some(sha256_hex(b0.as_bytes()));
    st.local_desired_sha256 = Some(sha256_hex(b0.as_bytes()));
    save_repo_state(&sr, "alpha", &st).expect("save repo st");

    let old_pd = PendingDispatch {
        unit_id: "repo-alpha".to_string(),
        kind: "repo".to_string(),
        recipient: "bot:curator".to_string(),
        subject: "s".to_string(),
        handoff_id: "as-repo-alpha-s2-old".to_string(),
        seq: 2,
        base_sha256: sha256_hex(b0.as_bytes()),
        target_sha256: sha_b1.clone(),
        diff_file: "d2.diff".to_string(),
        handoff_file: "h2.md".to_string(),
        status: DispatchStatus::Prepared,
        attempt_count: 0,
        next_retry_after_ms: 0,
        resolves_unknown_seq: None,
        is_calibration: false,
        covered_breach_fingerprint: None,
    };
    save_pending(&sr, &old_pd).expect("save old pending");
    write_snapshot_atomic(&snaps, "repo-alpha.writeback.md", b1.as_bytes()).expect("stage b1");
    write_snapshot_atomic(&snaps, "repo-alpha.delivered.md", b1.as_bytes())
        .expect("partial delivered");
    let intent_match = WritebackIntent {
        unit_id: "repo-alpha".to_string(),
        kind: "repo".to_string(),
        target_id: "alpha".to_string(),
        recorded_sha256: sha_b1.clone(),
        staged_snapshot_file: "repo-alpha.writeback.md".to_string(),
        clear_pending_handoff_id: Some("as-repo-alpha-s2-old".to_string()),
    };
    write_json_atomic(&wb_dir, "repo-alpha.json", &intent_match).expect("write intent");

    // User edits B2 on disk before recovery completes
    env.write_file(&repo_agents, b2);
    // Complete intent directly: must delete matching pending (returns Ok(true)), and second call returns Ok(false)
    assert!(complete_writeback_intent(&sr, "repo-alpha").expect("recover intent 1"));
    assert!(!complete_writeback_intent(&sr, "repo-alpha").expect("no intent left"));
    assert!(load_pending(&sr, "repo-alpha").expect("load pd").is_none());
    assert_eq!(
        load_repo_state(&sr, "alpha")
            .expect("st")
            .delivered_sha256
            .as_deref(),
        Some(sha_b1.as_str())
    );

    // Next sync dispatches ONLY B1 -> B2 incremental diff!
    let sender2 = RecordingSender::new(vec![]);
    let sync_inc = execute_request(ProbeCommand::SyncNow, &env.req(4), &sender2);
    assert!(sync_inc.ok, "sync_inc failed: {:?}", sync_inc);
    assert_eq!(sync_inc.dispatched_count, 1);
    let inc_body = &sender2.calls()[0].2;
    assert!(
        inc_body.contains("-# Curator B1") && inc_body.contains("+line-user"),
        "expected B1->B2 incremental diff, got:\n{inc_body}"
    );
    assert!(
        !inc_body.contains("Base B0"),
        "must not contain old B0 in incremental diff"
    );

    // Same SHA-256 different handoff_id protection:
    // Both clear_pending_handoff_id = None AND Some("different-id") must NOT delete new pending!
    let new_pd = PendingDispatch {
        handoff_id: "as-repo-alpha-s9-new".to_string(),
        seq: 9,
        target_sha256: sha_b1.clone(),
        ..old_pd.clone()
    };
    for clear_id in [None, Some("as-repo-alpha-s2-other".to_string())] {
        save_pending(&sr, &new_pd).expect("save new pd");
        write_snapshot_atomic(&snaps, "repo-alpha.writeback.md", b1.as_bytes()).expect("stage");
        let intent_other = WritebackIntent {
            clear_pending_handoff_id: clear_id,
            ..intent_match.clone()
        };
        write_json_atomic(&wb_dir, "repo-alpha.json", &intent_other).expect("write intent");
        let deleted = complete_writeback_intent(&sr, "repo-alpha").expect("complete");
        assert!(
            !deleted,
            "must NOT delete pending with mismatched/None clear_pending_handoff_id"
        );
        let still = load_pending(&sr, "repo-alpha")
            .expect("load")
            .expect("pending preserved");
        assert_eq!(still.handoff_id, "as-repo-alpha-s9-new");
    }

    // Corrupt staged snapshot or mismatched target_id/staged_snapshot_file -> fail closed & preserve intent & pause budget-alert
    let bot_soul = env.home.join(".orca/bots/helper/SOUL.md");
    env.write_file(&bot_soul, &"X".repeat(25_000));
    write_snapshot_atomic(&snaps, "repo-alpha.writeback.md", b"corrupt content").expect("corrupt");
    write_json_atomic(&wb_dir, "repo-alpha.json", &intent_match).expect("write corrupt intent");
    let err = complete_writeback_intent(&sr, "repo-alpha").expect_err("must fail on hash mismatch");
    assert_eq!(err, "writeback_intent_corrupt");
    assert!(env.state.join("writebacks/repo-alpha.json").exists());

    // Normal reconcile_repo must fail closed with state_recovery_failed, zero dispatch, and pause budget-alert
    let sender3 = RecordingSender::new(vec![]);
    let fail_sync = execute_request(ProbeCommand::SyncNow, &env.req(4), &sender3);
    assert!(!fail_sync.ok);
    assert_eq!(fail_sync.dispatched_count, 0);
    let repo_out = fail_sync
        .units
        .iter()
        .find(|u| u.unit_id == "repo-alpha")
        .expect("repo-alpha outcome");
    assert_eq!(
        repo_out.error_code.as_deref(),
        Some("state_recovery_failed")
    );
    assert!(
        !fail_sync
            .units
            .iter()
            .any(|u| u.unit_id == BUDGET_ALERT_UNIT_ID),
        "budget-alert must pause on state_recovery_failed"
    );

    // Also test intent field mismatch (wrong target_id / staged_snapshot_file)
    write_snapshot_atomic(&snaps, "repo-alpha.writeback.md", b1.as_bytes()).expect("restore stage");
    let mut bad_intent = intent_match.clone();
    bad_intent.target_id = "beta".to_string();
    write_json_atomic(&wb_dir, "repo-alpha.json", &bad_intent).expect("write bad intent");
    assert_eq!(
        complete_writeback_intent(&sr, "repo-alpha").expect_err("mismatch target_id"),
        "writeback_intent_corrupt"
    );
    assert!(env.state.join("writebacks/repo-alpha.json").exists());
}

#[test]
fn quiet_period_mixed_queue_retry_budget_alert_and_bypasses() {
    let env = WbEnv::new("quiet");
    let repo_a_md = env.repo_a.join("AGENTS.md");
    let repo_b_md = env.repo_b.join("AGENTS.md");
    env.write_file(&repo_a_md, "# Alpha v1\n");
    env.write_file(&repo_b_md, "# Beta v1\n");
    env.write_config(&serde_json::json!({
        "curator_recipient": "bot:curator",
        "global_group": { "enabled": false },
        "repos": [
            { "id": "alpha", "repo_path": env.repo_a.to_string_lossy(), "enabled": true },
            { "id": "beta", "repo_path": env.repo_b.to_string_lossy(), "enabled": true }
        ]
    }));

    // Backward-compat config omitting quiet_period_secs loads default 60
    let (eff_default, _, _) =
        load_effective_config_readonly(&env.req(4), None, &env.home, &env.state)
            .expect("load default config");
    assert_eq!(eff_default.quiet_period_secs, DEFAULT_QUIET_PERIOD_SECS);

    // Seed both repos
    let sender = RecordingSender::new(vec![]);
    let seed = execute_request(ProbeCommand::StartupSync, &env.req(4), &sender);
    assert!(seed.ok);

    // 1a. Unit A edited <60s ago + non-watched bot SOUL.md breaching budget ->
    //     Unit A is quiet_period_deferred, standalone budget-alert dispatches immediately!
    let bot_soul = env.home.join(".orca/bots/helper/SOUL.md");
    env.write_file(&bot_soul, &"A".repeat(25_000));
    env.write_file(&repo_a_md, "# Alpha v2 fresh\n");
    let quiet_opts = RunOptions {
        enforce_quiet_period: true,
        ..RunOptions::default()
    };
    let s1a = RecordingSender::new(vec![]);
    let sum1a = execute_run_loop(&env.req(4), &quiet_opts, &fast_policy(), &s1a);
    assert!(sum1a.ok, "1a failed: {:?}", sum1a);
    assert_eq!(sum1a.exit_code, 0);
    assert_eq!(sum1a.dispatched_count, 1);
    assert!(!sum1a.has_more_pending);
    assert_eq!(sum1a.retry_after_ms, None);
    let unit_a = sum1a
        .units
        .iter()
        .find(|u| u.unit_id == "repo-alpha")
        .expect("unit A");
    assert_eq!(unit_a.action, "quiet_period_deferred");
    assert_eq!(s1a.calls().len(), 1);
    assert!(s1a.calls()[0].0.contains(BUDGET_ALERT_UNIT_ID));

    // Also test when Unit A has DefiniteFailed pending while still in quiet period:
    // must NOT trigger backoff retry_after_ms or block a NEW budget-alert FP_cur2!
    {
        let sr = VerifiedDir::open_existing(&env.state).expect("open state");
        let mut pd = load_pending(&sr, "repo-alpha")
            .expect("load pd")
            .expect("pd exists");
        pd.status = DispatchStatus::DefiniteFailed;
        pd.attempt_count = 1;
        pd.next_retry_after_ms = u64::MAX / 2;
        save_pending(&sr, &pd).expect("save definite failed");
    }
    env.write_file(&bot_soul, &"B".repeat(25_500));
    let s1a_retry = RecordingSender::new(vec![]);
    let sum1a_retry = execute_run_loop(&env.req(4), &quiet_opts, &fast_policy(), &s1a_retry);
    assert!(sum1a_retry.ok, "1a retry failed: {:?}", sum1a_retry);
    assert_eq!(sum1a_retry.exit_code, 0);
    assert_eq!(sum1a_retry.dispatched_count, 1);
    assert_eq!(sum1a_retry.retry_after_ms, None);
    assert!(!sum1a_retry.has_more_pending);
    assert!(s1a_retry.calls()[0].0.contains(BUDGET_ALERT_UNIT_ID));

    // 1b(i). Mixed queue: ready Unit B (mtime > 65s) + quiet Unit A (< 60s) + new SOUL.md breach ->
    //        piggybacked on Unit B, no standalone budget-alert!
    env.write_file(&bot_soul, &"C".repeat(26_000));
    env.write_file(&repo_b_md, "# Beta v2 aged\n");
    WbEnv::set_mtime_secs_ago(&repo_b_md, 120);
    let s1b = RecordingSender::new(vec![]);
    let sum1b = execute_run_loop(&env.req(4), &quiet_opts, &fast_policy(), &s1b);
    assert!(sum1b.ok, "1b failed: {:?}", sum1b);
    assert_eq!(sum1b.dispatched_count, 1);
    assert!(s1b.calls()[0].0.contains("repo-beta"));
    assert!(
        !s1b.calls()
            .iter()
            .any(|c| c.0.contains(BUDGET_ALERT_UNIT_ID)),
        "must piggyback on ready Unit B"
    );

    // 1b(ii). Pre-existing Unit B pending with OLD breach fingerprint (disk unchanged, mtime > 65s)
    //         + SOUL.md changes to NEW FP_cur + Unit A in quiet period ->
    //         same run dispatches BOTH Unit B and standalone budget-alert!
    env.write_file(&repo_b_md, "# Beta v3 old-fp\n");
    WbEnv::set_mtime_secs_ago(&repo_b_md, 120);
    // Stage Unit B pending with old fingerprint by running with max_dispatches = 0
    let noop = RecordingSender::new(vec![]);
    let stage_b = execute_request_with_options(ProbeCommand::SyncNow, &env.req(0), true, &noop);
    assert!(stage_b.ok);
    // Now mutate SOUL.md to produce a brand-new breach fingerprint while Unit B disk is unchanged
    env.write_file(&bot_soul, &"D".repeat(26_500));
    let s1b2 = RecordingSender::new(vec![]);
    let sum1b2 = execute_run_loop(&env.req(4), &quiet_opts, &fast_policy(), &s1b2);
    assert!(sum1b2.ok, "1b2 failed: {:?}", sum1b2);
    assert_eq!(sum1b2.dispatched_count, 2);
    let calls_1b2 = s1b2.calls();
    let ids: Vec<&str> = calls_1b2.iter().map(|c| c.0.as_str()).collect();
    assert!(ids.iter().any(|id| id.contains("repo-beta")));
    assert!(ids.iter().any(|id| id.contains(BUDGET_ALERT_UNIT_ID)));

    // 2a. Roll back Unit A mtime by 65s (and reset next_retry_after_ms=0 so ready) -> dispatches!
    {
        let sr = VerifiedDir::open_existing(&env.state).expect("open state");
        let mut pd = load_pending(&sr, "repo-alpha")
            .expect("load pd")
            .expect("pd exists");
        pd.status = DispatchStatus::Prepared;
        pd.attempt_count = 0;
        pd.next_retry_after_ms = 0;
        save_pending(&sr, &pd).expect("reset pd");
    }
    WbEnv::set_mtime_secs_ago(&repo_a_md, 65);
    let s_aged = RecordingSender::new(vec![]);
    let sum_aged = execute_run_loop(&env.req(4), &quiet_opts, &fast_policy(), &s_aged);
    assert!(sum_aged.ok);
    assert_eq!(sum_aged.dispatched_count, 1);
    assert!(s_aged.calls()[0].0.contains("repo-alpha"));

    // 2b. --manual bypasses quiet period even on fresh mtime
    env.write_file(&repo_a_md, "# Alpha v3 manual\n");
    let s_manual = RecordingSender::new(vec![]);
    let manual_opts = RunOptions {
        manual: true,
        enforce_quiet_period: true,
        ..RunOptions::default()
    };
    let sum_manual = execute_run_loop(&env.req(4), &manual_opts, &fast_policy(), &s_manual);
    assert!(sum_manual.ok);
    assert_eq!(sum_manual.dispatched_count, 1);

    // 2c. --startup bypasses quiet period even on fresh mtime
    env.write_file(&repo_a_md, "# Alpha v4 startup\n");
    let s_startup = RecordingSender::new(vec![]);
    let startup_opts = RunOptions {
        startup: true,
        enforce_quiet_period: true,
        ..RunOptions::default()
    };
    let sum_startup = execute_run_loop(&env.req(4), &startup_opts, &fast_policy(), &s_startup);
    assert!(sum_startup.ok);
    assert_eq!(sum_startup.dispatched_count, 1);

    // 2d. quiet_period_secs = 0 disables deferral even with enforce_quiet_period = true
    env.write_config(&serde_json::json!({
        "curator_recipient": "bot:curator",
        "quiet_period_secs": 0,
        "global_group": { "enabled": false },
        "repos": [
            { "id": "alpha", "repo_path": env.repo_a.to_string_lossy(), "enabled": true },
            { "id": "beta", "repo_path": env.repo_b.to_string_lossy(), "enabled": true }
        ]
    }));
    env.write_file(&repo_a_md, "# Alpha v5 zero-quiet\n");
    let s_zero = RecordingSender::new(vec![]);
    let sum_zero = execute_run_loop(&env.req(4), &quiet_opts, &fast_policy(), &s_zero);
    assert!(sum_zero.ok);
    assert_eq!(sum_zero.dispatched_count, 1);

    // 2e. Legacy "global" migration pending item is NOT deferred even when enforce_quiet_period = true
    {
        let leg_env = WbEnv::new("legacy-quiet-bypass");
        let gemini = leg_env.home.join(".gemini/config/AGENTS.md");
        leg_env.write_file(&gemini, "# Legacy global new\n");
        leg_env.write_config(&serde_json::json!({
            "curator_recipient": "bot:curator",
            "quiet_period_secs": 60,
            "global_group": {
                "enabled": true,
                "targets": ["~/.gemini/config/AGENTS.md"]
            },
            "repos": []
        }));
        let sr = VerifiedDir::ensure_private_dir(&leg_env.state).expect("state dir");
        let snaps = sr.open_or_create_private_child("snapshots").expect("snaps");
        let handoffs = sr
            .open_or_create_private_child("handoffs")
            .expect("handoffs");
        write_snapshot_atomic(&snaps, "global.delivered.md", b"# Old\n").expect("old snap");
        write_snapshot_atomic(&snaps, "global.pending.md", b"# Legacy global new\n")
            .expect("pending snap");
        write_snapshot_atomic(&handoffs, "handoff-legacy.md", b"# Legacy handoff\n")
            .expect("handoff");
        save_global_state(
            &sr,
            &LegacyGlobalSyncState {
                delivered_sha256: Some(sha256_hex(b"# Old\n")),
                local_desired_sha256: Some(sha256_hex(b"# Legacy global new\n")),
                next_handoff_seq: 1,
                intent: None,
                frozen_unknown: None,
                targets: Default::default(),
                migrated_to_per_host: false,
            },
        )
        .expect("save legacy state");
        save_pending(
            &sr,
            &PendingDispatch {
                unit_id: "global".to_string(),
                kind: "global".to_string(),
                recipient: "bot:curator".to_string(),
                subject: "legacy".to_string(),
                handoff_id: "as-global-s1-aaa-bbb".to_string(),
                seq: 1,
                base_sha256: sha256_hex(b"# Old\n"),
                target_sha256: sha256_hex(b"# Legacy global new\n"),
                diff_file: "diff-legacy.diff".to_string(),
                handoff_file: "handoff-legacy.md".to_string(),
                status: DispatchStatus::Prepared,
                attempt_count: 0,
                next_retry_after_ms: 0,
                resolves_unknown_seq: None,
                is_calibration: false,
                covered_breach_fingerprint: None,
            },
        )
        .expect("save legacy pending");

        let s_leg = RecordingSender::new(vec![]);
        let leg_resp =
            execute_request_with_options(ProbeCommand::SyncNow, &leg_env.req(4), true, &s_leg);
        assert!(leg_resp.ok, "legacy bypass failed: {:?}", leg_resp);
        assert_eq!(leg_resp.dispatched_count, 1);
        assert_eq!(s_leg.calls()[0].0, "as-global-s1-aaa-bbb");
    }

    // Config validation rejects quiet_period_secs > 600
    env.write_config(&serde_json::json!({
        "curator_recipient": "bot:curator",
        "quiet_period_secs": 601,
        "global_group": { "enabled": false },
        "repos": []
    }));
    let err = load_effective_config_readonly(&env.req(4), None, &env.home, &env.state)
        .expect_err("must reject > 600");
    assert_eq!(err.0, "config_invalid");

    // 3. CLI `record-writeback --help` exits 0
    let help = Command::new(env!("CARGO_BIN_EXE_agents-sync-probe"))
        .args(["record-writeback", "--help"])
        .output()
        .expect("run --help");
    assert_eq!(help.status.code(), Some(0));
}

#[test]
fn f4_open_existing_private_child_tightens_group_world_mode_to_0700() {
    use std::os::unix::fs::PermissionsExt;

    let env = WbEnv::new("f4-chmod");
    let sr = VerifiedDir::ensure_private_dir(&env.state).expect("state dir");
    let snaps = sr.open_or_create_private_child("snapshots").expect("snaps");
    let wb_path = env.state.join("writebacks");
    fs::create_dir_all(&wb_path).expect("mkdir writebacks");
    fs::set_permissions(&wb_path, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
    assert_eq!(
        fs::metadata(&wb_path).expect("meta").permissions().mode() & 0o777,
        0o755
    );

    let body = b"# Tightened writeback\n";
    let sha = sha256_hex(body);
    write_snapshot_atomic(&snaps, "repo-alpha.writeback.md", body).expect("stage");
    let intent = WritebackIntent {
        unit_id: "repo-alpha".to_string(),
        kind: "repo".to_string(),
        target_id: "alpha".to_string(),
        recorded_sha256: sha,
        staged_snapshot_file: "repo-alpha.writeback.md".to_string(),
        clear_pending_handoff_id: None,
    };
    fs::write(
        wb_path.join("repo-alpha.json"),
        serde_json::to_vec_pretty(&intent).expect("ser"),
    )
    .expect("write intent directly");

    // Directly call complete_writeback_intent (bypassing open_or_create_private_child)
    let cleared = complete_writeback_intent(&sr, "repo-alpha").expect("complete intent");
    assert!(!cleared);
    assert_eq!(
        fs::metadata(&wb_path).expect("meta").permissions().mode() & 0o777,
        0o700,
        "open_existing_private_child must tighten 0o077 group/world bits to 0o700"
    );
}
