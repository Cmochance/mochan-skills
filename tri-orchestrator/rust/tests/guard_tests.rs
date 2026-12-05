use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tri_readonly_guard::shell::{is_safe_readonly_shell, shlex_split, strip_safe_redirections};
use tri_readonly_guard::{Decision, evaluate_raw};

fn eval(payload: &Value, access: Option<&str>, child: Option<&str>) -> Decision {
    let bytes = serde_json::to_vec(payload).expect("serialize test payload");
    evaluate_raw(&bytes, access, child)
}

#[test]
fn fail_closed_on_malformed_inputs_in_readonly_mode() {
    assert!(matches!(
        evaluate_raw(&[0xff, 0xfe, 0x00], Some("readonly"), None),
        Decision::Deny(_)
    ));
    assert_eq!(
        evaluate_raw(&[0xff, 0xfe, 0x00], None, None),
        Decision::Allow
    );

    assert!(matches!(
        evaluate_raw(b"{not valid json", Some("readonly"), None),
        Decision::Deny(_)
    ));
    assert_eq!(
        evaluate_raw(b"{not valid json", None, None),
        Decision::Allow
    );

    for raw in [b"[]".as_slice(), b"123", b"\"str\"", b"true", b"null"] {
        assert!(matches!(
            evaluate_raw(raw, Some("readonly"), None),
            Decision::Deny(_)
        ));
        assert_eq!(evaluate_raw(raw, None, None), Decision::Allow);
    }

    assert!(matches!(
        evaluate_raw(b"   ", Some("readonly"), None),
        Decision::Deny(_)
    ));
    assert_eq!(evaluate_raw(b"   ", None, None), Decision::Allow);

    // Non-object toolCall and non-object args
    let bad_shape = json!({ "toolCall": "not-an-object" });
    assert!(matches!(
        eval(&bad_shape, Some("readonly"), None),
        Decision::Deny(_)
    ));
    let bad_args = json!({ "toolCall": { "name": "run_command", "args": "nope" } });
    assert!(matches!(
        eval(&bad_args, Some("readonly"), None),
        Decision::Deny(_)
    ));
}

#[test]
fn native_orchestrator_blocks_only_tri_router_when_not_child() {
    let direct_tool = json!({
        "modelName": "Orchestrator (Gemini 4)",
        "toolCall": { "name": "mcp_tri-router_neon_coder", "args": {} }
    });
    assert!(matches!(eval(&direct_tool, None, None), Decision::Deny(_)));
    assert_eq!(eval(&direct_tool, None, Some("1")), Decision::Allow);

    let underscore_tool = json!({
        "modelName": "orchestrator-preview",
        "toolCall": { "name": "tri_router_analyze", "args": {} }
    });
    assert!(matches!(
        eval(&underscore_tool, None, None),
        Decision::Deny(_)
    ));

    // F18: call_mcp_tool matches both tri-router and tri_router, including fallback from empty ServerName
    for args in [
        json!({ "ServerName": "tri-router", "ToolName": "neon_analyze" }),
        json!({ "serverName": "TRI-ROUTER", "toolName": "carbon_reviewer" }),
        json!({ "ServerName": "tri_router", "ToolName": "dispatch" }),
        json!({ "ServerName": "", "serverName": "tri-router", "ToolName": "dispatch" }),
    ] {
        let p = json!({
            "modelName": "Orchestrator",
            "toolCall": { "name": "call_mcp_tool", "args": args }
        });
        assert!(matches!(eval(&p, None, None), Decision::Deny(_)));
    }

    let other_mcp = json!({
        "modelName": "Orchestrator",
        "toolCall": {
            "name": "call_mcp_tool",
            "args": { "ServerName": "linear", "ToolName": "get_issue" }
        }
    });
    assert_eq!(eval(&other_mcp, None, None), Decision::Allow);

    let hydrogen = json!({
        "modelName": "Gemini 4 Hydrogen (Medium)",
        "toolCall": {
            "name": "call_mcp_tool",
            "args": { "ServerName": "tri-router", "ToolName": "neon_analyze" }
        }
    });
    assert_eq!(eval(&hydrogen, None, None), Decision::Allow);
}

