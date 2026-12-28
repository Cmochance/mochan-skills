#![cfg(unix)]

use agents_sync_probe::config::ProbeRequest;
use agents_sync_probe::diff::{apply_unified_diff, unified_diff_bounded};
use agents_sync_probe::lock::StateLock;
use agents_sync_probe::orca_send::{CuratorSender, OrcaCliSender, SendOutcome, SendRequest};
use agents_sync_probe::path_guard::VerifiedDir;
use agents_sync_probe::state_store::{DispatchStatus, PendingDispatch};
use agents_sync_probe::{ProbeCommand, execute_request};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);
// Serializes in-process `OrcaCliSender` tests so `kill(0, SIGTERM)` on timeout
// cannot signal another parallel test thread's fake `orca` child in the same pgrp.
static ORCA_CLI_TEST_LOCK: Mutex<()> = Mutex::new(());

struct DispatchEnv {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    config_path: PathBuf,
}

impl DispatchEnv {
    fn new(tag: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonicalize tmp");
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("as-disp-{tag}-{}-{n}", std::process::id()));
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

    fn write_script(&self, name: &str, body: &str) -> PathBuf {
        let p = self.root.join(name);
        fs::write(&p, body).expect("write script");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).expect("chmod");
        p
    }
}

impl Drop for DispatchEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct MockSender {
    calls: Mutex<Vec<(String, String)>>,
    outcomes: Mutex<Vec<SendOutcome>>,
}

impl MockSender {
    fn new(outcomes: Vec<SendOutcome>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            outcomes: Mutex::new(outcomes),
        }
    }

    fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().expect("lock").clone()
    }
}

impl CuratorSender for MockSender {
    fn send(&self, req: &SendRequest<'_>) -> SendOutcome {
        let body = fs::read_to_string(req.body_file).unwrap_or_default();
        self.calls
            .lock()
            .expect("lock")
            .push((req.handoff_id.to_string(), body));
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

fn write_fake_automation_orca(env: &DispatchEnv, name: &str, mode_script: &str) -> PathBuf {
    let script = format!("#!/bin/sh\nset -eu\n{mode_script}\n");
    env.write_script(name, &script)
}

#[test]
fn pr2_group1_four_step_real_json_matrix_oversize_and_grandchild_kill() {
    let _cli_guard = ORCA_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = DispatchEnv::new("pr2-g1");
    let state_handoffs = env.state.join("handoffs");
    fs::create_dir_all(&state_handoffs).expect("mkdir handoffs");
    let body_file = state_handoffs.join("handoff-as-global-s1-aaa-bbb.md");
    fs::write(&body_file, "hello curator").expect("write body");

    // 1. 4-step real Orca 1.4.320 JSON schema (with decoy top-level RPC `id` on every response)
    let call_log = env.root.join("calls.log");
    let ok_cli = write_fake_automation_orca(
        &env,
        "orca-4step-ok.sh",
        &format!(
            r#"printf '%s\n' "$*" >> '{}'
case "$1:$2" in
  automations:create)
    printf '{{"id":"rpc-create-decoy","ok":true,"result":{{"automation":{{"id":"auto_real_01"}}}}}}'
    exit 0
    ;;
  automations:run)
    printf '{{"id":"rpc-run-decoy","ok":true,"result":{{"runId":"run_real_01"}}}}'
    exit 0
    ;;
  automations:runs)
    printf '{{"id":"rpc-runs-decoy","ok":true,"result":{{"runs":[{{"id":"run_other","status":"failed"}},{{"id":"run_real_01","status":"dispatched","chatSessionId":"chat_real_01"}}]}}}}'
    exit 0
    ;;
  automations:remove)
    printf '{{"id":"rpc-rm-decoy","ok":true,"result":{{"removed":true}}}}'
    exit 0
    ;;
  *)
    printf '{{"ok":false,"error":{{"code":"BAD_CMD","message":"unexpected"}}}}'
    exit 1
    ;;
esac"#,
            call_log.display()
        ),
    );
    let sender = OrcaCliSender { timeout_ms: 10_000 };
    let res = sender.send(&SendRequest {
        orca_bin: &ok_cli.to_string_lossy(),
        recipient: "bot:curator",
        subject: "Test Subject",
        body_file: &body_file,
        handoff_id: "as-global-s1-aaa-bbb",
    });
    assert_eq!(
        res,
        SendOutcome::Delivered {
            message_id: Some("chat_real_01".to_string())
        }
    );
    let calls: Vec<String> = fs::read_to_string(&call_log)
        .expect("read calls")
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(calls.len(), 4, "expected 4 automation calls: {calls:?}");
    assert!(
        calls[0].contains("automations create")
            && calls[0].contains("--environment local")
            && calls[0].contains("--bot curator")
            && calls[0].contains("--runs-in new")
            && calls[0].contains("--results-to none")
            && calls[0].contains("--disabled")
            && calls[0].contains("--trigger weekly")
            && calls[0].contains("--name Test Subject")
            && calls[0].contains("--prompt hello curator")
            && calls[0].contains("--json"),
        "unexpected create argv: {}",
        calls[0]
    );
    assert_eq!(
        calls[1],
        "automations run --environment local --id auto_real_01 --json"
    );
    assert_eq!(
        calls[2],
        "automations runs --environment local --id auto_real_01 --json"
    );
    assert_eq!(
        calls[3],
        "automations remove --environment local auto_real_01 --json"
    );
    let cleanup_dir = env.state.join("automation_cleanup");
    let remaining: Vec<_> = fs::read_dir(&cleanup_dir)
        .expect("read cleanup dir")
        .filter_map(Result::ok)
        .collect();
    assert!(
        remaining.is_empty(),
        "cleanup markers must be empty after confirmed remove: {remaining:?}"
    );

    // 2. Exit 1 + {"ok":false} -> DefiniteFailure
    let rej_cli = env.write_script(
        "orca-rej.sh",
        "#!/bin/sh\nprintf '{\"ok\":false,\"error\":{\"code\":\"E_DENY\",\"message\":\"nope\"}}'\nexit 1\n",
    );
    assert!(matches!(
        sender.send(&SendRequest {
            orca_bin: &rej_cli.to_string_lossy(),
            recipient: "bot:curator",
            subject: "S",
            body_file: &body_file,
            handoff_id: "h2",
        }),
        SendOutcome::DefiniteFailure {
            code: "orca_rejected",
            ..
        }
    ));

    // 3. Contradictory combinations -> UnknownOutcome
    let bad_cases = [
        ("c1.sh", "#!/bin/sh\nprintf '{\"ok\":false}'\nexit 0\n"),
        ("c2.sh", "#!/bin/sh\nprintf '{\"ok\":true}'\nexit 1\n"),
        ("c3.sh", "#!/bin/sh\nprintf 'not-json'\nexit 0\n"),
        ("c4.sh", "#!/bin/sh\nprintf 'plain err'\nexit 1\n"),
        (
            "c5-decoy-only.sh",
            "#!/bin/sh\nprintf '{\"id\":\"rpc-only\",\"ok\":true,\"result\":{}}'\nexit 0\n",
        ),
    ];
    for (name, script) in bad_cases {
        let p = env.write_script(name, script);
        let out = sender.send(&SendRequest {
            orca_bin: &p.to_string_lossy(),
            recipient: "bot:curator",
            subject: "S",
            body_file: &body_file,
            handoff_id: name,
        });
        assert!(
            matches!(out, SendOutcome::UnknownOutcome { .. }),
            "{name} must be UnknownOutcome, got {out:?}"
        );
    }

    // 4. > 64 KiB on BOTH stdout & stderr simultaneously must not deadlock -> UnknownOutcome
    let flood_cli = env.write_script(
        "orca-flood.sh",
        "#!/bin/sh\npython3 -c 'import sys; d=\"x\"*100000; sys.stdout.write(d); sys.stdout.flush(); sys.stderr.write(d); sys.stderr.flush()'\nexit 0\n",
    );
    let out_flood = sender.send(&SendRequest {
        orca_bin: &flood_cli.to_string_lossy(),
        recipient: "bot:curator",
        subject: "S",
        body_file: &body_file,
        handoff_id: "flood",
    });
    assert!(matches!(out_flood, SendOutcome::UnknownOutcome { .. }));

    // 5. Timeout kills direct child + grandchild when probe runs as process group leader.
    let gc_pid_file = env.root.join("gc.pid");
    let hang_cli = env.write_script(
        "orca-hang.sh",
        &format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nwait\n",
            gc_pid_file.display()
        ),
    );
    let fast_sender = OrcaCliSender { timeout_ms: 1_200 };
    let out_hang = fast_sender.send(&SendRequest {
        orca_bin: &hang_cli.to_string_lossy(),
        recipient: "bot:curator",
        subject: "S",
        body_file: &body_file,
        handoff_id: "hang",
    });
    assert!(matches!(out_hang, SendOutcome::UnknownOutcome { .. }));
    if let Ok(pid_str) = fs::read_to_string(&gc_pid_file)
        && let Ok(pid) = pid_str.trim().parse::<i32>()
    {
        // SAFETY: Cleaning up test-spawned sleep child if still alive.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

#[test]
fn outcome_unknown_decoupled_from_local_edits_monotonic_seq_sent_receipt_and_zero_dispatch_mode() {
    let env = DispatchEnv::new("unknown-seq");
    let t0 = env.home.join(".agents/AGENTS.md");
    let t1 = env.home.join(".codex/AGENTS.md");
    fs::create_dir_all(t0.parent().expect("p")).expect("mkdir");
    fs::create_dir_all(t1.parent().expect("p")).expect("mkdir");
    fs::write(&t0, "A\n").expect("A");
    fs::write(&t1, "A\n").expect("A");

    let sender = MockSender::new(vec![SendOutcome::UnknownOutcome {
        code: "orca_ambiguous_or_timeout",
        detail: "timed out".to_string(),
    }]);
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    // 1. A -> B results in UnknownOutcome.
    fs::write(&t0, "B\n").expect("B");
    let r_unk = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_unk.ok);
    assert!(!r_unk.retryable, "UnknownOutcome must set retryable=false");
    assert_eq!(
        r_unk.error_code.as_deref(),
        Some("orca_send_outcome_unknown")
    );
    assert_eq!(
        fs::read_to_string(&t1).expect("t1 untouched"),
        "A\n",
        "per-host mode must never mirror B into sibling host"
    );

    // 2. User reverts locally back to A. Repeated automatic syncs MUST keep A locally.
    fs::write(&t0, "A\n").expect("revert A");
    for _ in 0..3 {
        let rr = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(!rr.ok);
        assert!(!rr.retryable);
        assert_eq!(fs::read_to_string(&t0).expect("t0 stays A"), "A\n");
        assert_eq!(fs::read_to_string(&t1).expect("t1 stays A"), "A\n");
    }
    assert_eq!(
        sender.calls().len(),
        1,
        "no automatic resend while frozen_unknown"
    );

    // 3. manual-sync resolves frozen_unknown by emitting B -> A calibration diff.
    let r_cal = execute_request(ProbeCommand::ManualSync, &env.req(1), &sender);
    assert!(
        r_cal.ok,
        "manual-sync calibration should succeed: {r_cal:?}"
    );
    assert_eq!(r_cal.dispatched_count, 1);
    let (cal_id, cal_body) = sender.calls().last().expect("cal").clone();
    assert!(
        cal_id.contains("-s2-"),
        "expected monotonic seq 2: {cal_id}"
    );
    assert!(
        cal_body.contains("-B") && cal_body.contains("+A"),
        "expected B->A calibration diff: {cal_body}"
    );

    // 4. Another UnknownOutcome on A -> B, then user edits C -> manual-sync sends A -> C merged diff!
    sender
        .outcomes
        .lock()
        .expect("lock")
        .push(SendOutcome::UnknownOutcome {
            code: "orca_ambiguous_or_timeout",
            detail: "timeout 2".to_string(),
        });
    fs::write(&t0, "B\n").expect("B again");
    let r_unk2 = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_unk2.ok);
    let id_second_ab = sender.calls().last().expect("call").0.clone();
    assert!(
        id_second_ab.contains("-s3-"),
        "A->B->A->B must get distinct seq s3: {id_second_ab}"
    );

    fs::write(&t0, "C\n").expect("edit C");
    let r_c_auto = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_c_auto.ok);
    assert_eq!(fs::read_to_string(&t1).expect("t1 untouched"), "A\n");

    let r_merge = execute_request(ProbeCommand::ManualSync, &env.req(1), &sender);
    assert!(r_merge.ok, "manual-sync merge should succeed: {r_merge:?}");
    let (_, merge_body) = sender.calls().last().expect("merge").clone();
    assert!(
        merge_body.contains(&id_second_ab) && merge_body.contains("+C"),
        "merged diff must reference prior unknown handoff_id and +C: {merge_body}"
    );

    // 5. SentReceipt recovery commits snapshot with ZERO second CLI send, and maxDispatchesPerRun=0 never dispatches.
    fs::write(&t0, "D\n").expect("D");
    let calls_before_zero = sender.calls().len();
    let r_zero = execute_request(ProbeCommand::SyncNow, &env.req(0), &sender);
    assert!(r_zero.ok);
    assert_eq!(r_zero.dispatched_count, 0);
    assert_eq!(sender.calls().len(), calls_before_zero);

    // Mark pending/global-agents.json as SentReceipt (simulating crash right after CLI returned ok:true).
    let pending_path = env.state.join("pending/global-agents.json");
    let mut pd: PendingDispatch =
        serde_json::from_str(&fs::read_to_string(&pending_path).expect("r")).expect("j");
    pd.status = DispatchStatus::SentReceipt {
        message_id: Some("receipt-99".to_string()),
    };
    fs::write(&pending_path, serde_json::to_string_pretty(&pd).expect("s")).expect("w");

    let r_commit = execute_request(ProbeCommand::SyncNow, &env.req(0), &sender);
    assert!(r_commit.ok, "{r_commit:?}");
    assert_eq!(
        sender.calls().len(),
        calls_before_zero,
        "SentReceipt must NOT resend"
    );
    assert!(!pending_path.exists());
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/global-agents.delivered.md")).expect("deliv"),
        "D\n"
    );
}

