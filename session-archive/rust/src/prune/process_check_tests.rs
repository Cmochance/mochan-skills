use super::*;

#[test]
fn bounded_drain_handles_exact_plus1_and_large_without_sigpipe_and_marks_unknown() {
    let cap = 1024usize;
    for (count, expect_trunc) in [(cap, false), (cap + 1, true), (cap * 64, true)] {
        let cmd = format!("head -c {count} /dev/zero | tr '\\0' 'a'");
        let out = run_command_bounded_with_limits(
            "/bin/sh",
            &["-c", &cmd],
            Duration::from_secs(4),
            cap,
            1024,
        )
        .expect("bounded command runs cleanly");
        assert_eq!(out.code, Some(0), "child must exit 0 without SIGPIPE");
        assert_eq!(out.truncated, expect_trunc);
        if expect_trunc {
            assert!(matches!(
                check_lsof_output(&out, 0, "test"),
                UsageStatus::Unknown(_)
            ));
            assert!(matches!(
                check_ps_output(&out, 0, "/nonexistent", &[]),
                UsageStatus::Unknown(_)
            ));
        }
    }
}

#[test]
fn bounded_command_enforces_timeout_on_infinite_output() {
    let err = run_command_bounded_with_limits(
        "/bin/sh",
        &["-c", "while true; do printf 'aaaaaaaaaaaa\\n'; done"],
        Duration::from_millis(250),
        512,
        512,
    )
    .err()
    .expect("infinite producer must time out");
    assert!(err.contains("timed out"));
}

#[test]
fn ps_output_empty_dir_does_not_match_unrelated_pids_and_handles_tokens_and_errors() {
    let out = CmdOutput {
        code: Some(0),
        stdout:
            "  100     1 /usr/bin/unrelated-daemon\n  200     1 /usr/bin/worker --session tok-123\n"
                .to_string(),
        stderr: String::new(),
        truncated: false,
    };
    assert_eq!(check_ps_output(&out, 999, "", &[]), UsageStatus::Free);
    assert!(matches!(
        check_ps_output(&out, 999, "", &["tok-123".to_string()]),
        UsageStatus::InUse(_)
    ));
    assert!(matches!(
        check_ps_output(&out, 999, "/usr/bin/unrelated-daemon", &[]),
        UsageStatus::InUse(_)
    ));
    let non_zero = CmdOutput {
        code: Some(1),
        stdout: String::new(),
        stderr: "ps error".to_string(),
        truncated: false,
    };
    assert!(matches!(
        check_ps_output(&non_zero, 999, "/some/dir", &[]),
        UsageStatus::Unknown(_)
    ));
    let trunc = CmdOutput {
        code: Some(0),
        stdout: "  100     1 /usr/bin/unrelated\n".to_string(),
        stderr: String::new(),
        truncated: true,
    };
    assert!(matches!(
        check_ps_output(&trunc, 999, "/some/dir", &[]),
        UsageStatus::Unknown(_)
    ));
}

#[test]
fn lsof_output_handles_exit1_free_exit1_in_use_and_truncated_unknown() {
    let free_exit1 = CmdOutput {
        code: Some(1),
        stdout: String::new(),
        stderr: String::new(),
        truncated: false,
    };
    assert_eq!(check_lsof_output(&free_exit1, 999, "db"), UsageStatus::Free);

    let in_use_exit1 = CmdOutput {
        code: Some(1),
        stdout: "p12345\nf3\nn/tmp/test.db\n".to_string(),
        stderr: "lsof: WARNING: something".to_string(),
        truncated: false,
    };
    assert!(matches!(
        check_lsof_output(&in_use_exit1, 999, "db"),
        UsageStatus::InUse(_)
    ));

    let trunc_no_pid = CmdOutput {
        code: Some(0),
        stdout: "p999\nf3\n".to_string(),
        stderr: String::new(),
        truncated: true,
    };
    assert!(matches!(
        check_lsof_output(&trunc_no_pid, 999, "db"),
        UsageStatus::Unknown(_)
    ));
}

