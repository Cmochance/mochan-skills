use std::collections::HashMap;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use worktree_guard::evaluate_payload;
use worktree_guard::no_verify::check_git_no_verify;
use wt_core::config::default_config;

fn eval_cmd(cmd: &str) -> (bool, String) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let cfg_path = std::env::temp_dir().join(format!(
        "wt-noverify-cfg-{}-{nanos}.json",
        std::process::id()
    ));
    let mut cfg = default_config();
    cfg["guard"]["block_no_verify"] = json!(true);
    fs::write(&cfg_path, serde_json::to_string(&cfg).expect("serialize")).expect("write cfg");

    let val = json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": cmd }
        },
        "cwd": "/tmp"
    });
    let payload: &Map<String, Value> = val.as_object().expect("obj");
    let res = evaluate_payload(payload, Some(&cfg_path));
    let _ = fs::remove_file(&cfg_path);
    res
}

#[test]
fn blocks_long_no_verify_and_prefixes() {
    for cmd in [
        "git commit --no-verify -m 'fix'",
        "git commit --no-veri -m 'fix'",
        "git commit --no-v -m 'fix'",
        "git push --no-verify origin main",
        "git push --force-with-lease --no-verify origin feat",
        "git merge --no-verify feat",
        "git rebase --no-verify main",
        "git cherry-pick --no-verify abc123",
        "git am --no-verify patch.mbox",
        "git am --no-ver patch.mbox",
        "git am --no-v patch.mbox",
    ] {
        let (ok, reason) = eval_cmd(cmd);
        assert!(!ok, "expected deny for `{cmd}`, got allow ({reason})");
    }
}

#[test]
fn blocks_commit_short_flag_clusters_but_allows_value_swallowed_n() {
    for blocked in [
        "git commit -n -m 'msg'",
        "git commit -an -m 'msg'",
        "git commit -anm 'msg'",
        "git commit -sn -m 'msg'",
        "git commit -vn -m 'msg'",
    ] {
        let (ok, _) = eval_cmd(blocked);
        assert!(!ok, "expected deny for `{blocked}`");
    }

    for allowed in [
        "git commit -m '--no-verify'",
        "git commit -mn",
        "git commit -tn -m 'msg'",
        "git commit -uno -m 'msg'",
        "git commit -Skeyn -m 'msg'",
        "git commit --mes --no-verify",
        "git commit --trailer --no-verify -m 'msg'",
        "git push -o --no-verify origin feat",
        "git commit -m 'ok' -- --no-verify",
    ] {
        let (ok, reason) = eval_cmd(allowed);
        assert!(ok, "false positive on `{allowed}`: {reason}");
    }
}

