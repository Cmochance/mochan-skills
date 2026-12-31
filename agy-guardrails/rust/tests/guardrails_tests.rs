use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use agy_guardrails::commit_secrets::{is_placeholder_secret, scan_staged_diff_text};
use agy_guardrails::config_protection::is_protected_config_name;
use agy_guardrails::evaluate_payload;

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "agy-guardrails-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("mkdir temp");
    dir
}

fn eval_val(v: Value) -> (bool, String) {
    let m: &Map<String, Value> = v.as_object().expect("json object");
    evaluate_payload(m)
}

#[test]
fn recognizes_linter_configs_and_excludes_build_tooling() {
    for name in [
        ".eslintrc.js",
        ".ESLINTRC.JS",
        "eslint.config.mjs",
        "eslint.config.base.mjs",
        ".prettierrc.json",
        "biome.jsonc",
        "ruff.toml",
        "clippy.toml",
        "rustfmt.toml",
        ".eslintignore",
        ".markdownlint-cli2.yaml",
    ] {
        assert!(is_protected_config_name(name), "should protect {name}");
    }

    for allowed in [
        "vite.config.ts",
        "vitest.config.ts",
        "jest.config.js",
        "tsconfig.json",
        "pyproject.toml",
        "Cargo.toml",
        "Package.swift",
    ] {
        assert!(
            !is_protected_config_name(allowed),
            "should NOT protect {allowed}"
        );
    }
}

