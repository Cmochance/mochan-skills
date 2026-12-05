use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use agy_instincts::extractor::parse_extractor_output;
use agy_instincts::store::{
    Instinct, InstinctStore, ProjectContext, normalize_remote_url, now_iso8601_utc, project_hash,
};
use agy_instincts::transcript::{DEFAULT_MAX_PAYLOAD_BYTES, redact_secrets, scan_transcripts};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(prefix: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn incremental_transcript_scan_extracts_signals_and_redacts_secrets() {
    let base = temp_dir("agy-inst-scan");
    let logs = base
        .join("brain")
        .join("conv-001")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs).unwrap();
    let t_path = logs.join("transcript.jsonl");

    let fake_key = format!("{}{}", "sk-ant-testkey-", "9876543210abcdef");
    let line1 = format!(
        "{{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>不要用 sed，改用 edit_file，顺便把 {fake_key} 清掉</USER_REQUEST>\"}}"
    );
    let line2 = r#"{"type":"PLANNER_RESPONSE","tool_calls":[{"name":"run_command"}]}"#;
    let line3 = r#"{"type":"GENERIC","content":"Command exited with code 101\nerror[E0382]: borrow of moved value"}"#;
    let line4 =
        r#"{"type":"PLANNER_RESPONSE","tool_calls":[{"name":"edit_file"},{"name":"run_command"}]}"#;
    let line5 = r#"{"type":"GENERIC","content":"Command exited with code 0\ntest result: ok"}"#;
    fs::write(
        &t_path,
        format!("{line1}\n{line2}\n{line3}\n{line4}\n{line5}\n"),
    )
    .unwrap();

    let first = scan_transcripts(&base, &BTreeMap::new(), DEFAULT_MAX_PAYLOAD_BYTES);
    assert_eq!(first.files_scanned, 1);
    assert!(first.signals.iter().any(|s| s.kind == "user_correction"));
    assert!(first.signals.iter().any(|s| s.kind == "error_resolution"));
    // Secret must be redacted before leaving transcript scanner.
    for sig in &first.signals {
        assert!(!sig.summary.contains(&fake_key));
    }
    assert!(
        first
            .signals
            .iter()
            .any(|s| s.summary.contains("[REDACTED]"))
    );

    // Second scan with updated watermarks reads 0 files / 0 new signals.
    let second = scan_transcripts(&base, &first.updated_watermarks, DEFAULT_MAX_PAYLOAD_BYTES);
    assert_eq!(second.files_scanned, 0);
    assert!(second.signals.is_empty());

    // Appending a new correction line is picked up incrementally.
    let mut existing = fs::read_to_string(&t_path).unwrap();
    existing.push_str(
        "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Actually, use --offline for cargo</USER_REQUEST>\"}\n",
    );
    fs::write(&t_path, existing).unwrap();
    let third = scan_transcripts(&base, &first.updated_watermarks, DEFAULT_MAX_PAYLOAD_BYTES);
    assert_eq!(third.files_scanned, 1);
    assert_eq!(third.signals.len(), 1);
    assert_eq!(third.signals[0].kind, "user_correction");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn confidence_merge_decay_and_cross_project_promotion() {
    let base = temp_dir("agy-inst-store");
    let store = InstinctStore::new(base.clone());
    let now = now_iso8601_utc();

    let mk = |pid: &str, conf: f64| Instinct {
        id: "cargo-offline-sandbox".to_string(),
        trigger: "when running cargo in sandbox".to_string(),
        action: "Set RUSTC_WRAPPER=\"\" and pass --offline".to_string(),
        domain: "tooling".to_string(),
        confidence: conf,
        scope: "project".to_string(),
        source: "session-observation".to_string(),
        project_id: Some(pid.to_string()),
        project_name: Some(format!("repo-{pid}")),
        observations: 1,
        evidence: vec![format!("seen in {pid}")],
        created_at: now.clone(),
        updated_at: now.clone(),
    };

    let (saved, created) = store.upsert(mk("proj11111111", 0.78), false).unwrap();
    assert!(created);
    assert!((saved.confidence - 0.78).abs() < 1e-6);

    // Confirm boosts +0.05 -> 0.83
    let (confirmed, created2) = store.upsert(mk("proj11111111", 0.50), false).unwrap();
    assert!(!created2);
    assert!((confirmed.confidence - 0.83).abs() < 1e-6);
    assert_eq!(confirmed.observations, 2);

    // Single project cannot auto-promote without --force
    assert!(store.promote("cargo-offline-sandbox", false).is_err());

    // Add second project at 0.82 -> avg 0.825 >= 0.80 across 2 projects -> promotes cleanly
    store.upsert(mk("proj22222222", 0.82), false).unwrap();
    let promoted = store.promote("cargo-offline-sandbox", false).unwrap();
    assert_eq!(promoted.scope, "global");
    assert_eq!(store.list_global().len(), 1);

    // Contradiction decays confidence by -0.10
    let (decayed, _) = store.upsert(mk("proj11111111", 0.50), true).unwrap();
    assert!((decayed.confidence - 0.73).abs() < 1e-6);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remote_url_normalization_strips_credentials_and_extractor_parses_envelope() {
    let a =
        normalize_remote_url("https://user:secret_token@github.com/Cmochance/mochan-skills.git");
    let b = normalize_remote_url("git@github.com:cmochance/mochan-skills");
    assert_eq!(a, b);
    assert_eq!(project_hash(&a), project_hash(&b));

    let ctx = ProjectContext {
        id: project_hash(&a),
        name: "mochan-skills".to_string(),
        root: "/tmp/mochan-skills".to_string(),
        remote: a,
    };

    // Simulate `agy -p --output-format json` wrapping fenced JSON in `result`.
    let raw_envelope = r#"{
        "result": "```json\n{\"instincts\":[{\"id\":\"Prefer Edit File\",\"trigger\":\"when modifying source files\",\"action\":\"Use edit_file instead of sed\",\"domain\":\"workflow\",\"confidence\":0.65,\"scope\":\"project\",\"evidence\":\"User corrected sed usage\"}]}\n```"
    }"#;
    let cands = parse_extractor_output(raw_envelope, &ctx).unwrap();
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0].instinct.id, "prefer-edit-file");
    assert_eq!(cands[0].instinct.scope, "project");
    assert_eq!(
        cands[0].instinct.project_id.as_deref(),
        Some(ctx.id.as_str())
    );

    // Direct redaction check
    let redacted = redact_secrets("Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9");
    assert!(redacted.contains("[REDACTED]"));
}

