use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use dot_bridge::cli::run_with_runner;
use dot_bridge::config::{BridgeConfig, LOCKED_SUBAGENT_MODEL};
use dot_bridge::git_verify::{stateless_verify_snapshot, verify_round_commits};
use dot_bridge::linear_watch::{
    AttributionOutcome, LinearComment, MountedDocInfo, evaluate_attribution,
    fetch_and_verify_mounted_doc, snapshot_archive_dir, verify_archive_matches_mounted_doc,
};
use dot_bridge::orca_computer::{TurnReplyPoll, read_settled_turn_reply, read_turn_dot_reply_once};
use dot_bridge::prompt::{extract_doc_slug_ids, has_exact_task_id, has_status_marker};
use dot_bridge::scanner::fnv1a64_hex;
use dot_bridge::state::{PidLockGuard, TaskRecord, load_task_record, save_task_record};
use dot_bridge::{BridgeError, CmdOutput, ExternalRunner};
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(100);
type Handler = Box<dyn Fn(&str, &[String]) -> Result<CmdOutput, BridgeError>>;
const WS: &str = "ws-00000000-0000-0000-0000-000000000001";
const UUID: &str = "11111111-2222-3333-4444-555555555555";
const CID: &str = "77dbb9f3-8ee0-4487-88a8-7fb3b1be8dec";
const TURN: &str = "window \"dot\"\n  [20] container \"你\"\n    [21] staticText \"[ORCA-DOT-TASK:t-demo-1]\\n[END-ORCA-DOT-TASK:t-demo-1]\"\n  [25] container \"dot\"\n";

fn sv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| (*s).to_string()).collect()
}

struct Runner {
    q: RefCell<VecDeque<Result<CmdOutput, BridgeError>>>,
    h: Option<Handler>,
    now: RefCell<u64>,
}

impl Runner {
    fn queue(v: Vec<Result<CmdOutput, BridgeError>>) -> Self {
        Self {
            q: RefCell::new(v.into()),
            h: None,
            now: RefCell::new(1_760_000_000),
        }
    }
    fn handle(f: impl Fn(&str, &[String]) -> Result<CmdOutput, BridgeError> + 'static) -> Self {
        Self {
            q: RefCell::new(VecDeque::new()),
            h: Some(Box::new(f)),
            now: RefCell::new(1_760_000_000),
        }
    }
}

impl ExternalRunner for Runner {
    fn run_cmd(
        &self,
        p: &str,
        a: &[String],
        cwd: Option<&Path>,
        _: Option<&[u8]>,
        _: Duration,
    ) -> Result<CmdOutput, BridgeError> {
        if p == "git" {
            let mut c = Command::new("git");
            c.args(a);
            if let Some(d) = cwd {
                c.current_dir(d);
            }
            let o = c.output().unwrap();
            return Ok(CmdOutput {
                status: o.status.code().unwrap_or(1),
                stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
            });
        }
        if let Some(h) = &self.h {
            return h(p, a);
        }
        self.q
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Err(BridgeError::new("MOCK_EMPTY", 4, p)))
    }
    fn sleep(&self, d: Duration) {
        *self.now.borrow_mut() += d.as_secs().max(1);
    }
    fn now_epoch_secs(&self) -> u64 {
        *self.now.borrow()
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "git {:?} failed", args);
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

