use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use ar_route::bundle::{BundleError, BundleRequest, build_review_bundle};
use ar_route::config::{ArchiveFallback, BrowserDriver, WebConfig, load_web_config, validate_slug};
use ar_route::diff::DiffSource;
use ar_route::router::ReviewTier;
use ar_route::sync_skill::sync_skill_to_drive;
use ar_route::web_gemini::{WebReviewMode, WebReviewRequest, archive_web_session, run_web_review};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ar-route-web-test-{}-{}-{}",
            std::process::id(),
            id,
            label
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn init_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
}

fn git_commit_all(dir: &Path, msg: &str) {
    let add = Command::new("git")
        .args(["add", "-A"])
        .current_dir(dir)
        .output()
        .expect("git add");
    assert!(add.status.success());
    let commit = Command::new("git")
        .args(["commit", "-m", msg])
        .current_dir(dir)
        .output()
        .expect("git commit");
    assert!(
        commit.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
}

#[test]
fn slug_validation_rejects_traversal_and_special_chars() {
    assert!(validate_slug("project", "mochan-atlas_1.0").is_ok());
    assert!(validate_slug("task", "CHX-82").is_ok());
    assert!(validate_slug("project", "").is_err());
    assert!(validate_slug("project", ".").is_err());
    assert!(validate_slug("project", "..").is_err());
    assert!(validate_slug("project", "../etc").is_err());
    assert!(validate_slug("task", "CHX/82").is_err());
    assert!(validate_slug("task", "CHX 82").is_err());
}

#[test]
fn config_loads_json_with_defaults() {
    let tmp = TempDir::new("cfg");
    let cfg_file = tmp.path.join("config.local.json");
    let drive = tmp.path.join("google_drive");
    let state = tmp.path.join("runs");
    fs::write(
        &cfg_file,
        format!(
            r#"{{
                "drive_root": "{}",
                "state_dir": "{}"
            }}"#,
            drive.display(),
            state.display()
        ),
    )
    .unwrap();

    let cfg = load_web_config(Some(&cfg_file)).expect("load config");
    assert_eq!(cfg.drive_root, drive);
    assert_eq!(cfg.state_dir, state);
    assert_eq!(cfg.driver, BrowserDriver::OrcaBrowser);
    assert_eq!(cfg.gemini_model, "Carbon");
    assert_eq!(cfg.gemini_mode, "auto");
    assert_eq!(cfg.gemini_thinking.as_deref(), Some("auto"));
    assert_eq!(cfg.skill_handle, "@adaptive-review");
    assert_eq!(cfg.archive_fallback, ArchiveFallback::Notebook);
    assert!(!cfg.fallback_on_web_error);

    let task_file = tmp.path.join("task-mode.json");
    fs::write(
        &task_file,
        format!(
            r#"{{
                "drive_root": "{}",
                "state_dir": "{}",
                "gemini_model": "Neon",
                "gemini_mode": "Task"
            }}"#,
            drive.display(),
            state.display()
        ),
    )
    .unwrap();
    let task_cfg = load_web_config(Some(&task_file)).expect("Task mode is now valid Tasks");
    assert_eq!(task_cfg.gemini_mode, "Tasks");

    let bad_mode_file = tmp.path.join("bad-mode.json");
    fs::write(
        &bad_mode_file,
        format!(
            r#"{{
                "drive_root": "{}",
                "state_dir": "{}",
                "gemini_model": "Neon",
                "gemini_mode": "DeepResearch"
            }}"#,
            drive.display(),
            state.display()
        ),
    )
    .unwrap();
    let legacy_err = load_web_config(Some(&bad_mode_file)).unwrap_err();
    assert!(
        legacy_err.starts_with("WEB_MODE_UNAVAILABLE:"),
        "{legacy_err}"
    );

    let disabled_file = tmp.path.join("disabled.json");
    fs::write(
        &disabled_file,
        format!(
            r#"{{
                "drive_root": "{}",
                "gemini_model": "Carbon",
                "gemini_thinking": "none"
            }}"#,
            drive.display()
        ),
    )
    .unwrap();
    let disabled_err = load_web_config(Some(&disabled_file)).unwrap_err();
    assert!(
        disabled_err.starts_with("WEB_THINKING_INVALID:"),
        "{disabled_err}"
    );

    // F5 + CHX-121: "Gemini 4 Carbon" defaults gemini_mode to "auto" and gemini_thinking to Some("auto"),
    // including when gemini_mode is explicitly "Chat".
    let prefixed_file = tmp.path.join("prefixed.json");
    fs::write(
        &prefixed_file,
        format!(
            r#"{{"drive_root": "{}", "gemini_model": "Gemini 4 Carbon"}}"#,
            drive.display()
        ),
    )
    .unwrap();
    let prefixed_cfg = load_web_config(Some(&prefixed_file)).expect("load prefixed carbon");
    assert_eq!(prefixed_cfg.gemini_mode, "auto");
    assert_eq!(prefixed_cfg.gemini_thinking.as_deref(), Some("auto"));

    let chat_file = tmp.path.join("prefixed-chat.json");
    fs::write(
        &chat_file,
        format!(
            r#"{{"drive_root": "{}", "gemini_model": "Gemini 4 Carbon", "gemini_mode": "Chat"}}"#,
            drive.display()
        ),
    )
    .unwrap();
    let chat_cfg = load_web_config(Some(&chat_file)).expect("load prefixed carbon chat");
    assert_eq!(chat_cfg.gemini_mode, "Chat");
    assert_eq!(chat_cfg.gemini_thinking.as_deref(), Some("auto"));
}

#[test]
fn sync_skill_merges_deterministically_into_drive() {
    let tmp = TempDir::new("sync");
    let src = tmp.path.join("adaptive-review");
    let agents = src.join("agents");
    let drive = tmp.path.join("google_drive");
    fs::create_dir_all(&agents).unwrap();
    fs::write(src.join("SKILL.md"), "# Main Skill\nCore rules.").unwrap();
    fs::write(agents.join("z-agent.md"), "## Z Agent").unwrap();
    fs::write(agents.join("a-agent.md"), "## A Agent").unwrap();

    let out = sync_skill_to_drive(&src, &drive).expect("sync skill");
    assert_eq!(
        out.output_path,
        drive.join("GeminiSkills/adaptive-review/adaptive-review-full.md")
    );
    assert_eq!(
        out.included_files,
        vec![
            "SKILL.md".to_string(),
            "agents/a-agent.md".to_string(),
            "agents/z-agent.md".to_string()
        ]
    );
    let merged = fs::read_to_string(&out.output_path).unwrap();
    assert!(merged.starts_with("# Main Skill\nCore rules."));
    let pos_a = merged
        .find("# Reference: agents/a-agent.md")
        .expect("a-agent");
    let pos_z = merged
        .find("# Reference: agents/z-agent.md")
        .expect("z-agent");
    assert!(
        pos_a < pos_z,
        "reference files must be sorted deterministically"
    );
}

