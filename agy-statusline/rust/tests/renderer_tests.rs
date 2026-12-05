//! Comprehensive host-isolated integration tests for the `agy-statusline` renderer,
//! worktree Layer 1/2 detection, Unicode/CJK width, sanitization, and quota snapshot contract.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};

use agy_statusline::config::{build_palette, deep_merge, default_config};
use agy_statusline::fs_util::home_dir;
use agy_statusline::render::{
    RenderOptions, format_cache_hit, format_context_window, format_countdown, format_permission,
    format_quota_or_credits, format_tokens, normalize_home, render, resolve_model_name,
    resolve_project_dir, write_quota_snapshot,
};
use agy_statusline::text::{
    RESET, display_width, shorten_path, strip_ansi_csi, truncate_left_ellipsis,
};
use agy_statusline::worktree::detect_worktree_detail;

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

const ISOLATED_ENV_KEYS: &[&str] = &[
    "NO_COLOR",
    "AGY_STATUSLINE_CONFIG",
    "AGY_STATUSLINE_NO_SNAPSHOT",
    "AGY_STATUSLINE_DEBUG",
    "AGY_STATUSLINE_PET",
    "AGY_STATUSLINE_PET_FRAME",
    "AGY_DATA_DIR",
    "AGY_STATUSLINE_SKILL_ROOT",
    "COLUMNS",
];