struct Fx {
    tmp: PathBuf,
    wt: PathBuf,
    cfg: BridgeConfig,
    rec: TaskRecord,
    arch: PathBuf,
}
impl Fx {
    fn new(tag: &str, br: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("db-t2-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let (repo, wt) = (tmp.join("repo"), tmp.join("wt"));
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("base.txt"), "v1\n").unwrap();
        for a in [
            &["init", "-b", "main"][..],
            &["config", "user.name", "T"],
            &["config", "user.email", "t@example.com"],
            &["add", "base.txt"],
            &["commit", "-m", "chore: base"],
            &["worktree", "add", "-b", br, wt.to_str().unwrap(), "main"],
        ] {
            git(&repo, a);
        }
        let sha = git(&wt, &["rev-parse", "HEAD"]);
        let root = tmp.join("plan-docs");
        let arch = root.join("demo-proj").join("DEMO-110");
        fs::create_dir_all(&arch).unwrap();
        let doc = arch.join("DEMO-110-plan.md");
        fs::write(&doc, "# plan\n").unwrap();
        let cfg = BridgeConfig {
            orca_bin: "orca".into(),
            plan_docs_root: Some(root.clone()),
            linear_workspace_id: Some(WS.into()),
            state_dir: tmp.join("state"),
            poll_interval_ms: 1,
            settled_gap_ms: 1,
            default_timeout_secs: 60,
            archive_grace_polls: 2,
            ..BridgeConfig::default()
        };
        let rv = json!({
            "task_id": "t-demo-1", "status": "in_progress", "created_at_epoch": 1760000000, "deadline_epoch": 1760000600, "updated_at_epoch": 1760000000,
            "requested_subagent_model": LOCKED_SUBAGENT_MODEL, "self_reported_only": true, "workspace_id": WS, "issue_uuid": UUID, "issue_identifier": "DEMO-110",
            "issue_url": "https://linear.app/acme/issue/DEMO-110/demo-task", "target_comment_id": CID, "target_comment_url": "https://linear.app/acme/issue/DEMO-110/demo-task#comment-77dbb9f3",
            "project": "demo-proj", "plan_docs_root": root.to_string_lossy(), "plan_doc_path": doc.to_string_lossy(), "plan_doc_filename": "DEMO-110-plan.md",
            "worktree_path": wt.to_string_lossy(), "expected_branch": br, "baseline_head_sha": sha, "base_ref": "main", "resolved_base_sha": sha,
            "baseline_comment_ids": [CID], "baseline_doc_slug_ids": ["oldslug12345"], "baseline_doc_uuids": ["doc-uuid-old"],
            "baseline_archive_files": {"DEMO-110-plan.md": {"len": 7, "fnv1a64": fnv1a64_hex(b"# plan\n")}}, "window_id": "win-dot-1"
        });
        Self {
            tmp,
            wt,
            cfg,
            rec: TaskRecord::from_json(&rv).unwrap(),
            arch,
        }
    }
    fn save(&self) {
        save_task_record(&self.cfg.state_dir, &self.rec).unwrap();
    }
    fn commit(&self, file: &str, body: &str, msg: &str) {
        fs::write(self.wt.join(file), body).unwrap();
        git(&self.wt, &["add", file]);
        git(&self.wt, &["commit", "-m", msg]);
    }
    fn wait(&self, r: &Runner, extra: &[&str]) -> dot_bridge::cli::CliOutcome {
        let mut a = sv(&["wait", "--task-id", "t-demo-1"]);
        a.extend(sv(extra));
        run_with_runner(&a, r, Some(self.cfg.clone()))
    }
}
impl Drop for Fx {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

fn st_json(tree: &str, trunc: bool) -> String {
    json!({"ok":true,"result":{"snapshot":{"treeText":tree,"truncation":{"truncated":trunc}}}})
        .to_string()
}
fn issue_resp(ws: &str, comments: Value) -> String {
    json!({"ok":true,"result":{"issue":{"id":UUID,"identifier":"DEMO-110","url":"https://linear.app/acme/issue/DEMO-110/demo-task"},"meta":{"resolved":{"id":UUID,"identifier":"DEMO-110","workspaceId":ws},"partial":false,"includeErrors":[],"sections":{"comments":{"hasMore":false}}},"comments":comments}}).to_string()
}
fn doc_get(
    args: &[String],
    id: &str,
    slug: &str,
    body: &str,
    ov: Option<usize>,
) -> Result<CmdOutput, BridgeError> {
    let p = PathBuf::from(&args[args.iter().position(|a| a == "--out").unwrap() + 1]);
    fs::write(&p, body).unwrap();
    Ok(CmdOutput::ok(json!({"ok":true,"document":{"id":id,"slugId":slug,"issue":{"identifier":"DEMO-110"}},"outPath":p.to_string_lossy(),"bytes":ov.unwrap_or(body.len())}).to_string()))
}
fn make_wait_runner(
    comments: Value,
    sub: &'static str,
    did: &'static str,
    slug: &'static str,
    body: &'static str,
    delay1: bool,
) -> Runner {
    let (polls, t_gen) = (
        RefCell::new(0u32),
        format!("{TURN}  [99] button \"Stop\"\n"),
    );
    let dl = json!({"ok":true,"issue":"DEMO-110","documents":[{"id":did,"slugId":slug,"title":"R","url":format!("https://linear.app/acme/document/r-{slug}")}]}).to_string();
    Runner::handle(move |p, a| match (p, a[0].as_str()) {
        ("orca", "linear") => {
            *polls.borrow_mut() += 1;
            Ok(CmdOutput::ok(issue_resp(WS, comments.clone())))
        }
        ("orca", "computer") => Ok(CmdOutput::ok(st_json(
            if delay1 && *polls.borrow() == 1 {
                &t_gen
            } else if a.iter().any(|x| x == "--element-index") {
                sub
            } else {
                TURN
            },
            false,
        ))),
        ("linear-idx", _) if a[1] == "list" => {
            Ok(CmdOutput::ok(if delay1 && *polls.borrow() == 1 {
                r#"{"ok":true,"issue":"DEMO-110","documents":[]}"#.into()
            } else {
                dl.clone()
            }))
        }
        ("linear-idx", _) if a[1] == "get" => doc_get(a, did, slug, body, None),
        _ => Err(BridgeError::new("UNEXPECTED", 4, p)),
    })
}

#[test]
fn attribution_rejects_negated_interim_reply_other_task_id_and_subsequent_user_turn() {
    let c = LinearComment { id: "c-1".into(), body: "Done [task_id: t-demo-1] [status: completed] https://linear.app/acme/document/rep-abcd1234ef56".into(), body_truncated: false, created_at: "2026-12-12T20:00:00Z".into() };
    assert_eq!(
        evaluate_attribution(
            "t-demo-1",
            std::slice::from_ref(&c),
            Some("not [status: completed] yet [task_id: t-demo-1] abcd1234ef56")
        ),
        AttributionOutcome::Pending
    );
    assert_eq!(
        evaluate_attribution(
            "t-demo-1",
            &[c],
            Some("[task_id: t-demo-2] [status: completed] slugId: abcd1234ef56")
        ),
        AttributionOutcome::Pending
    );
    let tree = "window \"dot\"\n  [20] container \"你\"\n    [21] staticText \"[ORCA-DOT-TASK:t-demo-1]\\n[END-ORCA-DOT-TASK:t-demo-1]\"\n  [30] container \"你\"\n    [31] staticText \"next\"\n  [40] container \"dot\"\n    [41] staticText \"[task_id: t-demo-1] [status: completed] abcd1234ef56\"\n";
    let r = Runner::queue(vec![Ok(CmdOutput::ok(st_json(tree, false)))]);
    assert_eq!(
        read_turn_dot_reply_once(&r, &BridgeConfig::default(), "w1", "t-demo-1").unwrap(),
        TurnReplyPoll::NotFound
    );
}

#[test]
fn attribution_detects_same_length_text_replacement_and_requires_two_identical_settled_polls() {
    let cfg = BridgeConfig {
        settled_gap_ms: 1,
        ..BridgeConfig::default()
    };
    let base = "window \"dot\"\n  [20] container \"你\"\n    [21] staticText \"[ORCA-DOT-TASK:t-1]\\n[END-ORCA-DOT-TASK:t-1]\"\n  [25] container \"dot\"\n";
    let s1 = "  [25] container \"dot\"\n    [26] staticText \"[task_id: t-1] [status: completed] abcd1234ef56\"";
    let s2 = "  [25] container \"dot\"\n    [26] staticText \"[task_id: t-1] [status: completed] abcd1234ef99\"";
    let q = |a: &str, b: &str| {
        Runner::queue(vec![
            Ok(CmdOutput::ok(st_json(base, false))),
            Ok(CmdOutput::ok(st_json(a, false))),
            Ok(CmdOutput::ok(st_json(base, false))),
            Ok(CmdOutput::ok(st_json(b, false))),
        ])
    };
    assert_eq!(
        read_settled_turn_reply(&q(s1, s2), &cfg, "w1", "t-1").unwrap(),
        None
    );
    let r_stop = Runner::queue(vec![Ok(CmdOutput::ok(st_json(
        &format!("{base}  [99] button \"停止\"\n"),
        false,
    )))]);
    assert_eq!(
        read_settled_turn_reply(&r_stop, &cfg, "w1", "t-1").unwrap(),
        None
    );
    assert!(
        read_settled_turn_reply(&q(s1, s1), &cfg, "w1", "t-1")
            .unwrap()
            .unwrap()
            .contains("abcd1234ef56")
    );
}

#[test]
fn staged_arrival_comment_before_doc_list_and_reply_converges_without_permanent_ignore() {
    let fx = Fx::new("t8", "feat/demo-staged");
    fx.save();
    fx.commit("impl.txt", "done\n", "feat: staged impl (DEMO-110)");
    let rep = "# Final Report\nAll checks passed.\n";
    fs::write(fx.arch.join("DEMO-110-report-r1.md"), rep).unwrap();
    let cs = json!([{"id":"c-s1","body":"Summary [task_id: t-demo-1] [status: completed] https://linear.app/acme/document/report-newslug12345","bodyTruncated":false,"createdAt":"2026-12-12T20:01:00Z"},{"id":CID,"body":"plan","bodyTruncated":false,"createdAt":"2026-12-12T19:00:00Z"}]);
    let sub = "  [25] container \"dot\"\n    [26] staticText \"Done [task_id: t-demo-1] [status: completed] newslug12345\"";
    let r = make_wait_runner(cs, sub, "doc-new", "newslug12345", rep, true);
    assert_eq!(fx.wait(&r, &["--timeout", "30"]).exit_code, 0);
}

#[test]
fn blocked_precedence_overrides_partial_commits_and_preserves_context() {
    let fx = Fx::new("t9", "feat/demo-blocked");
    fx.save();
    fx.commit("partial.txt", "p\n", "wip: partial");
    let cs = json!([{"id":"c-b1","body":"Need decision [task_id: t-demo-1] [status: blocked] https://linear.app/acme/document/blk-blkslug12345","bodyTruncated":false,"createdAt":"2026-12-12T20:01:00Z"},{"id":CID,"body":"plan","bodyTruncated":false,"createdAt":"2026-12-12T19:00:00Z"}]);
    let sub = "  [25] container \"dot\"\n    [26] staticText \"Blocked [task_id: t-demo-1] [status: blocked]\"";
    let r = make_wait_runner(cs, sub, "doc-blk", "blkslug12345", "blocked details", false);
    let out = fx.wait(&r, &[]);
    assert_eq!(out.exit_code, 1);
    assert!(out.stdout.contains("DOT_TASK_BLOCKED"));
    let saved = load_task_record(&fx.cfg.state_dir, "t-demo-1").unwrap();
    assert_eq!(saved.status, "blocked");
    assert!(saved.blocked_reason.is_some());
}

#[test]
fn workspace_issue_uuid_binding_and_truncated_comment_body_rejection() {
    let fx = Fx::new("t10", "feat/demo-bind");
    fx.save();
    let r = Runner::queue(vec![Ok(CmdOutput::ok(issue_resp("ws-WRONG", json!([]))))]);
    let o = fx.wait(&r, &[]);
    assert_eq!(o.exit_code, 1);
    assert!(o.stdout.contains("LINEAR_IDENTITY_MISMATCH"));
    let trunc = LinearComment {
        id: "c-t".into(),
        body: "[task_id: t-demo-1] [status: completed] [slugId: newslug12345]".into(),
        body_truncated: true,
        created_at: "2026-12-12T20:00:00Z".into(),
    };
    assert_eq!(
        evaluate_attribution(
            "t-demo-1",
            &[trunc],
            Some("[task_id: t-demo-1] [status: completed] newslug12345")
        ),
        AttributionOutcome::Pending
    );
}

#[test]
fn mounted_doc_verification_rejects_symlink_cache_parent_mismatched_receipt_or_oversize_out() {
    let fx = Fx::new("t11", "feat/demo-doc");
    let docs = vec![MountedDocInfo {
        id: "doc-new".into(),
        slug_id: "newslug12345".into(),
        title: "R1".into(),
        url: "https://linear.app/acme/document/r1-newslug12345".into(),
    }];
    #[cfg(unix)]
    {
        let (out_d, tdir) = (
            fx.tmp.join("outside"),
            fx.cfg.state_dir.join("tasks").join(&fx.rec.task_id),
        );
        fs::create_dir_all(&out_d).unwrap();
        fs::create_dir_all(&tdir).unwrap();
        std::os::unix::fs::symlink(&out_d, tdir.join("docs")).unwrap();
        let e = fetch_and_verify_mounted_doc(
            &Runner::queue(vec![]),
            &fx.cfg,
            &fx.rec,
            &docs,
            "newslug12345",
        )
        .unwrap_err();
        assert_eq!((e.exit_code, e.code), (1, "SYMLINK_REJECTED"));
        fs::remove_file(tdir.join("docs")).unwrap();
    }
    let e_bad = fetch_and_verify_mounted_doc(
        &Runner::handle(|_, a| doc_get(a, "doc-WRONG", "newslug12345", "hi", None)),
        &fx.cfg,
        &fx.rec,
        &docs,
        "newslug12345",
    )
    .unwrap_err();
    assert_eq!(
        (e_bad.exit_code, e_bad.code),
        (1, "MOUNTED_DOC_RECEIPT_MISMATCH")
    );
    let e_big = fetch_and_verify_mounted_doc(
        &Runner::handle(|_, a| doc_get(a, "doc-new", "newslug12345", "hi", Some(9 * 1024 * 1024))),
        &fx.cfg,
        &fx.rec,
        &docs,
        "newslug12345",
    )
    .unwrap_err();
    assert_eq!((e_big.exit_code, e_big.code), (1, "MOUNTED_DOC_TOO_LARGE"));
}

#[test]
fn archive_baseline_diff_rejects_old_unchanged_file_or_content_mismatch_with_mounted_doc() {
    let mut fx = Fx::new("t12", "feat/demo-arch");
    fs::write(fx.arch.join("old-report.md"), "exact same body").unwrap();
    fx.rec.baseline_archive_files = snapshot_archive_dir(&fx.arch).unwrap();
    assert_eq!(
        verify_archive_matches_mounted_doc(&fx.arch, &fx.rec, "exact same body").unwrap(),
        None
    );
    fs::write(fx.arch.join("new-report.md"), "different content").unwrap();
    assert_eq!(
        verify_archive_matches_mounted_doc(&fx.arch, &fx.rec, "exact same body")
            .unwrap_err()
            .code,
        "ARCHIVE_DOC_MISMATCH"
    );
    fs::write(fx.arch.join("new-report.md"), "exact same body\r\n").unwrap();
    assert_eq!(
        verify_archive_matches_mounted_doc(&fx.arch, &fx.rec, "exact same body\n")
            .unwrap()
            .as_deref(),
        Some("new-report.md")
    );
}

#[test]
fn git_baseline_rejects_no_new_round_commits_branch_switch_dirty_tree_or_ai_trailer() {
    let fx = Fx::new("t13", "feat/demo-git");
    let r = Runner::queue(vec![]);
    assert_eq!(
        verify_round_commits(&r, &fx.rec).unwrap_err().code,
        "GIT_NO_ROUND_COMMITS"
    );
    fx.commit("a.txt", "1\n", "feat: clean");
    fs::write(fx.wt.join("dirty.txt"), "u\n").unwrap();
    assert_eq!(
        verify_round_commits(&r, &fx.rec).unwrap_err().code,
        "GIT_WORKTREE_DIRTY"
    );
    fs::remove_file(fx.wt.join("dirty.txt")).unwrap();
    fs::write(fx.wt.join("b.txt"), "2\n").unwrap();
    git(&fx.wt, &["add", "b.txt"]);
    git(
        &fx.wt,
        &[
            "commit",
            "-m",
            "feat: b",
            "-m",
            "Details\nCo-Authored-By: Claude <noreply@anthropic.com>",
        ],
    );
    assert_eq!(
        verify_round_commits(&r, &fx.rec).unwrap_err().code,
        "GIT_AI_ATTRIBUTION_DETECTED"
    );
    git(&fx.wt, &["checkout", "-b", "feat/other"]);
    assert_eq!(
        verify_round_commits(&r, &fx.rec).unwrap_err().code,
        "GIT_BRANCH_SWITCHED"
    );
}

#[test]
fn happy_path_end_to_end_completion_and_cross_process_wait_resume() {
    let fx = Fx::new("t14", "feat/demo-e2e");
    fx.save();
    let base_c =
        json!([{"id":CID,"body":"plan","bodyTruncated":false,"createdAt":"2026-12-12T19:00:00Z"}]);
    let r_to = Runner::handle(move |_, _| Ok(CmdOutput::ok(issue_resp(WS, base_c.clone()))));
    assert_eq!(fx.wait(&r_to, &["--timeout", "1"]).exit_code, 5);
    assert_eq!(
        load_task_record(&fx.cfg.state_dir, "t-demo-1")
            .unwrap()
            .status,
        "in_progress"
    );

    fx.commit("done.rs", "pub fn ok() {}\n", "feat: complete DEMO-110");
    let body = "# E2E Report\nSuccess\n";
    fs::write(fx.arch.join("DEMO-110-e2e.md"), body).unwrap();
    let done_c = json!([{"id":"c-d1","body":"All done [task_id: t-demo-1] [status: completed] https://linear.app/acme/document/e2e-e2eslug12345","bodyTruncated":false,"createdAt":"2026-12-12T20:10:00Z"},{"id":CID,"body":"plan","bodyTruncated":false,"createdAt":"2026-12-12T19:00:00Z"}]);
    let sub = "  [25] container \"dot\"\n    [26] staticText \"[task_id: t-demo-1] [status: completed] e2eslug12345\"";
    let r_done = make_wait_runner(done_c, sub, "doc-e2e", "e2eslug12345", body, false);
    assert_eq!(fx.wait(&r_done, &[]).exit_code, 0);
    let st = run_with_runner(
        &sv(&["status", "--task-id", "t-demo-1"]),
        &r_done,
        Some(fx.cfg.clone()),
    );
    assert_eq!(st.exit_code, 0);
    assert!(st.stdout.contains("e2eslug12345"));
}

#[test]
fn transient_linear_error_returns_recoverable_exit_4_preserving_in_progress_state() {
    let fx = Fx::new("t15", "feat/demo-trans");
    fx.save();
    let r = Runner::queue(vec![Ok(CmdOutput::err(1, "runtime_unavailable"))]);
    assert_eq!(fx.wait(&r, &[]).exit_code, 4);
    assert_eq!(
        load_task_record(&fx.cfg.state_dir, "t-demo-1")
            .unwrap()
            .status,
        "in_progress"
    );
}

#[test]
fn stateless_verify_reports_snapshot_without_claiming_round_completion() {
    let fx = Fx::new("t17", "feat/demo-snap");
    let snap = stateless_verify_snapshot(&Runner::queue(vec![]), &fx.wt, "main").unwrap();
    assert_eq!(
        (&snap["mode"], &snap["round_completed"]),
        (&json!("stateless_snapshot"), &json!(false))
    );
}

#[test]
fn lock_keeps_live_pid_across_long_tasks_and_blocks_concurrent_wait() {
    let fx = Fx::new("t16", "feat/demo-lock");
    let lp = fx.cfg.state_dir.join("tasks/t-lock.wait.lock");
    fs::create_dir_all(lp.parent().unwrap()).unwrap();
    fs::write(&lp, format!("pid={}\ncreated=1000\n", std::process::id())).unwrap();
    let e = PidLockGuard::acquire(&fx.cfg.state_dir, &lp, "WAIT_ALREADY_ACTIVE").unwrap_err();
    assert_eq!((e.exit_code, e.code), (4, "WAIT_ALREADY_ACTIVE"));
    fs::write(&lp, "pid=99999999\ncreated=1000\n").unwrap();
    drop(PidLockGuard::acquire(&fx.cfg.state_dir, &lp, "WAIT_ALREADY_ACTIVE").unwrap());
    assert!(!lp.exists());
}

type GitPred = Box<dyn Fn(&[String]) -> bool>;

struct FailGit<'a> {
    inner: &'a Runner,
    hit: GitPred,
}