#[test]
fn bundle_aborts_on_secret_and_never_writes_to_drive() {
    let tmp = TempDir::new("secret");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);

    fs::write(repo.join("src/lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();
    git_commit_all(&repo, "init");

    let run_branch = Command::new("git")
        .args(["checkout", "-b", "feat/sec"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(run_branch.status.success());

    let fake_secret = format!("sk-ant-api03-{}", "abcdefghijklmnopqrstuvwx");
    fs::write(
        repo.join("src/lib.rs"),
        format!("pub const KEY: &str = \"{fake_secret}\";\n"),
    )
    .unwrap();
    git_commit_all(&repo, "add secret");

    let req = BundleRequest {
        repo: repo.clone(),
        source: DiffSource::Range("main...HEAD".to_string()),
        project: "demo".to_string(),
        task: "CHX-99".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        max_bundle_bytes: 600 * 1024,
    };

    let err = build_review_bundle(&req, &state, &drive).expect_err("must block secret");
    assert!(matches!(err, BundleError::SecretDetected { .. }));
    assert!(
        !drive.exists(),
        "must not create or write anything under drive_root on secret detection"
    );
}

#[cfg(unix)]
#[test]
fn bundle_excludes_sensitive_paths_blocks_symlinks_and_numbers_lines() {
    let tmp = TempDir::new("bundle");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    let outside = tmp.path.join("outside.txt");
    fs::write(&outside, "TOP_SECRET_OUTSIDE\n").unwrap();

    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("Resources")).unwrap();
    init_git_repo(&repo);

    fs::write(repo.join("src/types.rs"), "pub struct UserId(pub u64);\n").unwrap();
    fs::write(
        repo.join("src/service.rs"),
        "pub fn load() -> bool {\n    true\n}\n",
    )
    .unwrap();
    git_commit_all(&repo, "init");

    Command::new("git")
        .args(["checkout", "-b", "feat/clean"])
        .current_dir(&repo)
        .output()
        .unwrap();

    let mut body = String::new();
    for idx in 1..=48 {
        body.push_str(&format!("pub fn helper_{idx}() -> u64 {{ {idx} }}\n"));
    }
    fs::write(repo.join("src/service.rs"), &body).unwrap();
    fs::write(repo.join(".env"), "LOCAL_ONLY=1\n").unwrap();
    fs::write(repo.join(".env.example"), "API_URL=https://example.com\n").unwrap();
    fs::write(repo.join("Resources/asset.txt"), "binaryish\n").unwrap();
    std::os::unix::fs::symlink(&outside, repo.join("src/escape.rs")).unwrap();
    git_commit_all(&repo, "feature changes");

    let req = BundleRequest {
        repo: repo.clone(),
        source: DiffSource::Range("main...HEAD".to_string()),
        project: "mochan-atlas".to_string(),
        task: "CHX-82".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        max_bundle_bytes: 600 * 1024,
    };

    let out = build_review_bundle(&req, &state, &drive).expect("bundle ok");
    assert_eq!(out.tier, ReviewTier::Standard);
    assert!(out.drive_bundle_path.exists());
    assert!(out.state_bundle_path.exists());

    let text = fs::read_to_string(&out.drive_bundle_path).unwrap();
    assert!(text.contains("   1 | pub fn helper_1() -> u64 { 1 }"));
    assert!(text.contains("  48 | pub fn helper_48() -> u64 { 48 }"));
    assert!(
        text.contains("src/types.rs"),
        "same-module sibling interface file included"
    );
    assert!(text.contains(".env.example"));
    assert!(!text.contains("LOCAL_ONLY=1"), ".env must be excluded");
    assert!(
        !text.contains("TOP_SECRET_OUTSIDE"),
        "external symlink must be blocked"
    );
}

#[cfg(unix)]
#[test]
fn web_review_uses_fast_path_for_quick_tier_and_drives_neon_task_with_archive() {
    let tmp = TempDir::new("webflow");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    let mock_orca = tmp.path.join("mock-orca.sh");
    let orca_log = tmp.path.join("orca-calls.log");

    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("src/lib.rs"), "fn v() -> i32 { 1 }\n").unwrap();
    git_commit_all(&repo, "init");

    Command::new("git")
        .args(["checkout", "-b", "feat/tiny"])
        .current_dir(&repo)
        .output()
        .unwrap();
    fs::write(repo.join("src/lib.rs"), "fn v() -> i32 { 2 }\n").unwrap();
    git_commit_all(&repo, "tiny change");

    // Create mock orca CLI executable
    let script = r###"#!/bin/sh
echo "$@" >> "__LOG__"
cmd="$1"
shift
case "$cmd" in
  tab)
    sub="$1"
    if [ "$sub" = "list" ]; then
      printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"page-1","url":"https://gemini.google.com/app","title":"Gemini"}]}}'
    elif [ "$sub" = "create" ]; then
      printf '%s\n' '{"ok":true,"result":{"browserPageId":"page-1","url":"https://gemini.google.com/app"}}'
    fi
    ;;
  goto)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app"}}'
    ;;
  snapshot)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"@e1 button \"Gemini 4 Carbon\"\n@e2 button \"Gemini 4 Neon\"\n@e3 button \"Chat\"\n@e4 button \"Upload files\"\n@e5 textbox \"Ask Gemini\"\n@e6 button \"Send\"\n@e7 button \"More options for [Review:mochan-atlas:CHX-82]\"\n@e8 menuitem \"Archive\""}}'
    ;;
  click|upload|keypress)
    printf '%s\n' '{"ok":true,"result":{"effects":{"url":"https://gemini.google.com/app/task-abc123"}}}'
    ;;
  fill)
    cat >/dev/null
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  eval)
    printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"url":"https://gemini.google.com/app/task-abc123","authBlocked":false,"archivedOk":true,"text":"## Review Summary\nFound 1 issue.\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"NEEDS_FIX\",\"blocking_issues\":1,\"non_blocking_issues\":0,\"convergence_reason\":\"1 HIGH confirmed candidate\",\"blocking_files\":[\"src/lib.rs\"]}\n<<<REVIEW_JSON_END>>>"}}}'
    ;;
  *)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
esac
"###
    .replace("__LOG__", &orca_log.display().to_string());
    fs::write(&mock_orca, script).unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = WebConfig {
        drive_root: drive.clone(),
        state_dir: state.clone(),
        skill_src_dir: None,
        orca_bin: mock_orca.clone(),
        driver: BrowserDriver::OrcaBrowser,
        chrome_profile: None,
        chrome_runtime: Default::default(),
        gemini_model: "Neon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: None,
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 10,
        poll_interval_ms: 50,
        fallback_on_web_error: true,
        archive_fallback: ArchiveFallback::Delete,
        stale_archive_days: 3,
    };

    // 1) Quick tier (<40 lines, 1 file) takes local fast path without calling browser
    let quick_req = WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::Range("main...HEAD".to_string()),
        project: "mochan-atlas".to_string(),
        task: "CHX-82".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        force_web: false,
        allow_local_fallback: false,
    };
    let quick_out = run_web_review(&cfg, &quick_req).expect("quick fast path");
    assert_eq!(quick_out.mode, WebReviewMode::LocalFastPath);
    assert!(
        !orca_log.exists(),
        "browser must not be invoked on quick fast path"
    );

    // 2) Standard tier (or force_web) drives Neon + Task + upload + @adaptive-review + DOM eval
    let std_req = WebReviewRequest {
        tier_override: Some(ReviewTier::Standard),
        ..quick_req.clone()
    };
    let web_out = run_web_review(&cfg, &std_req).expect("web review ok");
    assert_eq!(web_out.mode, WebReviewMode::WebCompleted);
    assert_eq!(web_out.review_decision.as_deref(), Some("NEEDS_FIX"));
    assert_eq!(
        web_out.session_url.as_deref(),
        Some("https://gemini.google.com/app/task-abc123")
    );
    let raw_saved = fs::read_to_string(web_out.raw_report_path.expect("report path")).unwrap();
    assert!(raw_saved.contains("<<<REVIEW_JSON_START>>>"));

    let calls = fs::read_to_string(&orca_log).unwrap();
    assert!(
        calls.contains("upload"),
        "must upload bundle via orca upload"
    );
    assert!(
        calls.contains("fill"),
        "must fill prompt via stdin without pbpaste"
    );

    // 3) Archive after PR submission marks session archived and is idempotent
    let arch1 = archive_web_session(&cfg, "mochan-atlas", "CHX-82").expect("archive 1");
    assert_eq!(arch1.action, "archived");
    let arch2 = archive_web_session(&cfg, "mochan-atlas", "CHX-82").expect("archive 2");
    assert_eq!(arch2.action, "already_archived");
}

#[cfg(unix)]
#[test]
fn web_review_falls_back_gracefully_on_auth_or_captcha() {
    let tmp = TempDir::new("fallback");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    let mock_orca = tmp.path.join("mock-orca-captcha.sh");

    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
    git_commit_all(&repo, "init");
    Command::new("git")
        .args(["checkout", "-b", "feat/auth"])
        .current_dir(&repo)
        .output()
        .unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn a() -> i32 { 2 }\n").unwrap();
    git_commit_all(&repo, "change");

    fs::write(
        &mock_orca,
        r#"#!/bin/sh
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"page-9","url":"https://accounts.google.com/signin","title":"Sign in"}]}}'
    ;;
  goto|snapshot)
    printf '%s\n' '{"ok":true,"result":{"url":"https://accounts.google.com/signin","snapshot":"Sign in to continue"}}'
    ;;
  *)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = WebConfig {
        drive_root: drive,
        state_dir: state,
        skill_src_dir: None,
        orca_bin: mock_orca,
        driver: BrowserDriver::OrcaBrowser,
        chrome_profile: None,
        chrome_runtime: Default::default(),
        gemini_model: "Neon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: None,
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 5,
        poll_interval_ms: 50,
        fallback_on_web_error: true,
        archive_fallback: ArchiveFallback::Delete,
        stale_archive_days: 3,
    };

    let req = WebReviewRequest {
        repo,
        source: DiffSource::Range("main...HEAD".to_string()),
        project: "mochan-atlas".to_string(),
        task: "CHX-83".to_string(),
        round: "R1".to_string(),
        tier_override: Some(ReviewTier::Standard),
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    };

    let out = run_web_review(&cfg, &req).expect("graceful fallback");
    assert_eq!(out.mode, WebReviewMode::FallbackLocal);
    assert_eq!(out.error_code.as_deref(), Some("WEB_AUTH_OR_CAPTCHA"));
    assert!(out.warning.is_some());
}

