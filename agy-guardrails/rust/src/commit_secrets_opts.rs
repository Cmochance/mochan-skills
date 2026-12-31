//! Git global option parsing, structured `GitConfigOverride`, commit dry-run/pathspec inspection,
//! and `PendingAdd` matching helpers private to `commit_secrets`.

use std::path::{Path, PathBuf};

use crate::git_scan::resolve_canonical_git_dir;
use crate::shell::{ResolvedWord, resolve_rel, resolved_slice};

#[derive(Debug, Clone)]
pub(crate) struct PendingAdd {
    pub add_dir: PathBuf,
    pub explicit_git_dir: Option<PathBuf>,
    pub explicit_work_tree: Option<PathBuf>,
    pub add_all: bool,
    pub add_force: bool,
    pub raw_pathspecs: Vec<String>,
    pub unresolved_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitConfigOverride {
    pub key: String,
    pub val: String,
    pub is_env: bool,
    pub key_unresolved: bool,
    pub val_unresolved: bool,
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

pub(crate) fn commit_args_have_dry_run_or_help(rest: &[ResolvedWord]) -> (bool, bool, bool) {
    let mut is_dry_run = false;
    let mut is_help = false;
    let mut has_all_flag = false;
    let mut has_pathspecs = false;
    let mut skip_next = false;
    let mut after_dd = false;

    for word in rest {
        let arg = word.text.as_str();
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
        match arg {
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
        if COMMIT_OPTS_WITH_VAL.contains(&arg) {
            skip_next = true;
            continue;
        }
        if !arg.starts_with('-') {
            has_pathspecs = true;
        }
    }
    (is_dry_run || is_help, has_all_flag, has_pathspecs)
}

#[derive(Default, Debug, Clone)]
pub(crate) struct GitTargetOverride {
    pub had_abs_dir: bool,
    pub had_abs_git_dir: bool,
    pub had_abs_work_tree: bool,
    pub target_unresolved: bool,
    pub gd_unresolved: bool,
    pub wt_unresolved: bool,
    pub config_overrides: Vec<GitConfigOverride>,
}

impl GitTargetOverride {
    pub(crate) fn is_unresolved_dir(&self, dir_unknown: bool) -> bool {
        let has_determined_abs_repo = (self.had_abs_dir && !self.target_unresolved)
            || (self.had_abs_git_dir
                && self.had_abs_work_tree
                && !self.gd_unresolved
                && !self.wt_unresolved);
        self.target_unresolved
            || self.gd_unresolved
            || self.wt_unresolved
            || (dir_unknown && !has_determined_abs_repo)
    }
}

fn push_git_config_override(arg: &ResolvedWord, overrides: &mut GitTargetOverride, is_env: bool) {
    if let Some(eq_idx) = arg.text.find('=') {
        let key = arg.text[..eq_idx].trim().to_ascii_lowercase();
        let val = if is_env {
            arg.text[eq_idx + 1..].trim().to_string()
        } else {
            arg.text[eq_idx + 1..].to_string()
        };
        let key_unresolved = arg.first_unresolved_offset.is_some_and(|off| off < eq_idx);
        let val_unresolved =
            arg.has_unresolved && (!key_unresolved || arg.text[eq_idx + 1..].contains('$'));
        if !key.is_empty() || key_unresolved {
            overrides.config_overrides.push(GitConfigOverride {
                key,
                val,
                is_env,
                key_unresolved,
                val_unresolved,
            });
        }
    } else {
        let key = arg.text.trim().to_ascii_lowercase();
        let val = if is_env {
            String::new()
        } else {
            "true".to_string()
        };
        let key_unresolved = arg.has_unresolved;
        let val_unresolved = is_env;
        if !key.is_empty() || key_unresolved || is_env {
            overrides.config_overrides.push(GitConfigOverride {
                key,
                val,
                is_env,
                key_unresolved,
                val_unresolved,
            });
        }
    }
}

pub(crate) fn parse_git_global_opts_resolved<'a>(
    toks: &'a [ResolvedWord],
    start: usize,
    effective_cwd: &mut PathBuf,
    explicit_gd: &mut Option<PathBuf>,
    explicit_wt: &mut Option<PathBuf>,
    overrides: &mut GitTargetOverride,
) -> (usize, Option<&'a str>) {
    let mut j = start;
    while j < toks.len() {
        let word = &toks[j];
        let t = word.text.as_str();
        if t == "-C" && j + 1 < toks.len() {
            let val = &toks[j + 1];
            if val.has_unresolved {
                overrides.target_unresolved = true;
            } else {
                if Path::new(&val.text).is_absolute() {
                    overrides.had_abs_dir = true;
                }
                *effective_cwd = resolve_rel(effective_cwd, &val.text);
            }
            j += 2;
        } else if let Some(rest) = t.strip_prefix("-C").filter(|r| !r.is_empty()) {
            if word.has_unresolved {
                overrides.target_unresolved = true;
            } else {
                if Path::new(rest).is_absolute() {
                    overrides.had_abs_dir = true;
                }
                *effective_cwd = resolve_rel(effective_cwd, rest);
            }
            j += 1;
        } else if t == "--git-dir" && j + 1 < toks.len() {
            let val = &toks[j + 1];
            if val.has_unresolved {
                overrides.gd_unresolved = true;
                *explicit_gd = None;
            } else {
                overrides.gd_unresolved = false;
                if Path::new(&val.text).is_absolute() {
                    overrides.had_abs_git_dir = true;
                }
                *explicit_gd = Some(resolve_rel(effective_cwd, &val.text));
            }
            j += 2;
        } else if let Some(rest) = t.strip_prefix("--git-dir=") {
            if word.has_unresolved {
                overrides.gd_unresolved = true;
                *explicit_gd = None;
            } else {
                overrides.gd_unresolved = false;
                if Path::new(rest).is_absolute() {
                    overrides.had_abs_git_dir = true;
                }
                *explicit_gd = Some(resolve_rel(effective_cwd, rest));
            }
            j += 1;
        } else if t == "--work-tree" && j + 1 < toks.len() {
            let val = &toks[j + 1];
            if val.has_unresolved {
                overrides.wt_unresolved = true;
                *explicit_wt = None;
            } else {
                overrides.wt_unresolved = false;
                if Path::new(&val.text).is_absolute() {
                    overrides.had_abs_work_tree = true;
                }
                *explicit_wt = Some(resolve_rel(effective_cwd, &val.text));
            }
            j += 2;
        } else if let Some(rest) = t.strip_prefix("--work-tree=") {
            if word.has_unresolved {
                overrides.wt_unresolved = true;
                *explicit_wt = None;
            } else {
                overrides.wt_unresolved = false;
                if Path::new(rest).is_absolute() {
                    overrides.had_abs_work_tree = true;
                }
                *explicit_wt = Some(resolve_rel(effective_cwd, rest));
            }
            j += 1;
        } else if t == "-c" && j + 1 < toks.len() {
            push_git_config_override(&toks[j + 1], overrides, false);
            j += 2;
        } else if t.starts_with("-c") && t.len() > 2 {
            let sliced = resolved_slice(word, 2);
            push_git_config_override(&sliced, overrides, false);
            j += 1;
        } else if t == "--config-env" && j + 1 < toks.len() {
            push_git_config_override(&toks[j + 1], overrides, true);
            j += 2;
        } else if t.starts_with("--config-env=") {
            let sliced = resolved_slice(word, "--config-env=".len());
            push_git_config_override(&sliced, overrides, true);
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

pub(super) fn pending_matches_commit(
    pending: &PendingAdd,
    commit_git_dir: Option<&Path>,
    repo_dir: &Path,
    explicit_gd: &Option<PathBuf>,
    explicit_wt: &Option<PathBuf>,
) -> bool {
    if pending.unresolved_dir {
        return true;
    }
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