impl ExternalRunner for FailGit<'_> {
    fn run_cmd(
        &self,
        p: &str,
        a: &[String],
        cwd: Option<&Path>,
        s: Option<&[u8]>,
        t: Duration,
    ) -> Result<CmdOutput, BridgeError> {
        if p == "git" && (self.hit)(a) {
            return Ok(CmdOutput {
                status: 128,
                stdout: String::new(),
                stderr: "injected".into(),
            });
        }
        self.inner.run_cmd(p, a, cwd, s, t)
    }
    fn sleep(&self, d: Duration) {
        self.inner.sleep(d);
    }
    fn now_epoch_secs(&self) -> u64 {
        self.inner.now_epoch_secs()
    }
}

fn is_hex_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[test]
fn wait_rejects_archive_parent_swapped_to_symlink_after_dispatch() {
    #[cfg(unix)]
    {
        let fx = Fx::new("tswap", "feat/demo-swap");
        fx.save();
        fx.commit("done.rs", "pub fn ok() {}\n", "feat: swap");
        let root = fx.arch.parent().unwrap().parent().unwrap().to_path_buf();
        let out_issue = fx.tmp.join("outside").join("DEMO-110");
        fs::create_dir_all(&out_issue).unwrap();
        fs::write(out_issue.join("DEMO-110-swap.md"), "# Swap\n").unwrap();
        fs::remove_dir_all(root.join("demo-proj")).unwrap();
        std::os::unix::fs::symlink(fx.tmp.join("outside"), root.join("demo-proj")).unwrap();

        let done_c = json!([
            {"id":"c-s1","body":"Done [task_id: t-demo-1] [status: completed] https://linear.app/acme/document/s-swapslug1234","bodyTruncated":false,"createdAt":"2026-12-12T20:10:00Z"},
            {"id":CID,"body":"plan","bodyTruncated":false,"createdAt":"2026-12-12T19:00:00Z"}
        ]);
        let sub = "  [25] container \"dot\"\n    [26] staticText \"[task_id: t-demo-1] [status: completed] swapslug1234\"";
        let r = make_wait_runner(done_c, sub, "doc-swap", "swapslug1234", "# Swap\n", false);
        let o = fx.wait(&r, &[]);
        assert_eq!(o.exit_code, 1, "stdout={}", o.stdout);
        assert!(o.stdout.contains("SYMLINK_REJECTED"), "stdout={}", o.stdout);
        assert_eq!(
            load_task_record(&fx.cfg.state_dir, "t-demo-1")
                .unwrap()
                .status,
            "in_progress"
        );
    }
}