#[cfg(unix)]
#[test]
fn cli_subcommands_cover_exit_codes_r2_reuse_and_delete_fallback() {
    let tmp = TempDir::new("cli");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    let skill_dir = tmp.path.join("skill");
    let cfg_path = tmp.path.join("config.local.json");
    let mock_orca = tmp.path.join("mock-orca-del.sh");
    let orca_log = tmp.path.join("orca-del.log");

    fs::create_dir_all(skill_dir.join("agents")).unwrap();
    fs::write(skill_dir.join("SKILL.md"), "# Skill\nBody\n").unwrap();
    fs::write(skill_dir.join("agents/sec.md"), "## Sec\n").unwrap();

    fs::write(
        &mock_orca,
        r###"#!/bin/sh
echo "$@" >> "__LOG__"
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p1","url":"https://gemini.google.com/app","title":"Gemini"}]}}'
    ;;
  goto)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app"}}'
    ;;
  snapshot)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"@e1 button \"Gemini 4 Neon\"\n@e2 button \"Chat\"\n@e3 button \"Upload files\"\n@e4 textbox \"Ask Gemini\"\n@e5 button \"Send\"\n@e6 button \"More options for [Review:demo:CHX-88]\"\n@e7 menuitem \"Delete\""}}'
    ;;
  click|upload|keypress)
    printf '%s\n' '{"ok":true,"result":{"effects":{"url":"https://gemini.google.com/app/task-r1-xyz"}}}'
    ;;
  fill)
    cat >/dev/null
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  eval)
    printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"url":"https://gemini.google.com/app/task-r1-xyz","authBlocked":false,"text":"Report\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\",\"blocking_issues\":0,\"non_blocking_issues\":0,\"convergence_reason\":\"all clean\",\"blocking_files\":[]}\n<<<REVIEW_JSON_END>>>"}}}'
    ;;
esac
"###
        .replace("__LOG__", &orca_log.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        &cfg_path,
        format!(
            r#"{{
                "drive_root": "{}",
                "state_dir": "{}",
                "skill_src_dir": "{}",
                "orca_bin": "{}",
                "poll_interval_ms": 20,
                "task_timeout_secs": 5,
                "gemini_model": "Neon",
                "gemini_mode": "Chat",
                "archive_fallback": "delete"
            }}"#,
            drive.display(),
            state.display(),
            skill_dir.display(),
            mock_orca.display()
        ),
    )
    .unwrap();

    // 1) sync-skill CLI
    assert_eq!(
        ar_route::cli::run([
            "sync-skill",
            "--config",
            &cfg_path.display().to_string(),
            "--json"
        ]),
        0
    );
    assert!(
        drive
            .join("GeminiSkills/adaptive-review/adaptive-review-full.md")
            .exists()
    );

    // 2) R1 + R2 session URL reuse + delete fallback archive via CLI
    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("src/lib.rs"), "pub fn run() -> i32 { 1 }\n").unwrap();
    git_commit_all(&repo, "init");
    Command::new("git")
        .args(["checkout", "-b", "feat/demo"])
        .current_dir(&repo)
        .output()
        .unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn run() -> i32 { 2 }\n").unwrap();
    git_commit_all(&repo, "r1");

    assert_eq!(
        ar_route::cli::run([
            "web-review",
            "-C",
            &repo.display().to_string(),
            "--range",
            "main...HEAD",
            "--project",
            "demo",
            "--task",
            "CHX-88",
            "--round",
            "R1",
            "--config",
            &cfg_path.display().to_string(),
            "--json",
        ]),
        0
    );
    assert_eq!(
        ar_route::cli::run([
            "web-review",
            "-C",
            &repo.display().to_string(),
            "--range",
            "main...HEAD",
            "--project",
            "demo",
            "--task",
            "CHX-88",
            "--round",
            "R2",
            "--config",
            &cfg_path.display().to_string(),
            "--json",
        ]),
        0
    );
    let logged = fs::read_to_string(&orca_log).unwrap();
    assert!(
        logged.contains("goto --page p1 --url https://gemini.google.com/app/task-r1-xyz"),
        "R2 must navigate back to saved R1 session URL"
    );

    assert_eq!(
        ar_route::cli::run([
            "web-archive",
            "--project",
            "demo",
            "--task",
            "CHX-88",
            "--config",
            &cfg_path.display().to_string(),
            "--json",
        ]),
        0
    );
    let state_json = fs::read_to_string(state.join("demo-CHX-88.state.json")).unwrap();
    assert!(state_json.contains("\"archived\": true"));
    assert!(state_json.contains("\"archive_action\": \"deleted\""));

    // 3) Exit code 3 on secret in bundle CLI
    let secret = format!("sk-ant-api03-{}", "abcdefghijklmnopqrstuvwx");
    fs::write(
        repo.join("src/lib.rs"),
        format!("pub const K: &str = \"{secret}\";\n"),
    )
    .unwrap();
    git_commit_all(&repo, "leak");
    assert_eq!(
        ar_route::cli::run([
            "bundle",
            "-C",
            &repo.display().to_string(),
            "--range",
            "main...HEAD",
            "--project",
            "demo",
            "--task",
            "CHX-89",
            "--config",
            &cfg_path.display().to_string(),
        ]),
        3
    );
}