struct Sandbox {
    root: PathBuf,
    data_dir: PathBuf,
    fake_skill_root: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "agy-sl-render-test-{name}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let data_dir = root.join("agy-data");
        let fake_skill_root = root.join("fake-skill");
        fs::create_dir_all(&data_dir).expect("create data_dir");
        fs::create_dir_all(&fake_skill_root).expect("create fake_skill_root");
        Self {
            root,
            data_dir,
            fake_skill_root,
        }
    }

    fn bin_cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agy-statusline"));
        for k in ISOLATED_ENV_KEYS {
            cmd.env_remove(k);
        }
        cmd.env("AGY_DATA_DIR", &self.data_dir)
            .env("AGY_STATUSLINE_SKILL_ROOT", &self.fake_skill_root);
        cmd
    }

    fn run_hot_path(
        &self,
        stdin_payload: &str,
        extra_env: &[(&str, &str)],
    ) -> (i32, String, String) {
        let mut cmd = self.bin_cmd();
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn agy-statusline");
        if let Some(mut sin) = child.stdin.take() {
            sin.write_all(stdin_payload.as_bytes())
                .expect("write stdin");
        }
        let out = child.wait_with_output().expect("wait output");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn obj(val: Value) -> Map<String, Value> {
    val.as_object().cloned().expect("expected JSON object")
}

fn strip_ansi(s: &str) -> String {
    strip_ansi_csi(s)
}

#[test]
fn display_width_cjk_emoji_vs16_zwj_and_nfd_truncation() {
    assert_eq!(display_width("\x1b[38;5;111mhello\x1b[0m"), 5);
    assert_eq!(display_width("中文abc"), 7);
    assert_eq!(display_width("e\u{0301}"), 1);
    assert_eq!(display_width("⚡"), 2);
    assert_eq!(display_width("⚡89%"), 5);
    assert_eq!(display_width("中文⚡89%"), 9);
    assert_eq!(display_width("⚡\u{fe0f}"), 2);
    assert_eq!(display_width("1\u{fe0f}\u{20e3}"), 1);
    assert_eq!(display_width("👩\u{200d}💻"), 2);

    assert_eq!(truncate_left_ellipsis("中文目录测试", 7), "…录测试");
    assert_eq!(truncate_left_ellipsis("中文", 2), "…");
    assert_eq!(truncate_left_ellipsis("abc", 1), "…");
    assert_eq!(truncate_left_ellipsis("abc", 0), "");
    // NFD combining mark must never detach onto leading ellipsis
    assert_eq!(truncate_left_ellipsis("cafe\u{0301}x", 2), "…x");
    assert_eq!(truncate_left_ellipsis("xa\u{0301}bc", 3), "…bc");
}

#[test]
fn resolve_project_dir_uri_unquote_and_normalize_home_and_shorten_path() {
    let d1 = resolve_project_dir(&obj(json!({
        "workspace": {"current_dir": "file:///Users/demo/my%20repo/%E4%B8%AD%E6%96%87"}
    })));
    assert_eq!(d1, "/Users/demo/my repo/中文");

    let d2 = resolve_project_dir(&obj(json!({
        "cwd": "file://localhost/tmp/dir#1"
    })));
    assert_eq!(d2, "/tmp/dir#1");

    let home = home_dir().display().to_string();
    assert_eq!(normalize_home(&home, true), "~");
    assert_eq!(normalize_home(&format!("{home}/a/b"), true), "~/a/b");
    assert_eq!(
        normalize_home(&format!("{home}2/a"), true),
        format!("{home}2/a")
    );
    assert_eq!(
        normalize_home(&format!("{home}/a"), false),
        format!("{home}/a")
    );
    assert_eq!(
        shorten_path("~/alpha/beta/project", 15, true),
        "~/a/b/project"
    );
    assert_eq!(
        shorten_path("~/alpha/beta/project", 15, false),
        "…/beta/project"
    );
}

#[test]
fn detect_worktree_main_detached_linked_submodule_and_corrupt_git() {
    let sb = Sandbox::new("wt-basic");
    let cfg = default_config();

    let repo = sb.root.join("main-repo");
    let git_dir = repo.join(".git");
    fs::create_dir_all(&git_dir).expect("mkdir");
    fs::write(git_dir.join("HEAD"), "ref: refs/heads/feat/abc\n").expect("write HEAD");
    let sub = repo.join("src").join("pkg");
    fs::create_dir_all(&sub).expect("mkdir");
    let d1 = detect_worktree_detail(
        &Map::new(),
        &sub.display().to_string(),
        &cfg,
        Some(&sb.data_dir),
    );
    assert_eq!((d1.label.as_str(), d1.is_linked), ("feat/abc", false));

    fs::write(git_dir.join("HEAD"), "abcdef1234567890\n").expect("write detached");
    let d2 = detect_worktree_detail(
        &Map::new(),
        &repo.display().to_string(),
        &cfg,
        Some(&sb.data_dir),
    );
    assert_eq!((d2.label.as_str(), d2.is_linked), ("abcdef1", false));

    // Linked worktree with relative gitdir
    let base = sb.root.join("bare");
    let wt_git = base.join(".git").join("worktrees").join("wt-alpha");
    fs::create_dir_all(&wt_git).expect("mkdir");
    fs::write(wt_git.join("HEAD"), "ref: refs/heads/topic\n").expect("write");
    fs::write(wt_git.join("commondir"), "../..\n").expect("write");
    let wt_dir = sb.root.join("wt-dir");
    fs::create_dir_all(&wt_dir).expect("mkdir");
    fs::write(
        wt_dir.join(".git"),
        "gitdir: ../bare/.git/worktrees/wt-alpha\n",
    )
    .expect("write");
    let d3 = detect_worktree_detail(
        &Map::new(),
        &wt_dir.display().to_string(),
        &cfg,
        Some(&sb.data_dir),
    );
    assert_eq!((d3.label.as_str(), d3.is_linked), ("topic", true));

    let cfg_name = deep_merge(&cfg, &json!({"worktree": {"label": "name"}}));
    let d4 = detect_worktree_detail(
        &Map::new(),
        &wt_dir.display().to_string(),
        &cfg_name,
        Some(&sb.data_dir),
    );
    assert_eq!((d4.label.as_str(), d4.is_linked), ("wt-alpha", true));

    // Submodule inside directory literally named "worktrees" must NOT be flagged linked
    let sub_parent = sb.root.join("worktrees").join("projA");
    let sub_git = sub_parent.join(".git").join("modules").join("libfoo");
    fs::create_dir_all(&sub_git).expect("mkdir");
    fs::write(sub_git.join("HEAD"), "ref: refs/heads/v1\n").expect("write");
    let submod_dir = sub_parent.join("libfoo");
    fs::create_dir_all(&submod_dir).expect("mkdir");
    fs::write(submod_dir.join(".git"), "gitdir: ../.git/modules/libfoo\n").expect("write");
    let d5 = detect_worktree_detail(
        &Map::new(),
        &submod_dir.display().to_string(),
        &cfg,
        Some(&sb.data_dir),
    );
    assert_eq!((d5.label.as_str(), d5.is_linked), ("v1", false));

    // Corrupt .git file with NUL byte must not crash
    let corrupt = sb.root.join("corrupt-repo");
    fs::create_dir_all(&corrupt).expect("mkdir");
    fs::write(corrupt.join(".git"), b"gitdir: bad\0path\n").expect("write");
    let d6 = detect_worktree_detail(
        &Map::new(),
        &corrupt.display().to_string(),
        &cfg,
        Some(&sb.data_dir),
    );
    assert_eq!((d6.label.as_str(), d6.is_linked), ("corrupt-repo", false));
}

#[test]
fn layer1_session_worktree_and_layer2_transcript_probe() {
    let sb = Sandbox::new("wt-layers");
    let cfg = default_config();
    let empty_settings = Map::new();

    let main_repo = sb.root.join("myrepo");
    fs::create_dir_all(main_repo.join(".git")).expect("mkdir");
    fs::write(
        main_repo.join(".git").join("HEAD"),
        "ref: refs/heads/main\n",
    )
    .expect("write");

    let wt_git = main_repo
        .join(".git")
        .join("worktrees")
        .join("myrepo-feat-ui");
    fs::create_dir_all(&wt_git).expect("mkdir");
    fs::write(wt_git.join("HEAD"), "ref: refs/heads/feat/ui\n").expect("write");
    fs::write(wt_git.join("commondir"), "../..\n").expect("write");
    let wt_dir = sb.root.join("myrepo-worktree").join("myrepo-feat-ui");
    fs::create_dir_all(wt_dir.join("src")).expect("mkdir");
    fs::write(
        wt_dir.join(".git"),
        format!("gitdir: {}\n", wt_git.display()),
    )
    .expect("write");

    let other_repo = sb.root.join("other-repo");
    fs::create_dir_all(other_repo.join(".git")).expect("mkdir");
    fs::write(
        other_repo.join(".git").join("HEAD"),
        "ref: refs/heads/main\n",
    )
    .expect("write");
    let other_wt_git = other_repo.join(".git").join("worktrees").join("other-feat");
    fs::create_dir_all(&other_wt_git).expect("mkdir");
    fs::write(other_wt_git.join("HEAD"), "ref: refs/heads/feat/other\n").expect("write");
    fs::write(other_wt_git.join("commondir"), "../..\n").expect("write");
    let other_wt_dir = sb.root.join("other-wt");
    fs::create_dir_all(&other_wt_dir).expect("mkdir");
    fs::write(
        other_wt_dir.join(".git"),
        format!("gitdir: {}\n", other_wt_git.display()),
    )
    .expect("write");

    let cid = "test-conv-001";
    let brain_conv = sb.data_dir.join("brain").join(cid);
    let scratch = brain_conv.join("scratch");
    let logs_dir = brain_conv.join(".system_generated").join("logs");
    fs::create_dir_all(&scratch).expect("mkdir");
    fs::create_dir_all(&logs_dir).expect("mkdir");
    let transcript = logs_dir.join("transcript.jsonl");

    // Layer 1 active worktree.json takes precedence and suppresses main repo's vcs.dirty
    fs::write(
        scratch.join("worktree.json"),
        json!({
            "version": 1,
            "state": "active",
            "main_dir": main_repo.display().to_string(),
            "worktree_path": wt_dir.display().to_string(),
            "worktree_name": "myrepo-feat-ui",
            "branch": "feat/ui"
        })
        .to_string(),
    )
    .expect("write worktree.json");

    let payload = obj(json!({
        "session_id": cid,
        "transcript_path": transcript.display().to_string(),
        "workspace": {"current_dir": main_repo.display().to_string()},
        "vcs": {"branch": "main", "dirty": true},
        "model": {"display_name": "G4"},
        "terminal_width": 120
    }));
    let rendered_l1 = strip_ansi(&render(
        &payload,
        RenderOptions {
            config: Some(&cfg),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            no_pet: true,
            ..Default::default()
        },
    ));
    assert!(rendered_l1.contains("⎇ feat/ui"), "l1={rendered_l1}");
    assert!(!rendered_l1.contains("⎇ ~feat/ui"));
    assert!(!rendered_l1.contains("feat/ui*"));

    // Switching workspace to other_repo rejects myrepo's worktree.json
    let mut payload_other = payload.clone();
    payload_other.insert(
        "workspace".to_string(),
        json!({"current_dir": other_repo.display().to_string()}),
    );
    let d_other = detect_worktree_detail(
        &payload_other,
        &other_repo.display().to_string(),
        &cfg,
        Some(&sb.data_dir),
    );
    assert_eq!((d_other.label.as_str(), d_other.is_linked), ("main", false));

    // Layer 2 transcript probe with double-JSON-encoded args
    fs::remove_file(scratch.join("worktree.json")).expect("unlink");
    let line1 = json!({
        "step_index": 1,
        "tool_calls": [
            {"name": "edit_file", "args": {"Path": serde_json::to_string(&wt_dir.join("src").join("app.py").display().to_string()).unwrap()}},
            {"name": "read_file", "args": {"Path": serde_json::to_string(&other_wt_dir.join("README.md").display().to_string()).unwrap()}}
        ]
    })
    .to_string();
    fs::write(&transcript, format!("{line1}\n")).expect("write transcript");

    let rendered_l2 = strip_ansi(&render(
        &payload,
        RenderOptions {
            config: Some(&cfg),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            no_pet: true,
            ..Default::default()
        },
    ));
    assert!(rendered_l2.contains("⎇ ~feat/ui"), "l2={rendered_l2}");
    assert!(scratch.join("wt_probe_cache.json").is_file());

    // Appending plain text preserves cached worktree detection
    let mut fp = OpenOptions::new()
        .append(true)
        .open(&transcript)
        .expect("open");
    writeln!(fp, "{}", json!({"step_index": 2, "content": "plain reply"})).expect("append");
    drop(fp);
    let rendered_l2_cached = strip_ansi(&render(
        &payload,
        RenderOptions {
            config: Some(&cfg),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            no_pet: true,
            ..Default::default()
        },
    ));
    assert!(rendered_l2_cached.contains("⎇ ~feat/ui"));

    // Exited watermark blocks pre-exit lines
    let offset_now = fs::metadata(&transcript).expect("meta").len();
    fs::write(
        scratch.join("worktree.json"),
        json!({"version": 1, "state": "exited", "exit_transcript_offset": offset_now}).to_string(),
    )
    .expect("write exited");
    let rendered_exited = strip_ansi(&render(
        &payload,
        RenderOptions {
            config: Some(&cfg),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            no_pet: true,
            ..Default::default()
        },
    ));
    assert!(
        rendered_exited.contains("⎇ main*"),
        "exited={rendered_exited}"
    );
    assert!(!rendered_exited.contains("feat/ui"));

    // New tool call AFTER exit_transcript_offset is detected
    let mut fp2 = OpenOptions::new()
        .append(true)
        .open(&transcript)
        .expect("open");
    writeln!(
        fp2,
        "{}",
        json!({
            "step_index": 3,
            "tool_calls": [{
                "name": "run_command",
                "args": {"CommandLine": serde_json::to_string(&format!("git -C '{}' status", wt_dir.display())).unwrap()}
            }]
        })
    )
    .expect("append");
    drop(fp2);
    let rendered_reentered = strip_ansi(&render(
        &payload,
        RenderOptions {
            config: Some(&cfg),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            no_pet: true,
            ..Default::default()
        },
    ));
    assert!(
        rendered_reentered.contains("⎇ ~feat/ui"),
        "reentered={rendered_reentered}"
    );

    // Disabling auto_detect_from_transcript suppresses Layer 2
    let cfg_no_auto = deep_merge(
        &cfg,
        &json!({"worktree": {"auto_detect_from_transcript": false}}),
    );
    let rendered_no_auto = strip_ansi(&render(
        &payload,
        RenderOptions {
            config: Some(&cfg_no_auto),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            no_pet: true,
            ..Default::default()
        },
    ));
    assert!(rendered_no_auto.contains("⎇ main*"));

    // Deleting worktree directory clears stale Layer 2 detection immediately
    fs::remove_dir_all(&wt_dir).expect("rm wt_dir");
    let rendered_deleted = strip_ansi(&render(
        &payload,
        RenderOptions {
            config: Some(&cfg),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            no_pet: true,
            ..Default::default()
        },
    ));
    assert!(rendered_deleted.contains("⎇ main*"));
}

#[test]
fn foreign_transcript_path_falls_back_to_session_id_brain_dir() {
    let sb = Sandbox::new("wt-foreign-tp");
    let cfg = default_config();

    let main_repo = sb.root.join("myrepo");
    fs::create_dir_all(main_repo.join(".git")).expect("mkdir");
    fs::write(
        main_repo.join(".git").join("HEAD"),
        "ref: refs/heads/main\n",
    )
    .expect("write");
    let wt_git = main_repo
        .join(".git")
        .join("worktrees")
        .join("myrepo-feat-fix");
    fs::create_dir_all(&wt_git).expect("mkdir");
    fs::write(wt_git.join("HEAD"), "ref: refs/heads/feat/fix\n").expect("write");
    fs::write(wt_git.join("commondir"), "../..\n").expect("write");
    let wt_dir = sb.root.join("myrepo-worktree").join("myrepo-feat-fix");
    fs::create_dir_all(wt_dir.join("src")).expect("mkdir");
    fs::write(
        wt_dir.join(".git"),
        format!("gitdir: {}\n", wt_git.display()),
    )
    .expect("write");

    let cid = "conv-foreign-1";
    let brain_conv = sb.data_dir.join("brain").join(cid);
    let scratch = brain_conv.join("scratch");
    let logs_dir = brain_conv.join(".system_generated").join("logs");
    fs::create_dir_all(&scratch).expect("mkdir");
    fs::create_dir_all(&logs_dir).expect("mkdir");

    let foreign_tp = sb
        .root
        .join("foreign-data")
        .join("brain")
        .join(cid)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let main_dir = main_repo.display().to_string();
    let payload = obj(json!({
        "session_id": cid,
        "conversation_id": cid,
        "transcript_path": foreign_tp.display().to_string(),
        "workspace": {"current_dir": main_dir},
        "terminal_width": 120
    }));

    // Layer 1: worktree.json under the real data dir is found despite the foreign transcript_path
    fs::write(
        scratch.join("worktree.json"),
        json!({
            "version": 1,
            "state": "active",
            "main_dir": main_dir,
            "worktree_path": wt_dir.display().to_string(),
            "branch": "feat/fix"
        })
        .to_string(),
    )
    .expect("write worktree.json");
    let d_l1 = detect_worktree_detail(&payload, &main_dir, &cfg, Some(&sb.data_dir));
    assert_eq!(
        (d_l1.label.as_str(), d_l1.is_linked, d_l1.is_auto_detected),
        ("feat/fix", true, false)
    );

    // Layer 2: transcript is re-selected from the real data dir
    fs::remove_file(scratch.join("worktree.json")).expect("unlink");
    let line = json!({
        "step_index": 1,
        "tool_calls": [{
            "name": "run_command",
            "args": {"CommandLine": serde_json::to_string(&format!("git -C '{}' status", wt_dir.display())).unwrap()}
        }]
    });
    fs::write(logs_dir.join("transcript.jsonl"), format!("{line}\n")).expect("write transcript");
    let d_l2 = detect_worktree_detail(&payload, &main_dir, &cfg, Some(&sb.data_dir));
    assert_eq!(
        (d_l2.label.as_str(), d_l2.is_linked, d_l2.is_auto_detected),
        ("feat/fix", true, true)
    );
    assert!(scratch.join("wt_probe_cache.json").is_file());
    assert!(!sb.root.join("foreign-data").exists());

    // Artifact dir wins but has no transcript: a real payload transcript elsewhere is still probed
    let other_logs = sb
        .root
        .join("other-data")
        .join("brain")
        .join(cid)
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&other_logs).expect("mkdir");
    fs::write(other_logs.join("transcript.jsonl"), format!("{line}\n")).expect("write other");
    fs::remove_file(logs_dir.join("transcript.jsonl")).expect("unlink");
    fs::remove_file(scratch.join("wt_probe_cache.json")).expect("unlink cache");
    let mut art_payload = payload.clone();
    art_payload.insert(
        "artifactDirectoryPath".to_string(),
        json!(brain_conv.join("artifacts").display().to_string()),
    );
    art_payload.insert(
        "transcript_path".to_string(),
        json!(other_logs.join("transcript.jsonl").display().to_string()),
    );
    let d_art = detect_worktree_detail(&art_payload, &main_dir, &cfg, Some(&sb.data_dir));
    assert_eq!(
        (d_art.label.as_str(), d_art.is_auto_detected),
        ("feat/fix", true)
    );

    // Without a session id there is no fallback: stays on the main branch
    let mut no_cid = payload.clone();
    no_cid.remove("session_id");
    no_cid.remove("conversation_id");
    let d_none = detect_worktree_detail(&no_cid, &main_dir, &cfg, Some(&sb.data_dir));
    assert_eq!((d_none.label.as_str(), d_none.is_linked), ("main", false));
}

