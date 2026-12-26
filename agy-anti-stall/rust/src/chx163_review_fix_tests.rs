use super::*;
use crate::async_gate;
use crate::transcript::ToolCallRecord;
use serde_json::json;

const SEND_CMD: &str = r#"orca orchestration send --to bot:reviewer --subject "R1""#;
const HANDOFF_TAIL: &str = "已交给审查员。";

fn payload() -> StopPayload {
    StopPayload {
        conversation_id: "conv-chx163-r1fix".to_string(),
        termination_reason: "NO_TOOL_CALL".to_string(),
        fully_idle: true,
        execution_num: 0,
        continuation_active: false,
        last_user_input: "CHX-163 R1 修复回归".to_string(),
    }
}

fn eval_turn(turn: &TurnTranscript) -> Verdict {
    decide_verdict(&payload(), Some(turn), 0, &Config::default())
}

fn resp_entry(
    step: i64,
    content: Option<&str>,
    calls: Option<Vec<ToolCallRecord>>,
) -> TranscriptEntry {
    TranscriptEntry {
        step_index: Some(step),
        step_type: Some("PLANNER_RESPONSE".to_string()),
        content: content.map(str::to_string),
        tool_calls: calls,
    }
}

fn pending_step_call() -> ToolCallRecord {
    ToolCallRecord {
        name: Some("update_steps".to_string()),
        args: Some(json!({
            "steps": [
                {"status": "done", "title": "Patch"},
                {"status": "in_progress", "title": "Await R2 review"}
            ]
        })),
    }
}

fn run_cmd_call(cmd: &str) -> ToolCallRecord {
    ToolCallRecord {
        name: Some("run_command".to_string()),
        args: Some(json!({ "CommandLine": cmd })),
    }
}

fn turn_handoff(pending: bool, cmds: &[&str], text: &str) -> TurnTranscript {
    let mut responses = Vec::new();
    let mut step = 1i64;
    if pending {
        responses.push(resp_entry(step, None, Some(vec![pending_step_call()])));
        step += 1;
    }
    for cmd in cmds {
        responses.push(resp_entry(step, None, Some(vec![run_cmd_call(cmd)])));
        step += 1;
    }
    responses.push(resp_entry(step, Some(text), None));
    TurnTranscript {
        last_user_step: Some(0),
        planner_responses: responses,
        ..TurnTranscript::default()
    }
}

fn assert_rejected_dual_path(bad_cmds: &[&str]) {
    for bad in bad_cmds {
        let chained = format!("{SEND_CMD} && {bad}");
        for (mode, cmds) in [
            ("chained", vec![chained.as_str()]),
            ("next_tool", vec![SEND_CMD, *bad]),
        ] {
            let with_pending = turn_handoff(true, &cmds, HANDOFF_TAIL);
            assert!(
                !async_gate::turn_has_active_external_handoff(&with_pending.planner_responses),
                "must reject {mode} cmd: {bad:?}"
            );
            assert!(
                matches!(
                    eval_turn(&with_pending),
                    Verdict::Continue { ref why, .. } if why == "unfinished_steps:1"
                ),
                "expected unfinished_steps:1 for {mode} cmd: {bad:?}"
            );

            let no_pending = turn_handoff(false, &cmds, HANDOFF_TAIL);
            assert_eq!(
                eval_turn(&no_pending),
                Verdict::Allow {
                    why: "normal_completion".to_string()
                },
                "expected normal_completion without pending for {mode} cmd: {bad:?}"
            );
        }
    }
}

