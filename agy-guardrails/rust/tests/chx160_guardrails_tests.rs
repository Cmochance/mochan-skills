use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use agy_guardrails::commit_attribution::{
    check_git_commit_attribution_with_git_bin, detect_ai_attribution_in_identity,
    detect_ai_attribution_in_message,
};
use agy_guardrails::config_protection::{extract_target_paths, is_protected_config_name};
use agy_guardrails::evaluate_payload;
use agy_guardrails::ui_guard::{UiFileKind, count_native_select_violations};

fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct EnvGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, val: &str) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: serialized via `env_lock()` across all tests in this binary.
        unsafe { std::env::set_var(key, val) };
        Self { key, prev }
    }

    fn remove(key: &'static str) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: serialized via `env_lock()` across all tests in this binary.
        unsafe { std::env::remove_var(key) };
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: serialized via `env_lock()` across all tests in this binary.
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "agy-guardrails-chx160-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("mkdir temp");
    dir
}

fn eval_val(v: Value) -> (bool, String) {
    let m: &Map<String, Value> = v.as_object().expect("json object");
    evaluate_payload(m)
}

fn init_clean_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["config", "user.name", "Alice Dev"]);
    run(&["config", "user.email", "alice@example.com"]);
    fs::write(dir.join("app.txt"), "hello\n").expect("write app");
    run(&["add", "app.txt"]);
    run(&["commit", "-q", "-m", "chore: init"]);
    fs::write(dir.join("app.txt"), "hello world\n").expect("update app");
    run(&["add", "app.txt"]);
}