#[test]
fn layer2_partial_line_over_64kb_switch_dual_watermarks_and_symlinks() {
    let sb = Sandbox::new("wt-edge");
    let cfg = default_config();
    let empty_settings = Map::new();

    let main_repo = sb.root.join("bigrepo");
    fs::create_dir_all(main_repo.join(".git")).expect("mkdir");
    fs::write(
        main_repo.join(".git").join("HEAD"),
        "ref: refs/heads/main\n",
    )
    .expect("write");

    let make_wt = |wt_name: &str, branch: &str, folder: &str| -> PathBuf {
        let wt_git = main_repo.join(".git").join("worktrees").join(wt_name);
        fs::create_dir_all(&wt_git).expect("mkdir");
        fs::write(wt_git.join("HEAD"), format!("ref: refs/heads/{branch}\n")).expect("write");
        fs::write(wt_git.join("commondir"), "../..\n").expect("write");
        let wt_d = sb.root.join(folder);
        fs::create_dir_all(wt_d.join("src")).expect("mkdir");
        fs::write(wt_d.join(".git"), format!("gitdir: {}\n", wt_git.display())).expect("write");
        wt_d
    };

    let wt_a = make_wt("bigrepo-feat-a", "feat/a", "bigrepo-worktree/wt-a");
    let wt_b = make_wt("bigrepo-feat-b", "feat/b", "bigrepo-worktree/it's wt-b");

    let cid = "conv-edge-1";
    let brain_conv = sb.data_dir.join("brain").join(cid);
    let scratch = brain_conv.join("scratch");
    let logs_dir = brain_conv.join(".system_generated").join("logs");
    fs::create_dir_all(&scratch).expect("mkdir");
    fs::create_dir_all(&logs_dir).expect("mkdir");
    let transcript = logs_dir.join("transcript.jsonl");
    let transcript_full = logs_dir.join("transcript_full.jsonl");

    let payload = obj(json!({
        "artifactDirectoryPath": brain_conv.join("artifacts").display().to_string(),
        "transcript_path": transcript_full.display().to_string(),
        "workspace": {"current_dir": main_repo.display().to_string()},
        "model": {"display_name": "G4"},
        "terminal_width": 120
    }));

    // 1. Partial non-newline-terminated JSONL line must NOT be dropped on next render
    let full_line_a = format!(
        "{}\n",
        json!({"step_index": 1, "tool_calls": [{"name": "edit_file", "args": {"Path": serde_json::to_string(&wt_a.join("src").join("x.py").display().to_string()).unwrap()}}]})
    );
    fs::write(&transcript, &full_line_a.as_bytes()[..40]).expect("write partial");
    fs::write(&transcript_full, format!("{}\n", "x".repeat(1000))).expect("write full");
    let d_part = detect_worktree_detail(
        &payload,
        &main_repo.display().to_string(),
        &cfg,
        Some(&sb.data_dir),
    );
    assert_eq!((d_part.label.as_str(), d_part.is_linked), ("main", false));

    fs::write(&transcript, full_line_a.as_bytes()).expect("write full line");
    let d_full = detect_worktree_detail(
        &payload,
        &main_repo.display().to_string(),
        &cfg,
        Some(&sb.data_dir),
    );
    assert_eq!((d_full.label.as_str(), d_full.is_linked), ("feat/a", true));

    // 2. label="name" and auto_prefix="" in Layer 2
    let cfg_np = deep_merge(
        &cfg,
        &json!({"worktree": {"label": "name", "auto_prefix": ""}}),
    );
    let rendered_np = strip_ansi(&render(
        &payload,
        RenderOptions {
            config: Some(&cfg_np),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            no_pet: true,
            ..Default::default()
        },
    ));
    assert!(rendered_np.contains("⎇ bigrepo-feat-a"));
    assert!(!rendered_np.contains("~bigrepo-feat-a"));

    // 3. >64KB padding + worktree A -> B switch
    let padding_line = json!({"step_index": 2, "content": "p".repeat(70_000)}).to_string();
    let switch_line = json!({
        "step_index": 4,
        "tool_calls": [{"name": "run_command", "args": {"CommandLine": format!("git -C \"{}\" status", wt_b.display())}}]
    })
    .to_string();
    let mut fp = OpenOptions::new()
        .append(true)
        .open(&transcript)
        .expect("open");
    writeln!(fp, "{padding_line}").expect("write pad");
    writeln!(fp, "{switch_line}").expect("write switch");
    drop(fp);
    let d_sw = detect_worktree_detail(
        &payload,
        &main_repo.display().to_string(),
        &cfg,
        Some(&sb.data_dir),
    );
    assert_eq!((d_sw.label.as_str(), d_sw.is_linked), ("feat/b", true));

    // 4. Dual per-file exit_transcript_offsets: transcript_full offset > transcript size must NOT blind Layer 2
    let cur_sz = fs::metadata(&transcript).expect("meta").len();
    fs::write(
        scratch.join("worktree.json"),
        json!({
            "version": 1,
            "state": "exited",
            "common_dir": main_repo.join(".git").display().to_string(),
            "exit_transcript_offset": cur_sz,
            "exit_transcript_offsets": {
                "transcript.jsonl": cur_sz,
                "transcript_full.jsonl": cur_sz * 5
            }
        })
        .to_string(),
    )
    .expect("write dual");
    let d_ex = detect_worktree_detail(
        &payload,
        &main_repo.display().to_string(),
        &cfg,
        Some(&sb.data_dir),
    );
    assert_eq!((d_ex.label.as_str(), d_ex.is_linked), ("main", false));

    let mut fp2 = OpenOptions::new()
        .append(true)
        .open(&transcript)
        .expect("open");
    writeln!(
        fp2,
        "{}",
        json!({"step_index": 5, "tool_calls": [{"name": "edit_file", "args": {"Path": serde_json::to_string(&wt_a.join("src").join("y.py").display().to_string()).unwrap()}}]})
    )
    .expect("append");
    drop(fp2);
    let d_back = detect_worktree_detail(
        &payload,
        &main_repo.display().to_string(),
        &cfg,
        Some(&sb.data_dir),
    );
    assert_eq!((d_back.label.as_str(), d_back.is_linked), ("feat/a", true));

    // 5. NUL bytes in current_dir or transcript_path never crash
    let bad_payload = obj(json!({
        "workspace": {"current_dir": "/tmp/bad\u{0000}dir/sub"},
        "transcript_path": "/tmp/bad\u{0000}.jsonl",
        "terminal_width": 80
    }));
    let out_bad = render(
        &bad_payload,
        RenderOptions {
            config: Some(&cfg),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            no_pet: true,
            ..Default::default()
        },
    );
    assert!(!out_bad.contains('\n'));

    // 6. Symlinked main repo path resolves Layer 1 cleanly
    let repo_sym = sb.root.join("bigrepo-link");
    symlink(&main_repo, &repo_sym).expect("symlink");
    fs::write(
        scratch.join("worktree.json"),
        json!({
            "version": 1,
            "state": "active",
            "main_dir": main_repo.display().to_string(),
            "worktree_path": wt_a.display().to_string(),
            "branch": "feat/a"
        })
        .to_string(),
    )
    .expect("write");
    let mut sym_payload = payload.clone();
    sym_payload.insert(
        "workspace".to_string(),
        json!({"current_dir": repo_sym.display().to_string()}),
    );
    let d_sym = detect_worktree_detail(
        &sym_payload,
        &repo_sym.display().to_string(),
        &cfg,
        Some(&sb.data_dir),
    );
    assert_eq!((d_sym.label.as_str(), d_sym.is_linked), ("feat/a", true));
}