#[test]
fn readonly_tool_allowlist_and_manage_task() {
    for tool in [
        "read_file",
        "view_file",
        "view_file_outline",
        "view_code_item",
        "list_dir",
        "find_by_name",
        "grep_search",
        "search_web",
        "read_url_content",
        "list_resources",
        "read_resource",
        "update_steps",
    ] {
        let p = json!({ "toolCall": { "name": tool, "args": {} } });
        assert_eq!(eval(&p, Some("readonly"), None), Decision::Allow);
    }

    for blocked in [
        "write_file",
        "edit_file",
        "write_to_file",
        "replace_file_content",
        "multi_replace_file_content",
        "call_mcp_tool",
        "invoke_subagent",
        "define_subagent",
        "swarm",
        "run_workflow",
        "schedule",
        "send_message",
        "unknown_tool",
    ] {
        let p = json!({ "toolCall": { "name": blocked, "args": {} } });
        assert!(
            matches!(eval(&p, Some("readonly"), None), Decision::Deny(_)),
            "expected blocked: {blocked}"
        );
    }

    for ok_action in ["list", "status", " LIST ", "Status"] {
        let p = json!({ "toolCall": { "name": "manage_task", "args": { "Action": ok_action } } });
        assert_eq!(eval(&p, Some("readonly"), None), Decision::Allow);
    }
    for bad_action in ["kill", "send_input", ""] {
        let p = json!({ "toolCall": { "name": "manage_task", "args": { "Action": bad_action } } });
        assert!(matches!(
            eval(&p, Some("readonly"), None),
            Decision::Deny(_)
        ));
    }
}

#[test]
fn readonly_run_command_validates_args_variants() {
    let ok_upper = json!({
        "toolCall": { "name": "run_command", "args": { "CommandLine": "rg -n foo src" } }
    });
    assert_eq!(eval(&ok_upper, Some("readonly"), None), Decision::Allow);

    let ok_lower = json!({
        "toolCall": { "name": "run_command", "args": { "command": "git status" } }
    });
    assert_eq!(eval(&ok_lower, Some("readonly"), None), Decision::Allow);

    for args in [
        json!({ "CommandLine": "", "command": "ls -la" }),
        json!({ "CommandLine": null, "command": "ls -la" }),
    ] {
        let p = json!({ "toolCall": { "name": "run_command", "args": args } });
        assert_eq!(eval(&p, Some("readonly"), None), Decision::Allow);
    }

    // Non-string CommandLine does NOT fall back to `command`; fails closed
    let non_string_with_fallback = json!({
        "toolCall": { "name": "run_command", "args": { "CommandLine": 12345, "command": "ls" } }
    });
    assert!(matches!(
        eval(&non_string_with_fallback, Some("readonly"), None),
        Decision::Deny(_)
    ));

    let empty_cmd = json!({
        "toolCall": { "name": "run_command", "args": {} }
    });
    assert!(matches!(
        eval(&empty_cmd, Some("readonly"), None),
        Decision::Deny(_)
    ));
}

#[test]
fn safe_readonly_shell_allows_legitimate_commands() {
    let allowed = [
        "rg -n 'foo' src",
        "/usr/bin/rg -n --heading 'fn ' crates/ | head -n 80",
        "/opt/homebrew/bin/rg -n '(fn|struct)' src",
        "rg -n '#define' src",
        "echo foo#bar",
        "git --no-pager diff -- '*.rs'",
        "git -C /tmp/repo --no-pager log -n 10 --oneline",
        "git --namespace foo --bare --no-replace-objects status",
        "git -c color.ui=false -c core.quotepath=false -c diff.algorithm=histogram -c diff.context=5 status --short",
        "git -ccolor.ui=never diff HEAD~1",
        "git branch --show-current",
        "git branch -a",
        "git branch --list 'feat/*'",
        "git branch --merged main --sort=-committerdate",
        "git tag -l 'v*'",
        "git tag --list -n5 --sort=-creatordate",
        "git symbolic-ref --short HEAD",
        "git symbolic-ref -q HEAD",
        "git grep -n 'pattern' -- src/",
        "fd -d 2 -e rs src",
        "find src -maxdepth 3 -name '*.rs' 2>/dev/null | sort -u | uniq -c",
        "uniq -f 1 file.txt",
        "tree -L 2 src",
        "ls -la 2>&1|wc -l",
        "ls -la 1>&2 && ls 2>/dev/null&&echo ok",
        "cat README.md 1>/dev/null && echo 'done > ok'",
        "echo \"quoted > ok and 2>&1 and \\$(id)\" && printf '%s\\n' hello",
        "LC_ALL=C NO_COLOR=1 rg -n pattern src 2>> /dev/null || true",
        "rg foo src\nls -la",
        "jq '{a: .name}' package.json",
        "rg \\中 src && echo \"中\\\"文\"",
    ];
    for cmd in allowed {
        assert!(
            is_safe_readonly_shell(cmd).is_ok(),
            "expected allowed: {cmd} -> {:?}",
            is_safe_readonly_shell(cmd)
        );
    }
}

