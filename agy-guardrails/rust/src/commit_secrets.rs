//! Staged-commit hardcoded secret and `debugger` PreToolUse gate.
//!
//! Reference: affaan-m/ECC@4adeee6 (scripts/hooks/pre-bash-commit-quality.js, MIT)

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[path = "commit_secrets_opts.rs"]
mod opts;

pub use crate::diff_scanner::{StagedFinding, is_placeholder_secret, scan_staged_diff_text};
use crate::git_scan::{check_single_commit_invocation, resolve_canonical_git_dir};
use crate::shell::{
    self, AssignOp, BranchTracker, CdTarget, MAX_SUBST_DEPTH, NavMerge, ShellStateEffect, VarEntry,
    VarMap, merge_var_maps, resolve_rel,
};
pub(crate) use opts::{
    GitTargetOverride, PendingAdd, commit_args_have_dry_run_or_help, parse_git_global_opts_resolved,
};

pub const MAX_UNTRACKED_FILES: usize = 200;
pub const MAX_UNTRACKED_FILE_BYTES: u64 = 1024 * 1024;
pub const MAX_UNTRACKED_TOTAL_BYTES: u64 = 8 * 1024 * 1024;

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

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShellNavKey {
    cur_dir: PathBuf,
    prev_dir: Option<PathBuf>,
    dir_unknown: bool,
    exported_git_dir: Option<PathBuf>,
    exported_git_dir_unresolved: bool,
    git_dir_exported_attr: bool,
    exported_work_tree: Option<PathBuf>,
    exported_work_tree_unresolved: bool,
    work_tree_exported_attr: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShellNavState {
    cur_dir: PathBuf,
    prev_dir: Option<PathBuf>,
    dir_unknown: bool,
    exported_git_dir: Option<PathBuf>,
    exported_git_dir_unresolved: bool,
    git_dir_exported_attr: bool,
    exported_work_tree: Option<PathBuf>,
    exported_work_tree_unresolved: bool,
    work_tree_exported_attr: bool,
    shell_vars: VarMap,
    explicitly_unset: BTreeSet<String>,
}

impl NavMerge for ShellNavState {
    type NavKey = ShellNavKey;

    fn nav_key(&self) -> Self::NavKey {
        ShellNavKey {
            cur_dir: self.cur_dir.clone(),
            prev_dir: self.prev_dir.clone(),
            dir_unknown: self.dir_unknown,
            exported_git_dir: self.exported_git_dir.clone(),
            exported_git_dir_unresolved: self.exported_git_dir_unresolved,
            git_dir_exported_attr: self.git_dir_exported_attr,
            exported_work_tree: self.exported_work_tree.clone(),
            exported_work_tree_unresolved: self.exported_work_tree_unresolved,
            work_tree_exported_attr: self.work_tree_exported_attr,
        }
    }

    fn shell_vars(&self) -> &VarMap {
        &self.shell_vars
    }

    fn merge_same_nav(&mut self, other: &Self) {
        merge_var_maps(&mut self.shell_vars, &other.shell_vars);
        self.explicitly_unset
            .retain(|k| other.explicitly_unset.contains(k));
    }

    fn fold_into_overflow(&mut self, dropped: &Self) {
        self.exported_git_dir_unresolved |= dropped.exported_git_dir.is_some()
            || dropped.exported_git_dir_unresolved
            || dropped.git_dir_exported_attr;
        self.exported_work_tree_unresolved |= dropped.exported_work_tree.is_some()
            || dropped.exported_work_tree_unresolved
            || dropped.work_tree_exported_attr;
    }

    fn overflow_fallback(cwd: &Path) -> Self {
        Self {
            cur_dir: cwd.to_path_buf(),
            prev_dir: None,
            dir_unknown: true,
            exported_git_dir: None,
            exported_git_dir_unresolved: false,
            git_dir_exported_attr: false,
            exported_work_tree: None,
            exported_work_tree_unresolved: false,
            work_tree_exported_attr: false,
            shell_vars: VarMap::new(),
            explicitly_unset: BTreeSet::new(),
        }
    }
}

fn sync_exported_git_path(st: &mut ShellNavState, name: &str, val: Option<&str>, unresolved: bool) {
    if name == "GIT_DIR" {
        if unresolved {
            st.exported_git_dir = None;
            st.exported_git_dir_unresolved = true;
        } else if let Some(v) = val.filter(|v| !v.is_empty()) {
            st.exported_git_dir_unresolved = st.dir_unknown && !Path::new(v).is_absolute();
            st.exported_git_dir = Some(resolve_rel(&st.cur_dir, v));
        } else {
            st.exported_git_dir = None;
            st.exported_git_dir_unresolved = false;
        }
    } else if name == "GIT_WORK_TREE" {
        if unresolved {
            st.exported_work_tree = None;
            st.exported_work_tree_unresolved = true;
        } else if let Some(v) = val.filter(|v| !v.is_empty()) {
            st.exported_work_tree_unresolved = st.dir_unknown && !Path::new(v).is_absolute();
            st.exported_work_tree = Some(resolve_rel(&st.cur_dir, v));
        } else {
            st.exported_work_tree = None;
            st.exported_work_tree_unresolved = false;
        }
    }
}

fn set_export_attr(st: &mut ShellNavState, name: &str, export: Option<bool>) {
    let Some(exp) = export else {
        return;
    };
    if name == "GIT_DIR" {
        st.git_dir_exported_attr = exp;
        if !exp {
            sync_exported_git_path(st, name, None, false);
        }
    } else if name == "GIT_WORK_TREE" {
        st.work_tree_exported_attr = exp;
        if !exp {
            sync_exported_git_path(st, name, None, false);
        }
    }
}

fn is_git_var_exported(st: &ShellNavState, name: &str) -> bool {
    match name {
        "GIT_DIR" => {
            st.git_dir_exported_attr
                || st.exported_git_dir.is_some()
                || st.exported_git_dir_unresolved
        }
        "GIT_WORK_TREE" => {
            st.work_tree_exported_attr
                || st.exported_work_tree.is_some()
                || st.exported_work_tree_unresolved
        }
        _ => false,
    }
}

fn apply_shell_effect(st: &mut ShellNavState, eff: &ShellStateEffect) {
    match eff {
        ShellStateEffect::SetStatic {
            name,
            val,
            set_export,
        } => {
            st.explicitly_unset.remove(name);
            st.shell_vars
                .insert(name.clone(), VarEntry::Static(val.clone()));
            set_export_attr(st, name, *set_export);
            if is_git_var_exported(st, name) {
                sync_exported_git_path(st, name, Some(val), false);
            }
        }
        ShellStateEffect::AppendVar {
            name,
            suffix,
            set_export,
        } => {
            let new_entry = match (suffix, st.shell_vars.get(name)) {
                (Some(s), Some(VarEntry::Static(base))) => VarEntry::Static(format!("{base}{s}")),
                (Some(s), None) if st.explicitly_unset.contains(name) => {
                    VarEntry::Static(s.clone())
                }
                _ => VarEntry::Dynamic,
            };
            st.explicitly_unset.remove(name);
            st.shell_vars.insert(name.clone(), new_entry.clone());
            set_export_attr(st, name, *set_export);
            if is_git_var_exported(st, name) {
                match new_entry {
                    VarEntry::Static(v) => sync_exported_git_path(st, name, Some(&v), false),
                    VarEntry::Dynamic => sync_exported_git_path(st, name, None, true),
                }
            }
        }
        ShellStateEffect::MarkDynamic { name, set_export } => {
            st.explicitly_unset.remove(name);
            st.shell_vars.insert(name.clone(), VarEntry::Dynamic);
            set_export_attr(st, name, *set_export);
            if is_git_var_exported(st, name) {
                sync_exported_git_path(st, name, None, true);
            }
        }
        ShellStateEffect::ChangeExportAttr { name, export } => {
            set_export_attr(st, name, Some(*export));
            if *export {
                match st.shell_vars.get(name).cloned() {
                    Some(VarEntry::Static(v)) => sync_exported_git_path(st, name, Some(&v), false),
                    Some(VarEntry::Dynamic) => sync_exported_git_path(st, name, None, true),
                    None => {}
                }
            }
        }
        ShellStateEffect::UnsetVar(name) => {
            st.shell_vars.remove(name);
            st.explicitly_unset.insert(name.clone());
            set_export_attr(st, name, Some(false));
        }
        ShellStateEffect::AmbiguousVarsAndExport => {
            for v in st.shell_vars.values_mut() {
                *v = VarEntry::Dynamic;
            }
            st.explicitly_unset.clear();
            st.exported_git_dir = None;
            st.exported_work_tree = None;
            st.exported_git_dir_unresolved = true;
            st.exported_work_tree_unresolved = true;
        }
        ShellStateEffect::InvalidateAllShellState => {
            for v in st.shell_vars.values_mut() {
                *v = VarEntry::Dynamic;
            }
            st.explicitly_unset.clear();
            st.exported_git_dir = None;
            st.exported_work_tree = None;
            st.exported_git_dir_unresolved = true;
            st.exported_work_tree_unresolved = true;
            st.dir_unknown = true;
        }
    }
}

fn inspect_git_invocation(
    st: &ShellNavState,
    u: &shell::ResolvedUnwrappedCommand,
    pending_adds: &mut Vec<PendingAdd>,
    out: &mut Vec<CommitInvocation>,
) {
    let mut git_dir = st.cur_dir.clone();
    let mut overrides = GitTargetOverride {
        gd_unresolved: !u.clear_env && st.exported_git_dir_unresolved,
        wt_unresolved: !u.clear_env && st.exported_work_tree_unresolved,
        ..GitTargetOverride::default()
    };
    for chdir in &u.chdirs {
        if chdir.has_unresolved {
            overrides.target_unresolved = true;
        } else {
            if Path::new(&chdir.text).is_absolute() {
                overrides.had_abs_dir = true;
            }
            git_dir = resolve_rel(&git_dir, &chdir.text);
        }
    }
    let mut explicit_gd = if u.clear_env {
        None
    } else {
        st.exported_git_dir.clone()
    };
    let mut explicit_wt = if u.clear_env {
        None
    } else {
        st.exported_work_tree.clone()
    };
    for un in &u.unset_vars {
        if un.has_unresolved {
            overrides.gd_unresolved = true;
            overrides.wt_unresolved = true;
            explicit_gd = None;
            explicit_wt = None;
        } else if un.text == "GIT_DIR" {
            explicit_gd = None;
            overrides.gd_unresolved = false;
        } else if un.text == "GIT_WORK_TREE" {
            explicit_wt = None;
            overrides.wt_unresolved = false;
        }
    }
    for (k, val) in &u.env_vars {
        if k == "GIT_DIR" {
            if val.has_unresolved {
                overrides.gd_unresolved = true;
                explicit_gd = None;
            } else if !val.text.is_empty() {
                overrides.gd_unresolved = false;
                if Path::new(&val.text).is_absolute() {
                    overrides.had_abs_git_dir = true;
                }
                explicit_gd = Some(resolve_rel(&git_dir, &val.text));
            } else {
                overrides.gd_unresolved = false;
                explicit_gd = None;
            }
        } else if k == "GIT_WORK_TREE" {
            if val.has_unresolved {
                overrides.wt_unresolved = true;
                explicit_wt = None;
            } else if !val.text.is_empty() {
                overrides.wt_unresolved = false;
                if Path::new(&val.text).is_absolute() {
                    overrides.had_abs_work_tree = true;
                }
                explicit_wt = Some(resolve_rel(&git_dir, &val.text));
            } else {
                overrides.wt_unresolved = false;
                explicit_wt = None;
            }
        }
    }

    let (j, subcmd) = parse_git_global_opts_resolved(
        &u.words,
        1,
        &mut git_dir,
        &mut explicit_gd,
        &mut explicit_wt,
        &mut overrides,
    );
    let unresolved_dir = overrides.is_unresolved_dir(st.dir_unknown);

    if subcmd == Some("add") {
        let (mut after_dd, mut skip_next) = (false, false);
        let (mut add_all, mut add_force) = (false, false);
        let mut raw_pathspecs = Vec::new();
        for arg in &u.words[j + 1..] {
            if skip_next {
                skip_next = false;
                continue;
            }
            if arg.text.is_empty() && !arg.has_unresolved {
                continue;
            }
            if !after_dd && arg.text == "--" {
                after_dd = true;
                continue;
            }
            if !after_dd && arg.text == "--pathspec-from-file" {
                add_all = true;
                skip_next = true;
                continue;
            }
            if !after_dd && arg.text.starts_with("--pathspec-from-file=") {
                add_all = true;
                continue;
            }
            if !after_dd && !arg.has_unresolved && arg.text.starts_with('-') {
                if arg.text == "--all"
                    || arg.text == "--no-ignore-removal"
                    || (!arg.text.starts_with("--") && arg.text[1..].contains('A'))
                {
                    add_all = true;
                }
                if arg.text == "--force"
                    || (!arg.text.starts_with("--") && arg.text[1..].contains('f'))
                {
                    add_force = true;
                }
                continue;
            }
            if arg.has_unresolved {
                add_all = true;
            } else {
                raw_pathspecs.push(arg.text.clone());
            }
        }
        pending_adds.push(PendingAdd {
            add_dir: git_dir,
            explicit_git_dir: explicit_gd,
            explicit_work_tree: explicit_wt,
            add_all,
            add_force,
            raw_pathspecs,
            unresolved_dir,
        });
    } else if subcmd == Some("commit") {
        let (is_dry_or_help, has_all_flag, has_pathspecs) =
            commit_args_have_dry_run_or_help(&u.words[j + 1..]);
        if is_dry_or_help {
            return;
        }
        let mut matched_adds = Vec::new();
        let mut remaining_adds = Vec::new();
        let commit_git_dir = if pending_adds.is_empty() || unresolved_dir {
            None
        } else {
            resolve_canonical_git_dir(&git_dir, explicit_gd.as_deref())
        };
        for p in pending_adds.drain(..) {
            if opts::pending_matches_commit(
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
        let add_unresolved = matched_adds.iter().any(|p| p.unresolved_dir);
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
        out.push(CommitInvocation {
            repo_dir: git_dir,
            explicit_git_dir: explicit_gd,
            explicit_work_tree: explicit_wt,
            scan_unstaged: saw_git_add || has_all_flag || has_pathspecs,
            add_all,
            add_force,
            added_paths,
            pending_adds: matched_adds,
            unresolved_dir: unresolved_dir || add_unresolved,
        });
    }
}

fn detect_git_commit_invocations_inner(
    cmd: &str,
    initial_states: &[ShellNavState],
    cwd: &Path,
    pending_adds: &mut Vec<PendingAdd>,
    out: &mut Vec<CommitInvocation>,
    depth: usize,
) {
    if depth > MAX_SUBST_DEPTH {
        return;
    }

    let mut tracker = BranchTracker::new(initial_states, cwd);

    for seg in shell::split_segments(cmd) {
        tracker.on_connector(seg.connector);
        tracker.open_subshells(seg.opens);

        for sub in &seg.substitutions {
            let mut sub_pending = pending_adds.clone();
            detect_git_commit_invocations_inner(
                sub,
                &tracker.active,
                cwd,
                &mut sub_pending,
                out,
                depth + 1,
            );
        }

        let (clean_seg, _, had_any_redir, _) =
            shell::extract_redirections_and_clean_raw_with_flag(&seg.text);
        let raw_words = shell::tokenize_raw_words(&clean_seg);

        if let Some((negated, pairs)) = shell::extract_pure_assignments(&raw_words) {
            if seg.in_pipe {
                let post = tracker.active.clone();
                tracker.finish_segment(post.clone(), post, negated);
            } else {
                let pre_active = tracker.active.clone();
                let mut all_static = true;
                let mut updated_states = Vec::with_capacity(pre_active.len());
                for mut st in pre_active.clone() {
                    for (name, op, rhs_word) in &pairs {
                        let full = rhs_word.resolve(&st.shell_vars);
                        let prefix_len = name.len() + if *op == AssignOp::Append { 2 } else { 1 };
                        let eff = match op {
                            AssignOp::Set => {
                                if !full.has_unresolved {
                                    let val =
                                        full.text.get(prefix_len..).unwrap_or_default().to_string();
                                    ShellStateEffect::SetStatic {
                                        name: name.clone(),
                                        val,
                                        set_export: None,
                                    }
                                } else {
                                    all_static = false;
                                    ShellStateEffect::MarkDynamic {
                                        name: name.clone(),
                                        set_export: None,
                                    }
                                }
                            }
                            AssignOp::Append => {
                                let suffix = if !full.has_unresolved {
                                    Some(
                                        full.text.get(prefix_len..).unwrap_or_default().to_string(),
                                    )
                                } else {
                                    all_static = false;
                                    None
                                };
                                ShellStateEffect::AppendVar {
                                    name: name.clone(),
                                    suffix,
                                    set_export: None,
                                }
                            }
                        };
                        apply_shell_effect(&mut st, &eff);
                        if matches!(st.shell_vars.get(name), Some(VarEntry::Dynamic)) {
                            all_static = false;
                        }
                    }
                    updated_states.push(st);
                }
                let must_succeed = all_static && seg.substitutions.is_empty() && !had_any_redir;
                let fail_states = if must_succeed {
                    Vec::new()
                } else if all_static && seg.substitutions.is_empty() {
                    pre_active
                } else {
                    updated_states.clone()
                };
                tracker.finish_segment(updated_states, fail_states, negated);
            }
        } else {
            let mut next_succ = Vec::new();
            let mut next_fail = Vec::new();
            let mut seg_negated = false;

            for st in &tracker.active {
                let resolved_toks = shell::resolve_words(&raw_words, st.shell_vars());
                let u = shell::unwrap_command_prefix_resolved(
                    &resolved_toks,
                    st.shell_vars(),
                    &st.explicitly_unset,
                );
                seg_negated = u.negated;

                let Some((cmd0_raw, cmd_args)) = u.words.split_first() else {
                    next_succ.push(st.clone());
                    next_fail.push(st.clone());
                    continue;
                };
                let cmd0 = shell::basename(&cmd0_raw.text);
                let can_mutate_parent = !seg.in_pipe && !u.spawned_subprocess;

                if cmd0 == "cd" && can_mutate_parent {
                    let mut updated = st.clone();
                    match shell::parse_cd_target_resolved(cmd_args) {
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
                    let may_fail = updated.dir_unknown || !updated.cur_dir.is_dir();
                    next_succ.push(updated);
                    if may_fail {
                        next_fail.push(st.clone());
                    }
                } else if can_mutate_parent
                    && let effects = shell::classify_shell_builtin(cmd0, cmd_args)
                    && !effects.is_empty()
                {
                    let mut updated = st.clone();
                    for eff in &effects {
                        apply_shell_effect(&mut updated, eff);
                    }
                    let apply_to_fail =
                        effects.iter().any(|e| {
                            matches!(
                                e,
                                ShellStateEffect::AmbiguousVarsAndExport
                                    | ShellStateEffect::InvalidateAllShellState
                            )
                        }) || matches!(cmd0, "unset" | "printf" | "read" | "getopts" | "let");
                    next_succ.push(updated.clone());
                    if apply_to_fail {
                        next_fail.push(updated);
                    } else {
                        next_fail.push(st.clone());
                    }
                } else {
                    if cmd0 == "git" {
                        inspect_git_invocation(st, &u, pending_adds, out);
                    }
                    next_succ.push(st.clone());
                    next_fail.push(st.clone());
                }
            }
            tracker.finish_segment(next_succ, next_fail, seg_negated);
        }

        tracker.close_subshells(seg.closes);
    }
}

fn detect_git_commit_invocations(cmd: &str, cwd: &Path) -> Vec<CommitInvocation> {
    let initial = ShellNavState {
        cur_dir: cwd.to_path_buf(),
        prev_dir: None,
        dir_unknown: false,
        exported_git_dir: None,
        exported_git_dir_unresolved: false,
        git_dir_exported_attr: false,
        exported_work_tree: None,
        exported_work_tree_unresolved: false,
        work_tree_exported_attr: false,
        shell_vars: VarMap::new(),
        explicitly_unset: BTreeSet::new(),
    };
    let mut pending_adds = Vec::new();
    let mut out = Vec::new();
    detect_git_commit_invocations_inner(cmd, &[initial], cwd, &mut pending_adds, &mut out, 0);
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