#[test]
fn permission_model_context_cache_and_quota_segments() {
    let sb = Sandbox::new("segments");
    let cfg = default_config();
    let pal = build_palette(&cfg, false);
    let empty_settings = Map::new();

    // Permissions
    let p_plan = format_permission(
        &obj(json!({"cycle_mode": "plan"})),
        &empty_settings,
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&p_plan), "plan");
    assert!(p_plan.contains(&pal["sky"]));

    let p_edits = format_permission(
        &obj(json!({"cycle_mode": "accept-edits"})),
        &empty_settings,
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&p_edits), "accept-edits");
    assert!(p_edits.contains(&pal["yellow"]));

    let p_auto = format_permission(
        &obj(json!({"cycle_mode": "auto"})),
        &empty_settings,
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&p_auto), "auto");
    assert!(p_auto.contains(&pal["amber"]));

    let p_sb = format_permission(
        &obj(json!({"sandbox": {"enabled": true}})),
        &empty_settings,
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&p_sb), "sandbox");
    assert!(p_sb.contains(&pal["green"]));

    let p_set = format_permission(&Map::new(), &obj(json!({"agentMode": "ask"})), &cfg, &pal);
    assert_eq!(strip_ansi(&p_set), "ask");
    assert!(p_set.contains(&pal["green"]));

    let p_def = format_permission(&Map::new(), &empty_settings, &cfg, &pal);
    assert_eq!(strip_ansi(&p_def), "default");
    assert!(p_def.contains(&pal["green"]));

    // Model + effort + null fallback
    assert_eq!(
        resolve_model_name(
            &obj(
                json!({"model": {"id": "gemini-4-neon", "display_name": "Gemini 4 Neon", "effort": "high"}})
            ),
            &empty_settings
        ),
        "Gemini 4 Neon (high)"
    );
    assert_eq!(
        resolve_model_name(
            &obj(json!({"model": {"display_name": "Gemini 4 Neon (XHigh)", "effort": "xhigh"}})),
            &empty_settings
        ),
        "Gemini 4 Neon (XHigh)"
    );
    assert_eq!(
        resolve_model_name(
            &obj(json!({"model": null})),
            &obj(json!({"model": "Gemini 4 Carbon"}))
        ),
        "Gemini 4 Carbon"
    );
    assert_eq!(
        resolve_model_name(&obj(json!({"model": null})), &empty_settings),
        "--"
    );

    // Context window
    let ctx1 = format_context_window(
        &obj(json!({"context_window": {"used_tokens": 109_000, "context_window_size": 1_048_576}})),
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&ctx1), "109k/1M");
    assert!(ctx1.contains(&pal["teal"]));

    let ctx2 = format_context_window(
        &obj(
            json!({"context_window": {"current_usage": {"input_tokens": 650_000, "cache_read_tokens": 50_000}, "max_tokens": 1_000_000}}),
        ),
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&ctx2), "700k/1M");
    assert!(ctx2.contains(&pal["amber"]));

    let ctx3 = format_context_window(
        &obj(
            json!({"context_window": {"context_window_size": 1_000_000, "used_percentage": 88, "current_usage": {"input_tokens": 0, "cache_read_input_tokens": 0}}}),
        ),
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&ctx3), "880k/1M");
    assert!(ctx3.contains(&pal["red"]));

    let ctx4 = format_context_window(
        &obj(
            json!({"context_window": {"context_window_size": 1_000_000, "total_input_tokens": 2_500_000}}),
        ),
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&ctx4), "--");

    assert_eq!(format_tokens(999_500.0), "1M");
    assert_eq!(format_tokens(1_048_576.0), "1M");
    assert_eq!(format_tokens(1_500_000.0), "1.5M");
    assert_eq!(format_tokens(45_200.0), "45.2k");
    assert_eq!(format_tokens(0.0), "0");
    assert_eq!(format_tokens(f64::NAN), "0");

    // Cache hit
    let hi = format_cache_hit(
        &obj(
            json!({"context_window": {"current_usage": {"input_tokens": 12_000, "cache_read_input_tokens": 97_000, "cache_creation_input_tokens": 0}}}),
        ),
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&hi), "⚡89%");
    assert!(hi.contains(&pal["green"]));

    let mid = format_cache_hit(
        &obj(
            json!({"context_window": {"current_usage": {"input_tokens": 30_000, "cache_creation_input_tokens": 20_000, "cache_read_input_tokens": 50_000}}}),
        ),
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&mid), "⚡50%");
    assert!(mid.contains(&pal["amber"]));

    let create_only = format_cache_hit(
        &obj(json!({"context_window": {"current_usage": {"cache_creation_input_tokens": 5_000}}})),
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&create_only), "⚡0%");
    assert!(create_only.contains(&pal["muted"]));

    let empty_zero = format_cache_hit(
        &obj(
            json!({"context_window": {"current_usage": {"input_tokens": 0, "cache_read_input_tokens": 0}}}),
        ),
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&empty_zero), "⚡--");

    let cfg_hide = deep_merge(&cfg, &json!({"cache": {"hide_when_empty": true}}));
    assert_eq!(format_cache_hit(&Map::new(), &cfg_hide, &pal), "");

    let cfg_tok = deep_merge(&cfg, &json!({"cache": {"icon": "c:", "style": "tokens"}}));
    assert_eq!(
        strip_ansi(&format_cache_hit(
            &obj(
                json!({"context_window": {"current_usage": {"input_tokens": 10_000, "cache_read_tokens": 90_000}}})
            ),
            &cfg_tok,
            &pal
        )),
        "c:90k"
    );
    let cfg_both = deep_merge(&cfg, &json!({"cache": {"style": "both"}}));
    assert_eq!(
        strip_ansi(&format_cache_hit(
            &obj(
                json!({"context_window": {"current_usage": {"input_tokens": 10_000, "cache_read_input_tokens": 90_000}}})
            ),
            &cfg_both,
            &pal
        )),
        "⚡90%(90k)"
    );
    assert_eq!(
        strip_ansi(&format_cache_hit(
            &obj(json!({"context_window": {"cache_hit_percentage": 75}})),
            &cfg_both,
            &pal
        )),
        "⚡75%"
    );

    let rendered = strip_ansi(&render(
        &obj(json!({
            "workspace": {"current_dir": "/tmp/demo"},
            "cycle_mode": "auto",
            "model": {"display_name": "Gemini 4 Neon"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 12_000, "cache_read_input_tokens": 97_000}
            },
            "quota": {"gemini-5h": {"remaining_fraction": 0.94}},
            "terminal_width": 110
        })),
        RenderOptions {
            config: Some(&cfg),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            no_pet: true,
            ..Default::default()
        },
    ));
    assert!(
        rendered.contains("109k/1M · ⚡89% · 94%"),
        "rendered={rendered}"
    );

    // Quota variants
    let q_payload = obj(json!({
        "quota": {
            "gemini-disabled": {"remaining_fraction": 0.0, "disabled": true},
            "gemini-weekly": {"remaining_fraction": 0.66, "reset_in_seconds": 400_000},
            "gemini-5h": {"remaining_fraction": 0.15, "reset_in_seconds": 5_400},
            "3p-5h": {"remaining_fraction": 0.90, "reset_in_seconds": 10_000},
            "3p-weekly": {"remaining_fraction": 0.80, "reset_in_seconds": 200_000}
        }
    }));
    let g_out = format_quota_or_credits(&q_payload, "Gemini 4 Neon (XHigh)", &cfg, &pal);
    assert_eq!(strip_ansi(&g_out), "5h 15%(1h30m) · 7d 66%");
    assert!(g_out.contains(&pal["red"]));

    let c_out = format_quota_or_credits(&q_payload, "Claude Opus 4.6", &cfg, &pal);
    assert_eq!(strip_ansi(&c_out), "5h 90% · 7d 80%");
    assert!(c_out.contains(&pal["green"]));

    let unk_out = strip_ansi(&format_quota_or_credits(
        &obj(
            json!({"quota": {"gemini-5h": {"remaining_fraction": 0.9}, "3p-5h": {"remaining_fraction": 0.4}}}),
        ),
        "--",
        &cfg,
        &pal,
    ));
    assert!(unk_out.contains("90%") && unk_out.contains("40%"));

    let list_q = obj(json!({
        "quota": [
            {"id": "custom-bucket", "remaining_percentage": 80},
            {"name": "gemini-argon", "remaining_fraction": 0.70},
            {"bucket": "gemini-weekly", "remaining_fraction": 0.60},
            {"name": "gemini-5h", "remaining_fraction": 0.55}
        ]
    }));
    let cfg_nofilter = deep_merge(&cfg, &json!({"quota": {"filter_by_model": false}}));
    assert_eq!(
        strip_ansi(&format_quota_or_credits(
            &list_q,
            "Gemini 4 Neon",
            &cfg_nofilter,
            &pal
        )),
        "5h 55% · 7d 60% · argon 70% · custom-bucket 80%"
    );

    let single_out = format_quota_or_credits(
        &obj(json!({"quota": {"remaining_percentage": 45}})),
        "Gemini 4",
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&single_out), "45%");
    assert!(single_out.contains(&pal["amber"]));

    let amt_ok = format_quota_or_credits(
        &obj(json!({"quota": {"g1-credits": {"remaining_amount": 500}}})),
        "Gemini 4",
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&amt_ok), "g1-credits 500");
    assert!(amt_ok.contains(&pal["green"]));

    let amt_zero = format_quota_or_credits(
        &obj(json!({"quota": {"g1-credits": {"remaining_amount": 0, "reset_in_seconds": 3_600}}})),
        "Gemini 4",
        &cfg,
        &pal,
    );
    assert_eq!(strip_ansi(&amt_zero), "g1-credits 0(1h)");
    assert!(amt_zero.contains(&pal["red"]));

    assert_eq!(format_countdown(Some(&json!(86400))), "1d");
    assert_eq!(format_countdown(Some(&json!(90000))), "1d1h");
    assert_eq!(format_countdown(Some(&json!(3600))), "1h");
    assert_eq!(format_countdown(Some(&json!(5400))), "1h30m");
    assert_eq!(format_countdown(Some(&json!(1800))), "30m");
    assert_eq!(format_countdown(Some(&json!(10))), "1m");
    for bad in [json!(0), json!(-5), Value::Null, json!(true), json!("60")] {
        assert_eq!(format_countdown(Some(&bad)), "");
    }

    // Bool guard for terminal_width
    let out_bool = render(
        &obj(json!({"terminal_width": true, "workspace": {"current_dir": "/tmp/demo"}})),
        RenderOptions {
            config: Some(&cfg),
            settings: Some(&empty_settings),
            no_pet: true,
            ..Default::default()
        },
    );
    assert!(display_width(&out_bool) > 10);
}