#[test]
fn safe_readonly_shell_blocks_adversarial_bypasses() {
    let blocked = [
        // Empty / NUL / quotes / Unicode whitespace (F16)
        "",
        "   \t\n ",
        "ls \0 -la",
        "rg 'unclosed",
        "rg \"unclosed",
        "rg foo\\",
        "ls\u{00a0}-la",
        "echo\u{3000}foo",
        // F2: Unquoted shell comments causing cross-line quote desync
        "true # '\nrm -rf / # '",
        "ls # comment",
        "# comment\nrm -rf /",
        // F3: ANSI-C / locale quoting desync
        "echo $'\\''; rm -rf /; echo \\'",
        "echo $\"hello\"",
        // F4: Backslash-newline line continuation defeating operator detection
        "echo $\\\n(echo X)",
        "echo \"$\\\n(echo X)\"",
        "cat <\\\n(echo X)",
        "echo $\\\r\n(echo X)",
        // F5: Unquoted parentheses / braces (subshell, function def, zsh glob qualifier)
        "true () (rm -rf /); true",
        "ls -d /tm*(e:'echo X':)",
        "{ rm -rf /; }",
        "(ls)",
        // F6: Untrusted executable paths & trailing slashes / dot segments
        "./ls",
        "/tmp/evil/git status",
        "/usr/bin/ls/",
        "ls/.",
        "/usr/bin/../tmp/ls",
        ".",
        "..",
        // Redirections & crafted safe-redir bypasses
        "echo pwn > /tmp/evil",
        "echo pwn >> /tmp/evil",
        "echo x >/dev/null>/tmp/pwn",
        "echo x 1>/dev/null2",
        "echo x 2>&1>/tmp/pwn",
        "echo x 2>&10",
        "ls>/dev/null",
        "foo2>&1",
        "ls 3>/dev/null",
        "cat <> /tmp/x",
        // Command & process substitutions (incl. escaped-backslash inside double quotes)
        "echo $(rm -rf /)",
        "echo `id`",
        "echo \"$(rm -rf /)\"",
        "echo \"\\\\$(id)\"",
        "echo \"`id`\"",
        "cat <(whoami)",
        "diff <(ls) >(cat)",
        // Background single-& command injection
        "rg foo & rm -rf /",
        "ls & touch /tmp/pwn",
        // Multiline / chained forbidden commands
        "ls\nrm -rf /",
        "rg foo src && python3 -c 'print(1)'",
        "ls | tee /tmp/out",
        "ls; chmod 777 foo",
        // F7: Env var injection & standalone env assignments
        "LD_PRELOAD=/tmp/x.so ls",
        "DYLD_INSERT_LIBRARIES=/tmp/x.dylib ls",
        "DYLD_LIBRARY_PATH=/tmp ls",
        "GIT_EXTERNAL_DIFF=/tmp/evil git diff",
        "GIT_PAGER=sh git log -n 5",
        "PAGER=sh git show HEAD",
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.fsmonitor GIT_CONFIG_VALUE_0=echo git status",
        "GIT_CONFIG_GLOBAL=/tmp/evil git status",
        "GIT_CONFIG_PARAMETERS=\"'core.fsmonitor=sh'\" git status",
        "PATH=/tmp/evil ls",
        "HOME=/tmp/evil git status",
        "RIPGREP_CONFIG_PATH=/tmp/evil rg foo",
        "EDITOR=sh git tag -l",
        "FOO=bar ls",
        "NO_COLOR=1",
        "PATH=/tmp/evil",
        "ls && LD_PRELOAD=/tmp/x.so rg foo",
        // F8: fd command execution
        "fd -d 1 -x echo hi",
        "fd -X rm",
        "fd -Hx echo hi",
        "fd --exec echo hi",
        "fd --exec=echo hi",
        "fd --exec-batch rm",
        "fd --exec-batch=rm",
        // F9: uniq 2nd positional output file
        "echo hi | uniq - /tmp/out",
        "uniq Cargo.toml /tmp/out",
        "uniq -- a b",
        "uniq -f 1 a /tmp/out",
        // F10: sort bundled -o & --compress-program
        "sort -o /tmp/out file.txt",
        "sort -o/tmp/out file.txt",
        "sort -uo /tmp/out Cargo.toml",
        "sort --output /tmp/out file.txt",
        "sort --output=/tmp/out file.txt",
        "sort --compress-program=sh Cargo.toml",
        "sort --compress-program sh Cargo.toml",
        // F11: git symbolic-ref mutation/deletion
        "git symbolic-ref -d HEAD",
        "git symbolic-ref --delete HEAD",
        "git symbolic-ref HEAD refs/heads/other",
        "git symbolic-ref",
        // F12: git grep external pager execution
        "git grep -O sh foo",
        "git grep -nO sh foo",
        "git grep --open-files-in-pager=sh foo",
        "git grep --open-files-in-pager sh foo",
        // F13: git tag vs branch separation & skip_next flag smuggling
        "git tag -a v1",
        "git tag -s v1",
        "git tag -v v1",
        "git tag -d v1.0.0",
        "git tag v1.0.0",
        "git branch new-branch",
        "git branch -D main",
        "git branch -m a b",
        "git branch --merged main evil-branch",
        "git branch -r --contains -d origin/main",
        "git branch --contains",
        // F14: tree -o & printf -v
        "tree -o /tmp/out",
        "tree -ao /tmp/out",
        "tree --output=/tmp/out",
        "printf -v PATH /tmp",
        "printf -vPATH /tmp",
        // F15: safe.directory removed
        "git -C /untrusted/repo -c safe.directory='*' status",
        // Other git mutating / escaping flags and subcommands
        "git",
        "git -C",
        "git --namespace",
        "git -c",
        "git -c core.fsmonitor=/tmp/evil status",
        "git -cCore.Pager=sh log",
        "git --git-dir /tmp/.git status",
        "git --git-dir=/tmp/.git status",
        "git --work-tree /tmp status",
        "git --work-tree=/tmp status",
        "git -p log",
        "git --paginate diff",
        "git --unknown-flag status",
        "git commit -m hi",
        "git add .",
        "git checkout main",
        "git clean -fd",
        "git diff --output=/tmp/out HEAD",
        "git diff --output /tmp/out HEAD",
        "git diff --ext-diff HEAD",
        "git diff --ext-diff=1 HEAD",
        // find dangerous actions
        "find . -delete",
        "find . -exec rm {} +",
        "find . -execdir sh -c id \\;",
        "find . -ok rm {} \\;",
        "find . -okdir rm {} \\;",
        "find . -fprint /tmp/out",
        "find . -fls /tmp/out",
        "find . -fprintf /tmp/out '%p'",
        // rg --pre
        "rg --pre sh pattern src",
        "rg --pre=sh pattern src",
        // F17: ECC shell-bypass vectors (git config injection & shell pipe execution)
        "git -c include.path=/tmp/evil.gitconfig status",
        "git -c includeIf.gitdir:/.path=/tmp/evil.gitconfig diff",
        "git -c core.hooksPath=/dev/null status",
        "git -cCore.HooksPath=/dev/null log -n 1",
        "git --config-env=core.hooksPath=H status",
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/dev/null git status",
        "GIT_CONFIG_PARAMETERS=\"'core.hooksPath=/dev/null'\" git log -n 1",
        "printf 'git commit -m hi\\n' | sh",
        "echo 'git commit -m hi' | bash",
        "printf 'rm -rf /tmp/x' | /bin/sh",
    ];
    for cmd in blocked {
        assert!(
            is_safe_readonly_shell(cmd).is_err(),
            "expected BLOCKED in readonly mode: {cmd:?}"
        );
    }
}