#[test]
fn fair_round_robin_scheduler_and_real_flock_busy() {
    let env = DispatchEnv::new("fair-lock");
    let mut repos = Vec::new();
    for i in 1..=7 {
        let rp = env.root.join(format!("repo-{i}"));
        fs::create_dir_all(&rp).expect("mkdir");
        fs::write(rp.join("AGENTS.md"), format!("v1-{i}\n")).expect("v1");
        repos.push(serde_json::json!({
            "id": format!("r{i}"),
            "repo_label": format!("r{i}"),
            "project": format!("p{i}"),
            "repo_path": rp.to_string_lossy(),
            "enabled": true,
            "subject": format!("sync r{i}")
        }));
    }
    fs::create_dir_all(env.config_path.parent().expect("p")).expect("mkdir");
    fs::write(
        &env.config_path,
        serde_json::json!({
            "global_group": { "enabled": false },
            "repos": repos
        })
        .to_string(),
    )
    .expect("cfg");

    let sender = MockSender::new(vec![]);
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    // Edit all 7 repos simultaneously.
    for i in 1..=7 {
        fs::write(
            env.root.join(format!("repo-{i}/AGENTS.md")),
            format!("v2-{i}\n"),
        )
        .expect("v2");
    }

    let mut seen_ids = Vec::new();
    for step in 0..7 {
        let r = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(r.ok, "step {step} failed: {r:?}");
        assert_eq!(r.dispatched_count, 1);
        assert_eq!(r.has_more_pending, step < 6);
        seen_ids.push(sender.calls().last().expect("c").0.clone());
    }
    assert_eq!(seen_ids.len(), 7);
    let unique: std::collections::BTreeSet<&String> = seen_ids.iter().collect();
    assert_eq!(
        unique.len(),
        7,
        "all 7 repos must be served fairly without starvation"
    );

    // Verify real flock contention returns state_lock_busy when held > timeout.
    let state_root = VerifiedDir::ensure_private_dir(&env.state).expect("state root");
    let _guard = StateLock::acquire(&state_root, 200).expect("acquire lock");
    let state_clone = env.state.clone();
    let handle = thread::spawn(move || {
        let root2 = VerifiedDir::ensure_private_dir(&state_clone).expect("state root2");
        StateLock::acquire(&root2, 150)
    });
    thread::sleep(Duration::from_millis(250));
    let lock_res = handle.join().expect("join");
    assert_eq!(lock_res.err(), Some("state_lock_busy"));
}