#[test]
fn sanitization_blocks_newlines_and_terminal_escapes() {
    let sb = Sandbox::new("sanitize");
    let cfg = deep_merge(
        &default_config(),
        &json!({
            "separator": " \n· ",
            "colors": {"path": "\x1b]0;pwn\x07\x1b[31m", "model": "\x1b[38;5;250m"},
            "pet": {"name": "mochi\x1b]0;pwn\x07\nline2"}
        }),
    );
    let payload = obj(json!({
        "workspace": {"current_dir": "file:///tmp/repo%0Ainjected%1B%5D0%3Bpwn%07"},
        "vcs": {"branch": "feat/\u{009b}31mred\x1b]52;c;ZGF0YQ==\x07\nline2"},
        "model": "G4\r\x1b[2Kfake",
        "credits": "100\t\x1b]8;;https://evil\x07click\x1b]8;;\x07",
        "terminal_width": 140
    }));
    let empty_settings = Map::new();
    let out_single = render(
        &payload,
        RenderOptions {
            config: Some(&cfg),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            no_pet: true,
            ..Default::default()
        },
    );
    assert!(!out_single.contains('\n'));

    let out = render(
        &payload,
        RenderOptions {
            config: Some(&cfg),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            ..Default::default()
        },
    );
    assert_eq!(out.lines().count(), 6);
    assert!(!out.contains('\r'));
    assert!(!out.contains('\t'));
    assert!(!out.contains("\x1b]"));
    assert!(!out.contains('\u{009b}'));
    assert!(!out.contains('\x07'));
}