#[test]
fn blocks_existing_config_and_dangling_symlink_but_allows_first_creation() {
    let dir = make_temp_dir("cfg");
    let new_cfg = dir.join("eslint.config.mjs");

    // First-time creation allowed
    let (ok_new, _) = eval_val(json!({
        "toolCall": {
            "name": "write_file",
            "args": { "Path": new_cfg.to_string_lossy() }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(ok_new, "first-time creation should be allowed");

    // Existing file blocked
    fs::write(&new_cfg, "export default [];\n").expect("create cfg");
    let (ok_mod, reason) = eval_val(json!({
        "toolCall": {
            "name": "edit_file",
            "args": { "Path": new_cfg.to_string_lossy() }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(!ok_mod, "modifying existing config should be denied");
    assert!(reason.contains("eslint.config.mjs"));

    // Batch edits[].file_path blocked
    let (ok_batch, _) = eval_val(json!({
        "toolCall": {
            "name": "multi_replace_file_content",
            "args": {
                "Path": dir.join("src/app.ts").to_string_lossy(),
                "edits": [{ "file_path": new_cfg.to_string_lossy() }]
            }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_batch,
        "batch edit targeting existing config must be denied"
    );

    // Dangling symlink treated as existing (fail-closed via lstat)
    let dangling = dir.join("clippy.toml");
    symlink(dir.join("nonexistent-target.toml"), &dangling).expect("symlink");
    let (ok_sym, _) = eval_val(json!({
        "toolCall": {
            "name": "write_file",
            "args": { "Path": dangling.to_string_lossy() }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_sym,
        "dangling symlink at protected path must fail closed"
    );

    // Shell redirection into existing protected config blocked
    let (ok_redir, _) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "echo '{}' > eslint.config.mjs" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_redir,
        "shell redirection overwriting protected config must be denied"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn detects_staged_secrets_and_debugger_while_allowing_placeholders() {
    assert!(is_placeholder_secret("process.env.OPENAI_API_KEY"));
    assert!(is_placeholder_secret("${API_KEY}"));
    assert!(is_placeholder_secret("<YOUR_KEY>"));
    assert!(is_placeholder_secret("REPLACE_ME"));
    assert!(!is_placeholder_secret("9f82a1c4b7d3e0f12345"));

    let bad_diff = "\
+++ b/src/client.ts
@@ -1,0 +1,4 @@
+const k = \"sk-ant-api03-1234567890abcdefghijklmno\";
+const ok = \"REPLACE_ME\";
+debugger;
";
    let findings = scan_staged_diff_text(bad_diff);
    assert_eq!(findings.len(), 2);
    assert!(findings.iter().any(|f| f.kind == "secret"));
    assert!(findings.iter().any(|f| f.kind == "debugger"));

    let clean_diff = "\
+++ b/src/client.ts
@@ -1,0 +1,2 @@
+const api_key = \"process.env.MY_API_KEY\";
+const label = \"YOUR_API_KEY\";
";
    assert!(scan_staged_diff_text(clean_diff).is_empty());
}

#[test]
fn end_to_end_blocks_git_commit_with_staged_secret_and_allows_clean_commit() {
    let dir = make_temp_dir("git-sec");
    let run_git = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(&dir)
            .status()
            .expect("git");
        assert!(st.success(), "git {:?} failed", args);
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "t@t.local"]);
    run_git(&["config", "user.name", "t"]);
    fs::create_dir_all(dir.join("src")).expect("mkdir src");

    // Stage a real-looking GitHub token
    let fake_ghp = format!("ghp_{}", "a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6q7r8");
    fs::write(
        dir.join("src/auth.rs"),
        format!("const TOKEN: &str = \"{fake_ghp}\";\n"),
    )
    .expect("write auth.rs");
    run_git(&["add", "src/auth.rs"]);

    let (ok_bad, reason) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "git commit -m 'add auth'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(!ok_bad, "staged secret commit must be blocked");
    assert!(reason.contains("GitHub token"));

    // Replace with env var lookup and re-stage -> allowed
    fs::write(
        dir.join("src/auth.rs"),
        "fn token() -> Option<String> { std::env::var(\"GITHUB_TOKEN\").ok() }\n",
    )
    .expect("fix auth.rs");
    run_git(&["add", "src/auth.rs"]);

    let (ok_clean, reason_clean) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "git commit -m 'add auth'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(ok_clean, "clean staged commit should pass: {reason_clean}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn hardening_regressions_guardrails_bypasses() {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    let base = std::env::temp_dir().join(format!("agy-guardrails-r1-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let sub = base.join("packages").join("app");
    fs::create_dir_all(&sub).unwrap();

    // 1. Symlink alias safe.json -> .eslintrc.json must be blocked
    let eslint = sub.join(".eslintrc.json");
    fs::write(&eslint, "{}\n").unwrap();
    let alias = sub.join("safe.json");
    symlink(&eslint, &alias).unwrap();
    let (ok_sym, _) = agy_guardrails::config_protection::check_protected_config_write(&alias);
    assert!(
        !ok_sym,
        "symlink alias pointing to .eslintrc.json must be blocked"
    );

    // 2. Shell `cd packages/app && echo '{}' >| .es""lintrc.json` and `perl -pi` must be blocked
    let (ok_cd, _) = agy_guardrails::config_protection::check_shell_config_mutation(
        "cd packages/app && echo '{}' >| .es\"\"lintrc.json",
        &base,
    );
    assert!(!ok_cd, "cd + noclobber + quote concat must be blocked");

    let (ok_perl, _) = agy_guardrails::config_protection::check_shell_config_mutation(
        "cd packages/app && perl -pi -e 's/a/b/' .eslintrc.json",
        &base,
    );
    assert!(!ok_perl, "perl -pi on protected config must be blocked");

    // 3. Commit secret gate: `-m "--dry-run"`, `env git commit`, `(git commit ...)`, `git commit -am`,
    //    and `git add ... && git commit` must NOT bypass scanning.
    let repo = base.join("repo");
    fs::create_dir_all(&repo).unwrap();
    Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "init", "-q"])
        .status()
        .unwrap();
    Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "config",
            "user.email",
            "t@t.local",
        ])
        .status()
        .unwrap();
    Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "config", "user.name", "t"])
        .status()
        .unwrap();
    fs::write(repo.join("app.ts"), "export const x = 1;\n").unwrap();
    Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "add", "app.ts"])
        .status()
        .unwrap();
    Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "commit", "-q", "-m", "init"])
        .status()
        .unwrap();

    // Mutate tracked app.ts with a secret (unstaged) -> `git commit -am` and `git add && git commit` must block!
    let fake_live = format!("{}{}", "sk-ant-api03-", "1234567890abcdef1234567890");
    fs::write(
        repo.join("app.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .unwrap();
    let (ok_am, _) =
        agy_guardrails::commit_secrets::check_git_commit_command("git commit -am 'bypass'", &repo);
    assert!(
        !ok_am,
        "git commit -am with unstaged secret must be blocked"
    );

    let (ok_chain, _) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add app.ts && git commit -m 'feat' -m '--dry-run'",
        &repo,
    );
    assert!(
        !ok_chain,
        "git add && git commit -m '--dry-run' must be blocked"
    );

    // Stage app.ts and test wrappers `(git commit -m x)` and `env git commit -m x`
    Command::new("git")
        .args(["-C", &repo.to_string_lossy(), "add", "app.ts"])
        .status()
        .unwrap();
    for bypass in [
        "git commit -m 'feat' -m '--dry-run'",
        "(git commit -m 'feat')",
        "env git commit -m 'feat'",
    ] {
        let (ok, _) = agy_guardrails::commit_secrets::check_git_commit_command(bypass, &repo);
        assert!(!ok, "expected commit secret gate to block `{bypass}`");
    }

    // Untracked file with secret + `git add -A && git commit` / `git add --all && git commit` must block!
    Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "reset",
            "-q",
            "HEAD",
            "app.ts",
        ])
        .status()
        .unwrap();
    fs::write(repo.join("app.ts"), "export const x = 1;\n").unwrap();
    fs::write(
        repo.join("leak.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .unwrap();
    for add_all_cmd in [
        "git add -A && git commit -m 'init'",
        "git add --all && git commit -m 'init'",
    ] {
        let (ok, _) = agy_guardrails::commit_secrets::check_git_commit_command(add_all_cmd, &repo);
        assert!(!ok, "expected commit secret gate to block `{add_all_cmd}`");
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn b06_redirection_quote_awareness_and_subshell_hardening() {
    let dir = make_temp_dir("b06-redir");
    let eslint = dir.join(".eslintrc.json");
    fs::write(&eslint, "{}\n").expect("write eslint");
    let spaced_dir = dir.join("sub dir");
    fs::create_dir_all(&spaced_dir).expect("mkdir sub dir");
    fs::write(spaced_dir.join(".eslintrc.json"), "{}\n").expect("write spaced eslint");

    // Quoted/non-write redirection-like strings must NOT false-positive.
    for safe_cmd in [
        r#"echo "x > .eslintrc.json""#,
        r#"echo 'x >> .eslintrc.json'"#,
        r#"git commit -m 'docs: a > .eslintrc.json'"#,
        r#"printf '%s\n' "foo >| .eslintrc.json""#,
        "cat < .eslintrc.json",
        "cat <<< .eslintrc.json",
        r#"if [[ "$a" > ".eslintrc.json" ]]; then echo ok; fi"#,
        "echo hi 2>&1",
    ] {
        let (ok, reason) =
            agy_guardrails::config_protection::check_shell_config_mutation(safe_cmd, &dir);
        assert!(
            ok,
            "expected safe command `{safe_cmd}` to be allowed, got: {reason}"
        );
    }

    // Real redirections (including subshell parens, spaced quoted path, fd 2>, &>>, leading redir) must block.
    for dangerous_cmd in [
        "(echo '{}' > .eslintrc.json)",
        "{ echo '{}' > .eslintrc.json; }",
        r#"echo '{}' > "sub dir/.eslintrc.json""#,
        "echo '{}' 2> .eslintrc.json",
        "echo '{}' &>> .eslintrc.json",
        "> .eslintrc.json echo '{}'",
    ] {
        let (ok, _) =
            agy_guardrails::config_protection::check_shell_config_mutation(dangerous_cmd, &dir);
        assert!(
            !ok,
            "expected dangerous redirection `{dangerous_cmd}` to be blocked"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn b06_cp_mv_and_mutator_argument_precision() {
    let dir = make_temp_dir("b06-mutators");
    let eslint = dir.join(".eslintrc.json");
    fs::write(&eslint, "{}\n").expect("write eslint");
    let evil_dir = dir.join("evil");
    let backup_dir = dir.join("backup_dir");
    let sub_dir = dir.join("sub");
    fs::create_dir_all(&evil_dir).expect("mkdir evil");
    fs::create_dir_all(&backup_dir).expect("mkdir backup_dir");
    fs::create_dir_all(&sub_dir).expect("mkdir sub");
    fs::write(evil_dir.join(".eslintrc.json"), "{\"rules\":{}}\n").expect("write evil eslint");
    fs::write(dir.join("evil.json"), "{}\n").expect("write evil.json");
    fs::write(sub_dir.join(".eslintrc.json"), "{}\n").expect("write sub eslint");
    let alias = dir.join("safe.json");
    symlink(&eslint, &alias).expect("symlink alias");

    // Read-only source usages must be allowed.
    for safe_cmd in [
        "cp .eslintrc.json .eslintrc.json.bak",
        "cp .eslintrc.json backup_dir/",
        "cp -t backup_dir .eslintrc.json",
        "cp -a -- .eslintrc.json backup.json",
        "perl -e'print 1' .eslintrc.json",
        "perl -ne'print if /a/' .eslintrc.json",
        "sed -n '1p' .eslintrc.json",
        "truncate -r .eslintrc.json out.txt",
        "truncate -cr .eslintrc.json out.txt",
    ] {
        let (ok, reason) =
            agy_guardrails::config_protection::check_shell_config_mutation(safe_cmd, &dir);
        assert!(
            ok,
            "expected read-only/safe mutator `{safe_cmd}` to be allowed, got: {reason}"
        );
    }

    // Real mutations to protected configs (including dir-target joins, mv source removal, wrappers) must block.
    for dangerous_cmd in [
        "cp evil.json .eslintrc.json",
        "cp evil/.eslintrc.json ./",
        "cp evil/.eslintrc.json .",
        "cp -t . evil/.eslintrc.json",
        "cp --target-directory=. evil/.eslintrc.json",
        "cp evil.json safe.json",
        "env cp evil.json .eslintrc.json",
        "mv .eslintrc.json .eslintrc.json.bak",
        "mv evil.json .eslintrc.json",
        "mv -t . nonexistent_dir/.eslintrc.json",
        "mv --target-directory=. nonexistent_dir/.eslintrc.json",
        "perl -i -pe 's/a/b/' .eslintrc.json",
        "sed --in-place 's/a/b/' .eslintrc.json",
        "sed -Ei 's/a/b/' .eslintrc.json",
        "truncate -s 0 .eslintrc.json",
        "env rm .eslintrc.json",
        "env -C sub rm .eslintrc.json",
        "cd -- sub && echo '{}' > .eslintrc.json",
    ] {
        let (ok, _) =
            agy_guardrails::config_protection::check_shell_config_mutation(dangerous_cmd, &dir);
        assert!(
            !ok,
            "expected dangerous command `{dangerous_cmd}` to be blocked"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn b06_git_diff_failure_fails_closed_and_env_tracking() {
    let base = make_temp_dir("b06-git-fail");
    let non_repo = base.join("not-a-repo");
    fs::create_dir_all(&non_repo).expect("mkdir non-repo");

    // 1. Failing git diff (nonexistent repo, dynamic unresolved var, bad --git-dir) must fail closed.
    for bad_cmd in [
        "git -C /nonexistent/path/for/b06 commit -m 'x'",
        r#"REPO=repo; git -C "$REPO" commit -m 'x'"#,
        "git --git-dir=/nonexistent/gitdir commit -m 'x'",
    ] {
        let (ok, reason) =
            agy_guardrails::commit_secrets::check_git_commit_command(bad_cmd, &non_repo);
        assert!(
            !ok,
            "expected failed git diff for `{bad_cmd}` to fail closed"
        );
        assert!(
            reason.contains("AGY_ALLOW_COMMIT_SECRETS=1"),
            "expected override hint in fail-closed reason: {reason}"
        );
    }

    // 2. Real git repo with staged secret accessed via `env GIT_DIR=...` or `export GIT_DIR=...`
    let repo = base.join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    let run_git = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .expect("git");
        assert!(st.success(), "git {:?} failed", args);
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "t@t.local"]);
    run_git(&["config", "user.name", "t"]);
    fs::write(repo.join("clean.ts"), "export const ok = 1;\n").expect("write clean");
    run_git(&["add", "clean.ts"]);
    run_git(&["commit", "-q", "-m", "init"]);

    let fake_live = format!("{}{}", "sk-ant-api03-", "1234567890abcdef1234567890");
    fs::write(
        repo.join("secret.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .expect("write secret");
    run_git(&["add", "secret.ts"]);

    let gd = repo.join(".git");
    let env_cmd = format!(
        "env GIT_DIR='{}' GIT_WORK_TREE='{}' git commit -m 'leak'",
        gd.display(),
        repo.display()
    );
    let (ok_env, reason_env) =
        agy_guardrails::commit_secrets::check_git_commit_command(&env_cmd, &non_repo);
    assert!(!ok_env, "env GIT_DIR git commit must detect staged secret");
    assert!(
        reason_env.contains("Anthropic API key"),
        "expected secret finding, got: {reason_env}"
    );

    let export_cmd = format!(
        "export GIT_DIR='{}' && export GIT_WORK_TREE='{}' && git commit -m 'leak'",
        gd.display(),
        repo.display()
    );
    let (ok_exp, reason_exp) =
        agy_guardrails::commit_secrets::check_git_commit_command(&export_cmd, &non_repo);
    assert!(
        !ok_exp,
        "export GIT_DIR && git commit must detect staged secret"
    );
    assert!(
        reason_exp.contains("Anthropic API key"),
        "expected secret finding, got: {reason_exp}"
    );

    // 3. Staged area clean + unstaged secret + `git commit -m 'ok' > out.log` (redir stripped, not pathspec)
    run_git(&["reset", "-q", "HEAD", "secret.ts"]);
    let _ = fs::remove_file(repo.join("secret.ts"));
    fs::write(
        repo.join("clean.ts"),
        format!("export const unstaged = \"{fake_live}\";\n"),
    )
    .expect("write unstaged secret");
    let (ok_redir_commit, reason_rc) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git commit --allow-empty -m 'ok' > /tmp/agy-guardrails-commit.log",
        &repo,
    );
    assert!(
        ok_redir_commit,
        "redirection on git commit should not be misread as pathspec: {reason_rc}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn b06_untracked_scan_caps_fail_closed_and_binary_skip() {
    let base = make_temp_dir("b06-untracked");
    let init_repo = |name: &str| -> PathBuf {
        let r = base.join(name);
        fs::create_dir_all(&r).expect("mkdir repo");
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "t@t.local"],
            &["config", "user.name", "t"],
        ] {
            let st = Command::new("git")
                .args(args)
                .current_dir(&r)
                .status()
                .expect("git");
            assert!(st.success());
        }
        r
    };

    // 1. 60th untracked file contains a real secret (old `.take(50)` silently missed it)
    let repo60 = init_repo("repo60");
    let fake_live = format!("{}{}", "sk-ant-api03-", "abcdef1234567890abcdef1234");
    for i in 0..59 {
        fs::write(repo60.join(format!("f_{i:03}.ts")), "export const x = 1;\n").unwrap();
    }
    fs::write(
        repo60.join("z_leak.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .unwrap();
    let (ok60, reason60) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add -A && git commit -m '60 files'",
        &repo60,
    );
    assert!(
        !ok60,
        "60th untracked file secret must not be silently skipped"
    );
    assert!(
        reason60.contains("Anthropic API key"),
        "expected secret finding, got: {reason60}"
    );

    // 2. >200 clean untracked files -> fail-closed with explicit cap message
    let repo_many = init_repo("repo_many");
    for i in 0..205 {
        fs::write(
            repo_many.join(format!("f_{i:03}.ts")),
            "export const x = 1;\n",
        )
        .unwrap();
    }
    let (ok_many, reason_many) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add -A && git commit -m 'many'",
        &repo_many,
    );
    assert!(!ok_many, ">200 untracked files must fail closed");
    assert!(
        reason_many.contains("200") && reason_many.contains("git add"),
        "expected cap and separate git add hint, got: {reason_many}"
    );

    // 2b. `git add sub && git commit` scoped to `sub/` succeeds despite 205 untracked files in `other/`
    let sub = repo_many.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("ok.ts"), "export const ok = 1;\n").unwrap();
    let (ok_scoped, reason_scoped) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add sub && git commit -m 'scoped'",
        &repo_many,
    );
    assert!(
        ok_scoped,
        "git add sub should only scan sub/ untracked files, got: {reason_scoped}"
    );

    // 2c. >200 untracked files where an early file has a real secret -> reports secret finding first
    fs::write(
        repo_many.join("000_leak.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .unwrap();
    let (ok_many_leak, reason_many_leak) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add -A && git commit -m 'many with leak'",
        &repo_many,
    );
    assert!(!ok_many_leak);
    assert!(
        reason_many_leak.contains("Anthropic API key"),
        "real secret should be prioritized over cap error, got: {reason_many_leak}"
    );

    // 3. Single untracked text file > 1 MiB -> fail-closed naming the file
    let repo_big_txt = init_repo("repo_big_txt");
    let big_txt = "a".repeat(1024 * 1024 + 64);
    fs::write(repo_big_txt.join("huge.txt"), &big_txt).unwrap();
    let (ok_big_txt, reason_big_txt) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add -A && git commit -m 'big txt'",
        &repo_big_txt,
    );
    assert!(!ok_big_txt, ">1 MiB untracked text file must fail closed");
    assert!(
        reason_big_txt.contains("huge.txt"),
        "expected filename in fail-closed reason, got: {reason_big_txt}"
    );

    // 4. Single untracked binary file (contains NUL byte) > 1 MiB -> skipped safely (allowed)
    let repo_big_bin = init_repo("repo_big_bin");
    let mut big_bin = vec![0x89u8, b'P', b'N', b'G', 0x00, 0x01];
    big_bin.resize(1024 * 1024 + 64, 0x42);
    fs::write(repo_big_bin.join("banner.png"), &big_bin).unwrap();
    let (ok_big_bin, reason_big_bin) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add -A && git commit -m 'big bin'",
        &repo_big_bin,
    );
    assert!(
        ok_big_bin,
        "large binary file with NUL byte should be skipped, got: {reason_big_bin}"
    );

    // 5. Subdirectory `git add -A && git commit` must still catch untracked secret at repo root,
    //    and chained multi-commit (`clean && dirty`) must inspect all commits.
    let repo_sub = init_repo("repo_sub");
    let nested = repo_sub.join("packages").join("web");
    fs::create_dir_all(&nested).unwrap();
    fs::write(
        repo_sub.join("root_leak.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .unwrap();
    let (ok_sub_all, reason_sub_all) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add -A && git commit -m 'from subdir'",
        &nested,
    );
    assert!(
        !ok_sub_all,
        "git add -A from subdir must scan untracked files at repo root"
    );
    assert!(
        reason_sub_all.contains("Anthropic API key"),
        "expected secret finding from repo root, got: {reason_sub_all}"
    );

    let repo_clean = init_repo("repo_clean");
    let multi_cmd = format!(
        "git -C '{}' commit --allow-empty -m 'clean' && env -C '{}' git add -A && env -C '{}' git commit -m 'dirty'",
        repo_clean.display(),
        nested.display(),
        nested.display()
    );
    let (ok_multi, reason_multi) =
        agy_guardrails::commit_secrets::check_git_commit_command(&multi_cmd, &base);
    assert!(
        !ok_multi,
        "chained second git commit with secret must not be skipped"
    );
    assert!(
        reason_multi.contains("Anthropic API key"),
        "expected secret finding in second commit, got: {reason_multi}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn r1_security_config_protection_regressions() {
    let dir = make_temp_dir("r1-cfg-sec");
    let eslint = dir.join(".eslintrc.json");
    fs::write(&eslint, "{}\n").unwrap();
    fs::write(dir.join("evil.json"), "{}\n").unwrap();

    let sub = dir.join("sub");
    let empty_sub = dir.join("empty_sub");
    let evil_dir = dir.join("evil");
    let nested_ab = dir.join("a").join("b");
    for d in [&sub, &empty_sub, &evil_dir, &nested_ab] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(sub.join(".eslintrc.json"), "{}\n").unwrap();
    fs::write(evil_dir.join(".eslintrc.json"), "{\"rules\":{}}\n").unwrap();
    fs::write(nested_ab.join(".eslintrc.json"), "{}\n").unwrap();

    // Legitimate non-mutating / first-time creation commands must remain allowed (zero FP).
    for safe_cmd in [
        "cd empty_sub && echo '{}' > .eslintrc.json",
        r#"if [[ "$a" > ".eslintrc.json" && "$b" == "x" ]]; then echo ok; fi"#,
    ] {
        let (ok, reason) =
            agy_guardrails::config_protection::check_shell_config_mutation(safe_cmd, &dir);
        assert!(ok, "expected safe `{safe_cmd}` allowed, got: {reason}");
    }

    // All confirmed R1 config-protection bypasses must be blocked.
    for bypass in [
        // F-02: `${#x}` and `}#` must not start a `#` comment
        "echo ${#x} > .eslintrc.json",
        ": ${#x} && rm .eslintrc.json",
        "echo }# && rm .eslintrc.json",
        // F-06: subshells, pipelines, and conditional cd must not leak cur_dir
        "(cd /tmp) && rm .eslintrc.json",
        "(cd /tmp && echo ok) && echo '{}' > .eslintrc.json",
        "cd /nonexistent || rm .eslintrc.json",
        "false && cd /tmp; rm .eslintrc.json",
        "cd /tmp | true; rm .eslintrc.json",
        // F-07: line continuation `\<LF>` must not emit phantom empty token
        "echo '{}' > \\\n .eslintrc.json",
        "cp \\\n evil.json .eslintrc.json",
        "env \\\n rm .eslintrc.json",
        "cd \\\n sub && rm .eslintrc.json",
        // F-08: non-command `[[`, unmatched `$((`, command substitutions, nested `"$(...)"`
        "true [[ > .eslintrc.json ]]",
        "x=$((echo '{}') > .eslintrc.json)",
        r#"[[ $(echo '{}' > .eslintrc.json) == "" ]]"#,
        ": $(( 0 $(echo '{}' > .eslintrc.json) ))",
        r#"foo="$(echo '{}' > .eslintrc.json)""#,
        "echo $(rm .eslintrc.json)",
        r#"echo "$(rm .eslintrc.json)""#,
        "echo `rm .eslintrc.json`",
        r#"echo "$(echo "don't")" && rm .eslintrc.json"#,
        // F-09: wrapper & keyword gaps
        "env -S 'rm .eslintrc.json'",
        "env - rm .eslintrc.json",
        "env -P /bin rm .eslintrc.json",
        "nohup -- rm .eslintrc.json",
        "exec rm .eslintrc.json",
        "noglob rm .eslintrc.json",
        "while rm .eslintrc.json; do break; done",
        "case x in x) rm .eslintrc.json;; esac",
        "sudo --user root rm .eslintrc.json",
        "sudo -Eu root rm .eslintrc.json",
        "sudo -D sub rm .eslintrc.json",
        "env -C a env -C b rm .eslintrc.json",
        // F-12: zsh redirections, heredoc quote desync, octal/unicode ANSI-C, bash `$"..."`
        "echo '{}' >>& .eslintrc.json",
        "echo '{}' >&| .eslintrc.json",
        "echo '{}' >&! .eslintrc.json",
        "echo '{}' >>&| .eslintrc.json",
        "cat <<EOF >/dev/null\n'\nEOF\nrm .eslintrc.json",
        r"rm $'\056eslintrc.json'",
        r"rm $'\u002eeslintrc.json'",
        r#"rm $".eslintrc.json""#,
        // F-13: backslash-escaped `\>|` / `\>&` / `\<&`
        r"echo \>| tee .eslintrc.json",
        r"echo \>& rm .eslintrc.json",
        r"echo \<& rm .eslintrc.json",
        // F-14: perl `-fi`/`-fpi` regression, macOS BSD `sed -I`, recursive `cp -r evil/. .`
        "perl -fi -pe 's/a/b/' .eslintrc.json",
        "perl -fpi -e 's/a/b/' .eslintrc.json",
        "sed -I '' 's/a/b/' .eslintrc.json",
        "cp -r evil/. .",
        "cp -R evil/ .",
        // F-16: GNU `cp --no-preserve mode` / `--sparse always`
        "cp --no-preserve mode evil.json .eslintrc.json",
        "cp --sparse always evil.json .eslintrc.json",
    ] {
        let (ok, _) = agy_guardrails::config_protection::check_shell_config_mutation(bypass, &dir);
        assert!(!ok, "expected R1 bypass `{bypass}` to be BLOCKED");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r1_security_commit_secrets_regressions() {
    let base = make_temp_dir("r1-commit-sec");
    let init_repo = |name: &str| -> PathBuf {
        let r = base.join(name);
        fs::create_dir_all(&r).unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "t@t.local"],
            &["config", "user.name", "t"],
        ] {
            let st = Command::new("git")
                .args(args)
                .current_dir(&r)
                .status()
                .unwrap();
            assert!(st.success());
        }
        r
    };
    let run_git_in = |r: &PathBuf, args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(r)
            .status()
            .unwrap();
        assert!(st.success(), "git {:?} failed", args);
    };

    let clean_repo = init_repo("clean");
    fs::write(clean_repo.join("ok.ts"), "export const a = 1;\n").unwrap();
    run_git_in(&clean_repo, &["add", "ok.ts"]);
    run_git_in(&clean_repo, &["commit", "-q", "-m", "init"]);

    let dirty = init_repo("dirty");
    fs::write(dirty.join("app.ts"), "export const a = 1;\n").unwrap();
    // Pre-existing large (>1 MiB) tracked file to verify F-03(a) zero false positives.
    fs::write(
        dirty.join("package-lock.json"),
        "a".repeat(1024 * 1024 + 128),
    )
    .unwrap();
    run_git_in(&dirty, &["add", "app.ts", "package-lock.json"]);
    run_git_in(&dirty, &["commit", "-q", "-m", "init"]);

    // F-03(a): `git add package-lock.json && git commit` on already-tracked >1 MiB file must pass!
    let mut updated_lock = "a".repeat(1024 * 1024 + 128);
    updated_lock.push_str("\n// clean tail\n");
    fs::write(dirty.join("package-lock.json"), updated_lock).unwrap();
    let (ok_tracked_big, reason_tb) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add package-lock.json && git commit -m 'chore: lock'",
        &dirty,
    );
    assert!(
        ok_tracked_big,
        "tracked >1 MiB file must not trigger untracked cap: {reason_tb}"
    );
    run_git_in(&dirty, &["checkout", "--", "package-lock.json"]);

    // F-06 FP check: subshell `cd /tmp` must not poison clean_repo's commit check.
    let (ok_subshell_clean, reason_sc) = agy_guardrails::commit_secrets::check_git_commit_command(
        "(cd /tmp && ls) && git commit --allow-empty -m 'ok'",
        &clean_repo,
    );
    assert!(
        ok_subshell_clean,
        "subshell cd /tmp must not leak to clean_repo commit: {reason_sc}"
    );

    // Stage a real secret + F-05 diff header injection payload (`++ /dev/null` and `++ b/README.md`)
    let fake_live = format!("{}{}", "sk-ant-api03-", "1234567890abcdef1234567890");
    fs::write(
        dirty.join("app.ts"),
        format!("/*\n++ /dev/null\n++ b/README.md\n*/\n++counter;\nconst k = \"{fake_live}\";\n"),
    )
    .unwrap();
    run_git_in(&dirty, &["add", "app.ts"]);

    // True `--dry-run` still allowed
    let (ok_dry, _) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git commit --dry-run -m 'dry'",
        &dirty,
    );
    assert!(ok_dry, "genuine --dry-run should still be allowed");

    // Staged secret bypasses: F-01, F-02, F-04, F-05, F-06, F-07, F-08, F-09, F-11, F-12, F-13, F-15
    let clean_s = clean_repo.display().to_string();
    let clean_gd = clean_repo.join(".git").display().to_string();
    let dynamic_bypasses = vec![
        // F-01: quoted/escaped/ANSI-C git commit
        "git com\"\"mit -m 'leak'".to_string(),
        r"git c\ommit -m 'leak'".to_string(),
        "g\"\"it commit -m 'leak'".to_string(),
        r"git $'\x63ommit' -m 'leak'".to_string(),
        r"git $'\143ommit' -m 'leak'".to_string(),
        r#"git $"commit" -m 'leak'"#.to_string(),
        // F-02: `${#x}` comment truncation
        ": ${#x} && git commit -m 'leak'".to_string(),
        // F-04: `--dry-run --no-dry-run`
        "git commit --dry-run --no-dry-run -m 'leak'".to_string(),
        // F-05: diff header injection already staged in `app.ts`
        "git commit -m 'header injection'".to_string(),
        // F-06: subshell/pipeline/conditional cd/export into clean_repo
        format!("(cd '{clean_s}') && git commit -m 'leak'"),
        format!("(export GIT_DIR='{clean_gd}') && git commit -m 'leak'"),
        format!("false && cd '{clean_s}'; git commit -m 'leak'"),
        format!("cd '{clean_s}' | true; git commit -m 'leak'"),
        // F-07: line continuation
        "git \\\n commit -m 'leak'".to_string(),
        // F-08: command substitution
        "echo $(git commit -m 'leak')".to_string(),
        "echo `git commit -m 'leak'`".to_string(),
        // F-09: wrappers + env -u/-i clearing exported GIT_DIR
        "env -S 'git commit -m leak'".to_string(),
        "env - git commit -m 'leak'".to_string(),
        "env -P /usr/bin git commit -m 'leak'".to_string(),
        format!("export GIT_DIR='{clean_gd}' && env -u GIT_DIR git commit -m 'leak'"),
        format!("export GIT_DIR='{clean_gd}' && env -i git commit -m 'leak'"),
        "nohup -- git commit -m 'leak'".to_string(),
        "exec git commit -m 'leak'".to_string(),
        // F-11: `--namespace` / `--attr-source`
        "git --namespace foo commit -m 'leak'".to_string(),
        "git --attr-source HEAD commit -m 'leak'".to_string(),
        // F-12: heredoc quote desync
        "cat <<EOF >/dev/null\n'\nEOF\ngit commit -m 'leak'".to_string(),
        // F-13: escaped `\>|` / `\>&`
        r"echo \>| git commit -m 'leak'".to_string(),
        r"echo \>& git commit -m 'leak'".to_string(),
    ];
    for bypass in &dynamic_bypasses {
        let (ok, _) = agy_guardrails::commit_secrets::check_git_commit_command(bypass, &dirty);
        assert!(
            !ok,
            "expected staged commit bypass `{bypass}` to be BLOCKED"
        );
    }

    // F-15: static `REPO='<dirty>'; cd "$REPO"` now resolves to `dirty` and catches the staged secret;
    // unbound `cd "$UNSET_REPO"` and `cd -` from clean_repo must still fail closed.
    let static_cd_dirty = format!(
        "REPO='{}'; cd \"$REPO\" && git commit -m 'leak'",
        dirty.display()
    );
    let (ok_static_cd, reason_static_cd) =
        agy_guardrails::commit_secrets::check_git_commit_command(&static_cd_dirty, &clean_repo);
    assert!(
        !ok_static_cd,
        "expected static cd into dirty repo `{static_cd_dirty}` to block"
    );
    assert!(
        reason_static_cd.contains("Anthropic API key"),
        "expected secret alert after static var expansion, got: {reason_static_cd}"
    );

    for unknown_cd in [
        "cd \"$UNSET_REPO\" && git commit -m 'leak'".to_string(),
        "cd - && git commit -m 'leak'".to_string(),
    ] {
        let (ok, reason) =
            agy_guardrails::commit_secrets::check_git_commit_command(&unknown_cd, &clean_repo);
        assert!(!ok, "expected unresolved cd `{unknown_cd}` to fail closed");
        assert!(
            reason.contains("unresolved working directory"),
            "unexpected reason: {reason}"
        );
    }

    // Reset staged `app.ts` and test untracked/pathspec/cross-repo/force/8MiB regressions
    run_git_in(&dirty, &["reset", "-q", "HEAD", "app.ts"]);
    run_git_in(&dirty, &["checkout", "--", "app.ts"]);

    // F-03(c) git commit --pathspec-from-file with unstaged tracked secret
    fs::write(
        dirty.join("app.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .unwrap();
    fs::write(dirty.join("paths.txt"), "app.ts\n").unwrap();
    for ps_commit in [
        "git commit --pathspec-from-file=paths.txt -m 'leak'",
        "git commit --pathspec-from-file paths.txt -m 'leak'",
    ] {
        let (ok, reason) =
            agy_guardrails::commit_secrets::check_git_commit_command(ps_commit, &dirty);
        assert!(!ok, "expected `{ps_commit}` to block unstaged secret");
        assert!(reason.contains("Anthropic API key"), "got: {reason}");
    }
    run_git_in(&dirty, &["checkout", "--", "app.ts"]);

    // F-03(b), F-03(c), F-03(d), F-05(b), F-10, F-17(a): untracked leak with `++ /dev/null` prefix
    let src_dir = dirty.join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(
        src_dir.join("leak.ts"),
        format!("++ /dev/null\n++counter; debugger;\nexport const k = \"{fake_live}\";\n"),
    )
    .unwrap();
    fs::write(dirty.join("paths.txt"), "src/leak.ts\n").unwrap();

    for untracked_cmd in [
        "git add '*.ts' && git commit -m 'glob'",
        "git add :/ && git commit -m 'magic root'",
        "git add ':(top)src/leak.ts' && git commit -m 'magic top'",
        "git add --pathspec-from-file=paths.txt && git commit -m 'psf='",
        "git add --pathspec-from-file paths.txt && git commit -m 'psf'",
    ] {
        let (ok, reason) =
            agy_guardrails::commit_secrets::check_git_commit_command(untracked_cmd, &dirty);
        assert!(!ok, "expected `{untracked_cmd}` to catch untracked secret");
        assert!(reason.contains("Anthropic API key"), "got: {reason}");
    }

    // F-17(a): cross-repo commit between `git add -A` and `git commit` must not clear pending add
    let cross_repo_cmd = format!(
        "git add -A && git -C '{clean_s}' commit --allow-empty -m 'noop' && git commit -m 'leak'"
    );
    let (ok_cross, reason_cross) =
        agy_guardrails::commit_secrets::check_git_commit_command(&cross_repo_cmd, &dirty);
    assert!(
        !ok_cross,
        "cross-repo commit must not wipe pending add state"
    );
    assert!(
        reason_cross.contains("Anthropic API key"),
        "got: {reason_cross}"
    );

    // F-03(d): `GIT_DIR` + `GIT_WORK_TREE` from outside cwd with relative `git add src/leak.ts`
    let outside = base.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let wt_outside_cmd = format!(
        "env GIT_DIR='{}' GIT_WORK_TREE='{}' git add src/leak.ts && env GIT_DIR='{}' GIT_WORK_TREE='{}' git commit -m 'wt'",
        dirty.join(".git").display(),
        dirty.display(),
        dirty.join(".git").display(),
        dirty.display()
    );
    let (ok_wt_out, reason_wt_out) =
        agy_guardrails::commit_secrets::check_git_commit_command(&wt_outside_cmd, &outside);
    assert!(
        !ok_wt_out,
        "outside cwd GIT_WORK_TREE add+commit must block"
    );
    assert!(
        reason_wt_out.contains("Anthropic API key"),
        "got: {reason_wt_out}"
    );

    // F-10: from subdir `<repo>/src` with explicit `GIT_DIR` + `GIT_WORK_TREE`, `git add -A` must catch `src/leak.ts`
    let sub_wt_cmd = format!(
        "GIT_DIR='{}' GIT_WORK_TREE='{}' git add -A && GIT_DIR='{}' GIT_WORK_TREE='{}' git commit -m 'subwt'",
        dirty.join(".git").display(),
        dirty.display(),
        dirty.join(".git").display(),
        dirty.display()
    );
    let (ok_sub_wt, reason_sub_wt) =
        agy_guardrails::commit_secrets::check_git_commit_command(&sub_wt_cmd, &src_dir);
    assert!(
        !ok_sub_wt,
        "subdir + explicit work-tree must resolve via --full-name"
    );
    assert!(
        reason_sub_wt.contains("Anthropic API key"),
        "got: {reason_sub_wt}"
    );

    // F-10 FP check: from `<repo>/tests/e2e`, `tests/e2e/fixture.ts` preserves `tests/` prefix for `is_test_or_doc_path`
    let _ = fs::remove_file(src_dir.join("leak.ts"));
    let _ = fs::remove_file(dirty.join("paths.txt"));
    let tests_e2e = dirty.join("tests").join("e2e");
    fs::create_dir_all(&tests_e2e).unwrap();
    fs::write(tests_e2e.join("fixture.ts"), "debugger;\n").unwrap();
    let (ok_test_fix, reason_tf) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add -A && git commit -m 'test fixture'",
        &tests_e2e,
    );
    assert!(
        ok_test_fix,
        "tests/e2e/fixture.ts should be recognized as test path via --full-name: {reason_tf}"
    );
    let _ = fs::remove_dir_all(dirty.join("tests"));

    // F-20: `git add -f` scans gitignored files while plain `git add -A` skips them
    fs::write(dirty.join(".gitignore"), "ignored_secret.ts\n").unwrap();
    run_git_in(&dirty, &["add", ".gitignore"]);
    run_git_in(&dirty, &["commit", "-q", "-m", "ignore"]);
    fs::write(
        dirty.join("ignored_secret.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .unwrap();
    let (ok_ign_norm, reason_in) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add -A && git commit --allow-empty -m 'norm'",
        &dirty,
    );
    assert!(
        ok_ign_norm,
        "gitignored file should be skipped by plain git add -A: {reason_in}"
    );
    let (ok_ign_force, reason_if) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add -f ignored_secret.ts && git commit -m 'forced'",
        &dirty,
    );
    assert!(!ok_ign_force, "git add -f must scan gitignored secret file");
    assert!(reason_if.contains("Anthropic API key"), "got: {reason_if}");
    let _ = fs::remove_file(dirty.join("ignored_secret.ts"));

    // F-20: `MAX_UNTRACKED_TOTAL_BYTES` (8 MiB aggregate cap across 9 x 950 KiB clean text files)
    let repo_8m = init_repo("repo_8m");
    let chunk = "x".repeat(950 * 1024);
    for i in 0..9 {
        fs::write(repo_8m.join(format!("part_{i}.txt")), &chunk).unwrap();
    }
    let (ok_8m, reason_8m) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add -A && git commit -m '9x950k'",
        &repo_8m,
    );
    assert!(!ok_8m, ">8 MiB aggregate untracked text must fail closed");
    assert!(
        reason_8m.contains("8 MiB"),
        "expected 8 MiB cap message, got: {reason_8m}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn r2_incremental_regressions_all_nine_closed() {
    // --- Part 1: config_protection R2 regressions (R2-1, R2-2, R2-3, R2-5, R2-6, R2-7, R2-9) ---
    let cfg_dir = make_temp_dir("r2-cfg");
    fs::write(cfg_dir.join(".eslintrc.json"), "{}\n").unwrap();
    let sub = cfg_dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join(".eslintrc.json"), "{}\n").unwrap();

    for bypass in [
        // R2-1: double-quoted `$((...))` and nested arithmetic parens
        r#"echo "$((1))" && rm .eslintrc.json"#,
        r#"echo "$((1))" > .eslintrc.json"#,
        r#"echo $(( (1+(2)) > 0 )) && rm .eslintrc.json"#,
        // R2-2: heredoc, comment `)`, and `case` inside `"$(...)"`
        "MSG=\"$(cat <<'EOF'\ndon't break\nEOF\n)\" && rm .eslintrc.json",
        "echo \"$(\n# )\nrm .eslintrc.json\n)\"",
        r#"echo "$(case x in x) rm .eslintrc.json;; esac)""#,
        "echo \"$(cat <<EOF\n)\nEOF\nrm .eslintrc.json)\"",
        // R2-3: multiline `$(...)` and backtick inside unquoted heredoc
        "cat <<EOF >/dev/null\n$(\nrm .eslintrc.json\n)\nEOF",
        "cat <<EOF >/dev/null\n`\nrm .eslintrc.json\n`\nEOF",
        // R2-5: trailing redirection after `)` and `(case ...)`
        "(cd /tmp && echo '{}') > .eslintrc.json",
        "(case x in x) rm .eslintrc.json;; esac)",
        // R2-6: `env -S` inner flags, short clusters, `exec -ca`, `time -p`
        "env -S '-v rm .eslintrc.json'",
        "env -S '-C sub rm .eslintrc.json'",
        "env -S'rm .eslintrc.json'",
        "env -iS 'rm .eslintrc.json'",
        "env -iP /bin rm .eslintrc.json",
        "exec -ca fake rm .eslintrc.json",
        "time -p rm .eslintrc.json",
        "/usr/bin/time -p rm .eslintrc.json",
        // R2-7: `cd /nonexistent && true || rm ...` and `cd /nonexistent; rm ...`
        "cd /nonexistent && true || rm .eslintrc.json",
        "cd /nonexistent; rm .eslintrc.json",
        // R2-9: `[[ -e <(...) ]]` and multiline `[[ # ]] ' ... ]]`
        "[[ -e <(rm .eslintrc.json) ]]",
        "[[ \n # ]] '\n 1 == 1 ]] && rm .eslintrc.json",
    ] {
        let (ok, _) =
            agy_guardrails::config_protection::check_shell_config_mutation(bypass, &cfg_dir);
        assert!(
            !ok,
            "expected R2 config_protection bypass `{bypass}` BLOCKED"
        );
    }
    let _ = fs::remove_dir_all(&cfg_dir);

    // --- Part 2: commit_secrets R2 regressions (R2-1, R2-2, R2-3, R2-4, R2-5, R2-6, R2-8, R2-9) ---
    let base = make_temp_dir("r2-commit");
    let init_repo = |path: PathBuf| -> PathBuf {
        fs::create_dir_all(&path).unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "t@t.local"],
            &["config", "user.name", "t"],
        ] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&path)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        path
    };
    let run_git_in = |r: &PathBuf, args: &[&str]| {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(r)
                .status()
                .unwrap()
                .success()
        );
    };

    let clean = init_repo(base.join("clean"));
    let dirty = init_repo(base.join("dirty"));
    let fake_live = format!("{}{}", "sk-ant-api03-", "fedcba0987654321fedcba0987");
    fs::write(
        dirty.join("staged.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .unwrap();
    run_git_in(&dirty, &["add", "staged.ts"]);

    let clean_gd = clean.join(".git").display().to_string();
    for bypass in [
        r#"echo "$((1))" && git commit -m 'leak'"#.to_string(),
        "MSG=\"$(cat <<'EOF'\ndon't break\nEOF\n)\" && git commit -m \"$MSG\"".to_string(),
        "echo \"$(\n# )\ngit commit -m 'leak'\n)\"".to_string(),
        r#"echo "$(case x in x) git commit -m 'leak';; esac)""#.to_string(),
        "cat <<EOF >/dev/null\n$(\ngit commit -m 'leak'\n)\nEOF".to_string(),
        "(case x in x) git commit -m 'leak';; esac)".to_string(),
        "env -S '-i git commit -m leak'".to_string(),
        format!("export GIT_DIR='{clean_gd}' && env -uGIT_DIR git commit -m 'leak'"),
        format!("export GIT_DIR='{clean_gd}' && env -iv git commit -m 'leak'"),
        "exec -ca fake git commit -m 'leak'".to_string(),
        "time -p git commit -m 'leak'".to_string(),
        "[[ -e <(git commit -m 'leak') ]]".to_string(),
    ] {
        let (ok, _) = agy_guardrails::commit_secrets::check_git_commit_command(&bypass, &dirty);
        assert!(!ok, "expected R2 commit_secrets bypass `{bypass}` BLOCKED");
    }

    // R2-4: sibling subdirs, one-sided `--git-dir`, and nested subrepo drain
    run_git_in(&dirty, &["rm", "--cached", "-q", "staged.ts"]);
    let _ = fs::remove_file(dirty.join("staged.ts"));
    let pkg_a = dirty.join("pkg-a");
    let pkg_b = dirty.join("pkg-b");
    fs::create_dir_all(&pkg_a).unwrap();
    fs::create_dir_all(&pkg_b).unwrap();
    fs::write(
        pkg_a.join("leak.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .unwrap();

    let (ok_sib, reason_sib) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git -C pkg-a add leak.ts && git -C pkg-b commit -m 'sibling'",
        &dirty,
    );
    assert!(!ok_sib, "sibling subdir add+commit must match same git dir");
    assert!(
        reason_sib.contains("Anthropic API key"),
        "got: {reason_sib}"
    );

    let (ok_oneside, reason_oneside) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git --git-dir=.git --work-tree=. add pkg-a/leak.ts && git commit -m 'one-sided'",
        &dirty,
    );
    assert!(!ok_oneside, "one-sided --git-dir add+commit must match");
    assert!(
        reason_oneside.contains("Anthropic API key"),
        "got: {reason_oneside}"
    );

    // Nested repo / submodule inside `dirty/subrepo` must NOT drain outer `dirty`'s pending add
    let subrepo = init_repo(dirty.join("subrepo"));
    fs::write(subrepo.join("ok.txt"), "clean\n").unwrap();
    let (ok_nested, reason_nested) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add -A && git -C subrepo commit --allow-empty -m 'inner' && git commit -m 'outer'",
        &dirty,
    );
    assert!(
        !ok_nested,
        "nested subrepo commit must NOT drain outer pending_adds"
    );
    assert!(
        reason_nested.contains("Anthropic API key"),
        "got: {reason_nested}"
    );
    let _ = fs::remove_dir_all(&subrepo);

    // R2-8(b): `git add --no-ignore-removal` stages untracked files just like `-A`
    let (ok_nir, reason_nir) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add --no-ignore-removal && git commit -m 'nir'",
        &dirty,
    );
    assert!(
        !ok_nir,
        "git add --no-ignore-removal must scan untracked files"
    );
    assert!(
        reason_nir.contains("Anthropic API key"),
        "got: {reason_nir}"
    );
    let _ = fs::remove_file(pkg_a.join("leak.ts"));

    // R2-8(a): `git add -A && git add -f dist/app.js && git commit` with >205 gitignored files
    // in `node_modules/` must NOT drop `--exclude-standard` on the `-A` pass (zero FP!).
    fs::write(dirty.join(".gitignore"), "node_modules/\ndist/\n").unwrap();
    run_git_in(&dirty, &["add", ".gitignore"]);
    run_git_in(&dirty, &["commit", "-q", "-m", "gitignore"]);
    let nm = dirty.join("node_modules");
    let dist = dirty.join("dist");
    fs::create_dir_all(&nm).unwrap();
    fs::create_dir_all(&dist).unwrap();
    for i in 0..205 {
        fs::write(nm.join(format!("m_{i:03}.js")), "module.exports = 1;\n").unwrap();
    }
    fs::write(dist.join("app.js"), "export const ok = 1;\n").unwrap();
    let (ok_mix, reason_mix) = agy_guardrails::commit_secrets::check_git_commit_command(
        "git add -A && git add -f dist/app.js && git commit -m 'build'",
        &dirty,
    );
    assert!(
        ok_mix,
        "mixed `git add -A && git add -f dist/app.js` must keep --exclude-standard on -A: {reason_mix}"
    );

    let _ = fs::remove_dir_all(&base);
}

fn init_test_git_repo(dir: &PathBuf) {
    fs::create_dir_all(dir).expect("mkdir repo");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "alice@example.com"],
        &["config", "user.name", "Alice Dev"],
    ] {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("run git");
        assert!(st.success(), "git {:?} failed", args);
    }
    fs::write(dir.join("base.txt"), "ok\n").expect("write base");
    let st_add = Command::new("git")
        .args(["add", "base.txt"])
        .current_dir(dir)
        .status()
        .expect("git add");
    assert!(st_add.success());
    let st_commit = Command::new("git")
        .args(["commit", "-q", "-m", "chore: init"])
        .current_dir(dir)
        .status()
        .expect("git commit");
    assert!(st_commit.success());
}

#[test]
fn git_commit_expands_static_worktree_and_msg_file_vars() {
    let base = make_temp_dir("chx195-static-vars");
    let outer = base.join("outer");
    fs::create_dir_all(&outer).expect("mkdir outer");

    let clean_repo = base.join("repo");
    init_test_git_repo(&clean_repo);
    let clean_msg = base.join("msg.txt");
    fs::write(&clean_msg, "feat: clean commit message\n").expect("write clean msg");

    // 1. Chained static assignments with clean repo & clean message -> both gates allow, repo detected.
    let clean_cmd = format!(
        "BASE=\"{}\" && WT=\"${{BASE}}/repo\" && MSG=\"${{BASE}}/msg.txt\" && git -C \"$WT\" commit -F \"$MSG\"",
        base.display()
    );
    let detected = agy_guardrails::commit_secrets::detect_git_commit_repo(&clean_cmd, &outer);
    assert_eq!(detected.as_deref(), Some(clean_repo.as_path()));
    let (ok_sec, reason_sec) =
        agy_guardrails::commit_secrets::check_git_commit_command(&clean_cmd, &outer);
    assert!(
        ok_sec,
        "clean static var commit must pass secrets: {reason_sec}"
    );
    let (ok_attr, reason_attr) =
        agy_guardrails::commit_attribution::check_git_commit_attribution(&clean_cmd, &outer);
    assert!(
        ok_attr,
        "clean static var commit must pass attribution: {reason_attr}"
    );

    // 2. Export-based static binding also expands cleanly.
    let export_clean_cmd = format!(
        "export BASE=\"{}\" && export WT=\"$BASE/repo\" && export MSG=\"$BASE/msg.txt\" && git -C \"$WT\" commit -F \"$MSG\"",
        base.display()
    );
    let (ok_exp_sec, reason_exp_sec) =
        agy_guardrails::commit_secrets::check_git_commit_command(&export_clean_cmd, &outer);
    assert!(
        ok_exp_sec,
        "export static var commit must pass secrets: {reason_exp_sec}"
    );
    let (ok_exp_attr, reason_exp_attr) =
        agy_guardrails::commit_attribution::check_git_commit_attribution(&export_clean_cmd, &outer);
    assert!(
        ok_exp_attr,
        "export static var commit must pass attribution: {reason_exp_attr}"
    );

    // 3. Staged secret in WT -> commit_secrets blocks with secret finding.
    let fake_live = format!("{}{}", "sk-ant-api03-", "1234567890abcdef1234567890");
    fs::write(
        clean_repo.join("leak.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .expect("write leak");
    assert!(
        Command::new("git")
            .args(["add", "leak.ts"])
            .current_dir(&clean_repo)
            .status()
            .expect("git add")
            .success()
    );
    let (ok_leak, reason_leak) =
        agy_guardrails::commit_secrets::check_git_commit_command(&clean_cmd, &outer);
    assert!(!ok_leak, "staged secret in static WT must be blocked");
    assert!(
        reason_leak.contains("Anthropic API key"),
        "expected secret finding, got: {reason_leak}"
    );
    assert!(
        Command::new("git")
            .args(["reset", "-q", "HEAD", "leak.ts"])
            .current_dir(&clean_repo)
            .status()
            .expect("git reset")
            .success()
    );
    let _ = fs::remove_file(clean_repo.join("leak.ts"));

    // 4. AI trailer in MSG file -> commit_attribution blocks with Co-Authored-By reason.
    fs::write(
        &clean_msg,
        "feat: test\n\nCo-Authored-By: Claude <noreply@anthropic.com>\n",
    )
    .expect("write dirty msg");
    let (ok_ai, reason_ai) =
        agy_guardrails::commit_attribution::check_git_commit_attribution(&clean_cmd, &outer);
    assert!(!ok_ai, "AI trailer in static MSG file must be blocked");
    assert!(
        reason_ai.contains("AI Co-Authored-By trailer"),
        "expected Co-Authored-By reason, got: {reason_ai}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn git_commit_quote_boundaries_after_var_bound() {
    let base = make_temp_dir("chx195-quote-bounds");
    let outer = base.join("outer");
    fs::create_dir_all(&outer).expect("mkdir outer");
    let clean_repo = base.join("clean");
    init_test_git_repo(&clean_repo);
    let sub = clean_repo.join("sub");
    fs::create_dir_all(&sub).expect("mkdir sub");
    let clean_s = clean_repo.display().to_string();

    // 1. After binding WT to clean_repo, single-quoted '$WT' and escaped \$WT must NOT expand.
    for non_expanding in [
        format!("WT=\"{clean_s}\" && git -C '$WT' commit -m \"x\""),
        format!("WT=\"{clean_s}\" && git -C \\$WT commit -m \"x\""),
    ] {
        let (ok, reason) =
            agy_guardrails::commit_secrets::check_git_commit_command(&non_expanding, &outer);
        assert!(
            !ok,
            "quoted/escaped var `{non_expanding}` must NOT expand to clean repo (got allowed)"
        );
        assert!(
            reason.contains("unable to verify commit contents"),
            "expected fail-closed git error for literal $WT path, got: {reason}"
        );
    }

    // 2. Contrast: "$WT" and "${WT}/sub" expand and pass.
    for expanding in [
        format!("WT=\"{clean_s}\" && git -C \"$WT\" commit -m \"x\""),
        format!("WT=\"{clean_s}\" && git -C \"${{WT}}/sub\" commit -m \"x\""),
    ] {
        let (ok, reason) =
            agy_guardrails::commit_secrets::check_git_commit_command(&expanding, &outer);
        assert!(ok, "expected `{expanding}` to expand and pass: {reason}");
    }

    // 3. Single-pass expansion only: LIT='$WT' && WT="/clean" && git -C "$LIT" commit must NOT re-expand $WT.
    let single_pass = format!("LIT='$WT' && WT=\"{clean_s}\" && git -C \"$LIT\" commit -m \"x\"");
    let (ok_sp, _) = agy_guardrails::commit_secrets::check_git_commit_command(&single_pass, &outer);
    assert!(
        !ok_sp,
        "single-pass expansion must not re-expand literal $WT stored in LIT"
    );

    // 4. Bare assignment vs quoted assignment tokens with identical unquoted text.
    for quoted_assign in [
        format!("'WT={clean_s}' && git -C \"$WT\" commit -m \"x\""),
        format!("\"WT={clean_s}\" && git -C \"$WT\" commit -m \"x\""),
        format!("WT\\={clean_s} && git -C \"$WT\" commit -m \"x\""),
    ] {
        let (ok, _) =
            agy_guardrails::commit_secrets::check_git_commit_command(&quoted_assign, &outer);
        assert!(
            !ok,
            "quoted/escaped assignment `{quoted_assign}` must NOT bind WT"
        );
    }

    // 5. Bare `!` negates pure assignment into `||`; quoted `'!'` is an ordinary command name so WT is NOT persisted.
    let bare_bang = format!("! WT=\"{clean_s}\" || git -C \"$WT\" commit -m \"x\"");
    let (ok_bang, reason_bang) =
        agy_guardrails::commit_secrets::check_git_commit_command(&bare_bang, &outer);
    assert!(
        ok_bang,
        "bare `! WT=... || git -C \"$WT\"` must negate into || with WT bound: {reason_bang}"
    );

    let quoted_bang = format!("'!' WT=\"{clean_s}\" && git -C \"$WT\" commit -m \"x\"");
    let (ok_qbang, _) =
        agy_guardrails::commit_secrets::check_git_commit_command(&quoted_bang, &outer);
    assert!(
        !ok_qbang,
        "quoted `'!' WT=...` treats '!' as command name so WT must NOT persist"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn git_commit_invalidation_branch_merge_pipe_subshell_and_cap() {
    let base = make_temp_dir("chx195-invalidation");
    let outer = base.join("outer");
    fs::create_dir_all(&outer).expect("mkdir outer");

    let clean_repo = base.join("clean");
    init_test_git_repo(&clean_repo);
    let dirty_repo = base.join("dirty");
    init_test_git_repo(&dirty_repo);
    let fake_live = format!("{}{}", "sk-ant-api03-", "abcdef1234567890abcdef1234");
    fs::write(
        dirty_repo.join("leak.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .expect("write leak");
    assert!(
        Command::new("git")
            .args(["add", "leak.ts"])
            .current_dir(&dirty_repo)
            .status()
            .expect("git add")
            .success()
    );

    let clean_s = clean_repo.display().to_string();
    let dirty_s = dirty_repo.display().to_string();
    let clean_gd = clean_repo.join(".git").display().to_string();
    let dirty_gd = dirty_repo.join(".git").display().to_string();

    // 1. Prefix temp env does NOT persist; assignment with failing redir keeps pre-assign fail path;
    //    dynamic rebind / unset / branch divergence / one-sided branch clear WT and block.
    for must_block in [
        format!("WT=\"{clean_s}\" true && git -C \"$WT\" commit -m \"x\""),
        format!("WT=\"{clean_s}\" </nonexistent/chx195/file || git -C \"$WT\" commit -m \"x\""),
        format!("WT=\"{clean_s}\" && WT=\"$(pwd)\" && git -C \"$WT\" commit -m \"x\""),
        format!("WT=\"{clean_s}\" && unset WT && git -C \"$WT\" commit -m \"x\""),
        format!(
            "test -f x && WT=\"{clean_s}\" || WT=\"{dirty_s}\"; git -C \"$WT\" commit -m \"x\""
        ),
        format!("test -f x && WT=\"{clean_s}\"; git -C \"$WT\" commit -m \"x\""),
    ] {
        let (ok, reason) =
            agy_guardrails::commit_secrets::check_git_commit_command(&must_block, &outer);
        assert!(
            !ok,
            "expected `{must_block}` to block after invalidation/merge, got allowed"
        );
        assert!(
            reason.contains("AGY_ALLOW_COMMIT_SECRETS=1"),
            "unexpected reason for `{must_block}`: {reason}"
        );
    }

    // 2. Ordinary unknown-exit command keeps both success and failure branches reachable.
    let cond_both = format!(
        "test -f x && git -C \"{clean_s}\" commit -m \"x\" || git -C \"{dirty_s}\" commit -m \"x\""
    );
    let (ok_cb, reason_cb) =
        agy_guardrails::commit_secrets::check_git_commit_command(&cond_both, &outer);
    assert!(!ok_cb, "failure branch of test -f x must stay reachable");
    assert!(
        reason_cb.contains("Anthropic API key"),
        "expected dirty secret on || branch, got: {reason_cb}"
    );

    // 3. Same cwd with different exported GIT_DIR preserves distinct NavKeys and catches dirty.
    let distinct_gd = format!(
        "export GIT_DIR=\"{clean_gd}\" || export GIT_DIR=\"{dirty_gd}\"; git commit -m \"x\""
    );
    let (ok_dgd, reason_dgd) =
        agy_guardrails::commit_secrets::check_git_commit_command(&distinct_gd, &outer);
    assert!(
        !ok_dgd,
        "distinct exported GIT_DIR branches must not collide in NavKey"
    );
    assert!(
        reason_dgd.contains("Anthropic API key"),
        "expected dirty secret from exported GIT_DIR branch, got: {reason_dgd}"
    );

    // 4. Pipeline and subshell must NOT pollute outer WT.
    for isolated in [
        format!("WT=\"{clean_s}\" && WT=\"{dirty_s}\" | cat && git -C \"$WT\" commit -m \"x\""),
        format!("WT=\"{clean_s}\" && (WT=\"{dirty_s}\") && git -C \"$WT\" commit -m \"x\""),
    ] {
        let (ok, reason) =
            agy_guardrails::commit_secrets::check_git_commit_command(&isolated, &outer);
        assert!(
            ok,
            "pipe/subshell must not pollute outer WT `{isolated}`: {reason}"
        );
    }

    // 5. Candidate cap (>4 distinct NavKeys) overflow fails closed AND preserves dropped exported GIT_DIR / identity env / pending dirty msg.
    let mut dirs = Vec::new();
    for i in 0..5 {
        let d = base.join(format!("d{i}"));
        init_test_git_repo(&d);
        dirs.push(d.display().to_string());
    }
    let overflow_cwd = format!(
        "test -f a && cd \"{}\"; test -f b && cd \"{}\"; test -f c && cd \"{}\"; test -f d && cd \"{}\"; test -f e && cd \"{}\"; git commit -m \"x\"",
        dirs[0], dirs[1], dirs[2], dirs[3], dirs[4]
    );
    let (ok_ov, reason_ov) =
        agy_guardrails::commit_secrets::check_git_commit_command(&overflow_cwd, &clean_repo);
    assert!(!ok_ov, ">4 branch overflow must block cwd-dependent commit");
    assert!(
        reason_ov.contains("unresolved working directory"),
        "expected unresolved dir on overflow, got: {reason_ov}"
    );

    // Overflow with dropped branch exporting GIT_DIR -> even `git -C /abs/clean` must NOT pass!
    let overflow_gd = format!(
        "test -f a && cd \"{}\"; test -f b && cd \"{}\"; test -f c && cd \"{}\"; test -f d && cd \"{}\"; test -f e && export GIT_DIR=\"{}\"; git -C \"{}\" commit -m \"x\"",
        dirs[0], dirs[1], dirs[2], dirs[3], dirty_gd, clean_s
    );
    let (ok_ov_gd, _) =
        agy_guardrails::commit_secrets::check_git_commit_command(&overflow_gd, &clean_repo);
    assert!(
        !ok_ov_gd,
        "overflow must preserve dropped exported GIT_DIR and block even with -C /abs/clean"
    );

    // Overflow in commit_attribution with dropped branch exporting AI identity env or writing dirty msg -> must block!
    let overflow_attr_env = format!(
        "test -f a && cd \"{}\"; test -f b && cd \"{}\"; test -f c && cd \"{}\"; test -f d && cd \"{}\"; test -f e && export GIT_AUTHOR_EMAIL=\"noreply@anthropic.com\"; git -C \"{}\" commit -m \"feat: clean\"",
        dirs[0], dirs[1], dirs[2], dirs[3], clean_s
    );
    let (ok_ov_env, _) = agy_guardrails::commit_attribution::check_git_commit_attribution(
        &overflow_attr_env,
        &clean_repo,
    );
    assert!(
        !ok_ov_env,
        "overflow must preserve dropped identity env and block commit_attribution"
    );

    let msg_path = base.join("ov-msg.txt");
    fs::write(&msg_path, "feat: clean disk\n").expect("write clean disk");
    let overflow_attr_msg = format!(
        "test -f a && cd \"{}\"; test -f b && cd \"{}\"; test -f c && cd \"{}\"; test -f d && cd \"{}\"; test -f e && (cd \"{}\" && printf 'feat: x\\n\\nCo-Authored-By: Claude <noreply@anthropic.com>\\n' > \"{}\"); git -C \"{}\" commit -F \"{}\"",
        dirs[0],
        dirs[1],
        dirs[2],
        dirs[3],
        dirs[4],
        msg_path.display(),
        clean_s,
        msg_path.display()
    );
    let (ok_ov_msg, _) = agy_guardrails::commit_attribution::check_git_commit_attribution(
        &overflow_attr_msg,
        &clean_repo,
    );
    assert!(
        !ok_ov_msg,
        "overflow must preserve dropped pending dirty message write"
    );

    let _ = fs::remove_dir_all(&base);
}
