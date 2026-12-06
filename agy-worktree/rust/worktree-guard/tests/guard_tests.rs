//! Host-isolated integration tests for `worktree-guard` PreToolUse hook.
//! Ported from legacy `tests/test_worktree_guard.py` + binary E2E & adversarial tests.

use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};
use worktree_guard::evaluate_payload;
use worktree_guard::policy::git_is_tracked;
use wt_core::config::{deep_merge, default_config};
use wt_core::path_util::{render_worktree_path, repo_hash, resolve_path_safe, strip_rel_prefix};
use wt_core::session::{hint_dir_path, read_session_hint};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempFixture {
    base: PathBuf,
    root: PathBuf,
    data_dir: PathBuf,
    brain_dir: PathBuf,
    cfg_path: PathBuf,
    strict_repo: PathBuf,
    wt_dir: PathBuf,
    normal_repo: PathBuf,
    protected_ext: PathBuf,
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn git(cwd: &Path, args: &[&str]) {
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
}

impl TempFixture {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "agy-wt-guard-test-{}-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let root = resolve_path_safe(&base.to_string_lossy(), None).unwrap();

        let data_dir = root.join("agy-data");
        let brain_dir = data_dir.join("brain").join("conv-guard-1");
        fs::create_dir_all(brain_dir.join("scratch")).unwrap();
        let cfg_path = root.join("agy-worktree.json");

        // Strict main repo + linked worktree
        let strict_repo = root.join("strict-app");
        fs::create_dir_all(&strict_repo).unwrap();
        git(&strict_repo, &["init", "-b", "main"]);
        git(&strict_repo, &["config", "user.email", "t@e.com"]);
        git(&strict_repo, &["config", "user.name", "T"]);
        fs::create_dir_all(strict_repo.join("Sources")).unwrap();
        fs::write(strict_repo.join("Sources/App.swift"), "struct App {}\n").unwrap();
        fs::create_dir_all(strict_repo.join("docs")).unwrap();
        fs::write(strict_repo.join("docs/notes.md"), "hi\n").unwrap();
        fs::write(strict_repo.join("env.local"), "tracked\n").unwrap();
        fs::create_dir_all(strict_repo.join("git/info")).unwrap();
        fs::write(strict_repo.join("git/info/exclude"), "tracked\n").unwrap();
        fs::write(strict_repo.join(".gitignore"), "build/\n").unwrap();
        git(&strict_repo, &["add", "."]);
        git(&strict_repo, &["commit", "-m", "init"]);
        fs::write(strict_repo.join(".git/info/exclude"), "local-notes.md\n").unwrap();

        let wt_dir = root.join("strict-app-worktree").join("strict-app-feat-x");
        fs::create_dir_all(wt_dir.parent().unwrap()).unwrap();
        git(
            &strict_repo,
            &[
                "worktree",
                "add",
                "-b",
                "feat/x",
                &wt_dir.to_string_lossy(),
                "main",
            ],
        );

        // Unlisted normal repo
        let normal_repo = root.join("normal-repo");
        fs::create_dir_all(&normal_repo).unwrap();
        git(&normal_repo, &["init", "-b", "main"]);
        git(&normal_repo, &["config", "user.email", "t@e.com"]);
        git(&normal_repo, &["config", "user.name", "T"]);
        fs::write(normal_repo.join("README.md"), "ok\n").unwrap();
        git(&normal_repo, &["add", "."]);
        git(&normal_repo, &["commit", "-m", "init"]);

        let protected_ext = root.join("user-account-data");
        fs::create_dir_all(&protected_ext).unwrap();

        let cfg = json!({
            "strict_main_repos": [strict_repo.to_string_lossy()],
            "repos": {
                strict_repo.to_string_lossy().to_string(): {
                    "allow_main_paths": [".git/info/exclude", "docs/*.md", "notes/", ".env.local"],
                    "protected_paths": [".build", "build/app-bin", protected_ext.to_string_lossy()],
                }
            }
        });
        fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

        Self {
            base,
            root,
            data_dir,
            brain_dir,
            cfg_path,
            strict_repo,
            wt_dir,
            normal_repo,
            protected_ext,
        }
    }

    fn payload(&self, tool_name: &str, args: Value, cwd: Option<&Path>) -> Map<String, Value> {
        let cwd_path = cwd.unwrap_or(&self.strict_repo);
        let val = json!({
            "conversationId": "conv-guard-1",
            "artifactDirectoryPath": self.brain_dir.to_string_lossy(),
            "cwd": cwd_path.to_string_lossy(),
            "toolCall": {
                "name": tool_name,
                "args": args,
            }
        });
        val.as_object().unwrap().clone()
    }

    fn run_guard_bin(&self, payload: &Value, cfg_override: Option<&Path>) -> Value {
        let bin = env!("CARGO_BIN_EXE_worktree-guard");
        let cfg = cfg_override.unwrap_or(&self.cfg_path);
        let mut child = Command::new(bin)
            .env("AGY_DATA_DIR", &self.data_dir)
            .env("AGY_WORKTREE_CONFIG", cfg)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn worktree-guard");
        {
            let stdin = child.stdin.as_mut().unwrap();
            stdin
                .write_all(serde_json::to_string(payload).unwrap().as_bytes())
                .unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "worktree-guard exited non-zero: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("valid JSON decision")
    }
}

#[test]
fn test_strict_main_file_writes_allow_paths_dotfile_and_dotgit_protection() {
    let f = TempFixture::new("file-writes");

    // Tracked & brand-new unignored files -> DENIED
    assert!(
        !evaluate_payload(
            &f.payload(
                "edit_file",
                json!({"Path": f.strict_repo.join("Sources/App.swift").to_string_lossy()}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );
    assert!(
        !evaluate_payload(
            &f.payload(
                "write_file",
                json!({"Path": f.strict_repo.join("Sources/New.swift").to_string_lossy()}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );

    // Dotfile allow_main_paths MUST NOT strip leading dots
    assert!(
        !evaluate_payload(
            &f.payload(
                "edit_file",
                json!({"Path": f.strict_repo.join("env.local").to_string_lossy()}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );
    assert!(
        !evaluate_payload(
            &f.payload(
                "edit_file",
                json!({"Path": f.strict_repo.join("git/info/exclude").to_string_lossy()}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );

    // .git/config and .git/hooks/* are DENIED while .git/info/exclude is ALLOWED
    assert!(
        !evaluate_payload(
            &f.payload(
                "edit_file",
                json!({"Path": f.strict_repo.join(".git/config").to_string_lossy()}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );
    assert!(
        !evaluate_payload(
            &f.payload(
                "write_file",
                json!({"Path": f.strict_repo.join(".git/hooks/pre-commit").to_string_lossy()}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );
    assert!(
        evaluate_payload(
            &f.payload(
                "edit_file",
                json!({"Path": f.strict_repo.join(".git/info/exclude").to_string_lossy()}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );

    // Non-.git/ allow_main_paths globs and dir prefixes work
    assert!(
        evaluate_payload(
            &f.payload(
                "edit_file",
                json!({"Path": f.strict_repo.join("docs/notes.md").to_string_lossy()}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );
    assert!(
        evaluate_payload(
            &f.payload(
                "write_file",
                json!({"Path": f.strict_repo.join("notes/todo.txt").to_string_lossy()}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );

    // Ignored local file, linked worktree, normal repo -> ALLOWED
    assert!(
        evaluate_payload(
            &f.payload(
                "write_file",
                json!({"Path": f.strict_repo.join("local-notes.md").to_string_lossy()}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );
    assert!(
        evaluate_payload(
            &f.payload(
                "edit_file",
                json!({"Path": f.wt_dir.join("Sources/App.swift").to_string_lossy()}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );
    assert!(
        evaluate_payload(
            &f.payload(
                "edit_file",
                json!({"Path": f.normal_repo.join("README.md").to_string_lossy()}),
                Some(&f.normal_repo)
            ),
            Some(&f.cfg_path)
        )
        .0
    );
}

#[test]
fn test_macos_apfs_case_insensitivity_and_symlink_repo_parity() {
    let f = TempFixture::new("apfs-symlink");

    // Symlinked repo path is still matched as strict_main_repo
    let repo_link = f.root.join("strict-link");
    symlink(&f.strict_repo, &repo_link).unwrap();
    let (ok_sym, _) = evaluate_payload(
        &f.payload(
            "edit_file",
            json!({"Path": repo_link.join("Sources/App.swift").to_string_lossy()}),
            Some(&repo_link),
        ),
        Some(&f.cfg_path),
    );
    assert!(!ok_sym, "symlinked repo path must not bypass guard");

    #[cfg(target_os = "macos")]
    {
        let alt_case_repo = f.root.join("STRICT-APP");
        if alt_case_repo.exists() {
            let (ok_alt, _) = evaluate_payload(
                &f.payload(
                    "edit_file",
                    json!({"Path": alt_case_repo.join("Sources/App.swift").to_string_lossy()}),
                    Some(&alt_case_repo),
                ),
                Some(&f.cfg_path),
            );
            assert!(
                !ok_alt,
                "APFS alternate-case repo path must not bypass guard"
            );

            let (ok_redir, _) = evaluate_payload(
                &f.payload(
                    "run_command",
                    json!({"CommandLine": "echo bad > sources/app.swift"}),
                    None,
                ),
                Some(&f.cfg_path),
            );
            assert!(
                !ok_redir,
                "APFS alternate-case redirection must not overwrite tracked file"
            );
        }
    }
}

#[test]
fn test_shell_git_redirection_and_wrapper_bypasses_plus_false_positives() {
    let f = TempFixture::new("shell-git");
    let wt = f.wt_dir.to_string_lossy().to_string();
    let strict = f.strict_repo.to_string_lossy().to_string();

    let blocked_cmds = vec![
        "git commit -m 'bad'".to_string(),
        "git add Sources/App.swift".to_string(),
        "git checkout -b feat/oops".to_string(),
        "git switch -c feat/oops".to_string(),
        "git merge feat/x".to_string(),
        "git rebase origin/main".to_string(),
        "git reset --hard HEAD~1".to_string(),
        "git stash".to_string(),
        "git pull".to_string(),
        "git pull --ff-only --no-ff".to_string(),
        "git pull --ff-only --rebase".to_string(),
        "git push origin main".to_string(),
        "git push origin --delete main".to_string(),
        "git push origin --delete refs/heads/main".to_string(),
        "git push origin :main".to_string(),
        "git push origin :refs/heads/main".to_string(),
        "git branch -D main".to_string(),
        "git branch -m main moved".to_string(),
        "git branch feat/direct".to_string(),
        // Shell wrappers, subshells, comments, background &, |&
        "echo hi # don't touch\ngit commit -m x".to_string(),
        "'git' commit -m x # don't".to_string(),
        "env git commit -m x".to_string(),
        "command git commit -m x".to_string(),
        "time git commit -m x".to_string(),
        "exec git commit -m x".to_string(),
        "! git commit -m x".to_string(),
        "(git commit -m x)".to_string(),
        "{ git commit -m x; }".to_string(),
        "true & git commit -m x".to_string(),
        "echo hi |& git commit -m x".to_string(),
        format!("cd '{wt}' && cd - && git commit -m x"),
        format!("cd -- '{strict}' && git commit -m x"),
        // Explicit --git-dir and GIT_DIR
        format!("GIT_DIR='{strict}/.git' git commit -m x"),
        format!("git --git-dir='{strict}/.git' commit -m x"),
        // Redirection bypasses
        "echo bad > Sources/App.swift".to_string(),
        "echo bad >> Sources/App.swift".to_string(),
        "echo bad >| Sources/App.swift".to_string(),
        "echo bad >& Sources/App.swift".to_string(),
        r#"echo bad > "Sources/App".swift"#.to_string(),
        r"echo bad > Sources/\App.swift".to_string(),
        "cat > Sources/NewFile.swift".to_string(),
        "echo bad > .git/config".to_string(),
    ];

    for cmd in &blocked_cmds {
        let (ok, _) = evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": cmd}),
                Some(&f.strict_repo),
            ),
            Some(&f.cfg_path),
        );
        assert!(!ok, "Expected BLOCK for: {cmd}");
    }

    // Cross-directory mutation starting from linked worktree targeting strict main
    for cmd in [
        format!("git -C '{strict}' commit -m x"),
        format!("GIT_DIR='{strict}/.git' git commit -m x"),
        format!("cd '{strict}' && git reset --hard"),
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload("run_command", json!({"CommandLine": cmd}), Some(&f.wt_dir)),
            Some(&f.cfg_path),
        );
        assert!(!ok, "Expected BLOCK from wt cwd for: {cmd}");
    }

    // Legitimate commands MUST be ALLOWED
    let allowed_cmds = vec![
        "git status".to_string(),
        "git diff --quiet origin/main feat/x --".to_string(),
        "git fetch --prune".to_string(),
        "git pull --ff-only".to_string(),
        "git pull --ff-only origin main".to_string(),
        "git worktree list".to_string(),
        format!("git worktree remove '{wt}'"),
        "git branch -a".to_string(),
        "git branch -av".to_string(),
        "git branch 2>&1".to_string(),
        "git branch -v 2>&1".to_string(),
        "git branch -D feat/x".to_string(),
        "git branch -D -- feat/x".to_string(),
        "git push origin --delete feat/x".to_string(),
        "git push origin :feat/x".to_string(),
        "git push origin :feat/x 2>&1".to_string(),
        "make install".to_string(),
        "echo local-notes.md >> .git/info/exclude".to_string(),
        r#"echo "a > Sources/App.swift""#.to_string(),
        format!("git -C '{wt}' add -A && git -C '{wt}' commit -m 'ok'"),
        format!("cd '{wt}' && git push -u origin feat/x"),
    ];
    for cmd in &allowed_cmds {
        let (ok, reason) = evaluate_payload(
            &f.payload("run_command", json!({"CommandLine": cmd}), None),
            Some(&f.cfg_path),
        );
        assert!(ok, "Expected ALLOW for {cmd:?}, got denied: {reason}");
    }
}

#[test]
fn test_worktree_install_block_and_no_false_positive_on_commit_or_grep() {
    let f = TempFixture::new("wt-install");
    let wt = f.wt_dir.to_string_lossy().to_string();

    for cmd in [
        format!("make -C '{wt}' install"),
        format!("gmake -C '{wt}' install"),
        format!("env make -C '{wt}' install"),
        format!("cd '{wt}' && make install"),
        format!("cd -P '{wt}' && make install"),
        format!("(cd '{wt}' && make install)"),
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload("run_command", json!({"CommandLine": cmd}), None),
            Some(&f.cfg_path),
        );
        assert!(!ok, "Expected BLOCK for worktree install: {cmd}");
    }

    for cmd in [
        format!("cd '{wt}' && git commit -m 'docs: warn against make install in worktree'"),
        format!("cd '{wt}' && rg 'make install' README.md"),
        format!("cd '{wt}' && echo 'run make install after merge'"),
        format!("make -C '{wt}' build && make -C '{wt}' test"),
    ] {
        let (ok, reason) = evaluate_payload(
            &f.payload("run_command", json!({"CommandLine": cmd}), None),
            Some(&f.cfg_path),
        );
        assert!(ok, "Expected ALLOW for {cmd:?}, got denied: {reason}");
    }
}

#[test]
fn test_protected_paths_and_per_repo_guard_modes_and_fail_closed() {
    let f = TempFixture::new("protected-modes");

    for cmd in [
        "rm -rf .build".to_string(),
        "rm -f build/app-bin".to_string(),
        "rm -rf build".to_string(),
        format!("rm -rf '{}'", f.protected_ext.to_string_lossy()),
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload("run_command", json!({"CommandLine": cmd}), None),
            Some(&f.cfg_path),
        );
        assert!(!ok, "Expected protected_paths BLOCK for: {cmd}");
    }
    assert!(
        evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": "rm -rf /tmp/unrelated-junk"}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );

    // Per-repo guard.mode="active-only" allows strict_repo when inactive, blocks when active
    let cfg_ao = f.root.join("cfg-active-only.json");
    fs::write(
        &cfg_ao,
        serde_json::to_string(&json!({
            "strict_main_repos": [f.strict_repo.to_string_lossy()],
            "repos": {
                f.strict_repo.to_string_lossy().to_string(): {
                    "guard": {"mode": "active-only"}
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        evaluate_payload(
            &f.payload(
                "edit_file",
                json!({"Path": f.strict_repo.join("Sources/App.swift").to_string_lossy()}),
                None
            ),
            Some(&cfg_ao)
        )
        .0
    );

    // Activate worktree -> now blocked under active-only
    let state_file = f.brain_dir.join("scratch/worktree.json");
    fs::write(
        &state_file,
        serde_json::to_string(&json!({
            "version": 1,
            "state": "active",
            "main_dir": f.strict_repo.to_string_lossy(),
            "worktree_path": f.wt_dir.to_string_lossy(),
            "branch": "feat/x",
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        !evaluate_payload(
            &f.payload(
                "edit_file",
                json!({"Path": f.strict_repo.join("Sources/App.swift").to_string_lossy()}),
                None
            ),
            Some(&cfg_ao)
        )
        .0
    );

    // Per-repo guard.enabled=false disables even worktree install blocking
    let cfg_off = f.root.join("cfg-off.json");
    fs::write(
        &cfg_off,
        serde_json::to_string(&json!({
            "strict_main_repos": [f.strict_repo.to_string_lossy()],
            "repos": {
                f.strict_repo.to_string_lossy().to_string(): {
                    "guard": {"enabled": false}
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        evaluate_payload(
            &f.payload(
                "edit_file",
                json!({"Path": f.strict_repo.join("Sources/App.swift").to_string_lossy()}),
                None
            ),
            Some(&cfg_off)
        )
        .0
    );
    assert!(
        evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": format!("make -C '{}' install", f.wt_dir.to_string_lossy())}),
                None
            ),
            Some(&cfg_off)
        )
        .0
    );

    // Corrupt JSON config fails closed on mutating tools
    let cfg_bad = f.root.join("cfg-bad.json");
    fs::write(&cfg_bad, "{broken").unwrap();
    let (ok_bad, reason_bad) = evaluate_payload(
        &f.payload(
            "edit_file",
            json!({"Path": f.normal_repo.join("README.md").to_string_lossy()}),
            Some(&f.normal_repo),
        ),
        Some(&cfg_bad),
    );
    assert!(!ok_bad);
    assert!(reason_bad.contains("config error"), "got: {reason_bad}");

    // Null nested dict `"guard": null` does NOT crash or disable protection
    let cfg_null = f.root.join("cfg-null.json");
    fs::write(
        &cfg_null,
        serde_json::to_string(&json!({
            "strict_main_repos": [f.strict_repo.to_string_lossy()],
            "guard": Value::Null,
            "exit": Value::Null,
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        !evaluate_payload(
            &f.payload(
                "edit_file",
                json!({"Path": f.strict_repo.join("Sources/App.swift").to_string_lossy()}),
                None
            ),
            Some(&cfg_null)
        )
        .0
    );

    // git_is_tracked fails closed on fatal git exit code 128
    assert!(git_is_tracked(
        &f.root.join("nonexistent-dir-xyz"),
        "README.md"
    ));
}

#[test]
fn test_session_hint_only_fires_on_real_agy_wt_exec_and_honors_repo_flag() {
    let f = TempFixture::new("session-hint");
    let hint_dir = hint_dir_path();
    let strict_hint = hint_dir.join(format!("{}.json", repo_hash(&f.strict_repo)));
    let normal_hint = hint_dir.join(format!("{}.json", repo_hash(&f.normal_repo)));
    let _ = fs::remove_file(&strict_hint);
    let _ = fs::remove_file(&normal_hint);

    // Unrelated commands mentioning agy-wt MUST NOT write hint
    let p1 = json!({
        "conversationId": "conv-guard-1",
        "artifactDirectoryPath": f.brain_dir.to_string_lossy(),
        "cwd": f.strict_repo.to_string_lossy(),
        "toolCall": {
            "name": "run_command",
            "args": {"CommandLine": "ls -la ~/.local/bin/agy-wt && rg agy-wt README.md"}
        }
    });
    let res1 = f.run_guard_bin(&p1, None);
    assert_eq!(res1["decision"], "allow");
    assert!(
        read_session_hint(&f.strict_repo, 30.0, false).is_none(),
        "unrelated command must not write session hint"
    );

    // Real `agy-wt enter --repo <normal_repo>` from strict_repo writes hint under normal_repo hash
    let p2 = json!({
        "conversationId": "conv-guard-1",
        "artifactDirectoryPath": f.brain_dir.to_string_lossy(),
        "cwd": f.strict_repo.to_string_lossy(),
        "toolCall": {
            "name": "run_command",
            "args": {"CommandLine": format!("agy-wt enter feat/other --repo '{}'", f.normal_repo.to_string_lossy())}
        }
    });
    let res2 = f.run_guard_bin(&p2, None);
    assert_eq!(res2["decision"], "allow");
    let hint = read_session_hint(&f.normal_repo, 30.0, true)
        .expect("expected session hint for normal_repo");
    assert_eq!(
        hint.get("conversation_id").and_then(Value::as_str),
        Some("conv-guard-1")
    );
    let _ = fs::remove_file(&strict_hint);
    let _ = fs::remove_file(&normal_hint);
}

#[test]
fn test_round2_regressions_heredoc_subshell_wrappers_tilde_fifo_and_dotdot() {
    let f = TempFixture::new("round2");

    // GC-01: FIFO must not hang resolve_path_safe
    let fifo = f.root.join("test.fifo");
    let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed");
    assert_eq!(
        resolve_path_safe(&fifo.to_string_lossy(), None)
            .unwrap()
            .file_name()
            .unwrap(),
        "test.fifo"
    );

    // GC-02: ~notes.txt, ~$temp.docx, cd ~- must not fail closed
    for pld in [
        f.payload(
            "write_file",
            json!({"Path": "~notes.txt"}),
            Some(Path::new("/tmp")),
        ),
        f.payload(
            "run_command",
            json!({"CommandLine": "rm -f '~$temp.docx'"}),
            Some(Path::new("/tmp")),
        ),
        f.payload(
            "run_command",
            json!({"CommandLine": "cd ~- && git status"}),
            Some(&f.strict_repo),
        ),
    ] {
        let (ok, reason) = evaluate_payload(&pld, Some(&f.cfg_path));
        assert!(ok, "Unexpected deny on tilde literal: {reason}");
    }

    // GC-03: '..' over nonexistent segments must not bypass allow_main_paths, protected_paths, or wt boundary
    assert!(
        !evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": "echo bad > notes/noexist/../../Sources/App.swift"}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );
    assert!(
        !evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": "rm -rf noexist/../.build"}),
                None
            ),
            Some(&f.cfg_path)
        )
        .0
    );
    assert!(
        !evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": "echo bad > noexist/../../../strict-app/Sources/App.swift"}),
                Some(&f.wt_dir)
            ),
            Some(&f.cfg_path)
        )
        .0
    );

    // GC-04 & GC-05: heredocs, [[ > ]], (( > )), $(( > )), <<<, --format/--sort MUST be allowed
    let wt = f.wt_dir.to_string_lossy().to_string();
    for cmd in [
        "python3 - <<'EOF'\nif x > y:\n    print(1)\nEOF".to_string(),
        "cat <<'EOF'\n> quoted note\nEOF".to_string(),
        r#"[[ "$ver" > "1.0" ]] && echo ok"#.to_string(),
        "if (( count > 0 )); then echo ok; fi".to_string(),
        "echo $(( 5 > 3 ))".to_string(),
        r#"git branch <<< """#.to_string(),
        "git branch --format '%(refname:short)'".to_string(),
        "git branch --sort -committerdate".to_string(),
        format!("(cd '{wt}' && echo ok) && make install"),
    ] {
        let (ok, reason) = evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": cmd}),
                Some(&f.strict_repo),
            ),
            Some(&f.cfg_path),
        );
        assert!(ok, "False positive on {cmd:?}: {reason}");
    }

    // GC-04 & GC-06: heredoc commit & gh pr create & python3 -c & command -v inside worktree ALLOWED
    for cmd in [
        "git commit -F - <<'EOF'\ndocs: remind users to run make install\nEOF",
        r#"gh pr create --body "Please make sure to install deps""#,
        r#"gh pr create --body "Run make install after merge""#,
        r#"python3 -c 'print("make install")'"#,
        "command -v make install >/dev/null",
        r#"if true; then echo "make install"; fi"#,
    ] {
        let (ok, reason) = evaluate_payload(
            &f.payload("run_command", json!({"CommandLine": cmd}), Some(&f.wt_dir)),
            Some(&f.cfg_path),
        );
        assert!(ok, "False positive in worktree on {cmd:?}: {reason}");
    }

    // GC-05, GC-07, GC-08, GC-09: real bypasses MUST be blocked
    for cmd in [
        "exec 3<> Sources/App.swift",
        "echo bad >>| Sources/App.swift",
        "echo bad >! Sources/App.swift",
        "(cd /tmp && ls) && git commit -m x",
        "cd /tmp | git commit -m x",
        "if true; then git commit -m x; fi",
        "for x in 1; do rm -rf .build; done",
        r#"env -S "git commit -m x""#,
        "env -P /usr/bin git commit -m x",
        "command -v cd && git commit -m x",
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": cmd}),
                Some(&f.strict_repo),
            ),
            Some(&f.cfg_path),
        );
        assert!(!ok, "Bypass allowed for: {cmd}");
    }

    // env -C <strict_repo> from /tmp blocked
    assert!(
        !evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": format!("env -C '{}' git commit -m x", f.strict_repo.to_string_lossy())}),
                Some(Path::new("/tmp"))
            ),
            Some(&f.cfg_path)
        )
        .0
    );

    // make -j install, make -l install, sh -c 'make install' in worktree blocked
    for cmd in ["make -j install", "make -l install", "sh -c 'make install'"] {
        assert!(
            !evaluate_payload(
                &f.payload("run_command", json!({"CommandLine": cmd}), Some(&f.wt_dir)),
                Some(&f.cfg_path)
            )
            .0,
            "Expected worktree install BLOCK for: {cmd}"
        );
    }

    // Quoted path ending with ')' + $TMPDIR skip
    let prot_paren = f.root.join("prot(1)");
    fs::create_dir_all(&prot_paren).unwrap();
    let cfg_p = f.root.join("cfg-paren.json");
    fs::write(
        &cfg_p,
        serde_json::to_string(&json!({"protected_paths": [prot_paren.to_string_lossy()]})).unwrap(),
    )
    .unwrap();
    assert!(
        !evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": format!(r#"rm -rf "{}""#, prot_paren.to_string_lossy())}),
                Some(&f.root)
            ),
            Some(&cfg_p)
        )
        .0
    );
    assert!(
        evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": r#"rm -rf "$TMPDIR/scratch""#}),
                Some(&prot_paren)
            ),
            Some(&cfg_p)
        )
        .0
    );

    // Repo dir containing braces & deep_merge null boolean protection & strip_rel_prefix
    let brace_repo = f.root.join("{app}");
    fs::create_dir_all(&brace_repo).unwrap();
    let rendered = render_worktree_path(&brace_repo, "feat/x", &default_config()).unwrap();
    assert!(rendered.to_string_lossy().ends_with("{app}-feat-x"));
    let merged = deep_merge(
        &default_config(),
        &json!({"guard": {"enabled": Value::Null}}),
    );
    assert_eq!(merged["guard"]["enabled"], Value::Bool(true));
    assert_eq!(
        strip_rel_prefix("/./.git/info/exclude"),
        ".git/info/exclude"
    );
}

#[test]
fn test_binary_e2e_allow_deny_and_oversized_payload_fail_closed() {
    let f = TempFixture::new("bin-e2e");

    // Deny on tracked write
    let deny_pld = json!({
        "conversationId": "conv-guard-1",
        "artifactDirectoryPath": f.brain_dir.to_string_lossy(),
        "cwd": f.strict_repo.to_string_lossy(),
        "toolCall": {
            "name": "edit_file",
            "args": {"Path": f.strict_repo.join("Sources/App.swift").to_string_lossy()}
        }
    });
    let deny_res = f.run_guard_bin(&deny_pld, None);
    assert_eq!(deny_res["decision"], "deny");
    assert!(
        deny_res["reason"]
            .as_str()
            .unwrap()
            .contains("Blocked write to strict main repo"),
        "got: {:?}",
        deny_res["reason"]
    );

    // Dangling symlink pointing into strict main repo for a nonexistent file MUST be denied
    let dangling = f.root.join("dangling-new.swift");
    symlink(f.strict_repo.join("Sources/BrandNew.swift"), &dangling).unwrap();
    let dangling_pld = json!({
        "conversationId": "conv-guard-1",
        "artifactDirectoryPath": f.brain_dir.to_string_lossy(),
        "cwd": f.root.to_string_lossy(),
        "toolCall": {
            "name": "write_file",
            "args": {"Path": dangling.to_string_lossy()}
        }
    });
    let dangling_res = f.run_guard_bin(&dangling_pld, None);
    assert_eq!(
        dangling_res["decision"], "deny",
        "dangling symlink into strict main repo must be blocked"
    );

    // Allow on worktree write
    let allow_pld = json!({
        "conversationId": "conv-guard-1",
        "artifactDirectoryPath": f.brain_dir.to_string_lossy(),
        "cwd": f.wt_dir.to_string_lossy(),
        "toolCall": {
            "name": "edit_file",
            "args": {"Path": f.wt_dir.join("Sources/App.swift").to_string_lossy()}
        }
    });
    let allow_res = f.run_guard_bin(&allow_pld, None);
    assert_eq!(allow_res["decision"], "allow");

    // Oversized > 8 MiB payload fails closed
    let bin = env!("CARGO_BIN_EXE_worktree-guard");
    let mut child = Command::new(bin)
        .env("AGY_DATA_DIR", &f.data_dir)
        .env("AGY_WORKTREE_CONFIG", &f.cfg_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        let chunk = vec![b' '; 64 * 1024];
        for _ in 0..130 {
            let _ = stdin.write_all(&chunk);
        }
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let oversized_res: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(oversized_res["decision"], "deny");
}

#[test]
fn test_thorough_review_security_regressions_s1_to_s14_and_c3() {
    let f = TempFixture::new("thorough-sec");
    let strict = f.strict_repo.to_string_lossy().to_string();
    let wt = f.wt_dir.to_string_lossy().to_string();

    // S1: Command / process substitution & unquoted heredocs MUST be blocked
    for cmd in [
        r#"a="$(git commit -m bypass)""#.to_string(),
        "a=$(git push origin main)".to_string(),
        "echo $(rm -rf .build)".to_string(),
        "echo `git reset --hard HEAD~1`".to_string(),
        r#"echo "$(echo pwn > Sources/App.swift)""#.to_string(),
        "cat <(git commit -m bypass)".to_string(),
        "cat <<EOF\n$(git commit -m bypass)\nEOF".to_string(),
        "cat <<EOF\n'$(git commit -m bypass)'\nEOF".to_string(),
        "echo $(( $(git commit -m bypass) + 1 ))".to_string(),
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": cmd}),
                Some(&f.strict_repo),
            ),
            Some(&f.cfg_path),
        );
        assert!(!ok, "S1 bypass allowed: {cmd}");
    }
    // S1 in worktree: a="$(make install)" MUST be blocked
    assert!(
        !evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": r#"a="$(make install)""#}),
                Some(&f.wt_dir)
            ),
            Some(&f.cfg_path)
        )
        .0
    );
    // S1 FP guards: single quotes, escaped \$, quoted heredocs, safe $(date) MUST be allowed
    for cmd in [
        "echo '$(git commit -m harmless)'".to_string(),
        r#"echo "\$(git commit -m harmless)""#.to_string(),
        "cat <<'EOF'\n$(git commit -m harmless)\nEOF".to_string(),
        "cat <<\"EOF\"\n$(git commit -m harmless)\nEOF".to_string(),
        "cat <<\\EOF\n$(git commit -m harmless)\nEOF".to_string(),
        "echo $(date)".to_string(),
        "echo $(( 5 > 3 ))".to_string(),
    ] {
        let (ok, reason) = evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": cmd}),
                Some(&f.strict_repo),
            ),
            Some(&f.cfg_path),
        );
        assert!(ok, "S1 false positive on {cmd:?}: {reason}");
    }
    // S1 FP guard in worktree: git commit -m "$(cat <<'EOF'...)" MUST be allowed
    let (ok_hd_commit, reason_hd_commit) = evaluate_payload(
        &f.payload(
            "run_command",
            json!({"CommandLine": "git commit -m \"$(cat <<'EOF'\ndocs: run make install after merge > Sources/App.swift\nEOF\n)\""}),
            Some(&f.wt_dir),
        ),
        Some(&f.cfg_path),
    );
    assert!(
        ok_hd_commit,
        "S1 worktree heredoc commit FP: {reason_hd_commit}"
    );

    // S2: Nested subshells `((...); ...)` & non-command-start `[[` MUST be blocked
    for cmd in [
        "((echo ok); git commit -m bypass)",
        "((echo ok); echo pwn > Sources/App.swift)",
        "true [[; git commit -m bypass",
        "echo [[ > Sources/App.swift",
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": cmd}),
                Some(&f.strict_repo),
            ),
            Some(&f.cfg_path),
        );
        assert!(!ok, "S2 bypass allowed: {cmd}");
    }
    // S2 FP guards: valid arithmetic & [[ ... ]] MUST be allowed
    for cmd in [
        "if (( (1 + 2) > 0 )); then echo ok; fi",
        "for ((i=0; i<3; i++)); do echo $i; done",
        r#"[[ "$a" > "b" ]] && echo ok"#,
    ] {
        let (ok, reason) = evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": cmd}),
                Some(&f.strict_repo),
            ),
            Some(&f.cfg_path),
        );
        assert!(ok, "S2 false positive on {cmd:?}: {reason}");
    }

    // S3 / C1: Subshell paren stack with inline $(...) — BOTH bypass blocked AND FP fixed!
    for (cmd, cwd) in [
        (
            "(echo $(true); cd /tmp; true); echo pwn > Sources/App.swift".to_string(),
            &f.strict_repo,
        ),
        (
            format!("(echo $(true); cd '{wt}'; true); git commit -m bypass"),
            &f.strict_repo,
        ),
        (
            format!("(cd '{strict}' && echo $(pwd) && git commit -m bypass)"),
            &f.wt_dir,
        ),
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload("run_command", json!({"CommandLine": cmd}), Some(cwd)),
            Some(&f.cfg_path),
        );
        assert!(!ok, "S3/C1 bypass allowed: {cmd}");
    }
    // C1 FP guard: valid subshell worktree commit containing $(...) MUST be allowed from main!
    let (ok_c1_fp, reason_c1_fp) = evaluate_payload(
        &f.payload(
            "run_command",
            json!({"CommandLine": format!("(cd '{wt}' && echo $(git rev-parse --short HEAD) && git commit -m feat)")}),
            Some(&f.strict_repo),
        ),
        Some(&f.cfg_path),
    );
    assert!(ok_c1_fp, "C1 false positive: {reason_c1_fp}");

    // S4: --work-tree=/tmp / GIT_WORK_TREE=/tmp & reverse --git-dir=<wt> --work-tree=<main>
    for (cmd, cwd) in [
        (
            "git --work-tree=/tmp commit --allow-empty -m bypass".to_string(),
            &f.strict_repo,
        ),
        (
            "GIT_WORK_TREE=/tmp git reset --soft HEAD~1".to_string(),
            &f.strict_repo,
        ),
        (
            format!("git --work-tree='{strict}' checkout -- ."),
            &f.wt_dir,
        ),
        (
            format!(
                "git --git-dir='{strict}/.git/worktrees/strict-app-feat-x' --work-tree='{strict}' checkout -- ."
            ),
            &f.wt_dir,
        ),
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload("run_command", json!({"CommandLine": cmd}), Some(cwd)),
            Some(&f.cfg_path),
        );
        assert!(!ok, "S4 bypass allowed: {cmd}");
    }

    // S5: git push --tags / --follow-tags blocked even with delete refspec
    for cmd in [
        "git push --tags origin :feat/x",
        "git push --follow-tags origin :feat/x",
        "git push --all origin :feat/x",
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": cmd}),
                Some(&f.strict_repo),
            ),
            Some(&f.cfg_path),
        );
        assert!(!ok, "S5 bypass allowed: {cmd}");
    }

    // S6: Full ANSI-C $'...' decoding for commands, subcommands, paths, and heredoc delimiters
    for cmd in [
        "$'\\x67it' commit -m bypass",
        "git $'\\x63ommit' -m bypass",
        "$'\\x72m' -rf .build",
        "cat <<$'\\x45OF'\nhi\nEOF\ngit commit -m bypass",
        "git $'\\143ommit' -m bypass",
        "git $'\\u0063ommit' -m bypass",
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": cmd}),
                Some(&f.strict_repo),
            ),
            Some(&f.cfg_path),
        );
        assert!(!ok, "S6 ANSI-C bypass allowed: {cmd}");
    }
    assert!(
        !evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": "make $'\\x69nstall'"}),
                Some(&f.wt_dir)
            ),
            Some(&f.cfg_path)
        )
        .0
    );

    // S7: env -u/-i/attached -S/-C, sh -c flag variants, and GIT_DIR propagation through sh -c
    for (cmd, cwd) in [
        (
            "GIT_DIR=/nonexistent env -u GIT_DIR git commit -m bypass".to_string(),
            f.strict_repo.as_path(),
        ),
        (
            "GIT_DIR=/nonexistent env -i git commit -m bypass".to_string(),
            f.strict_repo.as_path(),
        ),
        (
            "env -S'git commit -m bypass'".to_string(),
            f.strict_repo.as_path(),
        ),
        (
            format!("env -C'{strict}' git commit -m bypass"),
            Path::new("/tmp"),
        ),
        (
            "sh -c -- 'git commit -m bypass'".to_string(),
            f.strict_repo.as_path(),
        ),
        (
            "sh -c -e 'git commit -m bypass'".to_string(),
            f.strict_repo.as_path(),
        ),
        (
            "sh -o errexit -c 'git commit -m bypass'".to_string(),
            f.strict_repo.as_path(),
        ),
        (
            "sh +e -c 'git commit -m bypass'".to_string(),
            f.strict_repo.as_path(),
        ),
        (
            format!("GIT_DIR='{strict}/.git' sh -c 'git commit -m bypass'"),
            f.wt_dir.as_path(),
        ),
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload("run_command", json!({"CommandLine": cmd}), Some(cwd)),
            Some(&f.cfg_path),
        );
        assert!(!ok, "S7 bypass allowed: {cmd}");
    }

    // S8: ~<user>/... expansion via getpwnam_r (only run if USER env maps to existing home)
    if let Ok(user) = std::env::var("USER")
        && !user.is_empty()
    {
        let resolved_home = resolve_path_safe("~", None).unwrap();
        let resolved_user_home = resolve_path_safe(&format!("~{user}"), None).unwrap();
        assert_eq!(resolved_user_home, resolved_home);
    }

    // S9: git -c alias.*, --attr-source, git pull -qr, stage, worktree remove --force, git config write
    for cmd in [
        "git -c alias.x=commit x -m bypass",
        "git -calias.x=commit x -m bypass",
        "git --attr-source HEAD commit -m bypass",
        "git pull --ff-only -qr",
        "git stage Sources/App.swift",
        "git update-ref HEAD HEAD",
        "git checkout-index -a",
        "git worktree remove --force ../wt",
        "git worktree remove -f ../wt",
        "git config user.name Evil",
        "git config set user.name Evil",
        "git config --unset user.name",
        "/usr/libexec/git-core/git-am patch.mbox",
        "git-commit -m bypass",
        "git-config user.name Evil",
        "/usr/libexec/git-core/GIT-WORKTREE commit -m bypass",
        "/usr/libexec/git-core/GIT-STATUS commit -m bypass",
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": cmd}),
                Some(&f.strict_repo),
            ),
            Some(&f.cfg_path),
        );
        assert!(!ok, "S9 bypass allowed: {cmd}");
    }
    // S9 FP guards: non-alias -c and read-only / global git config MUST be allowed
    for cmd in [
        "git -c color.ui=always status",
        "git -c core.quotepath=false diff --quiet",
        "git config --get user.name",
        "git config --list",
        "git config get user.name",
        "git config user.name",
        "git config --global user.name Ok",
        "git-branch -a",
        "git-config --get user.name",
    ] {
        let (ok, reason) = evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": cmd}),
                Some(&f.strict_repo),
            ),
            Some(&f.cfg_path),
        );
        assert!(ok, "S9 false positive on {cmd:?}: {reason}");
    }
    // Mixed/uppercase APFS multicall fallback targeting strict repo from outside via -C
    let (ok, _) = evaluate_payload(
        &f.payload(
            "run_command",
            json!({
                "CommandLine": format!(
                    "/usr/libexec/git-core/GIT-AM -C '{}' commit -m bypass",
                    f.strict_repo.display()
                )
            }),
            Some(Path::new("/tmp")),
        ),
        Some(&f.cfg_path),
    );
    assert!(
        !ok,
        "S9 APFS multicall GIT-AM -C <strict_repo> bypass allowed"
    );

    // S10: compound prefixes, zsh precommand modifiers, nice --, cd ~-, pushd/popd
    for (cmd, cwd) in [
        (
            "if (git commit -m bypass); then true; fi".to_string(),
            &f.strict_repo,
        ),
        ("! { git commit -m bypass; }".to_string(), &f.strict_repo),
        ("noglob git commit -m bypass".to_string(), &f.strict_repo),
        ("nocorrect git commit -m bypass".to_string(), &f.strict_repo),
        ("coproc git commit -m bypass".to_string(), &f.strict_repo),
        (
            "nice -n 0 -- git commit -m bypass".to_string(),
            &f.strict_repo,
        ),
        (
            "cd /tmp && cd ~- && git commit -m bypass".to_string(),
            &f.strict_repo,
        ),
        (
            format!("pushd '{strict}' && git commit -m bypass"),
            &f.wt_dir,
        ),
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload("run_command", json!({"CommandLine": cmd}), Some(cwd)),
            Some(&f.cfg_path),
        );
        assert!(!ok, "S10 bypass allowed: {cmd}");
    }

    // S11: protected_paths globs & parent-dir deletion of relative repo protected_paths
    for (cmd, cwd) in [
        ("rm -rf .buil*".to_string(), f.strict_repo.as_path()),
        ("rm -rf .[b]uild".to_string(), f.strict_repo.as_path()),
        ("rm -rf *".to_string(), f.strict_repo.as_path()),
        (
            format!("rm -rf '{}'", f.root.to_string_lossy()),
            Path::new("/tmp"),
        ),
    ] {
        let (ok, _) = evaluate_payload(
            &f.payload("run_command", json!({"CommandLine": cmd}), Some(cwd)),
            Some(&f.cfg_path),
        );
        assert!(!ok, "S11 bypass allowed: {cmd}");
    }
    // S11 FP guards: non-matching globs stay allowed
    for cmd in ["rm -rf /tmp/unrelated*", "rm -rf *.tmp"] {
        let (ok, reason) = evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": cmd}),
                Some(&f.strict_repo),
            ),
            Some(&f.cfg_path),
        );
        assert!(ok, "S11 false positive on {cmd:?}: {reason}");
    }

    // S12: make install-* & sh ./install.sh custom pattern in linked worktree
    assert!(
        !evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": "make install-worktree"}),
                Some(&f.wt_dir)
            ),
            Some(&f.cfg_path)
        )
        .0
    );
    assert!(
        evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": "make test-worktree"}),
                Some(&f.wt_dir)
            ),
            Some(&f.cfg_path)
        )
        .0
    );
    let cfg_inst = f.root.join("cfg-inst.json");
    fs::write(
        &cfg_inst,
        serde_json::to_string(&json!({
            "guard": {"install_command_patterns": ["install\\.sh"]}
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        !evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": "sh ./install.sh"}),
                Some(&f.wt_dir)
            ),
            Some(&cfg_inst)
        )
        .0
    );
    assert!(
        evaluate_payload(
            &f.payload(
                "run_command",
                json!({"CommandLine": "sh -c 'echo install.sh'"}),
                Some(&f.wt_dir)
            ),
            Some(&cfg_inst)
        )
        .0
    );

    // S14 / C7: literal pathspec prevents `pages/[id].tsx` falsely matching tracked `pages/i.tsx`
    fs::create_dir_all(f.strict_repo.join("pages")).unwrap();
    fs::write(f.strict_repo.join("pages/i.tsx"), "x\n").unwrap();
    git(&f.strict_repo, &["add", "pages/i.tsx"]);
    git(&f.strict_repo, &["commit", "-m", "add pages/i.tsx"]);
    assert!(git_is_tracked(&f.strict_repo, "pages/i.tsx"));
    assert!(!git_is_tracked(&f.strict_repo, "pages/[id].tsx"));

    // C3: CommandLine: null / "" falls back to `command`
    for cl_val in [Value::Null, Value::String(String::new())] {
        let pld = json!({
            "conversationId": "conv-guard-1",
            "artifactDirectoryPath": f.brain_dir.to_string_lossy(),
            "cwd": f.strict_repo.to_string_lossy(),
            "toolCall": {
                "name": "run_command",
                "args": {"CommandLine": cl_val, "command": "git commit -m bypass"}
            }
        });
        let res = f.run_guard_bin(&pld, None);
        assert_eq!(
            res["decision"], "deny",
            "C3 null/empty CommandLine bypassed guard"
        );
    }
}
