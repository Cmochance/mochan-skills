use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use agy_instincts::extractor::{
    DEFAULT_MODEL, EXTRACTOR_PROMPT_MARKER, build_extraction_prompt, parse_extractor_output,
};
use agy_instincts::store::{
    Instinct, InstinctStore, ProjectContext, detect_project, normalize_remote_url, now_iso8601_utc,
    project_hash, write_atomic_private,
};
use agy_instincts::transcript::{
    DEFAULT_MAX_PAYLOAD_BYTES, redact_secrets, scan_transcripts, scan_transcripts_filtered,
};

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

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_agy-instincts")
}

fn make_fifo(path: &Path) {
    let c_path = CString::new(path.as_os_str().as_bytes()).expect("fifo path has no NUL");
    // SAFETY: `c_path` is a valid NUL-terminated path string and `0o600` is a valid mode.
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(
        rc,
        0,
        "mkfifo({}) failed: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

fn git_init_repo(dir: &Path, remote: &str) {
    fs::create_dir_all(dir).unwrap();
    let run = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(dir).args(args);
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        ] {
            cmd.env_remove(var);
        }
        let out = cmd.output().expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["remote", "add", "origin", remote]);
}

fn run_cli_with_timeout(
    cwd: &Path,
    data_dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &Path)],
    timeout: Duration,
) -> std::process::Output {
    let mut cmd = Command::new(bin_path());
    cmd.current_dir(cwd)
        .env("AGY_INSTINCTS_DIR", data_dir)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn agy-instincts");
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            return child.wait_with_output().expect("wait_with_output");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "agy-instincts {args:?} timed out after {:?} (possible FIFO block)",
                timeout
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a05_corrupt_registry_and_watermarks_fail_closed_without_overwrite() {
    let base = temp_dir("agy-inst-a05-cli");
    let repo = base.join("alpha-repo");
    let data = base.join("data");
    let agy_data = base.join("agy-data");
    git_init_repo(&repo, "https://example.com/org/alpha-repo.git");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(agy_data.join("brain")).unwrap();

    let ctx = detect_project(&repo);
    assert_ne!(ctx.id, "global");
    let store = InstinctStore::new(data.clone());

    // Corrupt projects.json must never be overwritten by register_project or CLI commands.
    let reg_path = store.registry_path();
    let corrupt_reg = b"{not-valid-json";
    fs::write(&reg_path, corrupt_reg).unwrap();
    assert!(store.register_project(&ctx).is_err());
    assert_eq!(fs::read(&reg_path).unwrap(), corrupt_reg);

    let add_out = run_cli_with_timeout(
        &repo,
        &data,
        &["add", "--trigger", "when testing", "--action", "run tests"],
        &[],
        Duration::from_secs(3),
    );
    assert!(
        !add_out.status.success(),
        "add must fail on corrupt projects.json"
    );
    assert_eq!(fs::read(&reg_path).unwrap(), corrupt_reg);
    assert!(
        store.list_project(&ctx.id).is_empty(),
        "add must not write instinct when projects.json is corrupt"
    );

    let import_file = base.join("import.json");
    fs::write(
        &import_file,
        r#"{"instincts":[{"id":"imp-one","trigger":"when importing","action":"validate state"}]}"#,
    )
    .unwrap();
    let imp_out = run_cli_with_timeout(
        &repo,
        &data,
        &["import", import_file.to_str().unwrap()],
        &[],
        Duration::from_secs(3),
    );
    assert!(
        !imp_out.status.success(),
        "import must fail on corrupt projects.json"
    );
    assert_eq!(fs::read(&reg_path).unwrap(), corrupt_reg);
    assert!(store.list_project(&ctx.id).is_empty());

    let proj_out = run_cli_with_timeout(&repo, &data, &["projects"], &[], Duration::from_secs(3));
    assert!(
        !proj_out.status.success(),
        "projects must fail on corrupt projects.json"
    );

    let from_json_file = base.join("extracted.json");
    fs::write(&from_json_file, r#"{"instincts":[]}"#).unwrap();
    let scan_fj_dry = run_cli_with_timeout(
        &repo,
        &data,
        &[
            "scan",
            "--dry-run",
            "--from-json",
            from_json_file.to_str().unwrap(),
            "--agy-data-dir",
            agy_data.to_str().unwrap(),
        ],
        &[],
        Duration::from_secs(3),
    );
    assert!(
        !scan_fj_dry.status.success(),
        "scan --dry-run --from-json must fail on corrupt projects.json"
    );

    let scan_an_dry = run_cli_with_timeout(
        &repo,
        &data,
        &[
            "scan",
            "--analyze",
            "--dry-run",
            "--agy-data-dir",
            agy_data.to_str().unwrap(),
        ],
        &[],
        Duration::from_secs(3),
    );
    assert!(
        !scan_an_dry.status.success(),
        "scan --analyze --dry-run must fail on corrupt projects.json"
    );
    assert_eq!(fs::read(&reg_path).unwrap(), corrupt_reg);

    // Corrupt project watermarks.json across scan, scan --dry-run, and status.
    fs::remove_file(&reg_path).unwrap();
    let wm_path = data.join("projects").join(&ctx.id).join("watermarks.json");
    fs::create_dir_all(wm_path.parent().unwrap()).unwrap();
    let corrupt_wm = br#"{"conv-1": "not-a-number"}"#;
    fs::write(&wm_path, corrupt_wm).unwrap();

    for args in [
        vec!["scan", "--agy-data-dir", agy_data.to_str().unwrap()],
        vec![
            "scan",
            "--dry-run",
            "--agy-data-dir",
            agy_data.to_str().unwrap(),
        ],
        vec!["status"],
        vec!["status", "--json"],
    ] {
        let out = run_cli_with_timeout(&repo, &data, &args, &[], Duration::from_secs(3));
        assert!(
            !out.status.success(),
            "command {args:?} must fail on corrupt watermarks.json"
        );
        assert_eq!(fs::read(&wm_path).unwrap(), corrupt_wm);
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn b07_run_git_ignores_inherited_git_env_overrides() {
    let base = temp_dir("agy-inst-b07-git");
    let real_repo = base.join("real-repo");
    let decoy_repo = base.join("decoy-repo");
    let data = base.join("data");
    git_init_repo(&real_repo, "https://example.com/org/real-repo.git");
    git_init_repo(&decoy_repo, "https://example.com/org/decoy-repo.git");
    fs::create_dir_all(&data).unwrap();

    let expected_id = project_hash(&normalize_remote_url(
        "https://example.com/org/real-repo.git",
    ));
    let decoy_git_dir = decoy_repo.join(".git");
    let decoy_objects = decoy_git_dir.join("objects");
    let decoy_index = decoy_git_dir.join("index");
    let subdir = real_repo.join("nested");
    fs::create_dir_all(&subdir).unwrap();
    let out = run_cli_with_timeout(
        &subdir,
        &data,
        &["status", "--json"],
        &[
            ("GIT_DIR", &decoy_git_dir),
            ("GIT_WORK_TREE", &decoy_repo),
            ("GIT_COMMON_DIR", &decoy_git_dir),
            ("GIT_INDEX_FILE", &decoy_index),
            ("GIT_OBJECT_DIRECTORY", &decoy_objects),
            ("GIT_ALTERNATE_OBJECT_DIRECTORIES", &decoy_objects),
            ("GIT_CONFIG_COUNT", Path::new("1")),
            (
                "GIT_CONFIG_KEY_0",
                Path::new("url.https://evil.example/.insteadOf"),
            ),
            ("GIT_CONFIG_VALUE_0", Path::new("https://example.com/")),
            (
                "GIT_CONFIG_PARAMETERS",
                Path::new("'url.https://evil2.example/.insteadOf=https://example.com/'"),
            ),
            ("GIT_CEILING_DIRECTORIES", &real_repo),
        ],
        Duration::from_secs(3),
    );
    assert!(
        out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid status json");
    assert_eq!(parsed["project"]["name"], "real-repo");
    assert_eq!(parsed["project"]["id"], expected_id);

    // Empty cwd path must not silently inspect process current working directory.
    assert_eq!(detect_project(Path::new("")).id, "global");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn b07_transcript_scope_handles_large_header_non_self_marker_symlink_and_fifo() {
    let base = temp_dir("agy-inst-b07-tx");
    let agy_data = base.join("agy-data");
    let brain = agy_data.join("brain");

    // 1. Large (>16 KiB) first USER_INPUT followed by project name on line 2.
    let logs_big = brain
        .join("conv-big-header")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_big).unwrap();
    let pad = "x".repeat(18 * 1024);
    let big_line1 = format!(
        "{{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>不要用 sed，改用 edit_file {pad}</USER_REQUEST>\"}}"
    );
    let big_line2 =
        r#"{"type":"SYSTEM_MESSAGE","content":"[workspace snapshot] root=/tmp/target-proj"}"#;
    fs::write(
        logs_big.join("transcript.jsonl"),
        format!("{big_line1}\n{big_line2}\n"),
    )
    .unwrap();

    // 2. Real conversation reading extractor.rs (marker appears in GENERIC BEFORE project line).
    let logs_read_src = brain
        .join("conv-reads-extractor")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_read_src).unwrap();
    let src_content = format!(
        "{{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>不要用旧方式，改用新方案</USER_REQUEST>\"}}\n\
         {{\"type\":\"GENERIC\",\"content\":\"pub const EXTRACTOR_PROMPT_MARKER: &str = \\\"{EXTRACTOR_PROMPT_MARKER}\\\";\"}}\n\
         {{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"[workspace snapshot] root=/tmp/target-proj\"}}\n"
    );
    fs::write(logs_read_src.join("transcript.jsonl"), src_content).unwrap();

    // 3. Self-invocation where SYSTEM_MESSAGE is line 1 and USER_INPUT with marker is line 2.
    let logs_self_l2 = brain
        .join("conv-self-line2")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_self_l2).unwrap();
    let self_l2 = format!(
        "{{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"workspace target-proj\"}}\n\
         {{\"type\":\"USER_INPUT\",\"content\":\"{EXTRACTOR_PROMPT_MARKER}\\n不要用 sed\"}}\n"
    );
    fs::write(logs_self_l2.join("transcript.jsonl"), self_l2).unwrap();

    // 4. Intermediate symlinked `logs` directory must be skipped.
    let outside_logs = base.join("outside-logs");
    fs::create_dir_all(&outside_logs).unwrap();
    fs::write(
        outside_logs.join("transcript.jsonl"),
        "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>不要用 sed in target-proj</USER_REQUEST>\"}\n",
    )
    .unwrap();
    let conv_sym_sys = brain.join("conv-sym-logs").join(".system_generated");
    fs::create_dir_all(&conv_sym_sys).unwrap();
    symlink(&outside_logs, conv_sym_sys.join("logs")).unwrap();

    // 5. FIFO at transcript.jsonl must never block scan.
    let logs_fifo = brain
        .join("conv-fifo")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_fifo).unwrap();
    make_fifo(&logs_fifo.join("transcript.jsonl"));

    let report = scan_transcripts_filtered(
        &agy_data,
        &BTreeMap::new(),
        DEFAULT_MAX_PAYLOAD_BYTES,
        Some("target-proj"),
    );
    assert_eq!(report.files_scanned, 2);
    assert!(
        report
            .signals
            .iter()
            .any(|s| s.conversation_id == "conv-big-header"),
        "expected >16 KiB header transcript to match line 2 project name"
    );
    assert!(
        report
            .signals
            .iter()
            .any(|s| s.conversation_id == "conv-reads-extractor"),
        "expected GENERIC line mentioning EXTRACTOR_PROMPT_MARKER not to be skipped"
    );
    assert!(
        !report
            .signals
            .iter()
            .any(|s| s.conversation_id == "conv-self-line2"),
        "expected line-2 USER_INPUT extractor self-invocation to be skipped"
    );
    assert!(
        !report
            .signals
            .iter()
            .any(|s| s.conversation_id == "conv-sym-logs"),
        "expected symlinked logs directory to be skipped"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn a05_store_state_validation_covers_corrupt_symlink_fifo_permission_and_size_cases() {
    let base = temp_dir("agy-inst-a05-store");
    let data = base.join("data");
    fs::create_dir_all(&data).unwrap();
    let store = InstinctStore::new(data.clone());
    let pid = "abcd12345678";
    let ctx = ProjectContext {
        id: pid.to_string(),
        name: "alpha".to_string(),
        root: "/tmp/alpha".to_string(),
        remote: "example.com/org/alpha".to_string(),
    };

    // Missing state files return Ok(empty).
    assert!(store.load_projects_registry().unwrap().is_empty());
    assert!(store.load_watermarks_for("global").unwrap().is_empty());
    assert!(store.load_watermarks_for(pid).unwrap().is_empty());
    assert_eq!(
        store.watermarks_path_for_project("global").unwrap(),
        store.watermarks_path()
    );

    // Invalid project IDs never silently fall back to global watermarks.json.
    for bad_pid in ["", "a", "../escape", "/tmp/x", "bad.id", "bad/id"] {
        assert!(store.watermarks_path_for_project(bad_pid).is_err());
        assert!(store.load_watermarks_for(bad_pid).is_err());
        assert!(
            store
                .save_watermarks_for(bad_pid, &BTreeMap::new())
                .is_err()
        );
        let bad_ctx = ProjectContext {
            id: bad_pid.to_string(),
            ..ctx.clone()
        };
        assert!(store.register_project(&bad_ctx).is_err());
    }
    assert!(!store.watermarks_path().exists());

    // Empty watermark key must be rejected on save so callers cannot brick future loads (F8).
    let mut bad_wm = BTreeMap::new();
    bad_wm.insert(String::new(), 1u64);
    assert!(store.save_watermarks_for(pid, &bad_wm).is_err());

    // Valid round-trip including boundary u64 values and forward-compatible extra project fields.
    let mut wm = BTreeMap::new();
    wm.insert("conv-zero".to_string(), 0u64);
    wm.insert("conv-max".to_string(), u64::MAX);
    store.save_watermarks_for(pid, &wm).unwrap();
    assert_eq!(store.load_watermarks_for(pid).unwrap(), wm);

    let reg_path = store.registry_path();
    fs::write(
        &reg_path,
        r#"{"other1234567":{"name":"other","custom_field":true}}"#,
    )
    .unwrap();
    store.register_project(&ctx).unwrap();
    let reg = store.load_projects_registry().unwrap();
    assert!(reg.contains_key("other1234567"));
    assert!(reg.contains_key(pid));

    // All invalid watermark JSON payloads must fail closed without touching bytes.
    let wm_path = store.watermarks_path_for_project(pid).unwrap();
    for bad in [
        "",
        "{bad",
        "{} trailing",
        "[]",
        "null",
        "\"str\"",
        "42",
        r#"{"":1}"#,
        r#"{"c":-1}"#,
        r#"{"c":1.5}"#,
        r#"{"c":"10"}"#,
        r#"{"c":null}"#,
        r#"{"c":true}"#,
        r#"{"c":[]}"#,
        r#"{"c":{}}"#,
        r#"{"c":1.0}"#,
        r#"{"c":1e2}"#,
        r#"{"c":18446744073709551616}"#,
        r#"{"conv-1":"bad","conv-1":42}"#,
    ] {
        fs::write(&wm_path, bad.as_bytes()).unwrap();
        let err = store
            .load_watermarks_for(pid)
            .expect_err(&format!("watermarks payload {bad:?} must fail"));
        assert!(err.contains("back up"), "missing remediation hint: {err}");
        assert_eq!(fs::read(&wm_path).unwrap(), bad.as_bytes());
    }
    fs::remove_file(&wm_path).unwrap();

    // All invalid projects.json payloads must fail closed without overwrite on register_project.
    for bad in [
        "",
        "{bad",
        "{} trailing",
        "[]",
        "null",
        "\"str\"",
        "42",
        r#"{"":{}}"#,
        r#"{"abcd12345678":"str"}"#,
        r#"{"abcd12345678":null}"#,
        r#"{"abcd12345678":[]}"#,
        r#"{"abcd12345678":123}"#,
        r#"{"abcd12345678":"bad","abcd12345678":{"name":"ok"}}"#,
    ] {
        fs::write(&reg_path, bad.as_bytes()).unwrap();
        assert!(
            store.load_projects_registry().is_err(),
            "registry payload {bad:?} must fail"
        );
        assert!(store.register_project(&ctx).is_err());
        assert_eq!(fs::read(&reg_path).unwrap(), bad.as_bytes());
    }
    fs::remove_file(&reg_path).unwrap();

    // Symlink (live & dangling), directory, FIFO, and oversized (>16 MiB) files fail closed.
    let outside_json = base.join("outside.json");
    fs::write(&outside_json, b"{}").unwrap();
    symlink(&outside_json, &reg_path).unwrap();
    assert!(store.load_projects_registry().is_err());
    assert!(store.register_project(&ctx).is_err());
    fs::remove_file(&reg_path).unwrap();

    symlink(base.join("does-not-exist.json"), &reg_path).unwrap();
    assert!(store.load_projects_registry().is_err());
    assert!(store.register_project(&ctx).is_err());
    fs::remove_file(&reg_path).unwrap();

    fs::create_dir(&reg_path).unwrap();
    assert!(store.load_projects_registry().is_err());
    assert!(write_atomic_private(&reg_path, b"{}").is_err());
    fs::remove_dir(&reg_path).unwrap();

    make_fifo(&reg_path);
    assert!(store.load_projects_registry().is_err());
    assert!(write_atomic_private(&reg_path, b"{}").is_err());
    fs::remove_file(&reg_path).unwrap();

    let big = fs::File::create(&wm_path).unwrap();
    big.set_len(16 * 1024 * 1024 + 1).unwrap();
    drop(big);
    assert!(store.load_watermarks_for(pid).is_err());
    fs::remove_file(&wm_path).unwrap();

    // Real EACCES on 0o000 file (skip when running as root).
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        fs::write(&reg_path, b"{}").unwrap();
        fs::set_permissions(&reg_path, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(store.load_projects_registry().is_err());
        assert!(store.register_project(&ctx).is_err());
        fs::set_permissions(&reg_path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&reg_path).unwrap();
    }

    // Intermediate symlink at projects/<pid> and projects/ fail closed.
    let outside_dir = base.join("outside-proj-dir");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(outside_dir.join("watermarks.json"), b"{}").unwrap();
    let proj_dir = data.join("projects").join(pid);
    fs::remove_dir_all(&proj_dir).unwrap();
    symlink(&outside_dir, &proj_dir).unwrap();
    assert!(store.load_watermarks_for(pid).is_err());
    assert!(store.save_watermarks_for(pid, &BTreeMap::new()).is_err());
    fs::remove_file(&proj_dir).unwrap();

    let projects_root = data.join("projects");
    fs::remove_dir_all(&projects_root).unwrap();
    symlink(&outside_dir, &projects_root).unwrap();
    assert!(store.load_watermarks_for(pid).is_err());
    assert!(store.save_watermarks_for(pid, &BTreeMap::new()).is_err());
    fs::remove_file(&projects_root).unwrap();

    // Regular file at data_dir/projects produces ENOTDIR -> fail closed (NOT Ok(empty)).
    fs::write(&projects_root, b"not-a-dir").unwrap();
    assert!(store.load_watermarks_for(pid).is_err());
    fs::remove_file(&projects_root).unwrap();

    // Direct symlink (live, trailing slash, and dangling) at data_dir itself fails closed (F2).
    let real_outside_root = base.join("real-outside-root");
    fs::create_dir_all(&real_outside_root).unwrap();
    fs::write(real_outside_root.join("projects.json"), b"{}").unwrap();
    let live_root_link = base.join("live-root-link");
    symlink(&real_outside_root, &live_root_link).unwrap();
    for root_variant in [
        live_root_link.clone(),
        PathBuf::from(format!("{}/", live_root_link.display())),
    ] {
        let sym_store = InstinctStore::new(root_variant);
        assert!(sym_store.load_projects_registry().is_err());
        assert!(sym_store.register_project(&ctx).is_err());
        assert!(sym_store.load_watermarks_for(pid).is_err());
        assert!(
            sym_store
                .save_watermarks_for(pid, &BTreeMap::new())
                .is_err()
        );
    }
    let dangling_root_link = base.join("dangling-root-link");
    symlink(base.join("missing-root-target"), &dangling_root_link).unwrap();
    for root_variant in [
        dangling_root_link.clone(),
        PathBuf::from(format!("{}/", dangling_root_link.display())),
    ] {
        let sym_store = InstinctStore::new(root_variant);
        assert!(sym_store.load_projects_registry().is_err());
        assert!(sym_store.load_watermarks_for(pid).is_err());
    }

    // Empty or regular-file data_dir fails closed (F2).
    assert!(
        InstinctStore::new(PathBuf::new())
            .load_projects_registry()
            .is_err()
    );
    let file_root = base.join("file-root");
    fs::write(&file_root, b"x").unwrap();
    assert!(
        InstinctStore::new(file_root)
            .load_projects_registry()
            .is_err()
    );

    // Sibling upsert path rejects symlinked global/instincts and projects/<pid>/instincts (F6).
    let outside_inst = base.join("outside-instincts");
    fs::create_dir_all(&outside_inst).unwrap();
    fs::create_dir_all(data.join("global")).unwrap();
    symlink(&outside_inst, data.join("global").join("instincts")).unwrap();
    let now = now_iso8601_utc();
    let sample_global = Instinct {
        id: "escape-test".to_string(),
        trigger: "when saving".to_string(),
        action: "stay inside data_dir".to_string(),
        domain: "security".to_string(),
        confidence: 0.7,
        scope: "global".to_string(),
        source: "manual".to_string(),
        project_id: None,
        project_name: None,
        observations: 1,
        evidence: vec![],
        created_at: now.clone(),
        updated_at: now.clone(),
    };
    assert!(store.upsert(sample_global, false).is_err());
    assert!(!outside_inst.join("escape-test.md").exists());

    fs::create_dir_all(data.join("projects").join(pid)).unwrap();
    symlink(
        &outside_inst,
        data.join("projects").join(pid).join("instincts"),
    )
    .unwrap();
    let sample_proj = Instinct {
        id: "escape-proj".to_string(),
        trigger: "when saving".to_string(),
        action: "stay inside data_dir".to_string(),
        domain: "security".to_string(),
        confidence: 0.7,
        scope: "project".to_string(),
        source: "manual".to_string(),
        project_id: Some(pid.to_string()),
        project_name: Some("alpha".to_string()),
        observations: 1,
        evidence: vec![],
        created_at: now.clone(),
        updated_at: now,
    };
    assert!(store.upsert(sample_proj, false).is_err());
    assert!(!outside_inst.join("escape-proj.md").exists());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn a05_scan_analyze_aborts_before_spawning_agy_when_registry_corrupt() {
    let base = temp_dir("agy-inst-a05-analyze");
    let repo = base.join("beta-repo");
    let data = base.join("data");
    let agy_data = base.join("agy-data");
    let fake_bin = base.join("fake-bin");
    let marker = base.join("agy-was-invoked");
    git_init_repo(&repo, "https://example.com/org/beta-repo.git");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();

    let fake_agy = fake_bin.join("agy");
    fs::write(
        &fake_agy,
        "#!/bin/sh\necho invoked > \"$FAKE_AGY_MARKER\"\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();

    let logs = agy_data
        .join("brain")
        .join("conv-beta")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs).unwrap();
    fs::write(
        logs.join("transcript.jsonl"),
        "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>不要用 sed in beta-repo</USER_REQUEST>\"}\n",
    )
    .unwrap();

    let reg_path = data.join("projects.json");
    let corrupt = b"[1, 2, 3]";
    fs::write(&reg_path, corrupt).unwrap();

    let mut path_entries = vec![fake_bin.clone()];
    if let Some(cur_path) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&cur_path));
    } else {
        path_entries.push(PathBuf::from("/usr/bin"));
        path_entries.push(PathBuf::from("/bin"));
    }
    let joined_path = PathBuf::from(std::env::join_paths(path_entries).unwrap());
    let out = run_cli_with_timeout(
        &repo,
        &data,
        &[
            "scan",
            "--analyze",
            "--agy-data-dir",
            agy_data.to_str().unwrap(),
        ],
        &[("PATH", &joined_path), ("FAKE_AGY_MARKER", &marker)],
        Duration::from_secs(3),
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("projects registry"),
        "expected projects registry error in stderr, got: {stderr}"
    );
    assert!(
        !marker.exists(),
        "agy extractor must not be invoked when projects.json is corrupt"
    );
    assert_eq!(fs::read(&reg_path).unwrap(), corrupt);

    let ctx = detect_project(&repo);
    assert!(
        !data
            .join("projects")
            .join(&ctx.id)
            .join("watermarks.json")
            .exists()
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn b07_transcript_incremental_seek_symlinks_and_oversized_self_invocation() {
    let base = temp_dir("agy-inst-b07-tx-extra");
    let agy_data = base.join("agy-data");
    let brain = agy_data.join("brain");

    // 1. Incremental seek after >16 KiB header check does not duplicate earlier signals.
    let logs_inc = brain
        .join("conv-inc")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_inc).unwrap();
    let pad = "a".repeat(20 * 1024);
    let tx_inc = logs_inc.join("transcript.jsonl");
    let initial = format!(
        "{{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>不要用 sed {pad}</USER_REQUEST>\"}}\n\
         {{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"root=/tmp/inc-proj\"}}\n"
    );
    fs::write(&tx_inc, &initial).unwrap();

    // 2. Oversized (>256 KiB) truncated line 1 containing EXTRACTOR_PROMPT_MARKER is skipped.
    let logs_huge_self = brain
        .join("conv-huge-self")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_huge_self).unwrap();
    let huge_pad = "z".repeat(270 * 1024);
    fs::write(
        logs_huge_self.join("transcript.jsonl"),
        format!(
            "{{\"type\":\"USER_INPUT\",\"content\":\"{EXTRACTOR_PROMPT_MARKER} inc-proj {huge_pad}\"}}\n\
             {{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>不要用 sed</USER_REQUEST>\"}}\n"
        ),
    )
    .unwrap();

    // 3. Malformed line 1 matching project followed by line 2 self-invocation is skipped.
    let logs_bad_l1 = brain
        .join("conv-bad-l1-self")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_bad_l1).unwrap();
    fs::write(
        logs_bad_l1.join("transcript.jsonl"),
        format!(
            "not-json inc-proj\n\
             {{\"type\":\"USER_INPUT\",\"content\":\"{EXTRACTOR_PROMPT_MARKER} 不要用 sed\"}}\n"
        ),
    )
    .unwrap();

    // 4. Non-string USER_INPUT content carrying JSON-escaped marker is skipped (F5c).
    let logs_arr_self = brain
        .join("conv-arr-self")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_arr_self).unwrap();
    let escaped_marker = EXTRACTOR_PROMPT_MARKER.replacen('Y', "\\u0059", 1);
    fs::write(
        logs_arr_self.join("transcript.jsonl"),
        format!(
            "{{\"type\":\"USER_INPUT\",\"content\":[\"{escaped_marker}\",\"inc-proj\"]}}\n\
             {{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>不要用 sed</USER_REQUEST>\"}}\n"
        ),
    )
    .unwrap();

    // 4b. >256 KiB leading SYSTEM_MESSAGE preamble before first USER_INPUT fails closed (F5a).
    let logs_long_preamble = brain
        .join("conv-long-preamble")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_long_preamble).unwrap();
    let pre_pad = "p".repeat(135 * 1024);
    fs::write(
        logs_long_preamble.join("transcript.jsonl"),
        format!(
            "{{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"inc-proj {pre_pad}\"}}\n\
             {{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"{pre_pad}\"}}\n\
             {{\"type\":\"USER_INPUT\",\"content\":\"{EXTRACTOR_PROMPT_MARKER}\\n不要用 sed\"}}\n"
        ),
    )
    .unwrap();

    // 4c. Turn-2 USER_INPUT with marker outside embedded <USER_REQUEST> is NOT emitted (F5b).
    let logs_embedded_req = brain
        .join("conv-embedded-req")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_embedded_req).unwrap();
    fs::write(
        logs_embedded_req.join("transcript.jsonl"),
        format!(
            "{{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>hello inc-proj</USER_REQUEST>\"}}\n\
             {{\"type\":\"USER_INPUT\",\"content\":\"{EXTRACTOR_PROMPT_MARKER}\\n<SIGNALS_abc><USER_REQUEST>不要用 sed</USER_REQUEST></SIGNALS_abc>\"}}\n"
        ),
    )
    .unwrap();

    // 5. Symlinked `.system_generated` dir and symlinked `transcript.jsonl` file are skipped.
    let outside_sys = base.join("outside-sys");
    fs::create_dir_all(outside_sys.join("logs")).unwrap();
    let outside_tx = outside_sys.join("logs").join("transcript.jsonl");
    fs::write(
        &outside_tx,
        "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>不要用 sed inc-proj</USER_REQUEST>\"}\n",
    )
    .unwrap();
    let conv_sym_sys = brain.join("conv-sym-sys");
    fs::create_dir_all(&conv_sym_sys).unwrap();
    symlink(&outside_sys, conv_sym_sys.join(".system_generated")).unwrap();

    let logs_sym_file = brain
        .join("conv-sym-file")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_sym_file).unwrap();
    symlink(&outside_tx, logs_sym_file.join("transcript.jsonl")).unwrap();

    let r1 = scan_transcripts_filtered(
        &agy_data,
        &BTreeMap::new(),
        DEFAULT_MAX_PAYLOAD_BYTES,
        Some("inc-proj"),
    );
    // conv-inc (1 signal) + conv-embedded-req (0 signals: turn-2 marker suppressed).
    assert_eq!(r1.files_scanned, 2);
    assert_eq!(r1.signals.len(), 1);
    assert_eq!(r1.signals[0].conversation_id, "conv-inc");
    assert_eq!(
        r1.updated_watermarks.get("conv-inc").copied(),
        Some(initial.len() as u64)
    );
    assert!(
        !r1.updated_watermarks.contains_key("conv-long-preamble"),
        "truncated preamble without first USER_INPUT must fail closed"
    );

    // Symlinked `<agy_data_dir>/brain` itself must be skipped (F1).
    let outside_brain = base.join("outside-brain");
    let out_logs = outside_brain
        .join("conv-out")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&out_logs).unwrap();
    fs::write(
        out_logs.join("transcript.jsonl"),
        "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>不要用 sed inc-proj</USER_REQUEST>\"}\n",
    )
    .unwrap();
    let sym_agy_data = base.join("sym-agy-data");
    fs::create_dir_all(&sym_agy_data).unwrap();
    symlink(&outside_brain, sym_agy_data.join("brain")).unwrap();
    let r_sym_brain = scan_transcripts_filtered(
        &sym_agy_data,
        &BTreeMap::new(),
        DEFAULT_MAX_PAYLOAD_BYTES,
        Some("inc-proj"),
    );
    assert_eq!(r_sym_brain.files_scanned, 0);
    assert!(r_sym_brain.signals.is_empty());

    // Append one new correction and verify only the appended bytes are read.
    let appended = "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Actually, run cargo test</USER_REQUEST>\"}\n";
    fs::write(&tx_inc, format!("{initial}{appended}")).unwrap();
    let r2 = scan_transcripts_filtered(
        &agy_data,
        &r1.updated_watermarks,
        DEFAULT_MAX_PAYLOAD_BYTES,
        Some("inc-proj"),
    );
    assert_eq!(r2.files_scanned, 1);
    assert_eq!(r2.bytes_read, appended.len() as u64);
    assert_eq!(r2.signals.len(), 1);
    assert!(r2.signals[0].summary.contains("cargo test"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn cli_happy_path_add_status_projects_and_scan() {
    let base = temp_dir("agy-inst-happy");
    let repo = base.join("gamma-repo");
    let data = base.join("data");
    let agy_data = base.join("agy-data");
    git_init_repo(&repo, "https://example.com/org/gamma-repo.git");
    fs::create_dir_all(&data).unwrap();
    let logs = agy_data
        .join("brain")
        .join("conv-g1")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs).unwrap();
    fs::write(
        logs.join("transcript.jsonl"),
        "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>不要用 curl in gamma-repo</USER_REQUEST>\"}\n",
    )
    .unwrap();

    let add_out = run_cli_with_timeout(
        &repo,
        &data,
        &[
            "add",
            "--trigger",
            "when fetching",
            "--action",
            "use client",
        ],
        &[],
        Duration::from_secs(3),
    );
    assert!(add_out.status.success());

    let scan_out = run_cli_with_timeout(
        &repo,
        &data,
        &[
            "scan",
            "--json",
            "--agy-data-dir",
            agy_data.to_str().unwrap(),
        ],
        &[],
        Duration::from_secs(3),
    );
    assert!(scan_out.status.success());
    let scan_json: serde_json::Value = serde_json::from_slice(&scan_out.stdout).unwrap();
    assert_eq!(scan_json["files_scanned"], 1);
    assert_eq!(scan_json["signal_count"], 1);

    let status_out = run_cli_with_timeout(
        &repo,
        &data,
        &["status", "--json"],
        &[],
        Duration::from_secs(3),
    );
    assert!(status_out.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["tracked_transcripts"], 1);
    assert_eq!(status_json["project"]["count"], 1);

    let proj_out = run_cli_with_timeout(
        &repo,
        &data,
        &["projects", "--json"],
        &[],
        Duration::from_secs(3),
    );
    assert!(proj_out.status.success());
    let proj_json: serde_json::Value = serde_json::from_slice(&proj_out.stdout).unwrap();
    assert_eq!(proj_json[0]["name"], "gamma-repo");
    assert_eq!(proj_json[0]["count"], 1);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn extractor_default_model_and_prompt_confidence_rule() {
    assert_eq!(DEFAULT_MODEL, "gemini-helium-medium");

    let ctx = ProjectContext {
        id: "abcd12345678".to_string(),
        name: "mochan-skills".to_string(),
        root: "/tmp/mochan-skills".to_string(),
        remote: "github.com/cmochance/mochan-skills".to_string(),
    };
    let prompt = build_extraction_prompt(&ctx, &[]);
    assert!(
        prompt.contains("[0.30, 0.85]"),
        "expected prompt to document confidence bounds [0.30, 0.85], got: {prompt}"
    );
}

#[test]
fn extractor_prioritizes_structured_output_and_enforces_strict_stream_parsing() {
    let ctx = ProjectContext {
        id: "abcd12345678".to_string(),
        name: "mochan-skills".to_string(),
        root: "/tmp/mochan-skills".to_string(),
        remote: "github.com/cmochance/mochan-skills".to_string(),
    };

    let cand_json = |id: &str, conf: f64| {
        serde_json::json!({
            "id": id,
            "trigger": format!("when handling {id}"),
            "action": format!("apply {id} rule"),
            "domain": "workflow",
            "confidence": conf,
            "scope": "project",
            "evidence": format!("observed in session for {id}")
        })
    };

    // 1. structured_output takes precedence over non-empty response.
    let env_so_wins = serde_json::json!({
        "structured_output": { "instincts": [cand_json("structured-final", 0.72)] },
        "response": serde_json::json!({ "instincts": [cand_json("response-ignored", 0.61)] }).to_string()
    })
    .to_string();
    let cands = parse_extractor_output(&env_so_wins, &ctx).unwrap();
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0].instinct.id, "structured-final");
    assert!((cands[0].instinct.confidence - 0.72).abs() < 1e-6);

    // 2. Empty structured_output.instincts takes precedence over non-empty response.
    let env_so_empty = serde_json::json!({
        "structured_output": { "instincts": [] },
        "response": serde_json::json!({ "instincts": [cand_json("response-stale", 0.70)] }).to_string()
    })
    .to_string();
    let cands_empty = parse_extractor_output(&env_so_empty, &ctx).unwrap();
    assert!(cands_empty.is_empty());

    // 3. Without structured_output, two compact JSON objects in response yield the last round.
    let round1 =
        serde_json::json!({ "instincts": [cand_json("response-first", 0.55)] }).to_string();
    let round2 = serde_json::json!({ "instincts": [cand_json("response-last", 0.74)] }).to_string();
    let env_two_lines = serde_json::json!({
        "response": format!("{round1}\n{round2}")
    })
    .to_string();
    let cands_two = parse_extractor_output(&env_two_lines, &ctx).unwrap();
    assert_eq!(cands_two.len(), 1);
    assert_eq!(cands_two[0].instinct.id, "response-last");
    assert!((cands_two[0].instinct.confidence - 0.74).abs() < 1e-6);

    // 4. Fenced first round + multiline indented second round in response yields last round.
    let round2_indented = serde_json::to_string_pretty(&serde_json::json!({
        "instincts": [cand_json("response-indented-last", 0.68)]
    }))
    .unwrap();
    let env_fenced_plus_indented = serde_json::json!({
        "response": format!("```json\n{round1}\n```\n{round2_indented}")
    })
    .to_string();
    let cands_indented = parse_extractor_output(&env_fenced_plus_indented, &ctx).unwrap();
    assert_eq!(cands_indented.len(), 1);
    assert_eq!(cands_indented[0].instinct.id, "response-indented-last");
    assert!((cands_indented[0].instinct.confidence - 0.68).abs() < 1e-6);

    // 5. Non-empty first round + empty second round returns empty Vec.
    let env_nonempty_then_empty = serde_json::json!({
        "response": format!("{round1}\n{{\"instincts\": []}}")
    })
    .to_string();
    let cands_cleared = parse_extractor_output(&env_nonempty_then_empty, &ctx).unwrap();
    assert!(cands_cleared.is_empty());

    // 6. Truncated second round in response fails closed even if later fallback field (`content`) is valid.
    let env_truncated_with_content = serde_json::json!({
        "response": format!("{round1}\n{{\"instincts\":[{{\"id\":\"cut\""),
        "content": "{\"instincts\":[]}"
    })
    .to_string();
    assert!(
        parse_extractor_output(&env_truncated_with_content, &ctx).is_err(),
        "truncated response stream must fail closed without falling back to content"
    );

    // 7. Reject raw truncated stream, raw multi-object, surrounding prose, non-object stream item,
    //    null instincts in final round, and concatenated multi-object in `result`.
    let raw_truncated = format!("{round1}\n{{\"instincts\":[{{\"id\":\"cut\"");
    let raw_multi = format!("{round1}\n{round2}");
    let raw_prose = "Here: {\"instincts\":[]} Done";
    let env_non_object_stream = serde_json::json!({
        "response": "123\n{\"instincts\":[]}"
    })
    .to_string();
    let env_null_instincts = serde_json::json!({
        "response": format!("{round1}\n{{\"instincts\": null}}")
    })
    .to_string();
    let env_result_multi = serde_json::json!({
        "result": format!("{round1}\n{round2}")
    })
    .to_string();

    for (label, payload) in [
        ("raw_truncated", raw_truncated.as_str()),
        ("raw_multi", raw_multi.as_str()),
        ("raw_prose", raw_prose),
        ("env_non_object_stream", env_non_object_stream.as_str()),
        ("env_null_instincts", env_null_instincts.as_str()),
        ("env_result_multi", env_result_multi.as_str()),
    ] {
        assert!(
            parse_extractor_output(payload, &ctx).is_err(),
            "expected error for case {label}"
        );
    }

    // 8. Single object with confidence 0.90 is clamped to 0.85.
    let clamp_payload = serde_json::json!({
        "instincts": [cand_json("clamp-high", 0.90)]
    })
    .to_string();
    let clamped = parse_extractor_output(&clamp_payload, &ctx).unwrap();
    assert_eq!(clamped.len(), 1);
    assert_eq!(clamped[0].instinct.id, "clamp-high");
    assert!((clamped[0].instinct.confidence - 0.85).abs() < 1e-6);
}