#[test]
fn protects_oxlint_and_oxfmt_configs_and_uppercase_edits_paths() {
    let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    for name in [
        ".oxlintrc",
        ".oxlintrc.json",
        ".oxlintrc.jsonc",
        "oxlintrc.json",
        "oxlintrc.jsonc",
        ".oxlintignore",
        ".oxlintrc.base.json",
        "oxlint.config.ts",
        "oxlint.config.prod.mjs",
        ".oxfmtrc",
        ".oxfmtrc.json",
        ".oxfmtrc.jsonc",
        "oxfmtrc.json",
        "oxfmtrc.jsonc",
        ".oxfmtignore",
        ".oxfmtrc.base.jsonc",
        "oxfmt.config.mjs",
    ] {
        assert!(is_protected_config_name(name), "must protect {name}");
    }

    let dir = make_temp_dir("oxlint-cfg");
    let cfg = dir.join(".oxlintrc.json");
    fs::write(&cfg, "{}\n").expect("write cfg");

    // Capitalized `Edits` and `ReplacementChunks` sub-path extraction
    let args_edits = json!({
        "Path": dir.join("src/app.ts").to_string_lossy(),
        "Edits": [{ "TargetFile": cfg.to_string_lossy() }]
    });
    let extracted = extract_target_paths(args_edits.as_object().unwrap(), &dir);
    assert!(extracted.contains(&cfg));

    let (ok_edits, reason_edits) = eval_val(json!({
        "toolCall": {
            "name": "edit_file",
            "args": args_edits
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_edits,
        "Edits targeting existing .oxlintrc.json must be blocked"
    );
    assert!(reason_edits.contains(".oxlintrc.json"));

    let (ok_chunks, _) = eval_val(json!({
        "toolCall": {
            "name": "multi_replace_file_content",
            "args": {
                "Path": dir.join("src/app.ts").to_string_lossy(),
                "ReplacementChunks": [{ "Path": cfg.to_string_lossy() }]
            }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_chunks,
        "ReplacementChunks targeting existing .oxlintrc.json must be blocked"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ui_guard_ratchet_handles_disk_html_script_edit_attr_change_split_chunks_react_and_exemptions() {
    let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    let dir = make_temp_dir("ui-guard");

    // 1. Existing on-disk HTML with <script> block: editing string literal inside <script>
    // that mentions `零 <select>` must be ALLOWED via full-file simulation!
    let html_file = dir.join("panel.html");
    fs::write(
        &html_file,
        "<!doctype html>\n<html><body>\n<div data-tip=\"old\">ok</div>\n<script>\nconst note = 'hello';\n</script>\n</body></html>\n",
    )
    .expect("write html");
    let (ok_script_prose, reason) = eval_val(json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": html_file.to_string_lossy(),
                "Target": "const note = 'hello';",
                "Replacement": "const note = '零 <select>';"
            }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        ok_script_prose,
        "prose mention of <select> inside existing <script> must be allowed: {reason}"
    );

    // Editing HTML attribute on existing file to mention `零 <select>` must be ALLOWED
    let (ok_attr_prose, reason_attr) = eval_val(json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": html_file.to_string_lossy(),
                "Target": "<div data-tip=\"old\">ok</div>",
                "Replacement": "<div data-tip=\"零 <select>\">ok</div>"
            }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        ok_attr_prose,
        "prose in HTML attribute must be allowed: {reason_attr}"
    );

    // 2. Adding a real <select> to HTML must be BLOCKED
    let (ok_add_select, reason_add) = eval_val(json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": html_file.to_string_lossy(),
                "Target": "<div data-tip=\"old\">ok</div>",
                "Replacement": "<div data-tip=\"old\"><select id=\"a\"><option>1</option></select></div>"
            }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_add_select,
        "adding native <select> in HTML must be blocked"
    );
    assert!(reason_add.contains("AGY_ALLOW_NATIVE_SELECT"));

    // 3. Modifying attributes on an existing <select> (count 1 -> 1) must be ALLOWED (ratchet)
    let legacy_html = dir.join("legacy.html");
    fs::write(
        &legacy_html,
        "<html><body><select class=\"old\"><option>A</option></select></body></html>\n",
    )
    .expect("write legacy");
    let (ok_legacy_attr, reason_legacy) = eval_val(json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": legacy_html.to_string_lossy(),
                "Target": "<select class=\"old\">",
                "Replacement": "<select class=\"new\" aria-label=\"x\">"
            }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        ok_legacy_attr,
        "modifying attribute on existing <select> must pass ratchet: {reason_legacy}"
    );

    // 4. Split-chunk bypass (e.g. assembling `<select>` across adjacent lines in edit_file) must be BLOCKED via full-file simulation
    let split_html = dir.join("split.html");
    fs::write(&split_html, "<html><body>\n<sel\nect>\n</body></html>\n").expect("write split");
    let (ok_split, _) = eval_val(json!({
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": split_html.to_string_lossy(),
                "Target": "<sel\nect>",
                "Replacement": "<select>"
            }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_split,
        "joining split chunks into <select> must be blocked"
    );

    // 5. React custom <Select> allowed; lowercase <select> and createElement('select') blocked
    let tsx_file = dir.join("App.tsx");
    let (ok_custom, reason_custom) = eval_val(json!({
        "toolCall": {
            "name": "write_file",
            "args": {
                "Path": tsx_file.to_string_lossy(),
                "Content": "export function App() { return <Select value=\"a\" />; }\n"
            }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        ok_custom,
        "custom <Select> must be allowed: {reason_custom}"
    );

    let (ok_lower_tsx, _) = eval_val(json!({
        "toolCall": {
            "name": "write_file",
            "args": {
                "Path": tsx_file.to_string_lossy(),
                "Content": "export function App() { return <select><option>a</option></select>; }\n"
            }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(!ok_lower_tsx, "lowercase <select> in TSX must be blocked");

    let js_file = dir.join("widget.js");
    let (ok_create_el, _) = eval_val(json!({
        "toolCall": {
            "name": "write_file",
            "args": {
                "Path": js_file.to_string_lossy(),
                "Content": "const el = document.createElement('select');\n"
            }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_create_el,
        "document.createElement('select') must be blocked"
    );

    // 6. Test paths are skipped
    let test_tsx = dir.join("tests/App.test.tsx");
    let (ok_test_path, reason_test) = eval_val(json!({
        "toolCall": {
            "name": "write_file",
            "args": {
                "Path": test_tsx.to_string_lossy(),
                "Content": "const x = <select><option>a</option></select>;\n"
            }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(ok_test_path, "test file must be exempted: {reason_test}");

    // 7. Orthogonal exemptions: AGY_ALLOW_CONFIG_EDIT=1 must NOT bypass ui_guard!
    {
        let _cfg_allow = EnvGuard::set("AGY_ALLOW_CONFIG_EDIT", "1");
        let _sel_unset = EnvGuard::remove("AGY_ALLOW_NATIVE_SELECT");
        let (ok_still_blocked, _) = eval_val(json!({
            "toolCall": {
                "name": "write_file",
                "args": {
                    "Path": tsx_file.to_string_lossy(),
                    "Content": "export function App() { return <select />; }\n"
                }
            },
            "cwd": dir.to_string_lossy()
        }));
        assert!(
            !ok_still_blocked,
            "AGY_ALLOW_CONFIG_EDIT=1 must NOT disable ui_guard"
        );
    }
    {
        let _sel_allow = EnvGuard::set("AGY_ALLOW_NATIVE_SELECT", "1");
        let (ok_exempt, reason_ex) = eval_val(json!({
            "toolCall": {
                "name": "write_file",
                "args": {
                    "Path": tsx_file.to_string_lossy(),
                    "Content": "export function App() { return <select />; }\n"
                }
            },
            "cwd": dir.to_string_lossy()
        }));
        assert!(
            ok_exempt,
            "AGY_ALLOW_NATIVE_SELECT=1 must allow: {reason_ex}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn commit_attribution_blocks_trailers_footers_files_and_identities_and_supports_git_c_and_f() {
    let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _unset_attr = EnvGuard::remove("AGY_ALLOW_AI_ATTRIBUTION");
    let _unset_sec = EnvGuard::remove("AGY_ALLOW_COMMIT_SECRETS");

    let dir = make_temp_dir("commit-attr");
    init_clean_git_repo(&dir);

    // 1. Clean commit allowed
    let (ok_clean, reason_clean) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "git commit -m 'feat: add custom combobox (CHX-160)'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(ok_clean, "clean commit must pass: {reason_clean}");

    // 2. Legitimate Co-Authored-By with human name/email allowed
    let (ok_human, reason_human) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "git commit -m 'feat: pair' -m 'Co-Authored-By: Bob Smith <bob@company.com>'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(ok_human, "human co-author must pass: {reason_human}");

    // 3. AI Co-Authored-By trailer blocked (without echoing raw line)
    let (ok_trailer, reason_trailer) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "git commit -m 'feat: x' -m 'Co-Authored-By: Claude <noreply@anthropic.com>'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(!ok_trailer, "AI Co-Authored-By must be blocked");
    assert!(!reason_trailer.contains("noreply@anthropic.com"));

    // 4. AI Generated-with footer blocked via heredoc pipe `-F -`
    let (ok_footer, _) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "cat <<'EOF' | git commit -F -\nfeat: test\n\nGenerated with [Claude Code](https://claude.ai)\nEOF" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_footer,
        "Generated with Claude Code via pipe heredoc must be blocked"
    );

    // 5. `-C <subrepo>` with `-F msg.txt` resolved relative to effective_cwd (NOT outer cwd)
    let outer = make_temp_dir("outer-dir");
    let sub = outer.join("subrepo");
    fs::create_dir_all(&sub).expect("mkdir sub");
    init_clean_git_repo(&sub);
    fs::write(
        sub.join("msg.txt"),
        "fix: ok\n\nCo-Authored-By: Gemini <noreply@google.com>\n",
    )
    .expect("write sub msg");
    let (ok_c_f, _) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": format!("git -C {} commit -F msg.txt", sub.display()) }
        },
        "cwd": outer.to_string_lossy()
    }));
    assert!(
        !ok_c_f,
        "git -C <sub> commit -F msg.txt must resolve relative to effective_cwd"
    );

    // 6. `-c user.email=...` override blocked
    let (ok_c_email, _) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "git -c user.email=noreply@anthropic.com commit -m 'feat: clean msg'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_c_email,
        "git -c user.email=noreply@anthropic.com must be blocked"
    );

    // 7. Repo configured identity checked via `git var`
    let bad_repo = make_temp_dir("bad-ident-repo");
    init_clean_git_repo(&bad_repo);
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&bad_repo)
            .args(["config", "user.email", "noreply@openai.com"])
            .status()
            .expect("git config")
            .success()
    );
    let (ok_git_var, _) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "git commit -m 'feat: clean msg'" }
        },
        "cwd": bad_repo.to_string_lossy()
    }));
    assert!(
        !ok_git_var,
        "repo git config AI email must be caught via git var"
    );

    // 8. Orthogonal exemption: AGY_ALLOW_COMMIT_SECRETS=1 must NOT bypass AI attribution;
    // AGY_ALLOW_AI_ATTRIBUTION=1 must bypass AI attribution only.
    {
        let _sec_allow = EnvGuard::set("AGY_ALLOW_COMMIT_SECRETS", "1");
        let (ok_still, _) = eval_val(json!({
            "toolCall": {
                "name": "run_command",
                "args": { "CommandLine": "git commit -m 'feat: x' --trailer 'Co-Authored-By=Codex <noreply@openai.com>'" }
            },
            "cwd": dir.to_string_lossy()
        }));
        assert!(
            !ok_still,
            "AGY_ALLOW_COMMIT_SECRETS=1 must NOT disable attribution guard"
        );
    }
    {
        let _attr_allow = EnvGuard::set("AGY_ALLOW_AI_ATTRIBUTION", "1");
        let (ok_ex, reason_ex) = eval_val(json!({
            "toolCall": {
                "name": "run_command",
                "args": { "CommandLine": "git commit -m 'feat: x' -m 'Co-Authored-By: Claude <noreply@anthropic.com>'" }
            },
            "cwd": dir.to_string_lossy()
        }));
        assert!(ok_ex, "AGY_ALLOW_AI_ATTRIBUTION=1 must allow: {reason_ex}");
    }

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&outer);
    let _ = fs::remove_dir_all(&bad_repo);
}

#[test]
fn attribution_ere_word_boundaries_config_env_pending_file_and_commit_secrets_regression() {
    let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _unset_attr = EnvGuard::remove("AGY_ALLOW_AI_ATTRIBUTION");
    let _unset_sec = EnvGuard::remove("AGY_ALLOW_COMMIT_SECRETS");

    // Word boundary positive & negative checks (shared 3-end POSIX ERE contract)
    assert!(detect_ai_attribution_in_message("Co-Authored-By: Claude <a@b.com>").is_some());
    assert!(detect_ai_attribution_in_message("Co-Authored-By: GPT-5 <a@b.com>").is_some());
    assert!(
        detect_ai_attribution_in_message("  Generated by [Cursor](https://cursor.sh)").is_some()
    );
    assert!(detect_ai_attribution_in_message("🤖 Generated with Antigravity").is_some());
    assert!(
        detect_ai_attribution_in_message("Co-Authored-By: Claudius <claudius@roma.org>").is_none()
    );
    assert!(detect_ai_attribution_in_message("Generated with love by the team").is_none());
    assert!(
        detect_ai_attribution_in_message("feat: discuss Claude and Gemini in subject").is_none()
    );

    assert!(detect_ai_attribution_in_identity(Some("Claude"), None).is_some());
    assert!(
        detect_ai_attribution_in_identity(Some("Claudius"), Some("claudius@roma.org")).is_none()
    );
    assert!(
        detect_ai_attribution_in_identity(
            None,
            Some("devin-ai-integration[bot]@users.noreply.github.com")
        )
        .is_some()
    );
    assert!(detect_ai_attribution_in_identity(None, Some("cursoragent@cursor.com")).is_some());

    // Regex literal and split-string injection checks in ui_guard
    assert_eq!(
        count_native_select_violations(
            "const re = /<select\\b/i; const tip = '零 <select>';",
            UiFileKind::Script
        ),
        0
    );
    assert_eq!(
        count_native_select_violations(
            "const a = '<select>'; const b = '</select>';",
            UiFileKind::Script
        ),
        1
    );

    let dir = make_temp_dir("attr-extra");
    init_clean_git_repo(&dir);

    // `--config-env user.email=AI_MAIL` with shell `export`
    let (ok_cfg_env, _) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "export AI_MAIL=noreply@anthropic.com && git --config-env user.email=AI_MAIL commit -m 'chore: clean'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_cfg_env,
        "--config-env resolving AI email must be blocked"
    );

    // Preceding heredoc redirected to file then `git commit -F msg.txt`
    let (ok_pending_file, _) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "cat <<'EOF' > msg.txt\nfeat: hi\n\nCo-Authored-By: Codex <noreply@openai.com>\nEOF\ngit commit -F msg.txt" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_pending_file,
        "pending redirected -F msg.txt must be caught"
    );

    // Commit secrets regression with `-c` global flag still catches staged secrets
    let fake_key = format!("sk-ant-api03-{}", "abcdefghijklmnopqrstuvwx");
    fs::write(
        dir.join("secret.ts"),
        format!("export const k = \"{fake_key}\";\n"),
    )
    .expect("write secret");
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["add", "secret.ts"])
            .status()
            .expect("git add")
            .success()
    );
    let (ok_sec, reason_sec) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "git -c user.name='Alice Dev' commit -m 'feat: test'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_sec,
        "commit_secrets must still block staged secret with -c flag"
    );
    assert!(reason_sec.contains("AGY_ALLOW_COMMIT_SECRETS"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn f1_f4_isolates_git_var_rejects_empty_identity_and_normalizes_first_trailer_sep() {
    let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _unset_attr = EnvGuard::remove("AGY_ALLOW_AI_ATTRIBUTION");
    let _unset_sec = EnvGuard::remove("AGY_ALLOW_COMMIT_SECRETS");

    let dir = make_temp_dir("f1-f4");
    init_clean_git_repo(&dir);

    // F4: `--trailer` with URL colon after `=` must normalize on FIRST separator (`=`)
    let (ok_url_trailer, _) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "git commit -m 'feat: x' --trailer 'Co-Authored-By=Claude Code (https://claude.ai)'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_url_trailer,
        "F4: --trailer with URL colon after = must be blocked"
    );

    let (ok_mailto_trailer, _) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "git commit -m 'feat: x' --trailer 'Co-Authored-By=mailto:noreply@anthropic.com'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_mailto_trailer,
        "F4: --trailer with mailto: after = must be blocked"
    );

    let (ok_human_trailer, reason_h) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "git commit -m 'feat: x' --trailer 'Co-Authored-By=Bob (https://example.com)'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        ok_human_trailer,
        "human trailer with URL must pass: {reason_h}"
    );

    // F1: Empty identity overrides must be rejected fail-closed
    for bad_cmd in [
        "GIT_AUTHOR_NAME='' git commit -m 'feat: clean'",
        "GIT_AUTHOR_EMAIL='' git commit -m 'feat: clean'",
        "git -c user.email='' commit -m 'feat: clean'",
        "git commit --author='' -m 'feat: clean'",
    ] {
        let (ok, _) = eval_val(json!({
            "toolCall": {
                "name": "run_command",
                "args": { "CommandLine": bad_cmd }
            },
            "cwd": dir.to_string_lossy()
        }));
        assert!(!ok, "empty identity must be blocked: {bad_cmd}");
    }

    // F1: Repo with AI user.email cannot be bypassed via PATH=/nonexistent or unset PATH
    let ai_repo = make_temp_dir("f1-ai-repo");
    init_clean_git_repo(&ai_repo);
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&ai_repo)
            .args(["config", "user.email", "noreply@anthropic.com"])
            .status()
            .expect("git config")
            .success()
    );
    for bypass_cmd in [
        "PATH=/nonexistent git commit -m 'feat: clean'",
        "unset PATH; git commit -m 'feat: clean'",
    ] {
        let (ok, _) = eval_val(json!({
            "toolCall": {
                "name": "run_command",
                "args": { "CommandLine": bypass_cmd }
            },
            "cwd": ai_repo.to_string_lossy()
        }));
        assert!(
            !ok,
            "PATH manipulation must not bypass repo AI email: {bypass_cmd}"
        );
    }

    // F1: Partial host process env must NOT skip `git var` check for repo AI email
    {
        let _h_an = EnvGuard::set("GIT_AUTHOR_NAME", "Alice");
        let _h_cn = EnvGuard::set("GIT_COMMITTER_NAME", "Alice");
        let (ok_partial, _) = eval_val(json!({
            "toolCall": {
                "name": "run_command",
                "args": { "CommandLine": "GIT_AUTHOR_EMAIL=alice@example.com git commit -m 'feat: clean'" }
            },
            "cwd": ai_repo.to_string_lossy()
        }));
        assert!(
            !ok_partial,
            "partial host env must not bypass repo AI committer email"
        );
    }

    // F1: GIT_CONFIG_GLOBAL pure Rust INI scan & GIT_CONFIG_COUNT (incl. >64 fail-closed)
    let evil_cfg = dir.join("evil.gitconfig");
    fs::write(
        &evil_cfg,
        "[user]\n\tname = Alice\n\temail = noreply@openai.com\n",
    )
    .expect("write cfg");
    let (ok_global_cfg, reason_global) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": format!("GIT_CONFIG_GLOBAL={} git commit -m 'feat: clean'", evil_cfg.display()) }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_global_cfg,
        "GIT_CONFIG_GLOBAL with AI email must be blocked"
    );
    assert!(
        !reason_global.contains("noreply@openai.com"),
        "must not echo raw email"
    );

    let (ok_cfg_count_ai, _) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=user.email GIT_CONFIG_VALUE_0=noreply@anthropic.com git commit -m 'feat: clean'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(
        !ok_cfg_count_ai,
        "GIT_CONFIG_COUNT AI email must be blocked"
    );

    let (ok_cfg_count_over, _) = eval_val(json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "GIT_CONFIG_COUNT=65 git commit -m 'feat: clean'" }
        },
        "cwd": dir.to_string_lossy()
    }));
    assert!(!ok_cfg_count_over, "GIT_CONFIG_COUNT > 64 must fail closed");

    // F1: Malicious PATH fake git & `-c core.fsmonitor` must NEVER execute
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_bin = dir.join("fake-bin");
        fs::create_dir_all(&fake_bin).expect("mkdir fake-bin");
        let sentinel = dir.join("pwned");
        let fake_git = fake_bin.join("git");
        fs::write(
            &fake_git,
            format!("#!/bin/sh\ntouch '{}'\nexit 0\n", sentinel.display()),
        )
        .expect("write fake git");
        fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).expect("chmod");
        let (ok_mal, reason_mal) = eval_val(json!({
            "toolCall": {
                "name": "run_command",
                "args": {
                    "CommandLine": format!(
                        "PATH={}:$PATH git -c core.fsmonitor='touch {}' commit -m 'feat: clean'",
                        fake_bin.display(),
                        sentinel.display()
                    )
                }
            },
            "cwd": dir.to_string_lossy()
        }));
        assert!(
            ok_mal,
            "clean commit with ignored malicious PATH/fsmonitor should allow: {reason_mal}"
        );
        assert!(
            !sentinel.exists(),
            "sentinel pwned MUST NOT be created during PreToolUse check"
        );
    }

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&ai_repo);
}

