use super::*;
use crate::async_gate;
use crate::progress::{
    DEFAULT_PROGRESS_REMINDER, PROGRESS_REMINDER_TAG, PreInvocationPayload, ProgressVerdict,
    decide_progress_verdict, is_pre_invocation_payload,
};
use crate::transcript::{self, ToolCallRecord};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const A13_THREE_LINE_BOOKKEEPING: &str = concat!(
    "REPLY_ID=$(/Applications/Orca.app/Contents/Resources/bin/orca linear issue CHX-153 ",
    "--workspace 00000000-0000-0000-0000-000000000000 --comments --json | ",
    "python3 -c 'import json,sys; r=json.load(sys.stdin)[\"result\"]; ",
    "cs=r.get(\"comments\") or r.get(\"issue\",{}).get(\"comments\") or []; ",
    "matches=[c[\"id\"] for c in cs if c.get(\"id\",\"\").startswith(\"60ebdc48\")]; ",
    "print(matches[-1] if matches else (cs[-1][\"id\"] if cs else \"\"))')\n",
    "echo \"REPLY_ID=$REPLY_ID\"\n",
    "/Applications/Orca.app/Contents/Resources/bin/orca linear comment add CHX-153 ",
    "--workspace 00000000-0000-0000-0000-000000000000 --reply-to \"$REPLY_ID\" ",
    "--body-file /tmp/sanitized/c.md --json"
);

