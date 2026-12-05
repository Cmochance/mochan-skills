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