#[test]
fn bounded_unified_diff_trailing_newline_crlf_empty_large_fallback_and_oversize_preserves_baseline()
{
    // 1. Only trailing newline difference
    let p_nl = unified_diff_bounded("a", "b", "line\n", "line").expect("nl diff");
    assert!(p_nl.contains("\\ No newline at end of file"), "{p_nl}");
    assert_eq!(apply_unified_diff("line\n", &p_nl).expect("apply"), "line");

    let p_nl_rev = unified_diff_bounded("a", "b", "line", "line\n").expect("nl rev");
    assert_eq!(
        apply_unified_diff("line", &p_nl_rev).expect("apply"),
        "line\n"
    );

    // 2. CRLF round-trip
    let p_crlf = unified_diff_bounded("a", "b", "one\r\ntwo\r\n", "one\r\nTWO\r\n").expect("crlf");
    assert_eq!(
        apply_unified_diff("one\r\ntwo\r\n", &p_crlf).expect("apply"),
        "one\r\nTWO\r\n"
    );

    // 3. Empty file transitions
    let p_empty_add = unified_diff_bounded("a", "b", "", "first\nsecond\n").expect("empty add");
    assert_eq!(
        apply_unified_diff("", &p_empty_add).expect("apply"),
        "first\nsecond\n"
    );
    let p_empty_del = unified_diff_bounded("a", "b", "first\n", "").expect("empty del");
    assert_eq!(
        apply_unified_diff("first\n", &p_empty_del).expect("apply"),
        ""
    );

    // 4. Context merging for close edits
    let old_ctx = (1..=20).map(|i| format!("l{i}\n")).collect::<String>();
    let new_ctx = (1..=20)
        .map(|i| {
            if i == 5 || i == 8 {
                format!("MOD{i}\n")
            } else {
                format!("l{i}\n")
            }
        })
        .collect::<String>();
    let p_ctx = unified_diff_bounded("a", "b", &old_ctx, &new_ctx).expect("ctx");
    assert_eq!(p_ctx.matches("@@ ").count(), 1, "nearby hunks must merge");
    assert_eq!(
        apply_unified_diff(&old_ctx, &p_ctx).expect("apply"),
        new_ctx
    );

    // 5. Large differing input exceeding MAX_MYERS_D falls back to linear single hunk & replays cleanly
    let old_big: String = (0..100_000).map(|i| format!("a{i}\n")).collect();
    let new_big: String = (0..100_000).map(|i| format!("b{i}\n")).collect();
    let p_big = unified_diff_bounded("a", "b", &old_big, &new_big).expect("big diff");
    assert_eq!(
        apply_unified_diff(&old_big, &p_big).expect("apply big"),
        new_big
    );

    // 6. Oversize diff (> 2.25 MiB) returns oversize_diff_rejected AND does NOT advance baseline!
    let huge_old = "x".repeat(1_300_000) + "\n";
    let huge_new = "y".repeat(1_300_000) + "\n";
    assert_eq!(
        unified_diff_bounded("a", "b", &huge_old, &huge_new),
        Err("oversize_diff_rejected")
    );

    let env = DispatchEnv::new("oversize");
    let repo = env.root.join("repo-huge");
    fs::create_dir_all(&repo).expect("mkdir");
    fs::write(repo.join("AGENTS.md"), &huge_old).expect("w old");
    fs::create_dir_all(env.config_path.parent().expect("p")).expect("mkdir");
    fs::write(
        &env.config_path,
        serde_json::json!({
            "global_group": { "enabled": false },
            "repos": [{
                "id": "huge",
                "repo_label": "huge",
                "project": "huge",
                "repo_path": repo.to_string_lossy(),
                "enabled": true,
                "subject": "sync huge"
            }]
        })
        .to_string(),
    )
    .expect("cfg");
    let sender = MockSender::new(vec![]);
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);
    fs::write(repo.join("AGENTS.md"), &huge_new).expect("w new");
    let r_over = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_over.ok);
    assert_eq!(r_over.error_code.as_deref(), Some("oversize_diff_rejected"));
    assert_eq!(
        fs::read_to_string(env.state.join("snapshots/repo-huge.delivered.md")).expect("snap"),
        huge_old,
        "oversize diff must NEVER advance delivered baseline"
    );
    let _ = Path::new("");
}

#[test]
fn probe_binary_cli_e2e_and_process_group_kill_reaps_grandchild() {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let env = DispatchEnv::new("bin-e2e");
    let t0 = env.home.join(".agents/AGENTS.md");
    fs::create_dir_all(t0.parent().expect("p")).expect("mkdir");
    fs::write(&t0, "BIN_V1\n").expect("v1");

    // 1. Seed via real binary stdin/stdout JSON contract.
    let bin = env!("CARGO_BIN_EXE_agents-sync-probe");
    let mut seed_child = Command::new(bin)
        .arg("startup-sync")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .expect("spawn probe");
    let req_json = serde_json::to_string(&env.req(1)).expect("json");
    seed_child
        .stdin
        .take()
        .expect("stdin")
        .write_all(req_json.as_bytes())
        .expect("write");
    let seed_out = seed_child.wait_with_output().expect("wait");
    assert!(seed_out.status.success());
    let seed_resp: serde_json::Value =
        serde_json::from_slice(&seed_out.stdout).expect("parse seed json");
    assert_eq!(seed_resp["ok"], true);
    assert_eq!(seed_resp["dispatchedCount"], 0);

    // 2. Edit target and run probe as process-group leader with hanging fake orca that spawns a grandchild.
    fs::write(&t0, "BIN_V2\n").expect("v2");
    let gc_pid_file = env.root.join("bin_gc.pid");
    let hang_cli = env.write_script(
        "bin-hang-orca.sh",
        &format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nwait\n",
            gc_pid_file.display()
        ),
    );
    let mut req2 = env.req(1);
    req2.orca_bin = hang_cli.to_string_lossy().to_string();

    let mut run_child = Command::new(bin);
    run_child
        .arg("sync-now")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = run_child.spawn().expect("spawn detached probe");
    let pgid = child.id() as i32;
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(serde_json::to_string(&req2).expect("json").as_bytes())
        .expect("write");

    for _ in 0..80 {
        if gc_pid_file.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(gc_pid_file.exists(), "grandchild pid must be recorded");
    let gc_pid: i32 = fs::read_to_string(&gc_pid_file)
        .expect("read pid")
        .trim()
        .parse()
        .expect("parse pid");

    // Simulate external disable/deactivate killing the unified process group `-pgid`.
    // SAFETY: `pgid` is the child process group created above.
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
    }
    thread::sleep(Duration::from_millis(100));
    // SAFETY: Escalate to SIGKILL on the test-owned process group.
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
    let _ = child.wait();
    for _ in 0..40 {
        // SAFETY: `kill(pid, 0)` checks liveness without sending a signal.
        let alive = unsafe { libc::kill(gc_pid, 0) } == 0;
        if !alive {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    // SAFETY: Verify grandchild is gone (`ESRCH`).
    let still_alive = unsafe { libc::kill(gc_pid, 0) } == 0;
    assert!(
        !still_alive,
        "grandchild {gc_pid} must be reaped with process group"
    );
}

#[test]
fn f2_attempt_cap_after_4_failures_blocks_auto_until_manual_or_new_content() {
    let env = DispatchEnv::new("f2-cap");
    let repo = env.root.join("repo-cap");
    let repo_other = env.root.join("repo-other");
    fs::create_dir_all(&repo).expect("mkdir");
    fs::create_dir_all(&repo_other).expect("mkdir");
    fs::write(repo.join("AGENTS.md"), "V1\n").expect("v1");
    fs::write(repo_other.join("AGENTS.md"), "O1\n").expect("o1");
    fs::create_dir_all(env.config_path.parent().expect("p")).expect("mkdir");
    fs::write(
        &env.config_path,
        serde_json::json!({
            "global_group": { "enabled": false },
            "repos": [
                { "id": "cap", "repo_path": repo.to_string_lossy(), "enabled": true },
                { "id": "other", "repo_path": repo_other.to_string_lossy(), "enabled": true }
            ]
        })
        .to_string(),
    )
    .expect("cfg");

    let fail = || SendOutcome::DefiniteFailure {
        code: "orca_rejected",
        detail: "denied".to_string(),
    };
    let sender = MockSender::new(vec![fail(), fail(), fail(), fail()]);
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    fs::write(repo.join("AGENTS.md"), "V2\n").expect("v2");
    let pending_path = env.state.join("pending/repo-cap.json");
    for attempt in 1..=4 {
        let r = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(!r.ok);
        assert_eq!(sender.calls().len(), attempt);
        if attempt < 4 {
            assert!(r.retryable, "attempt {attempt} must be retryable");
            assert!(r.retry_after_ms.is_some());
            let mut pd: PendingDispatch =
                serde_json::from_str(&fs::read_to_string(&pending_path).expect("r")).expect("j");
            pd.next_retry_after_ms = 0;
            fs::write(&pending_path, serde_json::to_string_pretty(&pd).expect("s")).expect("w");
        } else {
            assert!(!r.retryable, "4th failure must exhaust auto retries");
            assert!(r.retry_after_ms.is_none());
            assert!(!r.has_more_pending);
        }
    }

    let mut pd: PendingDispatch =
        serde_json::from_str(&fs::read_to_string(&pending_path).expect("r")).expect("j");
    pd.next_retry_after_ms = 0;
    fs::write(&pending_path, serde_json::to_string_pretty(&pd).expect("s")).expect("w");

    let r_auto = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!r_auto.ok && !r_auto.retryable && r_auto.retry_after_ms.is_none());
    let r_start = execute_request(ProbeCommand::StartupSync, &env.req(1), &sender);
    assert!(!r_start.ok && !r_start.retryable);
    assert_eq!(sender.calls().len(), 4);

    fs::write(repo_other.join("AGENTS.md"), "O2\n").expect("o2");
    let r_other = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert_eq!(r_other.dispatched_count, 1);
    assert_eq!(sender.calls().len(), 5);
    assert!(sender.calls()[4].0.contains("repo-other"));

    let r_man = execute_request(ProbeCommand::ManualSync, &env.req(1), &sender);
    assert!(
        r_man.ok,
        "ManualSync must succeed on exhausted repo: {r_man:?}"
    );
    assert_eq!(sender.calls().len(), 6);
    assert!(sender.calls()[5].0.contains("repo-cap"));
}