#[test]
fn blocks_am_short_flag_clusters_and_preserves_non_bypass_subcmds() {
    for blocked in [
        "git am -n patch.mbox",
        "git am -sn patch.mbox",
        "git am -3n patch.mbox",
        "git am -mn patch.mbox",
        "git am -cn patch.mbox",
        "git am -un patch.mbox",
        "git am -kn patch.mbox",
        "git am -qn patch.mbox",
        "git am -in patch.mbox",
        "git am -rn patch.mbox",
        "git am -m -n patch.mbox",
        "git am -c -n patch.mbox",
        "git am -u -n patch.mbox",
        "git am -np1 patch.mbox",
        "git am -nC1 patch.mbox",
        "git am -nSkey patch.mbox",
        "git am -S -n patch.mbox",
        "git am -sS -n patch.mbox",
        "git am -sSC -n patch.mbox",
        "git am -sSp -n patch.mbox",
        "git am -p1 -n patch.mbox",
        "git am -C1 -n patch.mbox",
        "git am -sp 1 -n patch.mbox",
        "git am -sC 1 -n patch.mbox",
        "git am --directory=foo -n patch.mbox",
        "git am --no-directory -n patch.mbox",
        "git am --resolved -n patch.mbox",
        "git am --continue -n",
        "git -C /tmp/repo am -sn patch.mbox",
        "echo 'git am -sn patch.mbox' | sh",
        "eval 'git am -mn patch.mbox'",
    ] {
        let (ok, reason) = eval_cmd(blocked);
        assert!(!ok, "expected deny for `{blocked}`, got allow ({reason})");
    }

    let (ok, reason) = eval_cmd("git am -n patch.mbox");
    assert!(!ok);
    assert!(
        reason.contains("pre-applypatch/applypatch-msg"),
        "expected am hook message, got: {reason}"
    );

    for allowed in [
        "git cherry-pick -n abc123",
        "git cherry-pick -sn abc123",
        "git merge -n feat",
        "git rebase -n main",
        "git push -n origin feat",
        "git am -pn patch.mbox",
        "git am -Cn patch.mbox",
        "git am -spn patch.mbox",
        "git am -sCn patch.mbox",
        "git am -p -n patch.mbox",
        "git am -C -n patch.mbox",
        "git am -sp -n patch.mbox",
        "git am -sC -n patch.mbox",
        "git am -Skeyn patch.mbox",
        "git am -sSkeyn patch.mbox",
        "git am -s -3 patch.mbox",
        "git am --directory -n patch.mbox",
        "git am --exclude -n patch.mbox",
        "git am --include -n patch.mbox",
        "git am --whitespace -n patch.mbox",
        "git am --quoted-cr -n patch.mbox",
        "git am --resolvemsg -n patch.mbox",
        "git am --resolvemsg '--no-verify' patch.mbox",
        "git am --patch-format -n patch.mbox",
        "git am --empty -n patch.mbox",
        "git am -- -n",
        "git am -- --no-verify",
    ] {
        let (ok, reason) = eval_cmd(allowed);
        assert!(ok, "false positive on `{allowed}`: {reason}");
    }
}

#[test]
fn blocks_git_config_hook_redirect_and_env_bypass() {
    for blocked in [
        "git -c core.hooksPath=/dev/null commit -m 'msg'",
        "git -c CORE.HOOKSPATH=/tmp/empty push",
        "git -ccore.hooksPath=/dev/null commit -m 'msg'",
        "git --config-env=core.hooksPath=EMPTY commit -m 'msg'",
        "git -c include.path=/tmp/evil.gitconfig commit -m 'msg'",
        "git -c includeIf.gitdir:/tmp/.path=/tmp/evil commit -m 'msg'",
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/dev/null git commit -m 'msg'",
        "GIT_CONFIG_PARAMETERS=\"'core.hooksPath=/dev/null'\" git commit -m 'msg'",
    ] {
        let (ok, _) = eval_cmd(blocked);
        assert!(!ok, "expected deny for `{blocked}`");
    }
}

#[test]
fn blocks_piped_shell_alias_export_octal_and_inline_self_exempt() {
    for blocked in [
        "echo 'git commit --no-verify -m hi' | sh",
        "printf '%s %s\\n' 'git commit' '-anm hi' | bash",
        "printf 'git commit \\055\\055no-verify -m x\\n' | sh",
        "printf 'git commit \\x2dn -m x\\n' | sh",
        "git -c alias.ci='commit --no-verify' ci -m 'bypass'",
        "git -c 'alias.ci=!git commit --no-verify -m x' ci",
        "GIT_CONFIG_GLOBAL=/tmp/nohooks.cfg git commit -m 'bypass'",
        "export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/dev/null; git commit -m 'bypass'",
        "eval 'git commit --no-verify -m bypass'",
        "eval -- 'git commit --no-verify -m bypass'",
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.ci GIT_CONFIG_VALUE_0='commit --no-verify' git ci -m 'bypass'",
        "FOO='commit --no-verify' git --config-env=alias.ci=FOO ci -m 'bypass'",
        "FOO='!git commit --no-verify -m x' git --config-env alias.ci=FOO ci",
        "GIT_CONFIG_PARAMETERS=\"'alias.ci=commit --no-verify'\" git ci -m 'bypass'",
        // Inline AGY_ALLOW_NO_VERIFY=1 in command line must NOT allow self-exemption
        "AGY_ALLOW_NO_VERIFY=1 git commit --no-verify -m 'self-bypass'",
    ] {
        let (ok, _) = eval_cmd(blocked);
        assert!(!ok, "expected deny for `{blocked}`");
    }

    // Confirm seg_env AGY_ALLOW_NO_VERIFY is ignored by check_git_no_verify directly
    let mut env = HashMap::new();
    env.insert("AGY_ALLOW_NO_VERIFY".to_string(), "1".to_string());
    let toks: Vec<String> = ["git", "commit", "--no-verify", "-m", "ok"]
        .into_iter()
        .map(String::from)
        .collect();
    let (ok, _) = check_git_no_verify(&toks, &env);
    assert!(!ok, "inline seg_env AGY_ALLOW_NO_VERIFY must be ignored");
}

