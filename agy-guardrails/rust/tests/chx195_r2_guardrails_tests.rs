//! CHX-195 PR 2/2 R1 review-fix adversarial & regression tests (F1..F6).

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use agy_guardrails::commit_attribution::check_git_commit_attribution;
use agy_guardrails::commit_secrets::check_git_commit_command;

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
        // SAFETY: guarded by `env_lock()` in tests.
        unsafe { std::env::set_var(key, val) };
        Self { key, prev }
    }

    fn remove(key: &'static str) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: guarded by `env_lock()` in tests.
        unsafe { std::env::remove_var(key) };
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: guarded by `env_lock()` in tests.
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn make_temp_dir(label: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "agy-guardrails-chx195-r2-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).expect("mkdir temp dir");
    p
}

fn init_repo(dir: &Path, email: &str) {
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
            .expect("git");
        assert!(st.success(), "git {:?} failed", args);
    }
    fs::write(dir.join("base.txt"), "ok\n").expect("write base");
    for args in [
        &["add", "base.txt"][..],
        &["commit", "-q", "-m", "init"][..],
    ] {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git");
        assert!(st.success(), "git {:?} failed", args);
    }
    if email != "alice@example.com" {
        let st = Command::new("git")
            .args(["config", "user.email", email])
            .current_dir(dir)
            .status()
            .expect("git config email");
        assert!(st.success(), "git config user.email failed");
    }
}

fn stage_secret(repo: &Path) {
    let fake_live = format!("{}{}", "sk-ant-api03-", "1234567890abcdef1234567890");
    fs::write(
        repo.join("leak.ts"),
        format!("export const k = \"{fake_live}\";\n"),
    )
    .expect("write leak");
    let st = Command::new("git")
        .args(["add", "leak.ts"])
        .current_dir(repo)
        .status()
        .expect("git add");
    assert!(st.success());
}

