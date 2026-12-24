//! Black-box CLI integration tests, security PoC regressions, and 20 MB tail-scan benchmark.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_anti-stall-guard")
}

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "agy-anti-stall-it-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("mkdir tmp");
    dir
}

fn run_guard(stdin_bytes: &[u8], env_pairs: &[(&str, &str)]) -> Value {
    let mut cmd = Command::new(bin_path());
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env_pairs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn anti-stall-guard");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(stdin_bytes).expect("write stdin");
    }
    let out = child.wait_with_output().expect("wait");
    assert!(
        out.status.success(),
        "expected exit 0, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid JSON stdout")
}

#[test]
fn end_to_end_stall_continue_and_local_circuit_breaker() {
    let dir = unique_tmp_dir("e2e");
    let state_dir = dir.join("state");
    let tr = dir.join("transcript_full.jsonl");
    fs::write(
        &tr,
        [
            r#"{"step_index":0,"type":"USER_INPUT","content":"修复构建脚本"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"依赖已装好，接下来我先跑一遍单测验证基线。"}"#,
        ]
        .join("\n"),
    )
    .expect("write tr");

    let payload = json!({
        "conversationId": "conv-e2e-1",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "executionNum": 0,
        "transcriptPath": tr.to_string_lossy(),
        "lastUserInput": "修复构建脚本"
    })
    .to_string();

    let state_str = state_dir.to_string_lossy().to_string();
    let envs = [
        ("AGY_ANTI_STALL_STATE_DIR", state_str.as_str()),
        ("AGY_ANTI_STALL_MAX_CONTINUES", "2"),
    ];

    // 1st stop -> continue (local count 0 -> 1)
    let r1 = run_guard(payload.as_bytes(), &envs);
    assert_eq!(r1["decision"], "continue");
    assert!(
        r1["reason"]
            .as_str()
            .unwrap_or("")
            .contains("anti-stall-guard")
    );

    // 2nd stop -> continue (local count 1 -> 2)
    let r2 = run_guard(payload.as_bytes(), &envs);
    assert_eq!(r2["decision"], "continue");

    // 3rd stop (even if runtime still sends executionNum=0) -> blocked by local circuit breaker
    let r3 = run_guard(payload.as_bytes(), &envs);
    assert_eq!(r3["decision"], "allow");

    // Audit log recorded 3 lines and does NOT leak raw prompt/content
    let audit = fs::read_to_string(state_dir.join("audit.jsonl")).expect("audit");
    assert_eq!(audit.lines().count(), 3);
    assert!(!audit.contains("修复构建脚本"));
    assert!(!audit.contains("单测验证基线"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unwritable_state_dir_fails_open_instead_of_looping() {
    let dir = unique_tmp_dir("unwritable-state");
    // Regular file at state_dir makes state persistence fail deterministically even as root.
    let blocking_file = dir.join("state_is_a_file");
    fs::write(&blocking_file, "nope").expect("write blocking file");

    let tr = dir.join("transcript_full.jsonl");
    fs::write(
        &tr,
        [
            r#"{"step_index":0,"type":"USER_INPUT","content":"fix"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"接下来我先检查配置。"}"#,
        ]
        .join("\n"),
    )
    .expect("write tr");

    let payload = json!({
        "conversationId": "conv-loop-poc",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "executionNum": 0,
        "transcriptPath": tr.to_string_lossy()
    })
    .to_string();

    let state_str = blocking_file.to_string_lossy().to_string();
    let envs = [("AGY_ANTI_STALL_STATE_DIR", state_str.as_str())];

    let resp = run_guard(payload.as_bytes(), &envs);
    assert_eq!(resp["decision"], "allow");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn oversized_cid_and_termination_reason_stay_bounded() {
    let dir = unique_tmp_dir("oversized-ids");
    let state_dir = dir.join("state");
    let tr = dir.join("transcript_full.jsonl");
    fs::write(
        &tr,
        [
            r#"{"step_index":0,"type":"USER_INPUT","content":"go"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"接下来我先跑测试。"}"#,
        ]
        .join("\n"),
    )
    .expect("write tr");

    let huge_cid = "a".repeat(300_000);
    let payload = json!({
        "conversationId": huge_cid,
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "executionNum": 0,
        "transcriptPath": tr.to_string_lossy()
    })
    .to_string();

    let state_str = state_dir.to_string_lossy().to_string();
    let envs = [
        ("AGY_ANTI_STALL_STATE_DIR", state_str.as_str()),
        ("AGY_ANTI_STALL_MAX_CONTINUES", "2"),
    ];

    assert_eq!(run_guard(payload.as_bytes(), &envs)["decision"], "continue");
    assert_eq!(run_guard(payload.as_bytes(), &envs)["decision"], "continue");
    // Must cap cleanly on 3rd call instead of resetting >256KiB state.json!
    assert_eq!(run_guard(payload.as_bytes(), &envs)["decision"], "allow");

    let state_len = fs::metadata(state_dir.join("state.json"))
        .expect("state meta")
        .len();
    assert!(
        state_len < 1024,
        "state.json unexpectedly large: {state_len}"
    );

    // Oversized terminationReason must stay capped in audit.jsonl
    let huge_reason_payload = json!({
        "conversationId": "c1",
        "terminationReason": "R".repeat(100_000),
        "fullyIdle": true,
        "executionNum": 0
    })
    .to_string();
    assert_eq!(
        run_guard(huge_reason_payload.as_bytes(), &envs)["decision"],
        "allow"
    );
    let audit = fs::read_to_string(state_dir.join("audit.jsonl")).expect("audit");
    for line in audit.lines() {
        assert!(
            line.len() < 2048,
            "audit line exceeded bound: {}",
            line.len()
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn end_to_end_custom_config_hot_override_works() {
    let dir = unique_tmp_dir("cfg");
    let state_dir = dir.join("state");
    let cfg_file = dir.join("config.json");
    let tr = dir.join("transcript.jsonl");

    fs::write(
        &cfg_file,
        r#"{"extra_forward_patterns": ["CUSTOM_WILL_CONTINUE_SOON"], "max_continues": 1}"#,
    )
    .expect("write cfg");
    fs::write(
        &tr,
        [
            r#"{"step_index":0,"type":"USER_INPUT","content":"go"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"Status: CUSTOM_WILL_CONTINUE_SOON"}"#,
        ]
        .join("\n"),
    )
    .expect("write tr");

    let payload = json!({
        "conversationId": "conv-cfg-1",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "executionNum": 0,
        "transcriptPath": tr.to_string_lossy()
    })
    .to_string();

    let state_str = state_dir.to_string_lossy().to_string();
    let cfg_str = cfg_file.to_string_lossy().to_string();
    let envs = [
        ("AGY_ANTI_STALL_STATE_DIR", state_str.as_str()),
        ("AGY_ANTI_STALL_CONFIG", cfg_str.as_str()),
    ];

    let r1 = run_guard(payload.as_bytes(), &envs);
    assert_eq!(r1["decision"], "continue");

    let r2 = run_guard(payload.as_bytes(), &envs);
    assert_eq!(r2["decision"], "allow");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fail_open_on_malformed_or_empty_stdin() {
    let dir = unique_tmp_dir("failopen");
    let state_str = dir.to_string_lossy().to_string();
    let envs = [("AGY_ANTI_STALL_STATE_DIR", state_str.as_str())];

    assert_eq!(run_guard(b"", &envs)["decision"], "allow");
    assert_eq!(run_guard(b"{broken json", &envs)["decision"], "allow");
    assert_eq!(run_guard(&[0xff, 0xfe, 0xfd], &envs)["decision"], "allow");

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn fifo_at_transcript_config_and_audit_never_blocks() {
    use std::ffi::CString;

    let dir = unique_tmp_dir("fifo");
    let state_dir = dir.join("state");
    fs::create_dir_all(&state_dir).expect("mkdir state");

    let mkfifo = |p: &PathBuf| {
        let c = CString::new(p.to_string_lossy().as_bytes()).expect("cstr");
        // SAFETY: `c` is a valid NUL-terminated path string.
        let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed for {}", p.display());
    };

    let fifo_tr = dir.join("transcript.jsonl");
    let fifo_cfg = dir.join("config.json");
    let fifo_audit = state_dir.join("audit.jsonl");
    mkfifo(&fifo_tr);
    mkfifo(&fifo_cfg);
    mkfifo(&fifo_audit);

    let payload = json!({
        "conversationId": "conv-fifo",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "executionNum": 0,
        "transcriptPath": fifo_tr.to_string_lossy()
    })
    .to_string();

    let state_str = state_dir.to_string_lossy().to_string();
    let cfg_str = fifo_cfg.to_string_lossy().to_string();
    let envs = [
        ("AGY_ANTI_STALL_STATE_DIR", state_str.as_str()),
        ("AGY_ANTI_STALL_CONFIG", cfg_str.as_str()),
    ];

    let t0 = Instant::now();
    let resp = run_guard(payload.as_bytes(), &envs);
    assert_eq!(resp["decision"], "allow");
    assert!(
        t0.elapsed().as_millis() < 1000,
        "FIFO caused unexpected delay: {:?}",
        t0.elapsed()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn chx45_wrong_app_data_dir_still_resolves_real_transcript() {
    let dir = unique_tmp_dir("chx45");
    let home = dir.join("home");
    let state_dir = dir.join("state");
    let cid = "abcd1234-5678-90ef-abcd-1234567890ab";

    let real_logs = home
        .join(".gemini")
        .join("antigravity-cli")
        .join("brain")
        .join(cid)
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&real_logs).expect("mkdir");
    fs::write(
        real_logs.join("transcript_full.jsonl"),
        [
            r#"{"step_index":0,"type":"USER_INPUT","content":"deploy"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"我现在开始执行检查。"}"#,
        ]
        .join("\n"),
    )
    .expect("write tr");

    let wrong_tp = home
        .join(".gemini")
        .join("antigravity")
        .join("brain")
        .join(cid)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");

    let payload = json!({
        "conversationId": cid,
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "executionNum": 0,
        "transcriptPath": wrong_tp.to_string_lossy()
    })
    .to_string();

    let state_str = state_dir.to_string_lossy().to_string();
    let home_str = home.to_string_lossy().to_string();
    let envs = [
        ("AGY_ANTI_STALL_STATE_DIR", state_str.as_str()),
        ("HOME", home_str.as_str()),
    ];

    let resp = run_guard(payload.as_bytes(), &envs);
    assert_eq!(resp["decision"], "continue");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn twenty_mb_transcript_tail_scan_stays_fast() {
    let dir = unique_tmp_dir("perf20mb");
    let tr = dir.join("transcript_full.jsonl");
    {
        let f = File::create(&tr).expect("create 20mb");
        let mut w = BufWriter::new(f);
        let pad = "a".repeat(4000);
        // ~20 MiB of prior history
        for i in 0..5000 {
            writeln!(
                w,
                r#"{{"step_index":{i},"type":"GENERIC","content":"{pad}"}}"#
            )
            .expect("write pad");
        }
        writeln!(
            w,
            r#"{{"step_index":5001,"type":"USER_INPUT","content":"跑完整检查"}}"#
        )
        .expect("write user");
        writeln!(
            w,
            r#"{{"step_index":5002,"type":"PLANNER_RESPONSE","content":"接下来我先跑一遍单测验证基线。"}}"#
        )
        .expect("write resp");
        w.flush().expect("flush");
    }

    let size = fs::metadata(&tr).expect("meta").len();
    assert!(size >= 19 * 1024 * 1024, "expected >=19 MiB, got {size}");

    let start = Instant::now();
    let turn = agy_anti_stall::transcript::load_current_turn(&tr).expect("scan 20mb");
    let elapsed = start.elapsed();

    assert_eq!(turn.last_user_step, Some(5001));
    assert_eq!(turn.planner_responses.len(), 1);
    assert!(
        elapsed.as_millis() < 200,
        "tail scan took too long: {elapsed:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn end_to_end_external_handoff_and_async_wait_audit_isolation() {
    let dir = unique_tmp_dir("async-e2e");
    let state_dir = dir.join("state");
    let state_str = state_dir.to_string_lossy().to_string();
    let envs = [
        ("AGY_ANTI_STALL_STATE_DIR", state_str.as_str()),
        ("AGY_ANTI_STALL_MAX_CONTINUES", "2"),
    ];

    // 1. Valid external handoff -> allow + audit why=external_async_handoff, zero leak
    let tr1 = dir.join("handoff.jsonl");
    let secret_cmd =
        r#"orca orchestration send --to bot:reviewer --subject "SECRET_CMD_TOKEN_162""#;
    let secret_step = "SECRET_STEP_TITLE_162";
    fs::write(
        &tr1,
        [
            r#"{"step_index":0,"type":"USER_INPUT","content":"发起审查"}"#.to_string(),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {
                        "name": "update_steps",
                        "args": {"steps": [{"status": "in_progress", "title": secret_step}]}
                    },
                    {
                        "name": "run_command",
                        "args": {"CommandLine": secret_cmd}
                    }
                ]
            })
            .to_string(),
            json!({
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "content": "已将本轮改动交由 bot:reviewer 审查，待其回传意见后汇总。"
            })
            .to_string(),
        ]
        .join("\n"),
    )
    .expect("write tr1");

    let p1 = json!({
        "conversationId": "conv-async-1",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "executionNum": 0,
        "transcriptPath": tr1.to_string_lossy(),
        "lastUserInput": "发起审查"
    })
    .to_string();
    assert_eq!(run_guard(p1.as_bytes(), &envs)["decision"], "allow");

    // 2. Cross-turn async wait -> allow + audit why=waiting_for_async_result
    let tr2 = dir.join("wait.jsonl");
    fs::write(
        &tr2,
        [
            r#"{"step_index":0,"type":"USER_INPUT","content":"查看审校进度"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","tool_calls":[{"name":"update_steps","args":{"steps":[{"status":"pending","title":"SECRET_STEP_TITLE_162"}]}}]}"#,
            r#"{"step_index":2,"type":"PLANNER_RESPONSE","content":"正在等待 Hydrogen 会话归档回传。"}"#,
        ]
        .join("\n"),
    )
    .expect("write tr2");

    let p2 = json!({
        "conversationId": "conv-async-2",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "executionNum": 0,
        "transcriptPath": tr2.to_string_lossy(),
        "lastUserInput": "查看审校进度"
    })
    .to_string();
    assert_eq!(run_guard(p2.as_bytes(), &envs)["decision"], "allow");

    // 3. Same-sentence pivot after wait -> continue
    let tr3 = dir.join("pivot.jsonl");
    fs::write(
        &tr3,
        [
            r#"{"step_index":0,"type":"USER_INPUT","content":"继续检查"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"等待 reviewer 回传，我先读取配置。"}"#,
        ]
        .join("\n"),
    )
    .expect("write tr3");

    let p3 = json!({
        "conversationId": "conv-async-3",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true,
        "executionNum": 0,
        "transcriptPath": tr3.to_string_lossy(),
        "lastUserInput": "继续检查"
    })
    .to_string();
    assert_eq!(run_guard(p3.as_bytes(), &envs)["decision"], "continue");

    // Verify audit.jsonl records exact reasons and leaks neither command args nor step titles
    let audit = fs::read_to_string(state_dir.join("audit.jsonl")).expect("read audit");
    let lines: Vec<Value> = audit
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid audit json"))
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["why"], "external_async_handoff");
    assert_eq!(lines[1]["why"], "waiting_for_async_result");
    assert_eq!(lines[2]["decision"], "continue");
    assert!(!audit.contains("SECRET_CMD_TOKEN_162"));
    assert!(!audit.contains(secret_step));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn end_to_end_pre_invocation_streak_remind_debounce_corrupt_state_and_audit() {
    let dir = unique_tmp_dir("pre-inv-e2e");
    let state_dir = dir.join("state");
    let cfg_file = dir.join("config.json");
    fs::write(
        &cfg_file,
        r#"{"enabled":true,"progress_remind_after_silent_steps":4,"max_progress_reminders":2,"audit_log":true}"#,
    )
    .expect("write isolated cfg");

    let tr = dir.join("transcript_full.jsonl");
    let secret_prompt = "SECRET_PRE_INV_PROMPT_163";
    fs::write(
        &tr,
        [
            json!({"step_index": 0, "type": "USER_INPUT", "content": secret_prompt}).to_string(),
            json!({"step_index": 1, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "read_file"}]}).to_string(),
            json!({"step_index": 2, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "read_file"}]}).to_string(),
            json!({"step_index": 3, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "read_file"}]}).to_string(),
            json!({"step_index": 4, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "read_file"}]}).to_string(),
        ]
        .join("\n"),
    )
    .expect("write tr");

    let state_str = state_dir.to_string_lossy().to_string();
    let cfg_str = cfg_file.to_string_lossy().to_string();
    let envs = [
        ("AGY_ANTI_STALL_STATE_DIR", state_str.as_str()),
        ("AGY_ANTI_STALL_CONFIG", cfg_str.as_str()),
    ];

    let make_payload = |inv: usize| {
        json!({
            "hookEventName": "PreInvocation",
            "conversationId": "conv-pre-163",
            "invocationNum": inv,
            "transcriptPath": tr.to_string_lossy(),
            "lastUserInput": secret_prompt
        })
        .to_string()
    };

    // invocationNum 0..3 short-circuit to {} with zero state/audit writes.
    for inv in 0..4usize {
        let resp = run_guard(make_payload(inv).as_bytes(), &envs);
        assert_eq!(resp, json!({}), "expected empty JSON at inv={inv}");
    }
    assert!(!state_dir.join("state.json").exists());
    assert!(!state_dir.join("audit.jsonl").exists());

    // invocationNum = 4 -> injectSteps with [anti-stall-progress] and redacted audit record.
    let r4 = run_guard(make_payload(4).as_bytes(), &envs);
    let injected = r4["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or("");
    assert!(
        injected.contains("[anti-stall-progress]"),
        "expected reminder injectSteps, got {r4}"
    );

    // Static transcript without appended SYSTEM_MESSAGE: 5,6,7 debounced, 8 reminds, 12 capped.
    for inv in [5usize, 6, 7] {
        assert_eq!(
            run_guard(make_payload(inv).as_bytes(), &envs),
            json!({}),
            "expected debounce at inv={inv}"
        );
    }
    let r8 = run_guard(make_payload(8).as_bytes(), &envs);
    assert!(
        r8["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or("")
            .contains("[anti-stall-progress]"),
        "expected 2nd reminder at inv=8, got {r8}"
    );
    assert_eq!(run_guard(make_payload(12).as_bytes(), &envs), json!({}));

    let audit = fs::read_to_string(state_dir.join("audit.jsonl")).expect("read audit");
    let lines: Vec<Value> = audit
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid audit json"))
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["decision"], "remind");
    assert_eq!(lines[0]["termination_reason"], "PRE_INVOCATION");
    assert_eq!(lines[0]["why"], "silent_tool_streak:4");
    assert!(!audit.contains(secret_prompt));

    // Corrupt state.json fails open to {}, preserves corrupt bytes, and writes no audit line.
    let corrupt_dir = dir.join("corrupt_state");
    fs::create_dir_all(&corrupt_dir).expect("mkdir corrupt");
    let corrupt_file = corrupt_dir.join("state.json");
    fs::write(&corrupt_file, b"{ broken").expect("write corrupt");
    let corrupt_str = corrupt_dir.to_string_lossy().to_string();
    let corrupt_envs = [
        ("AGY_ANTI_STALL_STATE_DIR", corrupt_str.as_str()),
        ("AGY_ANTI_STALL_CONFIG", cfg_str.as_str()),
    ];
    assert_eq!(
        run_guard(make_payload(4).as_bytes(), &corrupt_envs),
        json!({})
    );
    assert_eq!(fs::read(&corrupt_file).expect("read corrupt"), b"{ broken");
    assert!(!corrupt_dir.join("audit.jsonl").exists());

    // Unwritable state_dir (regular file) fails open to {}.
    let blocking_file = dir.join("state_blocking_file");
    fs::write(&blocking_file, "nope").expect("write blocking");
    let block_str = blocking_file.to_string_lossy().to_string();
    let block_envs = [
        ("AGY_ANTI_STALL_STATE_DIR", block_str.as_str()),
        ("AGY_ANTI_STALL_CONFIG", cfg_str.as_str()),
    ];
    assert_eq!(
        run_guard(make_payload(4).as_bytes(), &block_envs),
        json!({})
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn f5_malformed_or_oversized_pre_invocation_after_4k_fails_open_as_empty_object() {
    const EXACT_OVER_4MIB: usize = 4 * 1024 * 1024 + 1;
    let dir = unique_tmp_dir("f5-sniff");
    let state_str = dir.to_string_lossy().to_string();
    let envs = [("AGY_ANTI_STALL_STATE_DIR", state_str.as_str())];
    let pad_8k = "a".repeat(8192);

    for bad_pre in [
        format!(r#"{{"lastUserInput":"{pad_8k}","hookEventName":"PreInvocation","broken":"#),
        format!(r#"{{"lastUserInput":"{pad_8k}","hook_event_name":"preinvocation","broken":"#),
        format!(r#"{{"lastUserInput":"{pad_8k}","invocationNum":4,"broken":"#),
    ] {
        assert_eq!(run_guard(bad_pre.as_bytes(), &envs), json!({}));
    }

    let make_over = |prefix: String, fill: u8| {
        let mut buf = prefix.into_bytes();
        buf.resize(EXACT_OVER_4MIB - 2, fill);
        buf.extend_from_slice(br#""}"#);
        assert_eq!(buf.len(), EXACT_OVER_4MIB);
        buf
    };
    let over_pre = make_over(
        format!(r#"{{"lastUserInput":"{pad_8k}","hookEventName":"PreInvocation","pad":""#),
        b'x',
    );
    assert_eq!(run_guard(&over_pre, &envs), json!({}));

    let stop_malformed = format!(
        r#"{{"lastUserInput":"quoted \"hookEventName\": \"PreInvocation\" {pad_8k}","hookEventName":"Stop","broken":"#
    );
    assert_eq!(
        run_guard(stop_malformed.as_bytes(), &envs)["decision"],
        "allow"
    );
    let over_stop = make_over(
        format!(
            r#"{{"lastUserInput":"quoted \"hookEventName\": \"PreInvocation\" {pad_8k}","hookEventName":"Stop","pad":""#
        ),
        b'y',
    );
    assert_eq!(run_guard(&over_stop, &envs)["decision"], "allow");
    let _ = fs::remove_dir_all(&dir);
}