#[cfg(unix)]
#[test]
fn regression_f3_f4_f5_f9_f10_security_and_dom_invariants() {
    let tmp = TempDir::new("reg");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);

    // F3.4: SKILL.md symlink escape must be rejected
    let bad_skill = tmp.path.join("bad-skill");
    fs::create_dir_all(&bad_skill).unwrap();
    let outside_md = tmp.path.join("outside.md");
    fs::write(&outside_md, "SECRET_MD").unwrap();
    std::os::unix::fs::symlink(&outside_md, bad_skill.join("SKILL.md")).unwrap();
    assert!(sync_skill_to_drive(&bad_skill, &drive).is_err());

    // F3.1 & F9: Commit 1 has a secret; Commit 2 removes it ("-secret"); also dirty working tree
    let secret = format!("sk-ant-api03-{}", "abcdefghijklmnopqrstuvwx");
    fs::write(
        repo.join("src/lib.rs"),
        format!("pub const OLD: &str = \"{secret}\";\n"),
    )
    .unwrap();
    git_commit_all(&repo, "commit with secret");

    Command::new("git")
        .args(["checkout", "-b", "fix/remove-secret"])
        .current_dir(&repo)
        .output()
        .unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn clean() -> i32 { 42 }\n").unwrap();
    git_commit_all(&repo, "remove secret");

    // Diff main...HEAD contains `-pub const OLD: &str = "sk-ant-..."` -> F3.1 MUST block upload!
    let rem_req = BundleRequest {
        repo: repo.clone(),
        source: DiffSource::Range("main...HEAD".to_string()),
        project: "demo".to_string(),
        task: "CHX-90".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        max_bundle_bytes: 600 * 1024,
    };
    assert!(matches!(
        build_review_bundle(&rem_req, &state, &drive),
        Err(BundleError::SecretDetected { .. })
    ));

    // Clean baseline commit -> Commit 3 -> dirty unstaged edit (F9: range must read committed blob, not dirty disk)
    Command::new("git")
        .args(["checkout", "-b", "feat/f9"])
        .current_dir(&repo)
        .output()
        .unwrap();
    let base_sha = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    fs::write(
        repo.join("src/lib.rs"),
        "pub fn committed_v2() -> i32 { 7 }\n",
    )
    .unwrap();
    git_commit_all(&repo, "v2");
    // Unstaged working tree dirt that must NOT appear in `--range <base>..HEAD` bundle
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn dirty_uncommitted_v3() -> i32 { 999 }\n",
    )
    .unwrap();

    // F3.2: contract file with secret must also be blocked
    let bad_contract = tmp.path.join("contract.md");
    fs::write(&bad_contract, format!("token = \"{secret}\"\n")).unwrap();
    let bad_c_req = BundleRequest {
        repo: repo.clone(),
        source: DiffSource::Range(format!("{base_sha}..HEAD")),
        project: "demo".to_string(),
        task: "CHX-91".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: Some(bad_contract),
        max_bundle_bytes: 600 * 1024,
    };
    assert!(matches!(
        build_review_bundle(&bad_c_req, &state, &drive),
        Err(BundleError::SecretDetected { .. })
    ));

    let clean_f9_req = BundleRequest {
        contract_file: None,
        ..bad_c_req
    };
    let f9_out = build_review_bundle(&clean_f9_req, &state, &drive).expect("f9 bundle");
    let f9_md = fs::read_to_string(&f9_out.state_bundle_path).unwrap();
    assert!(f9_md.contains("committed_v2"));
    assert!(
        !f9_md.contains("dirty_uncommitted_v3"),
        "range bundle must read git blob at target rev, not dirty working tree"
    );

    // F4, F5, F10: Mock Orca where:
    // - Sidebar has noisy chat links ("My Neon project", "Archive notes") BEFORE controls
    // - Task button already has `[pressed]` (must NOT be clicked/toggled off)
    // - Baseline eval has 1 stale R1 response; first poll returns stale R1, second poll returns fresh R2
    let mock_orca = tmp.path.join("mock-f4-f5.sh");
    let call_log = tmp.path.join("f4-f5.log");
    let poll_counter = tmp.path.join("poll.cnt");
    let cfg_path = tmp.path.join("cfg.json");

    fs::write(
        &mock_orca,
        r###"#!/bin/sh
echo "$@" >> "__LOG__"
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p2","url":"https://gemini.google.com/app","title":"Gemini"}]}}'
    ;;
  goto)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app"}}'
    ;;
  snapshot)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"@e1 link \"Old Neon pro archive chat\"\n@e2 textbox \"Search chats\"\n@e3 button \"Gemini 4 Neon\"\n@e4 tab \"Chat\" [pressed]\n@e5 button \"Upload files\"\n@e6 textbox \"Ask Gemini\"\n@e7 button \"Send message\""}}'
    ;;
  click|upload|keypress)
    printf '%s\n' '{"ok":true,"result":{"effects":{"url":"https://gemini.google.com/app/thread-999"}}}'
    ;;
  fill)
    cat >/dev/null
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  eval)
    case "$*" in
      *baselineCount*)
        printf '%s\n' '{"ok":true,"result":{"value":{"baselineCount":1,"lastText":"STALE_R1"}}}'
        ;;
      *)
        if [ ! -f "__CNT__" ]; then
          echo 1 > "__CNT__"
          printf '%s\n' '{"ok":true,"result":{"value":{"ready":false,"url":"https://gemini.google.com/app/thread-999","authBlocked":false,"text":""}}}'
        else
          printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"url":"https://gemini.google.com/app/thread-999","authBlocked":false,"text":"Fresh R2\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\",\"blocking_issues\":0,\"non_blocking_issues\":0,\"convergence_reason\":\"fixed\",\"blocking_files\":[]}\n<<<REVIEW_JSON_END>>>"}}}'
        fi
        ;;
    esac
    ;;
esac
"###
        .replace("__LOG__", &call_log.display().to_string())
        .replace("__CNT__", &poll_counter.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        &cfg_path,
        format!(
            r#"{{"drive_root":"{}","state_dir":"{}","orca_bin":"{}","gemini_model":"Neon","gemini_mode":"Chat","poll_interval_ms":20,"task_timeout_secs":5}}"#,
            drive.display(),
            state.display(),
            mock_orca.display()
        ),
    )
    .unwrap();

    // F10: `--flag=value` syntax and `--round=1` normalizing to R1
    let rc = ar_route::cli::run([
        "web-review",
        &format!("--repo={}", repo.display()),
        &format!("--range={base_sha}..HEAD"),
        "--project=demo",
        "--task=CHX-92",
        "--round=1",
        "--force-web",
        &format!("--config={}", cfg_path.display()),
        "--json",
    ]);
    assert_eq!(rc, 0);
    let logged = fs::read_to_string(&call_log).unwrap();
    assert!(
        !logged.contains("--element @e1"),
        "sidebar link @e1 must never be clicked"
    );
    assert!(
        !logged.contains("--element @e3"),
        "already-selected Gemini 4 Neon button @e3 must not be clicked"
    );
    assert!(
        !logged.contains("--element @e4"),
        "already-pressed Task tab @e4 must not be toggled off"
    );
    assert!(
        logged.contains("fill --page p2 --element @e6"),
        "must fill Ask Gemini @e6 rather than Search chats @e2"
    );

    // F10: invalid `--config` in sync-skill must return exit code 1 (not swallowed)
    assert_eq!(
        ar_route::cli::run(["sync-skill", "--config=/nonexistent/bad.json"]),
        1
    );
    // F10: invalid `--round=3` must return exit code 2
    assert_eq!(
        ar_route::cli::run([
            "bundle",
            "--project=demo",
            "--task=CHX-92",
            "--round=3",
            &format!("--config={}", cfg_path.display()),
        ]),
        2
    );
}

#[test]
fn extract_review_json_repairs_unescaped_inner_quotes_and_backslashes_from_live_gemini() {
    let raw = concat!(
        "审查总览\n<<<REVIEW_JSON_START>>>\n",
        "{\n",
        "\"round\": \"R1\",\n",
        "\"tier\": \"thorough\",\n",
        "\"decision\": \"CHANGES_REQUESTED\",\n",
        "\"findings\": [\n",
        "{\n",
        "\"id\": \"F8\",\n",
        "\"trigger\": \"二次确认失败 -> orca_browser.rs:639 丢弃错误仍返回 Ok(\"deleted\")，导致误标\",\n",
        "\"fix\": \"配置 \\\"drive_root\\\": \\\"\\\" 时变为 PathBuf::from(\"\")，需兼容 ~\\ 前缀。\"\n",
        "}\n",
        "],\n",
        "\"summary\": \"需修复\"\n",
        "}\n",
        "<<<REVIEW_JSON_END>>>\n已完成"
    );

    let parsed = ar_route::web_gemini::extract_review_json(raw)
        .expect("lenient JSON repair must harvest Gemini output with inner quotes and ~\\");
    assert_eq!(
        parsed.get("decision").and_then(|v| v.as_str()),
        Some("CHANGES_REQUESTED")
    );
}

