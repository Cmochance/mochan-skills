//! `agy-wt` lifecycle CLI: `enter`, `exit`, `close`, `status`, `list`, `strict`, `init-config`, `doctor`.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Map, Value, json};

use wt_core::config::{
    VALID_GUARD_MODES, deep_merge, default_config, default_config_path, default_data_dir,
    effective_guard_for_override, is_strict_main_repo, load_config_checked, load_raw_config_strict,
    plugin_root, resolve_repo_config,
};
use wt_core::git_topo::{GitRepoInfo, find_git_repo_info, read_git_head};
use wt_core::path_util::{
    entry_matches_repo, home_dir, is_path_within, normalize_home_display, render_worktree_path,
    resolve_path_safe, safe_expanduser, same_resolved_path, same_resolved_str, sha256_hex,
};
use wt_core::session::{
    atomic_write_private, current_uid, hint_dir_path, is_safe_session_id, normalize_brain_dir,
    read_session_hint, read_transcript_offsets, read_worktree_state, read_worktree_state_strict,
    state_file_for_brain_dir, utc_now_iso,
};

use crate::git_ops::{
    default_safe_ignored_dirs, detect_base_branch, entry_path_buf, git_has_remote,
    inspect_worktree_status, json_string_list, parse_worktree_list, run_git,
};
use crate::macos_app::cleanup_macos_app_bundles;

const DOCTOR_SMOKE_TIMEOUT_MS: u64 = 5_000;
const MAX_SMOKE_OUT_BYTES: u64 = 1024 * 1024;

enum CliErr {
    Usage(String),
    Runtime(String),
}

impl From<String> for CliErr {
    fn from(msg: String) -> Self {
        Self::Runtime(msg)
    }
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with('-')
        && let Some(eq) = arg.find('=')
    {
        (&arg[..eq], Some(&arg[eq + 1..]))
    } else {
        (arg, None)
    }
}

fn take_flag_value<'a>(
    subcmd: &str,
    args: &'a [String],
    idx: &mut usize,
    flag: &str,
    inline_val: Option<&'a str>,
) -> Result<&'a str, CliErr> {
    if let Some(v) = inline_val {
        return Ok(v);
    }
    if *idx + 1 < args.len() {
        *idx += 1;
        Ok(args[*idx].as_str())
    } else {
        Err(CliErr::Usage(format!(
            "agy-wt {subcmd}: error: argument {flag}: expected one argument"
        )))
    }
}

fn validate_base_ref(base_ref: &str) -> Result<(), String> {
    let trimmed = base_ref.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.contains('\0') {
        return Err(format!(
            "invalid base ref {base_ref:?} (must not be empty, start with '-', or contain NUL)"
        ));
    }
    Ok(())
}

fn reject_bool_inline(subcmd: &str, flag: &str, inline_val: Option<&str>) -> bool {
    if let Some(val) = inline_val {
        eprintln!("agy-wt {subcmd}: error: argument {flag}: ignored explicit argument {val:?}");
        true
    } else {
        false
    }
}

fn require_config() -> Result<Value, String> {
    let (cfg, err) = load_config_checked(None);
    if let Some(msg) = err {
        return Err(msg);
    }
    Ok(cfg)
}

fn require_repo(repo_arg: Option<&str>) -> Result<GitRepoInfo, String> {
    let target = match repo_arg {
        Some(r) if !r.trim().is_empty() => resolve_path_safe(r, None)?,
        _ => {
            let cwd = env::current_dir().map_err(|e| format!("unable to read cwd: {e}"))?;
            resolve_path_safe(&cwd.to_string_lossy(), None)?
        }
    };
    find_git_repo_info(&target)
        .ok_or_else(|| format!("Not inside a git repository: {}", target.display()))
}

fn resolve_brain_dir(
    main_root: &Path,
    session_arg: Option<&str>,
    brain_dir_arg: Option<&str>,
    consume_hint: bool,
) -> Result<(Option<PathBuf>, Option<PathBuf>, &'static str), String> {
    if let Some(bd_raw) = brain_dir_arg
        && !bd_raw.trim().is_empty()
    {
        let bd = normalize_brain_dir(&resolve_path_safe(bd_raw, None)?);
        let tp = bd
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        return Ok((Some(bd), Some(tp), "flag:--brain-dir"));
    }

    let cid = session_arg
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            env::var("AGY_CONVERSATION_ID")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            env::var("AGY_SESSION_ID")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();

    if !cid.is_empty() {
        if !is_safe_session_id(&cid) {
            return Err(format!("Invalid session ID: {cid:?}"));
        }
        let bd = default_data_dir().join("brain").join(&cid);
        let tp = bd
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        return Ok((Some(bd), Some(tp), "session-id"));
    }

    if let Some(hint) = read_session_hint(main_root, 60.0, consume_hint) {
        let bd_str = hint
            .get("brain_dir")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let tp_str = hint
            .get("transcript_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !bd_str.is_empty() {
            let bd = normalize_brain_dir(&safe_expanduser(bd_str));
            let tp = if !tp_str.is_empty() {
                safe_expanduser(tp_str)
            } else {
                bd.join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl")
            };
            return Ok((Some(bd), Some(tp), "hook-hint"));
        }
        let hcid = hint
            .get("conversation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if is_safe_session_id(hcid) {
            let bd = default_data_dir().join("brain").join(hcid);
            let tp = if !tp_str.is_empty() {
                safe_expanduser(tp_str)
            } else {
                bd.join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl")
            };
            return Ok((Some(bd), Some(tp), "hook-hint"));
        }
    }

    Ok((None, None, "none"))
}

fn mark_session_exited(
    state_path: Option<&Path>,
    cur_state: Option<&Map<String, Value>>,
    main_root: &Path,
    common_dir: &Path,
    brain_dir: Option<&Path>,
    transcript_path: Option<&Path>,
) -> Result<(u64, BTreeMap<String, u64>), String> {
    let (compat_offset, offsets) = read_transcript_offsets(brain_dir, transcript_path);
    if let Some(sp) = state_path {
        let mut next_state = match cur_state {
            Some(cs)
                if cs
                    .get("main_dir")
                    .and_then(Value::as_str)
                    .is_some_and(|md| same_resolved_str(md, main_root)) =>
            {
                cs.clone()
            }
            _ => {
                let mut m = Map::new();
                m.insert("version".to_string(), json!(1));
                m.insert(
                    "main_dir".to_string(),
                    Value::String(main_root.display().to_string()),
                );
                m.insert(
                    "common_dir".to_string(),
                    Value::String(common_dir.display().to_string()),
                );
                m
            }
        };
        next_state.insert("state".to_string(), Value::String("exited".to_string()));
        next_state.insert("exited_at".to_string(), Value::String(utc_now_iso()));
        next_state.insert("exit_transcript_offset".to_string(), json!(compat_offset));
        next_state.insert("exit_transcript_offsets".to_string(), json!(offsets));
        let mut pretty =
            serde_json::to_string_pretty(&Value::Object(next_state)).map_err(|e| e.to_string())?;
        pretty.push('\n');
        atomic_write_private(sp, &pretty, 0o600).map_err(|e| e.to_string())?;
    }
    Ok((compat_offset, offsets))
}