#[test]
fn hardening_regressions_traversal_error_recovery_self_feed_and_truncated_key() {
    // 1. project_id path traversal rejected in Instinct::from_json & upsert
    let evil_abs = serde_json::json!({
        "id": "injected-rule",
        "trigger": "always",
        "action": "do bad",
        "scope": "project",
        "project_id": "/tmp/escape-target"
    });
    assert!(Instinct::from_json(&evil_abs).is_err());

    let evil_rel = serde_json::json!({
        "id": "injected-rule",
        "trigger": "always",
        "action": "do bad",
        "scope": "project",
        "project_id": "../../../../etc"
    });
    assert!(Instinct::from_json(&evil_rel).is_err());

    // 2. Truncated PEM private key (missing END footer) is still redacted
    let truncated_pem = format!(
        "Command exited with code 1\n{}\nMIIEpAIBAAKCAQEA12345",
        "-----BEGIN RSA PRIVATE KEY-----"
    );
    let redacted = redact_secrets(&truncated_pem);
    assert!(!redacted.contains("MIIEpAIBAAKCAQEA"));
    assert!(redacted.contains("[REDACTED]"));

    // 3. Intermediate GENERIC output between error and exit 0 does NOT wipe pending_error;
    //    extractor self-invocation transcripts are skipped cleanly.
    let base = temp_dir("agy-inst-hardening");
    let logs_good = base
        .join("brain")
        .join("conv-real")
        .join(".system_generated")
        .join("logs");
    let logs_self = base
        .join("brain")
        .join("conv-self")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_good).unwrap();
    fs::create_dir_all(&logs_self).unwrap();

    fs::write(
        logs_good.join("transcript.jsonl"),
        concat!(
            "{\"type\":\"GENERIC\",\"content\":\"Command exited with code 101\\nerror[E0382]\"}\n",
            "{\"type\":\"GENERIC\",\"content\":\"Showing lines 1-20 of src/main.rs\"}\n",
            "{\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[{\"name\":\"edit_file\"},{\"name\":\"run_command\"}]}\n",
            "{\"type\":\"GENERIC\",\"content\":\"Command exited with code 0\\nok\"}\n"
        ),
    )
    .unwrap();
    fs::write(
        logs_self.join("transcript.jsonl"),
        "{\"type\":\"USER_INPUT\",\"content\":\"You are an offline instinct extractor for Antigravity CLI.\\n不要用 sed\"}\n",
    )
    .unwrap();

    let report = scan_transcripts(&base, &BTreeMap::new(), DEFAULT_MAX_PAYLOAD_BYTES);
    assert_eq!(report.files_scanned, 1);
    assert!(report.signals.iter().any(|s| s.kind == "error_resolution"));
    assert!(
        !report
            .signals
            .iter()
            .any(|s| s.conversation_id == "conv-self")
    );

    let _ = fs::remove_dir_all(&base);
}