#[cfg(unix)]
#[test]
fn gemini_r1_findings_f1_f2_f3_f6_bundle_regressions() {
    let tmp = TempDir::new("gemini-r1-bundle");
    let repo = tmp.path.join("repo");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("tests")).unwrap();
    init_git_repo(&repo);

    fs::write(
        repo.join("src/lib.rs"),
        "// -- tests/forged_header.rs\npub fn base_fn() -> i32 { 1 }\n",
    )
    .unwrap();
    git_commit_all(&repo, "base");

    // F2: Forged `--- tests/forged_header.rs` inside hunk followed by a REMOVED-line secret
    // (Gate 1 only scans added `+` lines, so ONLY Gate 2 `check_sanitized_diff_for_secrets` can block this!)
    let secret = format!("sk-ant-api03-{}", "Z".repeat(48));
    let forged_diff = format!(
        "diff --git a/src/lib.rs b/src/lib.rs\n\
         --- a/src/lib.rs\n\
         +++ b/src/lib.rs\n\
         @@ -1,3 +1,2 @@\n\
         --- tests/forged_header.rs\n\
         -pub const OLD_KEY: &str = \"{secret}\";\n\
         +pub fn safe_replacement() -> i32 {{ 2 }}\n\
          pub fn base_fn() -> i32 {{ 1 }}\n"
    );
    let forged_patch = tmp.path.join("forged.diff");
    fs::write(&forged_patch, forged_diff).unwrap();
    let f2_req = BundleRequest {
        repo: repo.clone(),
        source: DiffSource::File(forged_patch.display().to_string()),
        project: "demo".to_string(),
        task: "PR-31".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        max_bundle_bytes: 600 * 1024,
    };
    assert!(
        matches!(
            build_review_bundle(&f2_req, &state, &drive),
            Err(BundleError::SecretDetected { .. })
        ),
        "F2: in-hunk --- tests/... line must not spoof cur_file to bypass secret detection"
    );

    // F1 + F3 + F6:
    // - F1: sensitive file `tests/credentials.json` triggering a static flag must not leak snippet in Section 1
    // - F3: in-repo symlink `src/link.rs -> ../.env` must not bundle `.env` contents
    // - F6: single-ref `--range HEAD` must bundle new working-tree content, not old HEAD content
    fs::write(repo.join(".env"), "INTERNAL_DSN=postgres://10.0.0.8/db\n").unwrap();
    std::os::unix::fs::symlink("../.env", repo.join("src/link.rs")).unwrap();
    fs::write(
        repo.join("tests/credentials.json"),
        "{\"hook\": \"eval(DANGEROUS_CRED_SNIPPET)\"}\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn updated_in_worktree() -> i32 { 42 }\n",
    )
    .unwrap();

    let wt_req = BundleRequest {
        repo: repo.clone(),
        source: DiffSource::WorkingTree,
        project: "demo".to_string(),
        task: "PR-31".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        max_bundle_bytes: 600 * 1024,
    };
    let wt_out = build_review_bundle(&wt_req, &state, &drive).expect("wt bundle");
    let wt_md = fs::read_to_string(&wt_out.state_bundle_path).unwrap();
    assert!(
        !wt_md.contains("DANGEROUS_CRED_SNIPPET"),
        "F1: Section 1 must not print static flag snippets from sensitive paths"
    );
    assert!(
        !wt_md.contains("INTERNAL_DSN"),
        "F3: in-repo symlink pointing to .env must be excluded"
    );

    let single_ref_req = BundleRequest {
        source: DiffSource::Range("HEAD".to_string()),
        ..wt_req
    };
    let sr_out = build_review_bundle(&single_ref_req, &state, &drive).expect("single ref bundle");
    let sr_md = fs::read_to_string(&sr_out.state_bundle_path).unwrap();
    assert!(
        sr_md.contains("updated_in_worktree"),
        "F6: single-ref --range HEAD diffs against worktree, so Section 4 must load worktree source"
    );
}

#[cfg(unix)]
#[test]
fn gemini_r1_findings_f5_f8_f9_f10_config_and_browser_regressions() {
    let tmp = TempDir::new("gemini-r1-web");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    fs::create_dir_all(&drive).unwrap();
    fs::create_dir_all(&state).unwrap();

    // F9: whitespace-only drive_root in config.local.json must be rejected
    let bad_cfg = tmp.path.join("bad-cfg.json");
    fs::write(&bad_cfg, r#"{"drive_root": "   "}"#).unwrap();
    assert!(
        ar_route::config::load_web_config(Some(&bad_cfg)).is_err(),
        "F9: empty/whitespace drive_root must fail config validation"
    );

    // F5 + F8 + F10:
    // - Tab list contains non-Gemini query URL `https://example.com/?ref=gemini.google.com` (`p-bad`) before `https://gemini.google.com/app` (`p-good`)
    // - Sidebar contains `[Review:other-proj:PR-31]` (@e10) and `聊一下 PR-31 进度` (@e20) above `Mochan-skills PR-31 代码审查` with url slug `slug777` (@e30)
    // - `session_url` has trailing slash `https://gemini.google.com/app/slug777/`
    // - First delete confirm fails (exit 1) -> must return Err and keep `archived: false`
    let state_file = state.join("mochan-skills-PR-31.state.json");
    fs::write(
        &state_file,
        r#"{
  "project": "mochan-skills",
  "task": "PR-31",
  "session_url": "https://gemini.google.com/app/slug777/",
  "thread_tag": "[Review:mochan-skills:PR-31]",
  "last_round": "R1",
  "updated_at_epoch_secs": 100,
  "archived": false
}"#,
    )
    .unwrap();

    let mock_orca = tmp.path.join("mock-f5-f8-f10.sh");
    let call_log = tmp.path.join("calls.log");
    fs::write(
        &mock_orca,
        r###"#!/bin/sh
echo "$@" >> "__LOG__"
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-bad","url":"https://example.com/?q=gemini.google.com"},{"browserPageId":"p-good","url":"https://gemini.google.com/app"}]}}'
    ;;
  snapshot)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- link \"[Review:other-proj:PR-31]\" [url=https://gemini.google.com/app/other1, ref=e9]\n- button \"更多选项\" [ref=e10]\n- link \"聊一下 PR-31 进度\" [url=https://gemini.google.com/app/chat2, ref=e19]\n- button \"更多选项\" [ref=e20]\n- link \"Mochan-skills PR-31 代码审查\" [url=https://gemini.google.com/app/slug777, ref=e29]\n- generic clickable\n  - button \"更多选项\" [ref=e30]\n- menuitem \"删除\" [ref=e40]\n- button \"确认\" [ref=e41]"}}'
    ;;
  click)
    case "$*" in
      *@e41*)
        printf '%s\n' '{"ok":false,"error":{"message":"confirm dialog click failed"}}'
        exit 1
        ;;
      *)
        printf '%s\n' '{"ok":true,"result":{}}'
        ;;
    esac
    ;;
  *)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