fn run_shell_command(
    cmd_str: &str,
    cwd: &Path,
    extra_env: &[(&str, &str)],
) -> Result<(i32, String, String), String> {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", cmd_str])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().map_err(|e| e.to_string())?;
    Ok((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn cmd_enter(args: &[String]) -> Result<i32, CliErr> {
    let mut branch_arg: Option<String> = None;
    let mut base_arg: Option<String> = None;
    let mut path_arg: Option<String> = None;
    let mut existing = false;
    let mut no_pull = false;
    let mut repo_arg: Option<String> = None;
    let mut session_arg: Option<String> = None;
    let mut brain_dir_arg: Option<String> = None;
    let mut as_json = false;
    let mut end_opts = false;

    let mut i = 0;
    while i < args.len() {
        if !end_opts && args[i] == "--" {
            end_opts = true;
            i += 1;
            continue;
        }
        if end_opts {
            let pos = args[i].as_str();
            if branch_arg.is_none() {
                branch_arg = Some(pos.to_string());
            } else {
                eprintln!("agy-wt enter: error: unexpected positional argument: {pos}");
                return Ok(2);
            }
            i += 1;
            continue;
        }
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("enter", flag, inline_val) {
                    return Ok(2);
                }
                println!(
                    "usage: agy-wt enter <branch> [--base REF] [--path DIR] [--existing] [--no-pull]\n\
                     \x20                   [--repo DIR] [--session CID] [--brain-dir DIR] [--json]"
                );
                return Ok(0);
            }
            "--base" => {
                base_arg =
                    Some(take_flag_value("enter", args, &mut i, flag, inline_val)?.to_string())
            }
            "--path" => {
                path_arg =
                    Some(take_flag_value("enter", args, &mut i, flag, inline_val)?.to_string())
            }
            "--existing" => {
                if reject_bool_inline("enter", flag, inline_val) {
                    return Ok(2);
                }
                existing = true;
            }
            "--no-pull" => {
                if reject_bool_inline("enter", flag, inline_val) {
                    return Ok(2);
                }
                no_pull = true;
            }
            "--repo" => {
                repo_arg =
                    Some(take_flag_value("enter", args, &mut i, flag, inline_val)?.to_string())
            }
            "--session" => {
                session_arg =
                    Some(take_flag_value("enter", args, &mut i, flag, inline_val)?.to_string())
            }
            "--brain-dir" => {
                brain_dir_arg =
                    Some(take_flag_value("enter", args, &mut i, flag, inline_val)?.to_string())
            }
            "--json" => {
                if reject_bool_inline("enter", flag, inline_val) {
                    return Ok(2);
                }
                as_json = true;
            }
            other if other.starts_with('-') => {
                eprintln!("agy-wt enter: error: unrecognized argument: {other}");
                return Ok(2);
            }
            pos => {
                if branch_arg.is_none() {
                    branch_arg = Some(pos.to_string());
                } else {
                    eprintln!("agy-wt enter: error: unexpected positional argument: {pos}");
                    return Ok(2);
                }
            }
        }
        i += 1;
    }

    let Some(branch_raw) = branch_arg else {
        eprintln!("agy-wt enter: error: missing required <branch> argument");
        return Ok(2);
    };

    let repo = require_repo(repo_arg.as_deref())?;
    let main_root = &repo.main_root;
    let common_dir = &repo.common_dir;
    let cfg = require_config()?;
    let repo_cfg = resolve_repo_config(&cfg, main_root);

    let branch = branch_raw.trim();
    let ref_chk = run_git(main_root, &["check-ref-format", "--branch", branch])?;
    if ref_chk.code != 0 {
        eprintln!("Error: invalid git branch name: {branch:?}");
        return Ok(1);
    }

    let base_branch = detect_base_branch(main_root, &repo_cfg, base_arg.as_deref());
    validate_base_ref(&base_branch)?;
    let main_cur_branch = read_git_head(common_dir);
    if branch == main_cur_branch {
        eprintln!(
            "Error: branch '{branch}' is already checked out in main repository '{}'. \
             Use a feature/fix branch name for the linked worktree.",
            main_root.display()
        );
        return Ok(1);
    }

    let existing_wts = parse_worktree_list(main_root)?;
    let existing_match = existing_wts
        .iter()
        .find(|w| !w.is_main && w.branch == branch);

    let mut created_new = false;
    let mut post_create_logs: Vec<String> = Vec::new();
    let wt_path: PathBuf;

    if let Some(m) = existing_match {
        wt_path = entry_path_buf(m);
        if m.prunable || !wt_path.is_dir() {
            eprintln!(
                "Error: worktree for branch '{branch}' at '{}' is missing/prunable. \
                 Run `git -C '{}' worktree prune` first, then re-run `agy-wt enter {branch}`.",
                wt_path.display(),
                main_root.display()
            );
            return Ok(1);
        }
    } else {
        if existing {
            eprintln!("Error: no existing worktree found for branch '{branch}'.");
            return Ok(1);
        }

        wt_path = match path_arg.as_deref() {
            Some(p) if !p.trim().is_empty() => resolve_path_safe(p, Some(main_root))?,
            _ => render_worktree_path(main_root, branch, &repo_cfg)?,
        };

        if is_path_within(&wt_path, main_root) || is_path_within(main_root, &wt_path) {
            eprintln!(
                "Error: worktree path '{}' must not overlap or nest inside main repository '{}'.",
                wt_path.display(),
                main_root.display()
            );
            return Ok(1);
        }

        if wt_path.exists() {
            let reg_match = existing_wts
                .iter()
                .find(|w| same_resolved_str(&w.path, &wt_path));
            let Some(reg) = reg_match.filter(|w| !w.is_main) else {
                eprintln!(
                    "Error: target path already exists and is not a registered worktree: {}",
                    wt_path.display()
                );
                return Ok(1);
            };
            if reg.branch != branch {
                eprintln!(
                    "Error: target path '{}' is already a worktree for branch '{}', \
                     not '{branch}'. Pass an explicit --path to avoid slug collision.",
                    wt_path.display(),
                    reg.branch
                );
                return Ok(1);
            }
        } else {
            let auto_pull = repo_cfg
                .get("enter")
                .and_then(|e| e.get("auto_pull_main"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if auto_pull && !no_pull && git_has_remote(main_root, "origin") {
                let pull_proc = run_git(main_root, &["pull", "--ff-only"])?;
                if pull_proc.code != 0 {
                    eprintln!(
                        "Error: `git pull --ff-only` failed in main repo '{}':\n{}",
                        main_root.display(),
                        pull_proc.stderr.trim()
                    );
                    return Ok(1);
                }
            }

            if let Some(parent) = wt_path.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let local_ref = format!("refs/heads/{branch}");
            let remote_ref = format!("refs/remotes/origin/{branch}");
            let local_exists =
                run_git(main_root, &["show-ref", "--verify", "--quiet", &local_ref])?.code == 0;
            let remote_exists =
                run_git(main_root, &["show-ref", "--verify", "--quiet", &remote_ref])?.code == 0;
            let created_branch = !local_exists;
            let wt_str = wt_path.display().to_string();
            let origin_branch = format!("origin/{branch}");

            let add_args: Vec<&str> = if local_exists {
                vec!["worktree", "add", &wt_str, branch]
            } else if remote_exists {
                vec!["worktree", "add", "-b", branch, &wt_str, &origin_branch]
            } else {
                vec!["worktree", "add", "-b", branch, &wt_str, &base_branch]
            };

            let add_proc = run_git(main_root, &add_args)?;
            if add_proc.code != 0 {
                eprintln!(
                    "Error: `git {}` failed:\n{}",
                    add_args.join(" "),
                    add_proc.stderr.trim()
                );
                return Ok(1);
            }
            created_new = true;

            let post_cmds = json_string_list(
                repo_cfg
                    .get("enter")
                    .and_then(|e| e.get("post_create_commands")),
            );
            let main_str = main_root.display().to_string();
            for cmd_str in post_cmds {
                if cmd_str.trim().is_empty() {
                    continue;
                }
                let (rc, stdout, stderr) = run_shell_command(
                    &cmd_str,
                    &wt_path,
                    &[
                        ("AGY_WT_MAIN_DIR", &main_str),
                        ("AGY_WT_PATH", &wt_str),
                        ("AGY_WT_BRANCH", branch),
                    ],
                )?;
                if rc != 0 {
                    // Safe to force-remove a freshly created worktree and delete its newly created branch
                    let rb = run_git(main_root, &["worktree", "remove", "--force", &wt_str])?;
                    let rb_note = if rb.code == 0 {
                        if created_branch {
                            let _ = run_git(main_root, &["branch", "-D", "--", branch]);
                            "Rolled back newly created worktree and branch.".to_string()
                        } else {
                            "Rolled back newly created worktree.".to_string()
                        }
                    } else {
                        format!(
                            "Note: rollback failed (worktree left at {}): {}",
                            wt_path.display(),
                            rb.stderr.trim()
                        )
                    };
                    let detail = if !stderr.trim().is_empty() {
                        stderr.trim()
                    } else {
                        stdout.trim()
                    };
                    eprintln!(
                        "Error: post_create_command failed ({cmd_str}):\n{detail}\n{rb_note}"
                    );
                    return Ok(1);
                }
                post_create_logs.push(cmd_str);
            }
        }
    }

    let wt_info = find_git_repo_info(&wt_path);
    let wt_name = wt_info
        .as_ref()
        .map(|i| i.wt_name.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            wt_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
    let actual_branch = wt_info
        .as_ref()
        .map(|i| i.branch.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| branch.to_string());

    let (brain_dir, _, bind_source) = resolve_brain_dir(
        main_root,
        session_arg.as_deref(),
        brain_dir_arg.as_deref(),
        true,
    )?;
    let mut state_file_str = String::new();
    if let Some(ref bd) = brain_dir {
        let state_path = state_file_for_brain_dir(bd);
        let state_payload = json!({
            "version": 1,
            "state": "active",
            "main_dir": main_root.display().to_string(),
            "common_dir": common_dir.display().to_string(),
            "worktree_path": wt_path.display().to_string(),
            "worktree_name": wt_name,
            "branch": actual_branch,
            "base_branch": base_branch,
            "created_by_agy_wt": created_new,
            "entered_at": utc_now_iso(),
            "exited_at": Value::Null,
            "exit_transcript_offset": 0,
            "exit_transcript_offsets": {},
        });
        let mut pretty = serde_json::to_string_pretty(&state_payload).map_err(|e| e.to_string())?;
        pretty.push('\n');
        atomic_write_private(&state_path, &pretty, 0o600).map_err(|e| e.to_string())?;
        state_file_str = state_path.display().to_string();
    }

    let result = json!({
        "action": if created_new { "created" } else { "reused" },
        "main_dir": main_root.display().to_string(),
        "worktree_path": wt_path.display().to_string(),
        "worktree_name": wt_name,
        "branch": actual_branch,
        "base_branch": base_branch,
        "session_bound": !state_file_str.is_empty(),
        "session_bind_source": bind_source,
        "state_file": state_file_str,
        "post_create_commands": post_create_logs,
    });
    if as_json {
        if let Ok(s) = serde_json::to_string_pretty(&result) {
            println!("{s}");
        }
    } else {
        let verb = if created_new {
            "Created and entered"
        } else {
            "Entered existing"
        };
        println!("{verb} worktree: {}", wt_path.display());
        println!("  branch: {actual_branch} (base: {base_branch})");
        println!("  main:   {}", main_root.display());
        if !state_file_str.is_empty() {
            println!("  state:  {state_file_str} ({bind_source})");
        } else {
            println!(
                "  state:  not bound to an agy session (pass --session <cid> to bind statusline & guard)"
            );
        }
    }
    Ok(0)
}

fn cmd_exit(args: &[String]) -> Result<i32, CliErr> {
    let mut remove = false;
    let mut keep = false;
    let mut confirm_ignored = false;
    let mut repo_arg: Option<String> = None;
    let mut session_arg: Option<String> = None;
    let mut brain_dir_arg: Option<String> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            if i + 1 < args.len() {
                eprintln!(
                    "agy-wt exit: error: unexpected positional argument: {}",
                    args[i + 1]
                );
                return Ok(2);
            }
            break;
        }
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("exit", flag, inline_val) {
                    return Ok(2);
                }
                println!(
                    "usage: agy-wt exit [--remove | --keep] [--confirm-ignored]\n\
                     \x20                  [--repo DIR] [--session CID] [--brain-dir DIR] [--json]"
                );
                return Ok(0);
            }
            "--remove" => {
                if reject_bool_inline("exit", flag, inline_val) {
                    return Ok(2);
                }
                remove = true;
            }
            "--keep" => {
                if reject_bool_inline("exit", flag, inline_val) {
                    return Ok(2);
                }
                keep = true;
            }
            "--confirm-ignored" => {
                if reject_bool_inline("exit", flag, inline_val) {
                    return Ok(2);
                }
                confirm_ignored = true;
            }
            "--repo" => {
                repo_arg =
                    Some(take_flag_value("exit", args, &mut i, flag, inline_val)?.to_string())
            }
            "--session" => {
                session_arg =
                    Some(take_flag_value("exit", args, &mut i, flag, inline_val)?.to_string())
            }
            "--brain-dir" => {
                brain_dir_arg =
                    Some(take_flag_value("exit", args, &mut i, flag, inline_val)?.to_string())
            }
            "--json" => {
                if reject_bool_inline("exit", flag, inline_val) {
                    return Ok(2);
                }
                as_json = true;
            }
            other => {
                eprintln!("agy-wt exit: error: unrecognized argument: {other}");
                return Ok(2);
            }
        }
        i += 1;
    }

    let repo = require_repo(repo_arg.as_deref())?;
    let main_root = &repo.main_root;
    let cfg = require_config()?;
    let repo_cfg = resolve_repo_config(&cfg, main_root);

    let (brain_dir, transcript_path, bind_source) = resolve_brain_dir(
        main_root,
        session_arg.as_deref(),
        brain_dir_arg.as_deref(),
        true,
    )?;
    let state_path = brain_dir.as_deref().map(state_file_for_brain_dir);
    let mut cur_state: Option<Map<String, Value>> = None;
    if let Some(ref sp) = state_path {
        let (st, err) = read_worktree_state_strict(sp);
        if let Some(msg) = err {
            eprintln!("Error: {msg}");
            return Ok(1);
        }
        cur_state = st;
    }

    if remove && keep {
        eprintln!("Error: --remove and --keep are mutually exclusive.");
        return Ok(1);
    }
    let default_action = repo_cfg
        .get("exit")
        .and_then(|e| e.get("default_action"))
        .and_then(Value::as_str)
        .unwrap_or("keep")
        .to_ascii_lowercase();
    let should_remove = if remove {
        true
    } else if keep {
        false
    } else {
        default_action == "remove"
    };

    if !should_remove && state_path.is_none() {
        eprintln!(
            "Error: no active agy session could be resolved to unbind (pass --session <cid> or --brain-dir <path>)."
        );
        return Ok(1);
    }

    let state_matches_repo = cur_state.as_ref().is_some_and(|cs| {
        cs.get("state").and_then(Value::as_str) == Some("active")
            && cs
                .get("worktree_path")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
            && cs
                .get("main_dir")
                .and_then(Value::as_str)
                .is_some_and(|md| same_resolved_str(md, main_root))
    });

    let wt_path: Option<PathBuf> = if should_remove && repo.is_linked {
        Some(repo.root.clone())
    } else if state_matches_repo {
        cur_state
            .as_ref()
            .and_then(|cs| cs.get("worktree_path"))
            .and_then(Value::as_str)
            .and_then(|s| resolve_path_safe(s, None).ok())
    } else if repo.is_linked {
        Some(repo.root.clone())
    } else {
        None
    };

    let mut removed = false;
    let mut app_notes: Vec<String> = Vec::new();

    if should_remove {
        let Some(target_wt) = wt_path.as_ref().filter(|p| p.is_dir()) else {
            eprintln!("Error: no active worktree directory found for this repository to remove.");
            return Ok(1);
        };
        let all_wts = parse_worktree_list(main_root)?;
        let is_registered = all_wts
            .iter()
            .any(|w| !w.is_main && same_resolved_str(&w.path, target_wt));
        if !is_registered {
            eprintln!(
                "Error: '{}' is not a registered linked worktree of '{}'; refusing removal.",
                target_wt.display(),
                main_root.display()
            );
            return Ok(1);
        }

        let safe_dirs = repo_cfg
            .get("exit")
            .and_then(|e| e.get("ignored_safe_dirs"))
            .map(|v| json_string_list(Some(v)))
            .unwrap_or_else(default_safe_ignored_dirs);
        let status_info = inspect_worktree_status(target_wt, &safe_dirs)?;
        if !status_info.dirty.is_empty() {
            eprintln!("Error: worktree has uncommitted changes; aborting removal:");
            for item in &status_info.dirty {
                eprintln!("  {item}");
            }
            return Ok(1);
        }
        if !status_info.untracked.is_empty() {
            eprintln!("Error: worktree has untracked files; aborting removal:");
            for item in &status_info.untracked {
                eprintln!("  ?? {item}");
            }
            return Ok(1);
        }
        if !status_info.ignored_unsafe.is_empty() && !confirm_ignored {
            eprintln!(
                "Error: worktree contains ignored files outside ignored_safe_dirs \
                 (`git worktree remove` would silently delete them). Move keepers to main repo or pass --confirm-ignored:"
            );
            for item in &status_info.ignored_unsafe {
                eprintln!("  !! {item}");
            }
            return Ok(1);
        }

        app_notes = cleanup_macos_app_bundles(
            target_wt,
            repo_cfg
                .get("exit")
                .and_then(|e| e.get("cleanup_macos_app_bundles")),
        );
        let wt_str = target_wt.display().to_string();
        let rm_proc = run_git(main_root, &["worktree", "remove", &wt_str])?;
        if rm_proc.code != 0 {
            eprintln!(
                "Error: `git worktree remove` refused:\n{}",
                rm_proc.stderr.trim()
            );
            return Ok(1);
        }
        removed = true;
    }

    let mut session_unbound = false;
    let mut compat_offset = 0u64;
    let mut offsets: BTreeMap<String, u64> = BTreeMap::new();

    if let Some(ref sp) = state_path {
        let other_repo_active = cur_state.as_ref().is_some_and(|cs| {
            cs.get("state").and_then(Value::as_str) == Some("active")
                && cs
                    .get("main_dir")
                    .and_then(Value::as_str)
                    .is_some_and(|md| !md.is_empty() && !same_resolved_str(md, main_root))
        });
        let other_wt_active = should_remove
            && state_matches_repo
            && wt_path.as_ref().is_some_and(|wp| {
                cur_state.as_ref().is_some_and(|cs| {
                    cs.get("worktree_path")
                        .and_then(Value::as_str)
                        .is_some_and(|sp_wt| !same_resolved_str(sp_wt, wp))
                })
            });

        if other_repo_active {
            let active_main = cur_state
                .as_ref()
                .and_then(|cs| cs.get("main_dir"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !should_remove {
                eprintln!(
                    "Error: current session is bound to a different repository ({active_main}), not '{}'.",
                    main_root.display()
                );
                return Ok(1);
            }
            eprintln!(
                "Warning: removed worktree in '{}', leaving active session binding for '{active_main}' intact.",
                main_root.display()
            );
        } else if other_wt_active {
            let active_wt = cur_state
                .as_ref()
                .and_then(|cs| cs.get("worktree_path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            eprintln!(
                "Warning: removed worktree '{}', leaving active session binding for '{active_wt}' intact.",
                wt_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            );
        } else {
            let (co, off) = mark_session_exited(
                Some(sp),
                cur_state.as_ref(),
                main_root,
                &repo.common_dir,
                brain_dir.as_deref(),
                transcript_path.as_deref(),
            )?;
            compat_offset = co;
            offsets = off;
            session_unbound = true;
        }
    } else if should_remove {
        eprintln!("Warning: removed worktree, but no agy session was resolved to unbind.");
    }

    let result = json!({
        "state": "exited",
        "main_dir": main_root.display().to_string(),
        "worktree_path": wt_path.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
        "removed": removed,
        "session_unbound": session_unbound,
        "exit_transcript_offset": compat_offset,
        "exit_transcript_offsets": offsets,
        "session_bind_source": bind_source,
        "app_cleanup_notes": app_notes,
    });
    if as_json {
        if let Ok(s) = serde_json::to_string_pretty(&result) {
            println!("{s}");
        }
    } else {
        let action_txt = if removed {
            "Exited and removed"
        } else {
            "Exited (kept on disk)"
        };
        println!(
            "{action_txt} worktree: {}",
            wt_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(none)".to_string())
        );
        for note in &app_notes {
            println!("  {note}");
        }
    }
    Ok(0)
}

fn cmd_close(args: &[String]) -> Result<i32, CliErr> {
    let mut target_arg: Option<String> = None;
    let mut base_arg: Option<String> = None;
    let mut skip_diff_check = false;
    let mut skip_post_merge = false;
    let mut no_remote_delete = false;
    let mut confirm_ignored = false;
    let mut repo_arg: Option<String> = None;
    let mut session_arg: Option<String> = None;
    let mut brain_dir_arg: Option<String> = None;
    let mut as_json = false;
    let mut end_opts = false;

    let mut i = 0;
    while i < args.len() {
        if !end_opts && args[i] == "--" {
            end_opts = true;
            i += 1;
            continue;
        }
        if end_opts {
            let pos = args[i].as_str();
            if target_arg.is_none() {
                target_arg = Some(pos.to_string());
            } else {
                eprintln!("agy-wt close: error: unexpected positional argument: {pos}");
                return Ok(2);
            }
            i += 1;
            continue;
        }
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("close", flag, inline_val) {
                    return Ok(2);
                }
                println!(
                    "usage: agy-wt close [target] [--base REF] [--skip-diff-check] [--skip-post-merge]\n\
                     \x20                   [--no-remote-delete] [--confirm-ignored]\n\
                     \x20                   [--repo DIR] [--session CID] [--brain-dir DIR] [--json]"
                );
                return Ok(0);
            }
            "--base" => {
                base_arg =
                    Some(take_flag_value("close", args, &mut i, flag, inline_val)?.to_string())
            }
            "--skip-diff-check" => {
                if reject_bool_inline("close", flag, inline_val) {
                    return Ok(2);
                }
                skip_diff_check = true;
            }
            "--skip-post-merge" => {
                if reject_bool_inline("close", flag, inline_val) {
                    return Ok(2);
                }
                skip_post_merge = true;
            }
            "--no-remote-delete" => {
                if reject_bool_inline("close", flag, inline_val) {
                    return Ok(2);
                }
                no_remote_delete = true;
            }
            "--confirm-ignored" => {
                if reject_bool_inline("close", flag, inline_val) {
                    return Ok(2);
                }
                confirm_ignored = true;
            }
            "--repo" => {
                repo_arg =
                    Some(take_flag_value("close", args, &mut i, flag, inline_val)?.to_string())
            }
            "--session" => {
                session_arg =
                    Some(take_flag_value("close", args, &mut i, flag, inline_val)?.to_string())
            }
            "--brain-dir" => {
                brain_dir_arg =
                    Some(take_flag_value("close", args, &mut i, flag, inline_val)?.to_string())
            }
            "--json" => {
                if reject_bool_inline("close", flag, inline_val) {
                    return Ok(2);
                }
                as_json = true;
            }
            other if other.starts_with('-') => {
                eprintln!("agy-wt close: error: unrecognized argument: {other}");
                return Ok(2);
            }
            pos => {
                if target_arg.is_none() {
                    target_arg = Some(pos.to_string());
                } else {
                    eprintln!("agy-wt close: error: unexpected positional argument: {pos}");
                    return Ok(2);
                }
            }
        }
        i += 1;
    }

    let repo = require_repo(repo_arg.as_deref())?;
    let main_root = &repo.main_root;
    let cfg = require_config()?;
    let repo_cfg = resolve_repo_config(&cfg, main_root);

    let (brain_dir, transcript_path, _) = resolve_brain_dir(
        main_root,
        session_arg.as_deref(),
        brain_dir_arg.as_deref(),
        true,
    )?;
    let state_path = brain_dir.as_deref().map(state_file_for_brain_dir);
    let mut cur_state: Option<Map<String, Value>> = None;
    if let Some(ref sp) = state_path {
        let (st, err) = read_worktree_state_strict(sp);
        if let Some(msg) = err {
            eprintln!("Error: {msg}");
            return Ok(1);
        }
        cur_state = st;
    }

    let all_wts = parse_worktree_list(main_root)?;
    let target_wt = if let Some(ref raw_t) = target_arg {
        let t = raw_t.trim();
        let t_resolved = resolve_path_safe(t, Some(main_root)).ok();
        all_wts.iter().find(|w| {
            !w.is_main
                && (w.branch == t
                    || t_resolved
                        .as_deref()
                        .is_some_and(|tr| same_resolved_str(&w.path, tr))
                    || Path::new(&w.path)
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy() == t))
        })
    } else if repo.is_linked {
        all_wts
            .iter()
            .find(|w| !w.is_main && same_resolved_str(&w.path, &repo.root))
    } else if let Some(ref cs) = cur_state
        && cs.get("state").and_then(Value::as_str) == Some("active")
        && let Some(wp) = cs
            .get("worktree_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && cs
            .get("main_dir")
            .and_then(Value::as_str)
            .is_some_and(|md| same_resolved_str(md, main_root))
    {
        let tr = resolve_path_safe(wp, None).ok();
        all_wts
            .iter()
            .find(|w| !w.is_main && tr.as_deref().is_some_and(|r| same_resolved_str(&w.path, r)))
    } else {
        None
    };

    let Some(tw) = target_wt else {
        eprintln!(
            "Error: could not identify target linked worktree to close. Pass branch name or worktree path."
        );
        return Ok(1);
    };

    let wt_path = entry_path_buf(tw);
    let branch = tw.branch.clone();
    if branch.is_empty() {
        eprintln!(
            "Error: worktree '{}' is detached (no branch name).",
            wt_path.display()
        );
        return Ok(1);
    }

    let base_branch = detect_base_branch(main_root, &repo_cfg, base_arg.as_deref());
    validate_base_ref(&base_branch)?;
    let has_remote = git_has_remote(main_root, "origin");
    let mut steps_log: Vec<String> = Vec::new();

    // Step 1: Verify branch content matches merged base branch
    let compare_ref = if has_remote {
        let fetch_proc = run_git(main_root, &["fetch", "--prune"])?;
        if fetch_proc.code != 0 {
            eprintln!(
                "Error [Step 1]: `git fetch --prune` failed:\n{}",
                fetch_proc.stderr.trim()
            );
            return Ok(1);
        }
        format!("origin/{base_branch}")
    } else {
        base_branch.clone()
    };

    if !skip_diff_check {
        let diff_proc = run_git(
            main_root,
            &[
                "diff",
                "--quiet",
                "--end-of-options",
                &compare_ref,
                &branch,
                "--",
            ],
        )?;
        if diff_proc.code != 0 {
            let stat_proc = run_git(
                main_root,
                &[
                    "diff",
                    "--stat",
                    "--end-of-options",
                    &compare_ref,
                    &branch,
                    "--",
                ],
            )?;
            let detail = if !stat_proc.stdout.trim().is_empty() {
                stat_proc.stdout.trim()
            } else {
                diff_proc.stderr.trim()
            };
            eprintln!(
                "Error [Step 1]: branch '{branch}' differs from '{compare_ref}'; aborting closeout:\n{detail}"
            );
            return Ok(1);
        }
        steps_log.push(format!(
            "Step 1 OK: `{branch}` matches `{compare_ref}` (zero diff)"
        ));
    } else {
        steps_log.push("Step 1 SKIPPED (--skip-diff-check)".to_string());
    }

    // Step 2: Inspect worktree status including ignored files (silent-deletion trap)
    let safe_dirs = repo_cfg
        .get("exit")
        .and_then(|e| e.get("ignored_safe_dirs"))
        .map(|v| json_string_list(Some(v)))
        .unwrap_or_else(default_safe_ignored_dirs);
    let status_info = inspect_worktree_status(&wt_path, &safe_dirs)?;
    if !status_info.dirty.is_empty() {
        eprintln!("Error [Step 2]: uncommitted changes in worktree; aborting:");
        for line in &status_info.dirty {
            eprintln!("  {line}");
        }
        return Ok(1);
    }
    if !status_info.untracked.is_empty() {
        eprintln!(
            "Error [Step 2]: untracked files in worktree; move to main repo or clean up first:"
        );
        for item in &status_info.untracked {
            eprintln!("  ?? {item}");
        }
        return Ok(1);
    }
    if !status_info.ignored_unsafe.is_empty() && !confirm_ignored {
        eprintln!(
            "Error [Step 2]: ignored files outside ignored_safe_dirs detected \
             (`git worktree remove` silently deletes ignored files!). \
             Move keepers to main repo or re-run with --confirm-ignored:"
        );
        for item in &status_info.ignored_unsafe {
            eprintln!("  !! {item}");
        }
        return Ok(1);
    }
    steps_log.push(format!(
        "Step 2 OK: worktree clean (safe ignored: {}, extra ignored: {})",
        status_info.ignored_safe.len(),
        status_info.ignored_unsafe.len()
    ));

    // Step 3: Fast-forward main repo & run post_merge_commands
    let main_cur = read_git_head(&repo.common_dir);
    if main_cur != base_branch {
        eprintln!("Error [Step 3]: main repo is on '{main_cur}', expected '{base_branch}'.");
        return Ok(1);
    }
    if has_remote {
        let pull_proc = run_git(main_root, &["pull", "--ff-only"])?;
        if pull_proc.code != 0 {
            eprintln!(
                "Error [Step 3]: main repo `git pull --ff-only` failed:\n{}",
                pull_proc.stderr.trim()
            );
            return Ok(1);
        }
    }

    let mut ran_post_merge: Vec<String> = Vec::new();
    if !skip_post_merge {
        let post_cmds = json_string_list(
            repo_cfg
                .get("exit")
                .and_then(|e| e.get("post_merge_commands")),
        );
        for cmd_str in post_cmds {
            if cmd_str.trim().is_empty() {
                continue;
            }
            let (rc, stdout, stderr) = run_shell_command(&cmd_str, main_root, &[])?;
            if rc != 0 {
                let detail = if !stderr.trim().is_empty() {
                    stderr.trim()
                } else {
                    stdout.trim()
                };
                eprintln!("Error [Step 3]: post_merge_command failed ({cmd_str}):\n{detail}");
                return Ok(1);
            }
            ran_post_merge.push(cmd_str);
        }
    }
    steps_log.push(if ran_post_merge.is_empty() {
        "Step 3 OK: main repo updated".to_string()
    } else {
        format!("Step 3 OK: main repo updated + ran {ran_post_merge:?}")
    });

    // Step 4: Clean worktree macOS .app bundles & remove worktree WITHOUT --force
    let app_notes = cleanup_macos_app_bundles(
        &wt_path,
        repo_cfg
            .get("exit")
            .and_then(|e| e.get("cleanup_macos_app_bundles")),
    );
    let wt_str = wt_path.display().to_string();
    let rm_proc = run_git(main_root, &["worktree", "remove", &wt_str])?;
    if rm_proc.code != 0 {
        eprintln!(
            "Error [Step 4]: `git worktree remove` refused (never uses --force):\n{}",
            rm_proc.stderr.trim()
        );
        return Ok(1);
    }
    if wt_path.exists() {
        eprintln!(
            "Error [Step 4]: worktree directory still exists after removal: {}",
            wt_path.display()
        );
        return Ok(1);
    }
    steps_log.push(if app_notes.is_empty() {
        format!("Step 4 OK: removed worktree {}", wt_path.display())
    } else {
        format!(
            "Step 4 OK: removed worktree {} ({} app cleanup actions)",
            wt_path.display(),
            app_notes.len()
        )
    });

    // Immediately flip session state to exited once worktree directory is gone
    let mut state_update_err: Option<String> = None;
    if let Some(ref sp) = state_path
        && cur_state.as_ref().is_some_and(|cs| {
            cs.get("worktree_path")
                .and_then(Value::as_str)
                .is_some_and(|wp| same_resolved_str(wp, &wt_path))
        })
        && let Err(err) = mark_session_exited(
            Some(sp),
            cur_state.as_ref(),
            main_root,
            &repo.common_dir,
            brain_dir.as_deref(),
            transcript_path.as_deref(),
        )
    {
        eprintln!("Warning [Step 4]: failed to mark session exited: {err}");
        state_update_err = Some(err);
    }

    // Step 5: Delete local branch (-D for squash merges) and remote branch + prune
    let del_local = run_git(main_root, &["branch", "-D", "--", &branch])?;
    if del_local.code != 0 {
        eprintln!(
            "Error [Step 5]: `git branch -D {branch}` failed:\n{}",
            del_local.stderr.trim()
        );
        return Ok(1);
    }

    let cfg_del_rem = repo_cfg
        .get("exit")
        .and_then(|e| e.get("delete_remote_branch"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let will_delete_remote = has_remote && cfg_del_rem && !no_remote_delete;
    let remote_status = if !has_remote {
        "no-remote"
    } else if !will_delete_remote {
        "skipped"
    } else {
        let exact_ref = format!("refs/heads/{branch}");
        let ls_rem = run_git(main_root, &["ls-remote", "--heads", "origin", &exact_ref])?;
        if ls_rem.code != 0 {
            eprintln!(
                "Error [Step 5]: `git ls-remote --heads origin {exact_ref}` failed:\n{}",
                ls_rem.stderr.trim()
            );
            return Ok(1);
        }
        let suffix = format!("\t{exact_ref}");
        let ref_exists = ls_rem.stdout.lines().any(|l| l.ends_with(&suffix));
        let st = if ref_exists {
            let del_rem = run_git(main_root, &["push", "origin", "--delete", &exact_ref])?;
            if del_rem.code != 0 {
                eprintln!(
                    "Error [Step 5]: `git push origin --delete {exact_ref}` failed:\n{}",
                    del_rem.stderr.trim()
                );
                return Ok(1);
            }
            "deleted"
        } else {
            "already-absent"
        };
        let prune_proc = run_git(main_root, &["fetch", "--prune"])?;
        if prune_proc.code != 0 {
            eprintln!(
                "Error [Step 5]: `git fetch --prune` failed:\n{}",
                prune_proc.stderr.trim()
            );
            return Ok(1);
        }
        st
    };
    steps_log.push(format!(
        "Step 5 OK: deleted local branch `{branch}` (remote: {remote_status})"
    ));

    // Step 6: Double verification using plumbing `for-each-ref`
    let remaining_wts = parse_worktree_list(main_root)?;
    let wt_still_present = remaining_wts
        .iter()
        .any(|w| same_resolved_str(&w.path, &wt_path));
    let ref_proc = run_git(
        main_root,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes/origin",
        ],
    )?;
    if ref_proc.code != 0 {
        eprintln!(
            "Error [Step 6]: `git for-each-ref` failed:\n{}",
            ref_proc.stderr.trim()
        );
        return Ok(1);
    }
    let ref_set: HashSet<&str> = ref_proc
        .stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let local_still_present = ref_set.contains(format!("refs/heads/{branch}").as_str());
    let remote_still_present =
        will_delete_remote && ref_set.contains(format!("refs/remotes/origin/{branch}").as_str());
    if wt_still_present || local_still_present || remote_still_present {
        eprintln!(
            "Error [Step 6]: verification failed \
             (wt_present={wt_still_present}, local_branch={local_still_present}, remote_branch={remote_still_present})."
        );
        return Ok(1);
    }
    steps_log.push(
        "Step 6 OK: verified worktree and branches are gone via `worktree list` & `for-each-ref`"
            .to_string(),
    );

    let result = json!({
        "closed": true,
        "main_dir": main_root.display().to_string(),
        "worktree_path": wt_path.display().to_string(),
        "branch": branch,
        "remote_branch_status": remote_status,
        "post_merge_commands": ran_post_merge,
        "app_cleanup_notes": app_notes,
        "steps": steps_log,
    });
    if as_json {
        if let Ok(s) = serde_json::to_string_pretty(&result) {
            println!("{s}");
        }
    } else {
        println!("Closed merged worktree '{branch}' ({}):", wt_path.display());
        for s in &steps_log {
            println!("  - {s}");
        }
        for note in &app_notes {
            println!("  - {note}");
        }
    }
    if let Some(err) = state_update_err {
        return Err(CliErr::Runtime(format!(
            "Closeout removed worktree and branch, but failed to update session state: {err}"
        )));
    }
    Ok(0)
}

fn cmd_status(args: &[String]) -> Result<i32, CliErr> {
    let mut repo_arg: Option<String> = None;
    let mut session_arg: Option<String> = None;
    let mut brain_dir_arg: Option<String> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            if i + 1 < args.len() {
                eprintln!(
                    "agy-wt status: error: unexpected positional argument: {}",
                    args[i + 1]
                );
                return Ok(2);
            }
            break;
        }
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("status", flag, inline_val) {
                    return Ok(2);
                }
                println!(
                    "usage: agy-wt status [--repo DIR] [--session CID] [--brain-dir DIR] [--json]"
                );
                return Ok(0);
            }
            "--repo" => {
                repo_arg =
                    Some(take_flag_value("status", args, &mut i, flag, inline_val)?.to_string())
            }
            "--session" => {
                session_arg =
                    Some(take_flag_value("status", args, &mut i, flag, inline_val)?.to_string())
            }
            "--brain-dir" => {
                brain_dir_arg =
                    Some(take_flag_value("status", args, &mut i, flag, inline_val)?.to_string())
            }
            "--json" => {
                if reject_bool_inline("status", flag, inline_val) {
                    return Ok(2);
                }
                as_json = true;
            }
            other => {
                eprintln!("agy-wt status: error: unrecognized argument: {other}");
                return Ok(2);
            }
        }
        i += 1;
    }

    let repo = require_repo(repo_arg.as_deref())?;
    let main_root = &repo.main_root;
    let cfg = require_config()?;
    let repo_cfg = resolve_repo_config(&cfg, main_root);
    let is_strict = is_strict_main_repo(&cfg, main_root);
    let (brain_dir, _, bind_source) = resolve_brain_dir(
        main_root,
        session_arg.as_deref(),
        brain_dir_arg.as_deref(),
        false,
    )?;
    let state_path = brain_dir.as_deref().map(state_file_for_brain_dir);
    let mut cur_state: Option<Map<String, Value>> = None;
    if let Some(ref sp) = state_path {
        let (st, err) = read_worktree_state_strict(sp);
        if let Some(msg) = err {
            eprintln!("Error: {msg}");
            return Ok(1);
        }
        cur_state = st;
    }

    let wt_raw = cur_state
        .as_ref()
        .and_then(|cs| cs.get("worktree_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let active = cur_state.as_ref().is_some_and(|cs| {
        cs.get("state").and_then(Value::as_str) == Some("active")
            && !wt_raw.is_empty()
            && cs
                .get("main_dir")
                .and_then(Value::as_str)
                .is_some_and(|md| same_resolved_str(md, main_root))
            && resolve_path_safe(wt_raw, None).is_ok_and(|p| p.is_dir())
    });

    let guard_cfg = repo_cfg.get("guard").and_then(Value::as_object);
    let guard_enabled = guard_cfg
        .and_then(|g| g.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let guard_mode = guard_cfg
        .and_then(|g| g.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("active-and-strict");

    let out = json!({
        "main_dir": main_root.display().to_string(),
        "current_dir": repo.root.display().to_string(),
        "current_is_linked": repo.is_linked,
        "current_branch": repo.branch,
        "strict_main_repo": is_strict,
        "guard_enabled": guard_enabled,
        "guard_mode": guard_mode,
        "protected_paths": repo_cfg.get("protected_paths").cloned().unwrap_or_else(|| json!([])),
        "session_bind_source": bind_source,
        "state_file": state_path.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
        "session_active": active,
        "session_state": cur_state.as_ref().map(|m| Value::Object(m.clone())).unwrap_or(Value::Null),
    });

    if as_json {
        if let Ok(s) = serde_json::to_string_pretty(&out) {
            println!("{s}");
        }
    } else {
        println!(
            "Main repo:  {} (branch: {})",
            main_root.display(),
            read_git_head(&repo.common_dir)
        );
        println!(
            "Strict:     {} (guard: {})",
            if is_strict { "yes" } else { "no" },
            if guard_enabled {
                guard_mode
            } else {
                "disabled"
            }
        );
        if active && let Some(ref cs) = cur_state {
            let br = cs.get("branch").and_then(Value::as_str).unwrap_or("");
            println!("Active WT:  {wt_raw} (branch: {br})");
        } else {
            println!("Active WT:  none");
        }
    }
    Ok(0)
}

fn cmd_list(args: &[String]) -> Result<i32, CliErr> {
    let mut repo_arg: Option<String> = None;
    let mut session_arg: Option<String> = None;
    let mut brain_dir_arg: Option<String> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            if i + 1 < args.len() {
                eprintln!(
                    "agy-wt list: error: unexpected positional argument: {}",
                    args[i + 1]
                );
                return Ok(2);
            }
            break;
        }
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("list", flag, inline_val) {
                    return Ok(2);
                }
                println!(
                    "usage: agy-wt list [--repo DIR] [--session CID] [--brain-dir DIR] [--json]"
                );
                return Ok(0);
            }
            "--repo" => {
                repo_arg =
                    Some(take_flag_value("list", args, &mut i, flag, inline_val)?.to_string())
            }
            "--session" => {
                session_arg =
                    Some(take_flag_value("list", args, &mut i, flag, inline_val)?.to_string())
            }
            "--brain-dir" => {
                brain_dir_arg =
                    Some(take_flag_value("list", args, &mut i, flag, inline_val)?.to_string())
            }
            "--json" => {
                if reject_bool_inline("list", flag, inline_val) {
                    return Ok(2);
                }
                as_json = true;
            }
            other => {
                eprintln!("agy-wt list: error: unrecognized argument: {other}");
                return Ok(2);
            }
        }
        i += 1;
    }

    let repo = require_repo(repo_arg.as_deref())?;
    let main_root = &repo.main_root;
    let (brain_dir, _, _) = resolve_brain_dir(
        main_root,
        session_arg.as_deref(),
        brain_dir_arg.as_deref(),
        false,
    )?;
    let cur_state = brain_dir
        .as_deref()
        .and_then(|bd| read_worktree_state(&state_file_for_brain_dir(bd)));

    let active_path: Option<PathBuf> = cur_state.as_ref().and_then(|cs| {
        if cs.get("state").and_then(Value::as_str) != Some("active") {
            return None;
        }
        let md = cs.get("main_dir").and_then(Value::as_str)?;
        if !same_resolved_str(md, main_root) {
            return None;
        }
        let wp = cs.get("worktree_path").and_then(Value::as_str)?.trim();
        if wp.is_empty() {
            return None;
        }
        resolve_path_safe(wp, None).ok()
    });

    let entries = parse_worktree_list(main_root)?;
    if as_json {
        let json_entries: Vec<Value> = entries
            .iter()
            .map(|e| {
                let is_active = active_path
                    .as_deref()
                    .is_some_and(|ap| same_resolved_str(&e.path, ap));
                e.to_json(is_active)
            })
            .collect();
        if let Ok(s) = serde_json::to_string_pretty(&json_entries) {
            println!("{s}");
        }
    } else {
        for e in &entries {
            let is_active = active_path
                .as_deref()
                .is_some_and(|ap| same_resolved_str(&e.path, ap));
            let mut markers = Vec::new();
            if e.is_main {
                markers.push("main");
            }
            if is_active {
                markers.push("ACTIVE");
            }
            if e.prunable {
                markers.push("prunable");
            }
            let tag = if markers.is_empty() {
                String::new()
            } else {
                format!(" [{}]", markers.join(" "))
            };
            let br = if e.branch.is_empty() {
                "(detached)"
            } else {
                e.branch.as_str()
            };
            println!("  {br:32}  {}{tag}", e.path);
        }
    }
    Ok(0)
}

