use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use agy_context_audit::config::Config;
use agy_context_audit::time_util::{SECS_PER_DAY, parse_timestamp};
use agy_context_audit::timeline::Timeline;
use agy_context_audit::{AuditScope, compute_status, mark_audited, run_hook};

static CASE_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        let id = CASE_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "agy-context-audit-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temp workspace");
        let canonical = root.canonicalize().expect("canonicalize temp workspace");
        Self { root: canonical }
    }

    fn init_repo(&self, rel: &str) -> PathBuf {
        let dir = self.root.join(rel);
        fs::create_dir_all(&dir).expect("mkdir repo");
        run_git(&dir, &["init", "-q", "-b", "main"]);
        run_git(&dir, &["config", "user.email", "test@example.com"]);
        run_git(&dir, &["config", "user.name", "Test"]);
        fs::write(dir.join("README.md"), "# test\n").expect("write readme");
        run_git(&dir, &["add", "README.md"]);
        run_git(&dir, &["commit", "-q", "-m", "init"]);
        dir
    }

    fn config(&self) -> (Config, PathBuf) {
        let timeline = self.root.join(".context-audit-timeline.md");
        let cfg = Config {
            timeline_path: timeline.to_string_lossy().into_owned(),
            workspace_roots: vec![self.root.to_string_lossy().into_owned()],
            ..Config::default()
        };
        (cfg, timeline)
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .expect("spawn git");
    assert!(status.success(), "git {args:?} failed in {}", dir.display());
}

fn hook_payload(cwd: &Path) -> String {
    serde_json::json!({ "cwd": cwd.to_string_lossy() }).to_string()
}

fn extract_sys_msg(out: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(out).expect("valid hook JSON");
    val.get("injectSteps")?
        .get(0)?
        .get("systemMessage")?
        .get("systemMessage")?
        .as_str()
        .map(str::to_string)
}

#[test]
fn first_visit_auto_creates_never_and_deferral_keeps_document_unchanged() {
    let ws = TempWorkspace::new("first-visit");
    let repo_a = ws.init_repo("alpha");
    let (cfg, timeline_path) = ws.config();
    let day0 = parse_timestamp("2026-12-01T10:00:00Z").expect("ts");

    assert!(!timeline_path.exists());

    // First entry: auto-creates timeline and `alpha` with `never`, immediately prompts both scopes.
    let out1 = run_hook(&hook_payload(&repo_a), &cfg, day0);
    let msg1 = extract_sys_msg(&out1).expect("should prompt on first visit");
    assert!(msg1.contains("project=\"alpha\" (never, auto-registered"));
    assert!(msg1.contains("global=DUE (never"));
    assert!(msg1.contains("是否需要文档体检？"));

    let raw_after_first = fs::read_to_string(&timeline_path).expect("timeline created");
    let tl = Timeline::parse(&raw_after_first, day0, 7).expect("parse timeline");
    assert_eq!(tl.global.last_audited, None);
    assert_eq!(tl.projects["alpha"].last_audited, None);

    // User defers -> re-entering next day does NOT modify the file and still prompts.
    let out2 = run_hook(&hook_payload(&repo_a), &cfg, day0 + SECS_PER_DAY);
    let msg2 = extract_sys_msg(&out2).expect("still prompts after deferral");
    assert!(msg2.contains("project=\"alpha\" (never,"));
    let raw_after_defer = fs::read_to_string(&timeline_path).expect("read timeline");
    assert_eq!(raw_after_first, raw_after_defer);
}

