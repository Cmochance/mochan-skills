//! Host-isolated integration tests for `agy-wt` CLI using real temporary git repositories.
//! Ported from legacy `tests/test_agy_wt.py` + flag/edge regressions.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use agy_wt::git_ops::{default_safe_ignored_dirs, inspect_worktree_status};
use agy_wt::macos_app::find_macos_app_bundles;
use serde_json::{Map, Value, json};
use wt_core::path_util::{repo_hash, resolve_path_safe};
use wt_core::session::{
    atomic_write_private, hint_dir_path, read_session_hint, read_transcript_offsets,
    write_session_hint,
};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct CliFixture {
    base: PathBuf,
    root: PathBuf,
    data_dir: PathBuf,
    cfg_path: PathBuf,
    brain_dir: PathBuf,
    transcript: PathBuf,
    transcript_full: PathBuf,
    repo: PathBuf,
    plugin_root: PathBuf,
}

impl Drop for CliFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} in {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        cwd,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

impl CliFixture {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "agy-wt-cli-test-{}-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let root = resolve_path_safe(&base.to_string_lossy(), None).unwrap();

        let data_dir = root.join("agy-data");
        let cfg_path = root.join("agy-worktree.json");
        let brain_dir = data_dir.join("brain").join("conv-123");
        let logs_dir = brain_dir.join(".system_generated").join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        let transcript = logs_dir.join("transcript.jsonl");
        let transcript_full = logs_dir.join("transcript_full.jsonl");
        fs::write(&transcript, "{\"step_index\":0}\n").unwrap();
        fs::write(
            &transcript_full,
            format!("{{\"step_index\":0,\"content\":\"{}\"}}\n", "x".repeat(200)),
        )
        .unwrap();

        // Bare remote + local main repo
        let bare = root.join("origin.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare", "-b", "main"]);