fn cmd_strict(args: &[String]) -> Result<i32, CliErr> {
    let mut action: Option<String> = None;
    let mut path_arg: Option<String> = None;
    let mut as_json = false;
    let mut end_opts = false;

    let mut i = 0;
    while i < args.len() {
        if !end_opts && args[i] == "--" {
            end_opts = true;
            i += 1;
            continue;
        }
        if end_opts {
            let pos = args[i].as_str();
            if action.is_none() {
                if !matches!(pos, "add" | "remove" | "list") {
                    eprintln!(
                        "agy-wt strict: error: invalid action {pos:?} (choose from add, remove, list)"
                    );
                    return Ok(2);
                }
                action = Some(pos.to_string());
            } else if path_arg.is_none() {
                path_arg = Some(pos.to_string());
            } else {
                eprintln!("agy-wt strict: error: extra positional argument: {pos}");
                return Ok(2);
            }
            i += 1;
            continue;
        }
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("strict", flag, inline_val) {
                    return Ok(2);
                }
                println!("usage: agy-wt strict {{add|remove|list}} [path] [--json]");
                return Ok(0);
            }
            "--json" => {
                if reject_bool_inline("strict", flag, inline_val) {
                    return Ok(2);
                }
                as_json = true;
            }
            other if other.starts_with('-') => {
                eprintln!("agy-wt strict: error: unrecognized argument: {other}");
                return Ok(2);
            }
            pos => {
                if action.is_none() {
                    if !matches!(pos, "add" | "remove" | "list") {
                        eprintln!(
                            "agy-wt strict: error: invalid action {pos:?} (choose from add, remove, list)"
                        );
                        return Ok(2);
                    }
                    action = Some(pos.to_string());
                } else if path_arg.is_none() {
                    path_arg = Some(pos.to_string());
                } else {
                    eprintln!("agy-wt strict: error: extra positional argument: {pos}");
                    return Ok(2);
                }
            }
        }
        i += 1;
    }

    let Some(act) = action else {
        eprintln!("agy-wt strict: error: missing action (add|remove|list)");
        return Ok(2);
    };

    let cfg_path = default_config_path();
    let (mut raw_cfg, _) = match load_raw_config_strict(Some(&cfg_path)) {
        Ok(res) => res,
        Err(exc) => {
            eprintln!("Error: {exc}");
            return Ok(1);
        }
    };

    let mut strict_list: Vec<Value> = raw_cfg
        .get("strict_main_repos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if act == "list" {
        if as_json {
            let out = json!({
                "config_path": cfg_path.display().to_string(),
                "strict_main_repos": strict_list,
            });
            if let Ok(s) = serde_json::to_string_pretty(&out) {
                println!("{s}");
            }
        } else if strict_list.is_empty() {
            println!("No strict_main_repos configured ({}).", cfg_path.display());
        } else {
            println!("strict_main_repos ({}):", cfg_path.display());
            for item in &strict_list {
                if let Some(s) = item.as_str() {
                    println!("  - {s}");
                } else {
                    println!("  - {item}");
                }
            }
        }
        return Ok(0);
    }

    let main_root = match path_arg.as_deref() {
        Some(p) => {
            let resolved = resolve_path_safe(p, None)?;
            find_git_repo_info(&resolved)
                .map(|r| r.main_root)
                .unwrap_or(resolved)
        }
        None => require_repo(None)?.main_root,
    };
    let display_entry = normalize_home_display(&main_root);

    if act == "add" {
        let exists = strict_list
            .iter()
            .filter_map(Value::as_str)
            .any(|x| entry_matches_repo(x, &main_root));
        if !exists {
            strict_list.push(Value::String(display_entry.clone()));
            raw_cfg.insert("strict_main_repos".to_string(), Value::Array(strict_list));
            let mut pretty =
                serde_json::to_string_pretty(&Value::Object(raw_cfg)).map_err(|e| e.to_string())?;
            pretty.push('\n');
            atomic_write_private(&cfg_path, &pretty, 0o600).map_err(|e| e.to_string())?;
            println!("Added to strict_main_repos: {display_entry}");
        } else {
            println!("Already in strict_main_repos: {display_entry}");
        }
        return Ok(0);
    }

    if act == "remove" {
        let before = strict_list.len();
        strict_list.retain(|x| {
            !x.as_str()
                .is_some_and(|s| entry_matches_repo(s, &main_root))
        });
        if strict_list.len() == before {
            println!("Not found in strict_main_repos: {display_entry}");
            return Ok(0);
        }
        raw_cfg.insert("strict_main_repos".to_string(), Value::Array(strict_list));
        let mut pretty =
            serde_json::to_string_pretty(&Value::Object(raw_cfg)).map_err(|e| e.to_string())?;
        pretty.push('\n');
        atomic_write_private(&cfg_path, &pretty, 0o600).map_err(|e| e.to_string())?;
        println!("Removed from strict_main_repos: {display_entry}");
        return Ok(0);
    }

    Ok(1)
}