#[test]
fn cross_project_skips_fresh_global_after_another_project_audits_it() {
    let ws = TempWorkspace::new("cross-project");
    let repo_a = ws.init_repo("alpha");
    let repo_b = ws.init_repo("beta");
    let (cfg, timeline_path) = ws.config();
    let day0 = parse_timestamp("2026-12-01T00:00:00Z").expect("ts");

    // Audit alpha + global on day 0.
    mark_audited(
        &repo_a,
        &cfg,
        AuditScope::All,
        None,
        "full pass on alpha",
        day0,
    )
    .expect("mark all");

    // Day 2: alpha is fresh -> 0 tokens `{}`.
    let out_a_fresh = run_hook(&hook_payload(&repo_a), &cfg, day0 + 2 * SECS_PER_DAY);
    assert_eq!(out_a_fresh, "{}");

    // Day 2: enter beta (never audited) -> beta IS due, but global is FRESH (2d < 7d) -> SKIP global!
    let out_b = run_hook(&hook_payload(&repo_b), &cfg, day0 + 2 * SECS_PER_DAY);
    let msg_b = extract_sys_msg(&out_b).expect("beta should prompt");
    assert!(msg_b.contains("project=\"beta\" (never, auto-registered"));
    assert!(msg_b.contains("global=SKIP (fresh, last=2026-12-01, 2d ago < 7d)"));
    assert!(msg_b.contains("--scope project --project beta"));

    // Mark beta ONLY (`--scope project`) on day 2 -> global timestamp stays at day 0!
    mark_audited(
        &repo_b,
        &cfg,
        AuditScope::Project,
        None,
        "beta only",
        day0 + 2 * SECS_PER_DAY,
    )
    .expect("mark beta");
    let raw = fs::read_to_string(&timeline_path).expect("read timeline");
    let tl = Timeline::parse(&raw, day0 + 2 * SECS_PER_DAY, 7).expect("parse");
    assert_eq!(tl.global.last_audited, Some(day0));
    assert_eq!(
        tl.projects["beta"].last_audited,
        Some(day0 + 2 * SECS_PER_DAY)
    );

    // Day 7: global IS overdue (7d >= 7d), beta is still fresh (5d < 7d) -> project-gated => `{}`!
    let out_b_day7 = run_hook(&hook_payload(&repo_b), &cfg, day0 + 7 * SECS_PER_DAY);
    assert_eq!(out_b_day7, "{}");

    // Day 7: alpha IS overdue (7d >= 7d) AND global IS overdue (7d >= 7d) -> prompts BOTH!
    let out_a_day7 = run_hook(&hook_payload(&repo_a), &cfg, day0 + 7 * SECS_PER_DAY);
    let msg_a = extract_sys_msg(&out_a_day7).expect("alpha due on day 7");
    assert!(msg_a.contains("project=\"alpha\" (last=2026-12-01, 7d ago"));
    assert!(msg_a.contains("global=DUE (last=2026-12-01, 7d ago"));
}

#[test]
fn linked_worktree_normalizes_to_main_project_row() {
    let ws = TempWorkspace::new("worktree");
    let main_repo = ws.init_repo("demo");
    let wt_dir = ws.root.join("demo-worktree").join("demo-feat-x");
    fs::create_dir_all(wt_dir.parent().expect("parent")).expect("mkdir wt parent");
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/x",
            wt_dir.to_str().expect("utf8"),
        ],
    );

    let (cfg, timeline_path) = ws.config();
    let day0 = parse_timestamp("2026-12-01T00:00:00Z").expect("ts");

    mark_audited(
        &main_repo,
        &cfg,
        AuditScope::All,
        None,
        "audited main",
        day0,
    )
    .expect("mark main");

    // Entering the linked worktree sees `demo` as fresh and does NOT create a duplicate row.
    let out_wt = run_hook(&hook_payload(&wt_dir), &cfg, day0 + SECS_PER_DAY);
    assert_eq!(out_wt, "{}");

    let raw = fs::read_to_string(&timeline_path).expect("read");
    let tl = Timeline::parse(&raw, day0 + SECS_PER_DAY, 7).expect("parse");
    assert_eq!(tl.projects.len(), 1);
    assert!(tl.projects.contains_key("demo"));
}

#[test]
fn ignores_reference_dirs_and_outside_repos_and_status_is_read_only() {
    let ws = TempWorkspace::new("ignore");
    let ref_repo = ws.init_repo("references/ECC");
    let normal_repo = ws.init_repo("app");
    let outside = TempWorkspace::new("outside");
    let outside_repo = outside.init_repo("stray");

    let (cfg, timeline_path) = ws.config();
    let day0 = parse_timestamp("2026-12-01T00:00:00Z").expect("ts");

    assert_eq!(run_hook(&hook_payload(&ref_repo), &cfg, day0), "{}");
    assert_eq!(run_hook(&hook_payload(&outside_repo), &cfg, day0), "{}");
    assert!(!timeline_path.exists());

    // `compute_status` must remain strictly read-only.
    let st = compute_status(&normal_repo, &cfg, day0, false).expect("status");
    assert!(!st.timeline_exists);
    assert!(st.hook_would_prompt);
    assert!(!timeline_path.exists());
}