#[test]
fn f4_budget_one_exclude_unit_ids_and_unit_manual_isolation_across_3_units() {
    let env = DispatchEnv::new("f4-excl");
    let mut repos = Vec::new();
    for i in 1..=3 {
        let rp = env.root.join(format!("r{i}"));
        fs::create_dir_all(&rp).expect("mkdir");
        fs::write(rp.join("AGENTS.md"), format!("A{i}\n")).expect("a");
        repos.push(serde_json::json!({
            "id": format!("u{i}"),
            "repo_path": rp.to_string_lossy(),
            "enabled": true
        }));
    }
    fs::create_dir_all(env.config_path.parent().expect("p")).expect("mkdir");
    fs::write(
        &env.config_path,
        serde_json::json!({
            "global_group": { "enabled": false },
            "repos": repos
        })
        .to_string(),
    )
    .expect("cfg");

    let sender = MockSender::new(vec![SendOutcome::UnknownOutcome {
        code: "orca_ambiguous_or_timeout",
        detail: "u1 timed out".to_string(),
    }]);
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    for i in 1..=3 {
        fs::write(env.root.join(format!("r{i}/AGENTS.md")), format!("B{i}\n")).expect("b");
    }

    let r1 = execute_request(ProbeCommand::ManualSync, &env.req(1), &sender);
    assert!(!r1.ok);
    assert_eq!(r1.attempted_unit_ids, vec!["repo-u1".to_string()]);
    assert!(r1.has_more_pending);

    let mut req2 = env.req(1);
    req2.exclude_unit_ids = vec!["repo-u1".to_string()];
    let r2 = execute_request(ProbeCommand::ManualSync, &req2, &sender);
    assert_eq!(r2.dispatched_count, 1);
    assert_eq!(r2.attempted_unit_ids, vec!["repo-u2".to_string()]);
    assert!(r2.has_more_pending);
    assert!(
        !env.state.join("pending/repo-u1.json").exists(),
        "excluded frozen_unknown u1 must NOT get calibration pending in same manual batch"
    );

    let mut req3 = env.req(1);
    req3.exclude_unit_ids = vec!["repo-u1".to_string(), "repo-u2".to_string()];
    let r3 = execute_request(ProbeCommand::ManualSync, &req3, &sender);
    assert_eq!(r3.dispatched_count, 1);
    assert_eq!(r3.attempted_unit_ids, vec!["repo-u3".to_string()]);
    assert!(!r3.has_more_pending);
    let u1_state: agents_sync_probe::state_store::RepoSyncState =
        serde_json::from_str(&fs::read_to_string(env.state.join("repos/u1.json")).expect("r"))
            .expect("j");
    assert_eq!(u1_state.next_handoff_seq, 1, "u1 seq must stay 1");
    assert!(u1_state.frozen_unknown.is_some());

    let r4 = execute_request(ProbeCommand::ManualSync, &env.req(1), &sender);
    assert!(r4.ok, "fresh ManualSync must resolve u1: {r4:?}");
    assert_eq!(r4.dispatched_count, 1);
}

#[test]
fn m1_nested_error_object_sanitized_and_l1_removed_repo_and_corrupt_state_skip_prune() {
    let _cli_guard = ORCA_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = DispatchEnv::new("m1-l1");
    let body_file = env.root.join("handoff.md");
    fs::write(&body_file, "hi\n").expect("w");

    let nested_cli = env.write_script(
        "orca-nested.sh",
        "#!/bin/sh\nprintf '%s' '{\"ok\":false,\"error\":{\"code\":\"E_RATE\",\"message\":\"line1\\nline2\"}}'\nexit 1\n",
    );
    let sender = OrcaCliSender { timeout_ms: 10_000 };
    let out = sender.send(&SendRequest {
        orca_bin: &nested_cli.to_string_lossy(),
        recipient: "bot:curator",
        subject: "S",
        body_file: &body_file,
        handoff_id: "h-m1",
    });
    match out {
        SendOutcome::DefiniteFailure { code, detail } => {
            assert_eq!(code, "orca_rejected");
            assert!(
                detail.contains("E_RATE") && detail.contains("line1 line2"),
                "{detail}"
            );
            assert!(!detail.contains('\n'));
            assert!(detail.chars().count() <= 200);
        }
        other => panic!("expected DefiniteFailure, got {other:?}"),
    }

    let state_root = VerifiedDir::ensure_private_dir(&env.state).expect("state");
    let diffs = state_root
        .open_or_create_private_child("diffs")
        .expect("diffs");
    let handoffs = state_root
        .open_or_create_private_child("handoffs")
        .expect("handoffs");
    let pending_dir = state_root
        .open_or_create_private_child("pending")
        .expect("pending");
    let repos_dir = state_root
        .open_or_create_private_child("repos")
        .expect("repos");

    for i in 0..25 {
        agents_sync_probe::path_guard::write_private_atomic(
            &diffs,
            &format!("diff-000-{i:02}.diff"),
            b"old",
        )
        .expect("w");
    }
    agents_sync_probe::path_guard::write_private_atomic(
        &diffs,
        "diff-000-keep-removed.diff",
        b"keep",
    )
    .expect("w");
    agents_sync_probe::path_guard::write_private_atomic(
        &handoffs,
        "handoff-000-keep-removed.md",
        b"keep",
    )
    .expect("w");
    let removed_pd = PendingDispatch {
        unit_id: "repo-removed".to_string(),
        kind: "repo".to_string(),
        recipient: "bot:curator".to_string(),
        subject: "s".to_string(),
        handoff_id: "as-repo-removed-s1-aaa-bbb".to_string(),
        seq: 1,
        base_sha256: "a".to_string(),
        target_sha256: "b".to_string(),
        diff_file: "diff-000-keep-removed.diff".to_string(),
        handoff_file: "handoff-000-keep-removed.md".to_string(),
        status: DispatchStatus::Prepared,
        attempt_count: 0,
        next_retry_after_ms: 0,
        resolves_unknown_seq: None,
        is_calibration: false,
        covered_breach_fingerprint: None,
    };
    agents_sync_probe::state_store::write_json_atomic(
        &pending_dir,
        "repo-removed.json",
        &removed_pd,
    )
    .expect("w pd");

    agents_sync_probe::path_guard::write_private_atomic(&repos_dir, "corrupt.json", b"{bad json")
        .expect("w bad");

    fs::create_dir_all(env.config_path.parent().expect("p")).expect("mkdir");
    fs::write(
        &env.config_path,
        serde_json::json!({ "global_group": { "enabled": false }, "repos": [] }).to_string(),
    )
    .expect("cfg");
    let dummy = MockSender::new(vec![]);
    assert!(execute_request(ProbeCommand::SyncNow, &env.req(0), &dummy).ok);
    assert!(
        env.state.join("diffs/diff-000-00.diff").exists(),
        "corrupt repo json must skip pruning entirely"
    );

    agents_sync_probe::path_guard::unlink_if_exists(&repos_dir, "corrupt.json").expect("rm");
    assert!(execute_request(ProbeCommand::SyncNow, &env.req(0), &dummy).ok);
    assert!(
        !env.state.join("diffs/diff-000-00.diff").exists(),
        "old unreferenced diff should be pruned"
    );
    assert!(
        env.state.join("diffs/diff-000-keep-removed.diff").exists(),
        "removed repo pending diff must remain protected"
    );
}

#[test]
fn fu1_first_unit_non_retryable_does_not_mask_later_unit_transient_retryable() {
    let env = DispatchEnv::new("fu1-retryable");
    let t0 = env.home.join(".agents/AGENTS.md");
    let t1 = env.home.join(".claude/CLAUDE.md");
    let repo1 = env.root.join("repo-r1");
    fs::create_dir_all(t0.parent().expect("p")).expect("mkdir");
    fs::create_dir_all(&repo1).expect("mkdir");
    fs::write(&t0, "GLOBAL_V1\n").expect("w global");
    fs::write(repo1.join("AGENTS.md"), "REPO_V1\n").expect("w repo");

    fs::create_dir_all(env.config_path.parent().expect("p")).expect("mkdir");
    fs::write(
        &env.config_path,
        serde_json::json!({
            "global_group": {
                "enabled": true,
                "targets": ["~/.agents/AGENTS.md", "~/.claude/CLAUDE.md"]
            },
            "repos": [{
                "id": "r1",
                "repo_path": repo1.to_string_lossy(),
                "enabled": true
            }]
        })
        .to_string(),
    )
    .expect("cfg");

    let sender = MockSender::new(vec![]);
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    // Leading `global-claude` hits non-retryable `symlink_leaf`,
    // while following `repo-r1` hits transient 0-byte `transient_empty_file`.
    fs::create_dir_all(t1.parent().expect("p")).expect("mkdir");
    let outside = env.root.join("outside.md");
    fs::write(&outside, "OUTSIDE\n").expect("w outside");
    std::os::unix::fs::symlink(&outside, &t1).expect("symlink t1");
    fs::write(repo1.join("AGENTS.md"), "").expect("truncate repo");

    let resp = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!resp.ok);
    assert_eq!(resp.error_code.as_deref(), Some("symlink_leaf"));
    assert!(
        resp.retryable,
        "later unit transient_empty_file must keep response retryable: {resp:?}"
    );
}