fn payload(reason: &str, idle: bool, exec_num: usize) -> StopPayload {
    StopPayload {
        conversation_id: "conv-chx163".to_string(),
        termination_reason: reason.to_string(),
        fully_idle: idle,
        execution_num: exec_num,
        continuation_active: exec_num > 0,
        last_user_input: "CHX-163 回归测试".to_string(),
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
                {"status": "done", "title": "Draft"},
                {"status": "in_progress", "title": "Await external review"}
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

fn write_file_call() -> ToolCallRecord {
    ToolCallRecord {
        name: Some("write_file".to_string()),
        args: Some(json!({ "Path": "/tmp/sanitized/q.md", "Content": "question" })),
    }
}

fn turn_text(text: &str) -> TurnTranscript {
    TurnTranscript {
        last_user_step: Some(0),
        planner_responses: vec![resp_entry(1, Some(text), None)],
        ..TurnTranscript::default()
    }
}

fn turn_pending_text(text: &str) -> TurnTranscript {
    TurnTranscript {
        last_user_step: Some(0),
        planner_responses: vec![
            resp_entry(1, None, Some(vec![pending_step_call()])),
            resp_entry(2, Some(text), None),
        ],
        ..TurnTranscript::default()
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

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "agy-anti-stall-chx163-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}

#[test]
fn all_sixteen_production_false_positives_allow_cleanly() {
    let allow = |why: &str| Verdict::Allow {
        why: why.to_string(),
    };

    // A01: 513de07a #343 -> #346 (${ORCA_CLI_COMMAND:-orca} orchestration reply)
    let a01 = TurnTranscript {
        last_user_step: Some(0),
        planner_responses: vec![
            resp_entry(
                1,
                None,
                Some(vec![
                    pending_step_call(),
                    write_file_call(),
                    run_cmd_call(
                        r#""${ORCA_CLI_COMMAND:-orca}" orchestration reply --id msg_40a1df5ffd0a --from orca_session_id:00000000-0000-0000-0000-000000000001 --body-file /tmp/sanitized/q.md"#,
                    ),
                ]),
            ),
            resp_entry(
                2,
                Some(
                    "执行验证被护栏拦截，已按 SOUL.md 规定立即停下并向发起主会话发送权限评估提问（msg_9e968554607c），等待回复后继续。",
                ),
                None,
            ),
        ],
        ..TurnTranscript::default()
    };
    assert_eq!(eval_turn(&a01), allow("external_async_handoff"), "A01");

    // A02: 8d1eda5a #214 -> #216 (long file:// link + 审校返回后即直接推进编码)
    let a02_link = "[CHX-171-plan-r1.md](file:///Users/sanitized/google_drive/GitHub/plan-documents/mochan-skills/CHX-171/CHX-171-plan-r1-very-long-sanitized-path.md)";
    let a02_text = format!(
        "方案已归档至 {a02_link}，已发交 bot:plan-verifier 新会话审校，审校返回后即直接推进编码并用 Gemini.app（mochan-skills 会话）实测审查。"
    );
    assert_eq!(
        eval_turn(&turn_handoff(
            true,
            &[
                r#"orca orchestration send --to bot:plan-verifier --chat new --type handoff --subject "CHX-171 方案审校" --body-file /tmp/sanitized/h.md"#
            ],
            &a02_text
        )),
        allow("external_async_handoff"),
        "A02"
    );

    // A03: 8d1eda5a #297 -> #300 (请解锁屏幕后知会一声, with and without 留痕 footer)
    let a03_full = "- **当前卡点**：刚做预检时检测到 Mac 处于锁屏/休眠状态，无法拉起窗口。请解锁屏幕后知会一声，我马上发车实测 `Gemini.app` 审查流畅度。\n\n留痕：预检记录已存盘。";
    let a03_variant = "请解锁屏幕后知会一声，我马上运行测试。";
    for (tag, msg) in [("A03-full", a03_full), ("A03-variant", a03_variant)] {
        assert_eq!(
            eval_turn(&turn_pending_text(msg)),
            allow("waiting_for_human"),
            "{tag}"
        );
    }

    // A04: 09507d5e #1064 -> #1066 (handoff + >500 char cleanup summary)
    let a04_text = format!(
        "已派发 `bot:developer` 在隔离工作树同步公开文档。\n\n{}",
        "- 已完成规则与缓存项瘦身清理并核验引用一致性。\n".repeat(26)
    );
    assert!(a04_text.chars().count() > 500);
    assert_eq!(
        eval_turn(&turn_handoff(
            true,
            &[
                r#"orca orchestration send --to bot:developer --chat new --type handoff --subject "CHX-172 文档同步" --body-file /tmp/sanitized/h.md --json"#
            ],
            &a04_text
        )),
        allow("external_async_handoff"),
        "A04"
    );

    // A05..A09: 8d1eda5a plan-verifier rounds
    let a05 = turn_handoff(
        true,
        &[
            r#"orca skills get orchestration | head -n 90 && orca orchestration send --to bot:plan-verifier --chat new --type handoff --subject 'CHX-153 方案审校'"#,
        ],
        &format!(
            "已整理方案至 {a02_link} 并发往 plan-verifier 新会话审校，审校通过后直接登记工单并派发编码。"
        ),
    );
    assert_eq!(eval_turn(&a05), allow("external_async_handoff"), "A05");

    let a06 = TurnTranscript {
        last_user_step: Some(0),
        planner_responses: vec![
            resp_entry(
                1,
                None,
                Some(vec![
                    run_cmd_call(
                        r#"orca orchestration send --to bot:plan-verifier --chat 00000000-0000-0000-0000-000000000003 --type handoff --subject 'CHX-153 R1'"#,
                    ),
                    pending_step_call(),
                ]),
            ),
            resp_entry(
                2,
                Some(&format!(
                    "已按审校意见修订 {a02_link} 并已交回原 plan-verifier 会话复核，待回传通过后即刻登记工单并派发编码。"
                )),
                None,
            ),
        ],
        ..TurnTranscript::default()
    };
    assert_eq!(eval_turn(&a06), allow("external_async_handoff"), "A06");

    let a07 = TurnTranscript {
        last_user_step: Some(0),
        planner_responses: vec![
            resp_entry(
                1,
                None,
                Some(vec![
                    run_cmd_call(
                        r#"cp /tmp/a.md /tmp/b.md && orca orchestration send --environment local --to bot:plan-verifier --subject 'R1 fix'"#,
                    ),
                    pending_step_call(),
                ]),
            ),
            resp_entry(
                2,
                Some(&format!(
                    "方案 {a02_link} 已交原 plan-verifier 会话审校，当前等待审校结论回传。"
                )),
                None,
            ),
        ],
        ..TurnTranscript::default()
    };
    assert_eq!(eval_turn(&a07), allow("external_async_handoff"), "A07");

    // A08 & A09 (exec=0 and exec=1)
    let a08 = TurnTranscript {
        last_user_step: Some(0),
        planner_responses: vec![
            resp_entry(
                1,
                None,
                Some(vec![
                    run_cmd_call(
                        r#"orca orchestration send --environment local --to bot:plan-verifier --subject 'R2 fix'"#,
                    ),
                    pending_step_call(),
                ]),
            ),
            resp_entry(
                2,
                Some(&format!(
                    "修订稿 {a02_link} 已交回原 plan-verifier 会话复核，待回传后继续推进。"
                )),
                None,
            ),
        ],
        ..TurnTranscript::default()
    };
    for exec_num in [0usize, 1] {
        assert_eq!(
            decide_verdict(
                &payload("NO_TOOL_CALL", true, exec_num),
                Some(&a08),
                exec_num,
                &Config::default()
            ),
            allow("external_async_handoff"),
            "A08/A09 exec_num={exec_num}"
        );
    }

    // A10: ec27ac70 #151/#156 -> #158
    let a10 = TurnTranscript {
        last_user_step: Some(0),
        planner_responses: vec![
            resp_entry(
                1,
                None,
                Some(vec![run_cmd_call(
                    "W=20d07541-5cef-454e-b3fe-0b8ec46c5a78\norca linear comment add CHX-92 --workspace \"$W\" --body ok",
                )]),
            ),
            resp_entry(
                2,
                None,
                Some(vec![run_cmd_call(
                    r#"orca orchestration send --to bot:developer --chat new --type handoff --subject 'CHX-92'"#,
                )]),
            ),
            resp_entry(3, None, Some(vec![pending_step_call()])),
            resp_entry(
                4,
                Some(
                    "`developer` 已接单在隔离分支开展编码与测试（`msg_caf847ab7f39`），待其交回实施报告后我继续核对改动并发起代码审查。",
                ),
                None,
            ),
        ],
        ..TurnTranscript::default()
    };
    assert_eq!(eval_turn(&a10), allow("external_async_handoff"), "A10");

    // A11: 01b1239a #276 -> #278 (no pending steps) and #280 (with & without send)
    let a11_278 = turn_handoff(
        false,
        &[
            r#"orca orchestration send --environment local --to bot:shipper --subject 'CHX-132 主人已确认合并'"#,
        ],
        "已将合并确认转交同一 `shipper` 会话，正在执行 PR #71 合并、主目录拉取与插件安装。",
    );
    assert_eq!(
        eval_turn(&a11_278),
        allow("external_async_handoff"),
        "A11-#278"
    );
    let a11_280_text =
        "合并指令已派发至 `bot:shipper`（`msg_112233`），待 `shipper` 回传完成后向你汇报最终结果。";
    assert_eq!(
        eval_turn(&turn_handoff(
            true,
            &[r#"orca orchestration send --to bot:shipper --subject 'merge'"#],
            a11_280_text
        )),
        allow("external_async_handoff"),
        "A11-#280-with-send"
    );
    assert_eq!(
        eval_turn(&turn_pending_text(a11_280_text)),
        allow("waiting_for_async_result"),
        "A11-#280-cross-turn"
    );

    // A12: 01b1239a #410 -> #412 (long prefix + conditional semicolon clause)
    let a12_text = format!(
        "{}并通过独立新会话派发给 bot:plan-verifier（msg_08ca682d6fa7）进行只读审校；待审校回传且无新取舍后，我会直接定稿登记到工单并派发编码。",
        "已核对相关源码模块并完成上下文边界收敛整理。".repeat(12)
    );
    assert_eq!(
        eval_turn(&turn_handoff(
            true,
            &[
                r#"orca orchestration send --environment local --to bot:plan-verifier --chat new --type handoff --subject 'CHX-133 方案审校'"#
            ],
            &a12_text
        )),
        allow("external_async_handoff"),
        "A12"
    );

    // A13: 8d1eda5a #1760/#1766 -> #1768 (exact 251-byte python3 -c filter + nested 2>/dev/null)
    let a13 = turn_handoff(
        true,
        &[
            r#"orca orchestration send --to bot:shipper --chat new --type handoff --subject 'CHX-153 发布'"#,
            A13_THREE_LINE_BOOKKEEPING,
        ],
        "已完成终审登记并已将通过复审的分支派给 bot:shipper 推送开合并请求并跑远端检查，待检查全绿后请示你确认合并。",
    );
    assert_eq!(eval_turn(&a13), allow("external_async_handoff"), "A13");

    let nested_redir_ok = turn_handoff(
        true,
        &[
            r#"orca orchestration send --to bot:shipper --subject 'CHX-153'"#,
            r#"REPLY_ID=$(orca linear issue CHX-1 --comments --json 2>/dev/null)"#,
        ],
        "已派发给 bot:shipper 发布。",
    );
    assert!(
        async_gate::turn_has_active_external_handoff(&nested_redir_ok.planner_responses),
        "nested 2>/dev/null bookkeeping should remain active"
    );

    // A14: 09507d5e #2119 -> #2122 (如果确认，我现在就可以...)
    let a14_full = "综合排查后给出如下精简方案，覆盖五个仓库规则文件。\n你看按这个方案处理是否合适？如果确认，我现在就可以先备份原文件并把这 5 个仓库的 `AGENTS.md` 一次性瘦身收口。";
    let a14_variant = "如果确认，我现在就开始修改配置。";
    for (tag, msg) in [("A14-full", a14_full), ("A14-variant", a14_variant)] {
        assert_eq!(
            eval_turn(&turn_pending_text(msg)),
            allow("waiting_for_human"),
            "{tag}"
        );
        assert_eq!(
            eval_turn(&turn_text(msg)),
            allow("waiting_for_human"),
            "{tag}-no-pending"
        );
    }

    // A15: 01b1239a #719/#724 -> #726
    let a15 = TurnTranscript {
        last_user_step: Some(0),
        planner_responses: vec![
            resp_entry(
                1,
                None,
                Some(vec![run_cmd_call(
                    r#"orca orchestration send --environment local --to bot:plan-verifier --chat new --type handoff --subject "CHX-176 方案审校""#,
                )]),
            ),
            resp_entry(2, None, Some(vec![pending_step_call()])),
            resp_entry(
                3,
                Some(
                    "`CHX-176` 实现方案已投递方案审校专员（`msg_3bb6abd70baf`），待审校回传后我将立即登记定稿并派发隔离工作树编码。",
                ),
                None,
            ),
        ],
        ..TurnTranscript::default()
    };
    assert_eq!(eval_turn(&a15), allow("external_async_handoff"), "A15");

    // A16: 09507d5e #2403 -> #2405 (no pending steps, subjectless downstream continuation)
    let a16 = turn_handoff(
        false,
        &[
            r#"orca orchestration send --to bot:developer --chat 00000000-0000-0000-0000-000000000002 --type handoff --subject '确认采用方案 A'"#,
        ],
        "已核对原测试文件并指示编码代理按推荐方案同步更新测试断言（既测零轮询即时唤醒，也保留监听降级时的 3 秒兜底边界），继续推进完整编码与验证。",
    );
    assert_eq!(eval_turn(&a16), allow("external_async_handoff"), "A16");
}

#[test]
fn bookkeeping_bypass_adversarial_counterexamples_and_literals() {
    let send = r#"orca orchestration send --to bot:reviewer --subject "R1""#;
    let bad_cmds = [
        r#"orca linear issue CHX-1 --comments --json | python3 -c 'import json,sys; r=json.load(sys.stdin); open ("report.txt","wb").close()'"#,
        r#"REPLY_ID=$(echo hi > "$(cargo test)")"#,
        r#"orca linear comment add CHX-1 --body "$(cargo test)""#,
        r#"echo "'$(cargo test)'""#,
        r#"orca linear comment add CHX-1 --body ok > "$(cargo test)""#,
        "orca linear comment add CHX-1 --body \"`cargo test`\"",
        r#"OUT=$(cargo test)"#,
        r#"FOO=$(make test) orca linear comment add CHX-1 --body ok"#,
        r#"python3 -c "import subprocess; subprocess.run(['cargo', 'test'])""#,
        r#"python3 -c "open('report.txt','wb').close()""#,
        r#"python3 -c "import json,sys,os; json.load(sys.stdin); os.remove('x')""#,
    ];

    for bad in bad_cmds {
        let chained = format!("{send} && {bad}");
        for (mode, cmds) in [
            ("chained", vec![chained.as_str()]),
            ("next_tool", vec![send, bad]),
        ] {
            let with_pending = turn_handoff(true, &cmds, "已交给 bot:reviewer 审查。");
            assert!(
                !async_gate::turn_has_active_external_handoff(&with_pending.planner_responses),
                "must reject {mode} bad cmd: {bad}"
            );
            assert!(
                matches!(
                    eval_turn(&with_pending),
                    Verdict::Continue { ref why, .. } if why == "unfinished_steps:1"
                ),
                "expected unfinished_steps:1 for {mode} bad cmd: {bad}"
            );

            let no_pending = turn_handoff(false, &cmds, "已交给 bot:reviewer 审查。");
            assert!(
                !async_gate::turn_has_active_external_handoff(&no_pending.planner_responses),
                "must reject no-pending {mode} bad cmd: {bad}"
            );
            assert_eq!(
                eval_turn(&no_pending),
                Verdict::Allow {
                    why: "normal_completion".to_string()
                },
                "expected normal_completion when no pending for {mode} bad cmd: {bad}"
            );
        }
    }

    // Single-quoted literal $(...) and backticks remain valid bookkeeping.
    let literal_ok = turn_handoff(
        true,
        &[
            send,
            "orca linear comment add CHX-1 --body 'Run $(cargo test) and `make test`'",
        ],
        "已交给 bot:reviewer 审查。",
    );
    assert!(async_gate::turn_has_active_external_handoff(
        &literal_ok.planner_responses
    ));
    assert_eq!(
        eval_turn(&literal_ok),
        Verdict::Allow {
            why: "external_async_handoff".to_string()
        }
    );

    // Invalid orchestration reply commands must be rejected.
    for invalid_reply in [
        r#"orca orchestration reply --help"#,
        r#"orca orchestration reply --id msg_1"#,
        r#"orca orchestration reply --body hi"#,
        r#"orca orchestration reply --id --body hi"#,
    ] {
        let segs = async_gate::split_shell_segments(invalid_reply);
        assert!(
            !segs
                .iter()
                .any(|s| async_gate::is_verified_orca_async_send_segment(s)),
            "expected invalid reply rejected: {invalid_reply}"
        );
    }
}

#[test]
fn explicit_first_person_action_chains_and_conditionals() {
    let send = r#"orca orchestration send --to bot:reviewer --subject "R1""#;
    for msg in [
        "已交给审查员，我马上运行测试。",
        "已派单，接下来我先读取配置，然后运行测试。",
        "已将调研派发给 bot:architect：\n- We will run tests.",
        "已交给 bot:reviewer 审查，下面先检查配置：",
    ] {
        assert!(
            matches!(
                eval_turn(&turn_handoff(true, &[send], msg)),
                Verdict::Continue { ref why, .. } if why == "unfinished_steps:1"
            ),
            "expected unfinished_steps:1 for {msg:?}"
        );
        assert_eq!(
            eval_turn(&turn_handoff(false, &[send], msg)),
            Verdict::Continue {
                why: "trailing_action_after_wait_or_handoff".to_string(),
                reason: DEFAULT_CONTINUE_REASON.to_string(),
            },
            "expected trailing_action_after_wait_or_handoff for {msg:?}"
        );
    }

    // Comma-chained conditional callback must allow.
    let chained_cond = "待审校回传后，我会先登记定稿，再派发编码。";
    assert_eq!(
        eval_turn(&turn_pending_text(chained_cond)),
        Verdict::Allow {
            why: "waiting_for_async_result".to_string()
        }
    );

    // Self-precondition vs human confirmation.
    let self_cond = "如果我确认配置无误，我现在就开始修改配置文件。";
    for turn in [turn_text(self_cond), turn_pending_text(self_cond)] {
        assert!(matches!(eval_turn(&turn), Verdict::Continue { .. }));
    }

    // Cross-turn Gate 5b with backticked identifier, failure veto, and code-span literal.
    assert_eq!(
        eval_turn(&turn_pending_text("正在等待 `bot:reviewer` 回传审查结果。")),
        Verdict::Allow {
            why: "waiting_for_async_result".to_string()
        }
    );
    assert!(matches!(
        eval_turn(&turn_handoff(
            true,
            &[send],
            "已交给 bot:reviewer，但投递失败，等待 reviewer 恢复。"
        )),
        Verdict::Continue { ref why, .. } if why == "unfinished_steps:1"
    ));
    assert!(matches!(
        eval_turn(&turn_pending_text(
            "正在排查 `waiting for bot:reviewer` 误报，接下来我先运行测试。"
        )),
        Verdict::Continue { .. }
    ));
}

#[test]
fn pre_invocation_verdict_and_real_jsonl_tail_scan_truncation() {
    let dir = unique_tmp_dir("jsonl-streak");
    let tr_path = dir.join("transcript_full.jsonl");
    let sys_msg = format!(
        "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n{PROGRESS_REMINDER_TAG} reminder"
    );
    let lines = [
        json!({"step_index": 0, "type": "USER_INPUT", "content": "排查问题"}).to_string(),
        json!({"step_index": 1, "type": "PLANNER_RESPONSE", "content": "", "tool_calls": [{"name": "read_file"}]}).to_string(),
        json!({"step_index": 2, "type": "PLANNER_RESPONSE", "content": "   ", "tool_calls": [{"name": "read_file"}]}).to_string(),
        json!({"step_index": 3, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "run_command"}]}).to_string(),
        json!({"step_index": 4, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "run_command"}]}).to_string(),
        json!({"step_index": 5, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE", "content": sys_msg}).to_string(),
        json!({"step_index": 6, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "read_file"}]}).to_string(),
        json!({"step_index": 7, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "read_file"}]}).to_string(),
    ];
    fs::write(&tr_path, lines.join("\n")).expect("write tr");

    let turn = transcript::load_current_turn(&tr_path).expect("load turn");
    assert_eq!(turn.last_user_step, Some(0));
    assert_eq!(turn.progress_reminders_in_turn, 1);
    assert_eq!(turn.trailing_silent_tool_steps, 2);

    let cfg = Config::default();
    let p_pre = PreInvocationPayload {
        conversation_id: "conv-p".to_string(),
        invocation_num: 6,
        last_user_input: "排查问题".to_string(),
    };
    assert_eq!(
        decide_progress_verdict(&p_pre, Some(&turn), &cfg),
        ProgressVerdict::Skip
    );

    // Append 2 more silent tool steps -> trailing_silent_tool_steps == 4 -> Remind.
    let mut all_lines = lines.to_vec();
    all_lines.push(
        json!({"step_index": 8, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "read_file"}]})
            .to_string(),
    );
    all_lines.push(
        json!({"step_index": 9, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "read_file"}]})
            .to_string(),
    );
    fs::write(&tr_path, all_lines.join("\n")).expect("rewrite tr");
    let turn4 = transcript::load_current_turn(&tr_path).expect("load turn4");
    assert_eq!(turn4.progress_reminders_in_turn, 1);
    assert_eq!(turn4.trailing_silent_tool_steps, 4);
    assert_eq!(
        decide_progress_verdict(&p_pre, Some(&turn4), &cfg),
        ProgressVerdict::Remind {
            streak: 4,
            message: DEFAULT_PROGRESS_REMINDER.to_string(),
        }
    );

    // Middle empty no-tool PLANNER_RESPONSE breaks consecutive silent tool streak (2 + empty + 2 -> 2).
    let tr_gap = dir.join("gap.jsonl");
    let gap_lines = [
        json!({"step_index": 0, "type": "USER_INPUT", "content": "gap"}).to_string(),
        json!({"step_index": 1, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "read_file"}]})
            .to_string(),
        json!({"step_index": 2, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "read_file"}]})
            .to_string(),
        json!({"step_index": 3, "type": "PLANNER_RESPONSE", "content": ""}).to_string(),
        json!({"step_index": 4, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "read_file"}]})
            .to_string(),
        json!({"step_index": 5, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "read_file"}]})
            .to_string(),
    ];
    fs::write(&tr_gap, gap_lines.join("\n")).expect("write gap");
    let gap_turn = transcript::load_current_turn(&tr_gap).expect("load gap");
    assert_eq!(gap_turn.trailing_silent_tool_steps, 2);

    // Payload detection & edge-case gating.
    let pre_obj = json!({"hookEventName": "PreInvocation", "invocationNum": 4});
    let stop_obj = json!({"hookEventName": "Stop", "terminationReason": "NO_TOOL_CALL"});
    assert!(is_pre_invocation_payload(pre_obj.as_object().unwrap()));
    assert!(!is_pre_invocation_payload(stop_obj.as_object().unwrap()));

    let disabled = Config {
        progress_remind_after_silent_steps: 0,
        ..Config::default()
    };
    assert_eq!(
        decide_progress_verdict(&p_pre, Some(&turn4), &disabled),
        ProgressVerdict::Skip
    );

    let capped = Config {
        max_progress_reminders: 1,
        ..Config::default()
    };
    assert_eq!(
        decide_progress_verdict(&p_pre, Some(&turn4), &capped),
        ProgressVerdict::Skip
    );

    let _ = fs::remove_dir_all(&dir);
}
