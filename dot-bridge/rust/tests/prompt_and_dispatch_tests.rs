use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use dot_bridge::cli::{render_bot_soul_template, run_with_runner};
use dot_bridge::config::{BridgeConfig, DEFAULT_CHAT_APP, LOCKED_SUBAGENT_MODEL};
use dot_bridge::linear_watch::{LinearComment, LinearIssueSnapshot, resolve_target_comment};
use dot_bridge::orca_computer::{TurnReplyPoll, read_turn_dot_reply_once};
use dot_bridge::prompt::{PromptInput, render_short_prompt};
use dot_bridge::scanner::redact_secrets;
use dot_bridge::state::load_task_record;
use dot_bridge::{BridgeError, CmdOutput, ExternalRunner};
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(1);
const WS: &str = "ws-00000000-0000-0000-0000-000000000001";
const CID: &str = "77dbb9f3-8ee0-4487-88a8-7fb3b1be8dec";
const CURL: &str = "https://linear.app/acme/issue/DEMO-110/demo-task#comment-77dbb9f3";
const WIN_OK: &str =
    r#"{"ok":true,"result":{"windows":[{"id":"win-dot-1","title":"dot","isMinimized":false}]}}"#;
const DOCS_EMPTY: &str = r#"{"ok":true,"issue":"DEMO-110","documents":[]}"#;

fn temp_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("db-t1-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn svec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

struct MockRunner {
    calls: RefCell<Vec<Vec<String>>>,
    q: RefCell<VecDeque<Result<CmdOutput, BridgeError>>>,
    now: RefCell<u64>,
}

impl MockRunner {
    fn new(resp: Vec<Result<CmdOutput, BridgeError>>) -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            q: RefCell::new(resp.into()),
            now: RefCell::new(1_760_000_000),
        }
    }
    fn ok_strs(items: &[&str]) -> Self {
        Self::new(items.iter().map(|s| Ok(CmdOutput::ok(*s))).collect())
    }
    fn count(&self, f: impl Fn(&[String]) -> bool) -> usize {
        self.calls.borrow().iter().filter(|a| f(a)).count()
    }
}

impl ExternalRunner for MockRunner {
    fn run_cmd(
        &self,
        prog: &str,
        args: &[String],
        cwd: Option<&Path>,
        _: Option<&[u8]>,
        _: Duration,
    ) -> Result<CmdOutput, BridgeError> {
        self.calls.borrow_mut().push(args.to_vec());
        if prog == "git" {
            let mut cmd = Command::new("git");
            cmd.args(args);
            if let Some(d) = cwd {
                cmd.current_dir(d);
            }
            let o = cmd.output().unwrap();
            return Ok(CmdOutput {
                status: o.status.code().unwrap_or(1),
                stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
            });
        }
        self.q
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Err(BridgeError::new("MOCK_EMPTY", 4, prog)))
    }
    fn sleep(&self, d: Duration) {
        *self.now.borrow_mut() += d.as_secs().max(1);
    }
    fn now_epoch_secs(&self) -> u64 {
        *self.now.borrow()
    }
}

fn setup_wt(base: &Path, branch: &str) -> PathBuf {
    let (repo, wt) = (base.join("repo"), base.join("wt"));
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("README.md"), "# test\n").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.name", "T"],
        &["config", "user.email", "t@example.com"],
        &["add", "README.md"],
        &["commit", "-m", "chore: init"],
        &[
            "worktree",
            "add",
            "-b",
            branch,
            wt.to_str().unwrap(),
            "main",
        ],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    wt
}

fn issue_json(comments: Value, partial: bool, has_more: bool) -> String {
    json!({"ok":true,"result":{"issue":{"id":"11111111-2222-3333-4444-555555555555","identifier":"DEMO-110","url":"https://linear.app/acme/issue/DEMO-110/demo-task"},"meta":{"resolved":{"id":"11111111-2222-3333-4444-555555555555","identifier":"DEMO-110","workspaceId":WS},"partial":partial,"includeErrors":[],"sections":{"comments":{"hasMore":has_more}}},"comments":comments}}).to_string()
}