#[test]
fn pr2_group2_runs_failures_freeze_without_remove_and_remove_retry_in_step0() {
    let _cli_guard = ORCA_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cases = [
        (
            "id-mismatch",
            r#"printf '{"id":"rpc","ok":true,"result":{"runs":[{"id":"run_wrong","status":"dispatched","chatSessionId":"chat_wrong"}]}}'"#,
        ),
        (
            "empty-runs",
            r#"printf '{"id":"rpc","ok":true,"result":{"runs":[]}}'"#,
        ),
        (
            "stuck-pending",
            r#"printf '{"id":"rpc","ok":true,"result":{"runs":[{"id":"run_g2","status":"pending"}]}}'"#,
        ),
        ("runs-timeout", "sleep 5"),
        (
            "terminal-failed",
            r#"printf '{"id":"rpc","ok":true,"result":{"runs":[{"id":"run_g2","status":"failed"}]}}'"#,
        ),
        (
            "dispatched-no-chat",
            r#"printf '{"id":"rpc","ok":true,"result":{"runs":[{"id":"run_g2","status":"dispatched","chatSessionId":""}]}}'"#,
        ),
    ];

    for (tag, runs_branch) in cases {
        let env = DispatchEnv::new(&format!("pr2-g2-{tag}"));
        let repo = env.root.join("repo-r1");
        fs::create_dir_all(&repo).expect("mkdir");
        fs::write(repo.join("AGENTS.md"), "BASE_V1\n").expect("w v1");
        fs::create_dir_all(env.config_path.parent().expect("p")).expect("mkdir");
        fs::write(
            &env.config_path,
            serde_json::json!({
                "global_group": { "enabled": false },
                "repos": [{
                    "id": "r1",
                    "repo_path": repo.to_string_lossy(),
                    "enabled": true
                }]
            })
            .to_string(),
        )
        .expect("cfg");

        let rm_flag = env.root.join("remove_called.flag");
        let fake_orca = write_fake_automation_orca(
            &env,
            "orca.sh",
            &format!(
                r#"case "$1:$2" in
  automations:create)
    printf '{{"id":"rpc1","ok":true,"result":{{"automation":{{"id":"auto_g2_{tag}"}}}}}}'
    ;;
  automations:run)
    printf '{{"id":"rpc2","ok":true,"result":{{"runId":"run_g2"}}}}'
    ;;
  automations:runs)
    {runs_branch}
    ;;
  automations:remove)
    printf 'removed\n' >> '{}'
    printf '{{"id":"rpc4","ok":true,"result":{{"removed":true}}}}'
    ;;
esac"#,
                rm_flag.display()
            ),
        );

        let timeout_ms = match tag {
            "terminal-failed" | "dispatched-no-chat" => 5_000,
            _ => 2_000,
        };
        let sender = OrcaCliSender { timeout_ms };
        let mut req = env.req(1);
        req.orca_bin = fake_orca.to_string_lossy().to_string();
        assert!(execute_request(ProbeCommand::StartupSync, &req, &sender).ok);

        fs::write(repo.join("AGENTS.md"), "EDIT_V2\n").expect("w v2");
        let resp = execute_request(ProbeCommand::SyncNow, &req, &sender);
        assert!(!resp.ok, "{tag}: must fail");
        assert!(
            !resp.retryable,
            "{tag}: UnknownOutcome must set retryable=false"
        );
        assert_eq!(
            resp.error_code.as_deref(),
            Some("orca_send_outcome_unknown"),
            "{tag}: expected orca_send_outcome_unknown"
        );
        assert_eq!(
            fs::read_to_string(env.state.join("snapshots/repo-r1.delivered.md")).expect("deliv"),
            "BASE_V1\n",
            "{tag}: old baseline must stay unchanged"
        );
        let rs: agents_sync_probe::state_store::RepoSyncState =
            serde_json::from_str(&fs::read_to_string(env.state.join("repos/r1.json")).expect("r"))
                .expect("j");
        assert!(
            rs.frozen_unknown.is_some(),
            "{tag}: frozen_unknown must be persisted"
        );
        assert!(
            !rm_flag.exists(),
            "{tag}: must NEVER call automations remove on UnknownOutcome"
        );
        let marker_path = env
            .state
            .join(format!("automation_cleanup/auto_g2_{tag}.json"));
        assert!(
            marker_path.exists(),
            "{tag}: RunOutcomeUnknown marker must remain on disk; resp={resp:?}"
        );
        let marker_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&marker_path).expect("m")).expect("mj");
        assert_eq!(marker_json["stage"], "run_outcome_unknown");
    }

    // Confirmed dispatched + Step 4 remove fails once -> STILL Delivered, next Step 0 removes it.
    let env = DispatchEnv::new("pr2-g2-rmretry");
    let handoffs = env.state.join("handoffs");
    fs::create_dir_all(&handoffs).expect("mkdir");
    let body = handoffs.join("h1.md");
    fs::write(&body, "content\n").expect("w");
    let fail_once = env.root.join("rm_fail_once.flag");
    fs::write(&fail_once, "1").expect("w");
    let rm_log = env.root.join("rm.log");
    let seq_file = env.root.join("seq.txt");
    let fake_orca = write_fake_automation_orca(
        &env,
        "orca-rmretry.sh",
        &format!(
            r#"case "$1:$2" in
  automations:create)
    n=1
    if [ -f '{seq}' ]; then n=$(( $(cat '{seq}') + 1 )); fi
    printf '%s' "$n" > '{seq}'
    printf '{{"id":"rpc1","ok":true,"result":{{"automation":{{"id":"auto_rm_%s"}}}}}}' "$n"
    ;;
  automations:run)
    printf '{{"id":"rpc2","ok":true,"result":{{"runId":"run_rm_1"}}}}'
    ;;
  automations:runs)
    printf '{{"id":"rpc3","ok":true,"result":{{"runs":[{{"id":"run_rm_1","status":"dispatched","chatSessionId":"chat_rm_1"}}]}} }}'
    ;;
  automations:remove)
    printf '%s\n' "$5" >> '{rm_log}'
    if [ -f '{fail_once}' ]; then
      rm -f '{fail_once}'
      printf '{{"ok":false,"error":{{"code":"TRANSIENT","message":"busy"}}}}'
      exit 1
    fi
    printf '{{"id":"rpc4","ok":true,"result":{{"removed":true}}}}'
    ;;
esac"#,
            seq = seq_file.display(),
            rm_log = rm_log.display(),
            fail_once = fail_once.display()
        ),
    );
    let sender = OrcaCliSender { timeout_ms: 10_000 };
    let r1 = sender.send(&SendRequest {
        orca_bin: &fake_orca.to_string_lossy(),
        recipient: "bot:curator",
        subject: "S1",
        body_file: &body,
        handoff_id: "h-rm-1",
    });
    assert_eq!(
        r1,
        SendOutcome::Delivered {
            message_id: Some("chat_rm_1".to_string())
        }
    );
    let m1 = env.state.join("automation_cleanup/auto_rm_1.json");
    assert!(m1.exists(), "DispatchedPendingRemove marker must persist");
    let m1_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&m1).expect("m1")).expect("j");
    assert_eq!(m1_json["stage"], "dispatched_pending_remove");

    // Second send sweeps auto_rm_1 in Step 0 and removes auto_rm_2 in Step 4.
    let r2 = sender.send(&SendRequest {
        orca_bin: &fake_orca.to_string_lossy(),
        recipient: "bot:curator",
        subject: "S2",
        body_file: &body,
        handoff_id: "h-rm-2",
    });
    assert!(matches!(r2, SendOutcome::Delivered { .. }));
    assert!(!m1.exists(), "auto_rm_1 marker must be cleared by Step 0");
    assert!(!env.state.join("automation_cleanup/auto_rm_2.json").exists());
    let removed_ids: Vec<String> = fs::read_to_string(&rm_log)
        .expect("rm log")
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(
        removed_ids,
        vec!["auto_rm_1", "auto_rm_1", "auto_rm_2"],
        "auto_rm_1 must be retried in Step 0"
    );

    // `automations run` rejected + remove temporarily fails -> downgrades to `aborted_not_run_pending_remove`,
    // and next Step 0 cleans it up cleanly.
    let env_ab = DispatchEnv::new("pr2-g2-abort");
    let ab_handoffs = env_ab.state.join("handoffs");
    fs::create_dir_all(&ab_handoffs).expect("mkdir");
    let ab_body = ab_handoffs.join("h-ab.md");
    fs::write(&ab_body, "abort test\n").expect("w");
    let ab_fail_run = env_ab.root.join("fail_run.flag");
    let ab_fail_rm = env_ab.root.join("fail_rm.flag");
    fs::write(&ab_fail_run, "1").expect("w");
    fs::write(&ab_fail_rm, "1").expect("w");
    let ab_seq = env_ab.root.join("seq.txt");
    let ab_cli = write_fake_automation_orca(
        &env_ab,
        "orca-abort.sh",
        &format!(
            r#"case "$1:$2" in
  automations:create)
    n=1
    if [ -f '{seq}' ]; then n=$(( $(cat '{seq}') + 1 )); fi
    printf '%s' "$n" > '{seq}'
    printf '{{"id":"rpc1","ok":true,"result":{{"automation":{{"id":"auto_ab_%s"}}}}}}' "$n"
    ;;
  automations:run)
    if [ -f '{fail_run}' ]; then
      rm -f '{fail_run}'
      printf '{{"ok":false,"error":{{"code":"E_ABORT","message":"cannot start"}}}}'
      exit 1
    fi
    printf '{{"id":"rpc2","ok":true,"result":{{"runId":"run_ab_2"}}}}'
    ;;
  automations:runs)
    printf '{{"id":"rpc3","ok":true,"result":{{"runs":[{{"id":"run_ab_2","status":"dispatched","chatSessionId":"chat_ab_2"}}]}} }}'
    ;;
  automations:remove)
    if [ -f '{fail_rm}' ]; then
      rm -f '{fail_rm}'
      printf '{{"ok":false,"error":{{"code":"E_BUSY","message":"retry"}}}}'
      exit 1
    fi
    printf '{{"id":"rpc4","ok":true,"result":{{"removed":true}}}}'
    ;;
