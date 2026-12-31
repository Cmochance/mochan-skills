//! Integration tests for CHX-190 rule byte-budget sampling, read-only CLI,
//! cross-round receipt & completeness guards, manual batch coordination,
//! just-committed artifact mtime pruning, and `budget-alert` `frozen_unknown` lifecycle.

#![cfg(unix)]

use agents_sync_probe::budget_collect::collect_budget_report;
use agents_sync_probe::budget_model::{BudgetLevel, BudgetReport};
use agents_sync_probe::budget_sync::commit_budget_alert_sent_receipt;
use agents_sync_probe::config::{
    EffectiveConfig, EffectiveGlobalTarget, ProbeRequest, load_effective_config_readonly,
};
use agents_sync_probe::hash::sha256_hex;
use agents_sync_probe::orca_send::{CuratorSender, OrcaCliSender, SendOutcome, SendRequest};
use agents_sync_probe::path_guard::VerifiedDir;
use agents_sync_probe::run_loop::{RunOptions, RunPolicy, execute_run_loop};
use agents_sync_probe::state_store::{
    BUDGET_ALERT_UNIT_ID, BudgetAlertSyncState, DispatchStatus, PendingDispatch,
    collect_all_protected_artifacts, load_budget_state, load_pending, save_pending,
};
use agents_sync_probe::{ProbeCommand, execute_request};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct BudgetEnv {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    config_path: PathBuf,
}

impl BudgetEnv {
    fn new(tag: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonicalize tmp");
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("as-budget-{tag}-{}-{n}", std::process::id()));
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

    fn write_home_bytes(&self, rel: &str, content: &[u8]) -> PathBuf {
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

    fn write_script(&self, name: &str, body: &str) -> PathBuf {
        let p = self.root.join(name);
        fs::write(&p, body).expect("write script");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).expect("chmod");
        p
    }

    fn read_budget_state(&self) -> BudgetAlertSyncState {
        let sr = VerifiedDir::open_existing(&self.state).expect("open state");
        load_budget_state(&sr).expect("load budget_state")
    }

    fn set_pending_retry_now(&self, unit_id: &str) {
        let sr = VerifiedDir::open_existing(&self.state).expect("open state");
        let mut pd = load_pending(&sr, unit_id)
            .expect("load pending")
            .expect("pending exists");
        pd.next_retry_after_ms = 0;
        save_pending(&sr, &pd).expect("save pending");
    }
}

impl Drop for BudgetEnv {
    fn drop(&mut self) {
        // Restore any restricted permissions before cleanup
        fn restore_perms(dir: &Path) {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
            if let Ok(entries) = fs::read_dir(dir) {
                for ent in entries.flatten() {
                    let p = ent.path();
                    if p.is_symlink() {
                        continue;
                    }
                    if p.is_dir() {
                        restore_perms(&p);
                    } else {
                        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o600));
                    }
                }
            }
        }
        restore_perms(&self.root);
        let _ = fs::remove_dir_all(&self.root);
    }
}

type SendHook = Box<dyn Fn(&SendRequest<'_>, usize) + Send + Sync>;

struct ScriptedSender {
    calls: Mutex<Vec<(String, String, String)>>,
    outcomes: Mutex<Vec<SendOutcome>>,
    on_send: Option<SendHook>,
}

impl ScriptedSender {
    fn new(outcomes: Vec<SendOutcome>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            outcomes: Mutex::new(outcomes),
            on_send: None,
        }
    }

    fn with_hook(
        outcomes: Vec<SendOutcome>,
        hook: impl Fn(&SendRequest<'_>, usize) + Send + Sync + 'static,
    ) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            outcomes: Mutex::new(outcomes),
            on_send: Some(Box::new(hook)),
        }
    }

    fn calls(&self) -> Vec<(String, String, String)> {
        self.calls.lock().expect("lock").clone()
    }
}