#[test]
fn strip_and_shlex_handle_quotes_and_escapes() {
    assert_eq!(
        strip_safe_redirections("echo '2>&1 >/dev/null' 2>&1 >/dev/null"),
        "echo '2>&1 >/dev/null'  "
    );
    assert_eq!(
        shlex_split(r#"rg -n "hello \"world\"" 'a b' foo\ bar "" ''"#).unwrap(),
        vec!["rg", "-n", "hello \"world\"", "a b", "foo bar", "", ""]
    );
    assert_eq!(
        shlex_split(r#"rg "\d+" src"#).unwrap(),
        vec!["rg", r"\d+", "src"]
    );
    // F16: Unicode NBSP/ideographic space stay inside single token
    assert_eq!(shlex_split("ls\u{00a0}-la").unwrap(), vec!["ls\u{00a0}-la"]);
    assert_eq!(
        shlex_split("rg foo\u{3000}bar").unwrap(),
        vec!["rg", "foo\u{3000}bar"]
    );
}

#[test]
fn binary_end_to_end_outputs_single_line_json_and_exit_zero() {
    let bin = env!("CARGO_BIN_EXE_tri-readonly-guard");

    let run = |stdin_bytes: &[u8], readonly: bool, child_flag: bool| -> (i32, Value) {
        let mut cmd = Command::new(bin);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_remove("TRI_ORCHESTRATOR_ACCESS")
            .env_remove("TRI_ORCHESTRATOR_CHILD");
        if readonly {
            cmd.env("TRI_ORCHESTRATOR_ACCESS", "readonly");
        }
        if child_flag {
            cmd.env("TRI_ORCHESTRATOR_CHILD", "1");
        }
        let mut child = cmd.spawn().expect("spawn guard binary");
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(stdin_bytes)
            .expect("write stdin");
        let output = child.wait_with_output().expect("wait guard");
        let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
        assert_eq!(
            stdout.lines().count(),
            1,
            "expected single-line JSON stdout, got: {stdout:?}"
        );
        let parsed: Value = serde_json::from_str(stdout.trim()).expect("valid json stdout");
        (output.status.code().unwrap_or(-1), parsed)
    };

    let (rc, val) = run(
        br#"{"toolCall":{"name":"run_command","args":{"CommandLine":"rg -n foo src"}}}"#,
        true,
        false,
    );
    assert_eq!(rc, 0);
    assert_eq!(val["decision"], "allow");

    let (rc, val) = run(
        br#"{"toolCall":{"name":"run_command","args":{"CommandLine":"rg foo & rm -rf /"}}}"#,
        true,
        false,
    );
    assert_eq!(rc, 0);
    assert_eq!(val["decision"], "deny");

    // Native Orchestrator bypass E2E (blocked as parent, allowed as child)
    let orch = br#"{"modelName":"Orchestrator (Gemini 4)","toolCall":{"name":"call_mcp_tool","args":{"ServerName":"tri_router"}}}"#;
    let (rc, val) = run(orch, false, false);
    assert_eq!(rc, 0);
    assert_eq!(val["decision"], "deny");
    let (rc, val) = run(orch, false, true);
    assert_eq!(rc, 0);
    assert_eq!(val["decision"], "allow");

    // F17: Oversized stdin (>4 MiB) fails closed in readonly, allows otherwise
    let huge = vec![b' '; 4 * 1024 * 1024 + 64];
    let (rc, val) = run(&huge, true, false);
    assert_eq!(rc, 0);
    assert_eq!(val["decision"], "deny");
    let (rc, val) = run(&huge, false, false);
    assert_eq!(rc, 0);
    assert_eq!(val["decision"], "allow");

    let (rc, val) = run(b"{corrupt", true, false);
    assert_eq!(rc, 0);
    assert_eq!(val["decision"], "deny");

    let (rc, val) = run(b"{corrupt", false, false);
    assert_eq!(rc, 0);
    assert_eq!(val["decision"], "allow");
}