esac"#,
            seq = ab_seq.display(),
            fail_run = ab_fail_run.display(),
            fail_rm = ab_fail_rm.display()
        ),
    );
    let r_ab1 = sender.send(&SendRequest {
        orca_bin: &ab_cli.to_string_lossy(),
        recipient: "bot:curator",
        subject: "Ab1",
        body_file: &ab_body,
        handoff_id: "h-ab-1",
    });
    assert!(matches!(
        r_ab1,
        SendOutcome::DefiniteFailure {
            code: "orca_rejected",
            ..
        }
    ));
    let ab_m1 = env_ab.state.join("automation_cleanup/auto_ab_1.json");
    assert!(
        ab_m1.exists(),
        "aborted marker must persist when remove fails"
    );
    let ab_m1_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&ab_m1).expect("r")).expect("j");
    assert_eq!(ab_m1_json["stage"], "aborted_not_run_pending_remove");

    let r_ab2 = sender.send(&SendRequest {
        orca_bin: &ab_cli.to_string_lossy(),
        recipient: "bot:curator",
        subject: "Ab2",
        body_file: &ab_body,
        handoff_id: "h-ab-2",
    });
    assert!(matches!(r_ab2, SendOutcome::Delivered { .. }));
    assert!(!ab_m1.exists(), "aborted marker must be swept in Step 0");
}

#[test]
fn pr2_group3_sigkill_mid_run_protects_history_under_enabled_and_disabled_unit() {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let run_probe = |bin: &str, cmd: &str, req: &ProbeRequest| -> serde_json::Value {
        let mut child = Command::new(bin)
            .arg(cmd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .expect("spawn probe");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(serde_json::to_string(req).expect("json").as_bytes())
            .expect("write");
        let out = child.wait_with_output().expect("wait");
        assert!(out.status.success(), "probe exited non-zero: {out:?}");
        serde_json::from_slice(&out.stdout).expect("parse json")
    };

    for disable_unit_a in [false, true] {
        let tag = if disable_unit_a {
            "disabled"
        } else {
            "enabled"
        };
        let env = DispatchEnv::new(&format!("pr2-g3-{tag}"));
        let repo_a = env.root.join("repo-a");
        let repo_b = env.root.join("repo-b");
        fs::create_dir_all(&repo_a).expect("mkdir a");
        fs::create_dir_all(&repo_b).expect("mkdir b");
        fs::write(repo_a.join("AGENTS.md"), "A1\n").expect("a1");
        fs::write(repo_b.join("AGENTS.md"), "B1\n").expect("b1");

        fs::create_dir_all(env.config_path.parent().expect("p")).expect("mkdir cfg");
        let write_cfg = |a_enabled: bool| {
            fs::write(
                &env.config_path,
                serde_json::json!({
                    "global_group": { "enabled": false },
                    "repos": [
                        { "id": "a", "repo_path": repo_a.to_string_lossy(), "enabled": a_enabled },
                        { "id": "b", "repo_path": repo_b.to_string_lossy(), "enabled": true }
                    ]
                })
                .to_string(),
            )
            .expect("write cfg");
        };
        write_cfg(true);

        let run_entered = env.root.join("run_entered.flag");
        let hang_mode = env.root.join("hang_mode.flag");
        fs::write(&hang_mode, "1").expect("w hang");
        let rm_log = env.root.join("rm.log");
        let seq_file = env.root.join("seq.txt");
        let fake_orca = write_fake_automation_orca(
            &env,
            "orca-crash.sh",
            &format!(
                r#"case "$1:$2" in
  automations:create)
    n=1
    if [ -f '{seq}' ]; then n=$(( $(cat '{seq}') + 1 )); fi
    printf '%s' "$n" > '{seq}'
    printf '{{"id":"rpc1","ok":true,"result":{{"automation":{{"id":"auto_crash_%s"}}}}}}' "$n"
    ;;
  automations:run)
    if [ -f '{hang_mode}' ]; then
      printf 'entered\n' > '{run_entered}'
      sleep 30
    fi
    printf '{{"id":"rpc2","ok":true,"result":{{"runId":"run_ok_b"}}}}'
    ;;
  automations:runs)
    printf '{{"id":"rpc3","ok":true,"result":{{"runs":[{{"id":"run_ok_b","status":"dispatched","chatSessionId":"chat_ok_b"}}]}} }}'
    ;;
  automations:remove)
    printf '%s\n' "$5" >> '{rm_log}'
    printf '{{"id":"rpc4","ok":true,"result":{{"removed":true}}}}'
    ;;
esac"#,
                seq = seq_file.display(),
                hang_mode = hang_mode.display(),
                run_entered = run_entered.display(),
                rm_log = rm_log.display(),
            ),
        );

        let bin = env!("CARGO_BIN_EXE_agents-sync-probe");
        let mut req = env.req(1);
        req.orca_bin = fake_orca.to_string_lossy().to_string();
        assert_eq!(run_probe(bin, "startup-sync", &req)["ok"], true);

        // Edit repo-a and launch detached probe; SIGKILL once `automations run` is entered.
        fs::write(repo_a.join("AGENTS.md"), "A2\n").expect("a2");
        let mut cmd = Command::new(bin);
        cmd.arg("sync-now")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = cmd.spawn().expect("spawn detached probe");
        let pgid = child.id() as i32;
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(serde_json::to_string(&req).expect("json").as_bytes())
            .expect("write");

        for _ in 0..120 {
            if run_entered.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            run_entered.exists(),
            "{tag}: fake orca must have entered automations run"
        );
        // SAFETY: Killing test-owned child process group to simulate crash/disable mid-run.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
        let _ = child.wait();

        // Protection marker MUST already be on disk BEFORE `automations run` was invoked!
        let marker_a = env.state.join("automation_cleanup/auto_crash_1.json");
        assert!(
            marker_a.exists(),
            "{tag}: write-ahead protection marker must exist after SIGKILL mid-run"
        );
        let m_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&marker_a).expect("m")).expect("j");
        assert_eq!(m_json["stage"], "run_outcome_unknown");

        // Now turn off hang mode, optionally disable repo-a, and edit repo-b to trigger Step 0 sweep.
        fs::remove_file(&hang_mode).expect("rm hang flag");
        if disable_unit_a {
            write_cfg(false);
        }
        fs::write(repo_b.join("AGENTS.md"), "B2\n").expect("b2");

        let resp_b = run_probe(bin, "sync-now", &req);
        assert_eq!(
            resp_b["dispatchedCount"], 1,
            "{tag}: repo-b must dispatch cleanly: {resp_b}"
        );
        let removed: Vec<String> = fs::read_to_string(&rm_log)
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect();
        assert!(
            !removed.iter().any(|id| id == "auto_crash_1"),
            "{tag}: Step 0 MUST NOT remove auto_crash_1 while referenced! removed={removed:?}"
        );
        assert!(
            marker_a.exists(),
            "{tag}: auto_crash_1 marker must remain preserved"
        );
        if disable_unit_a {
            assert!(
                env.state.join("pending/repo-a.json").exists(),
                "disabled repo-a pending must still exist as InFlight"
            );
        } else {
            // Once repo-a is resolved manually (cleared), corrupt repo json STILL blocks cleanup (fail-closed).
            fs::remove_file(env.state.join("repos/a.json")).expect("clear a state");
            let corrupt_repo = env.state.join("repos/corrupt.json");
            fs::write(&corrupt_repo, "{bad json").expect("w corrupt");
            fs::write(repo_b.join("AGENTS.md"), "B3\n").expect("b3");
            assert_eq!(run_probe(bin, "sync-now", &req)["dispatchedCount"], 1);
            assert!(
                marker_a.exists(),
                "corrupt repos/*.json must fail-closed and retain auto_crash_1"
            );

            // Remove corrupt file -> next dispatch Step 0 verifies settled runs & cleans auto_crash_1.
            fs::remove_file(&corrupt_repo).expect("rm corrupt");
            fs::write(repo_b.join("AGENTS.md"), "B4\n").expect("b4");
            assert_eq!(run_probe(bin, "sync-now", &req)["dispatchedCount"], 1);
            assert!(
                !marker_a.exists(),
                "after resolution & clean state, Step 0 must clean auto_crash_1"
            );
            let removed_after = fs::read_to_string(&rm_log).unwrap_or_default();
            assert!(
                removed_after.lines().any(|id| id == "auto_crash_1"),
                "auto_crash_1 must be removed after resolution: {removed_after}"
            );
        }
    }
}