esac
"###
        .replace("__LOG__", &call_log.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = WebConfig {
        drive_root: drive,
        state_dir: state,
        skill_src_dir: None,
        orca_bin: mock_orca,
        driver: BrowserDriver::OrcaBrowser,
        chrome_profile: None,
        chrome_runtime: Default::default(),
        gemini_model: "Neon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: None,
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 5,
        poll_interval_ms: 20,
        fallback_on_web_error: true,
        archive_fallback: ArchiveFallback::Delete,
        stale_archive_days: 3,
    };

    let res = archive_web_session(&cfg, "mochan-skills", "PR-31");
    assert!(
        res.is_err(),
        "F8: failed delete confirmation click must return Err rather than falsely marking archived"
    );
    let logged = fs::read_to_string(&call_log).unwrap();
    assert!(
        !logged.contains("p-bad"),
        "F10: query-string gemini.google.com tab must never be selected"
    );
    assert!(
        logged.contains("--page p-good --element @e30"),
        "F5: must target @e30 (slug777 / mochan-skills), never @e10 or @e20; got:\n{logged}"
    );

    // F11: `~\` Windows-style tilde prefix expands via HOME/USERPROFILE
    let expanded_win = ar_route::config::expand_home("~\\sub\\cfg.json");
    assert!(
        !expanded_win.to_string_lossy().starts_with("~\\"),
        "F11: ~\\ prefix must be expanded when HOME/USERPROFILE is set"
    );

    // F4 + F7 + Chinese sidebar `Tasks` noise isolation:
    // - Pipe unified diff via stdin (`--diff-file -`) into `ar-route` binary -> bundle must NOT be empty!
    // - `mochan-skills-PR-31.state.json` is stale (`updated_at_epoch_secs: 100`), yet running R2 for
    //   `mochan-skills / PR-31` must NOT sweep its own R1 session before reusing `slug777`!
    // - Snapshot contains `- button "“Gemini Tasks 模式配额机制”的更多选项"` before `- button "任务"`.
    let repo = tmp.path.join("repo-f4");
    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("src/lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();
    git_commit_all(&repo, "init");

    let mock_r2_orca = tmp.path.join("mock-f4-f7.sh");
    let r2_log = tmp.path.join("r2.log");
    fs::write(
        &mock_r2_orca,
        r###"#!/bin/sh
echo "$@" >> "__LOG__"
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-good","url":"https://gemini.google.com/app"}]}}'
    ;;
  snapshot)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app/slug777","snapshot":"- button \"“Gemini Tasks 模式配额机制”的更多选项\" [ref=e1]\n- button \"打开模式选择器，当前模式为“Neon”\" [ref=e2]\n- button \"任务\" [ref=e3]\n- button \"上传和工具\" [expanded=false, ref=e4]\n- menuitem \"上传文件. 文档、数据、代码文件\" [ref=e5]\n- textbox \"为 Gemini 输入提示\" [ref=e6]\n- button \"发送\" [ref=e7]"}}'
    ;;
  eval)
    printf '%s\n' '{"ok":true,"result":{"result":"{\"ready\":true,\"url\":\"https://gemini.google.com/app/slug777\",\"authBlocked\":false,\"text\":\"R2 pass\\n<<<REVIEW_JSON_START>>>\\n{\\\"decision\\\":\\\"CONVERGED\\\"}\\n<<<REVIEW_JSON_END>>>\"}"}}'
    ;;
  fill)
    cat >/dev/null 2>&1 || true
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  *)
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
esac
"###
        .replace("__LOG__", &r2_log.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&mock_r2_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_f4 = tmp.path.join("cfg-f4.json");
    fs::write(
        &cfg_f4,
        format!(
            r#"{{"drive_root":"{}","state_dir":"{}","orca_bin":"{}","gemini_model":"Neon","gemini_mode":"Chat","poll_interval_ms":20,"task_timeout_secs":5}}"#,
            cfg.drive_root.display(),
            cfg.state_dir.display(),
            mock_r2_orca.display()
        ),
    )
    .unwrap();

    let stdin_diff = "diff --git a/src/lib.rs b/src/lib.rs\n\
                      --- a/src/lib.rs\n\
                      +++ b/src/lib.rs\n\
                      @@ -1 +1,2 @@\n\
                       pub fn ok() -> i32 { 1 }\n\
                      +pub fn STDIN_SINGLE_READ_MARKER() -> i32 { 7 }\n";

    let mut child = Command::new(env!("CARGO_BIN_EXE_ar-route"))
        .args([
            "web-review",
            "-C",
            &repo.display().to_string(),
            "--diff-file",
            "-",
            "--project",
            "mochan-skills",
            "--task",
            "PR-31",
            "--round",
            "R2",
            "--force-web",
            "--config",
            &cfg_f4.display().to_string(),
            "--json",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin_diff.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "web-review stdin R2 must succeed");

    let r2_bundle =
        fs::read_to_string(cfg.state_dir.join("mochan-skills-PR-31-R2-bundle.md")).unwrap();
    assert!(
        r2_bundle.contains("STDIN_SINGLE_READ_MARKER"),
        "F4: stdin --diff-file - must only be read once so R2 bundle retains piped diff"
    );
    let r2_calls = fs::read_to_string(&r2_log).unwrap();
    assert!(
        r2_calls.contains("goto --page p-good --url https://gemini.google.com/app/slug777/"),
        "F7: stale sweep must skip active task so R2 reuses R1 session_url; got:\n{r2_calls}"
    );
}

#[test]
fn thinking_level_matcher_avoids_chinese_gaoxiao_and_parent_submenu_false_positives() {
    use ar_route::orca_snapshot::{line_indicates_already_active, matches_thinking_level_label};

    assert!(line_indicates_already_active(
        "- menuitemradio \"已选中 代码和复杂工作 4 Carbon\" [checked=true, ref=e66]"
    ));
    assert!(!line_indicates_already_active(
        "- menuitemradio \"高 超级详尽\" [checked=false, ref=e82]"
    ));

    // Critical Chinese trap: "快速、高效" contains "高", must NEVER match "high".
    assert!(!matches_thinking_level_label(
        "已选中 低 快速、高效",
        "high"
    ));
    assert!(!matches_thinking_level_label("低 快速、高效", "high"));
    assert!(matches_thinking_level_label("已选中 低 快速、高效", "low"));
    assert!(matches_thinking_level_label("低 快速、高效", "low"));

    // "深度适中" ends with "中", must only match "medium" via leading token.
    assert!(matches_thinking_level_label("中 深度适中", "medium"));
    assert!(matches_thinking_level_label("已选中 中 深度适中", "medium"));
    assert!(!matches_thinking_level_label("中 深度适中", "high"));

    // Target "高 超级详尽"
    assert!(matches_thinking_level_label("高 超级详尽", "high"));
    assert!(matches_thinking_level_label("已选中 高 超级详尽", "high"));
    assert!(!matches_thinking_level_label("高 超级详尽", "low"));

    // Expanded parent menuitem concatenating child texts must NOT match any level.
    assert!(!matches_thinking_level_label(
        "思考等级 已选中 低 快速、高效 中 深度适中 高 超级详尽",
        "high"
    ));

    // English UI labels
    assert!(matches_thinking_level_label("high thorough", "high"));
    assert!(matches_thinking_level_label(
        "selected high thorough",
        "high"
    ));
    assert!(matches_thinking_level_label("medium balanced", "medium"));
    assert!(matches_thinking_level_label("low fast", "low"));

    // F3: English picker with inner escaped quotes + attribute-only active detection
    use ar_route::orca_snapshot::{find_mode_ref, picker_shows_model_and_thinking};
    assert!(picker_shows_model_and_thinking(
        r#"- button "Open mode picker, current mode is \"Carbon High\"" [ref=e53]"#,
        "Gemini 4 Carbon",
        "high"
    ));
    assert!(line_indicates_already_active(
        r#"- button "Chat" [pressed] aria-haspopup="menu""#
    ));
    assert!(!line_indicates_already_active(
        r#"- button "aria-pressed=\"true\" literal label" [ref=e99]"#
    ));

    // F2: compact dropdown showing only "任务" alongside "开启临时对话" / "Temporary chat" must NOT match Chat directly
    let compact_snap = "- button \"开启临时对话\" [ref=e54]\n- button \"Temporary chat\" [ref=e55]\n- button \"任务\" [ref=e58]";
    assert_eq!(
        find_mode_ref(compact_snap, &["tab", "button"], &["chat", "对话"]),
        None
    );
    assert_eq!(
        find_mode_ref(
            compact_snap,
            &["button", "combobox"],
            &["chat", "对话", "task", "tasks", "任务"]
        )
        .map(|(r, _)| r),
        Some("@e58".to_string())
    );
}

#[test]
fn chinese_web_gemini_switches_neon_to_carbon_high_and_chat_and_fast_paths_when_active() {
    let tmp = TempDir::new("zh_carbon_high");
    let repo = tmp.path.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    git_commit_all(&repo, "init");
    let mut body = String::from("pub fn base() -> i32 { 1 }\n");
    for i in 0..60 {
        body.push_str(&format!("pub fn f_{i}() -> i32 {{ {i} }}\n"));
    }
    fs::write(repo.join("src/lib.rs"), body).unwrap();
    git_commit_all(&repo, "feat");
    let drive = tmp.path.join("drive");
    let state = tmp.path.join("state");
    let mock_orca = tmp.path.join("mock-orca-zh.sh");
    let orca_log = tmp.path.join("orca-zh.log");
    let ui_state = tmp.path.join("ui.state");
    fs::write(&ui_state, "neon_closed").unwrap();

    let script = r###"#!/bin/sh
echo "$@" >> "__LOG__"
st=$(cat "__STATE__" 2>/dev/null || echo "neon_closed")
case "$1" in
  tab)
    printf '%s\n' '{"ok":true,"result":{"tabs":[{"browserPageId":"p-zh","url":"https://gemini.google.com/app","title":"Google Gemini"}]}}'
    ;;
  goto)
    printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app"}}'
    ;;
  snapshot)
    case "$st" in
      neon_closed)
        printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"主菜单\" [ref=e55]\n- button \"打开模式选择器，当前模式为“Gemini Neon”\" [ref=e53]\n- button \"上传和工具\" [expanded=false, ref=e56]\n- textbox \"为 Gemini 输入提示\" [ref=e61]\n- button \"对话\" [ref=e57]\n- button \"任务\" [ref=e58]\n- button \"开启临时对话\" [ref=e54]"}}'
        ;;
      neon_menu)
        printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“Gemini Neon”\" [ref=e53]\n- menuitemradio \"日常帮助 4 Hydrogen\" [checked=false, ref=e64]\n- menuitemradio \"已选中 更深入的分析 4 Neon\" [checked=true, ref=e65]\n- menuitemradio \"代码和复杂工作 4 Carbon\" [checked=false, ref=e66]\n- menuitem \"思考等级\" [expanded=false, ref=e67]\n- button \"对话\" [ref=e57]\n- button \"任务\" [ref=e58]"}}'
        ;;
      carbon_low_closed)
        printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“Gemini Carbon”\" [ref=e53]\n- button \"上传和工具\" [expanded=false, ref=e56]\n- textbox \"为 Gemini 输入提示\" [ref=e61]\n- button \"对话\" [ref=e57]\n- button \"任务\" [ref=e58]\n- button \"开启临时对话\" [ref=e54]"}}'
        ;;
      carbon_low_menu)
        printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“Gemini Carbon”\" [ref=e53]\n- menuitemradio \"更深入的分析 4 Neon\" [checked=false, ref=e65]\n- menuitemradio \"已选中 代码和复杂工作 4 Carbon\" [checked=true, ref=e66]\n- menuitem \"思考等级\" [expanded=false, ref=e67]\n- button \"对话\" [ref=e57]\n- button \"任务\" [ref=e58]"}}'
        ;;
      carbon_thinking_expanded)
        printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“Gemini Carbon”\" [ref=e53]\n- menuitemradio \"已选中 代码和复杂工作 4 Carbon\" [checked=true, ref=e66]\n- menuitem \"思考等级 已选中 低 快速、高效 中 深度适中 高 超级详尽\" [expanded=true, ref=e67]\n  - menuitemradio \"已选中 低 快速、高效\" [checked=true, ref=e80]\n  - menuitemradio \"中 深度适中\" [checked=false, ref=e81]\n  - menuitemradio \"高 超级详尽\" [checked=false, ref=e82]\n- button \"对话\" [ref=e57]\n- button \"任务\" [ref=e58]"}}'
        ;;
      carbon_high_closed)
        printf '%s\n' '{"ok":true,"result":{"url":"https://gemini.google.com/app","snapshot":"- button \"打开模式选择器，当前模式为“Carbon 高”\" [ref=e53]\n- button \"上传和工具\" [expanded=false, ref=e56]\n- textbox \"为 Gemini 输入提示\" [ref=e61]\n- button \"对话\" [pressed, ref=e57]\n- button \"任务\" [ref=e58]\n- button \"开启临时对话\" [ref=e54]\n- button \"发送\" [ref=e90]"}}'
        ;;
    esac
    ;;
  click)
    case "$*" in
      *"--element @e53"*)
        if [ "$st" = "neon_closed" ]; then echo "neon_menu" > "__STATE__"
        elif [ "$st" = "carbon_low_closed" ]; then echo "carbon_low_menu" > "__STATE__"
        fi
        ;;
      *"--element @e66"*)
        echo "carbon_low_closed" > "__STATE__"
        ;;
      *"--element @e67"*)
        echo "carbon_thinking_expanded" > "__STATE__"
        ;;
      *"--element @e82"*)
        echo "carbon_high_closed" > "__STATE__"
        ;;
    esac
    printf '%s\n' '{"ok":true,"result":{"effects":{"url":"https://gemini.google.com/app/chat-zh-1"}}}'
    ;;
  upload|keypress)
    printf '%s\n' '{"ok":true,"result":{"effects":{"url":"https://gemini.google.com/app/chat-zh-1"}}}'
    ;;
  fill)
    cat >/dev/null
    printf '%s\n' '{"ok":true,"result":{}}'
    ;;
  eval)
    case "$*" in
      *baselineCount*)
        printf '%s\n' '{"ok":true,"result":{"value":{"baselineCount":0,"lastText":""}}}'
        ;;
      *)
        printf '%s\n' '{"ok":true,"result":{"value":{"ready":true,"url":"https://gemini.google.com/app/chat-zh-1","authBlocked":false,"text":"审查完成\n<<<REVIEW_JSON_START>>>\n{\"decision\":\"CONVERGED\",\"blocking_issues\":0,\"non_blocking_issues\":0,\"convergence_reason\":\"clean\",\"blocking_files\":[]}\n<<<REVIEW_JSON_END>>>"}}}'
        ;;
    esac
    ;;
