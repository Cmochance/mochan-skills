//! Main-repo protection policy, git/make/delete guards, protected_paths enforcement,
//! and PreToolUse session hint recording for `worktree-guard`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::env;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Map, Value};

use wt_core::config::{
    DEFAULT_MAKE_INSTALL_PATTERN, VALID_GUARD_MODES, effective_guard_for_override,
    is_strict_main_repo, load_config_checked, resolve_repo_config,
};
use wt_core::git_topo::{find_git_repo_info, inspect_git_dir_directly};
use wt_core::path_util::{
    case_key, case_key_str, glob_match, home_dir, is_path_within, match_allow_path,
    rel_posix_within, resolve_path_safe, same_resolved_str,
};
use wt_core::session::{
    brain_dir_from_hook_payload, is_safe_session_id, read_worktree_state, state_file_for_brain_dir,
    write_session_hint,
};

use crate::no_verify::{PROTECTED_GIT_SUBCMDS, check_git_no_verify, extract_piped_shell_literal};
use crate::shell::{
    basename_str, parse_shell_segments, strip_redirections_for_tokens, tokenize_segment,
    unwrap_tokens,
};

pub const FILE_WRITE_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "write_to_file",
    "replace_file_content",
    "multi_replace_file_content",
];

const FILE_PATH_ARG_KEYS: &[&str] = &["Path", "TargetFile", "path", "file_path", "target_file"];

const GIT_ALWAYS_BLOCKED_SUBCMDS: &[&str] = &[
    "commit",
    "add",
    "stage",
    "rm",
    "mv",
    "checkout",
    "checkout-index",
    "switch",
    "merge",
    "rebase",
    "cherry-pick",
    "reset",
    "revert",
    "stash",
    "am",
    "apply",
    "restore",
    "clean",
    "update-ref",
];

const GIT_BRANCH_LIST_FLAGS: &[&str] = &[
    "-a",
    "--all",
    "-r",
    "--remotes",
    "-l",
    "--list",
    "--show-current",
    "-v",
    "-vv",
    "--verbose",
    "--contains",
    "--no-contains",
    "--merged",
    "--no-merged",
    "--points-at",
    "--no-color",
    "--color",
    "--format",
    "--sort",
];

const GIT_BRANCH_LIST_VALUE_FLAGS: &[&str] = &[
    "--contains",
    "--no-contains",
    "--merged",
    "--no-merged",
    "--points-at",
    "--format",
    "--sort",
];

const GIT_BRANCH_LIST_PREFIXES: &[&str] = &[
    "--sort=",
    "--format=",
    "--color=",
    "--contains=",
    "--merged=",
    "--no-merged=",
    "--points-at=",
];

const GIT_PULL_FORBIDDEN_FLAGS: &[&str] = &[
    "--no-ff",
    "--ff",
    "--rebase",
    "-r",
    "--squash",
    "--no-ff-only",
];

const GIT_PUSH_VALUE_FLAGS: &[&str] =
    &["-o", "--push-option", "--repo", "--receive-pack", "--exec"];
const PROTECTED_BRANCH_NAMES: &[&str] = &["main", "master"];
const MAKE_BINS: &[&str] = &["make", "gmake"];
const SHELL_BINS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh"];
const DATA_ONLY_CMDS: &[&str] = &[
    "git", "gh", "rg", "grep", "egrep", "fgrep", "echo", "printf", "cat", "ls", "find", "head",
    "tail", "sed", "awk", "pbcopy",
];
const DELETE_CMDS: &[&str] = &["rm", "rmdir", "unlink"];
const GIT_CHECK_TIMEOUT_MS: u64 = 2_000;
const MAX_SHELL_C_DEPTH: usize = 4;

fn is_combined_branch_list_short(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|c| matches!(c, 'a' | 'r' | 'l' | 'v'))
}

fn is_num_arg(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut parts = s.split('.');
    let first = parts.next().unwrap_or("");
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(frac) => {
            !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) && parts.next().is_none()
        }
    }
}