#[test]
fn verify_round_commits_fails_closed_on_each_git_report_step() {
    let fx = Fx::new("tf3r", "feat/demo-f3r");
    fx.commit("a.rs", "pub fn a() {}\n", "feat: a");
    let base_r = Runner::queue(vec![]);
    assert!(verify_round_commits(&base_r, &fx.rec).is_ok());

    let preds: Vec<GitPred> = vec![
        Box::new(|a| {
            a.first().map(String::as_str) == Some("log")
                && a.iter().any(|x| x == "--format=%H%x09%s")
        }),
        Box::new(|a| {
            a.first().map(String::as_str) == Some("diff")
                && a.last()
                    .is_some_and(|r| r.contains("..") && !r.contains("..."))
        }),
        Box::new(|a| {
            a.first().map(String::as_str) == Some("diff")
                && a.last().is_some_and(|r| r.contains("..."))
        }),
    ];
    for hit in preds {
        let fg = FailGit {
            inner: &base_r,
            hit,
        };
        let e = verify_round_commits(&fg, &fx.rec).unwrap_err();
        assert_eq!((e.code, e.exit_code), ("GIT_VERIFY_ERROR", 1));
    }

    let mut bad_rec = fx.rec.clone();
    bad_rec.resolved_base_sha = "--output=/tmp/x".into();
    let e = verify_round_commits(&base_r, &bad_rec).unwrap_err();
    assert_eq!(e.code, "STATE_CORRUPT");
}