esac
"###
    .replace("__LOG__", &orca_log.display().to_string())
    .replace("__STATE__", &ui_state.display().to_string());
    fs::write(&mock_orca, script).unwrap();
    fs::set_permissions(&mock_orca, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = WebConfig {
        drive_root: drive.clone(),
        state_dir: state.clone(),
        skill_src_dir: None,
        orca_bin: mock_orca.clone(),
        driver: BrowserDriver::OrcaBrowser,
        chrome_profile: None,
        chrome_runtime: Default::default(),
        gemini_model: "Carbon".to_string(),
        gemini_mode: "Chat".to_string(),
        gemini_thinking: Some("high".to_string()),
        gemini_thinking_by_tier: None,
        skill_handle: "@adaptive-review".to_string(),
        task_timeout_secs: 5,
        poll_interval_ms: 20,
        fallback_on_web_error: true,
        archive_fallback: ArchiveFallback::Delete,
        stale_archive_days: 3,
    };

    // 1) Full transition: Neon -> 4 Carbon -> 思考等级 -> 高 超级详尽 (@e82) -> 对话 (@e57)
    let req1 = WebReviewRequest {
        repo: repo.clone(),
        source: DiffSource::Range("main...HEAD".to_string()),
        project: "mochan-agent".to_string(),
        task: "CHX-91".to_string(),
        round: "R1".to_string(),
        tier_override: None,
        contract_file: None,
        force_web: true,
        allow_local_fallback: false,
    };
    let out1 = run_web_review(&cfg, &req1).expect("Chinese Carbon high + Chat flow");
    assert_eq!(out1.mode, WebReviewMode::WebCompleted);
    let log1 = fs::read_to_string(&orca_log).unwrap();
    assert!(
        log1.contains("click --page p-zh --element @e66"),
        "must click menuitemradio 4 Carbon (@e66); got:\n{log1}"
    );
    assert!(
        log1.contains("click --page p-zh --element @e67"),
        "must expand 思考等级 submenu (@e67); got:\n{log1}"
    );
    assert!(
        log1.contains("click --page p-zh --element @e82"),
        "must click 高 超级详尽 (@e82); got:\n{log1}"
    );
    assert!(
        !log1.contains("click --page p-zh --element @e80"),
        "must never false-match 低 快速、高效 (@e80) for '高'; got:\n{log1}"
    );
    assert!(
        !log1.contains("click --page p-zh --element @e54"),
        "must never click 开启临时对话 (@e54) for Chat/对话; got:\n{log1}"
    );

    // 2) Fast-path when already on "Carbon 高" + "对话" [pressed]: 0 clicks on @e53 and @e57
    fs::remove_file(&orca_log).unwrap();
    fs::write(&ui_state, "carbon_high_closed").unwrap();
    let req2 = WebReviewRequest {
        task: "CHX-93".to_string(),
        ..req1.clone()
    };
    let out2 = run_web_review(&cfg, &req2).expect("Carbon 高 fast path");
    assert_eq!(out2.mode, WebReviewMode::WebCompleted);
    let log2 = fs::read_to_string(&orca_log).unwrap();
    assert!(
        !log2.contains("click --page p-zh --element @e53"),
        "already-active Carbon 高 picker @e53 must not be opened; got:\n{log2}"
    );
    assert!(
        !log2.contains("click --page p-zh --element @e57"),
        "already-pressed 对话 button @e57 must not be clicked; got:\n{log2}"
    );

    // 3) F1 + F4: in R2 ("auto" -> low), when 2-level menu opens and target thinking is already checked=true, 2 Escapes close both levels
    fs::remove_file(&orca_log).unwrap();
    fs::write(&ui_state, "carbon_low_closed").unwrap();
    let mut low_cfg = cfg.clone();
    low_cfg.gemini_model = "Gemini 4 Carbon".to_string();
    low_cfg.gemini_thinking = Some("auto".to_string());
    let req_low = WebReviewRequest {
        task: "CHX-93L".to_string(),
        round: "R2".to_string(),
        ..req1.clone()
    };
    let out_low =
        run_web_review(&low_cfg, &req_low).expect("2-level Escape close when low already checked");
    assert_eq!(out_low.mode, WebReviewMode::WebCompleted);
    let log_low = fs::read_to_string(&orca_log).unwrap();
    let esc_count = log_low
        .lines()
        .filter(|l| l.contains("keypress --page p-zh --key Escape"))
        .count();
    assert_eq!(
        esc_count, 2,
        "F1: opening picker + 思考等级 submenu when option is already checked must send 2 Escapes; got:\n{log_low}"
    );

    // 3b) CHX-121: R1 with explicit "low" fails with WEB_THINKING_INVALID and zero browser calls
    fs::remove_file(&orca_log).unwrap();
    let mut r1_low_cfg = cfg.clone();
    r1_low_cfg.gemini_model = "Gemini 4 Carbon".to_string();
    r1_low_cfg.gemini_thinking = Some("low".to_string());
    r1_low_cfg.fallback_on_web_error = false;
    let req_r1_low = WebReviewRequest {
        task: "CHX-121-R1LOW".to_string(),
        round: "R1".to_string(),
        ..req1.clone()
    };
    let err_r1_low =
        ar_route::web_gemini::run_web_review_detailed(&r1_low_cfg, &req_r1_low).unwrap_err();
    assert_eq!(
        err_r1_low.error_code.as_deref(),
        Some("WEB_THINKING_INVALID")
    );
    assert!(
        !orca_log.exists(),
        "R1 low must fail before invoking browser"
    );

    // 4) Invalid thinking level surfaces WEB_THINKING_INVALID fallback cleanly
    let mut bad_thinking_cfg = cfg.clone();
    bad_thinking_cfg.gemini_thinking = Some("ultra".to_string());
    let req3 = WebReviewRequest {
        task: "CHX-94".to_string(),
        ..req1
    };
    let out3 = run_web_review(&bad_thinking_cfg, &req3).expect("fallback on invalid thinking");
    assert_eq!(out3.mode, WebReviewMode::FallbackLocal);
    assert_eq!(out3.error_code.as_deref(), Some("WEB_THINKING_INVALID"));
}