        let repo = root.join("demo-repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Tester"]);
        fs::write(
            repo.join(".gitignore"),
            "build/\ndist/\n.venv/\n.pytest_cache/\n__pycache__/\n.dist/\n*.local\n",
        )
        .unwrap();
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&repo, &["add", ".gitignore", "README.md"]);
        git(&repo, &["commit", "-m", "init"]);
        git(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
        git(&repo, &["push", "-u", "origin", "main"]);
        git(&repo, &["remote", "set-head", "origin", "main"]);

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let plugin_root = manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .unwrap()
            .to_path_buf();

        Self {
            base,
            root,
            data_dir,
            cfg_path,
            brain_dir,
            transcript,
            transcript_full,
            repo,
            plugin_root,
        }
    }

    fn run_cli(&self, args: &[&str]) -> (i32, String, String) {
        let bin = env!("CARGO_BIN_EXE_agy-wt");
        let out = Command::new(bin)
            .args(args)
            .env("AGY_DATA_DIR", &self.data_dir)
            .env("AGY_WORKTREE_CONFIG", &self.cfg_path)
            .env("AGY_WORKTREE_PLUGIN_ROOT", &self.plugin_root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("spawn agy-wt");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

#[test]
fn test_enter_reuse_status_list_exit_keep_and_dual_watermarks() {
    let f = CliFixture::new("enter-reuse");
    let repo_s = f.repo.to_string_lossy().to_string();

    let (code, out, err) = f.run_cli(&[
        "enter",
        "feat/new-ui",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(code, 0, "stderr: {err}");
    let res: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(res["action"], "created");
    let expected_wt = f
        .root
        .join("demo-repo-worktree")
        .join("demo-repo-feat-new-ui");
    assert_eq!(
        PathBuf::from(res["worktree_path"].as_str().unwrap()),
        expected_wt
    );
    assert!(expected_wt.is_dir());

    let state_file = f.brain_dir.join("scratch/worktree.json");
    let mode = fs::metadata(&state_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // Re-entering reuses existing worktree
    let (code2, out2, err2) = f.run_cli(&[
        "enter",
        "feat/new-ui",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(code2, 0, "stderr: {err2}");
    assert_eq!(
        serde_json::from_str::<Value>(&out2).unwrap()["action"],
        "reused"
    );

    // Refuses nested worktree inside main repo
    let (code_nested, _, err_nested) = f.run_cli(&[
        "enter",
        "feat/nested",
        "--repo",
        &repo_s,
        "--path",
        ".worktrees/nested",
        "--session",
        "conv-123",
    ]);
    assert_eq!(code_nested, 1);
    assert!(err_nested.contains("must not overlap"), "got: {err_nested}");

    // Refuses slug/path collision with existing worktree on a different branch
    let (code_col, _, err_col) = f.run_cli(&[
        "enter",
        "feat-new-ui",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
    ]);
    assert_eq!(code_col, 1);
    assert!(
        err_col.contains("already a worktree for branch"),
        "got: {err_col}"
    );

    // Cannot enter main branch itself
    let (code_main, _, err_main) =
        f.run_cli(&["enter", "main", "--repo", &repo_s, "--session", "conv-123"]);
    assert_eq!(code_main, 1);
    assert!(err_main.contains("already checked out"), "got: {err_main}");

    // status & list report active worktree
    let (code_st, out_st, _) = f.run_cli(&[
        "status",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(code_st, 0);
    assert_eq!(
        serde_json::from_str::<Value>(&out_st).unwrap()["session_active"],
        Value::Bool(true)
    );

    let (code_ls, out_ls, _) =
        f.run_cli(&["list", "--repo", &repo_s, "--session", "conv-123", "--json"]);
    assert_eq!(code_ls, 0);
    let ls_arr: Value = serde_json::from_str(&out_ls).unwrap();
    assert!(
        ls_arr
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["branch"] == "feat/new-ui" && w["session_active"] == Value::Bool(true))
    );

    // exit records BOTH transcript.jsonl and transcript_full.jsonl watermarks
    let (code_ex, out_ex, err_ex) =
        f.run_cli(&["exit", "--repo", &repo_s, "--session", "conv-123", "--json"]);
    assert_eq!(code_ex, 0, "stderr: {err_ex}");
    let ex_res: Value = serde_json::from_str(&out_ex).unwrap();
    assert_eq!(ex_res["removed"], Value::Bool(false));
    let tp_size = fs::metadata(&f.transcript).unwrap().len();
    let tpf_size = fs::metadata(&f.transcript_full).unwrap().len();
    assert_eq!(ex_res["exit_transcript_offset"].as_u64(), Some(tp_size));
    assert_eq!(
        ex_res["exit_transcript_offsets"]["transcript.jsonl"].as_u64(),
        Some(tp_size)
    );
    assert_eq!(
        ex_res["exit_transcript_offsets"]["transcript_full.jsonl"].as_u64(),
        Some(tpf_size)
    );

    // Refuses entering a deleted prunable worktree
    fs::remove_dir_all(&expected_wt).unwrap();
    let (code_prun, _, err_prun) = f.run_cli(&[
        "enter",
        "feat/new-ui",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
    ]);
    assert_eq!(code_prun, 1);
    assert!(err_prun.contains("missing/prunable"), "got: {err_prun}");
}

#[test]
fn test_enter_post_create_rollback_existing_branches_and_template_validation() {
    let f = CliFixture::new("post-create");
    let repo_s = f.repo.to_string_lossy().to_string();

    // 1. post_create_commands receives AGY_WT_* env vars
    let env_dump = f.root.join("post_create_env.txt");
    fs::write(
        &f.cfg_path,
        serde_json::to_string(&json!({
            "enter": {
                "post_create_commands": [
                    format!("printf '%s|%s|%s' \"$AGY_WT_MAIN_DIR\" \"$AGY_WT_PATH\" \"$AGY_WT_BRANCH\" > '{}'", env_dump.to_string_lossy())
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let (c1, out1, err1) = f.run_cli(&[
        "enter",
        "feat/pc-ok",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(c1, 0, "stderr: {err1}");
    let wt1 = serde_json::from_str::<Value>(&out1).unwrap()["worktree_path"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        fs::read_to_string(&env_dump).unwrap(),
        format!("{repo_s}|{wt1}|feat/pc-ok")
    );

    // 2. Failing post_create_command rolls back newly created worktree cleanly
    fs::write(
        &f.cfg_path,
        serde_json::to_string(&json!({"enter": {"post_create_commands": ["exit 42"]}})).unwrap(),
    )
    .unwrap();
    let (c2, _, err2) = f.run_cli(&[
        "enter",
        "feat/pc-fail",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
    ]);
    assert_eq!(c2, 1);
    assert!(err2.contains("Rolled back"), "got: {err2}");
    assert!(
        !f.root
            .join("demo-repo-worktree/demo-repo-feat-pc-fail")
            .exists()
    );

    // 3. Invalid path_template placeholder & invalid branch_slug_separator raise clean error
    fs::write(
        &f.cfg_path,
        serde_json::to_string(&json!({"path_template": "../{repo}-{branch}"})).unwrap(),
    )
    .unwrap();
    let (c3, _, err3) = f.run_cli(&[
        "enter",
        "feat/bad-tpl",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
    ]);
    assert_eq!(c3, 1);
    assert!(err3.contains("Unknown placeholder"), "got: {err3}");

    fs::write(
        &f.cfg_path,
        serde_json::to_string(&json!({"branch_slug_separator": "/"})).unwrap(),
    )
    .unwrap();
    let (c4, _, err4) = f.run_cli(&[
        "enter",
        "feat/bad-sep",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
    ]);
    assert_eq!(c4, 1);
    assert!(
        err4.contains("Invalid branch_slug_separator"),
        "got: {err4}"
    );

    // 4. Corrupt JSON config fails closed in CLI
    fs::write(&f.cfg_path, "{bad json").unwrap();
    let (c5, _, err5) = f.run_cli(&["status", "--repo", &repo_s]);
    assert_eq!(c5, 1);
    assert!(err5.contains("Invalid or unreadable config"), "got: {err5}");
}

#[test]
fn test_exit_remove_safety_gates_and_cross_repo_isolation() {
    let f = CliFixture::new("exit-gates");
    let repo_s = f.repo.to_string_lossy().to_string();

    let (c1, out1, err1) = f.run_cli(&[
        "enter",
        "feat/ex1",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(c1, 0, "stderr: {err1}");
    let wt1 = PathBuf::from(
        serde_json::from_str::<Value>(&out1).unwrap()["worktree_path"]
            .as_str()
            .unwrap(),
    );

    // Mutually exclusive flags
    let (cm, _, errm) = f.run_cli(&[
        "exit",
        "--remove",
        "--keep",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
    ]);
    assert_eq!(cm, 1);
    assert!(errm.contains("mutually exclusive"), "got: {errm}");

    // Boolean flag with =value rejected with exit code 2
    let (ceq, _, erreq) = f.run_cli(&["exit", "--remove=true", "--repo", &repo_s]);
    assert_eq!(ceq, 2);
    assert!(erreq.contains("ignored explicit argument"), "got: {erreq}");

    // Unbound exit in keep mode fails instead of silent no-op
    let (cu, _, erru) = f.run_cli(&["exit", "--repo", &repo_s]);
    assert_eq!(cu, 1);
    assert!(erru.contains("no active agy session"), "got: {erru}");

    // Dirty tracked file blocks --remove
    fs::write(wt1.join("README.md"), "dirty\n").unwrap();
    let (cd, _, errd) = f.run_cli(&[
        "exit",
        "--remove",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
    ]);
    assert_eq!(cd, 1);
    assert!(errd.contains("uncommitted changes"), "got: {errd}");
    fs::write(wt1.join("README.md"), "hello\n").unwrap();

    // Untracked Unicode file blocks --remove
    fs::write(wt1.join("中文笔记.txt"), "note").unwrap();
    let (cut, _, errut) = f.run_cli(&[
        "exit",
        "--remove",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
    ]);
    assert_eq!(cut, 1);
    assert!(errut.contains("中文笔记.txt"), "got: {errut}");
    fs::remove_file(wt1.join("中文笔记.txt")).unwrap();

    // Dot-dir safe defaults (.venv, .pytest_cache, nested __pycache__) pass, while .dist/ blocks
    fs::create_dir_all(wt1.join(".venv")).unwrap();
    fs::write(wt1.join(".venv/pyvenv.cfg"), "x").unwrap();
    fs::create_dir_all(wt1.join(".pytest_cache")).unwrap();
    fs::write(wt1.join(".pytest_cache/v"), "x").unwrap();
    fs::create_dir_all(wt1.join("pkg/__pycache__")).unwrap();
    fs::write(wt1.join("pkg/__pycache__/a.pyc"), "x").unwrap();
    fs::create_dir_all(wt1.join(".dist")).unwrap();
    fs::write(wt1.join(".dist/secret"), "keep!").unwrap();

    let (c_dot, _, err_dot) = f.run_cli(&[
        "exit",
        "--remove",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
    ]);
    assert_eq!(c_dot, 1);
    assert!(err_dot.contains(".dist"), "got: {err_dot}");
    assert!(!err_dot.contains(".venv"), "got: {err_dot}");
    assert!(!err_dot.contains(".pytest_cache"), "got: {err_dot}");
    assert!(!err_dot.contains("__pycache__"), "got: {err_dot}");

    // --confirm-ignored removes worktree cleanly
    let (c_rm, out_rm, err_rm) = f.run_cli(&[
        "exit",
        "--remove",
        "--confirm-ignored",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(c_rm, 0, "stderr: {err_rm}");
    assert_eq!(
        serde_json::from_str::<Value>(&out_rm).unwrap()["removed"],
        Value::Bool(true)
    );
    assert!(!wt1.exists());

    // Cross-repo isolation: active on repo A must NOT be clobbered by exit --repo repoB
    let repo_b = f.root.join("repo-b");
    fs::create_dir_all(&repo_b).unwrap();
    git(&repo_b, &["init", "-b", "main"]);
    git(&repo_b, &["config", "user.email", "t@e.com"]);
    git(&repo_b, &["config", "user.name", "T"]);
    fs::write(repo_b.join("a.txt"), "a\n").unwrap();
    git(&repo_b, &["add", "."]);
    git(&repo_b, &["commit", "-m", "init"]);

    let (ce, _, erre) = f.run_cli(&[
        "enter",
        "feat/repo-a-wt",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
    ]);
    assert_eq!(ce, 0, "stderr: {erre}");
    let (c_cross, _, err_cross) = f.run_cli(&[
        "exit",
        "--repo",
        &repo_b.to_string_lossy(),
        "--session",
        "conv-123",
    ]);
    assert_eq!(c_cross, 1);
    assert!(
        err_cross.contains("different repository"),
        "got: {err_cross}"
    );
    let st: Value = serde_json::from_str(
        &fs::read_to_string(f.brain_dir.join("scratch/worktree.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(st["state"], "active");
}

#[test]
fn test_close_modes_no_remote_delete_already_absent_and_local_only() {
    let f = CliFixture::new("close-modes");
    let repo_s = f.repo.to_string_lossy().to_string();

    // 1. --no-remote-delete passes Step 6 and marks session exited
    let (c1, out1, err1) = f.run_cli(&[
        "enter",
        "feat/keep-rem",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(c1, 0, "stderr: {err1}");
    let wt1 = PathBuf::from(
        serde_json::from_str::<Value>(&out1).unwrap()["worktree_path"]
            .as_str()
            .unwrap(),
    );
    git(&wt1, &["push", "-u", "origin", "feat/keep-rem"]);

    let (c_nr, out_nr, err_nr) = f.run_cli(&[
        "close",
        "--no-remote-delete",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(c_nr, 0, "stderr: {err_nr}");
    let res_nr: Value = serde_json::from_str(&out_nr).unwrap();
    assert_eq!(res_nr["remote_branch_status"], "skipped");
    assert!(!wt1.exists());
    let st: Value = serde_json::from_str(
        &fs::read_to_string(f.brain_dir.join("scratch/worktree.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(st["state"], "exited");

    // 2. already-absent remote branch when unrelated suffix branch refs/heads/team/fix exists
    let (c2, out2, err2) = f.run_cli(&[
        "enter",
        "fix",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(c2, 0, "stderr: {err2}");
    let wt2 = PathBuf::from(
        serde_json::from_str::<Value>(&out2).unwrap()["worktree_path"]
            .as_str()
            .unwrap(),
    );
    git(&wt2, &["push", "origin", "HEAD:refs/heads/team/fix"]);

    let (c_abs, out_abs, err_abs) = f.run_cli(&[
        "close",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(c_abs, 0, "stderr: {err_abs}");
    assert_eq!(
        serde_json::from_str::<Value>(&out_abs).unwrap()["remote_branch_status"],
        "already-absent"
    );

    // 3. Local-only repo without origin remote
    let local_repo = f.root.join("local-only");
    fs::create_dir_all(&local_repo).unwrap();
    git(&local_repo, &["init", "-b", "main"]);
    git(&local_repo, &["config", "user.email", "t@e.com"]);
    git(&local_repo, &["config", "user.name", "T"]);
    fs::write(local_repo.join("x.txt"), "x\n").unwrap();
    git(&local_repo, &["add", "."]);
    git(&local_repo, &["commit", "-m", "init"]);
    let local_s = local_repo.to_string_lossy().to_string();

    let (c3, _, err3) = f.run_cli(&[
        "enter",
        "feat/loc",
        "--repo",
        &local_s,
        "--session",
        "conv-123",
    ]);
    assert_eq!(c3, 0, "stderr: {err3}");
    let (c_loc, out_loc, err_loc) = f.run_cli(&[
        "close",
        "--repo",
        &local_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(c_loc, 0, "stderr: {err_loc}");
    assert_eq!(
        serde_json::from_str::<Value>(&out_loc).unwrap()["remote_branch_status"],
        "no-remote"
    );
}

#[test]
fn test_hook_hint_consumption_ttl_and_atomic_symlink_refusal() {
    let f = CliFixture::new("hook-hint");
    let repo_s = f.repo.to_string_lossy().to_string();
    let hint_path = hint_dir_path().join(format!("{}.json", repo_hash(&f.repo)));
    let _ = fs::remove_file(&hint_path);

    // Write hint file mimicking PreToolUse hook with /artifacts suffix
    let mut hint = Map::new();
    hint.insert("conversation_id".to_string(), Value::from("conv-123"));
    hint.insert(
        "brain_dir".to_string(),
        Value::from(f.brain_dir.join("artifacts").to_string_lossy().into_owned()),
    );
    hint.insert(
        "transcript_path".to_string(),
        Value::from(f.transcript_full.to_string_lossy().into_owned()),
    );
    write_session_hint(&f.repo, hint);

    // Invoke agy-wt enter WITHOUT --session -> consumes hook-hint and normalizes /artifacts
    let (c1, out1, err1) = f.run_cli(&["enter", "feat/hint-e2e", "--repo", &repo_s, "--json"]);
    assert_eq!(c1, 0, "stderr: {err1}");
    let res1: Value = serde_json::from_str(&out1).unwrap();
    assert_eq!(res1["session_bound"], Value::Bool(true));
    assert_eq!(res1["session_bind_source"], "hook-hint");
    assert_eq!(
        PathBuf::from(res1["state_file"].as_str().unwrap()),
        f.brain_dir.join("scratch/worktree.json")
    );
    // Hint was consumed (unlinked)
    assert!(read_session_hint(&f.repo, 30.0, false).is_none());

    // Expired hint is ignored (max_age_sec = -1.0)
    let mut hint2 = Map::new();
    hint2.insert("conversation_id".to_string(), Value::from("conv-123"));
    hint2.insert(
        "brain_dir".to_string(),
        Value::from(f.brain_dir.to_string_lossy().into_owned()),
    );
    write_session_hint(&f.repo, hint2);
    assert!(read_session_hint(&f.repo, -1.0, false).is_none());
    let _ = fs::remove_file(&hint_path);

    // atomic_write_private refuses pre-existing symlink
    let victim = f.root.join("victim.txt");
    fs::write(&victim, "safe").unwrap();
    let link = f.root.join("link.json");
    symlink(&victim, &link).unwrap();
    assert!(atomic_write_private(&link, "pwned", 0o600).is_err());
    assert_eq!(fs::read_to_string(&victim).unwrap(), "safe");
}

#[test]
fn test_strict_bare_repo_name_and_macos_app_symlink_guard() {
    let f = CliFixture::new("strict-macos");
    let repo_s = f.repo.to_string_lossy().to_string();

    // Bare repo name in strict_main_repos is recognized by strict add (no dup) & strict remove
    fs::write(
        &f.cfg_path,
        serde_json::to_string(&json!({"strict_main_repos": ["demo-repo"]})).unwrap(),
    )
    .unwrap();
    let (c_add, out_add, _) = f.run_cli(&["strict", "add", &repo_s]);
    assert_eq!(c_add, 0);
    assert!(out_add.contains("Already"), "got: {out_add}");

    let (c_rm, out_rm, _) = f.run_cli(&["strict", "remove", &repo_s]);
    assert_eq!(c_rm, 0);
    assert!(out_rm.contains("Removed"), "got: {out_rm}");

    // find_macos_app_bundles skips symlinked .app and symlinked dist/ outside wt_path
    let fake_wt = f.root.join("fake-wt");
    fs::create_dir_all(fake_wt.join("build/Demo.app/Contents")).unwrap();
    let outside_app = f.root.join("External.app");
    fs::create_dir_all(outside_app.join("Contents")).unwrap();
    symlink(&outside_app, fake_wt.join("build/Linked.app")).unwrap();
    let outside_dist = f.root.join("outside-dist");
    fs::create_dir_all(outside_dist.join("Escaped.app/Contents")).unwrap();
    symlink(&outside_dist, fake_wt.join("dist")).unwrap();

    let found = find_macos_app_bundles(&fake_wt);
    let names: Vec<String> = found
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["Demo.app".to_string()]);
}

#[test]
fn test_round2_cli_regressions_norm_safe_rollback_wt_target_foreachref_and_doctor() {
    let f = CliFixture::new("round2-cli");
    let repo_s = f.repo.to_string_lossy().to_string();

    // R2-1: nested src/build/secrets.env and regular file config/build MUST NOT be treated as safe
    fs::write(
        f.repo.join(".gitignore"),
        "build/\ndist/\n__pycache__/\nsrc/build/\nconfig/build\n",
    )
    .unwrap();
    git(&f.repo, &["add", ".gitignore"]);
    git(&f.repo, &["commit", "-m", "update gitignore"]);
    git(&f.repo, &["push", "origin", "main"]);

    let (c1, out1, err1) = f.run_cli(&[
        "enter",
        "feat/r2-safe",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(c1, 0, "stderr: {err1}");
    let wt1 = PathBuf::from(
        serde_json::from_str::<Value>(&out1).unwrap()["worktree_path"]
            .as_str()
            .unwrap(),
    );
    fs::create_dir_all(wt1.join("src/build")).unwrap();
    fs::write(wt1.join("src/build/secrets.env"), "secret").unwrap();
    fs::create_dir_all(wt1.join("config")).unwrap();
    fs::write(wt1.join("config/build"), "regular-file").unwrap();
    fs::create_dir_all(wt1.join("pkg/__pycache__")).unwrap();
    fs::write(wt1.join("pkg/__pycache__/m.pyc"), "pyc").unwrap();

    let st_info = inspect_worktree_status(&wt1, &default_safe_ignored_dirs()).unwrap();
    assert!(
        st_info
            .ignored_unsafe
            .iter()
            .any(|x| x.contains("src/build"))
    );
    assert!(
        st_info
            .ignored_unsafe
            .iter()
            .any(|x| x.contains("config/build"))
    );
    assert!(
        st_info
            .ignored_safe
            .iter()
            .any(|x| x.contains("__pycache__"))
    );
    fs::remove_dir_all(wt1.join("src")).unwrap();
    fs::remove_dir_all(wt1.join("config")).unwrap();

    // R2-2: post_create_commands failure after creating untracked file force-rolls back worktree AND branch
    fs::write(
        &f.cfg_path,
        serde_json::to_string(&json!({
            "enter": {"post_create_commands": ["touch partial.tmp && exit 1"]}
        }))
        .unwrap(),
    )
    .unwrap();
    let (c_rb, _, err_rb) = f.run_cli(&[
        "enter",
        "feat/r2-rollback",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
    ]);
    assert_eq!(c_rb, 1);
    assert!(
        err_rb.contains("Rolled back newly created worktree and branch"),
        "got: {err_rb}"
    );
    assert!(
        !f.root
            .join("demo-repo-worktree/demo-repo-feat-r2-rollback")
            .exists()
    );
    assert!(!git(&f.repo, &["branch", "--list"]).contains("feat/r2-rollback"));
    fs::remove_file(&f.cfg_path).unwrap();

    // R2-3: exit --remove --repo <wtB> removes wtB (NOT session's active wt1) and keeps wt1 bound
    let (c2, out2, err2) = f.run_cli(&["enter", "feat/r2-wtb", "--repo", &repo_s, "--json"]);
    assert_eq!(c2, 0, "stderr: {err2}");
    let wt_b = PathBuf::from(
        serde_json::from_str::<Value>(&out2).unwrap()["worktree_path"]
            .as_str()
            .unwrap(),
    );
    let (c_rm_b, _, err_rm_b) = f.run_cli(&[
        "exit",
        "--remove",
        "--repo",
        &wt_b.to_string_lossy(),
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(c_rm_b, 0, "stderr: {err_rm_b}");
    assert!(!wt_b.exists());
    assert!(wt1.is_dir());
    let st_after: Value = serde_json::from_str(
        &fs::read_to_string(f.brain_dir.join("scratch/worktree.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(st_after["state"], "active");
    assert_eq!(
        PathBuf::from(st_after["worktree_path"].as_str().unwrap()),
        wt1
    );

    // R2-4: +feat/r2-safe branch coexisting with feat/r2-safe does not break Step 6 for-each-ref
    git(&f.repo, &["branch", "+feat/r2-safe", "main"]);
    let (c_cl, _, err_cl) = f.run_cli(&[
        "close",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(c_cl, 0, "stderr: {err_cl}");

    // R2-5: cmd_doctor catches raw strict_main_repos type error & invalid per-repo guard.mode
    fs::write(
        &f.cfg_path,
        serde_json::to_string(&json!({
            "strict_main_repos": "~/not-a-list",
            "repos": {"demo": {"guard": {"mode": "bogus"}}}
        }))
        .unwrap(),
    )
    .unwrap();
    let (c_doc, out_doc, _) = f.run_cli(&["doctor"]);
    assert_eq!(c_doc, 1);
    assert!(
        out_doc.contains("strict_main_repos must be a JSON list"),
        "got: {out_doc}"
    );
    assert!(
        out_doc.contains("repos['demo'].guard.mode='bogus'"),
        "got: {out_doc}"
    );

    // R2-6: read_transcript_offsets picks up extra_tp even when brain_dir default is absent
    let custom_tp = f.root.join("custom-logs/transcript.jsonl");
    fs::create_dir_all(custom_tp.parent().unwrap()).unwrap();
    fs::write(&custom_tp, "hello-watermark\n").unwrap();
    let expected_sz = fs::metadata(&custom_tp).unwrap().len();
    let missing_brain = f.root.join("missing-brain");
    let (compat_off, off_map) = read_transcript_offsets(Some(&missing_brain), Some(&custom_tp));
    assert_eq!(compat_off, expected_sz);
    assert_eq!(off_map.get("transcript.jsonl").copied(), Some(expected_sz));
}

#[test]
fn test_thorough_review_cli_regressions_s13_c2_c4_c5_c8() {
    let f = CliFixture::new("thorough-cli");
    let repo_s = f.repo.to_string_lossy().to_string();

    // C2: split_flag MUST NOT split positional args on '='
    let (c_bad_act, _, err_bad_act) = f.run_cli(&["strict", "add=bogus", &repo_s]);
    assert_eq!(c_bad_act, 2, "strict add=bogus must exit 2");
    assert!(err_bad_act.contains("invalid action"), "got: {err_bad_act}");

    let (c_eq_br, out_eq_br, err_eq_br) = f.run_cli(&[
        "enter",
        "feat/k=v",
        "--repo",
        &repo_s,
        "--session",
        "conv-123",
        "--json",
    ]);
    assert_eq!(c_eq_br, 0, "stderr: {err_eq_br}");
    assert_eq!(
        serde_json::from_str::<Value>(&out_eq_br).unwrap()["branch"],
        "feat/k=v"
    );

    // S13: --base starting with '-' MUST be rejected (no git option injection / arbitrary file creation)
    let pwn_file = f.root.join("pwn-output.txt");
    let (c_inj_enter, _, err_inj_enter) =
        f.run_cli(&["enter", "feat/inj", "--base=--detach", "--repo", &repo_s]);
    assert_eq!(c_inj_enter, 1);
    assert!(
        err_inj_enter.contains("invalid base ref"),
        "got: {err_inj_enter}"
    );

    let (c_inj_close, _, err_inj_close) = f.run_cli(&[
        "close",
        "feat/k=v",
        &format!("--base=--output={}", pwn_file.to_string_lossy()),
        "--repo",
        &repo_s,
    ]);
    assert_eq!(c_inj_close, 1);
    assert!(
        err_inj_close.contains("invalid base ref"),
        "got: {err_inj_close}"
    );
    assert!(
        !pwn_file.exists(),
        "git diff --output option injection created file!"
    );

    // C4: Missing value for option flag exits 2 (not 1)
    let (c_miss, _, err_miss) = f.run_cli(&["enter", "feat/x", "--base"]);
    assert_eq!(
        c_miss, 2,
        "missing option arg must exit 2, stderr: {err_miss}"
    );
    assert!(
        err_miss.contains("expected one argument"),
        "got: {err_miss}"
    );

    // C5: '--' end-of-options works in enter and close
    let (c_dd, out_dd, err_dd) =
        f.run_cli(&["enter", "--repo", &repo_s, "--json", "--", "feat/dd-test"]);
    assert_eq!(c_dd, 0, "enter with -- failed: {err_dd}");
    assert_eq!(
        serde_json::from_str::<Value>(&out_dd).unwrap()["branch"],
        "feat/dd-test"
    );
    let (c_dd_cl, _, err_dd_cl) =
        f.run_cli(&["close", "--repo", &repo_s, "--json", "--", "feat/dd-test"]);
    assert_eq!(c_dd_cl, 0, "close with -- failed: {err_dd_cl}");

    // C8: init-config on ENOTDIR parent returns error (exit 1), NOT "Config already exists" (exit 0)
    let blocking_file = f.root.join("not-a-dir");
    fs::write(&blocking_file, "x").unwrap();
    let bad_cfg = blocking_file.join("cfg.json");
    let bin = env!("CARGO_BIN_EXE_agy-wt");
    let out_ic = Command::new(bin)
        .args(["init-config"])
        .env("AGY_DATA_DIR", &f.data_dir)
        .env("AGY_WORKTREE_CONFIG", &bad_cfg)
        .env("AGY_WORKTREE_PLUGIN_ROOT", &f.plugin_root)
        .output()
        .unwrap();
    assert_eq!(
        out_ic.status.code(),
        Some(1),
        "init-config on ENOTDIR must fail, stdout={}, stderr={}",
        String::from_utf8_lossy(&out_ic.stdout),
        String::from_utf8_lossy(&out_ic.stderr)
    );
}