#[test]
fn malformed_timeline_fails_closed_on_mark_and_open_on_hook() {
    let ws = TempWorkspace::new("malformed");
    let repo = ws.init_repo("alpha");
    let (cfg, timeline_path) = ws.config();
    let day0 = parse_timestamp("2026-12-01T00:00:00Z").expect("ts");
    let original = "# Not a timeline\n\nKeep my notes safe.\n";
    fs::write(&timeline_path, original).expect("write unrelated file");

    // Hook fails open and never overwrites unrelated content.
    assert_eq!(run_hook(&hook_payload(&repo), &cfg, day0), "{}");
    assert_eq!(fs::read_to_string(&timeline_path).expect("read"), original);

    // `mark_audited` fails closed and never overwrites unrelated content.
    assert!(mark_audited(&repo, &cfg, AuditScope::Project, None, "x", day0).is_err());
    assert_eq!(fs::read_to_string(&timeline_path).expect("read"), original);
}

#[cfg(unix)]
#[test]
fn symlink_timeline_is_rejected_without_clobbering_target() {
    let ws = TempWorkspace::new("symlink");
    let repo = ws.init_repo("alpha");
    let (cfg, timeline_path) = ws.config();
    let victim = ws.root.join("victim.txt");
    fs::write(&victim, "precious\n").expect("write victim");
    std::os::unix::fs::symlink(&victim, &timeline_path).expect("create symlink");
    let day0 = parse_timestamp("2026-12-01T00:00:00Z").expect("ts");

    assert_eq!(run_hook(&hook_payload(&repo), &cfg, day0), "{}");
    assert!(mark_audited(&repo, &cfg, AuditScope::Global, None, "x", day0).is_err());
    assert_eq!(
        fs::read_to_string(&victim).expect("victim intact"),
        "precious\n"
    );
}

#[test]
fn concurrent_hook_registrations_preserve_all_projects() {
    let ws = TempWorkspace::new("concurrent");
    let repos: Vec<PathBuf> = (0..4).map(|i| ws.init_repo(&format!("repo-{i}"))).collect();
    let (cfg, timeline_path) = ws.config();
    let day0 = parse_timestamp("2026-12-01T00:00:00Z").expect("ts");

    std::thread::scope(|scope| {
        for repo in &repos {
            let cfg_clone = cfg.clone();
            let repo_clone = repo.clone();
            scope.spawn(move || {
                let out = run_hook(&hook_payload(&repo_clone), &cfg_clone, day0);
                assert!(extract_sys_msg(&out).is_some());
            });
        }
    });

    let raw = fs::read_to_string(&timeline_path).expect("read timeline");
    let tl = Timeline::parse(&raw, day0, 7).expect("parse timeline");
    assert_eq!(tl.projects.len(), 4);
    for i in 0..4 {
        assert!(tl.projects.contains_key(&format!("repo-{i}")));
    }
}

#[test]
fn history_is_capped_and_global_mark_works_outside_git_repo() {
    let ws = TempWorkspace::new("history");
    let non_git = ws.root.join("plain-dir");
    fs::create_dir_all(&non_git).expect("mkdir");
    let (mut cfg, timeline_path) = ws.config();
    cfg.max_history = 10;
    let base = parse_timestamp("2026-12-01T00:00:00Z").expect("ts");

    for i in 0..15 {
        mark_audited(
            &non_git,
            &cfg,
            AuditScope::Global,
            None,
            &format!("pass-{i}"),
            base + i * 60,
        )
        .expect("mark global outside git repo");
    }

    let raw = fs::read_to_string(&timeline_path).expect("read");
    let tl = Timeline::parse(&raw, base + 1000, 7).expect("parse");
    assert_eq!(tl.history.len(), 10);
    assert_eq!(tl.history[0].note, "pass-14");
    assert_eq!(tl.history[9].note, "pass-5");
}