impl CuratorSender for ScriptedSender {
    fn send(&self, req: &SendRequest<'_>) -> SendOutcome {
        let body = fs::read_to_string(req.body_file).unwrap_or_default();
        let idx = {
            let mut c = self.calls.lock().expect("lock");
            c.push((req.handoff_id.to_string(), req.subject.to_string(), body));
            c.len() - 1
        };
        if let Some(ref hook) = self.on_send {
            hook(req, idx);
        }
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

fn empty_eff(home: &Path) -> EffectiveConfig {
    EffectiveConfig {
        curator_recipient: "bot:curator".to_string(),
        quiet_period_secs: agents_sync_probe::config::DEFAULT_QUIET_PERIOD_SECS,
        global_enabled: false,
        global_targets: vec![EffectiveGlobalTarget {
            id: "gemini".to_string(),
            unit_id: "global-gemini".to_string(),
            host_label: "gemini".to_string(),
            path: home.join(".gemini/config/AGENTS.md"),
            subject: "s".to_string(),
            project: "p".to_string(),
        }],
        repos: Vec::new(),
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
fn plugin_manifest_priority_user_override_non_plugin_skip_and_degraded_config() {
    let env = BudgetEnv::new("plugin-prio");
    // Plugin "dual" has BOTH .antigravity-plugin/plugin.json (disabled: true) and root plugin.json (disabled: false).
    env.write_home(
        ".gemini/config/plugins/dual/.antigravity-plugin/plugin.json",
        r#"{"name":"dual","disabled":true}"#,
    );
    env.write_home(
        ".gemini/config/plugins/dual/plugin.json",
        r#"{"name":"dual","disabled":false}"#,
    );
    env.write_home(
        ".gemini/config/plugins/dual/rules/rule.md",
        &"D".repeat(5_000),
    );
    // Non-plugin directory (no manifest at either path) must be skipped silently.
    env.write_home(
        ".gemini/config/plugins/misc_dir/rules/ignored.md",
        &"M".repeat(30_000),
    );
    // config.json with unrelated userSettings must not break or be parsed.
    env.write_home(
        ".gemini/config/config.json",
        r#"{"userSettings":{"apiKey":"secret-not-touched"},"plugins":{}}"#,
    );

    let eff = empty_eff(&env.home);
    let r1 = collect_budget_report(&env.home, &eff);
    assert!(r1.complete, "diagnostics: {:?}", r1.diagnostics);
    assert!(r1.ok);
    assert!(
        !r1.single_files.iter().any(|f| f.label.contains("dual")),
        ".antigravity-plugin/plugin.json disabled:true must override root plugin.json"
    );
    assert!(
        !r1.single_files.iter().any(|f| f.label.contains("misc_dir")),
        "directory without manifest must be skipped silently"
    );

    // Explicit user config.json enabled:true overrides manifest disabled:true
    env.write_home(
        ".gemini/config/config.json",
        r#"{"userSettings":{"apiKey":"secret"},"plugins":{"dual":{"enabled":true}}}"#,
    );
    let r2 = collect_budget_report(&env.home, &eff);
    assert!(r2.complete);
    assert!(
        r2.single_files
            .iter()
            .any(|f| f.label == "plugin:dual/rule.md" && f.bytes == 5_000)
    );

    // Corrupt config.json marks complete=false (config_json_invalid) AND conservatively enables disabled plugin
    env.write_home(".gemini/config/config.json", "{not valid json");
    let r3 = collect_budget_report(&env.home, &eff);
    assert!(!r3.complete);
    assert!(!r3.ok);
    assert!(
        r3.diagnostics
            .iter()
            .any(|d| d.code == "config_json_invalid")
    );
    assert!(
        r3.single_files
            .iter()
            .any(|f| f.label == "plugin:dual/rule.md"),
        "degraded config.json must conservatively include plugin rules"
    );
}

#[test]
fn oversize_4mb_head_peek_distinguishes_manual_always_on_and_unclosed() {
    let env = BudgetEnv::new("oversize-4mb");
    env.write_home(
        ".gemini/config/plugins/bigp/plugin.json",
        r#"{"name":"bigp"}"#,
    );

    let big_body = vec![b'A'; 4_200_000];
    let mut manual_buf = b"---\ntrigger: manual\n---\n".to_vec();
    manual_buf.extend_from_slice(&big_body);
    env.write_home_bytes(
        ".gemini/config/plugins/bigp/rules/manual_big.md",
        &manual_buf,
    );

    let mut always_buf = b"---\ntrigger: always_on\n---\n".to_vec();
    always_buf.extend_from_slice(&big_body);
    env.write_home_bytes(
        ".gemini/config/plugins/bigp/rules/always_big.md",
        &always_buf,
    );

    let eff = empty_eff(&env.home);
    let r1 = collect_budget_report(&env.home, &eff);
    assert!(r1.complete, "diagnostics: {:?}", r1.diagnostics);
    assert!(
        !r1.single_files
            .iter()
            .any(|f| f.label.contains("manual_big.md")),
        "4.1 MiB trigger:manual rule must be skipped cleanly"
    );
    let always_row = r1
        .single_files
        .iter()
        .find(|f| f.label == "plugin:bigp/always_big.md")
        .expect("always_big counted");
    assert_eq!(always_row.level, BudgetLevel::OverLimit);
    assert_eq!(always_row.bytes, always_buf.len());
    assert!(always_row.sha256.starts_with("oversize-"));

    // Add 4.1 MiB file whose frontmatter isn't closed within the first 8 KiB
    let mut unclosed_buf = b"---\ndescription: ".to_vec();
    unclosed_buf.extend_from_slice(&vec![b'x'; 9_000]);
    unclosed_buf.extend_from_slice(b"\ntrigger: manual\n---\n");
    unclosed_buf.extend_from_slice(&big_body);
    env.write_home_bytes(
        ".gemini/config/plugins/bigp/rules/unclosed_big.md",
        &unclosed_buf,
    );

    let r2 = collect_budget_report(&env.home, &eff);
    assert!(!r2.complete);
    assert!(!r2.ok);
    assert!(
        r2.diagnostics
            .iter()
            .any(|d| d.code == "oversize_frontmatter_unclosed")
    );
    assert!(
        r2.single_files
            .iter()
            .any(|f| f.label == "plugin:bigp/unclosed_big.md" && f.level == BudgetLevel::OverLimit)
    );
}

#[test]
fn budget_cli_is_strictly_readonly_and_enforces_exit_codes() {
    let bin = env!("CARGO_BIN_EXE_agents-sync-probe");
    let env = BudgetEnv::new("budget-cli");
    env.write_home(".gemini/config/AGENTS.md", &"W".repeat(21_000)); // Warn only (< 24000)

    // 1. Unknown flag -> exit code 2
    let bad_arg = Command::new(bin)
        .args(["budget", "--nonexistent-flag"])
        .output()
        .expect("run bin");
    assert_eq!(bad_arg.status.code(), Some(2));

    // 2. Warn-only + complete -> exit code 0 for both default and --check; zero state_dir creation!
    let ok_check = Command::new(bin)
        .args([
            "budget",
            "--json",
            "--check",
            "--home-dir",
            &env.home.to_string_lossy(),
            "--state-dir",
            &env.state.to_string_lossy(),
        ])
        .output()
        .expect("run bin");
    assert_eq!(
        ok_check.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&ok_check.stderr)
    );
    let rep: BudgetReport = serde_json::from_slice(&ok_check.stdout).expect("parse budget json");
    assert!(rep.ok && rep.complete && rep.warn_count == 1 && rep.over_limit_count == 0);
    assert!(
        !env.state.exists(),
        "budget CLI must never create state_dir or config_mode.json"
    );

    // 3. OverLimit -> exit 0 without --check, exit 1 with --check
    env.write_home(".orca/bots/dev/SOUL.md", &"O".repeat(25_000));
    let over_no_check = Command::new(bin)
        .args([
            "budget",
            "--json",
            "--home-dir",
            &env.home.to_string_lossy(),
            "--state-dir",
            &env.state.to_string_lossy(),
        ])
        .output()
        .expect("run bin");
    assert_eq!(over_no_check.status.code(), Some(0));
    let over_check = Command::new(bin)
        .args([
            "budget",
            "--json",
            "--check",
            "--home-dir",
            &env.home.to_string_lossy(),
            "--state-dir",
            &env.state.to_string_lossy(),
        ])
        .output()
        .expect("run bin");
    assert_eq!(over_check.status.code(), Some(1));

    // 4. Incomplete sampling (no breaches, but corrupt config.json) -> exit 0 without --check, exit 1 with --check
    env.write_home(".orca/bots/dev/SOUL.md", "slim\n");
    env.write_home(".gemini/config/config.json", "{broken");
    let inc_no_check = Command::new(bin)
        .args([
            "budget",
            "--home-dir",
            &env.home.to_string_lossy(),
            "--state-dir",
            &env.state.to_string_lossy(),
        ])
        .output()
        .expect("run bin");
    assert_eq!(inc_no_check.status.code(), Some(0));
    let inc_check = Command::new(bin)
        .args([
            "budget",
            "--json",
            "--check",
            "--home-dir",
            &env.home.to_string_lossy(),
            "--state-dir",
            &env.state.to_string_lossy(),
        ])
        .output()
        .expect("run bin");
    assert_eq!(inc_check.status.code(), Some(1));
    let inc_rep: BudgetReport = serde_json::from_slice(&inc_check.stdout).expect("parse inc json");
    assert!(!inc_rep.complete && !inc_rep.ok);

    // 5. Invalid explicit config file -> exit 1
    let bad_cfg = env.root.join("bad_config.json");
    fs::write(&bad_cfg, "{not-json").expect("write bad cfg");
    let cfg_err = Command::new(bin)
        .args([
            "budget",
            "--json",
            "--config",
            &bad_cfg.to_string_lossy(),
            "--home-dir",
            &env.home.to_string_lossy(),
            "--state-dir",
            &env.state.to_string_lossy(),
        ])
        .output()
        .expect("run bin");
    assert_eq!(cfg_err.status.code(), Some(1));
    assert!(!env.state.exists());
}

#[test]
fn late_receipt_cannot_overwrite_newer_breach_or_revive_cleared_breach_under_incomplete() {
    // Part 1: A -> B -> late A must keep delivered_breach_fingerprint == Some(B)
    {
        let env = BudgetEnv::new("late-a-b-a");
        let repo_dir = env.root.join("repos/alpha");
        fs::create_dir_all(&repo_dir).expect("mkdir repo");
        fs::write(repo_dir.join("AGENTS.md"), "base\n").expect("seed");
        env.write_config(&serde_json::json!({
            "global_group": { "enabled": false },
            "repos": [{ "id": "alpha", "repo_path": repo_dir.to_string_lossy(), "enabled": true }]
        }));

        let sender = ScriptedSender::new(vec![]);
        assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

        // Create breach A on bot SOUL.md AND edit repo alpha -> repo-alpha fails with DefiniteFailure carrying A
        env.write_home(".orca/bots/b1/SOUL.md", &"A".repeat(25_000));
        fs::write(repo_dir.join("AGENTS.md"), "edit1\n").expect("edit1");
        let fail_sender = ScriptedSender::new(vec![SendOutcome::DefiniteFailure {
            code: "orca_rejected",
            detail: "temp".into(),
        }]);
        let r1 = execute_request(ProbeCommand::SyncNow, &env.req(1), &fail_sender);
        assert!(!r1.ok);

        // Change bot SOUL.md to breach B -> independent budget-alert delivers B while repo-alpha is backed off
        env.write_home(".orca/bots/b1/SOUL.md", &"B".repeat(26_000));
        let ok_sender = ScriptedSender::new(vec![]);
        let r2 = execute_request(ProbeCommand::SyncNow, &env.req(1), &ok_sender);
        assert_eq!(ok_sender.calls().len(), 1);
        assert!(ok_sender.calls()[0].0.contains("budget-alert"));
        let fp_b = r2
            .delivered_breach_fingerprint
            .clone()
            .expect("B delivered");
        assert_eq!(
            env.read_budget_state().delivered_breach_fingerprint,
            Some(fp_b.clone())
        );

        // Expire repo-alpha backoff and let late repo-alpha (still carrying A) deliver
        env.set_pending_retry_now("repo-alpha");
        let late_sender = ScriptedSender::new(vec![]);
        let r3 = execute_request(ProbeCommand::SyncNow, &env.req(1), &late_sender);
        assert!(r3.ok, "{r3:?}");
        assert_eq!(late_sender.calls().len(), 1);
        assert!(late_sender.calls()[0].0.contains("repo-alpha"));
        assert_eq!(
            env.read_budget_state().delivered_breach_fingerprint,
            Some(fp_b),
            "late receipt carrying A MUST NOT overwrite newer delivered breach B"
        );
    }

    // Part 2: A -> slim & clear -> !complete late A delivery & Phase-0 replay -> restore & re-trigger A
    {
        let env = BudgetEnv::new("late-clear-incomplete");
        let repo_dir = env.root.join("repos/beta");
        fs::create_dir_all(&repo_dir).expect("mkdir repo");
        fs::write(repo_dir.join("AGENTS.md"), "base\n").expect("seed");
        env.write_config(&serde_json::json!({
            "global_group": { "enabled": false },
            "repos": [{ "id": "beta", "repo_path": repo_dir.to_string_lossy(), "enabled": true }]
        }));

        let s_init = ScriptedSender::new(vec![]);
        assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &s_init).ok);

        // Breach A + repo-beta edit -> DefiniteFailure carrying A
        let breach_a_content = "A".repeat(25_000);
        env.write_home(".orca/bots/b1/SOUL.md", &breach_a_content);
        fs::write(repo_dir.join("AGENTS.md"), "edit1\n").expect("edit1");
        let fail_sender = ScriptedSender::new(vec![SendOutcome::DefiniteFailure {
            code: "orca_rejected",
            detail: "temp".into(),
        }]);
        let _ = execute_request(ProbeCommand::SyncNow, &env.req(1), &fail_sender);

        // Slim bot back to OK -> complete round clears delivered_breach_fingerprint (remains None)
        env.write_home(".orca/bots/b1/SOUL.md", "slim\n");
        let _ = execute_request(
            ProbeCommand::SyncNow,
            &env.req(0),
            &ScriptedSender::new(vec![]),
        );
        assert_eq!(env.read_budget_state().delivered_breach_fingerprint, None);

        // Make another rule unreadable -> !report.complete; expire repo-beta backoff and deliver A
        let unreadable = env.write_home(".orca/bots/b2/SOUL.md", "other\n");
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        env.set_pending_retry_now("repo-beta");
        let late_sender = ScriptedSender::new(vec![]);
        let r_inc = execute_request(ProbeCommand::SyncNow, &env.req(1), &late_sender);
        assert_eq!(late_sender.calls().len(), 1);
        assert_eq!(r_inc.delivered_breach_fingerprint, None);
        assert_eq!(
            env.read_budget_state().delivered_breach_fingerprint,
            None,
            "!complete live delivery MUST NOT backfill stale fingerprint into None"
        );

        // Also verify Phase-0 SentReceipt replay under !complete keeps None
        let sr = VerifiedDir::open_existing(&env.state).expect("open state");
        let snap_bytes = b"edit1\n";
        fs::write(env.state.join("snapshots/repo-beta.pending.md"), snap_bytes).expect("snap");
        let fake_receipt = PendingDispatch {
            unit_id: "repo-beta".into(),
            kind: "repo".into(),
            recipient: "bot:curator".into(),
            subject: "s".into(),
            handoff_id: "as-repo-beta-s9-a-b".into(),
            seq: 9,
            base_sha256: sha256_hex(b"base\n"),
            target_sha256: sha256_hex(snap_bytes),
            diff_file: "diff-x.diff".into(),
            handoff_file: "handoff-x.md".into(),
            status: DispatchStatus::SentReceipt {
                message_id: Some("m9".into()),
            },
            attempt_count: 1,
            next_retry_after_ms: 0,
            resolves_unknown_seq: None,
            is_calibration: false,
            covered_breach_fingerprint: Some("aaaa".repeat(16)),
        };
        save_pending(&sr, &fake_receipt).expect("save receipt");
        let _ = execute_request(
            ProbeCommand::SyncNow,
            &env.req(1),
            &ScriptedSender::new(vec![]),
        );
        assert_eq!(
            env.read_budget_state().delivered_breach_fingerprint,
            None,
            "!complete Phase-0 replay MUST NOT backfill stale fingerprint into None"
        );

        // Restore permissions and write breach A back -> MUST trigger budget-alert exactly once!
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600)).expect("chmod 600");
        env.write_home(".orca/bots/b1/SOUL.md", &breach_a_content);
        let alert_sender = ScriptedSender::new(vec![]);
        let r_alert = execute_request(ProbeCommand::SyncNow, &env.req(1), &alert_sender);
        assert!(r_alert.ok, "{r_alert:?}");
        assert_eq!(alert_sender.calls().len(), 1);
        assert!(alert_sender.calls()[0].0.contains("budget-alert"));
        assert!(
            env.read_budget_state()
                .delivered_breach_fingerprint
                .is_some()
        );
    }
}