#[test]
fn r3_f2_passphrase_local_blocked_in_bundle_diff_file_contract_and_mount_prompt() {
    use ar_route::bundle::is_sensitive_bundle_path;
    use ar_route::mount_prompt::{MountedPromptInput, build_mounted_file_hook_prompt};

    let tmp = TempDir::new("r3-f2-passphrase");
    let repo = tmp.path.join("repo");
    fs::create_dir_all(repo.join("session-archive")).unwrap();
    init_git_repo(&repo);

    let sentinel = "SYNTH_PASSPHRASE_SENTINEL_R3F2_9911";
    let pp_local = repo.join("session-archive/passphrase.local.txt");
    let pp_example = repo.join("session-archive/passphrase.example.txt");
    fs::write(&pp_local, format!("{sentinel}\n")).unwrap();
    fs::write(&pp_example, "REPLACE_WITH_YOUR_PASSPHRASE\n").unwrap();

    // Predicate checks
    assert!(is_sensitive_bundle_path(
        "session-archive/passphrase.local.txt"
    ));
    assert!(is_sensitive_bundle_path("passphrase.local.txt"));
    assert!(is_sensitive_bundle_path("foo/mcp_config.local.json"));
    assert!(!is_sensitive_bundle_path(
        "session-archive/passphrase.example.txt"
    ));

    let state_dir = tmp.path.join("state");
    let drive_dir = tmp.path.join("drive");
    let assert_no_outputs = |label: &str| {
        assert!(
            !state_dir.exists() || fs::read_dir(&state_dir).unwrap().count() == 0,
            "{label}: state_dir must remain empty on refusal"
        );
        assert!(
            !drive_dir.exists() || fs::read_dir(&drive_dir).unwrap().count() == 0,
            "{label}: drive_dir must remain empty on refusal"
        );
    };

    // 1. Direct sensitive --diff-file (plain text passphrase.local.txt) -> rejected, no snapshot created
    let err_direct = build_review_bundle(
        &BundleRequest {
            repo: repo.clone(),
            source: DiffSource::File(pp_local.to_string_lossy().into_owned()),
            project: "mochan-skills".to_string(),
            task: "CHX-169-DIRECT".to_string(),
            round: "R1".to_string(),
            tier_override: Some(ReviewTier::Quick),
            contract_file: None,
            max_bundle_bytes: 256 * 1024,
        },
        &state_dir,
        &drive_dir,
    )
    .expect_err("direct sensitive --diff-file must be rejected");
    assert!(err_direct.message().to_lowercase().contains("sensitive"));
    assert_no_outputs("direct --diff-file");

    // 2. Symlink alias --diff-file pointing to passphrase.local.txt -> rejected, no snapshot created
    #[cfg(unix)]
    {
        let sym_alias = tmp.path.join("harmless.patch");
        std::os::unix::fs::symlink(&pp_local, &sym_alias).unwrap();
        let err_sym = build_review_bundle(
            &BundleRequest {
                repo: repo.clone(),
                source: DiffSource::File(sym_alias.to_string_lossy().into_owned()),
                project: "mochan-skills".to_string(),
                task: "CHX-169-SYM".to_string(),
                round: "R1".to_string(),
                tier_override: Some(ReviewTier::Quick),
                contract_file: None,
                max_bundle_bytes: 256 * 1024,
            },
            &state_dir,
            &drive_dir,
        )
        .expect_err("symlinked --diff-file must be rejected");
        assert!(err_sym.message().to_lowercase().contains("symlink"));
        assert_no_outputs("symlink --diff-file");
    }

    // 3. Sensitive --contract-file -> rejected, no snapshot created
    let err_contract = build_review_bundle(
        &BundleRequest {
            repo: repo.clone(),
            source: DiffSource::WorkingTree,
            project: "mochan-skills".to_string(),
            task: "CHX-169-CONTRACT".to_string(),
            round: "R1".to_string(),
            tier_override: Some(ReviewTier::Quick),
            contract_file: Some(pp_local.clone()),
            max_bundle_bytes: 256 * 1024,
        },
        &state_dir,
        &drive_dir,
    )
    .expect_err("sensitive --contract-file must be rejected");
    assert!(err_contract.message().to_lowercase().contains("sensitive"));
    assert_no_outputs("sensitive --contract-file");

    // 4. Unified diff containing BOTH passphrase.local.txt AND passphrase.example.txt ->
    //    local sentinel stripped, example preserved!
    let patch_path = tmp.path.join("mixed.patch");
    let patch_body = format!(
        "diff --git a/session-archive/passphrase.local.txt b/session-archive/passphrase.local.txt\n\
         new file mode 100644\n\
         --- /dev/null\n\
         +++ b/session-archive/passphrase.local.txt\n\
         @@ -0,0 +1 @@\n\
         +{sentinel}\n\
         diff --git a/session-archive/passphrase.example.txt b/session-archive/passphrase.example.txt\n\
         new file mode 100644\n\
         --- /dev/null\n\
         +++ b/session-archive/passphrase.example.txt\n\
         @@ -0,0 +1 @@\n\
         +REPLACE_WITH_YOUR_PASSPHRASE\n"
    );
    fs::write(&patch_path, patch_body).unwrap();
    let bundled = build_review_bundle(
        &BundleRequest {
            repo: repo.clone(),
            source: DiffSource::File(patch_path.to_string_lossy().into_owned()),
            project: "mochan-skills".to_string(),
            task: "CHX-169-MIXED".to_string(),
            round: "R1".to_string(),
            tier_override: Some(ReviewTier::Quick),
            contract_file: None,
            max_bundle_bytes: 256 * 1024,
        },
        &state_dir,
        &drive_dir,
    )
    .expect("mixed patch bundle succeeds with sensitive hunk stripped");
    let snap_text = fs::read_to_string(&bundled.drive_bundle_path).unwrap();
    assert!(
        !snap_text.contains(sentinel),
        "snapshot must not contain passphrase.local sentinel"
    );
    assert!(
        snap_text.contains("session-archive/passphrase.example.txt"),
        "public passphrase.example.txt must be preserved"
    );

    // 5. Mounted file-hook prompt mentions passphrase.local.* & mcp_config.local.*
    let lenses = vec!["security".to_string()];
    let prompt = build_mounted_file_hook_prompt(&MountedPromptInput {
        project: "mochan-skills",
        task: "CHX-169",
        round: "R2",
        tier: ReviewTier::Standard,
        selected_lenses: &lenses,
        turn_token: "tok",
        repo_canon: &repo,
        snapshot_path: &bundled.drive_bundle_path,
        report_tmp_path: &tmp.path.join("r.tmp"),
        report_final_path: &tmp.path.join("r.md"),
        snapshot_truncated: false,
        skill_handle: "",
    });
    assert!(prompt.contains("passphrase.local.*"));
    assert!(prompt.contains("mcp_config.local.*"));
}
