use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use agy_stats::cli::parse_args;
use agy_stats::skills::{collect_asset_usage_at, render_skills_report};
use agy_stats::time_util::CivilDate;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_data_dir() -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("agy-stats-skills-test-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn parses_skills_flag() {
    let args: Vec<String> = vec!["--skills".into(), "--json".into()];
    let parsed = parse_args(&args).unwrap();
    assert!(parsed.skills);
    assert!(parsed.json);
}

#[test]
fn collects_skills_mcp_and_subagents_across_7d_and_30d() {
    let base = temp_data_dir();
    let logs = base
        .join("brain")
        .join("conv-a")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs).unwrap();

    let lines = [
        // Within 7d of 2026-12-05
        r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-04T10:00:00Z","model":"gemini-4-neon","tool_calls":[{"name":"read_file","args":{"Path":"\"/Users/u/.gemini/config/skills/adaptive-review/SKILL.md\""}},{"name":"call_mcp_tool","args":{"ServerName":"\"linear\"","ToolName":"\"list_issues\""}},{"name":"invoke_subagent","args":{"TypeName":"\"research\""}}]}"#,
        // Within 30d but older than 7d
        r#"{"type":"PLANNER_RESPONSE","created_at":"2026-11-20T10:00:00Z","model":"gemini-4-neon","tool_calls":[{"name":"read_file","args":{"Path":"\"/Users/u/.gemini/config/skills/adaptive-review/SKILL.md\""}},{"name":"call_mcp_tool","args":{"ServerName":"\"linear\"","ToolName":"\"get_issue\""}}]}"#,
        // Older than 30d (still counted in total)
        r#"{"type":"PLANNER_RESPONSE","created_at":"2026-10-01T10:00:00Z","model":"gemini-4-neon","tool_calls":[{"name":"invoke_subagent","args":{"TypeName":"\"research\""}}]}"#,
    ];
    fs::write(
        logs.join("transcript.jsonl"),
        format!("{}\n", lines.join("\n")),
    )
    .unwrap();

    let today = CivilDate::from_iso("2026-12-05").unwrap();
    let stats = collect_asset_usage_at(&base, false, "", None, today);
    assert_eq!(stats.sessions_scanned, 1);

    let ar = stats.skills.get("adaptive-review").unwrap();
    assert_eq!(ar.calls_7d, 1);
    assert_eq!(ar.calls_30d, 2);
    assert_eq!(ar.calls_total, 2);

    assert_eq!(
        stats.mcp_tools.get("linear/list_issues").unwrap().calls_7d,
        1
    );
    assert_eq!(
        stats.mcp_tools.get("linear/get_issue").unwrap().calls_30d,
        1
    );
    assert_eq!(stats.mcp_tools.get("linear/get_issue").unwrap().calls_7d, 0);

    let res = stats.subagents.get("research").unwrap();
    assert_eq!(res.calls_7d, 1);
    assert_eq!(res.calls_30d, 1);
    assert_eq!(res.calls_total, 2);

    let rendered = render_skills_report(&stats, Some(90));
    assert!(rendered.contains("adaptive-review"));
    assert!(rendered.contains("linear/list_issues"));
    assert!(rendered.contains("research"));

    let _ = fs::remove_dir_all(&base);
}