#[test]
fn narrow_width_never_overflows_including_cjk_emoji_and_extreme_widths() {
    let sb = Sandbox::new("narrow");
    let empty_settings = Map::new();
    let payloads = vec![
        obj(json!({
            "workspace": {"current_dir": "/Users/demo/extremely/deeply/nested/project/directory/mochan-skills"},
            "worktree": {"name": "feature/very-long-worktree-branch-name"},
            "vcs": {"dirty": true},
            "cycle_mode": "auto",
            "agent_state": "tool_use",
            "subagents": [{"name": "r", "status": "running"}],
            "model": {"display_name": "Gemini 4 Neon (XHigh)"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 12_000, "cache_read_input_tokens": 97_000}
            },
            "quota": {"gemini-5h": {"remaining_fraction": 0.88}, "gemini-weekly": {"remaining_fraction": 0.61}}
        })),
        obj(json!({
            "workspace": {"current_dir": "/Users/demo/项目/中文目录/中文工程名"},
            "vcs": {"branch": "功能/状态栏", "dirty": true},
            "cycle_mode": "plan",
            "agent_state": "working",
            "model": {"display_name": "Gemini 4 Neon"},
            "context_window": {
                "context_window_size": 1_048_576,
                "current_usage": {"input_tokens": 10_000, "cache_read_input_tokens": 90_000}
            },
            "quota": {"gemini-5h": {"remaining_fraction": 0.91}}
        })),
        obj(
            json!({"workspace": {"current_dir": "/tmp/myproject"}, "cycle_mode": "auto", "model": "G4"}),
        ),
    ];

    let def = default_config();
    let cfgs = vec![
        deep_merge(&def, &json!({"pet": {"enabled": false}})),
        deep_merge(
            &def,
            &json!({"pet": {"enabled": true, "style": "pixel", "align": "right", "name": "墨酱小紫猫超长名字测试"}}),
        ),
        deep_merge(
            &def,
            &json!({"pet": {"enabled": true, "style": "pixel", "align": "left", "species": "prism", "name": "墨酱小紫猫超长名字测试"}}),
        ),
        deep_merge(
            &def,
            &json!({"pet": {"enabled": true, "style": "ascii", "align": "right"}}),
        ),
        deep_merge(
            &def,
            &json!({"pet": {"enabled": true, "style": "inline", "align": "right"}}),
        ),
        deep_merge(
            &def,
            &json!({"pet": {"enabled": true, "style": "inline", "align": "left"}}),
        ),
        deep_merge(
            &def,
            &json!({"left_segments": ["worktree"], "pet": {"enabled": false}}),
        ),
        deep_merge(
            &def,
            &json!({"left_segments": ["worktree", "path"], "worktree": {"icon": "🌿"}, "pet": {"enabled": false}}),
        ),
        deep_merge(
            &def,
            &json!({"layout": {"right_margin": 0}, "pet": {"enabled": false}}),
        ),
    ];

    for cfg in &cfgs {
        let pet_enabled = cfg["pet"]["enabled"].as_bool().unwrap();
        let pet_style = cfg["pet"]["style"].as_str().unwrap();
        for base in &payloads {
            for width in [
                140usize, 100, 84, 64, 48, 30, 24, 20, 19, 16, 12, 5, 4, 2, 1,
            ] {
                let mut p = base.clone();
                p.insert("terminal_width".to_string(), json!(width));
                let out = render(
                    &p,
                    RenderOptions {
                        config: Some(cfg),
                        settings: Some(&empty_settings),
                        data_dir: Some(&sb.data_dir),
                        ..Default::default()
                    },
                );
                let lines: Vec<&str> = out.lines().collect();
                if !pet_enabled || pet_style == "inline" || width < 20 {
                    assert_eq!(lines.len(), 1, "expected 1 line at w={width}: {out:?}");
                } else {
                    assert_eq!(lines.len(), 6, "expected 6 lines at w={width}: {out:?}");
                }
                for ln in lines {
                    assert!(
                        display_width(ln) <= width,
                        "overflowed at w={width}: {:?}",
                        strip_ansi(ln)
                    );
                }
            }
        }
    }
}

