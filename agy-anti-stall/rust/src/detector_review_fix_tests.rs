use super::*;
use crate::async_gate;
use crate::transcript::ToolCallRecord;
use serde_json::json;

fn payload(reason: &str, idle: bool, exec_num: usize) -> StopPayload {
    StopPayload {
        conversation_id: "conv-fix-r1".to_string(),
        termination_reason: reason.to_string(),
        fully_idle: idle,
        execution_num: exec_num,
        continuation_active: exec_num > 0,
        last_user_input: "审查修复".to_string(),
    }
}

fn eval_turn(turn: &TurnTranscript) -> Verdict {
    decide_verdict(
        &payload("NO_TOOL_CALL", true, 0),
        Some(turn),
        0,
        &Config::default(),
    )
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
                {"status": "done", "title": "Draft fix"},
                {"status": "pending", "title": "Wait for review"}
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

fn turn_with_text(text: &str) -> TurnTranscript {
    TurnTranscript {
        last_user_step: Some(0),
        planner_responses: vec![resp_entry(1, Some(text), None)],
        ..TurnTranscript::default()
    }
}

fn turn_with_pending_and_text(text: &str) -> TurnTranscript {
    TurnTranscript {
        last_user_step: Some(0),
        planner_responses: vec![
            resp_entry(1, None, Some(vec![pending_step_call()])),
            resp_entry(2, Some(text), None),
        ],
        ..TurnTranscript::default()
    }
}

fn turn_with_handoff_and_text(cmd: &str, text: &str) -> TurnTranscript {
    TurnTranscript {
        last_user_step: Some(0),
        planner_responses: vec![
            resp_entry(1, None, Some(vec![run_cmd_call(cmd)])),
            resp_entry(2, Some(text), None),
        ],
        ..TurnTranscript::default()
    }
}

fn turn_with_pending_handoff_and_text(cmd: &str, text: &str) -> TurnTranscript {
    TurnTranscript {
        last_user_step: Some(0),
        planner_responses: vec![
            resp_entry(1, None, Some(vec![pending_step_call()])),
            resp_entry(2, None, Some(vec![run_cmd_call(cmd)])),
            resp_entry(3, Some(text), None),
        ],
        ..TurnTranscript::default()
    }
}

#[test]
fn new_review_fix_regexes_compile() {
    assert!(async_gate::SELF_PRECONDITION_RE.is_some());
    assert!(async_gate::LIST_FIRST_PERSON_WE_RE.is_some());
    assert!(async_gate::DEFECT_OBJECT_PREFIX_RE.is_some());
    assert!(async_gate::DEFECT_OBJECT_SUFFIX_RE.is_some());
}

#[test]
fn f1_human_confirmation_conditionals_self_preconditions_and_list_we_will() {
    for msg in [
        "请先确认是否保留旧配置，确认后，我再修改代码。",
        "勾选完 Chrome 菜单开关后回复我一声，我再跑一遍测试。",
        "等你确认后，我再执行迁移。",
        "Please confirm the migration plan; once you confirm, I will run the migration.",
        "Awaiting your approval. Once approved, I'll update config.rs.",
        "以下两个方案供主人拍板：\n1. 方案 A：最小补丁\n2. 方案 B：继续重构配置模块",
    ] {
        assert!(
            !async_gate::has_trailing_immediate_self_action(msg, &[]),
            "expected no trailing self-action for {msg:?}"
        );
        for turn in [turn_with_text(msg), turn_with_pending_and_text(msg)] {
            assert_eq!(
                eval_turn(&turn),
                Verdict::Allow {
                    why: "waiting_for_human".to_string()
                },
                "expected waiting_for_human for {msg:?}"
            );
        }
    }

    let send_arch = r#"orca orchestration send --to bot:architect --subject "Wave 1""#;
    let list_handoff = "已将调研派发给 bot:architect：\n- 继续排查历史边缘用例";
    assert!(!async_gate::has_trailing_immediate_self_action(
        list_handoff,
        &[]
    ));
    assert_eq!(
        eval_turn(&turn_with_pending_handoff_and_text(send_arch, list_handoff)),
        Verdict::Allow {
            why: "external_async_handoff".to_string()
        }
    );

    for msg in [
        "他已回复我，接下来我先读取配置。",
        "等待 reviewer 回传。等我检查完配置后，我再运行测试。",
        "等待 reviewer 回传。我确认配置无误后，我再跑一遍单测。",
        "Waiting for bot:reviewer; after I finish reading config.rs, I will run tests.",
        "已将调研派发给 bot:architect。\n- 接下来我先检查配置",
        "已将调研派发给 bot:architect。\n- 我先检查日志。现在开始运行单测",
    ] {
        assert!(
            async_gate::has_trailing_immediate_self_action(msg, &[]),
            "expected trailing self-action for {msg:?}"
        );
        for turn in [turn_with_text(msg), turn_with_pending_and_text(msg)] {
            assert!(
                matches!(eval_turn(&turn), Verdict::Continue { .. }),
                "expected Continue for {msg:?}"
            );
        }
    }

    let list_we_will = "已将调研派发给 bot:architect：\n- We will run tests.";
    assert!(async_gate::has_trailing_immediate_self_action(
        list_we_will,
        &[]
    ));
    assert!(matches!(
        eval_turn(&turn_with_pending_handoff_and_text(send_arch, list_we_will)),
        Verdict::Continue { ref why, .. } if why == "unfinished_steps:1"
    ));
    assert_eq!(
        eval_turn(&turn_with_handoff_and_text(send_arch, list_we_will)),
        Verdict::Continue {
            why: "trailing_action_after_wait_or_handoff".to_string(),
            reason: DEFAULT_CONTINUE_REASON.to_string(),
        }
    );
}

#[test]
fn f2_shell_segmenter_redirections_heredocs_and_bounded_cmd_subst() {
    let valid_cmds = [
        r#"orca orchestration send --to bot:reviewer --subject "R1" --body-file /tmp/a.md 2>&1"#,
        r#"orca orchestration send --to bot:reviewer --subject "R1" --body ok >""/dev/null && orca linear comment add CHX-162 --body ok 2>&1"#,
        "orca orchestration send --to bot:architect --subject \"Wave 1\" --body-file - <<'EOF'\nRun \"cargo test && cargo clippy\" and Don't stall.\nEOF",
        "orca orchestration send --to bot:architect --subject \"Wave 1\" --body-file - <<-'EOF'\n\tbody\n\tEOF",
        "orca orchestration send --to bot:architect --subject \"Wave 1\" --body-file - <<'EOF1' <<'EOF2'\npart1\nEOF1\npart2\nEOF2",
        "orca orchestration send --to bot:architect --subject \"Wave 1\" --body \"$(printf '%s' \"$(cat <<'EOF'\nRun \"cargo test && cargo clippy\" and Don't stall.\nEOF\n)\")\"",
        r#""C:\Program Files\Orca\orca.exe" orchestration send --to=bot:developer --subject="fix" 2>&1"#,
    ];
    for cmd in valid_cmds {
        let turn = turn_with_pending_handoff_and_text(cmd, "已交给 bot:reviewer 审查。");
        assert!(
            async_gate::turn_has_active_external_handoff(&turn.planner_responses),
            "expected active handoff for {cmd:?}"
        );
        assert_eq!(
            eval_turn(&turn),
            Verdict::Allow {
                why: "external_async_handoff".to_string()
            },
            "expected external_async_handoff for {cmd:?}"
        );
    }

    let deep_depth = async_gate::MAX_CMD_SUBST_DEPTH + 1;
    let deep_subst = format!(
        "orca orchestration send --to bot:reviewer --subject \"R1\" --body \"{}ok{}\"",
        "$(printf '%s' ".repeat(deep_depth),
        ")".repeat(deep_depth)
    );
    let fail_closed_empty_cmds = [
        r#"orca orchestration send --to bot:reviewer --subject "R1" >"""#,
        r#"orca orchestration send --to bot:reviewer --subject "R1" --body "$(cat >"")""#,
        r#"orca orchestration send --to bot:reviewer --subject "R1" 2>&"#,
        deep_subst.as_str(),
        "orca orchestration send --to bot:architect --subject \"Wave 1\" --body-file - <<'EOF'\nunterminated",
        r#"orca orchestration send --to bot:reviewer --subject "R1" --body "$(echo unterminated""#,
    ];
    for cmd in fail_closed_empty_cmds {
        assert!(
            async_gate::split_shell_segments(cmd).is_empty(),
            "expected fail-closed empty segments for {cmd:?}"
        );
    }

    let rejected_handoff_cmds = [
        r#"orca orchestration send --to bot:reviewer --subject "R1" >"""#,
        r#"orca orchestration send --to bot:reviewer --subject "R1" --body "$(cat >"")""#,
        r#"orca orchestration send --to bot:reviewer --subject "R1" 2>&"#,
        deep_subst.as_str(),
        r#"orca orchestration send --to bot:reviewer --subject "R1" --help>/dev/null"#,
        r#"orca orchestration send --to bot:reviewer --subject "R1" --type=status>/dev/null"#,
        r#"orca orchestration send --to 2>&1 --subject "R1""#,
        r#"orca orchestration send --to bot:reviewer --subject "R1" 2>&1 && cargo test"#,
        "orca orchestration send --to bot:architect --subject \"Wave 1\" --body-file - <<'EOF'\nbody\nEOF\ncargo test",
        "orca orchestration send --to bot:architect --subject \"Wave 1\" --body-file - <<'EOF' && cargo test\nbody\nEOF",
        "orca orchestration send --to bot:architect --subject \"Wave 1\" --body-file - <<'EOF'\nunterminated",
        r#"orca orchestration send --to bot:reviewer --subject "R1" --body "$(echo unterminated""#,
    ];
    for cmd in rejected_handoff_cmds {
        let turn = turn_with_pending_handoff_and_text(cmd, "已交给 bot:reviewer 审查。");
        assert!(
            !async_gate::turn_has_active_external_handoff(&turn.planner_responses),
            "expected inactive handoff for {cmd:?}"
        );
        assert!(
            matches!(
                eval_turn(&turn),
                Verdict::Continue { ref why, .. } if why == "unfinished_steps:1"
            ),
            "expected unfinished_steps:1 for {cmd:?}"
        );
    }
}

#[test]
fn f3_handoff_failure_veto_distinguishes_real_failures_code_spans_and_defect_topics() {
    let send_dev = r#"orca orchestration send --to bot:developer --subject "fix""#;
    let send_rev = r#"orca orchestration send --to bot:reviewer --subject "R2""#;

    let allowed_msgs = [
        "已将 CHX-160（修复 git var 启动失败静默放行）交由 bot:reviewer 复审，待其回传审查结果后收尾。",
        "已交给 bot:developer 修复启动失败问题。",
        "已将‘派单失败’交给 bot:developer 修复。",
        "已交给 bot:developer 修复投递失败分支。",
        "已派发给 bot:developer 实现重试逻辑：\n- 覆盖远程调用超时与 `派单失败` 分支",
        "已交给 bot:developer 核查 `` `派单失败` `` 断言。",
        "已交给 bot:developer 核查日志：\n```\n派单失败\n```",
    ];
    for msg in allowed_msgs {
        assert!(
            !async_gate::has_handoff_failure_signal(msg),
            "expected no failure signal for {msg:?}"
        );
        assert_eq!(
            eval_turn(&turn_with_pending_handoff_and_text(send_dev, msg)),
            Verdict::Allow {
                why: "external_async_handoff".to_string()
            },
            "expected external_async_handoff for {msg:?}"
        );
    }

    let blocked_5a_5b_msgs = [
        "已交给 bot:reviewer，但投递失败，等待 reviewer 恢复。",
        "已交给 bot:reviewer，但派单失败，等待 reviewer 恢复。",
        "派发给 bot:reviewer 失败，等待 reviewer 恢复。",
        "已交给 bot:developer 修复派单失败问题，但投递失败，等待 developer 恢复。",
        "尝试修复后派单失败，等待 reviewer 恢复。",
        "已交给 bot:reviewer，`未闭合反引号 但派单失败，等待 reviewer 恢复。",
    ];
    for msg in blocked_5a_5b_msgs {
        assert!(
            async_gate::has_handoff_failure_signal(msg),
            "expected failure signal for {msg:?}"
        );
        assert!(
            matches!(
                eval_turn(&turn_with_pending_handoff_and_text(send_rev, msg)),
                Verdict::Continue { ref why, .. } if why == "unfinished_steps:1"
            ),
            "expected unfinished_steps:1 (5a+5b veto) for {msg:?}"
        );
    }

    let blocked_5b_only_msgs = [
        "投递失败，等待 reviewer 恢复。",
        "发送失败，等待 reviewer 恢复。",
        "bot:reviewer 调用超时，等待 reviewer 恢复。",
        "reviewer's turn failed, waiting for reviewer.",
        "orca orchestration send failed, waiting for bot:reviewer.",
    ];
    for msg in blocked_5b_only_msgs {
        assert!(
            async_gate::has_handoff_failure_signal(msg),
            "expected failure signal for {msg:?}"
        );
        assert!(
            matches!(
                eval_turn(&turn_with_pending_and_text(msg)),
                Verdict::Continue { ref why, .. } if why == "unfinished_steps:1"
            ),
            "expected unfinished_steps:1 (5b veto) for {msg:?}"
        );
    }
}

#[test]
fn f4_inline_code_and_intra_token_punct_preserve_clause_and_forward_intent() {
    for msg in [
        "等待 reviewer 回传，接下来我先排查 `println!` 输出与 `load_turn()?` 错误路径。",
        "Waiting for bot:reviewer. Next I'll inspect `!payload.fully_idle` in `detector.rs`.",
        "Waiting for bot:reviewer. Next I'll inspect !payload.fully_idle in detector.rs.",
        "等待 reviewer 回传，`未闭合反引号；接下来我先检查配置。",
    ] {
        assert!(
            async_gate::has_trailing_immediate_self_action(msg, &[]),
            "expected trailing self-action for {msg:?}"
        );
        for turn in [turn_with_text(msg), turn_with_pending_and_text(msg)] {
            assert!(
                matches!(eval_turn(&turn), Verdict::Continue { .. }),
                "expected Continue for {msg:?}"
            );
        }
    }

    for (msg, expected_why) in [
        (
            "等待 reviewer 回传，`println!` 与 `load_turn()?` 均已核实无误。",
            "waiting_for_async_result",
        ),
        (
            "Please confirm the migration plan; once you confirm, I will run `migrate()?`.",
            "waiting_for_human",
        ),
        (
            "Should I inspect `!payload.fully_idle` in `detector.rs`?",
            "waiting_for_human",
        ),
    ] {
        assert!(
            !async_gate::has_trailing_immediate_self_action(msg, &[]),
            "expected no trailing self-action for {msg:?}"
        );
        for turn in [turn_with_text(msg), turn_with_pending_and_text(msg)] {
            assert_eq!(
                eval_turn(&turn),
                Verdict::Allow {
                    why: expected_why.to_string()
                },
                "expected {expected_why} for {msg:?}"
            );
        }
    }
}