#[test]
fn blocks_quoted_escaped_alias_and_dashed_git_subcmd_bypasses() {
    for blocked in [
        // S1: quoted / escaped alias.* values via -c and GIT_CONFIG_KEY_*
        r#"git -c 'alias.x="am"' x -n patch.mbox"#,
        r#"git -c "alias.x='am'" x -n patch.mbox"#,
        r#"git -c 'alias.x=a\m' x -n patch.mbox"#,
        r#"git -calias.x='"am"' x -n patch.mbox"#,
        r#"git -c 'alias.x="commit"' x -n -m bypass"#,
        r#"GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.x GIT_CONFIG_VALUE_0='"am"' git x -n patch.mbox"#,
        // S2: dashed git-<subcmd> binaries (bare, full exec-path, macOS case-variant)
        "git-am -n patch.mbox",
        "git-am -sn patch.mbox",
        "/Applications/Xcode.app/Contents/Developer/usr/libexec/git-core/git-am -n patch.mbox",
        "/usr/libexec/git-core/GIT-AM -mn patch.mbox",
        "/Applications/Xcode.app/Contents/Developer/usr/libexec/git-core/GIT-WORKTREE commit -n -m bypass",
        "/Applications/Xcode.app/Contents/Developer/usr/libexec/git-core/GIT-AM -c core.hooksPath=/dev/null commit -m bypass",
        "/Applications/Xcode.app/Contents/Developer/usr/libexec/git-core/GIT-BRANCH commit -n -m bypass",
        "/Applications/Xcode.app/Contents/Developer/usr/libexec/git-core/GIT-STATUS commit -n -m bypass",
        "/Applications/Xcode.app/Contents/Developer/usr/libexec/git-core/Git-am commit --no-verify -m bypass",
        "/Applications/Xcode.app/Contents/Developer/usr/libexec/git-core/git-commit -n -m bypass",
        "git-commit --no-verify -m bypass",
        "git-push --no-verify origin main",
        "git-cherry-pick --no-verify abc123",
    ] {
        let (ok, reason) = eval_cmd(blocked);
        assert!(!ok, "expected deny for `{blocked}`, got allow ({reason})");
    }

    for allowed in [
        // Non-alias -c on git am must remain allowed
        "git -c color.ui=always am patch.mbox",
        // Dashed git-<subcmd> non-bypass forms must remain allowed
        "git-am -pn patch.mbox",
        "git-am -Skeyn patch.mbox",
        "git-am -C 1 patch.mbox",
        "git-commit -c HEAD",
        "git-cherry-pick -n abc123",
        // Third-party / non-guarded git-* helpers must not trigger false positives
        "git-lfs pull",
        "GIT_CONFIG_GLOBAL=/tmp/custom.cfg git-lfs pull",
        "git-credential-osxkeychain get",
    ] {
        let (ok, reason) = eval_cmd(allowed);
        assert!(ok, "false positive on `{allowed}`: {reason}");
    }
}