#[test]
fn left_right_segment_layout_variants_and_palette_guards() {
    let def = default_config();
    let empty_settings = Map::new();
    let base = obj(json!({
        "workspace": {"current_dir": "/tmp/demo"},
        "worktree": {"name": "wt-1"},
        "cycle_mode": "plan",
        "model": {"display_name": "G4"},
        "terminal_width": 60
    }));

    let rev = strip_ansi(&render(
        &base,
        RenderOptions {
            config: Some(&deep_merge(
                &def,
                &json!({"left_segments": ["worktree", "path"]}),
            )),
            settings: Some(&empty_settings),
            no_pet: true,
            ..Default::default()
        },
    ));
    assert!(rev.starts_with("⎇ wt-1 /tmp/demo"), "rev={rev}");

    let r_only = strip_ansi(&render(
        &base,
        RenderOptions {
            config: Some(&deep_merge(&def, &json!({"left_segments": []}))),
            settings: Some(&empty_settings),
            no_pet: true,
            ..Default::default()
        },
    ));
    assert!(r_only.starts_with(' '));
    assert!(r_only.contains("plan · G4"));

    let l_only = strip_ansi(&render(
        &base,
        RenderOptions {
            config: Some(&deep_merge(&def, &json!({"right_segments": []}))),
            settings: Some(&empty_settings),
            no_pet: true,
            ..Default::default()
        },
    ));
    assert_eq!(l_only, "/tmp/demo ⎇ wt-1");

    let empty_cfg = deep_merge(&def, &json!({"left_segments": [], "right_segments": []}));
    assert_eq!(
        render(
            &base,
            RenderOptions {
                config: Some(&empty_cfg),
                settings: Some(&empty_settings),
                no_pet: true,
                ..Default::default()
            }
        ),
        ""
    );
    assert_eq!(
        render(
            &base,
            RenderOptions {
                config: Some(&empty_cfg),
                settings: Some(&empty_settings),
                ..Default::default()
            }
        )
        .lines()
        .count(),
        5
    );

    // Palette normalization guards
    let pal = build_palette(
        &json!({
            "theme": "Tokyo-Night",
            "colors": {"path": 117, "model": true, "sep": 300, "reset": "BAD", "amber": "not-sgr"}
        }),
        false,
    );
    assert_eq!(pal["path"], "\x1b[38;5;117m");
    assert_eq!(pal["reset"], RESET);
    assert_eq!(pal["amber"], "\x1b[38;5;215m");
    assert_eq!(build_palette(&def, true)["path"], "");
}

#[test]
fn config_precedence_columns_no_color_debug_dump_and_snapshot_via_binary() {
    let sb = Sandbox::new("env-e2e");

    // 1. Config precedence: AGY_STATUSLINE_CONFIG > config.local.json > <data_dir>/statusline.json > defaults
    let payload = json!({
        "workspace": {"current_dir": "/tmp/demo"},
        "cycle_mode": "plan",
        "model": "G4",
        "terminal_width": 90
    })
    .to_string();

    fs::write(
        sb.data_dir.join("statusline.json"),
        json!({"separator": " / ", "pet": {"enabled": false}}).to_string(),
    )
    .expect("write global");
    let (c1, o1, _) = sb.run_hot_path(&payload, &[("AGY_STATUSLINE_NO_SNAPSHOT", "1")]);
    assert_eq!(c1, 0);
    assert!(strip_ansi(&o1).contains("plan / G4"), "o1={o1}");

    fs::write(
        sb.fake_skill_root.join("config.local.json"),
        json!({"separator": " | ", "pet": {"enabled": false}}).to_string(),
    )
    .expect("write local");
    let (c2, o2, _) = sb.run_hot_path(&payload, &[("AGY_STATUSLINE_NO_SNAPSHOT", "1")]);
    assert_eq!(c2, 0);
    assert!(strip_ansi(&o2).contains("plan | G4"), "o2={o2}");

    let env_cfg = sb.root.join("env_cfg.json");
    fs::write(
        &env_cfg,
        json!({"separator": " :: ", "pet": {"enabled": false}}).to_string(),
    )
    .expect("write env_cfg");
    let (c3, o3, _) = sb.run_hot_path(
        &payload,
        &[
            ("AGY_STATUSLINE_CONFIG", &env_cfg.display().to_string()),
            ("AGY_STATUSLINE_NO_SNAPSHOT", "1"),
        ],
    );
    assert_eq!(c3, 0);
    assert!(strip_ansi(&o3).contains("plan :: G4"), "o3={o3}");

    // Malformed local JSON falls back cleanly to defaults
    fs::write(sb.fake_skill_root.join("config.local.json"), "{broken").expect("write bad");
    let (c4, o4, _) = sb.run_hot_path(
        &payload,
        &[
            ("AGY_STATUSLINE_NO_SNAPSHOT", "1"),
            ("AGY_STATUSLINE_PET", "0"),
        ],
    );
    assert_eq!(c4, 0);
    assert!(strip_ansi(&o4).contains("plan · G4"));
    fs::remove_file(sb.fake_skill_root.join("config.local.json")).expect("rm");
    fs::remove_file(sb.data_dir.join("statusline.json")).expect("rm");

    // 2. NO_COLOR and COLUMNS env fallback
    let payload_no_tw = json!({
        "workspace": {"current_dir": "/tmp/demo"},
        "cycle_mode": "plan",
        "model": "G4"
    })
    .to_string();
    let (c5, o5, _) = sb.run_hot_path(
        &payload_no_tw,
        &[
            ("NO_COLOR", "1"),
            ("COLUMNS", "72"),
            ("AGY_STATUSLINE_PET", "0"),
        ],
    );
    assert_eq!(c5, 0);
    assert!(!o5.contains('\x1b'));
    assert!(display_width(o5.trim_end()) <= 72);

    // 3. Debug dump atomic 0600 + symlink refusal + disabled flags
    let dump_file = sb.root.join("debug.json");
    fs::write(&dump_file, "old").expect("write old");
    fs::set_permissions(&dump_file, fs::Permissions::from_mode(0o644)).expect("chmod");
    let (c6, _, _) = sb.run_hot_path(
        "{\"hello\":\"world\"}",
        &[("AGY_STATUSLINE_DEBUG", &dump_file.display().to_string())],
    );
    assert_eq!(c6, 0);
    assert_eq!(
        fs::read_to_string(&dump_file).expect("read"),
        "{\"hello\":\"world\"}"
    );
    assert_eq!(
        fs::metadata(&dump_file).expect("meta").permissions().mode() & 0o777,
        0o600
    );

    let victim = sb.root.join("victim.txt");
    fs::write(&victim, "untouched").expect("write");
    let sym = sb.root.join("debug-link.json");
    symlink(&victim, &sym).expect("symlink");
    let (c7, _, _) = sb.run_hot_path(
        "pwned",
        &[("AGY_STATUSLINE_DEBUG", &sym.display().to_string())],
    );
    assert_eq!(c7, 0);
    assert_eq!(fs::read_to_string(&victim).expect("read"), "untouched");

    for off in ["0", "false", "no"] {
        let (co, _, _) = sb.run_hot_path("nope", &[("AGY_STATUSLINE_DEBUG", off)]);
        assert_eq!(co, 0);
        assert!(!Path::new(off).exists());
    }

    // 4. Quota snapshot 0600 + unusable quota must NOT clobber existing valid snapshot
    let q_payload = obj(json!({
        "quota": {
            "gemini-5h": {"remaining_fraction": 0.92, "reset_in_seconds": 12_000},
            "gemini-weekly": {"remaining_fraction": 0.71, "reset_in_seconds": 360_000},
            "gemini-disabled": {"remaining_fraction": 0.0, "disabled": true},
            "g1-credits": {"remaining_amount": 250}
        }
    }));
    write_quota_snapshot(&q_payload, Some(&sb.data_dir), &default_config());
    let snap_path = sb.data_dir.join("cache").join("quota_snapshot.json");
    assert!(snap_path.is_file());
    assert_eq!(
        fs::metadata(&snap_path).expect("meta").permissions().mode() & 0o777,
        0o600
    );
    let snap_val: Value =
        serde_json::from_str(&fs::read_to_string(&snap_path).expect("read")).expect("json");
    assert!(snap_val["updated_at"].is_string());
    assert!(snap_val["quota"]["gemini-5h"].is_object());

    let before = fs::read_to_string(&snap_path).expect("read");
    write_quota_snapshot(
        &obj(json!({"quota": {"error": "unavailable"}})),
        Some(&sb.data_dir),
        &default_config(),
    );
    write_quota_snapshot(
        &obj(json!({"quota": {"x": {"remaining_fraction": 0.5, "disabled": true}}})),
        Some(&sb.data_dir),
        &default_config(),
    );
    assert_eq!(fs::read_to_string(&snap_path).expect("read"), before);

    // write_snapshot=false + AGY_STATUSLINE_NO_SNAPSHOT=1
    fs::remove_file(&snap_path).expect("rm");
    write_quota_snapshot(
        &q_payload,
        Some(&sb.data_dir),
        &json!({"quota": {"write_snapshot": false}}),
    );
    assert!(!snap_path.exists());
    let (cs, _, _) = sb.run_hot_path(
        &Value::Object(q_payload).to_string(),
        &[("AGY_STATUSLINE_NO_SNAPSHOT", "1")],
    );
    assert_eq!(cs, 0);
    assert!(!snap_path.exists());
}