#[test]
fn f1_pending_write_completeness_heredoc_herestring_unknown_alias_and_fail_branch() {
    let _lock = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _unset_attr = EnvGuard::remove("AGY_ALLOW_AI_ATTRIBUTION");

    let base = make_temp_dir("f1");
    let outer = base.join("outer");
    fs::create_dir_all(&outer).unwrap();
    let repo = base.join("clean");
    init_repo(&repo, "alice@example.com");
    let wt = repo.display().to_string();

    let msg = base.join("msg.txt");
    let tmp_copy = base.join("tmp.txt");
    let msg_s = msg.display().to_string();
    let tmp_s = tmp_copy.display().to_string();

    // 1. Dirty disk $MSG: incomplete overwrites / mutators / direct `-F - < $MSG` / unsupported printf formats must block!
    let dirty_body = "feat: old\n\nCo-Authored-By: Claude <noreply@anthropic.com>\n";
    fs::write(&msg, dirty_body).unwrap();
    fs::write(&tmp_copy, dirty_body).unwrap();

    for must_block in [
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && TMP=\"{tmp_s}\" && cp \"$MSG\" \"$TMP\" && printf 'header\\n' > \"$MSG\" && cat \"$TMP\" >> \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && TMP=\"{tmp_s}\" && cat < \"$TMP\" > \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && printf 'feat: clean\\n' > \"$MSG\" && sed -i '' 's/clean/dirty/' \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!("WT=\"{wt}\" && MSG=\"{msg_s}\" && git -C \"$WT\" commit -F - < \"$MSG\""),
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && printf '%-40s\\n' 'feat: header' > \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && printf '\\x43o-Authored-By: Claude <noreply@anthropic.com>\\n' > \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && SAVED=\"$(cat \"$MSG\")\" && printf '%s\\n' \"$SAVED\" > \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
    ] {
        let (ok, reason) = check_git_commit_attribution(&must_block, &outer);
        assert!(!ok, "F1 expected block for `{must_block}`, got allowed");
        assert!(
            reason.contains("BLOCKED `git commit`"),
            "unexpected reason: {reason}"
        );
    }

    // 2. Clean disk $MSG with empty pending_files: write to unresolved alias blocks with specific reason;
    //    subsequent definite complete overwrite on $MSG recovers $MSG alone.
    fs::write(&msg, "feat: clean disk\n").unwrap();
    for alias_write in [
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && printf 'feat: x\\n\\nCo-Authored-By: Claude <noreply@anthropic.com>\\n' > \"$UNBOUND_ALIAS\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && > \"$UNBOUND_ALIAS\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && A=1 > \"$UNBOUND_ALIAS\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
    ] {
        let (ok, reason) = check_git_commit_attribution(&alias_write, &outer);
        assert!(!ok, "F1 alias write must block: `{alias_write}`");
        assert!(
            reason.contains("after write to unresolved path"),
            "expected unresolved-path write reason for `{alias_write}`, got: {reason}"
        );
    }

    // Definite complete overwrite on $MSG after unresolved alias write recovers $MSG.
    for recovered in [
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && > \"$UNBOUND_ALIAS\" && printf 'feat: clean\\n' > \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && > \"$UNBOUND_ALIAS\" && : > \"$MSG\" && printf 'feat: clean\\n' >> \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && > \"$UNBOUND_ALIAS\" && > \"$MSG\" && printf 'feat: clean\\n' >> \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
        ),
    ] {
        let (ok, reason) = check_git_commit_attribution(&recovered, &outer);
        assert!(
            ok,
            "F1 definite complete overwrite must recover `$MSG`: `{recovered}` -> {reason}"
        );
    }

    // 3. Here-string & unquoted heredoc expand static vars; quoted heredoc preserves literal `$TR`.
    let hs_dirty = format!(
        "WT=\"{wt}\" && MSG=\"{msg_s}\" && TR=\"Co-Authored-By: Claude <noreply@anthropic.com>\" && cat <<< \"$TR\" > \"$MSG\" && git -C \"$WT\" commit -F \"$MSG\""
    );
    let (ok_hs, reason_hs) = check_git_commit_attribution(&hs_dirty, &outer);
    assert!(!ok_hs, "here-string var expansion must catch AI trailer");
    assert!(
        reason_hs.contains("AI Co-Authored-By trailer"),
        "got: {reason_hs}"
    );

    let hd_unquoted = format!(
        "WT=\"{wt}\" && MSG=\"{msg_s}\" && TR=\"Co-Authored-By: Claude <noreply@anthropic.com>\" && cat <<EOF > \"$MSG\"\nfeat: x\n$TR\nEOF\ngit -C \"$WT\" commit -F \"$MSG\""
    );
    let (ok_hdu, reason_hdu) = check_git_commit_attribution(&hd_unquoted, &outer);
    assert!(
        !ok_hdu,
        "unquoted heredoc var expansion must catch AI trailer"
    );
    assert!(
        reason_hdu.contains("AI Co-Authored-By trailer"),
        "got: {reason_hdu}"
    );

    let hd_quoted = format!(
        "WT=\"{wt}\" && MSG=\"{msg_s}\" && TR=\"Co-Authored-By: Claude <noreply@anthropic.com>\" && cat <<'EOF' > \"$MSG\"\nfeat: discuss $TR\nEOF\ngit -C \"$WT\" commit -F \"$MSG\""
    );
    let (ok_hdq, reason_hdq) = check_git_commit_attribution(&hd_quoted, &outer);
    assert!(
        ok_hdq,
        "single-quoted heredoc literal `$TR` must be allowed: {reason_hdq}"
    );

    // 4. Read-only dirty $MSG: failed overwrite `|| git commit -F "$MSG"` must re-check disk!
    fs::write(&msg, dirty_body).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&msg, fs::Permissions::from_mode(0o444)).unwrap();

    for fail_branch in [
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && printf 'feat: clean\\n' > \"$MSG\" || git -C \"$WT\" commit -F \"$MSG\""
        ),
        format!(
            "WT=\"{wt}\" && MSG=\"{msg_s}\" && > \"$MSG\" || git -C \"$WT\" commit -F \"$MSG\""
        ),
    ] {
        let (ok, reason) = check_git_commit_attribution(&fail_branch, &outer);
        assert!(
            !ok,
            "failed overwrite || branch must inspect dirty disk: `{fail_branch}`"
        );
        assert!(
            reason.contains("AI Co-Authored-By trailer"),
            "expected AI Co-Authored-By trailer on || branch, got: {reason}"
        );
    }

    #[cfg(unix)]
    let _ = fs::set_permissions(&msg, fs::Permissions::from_mode(0o644));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn f2_env_split_string_quote_aware_expansion_and_parent_isolation() {
    let _lock = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _unset_attr = EnvGuard::remove("AGY_ALLOW_AI_ATTRIBUTION");
    let _unset_sec = EnvGuard::remove("AGY_ALLOW_COMMIT_SECRETS");

    let base = make_temp_dir("f2");
    let outer = base.join("outer");
    fs::create_dir_all(&outer).unwrap();
    let clean = base.join("clean");
    init_repo(&clean, "alice@example.com");
    let dirty = base.join("dirty");
    init_repo(&dirty, "alice@example.com");
    stage_secret(&dirty);

    let clean_s = clean.display().to_string();
    let dirty_s = dirty.display().to_string();

    // 1. `env -S` with unquoted inner `${...}` must be flagged unresolved across -F, identity env, -C, and git add.
    let (ok_f, reason_f) = check_git_commit_attribution(
        &format!("MSG_ENV=/tmp/x env -S 'git -C \"{clean_s}\" commit -F \"${{MSG_ENV}}\"'"),
        &outer,
    );
    assert!(!ok_f, "env -S unresolved -F must block");
    assert!(
        reason_f.contains("unresolved `-F`/`--file` path"),
        "got: {reason_f}"
    );

    let (ok_id, reason_id) = check_git_commit_attribution(
        &format!(
            "IDENT_ENV=noreply@anthropic.com env -S 'GIT_AUTHOR_EMAIL=${{IDENT_ENV}} git -C \"{clean_s}\" commit -m ok'"
        ),
        &outer,
    );
    assert!(!ok_id, "env -S unresolved identity env must block");
    assert!(
        reason_id.contains("ambiguous or unresolved commit identity"),
        "got: {reason_id}"
    );

    let (ok_c, reason_c) = check_git_commit_command(
        &format!("DIRTY_REPO=\"{dirty_s}\" env -S 'git -C \"${{DIRTY_REPO}}\" commit -m ok'"),
        &outer,
    );
    assert!(!ok_c, "env -S unresolved -C must block");
    assert!(
        reason_c.contains("unresolved working directory"),
        "got: {reason_c}"
    );

    // Untracked secret added via `env -S 'git add "${SEC}"'` must trigger add_all and catch secret.
    let add_repo = base.join("add-repo");
    init_repo(&add_repo, "alice@example.com");
    let fake_live = format!("{}{}", "sk-ant-api03-", "abcdef1234567890abcdef1234");
    fs::write(
        add_repo.join("secret.env"),
        format!("API_KEY={fake_live}\n"),
    )
    .unwrap();
    let (ok_add, reason_add) = check_git_commit_command(
        "SEC=secret.env env -S 'git add \"${SEC}\"' && git commit -m ok",
        &add_repo,
    );
    assert!(
        !ok_add,
        "env -S git add unresolved pathspec must scan untracked secret"
    );
    assert!(
        reason_add.contains("Anthropic API key"),
        "got: {reason_add}"
    );

    // 2. Inner single-quoted `env -S "'GIT_AUTHOR_EMAIL=...' git ..."` is consumed by `env` child,
    //    while `env -S "'WT=/nonexistent' true"` must NEVER leak into parent shell `WT`.
    let (ok_inner_q, reason_inner_q) = check_git_commit_attribution(
        &format!(
            "WT=\"{clean_s}\" && env -S \"'GIT_AUTHOR_EMAIL=noreply@anthropic.com' git -C \\\"$WT\\\" commit -m ok\""
        ),
        &outer,
    );
    assert!(
        !ok_inner_q,
        "env -S inner single-quoted GIT_AUTHOR_EMAIL must be caught"
    );
    assert!(
        reason_inner_q.contains("AI author/committer email"),
        "got: {reason_inner_q}"
    );

    let (ok_iso, reason_iso) = check_git_commit_command(
        &format!(
            "WT=\"{clean_s}\" && env -S \"'WT=/nonexistent' true\" && git -C \"$WT\" commit -m ok"
        ),
        &outer,
    );
    assert!(
        ok_iso,
        "env -S inner assignment must NOT pollute parent shell WT: {reason_iso}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn f3_f4_f5_tristate_vars_append_builtins_single_key_recovery_and_subprocess_isolation() {
    let _lock = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _unset_attr = EnvGuard::remove("AGY_ALLOW_AI_ATTRIBUTION");
    let _unset_sec = EnvGuard::remove("AGY_ALLOW_COMMIT_SECRETS");

    let base = make_temp_dir("f345");
    let outer = base.join("outer");
    fs::create_dir_all(&outer).unwrap();
    let clean = base.join("clean");
    init_repo(&clean, "alice@example.com");
    let dirty = base.join("dirty");
    init_repo(&dirty, "alice@example.com");
    stage_secret(&dirty);
    let ai_repo = base.join("ai-repo");
    init_repo(&ai_repo, "noreply@anthropic.com");

    let clean_s = clean.display().to_string();
    let clean_gd = clean.join(".git").display().to_string();
    let dirty_s = dirty.display().to_string();
    let dirty_gd = dirty.join(".git").display().to_string();

    // 1. F3: Dynamic unset / env -u in dirty repo (commit_secrets) & AI repo (commit_attribution),
    //    and `unset -f` must NOT drop exported identity variable.
    let dyn_unset_sec = format!(
        "export GIT_DIR=\"{clean_gd}\" GIT_WORK_TREE=\"{clean_s}\" && D1=$(echo GIT_DIR) && D2=$(echo GIT_WORK_TREE) && unset $D1 $D2 && git commit -m leak"
    );
    assert!(
        !check_git_commit_command(&dyn_unset_sec, &dirty).0,
        "dynamic unset of GIT_DIR/GIT_WORK_TREE must block"
    );

    let dyn_env_u_sec = format!(
        "export GIT_DIR=\"{clean_gd}\" GIT_WORK_TREE=\"{clean_s}\" && D1=$(echo GIT_DIR) && D2=$(echo GIT_WORK_TREE) && env -u \"$D1\" -u \"$D2\" git commit -m leak"
    );
    assert!(
        !check_git_commit_command(&dyn_env_u_sec, &dirty).0,
        "dynamic env -u must block"
    );

    let clean_four = "export GIT_AUTHOR_NAME=Alice GIT_AUTHOR_EMAIL=alice@example.com GIT_COMMITTER_NAME=Alice GIT_COMMITTER_EMAIL=alice@example.com";
    assert!(
        !check_git_commit_attribution(
            &format!("{clean_four} && D=$(echo GIT_AUTHOR_EMAIL) && unset $D && git commit -m ok"),
            &ai_repo,
        )
        .0,
        "dynamic unset after four clean exports must block on AI repo"
    );
    assert!(
        !check_git_commit_attribution(
            &format!(
                "{clean_four} && D=$(echo GIT_AUTHOR_EMAIL) && env -u \"$D\" git commit -m ok"
            ),
            &ai_repo,
        )
        .0,
        "dynamic env -u after four clean exports must block on AI repo"
    );
    assert!(
        !check_git_commit_attribution(
            "export GIT_AUTHOR_EMAIL=noreply@anthropic.com && unset -f GIT_AUTHOR_EMAIL && git commit -m ok",
            &clean,
        )
        .0,
        "`unset -f` only unsets functions and must NOT remove exported GIT_AUTHOR_EMAIL"
    );

    // 2. F4: Tri-state dynamic export, bare export preserving export attr, and `export "$UNBOUND"`.
    for sec_cmd in [
        "GIT_DIR=\"$(echo /x)\" && export GIT_DIR && git commit -m x".to_string(),
        "export GIT_DIR=\"$UNK\" && export GIT_DIR && git commit -m x".to_string(),
        format!("export GIT_DIR && GIT_DIR=\"{dirty_gd}\" && git commit -m x"),
        "export \"$UNBOUND\" && git commit -m x".to_string(),
    ] {
        assert!(
            !check_git_commit_command(&sec_cmd, &clean).0,
            "F4 commit_secrets must block `{sec_cmd}`"
        );
    }
    for attr_cmd in [
        "GIT_AUTHOR_EMAIL=\"$(echo x)\" && export GIT_AUTHOR_EMAIL && git commit -m x".to_string(),
        "export GIT_AUTHOR_EMAIL=\"$UNK\" && export GIT_AUTHOR_EMAIL && git commit -m x"
            .to_string(),
        "export GIT_AUTHOR_EMAIL && GIT_AUTHOR_EMAIL=\"noreply@anthropic.com\" && git commit -m x"
            .to_string(),
        "export \"$UNBOUND\" && git commit -m x".to_string(),
    ] {
        assert!(
            !check_git_commit_attribution(&attr_cmd, &clean).0,
            "F4 commit_attribution must block `{attr_cmd}`"
        );
    }

    // 3. F4 Single-key dynamic export recovery + host env fallback blocking:
    {
        let _host_ae = EnvGuard::set("GIT_AUTHOR_EMAIL", "alice@example.com");
        let _host_ce = EnvGuard::set("GIT_COMMITTER_EMAIL", "alice@example.com");

        // Still blocked when only ONE of the two dynamic identity keys is cleared!
        for partial_clear in [
            "export GIT_AUTHOR_EMAIL=\"$(echo x)\" && export GIT_COMMITTER_EMAIL=\"$(echo y)\" && unset GIT_AUTHOR_EMAIL && git commit -m ok",
            "export GIT_AUTHOR_EMAIL=\"$(echo x)\" && export GIT_COMMITTER_EMAIL=\"$(echo y)\" && export -n GIT_AUTHOR_EMAIL && git commit -m ok",
            "export GIT_AUTHOR_EMAIL=\"$(echo x)\" && export GIT_COMMITTER_EMAIL=\"$(echo y)\" && export GIT_AUTHOR_EMAIL=\"alice@example.com\" && git commit -m ok",
        ] {
            assert!(
                !check_git_commit_attribution(partial_clear, &clean).0,
                "clearing one dynamic key must NOT clear other dynamic key: `{partial_clear}`"
            );
        }

        // Allowed once BOTH dynamic keys are explicitly cleared or statically overwritten!
        for both_cleared in [
            "export GIT_AUTHOR_EMAIL=\"$(echo x)\" && export GIT_COMMITTER_EMAIL=\"$(echo y)\" && unset GIT_AUTHOR_EMAIL GIT_COMMITTER_EMAIL && git commit -m ok",
            "export GIT_AUTHOR_EMAIL=\"$(echo x)\" && export GIT_COMMITTER_EMAIL=\"$(echo y)\" && export GIT_AUTHOR_EMAIL=\"alice@example.com\" GIT_COMMITTER_EMAIL=\"alice@example.com\" && git commit -m ok",
        ] {
            let (ok, reason) = check_git_commit_attribution(both_cleared, &clean);
            assert!(
                ok,
                "clearing both dynamic keys on clean repo must allow `{both_cleared}`: {reason}"
            );
        }
    }

    // 4. F5: `+=` append assignment, `printf -v`, `declare -x`, `read`, `getopts`, `let`, `.`, `source`, `eval`,
    //    and subprocess isolation (`env declare ...` must NOT mutate parent shell `WT`).
    let append_to_dirty =
        format!("WT=\"{clean_s}\" && WT+=\"/../dirty\" && git -C \"$WT\" commit -m leak");
    let (ok_app_d, reason_app_d) = check_git_commit_command(&append_to_dirty, &outer);
    assert!(
        !ok_app_d,
        "WT+=/../dirty must resolve to dirty repo and catch secret"
    );
    assert!(
        reason_app_d.contains("Anthropic API key"),
        "got: {reason_app_d}"
    );

    assert!(
        !check_git_commit_command("WT+=\"/sub\" && git -C \"$WT\" commit -m x", &outer).0,
        "append on unbound WT must mark Dynamic and block"
    );

    for builtin_mut in [
        format!(
            "WT=\"{clean_s}\" && printf -v WT '%s' \"{dirty_s}\" && git -C \"$WT\" commit -m x"
        ),
        format!("WT=\"{clean_s}\" && read WT && git -C \"$WT\" commit -m x"),
        format!("WT=\"{clean_s}\" && getopts \"a:\" WT && git -C \"$WT\" commit -m x"),
        format!("WT=\"{clean_s}\" && let \"WT=1\" && git -C \"$WT\" commit -m x"),
        format!("WT=\"{clean_s}\" && . ./env.sh && git -C \"$WT\" commit -m x"),
        format!("WT=\"{clean_s}\" && source ./env.sh && git -C \"$WT\" commit -m x"),
        format!("WT=\"{clean_s}\" && eval \"$CMD\" && git -C \"$WT\" commit -m x"),
    ] {
        assert!(
            !check_git_commit_command(&builtin_mut, &outer).0,
            "F5 builtin mutation must invalidate WT: `{builtin_mut}`"
        );
    }

    let (ok_decl_ai, reason_decl_ai) = check_git_commit_attribution(
        "declare -x GIT_AUTHOR_EMAIL=noreply@anthropic.com && git commit -m ok",
        &clean,
    );
    assert!(!ok_decl_ai, "declare -x AI email must block");
    assert!(
        reason_decl_ai.contains("AI author/committer email"),
        "got: {reason_decl_ai}"
    );

    let (ok_subproc_iso, reason_subproc_iso) = check_git_commit_command(
        &format!("WT=\"{clean_s}\" && env declare WT=\"{dirty_s}\" && git -C \"$WT\" commit -m ok"),
        &outer,
    );
    assert!(
        ok_subproc_iso,
        "subprocess-wrapped `env declare` must NOT mutate parent WT: {reason_subproc_iso}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn f6_git_config_author_unresolved_last_prefix_wins_and_zero_fp() {
    let _lock = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _unset_attr = EnvGuard::remove("AGY_ALLOW_AI_ATTRIBUTION");

    let base = make_temp_dir("f6");
    let clean = base.join("clean");
    init_repo(&clean, "alice@example.com");

    // Host has clean CUSTOM_MAIL so we also prove lookup_env blocks host fallback when CUSTOM_MAIL is dynamic!
    let _host_cm = EnvGuard::set("CUSTOM_MAIL", "alice@example.com");

    for must_block in [
        "git -c \"user.email=$UNBOUND\" commit -m 'feat: ok'",
        "git -c \"$UNBOUND_CFG\" commit -m 'feat: ok'",
        "git -c include.path=\"$UNBOUND\" commit -m 'feat: ok'",
        "git commit --author=\"$UNBOUND\" -m 'feat: ok'",
        "git --config-env=user.email=\"$UNBOUND\" commit -m 'feat: ok'",
        "export CUSTOM_MAIL=\"$(echo noreply@anthropic.com)\" && git --config-env=user.email=CUSTOM_MAIL commit -m 'feat: ok'",
        "CUSTOM_MAIL=\"$UNBOUND\" git --config-env=user.email=CUSTOM_MAIL commit -m 'feat: ok'",
        "git --config-env=user.email=MISSING_VAR commit -m 'feat: ok'",
    ] {
        let (ok, reason) = check_git_commit_attribution(must_block, &clean);
        assert!(!ok, "F6 must block `{must_block}`, got allowed");
        assert!(
            reason.contains("BLOCKED `git commit`"),
            "unexpected reason for `{must_block}`: {reason}"
        );
    }

    // Last static prefix assignment clears prior dynamic flag; static non-identity `-c` has zero FP.
    for must_allow in [
        "CUSTOM_MAIL=\"$UNBOUND\" CUSTOM_MAIL=\"alice@example.com\" git --config-env=user.email=CUSTOM_MAIL commit -m 'feat: clean'",
        "git -c core.editor=\"$EDITOR\" commit -m 'feat: clean'",
        "git -ccore.editor=\"$EDITOR\" commit -m 'feat: clean'",
    ] {
        let (ok, reason) = check_git_commit_attribution(must_allow, &clean);
        assert!(ok, "F6 must allow `{must_allow}`, got: {reason}");
    }

    let _ = fs::remove_dir_all(&base);
}