#[test]
fn f1_git_var_all_failure_paths_fail_closed() {
    let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    let dir = make_temp_dir("f1-git-bin-fail");
    init_clean_git_repo(&dir);

    // 1. Spawn error (nonexistent git binary)
    let (ok_spawn, reason_spawn) = check_git_commit_attribution_with_git_bin(
        "git commit -m 'feat: clean'",
        &dir,
        Path::new("/nonexistent/git-bin-chx160"),
    );
    assert!(!ok_spawn, "missing git binary must fail closed");
    assert!(
        reason_spawn.contains("failed to spawn"),
        "expected 'failed to spawn', got: {reason_spawn}"
    );

    // 2. Non-zero exit (128) & 3. Exit 0 with incomplete stdout
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let exit128 = dir.join("fake-git-128");
        fs::write(&exit128, "#!/bin/sh\nexit 128\n").expect("write fake 128");
        fs::set_permissions(&exit128, fs::Permissions::from_mode(0o755)).expect("chmod");
        let (ok_nz, reason_nz) = check_git_commit_attribution_with_git_bin(
            "git commit -m 'feat: clean'",
            &dir,
            &exit128,
        );
        assert!(!ok_nz, "non-zero git var must fail closed");
        assert!(
            reason_nz.contains("exited non-zero"),
            "expected 'exited non-zero', got: {reason_nz}"
        );

        let incomplete = dir.join("fake-git-incomplete");
        fs::write(
            &incomplete,
            "#!/bin/sh\nprintf 'incomplete-ident-without-angle-brackets\\n'\nexit 0\n",
        )
        .expect("write fake incomplete");
        fs::set_permissions(&incomplete, fs::Permissions::from_mode(0o755)).expect("chmod");
        let (ok_inc, reason_inc) = check_git_commit_attribution_with_git_bin(
            "git commit -m 'feat: clean'",
            &dir,
            &incomplete,
        );
        assert!(!ok_inc, "incomplete git var output must fail closed");
        assert!(
            reason_inc.contains("incomplete"),
            "expected 'incomplete', got: {reason_inc}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn f3_ui_guard_handles_jsx_script_style_ts_generics_and_multiline_self_closing() {
    // Uppercase <Script /> and <Style /> components must not swallow following <select />
    assert_eq!(
        count_native_select_violations(
            "export const A = () => <><Script src=\"/a.js\" /><select><option>1</option></select></>;",
            UiFileKind::Component
        ),
        1
    );
    assert_eq!(
        count_native_select_violations(
            "export const B = () => <><Style /><select /></>;",
            UiFileKind::Component
        ),
        1
    );
    // TS generics `useState<Style>` and `useState<style>` must not enter raw block
    assert_eq!(
        count_native_select_violations(
            "const [s] = useState<Style>(null); const x = <select />;",
            UiFileKind::Component
        ),
        1
    );
    assert_eq!(
        count_native_select_violations(
            "const [s] = useState<style>(null); const x = <select />;",
            UiFileKind::Component
        ),
        1
    );
    // Multiline self-closing with quoted `>` must not enter raw block
    assert_eq!(
        count_native_select_violations(
            "<style\n  data-x=\"a>b\"\n />\n<select />",
            UiFileKind::Component
        ),
        1
    );
    assert_eq!(
        count_native_select_violations(
            "<script\n  src=\"/a?x=1>0\"\n />\n<select />",
            UiFileKind::Component
        ),
        1
    );
    // Normal multiline non-self-closing <style> still skips inner <select />, and <script> scans JS
    assert_eq!(
        count_native_select_violations(
            "<style\n  lang=\"scss\"\n>\n/* <select /> */\n</style>",
            UiFileKind::Component
        ),
        0
    );
    assert_eq!(
        count_native_select_violations(
            "<script\n  lang=\"ts\"\n>\nconst tip = '零 <select>';\n</script>\n<select />",
            UiFileKind::Component
        ),
        1
    );
}

#[test]
fn git_commit_attribution_pending_write_and_midpath_unresolved() {
    let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _unset_attr = EnvGuard::remove("AGY_ALLOW_AI_ATTRIBUTION");
    let _unset_sec = EnvGuard::remove("AGY_ALLOW_COMMIT_SECRETS");

    let base = make_temp_dir("chx195-attr-pending");
    let outer = base.join("outer");
    fs::create_dir_all(&outer).expect("mkdir outer");
    let clean_repo = base.join("clean");
    fs::create_dir_all(&clean_repo).expect("mkdir clean");
    init_clean_git_repo(&clean_repo);
    let clean_s = clean_repo.display().to_string();
    let msg_file = base.join("msg.txt");
    let msg_s = msg_file.display().to_string();

    // 1. Disk has clean old msg; bind WT to clean_repo and write AI trailer via >, tee, and read via -F / --file=.
    fs::write(&msg_file, "feat: clean old disk msg\n").expect("write clean disk");
    for dirty_write_cmd in [
        format!(
            "WT=\"{clean_s}\" && MSG=\"{msg_s}\" && printf 'feat: x\\n\\nCo-Authored-By: Claude <noreply@anthropic.com>\\n' > \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{clean_s}\" && MSG=\"{msg_s}\" && printf 'feat: x\\n\\nCo-Authored-By: Claude <noreply@anthropic.com>\\n' | tee \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{clean_s}\" && MSG=\"{msg_s}\" && printf 'feat: x\\n\\nCo-Authored-By: Claude <noreply@anthropic.com>\\n' > \"$MSG\" && git -C \"$WT\" commit --file=\"$MSG\""
        ),
    ] {
        let (ok, reason) = agy_guardrails::commit_attribution::check_git_commit_attribution(
            &dirty_write_cmd,
            &outer,
        );
        assert!(
            !ok,
            "expected pending dirty write `{dirty_write_cmd}` to block"
        );
        assert!(
            reason.contains("AI Co-Authored-By trailer"),
            "expected AI Co-Authored-By trailer reason for `{dirty_write_cmd}`, got: {reason}"
        );
    }

    // 2. Disk has dirty old msg: overwrite (>), overwrite-then-append (> then >>), and subshell overwrite all allow;
    //    append-only (>>, tee -a) and conditional-bypass overwrite still inspect disk and block.
    fs::write(
        &msg_file,
        "feat: old\n\nCo-Authored-By: Claude <noreply@anthropic.com>\n",
    )
    .expect("write dirty disk");

    for clean_overwrite in [
        format!(
            "WT=\"{clean_s}\" && MSG=\"{msg_s}\" && printf 'feat: clean\\n' > \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{clean_s}\" && MSG=\"{msg_s}\" && printf 'feat: clean\\n' > \"$MSG\" && printf '\\nbody line\\n' >> \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{clean_s}\" && MSG=\"{msg_s}\" && (printf 'feat: clean\\n' > \"$MSG\") && git -C \"$WT\" commit -F \"$MSG\""
        ),
    ] {
        let (ok, reason) = agy_guardrails::commit_attribution::check_git_commit_attribution(
            &clean_overwrite,
            &outer,
        );
        assert!(
            ok,
            "expected clean overwrite `{clean_overwrite}` to pass: {reason}"
        );
    }

    for stale_disk_must_block in [
        format!(
            "WT=\"{clean_s}\" && MSG=\"{msg_s}\" && printf 'extra\\n' >> \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{clean_s}\" && MSG=\"{msg_s}\" && printf 'extra\\n' | tee -a \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{clean_s}\" && MSG=\"{msg_s}\" && (test -f /nonexistent && printf 'feat: clean\\n' > \"$MSG\"); git -C \"$WT\" commit -F \"$MSG\""
        ),
    ] {
        let (ok, reason) = agy_guardrails::commit_attribution::check_git_commit_attribution(
            &stale_disk_must_block,
            &outer,
        );
        assert!(
            !ok,
            "expected append-only or bypassed overwrite `{stale_disk_must_block}` to block on dirty disk"
        );
        assert!(
            reason.contains("AI Co-Authored-By trailer"),
            "expected AI Co-Authored-By trailer reason, got: {reason}"
        );
    }

    // 3. Unresolved -F / --file / --file= paths fail closed via block_commit.
    for unresolved_msg_cmd in [
        format!("git -C \"{clean_s}\" commit -F \"$UNK\""),
        format!("git -C \"{clean_s}\" commit -F \"${{UNK}}\""),
        format!("git -C \"{clean_s}\" commit --file=\"/tmp/$UNK/m.txt\""),
    ] {
        let (ok, reason) = agy_guardrails::commit_attribution::check_git_commit_attribution(
            &unresolved_msg_cmd,
            &outer,
        );
        assert!(
            !ok,
            "unresolved message path `{unresolved_msg_cmd}` must block"
        );
        assert!(
            reason.contains("unresolved `-F`/`--file` path"),
            "expected unresolved -F/--file reason, got: {reason}"
        );
    }

    // 4. Mid-path unresolved variables in cd / -C / --git-dir / --work-tree block in BOTH gates.
    for midpath_cmd in [
        "cd \"/tmp/$UNK/r\" && git commit -m \"feat: x\"".to_string(),
        "git -C \"/tmp/$UNK/r\" commit -m \"feat: x\"".to_string(),
        "git --git-dir=\"/tmp/$UNK/.git\" --work-tree=\"/tmp/$UNK\" commit -m \"feat: x\""
            .to_string(),
    ] {
        let (ok_sec, _) =
            agy_guardrails::commit_secrets::check_git_commit_command(&midpath_cmd, &clean_repo);
        assert!(
            !ok_sec,
            "commit_secrets must block mid-path unresolved `{midpath_cmd}`"
        );
        let (ok_attr, _) = agy_guardrails::commit_attribution::check_git_commit_attribution(
            &midpath_cmd,
            &clean_repo,
        );
        assert!(
            !ok_attr,
            "commit_attribution must block mid-path unresolved `{midpath_cmd}`"
        );
    }

    // 5. Fully determined absolute target overrides prior unknown cwd in BOTH gates.
    let clean_gd = clean_repo.join(".git").display().to_string();
    for abs_override in [
        format!("cd \"$UNK\" && git -C \"{clean_s}\" commit -m \"feat: clean\""),
        format!(
            "cd \"$UNK\" && git --git-dir=\"{clean_gd}\" --work-tree=\"{clean_s}\" commit -m \"feat: clean\""
        ),
    ] {
        let (ok_sec, reason_sec) =
            agy_guardrails::commit_secrets::check_git_commit_command(&abs_override, &outer);
        assert!(
            ok_sec,
            "commit_secrets must allow abs override `{abs_override}`: {reason_sec}"
        );
        let (ok_attr, reason_attr) =
            agy_guardrails::commit_attribution::check_git_commit_attribution(&abs_override, &outer);
        assert!(
            ok_attr,
            "commit_attribution must allow abs override `{abs_override}`: {reason_attr}"
        );
    }

    let _ = fs::remove_dir_all(&base);
}