#[test]
fn stateless_verify_fails_closed_and_rejects_base_option_injection() {
    let fx = Fx::new("tf3s", "feat/demo-f3s");
    let r = Runner::queue(vec![]);
    let plain = fx.tmp.join("plain");
    fs::create_dir_all(&plain).unwrap();
    let e_plain = stateless_verify_snapshot(&r, &plain, "main").unwrap_err();
    assert_eq!((e_plain.code, e_plain.exit_code), ("WORKTREE_INVALID", 2));
    let cli_o = run_with_runner(
        &sv(&["verify", "-C", plain.to_str().unwrap(), "--base", "main"]),
        &r,
        Some(fx.cfg.clone()),
    );
    assert_eq!(cli_o.exit_code, 2);
    assert_eq!(
        serde_json::from_str::<Value>(&cli_o.stdout).unwrap()["ok"],
        false
    );

    let e_gitdir =
        stateless_verify_snapshot(&r, &fx.tmp.join("repo").join(".git"), "main").unwrap_err();
    assert_eq!(e_gitdir.code, "WORKTREE_INVALID");

    let p = fx.tmp.join("pwned");
    let e_inj =
        stateless_verify_snapshot(&r, &fx.wt, &format!("--output={}", p.display())).unwrap_err();
    assert_eq!((e_inj.code, e_inj.exit_code), ("INVALID_BASE_REF", 2));
    let any_pwned = fs::read_dir(&fx.tmp)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("pwned"));
    assert!(!any_pwned, "git diff must not write pwned file");

    assert_eq!(
        stateless_verify_snapshot(&r, &fx.wt, "no-such-branch")
            .unwrap_err()
            .code,
        "INVALID_BASE_REF"
    );

    let ok_v = stateless_verify_snapshot(&r, &fx.wt, "main").unwrap();
    assert_eq!(ok_v["clean"], true);
    assert!(is_hex_sha(ok_v["resolved_base_sha"].as_str().unwrap()));
    assert_eq!(ok_v["branch"], "feat/demo-f3s");

    git(&fx.wt, &["checkout", "--detach", "HEAD"]);
    let det_v = stateless_verify_snapshot(&r, &fx.wt, "main").unwrap();
    assert!(det_v["branch"].is_null());

    let fg = FailGit {
        inner: &r,
        hit: Box::new(|a| a.first().map(String::as_str) == Some("symbolic-ref")),
    };
    let e_128 = stateless_verify_snapshot(&fg, &fx.wt, "main").unwrap_err();
    assert_eq!((e_128.code, e_128.exit_code), ("GIT_VERIFY_ERROR", 1));
}