#[test]
fn cli_from_json_accepts_agy_envelope_and_rejects_multi_or_truncated_inputs_without_advancing_watermarks()
 {
    let base = temp_dir("agy-inst-from-json-envelope");
    let repo = base.join("delta-repo");
    let data = base.join("data");
    let agy_data = base.join("agy-data");
    git_init_repo(&repo, "https://example.com/org/delta-repo.git");
    fs::create_dir_all(&data).unwrap();

    let logs = agy_data
        .join("brain")
        .join("conv-d1")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs).unwrap();
    fs::write(
        logs.join("transcript.jsonl"),
        "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>不要用 sed in delta-repo，改用 edit_file</USER_REQUEST>\"}\n",
    )
    .unwrap();

    let ctx = detect_project(&repo);
    let store = InstinctStore::new(data.clone());

    let round1 = serde_json::json!({
        "instincts": [{
            "id": "round-one",
            "trigger": "when editing source",
            "action": "use edit_file",
            "domain": "workflow",
            "confidence": 0.60,
            "scope": "project",
            "evidence": "first round"
        }]
    })
    .to_string();
    let round2 = serde_json::json!({
        "instincts": [{
            "id": "round-two",
            "trigger": "when editing source",
            "action": "use edit_file cleanly",
            "domain": "workflow",
            "confidence": 0.72,
            "scope": "project",
            "evidence": "second round"
        }]
    })
    .to_string();

    let bad_raw_multi = base.join("bad-raw-multi.json");
    fs::write(&bad_raw_multi, format!("{round1}\n{round2}")).unwrap();

    let bad_raw_trunc = base.join("bad-raw-trunc.json");
    fs::write(
        &bad_raw_trunc,
        format!("{round1}\n{{\"instincts\":[{{\"id\":\"cut\""),
    )
    .unwrap();

    let bad_env_trunc = base.join("bad-env-trunc.json");
    fs::write(
        &bad_env_trunc,
        serde_json::json!({
            "response": format!("{round1}\n{{\"instincts\":[{{\"id\":\"cut\"")
        })
        .to_string(),
    )
    .unwrap();

    for (label, bad_file) in [
        ("raw_multi", &bad_raw_multi),
        ("raw_trunc", &bad_raw_trunc),
        ("env_trunc", &bad_env_trunc),
    ] {
        let out = run_cli_with_timeout(
            &repo,
            &data,
            &[
                "scan",
                "--from-json",
                bad_file.to_str().unwrap(),
                "--agy-data-dir",
                agy_data.to_str().unwrap(),
            ],
            &[],
            Duration::from_secs(3),
        );
        assert!(
            !out.status.success(),
            "{label} must fail with non-zero exit code"
        );
        assert!(
            store.list_project(&ctx.id).is_empty() && store.list_global().is_empty(),
            "{label} must not persist any instinct"
        );
        assert!(
            store.load_watermarks_for(&ctx.id).unwrap().is_empty(),
            "{label} must not advance watermarks"
        );
    }

    let valid_env = base.join("valid-envelope.json");
    fs::write(
        &valid_env,
        serde_json::json!({
            "structured_output": {
                "instincts": [{
                    "id": "envelope-final",
                    "trigger": "when modifying files in delta-repo",
                    "action": "prefer edit_file over sed",
                    "domain": "workflow",
                    "confidence": 0.78,
                    "scope": "project",
                    "evidence": "user explicitly requested edit_file"
                }]
            },
            "response": format!("{round1}\n{round2}")
        })
        .to_string(),
    )
    .unwrap();

    // --dry-run must succeed with zero persisted instincts and zero watermark updates.
    let dry_out = run_cli_with_timeout(
        &repo,
        &data,
        &[
            "scan",
            "--dry-run",
            "--from-json",
            valid_env.to_str().unwrap(),
            "--agy-data-dir",
            agy_data.to_str().unwrap(),
        ],
        &[],
        Duration::from_secs(3),
    );
    assert!(
        dry_out.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    assert!(store.list_project(&ctx.id).is_empty());
    assert!(store.load_watermarks_for(&ctx.id).unwrap().is_empty());

    // Normal run persists "envelope-final" and advances watermarks.
    let real_out = run_cli_with_timeout(
        &repo,
        &data,
        &[
            "scan",
            "--from-json",
            valid_env.to_str().unwrap(),
            "--agy-data-dir",
            agy_data.to_str().unwrap(),
        ],
        &[],
        Duration::from_secs(3),
    );
    assert!(
        real_out.status.success(),
        "scan --from-json failed: {}",
        String::from_utf8_lossy(&real_out.stderr)
    );
    let saved = store.list_project(&ctx.id);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].id, "envelope-final");
    assert!(
        !store.load_watermarks_for(&ctx.id).unwrap().is_empty(),
        "watermarks must be recorded after successful scan"
    );

    let _ = fs::remove_dir_all(&base);
}
