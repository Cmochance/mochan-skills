//! Navigation state, `NavMerge` branch merging, `PendingWrite` file tracking with completeness
//! proofs, file-mutator invalidation, and unified `ShellStateEffect` transitions for `commit_attribution`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::ident;
use crate::shell::{
    NavMerge, RawRedirTarget, ResolvedWord, ShellStateEffect, VarEntry, VarMap, merge_var_maps,
    resolve_rel,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingWrite {
    pub payloads: Vec<String>,
    pub overwrote_disk: bool,
    pub has_unknown_content: bool,
}

pub(super) fn extend_unique(dst: &mut Vec<String>, src: &[String]) {
    for s in src {
        if !dst.contains(s) {
            dst.push(s.clone());
        }
    }
}

pub(super) fn merge_pending_maps(
    dst: &mut BTreeMap<PathBuf, PendingWrite>,
    other: &BTreeMap<PathBuf, PendingWrite>,
) {
    for (path, pw) in dst.iter_mut() {
        if let Some(other_pw) = other.get(path) {
            extend_unique(&mut pw.payloads, &other_pw.payloads);
            pw.overwrote_disk &= other_pw.overwrote_disk;
            pw.has_unknown_content |= other_pw.has_unknown_content;
        } else {
            pw.overwrote_disk = false;
        }
    }
    for (path, other_pw) in other {
        if !dst.contains_key(path) {
            dst.insert(
                path.clone(),
                PendingWrite {
                    payloads: other_pw.payloads.clone(),
                    overwrote_disk: false,
                    has_unknown_content: other_pw.has_unknown_content,
                },
            );
        }
    }
}

/// Conservative merge for a segment's failure branch: never preserves a newly granted
/// `overwrote_disk = true` from an I/O step that may have failed, while keeping payloads,
/// `has_unknown_content`, and `unknown_target_write` conservatively unioned.
pub(super) fn merge_fail_branch_pending(pre: &AttrNavState, post: &AttrNavState) -> AttrNavState {
    let mut out = pre.clone();
    merge_pending_maps(&mut out.pending_files, &post.pending_files);
    out.unknown_target_write |= post.unknown_target_write;
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AttrNavKey {
    cur_dir: PathBuf,
    prev_dir: Option<PathBuf>,
    dir_unknown: bool,
    exported_env: BTreeMap<String, String>,
    exported_names: BTreeSet<String>,
    dynamic_exported_env: BTreeSet<String>,
    unset_env: BTreeSet<String>,
    env_ambiguous: bool,
    exported_git_dir_unresolved: bool,
    exported_work_tree_unresolved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AttrNavState {
    pub cur_dir: PathBuf,
    pub prev_dir: Option<PathBuf>,
    pub dir_unknown: bool,
    pub exported_env: BTreeMap<String, String>,
    pub exported_names: BTreeSet<String>,
    pub dynamic_exported_env: BTreeSet<String>,
    pub unset_env: BTreeSet<String>,
    pub env_ambiguous: bool,
    pub exported_git_dir_unresolved: bool,
    pub exported_work_tree_unresolved: bool,
    pub shell_vars: VarMap,
    pub explicitly_unset: BTreeSet<String>,
    pub pending_files: BTreeMap<PathBuf, PendingWrite>,
    pub unknown_target_write: bool,
}

impl NavMerge for AttrNavState {
    type NavKey = AttrNavKey;

    fn nav_key(&self) -> Self::NavKey {
        AttrNavKey {
            cur_dir: self.cur_dir.clone(),
            prev_dir: self.prev_dir.clone(),
            dir_unknown: self.dir_unknown,
            exported_env: self.exported_env.clone(),
            exported_names: self.exported_names.clone(),
            dynamic_exported_env: self.dynamic_exported_env.clone(),
            unset_env: self.unset_env.clone(),
            env_ambiguous: self.env_ambiguous,
            exported_git_dir_unresolved: self.exported_git_dir_unresolved,
            exported_work_tree_unresolved: self.exported_work_tree_unresolved,
        }
    }

    fn shell_vars(&self) -> &VarMap {
        &self.shell_vars
    }

    fn merge_same_nav(&mut self, other: &Self) {
        merge_var_maps(&mut self.shell_vars, &other.shell_vars);
        self.explicitly_unset
            .retain(|k| other.explicitly_unset.contains(k));
        merge_pending_maps(&mut self.pending_files, &other.pending_files);
        self.unknown_target_write |= other.unknown_target_write;
    }

    fn fold_into_overflow(&mut self, dropped: &Self) {
        self.exported_git_dir_unresolved |= dropped
            .exported_env
            .get("GIT_DIR")
            .is_some_and(|v| !v.is_empty())
            || dropped.exported_git_dir_unresolved
            || dropped.exported_names.contains("GIT_DIR");
        self.exported_work_tree_unresolved |= dropped
            .exported_env
            .get("GIT_WORK_TREE")
            .is_some_and(|v| !v.is_empty())
            || dropped.exported_work_tree_unresolved
            || dropped.exported_names.contains("GIT_WORK_TREE");
        self.env_ambiguous |= dropped.env_ambiguous
            || !dropped.dynamic_exported_env.is_empty()
            || dropped.exported_env != self.exported_env
            || dropped.unset_env != self.unset_env;
        self.unknown_target_write |= dropped.unknown_target_write;
        for (path, pw) in &dropped.pending_files {
            let entry = self
                .pending_files
                .entry(path.clone())
                .or_insert_with(|| PendingWrite {
                    payloads: Vec::new(),
                    overwrote_disk: false,
                    has_unknown_content: false,
                });
            extend_unique(&mut entry.payloads, &pw.payloads);
            entry.overwrote_disk = false;
            entry.has_unknown_content |= pw.has_unknown_content;
        }
    }

    fn overflow_fallback(cwd: &Path) -> Self {
        Self {
            cur_dir: cwd.to_path_buf(),
            prev_dir: None,
            dir_unknown: true,
            exported_env: BTreeMap::new(),
            exported_names: BTreeSet::new(),
            dynamic_exported_env: BTreeSet::new(),
            unset_env: BTreeSet::new(),
            env_ambiguous: false,
            exported_git_dir_unresolved: false,
            exported_work_tree_unresolved: false,
            shell_vars: VarMap::new(),
            explicitly_unset: BTreeSet::new(),
            pending_files: BTreeMap::new(),
            unknown_target_write: false,
        }
    }

    fn inherit_subshell_side_effects(&mut self, sub_exits: &[Self]) {
        let Some((first, rest)) = sub_exits.split_first() else {
            return;
        };
        let mut combined = first.pending_files.clone();
        let mut unknown = first.unknown_target_write;
        for other in rest {
            merge_pending_maps(&mut combined, &other.pending_files);
            unknown |= other.unknown_target_write;
        }
        self.pending_files = combined;
        self.unknown_target_write |= unknown;
    }
}

pub(super) fn is_sensitive_attr_env(key: &str) -> bool {
    ident::IDENT_ENV_KEYS.contains(&key)
        || matches!(
            key,
            "EMAIL" | "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM" | "GIT_CONFIG_COUNT"
        )
        || key.starts_with("GIT_CONFIG_KEY_")
        || key.starts_with("GIT_CONFIG_VALUE_")
}

pub(super) fn mark_unknown_target_write(st: &mut AttrNavState) {
    st.unknown_target_write = true;
    for pw in st.pending_files.values_mut() {
        pw.overwrote_disk = false;
        pw.has_unknown_content = true;
    }
}

fn mark_path_unknown_content(st: &mut AttrNavState, path: PathBuf, produced: &[String]) {
    let entry = st
        .pending_files
        .entry(path)
        .or_insert_with(|| PendingWrite {
            payloads: Vec::new(),
            overwrote_disk: false,
            has_unknown_content: true,
        });
    extend_unique(&mut entry.payloads, produced);
    entry.overwrote_disk = false;
    entry.has_unknown_content = true;
}

fn apply_pending_write(
    st: &mut AttrNavState,
    path: PathBuf,
    produced: &[String],
    append: bool,
    payload_complete: bool,
) {
    if !payload_complete {
        mark_path_unknown_content(st, path, produced);
        return;
    }
    if !append {
        st.pending_files.insert(
            path,
            PendingWrite {
                payloads: produced.to_vec(),
                overwrote_disk: true,
                has_unknown_content: false,
            },
        );
    } else if let Some(existing) = st.pending_files.get_mut(&path) {
        extend_unique(&mut existing.payloads, produced);
    } else {
        st.pending_files.insert(
            path,
            PendingWrite {
                payloads: produced.to_vec(),
                overwrote_disk: false,
                has_unknown_content: false,
            },
        );
    }
}

fn resolve_seg_dir(st: &AttrNavState, chdirs: &[ResolvedWord]) -> (PathBuf, bool) {
    let mut seg_dir = st.cur_dir.clone();
    let mut seg_dir_unknown = st.dir_unknown;
    for d in chdirs {
        if d.has_unresolved {
            seg_dir_unknown = true;
        } else {
            if Path::new(&d.text).is_absolute() {
                seg_dir_unknown = false;
            }
            seg_dir = resolve_rel(&seg_dir, &d.text);
        }
    }
    (seg_dir, seg_dir_unknown)
}

pub(super) fn record_pending_outputs_for_state(
    st: &mut AttrNavState,
    chdirs: &[ResolvedWord],
    cmd0: &str,
    cmd_args: &[ResolvedWord],
    redir_targets: &[RawRedirTarget],
    produced: &[String],
    payload_complete: bool,
) {
    let (seg_dir, seg_dir_unknown) = resolve_seg_dir(st, chdirs);
    let mut targets: Vec<(PathBuf, bool)> = Vec::new();
    let mut hit_unknown_target = false;

    for rt in redir_targets {
        let w = rt.word.resolve(&st.shell_vars);
        if !w.has_unresolved && (w.text.is_empty() || w.text == "/dev/null") {
            continue;
        }
        if w.has_unresolved || (seg_dir_unknown && !Path::new(&w.text).is_absolute()) {
            hit_unknown_target = true;
            continue;
        }
        targets.push((resolve_rel(&seg_dir, &w.text), rt.append));
    }

    if cmd0 == "tee" {
        let mut after_dd = false;
        let mut tee_append = false;
        let mut tee_files: Vec<&ResolvedWord> = Vec::new();
        for arg in cmd_args {
            if !after_dd && arg.text == "--" {
                after_dd = true;
                continue;
            }
            if !after_dd && !arg.has_unresolved && arg.text.starts_with('-') && arg.text.len() > 1 {
                if arg.text == "--append"
                    || (!arg.text.starts_with("--") && arg.text[1..].contains('a'))
                {
                    tee_append = true;
                }
                continue;
            }
            if !arg.has_unresolved && (arg.text.is_empty() || arg.text == "-") {
                continue;
            }
            tee_files.push(arg);
        }
        for arg in tee_files {
            if arg.has_unresolved || (seg_dir_unknown && !Path::new(&arg.text).is_absolute()) {
                hit_unknown_target = true;
                continue;
            }
            targets.push((resolve_rel(&seg_dir, &arg.text), tee_append));
        }
    }

    if hit_unknown_target {
        mark_unknown_target_write(st);
    }
    for (path, append) in targets {
        apply_pending_write(st, path, produced, append, payload_complete);
    }
}

/// Invalidate pending file entries when a direct file-mutating command (`cp`, `mv`, `install`,
/// `ln`, `truncate`, `dd of=...`, `sed`/`perl`/`ruby -i`) touches a target or unknown path.
pub(super) fn invalidate_pending_for_file_mutator(
    st: &mut AttrNavState,
    chdirs: &[ResolvedWord],
    cmd0: &str,
    cmd_args: &[ResolvedWord],
) {
    let (seg_dir, seg_dir_unknown) = resolve_seg_dir(st, chdirs);
    let invalidate_word = |st: &mut AttrNavState, w: &ResolvedWord| {
        if w.has_unresolved || (seg_dir_unknown && !Path::new(&w.text).is_absolute()) {
            mark_unknown_target_write(st);
            return;
        }
        if w.text.is_empty() || w.text == "/dev/null" {
            return;
        }
        let resolved = resolve_rel(&seg_dir, &w.text);
        if resolved.is_dir() || w.text.ends_with('/') {
            mark_unknown_target_write(st);
        } else {
            mark_path_unknown_content(st, resolved, &[]);
        }
    };

    match cmd0 {
        "cp" | "mv" | "install" | "ln" => {
            let mut after_dd = false;
            let mut target_dir: Option<&ResolvedWord> = None;
            let mut operands: Vec<&ResolvedWord> = Vec::new();
            let mut i = 0usize;
            while i < cmd_args.len() {
                let a = &cmd_args[i];
                if !after_dd && a.text == "--" {
                    after_dd = true;
                    i += 1;
                    continue;
                }
                if !after_dd && (a.text == "-t" || a.text == "--target-directory") {
                    target_dir = cmd_args.get(i + 1);
                    i += 2;
                    continue;
                }
                if !after_dd && a.text.starts_with("--target-directory=") {
                    mark_unknown_target_write(st);
                    return;
                }
                if !after_dd && !a.has_unresolved && a.text.starts_with('-') && a.text.len() > 1 {
                    i += 1;
                    continue;
                }
                operands.push(a);
                i += 1;
            }
            if target_dir.is_some() {
                mark_unknown_target_write(st);
            } else if let Some(dest) = operands.last() {
                invalidate_word(st, dest);
            }
        }
        "truncate" => {
            let mut after_dd = false;
            let mut i = 0usize;
            while i < cmd_args.len() {
                let a = &cmd_args[i];
                if !after_dd && a.text == "--" {
                    after_dd = true;
                    i += 1;
                    continue;
                }
                if !after_dd && matches!(a.text.as_str(), "-s" | "--size" | "-r" | "--reference") {
                    i += 2;
                    continue;
                }
                if !after_dd && !a.has_unresolved && a.text.starts_with('-') && a.text.len() > 1 {
                    i += 1;
                    continue;
                }
                invalidate_word(st, a);
                i += 1;
            }
        }
        "dd" => {
            for a in cmd_args {
                if a.has_unresolved
                    && (a.text.starts_with("of=") || a.first_unresolved_offset == Some(0))
                {
                    mark_unknown_target_write(st);
                    return;
                }
                if let Some(rest) = a.text.strip_prefix("of=") {
                    if a.has_unresolved || (seg_dir_unknown && !Path::new(rest).is_absolute()) {
                        mark_unknown_target_write(st);
                    } else if !rest.is_empty() && rest != "/dev/null" {
                        mark_path_unknown_content(st, resolve_rel(&seg_dir, rest), &[]);
                    }
                }
            }
        }
        "sed" | "perl" | "ruby" => {
            let has_in_place = cmd_args.iter().any(|a| {
                a.text == "-i"
                    || a.text == "-I"
                    || a.text.starts_with("--in-place")
                    || (a.text.starts_with('-')
                        && !a.text.starts_with("--")
                        && a.text.len() > 1
                        && a.text[1..].contains('i'))
            });
            if !has_in_place {
                return;
            }
            let mut after_dd = false;
            for a in cmd_args {
                if !after_dd && a.text == "--" {
                    after_dd = true;
                    continue;
                }
                if !after_dd && !a.has_unresolved && a.text.starts_with('-') {
                    continue;
                }
                if a.has_unresolved {
                    mark_unknown_target_write(st);
                    return;
                }
                if !a.text.is_empty() {
                    let resolved = resolve_rel(&seg_dir, &a.text);
                    if st.pending_files.contains_key(&resolved) || resolved.is_file() {
                        mark_path_unknown_content(st, resolved, &[]);
                    }
                }
            }
        }
        _ => {}
    }
}

pub(super) fn sync_attr_export_path_flags(
    st: &mut AttrNavState,
    key: &str,
    val: Option<&str>,
    unresolved: bool,
) {
    if key == "GIT_DIR" {
        st.exported_git_dir_unresolved = unresolved
            || val.is_some_and(|v| !v.is_empty() && st.dir_unknown && !Path::new(v).is_absolute());
    } else if key == "GIT_WORK_TREE" {
        st.exported_work_tree_unresolved = unresolved
            || val.is_some_and(|v| !v.is_empty() && st.dir_unknown && !Path::new(v).is_absolute());
    }
}

fn set_attr_export_flag(st: &mut AttrNavState, name: &str, export: Option<bool>) {
    let Some(exp) = export else {
        return;
    };
    if exp {
        st.exported_names.insert(name.to_string());
    } else {
        st.exported_names.remove(name);
        st.exported_env.remove(name);
        st.dynamic_exported_env.remove(name);
        sync_attr_export_path_flags(st, name, None, false);
    }
}

fn is_attr_var_exported(st: &AttrNavState, name: &str) -> bool {
    st.exported_names.contains(name)
        || st.exported_env.contains_key(name)
        || st.dynamic_exported_env.contains(name)
}

pub(super) fn apply_attr_shell_effect(st: &mut AttrNavState, eff: &ShellStateEffect) {
    match eff {
        ShellStateEffect::SetStatic {
            name,
            val,
            set_export,
        } => {
            st.explicitly_unset.remove(name);
            st.shell_vars
                .insert(name.clone(), VarEntry::Static(val.clone()));
            set_attr_export_flag(st, name, *set_export);
            if is_attr_var_exported(st, name) {
                st.dynamic_exported_env.remove(name);
                st.exported_env.insert(name.clone(), val.clone());
                st.unset_env.remove(name);
                sync_attr_export_path_flags(st, name, Some(val), false);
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
            set_attr_export_flag(st, name, *set_export);
            if is_attr_var_exported(st, name) {
                match new_entry {
                    VarEntry::Static(v) => {
                        st.dynamic_exported_env.remove(name);
                        st.exported_env.insert(name.clone(), v.clone());
                        st.unset_env.remove(name);
                        sync_attr_export_path_flags(st, name, Some(&v), false);
                    }
                    VarEntry::Dynamic => {
                        st.exported_env.remove(name);
                        st.unset_env.remove(name);
                        st.dynamic_exported_env.insert(name.clone());
                        sync_attr_export_path_flags(st, name, None, true);
                    }
                }
            }
        }
        ShellStateEffect::MarkDynamic { name, set_export } => {
            st.explicitly_unset.remove(name);
            st.shell_vars.insert(name.clone(), VarEntry::Dynamic);
            set_attr_export_flag(st, name, *set_export);
            if is_attr_var_exported(st, name) {
                st.exported_env.remove(name);
                st.unset_env.remove(name);
                st.dynamic_exported_env.insert(name.clone());
                sync_attr_export_path_flags(st, name, None, true);
            }
        }
        ShellStateEffect::ChangeExportAttr { name, export } => {
            set_attr_export_flag(st, name, Some(*export));
            if *export {
                match st.shell_vars.get(name).cloned() {
                    Some(VarEntry::Static(v)) => {
                        st.dynamic_exported_env.remove(name);
                        st.exported_env.insert(name.clone(), v.clone());
                        st.unset_env.remove(name);
                        sync_attr_export_path_flags(st, name, Some(&v), false);
                    }
                    Some(VarEntry::Dynamic) => {
                        st.exported_env.remove(name);
                        st.unset_env.remove(name);
                        st.dynamic_exported_env.insert(name.clone());
                        sync_attr_export_path_flags(st, name, None, true);
                    }
                    None => {}
                }
            }
        }
        ShellStateEffect::UnsetVar(name) => {
            st.shell_vars.remove(name);
            st.explicitly_unset.insert(name.clone());
            st.exported_names.remove(name);
            st.exported_env.remove(name);
            st.dynamic_exported_env.remove(name);
            st.unset_env.insert(name.clone());
            sync_attr_export_path_flags(st, name, None, false);
        }
        ShellStateEffect::AmbiguousVarsAndExport => {
            for v in st.shell_vars.values_mut() {
                *v = VarEntry::Dynamic;
            }
            st.explicitly_unset.clear();
            st.exported_env.clear();
            st.unset_env.clear();
            st.exported_git_dir_unresolved = true;
            st.exported_work_tree_unresolved = true;
            st.env_ambiguous = true;
        }
        ShellStateEffect::InvalidateAllShellState => {
            for v in st.shell_vars.values_mut() {
                *v = VarEntry::Dynamic;
            }
            st.explicitly_unset.clear();
            st.exported_env.clear();
            st.unset_env.clear();
            st.exported_git_dir_unresolved = true;
            st.exported_work_tree_unresolved = true;
            st.env_ambiguous = true;
            st.dir_unknown = true;
            mark_unknown_target_write(st);
        }
    }
}