fn run_git_status_code(main_root: &Path, args: &[&str], timeout_ms: u64) -> Result<i32, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(main_root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);

    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let pgid = libc::pid_t::try_from(child.id()).ok().filter(|&p| p > 1);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Ok(st.code().unwrap_or(-1)),
            Ok(None) => {
                if Instant::now() >= deadline {
                    if let Some(p) = pgid {
                        // SAFETY: child owns its process group (`process_group(0)`) and `p > 1`.
                        unsafe {
                            libc::kill(-p, libc::SIGKILL);
                        }
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timed out after {timeout_ms}ms"));
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                if let Some(p) = pgid {
                    // SAFETY: child owns its process group and `p > 1`.
                    unsafe {
                        libc::kill(-p, libc::SIGKILL);
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
    }
}

/// Return true if `rel_posix` is tracked in `main_root`'s git index (fail-closed on git errors).
pub fn git_is_tracked(main_root: &Path, rel_posix: &str) -> bool {
    let pathspec = if cfg!(target_os = "macos") {
        format!(":(icase,literal){rel_posix}")
    } else {
        format!(":(literal){rel_posix}")
    };
    match run_git_status_code(
        main_root,
        &["ls-files", "--error-unmatch", "--", &pathspec],
        GIT_CHECK_TIMEOUT_MS,
    ) {
        Ok(0) => true,
        Ok(1) => false,
        Ok(rc) => {
            eprintln!(
                "Warning: git ls-files failed (rc={rc}) in {}",
                main_root.display()
            );
            true
        }
        Err(err) => {
            eprintln!(
                "Warning: git ls-files error in {}: {err}",
                main_root.display()
            );
            true
        }
    }
}

/// Return true if `rel_posix` matches `.gitignore` or `.git/info/exclude`.
pub fn git_is_ignored(main_root: &Path, rel_posix: &str) -> bool {
    matches!(
        run_git_status_code(
            main_root,
            &["check-ignore", "-q", "--", rel_posix],
            GIT_CHECK_TIMEOUT_MS,
        ),
        Ok(0)
    )
}

fn active_worktree_for_session(payload: &Map<String, Value>) -> Option<Map<String, Value>> {
    let brain_dir = brain_dir_from_hook_payload(payload, None)?;
    let state = read_worktree_state(&state_file_for_brain_dir(&brain_dir))?;
    if state.get("state").and_then(Value::as_str) != Some("active") {
        return None;
    }
    let wt_path_raw = state
        .get("worktree_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('\0'))?;
    let main_dir_raw = state
        .get("main_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('\0'))?;
    let wt_path = resolve_path_safe(wt_path_raw, None).ok()?;
    if !wt_path.is_dir() {
        return None;
    }
    let wt_info = find_git_repo_info(&wt_path)?;
    if !wt_info.is_linked || !same_resolved_str(main_dir_raw, &wt_info.main_root) {
        return None;
    }
    Some(state)
}

fn is_main_protected(
    main_root: &Path,
    cfg: &Value,
    repo_cfg: &Value,
    active_wt: Option<&Map<String, Value>>,
) -> (bool, bool, bool) {
    let guard_cfg = repo_cfg.get("guard").and_then(Value::as_object);
    let enabled = guard_cfg
        .and_then(|g| g.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !enabled {
        return (false, false, false);
    }
    let mut mode = guard_cfg
        .and_then(|g| g.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("active-and-strict")
        .trim()
        .to_ascii_lowercase();
    if !VALID_GUARD_MODES.contains(&mode.as_str()) {
        eprintln!("Warning: invalid guard.mode {mode:?}; treating as 'active-and-strict'");
        mode = "active-and-strict".to_string();
    }
    if mode == "off" {
        return (false, false, false);
    }

    let is_active_main = active_wt
        .and_then(|st| st.get("main_dir"))
        .and_then(Value::as_str)
        .is_some_and(|md| same_resolved_str(md, main_root));
    let is_strict_main = mode == "active-and-strict" && is_strict_main_repo(cfg, main_root);
    (
        is_active_main || is_strict_main,
        is_active_main,
        is_strict_main,
    )
}

fn check_main_path_write(
    target: &Path,
    main_root: &Path,
    cfg: &Value,
    active_wt: Option<&Map<String, Value>>,
    via_shell: bool,
) -> (bool, String) {
    let repo_cfg = resolve_repo_config(cfg, main_root);
    let (protected, is_active_main, _) = is_main_protected(main_root, cfg, &repo_cfg, active_wt);
    if !protected {
        return (true, String::new());
    }

    let Some(rel_posix) = rel_posix_within(target, main_root) else {
        return (true, String::new());
    };
    if rel_posix == "." {
        return (true, String::new());
    }

    let allow_patterns: Vec<String> = repo_cfg
        .get("guard")
        .and_then(Value::as_object)
        .and_then(|g| g.get("allow_main_paths"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if match_allow_path(&rel_posix, &allow_patterns) {
        return (true, String::new());
    }

    let cmp_rel = case_key_str(&rel_posix);
    let is_dot_git = cmp_rel == ".git" || cmp_rel.starts_with(".git/");
    if !is_dot_git
        && !git_is_tracked(main_root, &rel_posix)
        && git_is_ignored(main_root, &rel_posix)
    {
        return (true, String::new());
    }

    let verb = if via_shell {
        "shell redirection to"
    } else {
        "write to"
    };
    if is_active_main && let Some(st) = active_wt {
        let wt_base = st
            .get("worktree_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let wt_target = Path::new(wt_base).join(&rel_posix);
        let branch = st
            .get("branch")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                st.get("worktree_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("active worktree");
        return (
            false,
            format!(
                "Blocked {verb} main repo '{rel_posix}' while worktree '{branch}' is active. \
                 Target '{}' instead (or run `agy-wt exit` if leaving this worktree).",
                wt_target.display()
            ),
        );
    }

    let repo_name = main_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| main_root.display().to_string());
    (
        false,
        format!(
            "Blocked {verb} strict main repo '{repo_name}' ('{rel_posix}'). \
             Run `agy-wt enter <branch>` and edit inside the linked worktree. \
             (If this is an untracked local-only file, add its path to '{}/.git/info/exclude' first.)",
            main_root.display()
        ),
    )
}

fn check_file_write(
    target_raw: &str,
    cwd: &Path,
    cfg: &Value,
    active_wt: Option<&Map<String, Value>>,
) -> (bool, String) {
    if target_raw.is_empty() {
        return (true, String::new());
    }
    if target_raw.contains('\0') {
        return (
            false,
            "Blocked file write with invalid NUL byte in path.".to_string(),
        );
    }
    let Ok(target) = resolve_path_safe(target_raw, Some(cwd)) else {
        return (
            false,
            "Blocked file write with invalid path resolution.".to_string(),
        );
    };
    let Some(repo) = find_git_repo_info(&target) else {
        return (true, String::new());
    };
    if repo.is_linked {
        return (true, String::new());
    }
    check_main_path_write(&target, &repo.main_root, cfg, active_wt, false)
}

struct GitInvocation {
    eff_dir: PathBuf,
    explicit_gd: Option<PathBuf>,
    explicit_wt: Option<PathBuf>,
    subcmd: String,
    rest: Vec<String>,
    has_alias_override: bool,
}

fn is_git_alias_config_kv(kv: &str) -> bool {
    let key = kv.split_once('=').map_or(kv, |(k, _)| k).trim();
    key.to_ascii_lowercase().starts_with("alias.")
}

fn is_guarded_git_dashed_subcmd(subcmd: &str) -> bool {
    PROTECTED_GIT_SUBCMDS.contains(&subcmd)
        || GIT_ALWAYS_BLOCKED_SUBCMDS.contains(&subcmd)
        || matches!(subcmd, "config" | "worktree" | "pull" | "branch")
}

/// Normalize `git ...` or dashed `git-<subcmd> ...` into up to two canonical `["git", ...]`
/// views for `parse_git_invocation`, `check_git_no_verify`, and `check_git_main_mutation`.
///
/// On case-insensitive filesystems (e.g. macOS APFS), Git's multicall `git-core/git-*`
/// hardlinks check the `"git-"` prefix case-sensitively: mixed/uppercase basenames such as
/// `GIT-WORKTREE`, `GIT-AM`, or `GIT-STATUS` fall back to top-level `git <args...>`.
/// Returning both the top-level view (when `!cmd0.starts_with("git-")`) and the dashed
/// subcommand view (when `subcmd` is guarded) closes both multicall fallback and wrapper paths
/// without false positives on lowercase `git-lfs` / `git-credential-*` or `git-commit -c HEAD`.
fn normalize_git_token_views<'a>(
    cmd0: &str,
    tokens: &'a [String],
) -> [Option<Cow<'a, [String]>>; 2] {
    let lower = cmd0.to_ascii_lowercase();
    let stripped = lower.strip_suffix(".exe").unwrap_or(&lower);
    if stripped == "git" {
        return [Some(Cow::Borrowed(tokens)), None];
    }
    let Some(subcmd) = stripped.strip_prefix("git-") else {
        return [None, None];
    };
    let top_level_fallback = (!cmd0.starts_with("git-")).then_some(Cow::Borrowed(tokens));
    let dashed_subcmd = is_guarded_git_dashed_subcmd(subcmd).then(|| {
        let rest = tokens.get(1..).unwrap_or(&[]);
        let mut normalized = Vec::with_capacity(rest.len() + 2);
        normalized.push("git".to_string());
        normalized.push(subcmd.to_string());
        normalized.extend(rest.iter().cloned());
        Cow::Owned(normalized)
    });
    [top_level_fallback, dashed_subcmd]
}

fn parse_git_invocation(
    tokens: &[String],
    seg_cwd: &Path,
    seg_env: &HashMap<String, String>,
) -> GitInvocation {
    let mut eff_dir = seg_cwd.to_path_buf();
    let mut explicit_gd: Option<PathBuf> = None;
    let mut explicit_wt: Option<PathBuf> = None;
    let mut has_alias_override = false;

    if let Some(wt_env) = seg_env.get("GIT_WORK_TREE")
        && !wt_env.is_empty()
        && let Ok(p) = resolve_path_safe(wt_env, Some(seg_cwd))
    {
        explicit_wt = Some(p);
    }
    if let Some(gd_env) = seg_env.get("GIT_DIR")
        && !gd_env.is_empty()
        && let Ok(p) = resolve_path_safe(gd_env, Some(seg_cwd))
    {
        explicit_gd = Some(p);
    }

    let mut idx = 1usize;
    let n = tokens.len();
    while idx < n {
        let tok = &tokens[idx];
        if tok == "-C" && idx + 1 < n {
            if let Ok(p) = resolve_path_safe(&tokens[idx + 1], Some(&eff_dir)) {
                eff_dir = p;
            }
            idx += 2;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("-C")
            && !rest.is_empty()
        {
            if let Ok(p) = resolve_path_safe(rest, Some(&eff_dir)) {
                eff_dir = p;
            }
            idx += 1;
            continue;
        }
        if tok == "--git-dir" && idx + 1 < n {
            if let Ok(p) = resolve_path_safe(&tokens[idx + 1], Some(&eff_dir)) {
                explicit_gd = Some(p);
            }
            idx += 2;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("--git-dir=") {
            if let Ok(p) = resolve_path_safe(rest, Some(&eff_dir)) {
                explicit_gd = Some(p);
            }
            idx += 1;
            continue;
        }
        if tok == "--work-tree" && idx + 1 < n {
            if let Ok(p) = resolve_path_safe(&tokens[idx + 1], Some(&eff_dir)) {
                explicit_wt = Some(p);
            }
            idx += 2;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("--work-tree=") {
            if let Ok(p) = resolve_path_safe(rest, Some(&eff_dir)) {
                explicit_wt = Some(p);
            }
            idx += 1;
            continue;
        }
        if matches!(tok.as_str(), "-c" | "--config-env") && idx + 1 < n {
            if is_git_alias_config_kv(&tokens[idx + 1]) {
                has_alias_override = true;
            }
            idx += 2;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("-c")
            && !rest.is_empty()
        {
            if is_git_alias_config_kv(rest) {
                has_alias_override = true;
            }
            idx += 1;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("--config-env=") {
            if is_git_alias_config_kv(rest) {
                has_alias_override = true;
            }
            idx += 1;
            continue;
        }
        if matches!(
            tok.as_str(),
            "--namespace" | "--super-prefix" | "--attr-source"
        ) && idx + 1 < n
        {
            idx += 2;
            continue;
        }
        if tok.starts_with('-') {
            idx += 1;
            continue;
        }
        return GitInvocation {
            eff_dir,
            explicit_gd,
            explicit_wt,
            subcmd: tok.clone(),
            rest: tokens[idx + 1..].to_vec(),
            has_alias_override,
        };
    }

    GitInvocation {
        eff_dir,
        explicit_gd,
        explicit_wt,
        subcmd: String::new(),
        rest: Vec::new(),
        has_alias_override,
    }
}

fn normalize_branch_ref(raw_ref: &str) -> String {
    let s = raw_ref.trim();
    let stripped = s.strip_prefix("refs/heads/").unwrap_or(s);
    case_key_str(stripped)
}

fn check_git_config_mutation(rest: &[String]) -> (bool, String) {
    // Allow explicit `--global` / `--system` writes (never mutate main repo `.git/config`)
    if rest
        .iter()
        .any(|a| matches!(a.as_str(), "--global" | "--system"))
    {
        return (true, String::new());
    }

    // Modern `git config <subcmd>` (Git 2.46+)
    if let Some(first) = rest.first().map(String::as_str) {
        if matches!(first, "list" | "get") {
            return (true, String::new());
        }
        if matches!(
            first,
            "set" | "unset" | "rename-section" | "remove-section" | "edit"
        ) {
            return (
                false,
                format!("`git config {first}` is blocked in protected main repository."),
            );
        }
    }

    let mut has_read_flag = false;
    let mut positionals = 0usize;
    let mut skip_next = false;
    let mut end_opts = false;

    for arg in rest {
        if skip_next {
            skip_next = false;
            continue;
        }
        if end_opts {
            positionals += 1;
            continue;
        }
        if arg == "--" {
            end_opts = true;
            continue;
        }
        if matches!(
            arg.as_str(),
            "--add"
                | "--unset"
                | "--unset-all"
                | "--replace-all"
                | "--rename-section"
                | "--remove-section"
                | "--edit"
                | "-e"
        ) {
            return (
                false,
                format!("`git config {arg}` is blocked in protected main repository."),
            );
        }
        if matches!(
            arg.as_str(),
            "-l" | "--list"
                | "--get"
                | "--get-all"
                | "--get-regexp"
                | "--get-urlmatch"
                | "--get-color"
                | "--get-colorbool"
                | "-h"
                | "--help"
        ) {
            has_read_flag = true;
            continue;
        }
        if matches!(
            arg.as_str(),
            "--type" | "--default" | "-f" | "--file" | "--blob"
        ) {
            skip_next = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        positionals += 1;
    }

    if !has_read_flag && positionals >= 2 {
        return (
            false,
            "`git config` write is blocked in protected main repository.".to_string(),
        );
    }
    (true, String::new())
}

fn check_git_main_mutation(subcmd: &str, rest: &[String], main_branch: &str) -> (bool, String) {
    if subcmd.is_empty() {
        return (true, String::new());
    }

    if GIT_ALWAYS_BLOCKED_SUBCMDS.contains(&subcmd) {
        return (
            false,
            format!("`git {subcmd}` is blocked in protected main repository."),
        );
    }

    if subcmd == "config" {
        return check_git_config_mutation(rest);
    }

    if subcmd == "worktree" {
        // Block `git worktree remove --force` / `-f` (never bypass dirty/ignored checks)
        let mut sub_idx = None;
        for (i, arg) in rest.iter().enumerate() {
            if !arg.starts_with('-') {
                sub_idx = Some(i);
                break;
            }
        }
        if let Some(si) = sub_idx
            && rest[si] == "remove"
        {
            for arg in &rest[si + 1..] {
                if arg == "--" {
                    break;
                }
                if arg == "--force"
                    || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('f'))
                {
                    return (
                        false,
                        "Blocked `git worktree remove --force` in protected main repository; remove without `--force`."
                            .to_string(),
                    );
                }
            }
        }
        return (true, String::new());
    }

    if subcmd == "pull" {
        let mut has_ff_only = false;
        for arg in rest {
            if arg == "--ff-only" {
                has_ff_only = true;
            } else if GIT_PULL_FORBIDDEN_FLAGS.contains(&arg.as_str())
                || (arg.starts_with("--rebase=") && !arg.eq_ignore_ascii_case("--rebase=false"))
                || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('r'))
            {
                return (
                    false,
                    format!(
                        "`git pull {arg}` is blocked in protected main repository; use `git pull --ff-only`."
                    ),
                );
            }
        }
        if has_ff_only {
            return (true, String::new());
        }
        return (
            false,
            "Use `git pull --ff-only` in protected main repository (non-ff pull is blocked)."
                .to_string(),
        );
    }

    if subcmd == "branch" {
        let mut has_delete = false;
        let mut has_list = false;
        let mut positionals: Vec<&str> = Vec::new();
        let mut skip_next = false;
        let mut end_opts = false;

        for arg in rest {
            if skip_next {
                skip_next = false;
                continue;
            }
            if end_opts {
                positionals.push(arg);
                continue;
            }
            if arg == "--" {
                end_opts = true;
                continue;
            }
            if matches!(arg.as_str(), "-d" | "-D" | "--delete") {
                has_delete = true;
                continue;
            }
            if matches!(
                arg.as_str(),
                "-l" | "--list" | "-a" | "--all" | "-r" | "--remotes" | "--show-current"
            ) {
                has_list = true;
                continue;
            }
            if is_combined_branch_list_short(arg) {
                if arg.contains(['a', 'r', 'l']) {
                    has_list = true;
                }
                continue;
            }
            if GIT_BRANCH_LIST_FLAGS.contains(&arg.as_str())
                || GIT_BRANCH_LIST_PREFIXES.iter().any(|p| arg.starts_with(p))
            {
                if GIT_BRANCH_LIST_VALUE_FLAGS.contains(&arg.as_str()) {
                    skip_next = true;
                }
                continue;
            }
            if arg.starts_with('-') {
                return (
                    false,
                    format!("`git branch {arg}` is blocked in protected main repository."),
                );
            }
            positionals.push(arg);
        }

        if has_delete {
            if positionals.is_empty() {
                return (
                    false,
                    "`git branch -d/-D` requires a branch name.".to_string(),
                );
            }
            let mut protected_set: HashSet<String> = PROTECTED_BRANCH_NAMES
                .iter()
                .map(|b| normalize_branch_ref(b))
                .collect();
            if !main_branch.is_empty() {
                protected_set.insert(normalize_branch_ref(main_branch));
            }
            for b in positionals {
                if protected_set.contains(&normalize_branch_ref(b)) {
                    return (
                        false,
                        format!("Deleting protected branch `{b}` is blocked."),
                    );
                }
            }
            return (true, String::new());
        }

        if !positionals.is_empty() && !has_list {
            return (
                false,
                "Creating a branch in protected main repository is blocked; use `agy-wt enter <branch>`."
                    .to_string(),
            );
        }
        return (true, String::new());
    }

    if subcmd == "push" {
        let mut protected_set: HashSet<String> = PROTECTED_BRANCH_NAMES
            .iter()
            .map(|b| normalize_branch_ref(b))
            .collect();
        if !main_branch.is_empty() {
            protected_set.insert(normalize_branch_ref(main_branch));
        }

        let mut has_delete = false;
        let mut positionals: Vec<&str> = Vec::new();
        let mut skip_next = false;
        let mut end_opts = false;

        for arg in rest {
            if skip_next {
                skip_next = false;
                continue;
            }
            if end_opts {
                positionals.push(arg);
                continue;
            }
            if arg == "--" {
                end_opts = true;
                continue;
            }
            if matches!(
                arg.as_str(),
                "--tags" | "--follow-tags" | "--all" | "--branches" | "--mirror" | "--prune"
            ) {
                return (
                    false,
                    format!(
                        "`git push {arg}` from protected main repository is blocked; push from the linked worktree."
                    ),
                );
            }
            if matches!(arg.as_str(), "--delete" | "-d") {
                has_delete = true;
                continue;
            }
            if GIT_PUSH_VALUE_FLAGS.contains(&arg.as_str()) {
                skip_next = true;
                continue;
            }
            if arg.starts_with('-') {
                continue;
            }
            positionals.push(arg);
        }

        if has_delete {
            let branches: &[&str] = if positionals.len() >= 2 {
                &positionals[1..]
            } else {
                &positionals
            };
            if !branches.is_empty()
                && branches
                    .iter()
                    .all(|b| !protected_set.contains(&normalize_branch_ref(b)))
            {
                return (true, String::new());
            }
            return (
                false,
                "Deleting a protected remote branch is blocked.".to_string(),
            );
        }

        if positionals.len() >= 2
            && positionals[1..].iter().all(|refspec| {
                refspec.strip_prefix(':').is_some_and(|r| {
                    !r.is_empty() && !protected_set.contains(&normalize_branch_ref(r))
                })
            })
        {
            return (true, String::new());
        }

        return (
            false,
            "`git push` from protected main repository is blocked; push from the linked worktree."
                .to_string(),
        );
    }

    (true, String::new())
}

fn effective_make_dir(tokens: &[String], seg_cwd: &Path) -> PathBuf {
    let mut eff = seg_cwd.to_path_buf();
    let mut idx = 1usize;
    let n = tokens.len();
    while idx < n {
        let tok = &tokens[idx];
        if matches!(tok.as_str(), "-C" | "--directory") && idx + 1 < n {
            if let Ok(p) = resolve_path_safe(&tokens[idx + 1], Some(&eff)) {
                eff = p;
            }
            idx += 2;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("-C")
            && !rest.is_empty()
        {
            if let Ok(p) = resolve_path_safe(rest, Some(&eff)) {
                eff = p;
            }
            idx += 1;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("--directory=") {
            if let Ok(p) = resolve_path_safe(rest, Some(&eff)) {
                eff = p;
            }
            idx += 1;
            continue;
        }
        idx += 1;
    }
    eff
}

fn is_install_make_target(tok: &str) -> bool {
    tok == "install" || tok.starts_with("install-") || tok.starts_with("install_")
}

fn is_make_install_tokens(tokens: &[String]) -> bool {
    let mut idx = 1usize;
    let n = tokens.len();
    while idx < n {
        let tok = &tokens[idx];
        if tok == "--" {
            idx += 1;
            break;
        }
        if matches!(
            tok.as_str(),
            "-C" | "--directory" | "-f" | "--file" | "--makefile" | "-I" | "-o" | "-W"
        ) {
            idx += 2;
            continue;
        }
        if matches!(tok.as_str(), "-j" | "--jobs" | "-l" | "--load-average") {
            if idx + 1 < n && is_num_arg(&tokens[idx + 1]) {
                idx += 2;
            } else {
                idx += 1;
            }
            continue;
        }
        if tok.starts_with('-') {
            idx += 1;
            continue;
        }
        if tok.contains('=') && !tok.starts_with('=') {
            idx += 1;
            continue;
        }
        if is_install_make_target(tok) {
            return true;
        }
        idx += 1;
    }
    while idx < n {
        if is_install_make_target(&tokens[idx]) {
            return true;
        }
        idx += 1;
    }
    false
}

fn extract_shell_c_script(tokens: &[String]) -> Option<&str> {
    let mut idx = 1usize;
    let n = tokens.len();
    let mut saw_c = false;
    while idx < n {
        let tok = &tokens[idx];
        if tok == "--" {
            return if saw_c {
                tokens.get(idx + 1).map(String::as_str)
            } else {
                None
            };
        }
        if matches!(tok.as_str(), "-o" | "+o" | "--rcfile" | "--init-file") {
            idx += 2;
            continue;
        }
        if tok.starts_with('-') && !tok.starts_with("--") {
            if tok[1..].contains('c') {
                saw_c = true;
            }
            idx += 1;
            continue;
        }
        if tok.starts_with("--") || (tok.starts_with('+') && tok.len() >= 2) {
            idx += 1;
            continue;
        }
        return if saw_c { Some(tok.as_str()) } else { None };
    }
    None
}

fn has_glob_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

fn path_components_case_key(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| case_key_str(&c.as_os_str().to_string_lossy()))
        .collect()
}

/// Component-wise glob check: returns true if glob-pattern path `target` can expand to
/// `prot`, an ancestor of `prot` (deleting the parent deletes `prot`), or a child inside `prot`.
/// Never lets `*` cross `/` so `rm -rf /tmp/unrelated*` and `rm -rf *.tmp` stay unaffected.
fn glob_target_matches_protected(target: &Path, prot: &Path) -> bool {
    let t_comps = path_components_case_key(target);
    let p_comps = path_components_case_key(prot);
    if t_comps.is_empty() || p_comps.is_empty() {
        return false;
    }
    let min_len = t_comps.len().min(p_comps.len());
    for k in 0..min_len {
        if !glob_match(&p_comps[k], &t_comps[k]) {
            return false;
        }
    }
    true
}

fn resolve_protected_paths(repo_cfg: &Value, main_root: &Path) -> Vec<PathBuf> {
    let Some(arr) = repo_cfg.get("protected_paths").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if let Some(s) = item.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty()
                && !trimmed.contains('\0')
                && let Ok(p) = resolve_path_safe(trimmed, Some(main_root))
            {
                out.push(p);
            }
        }
    }
    out
}

fn check_protected_path_deletion(
    cmd0: &str,
    tokens: &[String],
    seg_cwd: &Path,
    cfg: &Value,
) -> (bool, String) {
    if !DELETE_CMDS.contains(&cmd0) {
        return (true, String::new());
    }

    let mut targets: Vec<(PathBuf, bool)> = Vec::new();
    let mut end_opts = false;
    for arg in &tokens[1..] {
        if !end_opts && arg == "--" {
            end_opts = true;
            continue;
        }
        if !end_opts && arg.starts_with('-') {
            continue;
        }
        if arg.is_empty() || arg.contains('\0') || arg.starts_with('$') {
            continue;
        }
        if let Ok(p) = resolve_path_safe(arg, Some(seg_cwd)) {
            targets.push((p, has_glob_meta(arg)));
        }
    }
    if targets.is_empty() {
        return (true, String::new());
    }

    let mut candidate_mains: Vec<PathBuf> = Vec::new();
    let mut seen_mains: HashSet<String> = HashSet::new();
    for p in std::iter::once(seg_cwd).chain(targets.iter().map(|(p, _)| p.as_path())) {
        if let Some(info) = find_git_repo_info(p) {
            let k = case_key(&info.main_root);
            if seen_mains.insert(k) {
                candidate_mains.push(info.main_root);
            }
        }
    }

    let mut protected_entries: Vec<(PathBuf, String)> = Vec::new();
    for m in &candidate_mains {
        let rcfg = resolve_repo_config(cfg, m);
        let gcfg = rcfg.get("guard").and_then(Value::as_object);
        let enabled = gcfg
            .and_then(|g| g.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let mode = gcfg
            .and_then(|g| g.get("mode"))
            .and_then(Value::as_str)
            .unwrap_or("active-and-strict")
            .trim()
            .to_ascii_lowercase();
        if !enabled || mode == "off" {
            continue;
        }
        let scope = m
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| m.display().to_string());
        for pp in resolve_protected_paths(&rcfg, m) {
            protected_entries.push((pp, scope.clone()));
        }
    }

    let g_guard = cfg.get("guard").cloned().unwrap_or(Value::Null);
    let g_enabled = g_guard
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let g_mode = g_guard
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("active-and-strict")
        .trim()
        .to_ascii_lowercase();
    let global_rel_protected: Vec<String> = if g_enabled && g_mode != "off" {
        cfg.get("protected_paths")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && !s.contains('\0'))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    for trimmed in &global_rel_protected {
        if (trimmed.starts_with('~') || trimmed.starts_with('/'))
            && let Ok(p) = resolve_path_safe(trimmed, None)
        {
            protected_entries.push((p, "global".to_string()));
        }
    }

    // Resolve path-keyed strict_main_repos against global relative protected_paths
    if g_enabled
        && g_mode != "off"
        && let Some(strict_arr) = cfg.get("strict_main_repos").and_then(Value::as_array)
    {
        for entry in strict_arr {
            let Some(raw_repo) = entry.as_str().map(str::trim) else {
                continue;
            };
            if (raw_repo.starts_with('~') || raw_repo.starts_with('/'))
                && let Ok(repo_base) = resolve_path_safe(raw_repo, None)
            {
                for trimmed in &global_rel_protected {
                    if !trimmed.starts_with('~')
                        && !trimmed.starts_with('/')
                        && let Ok(p) = resolve_path_safe(trimmed, Some(&repo_base))
                    {
                        protected_entries.push((p, raw_repo.to_string()));
                    }
                }
            }
        }
    }

    if let Some(repos_map) = cfg.get("repos").and_then(Value::as_object) {
        for (repo_key, rval) in repos_map {
            let Some(robj) = rval.as_object() else {
                continue;
            };
            let eff_g = effective_guard_for_override(&g_guard, robj);
            let en = eff_g
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let md = eff_g
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("active-and-strict")
                .trim()
                .to_ascii_lowercase();
            if !en || md == "off" {
                continue;
            }
            let repo_base = if repo_key.starts_with('~') || repo_key.starts_with('/') {
                resolve_path_safe(repo_key, None).ok()
            } else {
                None
            };
            if let Some(arr) = robj.get("protected_paths").and_then(Value::as_array) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        let trimmed = s.trim();
                        if trimmed.is_empty() || trimmed.contains('\0') {
                            continue;
                        }
                        if trimmed.starts_with('~') || trimmed.starts_with('/') {
                            if let Ok(p) = resolve_path_safe(trimmed, None) {
                                protected_entries.push((p, repo_key.clone()));
                            }
                        } else if let Some(ref base) = repo_base
                            && let Ok(p) = resolve_path_safe(trimmed, Some(base))
                        {
                            protected_entries.push((p, repo_key.clone()));
                        }
                    }
                }
            }
            if let Some(ref base) = repo_base {
                for trimmed in &global_rel_protected {
                    if !trimmed.starts_with('~')
                        && !trimmed.starts_with('/')
                        && let Ok(p) = resolve_path_safe(trimmed, Some(base))
                    {
                        protected_entries.push((p, repo_key.clone()));
                    }
                }
            }
        }
    }

    for (target, is_glob) in &targets {
        for (prot, scope) in &protected_entries {
            let matched = if *is_glob {
                glob_target_matches_protected(target, prot)
            } else {
                is_path_within(target, prot) || is_path_within(prot, target)
            };
            if matched {
                return (
                    false,
                    format!(
                        "Blocked `{cmd0}` on protected path '{}' (protected by '{}' in {scope} config).",
                        target.display(),
                        prot.display()
                    ),
                );
            }
        }
    }

    (true, String::new())
}

fn first_nonempty_str<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|k| {
            map.get(*k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
}

fn check_run_command(
    cmd_line: &str,
    cwd: &Path,
    cfg: &Value,
    active_wt: Option<&Map<String, Value>>,
    inherited_env: &HashMap<String, String>,
    depth: usize,
) -> (bool, String) {
    if cmd_line.trim().is_empty() {
        return (true, String::new());
    }
    if depth > MAX_SHELL_C_DEPTH {
        return (
            false,
            "Blocked deeply nested shell invocation (recursion limit exceeded).".to_string(),
        );
    }

    let parsed_segments = parse_shell_segments(cmd_line);
    let mut seg_cwd = cwd.to_path_buf();
    let mut prev_cwd = cwd.to_path_buf();
    let mut dir_stack: Vec<PathBuf> = Vec::new();
    let mut cwd_stack: Vec<(PathBuf, PathBuf, Vec<PathBuf>)> = Vec::new();
    let mut session_env = inherited_env.clone();
    let mut prev_pipe_tokens: Option<Vec<String>> = None;

    for seg in parsed_segments {
        for _ in 0..seg.opens {
            cwd_stack.push((seg_cwd.clone(), prev_cwd.clone(), dir_stack.clone()));
        }

        if !seg.text.is_empty() || !seg.substitutions.is_empty() {
            let (clean_seg, redir_targets) = strip_redirections_for_tokens(&seg.text);
            let raw_tokens = tokenize_segment(&clean_seg);
            let (tokens, seg_env, eff_seg_cwd) = if raw_tokens.is_empty() {
                (Vec::new(), session_env.clone(), seg_cwd.clone())
            } else {
                unwrap_tokens(&raw_tokens, &seg_cwd, &session_env)
            };

            // 0a. Recursively inspect extracted command/process substitutions & unquoted heredoc expansions
            for sub in &seg.substitutions {
                let (ok_sub, err_sub) =
                    check_run_command(sub, &eff_seg_cwd, cfg, active_wt, &seg_env, depth + 1);
                if !ok_sub {
                    return (false, err_sub);
                }
            }

            // 0b. Check redirection targets against unified main-repo write policy
            for target_raw in redir_targets {
                if target_raw == "/dev/null" || target_raw.starts_with('$') {
                    continue;
                }
                if target_raw.contains('\0') {
                    return (
                        false,
                        "Blocked shell redirection with NUL byte in path.".to_string(),
                    );
                }
                if let Ok(target_path) = resolve_path_safe(&target_raw, Some(&eff_seg_cwd))
                    && let Some(repo) = find_git_repo_info(&target_path)
                    && !repo.is_linked
                {
                    let (ok_w, err_w) =
                        check_main_path_write(&target_path, &repo.main_root, cfg, active_wt, true);
                    if !ok_w {
                        return (false, err_w);
                    }
                }
            }

            if !tokens.is_empty() {
                let cmd0 = basename_str(&tokens[0]);

                if cmd0 == "cd" {
                    if !seg.in_pipe {
                        let mut cd_args: Vec<&str> = Vec::new();
                        let mut end_opts = false;
                        for a in &tokens[1..] {
                            if !end_opts && a == "--" {
                                end_opts = true;
                                continue;
                            }
                            if !end_opts && matches!(a.as_str(), "-L" | "-P" | "-e") {
                                continue;
                            }
                            cd_args.push(a);
                        }
                        if cd_args.is_empty() {
                            prev_cwd = seg_cwd.clone();
                            seg_cwd = resolve_path_safe(&home_dir().to_string_lossy(), None)
                                .unwrap_or_else(|_| home_dir());
                        } else if cd_args[0] == "-" || cd_args[0] == "~-" {
                            std::mem::swap(&mut seg_cwd, &mut prev_cwd);
                        } else if cd_args[0].starts_with('$') {
                            prev_cwd = seg_cwd.clone();
                            seg_cwd = cwd.to_path_buf();
                        } else if let Ok(next_dir) = resolve_path_safe(cd_args[0], Some(&seg_cwd)) {
                            prev_cwd = seg_cwd;
                            seg_cwd = next_dir;
                        }
                    }
                } else if cmd0 == "pushd" {
                    if !seg.in_pipe {
                        let mut push_args: Vec<&str> = Vec::new();
                        let mut end_opts = false;
                        for a in &tokens[1..] {
                            if !end_opts && a == "--" {
                                end_opts = true;
                                continue;
                            }
                            if !end_opts && a == "-n" {
                                continue;
                            }
                            push_args.push(a);
                        }
                        if push_args.is_empty() {
                            if let Some(top) = dir_stack.last_mut() {
                                prev_cwd = seg_cwd.clone();
                                std::mem::swap(&mut seg_cwd, top);
                            }
                        } else if push_args[0] == "-" || push_args[0] == "~-" {
                            dir_stack.push(seg_cwd.clone());
                            std::mem::swap(&mut seg_cwd, &mut prev_cwd);
                        } else if !push_args[0].starts_with('$')
                            && let Ok(next_dir) = resolve_path_safe(push_args[0], Some(&seg_cwd))
                        {
                            dir_stack.push(seg_cwd.clone());
                            prev_cwd = seg_cwd;
                            seg_cwd = next_dir;
                        }
                    }
                } else if cmd0 == "popd" {
                    if !seg.in_pipe
                        && let Some(top) = dir_stack.pop()
                    {
                        prev_cwd = seg_cwd;
                        seg_cwd = top;
                    }
                } else if cmd0 == "export" {
                    if !seg.in_pipe {
                        for tok in &tokens[1..] {
                            if tok.starts_with('-') {
                                continue;
                            }
                            if let Some((k, v)) = tok.split_once('=')
                                && !k.is_empty()
                            {
                                session_env.insert(k.to_string(), v.to_string());
                            }
                        }
                    }
                } else if cmd0 == "eval" {
                    let mut eval_args = &tokens[1..];
                    if eval_args.first().map(String::as_str) == Some("--") {
                        eval_args = &eval_args[1..];
                    }
                    if !eval_args.is_empty() {
                        let eval_script = eval_args.join(" ");
                        let (ok_eval, err_eval) = check_run_command(
                            &eval_script,
                            &eff_seg_cwd,
                            cfg,
                            active_wt,
                            &seg_env,
                            depth + 1,
                        );
                        if !ok_eval {
                            return (false, err_eval);
                        }
                    }
                } else if cmd0 == "agy-wt" {
                    // Explicit worktree lifecycle tool
                } else {
                    // Recursively inspect `sh -c '...'` / `zsh -c '...'` or `echo/printf ... | sh`
                    let shell_c_script = if SHELL_BINS.contains(&cmd0) {
                        extract_shell_c_script(&tokens)
                    } else {
                        None
                    };
                    if let Some(sub_script) = shell_c_script {
                        let (ok_sub, err_sub) = check_run_command(
                            sub_script,
                            &eff_seg_cwd,
                            cfg,
                            active_wt,
                            &seg_env,
                            depth + 1,
                        );
                        if !ok_sub {
                            return (false, err_sub);
                        }
                    } else if seg.in_pipe
                        && SHELL_BINS.contains(&cmd0)
                        && let Some(ref prev_toks) = prev_pipe_tokens
                        && let Some(piped_script) = extract_piped_shell_literal(prev_toks)
                    {
                        let (ok_pipe, err_pipe) = check_run_command(
                            &piped_script,
                            &eff_seg_cwd,
                            cfg,
                            active_wt,
                            &seg_env,
                            depth + 1,
                        );
                        if !ok_pipe {
                            return (false, err_pipe);
                        }
                    }

                    // 1. Protect configured protected_paths from rm/rmdir/unlink
                    let (ok_del, err_del) =
                        check_protected_path_deletion(cmd0, &tokens, &eff_seg_cwd, cfg);
                    if !ok_del {
                        return (false, err_del);
                    }

                    // 2. Block install commands inside linked worktrees
                    let eff_dir = if MAKE_BINS.contains(&cmd0) {
                        effective_make_dir(&tokens, &eff_seg_cwd)
                    } else {
                        eff_seg_cwd.clone()
                    };
                    if let Some(eff_repo) = find_git_repo_info(&eff_dir)
                        && eff_repo.is_linked
                    {
                        let repo_cfg = resolve_repo_config(cfg, &eff_repo.main_root);
                        let guard_cfg = repo_cfg.get("guard").and_then(Value::as_object);
                        let guard_active = guard_cfg
                            .and_then(|g| g.get("enabled"))
                            .and_then(Value::as_bool)
                            .unwrap_or(true)
                            && !guard_cfg
                                .and_then(|g| g.get("mode"))
                                .and_then(Value::as_str)
                                .unwrap_or("active-and-strict")
                                .trim()
                                .eq_ignore_ascii_case("off");
                        let block_install = guard_cfg
                            .and_then(|g| g.get("block_install_in_worktree"))
                            .and_then(Value::as_bool)
                            .unwrap_or(true);

                        if guard_active && block_install {
                            if MAKE_BINS.contains(&cmd0) && is_make_install_tokens(&tokens) {
                                return (
                                    false,
                                    format!(
                                        "Blocked `{cmd0} install` inside linked worktree '{}'. \
                                         Installing from a worktree leaves broken symlinks after worktree removal. \
                                         Run install in main repo '{}' after merge.",
                                        eff_repo.root.display(),
                                        eff_repo.main_root.display()
                                    ),
                                );
                            }
                            if !DATA_ONLY_CMDS.contains(&cmd0)
                                && shell_c_script.is_none()
                                && let Some(patterns) = guard_cfg
                                    .and_then(|g| g.get("install_command_patterns"))
                                    .and_then(Value::as_array)
                            {
                                for pat_val in patterns {
                                    let Some(pat) = pat_val.as_str() else {
                                        continue;
                                    };
                                    if pat.is_empty() || pat == DEFAULT_MAKE_INSTALL_PATTERN {
                                        continue;
                                    }
                                    match Regex::new(pat) {
                                        Ok(re) => {
                                            if re.is_match(&clean_seg) {
                                                return (
                                                    false,
                                                    format!(
                                                        "Blocked install command inside linked worktree '{}'. \
                                                         Installing from a worktree leaves broken symlinks after worktree removal. \
                                                         Run install in main repo '{}' after merge.",
                                                        eff_repo.root.display(),
                                                        eff_repo.main_root.display()
                                                    ),
                                                );
                                            }
                                        }
                                        Err(exc) => {
                                            eprintln!(
                                                "Warning: invalid guard.install_command_patterns regex {pat:?}: {exc}"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // 3. Block Git hook bypasses (`--no-verify`, `-n`, `-c core.hooksPath=`) across all repos
                    //    and block mutating git commands in protected main repositories.
                    for git_tokens in normalize_git_token_views(cmd0, &tokens)
                        .into_iter()
                        .flatten()
                    {
                        let inv = parse_git_invocation(&git_tokens, &eff_seg_cwd, &seg_env);
                        let primary_repo = match inv.explicit_gd {
                            Some(ref gd) => inspect_git_dir_directly(gd)
                                .or_else(|| find_git_repo_info(&inv.eff_dir)),
                            None => find_git_repo_info(&inv.eff_dir),
                        };
                        let wt_repo = inv
                            .explicit_wt
                            .as_ref()
                            .and_then(|wt| find_git_repo_info(wt));

                        let global_guard = cfg.get("guard").and_then(Value::as_object);
                        let no_verify_enabled = match primary_repo.as_ref() {
                            Some(gr) => {
                                let repo_cfg = resolve_repo_config(cfg, &gr.main_root);
                                let rg = repo_cfg.get("guard").and_then(Value::as_object);
                                rg.and_then(|g| g.get("enabled"))
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true)
                                    && !rg
                                        .and_then(|g| g.get("mode"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("active-and-strict")
                                        .trim()
                                        .eq_ignore_ascii_case("off")
                                    && rg
                                        .and_then(|g| g.get("block_no_verify"))
                                        .and_then(Value::as_bool)
                                        .unwrap_or(true)
                            }
                            None => {
                                global_guard
                                    .and_then(|g| g.get("enabled"))
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true)
                                    && !global_guard
                                        .and_then(|g| g.get("mode"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("active-and-strict")
                                        .trim()
                                        .eq_ignore_ascii_case("off")
                                    && global_guard
                                        .and_then(|g| g.get("block_no_verify"))
                                        .and_then(Value::as_bool)
                                        .unwrap_or(true)
                            }
                        };
                        if no_verify_enabled {
                            let (ok_nv, err_nv) = check_git_no_verify(&git_tokens, &seg_env);
                            if !ok_nv {
                                return (false, err_nv);
                            }
                        }

                        for gr in [primary_repo, wt_repo].into_iter().flatten() {
                            if gr.is_linked {
                                continue;
                            }
                            let main_root = &gr.main_root;
                            let repo_cfg = resolve_repo_config(cfg, main_root);
                            let (protected, is_active_main, _) =
                                is_main_protected(main_root, cfg, &repo_cfg, active_wt);
                            if !protected {
                                continue;
                            }
                            let (ok, err) = if inv.has_alias_override {
                                (
                                    false,
                                    "Blocked `git -c alias.*` in protected main repository."
                                        .to_string(),
                                )
                            } else {
                                check_git_main_mutation(&inv.subcmd, &inv.rest, &gr.branch)
                            };
                            if !ok {
                                if is_active_main && let Some(st) = active_wt {
                                    let wt_path = st
                                        .get("worktree_path")
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    return (
                                        false,
                                        format!(
                                            "{err} Run in active worktree instead: `git -C '{wt_path}' ...`"
                                        ),
                                    );
                                }
                                return (
                                    false,
                                    format!(
                                        "{err} Run `agy-wt enter <branch>` and execute git changes in the worktree."
                                    ),
                                );
                            }
                        }
                    }
                }
            }
            prev_pipe_tokens = if seg.in_pipe { Some(tokens) } else { None };
        } else {
            prev_pipe_tokens = None;
        }

        for _ in 0..seg.closes {
            if let Some((saved_cur, saved_prev, saved_stack)) = cwd_stack.pop() {
                seg_cwd = saved_cur;
                prev_cwd = saved_prev;
                dir_stack = saved_stack;
            }
        }
    }

    (true, String::new())
}

fn maybe_record_agy_wt_session_hint(payload: &Map<String, Value>, cmd_line: &str, cwd: &Path) {
    if !cmd_line.contains("agy-wt") {
        return;
    }

    let brain_dir = brain_dir_from_hook_payload(payload, None);
    let cid = ["conversationId", "session_id", "conversation_id"]
        .into_iter()
        .find_map(|k| {
            payload
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    if brain_dir.is_none() && !is_safe_session_id(cid) {
        return;
    }

    let mut seg_cwd = cwd.to_path_buf();
    let mut prev_cwd = cwd.to_path_buf();
    let mut dir_stack: Vec<PathBuf> = Vec::new();
    let mut cwd_stack: Vec<(PathBuf, PathBuf, Vec<PathBuf>)> = Vec::new();
    let mut target_dirs: Vec<PathBuf> = Vec::new();
    let empty_env = HashMap::new();

    for seg in parse_shell_segments(cmd_line) {
        for _ in 0..seg.opens {
            cwd_stack.push((seg_cwd.clone(), prev_cwd.clone(), dir_stack.clone()));
        }
        if !seg.text.is_empty() {
            let (clean_seg, _) = strip_redirections_for_tokens(&seg.text);
            let raw_tokens = tokenize_segment(&clean_seg);
            let (tokens, _, eff_seg_cwd) = if raw_tokens.is_empty() {
                (Vec::new(), HashMap::new(), seg_cwd.clone())
            } else {
                unwrap_tokens(&raw_tokens, &seg_cwd, &empty_env)
            };
            if !tokens.is_empty() {
                let cmd0 = basename_str(&tokens[0]);
                if cmd0 == "cd" && !seg.in_pipe {
                    let cd_args: Vec<&str> = tokens[1..]
                        .iter()
                        .map(String::as_str)
                        .filter(|a| !matches!(*a, "-L" | "-P" | "-e" | "--"))
                        .collect();
                    if cd_args.is_empty() {
                        prev_cwd = seg_cwd.clone();
                        seg_cwd = resolve_path_safe(&home_dir().to_string_lossy(), None)
                            .unwrap_or_else(|_| home_dir());
                    } else if cd_args[0] == "-" || cd_args[0] == "~-" {
                        std::mem::swap(&mut seg_cwd, &mut prev_cwd);
                    } else if !cd_args[0].starts_with('$')
                        && let Ok(next_dir) = resolve_path_safe(cd_args[0], Some(&seg_cwd))
                    {
                        prev_cwd = seg_cwd;
                        seg_cwd = next_dir;
                    }
                } else if cmd0 == "pushd" && !seg.in_pipe {
                    let push_args: Vec<&str> = tokens[1..]
                        .iter()
                        .map(String::as_str)
                        .filter(|a| !matches!(*a, "-n" | "--"))
                        .collect();
                    if push_args.is_empty() {
                        if let Some(top) = dir_stack.last_mut() {
                            prev_cwd = seg_cwd.clone();
                            std::mem::swap(&mut seg_cwd, top);
                        }
                    } else if !push_args[0].starts_with('$')
                        && let Ok(next_dir) = resolve_path_safe(push_args[0], Some(&seg_cwd))
                    {
                        dir_stack.push(seg_cwd.clone());
                        prev_cwd = seg_cwd;
                        seg_cwd = next_dir;
                    }
                } else if cmd0 == "popd" && !seg.in_pipe {
                    if let Some(top) = dir_stack.pop() {
                        prev_cwd = seg_cwd;
                        seg_cwd = top;
                    }
                } else {
                    let is_agy_wt = cmd0 == "agy-wt"
                        || (cmd0.starts_with("python")
                            && tokens.len() >= 2
                            && basename_str(&tokens[1]) == "agy-wt");
                    if is_agy_wt {
                        let mut target_dir = eff_seg_cwd.clone();
                        for (idx, tok) in tokens.iter().enumerate() {
                            if tok == "--repo" && idx + 1 < tokens.len() {
                                if let Ok(p) =
                                    resolve_path_safe(&tokens[idx + 1], Some(&eff_seg_cwd))
                                {
                                    target_dir = p;
                                }
                                break;
                            }
                            if let Some(val) = tok.strip_prefix("--repo=") {
                                if let Ok(p) = resolve_path_safe(val, Some(&eff_seg_cwd)) {
                                    target_dir = p;
                                }
                                break;
                            }
                        }
                        target_dirs.push(target_dir);
                    }
                }
            }
        }
        for _ in 0..seg.closes {
            if let Some((saved_cur, saved_prev, saved_stack)) = cwd_stack.pop() {
                seg_cwd = saved_cur;
                prev_cwd = saved_prev;
                dir_stack = saved_stack;
            }
        }
    }

    let tp = first_nonempty_str(payload, &["transcriptPath", "transcript_path"]);

    for tdir in target_dirs {
        let Some(repo) = find_git_repo_info(&tdir) else {
            continue;
        };
        let mut hint = Map::new();
        hint.insert(
            "conversation_id".to_string(),
            Value::String(cid.to_string()),
        );
        hint.insert(
            "brain_dir".to_string(),
            Value::String(
                brain_dir
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            ),
        );
        hint.insert("transcript_path".to_string(), Value::String(tp.to_string()));
        hint.insert("cwd".to_string(), Value::String(tdir.display().to_string()));
        write_session_hint(&repo.main_root, hint);
    }
}

/// Core testable entrypoint returning `(allowed, reason)`.
pub fn evaluate_payload(
    payload: &Map<String, Value>,
    config_path: Option<&Path>,
) -> (bool, String) {
    let tool_call = payload.get("toolCall").and_then(Value::as_object);
    let tool_name = tool_call
        .and_then(|tc| tc.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let args = tool_call
        .and_then(|tc| tc.get("args"))
        .and_then(Value::as_object);

    let raw_cwd: String = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            payload
                .get("workspacePaths")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "/".to_string())
        });

    let cwd = match resolve_path_safe(&raw_cwd, None) {
        Ok(p) => p,
        Err(exc) => {
            if FILE_WRITE_TOOLS.contains(&tool_name) || tool_name == "run_command" {
                return (
                    false,
                    format!("agy-worktree guard invalid cwd ({exc}); blocking mutating tool."),
                );
            }
            return (true, String::new());
        }
    };

    if tool_name == "run_command" {
        let cmd_line = args
            .map(|a| first_nonempty_str(a, &["CommandLine", "command"]))
            .unwrap_or("");
        maybe_record_agy_wt_session_hint(payload, cmd_line, &cwd);
    }

    let (cfg, cfg_err) = load_config_checked(config_path);
    if let Some(err) = cfg_err {
        eprintln!("Error: {err}");
        if FILE_WRITE_TOOLS.contains(&tool_name) || tool_name == "run_command" {
            return (
                false,
                format!(
                    "agy-worktree config error: {err}. Fix config or disable guard before running mutating tools."
                ),
            );
        }
    }

    let guard_cfg = cfg.get("guard").and_then(Value::as_object);
    let has_repo_overrides = cfg
        .get("repos")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty());
    let global_enabled = guard_cfg
        .and_then(|g| g.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let global_off = guard_cfg
        .and_then(|g| g.get("mode"))
        .and_then(Value::as_str)
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("off"));

    if !has_repo_overrides && (!global_enabled || global_off) {
        return (true, String::new());
    }

    let active_wt = active_worktree_for_session(payload);

    if FILE_WRITE_TOOLS.contains(&tool_name) {
        let target_raw = args
            .and_then(|a| {
                FILE_PATH_ARG_KEYS.iter().find_map(|k| {
                    a.get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
            })
            .unwrap_or("");
        return check_file_write(target_raw, &cwd, &cfg, active_wt.as_ref());
    }

    if tool_name == "run_command" {
        let cmd_line = args
            .map(|a| first_nonempty_str(a, &["CommandLine", "command"]))
            .unwrap_or("");
        let empty_env = HashMap::new();
        return check_run_command(cmd_line, &cwd, &cfg, active_wt.as_ref(), &empty_env, 0);
    }

    (true, String::new())
}