#[test]
fn receipt_commit_failure_and_corrupt_snapshot_guards() {
    let env = BudgetEnv::new("commit-guards");
    let repo_dir = env.root.join("repos/g1");
    fs::create_dir_all(&repo_dir).expect("mkdir");
    fs::write(repo_dir.join("AGENTS.md"), "base\n").expect("seed");
    env.write_config(&serde_json::json!({
        "global_group": { "enabled": false },
        "repos": [{ "id": "g1", "repo_path": repo_dir.to_string_lossy(), "enabled": true }]
    }));
    assert!(
        execute_request(
            ProbeCommand::StartupSync,
            &env.req(1),
            &ScriptedSender::new(vec![])
        )
        .ok
    );

    // 1. budget_state.json write failure keeps SentReceipt pending & pauses independent budget-alert
    env.write_home(".orca/bots/b1/SOUL.md", &"Z".repeat(25_000));
    fs::write(repo_dir.join("AGENTS.md"), "v2\n").expect("v2");
    let state_clone = env.state.clone();
    let lock_state_dir = ScriptedSender::with_hook(vec![], move |_req, _idx| {
        // Freeze state_dir root so budget_state.json atomic tmp cannot be created while pending/ & repos/ remain writable
        fs::set_permissions(&state_clone, fs::Permissions::from_mode(0o500)).expect("chmod 500");
    });
    let r1 = execute_request(ProbeCommand::SyncNow, &env.req(1), &lock_state_dir);
    assert!(!r1.ok);
    assert_eq!(r1.error_code.as_deref(), Some("state_commit_failed"));
    let sr = VerifiedDir::open_existing(&env.state).expect("open");
    let pd = load_pending(&sr, "repo-g1")
        .expect("lp")
        .expect("pending kept");
    assert!(matches!(pd.status, DispatchStatus::SentReceipt { .. }));

    // Next run while state_dir is still 0500 gets state_recovery_failed and MUST NOT send independent budget-alert
    let s_blocked = ScriptedSender::new(vec![]);
    let r_still = execute_request(ProbeCommand::SyncNow, &env.req(1), &s_blocked);
    assert!(!r_still.ok);
    assert_eq!(s_blocked.calls().len(), 0);

    // Restore 0700 -> Phase 0 replays cleanly, commits fingerprint, zero extra budget-alert
    fs::set_permissions(&env.state, fs::Permissions::from_mode(0o700)).expect("chmod 700");
    let s_rec = ScriptedSender::new(vec![]);
    let r_rec = execute_request(ProbeCommand::SyncNow, &env.req(1), &s_rec);
    assert!(r_rec.ok, "{r_rec:?}");
    assert_eq!(s_rec.calls().len(), 0);
    assert!(
        env.read_budget_state()
            .delivered_breach_fingerprint
            .is_some()
    );

    // 2. save_pending(SentReceipt) failure leaves InFlight -> next restart freezes as frozen_unknown
    fs::write(repo_dir.join("AGENTS.md"), "v3\n").expect("v3");
    let pending_dir = env.state.join("pending");
    let p_clone = pending_dir.clone();
    let lock_pending = ScriptedSender::with_hook(vec![], move |_req, _idx| {
        fs::set_permissions(&p_clone, fs::Permissions::from_mode(0o500))
            .expect("chmod pending 500");
    });
    let r_inf = execute_request(ProbeCommand::SyncNow, &env.req(1), &lock_pending);
    assert!(!r_inf.ok);
    assert_eq!(r_inf.error_code.as_deref(), Some("state_commit_failed"));
    fs::set_permissions(&pending_dir, fs::Permissions::from_mode(0o700)).expect("restore pending");
    let pd_inf = load_pending(&sr, "repo-g1")
        .expect("lp")
        .expect("still pending");
    assert_eq!(pd_inf.status, DispatchStatus::InFlight);

    let r_frz = execute_request(
        ProbeCommand::SyncNow,
        &env.req(1),
        &ScriptedSender::new(vec![]),
    );
    assert!(!r_frz.ok);
    assert_eq!(
        r_frz.error_code.as_deref(),
        Some("orca_send_outcome_unknown")
    );

    // 3. Corrupt budget-alert.pending.md rejected by commit_budget_alert_sent_receipt
    fs::write(
        env.state.join("snapshots/budget-alert.pending.md"),
        "TAMPERED",
    )
    .expect("tamper");
    let bad_pd = PendingDispatch {
        unit_id: BUDGET_ALERT_UNIT_ID.into(),
        kind: "budget_alert".into(),
        recipient: "bot:curator".into(),
        subject: "s".into(),
        handoff_id: "as-budget-alert-s1-a-b".into(),
        seq: 1,
        base_sha256: "a".into(),
        target_sha256: sha256_hex(b"ORIGINAL"),
        diff_file: String::new(),
        handoff_file: "handoff-as-budget-alert-s1-a-b.md".into(),
        status: DispatchStatus::SentReceipt { message_id: None },
        attempt_count: 1,
        next_retry_after_ms: 0,
        resolves_unknown_seq: None,
        is_calibration: false,
        covered_breach_fingerprint: Some("fp".into()),
    };
    let (eff, _, _) =
        load_effective_config_readonly(&env.req(1), None, &env.home, &env.state).unwrap();
    let rep = collect_budget_report(&env.home, &eff);
    let mut just = BTreeSet::new();
    let err = commit_budget_alert_sent_receipt(&sr, &bad_pd, &rep, &mut just)
        .expect_err("corrupt snapshot must fail");
    assert_eq!(err, "pending_snapshot_hash_mismatch");
}