#[test]
fn f1_unquoted_heredoc_subst_line_continuation_and_owner_binding() {
    let bad_cmds = [
        "orca linear comment add CHX-1 --body-file - <<EOF\n$(cargo test)\nEOF",
        "orca linear comment add CHX-1 --body-file - <<-EOF\n\t$(cargo test)\n\tEOF",
        "orca linear comment add CHX-1 --body-file - <<EOF\n`cargo test`\nEOF",
        "orca linear comment add CHX-1 --body-file - <<EOF\n'$(cargo test)'\nEOF",
        "orca linear comment add CHX-1 --body-file - <<EOF\n$\\\n(pwd)\nEOF",
        "orca linear comment add CHX-1 --body-file - <<EOF\nX\\\nEOF\n$(pwd)\nEOF",
        "orca linear comment add CHX-1 --body-file - <<EOF\nEOF\\\n$(pwd)\nEOF",
        "<<EOF\n$(cargo test)\nEOF",
        "<<'EOF'\nhi\nEOF",
        "orca linear comment add CHX-1 --body-file - << #comment\nEOF",
    ];
    assert_rejected_dual_path(&bad_cmds);

    let ok_bookkeeping = [
        "orca linear comment add CHX-1 --body-file - <<'EOF'\n$(cargo test) and `make test`\n$\\\n(pwd)\nEOF",
        "orca linear comment add CHX-1 --body-file - <<\"EOF\"\n$(cargo test)\nEOF",
        "orca linear comment add CHX-1 --body-file - <<\\EOF\n$(cargo test)\nEOF",
        "orca linear comment add CHX-1 --body-file - <<EOF\n\\$(cargo test) and \\`make test\\`\nEOF",
        "orca linear comment add CHX-1 --body-file - <<EOF\nX\\\\\nEOF",
        "orca linear comment add CHX-1 --body-file - <<EOF\n$(echo ok)\nEOF",
    ];
    for ok in ok_bookkeeping {
        let turn = turn_handoff(true, &[SEND_CMD, ok], HANDOFF_TAIL);
        assert!(
            async_gate::turn_has_active_external_handoff(&turn.planner_responses),
            "expected valid heredoc bookkeeping: {ok:?}"
        );
        assert_eq!(
            eval_turn(&turn),
            Verdict::Allow {
                why: "external_async_handoff".to_string()
            },
            "expected external_async_handoff for {ok:?}"
        );
    }

    // Same-line owner binding: unquoted heredoc belongs to segment 0 (`send`), not segment 1 (`linear`).
    let send_owner = "orca orchestration send --to bot:reviewer --subject \"R1\" --body-file - <<EOF && orca linear comment add CHX-1 --body ok\n$(git rev-parse --short HEAD)\nEOF";
    let owner_turn = turn_handoff(true, &[send_owner], HANDOFF_TAIL);
    assert!(async_gate::turn_has_active_external_handoff(
        &owner_turn.planner_responses
    ));
    assert_eq!(
        eval_turn(&owner_turn),
        Verdict::Allow {
            why: "external_async_handoff".to_string()
        }
    );
}

