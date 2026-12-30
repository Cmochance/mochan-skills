//! Unit tests for `decode_procargs2_bytes` and `assemble_samples` (cross-platform).

use super::{RawProcInfo, assemble_samples, decode_procargs2_bytes};
use crate::model::ObservationStatus;

const TEST_SID: &str = "11111111-2222-3333-4444-555555555555";

fn build_procargs2(
    argc: i32,
    exe: &[u8],
    nuls_after_exe: usize,
    args: &[&[u8]],
    env: &[&[u8]],
) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&argc.to_ne_bytes());
    b.extend_from_slice(exe);
    b.resize(b.len() + nuls_after_exe.max(1), 0);
    for a in args {
        b.extend_from_slice(a);
        b.push(0);
    }
    for e in env {
        b.extend_from_slice(e);
        b.push(0);
    }
    b
}

fn raw_proc(
    pid: u32,
    ppid: u32,
    start_us: u64,
    exe: &str,
    argv: &[&str],
    sid: Option<&str>,
) -> RawProcInfo {
    RawProcInfo {
        pid,
        ppid,
        start_time_us: start_us,
        exe_path: exe.to_string(),
        argv: argv.iter().map(|s| (*s).to_string()).collect(),
        session_env_id: sid.map(str::to_string),
        cpu_total_ns: 1_000,
        cwd_path: None,
        writable_files: Vec::new(),
        open_lock_paths: Vec::new(),
    }
}

#[test]
fn decode_procargs2_rejects_positional_session_id_arg() {
    let arg_sid = format!("ORCA_AGENT_SESSION_ID={TEST_SID}");
    let buf3 = build_procargs2(
        3,
        b"/usr/bin/python3",
        2,
        &[b"python3", b"run.py", arg_sid.as_bytes()],
        &[b"PATH=/usr/bin", b"HOME=/Users/test"],
    );
    let (exe3, argv3, sid3) = decode_procargs2_bytes(&buf3);
    assert_eq!(exe3, "/usr/bin/python3");
    assert_eq!(argv3, vec!["python3", "run.py"]);
    assert_eq!(sid3, None);

    let buf2 = build_procargs2(
        2,
        b"/usr/bin/python3",
        2,
        &[b"python3", arg_sid.as_bytes()],
        &[b"PATH=/usr/bin"],
    );
    let (_, argv2, sid2) = decode_procargs2_bytes(&buf2);
    assert_eq!(argv2, vec!["python3", arg_sid.as_str()]);
    assert_eq!(sid2, None);

    let buf_env = build_procargs2(
        3,
        b"/usr/bin/env",
        1,
        &[b"env", b"PATH=/usr/bin", arg_sid.as_bytes()],
        &[],
    );
    let (_, _, sid_env) = decode_procargs2_bytes(&buf_env);
    assert_eq!(sid_env, None);
}

#[test]
fn decode_procargs2_handles_zero_argc_and_unterminated_tail() {
    let (exe_short, argv_short, sid_short) = decode_procargs2_bytes(&[0, 1]);
    assert!(exe_short.is_empty() && argv_short.is_empty() && sid_short.is_none());

    let buf0 = build_procargs2(
        0,
        b"/usr/local/bin/agy",
        1,
        &[],
        &[format!("ORCA_AGENT_SESSION_ID={TEST_SID}").as_bytes()],
    );
    let (exe0, argv0, sid0) = decode_procargs2_bytes(&buf0);
    assert_eq!(exe0, "/usr/local/bin/agy");
    assert!(argv0.is_empty());
    assert_eq!(sid0.as_deref(), Some(TEST_SID));

    let mut trunc = Vec::new();
    trunc.extend_from_slice(&2i32.to_ne_bytes());
    trunc.extend_from_slice(b"/bin/echo\0echo\0hello_no_nul");
    let (exe_t, argv_t, sid_t) = decode_procargs2_bytes(&trunc);
    assert_eq!(exe_t, "/bin/echo");
    assert_eq!(argv_t, vec!["echo", "hello_no_nul"]);
    assert_eq!(sid_t, None);
}