#[test]
fn manual_multistep_batch_fallback_phase0_recovery_and_backoff_coverage() {
    // Subtest 1 & 2: repo-a covers X, repo-b does not cover X
    {
        let env = BudgetEnv::new("manual-batch");
        let r_a = env.root.join("repos/a");
        let r_b = env.root.join("repos/b");
        fs::create_dir_all(&r_a).unwrap();
        fs::create_dir_all(&r_b).unwrap();
        fs::write(r_a.join("AGENTS.md"), "a0\n").unwrap();
        fs::write(r_b.join("AGENTS.md"), "b0\n").unwrap();
        env.write_config(&serde_json::json!({
            "global_group": { "enabled": false },
            "repos": [
                { "id": "a", "repo_path": r_a.to_string_lossy(), "enabled": true },
                { "id": "b", "repo_path": r_b.to_string_lossy(), "enabled": true }
            ]
        }));
        assert!(
            execute_request(
                ProbeCommand::StartupSync,
                &env.req(1),
                &ScriptedSender::new(vec![])
            )
            .ok
        );

        // Queue repo-b FIRST while there is NO breach (so repo-b has covered_breach_fingerprint = None)
        fs::write(r_b.join("AGENTS.md"), "b1\n").unwrap();
        assert!(
            execute_request(
                ProbeCommand::SyncNow,
                &env.req(0),
                &ScriptedSender::new(vec![])
            )
            .ok
        );

        // Now create breach X and edit repo-a (so repo-a has covered_breach_fingerprint = Some(X))
        env.write_home(".orca/bots/b1/SOUL.md", &"X".repeat(25_000));
        fs::write(r_a.join("AGENTS.md"), "a1\n").unwrap();

        let s_ok = ScriptedSender::new(vec![]);
        let summary = execute_run_loop(
            &env.req(1),
            &RunOptions {
                manual: true,
                ..Default::default()
            },
            &fast_policy(),
            &s_ok,
        );
        assert!(summary.ok, "{summary:?}");
        let calls = s_ok.calls();
        assert_eq!(
            calls.len(),
            2,
            "must dispatch repo-a and repo-b only, zero extra budget-alert: {calls:?}"
        );
        assert!(calls.iter().all(|(id, _, _)| !id.contains("budget-alert")));

        // Brand-new manual run when historical delivered_breach_fingerprint == Some(X) STILL force-alerts once!
        let s_force = ScriptedSender::new(vec![]);
        let sum_force = execute_run_loop(
            &env.req(1),
            &RunOptions {
                manual: true,
                ..Default::default()
            },
            &fast_policy(),
            &s_force,
        );
        assert!(sum_force.ok, "{sum_force:?}");
        assert_eq!(s_force.calls().len(), 1);
        assert!(s_force.calls()[0].0.contains("budget-alert"));

        // Subtest 2: repo-a fails DefiniteFailure in manual batch -> fallback dispatches budget-alert in same batch!
        env.write_home(".orca/bots/b1/SOUL.md", &"Y".repeat(25_500));
        fs::write(r_a.join("AGENTS.md"), "a2\n").unwrap();
        let s_fb = ScriptedSender::new(vec![
            SendOutcome::DefiniteFailure {
                code: "orca_rejected",
                detail: "repo-a fail".into(),
            },
            SendOutcome::Delivered {
                message_id: Some("ba-ok".into()),
            },
        ]);
        let sum_fb = execute_run_loop(
            &env.req(1),
            &RunOptions {
                manual: true,
                ..Default::default()
            },
            &fast_policy(),
            &s_fb,
        );
        let fb_calls = s_fb.calls();
        assert_eq!(
            fb_calls.len(),
            2,
            "must fallback to budget-alert in same manual batch: {fb_calls:?}"
        );
        assert!(fb_calls[0].0.contains("repo-a"));
        assert!(fb_calls[1].0.contains("budget-alert"));
        assert_eq!(sum_fb.dispatched_count, 1);
    }

    // Subtest 3 & 4: Manual batch Step 1 SentReceipt OK + budget_state write fails -> Step 2 Phase-0 recovery
    // prevents duplicate budget-alert, while own frozen_unknown budget-alert still calibrates!
    for with_frozen_budget_alert in [false, true] {
        let env = BudgetEnv::new(if with_frozen_budget_alert {
            "manual-p0-frozen"
        } else {
            "manual-p0-clean"
        });
        let r_a = env.root.join("repos/a");
        let r_b = env.root.join("repos/b");
        fs::create_dir_all(&r_a).unwrap();
        fs::create_dir_all(&r_b).unwrap();
        fs::write(r_a.join("AGENTS.md"), "a0\n").unwrap();
        fs::write(r_b.join("AGENTS.md"), "b0\n").unwrap();
        env.write_config(&serde_json::json!({
            "global_group": { "enabled": false },
            "repos": [
                { "id": "a", "repo_path": r_a.to_string_lossy(), "enabled": true },
                { "id": "b", "repo_path": r_b.to_string_lossy(), "enabled": true }
            ]
        }));
        assert!(
            execute_request(
                ProbeCommand::StartupSync,
                &env.req(1),
                &ScriptedSender::new(vec![])
            )
            .ok
        );

        if with_frozen_budget_alert {
            env.write_home(".orca/bots/b1/SOUL.md", &"F".repeat(25_000));
            let s_unk = ScriptedSender::new(vec![SendOutcome::UnknownOutcome {
                code: "orca_ambiguous_or_timeout",
                detail: "timeout".into(),
            }]);
            let _ = execute_request(ProbeCommand::SyncNow, &env.req(1), &s_unk);
            assert!(env.read_budget_state().frozen_unknown.is_some());
        }

        // Queue repo-b without breach coverage first
        env.write_home(".orca/bots/b1/SOUL.md", "slim\n");
        fs::write(r_b.join("AGENTS.md"), "b1\n").unwrap();
        let _ = execute_request(
            ProbeCommand::SyncNow,
            &env.req(0),
            &ScriptedSender::new(vec![]),
        );

        // Now create breach X and edit repo-a so repo-a covers X
        env.write_home(".orca/bots/b1/SOUL.md", &"X".repeat(25_200));
        fs::write(r_a.join("AGENTS.md"), "a1\n").unwrap();

        // Step 1: repo-a delivers, save_pending(SentReceipt) succeeds, budget_state write fails (0500 on state_dir)
        let state_clone = env.state.clone();
        let s_step1 = ScriptedSender::with_hook(vec![], move |req, idx| {
            if idx == 0 && req.handoff_id.contains("repo-a") {
                fs::set_permissions(&state_clone, fs::Permissions::from_mode(0o500)).unwrap();
            }
        });
        let step1 = execute_request(ProbeCommand::ManualSync, &env.req(1), &s_step1);
        assert!(!step1.ok);
        assert_eq!(step1.error_code.as_deref(), Some("state_commit_failed"));
        assert!(step1.has_more_pending);

        // Clear transient permission error before Step 2 of the same manual batch!
        fs::set_permissions(&env.state, fs::Permissions::from_mode(0o700)).unwrap();
        let mut req2 = env.req(1);
        req2.exclude_unit_ids = step1.attempted_unit_ids.clone();
        let s_step2 = ScriptedSender::new(vec![]);
        let step2 = execute_request(ProbeCommand::ManualSync, &req2, &s_step2);
        assert!(step2.ok, "{step2:?}");
        // Step 2 recovered repo-a via Phase 0 -> delivered_breach_fingerprint returned & repo-b dispatched!
        assert!(step2.delivered_breach_fingerprint.is_some());

        if !with_frozen_budget_alert {
            assert_eq!(s_step2.calls().len(), 1);
            assert!(s_step2.calls()[0].0.contains("repo-b"));
            assert!(
                !step2.has_more_pending,
                "must NOT enqueue extra budget-alert after Phase-0 recovery"
            );
        } else {
            // Frozen budget-alert STILL queued and gets dispatched on Step 3!
            let mut req3 = req2.clone();
            req3.exclude_unit_ids
                .extend(step2.attempted_unit_ids.clone());
            if let Some(fp) = step2.delivered_breach_fingerprint.clone() {
                req3.manual_covered_fingerprints.push(fp);
            }
            let s_step3 = ScriptedSender::new(vec![]);
            let step3 = execute_request(ProbeCommand::ManualSync, &req3, &s_step3);
            assert!(step3.ok, "{step3:?}");
            let all_ids: Vec<String> = s_step2
                .calls()
                .into_iter()
                .chain(s_step3.calls())
                .map(|(id, _, _)| id)
                .collect();
            assert!(
                all_ids.iter().any(|id| id.contains("budget-alert")),
                "frozen_unknown budget-alert must still resolve in same batch: {all_ids:?}"
            );
            assert!(env.read_budget_state().frozen_unknown.is_none());
        }
    }

    // Subtest 6: Auto backoff not exhausted covers vs exhausted releases; sync frozen_unknown covers in auto mode
    {
        let env = BudgetEnv::new("auto-backoff-cov");
        let r_a = env.root.join("repos/a");
        fs::create_dir_all(&r_a).unwrap();
        fs::write(r_a.join("AGENTS.md"), "a0\n").unwrap();
        env.write_config(&serde_json::json!({
            "global_group": { "enabled": false },
            "repos": [{ "id": "a", "repo_path": r_a.to_string_lossy(), "enabled": true }]
        }));
        assert!(
            execute_request(
                ProbeCommand::StartupSync,
                &env.req(1),
                &ScriptedSender::new(vec![])
            )
            .ok
        );

        env.write_home(".orca/bots/b1/SOUL.md", &"K".repeat(25_000));
        fs::write(r_a.join("AGENTS.md"), "a1\n").unwrap();

        // Fail 3 times (attempt_count = 1, 2, 3 <= 3) -> never spawns independent budget-alert!
        for attempt in 1..=3 {
            if attempt > 1 {
                env.set_pending_retry_now("repo-a");
            }
            let s = ScriptedSender::new(vec![SendOutcome::DefiniteFailure {
                code: "orca_rejected",
                detail: "tmp".into(),
            }]);
            let r = execute_request(ProbeCommand::SyncNow, &env.req(1), &s);
            assert!(!r.ok);
            assert_eq!(s.calls().len(), 1);
            assert!(s.calls()[0].0.contains("repo-a"));
            assert!(!r.has_more_pending);
        }
        // 4th failure pushes attempt_count = 4 (> 3, exhausted) -> sets has_more_pending & next auto step dispatches budget-alert!
        env.set_pending_retry_now("repo-a");
        let s4 = ScriptedSender::new(vec![SendOutcome::DefiniteFailure {
            code: "orca_rejected",
            detail: "exhaust".into(),
        }]);
        let r4 = execute_request(ProbeCommand::SyncNow, &env.req(1), &s4);
        assert!(
            r4.has_more_pending,
            "exhausted repo-a must release budget-alert fallback"
        );

        let s5 = ScriptedSender::new(vec![]);
        let r5 = execute_request(ProbeCommand::SyncNow, &env.req(1), &s5);
        assert_eq!(s5.calls().len(), 1);
        assert!(
            s5.calls()[0].0.contains("budget-alert"),
            "got {:?}",
            s5.calls()
        );
        assert!(r5.delivered_breach_fingerprint.is_some());

        // Sync frozen_unknown covering a new breach suppresses auto independent budget-alert
        env.write_home(".orca/bots/b1/SOUL.md", &"Q".repeat(26_000));
        fs::write(r_a.join("AGENTS.md"), "a2\n").unwrap();
        let s_unk = ScriptedSender::new(vec![SendOutcome::UnknownOutcome {
            code: "orca_ambiguous_or_timeout",
            detail: "unk".into(),
        }]);
        let _ = execute_request(ProbeCommand::SyncNow, &env.req(1), &s_unk);
        let s_auto = ScriptedSender::new(vec![]);
        let _ = execute_request(ProbeCommand::SyncNow, &env.req(1), &s_auto);
        assert_eq!(
            s_auto.calls().len(),
            0,
            "auto round must not duplicate budget-alert already covered by sync frozen_unknown"
        );
    }
}

