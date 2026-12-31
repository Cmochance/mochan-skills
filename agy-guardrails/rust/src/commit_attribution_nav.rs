//! Navigation state, `NavMerge` branch merging, `PendingWrite` file tracking, and `export`/`unset`
//! state transitions private to `commit_attribution`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::ident;
use crate::shell::{
    self, NavMerge, RawRedirTarget, ResolvedWord, VarMap, merge_var_maps, resolve_rel,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingWrite {
    pub payloads: Vec<String>,
    pub overwrote_disk: bool,
}

pub(super) fn extend_unique(dst: &mut Vec<String>, src: &[String]) {
    for s in src {
        if !dst.contains(s) {
            dst.push(s.clone());
        }
    }
}

fn merge_pending_maps(
    dst: &mut BTreeMap<PathBuf, PendingWrite>,
    other: &BTreeMap<PathBuf, PendingWrite>,
) {
    for (path, pw) in dst.iter_mut() {
        if let Some(other_pw) = other.get(path) {
            extend_unique(&mut pw.payloads, &other_pw.payloads);
            pw.overwrote_disk &= other_pw.overwrote_disk;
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
                },
            );
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AttrNavKey {
    cur_dir: PathBuf,
    prev_dir: Option<PathBuf>,
    dir_unknown: bool,
    exported_env: BTreeMap<String, String>,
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
    pub unset_env: BTreeSet<String>,
    pub env_ambiguous: bool,
    pub exported_git_dir_unresolved: bool,
    pub exported_work_tree_unresolved: bool,
    pub shell_vars: VarMap,
    pub pending_files: BTreeMap<PathBuf, PendingWrite>,
}

impl NavMerge for AttrNavState {
    type NavKey = AttrNavKey;

    fn nav_key(&self) -> Self::NavKey {
        AttrNavKey {
            cur_dir: self.cur_dir.clone(),
            prev_dir: self.prev_dir.clone(),
            dir_unknown: self.dir_unknown,
            exported_env: self.exported_env.clone(),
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
        merge_pending_maps(&mut self.pending_files, &other.pending_files);
    }

    fn fold_into_overflow(&mut self, dropped: &Self) {
        self.exported_git_dir_unresolved |= dropped
            .exported_env
            .get("GIT_DIR")
            .is_some_and(|v| !v.is_empty())
            || dropped.exported_git_dir_unresolved;
        self.exported_work_tree_unresolved |= dropped
            .exported_env
            .get("GIT_WORK_TREE")
            .is_some_and(|v| !v.is_empty())
            || dropped.exported_work_tree_unresolved;
        self.env_ambiguous |= dropped.env_ambiguous
            || dropped.exported_env != self.exported_env
            || dropped.unset_env != self.unset_env;
        for (path, pw) in &dropped.pending_files {
            let entry = self
                .pending_files
                .entry(path.clone())
                .or_insert_with(|| PendingWrite {
                    payloads: Vec::new(),
                    overwrote_disk: false,
                });
            extend_unique(&mut entry.payloads, &pw.payloads);
            entry.overwrote_disk = false;
        }
    }

    fn overflow_fallback(cwd: &Path) -> Self {
        Self {
            cur_dir: cwd.to_path_buf(),
            prev_dir: None,
            dir_unknown: true,
            exported_env: BTreeMap::new(),
            unset_env: BTreeSet::new(),
            env_ambiguous: false,
            exported_git_dir_unresolved: false,
            exported_work_tree_unresolved: false,
            shell_vars: VarMap::new(),
            pending_files: BTreeMap::new(),
        }
    }

    fn inherit_subshell_side_effects(&mut self, sub_exits: &[Self]) {
        let Some((first, rest)) = sub_exits.split_first() else {
            return;
        };
        let mut combined = first.pending_files.clone();
        for other in rest {
            merge_pending_maps(&mut combined, &other.pending_files);
        }
        self.pending_files = combined;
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

fn apply_pending_write(st: &mut AttrNavState, path: PathBuf, produced: &[String], append: bool) {
    if !append {
        st.pending_files.insert(
            path,
            PendingWrite {
                payloads: produced.to_vec(),
                overwrote_disk: true,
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
            },
        );
    }
}

pub(super) fn record_pending_outputs_for_state(
    st: &mut AttrNavState,
    chdirs: &[ResolvedWord],
    cmd0: &str,
    cmd_args: &[ResolvedWord],
    redir_targets: &[RawRedirTarget],
    produced: &[String],
) {
    if produced.is_empty() {
        return;
    }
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

    let mut targets: Vec<(PathBuf, bool)> = Vec::new();
    for rt in redir_targets {
        let w = rt.word.resolve(&st.shell_vars);
        if w.has_unresolved || w.text.is_empty() || w.text == "/dev/null" {
            continue;
        }
        if seg_dir_unknown && !Path::new(&w.text).is_absolute() {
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
            if arg.text.is_empty() || arg.text == "-" {
                continue;
            }
            tee_files.push(arg);
        }
        for arg in tee_files {
            if arg.has_unresolved {
                continue;
            }
            if seg_dir_unknown && !Path::new(&arg.text).is_absolute() {
                continue;
            }
            targets.push((resolve_rel(&seg_dir, &arg.text), tee_append));
        }
    }

    for (path, append) in targets {
        apply_pending_write(st, path, produced, append);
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

pub(super) fn apply_attr_export(st: &mut AttrNavState, cmd_args: &[ResolvedWord]) {
    let mut after_dd = false;
    for arg in cmd_args {
        if !after_dd && arg.text == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && arg.text.starts_with('-') {
            continue;
        }
        if let Some((k, v)) = shell::split_env_assignment(&arg.text) {
            if !arg.has_unresolved {
                st.shell_vars.insert(k.to_string(), v.to_string());
                st.exported_env.insert(k.to_string(), v.to_string());
                st.unset_env.remove(k);
                sync_attr_export_path_flags(st, k, Some(v), false);
            } else {
                st.shell_vars.remove(k);
                st.exported_env.remove(k);
                st.unset_env.remove(k);
                sync_attr_export_path_flags(st, k, None, true);
                if is_sensitive_attr_env(k) {
                    st.env_ambiguous = true;
                }
            }
        } else if !arg.has_unresolved && shell::is_valid_env_name(&arg.text) {
            if let Some(v) = st.shell_vars.get(&arg.text).cloned() {
                st.exported_env.insert(arg.text.clone(), v.clone());
                st.unset_env.remove(&arg.text);
                sync_attr_export_path_flags(st, &arg.text, Some(&v), false);
            } else {
                st.exported_env.remove(&arg.text);
                sync_attr_export_path_flags(st, &arg.text, None, false);
            }
        }
    }
}

pub(super) fn apply_attr_unset(st: &mut AttrNavState, cmd_args: &[ResolvedWord]) {
    let mut after_dd = false;
    for arg in cmd_args {
        if !after_dd && arg.text == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && arg.text.starts_with('-') {
            continue;
        }
        if arg.has_unresolved {
            st.shell_vars.clear();
            continue;
        }
        st.shell_vars.remove(&arg.text);
        st.exported_env.remove(&arg.text);
        st.unset_env.insert(arg.text.clone());
        sync_attr_export_path_flags(st, &arg.text, None, false);
    }
}