#[test]
fn review_regressions_f1_f2_f3_f11_bounds_utf8_iso8601_and_csi() {
    let sb = Sandbox::new("regressions");
    let def = default_config();
    let empty_settings = Map::new();

    // F1: Huge terminal_width / COLUMNS / layout spacing never OOMs or overflows
    let huge_cfg = deep_merge(
        &def,
        &json!({"layout": {"min_gap": 1e20, "right_margin": 1e20}}),
    );
    let huge_payload = obj(json!({
        "terminal_width": 999_999_999_999_u64,
        "workspace": {"current_dir": "/tmp/demo"},
        "model": "G4"
    }));
    let out_huge = render(
        &huge_payload,
        RenderOptions {
            config: Some(&huge_cfg),
            settings: Some(&empty_settings),
            data_dir: Some(&sb.data_dir),
            ..Default::default()
        },
    );
    for ln in out_huge.lines() {
        assert!(display_width(ln) <= agy_statusline::render::MAX_TERMINAL_WIDTH);
    }

    let (c_col, o_col, e_col) = sb.run_hot_path(
        &json!({"workspace": {"current_dir": "/tmp/demo"}, "model": "G4"}).to_string(),
        &[
            ("COLUMNS", "999999999999"),
            ("AGY_STATUSLINE_NO_SNAPSHOT", "1"),
        ],
    );
    assert_eq!(c_col, 0, "e_col={e_col}");
    for ln in o_col.lines() {
        assert!(display_width(ln) <= agy_statusline::render::MAX_TERMINAL_WIDTH);
    }

    // F2: Non-ASCII regular `.git` file must never panic on byte-7 UTF-8 boundary
    let utf8_repo = sb.root.join("utf8-git-repo");
    fs::create_dir_all(&utf8_repo).expect("mkdir");
    fs::write(utf8_repo.join(".git"), "中文测试\n").expect("write non-ascii .git");
    let d_utf8 = detect_worktree_detail(
        &Map::new(),
        &utf8_repo.display().to_string(),
        &def,
        Some(&sb.data_dir),
    );
    assert_eq!(
        (d_utf8.label.as_str(), d_utf8.is_linked),
        ("utf8-git-repo", false)
    );

    let (c_utf8, _, e_utf8) = sb.run_hot_path(
        &json!({"workspace": {"current_dir": utf8_repo.display().to_string()}}).to_string(),
        &[("AGY_STATUSLINE_NO_SNAPSHOT", "1")],
    );
    assert_eq!(c_utf8, 0, "e_utf8={e_utf8}");

    // F3: parse_iso8601_age_seconds rejects UTF-8 mid-char, overflow, negative fields, and invalid days
    for bad_ts in [
        "2026-11-29T12:00:中",
        "2026-11-29T12:00:00+a中",
        "2026-11-29T12:00:00+9999999999999999:00",
        "2026-11-29T-5:-9:-9Z",
        "2026-11-29T12:00:00+-5:-9",
        "2026-02-31T00:00:00Z",
        "2025-02-29T00:00:00Z",
        "2026-11-29T12:00:00+25:00",
        "2026-11-29T12:00:00.",
    ] {
        assert!(
            agy_statusline::fs_util::parse_iso8601_age_seconds(bad_ts).is_err(),
            "expected Err for {bad_ts:?}"
        );
    }
    assert!(
        agy_statusline::fs_util::parse_iso8601_age_seconds("2024-02-29T12:00:00+08:00").is_ok()
    );
    assert!(
        agy_statusline::fs_util::parse_iso8601_age_seconds("2026-11-29T00:00:00.123456Z").is_ok()
    );

    // F11: ECMA-48 colon-separated SGR & private CSI parameter bytes
    assert_eq!(display_width("\x1b[38:2::148:127:214mhi\x1b[0m"), 2);
    assert_eq!(
        agy_statusline::text::sanitize_single_line("a\x1b[>0cb", true),
        "ab"
    );
}

#[test]
fn context_compact_hint_respects_threshold() {
    let def = default_config();
    let pal = build_palette(&def, true);
    let payload_high = obj(json!({
        "context_window": { "context_window_size": 1_000_000, "used_percentage": 80 }
    }));
    let payload_low = obj(json!({
        "context_window": { "context_window_size": 1_000_000, "used_percentage": 50 }
    }));

    // Default context_compact_hint_pct = 0 -> disabled
    assert_eq!(
        strip_ansi(&format_context_window(&payload_high, &def, &pal)),
        "800k/1M"
    );

    // Opt-in threshold 75 -> appends compact cue only at >= 75%
    let cfg = deep_merge(
        &def,
        &json!({"thresholds": {"context_compact_hint_pct": 75}}),
    );
    assert_eq!(
        strip_ansi(&format_context_window(&payload_low, &cfg, &pal)),
        "500k/1M"
    );
    assert_eq!(
        strip_ansi(&format_context_window(&payload_high, &cfg, &pal)),
        "800k/1M ✂"
    );
}