#[test]
fn just_committed_budget_survives_mtime_prune_and_frozen_budget_lifecycle_protected() {
    let env = BudgetEnv::new("mtime-and-frozen");
    let repo_dir = env.root.join("repos/alpha");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::write(repo_dir.join("AGENTS.md"), "a0\n").unwrap();
    env.write_config(&serde_json::json!({
        "global_group": { "enabled": false },
        "repos": [{ "id": "alpha", "repo_path": repo_dir.to_string_lossy(), "enabled": true }]
    }));
    assert!(
        execute_request(
            ProbeCommand::StartupSync,
            &env.req(1),
            &ScriptedSender::new(vec![])
        )
        .ok
    );

    // 1. Pre-create 20 older budget-as-repo-alpha-s01..s20.json (lexicographically AFTER budget-as-budget-alert-*!)
    let budgets_dir = env.state.join("budgets");
    fs::create_dir_all(&budgets_dir).unwrap();
    for i in 1..=20u64 {
        let p = budgets_dir.join(format!("budget-as-repo-alpha-s{i:02}.json"));
        let f = fs::File::create(&p).unwrap();
        f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + i))
            .unwrap();
    }

    // Trigger independent budget-alert and deliver it cleanly (pending/budget-alert.json deleted same run!)
    env.write_home(".orca/bots/b1/SOUL.md", &"M".repeat(25_000));
    let s1 = ScriptedSender::new(vec![]);
    let r1 = execute_request(ProbeCommand::SyncNow, &env.req(1), &s1);
    assert!(r1.ok, "{r1:?}");
    let alert_hid = s1.calls()[0].0.clone();
    let alert_budget_file = budgets_dir.join(format!("budget-{alert_hid}.json"));
    assert!(
        alert_budget_file.exists(),
        "just-committed budget-alert artifact must survive same-run prune"
    );
    let parsed_r1: BudgetReport =
        serde_json::from_str(&fs::read_to_string(&alert_budget_file).unwrap()).unwrap();
    assert_eq!(parsed_r1.over_limit_count, 1);

    // Subsequent clean run has 21 unprotected budget files -> mtime prune evicts oldest s01, keeps newer budget-alert!
    assert!(
        execute_request(
            ProbeCommand::SyncNow,
            &env.req(1),
            &ScriptedSender::new(vec![])
        )
        .ok
    );
    assert!(
        alert_budget_file.exists(),
        "newer budget-alert artifact must survive subsequent mtime prune despite lexicographically earlier name"
    );
    let parsed_r2: BudgetReport =
        serde_json::from_str(&fs::read_to_string(&alert_budget_file).unwrap()).unwrap();
    assert_eq!(parsed_r2.over_limit_count, 1);
    assert!(
        !budgets_dir.join("budget-as-repo-alpha-s01.json").exists(),
        "oldest mtime artifact s01 must be evicted instead of newer budget-alert"
    );

    // 2. Full budget-alert frozen_unknown lifecycle + dual protection (prune + orca_automation Step 0)
    env.write_home(".orca/bots/b1/SOUL.md", &"N".repeat(26_000));
    let s_unk = ScriptedSender::new(vec![SendOutcome::UnknownOutcome {
        code: "orca_ambiguous_or_timeout",
        detail: "timeout".into(),
    }]);
    let r_unk = execute_request(ProbeCommand::SyncNow, &env.req(1), &s_unk);
    assert!(!r_unk.ok);
    assert_eq!(
        r_unk.error_code.as_deref(),
        Some("orca_send_outcome_unknown")
    );
    let frozen = env
        .read_budget_state()
        .frozen_unknown
        .expect("budget_state frozen_unknown");
    let frozen_budget_path = budgets_dir.join(format!("budget-{}.json", frozen.handoff_id));
    let frozen_handoff_path = env.state.join("handoffs").join(&frozen.handoff_file);
    assert!(frozen_budget_path.exists() && frozen_handoff_path.exists());

    // Unrelated repo sync piggybacking same breach MUST NOT clear budget-alert frozen_unknown
    fs::write(repo_dir.join("AGENTS.md"), "a1\n").unwrap();
    let _ = execute_request(
        ProbeCommand::SyncNow,
        &env.req(1),
        &ScriptedSender::new(vec![]),
    );
    assert!(env.read_budget_state().frozen_unknown.is_some());

    // Add 25 newer dummy archive files -> frozen_unknown budget & handoff MUST still survive prune!
    for i in 1..=25u64 {
        let bp = budgets_dir.join(format!("budget-zz-newer-{i:02}.json"));
        let hp = env
            .state
            .join(format!("handoffs/handoff-zz-newer-{i:02}.md"));
        fs::write(&bp, "{}").unwrap();
        fs::write(&hp, "x").unwrap();
    }
    let _ = execute_request(
        ProbeCommand::SyncNow,
        &env.req(0),
        &ScriptedSender::new(vec![]),
    );
    assert!(
        frozen_budget_path.exists(),
        "frozen budget artifact must be protected"
    );
    assert!(
        frozen_handoff_path.exists(),
        "frozen handoff artifact must be protected"
    );

    // Add automation_cleanup marker referencing frozen budget-alert handoff_id
    let cleanup_dir = env.state.join("automation_cleanup");
    fs::create_dir_all(&cleanup_dir).unwrap();
    let marker_path = cleanup_dir.join("auto_budget_frozen.json");
    fs::write(
        &marker_path,
        serde_json::json!({
            "automationId": "auto_budget_frozen",
            "handoffId": frozen.handoff_id,
            "stage": "run_outcome_unknown",
            "runId": "run_1",
            "createdAtMs": 1
        })
        .to_string(),
    )
    .unwrap();

    let call_log = env.root.join("orca_calls.log");
    let fake_orca = env.write_script(
        "fake_orca.sh",
        &format!(
            r#"#!/bin/sh
set -eu
printf '%s:%s:%s\n' "$1" "$2" "${{3:-}}" >> '{}'
case "$1:$2" in
  automations:runs)
    printf '{{"id":"r","ok":true,"result":{{"runs":[{{"id":"run_ok","status":"dispatched","chatSessionId":"sess_ok"}}],"total":1}}}}'
    ;;
  automations:create)
    printf '{{"id":"c","ok":true,"result":{{"automation":{{"id":"auto_new_1"}}}}}}'
    ;;
  automations:run)
    printf '{{"id":"n","ok":true,"result":{{"runId":"run_ok"}}}}'
    ;;
  automations:remove)
    printf '{{"id":"d","ok":true,"result":{{"removed":true}}}}'
    ;;