#[test]
fn pr2_group4_write_ahead_marker_failure_forbids_automations_run() {
    let _cli_guard = ORCA_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = DispatchEnv::new("pr2-g4");
    let handoffs = env.state.join("handoffs");
    fs::create_dir_all(&handoffs).expect("mkdir handoffs");
    let cleanup_dir = env.state.join("automation_cleanup");
    fs::create_dir_all(&cleanup_dir).expect("mkdir cleanup");
    fs::set_permissions(&cleanup_dir, fs::Permissions::from_mode(0o500)).expect("chmod 500");

    let body = handoffs.join("h-wfail.md");
    fs::write(&body, "payload\n").expect("w body");
    let run_count_file = env.root.join("run_calls.log");
    let rm_log = env.root.join("rm_calls.log");
    let fake_orca = write_fake_automation_orca(
        &env,
        "orca-wfail.sh",
        &format!(
            r#"case "$1:$2" in
  automations:create)
    printf '{{"id":"rpc1","ok":true,"result":{{"automation":{{"id":"auto_wfail_1"}}}}}}'
    ;;
  automations:run)
    printf 'RUN_CALLED\n' >> '{}'
    printf '{{"id":"rpc2","ok":true,"result":{{"runId":"run_should_never_happen"}}}}'
    ;;
  automations:remove)
    printf '%s\n' "$5" >> '{}'
    printf '{{"id":"rpc4","ok":true,"result":{{"removed":true}}}}'
    ;;
esac"#,
            run_count_file.display(),
            rm_log.display()
        ),
    );

    let sender = OrcaCliSender { timeout_ms: 10_000 };
    let out = sender.send(&SendRequest {
        orca_bin: &fake_orca.to_string_lossy(),
        recipient: "bot:curator",
        subject: "S",
        body_file: &body,
        handoff_id: "h-wfail",
    });

    // Restore permissions immediately so Drop can clean up even if assertions fail.
    let _ = fs::set_permissions(&cleanup_dir, fs::Permissions::from_mode(0o700));

    assert!(
        matches!(out, SendOutcome::DefiniteFailure { .. }),
        "marker write failure must return DefiniteFailure, got {out:?}"
    );
    assert!(
        !run_count_file.exists(),
        "automations run MUST NEVER be invoked when write-ahead marker fails"
    );
    let removed = fs::read_to_string(&rm_log).unwrap_or_default();
    assert!(
        removed.contains("auto_wfail_1"),
        "best-effort remove should clean up created automation: {removed}"
    );
}

#[test]
fn pr2_group5_archive_prune_25_rotations_preserves_automation_cleanup_markers() {
    let env = DispatchEnv::new("pr2-g5");
    let state_root = VerifiedDir::ensure_private_dir(&env.state).expect("state");
    let diffs = state_root
        .open_or_create_private_child("diffs")
        .expect("diffs");
    let handoffs = state_root
        .open_or_create_private_child("handoffs")
        .expect("handoffs");
    let cleanup = state_root
        .open_or_create_private_child("automation_cleanup")
        .expect("cleanup");

    for i in 0..25 {
        agents_sync_probe::path_guard::write_private_atomic(
            &diffs,
            &format!("diff-rot-{i:02}.diff"),
            b"old diff",
        )
        .expect("w diff");
        agents_sync_probe::path_guard::write_private_atomic(
            &handoffs,
            &format!("handoff-rot-{i:02}.md"),
            b"old handoff",
        )
        .expect("w handoff");
    }
    for i in 0..5 {
        agents_sync_probe::path_guard::write_private_atomic(
            &cleanup,
            &format!("auto_keep_{i:02}.json"),
            br#"{"automationId":"auto_keep","handoffId":"h","stage":"run_outcome_unknown","createdAtMs":1}"#,
        )
        .expect("w marker");
    }

    fs::create_dir_all(env.config_path.parent().expect("p")).expect("mkdir");
    fs::write(
        &env.config_path,
        serde_json::json!({ "global_group": { "enabled": false }, "repos": [] }).to_string(),
    )
    .expect("cfg");
    let dummy = MockSender::new(vec![]);
    assert!(execute_request(ProbeCommand::SyncNow, &env.req(0), &dummy).ok);

    assert!(
        !env.state.join("diffs/diff-rot-00.diff").exists(),
        "old diffs beyond 20 must be pruned"
    );
    assert!(
        !env.state.join("handoffs/handoff-rot-00.md").exists(),
        "old handoffs beyond 20 must be pruned"
    );
    for i in 0..5 {
        assert!(
            env.state
                .join(format!("automation_cleanup/auto_keep_{i:02}.json"))
                .exists(),
            "automation_cleanup marker {i} must survive archive rotation 100%"
        );
    }
}

#[test]
fn pr2_group6_grandchild_pipe_hold_secret_zero_leak_and_utf8_28k_truncation() {
    use std::time::Instant;

    let _cli_guard = ORCA_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = DispatchEnv::new("pr2-g6");
    let handoffs = env.state.join("handoffs");
    fs::create_dir_all(&handoffs).expect("mkdir handoffs");

    // 6a. Grandchild holds stdout/stderr open after child exits immediately -> bounded return.
    let body_small = handoffs.join("small.md");
    fs::write(&body_small, "small body\n").expect("w");
    let gc_pid_file = env.root.join("pipe_gc.pid");
    let pipe_hold_cli = env.write_script(
        "orca-pipe-hold.sh",
        &format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nprintf '{{\"id\":\"rpc\",\"ok\":true,\"result\":{{\"automation\":{{\"id\":\"auto_p\"}}}}}}'\nexit 0\n",
            gc_pid_file.display()
        ),
    );
    let fast_sender = OrcaCliSender { timeout_ms: 1_200 };
    let started = Instant::now();
    let out_pipe = fast_sender.send(&SendRequest {
        orca_bin: &pipe_hold_cli.to_string_lossy(),
        recipient: "bot:curator",
        subject: "PipeHold",
        body_file: &body_small,
        handoff_id: "h-pipe",
    });
    let elapsed = started.elapsed();
    if let Ok(pid_str) = fs::read_to_string(&gc_pid_file)
        && let Ok(pid) = pid_str.trim().parse::<i32>()
    {
        // SAFETY: Cleaning up test-spawned sleep child if still alive.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    assert!(
        matches!(out_pipe, SendOutcome::UnknownOutcome { .. }),
        "pipe-holding grandchild must yield UnknownOutcome, got {out_pipe:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "must not block on grandchild pipe for 30s; elapsed={elapsed:?}"
    );

    // 6b. Zero secret leakage across stderr, originalCommand, and error.message echoing --prompt.
    let body_secret = handoffs.join("secret.md");
    fs::write(&body_secret, "Sensitive SECRET_PROMPT_SENTINEL payload\n").expect("w secret");
    let leak_scripts = [
        (
            "leak-stderr.sh",
            "#!/bin/sh\nprintf 'fatal argv: %s\\n' \"$*\" >&2\nexit 1\n",
        ),
        (
            "leak-origcmd.sh",
            "#!/bin/sh\nprintf '%s' '{\"ok\":false,\"error\":{\"code\":\"E_BAD\",\"message\":\"rejected\"},\"originalCommand\":\"orca --prompt SECRET_PROMPT_SENTINEL\"}'\nexit 1\n",
        ),
        (
            "leak-errmsg.sh",
            "#!/bin/sh\nprintf '%s' '{\"ok\":false,\"error\":{\"code\":\"E_BAD\",\"message\":\"bad flag --prompt SECRET_PROMPT_SENTINEL\"}}'\nexit 1\n",
        ),
    ];
    let sender = OrcaCliSender { timeout_ms: 10_000 };
    for (name, script) in leak_scripts {
        let cli = env.write_script(name, script);
        let out = sender.send(&SendRequest {
            orca_bin: &cli.to_string_lossy(),
            recipient: "bot:curator",
            subject: "Secret",
            body_file: &body_secret,
            handoff_id: name,
        });
        let detail = match out {
            SendOutcome::DefiniteFailure { detail, .. }
            | SendOutcome::UnknownOutcome { detail, .. } => detail,
            SendOutcome::Delivered { .. } => panic!("{name}: must not succeed"),
        };
        assert!(
            !detail.contains("SECRET_PROMPT_SENTINEL"),
            "{name}: leaked prompt sentinel into detail: {detail}"
        );
        assert!(
            !detail.contains("originalCommand"),
            "{name}: leaked originalCommand into detail: {detail}"
        );
        assert!(
            detail.chars().count() <= 160,
            "{name}: detail exceeded 160 chars: {}",
            detail.chars().count()
        );
    }

    // 6c. 28 KiB multi-byte Chinese truncation closes ```diff fence & appends diff_artifact note.
    let mut big_md = String::from(
        "# AGENTS.md Sync Handoff (h-zh)\n\n- **diff_artifact**: `/tmp/state/diffs/diff-h-zh.diff`\n\n## Unified Diff\n\n```diff\n",
    );
    while big_md.len() < 34_000 {
        big_md.push_str("+中文规则同步内容测试段落零一二三四五六七八九\n");
    }
    big_md.push_str("```\n");
    let body_zh = handoffs.join("zh-big.md");
    fs::write(&body_zh, &big_md).expect("w zh");

    let captured_prompt = env.root.join("captured_prompt.txt");
    let capture_cli = write_fake_automation_orca(
        &env,
        "orca-capture.sh",
        &format!(
            r#"case "$1:$2" in
  automations:create)
    while [ "$#" -gt 0 ]; do
      if [ "$1" = "--prompt" ]; then
        printf '%s' "$2" > '{}'
        break
      fi
      shift
    done
    printf '{{"id":"rpc1","ok":true,"result":{{"automation":{{"id":"auto_zh_1"}}}}}}'
    ;;
  automations:run)
    printf '{{"id":"rpc2","ok":true,"result":{{"runId":"run_zh_1"}}}}'
    ;;
  automations:runs)
    printf '{{"id":"rpc3","ok":true,"result":{{"runs":[{{"id":"run_zh_1","status":"dispatched","chatSessionId":"chat_zh_1"}}]}} }}'
    ;;
  automations:remove)
    printf '{{"id":"rpc4","ok":true,"result":{{"removed":true}}}}'
    ;;
