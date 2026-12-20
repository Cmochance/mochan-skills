//! Staged-commit hardcoded secret and `debugger` PreToolUse gate.
//!
//! Reference: affaan-m/ECC@4adeee6 (scripts/hooks/pre-bash-commit-quality.js, MIT)

use std::path::{Path, PathBuf};

pub use crate::diff_scanner::{StagedFinding, is_placeholder_secret, scan_staged_diff_text};
use crate::git_scan::{check_single_commit_invocation, resolve_canonical_git_dir};
use crate::shell::{self, CdTarget, Connector, MAX_SUBST_DEPTH, resolve_rel};

pub const MAX_UNTRACKED_FILES: usize = 200;
pub const MAX_UNTRACKED_FILE_BYTES: u64 = 1024 * 1024;
pub const MAX_UNTRACKED_TOTAL_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CANDIDATE_STATES: usize = 4;

#[derive(Debug, Clone)]
pub(crate) struct PendingAdd {
    pub add_dir: PathBuf,
    pub explicit_git_dir: Option<PathBuf>,
    pub explicit_work_tree: Option<PathBuf>,
    pub add_all: bool,
    pub add_force: bool,
    pub raw_pathspecs: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CommitInvocation {
    pub repo_dir: PathBuf,
    pub explicit_git_dir: Option<PathBuf>,
    pub explicit_work_tree: Option<PathBuf>,
    pub scan_unstaged: bool,
    pub add_all: bool,
    pub add_force: bool,
    pub added_paths: Vec<PathBuf>,
    pub(crate) pending_adds: Vec<PendingAdd>,
    pub(crate) unresolved_dir: bool,
}

const COMMIT_OPTS_WITH_VAL: &[&str] = &[
    "-m",
    "--message",
    "-F",
    "--file",
    "-C",
    "--reuse-message",
    "-c",
    "--reedit-message",
    "-t",
    "--template",
    "--author",
    "--date",
    "--cleanup",
    "--fixup",
    "--squash",
    "--trailer",
    "--pathspec-from-file",
];

pub(crate) fn commit_args_have_dry_run_or_help(rest: &[String]) -> (bool, bool, bool) {
    let mut is_dry_run = false;
    let mut is_help = false;
    let mut has_all_flag = false;
    let mut has_pathspecs = false;
    let mut skip_next = false;
    let mut after_dd = false;

    for arg in rest {
        if skip_next {
            skip_next = false;
            continue;
        }
        if after_dd {
            has_pathspecs = true;
            continue;
        }
        if arg == "--" {
            after_dd = true;
            continue;
        }
        match arg.as_str() {
            "--dry-run" => {
                is_dry_run = true;
                continue;
            }
            "--no-dry-run" => {
                is_dry_run = false;
                continue;
            }
            "-h" | "--help" => {
                is_help = true;
                continue;
            }
            "--all" => {
                has_all_flag = true;
                continue;
            }
            "--pathspec-from-file" => {
                has_pathspecs = true;
                skip_next = true;
                continue;
            }
            _ => {}
        }
        if arg.starts_with("--pathspec-from-file=") {
            has_pathspecs = true;
            continue;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 {
            // Walk short flag cluster until a value-taking flag (`m`,`F`,`C`,`c`,`t`,`u`,`S`).
            let chars: Vec<char> = arg[1..].chars().collect();
            for (k, &ch) in chars.iter().enumerate() {
                if ch == 'a' {
                    has_all_flag = true;
                }
                if matches!(ch, 'm' | 'F' | 'C' | 'c' | 't') {
                    if k + 1 == chars.len() {
                        skip_next = true;
                    }
                    break;
                }
                if matches!(ch, 'u' | 'S') {
                    break;
                }
            }
            continue;
        }
        if COMMIT_OPTS_WITH_VAL.contains(&arg.as_str()) {
            skip_next = true;
            continue;
        }
        if !arg.starts_with('-') {
            has_pathspecs = true;
        }
    }
    (is_dry_run || is_help, has_all_flag, has_pathspecs)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShellNavState {
    cur_dir: PathBuf,
    prev_dir: Option<PathBuf>,
    dir_unknown: bool,
    exported_git_dir: Option<PathBuf>,
    exported_work_tree: Option<PathBuf>,
}

fn push_unique_state(states: &mut Vec<ShellNavState>, st: ShellNavState) {
    if states.len() < MAX_CANDIDATE_STATES && !states.contains(&st) {
        states.push(st);
    }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct GitTargetOverride {
    pub had_abs_dir: bool,
    pub had_abs_git_dir: bool,
    pub had_abs_work_tree: bool,
    pub config_overrides: Vec<(String, String)>,
}

fn push_git_config_override(raw: &str, overrides: &mut GitTargetOverride, is_env: bool) {
    if let Some((k, v)) = raw.split_once('=') {
        let key = k.trim().to_ascii_lowercase();
        if !key.is_empty() {
            let val = if is_env {
                format!("$ENV:{}", v.trim())
            } else {
                v.to_string()
            };
            overrides.config_overrides.push((key, val));
        }
    } else if !is_env {
        let key = raw.trim().to_ascii_lowercase();
        if !key.is_empty() {
            overrides.config_overrides.push((key, "true".to_string()));
        }
    }
}

pub(crate) fn parse_git_global_opts<'a>(
    toks: &'a [String],
    start: usize,
    effective_cwd: &mut PathBuf,
    explicit_gd: &mut Option<PathBuf>,
    explicit_wt: &mut Option<PathBuf>,
    overrides: &mut GitTargetOverride,
) -> (usize, Option<&'a str>) {
    let mut j = start;
    while j < toks.len() {
        let t = toks[j].as_str();
        if t == "-C" && j + 1 < toks.len() {
            if Path::new(&toks[j + 1]).is_absolute() {
                overrides.had_abs_dir = true;
            }
            *effective_cwd = resolve_rel(effective_cwd, &toks[j + 1]);
            j += 2;
        } else if let Some(rest) = t.strip_prefix("-C").filter(|r| !r.is_empty()) {
            if Path::new(rest).is_absolute() {
                overrides.had_abs_dir = true;
            }
            *effective_cwd = resolve_rel(effective_cwd, rest);
            j += 1;
        } else if t == "--git-dir" && j + 1 < toks.len() {
            if Path::new(&toks[j + 1]).is_absolute() {
                overrides.had_abs_git_dir = true;
            }
            *explicit_gd = Some(resolve_rel(effective_cwd, &toks[j + 1]));
            j += 2;
        } else if let Some(rest) = t.strip_prefix("--git-dir=") {
            if Path::new(rest).is_absolute() {
                overrides.had_abs_git_dir = true;
            }
            *explicit_gd = Some(resolve_rel(effective_cwd, rest));
            j += 1;
        } else if t == "--work-tree" && j + 1 < toks.len() {
            if Path::new(&toks[j + 1]).is_absolute() {
                overrides.had_abs_work_tree = true;
            }
            *explicit_wt = Some(resolve_rel(effective_cwd, &toks[j + 1]));
            j += 2;
        } else if let Some(rest) = t.strip_prefix("--work-tree=") {
            if Path::new(rest).is_absolute() {
                overrides.had_abs_work_tree = true;
            }
            *explicit_wt = Some(resolve_rel(effective_cwd, rest));
            j += 1;
        } else if t == "-c" && j + 1 < toks.len() {
            push_git_config_override(&toks[j + 1], overrides, false);
            j += 2;
        } else if let Some(rest) = t.strip_prefix("-c").filter(|r| !r.is_empty()) {
            push_git_config_override(rest, overrides, false);
            j += 1;
        } else if t == "--config-env" && j + 1 < toks.len() {
            push_git_config_override(&toks[j + 1], overrides, true);
            j += 2;
        } else if let Some(rest) = t.strip_prefix("--config-env=") {
            push_git_config_override(rest, overrides, true);
            j += 1;
        } else if matches!(t, "--namespace" | "--attr-source" | "--super-prefix")
            && j + 1 < toks.len()
        {
            j += 2;
        } else if t.starts_with('-') {
            j += 1;
        } else {
            return (j, Some(t));
        }
    }
    (j, None)
}

fn dirs_share_repo_hierarchy(a: &Path, b: &Path) -> bool {
    let ca = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ca == cb || ca.starts_with(&cb) || cb.starts_with(&ca)
}

fn pending_matches_commit(
    pending: &PendingAdd,
    commit_git_dir: Option<&Path>,
    repo_dir: &Path,
    explicit_gd: &Option<PathBuf>,
    explicit_wt: &Option<PathBuf>,
) -> bool {
    if let (Some(p_gd), Some(c_gd)) = (
        resolve_canonical_git_dir(&pending.add_dir, pending.explicit_git_dir.as_deref()),
        commit_git_dir,
    ) {
        return p_gd == c_gd;
    }
    if pending.explicit_git_dir.is_some() || explicit_gd.is_some() {
        let canon = |opt: &Option<PathBuf>| {
            opt.as_ref()
                .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        };
        return canon(&pending.explicit_git_dir) == canon(explicit_gd)
            && canon(&pending.explicit_work_tree) == canon(explicit_wt);
    }
    dirs_share_repo_hierarchy(&pending.add_dir, repo_dir)
}

fn detect_git_commit_invocations_inner(
    cmd: &str,
    initial_states: &[ShellNavState],
    pending_adds: &mut Vec<PendingAdd>,
    out: &mut Vec<CommitInvocation>,
    depth: usize,
) {
    if depth > MAX_SUBST_DEPTH {
        return;
    }

    let mut states: Vec<ShellNavState> = initial_states.to_vec();
    let mut state_stack: Vec<(Vec<ShellNavState>, Option<Vec<ShellNavState>>)> = Vec::new();
    let mut pre_cd_states: Option<Vec<ShellNavState>> = None;

    for seg in shell::split_segments(cmd) {
        match seg.connector {
            Connector::Or => {
                if let Some(prev) = pre_cd_states.clone() {
                    for st in prev {
                        push_unique_state(&mut states, st);
                    }
                }
            }
            Connector::Seq => {
                if let Some(prev) = pre_cd_states.take()
                    && states.iter().any(|s| !s.cur_dir.is_dir())
                {
                    for st in prev {
                        push_unique_state(&mut states, st);
                    }
                }
            }
            Connector::Start | Connector::And | Connector::Pipe => {}
        }

        for _ in 0..seg.opens {
            state_stack.push((states.clone(), pre_cd_states.clone()));
        }

        // Recursively inspect `$(...)`, backticks, and process substitutions in isolated scope.
        for sub in &seg.substitutions {
            let mut sub_pending = pending_adds.clone();
            detect_git_commit_invocations_inner(sub, &states, &mut sub_pending, out, depth + 1);
        }

        let (clean_seg, _) = shell::extract_redirections_and_clean(&seg.text);
        let toks = shell::tokenize_words(&clean_seg);
        let unwrapped = shell::unwrap_command_prefix(&toks);

        if let Some((cmd0_raw, cmd_args)) = unwrapped.words.split_first() {
            let cmd0 = shell::basename(cmd0_raw);
            let is_conditional = matches!(seg.connector, Connector::And | Connector::Or);

            if cmd0 == "export" && !seg.in_pipe {
                let before = states.clone();
                let mut next_states = if is_conditional {
                    before.clone()
                } else {
                    Vec::new()
                };
                for mut st in before {
                    for arg in cmd_args.iter().filter(|a| !a.starts_with('-')) {
                        if let Some((k, v)) = shell::split_env_assignment(arg) {
                            if k == "GIT_DIR" && !v.is_empty() {
                                st.exported_git_dir = Some(resolve_rel(&st.cur_dir, v));
                            } else if k == "GIT_WORK_TREE" && !v.is_empty() {
                                st.exported_work_tree = Some(resolve_rel(&st.cur_dir, v));
                            }
                        }
                    }
                    push_unique_state(&mut next_states, st);
                }
                states = next_states;
            } else if cmd0 == "unset" && !seg.in_pipe {
                for st in &mut states {
                    for arg in cmd_args {
                        if arg == "GIT_DIR" {
                            st.exported_git_dir = None;
                        } else if arg == "GIT_WORK_TREE" {
                            st.exported_work_tree = None;
                        }
                    }
                }
            } else if cmd0 == "cd" && !seg.in_pipe {
                let before = states.clone();
                pre_cd_states = Some(before.clone());
                let mut next_states = if is_conditional {
                    before.clone()
                } else {
                    Vec::new()
                };
                for st in before {
                    let mut updated = st.clone();
                    match shell::parse_cd_target(cmd_args) {
                        CdTarget::Static(dir) => {
                            let is_abs = Path::new(dir).is_absolute();
                            updated.prev_dir = Some(st.cur_dir.clone());
                            updated.cur_dir = resolve_rel(&st.cur_dir, dir);
                            if is_abs {
                                updated.dir_unknown = false;
                            }
                        }
                        CdTarget::Home => {
                            if let Some(home) = std::env::var_os("HOME") {
                                updated.prev_dir = Some(st.cur_dir.clone());
                                updated.cur_dir = PathBuf::from(home);
                                updated.dir_unknown = false;
                            } else {
                                updated.dir_unknown = true;
                            }
                        }
                        CdTarget::Previous => {
                            if let Some(prev) = st.prev_dir.clone() {
                                updated.prev_dir = Some(st.cur_dir.clone());
                                updated.cur_dir = prev;
                            } else {
                                updated.dir_unknown = true;
                            }
                        }
                        CdTarget::Dynamic => {
                            updated.dir_unknown = true;
                        }
                    }
                    push_unique_state(&mut next_states, updated);
                }
                states = next_states;
            } else if cmd0 == "git" {
                for st in &states {
                    let mut git_dir = st.cur_dir.clone();
                    let mut overrides = GitTargetOverride::default();
                    for chdir in &unwrapped.chdirs {
                        if Path::new(chdir).is_absolute() {
                            overrides.had_abs_dir = true;
                        }
                        git_dir = resolve_rel(&git_dir, chdir);
                    }
                    let mut explicit_gd = if unwrapped.clear_env {
                        None
                    } else {
                        st.exported_git_dir.clone()
                    };
                    let mut explicit_wt = if unwrapped.clear_env {
                        None
                    } else {
                        st.exported_work_tree.clone()
                    };
                    for u in &unwrapped.unset_vars {
                        if u == "GIT_DIR" {
                            explicit_gd = None;
                        } else if u == "GIT_WORK_TREE" {
                            explicit_wt = None;
                        }
                    }
                    for (k, v) in &unwrapped.env_vars {
                        if k == "GIT_DIR" && !v.is_empty() {
                            if Path::new(v).is_absolute() {
                                overrides.had_abs_git_dir = true;
                            }
                            explicit_gd = Some(resolve_rel(&git_dir, v));
                        } else if k == "GIT_WORK_TREE" && !v.is_empty() {
                            if Path::new(v).is_absolute() {
                                overrides.had_abs_work_tree = true;
                            }
                            explicit_wt = Some(resolve_rel(&git_dir, v));
                        }
                    }

                    let (j, subcmd) = parse_git_global_opts(
                        &unwrapped.words,
                        1,
                        &mut git_dir,
                        &mut explicit_gd,
                        &mut explicit_wt,
                        &mut overrides,
                    );
                    if subcmd == Some("add") {
                        let (mut after_dd, mut skip_next) = (false, false);
                        let (mut add_all, mut add_force) = (false, false);
                        let mut raw_pathspecs = Vec::new();
                        for arg in &unwrapped.words[j + 1..] {
                            if skip_next {
                                skip_next = false;
                                continue;
                            }
                            if arg.is_empty() {
                                continue;
                            }
                            if !after_dd && arg == "--" {
                                after_dd = true;
                                continue;
                            }
                            if !after_dd && arg == "--pathspec-from-file" {
                                add_all = true;
                                skip_next = true;
                                continue;
                            }
                            if !after_dd && arg.starts_with("--pathspec-from-file=") {
                                add_all = true;
                                continue;
                            }
                            if !after_dd && arg.starts_with('-') {
                                if arg == "--all"
                                    || arg == "--no-ignore-removal"
                                    || (!arg.starts_with("--") && arg[1..].contains('A'))
                                {
                                    add_all = true;
                                }
                                if arg == "--force"
                                    || (!arg.starts_with("--") && arg[1..].contains('f'))
                                {
                                    add_force = true;
                                }
                                continue;
                            }
                            raw_pathspecs.push(arg.clone());
                        }
                        pending_adds.push(PendingAdd {
                            add_dir: git_dir,
                            explicit_git_dir: explicit_gd,
                            explicit_work_tree: explicit_wt,
                            add_all,
                            add_force,
                            raw_pathspecs,
                        });
                    } else if subcmd == Some("commit") {
                        let (is_dry_or_help, has_all_flag, has_pathspecs) =
                            commit_args_have_dry_run_or_help(&unwrapped.words[j + 1..]);
                        if is_dry_or_help {
                            continue;
                        }
                        let mut matched_adds = Vec::new();
                        let mut remaining_adds = Vec::new();
                        let commit_git_dir = if pending_adds.is_empty() {
                            None
                        } else {
                            resolve_canonical_git_dir(&git_dir, explicit_gd.as_deref())
                        };
                        for p in pending_adds.drain(..) {
                            if pending_matches_commit(
                                &p,
                                commit_git_dir.as_deref(),
                                &git_dir,
                                &explicit_gd,
                                &explicit_wt,
                            ) {
                                matched_adds.push(p);
                            } else {
                                remaining_adds.push(p);
                            }
                        }
                        *pending_adds = remaining_adds;

                        let saw_git_add = !matched_adds.is_empty();
                        let add_all = matched_adds.iter().any(|p| p.add_all);
                        let add_force = matched_adds.iter().any(|p| p.add_force);
                        let added_paths: Vec<PathBuf> = matched_adds
                            .iter()
                            .flat_map(|p| {
                                let base = p.explicit_work_tree.as_deref().unwrap_or(&p.add_dir);
                                p.raw_pathspecs
                                    .iter()
                                    .filter(|s| !s.starts_with(':'))
                                    .map(|s| resolve_rel(base, s))
                                    .collect::<Vec<_>>()
                            })
                            .collect();
                        let has_explicit_abs_repo = overrides.had_abs_dir
                            || (overrides.had_abs_git_dir && overrides.had_abs_work_tree);
                        let unresolved_dir = st.dir_unknown && !has_explicit_abs_repo;
                        out.push(CommitInvocation {
                            repo_dir: git_dir,
                            explicit_git_dir: explicit_gd,
                            explicit_work_tree: explicit_wt,
                            scan_unstaged: saw_git_add || has_all_flag || has_pathspecs,
                            add_all,
                            add_force,
                            added_paths,
                            pending_adds: matched_adds,
                            unresolved_dir,
                        });
                    }
                }
            }
        }

        for _ in 0..seg.closes {
            if let Some((saved_states, saved_pre)) = state_stack.pop() {
                states = saved_states;
                pre_cd_states = saved_pre;
            }
        }
    }
}

fn detect_git_commit_invocations(cmd: &str, cwd: &Path) -> Vec<CommitInvocation> {
    let initial = ShellNavState {
        cur_dir: cwd.to_path_buf(),
        prev_dir: None,
        dir_unknown: false,
        exported_git_dir: None,
        exported_work_tree: None,
    };
    let mut pending_adds = Vec::new();
    let mut out = Vec::new();
    detect_git_commit_invocations_inner(cmd, &[initial], &mut pending_adds, &mut out, 0);
    out
}

/// Detect whether a shell command invokes `git ... commit` (excluding true `--dry-run` / `--help`)
/// and return full commit context including preceding `git add` targets and `-a` / pathspecs.
pub fn detect_git_commit_invocation(cmd: &str, cwd: &Path) -> Option<CommitInvocation> {
    detect_git_commit_invocations(cmd, cwd).into_iter().next()
}

pub fn detect_git_commit_repo(cmd: &str, cwd: &Path) -> Option<PathBuf> {
    detect_git_commit_invocation(cmd, cwd).map(|inv| inv.repo_dir)
}

pub fn check_git_commit_command(cmd: &str, cwd: &Path) -> (bool, String) {
    for inv in detect_git_commit_invocations(cmd, cwd) {
        let (ok, reason) = check_single_commit_invocation(&inv);
        if !ok {
            return (false, reason);
        }
    }
    (true, String::new())
}
