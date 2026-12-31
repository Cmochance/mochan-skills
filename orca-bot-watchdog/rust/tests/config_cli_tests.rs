//! CLI, config validation, OrcaCliRunner process-group kill & JSON fail-closed tests (Fix B, E, F, H).

mod common;

use common::temp_home;
use orca_bot_watchdog::config::{load_effective_config, parse_cli_args};
use orca_bot_watchdog::launchd::{LaunchdConfig, render_launchd_plist};
use orca_bot_watchdog::orca_cli::{
    OrcaCliRunner, OrcaClient, OrchSendReq, SendCallResult, parse_leading_handoff_envelope,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_orca-bot-watchdog")
}

fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn is_pid_alive(gpid: i32) -> bool {
    if unsafe { libc::kill(gpid, 0) } != 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    if let Ok(stat) = fs::read_to_string(format!("/proc/{gpid}/stat"))
        && let Some(rp) = stat.rfind(')')
        && let Some(st) = stat.get(rp + 2..rp + 3)
        && st == "Z"
    {
        return false;
    }
    true
}

#[test]
fn fix_b_orca_cli_runner_kills_grandchild_process_group_on_timeout_and_held_pipe() {
    let home = temp_home("fixb");
    let pid1_file = home.join("gp1.pid");
    let script1 = home.join("orca-hang.sh");
    write_exec(
        &script1,
        &format!(
            "#!/bin/sh\ntrap '' TERM\nsleep 30 &\necho $! > '{}'\nwait\n",
            pid1_file.display()
        ),
    );
    let runner1 = OrcaCliRunner {
        orca_bin: script1.to_string_lossy().to_string(),
        cmd_timeout_ms: 500,
    };
    let t0 = Instant::now();
    let err1 = runner1
        .agent_list(Instant::now() + Duration::from_secs(5))
        .unwrap_err();
    assert!(t0.elapsed() < Duration::from_millis(1_000));
    assert_eq!(err1.code, "runtime_timeout");
    let gpid1: i32 = fs::read_to_string(&pid1_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let wait1 = Instant::now();
    while is_pid_alive(gpid1) && wait1.elapsed() < Duration::from_millis(1_000) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !is_pid_alive(gpid1),
        "grandchild {gpid1} must be terminated"
    );

    let pid2_file = home.join("gp2.pid");
    let script2 = home.join("orca-pipe-hold.sh");
    write_exec(
        &script2,
        &format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nexit 0\n",
            pid2_file.display()
        ),
    );
    let runner2 = OrcaCliRunner {
        orca_bin: script2.to_string_lossy().to_string(),
        cmd_timeout_ms: 500,
    };
    let t1 = Instant::now();
    let err2 = runner2
        .agent_list(Instant::now() + Duration::from_secs(5))
        .unwrap_err();
    assert!(t1.elapsed() < Duration::from_millis(1_000));
    assert_eq!(err2.code, "runtime_timeout");
    let gpid2: i32 = fs::read_to_string(&pid2_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let wait2 = Instant::now();
    while is_pid_alive(gpid2) && wait2.elapsed() < Duration::from_millis(1_000) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !is_pid_alive(gpid2),
        "pipe-holding grandchild {gpid2} must be terminated"
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn fix_e_orca_parse_fails_closed_on_missing_arrays_and_propagates_truncated() {
    let home = temp_home("fixe");
    let bad_cli = home.join("orca-empty-obj.sh");
    write_exec(&bad_cli, "#!/bin/sh\necho '{\"ok\":true,\"result\":{}}'\n");
    let r_bad = OrcaCliRunner {
        orca_bin: bad_cli.to_string_lossy().to_string(),
        cmd_timeout_ms: 2_000,
    };
    let dl = Instant::now() + Duration::from_secs(5);
    assert_eq!(r_bad.agent_list(dl).unwrap_err().code, "schema_invalid");
    assert_eq!(r_bad.bot_list(dl).unwrap_err().code, "schema_invalid");
    assert_eq!(
        r_bad.bot_chats("developer", false, dl).unwrap_err().code,
        "schema_invalid"
    );

    let trunc_cli = home.join("orca-trunc.sh");
    write_exec(
        &trunc_cli,
        "#!/bin/sh\necho '{\"ok\":true,\"result\":{\"chats\":[],\"truncated\":true}}'\n",
    );
    let r_tr = OrcaCliRunner {
        orca_bin: trunc_cli.to_string_lossy().to_string(),
        cmd_timeout_ms: 2_000,
    };
    assert!(r_tr.bot_chats("developer", false, dl).unwrap().truncated);

    let ok_cli = home.join("orca-ok.sh");
    write_exec(
        &ok_cli,
        "#!/bin/sh\necho '{\"ok\":true,\"result\":{\"chats\":[],\"truncated\":false}}'\n",
    );
    let r_ok = OrcaCliRunner {
        orca_bin: ok_cli.to_string_lossy().to_string(),
        cmd_timeout_ms: 2_000,
    };
    let res = r_ok.bot_chats("developer", false, dl).unwrap();
    assert!(res.chats.is_empty() && !res.truncated);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn fix_f_interval_passthrough_clamp_and_strict_cli_flags() {
    let home = temp_home("fixf");
    let cli_inst = parse_cli_args(&[
        "launchd".into(),
        "install".into(),
        "--interval".into(),
        "180".into(),
        "--dry-run".into(),
        "--json".into(),
    ])
    .unwrap();
    let cfg_inst = load_effective_config(&cli_inst, &home).unwrap();
    let xml = render_launchd_plist(&LaunchdConfig::from_watchdog(&cfg_inst)).unwrap();
    assert!(xml.contains("<string>--interval</string>") && xml.contains("<string>180</string>"));

    let cli_run = parse_cli_args(&["run".into(), "--interval".into(), "180".into()]).unwrap();
    let cfg_run = load_effective_config(&cli_run, &home).unwrap();
    assert_eq!(cfg_run.thresholds.max_sample_gap_ms, 390_000);

    // poll_interval_secs = 600 auto-clamps to 900_000, explicit 950_000 still fails.
    let cfg_600 = home.join("cfg600.json");
    fs::write(&cfg_600, r#"{"poll_interval_secs":600}"#).unwrap();
    let cli_600 = parse_cli_args(&[
        "run".into(),
        "--config".into(),
        cfg_600.to_string_lossy().into(),
    ])
    .unwrap();
    assert_eq!(
        load_effective_config(&cli_600, &home)
            .unwrap()
            .thresholds
            .max_sample_gap_ms,
        900_000
    );

    let cfg_bad_gap = home.join("cfg-bad-gap.json");
    fs::write(
        &cfg_bad_gap,
        r#"{"poll_interval_secs":600,"max_sample_gap_ms":950000}"#,
    )
    .unwrap();
    let cli_bad_gap = parse_cli_args(&[
        "run".into(),
        "--config".into(),
        cfg_bad_gap.to_string_lossy().into(),
    ])
    .unwrap();
    assert!(load_effective_config(&cli_bad_gap, &home).is_err());

    // Strict CLI flag rejections + zero echo of secret unknown flags.
    for bad_args in [
        vec!["run", "--config", "--json"],
        vec!["run", "--json", "--json"],
        vec!["launchd", "install", "--force-poll"],
        vec!["status", "--dry-run"],
        vec!["run", "--secret=sk-123"],
    ] {
        let out = Command::new(bin_path())
            .args(&bad_args)
            .env("HOME", &home)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {bad_args:?}"
        );
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !combined.contains("sk-123"),
            "must not echo unknown flag: {combined}"
        );
    }

    // launchd status respects --json vs plain text.
    let plain = Command::new(bin_path())
        .args(["launchd", "status"])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(plain.status.code(), Some(0));
    let plain_out = String::from_utf8_lossy(&plain.stdout);
    assert!(plain_out.contains("action=status"));
    assert!(serde_json::from_str::<serde_json::Value>(&plain_out).is_err());

    let json_out = Command::new(bin_path())
        .args(["launchd", "status", "--json"])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(0));
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["action"], "status");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn fix_h_config_path_hardening_and_insecure_state_dir_exit_codes() {
    let home = temp_home("fixh-cfg");
    let outside = home
        .parent()
        .unwrap()
        .join(format!("obw-out-{}", std::process::id()));
    let _ = fs::create_dir_all(&outside);
    let sym_escape = home.join("escape-root");
    let _ = fs::remove_file(&sym_escape);
    std::os::unix::fs::symlink(&outside, &sym_escape).unwrap();
    let dangling = home.join("dangling-root");
    std::os::unix::fs::symlink("/nonexistent/obw-dangling", &dangling).unwrap();

    for (idx, body) in [
        format!(
            r#"{{"trusted_workspace_roots":["{}"]}}"#,
            sym_escape.display()
        ),
        format!(
            r#"{{"trusted_workspace_roots":["{}"]}}"#,
            dangling.display()
        ),
        r#"{"trusted_workspace_roots":["~"]}"#.to_string(),
        format!(
            r#"{{"trusted_workspace_roots":["{}/a/./b"]}}"#,
            home.display()
        ),
        format!(
            r#"{{"trusted_workspace_roots":["{}/a//b"]}}"#,
            home.display()
        ),
        format!(r#"{{"plist_path":"{}/evil.plist"}}"#, outside.display()),
    ]
    .iter()
    .enumerate()
    {
        let f = home.join(format!("bad-{idx}.json"));
        fs::write(&f, body).unwrap();
        let cli = parse_cli_args(&[
            "status".into(),
            "--config".into(),
            f.to_string_lossy().into(),
        ])
        .unwrap();
        assert!(
            load_effective_config(&cli, &home).is_err(),
            "expected config rejection for case {idx}: {body}"
        );
    }

    // 0777 state_dir -> status & run --dry-run exit 3, doctor exit 4.
    let bad_state = home.join("world-state");
    fs::create_dir_all(&bad_state).unwrap();
    fs::set_permissions(&bad_state, fs::Permissions::from_mode(0o777)).unwrap();
    let st_out = Command::new(bin_path())
        .args([
            "status",
            "--state-dir",
            &bad_state.to_string_lossy(),
            "--json",
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(st_out.status.code(), Some(3));
    let dry_out = Command::new(bin_path())
        .args([
            "run",
            "--dry-run",
            "--state-dir",
            &bad_state.to_string_lossy(),
            "--json",
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(dry_out.status.code(), Some(3));
    let doc_out = Command::new(bin_path())
        .args([
            "doctor",
            "--state-dir",
            &bad_state.to_string_lossy(),
            "--json",
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(doc_out.status.code(), Some(4));

    let _ = fs::remove_dir_all(&outside);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn live_orcad_handoff_type_and_sender_not_assignee_fallback() {
    let home = temp_home("live-orcad-handoff");
    let bf = home.join("alert.md");
    fs::write(&bf, "body").unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let req = OrchSendReq {
        recipient: "orca_session_id:3460aadf-e16b-42ec-a794-2456dc39b13d",
        subject: "subj",
        body_file: &bf,
        body_text: "body",
        retry_request_id: "11111111-2222-4333-8444-555555555555",
    };

    // 1) Main channel uses --from orca:background-tasks and --type handoff (never escalation).
    let args_file = home.join("args.txt");
    let ok_cli = home.join("orca-handoff-ok.sh");
    write_exec(
        &ok_cli,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\necho '{{\"ok\":true,\"result\":{{\"messageId\":\"msg_live_ok\"}}}}'\n",
            args_file.display()
        ),
    );
    let r_ok = OrcaCliRunner {
        orca_bin: ok_cli.to_string_lossy().to_string(),
        cmd_timeout_ms: 2_000,
    };
    assert_eq!(
        r_ok.orchestration_send(&req, dl),
        SendCallResult::Delivered {
            receipt_id: Some("msg_live_ok".to_string()),
        }
    );
    let recorded = fs::read_to_string(&args_file).unwrap();
    assert!(
        recorded.contains("--from\norca:background-tasks\n"),
        "missing expected --from in args:\n{recorded}"
    );
    assert!(
        recorded.contains("--type\nhandoff\n"),
        "missing expected --type handoff in args:\n{recorded}"
    );
    assert!(
        !recorded.contains("escalation"),
        "unexpected escalation in args:\n{recorded}"
    );

    // 2) sender_not_assignee maps to CompatibilityFallback.
    let sna_cli = home.join("orca-sender-not-assignee.sh");
    write_exec(
        &sna_cli,
        "#!/bin/sh\necho '{\"ok\":false,\"error\":{\"code\":\"sender_not_assignee\",\"message\":\"No active Dispatch belongs to this message sender.\"}}'\nexit 1\n",
    );
    let r_sna = OrcaCliRunner {
        orca_bin: sna_cli.to_string_lossy().to_string(),
        cmd_timeout_ms: 2_000,
    };
    match r_sna.orchestration_send(&req, dl) {
        SendCallResult::CompatibilityFallback { code, .. } => {
            assert_eq!(code, "sender_not_assignee");
        }
        other => panic!("expected CompatibilityFallback for sender_not_assignee, got {other:?}"),
    }

    // 3) consumer_fenced remains TerminalRejected (never downgraded to CompatibilityFallback).
    let fenced_cli = home.join("orca-consumer-fenced.sh");
    write_exec(
        &fenced_cli,
        "#!/bin/sh\necho '{\"ok\":false,\"error\":{\"code\":\"consumer_fenced\",\"message\":\"Session cannot impersonate background sender.\"}}'\nexit 1\n",
    );
    let r_fenced = OrcaCliRunner {
        orca_bin: fenced_cli.to_string_lossy().to_string(),
        cmd_timeout_ms: 2_000,
    };
    match r_fenced.orchestration_send(&req, dl) {
        SendCallResult::TerminalRejected { code, .. } => {
            assert_eq!(code, "consumer_fenced");
        }
        other => panic!("expected TerminalRejected for consumer_fenced, got {other:?}"),
    }

    // 4) Background one-way handoff header never triggers self-recursive tracking, even with an embedded envelope.
    let bg_last_asked = "──── From: ORCA:BACKGROUND-TASKS (orca:background-tasks) (handoff) ────\n\
Subject: [orca-bot-watchdog] developer (疑似掉线)\n\
──── From: ORCA_SESSION_ID:3460AADF-E16B-42EC-A794-2456DC39B13D (orca_session_id:3460aadf-e16b-42ec-a794-2456dc39b13d) (handoff) ────\n";
    assert_eq!(
        parse_leading_handoff_envelope(bg_last_asked, "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"),
        None
    );

    let _ = fs::remove_dir_all(&home);
}