esac
"#,
            call_log.display()
        ),
    );
    // Run a dispatch via OrcaCliSender -> Step 0 sweep MUST keep auto_budget_frozen marker!
    let probe_body = env.state.join("handoffs/handoff-step0-probe.md");
    fs::write(&probe_body, "probe\n").unwrap();
    let cli_sender = OrcaCliSender { timeout_ms: 5_000 };
    let out = cli_sender.send(&SendRequest {
        orca_bin: &fake_orca.to_string_lossy(),
        recipient: "bot:curator",
        subject: "probe",
        body_file: &probe_body,
        handoff_id: "h-probe",
    });
    assert!(matches!(out, SendOutcome::Delivered { .. }));
    assert!(
        marker_path.exists(),
        "Step 0 sweep MUST protect automation marker referenced by budget_state.frozen_unknown"
    );

    // Corrupt budget_state.json -> BOTH collect_all_protected_artifacts and Step 0 fail-closed!
    let bs_path = env.state.join("budget_state.json");
    let bs_backup = fs::read_to_string(&bs_path).unwrap();
    fs::write(&bs_path, "{corrupt_json").unwrap();
    let sr = VerifiedDir::open_existing(&env.state).unwrap();
    assert!(collect_all_protected_artifacts(&sr).is_err());
    let _ = cli_sender.send(&SendRequest {
        orca_bin: &fake_orca.to_string_lossy(),
        recipient: "bot:curator",
        subject: "probe2",
        body_file: &probe_body,
        handoff_id: "h-probe2",
    });
    assert!(
        marker_path.exists(),
        "corrupt budget_state must block Step 0 cleanup"
    );
    fs::write(&bs_path, &bs_backup).unwrap();

    // Slim bot back to 0 breaches -> ManualSync calibration reuses exact same seq/handoff_id across retries!
    env.write_home(".orca/bots/b1/SOUL.md", "slim\n");
    let fail_cal = ScriptedSender::new(vec![SendOutcome::DefiniteFailure {
        code: "orca_rejected",
        detail: "cal retry 1".into(),
    }]);
    let c1 = execute_request(ProbeCommand::ManualSync, &env.req(1), &fail_cal);
    assert!(!c1.ok);
    let hid1 = fail_cal.calls()[0].0.clone();

    let fail_cal2 = ScriptedSender::new(vec![SendOutcome::DefiniteFailure {
        code: "orca_rejected",
        detail: "cal retry 2".into(),
    }]);
    let _ = execute_request(ProbeCommand::ManualSync, &env.req(1), &fail_cal2);
    let hid2 = fail_cal2.calls()[0].0.clone();
    assert_eq!(
        hid1, hid2,
        "manual calibration retry MUST reuse same seq and handoff_id"
    );

    // Succeed calibration -> clears frozen_unknown & delivered_breach_fingerprint -> Step 0 cleans marker!
    let ok_cal = ScriptedSender::new(vec![]);
    let c3 = execute_request(ProbeCommand::ManualSync, &env.req(1), &ok_cal);
    assert!(c3.ok, "{c3:?}");
    assert_eq!(ok_cal.calls()[0].0, hid1);
    assert!(ok_cal.calls()[0].2.contains("Calibration handoff"));
    assert!(env.read_budget_state().frozen_unknown.is_none());
    assert_eq!(env.read_budget_state().delivered_breach_fingerprint, None);

    let _ = cli_sender.send(&SendRequest {
        orca_bin: &fake_orca.to_string_lossy(),
        recipient: "bot:curator",
        subject: "probe3",
        body_file: &probe_body,
        handoff_id: "h-probe3",
    });
    assert!(
        !marker_path.exists(),
        "resolved frozen_unknown must release automation cleanup marker"
    );
}