#[test]
fn f2_launcher_chain_exempts_direct_wrappers_and_blocks_hosts_siblings_and_negatives() {
    let uuid = "11111111-2222-3333-4444-555555555555";
    let tok = vec![uuid.to_string()];

    // 1. Direct launcher chain including path with spaces -> Free
    let direct_chain = CmdOutput {
        code: Some(0),
        stdout: format!(
            "  100     1 -zsh\n  200   100 /bin/zsh -lc \"session-archive restore agy-cli:{uuid} --in-place | jq .\"\n  300   200 node /Users/Alice Smith/proj/cli/shims/session-archive.mjs restore agy-cli:{uuid} --in-place\n  400   300 /Users/Alice Smith/bin/session-archive restore agy-cli:{uuid} --in-place\n"
        ),
        stderr: String::new(),
        truncated: false,
    };
    assert_eq!(
        check_ps_output(&direct_chain, 400, "/tmp/target", &tok),
        UsageStatus::Free
    );

    // 2. Live host `agy --resume <uuid>` above wrapper chain -> stops at agy -> InUse
    let live_agy_host = CmdOutput {
        code: Some(0),
        stdout: format!(
            "  100     1 agy --resume {uuid}\n  200   100 /bin/zsh -lc \"node /usr/local/lib/session-archive.mjs restore agy-cli:{uuid} --in-place\"\n  300   200 node /usr/local/lib/session-archive.mjs restore agy-cli:{uuid} --in-place\n  400   300 /usr/local/bin/session-archive restore agy-cli:{uuid} --in-place\n"
        ),
        stderr: String::new(),
        truncated: false,
    };
    assert!(matches!(
        check_ps_output(&live_agy_host, 400, "/tmp/target", &tok),
        UsageStatus::InUse(_)
    ));

    // 3. Live Orca `node .../orcad-server.js <hash>` above shell wrapper -> stops at orcad-server.js -> InUse
    let hash = "abcdef0123456789abcdef0123456789";
    let live_orca_host = CmdOutput {
        code: Some(0),
        stdout: format!(
            "  100     1 node /Applications/Orca.app/Contents/Resources/orcad-server.js {hash}\n  200   100 /bin/zsh -c \"session-archive restore orca:abc --in-place\"\n  300   200 /usr/local/bin/session-archive restore orca:abc --in-place\n"
        ),
        stderr: String::new(),
        truncated: false,
    };
    assert!(matches!(
        check_ps_output(
            &live_orca_host,
            300,
            "/tmp/orca-target",
            &[hash.to_string()]
        ),
        UsageStatus::InUse(_)
    ));

    // 4. Three negative ancestor cases (all carrying <uuid>) MUST return InUse
    for parent_cmd in [
        format!("sh -c \"echo session-archive {uuid}\""),
        format!("node other.js session-archive {uuid}"),
        format!("zsh -ic \"session-archive restore agy-cli:{uuid} --in-place\""),
    ] {
        let neg = CmdOutput {
            code: Some(0),
            stdout: format!(
                "  200     1 {parent_cmd}\n  300   200 /usr/local/bin/session-archive restore agy-cli:{uuid} --in-place\n"
            ),
            stderr: String::new(),
            truncated: false,
        };
        assert!(
            matches!(
                check_ps_output(&neg, 300, "/tmp/target", &tok),
                UsageStatus::InUse(_)
            ),
            "negative parent '{parent_cmd}' must NOT be exempted"
        );
    }

    // 5. Sibling background process referencing <uuid> -> InUse
    let sibling = CmdOutput {
        code: Some(0),
        stdout: format!(
            "  200     1 /bin/sh -c \"session-archive restore agy-cli:{uuid} --in-place\"\n  300   200 /usr/local/bin/session-archive restore agy-cli:{uuid} --in-place\n  500   200 /usr/bin/tail -f /tmp/{uuid}.log\n"
        ),
        stderr: String::new(),
        truncated: false,
    };
    assert!(matches!(
        check_ps_output(&sibling, 300, "/tmp/target", &tok),
        UsageStatus::InUse(_)
    ));

    // 6. ppid cycle or >6 wrapper hops safely stops without looping
    let cycle = CmdOutput {
        code: Some(0),
        stdout: format!(
            "  200   300 /bin/sh -c \"session-archive restore agy-cli:{uuid} --in-place\"\n  300   200 /bin/sh -c \"session-archive restore agy-cli:{uuid} --in-place\"\n  400   300 /usr/local/bin/session-archive restore agy-cli:{uuid} --in-place\n"
        ),
        stderr: String::new(),
        truncated: false,
    };
    assert_eq!(
        check_ps_output(&cycle, 400, "/tmp/target", &tok),
        UsageStatus::Free
    );

    let deep_hops = CmdOutput {
        code: Some(0),
        stdout: format!(
            "  101     1 /bin/sh -c \"session-archive restore agy-cli:{uuid} --in-place\"\n\
               102   101 /bin/sh -c \"session-archive restore agy-cli:{uuid} --in-place\"\n\
               103   102 /bin/sh -c \"session-archive restore agy-cli:{uuid} --in-place\"\n\
               104   103 /bin/sh -c \"session-archive restore agy-cli:{uuid} --in-place\"\n\
               105   104 /bin/sh -c \"session-archive restore agy-cli:{uuid} --in-place\"\n\
               106   105 /bin/sh -c \"session-archive restore agy-cli:{uuid} --in-place\"\n\
               107   106 /bin/sh -c \"session-archive restore agy-cli:{uuid} --in-place\"\n\
               108   107 /usr/local/bin/session-archive restore agy-cli:{uuid} --in-place\n"
        ),
        stderr: String::new(),
        truncated: false,
    };
    // 7th ancestor (pid 101) exceeds MAX_WRAPPER_ANCESTOR_HOPS=6 -> InUse!
    assert!(matches!(
        check_ps_output(&deep_hops, 108, "/tmp/target", &tok),
        UsageStatus::InUse(_)
    ));

    // 7. Malformed pid/ppid column -> fail-closed Unknown
    let malformed = CmdOutput {
        code: Some(0),
        stdout: "  100 not_a_ppid /usr/bin/foo\n".to_string(),
        stderr: String::new(),
        truncated: false,
    };
    assert!(matches!(
        check_ps_output(&malformed, 999, "/tmp/target", &tok),
        UsageStatus::Unknown(_)
    ));
}