fn cmd_init_config(args: &[String]) -> Result<i32, CliErr> {
    let mut force = false;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            if i + 1 < args.len() {
                eprintln!(
                    "agy-wt init-config: error: unexpected positional argument: {}",
                    args[i + 1]
                );
                return Ok(2);
            }
            break;
        }
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("init-config", flag, inline_val) {
                    return Ok(2);
                }
                println!("usage: agy-wt init-config [--force]");
                return Ok(0);
            }
            "--force" => {
                if reject_bool_inline("init-config", flag, inline_val) {
                    return Ok(2);
                }
                force = true;
            }
            other => {
                eprintln!("agy-wt init-config: error: unrecognized argument: {other}");
                return Ok(2);
            }
        }
        i += 1;
    }

    let cfg_path = default_config_path();
    let exists_no_follow = match fs::symlink_metadata(&cfg_path) {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => {
            return Err(CliErr::Runtime(format!(
                "Failed to inspect config path '{}': {e}",
                cfg_path.display()
            )));
        }
    };
    if exists_no_follow && !force {
        println!(
            "Config already exists: {} (pass --force to overwrite)",
            cfg_path.display()
        );
        return Ok(0);
    }
    let example = plugin_root().join("config.example.json");
    let content = if example.is_file() {
        fs::read_to_string(&example).map_err(|e| e.to_string())?
    } else {
        let mut pretty =
            serde_json::to_string_pretty(&default_config()).map_err(|e| e.to_string())?;
        pretty.push('\n');
        pretty
    };
    atomic_write_private(&cfg_path, &content, 0o600).map_err(|e| e.to_string())?;
    println!("Wrote config: {}", cfg_path.display());
    Ok(0)
}