#[test]
fn decode_procargs2_strips_eaten_env_and_recovers_compressed_title() {
    let env_sid = format!("ORCA_AGENT_SESSION_ID={TEST_SID}");
    // Empty argv[0] causes NUL-padding skip to shift argc=2 by one slot, eating PATH=... from envp
    // while real envp still holds ORCA_AGENT_SESSION_ID -> sid extracted and PATH=... stripped.
    let mut eaten = Vec::new();
    eaten.extend_from_slice(&2i32.to_ne_bytes());
    eaten.extend_from_slice(b"/usr/local/bin/codex\0\0\0status\0PATH=/usr/bin\0");
    eaten.extend_from_slice(env_sid.as_bytes());
    eaten.push(0);
    let (_, argv_e, sid_e) = decode_procargs2_bytes(&eaten);
    assert_eq!(sid_e.as_deref(), Some(TEST_SID));
    assert_eq!(argv_e, vec!["status"]);

    // Normal argv[0] + swallowed PATH=... when real envp has sid -> PATH=... stripped.
    let eaten2 = build_procargs2(
        2,
        b"/usr/local/bin/codex",
        2,
        &[b"codex", b"PATH=/usr/bin"],
        &[env_sid.as_bytes()],
    );
    let (_, argv_e2, sid_e2) = decode_procargs2_bytes(&eaten2);
    assert_eq!(sid_e2.as_deref(), Some(TEST_SID));
    assert_eq!(argv_e2, vec!["codex"]);

    // Space-padded compressed title where argc=3 spills into envp (PATH + ORCA_AGENT_SESSION_ID).
    let compressed = build_procargs2(
        3,
        b"/usr/local/bin/codex",
        2,
        &[b"codex-custom   ", b"PATH=/usr/bin", env_sid.as_bytes()],
        &[],
    );
    let (_, argv_c, sid_c) = decode_procargs2_bytes(&compressed);
    assert_eq!(sid_c.as_deref(), Some(TEST_SID));
    assert_eq!(argv_c, vec!["codex-custom   "]);
}

#[test]
fn assemble_samples_excludes_host_helpers_and_promotes_orca_biz() {
    let procs = vec![
        raw_proc(10, 1, 100, "/opt/agy", &["agy"], Some(TEST_SID)),
        raw_proc(
            11,
            10,
            110,
            "/opt/orca-provider-exec",
            &["orca-provider-exec"],
            None,
        ),
        raw_proc(
            12,
            10,
            120,
            "/opt/language_server_macos_arm",
            &["language_server_macos_arm"],
            None,
        ),
    ];
    let s = assemble_samples(&procs, &[TEST_SID.to_string()], 1000);
    let sample = &s[TEST_SID];
    assert_eq!(sample.status, ObservationStatus::Complete);
    assert!(sample.leaf_procs.is_empty());

    let codex_procs = vec![
        raw_proc(20, 1, 100, "/opt/codex", &["codex"], Some(TEST_SID)),
        raw_proc(
            21,
            20,
            110,
            "/opt/codex-code-mode-host",
            &["codex-code-mode-host"],
            None,
        ),
    ];
    let sc = assemble_samples(&codex_procs, &[TEST_SID.to_string()], 1000);
    assert!(sc[TEST_SID].leaf_procs.is_empty());

    let orca_biz = vec![
        raw_proc(30, 1, 100, "/opt/agy", &["agy"], Some(TEST_SID)),
        raw_proc(31, 30, 110, "/bin/zsh", &["zsh"], None),
        raw_proc(
            32,
            31,
            120,
            "/usr/local/bin/orca",
            &["orca", "agent", "list"],
            None,
        ),
    ];
    let so = assemble_samples(&orca_biz, &[TEST_SID.to_string()], 1000);
    assert_eq!(so[TEST_SID].leaf_procs.len(), 1);
    assert_eq!(so[TEST_SID].leaf_procs[0].command_summary, "orca agent");
    assert!(!so[TEST_SID].leaf_procs[0].is_external_wait_grace);
}

#[test]
fn assemble_samples_inherits_ancestor_grace_and_guards_ppid_cycles() {
    let procs = vec![
        raw_proc(40, 1, 100, "/opt/agy", &["agy"], Some(TEST_SID)),
        raw_proc(
            41,
            40,
            110,
            "/opt/ar-route",
            &["ar-route", "web-review"],
            None,
        ),
        raw_proc(
            42,
            41,
            120,
            "/usr/bin/curl",
            &["curl", "https://example.com"],
            None,
        ),
        raw_proc(43, 40, 130, "/opt/e2b-rust", &["e2b-rust", "status"], None),
        raw_proc(44, 40, 140, "/opt/e2b-rust", &["e2b-rust", "test"], None),
    ];
    let s = assemble_samples(&procs, &[TEST_SID.to_string()], 1000);
    let leaves = &s[TEST_SID].leaf_procs;
    assert_eq!(leaves.len(), 3);
    assert_eq!(leaves[0].command_summary, "curl");
    assert!(leaves[0].is_external_wait_grace);
    assert_eq!(leaves[1].command_summary, "e2b-rust status");
    assert!(!leaves[1].is_external_wait_grace);
    assert_eq!(leaves[2].command_summary, "e2b-rust test");
    assert!(leaves[2].is_external_wait_grace);

    // Cycle in ppid between 51 and 52 must terminate without hanging.
    let cyclic = vec![
        raw_proc(
            51,
            52,
            100,
            "/usr/bin/cargo",
            &["cargo", "test"],
            Some(TEST_SID),
        ),
        raw_proc(
            52,
            51,
            100,
            "/usr/bin/cargo",
            &["cargo", "test"],
            Some(TEST_SID),
        ),
    ];
    let sc = assemble_samples(&cyclic, &[TEST_SID.to_string()], 1000);
    assert_eq!(sc[TEST_SID].status, ObservationStatus::Complete);
}
