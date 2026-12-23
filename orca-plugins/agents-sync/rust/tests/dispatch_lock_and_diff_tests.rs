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

#[test]
fn fake_orca_cli_argv_exit_json_matrix_oversize_pipes_and_grandchild_kill() {
    let env = DispatchEnv::new("cli-matrix");
    let body_file = env.root.join("handoff.md");
    fs::write(&body_file, "hello curator\n").expect("write body");

    // 1. Verify argv + ok:true -> Delivered
    let argv_log = env.root.join("argv.log");
    let ok_cli = env.write_script(
        "orca-ok.sh",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '{{\"ok\":true,\"messageId\":\"m-42\"}}'\nexit 0\n",
            argv_log.display()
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
            message_id: Some("m-42".to_string())
        }
    );
    let argv: Vec<String> = fs::read_to_string(&argv_log)
        .expect("argv")
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(
        argv,
        vec![
            "orchestration",
            "send",
            "--to",
            "bot:curator",
            "--chat",
            "new",
            "--type",
            "handoff",
            "--subject",
            "Test Subject",
            "--body-file",
            &body_file.to_string_lossy(),
            "--json"
        ]
    );

    // 2. Exit 1 + {"ok":false} -> DefiniteFailure
    let rej_cli = env.write_script(
        "orca-rej.sh",
        "#!/bin/sh\nprintf '{\"ok\":false,\"error\":\"nope\"}'\nexit 1\n",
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
    let fast_sender = OrcaCliSender { timeout_ms: 400 };
    let out_hang = fast_sender.send(&SendRequest {
        orca_bin: &hang_cli.to_string_lossy(),
        recipient: "bot:curator",
        subject: "S",
        body_file: &body_file,
        handoff_id: "hang",
    });
    assert!(matches!(out_hang, SendOutcome::UnknownOutcome { .. }));
    // Clean up grandchild if cargo test itself wasn't process group leader.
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
    assert_eq!(fs::read_to_string(&t1).expect("t1=B"), "B\n");

    // 2. User reverts locally back to A. Repeated automatic syncs MUST keep A locally (NEVER backfill B!).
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

    // 4. Another UnknownOutcome on A -> B, then user edits C -> local immediately mirrors C, manual-sync sends A -> C merged diff!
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
    assert_eq!(
        fs::read_to_string(&t1).expect("t1 immediately mirrors C"),
        "C\n"
    );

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

    // Mark pending/global.json as SentReceipt (simulating crash right after CLI returned ok:true).
    let pending_path = env.state.join("pending/global.json");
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
        fs::read_to_string(env.state.join("snapshots/global.delivered.md")).expect("deliv"),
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

    // Leading `global` hits non-retryable `untracked_target_conflict` (no delivery failure),
    // while following `repo-r1` hits transient 0-byte `transient_empty_file`.
    fs::create_dir_all(t1.parent().expect("p")).expect("mkdir");
    fs::write(&t1, "UNTRACKED_CONFLICT\n").expect("w untracked");
    fs::write(repo1.join("AGENTS.md"), "").expect("truncate repo");

    let resp = execute_request(ProbeCommand::SyncNow, &env.req(1), &sender);
    assert!(!resp.ok);
    assert_eq!(
        resp.error_code.as_deref(),
        Some("untracked_target_conflict")
    );
    assert!(
        resp.retryable,
        "later unit transient_empty_file must keep response retryable: {resp:?}"
    );
}