#[test]
fn incomplete_sampling_never_clears_delivered_breach_fingerprint() {
    let env = BudgetEnv::new("incomplete-preserve");
    env.write_config(&serde_json::json!({
        "global_group": { "enabled": false },
        "repos": []
    }));
    env.write_home(".orca/bots/b1/SOUL.md", &"P".repeat(25_000));
    let other_rule = env.write_home(".orca/bots/b2/SOUL.md", "ok\n");

    let s1 = ScriptedSender::new(vec![]);
    let r1 = execute_request(ProbeCommand::SyncNow, &env.req(1), &s1);
    assert!(r1.ok, "{r1:?}");
    let fp1 = env
        .read_budget_state()
        .delivered_breach_fingerprint
        .expect("FP_1 delivered");

    // Replace b2/SOUL.md with symlink -> complete == false
    fs::remove_file(&other_rule).unwrap();
    let target = env.root.join("outside.md");
    fs::write(&target, "outside\n").unwrap();
    symlink(&target, &other_rule).unwrap();

    let s2 = ScriptedSender::new(vec![]);
    let r2 = execute_request(ProbeCommand::SyncNow, &env.req(1), &s2);
    assert!(!r2.ok);
    assert_eq!(r2.error_code.as_deref(), Some("budget_sample_incomplete"));
    assert_eq!(s2.calls().len(), 0);
    assert_eq!(
        env.read_budget_state().delivered_breach_fingerprint,
        Some(fp1.clone()),
        "incomplete sampling MUST preserve delivered_breach_fingerprint"
    );

    // Restore regular file -> next round is ok and silent (zero duplicate alert)
    fs::remove_file(&other_rule).unwrap();
    fs::write(&other_rule, "ok\n").unwrap();
    let s3 = ScriptedSender::new(vec![]);
    let r3 = execute_request(ProbeCommand::SyncNow, &env.req(1), &s3);
    assert!(r3.ok, "{r3:?}");
    assert_eq!(s3.calls().len(), 0);
    assert_eq!(
        env.read_budget_state().delivered_breach_fingerprint,
        Some(fp1)
    );
}