#[test]
fn cli_binary_e2e_init_hook_status_mark_doctor() {
    use std::io::Write;
    use std::process::Stdio;

    let bin = env!("CARGO_BIN_EXE_agy-audit");
    let ws = TempWorkspace::new("cli-e2e");
    let repo = ws.init_repo("svc");
    let cfg_path = ws.root.join("cfg.json");
    let timeline_path = ws.root.join(".context-audit-timeline.md");

    let init_out = Command::new(bin)
        .args([
            "init",
            "--config",
            cfg_path.to_str().expect("utf8"),
            "--timeline",
            timeline_path.to_str().expect("utf8"),
            "--workspace-root",
            ws.root.to_str().expect("utf8"),
        ])
        .output()
        .expect("run init");
    assert!(init_out.status.success(), "{init_out:?}");

    // Bare binary with piped stdin invokes hook mode directly (matching hooks.json).
    let mut child = Command::new(bin)
        .env("AGY_AUDIT_CONFIG", &cfg_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn bare hook");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(hook_payload(&repo).as_bytes())
        .expect("write stdin");
    let out = child.wait_with_output().expect("wait hook");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).expect("utf8");
    let msg = extract_sys_msg(stdout.trim()).expect("prompt from bare piped hook");
    assert!(msg.contains("project=\"svc\""));

    // Mark project + global via CLI, then verify status & doctor JSON.
    let mark_out = Command::new(bin)
        .args([
            "mark",
            "--config",
            cfg_path.to_str().expect("utf8"),
            "--cwd",
            repo.to_str().expect("utf8"),
            "--scope",
            "all",
            "--note",
            "e2e audited",
            "--json",
        ])
        .output()
        .expect("run mark");
    assert!(mark_out.status.success(), "{mark_out:?}");

    let status_out = Command::new(bin)
        .args([
            "status",
            "--config",
            cfg_path.to_str().expect("utf8"),
            "--cwd",
            repo.to_str().expect("utf8"),
            "--all",
            "--json",
        ])
        .output()
        .expect("run status");
    assert!(status_out.status.success());
    let st_json: serde_json::Value =
        serde_json::from_slice(&status_out.stdout).expect("valid status json");
    assert_eq!(st_json["hook_would_prompt"], false);
    assert_eq!(st_json["global"]["due"], false);

    let doc_out = Command::new(bin)
        .args([
            "doctor",
            "--config",
            cfg_path.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("run doctor");
    assert!(doc_out.status.success());
    let doc_json: serde_json::Value =
        serde_json::from_slice(&doc_out.stdout).expect("valid doctor json");
    assert_eq!(doc_json["ok"], true);
}

#[test]
fn review_regressions_project_named_project_cli_flags_and_seed_protection() {
    let bin = env!("CARGO_BIN_EXE_agy-audit");
    let ws = TempWorkspace::new("regressions");
    let proj_named = ws.init_repo("project");
    let cfg_path = ws.root.join("cfg.json");
    let timeline_path = ws.root.join(".context-audit-timeline.md");

    // 1. Missing explicit --config fails instead of silently falling back to defaults (COR-5).
    let missing = Command::new(bin)
        .args([
            "--config",
            ws.root.join("nope.json").to_str().expect("utf8"),
            "status",
        ])
        .output()
        .expect("run status");
    assert!(!missing.status.success());

    // 2. Leading --config works and `init --seed-today` does not overwrite without --force (COR-4, COR-10).
    let init1 = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().expect("utf8"),
            "init",
            "--timeline",
            timeline_path.to_str().expect("utf8"),
            "--workspace-root",
            ws.root.to_str().expect("utf8"),
            "--cwd",
            proj_named.to_str().expect("utf8"),
            "--seed-today",
            "--note",
            "first seed",
        ])
        .output()
        .expect("init1");
    assert!(init1.status.success(), "{init1:?}");
    let snapshot = fs::read_to_string(&timeline_path).expect("read seeded");
    assert!(snapshot.contains("| project |"));

    let init2 = Command::new(bin)
        .args([
            "init",
            "--config",
            cfg_path.to_str().expect("utf8"),
            "--cwd",
            proj_named.to_str().expect("utf8"),
            "--seed-today",
            "--note",
            "overwrite attempt",
        ])
        .output()
        .expect("init2");
    assert!(init2.status.success());
    assert_eq!(fs::read_to_string(&timeline_path).expect("read"), snapshot);

    // 3. Repo named `project` is properly persisted and read back as registered + fresh (COR-2).
    let st = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().expect("utf8"),
            "status",
            "--cwd",
            proj_named.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("status");
    assert!(st.status.success(), "{st:?}");
    let st_json: serde_json::Value = serde_json::from_slice(&st.stdout).expect("json");
    assert_eq!(st_json["current_project"]["id"], "project");
    assert_eq!(st_json["current_project"]["registered"], true);
    assert_eq!(st_json["current_project"]["due"], false);

    // 4. `--scope global --project project` is rejected; `--note ""` is accepted (COR-10).
    let bad_global = Command::new(bin)
        .args([
            "mark",
            "--config",
            cfg_path.to_str().expect("utf8"),
            "--scope",
            "global",
            "--project",
            "project",
        ])
        .output()
        .expect("bad global");
    assert!(!bad_global.status.success());

    let empty_note = Command::new(bin)
        .args([
            "mark",
            "--config",
            cfg_path.to_str().expect("utf8"),
            "--cwd",
            proj_named.to_str().expect("utf8"),
            "--scope",
            "project",
            "--note",
            "",
        ])
        .output()
        .expect("empty note");
    assert!(empty_note.status.success(), "{empty_note:?}");

    // 5. Inherited GIT_DIR pointing to another repo is ignored (COR-9 / SEC-7).
    let decoy = ws.init_repo("decoy");
    let forged_status = Command::new(bin)
        .env("GIT_DIR", decoy.join(".git"))
        .args([
            "status",
            "--config",
            cfg_path.to_str().expect("utf8"),
            "--cwd",
            proj_named.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("status with GIT_DIR");
    assert!(forged_status.status.success());
    let fs_json: serde_json::Value = serde_json::from_slice(&forged_status.stdout).expect("json");
    assert_eq!(fs_json["current_project"]["id"], "project");

    // 6. Forged `.git` `gitdir:` file outside workspace_roots does not hijack a tracked repo (SEC-7).
    let outside = TempWorkspace::new("forged-wt");
    let fake_wt = outside.root.join("fake");
    fs::create_dir_all(&fake_wt).expect("mkdir fake");
    fs::write(
        fake_wt.join(".git"),
        format!("gitdir: {}\n", proj_named.join(".git").display()),
    )
    .expect("write fake .git");
    let cfg_val: Config =
        serde_json::from_str(&fs::read_to_string(&cfg_path).expect("cfg")).expect("parse cfg");
    let out_forged = run_hook(&hook_payload(&fake_wt), &cfg_val, 1_796_539_200);
    assert_eq!(out_forged, "{}");

    // 7. Oversized --note is truncated safely and never exceeds MAX_FILE_BYTES (SEC-8).
    let huge = "a".repeat(2_000);
    let mark_huge = mark_audited(
        &proj_named,
        &cfg_val,
        AuditScope::Project,
        None,
        &huge,
        1_796_539_200,
    )
    .expect("mark huge");
    assert!(mark_huge.note.chars().count() <= agy_context_audit::MAX_NOTE_CHARS);
}

#[cfg(unix)]
#[test]
fn doctor_flags_non_executable_plugin_binary_and_fifo_does_not_block() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    let bin = env!("CARGO_BIN_EXE_agy-audit");
    let ws = TempWorkspace::new("fifo-doc");
    let fake_cfg_dir = ws.root.join("agy-cfg");
    let plugin_bin = fake_cfg_dir
        .join("plugins")
        .join("agy-context-audit")
        .join("bin")
        .join("agy-audit");
    fs::create_dir_all(plugin_bin.parent().expect("parent")).expect("mkdir");
    fs::write(
        fake_cfg_dir
            .join("plugins")
            .join("agy-context-audit")
            .join("hooks.json"),
        "{}",
    )
    .expect("hooks");
    fs::write(&plugin_bin, b"#!/bin/sh\n").expect("bin");
    fs::set_permissions(&plugin_bin, fs::Permissions::from_mode(0o644)).expect("chmod 644");

    let cfg_path = ws.root.join("cfg.json");
    let timeline_path = ws.root.join(".context-audit-timeline.md");
    let init = Command::new(bin)
        .args([
            "init",
            "--config",
            cfg_path.to_str().expect("utf8"),
            "--timeline",
            timeline_path.to_str().expect("utf8"),
            "--workspace-root",
            ws.root.to_str().expect("utf8"),
        ])
        .output()
        .expect("init");
    assert!(init.status.success());

    // doctor detects non-executable 0o644 hook binary even when HOME is unset (COR-7).
    let doc_bad = Command::new(bin)
        .env_remove("HOME")
        .env("AGY_CONFIG_DIR", &fake_cfg_dir)
        .args([
            "doctor",
            "--config",
            cfg_path.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("doctor");
    assert!(!doc_bad.status.success());

    // FIFO timeline returns an error immediately without hanging (SEC-4).
    let fifo = ws.root.join("fifo.md");
    let c_fifo = CString::new(fifo.as_os_str().as_bytes()).expect("cstr");
    // SAFETY: `c_fifo` is a valid NUL-terminated path string.
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed");
    assert!(agy_context_audit::fs_safe::read_regular_no_follow(&fifo).is_err());
}