esac"#,
            captured_prompt.display()
        ),
    );
    let out_zh = sender.send(&SendRequest {
        orca_bin: &capture_cli.to_string_lossy(),
        recipient: "bot:curator",
        subject: "ZH",
        body_file: &body_zh,
        handoff_id: "h-zh",
    });
    assert_eq!(
        out_zh,
        SendOutcome::Delivered {
            message_id: Some("chat_zh_1".to_string())
        }
    );
    let prompt_text = fs::read_to_string(&captured_prompt).expect("read captured prompt");
    assert!(
        prompt_text.len() <= 28_672,
        "prompt must be <= 28672 bytes, got {}",
        prompt_text.len()
    );
    let fence_count = prompt_text.lines().filter(|l| l.starts_with("```")).count();
    assert_eq!(
        fence_count % 2,
        0,
        "```diff fence must be properly closed after truncation; count={fence_count}"
    );
    assert!(
        prompt_text.contains("diff_artifact"),
        "truncated prompt must guide curator to read diff_artifact"
    );
}

#[test]
fn pr2_r1_fix_a_slow_step0_cleanup_does_not_starve_primary_dispatch() {
    use std::time::Instant;

    let _cli_guard = ORCA_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = DispatchEnv::new("r1-fix-a");
    let handoffs = env.state.join("handoffs");
    let cleanup = env.state.join("automation_cleanup");
    fs::create_dir_all(&handoffs).expect("mkdir handoffs");
    fs::create_dir_all(&cleanup).expect("mkdir cleanup");
    let body = handoffs.join("h-fresh.md");
    fs::write(&body, "fresh handoff\n").expect("w body");

    // Pre-seed a stale DispatchedPendingRemove marker whose `remove` will stall for 30s.
    let stale_marker = cleanup.join("auto_stale_slow.json");
    fs::write(
        &stale_marker,
        serde_json::json!({
            "automationId": "auto_stale_slow",
            "handoffId": "as-old-s1-aaa-bbb",
            "stage": "dispatched_pending_remove",
            "runId": "run_stale_1",
            "createdAtMs": 1
        })
        .to_string(),
    )
    .expect("w stale marker");

    let fake_orca = write_fake_automation_orca(
        &env,
        "orca-slow-step0.sh",
        r#"case "$1:$2" in
  automations:create)
    printf '{"id":"rpc1","ok":true,"result":{"automation":{"id":"auto_fresh_1"}}}'
    ;;
  automations:run)
    printf '{"id":"rpc2","ok":true,"result":{"runId":"run_fresh_1"}}'
    ;;
  automations:runs)
    printf '{"id":"rpc3","ok":true,"result":{"runs":[{"id":"run_fresh_1","status":"dispatched","chatSessionId":"chat_fresh_1"}]}}'
    ;;
  automations:remove)
    if [ "$5" = "auto_stale_slow" ]; then
      exec sleep 30
    fi
    printf '{"id":"rpc4","ok":true,"result":{"removed":true}}'
    ;;
esac"#,
    );

    let sender = OrcaCliSender { timeout_ms: 4_000 };
    let started = Instant::now();
    let out = sender.send(&SendRequest {
        orca_bin: &fake_orca.to_string_lossy(),
        recipient: "bot:curator",
        subject: "Fresh",
        body_file: &body,
        handoff_id: "h-fresh-1",
    });
    let elapsed = started.elapsed();

    assert_eq!(
        out,
        SendOutcome::Delivered {
            message_id: Some("chat_fresh_1".to_string())
        }
    );
    assert!(
        elapsed < Duration::from_millis(3_500),
        "Step 0 slow remove must be capped so primary dispatch succeeds quickly; elapsed={elapsed:?}"
    );
    assert!(
        !cleanup.join("auto_fresh_1.json").exists(),
        "auto_fresh_1.json must be removed after confirmed dispatch"
    );
    assert!(
        stale_marker.exists(),
        "auto_stale_slow.json must remain for future retry after Step 0 timeout"
    );
}

#[test]
fn pr2_r1_fix_b_step1_create_deadline_before_spawn_is_retryable_definite_failure() {
    let _cli_guard = ORCA_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = DispatchEnv::new("r1-fix-b");
    let repo = env.root.join("repo-r1");
    fs::create_dir_all(&repo).expect("mkdir");
    fs::write(repo.join("AGENTS.md"), "V1\n").expect("v1");
    fs::create_dir_all(env.config_path.parent().expect("p")).expect("mkdir cfg");
    fs::write(
        &env.config_path,
        serde_json::json!({
            "global_group": { "enabled": false },
            "repos": [{
                "id": "r1",
                "repo_path": repo.to_string_lossy(),
                "enabled": true
            }]
        })
        .to_string(),
    )
    .expect("cfg");

    let dummy = MockSender::new(vec![]);
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &dummy).ok);

    fs::write(repo.join("AGENTS.md"), "V2\n").expect("v2");
    let zero_sender = OrcaCliSender { timeout_ms: 0 };
    let resp = execute_request(ProbeCommand::SyncNow, &env.req(1), &zero_sender);
    assert!(!resp.ok, "timeout_ms=0 must fail");
    assert!(
        resp.retryable,
        "pre-spawn create deadline must be retryable DefiniteFailure, not frozen_unknown: {resp:?}"
    );
    assert_eq!(resp.error_code.as_deref(), Some("orca_spawn_failed"));

    let rs: agents_sync_probe::state_store::RepoSyncState =
        serde_json::from_str(&fs::read_to_string(env.state.join("repos/r1.json")).expect("r"))
            .expect("j");
    assert!(
        rs.frozen_unknown.is_none(),
        "pre-spawn create deadline must NOT freeze unit: {rs:?}"
    );
    let pd: PendingDispatch = serde_json::from_str(
        &fs::read_to_string(env.state.join("pending/repo-r1.json")).expect("p"),
    )
    .expect("pj");
    assert_eq!(pd.status, DispatchStatus::DefiniteFailed);
}

#[test]
fn pr2_r1_fix_c_f2_four_new_delivery_error_codes_stop_at_4th_and_preserve_root_code() {
    let env = DispatchEnv::new("r1-fix-c");
    let repo = env.root.join("repo-f2");
    fs::create_dir_all(&repo).expect("mkdir");
    fs::write(repo.join("AGENTS.md"), "V1\n").expect("v1");
    fs::create_dir_all(env.config_path.parent().expect("p")).expect("mkdir cfg");
    fs::write(
        &env.config_path,
        serde_json::json!({
            "global_group": { "enabled": false },
            "repos": [{
                "id": "f2",
                "repo_path": repo.to_string_lossy(),
                "enabled": true
            }]
        })
        .to_string(),
    )
    .expect("cfg");

    let fail = || SendOutcome::DefiniteFailure {
        code: "state_write_failed",
        detail: "disk full".to_string(),
    };
    let sender = MockSender::new(vec![fail(), fail(), fail(), fail()]);
    assert!(execute_request(ProbeCommand::StartupSync, &env.req(1), &sender).ok);

    fs::write(repo.join("AGENTS.md"), "V2\n").expect("v2");
    let pending_path = env.state.join("pending/repo-f2.json");
    for attempt in 1..=4 {
        let resp = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
        assert!(!resp.ok, "attempt {attempt} must fail");
        assert_eq!(resp.error_code.as_deref(), Some("state_write_failed"));
        if attempt < 4 {
            assert!(resp.retryable, "attempt {attempt} must remain retryable");
            assert!(resp.retry_after_ms.is_some());
            let mut pd: PendingDispatch =
                serde_json::from_str(&fs::read_to_string(&pending_path).expect("r")).expect("j");
            pd.next_retry_after_ms = 0;
            fs::write(&pending_path, serde_json::to_string_pretty(&pd).expect("s")).expect("w");
        } else {
            assert!(
                !resp.retryable,
                "4th attempt must NOT trigger 5th auto retry: {resp:?}"
            );
            assert!(
                resp.retry_after_ms.is_none(),
                "4th attempt must clear retry_after_ms: {resp:?}"
            );
            assert_eq!(
                resp.error_code.as_deref(),
                Some("state_write_failed"),
                "4th attempt must preserve root cause error_code"
            );
        }
    }
}