#[test]
fn top_level_regular_files_in_plugins_and_bots_are_skipped_and_alert_and_cli_work() {
    let bin = env!("CARGO_BIN_EXE_agents-sync-probe");
    let env = BudgetEnv::new("top-regular-skip");
    env.write_config(&serde_json::json!({
        "global_group": { "enabled": false },
        "repos": []
    }));

    // Top-level regular files in plugins/ and bots/ (e.g., installed_plugins.json, bots.json, README.md)
    env.write_home(
        ".gemini/config/plugins/installed_plugins.json",
        r#"{"v":1}"#,
    );
    env.write_home(".gemini/config/plugins/README.md", "# plugins\n");
    env.write_home(".orca/bots/bots.json", r#"{"bots":[]}"#);
    env.write_home(".orca/bots/README.md", "# bots\n");

    // 1 healthy enabled plugin rule + 1 healthy bot SOUL.md
    env.write_home(
        ".gemini/config/plugins/goodp/plugin.json",
        r#"{"name":"goodp"}"#,
    );
    env.write_home(
        ".gemini/config/plugins/goodp/rules/r1.md",
        "ok plugin rule\n",
    );
    env.write_home(".orca/bots/goodbot/SOUL.md", "ok soul\n");

    let eff = empty_eff(&env.home);
    let r1 = collect_budget_report(&env.home, &eff);
    assert!(
        r1.complete && r1.ok && r1.diagnostics.is_empty(),
        "top-level regular files must be skipped silently: {r1:?}"
    );
    assert!(
        r1.single_files
            .iter()
            .any(|f| f.label == "plugin:goodp/r1.md")
    );
    assert!(
        r1.single_files
            .iter()
            .any(|f| f.label == "bot:goodbot/SOUL.md")
    );

    // VerifiedDir::open_child_dir_skip_regular returns Ok(None) on missing child (ENOENT)
    let plugins_vd = VerifiedDir::open_existing(&env.home.join(".gemini/config/plugins")).unwrap();
    assert!(
        plugins_vd
            .open_child_dir_skip_regular("does_not_exist")
            .unwrap()
            .is_none()
    );

    // Grow bot SOUL.md to 24,500 B -> complete == true && !ok, CLI --check exits 1, execute_request dispatches 1 budget-alert
    env.write_home(".orca/bots/goodbot/SOUL.md", &"B".repeat(24_500));
    let r2 = collect_budget_report(&env.home, &eff);
    assert!(r2.complete && !r2.ok && r2.diagnostics.is_empty(), "{r2:?}");

    let cli_out = Command::new(bin)
        .args([
            "budget",
            "--json",
            "--check",
            "--home-dir",
            &env.home.to_string_lossy(),
            "--state-dir",
            &env.state.to_string_lossy(),
        ])
        .output()
        .expect("run budget --check");
    assert_eq!(cli_out.status.code(), Some(1));
    let cli_rep: BudgetReport = serde_json::from_slice(&cli_out.stdout).expect("parse cli json");
    assert!(cli_rep.complete && !cli_rep.ok);

    let sender = ScriptedSender::new(vec![]);
    let resp = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(resp.ok, "must dispatch budget-alert cleanly, got {resp:?}");
    assert_eq!(sender.calls().len(), 1);
    assert!(sender.calls()[0].0.contains("budget-alert"));
}

#[test]
fn top_level_symlinks_fifo_expected_subdirs_and_invalid_dir_names_are_rejected() {
    let eff_fn = |home: &Path| empty_eff(home);

    // 1. Symlink to real dir in plugins/
    {
        let env = BudgetEnv::new("top-sym-dir");
        let outside = env.root.join("outside_plugin");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(env.home.join(".gemini/config/plugins")).unwrap();
        symlink(&outside, env.home.join(".gemini/config/plugins/link_dir")).unwrap();
        let rep = collect_budget_report(&env.home, &eff_fn(&env.home));
        assert!(!rep.complete && !rep.ok);
        assert!(
            rep.diagnostics
                .iter()
                .any(|d| d.path.ends_with("link_dir") && d.code == "symlink_or_not_dir"),
            "{:?}",
            rep.diagnostics
        );
    }

    // 2. Dangling symlink in bots/
    {
        let env = BudgetEnv::new("top-dangling-sym");
        fs::create_dir_all(env.home.join(".orca/bots")).unwrap();
        symlink(
            "/nonexistent/target",
            env.home.join(".orca/bots/dangling_link"),
        )
        .unwrap();
        let rep = collect_budget_report(&env.home, &eff_fn(&env.home));
        assert!(!rep.complete && !rep.ok);
        assert!(
            rep.diagnostics
                .iter()
                .any(|d| d.path.ends_with("dangling_link") && d.code == "symlink_or_not_dir"),
            "{:?}",
            rep.diagnostics
        );
    }

    // 3. FIFO special node in plugins/
    {
        let env = BudgetEnv::new("top-fifo");
        let plugins = env.home.join(".gemini/config/plugins");
        fs::create_dir_all(&plugins).unwrap();
        let fifo_path = plugins.join("bad_fifo");
        let cfifo = std::ffi::CString::new(fifo_path.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: `cfifo` is a valid NUL-terminated path for creating a test FIFO.
        let rc = unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed");
        let rep = collect_budget_report(&env.home, &eff_fn(&env.home));
        assert!(!rep.complete && !rep.ok);
        assert!(
            rep.diagnostics
                .iter()
                .any(|d| d.path.ends_with("bad_fifo") && d.code == "symlink_or_not_dir"),
            "{:?}",
            rep.diagnostics
        );
    }

    // 4. Expected subdirs (<bot>/.agents and <plugin>/rules) created as regular files -> still symlink_or_not_dir
    {
        let env = BudgetEnv::new("expected-subdir-reg");
        env.write_home(".orca/bots/b1/SOUL.md", "ok\n");
        env.write_home(".orca/bots/b1/.agents", "not a dir\n");
        env.write_home(".gemini/config/plugins/p1/plugin.json", r#"{"name":"p1"}"#);
        env.write_home(".gemini/config/plugins/p1/rules", "not a dir\n");
        let rep = collect_budget_report(&env.home, &eff_fn(&env.home));
        assert!(!rep.complete && !rep.ok);
        assert!(
            rep.diagnostics
                .iter()
                .any(|d| d.path.ends_with("b1/.agents") && d.code == "symlink_or_not_dir"),
            "{:?}",
            rep.diagnostics
        );
        assert!(
            rep.diagnostics
                .iter()
                .any(|d| d.path.ends_with("p1/rules") && d.code == "symlink_or_not_dir"),
            "{:?}",
            rep.diagnostics
        );
    }

    // 5. Lexically invalid directory names (backslash & control char) under bots/ -> config_invalid & SOUL.md NOT read!
    for (tag, dir_name) in [("backslash", "bad\\bot"), ("ctrl", "bad\nbot")] {
        let env = BudgetEnv::new(&format!("invalid-dir-{tag}"));
        let bad_dir = env.home.join(".orca/bots").join(dir_name);
        fs::create_dir_all(&bad_dir).unwrap();
        fs::write(bad_dir.join("SOUL.md"), "X".repeat(25_000)).unwrap();
        let rep = collect_budget_report(&env.home, &eff_fn(&env.home));
        assert!(!rep.complete && !rep.ok, "{tag}: {rep:?}");
        assert!(
            rep.diagnostics.iter().any(|d| d.code == "config_invalid"),
            "{tag}: expected config_invalid diagnostic, got {:?}",
            rep.diagnostics
        );
        assert!(
            !rep.single_files.iter().any(|f| f.label.contains("SOUL.md")),
            "{tag}: must NOT read or include SOUL.md inside lexically invalid dir: {:?}",
            rep.single_files
        );
    }
}