fn snap_json(tree: &str, truncated: bool) -> String {
    json!({"ok":true,"result":{"snapshot":{"treeText":tree,"truncation":{"truncated":truncated}}}})
        .to_string()
}

fn base_cfg(tmp: &Path) -> (BridgeConfig, PathBuf) {
    let root = tmp.join("plan-docs");
    let dir = root.join("demo-proj").join("DEMO-110");
    fs::create_dir_all(&dir).unwrap();
    let doc = dir.join("DEMO-110-plan.md");
    fs::write(&doc, "# plan\n").unwrap();
    let cfg = BridgeConfig {
        orca_bin: "orca".into(),
        plan_docs_root: Some(root),
        linear_workspace_id: Some(WS.into()),
        state_dir: tmp.join("state"),
        poll_interval_ms: 10,
        settled_gap_ms: 10,
        ..BridgeConfig::default()
    };
    (cfg, doc)
}

fn d_args(tid: Option<&str>, doc: &Path, wt: &Path, cid: Option<&str>) -> Vec<String> {
    let (ds, ws) = (doc.to_string_lossy(), wt.to_string_lossy());
    let mut a = vec![
        "dispatch",
        "--issue",
        "DEMO-110",
        "--project",
        "demo-proj",
        "--plan-doc",
        &ds,
        "-C",
        &ws,
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    if let Some(t) = tid {
        a.extend(["--task-id".into(), t.into()]);
    }
    if let Some(c) = cid {
        a.extend(["--comment-id".into(), c.into()]);
    }
    a
}

fn p_args(tid: &str, proj: &str, doc: &Path, wt: &Path, br: &str) -> Vec<String> {
    let (ds, ws) = (doc.to_string_lossy(), wt.to_string_lossy());
    [
        "prompt",
        "--task-id",
        tid,
        "--issue",
        "DEMO-110",
        "--project",
        proj,
        "--comment-id",
        CID,
        "--comment-url",
        CURL,
        "--plan-doc",
        &ds,
        "--worktree",
        &ws,
        "--branch",
        br,
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn mk_prompt_in(tid: &str, doc: &Path, root: &Path, wt: &Path, br: &str) -> PromptInput {
    PromptInput {
        task_id: tid.into(),
        issue_identifier: "DEMO-110".into(),
        project: "demo-proj".into(),
        target_comment_id: CID.into(),
        target_comment_url: CURL.into(),
        plan_doc_path: doc.to_string_lossy().into_owned(),
        plan_docs_root: root.to_string_lossy().into_owned(),
        worktree_path: wt.to_string_lossy().into_owned(),
        expected_branch: br.into(),
    }
}

#[test]
fn short_prompt_locks_comment_id_worktree_own_subagents_and_exact_6_3_astra_ultra() {
    let tmp = temp_dir("t1");
    let (cfg, doc) = base_cfg(&tmp);
    let snap = LinearIssueSnapshot {
        workspace_id: WS.into(),
        issue_uuid: "11111111-2222-3333-4444-555555555555".into(),
        issue_identifier: "DEMO-110".into(),
        issue_url: "https://linear.app/acme/issue/DEMO-110/demo-task".into(),
        comments: vec![LinearComment {
            id: CID.into(),
            body: "plan".into(),
            body_truncated: false,
            created_at: "2026-12-12T19:05:47.486Z".into(),
        }],
    };
    let (cid, curl) = resolve_target_comment(&snap, None).unwrap();
    assert_eq!((cid.as_str(), curl.as_str()), (CID, CURL));

    let rendered = render_short_prompt(
        &cfg,
        &mk_prompt_in(
            "t-demo-1",
            &doc,
            cfg.plan_docs_root.as_ref().unwrap(),
            &tmp.join("wt"),
            "feat/demo-110",
        ),
    )
    .unwrap();
    assert!(rendered.bytes <= 1536);
    assert!(rendered.text.starts_with("[ORCA-DOT-TASK:t-demo-1]\n"));
    assert!(rendered.text.ends_with("\n[END-ORCA-DOT-TASK:t-demo-1]"));
    let expected_keys = "feat/demo-110|必须调用你自己的子代理完成编程|linear-idx doc create --issue DEMO-110 --link-attachment|slugId|[task_id: t-demo-1]|[status: completed]|[status: blocked]";
    for k in expected_keys
        .split('|')
        .chain([CID, CURL, LOCKED_SUBAGENT_MODEL])
    {
        assert!(rendered.text.contains(k), "missing {k}");
    }
    let meta = rendered.to_json();
    assert_eq!(meta["requested_subagent_model"], LOCKED_SUBAGENT_MODEL);
    assert_eq!(meta["self_reported_only"], true);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn config_and_cli_reject_non_6_3_astra_ultra_model_and_prompt_budget_over_1536() {
    let tmp = temp_dir("t2");
    let bad_m = tmp.join("m.json");
    fs::write(&bad_m, r#"{"subagent_model":"GPT-5"}"#).unwrap();
    let e1 = BridgeConfig::load(Some(&bad_m)).unwrap_err();
    assert_eq!((e1.exit_code, e1.code), (2, "UNSUPPORTED_SUBAGENT_MODEL"));

    let bad_b = tmp.join("b.json");
    fs::write(&bad_b, r#"{"max_prompt_bytes":1537}"#).unwrap();
    let e2 = BridgeConfig::load(Some(&bad_b)).unwrap_err();
    assert_eq!(
        (e2.exit_code, e2.code),
        (2, "INVALID_CONFIG_MAX_PROMPT_BYTES")
    );

    let (cfg, doc) = base_cfg(&tmp);
    let runner = MockRunner::new(vec![]);
    let long_br = format!("feat/{}", "a".repeat(950));
    let o = run_with_runner(
        &p_args("t-long", "demo-proj", &doc, &tmp.join("wt"), &long_br),
        &runner,
        Some(cfg.clone()),
    );
    assert_eq!(o.exit_code, 3);
    assert!(o.stdout.contains("PROMPT_TOO_LONG") && runner.calls.borrow().is_empty());

    let wt = setup_wt(&tmp, "feat/demo-budget");
    let tight = BridgeConfig {
        max_prompt_bytes: 512,
        ..cfg
    };
    let c =
        json!([{"id":CID,"body":"plan","bodyTruncated":false,"createdAt":"2026-12-12T19:00:00Z"}]);
    let dr = MockRunner::new(vec![
        Ok(CmdOutput::ok(issue_json(c, false, false))),
        Ok(CmdOutput::ok(DOCS_EMPTY)),
    ]);
    let disp = run_with_runner(&d_args(None, &doc, &wt, None), &dr, Some(tight));
    assert_eq!(disp.exit_code, 3);
    assert!(disp.stdout.contains("PROMPT_TOO_LONG"));
    assert_eq!(
        dr.count(|a| a.first().map(String::as_str) == Some("computer")),
        0
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn input_gate_validates_plan_doc_under_root_worktree_required_and_redacts_secrets() {
    let tmp = temp_dir("t3");
    let (cfg, doc) = base_cfg(&tmp);
    let outside = tmp.join("outside.md");
    fs::write(&outside, "# escape\n").unwrap();
    let wt = setup_wt(&tmp, "feat/demo-gate");
    let r = MockRunner::new(vec![]);

    let o1 = run_with_runner(&d_args(None, &outside, &wt, None), &r, Some(cfg.clone()));
    assert_eq!(o1.exit_code, 2);
    assert!(o1.stdout.contains("PLAN_DOC_OUTSIDE_ROOT"));

    let ds = doc.to_string_lossy();
    let no_wt: Vec<String> = [
        "dispatch",
        "--issue",
        "DEMO-110",
        "--project",
        "demo-proj",
        "--plan-doc",
        &ds,
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let o2 = run_with_runner(&no_wt, &r, Some(cfg.clone()));
    assert_eq!(o2.exit_code, 2);
    assert!(o2.stdout.contains("WORKTREE_REQUIRED"));

    let secret = format!("{}{}", "sk-", "1234567890abcdefghij123456");
    let o3 = run_with_runner(
        &p_args("t-sec", &secret, &doc, &wt, "feat/demo-gate"),
        &r,
        Some(cfg),
    );
    assert_eq!(o3.exit_code, 3);
    assert!(o3.stdout.contains("PROMPT_SECRET_DETECTED"));
    assert!(!o3.stdout.contains(&secret) && !o3.stderr.contains(&secret));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn dispatch_locks_target_comment_uuid_and_fails_on_incomplete_linear_baseline() {
    let tmp = temp_dir("t4");
    let (cfg, doc) = base_cfg(&tmp);
    let wt = setup_wt(&tmp, "feat/demo-baseline");

    let r1 = MockRunner::new(vec![Ok(CmdOutput::ok(issue_json(json!([]), true, false)))]);
    let o1 = run_with_runner(&d_args(None, &doc, &wt, None), &r1, Some(cfg.clone()));
    assert_eq!(o1.exit_code, 2);
    assert!(o1.stdout.contains("LINEAR_BASELINE_INCOMPLETE"));

    let r2 = MockRunner::new(vec![Ok(CmdOutput::ok(issue_json(json!([]), false, false)))]);
    let o2 = run_with_runner(&d_args(None, &doc, &wt, None), &r2, Some(cfg.clone()));
    assert_eq!(o2.exit_code, 2);
    assert!(o2.stdout.contains("NO_PLAN_COMMENT_ON_ISSUE"));

    let tr = json!([{"id":"aaaaaaaa-1111-2222-3333-444444444444","body":"x","bodyTruncated":true,"createdAt":"2026-12-12T19:00:00Z"}]);
    let r3 = MockRunner::new(vec![Ok(CmdOutput::ok(issue_json(tr, false, false)))]);
    let o3 = run_with_runner(
        &d_args(
            None,
            &doc,
            &wt,
            Some("aaaaaaaa-1111-2222-3333-444444444444"),
        ),
        &r3,
        Some(cfg),
    );
    assert_eq!(o3.exit_code, 2);
    assert!(o3.stdout.contains("TARGET_COMMENT_INVALID"));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn dispatch_protects_draft_enforces_strict_full_text_verify_and_handles_delivery_uncertain() {
    let tmp = temp_dir("t5");
    let (cfg, doc) = base_cfg(&tmp);
    let wt = setup_wt(&tmp, "feat/demo-ui");
    let c =
        json!([{"id":CID,"body":"plan","bodyTruncated":false,"createdAt":"2026-12-12T19:00:00Z"}]);
    let is_click = |a: &[String]| a.get(0..2) == Some(&["computer".into(), "click".into()]);

    let draft =
        "window \"dot\"\n  [10] textArea \"Ask Dot\" value=\"unsent\"\n  [11] button \"Send\"\n";
    let iss = issue_json(c, false, false);
    let r_d = MockRunner::ok_strs(&[&iss, DOCS_EMPTY, WIN_OK, &snap_json(draft, false)]);
    let o_d = run_with_runner(
        &d_args(Some("t-draft"), &doc, &wt, None),
        &r_d,
        Some(cfg.clone()),
    );
    assert_eq!((o_d.exit_code, r_d.count(is_click)), (4, 0));
    assert!(o_d.stdout.contains("DOT_DRAFT_NOT_EMPTY"));

    let empty =
        "window \"dot\"\n  [10] textArea \"Ask Dot\" value=\"\"\n  [11] button \"Send\" disabled\n";
    let r_v = MockRunner::ok_strs(&[
        &iss,
        DOCS_EMPTY,
        WIN_OK,
        &snap_json(empty, false),
        r#"{"ok":true}"#,
        &snap_json("  [10] textArea \"Ask Dot\" value=\"partial\"", true),
    ]);
    let o_v = run_with_runner(
        &d_args(Some("t-verify"), &doc, &wt, None),
        &r_v,
        Some(cfg.clone()),
    );
    assert_eq!((o_v.exit_code, r_v.count(is_click)), (4, 0));
    assert!(o_v.stdout.contains("DOT_COMPOSER_VERIFY_FAILED"));

    let (cdoc, croot, cwt) = (
        doc.canonicalize().unwrap(),
        cfg.plan_docs_root.as_ref().unwrap().canonicalize().unwrap(),
        wt.canonicalize().unwrap(),
    );
    let rendered = render_short_prompt(
        &cfg,
        &mk_prompt_in("t-uncertain", &cdoc, &croot, &cwt, "feat/demo-ui"),
    )
    .unwrap();
    let sub = format!(
        "  [10] textArea \"Ask Dot\" value={}\n  [11] button \"Send\"\n",
        serde_json::to_string(&rendered.text).unwrap()
    );
    let r_u = MockRunner::ok_strs(&[
        &iss,
        DOCS_EMPTY,
        WIN_OK,
        &snap_json(empty, false),
        r#"{"ok":true}"#,
        &snap_json(&sub, false),
        &snap_json(&format!("window \"dot\"\n{sub}"), false),
        r#"{"ok":true}"#,
        &snap_json(
            "window \"dot\"\n  [10] textArea \"Ask Dot\" value=\"\"\n",
            false,
        ),
    ]);
    let o_u = run_with_runner(
        &d_args(Some("t-uncertain"), &doc, &wt, None),
        &r_u,
        Some(cfg.clone()),
    );
    assert_eq!((o_u.exit_code, r_u.count(is_click)), (4, 1));
    assert!(o_u.stdout.contains("DOT_DELIVERY_UNCERTAIN"));
    assert_eq!(
        load_task_record(&cfg.state_dir, "t-uncertain")
            .unwrap()
            .status,
        "delivery_uncertain"
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn cli_doctor_checks_orca_and_linear_idx_independently_and_render_bot_soul() {
    let tmp = temp_dir("t18");
    let (cfg, _) = base_cfg(&tmp);
    let e = || Err(BridgeError::new("CMD_NOT_FOUND", 4, "orca missing"));
    let r = MockRunner::new(vec![e(), Ok(CmdOutput::ok("usage: linear-idx")), e(), e()]);
    let out = run_with_runner(&svec(&["doctor", "--json"]), &r, Some(cfg));
    let val: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(
        (
            &val["checks"]["orca"]["ok"],
            &val["checks"]["linear_idx"]["ok"]
        ),
        (&json!(false), &json!(true))
    );
    let soul = render_bot_soul_template();
    assert!(soul.contains(LOCKED_SUBAGENT_MODEL) && soul.contains("dot-bridge dispatch"));
    assert!(soul.contains("dot-bridge wait") && !soul.contains("/Users/"));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn real_orca_1_4_tab_tree_codex_bundle_and_non_pem_redaction() {
    assert_eq!(DEFAULT_CHAT_APP, "com.openai.codex");
    assert_eq!(
        redact_secrets(&format!("-----BEGIN {} PRIVATE KEY-----", "RSA")),
        "[REDACTED_PRIVATE_KEY]"
    );
    let tmp = temp_dir("t19");
    let cfg_p = tmp.join("c.json");
    fs::write(&cfg_p, r#"{"app_bundle_id":"com.openai.codex"}"#).unwrap();
    assert_eq!(
        BridgeConfig::load(Some(&cfg_p)).unwrap().chat_app,
        "com.openai.codex"
    );
    let (cfg, doc) = base_cfg(&tmp);
    let wt = setup_wt(&tmp, "feat/demo-real-ax");
    let iss = issue_json(
        json!([{"id":CID,"body":"plan","bodyTruncated":false,"createdAt":"2026-12-12T19:00:00Z"}]),
        false,
        false,
    );
    let (cdoc, croot, cwt) = (
        doc.canonicalize().unwrap(),
        cfg.plan_docs_root.as_ref().unwrap().canonicalize().unwrap(),
        wt.canonicalize().unwrap(),
    );
    let rp = render_short_prompt(
        &cfg,
        &mk_prompt_in("t-ax", &cdoc, &croot, &cwt, "feat/demo-real-ax"),
    )
    .unwrap()
    .text;
    let r_m = MockRunner::ok_strs(&[
        &iss,
        DOCS_EMPTY,
        WIN_OK,
        &snap_json(
            "0 standard window dot\n\t14 pop up button 切换模式，当前模式：Codex\n",
            false,
        ),
    ]);
    assert!(
        run_with_runner(
            &d_args(Some("t-codex"), &doc, &wt, None),
            &r_m,
            Some(cfg.clone())
        )
        .stdout
        .contains("DOT_WINDOW_MISMATCH")
    );

    let init_tree = "App=com.openai.codex (pid 85)\nWindow: \"dot\", App: ChatGPT.\n0 standard window dot\n\t1 container dot\n\t\t14 pop up button 切换模式，当前模式：ChatGPT\n\t\t68 toolbar 聊天工具栏\n\t\t\t69 container dot 控件\n\t\t574 text entry area (settable) 消息 发送消息\n\t\t\t575 text 发送消息\n\t\t577 button 发送\n";
    let init = json!({"ok":true,"result":{"snapshot":{"treeText":init_tree,"disabledElementIndexes":[67,577],"truncation":{"truncated":false}}}}).to_string();
    let comp_lines: String = rp
        .lines()
        .enumerate()
        .map(|(i, l)| format!("\t{} text {l}\n", 575 + i))
        .collect();
    let comp = snap_json(
        &format!(
            "Showing element 574 and its descendants.\n\n574 text entry area (settable) 消息\n{comp_lines}"
        ),
        false,
    );
    let pre = snap_json(
        &format!(
            "0 standard window dot\n\t574 text entry area (settable) 消息\n{comp_lines}\t577 button 发送\n"
        ),
        false,
    );
    let done = "Done [task_id: t-ax] [status: completed] slugId: abcd1234ef56";
    let post = snap_json(
        &format!(
            "0 standard window dot\n\t78 container 对话\n\t\t124 container 你\n\t\t\t126 text {rp}\n\t\t128 container dot\n\t\t\t131 container\n\t\t\t\t132 text {done}\n\t574 text entry area (settable) 消息 发送消息\n\t\t575 text 发送消息\n\t577 button (disabled) 发送\n"
        ),
        false,
    );
    let dot_sub = snap_json(
        &format!("128 container dot\n\t131 container\n\t\t132 text {done}\n\t133 button 回复\n"),
        false,
    );
    let r = MockRunner::ok_strs(&[
        &iss,
        DOCS_EMPTY,
        WIN_OK,
        &init,
        r#"{"ok":true}"#,
        &comp,
        &pre,
        r#"{"ok":true}"#,
        &post,
        &post,
        &dot_sub,
    ]);
    assert_eq!(
        run_with_runner(
            &d_args(Some("t-ax"), &doc, &wt, None),
            &r,
            Some(cfg.clone())
        )
        .exit_code,
        0
    );
    assert!(r.count(|a| a.windows(2).any(|w| w == ["--app", "com.openai.codex"])) >= 5);
    assert_eq!(
        read_turn_dot_reply_once(&r, &cfg, "win-dot-1", "t-ax").unwrap(),
        TurnReplyPoll::Ready(done.into())
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn dispatch_rejects_project_traversal_symlinked_parent_and_control_chars() {
    let tmp = temp_dir("f1");
    let (cfg, doc) = base_cfg(&tmp);
    let wt = setup_wt(&tmp, "feat/demo-f1");

    for bad in ["/tmp/x", "../x", "..", "a/b", "-x"] {
        let mut a = d_args(Some("t-proj"), &doc, &wt, None);
        let i = a.iter().position(|x| x == "--project").unwrap();
        a[i + 1] = bad.to_string();
        let r = MockRunner::new(vec![]);
        let o = run_with_runner(&a, &r, Some(cfg.clone()));
        assert_eq!(o.exit_code, 2, "bad project={bad} stdout={}", o.stdout);
        assert!(o.stdout.contains("INVALID_PATH_SEGMENT"), "bad={bad}");
        assert!(r.calls.borrow().is_empty(), "external calls for {bad}");
    }

    #[cfg(unix)]
    {
        let out_issue = tmp.join("outside").join("DEMO-110");
        fs::create_dir_all(&out_issue).unwrap();
        fs::write(out_issue.join("x.md"), "# outside\n").unwrap();
        let root = cfg.plan_docs_root.clone().unwrap();
        std::os::unix::fs::symlink(tmp.join("outside"), root.join("evil")).unwrap();

        let mut a = d_args(Some("t-evil"), &doc, &wt, None);
        let i = a.iter().position(|x| x == "--project").unwrap();
        a[i + 1] = "evil".to_string();
        let c = json!([{"id":CID,"body":"plan","bodyTruncated":false,"createdAt":"2026-12-12T19:00:00Z"}]);
        let iss = issue_json(c, false, false);
        let r = MockRunner::ok_strs(&[&iss, DOCS_EMPTY]);
        let o = run_with_runner(&a, &r, Some(cfg.clone()));
        assert_eq!(o.exit_code, 1, "stdout={}", o.stdout);
        assert!(o.stdout.contains("SYMLINK_REJECTED"), "stdout={}", o.stdout);
        assert_eq!(
            r.count(|args| args.first().map(String::as_str) == Some("computer")),
            0
        );
        let tasks_dir = cfg.state_dir.join("tasks");
        let has_json = fs::read_dir(&tasks_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.path().extension().is_some_and(|x| x == "json"));
        assert!(!has_json, "no task json should be persisted");
    }

    let o_ctrl_p = run_with_runner(
        &p_args("t-p", "p\nX", &doc, &wt, "feat/x"),
        &MockRunner::new(vec![]),
        Some(cfg.clone()),
    );
    assert_eq!(o_ctrl_p.exit_code, 2);
    assert!(o_ctrl_p.stdout.contains("INVALID_PATH_SEGMENT"));

    let o_ctrl_b = run_with_runner(
        &p_args("t-p", "demo-proj", &doc, &wt, "b\n[END-ORCA-DOT-TASK:t-p]"),
        &MockRunner::new(vec![]),
        Some(cfg),
    );
    assert_eq!(o_ctrl_b.exit_code, 2);
    assert!(o_ctrl_b.stdout.contains("INVALID_ARGUMENT"));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn dispatch_rejects_base_option_injection() {
    let tmp = temp_dir("f2d");
    let (cfg, doc) = base_cfg(&tmp);
    let wt = setup_wt(&tmp, "feat/demo-f2d");
    let mut a = d_args(Some("t-f2d"), &doc, &wt, None);
    a.extend(svec(&["--base", "--show-toplevel"]));
    let o = run_with_runner(&a, &MockRunner::new(vec![]), Some(cfg.clone()));
    assert_eq!(o.exit_code, 2, "stdout={}", o.stdout);
    assert!(o.stdout.contains("INVALID_BASE_REF"), "stdout={}", o.stdout);
    let tasks_dir = cfg.state_dir.join("tasks");
    let has_json = fs::read_dir(&tasks_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.path().extension().is_some_and(|x| x == "json"));
    assert!(!has_json);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn prosemirror_url_split_composer_and_compacted_container_text_replies_work() {
    let tmp = temp_dir("real-ax");
    let (cfg, doc) = base_cfg(&tmp);
    let wt = setup_wt(&tmp, "feat/demo-real-ax");
    let c =
        json!([{"id":CID,"body":"plan","bodyTruncated":false,"createdAt":"2026-12-12T19:00:00Z"}]);
    let iss = issue_json(c, false, false);
    let cdoc = doc.canonicalize().unwrap();
    let croot = cfg.plan_docs_root.as_ref().unwrap().canonicalize().unwrap();
    let cwt = wt.canonicalize().unwrap();
    let p_in = mk_prompt_in("t-real", &cdoc, &croot, &cwt, "feat/demo-real-ax");
    let rp = render_short_prompt(&cfg, &p_in).unwrap().text;
    let url_tok = rp
        .split_whitespace()
        .find(|w| w.starts_with("https://"))
        .unwrap()
        .to_string();

    let init_tree = "App=com.openai.codex (pid 85)\nWindow: \"dot\", App: ChatGPT.\n0 standard window dot\n\t1 container dot\n\t\t14 pop up button 切换模式，当前模式：ChatGPT\n\t\t723 text entry area (settable) 消息 发送消息\n\t\t\t725 text 发送消息\n\t\t734 button 发送\n";
    let init = json!({"ok":true,"result":{"snapshot":{"treeText":init_tree,"disabledElementIndexes":[67,734],"truncation":{"truncated":false}}}}).to_string();

    // Real ProseMirror splits inline URL into 3 child text nodes while line 723 flattens \n to space.
    let flat = rp.replace('\n', " ");
    let mut child_lines = String::new();
    let mut id_seq = 725u64;
    for l in rp.lines() {
        if let Some((before, rest)) = l.split_once(&url_tok) {
            child_lines.push_str(&format!("\t\t{id_seq} text {}\n", before.trim_end()));
            id_seq += 1;
            child_lines.push_str(&format!("\t\t{id_seq} text {url_tok}\n"));
            id_seq += 1;
            child_lines.push_str(&format!("\t\t{id_seq} text {}\n", rest.trim_start()));
            id_seq += 1;
        } else {
            child_lines.push_str(&format!("\t\t{id_seq} text {l}\n"));
            id_seq += 1;
        }
    }
    let comp = snap_json(
        &format!(
            "Showing element 723 and its descendants.\n\n723 text entry area (settable) 消息 {flat}\n\t724 container\n{child_lines}"
        ),
        false,
    );
    let pre = snap_json(
        &format!(
            "0 standard window dot\n\t723 text entry area (settable) 消息 {flat}\n\t\t724 container\n{child_lines}\t734 button 发送\n"
        ),
        false,
    );
    let user_preview: String = flat.chars().take(120).collect();
    let dot_done = "[task_id: t-real] [status: completed] [slugId: abcd1234ef56] 子代理已完成全部修改与测试...";
    let post = snap_json(
        &format!(
            "0 standard window dot\n\t78 container 对话\n\t\t689 container 你\n\t\t\t691 text [ORCA-DOT-TASK\n\t\t\t692 text :t-real\n\t\t\t693 text ]\n\t\t\t694 container, Text: {user_preview}...\n\t\t695 container dot\n\t\t\t699 text 好，由一位子代理按方案执行。\n\t\t711 container dot\n\t\t\t715 container, Text: {dot_done}\n\t723 text entry area (settable) 消息 发送消息\n\t734 button (disabled) 发送\n"
        ),
        false,
    );
    let dot_sub_1 = snap_json(
        "695 container dot\n\t699 text 好，由一位子代理按方案执行。\n",
        false,
    );
    let dot_sub_2 = snap_json(
        &format!(
            "711 container dot\n\t713 heading dot\n\t715 container, Text: {dot_done}\n\t716 container 消息操作\n\t\t718 button 回复\n"
        ),
        false,
    );
    let r = MockRunner::ok_strs(&[
        &iss,
        DOCS_EMPTY,
        WIN_OK,
        &init,
        r#"{"ok":true}"#,
        &comp,
        &pre,
        r#"{"ok":true}"#,
        &post,
        &post,
        &dot_sub_1,
        &dot_sub_2,
    ]);
    let o = run_with_runner(
        &d_args(Some("t-real"), &doc, &wt, None),
        &r,
        Some(cfg.clone()),
    );
    assert_eq!(o.exit_code, 0, "stdout={} stderr={}", o.stdout, o.stderr);

    let poll = read_turn_dot_reply_once(&r, &cfg, "win-dot-1", "t-real").unwrap();
    let TurnReplyPoll::Ready(reply_txt) = poll else {
        panic!("expected Ready, got {poll:?}");
    };
    assert!(
        reply_txt.contains("好，由一位子代理按方案执行。"),
        "reply={reply_txt}"
    );
    assert!(
        reply_txt.contains("[task_id: t-real] [status: completed] [slugId: abcd1234ef56]"),
        "reply={reply_txt}"
    );
    let _ = fs::remove_dir_all(&tmp);
}