fn sha256_file(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(sha256_hex(&bytes))
}

fn run_guard_smoke(
    guard_bin: &Path,
    guard_cwd: &Path,
    payload: &str,
) -> Result<(i32, String, String, f64), String> {
    let t0 = Instant::now();
    let mut cmd = Command::new(guard_bin);
    cmd.current_dir(guard_cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let pgid = libc::pid_t::try_from(child.id()).ok().filter(|&p| p > 1);
    if let Some(mut sin) = child.stdin.take() {
        let _ = sin.write_all(payload.as_bytes());
    }

    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    let _ = thread::spawn(move || {
        let mut s = Vec::new();
        if let Some(p) = out_pipe {
            let _ = p.take(MAX_SMOKE_OUT_BYTES).read_to_end(&mut s);
        }
        let _ = out_tx.send(String::from_utf8_lossy(&s).into_owned());
    });
    let _ = thread::spawn(move || {
        let mut s = Vec::new();
        if let Some(p) = err_pipe {
            let _ = p.take(MAX_SMOKE_OUT_BYTES).read_to_end(&mut s);
        }
        let _ = err_tx.send(String::from_utf8_lossy(&s).into_owned());
    });

    let deadline = Instant::now() + Duration::from_millis(DOCTOR_SMOKE_TIMEOUT_MS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    if let Some(p) = pgid {
                        // SAFETY: child owns process group `p` (`process_group(0)`) and `p > 1`.
                        unsafe {
                            libc::kill(-p, libc::SIGKILL);
                        }
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timed out after {DOCTOR_SMOKE_TIMEOUT_MS}ms"));
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                if let Some(p) = pgid {
                    // SAFETY: child owns process group `p` and `p > 1`.
                    unsafe {
                        libc::kill(-p, libc::SIGKILL);
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
    };
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let rem = deadline.saturating_duration_since(Instant::now());
    let stdout = out_rx.recv_timeout(rem).unwrap_or_default();
    let stderr = err_rx
        .recv_timeout(Duration::from_millis(100))
        .unwrap_or_default();
    Ok((status.code().unwrap_or(-1), stdout, stderr, elapsed_ms))
}

fn cmd_doctor(args: &[String]) -> Result<i32, CliErr> {
    if let Some(arg) = args.first() {
        let (flag, inline_val) = split_flag(arg);
        match flag {
            "-h" | "--help" => {
                if reject_bool_inline("doctor", flag, inline_val) {
                    return Ok(2);
                }
                println!("usage: agy-wt doctor");
                return Ok(0);
            }
            other => {
                eprintln!("agy-wt doctor: error: unrecognized argument: {other}");
                return Ok(2);
            }
        }
    }

    let mut checks: Vec<(&str, bool, String)> = Vec::new();

    // 1. git binary
    match Command::new("git").arg("--version").output() {
        Ok(out) => {
            let detail = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            checks.push((
                "git binary",
                out.status.success(),
                if detail.is_empty() { err } else { detail },
            ));
        }
        Err(e) => checks.push(("git binary", false, e.to_string())),
    }

    // 2. Config file + raw schema validation
    let cfg_path = default_config_path();
    let mut raw_cfg = Map::new();
    let mut raw_existed = false;
    let mut cfg_err: Option<String> = None;
    let cfg = match load_raw_config_strict(Some(&cfg_path)) {
        Ok((rc, ex)) => {
            raw_cfg = rc;
            raw_existed = ex;
            if ex {
                deep_merge(&default_config(), &Value::Object(raw_cfg.clone()))
            } else {
                default_config()
            }
        }
        Err(exc) => {
            cfg_err = Some(format!(
                "Invalid or unreadable config {}: {exc}",
                cfg_path.display()
            ));
            default_config()
        }
    };

    if let Some(ref err) = cfg_err {
        checks.push(("config file", false, err.clone()));
    } else {
        let mut type_issues: Vec<String> = Vec::new();
        if let Some(v) = raw_cfg.get("strict_main_repos")
            && !v.is_array()
        {
            type_issues.push("strict_main_repos must be a JSON list".to_string());
        }
        for sect in ["guard", "enter", "exit", "repos"] {
            if let Some(v) = raw_cfg.get(sect)
                && !v.is_object()
            {
                type_issues.push(format!("{sect} must be a JSON object"));
            }
        }

        let strict_cnt = cfg
            .get("strict_main_repos")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let detail = if raw_existed {
            format!("{} (strict_main_repos={strict_cnt})", cfg_path.display())
        } else {
            format!(
                "using built-in defaults ({} not created yet)",
                cfg_path.display()
            )
        };
        if !type_issues.is_empty() {
            checks.push(("config file", false, type_issues.join("; ")));
        } else {
            checks.push(("config file", true, detail));
        }

        let mut guard_issues: Vec<String> = Vec::new();
        let g_guard = cfg.get("guard").cloned().unwrap_or_else(|| json!({}));
        let g_mode = g_guard
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !VALID_GUARD_MODES.contains(&g_mode.as_str()) {
            guard_issues.push(format!("global guard.mode={g_mode:?}"));
        }
        if let Some(pats) = g_guard
            .get("install_command_patterns")
            .and_then(Value::as_array)
        {
            for pat in pats {
                match pat.as_str() {
                    Some(s) => {
                        if let Err(exc) = Regex::new(s) {
                            guard_issues.push(format!("global {s:?}: {exc}"));
                        }
                    }
                    None => guard_issues
                        .push("global install_command_patterns contains non-string".to_string()),
                }
            }
        }

        if let Some(raw_repos) = raw_cfg.get("repos").and_then(Value::as_object) {
            for (rkey, rval) in raw_repos {
                let Some(robj) = rval.as_object() else {
                    guard_issues.push(format!("repos['{rkey}'] must be a JSON object"));
                    continue;
                };
                let r_eff_g = effective_guard_for_override(&g_guard, robj);
                let rmode = r_eff_g
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if !VALID_GUARD_MODES.contains(&rmode.as_str()) {
                    guard_issues.push(format!("repos['{rkey}'].guard.mode='{rmode}'"));
                }
                if let Some(pats) = r_eff_g
                    .get("install_command_patterns")
                    .and_then(Value::as_array)
                {
                    for pat in pats {
                        match pat.as_str() {
                            Some(s) => {
                                if let Err(exc) = Regex::new(s) {
                                    guard_issues.push(format!("repos['{rkey}'] {s:?}: {exc}"));
                                }
                            }
                            None => guard_issues.push(format!(
                                "repos['{rkey}'] install_command_patterns contains non-string"
                            )),
                        }
                    }
                }
            }
        }

        if !guard_issues.is_empty() {
            checks.push(("guard config", false, guard_issues.join("; ")));
        } else {
            checks.push((
                "guard config",
                true,
                format!("mode={g_mode}, patterns valid"),
            ));
        }
    }

    // 3. Installed plugin + drift detection + smoke test of the ACTUAL installed guard
    let installed_root = home_dir()
        .join(".gemini")
        .join("config")
        .join("plugins")
        .join("agy-worktree");
    let installed_hooks = installed_root.join("hooks.json");
    let installed_guard = installed_root.join("bin").join("worktree-guard");
    let source_root = plugin_root();

    let (guard_to_test, guard_cwd) = if installed_hooks.is_file() && installed_guard.is_file() {
        let mut drift_files: Vec<&str> = Vec::new();
        if !same_resolved_path(&installed_root, &source_root) {
            for rel in ["hooks.json", "bin/agy-wt", "bin/worktree-guard"] {
                let h_src = sha256_file(&source_root.join(rel));
                let h_inst = sha256_file(&installed_root.join(rel));
                if h_src.is_some() && h_inst != h_src {
                    drift_files.push(rel);
                }
            }
        }
        if !drift_files.is_empty() {
            checks.push((
                "installed plugin",
                false,
                format!(
                    "out of sync with {} ({}); run `agy plugin install {}`",
                    source_root.display(),
                    drift_files.join(", "),
                    source_root.display()
                ),
            ));
        } else {
            checks.push((
                "installed plugin",
                true,
                installed_hooks.display().to_string(),
            ));
        }
        (installed_guard, installed_root)
    } else {
        checks.push((
            "installed plugin",
            false,
            format!(
                "missing {} or {}",
                installed_hooks.display(),
                installed_guard.display()
            ),
        ));
        (source_root.join("bin").join("worktree-guard"), source_root)
    };

    // 4. Guard binary smoke + latency
    if guard_to_test.is_file() {
        let smoke_payload = json!({
            "conversationId": "doctor-smoke",
            "cwd": "/tmp",
            "toolCall": {"name": "write_file", "args": {"Path": "/tmp/doctor-smoke.txt"}},
        })
        .to_string();
        match run_guard_smoke(&guard_to_test, &guard_cwd, &smoke_payload) {
            Ok((rc, stdout, stderr, ms)) => {
                let ok = rc == 0 && stdout.contains("\"allow\"");
                let msg = if !stdout.trim().is_empty() {
                    stdout.trim()
                } else {
                    stderr.trim()
                };
                checks.push(("worktree-guard smoke", ok, format!("{ms:.1}ms ({msg})")));
            }
            Err(exc) => checks.push(("worktree-guard smoke", false, exc)),
        }
    } else {
        checks.push((
            "worktree-guard smoke",
            false,
            format!("missing {}", guard_to_test.display()),
        ));
    }

    // 5. strict_main_repos paths check
    if cfg_err.is_some() {
        checks.push((
            "strict_main_repos paths",
            false,
            "skipped due to config error".to_string(),
        ));
    } else {
        match cfg.get("strict_main_repos").and_then(Value::as_array) {
            None => checks.push((
                "strict_main_repos paths",
                false,
                "strict_main_repos must be a JSON list".to_string(),
            )),
            Some(list) => {
                let missing: Vec<&str> = list
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|r| {
                        (r.contains('/') || r.starts_with('~')) && !safe_expanduser(r).exists()
                    })
                    .collect();
                checks.push((
                    "strict_main_repos paths",
                    missing.is_empty(),
                    if missing.is_empty() {
                        "all exist".to_string()
                    } else {
                        format!("missing: {}", missing.join(", "))
                    },
                ));
            }
        }
    }

    // 6. Session hint directory health
    let hdir = hint_dir_path();
    match fs::symlink_metadata(&hdir) {
        Ok(st) => {
            let mode = st.permissions().mode() & 0o7777;
            let ok = st.file_type().is_dir() && st.uid() == current_uid() && (mode & 0o077) == 0;
            checks.push((
                "session hint dir",
                ok,
                format!("{} (mode=0o{:o})", hdir.display(), mode),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => checks.push((
            "session hint dir",
            true,
            format!("{} (will be created on first hook run)", hdir.display()),
        )),
        Err(e) => checks.push((
            "session hint dir",
            false,
            format!("{}: {e}", hdir.display()),
        )),
    }

    let all_ok = checks.iter().all(|(_, ok, _)| *ok);
    for (name, ok, detail) in checks {
        let tag = if ok { "[OK]" } else { "[FAIL]" };
        println!("{tag:6} {name}: {detail}");
    }
    Ok(if all_ok { 0 } else { 1 })
}

fn print_root_help() {
    println!(
        "usage: agy-wt {{enter,exit,close,status,list,strict,init-config,doctor}} ...\n\n\
         Antigravity CLI git worktree lifecycle manager.\n\n\
         Subcommands:\n\
         \x20 enter         Create or reuse a linked worktree and bind current agy session\n\
         \x20 exit          Unbind current agy session from its active worktree\n\
         \x20 close         Run 6-step post-merge closeout (verify, clean, pull, remove, delete branches)\n\
         \x20 status        Show worktree and guard status for current repo/session\n\
         \x20 list          List all worktrees for current repository\n\
         \x20 strict        Manage strict_main_repos list in ~/.gemini/config/agy-worktree.json\n\
         \x20 init-config   Create ~/.gemini/config/agy-worktree.json from template\n\
         \x20 doctor        Diagnose agy-worktree configuration, installed plugin drift, and latency"
    );
}

pub fn run_cli(args: &[String]) -> i32 {
    let Some((first, rest)) = args.split_first() else {
        print_root_help();
        return 2;
    };
    let res = match first.as_str() {
        "-h" | "--help" => {
            print_root_help();
            Ok(0)
        }
        "enter" => cmd_enter(rest),
        "exit" => cmd_exit(rest),
        "close" => cmd_close(rest),
        "status" => cmd_status(rest),
        "list" => cmd_list(rest),
        "strict" => cmd_strict(rest),
        "init-config" => cmd_init_config(rest),
        "doctor" => cmd_doctor(rest),
        other => {
            eprintln!("agy-wt: error: invalid subcommand: {other:?}");
            eprintln!("Run `agy-wt --help` for available subcommands.");
            Ok(2)
        }
    };
    match res {
        Ok(code) => code,
        Err(CliErr::Usage(msg)) => {
            eprintln!("{msg}");
            2
        }
        Err(CliErr::Runtime(msg)) => {
            eprintln!("Error: {msg}");
            1
        }
    }
}
