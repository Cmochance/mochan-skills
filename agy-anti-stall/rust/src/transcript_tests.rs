use super::*;
use serde_json::json;
use std::fs;
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "agy-anti-stall-tr-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}

#[test]
fn session_id_validation_blocks_traversal() {
    assert!(is_safe_session_id("394eb2c7-b973-4dda-9bf1-adcf8231d2ae"));
    assert!(is_safe_session_id("abc_123.def"));
    assert!(!is_safe_session_id(""));
    assert!(!is_safe_session_id("../etc/passwd"));
    assert!(!is_safe_session_id(".hidden"));
    assert!(!is_safe_session_id("a/b"));
}

#[test]
fn resolves_wrong_app_data_dir_via_chx45_fallback() {
    let home = unique_tmp_dir("chx45");
    let cid = "394eb2c7-b973-4dda-9bf1-adcf8231d2ae";
    let real_logs = home
        .join(".gemini")
        .join("antigravity-cli")
        .join("brain")
        .join(cid)
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&real_logs).expect("mkdir");
    let full_file = real_logs.join("transcript_full.jsonl");
    fs::write(&full_file, "{}\n").expect("write");

    let wrong_path = home
        .join(".gemini")
        .join("antigravity")
        .join("brain")
        .join(cid)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");

    let payload = json!({
        "conversationId": cid,
        "transcriptPath": wrong_path.to_string_lossy(),
    });
    let resolved = resolve_transcript_path(payload.as_object().unwrap(), Some(&home), None);
    assert_eq!(resolved, Some(full_file));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn custom_filename_not_hijacked_and_empty_full_falls_back() {
    let dir = unique_tmp_dir("fallback");
    let custom = dir.join("custom.jsonl");
    let full = dir.join("transcript_full.jsonl");
    let regular = dir.join("transcript.jsonl");

    fs::write(&custom, r#"{"step_index":0,"type":"USER_INPUT"}"#).expect("custom");
    fs::write(&full, "").expect("empty full");
    fs::write(
        &regular,
        "{\"step_index\":7,\"type\":\"USER_INPUT\"}\n{\"step_index\":8,\"type\":\"PLANNER_RESPONSE\",\"content\":\"ok\"}\n",
    )
    .expect("regular");

    // Custom filename must NOT pick sibling transcript_full.jsonl
    let p_custom = json!({"transcriptPath": custom.to_string_lossy()});
    assert_eq!(
        resolve_transcript_path(p_custom.as_object().unwrap(), None, None),
        Some(custom)
    );

    // 0-byte transcript_full.jsonl must fall back to populated transcript.jsonl
    let p_reg = json!({"transcriptPath": regular.to_string_lossy()});
    let turn = load_best_current_turn(p_reg.as_object().unwrap(), None, None).expect("turn");
    assert_eq!(turn.last_user_step, Some(7));
    assert_eq!(turn.planner_responses.len(), 1);

    // ParentDir traversal rejected
    let p_trav = json!({"transcriptPath": "/tmp/../etc/passwd"});
    assert_eq!(
        resolve_transcript_path(p_trav.as_object().unwrap(), None, None),
        None
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn backward_scanner_ignores_user_input_inside_generic_output_across_tiny_chunks() {
    let dir = unique_tmp_dir("chunks");
    let tr = dir.join("transcript_full.jsonl");
    let lines = [
        r#"{"step_index":0,"type":"USER_INPUT","content":"turn 1"}"#,
        r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"old reply"}"#,
        r#"{"step_index":2,"type":"USER_INPUT","content":"turn 2"}"#,
        r#"{"step_index":3,"type":"PLANNER_RESPONSE","tool_calls":[{"name":"read_file"}]}"#,
        r#"{"step_index":4,"type":"GENERIC","content":"quoted {\"type\":\"USER_INPUT\"} inside tool output"}"#,
        r#"{"step_index":5,"type":"PLANNER_RESPONSE","content":"接下来我先跑测试。"}"#,
    ];
    fs::write(&tr, lines.join("\r\n")).expect("write");

    for chunk_size in [1, 2, 7, 31, 64, 4096] {
        let turn =
            load_current_turn_with_limits(&tr, chunk_size, 1024 * 1024, 65536).expect("scan");
        assert_eq!(turn.last_user_step, Some(2), "chunk_size={chunk_size}");
        assert_eq!(turn.planner_responses.len(), 2, "chunk_size={chunk_size}");
        assert_eq!(
            turn.planner_responses[1].content.as_deref(),
            Some("接下来我先跑测试。"),
            "chunk_size={chunk_size}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn backward_scanner_skips_oversized_generic_and_stops_at_oversized_user_input() {
    let dir = unique_tmp_dir("oversized-user");
    let tr = dir.join("transcript_full.jsonl");
    let big = "x".repeat(4096);
    {
        let mut f = File::create(&tr).expect("create");
        writeln!(
            f,
            r#"{{"step_index":0,"type":"USER_INPUT","content":"old"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"step_index":1,"type":"PLANNER_RESPONSE","tool_calls":[{{"name":"update_steps","args":{{"steps":[{{"status":"in_progress","title":"stale"}}]}}}}]}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"step_index":10,"type":"USER_INPUT","content":"{big}"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"step_index":11,"type":"GENERIC","content":"{big} {{\"type\":\"USER_INPUT\"}}"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"step_index":12,"type":"PLANNER_RESPONSE","content":"已完成。"}}"#
        )
        .unwrap();
    }

    for chunk_size in [16, 256, 4096, 16384] {
        let turn = load_current_turn_with_limits(&tr, chunk_size, 65536, 1024).expect("scan");
        assert_eq!(turn.last_user_step, Some(10), "chunk_size={chunk_size}");
        assert_eq!(turn.planner_responses.len(), 1, "chunk_size={chunk_size}");
        assert_eq!(
            turn.planner_responses[0].content.as_deref(),
            Some("已完成。"),
            "chunk_size={chunk_size}"
        );
    }

    // Also test oversized final line when chunk_size > max_line_bytes (F15a)
    let tr2 = dir.join("oversized_last.jsonl");
    let big_reply = "a".repeat(200);
    fs::write(
        &tr2,
        format!(
            "{{\"step_index\":0,\"type\":\"USER_INPUT\",\"content\":\"hi\"}}\n{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"content\":\"{big_reply}\"}}"
        ),
    )
    .expect("write tr2");
    let turn2 = load_current_turn_with_limits(&tr2, 4096, 65536, 64).expect("scan tr2");
    assert_eq!(turn2.last_user_step, Some(0));
    assert!(turn2.planner_responses.is_empty());

    let _ = fs::remove_dir_all(&dir);
}