#[test]
fn attribution_tolerates_incidental_negation_and_filters_negated_slug() {
    let mk_c = |body: &str| LinearComment {
        id: "c-1".into(),
        body: body.into(),
        body_truncated: false,
        created_at: "2026-12-12T20:00:00Z".into(),
    };
    let blk_c =
        mk_c("Blocked because the API key is not configured [task_id: t-demo-1] [status: blocked]");
    assert!(matches!(
        evaluate_attribution("t-demo-1", &[blk_c], None),
        AttributionOutcome::Blocked { comment_id: Some(ref id), .. } if id == "c-1"
    ));

    let ok_c = mk_c(
        "All tests passed without warnings. [task_id: t-demo-1] [status: completed] https://linear.app/acme/document/rep-abcd1234ef56",
    );
    let ok_r = "Done without errors. [task_id: t-demo-1] [status: completed] slugId: abcd1234ef56";
    assert_eq!(
        evaluate_attribution("t-demo-1", std::slice::from_ref(&ok_c), Some(ok_r)),
        AttributionOutcome::Completed {
            comment_id: "c-1".into(),
            doc_slug_id: "abcd1234ef56".into()
        }
    );
    assert_eq!(
        evaluate_attribution(
            "t-demo-1",
            std::slice::from_ref(&ok_c),
            Some("[task_id: t-demo-1] [status: completed] not [slugId: abcd1234ef56]")
        ),
        AttributionOutcome::Pending
    );
    for pos_reply in [
        "[task_id: t-demo-1] [status: completed] [slugId: abcd1234ef56]",
        "[task_id: t-demo-1] [status: completed] `slugId: abcd1234ef56`",
        "[task_id: t-demo-1] [status: completed] abcd1234ef56",
    ] {
        assert_eq!(
            evaluate_attribution("t-demo-1", std::slice::from_ref(&ok_c), Some(pos_reply)),
            AttributionOutcome::Completed {
                comment_id: "c-1".into(),
                doc_slug_id: "abcd1234ef56".into()
            }
        );
    }

    assert!(extract_doc_slug_ids("not [slugId: abcd1234ef56]").is_empty());
    assert!(extract_doc_slug_ids("not slugId: abcd1234ef56").is_empty());
    assert_eq!(
        extract_doc_slug_ids("`slugId: abcd1234ef56`"),
        vec!["abcd1234ef56"]
    );
    assert_eq!(
        extract_doc_slug_ids("see https://linear.app/acme/document/rep-abcd1234ef56"),
        vec!["abcd1234ef56"]
    );
    assert_eq!(
        evaluate_attribution(
            "t-demo-1",
            std::slice::from_ref(&ok_c),
            Some("not yet [status: completed] [task_id: t-demo-1] abcd1234ef56")
        ),
        AttributionOutcome::Pending
    );
    assert_eq!(
        evaluate_attribution(
            "t-demo-1",
            &[ok_c],
            Some("尚未[status: completed] [task_id: t-demo-1] abcd1234ef56")
        ),
        AttributionOutcome::Pending
    );
    assert!(has_status_marker("notyet [status: completed]", "completed"));
    assert!(has_exact_task_id("[Summary [task_id: t-1]", "t-1"));
}