#[test]
fn f2_output_and_readwrite_redirections_blackhole_and_platform_nul() {
    assert!(!async_gate::is_blackhole_redir_target_for_os("NUL", false));
    assert!(async_gate::is_blackhole_redir_target_for_os("nul", true));
    assert!(async_gate::is_blackhole_redir_target_for_os(
        "/dev/null",
        false
    ));

    let bad_cmds = [
        r#"echo "patched" > src/lib.rs"#,
        r#"printf "" >> report.txt"#,
        r#"echo x >| report.txt"#,
        r#"orca linear issue CHX-1 --json > src/fixture.json"#,
        r#"> src/lib.rs"#,
        r#"echo hi &> out.log"#,
        r#"echo hi &>> out.log"#,
        r#"echo hi >& out.log"#,
        r#"true <> state.json"#,
        r#"REPLY_ID=$(echo hi > report.txt)"#,
        r##"echo hi > "#lit""##,
    ];
    assert_rejected_dual_path(&bad_cmds);

    // Bare blackhole `>/dev/null`: chained after `send` keeps handoff active; standalone next tool fails closed.
    let chained_blackhole =
        turn_handoff(true, &[&format!("{SEND_CMD} && >/dev/null")], HANDOFF_TAIL);
    assert!(async_gate::turn_has_active_external_handoff(
        &chained_blackhole.planner_responses
    ));
    assert_eq!(
        eval_turn(&chained_blackhole),
        Verdict::Allow {
            why: "external_async_handoff".to_string()
        }
    );
    let standalone_blackhole = turn_handoff(true, &[SEND_CMD, ">/dev/null"], HANDOFF_TAIL);
    assert!(!async_gate::turn_has_active_external_handoff(
        &standalone_blackhole.planner_responses
    ));
    assert!(matches!(
        eval_turn(&standalone_blackhole),
        Verdict::Continue { ref why, .. } if why == "unfinished_steps:1"
    ));

    // Platform-specific NUL handling across full turn evaluation.
    for nul_cmd in [
        "orca linear comment add CHX-1 --body ok >NUL",
        "orca linear comment add CHX-1 --body ok >>nul",
        "orca linear comment add CHX-1 --body ok <>NUL",
    ] {
        let turn = turn_handoff(true, &[SEND_CMD, nul_cmd], HANDOFF_TAIL);
        #[cfg(not(windows))]
        {
            assert!(
                !async_gate::turn_has_active_external_handoff(&turn.planner_responses),
                "Unix must reject NUL file write: {nul_cmd}"
            );
            assert!(matches!(
                eval_turn(&turn),
                Verdict::Continue { ref why, .. } if why == "unfinished_steps:1"
            ));
        }
        #[cfg(windows)]
        {
            assert!(
                async_gate::turn_has_active_external_handoff(&turn.planner_responses),
                "Windows must exempt NUL blackhole: {nul_cmd}"
            );
            assert_eq!(
                eval_turn(&turn),
                Verdict::Allow {
                    why: "external_async_handoff".to_string()
                }
            );
        }
    }

    // Cross-platform safe redirections remain valid.
    for ok in [
        "orca linear comment add CHX-1 --body ok 2>&1 >/dev/null",
        r#"orca linear comment add CHX-1 --body ok >""/dev/null"#,
        "orca linear comment add CHX-1 --body ok 2>&-",
        "REPLY_ID=$(orca linear issue CHX-1 --comments --json 2>/dev/null)",
    ] {
        let turn = turn_handoff(true, &[SEND_CMD, ok], HANDOFF_TAIL);
        assert!(
            async_gate::turn_has_active_external_handoff(&turn.planner_responses),
            "expected valid bookkeeping redir: {ok}"
        );
    }

    // `orca orchestration send` itself redirecting output remains valid.
    let send_redir = turn_handoff(
        true,
        &[r#"orca orchestration send --to bot:reviewer --subject "R1" > /tmp/send.json"#],
        HANDOFF_TAIL,
    );
    assert!(async_gate::turn_has_active_external_handoff(
        &send_redir.planner_responses
    ));
}

#[test]
fn f3_word_initial_hash_comments_prevent_spoof_and_apostrophe_breakage() {
    let spoof = turn_handoff(
        true,
        &[r#"cargo test # ; orca orchestration send --to bot:reviewer --subject "R1""#],
        HANDOFF_TAIL,
    );
    assert!(!async_gate::turn_has_active_external_handoff(
        &spoof.planner_responses
    ));

    for ok_comment in [
        "# Don't overwrite old Linear comments\norca orchestration send --to bot:reviewer --subject \"R1\"",
        "orca orchestration send --to bot:reviewer --subject \"R1\" --body \"$(# Don't panic; check ) here\necho ok)\"",
    ] {
        let turn = turn_handoff(true, &[ok_comment], HANDOFF_TAIL);
        assert!(
            async_gate::turn_has_active_external_handoff(&turn.planner_responses),
            "expected valid send with comment: {ok_comment:?}"
        );
    }

    for mid_word_ok in [
        r##"orca linear comment add CHX-1 --body "PR #71""##,
        r##"echo foo#bar"##,
        r##"echo "PR "#71"##,
    ] {
        let turn = turn_handoff(true, &[SEND_CMD, mid_word_ok], HANDOFF_TAIL);
        assert!(
            async_gate::turn_has_active_external_handoff(&turn.planner_responses),
            "mid-word # must stay literal: {mid_word_ok}"
        );
    }

    for syntax_err in [
        r##"echo hi > #comment"##,
        r##"echo hi >#foo"##,
        r##"echo "$(echo hi # no newline)""##,
    ] {
        assert!(
            async_gate::split_shell_segments(syntax_err).is_empty(),
            "expected fail-closed empty segments for {syntax_err:?}"
        );
    }
}

#[test]
fn f4_orchestration_reply_accepts_markdown_list_bodies_and_rejects_flags() {
    for valid in [
        r#"orca orchestration reply --id msg_1 --body="- **当前卡点**：受限""#,
        "orca orchestration reply --id msg_1 --body \"- **结论**：PASS\n- 详情\"",
        r#"orca orchestration reply --id msg_1 --body "---""#,
    ] {
        let segs = async_gate::split_shell_segments(valid);
        assert!(
            segs.iter()
                .any(|s| async_gate::is_verified_orca_async_send_segment(s)),
            "expected valid reply: {valid:?}, segs={segs:?}"
        );
    }

    for invalid in [
        r#"orca orchestration reply --id msg_1 --body --json"#,
        r#"orca orchestration reply --id msg_1 --body -h"#,
        r#"orca orchestration reply --id msg_1 --body --"#,
        r#"orca orchestration reply --id msg_1 --body -"#,
    ] {
        let segs = async_gate::split_shell_segments(invalid);
        assert!(
            !segs
                .iter()
                .any(|s| async_gate::is_verified_orca_async_send_segment(s)),
            "expected rejected flag-like reply body: {invalid:?}, segs={segs:?}"
        );
    }
}
